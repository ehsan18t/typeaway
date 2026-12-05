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
use crate::config::{self, Config, Overlay};
use crate::history::{self, History, Transcript};
use crate::hotkeys::Hotkeys;
use crate::pill::{self, Pill, State};
use crate::provider::{self, Outcome, Provider};
use crate::session::{Command, Input, Session};
use crate::tray::{Action, Tray};
use crate::tray_menu::{self, TrayMenu};
use crate::{instance, keys, os_window, paste, ui};

/// How long a message such as an error stays on screen.
const MESSAGE_DURATION: Duration = Duration::from_secs(4);
/// How long after starting or a dictation the app counts as idle.
const IDLE_AFTER: Duration = Duration::from_secs(30);
/// Maximum length of a single recording session, matching the Gemini Live API cap.
const SESSION_LIMIT: Duration = Duration::from_mins(10);

pub enum Event {
    Hotkey(Input),
    Menu(MenuId),
    OpenWindow,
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
        session: Session::default(),
        level: 0.,
        next_job_id: 0,
        active: None,
        pill: None,
        menu: None,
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
    session: Session,
    /// The microphone level of the dictation being recorded.
    level: f32,
    next_job_id: u64,
    active: Option<ActiveJob>,
    pill: Option<WindowHandle<Pill>>,
    menu: Option<WindowHandle<TrayMenu>>,
    /// Bumped on every pill change, so a stale timer doesn't hide a newer state.
    message_id: u64,
    window: Option<AnyWindowHandle>,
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
    }

    fn react(&mut self, event: Event, cx: &mut App) {
        match event {
            Event::Hotkey(input) => self.input(input, cx),
            Event::OpenWindow => self.open_window(cx),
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
            Event::Pasted(job_id, Ok(())) => {
                tracing::info!(job_id, outcome = "shortcut_sent", "paste finished");
            }
            Event::Pasted(job_id, Err(err)) => {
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
            Event::HideMessage(id) => {
                if id == self.message_id {
                    self.hide(cx);
                }
            }
            Event::HistoryChanged => self.mark_waiting(cx),
            Event::Idle(id) => {
                if id == self.message_id && self.session.is_idle() {
                    os_window::release_idle_memory();
                }
            }
            Event::ConfigChanged => self.show_choices(false, cx),
            Event::TrayMenu => self.show_menu(cx),
        }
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
        let Some((provider, request)) = self.request(cx) else {
            return;
        };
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
            language: (!config.language.is_empty()).then(|| config.language.clone()),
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
        let result = match classify_outcome(outcome.result, &outcome.audio) {
            ClassifiedOutcome::SilentEmpty => {
                tracing::info!(
                    job_id,
                    kind = ?job.kind,
                    empty = true,
                    audio_secs = seconds,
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
            Job::Dictation => history::record(cx, transcript, &outcome.audio, seconds),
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
        if let Some(handle) = self.pill {
            if pill::set(handle, state.clone(), cx) {
                return;
            }
            self.pill = None;
        }
        match pill::open(state, cx) {
            Ok(handle) => self.pill = Some(handle),
            Err(err) => tracing::error!("can't show the overlay: {err:#}"),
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
        if let Err(err) = self
            .tray
            .show_choices(cx.global::<Config>(), &self.microphones)
        {
            tracing::warn!(error = %err, "can't update the tray menu");
        }
    }

    fn menu_action(&mut self, id: &MenuId, cx: &mut App) {
        match self.tray.action(id) {
            Some(Action::Open) => self.open_window(cx),
            Some(Action::Quit) => {
                tracing::info!("quit requested");
                cx.quit();
            }
            Some(Action::Microphone(id)) => config::update(cx, |c| c.microphone = id),
            Some(Action::Model(id)) => config::update(cx, |c| c.model = id.into()),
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
        let events = self.events.clone();
        let started = Hotkeys::start(
            config.hold_keys.clone(),
            config.toggle_keys.clone(),
            move |input| events.send(Event::Hotkey(input)),
        );
        match started {
            Ok(hotkeys) => self.hotkeys = Some(hotkeys),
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

/// Keeps an empty transcription as a retryable failure when the recording actually held speech,
/// while letting silent accidental taps pass without polluting History.
fn classify_outcome(result: Result<String, provider::Error>, audio: &[u8]) -> ClassifiedOutcome {
    match result {
        Ok(text) if text.trim().is_empty() => {
            if audio::has_speech(audio) {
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
    use std::time::Instant;

    use tokio::sync::oneshot;

    use super::{
        ActiveJob, ClassifiedOutcome, Job, apply_session_limit, classify_outcome,
        paste_error_message, should_show_interim, take_if_ended,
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
        let silent = vec![0u8; BYTES_PER_SECOND];
        assert_eq!(
            classify_outcome(Ok(String::new()), &silent),
            ClassifiedOutcome::SilentEmpty
        );

        let loud_sample = 6_000_i16.to_le_bytes();
        let mut audible = Vec::with_capacity(CHUNK_BYTES * 3);
        for _ in 0..(CHUNK_BYTES * 3 / 2) {
            audible.extend_from_slice(&loud_sample);
        }
        assert_eq!(
            classify_outcome(Ok("   ".into()), &audible),
            ClassifiedOutcome::Failed {
                category: "empty",
                message: "Didn't catch anything".into(),
            }
        );
    }
}
