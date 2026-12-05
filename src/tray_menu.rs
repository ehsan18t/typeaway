//! The tray's right-click menu, drawn like the rest of the app. Windows' own menus can only be
//! light or dark grey in the system font, so on Windows this replaces it; Linux reports no tray
//! clicks and keeps the system menu.

use std::iter;

use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, ClickEvent, Context, Div, ElementId, FocusHandle,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, ParentElement as _, Pixels,
    Render, SharedString, Size, Stateful, StatefulInteractiveElement as _, Styled as _, WeakEntity,
    Window, WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, div,
    point, px, size,
};

use crate::app::{CaptionsActive, Event, Events};
use crate::config::{self, Config, LIVE_CAPTIONS_SUPPORTED};
use crate::{os_window, tray};

const MENU_WIDTH: Pixels = px(220.);
/// A list is as wide as its longest option, within these; a longer one is cut short.
const LIST_MIN_WIDTH: Pixels = px(160.);
const LIST_MAX_WIDTH: Pixels = px(340.);
const GAP: Pixels = px(4.);
const PADDING: Pixels = px(4.);
const ROW: Pixels = px(26.);
const DIVIDER: Pixels = px(7.);
/// A longer list scrolls, so new models don't stretch it.
const MOST_ROWS: usize = 8;

/// The lists that open beside the menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum List {
    Microphones,
    Models,
    Translate,
}

impl List {
    /// How far down the menu its row is.
    fn row_top(self) -> Pixels {
        let after_first_divider = PADDING + ROW + DIVIDER;
        // Live captions and Click-through captions sit above Microphone.
        let offset = if LIVE_CAPTIONS_SUPPORTED {
            ROW * 2.
        } else {
            px(0.)
        };
        let microphone = after_first_divider + offset;
        match self {
            Self::Microphones => microphone,
            Self::Models => microphone + ROW,
            Self::Translate => microphone + ROW * 2.,
        }
    }
}

/// The menu and, when one is open, a list beside it, in one window: a second window would take
/// focus from the first, which closes it.
pub struct TrayMenu {
    open: Option<List>,
    /// `(id, name)` pairs, the system default first.
    microphones: Vec<(String, String)>,
    focus: FocusHandle,
}

/// Opens the menu at the mouse pointer, creating its window the first time. `microphones` are
/// `(id, name)` pairs, without the system default.
pub fn show(
    handle: Option<WindowHandle<TrayMenu>>,
    microphones: &[(String, String)],
    cx: &mut App,
) -> anyhow::Result<WindowHandle<TrayMenu>> {
    let microphones: Vec<_> = iter::once((String::new(), "System default".to_owned()))
        .chain(microphones.iter().cloned())
        .collect();
    if let Some(handle) = handle {
        let shown = handle.update(cx, |menu, window, cx| {
            menu.microphones.clone_from(&microphones);
            menu.reveal(window, cx);
        });
        if shown.is_ok() {
            return Ok(handle);
        }
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            point(px(0.), px(0.)),
            size(MENU_WIDTH, menu_height()),
        ))),
        titlebar: None,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..WindowOptions::default()
    };
    cx.open_window(options, |window, cx| {
        os_window::frameless(window);
        cx.new(|cx| {
            // Like any menu, it goes away when something else is clicked.
            cx.observe_window_activation(window, |_, window, _| {
                if !window.is_window_active() {
                    os_window::hide(window);
                }
            })
            .detach();
            let mut menu = TrayMenu {
                open: None,
                microphones,
                focus: cx.focus_handle(),
            };
            menu.reveal(window, cx);
            menu
        })
    })
}

impl TrayMenu {
    fn reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open = None;
        let area = self.area(cx);
        // Resizing moves the window while GPUI is busy, which it can't handle, so only when needed.
        if window.bounds().size != area {
            window.resize(area);
        }
        os_window::place_menu(window, area);
        os_window::show(window);
        window.activate_window();
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Room for the menu at the bottom left and the taller list on its right.
    fn area(&self, cx: &App) -> Size<Pixels> {
        let mut tallest = list_height(self.microphones.len()).max(list_height(models(cx)));
        if LIVE_CAPTIONS_SUPPORTED {
            tallest = tallest.max(list_height(translate_count(cx)));
        }
        size(
            LIST_MAX_WIDTH + GAP + MENU_WIDTH,
            menu_height().max(tallest),
        )
    }

    fn set_open(&mut self, open: Option<List>, cx: &mut Context<Self>) {
        if self.open != open {
            self.open = open;
            cx.notify();
        }
    }
}

/// Open, (Live captions, Click-through captions), Microphone, Model, (Translate), Free tier and
/// Quit, with two dividers.
fn menu_height() -> Pixels {
    let rows = if LIVE_CAPTIONS_SUPPORTED { 8. } else { 5. };
    PADDING * 2. + ROW * rows + DIVIDER * 2.
}

fn list_height(options: usize) -> Pixels {
    #[allow(clippy::cast_precision_loss, reason = "a menu has a handful of rows")]
    let rows = options.min(MOST_ROWS) as f32;
    PADDING * 2. + ROW * rows
}

fn models(cx: &App) -> usize {
    cx.global::<Config>().provider().models().len()
}

fn translate_count(cx: &App) -> usize {
    tray::translate_choices(cx.global::<Config>().captions_translate_to.as_deref()).len()
}

impl Render for TrayMenu {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity().downgrade();
        let height = window.bounds().size.height;
        let menu = panel(cx)
            .absolute()
            .bottom_0()
            .left_0()
            .w(MENU_WIDTH)
            .h(menu_height())
            .children(self.menu(&view, cx));
        let list = self.open.map(|open| {
            let options = match open {
                List::Microphones => self.microphones.len(),
                List::Models => models(cx),
                List::Translate => translate_count(cx),
            };
            let list_height = list_height(options);
            // Level with its row, like a system submenu, unless that runs off the bottom.
            let top = (height - menu_height() + open.row_top() - PADDING)
                .min(height - list_height)
                .max(px(0.));
            let scroll_id = match open {
                List::Microphones => "options-microphones",
                List::Models => "options-models",
                List::Translate => "options-translate",
            };
            panel(cx)
                .absolute()
                .left(MENU_WIDTH + GAP)
                .top(top)
                .min_w(LIST_MIN_WIDTH)
                .max_w(LIST_MAX_WIDTH)
                .h(list_height)
                .child(
                    div()
                        .id(scroll_id)
                        .h_full()
                        .overflow_y_scroll()
                        .children(self.options(open, cx)),
                )
        });
        div()
            .track_focus(&self.focus)
            .on_key_down(|event: &KeyDownEvent, window, _| {
                if event.keystroke.key == "escape" {
                    os_window::hide(window);
                }
            })
            // The window's empty part counts as outside the menu.
            .on_mouse_down(MouseButton::Left, |_, window, _| os_window::hide(window))
            .size_full()
            .relative()
            .text_size(px(12.))
            .text_color(cx.theme().foreground)
            .child(menu)
            .children(list)
    }
}

impl TrayMenu {
    fn menu(&self, view: &WeakEntity<Self>, cx: &App) -> Vec<AnyElement> {
        let config = cx.global::<Config>();
        let free_tier = config.free_tier;
        let opener = |id: &'static str, label: &'static str, list: Option<List>| {
            let hover = view.clone();
            let click = view.clone();
            row(id, label, cx)
                .when_some(list, |this, _| {
                    this.child(
                        Icon::new(IconName::ChevronRight)
                            .small()
                            .text_color(cx.theme().muted_foreground),
                    )
                })
                .when(list.is_some() && self.open == list, |this| {
                    this.bg(cx.theme().list_hover)
                })
                .on_hover(move |&hovered, _, cx| {
                    if hovered {
                        let _ = hover.update(cx, |menu, cx| menu.set_open(list, cx));
                    }
                })
                .on_click(move |_, _, cx| {
                    let _ = click.update(cx, |menu, cx| menu.set_open(list, cx));
                })
        };
        let captions_active = cx.global::<CaptionsActive>().0;
        let click_through = cx.global::<Config>().captions_click_through;
        let mut rows = vec![
            opener("open", "Open Typeaway", None)
                .on_click(closing(|cx| cx.global::<Events>().send(Event::OpenWindow)))
                .into_any_element(),
            divider(cx).into_any_element(),
        ];
        if LIVE_CAPTIONS_SUPPORTED {
            rows.push(
                opener("captions", "Live captions", None)
                    .child(
                        Switch::new("captions-switch")
                            .xsmall()
                            .checked(captions_active),
                    )
                    .on_click(closing(|cx| {
                        cx.global::<Events>().send(Event::ToggleCaptions);
                    }))
                    .into_any_element(),
            );
            rows.push(
                opener("click-through", "Click-through captions", None)
                    .child(
                        Switch::new("click-through-switch")
                            .xsmall()
                            .checked(click_through),
                    )
                    .on_click(closing(move |cx| {
                        config::update(cx, |c| c.captions_click_through = !click_through);
                    }))
                    .into_any_element(),
            );
        }
        rows.push(opener("microphones", "Microphone", Some(List::Microphones)).into_any_element());
        rows.push(opener("models", "Model", Some(List::Models)).into_any_element());
        if LIVE_CAPTIONS_SUPPORTED {
            rows.push(opener("translate", "Translate", Some(List::Translate)).into_any_element());
        }
        rows.push(
            opener("free-tier", "Free tier key", None)
                .child(Switch::new("free-tier-switch").xsmall().checked(free_tier))
                .on_click(closing(move |cx| {
                    config::update(cx, |c| c.free_tier = !free_tier);
                }))
                .into_any_element(),
        );
        rows.push(divider(cx).into_any_element());
        rows.push(
            opener("quit", "Quit Typeaway", None)
                .on_click(closing(|cx| cx.global::<Events>().send(Event::Quit)))
                .into_any_element(),
        );
        rows
    }

    /// The list's options, the one in use ticked.
    fn options(&self, list: List, cx: &App) -> Vec<AnyElement> {
        let config = cx.global::<Config>();
        match list {
            List::Microphones => self
                .microphones
                .iter()
                .map(|(id, name)| {
                    let id = id.clone();
                    choice(
                        format!("mic-{id}"),
                        name.clone(),
                        id == config.microphone,
                        cx,
                    )
                    .on_click(closing(move |cx| {
                        config::update(cx, |c| c.microphone.clone_from(&id));
                    }))
                    .into_any_element()
                })
                .collect(),
            List::Models => {
                let provider = config.provider();
                let current = provider.model(&config.model).id;
                provider
                    .models()
                    .iter()
                    .map(|model| {
                        let id = model.id;
                        choice(
                            format!("model-{id}"),
                            model.name.to_owned(),
                            id == current,
                            cx,
                        )
                        .when_some(model.note(), |this, note| {
                            this.tooltip(move |window, cx| Tooltip::new(note).build(window, cx))
                        })
                        .on_click(closing(move |cx| {
                            config::update(cx, |c| c.model = id.into());
                        }))
                        .into_any_element()
                    })
                    .collect()
            }
            List::Translate => {
                let current = config.captions_translate_to.as_deref();
                tray::translate_choices(current)
                    .into_iter()
                    .map(|(code, label)| {
                        let checked = current == code.as_deref();
                        let id = format!("translate-{}", code.as_deref().unwrap_or("off"));
                        choice(id, label, checked, cx)
                            .on_click(closing(move |cx| {
                                config::update(cx, |c| c.captions_translate_to.clone_from(&code));
                            }))
                            .into_any_element()
                    })
                    .collect()
            }
        }
    }
}

/// The menu's and the lists' surface. It keeps clicks from reaching the window's empty part.
fn panel(cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .p(PADDING)
        .rounded(px(8.))
        .bg(theme.popover)
        .border_1()
        .border_color(theme.border)
}

/// A click handler that closes the menu, then does `action`.
fn closing(
    action: impl Fn(&mut App) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    move |_, window, cx| {
        os_window::hide(window);
        action(cx);
    }
}

/// A line that highlights under the pointer.
fn row(id: impl Into<SharedString>, label: impl Into<SharedString>, cx: &App) -> Stateful<Div> {
    let hover = cx.theme().list_hover;
    h_flex()
        .id(ElementId::Name(id.into()))
        .flex_none()
        .h(ROW)
        .px_2()
        .gap_2()
        .rounded(px(5.))
        .cursor_pointer()
        .hover(move |this| this.bg(hover))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(label.into()),
        )
}

/// One of a list's options, ticked when it's the one in use.
fn choice(id: String, label: String, current: bool, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    row(id, label, cx).pl_6().relative().when(current, |this| {
        this.child(
            div().absolute().left_2().child(
                Icon::new(IconName::Check)
                    .xsmall()
                    .text_color(theme.primary),
            ),
        )
    })
}

fn divider(cx: &App) -> impl IntoElement {
    div()
        .flex_none()
        .h(DIVIDER)
        .flex()
        .items_center()
        .child(div().w_full().h_px().bg(cx.theme().border))
}
