//! The controls of a window, read with AT-SPI over D-Bus.
//!
//! Control types are the numeric ids `uia::kind_name` names. What acts on a control asks its
//! app (Action, Selection, Value, EditableText, Component), but for scrolling, which is the
//! wheel. Nothing of what is read goes to the log.
//!
//! The text of a password field is never asked for, and nothing inside one is read.

use std::cell::Cell;
use std::collections::HashSet;
use std::hash::Hash;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use zbus::blocking::{Connection, connection};
use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type};

use super::{desktop, input};
use crate::act::names_a_password;
use crate::uia::{ForegroundWindow, Rect, kind_name};

/// A control as the toolkit describes it, before Wayfinder's own rules (`uia`).
#[derive(Debug, Clone, Default)]
pub struct Node {
    pub name: String,
    pub control_type: i32,
    /// What its toolkit calls its type, for one with no name.
    pub kind_label: String,
    pub rect: Rect,
    pub offscreen: bool,
    /// Whether it is a password field; `None` when the toolkit does not say.
    pub password: Option<bool>,
    /// Its text, when it gives one.
    pub text: Option<String>,
    /// Text can be written in it.
    pub editable: bool,
    /// A terminal, or a field that says it is one (those of editors and web terminals).
    pub terminal: bool,
    /// A page, a list or a pane whose content moves with the wheel.
    pub scrolls: bool,
}

/// A live control, to act on.
#[derive(Debug, Clone)]
pub struct Control {
    conn: Connection,
    object: Object,
    window: isize,
    /// Where its window is counted from, for a toolkit that only knows places within it.
    origin: Option<(i32, i32)>,
    node: Node,
    states: u64,
}

/// An area that scrolls up and down.
#[derive(Debug, Clone, Copy)]
pub struct Scroller {
    window: isize,
    rect: Rect,
}

/// What a control may be asked to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    Invoke,
    Select,
    Toggle,
    Expand,
    Collapse,
    DefaultAction,
}

/// What a control answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Done,
    /// No answer in time: it has the request.
    TimedOut,
    Failed,
}

// AtspiRole and AtspiStateType (atspi-constants.h).
const ROLE_UNKNOWN: u32 = 67;
const ROLE_EXTENDED: u32 = 70;
const ROLE_PASSWORD_TEXT: u32 = 40;
const ROLE_TERMINAL: u32 = 60;
const ROLE_LAST: u32 = 130;
const STATE_ACTIVE: u32 = 1;
const STATE_ENABLED: u32 = 8;
const STATE_EXPANDABLE: u32 = 9;
const STATE_EXPANDED: u32 = 10;
const STATE_MULTI_LINE: u32 = 17;
const STATE_SINGLE_LINE: u32 = 26;
const ROLE_DOCUMENT_WEB: u32 = 95;
const STATE_EDITABLE: u32 = 7;
const STATE_FOCUSABLE: u32 = 11;
const STATE_FOCUSED: u32 = 12;
const STATE_SHOWING: u32 = 25;

/// The most controls, and how long one call may take, in a tree read whole.
const READ_MOST: usize = 5000;
/// The longest one question to an app may wait.
const CALL_LIMIT: Duration = Duration::from_secs(1);
/// How long to look for the focused control or the one at a point.
const LOOK_LIMIT: Duration = Duration::from_secs(2);
/// How deep a tree is followed.
const DEEPEST: usize = 100;
/// One more character than `uia` keeps, so it can tell the text was cut.
const TEXT_CHARS: i32 = 20_001;

fn has(states: u64, state: u32) -> bool {
    states & (1 << state) != 0
}

/// Whether a role says a field is not for a password: only a known role does.
fn password_of(role: Option<u32>) -> Option<bool> {
    match role? {
        ROLE_PASSWORD_TEXT => Some(true),
        0 | ROLE_UNKNOWN | ROLE_EXTENDED => None,
        r if r > ROLE_LAST => None,
        _ => Some(false),
    }
}

/// The UI Automation control type of an AT-SPI role.
fn control_type(role: u32, states: u64) -> i32 {
    // A box one types in that is no entry: a text view, or a `contenteditable` of a web page.
    // TEXT, PANEL, PARAGRAPH and SECTION.
    if matches!(role, 61 | 39 | 73 | 85)
        && has(states, STATE_EDITABLE)
        && has(states, STATE_FOCUSABLE)
    {
        return 50004;
    }
    match role {
        43 | 62 => 50000,
        129 => 50031,
        7 | 130 => 50002,
        11 => 50003,
        12 | 40 | 60 | 76 | 77 | 79 => 50004,
        88 => 50005,
        26 | 27 => 50006,
        32 => 50007,
        31 | 98 => 50008,
        41 => 50009,
        34 => 50010,
        // A MENU is an entry that opens a submenu.
        8 | 33 | 35 | 45 | 59 => 50011,
        42 | 103 => 50012,
        44 => 50013,
        48 => 50014,
        15 | 51 => 50015,
        52 => 50016,
        54 => 50017,
        38 => 50018,
        37 => 50019,
        29 | 56 | 61 | 73 | 81 | 83 | 116 => 50020,
        63 => 50021,
        64 => 50022,
        65 | 66 => 50023,
        91 => 50024,
        87 | 99 => 50026,
        90 => 50029,
        82 | 92..=96 => 50030,
        2 | 16 | 19 | 23 | 69 => 50032,
        20 | 30 | 39 | 46 | 49 | 53 | 68 | 85 => 50033,
        71 => 50034,
        10 | 47 | 57 | 58 => 50035,
        55 => 50036,
        104 => 50037,
        50 => 50038,
        _ => 50025,
    }
}

/// The questions asked of a tree of accessible objects.
trait Tree {
    type Id: Clone + Eq + Hash;
    fn role(&self, id: &Self::Id) -> Result<u32>;
    fn states(&self, id: &Self::Id) -> Result<u64>;
    fn attributes(&self, id: &Self::Id) -> Result<Vec<(String, String)>>;
    fn name(&self, id: &Self::Id) -> Result<String>;
    fn role_name(&self, id: &Self::Id) -> String;
    fn rect(&self, id: &Self::Id) -> Rect;
    fn children(&self, id: &Self::Id) -> Result<Vec<Self::Id>>;
    /// Never asked of what may be a password field.
    fn text(&self, id: &Self::Id) -> Option<String>;
}

/// One object of a tree, as walked.
#[derive(Debug)]
struct Seen<Id = ()> {
    id: Id,
    node: Node,
    states: u64,
    depth: usize,
}

/// What `read_node` found of an object.
struct Read {
    node: Node,
    states: u64,
    /// What it holds may be read too.
    open: bool,
    /// All that had to be asked of it was answered.
    known: bool,
}

/// Reads one object; its text only when `texts`.
fn read_node<T: Tree>(tree: &T, id: &T::Id, texts: bool) -> Read {
    let role = tree.role(id).ok();
    let states = tree.states(id);
    let mut known = role.is_some() && states.is_ok();
    let shown = states.as_ref().is_ok_and(|s| has(*s, STATE_SHOWING));
    let states = states.unwrap_or(0);
    let control_type = role.map_or(50025, |r| control_type(r, states));
    // Before any text: a field may be told for a password's by its name alone.
    let name = tree.name(id);
    let mut password = password_of(role);
    let holds_text = matches!(control_type, 50004 | 50030);
    // A box for text may say in its attributes what its role does not.
    if password == Some(false) && control_type == 50004 {
        password = match tree.attributes(id) {
            Ok(all) => Some(
                all.iter()
                    .any(|(k, v)| k == "text-input-type" && v == "password"),
            ),
            Err(_) => None,
        };
        known &= password.is_some();
    }
    // A page titled "Reset password" is not a field: its own text is not read, but what is in
    // it is looked at, each control for itself.
    let titled = name
        .as_ref()
        .is_ok_and(|name| names_a_password(kind_name(control_type), name));
    match &name {
        Ok(_) if titled && control_type == 50004 => password = Some(true),
        Ok(_) => {}
        Err(_) => {
            known = false;
            if password != Some(true) {
                password = None;
            }
        }
    }
    let terminal = role == Some(ROLE_TERMINAL);
    let text = (texts && holds_text && shown && !terminal && !titled && password == Some(false))
        .then(|| tree.text(id))
        .flatten()
        // It stands for a child: the text is not all here.
        .filter(|t| !t.contains('\u{fffc}'));
    // A password field's insides may spell it, and so may those of what may be one. A
    // terminal's are its buffer, and a hidden document's are not on screen.
    let open = role.is_some()
        && name.is_ok()
        && password != Some(true)
        && !(holds_text && password.is_none())
        && !terminal
        && !(control_type == 50030 && !shown);
    let name = name.unwrap_or_default();
    let terminal = terminal || (holds_text && name.to_lowercase().contains("terminal"));
    let node = Node {
        editable: has(states, STATE_EDITABLE),
        terminal,
        // Scroll pane, web document, list, tree, table and tree table.
        scrolls: matches!(role, Some(49 | ROLE_DOCUMENT_WEB | 31 | 65 | 55 | 66)),
        kind_label: if name.trim().is_empty() {
            tree.role_name(id)
        } else {
            String::new()
        },
        name,
        control_type,
        rect: tree.rect(id),
        offscreen: !shown,
        password,
        text,
    };
    Read {
        node,
        states,
        open,
        known,
    }
}

/// The tree under `root`, parents before children and in their order; whether all of it was
/// read within `most` controls and until `deadline`.
fn walk<T: Tree>(
    tree: &T,
    root: T::Id,
    most: usize,
    deadline: Instant,
    texts: bool,
) -> (Vec<Seen<T::Id>>, bool) {
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    let mut next = vec![(root, 0)];
    let mut complete = true;
    while let Some((id, depth)) = next.pop() {
        // A control met again is skipped with all it holds.
        if !seen.insert(id.clone()) {
            continue;
        }
        if found.len() >= most || Instant::now() >= deadline {
            return (found, false);
        }
        let read = read_node(tree, &id, texts);
        complete &= read.known;
        found.push(Seen {
            id: id.clone(),
            node: read.node,
            states: read.states,
            depth,
        });
        if !read.open {
            continue;
        }
        match tree.children(&id) {
            Ok(children) if depth < DEEPEST => {
                next.extend(children.into_iter().rev().map(|c| (c, depth + 1)));
            }
            Ok(children) => complete &= children.is_empty(),
            Err(_) => complete = false,
        }
    }
    (found, complete)
}

/// A tree of which not one control was read is not an empty window.
fn something<Id>(seen: Vec<Seen<Id>>, complete: bool) -> Result<(Vec<Seen<Id>>, bool)> {
    if seen.is_empty() {
        bail!("no control could be read in time");
    }
    Ok((seen, complete))
}

/// The focused control: a password field if one says it has the focus, else the deepest.
fn focused_of<Id>(seen: Vec<Seen<Id>>, complete: bool) -> Result<Node> {
    focused_seen(seen, complete).map(|s| s.node)
}

fn focused_seen<Id>(seen: Vec<Seen<Id>>, complete: bool) -> Result<Seen<Id>> {
    let focused = seen.into_iter().filter(|s| has(s.states, STATE_FOCUSED));
    let best = focused.max_by_key(|s| (s.node.password == Some(true), s.depth));
    match best {
        Some(s) if complete || s.node.password == Some(true) => Ok(s),
        Some(_) => bail!("the window was not read whole: the focus is not known"),
        None => bail!("no control says it has the keyboard focus"),
    }
}

/// The smallest control showing at a point; of two as small, the deeper.
fn at_point<Id>(seen: Vec<Seen<Id>>, x: i32, y: i32) -> Option<Node> {
    seen.into_iter()
        .filter(|s| {
            let r = s.node.rect;
            !s.node.offscreen && x >= r.left && x < r.right && y >= r.top && y < r.bottom
        })
        .min_by_key(|s| {
            let r = s.node.rect;
            (
                i64::from(r.width()) * i64::from(r.height()),
                usize::MAX - s.depth,
            )
        })
        .map(|s| s.node)
}

/// A top-level accessible of an app.
struct Frame<Id> {
    id: Id,
    name: String,
    rect: Rect,
    active: bool,
}

/// Whether `name` is the window's title with a note before the app's name, as Chromium writes
/// it for screen readers: "Page: Part of group Work - Brave", "Page - Audio playing - Brave".
fn annotated(name: &str, title: &str) -> bool {
    let Some((page, app)) = title.rsplit_once(" - ") else {
        return false;
    };
    !page.is_empty()
        && name
            .strip_prefix(page)
            .and_then(|rest| rest.strip_suffix(app))
            .and_then(|rest| rest.strip_suffix(" - "))
            .is_some_and(|note| note.starts_with(": ") || note.starts_with(" - "))
}

/// Whether two rectangles are the same window's: its toolkit may count its own decorations.
fn same_place(a: Rect, b: Rect) -> bool {
    const SLACK: i32 = 8;
    (a.left - b.left).abs() <= SLACK
        && (a.top - b.top).abs() <= SLACK
        && (a.right - b.right).abs() <= SLACK
        && (a.bottom - b.bottom).abs() <= SLACK
}

fn in_time(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        bail!("the app took too long to tell of its windows");
    }
    Ok(())
}

/// The top-level accessibles of `apps`. One whose name cannot be read could be any of them, so
/// none is chosen then.
fn frames_of<T: Tree>(tree: &T, apps: &[T::Id], deadline: Instant) -> Result<Vec<Frame<T::Id>>> {
    let mut frames = Vec::new();
    for app in apps {
        in_time(deadline)?;
        for id in tree.children(app)? {
            in_time(deadline)?;
            frames.push(Frame {
                name: tree.name(&id)?,
                rect: tree.rect(&id),
                active: tree.states(&id).is_ok_and(|s| has(s, STATE_ACTIVE)),
                id,
            });
        }
    }
    Ok(frames)
}

/// The frame of the window with this title, at one of `places`. None rather than another
/// window's: that one could be off limits, and it is the title and process of this one that
/// were checked. A toolkit that does not tell where its windows are (GTK 4) is believed only
/// when the process has one window (`only_window`) and one frame.
fn pick_frame<Id>(
    frames: Vec<Frame<Id>>,
    title: &str,
    places: &[Rect],
    only_window: bool,
    in_front: bool,
) -> Option<Id> {
    let title = title.trim();
    let all = frames.len();
    let exact = frames.iter().any(|f| f.name.trim() == title);
    let (mut there, elsewhere): (Vec<_>, Vec<_>) = frames
        .into_iter()
        .filter(|f| {
            let name = f.name.trim();
            name == title || (!exact && annotated(name, title))
        })
        .partition(|f| places.iter().any(|&p| same_place(f.rect, p)));
    // A name that only resembles the title is never taken for a window somewhere else.
    if there.is_empty() && exact && only_window && all == 1 {
        there = elsewhere;
    }
    // A name that only resembles the title could be another window's: it has to be the app's
    // only one, or the active frame of the window in front.
    if !exact && !(only_window && all == 1) {
        there.retain(|f| in_front && f.active);
    }
    if there.len() > 1 && in_front {
        there.retain(|f| f.active);
    }
    match there.len() {
        1 => there.pop().map(|f| f.id),
        _ => None,
    }
}

/// An object on the accessibility bus: the app's connection and the object's path.
type Object = (String, String);

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const NO_OBJECT: &str = "/org/a11y/atspi/null";

struct Bus {
    conn: Connection,
    /// Set for a toolkit that only knows where things are within its window: where that is.
    origin: Cell<Option<(i32, i32)>>,
}

impl Bus {
    fn connect(limit: Duration) -> Result<Self> {
        let session = connection::Builder::session()?
            .method_timeout(limit)
            .build()
            .context("no session bus")?;
        let address: String = session
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .context("no accessibility bus")?
            .body()
            .deserialize()?;
        let conn = connection::Builder::address(address.as_str())?
            .method_timeout(limit)
            .build()
            .context("the accessibility bus does not answer")?;
        Ok(Self {
            conn,
            origin: Cell::new(None),
        })
    }

    fn call<B, R>(&self, object: &Object, interface: &str, method: &str, body: &B) -> Result<R>
    where
        B: serde::Serialize + DynamicType,
        R: for<'d> serde::Deserialize<'d> + Type,
    {
        let reply = self.conn.call_method(
            Some(object.0.as_str()),
            object.1.as_str(),
            Some(interface),
            method,
            body,
        )?;
        Ok(reply.body().deserialize()?)
    }

    fn property(&self, object: &Object, interface: &str, name: &str) -> Result<OwnedValue> {
        self.call(
            object,
            "org.freedesktop.DBus.Properties",
            "Get",
            &(interface, name),
        )
    }

    /// The apps on the bus that are of process `pid`.
    fn apps(&self, pid: u32) -> Result<Vec<Object>> {
        let registry = (
            "org.a11y.atspi.Registry".to_string(),
            "/org/a11y/atspi/accessible/root".to_string(),
        );
        let bus = (
            "org.freedesktop.DBus".to_string(),
            "/org/freedesktop/DBus".to_string(),
        );
        Ok(self
            .children(&registry)?
            .into_iter()
            .filter(|app| {
                self.call::<_, u32>(
                    &bus,
                    "org.freedesktop.DBus",
                    "GetConnectionUnixProcessID",
                    &app.0.as_str(),
                )
                .is_ok_and(|its| its == pid)
            })
            .collect())
    }

    /// The accessible of a window.
    fn frame(&self, window: &ForegroundWindow, deadline: Instant) -> Result<Object> {
        let pid = desktop::process_of(window.hwnd).context("the window's process is not known")?;
        let in_front = desktop::foreground().is_ok_and(|w| w.hwnd == window.hwnd);
        let (outer, inner) = desktop::places(window.hwnd)?;
        let only_window = desktop::windows_of(pid)? == 1;
        in_time(deadline)?;
        let frames = frames_of(self, &self.apps(pid)?, deadline)?;
        let id = pick_frame(
            frames,
            &window.title,
            &[outer, inner],
            only_window,
            in_front,
        )
        .ok_or_else(|| anyhow!("the app gives no controls for this window"))?;
        if let Some(origin) = window_origin(self.rect(&id), inner) {
            self.origin.set(Some(origin));
        }
        Ok(id)
    }
}

/// Where to count a frame's controls from, for a toolkit that does not know where its window is
/// (GTK4 says (0, 0)): then they are asked for relative to the window. A window that is at
/// (0, 0) is asked the same way, which gives the same places.
fn window_origin(said: Rect, window: Rect) -> Option<(i32, i32)> {
    ((said.left, said.top) == (0, 0)).then_some((window.left, window.top))
}

impl Tree for Bus {
    type Id = Object;

    fn role(&self, id: &Object) -> Result<u32> {
        self.call(id, ACCESSIBLE, "GetRole", &())
    }

    fn states(&self, id: &Object) -> Result<u64> {
        let words: Vec<u32> = self.call(id, ACCESSIBLE, "GetState", &())?;
        let word = |i: usize| u64::from(words.get(i).copied().unwrap_or(0));
        Ok(word(0) | word(1) << 32)
    }

    fn attributes(&self, id: &Object) -> Result<Vec<(String, String)>> {
        let all: std::collections::HashMap<String, String> =
            self.call(id, ACCESSIBLE, "GetAttributes", &())?;
        Ok(all.into_iter().collect())
    }

    fn name(&self, id: &Object) -> Result<String> {
        Ok(String::try_from(self.property(id, ACCESSIBLE, "Name")?)?)
    }

    fn role_name(&self, id: &Object) -> String {
        self.call(id, ACCESSIBLE, "GetRoleName", &())
            .unwrap_or_default()
    }

    fn rect(&self, id: &Object) -> Rect {
        // 0: screen coordinates; 1: the window's.
        let origin = self.origin.get();
        let Ok((x, y, width, height)) = self.call::<_, (i32, i32, i32, i32)>(
            id,
            "org.a11y.atspi.Component",
            "GetExtents",
            &u32::from(origin.is_some()),
        ) else {
            return Rect::default();
        };
        let (dx, dy) = origin.unwrap_or_default();
        let (x, y) = (x.saturating_add(dx), y.saturating_add(dy));
        Rect {
            left: x,
            top: y,
            right: x.saturating_add(width.max(0)),
            bottom: y.saturating_add(height.max(0)),
        }
    }

    fn children(&self, id: &Object) -> Result<Vec<Object>> {
        let children: Vec<(String, OwnedObjectPath)> =
            self.call(id, ACCESSIBLE, "GetChildren", &())?;
        Ok(children
            .into_iter()
            .map(|(bus, path)| (bus, path.as_str().to_string()))
            .filter(|(bus, path)| !bus.is_empty() && path != NO_OBJECT)
            .collect())
    }

    fn text(&self, id: &Object) -> Option<String> {
        const TEXT: &str = "org.a11y.atspi.Text";
        let count = i32::try_from(self.property(id, TEXT, "CharacterCount").ok()?).ok()?;
        if count <= 0 {
            return (count == 0).then(String::new);
        }
        self.call(id, TEXT, "GetText", &(0i32, count.min(TEXT_CHARS)))
            .ok()
    }
}

/// The tree of a window, `time` covering all of it: the search for the window too.
fn read(
    window: isize,
    most: usize,
    time: Duration,
    texts: bool,
) -> Result<(Vec<Seen<Object>>, bool)> {
    let (_, seen, complete) = read_on(window, most, time, texts)?;
    Ok((seen, complete))
}

/// `read`, with the connection it was read on.
fn read_on(
    window: isize,
    most: usize,
    time: Duration,
    texts: bool,
) -> Result<(Bus, Vec<Seen<Object>>, bool)> {
    let deadline = Instant::now() + time;
    let window = desktop::describe(window)?;
    let bus = Bus::connect(CALL_LIMIT.min(time))?;
    let frame = bus.frame(&window, deadline)?;
    // A terminal's buffer is never read.
    let texts = texts && !window.is_terminal();
    let (seen, complete) = walk(&bus, frame, most, deadline, texts);
    let (seen, complete) = something(seen, complete)?;
    Ok((bus, seen, complete))
}

/// Fails when the app of process `pid` is on the accessibility bus and gives no reply.
pub(super) fn ping(pid: u32) -> Result<()> {
    let Ok(bus) = Bus::connect(LOOK_LIMIT) else {
        return Ok(());
    };
    for app in bus.apps(pid).unwrap_or_default() {
        bus.conn
            .call_method(
                Some(app.0.as_str()),
                app.1.as_str(),
                Some("org.freedesktop.DBus.Peer"),
                "Ping",
                &(),
            )
            .context("the app does not answer")?;
    }
    Ok(())
}

/// The whole tree of a window; an error when it cannot be read whole in time.
pub fn read_tree(window: isize, limit: Duration) -> Result<Vec<Node>> {
    let (seen, complete) = read(window, READ_MOST, limit, true)?;
    if !complete {
        bail!("the tree is too large or too slow to read whole");
    }
    Ok(seen.into_iter().map(|s| s.node).collect())
}

/// The tree read control by control, at most `most` controls for `time`. A control met again
/// is skipped with all it holds.
pub fn read_tree_live(window: isize, most: usize, time: Duration) -> Result<Vec<Node>> {
    let (seen, _) = read(window, most, time, true)?;
    Ok(seen.into_iter().map(|s| s.node).collect())
}

/// The control with the keyboard focus, `window` being the one in front; without its text.
pub fn focused(window: isize) -> Result<Node> {
    if desktop::foreground()?.hwnd != window {
        bail!("another window has the keyboard");
    }
    let (seen, complete) = read(window, READ_MOST, LOOK_LIMIT, false)?;
    focused_of(seen, complete)
}

/// What tells whether the focused field is one Enter searches from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FieldTraits {
    /// The app or the page says it is a search box.
    pub search: bool,
    /// It says it holds one line, and not several.
    pub single_line: bool,
    /// Its toolkit says it is not for a password.
    pub not_password: bool,
    /// It has no name of its own.
    pub unnamed: bool,
}

/// Chromium writes the ARIA role in `xml-roles` and the type of an input in `text-input-type`.
fn traits_of(attributes: &[(String, String)], states: u64, node: &Node) -> FieldTraits {
    FieldTraits {
        search: attributes.iter().any(|(k, v)| {
            (k == "xml-roles" && v.split_whitespace().any(|r| r == "searchbox"))
                || (k == "text-input-type" && v == "search")
        }),
        single_line: has(states, STATE_SINGLE_LINE) && !has(states, STATE_MULTI_LINE),
        not_password: node.password == Some(false),
        unnamed: node.name.trim().is_empty(),
    }
}

/// The traits of the control with the keyboard focus, `window` being the one in front.
pub fn focused_traits(window: isize) -> Result<FieldTraits> {
    if desktop::foreground()?.hwnd != window {
        bail!("another window has the keyboard");
    }
    let (bus, seen, complete) = read_on(window, READ_MOST, LOOK_LIMIT, false)?;
    let focus = focused_seen(seen, complete)?;
    let attributes = bus.attributes(&focus.id).unwrap_or_default();
    Ok(traits_of(&attributes, focus.states, &focus.node))
}

/// All the text of the control with the keyboard focus, `window` being the one in front. Never
/// of a password field or a terminal, and never a part of a text.
pub fn focused_value(window: isize) -> Result<String> {
    if desktop::foreground()?.hwnd != window {
        bail!("another window has the keyboard");
    }
    let (bus, seen, complete) = read_on(window, READ_MOST, LOOK_LIMIT, false)?;
    let focus = focused_seen(seen, complete)?;
    if focus.node.password != Some(false) || focus.node.terminal {
        bail!("its text is not to be read");
    }
    let text = bus.text(&focus.id).context("its text cannot be read")?;
    if text.chars().count() >= TEXT_CHARS as usize || text.contains('\u{fffc}') {
        bail!("its text cannot be read whole");
    }
    Ok(text)
}

/// The control at a point of the screen, `window` being the one there; without its text.
pub fn element_at(x: i32, y: i32, window: isize) -> Result<Node> {
    if desktop::window_at(x, y) != Some(window) {
        bail!("another window is there");
    }
    let (seen, complete) = read(window, READ_MOST, LOOK_LIMIT, false)?;
    if !complete {
        bail!("the window was not read whole");
    }
    at_point(seen, x, y).context("no control there")
}

/// The controls of `window` that show with this type and this exact name.
pub fn find_all(
    window: isize,
    control_type: i32,
    name: &str,
    limit: Duration,
) -> Result<Vec<Control>> {
    let (bus, seen, _) = read_on(window, READ_MOST, limit, false)?;
    Ok(seen
        .into_iter()
        .filter(|s| s.node.control_type == control_type && s.node.name == name && !s.node.offscreen)
        .map(|s| Control {
            conn: bus.conn.clone(),
            object: s.id,
            window,
            origin: bus.origin.get(),
            node: s.node,
            states: s.states,
        })
        .collect())
}

const ACTION: &str = "org.a11y.atspi.Action";
const COMPONENT: &str = "org.a11y.atspi.Component";
const EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
const SELECTION: &str = "org.a11y.atspi.Selection";
const VALUE: &str = "org.a11y.atspi.Value";

/// The names toolkits give the action of each kind of use.
fn action_names(what: Ask) -> &'static [&'static str] {
    match what {
        Ask::Invoke => &["click", "press", "jump"],
        Ask::Toggle => &["toggle"],
        Ask::Expand => &["expand or contract", "expand", "open"],
        Ask::Collapse => &["expand or contract", "collapse", "close"],
        Ask::Select | Ask::DefaultAction => &[],
    }
}

/// Whether text given to a field is with it: no answer in time counts, or it would go twice.
fn took_text(answer: Answer) -> bool {
    answer != Answer::Failed
}

/// How an app answered what it was asked to do.
fn answer(reply: Result<bool>) -> Answer {
    match reply {
        Ok(true) => Answer::Done,
        Ok(false) => Answer::Failed,
        Err(e) if e.to_string().to_lowercase().contains("timed out") => Answer::TimedOut,
        Err(_) => Answer::Failed,
    }
}

impl Control {
    fn bus(&self) -> Bus {
        Bus {
            conn: self.conn.clone(),
            origin: Cell::new(self.origin),
        }
    }

    pub fn rect(&self) -> Option<Rect> {
        Some(self.node.rect).filter(|r| !r.is_empty())
    }

    /// Whether it is a password field; `None` when the toolkit does not say.
    pub fn password(&self) -> Option<bool> {
        self.node.password
    }

    pub fn is_enabled(&self) -> bool {
        has(self.states, STATE_ENABLED)
    }

    /// A field one writes in.
    pub fn is_text_field(&self) -> bool {
        self.node.control_type == 50004 || self.node.editable
    }

    fn interfaces(&self) -> Vec<String> {
        self.bus()
            .call(&self.object, ACCESSIBLE, "GetInterfaces", &())
            .unwrap_or_default()
    }

    fn has_interface(&self, name: &str) -> bool {
        self.interfaces().iter().any(|i| i == name)
    }

    fn parent(bus: &Bus, of: &Object) -> Option<Object> {
        let value = bus.property(of, ACCESSIBLE, "Parent").ok()?;
        let (app, path) = <(String, OwnedObjectPath)>::try_from(value).ok()?;
        (!app.is_empty() && path.as_str() != NO_OBJECT).then(|| (app, path.as_str().to_string()))
    }

    /// Whether it is in a web page or a web-view app: a browser's toolkit, or under a web
    /// document.
    pub fn is_web(&self) -> bool {
        let bus = self.bus();
        let root = (
            self.object.0.clone(),
            "/org/a11y/atspi/accessible/root".to_string(),
        );
        let toolkit = bus
            .property(&root, "org.a11y.atspi.Application", "ToolkitName")
            .ok()
            .and_then(|v| String::try_from(v).ok())
            .unwrap_or_default()
            .to_lowercase();
        if ["chromium", "gecko", "webkit"]
            .iter()
            .any(|t| toolkit.contains(t))
        {
            return true;
        }
        let mut at = self.object.clone();
        for _ in 0..DEEPEST {
            if bus.role(&at).ok() == Some(ROLE_DOCUMENT_WEB) {
                return true;
            }
            match Self::parent(&bus, &at) {
                Some(up) => at = up,
                None => break,
            }
        }
        false
    }

    /// Whether it says it takes several lines.
    pub fn is_multiline(&self) -> bool {
        has(self.states, STATE_MULTI_LINE)
    }

    /// The names of what it can be asked to do, in order.
    fn actions(&self) -> Vec<String> {
        let bus = self.bus();
        let count = bus
            .property(&self.object, ACTION, "NActions")
            .ok()
            .and_then(|v| i32::try_from(v).ok())
            .unwrap_or(0);
        (0..count.min(16))
            .map(|i| {
                bus.call::<_, String>(&self.object, ACTION, "GetName", &i)
                    .unwrap_or_default()
                    .to_lowercase()
            })
            .collect()
    }

    fn do_action(&self, index: usize) -> Answer {
        answer(
            self.bus()
                .call(&self.object, ACTION, "DoAction", &(index as i32)),
        )
    }

    /// Selects it in the list or tab strip that holds it.
    fn select(&self) -> Answer {
        // Tabs, list items and tree items.
        if !matches!(self.node.control_type, 50019 | 50007 | 50024) {
            return Answer::Failed;
        }
        let bus = self.bus();
        let Some(parent) = Self::parent(&bus, &self.object) else {
            return Answer::Failed;
        };
        let Ok(index) = bus.call::<_, i32>(&self.object, ACCESSIBLE, "GetIndexInParent", &())
        else {
            return Answer::Failed;
        };
        answer(bus.call(&parent, SELECTION, "SelectChild", &index))
    }

    pub fn ask(&self, what: Ask) -> Answer {
        match what {
            Ask::Select => self.select(),
            // Whatever its first action is: never a text field's (that is Enter).
            Ask::DefaultAction if !self.is_text_field() && !self.actions().is_empty() => {
                self.do_action(0)
            }
            _ => {
                let names = action_names(what);
                match self
                    .actions()
                    .iter()
                    .position(|a| names.contains(&a.as_str()))
                {
                    Some(i) => self.do_action(i),
                    None => Answer::Failed,
                }
            }
        }
    }

    /// Whether it opens and is closed now; `None` when it does not open.
    pub fn is_collapsed(&self) -> Option<bool> {
        has(self.states, STATE_EXPANDABLE).then(|| !has(self.states, STATE_EXPANDED))
    }

    /// Its whole text, when it can be read.
    pub fn value(&self) -> Option<String> {
        if self.node.password != Some(false) {
            return None;
        }
        self.bus().text(&self.object)
    }

    /// Whether its text (or number) can be replaced.
    pub fn is_writable(&self) -> bool {
        (self.node.editable && self.has_interface(EDITABLE_TEXT)) || self.has_interface(VALUE)
    }

    pub fn set_value(&self, text: &str) -> Answer {
        if self.node.password != Some(false) || self.node.terminal {
            return Answer::Failed;
        }
        let bus = self.bus();
        if self.node.editable && self.has_interface(EDITABLE_TEXT) {
            return answer(bus.call(&self.object, EDITABLE_TEXT, "SetTextContents", &text));
        }
        let Ok(number) = text.trim().replace(',', ".").parse::<f64>() else {
            return Answer::Failed;
        };
        let set = self.conn.call_method(
            Some(self.object.0.as_str()),
            self.object.1.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Set",
            &(VALUE, "CurrentValue", zbus::zvariant::Value::from(number)),
        );
        answer(set.map(|_| true).map_err(Into::into))
    }

    /// How many characters it holds, however many of them can be read at once.
    pub fn character_count(&self) -> Option<i32> {
        let value = self
            .bus()
            .property(&self.object, "org.a11y.atspi.Text", "CharacterCount")
            .ok()?;
        i32::try_from(value).ok()
    }

    /// Whether what `value` gives is all of it.
    pub fn holds_no_more_than(&self, value: &str) -> bool {
        self.character_count()
            .is_some_and(|n| usize::try_from(n).is_ok_and(|n| n == value.chars().count()))
    }

    /// Whether it takes a number (a slider, a progress or spin box) and no text.
    pub fn is_numeric(&self) -> bool {
        !(self.node.editable && self.has_interface(EDITABLE_TEXT)) && self.has_interface(VALUE)
    }

    /// Adds `text` at its end without keys; `false` when nothing was added.
    pub fn append(&self, text: &str) -> bool {
        if self.node.password != Some(false)
            || self.node.terminal
            || !self.node.editable
            || !self.has_interface(EDITABLE_TEXT)
        {
            return false;
        }
        let Some(end) = self.character_count() else {
            return false;
        };
        let added: Result<bool> = self.bus().call(
            &self.object,
            EDITABLE_TEXT,
            "InsertText",
            &(end, text, text.len() as i32),
        );
        // What it said it took is never added again, whatever can be read of it.
        took_text(answer(added))
    }

    pub fn focus(&self) -> Result<()> {
        let taken: bool = self.bus().call(&self.object, COMPONENT, "GrabFocus", &())?;
        if !taken {
            bail!("the control did not take the keyboard");
        }
        Ok(())
    }

    /// The control or the nearest of its containers that scrolls.
    pub fn scrollable_around(&self) -> Option<Scroller> {
        let bus = self.bus();
        let mut at = self.object.clone();
        for _ in 0..DEEPEST {
            let read = read_node(&bus, &at, false);
            if read.node.scrolls && !read.node.rect.is_empty() {
                return Some(Scroller {
                    window: self.window,
                    rect: read.node.rect,
                });
            }
            at = Self::parent(&bus, &at)?;
        }
        None
    }
}

/// The areas of a window that scroll, with where they are.
pub fn scrollables(window: isize, limit: Duration) -> Result<Vec<(Rect, Scroller)>> {
    let (seen, _) = read(window, READ_MOST, limit, false)?;
    Ok(seen
        .into_iter()
        .map(|s| s.node)
        .filter(|n| n.scrolls && !n.offscreen && !n.rect.is_empty())
        .map(|n| {
            (
                n.rect,
                Scroller {
                    window,
                    rect: n.rect,
                },
            )
        })
        .collect())
}

/// Turns of the wheel for one scroll.
const WHEEL_CLICKS: u8 = 5;

impl Scroller {
    /// With the wheel, at its centre, only when its window is what shows there.
    pub fn scroll(&self, down: bool) -> Result<Answer> {
        let (x, y) = self.rect.center();
        if desktop::window_at(x, y) != Some(self.window) {
            return Ok(Answer::Failed);
        }
        let sent = input::send(&[input::Input::Wheel {
            x,
            y,
            down,
            clicks: WHEEL_CLICKS,
        }]);
        // The user at the mouse is not a failed scroll: nothing else is tried.
        if let Err(e) = &sent
            && e.is::<input::TookOver>()
        {
            sent?;
            return Ok(Answer::Failed);
        }
        Ok(answer(sent.map(|()| true)))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const ENTRY: u32 = 79;
    const PANEL: u32 = 39;

    #[derive(Default, Clone)]
    struct Fake {
        role: Option<u32>,
        states: u64,
        attributes: Option<Vec<(String, String)>>,
        /// Its number when `None`; `Some("")` fails.
        called: Option<&'static str>,
        no_states: bool,
        rect: Rect,
        children: Vec<usize>,
    }

    /// A tree of fakes that notes whose text was asked.
    struct Fakes {
        all: Vec<Fake>,
        asked: RefCell<Vec<usize>>,
    }

    impl Tree for Fakes {
        type Id = usize;
        fn role(&self, id: &usize) -> Result<u32> {
            self.all[*id].role.context("no role")
        }
        fn states(&self, id: &usize) -> Result<u64> {
            anyhow::ensure!(!self.all[*id].no_states, "no states");
            Ok(self.all[*id].states)
        }
        fn attributes(&self, id: &usize) -> Result<Vec<(String, String)>> {
            self.all[*id].attributes.clone().context("no attributes")
        }
        fn name(&self, id: &usize) -> Result<String> {
            match self.all[*id].called {
                Some("") => bail!("no name"),
                Some(name) => Ok(name.into()),
                None => Ok(id.to_string()),
            }
        }
        fn role_name(&self, _: &usize) -> String {
            String::new()
        }
        fn rect(&self, id: &usize) -> Rect {
            self.all[*id].rect
        }
        fn children(&self, id: &usize) -> Result<Vec<usize>> {
            Ok(self.all[*id].children.clone())
        }
        fn text(&self, id: &usize) -> Option<String> {
            self.asked.borrow_mut().push(*id);
            Some("text".into())
        }
    }

    fn fake(role: u32, children: &[usize]) -> Fake {
        Fake {
            role: Some(role),
            states: 1 << STATE_SHOWING,
            attributes: Some(Vec::new()),
            children: children.to_vec(),
            ..Default::default()
        }
    }

    fn walked(all: Vec<Fake>, most: usize) -> (Vec<Seen<usize>>, bool, Vec<usize>) {
        let tree = Fakes {
            all,
            asked: RefCell::default(),
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        let (seen, complete) = walk(&tree, 0, most, deadline, true);
        (seen, complete, tree.asked.into_inner())
    }

    #[test]
    fn only_a_known_role_that_is_not_a_password_says_it_is_not_one() {
        assert_eq!(password_of(Some(ENTRY)), Some(false));
        assert_eq!(password_of(Some(ROLE_PASSWORD_TEXT)), Some(true));
        for doubt in [None, Some(0), Some(ROLE_UNKNOWN), Some(ROLE_EXTENDED)] {
            assert_eq!(password_of(doubt), None);
        }
        assert_eq!(password_of(Some(ROLE_LAST + 1)), None);
    }

    #[test]
    fn a_passwords_text_and_insides_are_never_asked_for() {
        let mut hinted = fake(ENTRY, &[6]);
        hinted.attributes = Some(vec![("text-input-type".into(), "password".into())]);
        let mut silent = fake(ENTRY, &[7]);
        silent.attributes = None;
        let mut broken = fake(PANEL, &[8]);
        broken.role = None;
        let all = vec![
            fake(PANEL, &[1, 2, 3, 4, 5]),
            fake(ROLE_PASSWORD_TEXT, &[5]),
            hinted,
            silent,
            broken,
            fake(ENTRY, &[]),
            fake(ENTRY, &[]),
            fake(ENTRY, &[]),
            fake(ENTRY, &[]),
        ];
        let (seen, complete, asked) = walked(all, 100);
        // A role and attributes that did not come: not all is known.
        assert!(!complete);
        // Only the plain entry: 5.
        assert_eq!(asked, [5]);
        let names: Vec<&str> = seen.iter().map(|s| s.node.name.as_str()).collect();
        assert_eq!(names, ["0", "1", "2", "3", "4", "5"]);
        let passwords: Vec<Option<bool>> = seen.iter().map(|s| s.node.password).collect();
        assert_eq!(
            passwords,
            [Some(false), Some(true), Some(true), None, None, Some(false)]
        );
    }

    #[test]
    fn a_walk_stops_at_its_limits_and_skips_what_it_met() {
        let all = vec![fake(PANEL, &[1, 2]), fake(PANEL, &[0]), fake(PANEL, &[])];
        let (seen, complete, _) = walked(all.clone(), 100);
        assert_eq!((seen.len(), complete), (3, true));
        let (seen, complete, _) = walked(all.clone(), 2);
        assert_eq!((seen.len(), complete), (2, false));
        let tree = Fakes {
            all,
            asked: RefCell::default(),
        };
        let (seen, complete) = walk(&tree, 0, 100, Instant::now(), true);
        assert_eq!((seen.len(), complete), (0, false));
    }

    #[test]
    fn the_focus_is_the_deepest_and_unknown_when_not_all_was_read() {
        let focused = |role, children: &[usize]| {
            let mut f = fake(role, children);
            f.states |= 1 << STATE_FOCUSED;
            f
        };
        let all = vec![focused(95, &[1]), focused(ENTRY, &[])];
        let (seen, ..) = walked(all.clone(), 100);
        assert_eq!(focused_of(seen, true).unwrap().name, "1");
        let (seen, ..) = walked(all, 100);
        assert!(focused_of(seen, false).is_err());
        let (seen, ..) = walked(vec![focused(ROLE_PASSWORD_TEXT, &[])], 100);
        assert_eq!(focused_of(seen, false).unwrap().password, Some(true));
        let (seen, ..) = walked(vec![fake(PANEL, &[])], 100);
        assert!(focused_of(seen, true).is_err());
    }

    #[test]
    fn the_control_at_a_point_is_the_smallest_one() {
        let sized = |role, children: &[usize], side| {
            let mut f = fake(role, children);
            f.rect = Rect {
                left: 0,
                top: 0,
                right: side,
                bottom: side,
            };
            f
        };
        let (seen, ..) = walked(vec![sized(PANEL, &[1], 100), sized(43, &[], 10)], 100);
        assert_eq!(at_point(seen, 5, 5).unwrap().name, "1");
    }

    #[test]
    fn a_closed_password_is_a_whole_read_and_a_failed_question_is_not() {
        let all = vec![
            fake(PANEL, &[1]),
            fake(ROLE_PASSWORD_TEXT, &[2]),
            fake(PANEL, &[]),
        ];
        assert!(walked(all, 100).1);
        let mut no_role = fake(PANEL, &[]);
        no_role.role = None;
        assert!(!walked(vec![no_role], 100).1);
        let mut no_states = fake(ENTRY, &[]);
        no_states.no_states = true;
        let (_, complete, asked) = walked(vec![no_states], 100);
        assert!(!complete && asked.is_empty());
        let mut no_name = fake(ENTRY, &[1]);
        no_name.called = Some("");
        let (seen, complete, asked) = walked(vec![no_name, fake(ENTRY, &[])], 100);
        assert!(!complete && asked.is_empty());
        assert_eq!((seen.len(), seen[0].node.password), (1, None));
    }

    #[test]
    fn a_field_named_as_a_passwords_is_one() {
        for name in ["Password", "Contraseña:", "Clave"] {
            let mut entry = fake(ENTRY, &[1]);
            entry.called = Some(name);
            let (seen, complete, asked) = walked(vec![entry, fake(ENTRY, &[])], 100);
            assert!(complete && asked.is_empty(), "{name}");
            assert_eq!((seen.len(), seen[0].node.password), (1, Some(true)));
        }
    }

    #[test]
    fn a_page_titled_as_a_passwords_is_still_looked_into() {
        let mut page = fake(95, &[1, 2]);
        page.called = Some("Reset password");
        let (seen, complete, asked) = walked(vec![page, fake(ENTRY, &[]), fake(PANEL, &[])], 100);
        assert!(complete);
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].node.password, Some(false));
        // The field's text is read, never the page's own.
        assert_eq!(asked.len(), 1, "{asked:?}");
    }

    #[test]
    fn controls_are_counted_from_the_window_when_the_toolkit_says_zero() {
        let at = |left, top| Rect {
            left,
            top,
            right: left + 10,
            bottom: top + 10,
        };
        assert_eq!(window_origin(at(0, 0), at(960, 30)), Some((960, 30)));
        assert_eq!(window_origin(at(0, 0), at(0, 0)), Some((0, 0)));
        assert_eq!(window_origin(at(960, 30), at(960, 30)), None);
    }

    #[test]
    fn a_name_that_only_resembles_the_title_needs_more_than_that() {
        let title = "Disney+ - Brave Origin";
        let noted = "Disney+: Part of group Work - Brave Origin";
        let here = Rect {
            left: 0,
            top: 0,
            right: 800,
            bottom: 600,
        };
        let there = Rect {
            left: 900,
            right: 1700,
            ..here
        };
        let frame = |name: &str, rect, active, id| Frame {
            name: name.to_string(),
            rect,
            active,
            id,
        };
        let pick = |frames, only, front| pick_frame(frames, title, &[here], only, front);
        // The app's one window, asked about from a terminal.
        assert_eq!(
            pick(vec![frame(noted, here, false, 1)], true, false),
            Some(1)
        );
        assert_eq!(pick(vec![frame(noted, there, true, 1)], true, true), None);
        let two = |active| {
            vec![
                frame(noted, here, active, 1),
                frame("Bank - Brave Origin", here, false, 2),
            ]
        };
        assert_eq!(pick(two(true), false, true), Some(1));
        assert_eq!(pick(two(false), false, true), None);
        assert_eq!(pick(two(true), false, false), None);
        let both = vec![frame(noted, here, true, 1), frame(title, here, false, 2)];
        assert_eq!(pick(both, false, true), Some(2));
    }

    #[test]
    fn a_name_with_chromiums_note_is_the_titles() {
        let title = "Disney+ - Brave Origin";
        for name in [
            "Disney+: Parte del grupo ✅Claude - Brave Origin",
            "Disney+ - Reproduciendo audio - Brave Origin",
        ] {
            assert!(annotated(name, title), "{name}");
        }
        for name in [
            "Disney+ Hotstar - Brave Origin",
            "Disney+: Parte del grupo X - Firefox",
            "Banco - Brave Origin",
            "Disney+ - Brave Origin",
        ] {
            assert!(!annotated(name, title), "{name}");
        }
    }

    #[test]
    fn what_is_hidden_or_a_terminal_is_not_read() {
        let mut hidden = fake(ENTRY, &[]);
        hidden.states = 0;
        let mut page = fake(95, &[3]);
        page.states = 0;
        let all = vec![
            fake(PANEL, &[1, 2, 4]),
            hidden,
            page,
            fake(ENTRY, &[]),
            fake(ROLE_TERMINAL, &[5]),
            fake(ENTRY, &[]),
        ];
        let (seen, complete, asked) = walked(all, 100);
        assert!(complete);
        assert!(asked.is_empty(), "{asked:?}");
        assert_eq!(seen.len(), 4);
        // Without texts, none is asked for.
        let tree = Fakes {
            all: vec![fake(ENTRY, &[])],
            asked: RefCell::default(),
        };
        walk(&tree, 0, 10, Instant::now() + Duration::from_secs(9), false);
        assert!(tree.asked.into_inner().is_empty());
    }

    #[test]
    fn the_deadline_covers_the_search_for_the_window_and_nothing_read_is_an_error() {
        let tree = Fakes {
            all: vec![fake(PANEL, &[1]), fake(PANEL, &[])],
            asked: RefCell::default(),
        };
        let later = Instant::now() + Duration::from_secs(60);
        assert_eq!(frames_of(&tree, &[0], later).unwrap().len(), 1);
        assert!(frames_of(&tree, &[0], Instant::now()).is_err());
        assert!(something::<()>(Vec::new(), false).is_err());
    }

    #[test]
    fn a_frame_whose_name_cannot_be_read_spoils_the_choice() {
        let mut silent = fake(PANEL, &[]);
        silent.called = Some("");
        let tree = Fakes {
            all: vec![fake(PANEL, &[1, 2]), fake(PANEL, &[]), silent],
            asked: RefCell::default(),
        };
        let later = Instant::now() + Duration::from_secs(60);
        assert!(frames_of(&tree, &[0], later).is_err());
    }

    #[test]
    fn another_windows_frame_is_never_taken() {
        let place = |left| Rect {
            left,
            top: 0,
            right: left + 100,
            bottom: 100,
        };
        let frames = |all: &[(usize, &str, i32, bool)]| {
            all.iter()
                .map(|&(id, name, left, active)| Frame {
                    id,
                    name: name.into(),
                    rect: place(left),
                    active,
                })
                .collect::<Vec<_>>()
        };
        let pick = |all: &[(usize, &str, i32, bool)], title, left, only, front| {
            pick_frame(frames(all), title, &[place(left)], only, front)
        };
        let two = [(1, "Bank", 0, false), (2, "News", 0, false)];
        assert_eq!(pick(&two, "News", 0, false, false), Some(2));
        // Same place, another title: not it.
        assert_eq!(pick(&two, "Weather", 0, true, true), None);
        // Same title, another place: not it, whatever the number of them.
        assert_eq!(pick(&two, "News", 500, false, false), None);
        assert_eq!(pick(&two, "News", 500, true, false), None);
        let same = [(1, "Tab", 0, false), (2, "Tab", 500, false)];
        assert_eq!(pick(&same, "Tab", 500, false, false), Some(2));
        let stacked = [(1, "Tab", 0, false), (2, "Tab", 0, true)];
        assert_eq!(pick(&stacked, "Tab", 0, false, false), None);
        assert_eq!(pick(&stacked, "Tab", 0, false, true), Some(2));
        // A toolkit that does not say where: only with one window and one frame.
        let alone = [(1, "App", 0, false)];
        assert_eq!(pick(&alone, "App", 500, true, false), Some(1));
        assert_eq!(pick(&alone, "App", 500, false, false), None);
        assert_eq!(pick(&alone, "Other", 500, true, false), None);
    }

    #[test]
    fn roles_map_to_the_control_types_in_use() {
        use crate::uia::kind_name;
        let editable = 1 << STATE_EDITABLE | 1 << STATE_FOCUSABLE;
        for (role, states, kind) in [
            (43, 0, "button"),
            (79, 0, "edit"),
            (ROLE_PASSWORD_TEXT, 0, "edit"),
            (61, 0, "text"),
            (61, editable, "edit"),
            (85, editable, "edit"),
            (88, 0, "link"),
            (95, 0, "document"),
            (37, 0, "tab"),
            (116, 0, "text"),
            (ROLE_UNKNOWN, 0, "custom"),
        ] {
            assert_eq!(kind_name(control_type(role, states)), kind, "role {role}");
        }
    }
}
