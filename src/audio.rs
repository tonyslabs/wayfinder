//! The microphone, and what the transcription needs from it.
//!
//! - The microphone is opened when a request starts and closed when it ends: the Windows
//!   microphone indicator shows exactly when Wayfinder hears you, and never otherwise.
//! - A small voice-activity detector ends the recording about a second after you stop talking.
//! - Speech is sent as 16 kHz mono; microphones give 44.1 or 48 kHz, often stereo.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// The sample rate of what is heard and sent.
pub const RATE: u32 = 16_000;

/// Records the microphone (or, for tests, plays a WAV file as if it were the microphone) into a
/// buffer that the caller drains as it goes.
pub struct Recorder {
    _stream: Option<cpal::Stream>,
    buffer: Arc<Mutex<Vec<f32>>>,
    /// How the channels are put together, and how loud each has been.
    mix: Arc<Mutex<Mix>>,
    rate: u32,
    /// The microphone's name as Windows gives it (empty for a file played as the microphone).
    name: String,
    /// A file played as the microphone: its samples and how far it has been played.
    fake: Option<(Vec<f32>, Instant)>,
    fake_pos: usize,
}

impl Recorder {
    /// Opens the microphone whose name contains `device` (any case), or the default one.
    /// With the environment variable `WAYFINDER_FAKE_MIC` set to a WAV file, that file is played
    /// instead, in real time, so the whole pipeline can be tested without speaking. Several files
    /// separated by `;` are played one per request, in turn.
    pub fn start(device: &str) -> Result<Self> {
        if let Ok(list) = std::env::var("WAYFINDER_FAKE_MIC") {
            static TURN: AtomicUsize = AtomicUsize::new(0);
            let files: Vec<&str> = list.split(';').filter(|f| !f.trim().is_empty()).collect();
            let path = files[TURN.fetch_add(1, Ordering::Relaxed) % files.len().max(1)].trim();
            let (samples, rate, mix) = read_wav_mixed(Path::new(path))?;
            log::info!("playing {path} as the microphone");
            return Ok(Self {
                _stream: None,
                buffer: Arc::new(Mutex::new(Vec::new())),
                mix: Arc::new(Mutex::new(mix)),
                rate,
                name: String::new(),
                fake: Some((samples, Instant::now())),
                fake_pos: 0,
            });
        }
        let host = cpal::default_host();
        let wanted = device.trim().to_lowercase();
        let chosen = if wanted.is_empty() {
            None
        } else {
            host.input_devices()?.find(|d| {
                d.description()
                    .is_ok_and(|desc| desc.name().to_lowercase().contains(&wanted))
            })
        };
        let device = match chosen {
            Some(d) => d,
            None => {
                if !wanted.is_empty() {
                    log::warn!("no microphone matches {device:?}; using the default one");
                }
                host.default_input_device()
                    .context("there is no microphone")?
            }
        };
        let name = device_name(&device).unwrap_or_default();
        let supported = device.default_input_config()?;
        let channels = supported.channels() as usize;
        let rate = supported.sample_rate();
        let config = supported.config();
        let buffer = Arc::new(Mutex::new(Vec::with_capacity(rate as usize * 20)));
        let mix = Arc::new(Mutex::new(Mix::new(rate)));
        let (sink, mixer) = (buffer.clone(), mix.clone());
        let stream = match supported.sample_format() {
            cpal::SampleFormat::F32 => device.build_input_stream(
                config,
                move |data: &[f32], _: &_| push(&sink, &mixer, data, channels, |s| s),
                on_error,
                None,
            )?,
            cpal::SampleFormat::I16 => device.build_input_stream(
                config,
                move |data: &[i16], _: &_| {
                    push(&sink, &mixer, data, channels, |s| s as f32 / 32768.0)
                },
                on_error,
                None,
            )?,
            cpal::SampleFormat::I32 => device.build_input_stream(
                config,
                move |data: &[i32], _: &_| {
                    push(&sink, &mixer, data, channels, |s| {
                        s as f32 / 2_147_483_648.0
                    })
                },
                on_error,
                None,
            )?,
            cpal::SampleFormat::U16 => device.build_input_stream(
                config,
                move |data: &[u16], _: &_| {
                    push(&sink, &mixer, data, channels, |s| {
                        (s as f32 - 32768.0) / 32768.0
                    })
                },
                on_error,
                None,
            )?,
            other => bail!("the microphone gives {other:?} samples, which Wayfinder does not read"),
        };
        stream.play()?;
        Ok(Self {
            _stream: Some(stream),
            buffer,
            mix,
            rate,
            name,
            fake: None,
            fake_pos: 0,
        })
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The level of each channel of what was recorded so far, in dBFS.
    pub fn channel_levels(&self) -> Vec<f32> {
        self.mix.lock().unwrap_or_else(|e| e.into_inner()).levels()
    }

    /// Whether another microphone should be recording instead of this one. With none named in
    /// the settings (`device` empty): Windows' default microphone is now another one, as when a
    /// headset comes back after Windows fell back to the webcam's. With one named: it was missing
    /// when this one was opened, and it is there now.
    pub fn better_one_exists(&self, device: &str) -> bool {
        // A file, or a device whose name Windows did not give: nothing to compare with.
        if self.fake.is_some() || self.name.is_empty() {
            return false;
        }
        let host = cpal::default_host();
        let wanted = device.trim().to_lowercase();
        if wanted.is_empty() {
            return host
                .default_input_device()
                .as_ref()
                .and_then(device_name)
                .is_some_and(|n| n != self.name);
        }
        if self.name.to_lowercase().contains(&wanted) {
            return false;
        }
        host.input_devices().is_ok_and(|mut devices| {
            devices.any(|d| device_name(&d).is_some_and(|n| n.to_lowercase().contains(&wanted)))
        })
    }

    /// The mono samples recorded since the last call, at `rate()`.
    pub fn drain(&mut self) -> Vec<f32> {
        if let Some((samples, started)) = &self.fake {
            let due = (started.elapsed().as_secs_f64() * self.rate as f64) as usize;
            let end = due.min(samples.len());
            let out = samples[self.fake_pos.min(end)..end].to_vec();
            self.fake_pos = end;
            // After the file, silence, as a quiet room would give.
            if end == samples.len() && out.is_empty() {
                return vec![0.0; (self.rate / 20) as usize];
            }
            return out;
        }
        std::mem::take(&mut *self.buffer.lock().unwrap())
    }
}

/// A device's name as Windows gives it.
fn device_name(device: &cpal::Device) -> Option<String> {
    device.description().ok().map(|d| d.name().to_string())
}

/// How often the microphone's stream errors are written to the log.
const MIC_ERROR_EVERY: Duration = Duration::from_secs(60);

/// When a microphone error was last logged, and how many came since.
static MIC_ERRORS: Mutex<Option<(Instant, u32)>> = Mutex::new(None);

/// The microphone's stream errors, at most one line a minute. A Bluetooth headset behind a cheap
/// dongle can report a lost buffer about eleven times a second, and the log would hold nothing
/// else; one line a minute with the count still says how bad it is.
fn on_error(e: cpal::Error) {
    let mut last = MIC_ERRORS.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    match last.as_mut() {
        Some((at, quiet)) if now.duration_since(*at) < MIC_ERROR_EVERY => *quiet += 1,
        _ => {
            match last.map_or(0, |(_, quiet)| quiet) {
                0 => log::warn!("microphone: {e}"),
                quiet => log::warn!("microphone: {e} (and {quiet} more since the last one logged)"),
            }
            *last = Some((now, 0));
        }
    }
}

/// The names of the microphones, the default one first.
pub fn microphones() -> Result<Vec<String>> {
    let host = cpal::default_host();
    let default = host.default_input_device().as_ref().and_then(device_name);
    let mut names: Vec<String> = host
        .input_devices()?
        .filter_map(|d| device_name(&d))
        .collect();
    if let Some(default) = default {
        names.retain(|n| *n != default);
        names.insert(0, default);
    }
    Ok(names)
}

/// The microphones as the system lists them: each one's name, and the bus it is on (`BTHHFENUM`
/// for a Bluetooth headset's hands-free microphone). The default one first.
pub fn capture_endpoints() -> Result<Vec<(String, String)>> {
    crate::platform::audio::capture_endpoints()
}

/// Whether the microphone the settings pick (`device`: part of its name; empty, Windows'
/// default) is a Bluetooth headset's hands-free one. While it is open, the headset plays
/// everything in call quality: mono and muffled.
pub fn is_hands_free(device: &str) -> bool {
    let wanted = device.trim().to_lowercase();
    capture_endpoints().is_ok_and(|all| {
        all.iter()
            .find(|(name, _)| wanted.is_empty() || name.to_lowercase().contains(&wanted))
            .is_some_and(|(_, bus)| bus.eq_ignore_ascii_case("BTHHFENUM"))
    })
}

fn push<T: Copy>(
    sink: &Mutex<Vec<f32>>,
    mix: &Mutex<Mix>,
    data: &[T],
    channels: usize,
    to_f32: impl Fn(T) -> f32,
) {
    let data: Vec<f32> = data.iter().map(|&s| to_f32(s)).collect();
    let mut mix = mix.lock().unwrap_or_else(|e| e.into_inner());
    mix.push(&data, channels, &mut sink.lock().unwrap());
}

/// A channel this far (in power: 6 dB) under the loudest one is left out of the mix.
const EMPTY_CHANNEL: f64 = 4.0;
/// What is left of a channel's loudness after each window, so an old noise is forgotten.
const FORGET: f64 = 0.999;
/// A channel's loudness is taken in windows this long (seconds), each without its mean: a
/// constant offset is not sound.
const WINDOW: f64 = 0.02;
/// The start of a recording says nothing of its channels: a plug or a switch clicks there.
const SETTLE: f64 = 0.15;
/// A channel is as loud as what it holds for this many windows in a row: a click is shorter.
const SUSTAINED: usize = 3;

/// What one channel has shown so far.
#[derive(Debug, Default, Clone)]
struct Channel {
    /// The window being filled: the sum of its samples and of their squares.
    sum: f64,
    squares: f64,
    /// The energy of the last whole windows.
    last: VecDeque<f64>,
    /// The loudest it has held lately (mean square).
    loud: f64,
    /// All of it: the sum of squares, for the log.
    all: f64,
}

/// Puts the channels of a microphone together. A USB interface gives two with the microphone
/// plugged into one: averaging both would halve the voice and add the other's noise, so a
/// channel much softer than the loudest one is left out.
#[derive(Debug)]
struct Mix {
    channels: Vec<Channel>,
    frames: u64,
    /// Frames in a window, and left out at the start.
    window: u64,
    settle: u64,
}

impl Mix {
    fn new(rate: u32) -> Self {
        Self {
            channels: Vec::new(),
            frames: 0,
            window: ((f64::from(rate) * WINDOW) as u64).max(1),
            settle: (f64::from(rate) * SETTLE) as u64,
        }
    }

    fn push(&mut self, data: &[f32], channels: usize, out: &mut Vec<f32>) {
        let channels = channels.max(1);
        if data.len() < channels {
            return;
        }
        self.channels.resize(channels, Channel::default());
        for frame in data.chunks_exact(channels) {
            let heard = self.frames >= self.settle;
            self.frames += 1;
            let whole = heard && (self.frames - self.settle).is_multiple_of(self.window);
            for (channel, &sample) in self.channels.iter_mut().zip(frame) {
                let sample = f64::from(sample);
                channel.all += sample * sample;
                if heard {
                    channel.sum += sample;
                    channel.squares += sample * sample;
                }
                if whole {
                    let n = self.window as f64;
                    let mean = channel.sum / n;
                    channel.last.push_back(channel.squares / n - mean * mean);
                    (channel.sum, channel.squares) = (0.0, 0.0);
                    channel.loud *= FORGET;
                    if channel.last.len() > SUSTAINED {
                        channel.last.pop_front();
                    }
                    if channel.last.len() == SUSTAINED {
                        let held = channel.last.iter().copied().fold(f64::MAX, f64::min);
                        channel.loud = channel.loud.max(held);
                    }
                }
            }
        }
        let most = self.channels.iter().map(|c| c.loud).fold(0.0, f64::max);
        let used: Vec<usize> = (0..channels)
            .filter(|&c| self.channels[c].loud * EMPTY_CHANNEL >= most)
            .collect();
        out.extend(
            data.chunks_exact(channels)
                .map(|frame| used.iter().map(|&c| frame[c]).sum::<f32>() / used.len() as f32),
        );
    }

    fn levels(&self) -> Vec<f32> {
        self.channels
            .iter()
            .map(|c| (10.0 * (c.all / self.frames.max(1) as f64 + 1e-18).log10()) as f32)
            .collect()
    }
}

/// The level a soft voice is brought up to, in dBFS (that of its loudest tenth).
const VOICE_TARGET: f32 = -20.0;
/// The most it is amplified, in dB.
const MOST_GAIN: f32 = 24.0;
/// A voice has to be this far over the room (dB): noise alone is not amplified.
const OVER_ROOM: f32 = 10.0;
/// Where the peaks stay under, in dBFS.
const PEAK: f32 = -1.0;

/// Amplifies a soft voice before it is sent; says by how many dB. `voice` and `floor` are the
/// levels the detector found (see `Vad`); with no voice nothing is changed.
pub fn normalize(samples: &mut [f32], voice: Option<f32>, floor: Option<f32>) -> f32 {
    let Some(voice) = voice else {
        return 0.0;
    };
    if floor.is_some_and(|floor| voice - floor < OVER_ROOM) || samples.is_empty() {
        return 0.0;
    }
    // All but the loudest thousandth: one click must not keep a soft voice soft.
    let mut sizes: Vec<f32> = samples.iter().map(|s| s.abs()).collect();
    let at = (sizes.len() - 1) * 999 / 1000;
    let (_, peak, _) = sizes.select_nth_unstable_by(at, f32::total_cmp);
    let room = PEAK - 20.0 * (*peak + 1e-9).log10();
    let gain = (VOICE_TARGET - voice).min(MOST_GAIN).min(room).max(0.0);
    let by = 10f32.powf(gain / 20.0);
    for s in samples {
        *s = (*s * by).clamp(-1.0, 1.0);
    }
    gain
}

/// What the voice-activity detector says after each chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Voice {
    /// Nothing said yet.
    Waiting,
    /// Speech has started.
    Speaking,
    /// Speech started and has been followed by enough silence: the request is over.
    Done,
}

/// How many frames the room's level is taken from: 3 s. What stays that long (music, a fan) is
/// the room; between a voice's words the room itself is heard, so a voice does not become it.
const ROOM_FRAMES: usize = 150;
/// How many frames in a row make a sound: 60 ms. Fewer are a click, or a gap in the stream.
const RUN: usize = 3;
/// Over this level (dBFS) the room is not quiet: something plays, or a fan is on.
const LOUD_ROOM: f32 = -50.0;
/// Nothing softer (dBFS) is taken for speech. A microphone with little gain gives a voice
/// close to it.
const QUIETEST_VOICE: f32 = -55.0;
/// How far under the voice (dB) a sound is still taken for it: a sentence's end is softer than
/// its start.
const VOICE_RANGE: f32 = 12.0;

/// An energy-based voice-activity detector. It follows the room's noise floor and calls a
/// 20 ms frame speech when it is 10 dB above that floor (and above -55 dBFS).
///
/// The request is over after `end_silence` without speech. Over music that would never come, or
/// come too soon, so there:
///
/// - The floor is the quietest moment of the last 3 s, so sound that goes on becomes the room.
/// - The silence is a third longer, since the soft parts of the words are under the music and
///   a pause seems longer than it is.
/// - The request is over too when, for twice `end_silence`, nothing came near the level of the
///   voice so far: what is still heard is somebody else, such as a TV.
pub struct Vad {
    frame: usize,
    pending: Vec<f32>,
    /// The levels of the last `ROOM_FRAMES` frames, oldest first.
    levels: VecDeque<f32>,
    speech_run: usize,
    silence_run: u32,
    started_at: Option<usize>,
    seen: usize,
    end_frames: u32,
    /// How many speech frames had each level, from -100 dBFS up in steps of 1 dB.
    voice: [u32; 100],
    /// Frames in a row as loud as the voice, and frames since the last `RUN` of them.
    near_run: usize,
    away: u32,
    /// The request is over: it stays so, whatever comes after.
    done: bool,
}

impl Vad {
    /// `end_silence`: how much silence after speech ends the request.
    pub fn new(rate: u32, end_silence: Duration) -> Self {
        let frame = (rate / 50) as usize;
        Self {
            frame,
            pending: Vec::new(),
            levels: VecDeque::with_capacity(ROOM_FRAMES + 1),
            speech_run: 0,
            silence_run: 0,
            started_at: None,
            seen: 0,
            end_frames: (end_silence.as_secs_f32() * 50.0).round().max(1.0) as u32,
            voice: [0; 100],
            near_run: 0,
            away: 0,
            done: false,
        }
    }

    /// Where speech started, in samples from the first one fed, once it has.
    pub fn speech_start(&self) -> Option<usize> {
        self.started_at
    }

    /// The room's noise level as followed so far, in dBFS: the quietest `RUN` frames of the last
    /// 3 s. One frame of digital silence, as a muted or noise-suppressed microphone gives, is
    /// not the room.
    pub fn floor_db(&self) -> Option<f32> {
        let levels: Vec<f32> = self.levels.iter().copied().collect();
        levels
            .windows(RUN.min(levels.len().max(1)))
            .map(|sound| sound.iter().copied().fold(f32::MIN, f32::max))
            .reduce(f32::min)
    }

    /// Starts from a known noise level instead of taking the first frame's: a recording that
    /// begins in the middle of speech still tells speech from the room.
    pub fn with_floor(mut self, floor_db: Option<f32>) -> Self {
        if let Some(floor) = floor_db {
            self.levels = VecDeque::from(vec![floor; ROOM_FRAMES]);
        }
        self
    }

    /// Takes the sound that came since the last call. Once `Done` it says so for good, and still
    /// follows the room: the wake word's listener keeps one only to know its noise level.
    pub fn feed(&mut self, samples: &[f32]) -> Voice {
        self.pending.extend_from_slice(samples);
        while self.pending.len() >= self.frame {
            let frame: Vec<f32> = self.pending.drain(..self.frame).collect();
            self.hear(level_db(&frame));
        }
        self.state()
    }

    /// Takes one frame, by its level.
    fn hear(&mut self, db: f32) {
        self.levels.push_back(db);
        if self.levels.len() > ROOM_FRAMES {
            self.levels.pop_front();
        }
        let floor = self.floor_db().unwrap_or(db);
        let near = self
            .voice_db()
            .is_some_and(|voice| db > voice - VOICE_RANGE);
        if db > (floor + 10.0).max(QUIETEST_VOICE) {
            self.speech_run += 1;
            self.silence_run = 0;
            self.voice[(db + 100.0).clamp(0.0, 99.0) as usize] += 1;
            if self.started_at.is_none() && self.speech_run >= RUN {
                // Speech began three frames ago.
                self.started_at = Some(self.seen.saturating_sub(2 * self.frame));
            }
        } else {
            self.speech_run = 0;
            if self.started_at.is_some() {
                self.silence_run += 1;
            }
        }
        self.seen += self.frame;
        if self.started_at.is_none() {
            return;
        }
        self.near_run = if near { self.near_run + 1 } else { 0 };
        self.away = if self.near_run >= RUN {
            0
        } else {
            self.away + 1
        };
        let silence = if floor > LOUD_ROOM {
            self.end_frames * 4 / 3
        } else {
            self.end_frames
        };
        self.done |= self.silence_run >= silence || self.away >= 2 * self.end_frames;
    }

    /// The level of the voice so far, in dBFS: what its loudest tenth is over. `None` before any
    /// speech.
    pub fn voice_db(&self) -> Option<f32> {
        let frames: u32 = self.voice.iter().sum();
        let mut louder = (frames / 10).max(4).min(frames.checked_sub(1)?);
        for (level, &count) in self.voice.iter().enumerate().rev() {
            if louder < count {
                return Some(level as f32 - 100.0);
            }
            louder -= count;
        }
        None
    }

    fn state(&self) -> Voice {
        match self.started_at {
            None => Voice::Waiting,
            Some(_) if self.done => Voice::Done,
            Some(_) => Voice::Speaking,
        }
    }
}

/// How loud a frame is, in dBFS.
fn level_db(frame: &[f32]) -> f32 {
    let rms = (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt();
    20.0 * (rms + 1e-9).log10()
}

/// How much of a recording (at `RATE`) is over its own quiet parts, as speech is over the room:
/// 10 dB over the level that a tenth of it stays under.
pub fn voiced(samples: &[f32]) -> Duration {
    const FRAME: usize = (RATE / 50) as usize;
    let frames = samples.as_chunks::<FRAME>().0;
    let levels: Vec<f32> = frames.iter().map(|f| level_db(f)).collect();
    let mut sorted = levels.clone();
    sorted.sort_by(f32::total_cmp);
    // Digital silence is no room to compare with.
    let quiet = sorted.get(sorted.len() / 10).map_or(0.0, |l| l.max(-70.0));
    let over = levels.iter().filter(|&&l| l > quiet + 10.0).count();
    Duration::from_millis(20) * over as u32
}

/// Resamples mono audio to 16 kHz: an 8th-order Butterworth low-pass at 7 kHz against
/// aliasing, then linear interpolation. Plenty for speech recognition.
pub fn to_16k(samples: &[f32], rate: u32) -> Vec<f32> {
    if rate == RATE || samples.is_empty() {
        return samples.to_vec();
    }
    let filtered = if rate > RATE {
        // The Q of each section of an 8th-order Butterworth filter.
        [0.509_796, 0.601_345, 0.899_976, 2.562_915]
            .iter()
            .fold(samples.to_vec(), |x, &q| {
                biquad_lowpass(&x, rate as f32, 7_000.0, q)
            })
    } else {
        samples.to_vec()
    };
    let step = rate as f64 / RATE as f64;
    let n = (samples.len() as f64 / step).floor() as usize;
    (0..n)
        .map(|i| {
            let pos = i as f64 * step;
            let j = pos as usize;
            let frac = (pos - j as f64) as f32;
            let a = filtered[j];
            let b = *filtered.get(j + 1).unwrap_or(&a);
            a + (b - a) * frac
        })
        .collect()
}

/// `to_16k` for a stream that comes in pieces: the filters and the position carry over from
/// one piece to the next, so the joins are seamless.
pub struct Resampler {
    rate: u32,
    sections: Vec<Biquad>,
    /// Where the next output sample falls, counted from the last input sample of the previous
    /// piece (index 0).
    at: f64,
    last: Option<f32>,
}

impl Resampler {
    pub fn new(rate: u32) -> Self {
        let sections = if rate > RATE {
            [0.509_796, 0.601_345, 0.899_976, 2.562_915]
                .iter()
                .map(|&q| Biquad::lowpass(rate as f32, 7_000.0, q))
                .collect()
        } else {
            Vec::new()
        };
        Self {
            rate,
            sections,
            at: 0.0,
            last: None,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.rate);
    }

    pub fn push(&mut self, samples: &[f32]) -> Vec<f32> {
        if self.rate == RATE || samples.is_empty() {
            return samples.to_vec();
        }
        let mut y = samples.to_vec();
        for s in &mut self.sections {
            s.run(&mut y);
        }
        // The previous piece's last sample, then this piece.
        let seq: Vec<f32> = self.last.into_iter().chain(y.iter().copied()).collect();
        let step = self.rate as f64 / RATE as f64;
        let mut out = Vec::with_capacity((samples.len() as f64 / step) as usize + 1);
        while self.at + 1.0 < seq.len() as f64 {
            let j = self.at as usize;
            let frac = (self.at - j as f64) as f32;
            out.push(seq[j] + (seq[j + 1] - seq[j]) * frac);
            self.at += step;
        }
        self.at -= (seq.len() - 1) as f64;
        self.last = seq.last().copied();
        out
    }
}

/// A second-order section that keeps its state between pieces.
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl Biquad {
    fn lowpass(rate: f32, cutoff: f32, q: f32) -> Self {
        let w0 = std::f32::consts::TAU * cutoff / rate;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 - cos) / 2.0 / a0,
            b1: (1.0 - cos) / a0,
            b2: (1.0 - cos) / 2.0 / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn run(&mut self, x: &mut [f32]) {
        for v in x {
            let x0 = *v;
            let y0 = self.b0 * x0 + self.b1 * self.x1 + self.b2 * self.x2
                - self.a1 * self.y1
                - self.a2 * self.y2;
            (self.x2, self.x1, self.y2, self.y1) = (self.x1, x0, self.y1, y0);
            *v = y0;
        }
    }
}

/// One second-order low-pass section (the RBJ cookbook's).
fn biquad_lowpass(x: &[f32], rate: f32, cutoff: f32, q: f32) -> Vec<f32> {
    let w0 = std::f32::consts::TAU * cutoff / rate;
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * q);
    let a0 = 1.0 + alpha;
    let b0 = (1.0 - cos) / 2.0 / a0;
    let b1 = (1.0 - cos) / a0;
    let b2 = b0;
    let a1 = -2.0 * cos / a0;
    let a2 = (1.0 - alpha) / a0;
    let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
    x.iter()
        .map(|&x0| {
            let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
            (x2, x1, y2, y1) = (x1, x0, y1, y0);
            y0
        })
        .collect()
}

/// 16-bit PCM WAV, mono, at `RATE`.
pub fn wav(samples: &[f32]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
    }
    out
}

/// Reads a 16-bit PCM WAV file (any rate, mono or stereo) as mono samples and its rate.
pub fn read_wav(path: &Path) -> Result<(Vec<f32>, u32)> {
    let (samples, rate, _) = read_wav_mixed(path)?;
    Ok((samples, rate))
}

fn read_wav_mixed(path: &Path) -> Result<(Vec<f32>, u32, Mix)> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    parse_wav(&bytes).with_context(|| format!("{} is not a 16-bit PCM WAV file", path.display()))
}

fn parse_wav(bytes: &[u8]) -> Result<(Vec<f32>, u32, Mix)> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        bail!("no RIFF/WAVE header");
    }
    let (mut channels, mut rate, mut bits) = (0u16, 0u32, 0u16);
    let mut pos = 12;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into()?) as usize;
        let body = &bytes[pos + 8..(pos + 8 + len).min(bytes.len())];
        if id == b"fmt " && body.len() >= 16 {
            let format = u16::from_le_bytes([body[0], body[1]]);
            channels = u16::from_le_bytes([body[2], body[3]]);
            rate = u32::from_le_bytes(body[4..8].try_into()?);
            bits = u16::from_le_bytes([body[14], body[15]]);
            if format != 1 && format != 0xFFFE {
                bail!("format {format} is not PCM");
            }
        } else if id == b"data" {
            if bits != 16 || channels == 0 {
                bail!("{bits}-bit audio with {channels} channels");
            }
            let all: Vec<f32> = body
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b) as f32 / 32768.0)
                .collect();
            let (mut mix, mut samples) = (Mix::new(rate), Vec::new());
            mix.push(&all, channels as usize, &mut samples);
            return Ok((samples, rate, mix));
        }
        pos += 8 + len + (len & 1);
    }
    bail!("no data chunk")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampling_in_pieces_matches_resampling_at_once() {
        let rate = 48_000;
        let x: Vec<f32> = (0..rate)
            .map(|i| {
                let t = i as f32 / rate as f32;
                (std::f32::consts::TAU * 440.0 * t).sin() * 0.5
                    + (std::f32::consts::TAU * 9_000.0 * t).sin() * 0.2
            })
            .collect();
        let whole = to_16k(&x, rate as u32);
        let mut r = Resampler::new(rate as u32);
        let mut pieces = Vec::new();
        let mut at = 0;
        for size in [1, 7, 480, 1919, 3000].iter().cycle() {
            if at >= x.len() {
                break;
            }
            let end = (at + size).min(x.len());
            pieces.extend(r.push(&x[at..end]));
            at = end;
        }
        assert!(
            whole.len().abs_diff(pieces.len()) <= 1,
            "{} vs {}",
            whole.len(),
            pieces.len()
        );
        let worst = whole
            .iter()
            .zip(&pieces)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 1e-4, "{worst}");
    }

    fn tone(freq: f32, rate: u32, seconds: f32, amplitude: f32) -> Vec<f32> {
        (0..(rate as f32 * seconds) as usize)
            .map(|i| amplitude * (std::f32::consts::TAU * freq * i as f32 / rate as f32).sin())
            .collect()
    }

    fn noise(rate: u32, seconds: f32, amplitude: f32) -> Vec<f32> {
        let mut x: u32 = 12345;
        (0..(rate as f32 * seconds) as usize)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                amplitude * ((x as f32 / u32::MAX as f32) * 2.0 - 1.0)
            })
            .collect()
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|s| s * s).sum::<f32>() / x.len() as f32).sqrt()
    }

    #[test]
    fn speech_followed_by_silence_ends_the_request() {
        let rate = 48_000;
        let mut audio = noise(rate, 0.5, 0.001);
        audio.extend(tone(300.0, rate, 1.0, 0.3));
        audio.extend(noise(rate, 1.2, 0.001));
        let mut vad = Vad::new(rate, Duration::from_millis(900));
        let mut last = Voice::Waiting;
        for chunk in audio.chunks(2400) {
            last = vad.feed(chunk);
            if last == Voice::Done {
                break;
            }
        }
        assert_eq!(last, Voice::Done);
        let start = vad.speech_start().unwrap() as f32 / rate as f32;
        assert!((0.45..0.55).contains(&start), "speech started at {start} s");
    }

    #[test]
    fn the_room_is_followed_long_after_a_request_without_piling_up() {
        let rate = 16_000;
        let mut vad = Vad::new(rate, Duration::from_secs(1));
        vad.feed(&noise(rate, 0.5, 0.001));
        vad.feed(&tone(300.0, rate, 0.5, 0.3));
        assert_eq!(vad.feed(&noise(rate, 1.2, 0.001)), Voice::Done);
        let before = vad.floor_db().unwrap();
        // A minute of a slightly louder room, as the listener hears it: a piece every 40 ms or so.
        for piece in noise(rate, 60.0, 0.0025).chunks(700) {
            assert_eq!(vad.feed(piece), Voice::Done);
            assert!(vad.pending.len() < vad.frame, "{} left", vad.pending.len());
        }
        assert!(vad.floor_db().unwrap() > before + 5.0);
    }

    const VAD_RATE: u32 = 16_000;

    /// A hum at this level (dBFS), swelling and falling 3 dB every half second as music does.
    fn music(seconds: f32, db: f32) -> Vec<f32> {
        let swell =
            |i: usize| 3.0 * (std::f32::consts::TAU * 2.0 * i as f32 / VAD_RATE as f32).sin();
        tone(220.0, VAD_RATE, seconds, std::f32::consts::SQRT_2)
            .iter()
            .enumerate()
            .map(|(i, s)| s * 10f32.powf((db + swell(i)) / 20.0))
            .collect()
    }

    /// Syllables of 160 ms at this level with 80 ms between them, 25 dB softer.
    fn talk(seconds: f32, db: f32) -> Vec<f32> {
        let syllable = VAD_RATE as usize * 240 / 1000;
        tone(300.0, VAD_RATE, seconds, std::f32::consts::SQRT_2)
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let soft = if i % syllable < syllable * 2 / 3 {
                    0.0
                } else {
                    25.0
                };
                s * 10f32.powf((db - soft) / 20.0)
            })
            .collect()
    }

    /// What is heard with something else sounding all along (as many seconds as it lasts).
    fn over(room: &[f32], said: &[Vec<f32>]) -> Vec<f32> {
        let said = said.concat().into_iter().chain(std::iter::repeat(0.0));
        room.iter().zip(said).map(|(r, s)| r + s).collect()
    }

    fn pause(seconds: f32) -> Vec<f32> {
        vec![0.0; (VAD_RATE as f32 * seconds) as usize]
    }

    /// When the detector says that the request is over, in seconds from the start.
    fn ends(mut vad: Vad, heard: &[f32]) -> Option<f32> {
        let piece = VAD_RATE as usize / 50;
        heard
            .chunks(piece)
            .position(|c| vad.feed(c) == Voice::Done)
            .map(|i| (i + 1) as f32 / 50.0)
    }

    /// The detector of a request after the wake word, which knows the room's level.
    fn after_the_name(room_db: f32) -> Vad {
        Vad::new(VAD_RATE, Duration::from_millis(900)).with_floor(Some(room_db))
    }

    /// A room at about -62 dBFS.
    fn quiet(seconds: f32) -> Vec<f32> {
        noise(VAD_RATE, seconds, 0.0014)
    }

    #[test]
    fn a_request_ends_over_music_and_over_a_tv() {
        // Music that began after the room was last quiet, and music the room already had.
        for (known, level) in [(-62.0, -35.0), (-38.0, -35.0), (-62.0, -28.0)] {
            let heard = over(&music(16.0, level), &[pause(0.3), talk(2.0, -15.0)]);
            let end = ends(after_the_name(known), &heard);
            assert!(
                end.is_some_and(|t| (2.9..4.8).contains(&t)),
                "music at {level}, known {known}: {end:?}"
            );
        }
        // Somebody else goes on talking, farther away.
        let tv = over(&quiet(16.0), &[talk(16.0, -35.0)]);
        let heard = over(&tv, &[pause(0.3), talk(2.0, -15.0)]);
        let end = ends(after_the_name(-62.0), &heard);
        assert!(end.is_some_and(|t| (2.9..4.8).contains(&t)), "{end:?}");
    }

    #[test]
    fn a_click_or_an_offset_on_the_empty_channel_does_not_leave_the_voice_out() {
        let voice = tone(300.0, RATE, 2.0, 0.1);
        for (offset, clicks) in [(0.0, true), (0.3, false), (0.3, true)] {
            let mut other = noise(RATE, 2.0, 0.002);
            for s in &mut other {
                *s += offset;
            }
            if clicks {
                // As the stream opens, and again later on.
                for at in [100, RATE as usize] {
                    other[at..at + 200].fill(1.0);
                }
            }
            let (mut mix, mut out) = (Mix::new(RATE), Vec::new());
            // In blocks, as a device gives them.
            for (v, o) in voice.chunks(441).zip(other.chunks(441)) {
                let block: Vec<f32> = o.iter().zip(v).flat_map(|(&o, &v)| [o, v]).collect();
                mix.push(&block, 2, &mut out);
            }
            let late = RATE as usize / 2;
            assert!(
                (rms(&out[late..]) - rms(&voice[late..])).abs() < 0.002,
                "offset {offset}, clicks {clicks}: {}",
                rms(&out[late..])
            );
        }
    }

    #[test]
    fn a_microphone_on_one_channel_keeps_its_level() {
        let voice = tone(300.0, RATE, 1.0, 0.1);
        let empty = noise(RATE, 1.0, 0.002);
        for left in [true, false] {
            // A 16-bit stereo WAV with the voice on one side and hiss on the other.
            let mut bytes = wav(&[]);
            bytes[22] = 2;
            let data: Vec<u8> = voice
                .iter()
                .zip(&empty)
                .flat_map(|(&v, &e)| if left { [v, e] } else { [e, v] })
                .flat_map(|s| ((s * 32767.0) as i16).to_le_bytes())
                .collect();
            bytes[40..44].copy_from_slice(&(data.len() as u32).to_le_bytes());
            bytes.extend(data);
            let (mono, _, mix) = parse_wav(&bytes).unwrap();
            assert!((rms(&mono) - rms(&voice)).abs() < 0.002, "{}", rms(&mono));
            let levels = mix.levels();
            assert!(
                (levels[usize::from(!left)] - -23.0).abs() < 1.0,
                "{levels:?}"
            );
            assert!(levels[usize::from(left)] < -55.0, "{levels:?}");
        }
        // Both sides of a stereo microphone are averaged.
        let both: Vec<f32> = voice.iter().flat_map(|&v| [v, v * 0.8]).collect();
        let (mut mix, mut out) = (Mix::new(RATE), Vec::new());
        mix.push(&both, 2, &mut out);
        assert!((rms(&out) - rms(&voice) * 0.9).abs() < 0.002);
    }

    #[test]
    fn a_soft_voice_is_amplified_and_noise_is_not() {
        let mut soft = tone(300.0, RATE, 1.0, 0.01);
        assert!((normalize(&mut soft, Some(-43.0), Some(-70.0)) - 23.0).abs() < 0.1);
        assert!((rms(&soft) - 0.1).abs() < 0.01);
        let mut far = tone(300.0, RATE, 1.0, 0.001);
        assert_eq!(normalize(&mut far, Some(-63.0), Some(-90.0)), MOST_GAIN);
        let hiss = noise(RATE, 1.0, 0.002);
        let mut same = hiss.clone();
        assert_eq!(normalize(&mut same, Some(-58.0), Some(-62.0)), 0.0);
        assert_eq!(normalize(&mut same, None, Some(-62.0)), 0.0);
        assert_eq!(same, hiss);
        // Never into clipping.
        let mut peaky = tone(300.0, RATE, 1.0, 0.7);
        normalize(&mut peaky, Some(-30.0), Some(-70.0));
        assert!(peaky.iter().all(|s| s.abs() <= 0.9));
    }

    #[test]
    fn short_pauses_do_not_cut_a_request() {
        let said = [pause(0.3), talk(1.5, -30.0), pause(1.1), talk(1.0, -30.0)];
        let vad = Vad::new(VAD_RATE, Duration::from_millis(1300));
        let end = ends(vad, &over(&quiet(10.0), &said)).unwrap();
        assert!((4.9..6.0).contains(&end), "{end}");
    }

    #[test]
    fn a_pause_does_not_end_a_request() {
        let said = [
            pause(0.3),
            talk(1.5, -18.0),
            pause(0.7),
            talk(1.5, -20.0),
            pause(0.7),
            talk(1.0, -18.0),
        ];
        let over_at = 5.7;
        for (room, known) in [
            (quiet(12.0), Some(-62.0)),
            (quiet(12.0), None),
            (music(12.0, -35.0), Some(-38.0)),
            (music(12.0, -35.0), Some(-62.0)),
            (music(12.0, -35.0), None),
        ] {
            let vad = Vad::new(VAD_RATE, Duration::from_millis(900)).with_floor(known);
            let end = ends(vad, &over(&room, &said));
            assert!(
                end.is_some_and(|t| (over_at + 0.7..over_at + 2.0).contains(&t)),
                "known {known:?}: {end:?}"
            );
        }
    }

    #[test]
    fn the_soft_end_of_a_sentence_is_still_the_request() {
        let said = [pause(0.3), talk(2.0, -15.0), talk(3.0, -25.0)];
        let end = ends(after_the_name(-62.0), &over(&quiet(9.0), &said)).unwrap();
        assert!((6.1..6.4).contains(&end), "{end}");
    }

    #[test]
    fn one_silent_frame_is_not_the_room() {
        // A fan at about -46 dBFS, and a frame of digital silence before and during the request.
        let mut heard = over(
            &noise(VAD_RATE, 9.0, 0.0087),
            &[pause(0.6), talk(2.0, -20.0)],
        );
        for at in [0.2, 1.5] {
            let at = (VAD_RATE as f32 * at) as usize;
            heard[at..at + VAD_RATE as usize / 50].fill(0.0);
        }
        for known in [Some(-46.0), None] {
            let vad = Vad::new(VAD_RATE, Duration::from_millis(900)).with_floor(known);
            let end = ends(vad, &heard);
            assert!(
                end.is_some_and(|t| (3.4..4.2).contains(&t)),
                "known {known:?}: {end:?}"
            );
        }
    }

    #[test]
    fn sound_that_goes_on_becomes_the_room() {
        let mut room = Vad::new(VAD_RATE, Duration::from_secs(1));
        room.feed(&quiet(2.0));
        assert!(room.floor_db().unwrap() < -60.0);
        room.feed(&music(3.5, -35.0));
        assert!((-39.0..-33.0).contains(&room.floor_db().unwrap()));
        room.feed(&quiet(0.1));
        assert!(room.floor_db().unwrap() < -60.0);
    }

    #[test]
    fn a_quiet_room_never_counts_as_speech() {
        let rate = 16_000;
        let mut vad = Vad::new(rate, Duration::from_millis(900));
        assert_eq!(vad.feed(&noise(rate, 3.0, 0.002)), Voice::Waiting);
    }

    #[test]
    fn the_sound_over_the_room_is_measured() {
        let mut request = noise(RATE, 0.5, 0.001);
        request.extend(tone(300.0, RATE, 1.0, 0.1));
        request.extend(noise(RATE, 0.9, 0.001));
        assert!(voiced(&request).abs_diff(Duration::from_secs(1)) < Duration::from_millis(50));
        let mut click = noise(RATE, 0.5, 0.001);
        click.extend(tone(300.0, RATE, 0.06, 0.1));
        click.extend(noise(RATE, 0.9, 0.001));
        assert!(voiced(&click) < Duration::from_millis(120));
        assert_eq!(voiced(&noise(RATE, 2.0, 0.002)), Duration::ZERO);
        assert_eq!(voiced(&[]), Duration::ZERO);
    }

    #[test]
    fn resampling_keeps_speech_and_removes_what_16k_cannot_hold() {
        let low = to_16k(&tone(1_000.0, 48_000, 1.0, 0.5), 48_000);
        assert_eq!(low.len(), 16_000);
        assert!((rms(&low[1000..]) - 0.5 / 2f32.sqrt()).abs() < 0.02);
        // 12 kHz cannot exist at 16 kHz; without the filter it would fold down to 4 kHz.
        let high = to_16k(&tone(12_000.0, 48_000, 1.0, 0.5), 48_000);
        assert!(
            rms(&high[1000..]) < 0.02,
            "aliased energy {}",
            rms(&high[1000..])
        );
    }

    #[test]
    fn wav_round_trips() {
        let samples = tone(440.0, RATE, 0.1, 0.5);
        let bytes = wav(&samples);
        assert_eq!(bytes.len(), 44 + samples.len() * 2);
        let (back, rate, _) = parse_wav(&bytes).unwrap();
        assert_eq!(rate, RATE);
        assert_eq!(back.len(), samples.len());
        assert!((back[100] - samples[100]).abs() < 1e-3);
    }

    /// Lists this PC's microphones and their bus: `cargo test -- --ignored --nocapture
    /// microphones_and_their_bus`.
    #[test]
    #[ignore = "reads this PC's devices"]
    fn microphones_and_their_bus() {
        for (name, bus) in capture_endpoints().unwrap() {
            println!("{bus:>12}  {name}");
        }
    }
}
