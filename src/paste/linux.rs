use arboard::{Clipboard, SetExtLinux as _};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};

/// Sets the clipboard with the hint clipboard managers use to keep entries out of their history.
pub fn set_unrecorded(clipboard: &mut Clipboard, text: &str) -> Result<(), arboard::Error> {
    clipboard.set().exclude_from_history().text(text)
}

// TODO(M2): Wayland can't report the focused window; this only sees XWayland windows.
pub fn focused_window() -> Option<usize> {
    let (connection, screen) = x11rb::connect(None).ok()?;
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
        .and_then(|window| window.try_into().ok())
}
