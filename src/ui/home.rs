//! The Home screen, once set up: the icon's wave, moving with the voice while recording; the
//! shortcut; usage stats; a failed dictation, if any; and the latest dictations.

use std::time::Duration;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::popover::Popover;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, Animation, AnimationExt as _, AnyElement, App, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled,
    Transformation, WeakEntity, Window, div, pulsating_between, px, radians, size, svg,
};

use super::history::{Dated, banner, grouped, list, minutes, row, waiting};
use super::segmented::{pill_shell, segmented};
use super::theme::{accent_swatches, dark_palette_swatches, sync_theme};
use super::{MainView, Screen, list_microphones};
use crate::WAVE_LARGE;
use crate::app::Activity;
use crate::config::{self, Config, DarkPalette, ThemePreference};
use crate::history::{EntryKind, History, StatsRange};

/// How many dictations Home lists.
const RECENT: usize = 3;

pub(super) fn render(
    view: &WeakEntity<MainView>,
    state: &MainView,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let usage = stats(window, cx);
    let toggle = theme_toggle(window, cx);
    let history = cx.global::<History>();
    v_flex()
        .relative()
        .gap_8()
        .child(hero(cx))
        .child(usage)
        .when_some(waiting(history, state), |this, entry| {
            this.child(banner(entry, view.clone(), cx))
        })
        .child(recent(view, state, cx))
        .child(
            h_flex()
                .absolute()
                .top_0()
                .right_0()
                .items_center()
                .gap_2()
                .child(appearance_picker(cx))
                .child(toggle),
        )
        .into_any_element()
}

/// Compact palette trigger next to the theme toggle for quick dark palette and accent switching.
fn appearance_picker(cx: &App) -> impl IntoElement {
    Popover::new("home-appearance")
        .anchor(Anchor::TopRight)
        .trigger(
            Button::new("home-appearance-trigger")
                .icon(Icon::new(Lucide::Palette).size_4())
                .ghost()
                .rounded(px(16.))
                .text_color(cx.theme().muted_foreground)
                .tooltip("Appearance"),
        )
        .content(|_, _, cx| appearance_popover(cx))
}

fn appearance_popover(cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let current_palette = cx.global::<Config>().dark_palette;
    let fg = theme.popover_foreground;
    let muted = theme.muted_foreground;
    let hover_bg = theme.list_hover;
    let primary = theme.primary;
    let border = theme.border;

    v_flex()
        .w(px(200.))
        .gap_3()
        .child(
            v_flex()
                .gap_2()
                .child(
                    div()
                        .text_xs()
                        .font_medium()
                        .text_color(muted)
                        .child("Accent color"),
                )
                .child(accent_swatches("home-accent", cx)),
        )
        .child(div().h(px(1.)).w_full().bg(border))
        .child(
            v_flex()
                .gap_1()
                .child(
                    div()
                        .pb_1()
                        .text_xs()
                        .font_medium()
                        .text_color(muted)
                        .child("Dark palette"),
                )
                .children(
                    DarkPalette::ALL
                        .into_iter()
                        .enumerate()
                        .map(|(ix, palette)| {
                            let selected = palette == current_palette;
                            let (bg, surface) = dark_palette_swatches(palette);
                            h_flex()
                                .id(("home-palette", ix))
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .px_2()
                                .py_1p5()
                                .rounded_md()
                                .cursor_pointer()
                                .text_sm()
                                .text_color(fg)
                                .hover(move |s| s.bg(hover_bg))
                                .on_click(move |_, window, cx| {
                                    let switch_to_dark = !cx.theme().is_dark();
                                    config::update(cx, |c| {
                                        c.dark_palette = palette;
                                        if switch_to_dark {
                                            c.theme = ThemePreference::Dark;
                                        }
                                    });
                                    sync_theme(Some(window), cx);
                                })
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap_2()
                                        .child(palette_swatch(bg, surface))
                                        .child(palette.label()),
                                )
                                .when(selected, |this| {
                                    this.child(
                                        Icon::new(IconName::Check).size_3p5().text_color(primary),
                                    )
                                })
                        }),
                ),
        )
}

fn palette_swatch(bg: Hsla, surface: Hsla) -> impl IntoElement {
    h_flex()
        .size_4()
        .flex_none()
        .rounded_full()
        .overflow_hidden()
        .child(div().w_2().h_full().bg(bg))
        .child(div().w_2().h_full().bg(surface))
}

/// Animated sun/moon pill toggle for quick light/dark switching from Home.
fn theme_toggle(window: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
    let is_dark = cx.theme().is_dark();
    let theme = cx.theme();
    let hover_bg = if is_dark {
        theme.accent
    } else {
        theme.secondary_hover
    };
    let tip = if is_dark {
        "Switch to light theme"
    } else {
        "Switch to dark theme"
    };

    pill_shell(
        "home-theme-toggle",
        24.,
        2,
        if is_dark { 1.0 } else { 0.0 },
        |progress, cx| {
            let theme = cx.theme();
            let clamped = progress.clamp(0., 1.);
            let sun_scale = 1.0 - 0.15 * clamped;
            let moon_scale = 0.85 + 0.15 * clamped;
            let sun_color = if is_dark {
                theme.muted_foreground.opacity(0.6)
            } else {
                theme.primary
            };
            let moon_color = if is_dark {
                theme.foreground
            } else {
                theme.muted_foreground.opacity(0.6)
            };
            h_flex()
                .relative()
                .size_full()
                .child(toggle_icon(
                    IconName::Sun,
                    sun_color,
                    sun_scale,
                    progress * 0.7,
                ))
                .child(toggle_icon(
                    IconName::Moon,
                    moon_color,
                    moon_scale,
                    (1.0 - progress) * -0.6,
                ))
                .into_any_element()
        },
        window,
        cx,
    )
    .hover(move |this| this.bg(hover_bg))
    .cursor_pointer()
    .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
    .on_click(|_, window, cx| {
        let next = if cx.theme().is_dark() {
            ThemePreference::Light
        } else {
            ThemePreference::Dark
        };
        config::update(cx, |c| c.theme = next);
        sync_theme(Some(window), cx);
    })
}

fn toggle_icon(icon: IconName, color: Hsla, scale: f32, angle: f32) -> impl IntoElement {
    div()
        .flex_1()
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .child(
            Icon::new(icon)
                .size_4()
                .text_color(color)
                .transform(Transformation::scale(size(scale, scale)).with_rotation(radians(angle))),
        )
}

/// The wave and how to dictate, saying what's happening while it does.
fn hero(cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let config = cx.global::<Config>();
    let activity = *cx.global::<Activity>();
    let toggle_keys = config.toggle_keys.names().collect::<Vec<_>>().join(" + ");
    let hint = match activity {
        Activity::Holding(_) => "Listening. Let go when you're done.".to_owned(),
        Activity::Toggled(_) => format!("Listening. Press {toggle_keys} again to stop."),
        Activity::Writing => "Writing it out…".to_owned(),
        Activity::Idle => {
            format!("Your words land wherever your cursor is. {toggle_keys} to start and stop.")
        }
    };
    let holding = matches!(activity, Activity::Holding(_));
    v_flex()
        .items_center()
        .pt_6()
        .child(wave(activity, cx))
        .child(
            h_flex()
                .mt_5()
                .gap_2()
                .text_size(px(21.))
                .font_medium()
                .child("Hold")
                .children(config.hold_keys.names().map(|key| keycap(key, holding, cx)))
                .child("and talk"),
        )
        .child(
            div()
                .mt_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(hint),
        )
}

/// The icon's wave and cursor. Recording, the wave grows and settles with the voice and the cursor
/// blinks; writing, the wave pulses.
fn wave(activity: Activity, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let level = match activity {
        Activity::Holding(level) | Activity::Toggled(level) => Some(level),
        Activity::Idle | Activity::Writing => None,
    };
    let wave = svg()
        .path(WAVE_LARGE)
        .w(px(250.))
        .h(px(56.))
        .text_color(if activity == Activity::Idle {
            theme.secondary_active
        } else {
            theme.foreground
        })
        .when_some(level, |this, level| {
            this.with_transformation(Transformation::scale(size(1., 0.55 + 0.7 * level)))
        });
    let wave = if activity == Activity::Writing {
        wave.with_animation("writing", pulse(1200), Styled::opacity)
            .into_any_element()
    } else {
        wave.into_any_element()
    };
    let cursor = div().w(px(6.)).h(px(32.)).rounded_full().bg(theme.primary);
    let cursor = if level.is_some() {
        cursor
            .with_animation("cursor", pulse(1000), Styled::opacity)
            .into_any_element()
    } else {
        cursor.into_any_element()
    };
    h_flex().gap_5().child(wave).child(cursor)
}

fn pulse(millis: u64) -> Animation {
    Animation::new(Duration::from_millis(millis))
        .repeat()
        .with_easing(pulsating_between(0.3, 1.))
}

/// A key as a raised cap, pressed and lit while it's held.
pub(super) fn keycap(key: String, down: bool, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .h(px(30.))
        .min_w(px(36.))
        .px_2p5()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(7.))
        .text_sm()
        .border_1()
        .map(|this| {
            if down {
                this.mt(px(2.))
                    .bg(theme.primary.opacity(0.14))
                    .border_color(theme.primary)
                    .text_color(theme.primary)
            } else {
                this.border_b(px(2.))
                    .bg(theme.secondary)
                    .border_color(theme.input)
            }
        })
        .child(key)
}

/// Words, time spoken, and average speed in words per minute, switchable by time range.
fn stats(window: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
    let range = cx.global::<Config>().stats_range;
    let totals = cx.global::<History>().totals(range);
    let options = StatsRange::ALL.map(|r| (r, r.label()));
    let switcher = segmented(
        "home-stats-range",
        72.,
        &options,
        range,
        |picked, cx| config::update(cx, |c| c.stats_range = picked),
        window,
        cx,
    );
    let theme = cx.theme();
    let stat = |value: String, label: &'static str| {
        v_flex()
            .flex_1()
            .items_center()
            .child(div().text_size(px(22.)).font_medium().child(value))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(label),
            )
    };
    v_flex().items_center().gap_3().child(switcher).child(
        h_flex()
            .w(px(440.))
            .child(stat(grouped(totals.words), "words"))
            .child(
                stat(minutes(totals.seconds), "spoken")
                    .border_x_1()
                    .border_color(theme.border),
            )
            .child(stat(
                grouped(words_per_minute(totals.words, totals.seconds)),
                "words/min",
            )),
    )
}

/// Average dictation speed in words per minute, or `0` when nothing has been spoken yet.
fn words_per_minute(words: u64, spoken: f64) -> u64 {
    if words == 0 || !spoken.is_finite() || spoken <= 0. {
        return 0;
    }
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "total words are well below 2^52 and the rate is non-negative"
    )]
    let wpm = (words as f64 / (spoken / 60.)).round() as u64;
    wpm
}

/// The latest dictations.
fn recent(view: &WeakEntity<MainView>, state: &MainView, cx: &App) -> impl IntoElement {
    let rows: Vec<_> = cx
        .global::<History>()
        .entries()
        .filter(|entry| entry.kind == EntryKind::Dictation)
        .take(RECENT)
        .map(|entry| row(entry, Dated::InRow, view, state, cx).into_any_element())
        .collect();
    let all = view.clone();
    v_flex()
        .when(!rows.is_empty(), |this| {
            this.child(
                h_flex()
                    .justify_between()
                    .mb_1()
                    .child(div().text_base().font_medium().child("Recent"))
                    .child(
                        Button::new("view-history")
                            .label("View all")
                            .icon(IconName::ArrowRight)
                            .ghost()
                            .xsmall()
                            .on_click(move |_, _, cx| {
                                let _ = all.update(cx, |main, cx| main.go(Screen::History, cx));
                            }),
                    ),
            )
        })
        .when(!rows.is_empty(), |this| this.child(list(rows, cx)))
}

/// Under Home: the microphone and the model, each changeable right here.
pub(super) fn footer(view: &WeakEntity<MainView>, state: &MainView, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let config = cx.global::<Config>();
    let microphone = state
        .microphones
        .iter()
        .find(|(id, _)| id.as_ref() == config.microphone.as_str())
        .map_or_else(
            || SharedString::from("System default"),
            |(_, name)| name.clone(),
        );
    let view = view.clone();
    let model = config.provider().model(&config.model);
    let select = |id: &'static str, icon: Icon, label: SharedString| {
        Button::new(id)
            .icon(icon)
            .label(label)
            .ghost()
            .xsmall()
            .dropdown_caret(true)
            .max_w(px(280.))
            .text_color(theme.muted_foreground)
    };
    h_flex()
        .justify_between()
        .gap_4()
        .px_3()
        .py_1p5()
        .border_t_1()
        .border_color(theme.title_bar_border)
        .child(
            h_flex()
                .min_w_0()
                .gap_1()
                .child(
                    select("footer-microphone", Icon::new(IconName::Mic), microphone)
                        .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, cx| {
                            let microphones = list_microphones();
                            let _ = view
                                .update(cx, |main, _| main.microphones.clone_from(&microphones));
                            let current = cx.global::<Config>().microphone.clone();
                            microphones.iter().fold(menu, |menu, (id, name)| {
                                let id = id.to_string();
                                menu.item(
                                    PopupMenuItem::new(name.clone())
                                        .checked(id == current)
                                        .on_click(move |_, _, cx| {
                                            config::update(cx, |c| c.microphone.clone_from(&id));
                                        }),
                                )
                            })
                        }),
                )
                .child(
                    select(
                        "footer-model",
                        Icon::new(Lucide::AudioLines),
                        model.name.into(),
                    )
                    .when_some(model.note(), Button::tooltip)
                    .dropdown_menu_with_anchor(
                        Anchor::BottomLeft,
                        |menu, _, cx| {
                            let config = cx.global::<Config>();
                            let provider = config.provider();
                            let current = provider.model(&config.model).id;
                            provider.models().iter().fold(menu, |menu, model| {
                                let id = model.id;
                                let name = model.name;
                                let limit = model.free_limit;
                                menu.item(
                                    PopupMenuItem::element(move |_, cx| {
                                        h_flex()
                                            .flex_1()
                                            .items_center()
                                            .justify_between()
                                            .gap_4()
                                            .child(name)
                                            .when_some(limit, |this, limit| {
                                                this.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(limit),
                                                )
                                            })
                                    })
                                    .accessibility_label(name)
                                    .checked(id == current)
                                    .on_click(
                                        move |_, _, cx| {
                                            config::update(cx, |c| c.model = id.into());
                                        },
                                    ),
                                )
                            })
                        },
                    ),
                ),
        )
        .child(status(state, cx))
}

/// What dictation is doing, or what stops it, as a dot and a few words.
fn status(state: &MainView, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let (dot, text) = match cx.global::<Activity>() {
        Activity::Holding(_) | Activity::Toggled(_) => (theme.primary, "Listening"),
        Activity::Writing => (theme.primary, "Writing it out"),
        Activity::Idle if cx.global::<Config>().key.is_none() => (theme.warning, "Add an API key"),
        Activity::Idle if waiting(cx.global::<History>(), state).is_some() => {
            (theme.primary, "Last dictation failed")
        }
        Activity::Idle => (theme.success, "Ready to dictate"),
    };
    h_flex()
        .gap_1p5()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(div().size_1p5().rounded_full().bg(dot))
        .child(text)
}

#[cfg(test)]
mod tests {
    use super::words_per_minute;

    #[test]
    fn words_per_minute_rounds_and_handles_zero_spoken() {
        assert_eq!(words_per_minute(4_383, 36. * 60.), 122);
        assert_eq!(words_per_minute(150, 60.), 150);
        assert_eq!(words_per_minute(0, 0.), 0);
        assert_eq!(words_per_minute(50, 0.), 0);
        assert_eq!(words_per_minute(50, f64::NAN), 0);
    }
}
