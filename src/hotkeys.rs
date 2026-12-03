use global_hotkey::hotkey::{Code, HotKey};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

use crate::session::Input;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0} is already used by another app; pick another in Settings")]
    InUse(String),
    #[error("{0} isn't a valid hotkey")]
    Invalid(String),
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
        for hotkey in [self.hold.take(), self.toggle.take()].into_iter().flatten() {
            self.manager.unregister(hotkey)?;
        }
        self.hold = Some(self.register(hold)?);
        self.toggle = Some(self.register(toggle)?);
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
        let hotkey: HotKey = text.parse().map_err(|_| Error::Invalid(text.into()))?;
        self.manager.register(hotkey).map_err(|err| match err {
            global_hotkey::Error::AlreadyRegistered(_) => Error::InUse(text.into()),
            err => err.into(),
        })?;
        Ok(hotkey)
    }
}
