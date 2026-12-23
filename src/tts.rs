//! Spoken replies: the answer is said out loud as well as shown.
//!
//! Only the system's voices, which are not on Linux yet (see `platform::audio`): the captions
//! show every answer meanwhile. A voice from Gemini is phase 5 (see `docs/LINUX.md`).
//!
//! A thread of its own makes and plays the sound, so the next request never waits for it; a newer
//! reply replaces one not yet said, and a new request stops the one being said.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use log::warn;

use crate::brain::Language;
use crate::config::VoiceConfig;
use crate::logged;
use crate::platform::audio;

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

/// What to do the moment a reply begins to sound (show its caption, so the words on screen and
/// the voice come together). Done once: when the voice begins, at once when there is nothing to
/// say or the voice fails, or after a limit when the voice is late; never when the reply is cut
/// or replaced before it sounds.
#[derive(Clone)]
pub struct OnStart(Arc<Mutex<Option<Then>>>);

type Then = Box<dyn FnOnce() + Send>;

impl OnStart {
    pub fn new(then: impl FnOnce() + Send + 'static, limit: Duration) -> Self {
        let me = Self(Arc::new(Mutex::new(Some(Box::new(then)))));
        let late = me.clone();
        let _ = std::thread::Builder::new()
            .name("caption".into())
            .spawn(move || {
                std::thread::sleep(limit);
                late.run();
            });
        me
    }

    /// Whether it was done now, and not before.
    fn run(&self) -> bool {
        let then = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(then) = then else {
            return false;
        };
        then();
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

/// Plays a reply, a WAV file held in memory, without waiting for it to end: when that
/// will be, or `None` when the reply was stopped (`stops` is `STOPS` when it was asked for). That
/// is looked at with the sound locked, as `stop` does, so a reply made just as the user takes the
/// turn is not said.
fn play(wav: Vec<u8>, stops: u64) -> Option<Instant> {
    let mut playing = PLAYING.lock().unwrap_or_else(|e| e.into_inner());
    if STOPS.load(Ordering::SeqCst) != stops {
        return None;
    }
    // A little past its length, so the next one does not cut off its last sound.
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
pub fn voices() -> Result<Vec<(String, String)>> {
    audio::voices()
}

/// An installed voice for the language: the first whose name contains `wanted`, or the first for
/// the language.
fn voice_for(lang: Language, wanted: &str) -> Result<Option<String>> {
    let wanted = wanted.to_lowercase();
    let mut first = None;
    for (name, tag) in audio::voices()? {
        if !tag.to_lowercase().starts_with(lang.code()) {
            continue;
        }
        if !wanted.is_empty() && name.to_lowercase().contains(&wanted) {
            return Ok(Some(name));
        }
        first.get_or_insert(name);
    }
    Ok(first)
}

/// The sentence in the settings' voice for its language, as WAV; `None` when there is no voice
/// for the language.
pub fn synthesize(text: &str, lang: Language, settings: &VoiceConfig) -> Result<Option<Vec<u8>>> {
    let wanted = match lang {
        Language::English => &settings.english,
        Language::Spanish => &settings.spanish,
    };
    let Some(voice) = voice_for(lang, wanted)? else {
        return Ok(None);
    };
    audio::synthesize(text, &voice, settings.speed.clamp(0.5, 3.0)).map(Some)
}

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

struct Say {
    text: String,
    lang: Language,
    settings: VoiceConfig,
    stops: u64,
    id: u64,
    on_start: Option<OnStart>,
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

    /// Says `text` once it is made, unless a newer reply comes first.
    pub fn say(
        &self,
        text: &str,
        lang: Language,
        settings: &VoiceConfig,
        on_start: Option<OnStart>,
    ) {
        let text = speakable(text);
        if text.is_empty() {
            if let Some(on_start) = on_start {
                on_start.run();
            }
            return;
        }
        let _ = self.tx.send(Say {
            text,
            lang,
            settings: settings.clone(),
            stops: STOPS.load(Ordering::SeqCst),
            id: ASKED.fetch_add(1, Ordering::SeqCst) + 1,
            on_start,
        });
    }
}

fn speak_replies(rx: Receiver<Say>) {
    while let Ok(mut next) = rx.recv() {
        // Only the latest reply is worth saying.
        while let Ok(newer) = rx.try_recv() {
            if let Some(on_start) = &next.on_start {
                on_start.cancel();
            }
            next = newer;
        }
        let stopped = || STOPS.load(Ordering::SeqCst) != next.stops;
        let wav = (!stopped()).then(|| synthesize(&next.text, next.lang, &next.settings));
        let played = match wav {
            Some(Ok(Some(wav))) => play(wav, next.stops).is_some(),
            Some(Ok(None)) => false,
            Some(Err(e)) => {
                warn!(
                    "could not say the reply: {}",
                    logged::unquoted(&format!("{e:#}"))
                );
                false
            }
            None => false,
        };
        if let Some(on_start) = &next.on_start {
            // The caption shows with the voice, or without it; not for a reply that was cut.
            if played || !stopped() {
                on_start.run();
            } else {
                on_start.cancel();
            }
        }
        FINISHED.fetch_max(next.id, Ordering::SeqCst);
    }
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
    fn quotes_and_arrows_are_not_read_out() {
        assert_eq!(
            speakable("Usa «Historial» → a la derecha."),
            "Usa Historial , a la derecha."
        );
        assert_eq!(speakable("Use \"History\"."), "Use History.");
        assert_eq!(speakable("  "), "");
    }

    #[test]
    fn a_caption_hook_runs_once_late_or_never_after_a_cancel() {
        use std::sync::atomic::AtomicUsize;
        let runs = Arc::new(AtomicUsize::new(0));
        let hook = |limit| {
            let runs = runs.clone();
            OnStart::new(
                move || {
                    runs.fetch_add(1, Ordering::SeqCst);
                },
                limit,
            )
        };
        let on_time = hook(Duration::from_millis(40));
        assert!(on_time.run());
        assert!(!on_time.run(), "it is done once");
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
}
