//! What is on screen, read from the accessibility tree.
//!
//! Apps describe their buttons, fields, links and menus to screen readers: each element has a
//! name, a type and its exact rectangle on screen. Reading that tree is fast and exact, so the
//! model can pick "element 12" instead of guessing pixels from a screenshot. The calls are in
//! `platform::a11y` and `platform::desktop`; the rules of what is kept are here.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::platform::{a11y, desktop, process};

/// A rectangle in physical screen pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }
    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
    pub fn is_empty(&self) -> bool {
        self.width() <= 0 || self.height() <= 0
    }
    pub fn center(&self) -> (i32, i32) {
        ((self.left + self.right) / 2, (self.top + self.bottom) / 2)
    }
    pub fn intersects(&self, other: &Rect) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }
    /// The part of it inside `area` (empty when they do not meet).
    pub fn within(&self, area: &Rect) -> Rect {
        Rect {
            left: self.left.max(area.left),
            top: self.top.max(area.top),
            right: self.right.min(area.right),
            bottom: self.bottom.min(area.bottom),
        }
    }
}

/// The foreground window: what the user is looking at.
#[derive(Debug, Clone)]
pub struct ForegroundWindow {
    pub hwnd: isize,
    pub title: String,
    /// The process file name, such as `Obsidian.exe`.
    pub process: String,
    /// The app's own process (the same as `process` here).
    pub app: String,
    pub rect: Rect,
    /// Other names the same window goes by: its `WM_CLASS`, its process's `comm` and its
    /// program with its folder.
    pub aliases: Vec<String>,
}

/// Programs that show another computer's screen (or a session forwarded from one).
const REMOTE_VIEWERS: &[&str] = &[
    "remmina",
    "virt-viewer",
    "remote-viewer",
    "virt-manager",
    "virtualbox",
    "qemu",
    "moonlight",
    "freerdp",
    "vncviewer",
    "rdesktop",
    "krdc",
    "vinagre",
    "gnome-connections",
    "gnome.connections",
    "gnome-boxes",
    "gnome.boxes",
    "vmware",
    "vmplayer",
    "anydesk",
    "teamviewer",
    "rustdesk",
    "parsec",
    "nxplayer",
    "x2goclient",
    "xpra",
    "spicy",
    "looking-glass",
    "scrcpy",
    "xephyr",
    "xnest",
];

/// Programs whose window holds a terminal's buffer, which is never read.
const TERMINALS: &[&str] = &[
    "alacritty",
    "cool-retro-term",
    "deepin-terminal",
    "foot",
    "ghostty",
    "gnome-terminal-server",
    "guake",
    "herdr-app",
    "kgx",
    "kitty",
    "konsole",
    "lxterminal",
    "mate-terminal",
    "ptyxis",
    "qterminal",
    "sakura",
    "st",
    "tabby",
    "terminator",
    "tilda",
    "tilix",
    "urxvt",
    "warp-terminal",
    "wezterm-gui",
    "xfce4-terminal",
    "xterm",
    "yakuake",
];

impl ForegroundWindow {
    /// The stand-in of `front_or_desktop`: no window at all.
    pub fn is_desktop(&self) -> bool {
        self.hwnd == 0 && self.process == NO_WINDOW
    }

    pub fn is_terminal(&self) -> bool {
        self.names()
            .iter()
            .any(|(_, name)| TERMINALS.contains(&name.to_lowercase().as_str()))
    }

    /// The (title, process) pairs that settings such as `blocked_windows` and `[journal] private`
    /// match.
    pub fn names(&self) -> Vec<(&str, &str)> {
        [&self.process, &self.app]
            .into_iter()
            .chain(&self.aliases)
            .map(|name| (self.title.as_str(), name.as_str()))
            .collect()
    }

    /// Whether it is known whose window it is. One that is not counts as private.
    pub fn is_identified(&self) -> bool {
        !self.process.is_empty()
    }

    /// Whether it shows another computer: private without being listed. Told by its program and
    /// class, never by its title.
    pub fn is_remote_viewer(&self) -> bool {
        let forwarded = [&self.process, &self.app]
            .into_iter()
            .chain(&self.aliases)
            .any(|n| n == "sshd" || n == "ssh" || n.starts_with("sshd-"));
        forwarded
            || self.names().iter().any(|(_, name)| {
                let name = name.to_lowercase();
                REMOTE_VIEWERS.iter().any(|v| name.contains(v))
            })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UiElement {
    /// Number shown to the model; the model answers with it.
    pub id: usize,
    /// Its name on one line, cut when it is long: what the model and the user are shown.
    pub name: String,
    /// The name exactly as the app gives it, when `name` is not (cut, or put on one line).
    pub full_name: Option<String>,
    pub kind: &'static str,
    pub rect: Rect,
}

impl UiElement {
    /// The whole name, as the app gives it: the one to find the control by.
    pub fn whole_name(&self) -> &str {
        self.full_name.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone)]
pub struct UiSnapshot {
    pub window: ForegroundWindow,
    pub elements: Vec<UiElement>,
    /// The text in its text boxes and documents, by element id (passwords never).
    pub values: Vec<(usize, String)>,
    /// The text boxes and documents, by element id, whose text could not be read, or not to its
    /// end: what they hold is not known, so nothing may replace it.
    pub unread: Vec<usize>,
    /// Elements in the tree before filtering.
    pub total: usize,
    pub took_ms: u128,
}

/// An element as read from the tree, before filtering.
#[derive(Debug, Clone)]
pub struct RawElement {
    pub name: String,
    /// The text of a text box or a document; empty for other controls and passwords.
    pub value: String,
    /// It is a text box or a document, and `value` is not all it holds.
    pub unread: bool,
    pub control_type: i32,
    pub rect: Rect,
    pub offscreen: bool,
}

pub fn foreground_window() -> Result<ForegroundWindow> {
    desktop::foreground()
}

/// The first visible top-level window whose title contains `needle` (ignoring case).
pub fn find_window(needle: &str) -> Result<ForegroundWindow> {
    let wanted = needle.to_lowercase();
    desktop::on_screen()?
        .into_iter()
        .map(|w| w.window)
        .find(|w| !w.title.is_empty() && w.title.to_lowercase().contains(&wanted))
        .with_context(|| format!("no visible window has {needle:?} in its title"))
}

/// Every window that shows on screen; none, said in the log, when they cannot be listed.
fn on_screen() -> Vec<desktop::OnScreen> {
    desktop::on_screen().unwrap_or_else(|e| {
        log::warn!("{e:#}");
        Vec::new()
    })
}

/// The top-level windows a user can switch to, front first, without Wayfinder's own. At most
/// `max`.
pub fn open_windows(max: usize) -> Vec<ForegroundWindow> {
    on_screen()
        .into_iter()
        .filter(|w| w.switchable)
        .map(|w| w.window)
        .filter(|w| !w.title.trim().is_empty() && !w.app.to_lowercase().starts_with("wayfinder"))
        .take(max)
        .collect()
}

/// `open_windows`, followed by those of other desktops, which can be switched to but not read
/// or pictured until then. At most `max`.
pub fn switchable_windows(max: usize) -> Vec<ForegroundWindow> {
    let mut all = open_windows(max);
    let hidden = desktop::hidden().unwrap_or_else(|e| {
        log::warn!("{e:#}");
        Vec::new()
    });
    let ours = |w: &ForegroundWindow| w.app.to_lowercase().starts_with("wayfinder");
    all.extend(
        hidden
            .into_iter()
            .filter(|w| !w.title.trim().is_empty() && !ours(w)),
    );
    all.truncate(max);
    all
}

/// The process name of the stand-in for "no window is in front".
const NO_WINDOW: &str = "desktop";

/// The window in front; on an empty desktop, a stand-in in which nothing is read or done, from
/// which a task can still switch to a window or open an app.
pub fn front_or_desktop() -> Result<ForegroundWindow> {
    if let Some(window) = desktop::active_window()? {
        return Ok(window);
    }
    // A password prompt may take the keyboard without ever having the focus.
    if desktop::on_screen()?
        .iter()
        .any(|w| asks_a_password(&w.window))
    {
        bail!("a password prompt is on screen");
    }
    let screen = crate::platform::capture::monitors();
    Ok(ForegroundWindow {
        hwnd: 0,
        title: "no window in front".into(),
        app: NO_WINDOW.into(),
        process: NO_WINDOW.into(),
        rect: screen.first().copied().unwrap_or_default(),
        aliases: Vec::new(),
    })
}

/// Programs that show their own dialog for a password, over everything.
const PASSWORD_PROMPTS: &[&str] = &[
    "pinentry",
    "ssh-askpass",
    "gcr-prompter",
    "polkit",
    "lxpolkit",
    "kwalletd",
];

fn asks_a_password(window: &ForegroundWindow) -> bool {
    window.names().iter().any(|(_, name)| {
        let name = name.to_lowercase();
        PASSWORD_PROMPTS.iter().any(|p| name.contains(p))
    })
}

/// A window that shows on screen, whatever it is.
#[derive(Debug, Clone)]
pub struct Shown {
    pub window: ForegroundWindow,
    /// Nothing behind it shows through, as far as the window system tells.
    pub covers: bool,
    /// Clicks and looks go through it: an overlay, like Wayfinder's own.
    pub see_through: bool,
}

/// How a window is drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Surface {
    /// It may be transparent.
    pub layered: bool,
    /// Clicks go through it.
    pub see_through: bool,
    /// The window system keeps no picture of it: it may show nothing.
    pub no_picture: bool,
}

/// Every top-level window that shows on screen, front first: besides those of `open_windows`,
/// dialogs, tool windows, menus and windows without a title, which a picture of the screen shows
/// just the same.
///
/// An error when they cannot be listed: a picture of the screen must not be taken then, since
/// what to paint black in it is unknown.
pub fn shown_windows() -> Result<Vec<Shown>> {
    Ok(desktop::on_screen()?
        .into_iter()
        .filter(|w| !w.window.rect.is_empty())
        .map(|w| Shown {
            covers: covers(w.surface, w.switchable),
            see_through: w.surface.see_through,
            window: w.window,
        })
        .collect())
}

/// Whether a window drawn this way hides what is behind it. One with no picture kept draws
/// itself, all of it or not: an app's window does, a helper window may be there and show
/// nothing.
fn covers(surface: Surface, switchable: bool) -> bool {
    !surface.layered && !surface.see_through && (switchable || !surface.no_picture)
}

/// The windows that may own a window, the nearest first: a dialog's title says little of whose
/// it is, and its owner's title and process tell. Where the chain cannot be followed to its end,
/// an unidentified window closes it.
pub fn owners(window: &ForegroundWindow) -> Vec<ForegroundWindow> {
    // No window of the screen has this handle: there is nothing to follow.
    if window.hwnd == 0 {
        return Vec::new();
    }
    follow(window.hwnd, &desktop::owner, &desktop::describe, true)
}

/// Those `window` says it is a dialog of, without the guesses of `owners`: what is drawn with it.
pub fn dialog_owners(window: &ForegroundWindow) -> Vec<ForegroundWindow> {
    follow(window.hwnd, &desktop::owner, &desktop::describe, false)
}

/// A window of which nothing is known.
fn unknown(hwnd: isize) -> ForegroundWindow {
    ForegroundWindow {
        hwnd,
        title: String::new(),
        process: String::new(),
        app: String::new(),
        rect: Rect::default(),
        aliases: Vec::new(),
    }
}

fn follow(
    start: isize,
    link: &dyn Fn(isize) -> Result<desktop::Link>,
    describe: &dyn Fn(isize) -> Result<ForegroundWindow>,
    whole_group: bool,
) -> Vec<ForegroundWindow> {
    /// Longer than any chain of dialogs.
    const MOST: usize = 8;
    let known = |handle| describe(handle).unwrap_or_else(|_| unknown(handle));
    let mut found: Vec<ForegroundWindow> = Vec::new();
    let mut handle = start;
    loop {
        match link(handle) {
            Ok(desktop::Link::None) => break,
            Ok(desktop::Link::Group(all)) => {
                if whole_group {
                    found.extend(all.into_iter().map(known));
                }
                break;
            }
            Ok(desktop::Link::Window(owner)) => {
                let again = owner == start || found.iter().any(|w| w.hwnd == owner);
                if again || found.len() >= MOST {
                    found.push(unknown(owner));
                    break;
                }
                let next = known(owner);
                let readable = next.is_identified();
                found.push(next);
                if !readable {
                    break;
                }
                handle = owner;
            }
            Err(_) => {
                found.push(unknown(handle));
                break;
            }
        }
    }
    found
}

/// The front window of process `pid` that shows on screen.
pub fn find_window_of(pid: u32) -> Result<ForegroundWindow> {
    desktop::on_screen()?
        .into_iter()
        .filter(|w| w.switchable)
        .map(|w| w.window)
        .find(|w| desktop::process_of(w.hwnd) == Some(pid))
        .with_context(|| format!("process {pid} shows no window"))
}

/// A top-level window by its handle.
pub fn window(hwnd: isize) -> Result<ForegroundWindow> {
    if !is_window(hwnd) {
        anyhow::bail!("the window is gone");
    }
    desktop::describe(hwnd)
}

/// The top-level window at a point of the screen.
pub fn window_at(x: i32, y: i32) -> Option<isize> {
    desktop::window_at(x, y)
}

/// Whether a window still exists.
pub fn is_window(hwnd: isize) -> bool {
    desktop::exists(hwnd)
}

/// Where a window is now, without its invisible resize border.
pub fn window_rect(hwnd: isize) -> Option<Rect> {
    desktop::rect(hwnd)
}

pub(crate) fn process_name(pid: u32) -> Result<String> {
    let path = process::path(pid)?;
    Ok(path
        .file_name()
        .context("the process has no program name")?
        .to_string_lossy()
        .into_owned())
}

/// How long an app may take to give a control of its window, and then to answer about it, when
/// Wayfinder reads it (Windows waits 2 and 20 seconds). A window that takes longer is read
/// control by control.
const READ_LIMIT: Duration = Duration::from_secs(5);
/// The same when Wayfinder uses a control: nothing else is tried if it cannot be found.
pub(crate) const USE_LIMIT: Duration = Duration::from_secs(10);

/// Fails for a window that stopped answering: each question about it would wait until its limit.
pub(crate) fn check_responding(hwnd: isize) -> Result<()> {
    desktop::check_responding(hwnd)
}

/// Reads the accessibility tree of a window.
pub fn snapshot(mut window: ForegroundWindow, max_elements: usize) -> Result<UiSnapshot> {
    let started = Instant::now();
    check_responding(window.hwnd)?;
    let raw = read_tree(window.hwnd)?;
    let total = raw.len();
    let texts = texts_of(&raw);
    let elements = select_elements(raw, &window.rect, &window.title, max_elements);
    // The title once the controls were read: a browser may have gone to another page meanwhile.
    if let Ok(now) = desktop::describe(window.hwnd) {
        window.title = now.title;
    }
    // Each text back to its element as listed (same kind and place; the name may be shortened).
    let (mut values, mut unread) = (Vec::new(), Vec::new());
    for text in texts {
        let Some(e) = elements.iter().find(|e| {
            e.rect == text.rect
                && e.kind == kind_name(text.control_type)
                && e.whole_name() == text.name
        }) else {
            continue;
        };
        if text.unread {
            unread.push(e.id);
        }
        if !text.value.trim().is_empty() {
            values.push((e.id, text.value));
        }
    }
    Ok(UiSnapshot {
        window,
        elements,
        values,
        unread,
        total,
        took_ms: started.elapsed().as_millis(),
    })
}

/// The elements that show and have something to say of their text.
fn texts_of(raw: &[RawElement]) -> Vec<RawElement> {
    raw.iter()
        .filter(|e| !e.offscreen && (e.unread || !e.value.trim().is_empty()))
        .cloned()
        .collect()
}

fn read_tree(window: isize) -> Result<Vec<RawElement>> {
    // A window that failed a moment ago most likely fails again, after seconds of trying: it is
    // read control by control from the start.
    if !live_only().contains(window, Instant::now()) {
        match a11y::read_tree(window, READ_LIMIT) {
            Ok(nodes) => {
                live_only().forget(window);
                return Ok(nodes.into_iter().map(raw_element).collect());
            }
            // Some apps send a tree that cannot be read in one go: it is read control by control
            // instead.
            Err(e) => {
                check_responding(window)?;
                let wait = live_only().add(window, Instant::now());
                log::info!(
                    "the tree could not be read in one go ({e}); reading it control by control \
                     for {} s",
                    wait.as_secs()
                );
            }
        }
    }
    let nodes = a11y::read_tree_live(window, LIVE_LIMIT, LIVE_TIME)?;
    Ok(nodes.into_iter().map(raw_element).collect())
}

/// The windows whose tree could not be read in one go.
static LIVE_ONLY: Mutex<LiveOnly> = Mutex::new(LiveOnly(Vec::new()));

fn live_only() -> std::sync::MutexGuard<'static, LiveOnly> {
    LIVE_ONLY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Windows read control by control for a while, newest last. One error may be a passing one (the
/// app was starting, or busy), so the fast way is tried again: after `RETRY_FIRST`, and after
/// twice as long each time it fails, up to `RETRY_LONGEST`, since each try costs seconds.
struct LiveOnly(Vec<Failed>);

struct Failed {
    window: isize,
    at: Instant,
    /// How long until the fast way is tried again.
    wait: Duration,
}

const LIVE_ONLY_MAX: usize = 32;
const RETRY_FIRST: Duration = Duration::from_secs(30);
const RETRY_LONGEST: Duration = Duration::from_secs(600);

impl LiveOnly {
    /// Whether a window is to be read control by control now.
    fn contains(&self, window: isize, now: Instant) -> bool {
        self.0
            .iter()
            .any(|f| f.window == window && now.duration_since(f.at) < f.wait)
    }

    /// The fast way failed: returns how long it is not tried again.
    fn add(&mut self, window: isize, now: Instant) -> Duration {
        let before = self.0.iter().position(|f| f.window == window);
        let wait = match before.map(|i| self.0.remove(i)) {
            Some(failed) => (failed.wait * 2).min(RETRY_LONGEST),
            None => RETRY_FIRST,
        };
        if self.0.len() >= LIVE_ONLY_MAX {
            self.0.remove(0);
        }
        self.0.push(Failed {
            window,
            at: now,
            wait,
        });
        wait
    }

    /// The fast way worked.
    fn forget(&mut self, window: isize) {
        self.0.retain(|f| f.window != window);
    }
}

/// What was read of a text field: its text, and whether it holds more than that (`RawElement`).
type FieldText = (String, bool);

/// The text a field gave, cut to `VALUE_CHARS`; `None` when it does not give any. A web view's
/// document holds its address, which says nothing of what is in the page.
fn field_text(control_type: i32, text: Option<String>) -> FieldText {
    let Some(text) = text else {
        return (String::new(), true);
    };
    let address = control_type == 50030
        && (text.starts_with("https://") || text.starts_with("http://"))
        && !text.contains(char::is_whitespace);
    if address {
        return (String::new(), true);
    }
    match text.char_indices().nth(VALUE_CHARS) {
        Some((end, _)) => (text[..end].to_string(), true),
        None => (text, false),
    }
}

/// Whether a control is one whose text is read: a text box or a document
/// (UIA_EditControlTypeId and UIA_DocumentControlTypeId).
fn holds_text(control_type: i32) -> bool {
    matches!(control_type, 50004 | 50030)
}

/// A control as Wayfinder keeps it: only a text box's or a document's text is kept, and never a
/// password's; one that is not known not to be a password counts as one.
fn raw_element(node: a11y::Node) -> RawElement {
    let (value, unread) = if !holds_text(node.control_type) {
        FieldText::default()
    } else if treated_as_password(node.password) {
        // Its text is never read, so it is not to be taken for an empty field.
        (String::new(), true)
    } else {
        field_text(node.control_type, node.text)
    };
    RawElement {
        name: node.name,
        value,
        unread,
        control_type: node.control_type,
        rect: node.rect,
        offscreen: node.offscreen,
    }
}

/// Whether a control is to be taken for a password field: when in doubt, it is.
pub(crate) fn treated_as_password(said: Option<bool>) -> bool {
    said.unwrap_or(true)
}

/// How many controls, and how long, a tree read control by control may take.
const LIVE_LIMIT: usize = 1500;
const LIVE_TIME: Duration = Duration::from_millis(2500);

/// The most of a text box's or document's text that is read.
const VALUE_CHARS: usize = 20_000;

/// Whether a window is, as it is now, one whose controls may be asked about.
fn may_look(
    window: &ForegroundWindow,
    now: &dyn Fn(isize) -> Result<ForegroundWindow>,
    blocked: &dyn Fn(&ForegroundWindow) -> bool,
) -> bool {
    now(window.hwnd).is_ok_and(|w| !blocked(&w))
}

/// The control with the keyboard focus in `window`, which must be in front and not `blocked`.
fn focused_in(
    window: &ForegroundWindow,
    blocked: &dyn Fn(&ForegroundWindow) -> bool,
) -> Option<a11y::Node> {
    may_look(window, &self::window, blocked)
        .then(|| a11y::focused(window.hwnd).ok())
        .flatten()
}

/// All the text of the control with the keyboard focus; `None` when it cannot be read whole, or
/// is not to be read (a password, a terminal).
pub fn focused_value(
    window: &ForegroundWindow,
    blocked: &dyn Fn(&ForegroundWindow) -> bool,
) -> Option<String> {
    may_look(window, &self::window, blocked)
        .then(|| a11y::focused_value(window.hwnd).ok())
        .flatten()
}

/// The traits of the focused field (see `a11y::FieldTraits`).
pub fn focused_traits(
    window: &ForegroundWindow,
    blocked: &dyn Fn(&ForegroundWindow) -> bool,
) -> Option<a11y::FieldTraits> {
    may_look(window, &self::window, blocked)
        .then(|| a11y::focused_traits(window.hwnd).ok())
        .flatten()
}

/// What is known of the control with the keyboard focus (see `act::Focus`).
pub fn focused_field(
    window: &ForegroundWindow,
    blocked: &dyn Fn(&ForegroundWindow) -> bool,
) -> Option<crate::act::Focus> {
    focused_in(window, blocked).map(|n| crate::act::Focus {
        password: n.password,
        editable: n.editable,
        terminal: n.terminal,
    })
}

/// Whether the keyboard focus is in a text box or a document (where Delete deletes text).
pub fn focus_is_text(
    window: &ForegroundWindow,
    blocked: &dyn Fn(&ForegroundWindow) -> bool,
) -> bool {
    focused_in(window, blocked).is_some_and(|n| holds_text(n.control_type))
}

/// The control that has the keyboard focus, as a list element (numbered 0): its kind and its
/// name, or what its toolkit calls its kind when it has no name ("search box" in some apps).
pub fn focused_element(
    window: &ForegroundWindow,
    blocked: &dyn Fn(&ForegroundWindow) -> bool,
) -> Option<UiElement> {
    let node = focused_in(window, blocked)?;
    let raw = if node.name.trim().is_empty() {
        node.kind_label
    } else {
        node.name
    };
    // Written as the lists write it, so it can be told from the same control in one: Chromium
    // ends the address bar's name with a blank here.
    let name = shorten(&raw, NAME_CHARS);
    Some(UiElement {
        id: 0,
        full_name: (name != raw).then_some(raw),
        name,
        kind: kind_name(node.control_type),
        rect: node.rect,
    })
}

/// The element of `window` under a screen point, and the window it was read from. An error when
/// another window is there, or `window` is `blocked`.
pub fn element_at(
    x: i32,
    y: i32,
    window: &ForegroundWindow,
    blocked: &dyn Fn(&ForegroundWindow) -> bool,
) -> Result<(RawElement, isize)> {
    if !may_look(window, &self::window, blocked) {
        anyhow::bail!("the window is not one to look at");
    }
    let node = a11y::element_at(x, y, window.hwnd)?;
    let mut element = raw_element(node);
    (element.value, element.unread) = FieldText::default();
    Ok((element, window.hwnd))
}

/// Whether an element of this type is something a user acts on (a button, a tab, a field…).
pub fn is_control(control_type: i32) -> bool {
    is_interactive(control_type)
}

/// UI Automation control type ids (UIA_*ControlTypeId) and the short names shown to the model.
/// The control type id of a kind name; the reverse of `kind_name`.
pub fn control_type_id(kind: &str) -> i32 {
    (50000..=50040)
        .find(|id| kind_name(*id) == kind)
        .unwrap_or(0)
}

pub fn kind_name(control_type: i32) -> &'static str {
    match control_type {
        50000 => "button",
        50001 => "calendar",
        50002 => "checkbox",
        50003 => "combobox",
        50004 => "edit",
        50005 => "link",
        50006 => "image",
        50007 => "listitem",
        50008 => "list",
        50009 => "menu",
        50010 => "menubar",
        50011 => "menuitem",
        50012 => "progressbar",
        50013 => "radio",
        50014 => "scrollbar",
        50015 => "slider",
        50016 => "spinner",
        50017 => "statusbar",
        50018 => "tablist",
        50019 => "tab",
        50020 => "text",
        50021 => "toolbar",
        50022 => "tooltip",
        50023 => "tree",
        50024 => "treeitem",
        50025 => "custom",
        50026 => "group",
        50027 => "thumb",
        50028 => "grid",
        50029 => "row",
        50030 => "document",
        50031 => "splitbutton",
        50032 => "window",
        50033 => "pane",
        50034 => "header",
        50035 => "headeritem",
        50036 => "table",
        50037 => "titlebar",
        50038 => "separator",
        50039 => "zoom",
        50040 => "appbar",
        _ => "other",
    }
}

/// Elements a user can act on: the model always sees these first.
fn is_interactive(control_type: i32) -> bool {
    matches!(
        control_type,
        50000
            | 50002
            | 50003
            | 50004
            | 50005
            | 50007
            | 50011
            | 50013
            | 50015
            | 50016
            | 50019
            | 50024
            | 50031
            | 50035
    )
}

/// Keeps the elements worth showing to the model: visible, inside the window, and either
/// interactive or named. Interactive ones come first when the list must be cut; the order of the
/// tree (roughly top to bottom) is kept.
/// `room` of `items`: half from the start, half from the end.
fn both_ends(items: &[usize], room: usize) -> impl Iterator<Item = usize> + '_ {
    let room = room.min(items.len());
    let tail = room / 2;
    let head = room - tail;
    items[..head]
        .iter()
        .chain(&items[items.len() - tail..])
        .copied()
}

pub fn select_elements(
    raw: Vec<RawElement>,
    window: &Rect,
    title: &str,
    max: usize,
) -> Vec<UiElement> {
    let mut seen = std::collections::HashSet::new();
    let title = title.trim().to_lowercase();
    let visible: Vec<RawElement> = raw
        .into_iter()
        .filter(|e| !e.offscreen && !e.rect.is_empty() && e.rect.intersects(window))
        .filter(|e| is_interactive(e.control_type) || !e.name.trim().is_empty())
        // The title bar's text repeats the window title, which the prompt already gives; as an
        // element it only distracts a small model (measured: it was picked instead of a menu).
        .filter(|e| is_interactive(e.control_type) || e.name.trim().to_lowercase() != title)
        // Containers whose only content is their name add nothing.
        .filter(|e| !matches!(e.control_type, 50026 | 50032 | 50033 | 50037))
        .filter(|e| seen.insert((e.name.clone(), e.control_type, e.rect.left, e.rect.top)))
        .collect();

    // Controls come first, then text. When there are too many, both ends of the window are kept:
    // its top (menus, headings) and its bottom (the newest messages of a chat, its text box and
    // Send button), and the middle is left out.
    let keep: Vec<bool> = if visible.len() <= max {
        vec![true; visible.len()]
    } else {
        let (interactive, text): (Vec<usize>, Vec<usize>) =
            (0..visible.len()).partition(|&i| is_interactive(visible[i].control_type));
        let room_for_interactive = max.min(interactive.len());
        let room_for_text = max - room_for_interactive;
        let mut keep = vec![false; visible.len()];
        for i in
            both_ends(&interactive, room_for_interactive).chain(both_ends(&text, room_for_text))
        {
            keep[i] = true;
        }
        keep
    };

    visible
        .into_iter()
        .zip(keep)
        .filter(|(_, k)| *k)
        .enumerate()
        .map(|(i, (e, _))| {
            let name = shorten(&e.name, NAME_CHARS);
            UiElement {
                id: i + 1,
                full_name: (name != e.name).then_some(e.name),
                name,
                kind: kind_name(e.control_type),
                rect: e.rect,
            }
        })
        .collect()
}

/// The most of a control's name that goes in a list.
const NAME_CHARS: usize = 80;

/// A text on one line, with "…" when it is cut.
fn shorten(text: &str, max_chars: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        flat
    } else {
        let mut cut: String = flat.chars().take(max_chars - 1).collect();
        cut.push('…');
        cut
    }
}

impl UiSnapshot {
    /// One line per element for the model. Positions are the element's center in thousandths of
    /// the window (0–1000 on each axis), which tells the model where things are without pixels.
    pub fn to_prompt(&self) -> String {
        let w = &self.window.rect;
        let mut out = String::new();
        for e in &self.elements {
            let (cx, cy) = e.rect.center();
            let x = ((cx - w.left) as i64 * 1000 / w.width().max(1) as i64).clamp(0, 1000);
            let y = ((cy - w.top) as i64 * 1000 / w.height().max(1) as i64).clamp(0, 1000);
            if e.name.is_empty() {
                out.push_str(&format!("[{}] {} at ({x},{y})\n", e.id, e.kind));
            } else {
                out.push_str(&format!(
                    "[{}] {} \"{}\" at ({x},{y})\n",
                    e.id, e.kind, e.name
                ));
            }
        }
        out
    }

    pub fn element(&self, id: usize) -> Option<&UiElement> {
        self.elements.iter().find(|e| e.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(name: &str, control_type: i32, rect: (i32, i32, i32, i32)) -> RawElement {
        RawElement {
            value: String::new(),
            unread: false,
            name: name.into(),
            control_type,
            rect: Rect {
                left: rect.0,
                top: rect.1,
                right: rect.2,
                bottom: rect.3,
            },
            offscreen: false,
        }
    }

    #[test]
    fn a_window_that_failed_once_is_read_the_fast_way_again_later() {
        let mut slow = LiveOnly(Vec::new());
        let start = Instant::now();
        let after = |s: u64| start + Duration::from_secs(s);
        assert!(!slow.contains(7, start));
        assert_eq!(slow.add(7, start), RETRY_FIRST);
        assert!(slow.contains(7, after(29)));
        assert!(!slow.contains(8, after(29)), "another window");
        assert!(!slow.contains(7, after(30)), "tried again");
        // It fails again: longer, and never longer than the limit.
        assert_eq!(slow.add(7, after(30)), RETRY_FIRST * 2);
        assert!(slow.contains(7, after(80)));
        assert!(!slow.contains(7, after(90)));
        for _ in 0..10 {
            assert!(slow.add(7, after(90)) <= RETRY_LONGEST);
        }
        assert_eq!(slow.add(7, after(90)), RETRY_LONGEST);
        // It works: nothing is left of it.
        slow.forget(7);
        assert!(!slow.contains(7, after(90)));
        assert_eq!(slow.add(7, after(90)), RETRY_FIRST);
    }

    #[test]
    fn only_the_last_windows_that_failed_are_kept() {
        let mut slow = LiveOnly(Vec::new());
        let now = Instant::now();
        for window in 0..100 {
            slow.add(window, now);
        }
        assert_eq!(slow.0.len(), LIVE_ONLY_MAX);
        assert!(slow.contains(99, now) && !slow.contains(0, now));
    }

    #[test]
    fn a_processs_command_line_can_be_read() {
        // This test's own process.
        let line = process::command_line(std::process::id()).unwrap();
        assert!(line.to_lowercase().contains("wayfinder"), "{line}");
        assert_eq!(process::command_line(0), None);
    }

    #[test]
    fn only_a_solid_window_covers_what_is_behind_it() {
        let plain = Surface::default();
        let layered = Surface {
            layered: true,
            ..plain
        };
        let see_through = Surface {
            see_through: true,
            ..layered
        };
        let no_picture = Surface {
            no_picture: true,
            ..plain
        };
        assert!(covers(plain, true));
        assert!(covers(plain, false));
        assert!(!covers(layered, true));
        assert!(!covers(see_through, false));
        // Drawn by the app itself: its main window is there, a helper window may show nothing.
        assert!(covers(no_picture, true));
        assert!(!covers(no_picture, false));
    }

    #[test]
    fn a_text_of_what_may_be_a_password_is_never_kept() {
        let node = |password| a11y::Node {
            control_type: 50004,
            password,
            text: Some("hunter2".into()),
            ..Default::default()
        };
        assert_eq!(raw_element(node(None)).value, "");
        assert_eq!(raw_element(node(Some(true))).value, "");
        assert_eq!(raw_element(node(Some(false))).value, "hunter2");
    }

    const WINDOW: Rect = Rect {
        left: 0,
        top: 0,
        right: 1000,
        bottom: 800,
    };

    #[test]
    fn a_hidden_controls_text_is_not_kept() {
        let mut hidden = raw("Draft", 50004, (0, 0, 10, 10));
        hidden.value = "not on screen".into();
        hidden.offscreen = true;
        let mut shown = hidden.clone();
        shown.offscreen = false;
        assert_eq!(texts_of(&[hidden, shown]).len(), 1);
    }

    #[test]
    fn a_broken_chain_of_owners_ends_in_an_unidentified_window() {
        use desktop::Link;
        let known = |hwnd| {
            Ok(ForegroundWindow {
                process: "app".into(),
                app: "app".into(),
                ..unknown(hwnd)
            })
        };
        let ids = |all: Vec<ForegroundWindow>| -> Vec<(isize, bool)> {
            all.iter().map(|w| (w.hwnd, w.is_identified())).collect()
        };
        let chain = |link: &dyn Fn(isize) -> Result<Link>| ids(follow(1, link, &known, true));
        let ends = |h| Ok(if h == 1 { Link::Window(2) } else { Link::None });
        assert_eq!(chain(&ends), [(2, true)]);
        // The owner cannot be read.
        let gone = |_| anyhow::bail!("gone");
        assert_eq!(
            ids(follow(1, &ends, &gone, true)),
            [(2, false)],
            "unreadable owner"
        );
        // Nor can whose it is.
        assert_eq!(chain(&|_| anyhow::bail!("no answer")), [(1, false)]);
        // A chain with no end, and one that goes round.
        let long = chain(&|h| Ok(Link::Window(h + 1)));
        assert_eq!((long.len(), long.last()), (9, Some(&(10, false))));
        let round = chain(&|h| Ok(Link::Window(if h == 1 { 2 } else { 1 })));
        assert_eq!(round, [(2, true), (1, false)]);
        let group = |_| Ok(Link::Group(vec![5, 6]));
        assert_eq!(chain(&group), [(5, true), (6, true)]);
        assert!(follow(1, &group, &known, false).is_empty());
    }

    #[test]
    fn a_blocked_or_gone_window_is_not_looked_into() {
        let window = unknown(1);
        let same = |h| Ok(unknown(h));
        assert!(may_look(&window, &same, &|_| false));
        assert!(!may_look(&window, &same, &|_| true));
        assert!(!may_look(&window, &|_| anyhow::bail!("gone"), &|_| false));
        // As it is now, not as it was.
        let moved = |h| {
            Ok(ForegroundWindow {
                title: "Bank".into(),
                ..unknown(h)
            })
        };
        assert!(!may_look(&window, &moved, &|w| w.title == "Bank"));
    }

    #[test]
    fn terminals_are_told_by_their_names() {
        let mut w = unknown(1);
        assert!(!w.is_terminal());
        w.process = "gnome-terminal-server".into();
        assert!(w.is_terminal());
        w.process = "python3".into();
        w.aliases = vec!["terminator".into(), "Terminator".into()];
        assert!(w.is_terminal());
    }

    #[test]
    fn hidden_empty_and_outside_elements_are_dropped() {
        let mut hidden = raw("Hidden", 50000, (10, 10, 50, 30));
        hidden.offscreen = true;
        let elements = select_elements(
            vec![
                raw("Save", 50000, (10, 10, 60, 30)),
                hidden,
                raw("Zero", 50000, (10, 10, 10, 30)),
                raw("Far away", 50000, (2000, 10, 2050, 30)),
                raw("", 50020, (10, 40, 60, 60)),
                raw("Main window", 50032, (0, 0, 1000, 800)),
            ],
            &WINDOW,
            "Notes",
            100,
        );
        let names: Vec<&str> = elements.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["Save"]);
        assert_eq!(elements[0].id, 1);
    }

    #[test]
    fn unnamed_buttons_stay_because_they_are_interactive() {
        let elements =
            select_elements(vec![raw("", 50000, (10, 10, 40, 40))], &WINDOW, "Notes", 10);
        assert_eq!(elements.len(), 1);
        assert_eq!(elements[0].kind, "button");
    }

    #[test]
    fn interactive_elements_win_when_the_list_is_cut() {
        let mut input = Vec::new();
        for i in 0..5 {
            input.push(raw(
                &format!("Paragraph {i}"),
                50020,
                (0, i * 20, 500, i * 20 + 15),
            ));
        }
        input.push(raw("Settings", 50000, (900, 10, 940, 40)));
        let elements = select_elements(input, &WINDOW, "Notes", 3);
        assert_eq!(elements.len(), 3);
        assert!(elements.iter().any(|e| e.name == "Settings"));
        // Tree order is kept: the two paragraphs that fit come before the button.
        assert_eq!(elements.last().unwrap().name, "Settings");
        assert_eq!(elements.iter().map(|e| e.id).collect::<Vec<_>>(), [1, 2, 3]);
    }

    #[test]
    fn a_long_chat_keeps_its_newest_messages_and_its_text_box() {
        let mut input = vec![raw("Search", 50004, (0, 0, 300, 20))];
        for i in 0..40 {
            input.push(raw(
                &format!("Message {i}"),
                50020,
                (0, 30 + i * 10, 500, 38 + i * 10),
            ));
        }
        input.push(raw("Type a message", 50004, (0, 460, 450, 480)));
        input.push(raw("Send", 50000, (460, 460, 490, 480)));
        let names: Vec<String> = select_elements(input, &WINDOW, "Chat", 9)
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(
            names,
            [
                "Search",
                "Message 0",
                "Message 1",
                "Message 2",
                "Message 37",
                "Message 38",
                "Message 39",
                "Type a message",
                "Send"
            ]
        );
    }

    #[test]
    fn web_addresses_are_not_texts() {
        let read = |control_type, text: &str| field_text(control_type, Some(text.into()));
        // The page behind the address was not read.
        assert_eq!(
            read(50030, "https://example.com/?a=1"),
            (String::new(), true)
        );
        assert_eq!(
            read(50004, "https://example.com"),
            ("https://example.com".to_string(), false)
        );
        assert_eq!(
            read(50030, "Hello there"),
            ("Hello there".to_string(), false)
        );
    }

    #[test]
    fn a_text_not_read_whole_is_marked() {
        // An empty field is known to be empty; one that gives no text is not known at all.
        assert_eq!(field_text(50004, Some(String::new())), Default::default());
        assert_eq!(field_text(50030, None), (String::new(), true));
        let (text, unread) = field_text(50030, Some("ñ".repeat(VALUE_CHARS + 1)));
        assert_eq!((text.chars().count(), unread), (VALUE_CHARS, true));
        let (text, unread) = field_text(50030, Some("ñ".repeat(VALUE_CHARS)));
        assert_eq!((text.chars().count(), unread), (VALUE_CHARS, false));
    }

    #[test]
    fn password_prompts_are_told_by_their_names() {
        let named = |process: &str| ForegroundWindow {
            hwnd: 1,
            title: String::new(),
            app: process.into(),
            process: process.into(),
            rect: Rect::default(),
            aliases: Vec::new(),
        };
        for name in ["pinentry-gtk-2", "ssh-askpass", "gcr-prompter"] {
            assert!(asks_a_password(&named(name)), "{name}");
        }
        assert!(!asks_a_password(&named("polybar")));
    }

    #[test]
    fn duplicates_are_listed_once() {
        let elements = select_elements(
            vec![
                raw("OK", 50000, (10, 10, 60, 30)),
                raw("OK", 50000, (10, 10, 60, 30)),
            ],
            &WINDOW,
            "Notes",
            10,
        );
        assert_eq!(elements.len(), 1);
    }

    #[test]
    fn title_bar_text_that_repeats_the_title_is_dropped() {
        let elements = select_elements(
            vec![
                raw("Calculator", 50020, (10, 0, 90, 20)),
                raw("Calculator", 50000, (100, 0, 190, 20)),
                raw("Display is 0", 50020, (10, 40, 300, 80)),
            ],
            &WINDOW,
            "Calculator",
            10,
        );
        let kinds: Vec<&str> = elements.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, ["button", "text"]);
    }

    #[test]
    fn long_names_are_flattened_and_cut() {
        assert_eq!(shorten("a\n  b\tc", 80), "a b c");
        let long = "x".repeat(100);
        assert_eq!(shorten(&long, 10).chars().count(), 10);
        assert!(shorten(&long, 10).ends_with('…'));
    }

    #[test]
    fn a_control_keeps_the_whole_name_it_is_found_by() {
        let long = format!(
            "Move the selected items {}and delete them",
            "again ".repeat(15)
        );
        let elements = select_elements(
            vec![
                raw("Save", 50000, (0, 0, 80, 20)),
                raw(&long, 50000, (0, 30, 80, 50)),
                raw(" Two\nlines ", 50000, (0, 60, 80, 80)),
            ],
            &WINDOW,
            "",
            10,
        );
        // Shown short, and as it is for the toolkit, where controls are looked up by their exact name.
        assert_eq!(elements[0].full_name, None);
        assert_eq!(elements[0].whole_name(), "Save");
        assert_eq!(elements[1].name.chars().count(), NAME_CHARS);
        assert!(elements[1].name.ends_with('…'));
        assert_eq!(elements[1].whole_name(), long);
        assert_eq!(elements[2].name, "Two lines");
        assert_eq!(elements[2].whole_name(), " Two\nlines ");
    }

    #[test]
    fn the_prompt_uses_thousandths_of_the_window() {
        let snapshot = UiSnapshot {
            values: Vec::new(),
            unread: Vec::new(),
            window: ForegroundWindow {
                hwnd: 0,
                title: "App".into(),
                process: "app.exe".into(),
                app: "app.exe".into(),
                rect: Rect {
                    left: 100,
                    top: 100,
                    right: 1100,
                    bottom: 600,
                },
                aliases: Vec::new(),
            },
            elements: vec![UiElement {
                id: 1,
                name: "Settings".into(),
                full_name: None,
                kind: "button",
                rect: Rect {
                    left: 1000,
                    top: 100,
                    right: 1100,
                    bottom: 150,
                },
            }],
            total: 1,
            took_ms: 0,
        };
        assert_eq!(
            snapshot.to_prompt(),
            "[1] button \"Settings\" at (950,50)\n"
        );
    }
}
