//! Whole tasks on the test's desktop, with a model of the tests' own that answers on this
//! computer: what happens after a "no", while the user deals with a notice, and on a pause.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wayfinder::agent::{self, Confirmation, Ending, Gate, Task};
use wayfinder::brain::{Brain, Language};
use wayfinder::gate::{self, TaskGate};
use wayfinder::overlay::{self, Overlay};
use wayfinder::strings::{self, Strings};
use wayfinder::uia::{self, ForegroundWindow, Rect};
use wayfinder::voice::Flags;
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

use super::{Desktop, Running, on_key, quiet, wait_for, xdotool};

/// The questions the model got.
type Asked = Arc<Mutex<Vec<String>>>;

/// Answers each question with the next of `answers`, the last one again and again.
fn model(answers: Vec<String>) -> (String, Asked) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let asked = Asked::default();
    let kept = asked.clone();
    std::thread::spawn(move || {
        for (n, stream) in listener.incoming().flatten().enumerate() {
            let mut reader = BufReader::new(&stream);
            let (mut line, mut length) = (String::new(), 0);
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                let lower = line.to_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                line.clear();
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            kept.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&body).into_owned());
            let text = &answers[n.min(answers.len() - 1)];
            let answer = serde_json::json!({ "candidates": [{
                "content": { "parts": [{ "text": text }] }, "finishReason": "STOP" }] })
            .to_string();
            let _ = write!(
                &stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    (url, asked)
}

fn step(action: &str, name: &str, text: &str) -> String {
    serde_json::json!({
        "reply": "r", "action": action, "name": name, "text": text, "then": []
    })
    .to_string()
}

fn click_named(name: &str) {
    let element = uia::snapshot(banner_window().unwrap(), 80)
        .unwrap()
        .elements
        .into_iter()
        .find(|e| e.name == name)
        .unwrap();
    let (x, y) = element.rect.center();
    xdotool(&["mousemove", &x.to_string(), &y.to_string(), "click", "1"]);
}

fn banner_window() -> Option<ForegroundWindow> {
    uia::shown_windows()
        .ok()?
        .into_iter()
        .map(|s| s.window)
        .find(|w| w.title.starts_with("Cookies Test"))
}

fn bspc(args: &[&str]) {
    assert!(
        Command::new("bspc")
            .args(args)
            .status()
            .is_ok_and(|s| s.success()),
        "bspc {args:?}"
    );
    std::thread::sleep(Duration::from_millis(500));
}

/// The app with the notice, open and in front.
struct Banner {
    app: Running,
    state: std::path::PathBuf,
}

impl Banner {
    fn open(home: &Path, ticking: bool) -> Self {
        let state = home.join("banner.json");
        let _ = std::fs::remove_file(&state);
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/act/banner.py");
        let mut command = Command::new("python3");
        command.arg(script).arg(&state);
        if ticking {
            command.arg("ticking");
        }
        let app = quiet(&mut command);
        wait_for("the notice", || state.exists() && banner_window().is_some());
        wait_for("its controls", || {
            uia::snapshot(banner_window().unwrap(), 80).is_ok_and(|s| s.elements.len() >= 5)
        });
        assert!(wayfinder::act::bring_to_front(
            banner_window().unwrap().hwnd
        ));
        Self { app, state }
    }

    fn clicked(&self, key: &str) -> u64 {
        std::thread::sleep(Duration::from_millis(300));
        let text = std::fs::read_to_string(&self.state).unwrap();
        serde_json::from_str::<serde_json::Value>(&text).unwrap()[key]
            .as_u64()
            .unwrap()
    }
}

impl Drop for Banner {
    fn drop(&mut self) {
        let _ = self.app.0.kill();
        let _ = self.app.0.wait();
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// `TaskGate`, but a risky step gets a "no" at once, as when the user does something else.
struct SaysNo<'a>(TaskGate, &'a (dyn Fn() + Sync));

impl Gate for SaysNo<'_> {
    fn watch(&self, on: bool) -> bool {
        self.0.watch(on)
    }
    fn alive(&self) -> bool {
        self.0.alive()
    }
    fn hand_over(&self, on: bool) {
        self.0.hand_over(on)
    }
    fn still_for(&self) -> Option<Duration> {
        self.0.still_for()
    }
    fn confirm(&self, _: &Flags, _: Option<Rect>, _: Option<u16>) -> Confirmation {
        (self.1)();
        Confirmation::No
    }
}

struct Run<'a> {
    overlay: &'a Overlay,
    window: ForegroundWindow,
    gate: &'a dyn Gate,
    flags: &'a Flags,
    screens: &'a dyn Fn() -> anyhow::Result<Vec<Vec<u8>>>,
}

fn say() -> &'static Strings {
    strings::for_language(Language::English)
}

impl Run<'_> {
    fn task(&self, answers: Vec<String>) -> (Ending, Vec<String>, Vec<String>) {
        let (url, asked) = model(answers);
        let gemini = wayfinder::gemini::Gemini::to_stub(&url, &Default::default());
        let brain = Brain::new(Arc::new(gemini), "Wayfinder");
        let hidden = |_: &ForegroundWindow| false;
        let task = Task {
            request: "search for something",
            lang: Language::English,
            window: self.window.clone(),
            max_steps: 8,
            notes: Vec::new(),
            think: false,
            pace: Default::default(),
            hear: None,
            ask: None,
            teach: false,
            say_aloud: None,
            looked_at: None,
            wake_name: None,
            not_before: None,
            finish_unchecked: false,
            screenshot_max_side: 800,
            hidden: &hidden,
            capture_terminals: false,
            screens: self.screens,
        };
        let report = agent::run(
            &brain,
            &task,
            self.flags,
            self.gate,
            Some(self.overlay),
            say(),
            &|_| None,
        )
        .unwrap();
        let steps = report.steps.iter().map(|s| s.line.clone()).collect();
        let asked = asked.lock().unwrap().clone();
        (report.ending, steps, asked)
    }
}

fn no_screens() -> anyhow::Result<Vec<Vec<u8>>> {
    Ok(Vec::new())
}

fn accept_then_search() -> Vec<String> {
    vec![
        step("click", "Accept all", ""),
        step("click", "Search", ""),
        step("done", "", ""),
    ]
}

pub(super) fn with_a_model_of_the_tests(d: &Desktop) {
    gate::listen(|_| {});
    let overlay = Overlay::start(overlay::Options {
        point_seconds: 2.0,
        visible_to_capture: false,
        accent: None,
        caption: overlay::Caption {
            style: Default::default(),
            size: Default::default(),
        },
    })
    .unwrap();
    a_no_followed_by_the_notice_going_goes_on(d, &overlay);
    a_no_followed_by_long_activity_stops(d, &overlay);
    a_no_followed_by_the_window_closing_stops(d, &overlay);
    a_notice_is_left_to_the_user(d, &overlay);
    a_title_that_changes_by_itself_is_not_the_user(d, &overlay);
    nothing_is_waited_for_on_an_empty_desktop(d, &overlay);
    an_overview_dropped_by_a_pause_may_be_asked_again(d, &overlay);
    nothing_is_heard_over_a_blocked_window_on_an_empty_desktop(d);
}

fn a_no_followed_by_the_notice_going_goes_on(d: &Desktop, overlay: &Overlay) {
    let banner = Banner::open(&d.home, false);
    let reject = || click_named("Reject");
    let gate = SaysNo(TaskGate { on_key }, &reject);
    let run = Run {
        overlay,
        window: banner_window().unwrap(),
        gate: &gate,
        flags: &Flags::default(),
        screens: &no_screens,
    };
    let (ending, steps, asked) = run.task(accept_then_search());
    assert!(matches!(ending, Ending::Done(_)), "{ending:?} {steps:?}");
    assert_eq!((banner.clicked("accept"), banner.clicked("search")), (0, 1));
    assert!(asked[1].contains("Wayfinder did not do that step"));
}

fn a_no_followed_by_long_activity_stops(d: &Desktop, overlay: &Overlay) {
    let banner = Banner::open(&d.home, false);
    std::thread::scope(|s| {
        // Their hands stay busy for longer than the step waits, and only then the notice goes.
        let busy = || {
            s.spawn(|| {
                for _ in 0..16 {
                    xdotool(&["key", "Shift_L"]);
                    std::thread::sleep(Duration::from_millis(400));
                }
                click_named("Reject");
            });
        };
        // `scope` cannot be reached from the gate: the thread is started before the task.
        busy();
        let nothing = || {};
        let gate = SaysNo(TaskGate { on_key }, &nothing);
        let run = Run {
            overlay,
            window: banner_window().unwrap(),
            gate: &gate,
            flags: &Flags::default(),
            screens: &no_screens,
        };
        let started = Instant::now();
        let (ending, _, asked) = run.task(accept_then_search());
        assert_eq!(ending, Ending::Stopped(say().not_confirmed.into()));
        assert!(started.elapsed() < Duration::from_secs(9), "{started:?}");
        assert_eq!(asked.len(), 1);
    });
    assert_eq!(banner.clicked("search"), 0);
}

fn a_no_followed_by_the_window_closing_stops(d: &Desktop, overlay: &Overlay) {
    let banner = Mutex::new(Some(Banner::open(&d.home, false)));
    let close = || drop(banner.lock().unwrap().take());
    let gate = SaysNo(TaskGate { on_key }, &close);
    let run = Run {
        overlay,
        window: banner_window().unwrap(),
        gate: &gate,
        flags: &Flags::default(),
        screens: &no_screens,
    };
    let (ending, _, asked) = run.task(accept_then_search());
    assert_eq!(ending, Ending::Stopped(say().not_confirmed.into()));
    assert_eq!(asked.len(), 1);
}

fn a_notice_is_left_to_the_user(d: &Desktop, overlay: &Overlay) {
    let banner = Banner::open(&d.home, false);
    let gate = TaskGate { on_key };
    let run = Run {
        overlay,
        window: banner_window().unwrap(),
        gate: &gate,
        flags: &Flags::default(),
        screens: &no_screens,
    };
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_secs(4));
            click_named("Reject");
        });
        let (ending, steps, _) = run.task(vec![
            step("wait_user", "Accept all", "cookies"),
            step("click", "Search", ""),
            step("done", "", ""),
        ]);
        assert!(matches!(ending, Ending::Done(_)), "{ending:?} {steps:?}");
        assert!(
            steps[0].contains("who dealt with the cookie notice"),
            "{steps:?}"
        );
    });
    assert_eq!((banner.clicked("accept"), banner.clicked("search")), (0, 1));
}

fn a_title_that_changes_by_itself_is_not_the_user(d: &Desktop, overlay: &Overlay) {
    let _banner = Banner::open(&d.home, true);
    let gate = TaskGate { on_key };
    let flags = Flags::default();
    let run = Run {
        overlay,
        window: banner_window().unwrap(),
        gate: &gate,
        flags: &flags,
        screens: &no_screens,
    };
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_secs(10));
            flags.cancel.store(true, Ordering::Relaxed);
        });
        // No control named, and nobody touches anything.
        let (ending, _, asked) = run.task(vec![step("wait_user", "", "other")]);
        assert_eq!(ending, Ending::Cancelled);
        assert_eq!(asked.len(), 1, "it went on by itself");
    });
}

fn nothing_is_waited_for_on_an_empty_desktop(_: &Desktop, overlay: &Overlay) {
    bspc(&["desktop", "-f", "II"]);
    let window = uia::front_or_desktop().unwrap();
    assert!(window.is_desktop(), "{window:?}");
    let gate = TaskGate { on_key };
    let run = Run {
        overlay,
        window,
        gate: &gate,
        flags: &Flags::default(),
        screens: &no_screens,
    };
    let started = Instant::now();
    let (ending, steps, asked) = run.task(vec![step("wait_user", "", "other")]);
    assert_eq!(ending, Ending::Stopped(say().cannot_choose.into()));
    assert!(steps.is_empty() && asked.len() > 1, "{steps:?}");
    assert!(started.elapsed() < Duration::from_secs(20));
    bspc(&["desktop", "-f", "I"]);
}

fn an_overview_dropped_by_a_pause_may_be_asked_again(d: &Desktop, overlay: &Overlay) {
    let _banner = Banner::open(&d.home, false);
    let gate = TaskGate { on_key };
    let flags = Arc::new(Flags::default());
    let taken = AtomicUsize::new(0);
    let paused = flags.clone();
    let screens = move || {
        // The user takes over while the first one is being looked at, then lets go.
        if taken.fetch_add(1, Ordering::Relaxed) == 0 {
            paused.paused.store(true, Ordering::Relaxed);
            let flags = paused.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(1));
                flags.paused.store(false, Ordering::Relaxed);
            });
        }
        Ok(vec![vec![0u8; 8]])
    };
    let run = Run {
        overlay,
        window: banner_window().unwrap(),
        gate: &gate,
        flags: &flags,
        screens: &screens,
    };
    let (ending, steps, asked) = run.task(vec![
        step("overview", "", ""),
        // Dropped with the pause: nothing is opened.
        step("open", "", "an app that is not there"),
        step("overview", "", ""),
        step("done", "", ""),
    ]);
    assert!(matches!(ending, Ending::Done(_)), "{ending:?} {steps:?}");
    assert_eq!(asked.len(), 4);
}

/// The microphone is not opened: only a window with no focus shows, and it is blocked. A file
/// stands in for the microphone all the same.
fn nothing_is_heard_over_a_blocked_window_on_an_empty_desktop(d: &Desktop) {
    bspc(&["desktop", "-f", "II"]);
    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let window = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root,
        100,
        100,
        300,
        200,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0),
    )
    .unwrap();
    conn.change_property8(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        b"Secreto de prueba",
    )
    .unwrap();
    conn.map_window(window).unwrap().check().unwrap();
    std::thread::sleep(Duration::from_millis(500));

    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.toml");
    let text = std::fs::read_to_string(example).unwrap();
    let mut settings: toml::Table = text.parse().unwrap();
    settings.insert("blocked_windows".into(), vec!["Secreto de prueba"].into());
    let config = d.home.join("blocked.toml");
    std::fs::write(&config, settings.to_string()).unwrap();
    let silence = d.home.join("silence.wav");
    std::fs::write(&silence, wayfinder::audio::wav(&[0.0; 1600])).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_wayfinder-cli"))
        .args(["listen", "--delay", "0", "--no-overlay", "--config"])
        .arg(&config)
        .env("GEMINI_API_KEY", "not-a-key")
        .env("WAYFINDER_FAKE_MIC", &silence)
        .output()
        .unwrap();
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        said.contains("is private") || said.contains("blocked"),
        "{said}"
    );
    assert!(!said.contains("recorded"), "{said}");
    conn.destroy_window(window).unwrap().check().unwrap();
    bspc(&["desktop", "-f", "I"]);
}
