use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{AnyElement, App, IntoElement, ParentElement as _, Styled as _, div, img, px};
use jiff::ZonedDateTime;

use super::history::{Dated, card, entry_row};
use super::{Nav, Screen, SettingsPage};
use crate::APP_ICON;
use crate::config::Config;
use crate::history::History;
use crate::hotkeys::Shortcut;

/// How many dictations Home lists.
const RECENT: usize = 3;

pub(super) fn render(nav: &Nav, cx: &App) -> impl IntoElement {
    v_flex()
        .gap_6()
        .child(header(nav, cx))
        .child(status(nav, cx))
        .child(stats(cx))
        .child(recent(nav, cx))
}

fn header(nav: &Nav, cx: &App) -> impl IntoElement {
    let greeting = match ZonedDateTime::now().hour() {
        5..12 => "Good morning",
        12..18 => "Good afternoon",
        _ => "Good evening",
    };
    let (history, settings) = (nav.clone(), nav.clone());
    h_flex()
        .justify_between()
        .child(
            v_flex()
                .gap_1()
                .child(div().text_2xl().font_semibold().child(greeting))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("Talk anywhere, and the text lands where your cursor is."),
                ),
        )
        .child(
            h_flex()
                .gap_2()
                .child(
                    Button::new("open-history")
                        .icon(Icon::new(Lucide::Clock))
                        .label("History")
                        .outline()
                        .on_click(move |_, _, cx| history.go(Screen::History, cx)),
                )
                .child(
                    Button::new("open-settings")
                        .icon(IconName::Settings)
                        .label("Settings")
                        .outline()
                        .on_click(move |_, _, cx| settings.go(Screen::Settings, cx)),
                ),
        )
}

/// What to do next: add a key, or which keys start a dictation.
fn status(nav: &Nav, cx: &App) -> impl IntoElement {
    let config = cx.global::<Config>();
    let provider = config.provider();
    let theme = cx.theme();
    let ready = config.key.is_some();
    let (title, hint): (&str, AnyElement) = if ready {
        (
            "Ready when you are",
            h_flex()
                .flex_wrap()
                .gap_1p5()
                .child("Hold")
                .child(keys(&config.hold_keys))
                .child("to talk, or press")
                .child(keys(&config.toggle_keys))
                .child("to start and stop.")
                .into_any_element(),
        )
    } else {
        (
            "Add an API key to start",
            div()
                .child(format!(
                    "Your voice is transcribed with your own {} key, kept in the system keychain.",
                    provider.name()
                ))
                .into_any_element(),
        )
    };
    let tier = if config.free_tier {
        Tag::warning()
            .outline()
            .rounded_full()
            .small()
            .child("Free tier")
    } else {
        Tag::success()
            .outline()
            .rounded_full()
            .small()
            .child("Paid tier")
    };
    let (add_key, change) = (nav.clone(), nav.clone());
    card(cx)
        .child(
            h_flex()
                .gap_5()
                .p_6()
                .child(img(APP_ICON).size(px(56.)).flex_none())
                .child(
                    v_flex()
                        .flex_1()
                        .gap_1p5()
                        .child(div().text_xl().font_semibold().child(title))
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(hint),
                        ),
                )
                .when(!ready, |this| {
                    this.child(
                        Button::new("add-key")
                            .label("Add API key")
                            .primary()
                            .on_click(move |_, window, cx| {
                                add_key.settings(SettingsPage::Speech, window, cx);
                            }),
                    )
                }),
        )
        .child(
            h_flex()
                .gap_2()
                .px_6()
                .py_3()
                .border_t_1()
                .border_color(theme.border)
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(Icon::new(Lucide::AudioLines).small())
                .child(format!(
                    "{} · {}",
                    provider.name(),
                    provider.model(&config.model).name
                ))
                .child(tier)
                .child(div().flex_1())
                .child(
                    Button::new("change-service")
                        .label("Change")
                        .ghost()
                        .small()
                        .on_click(move |_, window, cx| {
                            change.settings(SettingsPage::Speech, window, cx);
                        }),
                ),
        )
}

fn keys(shortcut: &Shortcut) -> impl IntoElement {
    h_flex().gap_1().children(shortcut.names().map(Kbd::label))
}

fn stats(cx: &App) -> impl IntoElement {
    let history = cx.global::<History>();
    let (today, total) = (history.today(), history.total());
    h_flex()
        .gap_4()
        .child(stat("Dictations today", grouped(today.dictations), cx))
        .child(stat("Words today", grouped(today.words), cx))
        .child(stat("Words all time", grouped(total.words), cx))
        .child(stat("Minutes spoken", minutes(total.seconds), cx))
}

fn stat(label: &'static str, value: String, cx: &App) -> impl IntoElement {
    card(cx)
        .flex_1()
        .gap_2()
        .px_5()
        .py_4()
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(div().text_3xl().font_semibold().child(value))
}

fn recent(nav: &Nav, cx: &App) -> impl IntoElement {
    let history = cx.global::<History>();
    let keep = cx.global::<Config>().keep_history;
    let rows: Vec<_> = history
        .entries()
        .take(RECENT)
        .enumerate()
        .map(|(ix, entry)| entry_row(entry, Dated::InRow, ix > 0, cx).into_any_element())
        .collect();
    let empty = rows.is_empty().then_some(if keep {
        "Nothing yet. What you dictate shows up here."
    } else {
        "History is off, so dictations aren't kept."
    });
    let view_all = nav.clone();
    v_flex()
        .gap_3()
        .child(
            h_flex()
                .justify_between()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().font_semibold().child("Recent dictations"))
                        .when(!keep && !rows.is_empty(), |this| {
                            this.child(
                                Tag::secondary()
                                    .outline()
                                    .rounded_full()
                                    .small()
                                    .child("History off"),
                            )
                        }),
                )
                .child(
                    Button::new("view-history")
                        .label("View all")
                        .ghost()
                        .small()
                        .on_click(move |_, _, cx| view_all.go(Screen::History, cx)),
                ),
        )
        .child(
            card(cx)
                .px_4()
                .children(rows)
                .when_some(empty, |this, message| {
                    this.child(
                        div()
                            .py_6()
                            .text_sm()
                            .text_center()
                            .text_color(cx.theme().muted_foreground)
                            .child(message),
                    )
                }),
        )
}

/// `12,345`.
fn grouped(n: u64) -> String {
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

/// Whole minutes, or one decimal while there are few.
fn minutes(seconds: f64) -> String {
    let minutes = seconds / 60.;
    if minutes == 0. {
        "0".into()
    } else if minutes < 10. {
        format!("{minutes:.1}")
    } else {
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "spoken minutes fit a u64"
        )]
        grouped(minutes.round() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::{grouped, minutes};

    #[test]
    fn numbers_read_naturally() {
        assert_eq!(grouped(7), "7");
        assert_eq!(grouped(1234), "1,234");
        assert_eq!(grouped(1_234_567), "1,234,567");
        assert_eq!(minutes(0.), "0");
        assert_eq!(minutes(90.), "1.5");
        assert_eq!(minutes(60. * 1234.), "1,234");
    }
}
