//! The app window: Home, History and Settings, switched in the title bar.
//!
//! The window is created once, and closing or minimizing it hides it in the tray (see
//! `os_window`). Opening it again shows the same window, instantly.

mod history;
mod home;
mod segmented;
mod settings;
mod setup;
mod title_bar;

use std::collections::HashSet;
use std::time::Duration;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::setting::{SelectIndex, SettingsState};
use gpui_kit::component::{ActiveTheme as _, Theme, ThemeMode, ThemeRegistry, TitleBar, v_flex};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, Focusable as _,
    InteractiveElement as _, IntoElement, KeyBinding, ParentElement as _, Render, SharedString,
    Styled as _, Subscription, Task, Window, WindowBounds, WindowOptions, actions, div, px, size,
};

use crate::app::{Activity, CaptionsActive, KeyStoreError, Tokio};
use crate::config::{Config, LIVE_CAPTIONS_SUPPORTED, ThemePreference};
use crate::history::History;
use crate::{audio, os_window};
use settings::{KeySaver, Props as SettingsProps, ShortcutRecorder};

actions!(typeaway, [FocusSearch]);

const LIGHT_THEME: &str = "Typeaway Light";
const DARK_THEME: &str = "Typeaway Dark";
const BUNDLED_THEMES: &str = include_str!("../../assets/theme.json");

/// Loads the app's bundled light and dark themes and shortcuts. Call once at startup.
pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("ctrl-f", FocusSearch, None)]);
    ThemeRegistry::global_mut(cx)
        .load_themes_from_str(BUNDLED_THEMES)
        .expect("the bundled themes are valid");
    let themes = ThemeRegistry::global(cx).themes();
    let light = themes[&SharedString::from(LIGHT_THEME)].clone();
    let dark = themes[&SharedString::from(DARK_THEME)].clone();
    Theme::update(cx, |theme| {
        theme.light_theme = light;
        theme.dark_theme = dark;
    });
    Theme::sync_system_appearance(None, cx);
}

/// Applies the configured theme, following `window`'s (or the OS's) appearance in System mode.
pub fn sync_theme(window: Option<&Window>, cx: &mut App) {
    let target = match cx.global::<Config>().theme {
        ThemePreference::System => {
            let appearance = window.map_or_else(|| cx.window_appearance(), Window::appearance);
            ThemeMode::from(appearance)
        }
        ThemePreference::Light => ThemeMode::Light,
        ThemePreference::Dark => ThemeMode::Dark,
    };
    if Theme::global(cx).mode != target {
        Theme::change(target, None, cx);
    }
}

/// Syncs the active theme with `window` now and whenever the OS switches light/dark mode.
pub fn observe_system_theme(window: &Window, cx: &mut App) {
    sync_theme(Some(window), cx);
    window
        .observe_window_appearance(|window, cx| {
            if cx.global::<Config>().theme == ThemePreference::System {
                sync_theme(Some(window), cx);
            }
        })
        .detach();
}

/// Shows the window, creating it the first time.
pub fn show(window: Option<AnyWindowHandle>, cx: &mut App) -> anyhow::Result<AnyWindowHandle> {
    if let Some(handle) = window {
        let shown = handle.update(cx, |root, window, cx| {
            if let Ok(root) = root.downcast::<gpui_kit::base::Root>()
                && let Ok(view) = root.read(cx).view().clone().downcast::<MainView>()
            {
                view.update(cx, MainView::refresh);
            }
            os_window::show(window, cx);
        });
        if shown.is_ok() {
            return Ok(handle);
        }
    }
    open(cx)
}

fn open(cx: &mut App) -> anyhow::Result<AnyWindowHandle> {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(880.), px(620.)),
            cx,
        ))),
        window_min_size: Some(size(px(760.), px(520.))),
        ..TitleBar::window_options()
    };
    let (window, _) = gpui_kit::open_window(options, cx, |window, cx| {
        observe_system_theme(window, cx);
        let view = cx.new(|cx| MainView::new(window, cx));
        let weak = view.downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            !weak
                .update(cx, |view, cx| view.hide_to_tray(window, cx))
                .unwrap_or(false)
        });
        view
    })?;
    Ok(window)
}

/// The window's screens, in tab order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Screen {
    Home,
    History,
    Settings,
}

impl Screen {
    pub(super) const ALL: [Self; 3] = [Self::Home, Self::History, Self::Settings];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::History => "History",
            Self::Settings => "Settings",
        }
    }
}

/// Settings pages other screens link to, by their place in the Settings sidebar.
#[derive(Debug, Clone, Copy)]
enum SettingsPage {
    Captions,
    Input,
}

impl SettingsPage {
    fn index(self) -> usize {
        match self {
            Self::Captions => 2,
            Self::Input => {
                if LIVE_CAPTIONS_SUPPORTED {
                    3
                } else {
                    2
                }
            }
        }
    }
}

/// How long a copied dictation says so.
const COPIED_FOR: Duration = Duration::from_millis(1500);

struct MainView {
    screen: Screen,
    settings: Entity<SettingsState>,
    settings_page: usize,
    search: Entity<InputState>,
    /// `(id, name)` pairs, refreshed when opening the window, Settings, Input, or footer mic menu.
    microphones: Vec<(SharedString, SharedString)>,
    /// Tracks `Config::microphone` so unrelated config edits don't re-enumerate devices.
    last_microphone: String,
    /// `(id, name)` playback outputs, refreshed off the UI thread when opening Settings/Captions.
    /// `None` until the initial background scan finishes so a pinned device isn't briefly shown as
    /// disconnected.
    output_devices: Option<Vec<(SharedString, SharedString)>>,
    /// Actionable message when the captions capture backend (e.g. `PipeWire` on Linux) is absent.
    captions_unavailable: Option<SharedString>,
    /// Tracks `Config::captions_output_device` so unrelated config edits don't re-enumerate outputs.
    last_output_device: String,
    output_devices_task: Option<Task<()>>,
    /// Cached OS start-up setting, refreshed when the window opens or reopens.
    autostart: bool,
    recorder: Entity<ShortcutRecorder>,
    key_saver: Entity<KeySaver>,
    /// The dictation just copied, which says so for a moment.
    copied: Option<u64>,
    copied_reset: Option<Task<()>>,
    /// Long dictations shown in full.
    expanded: HashSet<u64>,
    /// A failed dictation whose banner was dismissed.
    dismissed: Option<u64>,
    /// First-run setup, shown on Home in place of the shortcut until it's done.
    setup: Option<setup::Step>,
    key_check: Option<setup::KeyCheck>,
    key_check_task: Option<Task<()>>,
    /// Setup's box to dictate into.
    try_it: Entity<InputState>,
    visible: bool,
    last_holding: bool,
    _subscriptions: Vec<Subscription>,
}

impl MainView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = cx.new(|cx| SettingsState::new(window, cx));
        let settings_page = settings.read(cx).selected_index().page_ix;
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search dictations"));
        let try_it = cx.new(|cx| InputState::new(window, cx).placeholder("Your words land here"));
        let recorder = cx.new(|_| ShortcutRecorder::default());
        let window_handle = window.window_handle();
        let key_saver = cx.new(|cx| KeySaver::new(cx.global::<Config>(), window_handle));
        #[allow(unused_mut, reason = "Linux appends a button-layout observer")]
        let mut subscriptions = vec![
            cx.observe_window_visibility(window, |this, _, window, cx| {
                if os_window::is_minimized(window) {
                    this.hide_to_tray(window, cx);
                }
            }),
            cx.observe_global::<Config>(|this, cx| {
                // Without a key nothing works, so setup comes back, starting at the key.
                if cx.global::<Config>().key.is_none() {
                    this.setup = Some(setup::Step::Key);
                }
                this.sync_devices_from_config(cx);
                cx.notify();
            }),
            cx.observe_global::<History>(|_, cx| cx.notify()),
            cx.observe_global::<KeyStoreError>(|_, cx| cx.notify()),
            cx.observe_global::<Activity>(|this, cx| {
                let holding = matches!(cx.global::<Activity>(), Activity::Holding(_));
                let holding_changed = holding != this.last_holding;
                this.last_holding = holding;
                if this.visible
                    && this.screen == Screen::Home
                    && (this.setup.is_none()
                        || (this.setup == Some(setup::Step::Shortcut) && holding_changed))
                {
                    cx.notify();
                }
            }),
            cx.observe(&recorder, |_, _, cx| cx.notify()),
            cx.observe(&settings, |this, settings, cx| {
                let page = settings.read(cx).selected_index().page_ix;
                if page != this.settings_page {
                    this.settings_page = page;
                    if page == SettingsPage::Input.index() {
                        this.microphones = list_microphones();
                        cx.notify();
                    } else if page == SettingsPage::Captions.index() {
                        this.refresh_output_devices(cx);
                    }
                    this.recorder.update(cx, ShortcutRecorder::cancel);
                }
            }),
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    cx.notify();
                }
            }),
            cx.subscribe(&try_it, |_, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    cx.notify();
                }
            }),
        ];
        #[cfg(target_os = "linux")]
        subscriptions.push(cx.observe_button_layout_changed(window, |_, _, cx| cx.notify()));
        let mut view = Self {
            screen: Screen::Home,
            settings,
            settings_page,
            search,
            microphones: list_microphones(),
            last_microphone: cx.global::<Config>().microphone.clone(),
            output_devices: None,
            captions_unavailable: None,
            last_output_device: cx.global::<Config>().captions_output_device.clone(),
            output_devices_task: None,
            autostart: settings::read_autostart(),
            recorder,
            key_saver,
            copied: None,
            copied_reset: None,
            expanded: HashSet::new(),
            dismissed: None,
            setup: cx
                .global::<Config>()
                .key
                .is_none()
                .then_some(setup::Step::Key),
            key_check: None,
            key_check_task: None,
            try_it,
            visible: true,
            last_holding: matches!(cx.global::<Activity>(), Activity::Holding(_)),
            _subscriptions: subscriptions,
        };
        view.refresh_output_devices(cx);
        view
    }

    fn refresh_output_devices(&mut self, cx: &mut Context<Self>) {
        if !LIVE_CAPTIONS_SUPPORTED {
            return;
        }
        let scan = cx.global::<Tokio>().0.spawn_blocking(list_output_devices);
        self.output_devices_task = Some(cx.spawn(async move |this, cx| {
            if let Ok((devices, unavailable)) = scan.await {
                let _ = this.update(cx, |main, cx| {
                    main.output_devices = Some(devices);
                    main.captions_unavailable = unavailable;
                    main.output_devices_task = None;
                    cx.notify();
                });
            }
        }));
    }

    fn sync_devices_from_config(&mut self, cx: &mut Context<Self>) {
        let (mic_changed, out_changed) = {
            let config = cx.global::<Config>();
            let mic =
                (config.microphone != self.last_microphone).then(|| config.microphone.clone());
            let out = (config.captions_output_device != self.last_output_device)
                .then(|| config.captions_output_device.clone());
            (mic, out)
        };
        if let Some(mic) = mic_changed {
            self.last_microphone = mic;
            if !self.last_microphone.is_empty()
                && !self
                    .microphones
                    .iter()
                    .any(|(id, _)| id.as_ref() == self.last_microphone.as_str())
            {
                self.microphones = list_microphones();
            }
        }
        if let Some(out) = out_changed {
            self.last_output_device = out;
            if !self.last_output_device.is_empty()
                && self.output_devices.as_ref().is_none_or(|devices| {
                    !devices
                        .iter()
                        .any(|(id, _)| id.as_ref() == self.last_output_device.as_str())
                })
            {
                self.refresh_output_devices(cx);
            }
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.visible = true;
        self.microphones = list_microphones();
        self.refresh_output_devices(cx);
        self.autostart = settings::read_autostart();
        cx.notify();
    }

    pub(super) fn refresh_autostart(&mut self, cx: &mut Context<Self>) {
        self.autostart = settings::read_autostart();
        cx.notify();
    }

    pub(super) fn output_device_name(&self, id: &str) -> Option<&str> {
        self.output_devices
            .as_deref()?
            .iter()
            .find(|(dev_id, _)| dev_id.as_ref() == id)
            .map(|(_, name)| name.as_ref())
    }

    pub(super) fn hide_to_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.visible = false;
        self.recorder.update(cx, ShortcutRecorder::cancel);
        self.key_saver
            .update(cx, |saver, cx| saver.flush(Some(window), cx));
        if os_window::can_hide(window) {
            os_window::hide(window, cx);
            if !cx.global::<CaptionsActive>().0 {
                os_window::release_idle_memory();
            }
            true
        } else {
            false
        }
    }

    pub(super) fn go(&mut self, screen: Screen, cx: &mut Context<Self>) {
        self.screen = screen;
        if screen == Screen::Settings {
            self.microphones = list_microphones();
            self.refresh_output_devices(cx);
        }
        self.recorder.update(cx, ShortcutRecorder::cancel);
        cx.notify();
    }

    fn open_settings(&mut self, page: SettingsPage, window: &mut Window, cx: &mut Context<Self>) {
        self.go(Screen::Settings, cx);
        self.settings_page = page.index();
        let index = SelectIndex {
            page_ix: page.index(),
            group_ix: None,
        };
        self.settings.update(cx, |state, cx| {
            state.set_query("", window, cx);
            state.set_selected_index(index, cx);
        });
    }

    /// Saves the key as typed, then asks the provider whether it takes it.
    fn check_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.key_saver
            .update(cx, |saver, cx| saver.flush(Some(window), cx));
        let config = cx.global::<Config>();
        let Some(key) = config.key.clone() else {
            return;
        };
        let check = cx
            .global::<Tokio>()
            .0
            .spawn(config.provider().check_key(key.clone()));
        self.key_check = Some(setup::KeyCheck { key, result: None });
        self.key_check_task = Some(cx.spawn(async move |this, cx| {
            let result = match check.await {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => Err(format!("That didn't work: {err}.").into()),
                Err(err) => {
                    tracing::error!(error = %err, "the key check stopped");
                    Err("The check stopped. Try again.".into())
                }
            };
            let _ = this.update(cx, |view, cx| {
                if let Some(check) = view.key_check.as_mut() {
                    check.result = Some(result);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn mark_copied(&mut self, id: u64, cx: &mut Context<Self>) {
        self.copied = Some(id);
        self.copied_reset = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_FOR).await;
            let _ = this.update(cx, |view, cx| {
                view.copied = None;
                cx.notify();
            });
        }));
        cx.notify();
    }
}

fn list_microphones() -> Vec<(SharedString, SharedString)> {
    let mut microphones = vec![(SharedString::default(), "System default".into())];
    match audio::microphones() {
        Ok(found) => {
            microphones.extend(found.into_iter().map(|(id, name)| (id.into(), name.into())));
        }
        Err(err) => tracing::warn!("listing microphones failed: {err}"),
    }
    microphones
}

fn list_output_devices() -> (Vec<(SharedString, SharedString)>, Option<SharedString>) {
    let mut devices = vec![(SharedString::default(), "Follow system default".into())];
    let mut unavailable = None;
    if LIVE_CAPTIONS_SUPPORTED {
        match audio::output_devices() {
            Ok(found) => {
                devices.extend(found.into_iter().map(|(id, name)| (id.into(), name.into())));
            }
            Err(err @ audio::Error::PipeWireUnavailable) => {
                unavailable = Some(err.to_string().into());
            }
            Err(err) => tracing::warn!("listing output devices failed: {err}"),
        }
    }
    (devices, unavailable)
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let body = match self.screen {
            Screen::Home => match self.setup {
                Some(step) => page(setup::render(&view, self, step, window, cx)),
                None => v_flex()
                    .size_full()
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(page(home::render(&view, self, window, cx))),
                    )
                    .child(home::footer(&view, self, cx))
                    .into_any_element(),
            },
            Screen::History => page(history::render(&view, self, &self.search, cx)),
            Screen::Settings => settings::render(
                &self.settings,
                SettingsProps {
                    view: view.clone(),
                    microphones: self.microphones.clone(),
                    output_devices: self.output_devices.clone(),
                    captions_unavailable: self.captions_unavailable.clone(),
                    autostart: self.autostart,
                    recorder: self.recorder.clone(),
                    key_saver: self.key_saver.clone(),
                },
                cx,
            )
            .into_any_element(),
        };
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.go(Screen::History, cx);
                this.search.read(cx).focus_handle(cx).focus(window, cx);
            }))
            .child(title_bar::render(&view, self, window, cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}

/// A scrolling, centred column, the layout Home and History share.
fn page(content: impl IntoElement) -> AnyElement {
    div()
        .id("page")
        .size_full()
        .overflow_y_scrollbar()
        .child(
            v_flex()
                .w_full()
                .max_w(px(720.))
                .mx_auto()
                .px_10()
                .pt_6()
                .pb_10()
                .child(content),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::{ThemeMode, ThemeSet};

    use super::{BUNDLED_THEMES, DARK_THEME, LIGHT_THEME};

    #[test]
    fn bundled_theme_file_defines_valid_light_and_dark_themes() {
        let set: ThemeSet = serde_json::from_str(BUNDLED_THEMES).expect("theme.json parses");
        let dark = set
            .themes
            .iter()
            .find(|t| t.name == DARK_THEME)
            .expect("Typeaway Dark exists");
        let light = set
            .themes
            .iter()
            .find(|t| t.name == LIGHT_THEME)
            .expect("Typeaway Light exists");
        assert_eq!(dark.mode, ThemeMode::Dark);
        assert_eq!(light.mode, ThemeMode::Light);
    }
}
