//! Click-through, always-on-top windows with transparency per pixel (X11 ARGB and XShape).
//!
//! They are override-redirect, so no window manager places or focuses them, and their input
//! shape is empty, so the mouse goes through. Those not meant for recording carry
//! `_WAYFINDER_OVERLAY`, which keeps them out of every picture (see `desktop` and `capture`).
//! They need a compositor: without one they would be black boxes.

use anyhow::{Context, Result, bail};
use tiny_skia::Pixmap;
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::shape::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    AtomEnum, ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _, CreateGCAux,
    CreateWindowAux, ImageFormat, MapState, PropMode, StackMode, VisualClass, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

use super::capture::{Pixmap as Picture, monitors_on};
use super::desktop::{self, X};
use crate::uia::Rect;

/// One of the overlay's windows, destroyed when dropped (with its connection).
pub struct Surface {
    x: X,
    window: u32,
}

impl std::fmt::Debug for Surface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Surface({:#x})", self.window)
    }
}

impl Surface {
    /// A hidden window; `visible_to_capture` lets screenshots see it.
    pub fn create(visible_to_capture: bool) -> Result<Self> {
        Self::create_on(None, visible_to_capture)
    }

    pub(super) fn create_on(display: Option<&str>, visible_to_capture: bool) -> Result<Self> {
        let x = X::connect(display)?;
        if !x.composited() {
            bail!("drawing on the screen needs a compositor, such as picom");
        }
        if x.conn
            .extension_information(shape::X11_EXTENSION_NAME)?
            .is_none()
        {
            bail!("the X server has no Shape extension, so clicks would not go through");
        }
        let visual = x.conn.setup().roots[x.screen]
            .allowed_depths
            .iter()
            .filter(|d| d.depth == 32)
            .flat_map(|d| &d.visuals)
            .find(|v| v.class == VisualClass::TRUE_COLOR && v.red_mask == 0x00ff_0000)
            .context("the screen has no see-through windows")?
            .visual_id;
        let colormap = x.conn.generate_id()?;
        x.conn
            .create_colormap(ColormapAlloc::NONE, colormap, x.root, visual)?
            .check()?;
        let window = x.conn.generate_id()?;
        x.conn
            .create_window(
                32,
                window,
                x.root,
                0,
                0,
                1,
                1,
                0,
                WindowClass::INPUT_OUTPUT,
                visual,
                &CreateWindowAux::new()
                    .background_pixel(0)
                    .border_pixel(0)
                    .override_redirect(1)
                    .colormap(colormap),
            )?
            .check()?;
        // Before it is ever mapped: no click may land on it.
        x.conn
            .shape_rectangles(
                shape::SO::SET,
                shape::SK::INPUT,
                ClipOrdering::UNSORTED,
                window,
                0,
                0,
                &[],
            )?
            .check()?;
        let text = |property: AtomEnum, value: &[u8]| {
            x.conn
                .change_property8(PropMode::REPLACE, window, property, AtomEnum::STRING, value)
        };
        text(AtomEnum::WM_NAME, b"Wayfinder overlay")?.check()?;
        text(AtomEnum::WM_CLASS, b"wayfinder-overlay\0Wayfinder\0")?.check()?;
        if !visible_to_capture {
            x.conn
                .change_property32(
                    PropMode::REPLACE,
                    window,
                    x.overlay_mark(),
                    AtomEnum::CARDINAL,
                    &[1],
                )?
                .check()?;
        }
        Ok(Self { x, window })
    }

    /// Puts a premultiplied RGBA pixmap on it at (left, top), and shows it on top.
    pub fn present(&mut self, pixmap: &Pixmap, left: i32, top: i32) -> Result<()> {
        if !self.x.composited() {
            self.hide();
            bail!("the compositor is gone");
        }
        let conn = &self.x.conn;
        let width = u16::try_from(pixmap.width()).context("too wide to draw")?;
        let height = u16::try_from(pixmap.height()).context("too tall to draw")?;
        let row = usize::from(width) * 4;
        // What fits in one request, less its header.
        let rows = (conn.maximum_request_bytes().saturating_sub(64) / row).max(1);
        let id = conn.generate_id()?;
        conn.create_pixmap(32, id, self.window, width, height)?
            .check()?;
        let picture = Picture { conn, id };
        let gc = Gc {
            conn,
            id: conn.generate_id()?,
        };
        conn.create_gc(gc.id, picture.id, &CreateGCAux::new())?
            .check()?;
        for (i, strip) in pixmap.data().chunks(rows * row).enumerate() {
            let bgra: Vec<u8> = strip
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|&[r, g, b, a]| [b, g, r, a])
                .collect();
            conn.put_image(
                ImageFormat::Z_PIXMAP,
                picture.id,
                gc.id,
                width,
                (bgra.len() / row) as u16,
                0,
                (i * rows) as i16,
                0,
                32,
                &bgra,
            )?
            .check()?;
        }
        // As the background, the server repaints it by itself.
        conn.change_window_attributes(
            self.window,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                .background_pixmap(picture.id),
        )?;
        conn.configure_window(
            self.window,
            &ConfigureWindowAux::new()
                .x(left)
                .y(top)
                .width(u32::from(width))
                .height(u32::from(height))
                .stack_mode(StackMode::ABOVE),
        )?;
        conn.map_window(self.window)?;
        conn.clear_area(false, self.window, 0, 0, 0, 0)?;
        conn.get_input_focus()?.reply()?;
        Ok(())
    }

    /// Comes back to the top when an app's window is above it. Menus, launchers and
    /// notifications stay above. Without a compositor it would be a black box: it goes.
    pub fn keep_above(&self) {
        if !self.x.composited() {
            let _ = self.x.conn.unmap_window(self.window);
            let _ = self.x.conn.flush();
        } else if self.covered() {
            let above = ConfigureWindowAux::new().stack_mode(StackMode::ABOVE);
            let _ = self.x.conn.configure_window(self.window, &above);
            let _ = self.x.conn.flush();
        }
    }

    fn covered(&self) -> bool {
        let conn = &self.x.conn;
        let Some(tree) = conn
            .query_tree(self.x.root)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return false;
        };
        // The server lists them bottom first.
        tree.children
            .iter()
            .rev()
            .take_while(|&&w| w != self.window)
            .any(|&w| {
                conn.get_window_attributes(w)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .is_some_and(|a| {
                        !a.override_redirect
                            && a.map_state == MapState::VIEWABLE
                            && a.class != WindowClass::INPUT_ONLY
                    })
            })
    }

    pub fn hide(&mut self) {
        let _ = self.x.conn.unmap_window(self.window);
        let _ = self.x.conn.flush();
    }
}

struct Gc<'a> {
    conn: &'a x11rb::rust_connection::RustConnection,
    id: u32,
}

impl Drop for Gc<'_> {
    fn drop(&mut self) {
        let _ = self.conn.free_gc(self.id);
    }
}

/// The whole monitor showing `rect`, the part of it free of panels, and its scale.
pub fn monitor_for(rect: &Rect) -> (Rect, Rect, f32) {
    let found = desktop::server().and_then(|x| {
        let monitor = nearest(&monitors_on(&x)?, rect).context("no monitor")?;
        Ok((monitor, work_area(&x, monitor), scale(&x)))
    });
    found.unwrap_or_else(|e| {
        log::warn!("the monitor could not be told: {e:#}");
        (*rect, *rect, 1.0)
    })
}

/// The monitor that shows most of `rect`, or else the one closest to its centre.
fn nearest(monitors: &[Rect], rect: &Rect) -> Option<Rect> {
    let (cx, cy) = rect.center();
    monitors.iter().copied().max_by_key(|m| {
        let part = m.within(rect);
        let shared = if part.is_empty() {
            0
        } else {
            i64::from(part.width()) * i64::from(part.height())
        };
        let dx = i64::from((m.left - cx).max(cx - m.right).max(0));
        let dy = i64::from((m.top - cy).max(cy - m.bottom).max(0));
        (shared, -(dx + dy))
    })
}

/// A monitor without what panels reserve of it (`_NET_WM_STRUT_PARTIAL`, as polybar does).
fn work_area(x: &X, monitor: Rect) -> Rect {
    let Ok(Some(screen)) = x.rect(x.root) else {
        return monitor;
    };
    let Some(tree) = x.conn.query_tree(x.root).ok().and_then(|c| c.reply().ok()) else {
        return monitor;
    };
    let Ok(atom) = x.conn.intern_atom(false, b"_NET_WM_STRUT_PARTIAL") else {
        return monitor;
    };
    let Ok(atom) = atom.reply().map(|a| a.atom) else {
        return monitor;
    };
    tree.children
        .iter()
        .fold(monitor, |work, &w| match x.numbers(w, atom).try_into() {
            Ok(strut) => without_strut(work, screen, strut),
            Err(_) => work,
        })
}

/// `work` less one panel's strut: thicknesses from the screen's left, right, top and bottom
/// edges, then where along its edge each one is.
fn without_strut(work: Rect, screen: Rect, strut: [u32; 12]) -> Rect {
    let n = strut.map(|v| i32::try_from(v).unwrap_or(0).min(i32::from(i16::MAX)));
    let across = |start: i32, end: i32| start < work.right && end >= work.left;
    let down = |start: i32, end: i32| start < work.bottom && end >= work.top;
    let mut left = work;
    if n[0] > 0 && down(n[4], n[5]) {
        left.left = left.left.max(screen.left + n[0]);
    }
    if n[1] > 0 && down(n[6], n[7]) {
        left.right = left.right.min(screen.right - n[1]);
    }
    if n[2] > 0 && across(n[8], n[9]) {
        left.top = left.top.max(screen.top + n[2]);
    }
    if n[3] > 0 && across(n[10], n[11]) {
        left.bottom = left.bottom.min(screen.bottom - n[3]);
    }
    if left.is_empty() { work } else { left }
}

/// The text scale the desktop asks for (`Xft.dpi`), 1.0 at 96 dots per inch.
fn scale(x: &X) -> f32 {
    x.text(x.root, AtomEnum::RESOURCE_MANAGER)
        .as_deref()
        .and_then(dpi)
        .map_or(1.0, |d| (d / 96.0).clamp(1.0, 4.0))
}

fn dpi(resources: &str) -> Option<f32> {
    resources
        .lines()
        .find_map(|l| l.strip_prefix("Xft.dpi:"))?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::super::test_server::{Server, window};
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn the_overlay_lets_the_mouse_through_and_stays_above_apps() {
        let Some(server) = Server::composited() else {
            return;
        };
        let x = server.x();
        let under = window(&x, rect(0, 0, 100, 100), 0, false);
        let mut surface = Surface::create_on(Some(&server.display), false).unwrap();
        let pixmap = Pixmap::new(100, 100).unwrap();
        surface.present(&pixmap, 0, 0).unwrap();
        server.settle(&x);
        let attributes = x.conn.get_window_attributes(surface.window);
        let attributes = attributes.unwrap().reply().unwrap();
        assert!(attributes.override_redirect);
        assert_eq!(attributes.map_state, MapState::VIEWABLE);
        let input = x
            .conn
            .shape_get_rectangles(surface.window, shape::SK::INPUT);
        assert!(input.unwrap().reply().unwrap().rectangles.is_empty());
        let at = x.conn.query_pointer(x.root).unwrap().reply().unwrap();
        x.conn
            .warp_pointer(x11rb::NONE, x.root, 0, 0, 0, 0, 50, 50)
            .unwrap();
        let hit = x.conn.query_pointer(x.root).unwrap().reply().unwrap();
        assert_eq!(hit.child, under, "was {:?}", at.child);
        assert!(!surface.covered());
        let later = window(&x, rect(0, 0, 50, 50), 0, false);
        assert!(surface.covered());
        surface.keep_above();
        assert!(!surface.covered());
        // A notification stays above.
        window(&x, rect(0, 0, 50, 50), 0, true);
        assert!(!surface.covered());
        x.conn.destroy_window(later).unwrap();
        surface.hide();
        server.settle(&x);
    }

    #[test]
    fn the_overlay_goes_when_the_compositor_does() {
        let Some(mut server) = Server::composited() else {
            return;
        };
        let x = server.x();
        let mut surface = Surface::create_on(Some(&server.display), false).unwrap();
        let pixmap = Pixmap::new(100, 100).unwrap();
        surface.present(&pixmap, 0, 0).unwrap();
        server.kill_compositor();
        server.settle(&x);
        surface.keep_above();
        server.settle(&x);
        let state = |w| {
            let attributes = x.conn.get_window_attributes(w).unwrap();
            attributes.reply().unwrap().map_state
        };
        assert_eq!(state(surface.window), MapState::UNMAPPED);
        assert!(surface.present(&pixmap, 0, 0).is_err());
        assert_eq!(state(surface.window), MapState::UNMAPPED);
    }

    #[test]
    fn panels_and_the_text_scale_are_told() {
        let screen = rect(0, 0, 3840, 1080);
        let right = rect(1920, 0, 3840, 1080);
        // A bar on top of the left monitor only.
        let bar = [0, 0, 30, 0, 0, 0, 0, 0, 0, 1919, 0, 0];
        assert_eq!(without_strut(right, screen, bar), right);
        let left = rect(0, 0, 1920, 1080);
        assert_eq!(without_strut(left, screen, bar), rect(0, 30, 1920, 1080));
        assert_eq!(
            nearest(&[left, right], &rect(2000, 5, 2100, 50)),
            Some(right)
        );
        assert_eq!(nearest(&[left, right], &rect(-90, 5, -10, 50)), Some(left));
        assert_eq!(dpi("Xcursor.size:\t24\nXft.dpi:\t144\n"), Some(144.0));
    }
}
