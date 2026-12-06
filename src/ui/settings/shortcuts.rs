use std::time::Duration;

use gpui_kit::component::button::Button;
use gpui_kit::component::kbd::Kbd;
use gpui_kit::component::label::Label;
use gpui_kit::component::setting::RenderOptions;
use gpui_kit::component::{ActiveTheme as _, Selectable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, Entity, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Styled as _, Task, WeakEntity, Window, div,
};
use keytap::{EventKind, Key, Tap, TryRecvError};

use crate::app::{Event, Events};
use crate::config::{self, Config};
use crate::hotkeys::{self, Recording, Shortcut};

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
pub(super) enum HotkeyTarget {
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
pub(in crate::ui) struct ShortcutRecorder {
    active: Option<ActiveRecording>,
    error: Option<(HotkeyTarget, SharedString)>,
}

impl ShortcutRecorder {
    pub(in crate::ui) fn cancel(&mut self, cx: &mut Context<Self>) {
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
pub(super) fn hotkey_field(
    id: &'static str,
    target: HotkeyTarget,
    recorder: Entity<ShortcutRecorder>,
) -> impl Fn(&RenderOptions, &mut Window, &mut App) -> gpui_kit::Div + 'static {
    move |_, _, cx| {
        let state = recorder.read(cx);
        let recording = state.is_recording(target);
        let error = state.error_for(target).cloned();
        let has_captions_shortcut =
            target == HotkeyTarget::Captions && cx.global::<Config>().captions_keys.is_some();
        let content = if recording {
            Label::new("Press the keys, then let go")
                .text_color(cx.theme().muted_foreground)
                .into_any_element()
        } else {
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
        };
        let danger = cx.theme().danger;
        let recorder_for_record = recorder.clone();
        let button = Button::new(id)
            .child(content)
            .outline()
            .selected(recording)
            .when(error.is_some(), |this| {
                this.border_color(danger)
                    .hover(move |this| this.border_color(danger))
            })
            .tab_stop(false)
            .w_48()
            .on_click(move |_, window, cx| {
                recorder_for_record.update(cx, |recorder, cx| {
                    recorder.toggle(target, window, cx);
                });
            });
        let row = h_flex().items_center().gap_2().child(button).when(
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
        );
        v_flex()
            .items_start()
            .gap_1()
            .child(row)
            .when_some(error, |this, error| {
                this.child(div().w_48().text_xs().text_color(danger).child(error))
            })
    }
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

#[cfg(test)]
mod tests {
    use keytap::Key;

    use super::{HotkeyTarget, validate_shortcut};
    use crate::config::Config;
    use crate::hotkeys::{self, Shortcut};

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
}
