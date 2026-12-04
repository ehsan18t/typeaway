use std::collections::HashMap;
use std::time::Duration;

use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::alert::Alert;
use gpui_kit::component::button::Button;
use gpui_kit::component::group_box::GroupBoxVariant;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::label::Label;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::setting::{
    SettingField, SettingGroup, SettingItem, SettingPage, Settings, SettingsState,
};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _,
    WindowExt as _, h_flex,
};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Axis, Context, Entity, IntoElement, ParentElement as _,
    SharedString, Styled as _, Task, WeakEntity, Window, px,
};
use keytap::{EventKind, Key, Tap, TryRecvError};

use super::MainView;
use crate::app::{Event, Events};
use crate::autostart;
use crate::config::{self, Config, Overlay};
use crate::history::{self, History, Retention, SaveAudio};
use crate::hotkeys::{self, Recording, Shortcut};
use crate::keys::{self, ApiKey};
use crate::logging;
use crate::provider::{self, Provider};

/// Google's terms (effective 2026-03-23) let it use unpaid-tier content to improve its products.
const FREE_TIER_NOTICE: &str = "Google may use what you dictate to improve its products. Turn off \"Free tier key\" if billing is enabled on the key's project.";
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

/// The Settings screen: its own sidebar of pages.
pub(super) fn render(state: &Entity<SettingsState>, props: Props, cx: &App) -> impl IntoElement {
    let config = cx.global::<Config>();
    // Keep this order in step with `SettingsPage`.
    Settings::new("settings")
        .state(state)
        .sidebar_width(px(220.))
        .with_group_variant(GroupBoxVariant::Outline)
        .pages([
            general_page(config, props.autostart, props.view),
            service_page(config.provider(), config.free_tier, props.key_saver),
            dictation_page(),
            microphone_page(props.microphones),
            shortcuts_page(props.recorder),
            history_page(config.keep_history),
        ])
}

fn service_page(
    provider: &dyn Provider,
    free_tier: bool,
    key_saver: Entity<KeySaver>,
) -> SettingPage {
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
    let provider_saver = key_saver.clone();
    items.extend([
        SettingItem::new(
            "Provider",
            SettingField::dropdown(
                providers,
                |cx| cx.global::<Config>().provider.clone().into(),
                move |value, cx| set_provider(&value, &provider_saver, cx),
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

fn shortcuts_page(recorder: Entity<ShortcutRecorder>) -> SettingPage {
    SettingPage::new("Shortcuts")
        .icon(Icon::new(Lucide::Keyboard))
        .description("Click a shortcut, press the new keys, then let go. Modifier-only shortcuts like Ctrl+Win work.")
        .group(
            SettingGroup::new().items([
                SettingItem::new(
                    "Hold to talk",
                    hotkey_field("hold-hotkey", HotkeyTarget::Hold, recorder.clone()),
                )
                .description(
                    "Dictate while the keys are held.",
                ),
                SettingItem::new(
                    "Toggle dictation",
                    hotkey_field("toggle-hotkey", HotkeyTarget::Toggle, recorder),
                )
                .description("Press once to start, again to stop. Esc cancels."),
            ]),
        )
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
                .disabled(!keep_history)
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
                                        Notification::error(format!(
                                            "Can't open history folder: {err}"
                                        )),
                                        cx,
                                    );
                                    return;
                                }
                                let dir = history.dir().to_owned();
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

fn general_page(config: &Config, autostart: bool, view: WeakEntity<MainView>) -> SettingPage {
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
            ]),
        )
        .group(diagnostics_group())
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
        let reset_free_tier =
            should_reset_free_tier(previous, &pending.value, cx.global::<Config>().free_tier)
                && cx.global::<Config>().provider == pending.provider_id;
        self.committed.insert(pending.provider_id, pending.value);
        if reset_free_tier {
            config::update(cx, |c| c.free_tier = true);
        }
    }
}

fn should_reset_free_tier(previous: &str, new_trimmed: &str, free_tier: bool) -> bool {
    !free_tier && !new_trimmed.is_empty() && new_trimmed != previous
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
fn api_key_input(key_saver: &Entity<KeySaver>, window: &mut Window, cx: &mut App) -> Input {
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
                    HotkeyTarget::Hold => &config.hold_keys,
                    HotkeyTarget::Toggle => &config.toggle_keys,
                };
                h_flex()
                    .gap_1()
                    .children(shortcut.names().map(Kbd::label))
                    .into_any_element()
            }
        };
        let recorder = recorder.clone();
        Button::new(id)
            .child(content)
            .outline()
            .selected(recording)
            .tab_stop(false)
            .w_48()
            .on_click(move |_, window, cx| {
                recorder.update(cx, |recorder, cx| recorder.toggle(target, window, cx));
            })
    })
}

fn validate_shortcut(
    target: HotkeyTarget,
    shortcut: Shortcut,
    config: &Config,
) -> Result<Shortcut, hotkeys::Error> {
    let other = match target {
        HotkeyTarget::Hold => &config.toggle_keys,
        HotkeyTarget::Toggle => &config.hold_keys,
    };
    if shortcut == *other {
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

#[cfg(test)]
mod tests {
    use keytap::Key;

    use super::{HotkeyTarget, should_reset_free_tier, validate_shortcut};
    use crate::config::Config;
    use crate::hotkeys::{self, Shortcut};

    #[test]
    fn duplicate_shortcut_is_rejected_for_both_fields() {
        let config = Config::default();
        let hold_err = validate_shortcut(HotkeyTarget::Hold, config.toggle_keys.clone(), &config)
            .expect_err("hold matching toggle should fail");
        assert!(matches!(hold_err, hotkeys::Error::Duplicate(_)));

        let toggle_err = validate_shortcut(HotkeyTarget::Toggle, config.hold_keys.clone(), &config)
            .expect_err("toggle matching hold should fail");
        assert!(matches!(toggle_err, hotkeys::Error::Duplicate(_)));

        let distinct = Shortcut::new([Key::F9]).expect("F9 is valid");
        assert!(validate_shortcut(HotkeyTarget::Hold, distinct, &config).is_ok());
    }

    #[test]
    fn free_tier_resets_only_when_committing_new_non_empty_key() {
        assert!(should_reset_free_tier("", "AIzaNew", false));
        assert!(should_reset_free_tier("AIzaOld", "AIzaNew", false));
        assert!(!should_reset_free_tier("AIzaOld", "AIzaOld", false));
        assert!(!should_reset_free_tier("AIzaOld", "", false));
        assert!(!should_reset_free_tier("", "AIzaNew", true));
    }
}
