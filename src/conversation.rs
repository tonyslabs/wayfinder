//! The last few exchanges, so a follow-up is understood: "y ahora ciérralo" after opening an app,
//! "¿y la segunda?" after a question about a list, "tradúcelo" after a summary.
//!
//! Kept in memory only, for a few minutes after the last exchange, and never written anywhere: a
//! reply may repeat what was on screen. Gemini is never told about an exchange in a private
//! window.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::apps;

/// How many exchanges are kept.
const KEEP: usize = 4;
/// A conversation ends this long after its last exchange.
const IDLE: Duration = Duration::from_secs(5 * 60);
/// A follow-up of an answer in words is answered in words too, this soon after it.
const FOLLOW_WORDS: Duration = Duration::from_secs(2 * 60);
/// The longest a reply is when it is told back to the model.
const REPLY_CHARS: usize = 300;

/// How an exchange was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Pointed,
    Words,
    Did,
    /// Not answered: the user called the name while it was being thought about, to say it again
    /// or put it right ("Wayfinder, no, the other window").
    Cut,
}

#[derive(Debug, Clone)]
struct Turn {
    at: Instant,
    app: String,
    request: String,
    reply: String,
    kind: Kind,
    private: bool,
}

#[derive(Debug, Default)]
pub struct Conversation {
    turns: VecDeque<Turn>,
}

impl Conversation {
    /// Keeps an exchange: what was asked in `app`, and what was answered or done.
    pub fn add(&mut self, app: &str, request: &str, reply: &str, kind: Kind, private: bool) {
        self.expire(Instant::now());
        if request.trim().is_empty() {
            return;
        }
        self.turns.push_back(Turn {
            at: Instant::now(),
            app: app.to_string(),
            request: request.trim().to_string(),
            reply: short(reply.trim(), REPLY_CHARS),
            kind,
            private,
        });
        while self.turns.len() > KEEP {
            self.turns.pop_front();
        }
    }

    /// The exchanges still current, oldest first, as notes for the model, which is on another
    /// computer: it is never told about an exchange in a private window.
    pub fn notes(&mut self) -> Vec<String> {
        self.expire(Instant::now());
        self.turns
            .iter()
            .filter(|t| !t.private)
            .map(|t| {
                let answered = match t.kind {
                    Kind::Pointed => "you pointed and said",
                    Kind::Words => "you answered",
                    Kind::Did => "you did it and said",
                    Kind::Cut => {
                        return format!(
                            "Earlier, in {}, the user said \"{}\", then called you again \
                             before you answered: what they say now may correct or replace it.",
                            t.app, t.request
                        );
                    }
                };
                format!(
                    "Earlier, in {}, the user said \"{}\"; {answered} \"{}\".",
                    t.app, t.request, t.reply
                )
            })
            .collect()
    }

    /// Whether the last exchange was answered in words, a moment ago: "¿y la segunda?" after
    /// "¿qué dice el primer correo?" is then answered in words too.
    pub fn last_in_words(&mut self) -> bool {
        let now = Instant::now();
        self.expire(now);
        self.turns
            .back()
            .is_some_and(|t| t.kind == Kind::Words && now.duration_since(t.at) < FOLLOW_WORDS)
    }

    /// Whether the last exchange pointed at something, a moment ago ("¿y ese?" points again).
    pub fn last_pointed(&mut self) -> bool {
        let now = Instant::now();
        self.expire(now);
        self.turns
            .back()
            .is_some_and(|t| t.kind == Kind::Pointed && now.duration_since(t.at) < FOLLOW_WORDS)
    }

    pub fn is_empty(&mut self) -> bool {
        self.expire(Instant::now());
        self.turns.is_empty()
    }

    /// Forgets everything once the last exchange is older than `IDLE`.
    fn expire(&mut self, now: Instant) {
        if self
            .turns
            .back()
            .is_some_and(|t| now.duration_since(t.at) >= IDLE)
        {
            self.turns.clear();
        }
    }
}

/// At most `max` characters, with "…" when cut.
fn short(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// Words that start a request that goes on from the one before ("y…", "and…", "also…").
const FOLLOW_STARTS: &[&str] = &[
    "and", "also", "then", "again", "y", "tambien", "entonces", "otra vez", "de nuevo",
];

/// Words that point back at something said or shown before.
const BACK_WORDS: &[&str] = &[
    "it", "that", "those", "them", "there", "same", "other", "previous", "eso", "esa", "ese",
    "esos", "esas", "ahi", "alli", "mismo", "misma", "otro", "otra", "anterior", "segundo",
    "segunda", "second",
];

/// Pronouns joined to the end of a Spanish verb: "ciérralo", "tradúcela", "ábrelos".
const CLITICS: &[&str] = &["lo", "la", "los", "las", "le", "les"];

/// Whether a request goes on from the one before, so the conversation matters to it: it starts
/// with "y…" / "and…", points back ("eso", "that", "the other one"), or its first word is a
/// Spanish verb with a pronoun joined to it ("ciérralo", "resúmelo").
pub fn follows_up(text: &str) -> bool {
    let plain = apps::plain(text);
    let words: Vec<&str> = plain.split_whitespace().collect();
    let Some(first) = words.first() else {
        return false;
    };
    if FOLLOW_STARTS.iter().any(|f| {
        plain
            .strip_prefix(f)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    }) {
        return true;
    }
    if words.iter().any(|w| BACK_WORDS.contains(w)) {
        return true;
    }
    first.chars().count() > 4
        && CLITICS.iter().any(|c| first.ends_with(c))
        && looks_like_verb(first)
}

/// A first word such as "ciérralo" or "explícalo": a verb (it ends in -a, -e or -i before the
/// pronoun once accents are gone), not a noun that happens to end in "-la" ("escuela").
fn looks_like_verb(word: &str) -> bool {
    CLITICS.iter().any(|c| {
        word.strip_suffix(c).is_some_and(|stem| {
            stem.chars().count() >= 3
                && matches!(stem.chars().last(), Some('a' | 'e' | 'i' | 'z' | 'n'))
                && !matches!(stem, "escue" | "pelicu" | "ventana" | "pesta")
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follow_ups_are_told_apart() {
        for text in [
            "y ahora ciérralo",
            "And now close it",
            "¿Y la segunda?",
            "Tradúcelo al inglés",
            "Resúmelo",
            "What about the other one?",
            "Hazlo otra vez",
            "también el de abajo",
            "¿Y eso qué significa?",
        ] {
            assert!(follows_up(text), "{text}");
        }
        for text in [
            "Abre el explorador de archivos",
            "¿Dónde está la configuración?",
            "What does this error mean?",
            "Resume este correo",
            "La escuela",
            "",
        ] {
            assert!(!follows_up(text), "{text}");
        }
    }

    #[test]
    fn a_conversation_is_kept_for_a_while_and_private_turns_stay_local() {
        let mut c = Conversation::default();
        assert!(c.is_empty());
        c.add(
            "Notepad",
            "abre el bloc de notas",
            "Listo.",
            Kind::Did,
            false,
        );
        c.add(
            "Mail",
            "resume este correo",
            &"x".repeat(400),
            Kind::Words,
            true,
        );
        let told = c.notes();
        assert_eq!(told.len(), 1, "the private exchange is not for Gemini");
        assert!(told[0].contains("Notepad") && told[0].contains("you did it"));
        assert!(
            c.last_in_words(),
            "a follow-up of a private answer is known here"
        );
        for i in 0..6 {
            c.add(
                "App",
                &format!("q{i}"),
                &"x".repeat(400),
                Kind::Pointed,
                false,
            );
        }
        assert_eq!(c.notes().len(), KEEP);
        assert!(c.notes()[1].ends_with("…\"."), "a long reply is cut");
        assert!(!c.last_in_words());
        // A request cut short by the name: kept for the next one, which may correct it.
        c.add("Explorer", "abre la carpeta Fotos", "", Kind::Cut, false);
        let notes = c.notes();
        assert!(notes[KEEP - 1].contains("\"abre la carpeta Fotos\", then called you again"));
        assert!(
            !c.last_pointed() && !c.last_in_words(),
            "nothing was answered"
        );
        // Five idle minutes later, it is forgotten.
        let later = Instant::now() + IDLE;
        c.expire(later);
        assert!(c.is_empty());
    }
}
