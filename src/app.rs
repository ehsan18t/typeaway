//! Owns the running app: reacts to hotkeys, tray actions and transcription results.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use gpui_kit::{AnyWindowHandle, App, Global, SharedString, WindowHandle};
use interprocess::local_socket::Listener;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tray_icon::menu::{MenuEvent, MenuId};
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

use crate::audio::{BYTES_PER_SECOND, CHUNK_BYTES, Chunk, Recorder};
use crate::config::{Config, Overlay};
use crate::history::{self, History, Transcript};
use crate::hotkeys::Hotkeys;
use crate::pill::{self, Pill, State};
use crate::provider::{self, Outcome, Provider};
use crate::session::{Command, Input, Session};
use crate::tray::{Action, Tray};
use crate::{instance, keys, paste, ui};

/// How long a message such as an error stays on screen.
const MESSAGE_DURATION: Duration = Duration::from_secs(4);

pub enum Event {
    Hotkey(Input),
    Menu(MenuId),
    OpenWindow,
    /// Transcribe a saved recording from History again.
    RetryEntry(u64),
    /// A shortcut field started (true) or stopped recording. It needs the hotkeys' keys.
    RecordingShortcut(bool),
    Interim(String),
    Ended(Outcome),
    Pasted(Result<(), paste::Error>),
    HideMessage(u64),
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

/// `instance` is this copy's claim from [`instance::claim`]; a later launch opens the window.
pub fn start(cx: &mut App, instance: Listener) -> anyhow::Result<()> {
    keys::init()?;
    let mut config = Config::load()?;
    config.key = keys::load(config.provider().id())?;
    let needs_key = config.key.is_none();
    let mut history = History::load()?;
    history.prune(config.history_retention)?;
    cx.set_global(config);
    cx.set_global(history);

    let (sender, mut receiver) = mpsc::unbounded_channel();
    let events = Events(sender);
    cx.set_global(events.clone());
    let menu_events = events.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        menu_events.send(Event::Menu(event.id));
    })));
    let tray_events = events.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            tray_events.send(Event::OpenWindow);
        }
    }));
    let launch_events = events.clone();
    instance::watch(instance, move || launch_events.send(Event::OpenWindow));

    let mut controller = Controller {
        runtime: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?,
        events,
        tray: Tray::new()?,
        hotkeys: None,
        session: Session::default(),
        recorder: None,
        task: None,
        pill: None,
        message_id: 0,
        window: None,
        target: None,
        last_audio: Vec::new(),
        job: Job::Dictation,
        last_entry: None,
        last_text: None,
    };
    controller.apply_hotkeys(cx);
    if needs_key {
        controller.open_window(cx);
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
    /// `None` while a shortcut is being recorded, or when the keyboard can't be watched.
    hotkeys: Option<Hotkeys>,
    session: Session,
    recorder: Option<Recorder>,
    task: Option<JoinHandle<()>>,
    pill: Option<WindowHandle<Pill>>,
    /// Bumped on every pill change, so a stale timer doesn't hide a newer state.
    message_id: u64,
    window: Option<AnyWindowHandle>,
    /// Where the current dictation should be pasted; `None` when it wasn't started by a hotkey.
    target: Option<paste::Target>,
    /// What the running transcription is for.
    job: Job,
    last_audio: Vec<u8>,
    /// The History entry of the last dictation, if it was kept.
    last_entry: Option<u64>,
    last_text: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Job {
    /// A new dictation: keep it in History and paste it.
    Dictation,
    /// The tray's Retry last: update its entry and paste.
    RetryLast,
    /// A retry from History: update that entry; the window shows the text.
    RetryEntry(u64),
}

impl Controller {
    fn handle(&mut self, event: Event, cx: &mut App) {
        match event {
            Event::Hotkey(input) => self.input(input, cx),
            Event::OpenWindow => self.open_window(cx),
            Event::RetryEntry(id) => self.retry_entry(id, cx),
            Event::Menu(id) => match self.tray.action(&id) {
                Some(Action::Open) => self.open_window(cx),
                Some(Action::PasteLast) => {
                    if let Some(text) = self.last_text.clone() {
                        self.paste(text, None);
                    }
                }
                Some(Action::Retry) => self.input(Input::Retry, cx),
                Some(Action::Quit) => cx.quit(),
                None => {}
            },
            Event::RecordingShortcut(true) => {
                tracing::debug!("recording a shortcut; hotkeys paused");
                self.hotkeys = None;
            }
            Event::RecordingShortcut(false) => {
                tracing::debug!("shortcut recorded; hotkeys restored");
                self.apply_hotkeys(cx);
            }
            Event::Interim(text) => {
                let recording = matches!(self.session, Session::Holding | Session::Toggled);
                if recording && cx.global::<Config>().overlay == Overlay::Live {
                    self.show(State::Listening(text.into()), cx);
                }
            }
            Event::Ended(outcome) => self.ended(outcome, cx),
            Event::Pasted(Ok(())) => {
                if self.session.is_idle() {
                    self.hide(cx);
                }
            }
            Event::Pasted(Err(err)) => self.message(format!("Couldn't paste: {err}"), cx),
            Event::HideMessage(id) => {
                if id == self.message_id {
                    self.hide(cx);
                }
            }
        }
    }

    fn input(&mut self, input: Input, cx: &mut App) {
        match self.session.handle(input) {
            Some(Command::Start) => self.start(cx),
            Some(Command::Stop) => {
                // Dropping the recorder closes the audio channel, which ends the turn.
                self.recorder = None;
                // The overlay is only for while the user speaks; the text arrives by pasting.
                self.hide(cx);
            }
            Some(Command::Abort) => {
                self.recorder = None;
                if let Some(task) = self.task.take() {
                    task.abort();
                }
                self.hide(cx);
            }
            Some(Command::Retry) => {
                if self.last_audio.is_empty() {
                    return self.fail("Nothing to retry yet".into(), cx);
                }
                let recording = self.last_audio.clone();
                self.retry(&recording, Job::RetryLast, cx);
            }
            None => {}
        }
    }

    fn start(&mut self, cx: &mut App) {
        let Some((provider, request)) = self.request(cx) else {
            return;
        };
        let (chunks, audio) = mpsc::unbounded_channel();
        match Recorder::start(&cx.global::<Config>().microphone, chunks) {
            Ok(recorder) => self.recorder = Some(recorder),
            Err(err) => return self.fail(err.to_string(), cx),
        }
        self.target = paste::Target::focused();
        self.job = Job::Dictation;
        self.transcribe(provider, request, audio);
        if cx.global::<Config>().overlay != Overlay::Off {
            self.show(State::Listening(SharedString::default()), cx);
        }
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
            Err(err) => self.message(format!("Can't read the recording: {err}"), cx),
        }
    }

    fn retry(&mut self, recording: &[u8], job: Job, cx: &mut App) {
        let Some((provider, request)) = self.request(cx) else {
            return;
        };
        let (chunks, audio) = mpsc::unbounded_channel();
        for chunk in recording.chunks(CHUNK_BYTES) {
            chunks.send(chunk.to_vec()).ok();
        }
        drop(chunks);
        self.target = None;
        self.job = job;
        self.transcribe(provider, request, audio);
        // Nothing is being said, so without this a retry would look like it did nothing.
        if cx.global::<Config>().overlay != Overlay::Off {
            self.show(State::Transcribing, cx);
        }
    }

    fn request(&mut self, cx: &mut App) -> Option<(&'static dyn Provider, provider::Request)> {
        let config = cx.global::<Config>();
        let provider = config.provider();
        let Some(key) = config.key.clone() else {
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

    fn transcribe(
        &mut self,
        provider: &'static dyn Provider,
        request: provider::Request,
        audio: UnboundedReceiver<Chunk>,
    ) {
        let events = self.events.clone();
        self.task = Some(self.runtime.spawn(async move {
            let interim = events.clone();
            let on_interim = Box::new(move |text| interim.send(Event::Interim(text)));
            let outcome = provider::transcribe(provider, request, audio, on_interim).await;
            events.send(Event::Ended(outcome));
        }));
    }

    fn ended(&mut self, outcome: Outcome, cx: &mut App) {
        if self.session.is_idle() {
            return; // cancelled
        }
        self.session.handle(Input::Ended);
        self.recorder = None;
        self.task = None;
        #[allow(
            clippy::cast_precision_loss,
            reason = "recordings are far below 2^52 bytes"
        )]
        let seconds = outcome.audio.len() as f64 / BYTES_PER_SECOND as f64;
        let result = match outcome.result {
            Ok(text) if text.trim().is_empty() => {
                return self.message("Didn't catch anything".into(), cx);
            }
            Ok(text) => Ok(text),
            Err(err) => {
                tracing::warn!("transcription failed: {err}");
                Err(err.to_string())
            }
        };
        let transcript = match &result {
            Ok(text) => Transcript::Text(text.clone()),
            Err(err) => Transcript::Failed(err.clone()),
        };
        match self.job {
            Job::Dictation => {
                self.last_entry = history::record(cx, transcript, &outcome.audio, seconds);
                self.last_audio = outcome.audio;
            }
            Job::RetryLast => match self.last_entry {
                Some(id) => history::retried(cx, id, transcript),
                None => {
                    self.last_entry = history::record(cx, transcript, &outcome.audio, seconds);
                }
            },
            Job::RetryEntry(id) => history::retried(cx, id, transcript),
        }
        match result {
            Ok(text) => {
                self.last_text = Some(text.clone());
                if let Job::RetryEntry(_) = self.job {
                    self.hide(cx);
                } else {
                    self.paste(text, self.target);
                }
            }
            Err(err) => self.message(format!("{err} · You can retry it from History"), cx),
        }
    }

    fn fail(&mut self, message: String, cx: &mut App) {
        self.session.handle(Input::Ended);
        self.message(message, cx);
    }

    fn paste(&self, text: String, target: Option<paste::Target>) {
        let events = self.events.clone();
        thread::spawn(move || events.send(Event::Pasted(paste::paste(&text, target))));
    }

    fn show(&mut self, state: State, cx: &mut App) {
        self.message_id += 1;
        match self.pill {
            Some(handle) => pill::set(handle, state, cx),
            None => match pill::open(state, cx) {
                Ok(handle) => self.pill = Some(handle),
                Err(err) => tracing::error!("can't show the overlay: {err:#}"),
            },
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
        if let Some(handle) = self.pill {
            pill::hide(handle, cx);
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
            Err(err) => self.message(err.to_string(), cx),
        }
    }

    fn open_window(&mut self, cx: &mut App) {
        match ui::show(self.window, cx) {
            Ok(window) => self.window = Some(window),
            Err(err) => tracing::error!("can't open the window: {err:#}"),
        }
    }
}
