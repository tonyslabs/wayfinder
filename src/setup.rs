//! The first-run setup: the programs and models Wayfinder needs on this PC, downloaded from their
//! makers' own releases, checked against a SHA-256 pinned here, and written into the settings.
//! `wayfinder-cli setup` runs it in the terminal; the settings window's Setup section shows it
//! when something is missing.
//!
//! - **What is pinned.** Each download is one exact file: a release of llama.cpp or whisper.cpp
//!   on GitHub, or a model at one commit of its Hugging Face repository, with its size and
//!   SHA-256. A file that does not match is deleted, not used. A new version comes with a new
//!   Wayfinder.
//! - **What is chosen.** The graphics card and its memory (DXGI) decide: llama.cpp's Vulkan build
//!   runs the screen model on any card; Whisper runs on an NVIDIA card with whisper.cpp's CUDA
//!   build, and otherwise on the processor, with the smaller quantized model, since whisper.cpp
//!   publishes no Vulkan build for Windows. The screen model is Holo3.1-4B, quantized to fit the
//!   memory left; with too little, a cloud model is the better choice and the local one is only
//!   offered.
//! - **Where.** Programs go to `%LOCALAPPDATA%\wayfinder\tools\`, models to `…\models\`. A
//!   download cut short goes on from where it stopped (`.part`), and a path already set by hand
//!   that exists is left alone.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use log::info;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::config::{Config, ModelChoice, data_dir};

// ---------------------------------------------------------------------------------------------
// The graphics card

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Vendor {
    Nvidia,
    Amd,
    Intel,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Gpu {
    pub name: String,
    pub vendor: Vendor,
    /// Its own memory, in MB.
    pub vram_mb: u64,
}

/// The graphics cards of this PC, the one with the most memory first. Not read yet on Linux:
/// none, so the setup offers what needs no card.
pub fn gpus() -> Vec<Gpu> {
    Vec::new()
}

// ---------------------------------------------------------------------------------------------
// What can be downloaded

/// What a download is for, and the setting it fills.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Part {
    /// `llama-server` (`[llama] server`).
    ScreenServer,
    /// The screen model's GGUF.
    ScreenModel,
    /// Its vision projector (`mmproj`).
    Projector,
    /// `whisper-server` (`[whisper] server`).
    SpeechServer,
    /// The Whisper model (`[whisper] model`).
    SpeechModel,
}

/// One exact file, from its maker.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Download {
    pub id: &'static str,
    pub part: Part,
    /// What it is, in a few words.
    pub label: &'static str,
    pub file: &'static str,
    pub url: &'static str,
    pub sha256: &'static str,
    pub size: u64,
    /// A zip, unpacked into this folder of `tools\`, with this program somewhere in it.
    pub unzip: Option<(&'static str, &'static str)>,
}

pub const LLAMA_VULKAN: Download = Download {
    id: "llama-vulkan",
    part: Part::ScreenServer,
    label: "llama.cpp b13368 (Vulkan)",
    file: "llama-b13368-bin-win-vulkan-x64.zip",
    url: "https://github.com/ggml-org/llama.cpp/releases/download/b13368/llama-b13368-bin-win-vulkan-x64.zip",
    sha256: "77549767d85ad0fa04d8c5823394baad7b24ee032e2f444b065c65d51e125a07",
    size: 30_696_248,
    unzip: Some(("llama.cpp-b13368-vulkan", "llama-server.exe")),
};

pub const WHISPER_CPU: Download = Download {
    id: "whisper-cpu",
    part: Part::SpeechServer,
    label: "whisper.cpp b5907 (processor)",
    file: "whisper-bin-x64.zip",
    url: "https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-bin-x64.zip",
    sha256: "ecca07b277d943e9b9f4712856a144b857271a6b333104e511e1988e80db582b",
    size: 9_168_428,
    unzip: Some(("whisper.cpp-b5907-cpu", "whisper-server.exe")),
};

pub const WHISPER_CUDA: Download = Download {
    id: "whisper-cuda",
    part: Part::SpeechServer,
    label: "whisper.cpp b5907 (NVIDIA CUDA 12.4)",
    file: "whisper-bin-win-cuda-12.4.0-x64.zip",
    url: "https://github.com/ggml-org/whisper.cpp/releases/download/b5907/whisper-bin-win-cuda-12.4.0-x64.zip",
    sha256: "34f872ce724ca1ff0a4afca481853e5ee74250f8cb22153e499f953562846039",
    size: 735_571_214,
    unzip: Some(("whisper.cpp-b5907-cuda", "whisper-server.exe")),
};

pub const HOLO_Q6: Download = Download {
    id: "holo-q6",
    part: Part::ScreenModel,
    label: "Holo3.1-4B, Q6_K",
    file: "Holo-3.1-4B.Q6_K.gguf",
    url: "https://huggingface.co/mradermacher/Holo-3.1-4B-GGUF/resolve/72283b3ae666b79a6408dfa69d8b38643dac7fa8/Holo-3.1-4B.Q6_K.gguf",
    sha256: "a6598074eab4ca77f6e2452f2dc6a0a545ab890dbb7fd9fbcc99ee3426b0754d",
    size: 3_985_528_864,
    unzip: None,
};

pub const HOLO_Q4: Download = Download {
    id: "holo-q4",
    part: Part::ScreenModel,
    label: "Holo3.1-4B, Q4_K_M",
    file: "Holo-3.1-4B.Q4_K_M.gguf",
    url: "https://huggingface.co/mradermacher/Holo-3.1-4B-GGUF/resolve/72283b3ae666b79a6408dfa69d8b38643dac7fa8/Holo-3.1-4B.Q4_K_M.gguf",
    sha256: "cfdd26e8e9ee34de0c052ea68fb5c61dd8f34986fa3e1b631e2bab6ab1b44ac9",
    size: 3_066_386_464,
    unzip: None,
};

pub const HOLO_MMPROJ: Download = Download {
    id: "holo-mmproj",
    part: Part::Projector,
    label: "Holo3.1-4B's vision projector",
    file: "Holo-3.1-4B.mmproj-Q8_0.gguf",
    url: "https://huggingface.co/mradermacher/Holo-3.1-4B-GGUF/resolve/72283b3ae666b79a6408dfa69d8b38643dac7fa8/Holo-3.1-4B.mmproj-Q8_0.gguf",
    sha256: "5118fd0455a94250a52ef741d5c3c836a6187e0ca18f851caf4abd746769aeac",
    size: 366_895_424,
    unzip: None,
};

pub const WHISPER_TURBO: Download = Download {
    id: "whisper-turbo",
    part: Part::SpeechModel,
    label: "Whisper large-v3-turbo",
    file: "ggml-large-v3-turbo.bin",
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3-turbo.bin",
    sha256: "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
    size: 1_624_555_275,
    unzip: None,
};

pub const WHISPER_TURBO_Q5: Download = Download {
    id: "whisper-turbo-q5",
    part: Part::SpeechModel,
    label: "Whisper large-v3-turbo, Q5_0",
    file: "ggml-large-v3-turbo-q5_0.bin",
    url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-large-v3-turbo-q5_0.bin",
    sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
    size: 574_041_195,
    unzip: None,
};

/// Every download, by its id.
pub const ALL: [&Download; 8] = [
    &LLAMA_VULKAN,
    &WHISPER_CPU,
    &WHISPER_CUDA,
    &HOLO_Q6,
    &HOLO_Q4,
    &HOLO_MMPROJ,
    &WHISPER_TURBO,
    &WHISPER_TURBO_Q5,
];

pub fn by_id(id: &str) -> Option<&'static Download> {
    ALL.into_iter().find(|d| d.id == id)
}

// ---------------------------------------------------------------------------------------------
// The plan

/// Memory the screen model needs besides its files: the context (8,192 tokens by default) and
/// llama.cpp's buffers, in MB.
const SCREEN_OVERHEAD_MB: u64 = 1200;
/// Memory Whisper large-v3-turbo takes on the card, in MB: about 1.6 GB measured with the full
/// model; the Q5_0 one, a third of its size, is reckoned at about half.
const WHISPER_GPU_MB: u64 = 1600;
const WHISPER_Q5_GPU_MB: u64 = 800;

/// One line of the plan.
#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub download: &'static Download,
    /// Already set in the settings, and there: then it is not downloaded.
    pub have: Option<PathBuf>,
    /// Proposed for download.
    pub chosen: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub gpu: Option<Gpu>,
    /// The local screen model fits the card's memory; when not, a cloud model is the better
    /// choice and the local one is offered unchosen.
    pub local_fits: bool,
    pub items: Vec<Item>,
}

impl Plan {
    /// What the chosen downloads add up to, in bytes.
    pub fn total(&self) -> u64 {
        self.items
            .iter()
            .filter(|i| i.chosen)
            .map(|i| i.download.size)
            .sum()
    }
}

/// What to download for `config` on a PC with `gpus` (see `gpus`): the best screen model that
/// fits the card's memory with Whisper beside it. On NVIDIA, Whisper runs on the card too, at
/// full size if the screen model still fits at Q6_K, else quantized; elsewhere it runs on the
/// processor, quantized.
pub fn plan(config: &Config, gpus: &[Gpu]) -> Plan {
    let gpu = gpus.first().cloned();
    let nvidia = gpu.as_ref().is_some_and(|g| g.vendor == Vendor::Nvidia);
    let vram = gpu.as_ref().map_or(0, |g| g.vram_mb);
    let speech: &[(&'static Download, &'static Download, u64)] = if nvidia {
        &[
            (&WHISPER_CUDA, &WHISPER_TURBO, WHISPER_GPU_MB),
            (&WHISPER_CUDA, &WHISPER_TURBO_Q5, WHISPER_Q5_GPU_MB),
        ]
    } else {
        &[(&WHISPER_CPU, &WHISPER_TURBO_Q5, 0)]
    };
    let mb = |d: &Download| d.size / (1024 * 1024);
    let fits = |screen: &Download, whisper_mb: u64| {
        vram.saturating_sub(whisper_mb) >= mb(screen) + mb(&HOLO_MMPROJ) + SCREEN_OVERHEAD_MB
    };
    let best = [&HOLO_Q6, &HOLO_Q4].into_iter().find_map(|screen| {
        speech
            .iter()
            .find(|(_, _, whisper_mb)| fits(screen, *whisper_mb))
            .map(|&(server, model, _)| (screen, server, model))
    });
    let local_fits = best.is_some();
    // Without room for the screen model, Whisper has the card to itself.
    let (screen_model, speech_server, speech_model) =
        best.unwrap_or((&HOLO_Q4, speech[0].0, speech[0].1));
    let set = |p: &Path| (!p.as_os_str().is_empty() && p.exists()).then(|| p.to_path_buf());
    let local = config.model_choices().into_iter().find(|m| m.runs_here());
    let have_model = local.as_ref().and_then(|m| set(&m.model));
    // The projector goes with its model: without the model, another one is downloaded with its own.
    let have_mmproj = local
        .as_ref()
        .filter(|_| have_model.is_some())
        .and_then(|m| set(&m.mmproj));
    let item = |download: &'static Download, have: Option<PathBuf>, wanted: bool| Item {
        download,
        chosen: wanted && have.is_none(),
        have,
    };
    Plan {
        gpu,
        local_fits,
        items: vec![
            item(&LLAMA_VULKAN, set(&config.llama.server), local_fits),
            item(screen_model, have_model, local_fits),
            item(&HOLO_MMPROJ, have_mmproj, local_fits),
            item(speech_server, set(&config.whisper.server), true),
            item(speech_model, set(&config.whisper.model), true),
        ],
    }
}

/// Whether the settings lack something Wayfinder needs to start: the speech server or model,
/// or, with a local model chosen, its server or files.
pub fn is_needed(config: &Config) -> bool {
    let missing = |p: &Path| p.as_os_str().is_empty() || !p.exists();
    let local = config.model_choices().into_iter().find(|m| m.runs_here());
    let cloud = config.model_choices().iter().any(|m| !m.runs_here());
    missing(&config.whisper.server)
        || missing(&config.whisper.model)
        || match local {
            Some(m) => missing(&config.llama.server) || missing(&m.model) || missing(&m.mmproj),
            None => !cloud,
        }
}

// ---------------------------------------------------------------------------------------------
// Downloading

/// Where downloads of `part` go.
pub fn folder(part: Part) -> Result<PathBuf> {
    let base = data_dir()?;
    Ok(match part {
        Part::ScreenServer | Part::SpeechServer => base.join("tools"),
        _ => base.join("models"),
    })
}

/// How much is read before the progress is told again.
const CHUNK: usize = 1 << 18;

/// Downloads `d` into its folder, going on from a `.part` left before, and checks its size and
/// SHA-256; a zip is then unpacked. Returns the path the settings take: the program in the zip,
/// or the file. `progress` hears the bytes done of the whole; `cancel` stops it, keeping the
/// part for next time.
pub fn fetch(d: &Download, progress: &dyn Fn(u64, u64), cancel: &AtomicBool) -> Result<PathBuf> {
    let dir = folder(d.part)?;
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let file = dir.join(d.file);
    if !file.exists() {
        download(d, &dir, &file, progress, cancel)?;
    } else {
        // Only a file that matched gets its own name.
        progress(d.size, d.size);
    }
    match d.unzip {
        None => Ok(file),
        Some((folder, program)) => {
            let to = dir.join(folder);
            // Its folder can be there without everything: a program without its libraries, from an
            // unpacking that was cut short.
            if !is_unpacked(&file, &to)? {
                unzip(&file, &to)?;
            }
            find(&to, program).with_context(|| format!("{program} is not in {}", d.file))
        }
    }
}

fn download(
    d: &Download,
    dir: &Path,
    file: &Path,
    progress: &dyn Fn(u64, u64),
    cancel: &AtomicBool,
) -> Result<()> {
    let part = dir.join(format!("{}.part", d.file));
    let mut hasher = Sha256::new();
    let mut have = fs::metadata(&part).map_or(0, |m| m.len());
    if have > d.size {
        fs::remove_file(&part)?;
        have = 0;
    }
    // What was downloaded before is hashed again, so the whole file is checked.
    if have > 0 {
        let mut old = File::open(&part)?;
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = old.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        progress(have, d.size);
    }
    // All of it can be there already: it was cancelled at the end, or could not be renamed.
    if have < d.size {
        let pieces = Pieces::of(d.url, have, STALLED);
        let status = match pieces.next(cancel)? {
            Some(Piece::Status(status)) => status,
            _ => bail!("{} did not answer", host(d.url)),
        };
        let mut out = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&part)?;
        match status {
            206 if have > 0 => {
                out.seek(SeekFrom::End(0))?;
                info!("{}: going on from {have} bytes", d.file);
            }
            200 => {
                // The whole file again (the server did not take the range).
                out.set_len(0)?;
                hasher = Sha256::new();
                have = 0;
            }
            416 => {
                drop(out);
                fs::remove_file(&part)?;
                bail!(
                    "{} has no more of {} than what was downloaded, which is not all of it: it \
                     was deleted, and starts again next time",
                    host(d.url),
                    d.file
                );
            }
            _ => bail!("{} answered {status} for {}", host(d.url), d.file),
        }
        let mut told = Instant::now();
        progress(have, d.size);
        while let Some(piece) = pieces.next(cancel)? {
            let Piece::Bytes(bytes) = piece else {
                continue;
            };
            out.write_all(&bytes)?;
            hasher.update(&bytes);
            have += bytes.len() as u64;
            if have > d.size {
                break;
            }
            if told.elapsed() > Duration::from_millis(200) {
                progress(have, d.size);
                told = Instant::now();
            }
        }
        progress(have, d.size);
        if have < d.size {
            bail!(
                "the download of {} ended early ({have} of {} bytes): it goes on from there next \
                 time",
                d.file,
                d.size
            );
        }
    }
    let sha = hex(&hasher.finalize());
    if have != d.size || sha != d.sha256 {
        let _ = fs::remove_file(&part);
        bail!(
            "{} did not match what Wayfinder expects ({have} of {} bytes, SHA-256 {sha}): it was \
             deleted",
            d.file,
            d.size
        );
    }
    fs::rename(&part, file).with_context(|| format!("naming {}", file.display()))?;
    info!("{} downloaded and checked", d.file);
    Ok(())
}

/// How long a download may bring nothing before it is given up; what came stays for next time.
const STALLED: Duration = Duration::from_secs(60);

/// What arrives of a download: the status first, then its bytes.
enum Piece {
    Status(u16),
    Bytes(Vec<u8>),
}

/// A download read on a thread of its own, so neither Cancel nor the setup hangs on a connection
/// that stalls. That thread ends when nobody takes its pieces any more.
struct Pieces {
    arriving: Receiver<Result<Piece>>,
    stalled: Duration,
}

impl Pieces {
    /// Asks for `url` from byte `from` on.
    fn of(url: &str, from: u64, stalled: Duration) -> Self {
        let (pieces, arriving) = mpsc::sync_channel(4);
        let url = url.to_string();
        std::thread::spawn(move || {
            if let Err(e) = read_pieces(&url, from, stalled, &pieces) {
                let _ = pieces.send(Err(e));
            }
        });
        Self { arriving, stalled }
    }

    /// The next one; `None` at the end.
    fn next(&self, cancel: &AtomicBool) -> Result<Option<Piece>> {
        let since = Instant::now();
        loop {
            if cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            match self.arriving.recv_timeout(Duration::from_millis(100)) {
                Ok(piece) => return piece.map(Some),
                Err(RecvTimeoutError::Disconnected) => return Ok(None),
                Err(RecvTimeoutError::Timeout) if since.elapsed() > self.stalled => bail!(
                    "nothing arrived for {} s: the connection stalled. What was downloaded stays, \
                     and it goes on from there next time",
                    self.stalled.as_secs()
                ),
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

fn read_pieces(
    url: &str,
    from: u64,
    stalled: Duration,
    pieces: &SyncSender<Result<Piece>>,
) -> Result<()> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(stalled))
        .timeout_per_read(Some(stalled))
        .http_status_as_error(false)
        .build()
        .into();
    let mut request = agent.get(url);
    if from > 0 {
        request = request.header("Range", format!("bytes={from}-"));
    }
    let asking = || format!("downloading from {}", host(url));
    let response = request.call().with_context(asking)?;
    if pieces
        .send(Ok(Piece::Status(response.status().as_u16())))
        .is_err()
    {
        return Ok(());
    }
    let mut body = response.into_body().into_reader();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = body.read(&mut buf).with_context(asking)?;
        if n == 0 || pieces.send(Ok(Piece::Bytes(buf[..n].to_vec()))).is_err() {
            return Ok(());
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn host(url: &str) -> &str {
    url.split("://")
        .nth(1)
        .and_then(|r| r.split('/').next())
        .unwrap_or(url)
}

/// Unpacks a zip into a fresh folder.
fn unzip(zip: &Path, to: &Path) -> Result<()> {
    if to.exists() {
        fs::remove_dir_all(to).with_context(|| format!("emptying {}", to.display()))?;
    }
    fs::create_dir_all(to)?;
    let status = std::process::Command::new("unzip")
        .arg("-qo")
        .arg(zip)
        .arg("-d")
        .arg(to)
        .status()
        .context("running unzip")?;
    if !status.success() {
        bail!("{} could not be unpacked", zip.display());
    }
    Ok(())
}

/// Whether every file of a zip is in `to`.
fn is_unpacked(zip: &Path, to: &Path) -> Result<bool> {
    if !to.is_dir() {
        return Ok(false);
    }
    let list = std::process::Command::new("unzip")
        .arg("-Z1")
        .arg(zip)
        .output()
        .context("running unzip")?;
    if !list.status.success() {
        bail!("{} could not be read", zip.display());
    }
    Ok(String::from_utf8_lossy(&list.stdout)
        .lines()
        .filter(|name| !name.ends_with('/'))
        .all(|name| to.join(name).is_file()))
}

/// The file called `name` in `dir` or the folders under it.
fn find(dir: &Path, name: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut folders = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            folders.push(path);
        } else if path
            .file_name()
            .is_some_and(|f| f.to_string_lossy().eq_ignore_ascii_case(name))
        {
            return Some(path);
        }
    }
    folders.iter().find_map(|f| find(f, name))
}

// ---------------------------------------------------------------------------------------------
// The settings

/// `config` with the paths of what was downloaded: the servers and Whisper's model, and the
/// screen model as the `[llama]` one, or in the `[[models]]` list when there is one. There it
/// takes the place of the first local model when that one's file is gone (`is_needed` looks at the
/// first, so added after it the setup would open on every start), and else it is one more entry.
pub fn with_paths(config: &Config, got: &[(Part, PathBuf)]) -> Config {
    let mut config = config.clone();
    let path = |part: Part| got.iter().find(|(p, _)| *p == part).map(|(_, p)| p.clone());
    if let Some(p) = path(Part::ScreenServer) {
        config.llama.server = p;
    }
    if let Some(p) = path(Part::SpeechServer) {
        config.whisper.server = p;
    }
    if let Some(p) = path(Part::SpeechModel) {
        config.whisper.model = p;
    }
    let model = path(Part::ScreenModel);
    let mmproj = path(Part::Projector);
    if model.is_some() || mmproj.is_some() {
        if config.models.is_empty() {
            if let Some(m) = model {
                config.llama.model = m;
            }
            if let Some(p) = mmproj {
                config.llama.mmproj = p;
            }
        } else {
            let local = config.models.iter().position(|m| m.runs_here());
            let gone = local.filter(|&i| !config.models[i].model.exists());
            match (local, gone, model) {
                (_, Some(i), Some(m)) => {
                    // Its own entry, if it was downloaded before, with the name it has there.
                    let own = config.models.iter().position(|e| e.model == m);
                    let mut entry = own.map_or_else(
                        || ModelChoice {
                            name: "Holo3.1-4B".into(),
                            model: m,
                            ..ModelChoice::default()
                        },
                        |own| config.models[own].clone(),
                    );
                    if let Some(p) = mmproj {
                        entry.mmproj = p;
                    }
                    config.models[i] = entry;
                    if let Some(own) = own.filter(|&own| own != i) {
                        config.models.remove(own);
                    }
                }
                // A new model: its own entry, with the projector.
                (_, None, Some(m)) if !config.models.iter().any(|e| e.model == m) => {
                    config.models.push(ModelChoice {
                        name: "Holo3.1-4B".into(),
                        model: m,
                        mmproj: mmproj.unwrap_or_default(),
                        ..ModelChoice::default()
                    });
                }
                // Only the projector was missing: the local entry gets it.
                (Some(i), _, None) => {
                    if let Some(p) = mmproj {
                        config.models[i].mmproj = p;
                    }
                }
                _ => {}
            }
        }
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    fn gpu(vendor: Vendor, vram_mb: u64) -> Gpu {
        Gpu {
            name: "Test".into(),
            vendor,
            vram_mb,
        }
    }

    fn ids(plan: &Plan) -> Vec<&'static str> {
        plan.items
            .iter()
            .filter(|i| i.chosen)
            .map(|i| i.download.id)
            .collect()
    }

    #[test]
    fn the_card_decides_what_is_downloaded() {
        let config = Config::default();
        let pick = |vendor, vram_mb| ids(&plan(&config, &[gpu(vendor, vram_mb)]));
        // 8 GB of AMD: Whisper on the processor, the screen model at Q6_K.
        let amd = plan(&config, &[gpu(Vendor::Amd, 8176)]);
        assert_eq!(
            ids(&amd),
            [
                "llama-vulkan",
                "holo-q6",
                "holo-mmproj",
                "whisper-cpu",
                "whisper-turbo-q5"
            ]
        );
        assert!(amd.local_fits);
        assert_eq!(
            amd.total(),
            LLAMA_VULKAN.size
                + HOLO_MMPROJ.size
                + HOLO_Q6.size
                + WHISPER_CPU.size
                + WHISPER_TURBO_Q5.size
        );
        // 8 GB of NVIDIA: Whisper on the card at full size, and Q6_K still fits.
        assert_eq!(
            pick(Vendor::Nvidia, 8192),
            [
                "llama-vulkan",
                "holo-q6",
                "holo-mmproj",
                "whisper-cuda",
                "whisper-turbo"
            ]
        );
        // 6 GB: on AMD Q6_K fits; on NVIDIA, beside Whisper, Q4_K_M does.
        assert!(pick(Vendor::Amd, 6144).contains(&"holo-q6"));
        assert_eq!(
            pick(Vendor::Nvidia, 6144),
            [
                "llama-vulkan",
                "holo-q4",
                "holo-mmproj",
                "whisper-cuda",
                "whisper-turbo"
            ]
        );
        // 6.6 GB of NVIDIA: Q6_K fits only beside the smaller Whisper.
        assert_eq!(
            pick(Vendor::Nvidia, 6800),
            [
                "llama-vulkan",
                "holo-q6",
                "holo-mmproj",
                "whisper-cuda",
                "whisper-turbo-q5"
            ]
        );
        assert!(pick(Vendor::Amd, 5120).contains(&"holo-q4"));
        // Too small for the screen model, or no card: only Whisper is chosen; the local model is
        // offered, unchosen, and an NVIDIA card gives Whisper all its room.
        for small in [
            plan(&config, &[gpu(Vendor::Intel, 2048)]),
            plan(&config, &[]),
        ] {
            assert!(!small.local_fits);
            assert_eq!(ids(&small), ["whisper-cpu", "whisper-turbo-q5"]);
            assert_eq!(small.items.len(), 5);
        }
        assert_eq!(
            pick(Vendor::Nvidia, 4096),
            ["whisper-cuda", "whisper-turbo"]
        );
    }

    #[test]
    fn what_is_needed_to_start() {
        let here = std::env::current_exe().unwrap();
        let mut config = Config::default();
        // Nothing set: the first run.
        assert!(is_needed(&config));
        config.whisper.server = here.clone();
        config.whisper.model = here.clone();
        config.llama.server = here.clone();
        config.llama.model = here.clone();
        assert!(is_needed(&config), "the projector is missing");
        config.llama.mmproj = here.clone();
        assert!(!is_needed(&config));
        // Only Claude: the local files are not needed, Whisper still is.
        let mut cloud = Config::default();
        cloud.models.push(ModelChoice {
            name: "Cloud".into(),
            claude: "claude-haiku-5-5".into(),
            ..ModelChoice::default()
        });
        assert!(is_needed(&cloud));
        cloud.whisper.server = here.clone();
        cloud.whisper.model = here.clone();
        assert!(!is_needed(&cloud));
        // A model behind an endpoint, even one on this PC: no llama.cpp files are needed.
        let mut endpoint = Config::default();
        endpoint.models.push(ModelChoice {
            name: "Ollama".into(),
            base_url: "http://localhost:11434/v1".into(),
            api_model: "qwen3-vl".into(),
            ..ModelChoice::default()
        });
        endpoint.whisper.server = here.clone();
        endpoint.whisper.model = here;
        assert!(!is_needed(&endpoint));
    }

    #[test]
    fn what_is_set_and_there_is_kept() {
        let here = std::env::current_exe().unwrap();
        let mut config = Config::default();
        config.whisper.server = here.clone();
        config.whisper.model = PathBuf::from(r"C:\nothing\here.bin");
        let p = plan(&config, &[gpu(Vendor::Amd, 8176)]);
        let server = &p.items[3];
        assert_eq!(server.have.as_deref(), Some(here.as_path()));
        assert!(!server.chosen);
        // Set, but not there: downloaded.
        assert!(p.items[4].chosen && p.items[4].have.is_none());
    }

    #[test]
    fn paths_go_where_the_settings_read_them() {
        let got = [
            (Part::ScreenServer, PathBuf::from("T/llama-server.exe")),
            (Part::ScreenModel, PathBuf::from(r"M\holo.gguf")),
            (Part::Projector, PathBuf::from(r"M\mmproj.gguf")),
            (Part::SpeechServer, PathBuf::from("T/whisper-server.exe")),
            (Part::SpeechModel, PathBuf::from(r"M\turbo.bin")),
        ];
        let plain = with_paths(&Config::default(), &got);
        assert_eq!(plain.llama.server, PathBuf::from("T/llama-server.exe"));
        assert_eq!(plain.llama.model, PathBuf::from(r"M\holo.gguf"));
        assert_eq!(plain.llama.mmproj, PathBuf::from(r"M\mmproj.gguf"));
        assert_eq!(plain.whisper.model, PathBuf::from(r"M\turbo.bin"));
        assert!(plain.models.is_empty());
        // With a list of models (a cloud one), the local model is added to it.
        let mut listed = Config::default();
        listed.models.push(ModelChoice {
            name: "Cloud".into(),
            claude: "claude-haiku-5-5".into(),
            ..ModelChoice::default()
        });
        let listed = with_paths(&listed, &got);
        assert_eq!(listed.models.len(), 2);
        assert_eq!(listed.models[1].model, PathBuf::from(r"M\holo.gguf"));
        assert_eq!(listed.models[1].mmproj, PathBuf::from(r"M\mmproj.gguf"));
        assert!(listed.models[1].runs_here());
        // Run twice, nothing doubles.
        assert_eq!(with_paths(&listed, &got).models.len(), 2);
    }

    #[test]
    fn a_model_whose_file_is_gone_makes_way_for_the_downloaded_one() {
        let dir = crate::stub::folder("setup-models");
        let file = |name: &str| {
            let path = dir.join(name);
            fs::write(&path, b"").unwrap();
            path
        };
        let got = [
            (Part::ScreenModel, file("holo.gguf")),
            (Part::Projector, file("holo-mmproj.gguf")),
        ];
        let entry = |name: &str, model: PathBuf| ModelChoice {
            name: name.into(),
            model,
            mmproj: file("mmproj.gguf"),
            ..ModelChoice::default()
        };
        let mut config = Config::default();
        config.whisper.server = file("whisper-server.exe");
        config.whisper.model = file("whisper.bin");
        config.llama.server = file("llama-server.exe");
        config.models = vec![
            ModelChoice {
                name: "Cloud".into(),
                claude: "claude-haiku-5-5".into(),
                ..ModelChoice::default()
            },
            entry("Gone", dir.join("gone.gguf")),
            entry("Other", file("other.gguf")),
        ];
        assert!(is_needed(&config));
        // Its projector is another model's: the downloaded one brings its own.
        let projector = &plan(&config, &[gpu(Vendor::Amd, 8176)]).items[2];
        assert!(projector.chosen && projector.have.is_none());
        let names =
            |c: &Config| -> Vec<String> { c.models.iter().map(|m| m.name.clone()).collect() };
        let fixed = with_paths(&config, &got);
        assert!(!is_needed(&fixed), "the setup does not open again");
        assert_eq!(names(&fixed), ["Cloud", "Holo3.1-4B", "Other"]);
        assert_eq!(fixed.models[1].mmproj, got[1].1);
        // Added after the missing one by an earlier setup: it takes its place.
        config.models.push(entry("Mine", got[0].1.clone()));
        assert!(is_needed(&config));
        let fixed = with_paths(&config, &got);
        assert!(!is_needed(&fixed));
        assert_eq!(names(&fixed), ["Cloud", "Mine", "Other"]);
        // With its file there, another model is one more.
        config.models[1].model = file("back.gguf");
        config.models.pop();
        assert_eq!(
            names(&with_paths(&config, &got)),
            ["Cloud", "Gone", "Other", "Holo3.1-4B"]
        );
    }

    #[test]
    fn every_download_is_pinned() {
        for d in ALL {
            assert_eq!(d.sha256.len(), 64, "{}", d.id);
            assert!(d.sha256.chars().all(|c| c.is_ascii_hexdigit()));
            assert!(
                d.url.starts_with("https://github.com/ggml-org/") || d.url.contains("/resolve/")
            );
            // A model at a commit, not at `main`, which can change under the hash.
            assert!(!d.url.contains("/resolve/main/"), "{}", d.id);
            assert!(d.url.ends_with(d.file), "{}", d.id);
            assert_eq!(by_id(d.id), Some(d));
        }
    }

    /// A made-up download of `BYTES`, from a server on this PC.
    fn made_up(url: String) -> Download {
        Download {
            id: "made-up",
            part: Part::SpeechModel,
            label: "Made up",
            file: "made-up.bin",
            url: Box::leak(url.into_boxed_str()),
            size: BYTES.len() as u64,
            sha256: Box::leak(hex(&Sha256::digest(BYTES)).into_boxed_str()),
            unzip: None,
        }
    }
    const BYTES: &[u8] = b"0123456789abcdefghij";

    /// Serves `BYTES` from the byte asked for, or a 416 past the end, as the real servers do.
    fn serve() -> (Download, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        let url = crate::stub::serve(move |asked, out| {
            count.fetch_add(1, Ordering::Relaxed);
            let from: usize = asked
                .head
                .lines()
                .find_map(|l| l.strip_prefix("range: bytes="))
                .map_or(0, |r| r.trim_end_matches('-').parse().unwrap());
            let (status, body) = match from {
                0 => (200, BYTES),
                _ if from < BYTES.len() => (206, &BYTES[from..]),
                _ => (416, &b""[..]),
            };
            let _ = write!(
                out,
                "HTTP/1.1 {status} Stub\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = out.write_all(body);
        });
        (made_up(format!("{url}/made-up.bin")), asked)
    }

    #[test]
    fn a_download_goes_on_from_what_there_is_even_all_of_it() {
        let (d, asked) = serve();
        let never = AtomicBool::new(false);
        for have in [0, 7, BYTES.len(), BYTES.len() + 3] {
            let dir = crate::stub::folder("setup-part");
            let (part, file) = (dir.join("made-up.bin.part"), dir.join("made-up.bin"));
            let mut before = BYTES.to_vec();
            before.resize(have, b'x');
            fs::write(&part, before).unwrap();
            download(&d, &dir, &file, &|_, _| {}, &never).unwrap();
            assert_eq!(fs::read(&file).unwrap(), BYTES, "from {have} bytes");
            assert!(!part.exists());
        }
        // Complete, it only needed its name.
        assert_eq!(asked.load(Ordering::Relaxed), 3);
        // Complete but wrong: deleted, and right the next time.
        let dir = crate::stub::folder("setup-wrong");
        let (part, file) = (dir.join("made-up.bin.part"), dir.join("made-up.bin"));
        fs::write(&part, vec![b'x'; BYTES.len()]).unwrap();
        assert!(download(&d, &dir, &file, &|_, _| {}, &never).is_err());
        download(&d, &dir, &file, &|_, _| {}, &never).unwrap();
        assert_eq!(fs::read(&file).unwrap(), BYTES);
    }

    #[test]
    fn a_connection_that_stalls_holds_neither_cancel_nor_the_setup() {
        // It sends the first bytes, and then nothing.
        let url = crate::stub::serve(|_, out| {
            let _ = write!(out, "HTTP/1.1 200 Stub\r\nContent-Length: 20\r\n\r\n01234");
            std::thread::sleep(Duration::from_secs(20));
        });
        let never = AtomicBool::new(false);
        let started = Instant::now();
        let pieces = Pieces::of(&url, 0, Duration::from_millis(600));
        assert!(matches!(pieces.next(&never), Ok(Some(Piece::Status(200)))));
        assert!(matches!(pieces.next(&never), Ok(Some(Piece::Bytes(b))) if b == b"01234"));
        assert!(pieces.next(&never).is_err());
        assert!(started.elapsed() < Duration::from_secs(10));

        // Cancelled while nothing arrives: what came stays.
        let dir = crate::stub::folder("setup-stalled");
        let cancel = Arc::new(AtomicBool::new(false));
        let later = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            later.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let d = made_up(url);
        let file = dir.join("made-up.bin");
        let error = download(&d, &dir, &file, &|_, _| {}, &cancel).unwrap_err();
        assert_eq!(error.to_string(), "cancelled");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(fs::read(dir.join("made-up.bin.part")).unwrap(), b"01234");
    }

    #[test]
    fn a_folder_without_all_of_its_zip_is_unpacked_again() {
        let dir = crate::stub::folder("setup-zip");
        let made = dir.join("made");
        fs::create_dir_all(made.join("Release")).unwrap();
        fs::write(made.join("Release").join("server.exe"), b"program").unwrap();
        fs::write(made.join("Release").join("library.dll"), b"library").unwrap();
        let zip = dir.join("made.zip");
        let status = std::process::Command::new("zip")
            .current_dir(&made)
            .args(["-q", "-r"])
            .arg(&zip)
            .arg("Release")
            .status()
            .unwrap();
        assert!(status.success());
        let to = dir.join("unpacked");
        assert!(!is_unpacked(&zip, &to).unwrap());
        unzip(&zip, &to).unwrap();
        assert!(is_unpacked(&zip, &to).unwrap());
        // As an unpacking cut short leaves it: the program is there, its library is not.
        fs::remove_file(to.join("Release").join("library.dll")).unwrap();
        assert!(find(&to, "server.exe").is_some());
        assert!(!is_unpacked(&zip, &to).unwrap());
        unzip(&zip, &to).unwrap();
        assert!(is_unpacked(&zip, &to).unwrap());
    }

    #[test]
    fn a_program_is_found_in_its_zip_folder() {
        let dir = std::env::temp_dir().join(format!("wf-setup-{}", std::process::id()));
        let deep = dir.join("Release");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("whisper-server.exe"), b"").unwrap();
        assert_eq!(
            find(&dir, "WHISPER-SERVER.EXE"),
            Some(deep.join("whisper-server.exe"))
        );
        assert_eq!(find(&dir, "llama-server.exe"), None);
        fs::remove_dir_all(&dir).unwrap();
    }
}
