//! The wake word: a tiny model that only knows a name.
//!
//! - While it is on, the microphone stays open (its indicator in the taskbar stays on), and its
//!   sound goes only through this module. The last two seconds are kept in memory to be scored
//!   every 80 ms; nothing is written, sent or transcribed until a name is heard.
//! - Features: openWakeWord's two shared models, a melspectrogram and Google's speech embedding,
//!   downloaded on first use and checked against their SHA-256. They run in-process with tract
//!   (pure Rust), about 4 ms of one core per 80 ms of sound.
//! - Words: a small network per name over the last 16 embeddings (1.3 s), trained by
//!   `train/wake.py` from synthetic voices and, optionally, your own recordings. "Wayfinder" is
//!   built in; others are `<data dir>\wake\<name>.json`.
//! - When a name is heard, what you say next goes to the request from this same stream, with the
//!   second and a half before it was heard: you can say "Wayfinder, where is the history?" in one
//!   breath.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine;
use serde::Deserialize;
use tract_onnx::prelude::*;

use crate::audio::{Recorder, Resampler, Vad};
use crate::config::{Config, data_dir};

/// Samples of new sound per step: 80 ms at 16 kHz, one embedding each.
pub const CHUNK: usize = 1280;
/// Samples before each step that the melspectrogram also sees.
const CONTEXT: usize = 480;
const MEL_BINS: usize = 32;
/// Melspectrogram frames per embedding.
const MEL_WINDOW: usize = 76;
const EMBEDDING: usize = 96;
/// The most embeddings any word looks at.
const MAX_FRAMES: usize = 32;
/// After a wake, deaf for this many steps (2 s), as `train/wake.py` measures it.
const QUIET_STEPS: u32 = 25;

const FEATURE_URL: &str = "https://github.com/dscripka/openWakeWord/releases/download/v0.5.1/";
const FEATURE_FILES: [(&str, &str); 2] = [
    (
        "melspectrogram.onnx",
        "ba2b0e0f8b7b875369a2c89cb13360ff53bac436f2895cced9f479fa65eb176f",
    ),
    (
        "embedding_model.onnx",
        "70d164290c1d095d1d4ee149bc5e00543250a7316b59f31d056cff7bd3075c1f",
    ),
];

/// The models that come with Wayfinder.
const BUILT_IN: [(&str, &str); 1] = [("wayfinder", include_str!("../wake/wayfinder.json"))];

/// Where the feature models and your own word models live.
pub fn folder() -> Result<PathBuf> {
    Ok(data_dir()?.join("wake"))
}

/// Downloads the feature models when they are missing or not the expected files.
pub fn ensure_feature_models(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    for (name, digest) in FEATURE_FILES {
        let path = dir.join(name);
        if path.exists() && sha256(&std::fs::read(&path)?) == digest {
            continue;
        }
        log::info!("downloading {name}");
        let bytes = ureq::get(format!("{FEATURE_URL}{name}"))
            .call()
            .with_context(|| format!("downloading {name}"))?
            .body_mut()
            .read_to_vec()?;
        if sha256(&bytes) != digest {
            bail!("{name}: the download is not the expected file; discarded");
        }
        let part = path.with_extension("part");
        std::fs::write(&part, &bytes)?;
        std::fs::rename(&part, &path)?;
    }
    Ok(())
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The two feature models, loaded once.
pub struct FeatureModels {
    mel: Arc<TypedRunnableModel>,
    embedding: Arc<TypedRunnableModel>,
}

impl FeatureModels {
    pub fn load(dir: &Path) -> Result<Self> {
        let mel = tract_onnx::onnx()
            .model_for_path(dir.join(FEATURE_FILES[0].0))?
            .with_input_fact(0, f32::fact([1, CONTEXT + CHUNK]).into())?
            .into_optimized()?
            .into_runnable()?;
        let embedding = tract_onnx::onnx()
            .model_for_path(dir.join(FEATURE_FILES[1].0))?
            .with_input_fact(0, f32::fact([1, MEL_WINDOW, MEL_BINS, 1]).into())?
            .into_optimized()?
            .into_runnable()?;
        Ok(Self { mel, embedding })
    }

    /// 1,760 samples (int16 scale) → 8 frames of 32 bins, scaled as openWakeWord does.
    fn mel(&self, samples: &[f32]) -> Result<Vec<[f32; MEL_BINS]>> {
        let input = tract_ndarray::Array2::from_shape_vec((1, samples.len()), samples.to_vec())?;
        let out = self.mel.run(tvec!(input.into_tensor().into()))?;
        let view = out[0].to_plain_array_view::<f32>()?;
        let values: Vec<f32> = view.iter().copied().collect();
        Ok(values
            .as_chunks::<MEL_BINS>()
            .0
            .iter()
            .map(|c| c.map(|v| v / 10.0 + 2.0))
            .collect())
    }

    fn embed(&self, frames: &VecDeque<[f32; MEL_BINS]>) -> Result<[f32; EMBEDDING]> {
        let flat: Vec<f32> = frames.iter().flat_map(|f| f.iter().copied()).collect();
        let input = tract_ndarray::Array4::from_shape_vec((1, MEL_WINDOW, MEL_BINS, 1), flat)?;
        let out = self.embedding.run(tvec!(input.into_tensor().into()))?;
        let view = out[0].to_plain_array_view::<f32>()?;
        let mut e = [0.0; EMBEDDING];
        for (slot, v) in e.iter_mut().zip(view.iter()) {
            *slot = *v;
        }
        Ok(e)
    }
}

/// Sound in, one embedding per 80 ms out: the computation `train/wake.py` trains on.
pub struct Features {
    models: Arc<FeatureModels>,
    raw: Vec<f32>,
    mel: VecDeque<[f32; MEL_BINS]>,
    embeddings: VecDeque<[f32; EMBEDDING]>,
}

impl Features {
    pub fn new(models: Arc<FeatureModels>) -> Self {
        Self {
            models,
            raw: Vec::with_capacity(CONTEXT + 4 * CHUNK),
            mel: VecDeque::with_capacity(MEL_WINDOW + 8),
            embeddings: VecDeque::with_capacity(MAX_FRAMES + 1),
        }
    }

    pub fn reset(&mut self) {
        self.raw.clear();
        self.mel.clear();
        self.embeddings.clear();
    }

    /// 16 kHz samples in [-1, 1].
    pub fn extend(&mut self, samples: &[f32]) {
        self.raw.extend(
            samples
                .iter()
                .map(|s| (s * 32767.0).clamp(-32768.0, 32767.0)),
        );
    }

    /// Processes one 80 ms step if there is enough sound; true when it added an embedding.
    pub fn step(&mut self) -> Result<Option<bool>> {
        if self.raw.len() < CONTEXT + CHUNK {
            return Ok(None);
        }
        let frames = self.models.mel(&self.raw[..CONTEXT + CHUNK])?;
        self.raw.drain(..CHUNK);
        for f in frames {
            if self.mel.len() == MEL_WINDOW {
                self.mel.pop_front();
            }
            self.mel.push_back(f);
        }
        if self.mel.len() < MEL_WINDOW {
            return Ok(Some(false));
        }
        let e = self.models.embed(&self.mel)?;
        if self.embeddings.len() == MAX_FRAMES {
            self.embeddings.pop_front();
        }
        self.embeddings.push_back(e);
        Ok(Some(true))
    }

    /// The last `n` embeddings, oldest first, flattened; `None` until there are that many.
    pub fn last(&self, n: usize) -> Option<Vec<f32>> {
        if self.embeddings.len() < n {
            return None;
        }
        Some(
            self.embeddings
                .iter()
                .skip(self.embeddings.len() - n)
                .flat_map(|e| e.iter().copied())
                .collect(),
        )
    }
}

#[derive(Deserialize)]
struct ModelFile {
    format: u32,
    name: String,
    phrase: String,
    threshold: f32,
    /// Steps in a row at or over the threshold before it wakes.
    #[serde(default = "one")]
    consecutive: u32,
    frames: usize,
    mean: String,
    std: String,
    layers: Vec<LayerFile>,
}

fn one() -> u32 {
    1
}

#[derive(Deserialize)]
struct LayerFile {
    inputs: usize,
    outputs: usize,
    w: String,
    b: String,
    act: String,
}

struct Layer {
    inputs: usize,
    outputs: usize,
    /// Row-major, `inputs` × `outputs`.
    w: Vec<f32>,
    b: Vec<f32>,
    relu: bool,
}

/// One name's network.
pub struct Word {
    pub name: String,
    pub phrase: String,
    pub threshold: f32,
    pub consecutive: u32,
    frames: usize,
    mean: Vec<f32>,
    std: Vec<f32>,
    layers: Vec<Layer>,
}

fn floats(text: &str) -> Result<Vec<f32>> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(text)?;
    Ok(bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect())
}

impl Word {
    pub fn parse(text: &str) -> Result<Self> {
        let file: ModelFile = serde_json::from_str(text)?;
        if file.format != 1 {
            bail!("wake model format {} is not known", file.format);
        }
        if file.frames == 0 || file.frames > MAX_FRAMES {
            bail!("a wake model must look at 1 to {MAX_FRAMES} embeddings");
        }
        let inputs = file.frames * EMBEDDING;
        let mean = floats(&file.mean)?;
        let std = floats(&file.std)?;
        if mean.len() != inputs || std.len() != inputs {
            bail!("the wake model's normalization does not fit its input");
        }
        let mut layers = Vec::new();
        let mut width = inputs;
        for l in &file.layers {
            let w = floats(&l.w)?;
            let b = floats(&l.b)?;
            if l.inputs != width || w.len() != l.inputs * l.outputs || b.len() != l.outputs {
                bail!("a layer of the wake model does not fit");
            }
            layers.push(Layer {
                inputs: l.inputs,
                outputs: l.outputs,
                w,
                b,
                relu: l.act == "relu",
            });
            width = l.outputs;
        }
        if width != 1 {
            bail!("a wake model ends in one score");
        }
        Ok(Self {
            name: file.name,
            phrase: file.phrase,
            threshold: file.threshold,
            consecutive: file.consecutive.max(1),
            frames: file.frames,
            mean,
            std,
            layers,
        })
    }

    /// `<data dir>\wake\<name>.json` when there is one (your own training wins), else a
    /// built-in model.
    pub fn find(name: &str) -> Result<Self> {
        let key = name.trim().to_lowercase();
        if let Ok(dir) = folder() {
            let path = dir.join(format!("{key}.json"));
            if path.exists() {
                let text = std::fs::read_to_string(&path)?;
                return Self::parse(&text).with_context(|| format!("reading {}", path.display()));
            }
        }
        match BUILT_IN.iter().find(|(n, _)| *n == key) {
            Some((_, text)) => Self::parse(text),
            None => bail!(
                "there is no wake model named {name:?}: train one with train/wake.py, \
                 or use \"wayfinder\""
            ),
        }
    }

    /// The probability that the name just ended, from the last embeddings.
    pub fn score(&self, features: &Features) -> Option<f32> {
        let x = features.last(self.frames)?;
        let mut v: Vec<f32> = x
            .iter()
            .zip(self.mean.iter().zip(&self.std))
            .map(|(x, (m, s))| (x - m) / s)
            .collect();
        for l in &self.layers {
            let mut out = l.b.clone();
            for (i, xi) in v.iter().enumerate().take(l.inputs) {
                if *xi == 0.0 {
                    continue;
                }
                let row = &l.w[i * l.outputs..(i + 1) * l.outputs];
                for (o, w) in out.iter_mut().zip(row) {
                    *o += xi * w;
                }
            }
            if l.relu {
                out.iter_mut().for_each(|o| *o = o.max(0.0));
            }
            v = out;
        }
        Some(1.0 / (1.0 + (-v[0]).exp()))
    }
}

/// A heard name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Heard {
    pub word: usize,
    pub score: f32,
}

/// Features plus the words, scored at every step. A word wakes after `consecutive` steps in a
/// row at or over its threshold; then all are deaf for 2 s. `train/wake.py` measures this rule.
pub struct Detector {
    pub features: Features,
    pub words: Vec<Word>,
    runs: Vec<u32>,
    quiet: u32,
}

impl Detector {
    pub fn new(models: Arc<FeatureModels>, words: Vec<Word>) -> Self {
        Self {
            features: Features::new(models),
            runs: vec![0; words.len()],
            words,
            quiet: 0,
        }
    }

    pub fn reset(&mut self) {
        self.features.reset();
        self.runs.iter_mut().for_each(|r| *r = 0);
        self.quiet = 0;
    }

    /// 16 kHz sound in; a name when one ended in it. `each` sees every step's scores (for
    /// measuring).
    pub fn feed(&mut self, samples: &[f32], mut each: impl FnMut(&[f32])) -> Result<Option<Heard>> {
        self.features.extend(samples);
        let mut heard = None;
        while let Some(added) = self.features.step()? {
            if !added {
                continue;
            }
            let scores: Vec<f32> = self
                .words
                .iter()
                .map(|w| w.score(&self.features).unwrap_or(0.0))
                .collect();
            each(&scores);
            if self.quiet > 0 {
                self.quiet -= 1;
                continue;
            }
            for ((run, word), score) in self.runs.iter_mut().zip(&self.words).zip(&scores) {
                *run = if *score >= word.threshold {
                    *run + 1
                } else {
                    0
                };
            }
            let best = scores
                .iter()
                .enumerate()
                .filter(|(i, _)| self.runs[*i] >= self.words[*i].consecutive)
                .max_by(|a, b| a.1.total_cmp(b.1));
            if let Some((word, score)) = best {
                self.quiet = QUIET_STEPS;
                self.runs.iter_mut().for_each(|r| *r = 0);
                heard.get_or_insert(Heard {
                    word,
                    score: *score,
                });
            }
        }
        Ok(heard)
    }
}

/// What the listener and a request share.
#[derive(Default)]
pub struct Shared {
    busy: AtomicBool,
    /// A request is being recorded: the name is not listened for (it may be part of it). At any
    /// other time it is, a task and a spoken answer included: the name is the same as Shift.
    recording: AtomicBool,
    /// Shift during a task: the listener opens a tap at once, so nothing said is lost while the
    /// task finishes its step.
    wanted: AtomicBool,
    /// The listener holds the microphone and sound comes from it: a request reads it from there.
    /// Otherwise (no names listened for, a microphone that went away, or let go while media
    /// plays, see `wait_out_media`) the request opens it itself.
    listening: AtomicBool,
    tap: Mutex<Tap>,
}

/// The sound after a heard name, for the request it starts.
#[derive(Default)]
struct Tap {
    open: bool,
    taken: bool,
    since: Option<Instant>,
    /// How long it waits for its request to take it.
    unclaimed: Duration,
    rate: u32,
    floor_db: Option<f32>,
    /// The sound just before a heard name was known to be one: the name, and what was said right
    /// after it. Empty when the tap was not opened by a name.
    before: Vec<f32>,
    samples: Vec<f32>,
}

/// How much sound from before a name is heard is kept with it. A name is known up to 0.3 s after
/// its end, when the request may have begun, and a request is written down better with the whole
/// name than with a piece of it.
const KEPT_BEFORE: Duration = Duration::from_millis(1500);

/// How long a heard name waits for its request to take the sound.
const TAP_UNCLAIMED: Duration = Duration::from_secs(3);
/// How long the sound after Shift waits for the task to take it (it finishes its step first).
const SHIFT_UNCLAIMED: Duration = Duration::from_secs(15);
/// The longest a request may read from the tap.
const TAP_LIMIT: Duration = Duration::from_secs(60);

/// What a request needs to read the sound after the name.
pub struct TapInfo {
    pub rate: u32,
    pub floor_db: Option<f32>,
    /// The sound with the name that opened it (see `Tap::before`).
    pub before: Vec<f32>,
}

impl Shared {
    /// A request is running: the listener stops scoring.
    pub fn set_busy(&self, busy: bool) {
        self.busy.store(busy, Ordering::Relaxed);
    }

    fn busy(&self) -> bool {
        self.busy.load(Ordering::Relaxed)
    }

    /// See `recording`.
    pub fn set_recording(&self, recording: bool) {
        self.recording.store(recording, Ordering::Relaxed);
    }

    fn deaf(&self) -> bool {
        self.recording.load(Ordering::Relaxed)
    }

    /// Whether the listener holds a microphone that works (see `listening`).
    pub fn listening(&self) -> bool {
        self.listening.load(Ordering::Relaxed)
    }

    fn set_listening(&self, listening: bool) {
        self.listening.store(listening, Ordering::Relaxed);
    }

    /// Waits until a tap asked for with `want_tap` is open (at most `limit`): the listener opens
    /// it with the next sound it reads. Returns at once when none was asked for, or when nobody
    /// listens for names.
    pub fn wait_for_tap(&self, limit: Duration) {
        let started = Instant::now();
        while started.elapsed() < limit && self.listening() && self.wanted.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Shift during a task: keep the sound from now on for it (see `take_tap`).
    pub fn want_tap(&self) {
        self.wanted.store(true, Ordering::Relaxed);
    }

    /// For the request a heard name started: the sound from the name on is now its to read.
    pub fn take_tap(&self) -> Option<TapInfo> {
        let mut tap = self.tap.lock().unwrap();
        if !tap.open || tap.taken || tap.since.is_none_or(|s| s.elapsed() > tap.unclaimed) {
            return None;
        }
        tap.taken = true;
        Some(TapInfo {
            rate: tap.rate,
            floor_db: tap.floor_db,
            before: std::mem::take(&mut tap.before),
        })
    }

    /// The sound for a request, or an answer, that starts now: from the name that called it; or,
    /// asked for another way while the listener holds the microphone, from now on, instead of
    /// opening the microphone a second time. Waits at most `limit` for a tap asked for; one that
    /// cannot be used is closed, so the listener goes back to hearing the name.
    pub fn tap_from_now(&self, limit: Duration) -> Option<TapInfo> {
        if let Some(info) = self.asked_tap(limit) {
            return Some(info);
        }
        if !self.listening() {
            return None;
        }
        self.want_tap();
        self.asked_tap(limit)
    }

    /// The sound kept since it was asked for, or since a name was heard (see `tap_from_now`).
    pub fn asked_tap(&self, limit: Duration) -> Option<TapInfo> {
        self.wait_for_tap(limit);
        let info = self.take_tap();
        if info.is_none() {
            self.close_tap();
        }
        info
    }

    /// The sound since the last call, at the tap's rate.
    pub fn drain(&self) -> Vec<f32> {
        std::mem::take(&mut self.tap.lock().unwrap().samples)
    }

    /// The request is done with the sound (or there will be none). A tap asked for and not open
    /// yet is not opened: with nobody to read it, the name would go unheard while it waits.
    pub fn close_tap(&self) {
        self.wanted.store(false, Ordering::Relaxed);
        let mut tap = self.tap.lock().unwrap();
        *tap = Tap::default();
    }

    fn open_tap(&self, rate: u32, floor_db: Option<f32>, unclaimed: Duration, before: Vec<f32>) {
        let mut tap = self.tap.lock().unwrap();
        // Already open and not yet taken (the name, then Shift or the task asking for it): it
        // keeps what it holds, since the user may have begun to talk, and waits longer.
        if let Some(since) = tap.since
            && tap.open
            && !tap.taken
            && tap.rate == rate
            && since.elapsed() <= tap.unclaimed
        {
            tap.unclaimed = tap.unclaimed.max(since.elapsed() + unclaimed);
            return;
        }
        *tap = Tap {
            open: true,
            taken: false,
            since: Some(Instant::now()),
            unclaimed,
            rate,
            floor_db,
            before,
            samples: Vec::with_capacity(rate as usize * 8),
        };
    }

    /// Gives `raw` to an open tap; false when no tap wants it.
    fn feed_tap(&self, raw: &[f32]) -> bool {
        let mut tap = self.tap.lock().unwrap();
        if !tap.open {
            return false;
        }
        let age = tap.since.map(|s| s.elapsed()).unwrap_or_default();
        if (!tap.taken && age > tap.unclaimed) || age > TAP_LIMIT {
            *tap = Tap::default();
            return false;
        }
        tap.samples.extend_from_slice(raw);
        true
    }
}

/// The thread that listens for the names.
pub struct Listener {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    /// Starts listening for `config.wake.words`. `on_wake` gets the index of the word heard;
    /// `on_error` a reason, and whether listening ended for it (or it is tried again until it
    /// works).
    pub fn start(
        config: &Config,
        shared: Arc<Shared>,
        on_wake: impl Fn(usize) + Send + 'static,
        on_error: impl Fn(String, bool) + Send + 'static,
    ) -> Result<(Self, Vec<String>)> {
        let words = config
            .wake
            .words
            .iter()
            .map(|w| Word::find(w))
            .collect::<Result<Vec<_>>>()?;
        if words.is_empty() {
            bail!("no wake words in the settings");
        }
        let phrases = words.iter().map(|w| w.phrase.clone()).collect();
        let microphone = config.microphone.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::Builder::new()
                .name("wake".into())
                .spawn(move || {
                    let waiting = |e: &anyhow::Error| on_error(format!("{e:#}"), false);
                    if let Err(e) = listen(&microphone, words, &shared, &stop, &on_wake, &waiting) {
                        log::error!("wake word: {e:#}");
                        on_error(format!("{e:#}"), true);
                    }
                    shared.set_listening(false);
                    shared.close_tap();
                })?
        };
        Ok((
            Self {
                stop,
                thread: Some(thread),
            },
            phrases,
        ))
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// No sound at all from the microphone for this long means it is gone (a headset turned off or out
/// of range, a cable out): a live one sends sound, silence included, every few milliseconds.
const MIC_SILENT: Duration = Duration::from_secs(3);
/// How often the listener checks that the microphone still sends sound, and whether another one
/// should be used.
const MIC_CHECK: Duration = Duration::from_secs(5);
/// How often it checks whether media plays, when the menu says not to listen during it.
const MEDIA_CHECK: Duration = Duration::from_secs(2);
/// How often it tries again to download its models, when there was no network for it.
const DOWNLOAD_AGAIN: Duration = Duration::from_secs(30);

/// Whether `every` has gone by since `last`, which is then now.
fn due(last: &mut Instant, every: Duration) -> bool {
    let due = last.elapsed() >= every;
    if due {
        *last = Instant::now();
    }
    due
}

/// Tries until it works, `every` so often: a headset is connected and a network comes back long
/// after Wayfinder starts. `waiting` is told why the first time it fails. `None` when the
/// listener is stopped first.
fn keep_trying<T>(
    every: Duration,
    stop: &AtomicBool,
    waiting: &dyn Fn(&anyhow::Error),
    mut attempt: impl FnMut() -> Result<T>,
) -> Option<T> {
    let mut told = false;
    while !stop.load(Ordering::Relaxed) {
        match attempt() {
            // Stopped while it was being opened: the microphone is closed again.
            Ok(done) => return (!stop.load(Ordering::Relaxed)).then_some(done),
            Err(e) if !told => {
                log::warn!("wake word: {e:#}; trying until it works");
                waiting(&e);
                told = true;
            }
            Err(_) => {}
        }
        let mut tried_at = Instant::now();
        while !stop.load(Ordering::Relaxed) && !due(&mut tried_at, every) {
            std::thread::sleep(every.min(Duration::from_millis(100)));
        }
    }
    None
}

/// Whether the microphone should be let go now: media plays and the menu turned off listening
/// for the name during it.
fn release_for_media() -> bool {
    crate::config::State::load().wake_media_off && crate::media::anything_playing()
}

/// Lets the microphone go while media plays: a Bluetooth headset with its microphone open plays
/// everything in call quality (mono, muffled), and only goes back to stereo once nothing has the
/// microphone open. Meanwhile the hotkey opens it for its request. Once nothing plays, or the
/// menu changes, the microphone is opened again; `None` when the listener is stopped first.
fn wait_out_media(
    microphone: &str,
    shared: &Shared,
    stop: &AtomicBool,
    recorder: Recorder,
) -> Option<Recorder> {
    drop(recorder);
    shared.set_listening(false);
    log::info!("media is playing: the microphone is let go until it stops");
    let mut checked_at = Instant::now();
    let mut warned = false;
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(100));
        if shared.busy() || !due(&mut checked_at, MEDIA_CHECK) || release_for_media() {
            continue;
        }
        match Recorder::start(microphone) {
            Ok(recorder) => {
                // A Shift asked for while it was let go was answered by the request's own
                // microphone.
                shared.wanted.store(false, Ordering::Relaxed);
                log::info!("nothing is playing: listening for the name again");
                return Some(recorder);
            }
            Err(e) if !warned => {
                log::warn!("could not open the microphone again: {e:#}; trying until it opens");
                warned = true;
            }
            Err(_) => {}
        }
    }
    None
}

/// Adds `raw` to the sound kept, and drops the oldest over `most` samples.
fn keep_last(kept: &mut VecDeque<f32>, raw: &[f32], most: usize) {
    kept.extend(raw);
    kept.drain(..kept.len().saturating_sub(most));
}

fn listen(
    microphone: &str,
    words: Vec<Word>,
    shared: &Shared,
    stop: &AtomicBool,
    on_wake: &dyn Fn(usize),
    waiting: &dyn Fn(&anyhow::Error),
) -> Result<()> {
    let dir = folder()?;
    let models = || ensure_feature_models(&dir);
    if keep_trying(DOWNLOAD_AGAIN, stop, waiting, models).is_none() {
        return Ok(());
    }
    let models = Arc::new(FeatureModels::load(&dir)?);
    let mut detector = Detector::new(models, words);
    let open = || Recorder::start(microphone);
    let Some(mut recorder) = keep_trying(MIC_CHECK, stop, waiting, open) else {
        return Ok(());
    };
    let mut rate = recorder.rate();
    let mut resampler = Resampler::new(rate);
    // Only to know the room's noise floor, so the request can tell speech from it at once.
    let mut room = Vad::new(rate, Duration::from_secs(1));
    let names: Vec<String> = detector.words.iter().map(|w| w.phrase.clone()).collect();
    log::info!("listening for {}", names.join(", "));
    let mut sound_at = Instant::now();
    let mut checked_at = Instant::now();
    let mut media_at = Instant::now();
    let mut lost = false;
    // The last sound given to the detector (see `KEPT_BEFORE`).
    let mut before = VecDeque::new();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(40));
        let raw = recorder.drain();
        let now = Instant::now();
        if !raw.is_empty() {
            sound_at = now;
            shared.set_listening(true);
            if lost {
                log::info!("the microphone is back: {}", recorder.name());
                lost = false;
            }
        }
        // A microphone that went away is opened again, as many times as it takes, and a better
        // one that comes back is switched to (not in the middle of a request).
        if now.duration_since(checked_at) >= MIC_CHECK {
            checked_at = now;
            let silent = now.duration_since(sound_at) >= MIC_SILENT;
            if silent {
                shared.set_listening(false);
            }
            if silent && !lost {
                log::warn!("no sound from the microphone; opening it again until it is back");
                lost = true;
            }
            let switch = !silent && !shared.busy() && recorder.better_one_exists(microphone);
            if silent || switch {
                match Recorder::start(microphone) {
                    Ok(new) => {
                        if switch {
                            log::info!("switching to the microphone {}", new.name());
                        }
                        recorder = new;
                        rate = recorder.rate();
                        resampler = Resampler::new(rate);
                        room = Vad::new(rate, Duration::from_secs(1));
                        detector.reset();
                        before.clear();
                        continue;
                    }
                    Err(e) if switch => log::warn!("could not open the other microphone: {e:#}"),
                    Err(_) => {} // still gone: tried again at the next check
                }
            }
        }
        if now.duration_since(media_at) >= MEDIA_CHECK {
            media_at = now;
            if !shared.busy() && release_for_media() {
                let Some(again) = wait_out_media(microphone, shared, stop, recorder) else {
                    break;
                };
                recorder = again;
                rate = recorder.rate();
                resampler = Resampler::new(rate);
                room = Vad::new(rate, Duration::from_secs(1));
                detector.reset();
                before.clear();
                sound_at = Instant::now();
                continue;
            }
        }
        if raw.is_empty() {
            continue;
        }
        room.feed(&raw);
        if shared.wanted.load(Ordering::Relaxed) {
            shared.open_tap(rate, room.floor_db(), SHIFT_UNCLAIMED, Vec::new());
            shared.wanted.store(false, Ordering::Relaxed);
        }
        if shared.feed_tap(&raw) {
            before.clear();
            continue;
        }
        if shared.deaf() {
            before.clear();
            detector.reset();
            resampler.reset();
            continue;
        }
        keep_last(
            &mut before,
            &raw,
            (KEPT_BEFORE.as_secs_f32() * rate as f32) as usize,
        );
        let sound = resampler.push(&raw);
        if let Some(heard) = detector.feed(&sound, |_| {})? {
            log::info!(
                "heard {:?} ({:.2})",
                detector.words[heard.word].phrase,
                heard.score
            );
            let with_name = std::mem::take(&mut before).into();
            shared.open_tap(rate, room.floor_db(), TAP_UNCLAIMED, with_name);
            detector.reset();
            resampler.reset();
            room = Vad::new(rate, Duration::from_secs(1)).with_floor(room.floor_db());
            on_wake(heard.word);
        }
    }
    Ok(())
}

/// How a word's name reads in the menu: its model's phrase ("wayfinder" → "Wayfinder").
pub fn display_name(name: &str) -> String {
    Word::find(name)
        .map(|w| w.phrase)
        .unwrap_or_else(|_| name.to_string())
}

/// Lowercase letters and digits only, accents removed: to compare names.
fn plain(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter_map(|c| match c {
            'á' | 'à' | 'ä' | 'â' => Some('a'),
            'é' | 'è' | 'ë' | 'ê' => Some('e'),
            'í' | 'ì' | 'ï' | 'î' => Some('i'),
            'ó' | 'ò' | 'ö' | 'ô' => Some('o'),
            'ú' | 'ù' | 'ü' | 'û' => Some('u'),
            c if c.is_alphanumeric() => Some(c),
            _ => None,
        })
        .collect()
}

/// Takes a spoken wake word off the start of a transcript: "Wayfinder, where is…" → "where is…".
pub fn strip_name<'a>(text: &'a str, phrases: &[String]) -> &'a str {
    let text = text.trim_start();
    // Where each word ends.
    let ends: Vec<usize> = text
        .char_indices()
        .filter(|(_, c)| c.is_whitespace())
        .map(|(i, _)| i)
        .chain([text.len()])
        .collect();
    for target in phrases.iter().map(|p| plain(p)).filter(|t| !t.is_empty()) {
        for &end in &ends {
            let said = plain(&text[..end]);
            if said == target {
                return text[end..].trim_start_matches(|c: char| {
                    c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ':' | ';' | '-')
                });
            }
            if !target.starts_with(&said) {
                break;
            }
        }
    }
    text
}

/// `strip_name` for a recording known to hold the name, from when it was heard: it may have been
/// written in another way ("Guayfinder, skip that song"), or a word said before it ("Oye,
/// Wayfinder…"). Everything up to the name goes; a text without anything like it is left as it is.
pub fn strip_called<'a>(text: &'a str, phrases: &[String]) -> &'a str {
    let exact = strip_name(text, phrases);
    if exact.len() < text.trim_start().len() {
        return exact;
    }
    let words: Vec<(usize, &str)> = text
        .split_whitespace()
        .map(|w| (w.as_ptr() as usize - text.as_ptr() as usize + w.len(), w))
        .collect();
    let mut best: Option<(usize, usize)> = None;
    for from in 0..words.len().min(3) {
        let mut said = String::new();
        for &(end, word) in words[from..].iter().take(4) {
            said.push_str(&plain(word));
            for target in phrases.iter().map(|p| plain(p)) {
                // A short name is too close to other words ("Nova", "nota") for any mistake.
                let letters = target.chars().count();
                let allowed = if letters < 6 { 0 } else { letters / 3 };
                let wrong = distance(&said, &target);
                if wrong <= allowed && best.is_none_or(|(w, _)| wrong < w) {
                    best = Some((wrong, end));
                }
            }
        }
    }
    let end = best.map_or(0, |(_, end)| end);
    text[end..].trim_start_matches(|c: char| {
        c.is_whitespace() || matches!(c, ',' | '.' | '!' | '?' | ':' | ';' | '-')
    })
}

/// How many letters must be added, dropped or changed to make one word of the other.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut before = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let changed = before + usize::from(x != *y);
            before = row[j + 1];
            row[j + 1] = changed.min(before + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_listener_waits_for_its_microphone_and_its_models() {
        use std::cell::Cell;
        let every = Duration::from_millis(5);
        let stop = AtomicBool::new(false);
        let (tries, told) = (Cell::new(0), Cell::new(0));
        let waiting = |_: &anyhow::Error| told.set(told.get() + 1);
        // The headset is connected later.
        let microphone = keep_trying(every, &stop, &waiting, || {
            tries.set(tries.get() + 1);
            if tries.get() < 4 {
                bail!("there is no microphone");
            }
            Ok("headset")
        });
        assert_eq!(microphone, Some("headset"));
        assert_eq!((tries.get(), told.get()), (4, 1), "told once");
        // Turned off in the menu while it waits.
        let never = keep_trying(every, &stop, &waiting, || -> Result<()> {
            stop.store(true, Ordering::Relaxed);
            bail!("there is no network")
        });
        assert_eq!(never, None);
        // The PC is locked while the microphone is being opened, and then before another try.
        let opened = Cell::new(0);
        stop.store(false, Ordering::Relaxed);
        for _ in 0..2 {
            let microphone = keep_trying(every, &stop, &waiting, || {
                opened.set(opened.get() + 1);
                stop.store(true, Ordering::Relaxed);
                Ok("headset")
            });
            assert_eq!(microphone, None);
        }
        assert_eq!(opened.get(), 1, "closed, and not opened again");
    }

    #[test]
    fn media_is_asked_about_every_so_often_while_it_plays() {
        let every = Duration::from_millis(200);
        let mut last = Instant::now().checked_sub(every).unwrap();
        assert!(due(&mut last, every));
        assert!(!due(&mut last, every), "it was just asked");
        std::thread::sleep(every);
        assert!(due(&mut last, every));
    }

    #[test]
    fn a_name_brings_what_was_said_before_it_was_known() {
        let mut kept = VecDeque::new();
        keep_last(&mut kept, &[1.0, 2.0], 3);
        keep_last(&mut kept, &[3.0, 4.0], 3);
        assert_eq!(kept, [2.0, 3.0, 4.0]);

        let shared = Shared::default();
        shared.open_tap(16_000, None, TAP_UNCLAIMED, kept.into());
        assert!(shared.feed_tap(&[5.0]));
        // The task asks for the sound too: the same tap, with its beginning.
        shared.open_tap(16_000, None, SHIFT_UNCLAIMED, Vec::new());
        assert_eq!(shared.take_tap().unwrap().before, [2.0, 3.0, 4.0]);
        assert_eq!(shared.drain(), [5.0], "apart from the sound since");

        // Nothing is left of it once the listener stops (the PC is locked).
        shared.close_tap();
        shared.open_tap(16_000, None, TAP_UNCLAIMED, vec![1.0]);
        shared.close_tap();
        assert!(shared.take_tap().is_none());
        assert!(shared.tap.lock().unwrap().before.is_empty());
    }

    /// The hotkey while the listener holds the microphone: the request reads the listener's sound.
    #[test]
    fn a_request_by_hand_reads_the_listeners_microphone() {
        let shared = Arc::new(Shared::default());
        // Nobody listens for names: the request opens the microphone itself, at once.
        let started = Instant::now();
        assert!(shared.tap_from_now(Duration::from_secs(5)).is_none());
        // Nor is a sound that was asked for (Shift, the answer to a question) waited for.
        shared.want_tap();
        assert!(shared.asked_tap(Duration::from_secs(5)).is_none());
        assert!(started.elapsed() < Duration::from_secs(1));

        shared.set_listening(true);
        let listener = {
            let shared = shared.clone();
            std::thread::spawn(move || {
                while !shared.wanted.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                shared.open_tap(48_000, Some(-60.0), SHIFT_UNCLAIMED, Vec::new());
                shared.wanted.store(false, Ordering::Relaxed);
            })
        };
        let info = shared.tap_from_now(Duration::from_secs(5)).unwrap();
        listener.join().unwrap();
        assert_eq!((info.rate, info.floor_db), (48_000, Some(-60.0)));
        assert!(info.before.is_empty(), "there was no name");
        shared.close_tap();

        // A microphone that stopped sending sound: not waited for long, and the name is heard
        // again after.
        assert!(shared.tap_from_now(Duration::from_millis(30)).is_none());
        assert!(!shared.wanted.load(Ordering::Relaxed));
    }

    #[test]
    fn a_name_whisper_wrote_another_way_is_taken_off() {
        let names = vec!["Wayfinder".to_string(), "Nova".to_string()];
        for (heard, request) in [
            ("Wayfinder, skip that song", "skip that song"),
            ("Guayfinder, salta esa canción", "salta esa canción"),
            ("Wai fainder: ¿dónde está?", "¿dónde está?"),
            ("Oye, Wayfinder, para.", "para."),
            (
                "Wayfinder, abre la carpeta Wayfinder",
                "abre la carpeta Wayfinder",
            ),
            ("Wayfinder.", ""),
            // Without anything like the name, all of it is the request.
            ("Skip that song", "Skip that song"),
            ("Nueva nota", "Nueva nota"),
            ("Open my folder", "Open my folder"),
            ("Find the settings window", "Find the settings window"),
        ] {
            assert_eq!(strip_called(heard, &names), request, "{heard}");
        }
    }

    #[test]
    fn a_tap_nobody_reads_is_not_opened_later() {
        let shared = Shared::default();
        shared.want_tap();
        assert!(shared.wanted.load(Ordering::Relaxed));
        shared.close_tap();
        assert!(!shared.wanted.load(Ordering::Relaxed));
        assert!(!shared.feed_tap(&[0.1; 160]), "the name can be heard again");
        // Without one asked for there is nothing to wait for.
        let started = Instant::now();
        shared.wait_for_tap(Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn the_name_is_heard_except_while_a_request_is_recorded() {
        let shared = Shared::default();
        shared.set_busy(true);
        assert!(!shared.deaf());
        shared.set_recording(true);
        assert!(shared.deaf());
    }

    #[test]
    fn a_tap_not_yet_taken_keeps_its_sound_when_asked_again() {
        let shared = Shared::default();
        shared.open_tap(16_000, None, Duration::from_secs(3), Vec::new());
        assert!(shared.feed_tap(&[0.5; 160]));
        shared.open_tap(16_000, None, Duration::from_secs(15), Vec::new());
        assert_eq!(shared.tap.lock().unwrap().samples.len(), 160);
        assert!(shared.tap.lock().unwrap().unclaimed >= Duration::from_secs(15));
        // Once taken, asking again starts afresh.
        assert!(shared.take_tap().is_some());
        shared.open_tap(16_000, None, Duration::from_secs(15), Vec::new());
        assert!(shared.tap.lock().unwrap().samples.is_empty());
    }

    #[test]
    fn the_built_in_word_loads() {
        let w = Word::parse(BUILT_IN[0].1).unwrap();
        assert_eq!(w.name, "wayfinder");
        assert!(w.threshold > 0.0 && w.threshold < 1.0);
    }

    #[test]
    fn the_name_is_taken_off_the_request() {
        let names = vec!["Wayfinder".to_string(), "Nightly Bot".to_string()];
        assert_eq!(
            strip_name("Wayfinder, where is the history?", &names),
            "where is the history?"
        );
        assert_eq!(
            strip_name("way finder. ¿Dónde está?", &names),
            "¿Dónde está?"
        );
        assert_eq!(strip_name("Nightly bot: open it", &names), "open it");
        assert_eq!(
            strip_name("where is the way finder", &names),
            "where is the way finder"
        );
        assert_eq!(
            strip_name("Wayfinders are cool", &names),
            "Wayfinders are cool"
        );
    }

    #[test]
    fn a_tap_waits_only_for_its_request() {
        let shared = Shared::default();
        assert!(shared.take_tap().is_none());
        shared.open_tap(48_000, Some(-60.0), TAP_UNCLAIMED, Vec::new());
        assert!(shared.feed_tap(&[0.1, 0.2]));
        let info = shared.take_tap().unwrap();
        assert_eq!(info.rate, 48_000);
        assert!(shared.take_tap().is_none(), "taken once");
        assert_eq!(shared.drain(), vec![0.1, 0.2]);
        shared.close_tap();
        assert!(!shared.feed_tap(&[0.3]));
    }
}
