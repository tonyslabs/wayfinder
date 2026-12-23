//! What Wayfinder draws on screen:
//!
//! - a **ring** around what it points at, pulsing for a moment so the eye finds it, with a short
//!   label next to it;
//! - a **status pill** under the window it is working on: "Listening…", "Thinking…", the answer.
//!
//! Both are windows transparent per pixel, always on top, never focused and click-through, so
//! they never get in the way of the mouse. Wayfinder's own screenshots see the screen without
//! them, so the model never reads its own ring back as part of an app.
//!
//! The windows live on their own thread; other threads send it commands through a channel.

use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::config::{CaptionSize, CaptionStyle};
use crate::platform::{self, input, overlay::Surface};
use crate::text::{Fonts, Pen, Weight};
use crate::uia::Rect;
use crate::{capture, glass};
use anyhow::{Context, Result};
use tiny_skia::{
    Color, FillRule, GradientStop, IntSize, LinearGradient, Mask, Paint, Path, PathBuilder, Pixmap,
    PixmapPaint, Point, RadialGradient, Shader, SpreadMode, Stroke, Transform,
};

const ACCENT: [u8; 4] = [255, 61, 127, 255];
const RING_SHADOW: [u8; 4] = [0, 0, 0, 110];
const RING_TINT: [u8; 4] = [255, 61, 127, 26];
const PANEL: [u8; 4] = [18, 18, 24, 236];
const PANEL_EDGE: [u8; 4] = [255, 255, 255, 34];
const TEXT: [u8; 4] = [255, 255, 255, 245];

/// How long the ring pulses after it appears, and the length of one pulse.
const PULSE_SECONDS: f32 = 1.8;
const PULSE_PERIOD: f32 = 0.6;
const FRAME: Duration = Duration::from_millis(33);
/// How often the glass behind the caption is copied and blurred again while it stays on screen:
/// often enough to follow a page that scrolls behind it, rarely enough to cost next to nothing.
const GLASS_REFRESH: Duration = Duration::from_millis(300);
/// The most drawings on screen at once (a tour, or answers kept side by side).
const MAX_MARKS: usize = 6;
/// How long kept drawings stay, unless cleared first.
const PINNED_SECONDS: f32 = 120.0;
/// How long Wayfinder's cursor stays where it arrived, unless it moves on.
const CURSOR_REST: Duration = Duration::from_millis(2500);

/// What the ring goes around.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mark {
    /// An element's rectangle, from the accessibility tree.
    Area(Rect),
    /// A point, from the model looking at a screenshot.
    Spot { x: i32, y: i32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Listening,
    Thinking,
    Answer,
    Error,
    /// "Do it" is carrying out a step.
    Acting,
    /// Waiting for the user: a risky step to do themselves, or a pause.
    Confirm,
}

impl Status {
    fn color(self, accent: [u8; 4]) -> [u8; 4] {
        match self {
            Status::Listening | Status::Error => [255, 77, 77, 255],
            Status::Thinking => [255, 176, 32, 255],
            Status::Answer => accent,
            Status::Acting => [64, 200, 170, 255],
            Status::Confirm => [255, 120, 40, 255],
        }
    }
    fn animated(self) -> bool {
        matches!(self, Status::Listening | Status::Thinking | Status::Acting)
    }
}

pub struct Options {
    /// How long the ring stays on screen.
    pub point_seconds: f32,
    /// Lets screenshots and screen recordings see the overlay: only for recording demos.
    pub visible_to_capture: bool,
    /// The color of the rings, labels and answers (the `accent` setting), instead of the default.
    pub accent: Option<[u8; 3]>,
    /// How the caption looks, as picked in the menu.
    pub caption: Caption,
}

/// How the caption under the window looks: its style and its size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Caption {
    pub style: CaptionStyle,
    pub size: CaptionSize,
}

/// A color written as `#RRGGBB` (or `RRGGBB`).
pub fn parse_color(text: &str) -> Option<[u8; 3]> {
    let hex = text.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).ok();
    Some([byte(0)?, byte(2)?, byte(4)?])
}

enum Command {
    Point {
        mark: Mark,
        label: String,
        /// Added next to the drawings already shown, numbered, instead of replacing them.
        keep: bool,
    },
    /// Takes the drawings off the screen, leaving the status pill.
    Clear,
    Glide {
        x: i32,
        y: i32,
        over: Duration,
    },
    Status {
        status: Status,
        text: String,
        anchor: Option<Rect>,
    },
    Hide,
    /// Another style or size for the caption, from the menu.
    Caption(Caption),
    QuitWhenIdle,
    Quit,
}

pub struct Overlay {
    tx: Sender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl Overlay {
    pub fn start(options: Options) -> Result<Self> {
        let (tx, rx) = channel();
        let (ready_tx, ready_rx) = channel();
        let thread =
            std::thread::Builder::new()
                .name("overlay".into())
                .spawn(move || match Ui::new(&options) {
                    Ok(mut ui) => {
                        let _ = ready_tx.send(Ok(()));
                        ui.run(&rx);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                })?;
        ready_rx
            .recv()
            .context("the overlay thread did not start")??;
        Ok(Self {
            tx,
            thread: Some(thread),
        })
    }

    /// Whether what it draws is seen: its thread lives and a compositor runs.
    pub fn visible(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
            && crate::platform::desktop::composited()
    }

    /// Draws the ring around `mark`, with `label` next to it. It replaces any drawing shown.
    pub fn point(&self, mark: Mark, label: &str) {
        self.send(Command::Point {
            mark,
            label: label.to_string(),
            keep: false,
        });
    }

    /// Adds a numbered ring around `mark`, next to the drawings already shown (up to six; the
    /// oldest goes first). They stay two minutes, or until cleared.
    pub fn mark(&self, mark: Mark, label: &str) {
        self.send(Command::Point {
            mark,
            label: label.to_string(),
            keep: true,
        });
    }

    /// Moves Wayfinder's own cursor to `(x, y)` (screen pixels) over `over`, from where it is,
    /// or from the mouse pointer when it is not shown: what a task is about to use, seen coming.
    /// It is only drawn: the real pointer does not move.
    pub fn glide(&self, x: i32, y: i32, over: Duration) {
        self.send(Command::Glide { x, y, over });
    }

    /// Takes every drawing off the screen ("clear the drawings").
    pub fn clear_marks(&self) {
        self.send(Command::Clear);
    }

    /// Shows the status pill under `anchor` (the window being worked on), or at the bottom of the
    /// screen. Listening and Thinking stay until replaced; Answer and Error hide by
    /// themselves after a time that grows with the text. Confirm stays as long as Wayfinder
    /// waits for the user, and so does the ring on what they have to click.
    pub fn status(&self, status: Status, text: &str, anchor: Option<Rect>) {
        self.send(Command::Status {
            status,
            text: text.to_string(),
            anchor,
        });
    }

    /// Takes everything off the screen.
    pub fn hide(&self) {
        self.send(Command::Hide);
    }

    /// Draws the caption in another style or size from now on.
    pub fn caption(&self, caption: Caption) {
        self.send(Command::Caption(caption));
    }

    /// A handle another thread can use to take everything off the screen (Esc, while the thread
    /// that owns the overlay is waiting for the model).
    pub fn remote(&self) -> Remote {
        Remote {
            tx: self.tx.clone(),
        }
    }

    /// Waits until nothing is left on screen, then closes the overlay.
    pub fn finish(mut self) {
        self.send(Command::QuitWhenIdle);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    fn send(&self, command: Command) {
        let _ = self.tx.send(command);
    }
}

#[derive(Clone)]
pub struct Remote {
    tx: Sender<Command>,
}

impl Remote {
    pub fn hide(&self) {
        self.send(Command::Hide);
    }

    /// See `Overlay::status`.
    pub fn status(&self, status: Status, text: &str, anchor: Option<Rect>) {
        self.send(Command::Status {
            status,
            text: text.to_string(),
            anchor,
        });
    }

    /// Draws the caption in another style or size from now on, and shows `sample` in it at the
    /// bottom of the screen for a few seconds, so the choice can be seen.
    pub fn caption(&self, caption: Caption, sample: &str) {
        self.send(Command::Caption(caption));
        self.send(Command::Status {
            status: Status::Answer,
            text: sample.to_string(),
            anchor: None,
        });
    }

    fn send(&self, command: Command) {
        let _ = self.tx.send(command);
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.send(Command::Quit);
            let _ = thread.join();
        }
    }
}

struct PointState {
    mark: Mark,
    label: String,
    since: Instant,
    until: Instant,
    settled: bool,
    /// Which of the ring layers draws it.
    layer: usize,
    /// Its number, for drawings kept side by side.
    number: Option<usize>,
}

/// The glass drawn behind the caption, with its shadow, sheen and edge: built from a copy of the
/// screen and kept between frames, since copying and blurring on every frame of the pulse would
/// cost CPU for nothing.
struct GlassSurface {
    /// Where on the screen it goes (the caption and the margin for its shadow).
    area: Rect,
    taken: Instant,
    pixmap: Pixmap,
}

struct PillState {
    status: Status,
    text: String,
    anchor: Option<Rect>,
    since: Instant,
    until: Option<Instant>,
    /// The user has something to do or to answer: the rings stay too (see `waits_for_user`).
    waits: bool,
}

struct Ui {
    fonts: Fonts,
    point_seconds: f32,
    accent: [u8; 4],
    caption: Caption,
    /// The overlay shows up in screen captures (recording a demo): the glass cannot copy the
    /// screen while the caption is on it, or it would blur itself.
    visible_to_capture: bool,
    /// The glass behind the caption, kept between frames.
    glass: Option<GlassSurface>,
    rings: Vec<Layer>,
    pill: Layer,
    points: Vec<PointState>,
    /// The number the next kept drawing gets.
    next_number: usize,
    pill_state: Option<PillState>,
    /// Where the caption is, for the rings' labels to keep clear of it.
    pill_rect: Option<Rect>,
    cursor: Layer,
    cursor_state: Option<CursorState>,
    quit_when_idle: bool,
}

/// Wayfinder's cursor on its way from `from` to `to`, both screen pixels.
struct CursorState {
    from: (f32, f32),
    to: (f32, f32),
    since: Instant,
    over: Duration,
    /// Where it was last drawn.
    at: (f32, f32),
    arrived: bool,
    until: Instant,
}

impl CursorState {
    /// Where it is now: eased in and out along the way.
    fn now(&self) -> (f32, f32) {
        let t = if self.over.is_zero() {
            1.0
        } else {
            (self.since.elapsed().as_secs_f32() / self.over.as_secs_f32()).min(1.0)
        };
        let e = ease(t);
        (
            self.from.0 + (self.to.0 - self.from.0) * e,
            self.from.1 + (self.to.1 - self.from.1) * e,
        )
    }
}

/// Smooth start and stop over `t` from 0 to 1.
fn ease(t: f32) -> f32 {
    if t < 0.5 {
        4.0 * t * t * t
    } else {
        1.0 - (-2.0 * t + 2.0).powi(3) / 2.0
    }
}

struct Layer {
    surface: Surface,
    visible: bool,
}

impl Layer {
    fn present(&mut self, pixmap: &Pixmap, left: i32, top: i32) {
        match self.surface.present(pixmap, left, top) {
            Ok(()) => self.visible = true,
            Err(e) => log::warn!("overlay: {e:#}"),
        }
    }

    /// Above the app windows that opened or came to the front since it was drawn.
    fn keep_above(&self) {
        if self.visible {
            self.surface.keep_above();
        }
    }

    fn hide(&mut self) {
        if self.visible {
            self.surface.hide();
            self.visible = false;
        }
    }
}

impl Ui {
    fn new(options: &Options) -> Result<Self> {
        let make = || -> Result<Layer> {
            Ok(Layer {
                surface: Surface::create(options.visible_to_capture)?,
                visible: false,
            })
        };
        let mut rings = Vec::with_capacity(MAX_MARKS);
        for _ in 0..MAX_MARKS {
            rings.push(make()?);
        }
        let accent = options
            .accent
            .map(|[r, g, b]| [r, g, b, 255])
            .unwrap_or(ACCENT);
        Ok(Self {
            fonts: Fonts::load(),
            point_seconds: options.point_seconds.max(1.0),
            accent,
            caption: options.caption,
            visible_to_capture: options.visible_to_capture,
            glass: None,
            rings,
            pill: make()?,
            points: Vec::new(),
            next_number: 1,
            pill_state: None,
            pill_rect: None,
            cursor: make()?,
            cursor_state: None,
            quit_when_idle: false,
        })
    }

    fn run(&mut self, rx: &Receiver<Command>) {
        // When the next frame is due, while something is on screen.
        let mut frame: Option<Instant> = None;
        loop {
            let got = match frame {
                Some(due) => rx.recv_timeout(due.saturating_duration_since(Instant::now())),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match got {
                Ok(command) => {
                    if !self.apply(command) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if frame.is_some_and(|due| Instant::now() >= due) {
                self.tick();
                frame = None;
            }
            if !self.busy() {
                frame = None;
                if self.quit_when_idle {
                    return;
                }
            } else if frame.is_none() {
                frame = Some(Instant::now() + FRAME);
            }
        }
    }

    fn apply(&mut self, command: Command) -> bool {
        let now = Instant::now();
        match command {
            Command::Point { mark, label, keep } => {
                if !keep {
                    self.clear_points();
                }
                // A free layer, or the oldest drawing's.
                let layer = match (0..MAX_MARKS).find(|l| self.points.iter().all(|p| p.layer != *l))
                {
                    Some(l) => l,
                    None => {
                        let oldest = self.points.remove(0);
                        self.rings[oldest.layer].hide();
                        oldest.layer
                    }
                };
                let (number, seconds) = if keep {
                    self.next_number += 1;
                    (Some(self.next_number - 1), PINNED_SECONDS)
                } else {
                    (None, self.point_seconds)
                };
                self.points.push(PointState {
                    mark,
                    label,
                    since: now,
                    until: now + Duration::from_secs_f32(seconds),
                    settled: false,
                    layer,
                    number,
                });
                self.draw_point(self.points.len() - 1);
            }
            Command::Clear => {
                self.clear_points();
                self.hide_cursor();
            }
            Command::Glide { x, y, over } => {
                let from = match &self.cursor_state {
                    Some(c) => c.at,
                    None => {
                        let (px, py) = input::pointer().unwrap_or((x, y));
                        (px as f32, py as f32)
                    }
                };
                self.cursor_state = Some(CursorState {
                    from,
                    to: (x as f32, y as f32),
                    since: now,
                    over,
                    at: from,
                    arrived: false,
                    until: now + over + CURSOR_REST,
                });
                self.draw_cursor();
            }
            Command::Status {
                status,
                text,
                anchor,
            } => {
                let until = time_on_screen(status, &text).map(|time| now + time);
                let waits =
                    waits_for_user(status, self.pill_state.as_ref().is_some_and(|p| p.waits));
                self.pill_state = Some(PillState {
                    status,
                    text,
                    anchor,
                    since: now,
                    until,
                    waits,
                });
                self.draw_pill();
            }
            Command::Hide => {
                self.clear_points();
                self.hide_cursor();
                self.pill_state = None;
                self.pill_rect = None;
                self.glass = None;
                self.pill.hide();
            }
            Command::Caption(caption) => {
                self.caption = caption;
                self.glass = None;
                if self.pill_state.is_some() {
                    self.draw_pill();
                }
            }
            Command::QuitWhenIdle => self.quit_when_idle = true,
            Command::Quit => return false,
        }
        true
    }

    fn hide_cursor(&mut self) {
        self.cursor_state = None;
        self.cursor.hide();
    }

    /// Draws Wayfinder's cursor where it is now: an arrow in the accent color, its tip on the spot.
    fn draw_cursor(&mut self) {
        let Some(state) = &mut self.cursor_state else {
            return;
        };
        let (x, y) = state.now();
        state.at = (x, y);
        state.arrived = state.since.elapsed() >= state.over;
        let spot = Rect {
            left: x as i32,
            top: y as i32,
            right: x as i32 + 1,
            bottom: y as i32 + 1,
        };
        let s = monitor_for(&spot).scale * 1.25;
        let size = (30.0 * s).ceil() as u32;
        let Some(mut pixmap) = Pixmap::new(size, size) else {
            return;
        };
        let pad = 3.0 * s;
        let mut pb = PathBuilder::new();
        let shape = [
            (0.0, 0.0),
            (0.0, 17.0),
            (4.5, 13.0),
            (7.5, 20.0),
            (10.5, 18.8),
            (7.5, 12.2),
            (13.0, 12.2),
        ];
        for (i, (px, py)) in shape.iter().enumerate() {
            let (px, py) = (pad + px * s, pad + py * s);
            if i == 0 {
                pb.move_to(px, py);
            } else {
                pb.line_to(px, py);
            }
        }
        pb.close();
        if let Some(path) = pb.finish() {
            stroke(&mut pixmap, &path, RING_SHADOW, 4.0 * s);
            fill(&mut pixmap, &path, self.accent);
            stroke(&mut pixmap, &path, TEXT, 1.4 * s);
        }
        let (left, top) = ((x - pad).round() as i32, (y - pad).round() as i32);
        self.cursor.present(&pixmap, left, top);
    }

    fn clear_points(&mut self) {
        for p in self.points.drain(..) {
            self.rings[p.layer].hide();
        }
        self.next_number = 1;
    }

    fn tick(&mut self) {
        let now = Instant::now();
        for layer in self.rings.iter().chain([&self.pill, &self.cursor]) {
            layer.keep_above();
        }
        if let Some(c) = &self.cursor_state {
            if now >= c.until {
                self.hide_cursor();
            } else if !c.arrived {
                self.draw_cursor();
            }
        }
        let waits = self.pill_state.as_ref().is_some_and(|p| p.waits);
        let mut i = 0;
        while i < self.points.len() {
            let point = &mut self.points[i];
            if now >= point.until && !waits {
                let gone = self.points.remove(i);
                self.rings[gone.layer].hide();
                continue;
            }
            if !point.settled {
                // Pulse frames, then one last frame at rest.
                point.settled = point.since.elapsed().as_secs_f32() >= PULSE_SECONDS;
                self.draw_point(i);
            }
            i += 1;
        }
        if self.points.is_empty() {
            self.next_number = 1;
        }
        if let Some(pill) = &self.pill_state {
            if pill.until.is_some_and(|until| now >= until) {
                self.pill_state = None;
                self.pill_rect = None;
                self.glass = None;
                self.pill.hide();
            } else if pill.status.animated()
                || (self.caption.style == CaptionStyle::Glass
                    && self
                        .glass
                        .as_ref()
                        .is_some_and(|g| glass_is_old(g.taken, now, self.glass_is_frozen())))
            {
                self.draw_pill();
            }
        }
    }

    /// While the caption is on screen and the overlay shows in captures, a new copy of the screen
    /// would hold the caption itself: the glass already made is kept.
    fn glass_is_frozen(&self) -> bool {
        self.visible_to_capture && self.pill.visible
    }

    /// Frames run only while something is on screen.
    fn busy(&self) -> bool {
        !self.points.is_empty() || self.pill_state.is_some() || self.cursor_state.is_some()
    }

    fn draw_point(&mut self, index: usize) {
        let Some(point) = self.points.get(index) else {
            return;
        };
        let accent = self.accent;
        let target = point.mark;
        let around = match target {
            Mark::Area(r) => r,
            Mark::Spot { x, y } => Rect {
                left: x - 1,
                top: y - 1,
                right: x + 1,
                bottom: y + 1,
            },
        };
        let monitor = monitor_for(&around);
        let s = monitor.scale;
        let target = match target {
            Mark::Area(r) => r,
            Mark::Spot { x, y } => {
                let r = (14.0 * s) as i32;
                Rect {
                    left: x - r,
                    top: y - r,
                    right: x + r,
                    bottom: y + r,
                }
            }
        };
        let around = ring_around(&target, (6.0 * s) as i32);
        let ring = match point.mark {
            Mark::Area(_) => within_monitor(&around, &monitor.rect, (2.0 * s) as i32),
            Mark::Spot { .. } => around,
        };
        let radius = match point.mark {
            Mark::Area(_) => 8.0 * s,
            Mark::Spot { .. } => ring.width() as f32 / 2.0,
        };

        let label_px = 16.0 * s;
        let lines = self
            .fonts
            .wrap(&point.label, Weight::Semibold, label_px, 300.0 * s, 2);
        let line_h = self.fonts.line_height(Weight::Semibold, label_px);
        let (pad_x, pad_y) = (12.0 * s, 6.0 * s);
        let text_w = lines
            .iter()
            .map(|l| self.fonts.width(l, Weight::Semibold, label_px))
            .fold(0.0, f32::max);
        let has_label = !lines.is_empty() && self.fonts.has_text();
        let label_size = (
            (text_w + 2.0 * pad_x).ceil() as i32,
            (lines.len() as f32 * line_h + 2.0 * pad_y).ceil() as i32,
        );
        let label = place_label(
            &ring,
            label_size,
            &monitor.work,
            (8.0 * s) as i32,
            self.pill_rect.as_ref(),
        );

        let grow = 16.0 * s;
        let margin = (grow + 6.0 * s).ceil() as i32;
        let mut bounds = Rect {
            left: ring.left - margin,
            top: ring.top - margin,
            right: ring.right + margin,
            bottom: ring.bottom + margin,
        };
        if has_label {
            bounds = union(&bounds, &label);
        }
        let Some(mut pixmap) = Pixmap::new(bounds.width() as u32, bounds.height() as u32) else {
            return;
        };
        let (ox, oy) = (bounds.left as f32, bounds.top as f32);
        let (rx, ry, rw, rh) = (
            ring.left as f32 - ox,
            ring.top as f32 - oy,
            ring.width() as f32,
            ring.height() as f32,
        );

        let t = point.since.elapsed().as_secs_f32();
        if t < PULSE_SECONDS {
            let phase = (t / PULSE_PERIOD).fract();
            let g = phase * grow;
            let alpha = ((1.0 - phase) * 235.0) as u8;
            if let Some(path) = rounded(rx - g, ry - g, rw + 2.0 * g, rh + 2.0 * g, radius + g) {
                stroke(
                    &mut pixmap,
                    &path,
                    [accent[0], accent[1], accent[2], alpha],
                    3.0 * s,
                );
            }
        }
        if let Some(path) = rounded(rx, ry, rw, rh, radius) {
            fill(
                &mut pixmap,
                &path,
                [accent[0], accent[1], accent[2], RING_TINT[3]],
            );
            stroke(&mut pixmap, &path, RING_SHADOW, 7.0 * s);
            stroke(&mut pixmap, &path, accent, 3.0 * s);
        }
        // Drawings kept side by side are numbered, on the ring's top-left corner.
        if let Some(n) = point.number
            && self.fonts.has_text()
        {
            let r = 11.0 * s;
            if let Some(path) = rounded(rx - r, ry - r, 2.0 * r, 2.0 * r, r) {
                fill(&mut pixmap, &path, accent);
                stroke(&mut pixmap, &path, RING_SHADOW, 1.5 * s);
            }
            let text = n.to_string();
            let px = 13.0 * s;
            let w = self.fonts.width(&text, Weight::Semibold, px);
            let ascent = self.fonts.ascent(Weight::Semibold, px);
            let pen = Pen {
                weight: Weight::Semibold,
                px,
                rgba: TEXT,
            };
            self.fonts.draw(
                &mut pixmap,
                &text,
                &pen,
                rx - w / 2.0,
                ry + ascent / 2.0 - 1.0 * s,
            );
        }

        if has_label {
            let (lx, ly) = (label.left as f32 - ox, label.top as f32 - oy);
            if let Some(path) =
                rounded(lx, ly, label.width() as f32, label.height() as f32, 7.0 * s)
            {
                fill(&mut pixmap, &path, PANEL);
                stroke(&mut pixmap, &path, accent, 1.5 * s);
            }
            let ascent = self.fonts.ascent(Weight::Semibold, label_px);
            for (i, line) in lines.iter().enumerate() {
                let baseline = ly + pad_y + ascent + i as f32 * line_h;
                let pen = Pen {
                    weight: Weight::Semibold,
                    px: label_px,
                    rgba: TEXT,
                };
                self.fonts
                    .draw(&mut pixmap, line, &pen, lx + pad_x, baseline);
            }
        }
        let layer = point.layer;
        self.rings[layer].present(&pixmap, bounds.left, bounds.top);
    }

    fn draw_pill(&mut self) {
        let Some(pill) = &self.pill_state else { return };
        let (status, since, anchor) = (pill.status, pill.since, pill.anchor);
        let monitor = monitor_for(&anchor.unwrap_or(Rect {
            left: 0,
            top: 0,
            right: 1,
            bottom: 1,
        }));
        let s = monitor.scale * self.caption.size.scale();
        let max_w = (560.0 * s).min(monitor.work.width() as f32 * 0.9);
        let layout = PillLayout::new(&self.fonts, &pill.text, s, max_w, self.caption.style);
        let place = place_pill(
            layout.size,
            anchor.as_ref(),
            &monitor.work,
            (10.0 * monitor.scale) as i32,
        );
        let mut color = status.color(self.accent);
        if status.animated() {
            let t = since.elapsed().as_secs_f32();
            let wave = 0.5 + 0.5 * (t * std::f32::consts::TAU / 1.1).sin();
            color[3] = (255.0 * (0.35 + 0.65 * wave)) as u8;
        }
        let (mut pixmap, margin) = match self.caption.style {
            CaptionStyle::Classic => match classic_surface(&layout, s) {
                Some(p) => (p, 0),
                None => return,
            },
            CaptionStyle::Glass => {
                let margin = glass_margin(s);
                let area = Rect {
                    left: place.left - margin,
                    top: place.top - margin,
                    right: place.right + margin,
                    bottom: place.bottom + margin,
                };
                let frozen = self.glass_is_frozen();
                let fresh = self.glass.as_ref().is_some_and(|g| {
                    g.area == area && !glass_is_old(g.taken, Instant::now(), frozen)
                });
                if !fresh {
                    let behind = (!frozen)
                        .then(|| screen_backdrop(area, monitor.rect, margin, s))
                        .flatten();
                    let Some(pixmap) = glass_surface(&layout, margin, s, behind.as_ref()) else {
                        return;
                    };
                    self.glass = Some(GlassSurface {
                        area,
                        taken: Instant::now(),
                        pixmap,
                    });
                }
                match &self.glass {
                    Some(g) => (g.pixmap.clone(), margin),
                    None => return,
                }
            }
        };
        draw_pill_content(
            &self.fonts,
            &mut pixmap,
            &layout,
            color,
            self.caption.style,
            margin as f32,
            s,
        );
        self.pill
            .present(&pixmap, place.left - margin, place.top - margin);
        // It appeared or moved: the labels make way.
        if self.pill_rect != Some(place) {
            self.pill_rect = Some(place);
            for i in 0..self.points.len() {
                self.draw_point(i);
            }
        }
    }
}

/// The caption's text laid out at a scale: where everything goes, for both styles.
struct PillLayout {
    lines: Vec<String>,
    px: f32,
    line_h: f32,
    ascent: f32,
    pad_x: f32,
    pad_y: f32,
    dot: f32,
    gap: f32,
    /// The caption's own size, without the room for the glass's shadow.
    size: (i32, i32),
    radius: f32,
}

impl PillLayout {
    fn new(fonts: &Fonts, text: &str, s: f32, max_w: f32, style: CaptionStyle) -> Self {
        let px = 15.0 * s;
        let line_h = fonts.line_height(Weight::Regular, px);
        let lines = fonts.wrap(text, Weight::Regular, px, max_w, 8);
        let text_w = lines
            .iter()
            .map(|l| fonts.width(l, Weight::Regular, px))
            .fold(0.0, f32::max);
        let (pad_x, pad_y) = match style {
            CaptionStyle::Classic => (16.0 * s, 10.0 * s),
            CaptionStyle::Glass => (18.0 * s, 12.0 * s),
        };
        let (dot, gap) = (10.0 * s, 10.0 * s);
        let text_h = (lines.len().max(1) as f32 * line_h).max(dot);
        let size = (
            (pad_x + dot + gap + text_w + pad_x).ceil() as i32,
            (text_h + 2.0 * pad_y).ceil() as i32,
        );
        let round = match style {
            CaptionStyle::Classic => 20.0 * s,
            CaptionStyle::Glass => 16.0 * s,
        };
        Self {
            ascent: fonts.ascent(Weight::Regular, px),
            lines,
            px,
            line_h,
            pad_x,
            pad_y,
            dot,
            gap,
            size,
            radius: (size.1 as f32 / 2.0).min(round),
        }
    }
}

/// The classic caption: a solid dark pill with a faint edge.
fn classic_surface(layout: &PillLayout, s: f32) -> Option<Pixmap> {
    let mut pixmap = Pixmap::new(layout.size.0 as u32, layout.size.1 as u32)?;
    let (w, h) = (layout.size.0 as f32, layout.size.1 as f32);
    if let Some(path) = rounded(0.5, 0.5, w - 1.0, h - 1.0, layout.radius) {
        fill(&mut pixmap, &path, PANEL);
        stroke(&mut pixmap, &path, PANEL_EDGE, 1.0 * s);
    }
    Some(pixmap)
}

/// Whether the screen behind the glass is to be copied again: it may have moved since.
fn glass_is_old(taken: Instant, now: Instant, frozen: bool) -> bool {
    !frozen && now.duration_since(taken) >= GLASS_REFRESH
}

/// The room around the glass caption for its shadow (and for the blur to have pixels to take
/// from at the edges).
fn glass_margin(s: f32) -> i32 {
    (22.0 * s).ceil() as i32
}

/// What the glass shows: the screen behind the caption, blurred, and how bright its brightest
/// point is under the caption.
struct Backdrop {
    pixmap: Pixmap,
    brightest: f32,
}

/// Copies the screen in `area` and blurs it. The part of `area` off the monitor (`bounds`)
/// repeats the monitor's edge.
fn screen_backdrop(area: Rect, bounds: Rect, margin: i32, s: f32) -> Option<Backdrop> {
    let inside = Rect {
        left: area.left.max(bounds.left),
        top: area.top.max(bounds.top),
        right: area.right.min(bounds.right),
        bottom: area.bottom.min(bounds.bottom),
    };
    if inside.is_empty() {
        return None;
    }
    let image = match capture::backdrop(inside) {
        Ok(image) => image,
        Err(e) => {
            log::debug!("the glass has nothing behind it: {e:#}");
            return None;
        }
    };
    let (w, h) = (area.width() as usize, area.height() as usize);
    let mut rgba = vec![255u8; w * h * 4];
    for y in 0..h {
        let sy = (area.top + y as i32).clamp(inside.top, inside.bottom - 1) - inside.top;
        for x in 0..w {
            let sx = (area.left + x as i32).clamp(inside.left, inside.right - 1) - inside.left;
            let from = (sy as usize * image.width as usize + sx as usize) * 3;
            let to = (y * w + x) * 4;
            rgba[to..to + 3].copy_from_slice(&image.rgb[from..from + 3]);
        }
    }
    frost(rgba, w, h, margin as usize, s)
}

/// Blurs opaque RGBA pixels into the glass's backdrop.
fn frost(mut rgba: Vec<u8>, w: usize, h: usize, margin: usize, s: f32) -> Option<Backdrop> {
    let radius = (12.0 * s).round().max(2.0) as usize;
    glass::blur(&mut rgba, w, h, radius, 3);
    glass::vivid(&mut rgba);
    let mut brightest = 0.0f32;
    for y in margin.min(h)..h.saturating_sub(margin) {
        for x in margin.min(w)..w.saturating_sub(margin) {
            let i = (y * w + x) * 4;
            brightest = brightest.max(glass::luminance([rgba[i], rgba[i + 1], rgba[i + 2]]));
        }
    }
    let pixmap = Pixmap::from_vec(rgba, IntSize::from_wh(w as u32, h as u32)?)?;
    Some(Backdrop { pixmap, brightest })
}

/// The glass caption without its text: a soft shadow, the blurred backdrop inside the caption's
/// shape, a tint dark enough for white text, a sheen at the top and a light edge. Without a
/// backdrop (the screen could not be copied) the tint alone, a little stronger.
fn glass_surface(
    layout: &PillLayout,
    margin: i32,
    s: f32,
    backdrop: Option<&Backdrop>,
) -> Option<Pixmap> {
    let (w, h) = (layout.size.0 as f32, layout.size.1 as f32);
    let m = margin as f32;
    let full = (
        (layout.size.0 + 2 * margin) as u32,
        (layout.size.1 + 2 * margin) as u32,
    );
    let mut pixmap = Pixmap::new(full.0, full.1)?;
    // The shadow: a little lower than the caption, blurred, so it lifts off the window.
    if let Some(path) = rounded(m, m + 4.0 * s, w, h, layout.radius) {
        let mut shadow = Pixmap::new(full.0, full.1)?;
        fill(&mut shadow, &path, [0, 0, 0, 110]);
        let radius = (7.0 * s).round().max(1.0) as usize;
        glass::blur(
            shadow.data_mut(),
            full.0 as usize,
            full.1 as usize,
            radius,
            3,
        );
        pixmap.draw_pixmap(
            0,
            0,
            shadow.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            None,
        );
    }
    let panel = rounded(m + 0.5, m + 0.5, w - 1.0, h - 1.0, layout.radius)?;
    let mut mask = Mask::new(full.0, full.1)?;
    mask.fill_path(&panel, FillRule::Winding, true, Transform::identity());
    let tint = match backdrop {
        Some(b) => {
            pixmap.draw_pixmap(
                0,
                0,
                b.pixmap.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                Some(&mask),
            );
            glass::tint_alpha(b.brightest)
        }
        None => 0.82,
    };
    let [r, g, b] = glass::TINT;
    fill(&mut pixmap, &panel, [r, g, b, (tint * 255.0).round() as u8]);
    let white = |alpha: f32| Color::from_rgba(1.0, 1.0, 1.0, alpha).unwrap_or(Color::WHITE);
    // The sheen: light on the top half, as on a pane of glass lit from above.
    if let Some(shader) = LinearGradient::new(
        Point::from_xy(0.0, m),
        Point::from_xy(0.0, m + h * 0.6),
        vec![
            GradientStop::new(0.0, white(0.13)),
            GradientStop::new(1.0, white(0.0)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        fill_with(&mut pixmap, &panel, shader);
    }
    // The edge: brighter at the top, where the light catches it.
    if let Some(shader) = LinearGradient::new(
        Point::from_xy(0.0, m),
        Point::from_xy(0.0, m + h),
        vec![
            GradientStop::new(0.0, white(0.42)),
            GradientStop::new(1.0, white(0.1)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    ) {
        let paint = Paint {
            shader,
            anti_alias: true,
            ..Default::default()
        };
        let stroke = Stroke {
            width: (1.0 * s).max(1.0),
            ..Default::default()
        };
        pixmap.stroke_path(&panel, &paint, &stroke, Transform::identity(), None);
    }
    Some(pixmap)
}

/// The status dot and the text, `offset` pixels in from the pixmap's corner. On glass the dot
/// glows and the text has a faint shadow, to read on any backdrop.
fn draw_pill_content(
    fonts: &Fonts,
    pixmap: &mut Pixmap,
    layout: &PillLayout,
    color: [u8; 4],
    style: CaptionStyle,
    offset: f32,
    s: f32,
) {
    let dot_cx = offset + layout.pad_x + layout.dot / 2.0;
    let dot_cy = offset + layout.pad_y + layout.line_h / 2.0;
    if style == CaptionStyle::Glass {
        let glow = layout.dot * 1.8;
        let tone = |alpha: f32| {
            Color::from_rgba8(
                color[0],
                color[1],
                color[2],
                (alpha * color[3] as f32) as u8,
            )
        };
        if let (Some(shader), Some(path)) = (
            RadialGradient::new(
                Point::from_xy(dot_cx, dot_cy),
                0.0,
                Point::from_xy(dot_cx, dot_cy),
                glow,
                vec![
                    GradientStop::new(0.0, tone(0.55)),
                    GradientStop::new(1.0, tone(0.0)),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ),
            PathBuilder::from_circle(dot_cx, dot_cy, glow),
        ) {
            fill_with(pixmap, &path, shader);
        }
    }
    if let Some(path) = PathBuilder::from_circle(dot_cx, dot_cy, layout.dot / 2.0) {
        fill(pixmap, &path, color);
    }
    let x = offset + layout.pad_x + layout.dot + layout.gap;
    for (i, line) in layout.lines.iter().enumerate() {
        let baseline = offset + layout.pad_y + layout.ascent + i as f32 * layout.line_h;
        if style == CaptionStyle::Glass {
            let shadow = Pen {
                weight: Weight::Regular,
                px: layout.px,
                rgba: [0, 0, 0, 110],
            };
            fonts.draw(pixmap, line, &shadow, x, baseline + 1.0 * s);
        }
        let pen = Pen {
            weight: Weight::Regular,
            px: layout.px,
            rgba: TEXT,
        };
        fonts.draw(pixmap, line, &pen, x, baseline);
    }
}

/// The caption drawn over `background`, a picture standing in for the screen, centred a little
/// above its bottom: to see a style and size without the overlay, and for pictures of it.
pub fn render_caption(
    caption: Caption,
    status: Status,
    text: &str,
    accent: Option<[u8; 3]>,
    mut background: Pixmap,
    scale: f32,
) -> Option<Pixmap> {
    let fonts = Fonts::load();
    let s = scale * caption.size.scale();
    let max_w = (560.0 * s).min(background.width() as f32 * 0.9);
    let layout = PillLayout::new(&fonts, text, s, max_w, caption.style);
    let (bw, bh) = (background.width() as i32, background.height() as i32);
    let left = (bw - layout.size.0) / 2;
    let top = bh - layout.size.1 - (bh as f32 * 0.12) as i32;
    let color = status.color(accent.map(|[r, g, b]| [r, g, b, 255]).unwrap_or(ACCENT));
    let (mut pixmap, margin) = match caption.style {
        CaptionStyle::Classic => (classic_surface(&layout, s)?, 0),
        CaptionStyle::Glass => {
            let margin = glass_margin(s);
            let (w, h) = (
                (layout.size.0 + 2 * margin) as usize,
                (layout.size.1 + 2 * margin) as usize,
            );
            let mut rgba = vec![255u8; w * h * 4];
            let data = background.data();
            for y in 0..h {
                let sy = (top - margin + y as i32).clamp(0, bh - 1) as usize;
                for x in 0..w {
                    let sx = (left - margin + x as i32).clamp(0, bw - 1) as usize;
                    let from = (sy * bw as usize + sx) * 4;
                    let to = (y * w + x) * 4;
                    rgba[to..to + 3].copy_from_slice(&data[from..from + 3]);
                }
            }
            let behind = frost(rgba, w, h, margin as usize, s);
            (glass_surface(&layout, margin, s, behind.as_ref())?, margin)
        }
    };
    draw_pill_content(
        &fonts,
        &mut pixmap,
        &layout,
        color,
        caption.style,
        margin as f32,
        s,
    );
    background.draw_pixmap(
        left - margin,
        top - margin,
        pixmap.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    Some(background)
}

/// The longest a caption that waits for the user stays: longer than any wait, which ends by
/// replacing it. Only a caption that nobody replaced is taken down by this.
const WAITING_LIMIT: Duration = Duration::from_secs(120);

/// How long a caption stays on screen by itself. `None`: until it is replaced.
fn time_on_screen(status: Status, text: &str) -> Option<Duration> {
    match status {
        Status::Confirm => Some(WAITING_LIMIT),
        s if s.animated() => None,
        _ => Some(reading_time(text)),
    }
}

/// Whether Wayfinder waits for the user while this caption shows: for a click, a key or the end
/// of a pause, or for the answer to what the caption before asked (`waited`), which it listens
/// for. The ring stays meanwhile, however long `point_seconds` is.
fn waits_for_user(status: Status, waited: bool) -> bool {
    status == Status::Confirm || (status == Status::Listening && waited)
}

/// How long an answer stays on screen: enough to read it.
fn reading_time(text: &str) -> Duration {
    Duration::from_secs_f32((2.5 + text.chars().count() as f32 * 0.06).clamp(4.0, 15.0))
}

struct Monitor {
    /// The whole monitor.
    rect: Rect,
    /// The monitor minus the taskbar.
    work: Rect,
    scale: f32,
}

/// The work area (the screen minus the taskbar) and the scale of the monitor showing `rect`.
fn monitor_for(rect: &Rect) -> Monitor {
    let (rect, work, scale) = platform::overlay::monitor_for(rect);
    Monitor { rect, work, scale }
}

/// A ring's place: `pad` pixels out from what it goes around.
fn ring_around(target: &Rect, pad: i32) -> Rect {
    Rect {
        left: target.left - pad,
        top: target.top - pad,
        right: target.right + pad,
        bottom: target.bottom + pad,
    }
}

/// The part of a ring that fits its monitor, `edge` pixels in so that its line shows. A control
/// may be far larger than the screen (a table reports the height of all its rows), and the
/// ring's picture is as large as the ring.
fn within_monitor(ring: &Rect, monitor: &Rect, edge: i32) -> Rect {
    // Not `clamp`, which panics on a monitor Windows says nothing of (an empty rectangle).
    let x = |v: i32| v.max(monitor.left + edge).min(monitor.right - edge);
    let y = |v: i32| v.max(monitor.top + edge).min(monitor.bottom - edge);
    Rect {
        left: x(ring.left),
        top: y(ring.top),
        right: x(ring.right),
        bottom: y(ring.bottom),
    }
}

fn union(a: &Rect, b: &Rect) -> Rect {
    Rect {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

/// The label goes under the ring, aligned to its left edge; above it when there is no room
/// below; inside its top edge when there is room for neither. It keeps clear of `avoid` (the
/// caption), going past it if need be, and always stays on the monitor.
pub fn place_label(
    ring: &Rect,
    (w, h): (i32, i32),
    work: &Rect,
    gap: i32,
    avoid: Option<&Rect>,
) -> Rect {
    let edge = 4;
    let x = ring.left.min(work.right - w - edge).max(work.left + edge);
    let at = |y: i32| Rect {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    };
    let fits = |y: i32| y >= work.top + edge && y + h <= work.bottom - edge;
    let inside = (ring.top + gap).clamp(
        work.top + edge,
        (work.bottom - h - edge).max(work.top + edge),
    );
    let mut places = vec![ring.bottom + gap, ring.top - gap - h];
    places.retain(|&y| fits(y));
    places.push(inside);
    if let Some(a) = avoid {
        places.extend(
            [a.top - gap - h, a.bottom + gap]
                .into_iter()
                .filter(|&y| fits(y)),
        );
    }
    let clear = |y: i32| avoid.is_none_or(|a| !at(y).intersects(a));
    at(places
        .iter()
        .copied()
        .find(|&y| clear(y))
        .unwrap_or(places[0]))
}

/// The pill goes centred under the window it is about; inside the window's bottom edge when the
/// window reaches the bottom of the screen; at the bottom of the screen when there is no window.
pub fn place_pill((w, h): (i32, i32), anchor: Option<&Rect>, work: &Rect, gap: i32) -> Rect {
    let edge = 4;
    let (cx, y) = match anchor {
        Some(a) if !a.is_empty() => {
            let below = a.bottom + gap;
            let y = if below + h <= work.bottom - edge {
                below
            } else {
                a.bottom - gap - h
            };
            ((a.left + a.right) / 2, y)
        }
        _ => ((work.left + work.right) / 2, work.bottom - h - 3 * gap),
    };
    let x = (cx - w / 2)
        .min(work.right - w - edge)
        .max(work.left + edge);
    let y = y.min(work.bottom - h - edge).max(work.top + edge);
    Rect {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

fn rounded(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let k = 0.552_284_8 * r; // control-point distance for a quarter circle
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

fn paint(rgba: [u8; 4]) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]);
    paint.anti_alias = true;
    paint
}

fn fill(pixmap: &mut Pixmap, path: &Path, rgba: [u8; 4]) {
    pixmap.fill_path(
        path,
        &paint(rgba),
        FillRule::Winding,
        Transform::identity(),
        None,
    );
}

fn fill_with(pixmap: &mut Pixmap, path: &Path, shader: Shader<'static>) {
    let paint = Paint {
        shader,
        anti_alias: true,
        ..Default::default()
    };
    pixmap.fill_path(path, &paint, FillRule::Winding, Transform::identity(), None);
}

fn stroke(pixmap: &mut Pixmap, path: &Path, rgba: [u8; 4], width: f32) {
    let stroke = Stroke {
        width,
        ..Default::default()
    };
    pixmap.stroke_path(path, &paint(rgba), &stroke, Transform::identity(), None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cursor_eases_from_start_to_end() {
        assert_eq!(ease(0.0), 0.0);
        assert_eq!(ease(1.0), 1.0);
        assert!((ease(0.5) - 0.5).abs() < 1e-6);
        assert!(ease(0.1) < 0.1 && ease(0.9) > 0.9, "slow at both ends");
        let c = CursorState {
            from: (0.0, 0.0),
            to: (100.0, 50.0),
            since: Instant::now(),
            over: Duration::ZERO,
            at: (0.0, 0.0),
            arrived: false,
            until: Instant::now(),
        };
        assert_eq!(c.now(), (100.0, 50.0), "no time: it jumps");
    }

    #[test]
    fn a_ring_is_never_larger_than_its_monitor() {
        let monitor = Rect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let ring = |left, top, right, bottom| {
            let target = Rect {
                left,
                top,
                right,
                bottom,
            };
            within_monitor(&ring_around(&target, 6), &monitor, 2)
        };
        // A table that reports all its rows, scrolled half way: the part on screen.
        let table = ring(-1800, -15_000, -200, 15_000);
        assert_eq!((table.left, table.right), (-1806, -194));
        assert_eq!((table.top, table.bottom), (2, 1078));
        // What fits is ringed as it is.
        let button = ring(-1000, 500, -900, 530);
        assert_eq!((button.left, button.top), (-1006, 494));
        assert_eq!((button.right, button.bottom), (-894, 536));
        // Scrolled out below: nothing larger than the monitor either.
        let below = ring(-1000, 20_000, -900, 20_030);
        assert_eq!((below.top, below.bottom), (1078, 1078));
        // A monitor that went away as it was drawn.
        let nowhere = within_monitor(&button, &Rect::default(), 2);
        assert_eq!((nowhere.width(), nowhere.height()), (0, 0));
    }

    #[test]
    fn the_glass_is_copied_again_while_it_stays() {
        let taken = Instant::now();
        assert!(!glass_is_old(taken, taken, false));
        assert!(!glass_is_old(taken, taken + GLASS_REFRESH / 2, false));
        assert!(glass_is_old(taken, taken + GLASS_REFRESH, false));
        // A copy would hold the caption itself.
        assert!(!glass_is_old(taken, taken + GLASS_REFRESH * 10, true));
    }

    #[test]
    fn colors_are_read_as_hex() {
        assert_eq!(parse_color("#FF3D7F"), Some([255, 61, 127]));
        assert_eq!(parse_color("40c8aa"), Some([64, 200, 170]));
        assert_eq!(parse_color(""), None);
        assert_eq!(parse_color("#12345"), None);
        assert_eq!(parse_color("#GG0000"), None);
    }

    const WORK: Rect = Rect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };

    #[test]
    fn the_label_goes_under_the_ring_or_above_it_near_the_bottom() {
        let ring = Rect {
            left: 100,
            top: 100,
            right: 200,
            bottom: 140,
        };
        assert_eq!(
            place_label(&ring, (120, 30), &WORK, 8, None),
            Rect {
                left: 100,
                top: 148,
                right: 220,
                bottom: 178
            }
        );
        let low = Rect {
            left: 100,
            top: 990,
            right: 200,
            bottom: 1030,
        };
        assert_eq!(place_label(&low, (120, 30), &WORK, 8, None).bottom, 982);
    }

    #[test]
    fn the_label_stays_on_the_monitor_at_the_right_edge() {
        let ring = Rect {
            left: 1880,
            top: 100,
            right: 1915,
            bottom: 130,
        };
        let label = place_label(&ring, (200, 30), &WORK, 8, None);
        assert_eq!(label.right, 1916);
    }

    #[test]
    fn the_label_and_the_caption_do_not_overlap() {
        let window = Rect {
            left: 360,
            top: 200,
            right: 920,
            bottom: 520,
        };
        // A button near the window's bottom edge: the caption goes where its label would.
        let ring = Rect {
            left: 690,
            top: 456,
            right: 800,
            bottom: 502,
        };
        let pill = place_pill((240, 40), Some(&window), &WORK, 10);
        let usual = place_label(&ring, (150, 30), &WORK, 8, None);
        assert!(usual.intersects(&pill), "the case that overlapped");
        let label = place_label(&ring, (150, 30), &WORK, 8, Some(&pill));
        assert!(!label.intersects(&pill));
        assert_eq!(label.bottom, ring.top - 8);
        // No room above the ring: past the caption.
        let high = Rect {
            left: 0,
            top: 0,
            right: 100,
            bottom: 30,
        };
        let under = Rect {
            left: 0,
            top: 35,
            right: 300,
            bottom: 75,
        };
        let label = place_label(&high, (80, 30), &WORK, 8, Some(&under));
        assert!(!label.intersects(&under));
    }

    #[test]
    fn the_pill_goes_under_the_window_or_inside_it_at_the_bottom() {
        let window = Rect {
            left: 200,
            top: 100,
            right: 800,
            bottom: 700,
        };
        let pill = place_pill((300, 40), Some(&window), &WORK, 10);
        assert_eq!(
            pill,
            Rect {
                left: 350,
                top: 710,
                right: 650,
                bottom: 750
            }
        );
        let tall = Rect {
            left: 200,
            top: 0,
            right: 800,
            bottom: 1040,
        };
        assert_eq!(place_pill((300, 40), Some(&tall), &WORK, 10).bottom, 1030);
        let none = place_pill((300, 40), None, &WORK, 10);
        assert_eq!((none.left, none.bottom), (810, 1010));
    }

    #[test]
    fn what_waits_for_the_user_stays_as_long_as_the_wait() {
        let shown = time_on_screen(Status::Confirm, "Ok").unwrap();
        assert!(shown > crate::agent::CONFIRM_LIMIT);
        assert!(shown > crate::agent::PAUSE_LIMIT);
        assert_eq!(time_on_screen(Status::Thinking, "Ok"), None);
        assert_eq!(
            time_on_screen(Status::Answer, "Ok"),
            Some(reading_time("Ok"))
        );
        // The ring stays while the user has something to click, or to answer about it…
        assert!(waits_for_user(Status::Confirm, false));
        assert!(waits_for_user(Status::Listening, true));
        // …but not for a new request, nor once Wayfinder goes on.
        assert!(!waits_for_user(Status::Listening, false));
        assert!(!waits_for_user(Status::Acting, true));
        assert!(!waits_for_user(Status::Answer, true));
    }

    #[test]
    fn answers_stay_long_enough_to_read() {
        assert_eq!(reading_time("Ok"), Duration::from_secs(4));
        assert_eq!(reading_time(&"x".repeat(1000)), Duration::from_secs(15));
    }
}
