use crate::{Ctx, Surface};
use zpl_state_manager::DrawInstruction;

/// A ^GF bitmap: `height` rows of `width / 8` bytes each, MSB first, where a set bit means
/// a black dot (ZPL semantics).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageMask {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl ImageMask {
    /// Build a mask from decoded ^GF data. A trailing partial row is zero-padded so
    /// no data is lost. Returns `None` when there is nothing to draw.
    pub fn from_rows(bytes_per_row: u32, data: &[u8]) -> Option<Self> {
        if bytes_per_row == 0 || data.is_empty() {
            return None;
        }
        let bpr = bytes_per_row as usize;
        let height = data.len().div_ceil(bpr);
        let mut rows = data.to_vec();
        rows.resize(height * bpr, 0);
        Some(Self { width: bytes_per_row * 8, height: height as u32, data: rows })
    }
}

pub(crate) fn render<S: Surface>(ctx: &mut Ctx<S>, instruction: &DrawInstruction) {
    let DrawInstruction::DrawGraphicField { x, y, bytes_per_row, data, magnification_x, magnification_y } = instruction
    else {
        return;
    };
    let Some(mask) = ImageMask::from_rows(*bytes_per_row, data) else {
        return;
    };
    let w = (mask.width * magnification_x) as f32;
    let h = (mask.height * magnification_y) as f32;
    ctx.surface.image_mask(mask, [*x as f32, *y as f32, w, h], ctx.ink);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pads_partial_rows() {
        let m = ImageMask::from_rows(2, &[0xFF, 0x00, 0x80]).unwrap();
        assert_eq!((m.width, m.height), (16, 2));
        assert_eq!(m.data, vec![0xFF, 0x00, 0x80, 0x00]);
    }

    #[test]
    fn empty_is_none() {
        assert!(ImageMask::from_rows(0, &[1, 2]).is_none());
        assert!(ImageMask::from_rows(4, &[]).is_none());
    }

    #[test]
    fn magnifies_and_inverts_under_reverse() {
        let gf = DrawInstruction::DrawGraphicField {
            x: 10, y: 20, bytes_per_row: 1, data: vec![0xAA, 0x55].into(), magnification_x: 3, magnification_y: 2,
        };
        assert_eq!(crate::record::ops(&[&gf]), "8x2 10 20 24 4 0 Do\n");
        let reversed = DrawInstruction::Reverse(Box::new(gf));
        assert!(crate::record::ops(&[&reversed]).contains("8x2 10 20 24 4 1 Do\n"));
    }
}
