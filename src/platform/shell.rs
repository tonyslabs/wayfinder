//! The desktop around Wayfinder: starting apps, the tray, hotkeys, the settings window, one
//! instance per session and autostart.

use std::path::Path;

use anyhow::Result;

use super::not_yet;
use crate::apps::StartApp;

/// Starts a program or opens an address.
pub fn launch(program: &str, _arguments: Option<&str>) -> Result<()> {
    not_yet(&format!("starting \"{program}\""))
}

/// Opens a file or a folder with its usual program.
pub fn open(path: &Path) -> Result<()> {
    not_yet(&format!("opening {}", path.display()))
}

/// The apps of the applications menu.
pub fn installed_apps() -> Result<Vec<StartApp>> {
    not_yet("listing the installed apps")
}

/// The command run at sign-in for Wayfinder.
pub fn autostart_command() -> Option<String> {
    None
}

/// Has `command` run at sign-in, or no longer (`None`).
pub fn set_autostart(_command: Option<String>) -> Result<()> {
    not_yet("starting at sign-in")
}

/// Whether this is the only Wayfinder of the session; it then stays so while the value lives.
pub fn claim_instance() -> Result<Option<Instance>> {
    not_yet("the resident app")
}

#[derive(Debug)]
pub struct Instance {
    _private: (),
}

/// The process of the Wayfinder running in this session.
pub fn running_instance() -> Result<Option<u32>> {
    not_yet("finding the running Wayfinder")
}

/// What may be told to the running Wayfinder.
#[derive(Debug, Clone, Copy)]
pub enum Tell {
    Quit,
    /// The settings were saved; whether the caption's look changed.
    Settings(bool),
}

pub fn tell_running(_what: Tell) -> Result<()> {
    not_yet("talking to the running Wayfinder")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionChange {
    Locked,
    Unlocked,
    Other,
}

/// What the desktop tells the resident app.
#[derive(Debug, Clone, Copy)]
pub enum Notice {
    /// A hotkey registered with [`Tray::hotkey`], by its id.
    Hotkey(i32),
    TrayClicked,
    Session(SessionChange),
    Told(Tell),
}

/// An entry of the tray's menu; `id` 0 cannot be chosen.
#[derive(Debug, Clone)]
pub enum Item {
    Entry {
        id: usize,
        label: String,
        checked: bool,
        enabled: bool,
    },
    Submenu {
        label: String,
        items: Vec<Item>,
    },
    Separator,
}

/// The icon in the tray, removed when dropped.
#[derive(Debug)]
pub struct Tray {
    _private: (),
}

impl Tray {
    /// `notify` gets what happens, on any thread.
    pub fn create(_notify: Box<dyn Fn(Notice) + Send>) -> Result<Self> {
        not_yet("the tray icon")
    }

    /// The icon (straight RGBA, `size` by `size`) and its tip.
    pub fn show(&self, _rgba: &[u8], _size: u32, _tip: &str) -> Result<()> {
        not_yet("the tray icon")
    }

    /// A desktop notification.
    pub fn notify(&self, _title: &str, _text: &str) -> Result<()> {
        not_yet("notifications")
    }

    /// Shows the menu and returns the id chosen, or 0.
    pub fn menu(&self, _items: &[Item]) -> usize {
        0
    }

    /// A global hotkey: modifiers and key as `config::parse_hotkey` gives them. The grabbing is
    /// done (`hotkey::Hotkeys`); it joins the tray in phase 5.
    pub fn hotkey(&self, _id: i32, _modifiers: u32, _key: u32) -> Result<()> {
        not_yet("global hotkeys")
    }
}

/// Answers what the settings page asks: (method, path, body) to (status, content type, body).
pub type Respond<'a> = dyn Fn(&str, &str, &[u8]) -> (u16, &'static str, Vec<u8>) + 'a;

/// Opens the settings window, or brings the open one to the front, and returns when it is
/// closed.
pub fn settings_window(
    _title: &str,
    _glass: bool,
    _section: Option<&str>,
    _respond: &Respond,
) -> Result<()> {
    not_yet("the settings window")
}

pub fn close_settings_window() {}
