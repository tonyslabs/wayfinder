//! Wayfinder: a voice agent for the Linux desktop (X11).
//!
//! Two programs share this library:
//! - `wayfinder`, the resident app: tray icon, hotkey, voice ([`app`]);
//! - `wayfinder-cli`, the same pipeline driven from a terminal, for testing and measuring.
//!
//! What touches the desktop is in [`platform`].

pub mod act;
pub mod agent;
pub mod app;
pub mod apps;
pub mod audio;
pub mod autostart;
pub mod brain;
pub mod cancel;
pub mod capture;
pub mod claude;
pub mod clock;
pub mod config;
pub mod conversation;
pub mod endpoint;
pub mod glass;
pub mod icon;
pub mod intent;
pub mod journal;
pub mod lessons;
pub mod logged;
pub mod media;
pub mod overlay;
pub mod platform;
pub mod preferences;
pub mod screen;
pub mod servers;
pub mod settings;
pub mod settings_window;
pub mod setup;
pub mod speech;
pub mod strings;
#[cfg(test)]
mod stub;
pub mod teach;
pub mod text;
pub mod tts;
pub mod uia;
pub mod voice;
pub mod wake;
