//! First-run setup on Home, in three steps: connect a key and check it, meet the shortcut, and try
//! it in a box right here.

use gpui_kit::component::button::{Button, ButtonCustomVariant, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window, div, px,
};

use super::home::keycap;
use super::settings::api_key_input;
use super::{MainView, SettingsPage};
use crate::app::{Activity, KeyStoreError};
use crate::config::Config;
use crate::keys::ApiKey;
use crate::provider::KeySource;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Key,
    Shortcut,
    Try,
}

/// The latest key check, and the key it checked; typing a different key makes it stale.
pub(super) struct KeyCheck {
    pub(super) key: ApiKey,
    /// `None` while the provider hasn't answered.
    pub(super) result: Option<Result<(), SharedString>>,
}

#[cfg(windows)]
const KEYCHAIN: &str = "Windows Credential Manager";
#[cfg(not(windows))]
const KEYCHAIN: &str = "your system keychain";

pub(super) fn render(
    view: &WeakEntity<MainView>,
    state: &MainView,
    step: Step,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let content = match step {
        Step::Key => key_step(view, state, window, cx).into_any_element(),
        Step::Shortcut => shortcut_step(view, cx).into_any_element(),
        Step::Try => try_step(view, state, cx).into_any_element(),
    };
    let theme = cx.theme();
    v_flex()
        .gap_1()
        .px_7()
        .py_6()
        .rounded_xl()
        .bg(theme.group_box)
        .child(
            h_flex()
                .gap_1p5()
                .mb_4()
                .children([Step::Key, Step::Shortcut, Step::Try].map(|each| {
                    div()
                        .w(px(36.))
                        .h(px(3.))
                        .rounded_full()
                        .bg(if each as u8 <= step as u8 {
                            theme.primary
                        } else {
                            theme.secondary_active
                        })
                })),
        )
        .child(content)
        .into_any_element()
}

fn title(text: String) -> impl IntoElement {
    div()
        .text_lg()
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .child(text)
}

fn note(text: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    div()
        .text_sm()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

fn key_step(
    view: &WeakEntity<MainView>,
    state: &MainView,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement {
    let input = api_key_input(&state.key_saver, window, cx);
    let theme = cx.theme();
    let config = cx.global::<Config>();
    let provider = config.provider();
    let check = state
        .key_check
        .as_ref()
        .filter(|check| config.key.as_ref() == Some(&check.key))
        .map(|check| &check.result);
    let works = matches!(check, Some(Some(Ok(()))));
    let view = view.clone();
    let button = Button::new("check-key")
        .custom(
            ButtonCustomVariant::new(cx)
                .color(theme.foreground)
                .foreground(theme.background)
                .hover(theme.foreground.opacity(0.9))
                .active(theme.foreground.opacity(0.8)),
        )
        // The custom variant only tints its resting colour, and this button is solid.
        .bg(theme.foreground)
        .label(if works { "Continue" } else { "Check key" })
        .loading(matches!(check, Some(None)))
        .disabled(config.key.is_none())
        .on_click(move |_, window, cx| {
            let _ = view.update(cx, |main, cx| {
                if works {
                    main.setup = Some(Step::Shortcut);
                    cx.notify();
                } else {
                    main.check_key(window, cx);
                }
            });
        });
    let result = match check {
        Some(Some(Ok(()))) => Some(
            h_flex()
                .gap_2()
                .child(Icon::new(IconName::Check).small().text_color(theme.success))
                .child("Key works")
                .when(config.free_tier, |this| {
                    this.child(div().text_color(theme.muted_foreground).child(
                        "· Free tier: Google may use what you dictate to improve its products.",
                    ))
                }),
        ),
        Some(Some(Err(reason))) => Some(
            h_flex()
                .gap_2()
                .text_color(theme.danger)
                .child(Icon::new(IconName::CircleX).small())
                .child(reason.clone()),
        ),
        _ => None,
    };
    let key_store_error = cx.global::<KeyStoreError>().0.clone();
    v_flex()
        .gap_1()
        .child(title(format!("Connect your {} key", provider.name())))
        .child(note(
            format!(
                "Typeaway sends your voice straight to {} with your own key, stored in {KEYCHAIN}.",
                provider.name()
            ),
            cx,
        ))
        .when_some(key_store_error, |this, message| {
            this.child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .mt_2()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(theme.danger.opacity(0.12))
                    .text_sm()
                    .text_color(theme.danger)
                    .child(Icon::new(IconName::TriangleAlert).small().mt_0p5())
                    .child(div().flex_1().min_w_0().child(message)),
            )
        })
        .child(key_source(provider.key_source(), cx))
        .child(
            h_flex()
                .gap_2p5()
                .mt_4()
                .child(div().flex_1().child(input))
                .child(button),
        )
        .children(result.map(|result| result.mt_2p5().text_sm()))
}

/// Where to get a key, for someone who has none yet.
fn key_source(source: KeySource, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let url = source.url;
    v_flex()
        .gap_0p5()
        .mt_2()
        .text_sm()
        .child(
            h_flex().gap_1p5().child("No key yet?").child(
                h_flex()
                    .id("key-source")
                    .gap_1()
                    .cursor_pointer()
                    .underline()
                    .hover(|this| this.text_color(theme.link_hover))
                    .child(source.label)
                    .child(
                        Icon::new(IconName::ExternalLink)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    )
                    .on_click(move |_, _, cx| cx.open_url(url)),
            ),
        )
        .child(div().text_color(theme.muted_foreground).child(source.steps))
}

fn shortcut_step(view: &WeakEntity<MainView>, cx: &App) -> impl IntoElement {
    let config = cx.global::<Config>();
    let holding = matches!(cx.global::<Activity>(), Activity::Holding(_));
    let toggle_keys = config.toggle_keys.names().collect::<Vec<_>>().join(" + ");
    let next = view.clone();
    let change = view.clone();
    v_flex()
        .gap_1()
        .child(title("Your shortcut".into()))
        .child(note(
            "Hold it anywhere, say what you want to type, and let go. The text lands where your \
             cursor is.",
            cx,
        ))
        .child(
            h_flex()
                .flex_wrap()
                .gap_2p5()
                .my_5()
                .text_xl()
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .child("Hold")
                .children(config.hold_keys.names().map(|key| keycap(key, holding, cx)))
                .child("and talk"),
        )
        .child(note(
            format!("Or press {toggle_keys} to start and stop. Esc cancels."),
            cx,
        ))
        .child(
            h_flex()
                .gap_2()
                .mt_5()
                .child(
                    Button::new("shortcut-next")
                        .label("Continue")
                        .primary()
                        .on_click(move |_, _, cx| {
                            let _ = next.update(cx, |main, cx| {
                                main.setup = Some(Step::Try);
                                cx.notify();
                            });
                        }),
                )
                .child(
                    Button::new("shortcut-change")
                        .label("Change shortcut")
                        .ghost()
                        .on_click(move |_, window, cx| {
                            let _ = change.update(cx, |main, cx| {
                                main.open_settings(SettingsPage::Input, window, cx);
                            });
                        }),
                ),
        )
}

fn try_step(view: &WeakEntity<MainView>, state: &MainView, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    let keys = cx
        .global::<Config>()
        .hold_keys
        .names()
        .collect::<Vec<_>>()
        .join(" + ");
    let heard = !state.try_it.read(cx).value().trim().is_empty();
    let done = view.clone();
    v_flex()
        .gap_1()
        .child(title("Try it".into()))
        .child(note(
            format!("Click in the box, hold {keys}, say a sentence, and let go."),
            cx,
        ))
        .child(div().mt_4().child(Input::new(&state.try_it)))
        .when(heard, |this| {
            this.child(
                h_flex()
                    .gap_2()
                    .mt_2p5()
                    .text_sm()
                    .child(Icon::new(IconName::Check).small().text_color(theme.success))
                    .child("That's it. It works the same in any app."),
            )
        })
        .child(
            h_flex().mt_5().child(
                Button::new("setup-done")
                    .label(if heard { "Done" } else { "Skip" })
                    .map(|button| {
                        if heard {
                            button.primary()
                        } else {
                            button.ghost()
                        }
                    })
                    .on_click(move |_, window, cx| {
                        let _ = done.update(cx, |main, cx| {
                            main.try_it
                                .update(cx, |input, cx| input.set_value("", window, cx));
                            main.setup = None;
                            cx.notify();
                        });
                    }),
            ),
        )
}
