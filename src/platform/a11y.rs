//! The controls of a window (to be written with AT-SPI).
//!
//! Control types are the numeric ids `uia::kind_name` names; the AT-SPI roles are to be mapped
//! to them.

use std::time::Duration;

use anyhow::Result;

use super::not_yet;
use crate::uia::Rect;

/// A control as the toolkit describes it, before Wayfinder's own rules (`uia`).
#[derive(Debug, Clone, Default)]
pub struct Node {
    pub name: String,
    pub control_type: i32,
    /// What its toolkit calls its type, for one with no name.
    pub kind_label: String,
    pub rect: Rect,
    pub offscreen: bool,
    /// Whether it is a password field; `None` when the toolkit does not say.
    pub password: Option<bool>,
    /// Its text, when it gives one.
    pub text: Option<String>,
}

/// A live control, to act on. There is none until the tree can be read.
#[derive(Debug, Clone)]
pub struct Control {
    _private: (),
}

/// An area that scrolls up and down.
#[derive(Debug, Clone)]
pub struct Scroller {
    _private: (),
}

/// What a control may be asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    Invoke,
    Select,
    Toggle,
    Expand,
    Collapse,
    DefaultAction,
}

/// What a control answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Done,
    /// No answer in time: it has the request.
    TimedOut,
    Failed,
}

/// The whole tree of a window in one call.
pub fn read_tree(_window: isize, _limit: Duration) -> Result<Vec<Node>> {
    not_yet("reading the window's controls")
}

/// The tree read control by control, at most `most` controls for `time`. A control met again
/// is skipped with all it holds.
pub fn read_tree_live(_window: isize, _most: usize, _time: Duration) -> Result<Vec<Node>> {
    not_yet("reading the window's controls")
}

/// The control with the keyboard focus.
pub fn focused() -> Result<Node> {
    not_yet("reading the control with the keyboard focus")
}

/// The control at a point of the screen, and its top-level window.
pub fn element_at(_x: i32, _y: i32) -> Result<(Node, isize)> {
    not_yet("reading the control under the pointer")
}

/// The controls of `window` with this type and, when not empty, this exact name.
pub fn find_all(
    _window: isize,
    _control_type: i32,
    _name: &str,
    _limit: Duration,
) -> Result<Vec<Control>> {
    not_yet("finding a control")
}

impl Control {
    pub fn rect(&self) -> Option<Rect> {
        None
    }

    /// Whether it is a password field; `None` when the toolkit does not say.
    pub fn password(&self) -> Option<bool> {
        None
    }

    /// Whether it is in a web page or a web-view app.
    pub fn is_web(&self) -> bool {
        false
    }

    /// Whether it says it takes several lines.
    pub fn is_multiline(&self) -> bool {
        false
    }

    pub fn ask(&self, _what: Ask) -> Answer {
        Answer::Failed
    }

    /// Whether it opens and is closed now; `None` when it does not open.
    pub fn is_collapsed(&self) -> Option<bool> {
        None
    }

    /// Its whole text, when it can be read.
    pub fn value(&self) -> Option<String> {
        None
    }

    /// Whether its text can be replaced.
    pub fn is_writable(&self) -> bool {
        false
    }

    pub fn set_value(&self, _text: &str) -> Answer {
        Answer::Failed
    }

    /// Adds `text` at its end without keys; `false` when nothing was added.
    pub fn append(&self, _text: &str) -> bool {
        false
    }

    pub fn focus(&self) -> Result<()> {
        not_yet("focusing a control")
    }

    /// The control or the nearest of its containers that scrolls.
    pub fn scrollable_around(&self) -> Option<Scroller> {
        None
    }
}

/// The areas of a window that scroll, with where they are.
pub fn scrollables(_window: isize, _limit: Duration) -> Result<Vec<(Rect, Scroller)>> {
    not_yet("finding what scrolls")
}

impl Scroller {
    pub fn scroll(&self, _down: bool) -> Answer {
        Answer::Failed
    }
}
