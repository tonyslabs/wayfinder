//! Music and other media by voice, at once and without the model: "skip that song", "pausa la
//! música", "set volume to 30%", "¿qué canción es esta?".
//!
//! - **What was asked** comes from the words alone ([`parse`]), in English, Spanish and the
//!   Spanglish people use ("eskipea esa canción"). Every word has to belong to a media request,
//!   so "pausa la descarga" or "play Patience by Tame Impala" are not one and go to the model.
//!   A verb alone ("skip", "pausa") counts only while something plays: in an installer, "skip"
//!   may mean its button. So do words that mean other things too: "cambia el tema" may be the
//!   theme. What is plainly something else ("sube el video a YouTube") never counts.
//! - **Which player:** the one named ("pausa YouTube Music"), else the one playing, else the
//!   one Windows saw last, else the default app of the settings (`[media] default_app`), opened
//!   to play.
//! - **How:** Windows' media sessions (what the media flyout shows: desktop players and browser
//!   tabs) for play, pause, next, previous, shuffle, repeat and seeking, when the session offers
//!   them; Core Audio for the volume: Windows' own unless an app is named, then that app's in
//!   the mixer. What a session does not offer goes to the model, as before.

use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use crate::apps;
use crate::platform::media::{self as platform, Session};
use crate::strings::Strings;
use anyhow::{Context, Result};
use log::{info, warn};
use serde::Deserialize;

/// What a media request asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Play,
    Pause,
    Next,
    Previous,
    /// The song from its start.
    Restart,
    /// Seconds forward (positive) or back (negative).
    Seek(i32),
    /// On, off, or (`None`) the other way round from now.
    Shuffle(Option<bool>),
    Repeat(Repeat),
    Volume(Volume),
    /// "What's playing?": the title and the artist.
    NowPlaying,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    Song,
    List,
    Off,
}

/// A volume, in percent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Volume {
    Set(u8),
    Up(u8),
    Down(u8),
    Mute,
    Unmute,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub action: Action,
    /// The player named in the request.
    pub player: Option<&'static Player>,
    /// Only a verb ("skip", "pausa", "play"), or words that may be about something else ("cambia
    /// el tema", "reinicia"): a media request only while something plays (or, for "play", while a
    /// player is there to play).
    pub bare: bool,
}

/// A music or video player Wayfinder knows by name: `src/players.toml`, and the user's own
/// `%APPDATA%\wayfinder\players.toml` in the same format (one with the same name replaces the
/// built-in one).
#[derive(Debug, PartialEq, Eq, Deserialize)]
pub struct Player {
    pub name: String,
    /// How it is said, in plain words (see `apps::plain`).
    said: Vec<String>,
    /// Parts of its media session's app id, lower case.
    #[serde(default)]
    sessions: Vec<String>,
    /// Its process names, lower case: its sound in the volume mixer and its window.
    #[serde(default)]
    processes: Vec<String>,
    /// Played in a browser tab, opened at this address: its session and its sound are the
    /// browser's.
    #[serde(default)]
    web: Option<String>,
    /// What opens the app: a link it registered ("spotify:"); none, its Start menu entry.
    #[serde(default)]
    open: Option<String>,
    /// Its search, with `{query}` for what to look for.
    #[serde(default)]
    search: Option<String>,
}

#[derive(Deserialize)]
struct Players {
    player: Vec<Player>,
}

/// Browsers, by a part of their media session's app id (Firefox's is a hash).
const BROWSER_IDS: &[&str] = &[
    "chrome",
    "msedge",
    "firefox",
    "308046b0af4a39cb",
    "brave",
    "opera",
    "vivaldi",
];
const BROWSER_EXES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
];

/// The players Wayfinder knows by name: the user's own first, then the built-in ones. Any other
/// app in Windows' media flyout still answers when it is the one playing.
pub fn players() -> &'static [Player] {
    static PLAYERS: OnceLock<Vec<Player>> = OnceLock::new();
    PLAYERS.get_or_init(|| {
        let mut list = Vec::new();
        if let Ok(path) = crate::config::config_dir().map(|d| d.join("players.toml"))
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            match toml::from_str::<Players>(&text) {
                Ok(own) => list.extend(own.player),
                Err(e) => warn!("{} is not valid: {e}", path.display()),
            }
        }
        let built_in: Players =
            toml::from_str(include_str!("players.toml")).expect("src/players.toml is valid");
        for player in built_in.player {
            if !list
                .iter()
                .any(|p: &Player| p.name.eq_ignore_ascii_case(&player.name))
            {
                list.push(player);
            }
        }
        for player in &mut list {
            player.said = player.said.iter().map(|s| apps::plain(s)).collect();
            player.sessions = player.sessions.iter().map(|s| s.to_lowercase()).collect();
            player.processes = player.processes.iter().map(|s| s.to_lowercase()).collect();
        }
        list
    })
}

impl Player {
    /// Whether a media session (by its app id) is this player's.
    fn has_session(&self, id: &str) -> bool {
        let id = id.to_lowercase();
        if self.web.is_some() {
            BROWSER_IDS.iter().any(|b| id.contains(b))
        } else {
            self.sessions.iter().any(|p| id.contains(p.as_str()))
        }
    }

    /// Whether a process (by its file name) plays this player's sound or shows its window.
    fn has_process(&self, exe: &str) -> bool {
        let exe = exe.to_lowercase();
        if self.web.is_some() {
            BROWSER_EXES.contains(&exe.as_str())
        } else {
            self.processes.contains(&exe)
        }
    }
}

/// The player called `name` ("Spotify", the setting's default).
pub fn player(name: &str) -> Option<&'static Player> {
    let plain = apps::plain(name);
    players()
        .iter()
        .find(|p| p.said.contains(&plain) || apps::plain(&p.name) == plain)
}

// The words of media requests, plain (see `apps::plain`: lower case, no accents, no "the",
// "el", "la"). A request is a media request only when all its words are in these lists.

/// Words any media request may have: courtesy, "this", "now", "one".
const FILLERS: &[&str] = &[
    "please", "pls", "por", "favor", "porfa", "porfavor", "can", "could", "you", "puedes",
    "podrias", "hey", "oye", "ok", "okay", "bueno", "now", "ahora", "ya", "right", "just", "solo",
    "me", "a", "al", "to", "this", "that", "it", "esta", "esa", "este", "ese", "esto", "eso", "lo",
    "le", "one", "una", "un", "go", "ve", "current", "actual", "de", "del", "of", "for", "my",
    "mi",
];
/// What is played: "the music", "esta canción", "the track".
const NOUNS: &[&str] = &[
    "song",
    "songs",
    "track",
    "tracks",
    "music",
    "musica",
    "cancion",
    "canciones",
    "tema",
    "rola",
    "rolita",
    "video",
    "podcast",
    "episode",
    "episodio",
    "audio",
    "playlist",
    "lista",
    "album",
    "disco",
];
/// Those of `NOUNS` that are also something else on a screen: a theme or a topic, a video or a
/// sound file, a list, a disk. They count as music with a verb that is only said of it ("pausa el
/// video"), or while something plays.
const VAGUE_NOUNS: &[&str] = &["tema", "video", "audio", "lista", "album", "disco"];
/// Those of `NOUNS` that someone talks in, so they can be summarized.
const SPOKEN: &[&str] = &["podcast", "episode", "episodio"];
/// Those of `NOUNS` that have no volume: "baja la lista" scrolls it.
const LISTS: &[&str] = &["playlist", "lista", "album", "disco"];
const PLAY: &[&str] = &[
    "play",
    "resume",
    "reanuda",
    "reanudala",
    "reproduce",
    "reproducir",
    "despausa",
    "despausala",
    "unpause",
];
/// "Pon música", "dale play": a verb that plays only with what it plays or another verb.
const PLAY_WITH: &[&str] = &[
    "dale",
    "sigue",
    "siguela",
    "continua",
    "continuala",
    "pon",
    "ponla",
    "ponle",
    "ponme",
    "prende",
    "enciende",
    "start",
    "inicia",
    "put",
    "on",
    "some",
    "something",
    "algo",
];
/// Those of `PLAY_WITH` that go on with what was playing.
const GO_ON: &[&str] = &["dale", "sigue", "siguela", "continua", "continuala"];
const PAUSE: &[&str] = &[
    "pause", "pausa", "pausala", "pausalo", "pausale", "pausar", "pausea",
];
/// "Para la música", "stop the music": alone, they stop a task instead.
const STOP: &[&str] = &[
    "stop", "para", "parala", "paralo", "parale", "deten", "detenla", "detenlo", "quita",
    "quitala", "apaga", "apagala", "calla", "callala",
];
/// "Skip", "salta", "eskipea": a song, or a button in front.
const SKIP: &[&str] = &[
    "skip",
    "skipea",
    "skipeala",
    "skipealo",
    "skipeale",
    "eskipea",
    "eskipeala",
    "eskipealo",
    "eskipeale",
    "esquipea",
    "esquipeala",
    "esquipealo",
    "salta",
    "saltala",
    "saltalo",
    "saltate",
    "saltatela",
    "saltar",
    "brinca",
    "brincala",
    "pasala",
    "pasale",
    "pasalo",
];
/// "Next", "siguiente", "cambia", "otra": a song only with "song" or a verb ("pon otra").
const NEXT: &[&str] = &[
    "next",
    "siguiente",
    "pasa",
    "cambia",
    "cambiala",
    "cambiale",
    "change",
    "otra",
    "otro",
    "another",
];
const PREVIOUS: &[&str] = &[
    "previous",
    "anterior",
    "previa",
    "back",
    "regresa",
    "regresala",
    "vuelve",
    "atras",
    "devuelve",
    "devuelvela",
];
const RESTART: &[&str] = &[
    "restart",
    "reinicia",
    "reiniciala",
    "again",
    "vez",
    "nuevo",
    "principio",
    "inicio",
    "beginning",
    "comienzo",
    "over",
];
const RESTART_WITH: &[&str] = &["otra", "desde", "from", "start", "empieza", "empiezala"];
const FORWARD: &[&str] = &[
    "forward",
    "ahead",
    "adelanta",
    "adelantala",
    "adelante",
    "skip",
    "salta",
    "avanza",
];
const BACKWARD: &[&str] = &[
    "back",
    "backward",
    "backwards",
    "rewind",
    "atras",
    "atrasa",
    "atrasala",
    "regresa",
    "retrocede",
    "vuelve",
];
const SECONDS: &[&str] = &[
    "second", "seconds", "sec", "secs", "s", "segundo", "segundos",
];
const MINUTES: &[&str] = &["minute", "minutes", "min", "minuto", "minutos"];
const SHUFFLE: &[&str] = &[
    "shuffle",
    "shufflea",
    "aleatorio",
    "aleatoria",
    "aleatorios",
    "aleatorias",
    "random",
    "mezcla",
    "mezclala",
    "mezclalas",
    "revuelve",
    "revuelvela",
];
/// Those of `SHUFFLE` that are only said of music.
const SHUFFLE_ONLY: &[&str] = &["shuffle", "shufflea", "aleatorio", "aleatoria"];
const REPEAT: &[&str] = &[
    "repeat",
    "repite",
    "repitela",
    "repitelo",
    "repetir",
    "repeticion",
    "loop",
    "bucle",
];
const ON: &[&str] = &[
    "on",
    "activa",
    "activalo",
    "activala",
    "enciende",
    "prende",
    "pon",
    "ponle",
    "play",
    "reproduce",
    "turn",
    "enable",
    "start",
    "set",
];
const OFF: &[&str] = &[
    "off",
    "quita",
    "quitale",
    "desactiva",
    "desactivalo",
    "apaga",
    "apagalo",
    "sin",
    "no",
    "disable",
    "stop",
    "deja",
];
const MODE: &[&str] = &["mode", "modo", "en", "in"];
/// Repeat the list, not the song.
const ALL: &[&str] = &[
    "playlist", "lista", "album", "disco", "all", "todo", "todas", "todos",
];
const ONE_SONG: &[&str] = &[
    "song", "cancion", "track", "tema", "rola", "this", "esta", "one",
];
const VOLUME: &[&str] = &["volume", "volumen", "vol", "sound", "sonido"];
const MUTE: &[&str] = &[
    "mute",
    "mutea",
    "mutealo",
    "mutear",
    "silencia",
    "silencialo",
    "silenciala",
    "silencio",
];
const UNMUTE: &[&str] = &[
    "unmute",
    "desmutea",
    "desmutealo",
    "desmutear",
    "desilencia",
];
const LOUDER: &[&str] = &[
    "sube",
    "subele",
    "subelo",
    "subela",
    "louder",
    "raise",
    "increase",
    "aumenta",
    "aumentale",
    "up",
    "higher",
];
const QUIETER: &[&str] = &[
    "baja",
    "bajale",
    "bajalo",
    "bajala",
    "quieter",
    "softer",
    "lower",
    "decrease",
    "disminuye",
    "reduce",
    "reducelo",
    "down",
];
/// How loud it should be: they give the direction when no verb does ("pon la música alta").
const LOUD: &[&str] = &["alto", "alta", "fuerte"];
const SOFT: &[&str] = &["bajo", "low"];
/// "Baja más la música" goes down: these only stress the direction, turn an adjective around
/// ("menos fuerte") or, with nothing else, give it ("más volumen").
const MORE: &[&str] = &["mas", "more"];
const LESS: &[&str] = &["menos", "less"];
/// "Súbele a Spotify" is its volume; "sube el video a YouTube" is not.
const VOLUME_OF: &[&str] = &["subele", "bajale", "aumentale"];
/// "Set volume to 30", "sube el volumen al 50": the number is the level, not a step.
const TO: &[&str] = &["to", "a", "al", "at", "en"];
const VOLUME_WITH: &[&str] = &[
    "set",
    "pon",
    "ponle",
    "put",
    "turn",
    "make",
    "percent",
    "porciento",
    "ciento",
    "max",
    "maximo",
    "full",
    "tope",
    "mitad",
    "half",
    "quita",
    "quitale",
    "off",
    "sin",
];
const MAX: &[&str] = &["max", "maximo", "full", "tope"];
const HALF: &[&str] = &["mitad", "half"];
const ASK: &[&str] = &[
    "what", "whats", "which", "who", "whos", "que", "cual", "quien", "como", "name", "nombre",
    "dime", "tell",
];
const NOW: &[&str] = &[
    "playing",
    "sonando",
    "suena",
    "song",
    "cancion",
    "track",
    "tema",
    "rola",
    "canta",
    "cantando",
    "sings",
    "singing",
    "artist",
    "artista",
    "listening",
    "escuchando",
    "oyendo",
    "music",
    "musica",
];
const NOW_WITH: &[&str] = &[
    "is",
    "s",
    "es",
    "called",
    "se",
    "llama",
    "title",
    "titulo",
    "by",
    "currently",
    "actualmente",
    "estoy",
    "i",
    "am",
    "m",
    "are",
    "we",
];
/// Numbers said in words (Whisper mostly writes digits).
const NUMBERS: &[(&str, u32)] = &[
    ("cero", 0),
    ("zero", 0),
    ("cinco", 5),
    ("five", 5),
    ("diez", 10),
    ("ten", 10),
    ("quince", 15),
    ("fifteen", 15),
    ("veinte", 20),
    ("twenty", 20),
    ("treinta", 30),
    ("thirty", 30),
    ("cuarenta", 40),
    ("forty", 40),
    ("cincuenta", 50),
    ("fifty", 50),
    ("sesenta", 60),
    ("sixty", 60),
    ("setenta", 70),
    ("seventy", 70),
    ("ochenta", 80),
    ("eighty", 80),
    ("noventa", 90),
    ("ninety", 90),
    ("cien", 100),
    ("hundred", 100),
];
/// Before a player's name: "pausa en Spotify", "el volumen de YouTube".
const BEFORE_PLAYER: &[&str] = &["en", "on", "in", "de", "del", "of", "from", "con", "with"];
/// Before the name of a player to go to, or to send something to: "vuelve a Spotify".
const TOWARD_PLAYER: &[&str] = &["a", "al", "to"];
/// Words that say a sentence with "resume" in it is Spanish.
const SPANISH: &[&str] = &[
    "el", "la", "los", "las", "este", "esta", "esto", "ese", "esa", "eso", "un", "una", "mi",
];

/// The media request in `text`, if it is one (see the module's notes).
pub fn parse(text: &str) -> Option<Request> {
    let plain = apps::plain(text);
    let (player, rest) = named_player(&plain);
    let words: Vec<&str> = rest.split_whitespace().collect();
    if words.is_empty() || asks_for_a_summary(text, &words) {
        return None;
    }
    let toward = player.is_some() && words.last().is_some_and(|w| TOWARD_PLAYER.contains(w));
    let (action, bare) = action(&words, player.is_some(), toward)?;
    Some(Request {
        action,
        player,
        bare,
    })
}

/// The player named in `plain` (the longest name, so "YouTube Music" is not "YouTube"), and the
/// request without it.
fn named_player(plain: &str) -> (Option<&'static Player>, String) {
    let padded = format!(" {plain} ");
    let found = players()
        .iter()
        .flat_map(|p| p.said.iter().map(move |s| (p, s.as_str())))
        .filter(|(_, s)| padded.contains(&format!(" {s} ")))
        .max_by_key(|(_, s)| s.len());
    let Some((player, said)) = found else {
        return (None, plain.to_string());
    };
    let at = padded.find(&format!(" {said} ")).unwrap_or_default();
    let mut before: Vec<&str> = padded[..at].split_whitespace().collect();
    if before.last().is_some_and(|w| BEFORE_PLAYER.contains(w)) {
        before.pop();
    }
    let after = &padded[at + said.len() + 1..];
    (
        Some(player),
        format!("{} {}", before.join(" "), after.trim()),
    )
}

/// "Resume" is "play" in English and "summarize" in Spanish ("resume esto", "resume el video").
/// Alone, or said of the music, it plays in both.
fn asks_for_a_summary(text: &str, words: &[&str]) -> bool {
    let music = |w: &&str| NOUNS.contains(w) && !VAGUE_NOUNS.contains(w) && !SPOKEN.contains(w);
    words.contains(&"resume")
        && !words.iter().any(music)
        && text
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| SPANISH.contains(&w))
}

/// The number in the words and where it is: digits, or a number in words.
fn number(words: &[&str]) -> Option<(u32, usize)> {
    words.iter().enumerate().find_map(|(i, w)| {
        w.parse::<u32>()
            .ok()
            .or_else(|| NUMBERS.iter().find(|(n, _)| n == w).map(|(_, v)| *v))
            .map(|v| (v, i))
    })
}

/// Whether the words ask for more volume (`true`) or less: what "sube", "baja", "up" or "down"
/// says, else an adjective ("alta", "menos fuerte"), else "más" or "menos" alone.
fn louder(words: &[&str]) -> Option<bool> {
    let has = |list: &[&str]| words.iter().any(|w| list.contains(w));
    if has(LOUDER) || has(QUIETER) {
        Some(has(LOUDER))
    } else if has(LOUD) || has(SOFT) {
        Some(has(LOUD) != has(LESS))
    } else if has(MORE) || has(LESS) {
        Some(has(MORE))
    } else {
        None
    }
}

/// What the words ask for, and whether they may be about something else (see `Request::bare`).
/// `named`: a player was named, and `toward`: as a place to go to ("vuelve a Spotify").
fn action(words: &[&str], named: bool, toward: bool) -> Option<(Action, bool)> {
    let has = |list: &[&str]| words.iter().any(|w| list.contains(w));
    let is_number = |w: &str| w.parse::<u32>().is_ok() || NUMBERS.iter().any(|(n, _)| *n == w);
    let only = |lists: &[&[&str]]| {
        words.iter().all(|w| {
            FILLERS.contains(w)
                || NOUNS.contains(w)
                || is_number(w)
                || lists.iter().any(|l| l.contains(w))
        })
    };
    // What is played, or the player, said with the verb: not a verb alone.
    let what = has(NOUNS) || named;
    // The same, in a word that is only about music.
    let music = words
        .iter()
        .any(|w| NOUNS.contains(w) && !VAGUE_NOUNS.contains(w));
    let sure = music || named;
    let number = number(words);

    // "Adelanta 30 segundos", "go back 10 seconds", "skip a minute".
    if (has(SECONDS) || has(MINUTES))
        && (has(FORWARD) || has(BACKWARD))
        && only(&[SECONDS, MINUTES, FORWARD, BACKWARD])
    {
        let n = match number {
            Some((n, _)) => n,
            None if has(&["un", "una", "one", "a"]) => 1,
            None => return None,
        };
        let seconds = (if has(MINUTES) { n * 60 } else { n }) as i32;
        let back = has(BACKWARD) && !has(&["forward", "ahead", "adelanta", "adelante", "avanza"]);
        return Some((Action::Seek(if back { -seconds } else { seconds }), false));
    }

    // "Set volume to 30%", "sube el volumen", "baja Spotify", "mute". "Mute me" is a call's
    // microphone, and "sube el video a YouTube" and "baja la lista" are not about loudness.
    let muting = (has(MUTE) || has(UNMUTE)) && !has(&["me"]);
    let up = louder(words);
    let loudness =
        up.is_some() && (has(&["turn"]) || has(VOLUME_OF) || (what && !toward && !has(LISTS)));
    if (has(VOLUME) || muting || (loudness && (what || has(&["turn"]))))
        && only(&[
            VOLUME,
            MUTE,
            UNMUTE,
            LOUDER,
            QUIETER,
            LOUD,
            SOFT,
            MORE,
            LESS,
            TO,
            VOLUME_WITH,
        ])
    {
        let off = has(&["quita", "quitale", "off", "sin"]);
        let level = if has(UNMUTE) || (has(MUTE) && off) {
            Volume::Unmute
        } else if has(MUTE) {
            Volume::Mute
        } else if has(MAX) {
            Volume::Set(100)
        } else if has(HALF) {
            Volume::Set(50)
        } else if let Some((n, at)) = number.filter(|(n, _)| *n <= 100) {
            let n = n as u8;
            let to = at > 0 && TO.contains(&words[at - 1]);
            match up.filter(|_| !to) {
                Some(true) => Volume::Up(n),
                Some(false) => Volume::Down(n),
                None => Volume::Set(n),
            }
        } else if up? {
            Volume::Up(10)
        } else {
            Volume::Down(10)
        };
        // "Baja el video" may be a download, unless something plays.
        let clear =
            named || has(VOLUME) || muting || has(&["turn", "music", "musica"]) || has(VOLUME_OF);
        return Some((Action::Volume(level), !clear));
    }

    // "What's playing?", "¿qué canción es esta?", "who sings this".
    if has(ASK) && has(NOW) && only(&[ASK, NOW, NOW_WITH]) {
        // "¿Cuál es el tema?" may be asked of an email.
        let clear = named || words.iter().any(|w| NOW.contains(w) && *w != "tema");
        return Some((Action::NowPlaying, !clear));
    }

    // "Shuffle", "pon aleatorio", "quita el aleatorio".
    if has(SHUFFLE) && only(&[SHUFFLE, ON, OFF, MODE]) {
        let state = if has(OFF) {
            Some(false)
        } else if has(ON) {
            Some(true)
        } else {
            None
        };
        return Some((Action::Shuffle(state), !(sure || has(SHUFFLE_ONLY))));
    }

    // "Repeat this song", "repite la lista", "repeat off". "Repite" alone may ask for an
    // answer again, so it needs what to repeat or on and off.
    if has(REPEAT)
        && (what || has(ON) || has(OFF) || has(MODE) || has(ALL))
        && only(&[REPEAT, ON, OFF, MODE, ALL])
    {
        let mode = if has(OFF) {
            Repeat::Off
        } else if has(ALL) {
            Repeat::List
        } else if has(ONE_SONG) {
            Repeat::Song
        } else {
            Repeat::List
        };
        return Some((Action::Repeat(mode), false));
    }

    // "Play it again", "ponla desde el principio", "restart the song". "Reinicia" alone may be
    // the computer.
    if has(RESTART)
        && (what || has(PLAY) || has(PLAY_WITH) || has(&["restart", "reinicia", "reiniciala"]))
        && only(&[RESTART, RESTART_WITH, PLAY, PLAY_WITH])
    {
        let clear = music || has(PLAY) || has(&["ponla"]);
        return Some((Action::Restart, !clear));
    }

    let verb = has(PLAY) || has(PLAY_WITH);
    // "Go back one track", "pon la anterior". "Vuelve a Spotify" goes to its window.
    if has(PREVIOUS) && only(&[PREVIOUS, PLAY, PLAY_WITH]) {
        return ((what || verb) && !toward).then_some((Action::Previous, !sure));
    }
    // "Skip that song", "eskipea", "pon otra", "next song". "Cambia a Spotify" goes to it.
    if (has(SKIP) || has(NEXT)) && only(&[SKIP, NEXT, PLAY, PLAY_WITH]) {
        return ((has(SKIP) || what || verb) && !toward).then_some((Action::Next, !sure));
    }
    // "Quita la pausa": play.
    if has(PAUSE) && has(&["quita", "quitale"]) && only(&[PAUSE, &["quita", "quitale"]]) {
        return Some((Action::Play, false));
    }
    // "Pausa", "para la música". "Quita la lista" may be any list.
    if (has(PAUSE) || has(STOP)) && only(&[PAUSE, STOP]) {
        return if has(PAUSE) {
            Some((Action::Pause, !what))
        } else {
            what.then_some((Action::Pause, !sure))
        };
    }
    // "Play", "dale play", "pon música". "Prende el video" may be a call's camera, and "pon el
    // tema", the theme: with music playing there would be nothing to play either.
    if verb && only(&[PLAY, PLAY_WITH]) {
        return if has(PLAY) {
            Some((Action::Play, !what))
        } else {
            (sure || (what && has(GO_ON))).then_some((Action::Play, !sure))
        };
    }
    None
}

/// What was done, for the caption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub text: String,
    /// Said out loud too: only an answer to a question ("what's playing?"), not over the music.
    pub speak: bool,
}

fn shown(text: impl Into<String>) -> Option<Reply> {
    Some(Reply {
        text: text.into(),
        speak: false,
    })
}

/// Does `request`. `None`: there is nothing to do it on from here (a verb alone while nothing
/// plays, or a player that does not offer it), and the request goes to the model as before.
pub fn run(request: &Request, default_app: &str, say: &Strings) -> Result<Option<Reply>> {
    if let Action::Volume(level) = request.action {
        if request.bare && !anything_playing() {
            return Ok(None);
        }
        return volume(level, request.player, say);
    }
    let Some(session) = pick(request.player).context("reading the media players")? else {
        return match (request.action, request.player) {
            (Action::Play, player) => open_and_play(player, default_app, say),
            (_, _) if request.bare => Ok(None),
            (_, Some(player)) => Ok(shown(say.media_not_open.replace("{app}", &player.name))),
            (_, None) => Ok(shown(say.media_nothing)),
        };
    };
    let state = session.info()?;
    let playing = state.playing;
    if request.bare && !playing && request.action != Action::Play {
        return Ok(None);
    }
    info!("media: {:?} on {}", request.action, session.app_id());
    let reply = match request.action {
        Action::Play => {
            if !playing && !session.play()? {
                return Ok(None);
            }
            shown(say.media_playing.replace("{what}", &now_playing(&session)))
        }
        Action::Pause => {
            if playing && !session.pause()? {
                return Ok(None);
            }
            shown(say.media_paused)
        }
        Action::Next => {
            if !state.can_next {
                return Ok(None);
            }
            let before = now_playing(&session);
            if !session.next()? {
                return Ok(None);
            }
            shown(
                say.media_next
                    .replace("{what}", &changed(&session, &before)),
            )
        }
        Action::Previous => {
            if !state.can_previous {
                return Ok(None);
            }
            let before = now_playing(&session);
            // Most players go back to the song's start when it has played a few seconds: from
            // its start, "previous" is the song before.
            if state.can_seek {
                let _ = session.seek_to(Duration::ZERO);
            }
            if !session.previous()? {
                return Ok(None);
            }
            shown(
                say.media_previous
                    .replace("{what}", &changed(&session, &before)),
            )
        }
        Action::Restart => {
            if !(state.can_seek && session.seek_to(Duration::ZERO)?) {
                return Ok(None);
            }
            shown(say.media_restart)
        }
        Action::Seek(seconds) => {
            if !state.can_seek {
                return Ok(None);
            }
            let (at, end) = session.position()?;
            let by = Duration::from_secs(seconds.unsigned_abs().into());
            let to = if seconds < 0 {
                at.saturating_sub(by)
            } else {
                (at + by).min(end)
            };
            if !session.seek_to(to)? {
                return Ok(None);
            }
            let n = seconds.unsigned_abs().to_string();
            let text = if seconds < 0 {
                say.media_back
            } else {
                say.media_forward
            };
            shown(text.replace("{n}", &n))
        }
        Action::Shuffle(wanted) => {
            if !state.can_shuffle {
                return Ok(None);
            }
            let on = wanted.unwrap_or(!state.shuffle);
            if !session.set_shuffle(on)? {
                return Ok(None);
            }
            shown(if on {
                say.media_shuffle_on
            } else {
                say.media_shuffle_off
            })
        }
        Action::Repeat(mode) => {
            if !state.can_repeat {
                return Ok(None);
            }
            let text = match mode {
                Repeat::Song => say.media_repeat_song,
                Repeat::List => say.media_repeat_list,
                Repeat::Off => say.media_repeat_off,
            };
            if !session.set_repeat(mode)? {
                return Ok(None);
            }
            shown(text)
        }
        Action::NowPlaying => {
            let what = now_playing(&session);
            if what.is_empty() {
                shown(say.media_nothing)
            } else {
                Some(Reply {
                    text: say.media_now.replace("{what}", &what),
                    speak: true,
                })
            }
        }
        Action::Volume(_) => unreachable!("the volume is not a media session's"),
    };
    Ok(reply)
}

/// The session to act on: the named player's, else the one playing, else the one Windows shows
/// in its media flyout (the most recent), else the first.
fn pick(player: Option<&Player>) -> Result<Option<Session>> {
    let mine = |s: &Session| player.is_none_or(|p| p.has_session(&s.app_id()));
    let mut sessions = platform::sessions()?;
    sessions.retain(&mine);
    if let Some(playing) = sessions.iter().find(|s| is_playing(s)) {
        return Ok(Some(playing.clone()));
    }
    if let Some(current) = platform::current()
        && mine(&current)
    {
        return Ok(Some(current));
    }
    Ok(sessions.into_iter().next())
}

/// Whether any app plays media now.
pub fn anything_playing() -> bool {
    platform::sessions().is_ok_and(|list| list.iter().any(is_playing))
}

fn is_playing(session: &Session) -> bool {
    session.info().is_ok_and(|i| i.playing)
}

/// "Title — Artist" of what the session plays (the title alone when there is no artist).
fn now_playing(session: &Session) -> String {
    let Ok((title, artist)) = session.properties() else {
        return String::new();
    };
    match (title.trim(), artist.trim()) {
        ("", _) => String::new(),
        (title, "") => title.to_string(),
        (title, artist) => format!("{title} — {artist}"),
    }
}

/// What plays after a skip: players take a moment to tell the new song.
fn changed(session: &Session, before: &str) -> String {
    let started = Instant::now();
    loop {
        let now = now_playing(session);
        if now != before || started.elapsed() > Duration::from_secs(2) {
            return now;
        }
        thread::sleep(Duration::from_millis(150));
    }
}

/// Nothing to play on: opens the player (the one named, else the default one) and plays. A web
/// player only opens: a page does not play by itself.
fn open_and_play(
    player: Option<&'static Player>,
    default_app: &str,
    say: &Strings,
) -> Result<Option<Reply>> {
    let player = player.or_else(|| self::player(default_app));
    let name = player.map_or(default_app, |p| p.name.as_str());
    if let Some(url) = player.and_then(|p| p.web.as_deref()) {
        apps::launch(url, None)?;
        return Ok(shown(say.media_opening.replace("{app}", name)));
    }
    match player.and_then(|p| p.open.as_deref()) {
        Some(link) => apps::launch(link, None)?,
        None => match apps::find(name)? {
            Some(app) => app.start()?,
            None => return Ok(None),
        },
    }
    info!("media: opened {name} to play");
    // Its session appears once it has loaded; then it plays what it played last.
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(15) {
        thread::sleep(Duration::from_millis(500));
        if let Some(session) = pick(player)?
            && (is_playing(&session) || session.play()?)
        {
            // It accepted; it may need a moment to start.
            thread::sleep(Duration::from_millis(800));
            return Ok(shown(
                say.media_playing.replace("{what}", &now_playing(&session)),
            ));
        }
    }
    Ok(shown(say.media_opening.replace("{app}", name)))
}

/// The speakers' volume, or the named player's own in the mixer.
fn volume(level: Volume, player: Option<&Player>, say: &Strings) -> Result<Option<Reply>> {
    // A new level from the current one, between 0 and 1.
    let to = |now: f32| -> f32 {
        let percent = match level {
            Volume::Set(n) => n as f32,
            Volume::Up(n) => now * 100.0 + n as f32,
            Volume::Down(n) => now * 100.0 - n as f32,
            Volume::Mute | Volume::Unmute => now * 100.0,
        };
        (percent / 100.0).clamp(0.0, 1.0)
    };
    // A level set or changed is meant to be heard: only "mute" mutes.
    let mute = level == Volume::Mute;
    let percent = |v: f32| ((v * 100.0).round() as u32).to_string();
    let Some(player) = player else {
        let speakers = platform::speakers().context("finding the speakers in use")?;
        let new = to(speakers.level()?);
        if !matches!(level, Volume::Mute | Volume::Unmute) {
            speakers.set_level(new)?;
        }
        speakers.set_mute(mute)?;
        info!("media: the volume {}%", percent(new));
        return Ok(shown(match level {
            Volume::Mute => say.media_muted.to_string(),
            Volume::Unmute => say.media_unmuted.to_string(),
            _ => say.media_volume.replace("{n}", &percent(new)),
        }));
    };
    let mut set = None;
    for (pid, app) in platform::apps()? {
        if !crate::uia::process_name(pid).is_ok_and(|exe| player.has_process(&exe)) {
            continue;
        }
        let new = to(app.level()?);
        if !matches!(level, Volume::Mute | Volume::Unmute) {
            app.set_level(new)?;
        }
        app.set_mute(mute)?;
        set = Some(new);
    }
    let Some(new) = set else {
        return Ok(shown(say.media_not_open.replace("{app}", &player.name)));
    };
    info!("media: {}'s volume {}%", player.name, percent(new));
    Ok(shown(match level {
        Volume::Mute => format!("{}: {}", player.name, say.media_muted),
        Volume::Unmute => format!("{}: {}", player.name, say.media_unmuted),
        _ => say
            .media_app_volume
            .replace("{app}", &player.name)
            .replace("{n}", &percent(new)),
    }))
}

/// "Play Patience by Tame Impala", "pon Kanye West en Spotify": something to look for in a
/// player, rather than a control to press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Search {
    /// What to look for, in the words said.
    pub query: String,
    pub player: &'static Player,
    /// "…on shuffle", "…en aleatorio".
    pub shuffle: bool,
}

/// Verbs that ask for something to be played, in plain words. "Pon" and "put on" also mean
/// other things ("pon el texto en negrita"), so they count only with a player named, a word such
/// as "la canción", or a player in front. "Toca" is also "tap" (see `taps`).
const SEARCH_VERBS: &[&[&str]] = &[
    &["play"],
    &["put", "on"],
    &["listen", "to"],
    &["reproduce"],
    &["reproducir"],
    &["toca"],
    &["tocame"],
    &["quiero", "escuchar"],
    &["quiero", "oir"],
    &["pon"],
    &["ponme"],
    &["ponle"],
];
const LOOSE_VERBS: &[&str] = &["pon", "ponme", "ponle", "put"];
/// Said before what to play: "la canción…", "música de…", "algo de…", "the album…".
const SEARCH_NOUNS: &[&[&str]] = &[
    &["musica", "de"],
    &["music", "by"],
    &["algo", "de"],
    &["something", "by"],
    &["some"],
    &["song"],
    &["cancion"],
    &["tema"],
    &["album"],
    &["disco"],
    &["playlist"],
];
/// What is on the screen by its place: "the second video", "el primer resultado". It is there
/// to be used, not to look for.
const PLACES: &[&str] = &[
    "first",
    "second",
    "third",
    "last",
    "next",
    "previous",
    "top",
    "other",
    "primer",
    "primero",
    "primera",
    "segundo",
    "segunda",
    "tercer",
    "tercero",
    "tercera",
    "ultimo",
    "ultima",
    "siguiente",
    "anterior",
    "otro",
    "otra",
    "result",
    "results",
    "resultado",
    "resultados",
    "videos",
    "here",
    "aqui",
];
/// What is tapped: "toca el botón Guardar", "toca la opción de abajo".
const TAPPED: &[&str] = &[
    "boton", "enlace", "link", "icono", "opcion", "pestana", "casilla", "tecla", "campo", "menu",
    "pantalla",
];
/// Said before the request: courtesy and its name.
const SEARCH_FILLERS: &[&str] = &[
    "hey", "please", "can", "could", "you", "puedes", "podrias", "por", "favor", "oye", "ok",
];

/// The search in `text`, if it asks to play something by name. The player is the one named, else
/// the one in front (`front_process`), else `default_app`; one without a search link is left to
/// the model.
pub fn search(text: &str, default_app: &str, front_process: &str) -> Option<Search> {
    // The words as said (for the query) next to their plain form (to compare). Articles are
    // dropped from the plain form, so "the" is an empty word there.
    let said: Vec<&str> = text
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'' && c != '&'))
        .filter(|w| !w.is_empty())
        .collect();
    let plain: Vec<String> = said.iter().map(|w| apps::plain(w)).collect();
    let mut words: Vec<(&str, &str)> = said
        .iter()
        .zip(&plain)
        .map(|(s, p)| (*s, p.as_str()))
        .collect();
    let starts = |words: &[(&str, &str)], phrase: &[&str]| -> bool {
        let kept: Vec<&str> = words
            .iter()
            .map(|(_, p)| *p)
            .filter(|p| !p.is_empty())
            .take(phrase.len())
            .collect();
        kept == phrase
    };
    // Drops the first `n` plain words (and the articles among them).
    let drop = |words: &mut Vec<(&str, &str)>, n: usize| {
        let mut left = n;
        while left > 0 && !words.is_empty() {
            if !words[0].1.is_empty() {
                left -= 1;
            }
            words.remove(0);
        }
        while words.first().is_some_and(|(_, p)| p.is_empty()) {
            words.remove(0);
        }
    };
    while words
        .first()
        .is_some_and(|(_, p)| p.is_empty() || SEARCH_FILLERS.contains(p))
    {
        words.remove(0);
    }
    // "Open Spotify and play…", "abre Spotify y pon…".
    let mut player = None;
    if starts(&words, &["open"]) || starts(&words, &["abre"]) {
        drop(&mut words, 1);
        let (named, length) = player_at_start(&words)?;
        drop(&mut words, length);
        if starts(&words, &["and"]) || starts(&words, &["y"]) {
            drop(&mut words, 1);
        }
        player = Some(named);
    }
    let verb = SEARCH_VERBS.iter().find(|v| starts(&words, v))?;
    drop(&mut words, verb.len());
    let loose = LOOSE_VERBS.contains(&verb[0]);
    let mut noun = false;
    if let Some(n) = SEARCH_NOUNS.iter().find(|n| starts(&words, n)) {
        drop(&mut words, n.len());
        noun = true;
    }
    // "…on shuffle", "…en modo aleatorio", "…shuffled".
    let mut shuffle = false;
    while let Some((_, last)) = words.last() {
        if [
            "shuffle",
            "shuffled",
            "aleatorio",
            "aleatoria",
            "modo",
            "mode",
            "on",
            "in",
            "en",
        ]
        .contains(last)
            && (shuffle || SHUFFLE.contains(last) || *last == "shuffled")
        {
            shuffle = true;
            words.pop();
        } else if last.is_empty() {
            words.pop();
        } else {
            break;
        }
    }
    // "…on Spotify", "…en YouTube Music".
    if let Some((named, at)) = player_at_end(&words) {
        words.truncate(at);
        if words
            .last()
            .is_some_and(|(_, p)| BEFORE_PLAYER.contains(p) || p.is_empty())
        {
            words.pop();
        }
        player = player.or(Some(named));
    }
    let front = players()
        .iter()
        .find(|p| p.web.is_none() && p.has_process(front_process));
    if loose && player.is_none() && !noun && front.is_none() {
        return None;
    }
    // "Patience by Tame Impala": "by" only joins them.
    let query: Vec<&str> = words
        .iter()
        .filter(|(_, p)| *p != "by")
        .map(|(s, _)| *s)
        .collect();
    // Nothing named, or only "the video", "la música", "the second video": not a search.
    if words.iter().all(|(_, p)| {
        p.is_empty() || NOUNS.contains(p) || FILLERS.contains(p) || PLACES.contains(p)
    }) || (verb[0] == "toca" && !noun && words.first().is_some_and(|(_, p)| taps(p)))
    {
        return None;
    }
    let player = player.or(front).or_else(|| self::player(default_app))?;
    player.search.as_ref()?;
    Some(Search {
        query: query.join(" "),
        player,
        shuffle,
    })
}

/// Whether "toca" followed by this word is "tap": a control, or a button by its name, which in
/// Spanish is a verb ("toca Guardar", "toca Cerrar sesión").
fn taps(word: &str) -> bool {
    let verb = ["ar", "er", "ir"].iter().any(|end| word.ends_with(end));
    TAPPED.contains(&word) || (word.len() > 4 && verb)
}

/// The player whose name the words start with, and how many plain words it takes.
fn player_at_start(words: &[(&str, &str)]) -> Option<(&'static Player, usize)> {
    let plain: Vec<&str> = words
        .iter()
        .map(|(_, p)| *p)
        .filter(|p| !p.is_empty())
        .collect();
    players()
        .iter()
        .flat_map(|p| p.said.iter().map(move |s| (p, s)))
        .filter(|(_, s)| {
            let name: Vec<&str> = s.split(' ').collect();
            plain.len() >= name.len() && plain[..name.len()] == name[..]
        })
        .max_by_key(|(_, s)| s.len())
        .map(|(p, s)| (p, s.split(' ').count()))
}

/// The player whose name the words end with, and where its name starts.
fn player_at_end(words: &[(&str, &str)]) -> Option<(&'static Player, usize)> {
    players()
        .iter()
        .flat_map(|p| p.said.iter().map(move |s| (p, s)))
        .filter_map(|(p, s)| {
            let name: Vec<&str> = s.split(' ').collect();
            let at = words.len().checked_sub(name.len())?;
            let tail: Vec<&str> = words[at..].iter().map(|(_, w)| *w).collect();
            (tail == name).then_some((p, at, s.len()))
        })
        .max_by_key(|(_, _, length)| *length)
        .map(|(p, at, _)| (p, at))
}

/// Opens the search in its player, and waits for the player's window to come to the front. That
/// window, or `None` when it did not.
pub fn open_search(search: &Search) -> Result<Option<crate::uia::ForegroundWindow>> {
    let Some(link) = &search.player.search else {
        return Ok(None);
    };
    let link = link.replace("{query}", &encode(&search.query));
    info!("media: searching in {}", search.player.name);
    apps::launch(&link, None)?;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(10) {
        thread::sleep(Duration::from_millis(250));
        if crate::uia::foreground_window().is_ok_and(|w| search.player.has_process(&w.process)) {
            // The results take a moment to show.
            thread::sleep(Duration::from_millis(1500));
            return crate::uia::foreground_window().map(Some);
        }
    }
    Ok(None)
}

/// `text` for a link: letters, digits and `-._~` as they are, the rest as `%XX` (UTF-8).
fn encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(text: &str, front: &str) -> Option<(String, String, bool)> {
        search(text, "Spotify", front).map(|s| (s.query, s.player.name.clone(), s.shuffle))
    }

    #[test]
    fn a_song_or_an_artist_is_searched_in_its_player() {
        let spotify = |q: &str| Some((q.to_string(), "Spotify".to_string(), false));
        assert_eq!(
            find("play Patience by Tame Impala", ""),
            spotify("Patience Tame Impala")
        );
        assert_eq!(
            find("Open Spotify and play Kanye West", ""),
            spotify("Kanye West")
        );
        assert_eq!(find("pon Kanye West en Spotify", ""), spotify("Kanye West"));
        assert_eq!(find("reproduce Duvet de bôa", ""), spotify("Duvet de bôa"));
        assert_eq!(find("pon la canción Without Me", ""), spotify("Without Me"));
        assert_eq!(find("pon algo de Radiohead", ""), spotify("Radiohead"));
        assert_eq!(
            find("quiero escuchar Close to the Edge", ""),
            spotify("Close to the Edge")
        );
        assert_eq!(
            find("play Radiohead on YouTube Music", ""),
            Some(("Radiohead".into(), "YouTube Music".into(), false))
        );
        assert_eq!(
            find("abre YouTube y pon el video de Tame Impala", ""),
            Some(("video de Tame Impala".into(), "YouTube".into(), false))
        );
        // #45: the artist on shuffle.
        assert_eq!(
            find("play Radiohead on shuffle", ""),
            Some(("Radiohead".into(), "Spotify".into(), true))
        );
        assert_eq!(
            find("pon Radiohead en Spotify en modo aleatorio", ""),
            Some(("Radiohead".into(), "Spotify".into(), true))
        );
        // "Pon" alone is "put": with a player in front it is a song.
        assert_eq!(find("pon Without Me", "Spotify.exe"), spotify("Without Me"));
        assert_eq!(find("pon Without Me", "notepad.exe"), None);
    }

    #[test]
    fn other_requests_are_not_searches() {
        for text in [
            "pon el texto en negrita",
            "play the video",
            "pon música",
            "play",
            "abre el bloc de notas y escribe hola",
            "put on the dark theme",
            "play Kanye West on VLC",
            "Toca el botón Guardar",
            "toca la opción de abajo",
            "toca Aceptar",
        ] {
            assert_eq!(find(text, "notepad.exe"), None, "{text}");
        }
        // What is on screen is not looked for, with a player in front either.
        for text in [
            "play the second video",
            "play the first one",
            "reproduce el primer resultado",
            "pon el último video",
            "toca el botón de play en Spotify",
        ] {
            assert_eq!(find(text, "Spotify.exe"), None, "{text}");
        }
        let spotify = |q: &str| Some((q.to_string(), "Spotify".to_string(), false));
        assert_eq!(
            find("play First Day of My Life", ""),
            spotify("First Day of My Life")
        );
        assert_eq!(
            find("toca la canción Without Me", ""),
            spotify("Without Me")
        );
        assert_eq!(find("toca Duvet", ""), spotify("Duvet"));
        assert_eq!(
            encode("Duvet de bôa & co"),
            "Duvet%20de%20b%C3%B4a%20%26%20co"
        );
    }

    fn act(text: &str) -> Option<Action> {
        parse(text).map(|r| r.action)
    }

    #[test]
    fn songs_are_skipped_in_english_spanish_and_spanglish() {
        for text in [
            "skip that song",
            "Skip this track please",
            "salta esa canción",
            "Sáltate esta canción",
            "eskipea esa canción",
            "Eskipéala",
            "pásala",
            "next song",
            "la siguiente canción",
            "pon la siguiente",
            "pon otra canción",
            "pon otra",
            "play the next song",
            "cambia la canción",
        ] {
            assert_eq!(act(text), Some(Action::Next), "{text}");
        }
        assert_eq!(act("go back one track"), Some(Action::Previous));
        assert_eq!(act("pon la anterior"), Some(Action::Previous));
        assert_eq!(act("regresa a la canción anterior"), Some(Action::Previous));
    }

    #[test]
    fn a_verb_alone_counts_only_while_something_plays() {
        assert!(parse("skip").unwrap().bare);
        assert!(parse("pausa").unwrap().bare);
        assert!(parse("play").unwrap().bare);
        assert!(!parse("skip that song").unwrap().bare);
        assert!(!parse("pausa Spotify").unwrap().bare);
        // Not media at all alone: a button ("Next") or a task to stop ("para").
        for text in [
            "next",
            "siguiente",
            "anterior",
            "para",
            "stop",
            "go back",
            "otra vez",
        ] {
            assert_eq!(act(text), None, "{text}");
        }
    }

    #[test]
    fn pausing_and_playing() {
        for text in [
            "pausa",
            "pause the music",
            "pausa la música",
            "para la música",
            "stop the music",
            "apaga la música",
        ] {
            assert_eq!(act(text), Some(Action::Pause), "{text}");
        }
        for text in [
            "play",
            "dale play",
            "pon música",
            "play some music",
            "reanuda la música",
            "quita la pausa",
            "resume",
        ] {
            assert_eq!(act(text), Some(Action::Play), "{text}");
        }
    }

    #[test]
    fn the_player_named_is_kept_apart() {
        let r = parse("pausa YouTube Music").unwrap();
        assert_eq!(r.action, Action::Pause);
        assert_eq!(r.player.map(|p| p.name.as_str()), Some("YouTube Music"));
        let r = parse("pon música en Spotify").unwrap();
        assert_eq!(
            (r.action, r.player.map(|p| p.name.as_str())),
            (Action::Play, Some("Spotify"))
        );
        let r = parse("baja el volumen de YouTube").unwrap();
        assert_eq!(r.action, Action::Volume(Volume::Down(10)));
        assert_eq!(r.player.map(|p| p.name.as_str()), Some("YouTube"));
    }

    #[test]
    fn volume_is_set_or_moved() {
        let v = |t: &str| act(t);
        assert_eq!(
            v("set volume to 30%"),
            Some(Action::Volume(Volume::Set(30)))
        );
        assert_eq!(
            v("pon el volumen al 50 %"),
            Some(Action::Volume(Volume::Set(50)))
        );
        assert_eq!(v("volumen 20"), Some(Action::Volume(Volume::Set(20))));
        assert_eq!(
            v("volume treinta por ciento"),
            Some(Action::Volume(Volume::Set(30)))
        );
        assert_eq!(v("sube el volumen"), Some(Action::Volume(Volume::Up(10))));
        assert_eq!(
            v("sube el volumen 20"),
            Some(Action::Volume(Volume::Up(20)))
        );
        assert_eq!(
            v("sube el volumen a 80"),
            Some(Action::Volume(Volume::Set(80)))
        );
        assert_eq!(v("baja la música"), Some(Action::Volume(Volume::Down(10))));
        assert_eq!(v("turn it down"), Some(Action::Volume(Volume::Down(10))));
        assert_eq!(v("volume up"), Some(Action::Volume(Volume::Up(10))));
        assert_eq!(
            v("volumen al máximo"),
            Some(Action::Volume(Volume::Set(100)))
        );
        assert_eq!(v("mute"), Some(Action::Volume(Volume::Mute)));
        assert_eq!(v("silencia Spotify"), Some(Action::Volume(Volume::Mute)));
        assert_eq!(v("quita el silencio"), Some(Action::Volume(Volume::Unmute)));
        assert_eq!(v("unmute"), Some(Action::Volume(Volume::Unmute)));
    }

    #[test]
    fn more_and_less_do_not_turn_the_volume_around() {
        for (text, level) in [
            ("baja más la música", Volume::Down(10)),
            ("baja más el volumen", Volume::Down(10)),
            ("bájale más a la música", Volume::Down(10)),
            ("pon la música más baja", Volume::Down(10)),
            ("pon la música más bajo", Volume::Down(10)),
            ("pon la música menos fuerte", Volume::Down(10)),
            ("turn the volume down more", Volume::Down(10)),
            ("baja el volumen 20 más", Volume::Down(20)),
            ("menos volumen", Volume::Down(10)),
            ("sube más la música", Volume::Up(10)),
            ("pon la música más alta", Volume::Up(10)),
            ("pon la música más fuerte", Volume::Up(10)),
            ("turn it up more", Volume::Up(10)),
            ("más volumen", Volume::Up(10)),
            ("more volume", Volume::Up(10)),
        ] {
            assert_eq!(act(text), Some(Action::Volume(level)), "{text}");
        }
    }

    #[test]
    fn shuffle_repeat_seek_and_restart() {
        assert_eq!(act("shuffle"), Some(Action::Shuffle(None)));
        assert_eq!(act("pon aleatorio"), Some(Action::Shuffle(Some(true))));
        assert_eq!(act("turn off shuffle"), Some(Action::Shuffle(Some(false))));
        assert_eq!(
            act("quita el aleatorio"),
            Some(Action::Shuffle(Some(false)))
        );
        assert_eq!(act("repeat this song"), Some(Action::Repeat(Repeat::Song)));
        assert_eq!(
            act("repite esta canción"),
            Some(Action::Repeat(Repeat::Song))
        );
        assert_eq!(act("repite la lista"), Some(Action::Repeat(Repeat::List)));
        assert_eq!(act("repeat off"), Some(Action::Repeat(Repeat::Off)));
        assert_eq!(act("repite"), None, "may ask for the answer again");
        assert_eq!(act("adelanta 30 segundos"), Some(Action::Seek(30)));
        assert_eq!(act("go back 10 seconds"), Some(Action::Seek(-10)));
        assert_eq!(act("skip a minute"), Some(Action::Seek(60)));
        assert_eq!(act("play it again"), Some(Action::Restart));
        assert_eq!(act("ponla desde el principio"), Some(Action::Restart));
        assert_eq!(act("restart the song"), Some(Action::Restart));
    }

    #[test]
    fn what_is_playing_is_asked() {
        for text in [
            "what's playing?",
            "what song is this",
            "¿Qué canción es esta?",
            "¿qué está sonando?",
            "who sings this",
            "¿cómo se llama esta canción?",
            "dime qué canción es",
        ] {
            assert_eq!(act(text), Some(Action::NowPlaying), "{text}");
        }
    }

    #[test]
    fn other_requests_are_not_media() {
        for text in [
            "pausa la descarga",
            "play Patience by Tame Impala",
            "pon Kanye West en Spotify",
            "skip the ad",
            "abre Spotify",
            "what is this",
            "baja la página",
            "sube el archivo",
            "next page",
            "cambia el fondo de pantalla",
            "para y guarda el documento",
            "Spotify",
        ] {
            assert_eq!(act(text), None, "{text}");
        }
    }

    /// What is plainly not about music goes to the model, whatever plays.
    #[test]
    fn words_that_are_not_about_music_are_left_alone() {
        for text in [
            "Resume esto",
            "resume este video",
            "resume el podcast",
            "resume mi lista",
            "cambia a Spotify",
            "vuelve a Spotify",
            "go back to YouTube",
            "regresa a YouTube Music",
            "baja la lista",
            "sube la lista",
            "sube el video a YouTube",
            "sube la canción a SoundCloud",
            "mute me",
            "unmute me",
            "prende el video",
            "start the video",
            "pon el tema",
        ] {
            assert_eq!(parse(text), None, "{text}");
        }
    }

    /// Words that may be about something else count only while something plays.
    #[test]
    fn doubtful_words_need_something_playing() {
        for (text, action) in [
            ("cambia el tema", Action::Next),
            ("pon otra", Action::Next),
            ("vuelve al tema", Action::Previous),
            ("reinicia", Action::Restart),
            ("restart", Action::Restart),
            ("reinicia Spotify", Action::Restart),
            ("quita la lista", Action::Pause),
            ("quita el video", Action::Pause),
            ("baja el video", Action::Volume(Volume::Down(10))),
            ("¿cuál es el tema?", Action::NowPlaying),
            ("mezcla la lista", Action::Shuffle(None)),
            ("sigue el video", Action::Play),
        ] {
            let r = parse(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!((r.action, r.bare), (action, true), "{text}");
        }
        for (text, action) in [
            ("cambia la canción", Action::Next),
            ("next song", Action::Next),
            ("la siguiente en Spotify", Action::Next),
            ("vuelve a la canción anterior", Action::Previous),
            ("restart the song", Action::Restart),
            ("play it again", Action::Restart),
            ("quita la música", Action::Pause),
            ("pausa el video", Action::Pause),
            ("play the video", Action::Play),
            ("resume the music", Action::Play),
            ("resume the video", Action::Play),
            ("resume la música", Action::Play),
            ("resume Spotify", Action::Play),
            ("baja la música", Action::Volume(Volume::Down(10))),
            ("súbele a Spotify", Action::Volume(Volume::Up(10))),
            ("súbele al video", Action::Volume(Volume::Up(10))),
            ("mute", Action::Volume(Volume::Mute)),
            ("¿qué tema está sonando?", Action::NowPlaying),
            ("pon aleatorio", Action::Shuffle(Some(true))),
        ] {
            let r = parse(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!((r.action, r.bare), (action, false), "{text}");
        }
    }

    #[test]
    fn players_are_found_by_name_and_session() {
        assert_eq!(player("Spotify").map(|p| p.name.as_str()), Some("Spotify"));
        let spotify = player("spotify").unwrap();
        assert!(spotify.has_session("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));
        assert!(spotify.has_process("Spotify.exe"));
        let yt = player("youtube music").unwrap();
        assert!(yt.has_session("Chrome"));
        assert!(yt.has_session("308046B0AF4A39CB"));
        assert!(!yt.has_session("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"));
        assert!(yt.has_process("msedge.exe"));
    }
}
