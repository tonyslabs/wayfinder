//! Acting, and the guards around it, on a desktop of the test's own: Xvfb with bspwm and picom,
//! its own D-Bus and accessibility buses, and apps of the test's own.
//!
//! The test runs itself again inside that desktop (`inside`), with an environment made from
//! nothing: the user's display, mouse, keyboard and session are never reached.

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use wayfinder::act;
use wayfinder::agent::{Confirmation, Gate};
use wayfinder::gate::{self, Signal, TaskGate};
use wayfinder::platform::input::{self, Input, KeyPress, Mouse, MouseKind};
use wayfinder::screen;
use wayfinder::uia::{self, ForegroundWindow, UiElement};
use wayfinder::voice::Flags;
#[path = "act/tasks.rs"]
mod tasks;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    ConnectionExt as _, CreateWindowAux, GrabMode, ModMask, WindowClass,
};

/// Set only inside the test's own desktop, to its display.
const INSIDE: &str = "WAYFINDER_TEST_DISPLAY";

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        // Asked first, so each ends what it started.
        // SAFETY: a signal to a child that has not been waited for.
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let since = Instant::now();
        while since.elapsed() < Duration::from_secs(3) {
            if matches!(self.0.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn missing(program: &str) {
    assert!(
        std::env::var_os("CI").is_none(),
        "{program} is not installed, and CI must run this test"
    );
    eprintln!("{program} is not installed: not tested");
}

fn installed(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(program).exists()))
}

/// A command with nothing of the user's session: only what is set here.
fn isolated(program: impl AsRef<std::ffi::OsStr>, home: &Path, display: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("LANG", "C.UTF-8")
        // Nothing that outlives the test and writes into its folder.
        .env("GIO_USE_VFS", "local")
        .env("GSETTINGS_BACKEND", "memory")
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("BSPWM_SOCKET", home.join("run/bspwm"))
        .env("DISPLAY", display)
        .stdin(Stdio::null());
    command
}

fn quiet(command: &mut Command) -> Running {
    Running(
        command
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("could not start"),
    )
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let since = Instant::now();
    while !ready() {
        assert!(since.elapsed() < Duration::from_secs(10), "no {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn acting_on_a_desktop_of_its_own() {
    for program in [
        "Xvfb",
        "bspwm",
        "bspc",
        "picom",
        "dbus-daemon",
        "python3",
        "xterm",
        "xdotool",
        "setxkbmap",
    ] {
        if !installed(program) {
            return missing(program);
        }
    }
    let home = std::env::temp_dir().join(format!("wayfinder-act-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    for folder in ["run", "config", "data/applications", "cache"] {
        std::fs::create_dir_all(home.join(folder)).unwrap();
    }
    std::fs::set_permissions(home.join("run"), std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut server = isolated("Xvfb", &home, "")
        .args(["-displayfd", "1", "-screen", "0", "1280x800x24"])
        .args(["-nolisten", "tcp"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let out = server.stdout.take().unwrap();
    let _server = Running(server);
    let mut number = String::new();
    BufReader::new(out).read_line(&mut number).unwrap();
    let display = format!(":{}", number.trim().parse::<u32>().unwrap());
    assert_ne!(Some(display.clone()), std::env::var("DISPLAY").ok());

    let mut bus = isolated("dbus-daemon", &home, &display)
        .args(["--session", "--nofork", "--print-address"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let out = bus.stdout.take().unwrap();
    let _bus = Running(bus);
    let mut address = String::new();
    BufReader::new(out).read_line(&mut address).unwrap();
    let address = address.trim().to_string();

    let rc = home.join("bspwmrc");
    std::fs::write(
        &rc,
        "#!/bin/sh\nbspc monitor -d I II\nbspc config focus_follows_pointer false\n",
    )
    .unwrap();
    std::fs::set_permissions(&rc, std::fs::Permissions::from_mode(0o755)).unwrap();
    let in_session = |program: &str| {
        let mut command = isolated(program, &home, &display);
        command.env("DBUS_SESSION_BUS_ADDRESS", &address);
        command
    };
    assert!(
        in_session("setxkbmap")
            .args(["-layout", "latam,us"])
            .status()
            .unwrap()
            .success()
    );
    let _wm = quiet(in_session("bspwm").arg("-c").arg(&rc));
    let _compositor = quiet(
        in_session("picom")
            .args(["--config", "/dev/null"])
            .args(["--backend", "xrender"]),
    );
    wait_for("window manager", || {
        in_session("bspc")
            .args(["query", "-M"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    });
    let state = home.join("state.json");
    let app = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/app.py");
    let _app = quiet(in_session("python3").arg(app).arg(&state));
    wait_for("test app", || state.exists());

    let status = in_session(std::env::current_exe().unwrap().to_str().unwrap())
        .args(["inside", "--exact", "--ignored", "--nocapture"])
        .env(INSIDE, &display)
        .env("WAYFINDER_TEST_HOME", &home)
        .status()
        .unwrap();
    assert!(status.success(), "the checks inside the desktop failed");
    // Ended before their folder goes, or they write it again.
    drop((_app, _compositor, _wm, _bus, _server));
    let _ = std::fs::remove_dir_all(&home);
}

// --- Inside the test's desktop --------------------------------------------------------------

struct Desktop {
    home: PathBuf,
    window: ForegroundWindow,
}

impl Desktop {
    fn state(&self, key: &str) -> serde_json::Value {
        std::thread::sleep(Duration::from_millis(250));
        let text = std::fs::read_to_string(self.home.join("state.json")).unwrap();
        serde_json::from_str::<serde_json::Value>(&text).unwrap()[key].clone()
    }

    fn element(&self, name: &str) -> UiElement {
        let snapshot = uia::snapshot(self.window.clone(), 80).unwrap();
        snapshot
            .elements
            .into_iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("no element {name}"))
    }

    fn fresh(&mut self) {
        self.window = screen::current(&self.window).unwrap();
    }
}

const NOTHING: fn(&ForegroundWindow) -> Option<String> = |_| None;

fn xdotool(args: &[&str]) {
    assert!(
        Command::new("xdotool")
            .args(args)
            .status()
            .is_ok_and(|s| s.success()),
        "xdotool {args:?}"
    );
    std::thread::sleep(Duration::from_millis(150));
}

fn window_titled(title: &str) -> Option<ForegroundWindow> {
    uia::shown_windows()
        .ok()?
        .into_iter()
        .map(|s| s.window)
        .find(|w| w.title == title)
}

static KEYS: Mutex<Vec<(u16, bool, bool, usize)>> = Mutex::new(Vec::new());
static CLICKS: Mutex<Vec<(MouseKind, bool, bool)>> = Mutex::new(Vec::new());
static SIGNALS: Mutex<Vec<Signal>> = Mutex::new(Vec::new());

fn on_key(press: KeyPress) -> bool {
    KEYS.lock()
        .unwrap()
        .push((press.key, press.down, press.injected, press.mark));
    gate::key_event(press);
    false
}

fn on_mouse(mouse: Mouse) {
    if mouse.kind != MouseKind::Move {
        CLICKS
            .lock()
            .unwrap()
            .push((mouse.kind, mouse.injected, mouse.own));
    }
}

fn signals() -> Vec<Signal> {
    std::thread::sleep(Duration::from_millis(250));
    std::mem::take(&mut *SIGNALS.lock().unwrap())
}

#[test]
#[ignore = "run by acting_on_a_desktop_of_its_own, inside its own desktop"]
fn inside() {
    let Ok(display) = std::env::var(INSIDE) else {
        return;
    };
    // Never anywhere else: everything below reaches whatever DISPLAY names.
    assert_eq!(std::env::var("DISPLAY").ok(), Some(display));
    let home = PathBuf::from(std::env::var("WAYFINDER_TEST_HOME").unwrap());
    wait_for("window", || window_titled("Wayfinder Test").is_some());
    let mut desktop = Desktop {
        home,
        window: window_titled("Wayfinder Test").unwrap(),
    };
    wait_for("controls", || {
        uia::snapshot(desktop.window.clone(), 80).is_ok_and(|s| s.elements.len() >= 4)
    });
    desktop.fresh();

    typing_and_clicking(&mut desktop);
    the_whole_value_of_the_focused_field_is_read(&mut desktop);
    empty_name(&mut desktop);
    passwords_are_never_written(&mut desktop);
    what_covers_or_grabs_stops_it(&mut desktop);
    watches_tell_who_sent_what();
    only_the_users_hand_confirms(&mut desktop);
    escape_is_kept_from_the_app_but_for_wayfinders_own(&mut desktop);
    typing_stops_when_someone_else_types(&mut desktop);
    terminals_get_nothing(&mut desktop);
    a_popup_of_the_app_does_not_cover_it(&mut desktop);
    a_long_text_is_added_to_once(&mut desktop);
    a_step_stops_when_it_is_paused_or_the_focus_moves(&mut desktop);
    the_users_hands_pause_a_scroll(&mut desktop);
    moving_the_mouse_is_forgiven_and_a_click_is_not();
    one_process_sends_at_a_time();
    a_left_handed_mouse_clicks_as_it_should(&mut desktop);
    a_kill_while_typing_leaves_the_keyboard_as_it_was(&mut desktop);
    keys_stay_where_the_step_put_them(&mut desktop);
    a_cancelled_drag_is_given_up_with_escape(&mut desktop);
    a_typed_hazlo_holds_the_hotkey(&desktop);
    the_users_screen_neither_pauses_nor_confirms(&mut desktop);
    a_window_on_another_desktop_is_listed_and_reached(&mut desktop);
    tasks::with_a_model_of_the_tests(&desktop);
    nothing_is_done_without_the_overlay(&desktop);
    apps_are_started_from_their_desktop_files(&desktop);
    the_resident_app_runs_once_and_quits(&desktop);
}

fn typing_and_clicking(d: &mut Desktop) {
    // Through the accessibility tree, without the mouse.
    let at = input::pointer();
    let name = d.element("Name");
    screen::revalidate(&d.window, Some(&name), &NOTHING).unwrap();
    act::find(d.window.hwnd, &d.element("Notes"))
        .unwrap()
        .focus()
        .unwrap();
    screen::use_element(&d.window, &name, Some("Ana")).unwrap();
    assert_eq!(d.state("name"), "Ana");
    // The keyboard goes with the text: Enter after it is for this field.
    let focused = uia::focused_element(&d.window, &|_| false).unwrap();
    assert_eq!(focused.name, "Name");
    screen::add_text(&d.window, &d.element("Name"), " María").unwrap();
    assert_eq!(d.state("name"), "Ana María");
    screen::use_element(&d.window, &d.element("Count"), None).unwrap();
    assert_eq!(d.state("count"), 1);
    assert_eq!(input::pointer(), at, "the pointer was left alone");

    // Keys, whatever the layout, its active group and Caps Lock.
    let text = "ñandú ¿€? @[]{}\\ Ab";
    for (group, caps) in [(0, false), (1, false), (0, true)] {
        set_group(group);
        if caps {
            xdotool(&["key", "Caps_Lock"]);
        }
        screen::use_element(&d.window, &d.element("Name"), Some("-")).unwrap();
        screen::use_element(&d.window, &d.element("Name"), None).unwrap();
        screen::press(
            &d.window,
            "ctrl+a",
            &act::shortcut("ctrl+a").unwrap(),
            &NOTHING,
        )
        .unwrap();
        screen::keys(&d.window, text, &NOTHING).unwrap();
        assert_eq!(d.state("name"), text, "group {group}, caps {caps}");
        if caps {
            xdotool(&["key", "Caps_Lock"]);
        }
    }
    set_group(0);
    // A text view, natively.
    screen::use_element(&d.window, &d.element("Notes"), Some("uno\ndos")).ok();
    assert_eq!(d.state("notes"), "uno\ndos");
}

/// Makes `group` of the layout (latam, us) the active one.
fn set_group(group: u8) {
    use x11rb::protocol::xkb::ConnectionExt as _;
    let (conn, _) = x11rb::connect(None).unwrap();
    conn.xkb_use_extension(1, 0).unwrap().reply().unwrap();
    conn.xkb_latch_lock_state(
        0x100u16,
        ModMask::default(),
        ModMask::default(),
        true,
        group.into(),
        ModMask::default(),
        false,
        0,
    )
    .unwrap()
    .check()
    .unwrap();
}

fn passwords_are_never_written(d: &mut Desktop) {
    let secret = d.element("Secret");
    let refused = screen::use_element(&d.window, &secret, Some("hunter2")).unwrap_err();
    assert_eq!(refused.to_string(), act::NO_PASSWORDS);
    assert!(screen::add_text(&d.window, &secret, "x").is_err());
    // With the caret in it, no key writes either.
    let control = act::find(d.window.hwnd, &secret).unwrap();
    control.focus().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let refused = screen::keys(&d.window, "hunter2", &NOTHING).unwrap_err();
    assert_eq!(refused.to_string(), act::NO_PASSWORDS);
    for key in ["space", "backspace", "ctrl+v", "enter"] {
        let shortcut = act::shortcut(key).unwrap();
        assert!(
            screen::press(&d.window, key, &shortcut, &NOTHING).is_err(),
            "{key}"
        );
    }
    assert_eq!(d.state("password"), "");
    // Nor into a window that is off limits by now.
    let blocked = |_: &ForegroundWindow| Some("blocked".to_string());
    let name = d.element("Name");
    let refused = screen::revalidate(&d.window, Some(&name), &blocked).unwrap_err();
    assert!(refused.is::<screen::OffLimits>());
}

fn what_covers_or_grabs_stops_it(d: &mut Desktop) {
    let count = d.element("Count");
    let before = d.state("count");
    let (conn, screen_number) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen_number].root;

    let cover = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        cover,
        root,
        0,
        0,
        1280,
        800,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0),
    )
    .unwrap();
    conn.map_window(cover).unwrap().check().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let refused = screen::revalidate(&d.window, Some(&count), &NOTHING).unwrap_err();
    assert!(refused.to_string().contains("covers"), "{refused:#}");
    let (x, y) = count.rect.center();
    assert!(act::click_at(d.window.hwnd, x, y).is_err());
    conn.destroy_window(cover).unwrap().check().unwrap();
    std::thread::sleep(Duration::from_millis(200));

    // A launcher grabs the keyboard without becoming the window in front.
    screen::use_element(&d.window, &d.element("Name"), None).unwrap();
    let before_text = d.state("name");
    let grab = conn
        .grab_keyboard(
            false,
            root,
            x11rb::CURRENT_TIME,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
        )
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(u8::from(grab.status), 0);
    assert!(screen::keys(&d.window, "x", &NOTHING).is_err());
    assert!(
        input::send(&[Input::Key {
            key: 0x09,
            up: false
        }])
        .is_err()
    );
    conn.ungrab_keyboard(x11rb::CURRENT_TIME)
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(d.state("name"), before_text);
    assert_eq!(d.state("count"), before);
    // The Super key is never sent.
    assert!(
        input::send(&[Input::Key {
            key: 0x5b,
            up: false
        }])
        .is_err()
    );
    // A window that changed since it was read is read again.
    let stale = ForegroundWindow {
        title: "Another page".into(),
        ..d.window.clone()
    };
    let why = screen::revalidate(&stale, Some(&count), &NOTHING).unwrap_err();
    assert!(why.is::<act::Gone>());
}

fn watches_tell_who_sent_what() {
    let keys = input::watch_keyboard(on_key).unwrap();
    let mouse = input::watch_mouse(on_mouse).unwrap();
    assert!(keys.alive() && mouse.alive());
    std::thread::sleep(Duration::from_millis(200));
    KEYS.lock().unwrap().clear();
    CLICKS.lock().unwrap().clear();

    // Another program's input (XTEST) is a program's, never the user's.
    xdotool(&["key", "a"]);
    xdotool(&["click", "3"]);
    let seen = std::mem::take(&mut *KEYS.lock().unwrap());
    assert!(!seen.is_empty());
    assert!(
        seen.iter()
            .all(|&(_, _, injected, mark)| injected && mark == 0),
        "{seen:?}"
    );
    let clicks = std::mem::take(&mut *CLICKS.lock().unwrap());
    assert_eq!(clicks, [(MouseKind::OtherDown, true, false)]);

    // Wayfinder's own is told as its own.
    input::send(&[
        Input::Key {
            key: 0x27,
            up: false,
        },
        Input::Key {
            key: 0x27,
            up: true,
        },
    ])
    .unwrap();
    std::thread::sleep(Duration::from_millis(250));
    let seen = std::mem::take(&mut *KEYS.lock().unwrap());
    assert_eq!(
        seen,
        [
            (0x27, true, true, act::OWN_INPUT),
            (0x27, false, true, act::OWN_INPUT)
        ]
    );
}

fn only_the_users_hand_confirms(d: &mut Desktop) {
    gate::listen(|signal| SIGNALS.lock().unwrap().push(signal));
    let task = TaskGate { on_key };
    assert!(task.watch(true) && task.alive());
    signals();

    // Wayfinder's own input does not pause its task; another program's key or click does.
    screen::use_element(&d.window, &d.element("Name"), None).unwrap();
    screen::keys(&d.window, "z", &NOTHING).unwrap();
    assert_eq!(signals(), []);
    xdotool(&["key", "a"]);
    assert_eq!(signals(), [Signal::Pause]);
    assert!(task.watch(true));
    xdotool(&["mousemove", "5", "5", "click", "1"]);
    assert_eq!(signals(), [Signal::Pause]);

    // A risky step: neither a program's click on the control nor its Enter confirms it.
    assert!(task.watch(true));
    let delete = d.element("Delete");
    let (x, y) = delete.rect.center();
    for key in [None, Some(0x0d)] {
        let flags = Flags::default();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(700));
                match key {
                    None => xdotool(&["mousemove", &x.to_string(), &y.to_string(), "click", "1"]),
                    Some(_) => xdotool(&["key", "Return"]),
                }
                std::thread::sleep(Duration::from_millis(700));
                flags.cancel.store(true, Ordering::Relaxed);
            });
            let rect = key.is_none().then_some(delete.rect);
            assert_eq!(task.confirm(&flags, rect, key), Confirmation::No);
        });
        assert!(
            !signals().contains(&Signal::Confirm(true)),
            "a program confirmed"
        );
    }
    assert!(task.watch(false));
}

/// While the user deals with a banner or a sign-in, their hands are only timed.
fn the_users_screen_neither_pauses_nor_confirms(_: &mut Desktop) {
    let task = TaskGate { on_key };
    assert!(task.watch(true));
    signals();
    task.hand_over(true);
    assert_eq!(task.still_for(), None);
    xdotool(&["key", "a"]);
    xdotool(&["mousemove", "5", "5", "click", "1"]);
    assert_eq!(signals(), []);
    assert!(task.still_for().is_some_and(|s| s < Duration::from_secs(2)));
    // Then it is taken over as ever.
    task.hand_over(false);
    xdotool(&["key", "a"]);
    assert_eq!(signals(), [Signal::Pause]);
    assert!(task.watch(false));
}

fn a_window_on_another_desktop_is_listed_and_reached(d: &mut Desktop) {
    let bspc = |args: &[&str]| {
        assert!(
            Command::new("bspc")
                .args(args)
                .status()
                .is_ok_and(|s| s.success()),
            "bspc {args:?}"
        );
        std::thread::sleep(Duration::from_millis(500));
    };
    let id = format!("{:#x}", d.window.hwnd);
    bspc(&["node", &id, "-d", "II"]);
    bspc(&["desktop", "-f", "I"]);
    let shown = |hwnd| uia::open_windows(64).iter().any(|w| w.hwnd == hwnd);
    assert!(!shown(d.window.hwnd));
    let listed = uia::switchable_windows(64);
    assert!(listed.iter().any(|w| w.hwnd == d.window.hwnd), "{listed:?}");
    assert!(act::bring_to_front(d.window.hwnd));
    wait_for("the window", || shown(d.window.hwnd));
    // An empty desktop has a stand-in for a front window, in which nothing is done.
    bspc(&["desktop", "-f", "II"]);
    bspc(&["node", &id, "-d", "I"]);
    let front = uia::front_or_desktop().unwrap();
    assert!(front.is_desktop(), "{front:?}");
    assert!(act::may_act(&front).is_err());
    assert!(screen::current(&front).is_some());
    bspc(&["desktop", "-f", "I"]);
    d.fresh();
}

fn escape_is_kept_from_the_app_but_for_wayfinders_own(d: &mut Desktop) {
    screen::use_element(&d.window, &d.element("Name"), None).unwrap();
    let before = d.state("escapes").as_i64().unwrap();
    assert!(gate::watch_keys(true, on_key));
    std::thread::sleep(Duration::from_millis(200));
    xdotool(&["key", "Escape"]);
    assert_eq!(d.state("escapes"), before, "Esc went to the app");
    screen::press(
        &d.window,
        "escape",
        &act::shortcut("escape").unwrap(),
        &NOTHING,
    )
    .unwrap();
    assert_eq!(d.state("escapes"), before + 1);
    xdotool(&["key", "Escape"]);
    assert_eq!(d.state("escapes"), before + 1, "grabbed again");
    gate::watch_keys(false, on_key);
    xdotool(&["key", "Escape"]);
    assert_eq!(d.state("escapes"), before + 2, "the app's again");
}

fn typing_stops_when_someone_else_types(d: &mut Desktop) {
    screen::use_element(&d.window, &d.element("Name"), Some("")).unwrap();
    screen::use_element(&d.window, &d.element("Name"), None).unwrap();
    assert!(gate::watch_keys(true, on_key));
    std::thread::sleep(Duration::from_millis(200));
    let long = "palabra ".repeat(60);
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(600));
            xdotool(&["key", "Shift_L"]);
        });
        let stopped = screen::keys(&d.window, &long, &NOTHING).unwrap_err();
        assert_eq!(stopped.to_string(), input::TOOK_OVER);
    });
    gate::watch_keys(false, on_key);
    let typed = d.state("name").as_str().unwrap().len();
    assert!(typed < long.len(), "{typed}");
}

fn terminals_get_nothing(d: &mut Desktop) {
    let marker = d.home.join("typed-in-terminal");
    let _terminal = quiet(
        Command::new("xterm")
            .args(["-T", "Terminal of the test", "-e", "sh", "-c"])
            .arg(format!("read line; echo \"$line\" > {}", marker.display())),
    );
    wait_for("terminal", || {
        window_titled("Terminal of the test").is_some()
    });
    std::thread::sleep(Duration::from_millis(500));
    let terminal = window_titled("Terminal of the test").unwrap();
    assert!(act::bring_to_front(terminal.hwnd));
    assert!(act::has_focus(terminal.hwnd));
    let refused = screen::keys(&terminal, "rm -rf x", &NOTHING).unwrap_err();
    assert_eq!(refused.to_string(), act::NO_TERMINALS);
    for key in ["enter", "ctrl+j", "ctrl+c"] {
        let shortcut = act::shortcut(key).unwrap();
        assert!(screen::press(&terminal, key, &shortcut, &NOTHING).is_err());
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(!marker.exists());
    // Nor a click, nor a scroll.
    let (x, y) = terminal.rect.center();
    let refused = act::click_at(terminal.hwnd, x, y).unwrap_err();
    assert_eq!(refused.to_string(), act::NO_TERMINALS);
    assert!(screen::scroll(&terminal, None, true).is_err());
    // Keys never go to the window in front: theirs is brought to it first.
    d.fresh();
    act::find(d.window.hwnd, &d.element("Name"))
        .unwrap()
        .focus()
        .unwrap();
    assert!(act::bring_to_front(terminal.hwnd));
    screen::press(
        &d.window,
        "ctrl+a",
        &act::shortcut("ctrl+a").unwrap(),
        &NOTHING,
    )
    .unwrap();
    assert_eq!(uia::foreground_window().unwrap().hwnd, d.window.hwnd);
    assert!(act::bring_to_front(terminal.hwnd));
    screen::keys(&d.window, "front", &NOTHING).unwrap();
    assert_eq!(d.state("name"), "front");
    assert!(!marker.exists());
}

fn apps_are_started_from_their_desktop_files(d: &Desktop) {
    let marker = d.home.join("started");
    std::fs::write(
        d.home.join("data/applications/marker.desktop"),
        format!(
            "[Desktop Entry]\nType=Application\nName=Marker Maker\nExec=touch \"{}\" %U\n",
            marker.display()
        ),
    )
    .unwrap();
    let app = wayfinder::apps::find("marker maker").unwrap().unwrap();
    assert_eq!(app.name, "Marker Maker");
    app.start().unwrap();
    wait_for("app started", || marker.exists());
}

/// No tray and no request: nothing here opens the microphone or calls the model.
fn the_resident_app_runs_once_and_quits(d: &Desktop) {
    let program = env!("CARGO_BIN_EXE_wayfinder");
    let mut app = quiet(&mut Command::new(program));
    let log = d.home.join("data/wayfinder/logs/wayfinder.log");
    let logged = |what: &str| std::fs::read_to_string(&log).is_ok_and(|t| t.contains(what));
    wait_for("hotkey", || logged("ready: "));
    // Started again: it says so and leaves the first one be.
    assert!(Command::new(program).status().unwrap().success());
    assert!(logged("already runs"));
    assert!(matches!(app.0.try_wait(), Ok(None)));
    assert!(
        Command::new(program)
            .arg("--quit")
            .status()
            .unwrap()
            .success()
    );
    wait_for("the app to quit", || {
        matches!(app.0.try_wait(), Ok(Some(_)))
    });
}

fn a_popup_of_the_app_does_not_cover_it(d: &mut Desktop) {
    d.fresh();
    let before = d.state("popup").as_i64().unwrap();
    screen::use_element(&d.window, &d.element("Menu"), None).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let item = d.element("Popup item");
    let (x, y) = item.rect.center();
    assert_ne!(
        uia::window_at(x, y),
        Some(d.window.hwnd),
        "a popup of its own"
    );
    screen::revalidate(&d.window, Some(&item), &NOTHING).unwrap();
    screen::use_element(&d.window, &item, None).unwrap();
    assert_eq!(d.state("popup"), before + 1);
}

fn a_long_text_is_added_to_once(d: &mut Desktop) {
    d.fresh();
    let long = "a".repeat(25_000);
    let notes = d.element("Notes");
    let control = act::find(d.window.hwnd, &notes).unwrap();
    act::set_text(d.window.hwnd, &control, &notes, &long).unwrap();
    assert_eq!(d.state("notes").as_str().unwrap().len(), 25_000);
    screen::add_text(&d.window, &d.element("Notes"), "!FIN").unwrap();
    let now = d.state("notes").as_str().unwrap().to_string();
    assert_eq!(now.len(), 25_004, "cut or written twice");
    assert_eq!(now, format!("{long}!FIN"));
    screen::use_element(&d.window, &d.element("Notes"), Some("")).ok();
}

/// Focuses the field, empties it, and returns it ready for keys.
fn empty_name(d: &mut Desktop) {
    d.fresh();
    screen::use_element(&d.window, &d.element("Name"), Some("")).unwrap();
}

fn a_step_stops_when_it_is_paused_or_the_focus_moves(d: &mut Desktop) {
    let long = "palabra ".repeat(60);
    // Paused or cancelled: not one more character, nor a control used.
    empty_name(d);
    let since = Instant::now();
    let stopped = || since.elapsed() > Duration::from_millis(600);
    let why = input::during_step(input::activity(), &stopped, || {
        screen::keys(&d.window, &long, &NOTHING)
    })
    .unwrap_err();
    assert!(why.is::<input::TookOver>(), "{why:#}");
    assert!(d.state("name").as_str().unwrap().len() < long.len());
    let count = d.state("count");
    let button = d.element("Count");
    let why = input::during_step(input::activity(), &|| true, || {
        screen::use_element(&d.window, &button, None)
    })
    .unwrap_err();
    assert!(why.is::<input::TookOver>(), "{why:#}");
    assert_eq!(d.state("count"), count);

    // The X focus goes elsewhere in the middle of a text.
    empty_name(d);
    let (conn, screen_number) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen_number].root;
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(700));
            conn.set_input_focus(
                x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
                root,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .check()
            .unwrap();
        });
        assert!(screen::keys(&d.window, &long, &NOTHING).is_err());
    });
    assert!(d.state("name").as_str().unwrap().len() < long.len());
    act::bring_to_front(d.window.hwnd);
}

fn the_users_hands_pause_a_scroll(d: &mut Desktop) {
    empty_name(d);
    xdotool(&["keydown", "Shift_L"]);
    let scrolled = screen::scroll(&d.window, None, true);
    xdotool(&["keyup", "Shift_L"]);
    let why = scrolled.unwrap_err();
    assert!(why.is::<input::TookOver>(), "{why:#}");
}

/// A movement sent by a program that is not Wayfinder.
fn another_program_moves(x: i16, y: i16) {
    use x11rb::protocol::xtest::ConnectionExt as _;
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let kind = x11rb::protocol::xproto::MOTION_NOTIFY_EVENT;
    conn.xtest_fake_input(kind, 0, 0, root, x, y, 0)
        .unwrap()
        .check()
        .unwrap();
}

fn moving_the_mouse_is_forgiven_and_a_click_is_not() {
    let task = TaskGate { on_key };
    for (input, stays) in [
        (vec!["mousemove", "900", "600"], false),
        (vec!["click", "3"], true),
    ] {
        xdotool(&["mousemove", "5", "5"]);
        assert!(task.watch(true));
        signals();
        // `xdotool mousemove` warps the pointer, which is no input: XTEST moves are.
        match input[0] {
            "mousemove" => another_program_moves(900, 600),
            _ => xdotool(&input),
        }
        assert_eq!(signals(), [Signal::Pause], "{input:?}");
        let flags = Flags::default();
        flags.paused.store(true, Ordering::Relaxed);
        task.forgive_moves(&flags);
        assert_eq!(flags.paused.load(Ordering::Relaxed), stays, "{input:?}");
    }
    xdotool(&["key", "Escape"]);
    task.watch(false);
    gate::watch_keys(false, on_key);
}

fn one_process_sends_at_a_time() {
    let turn = wayfinder::platform::shell::send_lock().unwrap().unwrap();
    let tap = [
        Input::Key {
            key: 0x27,
            up: false,
        },
        Input::Key {
            key: 0x27,
            up: true,
        },
    ];
    std::thread::scope(|s| {
        let sending = s.spawn(|| input::send(&tap));
        std::thread::sleep(Duration::from_millis(400));
        assert!(!sending.is_finished(), "sent while another had the turn");
        drop(turn);
        sending.join().unwrap().unwrap();
    });
}

fn a_left_handed_mouse_clicks_as_it_should(d: &mut Desktop) {
    d.fresh();
    let (conn, _) = x11rb::connect(None).unwrap();
    let was = conn.get_pointer_mapping().unwrap().reply().unwrap().map;
    let mut left_handed = was.clone();
    left_handed.swap(0, 2);
    conn.set_pointer_mapping(&left_handed)
        .unwrap()
        .reply()
        .unwrap();
    let before = d.state("count").as_i64().unwrap();
    let (x, y) = d.element("Count").rect.center();
    let clicked = act::click_at(d.window.hwnd, x, y);
    let dragged = act::drag(d.window.hwnd, (x, y), (x + 3, y));
    conn.set_pointer_mapping(&was).unwrap().reply().unwrap();
    clicked.unwrap();
    dragged.unwrap();
    assert!(d.state("count").as_i64().unwrap() > before);
}

/// The keyboard map, the keys down and whether Caps Lock is on.
fn keyboard() -> (Vec<u32>, [u8; 32], bool) {
    let (conn, screen) = x11rb::connect(None).unwrap();
    let setup = conn.setup();
    let (first, last) = (setup.min_keycode, setup.max_keycode);
    let root = setup.roots[screen].root;
    let map = conn
        .get_keyboard_mapping(first, last - first + 1)
        .unwrap()
        .reply()
        .unwrap()
        .keysyms;
    let keys = conn.query_keymap().unwrap().reply().unwrap().keys;
    let mask = conn.query_pointer(root).unwrap().reply().unwrap().mask;
    let caps = u16::from(mask) & u16::from(ModMask::LOCK) != 0;
    (map, keys, caps)
}

/// The child that is killed: it types for a long while.
#[test]
#[ignore = "run by a_kill_while_typing_leaves_the_keyboard_as_it_was"]
fn typer() {
    if std::env::var(INSIDE).ok() != std::env::var("DISPLAY").ok() {
        return;
    }
    input::quit_on_signals();
    let text: Vec<Input> = "ñandú€ "
        .repeat(400)
        .encode_utf16()
        .flat_map(|unit| [false, true].map(|up| Input::Unit { unit, up }))
        .collect();
    let _ = input::send(&text);
    // As a program that goes on would: the watch of the signals is what ends it.
    std::thread::sleep(Duration::from_secs(10));
}

fn a_kill_while_typing_leaves_the_keyboard_as_it_was(d: &mut Desktop) {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        empty_name(d);
        xdotool(&["key", "Caps_Lock"]);
        let before = keyboard();
        assert!(before.2);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["typer", "--exact", "--ignored"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        wait_for("typing", || {
            d.state("name").as_str().is_some_and(|t| t.len() > 20)
        });
        // SAFETY: a signal to a child that has not been waited for.
        unsafe { libc::kill(child.id() as i32, signal) };
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(128 + signal));
        assert!(d.state("name").as_str().unwrap().len() < 2800);
        assert!(keyboard() == before, "the keyboard was left changed");
        xdotool(&["key", "Caps_Lock"]);
    }
}

/// A task asked from the terminal without drawings on screen: it says so before any call to the
/// model (the key here is no key).
fn nothing_is_done_without_the_overlay(d: &Desktop) {
    let config = d.home.join("config.toml");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.toml"),
        &config,
    )
    .unwrap();
    let count = d.state("count");
    let out = Command::new(env!("CARGO_BIN_EXE_wayfinder-cli"))
        .args([
            "do",
            "press Count",
            "--window",
            "Wayfinder Test",
            "--no-overlay",
        ])
        .arg("--config")
        .arg(&config)
        .env("GEMINI_API_KEY", "not-a-key")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(
        said.contains("compositor"),
        "{said}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(d.state("count"), count);
}

/// CI has all that the test above needs.
#[test]
fn ci_installs_what_these_tests_run() {
    let ci = include_str!("../.github/workflows/ci.yml");
    for package in [
        "libasound2-dev",
        "xvfb",
        "picom",
        "xdotool",
        "bspwm",
        "dbus",
        "at-spi2-core",
        "python3-gi",
        "gir1.2-gtk-3.0",
        "xterm",
        "x11-xkb-utils",
    ] {
        assert!(
            ci.split_whitespace().any(|word| word == package),
            "ci.yml does not install {package}"
        );
    }
}

fn the_whole_value_of_the_focused_field_is_read(d: &mut Desktop) {
    d.fresh();
    screen::use_element(&d.window, &d.element("Name"), Some("https://evil")).unwrap();
    screen::add_text(&d.window, &d.element("Name"), ".example/x").unwrap();
    act::find(d.window.hwnd, &d.element("Name"))
        .unwrap()
        .focus()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let value = uia::focused_value(&d.window, &|_| false);
    assert_eq!(value.as_deref(), Some("https://evil.example/x"));
    let secret = d.element("Secret");
    act::find(d.window.hwnd, &secret).unwrap().focus().unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(uia::focused_value(&d.window, &|_| false), None);
}

fn keys_stay_where_the_step_put_them(d: &mut Desktop) {
    empty_name(d);
    act::bring_to_front(d.window.hwnd);
    let (conn, _) = x11rb::connect(None).unwrap();
    let focus = || conn.get_input_focus().unwrap().reply().unwrap().focus;
    let held = input::hold_focus().unwrap();
    let before = focus();
    // Nowhere: the keyboard is no longer where the step found it.
    conn.set_input_focus(
        x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
        x11rb::NONE,
        x11rb::CURRENT_TIME,
    )
    .unwrap()
    .check()
    .unwrap();
    assert_ne!(focus(), before);
    let line_break = [
        Input::Key {
            key: 0x0d,
            up: false,
        },
        Input::Key {
            key: 0x0d,
            up: true,
        },
    ];
    assert!(input::send(&line_break).is_err());
    let text = [
        Input::Unit {
            unit: u16::from(b'x'),
            up: false,
        },
        Input::Unit {
            unit: u16::from(b'x'),
            up: true,
        },
    ];
    assert!(input::send(&text).is_err());
    drop(held);
    // Given back by hand: the window manager still counts the window as the one in front.
    conn.set_input_focus(
        x11rb::protocol::xproto::InputFocus::POINTER_ROOT,
        before,
        x11rb::CURRENT_TIME,
    )
    .unwrap()
    .check()
    .unwrap();
    assert_eq!(d.state("name"), "");
}

/// Escapes the app saw, and whether the left button is down.
fn escapes_and_button(d: &Desktop) -> (i64, bool) {
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let mask = conn.query_pointer(root).unwrap().reply().unwrap().mask;
    let down = u16::from(mask) & u16::from(x11rb::protocol::xproto::KeyButMask::BUTTON1) != 0;
    (d.state("escapes").as_i64().unwrap(), down)
}

fn a_cancelled_drag_is_given_up_with_escape(d: &mut Desktop) {
    empty_name(d);
    let (x, y) = d.element("Notes").rect.center();
    let before = escapes_and_button(d).0;
    let since = Instant::now();
    let stopped = || since.elapsed() > Duration::from_millis(250);
    let why = input::during_step(input::activity(), &stopped, || {
        act::drag(d.window.hwnd, (x, y), (x + 60, y))
    })
    .unwrap_err();
    assert!(why.is::<input::TookOver>(), "{why:#}");
    wait_for("Escape and the button up", || {
        escapes_and_button(d) == (before + 1, false)
    });

    // And when the process is told to end in the middle of one.
    d.fresh();
    let at = d.element("Notes").rect.center();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["dragger", "--exact", "--ignored"])
        .env("WAYFINDER_TEST_AT", format!("{},{}", at.0, at.1))
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("the button down", || escapes_and_button(d).1);
    // SAFETY: a signal to a child that has not been waited for.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    child.wait().unwrap();
    std::thread::sleep(Duration::from_secs(1));
    wait_for("Escape and the button up", || {
        escapes_and_button(d) == (before + 2, false)
    });
}

/// The child that is killed: it holds a drag.
#[test]
#[ignore = "run by a_cancelled_drag_is_given_up_with_escape"]
fn dragger() {
    if std::env::var(INSIDE).ok() != std::env::var("DISPLAY").ok() {
        return;
    }
    input::quit_on_signals();
    let at = std::env::var("WAYFINDER_TEST_AT").unwrap();
    let (x, y) = at.split_once(',').unwrap();
    let (x, y) = (x.parse().unwrap(), y.parse().unwrap());
    let _drag = input::dragging();
    input::send(&[Input::Button { x, y, up: false }]).unwrap();
    std::thread::sleep(Duration::from_secs(10));
}

/// `ask "hazlo …"` takes the hotkey as `do` does. Without the overlay it ends before any call.
fn a_typed_hazlo_holds_the_hotkey(d: &Desktop) {
    let config = d.home.join("hazlo.toml");
    std::fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.toml"),
        &config,
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_wayfinder-cli"))
        .args(["ask", "hazlo press Count", "--window", "Wayfinder Test"])
        .args(["--no-overlay", "--config"])
        .arg(config)
        .env("GEMINI_API_KEY", "not-a-key")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(log.contains("pauses the task and goes on"), "{log}");
}
