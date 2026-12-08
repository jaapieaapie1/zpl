//! A test [`Surface`] that logs every call as one line of PDF-like operators, so tests can
//! check layout without a backend.

use std::fmt::Write;

use zpl_state_manager::{DrawInstruction, PageSetup};

use crate::{Color, Ctx, FillRule, FontKey, Fonts, GlyphRun, Glyphs, ImageMask, Stroke, Surface};

#[derive(Default)]
pub(crate) struct Recorder {
    pub out: String,
    pub reversed: bool,
}

fn n(v: f32) -> String {
    // No "-0".
    if v == 0.0 { "0".into() } else { v.to_string() }
}

fn font(key: FontKey) -> String {
    match key {
        FontKey::Builtin(id) => format!("/F{}", id as usize),
        FontKey::Custom(i) => format!("/C{i}"),
    }
}

impl Recorder {
    fn line(&mut self, nums: &[f32], op: &str) {
        for &v in nums {
            self.out.push_str(&n(v));
            self.out.push(' ');
        }
        self.out.push_str(op);
        self.out.push('\n');
    }
}

impl Surface for Recorder {
    fn begin_page(&mut self, page: &PageSetup) {
        self.line(&[page.width as f32, page.height as f32], "page");
    }
    fn end_page(&mut self) {
        self.line(&[], "endpage");
    }
    fn save(&mut self) {
        self.line(&[], "q");
    }
    fn restore(&mut self) {
        self.line(&[], "Q");
    }
    fn transform(&mut self, m: [f32; 6]) {
        self.line(&m, "cm");
    }
    fn set_fill(&mut self, color: Color) {
        self.line(&[color.gray()], "g");
    }
    fn move_to(&mut self, x: f32, y: f32) {
        self.line(&[x, y], "m");
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.line(&[x, y], "l");
    }
    fn cubic_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x3: f32, y3: f32) {
        self.line(&[x1, y1, x2, y2, x3, y3], "c");
    }
    fn close_path(&mut self) {
        self.line(&[], "h");
    }
    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32) {
        self.line(&[x, y, w, h], "re");
    }
    fn fill(&mut self, rule: FillRule) {
        self.line(&[], if rule == FillRule::NonZero { "f" } else { "f*" });
    }
    fn clip(&mut self, rule: FillRule) {
        self.line(&[], if rule == FillRule::NonZero { "W n" } else { "W* n" });
    }
    fn begin_reverse(&mut self) {
        self.reversed = true;
        self.line(&[], "reverse");
    }
    fn end_reverse(&mut self) {
        self.line(&[], "endreverse");
    }
    fn begin_text(&mut self, stroke: Option<Stroke>) {
        self.line(&[], "BT");
        if let Some(s) = stroke {
            self.line(&[s.width, s.color.gray()], "stroke");
        }
    }
    fn glyphs(&mut self, run: &GlyphRun) {
        let f = font(run.font);
        self.out.push_str(&f);
        self.out.push_str(" 1 Tf\n");
        let [sx, sy] = run.size;
        match run.glyphs {
            Glyphs::Flow { x, char_spacing, glyphs } => {
                if char_spacing != 0.0 {
                    self.line(&[char_spacing], "Tc");
                }
                self.line(&[sx, 0.0, 0.0, -sy, x, run.baseline], "Tm");
                let ids: Vec<String> = glyphs.iter().map(|g| format!("{:04x}", g.id)).collect();
                let _ = writeln!(self.out, "<{}> Tj", ids.join(" "));
            }
            Glyphs::Placed(glyphs) => {
                self.line(&[sx, 0.0, 0.0, -sy, glyphs[0].x, run.baseline], "Tm");
                let ids: Vec<String> = glyphs.iter().map(|g| format!("{}:{:04x}", n(g.x), g.id)).collect();
                let _ = writeln!(self.out, "[{}] TJ", ids.join(" "));
            }
        }
    }
    fn end_text(&mut self) {
        self.line(&[], "ET");
    }
    fn image_mask(&mut self, mask: ImageMask, rect: [f32; 4], color: Color) {
        let _ = writeln!(self.out, "{}x{} {} {} {} {} {} Do", mask.width, mask.height, n(rect[0]), n(rect[1]), n(rect[2]), n(rect[3]), n(color.gray()));
    }
}

/// The calls drawing `instructions` (as with no page set up) on an 8 dots/mm printer.
pub(crate) fn ops(instructions: &[&DrawInstruction]) -> String {
    record(|ctx| instructions.iter().for_each(|i| crate::draw(ctx, i))).0
}

/// Runs `f` on a context drawing into a fresh recorder; returns the log and whether a
/// reverse group was opened.
pub(crate) fn record(f: impl FnOnce(&mut Ctx<Recorder>)) -> (String, bool) {
    let mut surface = Recorder::default();
    let mut fonts = Fonts::default();
    f(&mut Ctx { surface: &mut surface, fonts: &mut fonts, ink: Color::Black, dpmm: zpl_state_manager::DEFAULT_DPMM });
    (surface.out, surface.reversed)
}
