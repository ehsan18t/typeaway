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
        let shown = handle.update(cx, |_, window, _| {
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
            size(px(1040.), px(720.)),
            cx,
        ))),
        window_min_size: Some(size(px(820.), px(560.))),
        ..TitleBar::window_options()
    };
    let (window, _) = gpui_kit::open_window(options, cx, |window, cx| {
        window.on_window_should_close(cx, |window, _| {
            os_window::hide(window);
            false
        });
        cx.new(|cx| MainView::new(window, cx))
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
                cx.notify();
            })
            .ok();
    }

    fn settings(&self, page: SettingsPage, cx: &mut App) {
        self.0
            .update(cx, |view, cx| {
                view.screen = Screen::Settings;
                let index = SelectIndex {
                    page_ix: page as usize,
                    group_ix: None,
                };
                view.settings
                    .update(cx, |state, cx| state.set_selected_index(index, cx));
                cx.notify();
            })
            .ok();
    }
}

struct MainView {
    screen: Screen,
    settings: Entity<SettingsState>,
    search: Entity<InputState>,
    /// `(id, name)` pairs, listed when the window opens.
    microphones: Vec<(SharedString, SharedString)>,
    _subscriptions: Vec<Subscription>,
}

impl MainView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut microphones = vec![(SharedString::default(), "System default".into())];
        match audio::microphones() {
            Ok(found) => {
                microphones.extend(found.into_iter().map(|(id, name)| (id.into(), name.into())));
            }
            Err(err) => tracing::warn!("listing microphones failed: {err}"),
        }
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search dictations"));
        let subscriptions = vec![
            cx.observe_window_visibility(window, |_, _, window, _| {
                if os_window::is_minimized(window) {
                    os_window::hide(window);
                }
            }),
            cx.observe_global::<Config>(|_, cx| cx.notify()),
            cx.observe_global::<History>(|_, cx| cx.notify()),
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    cx.notify();
                }
            }),
        ];
        Self {
            screen: Screen::Home,
            settings: cx.new(|cx| SettingsState::new(window, cx)),
            search,
            microphones,
            _subscriptions: subscriptions,
        }
    }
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
                    self.microphones.clone(),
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
                .max_w(px(880.))
                .mx_auto()
                .px_8()
                .py_8()
                .child(content),
        )
        .into_any_element()
}
