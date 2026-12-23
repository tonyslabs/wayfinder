//! What a request asks for: to be done, to be answered, or to be taught how.
//!
//! - **Do**: "open File Explorer and create a folder", "abre el bloc de notas", "can you…", and
//!   everything that is neither of the other two: "where is the history?", "¿cómo cambio el
//!   fondo?". What the user wants is nearly always the thing done, not a lesson.
//! - **Answer**: "what does this error mean?", "resume este correo", "¿cuánto suma esto?",
//!   "léeme el asunto", "is there a dark mode?": a reply in words about what the window shows.
//! - **Point**: only when asked to be taught: "explain to me how…", "break down how…", "show me
//!   how…", "dime dónde…", "enséñame…": the ring on the control to use, and the steps.

use crate::apps;

/// What the user wants from a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Do,
    Answer,
    Point,
}

/// What `text` asks for (see the module's notes).
pub fn of(text: &str) -> Intent {
    if is_command(text) {
        Intent::Do
    } else if wants_answer(text) {
        Intent::Answer
    } else if wants_teaching(text) {
        Intent::Point
    } else {
        Intent::Do
    }
}

/// Asks to be taught or shown how, rather than to have it done.
const TEACH_STARTS: &[&str] = &[
    "explain to me how",
    "explain me how",
    "explain how",
    "explain to me where",
    "explain where",
    "break down how",
    "break down for me how",
    "break it down how",
    "walk me through",
    "teach me",
    "show me how",
    "show me where",
    "tell me how",
    "tell me where",
    "guide me",
    "how would i",
    "explicame como",
    "explicame donde",
    "explicame paso a paso",
    "ensename",
    "enseñame",
    "muestrame como",
    "muestrame donde",
    "dime como",
    "dime donde",
    "guiame",
    "desglosame como",
];

/// Whether a request asks to be taught how ("explícame cómo…", "show me where…"): pointed at,
/// with the steps, instead of done.
pub fn wants_teaching(text: &str) -> bool {
    let plain = without_fillers(text);
    TEACH_STARTS.iter().any(|t| starts_with_words(&plain, t))
}

/// Whether a request is for a lesson and nothing else: "enséñame a exportar", "show me how…".
/// The same starts also ask what is there: "enséñame el error", "tell me how many there are",
/// "dime cómo se llama el documento".
pub fn wants_lesson(text: &str) -> bool {
    let plain = without_fillers(text);
    match plain.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["ensename" | "enseñame", next, ..] => matches!(*next, "a" | "como" | "donde" | "paso"),
        ["tell", "me", "how" | "where", next, ..] => {
            matches!(*next, "to" | "i" | "you" | "can" | "do")
        }
        ["dime", "como", "se", verb, ..] => !matches!(*verb, "llama" | "titula" | "ve" | "lee"),
        ["dime", "como" | "donde", next, ..] => !matches!(
            *next,
            "esta" | "estan" | "va" | "van" | "dice" | "sale" | "aparece" | "pone"
        ),
        _ => wants_teaching(text),
    }
}

/// Words a spoken request may start with that say nothing yet: "please", "okay", "oye"…
const FILLERS: &[&str] = &[
    "please",
    "okay",
    "ok",
    "so",
    "hey",
    "now",
    "and",
    "por favor",
    "oye",
    "bueno",
    "ahora",
    "y",
    "a ver",
    "porfa",
];
/// A request that starts like this asks to be shown or told, not to be done for the user.
const QUESTION_STARTS: &[&str] = &[
    "how",
    "where",
    "what",
    "which",
    "why",
    "when",
    "who",
    "is",
    "are",
    "does",
    "do i",
    "can i",
    "could i",
    "should",
    "show me",
    "teach me",
    "tell me",
    "explain",
    "help me find",
    "como",
    "donde",
    "que",
    "cual",
    "cuales",
    "por que",
    "cuando",
    "quien",
    "ensename",
    "enseñame",
    "muestrame",
    "dime",
    "explicame",
    "puedo",
    "se puede",
    "hay",
    "no",
];
/// Asking politely is still asking for it to be done: "can you open…", "¿puedes abrir…?".
const POLITE_STARTS: &[&str] = &[
    "can you",
    "could you",
    "would you",
    "will you",
    "i want you to",
    "i need you to",
    "puedes",
    "podrias",
    "me puedes",
    "me podrias",
    "quiero que",
    "necesito que",
];
/// Verbs that open a request to do something, in English and Spanish (imperative, and the
/// infinitive people often use when they speak to a computer).
const COMMAND_VERBS: &[&str] = &[
    "open",
    "close",
    "create",
    "make",
    "click",
    "press",
    "type",
    "write",
    "search",
    "find",
    "play",
    "pause",
    "switch",
    "turn",
    "change",
    "set",
    "select",
    "choose",
    "pick",
    "delete",
    "remove",
    "save",
    "rename",
    "move",
    "copy",
    "paste",
    "start",
    "launch",
    "run",
    "enable",
    "disable",
    "add",
    "go",
    "navigate",
    "minimize",
    "maximize",
    "scroll",
    "download",
    "send",
    "sort",
    "mute",
    "unmute",
    "refresh",
    "reload",
    "empty",
    "clear",
    "put",
    "show",
    "hide",
    "check",
    "uncheck",
    "toggle",
    "zoom",
    "undo",
    "redo",
    "share",
    "record",
    "capture",
    "lock",
    "dim",
    "extend",
    "duplicate",
    "rotate",
    "arrange",
    "print",
    "abre",
    "abrir",
    "cierra",
    "cerrar",
    "crea",
    "crear",
    "haz",
    "hacer",
    "dale",
    "da",
    "pulsa",
    "presiona",
    "aprieta",
    "escribe",
    "escribir",
    "busca",
    "buscar",
    "pon",
    "ponme",
    "poner",
    "reproduce",
    "pausa",
    "deten",
    "para",
    "cambia",
    "cambiar",
    "activa",
    "activar",
    "desactiva",
    "desactivar",
    "selecciona",
    "elige",
    "borra",
    "borrar",
    "elimina",
    "eliminar",
    "guarda",
    "guardar",
    "renombra",
    "mueve",
    "mover",
    "copia",
    "copiar",
    "pega",
    "pegar",
    "inicia",
    "iniciar",
    "ejecuta",
    "agrega",
    "agregar",
    "anade",
    "quita",
    "quitar",
    "minimiza",
    "maximiza",
    "baja",
    "sube",
    "descarga",
    "descargar",
    "envia",
    "enviar",
    "manda",
    "ve",
    "entra",
    "ordena",
    "silencia",
    "actualiza",
    "recarga",
    "vacia",
    "limpia",
    "muestra",
    "oculta",
    "marca",
    "desmarca",
    "apaga",
    "enciende",
    "deshaz",
    "rehaz",
    "llevame",
    "comparte",
    "compartir",
    "graba",
    "grabar",
    "bloquea",
    "bloquear",
    "proyecta",
    "extiende",
    "duplica",
    "gira",
    "organiza",
    "acomoda",
    "imprime",
];

/// Verbs of a command that only look at something: "busca el error en mi pantalla".
const LOOK_VERBS: &[&str] = &[
    "check", "show", "find", "search", "busca", "buscar", "muestra",
];

/// A command as it follows "quiero que…".
const ASKED_VERBS: &[&str] = &[
    "abras",
    "cierres",
    "guardes",
    "cambies",
    "compartas",
    "muevas",
    "pongas",
    "borres",
    "envies",
    "mandes",
    "copies",
    "minimices",
    "maximices",
    "grabes",
    "imprimas",
];

/// Whether a request asks for something to be done ("open File Explorer", "abre el explorador y
/// crea una carpeta") rather than shown or explained ("where is…", "¿cómo cambio…?", "show me…").
/// When unsure, it is not: pointing never changes anything.
pub fn is_command(text: &str) -> bool {
    let plain = without_fillers(text);
    let starts = |phrase: &str| starts_with_words(&plain, phrase);
    if POLITE_STARTS.iter().any(|p| starts(p)) {
        return true;
    }
    if QUESTION_STARTS.iter().any(|q| starts(q)) || text.contains('?') {
        return false;
    }
    COMMAND_VERBS.iter().any(|v| starts_with_verb(&plain, v))
}

/// Whether a request is a command that does something, not one that only looks: "guarda el
/// documento que tengo abierto" does, and "¿puedes ver mis dos pantallas?" does not. After "can
/// you" the verb has to be a known one, as those requests are as often a question.
fn is_order(text: &str) -> bool {
    let plain = without_fillers(text);
    let polite = POLITE_STARTS
        .iter()
        .find_map(|p| plain.strip_prefix(p).filter(|rest| rest.starts_with(' ')));
    let asked = match polite {
        Some(rest) => without_fillers(rest),
        None if is_command(text) => plain,
        None => return false,
    };
    let words: Vec<&str> = asked.split_whitespace().collect();
    match words.as_slice() {
        // "Ve mi pantalla" looks; "ve a la ventana que tengo abierta" goes.
        ["ve", next, ..] => matches!(*next, "a" | "al"),
        // "Haz un resumen de mi pantalla" is answered.
        ["haz" | "hacer" | "make", rest @ ..]
            if rest
                .iter()
                .any(|w| matches!(*w, "resumen" | "summary" | "lista" | "list")) =>
        {
            false
        }
        [verb, ..] => {
            !LOOK_VERBS.contains(verb)
                && (ASKED_VERBS.contains(verb)
                    || COMMAND_VERBS.iter().any(|v| starts_with_verb(&asked, v)))
        }
        [] => false,
    }
}

/// The request in plain words, without the fillers it may start with.
fn without_fillers(text: &str) -> String {
    let mut plain = apps::plain(text);
    loop {
        let before = plain.len();
        for filler in FILLERS {
            if let Some(rest) = plain.strip_prefix(filler)
                && (rest.is_empty() || rest.starts_with(' '))
            {
                plain = rest.trim_start().to_string();
            }
        }
        if plain.len() == before {
            break;
        }
    }
    plain
}

/// Whether `plain` starts with the words of `phrase` (whole words: "lee" is not "leer").
fn starts_with_words(plain: &str, phrase: &str) -> bool {
    plain
        .strip_prefix(phrase)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// Pronouns a Spanish command joins to its verb: "ciérralo", "tradúcela", "ábrelos".
const CLITICS: &[&str] = &["lo", "la", "los", "las", "le", "les"];

/// `starts_with_words`, or the verb with a pronoun joined to it: "cierralo" starts with "cierra".
fn starts_with_verb(plain: &str, verb: &str) -> bool {
    if starts_with_words(plain, verb) {
        return true;
    }
    let first = plain.split(' ').next().unwrap_or_default();
    !verb.contains(' ')
        && first
            .strip_prefix(verb)
            .is_some_and(|rest| CLITICS.contains(&rest))
}

/// A request that starts like this wants a reply in words about what the window shows, not a
/// control pointed at. "How do I…", "where…", "which…" and "show me…" are pointed at instead.
const ANSWER_STARTS: &[&str] = &[
    "what is",
    "whats",
    "what s",
    "what does",
    "what do",
    "what are",
    "what was",
    "what did",
    "why",
    "who",
    "explain",
    "summarize",
    "summarise",
    "read",
    "translate",
    "how much",
    "how many",
    "how long",
    "tell me",
    "is this",
    "is it",
    "are there",
    "does this",
    "is there",
    "does it",
    "break down",
    "break it down",
    "give me a summary",
    "give me summary",
    "que es",
    "que significa",
    "hay",
    "se puede",
    "desglosa",
    "desglosame",
    "dame un resumen",
    "dame resumen",
    "que dice",
    "que hace",
    "que son",
    "que pasa",
    "que paso",
    "por que",
    "quien",
    "explicame",
    "explica",
    "resume",
    "resumeme",
    "leeme",
    "lee",
    "traduce",
    "traduceme",
    "cuanto",
    "cuantos",
    "cuantas",
    "cuanta",
    "dime",
    "de que trata",
];

/// Requests for a tour of the window: its main parts numbered on screen, and what it is for.
/// Written as `apps::plain` leaves them: without "the", "el" or "la".
const TOUR_STARTS: &[&str] = &[
    "explain this window",
    "explain this screen",
    "explain this app",
    "explain window",
    "show me around",
    "give me a tour",
    "what can i do here",
    "what is this window for",
    "what are all these buttons",
    "what does each button do",
    "explicame esta ventana",
    "explicame esta pantalla",
    "explicame esta app",
    "explicame ventana",
    "dame un tour",
    "dame un recorrido",
    "que puedo hacer aqui",
    "para que sirve esta ventana",
    "para que sirven estos botones",
    "que hace cada boton",
    "ensename esta ventana",
    "ensename ventana",
];

/// Whether a request asks for a tour of the window (checked before an answer in words: "explain
/// this window" is a tour, "explain this error" an answer).
pub fn wants_tour(text: &str) -> bool {
    let plain = without_fillers(text);
    TOUR_STARTS.iter().any(|t| starts_with_words(&plain, t))
}

/// Words that can only mean every window or monitor, written as `apps::plain` leaves them
/// (without "the", "el" or "la"). Such a question sends pictures of every monitor and the text of
/// several windows, so words that may as well mean the window in front are not here: "this error
/// on screen", "my screen", "what do you see".
const SCREEN_PHRASES: &[&str] = &[
    "my screens",
    "both screens",
    "all screens",
    "all my screens",
    "my monitors",
    "both monitors",
    "all monitors",
    "whole screen",
    "entire screen",
    "all my windows",
    "all windows",
    "all open windows",
    "windows i have open",
    "what do i have open",
    "what i have open",
    "everything i have open",
    "mis pantallas",
    "ambas pantallas",
    "dos pantallas",
    "todas las pantallas",
    "mis monitores",
    "toda pantalla",
    "todo pantalla",
    "mis ventanas",
    "todas las ventanas",
    "ventanas abiertas",
    "ventanas tengo abiertas",
    "lo que tengo abierto",
    "dime que tengo abierto",
    "decirme que tengo abierto",
    "digas que tengo abierto",
];

/// The same, only when the request begins with them: further in, "the document I have open" is
/// one window's.
const SCREEN_STARTS: &[&str] = &["que tengo abierto", "y que tengo abierto"];

/// The answer to "shall I send it?": `Some(true)` only for a plain yes, `Some(false)` for a plain
/// no, `None` for anything else ("yes, but change the date", "send it to Pedro instead"), which is
/// more to the task. A message sent by mistake cannot be taken back, so each word has to be known:
/// one that is not makes the answer more than a yes or a no.
pub fn yes_or_no(text: &str) -> Option<bool> {
    const YES: &[&str] = &[
        "si",
        "sip",
        "yes",
        "yeah",
        "yep",
        "yup",
        "sure",
        "ok",
        "okay",
        "vale",
        "dale",
        "claro",
        "envialo",
        "enviala",
        "enviaselo",
        "envia",
        "enviar",
        "mandalo",
        "mandala",
        "mandaselo",
        "manda",
        "send",
        "hazlo",
        "do",
        "adelante",
        "correcto",
        "correct",
        "perfecto",
        "perfect",
        "exacto",
        "absolutely",
        "confirmo",
        "listo",
        "afirmativo",
        "go",
    ];
    // Words that change nothing in a plain yes: "sí, por favor, envía el mensaje ya".
    const WITH_YES: &[&str] = &[
        "it", "that", "this", "message", "email", "mail", "ahead", "now", "right", "away",
        "please", "thanks", "thank", "you", "and", "so", "hey", "well", "of", "course", "mensaje",
        "correo", "lo", "eso", "asi", "que", "esta", "bien", "muy", "ya", "ahora", "mismo", "por",
        "favor", "porfa", "supuesto", "gracias", "y", "bueno", "oye", "pues",
    ];
    // "Don't" is read as "don t": the apostrophe is not a letter.
    const NO: &[&str] = &[
        "no",
        "nope",
        "nah",
        "not",
        "don",
        "dont",
        "never",
        "nunca",
        "cancel",
        "cancela",
        "cancelalo",
        "para",
        "espera",
        "esperate",
        "wait",
        "hold",
        "detente",
        "stop",
        "dejalo",
        "olvidalo",
        "negativo",
    ];
    // Words that may go with a plain no: "no, no lo envíes todavía", "I'm not sure".
    const WITH_NO: &[&str] = &[
        "lo", "la", "envies", "mandes", "hagas", "nada", "todavia", "aun", "ya", "ahora", "mejor",
        "gracias", "claro", "que", "bueno", "pues", "oye", "y", "por", "favor", "porfa", "un",
        "momento", "segundo", "estoy", "seguro", "segura", "t", "it", "do", "that", "send", "yet",
        "now", "on", "a", "moment", "second", "minute", "i", "m", "am", "sure", "want", "to",
        "please", "thanks", "ok", "okay", "so", "and", "hey", "well",
    ];
    let plain = apps::plain(text);
    // "Cancela la tarea" is a no to the send too.
    if only_stops(&plain) {
        return Some(false);
    }
    let words: Vec<&str> = plain.split_whitespace().collect();
    let only = |a: &[&str], b: &[&str]| words.iter().all(|w| a.contains(w) || b.contains(w));
    if words.iter().any(|w| NO.contains(w)) {
        return only(NO, WITH_NO).then_some(false);
    }
    // Asked back ("send it?") it is a doubt, or Wayfinder's own question heard again.
    let yes = words.iter().any(|w| YES.contains(w)) && only(YES, WITH_YES) && !text.contains('?');
    yes.then_some(true)
}

/// Whether a question is about the whole screen: "what do I have open?", "resume mis ventanas".
/// A command or a lesson that only mentions it is not one ("cambia el fondo de mi pantalla",
/// "enséñame a compartir mi pantalla").
pub fn wants_screen(text: &str) -> bool {
    if is_order(text) || wants_lesson(text) {
        return false;
    }
    let plain = format!(" {} ", apps::plain(text));
    let spoken = without_fillers(text);
    // "How do I use the whole screen?", "where is close all windows?" and what is "in this"
    // menu ask about the window in front.
    let asks_how = ["como", "donde", "how", "where"]
        .iter()
        .any(|w| starts_with_words(&spoken, w));
    let about_one = [
        "en este", "en esta", "in this", "boton", "opcion", "button", "option",
    ]
    .iter()
    .any(|p| plain.contains(&format!(" {p} ")));
    if asks_how || about_one {
        return false;
    }
    SCREEN_PHRASES
        .iter()
        .any(|p| plain.contains(&format!(" {p} ")))
        || SCREEN_STARTS.iter().any(|p| starts_with_words(&spoken, p))
}

/// Whether a request names a window by one of `labels` (its app or the end of its title), as
/// in "what does the error in Notepad say?" or "¿qué dice el correo en Outlook?".
pub fn names_window(text: &str, labels: &[String]) -> bool {
    let plain = format!(" {} ", apps::plain(text));
    labels.iter().any(|label| {
        let label = apps::plain(label);
        label.chars().count() >= 4
            && ["in", "en", "on", "from", "de", "del"]
                .iter()
                .any(|by| plain.contains(&format!(" {by} {label} ")))
    })
}

/// What stops a task when said after Shift: the whole of it, so "para el viernes" goes on.
const STOP_WORDS: &[&str] = &[
    "stop",
    "stop it",
    "cancel",
    "cancel it",
    "never mind",
    "nevermind",
    "forget it",
    "abort",
    "para",
    "paralo",
    "parale",
    "detente",
    "detenlo",
    "cancela",
    "cancelalo",
    "basta",
    "ya",
    "ya no",
    "olvidalo",
    "no lo hagas",
    "alto",
    "no sigas",
    "ya no sigas",
    "no mas",
    "ya no mas",
    "leave it",
    "drop it",
    "that s enough",
    "para lo que estas haciendo",
    "deja lo que estas haciendo",
    "stop what you re doing",
    "stop what you are doing",
];

/// Whether what the user said while a task runs asks to stop it ("stop", "para", "cancélalo",
/// "cancela la tarea").
pub fn is_stop(text: &str) -> bool {
    let plain = without_fillers(text);
    STOP_WORDS.contains(&plain.as_str()) || only_stops(&plain)
}

/// "Para, para", "para ya", "ya, detente por favor", "stop that": only words that mean stop,
/// what is stopped (the task, "that") and courtesy, with at least one that means stop. Anything
/// else is part of a request: "para la música", "cancela la cita", "stop at the second folder".
fn only_stops(plain: &str) -> bool {
    const STOPS: &[&str] = &[
        "stop",
        "cancel",
        "abort",
        "halt",
        "quit",
        "end",
        "enough",
        "para",
        "parate",
        "paralo",
        "parala",
        "parale",
        "detente",
        "deten",
        "detenlo",
        "detenla",
        "cancela",
        "cancelar",
        "cancelalo",
        "cancelala",
        "aborta",
        "frena",
        "deja",
        "dejalo",
        "dejala",
        "basta",
        "suficiente",
        "alto",
    ];
    const ALSO: &[&str] = &[
        "ya",
        "ahora",
        "now",
        "it",
        "please",
        "por",
        "favor",
        "todo",
        "eso",
        "esto",
        "no",
        "right",
        "wait",
        "espera",
        "that",
        "this",
        "everything",
        "all",
        "there",
        "here",
        "task",
        "job",
        "doing",
        "working",
        "tarea",
        "proceso",
        "esa",
        "esta",
        "ese",
        "de",
        "hacer",
        "hacerlo",
        "asi",
        "ahi",
        "aqui",
        "mismo",
    ];
    let words: Vec<&str> = plain.split_whitespace().collect();
    words.len() <= 6
        && words.iter().any(|w| STOPS.contains(w))
        && words.iter().all(|w| STOPS.contains(w) || ALSO.contains(w))
}

/// Whether what the user said during a pause asks the task to go on ("sigue", "continúa",
/// "go on"): only such words and courtesy.
pub fn is_go_on(text: &str) -> bool {
    const GO_ON: &[&str] = &[
        "sigue",
        "siguele",
        "seguir",
        "continua",
        "continuale",
        "continuar",
        "adelante",
        "dale",
        "go",
        "continue",
        "resume",
        "keep",
    ];
    const ALSO: &[&str] = &[
        "on", "going", "ahead", "nomas", "ya", "si", "yes", "con", "eso", "lo", "tuyo", "la",
        "tarea", "it", "please", "por", "favor", "ahora", "now",
    ];
    let plain = without_fillers(text);
    let words: Vec<&str> = plain.split_whitespace().collect();
    !words.is_empty()
        && words.len() <= 6
        && words.iter().any(|w| GO_ON.contains(w))
        && words.iter().all(|w| GO_ON.contains(w) || ALSO.contains(w))
}

/// Requests that take the drawings off the screen.
const CLEAR_STARTS: &[&str] = &[
    "clear marks",
    "clear screen",
    "clear drawings",
    "erase drawings",
    "remove drawings",
    "remove marks",
    "hide marks",
    "borra los dibujos",
    "borra las marcas",
    "quita los dibujos",
    "quita las marcas",
    "limpia pantalla",
    "limpia los dibujos",
    "limpia las marcas",
];

/// What may follow them and still be only that: "borra los dibujos de la pantalla, por favor",
/// "remove the marks you made".
const CLEAR_ENDS: &[&str] = &[
    "de",
    "from",
    "off",
    "on",
    "in",
    "en",
    "pantalla",
    "screen",
    "mi",
    "my",
    "ya",
    "ahora",
    "now",
    "por",
    "favor",
    "porfa",
    "please",
    "todo",
    "todos",
    "todas",
    "all",
    "que",
    "hiciste",
    "pusiste",
    "dibujaste",
    "you",
    "made",
    "drew",
    "put",
];

/// Whether a request asks to clear the drawings (checked before commands: "borra" is one). Only
/// the whole of it: "quita las marcas de agua" is about the document.
pub fn wants_clear(text: &str) -> bool {
    let plain = without_fillers(text);
    matches!(
        plain.as_str(),
        "clear" | "limpia" | "limpiar" | "borra todo"
    ) || CLEAR_STARTS
        .iter()
        .any(|c| starts_with_words(&plain, c) && only_ends_with(&plain[c.len()..], CLEAR_ENDS))
}

/// Whether what is left of a request after the words that matter is only `ends`.
pub fn only_ends_with(rest: &str, ends: &[&str]) -> bool {
    rest.split_whitespace().all(|w| ends.contains(&w))
}

/// Questions that start like an answer but ask what to use, so they are pointed at: "what do I
/// click to save?", "¿qué hago para…?".
const POINT_STARTS: &[&str] = &[
    "what do i",
    "what should i",
    "what can i",
    "what button",
    "what menu",
    "que hago",
    "que tengo que",
    "que debo",
    "que boton",
    "que menu",
    "dime donde",
    "dime como",
    "tell me where",
    "tell me how",
];

/// Whether a request (not a command) wants an answer in words rather than a control pointed at.
pub fn wants_answer(text: &str) -> bool {
    let plain = without_fillers(text);
    if POINT_STARTS
        .iter()
        .chain(TEACH_STARTS)
        .any(|p| starts_with_words(&plain, p))
    {
        return false;
    }
    ANSWER_STARTS.iter().any(|a| starts_with_verb(&plain, a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_send_is_answered_yes_no_or_with_more() {
        assert_eq!(yes_or_no("Sí."), Some(true));
        assert_eq!(yes_or_no("Sí, envíalo"), Some(true));
        assert_eq!(yes_or_no("Dale"), Some(true));
        assert_eq!(yes_or_no("Yes, send it."), Some(true));
        assert_eq!(yes_or_no("No."), Some(false));
        assert_eq!(yes_or_no("No, no lo envíes todavía"), Some(false));
        assert_eq!(yes_or_no("No, ponle un saludo primero"), None);
        assert_eq!(yes_or_no("Cámbialo a mañana"), None);
        assert_eq!(yes_or_no(""), None);
    }

    #[test]
    fn only_a_plain_yes_sends() {
        for yes in [
            "Ok",
            "Okay.",
            "Sí, dale",
            "Sí, sí, por favor, envíalo ya",
            "Claro que sí",
            "Bueno, envíalo",
            "Envía el mensaje",
            "Mándalo ahora",
            "Send it",
            "Send it now, please",
            "Yes, please.",
            "Yeah, go ahead",
            "Do it",
            "Sure",
            "¡Hazlo!",
        ] {
            assert_eq!(yes_or_no(yes), Some(true), "{yes}");
        }
        for no in [
            "Don't send it",
            "Don’t send it",
            "Do not send it",
            "Wait, don't send it",
            "Not sure",
            "I'm not sure",
            "Not yet",
            "Never",
            "Wait",
            "Ok, no",
            "Mejor no",
            "No estoy seguro",
            "Espera un momento",
            "No lo mandes",
        ] {
            assert_eq!(yes_or_no(no), Some(false), "{no}");
        }
        // More to the task: it is planned again, and asked again before anything goes.
        for more in [
            "Go back",
            "Yes, but change the date",
            "Sí, pero ponle un saludo",
            "Dale, pero quita lo último",
            "Envíalo mañana a las 8",
            "Send it to Pedro instead",
            "Send it tomorrow",
            "Envía otro mensaje",
            "A ver si está bien",
            "¿Lo envío?",
            "Send it?",
            "Ya",
        ] {
            assert_eq!(yes_or_no(more), None, "{more}");
        }
    }

    #[test]
    fn questions_about_both_screens_are_about_the_screen() {
        assert!(wants_screen("Can you see both of my screens?"));
        assert!(wants_screen("¿Puedes ver mis dos pantallas?"));
    }

    #[test]
    fn only_unambiguous_words_mean_the_whole_screen() {
        for all in [
            "¿Qué tengo abierto?",
            "Resume toda la pantalla",
            "¿Qué hay en mis ventanas?",
            "Summarize the whole screen",
            "What do I have open?",
        ] {
            assert!(wants_screen(all), "{all}");
        }
        for front in [
            "¿Qué dice este error en pantalla?",
            "¿Qué ves?",
            "Summarize my screen",
            "¿Qué hay en la pantalla?",
            "What is on screen?",
            "¿Puedes ver mi pantalla?",
            "Dime cómo se llama el documento que tengo abierto",
            "What is open in this menu?",
            "¿Cómo pongo el video en toda la pantalla?",
            "How do I make it use the whole screen?",
            "¿Dónde está la opción de cerrar todas las ventanas?",
            "Where is the option to close all windows?",
            "¿Dónde cambio la resolución de mis pantallas?",
            "¿Qué hace el botón de ordenar mis ventanas?",
            "¿Qué tengo abierto en este menú?",
            "Where do I see all open windows in this app?",
            "How do I open Windows settings?",
            "What is my Windows version?",
        ] {
            assert!(!wants_screen(front), "{front}");
        }
    }

    #[test]
    fn commands_are_told_from_questions() {
        for command in [
            "Open the File Manager and create a new folder called Test.",
            "Abre el explorador y crea una carpeta que se llame Test.",
            "Please close this tab.",
            "Por favor, cierra esta pestaña.",
            "Okay, switch to dark mode.",
            "Can you open Notepad?",
            "¿Puedes abrir el bloc de notas?",
            "Cambia el tema a oscuro.",
            "Pon la canción siguiente",
            "Show hidden files",
        ] {
            assert!(is_command(command), "{command}");
        }
        for question in [
            "Show me how to change the background on the Windows desktop.",
            "¿Dónde está la configuración?",
            "Where is the history",
            "How do I open settings?",
            "Enséñame a cambiar el fondo",
            "Muéstrame dónde se guarda",
            "No, it's in the View menu.",
            "Qué hace este botón",
            "The weather today",
            "",
        ] {
            assert!(!is_command(question), "{question}");
        }
    }

    #[test]
    fn questions_about_the_window_are_answered() {
        for question in [
            "What does this error mean?",
            "Summarize this email.",
            "Read me the subject",
            "How many files are selected?",
            "¿Qué significa este error?",
            "Resume este correo",
            "Por favor, léeme el asunto",
            "¿Cuánto suma esta columna?",
            "Explícame esta gráfica",
            "Dime de qué trata la página",
            "Qué hace este botón",
        ] {
            assert_eq!(of(question), Intent::Answer, "{question}");
        }
        // Done for the user unless they ask to be taught.
        for question in [
            "Where is the history?",
            "How do I change the background?",
            "¿Dónde está la configuración?",
            "¿Cómo cambio el fondo?",
            "Which button prints?",
            "What do I click to save?",
            "¿Qué hago para exportar?",
            "Show me the history",
        ] {
            assert_eq!(of(question), Intent::Do, "{question}");
        }
        for question in [
            "Explain to me how to change the background",
            "Break down for me how to export this",
            "Show me how to add a column",
            "Enséñame a guardar como PDF",
            "Dime dónde está el historial",
            "Explícame cómo exportar a PDF",
            "Tell me where the history is",
            "Walk me through adding a column",
        ] {
            assert_eq!(of(question), Intent::Point, "{question}");
            assert!(wants_teaching(question), "{question}");
        }
        for question in [
            "Break down this report",
            "Is there a dark mode?",
            "¿Se puede exportar a PDF?",
            "¿Hay errores en la lista?",
        ] {
            assert_eq!(of(question), Intent::Answer, "{question}");
        }
        assert_eq!(of("Abre el explorador de archivos"), Intent::Do);
        assert!(wants_tour("Explícame esta ventana"));
        assert!(wants_tour("Show me around"));
        assert!(wants_tour("¿Qué puedo hacer aquí?"));
        assert!(!wants_tour("Explícame este error"));
        assert!(wants_screen("What do I have open?"));
        assert!(wants_screen("Resume todo lo que tengo abierto"));
        assert!(
            !wants_screen("Open the screen settings"),
            "no phrase about the screen"
        );
        for asks in [
            "¿Puedes ver mis dos pantallas?",
            "Can you see both screens?",
            "¿Puedes decirme qué tengo abierto?",
            "Quiero que me digas qué tengo abierto",
            "Enséñame lo que tengo abierto",
            "¿Puedes darme un resumen de lo que tengo abierto?",
            "Tell me how many windows I have open",
        ] {
            assert!(wants_screen(asks), "{asks}");
        }
        for does in [
            "Guarda el documento que tengo abierto",
            "¿Puedes guardar el documento que tengo abierto?",
            "Quiero que guardes el documento que tengo abierto",
            "Could you please close all my windows?",
            "Cambia el fondo de mi pantalla",
            "Share my screen in Teams",
            "Comparte mi pantalla",
            "Close all my windows",
            "Ve a la ventana que tengo abierta",
        ] {
            assert!(!wants_screen(does), "{does}");
            assert!(is_command(does), "{does}");
        }
        for lesson in [
            "Enséñame a compartir mi pantalla",
            "Show me how to share my screen",
            "Enséñame a exportar a PDF en Word",
            "Dime cómo comparto mi pantalla",
            "Dime cómo se exporta a PDF en Word",
        ] {
            assert!(wants_lesson(lesson) && !wants_screen(lesson), "{lesson}");
        }
        for shown in [
            "Enséñame el error en Word",
            "Dime dónde dice el total en Word",
            "Tell me how much the invoice in Word adds up to",
        ] {
            assert!(!wants_lesson(shown), "{shown}");
        }
        let notepad = ["Notepad".to_string(), "Bloc de notas".to_string()];
        assert!(names_window(
            "What does the error in Notepad say?",
            &notepad
        ));
        assert!(names_window(
            "¿Qué dice el error en el bloc de notas?",
            &notepad
        ));
        assert!(!names_window("Take notes", &notepad));
        assert!(
            !names_window("What is in it?", &["it".to_string()]),
            "too short a label"
        );
        assert!(is_stop("Stop!"));
        assert!(is_stop("Para."));
        assert!(is_stop("Okay, cancélalo"));
        assert!(!is_stop("Para el viernes"), "only the whole of it");
        assert!(!is_stop("Stop at the second folder"));
        assert!(is_stop("Para, para."));
        assert!(is_stop("¡Para ya!"));
        assert!(is_stop("Ya, detente por favor"));
        assert!(is_stop("Stop, stop, stop"));
        assert!(!is_stop("No, usa la carpeta Descargas"));
        for stop in [
            "Cancela la tarea",
            "Detén la tarea",
            "Stop that",
            "Cancel the task",
            "Párate",
            "Stop doing that",
            "Deja de hacer eso, por favor",
            "Para ahí",
            "Déjalo así",
            "Cancela esa tarea ya",
            "Stop what you're doing",
            "Okay, that's enough",
            "No sigas",
        ] {
            assert!(is_stop(stop), "{stop}");
            // As the answer to "shall I send it?", never a yes.
            assert_ne!(yes_or_no(stop), Some(true), "{stop}");
        }
        assert_eq!(yes_or_no("Cancela la tarea"), Some(false));
        assert_eq!(yes_or_no("Stop that"), Some(false));
        assert_eq!(yes_or_no("Ya"), None);
        for more in [
            "Cancela la cita del lunes",
            "Cancel that order",
            "Detén la música",
            "Deja abierto el correo",
            "Don't stop",
            "¿Para qué?",
            "Termina la tarea",
            "Finish the task",
            "Go to the end",
        ] {
            assert!(!is_stop(more), "{more}");
        }
        assert!(is_go_on("Sigue."));
        assert!(is_go_on("Sí, continúa"));
        assert!(is_go_on("Okay, go on"));
        assert!(is_go_on("Dale, sigue con lo tuyo"));
        assert!(!is_go_on("Abre el correo y escribe hola"));
        assert!(
            !is_go_on("Sigue las instrucciones del correo"),
            "a request, not go on"
        );
        assert!(!is_go_on("Go to settings"));
        assert!(!is_stop("Para la música"));
        // "Abre…" heard as "Para…": a request, not a stop, and more to a send, not a no.
        assert!(!is_stop("Para la configuración de Bluetooth"));
        assert!(!is_stop(
            "Para el explorador de archivos y crea una carpeta"
        ));
        assert_eq!(yes_or_no("Para la configuración de Bluetooth"), None);
        assert_eq!(of("Para la configuración de Bluetooth"), Intent::Do);
        assert!(wants_clear("Borra los dibujos"));
        assert!(wants_clear("Clear."));
        assert!(wants_clear("Ok, limpia la pantalla"));
        assert!(!wants_clear("Borra el archivo"));
        assert!(wants_clear("Borra los dibujos de la pantalla, por favor"));
        assert!(wants_clear("Remove the marks you made"));
        for other in [
            "Quita las marcas de agua",
            "Clear the screen recordings",
            "Borra los dibujos del documento",
            "Limpia la pantalla del juego",
        ] {
            assert!(!wants_clear(other), "{other}");
            assert_eq!(of(other), Intent::Do, "{other}");
        }
        assert_eq!(of("Y ahora ciérralo"), Intent::Do);
        assert_eq!(of("Ábrelo"), Intent::Do);
        assert_eq!(of("Tradúcelo al inglés"), Intent::Answer);
        assert_eq!(of("Resúmelo"), Intent::Answer);
        assert_eq!(of("Lee el asunto"), Intent::Answer);
        assert_eq!(
            of("Dame un resumen"),
            Intent::Answer,
            "«dame» is not «da» + a pronoun"
        );
        assert!(!is_command("Dame un resumen"));
    }
}
