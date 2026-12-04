#![allow(unsafe_code)]

use gpui_kit::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{
    DWMNCRENDERINGPOLICY, DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY, DwmSetWindowAttribute,
};
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, SHOW_WINDOW_CMD, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, ShowWindowAsync,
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

/// Stops Windows drawing a frame, shadow and square backdrop around the window, so a window that
/// draws its own shape, like the pill, shows only that.
pub fn frameless(window: &Window) {
    let policy = DWMNCRP_DISABLED;
    // SAFETY: the handle belongs to a live GPUI window, and the pointer and size describe
    // `policy`, which outlives the call. This only fails without desktop composition, which
    // every Windows since 8 has, so the result is ignored.
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd(window),
            DWMWA_NCRENDERING_POLICY,
            std::ptr::from_ref(&policy).cast(),
            u32::try_from(size_of::<DWMNCRENDERINGPOLICY>()).expect("an enum is four bytes"),
        )
    };
}

pub fn is_minimized(window: &Window) -> bool {
    // SAFETY: the handle belongs to a live GPUI window.
    unsafe { IsIconic(hwnd(window)) }.as_bool()
}

fn set(window: &Window, command: SHOW_WINDOW_CMD) {
    // Async, because we're called while GPUI holds the app: a synchronous ShowWindow would run
    // the window's message handler inside that, and GPUI would drop the messages and frames.
    // SAFETY: the handle belongs to a live GPUI window. The return value is the previous
    // visibility, not an error.
    let _ = unsafe { ShowWindowAsync(hwnd(window), command) };
}

fn hwnd(window: &Window) -> HWND {
    let handle = HasWindowHandle::window_handle(window).expect("a GPUI window has a native handle");
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        unreachable!("Windows windows have Win32 handles");
    };
    HWND(handle.hwnd.get() as *mut _)
}
