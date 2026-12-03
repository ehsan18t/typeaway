use gpui_kit::component::Selectable as _;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::setting::{
    RenderOptions, SettingField, SettingGroup, SettingItem, SettingPage, Settings,
};
use gpui_kit::component::v_flex;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, FocusHandle, InteractiveElement as _,
    IntoElement, Keystroke, ParentElement as _, Render, SharedString, Styled as _, Subscription,
    TitlebarOptions, WeakEntity, Window, WindowBounds, WindowOptions, div, px, size,
};

use crate::app::{Event, Events};
use crate::config::{self, Config};
use crate::keys::{self, ApiKey};
use crate::provider::{self, Provider};
use crate::{audio, hotkeys};

pub fn open(cx: &mut App) -> anyhow::Result<AnyWindowHandle> {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(760.), px(560.)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some("STT Typer Settings".into()),
            ..TitlebarOptions::default()
        }),
        ..WindowOptions::default()
    };
    let mut microphones = vec![(SharedString::default(), "System default".into())];
    match audio::microphones() {
        Ok(found) => {
            microphones.extend(found.into_iter().map(|(id, name)| (id.into(), name.into())));
        }
        Err(err) => tracing::warn!("listing microphones failed: {err}"),
    }
    let (window, _) = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| {
            // Global hotkeys would swallow the keys the shortcut fields are recording.
            let activation = cx.observe_window_activation(window, |_, window, cx| {
                cx.global::<Events>()
                    .send(Event::SettingsActive(window.is_window_active()));
            });
            cx.on_release(|_, cx| cx.global::<Events>().send(Event::SettingsActive(false)))
                .detach();
            SettingsView {
                microphones,
                _activation: activation,
            }
        })
    })?;
    Ok(window)
}

/// Google's terms (effective 2026-03-23) let it use unpaid-tier content to improve its products.
const FREE_TIER_NOTICE: &str = "Free tier: Google may use what you dictate to improve its products. \
     Turn off \"Free tier key\" if billing is enabled on the key's project.";

struct SettingsView {
    /// `(id, name)` pairs, listed once when the window opens.
    microphones: Vec<(SharedString, SharedString)>,
    _activation: Subscription,
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = Settings::new("settings").page(SettingPage::new("General").groups([
            service_group(cx.global::<Config>().provider()),
            dictation_group(),
            microphone_group(self.microphones.clone()),
            hotkeys_group(),
        ]));
        v_flex()
            .size_full()
            .child(
                Alert::warning("free-tier", FREE_TIER_NOTICE)
                    .banner()
                    .visible(cx.global::<Config>().free_tier),
            )
            .child(div().flex_1().min_h_0().child(settings))
    }
}

fn service_group(provider: &dyn Provider) -> SettingGroup {
    let providers = provider::ALL
        .iter()
        .map(|p| (p.id().into(), p.name().into()))
        .collect();
    let models = provider
        .models()
        .iter()
        .map(|m| (m.id.into(), m.name.into()))
        .collect();
    SettingGroup::new().title("Speech service").items([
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
        SettingItem::new("API key", SettingField::render(api_key_input)).description(format!(
            "{} Stored in the system keychain.",
            provider.key_hint()
        )),
        SettingItem::new(
            "Free tier key",
            SettingField::switch(
                |cx| cx.global::<Config>().free_tier,
                |on, cx| config::update(cx, |c| c.free_tier = on),
            ),
        )
        .description("Turn this off if billing is enabled on the key's Google Cloud project."),
    ])
}

fn dictation_group() -> SettingGroup {
    SettingGroup::new().title("Dictation").items([
        SettingItem::new(
            "Smart formatting",
            SettingField::switch(
                |cx| cx.global::<Config>().smart,
                |on, cx| config::update(cx, |c| c.smart = on),
            ),
        )
        .description("Removes filler words, handles self-corrections and formats punctuation."),
        SettingItem::new(
            "Language",
            SettingField::input(
                |cx| cx.global::<Config>().language.clone().into(),
                |value, cx| config::update(cx, |c| c.language = value.trim().into()),
            ),
        )
        .description("Leave empty to detect automatically, or enter a code like en-US."),
        SettingItem::new(
            "Vocabulary",
            SettingField::input(
                |cx| cx.global::<Config>().vocabulary.clone().into(),
                |value, cx| config::update(cx, |c| c.vocabulary = value.into()),
            ),
        )
        .description("Comma-separated names and terms to recognise."),
    ])
}

fn microphone_group(microphones: Vec<(SharedString, SharedString)>) -> SettingGroup {
    SettingGroup::new()
        .title("Microphone")
        .items([SettingItem::new(
            "Input device",
            SettingField::dropdown(
                microphones,
                |cx| cx.global::<Config>().microphone.clone().into(),
                |value, cx| config::update(cx, |c| c.microphone = value.into()),
            ),
        )])
}

fn hotkeys_group() -> SettingGroup {
    SettingGroup::new().title("Hotkeys").items([
        SettingItem::new(
            "Hold to talk",
            hotkey_field(
                "hold-hotkey",
                |c| &c.hold_hotkey,
                |c, hotkey| {
                    c.hold_hotkey = hotkey;
                },
            ),
        )
        .description("Click, then press the keys you want."),
        SettingItem::new(
            "Toggle dictation",
            hotkey_field(
                "toggle-hotkey",
                |c| &c.toggle_hotkey,
                |c, hotkey| {
                    c.toggle_hotkey = hotkey;
                },
            ),
        )
        .description("Press once to start and again to stop. Esc cancels."),
    ])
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
    Input::new(input.read(cx)).mask_toggle().w_64()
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

struct Recorder {
    focus: FocusHandle,
    error: Option<SharedString>,
    _keys: Subscription,
}

/// Records a shortcut: click the field, then press the keys. The app pauses its global hotkeys
/// while Settings is active, so even the current shortcut reaches the field.
fn hotkey_field(
    id: &'static str,
    value: fn(&Config) -> &String,
    set: fn(&mut Config, String),
) -> SettingField<SharedString> {
    SettingField::render(move |_, window, cx| {
        let state = window.use_keyed_state(id, cx, |_, cx| {
            let focus = cx.focus_handle();
            let recorder = cx.weak_entity();
            // Interceptors run before keybindings, which would otherwise swallow combinations
            // such as Ctrl+K before an element's key listener sees them.
            let keys = cx.intercept_keystrokes({
                let focus = focus.clone();
                move |event, window, cx| {
                    if focus.is_focused(window) && !event.keystroke.is_modifier_key() {
                        tracing::debug!(keystroke = ?event.keystroke, "recording hotkey");
                        cx.stop_propagation();
                        record(&recorder, &event.keystroke, set, window, cx);
                    }
                }
            });
            Recorder {
                focus,
                error: None,
                _keys: keys,
            }
        });
        let focus = state.read(cx).focus.clone();
        let recording = focus.is_focused(window);
        let label = match &state.read(cx).error {
            Some(error) => error.clone(),
            None if recording => "Press a shortcut, or Esc to keep the current one".into(),
            None => value(cx.global::<Config>()).clone().into(),
        };
        div().track_focus(&focus).child(
            Button::new(id)
                .label(label)
                .outline()
                .selected(recording)
                .w_64()
                .on_click(move |_, window, cx| {
                    state.update(cx, |recorder, _| recorder.error = None);
                    focus.focus(window, cx);
                }),
        )
    })
}

fn record(
    recorder: &WeakEntity<Recorder>,
    keystroke: &Keystroke,
    set: fn(&mut Config, String),
    window: &mut Window,
    cx: &mut App,
) {
    let Keystroke { modifiers, key, .. } = keystroke;
    let error = if key == "escape" && !modifiers.modified() {
        None
    } else {
        match hotkeys::from_keystroke(*modifiers, key) {
            Ok(hotkey) => {
                config::update(cx, |c| set(c, hotkey));
                None
            }
            Err(err) => Some(err.to_string().into()),
        }
    };
    let keep_recording = error.is_some();
    recorder
        .update(cx, |recorder, cx| {
            recorder.error = error;
            cx.notify();
        })
        .expect("the recorder owns this interceptor, so it is alive");
    if !keep_recording {
        window.blur(cx);
    }
}
