mod key_saver;
mod pickers;
mod shortcuts;

pub(super) use key_saver::{KeySaver, api_key_input};
pub(super) use shortcuts::ShortcutRecorder;

use std::io;
use std::path::PathBuf;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::setting::{
    SettingField, SettingGroup, SettingItem, SettingPage, Settings, SettingsState,
};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Axis, Entity, ParentElement as _, SharedString, StyleRefinement, Styled as _, WeakEntity,
    Window, div, px, transparent_black,
};

use super::MainView;
use crate::app::{Event, Events};
use crate::autostart;
use crate::config::{
    self, CaptionsMaxDuration, Config, LIVE_CAPTIONS_SUPPORTED, Overlay, SilenceTimeout,
};
use crate::history::{self, History, Retention, SaveAudio};
use crate::logging;
use crate::provider;
use key_saver::set_provider;
use pickers::{languages_picker, select, translate_picker};
use shortcuts::{HotkeyTarget, hotkey_field};

/// Google's terms (effective 2026-03-23) let it use unpaid-tier content to improve its products.
const FREE_TIER_NOTICE: &str = "Google may use what you dictate to improve its products. Turn \
                                this off if billing is enabled on the key's Google Cloud project.";
const CAPTIONS_FREE_TIER_WARNING: &str = "Live captions stream all system audio — including other people's voices — to Google. On a \
     free-tier key, Google may use that audio to improve its products. Turn off Free tier key \
     under Speech if billing is enabled on this key.";

pub(super) struct Props {
    pub(super) view: WeakEntity<MainView>,
    pub(super) microphones: Vec<(SharedString, SharedString)>,
    pub(super) output_devices: Vec<(SharedString, SharedString)>,
    pub(super) captions_unavailable: Option<SharedString>,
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
        general_page(config, props.autostart, props.view.clone()),
        speech_page(config, props.key_saver),
    ];
    if LIVE_CAPTIONS_SUPPORTED {
        pages.push(captions_page(
            config,
            props.output_devices,
            props.captions_unavailable,
            props.view,
        ));
    }
    pages.push(input_page(props.recorder, props.microphones));
    pages.push(history_page(config.keep_history));
    pages
}

fn captions_page(
    config: &Config,
    mut output_devices: Vec<(SharedString, SharedString)>,
    unavailable: Option<SharedString>,
    view: WeakEntity<MainView>,
) -> SettingPage {
    let translating = config.captions_translate_to.is_some();
    let translate_models: Vec<(SharedString, SharedString)> = config
        .provider()
        .translate_models()
        .iter()
        .map(|m| (m.id.into(), m.name.into()))
        .collect();
    if !config.captions_output_device.is_empty()
        && !output_devices
            .iter()
            .any(|(id, _)| id.as_ref() == config.captions_output_device.as_str())
    {
        let label = if config.captions_output_device_name.trim().is_empty() {
            "Selected output device (disconnected)".into()
        } else {
            format!(
                "{} (disconnected)",
                config.captions_output_device_name.trim()
            )
            .into()
        };
        output_devices.push((config.captions_output_device.clone().into(), label));
    }
    let mut main_items = Vec::new();
    if let Some(reason) = unavailable {
        main_items.push(SettingItem::render(move |_, _, _| {
            Alert::warning("captions-backend-unavailable", reason.clone())
                .title("System audio capture unavailable")
        }));
    }
    if config.free_tier {
        main_items.push(captions_free_tier_item(
            !config.captions_free_tier_acknowledged,
        ));
    }
    main_items.extend([
        SettingItem::new(
            "Audio output",
            select(
                "select-captions-output",
                output_devices,
                |cx| cx.global::<Config>().captions_output_device.clone().into(),
                move |value, cx| {
                    // Read the live device list from `MainView` rather than a first-render
                    // snapshot so devices plugged in after Settings opened get their real name.
                    let live_name = view
                        .read_with(cx, |main, _| {
                            main.output_device_name(value.as_ref()).map(str::to_owned)
                        })
                        .ok()
                        .flatten();
                    config::update(cx, |c| {
                        let changed = c.captions_output_device != value.as_ref();
                        c.captions_output_device = value.to_string();
                        if c.captions_output_device.is_empty() {
                            c.captions_output_device_name.clear();
                        } else if let Some(name) = live_name {
                            c.captions_output_device_name = name;
                        } else if changed {
                            c.captions_output_device_name.clear();
                        }
                    });
                },
            ),
        )
        .description(
            "Follow your default playback device, or pin a specific output for live captions.",
        ),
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
            select(
                "select-translate-models",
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
            select(
                "select-durations",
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
            select(
                "select-silences",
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
        select(
            "select-models",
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
            select(
                "select-providers",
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
                    "Auto-detect handles 85+ languages, including mixed speech. Pick specific \
                     languages only to bias dictation toward them.",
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
            select(
                "select-microphones",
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
        "A small pill at the bottom of your screen. Your words need a live model; this one shows just the status."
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
                    select(
                        "select-overlay",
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
            select(
                "select-save-audio",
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
            select(
                "select-retention",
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
                        let dir = history.ensure_dir().map(|()| history.dir().to_owned());
                        open_folder("history", dir, window, cx);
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
                    .on_click(|_, window, cx| open_folder("log", logging::ensure_dir(), window, cx))
            }),
        )
        .disabled(!logs_ok)
        .description("Where diagnostic logs are stored."),
    ]);
    SettingGroup::new().items(items)
}

fn open_folder(label: &str, dir: io::Result<PathBuf>, window: &mut Window, cx: &mut App) {
    match dir {
        Ok(dir) => cx.open_with_system(&dir),
        Err(err) => {
            tracing::warn!(folder = label, error = %err, "opening folder failed");
            window.push_notification(
                Notification::error(format!("Can't open {label} folder: {err}")),
                cx,
            );
        }
    }
}

#[cfg(windows)]
const START_WITH_OS: &str = "Start with Windows";
#[cfg(not(windows))]
const START_WITH_OS: &str = "Start when you sign in";
