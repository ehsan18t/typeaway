//! Owns the running app: reacts to hotkeys, tray actions and transcription results.

mod captions;
mod dictation;

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{AnyWindowHandle, App, Global, WindowHandle};
use interprocess::local_socket::Listener;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{self, UnboundedSender};
use tray_icon::menu::{MenuEvent, MenuId};
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

use crate::audio;
use crate::captions::{self as captions_overlay, Captions};
use crate::choice::{language_values, resolve_language_selection};
use crate::config::{self, Config};
use crate::history::History;
use crate::hotkeys::{HotkeyEvent, Hotkeys, Shortcut};
use crate::os_window::{self, PhysicalRect};
use crate::pill::{self, Pill, State};
use crate::provider::{self, CaptionUpdate, Outcome};
use crate::session::Session;
use crate::tray::menu::{self as tray_menu, TrayMenu};
use crate::tray::{Action, Tray};
use crate::{instance, keys, paste, ui};

use self::captions::{CaptionsSession, OpenedLoopbackStream, PendingCaptionsStart};
use self::dictation::ActiveJob;

/// How long a message such as an error stays on screen.
const MESSAGE_DURATION: Duration = Duration::from_secs(4);
/// How long after starting or a dictation the app counts as idle.
const IDLE_AFTER: Duration = Duration::from_secs(30);

pub enum Event {
    Hotkey(HotkeyEvent),
    Menu(MenuId),
    OpenWindow,
    Quit,
    ToggleCaptions,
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
    /// The app has been idle this long, unless newer activity bumped `idle_id`.
    Idle(u64),
    ConfigChanged,
    /// The tray icon was right-clicked.
    TrayMenu,
    CaptionsUpdate(u64, CaptionUpdate),
    CaptionsAudio(u64, u64, f32),
    CaptionsEnded(u64, Result<(), provider::Error>),
    LoopbackOpened(u64, u64, Result<OpenedLoopbackStream, audio::Error>),
    LoopbackFailed(u64, u64, audio::Error),
    CaptionsTick(u64),
    CaptionsDrainTimeout(u64),
    CaptionsMoved,
    RetryCaptionsDevice,
    UseDefaultCaptionsDevice,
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

/// Error from the OS credential store (e.g. no Secret Service daemon on Linux), shown in Setup
/// until a key save or load succeeds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeyStoreError(pub Option<String>);

impl Global for KeyStoreError {}

pub fn key_store_setup_message(err: &keyring_core::Error) -> String {
    #[cfg(target_os = "linux")]
    {
        format!(
            "Couldn't reach your system keychain ({err}). Start a Secret Service daemon (such as \
             GNOME Keyring or KWallet) so Typeaway can store your API key securely."
        )
    }
    #[cfg(not(target_os = "linux"))]
    {
        format!("Couldn't access Windows Credential Manager ({err}).")
    }
}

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

fn load_startup_key(provider_id: &str) -> (Option<keys::ApiKey>, Option<String>) {
    if let Err(err) = keys::init() {
        tracing::warn!(error = %err, "credential store unavailable at startup");
        return (None, Some(key_store_setup_message(&err)));
    }
    match keys::load(provider_id) {
        Ok(key) => (key, None),
        Err(err) => {
            tracing::warn!(error = %err, "loading saved API key failed at startup");
            (None, Some(key_store_setup_message(&err)))
        }
    }
}

/// `instance` is this copy's claim from [`instance::claim`]; a later launch opens the window.
pub fn start(cx: &mut App, instance: Listener) -> anyhow::Result<()> {
    let (mut config, config_warning) = Config::load_or_recover()?;
    crate::logging::set_debug(config.debug_logging);
    let (key, key_store_error) = load_startup_key(config.provider().id());
    config.key = key;
    let needs_key = config.key.is_none();
    let (mut history, history_warning) = History::load_or_recover()?;
    history.prune_and_save(config.history_retention)?;
    cx.set_global(config);
    ui::sync_theme(None, cx);
    cx.set_global(history);
    cx.set_global(Activity::Idle);
    cx.set_global(CaptionsActive(false));
    cx.set_global(KeyStoreError(key_store_error));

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
        pending_captions: None,
        next_captions_id: 0,
        pending_paste_message: None,
        pending_captions_message: None,
        active_job_notice: None,
        message_id: 0,
        idle_id: 0,
        window: None,
    };
    cx.set_global(Tokio(controller.runtime.handle().clone()));
    controller.apply_hotkeys(cx);
    controller.mark_waiting(cx);
    if Tray::USES_NATIVE_MENU {
        controller.show_choices(true, cx);
    }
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
    pending_captions: Option<PendingCaptionsStart>,
    next_captions_id: u64,
    /// Paste error deferred while a new dictation owns the pill, shown once dictation ends.
    pending_paste_message: Option<String>,
    /// Captions status/error deferred while dictation owns the pill, shown once dictation ends.
    pending_captions_message: Option<String>,
    /// Notice currently displayed for a finished dictation (`(job_id, message_id, text)`), so a
    /// paste failure for the same job combines with it instead of overwriting it.
    active_job_notice: Option<(u64, u64, String)>,
    /// Bumped on every pill change, so a stale timer doesn't hide a newer state.
    message_id: u64,
    /// Bumped on activity and idle scheduling, so stale `Idle` timers never trim memory early.
    idle_id: u64,
    window: Option<AnyWindowHandle>,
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
        let captions_active = self.captions_active();
        if cx.global::<CaptionsActive>().0 != captions_active {
            cx.set_global(CaptionsActive(captions_active));
        }
    }

    fn captions_active(&self) -> bool {
        self.captions.is_some()
            || self
                .pending_captions
                .as_ref()
                .is_some_and(PendingCaptionsStart::has_carry)
    }

    fn react(&mut self, event: Event, cx: &mut App) {
        match event {
            Event::Hotkey(HotkeyEvent::Dictation(input)) => self.input(input, cx),
            Event::Hotkey(HotkeyEvent::CaptionsToggle) | Event::ToggleCaptions => {
                self.toggle_captions(cx);
            }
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
            Event::Interim(job_id, text) => self.on_interim(job_id, text, cx),
            Event::Level(job_id, level) => self.on_level(job_id, level),
            Event::Ended(job_id, outcome) => self.ended(job_id, outcome, cx),
            Event::MicFailed(job_id, err) => self.on_mic_failed(job_id, &err, cx),
            Event::SessionLimit(job_id) => self.on_session_limit(job_id, cx),
            Event::Pasted(job_id, result) => self.on_pasted(job_id, result, cx),
            Event::HideMessage(id) => {
                if id == self.message_id {
                    self.hide(cx);
                }
            }
            Event::HistoryChanged => self.mark_waiting(cx),
            Event::Idle(id) => {
                if id == self.idle_id
                    && self.session.is_idle()
                    && self.captions.is_none()
                    && self.pending_captions.is_none()
                {
                    os_window::release_idle_memory();
                }
            }
            Event::ConfigChanged => self.on_config_changed(cx),
            Event::TrayMenu => self.show_menu(cx),
            Event::CaptionsUpdate(id, update) => self.on_captions_update(id, update, cx),
            Event::CaptionsAudio(id, generation, raw_dbfs) => {
                self.on_captions_audio(id, generation, raw_dbfs, cx);
            }
            Event::CaptionsEnded(id, result) => self.on_captions_ended(id, Some(result), cx),
            Event::CaptionsDrainTimeout(id) => self.on_captions_ended(id, None, cx),
            Event::LoopbackOpened(id, generation, result) => {
                self.on_loopback_opened(id, generation, result, cx);
            }
            Event::LoopbackFailed(id, generation, err) => {
                self.on_loopback_failed(id, generation, &err, cx);
            }
            Event::CaptionsTick(id) => self.on_captions_tick(id, cx),
            Event::CaptionsMoved => self.reposition_pill(cx),
            Event::RetryCaptionsDevice => self.retry_captions_device(cx),
            Event::UseDefaultCaptionsDevice => self.use_default_captions_device(cx),
        }
    }

    fn request_quit(&mut self, cx: &mut App) {
        tracing::info!("quit requested");
        if self.captions.is_some() || self.pending_captions.is_some() {
            self.stop_captions_for_quit(cx);
        } else {
            cx.quit();
        }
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
        if !self.captions_active() {
            return None;
        }
        self.captions_window
            .and_then(|h| captions_overlay::rect(h, cx))
    }

    fn reposition_pill(&self, cx: &mut App) {
        if let Some(pill) = self.pill {
            pill::reposition(pill, self.visible_captions_rect(cx), cx);
        }
    }

    fn on_config_changed(&mut self, cx: &mut App) {
        ui::sync_theme(None, cx);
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
        self.on_captions_config_changed(cx);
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
            && let Some(text) = self
                .pending_paste_message
                .take()
                .or_else(|| self.pending_captions_message.take())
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
    fn release_when_idle(&mut self, cx: &mut App) {
        self.idle_id += 1;
        let id = self.idle_id;
        let events = self.events.clone();
        cx.spawn(async move |cx| {
            cx.background_executor().timer(IDLE_AFTER).await;
            events.send(Event::Idle(id));
        })
        .detach();
    }

    /// Shows the current microphone and model in the tray, listing microphones afresh when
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
            Some(Action::Quit) => self.request_quit(cx),
            Some(Action::ToggleCaptions) => {
                self.toggle_captions(cx);
                let _ = self.tray.set_captions_active(
                    self.captions.as_ref().is_some_and(|s| !s.is_stopping())
                        || self.pending_captions.is_some(),
                );
            }
            Some(Action::Microphone(id)) => config::update(cx, |c| c.microphone = id),
            Some(Action::Model(id)) => config::update(cx, |c| c.model = id.into()),
            Some(Action::Formatting(mode)) => config::update(cx, |c| c.set_formatting(mode)),
            Some(Action::Language(code)) => {
                let previous = cx.global::<Config>().languages.clone();
                let mut next = language_values(&previous);
                match next.iter().position(|value| *value == code) {
                    Some(at) => _ = next.remove(at),
                    None => next.push(code.into()),
                }
                let languages = resolve_language_selection(&previous, &next);
                config::update(cx, |c| c.set_languages(languages));
            }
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
}
