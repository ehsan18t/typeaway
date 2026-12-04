#![allow(unsafe_code)] // Win32 foreground window, keyboard state and elevation checks have no safe wrapper.

use std::mem::size_of;

use arboard::{Clipboard, SetExtWindows as _};
use enigo::Key;
use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL,
    VK_RMENU, VK_RSHIFT, VK_RWIN,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::core::HRESULT;

const MODIFIER_KEYS: [VIRTUAL_KEY; 8] = [
    VK_LCONTROL,
    VK_RCONTROL,
    VK_LMENU,
    VK_RMENU,
    VK_LSHIFT,
    VK_RSHIFT,
    VK_LWIN,
    VK_RWIN,
];

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        // SAFETY: `HandleGuard` owns a valid non-pseudo handle from `OpenProcess` or `OpenProcessToken`.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Sets the clipboard without adding an entry to clipboard history, cloud sync or clipboard managers.
pub fn set_unrecorded(clipboard: &mut Clipboard, text: &str) -> Result<(), arboard::Error> {
    clipboard.set().exclude_from_monitoring().text(text)
}

pub fn focused_window() -> Option<usize> {
    // SAFETY: takes no arguments and only returns a handle; a null handle means no window has focus.
    let window = unsafe { GetForegroundWindow() };
    (!window.is_invalid()).then(|| window.0.addr())
}

pub fn modifiers_held() -> bool {
    MODIFIER_KEYS.iter().any(|key| {
        // SAFETY: `GetAsyncKeyState` accepts any virtual-key code and sets the sign bit while pressed.
        unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
    })
}

pub fn paste_key() -> Key {
    Key::V
}

/// Returns `true` when the foreground window belongs to an elevated process while we are not
/// elevated, meaning UIPI will block synthetic keystrokes.
pub fn foreground_is_elevated() -> bool {
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle that must not be closed.
    if is_token_elevated(unsafe { GetCurrentProcess() }).unwrap_or(false) {
        return false;
    }

    // SAFETY: takes no arguments and returns the foreground window handle (null if none).
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() {
        return false;
    }

    let mut pid = 0u32;
    // SAFETY: `window` is non-null and `pid` receives the owning process ID.
    unsafe { GetWindowThreadProcessId(window, Some(&raw mut pid)) };
    if pid == 0 {
        return false;
    }

    // SAFETY: `pid` is non-zero; requests minimal query rights for token inspection.
    let process = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => HandleGuard(handle),
        Err(err) => return is_access_denied(&err),
    };

    match is_token_elevated(process.0) {
        Ok(elevated) => elevated,
        Err(err) => is_access_denied(&err),
    }
}

fn is_token_elevated(process: HANDLE) -> windows::core::Result<bool> {
    let mut token = HANDLE::default();
    // SAFETY: `process` is valid and `token` receives the opened token handle.
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &raw mut token) }?;
    let token = HandleGuard(token);

    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    let size = u32::try_from(size_of::<TOKEN_ELEVATION>()).unwrap_or(u32::MAX);
    // SAFETY: `token.0` has `TOKEN_QUERY`; `elevation` has the exact `TOKEN_ELEVATION` size.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size,
            &raw mut returned,
        )
    }?;
    Ok(elevation.TokenIsElevated != 0)
}

fn is_access_denied(err: &windows::core::Error) -> bool {
    err.code() == HRESULT::from_win32(ERROR_ACCESS_DENIED.0)
}
