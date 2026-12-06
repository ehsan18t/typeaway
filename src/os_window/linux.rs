use std::cell::RefCell;

use gpui_kit::{App, Pixels, Size, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use x11rb::connection::Connection as _;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{
    ConnectionExt as _, EventMask, UNMAP_NOTIFY_EVENT, UnmapNotifyEvent,
};
use x11rb::rust_connection::RustConnection;

use super::PhysicalRect;

thread_local! {
    static X11: RefCell<Option<(RustConnection, u32)>> = const { RefCell::new(None) };
}

/// Whether [`hide`] can actually withdraw this window (true on X11, false on native Wayland).
#[must_use]
pub fn can_hide(window: &Window) -> bool {
    xid(window).is_some()
}

/// Hides the window and, for WM-managed windows, withdraws it from the taskbar.
pub fn hide(window: &Window, _: &App) {
    let Some(xid) = xid(window) else {
        return;
    };
    with_x11(|conn, root| {
        let override_redirect = conn.get_window_attributes(xid)?.reply()?.override_redirect;
        conn.unmap_window(xid)?;
        if !override_redirect {
            // ICCCM §4.1.4: tell the window manager the window is withdrawn, not merely unmapped.
            let event = UnmapNotifyEvent {
                response_type: UNMAP_NOTIFY_EVENT,
                sequence: 0,
                event: root,
                window: xid,
                from_configure: false,
            };
            conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            )?;
        }
        conn.flush()?;
        Ok(())
    });
}

pub fn show(window: &Window, _: &App) {
    map(window);
    window.activate_window();
}

/// Shows the window without taking focus (`override_redirect` popups don't steal focus on map).
pub fn show_inactive(window: &Window, _: &App) {
    map(window);
}

fn map(window: &Window) {
    let Some(xid) = xid(window) else {
        return;
    };
    with_x11(|conn, _root| {
        conn.map_window(xid)?;
        conn.flush()?;
        Ok(())
    });
}

fn xid(window: &Window) -> Option<u32> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Xcb(xcb) => Some(xcb.window.get()),
        RawWindowHandle::Xlib(xlib) => u32::try_from(xlib.window).ok().filter(|&id| id != 0),
        _ => None,
    }
}

fn with_x11(mut op: impl FnMut(&RustConnection, u32) -> Result<(), ReplyError>) {
    X11.with_borrow_mut(|slot| {
        let was_cached = slot.is_some();
        let Some(Err(err)) = try_x11(slot, &mut op) else {
            return;
        };
        *slot = None;
        if !was_cached {
            tracing::debug!(error = %err, "x11 window operation failed");
            return;
        }
        tracing::debug!(error = %err, "cached x11 connection failed; retrying");
        if let Some(Err(err)) = try_x11(slot, &mut op) {
            *slot = None;
            tracing::debug!(error = %err, "x11 window operation failed after reconnect");
        }
    });
}

fn try_x11(
    slot: &mut Option<(RustConnection, u32)>,
    op: &mut impl FnMut(&RustConnection, u32) -> Result<(), ReplyError>,
) -> Option<Result<(), ReplyError>> {
    let (conn, root) = connect(slot)?;
    Some(op(conn, root))
}

fn connect(slot: &mut Option<(RustConnection, u32)>) -> Option<(&RustConnection, u32)> {
    if slot.is_none() {
        match x11rb::connect(None) {
            Ok((conn, screen)) => {
                let root = conn.setup().roots[screen].root;
                *slot = Some((conn, root));
            }
            Err(err) => {
                tracing::debug!(error = %err, "x11rb connection unavailable");
                return None;
            }
        }
    }
    slot.as_ref().map(|(conn, root)| (conn, *root))
}

pub fn frameless(_: &Window) {}

// TODO(M2): non-activating overlay and physical positioning on X11/Wayland.
pub fn no_activate(_: &Window) {}

#[must_use]
pub fn rect(_: &Window) -> Option<PhysicalRect> {
    None
}

pub fn move_to(_: &Window, _: i32, _: i32, _: &App) {}

pub fn move_to_and_show_inactive(window: &Window, _: i32, _: i32, cx: &App) {
    show_inactive(window, cx);
}

pub fn move_resize(_: &Window, _: i32, _: i32, _: i32, _: i32, _: &App) {}

pub fn move_resize_and_show_inactive(window: &Window, _: i32, _: i32, _: i32, _: i32, cx: &App) {
    show_inactive(window, cx);
}

pub fn resizable(_: &Window) {}

pub fn set_click_through(_: &Window, _: bool) {}

pub fn release_idle_memory() {}

pub fn is_minimized(_: &Window) -> bool {
    false
}

// The tray reports no clicks on Linux, so its own menu, which this places, never opens there.
pub fn place_menu_and_show(window: &Window, _: Size<Pixels>, cx: &App) {
    show(window, cx);
}
