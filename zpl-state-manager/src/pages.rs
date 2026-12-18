//! Splitting the output into printed labels: one page per ^XA...^XZ format, repeated for
//! ^PQ copies, with ^SN / ^SF serialized fields counting up from copy to copy.

use crate::{DrawInstruction, PageSetup};

/// Most pages [`crate::StateManager::process_pages`] returns by default. A printer would
/// happily print `^PQ99999999`; a renderer holding every page in memory cannot.
pub const MAX_PAGES: usize = 1000;

/// One printed label.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub instructions: Vec<DrawInstruction>,
    pub setup: PageSetup,
}

impl Page {
    /// Stamps `text` across the label at a fifth, half and four fifths of its height, in
    /// large font 0 reversed (^FR) so it shows over white and black alike: the label stays
    /// readable for checking but is unusable for shipping. For test API keys and the
    /// playground.
    pub fn add_watermark(&mut self, text: &str) {
        use zpl_parser::command::{BlockJustification, FieldDirection, FontName, Justification, Orientation, TextLayout};

        let (width, height) = (self.setup.width.max(1), self.setup.height.max(1));
        let size = (width / 4).clamp(20, (height / 3).max(20));
        for row in [1, 5, 8] {
            let stamp = DrawInstruction::DrawText {
                x: 0,
                y: (height * row / 10).saturating_sub(size / 2),
                text: text.to_string(),
                font: FontName::Font0,
                height: size,
                width: size,
                orientation: Orientation::Normal,
                justification: Justification::Left,
                anchor: crate::TextAnchor::Top,
                block: Some(crate::TextBlock {
                    width,
                    max_lines: 1,
                    line_spacing: 0,
                    justification: BlockJustification::Center,
                    hanging_indent: 0,
                    clip_height: None,
                }),
                direction: FieldDirection::Horizontal,
                char_gap: 0,
                custom_font: None,
                layout: TextLayout::default(),
            };
            self.instructions.push(DrawInstruction::Reverse(Box::new(stamp)));
        }
    }
}

/// How a serialized field's data changes from one serial number to the next.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Serial {
    /// ^SN: the last run of digits (at most 12) changes by `increment`.
    Number { increment: i64, leading_zeros: bool },
    /// ^SF: `increment` is added to the data under `mask`, both right-aligned to the data.
    Mask { mask: String, increment: String },
}

impl Serial {
    /// The data `step` serial numbers after `base`; step 0 is `base` itself, but for the
    /// leading zeros ^SN without them blanks.
    pub(crate) fn value(&self, base: &str, step: u64) -> String {
        match self {
            Serial::Number { increment, leading_zeros } => number(base, *increment, *leading_zeros, step),
            Serial::Mask { .. } if step == 0 => base.to_string(),
            Serial::Mask { mask, increment } => masked(base, mask, increment, step),
        }
    }
}

/// ^SN. The number keeps its width and wraps around like a counter. Without leading zeros
/// a value that stays in range is padded with spaces instead (Labelary: `007` prints as
/// `  7` and counts on as `  8`, `1000` down as ` 999`, but `99` up as `00`).
fn number(base: &str, increment: i64, leading_zeros: bool, step: u64) -> String {
    let bytes = base.as_bytes();
    let Some(last) = bytes.iter().rposition(u8::is_ascii_digit) else { return base.to_string() };
    let end = last + 1;
    let mut start = last;
    while start > 0 && bytes[start - 1].is_ascii_digit() && end - start < 12 {
        start -= 1;
    }
    let width = end - start;
    let value: i128 = base[start..end].parse().unwrap_or(0);
    let next = value + increment as i128 * step as i128;
    let modulus = 10i128.pow(width as u32);
    let digits = if leading_zeros || !(0..modulus).contains(&next) {
        format!("{:0width$}", next.rem_euclid(modulus))
    } else {
        format!("{next:>width$}")
    };
    format!("{}{digits}{}", &base[..start], &base[end..])
}

/// Value of `c` at a ^SF mask position, if it is a valid character there.
fn mask_digit(mask: char, c: char) -> Option<u32> {
    match mask {
        'D' => c.to_digit(10),
        'O' => c.to_digit(8),
        'H' => c.to_digit(16),
        'N' => c.to_digit(36),
        // Letters count from A = 0.
        'A' if c.is_ascii_alphabetic() => Some(c.to_ascii_uppercase() as u32 - 'A' as u32),
        _ => None,
    }
}

fn mask_radix(mask: char) -> u32 {
    match mask {
        'D' => 10,
        'O' => 8,
        'H' => 16,
        'A' => 26,
        _ => 36,
    }
}

/// ^SF. Each masked position gains its increment digit times `step`, plus the carry from
/// the right; % positions are skipped and the carry passes over them, so `BL09-9` under
/// `AADD%D` with increment `1%1` becomes `BL11-0`. A carry out of the leftmost masked
/// position is dropped. Characters invalid for their position are kept and stop the carry
/// (Labelary: `ZZ99` under `DDDD` plus one is `ZZ00`).
fn masked(base: &str, mask: &str, increment: &str, step: u64) -> String {
    let mut data: Vec<char> = base.chars().collect();
    let mut increment = increment.chars().rev();
    let mut carry: u128 = 0;
    for (pos, m) in (0..data.len()).rev().zip(mask.chars().rev()) {
        let inc = increment.next().and_then(|c| mask_digit(m, c)).unwrap_or(0);
        if m == '%' {
            continue;
        }
        let c = data[pos];
        let radix = mask_radix(m) as u128;
        let Some(value) = mask_digit(m, c) else {
            carry = 0;
            continue;
        };
        let total = value as u128 + inc as u128 * step as u128 + carry;
        let digit = (total % radix) as u32;
        let out = if m == 'A' {
            char::from(b'A' + digit as u8)
        } else {
            char::from_digit(digit, 36).unwrap_or('0').to_ascii_uppercase()
        };
        data[pos] = if c.is_ascii_lowercase() { out.to_ascii_lowercase() } else { out };
        carry = total / radix;
    }
    data.into_iter().collect()
}

/// A serialized field: its instruction's index in the flat output and its first value.
#[derive(Debug)]
struct Slot {
    index: usize,
    base: String,
    serial: Serial,
}

/// The end of a format and how it prints.
#[derive(Debug)]
struct Break {
    end: usize,
    setup: PageSetup,
    quantity: u32,
    replicates: u32,
    slots: Vec<Slot>,
    /// Layout budget cost of one copy.
    cost: usize,
}

/// Recorded while processing: where each format ended, and its serialized fields.
#[derive(Debug, Default)]
pub(crate) struct PageLog {
    breaks: Vec<Break>,
    /// Serialized fields of the format in progress.
    slots: Vec<Slot>,
}

impl PageLog {
    pub(crate) fn serial(&mut self, index: usize, base: String, serial: Serial) {
        self.slots.push(Slot { index, base, serial });
    }

    /// Ends a format whose output runs up to `end`.
    pub(crate) fn page_break(&mut self, end: usize, setup: PageSetup, quantity: u32, replicates: u32, cost: usize) {
        let mut slots = std::mem::take(&mut self.slots);
        // ^IS without printing takes the format's drawing back out.
        slots.retain(|slot| slot.index < end);
        self.breaks.push(Break { end, setup, quantity, replicates, slots, cost });
    }

    /// Cuts `out` and the parallel `extra` (one entry per instruction) into pages, skipping
    /// formats that drew nothing. Returns a blank `fallback` page if nothing was drawn.
    /// ^PQ copies take their cost out of `budget`; `true` if they were cut short for it.
    pub(crate) fn paginate<T: Clone>(
        self,
        out: Vec<DrawInstruction>,
        extra: Vec<T>,
        fallback: PageSetup,
        max_pages: usize,
        budget: &mut usize,
    ) -> (Vec<(Page, Vec<T>)>, bool) {
        let mut clipped = false;
        let mut pages: Vec<(Page, Vec<T>)> = Vec::new();
        let mut out = out.into_iter();
        let mut extra = extra.into_iter();
        let mut start = 0;
        for b in self.breaks {
            let len = b.end.saturating_sub(start);
            start = start.max(b.end);
            if len == 0 {
                continue;
            }
            if pages.len() >= max_pages {
                break;
            }
            let instructions: Vec<_> = out.by_ref().take(len).collect();
            let sources: Vec<_> = extra.by_ref().take(len).collect();
            let first = pages.len();
            let mut copies = (b.quantity as usize).min(max_pages - first);
            // Checked before any copy is made, so ^PQ cannot exhaust memory.
            if b.cost > 0 && copies > 1 {
                let affordable = *budget / b.cost;
                if copies - 1 > affordable {
                    copies = affordable + 1;
                    clipped = true;
                }
                *budget -= (copies - 1) * b.cost;
            }
            pages.push((Page { instructions, setup: b.setup }, sources));

            for copy in 1..copies {
                let (page, sources) = &pages[first];
                let mut page = page.clone();
                let step = (copy / b.replicates as usize) as u64;
                for slot in &b.slots {
                    if let Some(data) = slot
                        .index
                        .checked_sub(b.end - len)
                        .and_then(|i| page.instructions.get_mut(i))
                        .and_then(DrawInstruction::field_data_mut) {
                        *data = slot.serial.value(&slot.base, step);
                    }
                }
                let sources = sources.clone();
                pages.push((page, sources));
            }
        }
        if pages.is_empty() {
            pages.push((Page { instructions: Vec::new(), setup: fallback }, Vec::new()));
        }
        (pages, clipped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_numbers() {
        let n = |base: &str, inc: i64, zeros: bool, step: u64| Serial::Number { increment: inc, leading_zeros: zeros }.value(base, step);
        assert_eq!(n("A007", 1, true, 0), "A007");
        assert_eq!(n("A007", 1, true, 3), "A010");
        assert_eq!(n("A007", 1, false, 0), "A  7");
        assert_eq!(n("A007", 1, false, 3), "A 10");
        assert_eq!(n("1000", -1, false, 1), " 999");
        assert_eq!(n("Box 99 of", 1, false, 1), "Box 00 of");
        assert_eq!(n("999", 1, true, 1), "000");
        assert_eq!(n("010", -5, true, 3), "995");
        assert_eq!(n("10", -3, false, 2), " 4");
        assert_eq!(n("10", -6, false, 2), "98");
        assert_eq!(n("1", -3, false, 1), "8");
        assert_eq!(n("12X", 10, false, 2), "32X");
        assert_eq!(n("none", 1, false, 5), "none");
        // Only the last 12 digits count.
        assert_eq!(n("1999999999999", 1, true, 1), "1000000000000");
    }

    #[test]
    fn serial_masks() {
        let m = |base: &str, mask: &str, inc: &str, step: u64| Serial::Mask { mask: mask.into(), increment: inc.into() }.value(base, step);
        assert_eq!(m("BL0000", "AADDDD", "1", 1), "BL0001");
        assert_eq!(m("BL9999", "AADDDD", "1", 1), "BM0000");
        assert_eq!(m("BL00-0", "AADD%D", "1%1", 1), "BL01-1");
        assert_eq!(m("BL00-0", "AADD%D", "1%1", 10), "BL11-0");
        assert_eq!(m("A99", "%DD", "1", 1), "A00");
        assert_eq!(m("0f", "HH", "1", 1), "10");
        assert_eq!(m("0e", "HH", "1", 1), "0f");
        assert_eq!(m("7", "O", "1", 1), "0");
        assert_eq!(m("az", "NN", "1", 1), "b0");
        // B is one for letters; the mask only covers the end of the data.
        assert_eq!(m("xxZ", "A", "B", 1), "xxA");
        assert_eq!(m("12", "DD", "5", 4), "32");
        // Invalid characters are kept and stop the carry.
        assert_eq!(m("ZZ99", "DDDD", "1", 1), "ZZ00");
        assert_eq!(m("ZZ09", "DDDD", "10", 1), "ZZ19");
    }
}
