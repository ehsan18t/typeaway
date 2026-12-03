#![allow(unsafe_code)] // GetForegroundWindow has no safe wrapper in a crate we already use.

use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

pub fn focused_window() -> Option<usize> {
    // SAFETY: takes no arguments and only returns a handle; a null handle means no window has focus.
    let window = unsafe { GetForegroundWindow() };
    (!window.is_invalid()).then(|| window.0.addr())
}
