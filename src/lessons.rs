//! What Wayfinder learns from the user, kept on this computer only.
//!
//! A lesson says "for this request, in this app, the answer is this element". It is learned when
//! the user's own (physical) click confirms it:
//!
//! - **clicked**: the user clicked what Wayfinder pointed at;
//! - **corrected**: the user said it was wrong ("no, it's in the View menu"), Wayfinder pointed
//!   again with that correction in mind, and the user clicked the new element;
//! - **observed**: right after an answer, the user clicked a different element of the same
//!   window. That may be unrelated, so it only counts once it has happened twice.
//!
//! Lessons are used before asking the model: the same request again, in the same app, with the
//! element still on screen, is answered from memory; a similar one gives the model a hint.
//! Nothing is retrained: lessons are plain JSON in `%LOCALAPPDATA%\wayfinder\lessons.json`,
//! which the user can read, edit or delete. They never hold what was typed, and nothing is
//! learned in a private window (`agent::useful_path`, `voice`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::clock::Stamp;
use crate::config::data_dir;
use crate::logged;
use crate::uia::UiElement;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum How {
    Clicked,
    Corrected,
    Observed,
    /// "Do it" finished the task this way (`path`).
    Done,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lesson {
    /// The app's process name, as `calculatorapp.exe`.
    pub app: String,
    /// The request as it was said the first time.
    pub request: String,
    /// The request reduced to its meaningful words, for matching.
    pub key: String,
    /// The element: its name and kind, as UI Automation gives them.
    pub name: String,
    pub kind: String,
    /// What Wayfinder said, to say it again from memory.
    pub reply: String,
    pub label: String,
    pub how: How,
    pub hits: u32,
    pub first: String,
    pub last: String,
    /// For "do it": the steps that worked, wrong turns left out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub path: Vec<String>,
}

impl Lesson {
    /// Observed lessons need to happen twice before they are trusted.
    pub fn trusted(&self) -> bool {
        self.how != How::Observed || self.hits >= 2
    }

    /// The answer can come from memory without asking the model.
    fn certain(&self) -> bool {
        self.how == How::Corrected || self.hits >= 2
    }
}

/// What memory says about a request.
#[derive(Debug, PartialEq)]
pub enum Recall<'a> {
    Nothing,
    /// Similar requests and their answers, to give the model as hints.
    Hints(Vec<&'a Lesson>),
    /// The same request with a certain answer that is on screen: no need for the model.
    Known(&'a Lesson, &'a UiElement),
}

/// The step of a path that typed on the keyboard: what was typed is left out.
pub const TYPED_KEYS: &str = "type on the keyboard";
/// How that step was saved before, with the text after it.
const OLD_TYPED_KEYS: &str = "click keys \"";

/// Requests at least this similar (shared meaningful words) are hinted.
const HINT_SIMILARITY: f32 = 0.5;
const MAX_HINTS: usize = 3;

#[derive(Default)]
pub struct Lessons {
    path: Option<PathBuf>,
    pub items: Vec<Lesson>,
}

impl Lessons {
    pub fn path() -> Result<PathBuf> {
        Ok(data_dir()?.join("lessons.json"))
    }

    /// The saved lessons; none if there is no file.
    pub fn load() -> Self {
        match Self::path() {
            Ok(path) => Self::load_from(path),
            Err(_) => Self::default(),
        }
    }

    /// The lessons in `path`. A file that cannot be read is put aside, since the next lesson
    /// would be written over it; if not even that works, nothing is saved this time.
    fn load_from(path: PathBuf) -> Self {
        let read = match std::fs::read_to_string(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e.into()),
            // Some editors start a file with a byte order mark, which is not JSON.
            Ok(text) => serde_json::from_str(text.trim_start_matches('\u{feff}'))
                .map_err(anyhow::Error::from),
        };
        let items = match read {
            Ok(items) => items,
            Err(e) => {
                // What is wrong in the file may be told with a piece of it.
                let why = logged::unquoted(&format!("{e:#}"));
                let aside = (1..)
                    .map(|n| path.with_extension(format!("damaged-{n}.json")))
                    .find(|p| !p.exists())
                    .expect("some number is free");
                let kept = std::fs::rename(&path, &aside);
                match &kept {
                    Ok(()) => log::warn!(
                        "the lessons could not be read ({why}): kept as {}, and learning starts over",
                        aside.display()
                    ),
                    Err(e) => log::warn!(
                        "the lessons could not be read ({why}) or put aside ({e}): what is \
                         learned now is not saved"
                    ),
                }
                return Self {
                    path: kept.is_ok().then_some(path),
                    items: Vec::new(),
                };
            }
        };
        let mut lessons = Self {
            path: Some(path),
            items,
        };
        if lessons.drop_typed_text()
            && let Err(e) = lessons.save()
        {
            log::warn!("could not save the lessons without the text typed: {e:#}");
        }
        lessons
    }

    /// Takes out the text that older versions saved with a step that typed on the keyboard.
    /// Whether there was any.
    fn drop_typed_text(&mut self) -> bool {
        let mut any = false;
        for step in self.items.iter_mut().flat_map(|l| &mut l.path) {
            if step.starts_with(OLD_TYPED_KEYS) {
                *step = TYPED_KEYS.into();
                any = true;
            }
        }
        any
    }

    /// Writes through a file beside it, so a failure halfway leaves the old one.
    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let part = path.with_extension("json.part");
        std::fs::write(&part, serde_json::to_string_pretty(&self.items)?)
            .with_context(|| format!("writing {}", part.display()))?;
        std::fs::rename(&part, path).with_context(|| format!("replacing {}", path.display()))
    }

    /// Deletes the file at `path` and those put aside or left half written beside it.
    pub fn forget(path: &Path) -> Result<()> {
        let (Some(dir), Some(name)) = (path.parent(), path.file_stem()) else {
            return Ok(());
        };
        let start = format!("{}.", name.to_string_lossy());
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().into_owned();
            let ours = file.strip_prefix(&start).is_some_and(|rest| {
                matches!(rest, "json" | "json.part") || rest.starts_with("damaged-")
            });
            if ours {
                std::fs::remove_file(entry.path())
                    .with_context(|| format!("deleting {}", entry.path().display()))?;
            }
        }
        Ok(())
    }

    /// Records a lesson, or makes an existing one stronger. Returns it.
    #[allow(clippy::too_many_arguments)]
    pub fn learn(
        &mut self,
        app: &str,
        request: &str,
        name: &str,
        kind: &str,
        reply: &str,
        label: &str,
        how: How,
        now: Stamp,
    ) -> &Lesson {
        let app = app.to_lowercase();
        let key = key(request);
        let at = now.full();
        let index = match self.items.iter().position(|l| {
            l.app == app && l.key == key && l.kind == kind && same_name(&l.name, name)
        }) {
            Some(i) => {
                let l = &mut self.items[i];
                l.hits += 1;
                l.last = at;
                l.name = name.to_string();
                // A confirmed answer outranks an observed click; a correction outranks both.
                if how == How::Corrected || l.how == How::Observed {
                    l.how = how;
                }
                if !reply.is_empty() {
                    l.reply = reply.to_string();
                    l.label = label.to_string();
                }
                i
            }
            None => {
                self.items.push(Lesson {
                    app,
                    request: request.to_string(),
                    key,
                    name: name.to_string(),
                    kind: kind.to_string(),
                    reply: reply.to_string(),
                    label: label.to_string(),
                    how,
                    hits: 1,
                    first: at.clone(),
                    last: at,
                    path: Vec::new(),
                });
                self.items.len() - 1
            }
        };
        // A corrected request forgets the answers it replaced.
        if how == How::Corrected {
            let keep = self.items[index].clone();
            self.items
                .retain(|l| !(l.app == keep.app && l.key == keep.key && *l != keep));
            return self.items.iter().find(|l| **l == keep).expect("just kept");
        }
        &self.items[index]
    }

    /// Records how "do it" finished a task. The same task again replaces the path.
    pub fn learn_path(
        &mut self,
        app: &str,
        request: &str,
        path: Vec<String>,
        now: Stamp,
    ) -> &Lesson {
        let app = app.to_lowercase();
        let key = key(request);
        let at = now.full();
        match self
            .items
            .iter()
            .position(|l| l.app == app && l.key == key && l.how == How::Done)
        {
            Some(i) => {
                let l = &mut self.items[i];
                if l.path == path {
                    l.hits += 1;
                } else {
                    l.path = path;
                    l.hits = 1;
                }
                l.last = at;
                &self.items[i]
            }
            None => {
                self.items.push(Lesson {
                    app,
                    request: request.to_string(),
                    key,
                    name: String::new(),
                    kind: String::new(),
                    reply: String::new(),
                    label: String::new(),
                    how: How::Done,
                    hits: 1,
                    first: at.clone(),
                    last: at,
                    path,
                });
                self.items.last().expect("just pushed")
            }
        }
    }

    /// Paths that finished similar tasks in `app`, most similar first.
    pub fn paths_for(&self, app: &str, request: &str) -> Vec<&Lesson> {
        let app = app.to_lowercase();
        let wanted = key(request);
        let mut found: Vec<(f32, &Lesson)> = self
            .items
            .iter()
            .filter(|l| l.app == app && !l.path.is_empty())
            .map(|l| (similarity(&l.key, &wanted), l))
            .filter(|(s, _)| *s >= HINT_SIMILARITY)
            .collect();
        found.sort_by(|a, b| b.0.total_cmp(&a.0));
        found.into_iter().map(|(_, l)| l).take(2).collect()
    }

    /// What memory knows about `request` in `app`, given the elements on screen now.
    pub fn recall<'a>(&'a self, app: &str, request: &str, elements: &'a [UiElement]) -> Recall<'a> {
        let app = app.to_lowercase();
        let wanted = key(request);
        let on_screen = |l: &Lesson| {
            elements
                .iter()
                .find(|e| e.kind == l.kind && same_name(&e.name, &l.name))
        };
        let mut scored: Vec<(f32, &Lesson)> = self
            .items
            .iter()
            .filter(|l| l.app == app && l.trusted())
            .map(|l| (similarity(&l.key, &wanted), l))
            .filter(|(s, _)| *s >= HINT_SIMILARITY)
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.hits.cmp(&a.1.hits)));
        if let Some((_, best)) = scored.first()
            && best.key == wanted
            && best.certain()
            && let Some(element) = on_screen(best)
        {
            return Recall::Known(best, element);
        }
        let hints: Vec<&Lesson> = scored
            .into_iter()
            .map(|(_, l)| l)
            .filter(|l| on_screen(l).is_some())
            .take(MAX_HINTS)
            .collect();
        if hints.is_empty() {
            Recall::Nothing
        } else {
            Recall::Hints(hints)
        }
    }
}

/// Whether two element names are the same control. Some apps put a state before the name
/// ("There's no history yet. History", later "History"), so the part after the last ". " counts.
pub fn same_name(a: &str, b: &str) -> bool {
    fn tail(s: &str) -> &str {
        s.rsplit_once(". ")
            .map(|(_, t)| t)
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(s)
            .trim()
    }
    a == b || (!tail(a).is_empty() && tail(a) == tail(b))
}

/// Words that carry no meaning for matching requests.
const STOP_WORDS: &[&str] = &[
    "a", "an", "the", "to", "of", "in", "on", "at", "for", "is", "are", "do", "does", "i", "my",
    "me", "can", "how", "where", "what", "which", "it", "this", "that", "please", "el", "la",
    "los", "las", "un", "una", "de", "del", "en", "a", "al", "y", "o", "que", "como", "donde",
    "cual", "esta", "este", "es", "se", "lo", "le", "mi", "me", "por", "para", "favor", "puedo",
];

/// Lowercase, without accents or punctuation, without stop words, sorted: "¿Dónde veo el
/// historial?" and "donde veo historial" have the same key.
pub fn key(request: &str) -> String {
    let plain: String = request
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect();
    let mut words: Vec<&str> = plain
        .split_whitespace()
        .filter(|w| !STOP_WORDS.contains(w))
        .collect();
    words.sort_unstable();
    words.dedup();
    words.join(" ")
}

/// Shared words over all words (Jaccard) of two keys.
pub fn similarity(a: &str, b: &str) -> f32 {
    let a: HashSet<&str> = a.split(' ').filter(|w| !w.is_empty()).collect();
    let b: HashSet<&str> = b.split(' ').filter(|w| !w.is_empty()).collect();
    let union = a.union(&b).count();
    if union == 0 {
        return 0.0;
    }
    a.intersection(&b).count() as f32 / union as f32
}

/// Whether a spoken request is a correction of the previous answer: "no, that's wrong",
/// "No. Está en el menú Ver", "eso no". A request that merely starts with the word ("no encuentro
/// el historial") is not: the "no" has to stand alone, as it is written down ("No," / "No.").
pub fn is_correction(text: &str) -> bool {
    let t = text.trim().to_lowercase();
    let t = t.trim_start_matches(['¡', '¿', '"', '\'', ' ']);
    let alone = t == "no" || t.starts_with("no,") || t.starts_with("no.") || t.starts_with("no!");
    alone
        || [
            "nope",
            "eso no",
            "esa no",
            "ese no",
            "ahí no",
            "ahi no",
            "no es ese",
            "no es esa",
            "no es eso",
            "no es ahí",
            "no es ahi",
            "no era eso",
            "no era ese",
            "está mal",
            "esta mal",
            "te equivocaste",
            "incorrecto",
            "that's wrong",
            "that is wrong",
            "that's not it",
            "wrong",
            "not that",
            "not there",
            "incorrect",
        ]
        .iter()
        .any(|start| t.starts_with(start))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia::Rect;

    fn now() -> Stamp {
        Stamp::parse("2026-12-19 14:00:00").unwrap()
    }

    fn element(name: &str, kind: &'static str) -> UiElement {
        UiElement {
            id: 1,
            name: name.into(),
            full_name: None,
            kind,
            rect: Rect::default(),
        }
    }

    #[test]
    fn keys_ignore_accents_punctuation_and_little_words() {
        assert_eq!(key("¿Dónde veo el historial?"), "historial veo");
        assert_eq!(key("donde VEO historial"), "historial veo");
        assert_eq!(
            key("How do I switch to the scientific calculator?"),
            "calculator scientific switch"
        );
    }

    #[test]
    fn names_with_a_changing_state_are_the_same_control() {
        assert!(same_name("There's no history yet. History", "History"));
        assert!(same_name(
            "Today. History",
            "There's no history yet. History"
        ));
        assert!(!same_name("History", "Memory"));
        assert!(same_name("Save", "Save"));
    }

    #[test]
    fn corrections_are_recognised() {
        assert!(is_correction("No, está en el menú Ver."));
        assert!(is_correction("¡Eso no!"));
        assert!(is_correction("That's wrong, it's under Settings"));
        assert!(is_correction("No es ese, es el de arriba"));
        assert!(!is_correction("Notifications: where are they?"));
        assert!(!is_correction("No encuentro el botón de guardar"));
        assert!(!is_correction("Now show me the history"));
        assert!(!is_correction("¿dónde veo el historial?"));
    }

    #[test]
    fn one_click_hints_two_clicks_answer_from_memory() {
        let screen = vec![element("History", "tab")];
        let mut lessons = Lessons::default();
        let ask = "¿dónde veo el historial?";
        lessons.learn(
            "CalculatorApp.exe",
            ask,
            "History",
            "tab",
            "En la pestaña History.",
            "History",
            How::Clicked,
            now(),
        );
        assert!(matches!(
            lessons.recall("calculatorapp.exe", ask, &screen),
            Recall::Hints(_)
        ));
        lessons.learn(
            "CalculatorApp.exe",
            ask,
            "History",
            "tab",
            "En la pestaña History.",
            "History",
            How::Clicked,
            now(),
        );
        assert!(matches!(
            lessons.recall("CalculatorApp.exe", "Dónde veo el historial", &screen),
            Recall::Known(l, _) if l.hits == 2
        ));
        // Another app, or the element gone from the screen: nothing.
        assert_eq!(lessons.recall("mspaint.exe", ask, &screen), Recall::Nothing);
        assert_eq!(
            lessons.recall("CalculatorApp.exe", ask, &[element("Memory", "tab")]),
            Recall::Nothing
        );
    }

    #[test]
    fn a_correction_is_trusted_at_once_and_replaces_the_wrong_answer() {
        let screen = vec![
            element("Equals", "button"),
            element("Open Navigation", "button"),
        ];
        let mut lessons = Lessons::default();
        let ask = "¿cómo convierto monedas?";
        for _ in 0..2 {
            lessons.learn(
                "calc.exe",
                ask,
                "Equals",
                "button",
                "",
                "",
                How::Clicked,
                now(),
            );
        }
        lessons.learn(
            "calc.exe",
            ask,
            "Open Navigation",
            "button",
            "Abre el menú.",
            "Menú",
            How::Corrected,
            now(),
        );
        assert_eq!(lessons.items.len(), 1);
        assert!(matches!(
            lessons.recall("calc.exe", ask, &screen),
            Recall::Known(l, e) if l.name == "Open Navigation" && e.name == "Open Navigation"
        ));
    }

    #[test]
    fn an_observed_click_counts_only_the_second_time() {
        let screen = vec![element("Eraser", "button")];
        let mut lessons = Lessons::default();
        let ask = "how do I erase part of the drawing";
        lessons.learn(
            "paint.exe",
            ask,
            "Eraser",
            "button",
            "",
            "",
            How::Observed,
            now(),
        );
        assert_eq!(lessons.recall("paint.exe", ask, &screen), Recall::Nothing);
        lessons.learn(
            "paint.exe",
            ask,
            "Eraser",
            "button",
            "",
            "",
            How::Observed,
            now(),
        );
        assert!(matches!(
            lessons.recall("paint.exe", ask, &screen),
            Recall::Known(..)
        ));
    }

    #[test]
    fn a_task_remembers_its_latest_path() {
        let mut lessons = Lessons::default();
        let task = "cambia a modo científico";
        let path = vec!["click button \"Open Navigation\"".to_string()];
        lessons.learn_path("calc.exe", task, path.clone(), now());
        lessons.learn_path("calc.exe", task, path.clone(), now());
        assert_eq!(lessons.items[0].hits, 2);
        lessons.learn_path("calc.exe", task, vec!["press Tab".into()], now());
        assert_eq!(lessons.items.len(), 1);
        assert_eq!(lessons.items[0].hits, 1);
        assert_eq!(
            lessons
                .paths_for("CALC.EXE", "cambia al modo científico")
                .len(),
            1
        );
        assert!(lessons.paths_for("paint.exe", task).is_empty());
        // A path is not an element to point at.
        assert_eq!(lessons.recall("calc.exe", task, &[]), Recall::Nothing);
    }

    /// A folder of its own for a test, deleted at the end.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("wayfinder-lessons-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }

        fn files(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_damaged_file_is_kept_and_not_written_over() {
        let folder = Folder::new("damaged");
        let path = folder.0.join("lessons.json");
        for (n, broken) in ["[{\"app\": \"calc.exe\",", "not JSON"].iter().enumerate() {
            std::fs::write(&path, broken).unwrap();
            let mut lessons = Lessons::load_from(path.clone());
            assert!(lessons.items.is_empty());
            lessons.learn_path("calc.exe", "add", vec!["press Tab".into()], now());
            lessons.save().unwrap();
            let kept = folder.0.join(format!("lessons.damaged-{}.json", n + 1));
            assert_eq!(std::fs::read_to_string(kept).unwrap(), *broken);
            assert_eq!(Lessons::load_from(path.clone()).items, lessons.items);
        }
        // A byte order mark is no damage.
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("\u{feff}{text}")).unwrap();
        assert_eq!(Lessons::load_from(path.clone()).items.len(), 1);
        assert_eq!(
            folder.files(),
            [
                "lessons.damaged-1.json",
                "lessons.damaged-2.json",
                "lessons.json"
            ]
        );
        // Forgetting takes them all, and nothing else.
        std::fs::write(folder.0.join("journal.json"), "").unwrap();
        Lessons::forget(&path).unwrap();
        assert_eq!(folder.files(), ["journal.json"]);
        assert!(Lessons::load_from(path).items.is_empty());
    }

    #[test]
    fn text_typed_that_was_saved_before_is_dropped() {
        let folder = Folder::new("typed");
        let path = folder.0.join("lessons.json");
        let mut old = Lessons {
            path: Some(path.clone()),
            items: Vec::new(),
        };
        let steps = [
            "click edit \"Search\"",
            "click keys \"my secret\"",
            "press Enter",
        ];
        old.learn_path(
            "notes.exe",
            "find it",
            steps.iter().map(|s| s.to_string()).collect(),
            now(),
        );
        old.save().unwrap();
        let lessons = Lessons::load_from(path.clone());
        assert_eq!(
            lessons.items[0].path,
            ["click edit \"Search\"", TYPED_KEYS, "press Enter"]
        );
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("secret"), "{on_disk}");
    }

    #[test]
    fn similar_requests_get_hints() {
        let screen = vec![element("Size", "button")];
        let mut lessons = Lessons::default();
        lessons.learn(
            "paint.exe",
            "¿dónde cambio el grosor del pincel?",
            "Size",
            "button",
            "",
            "",
            How::Clicked,
            now(),
        );
        assert!(matches!(
            lessons.recall("paint.exe", "cambiar el grosor del pincel", &screen),
            Recall::Hints(h) if h.len() == 1
        ));
        assert_eq!(
            lessons.recall("paint.exe", "¿dónde está la goma?", &screen),
            Recall::Nothing
        );
    }
}
