//! The user's side of the safety gate (see `agent`): what their hand on the mouse or the keyboard
//! does while a task runs. The resident app and the terminal share it.
//!
//! - Taking over (a click, the wheel, a real movement, a key) pauses the task.
//! - A risky step is confirmed only by a physical click on the control, or by the physical key:
//!   never by input a program sends, Wayfinder's own included (see `platform::input`).
//! - Without a watch on the keyboard and the mouse, no task runs.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use log::warn;

use crate::act;
use crate::agent::{Confirmation, Gate};
use crate::config::{MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use crate::platform::input::{self, Hook, KeyPress, Mouse, MouseKind};
use crate::uia::Rect;
use crate::voice::Flags;

/// What the user did, for whoever runs the task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// They took over.
    Pause,
    /// Their answer to a risky step: whether they did it themselves.
    Confirm(bool),
    /// Shift tapped alone: listen.
    Interject,
    /// Shift went down alone (a hold, if it stays down).
    ShiftDown,
    /// A held Shift was let go.
    ShiftUp,
}

type Sink = Arc<dyn Fn(Signal) + Send + Sync>;
static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Who is told what the user does.
pub fn listen(sink: impl Fn(Signal) + Send + Sync + 'static) {
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(sink));
}

fn tell(signal: Signal) {
    let sink = SINK.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(sink) = sink {
        sink(signal);
    }
}

/// What the gate watches for: nothing, input that pauses the run, or the user's own action on a
/// risky step.
const GATE_OFF: u8 = 0;
const GATE_RUN: u8 = 1;
const GATE_CONFIRM: u8 = 2;
/// The user has the screen (cookies, a sign-in): nothing they do pauses or answers anything.
const GATE_WAIT: u8 = 3;
/// When the user last did something.
static LAST_INPUT: Mutex<Option<Instant>> = Mutex::new(None);

fn touched() {
    *LAST_INPUT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
}
static GATE: AtomicU8 = AtomicU8::new(GATE_OFF);
static PAUSE_SENT: AtomicBool = AtomicBool::new(false);
/// A physical mouse movement farther than this from where the run started pauses it.
const TAKE_OVER_PIXELS: i64 = 100;
static ORIGIN_X: AtomicI32 = AtomicI32::new(0);
static ORIGIN_Y: AtomicI32 = AtomicI32::new(0);
/// The risky step's control, which the user's own click confirms; no rectangle: a key confirms.
static CONFIRM_HAS_RECT: AtomicBool = AtomicBool::new(false);
static CONFIRM_RECT: [AtomicI32; 4] = [const { AtomicI32::new(0) }; 4];
static CONFIRM_KEY: AtomicU32 = AtomicU32::new(0);
/// The modifiers that go with that key, and the window that click has to land on.
static CONFIRM_MODIFIERS: AtomicU32 = AtomicU32::new(0);
static CONFIRM_WINDOW: AtomicIsize = AtomicIsize::new(0);
/// The task was paused by nothing but the mouse moving.
static MOVED_ONLY: AtomicBool = AtomicBool::new(false);
/// Since when a risky step waits: what was pressed before the user could see it answers nothing.
static CONFIRM_SINCE: Mutex<Option<Instant>> = Mutex::new(None);
const ARMED_AFTER: Duration = Duration::from_millis(400);

/// Shift is down, alone so far (no other key since it went down), and since when.
static SHIFT_DOWN: AtomicBool = AtomicBool::new(false);
static SHIFT_ALONE: AtomicBool = AtomicBool::new(false);
static SHIFT_SINCE: AtomicU32 = AtomicU32::new(0);
/// Shift is being held to talk (push to talk).
static SHIFT_HELD: AtomicBool = AtomicBool::new(false);
/// A tap, not a hold: Shift up within this many milliseconds.
const SHIFT_TAP_MS: u32 = 700;

/// The hotkeys (modifiers, key): pressing one is not taking over, the hotkey's own handler says
/// what it does.
static HOTKEYS: Mutex<Vec<(u32, u32)>> = Mutex::new(Vec::new());

pub fn set_hotkeys(hotkeys: Vec<(u32, u32)>) {
    *HOTKEYS.lock().unwrap_or_else(|e| e.into_inner()) = hotkeys;
}

static KEYS: Mutex<Option<Hook>> = Mutex::new(None);
static MOUSE: Mutex<Option<Hook>> = Mutex::new(None);

/// Puts a watch in place, or takes it away. True when there is a live one after.
fn set_watch(
    slot: &Mutex<Option<Hook>>,
    on: bool,
    watch: impl FnOnce() -> Result<Hook>,
    failed: &str,
) -> bool {
    let mut hook = slot.lock().unwrap_or_else(|e| e.into_inner());
    if on && !hook.as_ref().is_some_and(Hook::alive) {
        *hook = None;
        match watch() {
            Ok(new) => *hook = Some(new),
            Err(e) => warn!("{failed}: {e:#}"),
        }
    } else if !on {
        *hook = None;
    }
    hook.is_some()
}

/// Watches the keyboard with `on_key` (which takes Escape for its own and passes the rest to
/// `key_event`), or stops.
pub fn watch_keys(on: bool, on_key: fn(KeyPress) -> bool) -> bool {
    let watching = KEYS.lock().unwrap_or_else(|e| e.into_inner()).is_some();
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
    )
}

/// Where the pointer is now: moving it farther than `TAKE_OVER_PIXELS` from here pauses the run.
pub fn remember_origin() {
    let (x, y) = input::pointer().unwrap_or_default();
    ORIGIN_X.store(x, Ordering::Relaxed);
    ORIGIN_Y.store(y, Ordering::Relaxed);
    PAUSE_SENT.store(false, Ordering::Relaxed);
}

/// Something other than a movement paused the task: that pause stays.
pub fn keep_pause() {
    MOVED_ONLY.store(false, Ordering::Relaxed);
}

/// Whether Shift is down, alone: held long enough, it talks to the task. Marks it held.
pub fn shift_is_held() -> bool {
    let held = SHIFT_DOWN.load(Ordering::Relaxed) && SHIFT_ALONE.load(Ordering::Relaxed);
    if held {
        SHIFT_HELD.store(true, Ordering::Relaxed);
    }
    held
}

/// The "do it" gate, as the worker sees it. `on_key` is the keyboard's watch of its program.
pub struct TaskGate {
    pub on_key: fn(KeyPress) -> bool,
}

impl Gate for TaskGate {
    fn watch(&self, on: bool) -> bool {
        if !on {
            GATE.store(GATE_OFF, Ordering::Relaxed);
            set_watch(&MOUSE, false, || input::watch_mouse(gate_mouse), "");
            return true;
        }
        remember_origin();
        let watching = watch_keys(true, self.on_key)
            && set_watch(
                &MOUSE,
                true,
                || input::watch_mouse(gate_mouse),
                "the mouse cannot be watched",
            );
        GATE.store(
            if watching { GATE_RUN } else { GATE_OFF },
            Ordering::Relaxed,
        );
        watching
    }

    fn alive(&self) -> bool {
        [&KEYS, &MOUSE].iter().all(|slot| {
            slot.lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(Hook::alive)
        })
    }

    fn expect(&self, window: isize, modifiers: u32) {
        CONFIRM_WINDOW.store(window, Ordering::Relaxed);
        CONFIRM_MODIFIERS.store(modifiers, Ordering::Relaxed);
    }

    fn forgive_moves(&self, flags: &Flags) {
        if MOVED_ONLY.swap(false, Ordering::Relaxed) {
            flags.paused.store(false, Ordering::Relaxed);
        }
        if !flags.paused.load(Ordering::Relaxed) {
            remember_origin();
        }
    }

    fn hand_over(&self, on: bool) {
        if on {
            *LAST_INPUT.lock().unwrap_or_else(|e| e.into_inner()) = None;
            GATE.store(GATE_WAIT, Ordering::Relaxed);
        } else {
            MOVED_ONLY.store(false, Ordering::Relaxed);
            remember_origin();
            GATE.store(GATE_RUN, Ordering::Relaxed);
        }
    }

    fn still_for(&self) -> Option<Duration> {
        LAST_INPUT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|at| at.elapsed())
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
        let since = Instant::now();
        *CONFIRM_SINCE.lock().unwrap_or_else(|e| e.into_inner()) = Some(since);
        GATE.store(GATE_CONFIRM, Ordering::Relaxed);
        let answer = loop {
            match flags.confirm.load(Ordering::Relaxed) {
                1 => break Confirmation::Done,
                2 => break Confirmation::No,
                _ => {}
            }
            if flags.cancel.load(Ordering::Relaxed) || !self.alive() {
                break Confirmation::No;
            }
            if flags.interject.load(Ordering::Relaxed) {
                break Confirmation::Talk;
            }
            if since.elapsed() > crate::agent::CONFIRM_LIMIT {
                break Confirmation::TimedOut;
            }
            std::thread::sleep(Duration::from_millis(30));
        };
        remember_origin();
        GATE.store(GATE_RUN, Ordering::Relaxed);
        answer
    }
}

fn armed() -> bool {
    CONFIRM_SINCE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some_and(|at| at.elapsed() >= ARMED_AFTER)
}

/// What a button is to a risky step that waits for a click: the user's own left click on the
/// control, with its window there, confirms it; any other click of theirs is a no. A program's
/// is neither.
fn click_confirms(kind: MouseKind, injected: bool, inside: bool) -> Option<bool> {
    let button = matches!(kind, MouseKind::LeftDown | MouseKind::OtherDown);
    (button && !injected).then_some(kind == MouseKind::LeftDown && inside)
}

/// The user taking over: a click, the wheel, or a real movement of the mouse pauses a task. On a
/// risky step, the user's own left click on the control confirms it (and goes through to the
/// app). What another program sends pauses too, and never confirms.
pub fn gate_mouse(mouse: Mouse) {
    let button = matches!(mouse.kind, MouseKind::LeftDown | MouseKind::OtherDown);
    if mouse.own {
        // Wayfinder moved the pointer: measure the user's moves from there.
        if mouse.kind == MouseKind::Move {
            ORIGIN_X.store(mouse.x, Ordering::Relaxed);
            ORIGIN_Y.store(mouse.y, Ordering::Relaxed);
        }
        return;
    }
    touched();
    // Shift held through a click or the wheel was not a tap.
    let wheel = mouse.kind == MouseKind::Wheel;
    if button || wheel {
        SHIFT_ALONE.store(false, Ordering::Relaxed);
    }
    match GATE.load(Ordering::Relaxed) {
        GATE_RUN => {
            if button || wheel {
                keep_pause();
            }
            let moved = mouse.kind == MouseKind::Move && {
                let dx = i64::from(mouse.x - ORIGIN_X.load(Ordering::Relaxed));
                let dy = i64::from(mouse.y - ORIGIN_Y.load(Ordering::Relaxed));
                dx * dx + dy * dy > TAKE_OVER_PIXELS * TAKE_OVER_PIXELS
            };
            if (button || wheel || moved) && !PAUSE_SENT.swap(true, Ordering::Relaxed) {
                MOVED_ONLY.store(moved, Ordering::Relaxed);
                tell(Signal::Pause);
            }
        }
        GATE_CONFIRM if armed() => {
            let r = &CONFIRM_RECT;
            let inside = CONFIRM_HAS_RECT.load(Ordering::Relaxed)
                && mouse.x >= r[0].load(Ordering::Relaxed)
                && mouse.y >= r[1].load(Ordering::Relaxed)
                && mouse.x <= r[2].load(Ordering::Relaxed)
                && mouse.y <= r[3].load(Ordering::Relaxed)
                && act::covers(CONFIRM_WINDOW.load(Ordering::Relaxed), mouse.x, mouse.y);
            if let Some(yes) = click_confirms(mouse.kind, mouse.injected, inside) {
                tell(Signal::Confirm(yes));
            }
        }
        _ => {}
    }
}

/// Who sent a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFrom {
    Keyboard,
    /// A program that is not Wayfinder: one that remaps the keyboard, the on-screen keyboard, a
    /// remote desktop. What the user does goes through it, so it counts as theirs, except to
    /// confirm a risky step.
    Program,
    /// Wayfinder itself (see `act::OWN_INPUT`).
    Wayfinder,
}

pub fn key_from(injected: bool, mark: usize) -> KeyFrom {
    match (injected, mark) {
        (true, act::OWN_INPUT) => KeyFrom::Wayfinder,
        (true, _) => KeyFrom::Program,
        (false, _) => KeyFrom::Keyboard,
    }
}

/// What a key is to a risky step that waits for `wanted` (0: for a click): that key confirms it
/// and any other is a no. The right key from a program is neither: only the user's own hand on
/// the keyboard confirms.
fn key_confirms(vk: u32, held: u32, wanted: (u32, u32), from: KeyFrom) -> Option<bool> {
    let right = wanted.0 != 0 && (vk, held) == wanted;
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
                tell(Signal::ShiftDown);
            }
        }
        return;
    }
    SHIFT_DOWN.store(false, Ordering::Relaxed);
    // Let go after holding it to talk: what was said is complete.
    if SHIFT_HELD.swap(false, Ordering::Relaxed) {
        SHIFT_ALONE.store(false, Ordering::Relaxed);
        tell(Signal::ShiftUp);
        return;
    }
    let quick = time.wrapping_sub(SHIFT_SINCE.load(Ordering::Relaxed)) <= SHIFT_TAP_MS;
    if SHIFT_ALONE.swap(false, Ordering::Relaxed) && quick && in_task {
        tell(Signal::Interject);
    }
}

/// The modifiers that are down, as hotkeys count them; the Super key too.
fn held_modifiers() -> u32 {
    [
        (MOD_CONTROL, 0x11),
        (MOD_ALT, 0x12),
        (MOD_SHIFT, 0x10),
        (MOD_WIN, 0x5b),
    ]
    .iter()
    .filter(|&&(_, code)| input::is_down(code))
    .fold(0, |all, &(flag, _)| all | flag)
}

fn is_hotkey(vk: u32) -> bool {
    let hotkeys = HOTKEYS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    hotkeys.iter().any(|&(modifiers, key)| {
        key == vk
            && [(MOD_CONTROL, 0x11), (MOD_ALT, 0x12), (MOD_SHIFT, 0x10)]
                .iter()
                .all(|&(flag, code)| (modifiers & flag != 0) == input::is_down(code))
    })
}

/// A key of the user's during "do it": it pauses the task (a modifier alone does not, nor do
/// Wayfinder's own hotkeys); on a risky step it answers it (see `key_confirms`).
fn gate_key(vk: u32, from: KeyFrom) {
    const MODIFIERS: [u16; 9] = [0x10, 0x11, 0x12, 0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5];
    if MODIFIERS.contains(&(vk as u16)) || vk == 0x5B || vk == 0x5C {
        return;
    }
    match GATE.load(Ordering::Relaxed) {
        GATE_RUN => {
            if !is_hotkey(vk) {
                keep_pause();
                if !PAUSE_SENT.swap(true, Ordering::Relaxed) {
                    tell(Signal::Pause);
                }
            }
        }
        GATE_CONFIRM if armed() => {
            let wanted = (
                CONFIRM_KEY.load(Ordering::Relaxed),
                CONFIRM_MODIFIERS.load(Ordering::Relaxed),
            );
            if let Some(yes) = key_confirms(vk, held_modifiers(), wanted, from) {
                tell(Signal::Confirm(yes));
            }
        }
        _ => {}
    }
}

/// Every key but Escape, which the program's watch deals with. Wayfinder's own pass unseen.
pub fn key_event(press: KeyPress) {
    let from = key_from(press.injected, press.mark);
    if from == KeyFrom::Wayfinder {
        return;
    }
    let vk = u32::from(press.key);
    touched();
    if press.key != act::VK_ESCAPE.0 && press.down {
        gate_key(vk, from);
    }
    shift_tap(vk, press.down, press.time);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_users_own_input_confirms() {
        assert_eq!(key_from(false, 0), KeyFrom::Keyboard);
        assert_eq!(key_from(true, act::OWN_INPUT), KeyFrom::Wayfinder);
        assert_eq!(key_from(true, 0), KeyFrom::Program);
        let enter = (13, 0);
        assert_eq!(key_confirms(13, 0, enter, KeyFrom::Keyboard), Some(true));
        assert_eq!(key_confirms(13, 0, enter, KeyFrom::Program), None);
        assert_eq!(key_confirms(13, 0, enter, KeyFrom::Wayfinder), None);
        assert_eq!(key_confirms(65, 0, enter, KeyFrom::Keyboard), Some(false));
        assert_eq!(key_confirms(13, 0, (0, 0), KeyFrom::Program), Some(false));
        // The modifiers count: Enter is not Ctrl+Enter.
        let send = (13, MOD_CONTROL);
        assert_eq!(key_confirms(13, 0, send, KeyFrom::Keyboard), Some(false));
        assert_eq!(
            key_confirms(13, MOD_CONTROL, send, KeyFrom::Keyboard),
            Some(true)
        );
        assert_eq!(
            key_confirms(13, MOD_SHIFT, enter, KeyFrom::Keyboard),
            Some(false)
        );
        let left = MouseKind::LeftDown;
        assert_eq!(click_confirms(left, false, true), Some(true));
        assert_eq!(click_confirms(left, true, true), None, "a program's click");
        assert_eq!(click_confirms(left, false, false), Some(false));
        assert_eq!(
            click_confirms(MouseKind::OtherDown, false, true),
            Some(false)
        );
        assert_eq!(click_confirms(MouseKind::Move, false, true), None);
    }
}
