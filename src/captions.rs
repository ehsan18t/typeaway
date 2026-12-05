//! Floating live captions window: spacious 3-4 line rolling subtitles, draggable without stealing
//! focus, reused across sessions so GPUI never leaks memory.

use std::time::Duration;

use gpui_kit::component::{StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, App, AppContext as _, Bounds, Context, InteractiveElement as _,
    IntoElement, ParentElement, Render, SharedString, StatefulInteractiveElement as _, Styled,
    Task, Window, WindowBackgroundAppearance, WindowBounds, WindowControlArea, WindowHandle,
    WindowKind, WindowOptions, div, point, pulsating_between, px, rgb, size,
};

use crate::app::{Event, Events};
use crate::config::{self, Config};
use crate::os_window::{self, PhysicalRect};

const BARS: usize = 5;
const TEXT: u32 = 0xf3_ee_e4;
const INTERIM: u32 = 0xba_b5_ac;
const MUTED: u32 = 0x8f_8b_84;
const ACCENT: u32 = 0xff_5b_2e;
const LIVE: u32 = 0x34_d3_99;
const BACKGROUND: u32 = 0x17_17_1c;
const BORDER: u32 = 0x2e_2e_36;
const BADGE_BG: u32 = 0x24_24_2c;

const WINDOW_HEIGHT: f32 = 108.;
const MAX_WIDTH: f32 = 640.;
const MIN_WIDTH: f32 = 480.;
/// Only render the trailing slice inside the 3-line viewport so multi-hour sessions stay fast.
const VISIBLE_TAIL_CHARS: usize = 600;
const SAVE_POSITION_DEBOUNCE: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, Default)]
pub struct ViewState {
    pub committed: SharedString,
    pub interim: SharedString,
    pub target_language: Option<SharedString>,
    pub elapsed: SharedString,
    pub max_label: SharedString,
    pub warning_soon: bool,
    pub notice: Option<SharedString>,
    pub stop_hint: Option<SharedString>,
}

pub struct Captions {
    state: ViewState,
    levels: [f32; BARS],
    save_task: Option<Task<()>>,
}

impl Render for Captions {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let has_text = !self.state.committed.is_empty() || !self.state.interim.is_empty();

        // `flex_none().w_full()` inside a `justify_end().overflow_hidden()` viewport keeps Taffy
        // from shrinking the text block, pinning the newest 2-3 lines at the bottom.
        let body = v_flex()
            .flex_1()
            .min_h_0()
            .justify_end()
            .overflow_hidden()
            .child(
                v_flex()
                    .flex_none()
                    .w_full()
                    .gap_0p5()
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .when(!has_text, |this| {
                        this.child(
                            div()
                                .text_color(rgb(MUTED))
                                .child("Listening to system audio…"),
                        )
                    })
                    .when(!self.state.committed.is_empty(), |this| {
                        this.child(
                            div()
                                .w_full()
                                .text_color(rgb(TEXT))
                                .child(self.state.committed.clone()),
                        )
                    })
                    .when(!self.state.interim.is_empty(), |this| {
                        this.child(
                            div()
                                .w_full()
                                .text_color(rgb(INTERIM))
                                .child(format!("{}▍", self.state.interim)),
                        )
                    }),
            );

        let card = v_flex()
            .size_full()
            .px_4()
            .py_2()
            .rounded_2xl()
            .bg(rgb(BACKGROUND))
            .border_1()
            .border_color(rgb(BORDER))
            .text_color(rgb(TEXT))
            .window_control_area(WindowControlArea::Drag)
            .child(self.header())
            .child(body);

        div().size_full().p(px(4.)).child(card)
    }
}

impl Captions {
    fn header(&self) -> impl IntoElement {
        h_flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap_3()
            .pb_1()
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(live_dot())
                    .child(self.waveform())
                    .child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(rgb(MUTED))
                            .child("Live captions"),
                    )
                    .when_some(self.state.target_language.clone(), |this, target| {
                        this.child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_md()
                                .bg(rgb(BADGE_BG))
                                .text_xs()
                                .text_color(rgb(TEXT))
                                .child(format!("→ {target}")),
                        )
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_2()
                    .when_some(self.state.notice.clone(), |this, notice| {
                        this.child(
                            div()
                                .text_xs()
                                .font_medium()
                                .text_color(rgb(ACCENT))
                                .child(notice),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(if self.state.warning_soon {
                                ACCENT
                            } else {
                                MUTED
                            }))
                            .child(format!("{} / {}", self.state.elapsed, self.state.max_label)),
                    )
                    .when_some(self.state.stop_hint.clone(), |this, hint| {
                        this.child(div().text_xs().text_color(rgb(MUTED)).child(hint))
                    })
                    .child(
                        // Occluding keeps the card's drag area from intercepting clicks on close.
                        div()
                            .id("captions-stop")
                            .occlude()
                            .px_1()
                            .rounded_md()
                            .text_xs()
                            .text_color(rgb(MUTED))
                            .hover(|this| this.bg(rgb(BADGE_BG)).text_color(rgb(TEXT)))
                            .cursor_pointer()
                            .on_click(|_, _, cx| {
                                cx.global::<Events>().send(Event::ToggleCaptions);
                            })
                            .child("×"),
                    ),
            )
    }

    fn waveform(&self) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .h(px(14.))
            .children(self.levels.iter().map(|level| {
                div()
                    .w(px(2.5))
                    .h(px(3. + level * 11.))
                    .rounded_full()
                    .bg(rgb(TEXT))
            }))
    }
}

fn live_dot() -> impl IntoElement {
    div()
        .flex_none()
        .size_2()
        .rounded_full()
        .bg(rgb(LIVE))
        .with_animation(
            "captions-live",
            Animation::new(Duration::from_millis(1400))
                .repeat()
                .with_easing(pulsating_between(0.35, 1.)),
            Styled::opacity,
        )
}

/// Returns a trailing slice of at most `VISIBLE_TAIL_CHARS` characters in `O(VISIBLE_TAIL_CHARS)`
/// time, snapped to whitespace when possible so multi-hour sessions stay fast.
pub fn tail_slice(text: &str) -> &str {
    let Some((start, _)) = text.char_indices().rev().nth(VISIBLE_TAIL_CHARS) else {
        return text;
    };
    let tail = &text[start..];
    match tail.find(char::is_whitespace) {
        Some(ws) if ws < 32 => tail[ws..].trim_start(),
        _ => tail,
    }
}

/// Joins the visible tails of `archived` and `current` without scanning or copying the full
/// archived transcript on every live update.
pub fn tail_join(archived: &str, current: &str) -> String {
    let current = current.trim();
    let current_tail = tail_slice(current);
    let current_chars = current_tail.chars().count();
    if archived.is_empty() || current_chars >= VISIBLE_TAIL_CHARS {
        return current_tail.to_owned();
    }
    let archived_tail = tail_slice(archived);
    if current_tail.is_empty() {
        archived_tail.to_owned()
    } else {
        let joined = format!("{archived_tail} {current_tail}");
        tail_slice(&joined).to_owned()
    }
}

/// Opens the floating live captions window without taking focus.
pub fn open(
    state: ViewState,
    on_moved: impl Fn() + Send + Sync + 'static,
    cx: &mut App,
) -> anyhow::Result<WindowHandle<Captions>> {
    let display = cx
        .primary_display()
        .ok_or_else(|| anyhow::anyhow!("no display"))?;
    let bounds = display.visible_bounds();
    let width = (f32::from(bounds.size.width) * 0.5).clamp(MIN_WIDTH, MAX_WIDTH);
    let area = size(px(width), px(WINDOW_HEIGHT));
    let origin = point(
        bounds.center().x - area.width / 2.,
        bounds.bottom() - area.height - px(48.),
    );
    let saved_pos = cx.global::<Config>().captions_position;
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, area))),
        titlebar: None,
        focus: false,
        kind: WindowKind::PopUp,
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..WindowOptions::default()
    };
    cx.open_window(options, |window, cx| {
        os_window::frameless(window);
        os_window::no_activate(window);
        if let Some((x, y)) = saved_pos {
            os_window::move_to(window, x, y);
        }
        let initial_pos = os_window::rect(window).map(|r| (r.left, r.top));
        cx.new(|cx| {
            cx.observe_window_bounds(window, move |captions: &mut Captions, window, cx| {
                on_moved();
                let Some(rect) = os_window::rect(window) else {
                    return;
                };
                let pos = (rect.left, rect.top);
                captions.save_task = Some(cx.spawn(async move |_, cx| {
                    cx.background_executor().timer(SAVE_POSITION_DEBOUNCE).await;
                    cx.update(|cx| {
                        let current = cx.global::<Config>().captions_position;
                        if current.is_none() && Some(pos) == initial_pos {
                            return;
                        }
                        if current != Some(pos) {
                            config::update(cx, |c| c.captions_position = Some(pos));
                        }
                    });
                }));
            })
            .detach();
            Captions {
                state,
                levels: [0.; BARS],
                save_task: None,
            }
        })
    })
}

/// Shows the caption window with `state`, restoring its saved position if hidden.
pub fn show(handle: WindowHandle<Captions>, state: ViewState, cx: &mut App) -> bool {
    let saved_pos = cx.global::<Config>().captions_position;
    match handle.update(cx, |captions, window, cx| {
        captions.state = state;
        captions.levels = [0.; BARS];
        if let Some((x, y)) = saved_pos {
            os_window::move_to(window, x, y);
        }
        os_window::show_inactive(window);
        cx.notify();
    }) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(error = %err, "captions overlay handle is stale");
            false
        }
    }
}

/// Updates displayed caption text/status without re-running window show/move calls.
pub fn update(handle: WindowHandle<Captions>, state: ViewState, cx: &mut App) -> bool {
    match handle.update(cx, |captions, _, cx| {
        captions.state = state;
        cx.notify();
    }) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(error = %err, "captions overlay handle is stale");
            false
        }
    }
}

pub fn push_level(handle: WindowHandle<Captions>, level: f32, cx: &mut App) {
    let _ = handle.update(cx, |captions, _, cx| {
        captions.levels.rotate_left(1);
        captions.levels[BARS - 1] = level;
        cx.notify();
    });
}

pub fn hide(handle: WindowHandle<Captions>, cx: &mut App) -> bool {
    match handle.update(cx, |captions, window, _| {
        captions.save_task = None;
        os_window::hide(window);
    }) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(error = %err, "captions overlay handle is stale");
            false
        }
    }
}

pub fn rect(handle: WindowHandle<Captions>, cx: &mut App) -> Option<PhysicalRect> {
    handle
        .update(cx, |_, window, _| os_window::rect(window))
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::{VISIBLE_TAIL_CHARS, tail_slice};

    #[test]
    fn tail_slice_keeps_short_text_and_snaps_long_text_to_word_boundary() {
        assert_eq!(tail_slice("short line"), "short line");
        let long = format!("{} alpha beta gamma", "word ".repeat(300));
        let tail = tail_slice(&long);
        assert!(tail.chars().count() <= VISIBLE_TAIL_CHARS);
        assert!(tail.ends_with("alpha beta gamma"));
        assert!(!tail.starts_with(char::is_whitespace));
    }
}
