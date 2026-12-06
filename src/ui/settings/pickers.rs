use std::time::Duration;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::combobox::{Combobox, ComboboxEvent, ComboboxState};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::searchable_list::{SearchableListDelegate, SearchableVec};
use gpui_kit::component::setting::RenderOptions;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, AppContext as _, Entity, Focusable as _, ParentElement as _, SharedString, Styled as _,
    Subscription, Task, Window, div, px,
};

use crate::choice::{Choice, language_values, recent_first, resolve_language_selection};
use crate::config::{self, Config};
use crate::languages;
use crate::provider::DEFAULT_FORMATTING_RULES;

struct Picker<T, D: SearchableListDelegate<Item = Choice> + 'static> {
    combobox: Entity<ComboboxState<D>>,
    /// What the list was last built from.
    shown: Option<T>,
    /// A multi-select stays open while ticking, and rebuilding it then would move rows under the
    /// pointer, so it waits until the list closes.
    holding: bool,
    was_open: bool,
    _subscriptions: [Subscription; 2],
}

/// A searchable select box, its list built from `source` and rebuilt when that changes.
/// `build` returns the list and the values to tick; `on_change` saves the values picked and
/// returns the ones to tick.
fn picker<T, D>(
    key: &'static str,
    multiple: bool,
    source: T,
    build: impl Fn(&T) -> (D, Vec<SharedString>),
    on_change: impl Fn(&[SharedString], &mut App) -> Vec<SharedString> + 'static,
    window: &mut Window,
    cx: &mut App,
) -> Entity<ComboboxState<D>>
where
    T: PartialEq + 'static,
    D: SearchableListDelegate<Item = Choice> + 'static,
{
    let state = window.use_keyed_state(key, cx, |window, cx| {
        let (items, values) = build(&source);
        let combobox = cx.new(|cx| {
            ComboboxState::new(items, Vec::new(), window, cx)
                .multiple(multiple)
                .searchable(true)
        });
        combobox.update(cx, |cb, cx| cb.set_selected_values(&values, window, cx));
        // `ComboboxState::focus_handle` switches to the list's handle while open, so comparing
        // against the closed trigger handle detects every close, including blur (which doesn't
        // emit `ComboboxEvent::Confirm`).
        let trigger_focus = combobox.focus_handle(cx);
        let on_event = cx.subscribe_in(
            &combobox,
            window,
            move |picker: &mut Picker<T, D>, combobox, event, window, cx| {
                if let ComboboxEvent::Change(next) = event {
                    let ticked = on_change(next, cx);
                    if ticked != *next {
                        combobox.update(cx, |cb, cx| cb.set_selected_values(&ticked, window, cx));
                    }
                    picker.holding = multiple;
                }
            },
        );
        let on_close = cx.observe_in(
            &combobox,
            window,
            move |picker: &mut Picker<T, D>, combobox, window, cx| {
                let is_open = combobox.read(cx).focus_handle(cx) != trigger_focus;
                let was_open = std::mem::replace(&mut picker.was_open, is_open);
                if was_open && !is_open {
                    if !combobox.read(cx).query(cx).is_empty() {
                        combobox.update(cx, |cb, cx| cb.set_query("", window, cx));
                    }
                    if std::mem::take(&mut picker.holding) {
                        window.refresh();
                    }
                }
            },
        );
        Picker {
            combobox,
            shown: None,
            holding: false,
            was_open: false,
            _subscriptions: [on_event, on_close],
        }
    });
    let picker = state.read(cx);
    if !picker.holding && picker.shown.as_ref() != Some(&source) {
        let (items, values) = build(&source);
        let combobox = picker.combobox.clone();
        combobox.update(cx, |cb, cx| {
            cb.set_items(items, window, cx);
            cb.set_selected_values(&values, window, cx);
        });
        state.update(cx, |picker, _| picker.shown = Some(source));
    }
    state.read(cx).combobox.clone()
}

/// A select box for a setting with a few fixed `(value, label)` options.
pub(super) fn select(
    key: &'static str,
    options: Vec<(SharedString, SharedString)>,
    current: impl Fn(&App) -> SharedString + 'static,
    set: impl Fn(SharedString, &mut App) + Clone + 'static,
) -> impl Fn(&RenderOptions, &mut Window, &mut App) -> gpui_kit::Div + 'static {
    let items = options
        .into_iter()
        .map(|(value, label)| Choice {
            value,
            label,
            detail: None,
        })
        .collect();
    select_choices(key, items, None, true, current, set)
}

/// A select box backed by explicit [`Choice`] rows (supporting secondary detail text and wider
/// dropdown menus).
pub(super) fn select_choices(
    key: &'static str,
    options: Vec<Choice>,
    menu_width: Option<gpui_kit::Pixels>,
    highlight_matches: bool,
    current: impl Fn(&App) -> SharedString + 'static,
    set: impl Fn(SharedString, &mut App) + Clone + 'static,
) -> impl Fn(&RenderOptions, &mut Window, &mut App) -> gpui_kit::Div + 'static {
    move |field, window, cx| {
        let set = set.clone();
        let combobox = picker(
            key,
            false,
            (options.clone(), current(cx)),
            |(options, current)| (SearchableVec::new(options.clone()), vec![current.clone()]),
            move |next, cx| {
                if let Some(value) = next.first() {
                    set(value.clone(), cx);
                }
                next.to_vec()
            },
            window,
            cx,
        );
        div().w_64().child(
            Combobox::new(&combobox)
                .with_size(field.size())
                .disabled(field.is_disabled())
                .cleanable(false)
                .when_some(menu_width, Combobox::menu_width)
                .menu_max_h(px(260.))
                .search_placeholder("Search…")
                .highlight_matches(highlight_matches),
        )
    }
}

const RULES_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);

struct SyncedInput {
    input: Entity<InputState>,
    /// Last value synced with `Config`, so concurrent re-renders during IME composition don't
    /// clobber preedit text via `set_value`.
    last_synced: SharedString,
    _subscription: Subscription,
}

/// Full-width text input synced with a config string field.
pub(super) fn vocabulary_input(
    options: &RenderOptions,
    window: &mut Window,
    cx: &mut App,
) -> Input {
    let value: SharedString = cx.global::<Config>().vocabulary.clone().into();
    let state = window.use_keyed_state("speech-vocabulary", cx, {
        let value = value.clone();
        |window, cx| {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("e.g. Typeaway, GPUI, Rust")
                    .default_value(value.clone())
            });
            let subscription = cx.subscribe(
                &input,
                |synced: &mut SyncedInput, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        let next = input.read(cx).value();
                        if next != synced.last_synced {
                            synced.last_synced = next.clone();
                            config::update(cx, |c| c.vocabulary = next.into());
                        }
                    }
                },
            );
            SyncedInput {
                input,
                last_synced: value,
                _subscription: subscription,
            }
        }
    });
    state.update(cx, |synced, cx| {
        if synced.last_synced != value {
            synced.last_synced = value.clone();
            synced.input.update(cx, |input, cx| {
                input.set_value(value.clone(), window, cx);
            });
        }
    });
    Input::new(&state.read(cx).input)
        .aria_label("Custom vocabulary")
        .disabled(options.is_disabled())
        .with_size(options.size())
        .w_full()
}

struct SyncedTextarea {
    input: Entity<TextareaState>,
    last_synced: SharedString,
    save_timer: Option<Task<()>>,
    _subscription: Subscription,
}

/// Full-width multi-line text area synced with `Config::formatting_rules`, with a quiet reset
/// action whenever the user's copy differs from the built-in default.
pub(super) fn formatting_rules_input(
    options: &RenderOptions,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Div {
    let value: SharedString = cx.global::<Config>().formatting_rules.clone().into();
    let modified = value.as_ref() != DEFAULT_FORMATTING_RULES;
    let state = window.use_keyed_state("speech-formatting-rules", cx, {
        let value = value.clone();
        |window, cx| {
            let input = cx.new(|cx| {
                TextareaState::new(window, cx)
                    .auto_grow(6, 12)
                    .placeholder("Describe how to clean up and format transcripts")
                    .default_value(value.clone())
            });
            let subscription = cx.subscribe_in(
                &input,
                window,
                |synced: &mut SyncedTextarea, input, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let next = input.read(cx).value();
                        if next == synced.last_synced {
                            return;
                        }
                        synced.last_synced = next.clone();
                        // Keep in-memory config current immediately while debouncing disk writes
                        // and global observer notifications (e.g. Linux tray rebuilds).
                        cx.global_mut::<Config>().formatting_rules = next.into();
                        let entity = cx.entity().downgrade();
                        synced.save_timer = Some(window.spawn(cx, async move |cx| {
                            cx.background_executor().timer(RULES_SAVE_DEBOUNCE).await;
                            let _ = cx.update(|_, cx| {
                                let _ = entity.update(cx, |synced, cx| {
                                    synced.save_timer = None;
                                    config::update(cx, |_| {});
                                });
                            });
                        }));
                    }
                    InputEvent::Blur if synced.save_timer.take().is_some() => {
                        config::update(cx, |_| {});
                    }
                    _ => {}
                },
            );
            SyncedTextarea {
                input,
                last_synced: value,
                save_timer: None,
                _subscription: subscription,
            }
        }
    });
    state.update(cx, |synced, cx| {
        if synced.last_synced != value {
            synced.save_timer = None;
            synced.last_synced = value.clone();
            synced.input.update(cx, |input, cx| {
                input.set_value(value.clone(), window, cx);
            });
        }
    });
    let textarea = Textarea::new(&state.read(cx).input)
        .aria_label("Formatting rules")
        .disabled(options.is_disabled())
        .with_size(options.size())
        .w_full();
    v_flex()
        .w_full()
        .gap_1p5()
        .child(textarea)
        .when(modified, |this| {
            this.child(
                h_flex().justify_end().child(
                    Button::new("reset-formatting-rules")
                        .label("Reset to default")
                        .ghost()
                        .xsmall()
                        .disabled(options.is_disabled())
                        .on_click(|_, _, cx| {
                            config::update(cx, |c| {
                                c.formatting_rules = DEFAULT_FORMATTING_RULES.into();
                            });
                        }),
                ),
            )
        })
}

pub(super) fn languages_picker(
    size: gpui_kit::component::Size,
    disabled: bool,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Div {
    let config = cx.global::<Config>();
    let source = (config.languages.clone(), config.recent_languages.clone());
    let combobox = picker(
        "speech-languages",
        true,
        source,
        |(languages, recent)| {
            let all = languages::dictation_choices(languages);
            (
                SearchableVec::new(recent_first(&all, recent)),
                language_values(languages),
            )
        },
        |next, cx| {
            let previous = &cx.global::<Config>().languages;
            let resolved = resolve_language_selection(previous, next);
            let ticked = language_values(&resolved);
            config::update(cx, |c| c.set_languages(resolved));
            ticked
        },
        window,
        cx,
    );
    div().w_full().child(
        Combobox::new(&combobox)
            .with_size(size)
            .disabled(disabled)
            .menu_max_h(px(260.))
            .search_placeholder("Search languages…")
            .highlight_matches(true),
    )
}

pub(super) fn translate_picker(
    size: gpui_kit::component::Size,
    disabled: bool,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Div {
    let config = cx.global::<Config>();
    let source = (
        config.captions_translate_to.clone(),
        config.recent_translations.clone(),
    );
    let combobox = picker(
        "captions-translate-to",
        false,
        source,
        |(current, recent)| {
            let all = languages::translate_choices(current.as_deref());
            let ticked = SharedString::from(current.clone().unwrap_or_default());
            (SearchableVec::new(recent_first(&all, recent)), vec![ticked])
        },
        |next, cx| {
            let to = next
                .first()
                .filter(|v| !v.is_empty())
                .map(ToString::to_string);
            config::update(cx, |c| c.set_translate_to(to));
            next.to_vec()
        },
        window,
        cx,
    );
    div().w_64().child(
        Combobox::new(&combobox)
            .with_size(size)
            .disabled(disabled)
            .cleanable(false)
            .menu_width(px(260.))
            .menu_max_h(px(260.))
            .search_placeholder("Search languages…")
            .highlight_matches(true),
    )
}
