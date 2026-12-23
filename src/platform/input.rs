//! The keyboard and the mouse: sending (XTEST) and watching them.
//!
//! What is sent must be marked as Wayfinder's own (`act::OWN_INPUT`), and what is watched must
//! say whether a program sent it: the safety gate confirms only on the user's own input.

use anyhow::Result;

use super::not_yet;

/// An event to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// A key by its `act::Key` code.
    Key { key: u16, up: bool },
    /// A character, as a UTF-16 unit, whatever the keyboard layout.
    Unit { unit: u16, up: bool },
    /// The pointer moves to a point of the screen.
    Move { x: i32, y: i32 },
    /// The left button at a point of the screen.
    Button { x: i32, y: i32, up: bool },
}

pub fn send(_inputs: &[Input]) -> Result<()> {
    not_yet("sending keys and clicks")
}

/// Where the pointer is.
pub fn pointer() -> Option<(i32, i32)> {
    None
}

/// Whether a key is down now.
pub fn is_down(_key: u16) -> bool {
    false
}

/// A key the user or a program pressed or let go.
#[derive(Debug, Clone, Copy)]
pub struct KeyPress {
    pub key: u16,
    pub down: bool,
    /// Milliseconds on a clock that goes around.
    pub time: u32,
    /// Sent by a program.
    pub injected: bool,
    /// What the program marked it with.
    pub mark: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Move,
    LeftDown,
    OtherDown,
    Wheel,
    Other,
}

#[derive(Debug, Clone, Copy)]
pub struct Mouse {
    pub kind: MouseKind,
    pub x: i32,
    pub y: i32,
    pub injected: bool,
}

/// A watch on the keyboard or the mouse, ended when dropped.
#[derive(Debug)]
pub struct Hook {
    _private: (),
}

/// Calls `on` for each key, on the thread that asked; `true` keeps the key from the app.
pub fn watch_keyboard(_on: fn(KeyPress) -> bool) -> Result<Hook> {
    not_yet("watching the keyboard")
}

/// Calls `on` for each movement and button of the mouse, on the thread that asked.
pub fn watch_mouse(_on: fn(Mouse)) -> Result<Hook> {
    not_yet("watching the mouse")
}
