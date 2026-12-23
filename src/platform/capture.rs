//! Pictures of windows and of the screen (XComposite), and the monitors (RandR).
//!
//! Pictures are only taken with a compositor: every top-level window then keeps its own, so the
//! screen is put together from those, back to front, and Wayfinder's overlay, which `desktop`
//! leaves out of the list, is in none. The server is held only while the windows are listed and
//! copied. Nothing is redirected here: a window the compositor keeps no picture of gives an
//! error.
//!
//! A new picture starts as a copy of the screen under the window, which stays wherever the app
//! has not painted. So a window that was mapped or resized less than `SETTLE` ago is painted
//! black, or gives no picture. Changes are seen from the moment this process first watches, so
//! the first picture waits that long. A window that takes longer than that to paint, or never
//! paints part of itself, is not covered.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event;
use x11rb::protocol::composite::{self, ConnectionExt as _};
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    ChangeWindowAttributesAux, ConnectionExt as _, EventMask, ImageFormat, ImageOrder, MapState,
    WindowClass,
};
use x11rb::rust_connection::RustConnection;

use super::desktop::{self, OnScreen, X};
use crate::capture::Image;
use crate::uia::Rect;

/// The largest side of a picture: the most an X screen can have.
const LARGEST: i32 = 32_767;

/// How long after a window is mapped or resized it is taken to have painted itself.
const SETTLE: Duration = Duration::from_millis(1500);
/// The longest a picture waits for the windows to settle; those still changing are left out.
const SETTLE_WAIT: Duration = Duration::from_secs(4);

/// The connection pictures are taken on, and what it saw change on screen.
struct Watch {
    x: Arc<X>,
    since: Instant,
    /// Width, height and border of each child of the root.
    sizes: HashMap<u32, (u16, u16, u16)>,
    /// When each was last mapped or resized.
    changed: HashMap<u32, Instant>,
    /// The compositor: a new one makes every window's picture anew.
    compositor: u32,
    wait: Duration,
}

impl Watch {
    fn new(display: Option<&str>) -> Result<Self> {
        let x = Arc::new(X::connect(display)?);
        x.conn
            .change_window_attributes(
                x.root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
            )?
            .check()?;
        let mut sizes = HashMap::new();
        for window in x.conn.query_tree(x.root)?.reply()?.children {
            if let Ok(g) = x.conn.get_geometry(window)?.reply() {
                sizes.insert(window, (g.width, g.height, g.border_width));
            }
        }
        let compositor = x.compositor();
        Ok(Self {
            x,
            since: Instant::now(),
            sizes,
            changed: HashMap::new(),
            compositor,
            wait: SETTLE_WAIT,
        })
    }

    /// Takes in what happened up to now. An event is dated when read, never earlier than it was.
    fn drain(&mut self) -> Result<()> {
        // The events of what happened before the reply come before it.
        self.x.conn.get_input_focus()?.reply()?;
        while let Some(event) = self.x.conn.poll_for_event()? {
            let now = Instant::now();
            match event {
                Event::MapNotify(e) => {
                    self.changed.insert(e.window, now);
                }
                Event::ReparentNotify(e) if e.parent == self.x.root => {
                    self.changed.insert(e.window, now);
                }
                Event::ConfigureNotify(e) => {
                    let size = (e.width, e.height, e.border_width);
                    if self.sizes.insert(e.window, size) != Some(size) {
                        self.changed.insert(e.window, now);
                    }
                }
                Event::CreateNotify(e) => {
                    self.sizes
                        .insert(e.window, (e.width, e.height, e.border_width));
                }
                Event::UnmapNotify(e) => {
                    self.changed.remove(&e.window);
                }
                Event::DestroyNotify(e) => {
                    self.changed.remove(&e.window);
                    self.sizes.remove(&e.window);
                }
                _ => {}
            }
        }
        let compositor = self.x.compositor();
        if compositor != self.compositor {
            self.compositor = compositor;
            self.since = Instant::now();
        }
        Ok(())
    }

    fn settled(&self, window: u32) -> bool {
        let last = self.changed.get(&window).copied().unwrap_or(self.since);
        last.max(self.since).elapsed() >= SETTLE
    }

    /// Waits for `window`, or for every window but the overlay's, to have settled.
    fn wait_for(&mut self, window: Option<u32>) -> Result<()> {
        let until = Instant::now() + self.wait;
        loop {
            self.drain()?;
            let pending = match window {
                Some(window) => !self.settled(window),
                None => {
                    self.since.elapsed() < SETTLE
                        || self
                            .changed
                            .keys()
                            .any(|&w| !self.settled(w) && !self.x.is_overlay(w, true))
                }
            };
            if !pending || Instant::now() >= until {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

static WATCH: Mutex<Option<Watch>> = Mutex::new(None);

/// Runs `take` on the watching connection, made on first use and again after it breaks.
fn watching<T>(take: impl FnOnce(&mut Watch) -> Result<T>) -> Result<T> {
    let mut kept = WATCH.lock().unwrap_or_else(|e| e.into_inner());
    if kept.as_mut().is_some_and(|w| w.drain().is_err()) {
        *kept = None;
    }
    let watch = match &mut *kept {
        Some(watch) => watch,
        none => none.insert(Watch::new(None)?),
    };
    take(watch)
}

/// What the window paints inside `visible`, even when another window covers it.
pub fn window(window: isize, visible: Rect) -> Result<Image> {
    watching(|w| window_on(w, window, visible))
}

/// A picture of the screen, with what was so as it was taken.
pub struct Shot {
    pub image: Image,
    /// The windows that were on screen, front first.
    pub windows: Vec<OnScreen>,
}

/// What the screen shows in `rect`, without Wayfinder's own overlay, and the windows it shows.
pub fn screen_listed(rect: Rect) -> Result<Shot> {
    watching(|w| screen_on(w, rect))
}

/// What is behind the overlay in `rect`, for the glass of the caption. Only to be drawn, never
/// for a model: nothing is listed or held, so it may be torn, and nothing is painted out.
pub fn backdrop(rect: Rect) -> Result<Image> {
    backdrop_on(&*desktop::server()?, rect)
}

/// The rectangles of the monitors, in any order.
pub fn monitors() -> Vec<Rect> {
    let listed = desktop::server().and_then(|x| monitors_on(&x));
    listed.unwrap_or_else(|e| {
        log::warn!("the monitors could not be listed: {e:#}");
        Vec::new()
    })
}

pub(super) fn monitors_on(x: &X) -> Result<Vec<Rect>> {
    let found: Vec<Rect> = x
        .conn
        .randr_get_monitors(x.root, true)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| {
            r.monitors
                .iter()
                .map(|m| Rect {
                    left: m.x.into(),
                    top: m.y.into(),
                    right: i32::from(m.x) + i32::from(m.width),
                    bottom: i32::from(m.y) + i32::from(m.height),
                })
                .filter(|r| !r.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if !found.is_empty() {
        return Ok(found);
    }
    // A server without RandR 1.5: the whole screen is one.
    Ok(vec![x.rect(x.root)?.context("the screen has no size")?])
}

/// The server held: no other program changes a window or draws while this lives.
struct Held<'a>(&'a X);

impl<'a> Held<'a> {
    fn new(x: &'a X) -> Result<Self> {
        x.conn.grab_server()?.check()?;
        Ok(Self(x))
    }
}

impl Held<'_> {
    fn release(self) -> Result<()> {
        self.0.conn.ungrab_server()?.check()?;
        Ok(())
    }
}

/// Also after an error: nothing may be left held.
impl Drop for Held<'_> {
    fn drop(&mut self) {
        // Should this fail, the connection is broken, and the server lets go of it by itself.
        let _ = self.0.conn.ungrab_server();
        let _ = self.0.conn.flush();
    }
}

fn blank(rect: Rect) -> Result<Image> {
    let (w, h) = (rect.width(), rect.height());
    if rect.is_empty() || w > LARGEST || h > LARGEST {
        bail!("no picture of a rectangle of {w} by {h}");
    }
    Ok(Image {
        width: w as u32,
        height: h as u32,
        rgb: vec![0; w as usize * h as usize * 3],
    })
}

/// The server's pictures are read as blue, green, red and one byte more.
fn check_format(x: &X) -> Result<()> {
    let setup = x.conn.setup();
    let wide = |depth| {
        setup
            .pixmap_formats
            .iter()
            .any(|f| f.depth == depth && f.bits_per_pixel == 32)
    };
    let screen = &setup.roots[x.screen];
    let red = screen
        .allowed_depths
        .iter()
        .flat_map(|d| &d.visuals)
        .find(|v| v.visual_id == screen.root_visual)
        .map(|v| v.red_mask);
    if setup.image_byte_order != ImageOrder::LSB_FIRST || !wide(24) || red != Some(0x00ff_0000) {
        bail!("the screen's pixel format is not one Wayfinder reads");
    }
    Ok(())
}

fn check_composite(x: &X) -> Result<()> {
    if x.conn
        .extension_information(composite::X11_EXTENSION_NAME)?
        .is_none()
    {
        bail!("the X server has no Composite extension");
    }
    x.conn.composite_query_version(0, 4)?.reply()?;
    Ok(())
}

/// A server pixmap, freed when dropped, after an error too.
pub(super) struct Pixmap<'a> {
    pub conn: &'a RustConnection,
    pub id: u32,
}

impl Drop for Pixmap<'_> {
    fn drop(&mut self) {
        let _ = self.conn.free_pixmap(self.id);
        let _ = self.conn.flush();
    }
}

/// What was copied of a window, to be laid on a picture.
struct Copy {
    part: Rect,
    /// The window's shape: only those pixels are its own.
    shape: Vec<Rect>,
    depth: u8,
    /// `None`: painted black.
    data: Option<Vec<u8>>,
}

/// Copies what of the window `frame` at `at` shows in `area`; only its shape when it is not to
/// be read.
fn copy(x: &X, frame: u32, at: Rect, area: Rect, read: bool) -> Result<Option<Copy>> {
    let part = at.within(&area);
    if part.is_empty() {
        return Ok(None);
    }
    let geometry = x.conn.get_geometry(frame)?.reply()?;
    let border = i32::from(geometry.border_width);
    let shape = x
        .conn
        .shape_get_rectangles(frame, shape::SK::BOUNDING)?
        .reply()?
        .rectangles
        .iter()
        .map(|r| {
            let left = at.left + border + i32::from(r.x);
            let top = at.top + border + i32::from(r.y);
            Rect {
                left,
                top,
                right: left + i32::from(r.width),
                bottom: top + i32::from(r.height),
            }
        })
        .collect();
    let mut copy = Copy {
        part,
        shape,
        depth: geometry.depth,
        data: None,
    };
    // A window of an unusual depth is left black.
    if !read || !matches!(copy.depth, 24 | 32) {
        return Ok(Some(copy));
    }
    let id = x.conn.generate_id()?;
    x.conn
        .composite_name_window_pixmap(frame, id)?
        .check()
        .context("the compositor keeps no picture of a window")?;
    let pixmap = Pixmap { conn: &x.conn, id };
    let got = x
        .conn
        .get_image(
            ImageFormat::Z_PIXMAP,
            pixmap.id,
            (part.left - at.left) as i16,
            (part.top - at.top) as i16,
            part.width() as u16,
            part.height() as u16,
            !0,
        )?
        .reply()?;
    if got.data.len() != part.width() as usize * part.height() as usize * 4 {
        bail!("a window was copied at another size than asked");
    }
    copy.data = Some(got.data);
    Ok(Some(copy))
}

/// Lays a copy on `canvas` (which shows `area`). What it lets through shows what was laid before.
fn lay(copy: &Copy, area: Rect, canvas: &mut Image) {
    let part = copy.part;
    for shape in &copy.shape {
        let inside = shape.within(&part);
        if inside.is_empty() {
            continue;
        }
        for py in inside.top..inside.bottom {
            for px in inside.left..inside.right {
                let to = ((py - area.top) as usize * canvas.width as usize
                    + (px - area.left) as usize)
                    * 3;
                let Some(data) = &copy.data else {
                    canvas.rgb[to..to + 3].fill(0);
                    continue;
                };
                let from = ((py - part.top) as usize * part.width() as usize
                    + (px - part.left) as usize)
                    * 4;
                let bgra = &data[from..from + 4];
                // The colours of a see-through window come already scaled by their alpha.
                let through = if copy.depth == 32 {
                    255 - u32::from(bgra[3])
                } else {
                    0
                };
                for (c, under) in canvas.rgb[to..to + 3].iter_mut().enumerate() {
                    let value = u32::from(bgra[2 - c]) + u32::from(*under) * through / 255;
                    *under = value.min(255) as u8;
                }
            }
        }
    }
}

fn check_compositor(x: &X) -> Result<()> {
    if !x.composited() {
        bail!("no picture is taken without a compositor, such as picom");
    }
    check_format(x)?;
    check_composite(x)
}

fn viewable(x: &X, window: u32) -> Result<bool> {
    let attributes = x.conn.get_window_attributes(window)?.reply()?;
    Ok(attributes.map_state == MapState::VIEWABLE)
}

fn window_on(watch: &mut Watch, window: isize, visible: Rect) -> Result<Image> {
    let window = u32::try_from(window).context("not a window")?;
    check_compositor(&watch.x)?;
    let frame = watch.x.top_of(window).context("the window is gone")?;
    watch.wait_for(Some(frame))?;
    let mut image = blank(visible)?;
    let shared = watch.x.clone();
    let x: &X = &shared;
    let held = Held::new(x)?;
    watch.drain()?;
    check_compositor(x)?;
    let held_frame = x.top_of(window).context("the window is gone")?;
    if held_frame != frame || !watch.settled(frame) {
        bail!("the window opened or changed its size a moment ago; try again");
    }
    if !viewable(x, frame)? || !viewable(x, window)? {
        bail!("the window does not show");
    }
    if x.clients_in(frame)?.len() > 1 {
        bail!("the window shares its frame with another one");
    }
    let at = x.rect(frame)?.context("the window is gone")?;
    if x.rect(window)? != Some(visible) && at != visible {
        bail!("the window moved or changed its size");
    }
    let copied = copy(x, frame, at, visible, true)?;
    held.release()?;
    if let Some(copied) = copied {
        lay(&copied, visible, &mut image);
    }
    Ok(image)
}

fn screen_on(watch: &mut Watch, rect: Rect) -> Result<Shot> {
    let mut image = blank(rect)?;
    check_compositor(&watch.x)?;
    watch.wait_for(None)?;
    let shared = watch.x.clone();
    let x: &X = &shared;
    let held = Held::new(x)?;
    watch.drain()?;
    check_compositor(x)?;
    let windows = x.on_screen()?;
    // Where no window is there is nothing to tell the model about: black, not the wallpaper,
    // since the screen itself holds the overlay.
    let mut copies = Vec::new();
    for w in windows.iter().rev() {
        let read = watch.settled(w.frame);
        copies.extend(copy(x, w.frame, w.window.rect, rect, read)?);
    }
    held.release()?;
    for copied in &copies {
        lay(copied, rect, &mut image);
    }
    Ok(Shot { image, windows })
}

fn backdrop_on(x: &X, rect: Rect) -> Result<Image> {
    let mut image = blank(rect)?;
    check_compositor(x)?;
    for top in x.conn.query_tree(x.root)?.reply()?.children {
        // A window that goes away meanwhile is left out: this is only to be looked through.
        let one = || -> Result<Option<Copy>> {
            let attributes = x.conn.get_window_attributes(top)?.reply()?;
            if attributes.map_state != MapState::VIEWABLE
                || attributes.class == WindowClass::INPUT_ONLY
                || x.is_overlay(top, attributes.override_redirect)
            {
                return Ok(None);
            }
            match x.rect(top)? {
                Some(at) => copy(x, top, at, rect, true),
                None => Ok(None),
            }
        };
        if let Ok(Some(copied)) = one() {
            lay(&copied, rect, &mut image);
        }
    }
    Ok(image)
}

#[cfg(test)]
mod tests {
    use x11rb::protocol::xproto::{
        ConfigureWindowAux, CreateGCAux, CreateWindowAux, PropMode, Rectangle,
    };
    use x11rb::wrapper::ConnectionExt as _;

    use super::super::overlay::Surface;
    use super::super::test_server::{Server, window};
    use super::*;

    const RED: u32 = 0x00ff_0000;
    const GREEN: u32 = 0x0000_ff00;

    fn rect(left: i32, top: i32, width: i32, height: i32) -> Rect {
        Rect {
            left,
            top,
            right: left + width,
            bottom: top + height,
        }
    }

    fn pixel(image: &Image, x: u32, y: u32) -> [u8; 3] {
        let i = (y * image.width + x) as usize * 3;
        image.rgb[i..i + 3].try_into().unwrap()
    }

    fn watch(server: &Server) -> Watch {
        Watch::new(Some(&server.display)).unwrap()
    }

    /// A window with no background, which the app is to paint.
    fn unpainted(x: &X, at: Rect) -> u32 {
        let id = x.conn.generate_id().unwrap();
        x.conn
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                id,
                x.root,
                at.left as i16,
                at.top as i16,
                at.width() as u16,
                at.height() as u16,
                0,
                WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &CreateWindowAux::new(),
            )
            .unwrap();
        x.conn.map_window(id).unwrap().check().unwrap();
        id
    }

    fn paint(x: &X, window: u32, colour: u32, width: u16, height: u16) {
        let gc = x.conn.generate_id().unwrap();
        x.conn
            .create_gc(gc, window, &CreateGCAux::new().foreground(colour))
            .unwrap();
        let all = Rectangle {
            x: 0,
            y: 0,
            width,
            height,
        };
        x.conn.poly_fill_rectangle(window, gc, &[all]).unwrap();
        x.conn.free_gc(gc).unwrap();
    }

    #[test]
    fn a_covered_window_is_pictured_with_its_own_content() {
        let Some(server) = Server::composited() else {
            return;
        };
        let x = server.x();
        let under = window(&x, rect(10, 10, 100, 80), RED, false);
        // A notification or a launcher over it.
        window(&x, rect(40, 30, 100, 80), GREEN, true);
        server.settle(&x);
        let mut watch = watch(&server);
        let picture = window_on(&mut watch, under as isize, rect(10, 10, 100, 80)).unwrap();
        assert_eq!((picture.width, picture.height), (100, 80));
        assert!(picture.rgb.chunks(3).all(|p| p == [255, 0, 0]));
        assert!(window_on(&mut watch, under as isize, rect(10, 10, 90, 80)).is_err());
        x.conn.unmap_window(under).unwrap();
        server.settle(&x);
        assert!(window_on(&mut watch, under as isize, rect(10, 10, 100, 80)).is_err());
    }

    #[test]
    fn a_window_that_has_just_appeared_or_grown_is_not_read() {
        let Some(server) = Server::composited() else {
            return;
        };
        let x = server.x();
        window(&x, rect(0, 0, 200, 200), RED, false);
        server.settle(&x);
        let mut watch = watch(&server);
        screen_on(&mut watch, rect(0, 0, 200, 200)).unwrap();
        let new = unpainted(&x, rect(20, 20, 100, 100));
        server.settle(&x);
        // What it has not painted is what was under it.
        let at = rect(20, 20, 100, 100);
        let mut raw = blank(at).unwrap();
        lay(&copy(&x, new, at, at, true).unwrap().unwrap(), at, &mut raw);
        assert_eq!(pixel(&raw, 50, 50), [255, 0, 0], "the leftover");
        watch.wait = Duration::ZERO;
        assert!(window_on(&mut watch, new as isize, at).is_err());
        let shot = screen_on(&mut watch, rect(0, 0, 200, 200)).unwrap();
        assert_eq!(pixel(&shot.image, 50, 50), [0, 0, 0]);
        assert_eq!(pixel(&shot.image, 150, 150), [255, 0, 0]);
        // Not covered: once settled, what the app never painted is still in its picture.
        watch.wait = SETTLE_WAIT;
        let picture = window_on(&mut watch, new as isize, at).unwrap();
        assert_eq!(pixel(&picture, 50, 50), [255, 0, 0]);
        paint(&x, new, GREEN, 100, 100);
        server.settle(&x);
        let picture = window_on(&mut watch, new as isize, at).unwrap();
        assert_eq!(pixel(&picture, 50, 50), [0, 255, 0]);
        // Grown: not read again until it settles.
        let bigger = ConfigureWindowAux::new().width(120);
        x.conn.configure_window(new, &bigger).unwrap();
        server.settle(&x);
        watch.wait = Duration::ZERO;
        assert!(window_on(&mut watch, new as isize, rect(20, 20, 120, 100)).is_err());
        // A first picture knows nothing of what came before it: it waits.
        let mut late = self::watch(&server);
        late.wait = Duration::ZERO;
        assert!(window_on(&mut late, new as isize, rect(20, 20, 120, 100)).is_err());
    }

    #[test]
    fn the_screen_is_put_together_without_the_overlay() {
        let Some(server) = Server::composited() else {
            return;
        };
        let x = server.x();
        let under = window(&x, rect(0, 0, 100, 100), RED, false);
        let popup = window(&x, rect(50, 0, 100, 50), GREEN, true);
        let mut pixmap = tiny_skia::Pixmap::new(200, 200).unwrap();
        pixmap.fill(tiny_skia::Color::from_rgba8(0, 0, 255, 255));
        let mut hidden = Surface::create_on(Some(&server.display), false).unwrap();
        hidden.present(&pixmap, 0, 0).unwrap();
        server.settle(&x);
        let mut watch = watch(&server);
        let shot = screen_on(&mut watch, rect(0, 0, 200, 200)).unwrap();
        assert_eq!(pixel(&shot.image, 10, 10), [255, 0, 0]);
        assert_eq!(pixel(&shot.image, 60, 10), [0, 255, 0], "override-redirect");
        assert_eq!(pixel(&shot.image, 180, 180), [0, 0, 0]);
        let listed: Vec<u32> = shot.windows.iter().map(|w| w.window.hwnd as u32).collect();
        assert_eq!(listed, [popup, under]);
        let glass = backdrop_on(&x, rect(0, 0, 200, 200)).unwrap();
        assert_eq!(pixel(&glass, 10, 10), [255, 0, 0]);
        assert_eq!(pixel(&glass, 60, 10), [0, 255, 0]);
        // One made to be recorded is in the picture.
        drop(hidden);
        let mut recorded = Surface::create_on(Some(&server.display), true).unwrap();
        recorded.present(&pixmap, 0, 0).unwrap();
        server.settle(&x);
        let shot = screen_on(&mut watch, rect(0, 0, 200, 200)).unwrap();
        assert_eq!(pixel(&shot.image, 10, 10), [0, 0, 255]);
    }

    #[test]
    fn a_window_in_an_unmapped_state_or_sharing_its_frame_is_not_pictured() {
        let Some(server) = Server::composited() else {
            return;
        };
        let x = server.x();
        let frame = window(&x, rect(0, 0, 200, 100), RED, false);
        let wm_state = x.conn.intern_atom(false, b"WM_STATE").unwrap();
        let wm_state = wm_state.reply().unwrap().atom;
        let child = |left: i16, title: &[u8]| {
            let id = x.conn.generate_id().unwrap();
            x.conn
                .create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    id,
                    frame,
                    left,
                    0,
                    100,
                    100,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new().background_pixel(GREEN),
                )
                .unwrap();
            x.conn
                .change_property32(PropMode::REPLACE, id, wm_state, wm_state, &[1, 0])
                .unwrap();
            x.conn
                .change_property8(
                    PropMode::REPLACE,
                    id,
                    x11rb::protocol::xproto::AtomEnum::WM_NAME,
                    x11rb::protocol::xproto::AtomEnum::STRING,
                    title,
                )
                .unwrap();
            id
        };
        let one = child(0, b"Notes");
        server.settle(&x);
        let mut watch = watch(&server);
        let at = rect(0, 0, 100, 100);
        assert!(window_on(&mut watch, one as isize, at).is_err(), "unmapped");
        x.conn.map_window(one).unwrap();
        server.settle(&x);
        window_on(&mut watch, one as isize, at).unwrap();
        assert!(x.describe(one).unwrap().is_identified());
        let two = child(100, b"Bank");
        x.conn.map_window(two).unwrap();
        server.settle(&x);
        assert!(window_on(&mut watch, one as isize, at).is_err(), "shared");
        for found in [
            x.on_screen().unwrap()[0].window.clone(),
            x.describe(one).unwrap(),
        ] {
            assert!(!found.is_identified(), "private");
            assert!(found.title.contains("Bank") && found.title.contains("Notes"));
        }
    }

    #[test]
    fn without_a_compositor_no_picture_is_taken() {
        let Some(server) = Server::plain() else {
            return;
        };
        let x = server.x();
        let under = window(&x, rect(10, 10, 100, 80), RED, false);
        server.settle(&x);
        let mut watch = watch(&server);
        assert!(window_on(&mut watch, under as isize, rect(10, 10, 100, 80)).is_err());
        assert!(screen_on(&mut watch, rect(0, 0, 200, 200)).is_err());
        assert!(backdrop_on(&x, rect(0, 0, 200, 200)).is_err());
        assert!(monitors_on(&x).unwrap()[0].width() == 800);
        assert!(Surface::create_on(Some(&server.display), false).is_err());
    }

    #[test]
    fn a_server_pixmap_is_freed_after_an_error_too() {
        let Some(server) = Server::plain() else {
            return;
        };
        let x = server.x();
        let id = x.conn.generate_id().unwrap();
        let failing = || -> Result<()> {
            x.conn.create_pixmap(24, id, x.root, 4, 4)?.check()?;
            let _pixmap = Pixmap { conn: &x.conn, id };
            bail!("something failed")
        };
        assert!(failing().is_err());
        assert!(x.conn.get_geometry(id).unwrap().reply().is_err());
    }
}
