//! What the settings window reads and writes, apart from the window itself (`settings_window`).
//!
//! Saving changes `config.toml` in place: only the values that changed are written, so its
//! comments, its order and the lines left alone stay as they were. The menu's choices go to
//! `state.json`, the preferences to `preferences.md`. What counts as changed is what the user
//! changed in the window since it read the settings: the files are read again on saving, so a
//! choice made in the menu, a preference told by voice or a line edited by hand meanwhile stays.
//! A template is a named copy of the settings
//! and the menu's choices; loading one, or the defaults, only fills the window, and nothing is
//! written until Save.
//!
//! The Gemini API key is never written here, nor sent to the page: the window only says whether
//! one was found (see `gemini::load_key`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use toml_edit::{DocumentMut, Item, Table};

use crate::brain::Language;
use crate::config::{CaptionStyle, Config, State, config_dir, parse_hotkey};

/// The longest a template's name may be.
const NAME_CHARS: usize = 40;

/// Everything the window shows, as JSON.
pub fn snapshot(config_path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let config = Config::parse(&text)?;
    let state = State::load();
    let lang = match state.language(&config.ui_language) {
        Language::Spanish => "es",
        Language::English => "en",
    };
    Ok(json!({
        "config": config,
        "state": state,
        "preferences": crate::preferences::load(),
        "templates": template_names(),
        "microphones": crate::audio::microphones().unwrap_or_default(),
        "handsFree": crate::audio::is_hands_free(&config.microphone),
        "autostart": crate::autostart::is_enabled(),
        "apiKey": crate::gemini::load_key().is_ok(),
        "lang": lang,
        "glass": state.caption_style == CaptionStyle::Glass,
        "path": config_path.display().to_string(),
    }))
}

/// What the window can change, as it shows it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shown {
    pub config: Value,
    pub state: Value,
    pub prefs: Vec<String>,
    pub autostart: bool,
}

impl Shown {
    /// What the files say now.
    fn current(config: &Config, state: &State) -> Result<Self> {
        Ok(Self {
            config: serde_json::to_value(config)?,
            state: serde_json::to_value(state)?,
            prefs: crate::preferences::load(),
            autostart: crate::autostart::is_enabled(),
        })
    }
}

/// What the window sends to save: what it showed when it read the settings, and what it shows
/// now. The difference is what the user changed in it.
#[derive(Debug, Deserialize)]
pub struct Changes {
    pub was: Shown,
    pub now: Shown,
}

impl Changes {
    /// What the user changed in the window, on top of `current`: a value changed in both places
    /// is the window's, and anything else changed elsewhere since the window read it stays.
    fn over(&self, current: Shown) -> Result<Shown> {
        let config = "a setting has a value of the wrong kind";
        let state = "a menu choice has a wrong value";
        let list = |prefs: &[String]| {
            let kept = prefs.iter().map(|p| p.trim()).filter(|p| !p.is_empty());
            json!(kept.collect::<Vec<_>>())
        };
        let prefs = with_changes(
            &list(&self.was.prefs),
            &list(&self.now.prefs),
            &json!(current.prefs),
        );
        Ok(Shown {
            config: with_changes(
                &whole::<Config>(&self.was.config).context(config)?,
                &whole::<Config>(&self.now.config).context(config)?,
                &current.config,
            ),
            state: with_changes(
                &whole::<State>(&self.was.state).context(state)?,
                &whole::<State>(&self.now.state).context(state)?,
                &current.state,
            ),
            prefs: serde_json::from_value(prefs)?,
            autostart: if self.was.autostart == self.now.autostart {
                current.autostart
            } else {
                self.now.autostart
            },
        })
    }
}

/// `value` with every field a `T` has, so two of them compare field by field.
fn whole<T: DeserializeOwned + Serialize>(value: &Value) -> Result<Value> {
    Ok(serde_json::to_value(serde_json::from_value::<T>(
        value.clone(),
    )?)?)
}

/// `current` with what changed between `was` and `now`, and nothing else.
fn with_changes(was: &Value, now: &Value, current: &Value) -> Value {
    if was == now {
        return current.clone();
    }
    if was == current {
        return now.clone();
    }
    match (was, now, current) {
        (Value::Object(was), Value::Object(now), Value::Object(current)) => {
            let mut out = current.clone();
            for key in was.keys().filter(|k| !now.contains_key(*k)) {
                out.remove(key);
            }
            for (key, n) in now {
                let w = was.get(key).unwrap_or(&Value::Null);
                if w == n {
                    continue;
                }
                let c = current.get(key).unwrap_or(&Value::Null);
                out.insert(key.clone(), with_changes(w, n, c));
            }
            Value::Object(out)
        }
        (Value::Array(was), Value::Array(now), Value::Array(current)) => {
            Value::Array(list_with_changes(was, now, current))
        }
        _ => now.clone(),
    }
}

/// A list with its changes: entries added or removed in the window, and those added or removed
/// elsewhere.
fn list_with_changes(was: &[Value], now: &[Value], current: &[Value]) -> Vec<Value> {
    // Removed elsewhere, and left alone in the window: it stays removed.
    let mut out: Vec<Value> = now
        .iter()
        .filter(|n| current.contains(n) || !was.contains(n))
        .cloned()
        .collect();
    for c in current {
        if !was.contains(c) && !out.contains(c) {
            out.push(c.clone());
        }
    }
    out
}

/// What saving changed, for the running app.
#[derive(Debug, Default, PartialEq)]
pub struct Saved {
    /// Something only read when Wayfinder starts changed (the hotkeys, the names, the
    /// microphone, the menu's language).
    pub restart: bool,
    /// The caption's look changed: the running app shows the new one.
    pub caption: bool,
}

/// The settings read again, with what the user changed in the window and has not saved on top:
/// `snapshot` as at the start, and `now`, what the window shows from here on.
pub fn refresh(config_path: &Path, changes: &Changes) -> Result<Value> {
    let snapshot = snapshot(config_path)?;
    let current = Shown {
        config: snapshot["config"].clone(),
        state: snapshot["state"].clone(),
        prefs: serde_json::from_value(snapshot["preferences"].clone())?,
        autostart: snapshot["autostart"] == true,
    };
    let now = changes.over(current)?;
    Ok(json!({ "snapshot": snapshot, "now": now }))
}

/// Checks `changes` and writes them over what the files say now. Nothing is written when a value
/// is wrong.
pub fn save(config_path: &Path, changes: &Changes) -> Result<Saved> {
    let text = read_config(config_path)?;
    let old = Config::parse(&text)?;
    let old_state = State::load();
    let asked = changes.over(Shown::current(&old, &old_state)?)?;
    let new: Config = serde_json::from_value(asked.config)?;
    check(&new)?;
    let new_text = merged(
        &text,
        &serde_json::to_value(&old)?,
        &serde_json::to_value(&new)?,
    )?;
    // What is written must read back as what was asked for.
    let reread = Config::parse(&new_text).context("the settings would not read back")?;
    if serde_json::to_value(&reread)? != serde_json::to_value(&new)? {
        bail!("the settings would not read back as they were set");
    }
    let new_state: State = serde_json::from_value(asked.state)?;

    let saved = Saved {
        restart: old.hotkey != new.hotkey
            || old.do_hotkey != new.do_hotkey
            || old.wake != new.wake
            || old.microphone != new.microphone
            || old.name != new.name
            || old.ui_language != new.ui_language
            || old_state.wake_off != new_state.wake_off
            || old_state.speech_language != new_state.speech_language,
        caption: old_state.caption_style != new_state.caption_style
            || old_state.caption_size != new_state.caption_size,
    };
    if new_text != text {
        crate::config::replace_file(config_path, &new_text)?;
    }
    if new_state != old_state {
        new_state.save()?;
    }
    if asked.prefs != crate::preferences::load() {
        crate::preferences::save(&asked.prefs)?;
    }
    if asked.autostart != crate::autostart::is_enabled() {
        crate::autostart::set(asked.autostart)?;
    }
    Ok(saved)
}

/// The settings file's text; empty when there is none. One that is there and cannot be read (a
/// program holds it) is an error: taken for an empty one, it would be written over.
fn read_config(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        read => read.with_context(|| format!("reading {}", path.display())),
    }
}

/// Writes `new` over the settings file as `save` does: only the values that differ change, the
/// rest of the file (comments, order) stays, and nothing is written unless it reads back as `new`.
pub fn write_config(config_path: &Path, new: &Config) -> Result<()> {
    let text = read_config(config_path)?;
    let old = Config::parse(&text)?;
    let new_text = merged(
        &text,
        &serde_json::to_value(&old)?,
        &serde_json::to_value(new)?,
    )?;
    let reread = Config::parse(&new_text).context("the settings would not read back")?;
    if serde_json::to_value(&reread)? != serde_json::to_value(new)? {
        bail!("the settings would not read back as they were set");
    }
    if new_text != text {
        crate::config::replace_file(config_path, &new_text)?;
    }
    Ok(())
}

/// The values a file cannot catch by its kinds alone.
fn check(config: &Config) -> Result<()> {
    parse_hotkey(&config.hotkey).with_context(|| format!("the hotkey \"{}\"", config.hotkey))?;
    if !config.do_hotkey.trim().is_empty() {
        parse_hotkey(&config.do_hotkey)
            .with_context(|| format!("the \"do it\" hotkey \"{}\"", config.do_hotkey))?;
    }
    let accent = config.accent.trim();
    if !accent.is_empty()
        && !(accent.len() == 7
            && accent.starts_with('#')
            && accent[1..].chars().all(|c| c.is_ascii_hexdigit()))
    {
        bail!("the color \"{accent}\" is not #RRGGBB");
    }
    if config.name.trim().is_empty() {
        bail!("the name is empty");
    }
    Ok(())
}

/// `text` with the values that differ between `old` and `new` changed, and nothing else.
pub fn merged(text: &str, old: &Value, new: &Value) -> Result<String> {
    let mut doc: DocumentMut = text.parse().context("the config file is not valid TOML")?;
    apply(doc.as_table_mut(), old, new, &[])?;
    let out = doc.to_string();
    // The file's own line endings stay.
    Ok(if text.contains("\r\n") {
        out.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        out
    })
}

fn apply(table: &mut Table, old: &Value, new: &Value, at: &[&str]) -> Result<()> {
    let empty = Map::new();
    let old = old.as_object().unwrap_or(&empty);
    let Some(new) = new.as_object() else {
        bail!("{} is not a table", at.join("."));
    };
    for (key, n) in new {
        let o = old.get(key).unwrap_or(&Value::Null);
        if o == n {
            continue;
        }
        let mut path = at.to_vec();
        path.push(key);
        match n {
            Value::Null => {
                table.remove(key);
            }
            Value::Object(_) => {
                let item = table
                    .entry(key)
                    .or_insert_with(|| Item::Table(Table::new()));
                let sub = item
                    .as_table_mut()
                    .with_context(|| format!("[{}] is not written as a table", path.join(".")))?;
                apply(sub, o, n, &path)?;
            }
            _ => {
                let mut value =
                    to_toml(n).with_context(|| format!("{} cannot be written", path.join(".")))?;
                match table.get_mut(key) {
                    // The comment after the value stays.
                    Some(Item::Value(was)) => {
                        *value.decor_mut() = was.decor().clone();
                        *was = value;
                    }
                    _ => {
                        table.insert(key, Item::Value(value));
                    }
                }
            }
        }
    }
    Ok(())
}

/// A JSON value as a TOML one. A number that came from an `f32` is written as its shortest
/// decimal (1.1, not 1.100000023841858).
fn to_toml(v: &Value) -> Result<toml_edit::Value> {
    Ok(match v {
        Value::Bool(b) => (*b).into(),
        Value::String(s) => s.as_str().into(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.into()
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).context("a number too big")?.into()
            } else {
                let f = n.as_f64().context("not a number")?;
                let short = f as f32;
                if f64::from(short) == f {
                    format!("{short}").parse::<f64>()?.into()
                } else {
                    f.into()
                }
            }
        }
        Value::Array(items) => {
            let mut array = toml_edit::Array::new();
            for item in items {
                array.push(to_toml(item)?);
            }
            array.into()
        }
        Value::Null | Value::Object(_) => bail!("not a plain value"),
    })
}

/// What the window shows (`config` and `state`), as settings.
fn of_window(config: &Value, state: &Value) -> Result<(Config, State)> {
    Ok((
        serde_json::from_value(config.clone())
            .context("a setting has a value of the wrong kind")?,
        serde_json::from_value(state.clone()).context("a menu choice has a wrong value")?,
    ))
}

/// The settings as they come, except what `keep_own` keeps of those in the window.
pub fn defaults(config: &Value, state: &Value) -> Result<Value> {
    let (current, _) = of_window(config, state)?;
    let mut config = Config::default();
    keep_own(&mut config, &current);
    Ok(json!({ "config": config, "state": State::default() }))
}

/// Keeps in `config` what belongs to this PC or keeps windows private: the names it answers to,
/// the blocked and private windows and where the session log goes.
fn keep_own(config: &mut Config, current: &Config) {
    config.wake.words = current.wake.words.clone();
    config.blocked_windows = current.blocked_windows.clone();
    config.block_password_managers = current.block_password_managers;
    config.capture_terminals = current.capture_terminals;
    config.journal.private = current.journal.private.clone();
    config.journal.dir = current.journal.dir.clone();
    config.journal.file = current.journal.file.clone();
    config.journal.header = current.journal.header.clone();
}

/// A template's settings and menu choices for the window, over what it shows now: what `keep_own`
/// keeps stays.
fn from_template(template: (Config, State), current: (Config, State)) -> (Config, State) {
    let (mut config, state) = template;
    keep_own(&mut config, &current.0);
    (config, state)
}

/// `%APPDATA%\wayfinder\templates`.
fn templates_dir() -> Result<PathBuf> {
    Ok(config_dir()?.join("templates"))
}

/// The templates' names, sorted.
pub fn template_names() -> Vec<String> {
    let mut names: Vec<String> = templates_dir()
        .ok()
        .and_then(|d| std::fs::read_dir(d).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            (path.extension()? == "json")
                .then(|| path.file_stem()?.to_str().map(str::to_string))
                .flatten()
        })
        .collect();
    names.sort_by_key(|n| n.to_lowercase());
    names
}

/// A template's file. Its name is letters, digits, spaces, `-` and `_`, so it cannot leave the
/// folder.
fn template_file(name: &str) -> Result<PathBuf> {
    let name = name.trim();
    let fits = !name.is_empty()
        && name.chars().count() <= NAME_CHARS
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == ' ' || c == '-' || c == '_');
    if !fits {
        bail!("a template's name is 1 to {NAME_CHARS} letters, digits, spaces, - or _");
    }
    Ok(templates_dir()?.join(format!("{name}.json")))
}

/// Saves the settings and the menu's choices as shown, under `name` (replacing one with it).
pub fn save_template(name: &str, config: &Value, state: &Value) -> Result<()> {
    let (config, state) = of_window(config, state)?;
    check(&config)?;
    let path = template_file(name)?;
    std::fs::create_dir_all(templates_dir()?)?;
    let body = json!({ "config": config, "state": state });
    std::fs::write(&path, serde_json::to_string_pretty(&body)?)
        .with_context(|| format!("writing {}", path.display()))
}

/// A template's settings and menu choices, over the `config` and `state` the window shows (see
/// `from_template`). A setting added since it was saved has its default.
pub fn load_template(name: &str, config: &Value, state: &Value) -> Result<Value> {
    let path = template_file(name)?;
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let body: Value = serde_json::from_str(&text)?;
    let template = of_window(&body["config"], &body["state"])?;
    let (config, state) = from_template(template, of_window(config, state)?);
    Ok(json!({ "config": config, "state": state }))
}

pub fn delete_template(name: &str) -> Result<()> {
    let path = template_file(name)?;
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "\
# My settings.
name = \"Helper\"   # what it is called
hotkey = \"Ctrl+Alt+Space\"

# Which Gemini.
[gemini]
model = \"gemini-a\"
vocabulary = [\"Demo\"]
";

    fn values(text: &str) -> Value {
        serde_json::to_value(Config::parse(text).unwrap()).unwrap()
    }

    #[test]
    fn only_what_changed_is_written_and_comments_stay() {
        let old = values(FILE);
        let mut new = old.clone();
        new["name"] = json!("Guide");
        new["gemini"]["model"] = json!("gemini-b");
        new["voice"]["speed"] = json!(f64::from(1.1f32));
        let text = merged(FILE, &old, &new).unwrap();
        assert!(text.contains("# My settings."));
        assert!(text.contains("name = \"Guide\"   # what it is called"));
        assert!(text.contains("model = \"gemini-b\""));
        assert!(text.contains("speed = 1.1\n"), "{text}");
        assert!(text.contains("# Which Gemini."));
        assert_eq!(values(&text), new);
    }

    #[test]
    fn nothing_changed_writes_the_same_text() {
        let old = values(FILE);
        assert_eq!(merged(FILE, &old, &old).unwrap(), FILE);
        // Windows line endings too.
        let crlf = FILE.replace('\n', "\r\n");
        assert_eq!(merged(&crlf, &old, &old).unwrap(), crlf);
        let mut new = old.clone();
        new["max_steps"] = json!(25);
        let text = merged(&crlf, &old, &new).unwrap();
        assert!(text.contains("max_steps = 25\r\n") && !text.replace("\r\n", "").contains('\n'));
    }

    fn shown(text: &str, state: &State, prefs: &[&str]) -> Shown {
        Shown {
            config: values(text),
            state: serde_json::to_value(state).unwrap(),
            prefs: prefs.iter().map(|p| p.to_string()).collect(),
            autostart: false,
        }
    }

    #[test]
    fn only_what_was_changed_in_the_window_is_saved() {
        let was = shown(FILE, &State::default(), &["Prefer Outlook", "Be brief"]);
        let mut now = was.clone();
        now.config["max_steps"] = json!(45);
        now.config["blocked_windows"] = json!(["Bank"]);
        now.state["pace"] = json!("fast");
        now.prefs = vec!["Prefer Thunderbird".into(), "Be brief".into()];
        // Meanwhile: lines edited by hand, a choice made in the menu, a preference by voice and
        // Wayfinder set to start with Windows.
        let edited = FILE.replace(
            "hotkey = \"Ctrl+Alt+Space\"",
            "hotkey = \"Ctrl+Alt+K\"\nblocked_windows = [\"Passwords\"]",
        );
        let menu = State {
            speak_off: true,
            ..State::default()
        };
        let told = ["Prefer Outlook", "Be brief", "Use metric units"];
        let mut current = shown(&edited, &menu, &told);
        current.autostart = true;
        let saved = Changes { was, now }.over(current.clone()).unwrap();
        assert_eq!(saved.config["max_steps"], json!(45));
        assert_eq!(saved.config["hotkey"], json!("Ctrl+Alt+K"));
        assert_eq!(
            saved.config["blocked_windows"],
            json!(["Bank", "Passwords"])
        );
        assert_eq!(saved.state["pace"], json!("fast"));
        assert_eq!(saved.state["speak_off"], json!(true));
        assert_eq!(
            saved.prefs,
            ["Prefer Thunderbird", "Be brief", "Use metric units"]
        );
        assert!(saved.autostart);
        // What is written keeps the lines edited by hand.
        let text = merged(&edited, &current.config, &saved.config).unwrap();
        assert!(text.contains("hotkey = \"Ctrl+Alt+K\""), "{text}");
        assert_eq!(values(&text), saved.config);
    }

    #[test]
    fn nothing_changed_in_the_window_leaves_what_changed_elsewhere() {
        let was = shown(FILE, &State::default(), &["Be brief"]);
        let menu = State {
            speak_off: true,
            ..State::default()
        };
        let current = shown(&FILE.replace("gemini-a", "gemini-c"), &menu, &[]);
        let changes = Changes {
            now: was.clone(),
            was,
        };
        assert_eq!(changes.over(current.clone()).unwrap(), current);
    }

    #[test]
    fn what_was_removed_on_either_side_stays_removed() {
        let list = |items: &[&str]| json!(items);
        let merged = |was: &[&str], now: &[&str], current: &[&str]| {
            with_changes(&list(was), &list(now), &list(current))
        };
        assert_eq!(
            merged(&["a", "b", "c"], &["b", "c"], &["a", "b", "d"]),
            list(&["b", "d"])
        );
        assert_eq!(
            merged(&["a"], &["a", "b"], &["a", "b", "c"]),
            list(&["a", "b", "c"]),
            "added on both sides: once"
        );
    }

    #[test]
    fn a_settings_file_that_cannot_be_read_is_not_taken_for_an_empty_one() {
        let dir = std::env::temp_dir().join(format!("wf-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        assert_eq!(read_config(&path).unwrap(), "");
        std::fs::write(&path, b"name = \"caf\xe9\"\n").unwrap();
        assert!(read_config(&path).is_err());
        assert!(write_config(&path, &Config::default()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"name = \"caf\xe9\"\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn wrong_values_are_caught() {
        let mut config = Config::parse(FILE).unwrap();
        assert!(check(&config).is_ok());
        config.accent = "pink".into();
        assert!(check(&config).is_err());
        config.accent = "#ff3d7f".into();
        config.hotkey = "Ctrl+Nothing+".into();
        assert!(check(&config).is_err());
    }

    #[test]
    fn a_template_name_stays_in_its_folder() {
        assert!(template_file("Para la cama").is_ok());
        assert!(template_file("..\\config").is_err());
        assert!(template_file("a/b").is_err());
        assert!(template_file("").is_err());
        assert!(template_file(&"x".repeat(NAME_CHARS + 1)).is_err());
    }

    #[test]
    fn a_template_leaves_alone_what_is_of_this_pc_or_private() {
        use crate::config::Pace::{Balanced, Fast};
        // Saved long ago: nothing blocked yet, and password managers let through.
        let old = Config::parse("max_steps = 5\nblock_password_managers = false\n").unwrap();
        let now = Config::parse("blocked_windows = [\"Bank\"]\n[journal]\nprivate = [\"Work\"]\n")
            .unwrap();
        let picked = |pace| State {
            pace,
            ..State::default()
        };
        let (config, state) = from_template((old, picked(Fast)), (now, picked(Balanced)));
        // What a template is for.
        assert_eq!(config.max_steps, 5);
        assert_eq!(state.pace, Fast);
        // What it leaves alone.
        assert_eq!(config.blocked_windows, ["Bank"]);
        assert!(config.block_password_managers);
        assert_eq!(config.journal.private, ["Work"]);
    }

    #[test]
    fn the_defaults_keep_what_is_private() {
        let mut config = serde_json::to_value(Config::parse(FILE).unwrap()).unwrap();
        config["blocked_windows"] = json!(["Passwords"]);
        config["block_password_managers"] = json!(false);
        let state = State {
            pace: crate::config::Pace::Fast,
            ..State::default()
        };
        let d = defaults(&config, &serde_json::to_value(state).unwrap()).unwrap();
        assert_eq!(d["config"]["blocked_windows"], json!(["Passwords"]));
        assert_eq!(d["config"]["block_password_managers"], json!(false));
        assert_eq!(d["config"]["name"], json!("Wayfinder"));
        assert_eq!(d["state"]["pace"], json!("balanced"));
    }
}
