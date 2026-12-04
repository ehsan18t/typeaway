use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClipboardItem, Div, Entity, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div,
};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

use super::{Nav, heading};
use crate::app::{Event, Events};
use crate::config::{self, Config};
use crate::history::{self, Entry, History, Transcript};

pub(super) fn render(nav: &Nav, search: &Entity<InputState>, cx: &App) -> impl IntoElement {
    let query = search.read(cx).value().trim().to_lowercase();
    let history = cx.global::<History>();
    let keep = cx.global::<Config>().keep_history;
    let entries: Vec<&Entry> = history
        .entries()
        .filter(|entry| query.is_empty() || matches(entry, &query))
        .collect();
    let list = if entries.is_empty() {
        empty(&query, keep).into_any_element()
    } else {
        by_day(&entries, cx).into_any_element()
    };
    v_flex()
        .gap_5()
        .child(
            h_flex()
                .justify_between()
                .child(heading(
                    nav,
                    "History",
                    "Everything you've dictated, kept only on this computer.",
                    cx,
                ))
                .child(
                    Button::new("clear-history")
                        .icon(Icon::new(Lucide::Trash))
                        .label("Clear all")
                        .outline()
                        .disabled(history.is_empty())
                        .on_click(|_, window, cx| confirm_clear(window, cx)),
                ),
        )
        .when(!keep, |this| this.child(history_off(cx)))
        .child(
            Input::new(search)
                .prefix(Icon::new(IconName::Search).small())
                .cleanable(true),
        )
        .child(list)
}

fn matches(entry: &Entry, query: &str) -> bool {
    match &entry.transcript {
        Transcript::Text(text) | Transcript::Failed(text) => text.to_lowercase().contains(query),
    }
}

fn by_day(entries: &[&Entry], cx: &App) -> impl IntoElement {
    let today = ZonedDateTime::now().date();
    let mut days = v_flex().gap_6();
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
        rows.push(entry_row(entry, Dated::ByHeading, !rows.is_empty(), cx).into_any_element());
    }
    if let Some(day) = day {
        days = days.child(day_block(day, today, rows, cx));
    }
    days
}

fn day_block(day: Date, today: Date, rows: Vec<AnyElement>, cx: &App) -> impl IntoElement {
    let label = if day == today {
        "TODAY".to_owned()
    } else if today.yesterday().is_ok_and(|yesterday| yesterday == day) {
        "YESTERDAY".to_owned()
    } else {
        day.strftime("%A, %-d %B").to_string().to_uppercase()
    };
    v_flex()
        .gap_2()
        .child(
            div()
                .text_xs()
                .font_semibold()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(card(cx).px_4().children(rows))
}

/// The rounded panel Home and History group things in.
pub(super) fn card(cx: &App) -> Div {
    v_flex()
        .rounded_xl()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().group_box)
}

/// Whether a row is listed under its day's heading, or on its own and so names its day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Dated {
    ByHeading,
    InRow,
}

/// One dictation with its time, length and actions; Home's recent list uses it too. `divided`
/// draws a line above it.
pub(super) fn entry_row(entry: &Entry, dated: Dated, divided: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (body, text) = match &entry.transcript {
        Transcript::Text(text) => (
            div().text_sm().child(text.clone()).into_any_element(),
            Some(text.clone()),
        ),
        Transcript::Failed(error) => (
            h_flex()
                .gap_2()
                .text_sm()
                .child(
                    Tag::danger()
                        .outline()
                        .rounded_full()
                        .small()
                        .child("Failed"),
                )
                .child(
                    div()
                        .min_w_0()
                        .text_color(theme.muted_foreground)
                        .child(error.clone()),
                )
                .into_any_element(),
            None,
        ),
    };
    let mut meta = Vec::new();
    if let Some(words) = word_count(entry.words()) {
        meta.push(words);
    }
    meta.push(clock(entry.seconds));
    if entry.has_audio {
        meta.push("recording saved".into());
    }
    h_flex()
        .items_start()
        .gap_4()
        .py_3p5()
        .when(divided, |row| row.border_t_1().border_color(theme.border))
        .child(
            v_flex()
                .w_16()
                .flex_none()
                .pt_0p5()
                .gap_0p5()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(local(entry.at).strftime("%-I:%M %p").to_string())
                .when(dated == Dated::InRow, |this| {
                    let date = local(entry.at).date();
                    let today = ZonedDateTime::now().date();
                    this.when(date != today, |this| this.child(day_name(date, today)))
                }),
        )
        .child(
            v_flex().flex_1().min_w_0().gap_1p5().child(body).child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(meta.join(" · ")),
            ),
        )
        .child(actions(entry, text))
}

/// Copy, retry and remove, as fit the entry.
fn actions(entry: &Entry, text: Option<String>) -> impl IntoElement {
    let id = entry.id;
    h_flex()
        .flex_none()
        .gap_1()
        .when_some(text, |this, text| {
            this.child(
                Button::new(SharedString::from(format!("copy-{id}")))
                    .icon(IconName::Copy)
                    .ghost()
                    .small()
                    .tooltip("Copy text")
                    .on_click(move |_, window, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                        window.push_notification("Copied to the clipboard", cx);
                    }),
            )
        })
        .when(entry.has_audio, |this| {
            this.child(
                Button::new(SharedString::from(format!("retry-{id}")))
                    .icon(Icon::new(Lucide::RotateCw))
                    .ghost()
                    .small()
                    .tooltip("Transcribe the recording again")
                    .on_click(move |_, _, cx| {
                        cx.global::<Events>().send(Event::RetryEntry(id));
                    }),
            )
        })
        .child(
            Button::new(SharedString::from(format!("delete-{id}")))
                .icon(Icon::new(Lucide::Trash))
                .ghost()
                .small()
                .tooltip("Remove, with its recording")
                .on_click(move |_, _, cx| history::delete(cx, id)),
        )
}

fn empty(query: &str, keep: bool) -> impl IntoElement {
    let (title, description) = if !query.is_empty() {
        ("No matches", "Nothing you've dictated contains that.")
    } else if keep {
        (
            "No dictations yet",
            "Hold your shortcut anywhere and start talking. What you say shows up here.",
        )
    } else {
        ("History is off", "Turn it on to keep what you dictate.")
    };
    Empty::new().py_16().header(
        EmptyHeader::new()
            .media(
                EmptyMedia::new()
                    .with_variant(EmptyMediaVariant::Icon)
                    .child(Icon::new(Lucide::Clock)),
            )
            .title(EmptyTitle::new().child(title))
            .description(EmptyDescription::new().child(description)),
    )
}

fn history_off(cx: &App) -> impl IntoElement {
    card(cx)
        .flex_row()
        .items_center()
        .gap_3()
        .px_4()
        .py_3()
        .child(Icon::new(IconName::Info).text_color(cx.theme().info))
        .child(
            div()
                .flex_1()
                .text_sm()
                .child("History is off, so new dictations aren't saved."),
        )
        .child(
            Button::new("enable-history")
                .label("Turn on")
                .primary()
                .small()
                .on_click(|_, _, cx| config::update(cx, |c| c.keep_history = true)),
        )
}

/// Asks before deleting every saved dictation and recording.
pub(super) fn confirm_clear(window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, |alert, _, _| {
        alert
            .icon(Icon::new(IconName::TriangleAlert))
            .title("Clear history?")
            .description(
                "This deletes every saved dictation and recording from this computer. It can't \
                 be undone.",
            )
            .ok_text("Clear history")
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

/// `m:ss`, the way recordings are usually timed.
fn clock(seconds: f64) -> String {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a recording lasts seconds to minutes"
    )]
    let seconds = seconds.round() as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn word_count(words: u64) -> Option<String> {
    match words {
        0 => None,
        1 => Some("1 word".into()),
        _ => Some(format!("{words} words")),
    }
}

#[cfg(test)]
mod tests {
    use super::word_count;

    #[test]
    fn word_count_pluralizes_correctly() {
        assert_eq!(word_count(0), None);
        assert_eq!(word_count(1).as_deref(), Some("1 word"));
        assert_eq!(word_count(2).as_deref(), Some("2 words"));
    }
}
