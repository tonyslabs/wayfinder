//! `wayfinder-cli` run against an X server of the test's own (Xvfb and picom), with its own
//! settings and folders: the user's desktop and files are not touched.

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, InputFocus, PropMode, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Said on the terminal; in CI the test fails instead.
fn missing(program: &str) {
    assert!(
        std::env::var_os("CI").is_none(),
        "{program} is not installed, and CI must run this test"
    );
    eprintln!("{program} is not installed: not tested");
}

/// A command away from the user's display, D-Bus session and folders.
fn isolated(program: &str, display: &str, home: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env("DISPLAY", display)
        .env("HOME", home)
        .env("XDG_RUNTIME_DIR", home)
        .env("XDG_CONFIG_HOME", home)
        .env("XDG_DATA_HOME", home)
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("XAUTHORITY");
    command
}

fn finished(mut child: Running) -> bool {
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        if let Ok(Some(status)) = child.0.try_wait() {
            return status.success();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn snap_ask_and_hotkey_from_the_terminal() {
    let spawned = Command::new("Xvfb")
        .args(["-displayfd", "1", "-screen", "0", "800x600x24"])
        .args(["-nolisten", "tcp"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut server) = spawned else {
        return missing("Xvfb");
    };
    let out = server.stdout.take().unwrap();
    let _server = Running(server);
    let mut number = String::new();
    BufReader::new(out).read_line(&mut number).unwrap();
    let display = format!(":{}", number.trim());
    let home = std::env::temp_dir().join(format!("wayfinder-cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&home).unwrap();
    let spawned = isolated("picom", &display, &home)
        .args(["--config", "/dev/null", "--backend", "xrender"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(picom) = spawned else {
        return missing("picom");
    };
    let _picom = Running(picom);

    let (conn, screen) = x11rb::connect(Some(&display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let compositor = conn.intern_atom(false, b"_NET_WM_CM_S0").unwrap();
    let compositor = compositor.reply().unwrap().atom;
    let started = Instant::now();
    while conn
        .get_selection_owner(compositor)
        .unwrap()
        .reply()
        .unwrap()
        .owner
        == x11rb::NONE
    {
        assert!(started.elapsed() < Duration::from_secs(10), "no picom");
        std::thread::sleep(Duration::from_millis(50));
    }
    for (title, left, top) in [
        ("Public", 0, 0),
        ("Secret", 300, 0),
        ("Diary", 0, 200),
        ("KeePassXC", 300, 200),
    ] {
        let id = conn.generate_id().unwrap();
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            id,
            root,
            left,
            top,
            200,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().background_pixel(0x0033_6699),
        )
        .unwrap();
        conn.change_property8(
            PropMode::REPLACE,
            id,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )
        .unwrap();
        conn.map_window(id).unwrap();
    }
    conn.get_input_focus().unwrap().reply().unwrap();

    let config = home.join("config.toml");
    let settings = include_str!("../config.example.toml")
        .replace("blocked_windows = []", "blocked_windows = [\"Secret\"]")
        .replace("private = []", "private = [\"Diary\"]");
    assert!(settings.contains("Secret") && settings.contains("Diary"));
    std::fs::write(&config, settings).unwrap();
    let cli = |args: &[&str]| {
        let mut command = isolated(env!("CARGO_BIN_EXE_wayfinder-cli"), &display, &home);
        command.args(args).arg("--config").arg(&config);
        command
    };

    let file = home.join("public.png");
    let snap = |title: &str, file: &Path| {
        cli(&["snap", file.to_str().unwrap(), "--window", title])
            .output()
            .unwrap()
    };
    let taken = snap("Public", &file);
    assert!(taken.status.success(), "{taken:?}");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let first = std::fs::read(&file).unwrap();
    assert!(
        !snap("Public", &file).status.success(),
        "never written over"
    );
    assert_eq!(std::fs::read(&file).unwrap(), first);
    let secret = home.join("secret.png");
    let refused = snap("Secret", &secret);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("blocked_windows"));
    assert!(!secret.exists());

    // The key is made up: a request that got past the gate would fail, not answer. Diary is
    // listed private; the other two are blocked, one by the list and one as a password manager.
    for (window, said) in [
        ("Diary", "private"),
        ("Secret", "blocked"),
        ("KeePassXC", "blocked"),
    ] {
        let asked = cli(&["ask", "where is it", "--window", window, "--no-overlay"])
            .env("GEMINI_API_KEY", "test-key-0123456789abcdef")
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&asked.stdout);
        assert!(asked.status.success(), "{window}: {asked:?}");
        assert!(
            out.contains(&format!("the window is {said}")),
            "{window}: {out}"
        );
    }

    // A recording of something said: a tone between two silences.
    let wav = home.join("tone.wav");
    let samples: Vec<f32> = (0..16_000 * 6)
        .map(|i| {
            let said = (8_000..40_000).contains(&i);
            let tone = (i as f32 * 0.17).sin() * 0.4;
            if said { tone } else { 0.0 }
        })
        .collect();
    std::fs::write(&wav, wayfinder::audio::wav(&samples)).unwrap();
    let public = conn
        .query_tree(root)
        .unwrap()
        .reply()
        .unwrap()
        .children
        .into_iter()
        .find(|&w| {
            let name = conn.get_property(false, w, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 64);
            name.unwrap().reply().unwrap().value == b"Public"
        })
        .unwrap();
    let rename = |title: &str| {
        conn.change_property8(
            PropMode::REPLACE,
            public,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title.as_bytes(),
        )
        .unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
    };
    // The window goes to a blocked page while the user talks: what was said is not sent.
    let mut listening = cli(&["listen", "--window", "Public", "--no-overlay"])
        .env("GEMINI_API_KEY", "test-key-0123456789abcdef")
        .env("WAYFINDER_FAKE_MIC", &wav)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut log = BufReader::new(listening.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("as the microphone") {
        line.clear();
        assert!(log.read_line(&mut line).unwrap() > 0, "it never listened");
    }
    rename("Secret");
    let out = listening.wait_with_output().unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(said.contains("the window is blocked"), "{said}");
    rename("Public");

    // Esc cancels the request of `run` that is under way.
    let pressed = |keys: &str| {
        isolated("xdotool", &display, &home)
            .args(["key", keys])
            .status()
            .is_ok_and(|s| s.success())
    };
    conn.set_input_focus(InputFocus::PARENT, public, x11rb::CURRENT_TIME)
        .unwrap();
    conn.get_input_focus().unwrap().reply().unwrap();
    let mut running = cli(&["run", "--times", "1", "--no-overlay"])
        .env("GEMINI_API_KEY", "test-key-0123456789abcdef")
        .env("WAYFINDER_FAKE_MIC", &wav)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(running.stdout.take().unwrap());
    let mut log = BufReader::new(running.stderr.take().unwrap());
    let running = Running(running);
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert!(line.contains("holding"), "{line}");
    if pressed("ctrl+alt+space") {
        line.clear();
        while !line.contains("as the microphone") {
            line.clear();
            assert!(log.read_line(&mut line).unwrap() > 0, "it never listened");
        }
        assert!(pressed("Escape"));
        assert!(finished(running), "Esc ends the request");
        let mut rest = String::new();
        std::io::Read::read_to_string(&mut out, &mut rest).unwrap();
        assert!(rest.contains("Cancelled"), "{rest}");
    } else {
        missing("xdotool");
    }

    let mut hotkey = cli(&["hotkey", "Ctrl+Alt+Space", "--times", "1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(hotkey.stdout.take().unwrap());
    let hotkey = Running(hotkey);
    let mut line = String::new();
    said.read_line(&mut line).unwrap();
    assert!(line.contains("holding"), "{line}");
    let pressed = isolated("xdotool", &display, &home)
        .args(["key", "ctrl+alt+space"])
        .status();
    if pressed.is_ok_and(|s| s.success()) {
        assert!(finished(hotkey), "one press ends it");
    } else {
        missing("xdotool");
    }
    let _ = std::fs::remove_dir_all(&home);
}
