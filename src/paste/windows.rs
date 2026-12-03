#![allow(unsafe_code)] // GetForegroundWindow has no safe wrapper in a crate we already use.

use arboard::{Clipboard, SetExtWindows as _};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

/// Sets the clipboard without adding an entry to clipboard history, cloud sync or clipboard managers.
pub fn set_unrecorded(clipboard: &mut Clipboard, text: &str) -> Result<(), arboard::Error> {
    clipboard.set().exclude_from_monitoring().text(text)
}

pub fn focused_window() -> Option<usize> {
    // SAFETY: takes no arguments and only returns a handle; a null handle means no window has focus.
    let window = unsafe { GetForegroundWindow() };
    (!window.is_invalid()).then(|| window.0.addr())
}
