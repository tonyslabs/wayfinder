//! One way to read and use a window.
//!
//! "Teach me" and "do it" call these, which go to the accessibility tree (`uia`, `act`) and to
//! `capture`.

use anyhow::Result;

use crate::uia::{self, ForegroundWindow, UiElement, UiSnapshot};
use crate::{act, capture};

/// The window's controls, and in its `window` the title it had once they were read.
pub fn snapshot(window: &ForegroundWindow, max: usize) -> Result<UiSnapshot> {
    uia::snapshot(window.clone(), max)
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

/// `picture`, unless the window is off limits, checked as `read` does.
pub fn read_picture(
    window: &mut ForegroundWindow,
    max_side: u32,
    blocked: Blocked,
) -> Result<Vec<u8>> {
    read_picture_from(&Desktop, window, max_side, blocked)
}

fn read_picture_from(
    source: &dyn Source,
    window: &mut ForegroundWindow,
    max_side: u32,
    blocked: Blocked,
) -> Result<Vec<u8>> {
    check_in(source, window, blocked)?;
    let png = source.picture(window, max_side)?;
    check_in(source, window, blocked)?;
    Ok(png)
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

/// Presses a key in the window, which must be in front.
pub fn press(window: &ForegroundWindow, key: &str, shortcut: &act::Shortcut) -> Result<()> {
    if uia::foreground_window().map(|w| w.hwnd).ok() != Some(window.hwnd) {
        anyhow::bail!("bring the window to the front so I can press {key} in it");
    }
    act::press_shortcut(shortcut)
}

/// Types `text` on the keyboard into the window, which must be in front (keys of a calculation,
/// a name to search).
pub fn keys(window: &ForegroundWindow, text: &str, blocked: Blocked) -> Result<()> {
    if uia::foreground_window().map(|w| w.hwnd).ok() != Some(window.hwnd) {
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
        let picture = read_picture_from(&tab, &mut window, 800, &blocked)
            .err()
            .unwrap();
        assert_eq!(why(picture).as_deref(), Some("blocked"));
    }
}
