//! The tray icon, drawn at runtime so it needs no image file: a ring with a dot, the same mark
//! the overlay draws on screen. Its colour says what Wayfinder is doing.

use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Stroke, Transform};

pub const IDLE: [u8; 4] = [255, 61, 127, 255];
pub const LISTENING: [u8; 4] = [255, 77, 77, 255];
pub const THINKING: [u8; 4] = [255, 176, 32, 255];
pub const DOING: [u8; 4] = [64, 200, 170, 255];

/// The size of the tray icon.
pub const SIZE: u32 = 22;

/// The icon's pixels: straight (not premultiplied) RGBA, row by row.
pub fn draw(rgba: [u8; 4], size: u32) -> Vec<u8> {
    let mut pixmap = Pixmap::new(size, size).expect("icon size is not zero");
    let s = size as f32;
    let mut paint = Paint {
        anti_alias: true,
        ..Default::default()
    };
    paint.set_color_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]);
    let stroke = Stroke {
        width: (s * 0.14).max(1.5),
        ..Default::default()
    };
    if let Some(ring) = PathBuilder::from_circle(s / 2.0, s / 2.0, s * 0.38) {
        pixmap.stroke_path(&ring, &paint, &stroke, Transform::identity(), None);
    }
    if let Some(dot) = PathBuilder::from_circle(s / 2.0, s / 2.0, s * 0.15) {
        pixmap.fill_path(&dot, &paint, FillRule::Winding, Transform::identity(), None);
    }
    pixmap
        .pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_is_a_ring_with_a_dot() {
        let px = draw(IDLE, 32);
        let alpha = |x: usize, y: usize| px[(y * 32 + x) * 4 + 3];
        assert_eq!(alpha(16, 16), 255, "the dot");
        assert_eq!(alpha(16, 4), 255, "the ring");
        assert_eq!(alpha(16, 9), 0, "the gap between them");
        assert_eq!(alpha(0, 0), 0, "the corner");
        assert_eq!(&px[(16 * 32 + 16) * 4..][..3], &IDLE[..3]);
    }
}
