//! The drawing interface the layout draws through.
//!
//! Everything is in printer dots with the origin at the top left and y down. The model is
//! a PDF-like graphics state: [`Surface::save`] / [`Surface::restore`] bracket changes to the
//! transform, fill colour and clip; paths are built with `move_to` .. `rect` and consumed by
//! [`Surface::fill`] or [`Surface::clip`]. Matrices are `[a, b, c, d, e, f]`, mapping
//! `(x, y)` to `(a x + c y + e, b x + d y + f)`, as in PDF and SVG.

use ttf_parser::Face;
use zpl_state_manager::PageSetup;

use crate::fonts::FontKey;
use crate::graphic::ImageMask;

/// The only two colours a label has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    Black,
    White,
}

impl Color {
    /// DeviceGray level: 0 is black.
    pub fn gray(self) -> f32 {
        match self {
            Color::Black => 0.0,
            Color::White => 1.0,
        }
    }

    pub fn inverse(self) -> Self {
        match self {
            Color::Black => Color::White,
            Color::White => Color::Black,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillRule {
    NonZero,
    EvenOdd,
}

/// Glyph outlines stroked as well as filled, with round joins, to embolden them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stroke {
    /// Line width in dots.
    pub width: f32,
    pub color: Color,
}

/// Glyphs of one font at one size on one baseline, filled with the current fill colour.
pub struct GlyphRun<'a> {
    pub font: FontKey,
    /// Parsed face of `font`, for advances and outlines.
    pub face: &'a Face<'a>,
    /// Em size in dots, horizontally and vertically.
    pub size: [f32; 2],
    /// Baseline y in dots.
    pub baseline: f32,
    pub glyphs: Glyphs<'a>,
}

pub enum Glyphs<'a> {
    /// The pen starts at `x` and every glyph advances it by its advance width plus
    /// `char_spacing`, both in em (so `char_spacing * size[0]` dots).
    Flow { x: f32, char_spacing: f32, glyphs: &'a [Glyph<'a>] },
    /// Every glyph's pen position is given (shaped text).
    Placed(&'a [PlacedGlyph<'a>]),
}

#[derive(Debug, Clone, Copy)]
pub struct Glyph<'a> {
    pub id: u16,
    /// The text the glyph stands for (several characters for a ligature, none for a mark
    /// already credited to its base), for text extraction.
    pub text: &'a str,
}

#[derive(Debug, Clone, Copy)]
pub struct PlacedGlyph<'a> {
    pub id: u16,
    /// Pen position in dots.
    pub x: f32,
    pub text: &'a str,
}

pub trait Surface {
    /// Starts a page of `page.width` x `page.height` dots with an identity transform, black
    /// fill and no clip.
    fn begin_page(&mut self, page: &PageSetup);
    fn end_page(&mut self);

    fn save(&mut self);
    fn restore(&mut self);
    /// Concatenates `matrix` to the current transform.
    fn transform(&mut self, matrix: [f32; 6]);
    fn set_fill(&mut self, color: Color);

    fn move_to(&mut self, x: f32, y: f32);
    fn line_to(&mut self, x: f32, y: f32);
    fn cubic_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x3: f32, y3: f32);
    fn close_path(&mut self);
    /// Appends a closed rectangle subpath.
    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32);
    /// Fills the current path with the fill colour and starts a new one.
    fn fill(&mut self, rule: FillRule);
    /// Intersects the clip with the current path (until the next `restore`) and starts a
    /// new one.
    fn clip(&mut self, rule: FillRule);

    /// ^FR: saves the state and draws what follows, until `end_reverse` restores it, with the
    /// Difference blend mode and a white fill, so ink inverts whatever is beneath it.
    fn begin_reverse(&mut self);
    fn end_reverse(&mut self);

    /// Opens a group of glyph runs; with `stroke` the glyphs are emboldened.
    fn begin_text(&mut self, stroke: Option<Stroke>);
    fn glyphs(&mut self, run: &GlyphRun);
    fn end_text(&mut self);

    /// Paints the set bits of `mask` in `color`, stretched over `[x, y, w, h]` with its first
    /// row at the top. Leaves the graphics state as it was.
    fn image_mask(&mut self, mask: ImageMask, rect: [f32; 4], color: Color);
}
