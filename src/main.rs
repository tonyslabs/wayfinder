//! `wayfinder`: the resident app. It logs to `~/.local/share/wayfinder/logs/wayfinder.log`.
//!
//! `wayfinder --quit` closes the running one, as its menu's Quit does;
//! `wayfinder --config <path>` uses another settings file;
//! `wayfinder --settings [section]` opens the settings window (not on Linux yet). Started again
//! while it runs, it only says so.

use std::fs::{File, OpenOptions};
use std::io::Write;

use wayfinder::config;

/// Past this size the log starts again, keeping the previous one as `wayfinder.old.log`.
const LOG_LIMIT: u64 = 2 * 1024 * 1024;

fn main() {
    // SAFETY: nothing else runs yet: no thread reads the environment.
    unsafe { wayfinder::gemini::take_env_key() };
    wayfinder::platform::input::quit_on_signals();
    if std::env::args().nth(1).as_deref() == Some("--quit") {
        if let Err(e) = wayfinder::app::quit_running() {
            eprintln!("Wayfinder: {e:#}");
            std::process::exit(1);
        }
        return;
    }
    let settings = std::env::args().nth(1).as_deref() == Some("--settings");
    let log = open_log(if settings {
        "settings.log"
    } else {
        "wayfinder.log"
    });
    let mut logger = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,zbus=warn,tracing=warn"),
    );
    logger.format_timestamp_millis();
    if let Some(file) = log {
        logger.target(env_logger::Target::Pipe(Box::new(file)));
    }
    wayfinder::logged::start(&mut logger);
    std::panic::set_hook(Box::new(|info| {
        log::error!("{}", wayfinder::logged::panic(info))
    }));

    let args: Vec<String> = std::env::args().skip(1).collect();
    let config_path = match args.iter().position(|a| a == "--config") {
        Some(at) => args
            .get(at + 1)
            .map(|p| Ok(p.into()))
            .unwrap_or_else(config::default_path),
        None => config::default_path(),
    };
    let result = match args.first().map(String::as_str) {
        // `--settings [section] [--config <path>]`
        Some("--settings") => {
            let section = args.get(1).filter(|a| !a.starts_with("--")).cloned();
            config_path.and_then(|path| wayfinder::settings_window::run(path, section))
        }
        _ => config_path.and_then(wayfinder::app::run),
    };
    if let Err(e) = result {
        log::error!("{e:#}");
        eprintln!("Wayfinder: {e:#}");
        std::process::exit(1);
    }
}

fn open_log(name: &str) -> Option<File> {
    let dir = config::data_dir().ok()?.join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(name);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        let _ = std::fs::rename(&path, path.with_extension("old.log"));
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    let _ = writeln!(file);
    Some(file)
}
