//! The resident app: an icon in the tray and a global hotkey.
//!
//! Two threads:
//! - **main**: takes what happens (the tray icon and its menu, the hotkey and, only while a
//!   request runs, a watch on the keyboard that catches Esc) from one queue of events;
//! - **worker**: the requests themselves (microphone, model servers, overlay). It also unloads
//!   the models after `idle_unload_minutes` without use.
//!
//! The worker reports its phase through an atomic and an event; the main thread sets the cancel
//! flags the worker checks. The calls to the desktop are in `platform`.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::agent::{Confirmation, Gate};
use crate::config::{self, CaptionSize, CaptionStyle, Config, Pace, State, data_dir};
use crate::overlay::{self, Overlay, Remote};
use crate::platform::input::{self, KeyPress, Mouse, MouseKind};
use crate::platform::shell::{self, Item, Notice, SessionChange, Tell, Tray};
use crate::platform::{process, shell::Instance};
use crate::strings::{self, Strings};
use crate::uia::{self, ForegroundWindow, Rect};
use crate::voice::{Assistant, CLICK_WINDOW, Flags, Mode, Phase};
use crate::{act, autostart, icon, logged, tts, wake};
use anyhow::{Result, bail};
use log::{error, info, warn};

/// What the main thread is told.
enum Event {
    Shell(Notice),
    /// Watch the user's input for "do it", or stop.
    Gate(bool),
    /// The user took over during "do it".
    Pause,
    /// The user's answer to a risky step (1 yes, 2 no).
    Confirm(u8),
    /// The wake-word listener heard a name (which).
    Wake,
    /// The wake-word listener stopped (`true`), or cannot listen yet and keeps trying; the reason
    /// is in `WAKE_ERROR`.
    WakeFailed(bool),
    /// Shift tapped alone during a task: listen for more.
    Interject,
    /// Shift went down alone during a task (a hold, if it stays down).
    ShiftDown,
    /// A held Shift was let go.
    ShiftUp,
    Phase,
    Escape,
    /// An answer is waiting for the user's click.
    Watch,
    /// A physical click.
    Clicked(i32, i32),
}

/// What happens after a while.
#[derive(Debug, Clone, Copy)]
enum Timer {
    Shift,
    /// How long a click after an answer is waited for.
    Click,
    /// While an answer is said after its request ended: looks whether it is done, to give Esc
    /// back.
    Voice,
}

/// Shift down this long, alone: held, not tapped.
const SHIFT_HOLD: Duration = Duration::from_millis(450);
const VOICE_CHECK: Duration = Duration::from_millis(250);
const DO_HOTKEY_ID: i32 = 2;

/// What the "do it" gate watches for: nothing, input that pauses the run, or the user's own
/// action on a risky step.
const GATE_OFF: u8 = 0;
const GATE_RUN: u8 = 1;
const GATE_CONFIRM: u8 = 2;
/// A physical mouse movement farther than this from where the run started pauses it.
const TAKE_OVER_PIXELS: i64 = 100;
const HOTKEY_ID: i32 = 1;

const ID_UNLOAD: usize = 1;
const ID_CONFIG: usize = 2;
const ID_LOGS: usize = 3;
const ID_AUTOSTART: usize = 4;
const ID_QUIT: usize = 5;
const ID_LESSONS: usize = 6;
const ID_WAKE: usize = 7;
const ID_SPEAK: usize = 8;
const ID_OBEY: usize = 9;
const ID_PREFERENCES: usize = 10;
const ID_FORGET: usize = 11;
const ID_CLEAR: usize = 12;
const ID_THINK: usize = 13;
const ID_FINISH: usize = 14;
const ID_WAKE_MEDIA: usize = 15;
/// "Language you speak": detect it, Spanish, English.
const ID_SPEECH: usize = 20;
const SPEECH_CHOICES: [&str; 2] = ["es", "en"];
/// "Voice": the voices of `tts::VOICES`, by their index.
const ID_VOICE: usize = 60;
/// "Speed of the steps": deliberate, balanced, fast.
const ID_PACE: usize = 30;
const ID_CAPTION_STYLE: usize = 40;
const ID_CAPTION_SIZE: usize = 50;
const ID_MODEL: usize = 100;

/// The main thread's queue, for the worker and the hooks.
static EVENTS: OnceLock<Sender<Event>> = OnceLock::new();
static PHASE: AtomicU8 = AtomicU8::new(Phase::Idle as u8);
/// Whether a model is in memory, for the menu's "free the memory" item.
static LOADED: AtomicBool = AtomicBool::new(false);
static GATE: AtomicU8 = AtomicU8::new(GATE_OFF);
static PAUSE_SENT: AtomicBool = AtomicBool::new(false);
/// The name or a hotkey while a request was being thought about: once it is cut short, a new one
/// starts, with the sound from then on. 0: none; else its mode (see `listen_again`).
static RELISTEN: AtomicU8 = AtomicU8::new(0);
const RELISTEN_TEACH: u8 = 1;
const RELISTEN_DO: u8 = 2;
/// Shift is down, alone so far (no other key since it went down), and since when.
static SHIFT_DOWN: AtomicBool = AtomicBool::new(false);
static SHIFT_ALONE: AtomicBool = AtomicBool::new(false);
static SHIFT_SINCE: AtomicU32 = AtomicU32::new(0);
/// Shift is being held to talk (push to talk).
static SHIFT_HELD: AtomicBool = AtomicBool::new(false);
/// A tap, not a hold: Shift up within this many milliseconds.
const SHIFT_TAP_MS: u32 = 700;
static ORIGIN_X: AtomicI32 = AtomicI32::new(0);
static ORIGIN_Y: AtomicI32 = AtomicI32::new(0);
/// The risky step's control, which the user's own click confirms; no rectangle: a key confirms.
static CONFIRM_HAS_RECT: AtomicBool = AtomicBool::new(false);
static CONFIRM_RECT: [AtomicI32; 4] = [const { AtomicI32::new(0) }; 4];
static CONFIRM_KEY: AtomicU32 = AtomicU32::new(0);

enum Job {
    Ask(Box<ForegroundWindow>, Mode),
    /// The user's physical click after an answer.
    Click(i32, i32),
    Reload,
    Unload,
    Quit,
}

/// What the main thread keeps. Borrowed briefly.
struct App {
    tray: std::rc::Rc<Tray>,
    jobs: Sender<Job>,
    flags: Arc<Flags>,
    overlay: Option<Remote>,
    config_path: PathBuf,
    icons: [Vec<u8>; 4],
    tip: String,
    wake: Arc<wake::Shared>,
    listener: Option<wake::Listener>,
}

static WAKE_ERROR: Mutex<String> = Mutex::new(String::new());

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// The keyboard watch calls on the thread that set it, this one.
    static ESC: Cell<Esc> = const { Cell::new(Esc::NEW) };
    static LOCK: Cell<Lock> = const { Cell::new(Lock { locked: false, listened: false }) };
    static TIMERS: Cell<[Option<Instant>; 3]> = const { Cell::new([None; 3]) };
    static KEYS: RefCell<Option<input::Hook>> = const { RefCell::new(None) };
    static CLICKS: RefCell<Option<input::Hook>> = const { RefCell::new(None) };
    static GATE_MOUSE: RefCell<Option<input::Hook>> = const { RefCell::new(None) };
}

/// Whether the PC is locked. Nobody is in front of it then: a voice in the room must not have
/// Wayfinder read the screen or use a window behind the lock screen.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Lock {
    locked: bool,
    /// The name was being listened for when it was locked.
    listened: bool,
}

/// What Wayfinder does when the PC is locked or unlocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnLock {
    Nothing,
    /// Drops the request that runs and lets go of the microphone.
    Stop,
    /// Listens for the name again.
    Listen,
}

impl Lock {
    /// `event` is what the session says; `listening`, whether the name is listened for now.
    fn change(&mut self, event: SessionChange, listening: bool) -> OnLock {
        match event {
            SessionChange::Locked if !self.locked => {
                *self = Lock {
                    locked: true,
                    listened: listening,
                };
                OnLock::Stop
            }
            SessionChange::Unlocked if self.locked => {
                self.locked = false;
                if self.listened {
                    OnLock::Listen
                } else {
                    OnLock::Nothing
                }
            }
            _ => OnLock::Nothing,
        }
    }
}

/// The Esc key as the keyboard hook sees it. The first press of a request cancels it, and so does
/// one that cuts an answer still being said after its request ended. That press is taken from the
/// app in front, with its repeats and its release. After it the key is the app's again, even if the
/// request takes a moment to end.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Esc {
    /// A press that was taken is still down.
    down: bool,
    /// The request that runs was already cancelled with it.
    spent: bool,
    /// When it was last pressed or repeated, in the keyboard's milliseconds.
    at: u32,
}

/// What the hook does with an Esc key event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscKey {
    /// Takes it, and what Wayfinder is doing or saying stops.
    Cancel,
    Take,
    Pass,
}

/// A key held down repeats at least this often: the longest delay offered is a second.
const ESC_REPEAT_MS: u32 = 1100;

impl Esc {
    const NEW: Esc = Esc {
        down: false,
        spent: false,
        at: 0,
    };

    /// Whether the press that was taken is still down. A release that never came (the PC was
    /// locked meanwhile) does not count as held from then on.
    fn is_held(&self, now: u32) -> bool {
        self.down && now.wrapping_sub(self.at) <= ESC_REPEAT_MS
    }

    fn key(&mut self, pressed: bool, time: u32, phase: Phase, speaking: bool) -> EscKey {
        if !pressed {
            return if std::mem::take(&mut self.down) {
                EscKey::Take
            } else {
                EscKey::Pass
            };
        }
        if self.is_held(time) {
            self.at = time;
            return EscKey::Take;
        }
        // With no request, it is Wayfinder's only while an answer is said.
        let ours = match phase {
            Phase::Idle => speaking,
            _ => !self.spent,
        };
        self.down = ours;
        self.at = time;
        if !ours {
            return EscKey::Pass;
        }
        self.spent = true;
        EscKey::Cancel
    }
}

fn with_app<T>(f: impl FnOnce(&mut App) -> T) -> Option<T> {
    APP.with(|app| app.borrow_mut().as_mut().map(f))
}

fn phase() -> Phase {
    Phase::from_u8(PHASE.load(Ordering::Relaxed))
}

pub fn run(config_path: PathBuf) -> Result<()> {
    // One Wayfinder per user session.
    let Some(_instance): Option<Instance> = shell::claim_instance()? else {
        // Started again while it runs, as when its shortcut is clicked: open the settings
        // window, as clicking an app that is already open does.
        info!("Wayfinder already runs: the settings window opens");
        return crate::settings_window::run(config_path, None);
    };

    let loaded = Config::load(&config_path);
    let config = loaded.as_ref().cloned().unwrap_or_default();
    let ui = strings::interface(&config.ui_language);

    let (events, incoming) = channel();
    let _ = EVENTS.set(events.clone());
    let tray = std::rc::Rc::new(Tray::create(Box::new(move |notice| {
        let _ = events.send(Event::Shell(notice));
    }))?);

    let (jobs, rx) = channel();
    let flags = Arc::new(Flags::default());
    let wake = Arc::new(wake::Shared::default());
    let (remote_tx, remote_rx) = channel();
    let worker = {
        let flags = flags.clone();
        let path = config_path.clone();
        let config = config.clone();
        let wake = wake.clone();
        std::thread::Builder::new()
            .name("worker".into())
            .spawn(move || work(path, config, rx, flags, wake, remote_tx))?
    };
    let overlay = remote_rx.recv().unwrap_or(None);

    let icons = [
        icon::draw(icon::IDLE, icon::SIZE),
        icon::draw(icon::LISTENING, icon::SIZE),
        icon::draw(icon::THINKING, icon::SIZE),
        icon::draw(icon::DOING, icon::SIZE),
    ];
    let tip = tooltip(&config);
    APP.with(|app| {
        *app.borrow_mut() = Some(App {
            tray: tray.clone(),
            jobs,
            flags,
            overlay,
            config_path: config_path.clone(),
            icons,
            tip,
            wake,
            listener: None,
        })
    });
    show_icon();
    // The first run, or a path gone: the settings window opens on what this PC needs.
    if loaded.is_ok() && crate::setup::is_needed(&config) {
        info!("something Wayfinder needs is missing: the setup opens");
        open_settings(Some("setup"));
    }
    if config.wake.enabled && !State::load().wake_off {
        start_wake(&config);
    }

    let hotkeys = [
        (HOTKEY_ID, &config.hotkey, "starts a request"),
        (DO_HOTKEY_ID, &config.do_hotkey, "does a task"),
    ];
    for (id, hotkey, what) in hotkeys {
        if id == DO_HOTKEY_ID && hotkey.trim().is_empty() {
            continue;
        }
        match config::parse_hotkey(hotkey) {
            Ok((modifiers, key)) => match tray.hotkey(id, modifiers, key) {
                Ok(()) => info!("ready: {hotkey} {what}"),
                Err(e) => {
                    warn!("{e:#}");
                    balloon(&config.name, &format!("{} {hotkey}", ui.hotkey_taken));
                }
            },
            Err(e) => balloon(&config.name, &format!("{}: {e:#}", ui.config_problem)),
        }
    }
    if let Err(e) = &loaded {
        balloon(&config.name, &format!("{}: {e:#}", ui.config_problem));
    }

    main_loop(&incoming);
    set_hook(false);
    set_gate_hook(false);
    if let Some(listener) = with_app(|app| app.listener.take()).flatten() {
        listener.stop();
    }
    // The worker stops the model servers; it may be waiting on one for a moment.
    let (done_tx, done_rx) = channel();
    std::thread::spawn(move || {
        let _ = worker.join();
        let _ = done_tx.send(());
    });
    if done_rx.recv_timeout(Duration::from_secs(5)).is_err() {
        warn!("the worker did not stop in time; the servers end with Wayfinder");
    }
    info!("bye");
    Ok(())
}

/// Handles events and timers until Wayfinder is told to close.
fn main_loop(incoming: &Receiver<Event>) {
    loop {
        let due = TIMERS.get().into_iter().flatten().min();
        let got = match due {
            Some(due) => incoming.recv_timeout(due.saturating_duration_since(Instant::now())),
            None => incoming.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match got {
            Ok(Event::Shell(Notice::Told(Tell::Quit))) => break quit(),
            Ok(event) => {
                if !handle(event) {
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        for timer in [Timer::Shift, Timer::Click, Timer::Voice] {
            if TIMERS.get()[timer as usize].is_some_and(|at| Instant::now() >= at) {
                set_timer(timer, None);
                on_timer(timer);
            }
        }
    }
}

fn set_timer(timer: Timer, after: Option<Duration>) {
    let mut timers = TIMERS.get();
    timers[timer as usize] = after.map(|a| Instant::now() + a);
    TIMERS.set(timers);
}

/// One event; `false` when Wayfinder is closing.
fn handle(event: Event) -> bool {
    match event {
        Event::Shell(Notice::Hotkey(id)) => on_hotkey(if id == DO_HOTKEY_ID {
            Mode::Do
        } else {
            Mode::Teach
        }),
        Event::Shell(Notice::TrayClicked) => return !show_menu(),
        Event::Shell(Notice::Session(change)) => on_session_change(change),
        Event::Shell(Notice::Told(Tell::Settings(caption))) => on_settings_saved(caption),
        Event::Shell(Notice::Told(Tell::Quit)) => {
            quit();
            return false;
        }
        Event::Gate(on) => set_gate_hook(on),
        Event::Pause => {
            if phase() == Phase::Doing {
                info!("the user took over: paused");
                with_app(|app| {
                    app.flags.paused.store(true, Ordering::Relaxed);
                });
            }
        }
        Event::Confirm(answer) => {
            with_app(|app| app.flags.confirm.store(answer, Ordering::Relaxed));
        }
        Event::Interject => {
            if phase() == Phase::Doing {
                info!("Shift: listening");
                talk_during_task();
            } else {
                info!("Shift: no task is running to talk to");
            }
        }
        Event::ShiftDown => set_timer(Timer::Shift, Some(SHIFT_HOLD)),
        Event::ShiftUp => {
            info!("Shift let go");
            with_app(|app| {
                app.flags.holding.store(false, Ordering::Relaxed);
                app.flags.stop_listening.store(true, Ordering::Relaxed);
            });
        }
        Event::Wake => on_wake(),
        Event::WakeFailed(ended) => {
            if ended {
                with_app(|app| app.listener.take());
            }
            let reason = WAKE_ERROR.lock().unwrap().clone();
            if let Some(path) = with_app(|app| app.config_path.clone()) {
                let config = Config::load(&path).unwrap_or_default();
                let ui = strings::interface(&config.ui_language);
                let what = if ended {
                    ui.wake_failed
                } else {
                    ui.wake_waiting
                };
                balloon(&config.name, &format!("{what}: {reason}"));
            }
        }
        Event::Phase => on_phase(),
        Event::Escape => on_escape(),
        Event::Watch => watch_clicks(true),
        Event::Clicked(x, y) => {
            watch_clicks(false);
            with_app(|app| app.jobs.send(Job::Click(x, y)));
        }
    }
    true
}

fn on_timer(timer: Timer) {
    match timer {
        Timer::Shift => {
            if SHIFT_DOWN.load(Ordering::Relaxed)
                && SHIFT_ALONE.load(Ordering::Relaxed)
                && phase() == Phase::Doing
            {
                SHIFT_HELD.store(true, Ordering::Relaxed);
                info!("Shift held: listening until it is let go");
                with_app(|app| app.flags.holding.store(true, Ordering::Relaxed));
                talk_during_task();
            }
        }
        Timer::Click => watch_clicks(false),
        Timer::Voice => watch_escape(),
    }
}

/// Asks the Wayfinder already running in this session to close, as its menu's Quit does.
pub fn quit_running() -> Result<()> {
    shell::tell_running(Tell::Quit)
}

/// Closes the Wayfinder running in this session, if there is one, and waits until its process has
/// ended: it holds the one-per-session claim while it stops its servers, and a Wayfinder started
/// before the end of that would take it for one still running.
pub fn quit_and_wait(limit: Duration) -> Result<()> {
    let Some(pid) = shell::running_instance()? else {
        return Ok(());
    };
    // Opened before it is asked to close: afterwards its number could be another program's.
    let running = process::Handle::open(pid)?;
    quit_running()?;
    if !running.ended_within(limit) {
        bail!("Wayfinder did not close within {} s", limit.as_secs());
    }
    Ok(())
}

/// The PC was locked or unlocked (see `Lock`).
fn on_session_change(event: SessionChange) {
    let listening = with_app(|app| app.listener.is_some()).unwrap_or(false);
    let mut lock = LOCK.get();
    let what = lock.change(event, listening);
    LOCK.set(lock);
    match what {
        OnLock::Stop => {
            info!("the PC was locked: nothing is done or listened for until it is unlocked");
            drop_request();
            watch_clicks(false);
            // Waits until it has let go of the microphone and of the sound it kept. One that was
            // still trying to open it does not try again.
            if let Some(listener) = with_app(|app| app.listener.take()).flatten() {
                listener.stop();
            }
        }
        OnLock::Listen => {
            info!("the PC was unlocked: listening for the name again");
            if let Some(path) = with_app(|app| app.config_path.clone()) {
                start_wake(&Config::load(&path).unwrap_or_default());
            }
        }
        OnLock::Nothing => {}
    }
}

/// Starts a request about the foreground window; false when there is no window to work on.
fn start_request(mode: Mode) -> bool {
    if LOCK.get().locked {
        return false; // a name heard just before
    }
    let window = match uia::foreground_window() {
        Ok(w) => w,
        Err(e) => {
            warn!("no window to work on: {e:#}");
            return false;
        }
    };
    // A click from here on is not about the previous answer.
    watch_clicks(false);
    PHASE.store(Phase::Listening as u8, Ordering::Relaxed);
    ESC.set(Esc {
        spent: false,
        ..ESC.get()
    });
    with_app(|app| {
        app.flags.reset();
        let _ = app.jobs.send(Job::Ask(Box::new(window), mode));
    });
    on_phase();
    true
}

/// A name was heard. When nothing is going on (or an answer is being said) it starts a request.
/// During a task it is Shift: what is said next goes to the task, which keeps its thread ("que
/// sea otra en lugar de esa" changes only that); during a pause it is a new request, or "go
/// on". While it thinks about a request, that one is cut short and it listens again.
fn on_wake() {
    let heard = match phase() {
        Phase::Idle => start_request(Mode::Teach),
        Phase::Doing if is_cancelled() => {
            listen_again(Mode::Teach);
            true
        }
        Phase::Doing => {
            let paused = with_app(|app| app.flags.paused.load(Ordering::Relaxed)).unwrap_or(false);
            if paused {
                talk_after_pause();
            } else {
                info!("the name during the task: listening");
                talk_during_task();
            }
            true
        }
        Phase::Thinking => {
            listen_again(Mode::Teach);
            true
        }
        Phase::Listening => false,
    };
    if !heard {
        with_app(|app| app.wake.close_tap());
    }
}

/// Whether the request that runs was cancelled and is only about to end.
fn is_cancelled() -> bool {
    with_app(|app| app.flags.cancel.load(Ordering::Relaxed)).unwrap_or(false)
}

/// The name or a hotkey while a request is being thought about: that one is cut short, and a new
/// one starts as soon as it has ended.
fn listen_again(mode: Mode) {
    info!("called while thinking: that request is cut short, listening again");
    tts::stop();
    let next = match mode {
        Mode::Teach => RELISTEN_TEACH,
        Mode::Do => RELISTEN_DO,
    };
    RELISTEN.store(next, Ordering::Relaxed);
    with_app(|app| {
        app.wake.want_tap();
        // One already dropped with Esc is not kept for the next request to refer to.
        if !app.flags.cancel.load(Ordering::Relaxed) {
            app.flags.cut.store(true, Ordering::Relaxed);
        }
        app.flags.cancel.store(true, Ordering::Relaxed);
    });
}

/// Shift, or the name, during a running task: the task listens, and what is said is added to it
/// ("para" stops it). Whatever Wayfinder is saying stops: the user has the turn, and the
/// microphone would hear both.
fn talk_during_task() {
    tts::stop();
    with_app(|app| {
        app.wake.want_tap();
        app.flags.interject.store(true, Ordering::Relaxed);
    });
}

/// The name or the hotkey during a paused task: the task listens, and what is said replaces it,
/// unless it is "go on" ("sigue") or "stop".
fn talk_after_pause() {
    info!("listening during the pause: a new request, or \"go on\"");
    tts::stop();
    remember_origin();
    with_app(|app| {
        app.wake.want_tap();
        app.flags.restart.store(true, Ordering::Relaxed);
        app.flags.interject.store(true, Ordering::Relaxed);
    });
}

fn start_wake(config: &Config) {
    let Some(shared) = with_app(|app| app.wake.clone()) else {
        return;
    };
    let started = wake::Listener::start(
        config,
        shared,
        |_| post(Event::Wake),
        |reason, ended| {
            *WAKE_ERROR.lock().unwrap() = reason;
            post(Event::WakeFailed(ended));
        },
    );
    match started {
        Ok((listener, _)) => {
            with_app(|app| app.listener = Some(listener));
        }
        Err(e) => {
            let ui = strings::interface(&config.ui_language);
            balloon(&config.name, &format!("{}: {e:#}", ui.wake_failed));
        }
    }
}

fn on_hotkey(mode: Mode) {
    match phase() {
        Phase::Idle => {
            start_request(mode);
        }
        // The hotkey again: the request is complete.
        Phase::Listening => {
            with_app(|app| app.flags.stop_listening.store(true, Ordering::Relaxed));
        }
        // Not what was wanted, or taking too long: the same as the name.
        Phase::Thinking => listen_again(mode),
        Phase::Doing if is_cancelled() => listen_again(mode),
        // While doing a task, the hotkey pauses it; during a pause it listens, as the name does.
        Phase::Doing => {
            let paused = with_app(|app| app.flags.paused.load(Ordering::Relaxed)).unwrap_or(false);
            if paused {
                talk_after_pause();
            } else {
                PAUSE_SENT.store(true, Ordering::Relaxed);
                info!("paused by the hotkey");
                with_app(|app| {
                    app.flags.paused.store(true, Ordering::Relaxed);
                });
            }
        }
    }
}

/// The "do it" gate, as the worker sees it.
struct AppGate;

impl Gate for AppGate {
    fn watch(&self, on: bool) {
        if on {
            remember_origin();
            GATE.store(GATE_RUN, Ordering::Relaxed);
        } else {
            GATE.store(GATE_OFF, Ordering::Relaxed);
        }
        post(Event::Gate(on));
    }

    fn confirm(&self, flags: &Flags, rect: Option<Rect>, key: Option<u16>) -> Confirmation {
        flags.confirm.store(0, Ordering::Relaxed);
        CONFIRM_HAS_RECT.store(rect.is_some(), Ordering::Relaxed);
        if let Some(r) = rect {
            for (slot, value) in CONFIRM_RECT.iter().zip([r.left, r.top, r.right, r.bottom]) {
                slot.store(value, Ordering::Relaxed);
            }
        }
        CONFIRM_KEY.store(u32::from(key.unwrap_or(0)), Ordering::Relaxed);
        GATE.store(GATE_CONFIRM, Ordering::Relaxed);
        let since = Instant::now();
        let answer = loop {
            match flags.confirm.load(Ordering::Relaxed) {
                1 => break Confirmation::Done,
                2 => break Confirmation::No,
                _ => {}
            }
            if flags.cancel.load(Ordering::Relaxed) {
                break Confirmation::No;
            }
            if flags.interject.load(Ordering::Relaxed) {
                break Confirmation::Talk;
            }
            if since.elapsed() > CONFIRM_LIMIT {
                break Confirmation::TimedOut;
            }
            std::thread::sleep(Duration::from_millis(30));
        };
        remember_origin();
        GATE.store(GATE_RUN, Ordering::Relaxed);
        answer
    }
}

/// How long a risky step waits for the user.
pub(crate) const CONFIRM_LIMIT: Duration = Duration::from_secs(60);

/// Where the pointer is now: moving it farther than `TAKE_OVER_PIXELS` from here pauses the run.
fn remember_origin() {
    let (x, y) = input::pointer().unwrap_or_default();
    ORIGIN_X.store(x, Ordering::Relaxed);
    ORIGIN_Y.store(y, Ordering::Relaxed);
    PAUSE_SENT.store(false, Ordering::Relaxed);
}

/// Puts a watch in place, or takes it away. False when there is none after.
fn set_watch(
    slot: &'static std::thread::LocalKey<RefCell<Option<input::Hook>>>,
    on: bool,
    watch: impl FnOnce() -> Result<input::Hook>,
    failed: &str,
) -> bool {
    slot.with_borrow_mut(|hook| {
        if on && hook.is_none() {
            match watch() {
                Ok(new) => *hook = Some(new),
                Err(e) => warn!("{failed}: {e:#}"),
            }
        } else if !on {
            *hook = None;
        }
        hook.is_some()
    })
}

fn set_gate_hook(on: bool) {
    set_watch(
        &GATE_MOUSE,
        on,
        || input::watch_mouse(gate_mouse),
        "the mouse will not pause tasks",
    );
}

fn post(event: Event) {
    if let Some(events) = EVENTS.get() {
        let _ = events.send(event);
    }
}

/// The user taking over: a physical click, wheel, or a real movement of the mouse pauses a task.
/// On a risky step, the user's own left click on the control confirms it (and goes through to
/// the app); any other click is a no. Input sent by programs is never seen as the user's.
fn gate_mouse(mouse: Mouse) {
    let button = matches!(mouse.kind, MouseKind::LeftDown | MouseKind::OtherDown);
    if mouse.injected {
        // Wayfinder's own fallback click moved the pointer: measure the user's moves from there.
        if mouse.kind == MouseKind::Move {
            ORIGIN_X.store(mouse.x, Ordering::Relaxed);
            ORIGIN_Y.store(mouse.y, Ordering::Relaxed);
        }
        return;
    }
    // Shift held through a click or the wheel was not a tap.
    let wheel = mouse.kind == MouseKind::Wheel;
    if button || wheel {
        SHIFT_ALONE.store(false, Ordering::Relaxed);
    }
    match GATE.load(Ordering::Relaxed) {
        GATE_RUN => {
            let moved = mouse.kind == MouseKind::Move && {
                let dx = i64::from(mouse.x - ORIGIN_X.load(Ordering::Relaxed));
                let dy = i64::from(mouse.y - ORIGIN_Y.load(Ordering::Relaxed));
                dx * dx + dy * dy > TAKE_OVER_PIXELS * TAKE_OVER_PIXELS
            };
            if (button || wheel || moved) && !PAUSE_SENT.swap(true, Ordering::Relaxed) {
                post(Event::Pause);
            }
        }
        GATE_CONFIRM if button => {
            let r = &CONFIRM_RECT;
            let inside = CONFIRM_HAS_RECT.load(Ordering::Relaxed)
                && mouse.x >= r[0].load(Ordering::Relaxed)
                && mouse.y >= r[1].load(Ordering::Relaxed)
                && mouse.x <= r[2].load(Ordering::Relaxed)
                && mouse.y <= r[3].load(Ordering::Relaxed);
            let yes = mouse.kind == MouseKind::LeftDown && inside;
            post(Event::Confirm(if yes { 1 } else { 2 }));
        }
        _ => {}
    }
}

/// Who sent a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyFrom {
    Keyboard,
    /// A program that is not Wayfinder: one that remaps the keyboard, the on-screen keyboard, a
    /// remote desktop. What the user does goes through it, so it counts as theirs, except to
    /// confirm a risky step.
    Program,
    /// Wayfinder itself (see `act::OWN_INPUT`).
    Wayfinder,
}

fn key_from(injected: bool, mark: usize) -> KeyFrom {
    match (injected, mark) {
        (true, act::OWN_INPUT) => KeyFrom::Wayfinder,
        (true, _) => KeyFrom::Program,
        (false, _) => KeyFrom::Keyboard,
    }
}

/// What a key is to a risky step that waits for `wanted` (0: for a click): that key confirms it
/// and any other is a no. The right key from a program is neither: only the user's own hand on
/// the keyboard confirms.
fn key_confirms(vk: u32, wanted: u32, from: KeyFrom) -> Option<bool> {
    let right = wanted != 0 && vk == wanted;
    match from {
        KeyFrom::Program | KeyFrom::Wayfinder if right => None,
        _ => Some(right),
    }
}

/// Shift pressed and let go alone, quickly, while a task runs: the user has something to say.
/// Shift with another key (a capital letter, Shift+click) is not a tap.
fn shift_tap(vk: u32, down: bool, time: u32) {
    let is_shift = matches!(vk, 0x10 | 0xA0 | 0xA1);
    if !is_shift {
        if down {
            SHIFT_ALONE.store(false, Ordering::Relaxed);
        }
        return;
    }
    // While a task runs, and while it waits for the user to confirm a risky step.
    let gate = GATE.load(Ordering::Relaxed);
    let in_task = gate == GATE_RUN || gate == GATE_CONFIRM;
    if down {
        // Held keys repeat: only the first press counts.
        if !SHIFT_DOWN.swap(true, Ordering::Relaxed) {
            SHIFT_ALONE.store(true, Ordering::Relaxed);
            SHIFT_SINCE.store(time, Ordering::Relaxed);
            if in_task {
                post(Event::ShiftDown);
            }
        }
        return;
    }
    SHIFT_DOWN.store(false, Ordering::Relaxed);
    // Let go after holding it to talk: what was said is complete.
    if SHIFT_HELD.swap(false, Ordering::Relaxed) {
        SHIFT_ALONE.store(false, Ordering::Relaxed);
        post(Event::ShiftUp);
        return;
    }
    let quick = time.wrapping_sub(SHIFT_SINCE.load(Ordering::Relaxed)) <= SHIFT_TAP_MS;
    if SHIFT_ALONE.swap(false, Ordering::Relaxed) && quick && in_task {
        post(Event::Interject);
    }
}

/// A key of the user's during "do it": a key on its own pauses the task (a shortcut with Ctrl, Alt
/// or Win does not, so the hotkeys work); on a risky step it answers it (see `key_confirms`).
fn gate_key(vk: u32, from: KeyFrom) {
    const MODIFIERS: [u16; 9] = [0x10, 0x11, 0x12, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5];
    if MODIFIERS.contains(&(vk as u16)) || vk == 0x5B || vk == 0x5C {
        return;
    }
    let down = |vk: u16| input::is_down(vk);
    match GATE.load(Ordering::Relaxed) {
        GATE_RUN => {
            let shortcut = down(0x11) || down(0x12) || down(0x5B) || down(0x5C);
            if !shortcut && !PAUSE_SENT.swap(true, Ordering::Relaxed) {
                post(Event::Pause);
            }
        }
        GATE_CONFIRM => {
            let wanted = CONFIRM_KEY.load(Ordering::Relaxed);
            if let Some(yes) = key_confirms(vk, wanted, from) {
                post(Event::Confirm(if yes { 1 } else { 2 }));
            }
        }
        _ => {}
    }
}

/// Watches the keyboard while a request runs, while its answer is still being said, which goes on
/// after the request ended, and until the Esc that stopped something is let go: held down, it
/// repeats. The rest of the time no key goes through Wayfinder.
fn watch_escape() {
    let phase = phase();
    let held = ESC.get().is_held(ticks());
    let watch = phase != Phase::Idle || tts::speaking() || held;
    set_hook(watch);
    set_timer(
        Timer::Voice,
        (phase == Phase::Idle && watch).then_some(VOICE_CHECK),
    );
}

/// Milliseconds on the keyboard's clock: the system's time since it started.
fn ticks() -> u32 {
    // SAFETY: `clock_gettime` fills the struct it is given.
    let t = unsafe {
        let mut t: libc::timespec = std::mem::zeroed();
        libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t);
        t
    };
    // It goes around, as the keyboard's does.
    (t.tv_sec as u64 * 1000 + t.tv_nsec as u64 / 1_000_000) as u32
}

/// The icon follows the phase, and so does who gets Esc.
fn on_phase() {
    let phase = phase();
    watch_escape();
    with_app(|app| {
        app.wake.set_busy(phase != Phase::Idle);
        app.wake.set_recording(phase == Phase::Listening);
    });
    if phase == Phase::Idle {
        let mode = match RELISTEN.swap(0, Ordering::Relaxed) {
            RELISTEN_TEACH => Some(Mode::Teach),
            RELISTEN_DO => Some(Mode::Do),
            _ => None,
        };
        if let Some(mode) = mode
            && start_request(mode)
        {
            return;
        }
    }
    show_icon();
}

fn on_escape() {
    if phase() == Phase::Idle {
        info!("Esc: the voice is cut short");
    } else {
        info!("Esc: request cancelled");
    }
    drop_request();
}

/// Cancels the request that runs, if any, says no more of an answer and clears the screen.
fn drop_request() {
    tts::stop();
    RELISTEN.store(0, Ordering::Relaxed);
    with_app(|app| {
        app.flags.cancel.store(true, Ordering::Relaxed);
        if let Some(overlay) = &app.overlay {
            overlay.hide();
        }
    });
}

fn set_hook(on: bool) {
    let watching = KEYS.with_borrow(|k| k.is_some());
    if on && !watching {
        // What was seen before the watch was last taken off is no longer so.
        SHIFT_DOWN.store(input::is_down(act::VK_SHIFT.0), Ordering::Relaxed);
        SHIFT_ALONE.store(false, Ordering::Relaxed);
        SHIFT_HELD.store(false, Ordering::Relaxed);
    }
    set_watch(
        &KEYS,
        on,
        || input::watch_keyboard(on_key),
        "Esc will not cancel",
    );
}

/// While an answer waits for feedback, the next physical left click is reported to the worker;
/// the watch is removed after that click or after `CLICK_WINDOW`.
fn watch_clicks(on: bool) {
    let watching = set_watch(
        &CLICKS,
        on,
        || input::watch_mouse(on_click),
        "clicks will not teach",
    );
    set_timer(Timer::Click, watching.then_some(CLICK_WINDOW));
}

/// Reports a physical left click. Clicks sent by programs (Wayfinder's own included) are not
/// feedback and pass unseen.
fn on_click(mouse: Mouse) {
    if mouse.kind == MouseKind::LeftDown && !mouse.injected {
        post(Event::Clicked(mouse.x, mouse.y));
    }
}

/// Takes the Esc that is Wayfinder's (see `Esc`) and tells the main thread. Wayfinder's own keys
/// pass through unseen; those of other programs count as the user's (see `KeyFrom`).
fn on_key(press: KeyPress) -> bool {
    let from = key_from(press.injected, press.mark);
    let users = from != KeyFrom::Wayfinder;
    let vk = u32::from(press.key);
    let escape = press.key == act::VK_ESCAPE.0;
    if users && !escape && press.down {
        gate_key(vk, from);
    }
    if users {
        shift_tap(vk, press.down, press.time);
    }
    if escape && users {
        let mut esc = ESC.get();
        let what = esc.key(press.down, press.time, phase(), tts::speaking());
        ESC.set(esc);
        if what == EscKey::Cancel {
            post(Event::Escape);
        }
        return what != EscKey::Pass;
    }
    false
}

/// Shows the tray's menu and does what is chosen; `true` when that was Quit.
fn show_menu() -> bool {
    let Some((config_path, tray)) = with_app(|app| (app.config_path.clone(), app.tray.clone()))
    else {
        return false;
    };
    let config = Config::load(&config_path).unwrap_or_default();
    let ui = strings::interface(&config.ui_language);
    let choices = config.model_choices();
    let current = State::load().model_index(&choices);
    let autostart_on = autostart::is_enabled();
    let listening = with_app(|app| app.listener.is_some()).unwrap_or(false);

    let mut menu = Vec::new();
    let entry = |id: usize, label: &str, checked: bool| Item::Entry {
        id,
        label: label.to_string(),
        checked,
        enabled: true,
    };
    let greyed = |id: usize, label: &str| Item::Entry {
        id,
        label: label.to_string(),
        checked: false,
        enabled: false,
    };
    let submenu = |label: &str, items: Vec<Item>| Item::Submenu {
        label: label.to_string(),
        items,
    };
    menu.push(greyed(0, &format!("{} — {}", config.name, config.hotkey)));
    menu.push(Item::Separator);
    let models = choices
        .iter()
        .enumerate()
        .map(|(i, choice)| entry(ID_MODEL + i, &choice.name, i == current))
        .collect();
    menu.push(submenu(ui.model, models));
    let state = State::load();
    let language = state.language(&config.ui_language);
    let languages = SPEECH_CHOICES
        .iter()
        .enumerate()
        .map(|(i, code)| {
            let label = if *code == "es" { "Español" } else { "English" };
            entry(ID_SPEECH + i, label, language.code() == *code)
        })
        .collect();
    menu.push(submenu(ui.speech_language, languages));
    if config.voice.speak {
        let current = tts::voice_for(language, &config.voice, &state).1;
        let mut online = false;
        let mut voices = Vec::new();
        for (i, voice) in tts::VOICES.iter().enumerate() {
            if voice.lang != language {
                continue;
            }
            if voice.online && !online {
                online = true;
                voices.push(Item::Separator);
            }
            let gender = if voice.female { ui.female } else { ui.male };
            let label = if voice.online {
                format!("{} — {gender}, {}", voice.name, ui.online)
            } else {
                format!("{} — {gender}", voice.name)
            };
            voices.push(entry(ID_VOICE + i, &label, current == voice.id));
        }
        menu.push(submenu(ui.voice, voices));
    }
    let paces = Pace::ALL
        .iter()
        .enumerate()
        .map(|(i, choice)| entry(ID_PACE + i, ui.paces[i], state.pace == *choice))
        .collect();
    menu.push(submenu(ui.action_speed, paces));
    let mut captions: Vec<Item> = CaptionStyle::ALL
        .iter()
        .enumerate()
        .map(|(i, style)| {
            entry(
                ID_CAPTION_STYLE + i,
                ui.caption_styles[i],
                state.caption_style == *style,
            )
        })
        .collect();
    captions.push(Item::Separator);
    captions.extend(CaptionSize::ALL.iter().enumerate().map(|(i, size)| {
        entry(
            ID_CAPTION_SIZE + i,
            ui.caption_sizes[i],
            state.caption_size == *size,
        )
    }));
    menu.push(submenu(ui.caption, captions));
    menu.push(if LOADED.load(Ordering::Relaxed) {
        entry(ID_UNLOAD, ui.unload, false)
    } else {
        greyed(ID_UNLOAD, ui.unload)
    });
    menu.push(Item::Separator);
    menu.push(entry(ID_CONFIG, ui.open_config, false));
    menu.push(entry(ID_LOGS, ui.open_logs, false));
    menu.push(entry(ID_LESSONS, ui.open_lessons, false));
    menu.push(entry(ID_PREFERENCES, ui.open_preferences, false));
    menu.push(entry(ID_FORGET, ui.forget_preferences, false));
    menu.push(entry(ID_CLEAR, ui.clear_drawings, false));
    if config.wake.enabled {
        let names: Vec<String> = config
            .wake
            .words
            .iter()
            .map(|w| format!("“{}”", wake::display_name(w)))
            .collect();
        menu.push(entry(
            ID_WAKE,
            &format!("{} {}", ui.listen_for, names.join(" / ")),
            listening,
        ));
        if listening {
            menu.push(entry(
                ID_WAKE_MEDIA,
                ui.wake_during_media,
                !state.wake_media_off,
            ));
        }
    }
    if config.voice.speak {
        menu.push(entry(ID_SPEAK, ui.speak_answers, !state.speak_off));
    }
    menu.push(entry(ID_OBEY, ui.obey, !state.obey_off));
    // Only when the settings let the model think at all.
    if config.do_thinking {
        menu.push(entry(ID_THINK, ui.think_steps, !state.quick_steps));
    }
    menu.push(entry(
        ID_FINISH,
        ui.finish_unchecked,
        state.finish_unchecked,
    ));
    menu.push(entry(ID_AUTOSTART, ui.autostart, autostart_on));
    menu.push(Item::Separator);
    menu.push(entry(ID_QUIT, ui.quit, false));

    let chosen = tray.menu(&menu);

    match chosen {
        0 => {}
        ID_UNLOAD => {
            with_app(|app| app.jobs.send(Job::Unload));
        }
        ID_CONFIG => open_settings(None),
        ID_LOGS => {
            if let Ok(dir) = data_dir() {
                let logs = dir.join("logs");
                let _ = std::fs::create_dir_all(&logs);
                open(&logs);
            }
        }
        ID_LESSONS => {
            if let Ok(path) = crate::lessons::Lessons::path() {
                if !path.exists() {
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    let _ = std::fs::write(&path, "[]\n");
                }
                open(&path);
            }
        }
        ID_PREFERENCES => open_settings(Some("preferences")),
        ID_FORGET => match crate::preferences::forget() {
            Ok(()) => info!("the preferences were emptied from the menu"),
            Err(e) => warn!("could not empty the preferences: {e:#}"),
        },
        ID_CLEAR => {
            with_app(|app| {
                if let Some(overlay) = &app.overlay {
                    overlay.hide();
                }
            });
        }
        ID_AUTOSTART => {
            if let Err(e) = autostart::set(!autostart_on) {
                warn!("start with Windows: {e:#}");
            }
        }
        ID_WAKE => {
            if listening {
                if let Some(listener) = with_app(|app| app.listener.take()).flatten() {
                    listener.stop();
                }
                info!("wake word off");
            } else {
                start_wake(&config);
            }
            let state = State {
                wake_off: listening,
                ..State::load()
            };
            if let Err(e) = state.save() {
                warn!("could not save the wake word's state: {e:#}");
            }
        }
        ID_WAKE_MEDIA => {
            // The listener reads it every few seconds: nothing to restart.
            let state = State::load();
            let wake_media_off = !state.wake_media_off;
            info!(
                "listening for the name while media plays: {}",
                if wake_media_off { "off" } else { "on" }
            );
            if let Err(e) = (State {
                wake_media_off,
                ..state
            })
            .save()
            {
                warn!("could not save the menu's state: {e:#}");
            }
        }
        ID_SPEAK => {
            let state = State::load();
            let speak_off = !state.speak_off;
            if speak_off {
                tts::stop();
            }
            info!("spoken answers {}", if speak_off { "off" } else { "on" });
            if let Err(e) = (State { speak_off, ..state }).save() {
                warn!("could not save the voice's state: {e:#}");
            }
        }
        ID_THINK => {
            let state = State::load();
            let quick_steps = !state.quick_steps;
            info!(
                "thinking before each step: {}",
                if quick_steps { "off" } else { "on" }
            );
            if let Err(e) = (State {
                quick_steps,
                ..state
            })
            .save()
            {
                warn!("could not save the menu's state: {e:#}");
            }
        }
        ID_FINISH => {
            let state = State::load();
            let finish_unchecked = !state.finish_unchecked;
            info!(
                "finishing without checking the result: {}",
                if finish_unchecked { "on" } else { "off" }
            );
            if let Err(e) = (State {
                finish_unchecked,
                ..state
            })
            .save()
            {
                warn!("could not save the menu's state: {e:#}");
            }
        }
        ID_OBEY => {
            let state = State::load();
            let obey_off = !state.obey_off;
            info!(
                "doing what is asked without \"do it\": {}",
                if obey_off { "off" } else { "on" }
            );
            if let Err(e) = (State { obey_off, ..state }).save() {
                warn!("could not save the menu's state: {e:#}");
            }
        }
        ID_QUIT => {
            quit();
            return true;
        }
        id if (ID_VOICE..ID_VOICE + tts::VOICES.len()).contains(&id) => {
            let voice = &tts::VOICES[id - ID_VOICE];
            info!("voice for {:?}: {}", voice.lang, voice.id);
            let mut state = State::load();
            match voice.lang {
                crate::brain::Language::Spanish => state.voice_es = voice.id.to_string(),
                crate::brain::Language::English => state.voice_en = voice.id.to_string(),
            }
            if let Err(e) = state.save() {
                warn!("could not save the voice: {e:#}");
            }
        }
        id if (ID_SPEECH..ID_SPEECH + SPEECH_CHOICES.len()).contains(&id) => {
            let code = SPEECH_CHOICES[id - ID_SPEECH];
            info!("language: {code} (menu, listening, replies and voice)");
            let state = State {
                speech_language: code.to_string(),
                ..State::load()
            };
            if let Err(e) = state.save() {
                warn!("could not save the spoken language: {e:#}");
            }
        }
        id if (ID_CAPTION_STYLE..ID_CAPTION_STYLE + CaptionStyle::ALL.len()).contains(&id)
            || (ID_CAPTION_SIZE..ID_CAPTION_SIZE + CaptionSize::ALL.len()).contains(&id) =>
        {
            let mut state = State::load();
            if id >= ID_CAPTION_SIZE {
                state.caption_size = CaptionSize::ALL[id - ID_CAPTION_SIZE];
            } else {
                state.caption_style = CaptionStyle::ALL[id - ID_CAPTION_STYLE];
            }
            info!(
                "caption: {:?}, {:?}",
                state.caption_style, state.caption_size
            );
            if let Err(e) = state.save() {
                warn!("could not save the caption's look: {e:#}");
            }
            let caption = overlay::Caption {
                style: state.caption_style,
                size: state.caption_size,
            };
            if let Some(remote) = with_app(|app| app.overlay.clone()).flatten() {
                remote.caption(caption, ui.caption_sample);
            }
        }
        id if (ID_PACE..ID_PACE + Pace::ALL.len()).contains(&id) => {
            let pace = Pace::ALL[id - ID_PACE];
            info!("speed of the steps: {pace:?}");
            if let Err(e) = (State {
                pace,
                ..State::load()
            })
            .save()
            {
                warn!("could not save the speed of the steps: {e:#}");
            }
        }
        id if id >= ID_MODEL && id - ID_MODEL < choices.len() => {
            let choice = &choices[id - ID_MODEL];
            let state = State {
                model: choice.name.clone(),
                ..State::load()
            };
            if let Err(e) = state.save() {
                warn!("could not save the chosen model: {e:#}");
            }
            info!("model chosen: {}", choice.name);
            let mut tip_config = config.clone();
            tip_config.models = vec![choice.clone()];
            with_app(|app| {
                app.tip = tooltip(&tip_config);
                let _ = app.jobs.send(Job::Reload);
            });
            show_icon();
        }
        _ => {}
    }
    false
}

fn quit() {
    with_app(|app| {
        app.flags.cancel.store(true, Ordering::Relaxed);
        let _ = app.jobs.send(Job::Quit);
    });
}

/// Opens the settings window (`wayfinder --settings`), at `section` when given.
fn open_settings(section: Option<&str>) {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut command = std::process::Command::new(exe);
    command.arg("--settings");
    if let Some(section) = section {
        command.arg(section);
    }
    if let Some(path) = with_app(|app| app.config_path.clone()) {
        command.arg("--config").arg(path);
    }
    if let Err(e) = command.spawn() {
        warn!("could not open the settings window: {e:#}");
    }
}

/// The settings window saved. The next request reads the settings again anyway; the icon's
/// tip, the model and the caption's look change now.
fn on_settings_saved(caption: bool) {
    let Some(path) = with_app(|app| app.config_path.clone()) else {
        return;
    };
    let config = Config::load(&path).unwrap_or_default();
    info!("the settings window saved");
    with_app(|app| {
        app.tip = tooltip(&config);
        let _ = app.jobs.send(Job::Reload);
    });
    show_icon();
    if caption {
        let state = State::load();
        let ui = strings::interface(&config.ui_language);
        if let Some(remote) = with_app(|app| app.overlay.clone()).flatten() {
            let look = overlay::Caption {
                style: state.caption_style,
                size: state.caption_size,
            };
            remote.caption(look, ui.caption_sample);
        }
    }
}

/// "Wayfinder — Ctrl+Alt+Space" and the model in use.
fn tooltip(config: &Config) -> String {
    let choices = config.model_choices();
    let model = &choices[State::load().model_index(&choices)].name;
    format!("{} — {}\n{model}", config.name, config.hotkey)
}

/// The tray's icon for the phase, with its tip.
fn show_icon() {
    with_app(|app| {
        let icon = &app.icons[phase() as usize];
        if let Err(e) = app.tray.show(icon, icon::SIZE, &app.tip) {
            warn!("could not show the tray icon: {e:#}");
        }
    });
}

/// A desktop notification from the tray icon.
fn balloon(title: &str, text: &str) {
    warn!("{text}");
    if let Some(tray) = with_app(|app| app.tray.clone())
        && let Err(e) = tray.notify(title, text)
    {
        warn!("{e:#}");
    }
}

/// Opens a file or folder with its usual program.
pub fn open(path: &Path) {
    if let Err(e) = shell::open(path) {
        warn!("{e:#}");
    }
}

fn post_phase(phase: Phase) {
    PHASE.store(phase as u8, Ordering::Relaxed);
    post(Event::Phase);
}

/// The worker thread: runs requests one at a time and unloads idle models.
fn work(
    config_path: PathBuf,
    config: Config,
    jobs: Receiver<Job>,
    flags: Arc<Flags>,
    wake: Arc<wake::Shared>,
    remote: Sender<Option<Remote>>,
) {
    let state = State::load();
    let overlay = match Overlay::start(overlay::Options {
        point_seconds: config.point_seconds,
        visible_to_capture: false,
        accent: overlay::parse_color(&config.accent),
        caption: overlay::Caption {
            style: state.caption_style,
            size: state.caption_size,
        },
    }) {
        Ok(o) => Some(o),
        Err(e) => {
            error!("no overlay: {e:#}");
            None
        }
    };
    let _ = remote.send(overlay.as_ref().map(Overlay::remote));
    let mut assistant = Assistant::new(config_path, config, overlay);
    assistant.resident = true;
    assistant.gate = Arc::new(AppGate);
    assistant.wake = Some(wake);

    loop {
        let job = match jobs.recv_timeout(Duration::from_secs(20)) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) => {
                assistant.servers.unload_if_idle();
                let ui = strings::interface(&assistant.config.ui_language);
                if let Err(e) = assistant.journal.digest_if_idle(ui) {
                    warn!("journal digest: {e:#}");
                }
                LOADED.store(assistant.servers.any_running(), Ordering::Relaxed);
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match job {
            Job::Ask(window, mode) => {
                ask(&mut assistant, *window, &flags, mode);
                if assistant.awaiting_click() {
                    post(Event::Watch);
                }
            }
            Job::Click(x, y) => assistant.clicked(x, y),
            Job::Reload => {
                if let Err(e) = assistant.reload() {
                    warn!("settings: {e:#}");
                }
            }
            Job::Unload => assistant.servers.unload(),
            Job::Quit => break,
        }
        LOADED.store(assistant.servers.any_running(), Ordering::Relaxed);
    }
    let ui = strings::interface(&assistant.config.ui_language);
    if let Err(e) = assistant.journal.digest(ui) {
        warn!("journal digest: {e:#}");
    }
    assistant.servers.unload();
}

fn ask(assistant: &mut Assistant, window: ForegroundWindow, flags: &Flags, mode: Mode) {
    if let Err(e) = assistant.reload() {
        let ui: &Strings = strings::interface(&assistant.config.ui_language);
        if let Some(o) = assistant.overlay() {
            o.status(
                overlay::Status::Error,
                &format!("{}: {e:#}", ui.config_problem),
                Some(window.rect),
            );
        }
        post_phase(Phase::Idle);
        return;
    }
    match assistant.ask(window, flags, &post_phase, mode) {
        Ok(outcome) => info!("{}", outcome.for_log()),
        Err(e) => error!("request failed: {}", logged::unquoted(&format!("{e:#}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_process_is_waited_for_until_it_has_ended() {
        let start = |seconds: &str| {
            std::process::Command::new("sleep")
                .arg(seconds)
                .spawn()
                .unwrap()
        };
        let mut long = start("30");
        let running = process::Handle::open(long.id()).unwrap();
        assert!(!running.ended_within(Duration::from_millis(100)));
        long.kill().unwrap();
        assert!(running.ended_within(Duration::from_secs(10)));
        long.wait().unwrap();

        let mut short = start("1");
        let running = process::Handle::open(short.id()).unwrap();
        assert!(running.ended_within(Duration::from_secs(20)));
        short.wait().unwrap();
    }

    #[test]
    fn only_wayfinders_own_keys_are_not_the_users() {
        assert_eq!(key_from(false, 0), KeyFrom::Keyboard);
        assert_eq!(key_from(true, act::OWN_INPUT), KeyFrom::Wayfinder);
        // A program that remaps the keyboard sends the keys itself, with a mark of its own or none.
        assert_eq!(key_from(true, 0), KeyFrom::Program);
        assert_eq!(key_from(true, 0x110), KeyFrom::Program);
    }

    #[test]
    fn a_risky_step_is_confirmed_only_from_the_keyboard() {
        let enter = 0x0D;
        assert_eq!(key_confirms(enter, enter, KeyFrom::Keyboard), Some(true));
        assert_eq!(key_confirms(enter, enter, KeyFrom::Program), None);
        assert_eq!(key_confirms(enter, enter, KeyFrom::Wayfinder), None);
        // Any other key is a no, whoever sends it.
        assert_eq!(key_confirms(0x41, enter, KeyFrom::Keyboard), Some(false));
        assert_eq!(key_confirms(0x41, enter, KeyFrom::Program), Some(false));
        // It waits for a click: no key confirms it.
        assert_eq!(key_confirms(enter, 0, KeyFrom::Keyboard), Some(false));
    }

    #[test]
    fn a_locked_pc_does_not_listen_and_an_unlocked_one_does_as_before() {
        let mut lock = Lock {
            locked: false,
            listened: false,
        };
        assert_eq!(lock.change(SessionChange::Locked, true), OnLock::Stop);
        assert!(lock.locked);
        // Said twice, or another change of the session (a remote desktop that disconnects).
        assert_eq!(lock.change(SessionChange::Locked, false), OnLock::Nothing);
        assert_eq!(lock.change(SessionChange::Other, false), OnLock::Nothing);
        assert!(lock.locked);
        assert_eq!(lock.change(SessionChange::Unlocked, false), OnLock::Listen);
        assert!(!lock.locked);
        // With the wake word off, a request is dropped all the same and nothing listens after.
        assert_eq!(lock.change(SessionChange::Locked, false), OnLock::Stop);
        assert_eq!(lock.change(SessionChange::Unlocked, false), OnLock::Nothing);
        assert!(!lock.locked);
    }

    #[test]
    fn esc_cancels_once_and_is_then_the_apps() {
        let mut esc = Esc::NEW;
        let mut key = |pressed, time| esc.key(pressed, time, Phase::Thinking, false);
        assert_eq!(key(true, 1000), EscKey::Cancel);
        // Held down: its repeats and its release belong to the press that cancelled.
        assert_eq!(key(true, 1500), EscKey::Take);
        assert_eq!(key(true, 1530), EscKey::Take);
        assert_eq!(key(false, 1600), EscKey::Take);
        // The request has not ended yet: the second Esc reaches the app in front, whole.
        assert_eq!(key(true, 1700), EscKey::Pass);
        assert_eq!(key(true, 2200), EscKey::Pass);
        assert_eq!(key(false, 2300), EscKey::Pass);
        // A new request can be cancelled again.
        esc.spent = false;
        assert_eq!(esc.key(true, 9000, Phase::Doing, false), EscKey::Cancel);
    }

    #[test]
    fn esc_cuts_an_answer_said_after_its_request_ended() {
        // Whatever Esc did to the request before it.
        for spent in [false, true] {
            let mut esc = Esc { spent, ..Esc::NEW };
            assert_eq!(esc.key(true, 1000, Phase::Idle, true), EscKey::Cancel);
            // Held down: the voice has stopped, and the app does not get the rest of the press.
            assert_eq!(esc.key(true, 1500, Phase::Idle, false), EscKey::Take);
            assert_eq!(esc.key(false, 1600, Phase::Idle, false), EscKey::Take);
            // The second one is the app's.
            assert_eq!(esc.key(true, 1700, Phase::Idle, false), EscKey::Pass);
            assert_eq!(esc.key(false, 1800, Phase::Idle, false), EscKey::Pass);
        }
    }

    #[test]
    fn an_esc_whose_release_was_lost_does_not_take_the_next_ones() {
        let mut esc = Esc::NEW;
        let mut key = |pressed, time| esc.key(pressed, time, Phase::Thinking, false);
        assert_eq!(key(true, u32::MAX - 10), EscKey::Cancel);
        // The clock goes around: still a repeat of the same press.
        assert_eq!(key(true, 400), EscKey::Take);
        assert_eq!(key(true, 60_000), EscKey::Pass);
        assert_eq!(key(false, 60_100), EscKey::Pass);
        // Nor does it keep the hook.
        let held = Esc {
            down: true,
            at: 400,
            ..Esc::NEW
        };
        assert!(held.is_held(1000));
        assert!(!held.is_held(60_000));
        assert!(!Esc::NEW.is_held(1000));
    }
}
