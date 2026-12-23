//! Global hotkeys (`XGrabKey`): the key combination reaches Wayfinder and no other program.

use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow, bail};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode,
    ModMask, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use crate::config::{MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};

const NUM_LOCK: u32 = 0xff7f;
const SCROLL_LOCK: u32 = 0xff14;

#[derive(Debug, Clone, Copy)]
struct Grab {
    id: i32,
    modifiers: u16,
    code: u8,
}

/// The hotkeys grabbed, let go when dropped.
pub struct Hotkeys {
    conn: Arc<RustConnection>,
    root: u32,
    /// Only to wake the thread that waits for keys.
    wake: u32,
    grabs: Arc<Mutex<Vec<Grab>>>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for Hotkeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hotkeys")
    }
}

/// The X modifiers of `config::parse_hotkey`'s.
fn x_modifiers(modifiers: u32) -> u16 {
    [
        (MOD_ALT, ModMask::M1),
        (MOD_CONTROL, ModMask::CONTROL),
        (MOD_SHIFT, ModMask::SHIFT),
        (MOD_WIN, ModMask::M4),
    ]
    .into_iter()
    .filter(|(ours, _)| modifiers & ours != 0)
    .fold(0, |all, (_, x)| all | u16::from(x))
}

/// Escape's virtual-key code: the one key grabbed alone, and only while a request runs.
pub const ESCAPE: u32 = 0x1b;

/// The keysym of a virtual-key code of `config::parse_hotkey`.
fn keysym(key: u32) -> Option<u32> {
    match key {
        ESCAPE => Some(0xff1b),
        0x20 | 0x30..=0x39 => Some(key),
        // Letters: the unshifted symbol.
        0x41..=0x5a => Some(key + 0x20),
        // F1 to F24.
        0x70..=0x87 => Some(0xffbe + key - 0x70),
        _ => None,
    }
}

/// The key codes that carry `wanted`.
fn codes(conn: &RustConnection, wanted: u32) -> Result<Vec<u8>> {
    let setup = conn.setup();
    let (first, last) = (setup.min_keycode, setup.max_keycode);
    let map = conn
        .get_keyboard_mapping(first, last - first + 1)?
        .reply()?;
    let per = usize::from(map.keysyms_per_keycode).max(1);
    Ok(map
        .keysyms
        .chunks(per)
        .zip(first..=last)
        .filter(|(symbols, _)| symbols.iter().take(2).any(|&s| s == wanted))
        .map(|(_, code)| code)
        .collect())
}

/// Caps Lock, Num Lock and Scroll Lock as modifiers, in every combination: a hotkey works
/// whether they are on or off.
fn locks(conn: &RustConnection) -> Result<Vec<u16>> {
    let map = conn.get_modifier_mapping()?.reply()?;
    let per = usize::from(map.keycodes_per_modifier()).max(1);
    let mut singles = vec![u16::from(ModMask::LOCK)];
    for symbol in [NUM_LOCK, SCROLL_LOCK] {
        let wanted = codes(conn, symbol)?;
        let held = map
            .keycodes
            .chunks(per)
            .position(|keys| keys.iter().any(|k| wanted.contains(k)));
        if let Some(bit) = held {
            singles.push(1 << bit);
        }
    }
    let mut all = vec![0];
    for single in singles {
        let more: Vec<u16> = all.iter().map(|m| m | single).collect();
        all.extend(more);
    }
    all.sort_unstable();
    all.dedup();
    Ok(all)
}

impl Hotkeys {
    /// `notify` gets the id of each hotkey pressed, on a thread of its own.
    pub fn new(notify: Box<dyn Fn(i32) + Send>) -> Result<Self> {
        Self::on(None, notify)
    }

    pub(super) fn on(display: Option<&str>, notify: Box<dyn Fn(i32) + Send>) -> Result<Self> {
        let (conn, screen) = x11rb::connect(display).context("no X server to ask (DISPLAY)")?;
        let root = conn.setup().roots[screen].root;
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
        let grabs: Arc<Mutex<Vec<Grab>>> = Arc::default();
        let thread = {
            let (conn, grabs) = (conn.clone(), grabs.clone());
            std::thread::Builder::new()
                .name("hotkeys".into())
                .spawn(move || listen(&conn, &grabs, &notify))?
        };
        Ok(Self {
            conn,
            root,
            wake,
            grabs,
            thread: Some(thread),
        })
    }

    /// Grabs a hotkey: modifiers and key as `config::parse_hotkey` gives them. An error when
    /// another program holds it.
    pub fn add(&self, id: i32, modifiers: u32, key: u32) -> Result<()> {
        let symbol = keysym(key).context("not a key a hotkey can have")?;
        let code = *codes(&self.conn, symbol)?
            .first()
            .context("the keyboard has no such key")?;
        let modifiers = x_modifiers(modifiers);
        if modifiers == 0 && key != ESCAPE {
            bail!("a hotkey needs Ctrl, Alt, Shift or Win");
        }
        let locks = locks(&self.conn)?;
        for (i, lock) in locks.iter().enumerate() {
            let grabbed = self
                .conn
                .grab_key(
                    false,
                    self.root,
                    ModMask::from(modifiers | lock),
                    code,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                )?
                .check();
            if let Err(e) = grabbed {
                for lock in &locks[..i] {
                    self.conn
                        .ungrab_key(code, self.root, ModMask::from(modifiers | lock))?;
                }
                self.conn.flush()?;
                return Err(anyhow!("another program holds that hotkey ({e})"));
            }
        }
        self.grabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Grab {
                id,
                modifiers,
                code,
            });
        Ok(())
    }

    /// Lets go of the hotkey added as `id`.
    pub fn remove(&self, id: i32) -> Result<()> {
        let locks = locks(&self.conn)?;
        let mut grabs = self.grabs.lock().unwrap_or_else(|e| e.into_inner());
        for grab in grabs.iter().filter(|g| g.id == id) {
            for lock in &locks {
                let modifiers = ModMask::from(grab.modifiers | lock);
                self.conn
                    .ungrab_key(grab.code, self.root, modifiers)?
                    .check()?;
            }
        }
        grabs.retain(|g| g.id != id);
        Ok(())
    }
}

fn listen(conn: &RustConnection, grabs: &Mutex<Vec<Grab>>, notify: &dyn Fn(i32)) {
    let held = u16::from(ModMask::SHIFT | ModMask::CONTROL | ModMask::M1 | ModMask::M4);
    // A key held down repeats as a release and a press at the same moment.
    let mut released: Option<(u8, u32)> = None;
    loop {
        match conn.wait_for_event() {
            Ok(Event::KeyPress(e)) => {
                if released.take() == Some((e.detail, e.time)) {
                    continue;
                }
                let state = u16::from(e.state) & held;
                let id = grabs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .find(|g| g.code == e.detail && g.modifiers == state)
                    .map(|g| g.id);
                if let Some(id) = id {
                    notify(id);
                }
            }
            Ok(Event::KeyRelease(e)) => released = Some((e.detail, e.time)),
            Ok(Event::ClientMessage(_)) => return,
            Ok(_) => {}
            Err(e) => {
                log::error!("the hotkeys stopped: {e}");
                return;
            }
        }
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        // Let go by name, not only by closing: the connection may outlive this.
        for grab in self
            .grabs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            for lock in locks(&self.conn).unwrap_or_default() {
                let modifiers = ModMask::from(grab.modifiers | lock);
                let _ = self.conn.ungrab_key(grab.code, self.root, modifiers);
            }
        }
        let message = ClientMessageEvent::new(32, self.wake, AtomEnum::PRIMARY, [0u32; 5]);
        // With no event mask, it goes to the window's maker: this connection.
        let sent = self
            .conn
            .send_event(false, self.wake, EventMask::NO_EVENT, message)
            .is_ok()
            && self.conn.flush().is_ok();
        if let Some(thread) = self.thread.take()
            && sent
        {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    use super::super::test_server::{Server, missing};
    use super::*;
    use crate::config::parse_hotkey;

    #[test]
    fn keys_and_modifiers_are_those_of_the_settings() {
        let (modifiers, key) = parse_hotkey("Ctrl+Alt+Space").unwrap();
        assert_eq!(x_modifiers(modifiers), 4 | 8);
        assert_eq!(keysym(key), Some(0x20));
        let (modifiers, key) = parse_hotkey("Win+Shift+K").unwrap();
        assert_eq!(x_modifiers(modifiers), 64 | 1);
        assert_eq!(keysym(key), Some(0x6b));
        assert_eq!(keysym(parse_hotkey("Alt+F2").unwrap().1), Some(0xffbf));
    }

    #[test]
    fn a_hotkey_is_heard_with_the_locks_on_and_is_taken_only_once() {
        let Some(server) = Server::plain() else {
            return;
        };
        // Keys are sent only to the test's own server.
        let xdotool = |args: &[&str]| {
            Command::new("xdotool")
                .args(args)
                .env("DISPLAY", &server.display)
                .status()
                .is_ok_and(|s| s.success())
        };
        let (tx, rx) = channel();
        let keys = Hotkeys::on(
            Some(&server.display),
            Box::new(move |id| {
                let _ = tx.send(id);
            }),
        )
        .unwrap();
        let (modifiers, key) = parse_hotkey("Ctrl+Alt+Space").unwrap();
        keys.add(7, modifiers, key).unwrap();
        let other = Hotkeys::on(Some(&server.display), Box::new(|_| {})).unwrap();
        assert!(other.add(1, modifiers, key).is_err(), "already held");
        let wait = Duration::from_secs(5);
        if !xdotool(&["key", "ctrl+alt+space"]) {
            missing("xdotool");
            return;
        }
        assert_eq!(rx.recv_timeout(wait), Ok(7));
        for lock in ["Caps_Lock", "Num_Lock"] {
            assert!(xdotool(&["key", lock]));
            assert!(xdotool(&["key", "ctrl+alt+space"]));
            assert_eq!(rx.recv_timeout(wait), Ok(7), "{lock}");
        }
        // Another combination is not it.
        assert!(xdotool(&["key", "ctrl+space"]));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        // Escape alone, held only for a while.
        assert!(keys.add(8, 0, 0x20).is_err(), "no other key goes alone");
        keys.add(8, 0, ESCAPE).unwrap();
        assert!(xdotool(&["key", "Escape"]));
        assert_eq!(rx.recv_timeout(wait), Ok(8));
        keys.remove(8).unwrap();
        other.add(2, 0, ESCAPE).unwrap();
        assert!(xdotool(&["key", "Escape"]));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        drop(keys);
        other.add(1, modifiers, key).unwrap();
    }
}
