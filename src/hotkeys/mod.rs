//! Global shortcuts, observed through a keyboard tap. The tap never blocks keys: hooks that swallow
//! key events can leave keys stuck, and only a tap can see modifier-only shortcuts like Ctrl+Win.

use std::collections::HashSet;
use std::fmt;
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::Duration;

use keytap::{EventKind, Key, RecvTimeoutError, Tap};
use serde::{Deserialize, Serialize};

use crate::session::Input;

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
mod platform;

pub use platform::mask_start_menu;

/// How long the listener waits for a key before checking whether it should stop.
const STOP_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    Dictation(Input),
    CaptionsToggle,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("can't watch the keyboard: {0}")]
    Tap(#[from] keytap::Error),
    #[error("{0} can't use Esc; Esc cancels dictation")]
    UsesEscape(Shortcut),
    #[error("{0} would fire while you type; add Ctrl, Alt or Win")]
    NeedsModifier(Shortcut),
    #[error("{0} is already used by another shortcut; pick another in Settings")]
    Duplicate(Shortcut),
}

/// The keys of a shortcut, modifiers first. Left and right modifiers are different keys.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "Vec<Key>")]
pub struct Shortcut(Vec<Key>);

impl Serialize for Shortcut {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl From<Vec<Key>> for Shortcut {
    fn from(keys: Vec<Key>) -> Self {
        Self(normalize(keys))
    }
}

impl Shortcut {
    /// Needs Ctrl, Alt or Win (two modifiers if there's no other key), except for a lone function
    /// key: anything else would fire while typing. Esc is reserved to cancel dictation.
    pub fn new(keys: impl IntoIterator<Item = Key>) -> Result<Self, Error> {
        let shortcut = Self(normalize(keys.into_iter().collect()));
        shortcut.validate()?;
        Ok(shortcut)
    }

    pub fn validate(&self) -> Result<(), Error> {
        // Check Esc before modifiers so bare `["Escape"]` in config reports why Esc is reserved.
        if self.contains(Key::Escape) {
            return Err(Error::UsesEscape(self.clone()));
        }
        let has_modifier = self.0.iter().any(|&key| matches!(rank(key), 0 | 1 | 3));
        let modifiers_only = self.0.iter().all(|&key| is_modifier(key));
        let function_key = matches!(self.0.as_slice(), [key] if is_function_key(*key));
        if function_key || (has_modifier && !(modifiers_only && self.0.len() < 2)) {
            Ok(())
        } else {
            Err(Error::NeedsModifier(self.clone()))
        }
    }

    fn is_held(&self, held: &HashSet<Key>) -> bool {
        self.0.iter().all(|key| held.contains(key))
            && held
                .iter()
                .all(|&key| !is_modifier(key) || self.contains(key))
    }

    fn contains(&self, key: Key) -> bool {
        self.0.contains(&key)
    }

    fn uses_win(&self) -> bool {
        self.contains(Key::MetaLeft) || self.contains(Key::MetaRight)
    }

    /// Key names in display order, for showing each key on its own.
    pub fn names(&self) -> impl Iterator<Item = String> {
        self.0.iter().map(|key| match key {
            Key::ControlLeft => "Ctrl".into(),
            Key::ControlRight => "Right Ctrl".into(),
            Key::AltLeft => "Alt".into(),
            Key::AltRight => "Right Alt".into(),
            Key::ShiftLeft => "Shift".into(),
            Key::ShiftRight => "Right Shift".into(),
            Key::MetaLeft => "Win".into(),
            Key::MetaRight => "Right Win".into(),
            other => {
                let name = format!("{other:?}");
                match name.strip_prefix("Digit") {
                    Some(digit) => digit.into(),
                    None => name,
                }
            }
        })
    }
}

impl fmt::Display for Shortcut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.names().collect::<Vec<_>>().join("+"))
    }
}

/// Orders modifiers the usual way: Ctrl, Alt, Shift, Win, then the rest.
fn rank(key: Key) -> u8 {
    match key {
        Key::ControlLeft | Key::ControlRight => 0,
        Key::AltLeft | Key::AltRight => 1,
        Key::ShiftLeft | Key::ShiftRight => 2,
        Key::MetaLeft | Key::MetaRight => 3,
        _ => 4,
    }
}

fn normalize(mut keys: Vec<Key>) -> Vec<Key> {
    keys.sort_by_key(|&key| (rank(key), key));
    keys.dedup();
    keys
}

fn is_modifier(key: Key) -> bool {
    rank(key) < 4
}

fn is_function_key(key: Key) -> bool {
    matches!(
        key,
        Key::F1
            | Key::F2
            | Key::F3
            | Key::F4
            | Key::F5
            | Key::F6
            | Key::F7
            | Key::F8
            | Key::F9
            | Key::F10
            | Key::F11
            | Key::F12
            | Key::F13
            | Key::F14
            | Key::F15
            | Key::F16
            | Key::F17
            | Key::F18
            | Key::F19
            | Key::F20
            | Key::F21
            | Key::F22
            | Key::F23
            | Key::F24
    )
}

/// Watches the keyboard for the hold and toggle shortcuts and Esc until dropped.
pub struct Hotkeys {
    _stop: mpsc::Sender<()>,
}

impl Hotkeys {
    pub fn start(
        hold: Shortcut,
        toggle: Shortcut,
        captions_toggle: Option<Shortcut>,
        on_event: impl Fn(HotkeyEvent) + Send + 'static,
    ) -> Result<Self, Error> {
        hold.validate()?;
        toggle.validate()?;
        if let Some(captions) = &captions_toggle {
            captions.validate()?;
        }
        if hold == toggle {
            return Err(Error::Duplicate(hold));
        }
        if let Some(captions) = &captions_toggle
            && (*captions == hold || *captions == toggle)
        {
            return Err(Error::Duplicate(captions.clone()));
        }
        let tap = Tap::new()?;
        tracing::debug!(
            hold = %hold,
            toggle = %toggle,
            captions = ?captions_toggle.as_ref().map(ToString::to_string),
            "hotkeys started"
        );
        let (stop, stopped) = mpsc::channel();
        let mut matcher = Matcher::new(hold, toggle, captions_toggle);
        thread::Builder::new()
            .name("hotkeys".into())
            .spawn(move || {
                loop {
                    let event = tap.recv_timeout(STOP_POLL);
                    // Check stop before handling an event so dropping Hotkeys never emits a ghost input.
                    if matches!(stopped.try_recv(), Err(TryRecvError::Disconnected)) {
                        return;
                    }
                    match event {
                        Ok(event) if let Some(matched) = matcher.process(event.kind) => {
                            if !matches!(matched, HotkeyEvent::Dictation(Input::Cancel)) {
                                tracing::debug!(?matched, "hotkey matched");
                            }
                            if matcher.fired_with_win(matched) {
                                mask_start_menu();
                            }
                            on_event(matched);
                        }
                        Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => {
                            tracing::warn!("keyboard tap disconnected unexpectedly");
                            return;
                        }
                    }
                }
            })
            .expect("spawn hotkeys thread");
        Ok(Self { _stop: stop })
    }
}

/// Turns key events into hotkey events. keytap's chord matcher isn't used: it prefers the longest
/// match and ignores other chords while a toggle is active, which would swallow Esc mid-dictation.
struct Matcher {
    hold: Shortcut,
    toggle: Shortcut,
    captions_toggle: Option<Shortcut>,
    held: HashSet<Key>,
    holding: bool,
}

impl Matcher {
    fn new(hold: Shortcut, toggle: Shortcut, captions_toggle: Option<Shortcut>) -> Self {
        Self {
            hold,
            toggle,
            captions_toggle,
            held: HashSet::new(),
            holding: false,
        }
    }

    /// A shortcut fires when its last key goes down, not when an unrelated key joins it.
    fn process(&mut self, event: EventKind) -> Option<HotkeyEvent> {
        match event {
            // Unnamed keys include the Start menu mask this app sends while Win is held.
            EventKind::KeyDown(Key::Unknown(_))
            | EventKind::KeyUp(Key::Unknown(_))
            | EventKind::KeyRepeat(_) => None,
            EventKind::KeyDown(key) => {
                self.held.insert(key);
                if key == Key::Escape {
                    Some(HotkeyEvent::Dictation(Input::Cancel))
                } else if self.hold.contains(key) && self.hold.is_held(&self.held) {
                    self.holding = true;
                    Some(HotkeyEvent::Dictation(Input::HoldDown))
                } else if self.toggle.contains(key) && self.toggle.is_held(&self.held) {
                    Some(HotkeyEvent::Dictation(Input::Toggle))
                } else if self
                    .captions_toggle
                    .as_ref()
                    .is_some_and(|c| c.contains(key) && c.is_held(&self.held))
                {
                    Some(HotkeyEvent::CaptionsToggle)
                } else {
                    None
                }
            }
            EventKind::KeyUp(key) => {
                self.held.remove(&key);
                if self.holding && self.hold.contains(key) {
                    self.holding = false;
                    Some(HotkeyEvent::Dictation(Input::HoldUp))
                } else {
                    None
                }
            }
        }
    }

    fn fired_with_win(&self, event: HotkeyEvent) -> bool {
        match event {
            HotkeyEvent::Dictation(Input::HoldDown) => self.hold.uses_win(),
            HotkeyEvent::Dictation(Input::Toggle) => self.toggle.uses_win(),
            HotkeyEvent::CaptionsToggle => self
                .captions_toggle
                .as_ref()
                .is_some_and(Shortcut::uses_win),
            HotkeyEvent::Dictation(_) => false,
        }
    }
}

/// Builds a shortcut from key events: the keys held when the last one went down, finished once
/// all of them are released.
#[derive(Default)]
pub struct Recording {
    held: HashSet<Key>,
    pressed: Vec<Key>,
}

impl Recording {
    /// Once every key is released: the shortcut, `None` if Esc was pressed alone, or why the keys
    /// can't be a shortcut.
    pub fn feed(&mut self, event: EventKind) -> Option<Result<Option<Shortcut>, Error>> {
        match event {
            // Unnamed keys include the Start menu mask this app sends while Win is held.
            EventKind::KeyDown(Key::Unknown(_))
            | EventKind::KeyUp(Key::Unknown(_))
            | EventKind::KeyRepeat(_) => None,
            EventKind::KeyDown(key) => {
                self.held.insert(key);
                self.pressed = self.held.iter().copied().collect();
                None
            }
            EventKind::KeyUp(key) => {
                self.held.remove(&key);
                if !self.held.is_empty() || self.pressed.is_empty() {
                    return None;
                }
                let keys = std::mem::take(&mut self.pressed);
                Some(if keys == [Key::Escape] {
                    Ok(None)
                } else {
                    Shortcut::new(keys).map(Some)
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use keytap::EventKind::{KeyDown, KeyRepeat, KeyUp};
    use keytap::{EventKind, Key, RawCode};

    use super::{Error, HotkeyEvent, Input, Matcher, Recording, Shortcut};

    fn shortcut(keys: impl IntoIterator<Item = Key>) -> Shortcut {
        Shortcut::new(keys).expect("valid shortcut")
    }

    fn run(matcher: &mut Matcher, events: &[EventKind]) -> Vec<HotkeyEvent> {
        events.iter().filter_map(|&e| matcher.process(e)).collect()
    }

    fn matcher() -> Matcher {
        Matcher::new(
            shortcut([Key::ControlLeft, Key::MetaLeft]),
            shortcut([Key::ControlLeft, Key::AltLeft, Key::J]),
            Some(shortcut([Key::ControlLeft, Key::AltLeft, Key::K])),
        )
    }

    #[test]
    fn shortcuts_are_ordered_and_named() {
        let keys = shortcut([
            Key::K,
            Key::MetaLeft,
            Key::ShiftLeft,
            Key::AltRight,
            Key::ControlLeft,
        ]);
        assert_eq!(keys.to_string(), "Ctrl+Right Alt+Shift+Win+K");
        assert_eq!(
            shortcut([Key::ControlLeft, Key::Digit1]).to_string(),
            "Ctrl+1"
        );
    }

    #[test]
    fn shortcuts_need_a_real_modifier() {
        assert!(Shortcut::new([Key::F9]).is_ok());
        assert!(Shortcut::new([Key::ControlLeft, Key::MetaLeft]).is_ok());
        for keys in [
            vec![Key::K],
            vec![Key::ShiftLeft, Key::K],
            vec![Key::ControlLeft],
            vec![Key::F9, Key::F10],
        ] {
            assert!(matches!(Shortcut::new(keys), Err(Error::NeedsModifier(_))));
        }
    }

    #[test]
    fn hold_fires_on_its_last_key_and_ends_on_any_release() {
        let mut m = matcher();
        let events = [
            KeyDown(Key::ControlLeft),
            KeyDown(Key::MetaLeft),
            KeyRepeat(Key::MetaLeft),
            KeyUp(Key::ControlLeft),
            KeyUp(Key::MetaLeft),
        ];
        assert_eq!(
            run(&mut m, &events),
            [
                HotkeyEvent::Dictation(Input::HoldDown),
                HotkeyEvent::Dictation(Input::HoldUp)
            ]
        );
    }

    #[test]
    fn extra_key_does_not_fire_again() {
        let mut m = matcher();
        let events = [
            KeyDown(Key::ControlLeft),
            KeyDown(Key::MetaLeft),
            KeyDown(Key::Unknown(RawCode(0xE8))),
            KeyUp(Key::Unknown(RawCode(0xE8))),
            KeyUp(Key::MetaLeft),
        ];
        assert_eq!(
            run(&mut m, &events),
            [
                HotkeyEvent::Dictation(Input::HoldDown),
                HotkeyEvent::Dictation(Input::HoldUp)
            ]
        );
    }

    #[test]
    fn esc_cancels_while_holding() {
        let mut m = matcher();
        let events = [
            KeyDown(Key::ControlLeft),
            KeyDown(Key::MetaLeft),
            KeyDown(Key::Escape),
        ];
        assert_eq!(
            run(&mut m, &events),
            [
                HotkeyEvent::Dictation(Input::HoldDown),
                HotkeyEvent::Dictation(Input::Cancel)
            ]
        );
    }

    #[test]
    fn toggle_fires_once_per_press() {
        let mut m = matcher();
        let press = [
            KeyDown(Key::ControlLeft),
            KeyDown(Key::AltLeft),
            KeyDown(Key::J),
            KeyRepeat(Key::J),
            KeyUp(Key::J),
            KeyUp(Key::AltLeft),
            KeyUp(Key::ControlLeft),
        ];
        assert_eq!(run(&mut m, &press), [HotkeyEvent::Dictation(Input::Toggle)]);
        assert_eq!(run(&mut m, &press), [HotkeyEvent::Dictation(Input::Toggle)]);
    }

    #[test]
    fn captions_toggle_fires_and_respects_win_mask() {
        let mut m = matcher();
        let press = [
            KeyDown(Key::ControlLeft),
            KeyDown(Key::AltLeft),
            KeyDown(Key::K),
            KeyRepeat(Key::K),
            KeyUp(Key::K),
            KeyUp(Key::AltLeft),
            KeyUp(Key::ControlLeft),
        ];
        assert_eq!(run(&mut m, &press), [HotkeyEvent::CaptionsToggle]);
        assert!(!m.fired_with_win(HotkeyEvent::CaptionsToggle));

        let with_win = Matcher::new(
            shortcut([Key::ControlLeft, Key::AltLeft, Key::J]),
            shortcut([Key::ControlLeft, Key::AltLeft, Key::H]),
            Some(shortcut([Key::MetaLeft, Key::AltLeft, Key::K])),
        );
        assert!(with_win.fired_with_win(HotkeyEvent::CaptionsToggle));
    }

    fn record(events: &[EventKind]) -> Option<Result<Option<Shortcut>, Error>> {
        let mut recording = Recording::default();
        events.iter().find_map(|&e| recording.feed(e))
    }

    #[test]
    fn recording_waits_for_every_key_to_be_released() {
        let recorded = record(&[
            KeyDown(Key::ControlLeft),
            KeyDown(Key::MetaLeft),
            KeyDown(Key::Unknown(RawCode(0xE8))),
            KeyUp(Key::MetaLeft),
            KeyUp(Key::ControlLeft),
        ]);
        assert_eq!(
            recorded.expect("finished").expect("valid"),
            Some(shortcut([Key::ControlLeft, Key::MetaLeft]))
        );
    }

    #[test]
    fn recording_esc_alone_cancels() {
        let recorded = record(&[KeyDown(Key::Escape), KeyUp(Key::Escape)]);
        assert_eq!(recorded.expect("finished").expect("valid"), None);
    }

    #[test]
    fn recording_rejects_a_bare_key() {
        let recorded = record(&[KeyDown(Key::K), KeyUp(Key::K)]);
        assert!(matches!(recorded, Some(Err(Error::NeedsModifier(_)))));
    }

    #[test]
    fn duplicate_keys_are_deduped_and_rejected_when_single_modifier_remains() {
        assert!(matches!(
            Shortcut::new([Key::ControlLeft, Key::ControlLeft]),
            Err(Error::NeedsModifier(_))
        ));
        assert_eq!(
            shortcut([Key::ControlLeft, Key::K, Key::K]),
            shortcut([Key::ControlLeft, Key::K])
        );
    }

    #[test]
    fn toml_round_trip_preserves_array_format_and_normalizes() {
        #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
        struct Doc {
            hold: Shortcut,
        }

        let serialized = toml::to_string(&Doc {
            hold: shortcut([Key::ControlLeft, Key::MetaLeft]),
        })
        .expect("serialize shortcut");
        assert_eq!(serialized, "hold = [\"ControlLeft\", \"MetaLeft\"]\n");

        let round_tripped: Doc = toml::from_str(&serialized).expect("deserialize round-trip");
        assert_eq!(
            round_tripped.hold,
            shortcut([Key::ControlLeft, Key::MetaLeft])
        );

        let normalized: Doc =
            toml::from_str("hold = [\"J\", \"AltLeft\", \"ControlLeft\", \"AltLeft\"]")
                .expect("deserialize unsorted duplicates");
        assert_eq!(
            normalized.hold,
            shortcut([Key::ControlLeft, Key::AltLeft, Key::J])
        );
    }

    #[test]
    fn start_rejects_invalid_deserialized_shortcut() {
        #[derive(serde::Deserialize)]
        struct Doc {
            keys: Shortcut,
        }

        let parsed: Doc = toml::from_str("keys = [\"K\"]").expect("deserializes without crashing");
        assert!(matches!(
            parsed.keys.validate(),
            Err(Error::NeedsModifier(_))
        ));
        let valid = shortcut([Key::ControlLeft, Key::MetaLeft]);
        let other = shortcut([Key::ControlLeft, Key::AltLeft, Key::J]);
        assert!(matches!(
            super::Hotkeys::start(parsed.keys.clone(), valid.clone(), None, |_| {}),
            Err(Error::NeedsModifier(_))
        ));
        assert!(matches!(
            super::Hotkeys::start(valid.clone(), parsed.keys.clone(), None, |_| {}),
            Err(Error::NeedsModifier(_))
        ));
        assert!(matches!(
            super::Hotkeys::start(valid.clone(), other.clone(), Some(parsed.keys), |_| {}),
            Err(Error::NeedsModifier(_))
        ));
        assert!(matches!(
            super::Hotkeys::start(valid.clone(), other.clone(), Some(valid), |_| {}),
            Err(Error::Duplicate(_))
        ));
        assert!(matches!(
            super::Hotkeys::start(
                shortcut([Key::ControlLeft, Key::MetaLeft]),
                other.clone(),
                Some(other),
                |_| {}
            ),
            Err(Error::Duplicate(_))
        ));
    }

    #[test]
    fn shortcuts_reject_escape_in_new_recording_and_start() {
        #[derive(serde::Deserialize)]
        struct Doc {
            keys: Shortcut,
        }

        assert!(matches!(
            Shortcut::new([Key::Escape]),
            Err(Error::UsesEscape(_))
        ));
        assert!(matches!(
            Shortcut::new([Key::ControlLeft, Key::Escape]),
            Err(Error::UsesEscape(_))
        ));

        let recorded = record(&[
            KeyDown(Key::ControlLeft),
            KeyDown(Key::Escape),
            KeyUp(Key::Escape),
            KeyUp(Key::ControlLeft),
        ]);
        assert!(matches!(recorded, Some(Err(Error::UsesEscape(_)))));

        let valid = shortcut([Key::ControlLeft, Key::MetaLeft]);
        let other = shortcut([Key::ControlLeft, Key::AltLeft, Key::J]);
        for toml_doc in [
            "keys = [\"Escape\"]",
            "keys = [\"ControlLeft\", \"Escape\"]",
        ] {
            let parsed: Doc = toml::from_str(toml_doc).expect("deserializes without crashing");
            assert!(matches!(
                super::Hotkeys::start(parsed.keys.clone(), valid.clone(), None, |_| {}),
                Err(Error::UsesEscape(_))
            ));
            assert!(matches!(
                super::Hotkeys::start(valid.clone(), parsed.keys.clone(), None, |_| {}),
                Err(Error::UsesEscape(_))
            ));
            assert!(matches!(
                super::Hotkeys::start(valid.clone(), other.clone(), Some(parsed.keys), |_| {}),
                Err(Error::UsesEscape(_))
            ));
        }
    }

    #[test]
    fn extra_modifiers_block_match_but_non_modifiers_do_not() {
        let mut m = matcher();
        let shift_ctrl_win = [
            KeyDown(Key::ShiftLeft),
            KeyDown(Key::ControlLeft),
            KeyDown(Key::MetaLeft),
            KeyUp(Key::MetaLeft),
            KeyUp(Key::ControlLeft),
            KeyUp(Key::ShiftLeft),
        ];
        assert_eq!(run(&mut m, &shift_ctrl_win), []);

        let ctrl_alt_shift_j = [
            KeyDown(Key::ControlLeft),
            KeyDown(Key::AltLeft),
            KeyDown(Key::ShiftLeft),
            KeyDown(Key::J),
            KeyUp(Key::J),
            KeyUp(Key::ShiftLeft),
            KeyUp(Key::AltLeft),
            KeyUp(Key::ControlLeft),
        ];
        assert_eq!(run(&mut m, &ctrl_alt_shift_j), []);

        let while_holding_w = [
            KeyDown(Key::W),
            KeyDown(Key::ControlLeft),
            KeyDown(Key::MetaLeft),
            KeyUp(Key::MetaLeft),
            KeyUp(Key::ControlLeft),
            KeyUp(Key::W),
        ];
        assert_eq!(
            run(&mut m, &while_holding_w),
            [
                HotkeyEvent::Dictation(Input::HoldDown),
                HotkeyEvent::Dictation(Input::HoldUp)
            ]
        );
    }
}
