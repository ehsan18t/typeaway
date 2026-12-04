//! The app window. Home is the main screen; History and Settings open from it.
//!
//! The window is created once, and closing or minimizing it hides it in the tray (see
//! `os_window`). Opening it again shows the same window, instantly.

mod history;
mod home;
mod settings;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::setting::{SelectIndex, SettingsState};
use gpui_kit::component::{
    ActiveTheme as _, IconName, StyledExt as _, Theme, ThemeMode, ThemeRegistry, TitleBar, h_flex,
    v_flex,
};
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, WeakEntity, Window, WindowBounds, WindowOptions, div, img, px, size,
};

use crate::config::Config;
use crate::history::History;
use crate::{APP_ICON, audio, os_window};
use settings::{KeySaver, Props as SettingsProps, ShortcutRecorder};

/// Loads the app's dark theme. Call once at startup.
pub fn init(cx: &mut App) {
    ThemeRegistry::global_mut(cx)
        .load_themes_from_str(include_str!("../assets/theme.json"))
        .expect("the bundled theme is valid");
    let theme = ThemeRegistry::global(cx).themes()[&SharedString::from("STT Typer Dark")].clone();
    Theme::global_mut(cx).apply_config(&theme);
    Theme::change(ThemeMode::Dark, None, cx);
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
            os_window::show(window);
            window.activate_window();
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
        let view = cx.new(|cx| MainView::new(window, cx));
        let weak = view.downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let _ = weak.update(cx, |view, cx| view.prepare_hide(Some(window), cx));
            os_window::hide(window);
            false
        });
        view
    })?;
    Ok(window)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Home,
    History,
    Settings,
}

/// Settings pages other screens link to, by their place in the Settings sidebar.
#[derive(Debug, Clone, Copy)]
enum SettingsPage {
    Speech = 1,
}

/// Lets a screen move the window to another screen.
#[derive(Clone)]
struct Nav(WeakEntity<MainView>);

impl Nav {
    fn go(&self, screen: Screen, cx: &mut App) {
        self.0
            .update(cx, |view, cx| {
                view.screen = screen;
                view.recorder.update(cx, ShortcutRecorder::cancel);
                cx.notify();
            })
            .ok();
    }

    fn settings(&self, page: SettingsPage, window: &mut Window, cx: &mut App) {
        self.0
            .update(cx, |view, cx| {
                view.screen = Screen::Settings;
                view.recorder.update(cx, ShortcutRecorder::cancel);
                let index = SelectIndex {
                    page_ix: page as usize,
                    group_ix: None,
                };
                view.settings.update(cx, |state, cx| {
                    state.set_query("", window, cx);
                    state.set_selected_index(index, cx);
                });
                cx.notify();
            })
            .ok();
    }
}

struct MainView {
    screen: Screen,
    settings: Entity<SettingsState>,
    settings_page: usize,
    search: Entity<InputState>,
    /// `(id, name)` pairs, refreshed when the window opens or reopens.
    microphones: Vec<(SharedString, SharedString)>,
    /// Cached OS start-up setting, refreshed when the window opens or reopens.
    autostart: bool,
    recorder: Entity<ShortcutRecorder>,
    key_saver: Entity<KeySaver>,
    _subscriptions: Vec<Subscription>,
}

impl MainView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let settings = cx.new(|cx| SettingsState::new(window, cx));
        let settings_page = settings.read(cx).selected_index().page_ix;
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search dictations"));
        let recorder = cx.new(|_| ShortcutRecorder::default());
        let window_handle = window.window_handle();
        let key_saver = cx.new(|cx| KeySaver::new(cx.global::<Config>(), window_handle));
        let subscriptions = vec![
            cx.observe_window_visibility(window, |this, _, window, cx| {
                if os_window::is_minimized(window) {
                    this.prepare_hide(Some(window), cx);
                    os_window::hide(window);
                }
            }),
            cx.observe_global::<Config>(|_, cx| cx.notify()),
            cx.observe_global::<History>(|_, cx| cx.notify()),
            cx.observe(&recorder, |_, _, cx| cx.notify()),
            cx.observe(&settings, |this, settings, cx| {
                let page = settings.read(cx).selected_index().page_ix;
                if page != this.settings_page {
                    this.settings_page = page;
                    this.recorder.update(cx, ShortcutRecorder::cancel);
                }
            }),
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    cx.notify();
                }
            }),
        ];
        Self {
            screen: Screen::Home,
            settings,
            settings_page,
            search,
            microphones: list_microphones(),
            autostart: settings::read_autostart(),
            recorder,
            key_saver,
            _subscriptions: subscriptions,
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.microphones = list_microphones();
        self.autostart = settings::read_autostart();
        cx.notify();
    }

    pub(super) fn refresh_autostart(&mut self, cx: &mut Context<Self>) {
        self.autostart = settings::read_autostart();
        cx.notify();
    }

    fn prepare_hide(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.recorder.update(cx, ShortcutRecorder::cancel);
        self.key_saver
            .update(cx, |saver, cx| saver.flush(window, cx));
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

/// The window's own title bar. It is the window's drag area, so it holds nothing clickable.
fn title_bar() -> impl IntoElement {
    TitleBar::new().child(
        h_flex()
            .gap_2()
            .text_sm()
            .child(img(APP_ICON).size_4())
            .child(div().font_medium().child("STT Typer")),
    )
}

/// A screen's heading, with a way back to Home.
fn heading(nav: &Nav, title: &'static str, subtitle: &'static str, cx: &App) -> impl IntoElement {
    let back = nav.clone();
    h_flex()
        .gap_3()
        .child(
            Button::new("back")
                .icon(IconName::ArrowLeft)
                .ghost()
                .tooltip("Back to Home")
                .on_click(move |_, _, cx| back.go(Screen::Home, cx)),
        )
        .child(
            v_flex()
                .gap_0p5()
                .child(div().text_xl().font_semibold().child(title))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(subtitle),
                ),
        )
}

impl Render for MainView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let nav = Nav(cx.entity().downgrade());
        let body: AnyElement = match self.screen {
            Screen::Home => page(home::render(&nav, cx)),
            Screen::History => page(history::render(&nav, &self.search, cx)),
            Screen::Settings => v_flex()
                .size_full()
                .child(
                    div()
                        .px_6()
                        .py_4()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(heading(
                            &nav,
                            "Settings",
                            "Speech service, shortcuts, history and more.",
                            cx,
                        )),
                )
                .child(div().flex_1().min_h_0().child(settings::render(
                    &self.settings,
                    SettingsProps {
                        view: cx.entity().downgrade(),
                        microphones: self.microphones.clone(),
                        autostart: self.autostart,
                        recorder: self.recorder.clone(),
                        key_saver: self.key_saver.clone(),
                    },
                    cx,
                )))
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(title_bar())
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
                .max_w(px(760.))
                .mx_auto()
                .px_6()
                .py_6()
                .child(content),
        )
        .into_any_element()
}
