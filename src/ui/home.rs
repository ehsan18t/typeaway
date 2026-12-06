//! The Home screen, once set up: the icon's wave, moving with the voice while recording; the
//! shortcut; usage stats; a failed dictation, if any; and the latest dictations.

use std::time::Duration;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::base::spring;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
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
use super::{MainView, Screen, list_microphones, sync_theme};
use crate::WAVE_LARGE;
use crate::app::Activity;
use crate::config::{self, Config, ThemePreference};
use crate::history::{EntryKind, History, StatsRange};

/// How many dictations Home lists.
const RECENT: usize = 3;
/// A typical typing speed, for how much time dictating saved.
const TYPED_WORDS_PER_MINUTE: f64 = 40.;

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
        .child(div().absolute().top_0().right_0().child(toggle))
        .into_any_element()
}

/// Animated sun/moon pill toggle for quick light/dark switching from Home.
fn theme_toggle(window: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
    // Every dimension is a multiple of 4 so 100%, 125%, 150%, and 200% DPI all land on exact
    // integer pixels with zero top/bottom rounding drift.
    const TRACK_W: f32 = 56.;
    const TRACK_H: f32 = 32.;
    const THUMB: f32 = 24.;
    const INSET: f32 = 4.;
    const TRAVEL: f32 = 24.;

    let is_dark = cx.theme().is_dark();
    let policy = cx.theme().motion_tokens().spring_move.with_epsilon(0.002);
    let progress = spring(
        "home-theme-toggle",
        if is_dark { 1.0_f32 } else { 0.0_f32 },
        policy,
        window,
        cx,
    );
    let clamped = progress.clamp(0., 1.);
    let sun_scale = 1.0 - 0.15 * clamped;
    let moon_scale = 0.85 + 0.15 * clamped;

    let theme = cx.theme();
    let (track_bg, hover_bg, thumb_bg) = if is_dark {
        (theme.muted, theme.accent, theme.secondary_active)
    } else {
        (theme.secondary, theme.secondary_hover, theme.popover)
    };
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
    let tip = if is_dark {
        "Switch to light theme"
    } else {
        "Switch to dark theme"
    };

    div()
        .id("home-theme-toggle")
        .w(px(TRACK_W))
        .h(px(TRACK_H))
        .p(px(INSET))
        .rounded_full()
        .bg(track_bg)
        .hover(move |this| this.bg(hover_bg))
        .cursor_pointer()
        .tooltip(move |window, cx| Tooltip::new(tip).build(window, cx))
        .on_click(|_, _, cx| {
            let next = if cx.theme().is_dark() {
                ThemePreference::Light
            } else {
                ThemePreference::Dark
            };
            config::update(cx, |c| c.theme = next);
            sync_theme(None, cx);
        })
        .child(
            div()
                .relative()
                .size_full()
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(progress * TRAVEL))
                        .size(px(THUMB))
                        .rounded_full()
                        .bg(thumb_bg),
                )
                .child(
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
                        )),
                ),
        )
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

/// Words, time spoken, and typing saved, switchable by time range.
fn stats(window: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
    let range = cx.global::<Config>().stats_range;
    let totals = cx.global::<History>().totals(range);
    let switcher = range_switcher(range, window, cx);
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
                minutes(typing_saved(totals.words, totals.seconds)),
                "typing saved",
            )),
    )
}

/// Custom segmented pill switcher for `StatsRange`. `gpui-kit`'s stock `TabBar::segmented()`
/// hardcodes its active pill to `theme.background`, which looks sunken darker than its track in
/// dark mode; drawing the 4-slot pill directly keeps the active segment elevated in both themes
/// and aligns every dimension to the 4 px DPI grid.
fn range_switcher(
    selected: StatsRange,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement + use<> {
    const TAB_W: f32 = 72.;
    const TAB_H: f32 = 24.;
    const INSET: f32 = 4.;
    #[allow(
        clippy::cast_precision_loss,
        reason = "StatsRange has four fixed variants"
    )]
    const TRACK_W: f32 = TAB_W * StatsRange::ALL.len() as f32 + INSET * 2.;
    const TRACK_H: f32 = TAB_H + INSET * 2.;

    let selected_ix = StatsRange::ALL
        .iter()
        .position(|&r| r == selected)
        .unwrap_or(0);
    #[allow(
        clippy::cast_precision_loss,
        reason = "selected_ix is at most StatsRange::ALL.len() - 1 (3)"
    )]
    let target = selected_ix as f32;
    let policy = cx.theme().motion_tokens().spring_move.with_epsilon(0.002);
    let active_pos = spring("home-stats-range", target, policy, window, cx);

    let theme = cx.theme();
    let (track_bg, pill_bg) = if theme.is_dark() {
        (theme.muted, theme.secondary_active)
    } else {
        (theme.secondary, theme.popover)
    };
    let active_fg = theme.foreground;
    let muted_fg = theme.muted_foreground;

    div()
        .w(px(TRACK_W))
        .h(px(TRACK_H))
        .p(px(INSET))
        .rounded_full()
        .bg(track_bg)
        .child(
            div()
                .relative()
                .size_full()
                .child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(active_pos * TAB_W))
                        .w(px(TAB_W))
                        .h(px(TAB_H))
                        .rounded_full()
                        .bg(pill_bg),
                )
                .child(
                    h_flex()
                        .relative()
                        .size_full()
                        .children(StatsRange::ALL.into_iter().map(|range| {
                            let is_active = range == selected;
                            div()
                                .id(range.label())
                                .w(px(TAB_W))
                                .h_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .text_xs()
                                .cursor_pointer()
                                .map(|this| {
                                    if is_active {
                                        this.font_medium().text_color(active_fg)
                                    } else {
                                        this.text_color(muted_fg)
                                            .hover(move |s| s.text_color(active_fg))
                                    }
                                })
                                .on_click(move |_, _, cx| {
                                    if cx.global::<Config>().stats_range != range {
                                        config::update(cx, |c| c.stats_range = range);
                                    }
                                })
                                .child(range.label())
                        })),
                ),
        )
}

/// Seconds that typing `words` would have taken beyond the `spoken` seconds it took to say them.
fn typing_saved(words: u64, spoken: f64) -> f64 {
    #[allow(clippy::cast_precision_loss, reason = "total words are far below 2^52")]
    let typing = words as f64 / TYPED_WORDS_PER_MINUTE * 60.;
    (typing - spoken).max(0.)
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
    use super::typing_saved;

    #[test]
    fn typing_saved_counts_typing_time_beyond_speaking() {
        // 400 words take 10 minutes to type; said in 3, that's 7 saved.
        assert!((typing_saved(400, 180.) - 420.).abs() < f64::EPSILON);
        assert!(typing_saved(10, 600.).abs() < f64::EPSILON);
    }
}
