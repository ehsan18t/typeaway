use std::thread;
use std::time::Duration;

use arboard::Clipboard;
use device_query::{DeviceQuery, DeviceState, Keycode};
use enigo::{Direction, Enigo, Key, Keyboard, Settings};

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
}

/// Pastes `text` into the focused window, then restores the previous clipboard text.
/// Blocks for a few hundred milliseconds, so call it off the UI thread.
pub fn paste(text: &str) -> Result<(), Error> {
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
    let previous = clipboard.get_text().ok();
    clipboard.set_text(text)?;

    let mut enigo = Enigo::new(&Settings::default())?;
    enigo.key(Key::Control, Direction::Press)?;
    enigo.key(Key::Unicode('v'), Direction::Click)?;
    enigo.key(Key::Control, Direction::Release)?;

    thread::sleep(RESTORE_DELAY);
    if let Some(previous) = previous {
        clipboard.set_text(previous)?;
    }
    Ok(())
}
