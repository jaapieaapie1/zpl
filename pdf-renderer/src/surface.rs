//! [`Surface`] as PDF content streams: one per page, sharing the fonts and images.
//!
//! Each page's content stream starts with a CTM that maps printer dots (origin top-left,
//! y down) to PDF points, so the layout's dot coordinates are written unchanged. Glyphs are
//! drawn with a text matrix whose negative `d` flips them upright in that y-down space.

use std::collections::HashMap;

use pdf_writer::types::{LineJoinStyle, TextRenderingMode};
use pdf_writer::{Buf, Content, Name, Str};
use ttf_parser::GlyphId;
use vector_layout::{Color, FillRule, FontKey, GlyphRun, Glyphs, ImageMask, Stroke, Surface};
use zpl_state_manager::PageSetup;

use crate::fonts::{ResName, UsedFonts};

pub(crate) struct PdfSurface {
    /// Content stream of the current page.
    pub content: Content,
    /// Finished pages: raw content stream and size in points.
    pub pages: Vec<(Buf, f32, f32)>,
    page_size: (f32, f32),
    pub fonts: UsedFonts,
    /// ^GF bitmaps; each becomes an /ImageMask XObject named `Im{index}`.
    pub images: Vec<ImageMask>,
    /// (width, data length) -> (index of the first image of that size, whether that size's
    /// images are in `image_index`). A size is hashed only once a second, different bitmap
    /// of it shows up, so a label's lone bitmap (or its ^PQ copies) is never hashed.
    image_sizes: HashMap<(u32, usize), (usize, bool)>,
    /// (width, hash of data) -> index of the first image in `images` with that key, for the
    /// hashed sizes, so a repeated bitmap is found without comparing it against every stored one.
    image_index: HashMap<(u32, u64), usize>,
    /// Set when a reverse (^FR) element used the `/GsDiff` difference blend state.
    pub uses_difference: bool,
    /// Font last selected in the open text object.
    text_font: Option<FontKey>,
    /// The open text object set a character spacing that must not leak out of it.
    text_tc: bool,
    /// The open text object is stroked, inside its own saved graphics state.
    text_stroked: bool,
    /// Glyph codes of the run being written.
    codes: Vec<u8>,
}

impl PdfSurface {
    pub fn new() -> Self {
        Self {
            content: Content::new(),
            pages: Vec::new(),
            page_size: (0.0, 0.0),
            fonts: UsedFonts::default(),
            images: Vec::new(),
            image_sizes: HashMap::new(),
            image_index: HashMap::new(),
            uses_difference: false,
            text_font: None,
            text_tc: false,
            text_stroked: false,
            codes: Vec::with_capacity(64),
        }
    }
}

impl PdfSurface {
    /// Index of `mask` in `images`, added if no equal bitmap is stored yet. Equal means same
    /// width and data (which fixes the height). The first bitmap of a size is compared
    /// directly; past that, bytes are compared only on a hash match, and a hash collision
    /// falls back to the full scan, so the result is that of a linear search.
    fn image_index_of(&mut self, mask: ImageMask) -> usize {
        let same = |m: &ImageMask| m.width == mask.width && m.data == mask.data;
        let index = self.images.len();
        match self.image_sizes.get_mut(&(mask.width, mask.data.len())) {
            None => {
                self.image_sizes.insert((mask.width, mask.data.len()), (index, false));
            }
            Some((first, hashed)) => {
                let first = *first;
                if same(&self.images[first]) {
                    return first;
                }
                // Until now this size held only `first`: index it before looking up.
                if !*hashed {
                    *hashed = true;
                    self.image_index.insert((mask.width, hash_bytes(&self.images[first].data)), first);
                }
                let key = (mask.width, hash_bytes(&mask.data));
                let found = match self.image_index.get(&key) {
                    Some(&i) if same(&self.images[i]) => Some(i),
                    Some(_) => self.images.iter().position(same),
                    None => None,
                };
                if let Some(i) = found {
                    return i;
                }
                self.image_index.entry(key).or_insert(index);
            }
        }
        self.images.push(mask);
        index
    }
}

/// FxHash-style hash of `data`, a word at a time: bitmaps can be large and only need to
/// be told apart, not resist adversarial collisions (those just take the slow path).
fn hash_bytes(data: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mix = |h: u64, w: u64| (h.rotate_left(5) ^ w).wrapping_mul(K);
    let (words, rest) = data.as_chunks::<8>();
    let h = words.iter().fold(mix(0, data.len() as u64), |h, &w| mix(h, u64::from_le_bytes(w)));
    let mut tail = [0u8; 8];
    tail[..rest.len()].copy_from_slice(rest);
    mix(h, u64::from_le_bytes(tail))
}

impl Surface for PdfSurface {
    fn begin_page(&mut self, setup: &PageSetup) {
        // Points per format dot: 72 / dpi, times the ^JM / ^MU format scale.
        let scale = 72.0 / setup.format_dpi();
        let h = setup.height as f32;
        self.page_size = (setup.width as f32 * scale, h * scale);
        // Map dots (top-left origin, y down) to points (bottom-left origin, y up).
        self.content.transform([scale, 0.0, 0.0, -scale, 0.0, h * scale]);
    }

    fn end_page(&mut self) {
        let content = std::mem::replace(&mut self.content, Content::new()).finish();
        self.pages.push((content, self.page_size.0, self.page_size.1));
    }

    fn save(&mut self) {
        self.content.save_state();
    }

    fn restore(&mut self) {
        self.content.restore_state();
    }

    fn transform(&mut self, matrix: [f32; 6]) {
        self.content.transform(matrix);
    }

    fn set_fill(&mut self, color: Color) {
        self.content.set_fill_gray(color.gray());
    }

    fn move_to(&mut self, x: f32, y: f32) {
        self.content.move_to(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.content.line_to(x, y);
    }

    fn cubic_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x3: f32, y3: f32) {
        self.content.cubic_to(x1, y1, x2, y2, x3, y3);
    }

    fn close_path(&mut self) {
        self.content.close_path();
    }

    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.content.rect(x, y, w, h);
    }

    fn fill(&mut self, rule: FillRule) {
        match rule {
            FillRule::NonZero => self.content.fill_nonzero(),
            FillRule::EvenOdd => self.content.fill_even_odd(),
        };
    }

    fn clip(&mut self, rule: FillRule) {
        match rule {
            FillRule::NonZero => self.content.clip_nonzero(),
            FillRule::EvenOdd => self.content.clip_even_odd(),
        };
        self.content.end_path();
    }

    fn begin_reverse(&mut self) {
        // Painting white with the Difference blend mode inverts the backdrop.
        self.uses_difference = true;
        self.content.save_state();
        self.content.set_parameters(Name(b"GsDiff")).set_fill_gray(1.0);
    }

    fn end_reverse(&mut self) {
        self.content.restore_state();
    }

    fn begin_text(&mut self, stroke: Option<Stroke>) {
        if let Some(stroke) = stroke {
            self.content
                .save_state()
                .set_line_width(stroke.width)
                .set_line_join(LineJoinStyle::RoundJoin)
                .set_stroke_gray(stroke.color.gray());
        }
        self.content.begin_text();
        if stroke.is_some() {
            self.content.set_text_rendering_mode(TextRenderingMode::FillStroke);
        }
        self.text_font = None;
        self.text_tc = false;
        self.text_stroked = stroke.is_some();
    }

    fn glyphs(&mut self, run: &GlyphRun) {
        let used = self.fonts.of(run.font);
        let [sx, sy] = run.size;
        self.codes.clear();
        match run.glyphs {
            Glyphs::Flow { x, char_spacing, glyphs } => {
                for g in glyphs {
                    self.codes.extend_from_slice(&used.add(g.text, g.id).to_be_bytes());
                }
                self.content.set_font(ResName::of(run.font).name(), 1.0);
                self.text_font = Some(run.font);
                // Tc is in unscaled text space, which the text matrix makes em. A zero
                // spacing is not written: callers only leave a non-zero one behind for a
                // single glyph, where it moves nothing that is drawn.
                if char_spacing != 0.0 {
                    self.content.set_char_spacing(char_spacing);
                    self.text_tc = true;
                }
                self.content.set_text_matrix([sx, 0.0, 0.0, -sy, x, run.baseline]).show(Str(&self.codes));
            }
            Glyphs::Placed(glyphs) => {
                if self.text_font != Some(run.font) {
                    self.content.set_font(ResName::of(run.font).name(), 1.0);
                    self.text_font = Some(run.font);
                }
                let upem = run.face.units_per_em() as f32;
                // Advance the viewer applies after a glyph (its /W width), in dots.
                let width = |id: u16| run.face.glyph_hor_advance(GlyphId(id)).unwrap_or(0) as f32 / upem * sx;
                self.content.set_text_matrix([sx, 0.0, 0.0, -sy, glyphs[0].x, run.baseline]);
                let mut tj = self.content.show_positioned();
                let mut items = tj.items();
                for (k, g) in glyphs.iter().enumerate() {
                    if k > 0 {
                        let prev = &glyphs[k - 1];
                        // TJ numbers are thousandths of an em, positive = move left.
                        let adjust = ((prev.x + width(prev.id) - g.x) / sx * 1000.0 * 100.0).round() / 100.0;
                        if adjust.abs() >= 0.05 {
                            items.show(Str(&self.codes));
                            self.codes.clear();
                            items.adjust(adjust);
                        }
                    }
                    self.codes.extend_from_slice(&used.add(g.text, g.id).to_be_bytes());
                }
                items.show(Str(&self.codes));
            }
        }
    }

    fn end_text(&mut self) {
        // Text state outlives ET and later text expects no character spacing. A stroked
        // object's state is restored instead.
        if self.text_tc && !self.text_stroked {
            self.content.set_char_spacing(0.0);
        }
        self.content.end_text();
        if self.text_stroked {
            self.content.restore_state();
        }
    }

    fn image_mask(&mut self, mask: ImageMask, [x, y, w, h]: [f32; 4], color: Color) {
        // ^PQ copies repeat the same bitmaps; embed each one once.
        let index = self.image_index_of(mask);
        let name = format!("Im{index}");

        // Image space is the unit square with row 0 at the top (y = 1). The page CTM is
        // y-down, so flip: unit (0,1) -> (x, y) and (0,0) -> (x, y + h).
        self.content
            .save_state()
            .transform([w, 0.0, 0.0, -h, x, y + h])
            .set_fill_gray(color.gray())
            .x_object(Name(name.as_bytes()))
            .restore_state();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mask(bytes_per_row: u32, data: &[u8]) -> ImageMask {
        ImageMask::from_rows(bytes_per_row, data).unwrap()
    }

    #[test]
    fn image_dedup_matches_a_linear_search() {
        let mut surface = PdfSurface::new();
        let mut reference: Vec<ImageMask> = Vec::new();
        // Repeats, same data at other widths, and sizes around the hash's word size.
        let masks: Vec<ImageMask> = (0..400u32)
            .map(|i| {
                let k = i % 37;
                let data: Vec<u8> = (0..k % 19 + 1).map(|b| (b as u8).wrapping_mul(k as u8 + 1)).collect();
                mask(k % 3 + 1, &data)
            })
            .collect();
        for m in masks {
            let expected = reference.iter().position(|r| r.width == m.width && r.data == m.data).unwrap_or_else(|| {
                reference.push(m.clone());
                reference.len() - 1
            });
            assert_eq!(surface.image_index_of(m), expected);
        }
        assert_eq!(surface.images, reference);
    }

    #[test]
    fn image_hash_collisions_still_dedup() {
        let mut surface = PdfSurface::new();
        let a = mask(1, &[1, 2]);
        let b = mask(1, &[3, 4]);
        assert_eq!(surface.image_index_of(a.clone()), 0);
        // Force `b` to collide with `a`.
        surface.image_index.insert((b.width, hash_bytes(&b.data)), 0);
        assert_eq!(surface.image_index_of(b.clone()), 1);
        assert_eq!(surface.image_index_of(b), 1);
        assert_eq!(surface.image_index_of(a), 0);
        assert_eq!(surface.images.len(), 2);
    }
}
