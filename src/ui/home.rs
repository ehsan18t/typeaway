use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::setting::{SettingGroup, SettingItem, SettingPage};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Div, IntoElement, ParentElement as _, SharedString, Styled as _, Window, div,
    img,
};

use super::history::entry_row;
use super::{Nav, Page};
use crate::APP_ICON;
use crate::config::Config;
use crate::history::History;
use crate::hotkeys::Shortcut;

/// How many dictations Home lists.
const RECENT: usize = 4;

pub(super) fn page(nav: Nav) -> SettingPage {
    SettingPage::new("Home")
        .icon(Icon::new(Lucide::House))
        .description("Your dictation at a glance.")
        .group(
            SettingGroup::new()
                .variant(GroupBoxVariant::Normal)
                .item(SettingItem::render(move |_, window, cx| {
                    render(&nav, window, cx)
                })),
        )
}

fn render(nav: &Nav, _: &mut Window, cx: &mut App) -> AnyElement {
    v_flex()
        .gap_4()
        .w_full()
        .child(status(nav, cx))
        .child(stats(cx))
        .child(recent(nav, cx))
        .into_any_element()
}

fn card(cx: &App) -> Div {
    v_flex()
        .rounded_xl()
        .border_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().group_box)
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
                .child("anywhere to talk, or press")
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
        Tag::warning().small().child("Free tier")
    } else {
        Tag::success().small().child("Paid tier")
    };
    let go_speech = nav.clone();
    let add_key = nav.clone();
    card(cx)
        .child(
            h_flex()
                .gap_4()
                .p_5()
                .child(img(APP_ICON).size_12().flex_none())
                .child(
                    v_flex()
                        .flex_1()
                        .gap_1()
                        .child(div().text_lg().font_semibold().child(title))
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
                            .on_click(move |_, _, cx| add_key.go(Page::Speech, cx)),
                    )
                }),
        )
        .child(
            h_flex()
                .gap_2()
                .px_5()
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
                        .on_click(move |_, _, cx| go_speech.go(Page::Speech, cx)),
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
        .gap_3()
        .child(stat("Today", grouped(today.dictations), "dictations", cx))
        .child(stat("Today", grouped(today.words), "words", cx))
        .child(stat("All time", grouped(total.words), "words", cx))
        .child(stat(
            "All time",
            minutes(total.seconds),
            "minutes spoken",
            cx,
        ))
}

fn stat(period: &'static str, value: String, unit: &'static str, cx: &App) -> impl IntoElement {
    let muted = cx.theme().muted_foreground;
    card(cx)
        .flex_1()
        .gap_1()
        .p_4()
        .child(div().text_xs().text_color(muted).child(period))
        .child(div().text_2xl().font_semibold().child(value))
        .child(div().text_xs().text_color(muted).child(unit))
}

fn recent(nav: &Nav, cx: &App) -> impl IntoElement {
    let history = cx.global::<History>();
    let keep = cx.global::<Config>().keep_history;
    let rows: Vec<_> = history
        .entries()
        .take(RECENT)
        .enumerate()
        .map(|(ix, entry)| entry_row(entry, ix > 0, cx).into_any_element())
        .collect();
    let empty: Option<SharedString> = if !keep {
        Some("History is off, so dictations aren't kept.".into())
    } else if rows.is_empty() {
        Some("Nothing yet. What you dictate shows up here.".into())
    } else {
        None
    };
    let view_all = nav.clone();
    card(cx)
        .px_5()
        .py_4()
        .child(
            h_flex()
                .justify_between()
                .pb_1()
                .child(div().font_semibold().child("Recent dictations"))
                .child(
                    Button::new("view-history")
                        .label("View all")
                        .ghost()
                        .small()
                        .on_click(move |_, _, cx| view_all.go(Page::History, cx)),
                ),
        )
        .children(rows)
        .when_some(empty, |this, message| {
            this.child(
                div()
                    .py_3()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(message),
            )
        })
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
        assert_eq!(minutes(90.), "1.5");
        assert_eq!(minutes(60. * 1234.), "1,234");
    }
}
