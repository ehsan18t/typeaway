use global_hotkey::hotkey::{Code, HotKey};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use gpui_kit::Modifiers;

use crate::session::Input;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0} is already used by another app; pick another in Settings")]
    InUse(String),
    #[error("{0} isn't a valid hotkey")]
    Invalid(String),
    #[error("{0} alone would stop it typing anywhere; add Ctrl, Alt or Win")]
    NeedsModifier(String),
    #[error("hold and toggle can't both be {0}; pick another in Settings")]
    Duplicate(String),
    #[error("hotkeys unavailable: {0}")]
    Os(#[from] global_hotkey::Error),
}

/// The global hotkeys. Create it on the UI thread: on Windows it relies on that thread's
/// message loop.
pub struct Hotkeys {
    manager: GlobalHotKeyManager,
    hold: Option<HotKey>,
    toggle: Option<HotKey>,
    cancel: HotKey,
}

impl Hotkeys {
    pub fn new() -> Result<Self, Error> {
        Ok(Self {
            manager: GlobalHotKeyManager::new()?,
            hold: None,
            toggle: None,
            cancel: HotKey::new(None, Code::Escape),
        })
    }

    /// Replaces the hold and toggle hotkeys. On error, the ones that failed stay unset.
    pub fn set(&mut self, hold: &str, toggle: &str) -> Result<(), Error> {
        self.clear()?;
        if hold.eq_ignore_ascii_case(toggle) {
            return Err(Error::Duplicate(hold.into()));
        }
        self.hold = Some(self.register(hold)?);
        self.toggle = Some(self.register(toggle)?);
        Ok(())
    }

    /// Unregisters the hold and toggle hotkeys, so their keys reach the focused window again.
    pub fn clear(&mut self) -> Result<(), Error> {
        for hotkey in [self.hold.take(), self.toggle.take()].into_iter().flatten() {
            self.manager.unregister(hotkey)?;
        }
        Ok(())
    }

    /// Escape cancels only while a session is active, so it isn't taken from other apps otherwise.
    pub fn listen_for_cancel(&self, active: bool) {
        let result = if active {
            self.manager.register(self.cancel)
        } else {
            self.manager.unregister(self.cancel)
        };
        if let Err(err) = result {
            tracing::warn!("cancel hotkey: {err}");
        }
    }

    pub fn input(&self, event: GlobalHotKeyEvent) -> Option<Input> {
        let is = |hotkey: Option<HotKey>| hotkey.is_some_and(|h| h.id() == event.id);
        match event.state {
            HotKeyState::Pressed if is(self.hold) => Some(Input::HoldDown),
            HotKeyState::Released if is(self.hold) => Some(Input::HoldUp),
            HotKeyState::Pressed if is(self.toggle) => Some(Input::Toggle),
            HotKeyState::Pressed if is(Some(self.cancel)) => Some(Input::Cancel),
            _ => None,
        }
    }

    fn register(&self, text: &str) -> Result<HotKey, Error> {
        let hotkey = parse(text)?;
        self.manager.register(hotkey).map_err(|err| match err {
            global_hotkey::Error::AlreadyRegistered(_) => Error::InUse(text.into()),
            err => err.into(),
        })?;
        Ok(hotkey)
    }
}

/// Turns a key press into a hotkey such as `Ctrl+Alt+K`. Only function keys may go without Ctrl,
/// Alt or Win: any other bare key (or Shift+key) would be taken from every app.
pub fn from_keystroke(modifiers: Modifiers, key: &str) -> Result<String, Error> {
    let mut chars = key.chars();
    let key: String = chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default();
    let mut parts: Vec<&str> = [
        (modifiers.control, "Ctrl"),
        (modifiers.alt, "Alt"),
        (modifiers.shift, "Shift"),
        (modifiers.platform, "Win"),
    ]
    .into_iter()
    .filter_map(|(held, name)| held.then_some(name))
    .collect();
    let is_function_key = key
        .strip_prefix('F')
        .is_some_and(|n| n.parse::<u8>().is_ok());
    if !(modifiers.control || modifiers.alt || modifiers.platform || is_function_key) {
        parts.push(&key);
        return Err(Error::NeedsModifier(parts.join("+")));
    }
    parts.push(&key);
    let hotkey = parts.join("+");
    parse(&hotkey)?;
    Ok(hotkey)
}

fn parse(text: &str) -> Result<HotKey, Error> {
    // global-hotkey calls the Windows key Super.
    text.replace("Win", "Super")
        .parse()
        .map_err(|_| Error::Invalid(text.into()))
}

#[cfg(test)]
mod tests {
    use gpui_kit::Modifiers;

    use super::{Error, from_keystroke};

    const CTRL: Modifiers = Modifiers {
        control: true,
        alt: false,
        shift: false,
        platform: false,
        function: false,
    };

    #[test]
    fn modifiers_come_in_a_fixed_order() {
        let all = Modifiers {
            alt: true,
            shift: true,
            platform: true,
            ..CTRL
        };
        assert_eq!(
            from_keystroke(all, "k").expect("valid"),
            "Ctrl+Alt+Shift+Win+K"
        );
        assert_eq!(from_keystroke(CTRL, "space").expect("valid"), "Ctrl+Space");
    }

    #[test]
    fn function_keys_may_stand_alone() {
        assert_eq!(
            from_keystroke(Modifiers::default(), "f9").expect("valid"),
            "F9"
        );
    }

    #[test]
    fn bare_or_shifted_keys_are_refused() {
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        for (modifiers, key) in [
            (Modifiers::default(), "k"),
            (shift, "k"),
            (Modifiers::default(), "f"),
        ] {
            assert!(matches!(
                from_keystroke(modifiers, key),
                Err(Error::NeedsModifier(_))
            ));
        }
    }

    #[test]
    fn unknown_keys_are_refused() {
        assert!(matches!(from_keystroke(CTRL, "é"), Err(Error::Invalid(_))));
    }
}
