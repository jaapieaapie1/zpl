//! Rendered labels as 8-bit greyscale PNGs. Everything the renderer draws is grey (R == G ==
//! B), so one byte per pixel decodes to the same RGB as the three the image crate would write,
//! with a third of the filtering and deflating.
//!
//! Every row uses the Paeth filter instead of the `png` crate's adaptive choice of four (on
//! labels that alone costs a few percent of file size): where a row equals the one above,
//! Paeth (like Up) leaves only zeros, so a row only has to be converted, checked and filtered
//! where it differs from the row above, usually a short span, and repeated rows not at all.
//! [`Deflate`] then takes the zeros around the span as a count. Stored blocks are written
//! instead when those come out smaller, as `png` does.

use std::io::Cursor;

use fdeflate::StoredOnlyCompressor;
use image::RgbImage;

use crate::deflate::Deflate;

const SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const MAX_IDAT_LEN: usize = (u32::MAX >> 1) as usize;

const PAETH: u8 = 4;

/// `image` as a greyscale PNG, or `None` when some pixel is not grey (debug overlays) or the
/// image is empty, for the caller to write it as RGB instead.
pub(crate) fn encode_grey(image: &RgbImage) -> Option<Vec<u8>> {
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    let zlib = compress(image)?;

    let mut png = Vec::with_capacity(SIGNATURE.len() + 3 * 12 + 13 + zlib.len());
    png.extend_from_slice(&SIGNATURE);
    let mut ihdr = [0; 13];
    ihdr[..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8;
    chunk(&mut png, b"IHDR", &ihdr);
    for idat in zlib.chunks(MAX_IDAT_LEN) {
        chunk(&mut png, b"IDAT", idat);
    }
    chunk(&mut png, b"IEND", &[]);
    Some(png)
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

/// The zlib stream of `image`'s Paeth filtered grey rows, or `None` at the first pixel that
/// is not grey.
fn compress(image: &RgbImage) -> Option<Vec<u8>> {
    let width = image.width() as usize;
    let height = image.height() as usize;
    let rows = || image.as_raw().chunks_exact(width * 3);
    let mut deflate = Deflate::new();
    // Grey rows with a 0 in front, the left neighbour of the first pixel. The row above the
    // first is all 0, so the first row differs from it everywhere.
    let mut prev = vec![0; width + 1];
    let mut cur = vec![0; width + 1];
    let mut residuals = vec![0; width];
    let mut above: Option<&[u8]> = None;
    for rgb in rows() {
        deflate.bytes(&[PAETH]);
        let (start, end) = match above {
            None => (0, width),
            Some(above) => match changed(above, rgb) {
                Some((first, last)) => (first / 3, last / 3 + 1),
                None => {
                    deflate.zeros(width);
                    continue;
                }
            },
        };
        cur.copy_from_slice(&prev);
        if !to_grey(&rgb[start * 3..end * 3], &mut cur[1 + start..1 + end]) {
            return None;
        }
        // The pixel after the span has a new left neighbour.
        let end = (end + 1).min(width);
        paeth(&prev[start..end + 1], &cur[start..end + 1], &mut residuals[start..end]);
        deflate.zeros(start);
        deflate.bytes(&residuals[start..end]);
        deflate.zeros(width - end);
        std::mem::swap(&mut prev, &mut cur);
        above = Some(rgb);
    }
    let compressed = deflate.finish();

    if compressed.len() <= StoredOnlyCompressor::<()>::compressed_size((width + 1) * height) {
        return Some(compressed);
    }
    let mut stored = StoredOnlyCompressor::new(Cursor::new(Vec::new())).expect("writing to a Vec");
    for rgb in rows() {
        to_grey(rgb, &mut cur[1..]);
        stored.write_data(&[0]).expect("writing to a Vec");
        stored.write_data(&cur[1..]).expect("writing to a Vec");
    }
    Some(stored.finish().expect("writing to a Vec").into_inner())
}

/// The indices of the first and last bytes where `a` and `b` differ, or `None` if they are
/// equal. Most rows are equal, which `==` (memcmp) tells fastest; otherwise each end is found
/// 64 bytes at a time, then 16 at a time within those.
fn changed(a: &[u8], b: &[u8]) -> Option<(usize, usize)> {
    const BLOCK: usize = 64;
    const WORD: usize = 16;
    if a == b {
        return None;
    }
    let n = a.len();
    let word = |i: usize| {
        u128::from_le_bytes(a[i..i + WORD].try_into().unwrap()) ^ u128::from_le_bytes(b[i..i + WORD].try_into().unwrap())
    };
    let same = |(x, y): &(&[u8], &[u8])| x == y;

    let mut first = a.chunks(BLOCK).zip(b.chunks(BLOCK)).take_while(same).count() * BLOCK;
    while first + WORD <= n {
        let x = word(first);
        if x != 0 {
            first += x.trailing_zeros() as usize / 8;
            break;
        }
        first += WORD;
    }
    first += a[first..].iter().zip(&b[first..]).position(|(x, y)| x != y)?;

    let mut end = n - a.rchunks_exact(BLOCK).zip(b.rchunks_exact(BLOCK)).take_while(same).count() * BLOCK;
    while end >= WORD {
        let x = word(end - WORD);
        if x != 0 {
            return Some((first, end - 1 - x.leading_zeros() as usize / 8));
        }
        end -= WORD;
    }
    let last = a[..end].iter().zip(&b[..end]).rposition(|(x, y)| x != y)?;
    Some((first, last))
}

/// Writes the grey levels of `rgb` to `grey`, and whether every pixel was grey. Eight pixels
/// at a time in three u64s, as x86-64's baseline SSE2 has no byte shuffle and vectorized this
/// took a load per byte. A pixel is grey when red equals green and green equals blue, so
/// each byte is compared with the next one except across pixels; then each of its three
/// bytes is the level, so it is taken from whichever one shift moves into place.
fn to_grey(rgb: &[u8], grey: &mut [u8]) -> bool {
    // Byte i of the 24 is compared with byte i + 1 where i % 3 != 2.
    const SAME: [u64; 3] = [0xFFFF_00FF_FF00_FFFF, 0xFF00_FFFF_00FF_FF00, 0x00FF_FF00_FFFF_00FF];
    let mut colour = 0;
    let (greys, grey_tail) = grey.as_chunks_mut::<8>();
    let (pixels, pixel_tail) = rgb.as_chunks::<24>();
    for (g, px) in greys.iter_mut().zip(pixels) {
        let word = |i: usize| u64::from_le_bytes(px[i * 8..i * 8 + 8].try_into().unwrap());
        let (w0, w1, w2) = (word(0), word(1), word(2));
        colour |= ((w0 ^ ((w0 >> 8) | (w1 << 56))) & SAME[0])
            | ((w1 ^ ((w1 >> 8) | (w2 << 56))) & SAME[1])
            | ((w2 ^ (w2 >> 8)) & SAME[2]);
        let levels = (w0 & 0xFF)
            | ((w0 >> 16) & 0xFF << 8)
            | ((w0 >> 32) & 0xFF << 16)
            | ((w1 << 16) & 0xFF << 24)
            | (w1 & 0xFF << 32)
            | ((w1 >> 16) & 0xFF << 40)
            | ((w2 << 32) & 0xFF << 48)
            | ((w2 << 16) & 0xFF << 56);
        *g = levels.to_le_bytes();
    }
    colour == 0 && to_grey_tail(pixel_tail, grey_tail)
}

/// [`to_grey`] a pixel at a time, for the last few of a row.
fn to_grey_tail(rgb: &[u8], grey: &mut [u8]) -> bool {
    let mut colour = 0;
    for (g, px) in grey.iter_mut().zip(rgb.as_chunks::<3>().0) {
        *g = px[0];
        colour |= (px[0] ^ px[1]) | (px[0] ^ px[2]);
    }
    colour == 0
}

/// Paeth residuals of `cur[1..]` against `prev[1..]`, `cur[0]` and `prev[0]` being the
/// pixels to the left of the first.
fn paeth(prev: &[u8], cur: &[u8], out: &mut [u8]) {
    let neighbours = cur[1..].iter().zip(&cur[..cur.len() - 1]).zip(&prev[1..]).zip(&prev[..prev.len() - 1]);
    for (o, (((&x, &a), &b), &c)) in out.iter_mut().zip(neighbours) {
        *o = x.wrapping_sub(predict(a, b, c));
    }
}

fn predict(a: u8, b: u8, c: u8) -> u8 {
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
    use image::Rgb;

    fn decode(png: &[u8]) -> RgbImage {
        let decoded = image::load_from_memory_with_format(png, image::ImageFormat::Png).unwrap();
        assert_eq!(decoded.color(), image::ColorType::L8);
        decoded.to_rgb8()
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

    /// Rows repeated from the one above, or changed over a random span.
    fn random_grey(rng: &mut Rng) -> RgbImage {
        let width = 1 + rng.below(100) as u32;
        let height = 1 + rng.below(60) as u32;
        let mut image = RgbImage::from_pixel(width, height, Rgb([255; 3]));
        for y in 0..height {
            if y > 0 {
                for x in 0..width {
                    let above = *image.get_pixel(x, y - 1);
                    image.put_pixel(x, y, above);
                }
            }
            if rng.below(3) == 0 {
                continue;
            }
            let start = rng.below(u64::from(width)) as u32;
            let end = start + 1 + rng.below(u64::from(width - start)) as u32;
            for x in start..end {
                let level = match rng.below(4) {
                    0 => 255,
                    1 => 0,
                    _ => rng.next() as u8,
                };
                image.put_pixel(x, y, Rgb([level; 3]));
            }
        }
        image
    }

    #[test]
    fn round_trips() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..3000 {
            let image = random_grey(&mut rng);
            assert_eq!(decode(&encode_grey(&image).unwrap()), image, "{:?}", image.dimensions());
        }
    }

    #[test]
    fn falls_back_to_stored_blocks() {
        let mut rng = Rng(1);
        let image = RgbImage::from_fn(300, 64, |_, _| Rgb([rng.next() as u8; 3]));
        let png = encode_grey(&image).unwrap();
        assert_eq!(decode(&png), image);
        let idat = png.windows(4).position(|w| w == b"IDAT").unwrap();
        assert_eq!(png[idat + 4..idat + 7], [0x78, 0x01, 1]);
    }

    #[test]
    fn finds_changed_span() {
        let a = [7u8; 70];
        assert_eq!(changed(&a, &a), None);
        for first in 0..70 {
            for last in first..70 {
                let mut b = a;
                b[first] = 0;
                b[last] = 0;
                assert_eq!(changed(&a, &b), Some((first, last)));
            }
        }
    }

    #[test]
    fn colour_is_left_to_rgb() {
        let grey = RgbImage::from_fn(19, 4, |x, y| Rgb([(x * 13 + y) as u8; 3]));
        assert_eq!(decode(&encode_grey(&grey).unwrap()), grey);
        for y in 0..4 {
            for x in 0..19 {
                for channel in 0..3 {
                    let mut image = grey.clone();
                    image.get_pixel_mut(x, y)[channel] ^= 1;
                    assert!(encode_grey(&image).is_none(), "{x} {y} {channel}");
                }
            }
        }
        assert!(encode_grey(&RgbImage::new(0, 5)).is_none());
    }
}
