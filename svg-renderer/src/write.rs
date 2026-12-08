//! Compact, deterministic SVG number and path-data formatting.

use std::fmt::Write;

/// Writes `v` rounded to `decimals` places, without trailing zeros or "-0".
pub(crate) fn num(out: &mut String, v: f32, decimals: u32) {
    let scale = 10i64.pow(decimals);
    let mut n = (v as f64 * scale as f64).round() as i64;
    if n == 0 {
        out.push('0');
        return;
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
        let start = self.d.len();
        if !self.after_letter {
            self.d.push(' ');
        }
        num(&mut self.d, v, decimals);
        if !self.after_letter && self.d.as_bytes()[start + 1] == b'-' {
            self.d.remove(start);
        }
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
