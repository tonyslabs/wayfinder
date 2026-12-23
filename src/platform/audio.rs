//! Playing sound, the system's voices and what the microphones are.

use anyhow::Result;

use super::not_yet;

/// Plays a WAV held in memory, cutting off what was playing. With `wait`, returns at its end.
pub fn play(_wav: &[u8], _wait: bool) -> Result<()> {
    not_yet("playing sound")
}

/// Stops what is playing.
pub fn stop() {}

/// The voices installed: (name, language tag).
pub fn voices() -> Result<Vec<(String, String)>> {
    not_yet("the system's voices")
}

/// A sentence in the installed voice `name`, as WAV.
pub fn synthesize(_text: &str, _name: &str, _rate: f32) -> Result<Vec<u8>> {
    not_yet("the system's voices")
}

/// The microphones, the default one first: each one's name and the bus it is on.
pub fn capture_endpoints() -> Result<Vec<(String, String)>> {
    not_yet("reading the microphones' buses")
}
