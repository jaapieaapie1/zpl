//! Anonymizes ZPL for bug reports. Every letter and digit of field data (^FD, ^FV),
//! comments (^FX), serial numbers (^SN) and stray text between commands is replaced by a
//! random one of the same kind: a digit by a digit, an uppercase letter by an uppercase
//! letter, a letter of another script by a letter near it in the same script. Length,
//! spaces and punctuation stay, so the label lays out as before and its barcodes still
//! encode, but it no longer says anything. Commands and their parameters stay as they are,
//! and so do graphics (^GF, ~DG, ~DY, ~DU, ~DT): an image cannot be scrambled, so
//! [`Anonymized::graphics`] counts them for the reporter to check. What only looks like a
//! command is text and scrambled, name and all: a stray `^` or `~` in text (`~` ends a ^FX
//! comment) followed by a made-up name, by a name in mixed case (`~Jansen`), or by a real
//! name with parameters it does not take (`^Bakker`, `~HSandra`, `~DGerrit 0612345678`,
//! image data that is no image). In field data, up to ^FS, the end of the label or a ^FO or
//! ^FT that starts the next field, and on the line of a ^FX comment, every command is text
//! however it looks (`^FDDHR ^SEBASTIAAN^FS`, `^FXCall ~jd 0612345678`), its parameters and
//! their digits included; only ^SF, which belongs to the field, stays.
//!
//! What is kept so the label still renders the same way:
//! - ^FH hex escapes stay escapes: escaped letters and digits are replaced and escaped again.
//! - QR codes (^BQ) keep their switches (`QA,`, `MM,N`, `MM,B0012`, mixed mode `D…,`).
//! - Code 128 (^BC) keeps its invocation codes (`>;`, `>8`, ...), and barcodes keep GS1
//!   application identifiers in brackets (`(01)`).
//! - ^FC clock placeholders (`%Y`) and Data Matrix escapes (^BX quality 200, `~1`, `~d065`).
//! - EAN-13, EAN-8, UPC-A and GS1 DataBar data get a correct check digit again.
//! - RFID data written in hex (^RF with format H) stays hex.
//!
//! The replacement of a word (a run of letters and digits) depends only on the word and the
//! key, so a value that appears in several places, such as an order number in text and in a
//! barcode, gets the same replacement everywhere in one report. Without the key the
//! original cannot be worked out, so the key must not be kept with the report.

use sha2::{Digest, Sha256};
use zpl_tokenizer::{CommandPrefix, Token, Tokenizer};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anonymized {
    pub zpl: String,
    /// Fields, comments and other pieces of text that were scrambled.
    pub scrambled: usize,
    /// Graphics, stored images and fonts, which were left as they are.
    pub graphics: usize,
}

/// `zpl` with its text and barcode data replaced, using `key` (random, and not kept) for
/// the replacements.
pub fn anonymize(zpl: &str, key: &[u8; 32]) -> Anonymized {
    let words = Words { key };
    let mut out = Output { source: zpl, text: String::with_capacity(zpl.len()), copied: 0 };
    let mut field = Field::default();
    let mut context = Context::default();
    let (mut scrambled, mut graphics) = (0, 0);
    for token in Tokenizer::new(zpl) {
        let text = context.is_text(zpl, &token);
        match token {
            Token::StartToken | Token::EndToken | Token::FieldSeparator => field = Field::default(),
            Token::FieldData { data, .. } => {
                out.replace(data, field.scramble(data, &words));
                scrambled += 1;
            }
            Token::Unknown { content, .. } => {
                out.replace(content, Field::default().scramble(content, &words));
                scrambled += 1;
            }
            Token::Command { prefix, name, params, span } if text || !keeps_shape(prefix, name, &params) => {
                // A command in the text of a field or comment, not a ZPL command, or one
                // whose parameters are not what it takes: most likely a stray `^` or `~` in
                // text (a `~` ends a ^FX comment), so its name and parameters are text too.
                let prefix_len = zpl[span.start..].chars().next().map_or(1, char::len_utf8);
                let text = &zpl[span.start + prefix_len..span.end];
                out.replace(text, unknown_command_text(prefix, text, &words));
                scrambled += 1;
            }
            Token::Command { prefix, name, params, .. } => {
                let name = name.to_ascii_uppercase();
                let first_char = |i: usize| params.get(i).and_then(|p| p.trim().chars().next());
                match (prefix, name.as_str()) {
                    // Lowercase ^fs, ^fd and ^fv are not special to the tokenizer.
                    (CommandPrefix::Caret, "FS") => field = Field::default(),
                    (CommandPrefix::Caret, "FD" | "FV") => {
                        for p in &params {
                            out.replace(p, field.scramble(p, &words));
                        }
                        scrambled += 1;
                    }
                    // Comments, and the printer's name and SNMP settings.
                    (CommandPrefix::Caret, "FX" | "KN" | "NN") => {
                        for p in &params {
                            out.replace(p, Field::default().scramble(p, &words));
                        }
                        scrambled += 1;
                    }
                    // ^SN's first parameter is the starting value, the rest are settings.
                    (CommandPrefix::Caret, "SN") => {
                        if let Some(p) = params.first() {
                            out.replace(p, Field::default().scramble(p, &words));
                            scrambled += 1;
                        }
                    }
                    // The prompt of ^FN1"Name".
                    (CommandPrefix::Caret, "FN") => {
                        if let Some(prompt) = params.first().and_then(|p| p.find('"').map(|i| &p[i..])) {
                            out.replace(prompt, Field::default().scramble(prompt, &words));
                            scrambled += 1;
                        }
                    }
                    (CommandPrefix::Caret, "FH") => field.hex = Some(first_char(0).unwrap_or('_')),
                    (CommandPrefix::Caret, "FC") => {
                        field.clock = (0..3).filter_map(first_char).collect();
                        if field.clock.is_empty() {
                            field.clock.push('%');
                        }
                    }
                    (CommandPrefix::Caret, "RF") => field.hex_data = first_char(1).is_some_and(|f| f.eq_ignore_ascii_case(&'H')),
                    (CommandPrefix::Caret, "BX") => {
                        field.barcode = Some(name.clone());
                        if params.get(2).is_some_and(|q| q.trim() == "200") {
                            field.escape = Some(first_char(6).unwrap_or('~'));
                        }
                    }
                    (CommandPrefix::Caret, "BY") => {}
                    (CommandPrefix::Caret, n) if n.len() == 2 && n.starts_with('B') => field.barcode = Some(name.clone()),
                    (CommandPrefix::Caret, "GF") | (CommandPrefix::Tilde, "DG" | "DY" | "DU" | "DT" | "DB" | "DS") => graphics += 1,
                    _ => {}
                }
            }
        }
    }
    Anonymized { zpl: out.finish(), scrambled, graphics }
}

/// Where in the label the tokens are: in the text of a field or a comment, where whatever
/// follows a `^` or `~` is more text, or among the commands.
#[derive(Default)]
struct Context {
    kind: Kind,
    /// End of the last token with a span.
    end: usize,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Kind {
    #[default]
    Commands,
    /// Field data (^FD, ^FV, ^SN) up to ^FS, the end of the label, or the start of the next
    /// field (^FO, ^FT).
    Field,
    /// A comment (^FX), up to the end of its line, or of the field or label.
    Line,
}

impl Context {
    /// Moves past `token`; whether it is a command that is text of a field or comment.
    /// Constant work per token, apart from looking for a line break in the whitespace in
    /// front of it and at its end.
    fn is_text(&mut self, zpl: &str, token: &Token) -> bool {
        let span = match token {
            Token::StartToken | Token::EndToken | Token::FieldSeparator => {
                self.kind = Kind::Commands;
                return false;
            }
            Token::FieldData { span, .. } | Token::Unknown { span, .. } | Token::Command { span, .. } => *span,
        };
        if self.kind == Kind::Line && zpl[self.end.min(span.start)..span.start].contains('\n') {
            self.kind = Kind::Commands;
        }
        self.end = span.end;
        let text = match token {
            Token::FieldData { .. } => {
                self.kind = Kind::Field;
                false
            }
            Token::Command { prefix, name, params, .. } => self.command(*prefix, name, params),
            _ => false,
        };
        if self.kind == Kind::Line {
            let s = &zpl[span.start..span.end];
            if s[s.trim_end().len()..].contains('\n') {
                self.kind = Kind::Commands;
            }
        }
        text
    }

    fn command(&mut self, prefix: CommandPrefix, name: &str, params: &[&str]) -> bool {
        let upper = match *name.as_bytes() {
            [a, b] => [a.to_ascii_uppercase(), b.to_ascii_uppercase()],
            _ => [0, 0],
        };
        let caret = prefix == CommandPrefix::Caret;
        if self.kind == Kind::Commands {
            match &upper {
                b"FD" | b"FV" | b"SN" if caret => self.kind = Kind::Field,
                b"FX" if caret => self.kind = Kind::Line,
                _ => {}
            }
            return false;
        }
        match &upper {
            // These change how the rest is read, as the tokenizer already did.
            b"CC" | b"CT" | b"CD" => false,
            b"FS" | b"XA" | b"XZ" if caret && keeps_shape(prefix, name, params) => {
                self.kind = Kind::Commands;
                false
            }
            b"FO" | b"FT" if caret && keeps_shape(prefix, name, params) && field_origin(params) => {
                self.kind = Kind::Commands;
                false
            }
            // Data again (scrambled as such), or a comment in it.
            b"FD" | b"FV" if caret => {
                self.kind = Kind::Field;
                false
            }
            b"FX" if caret => false,
            // Serialization belongs after the data of its field.
            b"SF" if caret && self.kind == Kind::Field && name == "SF" => !serial_mask(params),
            _ => true,
        }
    }
}

/// Parameters of a ^FO or ^FT that starts a field: at most a position in dots and a
/// justification, so that a number in text (`^FT 0612345678`) is no position.
fn field_origin(params: &[&str]) -> bool {
    let coordinate = |p: &str| {
        let digits = p.strip_prefix('-').unwrap_or(p);
        p.is_empty() || (1..=4).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    };
    params.len() <= 3
        && params.iter().take(2).all(|p| coordinate(p.trim()))
        && params.get(2).is_none_or(|p| matches!(p.trim(), "" | "0" | "1" | "2"))
}

/// The parameters of a ^SF in field data: a mask with a lowercase increment or `%`
/// (`dddd`, `AAd`, `%%dd`), so that a word in capitals (`^SFANNA`) is not one, and a
/// numeric increment.
fn serial_mask(params: &[&str]) -> bool {
    let mask = params.first().map_or("", |p| p.trim());
    let step = params.get(1).map_or("", |p| p.trim());
    params.len() <= 2
        && mask.bytes().all(|b| b"dDhHoOaAnN%".contains(&b))
        && mask.bytes().any(|b| b"dhoan%".contains(&b))
        && step.bytes().all(|b| b.is_ascii_digit())
}

/// Whether `name` (as the tokenizer reads it) is a ZPL II command, in any case. Generous:
/// a command missing here gets its parameters scrambled, so obsolete and printer specific
/// commands are listed too.
fn known_command(prefix: CommandPrefix, name: &str) -> bool {
    let b = name.as_bytes();
    let (first, second) = match *b {
        [a] => (a.to_ascii_uppercase(), 0),
        [a, b] => (a.to_ascii_uppercase(), b.to_ascii_uppercase()),
        _ => return false,
    };
    match prefix {
        CommandPrefix::Caret => match first {
            b'A' => second == 0 || second == b'@',
            b'B' => matches!(second, b'0'..=b'9' | b'A'..=b'Z'),
            b'C' => matches!(second, b'C' | b'D' | b'F' | b'I' | b'M' | b'N' | b'O' | b'P' | b'T' | b'V' | b'W'),
            b'D' => matches!(second, b'F' | b'G' | b'N' | b'U' | b'Y'),
            b'E' => matches!(second, b'F' | b'G'),
            b'F' => matches!(
                second,
                b'A' | b'B' | b'C' | b'D' | b'E' | b'H' | b'L' | b'M' | b'N' | b'O' | b'P' | b'R' | b'S' | b'T' | b'V' | b'W' | b'X'
            ),
            b'G' => matches!(second, b'B' | b'C' | b'D' | b'E' | b'F' | b'S'),
            b'H' => matches!(second, b'F' | b'G' | b'H' | b'L' | b'R' | b'T' | b'V' | b'W' | b'Y' | b'Z'),
            b'I' => matches!(second, b'D' | b'L' | b'M' | b'S'),
            b'J' => matches!(second, b'A' | b'B' | b'C' | b'D' | b'H' | b'I' | b'J' | b'M' | b'S' | b'T' | b'U' | b'W' | b'Z'),
            b'K' => matches!(second, b'C' | b'D' | b'L' | b'N' | b'P' | b'V'),
            b'L' => matches!(second, b'F' | b'H' | b'L' | b'R' | b'S' | b'T'),
            b'M' => matches!(
                second,
                b'A' | b'C' | b'D' | b'F' | b'I' | b'L' | b'M' | b'N' | b'O' | b'P' | b'T' | b'U' | b'W'
            ),
            b'N' => matches!(second, b'B' | b'C' | b'D' | b'I' | b'N' | b'P' | b'S' | b'T' | b'W'),
            b'P' => matches!(
                second,
                b'A' | b'F' | b'H' | b'M' | b'N' | b'O' | b'P' | b'Q' | b'R' | b'S' | b'W'
            ),
            b'R' => matches!(
                second,
                b'A' | b'B' | b'E' | b'F' | b'I' | b'L' | b'M' | b'N' | b'Q' | b'R' | b'S' | b'T' | b'U' | b'V' | b'W' | b'Z'
            ),
            b'S' => matches!(
                second,
                b'C' | b'E' | b'F' | b'I' | b'L' | b'N' | b'O' | b'P' | b'Q' | b'R' | b'S' | b'T' | b'X' | b'Z'
            ),
            b'T' => matches!(second, b'B' | b'O'),
            b'W' => matches!(
                second,
                b'A' | b'D' | b'E' | b'F' | b'I' | b'L' | b'N' | b'P' | b'R' | b'S' | b'T' | b'V' | b'X'
            ),
            b'X' => matches!(second, b'A' | b'B' | b'F' | b'G' | b'S' | b'Z'),
            b'Z' => second == b'Z',
            _ => false,
        },
        CommandPrefix::Tilde => match first {
            b'C' => matches!(second, b'C' | b'D' | b'T'),
            b'D' => matches!(second, b'B' | b'E' | b'G' | b'N' | b'S' | b'T' | b'U' | b'Y'),
            b'E' => matches!(second, b'G'),
            b'H' => matches!(
                second,
                b'B' | b'D' | b'I' | b'L' | b'M' | b'Q' | b'R' | b'S' | b'U'
            ),
            b'J' => matches!(
                second,
                b'A' | b'B' | b'C' | b'D' | b'E' | b'F' | b'G' | b'I' | b'L' | b'N' | b'O' | b'P' | b'Q' | b'R' | b'S' | b'X'
            ),
            b'K' => matches!(second, b'B' | b'P'),
            b'N' => matches!(second, b'C' | b'R' | b'T'),
            b'P' => matches!(second, b'L' | b'M' | b'P' | b'R' | b'S'),
            b'R' => matches!(second, b'O' | b'V'),
            b'S' => matches!(second, b'D' | b'L'),
            b'T' => matches!(second, b'A'),
            b'W' => matches!(second, b'C' | b'L' | b'Q' | b'R'),
            _ => false,
        },
    }
}

/// Whether a command, as the tokenizer reads it, is ZPL to keep: a known command, its name
/// in one case (`^FO` or `^fo`, not `~Ja` as in `~Jansen`), and parameters of the shape the
/// command takes. Anything else is text that happens to follow a `^` or `~`.
///
/// The shapes are loose where the command is rare and strict where text looks like ZPL: a
/// parameter is a number, a single character, a file name or path (`R:LOGO.GRF`, `E:*.*`),
/// or hex with a digit (`3005FB63`); letters are in the case of the name. Commands without
/// parameters take none, image data must be hex (ZPL compressed), `:Z64:` or `:B64:` data,
/// and the counts in front of it numbers. Data and comments (^FD, ^FV, ^FX, ^SN) are always
/// scrambled, so they take anything.
fn keeps_shape(prefix: CommandPrefix, name: &str, params: &[&str]) -> bool {
    if !known_command(prefix, name) {
        return false;
    }
    let letters = || name.bytes().filter(u8::is_ascii_alphabetic);
    let lower = letters().all(|b| b.is_ascii_lowercase());
    if !lower && !letters().all(|b| b.is_ascii_uppercase()) {
        return false;
    }
    let shape = Shape { lower };
    let p = |i: usize| params.get(i).map_or("", |p| p.trim());
    let all = |from: usize, f: &dyn Fn(&str) -> bool| params.iter().skip(from).all(|p| f(p.trim()));
    let upper = |b: &[u8]| -> [u8; 2] {
        match *b {
            [a] => [a.to_ascii_uppercase(), 0],
            [a, b, ..] => [a.to_ascii_uppercase(), b.to_ascii_uppercase()],
            [] => [0, 0],
        }
    };
    let generic = |p: &str| shape.param(p);
    let file = |p: &str| shape.param(p) || shape.file(p);
    match (prefix, &upper(name.as_bytes())) {
        (CommandPrefix::Caret, b"FD" | b"FV" | b"FX" | b"SN" | b"KN" | b"NN") => true,
        // No parameters.
        (CommandPrefix::Caret, b"FS" | b"FR" | b"HH" | b"XB" | b"PH" | b"PP")
        | (
            CommandPrefix::Tilde,
            b"JA" | b"HS" | b"PR" | b"PS" | b"HI" | b"HM" | b"HB" | b"HD" | b"HU" | b"JC" | b"JE" | b"JL" | b"JN" | b"JO" | b"JP"
            | b"JR" | b"JX" | b"JB" | b"JQ" | b"JG" | b"WC" | b"WL" | b"KB" | b"NT" | b"DN" | b"PH" | b"PP",
        ) => all(0, &str::is_empty),
        // ^A takes the font and orientation in one: ^A0N, ^ADN, ^A@N.
        (CommandPrefix::Caret, [b'A', 0]) => shape.font(p(0)) && all(1, &file),
        // ^FN1, or with a prompt ^FN1"Name" (scrambled in `anonymize`).
        (CommandPrefix::Caret, b"FN") => {
            let n = p(0).bytes().take_while(u8::is_ascii_digit).count();
            (n == p(0).len() || p(0)[n..].starts_with('"')) && all(1, &generic)
        }
        // ^SFa,b: the mask (`dd%%DD`) and the increment.
        (CommandPrefix::Caret, b"SF") => {
            p(0).bytes().all(|b| b"dDhHoOaAnN%".contains(&b)) && p(1).bytes().all(|b| b.is_ascii_alphanumeric()) && params.len() <= 2
        }
        (CommandPrefix::Tilde, b"HQ") => p(0).len() <= 2 && p(0).bytes().all(|b| shape.letter(b)) && params.len() <= 1,
        // ^GFa,b,c,d,data: binary (B) and compressed binary (C) data can be any bytes.
        (CommandPrefix::Caret, b"GF") => {
            let format = p(0).to_ascii_uppercase();
            matches!(format.as_str(), "A" | "B" | "C")
                && (1..4).all(|i| number(p(i)))
                && (format != "A" || image_data(p(4), p(2), p(3)))
                && params.len() <= 5
        }
        // ~DGd:o.x,t,w,data
        (CommandPrefix::Tilde, b"DG") => shape.file(p(0)) && number(p(1)) && number(p(2)) && image_data(p(3), p(1), p(2)) && params.len() <= 4,
        // ~DYd:o,f,x,t,w,data: data in ASCII hex (A) or PNG as hex (P) is checked.
        (CommandPrefix::Tilde, b"DY") => {
            let format = p(1).to_ascii_uppercase();
            shape.file(p(0))
                && matches!(format.as_str(), "A" | "B" | "C" | "P")
                && p(2).len() == 1
                && number(p(3))
                && (p(4).is_empty() || number(p(4)))
                && (!matches!(format.as_str(), "A" | "P") || image_data(p(5), p(3), p(4)))
                && params.len() <= 6
        }
        // ~DUd:o.x,s,data and the like: fonts and encodings in hex.
        (CommandPrefix::Tilde, b"DU" | b"DT" | b"DE" | b"DS") => {
            shape.file(p(0)) && number(p(1)) && image_data(p(2), p(1), "") && (params.len() <= 3 || all(3, &hex))
        }
        // ~DBd:o.x,a,h,w,base,space,#char,©,data: bitmap font, glyphs as `#xxxx.h.w.x.y.i.data`.
        (CommandPrefix::Tilde, b"DB") => {
            shape.file(p(0))
                && p(1).len() <= 1
                && (2..7).all(|i| p(i).is_empty() || number(p(i)))
                && all(8, &|p| p.bytes().all(|b| b.is_ascii_hexdigit() || b == b'#' || b == b'.'))
        }
        // The CC, CT and CD character is read by the tokenizer, and may be anything.
        (_, b"CC" | b"CT" | b"CD") => true,
        // Commands that name stored objects, which may go without device and extension.
        (
            CommandPrefix::Caret,
            b"XG" | b"IL" | b"IM" | b"IS" | b"ID" | b"DF" | b"XF" | b"TO" | b"WD" | b"HW" | b"HY" | b"HF" | b"SE" | b"CW" | b"FL" | b"HZ",
        ) => all(0, &file),
        _ => all(0, &generic),
    }
}

/// Parameter shapes for a command whose name is in lowercase (`lower`) or uppercase.
#[derive(Clone, Copy)]
struct Shape {
    lower: bool,
}

impl Shape {
    /// An ASCII letter in the case of the command name (or a character that is no letter).
    fn letter(self, b: u8) -> bool {
        !b.is_ascii_alphabetic() || b.is_ascii_uppercase() != self.lower
    }

    /// A parameter most commands could take: nothing, one character, a number (`-10`,
    /// `2.5`, `192.168.0.1`), hex with a digit in it, or a path with a device or extension.
    fn param(self, p: &str) -> bool {
        let b = p.as_bytes();
        p.chars().nth(1).is_none()
            || number(p)
            || (b.iter().all(u8::is_ascii_hexdigit) && b.iter().any(u8::is_ascii_digit) && b.iter().all(|&b| self.letter(b)))
            || path(p)
    }

    /// A stored object: a path, or a bare name like `LOGO` in the case of the command.
    fn file(self, p: &str) -> bool {
        path(p) || (1..=16).contains(&p.len()) && p.bytes().all(|b| (b.is_ascii_alphanumeric() || b == b'_' || b == b'-') && self.letter(b))
    }

    /// The font and orientation of ^A: `0`, `0N`, `DN`, `@N`.
    fn font(self, p: &str) -> bool {
        match *p.as_bytes() {
            [f] => f == b'@' || f.is_ascii_digit() || f.is_ascii_alphabetic() && self.letter(f),
            [f, o] => {
                (f == b'@' || f.is_ascii_digit() || f.is_ascii_alphabetic() && self.letter(f))
                    && b"NRIB".contains(&o.to_ascii_uppercase())
                    && self.letter(o)
            }
            _ => false,
        }
    }
}

/// A number: an optional sign, then digits and dots with at least one digit.
fn number(p: &str) -> bool {
    let digits = p.strip_prefix(['-', '+']).unwrap_or(p);
    digits.bytes().any(|b| b.is_ascii_digit()) && digits.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

fn hex(p: &str) -> bool {
    p.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A file with a device (`R:LOGO.GRF`, `E:*.*`, `B:`) or a name with an extension
/// (`LOGO.GRF`).
fn path(p: &str) -> bool {
    let name_char = |b: &u8| b.is_ascii_alphanumeric() || b"_-$*?".contains(b);
    match p.as_bytes() {
        [d, b':', rest @ ..] => d.is_ascii_alphabetic() && rest.iter().all(|b| name_char(b) || *b == b'.'),
        b => match b.iter().position(|&b| b == b'.') {
            Some(dot) => {
                let (name, ext) = (&b[..dot], &b[dot + 1..]);
                !name.is_empty() && name.iter().all(name_char) && (1..=3).contains(&ext.len()) && ext.iter().all(name_char)
            }
            None => false,
        },
    }
}

/// Image or font data of `bytes` bytes in rows of `row` bytes: ASCII hex, optionally ZPL
/// compressed (repeat counts G-Y and g-z in front of a digit, `,` `!` `:` for a row), that
/// does not decode to more than `bytes` and a row (printers ignore the rest, and labels
/// have some); or `:Z64:`/`:B64:` base64 with its CRC. Line breaks
/// may be anywhere. Letters are mostly repeat counts, so the length is what tells text from
/// an image: `Hello` would be thousands of nibbles.
fn image_data(data: &str, bytes: &str, row: &str) -> bool {
    if let Some(encoded) = data.strip_prefix(":Z64:").or_else(|| data.strip_prefix(":B64:")) {
        let (base64, crc) = encoded.split_once(':').unwrap_or((encoded, ""));
        return base64.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b) || b.is_ascii_whitespace())
            && crc.trim().bytes().all(|b| b.is_ascii_hexdigit());
    }
    let Ok(bytes) = bytes.parse::<u64>() else { return false };
    let row = row.parse::<u64>().ok().filter(|&r| r > 0).unwrap_or(bytes.max(1)) * 2;
    let (mut nibbles, mut count) = (0u64, 0u64);
    for b in data.bytes() {
        match b {
            b'0'..=b'9' | b'A'..=b'F' | b'a'..=b'f' => {
                nibbles += count.max(1);
                count = 0;
            }
            b'G'..=b'Y' => count += (b - b'F') as u64,
            b'g'..=b'z' => count += (b - b'f') as u64 * 20,
            b',' | b'!' if count == 0 => nibbles += row - nibbles % row,
            b':' if count == 0 => nibbles += row,
            b if b.is_ascii_whitespace() => {}
            _ => return false,
        }
        if nibbles > bytes * 2 + row {
            return false;
        }
    }
    count == 0
}

/// `text`, the name and parameters of an unknown command, scrambled like other text. Should
/// the new name be a command (the tokenizer reads it as [`command_name`] does), its first
/// letter becomes a Q, which no ZPL command starts with.
fn unknown_command_text(prefix: CommandPrefix, text: &str, words: &Words) -> String {
    let mut scrambled = Field::default().scramble(text, words);
    if known_command(prefix, command_name(&scrambled))
        && let Some(c) = scrambled.chars().next()
    {
        scrambled.replace_range(..c.len_utf8(), if c.is_lowercase() { "q" } else { "Q" });
    }
    scrambled
}

/// The command name at the start of `text`, read as the tokenizer reads it: one character,
/// just `A` if it is an A, else up to two ASCII letters, or B and a digit.
fn command_name(text: &str) -> &str {
    let Some(first) = text.chars().next() else { return text };
    let mut end = first.len_utf8();
    if !first.eq_ignore_ascii_case(&'A') {
        let next = text.as_bytes().get(end).copied();
        if next.is_some_and(|b| b.is_ascii_alphabetic()) || first.eq_ignore_ascii_case(&'B') && next.is_some_and(|b| b.is_ascii_digit()) {
            end += 1;
        }
    }
    &text[..end]
}

/// The anonymized ZPL: the source, with slices of it replaced in order.
struct Output<'a> {
    source: &'a str,
    text: String,
    /// Bytes of `source` copied or replaced so far.
    copied: usize,
}

impl Output<'_> {
    /// Replaces `slice`, which must be part of `source` after everything replaced so far.
    fn replace(&mut self, slice: &str, with: String) {
        let start = slice.as_ptr() as usize - self.source.as_ptr() as usize;
        debug_assert!(start >= self.copied && start + slice.len() <= self.source.len());
        self.text.push_str(&self.source[self.copied..start]);
        self.text.push_str(&with);
        self.copied = start + slice.len();
    }

    fn finish(mut self) -> String {
        self.text.push_str(&self.source[self.copied..]);
        self.text
    }
}

/// What the commands of the current field (up to ^FS) say about its data.
#[derive(Default)]
struct Field {
    /// The barcode command, e.g. `BC`; `None` for text.
    barcode: Option<String>,
    /// The ^FH hex escape indicator.
    hex: Option<char>,
    /// The ^FC clock indicators.
    clock: Vec<char>,
    /// The ^BX escape character (quality 200).
    escape: Option<char>,
    /// RFID data in hex.
    hex_data: bool,
}

impl Field {
    fn scramble(&self, data: &str, words: &Words) -> String {
        let barcode = self.barcode.as_deref();
        let mut out = String::with_capacity(data.len());
        let switches = if barcode == Some("BQ") { qr_switches(data) } else { 0 };
        out.push_str(&data[..switches]);
        let chars: Vec<char> = data[switches..].chars().collect();
        let mut word = String::new();
        let flush = |word: &mut String, out: &mut String| {
            out.push_str(&words.scramble(word, self.hex_data));
            word.clear();
        };
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            // A run of ^FH escapes is decoded as a whole: one UTF-8 character can take several.
            if let Some(indicator) = self.hex.filter(|&h| h == c && hex_escape(&chars, i)) {
                flush(&mut word, &mut out);
                let lower = chars[i + 1..i + 3].iter().any(char::is_ascii_lowercase);
                let mut bytes = Vec::new();
                while i < chars.len() && chars[i] == indicator && hex_escape(&chars, i) {
                    bytes.push((hex_value(chars[i + 1]) << 4) | hex_value(chars[i + 2]));
                    i += 3;
                }
                for b in words.scramble_bytes(&bytes) {
                    out.push(indicator);
                    out.push_str(&if lower { format!("{b:02x}") } else { format!("{b:02X}") });
                }
                continue;
            }
            let keep = if self.clock.contains(&c) || barcode == Some("BC") && c == '>' {
                2
            } else if Some(c) == self.escape {
                // `~dNNN` is a character by its decimal code.
                if chars.get(i + 1).is_some_and(|d| d.eq_ignore_ascii_case(&'d')) { 5 } else { 2 }
            } else if barcode.is_some() && c == '(' {
                application_identifier(&chars, i)
            } else {
                0
            };
            if keep > 0 {
                flush(&mut word, &mut out);
                out.extend(&chars[i..(i + keep).min(chars.len())]);
                i += keep;
                continue;
            }
            if c.is_alphanumeric() {
                word.push(c);
            } else {
                flush(&mut word, &mut out);
                out.push(c);
            }
            i += 1;
        }
        flush(&mut word, &mut out);
        let digits = match barcode {
            Some("BE") => 13,
            Some("B8") => 8,
            Some("BU") => 12,
            Some("BR") => 14,
            _ => 0,
        };
        if digits > 0 && out.len() == digits && out.bytes().all(|b| b.is_ascii_digit()) {
            let check = gs1_check_digit(&out.as_bytes()[..digits - 1]);
            out.replace_range(digits - 1.., &check.to_string());
        }
        out
    }
}

/// Length in bytes of the switches in front of ^BQ data, as png-renderer's `qr::parse`
/// reads them: mixed mode `Diijjxx,`, then `<ec><input>,`, and with manual input the
/// character mode (`N`, `A`, `K`, or `B` and a four digit byte count).
fn qr_switches(data: &str) -> usize {
    let b = data.as_bytes();
    let mut n = if b.len() > 7 && b[0] == b'D' && b[7] == b',' { 8 } else { 0 };
    if b.len() >= n + 3 && b[n + 2] == b',' {
        let manual = b[n + 1] == b'M';
        n += 3;
        if manual {
            match b.get(n) {
                Some(b'N' | b'A' | b'K') => n += 1,
                Some(b'B') if b.len() >= n + 5 && b[n + 1..n + 5].iter().all(u8::is_ascii_digit) => n += 5,
                _ => {}
            }
        }
    }
    if data.is_char_boundary(n) { n } else { 0 }
}

/// Length of a GS1 application identifier in brackets at `i`, such as `(01)`, else 0.
fn application_identifier(chars: &[char], i: usize) -> usize {
    let digits = chars[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
    if (2..=4).contains(&digits) && chars.get(i + 1 + digits) == Some(&')') { digits + 2 } else { 0 }
}

fn hex_escape(chars: &[char], i: usize) -> bool {
    i + 2 < chars.len() && chars[i + 1].is_ascii_hexdigit() && chars[i + 2].is_ascii_hexdigit()
}

fn hex_value(c: char) -> u8 {
    c.to_digit(16).unwrap_or(0) as u8
}

/// The GS1 check digit for `digits` (without it): weights 3 and 1 from the right.
fn gs1_check_digit(digits: &[u8]) -> u8 {
    let sum: u32 = digits.iter().rev().enumerate().map(|(i, d)| (d - b'0') as u32 * if i % 2 == 0 { 3 } else { 1 }).sum();
    ((10 - sum % 10) % 10) as u8
}

/// Replacements for words, derived from the key and the word.
struct Words<'k> {
    key: &'k [u8; 32],
}

impl Words<'_> {
    fn stream(&self, kind: u8, input: &[u8]) -> Stream {
        let seed: [u8; 32] = Sha256::new().chain_update(self.key).chain_update([kind]).chain_update(input).finalize().into();
        Stream { seed, block: [0; 32], used: 32, counter: 0 }
    }

    fn scramble(&self, word: &str, hex: bool) -> String {
        if word.is_empty() {
            return String::new();
        }
        let mut stream = self.stream(b'w', word.as_bytes());
        word.chars().map(|c| if hex { hex_digit(c, &mut stream) } else { replace(c, &mut stream) }).collect()
    }

    /// Bytes from ^FH escapes: as UTF-8 text if they are, else byte by byte (only ASCII
    /// letters and digits are replaced then).
    fn scramble_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        let mut stream = self.stream(b'h', bytes);
        match std::str::from_utf8(bytes) {
            Ok(text) => text.chars().map(|c| replace(c, &mut stream)).collect::<String>().into_bytes(),
            Err(_) => bytes.iter().map(|&b| if b.is_ascii_alphanumeric() { replace(b as char, &mut stream) as u8 } else { b }).collect(),
        }
    }
}

/// A random character of the same kind as `c`; anything but letters and digits stays.
fn replace(c: char, stream: &mut Stream) -> char {
    match c {
        '0'..='9' => (b'0' + stream.below(10) as u8) as char,
        'A'..='Z' => (b'A' + stream.below(26) as u8) as char,
        'a'..='z' => (b'a' + stream.below(26) as u8) as char,
        c if c.is_alphabetic() => same_script(c, stream),
        c if c.is_numeric() => (b'0' + stream.below(10) as u8) as char,
        c => c,
    }
}

/// A letter from the same block of 128 code points as `c` (so the same script, and as
/// many UTF-8 bytes) with the same case; an ASCII letter if a few tries find none.
fn same_script(c: char, stream: &mut Stream) -> char {
    let block = c as u32 & !0x7F;
    for _ in 0..32 {
        if let Some(r) = char::from_u32(block + stream.below(128))
            && r.is_alphabetic()
            && r.is_uppercase() == c.is_uppercase()
            && r.is_lowercase() == c.is_lowercase()
        {
            return r;
        }
    }
    let base = if c.is_uppercase() { b'A' } else { b'a' };
    (base + stream.below(26) as u8) as char
}

fn hex_digit(c: char, stream: &mut Stream) -> char {
    match c {
        'a'..='f' => (b'a' + stream.below(6) as u8) as char,
        'A'..='F' => (b'A' + stream.below(6) as u8) as char,
        c => replace(c, stream),
    }
}

/// Random numbers: SHA-256 of the seed and a counter.
struct Stream {
    seed: [u8; 32],
    block: [u8; 32],
    used: usize,
    counter: u64,
}

impl Stream {
    fn below(&mut self, n: u32) -> u32 {
        if self.used + 4 > self.block.len() {
            self.block = Sha256::new().chain_update(self.seed).chain_update(self.counter.to_le_bytes()).finalize().into();
            self.counter += 1;
            self.used = 0;
        }
        let bytes = [self.block[self.used], self.block[self.used + 1], self.block[self.used + 2], self.block[self.used + 3]];
        self.used += 4;
        u32::from_le_bytes(bytes) % n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    fn run(zpl: &str) -> String {
        anonymize(zpl, &KEY).zpl
    }

    /// The field data of every ^FD in `zpl`.
    fn fields(zpl: &str) -> Vec<&str> {
        Tokenizer::new(zpl).filter_map(|t| if let Token::FieldData { data, .. } = t { Some(data) } else { None }).collect()
    }

    fn same_shape(a: &str, b: &str) -> bool {
        a.chars().count() == b.chars().count()
            && a.chars().zip(b.chars()).all(|(x, y)| {
                x.is_ascii_digit() == y.is_ascii_digit()
                    && x.is_uppercase() == y.is_uppercase()
                    && x.is_lowercase() == y.is_lowercase()
                    && (x.is_alphanumeric() || x == y)
            })
    }

    #[test]
    fn replaces_text_but_keeps_its_shape_and_the_commands() {
        let zpl = "^XA\n^FO50,60^A0N,30,30^FDJan de Vries, Kerkstraat 12^FS\n^FO50,100^FDtel. 06-12345678^FS\n^XZ";
        let out = run(zpl);
        assert_eq!(out.replace(|c: char| c.is_alphanumeric(), "x"), zpl.replace(|c: char| c.is_alphanumeric(), "x"));
        assert!(out.starts_with("^XA\n^FO50,60^A0N,30,30^FD"));
        for (a, b) in fields(zpl).iter().zip(fields(&out)) {
            assert!(same_shape(a, b), "{a} -> {b}");
            assert_ne!(*a, b);
        }
        assert!(!out.contains("Vries") && !out.contains("12345678"));
    }

    #[test]
    fn same_word_same_replacement_and_another_key_another() {
        let zpl = "^XA^FDOrder 4711^FS^BCN,50^FD4711^FS^XZ";
        let f = fields(&run(zpl)).into_iter().map(String::from).collect::<Vec<_>>();
        assert_eq!(&f[0][6..], f[1]);
        assert_ne!(run(zpl), anonymize(zpl, &[8; 32]).zpl);
        assert_eq!(run(zpl), run(zpl));
    }

    #[test]
    fn comments_serials_and_stray_text() {
        let out = run("^XA^FXcustomer Piet^FS^SN0001234,1,Y^FS^XZ\nPiet");
        assert!(!out.contains("Piet") && !out.contains("customer") && !out.contains("1234"));
        assert!(out.contains(",1,Y^FS"));
    }

    #[test]
    fn hex_escapes_stay_valid() {
        let out = run("^XA^FH^FDM_c3_bcller_5F_7E^FS^FH\\^FD\\41B^FS^XZ");
        let f = fields(&out);
        // ü (two bytes) stays a two byte letter, _5F and _7E are not letters.
        let decoded = |s: &str, ind: char| {
            let mut bytes = Vec::new();
            let mut chars = s.chars().peekable();
            while let Some(c) = chars.next() {
                if c == ind {
                    let h: String = chars.by_ref().take(2).collect();
                    bytes.push(u8::from_str_radix(&h, 16).unwrap());
                } else {
                    bytes.extend(c.to_string().bytes());
                }
            }
            String::from_utf8(bytes).unwrap()
        };
        let a = decoded(f[0], '_');
        assert_eq!(a.chars().count(), 8, "{a}");
        assert!(a.ends_with("_~") && !a.starts_with("Müller"));
        assert!(a.chars().nth(1).is_some_and(|c| !c.is_ascii() && c.is_lowercase()), "{a}");
        assert!(f[0][1..].starts_with("_c"), "{}", f[0]);
        assert_eq!(decoded(f[1], '\\').len(), 2);
    }

    #[test]
    fn qr_switches_stay() {
        let out = run("^XA^BQN,2,4^FDQA,https://example.com/track/ABC123^FS^BQN,2,4^FDMM,B0005hello^FS^BQ^FDD03048F,LM,N0123^FS^XZ");
        let f = fields(&out);
        assert!(f[0].starts_with("QA,") && f[0].contains("://") && !f[0].contains("example"));
        assert!(f[1].starts_with("MM,B0005") && !f[1].ends_with("hello"));
        assert!(f[2].starts_with("D03048F,LM,N") && f[2].len() == 16);
    }

    #[test]
    fn code128_invocations_and_application_identifiers_stay() {
        let f = run("^XA^BCN,50,Y,N,N,D^FD>;>8(01)12345678901231(10)AB^FS^XZ");
        let f = fields(&f)[0];
        assert!(f.starts_with(">;>8(01)") && f.contains("(10)") && !f.contains("12345678901231"));
    }

    #[test]
    fn check_digits_are_correct_again() {
        let out = run("^XA^BEN,50^FD5901234123457^FS^B8^FD96385074^FS^XZ");
        for f in fields(&out) {
            let d = f.as_bytes();
            assert_eq!(gs1_check_digit(&d[..d.len() - 1]), d[d.len() - 1] - b'0', "{f}");
        }
        assert!(!out.contains("5901234123457"));
    }

    #[test]
    fn graphics_stay_and_are_counted() {
        let zpl = "^XA^FO0,0^GFA,8,8,1,FFAA5500FFAA5500^FS~DGR:LOGO.GRF,2,1,FF00^XZ";
        let a = anonymize(zpl, &KEY);
        assert_eq!(a.zpl, zpl);
        assert_eq!(a.graphics, 2);
    }

    #[test]
    fn clock_and_data_matrix_escapes_stay() {
        let out = run("^XA^FC%^FDPrinted %Y-%m-%d by Ann^FS^BXN,5,200^FD~1ABC~d065^FS^XZ");
        let f = fields(&out);
        assert!(f[0].contains(" %Y-%m-%d ") && !f[0].contains("Ann"));
        assert!(f[1].starts_with("~1") && f[1].ends_with("~d065") && !f[1].contains("ABC"));
    }

    #[test]
    fn other_scripts_stay_in_their_script() {
        let out = run("^XA^CI28^FDИван Ελένη^FS^XZ");
        let f = fields(&out)[0];
        assert!(f.chars().take(4).all(|c| ('\u{400}'..'\u{480}').contains(&c)), "{f}");
        assert!(f.chars().next().unwrap().is_uppercase() && f.chars().nth(1).unwrap().is_lowercase());
        assert!(!f.contains("Иван"));
    }

    #[test]
    fn changed_prefixes() {
        let out = run("^XA^CC#\n#FO1,1#FDSecret#FS#XZ");
        assert!(out.starts_with("^XA^CC#\n#FO1,1#FD") && !out.contains("Secret"));
    }

    #[test]
    fn empty_and_unfinished_fields() {
        assert_eq!(run("^XA^FD^FS^FD"), "^XA^FD^FS^FD");
        assert_eq!(run(""), "");
        assert_eq!(run("^XA^BQN^FDQA^FS^BQ^FDD0^FS^FH^FD_4^FS^XZ").len(), "^XA^BQN^FDQA^FS^BQ^FDD0^FS^FH^FD_4^FS^XZ".len());
    }

    #[test]
    fn stray_prefixes_in_text_do_not_keep_it() {
        // A `~` ends a ^FX comment and a `^` ends field data: what follows reads as a
        // command, but is text.
        let zpl = "^XA^FXCall Jan~Smith at 0612345678^FS^FO1,1^FDMail ^Kees now^FS^XZ";
        let out = run(zpl);
        assert!(!out.contains("Smith") && !out.contains("mith") && !out.contains("Kees") && !out.contains("ees"), "{out}");
        assert!(!out.contains("0612345678") && !out.contains("Jan"), "{out}");
        assert_eq!(out.replace(|c: char| c.is_alphanumeric(), "x"), zpl.replace(|c: char| c.is_alphanumeric(), "x"));
        assert!(out.starts_with("^XA^FX") && out.contains("^FS^FO1,1^FD") && out.ends_with("^FS^XZ"), "{out}");
        // The scrambled names are no commands either.
        for token in Tokenizer::new(&out) {
            if let Token::Command { prefix, name, .. } = token {
                assert!(["FX", "FO", "FD"].contains(&name) || !known_command(prefix, name), "{name} in {out}");
            }
        }
    }

    #[test]
    fn scrambled_unknown_command_never_becomes_a_command() {
        // Whatever the key, a made-up name stays made up (single `A` names change length).
        for k in 0..64u8 {
            for zpl in ["^XA^FXa~Ab cd~Xy 12^FS^XZ", "^XA^FDx^Ky^FS^XZ", "~Qq ~Ve"] {
                let out = anonymize(zpl, &[k; 32]).zpl;
                let commands = |s: &str| {
                    Tokenizer::new(s).filter_map(|t| if let Token::Command { prefix, name, .. } = t { Some(known_command(prefix, name)) } else { None }).collect::<Vec<_>>()
                };
                assert_eq!(commands(&out).iter().filter(|&&k| k).count(), commands(zpl).iter().filter(|&&k| k).count(), "{out}");
            }
        }
    }

    #[test]
    fn known_commands_keep_their_parameters() {
        let zpl = "^XA^PW800^LL1200^MMT^PON^CI28^LH0,0^FO10,10^GB100,50,3^FS~SD15~JSN^XZ";
        assert_eq!(run(zpl), zpl);
    }

    #[test]
    fn rfid_hex_stays_hex() {
        let out = run("^XA^RFW,H^FD3005FB63AC1F3681EC880468^FS^XZ");
        let f = fields(&out)[0];
        assert!(f.chars().all(|c| c.is_ascii_hexdigit()) && f != "3005FB63AC1F3681EC880468");
    }

    #[test]
    fn stray_prefixes_spelling_real_commands_are_text() {
        // A real command name followed by text that it does not take: the name is text too.
        let cases: [(&str, &[&str]); 9] = [
            ("^XA^FXx~DGR:A.GRF,2,1,Hello there^FS^XZ", &["Hello", "there"]),
            ("^XA^FXx~DGR:A.GRF,2,1,Call 0612345678^FXy^GFA,8,8,1,Bel 0612345678^FS^XZ", &["Call", "Bel", "0612345678"]),
            ("^XA^FXCall Jan~Jansen at 0612345678^FS^XZ", &["Jansen", "ansen", "nsen", "0612345678", "~Ja", "~JA"]),
            ("^XA^FXCall~HSandra Visser^FS^XZ", &["Sandra", "andra", "Visser", "~HS"]),
            ("^XA^FXnote~DGerrit 0612345678^FS^XZ", &["errit", "0612345678", "~DG"]),
            ("^XA^FO1,1^FDPiet ^Bakker 0612345678^FS^XZ", &["Piet", "akker", "kker", "0612345678", "^Ba"]),
            ("^XA^FX ~PRivate^FS^XZ", &["ivate", "~PR"]),
            ("^XA^FDto ^BAKKER^FS^FDx ~DGR:A.GRF,2,1,Hello there^FS^FDy ^XGerrit^FS^XZ", &["BAKKER", "KKER", "Hello", "there", "errit"]),
            ("^xa^fdcall ~jansen^fs^fxsee ~prive^fs^xz", &["jansen", "nsen", "prive", "rive"]),
        ];
        for k in 0..16u8 {
            for (zpl, gone) in cases {
                let a = anonymize(zpl, &[k; 32]);
                for g in gone {
                    assert!(!a.zpl.contains(g), "{g} in {} (from {zpl})", a.zpl);
                }
                assert_eq!(a.graphics, 0, "{}", a.zpl);
                assert_eq!(a.zpl.replace(|c: char| c.is_alphanumeric(), "x"), zpl.replace(|c: char| c.is_alphanumeric(), "x"));
                assert!(a.zpl.starts_with(&zpl[..3]) && a.zpl.ends_with(&zpl[zpl.len() - 3..]), "{}", a.zpl);
                // No command left in the output that was text in the input.
                for token in Tokenizer::new(&a.zpl) {
                    if let Token::Command { prefix, name, .. } = token {
                        assert!(!known_command(prefix, name) || ["FX", "FO", "FD", "xa", "fd", "fx", "fs", "xz"].contains(&name), "{name} in {}", a.zpl);
                    }
                }
            }
        }
    }

    #[test]
    fn commands_in_field_data_and_comments_are_text() {
        // Up to ^FS, whatever follows a `^` or `~` in a field or on a comment's line is
        // text, however much it looks like a command with parameters.
        let cases: &[(&str, &[&str])] = &[
            ("^XA^FO1,1^FDDHR ^SEBASTIAAN^FS^XZ", &["SEBASTIAAN", "BASTIAAN", "ASTIAAN", "^SE", "DHR"]),
            ("^XA^FO1,1^FDMevr. ^ISABEL^FS^XZ", &["ISABEL", "SABEL", "^IS"]),
            ("^XA^FO1,1^FD^IMKE de Vries^FS^XZ", &["IMKE", "^IM", "Vries"]),
            ("^XA^FO1,1^FDMevr. ^ILONA^FS^XZ", &["ILONA", "LONA", "^IL"]),
            ("^XA^FO1,1^FDdhr ^HFRANK^FS^XZ", &["FRANK", "RANK", "^HF"]),
            ("^XA^FO1,1^FDdhr ^XGERRIT^FS^XZ", &["GERRIT", "ERRIT", "^XG"]),
            ("^XA^FO1,1^FDdhr ^TOM^FS^XZ", &["TOM", "^TO"]),
            ("^XA^FXklant ^ISABEL^FS^XZ", &["ISABEL", "SABEL", "^IS"]),
            ("^XA^FXklant ^ILONA\n^FO1,1^FDx^FS^XZ", &["ILONA", "LONA", "^IL"]),
            ("^XA^FO1,1^FDPiet ^by 0612345678^FS^XZ", &["Piet", "0612345678", "^by"]),
            ("^XA^FO1,1^FDPIET ^BY 0612345678^FS^XZ", &["PIET", "0612345678", "^BY"]),
            ("^XA^FXCall ~jd 0612345678^FS^XZ", &["Call", "0612345678", "~jd"]),
            ("^XA^FXbel ~sd 0612345678\n^FO1,1^FDx^FS^XZ", &["0612345678", "~sd"]),
            ("^XA^FO1,1^FDGeb. ^CI 12.05.1980^FS^XZ", &["12.05.1980", "1980", "^CI"]),
            ("^XA^FO1,1^FDx ^BABE^FS^XZ", &["BABE", "^BA"]),
            ("^XA^FO1,1^FDx ^GFA,2,2,1,BEEF^FS^XZ", &["BEEF", "^GF"]),
            ("^XA^FXx ~DGR:A.GRF,2,1,CAFE^FS^XZ", &["CAFE", "~DG"]),
            ("^XA^FO1,1^FDtel ^FT 0612345678^FS^XZ", &["0612345678", "^FT"]),
            ("^XA^FO1,1^FDMevr. ^SFANNA^FS^XZ", &["ANNA", "^SF"]),
            ("^xa^fo1,1^fdpiet ^by 0612345678^fs^xz", &["piet", "0612345678", "^by"]),
        ];
        for k in 0..16u8 {
            for (zpl, gone) in cases {
                let a = anonymize(zpl, &[k; 32]);
                for g in *gone {
                    assert!(!a.zpl.contains(g), "{g} in {} (from {zpl})", a.zpl);
                }
                assert_eq!(a.graphics, 0, "{}", a.zpl);
                assert_eq!(a.zpl.replace(|c: char| c.is_alphanumeric(), "x"), zpl.replace(|c: char| c.is_alphanumeric(), "x"));
                assert!(a.zpl.starts_with(&zpl[..6]) && a.zpl.ends_with(&zpl[zpl.len() - 6..]), "{}", a.zpl);
                assert!(!zpl.contains("\n^FO1,1^FD") || a.zpl.contains("\n^FO1,1^FD"), "{}", a.zpl);
            }
        }
    }

    #[test]
    fn fields_end_where_zpl_ends_them() {
        // A new field (^FO, ^FT) or the end of the label ends a field without ^FS, a line
        // break ends a comment, and ^SF belongs to its field.
        for zpl in [
            "^XA^FO1,1^FDFirst^FT10,20^FDNext^FS^XZ",
            "^XA^FO1,1^FDFirst^FT^FDNext^FS^XZ",
            "^XA^FO1,1^FDFirst^XZ^XA^FO2,2^FDx^FS^XZ",
            "^XA^FX Top section\n^CF0,60^FO50,50^GB100,100,100^FS^XZ",
            "^XA^FO1,1^FDZZ99^SFdddd,1^FS^FO2,2^FDA1^SFAAd,1^FS^XZ",
        ] {
            assert_eq!(skeleton(&run(zpl)), skeleton(zpl), "{zpl}");
            let mut context = Context::default();
            for t in Tokenizer::new(zpl) {
                assert!(!context.is_text(zpl, &t), "{t:?} in {zpl}");
            }
        }
    }

    #[test]
    fn genuine_commands_of_every_shape_stay() {
        let zpl = "~HS~JA^XA^A0N,30,30^ADN,36^A@N,30,30,E:ARIAL.TTF^a0n,20^CWX,E:ANMDJ.TTF^FWN^LH0,0^LS-10^BY2,2.5,50\
            ^XGR:LOGO.GRF,1,1^XGLOGO,2,2^IME:IMG.PNG^DFR:FORM.ZPL^XFR:FORM.ZPL^IDR:*.*^HZO,R:FORM.ZPL\
            ^SFdd%%DD,1^FN1^RS8,B30^RFW,H,2,4^RZ1,12AB34CD^NS192.168.0.1^SC9600,8,N,1,X,N\
            ~HQES^CI28^PQ1,0,1,Y^MMT^MNY^JUS^GFA,4,4,1,:Z64:eJxjYGAAAAAEAAE=:5A9C^FS\
            ~DGR:A.GRF,6,2,FF\n,!:^FS~DGR:B.GRF,40,2,hF^FS~DYE:LOGO,A,P,4,,89504E47^XZ";
        let a = anonymize(zpl, &KEY);
        assert_eq!(a.zpl, zpl);
        assert_eq!(a.graphics, 4);
    }

    #[test]
    fn free_text_settings_and_prompts_are_scrambled() {
        let out = run("^XA^KNWarehouse,Jan Smit^NNPrinter01,Piet^FN1\"Customer name\"^FS^XZ");
        assert!(out.starts_with("^XA^KN") && out.contains("^NN") && out.contains("^FN1\""), "{out}");
        for word in ["Warehouse", "Smit", "Piet", "Customer"] {
            assert!(!out.contains(word), "{word} in {out}");
        }
    }

    /// Commands, outside data and comments, as (prefix, name, parameters); text and
    /// scrambled data only by kind.
    fn skeleton(zpl: &str) -> Vec<String> {
        let mut context = Context::default();
        Tokenizer::new(zpl)
            .map(|t| (context.is_text(zpl, &t), t))
            .map(|(text, t)| match t {
                Token::Command { prefix, name, params, .. } if !text && keeps_shape(prefix, name, &params) => {
                    let upper = name.to_ascii_uppercase();
                    if ["FD", "FV", "FX", "SN", "KN", "NN", "FN"].contains(&upper.as_str()) {
                        format!("{prefix:?}{name} {}", params.len())
                    } else {
                        format!("{prefix:?}{name} {params:?}")
                    }
                }
                Token::Command { .. } | Token::Unknown { .. } => "text".into(),
                Token::FieldData { .. } => "data".into(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn sample_labels_keep_their_structure() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/..");
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(format!("{root}/compat/cases"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "zpl"))
            .collect();
        assert!(files.len() > 100);
        files.extend(["test.zpl", "labelary.zpl", "jelle.zpl"].map(|f| format!("{root}/{f}").into()));
        for file in files {
            // Labels are bytes; read them as Latin-1, as the renderers do.
            let zpl: String = std::fs::read(&file).unwrap().iter().map(|&b| b as char).collect();
            let a = anonymize(&zpl, &KEY);
            assert_eq!(skeleton(&a.zpl), skeleton(&zpl), "{}", file.display());
            assert_eq!(a.zpl.chars().count(), zpl.chars().count(), "{}", file.display());
            // Every command is ZPL to keep, but for a stray `^c` in one field's data and a
            // ^FW that one test case puts in a field's data.
            let mut context = Context::default();
            let text: Vec<_> = Tokenizer::new(&zpl)
                .map(|t| (context.is_text(&zpl, &t), t))
                .filter_map(|(text, t)| match t {
                    Token::Command { prefix, name, params, .. } if text || !keeps_shape(prefix, name, &params) => Some(name),
                    _ => None,
                })
                .collect();
            assert!(text.is_empty() || text == ["c"] || text == ["FW"], "{text:?} in {}", file.display());
        }
    }
}
