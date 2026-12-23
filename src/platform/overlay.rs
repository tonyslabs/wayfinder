//! Click-through, always-on-top windows with transparency per pixel (X11 ARGB and XShape).

use anyhow::Result;
use tiny_skia::Pixmap;

use super::not_yet;
use crate::uia::Rect;

/// One of the overlay's windows, destroyed when dropped.
#[derive(Debug)]
pub struct Surface {
    _private: (),
}

impl Surface {
    /// A hidden window; `visible_to_capture` lets screenshots see it.
    pub fn create(_visible_to_capture: bool) -> Result<Self> {
        not_yet("drawing on the screen")
    }

    /// Puts a premultiplied RGBA pixmap on it at (left, top), and shows it on top.
    pub fn present(&mut self, _pixmap: &Pixmap, _left: i32, _top: i32) -> Result<()> {
        not_yet("drawing on the screen")
    }

    pub fn hide(&mut self) {}
}

/// The whole monitor showing `rect`, the part of it free of panels, and its scale.
pub fn monitor_for(rect: &Rect) -> (Rect, Rect, f32) {
    (*rect, *rect, 1.0)
}
