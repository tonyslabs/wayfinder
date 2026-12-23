//! Pictures of windows (XComposite) and of the screen.

use anyhow::Result;

use super::not_yet;
use crate::capture::Image;
use crate::uia::Rect;

/// What the window paints inside `visible`, even when another window covers it.
pub fn window(_window: isize, _visible: Rect) -> Result<Image> {
    not_yet("taking a picture of a window")
}

/// What the screen shows in `rect`, without Wayfinder's own overlay.
pub fn screen(_rect: Rect) -> Result<Image> {
    not_yet("taking a picture of the screen")
}

/// The rectangles of the monitors, in any order.
pub fn monitors() -> Vec<Rect> {
    Vec::new()
}
