//! Backend-agnostic vector layout of ZPL draw instructions.
//!
//! Text becomes glyph runs of real font glyphs, boxes/lines/circles and barcode bars/QR
//! modules filled paths, and ^GF graphics 1-bit image masks, all drawn through a [`Surface`]
//! in printer dots (origin top-left, y down). Backends (PDF, SVG) only map those calls to
//! their format; every placement decision is made here, so they render alike.

use zpl_parser::command::LineColor;
use zpl_state_manager::{DrawInstruction, PageSetup};

mod barcodes;
mod fonts;
mod graphic;
mod matrix;
#[cfg(test)]
mod record;
mod shapes;
mod surface;
mod symbols;
mod text;

pub use fonts::{BUILTIN_FONTS, FontId, FontKey, Fonts};
pub use graphic::ImageMask;
pub use surface::{Color, FillRule, Glyph, GlyphRun, Glyphs, PlacedGlyph, Stroke, Surface};

/// Rendering state shared by all element modules.
pub(crate) struct Ctx<'a, S> {
    pub surface: &'a mut S,
    /// Shared by all pages of a document, so a downloaded font is parsed once.
    pub fonts: &'a mut Fonts,
    /// What prints black: white inside a reverse (^FR) element, where white under the
    /// Difference blend mode inverts what is underneath.
    pub ink: Color,
    /// Printer resolution of the current page, for the bitmap font matrices and MaxiCode.
    pub dpmm: u32,
}

impl<S: Surface> Ctx<'_, S> {
    /// Fill colour for a ZPL line color, honouring reverse printing.
    pub fn color(&self, color: LineColor) -> Color {
        match color {
            LineColor::Black => self.ink,
            LineColor::White => self.ink.inverse(),
        }
    }
}

/// Draws one label as a page: ^PO / ^PM, the label stock and every instruction.
pub fn render_page<S: Surface>(surface: &mut S, fonts: &mut Fonts, setup: &PageSetup, instructions: &[DrawInstruction]) {
    let (w, h) = (setup.width as f32, setup.height as f32);
    surface.begin_page(setup);
    // ^PM mirrors left-right, ^POI turns the label upside down; both flips cancel x.
    match (setup.inverted, setup.mirrored) {
        (false, false) => {}
        (false, true) => surface.transform([-1.0, 0.0, 0.0, 1.0, w, 0.0]),
        (true, false) => surface.transform([-1.0, 0.0, 0.0, -1.0, w, h]),
        (true, true) => surface.transform([1.0, 0.0, 0.0, -1.0, 0.0, h]),
    }

    // Opaque white label stock, so ^FR (Difference blend) inverts against white rather than
    // a transparent backdrop, where it would just paint white.
    surface.set_fill(Color::White);
    surface.rect(0.0, 0.0, w, h);
    surface.fill(FillRule::NonZero);
    surface.set_fill(Color::Black);

    let mut ctx = Ctx { surface, fonts, ink: Color::Black, dpmm: setup.dpmm };
    for instruction in instructions {
        draw(&mut ctx, instruction);
    }
    ctx.surface.end_page();
}

/// Draws one instruction into the current page of `surface`, for a `dpmm` printer.
pub fn render_instruction<S: Surface>(surface: &mut S, fonts: &mut Fonts, dpmm: u32, instruction: &DrawInstruction) {
    draw(&mut Ctx { surface, fonts, ink: Color::Black, dpmm }, instruction);
}

fn draw<S: Surface>(ctx: &mut Ctx<S>, instruction: &DrawInstruction) {
    match instruction {
        DrawInstruction::DrawText { .. } => text::render(ctx, instruction),
        DrawInstruction::DrawBarcode { .. }
        | DrawInstruction::DrawLinear { .. }
        | DrawInstruction::DrawQrCode { .. }
        | DrawInstruction::DrawDataMatrix { .. }
        | DrawInstruction::DrawPdf417 { .. }
        | DrawInstruction::DrawAztec { .. } => barcodes::render(ctx, instruction),
        DrawInstruction::DrawBox { .. }
        | DrawInstruction::DrawCircle { .. }
        | DrawInstruction::DrawEllipse { .. }
        | DrawInstruction::DrawDiagonalLine { .. } => shapes::render(ctx, instruction),
        DrawInstruction::DrawGraphicField { .. } => graphic::render(ctx, instruction),
        DrawInstruction::DrawSymbol { .. } => symbols::render(ctx, instruction),
        DrawInstruction::Reverse(inner) => {
            ctx.surface.begin_reverse();
            let ink = std::mem::replace(&mut ctx.ink, Color::White);
            draw(ctx, inner);
            ctx.ink = ink;
            ctx.surface.end_reverse();
        }
    }
}
