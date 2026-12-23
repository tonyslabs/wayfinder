//! "Teach me": find what a request needs in a window and say where it is.
//!
//! The accessibility list comes first: it is fast, and every element in it has an exact
//! rectangle. A screenshot goes to the model only when the list is too short or nothing in it
//! fits (canvas apps, games, some Electron apps).

use std::time::Instant;

use anyhow::Result;
use log::info;

use crate::brain::{self, Brain, Language, Target};
use crate::config::Config;
use crate::lessons::{Lessons, Recall};
use crate::overlay::Mark;
use crate::screen::{self, Blocked};
use crate::strings;
use crate::uia::{self, Rect, UiElement};

/// Fewer elements, shorter prompt, faster answer; 80 covers a busy window.
pub const MAX_ELEMENTS: usize = 80;
/// Below this many elements the accessibility tree is not worth asking about.
pub const MIN_ELEMENTS: usize = 3;

pub struct Found {
    pub answer: brain::Answer,
    pub mark: Option<Mark>,
    /// Where, in words, for the terminal.
    pub place: String,
    /// The element pointed at, when the answer came from the accessibility list.
    pub element: Option<UiElement>,
    /// Answered from the lessons, without asking the model.
    pub from_memory: bool,
}

/// Which way the model reads the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Sight {
    /// The accessibility list first; a screenshot when the list is too short or nothing in it
    /// fits.
    #[default]
    Auto,
    /// Only the screenshot: for measuring how well a model points at pixels.
    Screenshot,
}

/// What to find, and what may help.
pub struct Question<'a> {
    pub request: &'a str,
    pub lang: Language,
    pub sight: Sight,
    /// Extra lines for the model, such as the user's correction of the previous answer.
    pub notes: Vec<String>,
    /// What was learned before; `None` asks the model only.
    pub lessons: Option<&'a Lessons>,
    /// Elements the user said are wrong (kind, name): they are left off the list.
    pub exclude: Vec<(&'a str, &'a str)>,
    /// Why the window must not be looked at, if it comes to that.
    pub blocked: Blocked<'a>,
    /// Which other windows keep this one from being pictured; a predicate without effects.
    /// `None`: those `blocked` refuses.
    pub hidden: Option<&'a dyn Fn(&uia::ForegroundWindow) -> bool>,
}

impl<'a> Question<'a> {
    pub fn new(request: &'a str, lang: Language) -> Self {
        Self {
            request,
            lang,
            sight: Sight::Auto,
            notes: Vec::new(),
            lessons: None,
            exclude: Vec::new(),
            blocked: &|_| None,
            hidden: None,
        }
    }
}

pub fn find(
    brain: &Brain,
    config: &Config,
    q: &Question,
    mut window: uia::ForegroundWindow,
) -> Result<Found> {
    let started = Instant::now();
    let window_rect = window.rect;
    let mut snapshot = screen::read(&mut window, MAX_ELEMENTS, q.blocked)?;
    if !q.exclude.is_empty() {
        snapshot
            .elements
            .retain(|e| !q.exclude.contains(&(e.kind, e.name.as_str())));
    }
    info!(
        "{} elements read in {} ms",
        snapshot.elements.len(),
        snapshot.took_ms
    );

    let mut notes = q.notes.clone();
    if q.sight == Sight::Auto
        && let Some(lessons) = q.lessons
    {
        match lessons.recall(&window.app, q.request, &snapshot.elements) {
            Recall::Known(lesson, element) => {
                info!("answered from memory: {}", element.kind);
                let reply = if lesson.reply.is_empty() {
                    match q.lang {
                        Language::Spanish => format!("Usa «{}».", element.name),
                        Language::English => format!("Use \"{}\".", element.name),
                    }
                } else {
                    lesson.reply.clone()
                };
                let label = if lesson.label.is_empty() {
                    element.name.clone()
                } else {
                    lesson.label.clone()
                };
                return Ok(Found {
                    answer: brain::Answer {
                        target: Target::Element(element.id),
                        reply,
                        label,
                        took: started.elapsed(),
                    },
                    mark: Some(Mark::Area(element.rect)),
                    place: describe(element),
                    element: Some(element.clone()),
                    from_memory: true,
                });
            }
            Recall::Hints(hints) => {
                for l in hints {
                    notes.push(brain::as_data(&format!(
                        "Earlier, for \"{}\" in this app, the user confirmed {} \"{}\".",
                        l.request, l.kind, l.name
                    )));
                }
            }
            Recall::Nothing => {}
        }
    }

    let mut answer = None;
    if q.sight == Sight::Auto && snapshot.elements.len() >= MIN_ELEMENTS {
        let a = brain.point_with_elements(q.request, q.lang, &snapshot, &notes)?;
        info!(
            "accessibility answer in {} ms: {:?}",
            a.took.as_millis(),
            a.target
        );
        if a.target != Target::Nothing {
            answer = Some(a);
        }
    }
    let answer = match answer {
        Some(a) => a,
        None => {
            // `blocked` notes what was looked at, but only of the window pictured; the windows
            // around it are judged by it too, unless a predicate without effects is given.
            let by_blocked = |w: &uia::ForegroundWindow| (q.blocked)(w).is_some();
            let rules = screen::Pictures {
                hidden: q.hidden.unwrap_or(&by_blocked),
                terminals: config.capture_terminals,
                say: strings::for_language(q.lang),
            };
            let side = config.screenshot_max_side;
            let png = screen::read_picture(&mut window, side, q.blocked, &rules)?;
            let title = &window.title;
            let a = brain.point_with_screenshot(q.request, q.lang, title, &png, &notes)?;
            info!(
                "screenshot answer in {} ms: {:?}",
                a.took.as_millis(),
                a.target
            );
            a
        }
    };

    let (mark, place, element) = match answer.target {
        Target::Element(id) => {
            let e = snapshot.element(id).expect("checked by the brain");
            (Some(Mark::Area(e.rect)), describe(e), Some(e.clone()))
        }
        Target::Point { x, y } => {
            let (px, py) = to_screen(&window_rect, x, y);
            (
                Some(Mark::Spot { x: px, y: py }),
                format!("point ({px}, {py}) on screen"),
                None,
            )
        }
        Target::Nothing => (None, "nothing on screen".into(), None),
    };
    Ok(Found {
        answer,
        mark,
        place,
        element,
        from_memory: false,
    })
}

fn describe(e: &UiElement) -> String {
    format!(
        "element {}, {} \"{}\" at {:?}",
        e.id, e.kind, e.name, e.rect
    )
}

/// A point in thousandths of a window's screenshot, in screen pixels.
pub fn to_screen(window: &Rect, x: u32, y: u32) -> (i32, i32) {
    (
        window.left + (window.width() as i64 * x as i64 / 1000) as i32,
        window.top + (window.height() as i64 * y as i64 / 1000) as i32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousandths_map_to_the_window_on_screen() {
        let window = Rect {
            left: 100,
            top: 50,
            right: 1700,
            bottom: 1050,
        };
        assert_eq!(to_screen(&window, 0, 0), (100, 50));
        assert_eq!(to_screen(&window, 1000, 1000), (1700, 1050));
        assert_eq!(to_screen(&window, 68, 26), (208, 76));
    }
}
