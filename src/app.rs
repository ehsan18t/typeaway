//! Owns the running app: reacts to hotkeys, tray actions and transcription results.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use global_hotkey::GlobalHotKeyEvent;
use gpui_kit::{AnyWindowHandle, App, Global, SharedString, WindowHandle};
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tray_icon::menu::{MenuEvent, MenuId};

use crate::audio::{CHUNK_BYTES, Chunk, Recorder};
use crate::config::Config;
use crate::hotkeys::Hotkeys;
use crate::pill::{self, Pill, State};
use crate::provider::{self, Outcome, Provider};
use crate::session::{Command, Input, Session};
use crate::tray::{Action, Tray};
use crate::{keys, paste, settings_ui};

/// How long a message such as an error stays on screen.
const MESSAGE_DURATION: Duration = Duration::from_secs(4);

pub enum Event {
    Hotkey(GlobalHotKeyEvent),
    Menu(MenuId),
    /// Settings gained (true) or lost focus. Its shortcut fields need the hotkeys' keys.
    SettingsActive(bool),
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

pub fn start(cx: &mut App) -> anyhow::Result<()> {
    keys::init()?;
    let mut config = Config::load()?;
    config.key = keys::load(config.provider().id())?;
    let needs_key = config.key.is_none();
    cx.set_global(config);

    let (sender, mut receiver) = mpsc::unbounded_channel();
    let events = Events(sender);
    cx.set_global(events.clone());
    let hotkey_events = events.clone();
    GlobalHotKeyEvent::set_event_handler(Some(move |event| {
        hotkey_events.send(Event::Hotkey(event));
    }));
    let menu_events = events.clone();
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        menu_events.send(Event::Menu(event.id));
    })));

    let mut controller = Controller {
        runtime: tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?,
        events,
        tray: Tray::new()?,
        hotkeys: Hotkeys::new()?,
        session: Session::default(),
        recorder: None,
        task: None,
        pill: None,
        message_id: 0,
        settings: None,
        target: None,
        last_audio: Vec::new(),
        last_text: None,
    };
    controller.apply_hotkeys(cx);
    if needs_key {
        controller.open_settings(cx);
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
    hotkeys: Hotkeys,
    session: Session,
    recorder: Option<Recorder>,
    task: Option<JoinHandle<()>>,
    pill: Option<WindowHandle<Pill>>,
    /// Bumped on every pill change, so a stale timer doesn't hide a newer state.
    message_id: u64,
    settings: Option<AnyWindowHandle>,
    /// Where the current dictation should be pasted; `None` when it wasn't started by a hotkey.
    target: Option<paste::Target>,
    last_audio: Vec<u8>,
    last_text: Option<String>,
}

impl Controller {
    fn handle(&mut self, event: Event, cx: &mut App) {
        match event {
            Event::Hotkey(event) => {
                if let Some(input) = self.hotkeys.input(event) {
                    self.input(input, cx);
                }
            }
            Event::Menu(id) => match self.tray.action(&id) {
                Some(Action::PasteLast) => {
                    if let Some(text) = self.last_text.clone() {
                        self.paste(text, None);
                    }
                }
                Some(Action::Retry) => self.input(Input::Retry, cx),
                Some(Action::Settings) => self.open_settings(cx),
                Some(Action::Quit) => cx.quit(),
                None => {}
            },
            Event::SettingsActive(true) => {
                tracing::debug!("settings active; hotkeys paused");
                if let Err(err) = self.hotkeys.clear() {
                    tracing::warn!("pausing hotkeys: {err}");
                }
            }
            Event::SettingsActive(false) => {
                tracing::debug!("settings inactive; hotkeys restored");
                self.apply_hotkeys(cx);
            }
            Event::Interim(text) => {
                if matches!(self.session, Session::Holding | Session::Toggled) {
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
                // Dropping the recorder closes the audio channel, which ends the Gemini turn.
                self.recorder = None;
                self.show(State::Transcribing, cx);
            }
            Some(Command::Abort) => {
                self.recorder = None;
                if let Some(task) = self.task.take() {
                    task.abort();
                }
                self.hotkeys.listen_for_cancel(false);
                self.hide(cx);
            }
            Some(Command::Retry) => self.retry(cx),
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
        self.transcribe(provider, request, audio);
        self.show(State::Listening(SharedString::default()), cx);
    }

    fn retry(&mut self, cx: &mut App) {
        if self.last_audio.is_empty() {
            return self.fail("Nothing to retry yet".into(), cx);
        }
        let Some((provider, request)) = self.request(cx) else {
            return;
        };
        let (chunks, audio) = mpsc::unbounded_channel();
        for chunk in self.last_audio.chunks(CHUNK_BYTES) {
            chunks.send(chunk.to_vec()).ok();
        }
        drop(chunks);
        self.target = None;
        self.transcribe(provider, request, audio);
        self.show(State::Transcribing, cx);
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
        self.hotkeys.listen_for_cancel(true);
    }

    fn ended(&mut self, outcome: Outcome, cx: &mut App) {
        if self.session.is_idle() {
            return; // cancelled
        }
        self.session.handle(Input::Ended);
        self.recorder = None;
        self.task = None;
        self.hotkeys.listen_for_cancel(false);
        if !outcome.audio.is_empty() {
            self.last_audio = outcome.audio;
        }
        match outcome.result {
            Ok(text) if text.trim().is_empty() => self.message("Didn't catch anything".into(), cx),
            Ok(text) => {
                self.last_text = Some(text.clone());
                self.paste(text, self.target);
            }
            Err(err) => {
                tracing::warn!("transcription failed: {err}");
                self.message(format!("{err} · Retry is in the tray menu"), cx);
            }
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
        if let Some(handle) = self.pill.take() {
            pill::close(handle, cx);
        }
    }

    fn apply_hotkeys(&mut self, cx: &mut App) {
        let config = cx.global::<Config>();
        let result = self.hotkeys.set(&config.hold_hotkey, &config.toggle_hotkey);
        if let Err(err) = result {
            self.message(err.to_string(), cx);
        }
    }

    fn open_settings(&mut self, cx: &mut App) {
        let activated = self.settings.is_some_and(|window| {
            window
                .update(cx, |_, window, _| window.activate_window())
                .is_ok()
        });
        if activated {
            return;
        }
        match settings_ui::open(cx) {
            Ok(window) => self.settings = Some(window),
            Err(err) => tracing::error!("can't open settings: {err:#}"),
        }
    }
}
