use std::time::Duration;

use gpui_kit::{
    Animation, AnimationExt as _, App, AppContext as _, Bounds, Context, IntoElement,
    ParentElement, Render, SharedString, Styled, Window, WindowBackgroundAppearance, WindowBounds,
    WindowHandle, WindowKind, WindowOptions, div, point, pulsating_between, px, rgb, size, svg,
};

use crate::app::Activity;
use crate::{WAVE, os_window};

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// Recording, with the live transcript so far.
    Listening(SharedString),
    /// Recording stopped; the text is on its way.
    Writing,
    /// What happened, then after " · " what it means for the user, shown quieter.
    Message(SharedString),
}

pub struct Pill {
    state: State,
    /// The microphone level of the latest chunks, oldest first, drawn as a moving waveform.
    levels: [f32; BARS],
}

const BARS: usize = 7;
const TEXT: u32 = 0xf3_ee_e4;
const MUTED: u32 = 0x8f_8b_84;
const ACCENT: u32 = 0xff_5b_2e;
const BACKGROUND: u32 = 0x17_17_1c;
const BORDER: u32 = 0x2e_2e_36;

impl Render for Pill {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let pill = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .h(px(38.))
            .max_w_full()
            .px_4()
            .rounded_full()
            .bg(rgb(BACKGROUND))
            .border_1()
            .border_color(rgb(BORDER))
            .text_color(rgb(TEXT))
            .text_size(px(13.))
            .whitespace_nowrap();
        let pill = match &self.state {
            State::Listening(heard) if heard.is_empty() => pill
                .child(self.waveform())
                .child(div().text_color(rgb(MUTED)).child("Listening")),
            State::Listening(heard) => pill.child(self.waveform()).child(
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .child(
                        // The newest words matter most, so long text loses its start.
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis_start()
                            .child(heard.clone()),
                    )
                    .child(cursor()),
            ),
            State::Writing => pill
                .child(
                    svg()
                        .path(WAVE)
                        .flex_none()
                        .w(px(34.))
                        .h(px(18.))
                        .text_color(rgb(TEXT))
                        .with_animation(
                            "writing",
                            Animation::new(Duration::from_millis(1200))
                                .repeat()
                                .with_easing(pulsating_between(0.4, 1.)),
                            Styled::opacity,
                        ),
                )
                .child(div().text_color(rgb(MUTED)).child("Writing it out")),
            State::Message(message) => {
                let (title, detail) = message
                    .split_once(" · ")
                    .map_or((message.as_ref(), None), |(title, detail)| {
                        (title, Some(detail))
                    });
                pill.child(
                    div()
                        .flex_none()
                        .mx_1()
                        .size_2()
                        .rounded_full()
                        .bg(rgb(ACCENT)),
                )
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .min_w_0()
                        .child(div().flex_none().child(sentence(title)))
                        .children(detail.map(|detail| {
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .text_color(rgb(MUTED))
                                .child(format!("· {detail}"))
                        })),
                )
            }
        };
        // The window is wider than most states need, so the pill sits in its middle.
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(pill)
    }
}

impl Pill {
    fn waveform(&self) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .h(px(18.))
            .children(self.levels.iter().map(|level| {
                div()
                    .w(px(3.))
                    .h(px(4. + level * 14.))
                    .rounded_full()
                    .bg(rgb(TEXT))
            }))
    }
}

/// Where the next words will land, blinking like a text cursor.
fn cursor() -> impl IntoElement {
    div()
        .flex_none()
        .ml(px(1.))
        .w(px(2.))
        .h(px(15.))
        .bg(rgb(ACCENT))
        .with_animation(
            "cursor",
            Animation::new(Duration::from_millis(1000))
                .repeat()
                .with_easing(pulsating_between(0.2, 1.)),
            Styled::opacity,
        )
}

/// Errors read as phrases ("can't reach Gemini"); on their own they start a sentence.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Opens the overlay at the bottom centre of the primary display without taking focus.
pub fn open(state: State, cx: &mut App) -> anyhow::Result<WindowHandle<Pill>> {
    let area = size(px(560.), px(46.));
    let display = cx
        .primary_display()
        .ok_or_else(|| anyhow::anyhow!("no display"))?;
    let bounds = display.visible_bounds();
    let origin = point(
        bounds.center().x - area.width / 2.,
        bounds.bottom() - area.height - px(48.),
    );
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, area))),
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
        cx.new(|cx| {
            cx.observe_global::<Activity>(|pill: &mut Pill, cx| {
                if let Activity::Holding(level) | Activity::Toggled(level) = *cx.global() {
                    pill.levels.rotate_left(1);
                    pill.levels[BARS - 1] = level;
                    cx.notify();
                }
            })
            .detach();
            Pill {
                state,
                levels: [0.; BARS],
            }
        })
    })
}

/// Shows `state`, bringing the pill back if it was hidden.
pub fn set(handle: WindowHandle<Pill>, state: State, cx: &mut App) -> bool {
    match handle.update(cx, |pill, window, cx| {
        // A new dictation shouldn't start with the last one's waveform.
        if state == State::Listening(SharedString::default()) {
            pill.levels = [0.; BARS];
        }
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
