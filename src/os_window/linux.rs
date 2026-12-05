use gpui_kit::{Pixels, Size, Window};

use super::PhysicalRect;

// TODO(M1 Linux): unmap and map the X11 window, so it leaves the taskbar and stops drawing while
// hidden. Until then the window is only minimized.
pub fn hide(window: &Window) {
    window.minimize_window();
}

pub fn show(_: &Window) {}

pub fn show_inactive(_: &Window) {}

pub fn frameless(_: &Window) {}

// TODO(M2): non-activating overlay and physical positioning on X11/Wayland.
pub fn no_activate(_: &Window) {}

#[must_use]
pub fn rect(_: &Window) -> Option<PhysicalRect> {
    None
}

pub fn move_to(_: &Window, _: i32, _: i32) {}

pub fn move_resize(_: &Window, _: i32, _: i32, _: i32, _: i32) {}

pub fn resizable(_: &Window) {}

pub fn set_click_through(_: &Window, _: bool) {}

pub fn release_idle_memory() {}

pub fn is_minimized(_: &Window) -> bool {
    false
}

// The tray reports no clicks on Linux, so its own menu, which this places, never opens there.
pub fn place_menu(_: &Window, _: Size<Pixels>) {}
