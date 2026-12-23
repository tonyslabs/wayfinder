//! One request, from the hotkey to the ring on screen:
//!
//! 1. The window in front is the one the request is about. Blocked windows stop here.
//! 2. Both model servers start loading, while the microphone records the request.
//! 3. The recording ends a moment after the user stops talking (or on the hotkey again).
//! 4. Whisper writes it down and says which language it was.
//! 5. The lessons answer it from memory, or the model finds it; the overlay points at it.
//!
//! A request that starts with "no…" right after an answer is a correction: the previous request
//! is asked again with the correction as a note. The user's next physical click tells whether an
//! answer was right, and that becomes a lesson (see `lessons`).
//!
//! Esc cancels at any point: it sets `Flags::cancel`, which every wait here checks.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use log::{info, warn};

use crate::agent::{self, DoneStep, Ending, Gate, NoGate, Task};
use crate::audio::{self, Recorder, Vad, Voice};
use crate::brain::{Brain, Language};
use crate::cancel::unless_cancelled;
use crate::claude::Claude;
use crate::clock::Stamp;
use crate::config::{Config, ModelChoice, State, VoiceConfig};
use crate::conversation::{self, Conversation, Kind};
use crate::endpoint::Endpoint;
use crate::intent;
use crate::journal::{self, Ended, Entry, Journal};
use crate::lessons::{self, How, Lessons};
use crate::logged;
use crate::media;
use crate::overlay::{Mark, Overlay, Status};
use crate::preferences;
use crate::screen::{self, OffLimits};
use crate::servers::Servers;
use crate::speech;
use crate::strings::{self, Strings};
use crate::teach::{self, Question, Sight};
use crate::uia::{ForegroundWindow, Rect, UiElement};
use crate::wake;
use crate::{capture, tts, uia};

/// How a task came to be done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DoAs {
    /// Asked for with "do it" (its hotkey or "hazlo…").
    Asked,
    /// Heard as a command: shown first, so a misheard one can still be stopped.
    Auto,
    /// "Enséñame cómo…": a lesson, where the user does each click.
    Lesson,
}

/// Silence after speech that ends the request.
const END_SILENCE: Duration = Duration::from_millis(900);
/// With no speech at all for this long, there is no request.
const NO_SPEECH: Duration = Duration::from_secs(6);
/// The longest a spoken reply's caption waits for its voice.
const CAPTION_WAIT: Duration = Duration::from_secs(6);
/// How long a tap asked for may take to open: the listener opens it with the next sound it reads.
const TAP_OPENS: Duration = Duration::from_millis(300);
/// Audio kept before the moment speech was detected, so the first syllable is not cut.
const LEAD_IN_SECONDS: f32 = 0.3;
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
}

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

/// The settings, the model servers, the overlay, the lessons and the journal, kept between
/// requests.
pub struct Assistant {
    config_path: PathBuf,
    pub config: Config,
    pub model: ModelChoice,
    pub servers: Servers,
    /// How the model reads the window; `Screenshot` only for measuring.
    pub sight: Sight,
    /// Keep the journal and learn from clicks: the resident app does, the terminal does not.
    pub resident: bool,
    pub lessons: Lessons,
    pub journal: Journal,
    /// The user's side of "do it"; the terminal has none.
    pub gate: Arc<dyn Gate>,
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
    /// The model was told about an exchange in a private window: its answer may repeat it, so a
    /// voice on this PC says it.
    told_private: bool,
    /// The last few exchanges, so a follow-up is understood (in memory only).
    conversation: Conversation,
    /// What the next task is told besides the request (a player's search already open).
    task_notes: Vec<String>,
    /// Says the answers out loud, on a thread of its own.
    speaker: tts::Speaker,
    /// The Claude client, made on the first request to a Claude model.
    claude: Option<Arc<Claude>>,
    /// The endpoint's client, made on its first request: it remembers what the endpoint refused.
    endpoint: Option<Arc<Endpoint>>,
}

/// The model picked in the tray menu, or the one in its place (see `State::model_index`).
pub fn chosen_model(config: &Config) -> ModelChoice {
    let choices = config.model_choices();
    let state = State::load();
    let model = choices[state.model_index(&choices)].clone();
    if !state.model.is_empty() && state.model != model.name {
        warn!(
            "the model picked, \"{}\", is not in the settings any more: \"{}\" answers",
            state.model, model.name
        );
    }
    model
}

/// What the local model server runs for `model`: the model itself, or, for a Claude model, the
/// local model that answers about private windows.
fn local_for(config: &Config, model: &ModelChoice) -> ModelChoice {
    config.local_model(model).unwrap_or_else(|| model.clone())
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

/// Whether a window is private: it is in that list. This is the one rule for all of it: only a
/// model on this PC sees a private window, only a voice on this PC says anything about it,
/// nothing is learned from it, and the journal leaves its details out.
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

/// Why a window must not be looked at now, if it must not: it is on `blocked_windows`, or it is a
/// private one and the model that would see it is not on this PC.
fn off_limits(
    config: &Config,
    journal: &Journal,
    say: &Strings,
    local: bool,
    window: &ForegroundWindow,
) -> Option<String> {
    if is_named(window, &uia::owners(window), &|t, p| {
        config.is_blocked(t, p)
    }) {
        Some(say.blocked.to_string())
    } else if !local && is_private(journal, window) {
        Some(say.private_on_cloud.to_string())
    } else {
        None
    }
}

impl Assistant {
    pub fn new(config_path: PathBuf, config: Config, overlay: Option<Overlay>) -> Self {
        let model = chosen_model(&config);
        let servers = Servers::new(&config, &local_for(&config, &model));
        let journal = Journal::new(config.journal.clone());
        Self {
            config_path,
            config,
            model,
            servers,
            sight: Sight::Auto,
            resident: false,
            lessons: Lessons::load(),
            journal,
            gate: Arc::new(NoGate),
            wake: None,
            overlay,
            claude: None,
            endpoint: None,
            last: None,
            heard: None,
            saw_private: Cell::new(false),
            told_private: false,
            conversation: Conversation::default(),
            task_notes: Vec::new(),
            speaker: tts::Speaker::new(),
        }
    }

    pub fn overlay(&self) -> Option<&Overlay> {
        self.overlay.as_ref()
    }

    /// Reads the settings, the chosen model and the lessons again, so edits apply without a
    /// restart. A server whose program or arguments changed restarts on the next request.
    pub fn reload(&mut self) -> Result<()> {
        let config = Config::load(&self.config_path)?;
        let model = chosen_model(&config);
        if model != self.model {
            info!("model: {}", model.name);
            if !model.runs_here() {
                // Its VRAM stays free until a private window needs the local model.
                self.servers.llama.stop();
            }
        }
        if model != self.model || config.claude != self.config.claude {
            self.claude = None;
            self.endpoint = None;
        }
        self.servers
            .reconfigure(&config, &local_for(&config, &model));
        self.journal.set_settings(config.journal.clone());
        self.lessons = Lessons::load();
        self.config = config;
        self.model = model;
        Ok(())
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
        self.told_private = false;
    }

    /// The conversation so far, as notes for the model: a cloud model (`local` is false) is not
    /// told about private windows.
    fn earlier(&mut self, local: bool) -> Vec<String> {
        self.told_private = local && self.conversation.has_private();
        self.conversation.notes(!local)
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
            let result = self.start_servers().and_then(|_| {
                let lang = State::load().language(&self.config.ui_language);
                if let Some(command) = preferences::command(request) {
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
            });
            let result = flags.or_cancelled(result);
            self.remember(&result, &app, self.saw_private.get());
            result
        };
        self.finish(result, flags, anchor)
    }

    /// A typed "do it" task about `window`.
    pub fn do_typed(
        &mut self,
        task: &str,
        window: ForegroundWindow,
        flags: &Flags,
    ) -> Result<Outcome> {
        tts::stop();
        let anchor = Some(window.rect);
        let result = if self.blocked(&window) {
            Ok(Outcome::Blocked)
        } else {
            let app = window.app.clone();
            self.begins_in(&window);
            let result = self.start_servers().and_then(|_| {
                let lang = State::load().language(&self.config.ui_language);
                self.do_task(task, lang, window, flags, &|_| {}, DoAs::Asked)
            });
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
            Ok(Outcome::Blocked) => return,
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
            model: self.model.name.clone(),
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
        let anchor = Some(window.rect);
        let ui = strings::interface(&self.config.ui_language);
        phase(Phase::Listening);
        self.show(Status::Listening, ui.listening, anchor);
        self.start_servers()?;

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

        phase(Phase::Thinking);
        self.show(Status::Thinking, &format!("{}…", ui.thinking), anchor);
        if !self.servers.whisper.wait_ready(&flags.cancel)? {
            return Ok(Outcome::Cancelled);
        }
        let lang = State::load().language(&self.config.ui_language);
        let mut heard = self.write_down(self.servers.whisper.base_url(), audio, lang, flags)?;
        // "Wayfinder, where is…": the name is how it was called, not part of the request.
        heard.text = self.without_name(&heard.text, named).to_string();
        let kept = speech::without_repeats(&heard.text);
        if kept != heard.text {
            info!("Whisper repeated itself: the repeated end was cut");
            heard.text = kept;
        }
        info!(
            "heard ({}) in {} ms: {}",
            heard.language,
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
        // "¿Puedes ver mis dos pantallas?" reads like a request ("puedes…") but asks about the
        // screen: it is answered from pictures of every monitor, not done as a task.
        if agent::do_prefix(&text).is_none() && intent::wants_screen(&text) {
            return self.about_screen(&text, lang, window, flags);
        }
        // "Do it": by its hotkey, by starting with "hazlo…" / "do it…", or, unless it was turned
        // off in the menu, by asking for something to be done ("abre el explorador…"); a question
        // is answered by pointing. Just "hazlo" does what was shown last in this window.
        let obey = !State::load().obey_off;
        // "Play Patience by Tame Impala": the player's search opens at once, and the model only
        // has to play the top result instead of finding the search, typing and running it.
        if (obey || mode == Mode::Do)
            && agent::do_prefix(&text).is_none()
            && let Some(search) =
                media::search(&text, &self.config.media.default_app, &window.process)
            && let Some(found) = self.open_search(&search, lang)
        {
            return self.do_task(&text, lang, found, flags, phase, DoAs::Auto);
        }
        let (task, auto) = match (agent::do_prefix(&text), mode) {
            (Some(task), _) => (Some(task), false),
            (None, Mode::Do) => (Some(text.clone()), false),
            (None, Mode::Teach) if obey && intent::is_command(&text) => (Some(text.clone()), true),
            (None, Mode::Teach) => (None, false),
        };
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
            let how = if auto { DoAs::Auto } else { DoAs::Asked };
            return self.do_task(&task, lang, window, flags, phase, how);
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
        // "¿Qué dice el error en el bloc de notas?" while another window is in front. A lesson
        // about another app ("enséñame a exportar en Word") goes to it by itself.
        if !(obey && intent::wants_lesson(&text))
            && let Some(named) = self.named_window(&text, &window)
        {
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
        // Everything else is done for the user ("¿dónde está el historial?" opens it), unless
        // they ask to be taught ("explícame cómo…", "dime dónde…"), a "¿y ese?" follows a
        // pointed answer, or "do what I ask" is off in the menu. The preview before the first
        // step leaves time to stop it with Esc.
        let teach = !obey
            || intent::wants_teaching(&text)
            || (conversation::follows_up(&text) && self.conversation.last_pointed());
        // "Enséñame cómo…", "show me how…": a lesson, across windows, one pointer at a time.
        if obey && intent::wants_teaching(&text) {
            return self.do_task(&text, lang, window, flags, phase, DoAs::Lesson);
        }
        if teach {
            return self.point(&text, lang, window, flags, None);
        }
        self.do_task(&text, lang, window, flags, phase, DoAs::Auto)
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

    /// Opens a player's search for a "play…" request, and turns shuffle on when it was asked
    /// for. The player's window, in front; `None` when it did not open, and the model does it all.
    fn open_search(&mut self, search: &media::Search, lang: Language) -> Option<ForegroundWindow> {
        let found = match media::open_search(search) {
            Ok(Some(window)) => window,
            Ok(None) => {
                info!(
                    "media: {}'s search did not come to the front",
                    search.player.name
                );
                return None;
            }
            Err(e) => {
                // The link it could not open holds what to search for.
                warn!(
                    "media: opening {}'s search: {}",
                    search.player.name,
                    logged::unquoted(&format!("{e:#}"))
                );
                return None;
            }
        };
        if search.shuffle {
            let shuffle = media::Request {
                action: media::Action::Shuffle(Some(true)),
                player: Some(search.player),
                bare: false,
            };
            let say = strings::for_language(lang);
            if let Err(e) = media::run(&shuffle, &self.config.media.default_app, say) {
                warn!("media: shuffle before playing: {e:#}");
            }
        }
        self.task_notes.push(format!(
            "{} is already open on its search for \"{}\": play the result that best matches \
             the request (the top result, usually). Do not search again.",
            search.player.name, search.query
        ));
        Some(found)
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

    /// Waits for the local model when it is the one answering and still loading, showing so.
    /// `None` when cancelled meanwhile; otherwise how long it waited.
    /// Waits for Wayfinder's own model server when `runs_here` (the brain asks it).
    fn wait_for_local(
        &mut self,
        runs_here: bool,
        loading: &str,
        thinking: &str,
        anchor: Option<Rect>,
        flags: &Flags,
    ) -> Result<Option<Duration>> {
        if !runs_here || self.servers.llama.is_ready() {
            return Ok(Some(Duration::ZERO));
        }
        let since = Instant::now();
        self.show(Status::Loading, loading, anchor);
        if !self.servers.llama.wait_ready(&flags.cancel)? {
            return Ok(None);
        }
        self.show(Status::Thinking, thinking, anchor);
        Ok(Some(since.elapsed()))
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
        let private = self.is_private(&window);
        let (brain, local) = self.brain_for(private, flags)?;
        let (config, journal, saw) = (&self.config, &self.journal, &self.saw_private);
        // A browser may have gone to a private page since the request began.
        let blocked = |w: &ForegroundWindow| {
            note_private(journal, saw, w);
            off_limits(config, journal, say, local, w)
        };
        let snapshot = screen::read(&mut window, teach::MAX_ELEMENTS, &blocked)?;
        if snapshot.elements.len() < teach::MIN_ELEMENTS {
            return self.explain(request, lang, window, flags);
        }
        let loading = format!("{}: {request}", say.loading);
        let Some(waited) =
            self.wait_for_local(brain.runs_here(), &loading, &thinking, anchor, flags)?
        else {
            return Ok(Outcome::Cancelled);
        };
        let mut notes = preferences::notes(&preferences::load());
        notes.extend(self.earlier(local));
        let tour = brain.tour(request, lang, &snapshot, &notes);
        self.servers.touch();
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
            took: started.elapsed().saturating_sub(waited),
            from_memory: false,
            correction: false,
        })
    }

    /// Another open window the request names by its app or the end of its title ("in Notepad",
    /// "en el bloc de notas"): never a blocked one.
    fn named_window(&self, text: &str, front: &ForegroundWindow) -> Option<ForegroundWindow> {
        uia::open_windows(SCREEN_LISTED + SCREEN_WINDOWS)
            .into_iter()
            .filter(|w| w.hwnd != front.hwnd && !self.blocked(w))
            .find(|w| intent::names_window(text, &window_labels(w)))
    }

    /// Answers a question about the whole screen ("¿qué tengo abierto?", "summarize my screen")
    /// in words. Each window is read on its own, as for an answer in words (the one in front and
    /// up to three more), and the rest are listed by title. Never a picture of the whole screen,
    /// which would hold whatever is on top too: only the front window's own picture goes. Blocked
    /// windows are left out altogether; for Claude, so are private ones.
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
        let private = self.is_private(&window);
        let (brain, local) = self.brain_for(private, flags)?;
        let mut read = Vec::new();
        let mut listed = Vec::new();
        let mut kept_out = 0;
        let (config, journal, saw) = (&self.config, &self.journal, &self.saw_private);
        let blocked = |w: &ForegroundWindow| {
            note_private(journal, saw, w);
            off_limits(config, journal, say, local, w)
        };
        // A cloud model is shown nothing private.
        let showing = |w: &ForegroundWindow| {
            let showing = self.showing(w, local);
            if local && showing != Showing::Nothing {
                note_private(journal, saw, w);
            }
            showing
        };
        let others = uia::open_windows(SCREEN_LISTED + SCREEN_WINDOWS)
            .into_iter()
            .filter(|w| w.hwnd != window.hwnd);
        for (i, mut w) in std::iter::once(window.clone()).chain(others).enumerate() {
            if i > 0 && showing(&w) == Showing::Nothing {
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
        // Every monitor, with what blocked windows (and private ones, for Claude) show of
        // themselves painted black: every window that shows, dialogs and tool windows too, not
        // only those listed above.
        // Without the list of windows there is no telling what to paint black: no pictures.
        let (pngs, painted_out): (Vec<Vec<u8>>, usize) = match uia::shown_windows() {
            Ok(shown) => {
                let open: Vec<(uia::Rect, bool)> = shown
                    .iter()
                    .flat_map(|w| painted(w.window.rect, w.covers, showing(&w.window)))
                    .collect();
                let pngs = capture::monitors()
                    .into_iter()
                    .filter_map(|m| {
                        capture::monitor_without(m, &open)
                            .and_then(|image| image.fit(self.config.screenshot_max_side).to_png())
                            .map_err(|e| info!("a monitor could not be captured: {e:#}"))
                            .ok()
                    })
                    .collect();
                (pngs, open.iter().filter(|(_, hidden)| *hidden).count())
            }
            Err(e) => {
                info!("the windows could not be listed, so no picture is taken: {e:#}");
                (Vec::new(), 0)
            }
        };
        info!(
            "{} monitor(s) captured, {} window(s) painted out",
            pngs.len(),
            painted_out
        );
        let loading = format!("{}: {request}", say.loading);
        let Some(waited) =
            self.wait_for_local(brain.runs_here(), &loading, &thinking, anchor, flags)?
        else {
            return Ok(Outcome::Cancelled);
        };
        let mut notes = preferences::notes(&preferences::load());
        notes.extend(self.earlier(local));
        let words = brain.answer_about_screen(request, lang, &read, &listed, &pngs, &notes);
        self.servers.touch();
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
            took: started.elapsed().saturating_sub(waited),
            from_memory: false,
            correction: false,
        })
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
        let private = self.is_private(&window);
        let (brain, local) = self.brain_for(private, flags)?;
        let (config, journal, saw) = (&self.config, &self.journal, &self.saw_private);
        // A browser may have gone to a private page since the request began.
        let blocked = |w: &ForegroundWindow| {
            note_private(journal, saw, w);
            off_limits(config, journal, say, local, w)
        };
        let snapshot = screen::read(&mut window, WORDS_ELEMENTS, &blocked)?;
        // Some windows draw nothing a capture can see (they come out black), and a text-only
        // model reads none: the text alone then.
        let side = config.screenshot_max_side;
        let png = match screen::read_picture(&mut window, side, &blocked) {
            Err(e) if e.is::<OffLimits>() => return Err(e),
            Ok(_) if !brain.reads_pictures() => None,
            Ok(png) => Some(png),
            Err(e) => {
                info!(
                    "no picture of the window for the answer: {}",
                    logged::unquoted(&format!("{e:#}"))
                );
                None
            }
        };
        let loading = format!("{}: {request}", say.loading);
        let Some(waited) =
            self.wait_for_local(brain.runs_here(), &loading, &thinking, anchor, flags)?
        else {
            return Ok(Outcome::Cancelled);
        };
        let mut notes = preferences::notes(&preferences::load());
        notes.extend(self.earlier(local));
        let words = brain.answer_in_words(request, lang, &snapshot, png.as_deref(), &notes);
        self.servers.touch();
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
            took: started.elapsed().saturating_sub(waited),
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
        let (auto, teach) = (how == DoAs::Auto, how == DoAs::Lesson);
        let began = Stamp::now();
        let anchor = Some(window.rect);
        let say = strings::for_language(lang);
        self.last = None;
        // What was heard, before anything is done: a misheard command can still be stopped. The
        // first step is planned meanwhile; only acting waits for the end of it (see `agent`).
        let not_before = auto.then(|| {
            phase(Phase::Doing);
            self.show(
                Status::Confirm,
                &format!("{}: «{task}» · {}", say.about_to, say.esc_cancels),
                anchor,
            );
            Instant::now() + AUTO_PREVIEW
        });
        let private = self.is_private(&window);
        let (brain, local) = self.brain_for(private, flags)?;
        if brain.runs_here() && !self.servers.llama.is_ready() {
            self.show(Status::Loading, &format!("{}: {task}", say.loading), anchor);
            if !self.servers.llama.wait_ready(&flags.cancel)? {
                return Ok(Outcome::Cancelled);
            }
        }
        phase(Phase::Doing);
        // A request still shown stays on screen until the first step.
        if !auto {
            self.show(Status::Acting, &format!("{}: {task}", say.doing), anchor);
        }
        let mut notes = Vec::new();
        if self.config.learn {
            for l in self.lessons.paths_for(&window.app, task) {
                notes.push(format!(
                    "Last time, \"{}\" was done in this app with: {}.",
                    l.request,
                    l.path.join(", then ")
                ));
            }
        }
        notes.extend(preferences::notes(&preferences::load()));
        notes.append(&mut self.task_notes);
        if conversation::follows_up(task) {
            notes.extend(self.earlier(local));
        }
        let app = window.app.clone();
        // Shift during the task: heard by Whisper when it is up (it is, for a spoken task).
        let whisper = self
            .servers
            .whisper
            .is_ready()
            .then(|| self.servers.whisper.base_url());
        let hear = || match &whisper {
            Some(url) => self.interjection(flags, url, None),
            None => {
                info!("Shift during the task, but speech recognition is not loaded");
                drop(TapGuard::take(self.wake.as_ref()));
                None
            }
        };
        // Wherever the task goes: once it has been in a private window, what it says may repeat it.
        let looked_at = |w: &ForegroundWindow| note_private(&self.journal, &self.saw_private, w);
        let say_aloud = |spoken: &str, shown: &str, anchor: Option<Rect>| {
            self.show_and_say(Status::Confirm, shown, spoken, anchor, lang)
        };
        // Before a send: the question out loud, shown when the voice begins; then a tone, and
        // the microphone opens for the answer. Asked again once when nothing is heard. The name
        // or Shift cuts the question short: the user answers already, so there is no tone.
        let ask = |question: &str, anchor: Option<Rect>| -> Option<String> {
            let url = whisper.as_ref()?;
            // The short question again is made now, so it is said at once if it is needed.
            self.prepare(say.not_heard_ask_again, lang);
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
                if let Some(answer) = self.interjection(flags, url, opened) {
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
        let ready = |text: &str| self.prepare(text, lang);
        let wake_name = self
            .wake
            .as_ref()
            .and_then(|_| self.config.wake.words.first())
            .map(|w| wake::display_name(w));
        let job = Task {
            request: task,
            lang,
            window,
            max_steps: self.config.max_steps,
            notes,
            think: self.config.do_thinking && !State::load().quick_steps,
            pace: State::load().pace,
            hear: Some(&hear),
            ask: Some(&ask),
            teach,
            say_aloud: Some(&say_aloud),
            looked_at: Some(&looked_at),
            ready: Some(&ready),
            wake_name,
            not_before,
            finish_unchecked: State::load().finish_unchecked,
            screenshot_max_side: self.config.screenshot_max_side,
        };
        // Claude never sees a private window, even one the task opens or comes to.
        let (config, journal) = (&self.config, &self.journal);
        let blocked = |w: &ForegroundWindow| off_limits(config, journal, say, local, w);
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
        self.servers.touch();
        let report = report?;
        let mut ending = report.ending;
        // The terminal cannot wait for the user's own click.
        if !self.resident && ending == Ending::Stopped(say.not_confirmed.into()) {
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
        note_private(&self.journal, &self.saw_private, &window);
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
        let loading = format!("{}: {request}", say.loading);
        self.show(Status::Thinking, &thinking, anchor);
        let started = Instant::now();
        let private = self.is_private(&window);
        let (brain, local) = self.brain_for(private, flags)?;
        // A correction is asked with what the user just said as the request, the first request as
        // context, and the elements they rejected left off the list. (Asked the other way round,
        // the first request's words won and the model pointed at the same thing again.)
        let asked = match &fix {
            Some(f) => f.said.as_str(),
            None => request,
        };
        // A follow-up ("¿y ese?", "the other one") gets the exchanges before it.
        let exchanges = if conversation::follows_up(asked) {
            self.earlier(local)
        } else {
            Vec::new()
        };
        let (config, journal, saw) = (&self.config, &self.journal, &self.saw_private);
        // A browser may have gone to a private page since the request began.
        let blocked = |w: &ForegroundWindow| {
            note_private(journal, saw, w);
            off_limits(config, journal, say, local, w)
        };
        let mut question = Question::new(asked, lang);
        question.blocked = &blocked;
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
            question.notes.push(format!(
                "The user first asked: \"{request}\". You pointed at {}, and the user says that is \
                 wrong (it is not on the list any more).",
                wrong.join(", then ")
            ));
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
        // The model may still be loading: wait for it only if memory does not know the answer.
        let (llama, overlay) = (&mut self.servers.llama, self.overlay.as_ref());
        let mut waited = Duration::ZERO;
        let runs_here = brain.runs_here();
        let mut wait_for_model = || -> Result<bool> {
            if runs_here && !llama.is_ready() {
                let since = Instant::now();
                if let Some(o) = overlay {
                    o.status(Status::Loading, &loading, anchor);
                }
                let ready = llama.wait_ready(&flags.cancel)?;
                waited = since.elapsed();
                if !ready {
                    return Ok(false);
                }
                if let Some(o) = overlay {
                    o.status(Status::Thinking, &thinking, anchor);
                }
            }
            Ok(true)
        };
        let found = teach::find(&brain, &self.config, &question, window, &mut wait_for_model);
        self.servers.touch();
        let Some(found) = found? else {
            return Ok(Outcome::Cancelled);
        };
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
            // Loading the model is not part of how long the answer took.
            took: started.elapsed().saturating_sub(waited),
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

    /// The model that answers about a window: the chosen one, except that a Claude model never
    /// sees a private window, which the local model answers instead. The second value says
    /// whether that is the local model (whose server may still be loading).
    fn brain_for(&mut self, private: bool, flags: &Flags) -> Result<(Brain, bool)> {
        if private {
            self.saw_private.set(true);
        }
        // An endpoint on this PC answers private windows too; one elsewhere does not.
        if self.model.is_endpoint() && !(private && self.model.is_remote()) {
            let endpoint = match &self.endpoint {
                Some(endpoint) => endpoint.clone(),
                None => {
                    let endpoint = Arc::new(Endpoint::new(
                        &self.model,
                        self.config.claude.monthly_limit_usd,
                    )?);
                    self.endpoint = Some(endpoint.clone());
                    endpoint
                }
            };
            return Ok((
                Brain::endpoint(endpoint, &self.config.name).stopped_by(flags.cancel.clone()),
                !self.model.is_remote(),
            ));
        }
        if !self.model.runs_here() {
            if self.model.is_claude() && !private {
                let claude = match &self.claude {
                    // A key saved again with the app open is used from the next request.
                    Some(claude) if !claude.key_changed() => claude.clone(),
                    _ => {
                        let claude = Arc::new(Claude::new(
                            &self.model.claude,
                            self.model.prices(),
                            self.config.claude.monthly_limit_usd,
                        )?);
                        self.claude = Some(claude.clone());
                        claude
                    }
                };
                let brain = Brain::claude(claude, &self.config.name, flags.cancel.clone());
                return Ok((brain, false));
            }
            let say = strings::interface(&self.config.ui_language);
            let Some(local) = self.config.local_model(&self.model) else {
                anyhow::bail!("{}", say.private_needs_local);
            };
            info!(
                "a private window: {} answers it, not {}",
                local.name, self.model.name
            );
            self.config.check_paths(&local)?;
            self.servers.llama.start()?;
        }
        Ok((
            Brain::new(self.servers.llama.base_url(), &self.config.name)
                .stopped_by(flags.cancel.clone()),
            true,
        ))
    }

    /// Uses the model named `name` (the terminal's `--model`) instead of the one in the menu.
    pub fn use_model(&mut self, name: &str) -> Result<()> {
        let wanted = name.to_lowercase();
        let model = self
            .config
            .model_choices()
            .into_iter()
            .find(|m| m.name.to_lowercase().contains(&wanted))
            .with_context(|| format!("no model in the settings is called {name:?}"))?;
        info!("model: {}", model.name);
        self.servers
            .reconfigure(&self.config, &local_for(&self.config, &model));
        self.claude = None;
        self.endpoint = None;
        self.model = model;
        Ok(())
    }

    /// See the function of the same name.
    fn is_private(&self, window: &ForegroundWindow) -> bool {
        is_private(&self.journal, window)
    }

    /// What a picture of the screen may show of a window, `local` being whether a model on this
    /// PC looks at it.
    fn showing(&self, window: &ForegroundWindow, local: bool) -> Showing {
        if self.blocked(window) || (!local && is_listed_private(&self.journal, window)) {
            return Showing::Nothing;
        }
        Showing::Whole
    }

    /// Starts both servers without waiting for them; checks the paths first when they are not
    /// running yet.
    fn start_servers(&mut self) -> Result<()> {
        // A Claude model or an endpoint needs no local model until a private window asks for one.
        let local = self.model.runs_here();
        if (local && !self.servers.llama.is_running()) || !self.servers.whisper.is_running() {
            self.config.check_paths(&self.model)?;
        }
        self.servers.whisper.start()?;
        if local {
            self.servers.llama.start()?;
        }
        if self.speaks()
            && let Some(kokoro) = &mut self.servers.kokoro
            && let Err(e) = kokoro.start()
        {
            warn!("the Kokoro voice did not start: {e:#}");
        }
        self.servers.touch();
        Ok(())
    }

    /// Whether answers are said out loud: on in the settings, and not turned off in the menu.
    fn speaks(&self) -> bool {
        self.config.voice.speak && !State::load().speak_off
    }

    /// The voice to say a reply with, and its settings: a local one for a private window.
    fn voice(&self, lang: Language) -> (VoiceConfig, String) {
        let state = State::load();
        if self.saw_private.get() || self.told_private {
            tts::private_voice_for(lang, &self.config.voice, &state)
        } else {
            tts::voice_for(lang, &self.config.voice, &state)
        }
    }

    /// The Kokoro voice's server, when it runs.
    fn kokoro(&self) -> Option<tts::Kokoro> {
        let server = self.servers.kokoro.as_ref()?;
        Some(tts::Kokoro {
            url: server.base_url(),
            running: server.running()?,
        })
    }

    /// Says a reply out loud, when answers are spoken.
    fn say(&self, text: &str, lang: Language) {
        self.say_with(text, lang, None);
    }

    /// `say`, with something to do the moment the voice begins.
    fn say_with(&self, text: &str, lang: Language, on_start: Option<tts::OnStart>) {
        if !self.speaks() {
            return;
        }
        let (settings, voice) = self.voice(lang);
        self.speaker
            .say(text, lang, &settings, voice, self.kokoro(), on_start);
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
        let say = strings::for_language(lang);
        let caption = move |news: Option<tts::Fallback>| {
            let news = match news {
                None => return remote.status(status, &shown, anchor),
                Some(tts::Fallback::Local) => say.voice_local,
                Some(tts::Fallback::Windows) => say.voice_windows,
                Some(tts::Fallback::Silent) => say.voice_none,
            };
            remote.status(status, &format!("{shown} ({news})"), anchor);
        };
        let on_start = tts::OnStart::new(caption, CAPTION_WAIT);
        self.say_with(spoken, lang, Some(on_start));
    }

    /// Makes the sound of `text` ahead of time, to say it the moment it is needed.
    fn prepare(&self, text: &str, lang: Language) {
        if !self.speaks() {
            return;
        }
        let (settings, voice) = self.voice(lang);
        self.speaker
            .prepare(text, lang, &settings, voice, self.kokoro());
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
                    return Ok(None);
                }
                _ if started.elapsed() > max => break,
                _ => {}
            }
        }
        drop(source); // the microphone is closed from here on (or back to the listener)
        let start = match vad.speech_start() {
            Some(start) => start,
            // Ended by hand before the detector heard speech: let Whisper judge all of it.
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
        let audio = audio::to_16k(&[kept, &recorded[from..]].concat(), rate);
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
    fn interjection(&self, flags: &Flags, whisper: &str, opened: Option<Opened>) -> Option<String> {
        // Nothing is said over the user.
        tts::stop();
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
        let lang = State::load().language(&self.config.ui_language);
        let heard = match self.write_down(whisper.to_string(), audio, lang, flags) {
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

    /// What was said in a recording at 16 kHz, by the Whisper server at `url`; an error as soon as
    /// the request is dropped.
    fn write_down(
        &self,
        url: String,
        audio: Vec<f32>,
        lang: Language,
        flags: &Flags,
    ) -> Result<speech::Heard> {
        let vocabulary = self.config.whisper.vocabulary.clone();
        unless_cancelled(&flags.cancel, move || {
            speech::transcribe(&url, &audio, &vocabulary, lang)
        })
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
            let cloud = off_limits(&config, &journal, say, false, window);
            assert_eq!(cloud.is_some(), saw.get(), "one rule for both");
            assert_eq!(off_limits(&config, &journal, say, true, window), None);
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
