use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::empty::{
    Empty, EmptyDescription, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle,
};
use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::setting::{SettingGroup, SettingItem, SettingPage};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClipboardItem, Entity, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window, div,
};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

use crate::config::{self, Config};
use crate::history::{self, Entry, History};

pub(super) fn page(search: Entity<InputState>) -> SettingPage {
    SettingPage::new("History")
        .icon(Icon::new(Lucide::Clock))
        .description("Everything you've dictated, newest first. Saved only on this computer.")
        .group(
            SettingGroup::new()
                .variant(GroupBoxVariant::Normal)
                .item(SettingItem::render(move |_, window, cx| {
                    render(&search, window, cx)
                })),
        )
}

fn render(search: &Entity<InputState>, _: &mut Window, cx: &mut App) -> AnyElement {
    let query = search.read(cx).value().trim().to_lowercase();
    let history = cx.global::<History>();
    let keep = cx.global::<Config>().keep_history;
    let toolbar = h_flex()
        .gap_2()
        .child(
            Input::new(search)
                .prefix(Icon::new(IconName::Search).small())
                .cleanable(true)
                .flex_1(),
        )
        .child(
            Button::new("clear-history")
                .icon(Icon::new(Lucide::Trash))
                .label("Clear all")
                .outline()
                .disabled(history.is_empty())
                .on_click(|_, window, cx| confirm_clear(window, cx)),
        );

    let entries: Vec<&Entry> = history
        .entries()
        .filter(|entry| query.is_empty() || entry.text.to_lowercase().contains(&query))
        .collect();
    let list = if entries.is_empty() {
        empty(&query, keep).into_any_element()
    } else {
        by_day(&entries, cx).into_any_element()
    };
    v_flex()
        .gap_4()
        .w_full()
        .when(!keep, |this| this.child(history_off(cx)))
        .child(toolbar)
        .child(list)
        .into_any_element()
}

fn by_day(entries: &[&Entry], cx: &App) -> impl IntoElement {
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
        rows.push(entry_row(entry, !rows.is_empty(), cx).into_any_element());
    }
    if let Some(day) = day {
        days = days.child(day_block(day, today, rows, cx));
    }
    days
}

fn day_block(day: Date, today: Date, rows: Vec<AnyElement>, cx: &App) -> impl IntoElement {
    let label: SharedString = if day == today {
        "Today".into()
    } else if today.yesterday().is_ok_and(|yesterday| yesterday == day) {
        "Yesterday".into()
    } else {
        day.strftime("%A, %-d %B").to_string().into()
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
        .child(
            v_flex()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().group_box)
                .px_4()
                .children(rows),
        )
}

/// One dictation with its time, length and actions; Home's recent list uses it too. `divided`
/// draws a line above it.
pub(super) fn entry_row(entry: &Entry, divided: bool, cx: &App) -> impl IntoElement {
    let id = entry.at.as_millisecond();
    let text = entry.text.clone();
    let at = entry.at;
    let theme = cx.theme();
    h_flex()
        .items_start()
        .gap_4()
        .py_3()
        .when(divided, |row| row.border_t_1().border_color(theme.border))
        .child(
            div()
                .w_16()
                .flex_none()
                .pt_0p5()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(local(entry.at).strftime("%-I:%M %p").to_string()),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().text_sm().child(entry.text.clone()))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!(
                            "{} words · {}",
                            entry.words(),
                            clock(entry.seconds)
                        )),
                ),
        )
        .child(
            h_flex()
                .flex_none()
                .gap_1()
                .child(
                    Button::new(SharedString::from(format!("copy-{id}")))
                        .icon(IconName::Copy)
                        .ghost()
                        .xsmall()
                        .tooltip("Copy")
                        .on_click(move |_, window, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                            window.push_notification("Copied to the clipboard", cx);
                        }),
                )
                .child(
                    Button::new(SharedString::from(format!("delete-{id}")))
                        .icon(Icon::new(Lucide::Trash))
                        .ghost()
                        .xsmall()
                        .tooltip("Delete")
                        .on_click(move |_, _, cx| history::delete(cx, at)),
                ),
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
    Empty::new().py_12().header(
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
    h_flex()
        .gap_3()
        .px_4()
        .py_3()
        .rounded_lg()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().group_box)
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

/// Asks before deleting every saved dictation.
pub(super) fn confirm_clear(window: &mut Window, cx: &mut App) {
    window.open_alert_dialog(cx, |alert, _, _| {
        alert
            .icon(Icon::new(IconName::TriangleAlert))
            .title("Clear history?")
            .description(
                "This deletes every saved dictation from this computer. It can't be undone.",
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
