//! The two model servers, `llama-server` and `whisper-server`, as child processes.
//!
//! They stay loaded between requests so answers are fast, and stop after `idle_unload_minutes`
//! without use to give the VRAM and RAM back. The kernel kills them
//! when Wayfinder ends, so they never outlive it, even after a crash.
//!
//! They receive screenshots and what the microphone hears, so a port already in use is looked at
//! first: a server of the same program (another Wayfinder's, or one started by hand) is used as it
//! is, for as long as it is there, and anything else is an error.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use log::{info, warn};
use ureq::config::ConfigBuilder;
use ureq::typestate::AgentScope;

use crate::config::{Config, FlashAttention, ModelChoice, data_dir};
use crate::platform::process::{self, listener, parent};
use crate::uia;

const READY_TIMEOUT: Duration = Duration::from_secs(180);

/// A running server, for another thread to know whether to go on waiting for it.
#[derive(Debug, Clone)]
pub struct Running {
    pid: u32,
    port: u16,
    /// `None` for a server this Wayfinder did not start, which runs while it has the port.
    process: Option<process::Handle>,
    /// When it was started, until it is known to have loaded.
    pub loading_since: Option<Instant>,
}

impl Running {
    /// A server this Wayfinder started. Fails when it has just ended.
    pub fn started(
        child: &Child,
        port: u16,
        loading_since: Option<Instant>,
    ) -> std::io::Result<Self> {
        Ok(Self {
            pid: child.id(),
            port,
            process: Some(process::Handle::open(child.id())?),
            loading_since,
        })
    }

    /// One that was already on the port, of process `pid`.
    pub fn adopted(pid: u32, port: u16, loading_since: Option<Instant>) -> Self {
        Self {
            pid,
            port,
            process: None,
            loading_since,
        }
    }

    /// Whether it has not ended.
    pub fn still(&self) -> bool {
        match &self.process {
            Some(process) => process.running(),
            None => listener(self.port) == Some(self.pid),
        }
    }

    /// Whether what answers on its port is this server (or the child a virtual environment's
    /// Python starts), and not a program that took the port while it was starting. One that is not
    /// in the table (it listens on IPv6 and answers here too) is not this one.
    pub fn has_its_port(&self) -> bool {
        listener(self.port).is_some_and(|pid| pid == self.pid || parent(pid) == Some(self.pid))
    }
}

/// One server: how to start it and, while it runs, its process.
pub struct Server {
    pub name: &'static str,
    exe: PathBuf,
    args: Vec<String>,
    pub port: u16,
    health_path: &'static str,
    child: Option<Child>,
    /// When the running child was started; `None` once it has answered its health check.
    loading_since: Option<Instant>,
    /// The process of a server on the port that this Wayfinder did not start: used as it is,
    /// never stopped.
    adopted: Option<u32>,
}

impl Server {
    pub fn llama(config: &Config, model: &ModelChoice) -> Self {
        let c = &config.llama;
        let mut args = vec![
            "-m".into(),
            model.model.display().to_string(),
            "--mmproj".into(),
            model.mmproj.display().to_string(),
            "-ngl".into(),
            "999".into(),
            "-c".into(),
            c.context.to_string(),
            "-np".into(),
            "1".into(),
            // Qwen-VL models (Holo's base) point badly with fewer image tokens than this, which a
            // small window would otherwise give.
            "--image-min-tokens".into(),
            "1024".into(),
            // Read the model straight into VRAM. The default (memory-mapping the file) leaves the
            // whole file in RAM as well: measured with a 4 GB model, 2.4 GB of working set with
            // mmap against 0.76 GB this way, and a load in 14 s instead of 25 s.
            "--load-mode".into(),
            "dio".into(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            c.port.to_string(),
        ];
        match c.flash_attention {
            FlashAttention::Auto => {}
            FlashAttention::On => args.extend(["--flash-attn".into(), "on".into()]),
            FlashAttention::Off => args.extend(["--flash-attn".into(), "off".into()]),
        }
        args.extend(c.extra_args.iter().cloned());
        args.extend(model.extra_args.iter().cloned());
        Self::new("llama-server", c.server.clone(), args, c.port)
    }

    pub fn whisper(config: &Config) -> Self {
        let c = &config.whisper;
        let mut args = vec![
            "-m".into(),
            c.model.display().to_string(),
            "-l".into(),
            "auto".into(),
            // Only the detected language is needed, not the probability of every other one.
            "-nlp".into(),
            // Whisper encodes 30 s of audio for every request, however short. A request lasts
            // at most `max_listen_seconds`, so the encoder is told to look at that much: measured
            // with large-v3-turbo, 0.85 s per request instead of 1.7 s. Much less than 15 s
            // makes Whisper repeat itself.
            "-ac".into(),
            audio_context(config.max_listen_seconds).to_string(),
            "--host".into(),
            "127.0.0.1".into(),
            "--port".into(),
            c.port.to_string(),
        ];
        args.extend(c.extra_args.iter().cloned());
        Self::new("whisper-server", c.server.clone(), args, c.port)
    }

    /// The Kokoro voice's server, when the settings use it (see `tts`).
    pub fn kokoro(config: &Config) -> Option<Self> {
        let c = &config.voice;
        // A voice picked in the menu is said by this server whatever the settings' engine.
        let state = crate::config::State::load();
        let picked = !state.voice_es.is_empty() || !state.voice_en.is_empty();
        if !(c.uses_kokoro() || (c.speak && picked)) {
            return None;
        }
        let script = match crate::tts::kokoro_script() {
            Ok(path) => path,
            Err(e) => {
                log::warn!("no Kokoro voice: {e:#}");
                return None;
            }
        };
        let args = vec![
            // Isolated: nothing next to the script or in the user's site-packages is imported.
            "-I".into(),
            script.display().to_string(),
            "--models".into(),
            c.kokoro_models.display().to_string(),
            "--port".into(),
            c.port.to_string(),
            "--threads".into(),
            c.threads.max(1).to_string(),
        ];
        Some(Self::new("kokoro", c.python.clone(), args, c.port))
    }

    fn new(name: &'static str, exe: PathBuf, args: Vec<String>, port: u16) -> Self {
        Self {
            name,
            exe,
            args,
            port,
            health_path: "/health",
            child: None,
            loading_since: None,
            adopted: None,
        }
    }

    /// Whether this server would run the same program with the same arguments as `other`.
    pub fn same_as(&self, other: &Server) -> bool {
        self.exe == other.exe && self.args == other.args && self.port == other.port
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    pub fn is_running(&mut self) -> bool {
        if let Some(pid) = self.adopted {
            // Nothing tells when it closes, so each request looks.
            if listener(self.port) == Some(pid) {
                return true;
            }
            info!("the {} started elsewhere is gone", self.name);
            self.adopted = None;
            self.loading_since = None;
        }
        match &mut self.child {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// The running server, to follow from another thread; `None` when it was not started or it
    /// ended.
    pub fn running(&self) -> Option<Running> {
        let running = match (self.adopted, &self.child) {
            (Some(pid), _) => Running::adopted(pid, self.port, self.loading_since),
            (None, Some(child)) => Running::started(child, self.port, self.loading_since).ok()?,
            (None, None) => return None,
        };
        running.still().then_some(running)
    }

    /// Running and answering requests.
    pub fn is_ready(&mut self) -> bool {
        self.is_running() && self.loading_since.is_none()
    }

    /// Starts the server and waits until it answers its health check.
    pub fn ensure_running(&mut self) -> Result<()> {
        self.start()?;
        self.wait_ready(&AtomicBool::new(false)).map(|_| ())
    }

    /// Starts the server if it is not running, without waiting for it to load: the model loads
    /// while the user is still talking.
    pub fn start(&mut self) -> Result<()> {
        if self.is_running() {
            return Ok(());
        }
        if let Some(pid) = listener(self.port) {
            if !self.is_its_program(pid) {
                bail!("{}", self.port_taken(pid));
            }
            warn!(
                "a {} that Wayfinder did not start is already on port {}: using it as it is",
                self.name, self.port
            );
            self.adopted = Some(pid);
            // It may be loading still.
            self.loading_since = (!healthy(&self.base_url(), self.health_path)).then(Instant::now);
            return Ok(());
        }
        let log_dir = data_dir()?.join("logs");
        std::fs::create_dir_all(&log_dir)?;
        let log = File::create(log_dir.join(format!("{}.log", self.name)))?;
        let mut command = Command::new(&self.exe);
        command
            .args(&self.args)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        process::end_with_us(&mut command);
        let child = command
            .spawn()
            .with_context(|| format!("starting {}", self.exe.display()))?;
        self.child = Some(child);
        self.loading_since = Some(Instant::now());
        info!("{} starting", self.name);
        Ok(())
    }

    /// Waits until the server answers its health check, starting it first if needed. Returns
    /// `false` when `cancel` was set before that.
    pub fn wait_ready(&mut self, cancel: &AtomicBool) -> Result<bool> {
        self.start()?;
        let Some(started) = self.loading_since else {
            return Ok(true);
        };
        while started.elapsed() < READY_TIMEOUT {
            if cancel.load(Ordering::Relaxed) {
                return Ok(false);
            }
            if !self.is_running() {
                self.child = None;
                self.loading_since = None;
                bail!(
                    "{} exited while loading; see {}",
                    self.name,
                    data_dir()?
                        .join("logs")
                        .join(format!("{}.log", self.name))
                        .display()
                );
            }
            if healthy(&self.base_url(), self.health_path) {
                // Another program may have taken the port while this one was starting. One that is
                // not in the table (it listens on IPv6 and answers here too) is not this one.
                let pid = listener(self.port).unwrap_or(0);
                if let Some(child) = &self.child
                    && pid != child.id()
                    && parent(pid) != Some(child.id())
                {
                    let taken = self.port_taken(pid);
                    self.stop();
                    bail!("{taken}");
                }
                info!(
                    "{} ready in {:.1} s",
                    self.name,
                    started.elapsed().as_secs_f32()
                );
                self.loading_since = None;
                return Ok(true);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        self.stop();
        bail!(
            "{} did not become ready in {} s",
            self.name,
            READY_TIMEOUT.as_secs()
        )
    }

    pub fn stop(&mut self) {
        self.loading_since = None;
        self.adopted = None;
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
            info!("{} stopped", self.name);
        }
    }
}

impl Server {
    /// Whether process `pid` runs this server's program. Python in a virtual environment starts
    /// the real one as a child, so its parent counts too.
    fn is_its_program(&self, pid: u32) -> bool {
        let is =
            |pid| uia::process_path(pid).is_ok_and(|path| same_file(Path::new(&path), &self.exe));
        is(pid) || parent(pid).is_some_and(is)
    }

    fn port_taken(&self, pid: u32) -> String {
        format!(
            "port {}, which {} needs, is taken by {}: close it, or set another port in the \
             settings",
            self.port,
            self.name,
            uia::process_name(pid).unwrap_or_else(|_| "another program".into())
        )
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// How requests to a server on this PC start: never through a proxy. ureq takes one from
/// `HTTP_PROXY` and its like for every address, this PC's own too: a remote proxy cannot reach
/// it, and one here would see the screenshots and the audio.
pub(crate) fn local_agent() -> ConfigBuilder<AgentScope> {
    ureq::Agent::config_builder().proxy(None)
}

fn healthy(base: &str, path: &str) -> bool {
    let agent: ureq::Agent = local_agent()
        .timeout_global(Some(Duration::from_millis(800)))
        .http_status_as_error(false)
        .build()
        .into();
    matches!(agent.get(format!("{base}{path}")).call(), Ok(r) if r.status() == 200)
}

/// Whether both paths are the same file, however they are written.
fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Both servers plus the idle clock that unloads them.
pub struct Servers {
    pub llama: Server,
    pub whisper: Server,
    /// The Kokoro voice, when spoken answers use it.
    pub kokoro: Option<Server>,
    last_used: Instant,
    idle_limit: Option<Duration>,
}

impl Servers {
    pub fn new(config: &Config, model: &ModelChoice) -> Self {
        Self {
            llama: Server::llama(config, model),
            whisper: Server::whisper(config),
            kokoro: Server::kokoro(config),
            last_used: Instant::now(),
            idle_limit: idle_limit(config),
        }
    }

    /// Takes a changed config or another model: a server whose program or arguments changed is
    /// stopped, and starts again with the new ones on the next request.
    pub fn reconfigure(&mut self, config: &Config, model: &ModelChoice) {
        let llama = Server::llama(config, model);
        if !self.llama.same_as(&llama) {
            self.llama.stop();
            self.llama = llama;
        }
        let whisper = Server::whisper(config);
        if !self.whisper.same_as(&whisper) {
            self.whisper.stop();
            self.whisper = whisper;
        }
        let kokoro = Server::kokoro(config);
        let same = match (&self.kokoro, &kokoro) {
            (Some(a), Some(b)) => a.same_as(b),
            (None, None) => true,
            _ => false,
        };
        if !same {
            if let Some(old) = &mut self.kokoro {
                old.stop();
            }
            self.kokoro = kokoro;
        }
        self.idle_limit = idle_limit(config);
    }

    /// Whether either model is in memory, or loading.
    pub fn any_running(&mut self) -> bool {
        self.llama.is_running()
            || self.whisper.is_running()
            || self.kokoro.as_mut().is_some_and(|k| k.is_running())
    }

    /// Stops every server now.
    pub fn unload(&mut self) {
        self.llama.stop();
        self.whisper.stop();
        if let Some(k) = &mut self.kokoro {
            k.stop();
        }
    }

    /// Marks a request: the idle clock starts again.
    pub fn touch(&mut self) {
        self.last_used = Instant::now();
    }

    /// Stops both servers when nothing has used them for `idle_unload_minutes`. Returns whether
    /// it stopped anything.
    pub fn unload_if_idle(&mut self) -> bool {
        let Some(limit) = self.idle_limit else {
            return false;
        };
        if self.last_used.elapsed() < limit {
            return false;
        }
        let was_running = self.any_running();
        if was_running {
            info!(
                "unloading the models after {} min without use",
                limit.as_secs() / 60
            );
            self.unload();
        }
        was_running
    }
}

/// Whisper's audio context for requests up to `seconds` long, plus a second of margin: 50
/// frames per second, rounded up to a multiple of 64, between 15 s and the full 30 s.
pub fn audio_context(seconds: u64) -> u32 {
    let frames = ((seconds.clamp(2, 30) + 1) * 50) as u32;
    frames.div_ceil(64).saturating_mul(64).clamp(768, 1500)
}

fn idle_limit(config: &Config) -> Option<Duration> {
    match config.idle_unload_minutes {
        0 => None,
        m => Some(Duration::from_secs(m * 60)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A server of this test's own program on `port`: whatever listens there in this process is
    /// taken for one of its kind.
    fn of_this_program(port: u16) -> Server {
        Server::new(
            "test-server",
            std::env::current_exe().unwrap(),
            Vec::new(),
            port,
        )
    }

    /// A program that only waits, started by this process.
    fn waiting() -> Child {
        Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn servers_on_this_pc_are_not_asked_through_a_proxy() {
        // ureq reads the proxy from the environment: this test's program runs again with one set
        // where nothing listens, for the test below alone.
        let nowhere = "http://127.0.0.1:1";
        let run = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact"])
            .arg("servers::tests::asks_each_server_with_a_proxy_set")
            .env("ALL_PROXY", nowhere)
            .env("HTTP_PROXY", nowhere)
            .env("HTTPS_PROXY", nowhere)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&run.stdout);
        assert!(run.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
    }

    #[test]
    #[ignore = "run by the test above, with a proxy set"]
    fn asks_each_server_with_a_proxy_set() {
        let reply = r#"{"reply":"ok"}"#;
        let url = crate::stub::serve(move |asked, out| {
            let body = if asked.head.starts_with("post /v1/chat/completions") {
                serde_json::json!({ "choices": [{ "message": { "content": reply } }] }).to_string()
            } else if asked.head.starts_with("post /inference") {
                r#"{"text":"hello there","language":"english"}"#.to_string()
            } else {
                "{}".to_string()
            };
            crate::stub::json(out, 200, &body);
        });
        assert!(ureq::get(&url).call().is_err(), "the proxy is not set");
        assert!(healthy(&url, "/health"));
        let english = crate::brain::Language::English;
        let heard = crate::speech::transcribe(&url, &[], &[], english).unwrap();
        assert_eq!(heard.text, "hello there");
        let port = url.rsplit(':').next().unwrap().parse().unwrap();
        let kokoro = crate::tts::Kokoro {
            url: url.clone(),
            running: Running::adopted(std::process::id(), port, None),
        };
        assert!(crate::tts::kokoro_wav(&kokoro, "hello", english, "", 1.0).is_ok());
        let window = crate::uia::ForegroundWindow {
            hwnd: 1,
            title: "Notes".into(),
            process: "notes.exe".into(),
            app: "notes.exe".into(),
            rect: crate::uia::Rect {
                left: 0,
                top: 0,
                right: 1,
                bottom: 1,
            },
            aliases: Vec::new(),
        };
        let snapshot = crate::uia::UiSnapshot {
            values: Vec::new(),
            unread: Vec::new(),
            window,
            total: 0,
            took_ms: 0,
            elements: Vec::new(),
        };
        let words = crate::brain::Brain::new(url.clone(), "Wayfinder")
            .answer_in_words("Read it", english, &snapshot, None, &[])
            .unwrap();
        assert_eq!(words.reply, "ok");
        let endpoint = ModelChoice {
            name: "Here".into(),
            base_url: format!("{url}/v1"),
            api_model: "m".into(),
            ..ModelChoice::default()
        };
        let answer = crate::endpoint::Endpoint::new(&endpoint, 5.0)
            .unwrap()
            .ask("s", &[], "{}", 100)
            .unwrap();
        assert_eq!(answer, reply);
    }

    #[test]
    fn the_program_on_a_port_is_found() {
        let open = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = open.local_addr().unwrap().port();
        assert_eq!(listener(port), Some(std::process::id()));
        drop(open);
        assert_eq!(listener(port), None);
        let everywhere = TcpListener::bind("0.0.0.0:0").unwrap();
        let port = everywhere.local_addr().unwrap().port();
        assert_eq!(listener(port), Some(std::process::id()));

        let mut child = waiting();
        assert_eq!(parent(child.id()), Some(std::process::id()));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn a_server_of_the_same_program_is_used_while_it_is_there() {
        let url = crate::stub::serve(|_, out| crate::stub::json(out, 200, "{}"));
        let port = url.rsplit(':').next().unwrap().parse().unwrap();
        let mut server = of_this_program(port);
        server.ensure_running().unwrap();
        assert!(server.is_ready() && server.child.is_none());

        // It closes: the next request finds out.
        let open = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut server = of_this_program(open.local_addr().unwrap().port());
        server.adopted = Some(std::process::id());
        assert!(server.is_running());
        drop(open);
        assert!(!server.is_running() && server.adopted.is_none());
    }

    #[test]
    fn another_program_on_the_port_gets_nothing() {
        let asked = std::sync::Arc::new(AtomicBool::new(false));
        let seen = asked.clone();
        let url = crate::stub::serve(move |_, out| {
            seen.store(true, Ordering::Relaxed);
            crate::stub::json(out, 200, "{}");
        });
        let port: u16 = url.rsplit(':').next().unwrap().parse().unwrap();
        let mut server = of_this_program(port);
        server.exe = PathBuf::from("/bin/true");
        let error = server.ensure_running().unwrap_err().to_string();
        assert!(error.contains(&port.to_string()), "{error}");
        assert!(error.contains("is taken by"), "{error}");
        assert!(server.child.is_none() && server.adopted.is_none());
        assert!(!asked.load(Ordering::Relaxed));

        // It took the port while Wayfinder's own (here, a program that only waits) was starting.
        let mut server = of_this_program(port);
        server.child = Some(waiting());
        server.loading_since = Some(Instant::now());
        let error = server.ensure_running().unwrap_err().to_string();
        assert!(error.contains("is taken by"), "{error}");
        assert!(server.child.is_none());
    }

    #[test]
    fn the_audio_context_covers_the_longest_request() {
        assert_eq!(audio_context(15), 832);
        assert_eq!(audio_context(5), 768);
        assert_eq!(audio_context(60), 1500);
    }

    #[test]
    fn flash_attention_is_passed_only_when_chosen() {
        let mut config = Config::default();
        let model = ModelChoice::default();
        let fa = |s: &Server| {
            s.args
                .iter()
                .position(|a| a == "--flash-attn")
                .map(|i| s.args[i + 1].clone())
        };
        assert_eq!(fa(&Server::llama(&config, &model)), None);
        config.llama.flash_attention = FlashAttention::Off;
        assert_eq!(fa(&Server::llama(&config, &model)).as_deref(), Some("off"));
        config.llama.flash_attention = FlashAttention::On;
        assert_eq!(fa(&Server::llama(&config, &model)).as_deref(), Some("on"));
        let parsed: Config = toml::from_str("[llama]\nflash_attention = \"off\"\n").unwrap();
        assert_eq!(parsed.llama.flash_attention, FlashAttention::Off);
    }
}
