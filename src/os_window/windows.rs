#![allow(unsafe_code)]

use gpui_kit::{Pixels, Size, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMNCRENDERINGPOLICY, DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, ScreenToClient,
};
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, IsIconic, PostMessageW, SHOW_WINDOW_CMD, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, ShowWindowAsync,
    WM_MOUSEMOVE,
};

/// Hides the window and its taskbar button.
pub fn hide(window: &Window) {
    set(window, SW_HIDE);
}

pub fn show(window: &Window) {
    set(window, SW_SHOW);
    // GPUI learns where the pointer is only from mouse messages. A window hidden by a click on its
    // close button would come back with that button still hovered, so tell it where it really is.
    let mut pointer = POINT::default();
    // SAFETY: the handle belongs to a live GPUI window and `pointer` is a valid in-out pointer.
    // If either call fails, the window just keeps its old idea of the pointer.
    unsafe {
        if GetCursorPos(&raw mut pointer).is_ok()
            && ScreenToClient(hwnd(window), &raw mut pointer).as_bool()
        {
            #[allow(
                clippy::cast_sign_loss,
                clippy::cast_possible_truncation,
                clippy::cast_possible_wrap,
                reason = "MAKELPARAM packs each coordinate's low 16 bits, sign and all"
            )]
            let position = LPARAM(
                ((u32::from(pointer.y as u16) << 16) | u32::from(pointer.x as u16)) as isize,
            );
            let _ = PostMessageW(Some(hwnd(window)), WM_MOUSEMOVE, WPARAM(0), position);
        }
    }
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

/// Places a menu window, `size` big, at the mouse pointer: it starts at the pointer and rises from
/// it, moved left or up only as far as it takes to stay in the screen's work area.
pub fn place_menu(window: &Window, size: Size<Pixels>) {
    let mut cursor = POINT::default();
    // SAFETY: `cursor` is a valid out pointer for the call.
    if unsafe { GetCursorPos(&raw mut cursor) }.is_err() {
        return;
    }
    // SAFETY: MonitorFromPoint takes a point by value and always returns a monitor with this flag.
    let monitor = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: u32::try_from(size_of::<MONITORINFO>()).expect("a struct is a few bytes"),
        ..MONITORINFO::default()
    };
    // SAFETY: `info` is a valid MONITORINFO with its size set, as the call requires.
    if !unsafe { GetMonitorInfoW(monitor, &raw mut info) }.as_bool() {
        return;
    }
    let area = info.rcWork;
    let scale = window.scale_factor();
    #[allow(
        clippy::cast_possible_truncation,
        reason = "a window is a few hundred pixels across"
    )]
    let physical = |length: Pixels| (f32::from(length) * scale).round() as i32;
    let (width, height) = (physical(size.width), physical(size.height));
    let x = cursor
        .x
        .clamp(area.left, (area.right - width).max(area.left));
    let y = (cursor.y - height).clamp(area.top, (area.bottom - height).max(area.top));
    // Async for the same reason as `set`. SAFETY: the handle belongs to a live GPUI window; a
    // failed move only leaves the window where it was.
    let _ = unsafe {
        SetWindowPos(
            hwnd(window),
            None,
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
    };
}

/// Hands the memory the app isn't touching back to Windows. A tray app spends most of its time
/// idle, and Windows otherwise keeps the hidden windows' pages counted against it; the few that
/// are needed again come back on their own.
pub fn release_idle_memory() {
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing. Failing only leaves
    // the memory where it was.
    let _ = unsafe { K32EmptyWorkingSet(GetCurrentProcess()) };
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
