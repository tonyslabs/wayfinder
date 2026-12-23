//! Secrets, the clipboard and the console.

use std::io::IsTerminal;

use anyhow::{Context, Result, bail};

use super::not_yet;

/// The secret kept under `target`.
pub fn read(_target: &str) -> Option<String> {
    None
}

pub fn write(_target: &str, _secret: &str) -> Result<()> {
    not_yet("saving a key")
}

/// Whether there was one to delete.
pub fn delete(_target: &str) -> bool {
    false
}

/// The clipboard's text when `wanted` says so; the clipboard is then emptied.
pub fn take_clipboard(_wanted: fn(&str) -> bool) -> Option<String> {
    None
}

/// One line from the console without showing it.
pub fn read_hidden_line() -> Result<String> {
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    let mut before: libc::termios = unsafe { std::mem::zeroed() };
    if terminal {
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut before) } != 0 {
            bail!("the console's echo cannot be turned off");
        }
        let mut quiet = before;
        quiet.c_lflag &= !libc::ECHO;
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &quiet) } != 0 {
            bail!("the console's echo cannot be turned off");
        }
    }
    let mut line = String::new();
    let read = stdin.read_line(&mut line);
    if terminal {
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &before) };
    }
    read.context("reading the key")?;
    eprintln!();
    Ok(line.trim().to_string())
}
