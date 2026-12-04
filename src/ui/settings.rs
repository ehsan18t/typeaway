use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::Button;
use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::label::Label;
use gpui_kit::component::setting::{
    RenderOptions, SettingField, SettingGroup, SettingItem, SettingPage, Settings, SettingsState,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, h_flex,
};
use std::time::Duration;

use gpui_kit::{
    App, AppContext as _, Axis, Entity, IntoElement, ParentElement as _, SharedString, Styled as _,
    Task, WeakEntity, Window, px,
};
use keytap::{EventKind, Key, Tap};

use crate::app::{Event, Events};
use crate::autostart;
use crate::config::{self, Config, Overlay};
use crate::history::{self, History, Retention, SaveAudio};
use crate::hotkeys::{self, Recording, Shortcut};
use crate::keys::{self, ApiKey};
use crate::provider::{self, Provider};

/// Google's terms (effective 2026-03-23) let it use unpaid-tier content to improve its products.
const FREE_TIER_NOTICE: &str = "Google may use what you dictate to improve its products. Turn off \"Free tier key\" if billing is enabled on the key's project.";

/// The Settings screen: its own sidebar of pages.
pub(super) fn render(
    state: &Entity<SettingsState>,
    microphones: Vec<(SharedString, SharedString)>,
    cx: &App,
) -> impl IntoElement {
    let config = cx.global::<Config>();
    // Keep this order in step with `SettingsPage`.
    Settings::new("settings")
        .state(state)
        .sidebar_width(px(220.))
        .with_group_variant(GroupBoxVariant::Outline)
        .pages([
            general_page(config),
            service_page(config.provider(), config.free_tier),
            dictation_page(),
            microphone_page(microphones),
            shortcuts_page(),
            history_page(),
        ])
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
        .description("Click a shortcut, press the new keys, then let go. Modifier-only shortcuts like Ctrl+Win work.")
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

fn history_page() -> SettingPage {
    let retention = Retention::ALL
        .iter()
        .map(|r| (r.label().into(), r.label().into()))
        .collect();
    let save_audio = SaveAudio::ALL
        .iter()
        .map(|s| (s.label().into(), s.label().into()))
        .collect();
    SettingPage::new("History")
        .icon(Icon::new(Lucide::Clock))
        .description("What is kept on this computer, and for how long.")
        .group(
            SettingGroup::new().items([
                SettingItem::new(
                    "Save transcripts",
                    SettingField::switch(
                        |cx| cx.global::<Config>().keep_history,
                        |on, cx| config::update(cx, |c| c.keep_history = on),
                    ),
                )
                .description(
                    "Keeps what you dictate so you can find, copy or retry it in History.",
                ),
                SettingItem::new(
                    "Save recordings",
                    SettingField::dropdown(
                        save_audio,
                        |cx| cx.global::<Config>().save_audio.label().into(),
                        |value, cx| {
                            if let Some(&save) = SaveAudio::ALL.iter().find(|s| value == s.label())
                            {
                                config::update(cx, |c| c.save_audio = save);
                            }
                        },
                    ),
                )
                .description(
                    "A saved recording can be transcribed again from History. Saved as WAV files.",
                ),
                SettingItem::new(
                    "Keep history for",
                    SettingField::dropdown(
                        retention,
                        |cx| cx.global::<Config>().history_retention.label().into(),
                        |value, cx| {
                            if let Some(&retention) =
                                Retention::ALL.iter().find(|r| value == r.label())
                            {
                                config::update(cx, |c| c.history_retention = retention);
                                history::prune(cx, retention);
                            }
                        },
                    ),
                )
                .description("Older dictations and their recordings are deleted."),
                SettingItem::new(
                    "Saved files",
                    SettingField::render(|_, _, _| {
                        Button::new("open-history-folder")
                            .icon(IconName::FolderOpen)
                            .label("Open folder")
                            .outline()
                            .on_click(|_, _, cx| {
                                let dir = cx.global::<History>().dir().to_owned();
                                cx.open_with_system(&dir);
                            })
                    }),
                )
                .description("Where history and recordings are stored."),
                SettingItem::new(
                    "Clear history",
                    SettingField::render(|_, _, cx| {
                        Button::new("clear-history-setting")
                            .icon(Icon::new(Lucide::Trash))
                            .label("Clear history…")
                            .outline()
                            .disabled(cx.global::<History>().is_empty())
                            .on_click(|_, window, cx| super::history::confirm_clear(window, cx))
                    }),
                )
                .description("Deletes every saved dictation and recording. Totals on Home stay."),
            ]),
        )
}

fn general_page(config: &Config) -> SettingPage {
    let overlay = Overlay::ALL
        .iter()
        .map(|o| (o.label().into(), o.label().into()))
        .collect();
    let overlay_hint = if config.provider().model(&config.model).live {
        "Shows while you talk and hides as soon as you stop. Errors show either way."
    } else {
        "Shows while you talk and hides as soon as you stop. Live text needs a live model; this one shows the status only."
    };
    SettingPage::new("General")
        .icon(Icon::new(IconName::Settings))
        .description("How STT Typer runs and what it shows while you dictate.")
        .group(
            SettingGroup::new().items([
                SettingItem::new(
                    "Overlay",
                    SettingField::dropdown(
                        overlay,
                        |cx| cx.global::<Config>().overlay.label().into(),
                        |value, cx| {
                            if let Some(&overlay) = Overlay::ALL.iter().find(|o| value == o.label())
                            {
                                config::update(cx, |c| c.overlay = overlay);
                            }
                        },
                    ),
                )
                .description(overlay_hint),
                SettingItem::new(
                    START_WITH_OS,
                    SettingField::switch(
                        |_| {
                            autostart::is_enabled().unwrap_or_else(|err| {
                                tracing::warn!("reading the start-up setting failed: {err}");
                                false
                            })
                        },
                        |on, cx| {
                            if let Err(err) = autostart::set(on) {
                                tracing::error!("changing the start-up setting failed: {err}");
                            }
                            // The switch reads the OS setting, so redraw it.
                            cx.refresh_windows();
                        },
                    ),
                )
                .description("Starts in the tray when you sign in, ready to dictate."),
            ]),
        )
}

#[cfg(windows)]
const START_WITH_OS: &str = "Start with Windows";
#[cfg(not(windows))]
const START_WITH_OS: &str = "Start when you sign in";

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

/// Pauses the app's hotkeys, which would otherwise act on the keys being recorded, until dropped.
struct PausedHotkeys(Events);

impl PausedHotkeys {
    fn new(cx: &App) -> Self {
        let events = cx.global::<Events>().clone();
        events.send(Event::RecordingShortcut(true));
        Self(events)
    }
}

impl Drop for PausedHotkeys {
    fn drop(&mut self) {
        self.0.send(Event::RecordingShortcut(false));
    }
}

/// How often a recording field reads the keyboard tap.
const RECORD_POLL: Duration = Duration::from_millis(10);

struct Recorder {
    /// Reads keys until the shortcut is complete; dropping it stops the recording.
    recording: Option<Task<()>>,
    error: Option<SharedString>,
}

/// Records a shortcut from the keyboard itself, so modifier-only shortcuts like Ctrl+Win work and
/// no app keybinding gets in the way.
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
    let paused = PausedHotkeys::new(cx);
    let task = window.spawn(cx, async move |cx| {
        let _paused = paused;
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
