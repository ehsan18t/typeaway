use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::Button;
use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::label::Label;
use gpui_kit::component::setting::{
    RenderOptions, SettingField, SettingGroup, SettingItem, SettingPage, Settings,
};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Selectable as _, Sizable as _, Theme, TitleBar, h_flex,
    v_flex,
};
use std::time::Duration;

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Axis, Bounds, Context, Entity, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Subscription, Task, WeakEntity, Window,
    WindowBounds, WindowOptions, div, px, size,
};
use keytap::{EventKind, Key, Tap};

use crate::app::{Event, Events};
use crate::audio;
use crate::config::{self, Config};
use crate::hotkeys::{self, Recording, Shortcut};
use crate::keys::{self, ApiKey};
use crate::provider::{self, Provider};

pub fn open(cx: &mut App) -> anyhow::Result<AnyWindowHandle> {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(900.), px(640.)),
            cx,
        ))),
        window_min_size: Some(size(px(820.), px(520.))),
        ..TitleBar::window_options()
    };
    let mut microphones = vec![(SharedString::default(), "System default".into())];
    match audio::microphones() {
        Ok(found) => {
            microphones.extend(found.into_iter().map(|(id, name)| (id.into(), name.into())));
        }
        Err(err) => tracing::warn!("listing microphones failed: {err}"),
    }
    let (window, _) = gpui_kit::open_window(options, cx, |window, cx| {
        Theme::sync_system_appearance(Some(window), cx);
        cx.new(|cx| {
            // Global hotkeys would swallow the keys the shortcut fields are recording.
            let activation = cx.observe_window_activation(window, |_, window, cx| {
                cx.global::<Events>()
                    .send(Event::SettingsActive(window.is_window_active()));
            });
            let appearance = cx.observe_window_appearance(window, |_, window, cx| {
                Theme::sync_system_appearance(Some(window), cx);
            });
            cx.on_release(|_, cx| cx.global::<Events>().send(Event::SettingsActive(false)))
                .detach();
            SettingsView {
                microphones,
                _subscriptions: [activation, appearance],
            }
        })
    })?;
    Ok(window)
}

/// Google's terms (effective 2026-03-23) let it use unpaid-tier content to improve its products.
const FREE_TIER_NOTICE: &str = "Google may use what you dictate to improve its products. \
     Turn off \"Free tier key\" if billing is enabled on the key's project.";

struct SettingsView {
    /// `(id, name)` pairs, listed once when the window opens.
    microphones: Vec<(SharedString, SharedString)>,
    _subscriptions: [Subscription; 2],
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let config = cx.global::<Config>();
        let settings = Settings::new("settings")
            .sidebar_width(px(210.))
            .with_group_variant(GroupBoxVariant::Outline)
            .pages([
                service_page(config.provider(), config.free_tier),
                dictation_page(),
                microphone_page(self.microphones.clone()),
                shortcuts_page(),
            ]);
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(
                TitleBar::new().child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(Icon::new(IconName::Mic).small())
                        .child("STT Typer Settings"),
                ),
            )
            .child(div().flex_1().min_h_0().child(settings))
    }
}

fn service_page(provider: &dyn Provider, free_tier: bool) -> SettingPage {
    let providers = provider::ALL
        .iter()
        .map(|p| (p.id().into(), p.name().into()))
        .collect();
    let models = provider
        .models()
        .iter()
        .map(|m| (m.id.into(), m.name.into()))
        .collect();
    let mut items = Vec::new();
    if free_tier {
        items.push(SettingItem::render(|_, _, _| {
            Alert::warning("free-tier", FREE_TIER_NOTICE).title("Free tier key")
        }));
    }
    items.extend([
        SettingItem::new(
            "Provider",
            SettingField::dropdown(
                providers,
                |cx| cx.global::<Config>().provider.clone().into(),
                |value, cx| set_provider(&value, cx),
            ),
        ),
        SettingItem::new(
            "Model",
            SettingField::dropdown(
                models,
                |cx| {
                    let config = cx.global::<Config>();
                    config.provider().model(&config.model).id.into()
                },
                |value, cx| config::update(cx, |c| c.model = value.into()),
            ),
        ),
        SettingItem::new("API key", SettingField::render(api_key_input))
            .description(format!(
                "{} Stored in the system keychain.",
                provider.key_hint()
            ))
            .layout(Axis::Vertical),
        SettingItem::new(
            "Free tier key",
            SettingField::switch(
                |cx| cx.global::<Config>().free_tier,
                |on, cx| config::update(cx, |c| c.free_tier = on),
            ),
        )
        .description("Turn this off if billing is enabled on the key's Google Cloud project."),
    ]);
    SettingPage::new("Speech service")
        .icon(Icon::new(Lucide::AudioLines))
        .description("Where your voice is sent to be turned into text.")
        .group(SettingGroup::new().items(items))
}

fn dictation_page() -> SettingPage {
    SettingPage::new("Dictation")
        .icon(Icon::new(Lucide::WandSparkles))
        .description("How the text comes out.")
        .group(
            SettingGroup::new().items([
                SettingItem::new(
                    "Smart formatting",
                    SettingField::switch(
                        |cx| cx.global::<Config>().smart,
                        |on, cx| config::update(cx, |c| c.smart = on),
                    ),
                )
                .description(
                    "Removes filler words, handles self-corrections and formats punctuation.",
                ),
                SettingItem::new(
                    "Language",
                    SettingField::input(
                        |cx| cx.global::<Config>().language.clone().into(),
                        |value, cx| config::update(cx, |c| c.language = value.trim().into()),
                    ),
                )
                .description("Leave empty to detect automatically, or enter a code like en-US.")
                .layout(Axis::Vertical),
                SettingItem::new(
                    "Vocabulary",
                    SettingField::input(
                        |cx| cx.global::<Config>().vocabulary.clone().into(),
                        |value, cx| config::update(cx, |c| c.vocabulary = value.into()),
                    ),
                )
                .description("Comma-separated names and terms to recognise.")
                .layout(Axis::Vertical),
            ]),
        )
}

fn microphone_page(microphones: Vec<(SharedString, SharedString)>) -> SettingPage {
    SettingPage::new("Microphone")
        .icon(Icon::new(IconName::Mic))
        .description("The device that records you.")
        .group(SettingGroup::new().items([SettingItem::new(
            "Input device",
            SettingField::dropdown(
                microphones,
                |cx| cx.global::<Config>().microphone.clone().into(),
                |value, cx| config::update(cx, |c| c.microphone = value.into()),
            ),
        )]))
}

fn shortcuts_page() -> SettingPage {
    SettingPage::new("Shortcuts")
        .icon(Icon::new(Lucide::Keyboard))
        .description("Click a shortcut, press the new keys, then let go. Modifier-only shortcuts like              Ctrl+Win work.")
        .group(
            SettingGroup::new().items([
                SettingItem::new(
                    "Hold to talk",
                    hotkey_field(
                        "hold-hotkey",
                        |c| &c.hold_keys,
                        |c, keys| c.hold_keys = keys,
                    ),
                )
                .description(
                    "Dictate while the keys are held.",
                ),
                SettingItem::new(
                    "Toggle dictation",
                    hotkey_field(
                        "toggle-hotkey",
                        |c| &c.toggle_keys,
                        |c, keys| c.toggle_keys = keys,
                    ),
                )
                .description("Press once to start, again to stop. Esc cancels."),
            ]),
        )
}

/// The stock input field can't mask its text, so the key gets its own masked input.
fn api_key_input(_: &RenderOptions, window: &mut Window, cx: &mut App) -> Input {
    let provider = cx.global::<Config>().provider();
    let id = SharedString::from(format!("api-key-{}", provider.id()));
    let input = window.use_keyed_state(id, cx, |window, cx| {
        let key = cx
            .global::<Config>()
            .key
            .as_ref()
            .map(|key| key.expose().to_owned());
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .default_value(key.unwrap_or_default())
        });
        cx.subscribe(&input, |_, input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                let value = input.read(cx).value();
                set_api_key(provider, &value, cx);
            }
        })
        .detach();
        input
    });
    Input::new(input.read(cx)).mask_toggle().w_full()
}

fn set_api_key(provider: &dyn Provider, value: &str, cx: &mut App) {
    let value = value.trim();
    if let Err(err) = keys::save(provider.id(), value) {
        tracing::error!("saving the API key failed: {err}");
    }
    config::update(cx, |c| {
        c.key = (!value.is_empty()).then(|| ApiKey::new(value.into()));
    });
}

/// Switches provider, with that provider's stored key and default model.
fn set_provider(id: &str, cx: &mut App) {
    let key = keys::load(id).unwrap_or_else(|err| {
        tracing::error!("loading the API key failed: {err}");
        None
    });
    config::update(cx, |c| {
        c.provider = id.into();
        c.model.clear();
        c.key = key;
    });
}

/// How often a recording field reads the keyboard tap.
const RECORD_POLL: Duration = Duration::from_millis(10);

struct Recorder {
    /// Reads keys until the shortcut is complete; dropping it stops the recording.
    recording: Option<Task<()>>,
    error: Option<SharedString>,
}

/// Records a shortcut from the keyboard itself, so modifier-only shortcuts like Ctrl+Win work and
/// no app keybinding gets in the way. The app's hotkeys are paused while Settings is active.
fn hotkey_field(
    id: &'static str,
    value: fn(&Config) -> &Shortcut,
    set: fn(&mut Config, Shortcut),
) -> SettingField<SharedString> {
    SettingField::render(move |_, window, cx| {
        let state = window.use_keyed_state(id, cx, |_, _| Recorder {
            recording: None,
            error: None,
        });
        let recorder = state.read(cx);
        let recording = recorder.recording.is_some();
        let content = match &recorder.error {
            Some(error) => Label::new(error.clone())
                .text_color(cx.theme().danger)
                .into_any_element(),
            None if recording => Label::new("Press the keys, then let go")
                .text_color(cx.theme().muted_foreground)
                .into_any_element(),
            None => h_flex()
                .gap_1()
                .children(value(cx.global::<Config>()).names().map(Kbd::label))
                .into_any_element(),
        };
        Button::new(id)
            .child(content)
            .outline()
            .selected(recording)
            .tab_stop(false)
            .w_48()
            .on_click(move |_, window, cx| record(&state, set, window, cx))
    })
}

fn record(
    state: &Entity<Recorder>,
    set: fn(&mut Config, Shortcut),
    window: &mut Window,
    cx: &mut App,
) {
    let tap = match Tap::new() {
        Ok(tap) => tap,
        Err(err) => {
            let error = hotkeys::Error::from(err).to_string().into();
            state.update(cx, |recorder, cx| {
                recorder.error = Some(error);
                cx.notify();
            });
            return;
        }
    };
    let recorder = state.downgrade();
    let task = window.spawn(cx, async move |cx| {
        let mut recording = Recording::default();
        loop {
            cx.background_executor().timer(RECORD_POLL).await;
            let finished = cx.update(|window, cx| {
                // Stop if Settings loses focus, so keys typed elsewhere are never recorded.
                let result = if window.is_window_active() {
                    let mut events = std::iter::from_fn(|| tap.try_recv().ok());
                    let Some(result) = events.find_map(|event| {
                        if let EventKind::KeyDown(Key::MetaLeft | Key::MetaRight) = event.kind {
                            hotkeys::mask_start_menu();
                        }
                        recording.feed(event.kind)
                    }) else {
                        return false;
                    };
                    result
                } else {
                    Ok(None)
                };
                finish(&recorder, result, set, cx)
            });
            if finished.unwrap_or(true) {
                return;
            }
        }
    });
    state.update(cx, |recorder, cx| {
        recorder.recording = Some(task);
        recorder.error = None;
        cx.notify();
    });
}

/// Saves the recorded shortcut, or shows why it can't be one and keeps recording. Returns whether
/// the recording is over.
fn finish(
    recorder: &WeakEntity<Recorder>,
    result: Result<Option<Shortcut>, hotkeys::Error>,
    set: fn(&mut Config, Shortcut),
    cx: &mut App,
) -> bool {
    let error = match result {
        Ok(Some(shortcut)) => {
            config::update(cx, |c| set(c, shortcut));
            None
        }
        Ok(None) => None,
        Err(err) => Some(err.to_string().into()),
    };
    let done = error.is_none();
    let updated = recorder.update(cx, |recorder, cx| {
        recorder.error = error;
        if done {
            recorder.recording = None;
        }
        cx.notify();
    });
    done || updated.is_err()
}
