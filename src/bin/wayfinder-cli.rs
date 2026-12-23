//! `wayfinder-cli.exe`: Wayfinder's pipeline driven from a terminal, to try it, debug it and
//! measure models. The resident app is `wayfinder.exe`.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use log::info;
use serde::Deserialize;
use tiny_skia::Pixmap;
use wayfinder::brain::{Brain, Language, guess_language};
use wayfinder::config::{self, CaptionSize, CaptionStyle, Config};
use wayfinder::lessons::Lessons;
use wayfinder::overlay::{self, Mark, Overlay};
use wayfinder::platform::hotkey::Hotkeys;
use wayfinder::servers::{Server, Servers};
use wayfinder::teach::{self, Sight};
use wayfinder::uia::{self, Rect};
use wayfinder::voice::{self, Assistant, Flags, Mode, Outcome, Phase};
use wayfinder::{audio, claude, endpoint, screen, tts, wake};

const USAGE: &str = "\
wayfinder-cli — Wayfinder from a terminal (the resident app is wayfinder.exe)

Usage:
  wayfinder-cli ask \"<request>\"         point at what a typed request needs in the foreground window,
                                        or answer a question about what it shows in words
  wayfinder-cli listen                  the same, spoken: records the microphone until you stop talking
  wayfinder-cli do \"<task>\"             carry a task out step by step (risky steps stop: only the
                                        tray app can wait for your own click)
  wayfinder-cli bench <questions.toml>  ask a list of questions and count the right answers
  wayfinder-cli uia                     list the foreground window's accessibility elements
  wayfinder-cli windows                 list the open windows a task can switch to, front first
  wayfinder-cli snap <file.png>         save a screenshot of the foreground window
  wayfinder-cli ring [\"<text>\"] --rect <left,top,width,height>
                                        draw the ring and a text around a rectangle of the screen
  wayfinder-cli ring [\"<text>\"] --window <title> --name \"<control>\"
                                        the same around a control of a window
                                        (--say \"<sentence>\" adds the caption under it)
  wayfinder-cli hotkey [<keys>]         hold a global hotkey (Ctrl+Alt+Space) and say when it is
                                        pressed; --times N ends after N presses
  wayfinder-cli caption \"<text>\" --out <file.png>
                                        draw the caption over a picture, without the overlay:
                                        --style classic|glass, --size small|medium|large|huge,
                                        --status answer|thinking|listening|acting|error,
                                        --background <file.png> (a made-up desktop otherwise),
                                        --scale <monitor scaling, 1.0 = 100%>
  wayfinder-cli mics                    list the microphones (for `microphone` in the settings)
  wayfinder-cli lessons                 list what Wayfinder learned from your clicks and corrections
  wayfinder-cli forget                  delete everything it learned
  wayfinder-cli servers                 start the model servers, wait for Enter, stop them
  wayfinder-cli wake listen             listen for the wake words and say when one is heard
  wayfinder-cli wake test <file.wav>…   score recordings with the wake words: where each is heard
  wayfinder-cli wake record <name>      record your voice for a wake word, to train it with
                                        train/wake.py (it stays on this computer)
  wayfinder-cli say \"<sentence>\"        say it with the voice in the settings ([voice]); --out <file.wav> saves it
  wayfinder-cli voices                  list the voices installed in Windows
  wayfinder-cli setup                   what this PC needs (programs, models) for its graphics card
  wayfinder-cli setup --yes             download it, check each file's SHA-256 and set the paths;
                                        or name the downloads: wayfinder-cli setup whisper-turbo
  wayfinder-cli cloud key               save the Anthropic API key in the Credential Manager: paste
                                        it when asked (it is not shown), or copy it first
  wayfinder-cli cloud key \"<model>\"   save the key of that model's OpenAI-compatible endpoint
  wayfinder-cli cloud status            the keys, the cloud models and what they cost this month
  wayfinder-cli cloud test              one short question to a cloud model (--model picks one),
                                        to check its key and endpoint
  wayfinder-cli cloud forget [<model>]  delete the saved key (Anthropic's, or that endpoint's)

Options:
  --delay S        seconds to wait first, so you can bring the window you want to the front (default 3)
  --window <text>  use the visible window whose title contains <text> instead of the foreground one
  --pid <n>        use the window of process <n> instead
  --screenshot     let the model see only a screenshot, not the accessibility list
  --no-overlay     answer in the terminal only, without drawing on screen
  --visible-to-capture
                   let screenshots and screen recordings see the overlay (for recording demos)
  --times N        listen: take N requests in a row (a correction needs the request before it);
                   wake record: how many times to say the name (default 30)
  --model <name>   use this model from the settings instead of the one picked in the menu
  --config <path>  settings file (default %APPDATA%\\wayfinder\\config.toml)

`listen` plays the WAV file in WAYFINDER_FAKE_MIC instead of the microphone when it is set
(several, separated by `;`, one per request).
";

fn main() {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,zbus=warn,tracing=warn"),
    )
    .format_timestamp_millis()
    .init();
    if let Err(e) = run(std::env::args().skip(1).collect()) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

struct Args {
    command: String,
    positional: Vec<String>,
    delay: Duration,
    window: Option<String>,
    pid: Option<u32>,
    config: Option<PathBuf>,
    overlay: bool,
    visible_to_capture: bool,
    sight: Sight,
    times: usize,
    out: Option<PathBuf>,
    model: Option<String>,
    yes: bool,
}

fn parse_args(raw: Vec<String>) -> Result<Args> {
    let mut args = Args {
        command: String::new(),
        positional: Vec::new(),
        delay: Duration::from_secs(3),
        window: None,
        pid: None,
        config: None,
        overlay: true,
        visible_to_capture: false,
        sight: Sight::Auto,
        times: 0,
        out: None,
        model: None,
        yes: false,
    };
    let mut iter = raw.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--delay" => {
                let s: f64 = iter.next().context("--delay needs seconds")?.parse()?;
                args.delay = Duration::from_secs_f64(s.max(0.0));
            }
            "--config" => args.config = Some(iter.next().context("--config needs a path")?.into()),
            "--window" => {
                args.window = Some(iter.next().context("--window needs part of a title")?)
            }
            "--pid" => args.pid = Some(iter.next().context("--pid needs a process id")?.parse()?),
            "--screenshot" => args.sight = Sight::Screenshot,
            "--times" => args.times = iter.next().context("--times needs a number")?.parse()?,
            "--no-overlay" => args.overlay = false,
            "--out" => args.out = Some(iter.next().context("--out needs a file")?.into()),
            "--model" => args.model = Some(iter.next().context("--model needs a model's name")?),
            "--visible-to-capture" => args.visible_to_capture = true,
            "--yes" => args.yes = true,
            "-h" | "--help" => args.command = "help".into(),
            _ if args.command.is_empty() => args.command = arg,
            _ => args.positional.push(arg),
        }
    }
    Ok(args)
}

fn run(raw: Vec<String>) -> Result<()> {
    // Never echo a key back: an error message would put it on screen a second time.
    if raw.iter().any(|arg| arg.contains("sk-ant-")) {
        bail!(
            "that looks like an Anthropic API key: never put it on the command line, where the \
             shell's history keeps it in plain text. Run `wayfinder-cli cloud key` and paste it when \
             asked, and delete that line from the history (or the key, in the Claude Console)."
        );
    }
    let args = parse_args(raw)?;
    let config_path = match &args.config {
        Some(p) => p.clone(),
        None => config::default_path()?,
    };
    match args.command.as_str() {
        "uia" => cmd_uia(&Config::load(&config_path)?, target(&args)?),
        "caption" => cmd_caption(&args, &config_path),
        "windows" => {
            for w in wayfinder::uia::open_windows(30) {
                println!("{:>10}  {}  \"{}\"", w.hwnd, w.app, w.title);
            }
            Ok(())
        }
        "ring" => cmd_ring(&args, &config_path),
        "hotkey" => cmd_hotkey(&args),
        "snap" => {
            let file = args.positional.first().context("snap needs a file name")?;
            // Without the settings there is no telling what is blocked: nothing is taken.
            let config = Config::load(&config_path)?;
            cmd_snap(file, &config, target(&args)?)
        }
        "ask" => {
            let request = args.positional.join(" ");
            if request.trim().is_empty() {
                bail!(
                    "ask needs a request, for example: wayfinder-cli ask \"where do I change the theme?\""
                );
            }
            cmd_ask(config_path, &request, &args)
        }
        "listen" => cmd_listen(config_path, &args),
        "setup" => cmd_setup(&config_path, &args),
        "do" => {
            let task = args.positional.join(" ");
            if task.trim().is_empty() {
                bail!(
                    "do needs a task, for example: wayfinder-cli do \"switch to scientific mode\""
                );
            }
            let mut assistant = assistant(config_path, &args)?;
            let window = target(&args)?;
            let outcome = assistant.do_typed(&task, window, &Flags::default());
            report(outcome, assistant)
        }
        "bench" => {
            let file = args
                .positional
                .first()
                .context("bench needs a questions file")?;
            cmd_bench(&Config::load(&config_path)?, file, args.sight)
        }
        "mics" => {
            for (i, name) in audio::microphones()?.iter().enumerate() {
                println!("{name}{}", if i == 0 { "   (default)" } else { "" });
            }
            Ok(())
        }
        "servers" => cmd_servers(&Config::load(&config_path)?),
        "lessons" => {
            let lessons = Lessons::load();
            if lessons.items.is_empty() {
                println!("Nothing learned yet ({}).", Lessons::path()?.display());
            }
            for l in lessons.items.iter().filter(|l| !l.path.is_empty()) {
                println!(
                    "{:<22} «{}» → {}   done ×{}  (last {})",
                    l.app,
                    l.request,
                    l.path.join(" → "),
                    l.hits,
                    l.last
                );
            }
            for l in lessons.items.iter().filter(|l| l.path.is_empty()) {
                println!(
                    "{:<22} «{}» → {} \"{}\"   {:?} ×{}  (last {})",
                    l.app, l.request, l.kind, l.name, l.how, l.hits, l.last
                );
            }
            Ok(())
        }
        "forget" => {
            let path = Lessons::path()?;
            Lessons::forget(&path)?;
            println!("Forgot everything it learned ({}).", path.display());
            Ok(())
        }
        "wake" => {
            let config = Config::load(&config_path)?;
            match args.positional.first().map(String::as_str) {
                Some("listen") => cmd_wake_listen(&config),
                Some("test") => cmd_wake_test(&config, &args.positional[1..]),
                Some("record") => {
                    let name = args
                        .positional
                        .get(1)
                        .context("wake record needs the word's name, e.g. wayfinder")?;
                    let count = if args.times > 1 { args.times } else { 30 };
                    cmd_wake_record(&config, name, count)
                }
                _ => bail!("wake needs listen, test or record\n\n{USAGE}"),
            }
        }
        "say" => {
            let text = args.positional.join(" ");
            if text.trim().is_empty() {
                bail!("say needs a sentence, for example: wayfinder-cli say \"the History tab\"");
            }
            cmd_say(&Config::load(&config_path)?, &text, args.out.as_deref())
        }
        "voices" => {
            for (name, language) in tts::windows_voices()? {
                println!("{name}  ({language})");
            }
            println!(
                "\nKokoro's voices are named in its documentation: af_heart, am_michael, ef_dora, em_alex…"
            );
            Ok(())
        }
        "cloud" => {
            let config = Config::load(&config_path)?;
            match args.positional.first().map(String::as_str) {
                Some("key") if args.positional.len() > 1 => {
                    let model = endpoint_model(&config, &args.positional[1])?;
                    eprint!(
                        "Paste the API key for {} (it is not shown) and press Enter: ",
                        endpoint::host(&model.base_url)
                    );
                    let key = claude::read_hidden_line()?;
                    endpoint::store_key(&model.base_url, &key)?;
                    println!(
                        "Saved in the Windows Credential Manager as \"{}\" (only your Windows user \
                         can read it).",
                        endpoint::credential(&model.base_url)
                    );
                    Ok(())
                }
                Some("forget") if args.positional.len() > 1 => {
                    let model = endpoint_model(&config, &args.positional[1])?;
                    if endpoint::forget_key(&model.base_url) {
                        println!("The saved key was deleted.");
                    } else {
                        println!("There was no saved key.");
                    }
                    Ok(())
                }
                Some("key") => {
                    let (key, from_clipboard) = match claude::take_key_from_clipboard() {
                        Some(key) => (key, true),
                        None => {
                            eprint!("Paste the API key (it is not shown) and press Enter: ");
                            (claude::read_hidden_line()?, false)
                        }
                    };
                    claude::store_key(&key)?;
                    println!(
                        "Saved in the Windows Credential Manager as \"{}\" (only your Windows user \
                         can read it).{}",
                        claude::CREDENTIAL,
                        if from_clipboard {
                            " The clipboard was emptied."
                        } else {
                            ""
                        }
                    );
                    Ok(())
                }
                Some("forget") => {
                    if claude::forget_key() {
                        println!("The saved key was deleted.");
                    } else {
                        println!("There was no saved key.");
                    }
                    Ok(())
                }
                Some("status") => cmd_cloud_status(&config),
                Some("test") => cmd_cloud_test(&config, args.model.as_deref()),
                _ => bail!("cloud needs key, status, test or forget\n\n{USAGE}"),
            }
        }
        "" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        other => bail!("unknown command {other:?}\n\n{USAGE}"),
    }
}

/// The window a command works on: `--window <text>`, or the foreground one after `--delay`.
fn target(args: &Args) -> Result<uia::ForegroundWindow> {
    if let Some(pid) = args.pid {
        return uia::find_window_of(pid);
    }
    match &args.window {
        Some(needle) => uia::find_window(needle),
        None => {
            if !args.delay.is_zero() {
                info!(
                    "waiting {:.1} s: bring the window you want to the front",
                    args.delay.as_secs_f32()
                );
                std::thread::sleep(args.delay);
            }
            uia::foreground_window()
        }
    }
}

/// Draws the ring around a rectangle, or around a control of a window that may be read.
fn cmd_ring(args: &Args, config_path: &std::path::Path) -> Result<()> {
    let mut rest = args.positional.clone();
    let rect = take_option(&mut rest, "--rect");
    let name = take_option(&mut rest, "--name");
    let say = take_option(&mut rest, "--say");
    let text = rest.join(" ");
    let (mark, anchor, config) = match (rect, name) {
        (Some(rect), None) => {
            let rect = parse_rect(&rect)?;
            // Nothing is read, so the settings only give the looks, when there are any.
            let config = config_path
                .exists()
                .then(|| Config::load(config_path).ok())
                .flatten();
            (rect, None, config)
        }
        (None, Some(name)) => {
            // Without the settings there is no telling what is blocked: nothing is read.
            let config = Config::load(config_path)?;
            let blocked = |w: &uia::ForegroundWindow| {
                voice::is_blocked(&config, w)
                    .then(|| "this window is on blocked_windows: it is not read".to_string())
            };
            let mut window = target(args)?;
            let snapshot = screen::read(&mut window, teach::MAX_ELEMENTS, &blocked)?;
            let element = find_control(&snapshot.elements, &name)?;
            (element.rect, Some(snapshot.window.rect), Some(config))
        }
        _ => bail!("ring needs either --rect or --name (with --window)\n\n{USAGE}"),
    };
    let state = config::State::load();
    let overlay = Overlay::start(overlay::Options {
        point_seconds: config.as_ref().map_or(8.0, |c| c.point_seconds),
        visible_to_capture: args.visible_to_capture,
        accent: config
            .as_ref()
            .and_then(|c| overlay::parse_color(&c.accent)),
        caption: overlay::Caption {
            style: state.caption_style,
            size: state.caption_size,
        },
    })?;
    overlay.point(Mark::Area(mark), &text);
    if let Some(sentence) = say {
        overlay.status(overlay::Status::Answer, &sentence, anchor);
    }
    overlay.finish();
    Ok(())
}

/// `left,top,width,height`.
fn parse_rect(text: &str) -> Result<Rect> {
    let n: Vec<i32> = text
        .split(',')
        .map(|n| n.trim().parse())
        .collect::<std::result::Result<_, _>>()
        .with_context(|| format!("--rect is left,top,width,height, not {text:?}"))?;
    match n[..] {
        [left, top, width, height]
            if (1..=32_767).contains(&width)
                && (1..=32_767).contains(&height)
                && left.unsigned_abs() <= 32_767
                && top.unsigned_abs() <= 32_767 =>
        {
            Ok(Rect {
                left,
                top,
                right: left + width,
                bottom: top + height,
            })
        }
        _ => bail!("--rect is left,top,width,height, not {text:?}"),
    }
}

/// The control named `name`, or else the first whose name contains it (ignoring case).
fn find_control<'a>(elements: &'a [uia::UiElement], name: &str) -> Result<&'a uia::UiElement> {
    let wanted = name.trim().to_lowercase();
    if wanted.is_empty() {
        bail!("--name needs the control's name");
    }
    elements
        .iter()
        .find(|e| e.whole_name().to_lowercase() == wanted)
        .or_else(|| {
            elements
                .iter()
                .find(|e| e.whole_name().to_lowercase().contains(&wanted))
        })
        .with_context(|| format!("the window has no control named {name:?}"))
}

fn cmd_hotkey(args: &Args) -> Result<()> {
    let keys = args
        .positional
        .first()
        .map_or("Ctrl+Alt+Space", String::as_str);
    let (modifiers, key) = config::parse_hotkey(keys)?;
    let (tx, rx) = std::sync::mpsc::channel();
    let hotkeys = Hotkeys::new(Box::new(move |id| {
        let _ = tx.send(id);
    }))?;
    hotkeys.add(1, modifiers, key)?;
    println!("holding {keys} (Ctrl+C to stop)");
    let mut presses = 0;
    while rx.recv().is_ok() {
        presses += 1;
        println!("{keys} pressed ({presses})");
        // Without `--times` it goes on until Ctrl+C.
        if args.times > 0 && presses >= args.times {
            break;
        }
    }
    Ok(())
}

/// Draws the caption over a picture as the overlay would draw it on screen, without drawing
/// anything on screen: to try a style and a size, and for pictures of it.
fn cmd_caption(args: &Args, config_path: &std::path::Path) -> Result<()> {
    let out = args
        .out
        .as_ref()
        .context("caption needs --out <file.png>")?;
    let mut rest = args.positional.clone();
    let style = match take_option(&mut rest, "--style").as_deref() {
        None | Some("glass") => CaptionStyle::Glass,
        Some("classic") => CaptionStyle::Classic,
        Some(other) => bail!("--style is classic or glass, not {other:?}"),
    };
    let size = match take_option(&mut rest, "--size").as_deref() {
        Some("small") => CaptionSize::Small,
        None | Some("medium") => CaptionSize::Medium,
        Some("large") => CaptionSize::Large,
        Some("huge") => CaptionSize::Huge,
        Some(other) => bail!("--size is small, medium, large or huge, not {other:?}"),
    };
    let status = match take_option(&mut rest, "--status").as_deref() {
        None | Some("answer") => overlay::Status::Answer,
        Some("thinking") => overlay::Status::Thinking,
        Some("listening") => overlay::Status::Listening,
        Some("acting") => overlay::Status::Acting,
        Some("error") => overlay::Status::Error,
        Some(other) => {
            bail!("--status is answer, thinking, listening, acting or error, not {other:?}")
        }
    };
    let scale: f32 = match take_option(&mut rest, "--scale") {
        Some(s) => s.parse().context("--scale is a number, 1.0 for 100%")?,
        None => 1.0,
    };
    let background = match take_option(&mut rest, "--background") {
        Some(path) => Pixmap::load_png(&path).with_context(|| format!("could not read {path}"))?,
        None => made_up_desktop(1280, 720).context("could not draw the made-up desktop")?,
    };
    let text = rest.join(" ");
    if text.trim().is_empty() {
        bail!("caption needs the text to show");
    }
    let accent = Config::load(config_path)
        .ok()
        .and_then(|c| overlay::parse_color(&c.accent));
    let caption = overlay::Caption { style, size };
    let picture = overlay::render_caption(caption, status, &text, accent, background, scale)
        .context("could not draw the caption")?;
    picture.save_png(out)?;
    println!("saved {}", out.display());
    Ok(())
}

/// Takes `--name value` out of `rest`, if it is there.
fn take_option(rest: &mut Vec<String>, name: &str) -> Option<String> {
    let i = rest.iter().position(|a| a == name)?;
    rest.remove(i);
    (i < rest.len()).then(|| rest.remove(i))
}

/// A desktop that does not exist, for pictures of the caption: a coloured wallpaper with soft
/// spots of light, and a light window over part of it, so the glass shows over dark and light.
fn made_up_desktop(w: u32, h: u32) -> Option<Pixmap> {
    use tiny_skia::{
        Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Point, RadialGradient,
        Shader, SpreadMode, Transform,
    };
    let (wf, hf) = (w as f32, h as f32);
    let mut pixmap = Pixmap::new(w, h)?;
    let paint = |shader: Shader<'static>| Paint {
        shader,
        anti_alias: true,
        ..Default::default()
    };
    let wallpaper = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(wf, hf),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(34, 22, 78, 255)),
            GradientStop::new(0.55, Color::from_rgba8(14, 88, 116, 255)),
            GradientStop::new(1.0, Color::from_rgba8(232, 118, 86, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )?;
    pixmap.fill_rect(
        tiny_skia::Rect::from_xywh(0.0, 0.0, wf, hf)?,
        &paint(wallpaper),
        Transform::identity(),
        None,
    );
    for (x, y, r, [cr, cg, cb]) in [
        (0.18, 0.78, 0.30, [255u8, 61, 127]),
        (0.86, 0.22, 0.26, [80, 200, 255]),
        (0.62, 0.95, 0.22, [255, 196, 64]),
    ] {
        let (cx, cy, radius) = (x * wf, y * hf, r * wf);
        let glow = RadialGradient::new(
            Point::from_xy(cx, cy),
            0.0,
            Point::from_xy(cx, cy),
            radius,
            vec![
                GradientStop::new(0.0, Color::from_rgba8(cr, cg, cb, 200)),
                GradientStop::new(1.0, Color::from_rgba8(cr, cg, cb, 0)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        )?;
        let circle = PathBuilder::from_circle(cx, cy, radius)?;
        pixmap.fill_path(
            &circle,
            &paint(glow),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    let solid = |r, g, b| paint(Shader::SolidColor(Color::from_rgba8(r, g, b, 255)));
    let (left, top, width, height) = (wf * 0.22, hf * 0.12, wf * 0.56, hf * 0.66);
    let window = tiny_skia::Rect::from_xywh(left, top, width, height)?;
    pixmap.fill_rect(window, &solid(246, 246, 250), Transform::identity(), None);
    let title = tiny_skia::Rect::from_xywh(left, top, width, hf * 0.06)?;
    pixmap.fill_rect(title, &solid(226, 228, 236), Transform::identity(), None);
    for (i, length) in [0.8, 0.65, 0.72, 0.5, 0.78, 0.6, 0.4].iter().enumerate() {
        let line = tiny_skia::Rect::from_xywh(
            left + width * 0.06,
            top + hf * 0.11 + i as f32 * hf * 0.07,
            width * 0.88 * length,
            hf * 0.022,
        )?;
        pixmap.fill_rect(line, &solid(196, 200, 212), Transform::identity(), None);
    }
    Some(pixmap)
}

fn cmd_uia(config: &Config, mut window: uia::ForegroundWindow) -> Result<()> {
    let blocked = |w: &uia::ForegroundWindow| {
        voice::is_blocked(config, w)
            .then(|| "this window is on blocked_windows: it is not read".to_string())
    };
    let snapshot = screen::read(&mut window, teach::MAX_ELEMENTS, &blocked)?;
    println!(
        "{} ({}) — {} of {} elements, read in {} ms\n",
        snapshot.window.title,
        snapshot.window.process,
        snapshot.elements.len(),
        snapshot.total,
        snapshot.took_ms
    );
    print!("{}", snapshot.to_prompt());
    for (id, text) in &snapshot.values {
        println!("text of [{id}]: {text:?}");
    }
    if !snapshot.unread.is_empty() {
        println!("not read whole: {:?}", snapshot.unread);
    }
    Ok(())
}

/// Saves a picture of a window that is not on `blocked_windows`, checked before and after it is
/// taken, to a new file only the user can read.
fn cmd_snap(file: &str, config: &Config, mut window: uia::ForegroundWindow) -> Result<()> {
    let started = Instant::now();
    let blocked = |w: &uia::ForegroundWindow| {
        voice::is_blocked(config, w)
            .then(|| "this window is on blocked_windows: it is not pictured".to_string())
    };
    let png = screen::read_picture(&mut window, u32::MAX, &blocked)?;
    write_new(std::path::Path::new(file), &png)?;
    println!(
        "\"{}\" saved to {file} in {} ms",
        window.title,
        started.elapsed().as_millis()
    );
    Ok(())
}

/// A file that was not there, readable and writable by the user alone.
fn write_new(file: &std::path::Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(file)
        .and_then(|mut f| f.write_all(contents))
        .with_context(|| format!("could not create {}", file.display()))
}

fn cmd_servers(config: &Config) -> Result<()> {
    let model = voice::chosen_model(config);
    config.check_paths(&model)?;
    let mut servers = Servers::new(config, &model);
    servers.llama.ensure_running()?;
    servers.whisper.ensure_running()?;
    println!(
        "Both servers are ready ({}). Press Enter to stop them.",
        model.name
    );
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(())
}

fn assistant(config_path: PathBuf, args: &Args) -> Result<Assistant> {
    let config = Config::load(&config_path)?;
    let overlay = if args.overlay {
        let state = config::State::load();
        Some(Overlay::start(overlay::Options {
            point_seconds: config.point_seconds,
            visible_to_capture: args.visible_to_capture,
            accent: overlay::parse_color(&config.accent),
            caption: overlay::Caption {
                style: state.caption_style,
                size: state.caption_size,
            },
        })?)
    } else {
        None
    };
    let mut assistant = Assistant::new(config_path, config, overlay);
    assistant.sight = args.sight;
    if let Some(model) = &args.model {
        assistant.use_model(model)?;
    }
    Ok(assistant)
}

fn cmd_say(config: &Config, text: &str, out: Option<&std::path::Path>) -> Result<()> {
    let lang = guess_language(text);
    let c = &config.voice;
    let text = tts::speakable(text);
    let voice = match lang {
        Language::English => &c.english,
        Language::Spanish => &c.spanish,
    };
    let started = Instant::now();
    let wav = if c.engine.eq_ignore_ascii_case("kokoro") {
        let mut speaking = config.clone();
        speaking.voice.speak = true;
        let mut server = Server::kokoro(&speaking)
            .context("the Kokoro voice needs python and kokoro_models in [voice]")?;
        server.ensure_running()?;
        info!("Kokoro loaded in {} ms", started.elapsed().as_millis());
        let made = Instant::now();
        let kokoro = tts::Kokoro {
            url: server.base_url(),
            running: server.running().context("the Kokoro server ended")?,
        };
        let wav = tts::kokoro_wav(&kokoro, &text, lang, voice, c.speed)?;
        info!("said in {} ms", made.elapsed().as_millis());
        wav
    } else {
        tts::windows_wav(&text, lang, voice, c.speed)?
            .with_context(|| format!("Windows has no {lang:?} voice installed"))?
    };
    println!(
        "{} voice, {lang:?}: {} KB in {} ms",
        c.engine,
        wav.len() / 1024,
        started.elapsed().as_millis()
    );
    match out {
        Some(path) => std::fs::write(path, &wav)?,
        None => tts::play_and_wait(&wav),
    }
    Ok(())
}

fn cmd_cloud_status(config: &Config) -> Result<()> {
    let key = if claude::stored_key().is_some() {
        format!(
            "saved in the Credential Manager (\"{}\")",
            claude::CREDENTIAL
        )
    } else if std::env::var_os("ANTHROPIC_API_KEY").is_some() {
        "from ANTHROPIC_API_KEY".to_string()
    } else {
        "none: run `wayfinder-cli cloud key` and paste it".to_string()
    };
    println!("API key: {key}");
    let models: Vec<_> = config
        .model_choices()
        .into_iter()
        .filter(|m| m.is_claude())
        .collect();
    if models.is_empty() {
        println!("Claude models: none in the settings (a [[models]] entry with claude = \"…\")");
    }
    for m in &models {
        match m.prices().or_else(|| claude::known_prices(&m.claude)) {
            Some(p) => println!(
                "{} ({}): US${} in, US${} out per million tokens",
                m.name, m.claude, p.input, p.output
            ),
            None => println!("{} ({}): price unknown, it will not run", m.name, m.claude),
        }
    }
    for m in config.model_choices().iter().filter(|m| m.is_endpoint()) {
        let key = if endpoint::stored_key(&m.base_url).is_some() {
            "key saved"
        } else if endpoint::is_loopback(&m.base_url) {
            "on this PC, no key needed"
        } else {
            "no key: wayfinder-cli cloud key \"<model>\""
        };
        let cost = match m.prices() {
            Some(p) if !m.is_remote() => format!("free here (prices ignored: US${} in)", p.input),
            Some(p) => format!("US${} in, US${} out per million tokens", p.input, p.output),
            None if m.is_remote() => "price not set: not counted toward the limit".to_string(),
            None => "free, on this PC".to_string(),
        };
        println!(
            "{} ({} at {}): {key}; {cost}",
            m.name,
            m.api_model,
            endpoint::host(&m.base_url)
        );
    }
    let spend = claude::Spend::load()?;
    println!(
        "{}: US${:.5} of US${:.2} ({} answers, {} tokens in, {} out)",
        spend.month,
        spend.usd,
        config.claude.monthly_limit_usd,
        spend.requests,
        spend.input_tokens,
        spend.output_tokens
    );
    Ok(())
}

/// The `[[models]]` entry with an OpenAI-compatible endpoint whose name contains `name`.
fn endpoint_model(config: &Config, name: &str) -> Result<config::ModelChoice> {
    config
        .model_choices()
        .into_iter()
        .filter(|m| m.is_endpoint())
        .find(|m| m.name.to_lowercase().contains(&name.to_lowercase()))
        .with_context(|| {
            format!("no model with an endpoint (base_url) in the settings is called {name:?}")
        })
}

/// One short question, to check the key and see what an answer takes.
fn cmd_cloud_test(config: &Config, name: Option<&str>) -> Result<()> {
    let model = config
        .model_choices()
        .into_iter()
        .filter(|m| m.is_claude() || m.is_endpoint())
        .find(|m| name.is_none_or(|n| m.name.to_lowercase().contains(&n.to_lowercase())))
        .context(
            "no cloud model in the settings (a [[models]] entry with claude = \"…\" or base_url)",
        )?;
    const SYSTEM: &str = "You check that a connection works. Answer only with the JSON asked for.";
    const SCHEMA: &str =
        r#"{"type":"object","properties":{"reply":{"type":"string"}},"required":["reply"]}"#;
    let question = [
        serde_json::json!({ "type": "text", "text": "Say hello in Spanish, in five words or fewer." }),
    ];
    let started = Instant::now();
    let answer = if model.is_endpoint() {
        endpoint::Endpoint::new(&model, config.claude.monthly_limit_usd)?
            .ask(SYSTEM, &question, SCHEMA, 100)?
    } else {
        claude::Claude::new(
            &model.claude,
            model.prices(),
            config.claude.monthly_limit_usd,
        )?
        .ask(
            SYSTEM,
            &question,
            SCHEMA,
            false,
            100,
            &std::sync::atomic::AtomicBool::new(false),
        )?
    };
    println!(
        "{} answered in {} ms: {answer}",
        model.name,
        started.elapsed().as_millis()
    );
    let spend = claude::Spend::load()?;
    println!(
        "{}: US${:.5} of US${:.2}",
        spend.month, spend.usd, config.claude.monthly_limit_usd
    );
    Ok(())
}

/// The first-run setup in the terminal: what would be downloaded, and with `--yes` (or ids named
/// after `setup`), the downloads and the settings.
fn cmd_setup(config_path: &std::path::Path, args: &Args) -> Result<()> {
    use wayfinder::setup;
    let config = Config::load(config_path)?;
    let gpus = setup::gpus();
    let plan = setup::plan(&config, &gpus);
    match &plan.gpu {
        Some(g) => println!(
            "Graphics card: {} ({:?}, {} MB)",
            g.name, g.vendor, g.vram_mb
        ),
        None => println!("Graphics card: none found"),
    }
    if !plan.local_fits {
        println!(
            "The local screen model needs more of the card's memory than there is: a Claude model \
             or an endpoint is the better choice (it is still offered)."
        );
    }
    let mb = |b: u64| b as f64 / 1_048_576.0;
    let wanted: Vec<&str> = args.positional.iter().map(String::as_str).collect();
    let chosen: Vec<&setup::Item> = plan
        .items
        .iter()
        .filter(|i| {
            if wanted.is_empty() {
                i.chosen
            } else {
                wanted.contains(&i.download.id)
            }
        })
        .collect();
    for i in &plan.items {
        let mark = if chosen.iter().any(|c| c.download.id == i.download.id) {
            "download"
        } else if i.have.is_some() {
            "have"
        } else {
            "skip"
        };
        println!(
            "  [{mark:<8}] {:<16} {:>8.1} MB  {}{}",
            i.download.id,
            mb(i.download.size),
            i.download.label,
            i.have
                .as_ref()
                .map(|p| format!(" — {}", p.display()))
                .unwrap_or_default()
        );
    }
    // Others by id, beyond the plan (another Whisper or quantization).
    for id in &wanted {
        if !plan.items.iter().any(|i| i.download.id == *id) {
            let d = setup::by_id(id).with_context(|| format!("there is no download {id:?}"))?;
            println!(
                "  [download] {:<16} {:>8.1} MB  {}",
                d.id,
                mb(d.size),
                d.label
            );
        }
    }
    let downloads: Vec<&'static setup::Download> = if wanted.is_empty() {
        chosen.iter().map(|i| i.download).collect()
    } else {
        wanted
            .iter()
            .map(|id| setup::by_id(id).with_context(|| format!("there is no download {id:?}")))
            .collect::<Result<_>>()?
    };
    let total: u64 = downloads.iter().map(|d| d.size).sum();
    println!("To download: {:.1} MB", mb(total));
    if downloads.is_empty() {
        println!("Nothing is missing.");
        return Ok(());
    }
    if !args.yes && wanted.is_empty() {
        println!("Run `wayfinder-cli setup --yes` to download it, or name the ids to download.");
        return Ok(());
    }
    // The catalogue is still the Windows builds; it goes away in phase 4 (docs/LINUX.md).
    if !downloads.is_empty() {
        return wayfinder::platform::not_yet("setup");
    }
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let mut got = Vec::new();
    for d in downloads {
        let shown = std::cell::Cell::new(0u64);
        let progress = |done: u64, total: u64| {
            let percent = done * 100 / total.max(1);
            if percent != shown.get() {
                shown.set(percent);
                eprint!("\r{}: {percent}%   ", d.file);
            }
        };
        let path = setup::fetch(d, &progress, &cancel)?;
        eprintln!("\r{}: ready at {}", d.file, path.display());
        got.push((d.part, path));
    }
    let new = setup::with_paths(&config, &got);
    wayfinder::settings::write_config(config_path, &new)?;
    println!(
        "The settings now point at what was downloaded: {}",
        config_path.display()
    );
    Ok(())
}

fn cmd_ask(config_path: PathBuf, request: &str, args: &Args) -> Result<()> {
    let mut assistant = assistant(config_path, args)?;
    let window = target(args)?;
    let outcome = assistant.answer(request, window, &Flags::default());
    report(outcome, assistant)
}

fn cmd_listen(config_path: PathBuf, args: &Args) -> Result<()> {
    let mut assistant = assistant(config_path, args)?;
    let phase = |p: Phase| {
        if p != Phase::Idle {
            info!("{p:?}");
        }
    };
    for turn in 1..args.times.max(1) {
        let window = target(args)?;
        let outcome = assistant.ask(window, &Flags::default(), &phase, Mode::Teach);
        print_outcome(&outcome);
        info!("request {turn} done; next one in 2 s");
        std::thread::sleep(Duration::from_secs(2));
    }
    let window = target(args)?;
    let outcome = assistant.ask(window, &Flags::default(), &phase, Mode::Teach);
    report(outcome, assistant)
}

fn print_outcome(outcome: &Result<Outcome>) {
    match outcome {
        Ok(Outcome::Answered {
            request,
            reply,
            label,
            place,
            took,
            from_memory,
            correction,
            ..
        }) => println!(
            "\nrequest: {request}{}{}\n{reply}\n  label: {label}\n  where: {place}\n  total: {} ms",
            if *correction { "  (correction)" } else { "" },
            if *from_memory { "  (from memory)" } else { "" },
            took.as_millis()
        ),
        Ok(Outcome::Did {
            request,
            ending,
            steps,
            took,
            ..
        }) => {
            println!("\ntask: {request}");
            for (i, step) in steps.iter().enumerate() {
                println!("  {}. {}", i + 1, step.line);
            }
            println!("  {ending:?}\n  total: {:.1} s", took.as_secs_f32());
        }
        Ok(other) => println!("\n{other:?}"),
        Err(e) => eprintln!("error: {e:#}"),
    }
}

fn report(outcome: Result<Outcome>, mut assistant: Assistant) -> Result<()> {
    let overlay = assistant.take_overlay();
    let result = match outcome {
        Err(e) => Err(e),
        ok => {
            print_outcome(&ok);
            Ok(())
        }
    };
    if let Some(o) = overlay {
        o.finish();
    }
    result
}

#[derive(Deserialize)]
struct Questions {
    question: Vec<Question>,
}

#[derive(Deserialize)]
struct Question {
    /// Part of the window's title.
    window: String,
    ask: String,
    /// Names of the elements that count as right. A name also matches an element whose name
    /// ends with ". " and it, as Calculator's "There's no history yet. History".
    answer: Vec<String>,
}

fn matches(element: &str, wanted: &[String]) -> bool {
    let element = element.trim().to_lowercase();
    wanted.iter().any(|w| {
        let w = w.trim().to_lowercase();
        element == w || element.ends_with(&format!(". {w}"))
    })
}

/// Right when the mark's centre falls on an element with one of the wanted names. Screenshot
/// answers get a few pixels of slack, since small buttons are a handful of pixels wide.
fn is_right(mark: &Mark, wanted: &[Rect]) -> bool {
    let (x, y) = match mark {
        Mark::Area(r) => r.center(),
        Mark::Spot { x, y } => (*x, *y),
    };
    wanted
        .iter()
        .any(|r| x >= r.left - 4 && x <= r.right + 4 && y >= r.top - 4 && y <= r.bottom + 4)
}

fn cmd_bench(config: &Config, file: &str, sight: Sight) -> Result<()> {
    let text = std::fs::read_to_string(file).with_context(|| format!("reading {file}"))?;
    let questions: Questions = toml::from_str(&text).with_context(|| format!("in {file}"))?;
    let model = voice::chosen_model(config);
    let mut servers = Servers::new(config, &model);
    servers.llama.ensure_running()?;
    let brain = Brain::new(servers.llama.base_url(), &config.name);
    println!("{} — {:?}\n", model.name, sight);

    let (mut right, mut total_ms) = (0, 0u128);
    for q in &questions.question {
        let window = uia::find_window(&q.window)?;
        // Every element, to know where the right ones are.
        let all = uia::snapshot(window.clone(), 2000)?;
        let wanted: Vec<Rect> = all
            .elements
            .iter()
            .filter(|e| matches(&e.name, &q.answer))
            .map(|e| e.rect)
            .collect();
        if wanted.is_empty() {
            bail!("no element in \"{}\" is named {:?}", window.title, q.answer);
        }
        let started = Instant::now();
        let mut question = teach::Question::new(&q.ask, guess_language(&q.ask));
        question.sight = sight;
        let found = teach::find(&brain, config, &question, window, &mut || Ok(true))?
            .context("cancelled")?;
        let ms = started.elapsed().as_millis();
        total_ms += ms;
        let ok = found.mark.as_ref().is_some_and(|m| is_right(m, &wanted));
        right += ok as usize;
        let place: String = found.place.chars().take(60).collect();
        println!(
            "{:<4}{:>6} ms  {:<48} {place}",
            if ok { "OK" } else { "BAD" },
            ms,
            q.ask
        );
    }
    let n = questions.question.len().max(1);
    println!("\nscore {right}/{n}   average {} ms", total_ms / n as u128);
    Ok(())
}

/// The configured wake words and the feature models, downloaded if needed.
fn wake_detector(config: &Config) -> Result<wake::Detector> {
    let dir = wake::folder()?;
    wake::ensure_feature_models(&dir)?;
    let models = std::sync::Arc::new(wake::FeatureModels::load(&dir)?);
    let words = config
        .wake
        .words
        .iter()
        .map(|w| wake::Word::find(w))
        .collect::<Result<Vec<_>>>()?;
    if words.is_empty() {
        bail!("no wake words in the settings ([wake] words)");
    }
    Ok(wake::Detector::new(models, words))
}

fn cmd_wake_test(config: &Config, files: &[String]) -> Result<()> {
    if files.is_empty() {
        bail!("wake test needs one or more WAV files");
    }
    let mut detector = wake_detector(config)?;
    for file in files {
        detector.reset();
        let (samples, rate) = audio::read_wav(std::path::Path::new(file))?;
        let sound = audio::to_16k(&samples, rate);
        let mut peaks = vec![0.0f32; detector.words.len()];
        let mut heard = Vec::new();
        let started = Instant::now();
        for (i, piece) in sound.chunks(wake::CHUNK).enumerate() {
            let trace = std::env::var_os("WAYFINDER_WAKE_TRACE").is_some();
            if let Some(h) = detector.feed(piece, |scores| {
                if trace {
                    println!("  step {scores:?}");
                }
                for (p, s) in peaks.iter_mut().zip(scores) {
                    *p = p.max(*s);
                }
            })? {
                let at = ((i + 1) * wake::CHUNK) as f32 / audio::RATE as f32;
                heard.push(format!(
                    "{:.2} s «{}» ({:.2})",
                    at, detector.words[h.word].phrase, h.score
                ));
            }
        }
        let seconds = sound.len() as f32 / audio::RATE as f32;
        println!(
            "{file}: {seconds:.1} s in {} ms",
            started.elapsed().as_millis()
        );
        for (w, p) in detector.words.iter().zip(&peaks) {
            println!(
                "  «{}»: highest score {p:.3} (wakes at {:.2})",
                w.phrase, w.threshold
            );
        }
        if heard.is_empty() {
            println!("  heard no name");
        }
        for h in heard {
            println!("  heard at {h}");
        }
    }
    Ok(())
}

fn cmd_wake_listen(config: &Config) -> Result<()> {
    let mut detector = wake_detector(config)?;
    let mut recorder = audio::Recorder::start(&config.microphone)?;
    let mut resampler = audio::Resampler::new(recorder.rate());
    let names: Vec<&str> = detector.words.iter().map(|w| w.phrase.as_str()).collect();
    println!(
        "Listening for {} (Ctrl+C to stop). The line shows the highest score of each second.",
        names.join(", ")
    );
    let mut peaks = vec![0.0f32; detector.words.len()];
    let mut tick = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(40));
        let sound = resampler.push(&recorder.drain());
        if let Some(h) = detector.feed(&sound, |scores| {
            for (p, s) in peaks.iter_mut().zip(scores) {
                *p = p.max(*s);
            }
        })? {
            println!(
                "\n>>> heard «{}» ({:.2})",
                detector.words[h.word].phrase, h.score
            );
        }
        if tick.elapsed() >= Duration::from_secs(1) {
            let line: Vec<String> = detector
                .words
                .iter()
                .zip(&peaks)
                .map(|(w, p)| format!("{} {p:.2}", w.name))
                .collect();
            print!("\r{}   ", line.join("  "));
            use std::io::Write;
            let _ = std::io::stdout().flush();
            peaks.iter_mut().for_each(|p| *p = 0.0);
            tick = Instant::now();
        }
    }
}

fn cmd_wake_record(config: &Config, name: &str, count: usize) -> Result<()> {
    use std::io::Write;
    let key = name.trim().to_lowercase();
    let dir = wake::folder()?.join("samples").join(&key);
    std::fs::create_dir_all(&dir)?;
    let phrase = wake::display_name(&key);
    let first = (1..)
        .find(|i| !dir.join(format!("wake-{i:02}.wav")).exists())
        .unwrap_or(1);
    let enter = || {
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    };
    println!(
        "Recording your voice for «{phrase}» into {}.\nIt stays on this computer: only train/wake.py reads it.\n",
        dir.display()
    );
    println!(
        "1/3  Say «{phrase}» {count} times, once at each prompt. Vary it: nearer and farther from \
         the microphone, louder and softer, faster and slower. Press Enter to start."
    );
    enter();
    let mut i = 0;
    while i < count {
        print!("  [{}/{count}] say it now… ", i + 1);
        let _ = std::io::stdout().flush();
        match record_once(&config.microphone)? {
            Some(sound) => {
                let file = dir.join(format!("wake-{:02}.wav", first + i));
                std::fs::write(&file, audio::wav(&sound))?;
                println!("ok ({:.1} s)", sound.len() as f32 / audio::RATE as f32);
                i += 1;
                std::thread::sleep(Duration::from_millis(400));
            }
            None => println!("heard nothing; again"),
        }
    }
    println!(
        "\n2/3  Now talk normally for 40 seconds without saying «{phrase}»: read something \
         aloud, describe your day. Press Enter to start."
    );
    enter();
    let talk = record_for(&config.microphone, Duration::from_secs(40))?;
    std::fs::write(next_file(&dir, "talk"), audio::wav(&talk))?;
    println!(
        "\n3/3  Last: 15 seconds of the room as it usually sounds, without talking. Press Enter \
         to start."
    );
    enter();
    let room = record_for(&config.microphone, Duration::from_secs(15))?;
    std::fs::write(next_file(&dir, "room"), audio::wav(&room))?;
    println!(
        "\nDone. Train the model with your voice (it replaces the built-in one, if any):\n  \
         python train/wake.py --phrase \"{phrase}\" --name {key} --samples \"{}\"",
        dir.display()
    );
    Ok(())
}

fn next_file(dir: &std::path::Path, stem: &str) -> PathBuf {
    (1..)
        .map(|i| dir.join(format!("{stem}-{i:02}.wav")))
        .find(|p| !p.exists())
        .unwrap()
}

/// One utterance, 16 kHz, with a quarter second around it; `None` when nothing was said.
fn record_once(microphone: &str) -> Result<Option<Vec<f32>>> {
    let mut recorder = audio::Recorder::start(microphone)?;
    let rate = recorder.rate();
    let mut vad = audio::Vad::new(rate, Duration::from_millis(500));
    let mut recorded = Vec::new();
    let started = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(40));
        let chunk = recorder.drain();
        recorded.extend_from_slice(&chunk);
        match vad.feed(&chunk) {
            audio::Voice::Done => break,
            audio::Voice::Waiting if started.elapsed() > Duration::from_secs(5) => {
                return Ok(None);
            }
            _ if started.elapsed() > Duration::from_secs(6) => break,
            _ => {}
        }
    }
    let Some(start) = vad.speech_start() else {
        return Ok(None);
    };
    let margin = rate as usize / 4;
    let from = start.saturating_sub(margin);
    // The detector ends after half a second of silence: keep a quarter of it.
    let end = recorded.len().saturating_sub(rate as usize / 4).max(from);
    Ok(Some(audio::to_16k(&recorded[from..end], rate)))
}

fn record_for(microphone: &str, length: Duration) -> Result<Vec<f32>> {
    let mut recorder = audio::Recorder::start(microphone)?;
    let rate = recorder.rate();
    let mut recorded = Vec::new();
    let started = Instant::now();
    while started.elapsed() < length {
        std::thread::sleep(Duration::from_millis(100));
        recorded.extend_from_slice(&recorder.drain());
        print!(
            "\r  {:>2} s",
            (length - started.elapsed().min(length)).as_secs()
        );
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }
    println!("\r  ok    ");
    Ok(audio::to_16k(&recorded, rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_take_the_command_options_and_the_rest() {
        let args = parse_args(
            ["ask", "where", "is", "it", "--delay", "0.5", "--screenshot"]
                .map(String::from)
                .to_vec(),
        )
        .unwrap();
        assert_eq!(args.command, "ask");
        assert_eq!(args.positional.join(" "), "where is it");
        assert_eq!(args.delay, Duration::from_millis(500));
        assert_eq!(args.sight, Sight::Screenshot);
    }

    #[test]
    fn a_rectangle_is_read_as_place_and_size() {
        let r = parse_rect("10, -5,100,40").unwrap();
        assert_eq!((r.left, r.top, r.right, r.bottom), (10, -5, 110, 35));
        for bad in ["", "1,2,3", "1,2,0,4", "a,b,c,d", "0,0,99999,1"] {
            assert!(parse_rect(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn answers_match_whole_names() {
        let wanted = vec!["Fill".to_string(), "History".to_string()];
        assert!(matches("Fill", &wanted));
        assert!(!matches("Shape fill", &wanted));
        assert!(matches("There’s no history yet. History", &wanted));
    }

    #[test]
    fn a_point_on_the_element_is_right() {
        let button = Rect {
            left: 100,
            top: 100,
            right: 120,
            bottom: 120,
        };
        assert!(is_right(&Mark::Spot { x: 122, y: 110 }, &[button]));
        assert!(!is_right(&Mark::Spot { x: 130, y: 110 }, &[button]));
        assert!(is_right(&Mark::Area(button), &[button]));
    }
}
