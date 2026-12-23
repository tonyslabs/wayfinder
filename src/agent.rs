//! "Do it": Wayfinder carries out a task in a window, one step at a time.
//!
//! Each step reads the window's accessibility list again, asks the model for the next step
//! (click an element, type into a field, press a key, or say it is done), shows the ring on what it
//! is about to use for a moment, and does it through UI Automation (see `act`).
//!
//! The safety gate is not up to the model:
//!
//! - **The user can take over at any moment.** A physical key, click or mouse movement pauses the
//!   run; the hotkey resumes it and Esc stops it.
//! - **Risky steps are left to the user.** Sending, deleting, paying, closing, accepting… (by the
//!   control's name, in English and Spanish, and the Enter key) are never done by Wayfinder: it
//!   points at the control and waits for the user's own physical click, or key. Anything else the
//!   user does instead stops the run. Input sent by programs cannot confirm.
//! - Shortcuts that close, delete or send (Enter with any modifier, Delete, Alt+F4, Ctrl+W, Ctrl+Q,
//!   Ctrl+D) are risky steps too, and the Windows key is never pressed.
//! - It stays in the app it started in (dialogs of the same app are followed) unless the task opens
//!   another app, which it then follows; it never types into a password field, stops after
//!   `max_steps`, and stops when it repeats itself.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Result;
use log::info;

use crate::act::VK_SHIFT;
use crate::act::{
    self, Key, Shortcut, VK_CONTROL, VK_DELETE, VK_DOWN, VK_LEFT, VK_MENU, VK_NEXT, VK_PRIOR,
    VK_RETURN, VK_RIGHT, VK_SPACE, VK_TAB, VK_UP,
};
use crate::apps;
use crate::brain::{self, Brain, Language, Step};
use crate::config::Pace;
use crate::config::{MOD_ALT, MOD_CONTROL, MOD_SHIFT};
use crate::intent;
use crate::lessons::TYPED_KEYS;
use crate::logged;
use crate::overlay::{Mark, Overlay, Status};
use crate::platform::a11y::FieldTraits;
use crate::platform::input;
use crate::screen::{self, Blocked, OffLimits};
use crate::strings::{self, Strings};
use crate::teach::{MAX_ELEMENTS, MIN_ELEMENTS};
use crate::uia::{ForegroundWindow, Rect, UiElement, UiSnapshot, focus_is_text};
use crate::voice::Flags;

/// A pause longer than this ends the run.
pub(crate) const PAUSE_LIMIT: Duration = Duration::from_secs(300);
/// How long a risky step, or a notice only the user can deal with, waits for them.
pub(crate) const CONFIRM_LIMIT: Duration = Duration::from_secs(300);
/// How long the user's hands have to be still before the task goes on after `wait_user`.
const USER_STILL: Duration = Duration::from_secs(2);
/// How often the window is looked at while the user deals with something.
const WAIT_LOOK: Duration = Duration::from_millis(600);
/// How long, from their "no", the control of a risky step has to go away for the task to go on.
/// Whatever they do meanwhile, it is not longer.
const DROPPED_WITHIN: Duration = Duration::from_secs(6);
/// The most pictures of the whole screen one task sends.
const MAX_OVERVIEWS: usize = 2;
/// The most times one task hands the screen to the user.
const MAX_WAITS: usize = 5;
/// The most steps a run takes, for each call to the model it may make: steps planned together
/// (`then`) are carried out without asking again.
const STEPS_PER_CALL: usize = 4;
/// A click, a key or a drag that changed this share of the window's controls (by kind and name,
/// new or gone) makes the steps planned ahead for it stale: a chat, a page or a dialog opened.
const VIEW_CHANGED: f32 = 0.5;
/// The same step this many times in a row, with nothing changed in the window, means it is stuck.
const SAME_STEP_LIMIT: usize = 4;
/// The same for a step whose effect may not show in what is read of a window (`may_not_show`).
const SAME_UNSEEN_LIMIT: usize = 12;
/// Steps in a row that could not be used (a name not in the list, a control gone) before the
/// task stops.
const MISS_LIMIT: usize = 2;
// Said for the rest of the task, so it names no "last step".
const NO_MADE_UP_ADDRESS: &str = "One step that wrote an address the user did not say was not \
done. Do not make up web addresses: to go to a site, write its name as the request says it into \
the address bar, then choose it among the results. An address or file name the task really needs \
may be written: the user is asked about it.";
/// How long a window that was still changing gets before it is read again.
const GONE_SETTLE: Duration = Duration::from_millis(500);
/// How long an app that was opened has to show its window.
const APP_START: Duration = Duration::from_secs(10);
/// How long a window that just came to the front has to show its controls (Settings and other
/// Store apps draw their window first and fill it a moment later).
const CONTROLS_WAIT: Duration = Duration::from_secs(3);
/// How long a window the task switched to has to come to the front.
const SWITCH_WAIT: Duration = Duration::from_secs(2);
/// How many other open windows the model is told about.
const OTHER_WINDOWS: usize = 20;
/// The longest a window's title is in that list.
const TITLE_CHARS: usize = 60;

/// The user's side of the safety gate (`gate::TaskGate` implements it with a watch on the
/// keyboard and the mouse).
pub trait Gate: Send + Sync {
    /// Watch the user's physical input from now on (it pauses the run), or stop watching. False
    /// when it cannot be watched: then nothing is done.
    fn watch(&self, on: bool) -> bool;
    /// Whether it is still watching.
    fn alive(&self) -> bool;
    /// What the next `confirm` is about: the window its click has to land on, and the modifiers
    /// held with its key.
    fn expect(&self, _window: isize, _modifiers: u32) {}
    /// The moment to read the request is over: a hand that only moved the mouse in it has not
    /// taken over. A click or a key still pauses.
    fn forgive_moves(&self, _flags: &Flags) {}
    /// Waits for the user to do a risky step themselves: a physical click inside `rect`, or the
    /// physical `key`. Anything else they do or Esc is a no; Shift means they want to talk.
    fn confirm(&self, flags: &Flags, rect: Option<Rect>, key: Option<u16>) -> Confirmation;
    /// The user has the screen to themselves (`true`), or the task has it again: meanwhile what
    /// they do neither pauses the task nor answers anything. Esc still cancels.
    fn hand_over(&self, _on: bool) {}
    /// How long their hands have been still since `hand_over(true)`; `None`: not touched since.
    fn still_for(&self) -> Option<Duration> {
        None
    }
}

/// How a risky step left to the user ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirmation {
    /// They did it themselves.
    Done,
    /// They did something else, or pressed Esc.
    No,
    /// They did nothing for five minutes.
    TimedOut,
    /// They tapped or held Shift to say something first.
    Talk,
}

/// No gate: nothing is watched, so no task runs.
pub struct NoGate;

impl Gate for NoGate {
    fn watch(&self, _on: bool) -> bool {
        false
    }
    fn alive(&self) -> bool {
        false
    }
    fn confirm(&self, _flags: &Flags, _rect: Option<Rect>, _key: Option<u16>) -> Confirmation {
        Confirmation::No
    }
}

/// Says a question out loud and returns what the user answered.
/// Asks a question out loud, shown where the anchor is, and returns the answer heard.
pub type Ask<'a> = dyn Fn(&str, Option<Rect>) -> Option<String> + 'a;

pub struct Task<'a> {
    pub request: &'a str,
    pub lang: Language,
    pub window: ForegroundWindow,
    pub max_steps: usize,
    /// What worked before for a similar task.
    pub notes: Vec<String>,
    /// Let the model reason before each step: slower, and far better at keeping track.
    pub think: bool,
    /// How fast the steps go.
    pub pace: Pace,
    /// Listens to the user when they tap Shift during the run ("para", or more to the task).
    pub hear: Option<&'a dyn Fn() -> Option<String>>,
    /// Says a question out loud and returns what the user answered (before a send).
    pub ask: Option<&'a Ask<'a>>,
    /// The user asked to be taught: each click and key is theirs, pointed at and said first.
    pub teach: bool,
    /// Says a sentence out loud (a lesson's instructions).
    pub say_aloud: Option<&'a SayAloud<'a>>,
    /// Told each window the task looks at, with each title it had, before anything read in it is
    /// used: a task may go through a private one.
    pub looked_at: Option<&'a dyn Fn(&ForegroundWindow)>,
    /// The first name, as it is shown, when names are on: a send nobody answered says that the
    /// name and "sí" still send it.
    pub wake_name: Option<String>,
    /// The request is shown until then, so a misheard one can still be cancelled: the first step
    /// is planned meanwhile, and only acting waits for it.
    pub not_before: Option<Instant>,
    /// The model may end its plan with "done" when the result needs no checking: the task then
    /// ends after its last step, without one more call to the model to see that it worked.
    pub finish_unchecked: bool,
    /// The longest side of a screenshot, for a window whose controls cannot be read: its steps
    /// are chosen from a picture of it (see `Brain::step_from_screenshot`).
    pub screenshot_max_side: u32,
    /// Which other windows keep this one from being pictured; it only answers (asking it
    /// changes nothing).
    pub hidden: &'a dyn Fn(&ForegroundWindow) -> bool,
    /// Terminals may be pictured (`capture_terminals`).
    pub capture_terminals: bool,
    /// A picture of every monitor, with what may not be shown painted black: for a step that
    /// has to find where the task's things are.
    pub screens: &'a dyn Fn() -> Result<Vec<Vec<u8>>>,
}

/// Says the first text and shows the second, together, where the anchor is.
pub type SayAloud<'a> = dyn Fn(&str, &str, Option<Rect>) + 'a;

#[derive(Debug, Clone, PartialEq)]
pub enum Ending {
    /// The model says the task is finished; its words.
    Done(String),
    /// It could not go on; why.
    Stopped(String),
    Cancelled,
    /// During a pause the user called Wayfinder and asked for something else: their words, a new
    /// request in place of this one.
    Replaced(String),
}

impl Ending {
    /// How a task ended, for the log. Why it stopped is told when the words are Wayfinder's own;
    /// the model's, and what the user said instead, only by their length (see `logged`).
    pub fn for_log(&self) -> String {
        match self {
            Ending::Done(words) => format!("was done ({})", logged::length(words)),
            Ending::Stopped(why) if strings::is_a_reason(why) => format!("stopped (\"{why}\")"),
            Ending::Stopped(why) => format!("stopped ({})", logged::length(why)),
            Ending::Cancelled => "was cancelled".into(),
            Ending::Replaced(said) => format!("was replaced ({})", logged::length(said)),
        }
    }
}

/// A step that was carried out.
#[derive(Debug, Clone, PartialEq)]
pub struct DoneStep {
    /// As the model reads it back: `click button "Seven"`.
    pub line: String,
    pub action: String,
    pub kind: &'static str,
    pub name: String,
    /// The user did it (a risky step they confirmed by doing it).
    pub by_user: bool,
}

#[derive(Debug)]
pub struct Report {
    pub ending: Ending,
    pub steps: Vec<DoneStep>,
    pub took: Duration,
}

/// Runs a task to its end. `blocked` says why a window must not be touched, if it must not.
pub fn run(
    brain: &Brain,
    task: &Task,
    flags: &Flags,
    gate: &dyn Gate,
    overlay: Option<&Overlay>,
    say: &Strings,
    blocked: Blocked,
) -> Result<Report> {
    let started = Instant::now();
    let mut steps = Vec::new();
    let ending = if !overlay.is_some_and(Overlay::visible) {
        // What is about to be done has to be seen.
        Ok(Ending::Stopped(say.no_overlay.into()))
    } else if gate.watch(true) {
        steps_until_the_end(brain, task, flags, gate, overlay, say, blocked, &mut steps)
    } else {
        Ok(Ending::Stopped(say.cannot_watch.into()))
    };
    gate.watch(false);
    let ending = match ending {
        // Dropped while a step was being planned: what was done so far still counts.
        Err(_) if flags.cancel.load(Ordering::Relaxed) => Ending::Cancelled,
        ending => ending?,
    };
    Ok(Report {
        ending,
        steps,
        took: started.elapsed(),
    })
}

#[allow(clippy::too_many_arguments)]
fn steps_until_the_end(
    brain: &Brain,
    task: &Task,
    flags: &Flags,
    gate: &dyn Gate,
    overlay: Option<&Overlay>,
    say: &Strings,
    blocked: Blocked,
    steps: &mut Vec<DoneStep>,
) -> Result<Ending> {
    let show = |status: Status, text: &str, anchor: Option<Rect>| {
        if let Some(o) = overlay {
            o.status(status, text, anchor);
        }
    };
    // What the caption says once the user has done their part, until the next step.
    let thinking = format!("{}…", say.thinking);
    let mut window = task.window.clone();
    let mut opened: Option<ForegroundWindow> = None;
    // Steps the model planned to follow the last one, in the same window.
    let mut queue: VecDeque<Step> = VecDeque::new();
    // The window the steps in `queue` were planned for, and its controls then (for steps planned
    // for an app being opened, as it first showed).
    let mut planned_on: Option<(isize, Vec<(&'static str, String)>)> = None;
    // The step just done was one that can change the view: a click, a key or a drag.
    let mut may_change_view = false;
    // What the task last typed: the message a send sends.
    let mut last_typed: Option<String> = None;
    // The texts in the window when the model last saw it, by the kind and name of their field.
    let mut seen: Vec<SeenText> = Vec::new();
    // The field the step just before typed into: Enter after typing into a search box searches.
    let mut typed_into: Option<UiElement> = None;
    // The texts Enter was already pressed on, by Wayfinder or the user.
    let mut searched_for: Vec<String> = Vec::new();
    let mut notes = task.notes.clone();
    // Said to the model once, with the next call: what went wrong with the step before.
    let mut retry_note: Option<String> = None;
    // The model asked to see the window, and whether it has in this step.
    let mut wants_picture = false;
    let mut looked = false;
    // The same for the pictures of the whole screen: how many were sent, and whether one could
    // not be taken.
    let mut wants_screens = false;
    let mut overviews = 0;
    let mut no_screens = false;
    let mut waits = 0;
    // Steps in a row that could not be used (a name not in the list, a control gone).
    let mut misses = 0;
    // The model was told once not to write an address of its own.
    let mut reworded = false;
    // What the window showed when the last step was done, until it is read again, and how many
    // steps in a row left it as it was.
    let mut shown_before: Option<View> = None;
    let mut idle = 0;
    if task.teach {
        notes.push(
            "The user asked to be taught: after you point at each control they click it \
             themselves, so choose one step at a time (`then` is []) and write `reply` as an \
             instruction to them, in a few words: what to click or press, and what it is for. \
             Open apps and switch windows yourself."
                .into(),
        );
    }
    // The limit is on calls to the model: steps it planned together do not count against it.
    let most_calls = task.max_steps.max(1);
    let mut calls = 0;
    for n in 1..=most_calls * STEPS_PER_CALL {
        // In a lesson the user's hands are on the mouse by design: that is not taking over.
        if task.teach {
            flags.paused.store(false, Ordering::Relaxed);
        }
        let paused = flags.paused.load(Ordering::Relaxed);
        if !wait_while_paused(flags, &show, say, window.rect) {
            return Ok(if flags.cancel.load(Ordering::Relaxed) {
                Ending::Cancelled
            } else {
                Ending::Stopped(say.pause_too_long.into())
            });
        }
        // Shift: the user has something to say. "Para" ends the run; anything else is added to
        // the task, and the next step is planned with it. The name or the hotkey during a pause:
        // "sigue" goes on, anything else is a new request in place of this one.
        if flags.interject.swap(false, Ordering::Relaxed)
            && let Some(hear) = task.hear
        {
            let fresh = flags.restart.swap(false, Ordering::Relaxed);
            let listening = if fresh {
                say.listening_new
            } else {
                say.listening_more
            };
            show(Status::Listening, listening, Some(window.rect));
            let said = hear();
            if paused || fresh {
                watch_again(flags, gate);
                // The user had the mouse and the keyboard: the steps planned before, and the
                // field typed into, may not be what is there now.
                queue.clear();
                typed_into = None;
            }
            match said {
                Some(said) if intent::is_stop(&said) => {
                    info!("stopped by voice during the task");
                    return Ok(Ending::Stopped(say.stopped_by_voice.into()));
                }
                Some(said) if fresh && intent::is_go_on(&said) => {
                    info!("going on, as the user said");
                }
                Some(said) if fresh => {
                    info!(
                        "a new request in place of the paused task ({} characters)",
                        said.chars().count()
                    );
                    return Ok(Ending::Replaced(said));
                }
                Some(said) => {
                    info!(
                        "the user added to the task ({} characters)",
                        said.chars().count()
                    );
                    show(
                        Status::Acting,
                        &say.added.replace("{what}", &said),
                        Some(window.rect),
                    );
                    notes.push(format!(
                        "While you worked, the user said this. It changes only what it names: \
                         the rest of the original request still stands, and what is already \
                         done stays done (do not do it again). Where the two differ, this goes \
                         first: {said}"
                    ));
                    // Steps planned before it may be what it changes.
                    queue.clear();
                }
                None => show(Status::Acting, say.heard_nothing, Some(window.rect)),
            }
            if flags.cancel.load(Ordering::Relaxed) {
                return Ok(Ending::Cancelled);
            }
        }
        // Nothing of a terminal or of an empty desktop is read: the task goes elsewhere.
        let read = if window.is_terminal() || window.is_desktop() {
            screen::check(&mut window, blocked).map(|()| screen::nothing_in(&window))
        } else {
            screen::read(&mut window, MAX_ELEMENTS, blocked)
        };
        let mut snapshot = match read {
            Ok(snapshot) => snapshot,
            // A tab went to a page that must not be read, by a step or by the user's own hand.
            Err(e) if e.is::<OffLimits>() => return Ok(Ending::Stopped(e.to_string())),
            // The window went away while the task waited (a pause, a long step): it goes on in
            // the one in front, if any.
            Err(e) => {
                let front = window_in_front()
                    .or_else(|| {
                        crate::uia::front_or_desktop()
                            .ok()
                            .filter(|f| !f.is_desktop() || nothing_shown_is_kept_out(blocked))
                    })
                    .filter(|f| f.hwnd != window.hwnd && blocked(f).is_none());
                let Some(front) = front else {
                    info!(
                        "the window cannot be read ({}) and none other is in front",
                        why_for_log(&e)
                    );
                    return Ok(Ending::Stopped(say.window_closed.into()));
                };
                info!(
                    "the window cannot be read ({}); going on in the one in front ({})",
                    why_for_log(&e),
                    front.app
                );
                window = front;
                queue.clear();
                match screen::read(&mut window, MAX_ELEMENTS, blocked) {
                    Err(e) if e.is::<OffLimits>() => return Ok(Ending::Stopped(e.to_string())),
                    read => read?,
                }
            }
        };
        if task.teach {
            without_title_bar(&mut snapshot);
        }
        // Few controls (a game, a canvas, a remote desktop): the step is chosen from a picture
        // of the window, and a click is a spot of it. Without a
        // picture, opening an app, switching windows and keys still work; a step that needs a
        // control ends the task. The model may also ask to see it, when what it needs is not in
        // the list.
        let bare = snapshot.elements.len() < MIN_ELEMENTS;
        let look = std::mem::take(&mut wants_picture);
        let screens = if std::mem::take(&mut wants_screens) {
            // Said on screen: every monitor is about to be sent.
            show(Status::Thinking, say.looking_at_screens, Some(window.rect));
            match (task.screens)() {
                Ok(pictures) => Some(pictures),
                Err(e) => {
                    info!("no picture of the screen: {}", why_for_log(&e));
                    retry_note =
                        Some("The screen could not be pictured: choose from what you have.".into());
                    overviews -= 1;
                    no_screens = true;
                    None
                }
            }
        } else {
            None
        };
        let from_screens = screens.is_some();
        let may_overview = !task.teach && !no_screens && overviews < MAX_OVERVIEWS;
        let picture = if (bare || look)
            && !task.teach
            && queue.is_empty()
            && screens.is_none()
            // With no window there is none to picture.
            && !window.is_desktop()
        {
            let rules = screen::Pictures {
                hidden: task.hidden,
                terminals: task.capture_terminals,
                say: strings::for_language(task.lang),
            };
            let side = task.screenshot_max_side;
            match screen::read_picture(&mut window, side, blocked, &rules) {
                Ok(png) => Some(png),
                Err(e) if e.is::<OffLimits>() => return Ok(Ending::Stopped(e.to_string())),
                Err(e) => {
                    info!(
                        "no picture of the window to choose a step from: {}",
                        why_for_log(&e)
                    );
                    None
                }
            }
        } else {
            None
        };
        if bare {
            info!(
                "the window ({}) shows {} controls: {}",
                window.app,
                snapshot.elements.len(),
                if picture.is_some() {
                    "the step is chosen from a screenshot"
                } else {
                    "only opening, switching and keys can work in it"
                }
            );
        }
        if let Some(looked_at) = task.looked_at {
            looked_at(&window);
        }
        let view = View::of(&snapshot, picture.as_deref());
        if let Some(before) = shown_before.take() {
            idle = if view.same_as(&before) { idle + 1 } else { 0 };
        }
        // A step that changed the window can make the steps planned with it wrong even where
        // their controls are still there: a click opened a chat, and the message meant for it
        // went into the search box planned before. Those are dropped and the model asked again.
        if !queue.is_empty()
            && planned_on
                .as_ref()
                .is_none_or(|(hwnd, _)| *hwnd != window.hwnd)
        {
            planned_on = Some((window.hwnd, controls(&snapshot.elements)));
        } else if may_change_view
            && let (Some(next), Some((_, before))) = (queue.front(), planned_on.as_ref())
            && let Some(why) = stale_plan(before, &snapshot.elements, next)
        {
            info!("the steps planned ahead are dropped: {why}");
            queue.clear();
        }
        let done: Vec<String> = steps.iter().map(|s| s.line.clone()).collect();
        let others = other_windows(&window, blocked);
        let listed: Vec<String> = others
            .iter()
            .map(|w| format!("{} \"{}\"", app_label(&w.app), short(&w.title, TITLE_CHARS)))
            .collect();
        let queued = queue.pop_front();
        let from_queue = queued.is_some();
        let step = match queued {
            Some(step) => step,
            None if calls == most_calls => break,
            None => {
                calls += 1;
                // From the monitors the model is shown no texts of this window.
                if !from_screens {
                    seen = texts(&snapshot);
                }
                let mut said = notes.clone();
                // What it quotes comes from the window.
                said.extend(retry_note.take().map(|n| brain::as_data(&n)));
                let (step, then) = match &picture {
                    _ if screens.is_some() => {
                        let step = brain.step_from_screens(
                            task.request,
                            task.lang,
                            screens.as_deref().unwrap_or_default(),
                            &done,
                            &listed,
                            &said,
                            task.think,
                        )?;
                        (step, Vec::new())
                    }
                    Some(png) => {
                        let step = brain.step_from_screenshot(
                            task.request,
                            task.lang,
                            &window.title,
                            png,
                            &done,
                            &listed,
                            &said,
                            task.think,
                            may_overview,
                        )?;
                        (step, Vec::new())
                    }
                    None => brain.next_step(
                        task.request,
                        task.lang,
                        &snapshot,
                        &done,
                        &listed,
                        &said,
                        task.think,
                        task.finish_unchecked && !task.teach,
                        may_overview,
                    )?,
                };
                // A lesson goes one pointer at a time.
                if !task.teach {
                    if !then.is_empty() {
                        planned_on = Some((window.hwnd, controls(&snapshot.elements)));
                    }
                    queue.extend(then);
                }
                step
            }
        };
        if from_queue {
            info!(
                "step {n} (planned with the one before): {}",
                step_for_log(&step)
            );
        } else {
            info!("step {n}: {}", step_for_log(&step));
        }
        if flags.cancel.load(Ordering::Relaxed) {
            return Ok(Ending::Cancelled);
        }
        if step.action == "look" && !from_screens {
            if looked || picture.is_some() || task.teach {
                return Ok(Ending::Stopped(say.not_seen.into()));
            }
            queue.clear();
            (wants_picture, looked) = (true, true);
            continue;
        }
        looked &= picture.is_some();
        // Past what may be asked for, it is an answer that cannot be used (see `plan`).
        if step.action == "overview" && may_overview && !from_screens {
            queue.clear();
            wants_screens = true;
            overviews += 1;
            continue;
        }
        let planned = match step.point {
            // Checked here too: a model that did not take the schema may answer anything.
            _ if from_screens
                && !matches!(step.action.as_str(), "switch" | "open" | "done" | "stop") =>
            {
                Err(
                    "from the pictures of the monitors only switch, open, done or stop: switch to \
                     the window first"
                        .into(),
                )
            }
            Some(_) if step.action == "click" => plan_spot(&step, &window.rect),
            _ => plan(&step, &snapshot.elements, &others),
        };
        let planned = match planned {
            // Done or stopped needs no hands: taking over or Shift does not hold it up.
            Ok(Planned::Finished(ending)) => {
                if from_queue {
                    info!("finished as planned, without checking the result");
                }
                return Ok(ending);
            }
            Ok(p)
                if act::may_act(&window).is_err()
                    && !matches!(p, Planned::Open { .. } | Planned::Switch { .. }) =>
            {
                Err(
                    "nothing can be done in the window in front: switch to another window or \
                     open an app"
                        .into(),
                )
            }
            // Typing over a text the model has not seen would lose it.
            Ok(p) => match loses_text(&p, &snapshot, &seen) {
                Some(why) => Err(why),
                None => Ok(p),
            },
            Err(why) => Err(why),
        };
        // The request is still on screen: nothing is done before that moment is over.
        if let Some(at) = task.not_before
            && steps.is_empty()
            && Instant::now() < at
        {
            while Instant::now() < at {
                if flags.cancel.load(Ordering::Relaxed) {
                    return Ok(Ending::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            // A hand that moved the mouse while the request was shown is not taking over.
            gate.forgive_moves(flags);
        }
        // While the model thought: they are heard, and the window read again, before acting.
        if interrupted(flags, task.teach, &mut queue) {
            // What was decided from the monitors is dropped: it may be asked for again.
            overviews -= usize::from(from_screens);
            continue;
        }
        // From here a key or a click of the user's stops the step.
        let mut began = input::activity();
        let planned = match planned {
            Ok(p) => p,
            // A step planned ahead no longer fits the window: ask the model again.
            Err(why) if from_queue => {
                info!(
                    "a step planned ahead no longer fits: {}",
                    logged::unquoted(&why)
                );
                queue.clear();
                continue;
            }
            Err(_)
                if bare && !from_screens && picture.is_none() && act::may_act(&window).is_ok() =>
            {
                return Ok(Ending::Stopped(say.no_controls.into()));
            }
            // A name that is not in the list: the model is told, and chooses again.
            Err(why) if misses < MISS_LIMIT => {
                misses += 1;
                // Steps planned after it were chosen with it in mind.
                queue.clear();
                info!("asking the model again: {}", logged::unquoted(&why));
                retry_note = Some(format!(
                    "Your last answer could not be used ({why}). Use only names exactly as the \
                     list shows them, and choose again from the list as it is now."
                ));
                continue;
            }
            Err(why) => {
                info!("no step could be used: {}", logged::unquoted(&why));
                return Ok(Ending::Stopped(say.cannot_choose.into()));
            }
        };
        // Cookies, a sign-in, a captcha: the user's to deal with. Nothing is done for them; the
        // task goes on when what was in the way is gone and their hands are still.
        if let Planned::WaitUser { what, notice } = &planned {
            if waits == MAX_WAITS {
                return Ok(Ending::Stopped(say.stuck.into()));
            }
            if !gate.alive() {
                return Ok(Ending::Stopped(say.cannot_watch.into()));
            }
            waits += 1;
            // Wayfinder's own words: nothing read on a page is said as its own.
            show(
                Status::Confirm,
                &say.wait_user.replace("{what}", what.ask(say)),
                Some(window.rect),
            );
            info!("waiting for the user to deal with something on screen");
            gate.hand_over(true);
            // A click just before the hand-over is taking over, not the hotkey's "done": it stays
            // a pause.
            if flags.paused.load(Ordering::Relaxed) {
                gate.hand_over(false);
                queue.clear();
                continue;
            }
            let waited = wait_for_user(&window, *what, notice.as_ref(), flags, gate, blocked);
            gate.hand_over(false);
            queue.clear();
            typed_into = None;
            shown_before = None;
            match waited {
                Waited::Gone { touched } => {
                    show(Status::Thinking, &thinking, Some(window.rect));
                    steps.push(planned.clone().into_done(touched));
                    // Waiting is not one of the calls the task may make.
                    calls = calls.saturating_sub(1);
                    looked = false;
                }
                Waited::Interrupted => {}
                Waited::TimedOut => {
                    return Ok(Ending::Stopped(say.not_confirmed_in_time.into()));
                }
                Waited::OffLimits(why) => return Ok(Ending::Stopped(why)),
            }
            if flags.cancel.load(Ordering::Relaxed) {
                return Ok(Ending::Cancelled);
            }
            continue;
        }
        // Code and files of the computer are never written as an address.
        // With what "add" writes after, so one written in two steps is seen whole.
        let address = typed_text(&planned).and_then(|text| {
            check_written(
                written_after(&planned, &snapshot.values),
                text,
                task.request,
            )
        });
        if address == Some(Address::Forbidden) {
            return Ok(Ending::Stopped(say.bad_address.into()));
        }
        // A web address the model made up: once a task, it is asked for the name instead. Written
        // again, it waits for the user as before.
        if !task.teach && !reworded && address.is_some() {
            reworded = true;
            info!("an address the request does not hold: asking for another way, without it");
            notes.push(NO_MADE_UP_ADDRESS.into());
            queue.clear();
            continue;
        }
        if keys_for_a_password(&planned, steps) {
            return Ok(Ending::Stopped(act::NO_PASSWORDS.into()));
        }
        if is_stuck(&planned, steps, idle) {
            return Ok(Ending::Stopped(say.stuck.into()));
        }

        let anchor = Some(window.rect);
        let progress = format!("{n}. {}", step.reply);
        if let Some(o) = overlay {
            match &planned {
                Planned::Use { element, .. } => o.point(Mark::Area(element.rect), &element.name),
                Planned::ClickAt { x, y, label, .. } => o.point(Mark::Spot { x: *x, y: *y }, label),
                _ => {}
            }
            // Wayfinder's cursor goes to what is about to be used, so it is seen coming.
            if let Some(r) = planned.target() {
                o.glide(
                    (r.left + r.right) / 2,
                    (r.top + r.bottom) / 2,
                    task.pace.glide(),
                );
            }
        }
        // A drag cannot be left to a click: one that could delete or send is not done at all.
        if let Planned::Drag { from, to } = &planned
            && (is_risky_drag(what_it_does(from)) || is_risky_drag(what_it_does(to)))
        {
            let what = if is_risky_drag(what_it_does(to)) {
                to
            } else {
                from
            };
            info!("risky drag refused: {}", planned.for_log());
            return Ok(Ending::Stopped(
                say.drag_risky.replace("{name}", &what.name),
            ));
        }
        // The field Enter goes to, or the control Space uses: the one the last step typed into
        // by name or, after keystrokes or with nothing typed just before, the one that has the
        // keyboard focus now (a search opened with a shortcut, an address bar).
        let field = match (&planned, &typed_into) {
            (_, Some(f)) => Some(f.clone()),
            (Planned::Press { shortcut, .. }, None)
                if matches!(shortcut.key, VK_RETURN | VK_SPACE) =>
            {
                crate::uia::focused_element(&window, &|w| blocked(w).is_some())
            }
            _ => None,
        };
        let used = key_uses(&planned, field.as_ref(), &snapshot);
        let in_text = || focus_is_text(&window, &|w| blocked(w).is_some());
        // Enter runs a search only in the search box just typed into, with the keyboard still
        // in it. Not knowing is a risk.
        // And what Enter would send is read from the field itself, not from what was typed: an
        // address bar completes on its own, and text can arrive in parts.
        let enter =
            matches!(&planned, Planned::Press { shortcut, .. } if shortcut.key == VK_RETURN);
        let value = enter
            .then(|| crate::uia::focused_value(&window, &|w| blocked(w).is_some()))
            .flatten()
            // More than one line is a document, not a box that goes somewhere.
            .filter(|v| !v.trim_end().contains('\n'));
        let goes_to = value
            .as_deref()
            .and_then(|v| check_address(v, task.request));
        if goes_to == Some(Address::Forbidden) {
            return Ok(Ending::Stopped(say.bad_address.into()));
        }
        // Not read, or an address the user did not say: theirs to press.
        let held = enter
            .then(|| {
                let traits = OnceCell::new();
                let traits = || {
                    *traits.get_or_init(|| {
                        crate::uia::focused_traits(&window, &|w| blocked(w).is_some())
                            .unwrap_or_default()
                    })
                };
                enter_held(
                    &planned,
                    typed_into.as_ref(),
                    value.as_deref(),
                    goes_to.as_ref(),
                    task.request,
                    // A field may be taken for a search box without saying so only for a text
                    // not yet searched, on a window with nothing risky to confirm.
                    value.as_deref().is_some_and(|v| {
                        !searched_for.contains(&apps::plain(v)) && !shows_risk(&snapshot.elements)
                    }),
                    traits,
                    |f| has_the_keyboard(f, &window, blocked),
                )
            })
            .flatten();
        let searched = typed_into
            .clone()
            .filter(|_| enter && held.is_none())
            .zip(value.clone());
        let judged = if enter {
            searched.as_ref().map(|(f, _)| f)
        } else {
            field.as_ref()
        };
        // An Enter that runs a search (`held` says why not) sends nothing.
        let own = risky(&planned, judged, &in_text).filter(|_| searched.is_none());
        let risk = own.or_else(|| match &planned {
            Planned::Press { shortcut, .. }
                if used.is_some() || blind_space(shortcut, field.as_ref(), steps) =>
            {
                Some((None, Some(shortcut.key.0)))
            }
            _ => None,
        });
        // Pasting what was never seen is left to the user, unless they asked for it.
        let risk = risk.or_else(|| pastes(&planned).filter(|_| !asks_to_paste(task.request)));
        // After the user was handed the screen (a sign-in, a banner), a button that signs in or
        // goes on is theirs.
        let risk = risk.or_else(|| {
            (waits > 0)
                .then(|| signs_in(&planned, used, task.request))
                .flatten()
        });
        let send = is_send(&planned) || used.is_some_and(|e| sends(what_it_does(e)));
        if enter && risk.is_some() {
            // The reason only: nothing of what the window shows.
            info!(
                "Enter is left to the user: {}",
                held.unwrap_or("it would use a control")
            );
        }
        // A message or a form to send: it is read back and the user answers by voice. Other
        // risky steps, and a send nobody answered, are left to the user's own click or key.
        let mut said_yes = false;
        // A send asked about by voice that nobody answered: a word after Shift still answers it.
        let mut unanswered_send = false;
        // A click chosen from a screenshot is never done on a word: only by the user's click.
        if !task.teach
            && risk.is_some()
            && may_ask_aloud(send, &planned, goes_to.as_ref())
            && let Some(ask) = task.ask
        {
            let message = last_typed
                .clone()
                .or_else(|| snapshot.values.last().map(|(_, v)| v.clone()));
            let question = send_question(say, &step.reply, message.as_deref());
            // What is sent and to whom stay out of the log.
            info!("asking by voice before a send: {}", planned.for_log());
            let answer = ask(&question, anchor);
            if flags.cancel.load(Ordering::Relaxed) {
                return Ok(Ending::Cancelled);
            }
            match answer.as_deref().map(intent::yes_or_no) {
                Some(Some(true)) => {
                    info!("the user said yes");
                    said_yes = true;
                }
                Some(Some(false)) => {
                    info!("the user said no");
                    return Ok(Ending::Stopped(say.not_sent.into()));
                }
                Some(None) => {
                    info!("the user answered with more to the task");
                    if let Some(said) = answer {
                        notes.push(format!(
                            "Asked whether to send, the user said (it goes before the original \
                             request where they differ): {said}"
                        ));
                    }
                    queue.clear();
                    continue;
                }
                None => {
                    info!("no answer heard: the send is left to the user");
                    unanswered_send = true;
                }
            }
        }
        let lesson = if task.teach {
            lesson_turn(&planned)
        } else {
            None
        };
        let left_to_user = lesson.or(risk.filter(|_| !said_yes));
        // Without the watch on Esc and on the user's clicks nothing more is done.
        if !gate.alive() {
            return Ok(Ending::Stopped(say.cannot_watch.into()));
        }
        // What Wayfinder does itself, once the user has allowed it with a click.
        if left_to_user.is_none() && !task.teach {
            let question = if let Some(Address::Unasked(dest)) = &address {
                let rect = match &planned {
                    Planned::Use { element, .. } => Some(element.rect),
                    _ => crate::uia::focused_element(&window, &|w| blocked(w).is_some())
                        .map(|f| f.rect),
                };
                Some((
                    rect,
                    say.confirm_address.replace("{dest}", &short(dest, 80)),
                ))
            } else if let Planned::Drag { from, .. } = &planned
                && is_file(from)
            {
                Some((
                    Some(from.rect),
                    say.confirm_drag.replace("{name}", &from.name),
                ))
            } else {
                None
            };
            if let Some((rect, question)) = question {
                let Some(rect) = rect.filter(|r| !r.is_empty()) else {
                    return Ok(Ending::Stopped(say.not_confirmed.into()));
                };
                show(Status::Confirm, &question, anchor);
                info!("waiting for the user to allow: {}", planned.for_log());
                gate.expect(window.hwnd, 0);
                match gate.confirm(flags, Some(rect), None) {
                    Confirmation::Done => began = input::activity(),
                    Confirmation::Talk => {
                        queue.clear();
                        continue;
                    }
                    _ if flags.cancel.load(Ordering::Relaxed) => return Ok(Ending::Cancelled),
                    Confirmation::TimedOut => {
                        return Ok(Ending::Stopped(say.not_confirmed_in_time.into()));
                    }
                    Confirmation::No => return Ok(Ending::Stopped(say.not_confirmed.into())),
                }
            }
        }
        let stopped = || {
            flags.cancel.load(Ordering::Relaxed)
                || flags.interject.load(Ordering::Relaxed)
                || (!task.teach && flags.paused.load(Ordering::Relaxed))
        };
        let by_user = if let Some((rect, key)) = left_to_user {
            if lesson.is_some() {
                let turn = match key {
                    Some(_) => say.teach_key.replace("{key}", &step.text),
                    None => say.teach_click.to_string(),
                };
                let instruction = step.reply.trim();
                let shown = format!("{instruction} — {turn}");
                match task.say_aloud {
                    // Shown when the voice begins, so the two come together.
                    Some(say_aloud) => say_aloud(instruction, &shown, anchor),
                    None => show(Status::Confirm, &shown, anchor),
                }
                info!("lesson: left to the user: {}", planned.for_log());
            } else if unanswered_send {
                let waits = match &task.wake_name {
                    Some(name) => say.send_waits.replace("{name}", name),
                    None => say.send_waits_shift.to_string(),
                };
                show(Status::Confirm, &waits, anchor);
                info!("risky step left to the user: {}", planned.for_log());
            } else {
                let what = match (&goes_to, key) {
                    (Some(Address::Unasked(dest)), Some(_)) => {
                        say.confirm_enter.replace("{dest}", &short(dest, 80))
                    }
                    (_, Some(_)) => say.your_turn_key.replace("{key}", &step.text),
                    (_, None) => say.your_turn.to_string(),
                };
                show(Status::Confirm, &format!("{progress} — {what}"), anchor);
                info!("risky step left to the user: {}", planned.for_log());
            }
            gate.expect(window.hwnd, modifiers_of(&planned));
            match gate.confirm(flags, rect, key) {
                Confirmation::Done => {
                    show(Status::Thinking, &thinking, anchor);
                    true
                }
                // Shift after a send question nobody answered: "sí" sends it, "no" stops.
                // Shift, or the name, after a send question nobody answered: "sí" sends it.
                Confirmation::Talk if unanswered_send && task.hear.is_some() => {
                    flags.interject.store(false, Ordering::Relaxed);
                    flags.restart.store(false, Ordering::Relaxed);
                    show(Status::Listening, say.say_yes_or_no, anchor);
                    let said = task.hear.and_then(|hear| hear());
                    match said.as_deref().map(intent::yes_or_no) {
                        Some(Some(true)) => {
                            info!("the user said yes, the second time");
                            show(Status::Acting, &progress, anchor);
                            let spoken_at = input::activity();
                            if let Err(e) = input::during_step(spoken_at, &stopped, || {
                                carry_out(&planned, &window, blocked, None)
                            }) {
                                info!("the step failed: {}", why_for_log(&e));
                                return Ok(Ending::Stopped(format!("{e:#}")));
                            }
                            false
                        }
                        Some(Some(false)) => {
                            info!("the user said no, the second time");
                            return Ok(Ending::Stopped(say.not_sent.into()));
                        }
                        Some(None) => {
                            info!("the user answered with more to the task, the second time");
                            if let Some(said) = said {
                                notes.push(format!(
                                    "Asked whether to send, the user said (it goes before the \
                                     original request where they differ): {said}"
                                ));
                            }
                            queue.clear();
                            continue;
                        }
                        // Not sent: the steps planned after it do not go on without it.
                        None => {
                            queue.clear();
                            continue;
                        }
                    }
                }
                // They want to talk first: hear them, then plan again.
                Confirmation::Talk => {
                    queue.clear();
                    continue;
                }
                _ if flags.cancel.load(Ordering::Relaxed) => return Ok(Ending::Cancelled),
                // In a lesson the user may click elsewhere: the window is read again.
                Confirmation::No if lesson.is_some() => {
                    info!("lesson: the user did something else; reading the window again");
                    show(Status::Thinking, &thinking, anchor);
                    continue;
                }
                Confirmation::TimedOut => {
                    info!("nobody confirmed the risky step");
                    return Ok(Ending::Stopped(say.not_confirmed_in_time.into()));
                }
                Confirmation::No => {
                    // They chose something else (a banner's "Reject"): when that took the
                    // control away, the step is moot and the task goes on. What they did is
                    // never taken for a yes, and the step is not done.
                    if let (Planned::Use { element, .. }, Some(_)) = (&planned, rect)
                        && gate.alive()
                    {
                        show(Status::Thinking, &thinking, anchor);
                        gate.hand_over(true);
                        let gone = control_dropped(&window, element, flags, gate, blocked);
                        gate.hand_over(false);
                        if flags.cancel.load(Ordering::Relaxed) {
                            return Ok(Ending::Cancelled);
                        }
                        if gone {
                            info!("the user chose something else and the control is gone");
                            // Kept for the rest of the task, in Wayfinder's own words.
                            notes.push(DECLINED.into());
                            queue.clear();
                            typed_into = None;
                            continue;
                        }
                    }
                    return Ok(Ending::Stopped(say.not_confirmed.into()));
                }
            }
        } else {
            show(Status::Acting, &progress, anchor);
            if overlay.is_some() && planned.target().is_some() {
                std::thread::sleep(task.pace.glide());
            }
            std::thread::sleep(task.pace.preview());
            if flags.cancel.load(Ordering::Relaxed) {
                return Ok(Ending::Cancelled);
            }
            if interrupted(flags, task.teach, &mut queue) {
                continue;
            }
            if let Planned::Open { app } = &planned {
                match open_app(app, task.request, &window, flags, blocked, say) {
                    Ok((front, the_one)) => {
                        // Steps planned for another window are not done in this one.
                        if !the_one {
                            queue.clear();
                        }
                        opened = Some(front);
                    }
                    Err(why) => {
                        info!("the app did not open: {}", logged::unquoted(&why));
                        return Ok(Ending::Stopped(why));
                    }
                }
            } else if let Planned::Switch { to } = &planned {
                match switch_to(&to.0, blocked, say) {
                    Ok(front) => opened = Some(front),
                    Err(why) => return Ok(Ending::Stopped(why)),
                }
            } else if let Err(e) = input::during_step(began, &stopped, || {
                let searched = searched.as_ref().map(|(f, v)| (f, v.as_str()));
                carry_out(&planned, &window, blocked, searched)
            }) {
                // The user's hands are on it: the task waits for them.
                if e.is::<input::TookOver>() {
                    if flags.cancel.load(Ordering::Relaxed) {
                        return Ok(Ending::Cancelled);
                    }
                    info!("the user took over in the middle of a step: paused");
                    flags.take_over();
                    retry_note = Some(
                        "The user took over while your last step was being done: it may be only \
                         partly done. Look at the window as it is now."
                            .into(),
                    );
                    queue.clear();
                    continue;
                }
                // The window changed between reading it and using it, or the step cannot be
                // done that way: read it again and ask the model for another.
                if misses < MISS_LIMIT
                    && let Some(note) = another_way(&e)
                {
                    misses += 1;
                    info!("{}: reading the window again", why_for_log(&e));
                    retry_note = Some(note);
                    queue.clear();
                    std::thread::sleep(GONE_SETTLE);
                    continue;
                }
                info!("the step failed: {}", why_for_log(&e));
                return Ok(Ending::Stopped(format!("{e:#}")));
            }
            false
        };
        typed_into = match &planned {
            Planned::Use {
                action, element, ..
            } if writes(action) => Some(element.clone()),
            Planned::Keys { .. } => crate::uia::focused_element(&window, &|w| blocked(w).is_some()),
            _ => None,
        };
        match &planned {
            Planned::Use { action, text, .. } if action == "type" => {
                last_typed = Some(text.clone())
            }
            Planned::Use {
                action,
                element,
                text,
            } if action == "add" => last_typed = Some(with_added(&snapshot, element.id, text)),
            Planned::Keys { text } => last_typed = Some(text.clone()),
            _ => {}
        }
        let scrolled = matches!(planned, Planned::Scroll { .. });
        // A window switched to was open already: its controls are there.
        let switched = matches!(planned, Planned::Switch { .. });
        misses = 0;
        may_change_view = matches!(step.action.as_str(), "click" | "press" | "drag");
        // Moving about with Tab or the arrows loads nothing.
        let moves_only = matches!(&planned, Planned::Press { shortcut, .. }
            if matches!(shortcut.key, VK_TAB | VK_LEFT | VK_UP | VK_RIGHT | VK_DOWN)
                && !shortcut.has(VK_CONTROL)
                && !shortcut.has(VK_MENU));
        if enter && let Some(v) = &value {
            searched_for.push(apps::plain(v));
        }
        steps.push(planned.into_done(by_user));
        shown_before = Some(view);
        std::thread::sleep(task.pace.settle());
        // "Scroll down", "baja la lista": one page is the task. (A small model keeps scrolling.)
        if scrolled && is_just_a_scroll(task.request) {
            return Ok(Ending::Done(step.reply.clone()));
        }
        // An app the task opened or a window it switched to: the next steps happen there.
        if let Some(front) = opened.take() {
            looked = false;
            info!("going on in another window ({})", front.app);
            window = screen::current(&front).unwrap_or(front);
            // "Abre Spotify", "ve a la calculadora": being there is the task, no need to ask.
            let app = match steps.last() {
                Some(s) if s.action == "open" => s.name.as_str(),
                _ => "",
            };
            if queue.is_empty() && is_just_going_to(task.request, app, &window) {
                return Ok(Ending::Done(step.reply.clone()));
            }
            if !switched {
                wait_for_controls(&mut window, flags, blocked);
            }
            continue;
        }

        // A dialog of the same app came up: go on in it. Another app is not followed.
        if let Some(front) = screen::front()
            && front.hwnd != window.hwnd
            && front.app.eq_ignore_ascii_case(&window.app)
        {
            if let Some(why) = blocked(&front) {
                return Ok(Ending::Stopped(why));
            }
            info!("following another window of the app ({})", front.app);
            window = front;
        }
        match screen::current(&window) {
            Some(now) => window = now,
            None => return Ok(Ending::Stopped(say.window_closed.into())),
        }
        // A click or a key may load another page: the model is not asked about one half there.
        if may_change_view && !moves_only && queue.is_empty() && !task.teach {
            wait_to_settle(&mut window, flags, blocked);
        }
    }
    Ok(Ending::Stopped(
        say.too_many_steps.replace("{n}", &most_calls.to_string()),
    ))
}

/// How waiting for the user ended.
enum Waited {
    /// What was in the way is gone, or they said so with the hotkey. `touched`: they did
    /// something meanwhile.
    Gone {
        touched: bool,
    },
    /// Esc, something said: the run's own loop sees to it.
    Interrupted,
    TimedOut,
    /// The window came to be one that must not be looked at: why.
    OffLimits(String),
}

/// What a step that was not confirmed leaves said to the model.
const DECLINED: &str = "Earlier you chose a step that needed the user's click, and they did \
something else instead. Wayfinder did not do that step; the user may have: check what the window \
shows, and do not try it again only because it was your plan.";

/// Whether no window on the screen is one that must not be looked at: needed before an empty
/// desktop is worked from.
fn nothing_shown_is_kept_out(blocked: Blocked) -> bool {
    crate::uia::shown_windows().is_ok_and(|all| all.iter().all(|s| blocked(&s.window).is_none()))
}

/// Waits, at most `DROPPED_WITHIN` from now whatever the user does, for the control of a risky
/// step they did not confirm to go away. False, too, when the task's window closed, changed its
/// title or is no longer the one in front: the task never goes on elsewhere.
fn control_dropped(
    window: &ForegroundWindow,
    element: &UiElement,
    flags: &Flags,
    gate: &dyn Gate,
    blocked: Blocked,
) -> bool {
    let until = Instant::now() + DROPPED_WITHIN;
    let in_front = || {
        screen::current(window).is_some_and(|now| now.title == window.title)
            && crate::uia::foreground_window().is_ok_and(|f| f.hwnd == window.hwnd)
    };
    let still = || gate.still_for().is_none_or(|s| s >= USER_STILL);
    let mut gone_before = false;
    while Instant::now() < until {
        std::thread::sleep(WAIT_LOOK);
        if flags.cancel.load(Ordering::Relaxed)
            || flags.paused.load(Ordering::Relaxed)
            || flags.interject.load(Ordering::Relaxed)
            || !gate.alive()
            || !in_front()
        {
            return false;
        }
        if !still() {
            gone_before = false;
            continue;
        }
        let mut now = window.clone();
        let gone = screen::read(&mut now, MAX_ELEMENTS, blocked).is_ok_and(|read| {
            !read
                .elements
                .iter()
                .any(|e| e.kind == element.kind && e.whole_name() == element.whole_name())
        });
        // Looked at again: reading takes a while.
        if gone && gone_before && still() && in_front() {
            return Instant::now() < until;
        }
        gone_before = gone;
    }
    false
}

/// Waits while the user deals with what is on `window`. Nothing is taken for done while their
/// hands are on it. `notice` is a control of it (kind and whole name) that goes away when they
/// are done. Without one, having touched something and then kept still is enough, except for a
/// sign-in or a captcha (a code half typed): those end only when what was named goes, or with
/// the hotkey. Nothing read here is sent anywhere.
fn wait_for_user(
    window: &ForegroundWindow,
    what: Barrier,
    notice: Option<&(&'static str, String)>,
    flags: &Flags,
    gate: &dyn Gate,
    blocked: Blocked,
) -> Waited {
    let since = Instant::now();
    let mut gone_before = false;
    loop {
        std::thread::sleep(WAIT_LOOK);
        if flags.cancel.load(Ordering::Relaxed)
            || flags.interject.load(Ordering::Relaxed)
            || !gate.alive()
        {
            return Waited::Interrupted;
        }
        // The hotkey here says "done, go on".
        if flags.paused.swap(false, Ordering::Relaxed) {
            return Waited::Gone { touched: true };
        }
        if since.elapsed() > CONFIRM_LIMIT {
            return Waited::TimedOut;
        }
        let still = || gate.still_for().is_none_or(|s| s >= USER_STILL);
        if since.elapsed() < USER_STILL || !still() {
            gone_before = false;
            continue;
        }
        let gone = match screen::current(window) {
            // The window went away.
            None => true,
            // On another desktop its controls may read as gone.
            Some(now)
                if !crate::uia::shown_windows()
                    .is_ok_and(|all| all.iter().any(|s| s.window.hwnd == now.hwnd)) =>
            {
                false
            }
            Some(mut now) => match screen::read(&mut now, MAX_ELEMENTS, blocked) {
                Err(e) => match e.downcast_ref::<OffLimits>() {
                    Some(off) => return Waited::OffLimits(off.0.clone()),
                    None => false,
                },
                Ok(read) => match notice {
                    Some((kind, name)) => {
                        !read
                            .elements
                            .iter()
                            .any(|e| e.kind == *kind && e.whole_name() == name)
                            && !(what == Barrier::SignIn
                                && read
                                    .elements
                                    .iter()
                                    .any(|e| act::names_a_password(e.kind, &e.name)))
                    }
                    None => !what.needs_a_sign() && gate.still_for().is_some(),
                },
            },
        };
        // Twice in a row (a page being redrawn shows nothing for a moment), and with their hands
        // still after the look too.
        if !still() {
            gone_before = false;
            continue;
        }
        if gone && gone_before {
            return Waited::Gone {
                touched: gate.still_for().is_some(),
            };
        }
        gone_before = gone;
    }
}

/// What is in the way that only the user deals with. The model picks one, and Wayfinder says
/// it in its own words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Barrier {
    Cookies,
    SignIn,
    Captcha,
    Permission,
    Other,
}

impl Barrier {
    fn named(text: &str) -> Self {
        match text.trim().to_lowercase().as_str() {
            "cookies" => Barrier::Cookies,
            "sign_in" => Barrier::SignIn,
            "captcha" => Barrier::Captcha,
            "permission" => Barrier::Permission,
            _ => Barrier::Other,
        }
    }

    /// Keeping still is not enough to take it for done.
    fn needs_a_sign(self) -> bool {
        matches!(self, Barrier::SignIn | Barrier::Captcha)
    }

    fn ask(self, say: &Strings) -> &'static str {
        match self {
            Barrier::Cookies => say.wait_cookies,
            Barrier::SignIn => say.wait_sign_in,
            Barrier::Captcha => say.wait_captcha,
            Barrier::Permission => say.wait_permission,
            Barrier::Other => say.wait_other,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Barrier::Cookies => "cookie notice",
            Barrier::SignIn => "sign-in",
            Barrier::Captcha => "captcha",
            Barrier::Permission => "permission prompt",
            Barrier::Other => "notice",
        }
    }
}

/// Words of a button that signs in or goes on with it.
const SIGN_IN_WORDS: &[&str] = &[
    "sign in",
    "signin",
    "log in",
    "login",
    "iniciar sesion",
    "inicia sesion",
    "acceder",
    "entrar",
    "siguiente",
    "next",
    "verificar",
    "verify",
    "continue",
    "continuar",
];

/// Whether a step uses a control that signs in, and the task did not ask for that by those
/// words: what then confirms it (as `risky` says it).
fn signs_in(
    planned: &Planned,
    used: Option<&UiElement>,
    request: &str,
) -> Option<(Option<Rect>, Option<u16>)> {
    let request = format!(" {} ", apps::plain(request));
    let signs = |name: &str| {
        let name = format!(" {} ", apps::plain(name));
        SIGN_IN_WORDS.iter().any(|w| {
            let w = format!(" {w} ");
            name.contains(&w) && !request.contains(&w)
        })
    };
    match planned {
        Planned::Use {
            action, element, ..
        } if action == "click" && signs(what_it_does(element)) => Some((Some(element.rect), None)),
        Planned::ClickAt { label, within, .. } if signs(label) => Some((Some(*within), None)),
        Planned::Press { shortcut, .. } if used.is_some_and(|e| signs(what_it_does(e))) => {
            Some((None, Some(shortcut.key.0)))
        }
        _ => None,
    }
}

/// The window in front, unless it is Wayfinder's own (its menu was just used): then the one under
/// it.
pub fn window_in_front() -> Option<ForegroundWindow> {
    let ours = |w: &ForegroundWindow| w.app.to_ascii_lowercase().starts_with("wayfinder");
    crate::uia::foreground_window()
        .ok()
        .filter(|w| !ours(w))
        .or_else(|| crate::uia::open_windows(8).into_iter().find(|w| !ours(w)))
}

/// Waits while the user has taken over. Returns false when the run should end.
fn wait_while_paused(
    flags: &Flags,
    show: &dyn Fn(Status, &str, Option<Rect>),
    say: &Strings,
    rect: Rect,
) -> bool {
    if !flags.paused.load(Ordering::Relaxed) {
        return !flags.cancel.load(Ordering::Relaxed);
    }
    show(Status::Confirm, say.paused, Some(rect));
    let since = Instant::now();
    while flags.paused.load(Ordering::Relaxed) {
        if flags.cancel.load(Ordering::Relaxed) || since.elapsed() > PAUSE_LIMIT {
            return false;
        }
        // The name, the hotkey or Shift: the user talks, and the run goes on to hear them.
        if flags.interject.load(Ordering::Relaxed) {
            flags.paused.store(false, Ordering::Relaxed);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // "Paused" stays on screen as long as the pause, so it is taken off here.
    show(Status::Thinking, &format!("{}…", say.thinking), Some(rect));
    !flags.cancel.load(Ordering::Relaxed)
}

/// What a window shows, to tell whether a step changed anything: its title, its controls and
/// where they are, the texts in its fields and, for a window with too few controls, its picture.
struct View {
    title: String,
    controls: Vec<(&'static str, String, Rect)>,
    texts: Vec<(usize, String)>,
    picture: Option<Vec<u8>>,
}

impl View {
    fn of(snapshot: &UiSnapshot, picture: Option<&[u8]>) -> Self {
        View {
            title: snapshot.window.title.clone(),
            controls: snapshot
                .elements
                .iter()
                .map(|e| (e.kind, e.name.clone(), e.rect))
                .collect(),
            texts: snapshot.values.clone(),
            picture: picture.map(<[u8]>::to_vec),
        }
    }

    fn same_as(&self, other: &View) -> bool {
        // A picture is only taken when the step is chosen from it: with one missing, the rest
        // tells.
        let pictures = match (&self.picture, &other.picture) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        pictures
            && self.title == other.title
            && self.controls == other.controls
            && self.texts == other.texts
    }
}

/// Whether the next step only repeats the last ones without getting anywhere: "+" pressed five
/// times moves the display each time, and a button that does nothing leaves all as it was.
/// `idle` is how many of the last steps, in a row, changed nothing in the window.
fn is_stuck(next: &Planned, steps: &[DoneStep], idle: usize) -> bool {
    let line = next.line();
    let same = steps.iter().rev().take_while(|s| s.line == line).count();
    if may_not_show(next) {
        return same + 1 >= SAME_UNSEEN_LIMIT;
    }
    same.min(idle) + 1 >= SAME_STEP_LIMIT
}

/// Whether a step may do something that cannot be read: the keys that move the caret or the
/// selection.
fn may_not_show(step: &Planned) -> bool {
    matches!(step, Planned::Press { shortcut, .. } if matches!(
        shortcut.key,
        VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT | VK_PRIOR | VK_NEXT | VK_TAB
    ))
}

/// Whether the user took over, or has something to say, before a step was done. The steps
/// planned are then dropped: the one interrupted is already off the queue, so going on with the
/// rest would skip it ("12 × 8" done as "1 × 8"). The model plans again from what was done.
fn interrupted(flags: &Flags, teach: bool, queue: &mut VecDeque<Step>) -> bool {
    let stop =
        (!teach && flags.paused.load(Ordering::Relaxed)) || flags.interject.load(Ordering::Relaxed);
    if stop {
        queue.clear();
    }
    stop
}

/// The run goes on after a pause: the user's input pauses it again from here on, measured from
/// where they left the pointer. A move they made while they talked is not taking over.
fn watch_again(flags: &Flags, gate: &dyn Gate) {
    gate.watch(true);
    flags.paused.store(false, Ordering::Relaxed);
}

/// What the model is told when a step failed and another one may do instead: the control went
/// away while the window was changing, or cannot be used that way. `None`: the task ends there.
fn another_way(e: &anyhow::Error) -> Option<String> {
    if e.downcast_ref::<act::Gone>().is_some() {
        return Some(format!(
            "{e:#} when it was used: the window was still changing. It has been read again; \
             choose from the list as it is now."
        ));
    }
    e.downcast_ref::<act::Refused>()
        .map(|why| format!("Your last step was not done: {why}."))
}

/// Whether keys would go to a password field, by the name of the field the task last used, besides
/// what the field itself says (`act::type_keys`).
fn keys_for_a_password(planned: &Planned, steps: &[DoneStep]) -> bool {
    matches!(planned, Planned::Keys { .. })
        && steps
            .iter()
            .rev()
            .find(|s| matches!(s.action.as_str(), "click" | "type" | "add"))
            .is_some_and(|s| act::names_a_password(s.kind, &s.name))
}

/// Whether a step's action writes in the field it names.
fn writes(action: &str) -> bool {
    matches!(action, "type" | "add")
}

/// The kind and name of a text field, and the text in it.
type SeenText = (&'static str, String, String);

/// The texts in a window's fields.
fn texts(snapshot: &UiSnapshot) -> Vec<SeenText> {
    snapshot
        .values
        .iter()
        .filter_map(|(id, text)| {
            let e = snapshot.element(*id)?;
            Some((e.kind, e.name.clone(), text.clone()))
        })
        .collect()
}

/// Why a step would lose text the model has not seen, if it would: "type" replaces all that a
/// field holds, so that has to be what the model was shown (`seen`), whole. A field may hold
/// more than fits in the prompt, may not say what it holds , or may have been
/// filled since the step was planned (a note opened by the step before). An old search is no
/// loss.
fn loses_text(planned: &Planned, snapshot: &UiSnapshot, seen: &[SeenText]) -> Option<String> {
    let Planned::Use {
        action, element, ..
    } = planned
    else {
        return None;
    };
    if action != "type"
        || !matches!(element.kind, "edit" | "document")
        || is_search_field(element.kind, element.whole_name())
    {
        return None;
    }
    let field = format!("{} \"{}\"", element.kind, element.name);
    if !crate::brain::sees_whole_text(snapshot, element.id) {
        return Some(format!(
            "you do not see all that {field} holds, and \"type\" would lose it: use \"add\" to \
             write at its end or, only if the task asks to replace all of it, click it, press \
             ctrl+a and type with \"keys\""
        ));
    }
    let now = snapshot.values.iter().find(|(id, _)| *id == element.id)?;
    let shown = seen
        .iter()
        .any(|(kind, name, text)| *kind == element.kind && *name == element.name && *text == now.1);
    (!shown).then(|| format!("{field} holds a text that was not there when this was planned"))
}

/// What a field holds once `text` is added at its end, as far as it is known: what a send that
/// follows sends.
fn with_added(snapshot: &UiSnapshot, id: usize, text: &str) -> String {
    if snapshot.unread.contains(&id) {
        return format!("… {text}");
    }
    let before = snapshot.values.iter().find(|(v, _)| *v == id);
    format!("{}{text}", before.map_or("", |(_, t)| t.as_str()))
}

/// A step checked against the list, ready to be done.
#[derive(Debug, Clone, PartialEq)]
enum Planned {
    Use {
        action: String,
        element: UiElement,
        text: String,
    },
    Press {
        key: String,
        shortcut: Shortcut,
    },
    /// Text typed on the keyboard into the window.
    Keys {
        text: String,
    },
    Scroll {
        down: bool,
        element: Option<UiElement>,
    },
    Open {
        app: String,
    },
    Switch {
        to: OpenWindow,
    },
    /// Drag `from` onto `to`, in the same window.
    Drag {
        from: UiElement,
        to: UiElement,
    },
    /// A click on a spot of the screen, chosen from a screenshot of a window whose controls
    /// cannot be read; `label` is what the model says is there. `within` is the window: left to
    /// the user, their own click anywhere in it is theirs to choose (the model's spot is rarely
    /// the control's center), and the next step sees what it did.
    ClickAt {
        x: i32,
        y: i32,
        label: String,
        within: Rect,
    },
    /// The user deals with what is in the way; `what` says what, and `notice` is a control of
    /// it, by kind and whole name.
    WaitUser {
        what: Barrier,
        notice: Option<(&'static str, String)>,
    },
    Finished(Ending),
}

impl Planned {
    /// Where on screen the step acts, when it acts on an element.
    fn target(&self) -> Option<Rect> {
        match self {
            Planned::Use { element, .. } => Some(element.rect),
            Planned::Scroll {
                element: Some(element),
                ..
            } => Some(element.rect),
            Planned::Drag { from, .. } => Some(from.rect),
            Planned::ClickAt { x, y, .. } => Some(Rect {
                left: *x,
                top: *y,
                right: *x,
                bottom: *y,
            }),
            _ => None,
        }
    }
}

/// An open window a task may switch to: the same window as another when their handles are.
#[derive(Debug, Clone)]
struct OpenWindow(ForegroundWindow);

impl PartialEq for OpenWindow {
    fn eq(&self, other: &Self) -> bool {
        self.0.hwnd == other.0.hwnd
    }
}

impl Planned {
    fn line(&self) -> String {
        match self {
            Planned::Use {
                action,
                element,
                text,
            } if action == "type" => {
                format!("type \"{text}\" into {} \"{}\"", element.kind, element.name)
            }
            Planned::Use {
                action,
                element,
                text,
            } if action == "add" => {
                format!(
                    "add \"{text}\" at the end of {} \"{}\"",
                    element.kind, element.name
                )
            }
            Planned::Use { element, .. } => format!("click {} \"{}\"", element.kind, element.name),
            Planned::Press { key, .. } => format!("press {key}"),
            Planned::Keys { text } => format!("type the keys \"{text}\""),
            Planned::Scroll { down, element } => {
                let way = if *down { "down" } else { "up" };
                match element {
                    // A scroll bar's button is only how the list was found: not worth naming.
                    Some(e) if scroll_part(&e.name).is_none() => {
                        format!("scroll {way} in {} \"{}\"", e.kind, e.name)
                    }
                    _ => format!("scroll {way}"),
                }
            }
            Planned::Open { app } => format!("open app \"{app}\""),
            // By its app only: a window's title may say what is in it.
            Planned::Switch { to } => format!("switch to the {} window", app_label(&to.0.app)),
            Planned::Drag { from, to } => format!(
                "drag {} \"{}\" onto {} \"{}\"",
                from.kind, from.name, to.kind, to.name
            ),
            Planned::ClickAt { label, .. } => format!("click \"{label}\" in the screenshot"),
            Planned::WaitUser { what, .. } => format!("waited at a {}", what.label()),
            Planned::Finished(_) => String::new(),
        }
    }

    /// The step for the log: `line` without the names and what is typed (see `logged`).
    fn for_log(&self) -> String {
        match self {
            Planned::Use {
                action,
                element,
                text,
            } if action == "type" => {
                format!("type {} into {}", logged::length(text), element.kind)
            }
            Planned::Use {
                action,
                element,
                text,
            } if action == "add" => format!(
                "add {} at the end of {}",
                logged::length(text),
                element.kind
            ),
            Planned::Use { element, .. } => format!("click {}", element.kind),
            Planned::Press { key, .. } => format!("press {key}"),
            Planned::Keys { text } => format!("type {} on the keyboard", logged::length(text)),
            Planned::Scroll { down, element } => format!(
                "scroll {} in {}",
                if *down { "down" } else { "up" },
                element.as_ref().map_or("the window", |e| e.kind)
            ),
            Planned::Open { .. } => "open an app".into(),
            Planned::Switch { to } => format!("switch to the {} window", app_label(&to.0.app)),
            Planned::Drag { from, to } => format!("drag {} onto {}", from.kind, to.kind),
            Planned::ClickAt { x, y, .. } => format!("click at ({x}, {y}) in the screenshot"),
            Planned::WaitUser { .. } => "wait for the user".into(),
            Planned::Finished(ending) => ending.for_log(),
        }
    }

    fn into_done(self, by_user: bool) -> DoneStep {
        let line = if let Planned::WaitUser { what, .. } = &self {
            // Said as it happened: a notice may go away with nobody touching it.
            match by_user {
                true => format!("waited for the user, who dealt with the {}", what.label()),
                false => format!("the {} went away by itself", what.label()),
            }
        } else if by_user {
            format!("the user did it: {}", self.line())
        } else {
            self.line()
        };
        match self {
            Planned::Use {
                action, element, ..
            } => DoneStep {
                line,
                action,
                kind: element.kind,
                name: element.name,
                by_user,
            },
            Planned::Press { key, .. } => DoneStep {
                line,
                action: "press".into(),
                kind: "key",
                name: key,
                by_user,
            },
            Planned::Keys { text } => DoneStep {
                line,
                action: "keys".into(),
                kind: "keys",
                name: text,
                by_user,
            },
            Planned::Scroll { down, .. } => DoneStep {
                line,
                action: "scroll".into(),
                kind: "page",
                name: if down { "down" } else { "up" }.into(),
                by_user,
            },
            Planned::Open { app } => DoneStep {
                line,
                action: "open".into(),
                kind: "app",
                name: app,
                by_user,
            },
            Planned::Switch { to } => DoneStep {
                line,
                action: "switch".into(),
                kind: "window",
                name: app_label(&to.0.app),
                by_user,
            },
            Planned::Drag { from, .. } => DoneStep {
                line,
                action: "drag".into(),
                kind: from.kind,
                name: from.name,
                by_user,
            },
            Planned::ClickAt { label, .. } => DoneStep {
                line,
                action: "click".into(),
                kind: "spot",
                name: label,
                by_user,
            },
            Planned::WaitUser { what, .. } => DoneStep {
                line,
                action: "wait_user".into(),
                kind: "user",
                name: what.label().into(),
                by_user,
            },
            Planned::Finished(_) => unreachable!("a finished step is never done"),
        }
    }
}

/// The step the model chose, for the log: what it does, and lengths in place of the name of the
/// control, what is typed and what it says (see `logged`).
fn step_for_log(step: &Step) -> String {
    const ACTIONS: &[&str] = &[
        "click",
        "type",
        "add",
        "keys",
        "press",
        "scroll",
        "drag",
        "open",
        "switch",
        "look",
        "done",
        "stop",
        "overview",
        "wait_user",
    ];
    let mut out = match ACTIONS.iter().find(|a| **a == step.action) {
        Some(action) => action.to_string(),
        None => format!("an unknown action ({})", logged::length(&step.action)),
    };
    if step.action == "press" && act::shortcut(&step.text).is_some() {
        out.push_str(&format!(" {}", step.text.trim()));
    } else if !step.text.is_empty() {
        out.push_str(&format!(", text of {}", logged::length(&step.text)));
    }
    if let Some(name) = &step.name {
        out.push_str(&format!(", name of {}", logged::length(name)));
    }
    if let Some([x, y]) = step.point {
        out.push_str(&format!(", at [{x}, {y}]"));
    }
    out
}

/// An error for the log, without the names and texts it quotes.
fn why_for_log(e: &anyhow::Error) -> String {
    logged::unquoted(&format!("{e:#}"))
}

/// Checks the model's step: the element must be on the list, the key must be one of the allowed,
/// the window one of the `others` it was told about.
fn plan(
    step: &Step,
    elements: &[UiElement],
    others: &[ForegroundWindow],
) -> Result<Planned, String> {
    match step.action.as_str() {
        "done" => Ok(Planned::Finished(Ending::Done(step.reply.clone()))),
        // Why it stops is in `text`; `reply` is what it would have said while acting.
        "stop" => Ok(Planned::Finished(Ending::Stopped(
            if step.text.trim().is_empty() {
                step.reply.clone()
            } else {
                step.text.trim().to_string()
            },
        ))),
        "click" | "type" | "add" => {
            // Several elements may share a name: the first interactive one, else the first.
            let element = step
                .name
                .as_deref()
                .and_then(|name| named(elements, name))
                .ok_or_else(|| format!("the model chose an element that is not there: {step:?}"))?;
            if writes(&step.action) && step.text.is_empty() {
                return Err("the model wanted to type nothing".into());
            }
            // A scroll bar's own buttons: scrolled through its list instead, which works where
            // clicking them does not and reads as one step.
            if step.action == "click"
                && let Some(down) = scroll_part(&element.name)
            {
                return Ok(Planned::Scroll {
                    down,
                    element: Some(element.clone()),
                });
            }
            Ok(Planned::Use {
                action: step.action.clone(),
                element: element.clone(),
                text: step.text.clone(),
            })
        }
        "press" => {
            let shortcut = act::shortcut(&step.text)
                .ok_or_else(|| format!("\"{}\" is not a key Wayfinder presses", step.text))?;
            Ok(Planned::Press {
                key: step.text.trim().to_string(),
                shortcut,
            })
        }
        "scroll" => {
            let text = apps::plain(&step.text);
            let up = text
                .split_whitespace()
                .any(|w| matches!(w, "up" | "arriba" | "subir" | "sube"));
            let element = step
                .name
                .as_deref()
                .and_then(|name| named(elements, name))
                .cloned();
            Ok(Planned::Scroll { down: !up, element })
        }
        "switch" => {
            // The window as listed, in `name`; `text` when the model put it there instead.
            let wanted = step
                .name
                .as_deref()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or(&step.text);
            let to = pick_window(wanted, others)
                .ok_or_else(|| format!("there is no open window like \"{wanted}\""))?;
            Ok(Planned::Switch {
                to: OpenWindow(to.clone()),
            })
        }
        "drag" => {
            let from = step
                .name
                .as_deref()
                .and_then(|name| named(elements, name))
                .ok_or_else(|| format!("the model chose an element that is not there: {step:?}"))?;
            let to = named(elements, step.text.trim())
                .or_else(|| {
                    // Not as listed: the one element whose name holds what the model wrote.
                    let wanted = step.text.trim().to_lowercase();
                    let like: Vec<&UiElement> = elements
                        .iter()
                        .filter(|e| !wanted.is_empty() && e.name.to_lowercase().contains(&wanted))
                        .collect();
                    (like.len() == 1).then(|| like[0])
                })
                .ok_or_else(|| format!("there is nothing named \"{}\" to drag onto", step.text))?;
            if from.id == to.id {
                return Err("the model wanted to drag an element onto itself".into());
            }
            Ok(Planned::Drag {
                from: from.clone(),
                to: to.clone(),
            })
        }
        "wait_user" => {
            let notice = step
                .name
                .as_deref()
                .and_then(|name| named(elements, name))
                .map(|e| (e.kind, e.whole_name().to_string()));
            Ok(Planned::WaitUser {
                what: Barrier::named(&step.text),
                notice,
            })
        }
        "keys" => {
            if step.text.is_empty() {
                return Err("the model wanted to type no keys".into());
            }
            // Enter can send: it is its own step, where it is checked.
            if step.text.contains(['\n', '\r']) {
                return Err("keys with Enter in them: Enter is pressed as its own step".into());
            }
            Ok(Planned::Keys {
                text: step.text.clone(),
            })
        }
        "open" => {
            if step.text.trim().is_empty() {
                return Err("the model wanted to open an app without naming it".into());
            }
            Ok(Planned::Open {
                app: step.text.trim().to_string(),
            })
        }
        other => Err(format!("unknown action \"{other}\"")),
    }
}

/// A click the model chose on a screenshot of `window` (`step.point`, in thousandths of it): the
/// spot on screen, and what the model says is there.
fn plan_spot(step: &Step, window: &Rect) -> Result<Planned, String> {
    let [x, y] = step
        .point
        .ok_or_else(|| "the model wanted to click without a spot".to_string())?;
    let label = step.name.as_deref().unwrap_or_default().trim();
    // Whether the click waits for the user is decided by these words: none, no click.
    if label.is_empty() {
        return Err("the model did not say what is at the spot it wanted to click".into());
    }
    let (x, y) = crate::teach::to_screen(window, x.min(1000), y.min(1000));
    Ok(Planned::ClickAt {
        x,
        y,
        label: label.to_string(),
        within: *window,
    })
}

/// The element listed as `name` (see `brain::step_name`): the first interactive one of that name.
/// A model not held to the list's names may copy the whole line, `combobox "Search"`, or
/// the name in quotes: the kind then picks among elements of that name.
fn named<'a>(elements: &'a [UiElement], name: &str) -> Option<&'a UiElement> {
    let of = |wanted: &str| -> Vec<&'a UiElement> {
        elements
            .iter()
            .filter(|e| crate::brain::step_name(e) == wanted)
            .collect()
    };
    let mut all = of(name);
    let mut kind = None;
    if all.is_empty()
        && let Some((k, inner)) = as_listed(name)
    {
        all = of(inner);
        kind = k;
    }
    all.iter()
        .find(|e| kind.is_some_and(|k| e.kind == k))
        .or_else(|| all.iter().find(|e| e.kind != "text"))
        .or(all.first())
        .copied()
}

/// `kind "name"` or `"name"`, as the list shows an element: its kind, if written, and its name.
fn as_listed(text: &str) -> Option<(Option<&str>, &str)> {
    let inner = text.trim().strip_suffix('"')?;
    let at = inner.find('"')?;
    let name = &inner[at + 1..];
    if name.is_empty() {
        return None;
    }
    let kind = inner[..at].trim();
    Some(((!kind.is_empty()).then_some(kind), name))
}

/// The part of a control's name to look for risky words in: all of it, also what the list cuts.
/// In a row of a list the rest of a long name is not what a click does but what the row holds (a
/// mail and its first lines), where "ok" and "si" are everywhere: what is listed is enough there.
fn what_it_does(element: &UiElement) -> &str {
    match element.kind {
        "listitem" | "treeitem" | "row" | "text" => &element.name,
        _ => element.whole_name(),
    }
}

/// Whether a step is left to the user, and what confirms it: a click on the control, or the key.
/// `focus_is_text` says whether the keyboard focus is in a text (`uia::focus_is_text`); it is asked
/// only when that decides.
#[allow(clippy::type_complexity)]
fn risky(
    planned: &Planned,
    typed_into: Option<&UiElement>,
    focus_is_text: &dyn Fn() -> bool,
) -> Option<(Option<Rect>, Option<u16>)> {
    match planned {
        Planned::Use {
            action, element, ..
        } if action == "click" && is_risky_control(element) => Some((Some(element.rect), None)),
        // A click chosen from a screenshot: what it does is told only by the model's own words,
        // so it always waits for the user.
        Planned::ClickAt { within, .. } => Some((Some(*within), None)),
        // Enter in a search box runs the search: nothing is sent. The field is the one typed
        // into by name or, after keystrokes, the one with the focus.
        Planned::Press { shortcut, .. }
            if shortcut.key == VK_RETURN
                && shortcut.modifiers.is_empty()
                && typed_into.is_some_and(|f| {
                    // A combo box that does not say it searches may be a plain drop-down, where
                    // Enter presses the dialog's default button.
                    is_search_field(f.kind, f.whole_name())
                        && (f.kind != "combobox" || is_search_field("edit", f.whole_name()))
                }) =>
        {
            None
        }
        // Delete in a text box or a document deletes text, which Ctrl+Z brings back.
        Planned::Press { shortcut, .. }
            if is_risky_shortcut(shortcut) && !(shortcut.key == VK_DELETE && focus_is_text()) =>
        {
            Some((None, Some(shortcut.key.0)))
        }
        _ => None,
    }
}

/// The controls of a window by kind and name: what steps planned ahead were chosen from.
fn controls(elements: &[UiElement]) -> Vec<(&'static str, String)> {
    elements.iter().map(|e| (e.kind, e.name.clone())).collect()
}

/// A control text is typed into.
fn is_text_field(kind: &str) -> bool {
    matches!(kind, "edit" | "document" | "combobox")
}

/// The share of the controls, of then and now together, that are not in both.
fn changed_share(before: &[(&'static str, String)], now: &[UiElement]) -> f32 {
    let mut left: HashMap<(&str, &str), usize> = HashMap::new();
    for (kind, name) in before {
        *left.entry((kind, name.as_str())).or_default() += 1;
    }
    let mut same = 0;
    for e in now {
        if let Some(count) = left.get_mut(&(e.kind, e.name.as_str()))
            && *count > 0
        {
            *count -= 1;
            same += 1;
        }
    }
    let all = before.len() + now.len() - same;
    if all == 0 {
        0.0
    } else {
        1.0 - same as f32 / all as f32
    }
}

/// Why the steps planned ahead no longer fit a window a step changed, if they do not: much of it
/// is new or gone (a chat, a page or a dialog opened), or a field came up while the next step
/// types: the new one may be the field meant, as a chat's message box is, though the one the
/// step names is still there.
fn stale_plan(before: &[(&'static str, String)], now: &[UiElement], next: &Step) -> Option<String> {
    let changed = changed_share(before, now);
    if changed > VIEW_CHANGED {
        return Some(format!("{:.0} % of the window changed", changed * 100.0));
    }
    if matches!(next.action.as_str(), "type" | "add" | "keys") {
        let had: HashSet<(&str, &str)> = before.iter().map(|(k, n)| (*k, n.as_str())).collect();
        if now
            .iter()
            .any(|e| is_text_field(e.kind) && !had.contains(&(e.kind, e.name.as_str())))
        {
            return Some("a new field came up before a step that types".into());
        }
    }
    None
}

// What a field one writes to people holds.
const MESSAGE: &[&str] = &[
    "message",
    "mensaje",
    "comment",
    "comentario",
    "reply",
    "responder",
    "respuesta",
];
// What a search goes through, when the name starts with it ("Search messages"), or else
// whom one writes to.
const PEOPLE: &[&str] = &[
    "messages",
    "mensajes",
    "comments",
    "comentarios",
    "replies",
    "respuestas",
    "chat",
    "group",
    "grupo",
    "channel",
    "canal",
];

/// A search box: a combo box (a search with suggestions), or a field whose name says it searches,
/// which browsers' address bars do ("Address and search bar", "Search or enter address"). A
/// music app's search often asks what to play instead. "Address" alone is not enough: a form's
/// "Billing address" is submitted by Enter.
///
/// A chat's message box is named after who reads it, and that can be anything: "Message
/// #job-search" is no search, nor is "Type to group Find Friends". Enter there sends, so only
/// whole words count, and never in a name that says a message goes in the field.
pub(crate) fn is_search_field(kind: &str, name: &str) -> bool {
    const SEARCH: &[&str] = &[
        "search", "busca", "buscar", "buscador", "busqueda", "find", "filter", "filtra", "filtrar",
        "filtro",
    ];
    const PLAY: &[&str] = &[
        "want to play",
        "want to listen",
        "quieres reproducir",
        "quieres escuchar",
    ];
    let name = apps::plain(name);
    let words: Vec<&str> = name.split_whitespace().collect();
    let has = |list: &[&str]| words.iter().any(|w| list.contains(w));
    if has(MESSAGE) {
        return false;
    }
    let searches = has(SEARCH) || PLAY.iter().any(|p| name.contains(p));
    let searches_first = words.first().is_some_and(|w| SEARCH.contains(w));
    kind == "combobox" || (searches && (searches_first || !has(PEOPLE)))
}

/// In a lesson, a step the user does: a click (on the control pointed at) or a key.
fn lesson_turn(planned: &Planned) -> Option<(Option<Rect>, Option<u16>)> {
    match planned {
        Planned::Use {
            action, element, ..
        } if action == "click" => Some((Some(element.rect), None)),
        Planned::Press { shortcut, .. } => Some((None, Some(shortcut.key.0))),
        _ => None,
    }
}

/// Title-bar controls (the system menu, minimize, maximize, close): never what a lesson is about.
const TITLE_BAR: &[&str] = &[
    "system",
    "sistema",
    "minimize",
    "maximize",
    "restore",
    "close",
    "minimizar",
    "maximizar",
    "restaurar",
    "cerrar",
];

/// Leaves the window's title-bar controls out of a lesson's list.
fn without_title_bar(snapshot: &mut UiSnapshot) {
    let top = snapshot.window.rect.top;
    let before = snapshot.elements.len();
    snapshot.elements.retain(|e| !is_title_bar_control(e, top));
    let left_out = before - snapshot.elements.len();
    if left_out > 0 {
        info!("lesson: {left_out} title-bar control(s) left out");
    }
}

fn is_title_bar_control(e: &UiElement, window_top: i32) -> bool {
    let in_bar = e.rect.bottom <= window_top + 48 && e.rect.height() <= 40;
    in_bar
        && apps::plain(&e.name)
            .split_whitespace()
            .any(|w| TITLE_BAR.contains(&w))
}

/// Whether Space would use a control nobody knows: the focus is not known, and a key
/// pressed just before (Tab, an arrow) may have left it on any button.
fn blind_space(shortcut: &Shortcut, typed_into: Option<&UiElement>, steps: &[DoneStep]) -> bool {
    shortcut.key == VK_SPACE
        && typed_into.is_none()
        && steps.last().is_some_and(|s| s.action == "press")
}

/// Whether a risky step sends something: a Send / Enviar button, or Enter.
fn is_send(planned: &Planned) -> bool {
    match planned {
        Planned::Use {
            action, element, ..
        } if action == "click" => sends(what_it_does(element)),
        Planned::ClickAt { label, .. } => sends(label),
        Planned::Press { shortcut, .. } => shortcut.key == VK_RETURN,
        _ => false,
    }
}

/// Whether a control's name says it sends.
fn sends(name: &str) -> bool {
    const SEND: &[&str] = &[
        "send",
        "enviar",
        "envia",
        "mandar",
        "manda",
        "reply",
        "responder",
        "post",
        "publicar",
        "submit",
    ];
    apps::plain(name)
        .split_whitespace()
        .any(|w| SEND.contains(&w))
}

/// The question read back before a send: what is done (the model's words, which say who it goes
/// to) and the message, once (not again when those words already hold it).
fn send_question(say: &Strings, what: &str, message: Option<&str>) -> String {
    let what = what.trim().trim_end_matches(['.', '…', ' ']);
    match message.map(str::trim).filter(|m| !m.is_empty()) {
        Some(m) if !apps::plain(what).contains(&apps::plain(m)) => say
            .send_question
            .replace("{what}", what)
            .replace("{message}", &short(m, 300)),
        _ => say.send_question_bare.replace("{what}", what),
    }
}

/// Shortcuts that send, delete or close: Enter (alone it sends a form or a message, with Ctrl it
/// sends a mail), Delete, Alt+F4 and Ctrl+F4, Alt+S (sends in some mail apps), and Ctrl+W, Ctrl+Q,
/// Ctrl+D (close a tab, quit, delete a file in File Explorer).
pub fn is_risky_shortcut(shortcut: &Shortcut) -> bool {
    let letter = |c: u8| shortcut.key == Key(u16::from(c));
    let (ctrl, alt) = (shortcut.has(VK_CONTROL), shortcut.has(VK_MENU));
    shortcut.key == VK_RETURN
        || shortcut.key == VK_DELETE
        // Ctrl+Alt is the desktop's own: window manager bindings run commands.
        || (ctrl && alt)
        || ((alt || ctrl) && shortcut.key == Key(0x73))
        || (alt && letter(b'S'))
        // In a terminal Ctrl+J, Ctrl+M and Ctrl+O run the line, as Enter does.
        || (ctrl && b"WQDJMO".iter().any(|&c| letter(c)))
}

/// The control a key uses in place of a click, when that is a risky one: Space the one with the
/// keyboard focus, Alt and a letter the one with that letter underlined. Windows does not say
/// which one that is, so any risky button with the letter in its name counts. Where there is a
/// menu bar or a ribbon the letter opens a menu instead, except Alt+S, which sends in mail apps.
fn key_uses<'a>(
    planned: &Planned,
    focused: Option<&'a UiElement>,
    snapshot: &'a UiSnapshot,
) -> Option<&'a UiElement> {
    let Planned::Press { shortcut, .. } = planned else {
        return None;
    };
    let button = |e: &UiElement| matches!(e.kind, "button" | "splitbutton" | "link" | "menuitem");
    if shortcut.key == VK_SPACE {
        // Space also ticks a box.
        return focused.filter(|e| {
            (button(e) || matches!(e.kind, "checkbox" | "radiobutton")) && is_risky_control(e)
        });
    }
    let letter = u8::try_from(shortcut.key.0)
        .ok()
        .filter(u8::is_ascii_uppercase)
        .map(char::from)?;
    if shortcut.modifiers != [VK_MENU] {
        return None;
    }
    let menus = snapshot
        .elements
        .iter()
        .any(|e| matches!(e.kind, "menubar" | "menuitem" | "tab"));
    let mut found = snapshot.elements.iter().filter(|e| {
        let name = what_it_does(e);
        button(e)
            && is_risky_name(name)
            && !is_title_bar_control(e, snapshot.window.rect.top)
            && apps::plain(name).to_uppercase().contains(letter)
            && (!menus || (letter == 'S' && sends(name)))
    });
    // Only a send is confirmed by voice, so with two that fit, the other one goes first.
    found
        .clone()
        .find(|e| !sends(what_it_does(e)))
        .or_else(|| found.next())
}

/// Starts the app the task asked for and returns its window once it is in front. An app that is
/// already open is switched to instead, unless the request asks for a new one.
///
/// Windows keeps a program in the background from taking the front: after the hotkey Wayfinder
/// has the user's last key and its app comes forward, after the wake word it has nothing and the
/// app opens behind. So the new window is looked for and brought forward the way a switch does
/// it, and both ways of asking behave the same.
fn open_app(
    app: &str,
    request: &str,
    from: &ForegroundWindow,
    flags: &Flags,
    blocked: Blocked,
    say: &Strings,
) -> Result<(ForegroundWindow, bool), String> {
    let found = apps::find(app)
        .map_err(|e| format!("{e:#}"))?
        .ok_or_else(|| say.app_not_found.replace("{app}", app))?;
    // "Shut Down", "Log Out", an uninstaller: some desktops list them as apps.
    if is_risky_name(&found.name) {
        return Err(say.app_risky.replace("{app}", &found.name));
    }
    // Those of other desktops too: the app is not started twice.
    let open_now = crate::uia::switchable_windows(64);
    if !asks_for_a_new_one(request) {
        if is_window_of(&found.name, from) {
            info!("\"{}\" is already in front", found.name);
            return Ok((from.clone(), true));
        }
        if let Some(open) = open_now.iter().find(|w| is_window_of(&found.name, w)) {
            info!("\"{}\" is already open: switching to it", found.name);
            match switch_to(open, blocked, say) {
                Ok(window) => return Ok((window, true)),
                // Hidden where going to it does not bring it: started, as if it were closed.
                Err(why) if blocked(open).is_none() => {
                    info!("it did not come to the front: {}", logged::unquoted(&why));
                }
                Err(why) => return Err(why),
            }
        }
    }
    let before: Vec<isize> = open_now.iter().map(|w| w.hwnd).collect();
    found.start().map_err(|e| format!("{e:#}"))?;
    info!("opened \"{}\"", found.name);
    let since = Instant::now();
    let mut brought: Option<isize> = None;
    while since.elapsed() < APP_START {
        // Cancelled: the next step sees it and ends the run.
        if flags.cancel.load(Ordering::Relaxed) {
            return Ok((from.clone(), false));
        }
        // Another window that was already there is not the app: it is waited past. A new one
        // under another name may be it, but nothing planned is done in it.
        if let Ok(front) = crate::uia::foreground_window()
            && front.hwnd != from.hwnd
        {
            let the_one = is_window_of(&found.name, &front);
            if adopts(the_one, front.hwnd, &before) {
                return match blocked(&front) {
                    Some(why) => Err(why),
                    None => Ok((front, the_one)),
                };
            }
        }
        // Still behind: find the window it opened and bring it forward (once each).
        if let Some(new) = new_window_of(&found.name, &before)
            && brought != Some(new.hwnd)
        {
            brought = Some(new.hwnd);
            let in_front = act::bring_to_front(new.hwnd);
            info!(
                "\"{}\" opened behind; brought to the front: {in_front}",
                found.name
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(say.app_not_front.replace("{app}", &found.name))
}

/// Whether a request only asks to get to the place just reached ("abre Spotify", "ve a la
/// calculadora", "abre la configuración de Bluetooth"): being there is the whole task. What it
/// names has to be that app, that window or that Settings page and nothing more: "abre el chat
/// de Ana" opens the chat app first, and goes on. `opened` is the app the step opened, by the
/// name the model gave it, or empty when it switched to `window`.
fn is_just_going_to(request: &str, opened: &str, window: &ForegroundWindow) -> bool {
    let plain = apps::plain(request);
    let words: Vec<&str> = plain.split_whitespace().collect();
    let mut place = match words.as_slice() {
        [go, to, rest @ ..]
            if matches!(
                *go,
                "go" | "switch" | "ve" | "vete" | "cambia" | "cambiate" | "pasa"
            ) && matches!(*to, "to" | "a" | "al") =>
        {
            rest
        }
        [open, rest @ ..]
            if matches!(
                *open,
                "open" | "abre" | "abreme" | "abrir" | "launch" | "start" | "inicia" | "ejecuta"
            ) =>
        {
            rest
        }
        _ => return false,
    };
    // "Ve a la ventana del bloc de notas", "open the Notepad window, please".
    while let [
        "ventana" | "programa" | "de" | "del" | "mi" | "mis" | "my" | "los" | "las",
        rest @ ..,
    ] = place
    {
        place = rest;
    }
    while let [
        rest @ ..,
        "window" | "program" | "please" | "now" | "por" | "favor" | "ahora",
    ] = place
    {
        place = rest;
    }
    if place.is_empty() {
        return false;
    }
    let place = place.join(" ");
    // Settings opens on the page the request names (`open_app`).
    if apps::is_settings(opened) {
        return apps::is_settings_place(&place);
    }
    // The part of a title that says what is open: a folder, a document, a contact.
    let title = [" – ", " — ", " | "]
        .iter()
        .fold(window.title.clone(), |t, dash| t.replace(dash, " - "));
    let shown = title.split(" - ").any(|part| apps::plain(part) == place);
    apps::plain(opened) == place
        || shown
        || apps::names_of(&place)
            .iter()
            .any(|name| is_window_of(name, window))
}

/// Whether a request asks for another window of an app rather than the one already open.
fn asks_for_a_new_one(request: &str) -> bool {
    apps::plain(request).split_whitespace().any(|w| {
        matches!(
            w,
            "new" | "another" | "nueva" | "nuevo" | "otra" | "otro" | "aparte"
        )
    })
}

/// Whether `window` is one of the app the Start menu calls `name`: its title is the name, or ends
/// with it the way windows put their app last ("Untitled - Notepad"), or its program is named
/// after it (`CalculatorApp.exe` for Calculator).
fn is_window_of(name: &str, window: &ForegroundWindow) -> bool {
    let name = apps::plain(name);
    if name.is_empty() {
        return false;
    }
    let title = apps::plain(&window.title);
    let program = apps::plain(&app_label(&window.app));
    title == name
        || title.ends_with(&format!(" {name}"))
        || program.starts_with(&name.replace(' ', ""))
}

/// The window an app opened since `before` was listed: one of the app's own, else the only new
/// one.
pub(crate) fn new_window_of(name: &str, before: &[isize]) -> Option<ForegroundWindow> {
    let new: Vec<ForegroundWindow> = crate::uia::open_windows(64)
        .into_iter()
        .filter(|w| !before.contains(&w.hwnd))
        .collect();
    if let Some(own) = new.iter().find(|w| is_window_of(name, w)) {
        return Some(own.clone());
    }
    (new.len() == 1).then(|| new[0].clone())
}

/// Waits until a window that just came to the front shows its controls: at least a few, and the
/// same number twice in a row, or `CONTROLS_WAIT` at most.
fn wait_for_controls(window: &mut ForegroundWindow, flags: &Flags, blocked: Blocked) {
    let since = Instant::now();
    let mut last = usize::MAX;
    while since.elapsed() < CONTROLS_WAIT && !flags.cancel.load(Ordering::Relaxed) {
        let count = match screen::read(window, MAX_ELEMENTS, blocked) {
            Ok(read) => read.elements.len(),
            // The run stops on it when it comes to read the window.
            Err(e) if e.is::<OffLimits>() => return,
            Err(_) => 0,
        };
        if count > MIN_ELEMENTS && count == last {
            if since.elapsed() > Duration::from_millis(400) {
                info!("its controls showed in {} ms", since.elapsed().as_millis());
            }
            return;
        }
        last = count;
        std::thread::sleep(Duration::from_millis(200));
    }
    info!(
        "the window ({}) still shows {} controls after {} ms",
        window.app,
        last,
        since.elapsed().as_millis()
    );
}

/// How often a window is looked at, and for how long at most, while it settles after a click.
const SETTLE_LOOK: Duration = Duration::from_millis(400);
const SETTLE_WAIT: Duration = Duration::from_secs(5);
/// The share of controls that may still change in a settled window: a clock, a counter.
const SETTLED: f32 = 0.1;

/// Waits until a window shows the same title and nearly the same controls twice in a row, or
/// `SETTLE_WAIT`. The user taking over or speaking ends the wait.
fn wait_to_settle(window: &mut ForegroundWindow, flags: &Flags, blocked: Blocked) {
    let since = Instant::now();
    let mut last: Option<(String, Vec<(&'static str, String)>)> = None;
    while since.elapsed() < SETTLE_WAIT
        && !flags.cancel.load(Ordering::Relaxed)
        && !flags.paused.load(Ordering::Relaxed)
        && !flags.interject.load(Ordering::Relaxed)
    {
        if let Some(now) = screen::current(window) {
            *window = now;
        }
        // What cannot be read is told of by the step that reads it next.
        let Ok(read) = screen::read(window, MAX_ELEMENTS, blocked) else {
            return;
        };
        if last.as_ref().is_some_and(|(title, before)| {
            *title == window.title && changed_share(before, &read.elements) <= SETTLED
        }) {
            return;
        }
        last = Some((window.title.clone(), controls(&read.elements)));
        std::thread::sleep(SETTLE_LOOK);
    }
}

/// Words a task that only asks to scroll is made of: "scroll down", "scroll the list down a bit",
/// "baja la lista", "desplázate hacia arriba".
const SCROLL_TASK_WORDS: &[&str] = &[
    "scroll",
    "down",
    "up",
    "list",
    "page",
    "a",
    "bit",
    "little",
    "more",
    "please",
    "it",
    "baja",
    "sube",
    "bajale",
    "subele",
    "desplazate",
    "desplaza",
    "deslizate",
    "hacia",
    "abajo",
    "arriba",
    "un",
    "poco",
    "mas",
    "lista",
    "pagina",
    "por",
    "favor",
    "la",
    "el",
    "lo",
];

/// Whether a task only asks to scroll (one page then finishes it).
fn is_just_a_scroll(task: &str) -> bool {
    let plain = apps::plain(task);
    let words: Vec<&str> = plain.split_whitespace().collect();
    words.iter().any(|w| {
        matches!(
            *w,
            "scroll"
                | "baja"
                | "sube"
                | "desplazate"
                | "desplaza"
                | "bajale"
                | "subele"
                | "deslizate"
        )
    }) && words.iter().all(|w| SCROLL_TASK_WORDS.contains(w))
}

/// Whether a control is one of a scroll bar's buttons, and which way it scrolls.
fn scroll_part(name: &str) -> Option<bool> {
    match apps::plain(name).as_str() {
        "page down" | "line down" | "pagina abajo" | "linea abajo" => Some(true),
        "page up" | "line up" | "pagina arriba" | "linea arriba" => Some(false),
        _ => None,
    }
}

/// The other windows a task may switch to, front first: none that `blocked` keeps out (blocked
/// windows, and private ones).
fn other_windows(window: &ForegroundWindow, blocked: Blocked) -> Vec<ForegroundWindow> {
    crate::uia::switchable_windows(OTHER_WINDOWS * 2)
        .into_iter()
        .filter(|w| w.hwnd != window.hwnd && blocked(w).is_none())
        .take(OTHER_WINDOWS)
        .collect()
}

/// The open window the model named: by its title or its app, as listed; the one in front of
/// the others when several fit as well.
fn pick_window<'a>(wanted: &str, others: &'a [ForegroundWindow]) -> Option<&'a ForegroundWindow> {
    let wanted = apps::plain(wanted);
    if wanted.is_empty() {
        return None;
    }
    let words: Vec<&str> = wanted.split_whitespace().collect();
    let mut best: Option<(u8, &ForegroundWindow)> = None;
    for w in others {
        let title = apps::plain(&w.title);
        let app = apps::plain(&app_label(&w.app));
        let listed = format!("{app} {title}");
        let score = if title == wanted || app == wanted || listed == wanted {
            4
        } else if !title.is_empty() && (title.contains(&wanted) || wanted.contains(&title)) {
            3
        } else if !app.is_empty() && (app.contains(&wanted) || wanted.contains(&app)) {
            2
        } else if 2 * words.iter().filter(|word| listed.contains(*word)).count() >= words.len() {
            1
        } else {
            0
        };
        if score > 0 && best.is_none_or(|(s, _)| score > s) {
            best = Some((score, w));
        }
    }
    best.map(|(_, w)| w)
}

/// Goes to a window that is already open (see `act::bring_to_front`) and returns it as it is now.
fn switch_to(
    to: &ForegroundWindow,
    blocked: Blocked,
    say: &Strings,
) -> Result<ForegroundWindow, String> {
    if let Some(why) = blocked(to) {
        return Err(why);
    }
    act::bring_to_front(to.hwnd);
    let since = Instant::now();
    while since.elapsed() < SWITCH_WAIT {
        if crate::uia::foreground_window().is_ok_and(|f| f.hwnd == to.hwnd) {
            info!("switched to the {} window", app_label(&to.app));
            return crate::uia::window(to.hwnd).map_err(|e| format!("{e:#}"));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(say
        .window_not_front
        .replace("{window}", &app_label(&to.app)))
}

/// `Notepad.exe` → `Notepad`.
fn app_label(app: &str) -> String {
    app.strip_suffix(".exe")
        .or_else(|| app.strip_suffix(".EXE"))
        .unwrap_or(app)
        .to_string()
}

/// At most `max` characters, with "…" when cut.
fn short(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.to_string(),
    }
}

/// Words on a control that mean it can do something hard to undo: send, delete, pay, close…
const RISKY_WORDS: &[&str] = &[
    "send",
    "delete",
    "remove",
    "erase",
    "discard",
    "pay",
    "buy",
    "purchase",
    "order",
    "checkout",
    "submit",
    "post",
    "publish",
    "uninstall",
    "format",
    "reset",
    "transfer",
    "confirm",
    "accept",
    "agree",
    "approve",
    "authorize",
    "authorise",
    "close",
    "empty",
    "overwrite",
    "replace",
    "restart",
    "logout",
    "signout",
    "share",
    "save",
    "execute",
    "run",
    "merge",
    "subscribe",
    "unsubscribe",
    "book",
    "reserve",
    "revoke",
    "compartir",
    "comparte",
    "comparta",
    "guardar",
    "guarda",
    "guarde",
    "ejecutar",
    "ejecuta",
    "ejecute",
    "fusionar",
    "fusiona",
    "suscribir",
    "suscribe",
    "suscribirse",
    "suscribete",
    "reservar",
    "reserva",
    "revocar",
    "revoca",
    "block",
    "unfollow",
    "donate",
    "bloquear",
    "bloquea",
    "bloquee",
    "donar",
    "dona",
    "enviar",
    "envia",
    "envie",
    "mandar",
    "manda",
    "entregar",
    "eliminar",
    "elimina",
    "elimine",
    "suprimir",
    "suprime",
    "suprima",
    "borrar",
    "borra",
    "borre",
    "quitar",
    "quita",
    "descartar",
    "descarta",
    "pagar",
    "paga",
    "pague",
    "comprar",
    "compra",
    "compre",
    "publicar",
    "cerrar",
    "cierra",
    "desinstalar",
    "desinstala",
    "formatear",
    "restablecer",
    "transferir",
    "confirmar",
    "confirma",
    "confirmo",
    "aceptar",
    "acepta",
    "acepte",
    "acepto",
    "aprobar",
    "aprueba",
    "apruebo",
    "autorizar",
    "autoriza",
    "autorizo",
    "vaciar",
    "sobrescribir",
    "reemplazar",
    "apagar",
    "reiniciar",
    // The last click of a confirmation dialog ("Delete this file?" → "Yes").
    "ok",
    "yes",
    "si",
    "allow",
    "permitir",
    "firmar",
    "firmo",
    "install",
    "instalar",
    "instala",
];
const RISKY_PHRASES: &[&str] = &[
    "don't save",
    "dont save",
    "do not save",
    "no guardar",
    "sign out",
    "log out",
    "shut down",
    "cerrar sesion",
    "estoy de acuerdo",
    "firma aqui",
    "firme aqui",
    "dejar de seguir",
];
/// Names that are risky only when they say nothing else: "Exit" closes the app, and "Exit full
/// screen" does not.
const RISKY_ALONE: &[&str] = &["exit", "quit", "salir"];
/// Words that are risky only next to one another: "Trash" and "Tarea" open something, and "Move
/// to trash" and "Finalizar tarea" do not.
const RISKY_TOGETHER: &[(&[&str], &[&str])] = &[
    (
        &["cancel", "cancelar", "cancela", "cancele"],
        &["subscription", "suscripcion", "membership", "membresia"],
    ),
    (
        &[
            "move", "throw", "put", "mover", "mueve", "tirar", "tira", "echar",
        ],
        &["trash", "bin", "papelera", "basura"],
    ),
    (
        &[
            "proceed",
            "continue",
            "make",
            "proceder",
            "procede",
            "continuar",
            "realizar",
            "realiza",
            "hacer",
            "tramitar",
            "tramita",
            "finalizar",
            "completar",
            "efectuar",
            "ir",
        ],
        &["payment", "pago", "pedido"],
    ),
    (
        &[
            "end",
            "kill",
            "finalizar",
            "finaliza",
            "terminar",
            "termina",
        ],
        &["task", "process", "tarea", "proceso"],
    ),
];

/// Where a drop deletes, besides what `is_risky_name` catches: opening the trash is harmless,
/// dropping a file on it is not.
const RISKY_DROPS: &[&str] = &["recycle bin", "trash", "papelera", "bin", "basura"];

/// Whether dragging with this control could delete or send something.
fn is_risky_drag(name: &str) -> bool {
    let plain = crate::apps::plain(name);
    is_risky_name(name)
        || RISKY_DROPS.iter().any(|d| {
            plain == *d
                || plain.starts_with(&format!("{d} "))
                || plain.ends_with(&format!(" {d}"))
                || plain.contains(&format!(" {d} "))
        })
}

pub fn is_risky_name(name: &str) -> bool {
    let plain: String = name
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'á' => 'a',
            'é' => 'e',
            'í' => 'i',
            'ó' => 'o',
            'ú' | 'ü' => 'u',
            '’' => '\'',
            c => c,
        })
        .collect();
    if RISKY_PHRASES.iter().any(|p| plain.contains(p)) {
        return true;
    }
    let words: Vec<&str> = plain
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let has = |some: &[&str]| words.iter().any(|w| some.contains(w));
    words.iter().any(|w| is_risky_word(w))
        || matches!(words[..], [only] if RISKY_ALONE.contains(&only))
        || RISKY_TOGETHER.iter().any(|(does, what)| has(does) && has(what))
        // "Sign", "Adopt and sign", but not "Sign in" or "Sign up".
        || words.iter().enumerate().any(|(i, w)| {
            matches!(*w, "sign" | "esign")
                && !matches!(words.get(i + 1), Some(&("in" | "up" | "on" | "language")))
        })
}

/// A risky word, also with the pronouns Spanish joins to a verb ("eliminarlo", "enviársela",
/// accents already taken off).
fn is_risky_word(word: &str) -> bool {
    const PRONOUNS: &[&str] = &[
        "melo", "mela", "selo", "sela", "selos", "selas", "telo", "tela", "los", "las", "les",
        "nos", "lo", "la", "le", "me", "te", "se",
    ];
    RISKY_WORDS.contains(&word)
        || PRONOUNS.iter().any(|p| {
            word.strip_suffix(p)
                .is_some_and(|stem| stem.len() >= 4 && RISKY_WORDS.contains(&stem))
        })
}

/// Whether a click on a control is left to the user: its name says it does something hard to
/// undo or, on a button, it says nothing at all, or only "Trash".
fn is_risky_control(element: &UiElement) -> bool {
    let name = what_it_does(element);
    let button = matches!(element.kind, "button" | "splitbutton");
    is_risky_name(name)
        || (button && (says_nothing(name) || RISKY_DROPS.contains(&apps::plain(name).trim())))
}

/// Whether a name tells nothing about the control: there is none, only the symbol of an icon font
/// (private characters, which show as a picture there and as nothing here), or its kind.
fn says_nothing(name: &str) -> bool {
    name.chars()
        .all(|c| c.is_whitespace() || ('\u{e000}'..='\u{f8ff}').contains(&c))
        || matches!(name.trim().to_lowercase().as_str(), "button" | "botón")
}

fn carry_out(
    planned: &Planned,
    window: &ForegroundWindow,
    blocked: Blocked,
    searched: Option<(&UiElement, &str)>,
) -> Result<()> {
    // The window and what is used in it are looked at again, right before using them.
    match planned {
        Planned::Use { element, .. } => screen::revalidate(window, Some(element), blocked)?,
        Planned::Scroll { element, .. } => {
            screen::revalidate(window, element.as_ref(), blocked)?;
        }
        Planned::Drag { from, to } => {
            screen::revalidate(window, Some(from), blocked)?;
            screen::revalidate(window, Some(to), blocked)?;
        }
        Planned::Press { .. } | Planned::Keys { .. } | Planned::ClickAt { .. } => {
            screen::revalidate(window, None, blocked)?;
        }
        Planned::Open { .. }
        | Planned::Switch { .. }
        | Planned::WaitUser { .. }
        | Planned::Finished(_) => {}
    }
    match planned {
        Planned::Use {
            action,
            element,
            text,
        } => {
            let used = match action.as_str() {
                "add" => screen::add_text(window, element, text)?,
                "type" => screen::use_element(window, element, Some(text))?,
                _ => screen::use_element(window, element, None)?,
            };
            info!("{used} on {}", element.kind);
        }
        Planned::Press { key, shortcut } => {
            // Looked at once more right before Enter.
            if let Some((field, value)) = searched
                && !(has_the_keyboard(field, window, blocked)
                    && crate::uia::focused_value(window, &|w| blocked(w).is_some()).as_deref()
                        == Some(value))
            {
                return Err(anyhow::Error::new(act::Refused(
                    "the search box changed or lost the keyboard".into(),
                )));
            }
            screen::press(window, key, shortcut, blocked)?;
        }
        Planned::Keys { text } => {
            screen::keys(window, text, blocked)?;
            info!("typed {} characters on the keyboard", text.chars().count());
        }
        Planned::Scroll { down, element } => {
            let how = screen::scroll(window, element.as_ref(), *down)?;
            info!("scrolled with {how}");
        }
        Planned::Drag { from, to } => screen::drag(window, from, to)?,
        Planned::ClickAt { x, y, .. } => {
            screen::click_at(window, *x, *y)?;
            info!("clicked at ({x}, {y}), from the screenshot");
        }
        Planned::Open { .. }
        | Planned::Switch { .. }
        | Planned::WaitUser { .. }
        | Planned::Finished(_) => {}
    }
    Ok(())
}

/// Whether a window that came to the front while an app opened is gone on in: the app's own, or
/// one that was not there before.
fn adopts(the_one: bool, front: isize, before: &[isize]) -> bool {
    the_one || !before.contains(&front)
}

/// Why an Enter does not run a search on its own, if it does not: said in the log, with nothing
/// of what the window shows. The keyboard is asked for last, and only if all else allows it.
#[allow(clippy::too_many_arguments)]
fn enter_held(
    planned: &Planned,
    typed_into: Option<&UiElement>,
    value: Option<&str>,
    goes_to: Option<&Address>,
    request: &str,
    may_guess: bool,
    traits: impl Fn() -> FieldTraits,
    has_keyboard: impl FnOnce(&UiElement) -> bool,
) -> Option<&'static str> {
    let Some(field) = typed_into else {
        return Some("no field was typed into just before");
    };
    let Some(value) = value else {
        return Some("the field cannot be read");
    };
    let alone = matches!(planned, Planned::Press { shortcut, .. }
        if shortcut.key == VK_RETURN && shortcut.modifiers.is_empty());
    if goes_to.is_some() {
        return Some("it holds an address the user did not say");
    }
    if !alone {
        return Some("it is not Enter alone");
    }
    // Its name says so, or the app does, or it is a one-line field with no name where what the
    // user asked to search for was written.
    let searches = risky(planned, Some(field), &|| false).is_none()
        || (is_text_field(field.kind) && !is_for_writing(field.whole_name()) && {
            let t = traits();
            t.search
                || (may_guess
                    && t.unnamed
                    && field.kind != "combobox"
                    && t.single_line
                    && t.not_password
                    && asks_to_search_for(request, value))
        });
    if !searches {
        Some("it is not a search box")
    } else if !has_keyboard(field) {
        Some("the field lost the keyboard")
    } else {
        None
    }
}

/// Whether the page shows a control that is left to the user: an Enter in it could confirm what
/// that one does. The browser's own buttons (close a tab) are outside the page and do not count;
/// with no page told apart, every control does.
fn shows_risk(elements: &[UiElement]) -> bool {
    let pages: Vec<Rect> = elements
        .iter()
        .filter(|e| e.kind == "document")
        .map(|e| e.rect)
        .collect();
    elements.iter().any(|e| {
        let (x, y) = e.rect.center();
        let in_page = pages.is_empty()
            || pages
                .iter()
                .any(|p| (p.left..p.right).contains(&x) && (p.top..p.bottom).contains(&y));
        in_page && e.kind != "document" && is_risky_control(e)
    })
}

/// Whether a field's name says what is written in it goes to someone, or signs in.
fn is_for_writing(name: &str) -> bool {
    apps::plain(name).split_whitespace().any(|w| {
        MESSAGE.contains(&w)
            || PEOPLE.contains(&w)
            || matches!(
                w,
                "write"
                    | "escribe"
                    | "escribir"
                    | "send"
                    | "enviar"
                    | "subject"
                    | "asunto"
                    | "email"
                    | "correo"
                    | "mail"
                    | "user"
                    | "usuario"
                    | "password"
                    | "contrasena"
                    | "address"
                    | "direccion"
            )
    })
}

/// Whether the request asks to search for `text`: its words follow a word for searching, with
/// only articles and words for what is searched between ("busca la serie HIMYM"). Anything else
/// there ("busca Ana y comenta genial") may be for someone, or confirm something.
fn asks_to_search_for(request: &str, text: &str) -> bool {
    const ASKS: &[&str] = &[
        "search", "find", "busca", "buscar", "buscame", "buscalo", "busque",
    ];
    const BETWEEN: &[&str] = &[
        "el", "la", "los", "las", "un", "una", "unos", "unas", "al", "del", "a", "de", "en",
        "serie", "pelicula", "cancion", "video", "capitulo", "the", "an", "of", "in", "for",
        "series", "show", "movie", "film", "song", "episode", "chapter",
    ];
    let words = |t: &str| -> Vec<String> {
        apps::plain(t)
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(String::from)
            .collect()
    };
    let (request, text) = (words(request), words(text));
    if text.is_empty() || text.len() > request.len() {
        return false;
    }
    request.windows(text.len()).enumerate().any(|(at, w)| {
        w == text.as_slice()
            && request[..at]
                .iter()
                .rev()
                .find(|w| ASKS.contains(&w.as_str()) || !BETWEEN.contains(&w.as_str()))
                .is_some_and(|w| ASKS.contains(&w.as_str()))
    })
}

/// Whether the control with the keyboard is `field`.
fn has_the_keyboard(field: &UiElement, window: &ForegroundWindow, blocked: Blocked) -> bool {
    let Some(mut now) = crate::uia::focused_element(window, &|w| blocked(w).is_some()) else {
        return false;
    };
    // One with no name is listed with none, and read as the focus by what its kind is called.
    if field.name.is_empty()
        && crate::uia::focused_traits(window, &|w| blocked(w).is_some()).is_some_and(|t| t.unnamed)
    {
        now.name.clear();
        now.full_name = None;
    }
    same_field(field, &now)
}

/// The same field: its kind, its name and its place. It may grow or shift sideways as it is
/// typed into (a browser's address bar does, as its suggestions open), so across only each one's
/// center has to be inside the other; up and down it stays put.
fn same_field(was: &UiElement, now: &UiElement) -> bool {
    let inside = |r: Rect, other: Rect| (other.left..other.right).contains(&r.center().0);
    was.kind == now.kind
        && (was.name == now.name || was.whole_name() == now.whole_name())
        && inside(was.rect, now.rect)
        && inside(now.rect, was.rect)
        && (was.rect.top - now.rect.top).abs() <= 4
        && (was.rect.bottom - now.rect.bottom).abs() <= 4
}

/// What a step writes.
fn typed_text(planned: &Planned) -> Option<&str> {
    match planned {
        Planned::Use { action, text, .. } if writes(action) => Some(text),
        Planned::Keys { text } => Some(text),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Address {
    /// It runs code or opens a file of the computer.
    Forbidden,
    /// It goes somewhere the user did not say, letter for letter.
    Unasked(String),
}

/// A word of a text as an address is read: without what goes around it.
fn bare(word: &str) -> String {
    let word = word.trim_matches(|c: char| ",.;!?(){}<>\"'«»¿¡".contains(c));
    // The brackets and colons of an IPv6 address are part of it.
    let word = if word.starts_with('[') || word.starts_with("::") {
        word.trim_end_matches(':')
    } else {
        word.trim_matches([':', '[', ']'])
    };
    word.to_lowercase()
}

/// A text as a browser reads it: `\` is `/`, and the full stops of other scripts are dots.
fn as_browsed(text: &str) -> String {
    text.chars()
        // What is not seen: soft hyphens, zero widths, joiners and marks of direction.
        .filter(|c| {
            !matches!(
                c,
                '\u{ad}'
                    | '\u{34f}'
                    | '\u{180e}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{feff}'
            )
        })
        .map(|c| match c {
            '\\' => '/',
            '。' | '．' | '｡' => '.',
            c => c,
        })
        .collect()
}

/// Whether what is about to be written, or about to be sent with Enter, is an address (a URL, a
/// domain, a scheme).
fn check_address(text: &str, request: &str) -> Option<Address> {
    const NEVER: &[&str] = &["javascript:", "data:", "file:", "vbscript:"];
    let text = as_browsed(text);
    // A browser drops the tabs and line breaks inside a scheme, and the blanks before it.
    let joined = text.replace(['\t', '\r', '\n'], "").to_lowercase();
    let joined = joined.trim_start_matches(|c: char| c.is_whitespace() || c.is_control());
    // "javascript: …" runs with a blank there; "Data: 23" is only text.
    let forbidden = |w: &str| {
        NEVER.iter().any(|s| {
            w.strip_prefix(s).is_some_and(|rest| {
                !rest.is_empty() && (*s == "javascript:" || !rest.starts_with(char::is_whitespace))
            })
        })
    };
    let words = || text.split_whitespace().map(bare);
    if forbidden(joined) || words().any(|w| forbidden(&w)) {
        return Some(Address::Forbidden);
    }
    let asked: HashSet<String> = as_browsed(request).split_whitespace().map(bare).collect();
    words()
        .find(|w| is_address(w) && !asked.contains(w))
        .map(Address::Unasked)
}

/// What the text of a step is known to be written right after: only "add" says where it goes.
/// Typed on the keyboard it may replace a selection (Ctrl+L) or go in the middle, so it is read
/// alone; the field itself is read before Enter.
fn written_after<'a>(planned: &Planned, values: &'a [(usize, String)]) -> Option<&'a str> {
    match planned {
        Planned::Use {
            action, element, ..
        } if action == "add" => values
            .iter()
            .find(|(id, _)| *id == element.id)
            .map(|(_, v)| v.as_str()),
        _ => None,
    }
}

/// Whether a risky step may be asked about by voice: a send, never one chosen from a screenshot,
/// nor one that goes to an address, which only the user's own key sends.
fn may_ask_aloud(send: bool, planned: &Planned, goes_to: Option<&Address>) -> bool {
    send && goes_to.is_none() && !matches!(planned, Planned::ClickAt { .. })
}

/// `check_address` for `text` written after `before`: what the two make together counts too,
/// less the addresses that were there.
fn check_written(before: Option<&str>, text: &str, request: &str) -> Option<Address> {
    let alone = check_address(text, request);
    let Some(before) = before.filter(|b| !b.is_empty()) else {
        return alone;
    };
    if alone == Some(Address::Forbidden) {
        return alone;
    }
    let had = format!("{request} {}", as_browsed(before));
    check_address(&format!("{before}{text}"), &had).or(alone)
}

/// `https://…`, `www.…`, `mailto:…`, a host with a domain (also in an e-mail address), a host
/// with a port and a path, or an IP written in numbers.
fn is_address(word: &str) -> bool {
    // A browser takes "https:host" as it takes "https://host".
    let web = ["http:", "https:", "ftp:"]
        .iter()
        .any(|s| word.len() > s.len() && word.starts_with(s));
    if web || word.contains("://") || word.starts_with("www.") || word.starts_with("mailto:") {
        return true;
    }
    let end = word.find(['/', '?', '#']).unwrap_or(word.len());
    let (host, path) = word.split_at(end);
    let host = host.rsplit('@').next().unwrap_or_default();
    // An IPv6 address, its brackets perhaps trimmed off.
    if host.contains("::")
        && host
            .chars()
            .all(|c| c.is_ascii_hexdigit() || ":[]".contains(c))
    {
        return true;
    }
    let (host, port) = match host.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h, Some(p)),
        _ => (host, None),
    };
    let host = host.trim_end_matches('.');
    let labels: Vec<&str> = host.split('.').collect();
    if is_numeric_host(&labels, port.is_some() || !path.is_empty()) {
        return true;
    }
    let named = |l: &&str| {
        !l.is_empty()
            && l.chars()
                .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    };
    if host.is_empty() || !labels.iter().all(named) {
        return false;
    }
    let domain = labels.len() >= 2
        && labels.last().is_some_and(|l| {
            (l.chars().count() >= 2 && l.chars().all(char::is_alphabetic)) || l.starts_with("xn--")
        });
    // A name alone is a host only with a port: "router:8080", "localhost:3000/x".
    let port = port.is_some_and(|p| p.len() >= 2) && host.chars().any(char::is_alphabetic);
    domain || port || (host == "localhost" && !path.is_empty())
}

/// An IP as browsers take it: four parts, or fewer with a port or a path, each decimal, octal or
/// hexadecimal; or one number as large as an address.
fn is_numeric_host(labels: &[&str], followed: bool) -> bool {
    let number = |l: &&str| {
        if let Some(hex) = l.strip_prefix("0x") {
            return u32::from_str_radix(hex, 16).ok();
        }
        // A leading zero is octal to a browser.
        let octal = l.strip_prefix('0').filter(|rest| !rest.is_empty());
        octal
            .and_then(|rest| u32::from_str_radix(rest, 8).ok())
            .or_else(|| l.parse().ok())
    };
    let Some(parts) = labels.iter().map(number).collect::<Option<Vec<u32>>>() else {
        return false;
    };
    let hex = labels.iter().any(|l| l.starts_with("0x"));
    match parts.len() {
        1 => parts[0] >= 1 << 24,
        2 | 3 => followed || hex,
        4 => parts.iter().all(|&p| p <= 255),
        _ => false,
    }
}

/// A step that pastes: the shortcut, or a Paste control.
fn pastes(planned: &Planned) -> Option<(Option<Rect>, Option<u16>)> {
    match planned {
        Planned::Press { shortcut, .. }
            if (shortcut.has(VK_CONTROL) && shortcut.key == Key(u16::from(b'V')))
                || (shortcut.has(VK_SHIFT) && shortcut.key == act::VK_INSERT) =>
        {
            Some((None, Some(shortcut.key.0)))
        }
        Planned::Use {
            action, element, ..
        } if action == "click" && says_paste(what_it_does(element)) => {
            Some((Some(element.rect), None))
        }
        _ => None,
    }
}

fn says_paste(text: &str) -> bool {
    apps::plain(text).split_whitespace().any(|w| {
        matches!(
            w,
            "paste" | "pega" | "pegar" | "pegalo" | "pegala" | "pegue" | "pegado"
        )
    })
}

fn asks_to_paste(request: &str) -> bool {
    says_paste(request)
}

/// Whether what is dragged may be a file: an item of a list or a tree, or named as one.
fn is_file(element: &UiElement) -> bool {
    matches!(element.kind, "listitem" | "treeitem" | "dataitem")
        || element.name.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty()
                && (1..=5).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
        })
}

/// The modifiers of a step's key, as hotkeys count them.
fn modifiers_of(planned: &Planned) -> u32 {
    let Planned::Press { shortcut, .. } = planned else {
        return 0;
    };
    [
        (VK_CONTROL, MOD_CONTROL),
        (VK_MENU, MOD_ALT),
        (VK_SHIFT, MOD_SHIFT),
    ]
    .iter()
    .filter(|(key, _)| shortcut.has(*key))
    .fold(0, |all, (_, flag)| all | flag)
}

/// Words on a control that undo the step before it (a wrong menu, closed again).
const BACK_WORDS: &[&str] = &[
    "back", "close", "cancel", "atras", "atrás", "cerrar", "cancelar", "volver",
];

/// The steps worth remembering: a step that went back (Escape, Back, Close, Cancel) is dropped
/// together with the step it undid, so a wrong turn is not learned.
pub fn useful_path(steps: &[DoneStep]) -> Vec<String> {
    let mut path: Vec<&DoneStep> = Vec::new();
    for step in steps.iter().filter(|s| s.action != "wait_user") {
        let goes_back = (step.action == "press" && step.name.eq_ignore_ascii_case("escape"))
            || (step.action == "click"
                && step
                    .name
                    .to_lowercase()
                    .split(|c: char| !c.is_alphanumeric())
                    .any(|w| BACK_WORDS.contains(&w)));
        if goes_back {
            path.pop();
        } else {
            path.push(step);
        }
    }
    // Typed text is left out: next time it is likely different, and it is the user's own.
    path.into_iter()
        .map(|s| match s.action.as_str() {
            "press" => format!("press {}", s.name),
            "open" => format!("open app \"{}\"", s.name),
            "switch" => format!("switch to the {} window", s.name),
            "scroll" => format!("scroll {}", s.name),
            "type" => format!("type into {} \"{}\"", s.kind, s.name),
            "add" => format!("add at the end of {} \"{}\"", s.kind, s.name),
            "keys" => TYPED_KEYS.into(),
            "drag" => format!("drag {} \"{}\"", s.kind, s.name),
            _ => format!("click {} \"{}\"", s.kind, s.name),
        })
        .collect()
}

/// "Hazlo: cambia el tema", "do it: switch to dark mode": the task after the words that ask for
/// it to be done, or `None` when the request does not start with them. An empty task means "do
/// what you just showed me".
pub fn do_prefix(text: &str) -> Option<String> {
    // Cut first: what follows is measured from the end.
    let text = text.trim();
    let lower = text.to_lowercase();
    let lower = lower.trim_start_matches(['¡', '¿', '"', '\'']);
    for prefix in [
        "hazlo tú",
        "hazlo tu",
        "házmelo",
        "hazmelo",
        "hazlo",
        "házlo",
        "do it for me",
        "do it",
        "do this",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            // A whole word: "doing" or "hazlos" are not the prefix.
            if rest.chars().next().is_some_and(|c| c.is_alphanumeric()) {
                continue;
            }
            // Small letters may be longer or shorter than capitals.
            let start = text.len().saturating_sub(rest.len());
            let task = text
                .get(start..)
                .unwrap_or(rest)
                .trim_start_matches([',', ':', '.', '!', ';', ' ', '-', '—'])
                .trim()
                .to_string();
            return Some(task);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `risky` with the keyboard focus out of any text, whatever has it on this desktop.
    #[allow(clippy::type_complexity)]
    fn risky(planned: &Planned, typed: Option<&UiElement>) -> Option<(Option<Rect>, Option<u16>)> {
        super::risky(planned, typed, &|| false)
    }

    fn window(title: &str, app: &str) -> ForegroundWindow {
        ForegroundWindow {
            hwnd: 1,
            title: title.into(),
            process: app.into(),
            app: app.into(),
            rect: Rect::default(),
            aliases: Vec::new(),
        }
    }

    #[test]
    fn the_log_tells_a_step_without_its_words() {
        let element = |kind: &'static str| UiElement {
            id: 1,
            name: "Chat with Robin".into(),
            full_name: Some("Chat with Robin, last seen today".into()),
            kind,
            rect: Rect::default(),
        };
        let step = Step {
            action: "type".into(),
            name: Some("Message to Robin".into()),
            text: "see you at 8".into(),
            reply: "I write to Robin".into(),
            point: None,
        };
        assert_eq!(
            step_for_log(&step),
            "type, text of 12 characters, name of 16 characters"
        );
        // A key is an action; words where a key should be are not.
        let press = |text: &str| Step {
            action: "press".into(),
            name: None,
            text: text.into(),
            reply: "I send it to Robin".into(),
            point: None,
        };
        assert_eq!(step_for_log(&press("ctrl+s")), "press ctrl+s");
        assert_eq!(
            step_for_log(&press("see you")),
            "press, text of 7 characters"
        );
        let planned = [
            Planned::Use {
                action: "type".into(),
                element: element("edit"),
                text: "see you at 8".into(),
            },
            Planned::Use {
                action: "add".into(),
                element: element("document"),
                text: "see you at 8".into(),
            },
            Planned::Use {
                action: "click".into(),
                element: element("listitem"),
                text: String::new(),
            },
            Planned::Keys {
                text: "Robin".into(),
            },
            Planned::Drag {
                from: element("listitem"),
                to: element("treeitem"),
            },
        ];
        let logged: Vec<String> = planned.iter().map(Planned::for_log).collect();
        assert_eq!(
            logged,
            [
                "type 12 characters into edit",
                "add 12 characters at the end of document",
                "click listitem",
                "type 5 characters on the keyboard",
                "drag listitem onto treeitem"
            ]
        );
        // Why a step could not be used quotes the step.
        let why = plan(&step, &[], &[]).unwrap_err();
        assert!(why.contains("Robin"));
        assert!(!logged::unquoted(&why).contains("Robin"), "{why}");
        assert!(!logged::unquoted(&why).contains("see you"), "{why}");
    }

    #[test]
    fn the_log_tells_how_a_task_ended_without_the_models_words() {
        let said = "I told Robin you are late";
        for ending in [
            Ending::Done(said.into()),
            Ending::Stopped(said.into()),
            Ending::Replaced(said.into()),
        ] {
            assert!(ending.for_log().contains("25 characters"));
            assert!(!ending.for_log().contains("Robin"));
        }
        // Wayfinder's own reasons say what to look into.
        let ours = Ending::Stopped(strings::ES.window_closed.into());
        assert_eq!(ours.for_log(), "stopped (\"La ventana se cerró.\")");
    }

    #[test]
    fn an_open_app_is_recognized_by_its_window() {
        assert!(is_window_of(
            "Notepad",
            &window("Untitled - Notepad", "Notepad.exe")
        ));
        assert!(is_window_of(
            "Calculator",
            &window("Calculator", "CalculatorApp.exe")
        ));
        assert!(is_window_of(
            "Settings",
            &window("Settings", "SystemSettings.exe")
        ));
        assert!(is_window_of(
            "File Explorer",
            &window("This PC - File Explorer", "explorer.exe")
        ));
        assert!(is_window_of(
            "Spotify",
            &window("Spotify Premium", "Spotify.exe")
        ));
        assert!(is_window_of(
            "Windows Terminal",
            &window("~", "WindowsTerminal.exe")
        ));
        // A settings page of another app is not Settings; a document named like an app is not it.
        assert!(!is_window_of(
            "Settings",
            &window("Settings - Visual Studio Code", "Code.exe")
        ));
        assert!(!is_window_of(
            "Notepad",
            &window("notepad tips - Word", "WINWORD.EXE")
        ));
    }

    #[test]
    fn a_request_that_only_goes_somewhere_ends_there() {
        let spotify = window("Artist - Song", "Spotify.exe");
        let notepad = window("Untitled - Notepad", "Notepad.exe");
        let calculator = window("Calculator", "CalculatorApp.exe");
        let settings = window("Settings", "SystemSettings.exe");
        let browser = window("New tab - Google Chrome", "chrome.exe");
        let chats = window("WhatsApp", "WhatsApp.exe");
        let files = window("Home - File Explorer", "explorer.exe");
        let mail = window("Inbox - Outlook", "olk.exe");
        for (request, opened, reached) in [
            ("Ve a Spotify.", "Spotify", &spotify),
            // By another name than Windows' own, or the model's.
            ("Abre el bloc de notas", "Notepad", &notepad),
            ("go to the calculator", "", &calculator),
            ("ve a la calculadora", "", &calculator),
            ("Abre los archivos", "File Explorer", &files),
            ("open Notepad", "Notepad", &notepad),
            ("Ve a la ventana del bloc de notas", "", &notepad),
            ("open Google Chrome, please", "Chrome", &browser),
            ("Abre la configuración de Bluetooth.", "Settings", &settings),
            ("abre los ajustes", "configuración", &settings),
            ("abre el bluetooth", "configuración de Bluetooth", &settings),
            // The folder is what the window shows.
            (
                "Go to my downloads",
                "",
                &window("Downloads - File Explorer", "explorer.exe"),
            ),
        ] {
            assert!(is_just_going_to(request, opened, reached), "{request}");
        }
        for (request, opened, reached) in [
            ("Abre el chat de Ana", "WhatsApp", &chats),
            ("Abre la carpeta Descargas", "File Explorer", &files),
            ("Go to my downloads", "File Explorer", &files),
            ("Open my last email", "Outlook", &mail),
            ("Abre la configuración de Chrome", "Chrome", &browser),
            ("Abre la configuración de mi correo", "Settings", &settings),
            // The Settings window was open on another page.
            ("Abre la configuración de Bluetooth", "", &settings),
            (
                "Abre la calculadora y calcula 12 por 8",
                "Calculator",
                &calculator,
            ),
            ("abre Chrome en YouTube", "Chrome", &browser),
            ("open Notepad to write a list", "Notepad", &notepad),
            ("¿Dónde está el historial?", "", &browser),
            ("abre", "Notepad", &notepad),
        ] {
            assert!(!is_just_going_to(request, opened, reached), "{request}");
        }
    }

    #[test]
    fn a_lesson_never_points_at_the_title_bar() {
        let element = |name: &str, top: i32, h: i32| UiElement {
            id: 1,
            name: name.into(),
            full_name: None,
            kind: "menu item",
            rect: Rect {
                left: 10,
                top,
                right: 32,
                bottom: top + h,
            },
        };
        assert!(is_title_bar_control(&element("System", 102, 22), 100));
        assert!(is_title_bar_control(&element("Minimizar", 100, 30), 100));
        // The same words further down are the window's own controls.
        assert!(!is_title_bar_control(&element("Sistema", 300, 30), 100));
        assert!(!is_title_bar_control(
            &element("Personalization", 102, 22),
            100
        ));
    }

    #[test]
    fn a_send_question_says_the_message_once() {
        let say = crate::strings::for_language(Language::Spanish);
        assert_eq!(
            send_question(say, "Lo envío al grupo de notas.", Some(" hola ")),
            "Lo envío al grupo de notas: «hola». ¿Lo envío?"
        );
        // The model's words already hold the message: it is not said twice.
        assert_eq!(
            send_question(say, "Escribo «hola» en el grupo y lo envío", Some("hola")),
            "Escribo «hola» en el grupo y lo envío. ¿Lo envío?"
        );
        assert_eq!(
            send_question(say, "Envío el formulario…", None),
            "Envío el formulario. ¿Lo envío?"
        );
        assert_eq!(
            send_question(say, "Envío el formulario", Some("  ")),
            "Envío el formulario. ¿Lo envío?"
        );
    }

    #[test]
    fn keys_never_hold_enter() {
        let keys = |text: &str| Step {
            point: None,
            action: "keys".into(),
            name: None,
            text: text.into(),
            reply: "r".into(),
        };
        assert!(matches!(
            plan(&keys("12*8="), &[], &[]),
            Ok(Planned::Keys { .. })
        ));
        assert!(plan(&keys("hola\n"), &[], &[]).is_err());
    }

    #[test]
    fn a_step_interrupted_is_planned_again_not_skipped() {
        let planned = || VecDeque::from([step("click", Some(1), ""), step("press", None, "Enter")]);
        let flags = Flags::default();
        let mut queue = planned();
        assert!(!interrupted(&flags, false, &mut queue));
        assert_eq!(queue.len(), 2, "nothing happened: the plan goes on");
        // The mouse moved while a step was shown: what was planned after it does not go on.
        flags.paused.store(true, Ordering::Relaxed);
        assert!(interrupted(&flags, false, &mut queue));
        assert!(queue.is_empty());
        // In a lesson the user's hands are on the mouse, but Shift still interrupts.
        let mut queue = planned();
        assert!(!interrupted(&flags, true, &mut queue));
        flags.interject.store(true, Ordering::Relaxed);
        assert!(interrupted(&flags, true, &mut queue));
        assert!(queue.is_empty());
    }

    #[test]
    fn a_task_that_goes_on_can_be_paused_again() {
        /// Watches as the app does: input pauses once, until it is told to watch again.
        #[derive(Default)]
        struct Hook(std::sync::atomic::AtomicBool);
        impl Hook {
            fn input(&self, flags: &Flags) {
                if !self.0.swap(true, Ordering::Relaxed) {
                    flags.paused.store(true, Ordering::Relaxed);
                }
            }
        }
        impl Gate for Hook {
            fn watch(&self, on: bool) -> bool {
                if on {
                    self.0.store(false, Ordering::Relaxed);
                }
                true
            }
            fn alive(&self) -> bool {
                true
            }
            fn confirm(&self, _: &Flags, _: Option<Rect>, _: Option<u16>) -> Confirmation {
                Confirmation::No
            }
        }
        let (flags, hook) = (Flags::default(), Hook::default());
        hook.input(&flags);
        assert!(flags.paused.load(Ordering::Relaxed));
        // Shift: the wait ends to hear the user, and the run goes on.
        flags.interject.store(true, Ordering::Relaxed);
        let say = crate::strings::for_language(Language::English);
        assert!(wait_while_paused(
            &flags,
            &|_, _, _| {},
            say,
            Rect::default()
        ));
        hook.input(&flags);
        watch_again(&flags, &hook);
        assert!(!flags.paused.load(Ordering::Relaxed));
        hook.input(&flags);
        assert!(flags.paused.load(Ordering::Relaxed), "taking over pauses");
    }

    #[test]
    fn asking_for_a_new_window_is_heard() {
        assert!(asks_for_a_new_one("abre otra ventana del bloc de notas"));
        assert!(asks_for_a_new_one("open a new Notepad"));
        assert!(!asks_for_a_new_one(
            "abre la calculadora y calcula 12 por 8"
        ));
    }

    fn element(id: usize, kind: &'static str, name: &str) -> UiElement {
        UiElement {
            id,
            name: name.into(),
            full_name: None,
            kind,
            rect: Rect {
                left: 0,
                top: 0,
                right: 10,
                bottom: 10,
            },
        }
    }

    fn controls_of(list: &[(&'static str, &str)]) -> Vec<UiElement> {
        list.iter()
            .enumerate()
            .map(|(i, (kind, name))| element(i + 1, kind, name))
            .collect()
    }

    #[test]
    fn steps_planned_ahead_go_stale_when_the_view_changes() {
        let mut list: Vec<(&'static str, &str)> = vec![("edit", "Search")];
        let names: Vec<String> = (0..20).map(|i| format!("Chat {i}")).collect();
        list.extend(names.iter().map(|n| ("listitem", n.as_str())));
        let before = controls(&controls_of(&list));
        let type_search = step("type", Some(2), "hello");
        let click = step("click", Some(1), "");
        // A chat opened: its message box came up, and the search box is still there.
        let mut opened = list.clone();
        opened.extend([("edit", "Type a message"), ("button", "Attach")]);
        let opened = controls_of(&opened);
        assert!(stale_plan(&before, &opened, &type_search).is_some());
        // Only a click comes next: a few new controls are not enough.
        assert_eq!(stale_plan(&before, &opened, &click), None);
        // The same view, with one control more or less: the plan stands.
        let same = controls_of(&list[..20]);
        assert_eq!(stale_plan(&before, &same, &type_search), None);
        // A page that is mostly new: stale whatever comes next.
        let mut page: Vec<(&'static str, &str)> = list[..5].to_vec();
        let others: Vec<String> = (0..20).map(|i| format!("Result {i}")).collect();
        page.extend(others.iter().map(|n| ("link", n.as_str())));
        assert!(stale_plan(&before, &controls_of(&page), &click).is_some());
        // Nothing listed before or now: nothing changed.
        assert_eq!(stale_plan(&[], &[], &click), None);
    }

    fn step(action: &str, element: Option<i64>, text: &str) -> Step {
        let names = ["", "Seven", "Search", "Send"];
        Step {
            point: None,
            action: action.into(),
            name: element.map(|id| {
                names
                    .get(id as usize)
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| format!("#{id}"))
            }),
            text: text.into(),
            reply: "r".into(),
        }
    }

    #[test]
    fn risky_controls_are_found_by_their_words() {
        for name in [
            "Send",
            "Delete file",
            "Eliminar",
            "Enviar ahora",
            "Don’t Save",
            "Pagar con tarjeta",
            "Cerrar sesión",
            "Close",
            "Accept all",
            "OK",
            "Yes",
            "Sí",
            // What the README promises, in the words apps use.
            "Move to trash",
            "Mover a la papelera",
            "Suprimir",
            "Sign",
            "Adopt and Sign",
            "Firme aquí",
            "Acepto",
            "I agree",
            "Estoy de acuerdo",
            "Realizar pedido",
            "Proceder al pago",
            "Continue to payment",
            "Place order",
            "End task",
            "Finalizar tarea",
            "Mandar",
            "Exit",
            "Salir",
        ] {
            assert!(is_risky_name(name), "{name}");
        }
        for name in [
            "Seven",
            "Open Navigation",
            "Settings",
            "Closed captions",
            "Sender name",
            "Memory store",
            "Historial",
            // They only open something.
            "Reply",
            "Responder a todos",
            "Trash",
            "Papelera",
            "Sign in",
            "Sign up",
            "Exit full screen",
            "Salir de pantalla completa",
            "Métodos de pago",
            "Mis pedidos",
            "Tareas",
            "Go to end",
            "Firma",
        ] {
            assert!(!is_risky_name(name), "{name}");
        }
    }

    #[test]
    fn a_risky_word_past_the_cut_still_waits() {
        let long = |kind, end: &str| {
            let whole = format!("Something with a long name {}{end}", "and more ".repeat(10));
            let mut e = element(1, kind, "Something with a long name and more and…");
            e.full_name = Some(whole);
            e
        };
        let click = |list: &[UiElement]| {
            let mut step = step("click", None, "");
            step.name = Some(crate::brain::step_name(&list[0]));
            plan(&step, list, &[]).unwrap()
        };
        let remove = click(&[long("button", "and delete it")]);
        assert!(risky(&remove, None).is_some() && !is_send(&remove));
        // What the user reads stays short.
        assert!(remove.line().ends_with("and more and…\""));
        assert!(is_send(&click(&[long("button", "send")])));
        assert!(risky(&click(&[long("button", "")]), None).is_none());
        // A mail is opened, whatever its text says.
        assert!(risky(&click(&[long("listitem", "ok, si, delete it")]), None).is_none());
    }

    #[test]
    fn steps_are_checked_against_the_list() {
        let list = vec![element(1, "button", "Seven"), element(2, "edit", "Search")];
        assert!(matches!(
            plan(&step("click", Some(1), ""), &list, &[]),
            Ok(Planned::Use { .. })
        ));
        assert!(plan(&step("click", Some(9), ""), &list, &[]).is_err());
        assert!(plan(&step("type", Some(2), ""), &list, &[]).is_err());
        assert!(plan(&step("press", None, "win+r"), &list, &[]).is_err());
        assert!(plan(&step("press", None, "q"), &list, &[]).is_err());
        assert!(matches!(
            plan(&step("press", None, "ctrl+t"), &list, &[]),
            Ok(Planned::Press { .. })
        ));
        assert!(matches!(
            plan(&step("open", None, "File Explorer"), &list, &[]),
            Ok(Planned::Open { .. })
        ));
        assert!(plan(&step("open", None, " "), &list, &[]).is_err());
        assert!(matches!(
            plan(&step("done", None, ""), &list, &[]),
            Ok(Planned::Finished(Ending::Done(_)))
        ));
    }

    fn open(hwnd: isize, app: &str, title: &str) -> ForegroundWindow {
        ForegroundWindow {
            hwnd,
            title: title.into(),
            process: app.into(),
            app: app.into(),
            rect: Rect::default(),
            aliases: Vec::new(),
        }
    }

    #[test]
    fn a_name_copied_with_its_kind_is_still_found() {
        let list = vec![
            element(1, "text", "Buscar"),
            element(2, "combobox", "Buscar"),
            element(3, "button", "Buscar"),
        ];
        let id = |name: &str| named(&list, name).map(|e| e.id);
        assert_eq!(id("Buscar"), Some(2), "the first interactive one");
        assert_eq!(id("combobox \"Buscar\""), Some(2));
        assert_eq!(
            id("button \"Buscar\""),
            Some(3),
            "the kind picks among them"
        );
        assert_eq!(id("\"Buscar\""), Some(2));
        assert_eq!(
            id("list item \"Buscar\""),
            Some(2),
            "an unknown kind still finds the name"
        );
        assert_eq!(id("combobox \"Search\""), None);
        let step = Step {
            point: None,
            action: "click".into(),
            name: Some("button \"Buscar\"".into()),
            text: String::new(),
            reply: "r".into(),
        };
        assert!(
            matches!(plan(&step, &list, &[]), Ok(Planned::Use { element, .. }) if element.id == 3)
        );
    }

    #[test]
    fn a_drag_names_what_to_drag_and_where() {
        let list = vec![
            element(1, "list item", "Report.pdf"),
            element(2, "list item", "Archive"),
            element(3, "button", "Recycle Bin"),
        ];
        let drag = |name: &str, text: &str| {
            let step = Step {
                point: None,
                action: "drag".into(),
                name: Some(name.into()),
                text: text.into(),
                reply: "r".into(),
            };
            plan(&step, &list, &[])
        };
        match drag("Report.pdf", "Archive") {
            Ok(Planned::Drag { from, to }) => assert_eq!((from.id, to.id), (1, 2)),
            other => panic!("{other:?}"),
        }
        assert!(
            matches!(drag("Report.pdf", "archive"), Ok(Planned::Drag { to, .. }) if to.id == 2),
            "the destination need not be written exactly"
        );
        assert!(drag("Report.pdf", "Folder").is_err(), "nothing like it");
        assert!(drag("Report.pdf", "Report.pdf").is_err(), "onto itself");
        assert!(drag("Budget.xlsx", "Archive").is_err(), "not on the list");
        assert!(is_risky_drag("Recycle Bin"), "a drag there is refused");
        assert!(is_risky_drag("Papelera de reciclaje"));
        assert!(!is_risky_drag("Archive"));
        assert!(!is_risky_drag("Cabinet"), "whole words only");
        assert!(
            !is_risky_name("Recycle Bin"),
            "opening it stays a plain click"
        );
    }

    #[test]
    fn a_task_switches_to_an_open_window_and_scrolls() {
        let list = vec![element(1, "list", "Seven")];
        let others = vec![
            open(10, "chrome.exe", "Inbox (3) - Mail - Google Chrome"),
            open(11, "Notepad.exe", "shopping list.txt - Notepad"),
            open(12, "chrome.exe", "Weather - Google Chrome"),
        ];
        let to = |text: &str| match plan(&step("switch", None, text), &list, &others) {
            Ok(Planned::Switch { to }) => Some(to.0.hwnd),
            _ => None,
        };
        assert_eq!(to("Notepad"), Some(11));
        assert_eq!(
            to("Notepad \"shopping list.txt - Notepad\""),
            Some(11),
            "as listed"
        );
        assert_eq!(to("the weather page"), Some(12));
        assert_eq!(
            to("Google Chrome"),
            Some(10),
            "the one in front of the others"
        );
        assert_eq!(to("Excel"), None);
        let named = Step {
            point: None,
            action: "switch".into(),
            name: Some("Notepad \"shopping list.txt - Notepad\"".into()),
            text: String::new(),
            reply: "r".into(),
        };
        assert!(
            matches!(plan(&named, &list, &others), Ok(Planned::Switch { to }) if to.0.hwnd == 11),
            "the window as listed, in `name`"
        );
        assert!(plan(&step("switch", None, ""), &list, &others).is_err());
        // The step is told back, and kept, by the app only: a title may say what is in it.
        let done = plan(&step("switch", None, "Notepad"), &list, &others)
            .unwrap()
            .into_done(false);
        assert_eq!(done.line, "switch to the Notepad window");
        assert!(!done.line.contains("shopping"));

        assert!(matches!(
            plan(&step("scroll", None, "down"), &list, &[]),
            Ok(Planned::Scroll {
                down: true,
                element: None
            })
        ));
        assert!(matches!(
            plan(&step("scroll", Some(1), "up"), &list, &[]),
            Ok(Planned::Scroll {
                down: false,
                element: Some(_)
            })
        ));
        assert!(matches!(
            plan(&step("scroll", None, "hacia arriba"), &list, &[]),
            Ok(Planned::Scroll { down: false, .. })
        ));
        assert_eq!(scroll_part("Page down"), Some(true));
        assert_eq!(scroll_part("Línea arriba"), Some(false));
        assert_eq!(scroll_part("Download"), None);
        let click_page_down = Step {
            point: None,
            action: "click".into(),
            name: Some("Page down".into()),
            text: String::new(),
            reply: "r".into(),
        };
        let part = plan(&click_page_down, &[element(1, "button", "Page down")], &[]).unwrap();
        assert_eq!(
            part.line(),
            "scroll down",
            "a scroll bar's button is not named"
        );
        assert!(is_just_a_scroll("Scroll the list down."));
        assert!(is_just_a_scroll("Baja la lista un poco"));
        assert!(!is_just_a_scroll("Scroll down and open the last item"));
        assert!(!is_just_a_scroll("Abre el explorador"));
    }

    #[test]
    fn a_control_gone_is_told_apart_from_other_failures() {
        let gone = anyhow::Error::new(crate::act::Gone(
            "button \"Play\" is no longer there".into(),
        ))
        .context("clicking");
        assert!(another_way(&gone).is_some_and(|n| n.contains("read again")));
        let refused = crate::act::one_line("edit", "Subject");
        assert!(another_way(&refused).is_some_and(|n| n.contains("in one line")));
        let other = anyhow::anyhow!("the window has to be in front to type into it");
        assert_eq!(another_way(&other), None);
    }

    #[test]
    fn keys_after_a_password_field_are_not_typed_in_a_vm() {
        let list = [
            element(1, "edit", "Password"),
            element(2, "edit", "User name"),
        ];
        let step = |action: &str, name: Option<&str>, text: &str| Step {
            point: None,
            action: action.into(),
            name: name.map(str::to_string),
            text: text.into(),
            reply: "r".into(),
        };
        let done = |s: Step| plan(&s, &list, &[]).unwrap().into_done(false);
        let keys = plan(&step("keys", None, "hunter2"), &list, &[]).unwrap();
        // Ctrl+A in between does not change the field.
        let mut steps = vec![
            done(step("click", Some("Password"), "")),
            done(step("press", None, "ctrl+a")),
        ];
        assert!(keys_for_a_password(&keys, &steps));
        steps.push(done(step("click", Some("User name"), "")));
        assert!(!keys_for_a_password(&keys, &steps));
        assert!(!keys_for_a_password(&keys, &[]));
    }

    #[test]
    fn a_text_the_model_has_not_seen_is_never_typed_over() {
        let mut snapshot = UiSnapshot {
            window: window("Notes", "notes.exe"),
            elements: vec![
                element(1, "document", "Note"),
                element(2, "edit", "Search"),
                element(3, "edit", "Subject"),
                element(4, "combobox", "Font"),
            ],
            values: vec![(1, "- eggs".into()), (2, "bread".into())],
            unread: Vec::new(),
            total: 4,
            took_ms: 0,
        };
        let seen = texts(&snapshot);
        let use_on = |action: &str, name: &str| {
            let step = Step {
                point: None,
                action: action.into(),
                name: Some(name.into()),
                text: "- eggs\n- milk".into(),
                reply: "r".into(),
            };
            plan(&step, &snapshot.elements.clone(), &[]).unwrap()
        };
        let (note, search, subject, font) = (
            use_on("type", "Note"),
            use_on("type", "Search"),
            use_on("type", "Subject"),
            use_on("type", "Font"),
        );
        let add = use_on("add", "Note");
        assert_eq!(
            add.line(),
            "add \"- eggs\n- milk\" at the end of document \"Note\""
        );
        // Seen whole, or known to be empty.
        for p in [&note, &search, &subject, &font, &add] {
            assert_eq!(loses_text(p, &snapshot, &seen), None);
        }
        // Another note was opened after the step was planned.
        snapshot.values[0].1 = "Dear Ana,".into();
        assert!(loses_text(&note, &snapshot, &seen).is_some());
        assert_eq!(loses_text(&add, &snapshot, &seen), None);
        // Too long to be shown whole.
        snapshot.values[0].1 = "x".repeat(5000);
        let seen = texts(&snapshot);
        let why = loses_text(&note, &snapshot, &seen).unwrap();
        assert!(why.contains("\"add\""), "{why}");
        // No text is known: only an old search may go.
        snapshot.values.clear();
        snapshot.unread = vec![1, 2, 3];
        assert!(loses_text(&note, &snapshot, &[]).is_some());
        assert!(loses_text(&subject, &snapshot, &[]).is_some());
        for p in [&search, &font, &add] {
            assert_eq!(loses_text(p, &snapshot, &[]), None);
        }
    }

    #[test]
    fn a_send_after_adding_reads_back_the_whole_message() {
        let mut snapshot = UiSnapshot {
            window: window("Chat", "chat.exe"),
            elements: vec![element(1, "edit", "Type a message")],
            values: vec![(1, "On my way".into())],
            unread: Vec::new(),
            total: 1,
            took_ms: 0,
        };
        assert_eq!(with_added(&snapshot, 1, ", wait"), "On my way, wait");
        snapshot.values.clear();
        assert_eq!(with_added(&snapshot, 1, "Hello"), "Hello");
        // A draft may be there: what is said must not pass for all of it.
        snapshot.unread.push(1);
        assert_eq!(with_added(&snapshot, 1, "Hello"), "… Hello");
    }

    #[test]
    fn enter_after_typing_a_search_is_not_a_send() {
        let list = vec![
            element(1, "combobox", "What do you want to play?"),
            element(2, "edit", "Search or start a new chat"),
            element(3, "edit", "Type a message"),
        ];
        let enter = plan(&step("press", None, "Enter"), &list, &[]).unwrap();
        assert!(risky(&enter, Some(&list[0])).is_none());
        assert!(risky(&enter, Some(&list[1])).is_none());
        assert!(risky(&enter, Some(&list[2])).is_some());
        assert!(risky(&enter, None).is_some());
        let ctrl_enter = plan(&step("press", None, "ctrl+enter"), &list, &[]).unwrap();
        assert!(risky(&ctrl_enter, Some(&list[1])).is_some());
        assert!(is_search_field("document", "Buscar en el correo"));
        assert!(!is_search_field("edit", "Asunto"));
    }

    #[test]
    fn the_focused_field_decides_an_enter_after_keystrokes() {
        // What `uia::focused_element` gives after a shortcut opened a search and keys typed.
        let enter = plan(&step("press", None, "Enter"), &[], &[]).unwrap();
        for (kind, name) in [
            ("edit", "What do you want to play?"),
            ("edit", "¿Qué quieres reproducir?"),
            ("edit", "Address and search bar"),
            ("edit", "Barra de direcciones y de búsqueda"),
            ("combobox", "Search with Google or enter address"),
            ("edit", "Buscar un chat o iniciar uno nuevo"),
            ("edit", "cuadro de búsqueda"),
            ("edit", "Type here to search"),
            ("edit", "Search messages"),
            ("edit", "Buscar en mensajes"),
            ("edit", "Find in page"),
            ("edit", "Filter channels"),
        ] {
            let focused = element(0, kind, name);
            assert!(
                risky(&enter, Some(&focused)).is_none(),
                "{name}: Enter runs a search"
            );
        }
        for (kind, name) in [
            ("edit", "Type a message to Ana"),
            ("edit", "Escribe un mensaje"),
            ("document", "Message body"),
            ("edit", "Asunto"),
            ("edit", "Billing address"),
            // Named after who reads it.
            ("edit", "Message #research"),
            ("edit", "Message to job-search"),
            ("edit", "Type a message to Findlay"),
            ("edit", "Mensaje para #busca-empleo"),
            ("edit", "Type to group Find Friends"),
            ("edit", "Reply to the search team"),
            ("edit", "Escribe un comentario en Filtros"),
            ("combobox", "Add a comment"),
        ] {
            let focused = element(0, kind, name);
            assert!(
                risky(&enter, Some(&focused)).is_some(),
                "{name}: Enter may send"
            );
        }
    }

    #[test]
    fn a_desktop_binding_and_a_plain_drop_downs_enter_wait_for_the_user() {
        let press = |key: &str| plan(&step("press", None, key), &[], &[]).unwrap();
        for key in ["ctrl+alt+t", "ctrl+j", "ctrl+m", "ctrl+o"] {
            assert!(risky(&press(key), None).is_some(), "{key}");
        }
        let plain = element(0, "combobox", "Country");
        assert!(risky(&press("Enter"), Some(&plain)).is_some());
        let search = element(0, "combobox", "Search");
        assert!(risky(&press("Enter"), Some(&search)).is_none());
    }

    #[test]
    fn an_address_the_user_did_not_say_waits_and_code_is_never_written() {
        for text in [
            "javascript:alert(1)",
            "JaVa\tScript:alert(1)",
            "data:text/html,<b>",
            "file:///etc/passwd",
            "abre file:/home",
        ] {
            assert_eq!(
                check_address(text, text),
                Some(Address::Forbidden),
                "{text}"
            );
        }
        for (text, dest) in [
            ("https://evil.example/x", "https://evil.example/x"),
            ("evil-bank.com", "evil-bank.com"),
            ("escribe a ana@example.net.", "ana@example.net"),
            ("www.algo", "www.algo"),
            ("10.0.0.7", "10.0.0.7"),
        ] {
            assert_eq!(
                check_address(text, "entra a youtube.com"),
                Some(Address::Unasked(dest.into())),
                "{text}"
            );
        }
        assert_eq!(check_address("youtube.com", "entra a YouTube.com."), None);
        assert!(check_address("youtube.com", "entra a notyoutube.com").is_some());
        for text in [
            "hola, ¿qué tal?",
            "Here is the data: 5",
            "3.14",
            "e.g. this",
        ] {
            assert_eq!(check_address(text, "escribe"), None, "{text}");
        }
    }

    #[test]
    fn addresses_in_disguise_and_in_parts_are_seen() {
        for disguised in ["a_b.evil.example/x", "0300.0250.0.1"] {
            assert!(is_address(disguised), "{disguised}");
        }
        let unasked =
            |text: &str| matches!(check_address(text, "busca"), Some(Address::Unasked(_)));
        for text in [
            "https:\\\\evil.example",
            "evil.example\\login",
            "evil。example",
            "evil．example/x",
            "evil.example./path",
            "banco.xn--p1ai",
            "intranet:8080",
            "localhost:3000/x",
            "localhost/admin",
            "127.1/x",
            "0x7f.0.0.1",
            "0x7f000001",
            "0177.0.0.1",
            "2130706433",
            "[::1]:80",
        ] {
            assert!(unasked(text), "{text}");
        }
        for text in ["3.14", "12:30", "nota: hola", "std::vec", "1.000,5", "y/o"] {
            assert_eq!(check_address(text, "busca"), None, "{text}");
        }
        let written = |before, text| check_written(Some(before), text, "escribe");
        assert_eq!(written("javascr", "ipt:alert(1)"), Some(Address::Forbidden));
        assert_eq!(
            written("https://evil", ".example/x"),
            Some(Address::Unasked("https://evil.example/x".into()))
        );
        assert!(written("evil", ".example").is_some());
        // What was there is not asked about again.
        assert_eq!(written("see docs.example ", "and hello"), None);
    }

    #[test]
    fn typing_on_the_keyboard_is_not_joined_to_what_was_there() {
        let values = [
            (1, "https://old.example/path".to_string()),
            (2, "Gracias.".into()),
        ];
        let typed = |text: &str| Planned::Keys { text: text.into() };
        for text in ["gatos", "saludos"] {
            let before = written_after(&typed(text), &values);
            assert_eq!(before, None);
            assert_eq!(check_written(before, text, "busca gatos"), None, "{text}");
        }
        let add = Planned::Use {
            action: "add".into(),
            element: element(1, "edit", "Address"),
            text: ".evil".into(),
        };
        assert_eq!(
            written_after(&add, &values),
            Some("https://old.example/path")
        );
    }

    #[test]
    fn web_schemes_invisible_marks_and_data_in_a_document() {
        for text in [
            "http:evil",
            "https:evil",
            "HTTPS:\\evil",
            "ftp:host",
            "ev\u{ad}il.exa\u{200b}mple",
        ] {
            let found = check_address(text, "busca");
            assert!(matches!(found, Some(Address::Unasked(_))), "{text:?}");
        }
        assert_eq!(check_address("usa http: o ftp:", "busca"), None);
        for text in [
            "java\u{200b}script:alert(1)",
            "java\tscript:alert(1)",
            "  javascript: alert(1)",
            "da\nta:text/html,x",
        ] {
            assert_eq!(
                check_address(text, "busca"),
                Some(Address::Forbidden),
                "{text:?}"
            );
        }
        for text in ["Data: 23\nTotal: 4", "File: informe final"] {
            assert_eq!(check_address(text, "busca"), None, "{text:?}");
        }
    }

    #[test]
    fn a_send_to_an_address_is_not_asked_about_by_voice() {
        let typed = Planned::Keys { text: "a".into() };
        let goes = Address::Unasked("evil.example".into());
        assert!(may_ask_aloud(true, &typed, None));
        assert!(!may_ask_aloud(true, &typed, Some(&goes)));
        assert!(!may_ask_aloud(false, &typed, None));
    }

    #[test]
    fn capitals_and_blanks_around_hazlo_do_not_cut_the_task() {
        for text in [
            "hazlo abre Spotify   ",
            "  HAZLO: abre Spotify\n",
            "¡Hazlo abre Spotify  ",
        ] {
            assert_eq!(do_prefix(text).as_deref(), Some("abre Spotify"), "{text:?}");
        }
        assert_eq!(do_prefix("hazlo   ").as_deref(), Some(""));
    }

    #[test]
    fn subscriptions_donations_blocks_and_unfollows_wait() {
        for name in [
            "Cancelar suscripción",
            "Cancelar la suscripción",
            "Cancel subscription",
            "Cancel my membership",
            "Donar",
            "Donate now",
            "Bloquear",
            "Bloquearlo",
            "Block user",
            "Dejar de seguir",
            "Unfollow",
        ] {
            assert!(is_risky_name(name), "{name}");
        }
        assert!(!is_risky_name("Cancel") && !is_risky_name("Seguir"));
    }

    #[test]
    fn pasting_dragging_files_and_pronouns_wait_for_the_user() {
        let list = [
            element(1, "menuitem", "Pegar"),
            element(2, "button", "Seven"),
        ];
        let press = |key: &str| plan(&step("press", None, key), &list, &[]).unwrap();
        for key in ["ctrl+v", "ctrl+shift+v", "shift+insert"] {
            assert!(pastes(&press(key)).is_some(), "{key}");
        }
        assert!(pastes(&press("ctrl+c")).is_none());
        let mut on_paste = step("click", None, "");
        on_paste.name = Some("Pegar".into());
        assert!(pastes(&plan(&on_paste, &list, &[]).unwrap()).is_some());
        assert!(asks_to_paste("pégalo en el campo") && !asks_to_paste("escribe hola"));
        assert!(is_file(&element(0, "listitem", "a")));
        assert!(is_file(&element(0, "text", "informe.pdf")));
        assert!(!is_file(&element(0, "button", "Seven")));
        for name in [
            "Eliminarlo",
            "Envíalo",
            "Enviárselo",
            "Compartir",
            "Guardar",
            "Ejecutar",
            "Merge pull request",
            "Suscribirse",
            "Reservar",
            "Revocar acceso",
            "Share",
            "Save as",
            "Run",
            "Subscribe",
            "Book now",
            "Revoke",
        ] {
            assert!(is_risky_name(name), "{name}");
        }
        for name in ["Siguiente", "Ojos", "Abrir", "Hola"] {
            assert!(!is_risky_name(name), "{name}");
        }
        assert_eq!(modifiers_of(&press("ctrl+v")), MOD_CONTROL);
    }

    #[test]
    fn a_window_that_was_already_there_is_not_taken_for_the_app_opened() {
        assert!(!adopts(false, 5, &[4, 5]));
        assert!(adopts(true, 5, &[4, 5]));
        assert!(adopts(false, 6, &[4, 5]));
    }

    #[test]
    fn a_search_box_is_the_same_field_only_where_it_was() {
        let was = element(1, "edit", "Search");
        assert!(same_field(&was, &element(0, "edit", "Search")));
        assert!(!same_field(&was, &element(0, "edit", "Message")));
        assert!(!same_field(&was, &element(0, "button", "Search")));
        let mut moved = element(0, "edit", "Search");
        moved.rect.top += 100;
        moved.rect.bottom += 100;
        assert!(!same_field(&was, &moved));
        let mut beside = element(0, "edit", "Search");
        beside.rect.left += 10;
        beside.rect.right += 10;
        assert!(!same_field(&was, &beside));
    }

    /// Brave's address bar, as read before and after typing in it.
    #[test]
    fn a_field_that_widens_as_it_is_typed_into_is_the_same_one() {
        let name = "Barra de direcciones y de búsqueda";
        let at = |left, right| {
            let mut field = element(0, "edit", name);
            field.rect = Rect {
                left,
                top: 52,
                right,
                bottom: 80,
            };
            field
        };
        assert!(same_field(&at(220, 1051), &at(233, 1080)));
    }

    #[test]
    fn why_an_enter_is_left_to_the_user_is_said() {
        let enter = plan(&step("press", None, "Enter"), &[], &[]).unwrap();
        let search = element(0, "edit", "Search");
        let plain = element(0, "edit", "Subject");
        let held = |field, value, goes_to, kept| {
            enter_held(
                &enter,
                field,
                value,
                goes_to,
                "write x",
                true,
                FieldTraits::default,
                |_| kept,
            )
        };
        let away = Address::Unasked("example.com".into());
        let x = Some("x");
        assert_eq!(held(Some(&search), x, None, true), None);
        for (why, expected) in [
            (held(None, x, None, true), "no field was typed into"),
            (held(Some(&search), None, None, true), "cannot be read"),
            (held(Some(&search), x, Some(&away), true), "an address"),
            (held(Some(&plain), x, None, true), "search box"),
            (held(Some(&search), x, None, false), "lost the keyboard"),
        ] {
            assert!(why.is_some_and(|w| w.contains(expected)), "{why:?}");
        }
    }

    #[test]
    fn a_search_box_with_no_name_is_told_by_the_app_or_by_the_request() {
        let enter = plan(&step("press", None, "Enter"), &[], &[]).unwrap();
        let line = FieldTraits {
            search: false,
            single_line: true,
            not_password: true,
            unnamed: true,
        };
        let searches = |name, value, request: &str, traits: FieldTraits| {
            let field = element(0, "edit", name);
            enter_held(
                &enter,
                Some(&field),
                Some(value),
                None,
                request,
                true,
                || traits,
                |_| true,
            )
            .is_none()
        };
        let asked = "abre Disney Plus busca HIMYM y reproduce";
        assert!(searches("", "HIMYM", asked, line));
        assert!(searches("", "HIMYM", "busca la serie himym", line));
        let says = FieldTraits {
            search: true,
            ..FieldTraits::default()
        };
        assert!(searches("", "HIMYM", "pon HIMYM", says));
        // With a name that does not say it searches, it is asked about.
        let named = FieldTraits {
            unnamed: false,
            ..line
        };
        assert!(!searches("Titulo", "HIMYM", asked, named));
        let twice = "abre una nueva pestaña y busca Disney Plus busca HIMYM";
        assert!(searches("", "HIMYM", twice, line));
        for name in ["Message Ana", "Mensaje", "Asunto", "Correo", "Escribe algo"] {
            assert!(!searches(name, "HIMYM", asked, line), "{name}");
            assert!(!searches(name, "HIMYM", asked, says), "{name}");
        }
        // Several lines (a chat), perhaps a password, or nothing said of it.
        for traits in [
            FieldTraits {
                single_line: false,
                ..line
            },
            FieldTraits {
                not_password: false,
                ..line
            },
        ] {
            assert!(!searches("", "HIMYM", asked, traits));
        }
        // Not what was to be searched.
        assert!(!searches("", "hola", "busca a Ana y escribele hola", line));
        assert!(!searches("", "HIMYM", "escribe HIMYM", line));
        assert!(!searches("", "HIMYM otra", asked, line));
    }

    #[test]
    fn what_is_done_after_a_search_is_not_searched() {
        for (request, text) in [
            ("busca Ana y transfiérele 50", "50"),
            ("busca iPhone y compra 2", "2"),
            ("busca foto y renómbrala vacaciones", "vacaciones"),
            ("busca Ana y comenta genial", "genial"),
            ("find Ana and message hello", "hello"),
            ("busca el repo demo y bórralo", "demo"),
            ("busca Ana luego 50", "50"),
        ] {
            assert!(!asks_to_search_for(request, text), "{request}");
        }
        assert!(asks_to_search_for("search for the movie Up", "Up"));
    }

    #[test]
    fn a_risky_control_in_the_page_stops_the_guess() {
        let at = |kind, name, top: i32| {
            let mut e = element(0, kind, name);
            e.rect = Rect {
                left: 0,
                top,
                right: 10,
                bottom: top + 10,
            };
            e
        };
        let mut page = at("document", "Page", 100);
        page.rect.right = 500;
        page.rect.bottom = 500;
        let close = at("button", "Cerrar", 0);
        assert!(!shows_risk(&[page.clone(), close.clone()]));
        assert!(shows_risk(&[page, at("button", "Eliminar", 200)]));
        assert!(shows_risk(&[close]));
    }

    #[test]
    fn enter_and_risky_clicks_are_left_to_the_user() {
        let list = vec![element(3, "button", "Send"), element(1, "button", "Seven")];
        assert!(
            risky(
                &plan(&step("click", Some(3), ""), &list, &[]).unwrap(),
                None
            )
            .is_some()
        );
        assert!(
            risky(
                &plan(&step("click", Some(1), ""), &list, &[]).unwrap(),
                None
            )
            .is_none()
        );
        assert!(
            risky(
                &plan(&step("press", None, "Enter"), &list, &[]).unwrap(),
                None
            )
            .is_some()
        );
        assert!(
            risky(
                &plan(&step("press", None, "Tab"), &list, &[]).unwrap(),
                None
            )
            .is_none()
        );
        for key in [
            "ctrl+enter",
            "Delete",
            "alt+F4",
            "ctrl+w",
            "ctrl+shift+w",
            "ctrl+q",
            "ctrl+d",
            "ctrl+F4",
            "alt+s",
        ] {
            assert!(
                risky(&plan(&step("press", None, key), &list, &[]).unwrap(), None).is_some(),
                "{key}"
            );
        }
        for key in [
            "ctrl+t",
            "ctrl+n",
            "ctrl+shift+n",
            "F2",
            "alt+left",
            "alt+f",
            "ctrl+l",
            "ctrl+s",
            "F4",
            "space",
        ] {
            assert!(
                risky(&plan(&step("press", None, key), &list, &[]).unwrap(), None).is_none(),
                "{key}"
            );
        }
        assert!(
            risky(
                &plan(&step("open", None, "Notepad"), &list, &[]).unwrap(),
                None
            )
            .is_none()
        );
        // Typing is not risky by itself: it can be undone; sending it is the risky step.
        assert!(
            risky(
                &plan(&step("type", Some(3), "hola"), &list, &[]).unwrap(),
                None
            )
            .is_none()
        );
    }

    #[test]
    fn delete_is_left_to_the_user_except_in_a_text() {
        let press = |key: &str| plan(&step("press", None, key), &[], &[]).unwrap();
        let delete = press("Delete");
        assert!(super::risky(&delete, None, &|| false).is_some());
        assert!(super::risky(&delete, None, &|| true).is_none());
        // What else sends, deletes or closes is the user's wherever the focus is.
        for key in ["Enter", "ctrl+enter", "ctrl+d", "ctrl+w", "alt+F4"] {
            assert!(super::risky(&press(key), None, &|| true).is_some(), "{key}");
        }
    }

    #[test]
    fn a_button_that_says_nothing_waits() {
        let waits = |kind, name: &str| {
            let list = [element(1, kind, name)];
            let mut click = step("click", None, "");
            click.name = Some(crate::brain::step_name(&list[0]));
            risky(&plan(&click, &list, &[]).unwrap(), None).is_some()
        };
        for name in ["", " ", "\u{e74d}", "Button", "Trash"] {
            assert!(waits("button", name), "{name:?}");
        }
        // Symbols say something, and only buttons do things by themselves.
        for name in ["+", "×", "="] {
            assert!(!waits("button", name), "{name}");
        }
        for (kind, name) in [("edit", ""), ("listitem", ""), ("treeitem", "Trash")] {
            assert!(!waits(kind, name), "{kind} {name}");
        }
    }

    #[test]
    fn a_key_that_uses_a_risky_button_waits_like_a_click() {
        let mut snapshot = UiSnapshot {
            window: window("Notes", "notes.exe"),
            elements: vec![
                element(1, "button", "Save"),
                element(2, "button", "Don't save"),
                element(3, "button", "Cancel"),
            ],
            values: Vec::new(),
            unread: Vec::new(),
            total: 3,
            took_ms: 0,
        };
        // Below the title bar, whose Close is not reached by a letter.
        for e in &mut snapshot.elements {
            e.rect.top = 200;
            e.rect.bottom = 220;
        }
        snapshot.elements.push(element(4, "button", "Close"));
        let press = |key: &str| plan(&step("press", None, key), &[], &[]).unwrap();
        let used = |key: &str, focused: Option<&UiElement>, snapshot: &UiSnapshot| {
            key_uses(&press(key), focused, snapshot).map(|e| e.name.clone())
        };
        let dont_save = Some("Don't save".to_string());
        assert_eq!(used("alt+n", None, &snapshot), dont_save);
        assert_eq!(used("alt+c", None, &snapshot), None);
        assert_eq!(used("ctrl+n", None, &snapshot), None);
        assert_eq!(used("F1", None, &snapshot), None);
        // Space uses the control with the focus.
        assert_eq!(
            used("space", Some(&snapshot.elements[1]), &snapshot),
            dont_save
        );
        assert_eq!(used("space", Some(&snapshot.elements[2]), &snapshot), None);
        assert_eq!(used("space", None, &snapshot), None);
        // A box is ticked with Space too.
        let shared = element(9, "checkbox", "Compartir con todos");
        assert!(used("space", Some(&shared), &snapshot).is_some());
        // With a menu bar the letter opens a menu; Alt+S sends all the same.
        snapshot.elements.push(element(5, "menubar", ""));
        assert_eq!(used("alt+n", None, &snapshot), None);
        let mut send = element(6, "button", "Send");
        (send.rect.top, send.rect.bottom) = (200, 220);
        snapshot.elements.push(send);
        assert_eq!(used("alt+s", None, &snapshot).as_deref(), Some("Send"));
        // The focus is not known: after a key, Space waits.
        let Planned::Press { shortcut, .. } = press("space") else {
            panic!("a key")
        };
        let tab = press("Tab").into_done(false);
        let steps = std::slice::from_ref(&tab);
        assert!(blind_space(&shortcut, None, steps));
        assert!(!blind_space(&shortcut, None, &[]));
        assert!(!blind_space(
            &shortcut,
            Some(&element(1, "edit", "To")),
            steps
        ));
    }

    #[test]
    fn only_repeats_that_change_nothing_are_stuck() {
        let list = [element(1, "button", "Plus"), element(2, "text", "0")];
        let plan_of = |action: &str, name: Option<&str>, text: &str| {
            let mut s = step(action, None, text);
            s.name = name.map(str::to_string);
            plan(&s, &list, &[]).unwrap()
        };
        let plus = || plan_of("click", Some("Plus"), "");
        let done = |n: usize| (0..n).map(|_| plus().into_done(false)).collect::<Vec<_>>();
        // The display changed each time: five times are five times.
        assert!(!is_stuck(&plus(), &done(5), 0));
        // Nothing changed: the fourth is one too many.
        assert!(!is_stuck(&plus(), &done(2), 2));
        assert!(is_stuck(&plus(), &done(3), 3));
        // It worked at first, and then stopped working.
        assert!(!is_stuck(&plus(), &done(5), 2));
        assert!(is_stuck(&plus(), &done(6), 3));
        // Another step in between starts the count again.
        let mut mixed = done(3);
        mixed.push(plan_of("press", None, "Tab").into_done(false));
        assert!(!is_stuck(&plus(), &mixed, 4));
        // Where the selection is cannot be read: Down gets further, and still has an end.
        let down = || plan_of("press", None, "Down");
        let downs = |n: usize| (0..n).map(|_| down().into_done(false)).collect::<Vec<_>>();
        assert!(!is_stuck(&down(), &downs(6), 6));
        assert!(is_stuck(&down(), &downs(11), 11));
    }

    #[test]
    fn a_view_tells_what_a_step_changed() {
        let snapshot = UiSnapshot {
            window: window("Calculator", "CalculatorApp.exe"),
            elements: vec![
                element(1, "text", "Display is 0"),
                element(2, "edit", "Note"),
            ],
            values: vec![(2, "- eggs".into())],
            unread: Vec::new(),
            total: 2,
            took_ms: 0,
        };
        let before = View::of(&snapshot, None);
        assert!(View::of(&snapshot, None).same_as(&before));
        let changed = |change: &dyn Fn(&mut UiSnapshot)| {
            let mut now = snapshot.clone();
            change(&mut now);
            !View::of(&now, None).same_as(&before)
        };
        assert!(changed(&|s| s.elements[0].name = "Display is 1".into()));
        assert!(changed(&|s| s.elements[0].rect.top = 5), "scrolled");
        assert!(changed(&|s| s.values[0].1 = "- eggs\n- milk".into()));
        assert!(changed(&|s| s.window.title = "Notes".into()));
        // A canvas has no controls to compare: its picture tells.
        let map = |png: &[u8]| View::of(&snapshot, Some(png));
        assert!(map(&[1]).same_as(&map(&[1])));
        assert!(!map(&[1]).same_as(&map(&[2])));
        assert!(map(&[1]).same_as(&before));
    }

    #[test]
    fn a_wrong_turn_is_not_remembered() {
        let done = |action: &str, name: &str| DoneStep {
            line: format!("{action} button \"{name}\""),
            action: action.into(),
            kind: "button",
            name: name.into(),
            by_user: false,
        };
        let steps = vec![
            done("click", "View"),
            done("click", "Close"),
            done("click", "Open Navigation"),
            done("click", "Scientific"),
        ];
        assert_eq!(
            useful_path(&steps),
            vec![
                "click button \"Open Navigation\"",
                "click button \"Scientific\""
            ]
        );
        let escape = DoneStep {
            line: "press Escape".into(),
            action: "press".into(),
            kind: "key",
            name: "Escape".into(),
            by_user: false,
        };
        assert_eq!(
            useful_path(&[done("click", "File"), escape, done("click", "Edit")]),
            vec!["click button \"Edit\""]
        );
    }

    #[test]
    fn a_path_keeps_no_typed_text_and_a_drag_is_a_drag() {
        let list = [
            element(1, "edit", "Search"),
            element(2, "listitem", "report.txt"),
            element(3, "treeitem", "Archive"),
        ];
        let keys = plan(&step("keys", None, "my secret"), &list, &[]).unwrap();
        let mut drag = step("drag", None, "Archive");
        drag.name = Some("report.txt".into());
        let drag = plan(&drag, &list, &[]).unwrap();
        let typed = Planned::Use {
            action: "type".into(),
            element: list[0].clone(),
            text: "my secret".into(),
        };
        let steps = [
            typed.into_done(false),
            keys.into_done(true),
            drag.into_done(false),
        ];
        assert_eq!(
            useful_path(&steps),
            [
                "type into edit \"Search\"",
                TYPED_KEYS,
                "drag listitem \"report.txt\""
            ]
        );
    }

    #[test]
    fn do_it_is_asked_for_in_words() {
        assert_eq!(
            do_prefix("Hazlo: cambia a modo científico").as_deref(),
            Some("cambia a modo científico")
        );
        assert_eq!(do_prefix("hazlo").as_deref(), Some(""));
        assert_eq!(do_prefix("¡Hazlo tú!").as_deref(), Some(""));
        assert_eq!(
            do_prefix("Do it, switch to dark mode.").as_deref(),
            Some("switch to dark mode.")
        );
        assert_eq!(do_prefix("doing the dishes"), None);
        assert_eq!(do_prefix("¿dónde veo el historial?"), None);
    }

    #[test]
    fn a_spot_in_the_screenshot_is_clicked_on_screen() {
        let window = Rect {
            left: 100,
            top: 50,
            right: 1100,
            bottom: 550,
        };
        let click = |name: Option<&str>, point: Option<[u32; 2]>| Step {
            action: "click".into(),
            name: name.map(str::to_string),
            text: String::new(),
            reply: "Abro el mapa".into(),
            point,
        };
        let planned = plan_spot(&click(Some(" Map "), Some([500, 500])), &window).unwrap();
        assert_eq!(
            planned,
            Planned::ClickAt {
                x: 600,
                y: 300,
                label: "Map".into(),
                within: window,
            }
        );
        assert_eq!(planned.line(), "click \"Map\" in the screenshot");
        // Whatever the model says is there, only the user's click does it.
        assert_eq!(risky(&planned, None), Some((Some(window), None)));
        // Past the edge: the window's edge.
        let edge = plan_spot(&click(Some("Close"), Some([1000, 1000])), &window).unwrap();
        assert_eq!(edge.target().map(|r| r.center()), Some((1100, 550)));
        // A send too.
        let send = plan_spot(&click(Some("Send"), Some([900, 900])), &window).unwrap();
        let (rect, key) = risky(&send, None).expect("a send waits");
        assert_eq!(key, None);
        assert_eq!(rect, Some(window));
        assert!(is_send(&send));
        // Without saying what is there, or where, there is no click.
        assert!(plan_spot(&click(None, Some([10, 10])), &window).is_err());
        assert!(plan_spot(&click(Some("  "), Some([10, 10])), &window).is_err());
        assert!(plan_spot(&click(Some("Map"), None), &window).is_err());
        let done = plan_spot(&click(Some("Map"), Some([0, 0])), &window)
            .unwrap()
            .into_done(false);
        assert_eq!((done.action.as_str(), done.kind), ("click", "spot"));
    }

    #[test]
    fn a_step_from_a_screenshot_reads_its_spot() {
        let step: Step = serde_json::from_str(
            r#"{"reply":"Abro el mapa","action":"click","name":"Map","point":[120,880],"text":""}"#,
        )
        .unwrap();
        assert_eq!(step.point, Some([120, 880]));
        // A step from the accessibility list has none.
        let step: Step =
            serde_json::from_str(r#"{"reply":"x","action":"click","name":"Map","text":""}"#)
                .unwrap();
        assert_eq!(step.point, None);
        let prompt = crate::brain::screenshot_step_prompt(
            "open the map",
            Language::English,
            "A game",
            &["click \"Play\" in the screenshot".into()],
            &[],
            &[],
        );
        assert!(prompt.contains("\"A game\"") && prompt.contains("Task: open the map"));
        assert!(prompt.contains("1. click \"Play\" in the screenshot"));
        assert!(prompt.contains("thousandths"));
    }
}
