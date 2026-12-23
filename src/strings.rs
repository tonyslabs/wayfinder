//! The words Wayfinder shows, in English and Spanish.
//!
//! The menu and the "Listening…" pill follow `ui_language` (or Windows' display language).
//! Everything after the request follows the language it was spoken in.

use crate::brain::Language;
use crate::clock::Stamp;

pub struct Strings {
    pub listening: &'static str,
    pub thinking: &'static str,
    pub not_heard: &'static str,
    pub blocked: &'static str,
    pub doing: &'static str,
    pub what_to_do: &'static str,
    pub paused: &'static str,
    /// Shift during a task.
    pub listening_more: &'static str,
    /// The name or the hotkey during a pause.
    pub listening_new: &'static str,
    /// What the user added during a task; `{what}` is it.
    pub added: &'static str,
    pub heard_nothing: &'static str,
    pub stopped_by_voice: &'static str,
    pub pause_too_long: &'static str,
    pub your_turn: &'static str,
    /// A lesson's turn: click where it points, or press the key.
    pub teach_click: &'static str,
    pub teach_key: &'static str,
    pub your_turn_key: &'static str,
    pub not_confirmed: &'static str,
    /// Read back before a send: what the step does ("Envío el mensaje a Ana"), and the message.
    pub send_question: &'static str,
    pub send_question_bare: &'static str,
    /// After the tone: the microphone is open for the answer.
    pub say_yes_or_no: &'static str,
    /// The question again, short, when no answer was heard.
    pub not_heard_ask_again: &'static str,
    /// A send nobody answered, waiting: how to answer it still ({name}: the first name).
    pub send_waits: &'static str,
    /// The same, with the names off.
    pub send_waits_shift: &'static str,
    pub not_sent: &'static str,
    /// A risky step waited a minute and the user did nothing.
    pub not_confirmed_in_time: &'static str,
    pub no_controls: &'static str,
    /// A drag that could delete or send; `{name}` is the control.
    pub drag_risky: &'static str,
    pub stuck: &'static str,
    pub window_closed: &'static str,
    pub too_many_steps: &'static str,
    pub terminal_cannot_confirm: &'static str,
    pub done_in: &'static str,
    pub stopped: &'static str,
    pub open_config: &'static str,
    pub open_logs: &'static str,
    pub autostart: &'static str,
    pub quit: &'static str,
    pub hotkey_taken: &'static str,
    pub config_problem: &'static str,
    pub open_lessons: &'static str,
    pub open_preferences: &'static str,
    pub settings_title: &'static str,
    pub forget_preferences: &'static str,
    pub clear_drawings: &'static str,
    /// A preference was kept; `{what}` is it.
    pub remembered: &'static str,
    pub forgot: &'static str,
    /// The menu item that turns the wake word on and off: "Listen for “Wayfinder”".
    pub listen_for: &'static str,
    pub wake_failed: &'static str,
    pub wake_waiting: &'static str,
    pub speak_answers: &'static str,
    pub speech_language: &'static str,
    pub action_speed: &'static str,
    /// Deliberate, balanced, fast.
    pub paces: [&'static str; 3],
    /// The caption's submenu, its styles and sizes, and the sample shown when one is picked.
    pub caption: &'static str,
    pub caption_styles: [&'static str; 2],
    pub caption_sizes: [&'static str; 4],
    pub caption_sample: &'static str,
    pub obey: &'static str,
    /// The menu item that keeps listening for the name while media plays.
    pub wake_during_media: &'static str,
    pub think_steps: &'static str,
    pub finish_unchecked: &'static str,
    pub about_to: &'static str,
    pub esc_cancels: &'static str,
    pub app_not_found: &'static str,
    pub app_not_front: &'static str,
    /// A window a task switched to did not come to the front; `{window}` is its app.
    pub window_not_front: &'static str,
    pub private_window: &'static str,
    pub no_picture_hidden: &'static str,
    pub no_picture_terminal: &'static str,
    /// The keyboard and the mouse cannot be watched, so nothing is done.
    pub cannot_watch: &'static str,
    /// The model did not find what was asked for.
    pub not_seen: &'static str,
    /// An app that ends the session or removes something is not opened.
    pub app_risky: &'static str,
    /// Nothing is done without the drawings on screen.
    pub no_overlay: &'static str,
    /// An address that runs code or opens a file of the computer.
    pub bad_address: &'static str,
    /// An address the user did not say; {dest} is where it goes.
    pub confirm_address: &'static str,
    /// Enter would send an address the user did not say; {dest}.
    pub confirm_enter: &'static str,
    /// A file about to be dragged; {name}.
    pub confirm_drag: &'static str,
    // The journal's digest.
    pub requests: &'static str,
    pub request_one: &'static str,
    pub answered: &'static str,
    pub answered_one: &'static str,
    pub from_memory: &'static str,
    pub from_memory_one: &'static str,
    pub not_heard_short: &'static str,
    pub cancelled_short: &'static str,
    pub failed_short: &'static str,
    pub cancelled_one: &'static str,
    pub failed_one: &'static str,
    pub average: &'static str,
    pub work_omitted: &'static str,
    pub correction: &'static str,
    pub learned: &'static str,
    pub how_clicked: &'static str,
    pub how_corrected: &'static str,
    pub how_observed: &'static str,
    /// Media requests (`media`): `{what}` is "title — artist", `{app}` a player, `{n}` a number.
    pub media_playing: &'static str,
    pub media_paused: &'static str,
    pub media_next: &'static str,
    pub media_previous: &'static str,
    pub media_restart: &'static str,
    pub media_forward: &'static str,
    pub media_back: &'static str,
    pub media_shuffle_on: &'static str,
    pub media_shuffle_off: &'static str,
    pub media_repeat_song: &'static str,
    pub media_repeat_list: &'static str,
    pub media_repeat_off: &'static str,
    pub media_volume: &'static str,
    pub media_app_volume: &'static str,
    pub media_muted: &'static str,
    pub media_unmuted: &'static str,
    pub media_now: &'static str,
    pub media_nothing: &'static str,
    pub media_not_open: &'static str,
    pub media_opening: &'static str,
    pub date: fn(&Stamp) -> String,
    pub seconds: fn(f64) -> String,
}

pub static EN: Strings = Strings {
    listening: "Listening… (Esc cancels)",
    thinking: "Thinking",
    not_heard: "I did not hear a request. Press the hotkey and try again.",
    blocked: "This window is private (blocked): Wayfinder does not read it.",
    doing: "Doing",
    what_to_do: "What should I do? Say the task after \"do it\".",
    paused: "Paused: you took over. Call me or press the hotkey to go on or to ask for something else; Esc stops.",
    listening_more: "Listening: add to the task, or say “stop”.",
    listening_new: "Listening: ask for something else, or say “go on”.",
    added: "Got it, going on with: {what}",
    heard_nothing: "I heard nothing; going on.",
    stopped_by_voice: "Stopped, as you said.",
    pause_too_long: "Stopped: paused for too long.",
    your_turn: "Your turn: click it yourself to go on, within a minute. Shift: talk to me. Esc: stop.",
    teach_click: "your turn: click where I point (Esc to stop)",
    teach_key: "your turn: press {key} (Esc to stop)",
    your_turn_key: "Your turn: press {key} yourself to go on, within a minute. Shift: talk to me. Esc: stop.",
    not_confirmed: "Stopped: you did something else.",
    send_question: "{what}: “{message}”. Shall I send it?",
    send_question_bare: "{what}. Shall I send it?",
    say_yes_or_no: "Your turn, now: say “yes” or “no”.",
    not_heard_ask_again: "I didn't hear you. Shall I send it? Yes or no?",
    send_waits: "Not sent yet. To send it, say “{name}, yes”, or Shift and “yes”. Esc: stop.",
    send_waits_shift: "Not sent yet. To send it, press Shift and say “yes”. Esc: stop.",
    not_sent: "I didn't send it.",
    not_confirmed_in_time: "Stopped: I waited a minute for you to confirm.",
    no_controls: "This window does not expose its controls; here I can only point.",
    drag_risky: "A drag with \"{name}\" could delete or send something: do that one yourself.",
    stuck: "Stopped: I was repeating the same step.",
    window_closed: "The window closed.",
    too_many_steps: "Stopped after {n} steps.",
    terminal_cannot_confirm: "That step needs your own click; only the tray app can wait for it.",
    done_in: "done in {n} steps",
    stopped: "stopped",
    open_config: "Open settings",
    open_logs: "Open logs",
    autostart: "Start with Windows",
    quit: "Quit",
    hotkey_taken: "Another program already uses this hotkey. Choose another one in the settings (hotkey) and restart Wayfinder:",
    config_problem: "There is a problem in the settings",
    open_lessons: "Open what it learned",
    open_preferences: "Open my preferences",
    settings_title: "Settings",
    forget_preferences: "Forget my preferences",
    clear_drawings: "Clear the drawings",
    remembered: "I'll keep it in mind: {what}",
    forgot: "Done: I forgot what you asked me to keep in mind.",
    listen_for: "Listen for",
    wake_failed: "The wake word is off",
    wake_waiting: "The wake word does not work yet, and is tried again until it does",
    speak_answers: "Say the answers out loud",
    speech_language: "Language (menu, listening, replies)",
    action_speed: "Speed of the steps",
    paces: ["Deliberate", "Balanced", "Fast"],
    caption: "Caption",
    caption_styles: ["Classic", "Glass"],
    caption_sizes: ["Small", "Medium", "Large", "Extra large"],
    caption_sample: "Captions will look like this. Ask me anything about this window.",
    obey: "Do what I ask (instead of showing me how)",
    wake_during_media: "Listen for my name while music plays",
    think_steps: "Think before each step (slower, surer)",
    finish_unchecked: "Finish without checking the result (faster)",
    about_to: "I'll do it",
    esc_cancels: "Esc cancels",
    app_not_found: "There is no app called “{app}” in the Start menu.",
    app_not_front: "{app} opened but did not come to the front.",
    window_not_front: "The {window} window did not come to the front.",
    private_window: "This window is private, so I did not send it to Gemini.",
    no_picture_hidden: "no picture: a private window shares its place on the screen",
    no_picture_terminal: "no picture: terminals are not captured (capture_terminals)",
    cannot_watch: "I cannot watch your keyboard and mouse, so I do nothing",
    not_seen: "I do not see that in this window",
    app_risky: "I leave opening {app} to you",
    no_overlay: "Without the drawings on screen I do nothing: start a compositor such as picom",
    bad_address: "I never write that kind of address",
    confirm_address: "This goes to {dest}, which you did not say. Click the field to allow it",
    confirm_enter: "Enter goes to {dest}, which you did not say: press it yourself if you want it",
    confirm_drag: "Click {name} to let me drag it",
    requests: "requests",
    request_one: "request",
    answered: "answered",
    answered_one: "answered",
    from_memory: "from memory",
    from_memory_one: "from memory",
    not_heard_short: "not heard",
    cancelled_short: "cancelled",
    failed_short: "failed",
    cancelled_one: "cancelled",
    failed_one: "failed",
    average: "average",
    work_omitted: "work (details omitted)",
    correction: "correction",
    learned: "Learned",
    how_clicked: "you clicked it",
    how_corrected: "after your correction",
    how_observed: "you clicked it twice",
    media_playing: "Playing: {what}",
    media_paused: "Paused",
    media_next: "Next: {what}",
    media_previous: "Previous: {what}",
    media_restart: "From the start",
    media_forward: "Forward {n} s",
    media_back: "Back {n} s",
    media_shuffle_on: "Shuffle on",
    media_shuffle_off: "Shuffle off",
    media_repeat_song: "Repeating this song",
    media_repeat_list: "Repeating the list",
    media_repeat_off: "Repeat off",
    media_volume: "Volume {n}%",
    media_app_volume: "{app}: volume {n}%",
    media_muted: "Muted",
    media_unmuted: "Sound on",
    media_now: "This is {what}",
    media_nothing: "Nothing is playing",
    media_not_open: "{app} is not open",
    media_opening: "Opening {app}…",
    date: |d| d.date(),
    seconds: |s| format!("{s:.1} s"),
};

pub static ES: Strings = Strings {
    listening: "Te escucho… (Esc cancela)",
    thinking: "Pensando",
    not_heard: "No escuché ninguna petición. Pulsa el atajo y vuelve a intentarlo.",
    blocked: "Esta ventana es privada (bloqueada): Wayfinder no la lee.",
    doing: "Haciendo",
    what_to_do: "¿Qué hago? Di la tarea después de «hazlo».",
    paused: "Pausado: tomaste el control. Llámame o pulsa el atajo para seguir o pedir otra cosa; Esc para.",
    listening_more: "Te escucho: añade algo a la tarea o di «para».",
    listening_new: "Te escucho: pide otra cosa o di «sigue».",
    added: "Entendido, sigo con: {what}",
    heard_nothing: "No oí nada; sigo.",
    stopped_by_voice: "Detenido, como dijiste.",
    pause_too_long: "Paré: estuvo pausado demasiado tiempo.",
    your_turn: "Te toca: haz clic tú para seguir; tienes un minuto. Shift: háblame. Esc: parar.",
    teach_click: "te toca: haz clic donde señalo (Esc para parar)",
    teach_key: "te toca: pulsa {key} (Esc para parar)",
    your_turn_key: "Te toca: pulsa {key} tú para seguir; tienes un minuto. Shift: háblame. Esc: parar.",
    not_confirmed: "Paré: hiciste otra cosa.",
    send_question: "{what}: «{message}». ¿Lo envío?",
    send_question_bare: "{what}. ¿Lo envío?",
    say_yes_or_no: "Te toca, ahora: di «sí» o «no».",
    not_heard_ask_again: "No te oí. ¿Lo envío? ¿Sí o no?",
    send_waits: "Aún no lo envié. Para enviarlo, di «{name}, sí», o Shift y «sí». Esc: parar.",
    send_waits_shift: "Aún no lo envié. Para enviarlo, pulsa Shift y di «sí». Esc: parar.",
    not_sent: "No lo envié.",
    not_confirmed_in_time: "Paré: esperé un minuto a que confirmaras.",
    no_controls: "Esta ventana no expone sus controles; aquí solo puedo señalar.",
    drag_risky: "Arrastrar con «{name}» podría borrar o enviar algo: ese hazlo tú.",
    stuck: "Paré: repetía el mismo paso.",
    window_closed: "La ventana se cerró.",
    too_many_steps: "Paré tras {n} pasos.",
    terminal_cannot_confirm: "Ese paso necesita tu propio clic; solo la app de la bandeja puede esperarlo.",
    done_in: "hecho en {n} pasos",
    stopped: "detenido",
    open_config: "Abrir la configuración",
    open_logs: "Abrir los registros",
    autostart: "Iniciar con Windows",
    quit: "Salir",
    hotkey_taken: "Otro programa ya usa este atajo. Elige otro en la configuración (hotkey) y reinicia Wayfinder:",
    config_problem: "Hay un problema en la configuración",
    open_lessons: "Abrir lo aprendido",
    open_preferences: "Abrir mis preferencias",
    settings_title: "Ajustes",
    forget_preferences: "Olvidar mis preferencias",
    clear_drawings: "Borrar los dibujos",
    remembered: "Lo tendré en cuenta: {what}",
    forgot: "Listo: olvidé lo que me pediste tener en cuenta.",
    listen_for: "Escuchar",
    wake_failed: "La palabra de activación está apagada",
    wake_waiting: "La palabra de activación aún no funciona; se vuelve a intentar hasta que funcione",
    speak_answers: "Decir las respuestas en voz alta",
    speech_language: "Idioma (menú, escucha, respuestas)",
    action_speed: "Velocidad de los pasos",
    paces: ["Pausada", "Equilibrada", "Rápida"],
    caption: "Texto en pantalla",
    caption_styles: ["Clásico", "Vidrio"],
    caption_sizes: ["Pequeño", "Mediano", "Grande", "Muy grande"],
    caption_sample: "Así se verá el texto en pantalla. Pregúntame lo que quieras de esta ventana.",
    obey: "Hacer lo que pido (en vez de enseñarme cómo)",
    wake_during_media: "Escuchar mi nombre mientras suena música",
    think_steps: "Pensar antes de cada paso (más lento, más seguro)",
    finish_unchecked: "Terminar sin comprobar el resultado (más rápido)",
    about_to: "Lo hago",
    esc_cancels: "Esc cancela",
    app_not_found: "No hay ninguna app llamada «{app}» en el menú Inicio.",
    app_not_front: "{app} se abrió pero no pasó al frente.",
    window_not_front: "La ventana de {window} no pasó al frente.",
    private_window: "Esta ventana es privada, así que no la envié a Gemini.",
    no_picture_hidden: "sin imagen: una ventana privada comparte su sitio en la pantalla",
    no_picture_terminal: "sin imagen: las terminales no se capturan (capture_terminals)",
    cannot_watch: "No puedo vigilar tu teclado y ratón, así que no hago nada",
    not_seen: "No veo eso en esta ventana",
    app_risky: "Abrir {app} te lo dejo a ti",
    no_overlay: "Sin los dibujos en pantalla no hago nada: arranca un compositor como picom",
    bad_address: "Ese tipo de dirección no la escribo nunca",
    confirm_address: "Esto va a {dest}, que no dijiste. Haz clic en el campo para permitirlo",
    confirm_enter: "Enter lleva a {dest}, que no dijiste: púlsalo tú si lo quieres",
    confirm_drag: "Haz clic en {name} para que lo arrastre",
    requests: "peticiones",
    request_one: "petición",
    answered: "respondidas",
    answered_one: "respondida",
    from_memory: "de memoria",
    from_memory_one: "de memoria",
    not_heard_short: "sin oír",
    cancelled_short: "canceladas",
    failed_short: "con error",
    cancelled_one: "cancelada",
    failed_one: "error",
    average: "media",
    work_omitted: "trabajo (detalle omitido)",
    correction: "corrección",
    learned: "Aprendido",
    how_clicked: "le diste clic",
    how_corrected: "tras tu corrección",
    how_observed: "le diste clic dos veces",
    media_playing: "Sonando: {what}",
    media_paused: "En pausa",
    media_next: "Siguiente: {what}",
    media_previous: "Anterior: {what}",
    media_restart: "Desde el principio",
    media_forward: "Adelanté {n} s",
    media_back: "Atrás {n} s",
    media_shuffle_on: "Aleatorio activado",
    media_shuffle_off: "Aleatorio desactivado",
    media_repeat_song: "Repitiendo esta canción",
    media_repeat_list: "Repitiendo la lista",
    media_repeat_off: "Sin repetir",
    media_volume: "Volumen {n} %",
    media_app_volume: "{app}: volumen {n} %",
    media_muted: "Silenciado",
    media_unmuted: "Sonido activado",
    media_now: "Es {what}",
    media_nothing: "No está sonando nada",
    media_not_open: "{app} no está abierto",
    media_opening: "Abriendo {app}…",
    date: |d| format!("{:02}/{:02}/{:04}", d.day, d.month, d.year),
    seconds: |s| format!("{s:.1} s").replace('.', ","),
};

pub fn for_language(lang: Language) -> &'static Strings {
    match lang {
        Language::Spanish => &ES,
        Language::English => &EN,
    }
}

/// Whether `why` is one of the reasons Wayfinder gives, word for word, for ending a task: they
/// hold nothing of the user's, so the log may (see `logged`).
pub fn is_a_reason(why: &str) -> bool {
    why == crate::act::NO_PASSWORDS
        || [&EN, &ES].iter().any(|s| {
            [
                s.stopped_by_voice,
                s.pause_too_long,
                s.not_confirmed,
                s.not_confirmed_in_time,
                s.not_sent,
                s.no_controls,
                s.stuck,
                s.window_closed,
                s.blocked,
                s.private_window,
                s.terminal_cannot_confirm,
            ]
            .contains(&why)
        })
}

/// The interface language: `setting` ("es", "en") or, when empty, Windows' display language.
/// The menu's and captions' words: the language picked in the menu, else `setting` (the
/// settings' `ui_language`) or Windows'.
pub fn interface(setting: &str) -> &'static Strings {
    for_language(crate::config::State::load().language(setting))
}

pub fn interface_language(setting: &str) -> Language {
    match setting.trim().to_lowercase().as_str() {
        "es" | "spanish" | "español" => Language::Spanish,
        "en" | "english" | "inglés" => Language::English,
        _ => {
            // The locale of the messages, as gettext picks it.
            let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
                .iter()
                .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
                .unwrap_or_default();
            if locale.starts_with("es") {
                Language::Spanish
            } else {
                Language::English
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_setting_wins_over_windows() {
        assert_eq!(interface_language("es"), Language::Spanish);
        assert_eq!(interface_language(" EN "), Language::English);
    }
}
