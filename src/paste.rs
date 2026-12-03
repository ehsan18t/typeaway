use std::thread;
use std::time::Duration;

use arboard::Clipboard;
use device_query::{DeviceQuery, DeviceState, Keycode};
use enigo::{Direction, Enigo, Key, Keyboard, Settings};

#[cfg_attr(windows, path = "paste/windows.rs")]
#[cfg_attr(target_os = "linux", path = "paste/linux.rs")]
mod platform;

const MODIFIERS: [Keycode; 8] = [
    Keycode::LControl,
    Keycode::RControl,
    Keycode::LAlt,
    Keycode::RAlt,
    Keycode::LShift,
    Keycode::RShift,
    Keycode::LMeta,
    Keycode::RMeta,
];

/// Long enough for the target app to read the clipboard before we put the old content back.
const RESTORE_DELAY: Duration = Duration::from_millis(300);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("clipboard unavailable: {0}")]
    Clipboard(#[from] arboard::Error),
    #[error("can't send keystrokes: {0}")]
    Connect(#[from] enigo::NewConError),
    #[error("can't send keystrokes: {0}")]
    Input(#[from] enigo::InputError),
    #[error("the window changed, so the text was copied instead")]
    WindowChanged,
}

/// The window that had focus when dictation started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target(usize);

impl Target {
    pub fn focused() -> Option<Self> {
        platform::focused_window().map(Self)
    }
}

/// Pastes `text` into the focused window through the clipboard, keeping it out of clipboard history,
/// then restores the previous clipboard text. If focus
/// moved away from `target`, the text is only copied, so it never lands in the wrong window.
/// Blocks for a few hundred milliseconds, so call it off the UI thread.
pub fn paste(text: &str, target: Option<Target>) -> Result<(), Error> {
    // A modifier still held from the hotkey would turn Ctrl+V into another shortcut.
    let keyboard = DeviceState::new();
    while keyboard
        .get_keys()
        .iter()
        .any(|key| MODIFIERS.contains(key))
    {
        thread::sleep(Duration::from_millis(10));
    }

    let mut clipboard = Clipboard::new()?;
    if let Some(target) = target
        && Target::focused() != Some(target)
    {
        platform::set_unrecorded(&mut clipboard, text)?;
        return Err(Error::WindowChanged);
    }
    let previous = clipboard.get_text().ok();
    platform::set_unrecorded(&mut clipboard, text)?;

    let mut enigo = Enigo::new(&Settings::default())?;
    enigo.key(Key::Control, Direction::Press)?;
    enigo.key(Key::Unicode('v'), Direction::Click)?;
    enigo.key(Key::Control, Direction::Release)?;

    thread::sleep(RESTORE_DELAY);
    // The previous text is already in clipboard history; recording it again would duplicate it.
    if let Some(previous) = previous {
        platform::set_unrecorded(&mut clipboard, &previous)?;
    }
    Ok(())
}
