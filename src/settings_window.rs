//! The settings window. `wayfinder --settings` opens it in a process of its own, so it holds no
//! memory while it is closed and cannot hold the app up.
//!
//! The page (`settings.html`) asks this side for the settings and sends them back through
//! `/api/…` requests that stay inside this process: nothing listens on the network. The window
//! itself is in `platform::shell`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::config::{CaptionStyle, Config, State, data_dir, default_path};
use crate::logged;
use crate::platform::shell::{self, Tell};
use crate::settings;
use crate::setup;
use anyhow::{Context, Result, bail};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const PAGE: &str = include_str!("settings.html");
/// How long a restart waits for the running app to close.
const QUIT_WAIT: Duration = Duration::from_secs(20);

/// The restart under way after a save, on a thread of its own so the page does not wait for it.
static RESTART: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// Opens the window, or brings the open one to the front, and returns when it is closed.
/// `section` is the part shown first (`preferences`, `templates`…).
pub fn run(config_path: PathBuf, section: Option<String>) -> Result<()> {
    let glass = State::load().caption_style == CaptionStyle::Glass;
    let config = Config::load(&config_path).unwrap_or_default();
    let title = crate::strings::interface(&config.ui_language).settings_title;
    shell::settings_window(
        &format!("{} — {title}", config.name),
        glass,
        section.as_deref(),
        &|method, path, body| respond(&config_path, method, path, body),
    )?;
    info!("settings window closed");
    // Closed right after Save: this process ends only once Wayfinder has been started again.
    let restart = RESTART.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(restart) = restart {
        let _ = restart.join();
    }
    Ok(())
}

/// Status, content type and body.
type Reply = (u16, &'static str, Vec<u8>);

/// What the page asks for. Errors go back as `{"error": "…"}`, for the page to show.
fn respond(config_path: &Path, method: &str, path: &str, body: &[u8]) -> Reply {
    if method == "GET" && (path == "/" || path == "/index.html") {
        return reply(200, "text/html; charset=utf-8", PAGE.as_bytes().to_vec());
    }
    let result = match (method, path) {
        ("GET", "/api/snapshot") => settings::snapshot(config_path),
        ("POST", "/api/refresh") => {
            parse(body).and_then(|changes| settings::refresh(config_path, &changes))
        }
        ("POST", "/api/save") => save(config_path, body),
        ("POST", "/api/template/save") => parse::<Template>(body).and_then(|t| {
            settings::save_template(&t.name, &t.config, &t.state)?;
            Ok(json!({ "templates": settings::template_names() }))
        }),
        ("POST", "/api/template/load") => parse::<Template>(body)
            .and_then(|t| settings::load_template(&t.name, &t.config, &t.state)),
        ("POST", "/api/defaults") => {
            parse::<Filled>(body).and_then(|t| settings::defaults(&t.config, &t.state))
        }
        ("POST", "/api/template/delete") => parse::<Named>(body).and_then(|t| {
            settings::delete_template(&t.name)?;
            Ok(json!({ "templates": settings::template_names() }))
        }),
        ("POST", "/api/open") => parse::<Named>(body).and_then(|t| open(config_path, &t.name)),
        ("GET", "/api/setup") => setup_plan(config_path),
        ("GET", "/api/setup/progress") => Ok(json!(job())),
        ("POST", "/api/setup/start") => {
            parse::<Ids>(body).and_then(|t| setup_start(config_path, t.ids))
        }
        ("POST", "/api/setup/cancel") => {
            CANCEL.store(true, Ordering::Relaxed);
            Ok(json!({}))
        }
        ("POST", "/api/close") => {
            shell::close_settings_window();
            Ok(json!({}))
        }
        _ => {
            return reply(404, "text/plain", b"not found".to_vec());
        }
    };
    match result {
        Ok(value) => reply(200, "application/json", value.to_string().into_bytes()),
        Err(e) => {
            // What cannot be read of what was typed there is quoted.
            warn!("settings: {}", logged::unquoted(&format!("{e:#}")));
            let error = json!({ "error": format!("{e:#}") });
            reply(400, "application/json", error.to_string().into_bytes())
        }
    }
}

fn reply(status: u16, kind: &'static str, body: Vec<u8>) -> Reply {
    (status, kind, body)
}

fn parse<T: for<'a> Deserialize<'a>>(body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).context("the page sent something that could not be read")
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
struct Ids {
    ids: Vec<String>,
}

#[derive(Deserialize)]
struct Template {
    name: String,
    config: Value,
    state: Value,
}

/// What the page shows, to be filled with other values.
#[derive(Deserialize)]
struct Filled {
    config: Value,
    state: Value,
}

/// Saves, then tells the running app: it starts again when a setting it reads only at start
/// changed, and otherwise reads the settings again.
fn save(config_path: &Path, body: &[u8]) -> Result<Value> {
    let changes: settings::Changes = parse(body)?;
    let saved = settings::save(config_path, &changes)?;
    let running = shell::running_instance().unwrap_or_else(|e| {
        warn!("{e:#}");
        None
    });
    let restart = saved.restart && running.is_some();
    info!(
        "settings saved{}",
        if restart {
            "; Wayfinder starts again"
        } else {
            ""
        }
    );
    if restart {
        let mut under_way = RESTART.lock().unwrap_or_else(|e| e.into_inner());
        // Saved again while the app closes: the one it starts reads these settings too.
        if under_way.as_ref().is_none_or(JoinHandle::is_finished) {
            let path = config_path.to_path_buf();
            *under_way = Some(std::thread::spawn(move || {
                if let Err(e) = start_again(&path) {
                    warn!("could not start Wayfinder again: {e:#}");
                }
            }));
        }
    } else if running.is_some() {
        tell_app(saved.caption);
    }
    Ok(json!({ "restart": restart }))
}

/// Closes the running app as its menu's Quit does, waits until it has ended, and starts it again.
fn start_again(config_path: &Path) -> Result<()> {
    crate::app::quit_and_wait(QUIT_WAIT)?;
    let mut command = std::process::Command::new(std::env::current_exe()?);
    if default_path().ok().as_deref() != Some(config_path) {
        command.arg("--config").arg(config_path);
    }
    command.spawn()?;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The first-run setup (see `setup`): downloads run on a thread of this window, and the page asks
// how far they are.

/// How the setup's downloads are going.
#[derive(Debug, Clone, Default, Serialize)]
struct Job {
    running: bool,
    /// The download under way, and its bytes.
    current: Option<String>,
    done: u64,
    total: u64,
    /// The downloads ready, by id.
    finished: Vec<String>,
    /// Why it stopped (not `error`: the page reads an `error` as the request failing).
    failed: Option<String>,
    /// Stopped by the user; what was downloaded stays for next time.
    cancelled: bool,
    /// The settings were written with what was downloaded.
    written: bool,
}

static JOB: LazyLock<Mutex<Job>> = LazyLock::new(|| Mutex::new(Job::default()));
static CANCEL: AtomicBool = AtomicBool::new(false);

fn job() -> Job {
    JOB.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn set_job(change: impl FnOnce(&mut Job)) {
    change(&mut JOB.lock().unwrap_or_else(|e| e.into_inner()));
}

/// What this PC needs, for the page.
fn setup_plan(config_path: &Path) -> Result<Value> {
    let config = Config::load(config_path)?;
    let plan = setup::plan(&config, &setup::gpus());
    Ok(json!({
        "gpu": plan.gpu,
        "local_fits": plan.local_fits,
        "items": plan.items,
        "job": job(),
    }))
}

/// Starts the downloads named, one after the other; at the end the settings get their paths and
/// the running app reads them again.
fn setup_start(config_path: &Path, ids: Vec<String>) -> Result<Value> {
    // The catalogue is still the Windows builds; it goes away in phase 4 (docs/LINUX.md).
    if !cfg!(test) {
        return crate::platform::not_yet("setup");
    }
    let downloads: Vec<&'static setup::Download> = ids
        .iter()
        .map(|id| setup::by_id(id).with_context(|| format!("there is no download {id:?}")))
        .collect::<Result<_>>()?;
    {
        let mut job = JOB.lock().unwrap_or_else(|e| e.into_inner());
        if job.running {
            bail!("the downloads are already running");
        }
        *job = Job {
            running: true,
            ..Job::default()
        };
    }
    CANCEL.store(false, Ordering::Relaxed);
    let path = config_path.to_path_buf();
    std::thread::spawn(move || {
        let result = (|| -> Result<()> {
            let mut got = Vec::new();
            for d in downloads {
                set_job(|j| {
                    j.current = Some(d.id.to_string());
                    j.done = 0;
                    j.total = d.size;
                });
                let progress = |done: u64, total: u64| {
                    set_job(|j| {
                        j.done = done;
                        j.total = total;
                    })
                };
                let file = setup::fetch(d, &progress, &CANCEL)?;
                got.push((d.part, file));
                set_job(|j| j.finished.push(d.id.to_string()));
            }
            let config = Config::load(&path)?;
            settings::write_config(&path, &setup::with_paths(&config, &got))?;
            set_job(|j| j.written = true);
            tell_app(false);
            Ok(())
        })();
        let cancelled = result.is_err() && CANCEL.load(Ordering::Relaxed);
        match &result {
            Err(_) if cancelled => info!("setup: cancelled"),
            Err(e) => warn!("setup: {e:#}"),
            Ok(()) => {}
        }
        set_job(|j| {
            j.running = false;
            j.current = None;
            j.cancelled = cancelled;
            j.failed = result
                .err()
                .filter(|_| !cancelled)
                .map(|e| format!("{e:#}"));
        });
    });
    Ok(json!(job()))
}

/// Tells the running app that the settings changed, so it reads them again.
fn tell_app(caption: bool) {
    if let Err(e) = shell::tell_running(Tell::Settings(caption)) {
        warn!("the running Wayfinder was not told of the settings: {e:#}");
    }
}

/// Opens the settings file or the logs' folder in their own programs.
fn open(config_path: &Path, what: &str) -> Result<Value> {
    let target = match what {
        "config" => config_path.to_path_buf(),
        "logs" => data_dir()?.join("logs"),
        "folder" => config_path
            .parent()
            .context("the settings file has no folder")?
            .to_path_buf(),
        _ => bail!("nothing to open called {what}"),
    };
    shell::open(&target)?;
    Ok(json!({}))
}
