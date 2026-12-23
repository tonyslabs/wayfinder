//! Screenshots of one window, scaled down and encoded as PNG for the model.
//!
//! The picture is of the window's own content, even when another window covers part of it: what
//! is on top (a password manager, a chat) never reaches the model. Without a compositor there is
//! no such picture, and none is taken: the screen is not copied in its place.
//! Wayfinder's own overlay never shows up in any.

use crate::platform::capture as screen;
use crate::uia::{self, ForegroundWindow, Rect, Shown};
use anyhow::{Result, bail};

/// How many times a picture is tried while the windows keep changing.
const ATTEMPTS: u32 = 3;

/// Captures what `window` shows inside its visible frame, as the window paints it.
pub fn capture_window(window: &ForegroundWindow) -> Result<Image> {
    // The window paints itself, so one that does not answer would never be done.
    uia::check_responding(window.hwnd)?;
    let image = retried(
        window.rect,
        &mut |rect| screen::window(window.hwnd, rect),
        &|| uia::window_rect(window.hwnd),
    )?;
    if image.is_black() {
        bail!(
            "\"{}\" did not paint itself for the screenshot",
            window.title
        );
    }
    Ok(image)
}

/// `take` of the window's rectangle, again with the new one while it moves or changes size.
fn retried(
    mut rect: Rect,
    take: &mut dyn FnMut(Rect) -> Result<Image>,
    now: &dyn Fn() -> Option<Rect>,
) -> Result<Image> {
    for _ in 1..ATTEMPTS {
        match take(rect) {
            Ok(image) => return Ok(image),
            Err(e) => match now() {
                Some(moved) if moved != rect => rect = moved,
                _ => return Err(e),
            },
        }
    }
    take(rect)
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

/// The windows on screen front first, and of each of them that counts whether it is to be hidden.
pub type Look = (Vec<Shown>, Vec<(Rect, bool)>);

/// What one monitor (or any part of the screen) shows, with what `hidden` windows cover of it
/// painted black, whole: the window in front of one may be seen through. `look` lists the windows
/// and says which are hidden; when they are no longer those as the picture is taken, both are
/// done again, and there is no picture if they keep changing.
pub fn monitor_without(monitor: Rect, look: &mut dyn FnMut() -> Result<Look>) -> Result<Image> {
    if monitor.is_empty() {
        bail!("nothing to capture: the rectangle is empty");
    }
    monitor_from(monitor, look, &mut || {
        let shot = screen::screen_listed(monitor)?;
        let windows = shot
            .windows
            .into_iter()
            .map(|w| w.window)
            .filter(|w| !w.rect.is_empty())
            .collect();
        Ok((shot.image, windows))
    })
}

fn monitor_from(
    monitor: Rect,
    look: &mut dyn FnMut() -> Result<Look>,
    take: &mut dyn FnMut() -> Result<(Image, Vec<ForegroundWindow>)>,
) -> Result<Image> {
    for _ in 0..ATTEMPTS {
        let (listed, windows) = look()?;
        let (image, now) = take()?;
        if unchanged(&listed, &now) {
            return paint_out(image, monitor, &windows);
        }
    }
    bail!("the windows kept changing while the picture was taken")
}

/// Whether the windows are the ones listed: the same, in the same order, place and title.
fn unchanged(listed: &[Shown], now: &[ForegroundWindow]) -> bool {
    listed.len() == now.len()
        && listed.iter().zip(now).all(|(a, b)| {
            let a = &a.window;
            a.hwnd == b.hwnd
                && a.rect == b.rect
                && a.title == b.title
                && a.process == b.process
                && a.aliases == b.aliases
        })
}

fn paint_out(mut image: Image, monitor: Rect, windows: &[(Rect, bool)]) -> Result<Image> {
    // A picture of another size would be painted out in the wrong places.
    if (image.width as i32, image.height as i32) != (monitor.width(), monitor.height())
        || image.rgb.len() != image.width as usize * image.height as usize * 3
    {
        bail!("the screen was copied at another size than asked");
    }
    for (rect, _) in windows.iter().filter(|(_, hidden)| *hidden) {
        let part = rect.within(&monitor);
        if part.is_empty() {
            continue;
        }
        for y in part.top..part.bottom {
            let row = (y - monitor.top) as usize * image.width as usize;
            let from = (row + (part.left - monitor.left) as usize) * 3;
            image.rgb[from..from + part.width() as usize * 3].fill(0);
        }
    }
    Ok(image)
}

/// What is behind Wayfinder's overlay in `rect` (physical pixels), for the caption's glass. Only
/// to be drawn: nothing is painted out of it, so it never goes to a model.
pub fn backdrop(rect: Rect) -> Result<Image> {
    if rect.is_empty() {
        bail!("nothing to capture: the rectangle is empty");
    }
    screen::backdrop(rect)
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

    fn r(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    fn window(hwnd: isize, title: &str, left: i32) -> ForegroundWindow {
        ForegroundWindow {
            hwnd,
            title: title.into(),
            process: "app".into(),
            app: "app".into(),
            rect: r(left, 0, left + 10, 10),
            aliases: Vec::new(),
        }
    }

    fn shown(windows: &[ForegroundWindow]) -> Vec<Shown> {
        windows
            .iter()
            .map(|window| Shown {
                window: window.clone(),
                covers: false,
                see_through: false,
            })
            .collect()
    }

    #[test]
    fn what_is_hidden_is_painted_out_whole_whatever_is_in_front() {
        let windows = [(r(0, 0, 5, 10), false), (r(0, 0, 10, 10), true)];
        let image = paint_out(solid(10, 10, [255; 3]), r(0, 0, 10, 10), &windows).unwrap();
        assert!(image.is_black());
        // On another monitor it hides nothing here.
        let away = [(r(20, 0, 30, 10), true)];
        let image = paint_out(solid(10, 10, [255; 3]), r(0, 0, 10, 10), &away).unwrap();
        assert!(image.rgb.iter().all(|&v| v == 255));
    }

    #[test]
    fn a_picture_of_another_size_is_not_used() {
        assert!(paint_out(solid(10, 9, [9; 3]), r(0, 0, 10, 10), &[]).is_err());
        let mut short = solid(10, 10, [9; 3]);
        short.rgb.truncate(3);
        assert!(paint_out(short, r(0, 0, 10, 10), &[]).is_err());
    }

    #[test]
    fn windows_that_changed_since_they_were_listed_give_no_picture() {
        let listed = shown(&[window(1, "a", 0), window(2, "b", 0)]);
        assert!(unchanged(&listed, &[window(1, "a", 0), window(2, "b", 0)]));
        for now in [
            vec![window(2, "b", 0), window(1, "a", 0)],
            vec![window(1, "My bank", 0), window(2, "b", 0)],
            vec![window(1, "a", 5), window(2, "b", 0)],
            vec![window(3, "n", 0), window(1, "a", 0), window(2, "b", 0)],
            vec![window(1, "a", 0)],
        ] {
            assert!(!unchanged(&listed, &now));
        }
    }

    #[test]
    fn a_change_is_listed_and_judged_again_before_the_picture_is_used() {
        let monitor = r(0, 0, 10, 10);
        // The window goes to a page to be hidden between the first listing and the picture.
        let mut looked = 0;
        let mut look = || {
            looked += 1;
            let title = if looked == 1 { "a" } else { "My bank" };
            let listed = shown(&[window(1, title, 0)]);
            Ok((listed, vec![(monitor, title == "My bank")]))
        };
        let mut take = || Ok((solid(10, 10, [9; 3]), vec![window(1, "My bank", 0)]));
        let image = monitor_from(monitor, &mut look, &mut take).unwrap();
        assert!(image.is_black(), "painted out as judged the second time");
        assert_eq!(looked, 2);
        // One that never stops changing gives no picture.
        let mut n = 0;
        let mut take = || {
            n += 1;
            Ok((solid(10, 10, [9; 3]), vec![window(1, &n.to_string(), 0)]))
        };
        let mut look = || Ok((shown(&[window(1, "a", 0)]), Vec::new()));
        assert!(monitor_from(monitor, &mut look, &mut take).is_err());
        assert_eq!(n, ATTEMPTS);
    }

    #[test]
    fn a_window_that_moved_is_pictured_where_it_is_now() {
        let (before, after) = (r(0, 0, 10, 10), r(5, 0, 15, 10));
        let mut take = |rect| {
            if rect == after {
                Ok(solid(1, 1, [1; 3]))
            } else {
                bail!("moved")
            }
        };
        assert!(retried(before, &mut take, &|| Some(after)).is_ok());
        // An error that no move explains is not tried again.
        let mut tries = 0;
        let mut failing = |_| {
            tries += 1;
            bail!("no compositor")
        };
        assert!(retried(before, &mut failing, &|| Some(before)).is_err());
        assert_eq!(tries, 1);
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
