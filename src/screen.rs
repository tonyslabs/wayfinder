//! One way to read and use a window.
//!
//! "Teach me" and "do it" call these, which go to the accessibility tree (`uia`, `act`) and to
//! `capture`.

use anyhow::{Result, bail};

use crate::strings::Strings;
use crate::uia::{self, ForegroundWindow, UiElement, UiSnapshot};
use crate::{act, capture};

/// The window's controls, and in its `window` the title it had once they were read.
pub fn snapshot(window: &ForegroundWindow, max: usize) -> Result<UiSnapshot> {
    if window.is_desktop() {
        return Ok(nothing_in(window));
    }
    uia::snapshot(window.clone(), max)
}

/// A snapshot with nothing in it, of a window that is not read.
pub fn nothing_in(window: &ForegroundWindow) -> UiSnapshot {
    UiSnapshot {
        window: window.clone(),
        elements: Vec::new(),
        values: Vec::new(),
        unread: Vec::new(),
        total: 0,
        took_ms: 0,
    }
}

/// A picture of the window, as PNG, no side longer than `max_side`.
pub fn picture(window: &ForegroundWindow, max_side: u32) -> Result<Vec<u8>> {
    capture::capture_window(window)?.fit(max_side).to_png()
}

/// Where `read` and `check` look: the desktop, or a test's stand-in for it.
trait Source {
    fn current(&self, window: &ForegroundWindow) -> Option<ForegroundWindow>;
    fn snapshot(&self, window: &ForegroundWindow, max: usize) -> Result<UiSnapshot>;
    fn picture(&self, window: &ForegroundWindow, max_side: u32) -> Result<Vec<u8>>;
    /// Every window that shows on screen.
    fn shown(&self) -> Result<Vec<ForegroundWindow>>;
}

struct Desktop;

impl Source for Desktop {
    fn current(&self, window: &ForegroundWindow) -> Option<ForegroundWindow> {
        current(window)
    }
    fn snapshot(&self, window: &ForegroundWindow, max: usize) -> Result<UiSnapshot> {
        snapshot(window, max)
    }
    fn picture(&self, window: &ForegroundWindow, max_side: u32) -> Result<Vec<u8>> {
        picture(window, max_side)
    }
    fn shown(&self) -> Result<Vec<ForegroundWindow>> {
        Ok(uia::shown_windows()?
            .into_iter()
            .map(|s| s.window)
            .collect())
    }
}

/// Why a window must not be looked at, if it must not (`blocked_windows`, and the private windows
/// when the model is in the cloud).
pub type Blocked<'a> = &'a dyn Fn(&ForegroundWindow) -> Option<String>;

/// The window came to be one that must not be looked at: why. What was read of it is dropped.
#[derive(Debug)]
pub struct OffLimits(pub String);

impl std::fmt::Display for OffLimits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OffLimits {}

/// `snapshot`, unless the window is off limits. A browser keeps its window from one page to the
/// next, so its title is read again, and checked, right before and right after; `window` is left
/// as it is now.
pub fn read(window: &mut ForegroundWindow, max: usize, blocked: Blocked) -> Result<UiSnapshot> {
    read_from(&Desktop, window, max, blocked)
}

fn read_from(
    source: &dyn Source,
    window: &mut ForegroundWindow,
    max: usize,
    blocked: Blocked,
) -> Result<UiSnapshot> {
    check_in(source, window, blocked)?;
    let read = source.snapshot(window, max)?;
    window.title.clone_from(&read.window.title);
    match blocked(window) {
        Some(why) => Err(OffLimits(why).into()),
        None => Ok(read),
    }
}

/// What a picture must leave out, besides what may not be read at all.
pub struct Pictures<'a> {
    /// Whether a window is one not to be looked at. It only answers: asking it about the windows
    /// around the one pictured must change nothing.
    pub hidden: &'a dyn Fn(&ForegroundWindow) -> bool,
    /// Terminals may be pictured (`capture_terminals`).
    pub terminals: bool,
    /// The user's language, for why there is no picture.
    pub say: &'static Strings,
}

/// `picture`, unless the window is off limits, checked as `read` does.
pub fn read_picture(
    window: &mut ForegroundWindow,
    max_side: u32,
    blocked: Blocked,
    rules: &Pictures,
) -> Result<Vec<u8>> {
    read_picture_from(&Desktop, window, max_side, blocked, rules)
}

fn read_picture_from(
    source: &dyn Source,
    window: &mut ForegroundWindow,
    max_side: u32,
    blocked: Blocked,
    rules: &Pictures,
) -> Result<Vec<u8>> {
    let allowed = |window: &ForegroundWindow| {
        if !rules.terminals && window.is_terminal() {
            bail!("{}", rules.say.no_picture_terminal);
        }
        nothing_hidden_under(source, window, rules)
    };
    check_in(source, window, blocked)?;
    allowed(window)?;
    let png = source.picture(window, max_side)?;
    check_in(source, window, blocked)?;
    allowed(window)?;
    Ok(png)
}

/// A window's picture starts as what was on screen under it, and keeps that where the app has
/// not painted (see `docs/LINUX.md`): none is taken while a window that must not be looked at
/// or pictured shares its place. The window's text can still be read.
fn nothing_hidden_under(
    source: &dyn Source,
    window: &ForegroundWindow,
    rules: &Pictures,
) -> Result<()> {
    let under = source.shown()?.into_iter().any(|other| {
        other.hwnd != window.hwnd
            && other.rect.intersects(&window.rect)
            && ((!rules.terminals && other.is_terminal()) || (rules.hidden)(&other))
    });
    if under {
        bail!("{}", rules.say.no_picture_hidden);
    }
    Ok(())
}

/// Reads the window's title and place again; an error when it is off limits by now.
pub fn check(window: &mut ForegroundWindow, blocked: Blocked) -> Result<()> {
    check_in(&Desktop, window, blocked)
}

fn check_in(source: &dyn Source, window: &mut ForegroundWindow, blocked: Blocked) -> Result<()> {
    if let Some(now) = source.current(window) {
        *window = now;
    }
    match blocked(window) {
        Some(why) => Err(OffLimits(why).into()),
        None => Ok(()),
    }
}

/// What was read a moment ago is looked at again right before it is used: the window is the
/// same, at the same place and with the same title, it may still be read, and `element` is still
/// where it was with nothing on top of it. The window is brought to the front when it has to.
pub fn revalidate(
    window: &ForegroundWindow,
    element: Option<&UiElement>,
    blocked: Blocked,
) -> Result<()> {
    let Some(now) = current(window) else {
        bail!("the window is gone");
    };
    if let Some(why) = blocked(&now) {
        return Err(OffLimits(why).into());
    }
    act::may_act(&now)?;
    let changed = |what: &str| anyhow::Error::new(act::Gone(what.into()));
    if now.title != window.title || now.rect != window.rect || now.process != window.process {
        return Err(changed("the window changed"));
    }
    let Some(element) = element else {
        return Ok(());
    };
    let control = act::find(window.hwnd, element)?;
    let moved = || changed("the control is not where it was");
    let rect = control.rect().ok_or_else(moved)?;
    let (was, is) = (element.rect.center(), rect.center());
    if (was.0 - is.0).abs() > MOVED || (was.1 - is.1).abs() > MOVED {
        return Err(moved());
    }
    if !act::bring_to_front(window.hwnd) || !act::covers(window.hwnd, is.0, is.1) {
        return Err(anyhow::Error::new(act::Refused(
            "something covers that control".into(),
        )));
    }
    Ok(())
}

/// How far a control may be from where it was read.
const MOVED: i32 = 4;

/// Uses a control the way a click would, or types `text` into it; says how, for the log.
pub fn use_element(
    window: &ForegroundWindow,
    element: &uia::UiElement,
    text: Option<&str>,
) -> Result<String> {
    let control = act::find(window.hwnd, element)?;
    let used = match text {
        Some(text) => act::set_text(window.hwnd, &control, element, text)?,
        None => act::activate(window.hwnd, &control)?,
    };
    Ok(format!("{used:?}"))
}

/// Writes `text` at the end of what a text field holds, leaving the rest as it is; says how, for
/// the log.
pub fn add_text(window: &ForegroundWindow, element: &UiElement, text: &str) -> Result<String> {
    let control = act::find(window.hwnd, element)?;
    Ok(format!(
        "{:?}",
        act::add_text(window.hwnd, &control, element, text)?
    ))
}

/// Presses a key in the window, which must be in front and have the keyboard.
pub fn press(
    window: &ForegroundWindow,
    key: &str,
    shortcut: &act::Shortcut,
    blocked: Blocked,
) -> Result<()> {
    act::may_type(window)?;
    act::bring_to_front(window.hwnd);
    if !act::has_focus(window.hwnd) {
        anyhow::bail!("bring the window to the front so I can press {key} in it");
    }
    act::may_press(
        uia::focused_field(window, &|w| blocked(w).is_some()),
        shortcut,
    )?;
    act::press_shortcut(shortcut)
}

/// Types `text` on the keyboard into the window, which must be in front (keys of a calculation,
/// a name to search).
pub fn keys(window: &ForegroundWindow, text: &str, blocked: Blocked) -> Result<()> {
    act::may_type(window)?;
    act::bring_to_front(window.hwnd);
    if !act::has_focus(window.hwnd) {
        anyhow::bail!("bring the window to the front so I can type in it");
    }
    act::type_keys(window, text, &|w| blocked(w).is_some())
}

/// Scrolls a page down or up, in `element` or the window's main area (see `act::scroll`). Says
/// how, for the log.
pub fn scroll(
    window: &ForegroundWindow,
    element: Option<&UiElement>,
    down: bool,
) -> Result<String> {
    let control = match element {
        Some(e) => Some(act::find(window.hwnd, e)?),
        None => None,
    };
    Ok(act::scroll(window.hwnd, control.as_ref(), down)?.to_string())
}

/// Drags `from` onto `to`, both in `window`, with the real mouse: the window is brought to the
/// front first, since the pointer acts on what is on top.
pub fn drag(window: &ForegroundWindow, from: &UiElement, to: &UiElement) -> Result<()> {
    if !act::bring_to_front(window.hwnd) {
        anyhow::bail!("the window did not come to the front to drag in it");
    }
    act::drag(window.hwnd, from.rect.center(), to.rect.center())
}

/// Clicks a spot of the window with the real mouse (a step chosen from a screenshot): the window
/// is brought to the front first, and nothing may cover the spot.
pub fn click_at(window: &ForegroundWindow, x: i32, y: i32) -> Result<()> {
    if !act::bring_to_front(window.hwnd) {
        anyhow::bail!("the window did not come to the front to click in it");
    }
    act::click_at(window.hwnd, x, y)
}

/// The front window now.
pub fn front() -> Option<ForegroundWindow> {
    uia::foreground_window().ok()
}

/// The window as it is now (where it is, and its title), or `None` when it is gone.
pub fn current(window: &ForegroundWindow) -> Option<ForegroundWindow> {
    if window.is_desktop() {
        return Some(window.clone());
    }
    if !uia::is_window(window.hwnd) {
        return None;
    }
    Some(uia::window(window.hwnd).unwrap_or_else(|_| window.clone()))
}

/// The control under a point of the screen: (name, kind, is a control, its top-level window).
pub fn element_at(
    x: i32,
    y: i32,
    window: &ForegroundWindow,
    blocked: &dyn Fn(&ForegroundWindow) -> bool,
) -> Result<(String, String, bool, isize)> {
    let (element, root) = uia::element_at(x, y, window, blocked)?;
    Ok((
        element.name,
        uia::kind_name(element.control_type).to_string(),
        uia::is_control(element.control_type),
        root,
    ))
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::brain::Language;
    use crate::strings;
    use crate::uia::Rect;

    /// A window that no screen shows, whose title the test changes.
    struct Tab(RefCell<String>);

    impl Source for Tab {
        fn current(&self, window: &ForegroundWindow) -> Option<ForegroundWindow> {
            Some(ForegroundWindow {
                title: self.0.borrow().clone(),
                ..window.clone()
            })
        }
        fn snapshot(&self, window: &ForegroundWindow, _: usize) -> Result<UiSnapshot> {
            Ok(UiSnapshot {
                window: self.current(window).unwrap(),
                elements: Vec::new(),
                values: Vec::new(),
                unread: Vec::new(),
                total: 0,
                took_ms: 0,
            })
        }
        fn picture(&self, _: &ForegroundWindow, _: u32) -> Result<Vec<u8>> {
            Ok(vec![1])
        }
        fn shown(&self) -> Result<Vec<ForegroundWindow>> {
            Ok(Vec::new())
        }
    }

    /// The window asked about, and another at `left`.
    struct Two(i32);

    fn at(hwnd: isize, title: &str, left: i32) -> ForegroundWindow {
        ForegroundWindow {
            hwnd,
            title: title.into(),
            process: "app".into(),
            app: "app".into(),
            rect: Rect {
                left,
                top: 0,
                right: left + 100,
                bottom: 100,
            },
            aliases: Vec::new(),
        }
    }

    impl Source for Two {
        fn current(&self, _: &ForegroundWindow) -> Option<ForegroundWindow> {
            None
        }
        fn snapshot(&self, _: &ForegroundWindow, _: usize) -> Result<UiSnapshot> {
            unreachable!()
        }
        fn picture(&self, _: &ForegroundWindow, _: u32) -> Result<Vec<u8>> {
            Ok(vec![1])
        }
        fn shown(&self) -> Result<Vec<ForegroundWindow>> {
            Ok(vec![at(1, "Notes", 0), at(2, "Secret", self.0)])
        }
    }

    #[test]
    fn no_picture_is_taken_over_a_blocked_window() {
        let seen = std::cell::Cell::new(0);
        // Asked only about the window itself: what it notes is what was looked at.
        let blocked = |w: &ForegroundWindow| {
            assert_eq!(w.title, "Notes");
            seen.set(seen.get() + 1);
            None
        };
        let hidden = |w: &ForegroundWindow| w.title == "Secret";
        let picture = |left| {
            let mut window = at(1, "Notes", 0);
            read_picture_from(
                &Two(left),
                &mut window,
                800,
                &blocked,
                &rules(&hidden, false),
            )
        };
        for (lang, says) in [
            (Language::Spanish, "sin imagen"),
            (Language::English, "no picture"),
        ] {
            let mut window = at(1, "Notes", 0);
            let rules = Pictures {
                say: strings::for_language(lang),
                ..rules(&hidden, false)
            };
            let why = read_picture_from(&Two(50), &mut window, 800, &blocked, &rules).unwrap_err();
            assert!(why.to_string().contains(says), "{why}");
        }
        assert!(picture(50).is_err(), "it shares its place");
        assert_eq!(picture(100).unwrap(), [1], "beside it");
        assert!(seen.get() > 0);
    }

    fn rules(hidden: &dyn Fn(&ForegroundWindow) -> bool, terminals: bool) -> Pictures<'_> {
        Pictures {
            hidden,
            terminals,
            say: strings::for_language(Language::English),
        }
    }

    #[test]
    fn a_terminal_is_pictured_only_when_the_settings_allow_it() {
        let nothing = |_: &ForegroundWindow| None;
        let shown = |_: &ForegroundWindow| false;
        let take = |process: &str, terminals| {
            let mut window = at(1, "Notes", 0);
            window.process = process.into();
            read_picture_from(
                &Two(500),
                &mut window,
                800,
                &nothing,
                &rules(&shown, terminals),
            )
        };
        assert!(take("alacritty", false).is_err());
        assert!(take("xterm", false).is_err());
        assert!(take("alacritty", true).is_ok());
        assert!(take("mousepad", false).is_ok());
    }

    #[test]
    fn a_tab_that_goes_to_a_blocked_page_is_not_read() {
        let tab = Tab(RefCell::new("Weather - Browser".into()));
        let mut window = ForegroundWindow {
            hwnd: 1,
            title: "Weather - Browser".into(),
            process: "browser".into(),
            app: "browser".into(),
            rect: Rect::default(),
            aliases: Vec::new(),
        };
        let blocked = |w: &ForegroundWindow| w.title.contains("Bank").then(|| "blocked".into());
        assert!(check_in(&tab, &mut window, &blocked).is_ok());
        // The same window goes to another page.
        *tab.0.borrow_mut() = "My Bank - Browser".into();
        let why = |e: anyhow::Error| e.downcast_ref::<OffLimits>().map(|o| o.0.clone());
        let before = window.clone();
        let read = read_from(&tab, &mut window, 80, &blocked).err().unwrap();
        assert_eq!(why(read).as_deref(), Some("blocked"));
        assert_eq!(window.title, "My Bank - Browser");
        let mut window = before;
        let hidden = |_: &ForegroundWindow| false;
        let picture = read_picture_from(&tab, &mut window, 800, &blocked, &rules(&hidden, false))
            .err()
            .unwrap();
        assert_eq!(why(picture).as_deref(), Some("blocked"));
    }
}
