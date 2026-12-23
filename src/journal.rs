//! What Wayfinder did, for the user to look back on.
//!
//! Every request is appended to a local file, `~/.local/share/wayfinder/journal/YYYY-MM.jsonl`.
//! When `[journal] dir` is set (an Obsidian vault folder, for instance), a short digest of each
//! session (a burst of requests) is added to a monthly Markdown note once Wayfinder has been
//! idle for `idle_minutes`: one line per request, plus what it learned.
//!
//! The journal never holds what is on screen or what was typed: only the request, the app's
//! process name and the element pointed at. Windows matching `[journal] private` become
//! "work (details omitted)", and blocked windows are not recorded at all.

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::clock::Stamp;
use crate::config::{JournalConfig, data_dir, replace_file};
use crate::strings::Strings;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ended {
    /// The model found it.
    Answered,
    /// Answered from the lessons, without the model.
    Remembered,
    NothingHeard,
    Cancelled,
    Failed,
    /// "Do it" finished the task.
    Done,
    /// "Do it" stopped before the end.
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub at: String,
    /// The app's process name without `.exe`; empty for a private window.
    pub app: String,
    pub private: bool,
    /// What was asked; empty for a private window.
    pub request: String,
    pub result: Ended,
    /// What was pointed at, as `tab "History"`.
    pub target: String,
    pub took_ms: u64,
    pub model: String,
    /// The user then clicked what was pointed at.
    pub clicked: bool,
    /// The request corrected the previous answer.
    pub correction: bool,
}

pub struct Journal {
    settings: JournalConfig,
    session: Vec<Entry>,
    learned: Vec<String>,
    last_activity: Option<Instant>,
}

impl Journal {
    pub fn new(settings: JournalConfig) -> Self {
        Self {
            settings,
            session: Vec::new(),
            learned: Vec::new(),
            last_activity: None,
        }
    }

    pub fn set_settings(&mut self, settings: JournalConfig) {
        self.settings = settings;
    }

    /// Whether a window's details stay out of the journal.
    pub fn is_private(&self, title: &str, process: &str) -> bool {
        let (title, process) = (title.to_lowercase(), process.to_lowercase());
        self.settings.private.iter().any(|p| {
            let p = p.to_lowercase();
            !p.is_empty() && (title.contains(&p) || process.contains(&p))
        })
    }

    pub fn record(&mut self, entry: Entry) {
        if let Err(e) = append_local(&entry) {
            log::warn!("journal: {e:#}");
        }
        self.session.push(entry);
        self.last_activity = Some(Instant::now());
    }

    /// The user clicked what the last request pointed at.
    pub fn clicked(&mut self) {
        if let Some(last) = self.session.last_mut() {
            last.clicked = true;
        }
    }

    pub fn learned(&mut self, line: String) {
        self.learned.push(line);
        self.last_activity = Some(Instant::now());
    }

    /// Writes the session's digest once Wayfinder has been idle long enough. Returns whether it
    /// wrote one.
    pub fn digest_if_idle(&mut self, strings: &Strings) -> Result<bool> {
        let idle = Duration::from_secs(self.settings.idle_minutes.max(1) * 60);
        match self.last_activity {
            Some(at) if at.elapsed() >= idle => self.digest(strings),
            _ => Ok(false),
        }
    }

    /// Writes the session's digest now (on quit). When it cannot, the session is kept, to write it
    /// with what comes after.
    pub fn digest(&mut self, strings: &Strings) -> Result<bool> {
        if self.session.is_empty() && self.learned.is_empty() {
            return Ok(false);
        }
        let written = match self.settings.dir.as_os_str().is_empty() {
            true => false,
            false => {
                let now = Stamp::now();
                let text = render(&self.session, &self.learned, strings);
                if let Err(e) = write_digest(&self.settings, &text, now) {
                    // The next try is after another idle time, not at once.
                    self.last_activity = Some(Instant::now());
                    return Err(e);
                }
                true
            }
        };
        self.session.clear();
        self.learned.clear();
        self.last_activity = None;
        Ok(written)
    }
}

fn append_local(entry: &Entry) -> Result<()> {
    let dir = data_dir()?.join("journal");
    std::fs::create_dir_all(&dir)?;
    let month = entry.at.get(..7).unwrap_or("unknown");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{month}.jsonl")))?;
    writeln!(file, "{}", serde_json::to_string(entry)?)?;
    Ok(())
}

/// What was pointed at, for the journal: `tab "History"`. Only controls keep their name; content
/// (a list item, a link, a document, text) could be an email subject or a file name, so it keeps
/// only its kind.
pub fn target(kind: &str, name: &str) -> String {
    const CONTROLS: &[&str] = &[
        "button",
        "checkbox",
        "combobox",
        "menu",
        "menubar",
        "menuitem",
        "radio",
        "slider",
        "spinner",
        "tab",
        "tablist",
        "toolbar",
        "splitbutton",
        "headeritem",
        "appbar",
    ];
    if CONTROLS.contains(&kind) && !name.trim().is_empty() {
        format!("{kind} \"{}\"", name.trim())
    } else {
        kind.to_string()
    }
}

/// The digest of one session, in Markdown.
pub fn render(session: &[Entry], learned: &[String], s: &Strings) -> String {
    let time = |e: &Entry| e.at.get(11..16).unwrap_or("").to_string();
    let date = session
        .first()
        .and_then(|e| Stamp::parse(&e.at))
        .unwrap_or_else(Stamp::now);
    let mut out = format!("\n## {}", (s.date)(&date));
    if let (Some(first), Some(last)) = (session.first(), session.last()) {
        out.push_str(&format!(" · {}–{}", time(first), time(last)));
    }
    out.push_str("\n\n");

    let count = |r: Ended| session.iter().filter(|e| e.result == r).count();
    let answered = count(Ended::Answered) + count(Ended::Remembered) + count(Ended::Done);
    let timed: Vec<u64> = session
        .iter()
        .filter(|e| matches!(e.result, Ended::Answered | Ended::Remembered))
        .map(|e| e.took_ms)
        .collect();
    let plural =
        |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
    let mut summary = vec![plural(session.len(), s.request_one, s.requests)];
    summary.push(plural(answered, s.answered_one, s.answered));
    let remembered = count(Ended::Remembered);
    if remembered > 0 {
        summary.push(format!("{remembered} {}", s.from_memory));
    }
    for (r, word) in [
        (Ended::NothingHeard, s.not_heard_short),
        (Ended::Cancelled, s.cancelled_short),
        (Ended::Failed, s.failed_short),
        (Ended::Stopped, s.stopped),
    ] {
        let n = count(r);
        if n > 0 {
            summary.push(format!("{n} {word}"));
        }
    }
    if !timed.is_empty() {
        let avg = timed.iter().sum::<u64>() as f64 / timed.len() as f64 / 1000.0;
        summary.push(format!("{} {}", s.average, (s.seconds)(avg)));
    }
    out.push_str(&summary.join(" · "));
    out.push_str("\n\n");

    for e in session {
        let mut line = format!("- {} · ", time(e));
        if e.private {
            line.push_str(s.work_omitted);
        } else {
            line.push_str(&format!("{} · «{}»", e.app, e.request));
            match e.result {
                Ended::Answered | Ended::Remembered => {
                    line.push_str(&format!(" → {}", e.target));
                    if e.result == Ended::Remembered {
                        line.push_str(&format!(" ({})", s.from_memory_one));
                    }
                }
                Ended::NothingHeard => line.push_str(&format!(" → {}", s.not_heard_short)),
                Ended::Cancelled => line.push_str(&format!(" → {}", s.cancelled_one)),
                Ended::Failed => line.push_str(&format!(" → {}", s.failed_one)),
                Ended::Done => line.push_str(&format!(" → {}", e.target)),
                Ended::Stopped => line.push_str(&format!(" → {}: {}", s.stopped, e.target)),
            }
            if e.correction {
                line.push_str(&format!(" ({})", s.correction));
            }
            if e.clicked {
                line.push_str(" ✓");
            }
        }
        out.push_str(&line);
        out.push('\n');
    }
    if !learned.is_empty() {
        out.push_str(&format!("\n**{}**\n\n", s.learned));
        for l in learned {
            out.push_str(&format!("- {l}\n"));
        }
    }
    out
}

/// `{yyyy}`, `{mm}` and `{date}` in the file name and the header.
fn fill(template: &str, now: Stamp) -> String {
    template
        .replace("{yyyy}", &format!("{:04}", now.year))
        .replace("{mm}", &format!("{:02}", now.month))
        .replace("{date}", &now.date())
}

/// Appends the digest to this month's note, creating it with the header when there is none. In an
/// existing note the frontmatter's `updated:` date, if there is one, becomes today. A note that is
/// there and cannot be read (a sync program holds it) is an error: it is never taken for a new one.
fn write_digest(settings: &JournalConfig, text: &str, now: Stamp) -> Result<()> {
    std::fs::create_dir_all(&settings.dir)?;
    let path: PathBuf = settings.dir.join(fill(&settings.file, now));
    let mut body = match std::fs::read(&path) {
        Ok(existing) => match String::from_utf8(existing) {
            Ok(note) => touch_updated(&note, &now.date()).into_bytes(),
            // Bytes that are not UTF-8 stay as they are.
            Err(e) => e.into_bytes(),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let mut header = fill(&settings.header, now);
            if !header.is_empty() && !header.ends_with('\n') {
                header.push('\n');
            }
            header.into_bytes()
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    body.extend_from_slice(text.as_bytes());
    replace_file(&path, body)?;
    log::info!("journal digest written to {}", path.display());
    Ok(())
}

/// Sets `updated: YYYY-MM-DD` in a note's frontmatter, if it has that line.
pub fn touch_updated(note: &str, date: &str) -> String {
    let mut out = String::with_capacity(note.len());
    let mut in_frontmatter = false;
    let mut done = false;
    for (i, line) in note.split_inclusive('\n').enumerate() {
        let bare = line.trim_end();
        if i == 0 && bare == "---" {
            in_frontmatter = true;
        } else if in_frontmatter && bare == "---" {
            in_frontmatter = false;
        } else if in_frontmatter && !done && bare.starts_with("updated:") {
            out.push_str(&format!("updated: {date}"));
            out.push_str(&line[bare.len()..]);
            done = true;
            continue;
        }
        out.push_str(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::strings::{EN, ES};

    fn entry(at: &str, app: &str, request: &str, result: Ended, target: &str) -> Entry {
        Entry {
            at: at.into(),
            app: app.into(),
            private: false,
            request: request.into(),
            result,
            target: target.into(),
            took_ms: 2000,
            model: "m".into(),
            clicked: false,
            correction: false,
        }
    }

    #[test]
    fn the_digest_has_one_line_per_request_and_what_was_learned() {
        let mut first = entry(
            "2026-12-19 14:05:10",
            "CalculatorApp",
            "¿dónde veo el historial?",
            Ended::Answered,
            "tab \"History\"",
        );
        first.clicked = true;
        let mut work = entry("2026-12-19 14:07:00", "", "", Ended::Answered, "");
        work.private = true;
        let deaf = entry(
            "2026-12-19 14:09:30",
            "mspaint",
            "",
            Ended::NothingHeard,
            "",
        );
        let text = render(
            &[first, work, deaf],
            &["CalculatorApp: «historial» → tab \"History\"".to_string()],
            &ES,
        );
        assert!(text.starts_with("\n## 19/12/2026 · 14:05–14:09\n"));
        assert!(text.contains("3 peticiones · 2 respondidas · 1 sin oír · media 2,0 s"));
        assert!(
            text.contains(
                "- 14:05 · CalculatorApp · «¿dónde veo el historial?» → tab \"History\" ✓"
            )
        );
        assert!(text.contains("- 14:07 · trabajo (detalle omitido)\n"));
        assert!(text.contains("**Aprendido**"));
        let english = render(
            &[entry(
                "2026-12-19 09:00:00",
                "Code",
                "x",
                Ended::Remembered,
                "button \"Run\"",
            )],
            &[],
            &EN,
        );
        assert!(english.contains("## 2026-12-19 · 09:00–09:00"));
        assert!(english.contains("(from memory)"));
    }

    /// A journal that writes to a folder of its own, and the note it writes today.
    fn journal_in(name: &str) -> (Journal, PathBuf) {
        let dir = crate::stub::folder(name);
        let journal = Journal::new(JournalConfig {
            dir: dir.clone(),
            file: "log.md".into(),
            header: "# Log".into(),
            ..JournalConfig::default()
        });
        (journal, dir.join("log.md"))
    }

    #[test]
    fn a_digest_goes_after_what_the_note_has() {
        let (mut journal, note) = journal_in("journal-note");
        journal.learned("the first".into());
        assert!(journal.digest(&EN).unwrap());
        let first = std::fs::read(&note).unwrap();
        assert!(first.starts_with(b"# Log\n"));
        // A byte that is not UTF-8, from another editor: the note is not a new one for that.
        let old = [&b"caf\xe9\n"[..], &first].concat();
        std::fs::write(&note, &old).unwrap();
        journal.learned("the second".into());
        assert!(journal.digest(&EN).unwrap());
        let both = std::fs::read(&note).unwrap();
        assert!(both.starts_with(&old));
        assert!(String::from_utf8_lossy(&both[old.len()..]).contains("- the second"));
        // Nothing is left beside it.
        assert_eq!(note.parent().unwrap().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn a_note_that_cannot_be_read_is_left_alone_and_written_later() {
        use std::os::unix::fs::PermissionsExt;
        let (mut journal, note) = journal_in("journal-held");
        std::fs::write(&note, "# Mine\n").unwrap();
        journal.learned("the first".into());
        let allow = |mode| std::fs::set_permissions(&note, std::fs::Permissions::from_mode(mode));
        allow(0o000).unwrap();
        assert!(journal.digest(&EN).is_err());
        // Tried again after the next idle time, not at once.
        assert!(!journal.digest_if_idle(&EN).unwrap());
        allow(0o644).unwrap();
        assert_eq!(std::fs::read_to_string(&note).unwrap(), "# Mine\n");
        assert!(journal.digest(&EN).unwrap());
        let text = std::fs::read_to_string(&note).unwrap();
        assert!(text.starts_with("# Mine\n") && text.contains("- the first"));
    }

    #[test]
    fn updated_changes_only_in_the_frontmatter() {
        let note = "---\ntitle: Log\nupdated: 2026-12-01\n---\n\nupdated: keep this\n";
        assert_eq!(
            touch_updated(note, "2026-12-19"),
            "---\ntitle: Log\nupdated: 2026-12-19\n---\n\nupdated: keep this\n"
        );
        assert_eq!(touch_updated("no frontmatter\n", "x"), "no frontmatter\n");
    }

    #[test]
    fn content_keeps_only_its_kind() {
        assert_eq!(target("tab", "History"), "tab \"History\"");
        assert_eq!(target("listitem", "Re: the Smith case"), "listitem");
        assert_eq!(target("button", ""), "button");
    }

    #[test]
    fn templates_get_the_month() {
        let now = Stamp::parse("2026-03-07 10:00:00").unwrap();
        assert_eq!(fill("log_{yyyy}_{mm}.md", now), "log_2026_03.md");
        assert_eq!(fill("created: {date}", now), "created: 2026-03-07");
    }

    #[test]
    fn private_windows_match_title_or_process() {
        let journal = Journal::new(JournalConfig {
            private: vec!["vmconnect".into(), "Remote Desktop".into()],
            ..Default::default()
        });
        assert!(journal.is_private("work - Virtual Machine Connection", "vmconnect.exe"));
        assert!(journal.is_private("Office - Remote Desktop Connection", "mstsc.exe"));
        assert!(!journal.is_private("Calculator", "CalculatorApp.exe"));
    }
}
