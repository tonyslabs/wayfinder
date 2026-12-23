//! The desktop around Wayfinder: starting apps, the tray, hotkeys, the settings window, one
//! instance per session and autostart.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};

use super::hotkey::Hotkeys;
use super::not_yet;
use crate::apps::StartApp;

/// Starts the app of a `.desktop` file (`installed_apps` gives them), with no shell in between.
pub fn launch(program: &str, _arguments: Option<&str>) -> Result<()> {
    let path = Path::new(program);
    if path.extension().is_none_or(|e| e != "desktop") {
        bail!("\"{program}\" is not an installed app");
    }
    let entry = Entry::read(path).context("that app can no longer be read")?;
    let words = command_words(&entry.exec);
    let (first, rest) = words.split_first().context("that app has no command")?;
    let mut command = Command::new(first);
    command
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // It outlives Wayfinder, and Ctrl+C in Wayfinder's terminal is not for it.
        .process_group(0);
    if let Some(folder) = entry.folder.filter(|f| Path::new(f).is_dir()) {
        command.current_dir(folder);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("\"{}\" could not be started", entry.name))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// What a `.desktop` file says of an app.
#[derive(Debug, Default, PartialEq)]
struct Entry {
    name: String,
    exec: String,
    folder: Option<String>,
    /// Not to be listed: hidden, for another desktop, or run in a terminal.
    hidden: bool,
}

impl Entry {
    fn read(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        Self::parse(&text, &locale())
    }

    fn parse(text: &str, language: &str) -> Option<Self> {
        let mut entry = Entry::default();
        let (mut inside, mut is_app, mut localized) = (false, false, None);
        for line in text.lines().map(str::trim) {
            if line.starts_with('[') {
                inside = line == "[Desktop Entry]";
                continue;
            }
            let Some((key, value)) = line.split_once('=').filter(|_| inside) else {
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            let yes = value == "true";
            match key {
                "Type" => is_app = value == "Application",
                "Name" => entry.name = value.to_string(),
                "Exec" => entry.exec = value.to_string(),
                "Path" => entry.folder = Some(value.to_string()),
                "NoDisplay" | "Hidden" | "Terminal" => entry.hidden |= yes,
                "OnlyShowIn" => entry.hidden = true,
                _ if key == format!("Name[{language}]") => localized = Some(value.to_string()),
                _ => {}
            }
        }
        if let Some(name) = localized {
            entry.name = name;
        }
        (is_app && !entry.name.is_empty() && !entry.exec.is_empty()).then_some(entry)
    }
}

/// The language of the session, as `.desktop` files name it ("es").
fn locale() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|s| !s.is_empty()))
        .unwrap_or_default()
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .collect()
}

/// The words of an `Exec` line: quoted arguments kept together, and the field codes (`%U`, the
/// files to open) left out.
fn command_words(exec: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let (mut quoted, mut any) = (false, false);
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            '\\' if quoted => word.extend(chars.next()),
            '%' => {
                if chars.next() == Some('%') {
                    word.push('%');
                }
            }
            c if c.is_whitespace() && !quoted => {
                if any || !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                any = false;
            }
            c => word.push(c),
        }
    }
    if any || !word.is_empty() {
        words.push(word);
    }
    words
}

/// The folders of `.desktop` files, the user's first: a file there replaces the system's.
fn app_folders() -> Vec<PathBuf> {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let home = var("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| var("HOME").map(|h| Path::new(&h).join(".local/share")));
    let system = var("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    home.into_iter()
        .chain(
            system
                .split(':')
                .filter(|d| !d.is_empty())
                .map(PathBuf::from),
        )
        .map(|d| d.join("applications"))
        .collect()
}

/// Opens a file or a folder with its usual program.
pub fn open(path: &Path) -> Result<()> {
    not_yet(&format!("opening {}", path.display()))
}

/// The apps of the applications menu.
pub fn installed_apps() -> Result<Vec<StartApp>> {
    Ok(apps_in(&app_folders()))
}

fn apps_in(folders: &[PathBuf]) -> Vec<StartApp> {
    let mut seen = HashSet::new();
    let mut apps = Vec::new();
    for folder in folders {
        let Ok(files) = std::fs::read_dir(folder) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            if path.extension().is_none_or(|e| e != "desktop") || !seen.insert(file.file_name()) {
                continue;
            }
            let Some(entry) = Entry::read(&path).filter(|e| !e.hidden) else {
                continue;
            };
            apps.push(StartApp {
                name: entry.name,
                id: path.to_string_lossy().into_owned(),
            });
        }
    }
    apps
}

/// The command run at sign-in for Wayfinder.
pub fn autostart_command() -> Option<String> {
    None
}

/// Has `command` run at sign-in, or no longer (`None`).
pub fn set_autostart(_command: Option<String>) -> Result<()> {
    not_yet("starting at sign-in")
}

/// The file a running Wayfinder holds locked: one per user and display.
fn instance_file() -> Result<PathBuf> {
    let folder = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .context("XDG_RUNTIME_DIR is not set")?;
    let display: String = std::env::var("DISPLAY")
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    Ok(Path::new(&folder).join(format!("wayfinder-{display}.lock")))
}

/// The turn to send input, shared by the Wayfinders of the session; `None` while another has it.
pub fn send_lock() -> Result<Option<File>> {
    lock(&instance_file()?.with_extension("send.lock"))
}

/// Locks the file; `None` when another process holds it.
fn lock(path: &Path) -> Result<Option<File>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("could not open {}", path.display()))?;
    // SAFETY: the file is open for as long as the call.
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    Ok((locked == 0).then_some(file))
}

/// Whether this is the only Wayfinder of the session; it then stays so while the value lives.
pub fn claim_instance() -> Result<Option<Instance>> {
    claim(&instance_file()?)
}

fn claim(path: &Path) -> Result<Option<Instance>> {
    let Some(mut file) = lock(path)? else {
        return Ok(None);
    };
    file.set_len(0)?;
    write!(file, "{}", std::process::id())?;
    Ok(Some(Instance { _lock: file }))
}

#[derive(Debug)]
pub struct Instance {
    _lock: File,
}

/// The process of the Wayfinder running in this session.
pub fn running_instance() -> Result<Option<u32>> {
    running(&instance_file()?)
}

fn running(path: &Path) -> Result<Option<u32>> {
    if lock(path)?.is_some() {
        return Ok(None);
    }
    let mut text = String::new();
    File::open(path)?.read_to_string(&mut text)?;
    Ok(Some(text.trim().parse().map_err(|_| {
        anyhow!("the running Wayfinder is not known yet")
    })?))
}

/// What may be told to the running Wayfinder.
#[derive(Debug, Clone, Copy)]
pub enum Tell {
    Quit,
    /// The settings were saved; whether the caption's look changed.
    Settings(bool),
}

/// Only closing it can be told: it is ended with SIGTERM.
pub fn tell_running(what: Tell) -> Result<()> {
    match what {
        Tell::Quit => {
            if let Some(pid) = running_instance()? {
                let pid = i32::try_from(pid).context("not a process")?;
                // SAFETY: a signal to the process that holds the instance's lock.
                if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
                    bail!("the running Wayfinder could not be closed");
                }
            }
            Ok(())
        }
        Tell::Settings(_) => not_yet("talking to the running Wayfinder"),
    }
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

/// What the resident app has of the desktop: its global hotkeys. There is no icon in the tray
/// yet (phase 5b).
pub struct Tray {
    hotkeys: Hotkeys,
}

impl Tray {
    /// `notify` gets what happens, on any thread.
    pub fn create(notify: Box<dyn Fn(Notice) + Send>) -> Result<Self> {
        let hotkeys = Hotkeys::new(Box::new(move |id| notify(Notice::Hotkey(id))))?;
        Ok(Self { hotkeys })
    }

    /// The icon (straight RGBA, `size` by `size`) and its tip.
    pub fn show(&self, _rgba: &[u8], _size: u32, _tip: &str) -> Result<()> {
        Ok(())
    }

    /// A desktop notification.
    pub fn notify(&self, _title: &str, _text: &str) -> Result<()> {
        not_yet("notifications")
    }

    /// Shows the menu and returns the id chosen, or 0.
    pub fn menu(&self, _items: &[Item]) -> usize {
        0
    }

    /// A global hotkey: modifiers and key as `config::parse_hotkey` gives them.
    pub fn hotkey(&self, id: i32, modifiers: u32, key: u32) -> Result<()> {
        self.hotkeys.add(id, modifiers, key)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_desktop_file_is_read_and_its_command_split_without_a_shell() {
        let text = "[Desktop Entry]\nType=Application\nName=Files\nName[es]=Archivos\n\
                    Exec=\"/opt/my app/files\" --new %U\n\n[Desktop Action other]\nExec=rm -rf /\n";
        let entry = Entry::parse(text, "es").unwrap();
        assert_eq!(entry.name, "Archivos");
        assert!(!entry.hidden);
        assert_eq!(command_words(&entry.exec), ["/opt/my app/files", "--new"]);
        assert_eq!(
            command_words("sh -c \"a; b\" 100%%"),
            ["sh", "-c", "a; b", "100%"]
        );
        for hidden in [
            "NoDisplay=true",
            "Hidden=true",
            "Terminal=true",
            "OnlyShowIn=KDE;",
        ] {
            let entry = Entry::parse(&format!("{text}[Desktop Entry]\n{hidden}"), "es");
            assert!(entry.unwrap().hidden, "{hidden}");
        }
        assert_eq!(
            Entry::parse("[Desktop Entry]\nType=Link\nName=x\nExec=y", "es"),
            None
        );
    }

    #[test]
    fn there_is_one_wayfinder_per_session() {
        let path = std::env::temp_dir().join(format!("wayfinder-lock-{}", std::process::id()));
        assert_eq!(running(&path).unwrap(), None);
        let first = claim(&path).unwrap().unwrap();
        assert!(claim(&path).unwrap().is_none());
        assert_eq!(running(&path).unwrap(), Some(std::process::id()));
        drop(first);
        assert!(claim(&path).unwrap().is_some());
        let _ = std::fs::remove_file(path);
    }
}
