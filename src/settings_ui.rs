use gpui_kit::component::alert::Alert;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::setting::{
    RenderOptions, SettingField, SettingGroup, SettingItem, SettingPage, Settings,
};
use gpui_kit::component::v_flex;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Context, IntoElement, ParentElement as _,
    Render, SharedString, Styled as _, TitlebarOptions, Window, WindowBounds, WindowOptions, div,
    px, size,
};

use crate::app::{Event, Events};
use crate::audio;
use crate::config::{self, Config, HOTKEY_CHOICES};
use crate::keys::{self, ApiKey};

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
    let (window, _) = gpui_kit::open_window(options, cx, |_, cx| {
        cx.new(|_| SettingsView { microphones })
    })?;
    Ok(window)
}

/// Google's terms (effective 2026-03-23) let it use unpaid-tier content to improve its products.
const FREE_TIER_NOTICE: &str = "Free tier: Google may use what you dictate to improve its products. \
     Turn off \"Free tier key\" if billing is enabled on the key's project.";

struct SettingsView {
    /// `(id, name)` pairs, listed once when the window opens.
    microphones: Vec<(SharedString, SharedString)>,
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = Settings::new("settings").page(
            SettingPage::new("General").groups([
                SettingGroup::new().title("Gemini").items([
                    SettingItem::new("API key", SettingField::render(api_key_input)).description(
                        "Create one at aistudio.google.com. Stored in the system keychain.",
                    ),
                    SettingItem::new(
                        "Free tier key",
                        SettingField::switch(
                            |cx| cx.global::<Config>().free_tier,
                            |on, cx| config::update(cx, |c| c.free_tier = on),
                        ),
                    )
                    .description(
                        "Turn this off if billing is enabled on the key's Google Cloud project.",
                    ),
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
                    .description(
                        "Leave empty to detect automatically, or enter a code like en-US.",
                    ),
                    SettingItem::new(
                        "Vocabulary",
                        SettingField::input(
                            |cx| cx.global::<Config>().vocabulary.clone().into(),
                            |value, cx| config::update(cx, |c| c.vocabulary = value.into()),
                        ),
                    )
                    .description("Comma-separated names and terms to recognise."),
                ]),
                SettingGroup::new()
                    .title("Microphone")
                    .items([SettingItem::new(
                        "Input device",
                        SettingField::dropdown(
                            self.microphones.clone(),
                            |cx| cx.global::<Config>().microphone.clone().into(),
                            |value, cx| config::update(cx, |c| c.microphone = value.into()),
                        ),
                    )]),
                SettingGroup::new().title("Hotkeys").items([
                    SettingItem::new(
                        "Hold to talk",
                        SettingField::dropdown(
                            hotkey_options(),
                            |cx| cx.global::<Config>().hold_hotkey.clone().into(),
                            |value, cx| set_hotkey(cx, |c| c.hold_hotkey = value.into()),
                        ),
                    ),
                    SettingItem::new(
                        "Toggle dictation",
                        SettingField::dropdown(
                            hotkey_options(),
                            |cx| cx.global::<Config>().toggle_hotkey.clone().into(),
                            |value, cx| set_hotkey(cx, |c| c.toggle_hotkey = value.into()),
                        ),
                    )
                    .description("Press once to start and again to stop. Esc cancels."),
                ]),
            ]),
        );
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

/// The stock input field can't mask its text, so the key gets its own masked input.
fn api_key_input(_: &RenderOptions, window: &mut Window, cx: &mut App) -> Input {
    let input = window.use_keyed_state("api-key", cx, |window, cx| {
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
                set_api_key(&value, cx);
            }
        })
        .detach();
        input
    });
    Input::new(input.read(cx)).mask_toggle().w_64()
}

fn set_api_key(value: &str, cx: &mut App) {
    let value = value.trim();
    if let Err(err) = keys::save(value) {
        tracing::error!("saving the API key failed: {err}");
    }
    config::update(cx, |c| {
        c.key = (!value.is_empty()).then(|| ApiKey::new(value.into()));
    });
}

fn set_hotkey(cx: &mut App, change: impl FnOnce(&mut Config)) {
    config::update(cx, change);
    cx.global::<Events>().send(Event::HotkeysChanged);
}

fn hotkey_options() -> Vec<(SharedString, SharedString)> {
    HOTKEY_CHOICES
        .iter()
        .map(|&choice| (choice.into(), choice.into()))
        .collect()
}
