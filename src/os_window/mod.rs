//! Hiding and showing native windows, which GPUI has no API for. A hidden window costs nothing,
//! while GPUI keeps working for a minimized one and leaks memory for every window it destroys,
//! so the app's windows are created once and hidden instead of closed or minimized.

use gpui_kit::{App, Window};

#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
mod platform;

pub use platform::{
    can_hide, frameless, hide, is_minimized, move_resize, move_resize_and_show_inactive, move_to,
    move_to_and_show_inactive, no_activate, place_menu_and_show, rect, release_idle_memory,
    resizable, set_click_through, show, show_inactive,
};

/// Hides `window` when the display backend supports withdrawing windows (returning `true`), or
/// closes it on backends that cannot hide (native Wayland, returning `false`) so overlays disappear
/// cleanly and are recreated on next use.
pub fn hide_or_remove(window: &mut Window, cx: &App) -> bool {
    if can_hide(window) {
        hide(window, cx);
        true
    } else {
        window.remove_window();
        false
    }
}

/// Whether [`set_click_through`] is implemented on this platform.
pub const CLICK_THROUGH_SUPPORTED: bool = cfg!(windows);

/// A screen rectangle in physical pixels, matching Win32's half-open `[left, right) x [top, bottom)`
/// convention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl PhysicalRect {
    #[must_use]
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    #[must_use]
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }

    #[must_use]
    pub fn intersects(&self, other: Self) -> bool {
        self.left.max(other.left) < self.right.min(other.right)
            && self.top.max(other.top) < self.bottom.min(other.bottom)
    }
}

#[cfg(test)]
mod tests {
    use super::PhysicalRect;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> PhysicalRect {
        PhysicalRect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn intersects_handles_overlap_touching_disjoint_negative_and_empty() {
        let base = rect(0, 0, 100, 50);
        assert_eq!(base.width(), 100);
        assert_eq!(base.height(), 50);

        // Partial overlap and containment.
        assert!(base.intersects(rect(50, 25, 150, 75)));
        assert!(base.intersects(rect(10, 10, 20, 20)));

        // Touching edges do not overlap in half-open coordinates.
        assert!(!base.intersects(rect(100, 0, 200, 50)));
        assert!(!base.intersects(rect(0, 50, 100, 100)));

        // Completely separate.
        assert!(!base.intersects(rect(200, 200, 300, 250)));

        // Negative coordinates (monitors left of or above the primary display).
        assert!(rect(-200, -100, -50, 10).intersects(rect(-100, -20, 20, 40)));

        // Empty rectangle inside `base` has zero area and does not intersect.
        assert!(!base.intersects(rect(10, 10, 10, 20)));
        assert!(!base.intersects(rect(10, 10, 20, 10)));
    }
}
