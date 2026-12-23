//! One request, from the hotkey to the ring on screen:
//!
//! 1. The window in front is the one the request is about. Blocked windows stop here.
//! 2. The microphone records the request (not for a private window: see below).
//! 3. The recording ends a moment after the user stops talking (or on the hotkey again).
//! 4. Gemini writes it down, in the language picked.
//! 5. The lessons answer it from memory, or Gemini finds it; the overlay points at it.
//!
//! Nothing of a blocked or private window is sent to Gemini: not its text, picture or title. The
//! user is told so instead.
//!
//! A request that starts with "no…" right after an answer is a correction: the previous request
//! is asked again with the correction as a note. The user's next physical click tells whether an
//! answer was right, and that becomes a lesson (see `lessons`).
//!
//! Esc cancels at any point: it sets `Flags::cancel`, which every wait here checks.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use log::{info, warn};

use crate::agent::{self, DoneStep, Ending, Gate, NoGate, Task};
use crate::audio::{self, Recorder, Vad, Voice};
use crate::brain::{self, Brain, Language};
use crate::cancel::unless_cancelled;
use crate::clock::Stamp;
use crate::config::{Config, State};
use crate::conversation::{self, Conversation, Kind};
use crate::gemini::{self, Gemini};
use crate::intent;
use crate::journal::{self, Ended, Entry, Journal};
use crate::lessons::{self, How, Lessons};
use crate::logged;
use crate::media;
use crate::overlay::{Mark, Overlay, Status};
use crate::preferences;
use crate::screen::{self, OffLimits};
use crate::speech;
use crate::strings::{self, Strings};
use crate::teach::{self, Question, Sight};
use crate::uia::{ForegroundWindow, Rect, UiElement};
use crate::wake;
use crate::{capture, tts, uia};

/// Whether a send is asked about by voice and done on a spoken "yes". Not until there is a
/// voice that asks (phase 5b): every risky step waits for the user's own click or key.
const VOICE_CONFIRM: bool = false;

/// How a task was asked for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DoAs {
    /// Typed.
    Asked,
    /// Said: what was heard is shown first, so a misheard request can be stopped.
    Spoken,
    /// Point at each control and let the user click it.
    #[allow(dead_code)]
    Lesson,
}

/// What a request asks Wayfinder to do itself, if it does: it starts with "hazlo" / "do it", or
/// was said after the "do it" hotkey. Empty: what was shown last.
fn task_to_do(text: &str, mode: Mode) -> Option<String> {
    agent::do_prefix(text).or_else(|| (mode == Mode::Do).then(|| text.to_string()))
}

/// Silence after speech that ends the request.
const END_SILENCE: Duration = Duration::from_millis(1300);
/// With no speech at all for this long, there is no request.
const NO_SPEECH: Duration = Duration::from_secs(6);
/// The longest a spoken reply's caption waits for its voice.
const CAPTION_WAIT: Duration = Duration::from_secs(6);
/// How long a tap asked for may take to open: the listener opens it with the next sound it reads.
const TAP_OPENS: Duration = Duration::from_millis(300);
/// Audio kept before the moment speech was detected, so the first syllable is not cut.
const LEAD_IN_SECONDS: f32 = 0.5;
/// How long after an answer "no, …" corrects it.
const CORRECTION_WINDOW: Duration = Duration::from_secs(120);
/// How long a command said without "hazlo" is shown before it is carried out.
const AUTO_PREVIEW: Duration = Duration::from_secs(2);
/// How long after an answer the user's click says whether it was right.
pub const CLICK_WINDOW: Duration = Duration::from_secs(30);
/// How many controls a question answered in words reads: more than pointing does, since it is
/// their text that matters.
const WORDS_ELEMENTS: usize = 200;
/// The most windows read for a question about the whole screen, the one in front included.
const SCREEN_WINDOWS: usize = 4;
/// The most other open windows listed by title for it.
const SCREEN_LISTED: usize = 8;
/// The `place` of an answer given in words rather than by pointing.
pub const WORDS: &str = "words";
/// The `place` of a request that added a preference or forgot them (kept out of the journal).
pub const PREFERENCES: &str = "preferences";
/// The `place` of a tour of the window: its main parts numbered on screen.
pub const TOUR: &str = "tour";
/// The `place` of a request that cleared the drawings.
pub const CLEARED: &str = "cleared";
/// The `place` of a media request ("skip that song"), done without the model.
pub const MEDIA: &str = "media";

/// Set from other threads while a request runs.
#[derive(Default)]
pub struct Flags {
    /// Esc: drop the request and take everything off the screen. Shared with whoever waits for a
    /// model's answer, and stops waiting when it is set (see `Brain::stopped_by`).
    pub cancel: Arc<AtomicBool>,
    /// The hotkey again while listening: the request is complete, stop recording now.
    pub stop_listening: AtomicBool,
    /// "Do it": the user took over (physical input); the hotkey clears it.
    pub paused: AtomicBool,
    /// "Do it": the user's answer to a risky step: 0 waiting, 1 they did it, 2 they did not.
    pub confirm: AtomicU8,
    /// "Do it": Shift was tapped alone: listen before the next step, to stop or add to the task.
    pub interject: AtomicBool,
    /// "Do it": Shift is held down: listen until it is let go, through any pause in the speech.
    pub holding: AtomicBool,
    /// "Do it": the name or the hotkey during a pause: what is said is a new request in place of
    /// the paused task, unless it is "go on".
    pub restart: AtomicBool,
    /// The name cut short the request being thought about: the next one may correct it.
    pub cut: AtomicBool,
    /// "Do it": when the user last took over in the middle of a step.
    taken_over: Mutex<Option<Instant>>,
}

/// How long after a takeover paused a task the hotkey leaves it paused: its own keys are what
/// took over, and pressing it then was not asking to go on.
const TAKEN_OVER_HOLD: Duration = Duration::from_secs(1);

impl Flags {
    pub fn reset(&self) {
        self.cancel.store(false, Ordering::Relaxed);
        self.stop_listening.store(false, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
        self.confirm.store(0, Ordering::Relaxed);
        self.interject.store(false, Ordering::Relaxed);
        self.holding.store(false, Ordering::Relaxed);
        self.restart.store(false, Ordering::Relaxed);
        self.cut.store(false, Ordering::Relaxed);
        *self.taken_over.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Pauses the task because the user took over in the middle of a step.
    pub fn take_over(&self) {
        self.paused.store(true, Ordering::Relaxed);
        *self.taken_over.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    /// Whether that happened a moment ago and the task is still paused.
    pub fn just_taken_over(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
            && self
                .taken_over
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_some_and(|at| at.elapsed() < TAKEN_OVER_HOLD)
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// `result`, unless the user cancelled: then what it waited for (the model's answer, a window)
    /// was cut short, and the error it ended with is no error.
    fn or_cancelled(&self, result: Result<Outcome>) -> Result<Outcome> {
        match result {
            Err(_) if self.cancelled() => Ok(Outcome::Cancelled),
            result => result,
        }
    }
}

/// What a request is doing, for the tray icon and for Esc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    Idle = 0,
    Listening = 1,
    Thinking = 2,
    /// "Do it" is carrying out a task.
    Doing = 3,
}

impl Phase {
    pub fn from_u8(value: u8) -> Self {
        match value {
            1 => Phase::Listening,
            2 => Phase::Thinking,
            3 => Phase::Doing,
            _ => Phase::Idle,
        }
    }
}

/// What a request is for: show where something is, or carry the task out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Teach,
    Do,
}

#[derive(Debug)]
pub enum Outcome {
    Answered {
        request: String,
        language: Language,
        reply: String,
        label: String,
        /// Where, in words, for the log.
        place: String,
        took: Duration,
        /// Answered from the lessons, without the model.
        from_memory: bool,
        /// The request corrected the previous answer.
        correction: bool,
        /// The element pointed at, when it came from the accessibility list.
        target: Option<String>,
    },
    /// "Do it" ran a task.
    Did {
        request: String,
        language: Language,
        ending: Ending,
        steps: Vec<DoneStep>,
        took: Duration,
    },
    /// "Do it" without a task, and nothing shown before to do.
    NoTask,
    NothingHeard,
    Cancelled,
    Blocked,
    /// The window is private: nothing of it was sent.
    Private,
}

impl Outcome {
    /// How a request ended, for the log: what kind of answer, how long it took, and lengths in
    /// place of the words (see `logged`).
    pub fn for_log(&self) -> String {
        match self {
            Outcome::Answered { place, .. } if place == PREFERENCES => {
                "a request about the preferences".into()
            }
            Outcome::Answered {
                request,
                reply,
                place,
                took,
                from_memory,
                correction,
                target,
                ..
            } => {
                // What was pointed at is told by its kind: its name may be a person or a file.
                let kind = target.as_deref().and_then(|t| t.split_whitespace().next());
                format!(
                    "a request ({}) → {}{}{} in {} ms: {}",
                    logged::length(request),
                    kind.unwrap_or(place),
                    if *from_memory { ", from memory" } else { "" },
                    if *correction { ", corrected" } else { "" },
                    took.as_millis(),
                    logged::length(reply)
                )
            }
            Outcome::Did {
                request,
                ending,
                steps,
                took,
                ..
            } => format!(
                "a task ({}) {} after {} steps in {:.1} s",
                logged::length(request),
                ending.for_log(),
                steps.len(),
                took.as_secs_f32()
            ),
            Outcome::NoTask => "\"do it\" without a task".into(),
            Outcome::NothingHeard => "nothing was heard".into(),
            Outcome::Cancelled => "the request was cancelled".into(),
            Outcome::Blocked => "the window is blocked".into(),
            Outcome::Private => "the window is private".into(),
        }
    }
}

/// The last answer that pointed at an element: what a correction or a click refers to.
#[derive(Debug, Clone)]
struct Last {
    /// The request as first asked (a correction keeps the original).
    request: String,
    lang: Language,
    app: String,
    hwnd: isize,
    private: bool,
    element: UiElement,
    reply: String,
    label: String,
    corrected: bool,
    /// Elements the user already said were wrong for this request.
    rejected: Vec<UiElement>,
    at: Instant,
    settled: bool,
}

/// The user's "no, …" about the last answer.
struct Correction {
    said: String,
    /// Every element rejected for this request so far.
    wrong: Vec<UiElement>,
}

/// The settings, the client of Gemini, the overlay, the lessons and the journal, kept between
/// requests.
pub struct Assistant {
    config_path: PathBuf,
    pub config: Config,
    /// How the model reads the window; `Screenshot` only for measuring.
    pub sight: Sight,
    /// Keep the journal and learn from clicks: the resident app does, the terminal does not.
    pub resident: bool,
    pub lessons: Lessons,
    pub journal: Journal,
    /// The user's side of "do it"; the terminal has none.
    pub gate: Arc<dyn Gate>,
    /// Where the next recording is also written, when asked to (`listen --keep`).
    keep: RefCell<Option<PathBuf>>,
    /// The gate can wait for the user's own click or key.
    pub can_confirm: bool,
    /// Shared with the wake-word listener, when there is one: a request started by a name reads
    /// the sound after it from there.
    pub wake: Option<Arc<wake::Shared>>,
    overlay: Option<Overlay>,
    last: Option<Last>,
    /// What the request being handled was heard as: kept in the conversation if the name cuts
    /// it short.
    heard: Option<String>,
    /// The request being handled has to do with a private window, the one it began in or another
    /// it went on in or read: it is kept as private, and answered by a voice on this PC.
    saw_private: Cell<bool>,
    /// The last few exchanges, so a follow-up is understood (in memory only).
    conversation: Conversation,
    /// What the next task is told besides the request (a player's search already open).
    task_notes: Vec<String>,
    /// Says the answers out loud, on a thread of its own.
    speaker: tts::Speaker,
    /// The client of Gemini, made on the first request: it remembers what the model refused.
    gemini: Option<Arc<Gemini>>,
}

/// Whether a window is in the `private` list of the settings, by its own names or by those of the
/// windows that own it.
fn is_listed_private(journal: &Journal, window: &ForegroundWindow) -> bool {
    listed_private(journal, window, &uia::owners(window))
}

/// `is_listed_private` with the owners at hand. A window of the chain that cannot be told whose
/// it is, or that shows another computer, is private without being in the list.
fn listed_private(
    journal: &Journal,
    window: &ForegroundWindow,
    owners: &[ForegroundWindow],
) -> bool {
    std::iter::once(window)
        .chain(owners)
        .any(|w| !w.is_identified() || w.is_remote_viewer())
        || is_named(window, owners, &|t, p| journal.is_private(t, p))
}

/// Whether a window is private: it is in that list. This is the one rule for all of it: nothing
/// of a private window is sent to Gemini, nothing is learned from it, and the journal leaves its
/// details out.
fn is_private(journal: &Journal, window: &ForegroundWindow) -> bool {
    is_listed_private(journal, window)
}

/// Notes in `saw` (see `Assistant::saw_private`) that `window`, which is looked at now, is private.
fn note_private(journal: &Journal, saw: &Cell<bool>, window: &ForegroundWindow) {
    if is_private(journal, window) {
        saw.set(true);
    }
}

/// Whether a window is on `blocked_windows`, by its own names or those of its owners.
pub fn is_blocked(config: &Config, window: &ForegroundWindow) -> bool {
    is_named(window, &uia::owners(window), &|t, p| {
        config.is_blocked(t, p)
    })
}

/// Why a window must not be looked at, if it must not: it is on `blocked_windows`, or it is a
/// private one, and whatever is read of a window goes to Gemini.
fn off_limits(
    config: &Config,
    journal: &Journal,
    say: &Strings,
    window: &ForegroundWindow,
) -> Option<String> {
    if is_named(window, &uia::owners(window), &|t, p| {
        config.is_blocked(t, p)
    }) {
        Some(say.blocked.to_string())
    } else if is_private(journal, window) {
        Some(say.private_window.to_string())
    } else {
        None
    }
}

/// `off_limits` for who has no `Assistant`: why `window` must not be read and sent.
pub fn unsendable(config: &Config, window: &ForegroundWindow) -> Option<String> {
    let journal = Journal::new(config.journal.clone());
    let lang = State::load().language(&config.ui_language);
    off_limits(config, &journal, strings::for_language(lang), window)
}

impl Assistant {
    pub fn new(config_path: PathBuf, config: Config, overlay: Option<Overlay>) -> Self {
        let journal = Journal::new(config.journal.clone());
        Self {
            config_path,
            config,
            sight: Sight::Auto,
            resident: false,
            lessons: Lessons::load(),
            journal,
            keep: RefCell::new(None),
            gate: Arc::new(NoGate),
            can_confirm: false,
            wake: None,
            overlay,
            gemini: None,
            last: None,
            heard: None,
            saw_private: Cell::new(false),
            conversation: Conversation::default(),
            task_notes: Vec::new(),
            speaker: tts::Speaker::new(),
        }
    }

    pub fn overlay(&self) -> Option<&Overlay> {
        self.overlay.as_ref()
    }

    /// Reads the settings and the lessons again, so edits apply without a restart.
    pub fn reload(&mut self) -> Result<()> {
        let config = Config::load(&self.config_path)?;
        if config.gemini != self.config.gemini {
            self.gemini = None;
        }
        self.journal.set_settings(config.journal.clone());
        self.lessons = Lessons::load();
        self.config = config;
        Ok(())
    }

    /// Asks the model `name` instead of the settings' (the terminal's `--model`).
    pub fn use_model(&mut self, name: &str) {
        self.config.gemini.model = name.to_string();
        self.gemini = None;
    }

    /// The client of Gemini.
    fn gemini(&mut self) -> Result<Arc<Gemini>> {
        if let Some(gemini) = &self.gemini {
            return Ok(gemini.clone());
        }
        let gemini = Arc::new(Gemini::new(&self.config.gemini)?);
        self.gemini = Some(gemini.clone());
        Ok(gemini)
    }

    /// What answers about a window, until the request is dropped.
    fn brain(&mut self, flags: &Flags) -> Result<Brain> {
        Ok(Brain::new(self.gemini()?, &self.config.name).stopped_by(flags.cancel.clone()))
    }

    /// Takes everything off the screen when the overlay has nothing more to show.
    pub fn take_overlay(&mut self) -> Option<Overlay> {
        self.overlay.take()
    }

    /// Whether the last answer is still waiting for the user's click.
    pub fn awaiting_click(&self) -> bool {
        self.last
            .as_ref()
            .is_some_and(|l| !l.settled && l.at.elapsed() < CLICK_WINDOW)
    }

    /// A spoken request about `window`. Errors are shown on screen as well as returned.
    pub fn ask(
        &mut self,
        window: ForegroundWindow,
        flags: &Flags,
        phase: &dyn Fn(Phase),
        mode: Mode,
    ) -> Result<Outcome> {
        tts::stop();
        self.heard = None;
        let anchor = Some(window.rect);
        let started = Stamp::now();
        self.begins_in(&window);
        let process = window.app.clone();
        let result = self.ask_inner(window, flags, phase, mode);
        let private = self.saw_private.get();
        let result = flags.or_cancelled(result);
        // Read before Idle: the request the name starts next resets the flags.
        let cut = flags.cut.load(Ordering::Relaxed);
        phase(Phase::Idle);
        self.write_journal(&result, private, &process, started);
        if cut && matches!(result, Ok(Outcome::Cancelled)) {
            self.keep_cut(&process, private);
        }
        self.remember(&result, &process, private);
        self.finish(result, flags, anchor)
    }

    /// A request begins in `window`.
    fn begins_in(&mut self, window: &ForegroundWindow) {
        self.saw_private.set(self.is_private(window));
    }

    /// The conversation so far, as notes for the model, which is not told about private windows.
    fn earlier(&mut self) -> Vec<String> {
        let notes = self.conversation.notes();
        notes.iter().map(|n| brain::as_data(n)).collect()
    }

    /// The name cut short the request being thought about: it is kept in the conversation, so
    /// what is said next can refer to it ("no, the other window"). A correction said then is about
    /// it, not about the answer before it, unless it was itself a correction of that answer.
    fn keep_cut(&mut self, app: &str, private: bool) {
        let Some(request) = self.heard.take() else {
            return;
        };
        info!("the request cut short is kept for the next one");
        if !lessons::is_correction(&request) {
            self.last = None;
        }
        self.conversation.add(app, &request, "", Kind::Cut, private);
    }

    /// Keeps an answered request in the conversation, for a follow-up.
    fn remember(&mut self, result: &Result<Outcome>, app: &str, private: bool) {
        let (request, reply, kind) = match result {
            Ok(Outcome::Answered { place, .. })
                if place == PREFERENCES || place == CLEARED || place == MEDIA =>
            {
                return;
            }
            Ok(Outcome::Answered {
                request,
                reply,
                place,
                ..
            }) => (
                request,
                reply.clone(),
                if place == WORDS {
                    Kind::Words
                } else {
                    Kind::Pointed
                },
            ),
            Ok(Outcome::Did {
                request,
                ending,
                steps,
                ..
            }) => {
                let said = match ending {
                    Ending::Done(s) | Ending::Stopped(s) => s,
                    Ending::Cancelled | Ending::Replaced(_) => return,
                };
                let lines: Vec<&str> = steps.iter().map(|s| s.line.as_str()).collect();
                (
                    request,
                    format!("{said} (steps: {})", lines.join("; ")),
                    Kind::Did,
                )
            }
            _ => return,
        };
        self.conversation.add(app, request, &reply, kind, private);
    }

    /// Writes the next recording to `path` (a new file), to find out why it is not understood.
    pub fn keep_recording(&mut self, path: PathBuf) {
        self.keep.replace(Some(path));
    }

    /// What the last request was heard as, once.
    pub fn take_heard(&mut self) -> Option<String> {
        self.heard.take()
    }

    /// A typed task for `window` (the terminal's `do`), behind the same gate as a spoken one.
    pub fn do_typed(
        &mut self,
        task: &str,
        window: ForegroundWindow,
        flags: &Flags,
    ) -> Result<Outcome> {
        let request = match agent::do_prefix(task) {
            Some(rest) if !rest.trim().is_empty() => rest,
            _ => task.to_string(),
        };
        let lang = State::load().language(&self.config.ui_language);
        let anchor = Some(window.rect);
        let result = if self.blocked(&window) {
            Ok(Outcome::Blocked)
        } else {
            self.begins_in(&window);
            if self.saw_private.get() {
                Ok(Outcome::Private)
            } else {
                self.do_task(&request, lang, window, flags, &|_| {}, DoAs::Asked)
            }
        };
        let result = flags.or_cancelled(result);
        self.finish(result, flags, anchor)
    }

    /// A typed request about `window`.
    pub fn answer(
        &mut self,
        request: &str,
        window: ForegroundWindow,
        flags: &Flags,
    ) -> Result<Outcome> {
        tts::stop();
        let anchor = Some(window.rect);
        // A media request needs neither the window nor the models.
        let lang = State::load().language(&self.config.ui_language);
        if let Some(done) = self.media(request, lang, anchor) {
            return self.finish(Ok(done), flags, anchor);
        }
        let result = if self.blocked(&window) {
            Ok(Outcome::Blocked)
        } else {
            let app = window.app.clone();
            self.begins_in(&window);
            // What is not about the window needs nothing of it.
            let private = self.saw_private.get()
                && preferences::command(request).is_none()
                && !intent::wants_clear(request);
            let result = if private {
                Ok(Outcome::Private)
            } else {
                let lang = State::load().language(&self.config.ui_language);
                if let Some(task) = agent::do_prefix(request).filter(|t| !t.trim().is_empty()) {
                    self.do_task(&task, lang, window, flags, &|_| {}, DoAs::Asked)
                } else if let Some(command) = preferences::command(request) {
                    let anchor = Some(window.rect);
                    self.preference(command, request, lang, anchor)
                } else if intent::wants_clear(request) {
                    Ok(self.clear(request, lang))
                } else if let Some(named) = self.named_window(request, &window) {
                    self.explain(request, lang, named, flags)
                } else if intent::wants_screen(request) {
                    self.about_screen(request, lang, window, flags)
                } else if intent::wants_tour(request) {
                    self.tour(request, lang, window, flags)
                } else if self.wants_words(request) {
                    self.explain(request, lang, window, flags)
                } else {
                    self.point(request, lang, window, flags, None)
                }
            };
            let result = flags.or_cancelled(result);
            self.remember(&result, &app, self.saw_private.get());
            result
        };
        self.finish(result, flags, anchor)
    }

    fn finish(
        &mut self,
        result: Result<Outcome>,
        flags: &Flags,
        anchor: Option<Rect>,
    ) -> Result<Outcome> {
        let ui = strings::interface(&self.config.ui_language);
        match &result {
            Ok(Outcome::Cancelled) => self.hide(),
            Ok(Outcome::Blocked) => self.show(Status::Error, ui.blocked, anchor),
            Ok(Outcome::Private) => self.show(Status::Error, ui.private_window, anchor),
            Ok(Outcome::NothingHeard) => self.show(Status::Error, ui.not_heard, anchor),
            Ok(Outcome::NoTask) => self.show(Status::Error, ui.what_to_do, anchor),
            Ok(Outcome::Answered { .. } | Outcome::Did { .. }) => {}
            Err(e) if !flags.cancelled() => self.show(Status::Error, &format!("{e:#}"), anchor),
            Err(_) => self.hide(),
        }
        result
    }

    fn write_journal(&mut self, result: &Result<Outcome>, private: bool, process: &str, at: Stamp) {
        if !self.resident {
            return;
        }
        let (ended, request, target, took, correction) = match result {
            Ok(Outcome::Blocked | Outcome::Private) => return,
            // What the user asked to keep in mind is in its own file, not in the session log.
            Ok(Outcome::Answered { place, .. })
                if place == PREFERENCES || place == CLEARED || place == MEDIA =>
            {
                return;
            }
            Ok(Outcome::Answered {
                request,
                took,
                from_memory,
                correction,
                target,
                place,
                ..
            }) => (
                if *from_memory {
                    Ended::Remembered
                } else {
                    Ended::Answered
                },
                request.clone(),
                target.clone().unwrap_or_else(|| {
                    // A point on a screenshot: where is not worth keeping.
                    if place.starts_with("point") {
                        "point".into()
                    } else {
                        place.clone()
                    }
                }),
                took.as_millis() as u64,
                *correction,
            ),
            Ok(Outcome::Did {
                request,
                ending,
                steps,
                took,
                ..
            }) => {
                let say = strings::interface(&self.config.ui_language);
                let (ended, target) = match ending {
                    Ending::Done(_) => (
                        Ended::Done,
                        format!(
                            "{}: {}",
                            say.done_in.replace("{n}", &steps.len().to_string()),
                            steps_summary(steps)
                        ),
                    ),
                    Ending::Stopped(why) => (Ended::Stopped, short(why, 80)),
                    Ending::Cancelled | Ending::Replaced(_) => (Ended::Cancelled, String::new()),
                };
                (
                    ended,
                    request.clone(),
                    target,
                    took.as_millis() as u64,
                    false,
                )
            }
            Ok(Outcome::NothingHeard | Outcome::NoTask) => {
                (Ended::NothingHeard, String::new(), String::new(), 0, false)
            }
            Ok(Outcome::Cancelled) => (Ended::Cancelled, String::new(), String::new(), 0, false),
            Err(_) => (Ended::Failed, String::new(), String::new(), 0, false),
        };
        self.journal.record(Entry {
            at: at.full(),
            app: if private {
                String::new()
            } else {
                app_name(process)
            },
            private,
            request: if private { String::new() } else { request },
            result: ended,
            target: if private { String::new() } else { target },
            took_ms: took,
            model: self.config.gemini.model.clone(),
            clicked: false,
            correction,
        });
    }

    fn ask_inner(
        &mut self,
        window: ForegroundWindow,
        flags: &Flags,
        phase: &dyn Fn(Phase),
        mode: Mode,
    ) -> Result<Outcome> {
        // Taken first: the listener keeps the sound after the name only a few seconds for it.
        // Without a name (the hotkey), its sound from now on, when it holds the microphone.
        let tap = TapGuard::from_now(self.wake.as_ref());
        if self.blocked(&window) {
            return Ok(Outcome::Blocked);
        }
        // Nothing said over a private window could be answered: it is not even listened to.
        if self.saw_private.get() {
            return Ok(Outcome::Private);
        }
        // An empty desktop says nothing of what else shows.
        if window.is_desktop() && !self.may_hear() {
            return Ok(if self.saw_private.get() {
                Outcome::Private
            } else {
                Outcome::Blocked
            });
        }
        let anchor = Some(window.rect);
        let ui = strings::interface(&self.config.ui_language);
        // A missing key is told before the user speaks.
        let gemini = self.gemini()?;
        gemini::load_key()?;
        phase(Phase::Listening);
        self.show(Status::Listening, ui.listening, anchor);

        let started = Instant::now();
        let Some(Said { audio, named }) = self.listen(flags, &tap, None)? else {
            return Ok(if flags.cancelled() {
                Outcome::Cancelled
            } else {
                Outcome::NothingHeard
            });
        };
        // Back to the listener: the name can cut this request short, or talk to its task.
        drop(tap);
        info!(
            "recorded {:.1} s of speech in {:.1} s",
            audio.len() as f32 / audio::RATE as f32,
            started.elapsed().as_secs_f32()
        );

        // The user talked for a while: the window may be another page by now, or another one
        // in front. Nothing said goes out over a window that must not be looked at.
        let now = screen::current(&window);
        let front = uia::front_or_desktop().ok();
        // With no window left to look at, there is no telling what was said over: an empty
        // desktop only counts when the request started on one.
        let empty = front.as_ref().is_none_or(|f| f.is_desktop());
        if (window.is_desktop() && front.is_none()) || (now.is_none() && empty) {
            return Ok(Outcome::Private);
        }
        let shown = match &front {
            Some(f) if f.is_desktop() => match shown_on_an_empty_desktop() {
                Some(shown) => shown,
                None => return Ok(Outcome::Private),
            },
            _ => Vec::new(),
        };
        if let Some(refusal) = self.refusal_over(now.iter().chain(&front).chain(&shown)) {
            return Ok(refusal);
        }
        // Nor when it cannot be told who has the keyboard (a password prompt, say).
        if front.is_none() {
            return Ok(Outcome::Private);
        }

        phase(Phase::Thinking);
        self.show(Status::Thinking, &format!("{}…", ui.thinking), anchor);
        let lang = State::load().language(&self.config.ui_language);
        let mut heard = write_down(&gemini, audio, lang, flags)?;
        // "Wayfinder, where is…": the name is how it was called, not part of the request.
        heard.text = self.without_name(&heard.text, named).to_string();
        let kept = speech::without_repeats(&heard.text);
        if kept != heard.text {
            info!("the transcript repeated itself: the repeated end was cut");
            heard.text = kept;
        }
        info!(
            "heard ({}) in {} ms: {}",
            lang.code(),
            heard.took.as_millis(),
            logged::length(&heard.text)
        );
        self.heard = Some(heard.text.clone());
        if flags.cancelled() {
            return Ok(Outcome::Cancelled);
        }
        if speech::is_noise(&heard.text, heard.silent) {
            return Ok(Outcome::NothingHeard);
        }
        self.route(heard.text, lang, window, flags, phase, mode)
    }

    /// What a request asks for, and the answer to it: a preference, a task, a lesson, a question
    /// about the screen, an answer in words or a pointer.
    fn route(
        &mut self,
        text: String,
        lang: Language,
        window: ForegroundWindow,
        flags: &Flags,
        phase: &dyn Fn(Phase),
        mode: Mode,
    ) -> Result<Outcome> {
        let anchor = Some(window.rect);
        // "Recuerda que prefiero Outlook", "olvida lo que te dije".
        if let Some(command) = preferences::command(&text) {
            return self.preference(command, &text, lang, anchor);
        }
        // "Borra los dibujos" (before commands: "borra" is one).
        if intent::wants_clear(&text) {
            return Ok(self.clear(&text, lang));
        }
        // "Skip that song", "pausa la música", "volume 30%": at once, without the model.
        if let Some(done) = self.media(&text, lang, anchor) {
            return Ok(done);
        }

        // The user talked for a while, and the window may show another page by now.
        let window = screen::current(&window).unwrap_or(window);
        if self.blocked(&window) {
            return Ok(Outcome::Blocked);
        }
        if self.is_private(&window) {
            self.saw_private.set(true);
            return Ok(Outcome::Private);
        }
        // "¿Puedes ver mis dos pantallas?" reads like a request ("puedes…") but asks about the
        // screen: it is answered from pictures of every monitor, not done as a task.
        if agent::do_prefix(&text).is_none() && intent::wants_screen(&text) {
            return self.about_screen(&text, lang, window, flags);
        }
        // "Do it": by its hotkey, by starting with "hazlo…" / "do it…", or, unless it was turned
        // off in the menu, by asking for something to be done ("abre el explorador…"); a question
        // is answered by pointing. Just "hazlo" does what was shown last in this window.
        let task = task_to_do(&text, mode);
        if let Some(task) = task {
            let (task, lang) = if task.trim().is_empty() {
                match self
                    .last
                    .as_ref()
                    .filter(|l| l.hwnd == window.hwnd && l.at.elapsed() < CORRECTION_WINDOW)
                {
                    Some(last) => (last.request.clone(), last.lang),
                    None => return Ok(Outcome::NoTask),
                }
            } else {
                (task, lang)
            };
            return self.do_task(&task, lang, window, flags, phase, DoAs::Spoken);
        }

        // With no window in front there is nothing to point at or explain.
        if window.is_desktop() && !intent::wants_screen(&text) {
            return Ok(Outcome::NoTask);
        }

        // "No, it's in the View menu" right after an answer in the same window: ask the same
        // request again, with what the user said, and without the elements they rejected.
        if lessons::is_correction(&text)
            && let Some(last) = self
                .last
                .clone()
                .filter(|l| l.hwnd == window.hwnd && l.at.elapsed() < CORRECTION_WINDOW)
        {
            info!(
                "a correction ({}) of the last answer ({})",
                logged::length(&text),
                last.element.kind
            );
            let mut wrong = last.rejected.clone();
            wrong.push(last.element.clone());
            let fix = Correction {
                said: text.clone(),
                wrong,
            };
            return self.point(&last.request, last.lang, window, flags, Some(fix));
        }
        // "¿Qué dice el error en el bloc de notas?" while another window is in front.
        if let Some(named) = self.named_window(&text, &window) {
            return self.explain(&text, lang, named, flags);
        }
        if intent::wants_screen(&text) {
            return self.about_screen(&text, lang, window, flags);
        }
        if intent::wants_tour(&text) {
            return self.tour(&text, lang, window, flags);
        }
        if self.wants_words(&text) {
            return self.explain(&text, lang, window, flags);
        }
        // Nothing is done that was not asked with "hazlo" / "do it" or the "do it" hotkey:
        // everything else is pointed at or explained.
        self.point(&text, lang, window, flags, None)
    }

    /// Keeps a preference, or forgets them all, and says so.
    fn preference(
        &mut self,
        command: preferences::Command,
        request: &str,
        lang: Language,
        anchor: Option<Rect>,
    ) -> Result<Outcome> {
        let say = strings::for_language(lang);
        let reply = match &command {
            preferences::Command::Remember(what) => {
                preferences::remember(what)?;
                info!("a preference was added");
                say.remembered.replace("{what}", what)
            }
            preferences::Command::Forget => {
                preferences::forget()?;
                info!("the preferences were emptied");
                say.forgot.to_string()
            }
        };
        self.show_and_say(Status::Answer, &reply, &reply, anchor, lang);
        Ok(Outcome::Answered {
            request: request.to_string(),
            language: lang,
            target: None,
            reply,
            label: String::new(),
            place: PREFERENCES.into(),
            took: Duration::ZERO,
            from_memory: false,
            correction: false,
        })
    }

    /// A media request ("skip that song", "pausa la música", "set volume to 30%"), done at once
    /// through Windows' media sessions and the mixer, without the model. `None`: it is not one,
    /// or there is nothing to do it on, and the request goes on as before.
    fn media(&mut self, text: &str, lang: Language, anchor: Option<Rect>) -> Option<Outcome> {
        let request = media::parse(text)?;
        let started = Instant::now();
        let say = strings::for_language(lang);
        let reply = match media::run(&request, &self.config.media.default_app, say) {
            Ok(Some(reply)) => reply,
            Ok(None) => {
                info!("media: nothing to do it on, so the model takes it");
                return None;
            }
            Err(e) => {
                warn!("media: {e:#}; the model takes it");
                return None;
            }
        };
        // Only an answer to a question is said: the rest is shown, not spoken over the music.
        if reply.speak {
            self.show_and_say(Status::Answer, &reply.text, &reply.text, anchor, lang);
        } else {
            self.show(Status::Answer, &reply.text, anchor);
        }
        Some(Outcome::Answered {
            request: text.to_string(),
            language: lang,
            target: None,
            reply: reply.text,
            label: String::new(),
            place: MEDIA.into(),
            took: started.elapsed(),
            from_memory: false,
            correction: false,
        })
    }

    /// Takes the drawings and the answer off the screen ("borra los dibujos").
    fn clear(&mut self, request: &str, lang: Language) -> Outcome {
        self.hide();
        info!("drawings cleared");
        Outcome::Answered {
            request: request.to_string(),
            language: lang,
            target: None,
            reply: String::new(),
            label: String::new(),
            place: CLEARED.into(),
            took: Duration::ZERO,
            from_memory: false,
            correction: false,
        }
    }

    /// Shows the user around `window` ("explícame esta ventana", "show me around"): its main
    /// parts numbered on screen, and what it is for, shown and said. A window without enough
    /// controls is answered in words instead.
    fn tour(
        &mut self,
        request: &str,
        lang: Language,
        mut window: ForegroundWindow,
        flags: &Flags,
    ) -> Result<Outcome> {
        let anchor = Some(window.rect);
        let say = strings::for_language(lang);
        let thinking = format!("{}: {request}", say.thinking);
        self.show(Status::Thinking, &thinking, anchor);
        let started = Instant::now();
        let brain = self.brain(flags)?;
        let (config, journal, saw) = (&self.config, &self.journal, &self.saw_private);
        // A browser may have gone to a private page since the request began.
        let blocked = |w: &ForegroundWindow| {
            note_private(journal, saw, w);
            off_limits(config, journal, say, w)
        };
        let snapshot = screen::read(&mut window, teach::MAX_ELEMENTS, &blocked)?;
        if snapshot.elements.len() < teach::MIN_ELEMENTS {
            return self.explain(request, lang, window, flags);
        }
        let mut notes = preferences::notes(&preferences::load());
        notes.extend(self.earlier());
        let tour = brain.tour(request, lang, &snapshot, &notes);
        let tour = tour?;
        if flags.cancelled() {
            return Ok(Outcome::Cancelled);
        }
        info!(
            "tour in {} ms: {} parts",
            tour.took.as_millis(),
            tour.marks.len()
        );
        if let Some(o) = &self.overlay {
            o.clear_marks();
            for (id, label) in &tour.marks {
                if let Some(e) = snapshot.element(*id) {
                    o.mark(Mark::Area(e.rect), label);
                }
            }
        }
        self.show_and_say(Status::Answer, &tour.reply, &tour.reply, anchor, lang);
        Ok(Outcome::Answered {
            request: request.to_string(),
            language: lang,
            target: None,
            reply: tour.reply,
            label: String::new(),
            place: TOUR.into(),
            took: started.elapsed(),
            from_memory: false,
            correction: false,
        })
    }

    /// Another open window the request names by its app or the end of its title ("in Notepad",
    /// "en el bloc de notas"): never a blocked one.
    fn named_window(&self, text: &str, front: &ForegroundWindow) -> Option<ForegroundWindow> {
        uia::open_windows(SCREEN_LISTED + SCREEN_WINDOWS)
            .into_iter()
            .filter(|w| w.hwnd != front.hwnd && !self.blocked(w) && !self.is_private(w))
            .find(|w| intent::names_window(text, &window_labels(w)))
    }

    /// Answers a question about the whole screen ("¿qué tengo abierto?", "summarize my
    /// windows") in words. What goes to Gemini: the text of the controls of the window in front
    /// and up to three more, the titles of up to `SCREEN_LISTED` others, a picture of every
    /// monitor, the preferences and the recent exchanges. Blocked and private windows are left
    /// out of the text and the titles and painted black in the pictures; terminals are painted
    /// black too, unless `capture_terminals` is on.
    fn about_screen(
        &mut self,
        request: &str,
        lang: Language,
        window: ForegroundWindow,
        flags: &Flags,
    ) -> Result<Outcome> {
        let anchor = Some(window.rect);
        let say = strings::for_language(lang);
        let thinking = format!("{}: {request}", say.thinking);
        self.show(Status::Thinking, &thinking, anchor);
        let started = Instant::now();
        let brain = self.brain(flags)?;
        let mut read = Vec::new();
        let mut listed = Vec::new();
        let mut kept_out = 0;
        let (config, journal, saw) = (&self.config, &self.journal, &self.saw_private);
        let blocked = |w: &ForegroundWindow| {
            note_private(journal, saw, w);
            off_limits(config, journal, say, w)
        };
        let showing = |w: &ForegroundWindow| self.showing(w);
        let others = uia::open_windows(SCREEN_LISTED + SCREEN_WINDOWS)
            .into_iter()
            .filter(|w| w.hwnd != window.hwnd);
        let first = (!window.is_desktop()).then(|| window.clone());
        for (i, mut w) in first.into_iter().chain(others).enumerate() {
            // The window in front was looked at already; with none, the first is another.
            if (i > 0 || window.is_desktop()) && showing(&w) == Showing::Nothing {
                kept_out += 1;
                continue;
            }
            let minimized = w.rect.left <= -32000;
            if read.len() < SCREEN_WINDOWS && !minimized {
                match screen::read(&mut w, WORDS_ELEMENTS, &blocked) {
                    Ok(s) => {
                        read.push(s);
                        continue;
                    }
                    // A tab that went to another page since it was listed.
                    Err(e) if e.is::<OffLimits>() => {
                        kept_out += 1;
                        continue;
                    }
                    Err(e) => info!(
                        "a window could not be read for the screen: {}",
                        logged::unquoted(&format!("{e:#}"))
                    ),
                }
            }
            if listed.len() < SCREEN_LISTED {
                listed.push(format!("{} \"{}\"", window_labels(&w)[0], w.title));
            }
        }
        if kept_out > 0 {
            info!("{kept_out} window(s) kept out of a question about the screen");
        }
        if read.is_empty() {
            return self.explain(request, lang, window, flags);
        }
        let (pngs, _) = self.monitor_pictures().unwrap_or_default();
        let mut notes = preferences::notes(&preferences::load());
        notes.extend(self.earlier());
        let words = brain.answer_about_screen(request, lang, &read, &listed, &pngs, &notes);
        let words = words?;
        if flags.cancelled() {
            return Ok(Outcome::Cancelled);
        }
        info!(
            "answered about the screen ({} windows read, {} listed) in {} ms: {} characters",
            read.len(),
            listed.len(),
            words.took.as_millis(),
            words.reply.chars().count()
        );
        self.show_and_say(Status::Answer, &words.reply, &words.reply, anchor, lang);
        Ok(Outcome::Answered {
            request: request.to_string(),
            language: lang,
            target: None,
            reply: words.reply,
            label: String::new(),
            place: WORDS.into(),
            took: started.elapsed(),
            from_memory: false,
            correction: false,
        })
    }

    /// A picture of every monitor, with what may not be shown painted black: of every window
    /// that shows, dialogs and tool windows too. Also says how many windows were painted out.
    fn monitor_pictures(&self) -> Result<(Vec<Vec<u8>>, usize)> {
        let config = &self.config;
        // Without the list of windows there is no telling what to paint black: no pictures.
        let mut painted_out = 0;
        // The windows are listed and judged again for each try at each monitor.
        let mut look = || {
            let shown = uia::shown_windows()?;
            let open: Vec<(uia::Rect, bool)> = shown
                .iter()
                .flat_map(|w| {
                    let shows = pictured(config, &w.window, self.showing(&w.window));
                    painted(w.window.rect, w.covers, shows)
                })
                .collect();
            painted_out = open.iter().filter(|(_, hidden)| *hidden).count();
            Ok((shown, open))
        };
        let pngs: Vec<Vec<u8>> = capture::monitors()
            .into_iter()
            .filter_map(|m| {
                capture::monitor_without(m, &mut look)
                    .and_then(|image| image.fit(config.screenshot_max_side).to_png())
                    .map_err(|e| info!("a monitor could not be captured: {e:#}"))
                    .ok()
            })
            .collect();
        info!(
            "{} monitor(s) captured, {painted_out} window(s) painted out",
            pngs.len()
        );
        if pngs.is_empty() {
            anyhow::bail!("no monitor could be captured");
        }
        Ok((pngs, painted_out))
    }

    /// Whether a request is answered in words: a question about the window, or a follow-up of
    /// an answer in words a moment ago ("¿y la segunda?").
    fn wants_words(&mut self, request: &str) -> bool {
        intent::wants_answer(request)
            || (conversation::follows_up(request) && self.conversation.last_in_words())
    }

    /// Answers a question about `window` in words ("what does this error mean?", "resume este
    /// correo"): from a picture of the window and the text of its controls, shown and said.
    fn explain(
        &mut self,
        request: &str,
        lang: Language,
        mut window: ForegroundWindow,
        flags: &Flags,
    ) -> Result<Outcome> {
        let anchor = Some(window.rect);
        let say = strings::for_language(lang);
        let thinking = format!("{}: {request}", say.thinking);
        self.show(Status::Thinking, &thinking, anchor);
        let started = Instant::now();
        let brain = self.brain(flags)?;
        let (config, journal, saw) = (&self.config, &self.journal, &self.saw_private);
        // A browser may have gone to a private page since the request began.
        let blocked = |w: &ForegroundWindow| {
            note_private(journal, saw, w);
            off_limits(config, journal, say, w)
        };
        let hidden = |w: &ForegroundWindow| off_limits(config, journal, say, w).is_some();
        let rules = screen::Pictures {
            hidden: &hidden,
            terminals: config.capture_terminals,
            say,
        };
        let snapshot = screen::read(&mut window, WORDS_ELEMENTS, &blocked)?;
        // Some windows draw nothing a capture can see (they come out black), and one is not
        // taken with a hidden window under it: the text alone then.
        let side = config.screenshot_max_side;
        let png = match screen::read_picture(&mut window, side, &blocked, &rules) {
            Err(e) if e.is::<OffLimits>() => return Err(e),
            Ok(png) => Some(png),
            Err(e) => {
                info!(
                    "no picture of the window for the answer: {}",
                    logged::unquoted(&format!("{e:#}"))
                );
                None
            }
        };
        let mut notes = preferences::notes(&preferences::load());
        notes.extend(self.earlier());
        let words = brain.answer_in_words(request, lang, &snapshot, png.as_deref(), &notes);
        let words = words?;
        if flags.cancelled() {
            return Ok(Outcome::Cancelled);
        }
        // The reply may repeat what the window shows (an email, a document): only its length is
        // logged.
        info!(
            "answer in words in {} ms ({} characters, {})",
            words.took.as_millis(),
            words.reply.chars().count(),
            if png.is_some() {
                "picture and text"
            } else {
                "text only"
            }
        );
        self.show_and_say(Status::Answer, &words.reply, &words.reply, anchor, lang);
        Ok(Outcome::Answered {
            request: request.to_string(),
            language: lang,
            target: None,
            reply: words.reply,
            label: String::new(),
            place: WORDS.into(),
            took: started.elapsed(),
            from_memory: false,
            correction: false,
        })
    }

    /// Carries out `task` in `window`, step by step, behind the safety gate (see `agent`). `auto`:
    /// the request was taken for a command without "hazlo", so it is shown first for a moment.
    fn do_task(
        &mut self,
        task: &str,
        lang: Language,
        window: ForegroundWindow,
        flags: &Flags,
        phase: &dyn Fn(Phase),
        how: DoAs,
    ) -> Result<Outcome> {
        let (spoken, teach) = (how == DoAs::Spoken, how == DoAs::Lesson);
        let began = Stamp::now();
        let anchor = Some(window.rect);
        let say = strings::for_language(lang);
        self.last = None;
        // What was heard, before anything is done: a misheard command can still be stopped. The
        // first step is planned meanwhile; only acting waits for the end of it (see `agent`).
        let not_before = spoken.then(|| {
            phase(Phase::Doing);
            self.show(
                Status::Confirm,
                &format!("{}: «{task}» · {}", say.about_to, say.esc_cancels),
                anchor,
            );
            Instant::now() + AUTO_PREVIEW
        });
        let brain = self.brain(flags)?;
        phase(Phase::Doing);
        // A request still shown stays on screen until the first step.
        if !spoken {
            self.show(Status::Acting, &format!("{}: {task}", say.doing), anchor);
        }
        let mut notes = Vec::new();
        if self.config.learn {
            for l in self.lessons.paths_for(&window.app, task) {
                notes.push(brain::as_data(&format!(
                    "Last time, \"{}\" was done in this app with: {}.",
                    l.request,
                    l.path.join(", then ")
                )));
            }
        }
        notes.extend(preferences::notes(&preferences::load()));
        notes.append(&mut self.task_notes);
        if conversation::follows_up(task) {
            notes.extend(self.earlier());
        }
        let app = window.app.clone();
        // Shift during the task: written down as any request.
        let gemini = self.gemini()?;
        let hear = || self.interjection(flags, &gemini, None);
        // Wherever the task goes: once it has been in a private window, what it says may repeat it.
        let looked_at = |w: &ForegroundWindow| note_private(&self.journal, &self.saw_private, w);
        let say_aloud = |spoken: &str, shown: &str, anchor: Option<Rect>| {
            self.show_and_say(Status::Confirm, shown, spoken, anchor, lang)
        };
        // Before a send: the question out loud, shown when the voice begins; then a tone, and
        // the microphone opens for the answer. Asked again once when nothing is heard. The name
        // or Shift cuts the question short: the user answers already, so there is no tone.
        let ask = |question: &str, anchor: Option<Rect>| -> Option<String> {
            for again in [false, true] {
                let (spoken, shown) = if again {
                    (
                        say.not_heard_ask_again.to_string(),
                        format!("{} {question}", say.not_heard_ask_again),
                    )
                } else {
                    (question.to_string(), question.to_string())
                };
                self.show_and_say(Status::Confirm, &shown, &spoken, anchor, lang);
                tts::wait_until_said(Duration::from_secs(30));
                if flags.cancelled() {
                    return None;
                }
                let opened = if flags.interject.swap(false, Ordering::Relaxed) {
                    self.show(Status::Listening, say.say_yes_or_no, anchor);
                    None
                } else {
                    self.turn_to_answer(flags, anchor, say)
                };
                if let Some(answer) = self.interjection(flags, &gemini, opened) {
                    // The name said before the answer ("Wayfinder, sí") asked to talk: this was it.
                    flags.interject.store(false, Ordering::Relaxed);
                    flags.restart.store(false, Ordering::Relaxed);
                    return Some(answer);
                }
                if flags.cancelled() {
                    return None;
                }
            }
            None
        };
        let wake_name = self
            .wake
            .as_ref()
            .and_then(|_| self.config.wake.words.first())
            .map(|w| wake::display_name(w));
        // The same without noting it: for the windows around one that is pictured.
        let hidden =
            |w: &ForegroundWindow| off_limits(&self.config, &self.journal, say, w).is_some();
        // Every monitor, as for a question about the screen.
        let screens = || {
            let (pngs, _) = self.monitor_pictures()?;
            Ok(pngs)
        };
        let job = Task {
            screens: &screens,
            request: task,
            lang,
            window,
            max_steps: self.config.max_steps,
            notes,
            think: self.config.do_thinking && !State::load().quick_steps,
            pace: State::load().pace,
            hear: Some(&hear),
            ask: if VOICE_CONFIRM { Some(&ask) } else { None },
            teach,
            say_aloud: Some(&say_aloud),
            looked_at: Some(&looked_at),
            wake_name,
            not_before,
            finish_unchecked: State::load().finish_unchecked,
            screenshot_max_side: self.config.screenshot_max_side,
            hidden: &hidden,
            capture_terminals: self.config.capture_terminals,
        };
        // A private window is never seen, even one the task opens or comes to.
        let (config, journal) = (&self.config, &self.journal);
        let blocked = |w: &ForegroundWindow| off_limits(config, journal, say, w);
        let report = agent::run(
            &brain,
            &job,
            flags,
            self.gate.as_ref(),
            self.overlay.as_ref(),
            say,
            &blocked,
        );
        let task_window = job.window.clone();
        // Called while the model gave its last answer: the task is over without having heard the
        // user, so what they say is the next request.
        let called = flags.interject.swap(false, Ordering::Relaxed);
        flags.restart.store(false, Ordering::Relaxed);
        let next = if called && report.is_ok() && !flags.cancelled() {
            self.show(Status::Listening, say.listening, anchor);
            next_request(hear())
        } else {
            None
        };
        // What was kept for the task and not read is dropped: until then the name is not heard.
        // (The name while it was thinking keeps it for the request that starts now.)
        if let Some(wake) = &self.wake
            && !flags.cut.load(Ordering::Relaxed)
        {
            wake.close_tap();
        }
        let report = report?;
        let mut ending = report.ending;
        // The terminal cannot wait for the user's own click.
        if !self.can_confirm && ending == Ending::Stopped(say.not_confirmed.into()) {
            ending = Ending::Stopped(say.terminal_cannot_confirm.into());
        }
        // Called during a pause with something else to do: that is the request now.
        if let Ending::Replaced(said) = ending {
            info!(
                "the task was replaced during a pause after {} steps",
                report.steps.len()
            );
            return self.go_on_with(said, lang, task_window, flags, phase);
        }
        info!(
            "the task ({}) {} after {} steps in {:.1} s",
            logged::length(task),
            ending.for_log(),
            report.steps.len(),
            report.took.as_secs_f32()
        );
        let anchor = screen::current(&task_window).map(|w| w.rect).or(anchor);
        // It may end in a window it opened and did not look at.
        if let Some(w) = agent::window_in_front() {
            note_private(&self.journal, &self.saw_private, &w);
        }
        let private = self.saw_private.get();
        match &ending {
            // The user is already on to something else.
            _ if next.is_some() => {}
            Ending::Done(reply) => self.show_and_say(Status::Answer, reply, reply, anchor, lang),
            Ending::Stopped(why) => self.show_and_say(Status::Error, why, why, anchor, lang),
            Ending::Cancelled | Ending::Replaced(_) => self.hide(),
        }
        // Nothing is learned from a private window, nor from a task that went through one: the
        // lesson would come back in the prompt of another task.
        if matches!(ending, Ending::Done(_)) && self.config.learn && !private {
            let path = agent::useful_path(&report.steps);
            if !path.is_empty() {
                let lesson = self
                    .lessons
                    .learn_path(&app, task, path, Stamp::now())
                    .clone();
                if let Err(e) = self.lessons.save() {
                    log::warn!("could not save the lessons: {e:#}");
                }
                if lesson.hits == 1 {
                    self.journal.learned(format!(
                        "{} · «{}» → {}",
                        app_name(&app),
                        lesson.request,
                        steps_summary(&report.steps)
                    ));
                }
            }
        }
        let did = Ok(Outcome::Did {
            request: task.to_string(),
            language: lang,
            ending,
            steps: report.steps,
            took: report.took,
        });
        let Some(said) = next else {
            return did;
        };
        info!(
            "called as the task ended: a new request ({} characters)",
            said.chars().count()
        );
        // Kept first, so the new request can refer to it ("y ponle la fecha de hoy").
        self.write_journal(&did, private, &app, began);
        self.remember(&did, &app, private);
        self.go_on_with(said, lang, task_window, flags, phase)
    }

    /// What the user said in place of a task, or as it ended, is the request now. It is about the
    /// window in front, or `window` when none can be told.
    fn go_on_with(
        &mut self,
        said: String,
        lang: Language,
        window: ForegroundWindow,
        flags: &Flags,
        phase: &dyn Fn(Phase),
    ) -> Result<Outcome> {
        // No task runs any more: the name cuts this request short, as it does any other, instead
        // of asking a task to listen.
        phase(Phase::Thinking);
        flags.paused.store(false, Ordering::Relaxed);
        self.heard = Some(said.clone());
        let window = agent::window_in_front().unwrap_or(window);
        if self.blocked(&window) {
            return Ok(Outcome::Blocked);
        }
        self.route(said, lang, window, flags, phase, Mode::Teach)
    }

    /// Finds what `request` needs in `window` and points at it.
    fn point(
        &mut self,
        request: &str,
        lang: Language,
        window: ForegroundWindow,
        flags: &Flags,
        fix: Option<Correction>,
    ) -> Result<Outcome> {
        let correction = fix.is_some();
        let anchor = Some(window.rect);
        let say = strings::for_language(lang);
        let thinking = format!("{}: {request}", say.thinking);
        self.show(Status::Thinking, &thinking, anchor);
        let started = Instant::now();
        let brain = self.brain(flags)?;
        // A correction is asked with what the user just said as the request, the first request as
        // context, and the elements they rejected left off the list. (Asked the other way round,
        // the first request's words won and the model pointed at the same thing again.)
        let asked = match &fix {
            Some(f) => f.said.as_str(),
            None => request,
        };
        // A follow-up ("¿y ese?", "the other one") gets the exchanges before it.
        let exchanges = if conversation::follows_up(asked) {
            self.earlier()
        } else {
            Vec::new()
        };
        let (config, journal, saw) = (&self.config, &self.journal, &self.saw_private);
        // A browser may have gone to a private page since the request began.
        let blocked = |w: &ForegroundWindow| {
            note_private(journal, saw, w);
            off_limits(config, journal, say, w)
        };
        let hidden = |w: &ForegroundWindow| off_limits(config, journal, say, w).is_some();
        let mut question = Question::new(asked, lang);
        question.blocked = &blocked;
        question.hidden = Some(&hidden);
        question.sight = self.sight;
        if let Some(f) = &fix {
            for e in &f.wrong {
                question.exclude.push((e.kind, &e.name));
            }
            let wrong: Vec<String> = f
                .wrong
                .iter()
                .map(|e| format!("{} \"{}\"", e.kind, e.name))
                .collect();
            question.notes.push(brain::as_data(&format!(
                "The user first asked: \"{request}\". You pointed at {}, and the user says that is \
                 wrong (it is not on the list any more).",
                wrong.join(", then ")
            )));
        }
        // What the user asked to keep in mind, on every request.
        question
            .notes
            .extend(preferences::notes(&preferences::load()));
        question.notes.extend(exchanges);
        // A correction asks the model again rather than repeating what memory says.
        if self.config.learn && !correction {
            question.lessons = Some(&self.lessons);
        }
        let (hwnd, process) = (window.hwnd, window.app.clone());
        // The ring of the answer just before, kept next to this one for a follow-up.
        let earlier = (fix.is_none() && conversation::follows_up(asked))
            .then(|| {
                self.last
                    .as_ref()
                    .filter(|l| l.hwnd == hwnd && l.at.elapsed() < CORRECTION_WINDOW)
                    .map(|l| (l.element.rect, l.label.clone()))
            })
            .flatten();
        let found = teach::find(&brain, &self.config, &question, window);
        let found = found?;
        if flags.cancelled() {
            return Ok(Outcome::Cancelled);
        }
        if let Some(o) = &self.overlay
            && let Some(mark) = found.mark
        {
            // "¿Y ese?" right after an answer in the same window: both rings stay, numbered.
            match &earlier {
                Some((rect, label)) => {
                    o.clear_marks();
                    o.mark(Mark::Area(*rect), label);
                    o.mark(mark, &found.answer.label);
                }
                None => o.point(mark, &found.answer.label),
            }
        }
        self.show_and_say(
            Status::Answer,
            &found.answer.reply,
            &found.answer.reply,
            anchor,
            lang,
        );
        self.last = found.element.clone().map(|element| Last {
            request: request.to_string(),
            lang,
            app: process.clone(),
            hwnd,
            private: self.saw_private.get(),
            element,
            reply: found.answer.reply.clone(),
            label: found.answer.label.clone(),
            corrected: correction,
            rejected: fix.as_ref().map(|f| f.wrong.clone()).unwrap_or_default(),
            at: Instant::now(),
            settled: false,
        });
        Ok(Outcome::Answered {
            request: request.to_string(),
            language: lang,
            target: found
                .element
                .as_ref()
                .map(|e| journal::target(e.kind, &e.name)),
            reply: found.answer.reply,
            label: found.answer.label,
            place: found.place,
            took: started.elapsed(),
            from_memory: found.from_memory,
            correction,
        })
    }

    /// The user's physical click at (x, y) after an answer: on the element pointed at, the answer
    /// was right; on another control of the same window, that control may be what was meant.
    pub fn clicked(&mut self, x: i32, y: i32) {
        let Some(last) = self.last.as_mut() else {
            return;
        };
        if last.settled || last.at.elapsed() >= CLICK_WINDOW {
            return;
        }
        last.settled = true;
        let last = last.clone();
        if !self.config.learn {
            return;
        }
        let r = last.element.rect;
        let on_target = x >= r.left - 4 && x <= r.right + 4 && y >= r.top - 4 && y <= r.bottom + 4;
        if on_target {
            self.journal.clicked();
        }
        // Nothing is learned from a private window.
        if last.private {
            return;
        }
        let (name, kind, reply, label, how) = if on_target {
            let how = if last.corrected {
                How::Corrected
            } else {
                How::Clicked
            };
            (
                last.element.name.clone(),
                last.element.kind.to_string(),
                last.reply.clone(),
                last.label.clone(),
                how,
            )
        } else {
            let Ok(window) = uia::window(last.hwnd) else {
                return;
            };
            let off = |w: &ForegroundWindow| self.blocked(w) || self.is_private(w);
            let Ok((name, kind, control, root)) = screen::element_at(x, y, &window, &off) else {
                return;
            };
            if root != last.hwnd || name.trim().is_empty() || !control {
                return;
            }
            // After a correction, the user's own click is the answer; otherwise it may be
            // something else entirely, so it has to happen twice.
            let how = if last.corrected {
                How::Corrected
            } else {
                How::Observed
            };
            (name, kind, String::new(), String::new(), how)
        };
        let lesson = self
            .lessons
            .learn(
                &last.app,
                &last.request,
                &name,
                &kind,
                &reply,
                &label,
                how,
                Stamp::now(),
            )
            .clone();
        info!("learned ({:?}, {}×): {kind}", lesson.how, lesson.hits);
        if let Err(e) = self.lessons.save() {
            log::warn!("could not save the lessons: {e:#}");
        }
        // The digest lists what became an answer from memory.
        let newly_certain = lesson.how == How::Corrected || lesson.hits == 2;
        if newly_certain {
            let ui = strings::interface(&self.config.ui_language);
            let why = match lesson.how {
                How::Clicked | How::Done => ui.how_clicked,
                How::Corrected => ui.how_corrected,
                How::Observed => ui.how_observed,
            };
            self.journal.learned(format!(
                "{} · «{}» → {} ({why})",
                app_name(&last.app),
                lesson.request,
                journal::target(&kind, &name)
            ));
        }
    }

    /// Whether a window is one of those never read, by its own names or by those of the windows
    /// that own it.
    fn blocked(&self, window: &ForegroundWindow) -> bool {
        is_blocked(&self.config, window)
    }

    /// See the function of the same name.
    fn is_private(&self, window: &ForegroundWindow) -> bool {
        is_private(&self.journal, window)
    }

    /// What a picture of the screen may show of a window.
    fn showing(&self, window: &ForegroundWindow) -> Showing {
        if self.blocked(window) || is_listed_private(&self.journal, window) {
            return Showing::Nothing;
        }
        Showing::Whole
    }

    /// Whether answers are said out loud: on in the settings, and not turned off in the menu.
    fn speaks(&self) -> bool {
        self.config.voice.speak && !State::load().speak_off
    }

    fn say(&self, text: &str, lang: Language) {
        self.say_with(text, lang, None);
    }

    /// `say`, with something to do the moment the voice begins.
    fn say_with(&self, text: &str, lang: Language, on_start: Option<tts::OnStart>) {
        if !self.speaks() {
            return;
        }
        self.speaker.say(text, lang, &self.config.voice, on_start);
    }

    /// Shows `shown` and says `spoken` as one thing: the caption appears the moment the voice
    /// begins (or after `CAPTION_WAIT`, when the voice is that late). Without a voice, or when none
    /// can say it, it appears at once; that another voice than the one picked speaks is added to it
    /// one time.
    fn show_and_say(
        &self,
        status: Status,
        shown: &str,
        spoken: &str,
        anchor: Option<Rect>,
        lang: Language,
    ) {
        let remote = self.overlay.as_ref().map(|o| o.remote());
        let (Some(remote), true) = (remote, self.speaks()) else {
            self.show(status, shown, anchor);
            self.say(spoken, lang);
            return;
        };
        let shown = shown.to_string();
        let caption = move || remote.status(status, &shown, anchor);
        let on_start = tts::OnStart::new(caption, CAPTION_WAIT);
        self.say_with(spoken, lang, Some(on_start));
    }

    /// The moment the user may answer: a short tone, and the caption says so. The microphone is
    /// open before the tone, so a quick answer is not lost: the listener's, which keeps the sound
    /// from here on, or, when it has none (the wake word is off), one opened here.
    fn turn_to_answer(
        &self,
        flags: &Flags,
        anchor: Option<Rect>,
        say: &strings::Strings,
    ) -> Option<Opened> {
        let listener = self.wake.as_ref().filter(|w| w.listening());
        let mut opened = None;
        if let Some(wake) = listener {
            if self.speaks() {
                tts::play_and_wait(&tts::turn_tone());
            }
            wake.want_tap();
        } else {
            match self.open_microphone(flags, self.speaks()) {
                Ok(o) => opened = Some(o),
                Err(e) => warn!("could not open the microphone for the answer: {e:#}"),
            }
        }
        self.show(Status::Listening, say.say_yes_or_no, anchor);
        if let Some(wake) = listener {
            wake.wait_for_tap(TAP_OPENS);
        }
        opened
    }

    /// Opens the microphone and then plays the turn tone, if `tone`: what is said from the end
    /// of the tone on is heard, by a detector that already knows the room. A Bluetooth headset's
    /// always gets the tone: it takes about a second to switch to its hands-free mode, and what
    /// is said meanwhile is lost.
    fn open_microphone(&self, flags: &Flags, tone: bool) -> Result<Opened> {
        let mut recorder = Recorder::start(&self.config.microphone)?;
        let hands_free = audio::is_hands_free(&self.config.microphone);
        if hands_free {
            wait_for_sound(&mut recorder, flags);
        }
        if tone || hands_free {
            tts::play_and_wait(&tts::turn_tone());
        }
        let mut room = Vad::new(recorder.rate(), END_SILENCE);
        room.feed(&recorder.drain());
        Ok(Opened {
            recorder,
            floor_db: room.floor_db(),
        })
    }

    /// Records until the request is over. `None`: cancelled, or nothing was said. After a heard
    /// name, or whenever the wake-word listener holds the microphone, the sound comes from its
    /// stream, so nothing said is lost while another one opens; otherwise from `opened`, or a
    /// microphone opened for this request only.
    fn listen(
        &self,
        flags: &Flags,
        tap: &TapGuard,
        opened: Option<Opened>,
    ) -> Result<Option<Said>> {
        enum Source<'a> {
            Mic(Box<Recorder>),
            Wake(&'a wake::Shared),
        }
        let (mut source, rate, floor) = match (&tap.0, opened) {
            (Some(t), _) => (Source::Wake(&t.shared), t.info.rate, t.info.floor_db),
            (None, opened) => {
                let Opened { recorder, floor_db } = match opened {
                    Some(opened) => opened,
                    None if audio::is_hands_free(&self.config.microphone) => {
                        self.open_microphone(flags, true)?
                    }
                    None => Opened {
                        recorder: Recorder::start(&self.config.microphone)?,
                        floor_db: None,
                    },
                };
                let rate = recorder.rate();
                (Source::Mic(Box::new(recorder)), rate, floor_db)
            }
        };
        let mut vad = Vad::new(rate, END_SILENCE).with_floor(floor);
        let mut recorded = Vec::with_capacity(rate as usize * 8);
        let max = Duration::from_secs(self.config.max_listen_seconds.max(2));
        let started = Instant::now();
        let mut stopped_by_hand = false;
        loop {
            std::thread::sleep(Duration::from_millis(40));
            let chunk = match &mut source {
                Source::Mic(recorder) => recorder.drain(),
                Source::Wake(shared) => shared.drain(),
            };
            recorded.extend_from_slice(&chunk);
            let voice = vad.feed(&chunk);
            if flags.cancelled() {
                return Ok(None);
            }
            if flags.stop_listening.load(Ordering::Relaxed) {
                stopped_by_hand = true;
                break;
            }
            match voice {
                // Shift held down: the user decides when it ends, by letting it go.
                Voice::Done if !flags.holding.load(Ordering::Relaxed) => break,
                Voice::Waiting
                    if started.elapsed() > NO_SPEECH && !flags.holding.load(Ordering::Relaxed) =>
                {
                    // Nothing said: the levels are still told, and the recording kept.
                    break;
                }
                _ if started.elapsed() > max => break,
                _ => {}
            }
        }
        let (microphone, channels) = match &source {
            Source::Mic(recorder) => (recorder.name().to_string(), recorder.channel_levels()),
            Source::Wake(_) => ("the wake word's".to_string(), Vec::new()),
        };
        drop(source); // the microphone is closed from here on (or back to the listener)
        // Levels only, never what was said.
        let db = |level: Option<f32>| level.map_or("none".into(), |l| format!("{l:.0} dBFS"));
        let (voice, floor) = (vad.voice_db(), vad.floor_db());
        info!(
            "microphone \"{microphone}\": voice {}, background {}, channels [{}]",
            db(voice),
            db(floor),
            channels
                .iter()
                .map(|&l| db(Some(l)))
                .collect::<Vec<_>>()
                .join(", ")
        );
        // Kept before anything can give up on it: what is wrong with it is what is looked for.
        if let Some(path) = self.keep.borrow_mut().take() {
            match keep_recording(&path, &audio::to_16k(&recorded, rate)) {
                Ok(()) => info!("the recording was kept in {}", path.display()),
                Err(e) => warn!("the recording was not kept: {e:#}"),
            }
        }
        let start = match vad.speech_start() {
            Some(start) => start,
            // Ended by hand before the detector heard speech: let the transcription judge all of it.
            None if stopped_by_hand => 0,
            None => return Ok(None),
        };
        let before = tap.0.as_ref().map_or(&[][..], |t| t.info.before.as_slice());
        let kept = in_one_breath(before, start, rate);
        let named = !kept.is_empty();
        let from = if named {
            0
        } else {
            start
                .saturating_sub((rate as f32 * LEAD_IN_SECONDS) as usize)
                .min(recorded.len())
        };
        let mut audio = audio::to_16k(&[kept, &recorded[from..]].concat(), rate);
        let gain = audio::normalize(&mut audio, voice, floor);
        if gain > 0.0 {
            info!("a soft voice: amplified {gain:.0} dB before it is sent");
        }
        Ok(Some(Said { audio, named }))
    }

    /// What was said without the name it was called by. `named`: the recording holds the name.
    fn without_name<'a>(&self, text: &'a str, named: bool) -> &'a str {
        if named {
            wake::strip_called(text, &self.config.wake.words)
        } else {
            wake::strip_name(text, &self.config.wake.words)
        }
    }

    /// Shift tapped during a task: records until the user stops talking and returns what they
    /// said, or `None` when nothing was said or it could not be heard. The microphone is open
    /// only for this: `opened`, when it was opened ahead.
    fn interjection(
        &self,
        flags: &Flags,
        gemini: &Arc<Gemini>,
        opened: Option<Opened>,
    ) -> Option<String> {
        // Nothing is said over the user.
        tts::stop();
        // Over a window that must not be looked at, nothing is listened to.
        if !self.may_hear() {
            flags.holding.store(false, Ordering::Relaxed);
            return None;
        }
        // The name listener kept the sound from the moment Shift went down; without it (names
        // off) the microphone opens now.
        let tap = match &opened {
            Some(_) => TapGuard(None),
            None => TapGuard::take(self.wake.as_ref()),
        };
        let listened = self.listen(flags, &tap, opened);
        drop(tap);
        flags.stop_listening.store(false, Ordering::Relaxed);
        flags.holding.store(false, Ordering::Relaxed);
        let Said { audio, named } = match listened {
            Ok(Some(said)) => said,
            Ok(None) => return None,
            Err(e) => {
                warn!("could not listen during the task: {e:#}");
                return None;
            }
        };
        // Another window may be in front by now: nothing said over it goes out.
        if !self.may_hear() {
            return None;
        }
        let lang = State::load().language(&self.config.ui_language);
        let heard = match write_down(gemini, audio, lang, flags) {
            Ok(heard) => heard,
            Err(e) => {
                warn!("could not transcribe what was said during the task: {e:#}");
                return None;
            }
        };
        let text = speech::without_repeats(&heard.text);
        // Called by name during a pause: the name is how, not what.
        let text = self.without_name(&text, named).to_string();
        (!speech::is_noise(&text, heard.silent)).then_some(text)
    }

    /// Whether what the user says now may be recorded and sent: there is a window in front,
    /// and it is neither blocked nor private.
    fn may_hear(&self) -> bool {
        let Ok(front) = uia::front_or_desktop() else {
            return false;
        };
        let shown = if front.is_desktop() {
            match shown_on_an_empty_desktop() {
                Some(shown) => shown,
                None => return false,
            }
        } else {
            Vec::new()
        };
        self.refusal_over(std::iter::once(&front).chain(&shown))
            .is_none()
    }

    /// Why nothing said over `windows` may be heard, if it may not: one is blocked or private.
    fn refusal_over<'a>(
        &self,
        windows: impl Iterator<Item = &'a ForegroundWindow>,
    ) -> Option<Outcome> {
        for w in windows {
            if self.blocked(w) {
                return Some(Outcome::Blocked);
            }
            if self.is_private(w) {
                self.saw_private.set(true);
                return Some(Outcome::Private);
            }
        }
        None
    }

    fn show(&self, status: Status, text: &str, anchor: Option<Rect>) {
        if let Some(o) = &self.overlay {
            o.status(status, text, anchor);
        }
    }

    fn hide(&self) {
        if let Some(o) = &self.overlay {
            o.hide();
        }
    }
}

/// What shows while no window has the keyboard, but for overlays such as Wayfinder's own:
/// `None` when it cannot be listed.
fn shown_on_an_empty_desktop() -> Option<Vec<ForegroundWindow>> {
    let shown = uia::shown_windows().ok()?;
    Some(
        shown
            .into_iter()
            .filter(|s| !s.see_through)
            .map(|s| s.window)
            .collect(),
    )
}

/// What was said in a recording at 16 kHz; an error as soon as the request is dropped.
fn write_down(
    gemini: &Arc<Gemini>,
    audio: Vec<f32>,
    lang: Language,
    flags: &Flags,
) -> Result<speech::Heard> {
    let gemini = gemini.clone();
    unless_cancelled(&flags.cancel, move |dropped| {
        speech::transcribe(&gemini, &audio, lang, dropped)
    })
}

/// Writes a recording to a new file only the user can read.
fn keep_recording(path: &std::path::Path, samples: &[f32]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(&audio::wav(samples)))
        .map_err(|e| anyhow::anyhow!("could not create {}: {e}", path.display()))
}

/// What was recorded of a request, at 16 kHz.
struct Said {
    audio: Vec<f32>,
    /// It begins with the name the request was called by.
    named: bool,
}

/// A microphone opened before the user is told to speak, and the room's noise level in it.
struct Opened {
    recorder: Recorder,
    floor_db: Option<f32>,
}

/// The sound with the name (`before`) when the request goes on from it in one breath: by the time
/// the name was known the request had begun, `start` samples or less after. After a pause nothing
/// was lost, and the name is left out.
fn in_one_breath(before: &[f32], start: usize, rate: u32) -> &[f32] {
    const BREATH: f32 = 0.4;
    if start as f32 <= rate as f32 * BREATH {
        before
    } else {
        &[]
    }
}

/// A Bluetooth headset's microphone just opened: the headset takes about a second to switch to
/// its hands-free mode, and what is said meanwhile is lost. Waits for the microphone's first
/// sound (and that second at least), and drops what came before.
fn wait_for_sound(recorder: &mut Recorder, flags: &Flags) {
    const SWITCH: Duration = Duration::from_millis(1000);
    const LIMIT: Duration = Duration::from_secs(4);
    let started = Instant::now();
    let mut heard = false;
    while started.elapsed() < LIMIT && !flags.cancelled() {
        std::thread::sleep(Duration::from_millis(40));
        heard |= !recorder.drain().is_empty();
        if heard && started.elapsed() >= SWITCH {
            break;
        }
    }
}

/// The wake-word listener's sound, when a request reads it from there. Given back to the listener
/// when the request has it all, or ends.
struct TapGuard(Option<Tapped>);

struct Tapped {
    shared: Arc<wake::Shared>,
    info: wake::TapInfo,
}

impl TapGuard {
    /// The sound kept for this request, if any (see `Shared::asked_tap`).
    fn take(shared: Option<&Arc<wake::Shared>>) -> Self {
        Self::of(shared, |s| s.asked_tap(TAP_OPENS))
    }

    /// The same, and the sound from now on when there is none (see `Shared::tap_from_now`).
    fn from_now(shared: Option<&Arc<wake::Shared>>) -> Self {
        Self::of(shared, |s| s.tap_from_now(TAP_OPENS))
    }

    fn of(
        shared: Option<&Arc<wake::Shared>>,
        info: impl FnOnce(&wake::Shared) -> Option<wake::TapInfo>,
    ) -> Self {
        Self(shared.and_then(|shared| {
            Some(Tapped {
                info: info(shared)?,
                shared: shared.clone(),
            })
        }))
    }
}

impl Drop for TapGuard {
    fn drop(&mut self) {
        if let Some(t) = &self.0 {
            t.shared.close_tap();
        }
    }
}

/// The request in what the user said as a task ended, if there is one: "para" and "sigue" were
/// about the task, and there is nothing left to stop or go on with.
fn next_request(said: Option<String>) -> Option<String> {
    said.filter(|s| !intent::is_stop(s) && !intent::is_go_on(s))
}

/// The steps of a task for the journal: controls by name, content by kind, never typed text.
fn steps_summary(steps: &[DoneStep]) -> String {
    let mut parts: Vec<String> = steps
        .iter()
        .take(6)
        .map(|s| match s.action.as_str() {
            "press" => s.name.clone(),
            _ => journal::target(s.kind, &s.name),
        })
        .collect();
    if steps.len() > 6 {
        parts.push("…".into());
    }
    parts.join(" → ")
}

fn short(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

/// `CalculatorApp.exe` → `CalculatorApp`.
fn app_name(process: &str) -> String {
    process
        .strip_suffix(".exe")
        .or_else(|| process.strip_suffix(".EXE"))
        .unwrap_or(process)
        .to_string()
}

/// Whether a setting such as `blocked_windows` names a window: by its own title or process, or by
/// those of a window that owns it, since a dialog's title ("Save as") does not say whose it is.
fn is_named(
    window: &ForegroundWindow,
    owners: &[ForegroundWindow],
    listed: &dyn Fn(&str, &str) -> bool,
) -> bool {
    std::iter::once(window).chain(owners).any(|w| {
        w.names()
            .iter()
            .any(|(title, process)| listed(title, process))
    })
}

/// What a picture of the screen may show of a window.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Showing {
    Whole,
    Nothing,
}

/// What a picture of a monitor may show of a window that may be read as `showing` says:
/// nothing of a terminal, unless the settings allow it.
fn pictured(config: &Config, window: &ForegroundWindow, showing: Showing) -> Showing {
    if !config.capture_terminals && window.is_terminal() {
        return Showing::Nothing;
    }
    showing
}

/// How a window is laid on the picture of the screen, front first (see
/// `capture::monitor_without`). One that lets what is behind it show through (`covers` is false)
/// leaves the picture as it is, unless it is hidden itself.
fn painted(rect: Rect, covers: bool, showing: Showing) -> Vec<(Rect, bool)> {
    match showing {
        Showing::Nothing => vec![(rect, true)],
        Showing::Whole if covers => vec![(rect, false)],
        Showing::Whole => Vec::new(),
    }
}

/// What a window may be called in a request: its app ("notepad", "chrome") first, then the end
/// of its title ("Bloc de notas", "Google Chrome").
fn window_labels(window: &ForegroundWindow) -> Vec<String> {
    let app = window.app.trim_end_matches(".exe").trim_end_matches(".EXE");
    let mut labels = vec![app.to_string()];
    // The end of the title after its last " - " or " — ".
    let cut = [" - ", " — "]
        .iter()
        .filter_map(|sep| window.title.rfind(sep).map(|at| at + sep.len()))
        .max();
    if let Some(at) = cut {
        labels.push(window.title[at..].trim().to_string());
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_takeover_is_remembered_for_a_moment() {
        let flags = Flags::default();
        assert!(!flags.just_taken_over());
        flags.take_over();
        assert!(flags.paused.load(Ordering::Relaxed) && flags.just_taken_over());
        // Gone on with since: the hotkey pauses as ever.
        flags.paused.store(false, Ordering::Relaxed);
        assert!(!flags.just_taken_over());
        flags.paused.store(true, Ordering::Relaxed);
        std::thread::sleep(TAKEN_OVER_HOLD);
        assert!(!flags.just_taken_over());
        flags.take_over();
        flags.reset();
        assert!(!flags.just_taken_over());
    }

    #[test]
    fn only_hazlo_or_the_do_hotkey_acts() {
        for text in [
            "abre Spotify",
            "borra el archivo",
            "¿dónde está el historial?",
            "enséñame a exportar",
        ] {
            assert_eq!(task_to_do(text, Mode::Teach), None, "{text}");
        }
        assert_eq!(
            task_to_do("Hazlo: abre Spotify", Mode::Teach).as_deref(),
            Some("abre Spotify")
        );
        assert!(task_to_do("do it, open Spotify", Mode::Teach).is_some());
        assert_eq!(
            task_to_do("abre Spotify", Mode::Do).as_deref(),
            Some("abre Spotify")
        );
    }

    #[test]
    fn the_name_goes_with_a_request_said_in_one_breath() {
        let name = [0.1; 10];
        // "Wayfinder, skip that song": the request had begun when the name was known.
        assert_eq!(in_one_breath(&name, 0, 16_000), name);
        assert_eq!(in_one_breath(&name, 4_800, 16_000), name);
        // "Wayfinder." A pause. "Skip that song."
        assert!(in_one_breath(&name, 16_000, 16_000).is_empty());
        // Shift, or the hotkey: there was no name.
        assert!(in_one_breath(&[], 0, 16_000).is_empty());
    }

    #[test]
    fn a_terminal_is_painted_black_on_a_monitor_unless_allowed() {
        let mut config = Config::default();
        let terminal = window("shell", "alacritty");
        let notes = window("Notes", "mousepad");
        assert_eq!(
            pictured(&config, &terminal, Showing::Whole),
            Showing::Nothing
        );
        assert_eq!(pictured(&config, &notes, Showing::Whole), Showing::Whole);
        assert_eq!(
            painted(terminal.rect, true, Showing::Nothing),
            [(terminal.rect, true)]
        );
        config.capture_terminals = true;
        assert_eq!(pictured(&config, &terminal, Showing::Whole), Showing::Whole);
        assert_eq!(
            pictured(&config, &notes, Showing::Nothing),
            Showing::Nothing
        );
    }

    #[test]
    fn unknown_and_remote_windows_are_private_without_being_listed() {
        let journal = Journal::new(Default::default());
        let plain = window("Notes", "mousepad");
        assert!(!listed_private(&journal, &plain, &[]));
        assert!(listed_private(&journal, &window("Notes", ""), &[]));
        assert!(listed_private(&journal, &plain, &[window("", "")]));
        for viewer in [
            "remmina",
            "virt-viewer",
            "virt-manager",
            "VirtualBoxVM",
            "qemu-system-x86_64",
            "moonlight",
            "sdl-freerdp",
            "wlfreerdp",
            "rdesktop",
            "krdc",
            "vinagre",
            "gnome-connections",
            "org.gnome.Boxes",
            "vmware",
            "vmplayer",
            "anydesk",
            "teamviewer",
            "rustdesk",
            "parsecd",
            "nxplayer.bin",
            "x2goclient",
            "xpra",
            "spicy",
            "looking-glass-client",
            "scrcpy",
            "Xephyr",
            "Xnest",
        ] {
            assert!(
                listed_private(&journal, &window("x", viewer), &[]),
                "{viewer}"
            );
        }
        let mut by_class = window("x", "java");
        by_class.aliases = vec!["org.remmina.Remmina".into()];
        assert!(listed_private(&journal, &plain, &[by_class]));
        // A page about one is not one.
        assert!(!listed_private(
            &journal,
            &window("qemu manual", "brave"),
            &[]
        ));
    }

    #[test]
    fn listed_windows_are_found_by_any_of_their_names() {
        let mut vault = window("Passwords", "electron");
        vault.aliases = vec!["keepassxc".into(), "/opt/bank/app".into()];
        for listed in ["passwords", "KeePassXC", "/opt/bank", "electron"] {
            let config = Config {
                blocked_windows: vec![listed.into()],
                ..Default::default()
            };
            assert!(
                is_named(&vault, &[], &|t, p| config.is_blocked(t, p)),
                "{listed}"
            );
        }
    }

    fn window(title: &str, app: &str) -> ForegroundWindow {
        ForegroundWindow {
            hwnd: 0,
            title: title.into(),
            process: app.into(),
            app: app.into(),
            rect: Rect {
                left: 0,
                top: 0,
                right: 10,
                bottom: 10,
            },
            aliases: Vec::new(),
        }
    }

    #[test]
    fn what_is_said_as_a_task_ends_is_the_next_request() {
        let next = |said: &str| next_request(Some(said.into()));
        assert_eq!(
            next("y ponle la fecha de hoy").as_deref(),
            Some("y ponle la fecha de hoy")
        );
        assert_eq!(next("para"), None);
        assert_eq!(next("sigue"), None);
        assert_eq!(next_request(None), None);
    }

    #[test]
    fn the_log_tells_an_answer_without_its_words() {
        let answered = |place: &str, target: Option<&str>| {
            Outcome::Answered {
                request: "write to Robin".into(),
                language: Language::English,
                reply: "Click the chat with Robin.".into(),
                label: "Robin".into(),
                place: place.into(),
                took: Duration::from_millis(1200),
                from_memory: false,
                correction: true,
                target: target.map(str::to_string),
            }
            .for_log()
        };
        assert_eq!(
            answered(
                "element 3, button \"Robin\"",
                Some("button \"Chat with Robin\"")
            ),
            "a request (14 characters) → button, corrected in 1200 ms: 26 characters"
        );
        assert_eq!(
            answered(WORDS, None),
            "a request (14 characters) → words, corrected in 1200 ms: 26 characters"
        );
        assert_eq!(
            answered(PREFERENCES, None),
            "a request about the preferences"
        );
    }

    #[test]
    fn a_vm_without_its_agent_is_private_in_everything() {
        let journal = Journal::new(crate::config::JournalConfig {
            private: vec!["Bank".into()],
            ..Default::default()
        });
        let config = Config::default();
        let say = strings::for_language(Language::English);
        let seen = |window: &ForegroundWindow| {
            let saw = Cell::new(false);
            note_private(&journal, &saw, window);
            let kept = off_limits(&config, &journal, say, window);
            assert_eq!(kept.is_some(), saw.get(), "one rule for both");
            saw.get()
        };
        assert!(seen(&window("My Bank - Browser", "browser.exe")));
        assert!(!seen(&window("Notes", "notes.exe")));
    }

    #[test]
    fn a_dialog_is_as_blocked_as_the_window_that_owns_it() {
        let listed = |title: &str, _: &str| title.contains("Bank");
        let dialog = window("Save as", "browser.exe");
        let owner = window("My Bank - Browser", "browser.exe");
        assert!(!is_named(&dialog, &[], &listed));
        assert!(is_named(&dialog, std::slice::from_ref(&owner), &listed));
        assert!(is_named(&owner, &[], &listed));
    }

    #[test]
    fn a_window_that_shows_through_never_uncovers_a_hidden_one() {
        let r = Rect {
            left: 0,
            top: 0,
            right: 10,
            bottom: 10,
        };
        assert_eq!(painted(r, true, Showing::Whole), [(r, false)]);
        assert!(painted(r, false, Showing::Whole).is_empty());
        assert_eq!(painted(r, false, Showing::Nothing), [(r, true)]);
    }

    #[test]
    fn a_window_is_called_by_its_app_or_the_end_of_its_title() {
        assert_eq!(
            window_labels(&window("notes.txt - Bloc de notas", "Notepad.exe")),
            vec!["Notepad", "Bloc de notas"]
        );
        assert_eq!(
            window_labels(&window("Inbox — Mail - Google Chrome", "chrome.exe")),
            vec!["chrome", "Google Chrome"]
        );
        assert_eq!(
            window_labels(&window("Calculator", "CalculatorApp.exe")),
            vec!["CalculatorApp"]
        );
    }
}
