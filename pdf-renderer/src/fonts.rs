//! Font embedding: Type0/CIDFontType0|2 fonts with Identity-H encoding and ToUnicode CMaps.
//!
//! Fonts are subset to the glyphs actually used (via `subsetter`), which keeps both the file
//! size and the deflate time small. The subsetter renumbers glyphs consecutively and gives
//! CFF fonts an identity GID -> CID charset, so text is shown with 2-byte codes that are the
//! *remapped* glyph IDs: for TrueType `/CIDToGIDMap /Identity` maps CID == GID, and for CFF
//! the CIDs address the subset's glyphs directly.
//!
//! The faces themselves, built in or downloaded by the label, come from
//! [`vector_layout::Fonts`].

use std::collections::BTreeMap;

use pdf_writer::types::{CidFontType, FontFlags, SystemInfo, UnicodeCmap};
use pdf_writer::{Filter, Finish, Name, Pdf, Rect, Ref, Str};
use subsetter::GlyphRemapper;
use ttf_parser::{Face, GlyphId, RawFace, Tag};
use vector_layout::{FontId, FontKey, Fonts};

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
    /// Original GID -> subset GID.
    remapper: GlyphRemapper,
    /// Subset GID -> (original GID, the text it represents for ToUnicode).
    glyphs: BTreeMap<u16, (u16, String)>,
}

impl Default for UsedGlyphs {
    fn default() -> Self {
        // .notdef always maps to 0.
        Self { remapper: GlyphRemapper::new(), glyphs: BTreeMap::from([(0, (0, String::new()))]) }
    }
}

impl UsedGlyphs {
    /// Records glyph `gid` standing for `text` (the source characters of its cluster, for
    /// ToUnicode; empty for none) and returns its 2-byte subset code. Glyph IDs need not be
    /// reachable through the cmap (contextual forms, ligatures).
    pub(crate) fn add(&mut self, text: &str, gid: u16) -> u16 {
        let cid = self.remapper.remap(gid);
        self.glyphs.entry(cid).or_insert_with(|| (gid, if gid == 0 { String::new() } else { text.to_owned() }));
        cid
    }
}

impl UsedFonts {
    /// The glyphs used from `key` so far.
    pub fn of(&mut self, key: FontKey) -> &mut UsedGlyphs {
        self.used.entry(key).or_default()
    }

    /// Records the glyphs needed to show `text` in `font`. Returns the font's resource
    /// name and the subset glyph IDs (2-byte CIDs) in display order.
    #[cfg(test)]
    pub fn use_glyphs(&mut self, font: FontId, text: &str) -> (Name<'static>, Vec<u16>) {
        let used = self.of(font.into());
        let gids = text.chars().map(|ch| used.add(ch.encode_utf8(&mut [0; 4]), font.glyph(ch))).collect();
        (resource_name(font), gids)
    }

    /// Subsets and deflates the program of every used font (the bulk of the document's
    /// cost) while `main` runs. With `parallel`, each font gets its own scoped thread;
    /// otherwise everything runs on the calling thread. Programs are in `write` order.
    pub fn build_programs<R: Send>(&self, fonts: &Fonts, parallel: bool, main: impl FnOnce() -> R) -> (Vec<FontProgram>, R) {
        if !parallel {
            let result = main();
            let programs = self.used.iter().map(|(&key, used)| FontProgram::build(fonts, key, used)).collect();
            return (programs, result);
        }
        std::thread::scope(|scope| {
            let handles: Vec<_> = self
                .used
                .iter()
                .map(|(&key, used)| scope.spawn(move || FontProgram::build(fonts, key, used)))
                .collect();
            let result = main();
            let programs = handles.into_iter().map(|h| h.join().expect("font program thread panicked")).collect();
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

/// A subset font program, deflated and ready to embed.
pub(crate) struct FontProgram {
    data: Vec<u8>,
    /// Bare CFF table (FontFile3 /CIDFontType0C) rather than a TrueType file (FontFile2).
    cff: bool,
    /// Uncompressed length (TrueType /Length1).
    raw_len: usize,
    /// Deflated CIDToGIDMap stream when the whole (unsubset) TrueType font is embedded
    /// because subsetting failed; `None` means `/Identity`.
    cid_to_gid: Option<Vec<u8>>,
}

impl FontProgram {
    fn build(fonts: &Fonts, key: FontKey, used: &UsedGlyphs) -> Self {
        let data = fonts.data(key);
        // CFF outlines: embed the bare (now CID-keyed) CFF table.
        let is_cff = fonts.face(key).raw_face().table(Tag::from_bytes(b"CFF ")).is_some();
        let subset = match subsetter::subset(data, 0, &used.remapper) {
            Ok(subset) => subset,
            Err(_) if !is_cff => {
                // Only reachable for downloaded TrueType fonts: embed them whole and map
                // the subset IDs used in the content stream back to the original glyphs.
                let max = used.glyphs.keys().next_back().copied().unwrap_or(0) as usize;
                let mut map = vec![0u8; (max + 1) * 2];
                for (&cid, &(gid, _)) in &used.glyphs {
                    map[cid as usize * 2..cid as usize * 2 + 2].copy_from_slice(&gid.to_be_bytes());
                }
                return FontProgram {
                    data: crate::compress(data),
                    cff: false,
                    raw_len: data.len(),
                    cid_to_gid: Some(crate::compress(&map)),
                };
            }
            Err(e) => panic!("font must subset (custom CFF fonts are trial-subset on registration): {e:?}"),
        };
        let program = if is_cff {
            let raw = RawFace::parse(&subset, 0).expect("subset font must parse");
            raw.table(Tag::from_bytes(b"CFF ")).expect("subset keeps CFF table")
        } else {
            &subset
        };
        FontProgram { data: crate::compress(program), cff: is_cff, raw_len: program.len(), cid_to_gid: None }
    }
}

/// Six-uppercase-letter subset tag (PDF 32000 9.6.4), derived from the glyph set.
fn subset_tag<'a>(gids: impl Iterator<Item = &'a u16>) -> String {
    // FNV-1a over the glyph IDs.
    let mut hash: u64 = 0xcbf29ce484222325;
    for gid in gids {
        for byte in gid.to_be_bytes() {
            hash = (hash ^ byte as u64).wrapping_mul(0x100000001b3);
        }
    }
    (0..6).map(|i| (b'A' + ((hash >> (i * 8)) % 26) as u8) as char).collect()
}

fn write_font(pdf: &mut Pdf, alloc: &mut Ref, face: &Face, name: &str, used: &UsedGlyphs, program: FontProgram) -> Ref {
    let glyphs = &used.glyphs;
    let type0_id = alloc.bump();
    let cid_id = alloc.bump();
    let descriptor_id = alloc.bump();
    let file_id = alloc.bump();
    let cmap_id = alloc.bump();
    let map_id = program.cid_to_gid.as_ref().map(|_| alloc.bump());

    let upem = face.units_per_em() as f32;
    let to_pdf = |v: f32| v * 1000.0 / upem;
    let base_font = format!("{}+{}", subset_tag(glyphs.keys().chain(glyphs.values().map(|(gid, _)| gid))), name);

    let cff = program.cff;

    // Type0 (composite) font.
    pdf.type0_font(type0_id)
        .base_font(Name(base_font.as_bytes()))
        .encoding_predefined(Name(b"Identity-H"))
        .descendant_font(cid_id)
        .to_unicode(cmap_id);

    // Descendant CIDFont.
    let advance = |gid: u16| to_pdf(face.glyph_hor_advance(GlyphId(gid)).unwrap_or(0) as f32);
    let cid_advance = |cid: u16| advance(glyphs.get(&cid).map_or(0, |&(gid, _)| gid));
    let mut cid = pdf.cid_font(cid_id);
    cid.subtype(if cff { CidFontType::Type0 } else { CidFontType::Type2 });
    cid.base_font(Name(base_font.as_bytes()));
    cid.system_info(SystemInfo { registry: Str(b"Adobe"), ordering: Str(b"Identity"), supplement: 0 });
    cid.font_descriptor(descriptor_id);
    cid.default_width(advance(0));
    {
        let mut widths = cid.widths();
        // Group consecutive glyph IDs into runs.
        let gids: Vec<u16> = glyphs.keys().copied().collect();
        let mut i = 0;
        while i < gids.len() {
            let start = gids[i];
            let mut end = i + 1;
            while end < gids.len() && gids[end] == gids[end - 1] + 1 {
                end += 1;
            }
            widths.consecutive(start, gids[i..end].iter().map(|&c| cid_advance(c)));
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
    if cff {
        descriptor.font_file3(file_id);
    } else {
        descriptor.font_file2(file_id);
    }
    descriptor.finish();

    // Font program.
    let mut stream = pdf.stream(file_id, &program.data);
    stream.filter(Filter::FlateDecode);
    if cff {
        stream.pair(Name(b"Subtype"), Name(b"CIDFontType0C"));
    } else {
        stream.pair(Name(b"Length1"), program.raw_len as i32);
    }
    stream.finish();

    if let (Some(id), Some(map)) = (map_id, &program.cid_to_gid) {
        pdf.stream(id, map).filter(Filter::FlateDecode);
    }

    // ToUnicode CMap.
    let mut cmap = UnicodeCmap::new(
        Name(b"Custom"),
        SystemInfo { registry: Str(b"Adobe"), ordering: Str(b"UCS"), supplement: 0 },
    );
    for (&cid, (_, text)) in glyphs {
        if !text.is_empty() {
            cmap.pair_with_multiple(cid, text.chars());
        }
    }
    let cmap_data = crate::compress(&cmap.finish());
    pdf.cmap(cmap_id, &cmap_data).filter(Filter::FlateDecode);

    type0_id
}
