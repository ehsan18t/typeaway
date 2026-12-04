//! The app window: Home, History and the settings pages share one sidebar.

mod history;
mod home;
mod settings;

use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::setting::{SelectIndex, SettingSection, Settings, SettingsState};
use gpui_kit::component::{ActiveTheme as _, Theme, TitleBar, h_flex, v_flex};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, Entity, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Window, WindowBounds,
    WindowOptions, div, img, px, size,
};

use crate::config::Config;
use crate::history::History;
use crate::{APP_ICON, audio};

/// Pages other pages link to, numbered by their place in the sidebar.
#[derive(Debug, Clone, Copy)]
enum Page {
    History = 1,
    Speech = 2,
}

/// Moves the sidebar to another page.
#[derive(Clone)]
struct Nav(Entity<SettingsState>);

impl Nav {
    fn go(&self, page: Page, cx: &mut App) {
        let index = SelectIndex {
            page_ix: page as usize,
            group_ix: None,
        };
        self.0
            .update(cx, |state, cx| state.set_selected_index(index, cx));
    }
}

pub fn open(cx: &mut App) -> anyhow::Result<AnyWindowHandle> {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1000.), px(700.)),
            cx,
        ))),
        window_min_size: Some(size(px(820.), px(560.))),
        ..TitleBar::window_options()
    };
    let mut microphones = vec![(SharedString::default(), "System default".into())];
    match audio::microphones() {
        Ok(found) => {
            microphones.extend(found.into_iter().map(|(id, name)| (id.into(), name.into())));
        }
        Err(err) => tracing::warn!("listing microphones failed: {err}"),
    }
    let (window, _) = gpui_kit::open_window(options, cx, |window, cx| {
        Theme::sync_system_appearance(Some(window), cx);
        cx.new(|cx| {
            let nav = Nav(cx.new(|cx| SettingsState::new(window, cx)));
            let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search history"));
            let subscriptions = vec![
                cx.observe_window_appearance(window, |_, window, cx| {
                    Theme::sync_system_appearance(Some(window), cx);
                }),
                cx.observe_global::<Config>(|_, cx| cx.notify()),
                cx.observe_global::<History>(|_, cx| cx.notify()),
                cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                    if let InputEvent::Change = event {
                        cx.notify();
                    }
                }),
            ];
            MainView {
                nav,
                search,
                microphones,
                _subscriptions: subscriptions,
            }
        })
    })?;
    Ok(window)
}

struct MainView {
    nav: Nav,
    search: Entity<InputState>,
    /// `(id, name)` pairs, listed once when the window opens.
    microphones: Vec<(SharedString, SharedString)>,
    _subscriptions: Vec<Subscription>,
}

impl Render for MainView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let config = cx.global::<Config>();
        let pages = Settings::new("main")
            .state(&self.nav.0)
            .sidebar_width(px(220.))
            .with_group_variant(GroupBoxVariant::Outline)
            .page(home::page(self.nav.clone()))
            .page(history::page(self.search.clone()))
            .section(SettingSection::new("Settings").pages(settings::pages(
                config.provider(),
                config.free_tier,
                self.microphones.clone(),
            )));
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(
                TitleBar::new().child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(img(APP_ICON).size_4())
                        .child("STT Typer"),
                ),
            )
            .child(div().flex_1().min_h_0().child(pages))
    }
}
