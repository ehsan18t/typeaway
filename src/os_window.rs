//! Hiding and showing native windows, which GPUI has no API for. A hidden window costs nothing,
//! while GPUI keeps working for a minimized one and leaks memory for every window it destroys,
//! so the app's windows are created once and hidden instead of closed or minimized.

#[cfg_attr(windows, path = "os_window/windows.rs")]
#[cfg_attr(target_os = "linux", path = "os_window/linux.rs")]
mod platform;

pub use platform::{
    frameless, hide, is_minimized, place_menu, release_idle_memory, show, show_inactive,
};
