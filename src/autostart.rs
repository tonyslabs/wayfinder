//! "Start with the session": whether Wayfinder runs at sign-in.

use anyhow::Result;

use crate::platform::shell;

/// The command run at sign-in: this program, quoted.
pub fn command() -> Result<String> {
    Ok(format!("\"{}\"", std::env::current_exe()?.display()))
}

/// Whether this very program starts at sign-in.
pub fn is_enabled() -> bool {
    shell::autostart_command().is_some_and(|stored| command().is_ok_and(|c| stored == c))
}

pub fn set(enabled: bool) -> Result<()> {
    shell::set_autostart(if enabled { Some(command()?) } else { None })
}
