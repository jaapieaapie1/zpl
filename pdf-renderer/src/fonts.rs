//! Font embedding: Type0/CIDFontType0|2 fonts with Identity-H encoding and ToUnicode CMaps.
//!
//! Text is shown with 2-byte codes that are CIDs. Downloaded fonts are subset to the glyphs
//! actually used (via `subsetter`), which keeps both the file size and the deflate time
//! small. The subsetter renumbers glyphs consecutively and gives CFF fonts an identity
//! GID -> CID charset, so their CIDs are the *remapped* glyph IDs: for TrueType
//! `/CIDToGIDMap /Identity` maps CID == GID, and for CFF the CIDs address the subset's
//! glyphs directly.
//!
//! Built-in fonts instead embed a fixed [`Superset`], subset and deflated once per process:
//! subsetting and deflating were most of the cost of a render. It comes in two levels,
//! printable ASCII and Western/Central European text, and a document embeds the smaller
//! one that covers it. Its glyphs have fixed CIDs, so codes can be written before the
//! document's glyph set is known. A document that shows other glyphs of the font (or a
//! superset glyph for other text, which changes ToUnicode) gives them CIDs after the
//! superset's and gets an exact subset of its own, which keeps those CIDs: through a
//! CIDToGIDMap for TrueType, and a rewritten charset for CFF.
//!
//! The faces themselves, built in or downloaded by the label, come from
//! [`vector_layout::Fonts`].

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::OnceLock;

use pdf_writer::types::{CidFontType, FontFlags, SystemInfo, UnicodeCmap};
use pdf_writer::{Filter, Finish, Name, Pdf, Rect, Ref, Str};
use subsetter::GlyphRemapper;
use ttf_parser::{Face, GlyphId, RawFace, Tag};
use vector_layout::{BUILTIN_FONTS, FontId, FontKey, Fonts};

/// Page resource name of a built-in font.
fn resource_name(id: FontId) -> Name<'static> {
    match id {
        FontId::Triumvirate => Name(b"F0"),
        FontId::DejaVuMono => Name(b"F1"),
        FontId::DejaVuSansBold => Name(b"F2"),
        FontId::OcrB => Name(b"F3"),
        FontId::OcrA => Name(b"F4"),
        FontId::DejaVuMonoBold => Name(b"F5"),
    }
}

/// PostScript name of `key`, used as /BaseFont.
fn base_font(fonts: &Fonts, key: FontKey) -> String {
    match key {
        FontKey::Builtin(id) => match id {
            FontId::Triumvirate => "ZplSansCn-Bold",
            FontId::DejaVuMono => "DejaVuSansMono",
            FontId::DejaVuSansBold => "DejaVuSans-Bold",
            FontId::OcrB => "OCRB",
            FontId::OcrA => "OCRA",
            FontId::DejaVuMonoBold => "DejaVuSansMono-Bold",
        }
        .to_owned(),
        FontKey::Custom(i) => postscript_name(fonts.face(key)).unwrap_or_else(|| format!("ZplCustom{i}")),
    }
}

/// Page resource name (`F0`.. for built-ins, `C0`.. for downloaded fonts), stored inline so
/// it can be held while the registry is borrowed mutably.
#[derive(Clone, Copy)]
pub(crate) struct ResName {
    buf: [u8; 8],
    len: u8,
}

impl ResName {
    pub(crate) fn of(key: FontKey) -> Self {
        let mut buf = [0u8; 8];
        let len = match key {
            FontKey::Builtin(id) => {
                let n = resource_name(id).0;
                buf[..n.len()].copy_from_slice(n);
                n.len()
            }
            FontKey::Custom(i) => {
                use std::io::Write;
                let mut cur = std::io::Cursor::new(&mut buf[..]);
                let _ = write!(cur, "C{i}");
                cur.position() as usize
            }
        };
        ResName { buf, len: len as u8 }
    }

    pub(crate) fn name(&self) -> Name<'_> {
        Name(&self.buf[..self.len as usize])
    }
}

/// PostScript name from the `name` table, restricted to characters valid in a PDF name.
fn postscript_name(face: &Face) -> Option<String> {
    let name = face
        .names()
        .into_iter()
        .filter(|n| n.name_id == ttf_parser::name_id::POST_SCRIPT_NAME)
        // Non-Unicode (e.g. Mac Roman) records: keep the bytes; non-ASCII is filtered below.
        .map(|n| n.to_string().unwrap_or_else(|| n.name.iter().map(|&b| b as char).collect()))
        .next()?;
    let clean: String = name.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(60).collect();
    (!clean.is_empty()).then_some(clean)
}

/// The glyphs a document shows from each font, for subsetting and ToUnicode.
#[derive(Default)]
pub(crate) struct UsedFonts {
    used: BTreeMap<FontKey, UsedGlyphs>,
}

/// Glyphs used from one font.
pub(crate) struct UsedGlyphs {
    /// The built-in font's superset, which numbers its glyphs' CIDs; `None` for downloaded fonts.
    superset: Option<&'static Superset>,
    /// Original GID -> subset GID for downloaded fonts. For built-in fonts, the glyphs
    /// outside the superset, whose CIDs follow the superset's.
    remapper: GlyphRemapper,
    /// CID -> (original GID, the text it represents for ToUnicode).
    glyphs: BTreeMap<u16, (u16, String)>,
    /// The document needs more than the superset: a glyph outside it, or a superset glyph
    /// first shown for other text than the superset's ToUnicode gives it.
    outside: bool,
    /// Largest superset CID shown, which picks the superset level.
    top: u16,
}

impl UsedGlyphs {
    fn new(key: FontKey) -> Self {
        let superset = match key {
            FontKey::Builtin(id) => Some(Superset::of(id)),
            FontKey::Custom(_) => None,
        };
        // .notdef always maps to 0.
        Self { superset, remapper: GlyphRemapper::new(), glyphs: BTreeMap::from([(0, (0, String::new()))]), outside: false, top: 0 }
    }

    /// Records glyph `gid` standing for `text` (the source characters of its cluster, for
    /// ToUnicode; empty for none) and returns its 2-byte CID. Glyph IDs need not be
    /// reachable through the cmap (contextual forms, ligatures).
    pub(crate) fn add(&mut self, text: &str, gid: u16) -> u16 {
        let text = if gid == 0 { "" } else { text };
        let (cid, covered) = match self.superset {
            None => (self.remapper.remap(gid), true),
            Some(set) => match set.cid(gid) {
                Some(cid) => {
                    self.top = self.top.max(cid);
                    (cid, set.shows(cid, text))
                }
                None => (set.glyphs.len() as u16 - 1 + self.remapper.remap(gid), false),
            },
        };
        if let Entry::Vacant(entry) = self.glyphs.entry(cid) {
            self.outside |= !covered;
            entry.insert((gid, text.to_owned()));
        }
        cid
    }

    /// The prebuilt superset and the smallest level of it that covers every glyph and its text.
    fn superset_hit(&self) -> Option<(&'static Superset, usize)> {
        let set = self.superset.filter(|_| !self.outside)?;
        Some((set, set.levels.iter().position(|&n| usize::from(self.top) < n)?))
    }
}

impl UsedFonts {
    /// The glyphs used from `key` so far.
    pub fn of(&mut self, key: FontKey) -> &mut UsedGlyphs {
        self.used.entry(key).or_insert_with(|| UsedGlyphs::new(key))
    }

    /// Records the glyphs needed to show `text` in `font`. Returns the font's resource
    /// name and the CIDs in display order.
    #[cfg(test)]
    pub fn use_glyphs(&mut self, font: FontId, text: &str) -> (Name<'static>, Vec<u16>) {
        let used = self.of(font.into());
        let gids = text.chars().map(|ch| used.add(ch.encode_utf8(&mut [0; 4]), font.glyph(ch))).collect();
        (resource_name(font), gids)
    }

    /// Subsets and deflates the program of every used font (the bulk of the document's
    /// cost, unless the built-in fonts' prebuilt supersets cover it) while `main` runs.
    /// With `parallel`, each font gets its own scoped thread; otherwise everything runs on
    /// the calling thread. Programs are in `write` order.
    pub fn build_programs<R: Send>(&self, fonts: &Fonts, parallel: bool, main: impl FnOnce() -> R) -> (Vec<FontProgram>, R) {
        if !parallel {
            let result = main();
            let programs = self.used.iter().map(|(&key, used)| FontProgram::build_or_bare(fonts, key, used)).collect();
            return (programs, result);
        }
        std::thread::scope(|scope| {
            let handles: Vec<_> = self
                .used
                .iter()
                .map(|(&key, used)| (key, scope.spawn(move || FontProgram::build_or_bare(fonts, key, used))))
                .collect();
            let result = main();
            let programs = handles
                .into_iter()
                .map(|(key, h)| h.join().unwrap_or_else(|_| FontProgram::bare(is_cff(fonts.face(key)))))
                .collect();
            (programs, result)
        })
    }

    /// Writes every used font into `pdf`; returns (resource name, font dict ref).
    /// `programs` comes from [`UsedFonts::build_programs`].
    pub fn write(&self, fonts: &Fonts, pdf: &mut Pdf, alloc: &mut Ref, programs: Vec<FontProgram>) -> Vec<(String, Ref)> {
        self.used
            .iter()
            .zip(programs)
            .map(|((&key, used), program)| {
                let id = write_font(pdf, alloc, fonts.face(key), &base_font(fonts, key), used, program);
                (String::from_utf8_lossy(ResName::of(key).name().0).into_owned(), id)
            })
            .collect()
    }
}

/// The glyphs a built-in font embeds whenever a document's text stays within them. The
/// first level is .notdef, the glyphs of printable ASCII and the minus sign that hyphens
/// print as (see `png_renderer::dashes`); that covers ASCII text even in a font lacking
/// some ASCII character, which then prints from a fallback font or as a space. The second
/// adds Latin-1, Latin Extended-A and the rest of Windows-1252, for European addresses.
pub(crate) struct Superset {
    font: FontId,
    /// GID -> CID + 1, 0 for glyphs outside the superset.
    cids: Box<[u16]>,
    /// CID -> (GID, the character it shows; unused for .notdef).
    glyphs: Vec<(u16, char)>,
    /// Number of glyphs of each level; each level's CIDs come first in the next.
    levels: [usize; 2],
    programs: [OnceLock<SupersetProgram>; 2],
}

/// The second level's characters beyond Latin-1 and Latin Extended-A: the rest of
/// Windows-1252 and the spacing accents of Latin-2.
const CP1252: &str = "ƒˆˇ˘˙˛˜˝–—‘’‚“”„†‡•…‰‹›€™";

/// A superset's embedded streams, deflated.
struct SupersetProgram {
    data: Vec<u8>,
    raw_len: usize,
    cmap: Vec<u8>,
}

impl Superset {
    /// Built once per process; the program only when a document is covered by it.
    fn of(id: FontId) -> &'static Superset {
        static SUPERSETS: [OnceLock<Superset>; BUILTIN_FONTS] = [const { OnceLock::new() }; BUILTIN_FONTS];
        SUPERSETS[id as usize].get_or_init(|| {
            let mut glyphs = vec![(0, '\0')];
            let mut cids = vec![0u16; id.face().number_of_glyphs() as usize].into_boxed_slice();
            let mut add = |glyphs: &mut Vec<(u16, char)>, ch: char| {
                let gid = id.glyph(ch);
                if gid != 0 && cids[gid as usize] == 0 {
                    glyphs.push((gid, ch));
                    cids[gid as usize] = glyphs.len() as u16;
                }
            };
            (' '..='~').chain(['\u{2212}']).for_each(|ch| add(&mut glyphs, ch));
            let ascii = glyphs.len();
            ('\u{a0}'..='\u{17f}').chain(CP1252.chars()).for_each(|ch| add(&mut glyphs, ch));
            let levels = [ascii, glyphs.len()];
            Superset { font: id, cids, glyphs, levels, programs: [const { OnceLock::new() }; 2] }
        })
    }

    fn cid(&self, gid: u16) -> Option<u16> {
        match self.cids.get(gid as usize) {
            _ if gid == 0 => Some(0),
            Some(&c) if c != 0 => Some(c - 1),
            _ => None,
        }
    }

    /// Whether `text` is the ToUnicode text of superset glyph `cid`.
    fn shows(&self, cid: u16, text: &str) -> bool {
        match self.glyphs[cid as usize] {
            (0, _) => text.is_empty(),
            (_, ch) => text.len() == ch.len_utf8() && text.starts_with(ch),
        }
    }

    /// The glyphs of `level`, in CID order.
    fn level(&self, level: usize) -> &[(u16, char)] {
        &self.glyphs[..self.levels[level]]
    }

    fn program(&self, level: usize) -> &SupersetProgram {
        self.programs[level].get_or_init(|| {
            let face = self.font.face();
            // Subset GIDs in CID order: CID == GID.
            let remapper = GlyphRemapper::new_from_glyphs(&self.level(level).iter().map(|g| g.0).collect::<Vec<_>>());
            let raw = subset_program(self.font.data(), &remapper, is_cff(face)).expect("built-in font must subset");
            let mut cmap = UnicodeCmap::new(
                Name(b"Custom"),
                SystemInfo { registry: Str(b"Adobe"), ordering: Str(b"UCS"), supplement: 0 },
            );
            for (cid, &(_, ch)) in self.level(level).iter().enumerate().skip(1) {
                cmap.pair(cid as u16, ch);
            }
            // Deflated once, so as small as miniz makes it rather than as fast.
            let best = |data: &[u8]| miniz_oxide::deflate::compress_to_vec_zlib(data, 10);
            SupersetProgram { data: best(&raw), raw_len: raw.len(), cmap: best(&cmap.finish()) }
        })
    }
}

fn is_cff(face: &Face) -> bool {
    face.raw_face().table(Tag::from_bytes(b"CFF ")).is_some()
}

/// Subset of `data` to `remapper`'s glyphs, as the bytes to embed: the bare (now
/// CID-keyed) CFF table for CFF outlines, else the TrueType file.
fn subset_program(data: &[u8], remapper: &GlyphRemapper, cff: bool) -> Result<Vec<u8>, subsetter::Error> {
    let subset = subsetter::subset(data, 0, remapper)?;
    if !cff {
        return Ok(subset);
    }
    let raw = RawFace::parse(&subset, 0).map_err(|_| subsetter::Error::MalformedFont)?;
    Ok(raw.table(Tag::from_bytes(b"CFF ")).ok_or(subsetter::Error::MalformedFont)?.to_vec())
}

/// Replaces the identity charset of `cff`, a CID-keyed CFF table written by `subsetter`,
/// with one giving GIDs 1.. the CIDs `cids`, so that a subset can keep CIDs fixed before it
/// was made. The new charset is appended and the Top DICT's 5-byte charset offset pointed
/// at it, which moves nothing else. GIDs beyond `cids` get unused CIDs after the largest.
fn set_cff_charset(cff: &mut Vec<u8>, cids: impl Iterator<Item = u16>) -> Option<()> {
    /// (start, end) of the first item of the non-empty INDEX at `at`, and the INDEX's end.
    fn first(d: &[u8], at: usize) -> Option<(usize, usize, usize)> {
        let count = u16::from_be_bytes(d.get(at..at + 2)?.try_into().ok()?) as usize;
        let size = *d.get(at + 2)? as usize;
        let off = |k: usize| -> Option<usize> {
            let p = at + 3 + k * size;
            Some(d.get(p..p + size)?.iter().fold(0, |v, &b| v << 8 | b as usize))
        };
        let base = (at + 3 + (count + 1) * size).checked_sub(1)?;
        (count > 0).then_some((base + off(0)?, base + off(1)?, base + off(count)?))
    }
    // Header, Name INDEX, then the Top DICT INDEX with the one font's dict.
    let names_end = first(cff, *cff.get(2)? as usize)?.2;
    let (start, end, _) = first(cff, names_end)?;
    let (mut charset, mut char_strings) = (None, None);
    let (mut i, mut operand) = (start, start);
    while i < end {
        let b = cff[i];
        match b {
            12 => i += 2,
            0..=21 => {
                if cff[operand] == 29 && i == operand + 5 {
                    match b {
                        15 => charset = Some(operand + 1),
                        17 => char_strings = Some(i32::from_be_bytes(cff[operand + 1..i].try_into().ok()?) as usize),
                        _ => {}
                    }
                }
                i += 1;
            }
            28 => i += 3,
            29 => i += 5,
            30 => {
                i += 1;
                while cff.get(i).is_some_and(|n| n & 0xf != 0xf && n >> 4 != 0xf) {
                    i += 1;
                }
                i += 1;
            }
            32..=246 => i += 1,
            247..=254 => i += 2,
            _ => return None,
        }
        if b <= 21 {
            operand = i;
        }
    }
    let glyphs = u16::from_be_bytes(cff.get(char_strings?..char_strings? + 2)?.try_into().ok()?);
    let at = charset?;
    let new = i32::try_from(cff.len()).ok()?.to_be_bytes();
    cff[at..at + 4].copy_from_slice(&new);
    cff.push(0);
    let mut cids: Vec<u16> = cids.collect();
    let mut next = cids.iter().max().map_or(1, |&c| c + 1);
    while cids.len() + 1 < glyphs as usize {
        cids.push(next);
        next += 1;
    }
    cids.truncate((glyphs as usize).saturating_sub(1));
    cff.extend(cids.iter().flat_map(|c| c.to_be_bytes()));
    Some(())
}

/// The program of `set`'s whole superset then `used`'s glyphs outside it, whose CIDs follow,
/// so that CID == GID.
fn extended_superset(set: &Superset, used: &UsedGlyphs) -> Result<Vec<u8>, subsetter::Error> {
    let outside = used.glyphs.range(set.glyphs.len() as u16..).map(|(_, g)| g.0);
    let remapper = GlyphRemapper::new_from_glyphs(&set.glyphs.iter().map(|g| g.0).chain(outside).collect::<Vec<_>>());
    subset_program(set.font.data(), &remapper, is_cff(set.font.face()))
}

/// The (CID, GID) pairs of `glyphs` whose glyphs subset (with .notdef), in order, found by
/// halving the sets that fail: a few subsets per bad glyph. Only run once a CFF font
/// failed to subset.
fn subsettable(data: &[u8], glyphs: &[(u16, u16)]) -> Vec<(u16, u16)> {
    let ok = |set: &[(u16, u16)]| {
        let remapper = GlyphRemapper::new_from_glyphs(&set.iter().map(|g| g.1).collect::<Vec<_>>());
        subset_program(data, &remapper, true).is_ok()
    };
    let mut good = Vec::with_capacity(glyphs.len());
    let mut todo = vec![glyphs];
    while let Some(set) = todo.pop() {
        if ok(set) {
            good.extend_from_slice(set);
        } else if set.len() > 1 {
            let (a, b) = set.split_at(set.len() / 2);
            todo.extend([b, a]);
        }
    }
    good
}

/// CIDToGIDMap stream data mapping each of `glyphs`' CIDs to `gid(original GID)`.
fn cid_to_gid_map(glyphs: &BTreeMap<u16, (u16, String)>, mut gid: impl FnMut(u16) -> u16) -> Vec<u8> {
    let max = glyphs.keys().next_back().copied().unwrap_or(0) as usize;
    let mut map = vec![0u8; (max + 1) * 2];
    for (&cid, &(orig, _)) in glyphs {
        map[cid as usize * 2..cid as usize * 2 + 2].copy_from_slice(&gid(orig).to_be_bytes());
    }
    crate::compress(&map)
}

/// A font program, deflated and ready to embed.
pub(crate) struct FontProgram {
    data: Cow<'static, [u8]>,
    /// Bare CFF table (FontFile3 /CIDFontType0C) rather than a TrueType file (FontFile2).
    cff: bool,
    /// Uncompressed length (TrueType /Length1).
    raw_len: usize,
    /// Deflated CIDToGIDMap stream when the CIDs are not the program's GIDs; `None` means
    /// `/Identity`.
    cid_to_gid: Option<Vec<u8>>,
    /// Set when this is a level of a built-in font's prebuilt superset.
    superset: Option<(&'static Superset, usize)>,
}

impl FontProgram {
    /// No program at all, for a font that cannot be embedded: the viewer substitutes one.
    fn bare(cff: bool) -> Self {
        FontProgram { data: Cow::Borrowed(&[]), cff, raw_len: 0, cid_to_gid: None, superset: None }
    }

    /// [`FontProgram::build`], or a bare font when even its fallbacks fail: a broken font
    /// must not fail the whole render.
    fn build_or_bare(fonts: &Fonts, key: FontKey, used: &UsedGlyphs) -> Self {
        Self::build(fonts, key, used).unwrap_or_else(|_| Self::bare(is_cff(fonts.face(key))))
    }

    fn build(fonts: &Fonts, key: FontKey, used: &UsedGlyphs) -> Result<Self, subsetter::Error> {
        let data = fonts.data(key);
        let cff = is_cff(fonts.face(key));
        if let Some((set, level)) = used.superset_hit() {
            let program = set.program(level);
            return Ok(FontProgram {
                data: Cow::Borrowed(&program.data),
                cff,
                raw_len: program.raw_len,
                cid_to_gid: None,
                superset: Some((set, level)),
            });
        }
        let built = |program: Vec<u8>, cid_to_gid| {
            Ok(FontProgram { data: Cow::Owned(crate::compress(&program)), cff, raw_len: program.len(), cid_to_gid, superset: None })
        };
        match used.superset {
            // An exact subset, whose GIDs the CIDs are mapped to: by a CIDToGIDMap for
            // TrueType and by a rewritten charset for CFF. Should the charset not take, the
            // whole superset then the glyphs outside it, whose CIDs follow: CID == GID.
            Some(set) => {
                let remapper = GlyphRemapper::new_from_glyphs(&used.glyphs.values().map(|g| g.0).collect::<Vec<_>>());
                let mut program = subset_program(data, &remapper, cff)?;
                if !cff {
                    let map = cid_to_gid_map(&used.glyphs, |gid| remapper.get(gid).unwrap_or(0));
                    return built(program, Some(map));
                }
                if set_cff_charset(&mut program, used.glyphs.keys().skip(1).copied()).is_some() {
                    return built(program, None);
                }
                built(extended_superset(set, used)?, None)
            }
            None => match subset_program(data, &used.remapper, cff) {
                Ok(program) => built(program, None),
                // Only reachable for downloaded TrueType fonts: embed them whole and map the
                // subset IDs used in the content stream back to the original glyphs.
                Err(_) if !cff => Ok(FontProgram {
                    data: Cow::Owned(crate::compress(data)),
                    cff,
                    raw_len: data.len(),
                    cid_to_gid: Some(cid_to_gid_map(&used.glyphs, |gid| gid)),
                    superset: None,
                }),
                // A downloaded CFF font passed a trial subset on registration, but some glyph
                // it shows does not subset (a malformed charstring, `seac`). Subset the glyphs
                // that do and give them their CIDs through the charset; the others show as
                // .notdef. CIDToGIDMap is TrueType-only, so this is the CFF fallback.
                Err(_) => {
                    // .notdef, CID 0, is in every subset: only the glyphs after it are tried.
                    let glyphs: Vec<(u16, u16)> = used.glyphs.iter().skip(1).map(|(&cid, g)| (cid, g.0)).collect();
                    let good = subsettable(data, &glyphs);
                    let remapper = GlyphRemapper::new_from_glyphs(&good.iter().map(|g| g.1).collect::<Vec<_>>());
                    let mut program = subset_program(data, &remapper, true)?;
                    set_cff_charset(&mut program, good.iter().map(|g| g.0)).ok_or(subsetter::Error::MalformedFont)?;
                    built(program, None)
                }
            },
        }
    }
}

/// Six-uppercase-letter subset tag (PDF 32000 9.6.4), derived from the glyph set.
fn subset_tag(glyphs: &[(u16, u16)]) -> String {
    // FNV-1a over the CIDs, then the glyph IDs.
    let mut hash: u64 = 0xcbf29ce484222325;
    for gid in glyphs.iter().map(|g| g.0).chain(glyphs.iter().map(|g| g.1)) {
        for byte in gid.to_be_bytes() {
            hash = (hash ^ byte as u64).wrapping_mul(0x100000001b3);
        }
    }
    (0..6).map(|i| (b'A' + ((hash >> (i * 8)) % 26) as u8) as char).collect()
}

fn write_font(pdf: &mut Pdf, alloc: &mut Ref, face: &Face, name: &str, used: &UsedGlyphs, program: FontProgram) -> Ref {
    // (CID, original GID) of every glyph the program is shown with.
    let glyphs: Vec<(u16, u16)> = match program.superset {
        Some((set, level)) => set.level(level).iter().enumerate().map(|(cid, &(gid, _))| (cid as u16, gid)).collect(),
        None => used.glyphs.iter().map(|(&cid, &(gid, _))| (cid, gid)).collect(),
    };
    let type0_id = alloc.bump();
    let cid_id = alloc.bump();
    let descriptor_id = alloc.bump();
    let file_id = alloc.bump();
    let cmap_id = alloc.bump();
    let map_id = program.cid_to_gid.as_ref().map(|_| alloc.bump());

    let upem = face.units_per_em() as f32;
    let to_pdf = |v: f32| v * 1000.0 / upem;
    let base_font = format!("{}+{}", subset_tag(&glyphs), name);

    let cff = program.cff;

    // Type0 (composite) font.
    pdf.type0_font(type0_id)
        .base_font(Name(base_font.as_bytes()))
        .encoding_predefined(Name(b"Identity-H"))
        .descendant_font(cid_id)
        .to_unicode(cmap_id);

    // Descendant CIDFont.
    let advance = |gid: u16| to_pdf(face.glyph_hor_advance(GlyphId(gid)).unwrap_or(0) as f32);
    let mut cid = pdf.cid_font(cid_id);
    cid.subtype(if cff { CidFontType::Type0 } else { CidFontType::Type2 });
    cid.base_font(Name(base_font.as_bytes()));
    cid.system_info(SystemInfo { registry: Str(b"Adobe"), ordering: Str(b"Identity"), supplement: 0 });
    cid.font_descriptor(descriptor_id);
    cid.default_width(advance(0));
    {
        let mut widths = cid.widths();
        // Group consecutive CIDs into runs.
        let mut i = 0;
        while i < glyphs.len() {
            let start = glyphs[i].0;
            let mut end = i + 1;
            while end < glyphs.len() && glyphs[end].0 == glyphs[end - 1].0 + 1 {
                end += 1;
            }
            widths.consecutive(start, glyphs[i..end].iter().map(|&(_, gid)| advance(gid)));
            i = end;
        }
    }
    if !cff {
        match map_id {
            Some(id) => {
                cid.cid_to_gid_map_stream(id);
            }
            None => {
                cid.cid_to_gid_map_predefined(Name(b"Identity"));
            }
        }
    }
    cid.finish();

    // Font descriptor.
    let bbox = face.global_bounding_box();
    let ascent = to_pdf(face.ascender() as f32);
    let descent = to_pdf(face.descender() as f32);
    let cap_height = face
        .capital_height()
        .filter(|&h| h > 0)
        .map(|h| to_pdf(h as f32))
        .unwrap_or(ascent);
    let italic_angle = face.italic_angle();
    let weight = face.weight().to_number();
    // Common heuristic for StemV from the OS/2 weight class.
    let stem_v = 10.0 + 220.0 * (weight as f32 - 50.0) / 900.0;

    let mut flags = FontFlags::NON_SYMBOLIC;
    if face.is_monospaced() {
        flags |= FontFlags::FIXED_PITCH;
    }
    if face.is_italic() || italic_angle != 0.0 {
        flags |= FontFlags::ITALIC;
    }
    if weight >= 600 {
        flags |= FontFlags::FORCE_BOLD;
    }

    let mut descriptor = pdf.font_descriptor(descriptor_id);
    descriptor
        .name(Name(base_font.as_bytes()))
        .flags(flags)
        .bbox(Rect::new(
            to_pdf(bbox.x_min as f32),
            to_pdf(bbox.y_min as f32),
            to_pdf(bbox.x_max as f32),
            to_pdf(bbox.y_max as f32),
        ))
        .italic_angle(italic_angle)
        .ascent(ascent)
        .descent(descent)
        .cap_height(cap_height)
        .stem_v(stem_v);
    // A bare font (see `FontProgram::bare`) has no program to point at.
    let embedded = !program.data.is_empty();
    if embedded && cff {
        descriptor.font_file3(file_id);
    } else if embedded {
        descriptor.font_file2(file_id);
    }
    descriptor.finish();

    // Font program.
    if embedded {
        let mut stream = pdf.stream(file_id, &program.data);
        stream.filter(Filter::FlateDecode);
        if cff {
            stream.pair(Name(b"Subtype"), Name(b"CIDFontType0C"));
        } else {
            stream.pair(Name(b"Length1"), program.raw_len as i32);
        }
        stream.finish();
    }

    if let (Some(id), Some(map)) = (map_id, &program.cid_to_gid) {
        pdf.stream(id, map).filter(Filter::FlateDecode);
    }

    // ToUnicode CMap.
    let cmap_data = match program.superset {
        Some((set, level)) => Cow::Borrowed(&set.program(level).cmap[..]),
        None => {
            let mut cmap = UnicodeCmap::new(
                Name(b"Custom"),
                SystemInfo { registry: Str(b"Adobe"), ordering: Str(b"UCS"), supplement: 0 },
            );
            for (&cid, (_, text)) in &used.glyphs {
                if !text.is_empty() {
                    cmap.pair_with_multiple(cid, text.chars());
                }
            }
            Cow::Owned(crate::compress(&cmap.finish()))
        }
    };
    pdf.cmap(cmap_id, &cmap_data).filter(Filter::FlateDecode);

    type0_id
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [FontId; BUILTIN_FONTS] =
        [FontId::Triumvirate, FontId::DejaVuMono, FontId::DejaVuSansBold, FontId::OcrB, FontId::OcrA, FontId::DejaVuMonoBold];

    fn program(font: FontId, text: &str) -> (UsedFonts, FontProgram) {
        let mut used = UsedFonts::default();
        used.use_glyphs(font, text);
        let (mut programs, ()) = used.build_programs(&Fonts::default(), false, || ());
        (used, programs.remove(0))
    }

    struct Sink;
    impl ttf_parser::OutlineBuilder for Sink {
        fn move_to(&mut self, _: f32, _: f32) {}
        fn line_to(&mut self, _: f32, _: f32) {}
        fn quad_to(&mut self, _: f32, _: f32, _: f32, _: f32) {}
        fn curve_to(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32) {}
        fn close(&mut self) {}
    }

    /// Asserts that every CID `used` handed out for `font` shows its original glyph in `program`.
    fn assert_cids_show_their_glyphs(font: FontId, used: &UsedFonts, program: &FontProgram) {
        let inflate = |data: &[u8]| miniz_oxide::inflate::decompress_to_vec_zlib(data).unwrap();
        let data = inflate(&program.data);
        let map = program.cid_to_gid.as_deref().map(inflate);
        for (&cid, &(gid, _)) in &used.used[&FontKey::Builtin(font)].glyphs {
            let shown = if program.cff {
                let table = ttf_parser::cff::Table::parse(&data).unwrap();
                let sub = (0..table.number_of_glyphs())
                    .find(|&g| table.glyph_cid(GlyphId(g)) == Some(cid))
                    .unwrap_or_else(|| panic!("{font:?}: CID {cid} not in the charset"));
                table.outline(GlyphId(sub), &mut Sink).ok()
            } else {
                let sub = map.as_ref().map_or(cid, |m| u16::from_be_bytes([m[cid as usize * 2], m[cid as usize * 2 + 1]]));
                Face::parse(&data, 0).unwrap().glyph_bounding_box(GlyphId(sub))
            };
            assert_eq!(shown, font.face().glyph_bounding_box(GlyphId(gid)), "{font:?}: CID {cid} (GID {gid})");
        }
    }

    #[test]
    fn ascii_text_shares_the_prebuilt_superset() {
        for font in ALL {
            let (used, a) = program(font, "Hello-123\u{2212}");
            let (_, b) = program(font, "~{|}");
            assert!(a.superset.is_some() && a.cid_to_gid.is_none(), "{font:?}");
            assert!(std::ptr::eq(a.data.as_ref(), b.data.as_ref()), "{font:?}: one program per process");
            assert_cids_show_their_glyphs(font, &used, &a);
        }
        // Fixed CIDs, whatever order the glyphs are first shown in.
        let ab = UsedFonts::default().use_glyphs(FontId::Triumvirate, "AB").1;
        let ba = UsedFonts::default().use_glyphs(FontId::Triumvirate, "BA").1;
        assert_eq!(ab, [ba[1], ba[0]]);
    }

    #[test]
    fn european_text_shares_the_second_level() {
        for (font, text) in [
            (FontId::Triumvirate, "AéB€"),
            (FontId::OcrB, "AäB"),
            (FontId::DejaVuMono, "AéBłŒ€"),
            (FontId::DejaVuSansBold, "ŻółćA"),
            (FontId::OcrA, "AÄ"),
            (FontId::DejaVuMonoBold, "Aß"),
        ] {
            let (used, european) = program(font, text);
            assert!(matches!(european.superset, Some((_, 1))), "{font:?}");
            assert_eq!(used.used[&FontKey::Builtin(font)].glyphs.len(), text.chars().count() + 1, "{font:?} lacks some of {text}");
            assert_cids_show_their_glyphs(font, &used, &european);
            let (_, ascii) = program(font, "AB");
            assert!(matches!(ascii.superset, Some((_, 0))) && ascii.data.len() < european.data.len(), "{font:?}");
        }
    }

    #[test]
    fn other_glyphs_get_an_exact_subset_with_the_same_cids() {
        let mut tested = 0;
        for font in ALL {
            let set = Superset::of(font);
            let Some(other) = "ЖΩαЯ→∑".chars().find(|&c| font.glyph(c) != 0 && set.cid(font.glyph(c)).is_none()) else { continue };
            let text = format!("Aé{other}B");
            let (used, program) = program(font, &text);
            assert!(program.superset.is_none(), "{font:?}");
            assert_eq!(used.used[&FontKey::Builtin(font)].glyphs.len(), 5, "{font:?}");
            assert_eq!(program.cid_to_gid.is_some(), !program.cff, "{font:?}");
            assert_cids_show_their_glyphs(font, &used, &program);
            assert!(program.data.len() < Superset::of(font).program(0).data.len(), "{font:?}: exact, not the superset plus extras");
            tested += 1;
        }
        assert!(tested >= 3, "only {tested} fonts have glyphs outside the superset");
    }

    #[test]
    fn the_extended_superset_keeps_cids_without_a_charset() {
        for font in [FontId::Triumvirate, FontId::OcrB] {
            let mut used = UsedFonts::default();
            used.use_glyphs(font, "AéΩ€B");
            let glyphs = &used.used[&FontKey::Builtin(font)];
            let raw = extended_superset(glyphs.superset.unwrap(), glyphs).unwrap();
            let program = FontProgram { data: Cow::Owned(crate::compress(&raw)), cff: true, raw_len: raw.len(), cid_to_gid: None, superset: None };
            assert_cids_show_their_glyphs(font, &used, &program);
        }
    }

    #[test]
    fn superset_glyphs_shown_for_other_text_fall_back() {
        let mut used = UsedFonts::default();
        let glyphs = used.of(FontId::DejaVuMono.into());
        let a = FontId::DejaVuMono.glyph('A');
        glyphs.add("A", a);
        assert!(glyphs.superset_hit().is_some());
        glyphs.add("Ä", a);
        assert!(glyphs.superset_hit().is_some(), "the first text shown with a glyph is its ToUnicode text");
        glyphs.add("x", FontId::DejaVuMono.glyph('-'));
        assert!(glyphs.superset_hit().is_none());
    }

    #[test]
    fn downloaded_fonts_are_subset_per_document() {
        let mut fonts = Fonts::default();
        let key = fonts.register_custom(&std::sync::Arc::new(FontId::DejaVuMono.data().to_vec())).unwrap();
        let mut used = UsedFonts::default();
        let glyphs = used.of(key);
        assert!(glyphs.superset.is_none());
        assert_eq!([glyphs.add("Z", 61), glyphs.add("A", 36)], [1, 2]);
        let (programs, ()) = used.build_programs(&fonts, false, || ());
        assert!(programs[0].superset.is_none() && matches!(programs[0].data, Cow::Owned(_)));
    }

    /// A copy of the (CFF) Triumvirate font whose charstring for `ch` starts with a reserved
    /// operator, so that subsetting any set holding it fails.
    fn cff_font_with_broken(ch: char) -> Vec<u8> {
        let mut data = FontId::Triumvirate.data().to_vec();
        let be16 = |d: &[u8], at: usize| u16::from_be_bytes([d[at], d[at + 1]]) as usize;
        let be32 = |d: &[u8], at: usize| u32::from_be_bytes(d[at..at + 4].try_into().unwrap()) as usize;
        let cff = (0..be16(&data, 4)).map(|i| 12 + i * 16).find(|&r| &data[r..r + 4] == b"CFF ").map(|r| be32(&data, r + 8)).unwrap();
        // (offset of item `k`, end of INDEX) of the INDEX at `at`.
        let item = |d: &[u8], at: usize, k: usize| {
            let (count, size) = (be16(d, at), d[at + 2] as usize);
            let off = |k: usize| (0..size).fold(0, |v, b| v << 8 | d[at + 3 + k * size + b] as usize);
            let base = at + 2 + (count + 1) * size;
            (base + off(k), base + off(count))
        };
        let (_, names_end) = item(&data, cff + data[cff + 2] as usize, 0);
        let (top, top_end) = item(&data, names_end, 0);
        // CharStrings offset: the operand of operator 17 in the Top DICT.
        let (mut i, mut operand, mut char_strings) = (top, 0isize, None);
        while i < top_end {
            let b = data[i];
            match b {
                28 => (operand, i) = (be16(&data, i + 1) as i16 as isize, i + 3),
                29 => (operand, i) = (be32(&data, i + 1) as i32 as isize, i + 5),
                30 => {
                    while data[i] & 0xf != 0xf && data[i] >> 4 != 0xf {
                        i += 1;
                    }
                    i += 1;
                }
                32..=246 => (operand, i) = (b as isize - 139, i + 1),
                247..=250 => (operand, i) = ((b as isize - 247) * 256 + data[i + 1] as isize + 108, i + 2),
                251..=254 => i += 2,
                12 => i += 2,
                17 => {
                    char_strings = Some(cff + operand as usize);
                    i += 1;
                }
                _ => i += 1,
            }
        }
        let char_strings = char_strings.unwrap();
        let gid = FontId::Triumvirate.glyph(ch) as usize;
        let (start, _) = item(&data, char_strings, gid);
        data[start] = 2; // reserved
        data
    }

    #[test]
    fn a_downloaded_cff_font_with_a_broken_glyph_still_embeds() {
        let data = std::sync::Arc::new(cff_font_with_broken('Z'));
        let mut fonts = Fonts::default();
        // It passes the trial subset of 'A', '0' and 'a'.
        let key = fonts.register_custom(&data).unwrap();
        assert!(subset_program(&data, &GlyphRemapper::new_from_glyphs(&[FontId::Triumvirate.glyph('Z')]), true).is_err());
        let mut used = UsedFonts::default();
        let glyphs = used.of(key);
        let cids: Vec<u16> = "BZA".chars().map(|ch| glyphs.add(ch.encode_utf8(&mut [0; 4]), FontId::Triumvirate.glyph(ch))).collect();
        for parallel in [false, true] {
            let (programs, ()) = used.build_programs(&fonts, parallel, || ());
            let program = &programs[0];
            assert!(program.cff && !program.data.is_empty());
            // B and A keep their CIDs and glyphs; Z is left out, so it shows .notdef.
            let table = miniz_oxide::inflate::decompress_to_vec_zlib(&program.data).unwrap();
            let table = ttf_parser::cff::Table::parse(&table).unwrap();
            let shown = |cid| (0..table.number_of_glyphs()).find(|&g| table.glyph_cid(GlyphId(g)) == Some(cid));
            for (i, ch) in [(0, 'B'), (2, 'A')] {
                let sub = shown(cids[i]).unwrap_or_else(|| panic!("CID of {ch} not in the charset"));
                assert_eq!(table.outline(GlyphId(sub), &mut Sink).ok(), FontId::Triumvirate.face().glyph_bounding_box(GlyphId(FontId::Triumvirate.glyph(ch))));
            }
            assert_eq!(shown(cids[1]), None);
        }
    }

    #[test]
    fn an_unembeddable_font_is_written_bare() {
        let mut fonts = Fonts::default();
        let key = fonts.register_custom(&std::sync::Arc::new(FontId::DejaVuMono.data().to_vec())).unwrap();
        let mut used = UsedFonts::default();
        used.of(key).add("A", 36);
        let mut pdf = Pdf::new();
        let mut alloc = Ref::new(1);
        used.write(&fonts, &mut pdf, &mut alloc, vec![FontProgram::bare(false)]);
        let pdf = String::from_utf8_lossy(&pdf.finish()).into_owned();
        assert!(pdf.contains("/FontDescriptor") && !pdf.contains("/FontFile"));
    }
}
