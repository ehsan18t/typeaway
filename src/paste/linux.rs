use std::cell::RefCell;

use arboard::{Clipboard, SetExtLinux as _};
use enigo::Key;
use x11rb::connection::Connection as _;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, KeyButMask};
use x11rb::rust_connection::RustConnection;

struct X11Conn {
    conn: RustConnection,
    root: u32,
    active_window: Option<u32>,
}

thread_local! {
    static X11: RefCell<Option<X11Conn>> = const { RefCell::new(None) };
}

/// Sets the clipboard with the hint clipboard managers use to keep entries out of their history.
pub fn set_unrecorded(clipboard: &mut Clipboard, text: &str) -> Result<(), arboard::Error> {
    clipboard.set().exclude_from_history().text(text)
}

// TODO(M2): Wayland can't report the focused window; this only sees XWayland windows.
pub fn focused_window() -> Option<usize> {
    with_x11(|x11| {
        let Some(active) = active_window_atom(x11)? else {
            return Ok(None);
        };
        let reply = x11
            .conn
            .get_property(false, x11.root, active, AtomEnum::WINDOW, 0, 1)?
            .reply()?;
        let window = reply
            .value32()
            .and_then(|mut values| values.next())
            .filter(|&window| window != x11rb::NONE)
            .and_then(|window| window.try_into().ok());
        Ok(window)
    })
    .flatten()
}

pub fn modifiers_held() -> bool {
    with_x11(|x11| {
        let reply = x11.conn.query_pointer(x11.root)?.reply()?;
        let modifiers =
            KeyButMask::SHIFT | KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4;
        Ok(u16::from(reply.mask & modifiers) != 0)
    })
    .unwrap_or(false)
}

pub fn paste_key() -> Key {
    Key::Unicode('v')
}

pub fn foreground_is_elevated() -> bool {
    false
}

fn active_window_atom(x11: &mut X11Conn) -> Result<Option<u32>, ReplyError> {
    if let Some(atom) = x11.active_window {
        return Ok(Some(atom));
    }
    let atom = x11
        .conn
        .intern_atom(true, b"_NET_ACTIVE_WINDOW")?
        .reply()?
        .atom;
    if atom == x11rb::NONE {
        return Ok(None);
    }
    x11.active_window = Some(atom);
    Ok(Some(atom))
}

fn with_x11<T>(mut op: impl FnMut(&mut X11Conn) -> Result<T, ReplyError>) -> Option<T> {
    X11.with_borrow_mut(|slot| {
        let was_cached = slot.is_some();
        match try_x11(slot, &mut op)? {
            Ok(value) => Some(value),
            Err(err) => {
                *slot = None;
                if !was_cached {
                    tracing::debug!(error = %err, "x11 query failed");
                    return None;
                }
                tracing::debug!(error = %err, "cached x11 connection failed; retrying");
                match try_x11(slot, &mut op)? {
                    Ok(value) => Some(value),
                    Err(err) => {
                        *slot = None;
                        tracing::debug!(error = %err, "x11 query failed after reconnect");
                        None
                    }
                }
            }
        }
    })
}

fn try_x11<T>(
    slot: &mut Option<X11Conn>,
    op: &mut impl FnMut(&mut X11Conn) -> Result<T, ReplyError>,
) -> Option<Result<T, ReplyError>> {
    let x11 = connect(slot)?;
    Some(op(x11))
}

fn connect(slot: &mut Option<X11Conn>) -> Option<&mut X11Conn> {
    if slot.is_none() {
        match x11rb::connect(None) {
            Ok((conn, screen)) => {
                let root = conn.setup().roots[screen].root;
                *slot = Some(X11Conn {
                    conn,
                    root,
                    active_window: None,
                });
            }
            Err(err) => {
                tracing::debug!(error = %err, "x11rb connection unavailable");
                return None;
            }
        }
    }
    slot.as_mut()
}
