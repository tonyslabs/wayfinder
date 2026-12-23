//! What Wayfinder asks of the operating system, in one place.
//!
//! The rest of the library holds the logic and the safety rules; here are the calls that touch
//! the desktop. What is not written yet returns [`not_yet`]'s error and never reports success:
//! windows and controls are phase 2, capture, overlay and hotkeys phase 3, and input, media,
//! voice, tray, settings window and autostart phase 5 (see `docs/LINUX.md`).

pub mod a11y;
pub mod audio;
pub mod capture;
pub mod desktop;
pub mod hotkey;
pub mod input;
pub mod media;
pub mod overlay;
pub mod process;
pub mod secrets;
pub mod shell;
#[cfg(test)]
mod test_server;

use anyhow::{Result, anyhow};

/// The error of a function not yet written for Linux.
pub fn not_yet<T>(what: &str) -> Result<T> {
    Err(anyhow!("{what}: not yet on Linux"))
}
