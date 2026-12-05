#![allow(unsafe_code)]

use gpui_kit::{Pixels, Size, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMNCRENDERINGPOLICY, DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, ScreenToClient,
};
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, GWL_EXSTYLE, GetCursorPos, GetWindowLongPtrW, GetWindowRect, HTBOTTOM,
    HTBOTTOMLEFT, HTBOTTOMRIGHT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, IsIconic,
    LWA_ALPHA, MA_NOACTIVATE, PostMessageW, SHOW_WINDOW_CMD, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowPos, ShowWindowAsync, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCDESTROY,
    WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_SETCURSOR, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TRANSPARENT,
};

use super::PhysicalRect;

const NO_ACTIVATE_SUBCLASS_ID: usize = 1;
const RESIZE_SUBCLASS_ID: usize = 2;
/// Width of the invisible grab band along each edge, in physical pixels.
const RESIZE_BORDER: i32 = 8;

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

/// Keeps clicks on the window from stealing focus from the app the user is typing in.
pub fn no_activate(window: &Window) {
    let handle = hwnd(window);
    #[allow(
        clippy::cast_possible_wrap,
        reason = "WS_EX_NOACTIVATE is 0x0800_0000, well within signed 32-bit range"
    )]
    let no_activate_bit = WS_EX_NOACTIVATE.0 as isize;
    // SAFETY: `handle` belongs to a live GPUI window. Setting `WS_EX_NOACTIVATE` and installing a
    // subclass callback that removes itself on `WM_NCDESTROY` are valid operations on our window.
    unsafe {
        let ex_style = GetWindowLongPtrW(handle, GWL_EXSTYLE);
        SetWindowLongPtrW(handle, GWL_EXSTYLE, ex_style | no_activate_bit);
        let _ = SetWindowSubclass(handle, Some(no_activate_proc), NO_ACTIVATE_SUBCLASS_ID, 0);
    }
}

/// Lets the window be resized by dragging its edges and corners, which GPUI offers only for
/// windows with a title bar.
pub fn resizable(window: &Window) {
    // SAFETY: `handle` belongs to a live GPUI window, and the subclass removes itself on
    // `WM_NCDESTROY`.
    unsafe {
        let _ = SetWindowSubclass(hwnd(window), Some(resize_proc), RESIZE_SUBCLASS_ID, 0);
    }
}

/// Lets clicks fall through the window to whatever is underneath, or catches them again.
pub fn set_click_through(window: &Window, on: bool) {
    let handle = hwnd(window);
    #[allow(
        clippy::cast_possible_wrap,
        reason = "both styles are below 0x8000_0000, well within signed range"
    )]
    let bits = (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize;
    // SAFETY: `handle` belongs to a live GPUI window. Windows hit-tests through a window only when
    // it is both layered and transparent, and shows a layered window only once its attributes are
    // set; full opacity leaves the drawing to GPUI.
    unsafe {
        let ex_style = GetWindowLongPtrW(handle, GWL_EXSTYLE);
        let ex_style = if on {
            ex_style | bits
        } else {
            ex_style & !bits
        };
        SetWindowLongPtrW(handle, GWL_EXSTYLE, ex_style);
        if on {
            let _ = SetLayeredWindowAttributes(handle, COLORREF(0), u8::MAX, LWA_ALPHA);
        }
    }
}

/// Returns the window's screen rectangle in physical pixels.
#[must_use]
pub fn rect(window: &Window) -> Option<PhysicalRect> {
    let mut bounds = RECT::default();
    // SAFETY: the handle belongs to a live GPUI window and `bounds` is a valid out pointer.
    unsafe { GetWindowRect(hwnd(window), &raw mut bounds) }.ok()?;
    Some(PhysicalRect {
        left: bounds.left,
        top: bounds.top,
        right: bounds.right,
        bottom: bounds.bottom,
    })
}

/// Moves the window to `(x, y)` in physical pixels, clamped to the nearest monitor's work area.
pub fn move_to(window: &Window, x: i32, y: i32) {
    if let Some(current) = rect(window) {
        move_resize(window, x, y, current.width(), current.height());
    }
}

/// Moves and sizes the window in physical pixels, kept inside the nearest monitor's work area.
pub fn move_resize(window: &Window, x: i32, y: i32, width: i32, height: i32) {
    let center = POINT {
        x: x.saturating_add(width / 2),
        y: y.saturating_add(height / 2),
    };
    let Some(area) = work_area(center) else {
        return;
    };
    let width = width.min(area.right - area.left);
    let height = height.min(area.bottom - area.top);
    let x = x.clamp(area.left, area.right - width);
    let y = y.clamp(area.top, area.bottom - height);
    // Async for the same reason as `set`. SAFETY: the handle belongs to a live GPUI window; a
    // failed move only leaves the window where it was.
    let _ = unsafe {
        SetWindowPos(
            hwnd(window),
            None,
            x,
            y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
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
    let Some(area) = work_area(cursor) else {
        return;
    };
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

fn work_area(point: POINT) -> Option<RECT> {
    // SAFETY: MonitorFromPoint takes a point by value and always returns a monitor with this flag.
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: u32::try_from(size_of::<MONITORINFO>()).expect("a struct is a few bytes"),
        ..MONITORINFO::default()
    };
    // SAFETY: `info` is a valid MONITORINFO with its size set, as the call requires.
    unsafe { GetMonitorInfoW(monitor, &raw mut info) }
        .as_bool()
        .then_some(info.rcWork)
}

unsafe extern "system" fn no_activate_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    match msg {
        #[allow(clippy::cast_possible_wrap, reason = "MA_NOACTIVATE is 3")]
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCDESTROY => {
            // SAFETY: `hwnd` is the subclassed window being destroyed; removing this subclass on
            // `WM_NCDESTROY` is required by `SetWindowSubclass`.
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(no_activate_proc), NO_ACTIVATE_SUBCLASS_ID);
                DefSubclassProc(hwnd, msg, wparam, lparam)
            }
        }
        // SAFETY: forwards unhandled messages to the next handler in `hwnd`'s subclass chain.
        _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn resize_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _subclass_id: usize,
    _ref_data: usize,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => match edge_at(hwnd, lparam) {
            #[allow(clippy::cast_possible_wrap, reason = "hit-test codes are small")]
            Some(edge) => LRESULT(edge as isize),
            // SAFETY: forwards the message to the next handler in `hwnd`'s subclass chain.
            None => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
        },
        // GPUI would take a press or cursor on an edge for its own; Windows' default handling runs
        // the native resize loop and shows the resize cursors.
        WM_NCLBUTTONDOWN | WM_SETCURSOR if is_edge(hit_code(msg, wparam, lparam)) => {
            // SAFETY: plain default handling of a message Windows sent to `hwnd`.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_NCDESTROY => {
            // SAFETY: `hwnd` is the subclassed window being destroyed; removing this subclass on
            // `WM_NCDESTROY` is required by `SetWindowSubclass`.
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(resize_proc), RESIZE_SUBCLASS_ID);
                DefSubclassProc(hwnd, msg, wparam, lparam)
            }
        }
        // SAFETY: forwards unhandled messages to the next handler in `hwnd`'s subclass chain.
        _ => unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) },
    }
}

/// The hit-test code a message carries: in `wparam` for a press, in `lparam`'s low word for a
/// cursor request.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "hit-test codes are small and fit in the low word"
)]
fn hit_code(msg: u32, wparam: WPARAM, lparam: LPARAM) -> u32 {
    if msg == WM_NCLBUTTONDOWN {
        wparam.0 as u32
    } else {
        u32::from(lparam.0 as u16)
    }
}

fn is_edge(hit: u32) -> bool {
    (HTLEFT..=HTBOTTOMRIGHT).contains(&hit)
}

/// The resize edge or corner under the screen point in `lparam`, if any.
fn edge_at(hwnd: HWND, lparam: LPARAM) -> Option<u32> {
    let mut bounds = RECT::default();
    // SAFETY: `hwnd` is a live window and `bounds` is a valid out pointer.
    unsafe { GetWindowRect(hwnd, &raw mut bounds) }.ok()?;
    #[allow(
        clippy::cast_possible_truncation,
        reason = "screen coordinates are packed as signed 16-bit words"
    )]
    let (x, y) = (
        i32::from(lparam.0 as i16),
        i32::from((lparam.0 >> 16) as i16),
    );
    let left = x < bounds.left + RESIZE_BORDER;
    let right = x >= bounds.right - RESIZE_BORDER;
    let top = y < bounds.top + RESIZE_BORDER;
    let bottom = y >= bounds.bottom - RESIZE_BORDER;
    Some(match (left, right, top, bottom) {
        (true, _, true, _) => HTTOPLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, ..) => HTLEFT,
        (_, true, ..) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        (.., true) => HTBOTTOM,
        _ => return None,
    })
}

fn hwnd(window: &Window) -> HWND {
    let handle = HasWindowHandle::window_handle(window).expect("a GPUI window has a native handle");
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        unreachable!("Windows windows have Win32 handles");
    };
    HWND(handle.hwnd.get() as *mut _)
}
