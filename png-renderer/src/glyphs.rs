//! Text drawing as `imageproc::drawing::draw_text_mut` does it, pixel for pixel, with each
//! glyph's coverage rasterized once per process for the embedded fonts.
//!
//! A glyph's coverage depends only on the font, scale, glyph and the fractional part of its
//! position (ab_glyph's `px_bounds` and raster offset are exact functions of it), so it can be
//! rasterized at that fraction and blended at the whole-pixel part. Per-character draws
//! (bitmap fonts, interpretation lines) always start at fraction 0, and repeated text
//! (templates) at the same fractions, so most glyphs are found in the cache.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Arc, LazyLock, Mutex};

use ab_glyph::{point, Font, Glyph, GlyphId, OutlineCurve, Point, PxScale, ScaleFont};
use ab_glyph_rasterizer::Rasterizer;
use image::RgbImage;

/// Coverage of one glyph at one fractional position.
struct Coverage {
    /// Top left of the bitmap relative to the whole-pixel part of the glyph position.
    left: i32,
    top: i32,
    width: usize,
    /// Per pixel, row by row: `1 - coverage` (clamped), the factor imageproc scales the
    /// background by when blending black. Fully covered pixels are 0, untouched ones 1.
    keep: Box<[f32]>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    face: usize,
    scale: (u32, u32),
    glyph: u16,
    fract: (u32, u32),
}

/// Glyphs cached across renders; cleared when they hold more than this many pixels (4 bytes
/// each), which a few hundred labels' worth of text at assorted sizes stays well under.
const CACHE_PIXELS: usize = 1 << 21;

/// Largest glyph cached, in pixels: 1/16 of the cache, a glyph about 360 dots square.
const MAX_GLYPH_PIXELS: usize = CACHE_PIXELS / 16;

struct Cache {
    glyphs: HashMap<Key, Option<Arc<Coverage>>, BuildHasherDefault<KeyHasher>>,
    pixels: usize,
}

static CACHE: LazyLock<Mutex<Cache>> =
    LazyLock::new(|| Mutex::new(Cache { glyphs: HashMap::default(), pixels: 0 }));

/// FxHash-style hasher: the keys are a few machine words, SipHash would cost more than the
/// lookup saves on small glyphs.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b as u64);
        }
    }

    fn write_u16(&mut self, n: u16) {
        self.write_u64(n as u64);
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(n as u64);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

/// Draws black `text` with the top left of its layout box at (`x`, `y`), exactly as
/// `imageproc::drawing::draw_text_mut` would. `face` is the font's embedded bytes, the cache
/// key: fonts without one (downloaded fonts) are rasterized every time.
pub(crate) fn draw_text<F: Font>(
    image: &mut RgbImage,
    x: i32,
    y: i32,
    scale: PxScale,
    font: &F,
    face: Option<&'static [u8]>,
    text: &str,
) {
    // imageproc's layout: advances accumulate from 0, kerning (its argument order) is added
    // after the advance and only between glyphs that have an outline.
    let scaled = font.as_scaled(scale);
    let ascent = scaled.ascent();
    let mut w = 0f32;
    let mut last: Option<GlyphId> = None;
    for c in text.chars() {
        let id = scaled.glyph_id(c);
        let (px, py) = (w, ascent);
        w += scaled.h_advance(id);
        if large(scale) {
            let glyph = id.with_scale_and_position(scale, point(px.fract(), py.fract()));
            let (gx, gy) = (x + px.trunc() as i32, y + py.trunc() as i32);
            if draw_large(image, font, glyph, gx, gy).is_some() {
                if let Some(last) = last {
                    w += scaled.kern(id, last);
                }
                last = Some(id);
                continue;
            }
        }
        let Some(coverage) = coverage(font, face, scale, id, px.fract(), py.fract()) else { continue };
        if let Some(last) = last {
            w += scaled.kern(id, last);
        }
        last = Some(id);
        blend(image, x + px.trunc() as i32 + coverage.left, y + py.trunc() as i32 + coverage.top, &coverage);
    }
}

/// Whether a glyph at `scale` may be too large to rasterize whole (see [`draw_clipped`]): a
/// constant-time test on the scale, so ordinary text never looks at its bounds.
#[inline]
pub(crate) fn large(scale: PxScale) -> bool {
    scale.x.max(scale.y) > LARGE_SCALE
}

/// Glyphs scaled past this many pixels may be rasterized clipped ([`draw_clipped`]).
const LARGE_SCALE: f32 = 1024.0;

/// Largest glyph (in pixels of its bounding box) rasterized whole when it lies on the image.
const MAX_WHOLE_PIXELS: f32 = (1 << 22) as f32;

/// Rows of a glyph rasterized at a time by [`draw_clipped`].
const BAND_ROWS: i64 = 256;

/// For a large glyph (font heights go up to 32000 dots), [`draw_text`]'s per-glyph work
/// clipped to the image: `None` when the glyph is drawn whole as usual.
fn draw_large<F: Font>(image: &mut RgbImage, font: &F, glyph: Glyph, x: i32, y: i32) -> Option<()> {
    let outline = font.outline(glyph.id)?;
    let factor = font.as_scaled(glyph.scale).scale_factor();
    let size = image.dimensions();
    if !needs_clipping(&outline, factor, glyph.position, (x as i64, y as i64), size) {
        return None;
    }
    let buf: &mut [u8] = image;
    draw_clipped(&outline, factor, glyph.position, (x as i64, y as i64), size, |px, py, v| {
        // As `blend`: imageproc's weighted sum with black.
        let keep = 1.0 - v.clamp(0.0, 1.0);
        let i = (py as usize * size.0 as usize + px as usize) * 3;
        for c in &mut buf[i..i + 3] {
            *c = (*c as f32 * keep) as u8;
        }
    });
    Some(())
}

/// Whether a glyph (as for [`draw_clipped`]) sticks out of the image or is too large to
/// rasterize whole; one on the image and of a sane size is drawn whole, as it always was.
pub(crate) fn needs_clipping(
    outline: &ab_glyph::Outline,
    factor: ab_glyph::PxScaleFactor,
    position: Point,
    (ox, oy): (i64, i64),
    (width, height): (u32, u32),
) -> bool {
    let bounds = outline.px_bounds(factor, position);
    let (left, top) = (ox + bounds.min.x as i64, oy + bounds.min.y as i64);
    let inside = left >= 0
        && top >= 0
        && left + bounds.width() as i64 <= width as i64
        && top + bounds.height() as i64 <= height as i64;
    !inside || bounds.width() * bounds.height() > MAX_WHOLE_PIXELS
}

/// Calls `ink(x, y, coverage)` for the pixels of a `width` x `height` image covered by the
/// glyph `outline` scaled by `factor` at `position`, the image's pixel (x, y) being the glyph's
/// (x - ox, y - oy). Coverage is as `OutlinedGlyph::draw` gives it, but only the part of the
/// glyph on the image is rasterized, [`BAND_ROWS`] rows at a time: a glyph many times the
/// size of the page costs the memory of one band of the page. Outside the image the outline
/// is clamped to its left and right edges, which keeps each row's winding.
pub(crate) fn draw_clipped(
    outline: &ab_glyph::Outline,
    factor: ab_glyph::PxScaleFactor,
    position: Point,
    (ox, oy): (i64, i64),
    (width, height): (u32, u32),
    mut ink: impl FnMut(u32, u32, f32),
) {
    let bounds = outline.px_bounds(factor, position);
    let (left, top) = (ox + bounds.min.x as i64, oy + bounds.min.y as i64);
    let (x0, x1) = ((-left).max(0), (width as i64 - left).min(bounds.width() as i64));
    let (y0, y1) = ((-top).max(0), (height as i64 - top).min(bounds.height() as i64));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let w = (x1 - x0) as usize;
    let (h_factor, v_factor) = (factor.horizontal, -factor.vertical);
    let mut rasterizer = Rasterizer::new(0, 0);
    let mut band = y0;
    while band < y1 {
        let rows = (y1 - band).min(BAND_ROWS);
        rasterizer.reset(w, rows as usize);
        // Glyph units to band pixels.
        let offset = position - bounds.min - point(x0 as f32, band as f32);
        let at = |p: &Point| point(p.x * h_factor + offset.x, p.y * v_factor + offset.y);
        let mut line = |p0: Point, p1: Point| clipped_line(&mut rasterizer, p0, p1, w as f32, rows as f32);
        for curve in &outline.curves {
            match curve {
                OutlineCurve::Line(p0, p1) => line(at(p0), at(p1)),
                OutlineCurve::Quad(p0, p1, p2) => quad(&mut line, at(p0), at(p1), at(p2)),
                OutlineCurve::Cubic(p0, p1, p2, p3) => cubic(&mut line, at(p0), at(p1), at(p2), at(p3), 0),
            }
        }
        let (px, py) = (left + x0, top + band);
        rasterizer.for_each_pixel_2d(|x, y, v| {
            if v > 0.0 {
                ink((px + x as i64) as u32, (py + y as i64) as u32, v);
            }
        });
        band += rows;
    }
}

/// `p0`-`p1` onto a `width` x `rows` rasterizer, the parts left and right of it moved onto
/// its edges (the rasterizer skips rows above and below by itself).
fn clipped_line(r: &mut Rasterizer, p0: Point, p1: Point, width: f32, rows: f32) {
    if (p0.y < 0.0 && p1.y < 0.0) || (p0.y >= rows && p1.y >= rows) || (p0.y - p1.y).abs() <= f32::EPSILON {
        return;
    }
    if (0.0..=width).contains(&p0.x) && (0.0..=width).contains(&p1.x) {
        return r.draw_line(p0, p1);
    }
    // Split where the line crosses x = 0 and x = width.
    let mut cuts = [0.0f32, 1.0, 1.0, 1.0];
    let mut n = 1;
    for edge in [0.0, width] {
        let t = (edge - p0.x) / (p1.x - p0.x);
        if t > 0.0 && t < 1.0 {
            cuts[n] = t;
            n += 1;
        }
    }
    cuts[n] = 1.0;
    cuts[1..n].sort_by(f32::total_cmp);
    let at = |t: f32| {
        let p = point(p0.x + (p1.x - p0.x) * t, p0.y + (p1.y - p0.y) * t);
        point(p.x.clamp(0.0, width), p.y)
    };
    for pair in cuts[..=n].windows(2) {
        r.draw_line(at(pair[0]), at(pair[1]));
    }
}

/// `Rasterizer::draw_quad`'s flattening into lines.
fn quad(line: &mut impl FnMut(Point, Point), p0: Point, p1: Point, p2: Point) {
    let devx = p0.x - 2.0 * p1.x + p2.x;
    let devy = p0.y - 2.0 * p1.y + p2.y;
    let devsq = devx * devx + devy * devy;
    if devsq < 0.333 {
        return line(p0, p2);
    }
    let n = 1 + (3.0 * devsq).sqrt().sqrt().floor() as usize;
    let (mut p, step) = (p0, (n as f32).recip());
    let mut t = 0.0;
    for _ in 0..n - 1 {
        t += step;
        let pn = lerp(t, lerp(t, p0, p1), lerp(t, p1, p2));
        line(p, pn);
        p = pn;
    }
    line(p, p2);
}

/// `Rasterizer::draw_cubic`'s flattening into lines.
fn cubic(line: &mut impl FnMut(Point, Point), p0: Point, p1: Point, p2: Point, p3: Point, depth: u8) {
    const FLATNESS_SQUARED: f32 = 0.35 * 0.35;
    let dist = |a: Point, b: Point| ((a.x - b.x) * (a.x - b.x) + (a.y - b.y) * (a.y - b.y)).sqrt();
    let long = dist(p0, p1) + dist(p1, p2) + dist(p2, p3);
    let short = dist(p0, p3);
    if depth < 16 && long * long - short * short > FLATNESS_SQUARED {
        let (p01, p12, p23) = (lerp(0.5, p0, p1), lerp(0.5, p1, p2), lerp(0.5, p2, p3));
        let (pa, pb) = (lerp(0.5, p01, p12), lerp(0.5, p12, p23));
        let mid = lerp(0.5, pa, pb);
        cubic(line, p0, p01, pa, mid, depth + 1);
        cubic(line, mid, pb, p23, p3, depth + 1);
    } else {
        line(p0, p3);
    }
}

fn lerp(t: f32, a: Point, b: Point) -> Point {
    point(a.x + t * (b.x - a.x), a.y + t * (b.y - a.y))
}

fn coverage<F: Font>(
    font: &F,
    face: Option<&'static [u8]>,
    scale: PxScale,
    id: GlyphId,
    fx: f32,
    fy: f32,
) -> Option<Arc<Coverage>> {
    let Some(face) = face else { return rasterize(font, scale, id, fx, fy).map(Arc::new) };
    let key = Key {
        face: face.as_ptr() as usize,
        scale: (scale.x.to_bits(), scale.y.to_bits()),
        glyph: id.0,
        fract: (fx.to_bits(), fy.to_bits()),
    };
    if let Some(found) = CACHE.lock().unwrap().glyphs.get(&key) {
        return found.clone();
    }
    // Rasterized outside the lock; a glyph two threads miss at once is just made twice.
    let made = rasterize(font, scale, id, fx, fy).map(Arc::new);
    let size = made.as_ref().map_or(0, |c| c.keep.len()) + 16;
    // ZPL font heights are unbounded: a huge glyph would pin its bitmap for the life of
    // the process, and is too rare to be worth keeping anyway.
    if size > MAX_GLYPH_PIXELS {
        return made;
    }
    let mut cache = CACHE.lock().unwrap();
    if cache.pixels + size > CACHE_PIXELS {
        cache.glyphs.clear();
        cache.pixels = 0;
    }
    cache.pixels += size;
    cache.glyphs.insert(key, made.clone());
    made
}

/// Glyph `id` positioned at (`fx`, `fy`), both in (-1, 1): ab_glyph splits a position into
/// its whole part and fraction and only the fraction shapes the raster, so this is the
/// glyph at any position with that fraction, `left`/`top` relative to its whole part.
fn rasterize<F: Font>(font: &F, scale: PxScale, id: GlyphId, fx: f32, fy: f32) -> Option<Coverage> {
    let glyph = font.outline_glyph(id.with_scale_and_position(scale, point(fx, fy)))?;
    let bounds = glyph.px_bounds();
    let (width, height) = (bounds.width() as usize, bounds.height() as usize);
    let mut keep = vec![1f32; width * height].into_boxed_slice();
    glyph.draw(|gx, gy, gv| keep[gy as usize * width + gx as usize] = 1.0 - gv.clamp(0.0, 1.0));
    Some(Coverage { left: bounds.min.x as i32, top: bounds.min.y as i32, width, keep })
}

/// Blends black over `image` with the bitmap's top left at (`x0`, `y0`), clipped to the
/// image: each channel becomes `(c * keep) as u8`, imageproc's `weighted_sum` with black.
fn blend(image: &mut RgbImage, x0: i32, y0: i32, coverage: &Coverage) {
    let width = coverage.width;
    if width == 0 {
        return;
    }
    let height = coverage.keep.len() / width;
    let (iw, ih) = (image.width() as i64, image.height() as i64);
    let (x0, y0) = (x0 as i64, y0 as i64);
    let cols = (-x0).max(0)..(iw - x0).min(width as i64);
    let rows = (-y0).max(0)..(ih - y0).min(height as i64);
    if cols.is_empty() || rows.is_empty() {
        return;
    }
    let (c0, c1) = (cols.start as usize, cols.end as usize);
    let buf: &mut [u8] = image;
    for gy in rows {
        let keep = &coverage.keep[gy as usize * width..][c0..c1];
        let start = ((y0 + gy) * iw + x0 + cols.start) as usize * 3;
        let pixels = &mut buf[start..start + keep.len() * 3];
        // Untouched pixels (keep 1) come out unchanged, so they need no test.
        for (&k, pixel) in keep.iter().zip(pixels.as_chunks_mut::<3>().0) {
            for c in pixel {
                *c = (*c as f32 * k) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ab_glyph::{FontRef, PxScale};
    use image::{Rgb, RgbImage};

    /// Same pixels as imageproc, over grey already on the page, clipped at every edge,
    /// rasterized fresh and from the cache.
    #[test]
    fn draws_like_imageproc() {
        let faces = [crate::TRIUMVIRATE, crate::DEJAVU_SANS_MONO, crate::OCR_B];
        let scales = [PxScale::from(13.7), PxScale { x: 31.3, y: 57.9 }, PxScale::from(190.0)];
        let texts = ["Intershipping, Inc.", "AVA To W1", "0123456789", "Ctr. X34B-1 ÆØ"];
        for face in faces {
            let font = FontRef::try_from_slice(face).unwrap();
            for scale in scales {
                for text in texts {
                    for (x, y) in [(5, 3), (-17, -9), (180, 40)] {
                        let grey = |x: u32, y: u32| Rgb([((x * 7 + y * 3) % 256) as u8; 3]);
                        let blank = RgbImage::from_fn(240, 90, grey);
                        let mut expected = blank.clone();
                        imageproc::drawing::draw_text_mut(&mut expected, Rgb([0, 0, 0]), x, y, scale, &font, text);
                        // Uncached, then cached twice (the second from the cache).
                        for face in [None, Some(face), Some(face)] {
                            let mut page = blank.clone();
                            super::draw_text(&mut page, x, y, scale, &font, face, text);
                            assert!(page == expected, "{text:?} at {scale:?}, ({x}, {y}), {}", face.is_some());
                        }
                    }
                }
            }
        }
    }
}
