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
    /// The model that reads the screen and decides (llama.cpp's `llama-server`).
    pub llama: LlamaConfig,
    /// Speech recognition (whisper.cpp's `whisper-server`).
    pub whisper: WhisperConfig,
    /// What the assistant is called. It introduces itself with this name.
    pub name: String,
    /// Minutes without a request before both model servers are stopped to free VRAM and RAM.
    /// 0 keeps them loaded.
    pub idle_unload_minutes: u64,
    /// Longest side, in pixels, of the screenshot sent to the model. Fewer pixels, faster answers.
    pub screenshot_max_side: u32,
    /// Seconds the ring stays around what Wayfinder points at.
    pub point_seconds: f32,
    /// The color of the rings, labels and answers, as `#RRGGBB`; empty for the default pink.
    pub accent: String,
    /// Windows Wayfinder must never read or touch: case-insensitive substrings of the window
    /// title or of the process name (`notepad.exe`).
    pub blocked_windows: Vec<String>,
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
    /// Models the tray menu can switch between. Empty: only `llama.model` and `llama.mmproj`.
    pub models: Vec<ModelChoice>,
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
    /// Claude models in the Model menu (`claude` in a `[[models]]` entry).
    pub claude: ClaudeConfig,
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
    /// `windows` (the voices installed in Windows) or `kokoro` (Kokoro-82M, through Python).
    pub engine: String,
    /// The voice for English answers: part of a Windows voice's name ("Zira"), or a Kokoro voice
    /// ("af_heart"). Empty: the first Windows voice for the language, or Kokoro's default.
    pub english: String,
    /// The same for Spanish answers ("Helena", "ef_dora").
    pub spanish: String,
    /// 1.0 is the voice's own pace.
    pub speed: f32,
    /// Kokoro: a Python that has kokoro-onnx (`pip install kokoro-onnx`).
    pub python: PathBuf,
    /// Kokoro: the folder with `kokoro-v1.0.onnx` and `voices-v1.0.bin`.
    pub kokoro_models: PathBuf,
    /// Kokoro: the local port of its server.
    pub port: u16,
    /// Kokoro: CPU threads (its server runs at low priority).
    pub threads: u32,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            speak: false,
            engine: "windows".into(),
            english: String::new(),
            spanish: String::new(),
            speed: 1.0,
            python: PathBuf::new(),
            kokoro_models: PathBuf::new(),
            port: 8233,
            threads: 2,
        }
    }
}

impl VoiceConfig {
    pub fn uses_kokoro(&self) -> bool {
        self.speak && self.engine.eq_ignore_ascii_case("kokoro")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClaudeConfig {
    /// Wayfinder stops asking Claude for the rest of the month once its answers have cost this
    /// much, worked out from the token counts the API returns (US$).
    pub monthly_limit_usd: f64,
}

impl Default for ClaudeConfig {
    fn default() -> Self {
        Self {
            monthly_limit_usd: 4.5,
        }
    }
}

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

/// A model `llama-server` can load: the GGUF and its vision projector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelChoice {
    pub name: String,
    pub model: PathBuf,
    pub mmproj: PathBuf,
    /// Extra `llama-server` arguments for this model only.
    pub extra_args: Vec<String>,
    /// A Claude model through the Anthropic API, such as `claude-haiku-5-5`, instead of the files
    /// above: paid by use, and never asked about a window in the `private` list (a local model
    /// answers those).
    pub claude: String,
    /// What the Claude model costs, in US$ per million tokens, when Wayfinder does not know it.
    /// For an endpoint (below), what it costs: its answers then count toward the monthly limit.
    pub input_price: Option<f64>,
    pub output_price: Option<f64>,
    /// An OpenAI-compatible endpoint instead of the files above (see `endpoint`): its address up
    /// to `/v1`, such as `https://openrouter.ai/api/v1` or Ollama's `http://localhost:11434/v1`.
    pub base_url: String,
    /// The endpoint's name for the model (`openai/gpt-5-mini`, `qwen3-vl:8b`).
    pub api_model: String,
    /// The endpoint's model reads pictures. Without, answers in words come from the controls'
    /// text alone, and a window with no controls to read cannot be pointed at.
    pub vision: bool,
    /// What else the endpoint is sent with every question, as it takes it: a reasoning model's
    /// thinking turned off (`chat_template_kwargs = { enable_thinking = false }` for llama.cpp
    /// and vLLM, `reasoning_effort = "minimal"` for OpenAI's reasoning models), or anything else
    /// the provider documents.
    pub extra_body: serde_json::Map<String, serde_json::Value>,
}

impl Default for ModelChoice {
    fn default() -> Self {
        Self {
            name: String::new(),
            model: PathBuf::new(),
            mmproj: PathBuf::new(),
            extra_args: Vec::new(),
            claude: String::new(),
            input_price: None,
            output_price: None,
            base_url: String::new(),
            api_model: String::new(),
            vision: true,
            extra_body: serde_json::Map::new(),
        }
    }
}

impl ModelChoice {
    /// Whether this choice is a Claude model through the API rather than a local file.
    pub fn is_claude(&self) -> bool {
        !self.claude.trim().is_empty()
    }

    /// Whether this choice is a model behind an OpenAI-compatible endpoint.
    pub fn is_endpoint(&self) -> bool {
        !self.is_claude() && !self.base_url.trim().is_empty()
    }

    /// Whether this choice runs in Wayfinder's own `llama-server`, from its files.
    pub fn runs_here(&self) -> bool {
        !self.is_claude() && !self.is_endpoint()
    }

    /// Whether its answers leave this PC: Claude, or an endpoint on another computer.
    pub fn is_remote(&self) -> bool {
        self.is_claude() || (self.is_endpoint() && !crate::endpoint::is_loopback(&self.base_url))
    }

    /// The prices set in the settings, when both are.
    pub fn prices(&self) -> Option<crate::claude::Prices> {
        Some(crate::claude::Prices {
            input: self.input_price?,
            output: self.output_price?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LlamaConfig {
    pub server: PathBuf,
    pub model: PathBuf,
    pub mmproj: PathBuf,
    pub port: u16,
    pub context: u32,
    /// Flash attention: `auto` leaves it to llama.cpp. On an RX 6600 with Vulkan, `off` read a
    /// task step's prompt 1.6 times as fast (see the README).
    pub flash_attention: FlashAttention,
    /// Extra command-line arguments, passed as they are.
    pub extra_args: Vec<String>,
}

/// llama-server's `--flash-attn`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FlashAttention {
    /// Not passed: llama.cpp decides (and builds older than the `on|off|auto` flag still start).
    #[default]
    Auto,
    On,
    Off,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WhisperConfig {
    pub server: PathBuf,
    pub model: PathBuf,
    pub port: u16,
    /// Names and words Whisper should expect (apps, people, projects), as a hint.
    pub vocabulary: Vec<String>,
    pub extra_args: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            llama: LlamaConfig::default(),
            whisper: WhisperConfig::default(),
            name: "Wayfinder".into(),
            idle_unload_minutes: 30,
            screenshot_max_side: 1280,
            point_seconds: 10.0,
            accent: String::new(),
            blocked_windows: Vec::new(),
            hotkey: "Ctrl+Alt+Space".into(),
            do_hotkey: "Ctrl+Alt+Shift+Space".into(),
            max_steps: 12,
            do_thinking: true,
            microphone: String::new(),
            max_listen_seconds: 15,
            models: Vec::new(),
            ui_language: String::new(),
            learn: true,
            journal: JournalConfig::default(),
            wake: WakeConfig::default(),
            voice: VoiceConfig::default(),
            claude: ClaudeConfig::default(),
            media: MediaConfig::default(),
        }
    }
}

impl Default for LlamaConfig {
    fn default() -> Self {
        Self {
            server: PathBuf::new(),
            model: PathBuf::new(),
            mmproj: PathBuf::new(),
            port: 8231,
            context: 8192,
            flash_attention: FlashAttention::Auto,
            extra_args: Vec::new(),
        }
    }
}

impl Default for WhisperConfig {
    fn default() -> Self {
        Self {
            server: PathBuf::new(),
            model: PathBuf::new(),
            port: 8232,
            vocabulary: Vec::new(),
            extra_args: Vec::new(),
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
                "created {} from the example: fill in the paths to llama-server, whisper-server and the models, then run again",
                path.display()
            );
        }
        let text =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    /// The models to choose from: `models`, or the one in `[llama]` when that list is empty.
    pub fn model_choices(&self) -> Vec<ModelChoice> {
        if !self.models.is_empty() {
            return self.models.clone();
        }
        let name = self
            .llama
            .model
            .file_stem()
            .map_or_else(|| "model".to_string(), |s| s.to_string_lossy().into_owned());
        vec![ModelChoice {
            name,
            model: self.llama.model.clone(),
            mmproj: self.llama.mmproj.clone(),
            ..ModelChoice::default()
        }]
    }

    /// The local model for `chosen`: itself, or, when it is a Claude model, the first local one
    /// in the list (it answers about private windows). `None` when there is no local model.
    pub fn local_model(&self, chosen: &ModelChoice) -> Option<ModelChoice> {
        if chosen.runs_here() {
            return Some(chosen.clone());
        }
        self.model_choices().into_iter().find(|m| m.runs_here())
    }

    /// Every path the model servers need for `model`, checked before starting them.
    pub fn check_paths(&self, model: &ModelChoice) -> Result<()> {
        let mut required = vec![
            ("whisper.server", &self.whisper.server),
            ("whisper.model", &self.whisper.model),
        ];
        // A Claude model or an endpoint needs no local files of its own.
        if model.runs_here() {
            required.extend([
                ("llama.server", &self.llama.server),
                ("model", &model.model),
                ("mmproj", &model.mmproj),
            ]);
        }
        let missing: Vec<String> = required
            .iter()
            .filter(|(_, p)| p.as_os_str().is_empty() || !p.exists())
            .map(|(name, p)| format!("{name} = {:?}", p.display().to_string()))
            .collect();
        if !missing.is_empty() {
            bail!(
                "these paths are empty or do not exist:\n  {}",
                missing.join("\n  ")
            );
        }
        Ok(())
    }

    /// Whether a window must be left alone, by its title or its process file name.
    pub fn is_blocked(&self, title: &str, process: &str) -> bool {
        let title = title.to_lowercase();
        let process = process.to_lowercase();
        self.blocked_windows.iter().any(|pattern| {
            let pattern = pattern.to_lowercase();
            !pattern.is_empty() && (title.contains(&pattern) || process.contains(&pattern))
        })
    }
}

/// What the user picked in the tray menu, kept between runs in `~/.local/share/wayfinder/state.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The name of the chosen model.
    pub model: String,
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
    /// The language picked in the menu, `es` or `en`, for everything: the menu and captions, what
    /// Whisper listens for, the replies and their voice. Empty until one is picked: the interface
    /// language (`ui_language`, or Windows').
    pub speech_language: String,
    /// The voice picked in the menu for Spanish replies (see `tts::VOICES`); empty: the settings'.
    pub voice_es: String,
    /// The same for English replies.
    pub voice_en: String,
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
        crate::brain::Language::from_whisper(&self.speech_language)
            .unwrap_or_else(|| crate::strings::interface_language(ui_setting))
    }

    /// The voice picked in the menu for `lang`, if any.
    pub fn voice(&self, lang: crate::brain::Language) -> Option<&str> {
        let voice = match lang {
            crate::brain::Language::Spanish => &self.voice_es,
            crate::brain::Language::English => &self.voice_en,
        };
        (!voice.is_empty()).then_some(voice.as_str())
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

    /// Which of `choices` was picked; the first one when none was. When the one picked is gone (or
    /// has another name), the first that costs nothing: nobody chose a paid one.
    pub fn model_index(&self, choices: &[ModelChoice]) -> usize {
        if self.model.is_empty() {
            return 0;
        }
        choices
            .iter()
            .position(|c| c.name == self.model)
            .or_else(|| choices.iter().position(|c| !c.is_remote()))
            .unwrap_or(0)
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
    fn without_a_models_list_the_llama_model_is_the_only_choice() {
        let config = Config::parse("[llama]\nmodel = '/m/Holo.Q6_K.gguf'\n").unwrap();
        let choices = config.model_choices();
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].name, "Holo.Q6_K");
        let state = State {
            model: "gone".into(),
            ..Default::default()
        };
        assert_eq!(state.model_index(&choices), 0);
    }

    #[test]
    fn the_example_parses_and_keeps_the_defaults() {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        assert_eq!(config.idle_unload_minutes, 30);
        assert_eq!(config.llama.port, 8231);
        assert_eq!(config.whisper.port, 8232);
    }

    #[test]
    fn missing_fields_take_their_defaults() {
        let config = Config::parse("idle_unload_minutes = 5\n[llama]\nport = 9000\n").unwrap();
        assert_eq!(config.idle_unload_minutes, 5);
        assert_eq!(config.llama.port, 9000);
        assert_eq!(config.llama.context, 8192);
        assert_eq!(config.screenshot_max_side, 1280);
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

    #[test]
    fn check_paths_lists_what_is_missing() {
        let config = Config::default();
        let err = config
            .check_paths(&config.model_choices()[0])
            .unwrap_err()
            .to_string();
        assert!(err.contains("llama.server"));
        assert!(err.contains("whisper.model"));
    }
}
