mod key_saver;
mod pickers;
mod shortcuts;

pub(super) use key_saver::{KeySaver, api_key_input};
pub(super) use shortcuts::ShortcutRecorder;

use std::io;
use std::path::PathBuf;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::Button;
use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::label::Label;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::setting::{
    RenderOptions, SettingGroup, SettingItem, SettingPage, Settings, SettingsState,
};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Axis, Entity, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, StyleRefinement, Styled as _, WeakEntity, Window, div, px,
    transparent_black,
};

use super::MainView;
use super::theme::{accent_swatches, sync_theme};
use crate::autostart;
use crate::choice::Choice;
use crate::config::{
    self, CaptionsMaxDuration, Config, DarkPalette, Formatting, LIVE_CAPTIONS_SUPPORTED, Overlay,
    SilenceTimeout, ThemePreference,
};
use crate::history::{self, History, Retention, SaveAudio};
use crate::logging;
use crate::provider::{self, Model};
use key_saver::set_provider;
use pickers::{
    formatting_rules_input, languages_picker, select, select_choices, translate_picker,
    vocabulary_input,
};
use shortcuts::{HotkeyTarget, hotkey_field};

pub(super) struct Props {
    pub(super) view: WeakEntity<MainView>,
    pub(super) microphones: Vec<(SharedString, SharedString)>,
    pub(super) output_devices: Option<Vec<(SharedString, SharedString)>>,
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

/// A page's title, without the rule under it.
fn page_header() -> StyleRefinement {
    StyleRefinement::default()
        .px_8()
        .pt_6()
        .pb_1()
        .border_color(transparent_black())
}

/// A flex-safe setting row with an optional `?` hover tooltip and optional inline note.
/// Using `SettingItem::render` directly avoids `gpui-kit`'s stock `max_w_3_5()` label column
/// (which lacks `min_w_0()` and overflows cards when paired with fixed-width dropdowns at 760 px).
fn setting_row<E: IntoElement + 'static>(
    title: &'static str,
    tip: Option<(&'static str, SharedString)>,
    note: Option<SharedString>,
    layout: Axis,
    control: impl Fn(&RenderOptions, &mut Window, &mut App) -> E + 'static,
) -> SettingItem {
    SettingItem::render(move |options, window, cx| {
        let title_row = h_flex()
            .min_w_0()
            .items_center()
            .gap_1p5()
            .child(Label::new(title).text_sm().min_w_0().truncate())
            .when_some(tip.clone(), |this, (id, text)| {
                this.child(help_tip(id, text, cx))
            });
        let label = v_flex()
            .gap_0p5()
            .child(title_row)
            .when_some(note.clone(), |this, note| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(note),
                )
            });
        let control = control(options, window, cx);
        if layout == Axis::Vertical {
            v_flex()
                .w_full()
                .gap_2()
                .child(label.w_full())
                .child(div().w_full().child(control))
        } else {
            h_flex()
                .w_full()
                .justify_between()
                .items_center()
                .gap_3()
                .child(label.flex_1().min_w_0())
                .child(div().flex_none().child(control))
        }
    })
}

fn help_tip(id: &'static str, tip: SharedString, cx: &App) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .flex_none()
        .text_color(cx.theme().muted_foreground)
        .hover(|this| this.text_color(cx.theme().foreground))
        .tooltip(move |window, cx| {
            Tooltip::new(tip.clone())
                .max_w(px(280.))
                .py_1()
                .px_2p5()
                .build(window, cx)
        })
        .child(Icon::new(Lucide::CircleQuestionMark).small())
}

fn switch_control(
    id: &'static str,
    label: &'static str,
    read: impl Fn(&App) -> bool + 'static,
    write: impl Fn(bool, &mut App) + Clone + 'static,
) -> impl Fn(&RenderOptions, &mut Window, &mut App) -> Switch + 'static {
    move |options, _, cx| {
        let write = write.clone();
        Switch::new(id)
            .accessibility_label(label)
            .checked(read(cx))
            .disabled(options.is_disabled())
            .with_size(options.size())
            .on_click(move |&on, _, cx| write(on, cx))
    }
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

fn captions_output_options(
    config: &Config,
    output_devices: Option<Vec<(SharedString, SharedString)>>,
) -> Vec<(SharedString, SharedString)> {
    let loaded = output_devices.is_some();
    let mut options = output_devices
        .unwrap_or_else(|| vec![(SharedString::default(), "Follow system default".into())]);
    if !config.captions_output_device.is_empty()
        && !options
            .iter()
            .any(|(id, _)| id.as_ref() == config.captions_output_device.as_str())
    {
        let base = if config.captions_output_device_name.trim().is_empty() {
            "Selected output device"
        } else {
            config.captions_output_device_name.trim()
        };
        let label = if loaded {
            format!("{base} (disconnected)").into()
        } else {
            base.to_owned().into()
        };
        options.push((config.captions_output_device.clone().into(), label));
    }
    options
}

fn model_choices(models: &[Model]) -> Vec<Choice> {
    models
        .iter()
        .map(|m| Choice {
            value: m.id.into(),
            label: m.name.into(),
            detail: m.free_limit.map(Into::into),
        })
        .collect()
}

fn captions_page(
    config: &Config,
    output_devices: Option<Vec<(SharedString, SharedString)>>,
    unavailable: Option<SharedString>,
    view: WeakEntity<MainView>,
) -> SettingPage {
    let translating = config.captions_translate_to.is_some();
    let provider = config.provider();
    let translate_models = model_choices(provider.translate_models());
    let translate_note = provider
        .translate_model(&config.translate_model)
        .and_then(Model::note)
        .map(SharedString::from);
    let output_devices = captions_output_options(config, output_devices);
    let mut main_items = Vec::new();
    if let Some(reason) = unavailable {
        main_items.push(SettingItem::render(move |_, _, _| {
            Alert::warning("captions-backend-unavailable", reason.clone())
                .title("System audio capture unavailable")
        }));
    }
    main_items.extend([
        setting_row(
            "Audio output",
            Some((
                "tip-captions-output",
                "Follow the system default playback device, or pin a specific output.".into(),
            )),
            None,
            Axis::Horizontal,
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
        ),
        setting_row(
            "Translate to",
            Some((
                "tip-translate-to",
                "Keep Off to caption in the spoken language, or pick a target language for live \
                 translation."
                    .into(),
            )),
            None,
            Axis::Horizontal,
            |options, window, cx| {
                translate_picker(options.size(), options.is_disabled(), window, cx)
            },
        ),
        setting_row(
            "Translation model",
            None,
            translate_note,
            Axis::Horizontal,
            select_choices(
                "select-translate-models",
                translate_models,
                Some(px(360.)),
                false,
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
        .disabled(!translating),
    ]);
    SettingPage::new("Captions")
        .icon(Icon::new(Lucide::Captions))
        .group(SettingGroup::new().items(main_items))
        .group(heading("Session limits", None))
        .group(captions_limits_group())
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
        setting_row(
            "Max session duration",
            Some((
                "tip-max-duration",
                "Automatically stops live captions after this duration.".into(),
            )),
            None,
            Axis::Horizontal,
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
        ),
        setting_row(
            "Silence timeout",
            Some((
                "tip-silence-timeout",
                "Automatically stops live captions after continuous silence.".into(),
            )),
            None,
            Axis::Horizontal,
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
        ),
    ])
}

fn speech_page(config: &Config, key_saver: Entity<KeySaver>) -> SettingPage {
    let provider = config.provider();
    let providers = provider::ALL
        .iter()
        .map(|p| (p.id().into(), p.name().into()))
        .collect();
    let models = model_choices(provider.models());
    let provider_saver = key_saver.clone();
    let model_note = provider.model(&config.model).note().map(SharedString::from);
    let service = [
        setting_row(
            "Provider",
            None,
            None,
            Axis::Horizontal,
            select(
                "select-providers",
                providers,
                |cx| cx.global::<Config>().provider.clone().into(),
                move |value, cx| set_provider(&value, &provider_saver, cx),
            ),
        ),
        setting_row(
            "Model",
            None,
            model_note,
            Axis::Horizontal,
            select_choices(
                "select-models",
                models,
                Some(px(360.)),
                false,
                |cx| {
                    let config = cx.global::<Config>();
                    config.provider().model(&config.model).id.into()
                },
                |value, cx| config::update(cx, |c| c.model = value.into()),
            ),
        ),
        setting_row(
            "API key",
            None,
            Some(format!("{} Stored in the OS credential store.", provider.key_hint()).into()),
            Axis::Vertical,
            move |_, window, cx| api_key_input(&key_saver, window, cx),
        ),
    ];
    SettingPage::new("Speech")
        .icon(Icon::new(Lucide::AudioLines))
        .group(heading("Service", None))
        .group(SettingGroup::new().items(service))
        .group(heading("Recognition", None))
        .group(recognition_group(config))
}

fn recognition_group(config: &Config) -> SettingGroup {
    let formatting: Vec<(SharedString, SharedString)> = Formatting::ALL
        .iter()
        .map(|f| (f.label().into(), f.label().into()))
        .collect();
    let mut items = vec![setting_row(
        "Smart Correction",
        Some((
            "tip-smart-formatting",
            "Auto uses built-in cleanup. Custom corrects verbatim speech with your own rules."
                .into(),
        )),
        None,
        Axis::Horizontal,
        select(
            "select-formatting",
            formatting,
            |cx| cx.global::<Config>().formatting.label().into(),
            |value, cx| {
                if let Some(&next) = Formatting::ALL.iter().find(|f| value == f.label()) {
                    config::update(cx, |c| c.set_formatting(next));
                }
            },
        ),
    )];
    if config.formatting == Formatting::Custom {
        let rules_tip = match config.provider().format_model_for(&config.model) {
            Some(formatter) => match formatter.free_limit {
                Some(limit) => format!(
                    "Runs a separate {} pass after verbatim transcription (free tier: {limit}; \
                     falls back to verbatim if limited). Does not affect Auto.",
                    formatter.name
                ),
                None => format!(
                    "Runs a separate {} pass after verbatim transcription (falls back to verbatim \
                     if unavailable). Does not affect Auto.",
                    formatter.name
                ),
            },
            None => "Applied directly by the selected model. Does not affect Auto.".into(),
        };
        items.push(setting_row(
            "Custom rules",
            Some(("tip-formatting-rules", rules_tip.into())),
            None,
            Axis::Vertical,
            formatting_rules_input,
        ));
    }
    items.extend([
        setting_row(
            "Dictation languages",
            Some((
                "tip-dictation-languages",
                "Auto-detect supports 85+ languages, including mixed speech. Pick specific \
                 languages only to bias dictation."
                    .into(),
            )),
            None,
            Axis::Vertical,
            |options, window, cx| {
                languages_picker(options.size(), options.is_disabled(), window, cx)
            },
        ),
        setting_row(
            "Custom vocabulary",
            Some((
                "tip-custom-vocabulary",
                "Comma-separated names, acronyms, and terms to recognize.".into(),
            )),
            None,
            Axis::Vertical,
            vocabulary_input,
        ),
    ]);
    SettingGroup::new().items(items)
}

fn input_page(
    recorder: Entity<ShortcutRecorder>,
    microphones: Vec<(SharedString, SharedString)>,
) -> SettingPage {
    let mut shortcuts = vec![
        setting_row(
            "Push to talk",
            Some((
                "tip-push-to-talk",
                "Hold to dictate, release to paste at your cursor.".into(),
            )),
            None,
            Axis::Horizontal,
            hotkey_field("hold-hotkey", HotkeyTarget::Hold, recorder.clone()),
        ),
        setting_row(
            "Toggle dictation",
            Some((
                "tip-toggle-dictation",
                "Press once to start dictating, press again to stop. Esc cancels.".into(),
            )),
            None,
            Axis::Horizontal,
            hotkey_field("toggle-hotkey", HotkeyTarget::Toggle, recorder.clone()),
        ),
    ];
    if LIVE_CAPTIONS_SUPPORTED {
        shortcuts.push(setting_row(
            "Toggle live captions",
            None,
            None,
            Axis::Horizontal,
            hotkey_field("captions-hotkey", HotkeyTarget::Captions, recorder),
        ));
    }
    SettingPage::new("Input")
        .icon(Icon::new(Lucide::Keyboard))
        .group(heading(
            "Shortcuts",
            Some(
                "Click a field and press your keys. Modifier-only shortcuts like Ctrl+Win are \
                 supported.",
            ),
        ))
        .group(SettingGroup::new().items(shortcuts))
        .group(SettingGroup::new().item(setting_row(
            "Microphone",
            None,
            None,
            Axis::Horizontal,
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
    let overlay_tip = if config.provider().model(&config.model).live {
        "Shows a floating pill at the bottom of the screen while dictating. Errors always appear."
    } else {
        "Shows a floating pill at the bottom of the screen while dictating. Live text requires a \
         live model; batch models show status only. Errors always appear."
    };
    let mut items = vec![setting_row(
        START_WITH_OS,
        None,
        None,
        Axis::Horizontal,
        move |options, _, _| {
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
                            Notification::error(format!("Can't change start-up setting: {err}")),
                            cx,
                        );
                    }
                    let _ = view.update(cx, MainView::refresh_autostart);
                })
        },
    )];
    items.extend(appearance_rows());
    items.push(setting_row(
        "Dictation overlay",
        Some(("tip-dictation-overlay", overlay_tip.into())),
        None,
        Axis::Horizontal,
        select(
            "select-overlay",
            overlay,
            |cx| cx.global::<Config>().overlay.label().into(),
            |value, cx| {
                if let Some(&overlay) = Overlay::ALL.iter().find(|o| value == o.label()) {
                    config::update(cx, |c| c.overlay = overlay);
                }
            },
        ),
    ));
    SettingPage::new("General")
        .icon(Icon::new(Lucide::SlidersHorizontal))
        .group(SettingGroup::new().items(items))
        .group(heading("Diagnostics", None))
        .group(diagnostics_group())
}

fn appearance_rows() -> [SettingItem; 3] {
    let themes = ThemePreference::ALL
        .iter()
        .map(|t| (t.label().into(), t.label().into()))
        .collect();
    let palettes = DarkPalette::ALL
        .iter()
        .map(|p| (p.label().into(), p.label().into()))
        .collect();
    [
        setting_row(
            "Theme",
            None,
            None,
            Axis::Horizontal,
            select(
                "select-theme",
                themes,
                |cx| cx.global::<Config>().theme.label().into(),
                |value, cx| {
                    if let Some(&theme) = ThemePreference::ALL.iter().find(|t| value == t.label()) {
                        config::update(cx, |c| c.theme = theme);
                        sync_theme(None, cx);
                    }
                },
            ),
        ),
        setting_row(
            "Dark palette",
            None,
            None,
            Axis::Horizontal,
            select(
                "select-dark-palette",
                palettes,
                |cx| cx.global::<Config>().dark_palette.label().into(),
                |value, cx| {
                    if let Some(&palette) = DarkPalette::ALL.iter().find(|p| value == p.label()) {
                        config::update(cx, |c| c.dark_palette = palette);
                        sync_theme(None, cx);
                    }
                },
            ),
        ),
        setting_row("Accent color", None, None, Axis::Horizontal, |_, _, cx| {
            accent_swatches("settings-accent", cx)
        }),
    ]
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
        setting_row(
            "Save history",
            Some((
                "tip-save-history",
                "Stores dictation and live caption transcripts locally on this device.".into(),
            )),
            None,
            Axis::Horizontal,
            switch_control(
                "switch-save-history",
                "Save history",
                |cx| cx.global::<Config>().keep_history,
                |on, cx| config::update(cx, |c| c.keep_history = on),
            ),
        ),
        setting_row(
            "Save audio recordings",
            Some((
                "tip-save-recordings",
                "Keeps dictation audio as WAV files so failed or past entries can be \
                 re-transcribed."
                    .into(),
            )),
            None,
            Axis::Horizontal,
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
        .disabled(!keep_history),
        setting_row(
            "Retention",
            Some((
                "tip-retention",
                "Automatically deletes history entries and recordings older than this.".into(),
            )),
            None,
            Axis::Horizontal,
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
        .disabled(!keep_history),
        setting_row("Storage folder", None, None, Axis::Horizontal, |_, _, _| {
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
        setting_row(
            "Clear history",
            Some((
                "tip-clear-history",
                "Deletes all saved transcripts and recordings. Usage totals are kept.".into(),
            )),
            None,
            Axis::Horizontal,
            |_, _, cx| {
                Button::new("clear-history-setting")
                    .icon(Icon::new(Lucide::Trash))
                    .label("Clear all")
                    .outline()
                    .disabled(cx.global::<History>().is_empty())
                    .on_click(|_, window, cx| super::history::confirm_clear(window, cx))
            },
        ),
    ];
    SettingPage::new("History")
        .icon(Icon::new(Lucide::Clock))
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
        setting_row(
            "Debug logging",
            Some((
                "tip-debug-logging",
                "Writes extra diagnostic detail to log files. Never logs API keys, audio, or \
                 transcripts."
                    .into(),
            )),
            None,
            Axis::Horizontal,
            switch_control(
                "switch-debug-logging",
                "Debug logging",
                |cx| cx.global::<Config>().debug_logging,
                |on, cx| {
                    config::update(cx, |c| c.debug_logging = on);
                    logging::set_debug(on);
                    tracing::debug!(enabled = on, "debug logging toggled");
                },
            ),
        )
        .disabled(!logs_ok),
        setting_row(
            "Log files",
            None,
            None,
            Axis::Horizontal,
            |options, _, _| {
                Button::new("open-logs-folder")
                    .icon(IconName::FolderOpen)
                    .label("Open folder")
                    .outline()
                    .disabled(options.is_disabled())
                    .on_click(|_, window, cx| open_folder("log", logging::ensure_dir(), window, cx))
            },
        )
        .disabled(!logs_ok),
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
const START_WITH_OS: &str = "Start at login";
