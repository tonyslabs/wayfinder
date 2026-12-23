//! Acting on a window: what "do it" uses to click and type.
//!
//! Controls are used through UI Automation first (Invoke, SelectionItem, Toggle, ExpandCollapse,
//! Value): that needs no mouse, works on a window that is not in front, and cannot land on the
//! wrong thing if a window moves. Only when a control offers none of those is a real click sent,
//! and only when nothing covers the control's centre.
//!
//! Everything sent from here is marked by Windows as injected, and carries Wayfinder's own mark
//! (`OWN_INPUT`): that is how the safety gate tells Wayfinder's input from the user's, even when
//! the user's keys come through a program that remaps them.

use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::platform::a11y::{self, Answer, Ask, Control, Scroller};
use crate::platform::desktop;
use crate::platform::input::{self, Input};
use crate::uia::{
    Rect, USE_LIMIT, UiElement, check_responding, control_type_id, treated_as_password,
};

/// A key, by the code the whole of Wayfinder uses (Windows' virtual-key codes, which the
/// platform maps to its own).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key(pub u16);

pub const VK_BACK: Key = Key(0x08);
pub const VK_TAB: Key = Key(0x09);
pub const VK_RETURN: Key = Key(0x0D);
pub const VK_SHIFT: Key = Key(0x10);
pub const VK_CONTROL: Key = Key(0x11);
pub const VK_MENU: Key = Key(0x12);
pub const VK_ESCAPE: Key = Key(0x1B);
pub const VK_SPACE: Key = Key(0x20);
pub const VK_PRIOR: Key = Key(0x21);
pub const VK_NEXT: Key = Key(0x22);
pub const VK_END: Key = Key(0x23);
pub const VK_HOME: Key = Key(0x24);
pub const VK_LEFT: Key = Key(0x25);
pub const VK_UP: Key = Key(0x26);
pub const VK_RIGHT: Key = Key(0x27);
pub const VK_DOWN: Key = Key(0x28);
pub const VK_INSERT: Key = Key(0x2D);
pub const VK_DELETE: Key = Key(0x2E);

/// How a control was used, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Used {
    Invoke,
    Select,
    Toggle,
    Expand,
    Collapse,
    DefaultAction,
    SetValue,
    /// Text put at the end of a field by a message to it, with no keys.
    Added,
    Click,
    Typed,
}

/// Whether a control took what it was asked to do. No answer in time counts: the control has the
/// request and is busy with it (a button that opens a dialog may answer when the dialog closes),
/// and asking in another way would be a second click.
fn took(answer: Answer) -> bool {
    match answer {
        Answer::Done | Answer::TimedOut => true,
        Answer::Failed => false,
    }
}

/// The live control behind an element of a snapshot: same kind and name, closest to where it was.
pub fn find(window: isize, element: &UiElement) -> Result<Control> {
    check_responding(window)?;
    let found = a11y::find_all(
        window,
        control_type_id(element.kind),
        element.whole_name(),
        USE_LIMIT,
    )?;
    let (cx, cy) = element.rect.center();
    found
        .into_iter()
        .min_by_key(|candidate| {
            let (x, y) = candidate.rect().unwrap_or_default().center();
            (i64::from(x - cx)).pow(2) + (i64::from(y - cy)).pow(2)
        })
        .ok_or_else(|| {
            anyhow::Error::new(Gone(format!(
                "{} \"{}\" is no longer there",
                element.kind, element.name
            )))
        })
}

/// A control that was in the window when it was read, and is not when it is used: the window
/// changed in between (results still loading, a list redrawn). Reading it again may find it.
#[derive(Debug)]
pub struct Gone(pub String);

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Gone {}

/// A step that cannot be done the way it was asked, though another one may do: the model is told
/// why, and chooses again.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Brings a top-level window to the front, restoring it when it is minimized; whether it is
/// there. No input is sent, so the user's mouse and keyboard are left alone.
pub fn bring_to_front(window: isize) -> bool {
    desktop::bring_to_front(window)
}

/// Scrolls a page down or up: in `control` (or the nearest container of it that scrolls), or else
/// in the window's largest area that scrolls. Through the accessibility tree, so the mouse does
/// not move; a window without one gets Page Down / Page Up, when it is in front. Says how, for
/// the log.
pub fn scroll(window: isize, control: Option<&Control>, down: bool) -> Result<&'static str> {
    may_act_in(window)?;
    let target = match control {
        Some(c) => c.scrollable_around(),
        None => largest_scrollable(window)?,
    };
    input::check_step()?;
    if let Some(p) = target
        && took(p.scroll(down)?)
    {
        return Ok("the wheel");
    }
    may_type_in(window)?;
    if !has_focus(window) {
        bail!("bring the window to the front so I can scroll in it");
    }
    press(if down { VK_NEXT } else { VK_PRIOR })?;
    Ok("Page Down / Page Up")
}

/// The window's largest area that scrolls up and down: the page, the list, the document.
fn largest_scrollable(window: isize) -> Result<Option<Scroller>> {
    Ok(a11y::scrollables(window, USE_LIMIT)?
        .into_iter()
        .max_by_key(|(r, _)| i64::from(r.width()) * i64::from(r.height()))
        .map(|(_, scroller)| scroller))
}

/// Whether a control is a password field: Wayfinder never types into one. One that does not say
/// counts as one.
pub fn is_password(control: &Control) -> bool {
    treated_as_password(control.password())
}

/// Why nothing is sent to a window that cannot be told whose it is, or shows another computer.
pub const NOT_THIS_WINDOW: &str =
    "that window is not one Wayfinder acts in (unidentified, or another computer's screen)";
/// Why nothing is typed into a terminal.
pub const NO_TERMINALS: &str = "Wayfinder never types into a terminal";

/// Whether anything may be done in `window` at all: a terminal is not even clicked in (a
/// middle click pastes, and a menu item runs).
pub fn may_act(window: &crate::uia::ForegroundWindow) -> Result<()> {
    if !window.is_identified() || window.is_remote_viewer() || window.is_desktop() {
        bail!(NOT_THIS_WINDOW);
    }
    if window.is_terminal() {
        bail!(NO_TERMINALS);
    }
    Ok(())
}

/// Whether keys may be sent to `window`.
pub fn may_type(window: &crate::uia::ForegroundWindow) -> Result<()> {
    may_act(window)
}

fn may_act_in(window: isize) -> Result<()> {
    may_act(&desktop::describe(window)?)
}

fn may_type_in(window: isize) -> Result<()> {
    may_type(&desktop::describe(window)?)
}

/// Uses a control the way a click would: invoke a button, select a tab or list item, toggle a
/// checkbox, open a menu. Falls back to a real click at its centre.
pub fn activate(window: isize, control: &Control) -> Result<Used> {
    may_act_in(window)?;
    if !control.is_enabled() {
        bail!(Refused("the control is disabled".into()));
    }
    // Activating a text field is pressing Enter in it: it only gets the caret.
    if control.is_text_field() {
        control
            .focus()
            .context("the field does not take the focus")?;
        return Ok(Used::Click);
    }
    for (what, used) in [
        (Ask::Invoke, Used::Invoke),
        (Ask::Select, Used::Select),
        (Ask::Toggle, Used::Toggle),
    ] {
        input::check_step()?;
        if took(control.ask(what)) {
            return Ok(used);
        }
    }
    input::check_step()?;
    if let Some(collapsed) = control.is_collapsed() {
        let (what, used) = if collapsed {
            (Ask::Expand, Used::Expand)
        } else {
            (Ask::Collapse, Used::Collapse)
        };
        if took(control.ask(what)) {
            return Ok(used);
        }
    }
    input::check_step()?;
    if took(control.ask(Ask::DefaultAction)) {
        return Ok(Used::DefaultAction);
    }
    let (x, y) = control
        .rect()
        .context("the control has no place on the screen")?
        .center();
    click_at(window, x, y)?;
    Ok(Used::Click)
}

/// Puts `text` into an edit control, replacing what is there.
pub fn set_text(window: isize, control: &Control, element: &UiElement, text: &str) -> Result<Used> {
    if is_password(control) {
        bail!(NO_PASSWORDS);
    }
    may_type_in(window)?;
    let web = control.is_web();
    // In a web page or a web-view app the page's own editor never hears of a text put in
    // through the accessibility tree: the box shows it, but Send sends what the editor had (a
    // draft, or nothing). There the text is typed, as a person would.
    if control.is_numeric() && ambiguous_number(text) {
        bail!(Refused(format!(
            "\"{text}\" may be a thousand or one and a fraction: write the number without a \
             separator, or with its decimals"
        )));
    }
    if !web && control.is_writable() {
        input::check_step()?;
        if took(control.set_value(text)) {
            // The keyboard goes with it: Enter after it is for this field.
            let _ = control.focus();
            return Ok(Used::SetValue);
        }
    }
    // It cannot be written, or a web page: focus the control and type, after selecting what is
    // there.
    let line_break = typed_line_break(control, element, text)?;
    focus_to_type(window, control, web)?;
    typing_goes_to(window, control)?;
    // Every key from here, Ctrl+A and line breaks too, goes there or nowhere.
    let _focus = input::hold_focus()?;
    send(&[key(VK_CONTROL, false), key(Key(0x41), false)])?; // Ctrl+A
    send(&[key(Key(0x41), true), key(VK_CONTROL, true)])?;
    type_lines(text, line_break)?;
    Ok(Used::Typed)
}

/// Puts `text` at the end of what a text field holds, whatever that is, leaving it as it is.
pub fn add_text(window: isize, control: &Control, element: &UiElement, text: &str) -> Result<Used> {
    if is_password(control) {
        bail!(NO_PASSWORDS);
    }
    may_type_in(window)?;
    let web = control.is_web();
    // Native text boxes may take it with no keys and no formatting lost.
    input::check_step()?;
    if !web && control.append(text) {
        let _ = control.focus();
        return Ok(Used::Added);
    }
    // Another plain text box (not a document, which may be formatted) takes its whole text.
    if !web
        && element.kind == "edit"
        && control.is_writable()
        && let Some(now) = control.value()
        // Never put back a text that was cut: the rest would be lost.
        && control.holds_no_more_than(&now)
        && second_try(|| control.set_value(&format!("{now}{text}")))?
    {
        let _ = control.focus();
        return Ok(Used::SetValue);
    }
    let line_break = typed_line_break(control, element, text)?;
    focus_to_type(window, control, web)?;
    typing_goes_to(window, control)?;
    let _focus = input::hold_focus()?;
    press_named(TEXT_END)?;
    type_lines(text, line_break)?;
    Ok(Used::Typed)
}

/// Another way of doing what the first did not: only while the step may go on.
fn second_try(ask: impl FnOnce() -> Answer) -> Result<bool> {
    input::check_step()?;
    Ok(took(ask()))
}

/// Whether the click that gives a web field its caret was made. The user taking over is not a
/// click that failed: nothing else is tried then.
fn clicked_to_focus(click: Result<()>) -> Result<bool> {
    match click {
        Ok(()) => Ok(true),
        Err(e) if e.is::<input::TookOver>() => Err(e),
        Err(_) => Ok(false),
    }
}

/// Whether a number written with one separator and three digits after it could be read two ways
/// ("1,000", "1.000"), or with both separators.
fn ambiguous_number(text: &str) -> bool {
    let text = text.trim().trim_start_matches(['-', '+']);
    if text.contains(',') && text.contains('.') {
        return true;
    }
    text.split_once([',', '.']).is_some_and(|(whole, rest)| {
        (1..=3).contains(&whole.len())
            && !whole.starts_with('0')
            && whole.bytes().all(|b| b.is_ascii_digit())
            && rest.len() % 4 == 3
            && rest
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b',' || b == b'.')
    })
}

/// Why nothing is typed into a password field.
pub const NO_PASSWORDS: &str = "that is a password field; Wayfinder never types into one";

/// The key that goes to the end of a text.
pub const TEXT_END: &str = "ctrl+end";
/// The key that breaks a line without sending: chats send with Enter, and break with this.
pub const SOFT_BREAK: &str = "shift+enter";

/// How a line break is typed in a field, or `None` when it cannot be without sending or
/// submitting what is there: only a document, or a web field that says it takes several lines,
/// has them, and even there Enter alone may send.
fn line_break(web: bool, kind: &str, multiline: bool) -> Option<&'static str> {
    let takes_lines = if web { multiline } else { kind == "document" };
    takes_lines.then_some(SOFT_BREAK)
}

/// `line_break` for the control `text` is about to be typed into; an error when the text needs
/// one and the control takes none.
fn typed_line_break(
    control: &Control,
    element: &UiElement,
    text: &str,
) -> Result<Option<&'static str>> {
    let line_break = line_break(control.is_web(), element.kind, control.is_multiline());
    if line_break.is_none() && has_line_break(text) {
        return Err(one_line(element.kind, &element.name));
    }
    Ok(line_break)
}

/// Types a text into the field that has the keyboard, with `line_break` between its lines: a new
/// line typed as a character would be Enter, which sends the first line alone in a chat.
fn type_lines(text: &str, line_break: Option<&str>) -> Result<()> {
    for (i, line) in lines(text).enumerate() {
        if let Some(name) = line_break
            && i > 0
        {
            press_named(name)?;
        }
        type_text(line)?;
    }
    Ok(())
}

pub fn has_line_break(text: &str) -> bool {
    text.contains(['\n', '\r'])
}

/// The lines of a text, whichever way they are broken.
pub fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n').map(|l| l.trim_end_matches('\r'))
}

/// Why a text of several lines is not typed into a field.
pub fn one_line(kind: &str, name: &str) -> anyhow::Error {
    anyhow::Error::new(Refused(format!(
        "{kind} \"{name}\" may take one line only, and a new line there could send it: write the \
         text in one line"
    )))
}

/// Gives a field the keyboard, to type into it. A web page's field gets the caret from a click,
/// the way a person gives it (the click also makes its window the one in front); other fields
/// from UI Automation.
fn focus_to_type(window: isize, control: &Control, web: bool) -> Result<()> {
    let rect: Rect = control.rect().unwrap_or_default();
    let clicked = web && !rect.is_empty() && {
        let (x, y) = rect.center();
        clicked_to_focus(click_at(window, x, y))?
    };
    if !clicked {
        control
            .focus()
            .context("the field does not take the focus")?;
    }
    std::thread::sleep(FOCUS_SETTLE);
    // Keys go to the window with the keyboard focus, so that is what is checked.
    if !has_focus(window) {
        log::info!("before typing, another window is in front; bringing this one forward");
        bring_to_front(window);
        let _ = control.focus();
        std::thread::sleep(FOCUS_SETTLE);
    }
    if !has_focus(window) {
        bail!("the window has to be in front to type into it");
    }
    Ok(())
}

/// Whether `window` has the keyboard: it is the window in front, the X focus is in it, and no
/// launcher or menu has grabbed the keyboard.
pub fn has_focus(window: isize) -> bool {
    desktop::has_keyboard(window) && !input::keyboard_grabbed().unwrap_or(true)
}

/// Fails unless what is typed now goes into `control`: asked of the app after giving it the
/// keyboard, since a click or a focus may land elsewhere (another field, a password one).
fn typing_goes_to(window: isize, control: &Control) -> Result<()> {
    let focus =
        a11y::focused(window).context("the system does not say which field has the keyboard")?;
    if treated_as_password(focus.password) {
        bail!(NO_PASSWORDS);
    }
    let there = control.rect().unwrap_or_default();
    if !focus.editable || focus.terminal || !focus.rect.intersects(&there) {
        bail!(Refused(
            "the keyboard did not go to that field: nothing was typed".into()
        ));
    }
    Ok(())
}

/// How long a field takes to show the caret after a click or a focus.
pub const FOCUS_SETTLE: Duration = Duration::from_millis(150);

/// Whether the point shows `window`, or a menu or list its app opened over it.
pub fn covers(window: isize, x: i32, y: i32) -> bool {
    desktop::window_at(x, y) == Some(window) || desktop::popup_of(window, x, y)
}

/// A real left click at a screen point of `window`, only if the window is what is there.
pub fn click_at(window: isize, x: i32, y: i32) -> Result<()> {
    may_act_in(window)?;
    if !covers(window, x, y) {
        bail!("something covers that spot; bring the window to the front and ask again");
    }
    send(&[
        Input::Move { x, y },
        Input::Button { x, y, up: false },
        Input::Button { x, y, up: true },
    ])
}

/// Moves of a drag, after the press and before the release.
const DRAG_MOVES: i32 = 16;

/// A real drag with the left button from one screen point of `window` to another, only if the
/// window is what is at both. The button goes down, the pointer moves there in small steps (apps
/// start a drag only once it has moved a little), the button comes up, and the pointer goes back
/// where it was.
pub fn drag(window: isize, from: (i32, i32), to: (i32, i32)) -> Result<()> {
    may_act_in(window)?;
    if !covers(window, from.0, from.1) || !covers(window, to.0, to.1) {
        bail!("something covers that spot; bring the window to the front and ask again");
    }
    let before = input::pointer();
    let pause = |ms| std::thread::sleep(Duration::from_millis(ms));
    let release = Input::Button {
        x: to.0,
        y: to.1,
        up: true,
    };
    let user = input::activity();
    let cancelled = input::dragging();
    let result = (|| -> Result<()> {
        send(&[Input::Move {
            x: from.0,
            y: from.1,
        }])?;
        pause(40);
        send(&[Input::Button {
            x: from.0,
            y: from.1,
            up: false,
        }])?;
        pause(80);
        for i in 1..=DRAG_MOVES {
            let (x, y) = between(from, to, i, DRAG_MOVES);
            if input::activity() != user {
                return Err(input::TookOver.into());
            }
            input::check_step()?;
            send(&[Input::Move { x, y }])?;
            pause(16);
        }
        pause(120);
        send(&[release])
    })();
    if result.is_err() {
        // Never leave the button down, nor drop what was on its way.
        input::abort_drag();
    }
    drop(cancelled);
    if let Some((x, y)) = before {
        pause(60);
        // As input like the rest, so the watch that pauses a task on the user's own input knows
        // it for Wayfinder's.
        let _ = send(&[Input::Move { x, y }]);
    }
    result
}

/// The `i`th of `n` points on the way from `from` to `to`.
fn between(from: (i32, i32), to: (i32, i32), i: i32, n: i32) -> (i32, i32) {
    (
        from.0 + (to.0 - from.0) * i / n,
        from.1 + (to.1 - from.1) * i / n,
    )
}

/// What Wayfinder's input carries, for its own watches to know it: "WFND".
pub const OWN_INPUT: usize = 0x5746_4E44;

/// The keys "do it" may press, by the names the model uses.
pub fn key_named(name: &str) -> Option<Key> {
    Some(match name.trim().to_lowercase().as_str() {
        "enter" | "return" => VK_RETURN,
        "tab" => VK_TAB,
        "escape" | "esc" => VK_ESCAPE,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "pageup" | "page up" => VK_PRIOR,
        "pagedown" | "page down" => VK_NEXT,
        "home" => VK_HOME,
        "end" => VK_END,
        "space" => VK_SPACE,
        "backspace" => VK_BACK,
        "delete" | "del" | "supr" => VK_DELETE,
        "insert" => VK_INSERT,
        other => {
            // F1 to F12.
            let n: u16 = other.strip_prefix('f')?.parse().ok()?;
            if !(1..=12).contains(&n) {
                return None;
            }
            Key(0x70 + n - 1)
        }
    })
}

/// A key and the modifiers held while it is pressed: `ctrl+t`, `alt+left`, `F2`, `Enter`.
#[derive(Debug, Clone, PartialEq)]
pub struct Shortcut {
    pub modifiers: Vec<Key>,
    pub key: Key,
}

impl Shortcut {
    pub fn has(&self, modifier: Key) -> bool {
        self.modifiers.contains(&modifier)
    }

    /// Ctrl, Alt or Shift held, or a function key: something only a shortcut does.
    pub fn is_combination(&self) -> bool {
        !self.modifiers.is_empty()
    }
}

/// The key or shortcut named `name` ("Enter", "ctrl+t", "ctrl+shift+n", "alt+left", "F2") when
/// "do it" may press it. A letter or a digit needs Ctrl or Alt (alone it is typing, which "type"
/// does), and the Windows key is never pressed: Win+R alone would run any command.
pub fn shortcut(name: &str) -> Option<Shortcut> {
    let lower = name.trim().to_lowercase();
    let parts: Vec<&str> = lower.split('+').map(str::trim).collect();
    let (last, held) = parts.split_last()?;
    let mut modifiers = Vec::new();
    for m in held {
        let vk = match *m {
            "ctrl" | "control" | "ctl" => VK_CONTROL,
            "shift" => VK_SHIFT,
            "alt" => VK_MENU,
            _ => return None,
        };
        if !modifiers.contains(&vk) {
            modifiers.push(vk);
        }
    }
    let key = match key_named(last) {
        Some(vk) => vk,
        None => {
            let mut chars = last.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None)
                    if c.is_ascii_alphanumeric()
                        && (modifiers.contains(&VK_CONTROL) || modifiers.contains(&VK_MENU)) =>
                {
                    Key(c.to_ascii_uppercase() as u16)
                }
                _ => return None,
            }
        }
    };
    Some(Shortcut { modifiers, key })
}

/// Presses a shortcut: its modifiers down, the key, then the modifiers up in reverse.
pub fn press_shortcut(shortcut: &Shortcut) -> Result<()> {
    let mut inputs: Vec<Input> = shortcut.modifiers.iter().map(|m| key(*m, false)).collect();
    inputs.push(key(shortcut.key, false));
    inputs.push(key(shortcut.key, true));
    inputs.extend(shortcut.modifiers.iter().rev().map(|m| key(*m, true)));
    send(&inputs)
}

/// Presses a shortcut by its name, one of this module's own.
fn press_named(name: &str) -> Result<()> {
    press_shortcut(&shortcut(name).with_context(|| format!("no key is called {name}"))?)
}

pub fn press(vk: Key) -> Result<()> {
    send(&[key(vk, false), key(vk, true)])
}

fn key(vk: Key, up: bool) -> Input {
    Input::Key { key: vk.0, up }
}

/// Types text on the keyboard as a person would, into the field that has the keyboard focus:
/// with the guards `set_text` has for a field it is given, and only into a text field (a letter
/// pressed on a page or a list may do something: delete a mail, press a button).
pub fn type_keys(
    window: &crate::uia::ForegroundWindow,
    text: &str,
    blocked: &dyn Fn(&crate::uia::ForegroundWindow) -> bool,
) -> Result<()> {
    may_type(window)?;
    let asked = || crate::uia::focused_field(window, blocked);
    let focus = asked().or_else(|| {
        // Between one window and the next no focus is named for a moment.
        std::thread::sleep(FOCUS_SETTLE);
        asked()
    });
    may_type_keys(focus, text)?;
    let _focus = input::hold_focus()?;
    type_text(text)
}

/// What is known of where the keyboard focus is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Focus {
    /// `None` when the toolkit does not say: it counts as a password field.
    pub password: Option<bool>,
    pub editable: bool,
    pub terminal: bool,
}

/// Whether `text` may be typed where the keyboard focus is.
fn may_type_keys(focus: Option<Focus>, text: &str) -> Result<()> {
    if has_line_break(text) {
        bail!(Refused(
            "a new line in keys is Enter, which can send: press it as its own step".into()
        ));
    }
    let Some(focus) = focus else {
        bail!(Refused(
            "the system does not say which control has the keyboard: click the field first".into()
        ));
    };
    if treated_as_password(focus.password) {
        bail!(NO_PASSWORDS);
    }
    if focus.terminal {
        bail!(NO_TERMINALS);
    }
    if !focus.editable {
        bail!(Refused(
            "the keyboard is not in a text field: click the field first".into()
        ));
    }
    Ok(())
}

/// Whether a key or a shortcut may be pressed where the focus is (`None`: not told). Nothing
/// that writes goes into a password field, or where it cannot be told it is not one.
pub fn may_press(focus: Option<Focus>, shortcut: &Shortcut) -> Result<()> {
    if focus.is_some_and(|f| f.terminal) {
        bail!(NO_TERMINALS);
    }
    let moves = matches!(shortcut.key, VK_TAB | VK_ESCAPE);
    let writes = matches!(shortcut.key, VK_SPACE | VK_BACK | VK_DELETE)
        || (shortcut.has(VK_CONTROL) && (shortcut.key == Key(0x56) || shortcut.key == Key(0x58)))
        || (shortcut.has(VK_SHIFT) && shortcut.key == VK_INSERT);
    match focus.map(|f| f.password) {
        Some(Some(true)) if !moves => bail!(NO_PASSWORDS),
        Some(Some(false)) => Ok(()),
        _ if writes => bail!(NO_PASSWORDS),
        _ => Ok(()),
    }
}

/// Whether a text field is named as one for a password, whatever it says of itself.
pub fn names_a_password(kind: &str, name: &str) -> bool {
    let name = crate::apps::plain(name);
    let words: Vec<&str> = name.split_whitespace().collect();
    matches!(kind, "edit" | "document")
        && words.iter().enumerate().any(|(i, w)| match *w {
            "password" | "passcode" | "passphrase" | "contraseña" | "pin" => true,
            // Not "palabra clave", a keyword.
            "clave" => i == 0 || !matches!(words[i - 1], "palabra" | "palabras"),
            _ => false,
        })
}

/// Types text as Unicode characters, whatever the keyboard layout.
fn type_text(text: &str) -> Result<()> {
    send(&typed(text))
}

/// The key events that type a text.
fn typed(text: &str) -> Vec<Input> {
    text.encode_utf16()
        .flat_map(|unit| [false, true].map(|up| Input::Unit { unit, up }))
        .collect()
}

fn send(inputs: &[Input]) -> Result<()> {
    input::send(inputs)
}

#[cfg(test)]
mod step_tests {
    use super::*;

    #[test]
    fn a_takeover_stops_the_second_way_of_doing_a_thing() {
        let mut asked = false;
        let why = input::during_step(input::activity(), &|| true, || {
            second_try(|| {
                asked = true;
                Answer::Done
            })
        })
        .unwrap_err();
        assert!(why.is::<input::TookOver>() && !asked);
        assert!(second_try(|| Answer::Done).unwrap());
        assert!(clicked_to_focus(Err(input::TookOver.into())).is_err());
        assert!(!clicked_to_focus(Err(anyhow::anyhow!("covered"))).unwrap());
        assert!(clicked_to_focus(Ok(())).unwrap());
    }
}

#[cfg(test)]
mod number_tests {
    #[test]
    fn a_number_that_reads_two_ways_is_ambiguous() {
        for text in ["1,000", "1.000", "12,500", "1.234,5", "1,000,000", "-2,000"] {
            assert!(super::ambiguous_number(text), "{text}");
        }
        for text in [
            "1000",
            "1,5",
            "0,500",
            "3.14",
            "2,50",
            "1234.567",
            "hola, mundo",
        ] {
            assert!(!super::ambiguous_number(text), "{text}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_never_typed_into_a_password_field() {
        let field = |password, editable| {
            Some(Focus {
                password,
                editable,
                terminal: false,
            })
        };
        assert!(may_type_keys(field(Some(false), true), "12*8=").is_ok());
        let why = |focus, text| may_type_keys(focus, text).unwrap_err();
        for password in [Some(true), None] {
            assert_eq!(
                why(field(password, true), "hunter2").to_string(),
                NO_PASSWORDS
            );
        }
        // Told to the model, which can go another way: nothing was typed.
        for (focus, text) in [
            (None, "hello"),
            (field(Some(false), false), "e"),
            (field(Some(false), true), "hello\nthere"),
        ] {
            assert!(why(focus, text).downcast_ref::<Refused>().is_some());
        }
        let terminal = Some(Focus {
            password: Some(false),
            editable: true,
            terminal: true,
        });
        assert_eq!(why(terminal, "ls").to_string(), NO_TERMINALS);
        let press = |focus, key: &str| may_press(focus, &shortcut(key).unwrap()).is_ok();
        for key in ["space", "backspace", "ctrl+v", "enter"] {
            assert!(!press(field(Some(true), true), key), "{key}");
        }
        for key in ["space", "backspace", "ctrl+v", "delete"] {
            assert!(!press(None, key), "{key} where nobody knows");
        }
        assert!(press(None, "ctrl+t") && press(field(Some(true), true), "tab"));
        assert!(!press(terminal, "ctrl+t"));
    }

    #[test]
    fn a_password_field_is_known_by_its_name() {
        for name in [
            "Password",
            "Contraseña:",
            "Enter your PIN",
            "Clave de acceso",
        ] {
            assert!(names_a_password("edit", name), "{name}");
        }
        for name in ["Palabras clave", "Pinned note", "User name", ""] {
            assert!(!names_a_password("edit", name), "{name}");
        }
        assert!(!names_a_password("button", "Show password"));
    }

    #[test]
    fn a_line_break_is_typed_only_where_it_cannot_send() {
        assert_eq!(line_break(true, "edit", true), Some(SOFT_BREAK));
        assert_eq!(line_break(true, "edit", false), None);
        assert_eq!(line_break(false, "document", false), Some(SOFT_BREAK));
        assert_eq!(line_break(false, "edit", false), None);
        assert!(shortcut(SOFT_BREAK).is_some() && shortcut(TEXT_END).is_some());
        assert_eq!(
            lines("a\r\nb\n\nc").collect::<Vec<_>>(),
            ["a", "b", "", "c"]
        );
    }

    #[test]
    fn a_control_that_answers_late_is_not_used_again_in_another_way() {
        assert!(took(Answer::Done));
        assert!(took(Answer::TimedOut));
        assert!(!took(Answer::Failed)); // The next way is tried.
    }

    #[test]
    fn a_text_is_typed_as_presses_and_releases() {
        assert_eq!(typed("ñ1").len(), 4);
    }

    #[test]
    fn only_known_keys_can_be_pressed() {
        assert_eq!(key_named("Enter"), Some(VK_RETURN));
        assert_eq!(key_named(" page down "), Some(VK_NEXT));
        assert_eq!(key_named("Delete"), Some(VK_DELETE));
        assert_eq!(key_named("F4"), Some(Key(0x73)));
        assert_eq!(key_named("F13"), None);
        assert_eq!(key_named("q"), None);
    }

    #[test]
    fn shortcuts_are_read_and_the_windows_key_refused() {
        let t = shortcut("Ctrl+T").unwrap();
        assert_eq!(t.modifiers, [VK_CONTROL]);
        assert_eq!(t.key, Key(b'T' as u16));
        let n = shortcut(" ctrl + shift + n ").unwrap();
        assert_eq!(n.modifiers, [VK_CONTROL, VK_SHIFT]);
        assert_eq!(shortcut("alt+left").unwrap().key, VK_LEFT);
        assert_eq!(shortcut("enter").unwrap().modifiers, []);
        assert_eq!(shortcut("F2").unwrap().key, Key(0x71));
        assert!(shortcut("win+r").is_none());
        assert!(shortcut("t").is_none(), "a letter alone is typing");
        assert!(shortcut("shift+t").is_none(), "so is a capital letter");
        assert!(shortcut("ctrl+").is_none());
        assert!(shortcut("ctrl+tab").is_some());
    }
}
