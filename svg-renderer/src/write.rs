//! Compact, deterministic SVG number and path-data formatting.

/// Writes `v` rounded to `decimals` places, without trailing zeros or "-0".
pub(crate) fn num(out: &mut String, v: f32, decimals: u32) {
    fixed(out, scaled(v, decimals), decimals);
}

/// Writes an id number.
pub(crate) fn int(out: &mut String, n: u32) {
    fixed(out, n.into(), 0);
}

/// `v` in units of `10^-decimals`, rounded half away from zero.
fn scaled(v: f32, decimals: u32) -> i64 {
    round(v as f64 * 10i64.pow(decimals) as f64)
}

/// `x.round() as i64` without a libm call. The truncation saturates like that cast, and
/// `x - t` is exact: it is `x` itself below 1, and a Sterbenz subtraction above it.
fn round(x: f64) -> i64 {
    let t = x as i64;
    let frac = x - t as f64;
    if frac >= 0.5 {
        t.saturating_add(1)
    } else if frac <= -0.5 {
        t.saturating_sub(1)
    } else {
        t
    }
}

/// Writes `n / 10^decimals` without trailing zeros.
fn fixed(out: &mut String, n: i64, decimals: u32) {
    let mut buf = [0u8; 24];
    let mut i = buf.len();
    let mut m = n.unsigned_abs();
    let mut frac_digits = decimals;
    while frac_digits > 0 && m.is_multiple_of(10) {
        m /= 10;
        frac_digits -= 1;
    }
    if frac_digits > 0 {
        for _ in 0..frac_digits {
            i -= 1;
            buf[i] = b'0' + (m % 10) as u8;
            m /= 10;
        }
        i -= 1;
        buf[i] = b'.';
    }
    loop {
        i -= 1;
        buf[i] = b'0' + (m % 10) as u8;
        m /= 10;
        if m == 0 {
            break;
        }
    }
    if n < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    out.extend(buf[i..].iter().map(|&b| b as char));
}

/// Decimals of coordinates in dots: a thousandth of a dot is far below what any printer
/// resolves.
pub(crate) const DOT: u32 = 3;
/// Decimals of the linear part of a glyph placement, which scales font units (thousands
/// per em) down to dots, so it needs more digits than a coordinate.
pub(crate) const SCALE: u32 = 6;

/// SVG path data being built: absolute commands, a repeated command letter left out.
#[derive(Default)]
pub(crate) struct PathData {
    pub d: String,
    last: u8,
    /// No separator is needed before the next number.
    after_letter: bool,
}

impl PathData {
    pub fn is_empty(&self) -> bool {
        self.d.is_empty()
    }

    pub fn clear(&mut self) {
        self.d.clear();
        self.last = 0;
    }

    /// Starts command `letter`. A repeated `M` would be read as `L`, and `Z` takes no
    /// numbers, so those are always written.
    pub fn cmd(&mut self, letter: u8) {
        if letter != self.last || letter == b'M' || letter == b'Z' {
            self.d.push(letter as char);
            self.after_letter = true;
        }
        self.last = letter;
    }

    /// Writes one number of the current command, separated from the previous one by a
    /// space unless its minus sign does that.
    pub fn num(&mut self, v: f32, decimals: u32) {
        let n = scaled(v, decimals);
        if !self.after_letter && n >= 0 {
            self.d.push(' ');
        }
        fixed(&mut self.d, n, decimals);
        self.after_letter = false;
    }

    pub fn point(&mut self, x: f32, y: f32, decimals: u32) {
        self.num(x, decimals);
        self.num(y, decimals);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(v: f32, decimals: u32) -> String {
        let mut s = String::new();
        num(&mut s, v, decimals);
        s
    }

    #[test]
    fn numbers_are_compact() {
        assert_eq!(n(0.0, 3), "0");
        assert_eq!(n(-0.0001, 3), "0");
        assert_eq!(n(12.0, 3), "12");
        assert_eq!(n(-1.5, 3), "-1.5");
        assert_eq!(n(0.1, 3), "0.1");
        assert_eq!(n(2.0006, 3), "2.001");
        assert_eq!(n(0.014648, 6), "0.014648");
        assert_eq!(n(1.06, 1), "1.1");
    }

    fn n_fmt(v: f32, decimals: u32) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let scale = 10i64.pow(decimals);
        let mut n = (v as f64 * scale as f64).round() as i64;
        if n == 0 {
            return "0".into();
        }
        if n < 0 {
            out.push('-');
            n = -n;
        }
        let (int, mut frac) = (n / scale, n % scale);
        let _ = write!(out, "{int}");
        if frac != 0 {
            let mut digits = decimals as usize;
            while frac % 10 == 0 {
                frac /= 10;
                digits -= 1;
            }
            let _ = write!(out, ".{frac:0digits$}");
        }
        out
    }

    fn samples() -> impl Iterator<Item = f32> {
        let special = [
            0.0, -0.0, 0.5, -0.5, 1.5, -1.5, 2.5, -2.5, 0.0005, -0.0005, 0.0015, -0.0015, 0.4999999,
            -0.4999999, 1e-9, -1e-9, 1e9, -1e9, 9.2e12, -9.2e12, f32::MIN_POSITIVE, -f32::MIN_POSITIVE,
            f32::NAN, f32::INFINITY,
        ];
        let mut x = 0x2545_f491u32;
        let random = (0..200_000).map(move |_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            f32::from_bits(x)
        });
        let grid = (-20_000..20_000).map(|i| i as f32 / 8000.0);
        special.into_iter().chain(random).chain(grid)
    }

    #[test]
    fn numbers_match_core_fmt() {
        for v in samples() {
            for decimals in [0, 1, 2, 3, 6] {
                let in_range = (v as f64 * 10f64.powi(decimals as i32)).abs() < 9e18 || v.is_nan();
                if in_range {
                    assert_eq!(n(v, decimals), n_fmt(v, decimals), "{v:e} to {decimals}");
                }
            }
        }
    }

    #[test]
    fn round_matches_f64_round() {
        let edges = [
            0.5,
            -0.5,
            0.49999999999999994,
            -0.49999999999999994,
            4503599627370495.5,
            -4503599627370495.5,
            4503599627370497.0,
            9223372036854775807.0,
            9223372036854775808.0,
            -9223372036854775808.0,
            -9223372036854777856.0,
            1e300,
            -1e300,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            f64::MIN_POSITIVE,
            f64::EPSILON,
        ];
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let random = (0..1_000_000).map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            f64::from_bits(x)
        });
        let halves = (-100_000..100_000).map(|i| i as f64 / 2.0);
        for v in edges.into_iter().chain(random).chain(halves) {
            assert_eq!(round(v), v.round() as i64, "{v:e}");
            assert_eq!(round(v.next_up()), v.next_up().round() as i64, "{v:e}+");
            assert_eq!(round(v.next_down()), v.next_down().round() as i64, "{v:e}-");
        }
    }

    #[test]
    fn path_data_drops_repeated_letters_and_spaces() {
        let mut p = PathData::default();
        p.cmd(b'M');
        p.point(1.0, -2.0, 3);
        p.cmd(b'L');
        p.point(3.0, 4.0, 3);
        p.cmd(b'L');
        p.point(-5.0, 6.5, 3);
        p.cmd(b'Z');
        p.cmd(b'M');
        p.point(0.0, 0.0, 3);
        assert_eq!(p.d, "M1-2L3 4-5 6.5ZM0 0");
    }
}
