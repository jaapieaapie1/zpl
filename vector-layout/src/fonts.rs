//! Font faces: the built-in fonts ([`FontId`]) and TrueType/OpenType fonts downloaded by
//! the label (~DU / ~DT / ~DY), registered per document with [`Fonts::register_custom`] and
//! parsed once per [`Fonts`].

use std::sync::{Arc, OnceLock};

use subsetter::GlyphRemapper;
use ttf_parser::{Face, GlyphId, Tag};

/// Fonts built into the renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FontId {
    /// ZplSansCn-Bold.otf (CFF, TeX Gyre Heros Cn Bold with font 0 metrics) — ZPL scalable font 0 / text default.
    Triumvirate,
    /// DejaVuSansMono.ttf — barcode interpretation lines and the bitmap fonts A, C, D, F, G.
    DejaVuMono,
    /// DejaVuSans-Bold.ttf — per-character fallback for glyphs the other fonts lack
    /// (Greek, Cyrillic, symbols such as ™ ® €, ...).
    DejaVuSansBold,
    /// OCRB.otf (CFF) — bitmap font E.
    OcrB,
    /// OCRA.ttf — bitmap font H.
    OcrA,
    /// DejaVuSansMono-Bold.ttf — bitmap font B.
    DejaVuMonoBold,
}

/// Number of [`FontId`]s, for per-font caches indexed by `id as usize`.
pub const BUILTIN_FONTS: usize = 6;

impl FontId {
    /// Raw font file bytes (face index 0). The files are included by png-renderer, which
    /// renders with the same fonts, and read from its statics at run time: a `static`
    /// initialised from them would be const-evaluated and give this crate a second copy of
    /// every font.
    pub fn data(self) -> &'static [u8] {
        match self {
            FontId::Triumvirate => png_renderer::TRIUMVIRATE,
            FontId::DejaVuMono => png_renderer::DEJAVU_SANS_MONO,
            // pdf-renderer/fonts/DejaVuSans-Bold.ttf
            FontId::DejaVuSansBold => png_renderer::DEJAVU_SANS_BOLD,
            FontId::OcrB => png_renderer::OCR_B,
            FontId::OcrA => png_renderer::OCR_A,
            FontId::DejaVuMonoBold => png_renderer::DEJAVU_SANS_MONO_BOLD,
        }
    }

    /// Parsed font face (parsed once, cached for the process lifetime).
    pub fn face(self) -> &'static Face<'static> {
        static FACES: [OnceLock<Face<'static>>; BUILTIN_FONTS] = [const { OnceLock::new() }; BUILTIN_FONTS];
        FACES[self as usize].get_or_init(|| Face::parse(self.data(), 0).expect("embedded font must parse"))
    }

    /// Shaping face over the same bytes as [`FontId::data`] (built once, cached).
    pub(crate) fn shaper(self) -> &'static rustybuzz::Face<'static> {
        static SHAPERS: [OnceLock<rustybuzz::Face<'static>>; BUILTIN_FONTS] = [const { OnceLock::new() }; BUILTIN_FONTS];
        SHAPERS[self as usize].get_or_init(|| rustybuzz::Face::from_face(self.face().clone()))
    }

    /// [`Face::glyph_index`] of `ch`, looked up once per font for ASCII.
    pub fn glyph_index(self, ch: char) -> Option<GlyphId> {
        static ASCII: [OnceLock<[Option<GlyphId>; 128]>; BUILTIN_FONTS] = [const { OnceLock::new() }; BUILTIN_FONTS];
        let ascii = ASCII[self as usize].get_or_init(|| std::array::from_fn(|c| self.face().glyph_index(char::from(c as u8))));
        match ascii.get(ch as usize) {
            Some(&glyph) => glyph,
            None => self.face().glyph_index(ch),
        }
    }

    /// Glyph ID for `ch` (0 / .notdef when the font has no glyph for it).
    pub fn glyph(self, ch: char) -> u16 {
        self.glyph_index(ch).map(|g| g.0).unwrap_or(0)
    }
}

/// A font text can be shown in: built in, or downloaded by the label. Ordered built-ins
/// first, then downloaded fonts in registration order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FontKey {
    Builtin(FontId),
    /// Index into the document's [`Fonts`], in registration order.
    Custom(u16),
}

impl From<FontId> for FontKey {
    fn from(id: FontId) -> Self {
        FontKey::Builtin(id)
    }
}

/// A downloaded font. `face` borrows `data`'s heap buffer, so it is declared first and
/// therefore dropped first; the buffer is never mutated (it sits behind an `Arc`).
struct CustomFont {
    /// Shaping face, built on first use (^PA shaping); borrows `data` like `face`.
    shaper: OnceLock<Option<rustybuzz::Face<'static>>>,
    face: Option<Face<'static>>,
    data: Arc<Vec<u8>>,
}

impl CustomFont {
    fn new(data: &Arc<Vec<u8>>) -> Self {
        let data = Arc::clone(data);
        // SAFETY: the bytes live on the heap owned by `data`, which this struct keeps alive
        // and never mutates; `face` is dropped before `data` (field order), and the face is
        // only handed out with lifetimes bounded by a borrow of the registry.
        let bytes: &'static [u8] = unsafe { std::slice::from_raw_parts(data.as_ptr(), data.len()) };
        let face = Face::parse(bytes, 0).ok().filter(|face| usable(bytes, face));
        CustomFont { shaper: OnceLock::new(), face, data }
    }
}

/// Whether `face` has outlines a PDF can embed subset. TrueType subsetting failures are
/// survivable (pdf-renderer embeds the whole font instead); CFF ones cost glyphs, so CFF fonts
/// get a trial subset up front. CFF2 / bitmap-only fonts are rejected. Decided here rather
/// than per backend so all backends fall back to font 0 for the same fonts.
fn usable(data: &[u8], face: &Face) -> bool {
    let raw = face.raw_face();
    if raw.table(Tag::from_bytes(b"glyf")).is_some() {
        return face.number_of_glyphs() > 0;
    }
    if raw.table(Tag::from_bytes(b"CFF ")).is_some() {
        let mut remapper = GlyphRemapper::new();
        for ch in ['A', '0', 'a'] {
            if let Some(g) = face.glyph_index(ch) {
                remapper.remap(g.0);
            }
        }
        return subsetter::subset(data, 0, &remapper).is_ok();
    }
    false
}

/// The faces of a document: built-in fonts plus the downloaded fonts its labels use.
#[derive(Default)]
pub struct Fonts {
    /// Downloaded fonts seen so far (parsed or not), in registration order.
    custom: Vec<CustomFont>,
}

impl Fonts {
    /// Registers a downloaded font. Returns `None` when it can't be parsed or embedded, in
    /// which case callers fall back to a built-in font. The same `Arc` (or identical bytes)
    /// yields the same key, so a font is parsed at most once per document.
    pub fn register_custom(&mut self, data: &Arc<Vec<u8>>) -> Option<FontKey> {
        let index = match self
            .custom
            .iter()
            .position(|c| Arc::ptr_eq(&c.data, data) || (c.data.len() == data.len() && c.data[..] == data[..]))
        {
            Some(i) => i,
            None => {
                let index = self.custom.len();
                if index > u16::MAX as usize {
                    return None;
                }
                self.custom.push(CustomFont::new(data));
                index
            }
        };
        self.custom[index].face.as_ref().map(|_| FontKey::Custom(index as u16))
    }

    /// Parsed face of `key`. Custom keys only come from [`Fonts::register_custom`], which
    /// hands them out for parsed fonts only.
    pub fn face(&self, key: FontKey) -> &Face<'_> {
        match key {
            FontKey::Builtin(id) => id.face(),
            FontKey::Custom(i) => self.custom[i as usize].face.as_ref().expect("custom font key without a face"),
        }
    }

    /// [`Face::glyph_index`] of `ch` in `key`.
    pub fn glyph_index(&self, key: FontKey, ch: char) -> Option<GlyphId> {
        match key {
            FontKey::Builtin(id) => id.glyph_index(ch),
            FontKey::Custom(_) => self.face(key).glyph_index(ch),
        }
    }

    /// Raw font file of `key`; its face is at index 0.
    pub fn data(&self, key: FontKey) -> &[u8] {
        match key {
            FontKey::Builtin(id) => id.data(),
            FontKey::Custom(i) => &self.custom[i as usize].data,
        }
    }

    /// Shaping face of `key`, over the same font bytes as [`Fonts::face`].
    pub(crate) fn shaper(&self, key: FontKey) -> &rustybuzz::Face<'_> {
        match key {
            FontKey::Builtin(id) => id.shaper(),
            FontKey::Custom(i) => {
                let custom = &self.custom[i as usize];
                custom
                    .shaper
                    .get_or_init(|| custom.face.clone().map(rustybuzz::Face::from_face))
                    .as_ref()
                    .expect("custom font key without a face")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glyph_index_matches_the_face() {
        let ids = [FontId::Triumvirate, FontId::DejaVuMono, FontId::DejaVuSansBold, FontId::OcrB, FontId::OcrA, FontId::DejaVuMonoBold];
        for id in ids {
            for ch in ('\0'..='\u{3ff}').chain(['€', '™', '\u{2212}', '\u{fffd}']) {
                assert_eq!(id.glyph_index(ch), id.face().glyph_index(ch), "{id:?} {ch:?}");
            }
        }
    }

    #[test]
    fn same_custom_font_is_registered_once() {
        let data = Arc::new(FontId::DejaVuMono.data().to_vec());
        let mut fonts = Fonts::default();
        let a = fonts.register_custom(&data);
        let b = fonts.register_custom(&Arc::new(data.to_vec()));
        assert!(a.is_some() && a == b);
    }

    #[test]
    fn unparseable_custom_font_is_rejected() {
        let mut fonts = Fonts::default();
        assert!(fonts.register_custom(&Arc::new(b"not a font".to_vec())).is_none());
        // It still takes an index, so the next font's key is stable.
        assert_eq!(fonts.register_custom(&Arc::new(FontId::OcrA.data().to_vec())), Some(FontKey::Custom(1)));
    }
}
