//! Floating live captions window: rolling subtitles that can be dragged and resized without
//! stealing focus, or set to let clicks pass through, reused across sessions so GPUI never leaks
//! memory.

use std::time::Duration;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Animation, AnimationExt as _, App, AppContext as _, Bounds, Context, Hsla,
    InteractiveElement as _, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Task, Window, WindowBackgroundAppearance,
    WindowBounds, WindowControlArea, WindowHandle, WindowKind, WindowOptions, div, point,
    pulsating_between, px, size,
};

use crate::app::{Event, Events};
use crate::config::{self, Config};
use crate::os_window::{self, PhysicalRect};
use crate::ui;

const BARS: usize = 5;

const WINDOW_HEIGHT: f32 = 108.;
const MAX_WIDTH: f32 = 640.;
const MIN_WIDTH: f32 = 480.;
/// Smallest the window can be resized to: the header and one line of text.
const RESIZE_MIN: (f32, f32) = (320., 76.);
/// Only render the trailing slice that can fit even a large resized window, so multi-hour
/// sessions stay fast.
const VISIBLE_TAIL_CHARS: usize = 2_000;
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
    pub capture_status: Option<SharedString>,
    /// Banner shown when a pinned output device is disconnected or fails to open; pauses capture
    /// and offers Retry / Use default output buttons (temporarily suspending click-through).
    pub device_issue: Option<SharedString>,
    pub stop_hint: Option<SharedString>,
    /// Clicks pass through to the app underneath, and the background fades.
    pub click_through: bool,
}

fn effective_click_through(state: &ViewState) -> bool {
    os_window::CLICK_THROUGH_SUPPORTED && state.click_through && state.device_issue.is_none()
}

pub struct Captions {
    state: ViewState,
    levels: [f32; BARS],
    initial: Option<PhysicalRect>,
    pending_rect: Option<PhysicalRect>,
    save_task: Option<Task<()>>,
    /// What the native window currently does with clicks, so the style changes only on a switch.
    click_through_applied: bool,
}

impl Render for Captions {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let text = theme.popover_foreground;
        let interim = text.opacity(0.75);
        let muted = theme.muted_foreground;
        let click_through = effective_click_through(&self.state);
        // Light surfaces need higher opacity under click-through so dark text stays legible over
        // dark video or apps underneath.
        let (bg, border) = if click_through {
            let (bg_alpha, border_alpha) = if theme.is_dark() {
                (0.6, 0.4)
            } else {
                (0.78, 0.55)
            };
            (
                theme.popover.opacity(bg_alpha),
                theme.input.opacity(border_alpha),
            )
        } else {
            (theme.popover, theme.input)
        };
        let has_text = !self.state.committed.is_empty() || !self.state.interim.is_empty();
        let device_issue = self.state.device_issue.clone();
        let viewport_width = f32::from(window.viewport_size().width);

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
                    .when(!has_text && device_issue.is_none(), |this| {
                        let empty_label = self
                            .state
                            .capture_status
                            .clone()
                            .unwrap_or_else(|| "Listening to system audio…".into());
                        this.child(div().w_full().text_color(muted).child(empty_label))
                    })
                    .when(!self.state.committed.is_empty(), |this| {
                        this.child(
                            div()
                                .w_full()
                                .text_color(text)
                                .child(self.state.committed.clone()),
                        )
                    })
                    .when(!self.state.interim.is_empty(), |this| {
                        this.child(
                            div()
                                .w_full()
                                .text_color(interim)
                                .child(format!("{}▍", self.state.interim)),
                        )
                    }),
            );

        let card = v_flex()
            .size_full()
            .px_4()
            .py_2()
            .rounded_2xl()
            .overflow_hidden()
            .bg(bg)
            .border_1()
            .border_color(border)
            .text_color(text)
            .window_control_area(WindowControlArea::Drag)
            .child(self.header(click_through, viewport_width, cx))
            .child(body)
            .when_some(device_issue, |this, message| {
                this.child(device_issue_bar(&message, cx))
            })
            .when(has_text && self.state.device_issue.is_none(), |this| {
                this.when_some(self.state.capture_status.clone(), |this, status| {
                    this.child(
                        div()
                            .flex_none()
                            .w_full()
                            .min_w_0()
                            .truncate()
                            .pt_0p5()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(muted)
                            .child(status),
                    )
                })
            });

        div().size_full().p(px(4.)).child(card)
    }
}

impl Captions {
    fn header(&self, click_through: bool, viewport_width: f32, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let stop_hint = self
            .state
            .stop_hint
            .clone()
            .filter(|_| show_stop_hint(&self.state, viewport_width));

        h_flex()
            .flex_none()
            .w_full()
            .min_w_0()
            .items_center()
            .gap_2()
            .pb_1()
            .line_height(px(16.))
            .child(
                h_flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .child(live_dot(theme.success))
                    .child(self.waveform(theme.popover_foreground)),
            )
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_medium()
                            .text_color(theme.muted_foreground)
                            .child("Live captions"),
                    )
                    .when_some(self.state.target_language.clone(), |this, target| {
                        this.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .px_1p5()
                                .py_0p5()
                                .rounded_md()
                                .bg(theme.secondary)
                                .text_xs()
                                .text_color(theme.popover_foreground)
                                .child(format!("→ {target}")),
                        )
                    }),
            )
            .when_some(self.state.notice.clone(), |this, notice| {
                this.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .font_medium()
                        .text_color(theme.primary)
                        .child(notice),
                )
            })
            .when_some(stop_hint, |this, hint| {
                this.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(hint),
                )
            })
            .child(self.header_controls(click_through, cx))
    }

    fn header_controls(&self, click_through: bool, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .flex_none()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_none()
                    .whitespace_nowrap()
                    .text_xs()
                    .text_color(if self.state.warning_soon {
                        theme.primary
                    } else {
                        theme.muted_foreground
                    })
                    .child(format!("{} / {}", self.state.elapsed, self.state.max_label)),
            )
            .map(|this| {
                if click_through {
                    // Nothing here can be clicked; the tray menu turns this off.
                    this.child(
                        Icon::new(Lucide::PointerOff)
                            .xsmall()
                            .flex_none()
                            .text_color(theme.muted_foreground),
                    )
                } else {
                    this.when(os_window::CLICK_THROUGH_SUPPORTED, |this| {
                        this.child(
                            header_button("captions-click-through", "Let clicks pass through", cx)
                                .on_click(|_, _, cx| {
                                    config::update(cx, |c| c.captions_click_through = true);
                                })
                                .child(Icon::new(Lucide::PointerOff).xsmall()),
                        )
                    })
                    .child(
                        header_button("captions-stop", "Stop live captions", cx)
                            .on_click(|_, _, cx| {
                                cx.global::<Events>().send(Event::ToggleCaptions);
                            })
                            .child("×"),
                    )
                }
            })
    }

    fn waveform(&self, color: Hsla) -> impl IntoElement {
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(2.))
            .h(px(14.))
            .children(self.levels.iter().map(move |level| {
                div()
                    .w(px(2.5))
                    .h(px(3. + level * 11.))
                    .rounded_full()
                    .bg(color)
            }))
    }
}

/// Whether the header has room for the stop-shortcut hint without crowding the title, translation
/// badge, or warning notice.
fn show_stop_hint(state: &ViewState, window_width: f32) -> bool {
    if state.stop_hint.is_none() {
        return false;
    }
    let mut min_width = 420.;
    if state.target_language.is_some() {
        min_width += 80.;
    }
    if state.notice.is_some() {
        min_width += 100.;
    }
    window_width >= min_width
}

/// A small header button. Occluding keeps the card's drag area from taking its clicks.
fn header_button(
    id: &'static str,
    tip: &'static str,
    cx: &App,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let theme = cx.theme();
    let hover_bg = theme.secondary;
    let hover_text = theme.popover_foreground;
    div()
        .id(id)
        .occlude()
        .flex()
        .flex_none()
        .items_center()
        .px_1()
        .rounded_md()
        .text_xs()
        .text_color(theme.muted_foreground)
        .hover(move |this| this.bg(hover_bg).text_color(hover_text))
        .cursor_pointer()
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
}

fn action_button(
    id: &'static str,
    label: &'static str,
    cx: &App,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let theme = cx.theme();
    let hover_border = theme.muted_foreground;
    div()
        .id(id)
        .occlude()
        .flex()
        .flex_none()
        .items_center()
        .whitespace_nowrap()
        .px_2()
        .py_0p5()
        .rounded_md()
        .bg(theme.secondary)
        .border_1()
        .border_color(theme.input)
        .text_xs()
        .font_medium()
        .text_color(theme.popover_foreground)
        .hover(move |this| this.border_color(hover_border))
        .cursor_pointer()
        .child(label)
}

fn device_issue_bar(message: &SharedString, cx: &App) -> impl IntoElement {
    h_flex()
        .flex_none()
        .w_full()
        .min_w_0()
        .items_center()
        .justify_between()
        .gap_2()
        .pt_1()
        .line_height(px(16.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_xs()
                .font_medium()
                .text_color(cx.theme().primary)
                .child(message.clone()),
        )
        .child(
            h_flex()
                .flex_none()
                .items_center()
                .gap_1p5()
                .child(
                    action_button("captions-retry-device", "Retry", cx).on_click(|_, _, cx| {
                        cx.global::<Events>().send(Event::RetryCaptionsDevice);
                    }),
                )
                .child(
                    action_button("captions-default-device", "Use default output", cx).on_click(
                        |_, _, cx| {
                            cx.global::<Events>().send(Event::UseDefaultCaptionsDevice);
                        },
                    ),
                ),
        )
}

fn live_dot(color: Hsla) -> impl IntoElement {
    div()
        .flex_none()
        .size_2()
        .rounded_full()
        .bg(color)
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
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(origin, area))),
        titlebar: None,
        focus: false,
        kind: WindowKind::PopUp,
        is_movable: true,
        // GPUI resizes only titled windows; `os_window::resizable` handles the edges instead.
        is_resizable: false,
        is_minimizable: false,
        window_min_size: Some(size(px(RESIZE_MIN.0), px(RESIZE_MIN.1))),
        window_background: WindowBackgroundAppearance::Transparent,
        ..WindowOptions::default()
    };
    cx.open_window(options, |window, cx| {
        os_window::frameless(window);
        os_window::no_activate(window);
        os_window::resizable(window);
        ui::observe_system_theme(window, cx);
        let initial = os_window::rect(window);
        if let Some((x, y, width, height)) = saved_rect(window, cx) {
            os_window::move_resize(window, x, y, width, height, cx);
        }
        let click_through = effective_click_through(&state);
        os_window::set_click_through(window, click_through);
        cx.new(|cx| {
            cx.observe_window_bounds(window, move |captions: &mut Captions, window, cx| {
                on_moved();
                let Some(rect) = os_window::rect(window) else {
                    return;
                };
                captions.pending_rect = Some(rect);
                captions.save_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(SAVE_POSITION_DEBOUNCE).await;
                    let _ = this.update(cx, |captions, cx| {
                        if let Some(rect) = captions.pending_rect.take() {
                            save_placement(rect, captions.initial, cx);
                        }
                    });
                }));
            })
            .detach();
            Captions {
                state,
                levels: [0.; BARS],
                initial,
                pending_rect: None,
                save_task: None,
                click_through_applied: click_through,
            }
        })
    })
}

/// Saved position and size to restore, falling back to the window's current bounds per axis.
fn saved_rect(window: &Window, cx: &App) -> Option<(i32, i32, i32, i32)> {
    let config = cx.global::<Config>();
    let (saved_pos, saved_size) = (config.captions_position, config.captions_size);
    if saved_pos.is_none() && saved_size.is_none() {
        return None;
    }
    let current = os_window::rect(window)?;
    let (x, y) = saved_pos.unwrap_or((current.left, current.top));
    let (width, height) = saved_size.unwrap_or((current.width(), current.height()));
    Some((x, y, width, height))
}

/// Remembers a moved or resized window, but not the default placement it opened with.
fn save_placement(rect: PhysicalRect, initial: Option<PhysicalRect>, cx: &mut App) {
    let config = cx.global::<Config>();
    let untouched = config.captions_position.is_none() && config.captions_size.is_none();
    if untouched && Some(rect) == initial {
        return;
    }
    let pos = Some((rect.left, rect.top));
    let size = Some((rect.width(), rect.height()));
    if config.captions_position != pos || config.captions_size != size {
        config::update(cx, |c| {
            c.captions_position = pos;
            c.captions_size = size;
        });
    }
}

/// Matches the native window's click handling to `state`.
fn apply_click_through(captions: &mut Captions, window: &Window) {
    let want = effective_click_through(&captions.state);
    if captions.click_through_applied != want {
        os_window::set_click_through(window, want);
        captions.click_through_applied = want;
    }
}

/// Shows the caption window with `state`, restoring its saved position and size if hidden.
pub fn show(handle: WindowHandle<Captions>, state: ViewState, cx: &mut App) -> bool {
    match handle.update(cx, |captions, window, cx| {
        captions.state = state;
        captions.levels = [0.; BARS];
        apply_click_through(captions, window);
        if let Some((x, y, width, height)) = saved_rect(window, cx) {
            os_window::move_resize_and_show_inactive(window, x, y, width, height, cx);
        } else {
            os_window::show_inactive(window, cx);
        }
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
    match handle.update(cx, |captions, window, cx| {
        captions.state = state;
        apply_click_through(captions, window);
        cx.notify();
    }) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(error = %err, "captions overlay handle is stale");
            false
        }
    }
}

fn push_level_sample(levels: &mut [f32; BARS], level: f32) -> bool {
    if level == 0. && levels.iter().all(|&bar| bar == 0.) {
        return false;
    }
    levels.rotate_left(1);
    levels[BARS - 1] = level;
    true
}

pub fn push_level(handle: WindowHandle<Captions>, level: f32, cx: &mut App) {
    let _ = handle.update(cx, |captions, _, cx| {
        if push_level_sample(&mut captions.levels, level) {
            cx.notify();
        }
    });
}

pub fn hide(handle: WindowHandle<Captions>, cx: &mut App) -> bool {
    match handle.update(cx, |captions, window, cx| {
        if let Some(rect) = captions.pending_rect.take() {
            save_placement(rect, captions.initial, cx);
        }
        captions.save_task = None;
        os_window::hide_or_remove(window, cx)
    }) {
        Ok(retained) => retained,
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
    use super::{
        BARS, MAX_WIDTH, MIN_WIDTH, RESIZE_MIN, VISIBLE_TAIL_CHARS, ViewState,
        effective_click_through, push_level_sample, show_stop_hint, tail_join, tail_slice,
    };
    use crate::os_window;

    #[test]
    fn tail_slice_keeps_short_text_and_snaps_long_text_to_word_boundary() {
        assert_eq!(tail_slice("short line"), "short line");
        let long = format!("{} alpha beta gamma", "word ".repeat(300));
        let tail = tail_slice(&long);
        assert!(tail.chars().count() <= VISIBLE_TAIL_CHARS);
        assert!(tail.ends_with("alpha beta gamma"));
        assert!(!tail.starts_with(char::is_whitespace));
    }

    #[test]
    fn tail_join_handles_empty_long_and_joined_boundaries() {
        assert_eq!(tail_join("", "  hello world  "), "hello world");
        assert_eq!(tail_join("", "   "), "");
        assert_eq!(tail_join("archived line", ""), "archived line");
        assert_eq!(tail_join("archived line", "   "), "archived line");
        assert_eq!(tail_join("first", "second"), "first second");

        let full_current = "a ".repeat(VISIBLE_TAIL_CHARS);
        let joined_full = tail_join("ignored archived prefix", &full_current);
        assert_eq!(joined_full, tail_slice(full_current.trim()));
        assert!(!joined_full.contains("ignored"));

        let long_archived = format!("start {} middle", "word ".repeat(500));
        let joined = tail_join(&long_archived, "newest words");
        assert!(joined.chars().count() <= VISIBLE_TAIL_CHARS);
        assert!(joined.ends_with("middle newest words"));
        assert!(!joined.starts_with(char::is_whitespace));
    }

    #[test]
    fn effective_click_through_respects_flag_and_suspends_on_device_issue() {
        let mut state = ViewState::default();
        assert!(!effective_click_through(&state));

        state.click_through = true;
        assert_eq!(
            effective_click_through(&state),
            os_window::CLICK_THROUGH_SUPPORTED
        );

        state.device_issue = Some("Headphones disconnected".into());
        assert!(!effective_click_through(&state));
    }

    #[test]
    fn push_level_sample_decays_to_zero_then_skips_quiet_redraws() {
        let mut levels = [0.; BARS];
        assert!(!push_level_sample(&mut levels, 0.));
        assert_eq!(levels, [0.; BARS]);

        assert!(push_level_sample(&mut levels, 0.5));
        assert_eq!(levels[BARS - 1], 0.5);

        // Shifting zeros in keeps notifying until the last non-zero bar exits.
        for _ in 0..BARS {
            assert!(push_level_sample(&mut levels, 0.));
        }
        assert_eq!(levels, [0.; BARS]);
        assert!(!push_level_sample(&mut levels, 0.));
    }

    #[test]
    fn show_stop_hint_hides_hint_when_header_would_crowd() {
        let mut state = ViewState::default();
        assert!(!show_stop_hint(&state, MAX_WIDTH));

        state.stop_hint = Some("Ctrl+Alt+K to stop".into());
        assert!(!show_stop_hint(&state, RESIZE_MIN.0));
        assert!(show_stop_hint(&state, MIN_WIDTH));

        state.target_language = Some("English".into());
        assert!(!show_stop_hint(&state, MIN_WIDTH));
        assert!(show_stop_hint(&state, MAX_WIDTH));

        state.notice = Some("Stopping in 1 min".into());
        assert!(!show_stop_hint(&state, MIN_WIDTH));
        assert!(show_stop_hint(&state, MAX_WIDTH));
    }
}
