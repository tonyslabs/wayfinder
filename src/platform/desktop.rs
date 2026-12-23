//! The top-level windows (to be written with EWMH).

use anyhow::Result;

use super::not_yet;
use crate::uia::{ForegroundWindow, Rect, Surface};

/// A window that shows on screen, as the window system tells of it.
#[derive(Debug, Clone)]
pub struct OnScreen {
    pub window: ForegroundWindow,
    pub surface: Surface,
    /// One the user can switch to (in the taskbar and Alt+Tab).
    pub switchable: bool,
}

/// The window with the keyboard.
pub fn foreground() -> Result<ForegroundWindow> {
    not_yet("reading the window in front")
}

/// A window by its handle.
pub fn describe(_window: isize) -> Result<ForegroundWindow> {
    not_yet("reading a window")
}

/// Every window that shows on screen, front first.
pub fn on_screen() -> Result<Vec<OnScreen>> {
    not_yet("listing the windows")
}

/// The window that owns `window` (a dialog's parent).
pub fn owner(_window: isize) -> Option<isize> {
    None
}

/// Whether a window still exists. `false` until it can be asked: nothing is done in it.
pub fn exists(_window: isize) -> bool {
    false
}

/// Where a window is now.
pub fn rect(_window: isize) -> Option<Rect> {
    None
}

/// The top-level window at a point of the screen.
pub fn window_at(_x: i32, _y: i32) -> Option<isize> {
    None
}

/// Fails for a window that stopped answering.
pub fn check_responding(_window: isize) -> Result<()> {
    not_yet("asking whether a window responds")
}

/// Brings a window to the front; whether it is there.
pub fn bring_to_front(_window: isize) -> bool {
    false
}
