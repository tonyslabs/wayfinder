//! What the user asked Wayfinder to keep in mind on every request ("prefer Outlook for email",
//! "prefiero Spotify a YouTube Music"): a short text file in the settings folder, written by voice
//! ("remember that…", "recuerda que…", "de ahora en adelante…") or by hand, and emptied by "forget
//! what I told you" / "olvida lo que te dije" or the icon's menu.
//!
//! Each line goes to Gemini as a note, so it is no place for a password.

use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::apps;
use crate::config::config_dir;
use crate::intent;

/// At most this many preferences reach the model, the newest ones.
const MOST: usize = 20;
/// The longest a preference may be.
const LONGEST: usize = 200;

const HEADER: &str = "# What Wayfinder keeps in mind on every request, one per line.\n\
# Say \"remember that…\" / \"recuerda que…\" to add one, or write it here.\n\
# Say \"forget what I told you\" / \"olvida lo que te dije\" to empty it. Never a password.\n";

/// A spoken request about the preferences themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Keep this in mind from now on.
    Remember(String),
    /// Forget every preference.
    Forget,
}

/// Starts that ask to keep something in mind; the rest of the request is what to keep.
const REMEMBER_STARTS: &[&str] = &[
    "remember that",
    "remember",
    "from now on",
    "keep in mind that",
    "recuerda que",
    "recuerda",
    "de ahora en adelante",
    "a partir de ahora",
    "ten en cuenta que",
];

/// Requests that empty the preferences, when nothing else follows (see `FORGET_ENDS`).
const FORGET_STARTS: &[&str] = &[
    "forget what i told you",
    "forget my preferences",
    "forget everything",
    "forget all my preferences",
    "olvida lo que te dije",
    "olvida mis preferencias",
    "olvida todo",
    "olvida todas mis preferencias",
];

/// What may follow them: "olvida todo lo que te dije, por favor". "Olvida todo eso y abre
/// Spotify" is another request, and what was kept stays.
const FORGET_ENDS: &[&str] = &[
    "lo", "que", "te", "dije", "sobre", "mi", "antes", "ya", "ahora", "por", "favor", "porfa", "i",
    "told", "you", "about", "me", "before", "now", "please",
];

/// Words a request may start with that say nothing yet.
const FILLERS: &[&str] = &[
    "please",
    "ok",
    "okay",
    "hey",
    "por favor",
    "oye",
    "bueno",
    "y",
    "and",
];

/// What a request asks about the preferences, if anything.
pub fn command(text: &str) -> Option<Command> {
    let mut plain = apps::plain(text);
    let mut skipped = 0;
    'fillers: loop {
        for f in FILLERS {
            if let Some(rest) = plain.strip_prefix(f)
                && (rest.is_empty() || rest.starts_with(' '))
            {
                plain = rest.trim_start().to_string();
                skipped += f.split_whitespace().count();
                continue 'fillers;
            }
        }
        break;
    }
    let starts = |phrase: &str| {
        plain
            .strip_prefix(phrase)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    };
    if FORGET_STARTS
        .iter()
        .any(|f| starts(f) && intent::only_ends_with(&plain[f.len()..], FORGET_ENDS))
    {
        return Some(Command::Forget);
    }
    let phrase = REMEMBER_STARTS.iter().find(|r| starts(r))?;
    // What to keep, in the user's own words: the original text after as many words as the
    // fillers and the start took.
    let drop = skipped + phrase.split_whitespace().count();
    let kept: Vec<&str> = text.split_whitespace().skip(drop).collect();
    let kept = kept
        .join(" ")
        .trim_matches(|c: char| c.is_whitespace() || ",:;.".contains(c))
        .to_string();
    if kept.chars().count() < 3 {
        return None;
    }
    let mut chars = kept.chars();
    let kept = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => kept,
    };
    Some(Command::Remember(kept))
}

/// Where the preferences are kept: `preferences.md` in the settings folder.
pub fn path() -> Result<PathBuf> {
    Ok(config_dir()?.join("preferences.md"))
}

/// The preferences, oldest first: one per line, without comments, list marks or blank lines;
/// at most the newest `MOST`, each cut to `LONGEST` characters.
pub fn load() -> Vec<String> {
    path()
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|text| parse(&text))
        .unwrap_or_default()
}

fn parse(text: &str) -> Vec<String> {
    let all: Vec<String> = text
        .lines()
        .map(|l| l.trim().trim_start_matches(['-', '*']).trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|l| l.chars().take(LONGEST).collect())
        .collect();
    let skip = all.len().saturating_sub(MOST);
    all.into_iter().skip(skip).collect()
}

/// Adds a preference at the end of the file (made with its header when missing).
pub fn remember(preference: &str) -> Result<()> {
    let path = path()?;
    let mut text = std::fs::read_to_string(&path).unwrap_or_else(|_| HEADER.to_string());
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&format!("- {}\n", preference.trim()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
}

/// Writes the preferences as `list`, under the file's header, keeping the old file as
/// `preferences.md.bak` (the settings window).
pub fn save(list: &[String]) -> Result<()> {
    let path = path()?;
    if path.exists() {
        let _ = std::fs::copy(&path, path.with_extension("md.bak"));
    }
    let mut text = HEADER.to_string();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    for p in list {
        let p = p.split_whitespace().collect::<Vec<_>>().join(" ");
        if !p.is_empty() {
            text.push_str(&format!("- {p}\n"));
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))
}

/// Empties the preferences, keeping the old file as `preferences.md.bak`.
pub fn forget() -> Result<()> {
    let path = path()?;
    if path.exists() {
        let _ = std::fs::copy(&path, path.with_extension("md.bak"));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, HEADER).with_context(|| format!("writing {}", path.display()))
}

/// The file with its header, made when missing, so the menu can open it.
pub fn ensure() -> Result<PathBuf> {
    let path = path()?;
    if !path.exists() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, HEADER)?;
    }
    Ok(path)
}

/// The preferences as notes for the model.
pub fn notes(preferences: &[String]) -> Vec<String> {
    preferences
        .iter()
        .map(|p| format!("The user asked you to keep in mind: {p}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_are_told_by_voice() {
        assert_eq!(
            command("Remember that I prefer Outlook for email."),
            Some(Command::Remember("I prefer Outlook for email".into()))
        );
        assert_eq!(
            command("Oye, recuerda que prefiero Spotify a YouTube Music"),
            Some(Command::Remember("Prefiero Spotify a YouTube Music".into()))
        );
        assert_eq!(
            command("De ahora en adelante, abre los PDF con Edge"),
            Some(Command::Remember("Abre los PDF con Edge".into()))
        );
        assert_eq!(command("Olvida lo que te dije"), Some(Command::Forget));
        for all in [
            "Olvida todo lo que te dije, por favor",
            "Forget everything I told you",
        ] {
            assert_eq!(command(all), Some(Command::Forget), "{all}");
        }
        for other in [
            "Olvida todo eso y abre Spotify",
            "Forget everything and open Notepad",
            "Olvida lo que te dije del correo",
        ] {
            assert_eq!(command(other), None, "{other}");
        }
        assert_eq!(
            command("Please forget my preferences."),
            Some(Command::Forget)
        );
        assert_eq!(command("Recuerda"), None, "nothing to keep");
        assert_eq!(command("¿Dónde está el historial?"), None);
        assert_eq!(
            command("Remove the last row"),
            None,
            "«remove» is not «remember»"
        );
    }

    #[test]
    fn the_file_is_read_line_by_line() {
        let text = format!("{HEADER}\n- Prefer Outlook\n* Use metric units\n\nanswer briefly\n");
        assert_eq!(
            parse(&text),
            vec!["Prefer Outlook", "Use metric units", "answer briefly"]
        );
        let many: String = (0..30).map(|i| format!("- p{i}\n")).collect();
        let kept = parse(&many);
        assert_eq!(kept.len(), MOST);
        assert_eq!(kept[0], "p10", "the newest are kept");
        assert_eq!(parse(&format!("- {}\n", "x".repeat(500)))[0].len(), LONGEST);
    }
}
