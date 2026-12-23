//! The keyboard and the mouse: sending (XTEST) and watching them (XInput2 raw events).
//!
//! Every event watched says who sent it. Only a physical slave device with a kernel node of real
//! hardware is the user's: XTEST (Wayfinder and every program that automates X), uinput devices
//! and anything that cannot be told are `injected`, and never confirm a risky step. Of those,
//! what Wayfinder sent itself is marked as its own (`act::OWN_INPUT`), so it does not pause its
//! own task.
//!
//! The Super key is never pressed, and nothing is sent while the user holds a key or a button, or
//! while another program has grabbed the keyboard (a launcher such as rofi).

use std::cell::Cell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xinput::{self, ConnectionExt as _, DeviceType, XIEventMask};
use x11rb::protocol::xproto::{
    self, AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode,
    GrabStatus, ModMask, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

use crate::act::OWN_INPUT;

/// An event to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// A key by its `act::Key` code.
    Key { key: u16, up: bool },
    /// A character, as a UTF-16 unit, whatever the keyboard layout.
    Unit { unit: u16, up: bool },
    /// The pointer moves to a point of the screen.
    Move { x: i32, y: i32 },
    /// The left button at a point of the screen.
    Button { x: i32, y: i32, up: bool },
    /// The wheel at a point of the screen.
    Wheel {
        x: i32,
        y: i32,
        down: bool,
        clicks: u8,
    },
}

/// A key the user or a program pressed or let go.
#[derive(Debug, Clone, Copy)]
pub struct KeyPress {
    pub key: u16,
    pub down: bool,
    /// Milliseconds on a clock that goes around.
    pub time: u32,
    /// Sent by a program.
    pub injected: bool,
    /// What the program marked it with.
    pub mark: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseKind {
    Move,
    LeftDown,
    OtherDown,
    Wheel,
    Other,
}

#[derive(Debug, Clone, Copy)]
pub struct Mouse {
    pub kind: MouseKind,
    pub x: i32,
    pub y: i32,
    pub injected: bool,
    /// Sent by Wayfinder itself.
    pub own: bool,
}

/// The key code of a virtual-key no keyboard key stands for.
const VK_UNKNOWN: u16 = 0xff;
const VK_SUPER: u16 = 0x5b;

// Keysyms.
const XK_CAPS_LOCK: u32 = 0xffe5;
const XK_ESCAPE: u32 = 0xff1b;

/// The keysym of one of Wayfinder's key codes; `None` for one it never presses.
fn keysym_of(key: u16) -> Option<u32> {
    Some(match key {
        0x08 => 0xff08,
        0x09 => 0xff09,
        0x0d => 0xff0d,
        0x10 => 0xffe1,
        0x11 => 0xffe3,
        0x12 => 0xffe9,
        0x1b => XK_ESCAPE,
        0x20 => 0x20,
        0x21 => 0xff55,
        0x22 => 0xff56,
        0x23 => 0xff57,
        0x24 => 0xff50,
        0x25 => 0xff51,
        0x26 => 0xff52,
        0x27 => 0xff53,
        0x28 => 0xff54,
        0x2d => 0xff63,
        0x2e => 0xffff,
        0x30..=0x39 => u32::from(key),
        0x41..=0x5a => u32::from(key) + 0x20,
        0x70..=0x7b => 0xffbe + u32::from(key - 0x70),
        _ => return None,
    })
}

/// The key code of a keysym, as a watch tells it.
fn key_of(keysym: u32) -> u16 {
    match keysym {
        0xff8d => 0x0d,          // keypad Enter
        0xffe2 => 0x10,          // right Shift
        0xffe4 => 0x11,          // right Control
        0xffea | 0xfe03 => 0x12, // right Alt, AltGr
        0xffeb | 0xffec => VK_SUPER,
        0x61..=0x7a => (keysym - 0x20) as u16,
        0x30..=0x39 => keysym as u16,
        _ => (0x08..=0x7bu16)
            .find(|&k| keysym_of(k) == Some(keysym))
            .unwrap_or(VK_UNKNOWN),
    }
}

/// The keysym that types a character.
fn keysym_of_char(c: char) -> u32 {
    let code = u32::from(c);
    if matches!(code, 0x20..=0x7e | 0xa0..=0xff) {
        code
    } else {
        0x0100_0000 | code
    }
}

// --- What was sent, and what the user does ------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SentKind {
    Key,
    Button,
    Motion,
}

/// What Wayfinder sent a moment ago, to know its own events when they come back.
static SENT: Mutex<Vec<(SentKind, u32, Instant)>> = Mutex::new(Vec::new());
const SENT_KEPT: Duration = Duration::from_secs(2);

fn note_sent(kind: SentKind, detail: u32) {
    let mut sent = SENT.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    sent.retain(|(.., at)| now.duration_since(*at) < SENT_KEPT);
    sent.push((kind, detail, now));
}

fn was_sent(kind: SentKind, detail: u32) -> bool {
    SENT.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(k, d, at)| *k == kind && *d == detail && at.elapsed() < SENT_KEPT)
}

/// Keys and buttons others pressed, as the watches saw them: what is being typed stops at the
/// first one.
static ACTIVITY: AtomicU64 = AtomicU64::new(0);

/// A number that changes when a watch sees a key or a button that is not Wayfinder's.
pub fn activity() -> u64 {
    ACTIVITY.load(Ordering::Relaxed)
}

// --- Sending --------------------------------------------------------------------------------

/// What XTEST sends to one X server.
pub struct Xtest {
    conn: RustConnection,
    root: u32,
    /// Keys and buttons this has down; each button as (the device's, the one apps see).
    held_keys: Vec<u8>,
    held_buttons: Vec<(u8, u8)>,
}

/// The server's keyboard: the keysyms of each key code.
struct Keymap {
    first: u8,
    per: usize,
    syms: Vec<u32>,
}

impl Keymap {
    fn read(conn: &RustConnection) -> Result<Self> {
        let setup = conn.setup();
        let (first, last) = (setup.min_keycode, setup.max_keycode);
        let map = conn
            .get_keyboard_mapping(first, last - first + 1)?
            .reply()?;
        Ok(Self {
            first,
            per: usize::from(map.keysyms_per_keycode).max(1),
            syms: map.keysyms,
        })
    }

    fn of(&self, code: u8) -> &[u32] {
        let at = usize::from(code.saturating_sub(self.first)) * self.per;
        self.syms.get(at..at + self.per).unwrap_or(&[])
    }

    fn codes(&self) -> impl Iterator<Item = u8> + '_ {
        (0..self.syms.len() / self.per).map(|i| self.first + i as u8)
    }

    /// The key code whose unshifted symbol is `keysym`.
    fn code(&self, keysym: u32) -> Option<u8> {
        self.codes().find(|&c| self.of(c).first() == Some(&keysym))
    }
}

/// How long the server's clients get to take in a new keyboard map before it is used, and
/// before it is taken back.
const MAP_SETTLE: Duration = Duration::from_millis(120);
const KEY_PAUSE: Duration = Duration::from_millis(4);
/// How long a key or a button the user holds is waited for.
const HANDS_WAIT: Duration = Duration::from_secs(1);

/// Why something was not sent because the user is using the keyboard or the mouse.
pub const TOOK_OVER: &str = "the user is using the keyboard or the mouse";

/// The error for it: a task that meets it pauses.
#[derive(Debug)]
pub struct TookOver;

impl std::fmt::Display for TookOver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(TOOK_OVER)
    }
}

impl std::error::Error for TookOver {}

fn took_over<T>() -> Result<T> {
    Err(TookOver.into())
}

type Stopped = *const (dyn Fn() -> bool + 'static);

thread_local! {
    /// The step of a task that runs on this thread: what `activity` was when it began, and
    /// whether it has been cancelled or paused since.
    static STEP: Cell<Option<(u64, Stopped)>> = const { Cell::new(None) };
}

/// Runs `f` as a step of a task: nothing is done in it once `stopped` says so, or once anyone
/// else has pressed a key or a button since `began` (a value of `activity`).
pub fn during_step<T>(began: u64, stopped: &dyn Fn() -> bool, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<(u64, Stopped)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            STEP.set(self.0);
        }
    }
    // SAFETY: only the lifetime is erased. The pointer is taken out again, by `Restore`, before
    // this function returns or unwinds, and it never leaves this thread.
    let stopped: Stopped = unsafe { std::mem::transmute(std::ptr::from_ref(stopped)) };
    let _restore = Restore(STEP.replace(Some((began, stopped))));
    f()
}

/// Fails when nothing more may be done: the process is ending, or the step this thread runs has
/// been cancelled, paused or taken over. Asked right before each thing done to another app.
pub fn check_step() -> Result<()> {
    if TERMINATING.load(Ordering::Relaxed) {
        return took_over();
    }
    if let Some((began, stopped)) = STEP.get()
        // SAFETY: set by `during_step`, which is still running on this thread.
        && (activity() != began || unsafe { (*stopped)() })
    {
        return took_over();
    }
    Ok(())
}

thread_local! {
    /// The window with the X focus that the keys of this step are for.
    static FOCUS: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Holds the keys this thread sends to where the keyboard is now, until dropped: one that would
/// go elsewhere is not sent.
pub fn hold_focus() -> Result<HeldFocus> {
    let focus = with_sender(|x| Ok(x.conn.get_input_focus()?.reply()?.focus))?;
    Ok(HeldFocus(FOCUS.replace(Some(focus))))
}

pub struct HeldFocus(Option<u32>);

impl Drop for HeldFocus {
    fn drop(&mut self) {
        FOCUS.set(self.0);
    }
}

/// A drag is being made: letting go of the button now would drop what is dragged.
static DRAGGING: AtomicBool = AtomicBool::new(false);

/// Marks a drag while it lives: if it is cut short, Escape goes before the button is let go.
pub fn dragging() -> Dragging {
    DRAGGING.store(true, Ordering::Relaxed);
    Dragging
}

pub struct Dragging;

impl Drop for Dragging {
    fn drop(&mut self) {
        DRAGGING.store(false, Ordering::Relaxed);
    }
}

/// Cancels the drag being made: Escape, and then the button and keys held are let go.
pub fn abort_drag() {
    let _ = with_sender(|x| {
        x.release();
        x.sync()
    });
}

/// Set by SIGTERM and SIGINT.
static TERMINATING: AtomicBool = AtomicBool::new(false);
static SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn terminate(signal: libc::c_int) {
    SIGNAL.store(signal, Ordering::Relaxed);
    TERMINATING.store(true, Ordering::Relaxed);
}

/// On SIGTERM (what `--quit` sends) or SIGINT the process ends only after what it was sending has
/// stopped: keys and buttons let go, and the keyboard map and Caps Lock as they were.
pub fn quit_on_signals() {
    let handler = terminate as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only stores into atomics.
        unsafe { libc::signal(signal, handler) };
    }
    std::thread::spawn(|| {
        while !TERMINATING.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(30));
        }
        // Held for as long as something is sent: once had, that has finished and put all back.
        let mut kept = SENDER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(x) = kept.as_mut() {
            x.release();
            let _ = x.sync();
        }
        std::process::exit(128 + SIGNAL.load(Ordering::Relaxed));
    });
}

/// How long another Wayfinder of the session is waited for, before sending.
const TURN_WAIT: Duration = Duration::from_secs(5);

/// Only one process of the session sends at a time: two would mix their keys, and each would
/// take back the other's keyboard map. Held while the file lives; `None` without a session
/// folder.
fn my_turn() -> Result<Option<std::fs::File>> {
    let since = Instant::now();
    loop {
        match crate::platform::shell::send_lock() {
            Err(_) => return Ok(None),
            Ok(Some(file)) => return Ok(Some(file)),
            Ok(None) if since.elapsed() > TURN_WAIT => {
                bail!("another Wayfinder is typing: nothing was sent")
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(30)),
        }
    }
}

impl Xtest {
    pub fn on(display: Option<&str>) -> Result<Self> {
        let (conn, screen) = x11rb::connect(display).context("no X server to send to (DISPLAY)")?;
        let root = conn.setup().roots[screen].root;
        conn.xtest_get_version(2, 2)?
            .reply()
            .context("the X server has no XTEST")?;
        Ok(Self {
            conn,
            root,
            held_keys: Vec::new(),
            held_buttons: Vec::new(),
        })
    }

    fn sync(&self) -> Result<()> {
        self.conn.get_input_focus()?.reply()?;
        Ok(())
    }

    fn fake(&self, kind: u8, detail: u8, x: i32, y: i32) -> Result<()> {
        let clamp = |n: i32| n.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        self.conn
            .xtest_fake_input(kind, detail, 0, self.root, clamp(x), clamp(y), 0)?
            .check()?;
        Ok(())
    }

    fn key(&mut self, code: u8, up: bool) -> Result<()> {
        note_sent(SentKind::Key, u32::from(code));
        let kind = if up {
            xproto::KEY_RELEASE_EVENT
        } else {
            xproto::KEY_PRESS_EVENT
        };
        self.fake(kind, code, 0, 0)?;
        self.held_keys.retain(|&k| k != code);
        if !up {
            self.held_keys.push(code);
        }
        Ok(())
    }

    fn motion(&self, x: i32, y: i32) -> Result<()> {
        note_sent(SentKind::Motion, 0);
        self.fake(xproto::MOTION_NOTIFY_EVENT, 0, x, y)
    }

    /// `logical` is the button apps see: a left-handed mouse map is undone.
    fn button(&mut self, logical: u8, up: bool) -> Result<()> {
        let map = self.conn.get_pointer_mapping()?.reply()?.map;
        let physical = map
            .iter()
            .position(|&b| b == logical)
            .map_or(logical, |i| i as u8 + 1);
        note_sent(SentKind::Button, u32::from(physical));
        let kind = if up {
            xproto::BUTTON_RELEASE_EVENT
        } else {
            xproto::BUTTON_PRESS_EVENT
        };
        self.fake(kind, physical, 0, 0)?;
        self.held_buttons.retain(|&(b, _)| b != physical);
        if !up {
            self.held_buttons.push((physical, logical));
        }
        Ok(())
    }

    /// Whether another program has grabbed the keyboard: what is typed would go there, and not
    /// to the window in front.
    pub fn keyboard_grabbed(&self) -> Result<bool> {
        let status = self
            .conn
            .grab_keyboard(
                false,
                self.root,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )?
            .reply()?
            .status;
        if status == GrabStatus::SUCCESS {
            self.conn.ungrab_keyboard(x11rb::CURRENT_TIME)?;
            self.sync()?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Whether someone else holds a modifier or a mouse button down.
    fn others_hold(&self) -> Result<bool> {
        let keys = self.conn.query_keymap()?.reply()?.keys;
        let down = |code: u8| keys[usize::from(code / 8)] & (1 << (code % 8)) != 0;
        let modifiers = self.conn.get_modifier_mapping()?.reply()?;
        let per = usize::from(modifiers.keycodes_per_modifier()).max(1);
        // Shift, Control, Alt, Super and AltGr: Lock and Num Lock stay on without a hand.
        let held = modifiers
            .keycodes
            .chunks(per)
            .enumerate()
            .filter(|(i, _)| matches!(i, 0 | 2 | 3 | 6 | 7))
            .flat_map(|(_, codes)| codes.iter().copied())
            .any(|c| c != 0 && down(c) && !self.held_keys.contains(&c));
        if held {
            return Ok(true);
        }
        let mask = u16::from(self.conn.query_pointer(self.root)?.reply()?.mask);
        let own = |b: u8| self.held_buttons.iter().any(|&(_, seen)| seen == b);
        Ok((1..=3u8).any(|b| mask & (1 << (7 + b)) != 0 && !own(b)))
    }

    fn wait_for_free_hands(&self) -> Result<()> {
        let since = Instant::now();
        while self.others_hold()? {
            if since.elapsed() > HANDS_WAIT {
                return took_over();
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        Ok(())
    }

    /// Sends the events in order. Stops, letting go of what it holds, at the first key or button
    /// of anyone else.
    pub fn send(&mut self, inputs: &[Input]) -> Result<()> {
        let releases_only = inputs.iter().all(|i| {
            matches!(
                i,
                Input::Key { up: true, .. }
                    | Input::Unit { up: true, .. }
                    | Input::Button { up: true, .. }
            )
        });
        for input in inputs {
            if let Input::Key { key, .. } = input
                && keysym_of(*key).is_none()
            {
                bail!("Wayfinder never presses that key");
            }
        }
        let types = inputs
            .iter()
            .any(|i| matches!(i, Input::Key { .. } | Input::Unit { .. }));
        let _turn = my_turn()?;
        if !releases_only {
            check_step()?;
            self.wait_for_free_hands()?;
            if types && self.keyboard_grabbed()? {
                bail!("another program has the keyboard (a menu or a launcher): nothing was typed");
            }
        }
        let before = STEP.get().map_or_else(activity, |(began, _)| began);
        let result = self.send_all(inputs, before);
        if result.is_err() {
            self.release();
        }
        self.conn.flush()?;
        self.sync()?;
        result
    }

    fn send_all(&mut self, inputs: &[Input], before: u64) -> Result<()> {
        let map = Keymap::read(&self.conn)?;
        let mut i = 0;
        while i < inputs.len() {
            let releasing = matches!(
                inputs[i],
                Input::Key { up: true, .. } | Input::Button { up: true, .. }
            );
            if !releasing {
                unchanged(before)?;
            }
            match inputs[i] {
                Input::Unit { .. } => {
                    let units: Vec<u16> = inputs[i..]
                        .iter()
                        .map_while(|e| match *e {
                            Input::Unit { unit, up } => Some((unit, up)),
                            _ => None,
                        })
                        .filter_map(|(unit, up)| (!up).then_some(unit))
                        .collect();
                    while matches!(inputs.get(i), Some(Input::Unit { .. })) {
                        i += 1;
                    }
                    let text = String::from_utf16(&units).context("not a text")?;
                    self.type_text(&text, before)?;
                    continue;
                }
                Input::Key { key, up } => {
                    if !up {
                        self.keys_go_where_held()?;
                    }
                    let code = keysym_of(key)
                        .and_then(|sym| map.code(sym))
                        .ok_or_else(|| anyhow!("the keyboard has no such key"))?;
                    if key == 0x1b {
                        escape_let_go(|| self.key(code, up).and_then(|()| self.sync()))?;
                    } else {
                        self.key(code, up)?;
                    }
                    std::thread::sleep(KEY_PAUSE);
                }
                Input::Move { x, y } => self.motion(x, y)?,
                Input::Button { x, y, up } => {
                    if !up {
                        self.motion(x, y)?;
                    }
                    self.button(1, up)?;
                    std::thread::sleep(KEY_PAUSE);
                }
                Input::Wheel { x, y, down, clicks } => {
                    self.motion(x, y)?;
                    let button = if down { 5 } else { 4 };
                    for _ in 0..clicks {
                        unchanged(before)?;
                        self.button(button, false)?;
                        self.button(button, true)?;
                        std::thread::sleep(KEY_PAUSE);
                    }
                }
            }
            i += 1;
        }
        Ok(())
    }

    /// Fails when the keyboard is no longer where `hold_focus` found it.
    fn keys_go_where_held(&self) -> Result<()> {
        if let Some(held) = FOCUS.get()
            && self.conn.get_input_focus()?.reply()?.focus != held
        {
            bail!("the keyboard went to another window: typing stopped");
        }
        Ok(())
    }

    fn release(&mut self) {
        // What is dragged is given up, not dropped where the pointer happens to be.
        if !self.held_buttons.is_empty() && DRAGGING.swap(false, Ordering::Relaxed) {
            let escape = Keymap::read(&self.conn)
                .ok()
                .and_then(|map| map.code(XK_ESCAPE));
            if let Some(code) = escape {
                let _ = escape_let_go(|| {
                    self.key(code, false)?;
                    self.key(code, true)?;
                    self.sync()
                });
                // The app has to hear of it before the button comes up.
                std::thread::sleep(MAP_SETTLE);
            }
        }
        for code in self.held_keys.clone().into_iter().rev() {
            let _ = self.key(code, true);
        }
        for (physical, _) in self.held_buttons.clone() {
            note_sent(SentKind::Button, u32::from(physical));
            let _ = self.fake(xproto::BUTTON_RELEASE_EVENT, physical, 0, 0);
        }
        self.held_buttons.clear();
    }

    /// Types characters whatever the layout: each is put, for a moment, on a key that has
    /// nothing, the same symbol in every level and group.
    fn type_text(&mut self, text: &str, before: u64) -> Result<()> {
        if text.chars().any(char::is_control) {
            bail!("Wayfinder does not type control characters");
        }
        let map = Keymap::read(&self.conn)?;
        let modifiers = self.conn.get_modifier_mapping()?.reply()?.keycodes;
        let free: Vec<u8> = map
            .codes()
            .filter(|&c| map.of(c).iter().all(|&s| s == 0) && !modifiers.contains(&c))
            .collect();
        if free.is_empty() {
            bail!("the keyboard has no free key to type with");
        }
        // Caps Lock would make capitals of what is typed: off for the moment.
        let caps = u16::from(self.conn.query_pointer(self.root)?.reply()?.mask)
            & u16::from(ModMask::LOCK)
            != 0;
        let caps_key = if caps {
            Some(
                map.code(XK_CAPS_LOCK)
                    .context("Caps Lock is on: turn it off so I can type")?,
            )
        } else {
            None
        };
        if let Some(code) = caps_key {
            self.key(code, false)?;
            self.key(code, true)?;
        }
        self.keys_go_where_held()?;
        let focus = self.conn.get_input_focus()?.reply()?.focus;
        let result = self.type_on(text, &free, map.per, (before, focus));
        if let Some(code) = caps_key {
            let _ = self.key(code, false);
            let _ = self.key(code, true);
        }
        result
    }

    fn type_on(&mut self, text: &str, free: &[u8], per: usize, began: (u64, u32)) -> Result<()> {
        let chars: Vec<char> = text.chars().collect();
        let mut start = 0;
        while start < chars.len() {
            // As many characters as there are free keys for the different ones.
            let mut keys: HashMap<char, u8> = HashMap::new();
            let mut end = start;
            while let Some(&c) = chars.get(end) {
                if !keys.contains_key(&c) {
                    let Some(&code) = free.get(keys.len()) else {
                        break;
                    };
                    keys.insert(c, code);
                }
                end += 1;
            }
            let typed = self.map_and_type(&chars[start..end], &keys, per, began);
            // Taken back whatever happened.
            std::thread::sleep(MAP_SETTLE);
            for &code in keys.values() {
                self.conn
                    .change_keyboard_mapping(1, code, per as u8, &vec![0; per])?
                    .check()?;
            }
            self.sync()?;
            typed?;
            start = end;
        }
        Ok(())
    }

    fn map_and_type(
        &mut self,
        chars: &[char],
        keys: &HashMap<char, u8>,
        per: usize,
        (before, focus): (u64, u32),
    ) -> Result<()> {
        for (&c, &code) in keys {
            self.conn
                .change_keyboard_mapping(1, code, per as u8, &vec![keysym_of_char(c); per])?
                .check()?;
        }
        self.sync()?;
        std::thread::sleep(MAP_SETTLE);
        for c in chars {
            unchanged(before)?;
            if self.conn.get_input_focus()?.reply()?.focus != focus {
                bail!("the keyboard went to another window: typing stopped");
            }
            self.key(keys[c], false)?;
            self.key(keys[c], true)?;
            self.sync()?;
            std::thread::sleep(KEY_PAUSE);
        }
        Ok(())
    }

    /// Where the pointer is.
    pub fn pointer(&self) -> Option<(i32, i32)> {
        let at = self.conn.query_pointer(self.root).ok()?.reply().ok()?;
        Some((i32::from(at.root_x), i32::from(at.root_y)))
    }

    fn is_down(&self, key: u16) -> Result<bool> {
        let map = Keymap::read(&self.conn)?;
        let keys = self.conn.query_keymap()?.reply()?.keys;
        Ok(map
            .codes()
            .filter(|&c| map.of(c).first().is_some_and(|&s| key_of(s) == key))
            .any(|c| keys[usize::from(c / 8)] & (1 << (c % 8)) != 0))
    }
}

/// Fails once something else was pressed since `before`, or the step may not go on.
fn unchanged(before: u64) -> Result<()> {
    if activity() != before {
        return took_over();
    }
    check_step()
}

/// The connection to send with, kept between calls.
static SENDER: Mutex<Option<Xtest>> = Mutex::new(None);

fn with_sender<T>(f: impl FnOnce(&mut Xtest) -> Result<T>) -> Result<T> {
    let mut kept = SENDER.lock().unwrap_or_else(|e| e.into_inner());
    if !kept.as_ref().is_some_and(|x| x.sync().is_ok()) {
        *kept = Some(Xtest::on(None)?);
    }
    f(kept.as_mut().expect("just made"))
}

pub fn send(inputs: &[Input]) -> Result<()> {
    with_sender(|x| x.send(inputs))
}

/// Whether another program has grabbed the keyboard.
pub fn keyboard_grabbed() -> Result<bool> {
    with_sender(|x| x.keyboard_grabbed())
}

/// Where the pointer is.
pub fn pointer() -> Option<(i32, i32)> {
    with_sender(|x| Ok(x.pointer())).ok().flatten()
}

/// Whether a key is down now.
pub fn is_down(key: u16) -> bool {
    with_sender(|x| x.is_down(key)).unwrap_or(false)
}

// --- Watching -------------------------------------------------------------------------------

/// Whether what a device sends could be a program's: true unless it is a physical slave device
/// with a node of real hardware. `system` is where its node is under `/sys`.
pub fn is_synthetic_device(
    slave: bool,
    xtest: bool,
    node: Option<&str>,
    system: Option<&Path>,
) -> bool {
    !slave
        || xtest
        || node.is_none()
        // uinput: a program's virtual keyboard or mouse.
        || system.is_none_or(|s| s.starts_with("/sys/devices/virtual/input"))
}

#[derive(Debug, Clone, Copy)]
struct Device {
    synthetic: bool,
    xtest: bool,
}

/// What a watch knows of the server.
struct Watcher {
    conn: Arc<RustConnection>,
    root: u32,
    devices: HashMap<u16, Device>,
}

impl Watcher {
    fn text_property(&self, device: u16, name: &str) -> Option<Vec<u8>> {
        let atom = self.conn.intern_atom(true, name.as_bytes()).ok()?;
        let atom = atom.reply().ok()?.atom;
        if atom == x11rb::NONE {
            return None;
        }
        let reply = self
            .conn
            .xinput_xi_get_property(device, false, atom, AtomEnum::ANY.into(), 0, 1024)
            .ok()?
            .reply()
            .ok()?;
        match reply.items {
            xinput::XIGetPropertyItems::Data8(bytes) => Some(bytes),
            xinput::XIGetPropertyItems::Data16(all) => {
                Some(all.into_iter().map(|n| n as u8).collect())
            }
            xinput::XIGetPropertyItems::Data32(all) => {
                Some(all.into_iter().map(|n| n as u8).collect())
            }
            _ => None,
        }
    }

    fn ask(&self, id: u16) -> Option<Device> {
        let reply = self.conn.xinput_xi_query_device(id).ok()?.reply().ok()?;
        let info = reply.infos.into_iter().find(|d| d.deviceid == id)?;
        let name = String::from_utf8_lossy(&info.name).into_owned();
        let xtest = name.contains("XTEST")
            || self
                .text_property(id, "XTEST Device")
                .is_some_and(|v| v.first() == Some(&1));
        let slave = matches!(
            info.type_,
            DeviceType::SLAVE_POINTER | DeviceType::SLAVE_KEYBOARD
        );
        let node = self.text_property(id, "Device Node").map(|v| {
            String::from_utf8_lossy(&v)
                .trim_end_matches('\0')
                .to_string()
        });
        let system = node.as_deref().and_then(|n| {
            let file = Path::new(n).file_name()?;
            std::fs::canonicalize(Path::new("/sys/class/input").join(file)).ok()
        });
        Some(Device {
            synthetic: is_synthetic_device(slave, xtest, node.as_deref(), system.as_deref()),
            xtest,
        })
    }

    /// (from a program, from Wayfinder) for an event of device `source`. In doubt, a program's.
    fn from(&mut self, source: u16, kind: SentKind, detail: u32) -> (bool, bool) {
        let device = match self.devices.get(&source) {
            Some(d) => *d,
            None => match self.ask(source) {
                Some(d) => {
                    self.devices.insert(source, d);
                    d
                }
                None => Device {
                    synthetic: true,
                    xtest: false,
                },
            },
        };
        let own = device.xtest && was_sent(kind, detail);
        (device.synthetic, own)
    }

    fn pointer(&self) -> (i32, i32) {
        self.conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or((0, 0), |p| (i32::from(p.root_x), i32::from(p.root_y)))
    }

    fn mouse(&mut self, kind: MouseKind, source: u16, sent: SentKind, detail: u32) -> Mouse {
        let detail_sent = if sent == SentKind::Motion { 0 } else { detail };
        let (injected, own) = self.from(source, sent, detail_sent);
        if !own && matches!(kind, MouseKind::LeftDown | MouseKind::OtherDown) {
            ACTIVITY.fetch_add(1, Ordering::Relaxed);
        }
        let (x, y) = self.pointer();
        Mouse {
            kind,
            x,
            y,
            injected,
            own,
        }
    }
}

/// The grabs of Escape the keyboard watches hold, so that Escape does not reach the app.
static ESCAPE_GRABS: Mutex<Vec<(Arc<RustConnection>, u32, u8)>> = Mutex::new(Vec::new());

fn grab_escape(conn: &RustConnection, root: u32, code: u8) {
    // Refused when another program holds it: the watch still sees it.
    let _ = conn
        .grab_key(
            false,
            root,
            ModMask::ANY,
            code,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .map(|c| c.check());
    let _ = conn.flush();
}

fn ungrab_escape(conn: &RustConnection, root: u32, code: u8) {
    let _ = conn.ungrab_key(code, root, ModMask::ANY).map(|c| c.check());
    let _ = conn.flush();
}

/// Lets go of Escape while Wayfinder presses it itself, so it reaches the app.
fn escape_let_go<T>(f: impl FnOnce() -> T) -> T {
    let grabs = ESCAPE_GRABS.lock().unwrap_or_else(|e| e.into_inner());
    for (conn, root, code) in grabs.iter() {
        ungrab_escape(conn, *root, *code);
    }
    let out = f();
    for (conn, root, code) in grabs.iter() {
        grab_escape(conn, *root, *code);
    }
    out
}

/// A watch on the keyboard or the mouse, ended when dropped.
pub struct Hook {
    conn: Arc<RustConnection>,
    /// Only to wake the thread that waits for events.
    wake: u32,
    alive: Arc<AtomicBool>,
    escape: Option<(u32, u8)>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Hook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hook")
    }
}

impl Hook {
    /// Whether it is still watching.
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed) && self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

enum Watch {
    Keyboard(Box<dyn Fn(KeyPress) + Send>),
    Mouse(Box<dyn Fn(Mouse) + Send>),
}

fn watch(display: Option<&str>, what: Watch) -> Result<Hook> {
    let (conn, screen) = x11rb::connect(display).context("no X server to watch (DISPLAY)")?;
    let root = conn.setup().roots[screen].root;
    let version = conn
        .xinput_xi_query_version(2, 2)?
        .reply()
        .context("the X server has no XInput 2")?;
    // From 2.1 on raw events come even while another program has grabbed the device.
    if (version.major_version, version.minor_version) < (2, 1) {
        bail!("XInput 2.1 or later is needed to watch the keyboard and the mouse");
    }
    let mask = match what {
        Watch::Keyboard(_) => XIEventMask::RAW_KEY_PRESS | XIEventMask::RAW_KEY_RELEASE,
        Watch::Mouse(_) => {
            XIEventMask::RAW_BUTTON_PRESS | XIEventMask::RAW_MOTION | XIEventMask::RAW_TOUCH_BEGIN
        }
    };
    let all_masters = u16::from(bool::from(xinput::Device::ALL_MASTER));
    conn.xinput_xi_select_events(
        root,
        &[
            xinput::EventMask {
                deviceid: all_masters,
                mask: vec![mask],
            },
            xinput::EventMask {
                deviceid: 0,
                mask: vec![XIEventMask::HIERARCHY],
            },
        ],
    )?
    .check()
    .context("the input devices cannot be watched")?;
    let wake = conn.generate_id()?;
    conn.create_window(
        0,
        wake,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new(),
    )?
    .check()?;
    let conn = Arc::new(conn);
    let mut map = Keymap::read(&conn)?;
    let escape = match what {
        Watch::Keyboard(_) => map.code(XK_ESCAPE).map(|code| {
            let mut grabs = ESCAPE_GRABS.lock().unwrap_or_else(|e| e.into_inner());
            grab_escape(&conn, root, code);
            grabs.push((conn.clone(), root, code));
            (root, code)
        }),
        Watch::Mouse(_) => None,
    };
    let alive = Arc::new(AtomicBool::new(true));
    let thread = {
        let (conn, alive) = (conn.clone(), alive.clone());
        std::thread::Builder::new()
            .name("input watch".into())
            .spawn(move || {
                let mut watcher = Watcher {
                    conn: conn.clone(),
                    root,
                    devices: HashMap::new(),
                };
                loop {
                    let event = match conn.wait_for_event() {
                        Ok(event) => event,
                        Err(e) => {
                            log::error!("the input watch stopped: {e}");
                            break;
                        }
                    };
                    match (event, &what) {
                        (Event::ClientMessage(_), _) => break,
                        (Event::XinputHierarchy(_), _) => watcher.devices.clear(),
                        (Event::MappingNotify(_), _) => {
                            if let Ok(new) = Keymap::read(&conn) {
                                map = new;
                            }
                        }
                        (Event::XinputRawKeyPress(e), Watch::Keyboard(on))
                        | (Event::XinputRawKeyRelease(e), Watch::Keyboard(on)) => {
                            // A repeat is not a new press.
                            let repeat = u32::from(e.flags)
                                & u32::from(xinput::KeyEventFlags::KEY_REPEAT)
                                != 0;
                            if repeat {
                                continue;
                            }
                            let down = e.event_type == xinput::RAW_KEY_PRESS_EVENT;
                            let (injected, own) = watcher.from(e.sourceid, SentKind::Key, e.detail);
                            if down && !own {
                                ACTIVITY.fetch_add(1, Ordering::Relaxed);
                            }
                            let sym = u8::try_from(e.detail)
                                .ok()
                                .and_then(|c| map.of(c).first().copied())
                                .unwrap_or(0);
                            on(KeyPress {
                                key: key_of(sym),
                                down,
                                time: e.time,
                                injected,
                                mark: if own { OWN_INPUT } else { 0 },
                            });
                        }
                        (Event::XinputRawButtonPress(e), Watch::Mouse(on)) => {
                            let logical = conn
                                .get_pointer_mapping()
                                .ok()
                                .and_then(|c| c.reply().ok())
                                .and_then(|r| {
                                    r.map.get((e.detail as usize).checked_sub(1)?).copied()
                                })
                                .map_or(e.detail, u32::from);
                            let kind = match logical {
                                1 => MouseKind::LeftDown,
                                4..=7 => MouseKind::Wheel,
                                _ => MouseKind::OtherDown,
                            };
                            on(watcher.mouse(kind, e.sourceid, SentKind::Button, e.detail));
                        }
                        (Event::XinputRawMotion(e), Watch::Mouse(on)) => {
                            on(watcher.mouse(MouseKind::Move, e.sourceid, SentKind::Motion, 0));
                        }
                        (Event::XinputRawTouchBegin(e), Watch::Mouse(on)) => {
                            on(watcher.mouse(
                                MouseKind::OtherDown,
                                e.sourceid,
                                SentKind::Button,
                                0,
                            ));
                        }
                        // Escape comes here too while it is grabbed: the raw event tells of it.
                        _ => {}
                    }
                }
                alive.store(false, Ordering::Relaxed);
            })?
    };
    Ok(Hook {
        conn,
        wake,
        alive,
        escape,
        thread: Some(thread),
    })
}

/// Calls `on` for each key, on a thread of the watch. While it lasts, Escape is grabbed and
/// does not reach any app; no other key can be kept from the app, so what `on` returns is not
/// used here.
pub fn watch_keyboard(on: fn(KeyPress) -> bool) -> Result<Hook> {
    watch_keyboard_on(None, move |press| {
        on(press);
    })
}

/// Calls `on` for each movement and button of the mouse, on a thread of the watch.
pub fn watch_mouse(on: fn(Mouse)) -> Result<Hook> {
    watch_mouse_on(None, on)
}

pub fn watch_keyboard_on(
    display: Option<&str>,
    on: impl Fn(KeyPress) + Send + 'static,
) -> Result<Hook> {
    watch(display, Watch::Keyboard(Box::new(on)))
}

pub fn watch_mouse_on(display: Option<&str>, on: impl Fn(Mouse) + Send + 'static) -> Result<Hook> {
    watch(display, Watch::Mouse(Box::new(on)))
}

impl Drop for Hook {
    fn drop(&mut self) {
        if let Some((root, code)) = self.escape {
            let mut grabs = ESCAPE_GRABS.lock().unwrap_or_else(|e| e.into_inner());
            grabs.retain(|(c, ..)| !Arc::ptr_eq(c, &self.conn));
            ungrab_escape(&self.conn, root, code);
        }
        let message = ClientMessageEvent::new(32, self.wake, AtomEnum::PRIMARY, [0u32; 5]);
        let sent = self
            .conn
            .send_event(false, self.wake, EventMask::NO_EVENT, message)
            .is_ok()
            && self.conn.flush().is_ok();
        if let Some(thread) = self.thread.take()
            && sent
            && thread.thread().id() != std::thread::current().id()
        {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_physical_device_is_the_users() {
        let real = Path::new("/sys/devices/pci0000:00/usb1/input/input5/event5");
        let node = Some("/dev/input/event5");
        assert!(!is_synthetic_device(true, false, node, Some(real)));
        // Bluetooth LE mice come through uhid, and are real.
        let ble = Path::new("/sys/devices/virtual/misc/uhid/0005:046D/input/input9/event9");
        assert!(!is_synthetic_device(true, false, node, Some(ble)));
        let uinput = Path::new("/sys/devices/virtual/input/input30/event20");
        assert!(is_synthetic_device(true, false, node, Some(uinput)));
        assert!(is_synthetic_device(true, true, node, Some(real)), "XTEST");
        assert!(
            is_synthetic_device(false, false, node, Some(real)),
            "a master"
        );
        assert!(
            is_synthetic_device(true, false, None, Some(real)),
            "no node"
        );
        assert!(is_synthetic_device(true, false, node, None), "not told");
    }

    #[test]
    fn the_super_key_is_never_sent() {
        for key in [VK_SUPER, 0x5c, VK_UNKNOWN] {
            assert_eq!(keysym_of(key), None);
        }
        assert_eq!(key_of(0xffeb), VK_SUPER);
        assert_eq!(key_of(0x6a), 0x4a);
        assert_eq!(key_of(0xff0d), 0x0d);
        assert_eq!(keysym_of_char('ñ'), 0xf1);
        assert_eq!(keysym_of_char('€'), 0x0100_20ac);
    }
}
