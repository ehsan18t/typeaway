//! The History screen: everything kept on this computer, newest first, grouped by day.

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, ClipboardItem, Entity, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled, WeakEntity, Window,
    div, px,
};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

use super::MainView;
use crate::app::{Event, Events};
use crate::config::{self, Config};
use crate::history::{self, Entry, EntryKind, History, Transcript};

/// Text longer than this folds to two lines, with a way to show all of it.
const FOLD_AFTER_CHARS: usize = 180;
/// Cap how much of a long transcript we scan per frame when rendering a folded preview.
const FOLD_PREVIEW_CHARS: usize = 300;

pub(super) fn render(
    view: &WeakEntity<MainView>,
    state: &MainView,
    search: &Entity<InputState>,
    cx: &App,
) -> AnyElement {
    let config = cx.global::<Config>();
    let history = cx.global::<History>();
    let query = search.read(cx).value().trim().to_lowercase();
    let entries: Vec<&Entry> = history
        .entries()
        .filter(|entry| query.is_empty() || matches(entry, &query))
        .collect();

    let list = if !entries.is_empty() {
        by_day(&entries, view, state, cx).into_any_element()
    } else if !query.is_empty() {
        quiet(format!("Nothing you've dictated contains \"{query}\"."), cx).into_any_element()
    } else if config.keep_history {
        let keys = config.hold_keys.names().collect::<Vec<_>>().join(" + ");
        empty(
            "Nothing dictated yet",
            format!("Hold {keys} anywhere and start talking. What you say shows up here."),
        )
        .into_any_element()
    } else {
        history_off().into_any_element()
    };

    v_flex()
        .gap_6()
        .when(!history.is_empty(), |this| {
            this.child(search_row(search, cx))
        })
        .when(!config.keep_history && !history.is_empty(), |this| {
            this.child(history_paused(cx))
        })
        .child(list)
        .into_any_element()
}

/// Search, with Ctrl+F shown, and a menu for what applies to all dictations.
fn search_row(search: &Entity<InputState>, cx: &App) -> impl IntoElement {
    h_flex()
        .gap_2()
        .child(
            div().flex_1().child(
                Input::new(search)
                    .prefix(Icon::new(IconName::Search).small())
                    .suffix(Kbd::label("Ctrl F"))
                    .cleanable(true),
            ),
        )
        .child(
            Button::new("history-menu")
                .icon(IconName::Ellipsis)
                .ghost()
                .tooltip("More")
                .dropdown_menu_with_anchor(Anchor::TopRight, |menu, _, _| {
                    menu.item(
                        PopupMenuItem::new("Clear all history…")
                            .icon(Icon::new(Lucide::Trash))
                            .on_click(|_, window, cx| confirm_clear(window, cx)),
                    )
                }),
        )
        .text_color(cx.theme().foreground)
}

fn matches(entry: &Entry, query: &str) -> bool {
    match &entry.transcript {
        Transcript::Text(text) | Transcript::Failed(text) => contains_ignore_case(text, query),
    }
}

/// Case-insensitive substring check against an already-lowercased needle without allocating a
/// lowercased copy of `haystack`.
fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if needle_lower.is_ascii() {
        return haystack
            .as_bytes()
            .windows(needle_lower.len())
            .any(|window| window.eq_ignore_ascii_case(needle_lower.as_bytes()));
    }
    let Some(first) = needle_lower.chars().next() else {
        return true;
    };
    for (idx, ch) in haystack.char_indices() {
        if ch.to_lowercase().next() != Some(first) {
            continue;
        }
        let mut hay = haystack[idx..].chars().flat_map(char::to_lowercase);
        if needle_lower.chars().all(|n| hay.next() == Some(n)) {
            return true;
        }
    }
    false
}

/// The newest dictation, when it failed and its banner wasn't dismissed.
pub(super) fn waiting<'a>(history: &'a History, state: &MainView) -> Option<&'a Entry> {
    history
        .waiting()
        .filter(|entry| state.dismissed != Some(entry.id))
}

/// The newest dictation failed: say so up top, with a way to try again.
pub(super) fn banner(entry: &Entry, view: WeakEntity<MainView>, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let Transcript::Failed(reason) = &entry.transcript else {
        unreachable!("only a failed dictation is waiting");
    };
    let id = entry.id;
    let saved = if entry.has_audio {
        "The recording is saved."
    } else {
        "The recording wasn't saved."
    };
    h_flex()
        .gap_3()
        .px_4()
        .py_3()
        .rounded_xl()
        .bg(theme.primary.opacity(0.08))
        .text_sm()
        .child(
            div()
                .size_1p5()
                .flex_none()
                .rounded_full()
                .bg(theme.primary),
        )
        .child(
            div()
                .flex_1()
                .child(
                    div()
                        .text_color(theme.primary)
                        .child("Your last dictation didn't go through."),
                )
                .child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child(format!("{reason} {saved}")),
                ),
        )
        .child(
            Button::new("dismiss-failure")
                .label("Dismiss")
                .ghost()
                .small()
                .on_click(move |_, _, cx| {
                    let _ = view.update(cx, |main, cx| {
                        main.dismissed = Some(id);
                        cx.notify();
                    });
                }),
        )
        .when(entry.has_audio, |this| {
            this.child(
                Button::new("retry-failure")
                    .label("Retry")
                    .primary()
                    .small()
                    .on_click(move |_, _, cx| cx.global::<Events>().send(Event::RetryEntry(id))),
            )
        })
}

fn history_paused(cx: &App) -> impl IntoElement {
    h_flex()
        .gap_3()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(
            div()
                .flex_1()
                .child("History is off, so new dictations aren't kept."),
        )
        .child(
            Button::new("enable-history")
                .label("Turn on")
                .outline()
                .small()
                .on_click(|_, _, cx| config::update(cx, |c| c.keep_history = true)),
        )
}

fn history_off() -> impl IntoElement {
    Empty::new().py_16().header(
        EmptyHeader::new()
            .media(
                EmptyMedia::new()
                    .with_variant(EmptyMediaVariant::Icon)
                    .child(Icon::new(Lucide::List)),
            )
            .title(EmptyTitle::new().child("History is off"))
            .description(
                EmptyDescription::new()
                    .child("Transcripts and recordings aren't saved on this device.")
                    .child(
                        h_flex().mt_3().justify_center().child(
                            Switch::new("keep-history")
                                .label("Save history")
                                .checked(false)
                                .on_click(|&on, _, cx| config::update(cx, |c| c.keep_history = on)),
                        ),
                    ),
            ),
    )
}

fn empty(title: &'static str, description: String) -> impl IntoElement {
    Empty::new().py_16().header(
        EmptyHeader::new()
            .media(
                EmptyMedia::new()
                    .with_variant(EmptyMediaVariant::Icon)
                    .child(Icon::new(IconName::Mic)),
            )
            .title(EmptyTitle::new().child(title))
            .description(EmptyDescription::new().child(description)),
    )
}

fn quiet(message: String, cx: &App) -> impl IntoElement {
    div()
        .py_8()
        .text_sm()
        .text_center()
        .text_color(cx.theme().muted_foreground)
        .child(message)
}

fn by_day(
    entries: &[&Entry],
    view: &WeakEntity<MainView>,
    state: &MainView,
    cx: &App,
) -> impl IntoElement {
    let today = ZonedDateTime::now().date();
    let mut days = v_flex().gap_5();
    let mut rows = Vec::new();
    let mut day = None;
    for entry in entries {
        let date = local(entry.at).date();
        if day != Some(date) {
            if let Some(day) = day {
                days = days.child(day_block(day, today, std::mem::take(&mut rows), cx));
            }
            day = Some(date);
        }
        rows.push(row(entry, Dated::ByHeading, view, state, cx).into_any_element());
    }
    if let Some(day) = day {
        days = days.child(day_block(day, today, rows, cx));
    }
    days
}

fn day_block(day: Date, today: Date, rows: Vec<AnyElement>, cx: &App) -> impl IntoElement {
    let label = if day == today {
        "Today".to_owned()
    } else if today.yesterday().is_ok_and(|yesterday| yesterday == day) {
        "Yesterday".to_owned()
    } else {
        day.strftime("%A, %-d %B").to_string()
    };
    v_flex()
        .gap_2()
        .child(
            div()
                .px_1()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(list(rows, cx))
}

/// Rows separated by hairlines.
pub(super) fn list(rows: Vec<AnyElement>, cx: &App) -> impl IntoElement {
    let border = cx.theme().border;
    v_flex().children(rows.into_iter().enumerate().map(|(ix, row)| {
        div()
            .py_0p5()
            .when(ix > 0, |this| this.border_t_1().border_color(border))
            .child(row)
    }))
}

/// Whether a row sits under its day's heading, or on its own and so names its day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dated {
    ByHeading,
    InRow,
}

/// One dictation. Clicking it copies the text; Retry and Remove show on hover.
pub(super) fn row(
    entry: &Entry,
    dated: Dated,
    view: &WeakEntity<MainView>,
    state: &MainView,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let id = entry.id;
    let group = SharedString::from(format!("dictation-{id}"));
    let copied = state.copied == Some(id);
    let body = body(entry, view, state, cx);
    let failed = matches!(entry.transcript, Transcript::Failed(_));
    let side = if copied {
        div()
            .text_xs()
            .text_color(theme.success)
            .child("Copied")
            .into_any_element()
    } else {
        h_flex()
            .gap_1()
            .child(
                actions(entry, view)
                    .invisible()
                    .group_hover(group.clone(), Styled::visible),
            )
            .when(failed && entry.has_audio, |this| {
                this.child(retry(entry.id, cx))
            })
            .when(!failed || !entry.has_audio, |this| {
                this.child(
                    div()
                        .min_w_10()
                        .whitespace_nowrap()
                        .text_right()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(length(entry.seconds)),
                )
            })
            .into_any_element()
    };
    let text = match &entry.transcript {
        Transcript::Text(text) => Some(text.clone()),
        Transcript::Failed(_) => None,
    };
    let view = view.clone();
    h_flex()
        .id(group.clone())
        .group(group)
        .items_start()
        .gap_4()
        .px_3()
        .py_2p5()
        .rounded_lg()
        .hover(|this| this.bg(theme.list_hover))
        .when_some(text, |this, text| {
            this.cursor_pointer().on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                let _ = view.update(cx, |main, cx| main.mark_copied(id, cx));
            })
        })
        .child(
            div()
                .w_12()
                .flex_none()
                .pt_0p5()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(local(entry.at).strftime("%H:%M").to_string())
                .when(dated == Dated::InRow, |this| {
                    let date = local(entry.at).date();
                    let today = ZonedDateTime::now().date();
                    this.when(date != today, |this| this.child(day_name(date, today)))
                }),
        )
        .child(div().flex_1().min_w_0().child(body))
        .child(h_flex().flex_none().h_5().items_center().child(side))
}

/// The text, folded when long, or why the dictation failed.
fn body(entry: &Entry, view: &WeakEntity<MainView>, state: &MainView, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let id = entry.id;
    match &entry.transcript {
        Transcript::Text(text) => {
            let long = text.chars().nth(FOLD_AFTER_CHARS).is_some();
            let open = state.expanded.contains(&id);
            // Folded, collapse only a bounded prefix so multi-hour transcripts don't stutter hover.
            let shown = if long && !open {
                let prefix: String = text.chars().take(FOLD_PREVIEW_CHARS).collect();
                prefix.split_whitespace().collect::<Vec<_>>().join(" ")
            } else {
                text.clone()
            };
            v_flex()
                .gap_1()
                .when(entry.kind == EntryKind::Captions, |this| {
                    this.child(
                        div()
                            .text_xs()
                            .font_medium()
                            .text_color(theme.muted_foreground)
                            .child("Captions"),
                    )
                })
                .child(
                    div()
                        .id(SharedString::from(format!("text-{id}")))
                        .text_sm()
                        .when(long && !open, |this| this.line_clamp(2).text_ellipsis())
                        .when(long && open, |this| {
                            this.max_h(px(280.)).overflow_y_scroll()
                        })
                        .child(shown),
                )
                .when(long, |this| {
                    let view = view.clone();
                    this.child(
                        h_flex().child(
                            Button::new(SharedString::from(format!("fold-{id}")))
                                .label(if open { "Show less" } else { "Show all" })
                                .link()
                                .xsmall()
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    let _ = view.update(cx, |main, cx| {
                                        if !main.expanded.remove(&id) {
                                            main.expanded.insert(id);
                                        }
                                        cx.notify();
                                    });
                                }),
                        ),
                    )
                })
                .into_any_element()
        }
        Transcript::Failed(reason) => div()
            .text_sm()
            .child(
                div()
                    .text_color(theme.primary)
                    .child(format!("Didn't go through. {reason}")),
            )
            .when(entry.has_audio, |this| {
                this.child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child("The recording is saved."),
                )
            })
            .into_any_element(),
    }
}

/// Copy, for text, and Remove.
fn actions(entry: &Entry, view: &WeakEntity<MainView>) -> gpui_kit::Div {
    let id = entry.id;
    let text = match &entry.transcript {
        Transcript::Text(text) => Some(text.clone()),
        Transcript::Failed(_) => None,
    };
    let view = view.clone();
    h_flex()
        .gap_0p5()
        .when_some(text, |this, text| {
            this.child(
                Button::new(SharedString::from(format!("copy-{id}")))
                    .icon(IconName::Copy)
                    .ghost()
                    .xsmall()
                    .tooltip("Copy")
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                        let _ = view.update(cx, |main, cx| main.mark_copied(id, cx));
                    }),
            )
        })
        .child(
            Button::new(SharedString::from(format!("delete-{id}")))
                .icon(Icon::new(Lucide::Trash))
                .ghost()
                .xsmall()
                .tooltip(if entry.has_audio {
                    "Remove, with its recording"
                } else {
                    "Remove"
                })
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    history::delete(cx, id);
                }),
        )
}

/// Transcribes a failed dictation's saved recording again.
fn retry(id: u64, cx: &App) -> impl IntoElement {
    Button::new(SharedString::from(format!("retry-{id}")))
        .icon(IconName::RotateCw)
        .ghost()
        .xsmall()
        .text_color(cx.theme().primary)
        .tooltip("Try again")
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            cx.global::<Events>().send(Event::RetryEntry(id));
        })
}

/// Asks before deleting every saved dictation, caption transcript and recording.
pub(super) fn confirm_clear(window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, |alert, _, _| {
        alert
            .icon(Icon::new(IconName::TriangleAlert))
            .title("Clear all history?")
            .description(
                "This deletes every saved dictation, caption transcript and recording from this \
                 computer. It can't be undone.",
            )
            .ok_text("Clear all")
            .ok_variant(ButtonVariant::Danger)
            .show_cancel(true)
            .on_ok(|_, _, cx| {
                history::clear(cx);
                true
            })
    });
}

/// "Yesterday" or "3 Dec", for a day before today.
fn day_name(day: Date, today: Date) -> String {
    if today.yesterday().is_ok_and(|yesterday| yesterday == day) {
        "Yesterday".into()
    } else {
        day.strftime("%-d %b").to_string()
    }
}

fn local(at: Timestamp) -> ZonedDateTime {
    at.to_zoned_datetime(TimeZone::system())
}

/// `8s` for short recordings, `1:05` for minutes, `1h 15m` from an hour up.
fn length(seconds: f64) -> String {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a recording lasts seconds to hours"
    )]
    let seconds = seconds.round() as u64;
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    } else {
        let hours = seconds / 3600;
        let mins = (seconds % 3600) / 60;
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {mins}m")
        }
    }
}

/// `12,345`.
pub(super) fn grouped(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `40 sec`, `11 min`, `2 h 5 min`.
pub(super) fn minutes(seconds: f64) -> String {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "durations are positive and far below u64::MAX seconds"
    )]
    let seconds = seconds.round() as u64;
    let minutes = (seconds + 30) / 60;
    match (seconds, minutes / 60, minutes % 60) {
        (0..60, _, _) => format!("{seconds} sec"),
        (_, 0, minutes) => format!("{minutes} min"),
        (_, hours, 0) => format!("{hours} h"),
        (_, hours, minutes) => format!("{hours} h {minutes} min"),
    }
}

#[cfg(test)]
mod tests {
    use super::{contains_ignore_case, grouped, length, minutes};

    #[test]
    fn numbers_read_naturally() {
        assert_eq!(grouped(1), "1");
        assert_eq!(grouped(1234), "1,234");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(length(8.4), "8s");
        assert_eq!(length(65.), "1:05");
        assert_eq!(minutes(40.), "40 sec");
        assert_eq!(minutes(90.), "2 min");
        assert_eq!(minutes(3600.), "1 h");
        assert_eq!(minutes(3900.), "1 h 5 min");
    }

    #[test]
    fn case_insensitive_search_handles_ascii_and_unicode() {
        assert!(contains_ignore_case("Hello World", ""));
        assert!(contains_ignore_case("Hello World", "world"));
        assert!(contains_ignore_case("café — HELLO!", "hello"));
        assert!(!contains_ignore_case("hi", "hello"));
        assert!(contains_ignore_case("Un CAFÉ s'il vous plaît", "café"));
        assert!(contains_ignore_case("Привет мир", "привет"));
        assert!(contains_ignore_case("আমি বাংলায় গান গাই", "বাংলা"));
        assert!(!contains_ignore_case("Un café", "thé"));
    }
}
