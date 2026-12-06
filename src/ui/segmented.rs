//! Reusable spring-animated segmented pill control, aligned to the 4 px DPI grid.
//!
//! `gpui-kit`'s stock `TabBar::segmented()` hardcodes its active indicator to `theme.background`,
//! which reads darker than its track in dark mode. Keeping one shared pill shell here gives both
//! labeled switchers and Home's theme toggle an elevated active thumb in light and dark themes.

use gpui_kit::base::spring;
use gpui_kit::component::{ActiveTheme as _, StyledExt as _, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Div, InteractiveElement as _, IntoElement, ParentElement as _, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};

const HEIGHT: f32 = 24.;
const INSET: f32 = 4.;

/// Shared 4 px-grid pill track with a spring-animated sliding thumb across `count` equal slots.
/// `slot_width` should be a multiple of 4 so 100%–300% DPI steps stay on exact physical pixels.
pub(super) fn pill_shell(
    id: &'static str,
    slot_width: f32,
    count: usize,
    target: f32,
    content: impl FnOnce(f32, &App) -> AnyElement,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    #[allow(
        clippy::cast_precision_loss,
        reason = "a pill switch holds a handful of slots"
    )]
    let track_w = slot_width * count as f32 + INSET * 2.;
    let track_h = HEIGHT + INSET * 2.;

    let policy = cx.theme().motion_tokens().spring_move.with_epsilon(0.002);
    let progress = spring(id, target, policy, window, cx);

    let theme = cx.theme();
    let (track_bg, thumb_bg) = if theme.is_dark() {
        (theme.muted, theme.secondary_active)
    } else {
        (theme.secondary, theme.popover)
    };
    let overlay = content(progress, cx);

    div()
        .id(id)
        .w(px(track_w))
        .h(px(track_h))
        .p(px(INSET))
        .rounded_full()
        .bg(track_bg)
        .child(
            div()
                .relative()
                .size_full()
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(progress * slot_width))
                        .w(px(slot_width))
                        .h(px(HEIGHT))
                        .rounded_full()
                        .bg(thumb_bg),
                )
                .child(overlay),
        )
}

/// Spring-animated segmented pill switcher for a fixed set of labeled options.
pub(super) fn segmented<T: Copy + PartialEq + 'static>(
    id: &'static str,
    slot_width: f32,
    options: &[(T, &'static str)],
    selected: T,
    on_select: impl Fn(T, &mut App) + Clone + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    let selected_ix = options
        .iter()
        .position(|&(value, _)| value == selected)
        .unwrap_or(0);
    #[allow(
        clippy::cast_precision_loss,
        reason = "a segmented switch holds a handful of options"
    )]
    let target = selected_ix as f32;

    pill_shell(
        id,
        slot_width,
        options.len(),
        target,
        |_, cx| {
            let theme = cx.theme();
            let active_fg = theme.foreground;
            let muted_fg = theme.muted_foreground;
            h_flex()
                .relative()
                .size_full()
                .children(options.iter().enumerate().map(|(ix, &(value, label))| {
                    let is_active = value == selected;
                    let on_select = on_select.clone();
                    div()
                        .id((id, ix))
                        .w(px(slot_width))
                        .h_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .text_xs()
                        .cursor_pointer()
                        .map(|this| {
                            if is_active {
                                this.font_medium().text_color(active_fg)
                            } else {
                                this.text_color(muted_fg)
                                    .hover(move |s| s.text_color(active_fg))
                            }
                        })
                        .on_click(move |_, _, cx| {
                            if !is_active {
                                on_select(value, cx);
                            }
                        })
                        .child(label)
                }))
                .into_any_element()
        },
        window,
        cx,
    )
}
