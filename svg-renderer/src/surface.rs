//! [`Surface`] as SVG documents, one per page.
//!
//! The viewBox is the label in dots, so the layout's coordinates are page coordinates. The
//! current transform is applied to path points here rather than written as nested `<g>`
//! transforms, so paths, clips and images all live in one coordinate system and a group is
//! only opened for a clip, a reverse element or stroked text. Glyphs are the exception:
//! each outline is defined once in `<defs>` and placed with a `<use>` transform.

use std::collections::HashMap;
use std::fmt::Write;

use base64::Engine;
use ttf_parser::{GlyphId, OutlineBuilder};
use vector_layout::{Color, FillRule, FontKey, GlyphRun, Glyphs, ImageMask, Stroke, Surface};
use zpl_state_manager::PageSetup;

use crate::write::{num, PathData, DOT, SCALE};

const IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// `m` then `n`: maps `p` to `n(m(p))`.
fn mul(m: [f32; 6], n: [f32; 6]) -> [f32; 6] {
    [
        m[0] * n[0] + m[1] * n[2],
        m[0] * n[1] + m[1] * n[3],
        m[2] * n[0] + m[3] * n[2],
        m[2] * n[1] + m[3] * n[3],
        m[4] * n[0] + m[5] * n[2] + n[4],
        m[4] * n[1] + m[5] * n[3] + n[5],
    ]
}

#[derive(Clone, Copy)]
struct State {
    ctm: [f32; 6],
    fill: Color,
    /// `<g>` elements opened since the matching `save`, closed by `restore`.
    groups: u32,
}

const INITIAL: State = State { ctm: IDENTITY, fill: Color::Black, groups: 0 };

/// A glyph definition. Filled glyphs are defined in font units and scaled by their `<use>`;
/// stroked ones are pre-scaled to dots, since a `<use>` scale would scale the stroke width
/// too (and unevenly for condensed glyphs), so they are keyed by em size as well.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum GlyphDef {
    Fill(FontKey, u16),
    Stroked(FontKey, u16, u32, u32),
}

pub(crate) struct SvgSurface {
    pub pages: Vec<String>,
    /// Sanitised prefix of every element id.
    prefix: String,
    body: String,
    defs: String,
    /// Width and height in dots and millimetres.
    size: [f32; 4],
    state: State,
    stack: Vec<State>,
    path: PathData,
    /// Defined glyphs of the current page and their id numbers; `None` for glyphs without
    /// an outline, which draw nothing.
    glyph_ids: HashMap<GlyphDef, Option<u32>>,
    /// Outline path data in font units, kept across pages because every page needs its own
    /// definitions.
    outlines: HashMap<(FontKey, u16), Option<String>>,
    /// PNG data URIs of the ^GF bitmaps drawn so far, which ^PQ copies repeat.
    images: Vec<(ImageMask, Color, String)>,
    /// Ids are numbered across the whole document so pages can be inlined into one HTML
    /// page without clashing.
    next_id: u32,
    /// Stroke of the open text group.
    text_stroke: Option<Stroke>,
}

impl SvgSurface {
    pub fn new(prefix: String) -> Self {
        Self {
            pages: Vec::new(),
            prefix,
            body: String::new(),
            defs: String::new(),
            size: [0.0; 4],
            state: INITIAL,
            stack: Vec::new(),
            path: PathData::default(),
            glyph_ids: HashMap::new(),
            outlines: HashMap::new(),
            images: Vec::new(),
            next_id: 0,
            text_stroke: None,
        }
    }

    fn id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id - 1
    }

    fn point(&mut self, x: f32, y: f32) {
        let m = self.state.ctm;
        self.path.point(m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5], DOT);
    }

    fn open_group(&mut self, attrs: std::fmt::Arguments) {
        let _ = writeln!(self.body, "<g {attrs}>");
        self.state.groups += 1;
    }

    fn close_groups(&mut self) {
        for _ in 0..self.state.groups {
            self.body.push_str("</g>\n");
        }
    }

    /// Id number of the definition of `def`, adding it to the page's `<defs>` on first use.
    fn glyph_def(&mut self, def: GlyphDef, face: &ttf_parser::Face) -> Option<u32> {
        if let Some(&id) = self.glyph_ids.get(&def) {
            return id;
        }
        let d = match def {
            GlyphDef::Fill(font, glyph) => self
                .outlines
                .entry((font, glyph))
                .or_insert_with(|| outline(face, glyph, [1.0, 1.0], 2))
                .clone(),
            GlyphDef::Stroked(_, glyph, sx, sy) => {
                let upem = face.units_per_em() as f32;
                outline(face, glyph, [f32::from_bits(sx) / upem, -f32::from_bits(sy) / upem], DOT)
            }
        };
        let id = d.map(|d| {
            let id = self.id();
            let _ = writeln!(self.defs, "<path id=\"{}g{id}\" d=\"{d}\"/>", self.prefix);
            id
        });
        self.glyph_ids.insert(def, id);
        id
    }

    fn place_glyph(&mut self, run: &GlyphRun, id: u16, pen: f32) {
        let [sx, sy] = run.size;
        let (def, glyph_matrix) = match self.text_stroke {
            None => {
                let upem = run.face.units_per_em() as f32;
                (GlyphDef::Fill(run.font, id), [sx / upem, 0.0, 0.0, -sy / upem, pen, run.baseline])
            }
            Some(_) => (GlyphDef::Stroked(run.font, id, sx.to_bits(), sy.to_bits()), [1.0, 0.0, 0.0, 1.0, pen, run.baseline]),
        };
        let Some(n) = self.glyph_def(def, run.face) else {
            return;
        };
        let _ = write!(self.body, "<use xlink:href=\"#{}g{n}\"", self.prefix);
        transform_attr(&mut self.body, mul(glyph_matrix, self.state.ctm));
        fill_attr(&mut self.body, self.state.fill);
        self.body.push_str("/>\n");
    }

    fn image_uri(&mut self, mask: ImageMask, color: Color) -> usize {
        if let Some(i) = self.images.iter().position(|(m, c, _)| *c == color && m.width == mask.width && m.data == mask.data) {
            return i;
        }
        let uri = png_data_uri(&mask, color);
        self.images.push((mask, color, uri));
        self.images.len() - 1
    }

    fn finish_page(&mut self) -> String {
        let [w, h, w_mm, h_mm] = self.size;
        let mut svg = String::with_capacity(self.body.len() + self.defs.len() + 256);
        svg.push_str("<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" width=\"");
        num(&mut svg, w_mm, DOT);
        svg.push_str("mm\" height=\"");
        num(&mut svg, h_mm, DOT);
        svg.push_str("mm\" viewBox=\"0 0 ");
        num(&mut svg, w, DOT);
        svg.push(' ');
        num(&mut svg, h, DOT);
        svg.push_str("\">\n");
        if !self.defs.is_empty() {
            svg.push_str("<defs>\n");
            svg.push_str(&self.defs);
            svg.push_str("</defs>\n");
        }
        // Its own stacking context, so ^FR's difference blend works against the label stock
        // drawn inside it and nothing behind the SVG. Black is set here rather than inherited so
        // page CSS cannot recolour ink when the SVG is inlined into HTML.
        svg.push_str("<g style=\"isolation:isolate\" fill=\"#000\">\n");
        svg.push_str(&self.body);
        svg.push_str("</g>\n</svg>\n");
        self.body.clear();
        self.defs.clear();
        self.glyph_ids.clear();
        svg
    }
}

fn fill_attr(out: &mut String, color: Color) {
    if color == Color::White {
        out.push_str(" fill=\"#fff\"");
    }
}

fn color_hex(color: Color) -> &'static str {
    match color {
        Color::Black => "#000",
        Color::White => "#fff",
    }
}

fn transform_attr(out: &mut String, m: [f32; 6]) {
    if m == IDENTITY {
        return;
    }
    if m[..4] == IDENTITY[..4] {
        out.push_str(" transform=\"translate(");
    } else {
        out.push_str(" transform=\"matrix(");
        for v in &m[..4] {
            num(out, *v, SCALE);
            out.push(' ');
        }
    }
    num(out, m[4], DOT);
    out.push(' ');
    num(out, m[5], DOT);
    out.push_str(")\"");
}

/// Path data of `glyph`'s outline scaled by `scale`, `None` when it has none.
fn outline(face: &ttf_parser::Face, glyph: u16, scale: [f32; 2], decimals: u32) -> Option<String> {
    let mut builder = Outline { path: PathData::default(), scale, decimals };
    face.outline_glyph(GlyphId(glyph), &mut builder)?;
    Some(builder.path.d).filter(|d| !d.is_empty())
}

struct Outline {
    path: PathData,
    scale: [f32; 2],
    decimals: u32,
}

impl Outline {
    fn point(&mut self, x: f32, y: f32) {
        self.path.point(x * self.scale[0], y * self.scale[1], self.decimals);
    }
}

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.cmd(b'M');
        self.point(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.path.cmd(b'L');
        self.point(x, y);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.path.cmd(b'Q');
        self.point(x1, y1);
        self.point(x, y);
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.path.cmd(b'C');
        self.point(x1, y1);
        self.point(x2, y2);
        self.point(x, y);
    }

    fn close(&mut self) {
        self.path.cmd(b'Z');
    }
}

/// `mask` as a 1-bit indexed PNG: unset bits transparent, set bits `color`. ^GF rows are
/// already PNG's 1-bit row format (MSB first, whole bytes), so the data is used as is.
fn png_data_uri(mask: &ImageMask, color: Color) -> String {
    let mut png = Vec::with_capacity(mask.data.len() / 4 + 128);
    {
        let mut encoder = png::Encoder::new(&mut png, mask.width, mask.height);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::One);
        let ink = if color == Color::White { 0xff } else { 0 };
        encoder.set_palette(vec![0xff - ink, 0xff - ink, 0xff - ink, ink, ink, ink]);
        encoder.set_trns(vec![0]);
        // Filters predict bytes, not the packed pixels of a 1-bit image, so they cost time
        // for nothing; fdeflate's fast mode is several times quicker than the default.
        encoder.set_filter(png::Filter::NoFilter);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().expect("PNG header for a valid size");
        writer.write_image_data(&mask.data).expect("mask data is height rows of width / 8 bytes");
    }
    let mut uri = String::from("data:image/png;base64,");
    base64::engine::general_purpose::STANDARD.encode_string(&png, &mut uri);
    uri
}

impl Surface for SvgSurface {
    fn begin_page(&mut self, setup: &PageSetup) {
        let mm = 25.4 / setup.format_dpi();
        let (w, h) = (setup.width as f32, setup.height as f32);
        self.size = [w, h, w * mm, h * mm];
        self.state = INITIAL;
        self.stack.clear();
        self.path.clear();
    }

    fn end_page(&mut self) {
        while let Some(state) = self.stack.pop() {
            self.close_groups();
            self.state = state;
        }
        self.close_groups();
        let page = self.finish_page();
        self.pages.push(page);
    }

    fn save(&mut self) {
        self.stack.push(self.state);
        self.state.groups = 0;
    }

    fn restore(&mut self) {
        if let Some(state) = self.stack.pop() {
            self.close_groups();
            self.state = state;
        }
    }

    fn transform(&mut self, matrix: [f32; 6]) {
        self.state.ctm = mul(matrix, self.state.ctm);
    }

    fn set_fill(&mut self, color: Color) {
        self.state.fill = color;
    }

    fn move_to(&mut self, x: f32, y: f32) {
        self.path.cmd(b'M');
        self.point(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.path.cmd(b'L');
        self.point(x, y);
    }

    fn cubic_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x3: f32, y3: f32) {
        self.path.cmd(b'C');
        self.point(x1, y1);
        self.point(x2, y2);
        self.point(x3, y3);
    }

    fn close_path(&mut self) {
        self.path.cmd(b'Z');
    }

    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        let m = self.state.ctm;
        if m[1] == 0.0 && m[2] == 0.0 {
            // Still axis-aligned: the same corners, in the same order, with H and V.
            let (x0, y0) = (m[0] * x + m[4], m[3] * y + m[5]);
            let (x1, y1) = (m[0] * (x + w) + m[4], m[3] * (y + h) + m[5]);
            self.path.cmd(b'M');
            self.path.point(x0, y0, DOT);
            self.path.cmd(b'H');
            self.path.num(x1, DOT);
            self.path.cmd(b'V');
            self.path.num(y1, DOT);
            self.path.cmd(b'H');
            self.path.num(x0, DOT);
        } else {
            self.move_to(x, y);
            self.line_to(x + w, y);
            self.line_to(x + w, y + h);
            self.line_to(x, y + h);
        }
        self.path.cmd(b'Z');
    }

    fn fill(&mut self, rule: FillRule) {
        if self.path.is_empty() {
            return;
        }
        self.body.push_str("<path d=\"");
        self.body.push_str(&self.path.d);
        self.body.push('"');
        fill_attr(&mut self.body, self.state.fill);
        if rule == FillRule::EvenOdd {
            self.body.push_str(" fill-rule=\"evenodd\"");
        }
        self.body.push_str("/>\n");
        self.path.clear();
    }

    fn clip(&mut self, rule: FillRule) {
        let id = self.id();
        let p = &self.prefix;
        let _ = write!(self.defs, "<clipPath id=\"{p}c{id}\"><path d=\"{}\"", self.path.d);
        if rule == FillRule::EvenOdd {
            self.defs.push_str(" clip-rule=\"evenodd\"");
        }
        self.defs.push_str("/></clipPath>\n");
        let p = self.prefix.clone();
        self.open_group(format_args!("clip-path=\"url(#{p}c{id})\""));
        self.path.clear();
    }

    fn begin_reverse(&mut self) {
        self.save();
        self.open_group(format_args!("style=\"mix-blend-mode:difference\""));
        self.state.fill = Color::White;
    }

    fn end_reverse(&mut self) {
        self.restore();
    }

    fn begin_text(&mut self, stroke: Option<Stroke>) {
        self.text_stroke = stroke;
        if let Some(stroke) = stroke {
            self.save();
            let mut width = String::new();
            num(&mut width, stroke.width, DOT);
            let color = color_hex(stroke.color);
            self.open_group(format_args!("stroke=\"{color}\" stroke-width=\"{width}\" stroke-linejoin=\"round\""));
        }
    }

    fn glyphs(&mut self, run: &GlyphRun) {
        match run.glyphs {
            Glyphs::Flow { x, char_spacing, glyphs } => {
                let upem = run.face.units_per_em() as f32;
                let mut pen = x;
                for g in glyphs {
                    self.place_glyph(run, g.id, pen);
                    let advance = run.face.glyph_hor_advance(GlyphId(g.id)).unwrap_or(0) as f32 / upem;
                    pen += (advance + char_spacing) * run.size[0];
                }
            }
            Glyphs::Placed(glyphs) => {
                for g in glyphs {
                    self.place_glyph(run, g.id, g.x);
                }
            }
        }
    }

    fn end_text(&mut self) {
        if self.text_stroke.take().is_some() {
            self.restore();
        }
    }

    fn image_mask(&mut self, mask: ImageMask, [x, y, w, h]: [f32; 4], color: Color) {
        let index = self.image_uri(mask, color);
        self.body.push_str("<image x=\"");
        num(&mut self.body, x, DOT);
        self.body.push_str("\" y=\"");
        num(&mut self.body, y, DOT);
        self.body.push_str("\" width=\"");
        num(&mut self.body, w, DOT);
        self.body.push_str("\" height=\"");
        num(&mut self.body, h, DOT);
        self.body.push_str("\" preserveAspectRatio=\"none\" image-rendering=\"optimizeSpeed\" style=\"image-rendering:pixelated\"");
        transform_attr(&mut self.body, self.state.ctm);
        self.body.push_str(" xlink:href=\"");
        self.body.push_str(&self.images[index].2);
        self.body.push_str("\"/>\n");
    }
}
