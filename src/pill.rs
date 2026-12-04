use std::time::Duration;

use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::{
    Animation, AnimationExt as _, App, AppContext as _, Bounds, Context, IntoElement,
    ParentElement, Render, SharedString, Styled, Window, WindowBackgroundAppearance, WindowBounds,
    WindowHandle, WindowKind, WindowOptions, div, point, pulsating_between, px, rgb, rgba, size,
};

use crate::os_window;

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// Recording, with the live transcript so far.
    Listening(SharedString),
    Transcribing,
    Message(SharedString),
}

pub struct Pill {
    state: State,
}

const TEXT: u32 = 0xf4_f4_f5;
const MUTED: u32 = 0xa1_a1_aa;
const RECORDING: u32 = 0xef_44_44;
const WARNING: u32 = 0xfb_bf_24;

impl Render for Pill {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let text = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap();
        let (status, text) = match &self.state {
            State::Listening(heard) => {
                let dot = div()
                    .size_2p5()
                    .rounded_full()
                    .bg(rgb(RECORDING))
                    .with_animation(
                        "recording",
                        Animation::new(Duration::from_millis(1200))
                            .repeat()
                            .with_easing(pulsating_between(0.35, 1.)),
                        Styled::opacity,
                    )
                    .into_any_element();
                let text = if heard.is_empty() {
                    text.text_color(rgb(MUTED)).child("Listening…")
                } else {
                    // The newest words matter most, so long text loses its start.
                    text.text_ellipsis_start().child(heard.clone())
                };
                (dot, text)
            }
            State::Transcribing => (
                Spinner::new()
                    .icon(IconName::LoaderCircle)
                    .color(rgb(TEXT).into())
                    .small()
                    .into_any_element(),
                text.text_color(rgb(MUTED)).child("Transcribing…"),
            ),
            State::Message(message) => (
                Icon::new(IconName::TriangleAlert)
                    .small()
                    .text_color(rgb(WARNING))
                    .into_any_element(),
                text.text_ellipsis().child(message.clone()),
            ),
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .gap_3()
            .px_5()
            .rounded_full()
            .bg(rgba(0x18_18_1b_f2))
            .border_1()
            .border_color(rgba(0xff_ff_ff_1f))
            .text_color(rgb(TEXT))
            .text_sm()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .size_4()
                    .items_center()
                    .justify_center()
                    .child(status),
            )
            .child(text)
    }
}

/// Opens the overlay at the bottom centre of the primary display without taking focus.
pub fn open(state: State, cx: &mut App) -> anyhow::Result<WindowHandle<Pill>> {
    let pill = size(px(440.), px(46.));
    let display = cx
        .primary_display()
        .ok_or_else(|| anyhow::anyhow!("no display"))?;
    let area = display.visible_bounds();
    let origin = point(
        area.center().x - pill.width / 2.,
        area.bottom() - pill.height - px(48.),
    );
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, pill))),
        titlebar: None,
        focus: false,
        kind: WindowKind::PopUp,
        is_movable: false,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..WindowOptions::default()
    };
    cx.open_window(options, |window, cx| {
        os_window::frameless(window);
        cx.new(|_| Pill { state })
    })
}

/// Shows `state`, bringing the pill back if it was hidden.
pub fn set(handle: WindowHandle<Pill>, state: State, cx: &mut App) -> bool {
    match handle.update(cx, |pill, window, cx| {
        pill.state = state;
        os_window::show_inactive(window);
        cx.notify();
    }) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(error = %err, "overlay pill handle is stale");
            false
        }
    }
}

/// Hides the pill; it is reused for the next dictation rather than recreated.
pub fn hide(handle: WindowHandle<Pill>, cx: &mut App) -> bool {
    match handle.update(cx, |_, window, _| os_window::hide(window)) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(error = %err, "overlay pill handle is stale");
            false
        }
    }
}
