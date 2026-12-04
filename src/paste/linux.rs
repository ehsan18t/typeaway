use arboard::{Clipboard, SetExtLinux as _};
use enigo::Key;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, KeyButMask};

/// Sets the clipboard with the hint clipboard managers use to keep entries out of their history.
pub fn set_unrecorded(clipboard: &mut Clipboard, text: &str) -> Result<(), arboard::Error> {
    clipboard.set().exclude_from_history().text(text)
}

// TODO(M2): Wayland can't report the focused window; this only sees XWayland windows.
pub fn focused_window() -> Option<usize> {
    let (connection, screen) = match x11rb::connect(None) {
        Ok(conn) => conn,
        Err(err) => {
            tracing::debug!(error = %err, "x11rb connection unavailable");
            return None;
        }
    };
    let root = connection.setup().roots[screen].root;
    let active = connection
        .intern_atom(true, b"_NET_ACTIVE_WINDOW")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let reply = connection
        .get_property(false, root, active, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    reply
        .value32()?
        .next()
        .filter(|&window| window != x11rb::NONE)
        .and_then(|window| window.try_into().ok())
}

pub fn modifiers_held() -> bool {
    let (connection, screen) = match x11rb::connect(None) {
        Ok(conn) => conn,
        Err(err) => {
            tracing::debug!(error = %err, "x11rb connection unavailable");
            return false;
        }
    };
    let root = connection.setup().roots[screen].root;
    let Ok(cookie) = connection.query_pointer(root) else {
        return false;
    };
    let Ok(reply) = cookie.reply() else {
        return false;
    };
    let modifiers = KeyButMask::SHIFT | KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4;
    u16::from(reply.mask & modifiers) != 0
}

pub fn paste_key() -> Key {
    Key::Unicode('v')
}

pub fn foreground_is_elevated() -> bool {
    false
}
