#![allow(unsafe_code)]

use gpui_kit::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, SHOW_WINDOW_CMD, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, ShowWindow,
};

/// Hides the window and its taskbar button.
pub fn hide(window: &Window) {
    set(window, SW_HIDE);
}

pub fn show(window: &Window) {
    set(window, SW_SHOW);
}

/// Shows the window without taking focus from the app the user is typing in.
pub fn show_inactive(window: &Window) {
    set(window, SW_SHOWNOACTIVATE);
}

pub fn is_minimized(window: &Window) -> bool {
    // SAFETY: the handle belongs to a live GPUI window.
    unsafe { IsIconic(hwnd(window)) }.as_bool()
}

fn set(window: &Window, command: SHOW_WINDOW_CMD) {
    // SAFETY: the handle belongs to a live GPUI window, and ShowWindow is called on its UI thread.
    // The return value is the previous visibility, not an error.
    let _ = unsafe { ShowWindow(hwnd(window), command) };
}

fn hwnd(window: &Window) -> HWND {
    let handle = HasWindowHandle::window_handle(window).expect("a GPUI window has a native handle");
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        unreachable!("Windows windows have Win32 handles");
    };
    HWND(handle.hwnd.get() as *mut _)
}
