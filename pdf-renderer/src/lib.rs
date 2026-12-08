//! Vector PDF renderer for ZPL draw instructions.
//!
//! Every element is emitted as native PDF content: text as embedded-font text objects,
//! boxes/lines/circles and barcode bars/QR modules as filled paths, and ^GF graphics as
//! 1-bit image masks. No raster of the whole label is ever produced. The layout comes from
//! `vector_layout`; this crate is its PDF [`vector_layout::Surface`] (see `surface.rs`).

use pdf_writer::writers::Resources;
use pdf_writer::{Filter, Finish, Name, Pdf, Rect, Ref};
use vector_layout::{Fonts, ImageMask};
use zpl_state_manager::{DrawInstruction, PageSetup, DEFAULT_DPMM};

mod fonts;
mod surface;

pub use vector_layout::FontId;

use surface::PdfSurface;

pub struct PdfRenderer {
    width: u32,
    height: u32,
    dpmm: u32,
    parallel: bool,
    inverted: bool,
    mirrored: bool,
}

impl PdfRenderer {
    pub fn new(width: u32, height: u32) -> Self {
        Self::with_dpmm(width, height, DEFAULT_DPMM)
    }

    /// Renderer for a `width` x `height` dot label on a `dpmm` dots/mm printer (6, 8, 12 or
    /// 24): each dot is 72 / 152, 203, 300 or 600 points.
    pub fn with_dpmm(width: u32, height: u32, dpmm: u32) -> Self {
        Self { width, height, dpmm, parallel: false, inverted: false, mirrored: false }
    }

    /// Renderer for a label's page settings: size and resolution plus ^PO inversion and ^PM
    /// mirroring.
    pub fn for_page(page: &PageSetup) -> Self {
        Self { inverted: page.inverted, mirrored: page.mirrored, ..Self::with_dpmm(page.width, page.height, page.dpmm) }
    }

    /// Subsets each font on its own short-lived thread while the page is compressed.
    ///
    /// Off by default: thread start-up (and a fresh per-thread compressor) costs more than
    /// it saves on Linux, measured ~25-80% slower per render, and far worse on small cloud
    /// VMs. It only shaved ~20 µs off font-heavy labels on an idle macOS machine.
    pub fn parallel_fonts(mut self) -> Self {
        self.parallel = true;
        self
    }

    pub fn render(&self, instructions: &[DrawInstruction]) -> Vec<u8> {
        let page = PageSetup {
            width: self.width,
            height: self.height,
            inverted: self.inverted,
            mirrored: self.mirrored,
            dpmm: self.dpmm,
            scale: (1, 1),
        };
        self.render_pages(&[(page, instructions)])
    }

    /// Renders one PDF page per label, each with its own size, resolution and ^PO / ^PM
    /// settings; the renderer's own page settings are not used. Fonts and images are shared
    /// by all pages, so each font is embedded once, subset to the glyphs of every page.
    pub fn render_pages(&self, pages: &[(PageSetup, &[DrawInstruction])]) -> Vec<u8> {
        let mut surface = PdfSurface::new();
        surface.pages.reserve(pages.len());
        let mut fonts = Fonts::default();
        for (setup, instructions) in pages {
            vector_layout::render_page(&mut surface, &mut fonts, setup, instructions);
        }
        self.write_document(surface, &fonts)
    }

    fn write_document(&self, surface: PdfSurface, fonts: &Fonts) -> Vec<u8> {
        let PdfSurface { pages, fonts: used, images: masks, uses_difference, .. } = surface;
        let mut alloc = Ref::new(1);
        let catalog_id = alloc.bump();
        let pages_id = alloc.bump();
        let resources_id = alloc.bump();
        let gs_diff_id = alloc.bump();
        let page_ids: Vec<(Ref, Ref)> = pages.iter().map(|_| (alloc.bump(), alloc.bump())).collect();

        let mut pdf = Pdf::new();
        pdf.catalog(catalog_id).pages(pages_id);
        pdf.pages(pages_id).kids(page_ids.iter().map(|&(page, _)| page)).count(page_ids.len() as i32);

        // With `parallel_fonts`, font subsetting runs on worker threads while this thread
        // deflates the rest.
        let (programs, (contents, images)) = used.build_programs(fonts, self.parallel, || {
            let images: Vec<Vec<u8>> = masks.iter().map(|img| compress(&img.data)).collect();
            let contents: Vec<Vec<u8>> = pages.iter().map(|(raw, ..)| compress(raw)).collect();
            (contents, images)
        });

        let font_refs = used.write(fonts, &mut pdf, &mut alloc, programs);
        let image_refs: Vec<Ref> =
            masks.iter().zip(&images).map(|(img, data)| write_image_mask(img, &mut pdf, &mut alloc, data)).collect();

        if uses_difference {
            pdf.ext_graphics(gs_diff_id).blend_mode(pdf_writer::types::BlendMode::Difference);
        }

        // One resource dictionary, shared by every page.
        let mut resources = pdf.indirect(resources_id).start::<Resources>();
        {
            let mut fonts = resources.fonts();
            for (name, id) in &font_refs {
                fonts.pair(Name(name.as_bytes()), *id);
            }
        }
        {
            let mut xobjects = resources.x_objects();
            for (i, id) in image_refs.iter().enumerate() {
                xobjects.pair(Name(format!("Im{i}").as_bytes()), *id);
            }
        }
        if uses_difference {
            resources.ext_g_states().pair(Name(b"GsDiff"), gs_diff_id);
        }
        resources.finish();

        for ((_, page_w, page_h), (&(page_id, content_id), content)) in pages.iter().zip(page_ids.iter().zip(&contents)) {
            let mut page = pdf.page(page_id);
            page.media_box(Rect::new(0.0, 0.0, *page_w, *page_h));
            page.parent(pages_id);
            page.contents(content_id);
            page.pair(Name(b"Resources"), resources_id);
            page.finish();
            pdf.stream(content_id, content).filter(Filter::FlateDecode);
        }

        pdf.finish()
    }
}

/// Writes `mask` as an /ImageMask XObject; `compressed` is `compress(&mask.data)`.
fn write_image_mask(mask: &ImageMask, pdf: &mut Pdf, alloc: &mut Ref, compressed: &[u8]) -> Ref {
    let id = alloc.bump();
    let mut image = pdf.image_xobject(id, compressed);
    image.filter(Filter::FlateDecode);
    image.width(mask.width as i32);
    image.height(mask.height as i32);
    image.image_mask(true);
    image.bits_per_component(1);
    // Default decode paints sample 0; invert so set bits (black dots) paint.
    image.decode([1.0, 0.0]);
    id
}

/// zlib-compresses `data` at level 1: a few percent larger than level 6 but roughly twice
/// as fast. The compressor (~300 KB of hash tables) is reused across calls, since
/// allocating and zeroing a fresh one dominated the cost for the small streams of a label.
pub(crate) fn compress(data: &[u8]) -> Vec<u8> {
    use miniz_oxide::deflate::core::{compress, CompressorOxide, TDEFLFlush, TDEFLStatus};
    use miniz_oxide::DataFormat;

    thread_local! {
        static COMPRESSOR: std::cell::RefCell<Box<CompressorOxide>> =
            std::cell::RefCell::new(Box::new(CompressorOxide::new(0)));
    }

    COMPRESSOR.with_borrow_mut(|compressor| {
        compressor.reset();
        compressor.set_format_and_level(DataFormat::Zlib, 1);

        let mut input = data;
        let mut output = vec![0; (data.len() / 2).max(64)];
        let mut out_pos = 0;
        loop {
            let (status, bytes_in, bytes_out) = compress(compressor, input, &mut output[out_pos..], TDEFLFlush::Finish);
            out_pos += bytes_out;
            input = &input[bytes_in..];
            match status {
                TDEFLStatus::Done => {
                    output.truncate(out_pos);
                    return output;
                }
                TDEFLStatus::Okay => {
                    if output.len() - out_pos < 64 {
                        output.resize(output.len() * 2, 0);
                    }
                }
                status => panic!("deflate failed: {status:?}"),
            }
        }
    })
}

pub fn save_pdf(bytes: &[u8], path: &str) -> std::io::Result<()> {
    std::fs::write(path, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zpl_parser::Parser;
    use zpl_state_manager::StateManager;

    fn render_zpl(zpl: &str) -> String {
        let pages = StateManager::new().process_pages(Parser::new(zpl).parse().unwrap());
        let pages: Vec<_> = pages.iter().map(|p| (p.setup, p.instructions.as_slice())).collect();
        let pdf = PdfRenderer::new(1, 1).render_pages(&pages);
        // Only the dictionaries are inspected; streams are binary.
        String::from_utf8_lossy(&pdf).into_owned()
    }

    fn count(pdf: &str, needle: &str) -> usize {
        pdf.matches(needle).count()
    }

    #[test]
    fn one_pdf_page_per_label() {
        let pdf = render_zpl("^XA^PW406^LL203^FO10,10^A0N,30^FDone^FS^XZ^XA^PW203^FO10,10^A0N,30^FDtwo^FS^XZ");
        assert_eq!(count(&pdf, "/Type /Page\n"), 2);
        assert!(pdf.contains("/Count 2"));
        // Each page has its own size (^LL carries over); one font embedding serves both.
        assert!(pdf.contains("/MediaBox [0 0 144 72]"));
        assert!(pdf.contains("/MediaBox [0 0 72 72]"));
        assert_eq!(count(&pdf, "/FontFile"), 1);
    }

    #[test]
    fn copies_share_images() {
        let pdf = render_zpl("^XA^PQ3^FO10,10^GFA,2,2,1,FF00^FS^XZ");
        assert_eq!(count(&pdf, "/Type /Page\n"), 3);
        assert_eq!(count(&pdf, "/ImageMask"), 1);
    }

    fn render_at(zpl: &str, dpmm: u32) -> String {
        let mut state = StateManager::new();
        state.set_dpmm(dpmm);
        let pages = state.process_pages(Parser::with_dpmm(zpl, dpmm).parse().unwrap());
        let pages: Vec<_> = pages.iter().map(|p| (p.setup, p.instructions.as_slice())).collect();
        String::from_utf8_lossy(&PdfRenderer::for_page(&pages[0].0).render_pages(&pages)).into_owned()
    }

    #[test]
    fn page_size_follows_resolution() {
        // The default label is 4 x 6 inches (288 x 432 pt) at every resolution.
        for dpmm in [6, 8, 12, 24] {
            assert!(render_at("^XA^FO10,10^GB50,50,5^FS^XZ", dpmm).contains("/MediaBox [0 0 288 432]"), "{dpmm}");
        }
        // 4 x 6 inches in dots.
        assert!(render_at("^XA^PW812^LL1218^XZ", 8).contains("/MediaBox [0 0 288 432]"));
        assert!(render_at("^XA^PW1200^LL1800^XZ", 12).contains("/MediaBox [0 0 288 432]"));
        // The same dots are smaller on a finer printhead.
        assert!(render_at("^XA^PW600^LL300^XZ", 12).contains("/MediaBox [0 0 144 72]"));
        assert!(PdfRenderer::with_dpmm(600, 300, 12).render(&[]).windows(22).any(|w| w == b"/MediaBox [0 0 144 72]"));
        // ^JMB: half as many, twice as large dots.
        assert!(render_at("^XA^JMB^PW406^LL609^XZ", 8).contains("/MediaBox [0 0 288 432]"));
        assert!(render_at("^XA^JMB^FO1,1^GB5,5,5^FS^XZ", 12).contains("/MediaBox [0 0 288 432]"));
    }

    #[test]
    fn control_characters_print_nothing() {
        let plain = render_zpl("^XA^FO10,10^A0N,30^FDVAN:^FS^FO10,60^ADN^FDab^FS^XZ");
        assert_eq!(render_zpl("^XA^FO10,10^A0N,30^FDVAN:\r\n^FS^FO10,60^ADN^FDa\nb^FS^XZ"), plain);
        assert_eq!(render_zpl("^XA^FO10,10^A0N,30^FH^FDVAN:_0D_0A^FS^FO10,60^ADN^FH^FDa_09_7Fb^FS^XZ"), plain);
    }

    #[test]
    fn render_is_a_single_page() {
        let pdf = PdfRenderer::new(203, 203).render(&[]);
        let pdf = String::from_utf8_lossy(&pdf);
        assert_eq!(count(&pdf, "/Type /Page\n"), 1);
        assert!(pdf.contains("/MediaBox [0 0 72 72]"));
    }

    fn text(text: &str, font: zpl_parser::command::FontName, orientation: zpl_parser::command::Orientation) -> DrawInstruction {
        DrawInstruction::DrawText {
            x: 50,
            y: 60,
            text: text.into(),
            font,
            height: 40,
            width: 0,
            orientation,
            justification: zpl_parser::command::Justification::Left,
            anchor: zpl_state_manager::TextAnchor::Top,
            block: None,
            direction: zpl_parser::command::FieldDirection::Horizontal,
            char_gap: 0,
            custom_font: None,
            layout: Default::default(),
        }
    }

    fn font0(s: &str) -> DrawInstruction {
        text(s, zpl_parser::command::FontName::Font0, zpl_parser::command::Orientation::Normal)
    }

    fn with_custom(mut ins: DrawInstruction, data: Vec<u8>) -> DrawInstruction {
        if let DrawInstruction::DrawText { custom_font, .. } = &mut ins {
            *custom_font = Some(std::sync::Arc::new(data));
        }
        ins
    }

    /// The raw (uncompressed) content stream drawing `instructions`, with no page set up.
    fn content(instructions: &[DrawInstruction]) -> String {
        let mut surface = PdfSurface::new();
        let mut fonts = Fonts::default();
        for instruction in instructions {
            vector_layout::render_instruction(&mut surface, &mut fonts, DEFAULT_DPMM, instruction);
        }
        String::from_utf8_lossy(&surface.content.finish()).into_owned()
    }

    fn content_of(zpl: &str) -> String {
        let pages = StateManager::new().process_pages(Parser::new(zpl).parse().unwrap());
        content(&pages[0].instructions)
    }

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    /// Every FlateDecode stream of `pdf`, inflated.
    fn streams(pdf: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = pdf;
        while let Some(i) = rest.windows(7).position(|w| w == b"stream\n") {
            let body = &rest[i + 7..];
            let end = body.windows(10).position(|w| w == b"\nendstream").unwrap_or(body.len());
            if let Ok(data) = miniz_oxide::inflate::decompress_to_vec_zlib(&body[..end]) {
                out.push(String::from_utf8_lossy(&data).into_owned());
            }
            rest = &body[(end + 10).min(body.len())..];
        }
        out
    }

    #[test]
    fn page_maps_dots_to_points_and_paints_the_stock() {
        let pdf = PdfRenderer::new(406, 203).render(&[]);
        let page = streams(&pdf).into_iter().find(|s| s.contains(" cm")).unwrap();
        assert!(page.starts_with("0.3546798 0 0 -0.3546798 0 72 cm\n1 g\n0 0 406 203 re\nf\n0 g"), "{page}");
        let flipped = PdfRenderer::for_page(&PageSetup { inverted: true, ..PageSetup::default() }).render(&[]);
        assert!(streams(&flipped).iter().any(|s| s.contains("-1 0 0 -1 812 1218 cm")));
    }

    #[test]
    fn reverse_uses_the_difference_blend_state() {
        let c = content_of("^XA^FO10,20^FR^GB100,50,50^FS^XZ");
        assert!(c.starts_with("q\n/GsDiff gs\n1 g\n"), "{c}");
        assert!(c.trim_end().ends_with("Q\nQ"), "{c}");
        let pdf = render_zpl("^XA^FO10,20^FR^GB100,50,50^FS^XZ");
        assert!(pdf.contains("/BM /Difference") && pdf.contains("/GsDiff"));
        assert!(!render_zpl("^XA^FO10,20^GB100,50,50^FS^XZ").contains("/GsDiff"));
    }

    #[test]
    fn image_masks_are_flipped_into_place() {
        let c = content_of("^XA^FO10,20^GFA,2,2,1,FF00^FS^XZ");
        assert_eq!(c, "q\n8 0 0 -2 10 22 cm\n0 g\n/Im0 Do\nQ");
    }

    #[test]
    fn writes_image_mask_xobject() {
        let m = ImageMask::from_rows(1, &[0xAA, 0x55]).unwrap();
        let mut pdf = Pdf::new();
        let mut alloc = Ref::new(10);
        let id = write_image_mask(&m, &mut pdf, &mut alloc, &compress(&m.data));
        assert_eq!(id, Ref::new(10));
        let bytes = pdf.finish();
        let s = String::from_utf8_lossy(&bytes);
        assert!(s.contains("/ImageMask true"));
        assert!(s.contains("/BitsPerComponent 1"));
        assert!(s.contains("/Decode [1 0]"));
        assert!(s.contains("/FlateDecode"));
        assert!(s.contains("/Width 8"));
        assert!(s.contains("/Height 2"));
    }

    #[test]
    fn char_gap_spacing_is_reset_after_the_text() {
        let c = content_of("^XA^FO50,60^A0N,40^FP,8^FDABC^FS^XZ");
        // 8 dots at a 40-dot em is 0.2 text-space units.
        assert!(c.contains("0.2 Tc"), "{c}");
        assert!(c.contains("0 Tc\nET"), "{c}");
        assert!(!content_of("^XA^FO50,60^A0N,40^FDABC^FS^XZ").contains("Tc"));
    }

    #[test]
    fn stroked_text_keeps_its_state_to_itself() {
        let c = content_of("^XA^FO50,60^ADN^FP,3^FDXY^FS^XZ");
        assert!(c.contains("1 j\n0 G\nBT\n2 Tr\n/F1 1 Tf"), "{c}");
        // Text state is restored with the graphics state around the stroked text.
        assert!(c.trim_end().ends_with("ET\nQ"), "{c}");
        assert!(!c.contains("0 Tc"), "{c}");
    }

    #[test]
    fn shaped_glyphs_are_shown_with_tj() {
        let mut ins = font0("بيت office");
        if let DrawInstruction::DrawText { layout, .. } = &mut ins {
            *layout = zpl_parser::command::TextLayout { default_glyph: false, bidi: true, shaping: true, opentype: true };
        }
        let c = content(&[ins]);
        assert!(c.contains("TJ"), "{c}");
        // One font switch per font change, not per run.
        assert_eq!(c.matches(" Tf").count(), 2, "{c}");
    }

    #[test]
    fn draw_text_embeds_type0_font_with_tounicode() {
        let pdf = PdfRenderer::new(400, 300).render(&[font0("Hello 123")]);
        assert!(pdf.starts_with(b"%PDF"));
        assert!(contains(&pdf, b"/Type0"));
        assert!(contains(&pdf, b"/ToUnicode"));
        assert!(contains(&pdf, b"/Identity-H"));
        assert!(contains(&pdf, b"/F0"));
    }

    #[test]
    fn truetype_font_uses_fontfile2_and_identity_gid_map() {
        let mut used = fonts::UsedFonts::default();
        let (name, gids) = used.use_glyphs(FontId::DejaVuMono, "0123");
        assert_eq!(name.0, b"F1");
        assert!(gids.iter().all(|&g| g != 0));
        let fonts = Fonts::default();
        let mut pdf = Pdf::new();
        let mut alloc = Ref::new(1);
        let (programs, ()) = used.build_programs(&fonts, true, || ());
        let refs = used.write(&fonts, &mut pdf, &mut alloc, programs);
        assert_eq!(refs.len(), 1);
        let bytes = pdf.finish();
        assert!(contains(&bytes, b"/CIDFontType2"));
        assert!(contains(&bytes, b"/FontFile2"));
        assert!(contains(&bytes, b"/CIDToGIDMap /Identity"));
    }

    #[test]
    fn all_orientations_render() {
        use zpl_parser::command::Orientation;
        for o in [Orientation::Normal, Orientation::Rotated90, Orientation::Rotated180, Orientation::Rotated270] {
            let pdf = PdfRenderer::new(400, 300).render(&[text("AB", zpl_parser::command::FontName::Font0, o)]);
            assert!(contains(&pdf, b"/Type0"));
        }
    }

    #[test]
    fn fallback_fonts_are_embedded_and_unused_ones_are_not() {
        let pdf = PdfRenderer::new(400, 300).render(&[font0("AЖB")]);
        assert!(contains(&pdf, b"ZplSansCn") && contains(&pdf, b"DejaVuSans-Bold"));
        // Every character from the fallback: font 0 is never shown, so not embedded.
        let pdf = PdfRenderer::new(400, 300).render(&[font0("ЖЖ")]);
        assert!(!contains(&pdf, b"ZplSansCn") && contains(&pdf, b"DejaVuSans-Bold"));
    }

    #[test]
    fn custom_truetype_font_is_embedded_and_subset() {
        let ins = with_custom(font0("Hello"), FontId::DejaVuMono.data().to_vec());
        assert!(content(std::slice::from_ref(&ins)).contains("/C0 1 Tf"));
        let pdf = PdfRenderer::new(400, 300).render(&[ins.clone(), ins]);
        assert!(contains(&pdf, b"/FontFile2") && contains(&pdf, b"/CIDFontType2"));
        assert!(contains(&pdf, b"+DejaVuSansMono"));
        // Subset: far smaller than the 340 KB font.
        assert!(pdf.len() < 30_000, "{}", pdf.len());
    }

    #[test]
    fn custom_cff_font_uses_fontfile3() {
        let pdf = PdfRenderer::new(400, 300).render(&[with_custom(font0("Hello"), FontId::Triumvirate.data().to_vec())]);
        assert!(contains(&pdf, b"/FontFile3") && contains(&pdf, b"/CIDFontType0C"));
    }

    #[test]
    fn unparseable_custom_font_falls_back_to_font_zero() {
        let pdf = PdfRenderer::new(400, 300).render(&[with_custom(font0("Hello"), b"not a font".to_vec())]);
        assert!(contains(&pdf, b"ZplSansCn") && !contains(&pdf, b"/C0"));
    }

    #[test]
    fn tounicode_maps_shaped_glyphs_to_source_text() {
        let layout = zpl_parser::command::TextLayout { default_glyph: false, bidi: true, shaping: true, opentype: true };
        let shaped = |s: &str| {
            let mut ins = font0(s);
            if let DrawInstruction::DrawText { layout: l, .. } = &mut ins {
                *l = layout;
            }
            ins
        };
        let pdf = PdfRenderer::new(600, 300).render(&[shaped("office"), shaped("بيت")]);
        let cmaps: String = streams(&pdf).into_iter().filter(|s| s.contains("beginbfchar") || s.contains("beginbfrange")).collect();
        let cmaps = cmaps.to_uppercase();
        // The "ffi" or "fi" ligature maps back to its characters.
        assert!(cmaps.contains("<00660069>") || cmaps.contains("<006600660069>"), "{cmaps}");
        // Arabic contextual forms map to the base letters.
        for c in ["<0628>", "<064A>", "<062A>"] {
            assert!(cmaps.contains(c), "{c} missing in {cmaps}");
        }
    }

    #[test]
    fn tounicode_maps_superset_levels_and_extended_subsets() {
        let cmap = |ins: DrawInstruction| -> String {
            let pdf = PdfRenderer::new(400, 300).render(&[ins]);
            streams(&pdf).into_iter().filter(|s| s.contains("beginbfchar")).collect::<String>().to_uppercase()
        };
        // ASCII text: the superset's CMap, which maps every printable ASCII glyph.
        let ascii = cmap(font0("Hi-"));
        for c in ["<0048>", "<0069>", "<2212>", "<007E>"] {
            assert!(ascii.contains(c), "{c} missing in {ascii}");
        }
        // European text: the second level's CMap.
        let accented = cmap(font0("Hé"));
        for c in ["<0048>", "<00E9>", "<0142>", "<20AC>"] {
            assert!(accented.contains(c), "{c} missing in {accented}");
        }
        // Other text: an extended subset, whose CMap maps only the glyphs shown.
        let pdf = PdfRenderer::new(400, 300).render(&[font0("Hб")]);
        let other = streams(&pdf).into_iter().find(|s| s.contains("beginbfchar") && s.to_uppercase().contains("<0431>"));
        assert!(other.is_some_and(|c| !c.to_uppercase().contains("<007E>")), "{:?}", streams(&pdf));
    }

    #[test]
    fn writes_sample_pdf_when_requested() {
        use zpl_parser::command::Orientation;
        if let Ok(path) = std::env::var("PDF_TEXT_SAMPLE") {
            let ins: Vec<_> = [
                (Orientation::Normal, 20, 20),
                (Orientation::Rotated90, 300, 20),
                (Orientation::Rotated180, 20, 200),
                (Orientation::Rotated270, 300, 380),
            ]
            .into_iter()
            .map(|(o, x, y)| {
                let mut ins = text("Hello World", zpl_parser::command::FontName::Font0, o);
                if let DrawInstruction::DrawText { x: ix, y: iy, .. } = &mut ins {
                    (*ix, *iy) = (x, y);
                }
                ins
            })
            .collect();
            std::fs::write(&path, PdfRenderer::new(406, 406).render(&ins)).unwrap();
        }
    }
}
