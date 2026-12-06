//! Custom app title bar: app mark on the left, centred screen tabs, and compact rounded window
//! controls on the right. Uses a custom header instead of `gpui-kit`'s stock `TitleBar` because
//! stock `TitleBar` stretches caption buttons to `h_full()` at 34 px width, which turns tall
//! headers into narrow vertical rectangles.

use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Decorations, InteractiveElement as _, IntoElement, MouseButton, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, WindowButton,
    WindowButtonLayout, WindowControlArea, div, img, px, transparent_black,
};

use super::{MainView, Screen};
use crate::APP_ICON;

const BAR_HEIGHT: f32 = 45.;
const BUTTON_WIDTH: f32 = 32.;
const BUTTON_HEIGHT: f32 = 28.;
/// Matches the vertical inset `(44 - 28) / 2 = 8 px` inside the bar so top, bottom, and edge
/// margins around the outermost window control are identical.
const CONTROL_EDGE_INSET: f32 = 8.;

pub(super) fn render(
    view: &WeakEntity<MainView>,
    main: &MainView,
    window: &Window,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let current = main.screen;
    let layout = button_layout(window, cx);
    let left_controls = controls("window-controls-left", layout.left, view, window, cx);
    let right_controls = controls("window-controls-right", layout.right, view, window, cx);

    let tabs = h_flex()
        .flex_none()
        .h_full()
        .gap(px(22.))
        .text_size(px(13.))
        .children(Screen::ALL.map(|screen| {
            let view = view.clone();
            div()
                .id(screen.label())
                .h_full()
                .flex()
                .items_center()
                .border_b_2()
                .map(|this| {
                    if screen == current {
                        this.border_color(theme.primary)
                            .text_color(theme.foreground)
                    } else {
                        this.border_color(transparent_black())
                            .text_color(theme.muted_foreground)
                            .hover(|this| this.text_color(theme.foreground))
                    }
                })
                .child(screen.label())
                .on_click(move |_, _, cx| {
                    let _ = view.update(cx, |main, cx| main.go(screen, cx));
                })
        }));

    let has_left_controls = left_controls.is_some();
    let has_right_controls = right_controls.is_some();

    h_flex()
        .id("title-bar")
        .flex_shrink_0()
        .w_full()
        .h(px(BAR_HEIGHT))
        .pl(if has_left_controls {
            px(CONTROL_EDGE_INSET)
        } else {
            px(12.)
        })
        .pr(if has_right_controls {
            px(CONTROL_EDGE_INSET)
        } else {
            px(12.)
        })
        .items_center()
        .border_b_1()
        .border_color(theme.title_bar_border)
        .bg(theme.title_bar)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .items_center()
                .gap_2()
                .children(left_controls)
                .child(
                    drag_area("title-bar-drag-left", window)
                        .gap_2()
                        .text_size(px(13.))
                        .child(img(APP_ICON).size_4())
                        .child(div().font_medium().child("Typeaway")),
                ),
        )
        .child(tabs)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .items_center()
                .child(drag_area("title-bar-drag-right", window))
                .children(right_controls),
        )
}

/// Interactive drag region that never overlaps tabs or window control buttons, so GPUI's forward
/// `window_control_hitboxes` scan can never shadow `Min` / `Max` / `Close` with `Drag`.
fn drag_area(id: &'static str, window: &Window) -> gpui_kit::Stateful<gpui_kit::Div> {
    let is_linux = cfg!(target_os = "linux");
    let client_decorated = matches!(window.window_decorations(), Decorations::Client { .. });
    h_flex()
        .id(id)
        .flex_1()
        .min_w_0()
        .h_full()
        .items_center()
        .window_control_area(WindowControlArea::Drag)
        .when(is_linux, |this| {
            this.on_mouse_down(MouseButton::Left, |event, window, _| {
                if event.click_count >= 2 {
                    window.zoom_window();
                } else {
                    window.start_window_move();
                }
            })
            .when(client_decorated, |this| {
                this.on_mouse_down(MouseButton::Right, |event, window, _| {
                    window.show_window_menu(event.position);
                })
            })
        })
}

fn button_layout(window: &Window, cx: &App) -> WindowButtonLayout {
    #[cfg(target_os = "linux")]
    {
        if !matches!(window.window_decorations(), Decorations::Client { .. }) {
            return WindowButtonLayout {
                left: [None; 3],
                right: [None; 3],
            };
        }
        cx.button_layout()
            .unwrap_or_else(WindowButtonLayout::linux_default)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (window, cx);
        WindowButtonLayout {
            left: [None; 3],
            right: [
                Some(WindowButton::Minimize),
                Some(WindowButton::Maximize),
                Some(WindowButton::Close),
            ],
        }
    }
}

fn controls(
    id: &'static str,
    slots: [Option<WindowButton>; 3],
    view: &WeakEntity<MainView>,
    window: &Window,
    cx: &App,
) -> Option<impl IntoElement> {
    let supported = window.window_controls();
    let buttons: Vec<WindowButton> = slots
        .into_iter()
        .flatten()
        .filter(|button| match button {
            WindowButton::Minimize => supported.minimize,
            WindowButton::Maximize => supported.maximize,
            WindowButton::Close => true,
        })
        .collect();
    if buttons.is_empty() {
        return None;
    }
    Some(
        h_flex().id(id).flex_none().items_center().gap_1().children(
            buttons
                .into_iter()
                .map(|button| control_button(button, view, window, cx)),
        ),
    )
}

fn control_button(
    button: WindowButton,
    view: &WeakEntity<MainView>,
    window: &Window,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let is_windows = cfg!(windows);
    let is_linux = cfg!(target_os = "linux");
    let (id, icon, area, is_close) = match button {
        WindowButton::Minimize => (
            "win-min",
            IconName::WindowMinimize,
            WindowControlArea::Min,
            false,
        ),
        WindowButton::Maximize if window.is_maximized() => (
            "win-restore",
            IconName::WindowRestore,
            WindowControlArea::Max,
            false,
        ),
        WindowButton::Maximize => (
            "win-max",
            IconName::WindowMaximize,
            WindowControlArea::Max,
            false,
        ),
        WindowButton::Close => (
            "win-close",
            IconName::WindowClose,
            WindowControlArea::Close,
            true,
        ),
    };
    let (hover_bg, active_bg, hover_text) = if is_close {
        (theme.danger, theme.danger_active, theme.danger_foreground)
    } else {
        (
            theme.secondary_hover,
            theme.secondary_active,
            theme.foreground,
        )
    };
    let close_view = view.clone();

    div()
        .id(id)
        .flex()
        .flex_none()
        .w(px(BUTTON_WIDTH))
        .h(px(BUTTON_HEIGHT))
        .items_center()
        .justify_center()
        .rounded_md()
        .text_color(theme.muted_foreground)
        .hover(move |style| style.bg(hover_bg).text_color(hover_text))
        .active(move |style| style.bg(active_bg).text_color(hover_text))
        .when(is_windows, |this| this.window_control_area(area))
        .when(is_linux, |this| {
            this.on_mouse_down(MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                match button {
                    WindowButton::Minimize => window.minimize_window(),
                    WindowButton::Maximize => window.zoom_window(),
                    WindowButton::Close => {
                        let hidden = close_view
                            .update(cx, |main, cx| main.hide_to_tray(window, cx))
                            .unwrap_or(false);
                        if !hidden {
                            window.remove_window();
                        }
                    }
                }
            })
        })
        .child(Icon::new(icon).small())
}
