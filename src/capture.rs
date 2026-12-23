//! Screenshots of one window, scaled down and encoded as PNG for the model.
//!
//! The picture is of the window's own content, even when another window covers part of it: what
//! is on top (a password manager, a chat) never reaches the model. Copying the screen instead is
//! the fallback for the rare window that paints nothing, only while that window is in front, and
//! with what other windows cover of it painted black.
//! Wayfinder's own overlay never shows up in either.

use crate::platform::capture as screen;
use crate::uia::{self, ForegroundWindow, Rect, Shown};
use anyhow::{Result, bail};

/// Captures what `window` shows inside its visible frame, as the window paints it.
pub fn capture_window(window: &ForegroundWindow) -> Result<Image> {
    // The window paints itself, so one that does not answer would never be done.
    uia::check_responding(window.hwnd)?;
    let painted = screen::window(window.hwnd, window.rect);
    match painted {
        Ok(image) if !image.is_black() => Ok(image),
        other => {
            if uia::foreground_window().map(|w| w.hwnd).ok() != Some(window.hwnd) {
                bail!(
                    "\"{}\" did not paint itself for the screenshot; bring it to the front and try again",
                    window.title
                );
            }
            if let Err(e) = other {
                log::warn!("the window did not paint itself ({e:#}); copying the screen");
            }
            let covering = covering(window.hwnd, &uia::shown_windows()?, &|w| {
                uia::dialog_owners(w).iter().any(|o| o.hwnd == window.hwnd)
            });
            let image = monitor_without(window.rect, &covering)?;
            if !covering.is_empty() && image.is_black() {
                bail!("other windows cover the window, which does not paint itself");
            }
            Ok(image)
        }
    }
}

/// What to paint black in a copy of the screen meant to show only `target`: every window above
/// it in `shown` (front first), except its own dialogs and menus (`owned`) and the overlays that
/// everything shows through, which would black out the whole of it.
fn covering(
    target: isize,
    shown: &[Shown],
    owned: &dyn Fn(&ForegroundWindow) -> bool,
) -> Vec<(Rect, bool)> {
    shown
        .iter()
        .take_while(|w| w.window.hwnd != target)
        .filter(|w| !w.see_through && !owned(&w.window))
        .map(|w| (w.window.rect, true))
        .collect()
}

/// An RGB image, 3 bytes per pixel, rows top to bottom.
#[derive(Debug, Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// The rectangles of the monitors, left to right (physical pixels).
pub fn monitors() -> Vec<Rect> {
    let mut found = screen::monitors();
    found.sort_by_key(|r| (r.left, r.top));
    found
}

/// What one monitor (or any part of the screen) shows, with what `hidden` windows show of
/// themselves painted black. `windows` are the windows on screen front first, each with whether
/// it is to be hidden: a hidden window covered by another one hides nothing of it.
pub fn monitor_without(monitor: Rect, windows: &[(Rect, bool)]) -> Result<Image> {
    let mut image = capture(monitor)?;
    let mask = hidden_pixels(monitor, windows);
    // A picture of another size would be painted out in the wrong places.
    if image.rgb.len() != mask.len() * 3
        || (image.width as i32, image.height as i32) != (monitor.width(), monitor.height())
    {
        bail!("the screen was copied at another size than asked");
    }
    for (i, hidden) in mask.iter().enumerate() {
        if *hidden {
            image.rgb[i * 3..i * 3 + 3].fill(0);
        }
    }
    Ok(image)
}

/// Which pixels of `monitor` show a hidden window: the windows are laid from the back to the
/// front, so the one on top owns each pixel.
fn hidden_pixels(monitor: Rect, windows: &[(Rect, bool)]) -> Vec<bool> {
    let (w, h) = (
        monitor.width().max(0) as usize,
        monitor.height().max(0) as usize,
    );
    let mut mask = vec![false; w * h];
    for (rect, hidden) in windows.iter().rev() {
        let left = rect.left.max(monitor.left);
        let right = rect.right.min(monitor.right);
        let top = rect.top.max(monitor.top);
        let bottom = rect.bottom.min(monitor.bottom);
        if left >= right || top >= bottom {
            continue;
        }
        for y in top..bottom {
            let row = (y - monitor.top) as usize * w;
            mask[row + (left - monitor.left) as usize..row + (right - monitor.left) as usize]
                .fill(*hidden);
        }
    }
    mask
}

/// What the screen shows in `rect` (physical pixels): whatever is on top there, except
/// Wayfinder's own overlay, whose windows are excluded from capture.
pub fn screen_area(rect: Rect) -> Result<Image> {
    capture(rect)
}

/// Copies a rectangle of the screen, in physical pixels: whatever is on top there.
fn capture(rect: Rect) -> Result<Image> {
    if rect.is_empty() {
        bail!("nothing to capture: the rectangle is empty");
    }
    screen::screen(rect)
}

impl Image {
    /// Some windows paint nothing: all black.
    pub fn is_black(&self) -> bool {
        self.rgb.iter().all(|&v| v == 0)
    }

    /// Scales the image down so its longest side is at most `max_side`, averaging the pixels each
    /// output pixel covers (a box filter keeps small text readable better than skipping pixels).
    pub fn fit(&self, max_side: u32) -> Image {
        let longest = self.width.max(self.height);
        if longest <= max_side || max_side == 0 {
            return self.clone();
        }
        let scale = max_side as f64 / longest as f64;
        let nw = ((self.width as f64 * scale).round() as u32).max(1);
        let nh = ((self.height as f64 * scale).round() as u32).max(1);
        let mut out = vec![0u8; (nw * nh * 3) as usize];
        for oy in 0..nh {
            let y0 = (oy as u64 * self.height as u64 / nh as u64) as u32;
            let y1 =
                (((oy + 1) as u64 * self.height as u64).div_ceil(nh as u64) as u32).max(y0 + 1);
            for ox in 0..nw {
                let x0 = (ox as u64 * self.width as u64 / nw as u64) as u32;
                let x1 =
                    (((ox + 1) as u64 * self.width as u64).div_ceil(nw as u64) as u32).max(x0 + 1);
                let mut sum = [0u32; 3];
                for y in y0..y1.min(self.height) {
                    let row = (y * self.width) as usize * 3;
                    for x in x0..x1.min(self.width) {
                        let i = row + x as usize * 3;
                        sum[0] += self.rgb[i] as u32;
                        sum[1] += self.rgb[i + 1] as u32;
                        sum[2] += self.rgb[i + 2] as u32;
                    }
                }
                let n = (y1.min(self.height) - y0) * (x1.min(self.width) - x0);
                let o = ((oy * nw + ox) * 3) as usize;
                for c in 0..3 {
                    out[o + c] = (sum[c] / n.max(1)) as u8;
                }
            }
        }
        Image {
            width: nw,
            height: nh,
            rgb: out,
        }
    }

    pub fn to_png(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, self.width, self.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&self.rgb)?;
        writer.finish()?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_window_is_hidden_only_where_it_shows() {
        let r = |l, t, rr, b| Rect {
            left: l,
            top: t,
            right: rr,
            bottom: b,
        };
        let monitor = r(0, 0, 10, 10);
        // Front first: a window on the left half, over a private one that fills the monitor.
        let windows = [(r(0, 0, 5, 10), false), (r(0, 0, 10, 10), true)];
        let mask = hidden_pixels(monitor, &windows);
        assert!(!mask[0], "covered by the window in front");
        assert!(mask[7], "the private window shows on the right");
        // On another monitor it hides nothing here.
        let mask = hidden_pixels(monitor, &[(r(20, 0, 30, 10), true)]);
        assert!(mask.iter().all(|h| !h));
    }

    #[test]
    fn a_copy_of_the_screen_leaves_out_what_covers_the_window() {
        let r = |l, t, rr, b| Rect {
            left: l,
            top: t,
            right: rr,
            bottom: b,
        };
        let shown = |hwnd: isize, rect: Rect, see_through: bool| Shown {
            window: ForegroundWindow {
                hwnd,
                title: String::new(),
                process: "app.exe".into(),
                app: "app.exe".into(),
                rect,
                aliases: Vec::new(),
            },
            covers: !see_through,
            see_through,
        };
        let windows = [
            shown(1, r(0, 0, 100, 100), true),    // an overlay over everything
            shown(2, r(80, 80, 100, 100), false), // a notification, always on top
            shown(3, r(20, 20, 40, 40), false),   // the window's own dialog
            shown(4, r(0, 0, 100, 100), false),   // the window
            shown(5, r(0, 0, 100, 100), false),   // behind it
        ];
        assert_eq!(
            covering(4, &windows, &|w| w.hwnd == 3),
            [(r(80, 80, 100, 100), true)]
        );
        let mask = hidden_pixels(r(0, 0, 100, 100), &covering(4, &windows, &|w| w.hwnd == 3));
        assert!(mask[90 * 100 + 90] && !mask[0] && !mask[30 * 100 + 30]);
    }

    fn solid(width: u32, height: u32, color: [u8; 3]) -> Image {
        Image {
            width,
            height,
            rgb: color.repeat((width * height) as usize),
        }
    }

    #[test]
    fn small_images_are_left_alone() {
        let img = solid(100, 50, [1, 2, 3]);
        let fitted = img.fit(1280);
        assert_eq!((fitted.width, fitted.height), (100, 50));
    }

    #[test]
    fn the_longest_side_is_scaled_to_the_limit_keeping_the_ratio() {
        let fitted = solid(1920, 1080, [10, 20, 30]).fit(1280);
        assert_eq!((fitted.width, fitted.height), (1280, 720));
        assert_eq!(&fitted.rgb[..3], &[10, 20, 30]);
    }

    #[test]
    fn scaling_averages_the_pixels() {
        // A 2×1 image, black and white, scaled to 1×1 is mid grey.
        let img = Image {
            width: 2,
            height: 1,
            rgb: vec![0, 0, 0, 255, 255, 255],
        };
        let fitted = img.fit(1);
        assert_eq!(fitted.rgb, vec![127, 127, 127]);
    }

    #[test]
    fn png_has_the_signature() {
        let png = solid(4, 4, [255, 0, 0]).to_png().unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }
}
