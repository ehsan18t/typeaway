//! Owns the running app: reacts to hotkeys, tray actions and transcription results.

use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use gpui_kit::{AnyWindowHandle, App, Global, SharedString, WindowHandle};
use interprocess::local_socket::Listener;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tracing::Instrument as _;
use tray_icon::menu::{MenuEvent, MenuId};
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

use crate::audio::{self, BYTES_PER_SECOND, CHUNK_BYTES, Chunk, Recorder};
use crate::captions::{self, Captions};
use crate::config::{self, Config, LIVE_CAPTIONS_SUPPORTED, Overlay};
use crate::history::{self, History, SaveAudio, Transcript};
use crate::hotkeys::{HotkeyEvent, Hotkeys, Shortcut};
use crate::os_window::{self, PhysicalRect};
use crate::pill::{self, Pill, State};
use crate::provider::{self, CaptionMode, CaptionRequest, CaptionUpdate, Outcome, Provider};
use crate::session::{Command, Input, Session};
use crate::tray::{Action, Tray};
use crate::tray_menu::{self, TrayMenu};
use crate::{instance, keys, languages, paste, ui};

/// How long a message such as an error stays on screen.
const MESSAGE_DURATION: Duration = Duration::from_secs(4);
/// How long after starting or a dictation the app counts as idle.
const IDLE_AFTER: Duration = Duration::from_secs(30);
/// Maximum length of a single recording session, matching the Gemini Live API cap.
const SESSION_LIMIT: Duration = Duration::from_mins(10);
const CAPTIONS_TICK: Duration = Duration::from_secs(1);
const CAPTIONS_WARNING_BEFORE: Duration = Duration::from_secs(60);
const CAPTIONS_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const CAPTIONS_AUDIBLE_LEVEL: f32 = 0.05;
const MAX_LOOPBACK_RETRIES: u8 = 3;
/// Failed recordings shorter than 200 ms are accidental taps and skip History.
const MIN_FAILED_AUDIO_BYTES: usize = CHUNK_BYTES * 2;
/// Empty results from a hold this long are kept for Retry even when no speech was detected.
const MIN_KEPT_EMPTY_BYTES: usize = BYTES_PER_SECOND;

pub enum Event {
    Hotkey(HotkeyEvent),
    Menu(MenuId),
    OpenWindow,
    Quit,
    ToggleCaptions,
    StartCaptionsConfirmed,
    /// Transcribe a saved recording from History again.
    RetryEntry(u64),
    /// A shortcut field started (true) or stopped recording. It needs the hotkeys' keys.
    RecordingShortcut(bool),
    Interim(u64, String),
    /// How loud the latest audio of a dictation was, from 0 to 1.
    Level(u64, f32),
    Ended(u64, Outcome),
    MicFailed(u64, audio::Error),
    SessionLimit(u64),
    Pasted(u64, Result<(), paste::Error>),
    HideMessage(u64),
    HistoryChanged,
    /// The pill has been hidden this long, unless a newer pill state is set, see `message_id`.
    Idle(u64),
    ConfigChanged,
    /// The tray icon was right-clicked.
    TrayMenu,
    CaptionsUpdate(u64, CaptionUpdate),
    CaptionsLevel(u64, f32),
    CaptionsEnded(u64, Result<(), provider::Error>),
    LoopbackFailed(u64, audio::Error),
    CaptionsTick(u64),
    CaptionsDrainTimeout(u64),
    CaptionsMoved,
}

/// Lets any thread, or UI code, send events to the controller.
#[derive(Clone)]
pub struct Events(UnboundedSender<Event>);

impl Events {
    pub fn send(&self, event: Event) {
        // Fails only while the app is shutting down.
        self.0.send(event).ok();
    }
}

impl Global for Events {}

/// What dictation is doing, for the window. Recording carries the microphone level, 0 to 1.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Activity {
    #[default]
    Idle,
    /// Recording while the hold shortcut is down.
    Holding(f32),
    /// Recording until the toggle shortcut is pressed again.
    Toggled(f32),
    /// Recording stopped; the text is on its way.
    Writing,
}

impl Global for Activity {}

/// Whether live captions are currently active (observed by the tray menu and main window).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CaptionsActive(pub bool);

impl Global for CaptionsActive {}

/// The controller's async runtime, for window work that needs one, like checking a key.
pub struct Tokio(pub tokio::runtime::Handle);

impl Global for Tokio {}

/// Turns the tray's, other launches' and the globals' news into controller events.
fn forward_events(events: &Events, instance: Listener, cx: &mut App) {
    let menu_events = events.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        menu_events.send(Event::Menu(event.id));
    })));
    let tray_events = events.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button,
            button_state,
            ..
        } = event
        {
            match (button, button_state) {
                (MouseButton::Left, MouseButtonState::Up) => tray_events.send(Event::OpenWindow),
                (MouseButton::Right, MouseButtonState::Up) => tray_events.send(Event::TrayMenu),
                _ => {}
            }
        }
    }));
    let launch_events = events.clone();
    instance::watch(instance, move || launch_events.send(Event::OpenWindow));
    let config_events = events.clone();
    cx.observe_global::<Config>(move |_| config_events.send(Event::ConfigChanged))
        .detach();
    let history_events = events.clone();
    cx.observe_global::<History>(move |_| history_events.send(Event::HistoryChanged))
        .detach();
}

/// `instance` is this copy's claim from [`instance::claim`]; a later launch opens the window.
pub fn start(cx: &mut App, instance: Listener) -> anyhow::Result<()> {
    keys::init()?;
    let (mut config, config_warning) = Config::load_or_recover()?;
    crate::logging::set_debug(config.debug_logging);
    config.key = keys::load(config.provider().id())?;
    let needs_key = config.key.is_none();
    let (mut history, history_warning) = History::load_or_recover()?;
    history.prune_and_save(config.history_retention)?;
    cx.set_global(config);
    cx.set_global(history);
    cx.set_global(Activity::Idle);
    cx.set_global(CaptionsActive(false));

    let (sender, mut receiver) = mpsc::unbounded_channel();
    let events = Events(sender);
    cx.set_global(events.clone());
    forward_events(&events, instance, cx);

    let mut controller = Controller {
        runtime: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("tokio")
            .enable_all()
            .build()?,
        events,
        tray: Tray::new()?,
        microphones: Vec::new(),
        hotkeys: None,
        applied_hotkeys: None,
        session: Session::default(),
        level: 0.,
        next_job_id: 0,
        active: None,
        pill: None,
        menu: None,
        captions_window: None,
        captions: None,
        next_captions_id: 0,
        pending_captions_message: None,
        message_id: 0,
        window: None,
    };
    cx.set_global(Tokio(controller.runtime.handle().clone()));
    controller.apply_hotkeys(cx);
    controller.mark_waiting(cx);
    controller.show_choices(true, cx);
    {
        let config = cx.global::<Config>();
        let provider = config.provider();
        let model = provider.model(&config.model);
        tracing::info!(
            provider = provider.id(),
            model = model.id,
            live = model.live,
            overlay = ?config.overlay,
            custom_mic = !config.microphone.is_empty(),
            has_key = !needs_key,
            keep_history = config.keep_history,
            save_audio = ?config.save_audio,
            retention = ?config.history_retention,
            hold = %config.hold_keys,
            toggle = %config.toggle_keys,
            debug_logging = config.debug_logging,
            "controller started"
        );
    }
    if needs_key {
        controller.open_window(cx);
    } else {
        // Starting up touches far more memory than waiting in the tray needs.
        controller.release_when_idle(cx);
    }
    let warnings: Vec<String> = [config_warning, history_warning]
        .into_iter()
        .flatten()
        .collect();
    if !warnings.is_empty() {
        controller.message(warnings.join(" · "), cx);
    }

    cx.spawn(async move |cx| {
        while let Some(event) = receiver.recv().await {
            cx.update(|cx| controller.handle(event, cx));
        }
    })
    .detach();
    Ok(())
}

struct Controller {
    runtime: Runtime,
    events: Events,
    tray: Tray,
    /// The microphones the tray lists, as `(id, name)` pairs.
    microphones: Vec<(String, String)>,
    /// `None` while a shortcut is being recorded, or when the keyboard can't be watched.
    hotkeys: Option<Hotkeys>,
    applied_hotkeys: Option<(Shortcut, Shortcut, Option<Shortcut>)>,
    session: Session,
    /// The microphone level of the dictation being recorded.
    level: f32,
    next_job_id: u64,
    active: Option<ActiveJob>,
    pill: Option<WindowHandle<Pill>>,
    menu: Option<WindowHandle<TrayMenu>>,
    captions_window: Option<WindowHandle<Captions>>,
    captions: Option<CaptionsSession>,
    next_captions_id: u64,
    /// Captions status/error deferred while dictation owns the pill, shown once dictation ends.
    pending_captions_message: Option<String>,
    /// Bumped on every pill change, so a stale timer doesn't hide a newer state.
    message_id: u64,
    window: Option<AnyWindowHandle>,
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

struct CaptionsCarryOver {
    started_at: Instant,
    last_audible_at: Instant,
    text: String,
}

struct CaptionsSession {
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
    audio_tx: Option<UnboundedSender<Chunk>>,
    recorder: Option<Recorder>,
    task: Option<JoinHandle<()>>,
    tick_task: JoinHandle<()>,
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

struct ActiveJob {
    id: u64,
    kind: Job,
    started_at: Instant,
    recorder: Option<Recorder>,
    task: JoinHandle<()>,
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
    fn handle(&mut self, event: Event, cx: &mut App) {
        self.react(event, cx);
        let activity = match self.session {
            Session::Idle => Activity::Idle,
            Session::Holding => Activity::Holding(self.level),
            Session::Toggled => Activity::Toggled(self.level),
            Session::Finishing => Activity::Writing,
        };
        if *cx.global::<Activity>() != activity {
            cx.set_global(activity);
        }
        let captions_active = self.captions.is_some();
        if cx.global::<CaptionsActive>().0 != captions_active {
            cx.set_global(CaptionsActive(captions_active));
        }
    }

    fn react(&mut self, event: Event, cx: &mut App) {
        match event {
            Event::Hotkey(HotkeyEvent::Dictation(input)) => self.input(input, cx),
            Event::Hotkey(HotkeyEvent::CaptionsToggle) | Event::ToggleCaptions => {
                self.toggle_captions(cx);
            }
            Event::StartCaptionsConfirmed => self.start_captions(None, cx),
            Event::OpenWindow => self.open_window(cx),
            Event::Quit => self.request_quit(cx),
            Event::RetryEntry(id) => self.retry_entry(id, cx),
            Event::Menu(id) => self.menu_action(&id, cx),
            Event::RecordingShortcut(true) => {
                tracing::debug!("recording a shortcut; hotkeys paused");
                self.hotkeys = None;
            }
            Event::RecordingShortcut(false) => {
                tracing::debug!("shortcut recorded; hotkeys restored");
                self.apply_hotkeys(cx);
            }
            Event::Interim(job_id, text) => {
                if should_show_interim(self.session, self.active.as_ref(), job_id)
                    && cx.global::<Config>().overlay == Overlay::Live
                {
                    self.show(State::Listening(text.into()), cx);
                }
            }
            Event::Level(job_id, level) => {
                if self.active.as_ref().is_some_and(|job| job.id == job_id) {
                    self.level = level;
                }
            }
            Event::Ended(job_id, outcome) => self.ended(job_id, outcome, cx),
            Event::MicFailed(job_id, err) => {
                let Some(mut job) = self.active.take_if(|j| j.id == job_id) else {
                    tracing::debug!(job_id, "ignoring stale microphone error");
                    return;
                };
                tracing::error!(job_id, error = %err, "microphone stream failed");
                job.recorder = None;
                job.task.abort();
                self.fail(err.to_string(), cx);
            }
            Event::SessionLimit(job_id) => {
                if apply_session_limit(&mut self.session, &mut self.active, job_id) {
                    tracing::info!(job_id, "session reached 10-minute limit");
                    self.hide(cx);
                }
            }
            Event::Pasted(job_id, result) => self.on_pasted(job_id, result, cx),
            Event::HideMessage(id) => {
                if id == self.message_id {
                    self.hide(cx);
                }
            }
            Event::HistoryChanged => self.mark_waiting(cx),
            Event::Idle(id) => {
                if id == self.message_id && self.session.is_idle() && self.captions.is_none() {
                    os_window::release_idle_memory();
                }
            }
            Event::ConfigChanged => self.on_config_changed(cx),
            Event::TrayMenu => self.show_menu(cx),
            Event::CaptionsUpdate(id, update) => self.on_captions_update(id, update, cx),
            Event::CaptionsLevel(id, level) => self.on_captions_level(id, level, cx),
            Event::CaptionsEnded(id, result) => self.on_captions_ended(id, Some(result), cx),
            Event::CaptionsDrainTimeout(id) => self.on_captions_ended(id, None, cx),
            Event::LoopbackFailed(id, err) => self.on_loopback_failed(id, &err, cx),
            Event::CaptionsTick(id) => self.on_captions_tick(id, cx),
            Event::CaptionsMoved => self.reposition_pill(cx),
        }
    }

    fn on_pasted(&mut self, job_id: u64, result: Result<(), paste::Error>, cx: &mut App) {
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
                return self.message(paste_error_message(&err), cx);
            }
            paste::Error::Elevated => {
                tracing::info!(
                    job_id,
                    outcome = "clipboard_only",
                    reason = "elevated",
                    "paste skipped; copied to clipboard"
                );
                return self.message(paste_error_message(&err), cx);
            }
        };
        tracing::warn!(
            job_id,
            outcome = "failed",
            category,
            error = %err,
            "paste failed"
        );
        self.message(paste_error_message(&err), cx);
    }

    fn input(&mut self, input: Input, cx: &mut App) {
        match self.session.handle(input) {
            Some(Command::Start) => self.start(cx),
            Some(Command::Stop) => {
                // Dropping the recorder closes the audio channel, which ends the turn.
                if let Some(job) = self.active.as_mut() {
                    tracing::debug!(job_id = job.id, "stopping recording");
                    job.recorder = None;
                }
                // Until the text arrives, say it's coming rather than look like nothing happened.
                if cx.global::<Config>().overlay == Overlay::Off {
                    self.hide(cx);
                } else {
                    self.show(State::Writing, cx);
                }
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
            smart = request.smart,
            vocab_count = request.vocabulary.len(),
            has_target = target.is_some(),
            "job started"
        );
        let task = self.spawn_transcribe(job_id, Job::Dictation, provider, request, audio);
        self.active = Some(ActiveJob {
            id: job_id,
            kind: Job::Dictation,
            started_at: Instant::now(),
            recorder: Some(recorder),
            task,
            target,
            limit_hit: false,
        });
        self.start_session_limit_timer(job_id, cx);
        if cx.global::<Config>().overlay != Overlay::Off {
            self.show(State::Listening(SharedString::default()), cx);
        }
    }

    fn start_session_limit_timer(&self, job_id: u64, cx: &mut App) {
        let events = self.events.clone();
        cx.spawn(async move |cx| {
            cx.background_executor().timer(SESSION_LIMIT).await;
            events.send(Event::SessionLimit(job_id));
        })
        .detach();
    }

    fn retry_entry(&mut self, id: u64, cx: &mut App) {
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
            smart = request.smart,
            vocab_count = request.vocabulary.len(),
            has_target = false,
            "job started"
        );
        let task = self.spawn_transcribe(job_id, job, provider, request, audio);
        self.active = Some(ActiveJob {
            id: job_id,
            kind: job,
            started_at: Instant::now(),
            recorder: None,
            task,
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
            smart: config.smart,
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

    fn ended(&mut self, job_id: u64, outcome: Outcome, cx: &mut App) {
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
            ClassifiedOutcome::Text(text) => Ok(text),
            ClassifiedOutcome::Failed { category, message } => Err((category, message)),
        };
        let transcript = match &result {
            Ok(text) => Transcript::Text(text.clone()),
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
            Ok(text) => {
                tracing::info!(
                    job_id,
                    kind = ?job.kind,
                    empty = false,
                    audio_secs = seconds,
                    elapsed_ms,
                    word_count = text.split_whitespace().count(),
                    "job ended"
                );
                if !matches!(job.kind, Job::RetryEntry(_)) {
                    self.paste(job.id, text, job.target);
                }
                if job.limit_hit {
                    self.message("Session limit reached".into(), cx);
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

    fn show(&mut self, state: State, cx: &mut App) {
        self.message_id += 1;
        let captions_rect = self.visible_captions_rect(cx);
        if let Some(handle) = self.pill {
            if pill::set(handle, state.clone(), captions_rect, cx) {
                return;
            }
            self.pill = None;
        }
        match pill::open(state, captions_rect, cx) {
            Ok(handle) => self.pill = Some(handle),
            Err(err) => tracing::error!("can't show the overlay: {err:#}"),
        }
    }

    fn visible_captions_rect(&self, cx: &mut App) -> Option<PhysicalRect> {
        self.captions.as_ref()?;
        self.captions_window.and_then(|h| captions::rect(h, cx))
    }

    fn reposition_pill(&self, cx: &mut App) {
        if let Some(pill) = self.pill {
            pill::reposition(pill, self.visible_captions_rect(cx), cx);
        }
    }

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

    fn toggle_captions(&mut self, cx: &mut App) {
        if !LIVE_CAPTIONS_SUPPORTED {
            return;
        }
        if self.captions.is_some() {
            self.begin_captions_stop(CaptionsStopReason::User, cx);
        } else {
            self.start_captions(None, cx);
        }
    }

    fn request_quit(&mut self, cx: &mut App) {
        tracing::info!("quit requested");
        if self.captions.is_some() {
            self.begin_captions_stop(CaptionsStopReason::Quit, cx);
        } else {
            cx.quit();
        }
    }

    fn allocate_captions_id(&mut self) -> u64 {
        self.next_captions_id += 1;
        self.next_captions_id
    }

    fn start_captions(&mut self, carry: Option<CaptionsCarryOver>, cx: &mut App) {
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
            stopping: None,
            loopback_retries: 0,
        };
        let view = captions_view(&session, cx.global::<Config>());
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
        stream_rx: UnboundedReceiver<Chunk>,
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
        stream_tx: UnboundedSender<Chunk>,
    ) -> Result<Recorder, audio::Error> {
        let (captured, mut relay) = mpsc::unbounded_channel::<Chunk>();
        let level_events = self.events.clone();
        self.runtime.spawn(async move {
            while let Some(chunk) = relay.recv().await {
                level_events.send(Event::CaptionsLevel(id, audio::level(&chunk)));
                if stream_tx.send(chunk).is_err() {
                    break;
                }
            }
        });
        let err_events = self.events.clone();
        Recorder::start_loopback_with_error(id, captured, move |err| {
            err_events.send(Event::LoopbackFailed(id, err));
        })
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
        cx.spawn(async move |cx| {
            cx.background_executor().timer(CAPTIONS_DRAIN_TIMEOUT).await;
            events.send(Event::CaptionsDrainTimeout(id));
        })
        .detach();
    }

    fn on_captions_update(&mut self, id: u64, update: CaptionUpdate, cx: &mut App) {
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
                    notice.or_else(|| session.warning_soon.then(|| "Stopping in 1 min".to_owned()));
            }
        }
        self.refresh_captions_window(cx);
    }

    fn on_captions_level(&mut self, id: u64, level: f32, cx: &mut App) {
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

    fn on_loopback_failed(&mut self, id: u64, err: &audio::Error, cx: &mut App) {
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

    fn on_captions_tick(&mut self, id: u64, cx: &mut App) {
        let Some(session) = self
            .captions
            .as_mut()
            .filter(|s| s.id == id && s.stopping.is_none())
        else {
            return;
        };
        let config = cx.global::<Config>();
        let max_duration = config.captions_max_duration.duration();
        let elapsed = session.started_at.elapsed();
        if elapsed >= max_duration {
            tracing::info!(captions_id = id, "live captions reached max duration");
            self.begin_captions_stop(CaptionsStopReason::LimitReached, cx);
            return;
        }
        if max_duration.saturating_sub(elapsed) <= CAPTIONS_WARNING_BEFORE && !session.warning_soon
        {
            session.warning_soon = true;
            if session.notice.is_none() {
                session.notice = Some("Stopping in 1 min".into());
            }
        }
        if let Some(limit) = config.captions_silence_timeout.duration()
            && session.last_audible_at.elapsed() >= limit
        {
            tracing::info!(captions_id = id, "live captions reached silence timeout");
            self.begin_captions_stop(CaptionsStopReason::SilenceTimeout, cx);
            return;
        }
        self.refresh_captions_window(cx);
    }

    fn on_captions_ended(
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
            Some(CaptionsStopReason::User | CaptionsStopReason::Restart) => {}
            None => {
                if let Some(Err(err)) = result {
                    tracing::warn!(
                        captions_id = id,
                        category = err.category(),
                        "live captions stream failed"
                    );
                    self.captions_message(format!("Live captions stopped: {err}"), cx);
                }
            }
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

    fn on_config_changed(&mut self, cx: &mut App) {
        self.show_choices(false, cx);
        // Re-apply global hotkeys if they changed outside shortcut recording (e.g. "Clear").
        if self.hotkeys.is_some() {
            let config = cx.global::<Config>();
            let configured = (
                config.hold_keys.clone(),
                config.toggle_keys.clone(),
                config.captions_keys.clone(),
            );
            if self.applied_hotkeys.as_ref() != Some(&configured) {
                self.apply_hotkeys(cx);
            }
        }
        if let Some(session) = self.captions.as_ref()
            && session.stopping.is_none()
        {
            let config = cx.global::<Config>();
            if config.key.is_none() {
                self.begin_captions_stop(CaptionsStopReason::KeyCleared, cx);
            } else if ActiveCaptionConfig::from_config(config) != session.active_config {
                tracing::info!(
                    captions_id = session.id,
                    "caption mode changed; restarting stream"
                );
                self.begin_captions_stop(CaptionsStopReason::Restart, cx);
            } else {
                self.refresh_captions_window(cx);
            }
        }
    }

    fn message(&mut self, text: String, cx: &mut App) {
        self.show(State::Message(text.into()), cx);
        let id = self.message_id;
        let events = self.events.clone();
        cx.spawn(async move |cx| {
            cx.background_executor().timer(MESSAGE_DURATION).await;
            events.send(Event::HideMessage(id));
        })
        .detach();
    }

    fn hide(&mut self, cx: &mut App) {
        if self.session.is_idle()
            && let Some(text) = self.pending_captions_message.take()
        {
            self.message(text, cx);
            return;
        }
        if let Some(handle) = self.pill
            && !pill::hide(handle, cx)
        {
            self.pill = None;
        }
        self.release_when_idle(cx);
    }

    /// Once the app has been idle for a while, hands the memory it used back to Windows. Waiting
    /// keeps a quick next dictation from paying to bring it back.
    fn release_when_idle(&self, cx: &mut App) {
        let id = self.message_id;
        let events = self.events.clone();
        cx.spawn(async move |cx| {
            cx.background_executor().timer(IDLE_AFTER).await;
            events.send(Event::Idle(id));
        })
        .detach();
    }

    /// Shows the current microphone, model and tier in the tray, listing microphones afresh when
    /// `refresh` is set.
    fn show_choices(&mut self, refresh: bool, cx: &App) {
        if refresh {
            match audio::microphones() {
                Ok(found) => self.microphones = found,
                Err(err) => tracing::warn!(error = %err, "listing microphones failed"),
            }
        }
        if let Err(err) = self.tray.show_choices(
            cx.global::<Config>(),
            &self.microphones,
            self.captions.is_some(),
        ) {
            tracing::warn!(error = %err, "can't update the tray menu");
        }
    }

    fn menu_action(&mut self, id: &MenuId, cx: &mut App) {
        match self.tray.action(id) {
            Some(Action::Open) => self.open_window(cx),
            Some(Action::Quit) => self.request_quit(cx),
            Some(Action::ToggleCaptions) => self.toggle_captions(cx),
            Some(Action::Microphone(id)) => config::update(cx, |c| c.microphone = id),
            Some(Action::Model(id)) => config::update(cx, |c| c.model = id.into()),
            Some(Action::CaptionsTranslate(target)) => {
                config::update(cx, |c| c.captions_translate_to = target);
            }
            Some(Action::FreeTier) => config::update(cx, |c| c.free_tier = !c.free_tier),
            None => {}
        }
    }

    fn show_menu(&mut self, cx: &mut App) {
        self.show_choices(true, cx);
        match tray_menu::show(self.menu, &self.microphones, cx) {
            Ok(menu) => self.menu = Some(menu),
            Err(err) => tracing::error!("can't show the tray menu: {err:#}"),
        }
    }

    fn mark_waiting(&mut self, cx: &App) {
        let waiting = cx
            .global::<History>()
            .waiting()
            .is_some_and(|entry| entry.has_audio);
        if let Err(err) = self.tray.set_waiting(waiting) {
            tracing::warn!(error = %err, "can't update the tray icon");
        }
    }

    fn apply_hotkeys(&mut self, cx: &mut App) {
        // Stop the old tap before starting the new one.
        self.hotkeys = None;
        let config = cx.global::<Config>();
        let hold = config.hold_keys.clone();
        let toggle = config.toggle_keys.clone();
        let captions = config.captions_keys.clone();
        let events = self.events.clone();
        let started = Hotkeys::start(
            hold.clone(),
            toggle.clone(),
            captions.clone(),
            move |event| events.send(Event::Hotkey(event)),
        );
        match started {
            Ok(hotkeys) => {
                self.hotkeys = Some(hotkeys);
                self.applied_hotkeys = Some((hold, toggle, captions));
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to start global hotkeys");
                self.message(err.to_string(), cx);
            }
        }
    }

    fn open_window(&mut self, cx: &mut App) {
        match ui::show(self.window, cx) {
            Ok(window) => self.window = Some(window),
            Err(err) => tracing::error!("can't open the window: {err:#}"),
        }
    }

    fn open_settings_captions(&mut self, cx: &mut App) {
        match ui::show_settings_captions(self.window, cx) {
            Ok(window) => self.window = Some(window),
            Err(err) => tracing::error!("can't open settings captions: {err:#}"),
        }
    }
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

fn should_record_failed_dictation(audio: &[u8]) -> bool {
    audio.len() >= MIN_FAILED_AUDIO_BYTES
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

#[derive(Debug, PartialEq, Eq)]
enum ClassifiedOutcome {
    SilentEmpty,
    Text(String),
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
    result: Result<String, provider::Error>,
    audio: &[u8],
    keeps_failed_audio: bool,
) -> ClassifiedOutcome {
    match result {
        Ok(text) if text.trim().is_empty() => {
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
        Ok(text) => ClassifiedOutcome::Text(text),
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
        return true;
    }
    false
}

fn paste_error_message(err: &paste::Error) -> String {
    match err {
        paste::Error::WindowChanged => "Window changed — text copied".into(),
        paste::Error::Elevated => "Couldn't paste here — text copied".into(),
        _ => format!("Couldn't paste: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use tokio::sync::oneshot;

    use super::{
        ActiveCaptionConfig, ActiveJob, CaptionsStopReason, ClassifiedOutcome, Job,
        apply_session_limit, classify_outcome, format_elapsed, join_transcript,
        paste_error_message, should_record_failed_dictation, should_show_interim, take_if_ended,
        upgrade_stop_reason,
    };
    use crate::audio::{BYTES_PER_SECOND, CHUNK_BYTES};
    use crate::config::Config;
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
        let other = paste::Error::Clipboard(arboard::Error::ContentNotAvailable);
        assert!(paste_error_message(&other).starts_with("Couldn't paste: "));
    }

    #[test]
    fn empty_transcript_with_speech_becomes_retryable_failure() {
        let empty_failure = ClassifiedOutcome::Failed {
            category: "empty",
            message: "Didn't catch anything".into(),
        };
        let tap = vec![0u8; BYTES_PER_SECOND / 2];
        assert_eq!(
            classify_outcome(Ok(String::new()), &tap, true),
            ClassifiedOutcome::SilentEmpty
        );
        // A second or more is kept for Retry even when the speech check heard nothing...
        let long_hold = vec![0u8; BYTES_PER_SECOND];
        assert_eq!(
            classify_outcome(Ok(String::new()), &long_hold, true),
            empty_failure
        );
        // ...unless its recording wouldn't be saved, which would leave an entry with no Retry.
        assert_eq!(
            classify_outcome(Ok(String::new()), &long_hold, false),
            ClassifiedOutcome::SilentEmpty
        );

        // Short, but with speech above the quiet start.
        let loud_sample = 6_000_i16.to_le_bytes();
        let mut audible = vec![0u8; CHUNK_BYTES];
        for _ in 0..(CHUNK_BYTES * 3 / 2) {
            audible.extend_from_slice(&loud_sample);
        }
        assert_eq!(
            classify_outcome(Ok("   ".into()), &audible, false),
            empty_failure
        );
    }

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
    fn short_failed_taps_skip_history_while_longer_recordings_are_kept() {
        assert!(!should_record_failed_dictation(&vec![0u8; CHUNK_BYTES]));
        assert!(should_record_failed_dictation(&vec![0u8; CHUNK_BYTES * 2]));
    }
}
