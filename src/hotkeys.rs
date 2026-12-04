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

#[cfg_attr(windows, path = "hotkeys/windows.rs")]
#[cfg_attr(target_os = "linux", path = "hotkeys/linux.rs")]
mod platform;

pub use platform::mask_start_menu;

/// How long the listener waits for a key before checking whether it should stop.
const STOP_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("can't watch the keyboard: {0}")]
    Tap(#[from] keytap::Error),
    #[error("{0} would fire while you type; add Ctrl, Alt or Win")]
    NeedsModifier(Shortcut),
    #[error("hold and toggle can't both be {0}; pick another in Settings")]
    Duplicate(Shortcut),
}

/// The keys of a shortcut, modifiers first. Left and right modifiers are different keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Shortcut(Vec<Key>);

impl Shortcut {
    /// Needs Ctrl, Alt or Win (two modifiers if there's no other key), except for a lone function
    /// key: anything else would fire while typing.
    pub fn new(keys: impl IntoIterator<Item = Key>) -> Result<Self, Error> {
        let mut keys: Vec<Key> = keys.into_iter().collect();
        keys.sort_by_key(|&key| (rank(key), key));
        let has_modifier = keys.iter().any(|&key| matches!(rank(key), 0 | 1 | 3));
        let modifiers_only = keys.iter().all(|&key| rank(key) < 4);
        let function_key = matches!(keys.as_slice(), [key] if is_function_key(*key));
        let shortcut = Self(keys);
        if function_key || (has_modifier && !(modifiers_only && shortcut.0.len() < 2)) {
            Ok(shortcut)
        } else {
            Err(Error::NeedsModifier(shortcut))
        }
    }

    fn is_held(&self, held: &HashSet<Key>) -> bool {
        self.0.iter().all(|key| held.contains(key))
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

fn is_function_key(key: Key) -> bool {
    format!("{key:?}")
        .strip_prefix('F')
        .is_some_and(|n| n.parse::<u8>().is_ok())
}

/// Watches the keyboard for the hold and toggle shortcuts and Esc until dropped.
pub struct Hotkeys {
    _stop: mpsc::Sender<()>,
}

impl Hotkeys {
    pub fn start(
        hold: Shortcut,
        toggle: Shortcut,
        on_input: impl Fn(Input) + Send + 'static,
    ) -> Result<Self, Error> {
        if hold == toggle {
            return Err(Error::Duplicate(hold));
        }
        let tap = Tap::new()?;
        let (stop, stopped) = mpsc::channel();
        let mut matcher = Matcher::new(hold, toggle);
        thread::spawn(move || {
            loop {
                match tap.recv_timeout(STOP_POLL) {
                    Ok(event) => {
                        if let Some(input) = matcher.process(event.kind) {
                            if matcher.fired_with_win(input) {
                                mask_start_menu();
                            }
                            on_input(input);
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
                if let Err(TryRecvError::Disconnected) = stopped.try_recv() {
                    return;
                }
            }
        });
        Ok(Self { _stop: stop })
    }
}

/// Turns key events into session inputs. keytap's chord matcher isn't used: it prefers the longest
/// match and ignores other chords while a toggle is active, which would swallow Esc mid-dictation.
struct Matcher {
    hold: Shortcut,
    toggle: Shortcut,
    held: HashSet<Key>,
    holding: bool,
}

impl Matcher {
    fn new(hold: Shortcut, toggle: Shortcut) -> Self {
        Self {
            hold,
            toggle,
            held: HashSet::new(),
            holding: false,
        }
    }

    /// A shortcut fires when its last key goes down, not when an unrelated key joins it.
    fn process(&mut self, event: EventKind) -> Option<Input> {
        match event {
            EventKind::KeyRepeat(_) => None,
            EventKind::KeyDown(key) => {
                self.held.insert(key);
                if key == Key::Escape {
                    Some(Input::Cancel)
                } else if self.hold.contains(key) && self.hold.is_held(&self.held) {
                    self.holding = true;
                    Some(Input::HoldDown)
                } else if self.toggle.contains(key) && self.toggle.is_held(&self.held) {
                    Some(Input::Toggle)
                } else {
                    None
                }
            }
            EventKind::KeyUp(key) => {
                self.held.remove(&key);
                if self.holding && self.hold.contains(key) {
                    self.holding = false;
                    Some(Input::HoldUp)
                } else {
                    None
                }
            }
        }
    }

    fn fired_with_win(&self, input: Input) -> bool {
        match input {
            Input::HoldDown => self.hold.uses_win(),
            Input::Toggle => self.toggle.uses_win(),
            _ => false,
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

    use super::{Error, Input, Matcher, Recording, Shortcut};

    fn shortcut(keys: impl IntoIterator<Item = Key>) -> Shortcut {
        Shortcut::new(keys).expect("valid shortcut")
    }

    fn run(matcher: &mut Matcher, events: &[EventKind]) -> Vec<Input> {
        events.iter().filter_map(|&e| matcher.process(e)).collect()
    }

    fn matcher() -> Matcher {
        Matcher::new(
            shortcut([Key::ControlLeft, Key::MetaLeft]),
            shortcut([Key::ControlLeft, Key::AltLeft, Key::J]),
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
        assert_eq!(run(&mut m, &events), [Input::HoldDown, Input::HoldUp]);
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
        assert_eq!(run(&mut m, &events), [Input::HoldDown, Input::HoldUp]);
    }

    #[test]
    fn esc_cancels_while_holding() {
        let mut m = matcher();
        let events = [
            KeyDown(Key::ControlLeft),
            KeyDown(Key::MetaLeft),
            KeyDown(Key::Escape),
        ];
        assert_eq!(run(&mut m, &events), [Input::HoldDown, Input::Cancel]);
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
        assert_eq!(run(&mut m, &press), [Input::Toggle]);
        assert_eq!(run(&mut m, &press), [Input::Toggle]);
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
}
