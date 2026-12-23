//! Text for the overlay, drawn with the system's fonts (DejaVu, Liberation or Noto), so no font
//! is shipped with Wayfinder. Characters the font lacks come from a symbol font.

use std::path::PathBuf;

use ab_glyph::{Font, FontArc, GlyphId, ScaleFont, point};
use tiny_skia::Pixmap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Weight {
    Regular,
    Semibold,
}

/// How a line is drawn: weight, size in pixels and a straight (not premultiplied) RGBA colour.
pub struct Pen {
    pub weight: Weight,
    pub px: f32,
    pub rgba: [u8; 4],
}

pub struct Fonts {
    regular: Option<FontArc>,
    semibold: Option<FontArc>,
    symbols: Option<FontArc>,
}

impl Fonts {
    pub fn load() -> Self {
        const ROOT: &str = "/usr/share/fonts/";
        let load = |names: &[&str]| {
            names.iter().find_map(|name| {
                let bytes = std::fs::read(PathBuf::from(ROOT).join(name)).ok()?;
                FontArc::try_from_vec(bytes).ok()
            })
        };
        let fonts = Self {
            regular: load(&[
                "truetype/dejavu/DejaVuSans.ttf",
                "truetype/liberation/LiberationSans-Regular.ttf",
                "truetype/noto/NotoSans-Regular.ttf",
            ]),
            semibold: load(&[
                "truetype/dejavu/DejaVuSans-Bold.ttf",
                "truetype/liberation/LiberationSans-Bold.ttf",
                "truetype/noto/NotoSans-Bold.ttf",
            ]),
            symbols: load(&["truetype/noto/NotoSansSymbols2-Regular.ttf"]),
        };
        if fonts.regular.is_none() {
            log::warn!("no font found in {ROOT}: the overlay draws no text");
        }
        fonts
    }

    fn primary(&self, weight: Weight) -> Option<&FontArc> {
        match weight {
            Weight::Semibold => self.semibold.as_ref().or(self.regular.as_ref()),
            Weight::Regular => self.regular.as_ref(),
        }
    }

    /// The font that draws `c`: the primary one, or the symbol font for what the primary lacks.
    fn font_for(&self, weight: Weight, c: char) -> Option<&FontArc> {
        let primary = self.primary(weight)?;
        if primary.glyph_id(c) != GlyphId(0) {
            return Some(primary);
        }
        match &self.symbols {
            Some(symbols) if symbols.glyph_id(c) != GlyphId(0) => Some(symbols),
            _ => Some(primary),
        }
    }

    pub fn has_text(&self) -> bool {
        self.regular.is_some()
    }

    pub fn ascent(&self, weight: Weight, px: f32) -> f32 {
        self.primary(weight)
            .map_or(px * 0.8, |f| f.as_scaled(px).ascent())
    }

    pub fn line_height(&self, weight: Weight, px: f32) -> f32 {
        self.primary(weight).map_or(px * 1.3, |f| {
            let s = f.as_scaled(px);
            s.ascent() - s.descent() + s.line_gap()
        })
    }

    /// Walks the glyphs of a line: (font, glyph, x of its origin). Kerning applies between
    /// glyphs of the same font.
    fn layout<'a>(
        &'a self,
        text: &str,
        weight: Weight,
        px: f32,
        mut visit: impl FnMut(&'a FontArc, GlyphId, f32),
    ) -> f32 {
        let mut x = 0.0;
        let mut previous: Option<(&FontArc, GlyphId)> = None;
        for c in text.chars() {
            let Some(font) = self.font_for(weight, c) else {
                break;
            };
            let scaled = font.as_scaled(px);
            let id = font.glyph_id(c);
            if let Some((prev_font, prev_id)) = previous
                && std::ptr::eq(prev_font, font)
            {
                x += scaled.kern(prev_id, id);
            }
            visit(font, id, x);
            x += scaled.h_advance(id);
            previous = Some((font, id));
        }
        x
    }

    pub fn width(&self, text: &str, weight: Weight, px: f32) -> f32 {
        self.layout(text, weight, px, |_, _, _| {})
    }

    /// Breaks `text` into lines no wider than `max_width`, at most `max_lines`; the last line ends
    /// in "…" when the text does not fit.
    pub fn wrap(
        &self,
        text: &str,
        weight: Weight,
        px: f32,
        max_width: f32,
        max_lines: usize,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        let mut current = String::new();
        for word in text.split_whitespace() {
            let candidate = if current.is_empty() {
                word.to_string()
            } else {
                format!("{current} {word}")
            };
            if self.width(&candidate, weight, px) <= max_width {
                current = candidate;
                continue;
            }
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
            }
            // A single word wider than the line is cut by characters.
            let mut piece = String::new();
            for c in word.chars() {
                piece.push(c);
                if self.width(&piece, weight, px) > max_width && piece.chars().count() > 1 {
                    piece.pop();
                    lines.push(std::mem::take(&mut piece));
                    piece.push(c);
                }
            }
            current = piece;
        }
        if !current.is_empty() {
            lines.push(current);
        }
        if lines.len() > max_lines {
            lines.truncate(max_lines);
            let last = lines.last_mut().expect("max_lines > 0");
            while !last.is_empty() && self.width(&format!("{last}…"), weight, px) > max_width {
                last.pop();
            }
            *last = format!("{}…", last.trim_end());
        }
        lines
    }

    /// Draws one line with its baseline at `baseline`.
    pub fn draw(&self, pixmap: &mut Pixmap, text: &str, pen: &Pen, x: f32, baseline: f32) {
        let (weight, px, rgba) = (pen.weight, pen.px, pen.rgba);
        let (width, height) = (pixmap.width() as i32, pixmap.height() as i32);
        let data = pixmap.data_mut();
        self.layout(text, weight, px, |font, id, dx| {
            let glyph = id.with_scale_and_position(px, point(x + dx, baseline));
            let Some(outlined) = font.outline_glyph(glyph) else {
                return;
            };
            let bounds = outlined.px_bounds();
            outlined.draw(|gx, gy, coverage| {
                let px_x = bounds.min.x as i32 + gx as i32;
                let px_y = bounds.min.y as i32 + gy as i32;
                if px_x < 0 || px_y < 0 || px_x >= width || px_y >= height {
                    return;
                }
                let i = ((px_y * width + px_x) * 4) as usize;
                blend(&mut data[i..i + 4], rgba, coverage);
            });
        });
    }
}

/// Source-over of a straight RGBA colour, scaled by `coverage`, onto a premultiplied pixel.
fn blend(dst: &mut [u8], rgba: [u8; 4], coverage: f32) {
    let a = rgba[3] as f32 / 255.0 * coverage.clamp(0.0, 1.0);
    for ch in 0..3 {
        dst[ch] = (rgba[ch] as f32 * a + dst[ch] as f32 * (1.0 - a)).round() as u8;
    }
    dst[3] = (255.0 * a + dst[3] as f32 * (1.0 - a)).round() as u8;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blending_white_at_half_coverage_onto_transparent_gives_half_white() {
        let mut px = [0u8; 4];
        blend(&mut px, [255, 255, 255, 255], 0.5);
        assert_eq!(px, [128, 128, 128, 128]);
    }

    #[test]
    fn long_text_wraps_and_ends_in_an_ellipsis() {
        let fonts = Fonts::load();
        if !fonts.has_text() {
            return; // no system fonts on this machine
        }
        let text = "Haz clic en Open Navigation para ver los modos de la calculadora y luego \
                    elige Científica en la lista que aparece a la izquierda.";
        let lines = fonts.wrap(text, Weight::Regular, 15.0, 200.0, 2);
        assert_eq!(lines.len(), 2);
        assert!(lines[1].ends_with('…'));
        for line in &lines {
            assert!(
                fonts.width(line, Weight::Regular, 15.0) <= 200.0,
                "{line:?} is too wide"
            );
        }
        let short = fonts.wrap("Raíz cuadrada", Weight::Semibold, 15.0, 200.0, 2);
        assert_eq!(short, vec!["Raíz cuadrada".to_string()]);
    }
}
