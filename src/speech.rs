//! Speech to text with Gemini (see `gemini::Gemini::transcribe`): one recording in, its text
//! out, in the language picked in the menu. The recording is made in memory and never kept.

use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::audio;
use crate::brain::Language;
use crate::gemini::Gemini;

#[derive(Debug, Clone, PartialEq)]
pub struct Heard {
    pub text: String,
    /// Too little sound for that many words: the text is then likely made up (see `is_noise`).
    pub silent: bool,
    pub took: Duration,
}

/// The least time a word takes to say, however fast: less sound than this for each word of a
/// transcript, and nobody said it.
const PER_WORD: Duration = Duration::from_millis(80);

/// The words of a text, to compare: lower case, without marks.
fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .collect::<String>()
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// Whether nothing was said in the recording a transcript of `words` words came from: it holds
/// too little sound for that many words (a click, a breath).
fn nothing_said(sound: Duration, words: usize) -> bool {
    sound < PER_WORD * words as u32
}

/// Writes down what was said in `lang`, from samples at `audio::RATE`.
pub fn transcribe(
    gemini: &Gemini,
    samples: &[f32],
    lang: Language,
    cancel: &AtomicBool,
) -> Result<Heard> {
    let started = Instant::now();
    let text = clean(&gemini.transcribe(audio::wav(samples), lang, cancel)?);
    let silent = nothing_said(audio::voiced(samples), words(&text).len());
    Ok(Heard {
        text,
        silent,
        took: started.elapsed(),
    })
}

/// A transcript can mark non-speech with tags such as `[BLANK_AUDIO]` or `(music)`; those are not
/// words the user said.
pub fn clean(text: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in text.chars() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' if depth > 0 => depth -= 1,
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Lines a speech model can write for silence or noise: subtitled videos end many clips with
/// them.
const NOISE: &[&str] = &[
    "gracias",
    "muchas gracias",
    "gracias por ver",
    "gracias por ver el video",
    "gracias por ver el vídeo",
    "gracias por ver este video",
    "gracias por ver este vídeo",
    "muchas gracias por ver el video",
    "muchas gracias por ver el vídeo",
    "subtítulos realizados por la comunidad de amara.org",
    "subtítulos por la comunidad de amara.org",
    "suscríbete",
    "suscríbete al canal",
    "suscríbete a mi canal",
    "no olvides suscribirte",
    "no olvides suscribirte al canal",
    "nos vemos en el próximo video",
    "nos vemos en el próximo vídeo",
    "hasta la próxima",
    "música",
    "bye",
    "bye bye",
    "thanks",
    "thank you",
    "thank you very much",
    "thank you so much",
    "thanks for watching",
    "thank you for watching",
    "thank you so much for watching",
    "thank you very much for watching",
    "subtitles by the amara.org community",
    "subscribe",
    "please subscribe",
    "subscribe to my channel",
    "please subscribe to my channel",
    "don't forget to subscribe",
    "see you next time",
    "see you in the next video",
    "you",
];

/// How the lines of `NOISE`, and others like them, begin. Someone may say these ("suscríbete a
/// este canal"), so they count only when nothing seems to have been said.
const NOISE_STARTS: &[&str] = &[
    "gracias por",
    "muchas gracias por",
    "subtítulos",
    "subtitulado por",
    "traducido por",
    "suscríbete",
    "no olvides suscribirte",
    "nos vemos en",
    "thanks for",
    "thank you",
    "subtitles by",
    "captions by",
    "transcribed by",
    "translated by",
    "subscribe",
    "please subscribe",
    "don't forget to",
    "see you",
];

/// Whether a transcript is not a request: empty, a lone sound, or lines a model makes up on
/// silence. `silent`: nothing seems to have been said (see `Heard::silent`), so a line that only
/// begins like those is one too.
pub fn is_noise(text: &str, silent: bool) -> bool {
    // By their words: "¡Suscríbete!" is "suscríbete".
    let is_line = |sentence: &str| {
        let said = words(sentence);
        said.is_empty()
            || NOISE.iter().any(|line| words(line) == said)
            || (silent && NOISE_STARTS.iter().any(|s| said.starts_with(&words(s))))
    };
    text.chars().filter(|c| c.is_alphanumeric()).count() < 2
        || is_line(text)
        // "¡Gracias por ver el video! ¡Suscríbete!"
        || text.split_inclusive(['.', '!', '?', '…']).all(is_line)
}

/// A transcript sometimes loops at the end of a request, saying a sentence or a few words again and
/// again ("…called Test. Now we're going to create a folder called Test. Now we're going to
/// create a folder c"). The text is cut where the loop starts repeating: one copy is kept.
pub fn without_repeats(text: &str) -> String {
    // A sentence said again (three words or more).
    let mut starts = vec![0];
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if matches!(c, '.' | '!' | '?' | '…')
            && chars.peek().is_some_and(|(_, next)| next.is_whitespace())
        {
            starts.push(i + c.len_utf8());
        }
    }
    starts.push(text.len());
    let sentences: Vec<Vec<String>> = starts
        .windows(2)
        .map(|w| words(&text[w[0]..w[1]]))
        .collect();
    for i in 1..sentences.len() {
        if sentences[i].len() >= 3 && sentences[..i].contains(&sentences[i]) {
            return text[..starts[i]].trim_end().to_string();
        }
    }
    // A few words said three times in a row, without a full stop.
    let all: Vec<&str> = text.split_whitespace().collect();
    let plain = words(text);
    if plain.len() == all.len() {
        for len in 2..=8 {
            for at in 0..plain.len().saturating_sub(3 * len - 1) {
                let first = &plain[at..at + len];
                if first == &plain[at + len..at + 2 * len]
                    && first == &plain[at + 2 * len..at + 3 * len]
                {
                    return all[..at + len].join(" ");
                }
            }
        }
    }
    text.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loops_are_cut() {
        assert_eq!(
            without_repeats(
                "Open the File Manager and create a new folder called Test. Now, we're going to \
                 create a new folder called Test. Now, we're going to create a new folder called \
                 Test. Now, we're going to create a new folder c"
            ),
            "Open the File Manager and create a new folder called Test. Now, we're going to \
             create a new folder called Test."
        );
        assert_eq!(
            without_repeats("go to settings go to settings go to settings go to"),
            "go to settings"
        );
        // Said once, or said twice on purpose, it stays.
        let once = "Abre el explorador. Luego crea una carpeta.";
        assert_eq!(without_repeats(once), once);
        let twice = "Close it. Close it.";
        assert_eq!(without_repeats(twice), twice);
        assert_eq!(without_repeats("very very good"), "very very good");
    }

    #[test]
    fn too_little_sound_for_the_words_is_silence() {
        assert!(!nothing_said(Duration::from_secs(1), 3));
        assert!(nothing_said(Duration::from_millis(60), 3));
    }

    #[test]
    fn a_recording_is_written_down_and_cleaned() {
        let (url, _) =
            crate::gemini::tests::stub(vec![crate::gemini::tests::says(" (music) Open the menu ")]);
        let gemini = Gemini::to_stub(&url, &Default::default());
        let heard = transcribe(
            &gemini,
            &vec![0.3; 16_000],
            Language::English,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(heard.text, "Open the menu");
    }

    #[test]
    fn silence_lines_are_not_requests() {
        for text in [
            "",
            " Gracias por ver el video. ",
            "Thank you.",
            "¡Gracias por ver el video!",
            "¡Suscríbete!",
            "¡Suscríbete al canal!",
            "¡Gracias por ver el video! ¡Suscríbete!",
            "Subtítulos realizados por la comunidad de Amara.org",
            "Subtitles by the Amara.org community",
            "Thank you so much for watching!",
            "Don't forget to subscribe.",
            "- Thank you.",
        ] {
            assert!(is_noise(text, false), "{text}");
        }
        for text in [
            "¿Dónde está el historial?",
            "gracias, ahora abre el menú",
            "Gracias. Ahora abre el menú.",
            "Sí",
            "Para",
        ] {
            assert!(!is_noise(text, false), "{text}");
            assert!(!is_noise(text, true), "{text}");
        }
    }

    /// Lines that only begin like those are dropped when nothing seems to have been said.
    #[test]
    fn silence_drops_more_lines() {
        for text in [
            "¡Suscríbete a este canal!",
            "Subtítulos por María José Bustamante",
            "Thank you for joining us today.",
            "Gracias por acompañarnos, nos vemos en la próxima clase.",
        ] {
            assert!(!is_noise(text, false), "{text}");
            assert!(is_noise(text, true), "{text}");
        }
    }

    #[test]
    fn non_speech_tags_are_removed() {
        assert_eq!(clean(" [BLANK_AUDIO] "), "");
        assert_eq!(
            clean(" ¿Dónde está el historial? (music)"),
            "¿Dónde está el historial?"
        );
    }
}
