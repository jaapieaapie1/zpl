//! A zlib stream for [`crate::png_encode`]'s filtered rows, which are almost all zeros: every
//! row is zero outside the span that differs from the row above. Those zeros are given as
//! counts, so a run costs the same whatever its length, in the LZ77 tokens (one zero, then
//! length 258 matches at distance 1) and in the Adler-32; the spans are kept as literals.
//! Everything goes in one block with Huffman codes built for it. A general purpose
//! compressor would look at every zero byte, twice.

use simd_adler32::Adler32;

const MOD: u64 = 65521;
const END_OF_BLOCK: usize = 256;
const MAX_MATCH: usize = 258;

/// First length of each length symbol 257..=285, and its number of extra bits.
const LENGTH_BASE: [u16; 29] =
    [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258];
const LENGTH_EXTRA: [u8; 29] = [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0];
/// The order code length code lengths are written in.
const CODE_LENGTH_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

enum Op {
    /// The next this many bytes of `Deflate::literals`.
    Literals(usize),
    Zeros(usize),
}

pub(crate) struct Deflate {
    literals: Vec<u8>,
    ops: Vec<Op>,
    adler: Adler32,
}

impl Deflate {
    pub(crate) fn new() -> Self {
        Self { literals: Vec::new(), ops: Vec::new(), adler: Adler32::new() }
    }

    pub(crate) fn zeros(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        self.push_zeros(n);
        // Zeros leave the sum of the bytes as it is and add it n times to the sum of sums.
        let checksum = self.adler.finish();
        let (a, b) = (u64::from(checksum & 0xFFFF), u64::from(checksum >> 16));
        let b = (b + n as u64 % MOD * a) % MOD;
        self.adler = Adler32::from_checksum((b << 16 | a) as u32);
    }

    /// `data`, with its runs of zeros (gaps between characters, say) taken out as
    /// [`Op::Zeros`] where they fill one of the 8 byte words it is scanned in.
    pub(crate) fn bytes(&mut self, data: &[u8]) {
        self.adler.write(data);
        let word = |i: usize| u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
        let mut literal = 0;
        let mut i = 0;
        while i + 8 <= data.len() {
            if word(i) != 0 {
                i += 8;
                continue;
            }
            let start = data[literal..i].iter().rposition(|&b| b != 0).map_or(literal, |p| literal + p + 1);
            let mut end = i + 8;
            while end + 8 <= data.len() && word(end) == 0 {
                end += 8;
            }
            end += data[end..].iter().position(|&b| b != 0).unwrap_or(data.len() - end);
            self.push_literals(&data[literal..start]);
            self.push_zeros(end - start);
            literal = end;
            i = end;
        }
        self.push_literals(&data[literal..]);
    }

    fn push_literals(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match self.ops.last_mut() {
            Some(Op::Literals(m)) => *m += data.len(),
            _ => self.ops.push(Op::Literals(data.len())),
        }
        self.literals.extend_from_slice(data);
    }

    fn push_zeros(&mut self, n: usize) {
        match self.ops.last_mut() {
            Some(Op::Zeros(m)) => *m += n,
            _ => self.ops.push(Op::Zeros(n)),
        }
    }

    /// The zlib stream: header, one dynamic Huffman block, Adler-32.
    pub(crate) fn finish(self) -> Vec<u8> {
        let mut freqs = [0; 286];
        // Four counts per byte value, as most literals are the same few values and counting
        // them in one would wait on its own last store each time.
        let mut counts = [[0u32; 256]; 4];
        let (quads, rest) = self.literals.as_chunks::<4>();
        for quad in quads {
            for (count, &byte) in counts.iter_mut().zip(quad) {
                count[usize::from(byte)] += 1;
            }
        }
        for &byte in rest {
            counts[0][usize::from(byte)] += 1;
        }
        for (i, freq) in freqs[..256].iter_mut().enumerate() {
            *freq = counts.iter().map(|count| count[i]).sum();
        }
        for op in &self.ops {
            if let Op::Zeros(n) = *op {
                let run = Run::new(n - 1);
                freqs[0] += 1 + run.left as u32;
                freqs[257 + length_symbol(MAX_MATCH)] += run.full as u32;
                for len in run.tail.into_iter().filter(|&len| len > 0) {
                    freqs[257 + length_symbol(len)] += 1;
                }
            }
        }
        freqs[END_OF_BLOCK] += 1;
        let lit_lengths = code_lengths(&freqs, 15);
        let lit_codes = codes(&lit_lengths);
        // Only distance 1 (code 0) is used; code 1 completes the code.
        let dist_lengths = [1, 1];

        let mut out = BitWriter { bytes: Vec::with_capacity(self.literals.len() / 2 + 64), buffer: 0, bits: 0 };
        out.bytes.extend_from_slice(&[0x78, 0x01]);
        out.write(1, 1);
        out.write(2, 2);
        write_code_lengths(&mut out, &lit_lengths, &dist_lengths);

        let code: [u64; 256] = std::array::from_fn(|i| lit_codes[i].into());
        let length: [u8; 256] = std::array::from_fn(|i| lit_lengths[i]);
        // A match: the length code, its extra bits, and distance code 0 (a single 0 bit).
        let copy = |len: usize| {
            let sym = length_symbol(len);
            let extra = u64::from(len as u16 - LENGTH_BASE[sym]);
            let n = lit_lengths[257 + sym];
            (u64::from(lit_codes[257 + sym]) | extra << n, n + LENGTH_EXTRA[sym] + 1)
        };
        let (longest, longest_bits) = copy(MAX_MATCH);
        let mut literals = self.literals.as_slice();
        for op in &self.ops {
            match *op {
                Op::Literals(n) => {
                    let (now, rest) = literals.split_at(n);
                    write_literals(&mut out, now, &code, &length);
                    literals = rest;
                }
                Op::Zeros(n) => {
                    let run = Run::new(n - 1);
                    out.write(code[0], length[0]);
                    for _ in 0..run.full {
                        out.write(longest, longest_bits);
                    }
                    for len in run.tail.into_iter().filter(|&len| len > 0) {
                        let (bits, n) = copy(len);
                        out.write(bits, n);
                    }
                    for _ in 0..run.left {
                        out.write(code[0], length[0]);
                    }
                }
            }
        }
        out.write(lit_codes[END_OF_BLOCK].into(), lit_lengths[END_OF_BLOCK]);
        let mut bytes = out.finish();
        bytes.extend_from_slice(&self.adler.finish().to_be_bytes());
        bytes
    }
}

/// How `n` zeros are copied from the zero before them: `full` matches of the longest length,
/// then the `tail` lengths that are not 0, then `left` zeros, too few for a match, as
/// literals.
struct Run {
    full: usize,
    tail: [usize; 2],
    left: usize,
}

impl Run {
    fn new(n: usize) -> Self {
        let (full, rest) = (n / MAX_MATCH, n % MAX_MATCH);
        match rest {
            1 | 2 if full == 0 => Self { full, tail: [0, 0], left: rest },
            // A match is at least 3 long, so the last full one gives some to the rest.
            1 | 2 => Self { full: full - 1, tail: [MAX_MATCH + rest - 3, 3], left: 0 },
            _ => Self { full, tail: [rest, 0], left: 0 },
        }
    }
}

/// Four literals per write, as up to 60 bits.
fn write_literals(out: &mut BitWriter, bytes: &[u8], code: &[u64; 256], length: &[u8; 256]) {
    let (quads, rest) = bytes.as_chunks::<4>();
    for quad in quads {
        let [b0, b1, b2, b3] = quad.map(usize::from);
        let (n0, n1, n2) = (length[b0], length[b1], length[b2]);
        let bits = code[b0] | code[b1] << n0 | code[b2] << (n0 + n1) | code[b3] << (n0 + n1 + n2);
        out.write(bits, n0 + n1 + n2 + length[b3]);
    }
    for &b in rest {
        out.write(code[usize::from(b)], length[usize::from(b)]);
    }
}

/// The index into [`LENGTH_BASE`] of match length `len`.
fn length_symbol(len: usize) -> usize {
    const SYMBOLS: [u8; MAX_MATCH + 1] = {
        let mut symbols = [0; MAX_MATCH + 1];
        let mut len = 3;
        let mut sym = 0;
        while len <= MAX_MATCH {
            if sym + 1 < LENGTH_BASE.len() && LENGTH_BASE[sym + 1] as usize <= len {
                sym += 1;
            }
            symbols[len] = sym as u8;
            len += 1;
        }
        symbols
    };
    usize::from(SYMBOLS[len])
}

/// The literal/length and distance code lengths, run length coded with the code length
/// alphabet, after the counts and that alphabet's own code lengths.
fn write_code_lengths(out: &mut BitWriter, lit_lengths: &[u8], dist_lengths: &[u8]) {
    let hlit = lit_lengths.iter().rposition(|&l| l != 0).map_or(257, |i| (i + 1).max(257));
    let all: Vec<u8> = lit_lengths[..hlit].iter().chain(dist_lengths).copied().collect();

    // (symbol, extra bits value, extra bit count)
    let mut symbols: Vec<(u8, u8, u8)> = Vec::new();
    let mut i = 0;
    while i < all.len() {
        let len = all[i];
        let run = all[i..].iter().take_while(|&&l| l == len).count();
        if len == 0 && run >= 3 {
            let run = run.min(138);
            symbols.push(if run <= 10 { (17, run as u8 - 3, 3) } else { (18, run as u8 - 11, 7) });
            i += run;
        } else if len != 0 && run >= 4 {
            symbols.push((len, 0, 0));
            let run = (run - 1).min(6);
            symbols.push((16, run as u8 - 3, 2));
            i += 1 + run;
        } else {
            symbols.push((len, 0, 0));
            i += 1;
        }
    }

    let mut freqs = [0; 19];
    for &(sym, _, _) in &symbols {
        freqs[usize::from(sym)] += 1;
    }
    let cl_lengths = code_lengths(&freqs, 7);
    let cl_codes = codes(&cl_lengths);
    let hclen = CODE_LENGTH_ORDER.iter().rposition(|&s| cl_lengths[s] != 0).map_or(4, |i| (i + 1).max(4));

    out.write((hlit - 257) as u64, 5);
    out.write((dist_lengths.len() - 1) as u64, 5);
    out.write((hclen - 4) as u64, 4);
    for &sym in &CODE_LENGTH_ORDER[..hclen] {
        out.write(cl_lengths[sym].into(), 3);
    }
    for (sym, extra, extra_bits) in symbols {
        let s = usize::from(sym);
        out.write(u64::from(cl_codes[s]) | u64::from(extra) << cl_lengths[s], cl_lengths[s] + extra_bits);
    }
}

/// Huffman code lengths for `freqs`, none longer than `limit`. Over the limit, the counts
/// are halved (keeping used symbols at 1 or more) until the code fits, which flattens it. A
/// lone used symbol gets a second one so the code is complete.
fn code_lengths(freqs: &[u32], limit: u8) -> Vec<u8> {
    let mut freqs = freqs.to_vec();
    if freqs.iter().filter(|&&f| f > 0).count() < 2 {
        let missing = freqs.iter().position(|&f| f == 0).unwrap();
        freqs[missing] = 1;
        if freqs.iter().filter(|&&f| f > 0).count() < 2 {
            let missing = freqs.iter().position(|&f| f == 0).unwrap();
            freqs[missing] = 1;
        }
    }
    loop {
        let lengths = huffman(&freqs);
        if lengths.iter().all(|&l| l <= limit) {
            return lengths;
        }
        for f in &mut freqs {
            if *f > 0 {
                *f = (*f / 2).max(1);
            }
        }
    }
}

/// Unlimited Huffman code lengths, from merging the two lightest of the sorted leaves and
/// the internal nodes, which are made in order of weight.
fn huffman(freqs: &[u32]) -> Vec<u8> {
    let mut leaves: Vec<(u64, usize)> =
        freqs.iter().enumerate().filter(|&(_, &f)| f > 0).map(|(s, &f)| (u64::from(f), s)).collect();
    leaves.sort_unstable();
    let n = leaves.len();
    let mut weight: Vec<u64> = Vec::with_capacity(n - 1);
    // Parent of each leaf and each internal node, as an internal node index.
    let mut leaf_parent = vec![0; n];
    let mut node_parent = vec![0; n - 1];
    let (mut leaf, mut node) = (0, 0);
    for new in 0..n - 1 {
        let mut total = 0;
        for _ in 0..2 {
            if node < new && (leaf == n || weight[node] < leaves[leaf].0) {
                total += weight[node];
                node_parent[node] = new;
                node += 1;
            } else {
                total += leaves[leaf].0;
                leaf_parent[leaf] = new;
                leaf += 1;
            }
        }
        weight.push(total);
    }
    let mut depth = vec![0u8; n - 1];
    for i in (0..n.saturating_sub(2)).rev() {
        depth[i] = depth[node_parent[i]] + 1;
    }
    let mut lengths = vec![0; freqs.len()];
    for (i, &(_, sym)) in leaves.iter().enumerate() {
        lengths[sym] = depth[leaf_parent[i]] + 1;
    }
    lengths
}

/// Canonical codes for `lengths`, bit reversed to be written least significant bit first.
fn codes(lengths: &[u8]) -> Vec<u16> {
    let mut count = [0u16; 16];
    for &l in lengths {
        count[usize::from(l)] += 1;
    }
    count[0] = 0;
    let mut next = [0u16; 16];
    for bits in 1..16 {
        next[bits] = (next[bits - 1] + count[bits - 1]) << 1;
    }
    lengths
        .iter()
        .map(|&l| {
            if l == 0 {
                return 0;
            }
            let code = next[usize::from(l)];
            next[usize::from(l)] += 1;
            code.reverse_bits() >> (16 - l)
        })
        .collect()
}

struct BitWriter {
    bytes: Vec<u8>,
    buffer: u64,
    bits: u8,
}

impl BitWriter {
    /// Appends `value`, `n` (less than 64) bits with none set above them.
    fn write(&mut self, value: u64, n: u8) {
        debug_assert!(n < 64 && value >> n == 0);
        self.buffer |= value << self.bits;
        let bits = self.bits + n;
        if bits >= 64 {
            self.bytes.extend_from_slice(&self.buffer.to_le_bytes());
            // What did not fit; `self.bits` is not 0 here, as `n` is under 64.
            self.buffer = value >> (64 - self.bits);
            self.bits = bits - 64;
        } else {
            self.bits = bits;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        let n = usize::from(self.bits.div_ceil(8));
        self.bytes.extend_from_slice(&self.buffer.to_le_bytes()[..n]);
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inflate(zlib: &[u8]) -> Vec<u8> {
        fdeflate::decompress_to_vec(zlib).unwrap()
    }

    #[test]
    fn round_trips_runs_and_literals() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        for case in 0..400 {
            let mut deflate = Deflate::new();
            let mut expected = Vec::new();
            for _ in 0..case % 37 {
                let n = next(700) as usize;
                if next(2) == 0 {
                    deflate.zeros(n);
                    expected.resize(expected.len() + n, 0);
                    continue;
                }
                // Stretches of zeros of any length between bytes of any value.
                let mut bytes = Vec::new();
                while bytes.len() < n {
                    let len = 1 + next(30) as usize;
                    if next(2) == 0 {
                        bytes.resize(bytes.len() + len, 0);
                    } else {
                        bytes.extend((0..len).map(|_| next(256) as u8));
                    }
                }
                deflate.bytes(&bytes);
                expected.extend_from_slice(&bytes);
            }
            assert_eq!(inflate(&deflate.finish()), expected, "case {case}");
        }
    }

    #[test]
    fn every_byte_and_long_runs() {
        let mut deflate = Deflate::new();
        let mut expected = Vec::new();
        for run in [0, 1, 2, 3, 4, 257, 258, 259, 260, 261, 262, 516, 517, 100_000] {
            let bytes: Vec<u8> = (0..=255).collect();
            deflate.bytes(&bytes);
            deflate.zeros(run);
            expected.extend_from_slice(&bytes);
            expected.resize(expected.len() + run, 0);
        }
        assert_eq!(inflate(&deflate.finish()), expected);
    }

    #[test]
    fn empty_and_all_zero() {
        assert_eq!(inflate(&Deflate::new().finish()), Vec::<u8>::new());
        let mut deflate = Deflate::new();
        deflate.zeros(1_000_000);
        assert_eq!(inflate(&deflate.finish()), vec![0; 1_000_000]);
    }

    #[test]
    fn long_codes_are_limited() {
        // Fibonacci counts would give a 30 bit Huffman code.
        let mut freqs = vec![0; 286];
        let (mut a, mut b) = (1u32, 1u32);
        for f in freqs.iter_mut().take(30) {
            *f = a;
            (a, b) = (b, a + b);
        }
        let lengths = code_lengths(&freqs, 15);
        assert!(lengths.iter().all(|&l| l <= 15));
        let kraft: f64 = lengths.iter().filter(|&&l| l > 0).map(|&l| 0.5f64.powi(l.into())).sum();
        assert_eq!(kraft, 1.0);
    }
}
