//! The media players (MPRIS) and the volume.

use std::time::Duration;

use anyhow::Result;

use super::not_yet;
use crate::media::Repeat;

/// A player's session.
#[derive(Debug, Clone)]
pub struct Session {
    _private: (),
}

/// How a player is now, and what it offers.
#[derive(Debug, Clone, Copy, Default)]
pub struct Info {
    pub playing: bool,
    pub can_next: bool,
    pub can_previous: bool,
    pub can_seek: bool,
    pub can_shuffle: bool,
    pub can_repeat: bool,
    pub shuffle: bool,
}

/// Every session.
pub fn sessions() -> Result<Vec<Session>> {
    not_yet("reading the media players")
}

/// The session used last.
pub fn current() -> Option<Session> {
    None
}

impl Session {
    /// The player's id.
    pub fn app_id(&self) -> String {
        String::new()
    }

    pub fn info(&self) -> Result<Info> {
        not_yet("reading a media player")
    }

    /// The title and the artist.
    pub fn properties(&self) -> Result<(String, String)> {
        not_yet("reading a media player")
    }

    /// Where the song is now, and how long it is.
    pub fn position(&self) -> Result<(Duration, Duration)> {
        not_yet("reading a media player")
    }

    // Each returns whether the player took it.
    pub fn play(&self) -> Result<bool> {
        not_yet("playing")
    }

    pub fn pause(&self) -> Result<bool> {
        not_yet("pausing")
    }

    pub fn next(&self) -> Result<bool> {
        not_yet("skipping")
    }

    pub fn previous(&self) -> Result<bool> {
        not_yet("skipping")
    }

    pub fn seek_to(&self, _position: Duration) -> Result<bool> {
        not_yet("seeking")
    }

    pub fn set_shuffle(&self, _on: bool) -> Result<bool> {
        not_yet("shuffling")
    }

    pub fn set_repeat(&self, _mode: Repeat) -> Result<bool> {
        not_yet("repeating")
    }
}

/// The volume of the speakers, or of one app in the mixer.
#[derive(Debug)]
pub struct Mixer {
    _private: (),
}

/// The speakers in use.
pub fn speakers() -> Result<Mixer> {
    not_yet("changing the volume")
}

/// The apps in the mixer, each with its process id.
pub fn apps() -> Result<Vec<(u32, Mixer)>> {
    not_yet("changing the volume")
}

impl Mixer {
    /// Between 0 and 1.
    pub fn level(&self) -> Result<f32> {
        not_yet("reading the volume")
    }

    pub fn set_level(&self, _level: f32) -> Result<()> {
        not_yet("changing the volume")
    }

    pub fn set_mute(&self, _mute: bool) -> Result<()> {
        not_yet("muting")
    }
}
