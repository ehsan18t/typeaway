use std::collections::HashMap;
use std::time::Duration;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::combobox::{Combobox, ComboboxEvent, ComboboxState};
use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::label::Label;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::searchable_list::{SearchableListItem, SearchableVec};
use gpui_kit::component::setting::{
    SettingField, SettingGroup, SettingItem, SettingPage, Settings, SettingsState,
};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, IndexPath, Selectable as _, Sizable as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Axis, Context, Entity, IntoElement, ParentElement as _,
    SharedString, StyleRefinement, Styled as _, Subscription, Task, WeakEntity, Window, div, px,
    transparent_black,
};
use keytap::{EventKind, Key, Tap, TryRecvError};

use super::MainView;
use crate::app::{Event, Events};
use crate::autostart;
use crate::config::{
    self, CaptionsMaxDuration, Config, LIVE_CAPTIONS_SUPPORTED, Overlay, SilenceTimeout,
};
use crate::history::{self, History, Retention, SaveAudio};
use crate::hotkeys::{self, Recording, Shortcut};
use crate::keys::{self, ApiKey};
use crate::languages;
use crate::logging;
use crate::provider;

/// Google's terms (effective 2026-03-23) let it use unpaid-tier content to improve its products.
const FREE_TIER_NOTICE: &str = "Google may use what you dictate to improve its products. Turn \
                                this off if billing is enabled on the key's Google Cloud project.";
const CAPTIONS_FREE_TIER_WARNING: &str = "Live captions stream all system audio — including other people's voices — to Google. On a \
     free-tier key, Google may use that audio to improve its products. Turn off Free tier key \
     under Speech if billing is enabled on this key.";
const KEY_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);

pub(super) struct Props {
    pub(super) view: WeakEntity<MainView>,
    pub(super) microphones: Vec<(SharedString, SharedString)>,
    pub(super) autostart: bool,
    pub(super) recorder: Entity<ShortcutRecorder>,
    pub(super) key_saver: Entity<KeySaver>,
}

pub(super) fn read_autostart() -> bool {
    autostart::is_enabled().unwrap_or_else(|err| {
        tracing::warn!("reading the start-up setting failed: {err}");
        false
    })
}

/// The Settings screen: a slim menu on the left, and each page's rows on soft panels.
pub(super) fn render(state: &Entity<SettingsState>, props: Props, cx: &App) -> Settings {
    Settings::new("settings")
        .state(state)
        .sidebar_width(px(200.))
        .sidebar_style(&StyleRefinement::default().pl_4().pt_3())
        // The search box would be the screen's loudest element for about fifteen settings.
        .header_style(&StyleRefinement::default().hidden())
        .with_group_variant(GroupBoxVariant::Fill)
        .pages(
            pages(props, cx)
                .into_iter()
                .map(|page| page.header_style(&page_header())),
        )
}

/// A page's title and description, without the rule under them.
fn page_header() -> StyleRefinement {
    StyleRefinement::default()
        .px_8()
        .pt_6()
        .pb_1()
        .border_color(transparent_black())
}

/// The Settings sidebar's pages, in `SettingsPage` order.
fn pages(props: Props, cx: &App) -> Vec<SettingPage> {
    let config = cx.global::<Config>();
    let mut pages = vec![
        general_page(config, props.autostart, props.view),
        speech_page(config, props.key_saver),
    ];
    if LIVE_CAPTIONS_SUPPORTED {
        pages.push(captions_page(config));
    }
    pages.push(input_page(props.recorder, props.microphones));
    pages.push(history_page(config.keep_history));
    pages
}

fn captions_page(config: &Config) -> SettingPage {
    let translating = config.captions_translate_to.is_some();
    let translate_models: Vec<(SharedString, SharedString)> = config
        .provider()
        .translate_models()
        .iter()
        .map(|m| (m.id.into(), m.name.into()))
        .collect();
    let mut main_items = Vec::new();
    if config.free_tier {
        main_items.push(captions_free_tier_item(
            !config.captions_free_tier_acknowledged,
        ));
    }
    main_items.extend([
        SettingItem::new(
            "Translate to",
            SettingField::render(|options, window, cx| {
                translate_picker(options.size(), options.is_disabled(), window, cx)
            }),
        )
        .description(
            "Leave off to caption in the spoken language, or pick a language to translate into.",
        ),
        SettingItem::new(
            "Translation model",
            SettingField::dropdown(
                translate_models,
                |cx| {
                    let config = cx.global::<Config>();
                    config
                        .provider()
                        .translate_model(&config.translate_model)
                        .map_or_else(SharedString::default, |m| m.id.into())
                },
                |value, cx| config::update(cx, |c| c.translate_model = value.into()),
            ),
        )
        .disabled(!translating)
        .description("Used when Translate to is set."),
    ]);
    SettingPage::new("Captions")
        .icon(Icon::new(Lucide::Captions))
        .description("Live subtitles and translation for system audio.")
        .group(SettingGroup::new().items(main_items))
        .group(heading("Session limits", None))
        .group(captions_limits_group())
}

fn captions_free_tier_item(needs_confirm: bool) -> SettingItem {
    SettingItem::render(move |_, _, _| {
        v_flex()
            .w_full()
            .gap_2()
            .child(
                Alert::warning("captions-free-tier-warning", CAPTIONS_FREE_TIER_WARNING)
                    .title("Free-tier key"),
            )
            .when(needs_confirm, |this| {
                this.child(
                    h_flex().child(
                        Button::new("confirm-start-captions")
                            .primary()
                            .label("Start live captions")
                            .on_click(|_, _, cx| {
                                config::update(cx, |c| {
                                    c.captions_free_tier_acknowledged = true;
                                });
                                cx.global::<Events>().send(Event::StartCaptionsConfirmed);
                            }),
                    ),
                )
            })
    })
}

fn captions_limits_group() -> SettingGroup {
    let durations: Vec<(SharedString, SharedString)> = CaptionsMaxDuration::ALL
        .iter()
        .map(|d| (d.label().into(), d.label().into()))
        .collect();
    let silences: Vec<(SharedString, SharedString)> = SilenceTimeout::ALL
        .iter()
        .map(|s| (s.label().into(), s.label().into()))
        .collect();
    SettingGroup::new().items([
        SettingItem::new(
            "Max session duration",
            SettingField::dropdown(
                durations,
                |cx| cx.global::<Config>().captions_max_duration.label().into(),
                |value, cx| {
                    if let Some(&limit) =
                        CaptionsMaxDuration::ALL.iter().find(|d| value == d.label())
                    {
                        config::update(cx, |c| c.captions_max_duration = limit);
                    }
                },
            ),
        )
        .description("Stops captions automatically to keep sessions bounded."),
        SettingItem::new(
            "Auto-stop after silence",
            SettingField::dropdown(
                silences,
                |cx| {
                    cx.global::<Config>()
                        .captions_silence_timeout
                        .label()
                        .into()
                },
                |value, cx| {
                    if let Some(&timeout) = SilenceTimeout::ALL.iter().find(|s| value == s.label())
                    {
                        config::update(cx, |c| c.captions_silence_timeout = timeout);
                    }
                },
            ),
        )
        .description("Stops captions if no system audio plays for this long."),
    ])
}

fn speech_page(config: &Config, key_saver: Entity<KeySaver>) -> SettingPage {
    let provider = config.provider();
    let providers = provider::ALL
        .iter()
        .map(|p| (p.id().into(), p.name().into()))
        .collect();
    let models = provider
        .models()
        .iter()
        .map(|m| (m.id.into(), m.name.into()))
        .collect();
    let provider_saver = key_saver.clone();
    let model_item = SettingItem::new(
        "Model",
        SettingField::dropdown(
            models,
            |cx| {
                let config = cx.global::<Config>();
                config.provider().model(&config.model).id.into()
            },
            |value, cx| config::update(cx, |c| c.model = value.into()),
        ),
    );
    // Only a model that differs from the rest in a way its name doesn't say has a note.
    let model_item = match provider.model(&config.model).note() {
        Some(note) => model_item.description(note),
        None => model_item,
    };
    let service = [
        SettingItem::new(
            "Provider",
            SettingField::dropdown(
                providers,
                |cx| cx.global::<Config>().provider.clone().into(),
                move |value, cx| set_provider(&value, &provider_saver, cx),
            ),
        ),
        model_item,
        SettingItem::new(
            "API key",
            SettingField::render(move |_, window, cx| api_key_input(&key_saver, window, cx)),
        )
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
        .description(FREE_TIER_NOTICE),
    ];
    SettingPage::new("Speech")
        .icon(Icon::new(Lucide::AudioLines))
        .description("Where your voice is sent, and what it should listen for.")
        .group(heading("Service", None))
        .group(SettingGroup::new().items(service))
        .group(heading("Recognition", None))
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
                    "Languages",
                    SettingField::render(|options, window, cx| {
                        languages_picker(options.size(), options.is_disabled(), window, cx)
                    }),
                )
                .description(
                    "Auto-detect works across 85+ languages. Pick specific languages to improve \
                     mixed-language dictation.",
                )
                .layout(Axis::Vertical),
                SettingItem::new(
                    "Vocabulary",
                    SettingField::input(
                        |cx| cx.global::<Config>().vocabulary.clone().into(),
                        |value, cx| config::update(cx, |c| c.vocabulary = value.into()),
                    ),
                )
                .description("Names and terms to recognise, separated by commas.")
                .layout(Axis::Vertical),
            ]),
        )
}

fn input_page(
    recorder: Entity<ShortcutRecorder>,
    microphones: Vec<(SharedString, SharedString)>,
) -> SettingPage {
    let mut shortcuts = vec![
        SettingItem::new(
            "Hold to talk",
            hotkey_field("hold-hotkey", HotkeyTarget::Hold, recorder.clone()),
        )
        .description("Hold, speak, let go. The text is typed where your cursor is."),
        SettingItem::new(
            "Start and stop",
            hotkey_field("toggle-hotkey", HotkeyTarget::Toggle, recorder.clone()),
        )
        .description("Press once to start, again to stop. Esc cancels."),
    ];
    if LIVE_CAPTIONS_SUPPORTED {
        shortcuts.push(
            SettingItem::new(
                "Live captions",
                hotkey_field("captions-hotkey", HotkeyTarget::Captions, recorder),
            )
            .description("Starts or stops live captions for system audio."),
        );
    }
    SettingPage::new("Input")
        .icon(Icon::new(Lucide::Keyboard))
        .description("The keys that start a dictation and the microphone that hears it.")
        .group(heading(
            "Shortcuts",
            Some(
                "Click a shortcut, press the new keys, then let go. Modifier-only shortcuts like \
                 Ctrl+Win work.",
            ),
        ))
        .group(SettingGroup::new().items(shortcuts))
        .group(heading("Microphone", None))
        .group(SettingGroup::new().item(SettingItem::new(
            "Input device",
            SettingField::dropdown(
                microphones,
                |cx| cx.global::<Config>().microphone.clone().into(),
                |value, cx| config::update(cx, |c| c.microphone = value.into()),
            ),
        )))
}

fn general_page(config: &Config, autostart: bool, view: WeakEntity<MainView>) -> SettingPage {
    let overlay = Overlay::ALL
        .iter()
        .map(|o| (o.label().into(), o.label().into()))
        .collect();
    let overlay_hint = if config.provider().model(&config.model).live {
        "A small pill at the bottom of your screen. Errors show either way."
    } else {
        "A small pill at the bottom of your screen. Your words need a live model; this one          shows just the status."
    };
    SettingPage::new("General")
        .icon(Icon::new(Lucide::SlidersHorizontal))
        .description("How Typeaway starts, and what it shows while you talk.")
        .group(
            SettingGroup::new().items([
                SettingItem::new(
                    START_WITH_OS,
                    SettingField::render(move |options, _, _| {
                        let view = view.clone();
                        Switch::new("start-with-os")
                            .accessibility_label(START_WITH_OS)
                            .checked(autostart)
                            .disabled(options.is_disabled())
                            .with_size(options.size())
                            .on_click(move |&on, window, cx| {
                                if let Err(err) = autostart::set(on) {
                                    tracing::error!("changing the start-up setting failed: {err}");
                                    window.push_notification(
                                        Notification::error(format!(
                                            "Can't change start-up setting: {err}"
                                        )),
                                        cx,
                                    );
                                }
                                let _ = view.update(cx, MainView::refresh_autostart);
                            })
                    }),
                )
                .description("Starts in the tray when you sign in, ready to dictate."),
                SettingItem::new(
                    "While you talk, show",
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
            ]),
        )
        .group(heading("Diagnostics", None))
        .group(diagnostics_group())
}

/// A heading within a page. A titled group would also be listed under its page in the sidebar,
/// and those lists stay open once visited.
fn heading(title: &'static str, description: Option<&'static str>) -> SettingGroup {
    SettingGroup::new()
        .variant(GroupBoxVariant::Normal)
        .item(SettingItem::render(move |_, _, cx| {
            // Each group is padded above and below; pull the heading down onto its group.
            v_flex()
                .pt_2()
                .mb_neg_5()
                .gap_1()
                .child(div().text_color(cx.theme().muted_foreground).child(title))
                .when_some(description, |this, description| {
                    this.child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(description),
                    )
                })
        }))
}

fn history_page(keep_history: bool) -> SettingPage {
    let retention = Retention::ALL
        .iter()
        .map(|r| (r.label().into(), r.label().into()))
        .collect();
    let save_audio = SaveAudio::ALL
        .iter()
        .map(|s| (s.label().into(), s.label().into()))
        .collect();
    let items = [
        SettingItem::new(
            "Keep dictations",
            SettingField::switch(
                |cx| cx.global::<Config>().keep_history,
                |on, cx| config::update(cx, |c| c.keep_history = on),
            ),
        )
        .description("Keeps what you dictate on this computer, so you can find, copy or retry it."),
        SettingItem::new(
            "Save recordings",
            SettingField::dropdown(
                save_audio,
                |cx| cx.global::<Config>().save_audio.label().into(),
                |value, cx| {
                    if let Some(&save) = SaveAudio::ALL.iter().find(|s| value == s.label()) {
                        config::update(cx, |c| c.save_audio = save);
                    }
                },
            ),
        )
        .disabled(!keep_history)
        .description("A saved recording can be transcribed again. Saved as WAV files."),
        SettingItem::new(
            "Keep for",
            SettingField::dropdown(
                retention,
                |cx| cx.global::<Config>().history_retention.label().into(),
                |value, cx| {
                    if let Some(&retention) = Retention::ALL.iter().find(|r| value == r.label()) {
                        config::update(cx, |c| c.history_retention = retention);
                        history::prune(cx, retention);
                    }
                },
            ),
        )
        .disabled(!keep_history)
        .description("Older dictations and their recordings are deleted."),
        SettingItem::new(
            "Saved files",
            SettingField::render(|_, _, _| {
                Button::new("open-history-folder")
                    .icon(IconName::FolderOpen)
                    .label("Open folder")
                    .outline()
                    .on_click(|_, window, cx| {
                        let history = cx.global::<History>();
                        if let Err(err) = history.ensure_dir() {
                            tracing::warn!(error = %err, "opening history folder failed");
                            window.push_notification(
                                Notification::error(format!("Can't open history folder: {err}")),
                                cx,
                            );
                            return;
                        }
                        let dir = history.dir().to_owned();
                        cx.open_with_system(&dir);
                    })
            }),
        )
        .description("Where dictations and recordings are stored."),
        SettingItem::new(
            "Clear dictations",
            SettingField::render(|_, _, cx| {
                Button::new("clear-history-setting")
                    .icon(Icon::new(Lucide::Trash))
                    .label("Clear all…")
                    .outline()
                    .disabled(cx.global::<History>().is_empty())
                    .on_click(|_, window, cx| super::history::confirm_clear(window, cx))
            }),
        )
        .description("Deletes every saved dictation and recording. Totals stay."),
    ];
    SettingPage::new("History")
        .icon(Icon::new(Lucide::Clock))
        .description("What is kept on this computer, and for how long.")
        .group(SettingGroup::new().items(items))
}

fn diagnostics_group() -> SettingGroup {
    let log_dir = logging::dir();
    let logs_ok = log_dir.is_ok();
    let mut items = Vec::new();
    if let Err(reason) = log_dir {
        items.push(SettingItem::render(move |_, _, _| {
            Alert::warning("logs-unavailable", reason).title("Log files unavailable")
        }));
    }
    items.extend([
        SettingItem::new(
            "Debug logging",
            SettingField::switch(
                |cx| cx.global::<Config>().debug_logging,
                |on, cx| {
                    config::update(cx, |c| c.debug_logging = on);
                    logging::set_debug(on);
                    tracing::debug!(enabled = on, "debug logging toggled");
                },
            ),
        )
        .disabled(!logs_ok)
        .description(
            "Records extra detail in log files to help trace issues. Never logs keys, audio or transcripts.",
        ),
        SettingItem::new(
            "Log files",
            SettingField::render(|options, _, _| {
                Button::new("open-logs-folder")
                    .icon(IconName::FolderOpen)
                    .label("Open folder")
                    .outline()
                    .disabled(options.is_disabled())
                    .on_click(|_, window, cx| match logging::ensure_dir() {
                        Ok(dir) => cx.open_with_system(&dir),
                        Err(err) => {
                            tracing::warn!(error = %err, "opening logs folder failed");
                            window.push_notification(
                                Notification::error(format!("Can't open log folder: {err}")),
                                cx,
                            );
                        }
                    })
            }),
        )
        .disabled(!logs_ok)
        .description("Where diagnostic logs are stored."),
    ]);
    SettingGroup::new().items(items)
}

#[cfg(windows)]
const START_WITH_OS: &str = "Start with Windows";
#[cfg(not(windows))]
const START_WITH_OS: &str = "Start when you sign in";

struct PendingKey {
    provider_id: String,
    value: String,
}

/// Updates the in-memory API key immediately while debouncing keychain writes.
pub(super) struct KeySaver {
    window: AnyWindowHandle,
    pending: Option<PendingKey>,
    committed: HashMap<String, String>,
    timer: Option<Task<()>>,
}

impl KeySaver {
    pub(super) fn new(config: &Config, window: AnyWindowHandle) -> Self {
        let mut committed = HashMap::new();
        let key = config
            .key
            .as_ref()
            .map(|k| k.expose().trim().to_owned())
            .unwrap_or_default();
        committed.insert(config.provider.clone(), key);
        Self {
            window,
            pending: None,
            committed,
            timer: None,
        }
    }

    fn on_change(
        &mut self,
        provider_id: &str,
        value: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let trimmed = value.trim();
        config::set_key(
            cx,
            (!trimmed.is_empty()).then(|| ApiKey::new(trimmed.into())),
        );
        self.pending = Some(PendingKey {
            provider_id: provider_id.to_owned(),
            value: trimmed.to_owned(),
        });
        let entity = cx.entity().downgrade();
        self.timer = Some(window.spawn(cx, async move |cx| {
            cx.background_executor().timer(KEY_SAVE_DEBOUNCE).await;
            let _ = cx.update(|window, cx| {
                let _ = entity.update(cx, |saver, cx| saver.flush(Some(window), cx));
            });
        }));
    }

    pub(super) fn flush(&mut self, window: Option<&mut Window>, cx: &mut App) {
        self.timer = None;
        let Some(pending) = self.pending.take() else {
            return;
        };
        let previous = self
            .committed
            .get(&pending.provider_id)
            .map_or("", String::as_str);
        if pending.value == previous {
            return;
        }
        if let Err(err) = keys::save(&pending.provider_id, &pending.value) {
            tracing::error!("saving the API key failed: {err}");
            notify_error(
                window,
                self.window,
                format!("Can't save API key: {err}"),
                cx,
            );
            return;
        }
        let is_current_provider = cx.global::<Config>().provider == pending.provider_id;
        let reset_free_tier =
            should_reset_free_tier(previous, &pending.value, cx.global::<Config>().free_tier)
                && is_current_provider;
        let reset_captions_ack =
            should_reset_captions_ack(previous, &pending.value) && is_current_provider;
        self.committed.insert(pending.provider_id, pending.value);
        if reset_free_tier || reset_captions_ack {
            config::update(cx, |c| {
                if reset_free_tier {
                    c.free_tier = true;
                }
                if reset_captions_ack {
                    c.captions_free_tier_acknowledged = false;
                }
            });
        }
    }
}

fn should_reset_free_tier(previous: &str, new_trimmed: &str, free_tier: bool) -> bool {
    !free_tier && !new_trimmed.is_empty() && new_trimmed != previous
}

fn should_reset_captions_ack(previous: &str, new_trimmed: &str) -> bool {
    !new_trimmed.is_empty() && new_trimmed != previous
}

fn notify_error(
    window: Option<&mut Window>,
    handle: AnyWindowHandle,
    message: String,
    cx: &mut App,
) {
    if let Some(window) = window {
        window.push_notification(Notification::error(message), cx);
    } else {
        cx.spawn(async move |cx| {
            let _ = handle.update(cx, |_, window, cx| {
                window.push_notification(Notification::error(message), cx);
            });
        })
        .detach();
    }
}

/// The stock input field can't mask its text, so the key gets its own masked input.
pub(super) fn api_key_input(
    key_saver: &Entity<KeySaver>,
    window: &mut Window,
    cx: &mut App,
) -> Input {
    let provider = cx.global::<Config>().provider();
    let id = SharedString::from(format!("api-key-{}", provider.id()));
    let key_saver = key_saver.clone();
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
        let provider_id = provider.id();
        window
            .subscribe(
                &input,
                cx,
                move |input, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => {
                        let value = input.read(cx).value();
                        key_saver.update(cx, |saver, cx| {
                            saver.on_change(provider_id, &value, window, cx);
                        });
                    }
                    InputEvent::Blur | InputEvent::PressEnter { .. } => {
                        key_saver.update(cx, |saver, cx| {
                            saver.flush(Some(window), cx);
                        });
                    }
                    InputEvent::Focus => {}
                },
            )
            .detach();
        input
    });
    Input::new(input.read(cx)).mask_toggle().w_full()
}

/// Switches provider, with that provider's stored key and default model.
fn set_provider(id: &str, key_saver: &Entity<KeySaver>, cx: &mut App) {
    key_saver.update(cx, |saver, cx| saver.flush(None, cx));
    let key = keys::load(id).unwrap_or_else(|err| {
        tracing::error!("loading the API key failed: {err}");
        None
    });
    let committed = key
        .as_ref()
        .map(|k| k.expose().trim().to_owned())
        .unwrap_or_default();
    key_saver.update(cx, |saver, _| {
        saver.committed.insert(id.to_owned(), committed);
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyTarget {
    Hold,
    Toggle,
    Captions,
}

struct ActiveRecording {
    target: HotkeyTarget,
    /// Reads keys until the shortcut is complete; dropping it stops the recording.
    _task: Task<()>,
    paused: PausedHotkeys,
}

#[derive(Default)]
pub(super) struct ShortcutRecorder {
    active: Option<ActiveRecording>,
    error: Option<(HotkeyTarget, SharedString)>,
}

impl ShortcutRecorder {
    pub(super) fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.active.is_some() || self.error.is_some() {
            self.active = None;
            self.error = None;
            cx.notify();
        }
    }

    fn is_recording(&self, target: HotkeyTarget) -> bool {
        self.active.as_ref().is_some_and(|a| a.target == target)
    }

    fn error_for(&self, target: HotkeyTarget) -> Option<&SharedString> {
        self.error
            .as_ref()
            .filter(|(err_target, _)| *err_target == target)
            .map(|(_, msg)| msg)
    }

    fn toggle(&mut self, target: HotkeyTarget, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_recording(target) {
            self.cancel(cx);
            return;
        }
        // Drop any previous recording task before starting a new one, reusing its pause guard so
        // RecordingShortcut(false) is never queued after RecordingShortcut(true).
        let paused = self.active.take().map(|active| active.paused);
        let tap = match Tap::new() {
            Ok(tap) => tap,
            Err(err) => {
                tracing::error!(error = %err, "failed to open keyboard tap for shortcut recording");
                drop(paused);
                self.error = Some((target, hotkeys::Error::from(err).to_string().into()));
                cx.notify();
                return;
            }
        };
        let paused = paused.unwrap_or_else(|| PausedHotkeys::new(cx));
        let recorder = cx.entity().downgrade();
        let task = window.spawn(cx, async move |cx| {
            let mut recording = Recording::default();
            loop {
                cx.background_executor().timer(RECORD_POLL).await;
                let finished = cx.update(|window, cx| {
                    // Stop if Settings loses focus, so keys typed elsewhere are never recorded.
                    if !window.is_window_active() {
                        return finish(&recorder, target, Ok(None), cx);
                    }
                    let result = loop {
                        match tap.try_recv() {
                            Ok(event) => {
                                if let EventKind::KeyDown(Key::MetaLeft | Key::MetaRight) =
                                    event.kind
                                {
                                    hotkeys::mask_start_menu();
                                }
                                if let Some(result) = recording.feed(event.kind) {
                                    break result;
                                }
                            }
                            Err(TryRecvError::Empty) => return false,
                            Err(TryRecvError::Disconnected) => {
                                tracing::error!(
                                    "keyboard tap disconnected while recording shortcut"
                                );
                                let _ = recorder.update(cx, |recorder, cx| {
                                    recorder.active = None;
                                    recorder.error = Some((
                                        target,
                                        "Keyboard listener stopped unexpectedly".into(),
                                    ));
                                    cx.notify();
                                });
                                return true;
                            }
                        }
                    };
                    finish(&recorder, target, result, cx)
                });
                if finished.unwrap_or(true) {
                    return;
                }
            }
        });
        self.active = Some(ActiveRecording {
            target,
            _task: task,
            paused,
        });
        self.error = None;
        cx.notify();
    }
}

/// Records a shortcut from the keyboard itself, so modifier-only shortcuts like Ctrl+Win work and
/// no app keybinding gets in the way.
fn hotkey_field(
    id: &'static str,
    target: HotkeyTarget,
    recorder: Entity<ShortcutRecorder>,
) -> SettingField<SharedString> {
    SettingField::render(move |_, _, cx| {
        let state = recorder.read(cx);
        let recording = state.is_recording(target);
        let has_captions_shortcut =
            target == HotkeyTarget::Captions && cx.global::<Config>().captions_keys.is_some();
        let content = match state.error_for(target) {
            Some(error) => Label::new(error.clone())
                .text_color(cx.theme().danger)
                .into_any_element(),
            None if recording => Label::new("Press the keys, then let go")
                .text_color(cx.theme().muted_foreground)
                .into_any_element(),
            None => {
                let config = cx.global::<Config>();
                let shortcut = match target {
                    HotkeyTarget::Hold => Some(&config.hold_keys),
                    HotkeyTarget::Toggle => Some(&config.toggle_keys),
                    HotkeyTarget::Captions => config.captions_keys.as_ref(),
                };
                match shortcut {
                    Some(shortcut) => h_flex()
                        .gap_1()
                        .children(shortcut.names().map(Kbd::label))
                        .into_any_element(),
                    None => Label::new("Off")
                        .text_color(cx.theme().muted_foreground)
                        .into_any_element(),
                }
            }
        };
        let recorder_for_record = recorder.clone();
        let button = Button::new(id)
            .child(content)
            .outline()
            .selected(recording)
            .tab_stop(false)
            .w_48()
            .on_click(move |_, window, cx| {
                recorder_for_record.update(cx, |recorder, cx| {
                    recorder.toggle(target, window, cx);
                });
            });
        h_flex().items_center().gap_2().child(button).when(
            has_captions_shortcut && !recording,
            |this| {
                let recorder = recorder.clone();
                this.child(
                    Button::new("clear-captions-hotkey")
                        .label("Clear")
                        .outline()
                        .tab_stop(false)
                        .on_click(move |_, _, cx| {
                            recorder.update(cx, ShortcutRecorder::cancel);
                            config::update(cx, |c| c.captions_keys = None);
                        }),
                )
            },
        )
    })
}

fn validate_shortcut(
    target: HotkeyTarget,
    shortcut: Shortcut,
    config: &Config,
) -> Result<Shortcut, hotkeys::Error> {
    let others: [Option<&Shortcut>; 2] = match target {
        HotkeyTarget::Hold => [Some(&config.toggle_keys), config.captions_keys.as_ref()],
        HotkeyTarget::Toggle => [Some(&config.hold_keys), config.captions_keys.as_ref()],
        HotkeyTarget::Captions => [Some(&config.hold_keys), Some(&config.toggle_keys)],
    };
    if others.into_iter().flatten().any(|other| *other == shortcut) {
        Err(hotkeys::Error::Duplicate(shortcut))
    } else {
        Ok(shortcut)
    }
}

/// Saves the recorded shortcut, or shows why it can't be one and keeps recording. Returns whether
/// the recording is over.
fn finish(
    recorder: &WeakEntity<ShortcutRecorder>,
    target: HotkeyTarget,
    result: Result<Option<Shortcut>, hotkeys::Error>,
    cx: &mut App,
) -> bool {
    let error = match result {
        Ok(Some(shortcut)) => match validate_shortcut(target, shortcut, cx.global::<Config>()) {
            Ok(shortcut) => {
                config::update(cx, |c| match target {
                    HotkeyTarget::Hold => c.hold_keys = shortcut,
                    HotkeyTarget::Toggle => c.toggle_keys = shortcut,
                    HotkeyTarget::Captions => c.captions_keys = Some(shortcut),
                });
                None
            }
            Err(err) => Some(err.to_string().into()),
        },
        Ok(None) => None,
        Err(err) => Some(err.to_string().into()),
    };
    let done = error.is_none();
    let updated = recorder.update(cx, |recorder, cx| {
        recorder.error = error.map(|msg| (target, msg));
        if done {
            recorder.active = None;
        }
        cx.notify();
    });
    done || updated.is_err()
}

/// Item for the searchable multi-select Languages combobox. `code == ""` represents Auto-detect.
#[derive(Clone, PartialEq, Eq)]
struct LanguageOption {
    code: SharedString,
    name: SharedString,
}

impl SearchableListItem for LanguageOption {
    type Value = SharedString;

    fn title(&self) -> SharedString {
        self.name.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.code
    }

    fn matches(&self, query: &str) -> bool {
        let q = query.to_lowercase();
        self.name.to_lowercase().contains(&q) || self.code.to_lowercase().contains(&q)
    }
}

struct LanguagesPickerState {
    combobox: Entity<ComboboxState<SearchableVec<LanguageOption>>>,
    last_synced: Vec<String>,
    _subscription: Subscription,
}

fn language_options(saved: &[String]) -> Vec<LanguageOption> {
    let mut items = Vec::with_capacity(1 + languages::ALL.len() + saved.len());
    items.push(LanguageOption {
        code: SharedString::new_static(""),
        name: SharedString::new_static("Auto-detect"),
    });
    for lang in languages::ALL {
        items.push(LanguageOption {
            code: SharedString::new_static(lang.code),
            name: SharedString::new_static(lang.name),
        });
    }
    // Keep any custom/legacy code (e.g. "en" from an older config) visible so it isn't dropped.
    for code in saved {
        if !code.is_empty() && languages::name(code).is_none() {
            items.push(LanguageOption {
                code: SharedString::from(code.clone()),
                name: SharedString::from(code.clone()),
            });
        }
    }
    items
}

fn selected_combobox_values(languages: &[String]) -> Vec<SharedString> {
    if languages.is_empty() {
        vec![SharedString::new_static("")]
    } else {
        languages.iter().cloned().map(SharedString::from).collect()
    }
}

/// Keeps `""` ("Auto-detect") mutually exclusive with concrete language codes: selecting any
/// language drops Auto-detect, and selecting Auto-detect (or unselecting the last language)
/// returns `[]`.
fn resolve_language_selection(previous: &[String], next: &[SharedString]) -> Vec<String> {
    let was_auto = previous.is_empty();
    let auto_selected = next.iter().any(|v| v.is_empty());
    if auto_selected && !was_auto {
        return Vec::new();
    }
    next.iter()
        .filter(|v| !v.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn languages_picker(
    size: gpui_kit::component::Size,
    disabled: bool,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Div {
    let saved = cx.global::<Config>().languages.clone();
    let state = window.use_keyed_state("speech-languages", cx, |window, cx| {
        let items = language_options(&saved);
        let initial_values = selected_combobox_values(&saved);
        let selected_indices: Vec<IndexPath> = initial_values
            .iter()
            .filter_map(|v| items.iter().position(|item| &item.code == v))
            .map(IndexPath::new)
            .collect();
        let combobox = cx.new(|cx| {
            ComboboxState::new(SearchableVec::new(items), selected_indices, window, cx)
                .multiple(true)
                .searchable(true)
        });
        let subscription = cx.subscribe_in(
            &combobox,
            window,
            |picker: &mut LanguagesPickerState, combobox, event, window, cx| {
                let ComboboxEvent::Change(next) = event else {
                    return;
                };
                let previous = cx.global::<Config>().languages.clone();
                let resolved = resolve_language_selection(&previous, next);
                let display_values = selected_combobox_values(&resolved);
                if display_values != *next {
                    combobox.update(cx, |cb, cx| {
                        cb.set_selected_values(&display_values, window, cx);
                    });
                }
                picker.last_synced.clone_from(&resolved);
                config::update(cx, |c| c.languages = resolved);
            },
        );
        LanguagesPickerState {
            combobox,
            last_synced: saved.clone(),
            _subscription: subscription,
        }
    });

    if state.read(cx).last_synced != saved {
        let values = selected_combobox_values(&saved);
        let combobox = state.read(cx).combobox.clone();
        combobox.update(cx, |cb, cx| cb.set_selected_values(&values, window, cx));
        state.update(cx, |s, _| s.last_synced = saved);
    }

    let combobox = state.read(cx).combobox.clone();
    div().w_full().child(
        Combobox::new(&combobox)
            .with_size(size)
            .disabled(disabled)
            .menu_max_h(px(260.))
            .search_placeholder("Search languages…")
            .highlight_matches(true),
    )
}

struct TranslatePickerState {
    combobox: Entity<ComboboxState<SearchableVec<LanguageOption>>>,
    last_synced: Option<String>,
    _subscription: Subscription,
}

fn translate_options(saved: Option<&str>) -> Vec<LanguageOption> {
    let mut items = Vec::with_capacity(1 + languages::TRANSLATE_TARGETS.len() + 1);
    items.push(LanguageOption {
        code: SharedString::new_static(""),
        name: SharedString::new_static("Off (original language)"),
    });
    for lang in languages::TRANSLATE_TARGETS {
        items.push(LanguageOption {
            code: SharedString::new_static(lang.code),
            name: SharedString::new_static(lang.name),
        });
    }
    if let Some(code) = saved
        && !code.is_empty()
        && languages::translate_name(code).is_none()
    {
        items.push(LanguageOption {
            code: SharedString::from(code.to_owned()),
            name: SharedString::from(code.to_owned()),
        });
    }
    items
}

fn translate_picker(
    size: gpui_kit::component::Size,
    disabled: bool,
    window: &mut Window,
    cx: &mut App,
) -> gpui_kit::Div {
    let saved = cx.global::<Config>().captions_translate_to.clone();
    let state = window.use_keyed_state("captions-translate-to", cx, |window, cx| {
        let items = translate_options(saved.as_deref());
        let initial_code = saved.as_deref().unwrap_or("");
        let selected = items
            .iter()
            .position(|item| item.code.as_ref() == initial_code)
            .map(|idx| vec![IndexPath::new(idx)])
            .unwrap_or_default();
        let combobox = cx.new(|cx| {
            ComboboxState::new(SearchableVec::new(items), selected, window, cx).searchable(true)
        });
        let subscription = cx.subscribe_in(
            &combobox,
            window,
            |picker: &mut TranslatePickerState, _, event, _, cx| {
                let ComboboxEvent::Change(next) = event else {
                    return;
                };
                let resolved = next
                    .first()
                    .filter(|v| !v.is_empty())
                    .map(ToString::to_string);
                picker.last_synced.clone_from(&resolved);
                config::update(cx, |c| c.captions_translate_to = resolved);
            },
        );
        TranslatePickerState {
            combobox,
            last_synced: saved.clone(),
            _subscription: subscription,
        }
    });

    if state.read(cx).last_synced != saved {
        let value = SharedString::from(saved.clone().unwrap_or_default());
        let combobox = state.read(cx).combobox.clone();
        combobox.update(cx, |cb, cx| cb.set_selected_values(&[value], window, cx));
        state.update(cx, |s, _| s.last_synced = saved);
    }

    let combobox = state.read(cx).combobox.clone();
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

#[cfg(test)]
mod tests {
    use gpui_kit::SharedString;
    use keytap::Key;

    use super::{
        HotkeyTarget, language_options, resolve_language_selection, should_reset_captions_ack,
        should_reset_free_tier, validate_shortcut,
    };
    use crate::config::Config;
    use crate::hotkeys::{self, Shortcut};

    #[test]
    fn auto_detect_is_mutually_exclusive_with_concrete_languages() {
        let s = |v: &'static str| SharedString::new_static(v);
        // Picking a language while Auto-detect is active drops Auto-detect.
        assert_eq!(
            resolve_language_selection(&[], &[s(""), s("bn-BD")]),
            ["bn-BD"]
        );
        // Picking a second language keeps both.
        assert_eq!(
            resolve_language_selection(&["bn-BD".into()], &[s("bn-BD"), s("en-US")]),
            ["bn-BD", "en-US"]
        );
        // Clicking Auto-detect while concrete languages are active clears all others.
        assert_eq!(
            resolve_language_selection(
                &["bn-BD".into(), "en-US".into()],
                &[s("bn-BD"), s("en-US"), s("")]
            ),
            Vec::<String>::new()
        );
        // Unselecting the last language returns to Auto-detect (`[]`), never `[""]`.
        assert_eq!(
            resolve_language_selection(&["bn-BD".into()], &[]),
            Vec::<String>::new()
        );
        assert_eq!(resolve_language_selection(&[], &[]), Vec::<String>::new());
    }

    #[test]
    fn unknown_legacy_language_codes_stay_visible_in_options() {
        let options = language_options(&["en".into(), "bn-BD".into()]);
        assert_eq!(options[0].code, "");
        assert_eq!(options[0].name, "Auto-detect");
        assert!(options.iter().any(|o| o.code == "en"));
        // Known catalog codes aren't duplicated.
        assert_eq!(options.iter().filter(|o| o.code == "bn-BD").count(), 1);
    }

    #[test]
    fn duplicate_shortcut_is_rejected_across_all_three_fields() {
        let mut config = Config::default();
        let captions = Shortcut::new([Key::ControlLeft, Key::AltLeft, Key::K]).expect("valid");
        config.captions_keys = Some(captions.clone());

        let hold_err = validate_shortcut(HotkeyTarget::Hold, config.toggle_keys.clone(), &config)
            .expect_err("hold matching toggle should fail");
        assert!(matches!(hold_err, hotkeys::Error::Duplicate(_)));

        let hold_cap_err = validate_shortcut(HotkeyTarget::Hold, captions.clone(), &config)
            .expect_err("hold matching captions should fail");
        assert!(matches!(hold_cap_err, hotkeys::Error::Duplicate(_)));

        let toggle_err = validate_shortcut(HotkeyTarget::Toggle, config.hold_keys.clone(), &config)
            .expect_err("toggle matching hold should fail");
        assert!(matches!(toggle_err, hotkeys::Error::Duplicate(_)));

        let cap_err = validate_shortcut(HotkeyTarget::Captions, config.hold_keys.clone(), &config)
            .expect_err("captions matching hold should fail");
        assert!(matches!(cap_err, hotkeys::Error::Duplicate(_)));

        // Clearing captions lets hold/toggle reuse that chord.
        config.captions_keys = None;
        assert!(validate_shortcut(HotkeyTarget::Hold, captions, &config).is_ok());

        let distinct = Shortcut::new([Key::F9]).expect("F9 is valid");
        assert!(validate_shortcut(HotkeyTarget::Hold, distinct, &config).is_ok());
    }

    #[test]
    fn free_tier_and_captions_ack_reset_when_committing_new_non_empty_key() {
        assert!(should_reset_free_tier("", "AIzaNew", false));
        assert!(should_reset_free_tier("AIzaOld", "AIzaNew", false));
        assert!(!should_reset_free_tier("AIzaOld", "AIzaOld", false));
        assert!(!should_reset_free_tier("AIzaOld", "", false));
        assert!(!should_reset_free_tier("", "AIzaNew", true));

        assert!(should_reset_captions_ack("", "AIzaNew"));
        assert!(should_reset_captions_ack("AIzaOld", "AIzaNew"));
        assert!(!should_reset_captions_ack("AIzaOld", "AIzaOld"));
        assert!(!should_reset_captions_ack("AIzaOld", ""));
    }
}
