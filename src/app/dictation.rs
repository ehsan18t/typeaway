use std::thread;
use std::time::{Duration, Instant};

use gpui_kit::{App, SharedString, Task};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::task::JoinHandle;
use tracing::Instrument as _;

use super::{Controller, Event};
use crate::audio::{self, BYTES_PER_SECOND, CHUNK_BYTES, Chunk, Recorder};
use crate::config::{Config, Overlay};
use crate::history::{self, History, SaveAudio, Transcript};
use crate::paste;
use crate::pill::State;
use crate::provider::{self, Outcome, Provider, Transcribed};
use crate::session::{Command, Input, Session};

/// Maximum length of a single recording session, matching the Gemini Live API cap.
const SESSION_LIMIT: Duration = Duration::from_mins(10);
/// Failed recordings shorter than 200 ms are accidental taps and skip History.
const MIN_FAILED_AUDIO_BYTES: usize = CHUNK_BYTES * 2;
/// Empty results from a hold this long are kept for Retry even when no speech was detected.
const MIN_KEPT_EMPTY_BYTES: usize = BYTES_PER_SECOND;

pub(super) struct ActiveJob {
    id: u64,
    kind: Job,
    started_at: Instant,
    recorder: Option<Recorder>,
    task: JoinHandle<()>,
    limit_timer: Option<Task<()>>,
    /// Where the current dictation should be pasted; `None` when it wasn't started by a hotkey.
    target: Option<paste::Target>,
    limit_hit: bool,
}

impl Drop for ActiveJob {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Job {
    /// A new dictation: keep it in History and paste it.
    Dictation,
    /// A retry from History: update that entry; the window shows the text.
    RetryEntry(u64),
}

impl Controller {
    pub(super) fn on_interim(&mut self, job_id: u64, text: String, cx: &mut App) {
        if should_show_interim(self.session, self.active.as_ref(), job_id)
            && cx.global::<Config>().overlay == Overlay::Live
        {
            self.show(State::Listening(text.into()), cx);
        }
    }

    pub(super) fn on_level(&mut self, job_id: u64, level: f32) {
        if self.active.as_ref().is_some_and(|job| job.id == job_id) {
            self.level = level;
        }
    }

    pub(super) fn on_mic_failed(&mut self, job_id: u64, err: &audio::Error, cx: &mut App) {
        let Some(mut job) = self.active.take_if(|j| j.id == job_id) else {
            tracing::debug!(job_id, "ignoring stale microphone error");
            return;
        };
        tracing::error!(job_id, error = %err, "microphone stream failed");
        job.recorder = None;
        job.task.abort();
        self.fail(err.to_string(), cx);
    }

    pub(super) fn on_session_limit(&mut self, job_id: u64, cx: &mut App) {
        if apply_session_limit(&mut self.session, &mut self.active, job_id) {
            tracing::info!(job_id, "session reached 10-minute limit");
            self.show_writing(cx);
        }
    }

    fn show_writing(&mut self, cx: &mut App) {
        if cx.global::<Config>().overlay == Overlay::Off {
            self.hide(cx);
        } else {
            self.show(State::Writing, cx);
        }
    }

    fn paste_message(&mut self, job_id: u64, text: String, cx: &mut App) {
        if self.session.is_idle() {
            self.pending_paste_message = None;
            let text = match self.active_job_notice.take() {
                Some((nid, mid, notice)) if nid == job_id && mid == self.message_id => {
                    combine_pill_notices(&text, &notice)
                }
                _ => text,
            };
            self.message(text, cx);
        } else {
            self.pending_paste_message = Some(text);
        }
    }

    pub(super) fn on_pasted(
        &mut self,
        job_id: u64,
        result: Result<(), paste::Error>,
        cx: &mut App,
    ) {
        let Err(err) = result else {
            tracing::info!(job_id, outcome = "shortcut_sent", "paste finished");
            return;
        };
        let category = match &err {
            paste::Error::Clipboard(_) => "clipboard",
            paste::Error::Connect(_) => "input_connect",
            paste::Error::Input(_) => "input_send",
            paste::Error::WindowChanged => {
                tracing::info!(
                    job_id,
                    outcome = "clipboard_only",
                    reason = "window_changed",
                    "paste skipped; copied to clipboard"
                );
                return self.paste_message(job_id, paste_error_message(&err), cx);
            }
            paste::Error::Elevated => {
                tracing::info!(
                    job_id,
                    outcome = "clipboard_only",
                    reason = "elevated",
                    "paste skipped; copied to clipboard"
                );
                return self.paste_message(job_id, paste_error_message(&err), cx);
            }
        };
        tracing::warn!(
            job_id,
            outcome = "failed",
            category,
            error = %err,
            "paste failed"
        );
        self.paste_message(job_id, paste_error_message(&err), cx);
    }

    pub(super) fn input(&mut self, input: Input, cx: &mut App) {
        match self.session.handle(input) {
            Some(Command::Start) => self.start(cx),
            Some(Command::Stop) => {
                // Dropping the recorder closes the audio channel, which ends the turn.
                if let Some(job) = self.active.as_mut() {
                    tracing::debug!(job_id = job.id, "stopping recording");
                    job.recorder = None;
                    job.limit_timer = None;
                }
                // Until the text arrives, say it's coming rather than look like nothing happened.
                self.show_writing(cx);
            }
            Some(Command::Abort) => {
                if let Some(mut job) = self.active.take() {
                    let elapsed_ms = job.started_at.elapsed().as_millis();
                    tracing::info!(
                        job_id = job.id,
                        kind = ?job.kind,
                        elapsed_ms,
                        "job aborted"
                    );
                    job.recorder = None;
                    job.task.abort();
                }
                self.hide(cx);
            }
            None => {}
        }
    }

    fn allocate_job_id(&mut self) -> u64 {
        self.next_job_id += 1;
        self.next_job_id
    }

    fn start(&mut self, cx: &mut App) {
        let Some((provider, request)) = self.request(cx) else {
            return;
        };
        let job_id = self.allocate_job_id();
        let (chunks, audio) = mpsc::unbounded_channel();
        // The recorder's chunks pass through here on their way to the provider, so the window
        // can show how loud they are. Closing `captured` ends the relay, which closes `chunks`.
        let (captured, mut relay) = mpsc::unbounded_channel::<Chunk>();
        let level_events = self.events.clone();
        self.runtime.spawn(async move {
            while let Some(chunk) = relay.recv().await {
                level_events.send(Event::Level(job_id, audio::level(&chunk)));
                if chunks.send(chunk).is_err() {
                    break;
                }
            }
        });
        self.level = 0.;
        let mic_events = self.events.clone();
        let mic = &cx.global::<Config>().microphone;
        let custom_mic = !mic.is_empty();
        let recorder = match Recorder::start_with_error(job_id, mic, captured, move |err| {
            mic_events.send(Event::MicFailed(job_id, err));
        }) {
            Ok(recorder) => recorder,
            Err(err) => {
                tracing::warn!(
                    job_id,
                    custom_mic,
                    error = %err,
                    "microphone failed to start"
                );
                return self.fail(err.to_string(), cx);
            }
        };
        let target = paste::Target::focused();
        tracing::info!(
            job_id,
            kind = ?Job::Dictation,
            provider = provider.id(),
            model = request.model,
            formatting = request.formatting.tag(),
            vocab_count = request.vocabulary.len(),
            has_target = target.is_some(),
            "job started"
        );
        let task = self.spawn_transcribe(job_id, Job::Dictation, provider, request, audio);
        let limit_timer = Some(self.spawn_session_limit_timer(job_id, cx));
        self.idle_id += 1;
        self.active = Some(ActiveJob {
            id: job_id,
            kind: Job::Dictation,
            started_at: Instant::now(),
            recorder: Some(recorder),
            task,
            limit_timer,
            target,
            limit_hit: false,
        });
        if cx.global::<Config>().overlay != Overlay::Off {
            self.show(State::Listening(SharedString::default()), cx);
        }
    }

    fn spawn_session_limit_timer(&self, job_id: u64, cx: &mut App) -> Task<()> {
        let events = self.events.clone();
        cx.spawn(async move |cx| {
            cx.background_executor().timer(SESSION_LIMIT).await;
            events.send(Event::SessionLimit(job_id));
        })
    }

    pub(super) fn retry_entry(&mut self, id: u64, cx: &mut App) {
        if !self.session.is_idle() {
            return self.message("Finish the current dictation first".into(), cx);
        }
        match cx.global::<History>().audio(id) {
            Ok(audio) => {
                self.session.handle(Input::Retry);
                self.retry(&audio, Job::RetryEntry(id), cx);
            }
            Err(err) => {
                tracing::warn!(
                    entry_id = id,
                    error = %err,
                    "failed to read saved recording for retry"
                );
                self.message(format!("Can't read the recording: {err}"), cx);
            }
        }
    }

    fn retry(&mut self, recording: &[u8], job: Job, cx: &mut App) {
        let Some((provider, mut request)) = self.request(cx) else {
            return;
        };
        // The recording is complete, so send it whole: a live model would replay it as a stream
        // and need interim text or a speech-level match before trusting the result.
        if let Some(batch) = provider.models().iter().find(|m| !m.live) {
            request.model = batch.id;
        }
        let job_id = self.allocate_job_id();
        let (chunks, audio) = mpsc::unbounded_channel();
        for chunk in recording.chunks(CHUNK_BYTES) {
            chunks.send(chunk.to_vec()).ok();
        }
        drop(chunks);
        tracing::info!(
            job_id,
            kind = ?job,
            provider = provider.id(),
            model = request.model,
            formatting = request.formatting.tag(),
            vocab_count = request.vocabulary.len(),
            has_target = false,
            "job started"
        );
        let task = self.spawn_transcribe(job_id, job, provider, request, audio);
        self.idle_id += 1;
        self.active = Some(ActiveJob {
            id: job_id,
            kind: job,
            started_at: Instant::now(),
            recorder: None,
            task,
            limit_timer: None,
            target: None,
            limit_hit: false,
        });
        // Nothing is being said, so without this a retry would look like it did nothing.
        if cx.global::<Config>().overlay != Overlay::Off {
            self.show(State::Writing, cx);
        }
    }

    fn request(&mut self, cx: &mut App) -> Option<(&'static dyn Provider, provider::Request)> {
        let config = cx.global::<Config>();
        let provider = config.provider();
        let Some(key) = config.key.clone() else {
            tracing::warn!(
                provider = provider.id(),
                "dictation blocked: no API key configured"
            );
            let message = format!("Add your {} API key in Settings", provider.name());
            self.fail(message, cx);
            return None;
        };
        let request = provider::Request {
            key,
            model: provider.model(&config.model).id,
            formatting: config.dictation_formatting(),
            languages: config.languages.clone(),
            vocabulary: config.vocabulary(),
        };
        Some((provider, request))
    }

    fn spawn_transcribe(
        &self,
        job_id: u64,
        kind: Job,
        provider: &'static dyn Provider,
        request: provider::Request,
        audio: UnboundedReceiver<Chunk>,
    ) -> JoinHandle<()> {
        let events = self.events.clone();
        let span = tracing::info_span!(
            "job",
            job_id,
            kind = ?kind,
            provider = provider.id(),
            model = request.model
        );
        self.runtime.spawn(
            async move {
                let interim = events.clone();
                let on_interim = Box::new(move |text| interim.send(Event::Interim(job_id, text)));
                let outcome = provider::transcribe(provider, request, audio, on_interim).await;
                events.send(Event::Ended(job_id, outcome));
            }
            .instrument(span),
        )
    }

    pub(super) fn ended(&mut self, job_id: u64, outcome: Outcome, cx: &mut App) {
        let Some(job) = take_if_ended(&mut self.session, &mut self.active, job_id) else {
            tracing::debug!(job_id, "ignoring stale transcription result");
            return;
        };
        let elapsed_ms = job.started_at.elapsed().as_millis();
        #[allow(
            clippy::cast_precision_loss,
            reason = "recordings are far below 2^52 bytes"
        )]
        let seconds = outcome.audio.len() as f64 / BYTES_PER_SECOND as f64;
        // Loudest 100 ms, so an empty result can be told apart from a mic that's too quiet.
        let peak_level = outcome
            .audio
            .chunks(CHUNK_BYTES)
            .map(audio::level)
            .fold(0., f32::max);
        let config = cx.global::<Config>();
        let keeps_failed_audio = config.keep_history && config.save_audio != SaveAudio::Never;
        let result = match classify_outcome(outcome.result, &outcome.audio, keeps_failed_audio) {
            ClassifiedOutcome::SilentEmpty => {
                tracing::info!(
                    job_id,
                    kind = ?job.kind,
                    empty = true,
                    audio_secs = seconds,
                    peak_level,
                    elapsed_ms,
                    "job ended"
                );
                return self.message("Didn't catch anything".into(), cx);
            }
            ClassifiedOutcome::Text(transcribed) => Ok(transcribed),
            ClassifiedOutcome::Failed { category, message } => Err((category, message)),
        };
        let transcript = match &result {
            Ok(transcribed) => Transcript::Text(transcribed.text.clone()),
            Err((_, msg)) => Transcript::Failed(msg.clone()),
        };
        let retryable_id = match job.kind {
            Job::Dictation if result.is_ok() || should_record_failed_dictation(&outcome.audio) => {
                history::record(cx, transcript, &outcome.audio, seconds)
            }
            Job::Dictation => None,
            Job::RetryEntry(id) => {
                history::retried(cx, id, transcript);
                Some(id)
            }
        };
        match result {
            Ok(transcribed) => {
                tracing::info!(
                    job_id,
                    kind = ?job.kind,
                    empty = false,
                    audio_secs = seconds,
                    elapsed_ms,
                    word_count = transcribed.text.split_whitespace().count(),
                    "job ended"
                );
                if !matches!(job.kind, Job::RetryEntry(_)) {
                    self.paste(job.id, transcribed.text, job.target);
                }
                let notice = match (job.limit_hit, transcribed.notice) {
                    (true, Some(notice)) => {
                        Some(combine_pill_notices("Session limit reached", &notice))
                    }
                    (true, None) => Some("Session limit reached".into()),
                    (false, Some(notice)) => Some(notice),
                    (false, None) => None,
                };
                if let Some(notice) = notice {
                    self.message(notice.clone(), cx);
                    self.active_job_notice = Some((job_id, self.message_id, notice));
                } else {
                    self.hide(cx);
                }
            }
            Err((category, err)) => {
                let has_saved_audio = retryable_id.is_some_and(|id| {
                    cx.global::<History>()
                        .entries()
                        .any(|e| e.id == id && e.has_audio)
                });
                tracing::warn!(
                    job_id,
                    kind = ?job.kind,
                    category,
                    audio_secs = seconds,
                    peak_level,
                    elapsed_ms,
                    saved_audio = has_saved_audio,
                    "transcription failed"
                );
                let message = if has_saved_audio {
                    format!("{err} · Recording saved. Click the Typeaway icon to retry.")
                } else {
                    err
                };
                self.message(message, cx);
            }
        }
    }

    fn fail(&mut self, message: String, cx: &mut App) {
        self.session.handle(Input::Ended);
        self.message(message, cx);
    }

    fn paste(&self, job_id: u64, text: String, target: Option<paste::Target>) {
        let events = self.events.clone();
        thread::spawn(move || {
            events.send(Event::Pasted(job_id, paste::paste(job_id, &text, target)));
        });
    }
}

fn should_record_failed_dictation(audio: &[u8]) -> bool {
    audio.len() >= MIN_FAILED_AUDIO_BYTES
}

#[derive(Debug, PartialEq, Eq)]
enum ClassifiedOutcome {
    SilentEmpty,
    Text(Transcribed),
    Failed {
        category: &'static str,
        message: String,
    },
}

/// Keeps an empty transcription as a retryable failure when the recording held speech, or lasted a
/// second or more and will be saved, so a voice the speech check missed (say, under a loud fan) is
/// never lost. Silent taps, and silent holds whose recording wouldn't be kept for Retry, pass
/// without polluting History.
fn classify_outcome(
    result: Result<Transcribed, provider::Error>,
    audio: &[u8],
    keeps_failed_audio: bool,
) -> ClassifiedOutcome {
    match result {
        Ok(transcribed) if transcribed.text.trim().is_empty() => {
            let long_enough = keeps_failed_audio && audio.len() >= MIN_KEPT_EMPTY_BYTES;
            if long_enough || audio::has_speech(audio) {
                ClassifiedOutcome::Failed {
                    category: "empty",
                    message: "Didn't catch anything".into(),
                }
            } else {
                ClassifiedOutcome::SilentEmpty
            }
        }
        Ok(transcribed) => ClassifiedOutcome::Text(transcribed),
        Err(err) => ClassifiedOutcome::Failed {
            category: err.category(),
            message: err.to_string(),
        },
    }
}

fn should_show_interim(session: Session, active: Option<&ActiveJob>, job_id: u64) -> bool {
    active.is_some_and(|j| j.id == job_id) && matches!(session, Session::Holding | Session::Toggled)
}

fn take_if_ended(
    session: &mut Session,
    active: &mut Option<ActiveJob>,
    job_id: u64,
) -> Option<ActiveJob> {
    let job = active.take_if(|j| j.id == job_id)?;
    session.handle(Input::Ended);
    Some(job)
}

fn apply_session_limit(session: &mut Session, active: &mut Option<ActiveJob>, job_id: u64) -> bool {
    let Some(job) = active.as_mut().filter(|j| j.id == job_id) else {
        return false;
    };
    if matches!(session.handle(Input::LimitReached), Some(Command::Stop)) {
        job.limit_hit = true;
        job.recorder = None;
        job.limit_timer = None;
        return true;
    }
    false
}

fn combine_pill_notices(primary: &str, secondary: &str) -> String {
    format!("{primary} · {}", secondary.replace(" · ", " — "))
}

fn paste_error_message(err: &paste::Error) -> String {
    match err {
        paste::Error::WindowChanged => "Window changed — text copied".into(),
        paste::Error::Elevated | paste::Error::Connect(_) | paste::Error::Input(_) => {
            "Couldn't paste here — text copied".into()
        }
        paste::Error::Clipboard(_) => format!("Couldn't paste: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use tokio::sync::oneshot;

    use super::{
        ActiveJob, ClassifiedOutcome, Job, apply_session_limit, classify_outcome,
        combine_pill_notices, paste_error_message, should_record_failed_dictation,
        should_show_interim, take_if_ended,
    };
    use crate::audio::{BYTES_PER_SECOND, CHUNK_BYTES};
    use crate::paste;
    use crate::session::{Command, Input, Session};

    fn dummy_job(id: u64) -> (ActiveJob, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _guard = tx;
            std::future::pending::<()>().await;
        });
        let job = ActiveJob {
            id,
            kind: Job::Dictation,
            started_at: Instant::now(),
            recorder: None,
            task,
            limit_timer: None,
            target: None,
            limit_hit: false,
        };
        (job, rx)
    }

    #[tokio::test]
    async fn stale_job_events_are_ignored_after_cancel_and_restart() {
        let mut session = Session::default();
        assert_eq!(session.handle(Input::HoldDown), Some(Command::Start));
        let (job_a, guard_a) = dummy_job(1);
        let mut active = Some(job_a);

        // Cancel A: drops ActiveJob A, aborting its task.
        assert_eq!(session.handle(Input::Cancel), Some(Command::Abort));
        drop(active.take());
        assert!(guard_a.await.is_err());

        // Immediate Start B.
        assert_eq!(session.handle(Input::HoldDown), Some(Command::Start));
        let (job_b, _guard_b) = dummy_job(2);
        active = Some(job_b);

        // Late Interim(A), SessionLimit(A), and Ended(A) must all be ignored so B stays active.
        assert!(!should_show_interim(session, active.as_ref(), 1));
        assert!(!apply_session_limit(&mut session, &mut active, 1));
        assert!(take_if_ended(&mut session, &mut active, 1).is_none());
        assert_eq!(session, Session::Holding);
        assert_eq!(active.as_ref().map(|j| j.id), Some(2));
        assert!(should_show_interim(session, active.as_ref(), 2));

        // B reaches session limit, then finishes cleanly.
        assert!(apply_session_limit(&mut session, &mut active, 2));
        assert_eq!(session, Session::Finishing);
        assert!(active.as_ref().is_some_and(|j| j.limit_hit));

        let finished = take_if_ended(&mut session, &mut active, 2).expect("B ends");
        assert!(finished.limit_hit);
        assert_eq!(session, Session::Idle);
        assert!(active.is_none());
    }

    #[test]
    fn paste_error_messages_match_spec() {
        assert_eq!(
            paste_error_message(&paste::Error::WindowChanged),
            "Window changed — text copied"
        );
        assert_eq!(
            paste_error_message(&paste::Error::Elevated),
            "Couldn't paste here — text copied"
        );
        assert_eq!(
            paste_error_message(&paste::Error::Connect(enigo::NewConError::NoPermission)),
            "Couldn't paste here — text copied"
        );
        assert_eq!(
            paste_error_message(&paste::Error::Input(enigo::InputError::Simulate(
                "blocked by UIPI"
            ))),
            "Couldn't paste here — text copied"
        );
        let other = paste::Error::Clipboard(arboard::Error::ContentNotAvailable);
        assert!(paste_error_message(&other).starts_with("Couldn't paste: "));
        assert_eq!(
            combine_pill_notices(
                "Window changed — text copied",
                "Formatting skipped · Used verbatim (rate limited)"
            ),
            "Window changed — text copied · Formatting skipped — Used verbatim (rate limited)"
        );
    }

    #[test]
    fn empty_transcript_with_speech_becomes_retryable_failure() {
        let empty_failure = ClassifiedOutcome::Failed {
            category: "empty",
            message: "Didn't catch anything".into(),
        };
        let tap = vec![0u8; BYTES_PER_SECOND / 2];
        assert_eq!(
            classify_outcome(Ok(String::new().into()), &tap, true),
            ClassifiedOutcome::SilentEmpty
        );
        // A second or more is kept for Retry even when the speech check heard nothing...
        let long_hold = vec![0u8; BYTES_PER_SECOND];
        assert_eq!(
            classify_outcome(Ok(String::new().into()), &long_hold, true),
            empty_failure
        );
        // ...unless its recording wouldn't be saved, which would leave an entry with no Retry.
        assert_eq!(
            classify_outcome(Ok(String::new().into()), &long_hold, false),
            ClassifiedOutcome::SilentEmpty
        );

        // Short, but with speech above the quiet start.
        let loud_sample = 6_000_i16.to_le_bytes();
        let mut audible = vec![0u8; CHUNK_BYTES];
        for _ in 0..(CHUNK_BYTES * 3 / 2) {
            audible.extend_from_slice(&loud_sample);
        }
        assert_eq!(
            classify_outcome(Ok("   ".to_owned().into()), &audible, false),
            empty_failure
        );
    }

    #[test]
    fn short_failed_taps_skip_history_while_longer_recordings_are_kept() {
        assert!(!should_record_failed_dictation(&vec![0u8; CHUNK_BYTES]));
        assert!(should_record_failed_dictation(&vec![0u8; CHUNK_BYTES * 2]));
    }
}
