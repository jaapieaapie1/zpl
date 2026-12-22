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

/// Widest row a bitmap keeps, in bytes: 65536 dots, twice the widest ^PW (32000 dots) so
/// that nothing within reach of the page (also after a negative ^LS) is cut.
const MAX_BYTES_PER_ROW: usize = 8192;

impl ImageMask {
    /// Build a mask from decoded ^GF data. A trailing partial row is zero-padded so
    /// no data is lost. Returns `None` when there is nothing to draw. Rows wider than
    /// `MAX_BYTES_PER_ROW` are clipped to that: their rest lies past any page, and the
    /// allocation never exceeds `data.len() + MAX_BYTES_PER_ROW`, whatever `bytes_per_row`.
    pub fn from_rows(bytes_per_row: u32, data: &[u8]) -> Option<Self> {
        if bytes_per_row == 0 || data.is_empty() {
            return None;
        }
        let bpr = bytes_per_row as usize;
        let height = data.len().div_ceil(bpr);
        let rows = if bpr <= MAX_BYTES_PER_ROW {
            let mut rows = Vec::with_capacity(height * bpr);
            rows.extend_from_slice(data);
            rows.resize(height * bpr, 0);
            rows
        } else {
            let mut rows = Vec::with_capacity(height * MAX_BYTES_PER_ROW);
            for row in data.chunks(bpr) {
                let kept = &row[..row.len().min(MAX_BYTES_PER_ROW)];
                rows.extend_from_slice(kept);
                rows.resize(rows.len() + MAX_BYTES_PER_ROW - kept.len(), 0);
            }
            rows
        };
        let bpr = bpr.min(MAX_BYTES_PER_ROW) as u32;
        Some(Self { width: bpr * 8, height: height as u32, data: rows })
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
    // In f32: a large magnification must not overflow.
    let w = mask.width as f32 * *magnification_x as f32;
    let h = mask.height as f32 * *magnification_y as f32;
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
    fn huge_rows_are_clipped_not_allocated() {
        // One data byte claiming a 4-GB row: kept as one clipped row.
        let m = ImageMask::from_rows(u32::MAX, &[0xFF]).unwrap();
        assert_eq!((m.width, m.height), (MAX_BYTES_PER_ROW as u32 * 8, 1));
        assert_eq!(m.data.len(), MAX_BYTES_PER_ROW);
        assert_eq!(m.data[0], 0xFF);
        // Rows just over the limit keep their first MAX_BYTES_PER_ROW bytes each.
        let bpr = MAX_BYTES_PER_ROW + 2;
        let data: Vec<u8> = (0..bpr * 2 + 1).map(|i| (i % 251) as u8).collect();
        let m = ImageMask::from_rows(bpr as u32, &data).unwrap();
        assert_eq!(m.height, 3);
        assert_eq!(&m.data[..MAX_BYTES_PER_ROW], &data[..MAX_BYTES_PER_ROW]);
        assert_eq!(&m.data[MAX_BYTES_PER_ROW..2 * MAX_BYTES_PER_ROW], &data[bpr..bpr + MAX_BYTES_PER_ROW]);
        assert_eq!(m.data[2 * MAX_BYTES_PER_ROW], data[2 * bpr]);
        assert!(m.data[2 * MAX_BYTES_PER_ROW + 1..].iter().all(|&b| b == 0));
        // At the limit nothing changes.
        let m = ImageMask::from_rows(MAX_BYTES_PER_ROW as u32, &[1, 2]).unwrap();
        assert_eq!((m.width, m.data.len()), (MAX_BYTES_PER_ROW as u32 * 8, MAX_BYTES_PER_ROW));
    }

    #[test]
    fn large_magnification_does_not_overflow() {
        let gf = DrawInstruction::DrawGraphicField {
            x: 0, y: 0, bytes_per_row: 1, data: vec![0xFF].into(), magnification_x: u32::MAX, magnification_y: u32::MAX,
        };
        crate::record::ops(&[&gf]);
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
