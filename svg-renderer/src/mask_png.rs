//! ^GF masks as 1-bit indexed PNGs, byte for byte what the `png` crate (0.18) writes for
//! them with `Compression::Fast`: adaptive row filters, fdeflate's fast mode fed one row at a
//! time, and stored blocks instead when those come out smaller. Doing it here lets rows
//! repeated from the row above, common in ^GF graphics, skip the four trial filters.

use std::io::Cursor;

use fdeflate::{Compressor, StoredOnlyCompressor};
use vector_layout::ImageMask;

const SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const MAX_IDAT_LEN: usize = (u32::MAX >> 1) as usize;

const SUB: u8 = 1;
const UP: u8 = 2;
const AVG: u8 = 3;
const PAETH: u8 = 4;

/// `mask` with palette entry 0 (unset bits) transparent and entry 1 (set bits) grey level
/// `ink`. ^GF rows are already PNG's 1-bit row format (MSB first, whole bytes).
pub(crate) fn encode(mask: &ImageMask, ink: u8) -> Vec<u8> {
    assert!(mask.width > 0 && mask.height > 0, "PNG header for a valid size");
    let row_len = mask.width.div_ceil(8) as usize;
    assert_eq!(mask.data.len(), row_len * mask.height as usize, "mask data is height rows of width / 8 bytes");
    let zlib = compress(&mask.data, row_len);

    let mut png = Vec::with_capacity(SIGNATURE.len() + 5 * 12 + 13 + 6 + 1 + zlib.len());
    png.extend_from_slice(&SIGNATURE);
    let mut ihdr = [0; 13];
    ihdr[..4].copy_from_slice(&mask.width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&mask.height.to_be_bytes());
    ihdr[8] = 1;
    ihdr[9] = 3;
    chunk(&mut png, b"IHDR", &ihdr);
    chunk(&mut png, b"PLTE", &[!ink, !ink, !ink, ink, ink, ink]);
    chunk(&mut png, b"tRNS", &[0]);
    for idat in zlib.chunks(MAX_IDAT_LEN) {
        chunk(&mut png, b"IDAT", idat);
    }
    chunk(&mut png, b"IEND", &[]);
    png
}

fn chunk(png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    png.extend_from_slice(&(data.len() as u32).to_be_bytes());
    png.extend_from_slice(kind);
    png.extend_from_slice(data);
    let mut crc = crc32fast::Hasher::new();
    crc.update(kind);
    crc.update(data);
    png.extend_from_slice(&crc.finalize().to_be_bytes());
}

fn compress(data: &[u8], row_len: usize) -> Vec<u8> {
    let mut compressor = Compressor::new(Vec::with_capacity(data.len() / 4 + 64)).expect("writing to a Vec");
    let mut row = vec![0; row_len + 1];
    let zeros = vec![0; row_len];
    let mut prev = zeros.as_slice();
    for line in data.chunks(row_len) {
        row[0] = filter(prev, line, &mut row[1..]);
        compressor.write_data(&row).expect("writing to a Vec");
        prev = line;
    }
    let compressed = compressor.finish().expect("writing to a Vec");

    let rows = data.len() / row_len;
    if compressed.len() <= StoredOnlyCompressor::<()>::compressed_size(data.len() + rows) {
        return compressed;
    }
    let mut stored = StoredOnlyCompressor::new(Cursor::new(Vec::new())).expect("writing to a Vec");
    for line in data.chunks(row_len) {
        stored.write_data(&[0]).expect("writing to a Vec");
        stored.write_data(line).expect("writing to a Vec");
    }
    stored.finish().expect("writing to a Vec").into_inner()
}

/// Writes `cur` filtered against `prev` into `out` with the filter of the smallest sum of
/// absolute residuals, the last of Sub, Up, Avg and Paeth on a tie, and returns its type.
/// A row equal to the one above is all zeros under both Up and Paeth, so Paeth.
fn filter(prev: &[u8], cur: &[u8], out: &mut [u8]) -> u8 {
    if cur == prev {
        out.fill(0);
        return PAETH;
    }
    let mut best = (SUB, u64::MAX);
    for kind in [SUB, UP, AVG, PAETH] {
        apply(kind, prev, cur, out);
        let cost = cost(out);
        if cost <= best.1 {
            best = (kind, cost);
        }
    }
    if best.0 != PAETH {
        apply(best.0, prev, cur, out);
    }
    best.0
}

/// The sum of `|r as i8|`, in u16 lanes over runs short enough not to overflow them.
fn cost(residuals: &[u8]) -> u64 {
    residuals
        .chunks(256)
        .map(|run| u64::from(run.iter().map(|&r| u16::from((r as i8).unsigned_abs())).sum::<u16>()))
        .sum()
}

fn apply(kind: u8, prev: &[u8], cur: &[u8], out: &mut [u8]) {
    match kind {
        SUB => residuals(prev, cur, out, sub),
        UP => residuals(prev, cur, out, up),
        AVG => residuals(prev, cur, out, avg),
        _ => residuals(prev, cur, out, paeth),
    }
}

/// Each byte of `cur` minus `predict(left, above, upper left)`, bytes before the row being 0.
fn residuals(prev: &[u8], cur: &[u8], out: &mut [u8], predict: impl Fn(u8, u8, u8) -> u8) {
    let n = cur.len();
    out[0] = cur[0].wrapping_sub(predict(0, prev[0], 0));
    let neighbours = cur[1..].iter().zip(&cur[..n - 1]).zip(&prev[1..]).zip(&prev[..n - 1]);
    for (o, (((&x, &a), &b), &c)) in out[1..].iter_mut().zip(neighbours) {
        *o = x.wrapping_sub(predict(a, b, c));
    }
}

fn sub(a: u8, _: u8, _: u8) -> u8 {
    a
}

fn up(_: u8, b: u8, _: u8) -> u8 {
    b
}

fn avg(a: u8, b: u8, _: u8) -> u8 {
    ((u16::from(a) + u16::from(b)) / 2) as u8
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let (pa, pb, pc) = ((p - i16::from(a)).abs(), (p - i16::from(b)).abs(), (p - i16::from(c)).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(mask: &ImageMask, ink: u8) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, mask.width, mask.height);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::One);
        encoder.set_palette(vec![0xff - ink, 0xff - ink, 0xff - ink, ink, ink, ink]);
        encoder.set_trns(vec![0]);
        encoder.set_filter(png::Filter::NoFilter);
        encoder.set_compression(png::Compression::Fast);
        encoder.write_header().unwrap().write_image_data(&mask.data).unwrap();
        out
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn random_mask(rng: &mut Rng) -> ImageMask {
        let row_len = 1 + rng.below(80) as usize;
        let height = 1 + rng.below(120) as usize;
        let density = rng.below(5);
        let mut data = Vec::with_capacity(row_len * height);
        for y in 0..height {
            if y > 0 && rng.below(3) == 0 {
                data.extend_from_within((y - 1) * row_len..y * row_len);
                continue;
            }
            for _ in 0..row_len {
                let byte = match density {
                    0 => 0,
                    1 => (rng.below(8) == 0) as u8 * rng.next() as u8,
                    2 => [0x00, 0xff, 0x0f, 0xf0][rng.below(4) as usize],
                    3 => 0xff,
                    _ => rng.next() as u8,
                };
                data.push(byte);
            }
        }
        ImageMask { width: row_len as u32 * 8, height: height as u32, data }
    }

    #[test]
    fn matches_png_crate() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..3000 {
            let mask = random_mask(&mut rng);
            for ink in [0, 0xff] {
                assert_eq!(encode(&mask, ink), reference(&mask, ink), "{mask:?}");
            }
        }
    }

    #[test]
    fn falls_back_to_stored_blocks() {
        let mut rng = Rng(1);
        let data: Vec<u8> = (0..64 * 64).map(|_| rng.next() as u8).collect();
        let mask = ImageMask { width: 64 * 8, height: 64, data };
        let png = encode(&mask, 0);
        assert_eq!(png, reference(&mask, 0));
        let idat = png.windows(4).position(|w| w == b"IDAT").unwrap();
        assert_eq!(png[idat + 4..idat + 7], [0x78, 0x01, 1]);
    }
}
