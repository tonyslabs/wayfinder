//! Settings, read from `~/.config/wayfinder/config.toml`.
//!
//! The repository ships `config.example.toml`; the real file (with local paths) lives only on the
//! user's machine. Every field has a default, so a config only needs the lines that differ.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Which Gemini models are asked.
    pub gemini: GeminiConfig,
    /// What the assistant is called. It introduces itself with this name.
    pub name: String,
    /// Longest side, in pixels, of the screenshot sent to the model. Fewer pixels, faster answers.
    pub screenshot_max_side: u32,
    /// Seconds the ring stays around what Wayfinder points at.
    pub point_seconds: f32,
    /// The color of the rings, labels and answers, as `#RRGGBB`; empty for the default pink.
    pub accent: String,
    /// Windows Wayfinder must never read or touch: case-insensitive substrings of the window
    /// title or of the process name (`brave`). Password managers are blocked besides these.
    pub blocked_windows: Vec<String>,
    /// Block the usual password managers and password prompts (`PASSWORD_MANAGERS`) too.
    pub block_password_managers: bool,
    /// Take pictures of terminals. Off: a terminal is never pictured, alone or on a monitor.
    pub capture_terminals: bool,
    /// The key that starts a request: modifiers and a key joined by `+`, as `Ctrl+Alt+Space`.
    pub hotkey: String,
    /// The key that starts a "do it" request: Wayfinder carries the task out instead of pointing.
    /// Empty: only by saying "do it…" / "hazlo…".
    pub do_hotkey: String,
    /// The most calls to the model one "do it" request may make (steps planned together count
    /// once; four times as many steps at most).
    pub max_steps: usize,
    /// Let the model reason before each "do it" step. Measured on a 4B model: without it, it lost
    /// track of multi-step tasks (12 × 7 became 7 × 123456…); with it, about 5 s a step instead of 3.
    pub do_thinking: bool,
    /// Part of the microphone's name; empty uses the default microphone.
    pub microphone: String,
    /// The longest a spoken request may last, in seconds.
    pub max_listen_seconds: u64,
    /// The menu's language: "en", "es", or empty for Windows' display language. Answers always
    /// follow the language of the request.
    pub ui_language: String,
    /// Learn from the user's clicks and corrections (`lessons.json`).
    pub learn: bool,
    /// The session log and its digest.
    pub journal: JournalConfig,
    /// Calling it by name.
    pub wake: WakeConfig,
    /// Saying the answers out loud.
    pub voice: VoiceConfig,
    /// Music and other media by voice.
    pub media: MediaConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    /// The player "play music" opens when nothing is there to play: a name Wayfinder knows
    /// (Spotify, YouTube Music, Apple Music…) or a Start menu app.
    pub default_app: String,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            default_app: "Spotify".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    /// Say the answers out loud as well as showing them. The icon's menu turns it off and on.
    pub speak: bool,
    /// The system voice for English answers: part of its name. Empty: the first for the language.
    pub english: String,
    /// The same for Spanish answers.
    pub spanish: String,
    /// 1.0 is the voice's own pace.
    pub speed: f32,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            speak: false,
            english: String::new(),
            spanish: String::new(),
            speed: 1.0,
        }
    }
}

/// Which Gemini models are asked. The key is not here (see `gemini`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeminiConfig {
    /// Reads the screen and answers.
    pub model: String,
    /// Chooses the steps of a task; empty, or when it cannot answer, `model` does.
    pub do_model: String,
    /// Writes down what was said; when it cannot answer, `model` does.
    pub transcribe_model: String,
    /// Names and words to expect in what is said (apps, people, projects), as a hint.
    pub vocabulary: Vec<String>,
}

impl Default for GeminiConfig {
    fn default() -> Self {
        Self {
            model: "gemini-3.5-flash-lite".into(),
            do_model: String::new(),
            transcribe_model: "gemini-3.5-transcribe".into(),
            vocabulary: Vec::new(),
        }
    }
}

/// Password managers and password prompts, blocked unless `block_password_managers` is off: by
/// their program, class or title.
pub const PASSWORD_MANAGERS: &[&str] = &[
    "1password",
    "authy",
    "bitwarden",
    "buttercup",
    "dashlane",
    "enpass",
    "gcr-prompter",
    "gnome-keyring",
    "gnome.secrets",
    "keepass",
    "keeper password",
    "kwalletd",
    "kwalletmanager",
    "lastpass",
    "nordpass",
    "pinentry",
    "polkit",
    "proton pass",
    "protonpass",
    "qtpass",
    "seahorse",
    "world.secrets",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WakeConfig {
    /// Listen for the names. The microphone then stays open (its indicator stays on), and only
    /// the wake-word model hears it until a name is said.
    pub enabled: bool,
    /// The names: "wayfinder" is built in; others are models trained with `train/wake.py`, in
    /// `~/.local/share/wayfinder/wake/<name>.json`.
    pub words: Vec<String>,
}

impl Default for WakeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            words: vec!["wayfinder".into()],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct JournalConfig {
    /// A folder for the session digests (an Obsidian vault folder, for instance). Empty: none.
    pub dir: PathBuf,
    /// The digest file's name; `{yyyy}` and `{mm}` become the year and month.
    pub file: String,
    /// What a new digest file starts with (a title, a YAML frontmatter); `{yyyy}`, `{mm}` and
    /// `{date}` are filled in.
    pub header: String,
    /// Windows whose details stay out of the journal (title or process name substrings): they are
    /// logged as "work (details omitted)".
    pub private: Vec<String>,
    /// Minutes without requests before a session's digest is written.
    pub idle_minutes: u64,
}

impl Default for JournalConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::new(),
            file: "wayfinder_{yyyy}_{mm}.md".into(),
            header: "# Wayfinder {yyyy}-{mm}\n".into(),
            private: Vec::new(),
            idle_minutes: 10,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            gemini: GeminiConfig::default(),
            name: "Wayfinder".into(),
            screenshot_max_side: 1280,
            point_seconds: 10.0,
            accent: String::new(),
            blocked_windows: Vec::new(),
            block_password_managers: true,
            capture_terminals: false,
            hotkey: "Ctrl+Alt+Space".into(),
            do_hotkey: "Ctrl+Alt+Shift+Space".into(),
            max_steps: 12,
            do_thinking: true,
            microphone: String::new(),
            max_listen_seconds: 15,
            ui_language: String::new(),
            learn: true,
            journal: JournalConfig::default(),
            wake: WakeConfig::default(),
            voice: VoiceConfig::default(),
            media: MediaConfig::default(),
        }
    }
}

/// `$XDG_CONFIG_HOME/wayfinder`, or `~/.config/wayfinder`.
pub fn config_dir() -> Result<PathBuf> {
    xdg("XDG_CONFIG_HOME", ".config")
}

/// `~/.local/share/wayfinder` (or under `$XDG_DATA_HOME`): logs, lessons and the journal.
/// `WAYFINDER_DATA_DIR` moves it (for tests).
pub fn data_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("WAYFINDER_DATA_DIR") {
        return Ok(PathBuf::from(dir));
    }
    xdg("XDG_DATA_HOME", ".local/share")
}

fn xdg(variable: &str, under_home: &str) -> Result<PathBuf> {
    // The specification ignores a relative path.
    let base = match std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        Some(base) => base,
        None => {
            PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(under_home)
        }
    };
    Ok(base.join("wayfinder"))
}

/// Writes `contents` to `path` through a file beside it, so a failure halfway leaves the old one.
pub fn replace_file(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    std::fs::File::create(&part)
        .and_then(|mut file| {
            file.write_all(contents.as_ref())?;
            file.sync_all()
        })
        .with_context(|| format!("writing {}", part.display()))?;
    std::fs::rename(&part, path)
        .inspect_err(|_| {
            // Another program holds the old one: no copy of its text is left beside it.
            let _ = std::fs::remove_file(&part);
        })
        .with_context(|| format!("replacing {}", path.display()))
}

pub fn default_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("config.toml"))
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        toml::from_str(text).context("the config file is not valid TOML")
    }

    /// Loads the config. A missing file is created from the example so the user has something to
    /// fill in, and then reported as an error.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(path, include_str!("../config.example.toml"))?;
            bail!(
                "created {} from the example: check it, then run again",
                path.display()
            );
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    /// Whether a window must be left alone, by its title or its process file name.
    pub fn is_blocked(&self, title: &str, process: &str) -> bool {
        let title = title.to_lowercase();
        let process = process.to_lowercase();
        let built_in: &[&str] = if self.block_password_managers {
            PASSWORD_MANAGERS
        } else {
            &[]
        };
        self.blocked_windows
            .iter()
            .map(String::as_str)
            .chain(built_in.iter().copied())
            .any(|pattern| {
                let pattern = pattern.to_lowercase();
                !pattern.is_empty() && (title.contains(&pattern) || process.contains(&pattern))
            })
    }
}

/// What the user picked in the tray menu, kept between runs in `~/.local/share/wayfinder/state.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The wake word was turned off in the menu (it is on whenever the settings enable it).
    pub wake_off: bool,
    /// Spoken answers were turned off in the menu.
    pub speak_off: bool,
    /// "Do what I ask" was turned off in the menu: a command is then only carried out when it
    /// starts with "hazlo" / "do it" or comes by the "do it" hotkey.
    pub obey_off: bool,
    /// "Listen for my name while music plays" was turned off in the menu: while media plays, the
    /// microphone is let go (a Bluetooth headset then keeps its stereo sound) and the hotkey
    /// calls Wayfinder. When nothing plays, the name is listened for as usual.
    pub wake_media_off: bool,
    /// The language picked in the menu, `es` or `en`, for everything: the menu and captions, what is
    /// listened for, the replies and their voice. Empty until one is picked: the interface
    /// language (`ui_language`, or Windows').
    pub speech_language: String,
    /// How fast a task's steps go, picked in the menu.
    pub pace: Pace,
    /// "Think before each step" was turned off in the menu (it follows `do_thinking` otherwise).
    pub quick_steps: bool,
    /// "Finish without checking" was turned on in the menu: a task may end right after its last
    /// step, without reading the window again to see that it worked.
    pub finish_unchecked: bool,
    /// How the caption under the window looks, picked in the menu.
    pub caption_style: CaptionStyle,
    /// How big the caption is, picked in the menu.
    pub caption_size: CaptionSize,
}

/// How the caption (what was heard, what it is doing, the answer) looks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptionStyle {
    /// A solid dark pill.
    Classic,
    /// Frosted glass: what is behind it, blurred, under a tint that keeps the text readable.
    #[default]
    Glass,
}

impl CaptionStyle {
    pub const ALL: [CaptionStyle; 2] = [CaptionStyle::Classic, CaptionStyle::Glass];
}

/// How big the caption's text is, on top of the monitor's own scaling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaptionSize {
    Small,
    #[default]
    Medium,
    Large,
    Huge,
}

impl CaptionSize {
    pub const ALL: [CaptionSize; 4] = [
        CaptionSize::Small,
        CaptionSize::Medium,
        CaptionSize::Large,
        CaptionSize::Huge,
    ];

    /// How much bigger than the medium size it is drawn.
    pub fn scale(self) -> f32 {
        match self {
            CaptionSize::Small => 0.85,
            CaptionSize::Medium => 1.0,
            CaptionSize::Large => 1.25,
            CaptionSize::Huge => 1.55,
        }
    }
}

/// How fast a task's steps go: how long Wayfinder's cursor takes to reach what is about to be
/// used, how long it waits there before using it, and how long the window gets to react.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pace {
    /// Slow enough to follow every step and stop it in time.
    Deliberate,
    #[default]
    Balanced,
    /// As fast as the windows keep up.
    Fast,
}

impl Pace {
    pub const ALL: [Pace; 3] = [Pace::Deliberate, Pace::Balanced, Pace::Fast];

    /// How long the cursor takes to reach the next target.
    pub fn glide(self) -> Duration {
        Duration::from_millis(match self {
            Pace::Deliberate => 900,
            Pace::Balanced => 300,
            Pace::Fast => 0,
        })
    }

    /// How long the ring and the cursor show the target before it is used (after the glide).
    pub fn preview(self) -> Duration {
        Duration::from_millis(match self {
            Pace::Deliberate => 900,
            Pace::Balanced => 250,
            Pace::Fast => 80,
        })
    }

    /// Time for the window to react before it is read again.
    pub fn settle(self) -> Duration {
        Duration::from_millis(match self {
            Pace::Deliberate => 900,
            Pace::Balanced => 600,
            Pace::Fast => 400,
        })
    }
}

impl State {
    /// The language for everything, picked in the menu; before a pick, the interface language
    /// (`ui_setting` is the settings' `ui_language`). Never detected: Spanish is all Spanish.
    pub fn language(&self, ui_setting: &str) -> crate::brain::Language {
        crate::brain::Language::parse(&self.speech_language)
            .unwrap_or_else(|| crate::strings::interface_language(ui_setting))
    }
}

impl State {
    pub fn load() -> Self {
        data_dir()
            .ok()
            .and_then(|dir| std::fs::read_to_string(dir.join("state.json")).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let dir = data_dir()?;
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("state.json"), serde_json::to_string_pretty(self)?)?;
        Ok(())
    }
}

/// Modifier flags for `RegisterHotKey`.
pub const MOD_ALT: u32 = 0x1;
pub const MOD_CONTROL: u32 = 0x2;
pub const MOD_SHIFT: u32 = 0x4;
pub const MOD_WIN: u32 = 0x8;

/// Parses `Ctrl+Alt+Space` into `RegisterHotKey`'s modifier flags and virtual-key code.
/// Keys: Space, A–Z, 0–9, F1–F24; at least one modifier.
pub fn parse_hotkey(text: &str) -> Result<(u32, u32)> {
    let mut modifiers = 0;
    let mut key = None;
    for part in text.split('+').map(|p| p.trim().to_lowercase()) {
        match part.as_str() {
            "ctrl" | "control" => modifiers |= MOD_CONTROL,
            "alt" => modifiers |= MOD_ALT,
            "shift" => modifiers |= MOD_SHIFT,
            "win" | "windows" => modifiers |= MOD_WIN,
            "space" => key = Some(0x20),
            k if k.len() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()) => {
                key = Some(k.to_ascii_uppercase().chars().next().unwrap() as u32)
            }
            k if k.starts_with('f')
                && k[1..].parse::<u32>().is_ok_and(|n| (1..=24).contains(&n)) =>
            {
                key = Some(0x70 + k[1..].parse::<u32>()? - 1)
            }
            other => bail!("{other:?} in hotkey {text:?} is not a key Wayfinder knows"),
        }
    }
    match key {
        Some(_) if modifiers == 0 => bail!("hotkey {text:?} needs Ctrl, Alt, Shift or Win"),
        Some(k) => Ok((modifiers, k)),
        None => bail!("hotkey {text:?} has no key"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_caption_look_is_kept_and_defaults_to_medium_glass() {
        let old: State = serde_json::from_str(r#"{"model":"Holo3.1-4B"}"#).unwrap();
        assert_eq!(old.caption_style, CaptionStyle::Glass);
        assert_eq!(old.caption_size, CaptionSize::Medium);
        let picked: State =
            serde_json::from_str(r#"{"caption_style":"classic","caption_size":"huge"}"#).unwrap();
        assert_eq!(picked.caption_style, CaptionStyle::Classic);
        assert_eq!(picked.caption_size, CaptionSize::Huge);
        let saved = serde_json::to_string(&picked).unwrap();
        assert!(saved.contains(r#""caption_size":"huge""#), "{saved}");
        assert!(
            CaptionSize::ALL
                .windows(2)
                .all(|w| w[0].scale() < w[1].scale())
        );
    }

    #[test]
    fn the_speed_of_the_steps_is_kept_and_defaults_to_balanced() {
        let old: State = serde_json::from_str(r#"{"model":"Holo3.1-4B"}"#).unwrap();
        assert_eq!(
            old.pace,
            Pace::Balanced,
            "a state saved before the menu had it"
        );
        let fast: State = serde_json::from_str(r#"{"pace":"fast"}"#).unwrap();
        assert_eq!(fast.pace, Pace::Fast);
        assert!(
            serde_json::to_string(&fast)
                .unwrap()
                .contains(r#""pace":"fast""#)
        );
        assert!(Pace::Deliberate.glide() > Pace::Balanced.glide());
        assert!(Pace::Fast.preview() < Pace::Balanced.preview());
        assert!(
            Pace::Fast.settle() >= Duration::from_millis(300),
            "windows need time to react"
        );
    }

    #[test]
    fn hotkeys_parse() {
        assert_eq!(
            parse_hotkey("Ctrl+Alt+Space").unwrap(),
            (MOD_CONTROL | MOD_ALT, 0x20)
        );
        assert_eq!(
            parse_hotkey("win + shift + k").unwrap(),
            (MOD_WIN | MOD_SHIFT, b'K' as u32)
        );
        assert_eq!(parse_hotkey("Alt+F2").unwrap(), (MOD_ALT, 0x71));
        assert!(parse_hotkey("Space").is_err());
        assert!(parse_hotkey("Ctrl+Banana").is_err());
    }

    #[test]
    fn the_example_parses_and_keeps_the_defaults() {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        let defaults = GeminiConfig::default();
        assert_eq!(config.gemini.model, defaults.model);
        assert_eq!(config.gemini.transcribe_model, defaults.transcribe_model);
        assert!(config.block_password_managers);
    }

    #[test]
    fn missing_fields_take_their_defaults() {
        let config = Config::parse("max_steps = 5\n[gemini]\nmodel = 'gemini-x'\n").unwrap();
        assert_eq!(config.max_steps, 5);
        assert_eq!(config.gemini.model, "gemini-x");
        assert_eq!(config.gemini.transcribe_model, "gemini-3.5-transcribe");
        assert_eq!(config.screenshot_max_side, 1280);
    }

    #[test]
    fn password_managers_are_blocked_without_being_listed() {
        // A list of the user's own does not replace them.
        let config = Config::parse("blocked_windows = ['bank']").unwrap();
        for (title, process) in [
            ("Database - KeePassXC", "keepassxc"),
            ("Vault", "Bitwarden"),
            ("1Password", "1password"),
            ("Unlock", "pinentry-gtk-2"),
            ("Passwords and Keys", "seahorse"),
            ("Secrets", "org.gnome.World.Secrets"),
        ] {
            assert!(config.is_blocked(title, process), "{title}");
        }
        assert!(!config.is_blocked("Notes", "mousepad"));
        let off = Config::parse("block_password_managers = false").unwrap();
        assert!(!off.is_blocked("Vault", "Bitwarden"));
    }

    #[test]
    fn blocked_windows_match_title_or_process_ignoring_case() {
        let config = Config {
            blocked_windows: vec!["KeePass".into(), "bank".into(), String::new()],
            ..Config::default()
        };
        assert!(config.is_blocked("Database - KEEPASS", "explorer.exe"));
        assert!(config.is_blocked("Home", "MyBankApp.exe"));
        assert!(!config.is_blocked("Notes", "notepad.exe"));
    }
}
