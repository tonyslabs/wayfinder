//! Opening an app by name, for "do it" when a task needs another app than the window in front.
//!
//! A few everyday names ("file explorer", "configuración", "calculadora"…) go straight to the
//! program. Any other name is looked up in the Start menu's list of apps (`Get-StartApps`, which
//! has desktop programs and Store apps alike, in the language of Windows) and started through
//! `shell:AppsFolder`, as a click in the Start menu would.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde::Deserialize;

use crate::platform::shell;

/// Names people use for the apps every Windows has, and what starts them.
const EVERYDAY: &[(&[&str], &str)] = &[
    (
        &[
            "file explorer",
            "explorer",
            "windows explorer",
            "file manager",
            "files",
            "explorador de archivos",
            "explorador",
            "administrador de archivos",
            "archivos",
        ],
        "explorer.exe",
    ),
    (
        &[
            "settings",
            "windows settings",
            "configuracion",
            "configuracion de windows",
            "ajustes",
        ],
        "ms-settings:",
    ),
    (&["notepad", "bloc de notas"], "notepad.exe"),
    (&["calculator", "calculadora"], "calc.exe"),
    (&["paint"], "mspaint.exe"),
    (&["control panel", "panel de control"], "control.exe"),
];

/// Settings pages that open directly, by the words that name them (plain, more specific first).
const SETTINGS_PAGES: &[(&[&str], &str)] = &[
    (
        &[
            "fondo de pantalla",
            "fondo de escritorio",
            "fondo",
            "wallpaper",
            "background",
        ],
        "ms-settings:personalization-background",
    ),
    (
        &["pantalla de bloqueo", "lock screen"],
        "ms-settings:lockscreen",
    ),
    (
        &[
            "modo oscuro",
            "modo claro",
            "dark mode",
            "light mode",
            "colores",
            "colors",
            "accent color",
        ],
        "ms-settings:colors",
    ),
    (&["temas", "tema", "themes", "theme"], "ms-settings:themes"),
    (&["barra de tareas", "taskbar"], "ms-settings:taskbar"),
    (&["luz nocturna", "night light"], "ms-settings:nightlight"),
    (&["bluetooth"], "ms-settings:bluetooth"),
    (&["vpn"], "ms-settings:network-vpn"),
    (&["proxy"], "ms-settings:network-proxy"),
    (
        &[
            "wifi", "wi fi", "redes", "red", "network", "internet", "wireless",
        ],
        "ms-settings:network-wifi",
    ),
    (
        &[
            "sonido",
            "sonidos",
            "audio",
            "volumen",
            "sound",
            "volume",
            "microfono",
            "microphone",
            "altavoces",
            "speakers",
        ],
        "ms-settings:sound",
    ),
    (
        &[
            "pantalla",
            "pantallas",
            "display",
            "resolucion",
            "resolution",
            "brillo",
            "brightness",
            "monitor",
            "monitores",
        ],
        "ms-settings:display",
    ),
    (
        &["notificaciones", "notifications"],
        "ms-settings:notifications",
    ),
    (
        &[
            "energia",
            "bateria",
            "power",
            "battery",
            "suspension",
            "sleep",
        ],
        "ms-settings:powersleep",
    ),
    (
        &["almacenamiento", "storage", "disk space"],
        "ms-settings:storagesense",
    ),
    (
        &[
            "windows update",
            "actualizaciones",
            "actualizacion",
            "updates",
            "update",
        ],
        "ms-settings:windowsupdate",
    ),
    (
        &[
            "aplicaciones predeterminadas",
            "apps predeterminadas",
            "default apps",
        ],
        "ms-settings:defaultapps",
    ),
    (
        &[
            "aplicaciones de inicio",
            "apps de inicio",
            "startup apps",
            "startup",
        ],
        "ms-settings:startupapps",
    ),
    (
        &[
            "aplicaciones instaladas",
            "aplicaciones",
            "installed apps",
            "apps",
            "programas",
        ],
        "ms-settings:appsfeatures",
    ),
    (&["mouse", "raton", "touchpad"], "ms-settings:mousetouchpad"),
    (&["teclado", "keyboard", "typing"], "ms-settings:typing"),
    (
        &["idioma", "language", "region"],
        "ms-settings:regionlanguage",
    ),
    (
        &["fecha", "hora", "zona horaria", "date", "time zone"],
        "ms-settings:dateandtime",
    ),
    (
        &[
            "impresoras",
            "impresora",
            "printers",
            "printer",
            "escaner",
            "scanner",
        ],
        "ms-settings:printers",
    ),
    (&["camara", "camera", "webcam"], "ms-settings:camera"),
    (&["privacidad", "privacy"], "ms-settings:privacy"),
    (
        &["cuentas", "cuenta", "accounts", "account"],
        "ms-settings:yourinfo",
    ),
    (&["multitarea", "multitasking"], "ms-settings:multitasking"),
    (
        &["acerca de", "about", "especificaciones"],
        "ms-settings:about",
    ),
    (
        &["juegos", "gaming", "game bar", "modo juego"],
        "ms-settings:gaming-gamebar",
    ),
    (
        &[
            "accesibilidad",
            "accessibility",
            "narrador",
            "narrator",
            "lupa",
            "magnifier",
        ],
        "ms-settings:easeofaccess",
    ),
    (
        &["personalizacion", "personalization"],
        "ms-settings:personalization",
    ),
];

/// Whether `name` is Windows' Settings app ("Settings", "configuración de Bluetooth").
pub fn is_settings(name: &str) -> bool {
    let name = plain(name);
    ["settings", "configuracion", "ajustes"]
        .iter()
        .any(|w| name.split_whitespace().any(|n| n == *w))
}

/// The Settings page that `text` names ("configuración de Bluetooth" → the Bluetooth page).
pub fn settings_page(text: &str) -> Option<&'static str> {
    let text = format!(" {} ", plain(text));
    SETTINGS_PAGES
        .iter()
        .find(|(words, _)| words.iter().any(|w| text.contains(&format!(" {w} "))))
        .map(|(_, uri)| *uri)
}

/// Whether `text` names Settings, or the page of it `settings_page` finds in it, and nothing
/// more: "configuración de Bluetooth", but not "configuración de mi correo".
pub fn is_settings_place(text: &str) -> bool {
    const AROUND: &[&str] = &[
        "de", "del", "los", "las", "of", "for", "windows", "page", "pagina",
    ];
    let page = settings_page(text);
    let page_words: Vec<&str> = SETTINGS_PAGES
        .iter()
        .filter(|(_, uri)| Some(*uri) == page)
        .flat_map(|(names, _)| names.iter())
        .flat_map(|name| name.split_whitespace())
        .collect();
    plain(text)
        .split_whitespace()
        .all(|w| is_settings(w) || AROUND.contains(&w) || page_words.contains(&w))
}

/// The names of the app `name` is one of the everyday names of ("bloc de notas" → "notepad" too),
/// or just `name`.
pub fn names_of(name: &str) -> Vec<String> {
    let wanted = plain(name);
    EVERYDAY
        .iter()
        .find(|(names, _)| names.iter().any(|n| *n == wanted))
        .map(|(names, _)| names.iter().map(|n| n.to_string()).collect())
        .unwrap_or_else(|| vec![wanted])
}

/// The Start menu's list, kept a few minutes: asking PowerShell for it takes about a second.
static START_APPS: Mutex<Option<(Instant, Vec<StartApp>)>> = Mutex::new(None);
const START_APPS_KEPT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct StartApp {
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "AppID")]
    pub id: String,
}

/// An app to start: its name in Windows, and how to start it.
#[derive(Debug, Clone, PartialEq)]
pub struct App {
    pub name: String,
    program: String,
    arguments: Option<String>,
}

/// The app called `name`, or `None` when no app has that name.
pub fn find(name: &str) -> Result<Option<App>> {
    let wanted = plain(name);
    if wanted.is_empty() {
        return Ok(None);
    }
    if let Some((_, program)) = EVERYDAY
        .iter()
        .find(|(names, _)| names.iter().any(|n| *n == wanted))
    {
        return Ok(Some(App {
            name: name.trim().to_string(),
            program: program.to_string(),
            arguments: None,
        }));
    }
    let found = match best_match(&wanted, &start_apps(false)?) {
        Some(app) => Some(app.clone()),
        // Installed in the last minutes, perhaps: the list is read again once.
        None => best_match(&wanted, &start_apps(true)?).cloned(),
    };
    Ok(found.map(|app| App {
        name: app.name,
        program: "explorer.exe".into(),
        arguments: Some(format!("shell:AppsFolder\\{}", app.id)),
    }))
}

/// Whether `process` runs the app people call `name`, for the apps every Windows has: a window
/// of "bloc de notas" is `Notepad.exe`'s, whatever language its title is in.
pub fn runs_as(name: &str, process: &str) -> bool {
    let name = plain(name);
    let program = EVERYDAY
        .iter()
        .find(|(names, _)| names.contains(&name.as_str()))
        .map(|(_, program)| *program);
    match program {
        // What starts these two is not what shows their window.
        Some("ms-settings:") => process.eq_ignore_ascii_case("SystemSettings.exe"),
        Some("calc.exe") => process.eq_ignore_ascii_case("CalculatorApp.exe"),
        Some(program) => process.eq_ignore_ascii_case(program),
        None => false,
    }
}

impl App {
    /// Windows' Settings, open on `page` (an `ms-settings:` address) or on its home.
    pub fn settings(page: Option<&str>) -> Self {
        App {
            name: "Settings".into(),
            program: page.unwrap_or("ms-settings:").into(),
            arguments: None,
        }
    }

    /// Starts it, as a click in the Start menu would.
    pub fn start(&self) -> Result<()> {
        launch(&self.program, self.arguments.as_deref())
    }
}

/// The app whose name fits `wanted` (already plain) best: the same name, then one that starts
/// with it, then one that has it, then one that has all its words; the shortest name wins a tie.
pub fn best_match<'a>(wanted: &str, apps: &'a [StartApp]) -> Option<&'a StartApp> {
    let words: Vec<&str> = wanted.split_whitespace().collect();
    apps.iter()
        .filter_map(|app| {
            let name = plain(&app.name);
            let score = if name == wanted {
                4
            } else if name.starts_with(wanted) {
                3
            } else if name.contains(wanted) {
                2
            } else if words
                .iter()
                .all(|w| name.split_whitespace().any(|n| n == *w))
            {
                1
            } else {
                return None;
            };
            Some((score, std::cmp::Reverse(name.len()), app))
        })
        .max_by_key(|(score, shorter, _)| (*score, *shorter))
        .map(|(_, _, app)| app)
}

/// Lower case, without accents, articles or the word "app": how names are compared.
pub fn plain(name: &str) -> String {
    let lower: String = name
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' => 'a',
            'é' | 'è' => 'e',
            'í' => 'i',
            'ó' => 'o',
            'ú' | 'ü' => 'u',
            c if c.is_alphanumeric() => c,
            _ => ' ',
        })
        .collect();
    lower
        .split_whitespace()
        .filter(|w| {
            !matches!(
                *w,
                "the" | "app" | "application" | "el" | "la" | "aplicacion"
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn start_apps(fresh: bool) -> Result<Vec<StartApp>> {
    let mut kept = START_APPS.lock().unwrap_or_else(|e| e.into_inner());
    if !fresh
        && let Some((at, apps)) = kept.as_ref()
        && at.elapsed() < START_APPS_KEPT
    {
        return Ok(apps.clone());
    }
    let apps = shell::installed_apps()?;
    *kept = Some((Instant::now(), apps.clone()));
    Ok(apps)
}

pub(crate) fn launch(program: &str, arguments: Option<&str>) -> Result<()> {
    shell::launch(program, arguments)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_everyday_app_is_known_by_its_program() {
        assert!(runs_as("Bloc de notas", "Notepad.exe"));
        assert!(runs_as("Settings", "SystemSettings.exe"));
        assert!(runs_as("calculadora", "CalculatorApp.exe"));
        assert!(runs_as("explorador", "explorer.exe"));
        assert!(!runs_as("Bloc de notas", "WINWORD.EXE"));
        assert!(!runs_as("Spotify", "Spotify.exe"));
    }

    fn app(name: &str) -> StartApp {
        StartApp {
            name: name.into(),
            id: format!("id of {name}"),
        }
    }

    #[test]
    fn settings_pages_are_found_by_their_words() {
        assert_eq!(
            settings_page("abre la configuración de Bluetooth"),
            Some("ms-settings:bluetooth")
        );
        assert_eq!(
            settings_page("explícame cómo cambio el fondo de pantalla"),
            Some("ms-settings:personalization-background")
        );
        assert_eq!(
            settings_page("open display settings"),
            Some("ms-settings:display")
        );
        assert_eq!(
            settings_page("pon el modo oscuro"),
            Some("ms-settings:colors")
        );
        assert_eq!(settings_page("abre la configuración"), None);
        assert!(is_settings("Configuración de Windows"));
        assert!(is_settings("Bluetooth settings"));
        assert!(!is_settings("Spotify"));
    }

    #[test]
    fn names_are_compared_plainly() {
        assert_eq!(plain("  The Calculadora App "), "calculadora");
        assert_eq!(plain("Configuración"), "configuracion");
        assert_eq!(plain("YouTube Music"), "youtube music");
    }

    #[test]
    fn the_closest_app_is_chosen() {
        let apps = [
            app("Google Chrome"),
            app("YouTube Music"),
            app("Microsoft Edge"),
            app("Spotify"),
            app("Spotify Uninstall"),
        ];
        let pick = |w: &str| best_match(&plain(w), &apps).map(|a| a.name.as_str());
        assert_eq!(pick("Spotify"), Some("Spotify"));
        assert_eq!(pick("chrome"), Some("Google Chrome"));
        assert_eq!(pick("youtube music"), Some("YouTube Music"));
        assert_eq!(pick("music youtube"), Some("YouTube Music"));
        assert_eq!(pick("edge"), Some("Microsoft Edge"));
        assert_eq!(pick("Photoshop"), None);
    }

    #[test]
    fn everyday_names_need_no_list() {
        let program = |w: &str| {
            let w = plain(w);
            EVERYDAY
                .iter()
                .find(|(names, _)| names.contains(&w.as_str()))
                .map(|(_, p)| *p)
        };
        assert_eq!(program("File Explorer"), Some("explorer.exe"));
        assert_eq!(program("el explorador de archivos"), Some("explorer.exe"));
        assert_eq!(program("Configuración"), Some("ms-settings:"));
        assert_eq!(program("Spotify"), None);
    }
}
