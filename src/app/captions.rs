use std::time::{Duration, Instant};

use gpui_kit::{App, SharedString, Task};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tracing::Instrument as _;

use super::{Controller, Event};
use crate::audio::{self, LoopbackChunk, Recorder};
use crate::captions;
use crate::config::{CaptionsMaxDuration, Config, LIVE_CAPTIONS_SUPPORTED, SilenceTimeout};
use crate::history;
use crate::languages;
use crate::provider::{self, CaptionAudio, CaptionMode, CaptionRequest, CaptionUpdate, Provider};

const CAPTIONS_TICK: Duration = Duration::from_secs(1);
const CAPTIONS_WARNING_BEFORE: Duration = Duration::from_secs(60);
const CAPTIONS_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const CAPTIONS_AUDIBLE_LEVEL: f32 = 0.05;
const RAW_AUDIBLE_DBFS: f32 = -47.5;
const MAX_LOOPBACK_RETRIES: u8 = 3;
const WARNING_NOTICE: &str = "Stopping in 1 min";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardrailAction {
    Continue,
    Stop(CaptionsStopReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveCaptionConfig {
    provider: String,
    translate_to: Option<String>,
    /// Populated only when translating so editing `translate_model` while transcribing doesn't
    /// restart the live stream.
    translate_model: Option<String>,
}

impl ActiveCaptionConfig {
    fn from_config(config: &Config) -> Self {
        let translate_model = config.captions_translate_to.as_ref().map(|_| {
            config
                .provider()
                .translate_model(&config.translate_model)
                .map(|m| m.id.to_owned())
                .unwrap_or_default()
        });
        Self {
            provider: config.provider.clone(),
            translate_to: config.captions_translate_to.clone(),
            translate_model,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptionsStopReason {
    User,
    LimitReached,
    SilenceTimeout,
    KeyCleared,
    Quit,
    Restart,
}

pub(super) struct CaptionsCarryOver {
    started_at: Instant,
    last_audible_at: Instant,
    text: String,
}

pub(super) struct CaptionsSession {
    id: u64,
    started_at: Instant,
    last_audible_at: Instant,
    carry_over: String,
    stream_committed: String,
    interim: String,
    notice: Option<String>,
    warning_soon: bool,
    active_config: ActiveCaptionConfig,
    /// Kept open across WASAPI default-device swaps so the WebSocket continues uninterrupted.
    audio_tx: Option<UnboundedSender<CaptionAudio>>,
    recorder: Option<Recorder>,
    task: Option<JoinHandle<()>>,
    tick_task: JoinHandle<()>,
    drain_timer: Option<Task<()>>,
    stopping: Option<CaptionsStopReason>,
    loopback_retries: u8,
}

impl CaptionsSession {
    fn combined_committed(&self) -> String {
        join_transcript(&self.carry_over, &self.stream_committed)
    }

    fn final_transcript(&self, include_interim: bool) -> String {
        let committed = self.combined_committed();
        if include_interim {
            join_transcript(&committed, &self.interim)
        } else {
            committed
        }
    }
}

impl Drop for CaptionsSession {
    fn drop(&mut self) {
        self.recorder = None;
        self.audio_tx = None;
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.tick_task.abort();
    }
}

impl Controller {
    /// Shows a captions notification immediately when dictation is idle, or defers it until the
    /// active dictation finishes so captions errors are never silently dropped.
    fn captions_message(&mut self, text: String, cx: &mut App) {
        if self.session.is_idle() {
            self.pending_captions_message = None;
            self.message(text, cx);
        } else {
            self.pending_captions_message = Some(text);
        }
    }

    pub(super) fn toggle_captions(&mut self, cx: &mut App) {
        if !LIVE_CAPTIONS_SUPPORTED {
            return;
        }
        if self.captions.is_some() {
            self.begin_captions_stop(CaptionsStopReason::User, cx);
        } else {
            self.start_captions(None, cx);
        }
    }

    pub(super) fn stop_captions_for_quit(&mut self, cx: &mut App) {
        self.begin_captions_stop(CaptionsStopReason::Quit, cx);
    }

    pub(super) fn on_captions_config_changed(&mut self, cx: &mut App) {
        let Some(session) = self.captions.as_ref() else {
            return;
        };
        if session.stopping.is_some() {
            return;
        }
        let config = cx.global::<Config>();
        if config.key.is_none() {
            self.begin_captions_stop(CaptionsStopReason::KeyCleared, cx);
        } else if ActiveCaptionConfig::from_config(config) != session.active_config {
            tracing::info!(
                captions_id = session.id,
                "caption mode changed; restarting stream"
            );
            self.begin_captions_stop(CaptionsStopReason::Restart, cx);
        } else if !self.check_captions_guardrails(cx) {
            self.refresh_captions_window(cx);
        }
    }

    fn allocate_captions_id(&mut self) -> u64 {
        self.next_captions_id += 1;
        self.next_captions_id
    }

    pub(super) fn start_captions(&mut self, carry: Option<CaptionsCarryOver>, cx: &mut App) {
        if !LIVE_CAPTIONS_SUPPORTED || self.captions.is_some() {
            return;
        }
        let Some((provider, request, active_config)) =
            self.prepare_captions_request(carry.is_some(), cx)
        else {
            if let Some(carry) = carry {
                self.finish_captions_session(&carry.text, carry.started_at, cx);
            }
            return;
        };
        let id = self.allocate_captions_id();
        let (stream_tx, stream_rx) = mpsc::unbounded_channel();
        let recorder = match self.start_loopback_relay(id, stream_tx.clone()) {
            Ok(recorder) => recorder,
            Err(err) => {
                tracing::warn!(captions_id = id, error = %err, "system audio capture failed");
                if let Some(carry) = carry {
                    self.finish_captions_session(&carry.text, carry.started_at, cx);
                }
                self.captions_message(err.to_string(), cx);
                return;
            }
        };
        self.pending_captions_message = None;
        let (task, tick_task) = self.spawn_captions_tasks(
            id,
            provider,
            request,
            active_config.translate_to.is_some(),
            stream_rx,
        );
        let now = Instant::now();
        let (started_at, last_audible_at, carry_over) = match carry {
            Some(c) => (c.started_at, c.last_audible_at, c.text),
            None => (now, now, String::new()),
        };
        tracing::info!(
            captions_id = id,
            provider = provider.id(),
            translating = active_config.translate_to.is_some(),
            "live captions started"
        );
        let session = CaptionsSession {
            id,
            started_at,
            last_audible_at,
            carry_over,
            stream_committed: String::new(),
            interim: String::new(),
            notice: None,
            warning_soon: false,
            active_config,
            audio_tx: Some(stream_tx),
            recorder: Some(recorder),
            task: Some(task),
            tick_task,
            drain_timer: None,
            stopping: None,
            loopback_retries: 0,
        };
        let view = captions_view(&session, cx.global::<Config>());
        self.idle_id += 1;
        self.captions = Some(session);
        self.show_captions_window(view, cx);
        if let Err(err) = self.tray.set_captions_active(true) {
            tracing::warn!(error = %err, "can't update the tray icon");
        }
        self.reposition_pill(cx);
    }

    fn prepare_captions_request(
        &mut self,
        is_restart: bool,
        cx: &mut App,
    ) -> Option<(&'static dyn Provider, CaptionRequest, ActiveCaptionConfig)> {
        let config = cx.global::<Config>();
        let provider = config.provider();
        let Some(key) = config.key.clone() else {
            tracing::warn!(
                provider = provider.id(),
                "captions blocked: no API key configured"
            );
            self.captions_message(
                format!("Add your {} API key in Settings", provider.name()),
                cx,
            );
            return None;
        };
        if !is_restart && config.free_tier && !config.captions_free_tier_acknowledged {
            tracing::info!("captions paused for first-time free-tier confirmation");
            self.open_settings_captions(cx);
            return None;
        }
        let mode = match &config.captions_translate_to {
            Some(target) => {
                let Some(model) = provider.translate_model(&config.translate_model) else {
                    self.captions_message(
                        format!("{} doesn't support live translation", provider.name()),
                        cx,
                    );
                    return None;
                };
                CaptionMode::Translate {
                    model: model.id,
                    target_language: target.clone(),
                }
            }
            None => CaptionMode::Transcribe {
                languages: config.languages.clone(),
                vocabulary: config.vocabulary(),
            },
        };
        Some((
            provider,
            CaptionRequest { key, mode },
            ActiveCaptionConfig::from_config(config),
        ))
    }

    fn spawn_captions_tasks(
        &self,
        id: u64,
        provider: &'static dyn Provider,
        request: CaptionRequest,
        translating: bool,
        stream_rx: UnboundedReceiver<CaptionAudio>,
    ) -> (JoinHandle<()>, JoinHandle<()>) {
        let events = self.events.clone();
        let span = tracing::info_span!(
            "captions",
            captions_id = id,
            provider = provider.id(),
            translating,
        );
        let task = self.runtime.spawn(
            async move {
                let updates = events.clone();
                let on_update =
                    Box::new(move |update| updates.send(Event::CaptionsUpdate(id, update)));
                let result = provider
                    .stream_captions(request, stream_rx, on_update)
                    .await;
                events.send(Event::CaptionsEnded(id, result));
            }
            .instrument(span),
        );
        let tick_events = self.events.clone();
        let tick_task = self.runtime.spawn(async move {
            let mut interval = tokio::time::interval(CAPTIONS_TICK);
            interval.tick().await;
            loop {
                interval.tick().await;
                tick_events.send(Event::CaptionsTick(id));
            }
        });
        (task, tick_task)
    }

    fn start_loopback_relay(
        &self,
        id: u64,
        stream_tx: UnboundedSender<CaptionAudio>,
    ) -> Result<Recorder, audio::Error> {
        let (captured, mut relay) = mpsc::unbounded_channel::<LoopbackChunk>();
        let level_events = self.events.clone();
        self.runtime.spawn(async move {
            while let Some(chunk) = relay.recv().await {
                let level = if chunk.has_real_audio {
                    audio::dbfs_to_level(chunk.raw_dbfs)
                } else {
                    0.0
                };
                level_events.send(Event::CaptionsLevel(id, level));
                let audible = chunk.has_real_audio && chunk.raw_dbfs >= RAW_AUDIBLE_DBFS;
                if stream_tx
                    .send(CaptionAudio {
                        pcm: chunk.pcm,
                        audible,
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let err_events = self.events.clone();
        Recorder::start_loopback_with_error(id, "", captured, move |err| {
            err_events.send(Event::LoopbackFailed(id, err));
        })
        .map(|(recorder, _device_name)| recorder)
    }

    fn show_captions_window(&mut self, view: captions::ViewState, cx: &mut App) {
        if let Some(handle) = self.captions_window {
            if captions::show(handle, view.clone(), cx) {
                return;
            }
            self.captions_window = None;
        }
        let events = self.events.clone();
        match captions::open(view, move || events.send(Event::CaptionsMoved), cx) {
            Ok(handle) => self.captions_window = Some(handle),
            Err(err) => tracing::error!("can't open live captions window: {err:#}"),
        }
    }

    fn refresh_captions_window(&mut self, cx: &mut App) {
        let Some(session) = self.captions.as_ref() else {
            return;
        };
        let view = captions_view(session, cx.global::<Config>());
        if let Some(handle) = self.captions_window
            && !captions::update(handle, view, cx)
        {
            self.captions_window = None;
        }
    }

    fn begin_captions_stop(&mut self, reason: CaptionsStopReason, cx: &mut App) {
        let Some(session) = self.captions.as_mut() else {
            if reason == CaptionsStopReason::Quit {
                cx.quit();
            }
            return;
        };
        if let Some(existing) = session.stopping {
            if let Some(next) = upgrade_stop_reason(existing, reason) {
                session.stopping = Some(next);
            }
            return;
        }
        let id = session.id;
        tracing::info!(captions_id = id, reason = ?reason, "draining live captions");
        session.stopping = Some(reason);
        // Drop loopback first so its tail flushes through the relay, then drop our audio_tx clone
        // so the stream sees channel closure, sends audioStreamEnd, and drains the final words.
        session.recorder = None;
        session.audio_tx = None;
        let events = self.events.clone();
        session.drain_timer = Some(cx.spawn(async move |cx| {
            cx.background_executor().timer(CAPTIONS_DRAIN_TIMEOUT).await;
            events.send(Event::CaptionsDrainTimeout(id));
        }));
    }

    pub(super) fn on_captions_update(&mut self, id: u64, update: CaptionUpdate, cx: &mut App) {
        let Some(session) = self.captions.as_mut().filter(|s| s.id == id) else {
            return;
        };
        match update {
            CaptionUpdate::Live { committed, interim } => {
                session.stream_committed = committed;
                session.interim = interim;
            }
            CaptionUpdate::SegmentDone(finished) => {
                append_transcript(&mut session.carry_over, &finished);
                session.stream_committed.clear();
                session.interim.clear();
            }
            CaptionUpdate::Notice(notice) => {
                session.notice =
                    notice.or_else(|| session.warning_soon.then(|| WARNING_NOTICE.to_owned()));
            }
        }
        self.refresh_captions_window(cx);
    }

    pub(super) fn on_captions_level(&mut self, id: u64, level: f32, cx: &mut App) {
        let Some(session) = self.captions.as_mut().filter(|s| s.id == id) else {
            return;
        };
        if level > CAPTIONS_AUDIBLE_LEVEL {
            session.last_audible_at = Instant::now();
            session.loopback_retries = 0;
        }
        if let Some(handle) = self.captions_window {
            captions::push_level(handle, level, cx);
        }
    }

    pub(super) fn on_loopback_failed(&mut self, id: u64, err: &audio::Error, cx: &mut App) {
        let Some(session) = self
            .captions
            .as_mut()
            .filter(|s| s.id == id && s.stopping.is_none())
        else {
            return;
        };
        if err.is_stream_invalidated() && session.loopback_retries < MAX_LOOPBACK_RETRIES {
            session.loopback_retries += 1;
            let retry = session.loopback_retries;
            session.recorder = None;
            if let Some(stream_tx) = session.audio_tx.clone() {
                tracing::info!(
                    captions_id = id,
                    retry,
                    "output device changed; reopening loopback"
                );
                match self.start_loopback_relay(id, stream_tx) {
                    Ok(recorder) => {
                        if let Some(session) = self.captions.as_mut().filter(|s| s.id == id) {
                            session.recorder = Some(recorder);
                        }
                        return;
                    }
                    Err(reopen_err) => {
                        tracing::warn!(
                            captions_id = id,
                            error = %reopen_err,
                            "reopening loopback after device change failed"
                        );
                        self.stop_captions_after_error(id, reopen_err.to_string(), cx);
                        return;
                    }
                }
            }
        }
        tracing::error!(captions_id = id, error = %err, "loopback capture failed");
        self.stop_captions_after_error(id, err.to_string(), cx);
    }

    fn stop_captions_after_error(&mut self, id: u64, message: String, cx: &mut App) {
        let Some(session) = self.captions.take_if(|s| s.id == id) else {
            return;
        };
        let transcript = session.final_transcript(true);
        let started_at = session.started_at;
        drop(session);
        self.finish_captions_session(&transcript, started_at, cx);
        self.captions_message(message, cx);
    }

    pub(super) fn on_captions_tick(&mut self, id: u64, cx: &mut App) {
        if !self
            .captions
            .as_ref()
            .is_some_and(|s| s.id == id && s.stopping.is_none())
        {
            return;
        }
        if self.check_captions_guardrails(cx) {
            return;
        }
        self.refresh_captions_window(cx);
    }

    fn check_captions_guardrails(&mut self, cx: &mut App) -> bool {
        let Some(session) = self.captions.as_mut() else {
            return false;
        };
        let config = cx.global::<Config>();
        let action = eval_guardrails(
            session.stopping.is_some(),
            session.started_at.elapsed(),
            session.last_audible_at.elapsed(),
            config.captions_max_duration,
            config.captions_silence_timeout,
            &mut session.warning_soon,
            &mut session.notice,
        );
        if let GuardrailAction::Stop(reason) = action {
            tracing::info!(
                captions_id = session.id,
                reason = ?reason,
                "live captions guardrail triggered"
            );
            self.begin_captions_stop(reason, cx);
            return true;
        }
        false
    }

    pub(super) fn on_captions_ended(
        &mut self,
        id: u64,
        result: Option<Result<(), provider::Error>>,
        cx: &mut App,
    ) {
        let Some(session) = self.captions.take_if(|s| s.id == id) else {
            return;
        };
        let reason = session.stopping;
        let include_interim = result.is_none() || matches!(result, Some(Err(_)));
        let transcript = session.final_transcript(include_interim);
        let started_at = session.started_at;
        let last_audible_at = session.last_audible_at;
        drop(session);

        if reason == Some(CaptionsStopReason::Restart) {
            self.start_captions(
                Some(CaptionsCarryOver {
                    started_at,
                    last_audible_at,
                    text: transcript,
                }),
                cx,
            );
            return;
        }

        self.finish_captions_session(&transcript, started_at, cx);
        match reason {
            Some(CaptionsStopReason::Quit) => cx.quit(),
            Some(CaptionsStopReason::LimitReached) => {
                self.captions_message("Live captions reached the time limit".into(), cx);
            }
            Some(CaptionsStopReason::SilenceTimeout) => {
                self.captions_message("Live captions stopped after silence".into(), cx);
            }
            Some(CaptionsStopReason::KeyCleared) => {
                self.captions_message("Live captions stopped — API key removed".into(), cx);
            }
            None if let Some(Err(err)) = result => {
                tracing::warn!(
                    captions_id = id,
                    category = err.category(),
                    "live captions stream failed"
                );
                self.captions_message(format!("Live captions stopped: {err}"), cx);
            }
            Some(CaptionsStopReason::User | CaptionsStopReason::Restart) | None => {}
        }
    }

    fn finish_captions_session(&mut self, transcript: &str, started_at: Instant, cx: &mut App) {
        let seconds = started_at.elapsed().as_secs_f64();
        let trimmed = transcript.trim();
        if !trimmed.is_empty() {
            history::record_captions(cx, trimmed, seconds);
        }
        tracing::info!(
            elapsed_secs = seconds,
            word_count = trimmed.split_whitespace().count(),
            "live captions ended"
        );
        if let Some(handle) = self.captions_window
            && !captions::hide(handle, cx)
        {
            self.captions_window = None;
        }
        if let Err(err) = self.tray.set_captions_active(false) {
            tracing::warn!(error = %err, "can't update the tray icon");
        }
        self.reposition_pill(cx);
        self.release_when_idle(cx);
    }
}

fn eval_guardrails(
    stopping: bool,
    elapsed: Duration,
    since_audible: Duration,
    max_duration: CaptionsMaxDuration,
    silence_timeout: SilenceTimeout,
    warning_soon: &mut bool,
    notice: &mut Option<String>,
) -> GuardrailAction {
    if stopping {
        return GuardrailAction::Continue;
    }
    let max = max_duration.duration();
    if elapsed >= max {
        return GuardrailAction::Stop(CaptionsStopReason::LimitReached);
    }
    if max.saturating_sub(elapsed) <= CAPTIONS_WARNING_BEFORE {
        *warning_soon = true;
        if notice.is_none() {
            *notice = Some(WARNING_NOTICE.to_owned());
        }
    } else if *warning_soon {
        *warning_soon = false;
        if notice.as_deref() == Some(WARNING_NOTICE) {
            *notice = None;
        }
    }
    if let Some(limit) = silence_timeout.duration()
        && since_audible >= limit
    {
        return GuardrailAction::Stop(CaptionsStopReason::SilenceTimeout);
    }
    GuardrailAction::Continue
}

fn captions_view(session: &CaptionsSession, config: &Config) -> captions::ViewState {
    let target_language = session.active_config.translate_to.as_deref().map(|code| {
        languages::translate_name(code)
            .unwrap_or(code)
            .to_owned()
            .into()
    });
    captions::ViewState {
        committed: captions::tail_join(&session.carry_over, &session.stream_committed).into(),
        interim: session.interim.clone().into(),
        target_language,
        elapsed: format_elapsed(session.started_at.elapsed()),
        max_label: config.captions_max_duration.short_label().into(),
        warning_soon: session.warning_soon,
        notice: session.notice.clone().map(Into::into),
        stop_hint: config
            .captions_keys
            .as_ref()
            .map(|s| format!("{s} to stop").into()),
        click_through: config.captions_click_through,
    }
}

fn append_transcript(target: &mut String, segment: &str) {
    let segment = segment.trim();
    if segment.is_empty() {
        return;
    }
    if !target.is_empty() && !target.chars().last().is_some_and(char::is_whitespace) {
        target.push(' ');
    }
    target.push_str(segment);
}

/// Returns the replacement stop reason if `incoming` outranks `existing` while draining.
fn upgrade_stop_reason(
    existing: CaptionsStopReason,
    incoming: CaptionsStopReason,
) -> Option<CaptionsStopReason> {
    if incoming == CaptionsStopReason::Quit {
        Some(CaptionsStopReason::Quit)
    } else if existing == CaptionsStopReason::Restart && incoming != CaptionsStopReason::Restart {
        Some(incoming)
    } else {
        None
    }
}

fn join_transcript(prefix: &str, suffix: &str) -> String {
    match (prefix.trim(), suffix.trim()) {
        ("", s) => s.to_owned(),
        (p, "") => p.to_owned(),
        (p, s) => format!("{p} {s}"),
    }
}

fn format_elapsed(elapsed: Duration) -> SharedString {
    let total = elapsed.as_secs();
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}").into()
    } else {
        format!("{minutes:02}:{seconds:02}").into()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        ActiveCaptionConfig, CaptionsStopReason, GuardrailAction, WARNING_NOTICE, eval_guardrails,
        format_elapsed, join_transcript, upgrade_stop_reason,
    };
    use crate::config::{CaptionsMaxDuration, Config, SilenceTimeout};

    #[test]
    fn active_caption_config_ignores_unrelated_edits_and_catches_mode_switches() {
        let mut config = Config::default();
        let base = ActiveCaptionConfig::from_config(&config);

        // Typing vocabulary, changing languages, toggling free tier, moving, resizing or clicking
        // through the overlay, or editing translate_model while transcribing must NOT trigger a
        // captions restart.
        config.vocabulary = "Typeaway, GPUI".into();
        config.languages = vec!["bn-BD".into()];
        config.free_tier = false;
        config.captions_position = Some((100, 200));
        config.captions_size = Some((900, 240));
        config.captions_click_through = true;
        config.translate_model = "other-model".into();
        assert_eq!(ActiveCaptionConfig::from_config(&config), base);

        // Switching to translation DOES change ActiveCaptionConfig.
        config.captions_translate_to = Some("en".into());
        let translating = ActiveCaptionConfig::from_config(&config);
        assert_ne!(translating, base);

        // Changing target language DOES change ActiveCaptionConfig.
        config.captions_translate_to = Some("es".into());
        assert_ne!(ActiveCaptionConfig::from_config(&config), translating);
    }

    #[test]
    fn transcript_join_and_elapsed_formatting() {
        assert_eq!(join_transcript("", "hello"), "hello");
        assert_eq!(join_transcript("hello", ""), "hello");
        assert_eq!(join_transcript("hello", "world"), "hello world");
        assert_eq!(format_elapsed(Duration::from_secs(65)), "01:05");
        assert_eq!(format_elapsed(Duration::from_secs(3665)), "1:01:05");
    }

    #[test]
    fn user_stop_and_quit_override_pending_captions_restart() {
        assert_eq!(
            upgrade_stop_reason(CaptionsStopReason::Restart, CaptionsStopReason::User),
            Some(CaptionsStopReason::User)
        );
        assert_eq!(
            upgrade_stop_reason(CaptionsStopReason::Restart, CaptionsStopReason::Quit),
            Some(CaptionsStopReason::Quit)
        );
        assert_eq!(
            upgrade_stop_reason(CaptionsStopReason::User, CaptionsStopReason::Quit),
            Some(CaptionsStopReason::Quit)
        );
        assert_eq!(
            upgrade_stop_reason(CaptionsStopReason::User, CaptionsStopReason::Restart),
            None
        );
    }

    #[test]
    fn guardrails_prefer_max_duration_over_silence_and_respect_stopping() {
        let mut warning_soon = false;
        let mut notice = None;
        let action = eval_guardrails(
            false,
            Duration::from_mins(30),
            Duration::from_mins(10),
            CaptionsMaxDuration::Minutes30,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(
            action,
            GuardrailAction::Stop(CaptionsStopReason::LimitReached)
        );

        let stopped = eval_guardrails(
            true,
            Duration::from_mins(30),
            Duration::from_mins(10),
            CaptionsMaxDuration::Minutes30,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(stopped, GuardrailAction::Continue);
        assert!(!warning_soon);
        assert!(notice.is_none());
    }

    #[test]
    fn guardrails_warning_sets_and_clears_on_limit_raise_without_clobbering_other_notices() {
        let mut warning_soon = false;
        let mut notice = None;

        // Within 1 minute of 30m limit: sets warning_soon and WARNING_NOTICE.
        let action = eval_guardrails(
            false,
            Duration::from_secs(29 * 60 + 10),
            Duration::from_secs(5),
            CaptionsMaxDuration::Minutes30,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(action, GuardrailAction::Continue);
        assert!(warning_soon);
        assert_eq!(notice.as_deref(), Some(WARNING_NOTICE));

        // Raising max duration clears both warning_soon and WARNING_NOTICE.
        let action = eval_guardrails(
            false,
            Duration::from_secs(29 * 60 + 10),
            Duration::from_secs(5),
            CaptionsMaxDuration::Hour1,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(action, GuardrailAction::Continue);
        assert!(!warning_soon);
        assert!(notice.is_none());

        // When a transient notice is active, entering and leaving the warning window preserves it.
        notice = Some("Reconnecting…".into());
        let action = eval_guardrails(
            false,
            Duration::from_secs(29 * 60 + 30),
            Duration::from_secs(5),
            CaptionsMaxDuration::Minutes30,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(action, GuardrailAction::Continue);
        assert!(warning_soon);
        assert_eq!(notice.as_deref(), Some("Reconnecting…"));

        let action = eval_guardrails(
            false,
            Duration::from_secs(29 * 60 + 30),
            Duration::from_secs(5),
            CaptionsMaxDuration::Hour1,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(action, GuardrailAction::Continue);
        assert!(!warning_soon);
        assert_eq!(notice.as_deref(), Some("Reconnecting…"));
    }

    #[test]
    fn guardrails_silence_timeout_stops_unless_off() {
        let mut warning_soon = false;
        let mut notice = None;
        let action = eval_guardrails(
            false,
            Duration::from_mins(10),
            Duration::from_mins(5),
            CaptionsMaxDuration::Hour1,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(
            action,
            GuardrailAction::Stop(CaptionsStopReason::SilenceTimeout)
        );

        let action = eval_guardrails(
            false,
            Duration::from_mins(10),
            Duration::from_mins(20),
            CaptionsMaxDuration::Hour1,
            SilenceTimeout::Off,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(action, GuardrailAction::Continue);
    }
}
