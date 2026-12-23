//! The top-level windows, asked of the X server.
//!
//! They are listed with `XQueryTree`, not with the window manager's list: notifications, menus
//! and launchers (override-redirect) show on screen and are in no such list. A window that
//! cannot be told whose it is stays in the list with an empty `process`, which makes it private
//! (see `uia::ForegroundWindow::is_identified`). Nothing here changes the desktop.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::ReplyError;
use x11rb::protocol::res::{self, ConnectionExt as _};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ClientMessageEvent, ConnectionExt as _, EventMask, MapState, WindowClass,
};
use x11rb::rust_connection::RustConnection;

use super::{a11y, process};
use crate::uia::{ForegroundWindow, Rect, Surface};

/// A window that shows on screen, as the window system tells of it.
#[derive(Debug, Clone)]
pub struct OnScreen {
    pub window: ForegroundWindow,
    pub surface: Surface,
    /// The child of the root that holds it: itself, unless a window manager framed it.
    pub(super) frame: u32,
    /// One the user can switch to (in the taskbar and Alt+Tab).
    pub switchable: bool,
}

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        UTF8_STRING,
        WM_STATE,
        WM_CLIENT_MACHINE,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_ACTIVE_WINDOW,
        _NET_CLIENT_LIST,
        _NET_WM_WINDOW_OPACITY,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_NORMAL,
        _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_STATE,
        _NET_WM_STATE_SKIP_TASKBAR,
        _GTK_FRAME_EXTENTS,
        _WAYFINDER_OVERLAY,
    }
}

/// The most of a title or another text property that is read, in 4-byte units.
const TEXT_UNITS: u32 = 4096;
/// How far below a child of the root a reparenting window manager puts the app's window.
const FRAME_DEPTH: usize = 3;

pub(super) struct X {
    pub(super) conn: RustConnection,
    pub(super) screen: usize,
    pub(super) root: u32,
    atoms: Atoms,
    has_res: bool,
    has_shape: bool,
}

/// What a window says of itself and of the process that made it.
#[derive(Debug, Default)]
struct Owner {
    comm: String,
    exe: Option<PathBuf>,
}

/// The names of a process of this PC; empty when it cannot be told.
fn owner_of(pid: Option<u32>) -> Owner {
    let Some(pid) = pid else {
        return Owner::default();
    };
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .map(|c| c.trim().to_string())
        .unwrap_or_default();
    let exe = process::path(pid).ok().map(|path| {
        // The program was replaced (an update) while it ran.
        match path.to_str().and_then(|p| p.strip_suffix(" (deleted)")) {
            Some(before) => PathBuf::from(before),
            None => path,
        }
    });
    Owner { comm, exe }
}

/// A window put together from what was read of it. `class` is `WM_CLASS`: instance and class.
fn described(
    handle: u32,
    title: String,
    class: Vec<String>,
    owner: Owner,
    rect: Rect,
) -> ForegroundWindow {
    let process = owner
        .exe
        .as_ref()
        .and_then(|e| e.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        // A name a process gives itself (`comm`) does not say what program it is.
        .unwrap_or_default();
    let mut aliases = class;
    aliases.push(owner.comm);
    aliases.extend(owner.exe.map(|e| e.to_string_lossy().into_owned()));
    aliases.retain(|a| !a.is_empty());
    ForegroundWindow {
        hwnd: handle as isize,
        title,
        app: process.clone(),
        process,
        rect,
        aliases,
    }
}

/// An X error about one window (most often: it is gone) is `None`; a broken connection is not.
fn about_window<T>(reply: std::result::Result<T, ReplyError>) -> Result<Option<T>> {
    match reply {
        Ok(value) => Ok(Some(value)),
        Err(ReplyError::X11Error(_)) => Ok(None),
        Err(e) => Err(e).context("the X server does not answer"),
    }
}

impl X {
    pub(super) fn connect(display: Option<&str>) -> Result<Self> {
        let (conn, screen) = x11rb::connect(display).context("no X server to ask (DISPLAY)")?;
        let root = conn.setup().roots[screen].root;
        let atoms = Atoms::new(&conn)?.reply()?;
        let has_res = conn
            .extension_information(res::X11_EXTENSION_NAME)?
            .is_some()
            && conn.res_query_version(1, 2)?.reply().is_ok();
        let has_shape = conn
            .extension_information(shape::X11_EXTENSION_NAME)?
            .is_some()
            && conn.shape_query_version()?.reply().is_ok();
        Ok(Self {
            conn,
            screen,
            root,
            atoms,
            has_res,
            has_shape,
        })
    }

    pub(super) fn property(
        &self,
        window: u32,
        atom: impl Into<Atom>,
    ) -> Option<xproto::GetPropertyReply> {
        let reply = self
            .conn
            .get_property(false, window, atom.into(), AtomEnum::ANY, 0, TEXT_UNITS)
            .ok()?
            .reply()
            .ok()?;
        (reply.type_ != x11rb::NONE).then_some(reply)
    }

    pub(super) fn numbers(&self, window: u32, atom: impl Into<Atom>) -> Vec<u32> {
        self.property(window, atom)
            .and_then(|p| p.value32().map(Iterator::collect))
            .unwrap_or_default()
    }

    /// A text property; Latin-1 unless its type is UTF-8.
    pub(super) fn text(&self, window: u32, atom: impl Into<Atom>) -> Option<String> {
        let p = self.property(window, atom)?;
        Some(if p.type_ == self.atoms.UTF8_STRING {
            String::from_utf8_lossy(&p.value).into_owned()
        } else {
            p.value.iter().map(|&b| b as char).collect()
        })
    }

    fn title(&self, window: u32) -> String {
        self.text(window, self.atoms._NET_WM_NAME)
            .filter(|t| !t.is_empty())
            .or_else(|| self.text(window, AtomEnum::WM_NAME))
            .unwrap_or_default()
            .trim_end_matches('\0')
            .to_string()
    }

    fn class(&self, window: u32) -> Vec<String> {
        self.text(window, AtomEnum::WM_CLASS)
            .unwrap_or_default()
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// The process on this PC that made a window. The server's word (XRes) is taken over the
    /// window's own `_NET_WM_PID`, which is only asked of a server without XRes.
    fn pid(&self, window: u32) -> Option<u32> {
        if self.has_res {
            let spec = res::ClientIdSpec {
                client: window,
                mask: res::ClientIdMask::LOCAL_CLIENT_PID,
            };
            let reply = self.conn.res_query_client_ids(&[spec]).ok()?.reply().ok()?;
            return reply.ids.iter().find_map(|id| id.value.first().copied());
        }
        let machine = self.text(window, self.atoms.WM_CLIENT_MACHINE)?;
        let here = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
        (machine.trim_end_matches('\0') == here.trim()).then(|| {
            self.numbers(window, self.atoms._NET_WM_PID)
                .first()
                .copied()
        })?
    }

    /// Where a window is on the screen, its border included.
    pub(super) fn rect(&self, window: u32) -> Result<Option<Rect>> {
        let Some(g) = about_window(self.conn.get_geometry(window)?.reply())? else {
            return Ok(None);
        };
        let at = self.conn.translate_coordinates(window, self.root, 0, 0)?;
        let Some(at) = about_window(at.reply())? else {
            return Ok(None);
        };
        let border = i32::from(g.border_width);
        let left = i32::from(at.dst_x) - border;
        let top = i32::from(at.dst_y) - border;
        Ok(Some(Rect {
            left,
            top,
            right: left + i32::from(g.width) + 2 * border,
            bottom: top + i32::from(g.height) + 2 * border,
        }))
    }

    pub(super) fn describe(&self, window: u32) -> Result<ForegroundWindow> {
        let rect = self.rect(window)?.context("the window is gone")?;
        let mut found = described(
            window,
            self.title(window),
            self.class(window),
            owner_of(self.pid(window)),
            rect,
        );
        if let Some(top) = self.top_of(window) {
            self.mixed(top, &mut found)?;
        }
        Ok(found)
    }

    /// The app windows a child of the root holds.
    pub(super) fn clients_in(&self, top: u32) -> Result<Vec<u32>> {
        let mut found = Vec::new();
        let mut level = vec![top];
        for _ in 0..=FRAME_DEPTH {
            let mut below = Vec::new();
            for window in level {
                if self.property(window, self.atoms.WM_STATE).is_some() {
                    found.push(window);
                } else {
                    below.extend(self.children(window)?);
                }
            }
            level = below;
        }
        Ok(found)
    }

    /// A frame that holds several apps' windows is private: it is not known which one shows
    /// where. It goes by the names of all of them, so `blocked_windows` finds any.
    fn mixed(&self, top: u32, window: &mut ForegroundWindow) -> Result<()> {
        let clients = self.clients_in(top)?;
        if clients.len() < 2 {
            return Ok(());
        }
        let titles: Vec<String> = clients.iter().map(|&c| self.title(c)).collect();
        window.title = titles.join(" | ");
        for client in clients {
            window.aliases.extend(self.class(client));
            window
                .aliases
                .extend(Some(owner_of(self.pid(client)).comm).filter(|c| !c.is_empty()));
        }
        window.process.clear();
        window.app.clear();
        Ok(())
    }

    fn children(&self, window: u32) -> Result<Vec<u32>> {
        Ok(about_window(self.conn.query_tree(window)?.reply())?
            .map(|t| t.children)
            .unwrap_or_default())
    }

    /// The app's window inside a child of the root: itself, unless a window manager put it in a
    /// frame of its own.
    fn client(&self, top: u32) -> Result<u32> {
        let mut level = vec![top];
        for _ in 0..=FRAME_DEPTH {
            let mut below = Vec::new();
            for window in level {
                if self.property(window, self.atoms.WM_STATE).is_some() {
                    return Ok(window);
                }
                below.extend(self.children(window)?);
            }
            level = below;
        }
        Ok(top)
    }

    /// The child of the root that holds a window.
    pub(super) fn top_of(&self, mut window: u32) -> Option<u32> {
        for _ in 0..32 {
            let tree = self.conn.query_tree(window).ok()?.reply().ok()?;
            if tree.parent == self.root {
                return Some(window);
            }
            if tree.parent == x11rb::NONE {
                return None;
            }
            window = tree.parent;
        }
        None
    }

    pub(super) fn composited(&self) -> bool {
        self.compositor() != x11rb::NONE
    }

    /// The compositor's window, `NONE` without one.
    pub(super) fn compositor(&self) -> u32 {
        let name = format!("_NET_WM_CM_S{}", self.screen);
        let owner = || -> Option<u32> {
            let atom = self.conn.intern_atom(false, name.as_bytes()).ok()?;
            let atom = atom.reply().ok()?.atom;
            let owner = self.conn.get_selection_owner(atom).ok()?;
            Some(owner.reply().ok()?.owner)
        };
        // Not known: taken to be there, so no window is said to hide another.
        owner().unwrap_or(u32::MAX)
    }

    fn surface(&self, top: u32, client: u32, depth: u8, composited: bool) -> Surface {
        let rectangles = |kind| {
            let reply = self.conn.shape_get_rectangles(top, kind).ok()?;
            Some(reply.reply().ok()?.rectangles.len())
        };
        let shaped = self.has_shape
            && self
                .conn
                .shape_query_extents(top)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_none_or(|e| e.bounding_shaped);
        let argb = depth == 32;
        let faded = [top, client].iter().any(|&w| {
            self.numbers(w, self.atoms._NET_WM_WINDOW_OPACITY)
                .first()
                .is_some_and(|&o| o != u32::MAX)
        });
        Surface {
            // With a compositor any window may be drawn faded, by rules it does not tell.
            layered: argb || faded || shaped || composited,
            see_through: argb && self.has_shape && rectangles(shape::SK::INPUT) == Some(0),
            no_picture: false,
        }
    }

    fn window_at(&self, x: i32, y: i32) -> Option<isize> {
        self.on_screen()
            .ok()?
            .into_iter()
            .find(|w| {
                let r = w.window.rect;
                x >= r.left
                    && x < r.right
                    && y >= r.top
                    && y < r.bottom
                    && self.takes_clicks(w.frame, x, y)
            })
            .map(|w| w.window.hwnd)
    }

    /// Whether a click at a point of the screen lands on this window: a bar or a widget may span
    /// the whole screen and take clicks in a corner of it only.
    fn takes_clicks(&self, window: u32, x: i32, y: i32) -> bool {
        if !self.has_shape {
            return true;
        }
        // What cannot be asked is taken to cover.
        let asked = || -> Option<bool> {
            let at = self
                .conn
                .translate_coordinates(
                    self.root,
                    window,
                    i16::try_from(x).ok()?,
                    i16::try_from(y).ok()?,
                )
                .ok()?
                .reply()
                .ok()?;
            let (px, py) = (i32::from(at.dst_x), i32::from(at.dst_y));
            // A click needs both: what the window shows and where it takes input.
            for kind in [shape::SK::BOUNDING, shape::SK::INPUT] {
                let shape = self
                    .conn
                    .shape_get_rectangles(window, kind)
                    .ok()?
                    .reply()
                    .ok()?;
                let inside = shape.rectangles.iter().any(|r| {
                    let (left, top) = (i32::from(r.x), i32::from(r.y));
                    px >= left
                        && px < left + i32::from(r.width)
                        && py >= top
                        && py < top + i32::from(r.height)
                });
                if !inside {
                    return Some(false);
                }
            }
            Some(true)
        };
        asked().unwrap_or(true)
    }

    fn switchable(&self, client: u32, override_redirect: bool, listed: &[u32]) -> bool {
        if override_redirect {
            return false;
        }
        if !listed.contains(&client) && self.property(client, self.atoms.WM_STATE).is_none() {
            return false;
        }
        let types = self.numbers(client, self.atoms._NET_WM_WINDOW_TYPE);
        let app_type = types.is_empty()
            || types.contains(&self.atoms._NET_WM_WINDOW_TYPE_NORMAL)
            || types.contains(&self.atoms._NET_WM_WINDOW_TYPE_DIALOG);
        app_type
            && !self
                .numbers(client, self.atoms._NET_WM_STATE)
                .contains(&self.atoms._NET_WM_STATE_SKIP_TASKBAR)
    }

    /// The property an overlay window carries to be left out of pictures.
    pub(super) fn overlay_mark(&self) -> Atom {
        self.atoms._WAYFINDER_OVERLAY
    }

    /// One of Wayfinder's overlay windows that pictures leave out: marked, not managed by the
    /// window manager and letting every click through. It hides nothing and is never drawn, so
    /// a program that passes for one only takes itself out of the pictures.
    pub(super) fn is_overlay(&self, window: u32, override_redirect: bool) -> bool {
        override_redirect
            && self.has_shape
            && self
                .property(window, self.atoms._WAYFINDER_OVERLAY)
                .is_some()
            && self
                .conn
                .shape_get_rectangles(window, shape::SK::INPUT)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some_and(|r| r.rectangles.is_empty())
    }

    pub(super) fn on_screen(&self) -> Result<Vec<OnScreen>> {
        let tree = self.conn.query_tree(self.root)?.reply()?;
        let screen = self.rect(self.root)?.context("the screen has no size")?;
        let listed = self.numbers(self.root, self.atoms._NET_CLIENT_LIST);
        let composited = self.composited();
        let mut found = Vec::new();
        // The server lists them bottom first.
        for &top in tree.children.iter().rev() {
            let attributes = self.conn.get_window_attributes(top)?.reply();
            let Some(attributes) = about_window(attributes)? else {
                continue;
            };
            if attributes.map_state != MapState::VIEWABLE
                || attributes.class == WindowClass::INPUT_ONLY
                || self.is_overlay(top, attributes.override_redirect)
            {
                continue;
            }
            let Some(rect) = self.rect(top)? else {
                continue;
            };
            if !rect.intersects(&screen) {
                continue;
            }
            let Some(geometry) = about_window(self.conn.get_geometry(top)?.reply())? else {
                continue;
            };
            let client = self.client(top)?;
            let mut window = described(
                client,
                self.title(client),
                self.class(client),
                owner_of(self.pid(client)),
                // The frame's: all of what shows.
                rect,
            );
            self.mixed(top, &mut window)?;
            found.push(OnScreen {
                window,
                surface: self.surface(top, client, geometry.depth, composited),
                frame: top,
                switchable: self.switchable(client, attributes.override_redirect, &listed),
            });
        }
        Ok(found)
    }

    /// The app windows the window manager lists that do not show: those of other desktops.
    /// Only those a user can switch to.
    fn hidden(&self) -> Result<Vec<ForegroundWindow>> {
        let listed = self.numbers(self.root, self.atoms._NET_CLIENT_LIST);
        let mut found = Vec::new();
        for &client in &listed {
            let Some(top) = self.top_of(client) else {
                continue;
            };
            let attributes = self.conn.get_window_attributes(top)?.reply();
            let Some(attributes) = about_window(attributes)? else {
                continue;
            };
            if attributes.map_state == MapState::VIEWABLE
                || !self.switchable(client, attributes.override_redirect, &listed)
            {
                continue;
            }
            // Gone meanwhile: it is not listed.
            if let Ok(window) = self.describe(client) {
                found.push(window);
            }
        }
        Ok(found)
    }

    fn active(&self) -> Option<u32> {
        self.active_or_none().ok().flatten()
    }

    /// The window with the keyboard; `None` when the keyboard is on the desktop itself, as on an
    /// empty one; an error when there is no telling.
    fn active_or_none(&self) -> Result<Option<u32>> {
        let named = self
            .numbers(self.root, self.atoms._NET_ACTIVE_WINDOW)
            .first()
            .copied()
            .filter(|&w| w != x11rb::NONE);
        if named.is_some() {
            return Ok(named);
        }
        let focus = self.conn.get_input_focus()?.reply()?.focus;
        if focus == self.root {
            return Ok(None);
        }
        // 0 is none and 1 follows the pointer.
        if focus <= 1 {
            bail!("no telling which window has the keyboard");
        }
        let top = self
            .top_of(focus)
            .context("the window with the keyboard is gone")?;
        self.client(top).map(Some)
    }

    fn has_keyboard(&self, window: u32) -> bool {
        if self.active() != Some(window) {
            return false;
        }
        let focus = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok());
        let Some(focus) = focus.map(|r| r.focus) else {
            return false;
        };
        // 1 follows the pointer: it goes to whatever is under it.
        focus > 1 && focus != self.root && self.top_of(focus) == self.top_of(window)
    }

    fn bring_to_front(&self, window: u32) -> bool {
        if self.active() == Some(window) {
            return true;
        }
        let message = ClientMessageEvent::new(
            32,
            window,
            self.atoms._NET_ACTIVE_WINDOW,
            // 2: asked by a pager, which window managers follow.
            [2, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        if self
            .conn
            .send_event(false, self.root, mask, message)
            .is_err()
            || self.conn.flush().is_err()
        {
            return false;
        }
        let since = Instant::now();
        while since.elapsed() < FRONT_WAIT {
            std::thread::sleep(Duration::from_millis(30));
            if self.active() == Some(window) {
                return true;
            }
        }
        false
    }

    /// The app windows of the screen's desktops, hidden ones too: those a window manager
    /// manages and those that show.
    fn clients(&self) -> Result<Vec<u32>> {
        let mut found = Vec::new();
        for top in self.children(self.root)? {
            let attributes = self.conn.get_window_attributes(top)?.reply();
            let Some(attributes) = about_window(attributes)? else {
                continue;
            };
            if attributes.class == WindowClass::INPUT_ONLY {
                continue;
            }
            let client = self.client(top)?;
            let managed = self.property(client, self.atoms.WM_STATE).is_some();
            let shows = attributes.map_state == MapState::VIEWABLE
                && self
                    .rect(top)?
                    .is_some_and(|r| r.width() > 1 && r.height() > 1);
            if managed || shows {
                found.push(client);
            }
        }
        Ok(found)
    }

    /// The group a window says it belongs to (`WM_HINTS`).
    fn group(&self, window: u32) -> Option<u32> {
        const HAS_GROUP: u32 = 1 << 6;
        let hints = self.numbers(window, AtomEnum::WM_HINTS);
        let group = *hints.get(8)?;
        (hints.first()? & HAS_GROUP != 0 && group != x11rb::NONE).then_some(group)
    }

    /// The other windows of the same group or process.
    fn relatives(&self, window: u32) -> Result<Vec<u32>> {
        let (pid, group) = (self.pid(window), self.group(window));
        let mut found = self.clients()?;
        found.retain(|&w| {
            w != window
                && (pid.is_some() && self.pid(w) == pid
                    || group.is_some() && self.group(w) == group)
        });
        Ok(found)
    }

    fn owner(&self, window: u32) -> Result<Link> {
        let attributes = self.conn.get_window_attributes(window)?.reply()?;
        let transient = self
            .conn
            .get_property(
                false,
                window,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::ANY,
                0,
                1,
            )?
            .reply()?;
        let named = transient.value32().and_then(|mut v| v.next());
        if let Some(owner) = named
            && owner != x11rb::NONE
            && owner != self.root
            && owner != window
        {
            return Ok(Link::Window(owner as isize));
        }
        // A dialog of the whole group, or a menu that names no window.
        if transient.type_ == x11rb::NONE && !attributes.override_redirect {
            return Ok(Link::None);
        }
        let relatives = self.relatives(window)?;
        Ok(Link::Group(
            relatives.into_iter().map(|w| w as isize).collect(),
        ))
    }

    /// Where a window is: as the server has it, and without the shadow a GTK app draws around
    /// its own.
    fn places(&self, window: u32) -> Result<(Rect, Rect)> {
        let outer = self.rect(window)?.context("the window is gone")?;
        let mut inner = outer;
        if let [left, right, top, bottom] = self.numbers(window, self.atoms._GTK_FRAME_EXTENTS)[..]
        {
            let edge = |n: u32| i32::try_from(n).unwrap_or(0).min(1000);
            inner.left += edge(left);
            inner.right -= edge(right);
            inner.top += edge(top);
            inner.bottom -= edge(bottom);
        }
        Ok((outer, inner))
    }
}

/// The connection to the X server, kept between calls and made again after it fails.
static SERVER: Mutex<Option<Arc<X>>> = Mutex::new(None);

pub(super) fn server() -> Result<Arc<X>> {
    let mut kept = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(x) = kept.as_ref()
        && x.conn.get_input_focus().is_ok_and(|c| c.reply().is_ok())
    {
        return Ok(x.clone());
    }
    let x = Arc::new(X::connect(None)?);
    *kept = Some(x.clone());
    Ok(x)
}

fn id(window: isize) -> Result<u32> {
    u32::try_from(window)
        .ok()
        .filter(|&w| w != x11rb::NONE)
        .ok_or_else(|| anyhow!("not a window"))
}

/// The window with the keyboard.
pub fn foreground() -> Result<ForegroundWindow> {
    let x = server()?;
    let active = x.active().context("no window has the keyboard")?;
    x.describe(active)
}

/// A window by its handle.
pub fn describe(window: isize) -> Result<ForegroundWindow> {
    server()?.describe(id(window)?)
}

/// The window with the keyboard, or `None` when the desktop has it (an empty one); an error when
/// there is no telling.
pub fn active_window() -> Result<Option<ForegroundWindow>> {
    let x = server()?;
    x.active_or_none()?
        .map(|active| x.describe(active))
        .transpose()
}

/// The app windows that are on other desktops (see `X::hidden`).
pub fn hidden() -> Result<Vec<ForegroundWindow>> {
    server()?.hidden()
}

/// Every window that shows on screen, front first.
pub fn on_screen() -> Result<Vec<OnScreen>> {
    server()?.on_screen()
}

/// Whose a window is, when it is another's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Link {
    None,
    /// The window a dialog is of.
    Window(isize),
    /// A dialog or menu that names no window: any of these may be whose it is.
    Group(Vec<isize>),
}

/// The window or windows that own `window`; an error when it cannot be asked.
pub fn owner(window: isize) -> Result<Link> {
    server()?.owner(id(window)?)
}

/// `Rect` of a window as the server has it, and without a GTK app's own shadow.
pub fn places(window: isize) -> Result<(Rect, Rect)> {
    server()?.places(id(window)?)
}

/// How many windows process `pid` has, hidden ones too.
pub fn windows_of(pid: u32) -> Result<usize> {
    let x = server()?;
    Ok(x.clients()?
        .into_iter()
        .filter(|&w| x.pid(w) == Some(pid))
        .count())
}

/// Whether a window still exists. `false` when it cannot be asked: nothing is done in it.
pub fn exists(window: isize) -> bool {
    rect(window).is_some()
}

/// Where a window is now.
pub fn rect(window: isize) -> Option<Rect> {
    server().ok()?.rect(id(window).ok()?).ok()?
}

/// The process of this PC that made a window.
pub fn process_of(window: isize) -> Option<u32> {
    server().ok()?.pid(id(window).ok()?)
}

/// The top-level window that gets a click at a point of the screen.
pub fn window_at(x: i32, y: i32) -> Option<isize> {
    server().ok()?.window_at(x, y)
}

/// Fails for a window that stopped answering: its process is stopped, or its accessibility bus
/// gives no reply. An app without one cannot be asked, and passes.
pub fn check_responding(window: isize) -> Result<()> {
    if !exists(window) {
        bail!("the window is gone");
    }
    let Some(pid) = process_of(window) else {
        return Ok(());
    };
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    // The state follows the name, which is between brackets.
    if stat
        .rsplit_once(')')
        .is_some_and(|(_, rest)| rest.trim_start().starts_with(['T', 't']))
    {
        bail!("the app is stopped");
    }
    a11y::ping(pid)
}

/// Whether the window with the keyboard is `window`: the one in front, with the X focus in it.
/// A launcher takes the focus, or grabs the keyboard (see `input::keyboard_grabbed`), without
/// changing which window is in front.
pub fn has_keyboard(window: isize) -> bool {
    let Ok(window) = id(window) else {
        return false;
    };
    server().is_ok_and(|x| x.has_keyboard(window))
}

/// Whether what shows at a point is a popup of `window`'s own app (a menu, a list of
/// suggestions): a window the window manager does not manage, from the same process.
pub fn popup_of(window: isize, x: i32, y: i32) -> bool {
    let Some(top) = window_at(x, y) else {
        return false;
    };
    let (Ok(top_id), Ok(server)) = (id(top), server()) else {
        return false;
    };
    process_of(window).is_some_and(|pid| process_of(top) == Some(pid))
        && server
            .conn
            .get_window_attributes(top_id)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|a| a.override_redirect)
}

/// Whether a compositor runs: without one the overlay cannot be drawn.
pub fn composited() -> bool {
    server().is_ok_and(|x| {
        let name = format!("_NET_WM_CM_S{}", x.screen);
        x.conn
            .intern_atom(false, name.as_bytes())
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|a| x.conn.get_selection_owner(a.atom).ok()?.reply().ok())
            .is_some_and(|o| o.owner != x11rb::NONE)
    })
}

/// Brings a window to the front; whether it is there. The window manager is asked, as a taskbar
/// does (`_NET_ACTIVE_WINDOW`): no input is sent.
pub fn bring_to_front(window: isize) -> bool {
    let Ok(window) = id(window) else {
        return false;
    };
    server().is_ok_and(|x| x.bring_to_front(window))
}

/// How long the window manager is given to bring a window forward.
const FRONT_WAIT: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use x11rb::protocol::xproto::{CreateWindowAux, PropMode};
    use x11rb::wrapper::ConnectionExt as _;

    use super::super::test_server::Server;
    use super::*;

    fn window(x: &X, class: WindowClass, over: bool, at: i16, map: bool) -> u32 {
        let id = x.conn.generate_id().unwrap();
        x.conn
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                id,
                x.root,
                at,
                at,
                100,
                80,
                0,
                class,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new().override_redirect(u32::from(over)),
            )
            .unwrap();
        if map {
            x.conn.map_window(id).unwrap();
        }
        id
    }

    #[test]
    fn a_window_covers_only_where_it_takes_clicks() {
        let Some(server) = Server::plain() else {
            return;
        };
        let x = server.x();
        if !x.has_shape {
            return;
        }
        let app = window(&x, WindowClass::INPUT_OUTPUT, false, 0, true);
        // A widget over all of the app that takes clicks in one corner of it.
        let widget = window(&x, WindowClass::INPUT_OUTPUT, true, 20, true);
        let corner = x11rb::protocol::xproto::Rectangle {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        x.conn
            .shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                x11rb::protocol::xproto::ClipOrdering::UNSORTED,
                widget,
                0,
                0,
                &[corner],
            )
            .unwrap();
        x.conn.get_input_focus().unwrap().reply().unwrap();

        assert_eq!(x.window_at(25, 25), Some(widget as isize));
        assert_eq!(x.window_at(50, 50), Some(app as isize));
        assert_eq!(x.window_at(5, 5), Some(app as isize));

        // One cut down to a dot shows nothing elsewhere, whatever it would take there.
        let dot = window(&x, WindowClass::INPUT_OUTPUT, true, 40, true);
        x.conn
            .shape_rectangles(
                shape::SO::SET,
                shape::SK::BOUNDING,
                x11rb::protocol::xproto::ClipOrdering::UNSORTED,
                dot,
                0,
                0,
                &[x11rb::protocol::xproto::Rectangle {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1,
                }],
            )
            .unwrap();
        x.conn.get_input_focus().unwrap().reply().unwrap();
        assert_eq!(x.window_at(60, 60), Some(app as isize));

        // A window manager's frame: its title bar is the window's too, though not the client's.
        let frame = window(&x, WindowClass::INPUT_OUTPUT, false, 200, true);
        let client = window(&x, WindowClass::INPUT_OUTPUT, false, 0, false);
        x.conn.reparent_window(client, frame, 0, 20).unwrap();
        let wm_state = x.atoms.WM_STATE;
        x.conn
            .change_property32(PropMode::REPLACE, client, wm_state, wm_state, &[1, 0])
            .unwrap();
        x.conn.map_window(client).unwrap();
        x.conn.get_input_focus().unwrap().reply().unwrap();
        assert_eq!(x.window_at(210, 205), Some(client as isize));
    }

    fn set_text(x: &X, window: u32, atom: AtomEnum, text: &str) {
        x.conn
            .change_property8(
                PropMode::REPLACE,
                window,
                atom,
                AtomEnum::STRING,
                text.as_bytes(),
            )
            .unwrap();
    }

    #[test]
    fn every_window_that_shows_is_listed_front_first_and_dialogs_tell_their_owner() {
        let Some(server) = Server::plain() else {
            return;
        };
        let x = server.x();
        let app = window(&x, WindowClass::INPUT_OUTPUT, false, 0, true);
        set_text(&x, app, AtomEnum::WM_NAME, "Vault");
        set_text(&x, app, AtomEnum::WM_CLASS, "keepassxc\0KeePassXC\0");
        let dialog = window(&x, WindowClass::INPUT_OUTPUT, false, 20, true);
        x.conn
            .change_property32(
                PropMode::REPLACE,
                dialog,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[app],
            )
            .unwrap();
        // A notification or a launcher: no window manager lists it, and it says nothing.
        let popup = window(&x, WindowClass::INPUT_OUTPUT, true, 40, true);
        window(&x, WindowClass::INPUT_OUTPUT, false, 60, false);
        window(&x, WindowClass::INPUT_ONLY, true, 60, true);
        x.conn.get_input_focus().unwrap().reply().unwrap();

        let found = x.on_screen().unwrap();
        let handles: Vec<u32> = found.iter().map(|w| w.window.hwnd as u32).collect();
        assert_eq!(handles, [popup, dialog, app]);
        assert!(!found[0].switchable);
        // The server tells the process even of a window that says nothing of itself.
        assert!(found[0].window.is_identified());
        assert_eq!(x.pid(popup), Some(std::process::id()));
        assert_eq!(found[2].window.title, "Vault");
        for name in ["keepassxc", "KeePassXC"] {
            assert!(found[2].window.aliases.iter().any(|a| a == name));
        }
        assert_eq!(x.owner(dialog).unwrap(), Link::Window(app as isize));
        assert_eq!(x.owner(app).unwrap(), Link::None);
        // A menu that names no window: those of its process may be whose it is.
        assert_eq!(
            x.owner(popup).unwrap(),
            Link::Group(vec![app as isize, dialog as isize])
        );
        // So may those of a dialog of the whole group.
        x.conn
            .change_property32(
                PropMode::REPLACE,
                dialog,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[x.root],
            )
            .unwrap();
        assert!(
            matches!(x.owner(dialog).unwrap(), Link::Group(all) if all.contains(&(app as isize)))
        );
        assert!(x.owner(12345).is_err());
        assert!(x.describe(popup).is_ok());
    }

    #[test]
    fn a_window_of_an_unknown_process_is_kept_as_unidentified() {
        let w = described(
            7,
            "Something".into(),
            vec!["inst".into(), "Class".into()],
            owner_of(None),
            Rect::default(),
        );
        assert!(!w.is_identified());
        assert_eq!(w.title, "Something");
        assert_eq!(w.aliases, ["inst", "Class"]);
    }

    #[test]
    fn a_window_is_named_by_its_class_its_comm_and_its_program() {
        let w = described(
            7,
            "Title".into(),
            vec!["inst".into(), "Class".into()],
            Owner {
                comm: "short".into(),
                exe: Some("/opt/app/the-program".into()),
            },
            Rect::default(),
        );
        assert_eq!(w.process, "the-program");
        let unread = described(
            7,
            "Title".into(),
            Vec::new(),
            Owner {
                comm: "short".into(),
                exe: None,
            },
            Rect::default(),
        );
        assert!(!unread.is_identified(), "no program file");
        assert_eq!(unread.aliases, ["short"]);
        let names: Vec<&str> = w.names().iter().map(|(_, p)| *p).collect();
        for name in ["inst", "Class", "short", "/opt/app/the-program"] {
            assert!(names.contains(&name), "{name}");
        }
    }
}
