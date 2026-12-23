//! Spoken replies: the answer is said out loud as well as shown.
//!
//! Two voices (`[voice] engine`):
//!
//! - `windows`: the voices installed in Windows (Settings → Time & language → Speech), through
//!   WinRT's `SpeechSynthesizer`. Nothing to set up and fast (about 40 ms for a sentence); how
//!   natural it sounds depends on the voices installed, and a language with no voice stays
//!   silent.
//! - `kokoro`: Kokoro-82M (Apache 2.0), a small neural voice that sounds far more natural, in
//!   English and Spanish among others. The same server also says replies in Microsoft's online
//!   neural voices (a voice named `edge:<name>`, through edge-tts, when it is installed in that
//!   Python): free and natural, but the reply's text goes to Microsoft, so the menu says so, and
//!   a reply about a private window is never said by them (see `private_voice_for`).
//!   `kokoro_server.py` runs it with a Python that has kokoro-onnx; it starts and stops with the model servers, on the CPU at low priority (about
//!   1.5 s for a sentence with 2 threads, 1.2 s with 4). With onnxruntime-directml it tries the
//!   GPU first, but Kokoro's model does not run on DirectML today.
//!
//! A thread of its own makes and plays the sound, so the next request never waits for it; a newer
//! reply replaces one not yet said, and a new request stops the one being said. The sound plays
//! from memory with `PlaySound`.
//!
//! Kokoro takes time in proportion to the text, so a reply is said in parts: its sentences, the
//! long ones cut at a comma. The first part plays as soon as it is made and the next is made
//! while it plays, so the voice starts after one sentence's wait instead of the whole reply's.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use log::{info, warn};

use crate::brain::Language;
use crate::config::{self, VoiceConfig};
use crate::logged;
use crate::platform::audio;
use crate::servers::Running;

/// The Kokoro server's script, written next to the data on first use.
pub const KOKORO_SCRIPT: &str = include_str!("../tts/kokoro_server.py");
/// How long the Kokoro model may take to load, from the start of its server: past that, another
/// voice says what cannot wait.
const KOKORO_LOAD: Duration = Duration::from_secs(15);
/// How long the Kokoro server may take to make a part of a reply: a sentence with a local voice,
/// and all of it with an online one (about 4 s).
const LOCAL_LIMIT: Duration = Duration::from_secs(20);
const ONLINE_LIMIT: Duration = Duration::from_secs(10);
/// A voice that failed is not tried again for this long, so each reply does not wait for it.
const VOICE_REST: Duration = Duration::from_secs(5 * 60);

/// Where the Kokoro server's script is kept; written (again) when it differs from this build's.
pub fn kokoro_script() -> Result<PathBuf> {
    let dir = config::data_dir()?.join("tts");
    let path = dir.join("kokoro_server.py");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(KOKORO_SCRIPT) {
        std::fs::create_dir_all(&dir)?;
        std::fs::write(&path, KOKORO_SCRIPT)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(path)
}

// ---------------------------------------------------------------------------------------------
// Playing

/// The sound playing now, kept while it plays.
static PLAYING: Mutex<Vec<u8>> = Mutex::new(Vec::new());
/// Counts the calls to `stop`: a reply asked for before the last one is not said, or not finished.
static STOPS: AtomicU64 = AtomicU64::new(0);
/// Replies asked for, and the latest the voice is done with (said, cut short or replaced).
static ASKED: AtomicU64 = AtomicU64::new(0);
static FINISHED: AtomicU64 = AtomicU64::new(0);
/// When the last sound played ends.
static SOUND_ENDS: Mutex<Option<Instant>> = Mutex::new(None);

/// Sounds made ahead of time, for a reply known before it is said: (voice, text, WAV).
static READY: Mutex<Vec<(String, String, Vec<u8>)>> = Mutex::new(Vec::new());
/// Sounds being made ahead of time now: (voice, text).
static MAKING: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
/// The most sounds kept ready.
const READY_MAX: usize = 4;

/// The sound of `text` made ahead of time, if it was; one still being made is waited for, since
/// it is further along than a new one would be.
fn take_ready(voice: &str, text: &str) -> Option<Vec<u8>> {
    let making = || {
        MAKING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|(v, t)| v == voice && t == text)
    };
    let started = Instant::now();
    while making() && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut ready = READY.lock().unwrap_or_else(|e| e.into_inner());
    let at = ready.iter().position(|(v, t, _)| v == voice && t == text)?;
    Some(ready.remove(at).2)
}

/// What to do the moment a reply begins to sound (show its caption, so the words on screen and
/// the voice come together). Done once: when the voice begins, at once when there is nothing to
/// say or the voice fails, or after a limit when the voice is late; never when the reply is cut
/// or replaced before it sounds.
#[derive(Clone)]
pub struct OnStart(Arc<Mutex<Option<Then>>>);

type Then = Box<dyn FnOnce(Option<Fallback>) + Send>;

impl OnStart {
    /// `then` gets what to tell the user about the voice, when it is not the one picked.
    pub fn new(then: impl FnOnce(Option<Fallback>) + Send + 'static, limit: Duration) -> Self {
        let me = Self(Arc::new(Mutex::new(Some(Box::new(then)))));
        let late = me.clone();
        let _ = std::thread::Builder::new()
            .name("caption".into())
            .spawn(move || {
                std::thread::sleep(limit);
                late.run(None);
            });
        me
    }

    /// Whether it was done now, and not before.
    fn run(&self, fallback: Option<Fallback>) -> bool {
        let then = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(then) = then else {
            return false;
        };
        then(fallback);
        true
    }

    fn cancel(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

/// The tone that says "your turn to speak": two short rising notes, soft.
pub fn turn_tone() -> Vec<u8> {
    const RATE: u32 = 24_000;
    let mut pcm = Vec::new();
    for (hz, ms) in [(660.0_f32, 70), (990.0_f32, 110)] {
        let n = (RATE as usize * ms) / 1000;
        let fade = (RATE as usize * 8) / 1000;
        for i in 0..n {
            let edge = (i.min(n - 1 - i) as f32 / fade as f32).min(1.0);
            let t = i as f32 / RATE as f32;
            let sample = (2.0 * std::f32::consts::PI * hz * t).sin() * 0.22 * edge;
            pcm.push((sample * f32::from(i16::MAX)) as i16);
        }
    }
    pcm_wav(&pcm, RATE, 1)
}

/// Waits until every reply asked for has been said or stopped (at most `limit`): before listening
/// for an answer, so the microphone does not hear the question.
pub fn wait_until_said(limit: Duration) {
    let started = Instant::now();
    while speaking() && started.elapsed() < limit {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Whether a reply is being said, or made to be said.
pub fn speaking() -> bool {
    let ends = *SOUND_ENDS.lock().unwrap_or_else(|e| e.into_inner());
    FINISHED.load(Ordering::SeqCst) < ASKED.load(Ordering::SeqCst)
        || ends.is_some_and(|e| Instant::now() < e)
}

/// Plays a part of a reply, a WAV file held in memory, without waiting for it to end: when that
/// will be, or `None` when the reply was stopped (`stops` is `STOPS` when it was asked for). That
/// is looked at with the sound locked, as `stop` does, so a part made just as the user takes the
/// turn is not said.
fn play(wav: Vec<u8>, stops: u64) -> Option<Instant> {
    let mut playing = PLAYING.lock().unwrap_or_else(|e| e.into_inner());
    if STOPS.load(Ordering::SeqCst) != stops {
        return None;
    }
    // A little past its length, so the next part does not cut off its last sound.
    let ends = Instant::now() + wav_length(&wav) + Duration::from_millis(80);
    audio::stop();
    *playing = wav;
    if let Err(e) = audio::play(&playing, false) {
        warn!("{e:#}");
        return None;
    }
    *SOUND_ENDS.lock().unwrap_or_else(|e| e.into_inner()) = Some(ends);
    Some(ends)
}

/// Plays a WAV file held in memory and returns when it ends.
pub fn play_and_wait(wav: &[u8]) {
    stop();
    if let Err(e) = audio::play(wav, true) {
        warn!("{e:#}");
    }
}

/// Stops what is being said, and the parts of it not yet said. Nobody waits for them any more
/// (see `wait_until_said`), not even for one still being made.
pub fn stop() {
    let _playing = PLAYING.lock().unwrap_or_else(|e| e.into_inner());
    STOPS.fetch_add(1, Ordering::SeqCst);
    FINISHED.fetch_max(ASKED.load(Ordering::SeqCst), Ordering::SeqCst);
    *SOUND_ENDS.lock().unwrap_or_else(|e| e.into_inner()) = None;
    audio::stop();
}

// ---------------------------------------------------------------------------------------------
// Making the sound

/// The voices installed in the system: (name, language).
pub fn windows_voices() -> Result<Vec<(String, String)>> {
    audio::voices()
}

/// An installed voice for the language: the first whose name contains `wanted`, or the first for
/// the language.
fn windows_voice(lang: Language, wanted: &str) -> Result<Option<String>> {
    let prefix = match lang {
        Language::English => "en",
        Language::Spanish => "es",
    };
    let wanted = wanted.to_lowercase();
    let mut first = None;
    for (name, tag) in audio::voices()? {
        if !tag.to_lowercase().starts_with(prefix) {
            continue;
        }
        if !wanted.is_empty() && name.to_lowercase().contains(&wanted) {
            return Ok(Some(name));
        }
        first.get_or_insert(name);
    }
    Ok(first)
}

/// The sentence in an installed voice, as WAV; `None` when there is none for the language.
pub fn windows_wav(text: &str, lang: Language, voice: &str, speed: f32) -> Result<Option<Vec<u8>>> {
    let Some(voice) = windows_voice(lang, voice)? else {
        return Ok(None);
    };
    audio::synthesize(text, &voice, speed.clamp(0.5, 3.0)).map(Some)
}

/// A voice the menu offers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Voice {
    /// A Kokoro voice ("ef_dora"), or `edge:` and a Microsoft online voice.
    pub id: &'static str,
    pub name: &'static str,
    pub lang: Language,
    pub female: bool,
    /// Said by Microsoft's online service: the reply's text leaves the computer.
    pub online: bool,
}

const fn voice(id: &'static str, name: &'static str, lang: Language, female: bool) -> Voice {
    Voice {
        id,
        name,
        lang,
        female,
        online: id.len() > 5
            && id.as_bytes()[0] == b'e'
            && id.as_bytes()[1] == b'd'
            && id.as_bytes()[4] == b':',
    }
}

/// The voices the menu offers, the local ones first; the best-sounding of each kind.
pub const VOICES: &[Voice] = &[
    voice("ef_dora", "Dora", Language::Spanish, true),
    voice("em_alex", "Alex", Language::Spanish, false),
    voice("em_santa", "Santa", Language::Spanish, false),
    voice(
        "edge:es-MX-DaliaNeural",
        "Dalia (México)",
        Language::Spanish,
        true,
    ),
    voice(
        "edge:es-MX-JorgeNeural",
        "Jorge (México)",
        Language::Spanish,
        false,
    ),
    voice(
        "edge:es-ES-ElviraNeural",
        "Elvira (España)",
        Language::Spanish,
        true,
    ),
    voice(
        "edge:es-ES-AlvaroNeural",
        "Álvaro (España)",
        Language::Spanish,
        false,
    ),
    voice(
        "edge:es-US-PalomaNeural",
        "Paloma (EE. UU.)",
        Language::Spanish,
        true,
    ),
    voice(
        "edge:es-US-AlonsoNeural",
        "Alonso (EE. UU.)",
        Language::Spanish,
        false,
    ),
    voice("af_heart", "Heart", Language::English, true),
    voice("af_bella", "Bella", Language::English, true),
    voice("am_michael", "Michael", Language::English, false),
    voice("am_fenrir", "Fenrir", Language::English, false),
    voice("bf_emma", "Emma (British)", Language::English, true),
    voice("bm_george", "George (British)", Language::English, false),
    voice("edge:en-US-AvaNeural", "Ava", Language::English, true),
    voice(
        "edge:en-US-AndrewNeural",
        "Andrew",
        Language::English,
        false,
    ),
    voice("edge:en-US-EmmaNeural", "Emma", Language::English, true),
    voice("edge:en-US-BrianNeural", "Brian", Language::English, false),
    voice(
        "edge:en-GB-HollieNeural",
        "Hollie (British)",
        Language::English,
        true,
    ),
    voice(
        "edge:en-GB-OliverNeural",
        "Oliver (British)",
        Language::English,
        false,
    ),
];

/// The voice settings and the voice to say a reply in `lang` with: the one picked in the menu,
/// else the settings' (`english` / `spanish`), else Kokoro's default.
pub fn voice_for(
    lang: Language,
    settings: &VoiceConfig,
    state: &crate::config::State,
) -> (VoiceConfig, String) {
    let mut settings = settings.clone();
    if let Some(picked) = state.voice(lang)
        && VOICES.iter().any(|v| v.id == picked && v.lang == lang)
    {
        // The menu's voices are all said by the Kokoro server.
        settings.engine = "kokoro".into();
        return (settings, picked.to_string());
    }
    let voice = match lang {
        Language::English => settings.english.clone(),
        Language::Spanish => settings.spanish.clone(),
    };
    let voice = if voice.is_empty() && settings.engine.eq_ignore_ascii_case("kokoro") {
        kokoro_default(lang).to_string()
    } else {
        voice
    };
    (settings, voice)
}

/// `voice_for`, for a reply about a private window: when the voice picked is an online one, the
/// local Kokoro voice says it, since the reply's text would leave the computer.
pub fn private_voice_for(
    lang: Language,
    settings: &VoiceConfig,
    state: &crate::config::State,
) -> (VoiceConfig, String) {
    let (settings, voice) = voice_for(lang, settings, state);
    if is_online(&voice) {
        (settings, kokoro_default(lang).to_string())
    } else {
        (settings, voice)
    }
}

/// Whether a voice is one of Microsoft's online ones.
fn is_online(voice: &str) -> bool {
    voice.starts_with("edge:")
}

/// Kokoro's voice for the language when the settings name none.
pub fn kokoro_default(lang: Language) -> &'static str {
    match lang {
        Language::English => "af_heart",
        Language::Spanish => "ef_dora",
    }
}

/// The Kokoro server, when it was started: where it is, and its process.
#[derive(Clone)]
pub struct Kokoro {
    pub url: String,
    pub running: Running,
}

/// The Kokoro model takes longer to load than a reply can wait: nothing is wrong with the voice.
#[derive(Debug)]
struct StillLoading;

impl std::fmt::Display for StillLoading {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the Kokoro voice is still loading")
    }
}

impl std::error::Error for StillLoading {}

/// The sentence from the Kokoro server, as WAV. Waits for the server to load the first time, as
/// long as it runs: with something missing (its Python, its models) it ends at once.
pub fn kokoro_wav(
    server: &Kokoro,
    text: &str,
    lang: Language,
    voice: &str,
    speed: f32,
) -> Result<Vec<u8>> {
    let base_url = &server.url;
    let asking = |limit: Duration| -> ureq::Agent {
        crate::servers::local_agent()
            .timeout_connect(Some(Duration::from_secs(1)))
            .timeout_global(Some(limit))
            .http_status_as_error(false)
            .build()
            .into()
    };
    // It answers one request at a time, and only once loaded: a busy one is waited for.
    let health = asking(ONLINE_LIMIT);
    loop {
        if !server.running.still() {
            bail!("the Kokoro voice's server ended; see its log");
        }
        if matches!(health.get(format!("{base_url}/health")).call(), Ok(r) if r.status() == 200) {
            break;
        }
        match server.running.loading_since {
            Some(since) if since.elapsed() < KOKORO_LOAD => {
                std::thread::sleep(Duration::from_millis(200))
            }
            Some(_) => return Err(StillLoading.into()),
            None => bail!("the Kokoro voice's server does not answer"),
        }
    }
    // What is said goes to that server and to no other program.
    if !server.running.has_its_port() {
        bail!("another program has the port of the Kokoro voice's server");
    }
    let voice = if voice.is_empty() {
        kokoro_default(lang)
    } else {
        voice
    };
    let body = serde_json::json!({
        "text": text,
        "voice": voice,
        "lang": match lang {
            Language::English => "en-us",
            Language::Spanish => "es",
        },
        "speed": speed.clamp(0.5, 2.0),
    });
    let limit = if is_online(voice) {
        ONLINE_LIMIT
    } else {
        LOCAL_LIMIT
    };
    let mut reply = asking(limit)
        .post(format!("{base_url}/speak"))
        .send_json(&body)
        .context("the Kokoro voice")?;
    if reply.status() != 200 {
        let why = reply.body_mut().read_to_string().unwrap_or_default();
        bail!("the Kokoro voice's server says: {why}");
    }
    let mp3 = reply
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|kind| kind.contains("mpeg"));
    let sound = reply.body_mut().read_to_vec()?;
    // An online voice comes as MP3, which the player does not take.
    if mp3 { mp3_to_wav(sound) } else { Ok(sound) }
}

/// Decodes an MP3 (an online voice's reply) into a WAV.
pub fn mp3_to_wav(mp3: Vec<u8>) -> Result<Vec<u8>> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::DecoderOptions;
    use symphonia::core::errors::Error;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let source = MediaSourceStream::new(Box::new(std::io::Cursor::new(mp3)), Default::default());
    let mut hint = Hint::new();
    hint.mime_type("audio/mpeg");
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("reading the online voice's MP3")?;
    let mut format = probed.format;
    let track = format
        .default_track()
        .context("the online voice sent no sound")?;
    let track_id = track.id;
    let mut decoder =
        symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default())?;
    let mut rate = track.codec_params.sample_rate.unwrap_or(24_000);
    let mut channels = 1u16;
    let mut pcm: Vec<i16> = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            // A damaged frame: the rest still plays.
            Err(Error::DecodeError(_)) => continue,
            Err(e) => return Err(e.into()),
        };
        let spec = *decoded.spec();
        rate = spec.rate;
        channels = spec.channels.count() as u16;
        let mut samples = SampleBuffer::<i16>::new(decoded.capacity() as u64, spec);
        samples.copy_interleaved_ref(decoded);
        pcm.extend_from_slice(samples.samples());
    }
    if pcm.is_empty() {
        bail!("the online voice's MP3 held no sound");
    }
    Ok(pcm_wav(&pcm, rate, channels))
}

/// 16-bit PCM samples as a WAV file.
fn pcm_wav(pcm: &[i16], rate: u32, channels: u16) -> Vec<u8> {
    let data = (pcm.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * u32::from(channels) * 2).to_le_bytes());
    out.extend_from_slice(&(channels * 2).to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data.to_le_bytes());
    for sample in pcm {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Which voice says it

/// A voice a reply can be said with.
#[derive(Debug, Clone, PartialEq)]
enum Way {
    /// One of the Kokoro server's: a local one, or an online one.
    Kokoro(String),
    /// One of Windows', by part of its name; empty, the first for the language.
    Windows(String),
}

impl Way {
    fn parts(&self, text: &str) -> Vec<String> {
        match self {
            Way::Kokoro(voice) => parts_for(text, voice),
            // Windows' voices take a few milliseconds for any length: one part is enough.
            Way::Windows(_) => vec![text.to_string()],
        }
    }
}

/// What the user is told, once, about a voice that did not work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// The online voice did not answer: the local Kokoro voice speaks.
    Local,
    /// Windows' voice speaks.
    Windows,
    /// No voice can say it.
    Silent,
}

/// The voices to say a reply with, the one picked first and then those that take its place:
/// a local Kokoro voice for an online one, and Windows' for both. `server`: the Kokoro server
/// runs. `resting`: whether a voice failed a moment ago.
fn ways(
    settings: &VoiceConfig,
    voice: &str,
    lang: Language,
    server: bool,
    resting: impl Fn(&str) -> bool,
) -> Vec<Way> {
    if !settings.engine.eq_ignore_ascii_case("kokoro") {
        return vec![Way::Windows(voice.to_string())];
    }
    let mut ways = Vec::new();
    if server {
        let local = kokoro_default(lang);
        let mut voices = vec![voice];
        if voice != local {
            voices.push(local);
        }
        ways.extend(
            voices
                .into_iter()
                .filter(|v| !resting(v))
                .map(|v| Way::Kokoro(v.to_string())),
        );
    }
    ways.push(Way::Windows(String::new()));
    ways
}

/// What to tell the user when `used` said a reply and `voice` was picked.
fn fallback(settings: &VoiceConfig, voice: &str, used: Option<&Way>) -> Option<Fallback> {
    match used {
        None => Some(Fallback::Silent),
        Some(Way::Kokoro(used)) => (used != voice).then_some(Fallback::Local),
        Some(Way::Windows(_)) => settings
            .engine
            .eq_ignore_ascii_case("kokoro")
            .then_some(Fallback::Windows),
    }
}

/// Voices that failed, and when.
static FAILED: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

/// A voice failed: it is not tried again for a while. Not one whose server is still loading, or
/// ended (it is started again with the next request).
fn set_aside(voice: &str, server: &Kokoro, why: &anyhow::Error) {
    if why.is::<StillLoading>() || !server.running.still() {
        return;
    }
    let mut failed = FAILED.lock().unwrap_or_else(|e| e.into_inner());
    failed.retain(|(v, _)| v != voice);
    failed.push((voice.to_string(), Instant::now()));
}

fn is_resting(voice: &str) -> bool {
    FAILED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|(v, at)| v == voice && at.elapsed() < VOICE_REST)
}

// ---------------------------------------------------------------------------------------------
// The speaking thread

enum Say {
    Text {
        text: String,
        lang: Language,
        settings: VoiceConfig,
        /// The voice to say it with (see `voice_for`).
        voice: String,
        kokoro: Option<Kokoro>,
        /// `STOPS` when it was asked for: a `stop` since then cancels it.
        stops: u64,
        /// Its number among the replies asked for (`ASKED`).
        id: u64,
        on_start: Option<OnStart>,
    },
}

/// Says replies on a thread of its own.
pub struct Speaker {
    tx: Sender<Say>,
}

impl Default for Speaker {
    fn default() -> Self {
        Self::new()
    }
}

impl Speaker {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        let _ = std::thread::Builder::new()
            .name("voice".into())
            .spawn(move || speak_replies(rx));
        Self { tx }
    }

    /// Makes the sound of `text` now, to say it later without waiting for the voice (a question
    /// about to be asked). Only its first part: the rest is made while the first plays.
    pub fn prepare(
        &self,
        text: &str,
        lang: Language,
        settings: &VoiceConfig,
        voice: String,
        kokoro: Option<Kokoro>,
    ) {
        let text = speakable(text);
        let way = ways(settings, &voice, lang, kokoro.is_some(), is_resting).remove(0);
        let (Way::Kokoro(voice), Some(kokoro), false) = (way, kokoro, text.is_empty()) else {
            return; // Windows' voices take a few milliseconds anyway
        };
        let speed = settings.speed;
        let Some(first) = parts_for(&text, &voice).into_iter().next() else {
            return;
        };
        let key = (voice.clone(), first.clone());
        MAKING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(key.clone());
        let _ = std::thread::Builder::new()
            .name("voice ahead".into())
            .spawn(move || {
                let made = kokoro_wav(&kokoro, &first, lang, &voice, speed);
                {
                    let mut ready = READY.lock().unwrap_or_else(|e| e.into_inner());
                    match made {
                        Ok(wav) => {
                            if ready.len() >= READY_MAX {
                                ready.remove(0);
                            }
                            ready.push((voice, first, wav));
                        }
                        Err(e) => {
                            warn!(
                                "could not make a reply ahead of time: {}",
                                logged::unquoted(&format!("{e:#}"))
                            );
                            set_aside(&voice, &kokoro, &e);
                        }
                    }
                }
                let mut making = MAKING.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(at) = making.iter().position(|k| *k == key) {
                    making.remove(at);
                }
            });
    }

    /// Says `text` once it is made, unless a newer reply comes first. `kokoro`: its server, when
    /// it runs.
    pub fn say(
        &self,
        text: &str,
        lang: Language,
        settings: &VoiceConfig,
        voice: String,
        kokoro: Option<Kokoro>,
        on_start: Option<OnStart>,
    ) {
        let text = speakable(text);
        if text.is_empty() {
            if let Some(on_start) = on_start {
                on_start.run(None);
            }
            return;
        }
        let _ = self.tx.send(Say::Text {
            text,
            lang,
            settings: settings.clone(),
            voice,
            kokoro,
            stops: STOPS.load(Ordering::SeqCst),
            id: ASKED.fetch_add(1, Ordering::SeqCst) + 1,
            on_start,
        });
    }
}

fn speak_replies(rx: Receiver<Say>) {
    // What the user was already told about each voice picked.
    let mut told: Vec<(String, Fallback)> = Vec::new();
    let mut pending: Option<Say> = None;
    loop {
        let mut next = match pending.take() {
            Some(next) => next,
            None => match rx.recv() {
                Ok(next) => next,
                Err(_) => return,
            },
        };
        // Only the latest reply is worth saying.
        while let Ok(newer) = rx.try_recv() {
            let Say::Text { on_start, .. } = &next;
            if let Some(on_start) = on_start {
                on_start.cancel();
            }
            next = newer;
        }
        let Say::Text {
            text,
            lang,
            settings,
            voice,
            kokoro,
            stops,
            id,
            on_start,
        } = next;
        let voice = voice.as_str();
        let stopped = || STOPS.load(Ordering::SeqCst) != stops;
        if stopped() {
            if let Some(on_start) = &on_start {
                on_start.cancel();
            }
            FINISHED.fetch_max(id, Ordering::SeqCst);
            continue;
        }
        let make = |way: &Way, part: &str| match (way, &kokoro) {
            (Way::Kokoro(voice), Some(server)) => match take_ready(voice, part) {
                Some(wav) => Ok(Some(wav)),
                // Making it ahead of time just failed.
                None if is_resting(voice) => Err(anyhow!("it failed a moment ago")),
                None => kokoro_wav(server, part, lang, voice, settings.speed).map(Some),
            },
            (Way::Kokoro(_), None) => Ok(None),
            (Way::Windows(voice), _) => windows_wav(part, lang, voice, settings.speed),
        };
        let started = Instant::now();
        // The first voice that makes the first part says the reply.
        let mut found = None;
        let mut loading = false;
        for way in ways(&settings, voice, lang, kokoro.is_some(), is_resting) {
            if loading && matches!(way, Way::Kokoro(_)) {
                continue;
            }
            let parts = way.parts(&text);
            let Some(first) = parts.first() else { break };
            match make(&way, first) {
                Ok(Some(wav)) => {
                    found = Some((way, parts, wav));
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    // A voice's server may say what it could not say.
                    warn!(
                        "could not say the reply with {way:?}: {}",
                        logged::unquoted(&format!("{e:#}"))
                    );
                    loading |= e.is::<StillLoading>();
                    if let (Way::Kokoro(voice), Some(server)) = (&way, &kokoro) {
                        set_aside(voice, server, &e);
                    }
                }
            }
            if stopped() {
                break;
            }
        }
        if stopped() {
            if let Some(on_start) = &on_start {
                on_start.cancel();
            }
            FINISHED.fetch_max(id, Ordering::SeqCst);
            continue;
        }
        // Told once for each voice picked, with the caption of the reply.
        let news = fallback(&settings, voice, found.as_ref().map(|(way, ..)| way))
            .filter(|&news| !loading && !told.contains(&(voice.to_string(), news)));
        if let Some(news) = news {
            warn!("the voice picked does not work: {news:?}");
        }
        let mut show = |on_start: &Option<OnStart>| {
            if on_start.as_ref().is_some_and(|o| o.run(news))
                && let Some(news) = news
            {
                told.push((voice.to_string(), news));
            }
        };
        let Some((way, parts, first)) = found else {
            show(&on_start);
            FINISHED.fetch_max(id, Ordering::SeqCst);
            continue;
        };
        let mut made = Some(Ok(Some(first)));
        let mut index = 0;
        while let Some(result) = made.take() {
            let wav = match result {
                Ok(Some(wav)) => wav,
                Ok(None) => break,
                // The caption shows all of it.
                Err(e) => {
                    warn!(
                        "could not say the rest of the reply: {}",
                        logged::unquoted(&format!("{e:#}"))
                    );
                    break;
                }
            };
            let Some(ends) = play(wav, stops) else {
                if let Some(on_start) = &on_start {
                    on_start.cancel();
                }
                break;
            };
            if index == 0 {
                info!(
                    "reply voiced in {} ms (part 1 of {})",
                    started.elapsed().as_millis(),
                    parts.len()
                );
                show(&on_start);
            }
            index += 1;
            let Some(part) = parts.get(index) else {
                break;
            };
            made = Some(make(&way, part));
            // Wait for this part to end; a stop or a newer reply cuts the rest.
            loop {
                if stopped() {
                    break;
                }
                let now = Instant::now();
                if now >= ends {
                    break;
                }
                match rx.recv_timeout((ends - now).min(Duration::from_millis(50))) {
                    Ok(newer) => {
                        pending = Some(newer);
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            if pending.is_some() || stopped() {
                break;
            }
        }
        FINISHED.fetch_max(id, Ordering::SeqCst);
    }
}

/// The parts a voice says `text` in. An online voice takes about the same time for any length
/// (most of it is the trip to the service), so it says it in one part; Kokoro takes time in
/// proportion to the text, so it says it sentence by sentence.
fn parts_for(text: &str, voice: &str) -> Vec<String> {
    if is_online(voice) {
        vec![text.to_string()]
    } else {
        parts(text)
    }
}

/// The reply cut into the parts the voice makes one at a time: its sentences, a long one cut at
/// a comma, and a very short one joined to the next, as a voice reads better with some context.
pub fn parts(text: &str) -> Vec<String> {
    /// A sentence longer than this many words is cut at a comma.
    const LONG: usize = 16;
    /// Fewer words than this are joined to the next part.
    const SHORT: usize = 4;
    let words = |s: &str| s.split_whitespace().count();

    let mut sentences = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        current.push(c);
        // "1.5" and "file.txt" do not end a sentence: only a mark followed by a space does.
        if matches!(c, '.' | '!' | '?' | '…' | ';')
            && chars.peek().is_none_or(|next| next.is_whitespace())
        {
            sentences.push(std::mem::take(&mut current));
        }
    }
    sentences.push(current);

    let mut pieces: Vec<String> = Vec::new();
    for sentence in sentences {
        let mut rest = sentence.trim();
        while words(rest) > LONG {
            let cut = rest
                .match_indices(", ")
                .map(|(i, _)| i + 1)
                .find(|&i| words(&rest[..i]) >= 6 && words(&rest[i..]) >= SHORT);
            let Some(cut) = cut else { break };
            pieces.push(rest[..cut].trim().to_string());
            rest = rest[cut..].trim();
        }
        if !rest.is_empty() {
            pieces.push(rest.to_string());
        }
    }

    let mut parts: Vec<String> = Vec::new();
    let mut short = String::new();
    for piece in pieces {
        let joined = if short.is_empty() {
            piece
        } else {
            format!("{short} {piece}")
        };
        if words(&joined) < SHORT {
            short = joined;
        } else {
            short.clear();
            parts.push(joined);
        }
    }
    if !short.is_empty() {
        match parts.last_mut() {
            Some(last) => {
                last.push(' ');
                last.push_str(&short);
            }
            None => parts.push(short),
        }
    }
    parts
}

/// How long a WAV file plays, from its format and data chunks; zero when it cannot be read.
pub fn wav_length(wav: &[u8]) -> Duration {
    let mut bytes_per_second = 0u32;
    let mut at = 12;
    while at + 8 <= wav.len() {
        let id = &wav[at..at + 4];
        let size = u32::from_le_bytes([wav[at + 4], wav[at + 5], wav[at + 6], wav[at + 7]]);
        let body = at + 8;
        if id == b"fmt " && body + 12 <= wav.len() {
            bytes_per_second =
                u32::from_le_bytes([wav[body + 8], wav[body + 9], wav[body + 10], wav[body + 11]]);
        } else if id == b"data" {
            if bytes_per_second == 0 {
                break;
            }
            // A stream written before its length was known says 0 or more than there is.
            let size = (size as usize).min(wav.len() - body);
            return Duration::from_secs_f64(size as f64 / bytes_per_second as f64);
        }
        at = body + size as usize + (size as usize & 1);
    }
    Duration::ZERO
}

/// The reply as it should sound: the quotes around control names and the symbols a voice would
/// spell out are left out.
pub fn speakable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '«' | '»' | '“' | '”' | '"' | '*' | '_' | '`' => {}
            '→' => out.push_str(", "),
            c => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_language_has_female_and_male_voices_local_and_online() {
        for lang in [Language::Spanish, Language::English] {
            for online in [false, true] {
                let of = |female| {
                    VOICES
                        .iter()
                        .any(|v| v.lang == lang && v.online == online && v.female == female)
                };
                assert!(of(true) && of(false), "{lang:?}, online: {online}");
            }
            assert!(VOICES.iter().any(|v| v.id == kokoro_default(lang)));
        }
        let mut ids: Vec<&str> = VOICES.iter().map(|v| v.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), VOICES.len(), "a voice is listed twice");
        assert!(VOICES.iter().all(|v| v.online == v.id.starts_with("edge:")));
    }

    #[test]
    fn the_voice_picked_in_the_menu_wins() {
        let settings = VoiceConfig {
            engine: "windows".into(),
            english: "Zira".into(),
            ..VoiceConfig::default()
        };
        let mut state = crate::config::State::default();
        let (s, voice) = voice_for(Language::English, &settings, &state);
        assert_eq!((s.engine.as_str(), voice.as_str()), ("windows", "Zira"));
        state.voice_en = "edge:en-US-AvaNeural".into();
        let (s, voice) = voice_for(Language::English, &settings, &state);
        assert_eq!(
            (s.engine.as_str(), voice.as_str()),
            ("kokoro", "edge:en-US-AvaNeural")
        );
        // A Spanish voice is never used for English.
        state.voice_en = "ef_dora".into();
        assert_eq!(voice_for(Language::English, &settings, &state).1, "Zira");
    }

    #[test]
    fn a_reply_about_a_private_window_is_never_said_online() {
        let mut settings = VoiceConfig {
            engine: "kokoro".into(),
            spanish: "edge:es-MX-DaliaNeural".into(),
            ..VoiceConfig::default()
        };
        let mut state = crate::config::State {
            voice_en: "edge:en-US-AvaNeural".into(),
            ..Default::default()
        };
        let private = |lang, settings: &VoiceConfig, state: &crate::config::State| {
            let (s, voice) = private_voice_for(lang, settings, state);
            (s.engine, voice)
        };
        let kokoro = |voice: &str| ("kokoro".to_string(), voice.to_string());
        // One set in the settings, and one picked in the menu.
        assert_eq!(
            private(Language::Spanish, &settings, &state),
            kokoro("ef_dora")
        );
        assert_eq!(
            private(Language::English, &settings, &state),
            kokoro("af_heart")
        );
        // A local voice is kept.
        state.voice_en = "am_michael".into();
        assert_eq!(
            private(Language::English, &settings, &state),
            kokoro("am_michael")
        );
        settings.engine = "windows".into();
        settings.spanish = "Sabina".into();
        assert_eq!(
            private(Language::Spanish, &settings, &state),
            ("windows".to_string(), "Sabina".to_string())
        );
    }

    #[test]
    fn another_voice_takes_the_place_of_one_that_does_not_work() {
        let kokoro = VoiceConfig {
            engine: "kokoro".into(),
            ..VoiceConfig::default()
        };
        let online = "edge:es-MX-DaliaNeural";
        let es = Language::Spanish;
        let local = |v: &str| Way::Kokoro(v.to_string());
        let windows = Way::Windows(String::new());
        let working = |_: &str| false;
        assert_eq!(
            ways(&kokoro, online, es, true, working),
            [local(online), local("ef_dora"), windows.clone()]
        );
        assert_eq!(
            ways(&kokoro, "ef_dora", es, true, working),
            [local("ef_dora"), windows.clone()]
        );
        // The online one failed a moment ago (the PC is offline): not tried for a while.
        assert_eq!(
            ways(&kokoro, online, es, true, |v| v == online),
            [local("ef_dora"), windows.clone()]
        );
        // Kokoro is not set up on this PC: nothing is waited for.
        assert_eq!(
            ways(&kokoro, online, es, false, working),
            std::slice::from_ref(&windows)
        );
        // Windows' voice, by the name in the settings: Kokoro is not asked for.
        let named = VoiceConfig::default();
        assert_eq!(
            ways(&named, "Sabina", es, true, working),
            [Way::Windows("Sabina".into())]
        );

        // What the user is told about it.
        assert_eq!(fallback(&kokoro, online, Some(&local(online))), None);
        assert_eq!(
            fallback(&kokoro, online, Some(&local("ef_dora"))),
            Some(Fallback::Local)
        );
        assert_eq!(
            fallback(&kokoro, online, Some(&windows)),
            Some(Fallback::Windows)
        );
        assert_eq!(fallback(&kokoro, online, None), Some(Fallback::Silent));
        assert_eq!(
            fallback(&named, "Sabina", Some(&Way::Windows("Sabina".into()))),
            None
        );
    }

    /// The answer of a Kokoro server at `url` to a sentence.
    fn say_with(url: &str, running: impl FnOnce(u16) -> Running) -> Result<Vec<u8>> {
        let port = url.rsplit(':').next().unwrap().parse().unwrap();
        let server = Kokoro {
            url: url.into(),
            running: running(port),
        };
        kokoro_wav(&server, "Hola", Language::Spanish, "ef_dora", 1.0)
    }

    /// A server that ended (no Python packages, no models) is not waited for.
    #[test]
    fn a_kokoro_server_that_ended_is_not_waited_for() {
        let started = Instant::now();
        let made = say_with("http://127.0.0.1:9", |port| {
            let mut child = std::process::Command::new("false").spawn().unwrap();
            let running = Running::started(&child, port, Some(Instant::now())).unwrap();
            child.wait().unwrap();
            running
        });
        assert!(!made.unwrap_err().is::<StillLoading>());
        // Nor is one started elsewhere that is gone.
        let made = say_with("http://127.0.0.1:9", |port| Running::adopted(4, port, None));
        assert!(!made.unwrap_err().is::<StillLoading>());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// One that takes too long to load is told apart: its voice is not set aside for it.
    #[test]
    fn a_kokoro_server_still_loading_is_told_apart() {
        let url = crate::stub::serve(|_, out| crate::stub::json(out, 503, "{}"));
        let long_ago = Instant::now().checked_sub(KOKORO_LOAD);
        let made = say_with(&url, |port| {
            Running::adopted(std::process::id(), port, long_ago)
        });
        assert!(made.unwrap_err().is::<StillLoading>());
    }

    /// A program that took the port while the server was starting is not told what is said.
    #[test]
    fn another_program_on_kokoros_port_is_not_told_what_is_said() {
        let told = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = told.clone();
        let url = crate::stub::serve(move |asked, out| {
            seen.fetch_or(asked.head.starts_with("post"), Ordering::SeqCst);
            crate::stub::json(out, 200, "{}");
        });
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let made = say_with(&url, |port| {
            Running::started(&child, port, Some(Instant::now())).unwrap()
        });
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(made.is_err());
        assert!(!told.load(Ordering::SeqCst));
    }

    /// The user takes the turn while a question is being made or said: nobody waits for its end,
    /// and what was being made of it is not said after.
    #[test]
    fn a_stop_ends_the_wait_for_what_was_being_said() {
        let stops = STOPS.load(Ordering::SeqCst);
        ASKED.fetch_add(1, Ordering::SeqCst);
        *SOUND_ENDS.lock().unwrap() = Some(Instant::now() + Duration::from_secs(60));
        let started = Instant::now();
        wait_until_said(Duration::from_millis(200));
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert!(speaking());
        stop();
        assert!(!speaking());
        let started = Instant::now();
        wait_until_said(Duration::from_secs(30));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(play(pcm_wav(&[0; 240], 24_000, 1), stops), None);
        assert!(SOUND_ENDS.lock().unwrap().is_none());
    }

    #[test]
    fn a_wav_header_says_how_to_play_the_samples() {
        let wav = pcm_wav(&[0, 1, -1, 2], 24_000, 1);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(wav.len(), 44 + 8);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 24_000);
    }

    /// Decodes a real MP3 when `WAYFINDER_TEST_MP3` names one (an online voice's reply).
    #[test]
    #[ignore]
    fn an_online_voice_mp3_becomes_a_wav() {
        let path = std::env::var("WAYFINDER_TEST_MP3").expect("WAYFINDER_TEST_MP3");
        let wav = mp3_to_wav(std::fs::read(path).unwrap()).unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        assert!(wav.len() > 10_000, "{} bytes", wav.len());
    }

    #[test]
    fn quotes_and_arrows_are_not_read_out() {
        assert_eq!(
            speakable("Usa «Historial» → a la derecha."),
            "Usa Historial , a la derecha."
        );
        assert_eq!(speakable("Use \"History\"."), "Use History.");
        assert_eq!(speakable("  "), "");
    }

    #[test]
    fn replies_are_said_a_sentence_at_a_time() {
        assert_eq!(
            parts("Version 1.5 is ready now. Open the Start menu and type Settings."),
            [
                "Version 1.5 is ready now.",
                "Open the Start menu and type Settings."
            ]
        );
        // A very short sentence goes with the next one, and a last short one with the one before.
        assert_eq!(
            parts("Listo. Abre el menú Inicio y busca Configuración. Eso es."),
            ["Listo. Abre el menú Inicio y busca Configuración. Eso es."]
        );
        // A long sentence is cut at a comma.
        let long = concat!(
            "Open Settings from the Start menu, then go to Personalization and choose ",
            "Background, where you can pick a picture or a solid color for the desktop."
        );
        let cut = parts(long);
        assert_eq!(cut.len(), 3, "{cut:?}");
        assert_eq!(cut[0], "Open Settings from the Start menu,");
        assert_eq!(
            cut.join(" "),
            long.split_whitespace().collect::<Vec<_>>().join(" ")
        );
        assert!(parts("").is_empty());
        assert_eq!(parts("Hola"), ["Hola"]);
    }

    #[test]
    fn a_caption_hook_runs_once_late_or_never_after_a_cancel() {
        use std::sync::atomic::AtomicUsize;
        let runs = Arc::new(AtomicUsize::new(0));
        let hook = |limit| {
            let runs = runs.clone();
            OnStart::new(
                move |_| {
                    runs.fetch_add(1, Ordering::SeqCst);
                },
                limit,
            )
        };
        let on_time = hook(Duration::from_millis(40));
        assert!(on_time.run(Some(Fallback::Local)));
        assert!(!on_time.run(None), "it is done once");
        let cut = hook(Duration::from_millis(40));
        cut.cancel();
        let _late = hook(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(200));
        // Once when the voice began, once late, never when cut.
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_turn_tone_is_short() {
        let tone = turn_tone();
        assert_eq!(&tone[..4], b"RIFF");
        let length = wav_length(&tone);
        assert!(length >= Duration::from_millis(150) && length <= Duration::from_millis(250));
    }

    #[test]
    fn an_online_voice_says_a_reply_in_one_part() {
        let text = "Escribo hola en el grupo. Lo envío ahora. ¿Lo envío?";
        assert_eq!(parts_for(text, "edge:es-MX-DaliaNeural"), [text]);
        assert!(parts_for(text, "ef_dora").len() > 1);
    }

    #[test]
    fn a_wav_says_how_long_it_plays() {
        // 24 kHz, mono, 16-bit: 48,000 bytes a second; 24,000 bytes of data are half a second.
        let mut wav = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&24_000u32.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&24_000u32.to_le_bytes());
        wav.resize(wav.len() + 24_000, 0);
        assert_eq!(wav_length(&wav), Duration::from_millis(500));
        assert_eq!(wav_length(b"not a wav"), Duration::ZERO);
    }

    #[test]
    fn the_kokoro_script_is_built_in() {
        assert!(KOKORO_SCRIPT.contains("/speak"));
        assert!(KOKORO_SCRIPT.contains("127.0.0.1"));
    }
}
