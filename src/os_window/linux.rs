use gpui_kit::{Pixels, Size, Window};

// TODO(M1 Linux): unmap and map the X11 window, so it leaves the taskbar and stops drawing while
// hidden. Until then the window is only minimized.
pub fn hide(window: &Window) {
    window.minimize_window();
}

pub fn show(_: &Window) {}

pub fn show_inactive(_: &Window) {}

pub fn frameless(_: &Window) {}

pub fn release_idle_memory() {}

pub fn is_minimized(_: &Window) -> bool {
    false
}

// The tray reports no clicks on Linux, so its own menu, which this places, never opens there.
pub fn place_menu(_: &Window, _: Size<Pixels>) {}
