//! Vector SVG renderer for ZPL draw instructions.
//!
//! The layout comes from `vector_layout`, shared with the PDF renderer, so both draw the
//! same shapes; this crate is its SVG [`vector_layout::Surface`] (see `surface.rs`). Text is
//! drawn as glyph outlines (each glyph defined once per SVG and placed with `<use>`), so the
//! output needs no fonts and looks the same in every viewer. Boxes, barcodes and symbols are
//! filled paths and ^GF graphics 1-bit PNG images.
//!
//! An SVG holds one page, so a document of several labels (^XA..^XZ formats, ^PQ copies) is
//! one SVG per label: [`SvgRenderer::render_pages`] returns them in order.

use vector_layout::Fonts;
use zpl_state_manager::{DrawInstruction, PageSetup, DEFAULT_DPMM};

mod mask_png;
mod surface;
mod write;

use surface::SvgSurface;

pub struct SvgRenderer {
    page: PageSetup,
    prefix: String,
}

impl SvgRenderer {
    pub fn new(width: u32, height: u32) -> Self {
        Self::with_dpmm(width, height, DEFAULT_DPMM)
    }

    /// Renderer for a `width` x `height` dot label on a `dpmm` dots/mm printer (6, 8, 12 or
    /// 24); the SVG's width and height are the label's size in millimetres.
    pub fn with_dpmm(width: u32, height: u32, dpmm: u32) -> Self {
        Self::for_page(&PageSetup { width, height, dpmm, ..PageSetup::default() })
    }

    /// Renderer for a label's page settings: size and resolution plus ^PO inversion and ^PM
    /// mirroring.
    pub fn for_page(page: &PageSetup) -> Self {
        Self { page: *page, prefix: String::new() }
    }

    /// Prefixes every element id (glyph definitions, clip paths) with `prefix`, so SVGs of
    /// separate renders can be inlined into one HTML page, where ids share one namespace.
    /// Characters other than ASCII letters, digits, `-` and `_` are dropped.
    pub fn with_id_prefix(mut self, prefix: &str) -> Self {
        self.prefix = prefix.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).collect();
        if self.prefix.starts_with(|c: char| !c.is_ascii_alphabetic() && c != '_') {
            self.prefix.insert(0, '_');
        }
        self
    }

    pub fn render(&self, instructions: &[DrawInstruction]) -> String {
        self.render_pages(&[(self.page, instructions)]).pop().expect("one page")
    }

    /// Renders one SVG document per label, each with its own size, resolution and ^PO / ^PM
    /// settings; the renderer's own page settings are not used. Element ids are unique
    /// across all of them, so they can be inlined into one HTML page together.
    pub fn render_pages(&self, pages: &[(PageSetup, &[DrawInstruction])]) -> Vec<String> {
        let mut surface = SvgSurface::new(self.prefix.clone());
        surface.pages.reserve(pages.len());
        let mut fonts = Fonts::default();
        for (setup, instructions) in pages {
            vector_layout::render_page(&mut surface, &mut fonts, setup, instructions);
        }
        surface.pages
    }
}

pub fn save_svg(svg: &str, path: &str) -> std::io::Result<()> {
    std::fs::write(path, svg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vector_layout::FontId;
    use zpl_parser::Parser;
    use zpl_state_manager::StateManager;

    fn render_zpl(zpl: &str) -> Vec<String> {
        let pages = StateManager::new().process_pages(Parser::new(zpl).parse().unwrap());
        let pages: Vec<_> = pages.iter().map(|p| (p.setup, p.instructions.as_slice())).collect();
        SvgRenderer::new(1, 1).render_pages(&pages)
    }

    fn one(zpl: &str) -> String {
        let mut pages = render_zpl(zpl);
        assert_eq!(pages.len(), 1);
        pages.pop().unwrap()
    }

    fn count(svg: &str, needle: &str) -> usize {
        svg.matches(needle).count()
    }

    /// Checks that `svg` is well-formed: every tag closed in order, attributes quoted, no
    /// stray `<` or `&`.
    fn assert_well_formed(svg: &str) {
        let mut open: Vec<&str> = Vec::new();
        let mut rest = svg;
        while let Some(i) = rest.find('<') {
            assert!(rest[..i].trim().is_empty(), "text outside tags: {:?}", &rest[..i]);
            let end = rest[i..].find('>').expect("unterminated tag") + i;
            let tag = &rest[i + 1..end];
            assert!(!tag.contains('<') && !tag.contains('&'), "{tag}");
            assert_eq!(tag.matches('"').count() % 2, 0, "{tag}");
            if let Some(name) = tag.strip_prefix('/') {
                assert_eq!(open.pop(), Some(name), "{svg}");
            } else if !tag.ends_with('/') {
                open.push(tag.split(' ').next().unwrap());
            }
            rest = &rest[end + 1..];
        }
        assert!(rest.trim().is_empty());
        assert!(open.is_empty(), "unclosed {open:?}");
    }

    #[test]
    fn one_svg_per_label() {
        let pages = render_zpl("^XA^PW406^LL203^FO10,10^A0N,30^FDone^FS^XZ^XA^PW203^FO10,10^A0N,30^FDtwo^FS^XZ");
        assert_eq!(pages.len(), 2);
        // 203 dpi: 406 dots are 2 inches. ^LL carries over.
        assert!(pages[0].starts_with(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\" width=\"50.8mm\" height=\"25.4mm\" viewBox=\"0 0 406 203\">"
        ));
        assert!(pages[1].contains("width=\"25.4mm\" height=\"25.4mm\" viewBox=\"0 0 203 203\""));
        for page in &pages {
            assert_well_formed(page);
            assert_eq!(count(page, "<svg"), 1);
        }
        // Ids are unique across the pages of one render.
        assert!(pages[0].contains("id=\"g0\"") && !pages[1].contains("id=\"g0\""));
    }

    #[test]
    fn size_follows_resolution_and_format_scale() {
        let at = |zpl: &str, dpmm: u32| {
            let mut state = StateManager::new();
            state.set_dpmm(dpmm);
            let pages = state.process_pages(Parser::with_dpmm(zpl, dpmm).parse().unwrap());
            let pages: Vec<_> = pages.iter().map(|p| (p.setup, p.instructions.as_slice())).collect();
            SvgRenderer::for_page(&pages[0].0).render_pages(&pages).remove(0)
        };
        for dpmm in [6, 8, 12, 24] {
            assert!(at("^XA^FO10,10^GB50,50,5^FS^XZ", dpmm).contains("width=\"101.6mm\" height=\"152.4mm\""), "{dpmm}");
        }
        assert!(at("^XA^PW600^LL300^XZ", 12).contains("width=\"50.8mm\" height=\"25.4mm\" viewBox=\"0 0 600 300\""));
        // ^JMB: half as many, twice as large dots.
        assert!(at("^XA^JMB^PW406^LL609^XZ", 8).contains("width=\"101.6mm\" height=\"152.4mm\" viewBox=\"0 0 406 609\""));
        assert!(SvgRenderer::with_dpmm(600, 300, 12).render(&[]).contains("width=\"50.8mm\" height=\"25.4mm\""));
    }

    #[test]
    fn stock_is_painted_first_and_flips_are_applied() {
        let svg = SvgRenderer::new(406, 203).render(&[]);
        assert!(svg.contains("<g style=\"isolation:isolate\" fill=\"#000\">\n<path d=\"M0 0H406V203H0Z\" fill=\"#fff\"/>\n</g>\n</svg>\n"), "{svg}");
        let page = PageSetup { width: 406, height: 203, inverted: true, ..PageSetup::default() };
        let box_at = [DrawInstruction::DrawBox {
            x: 10,
            y: 20,
            width: 30,
            height: 40,
            thickness: 30,
            color: zpl_parser::command::LineColor::Black,
            rounding: 0,
        }];
        let svg = SvgRenderer::for_page(&page).render(&box_at);
        // Turned upside down: x and y mirrored about the label's centre.
        assert!(svg.contains("<path d=\"M396 183H366V143H396Z\" fill-rule=\"evenodd\"/>"), "{svg}");
        let mirrored = SvgRenderer::for_page(&PageSetup { inverted: false, mirrored: true, ..page }).render(&box_at);
        assert!(mirrored.contains("<path d=\"M396 20H366V60H396Z\" fill-rule=\"evenodd\"/>"), "{mirrored}");
    }

    #[test]
    fn reverse_paints_white_with_the_difference_blend() {
        let svg = one("^XA^FO10,20^FR^GB100,50,50^FS^XZ");
        assert!(svg.contains("<g style=\"mix-blend-mode:difference\">\n<path d=\"M10 20H110V70H10Z\" fill=\"#fff\" fill-rule=\"evenodd\"/>\n</g>"), "{svg}");
        assert_well_formed(&svg);
        assert!(!one("^XA^FO10,20^GB100,50,50^FS^XZ").contains("mix-blend-mode"));
    }

    #[test]
    fn reverse_text_strokes_and_fills_white() {
        let svg = one("^XA^FO50,60^FR^ADN^FP,3^FDXY^FS^XZ");
        assert!(svg.contains("<g style=\"mix-blend-mode:difference\">\n<g stroke=\"#fff\""), "{svg}");
        assert!(svg.contains("fill=\"#fff\"/>\n</g>\n</g>"), "{svg}");
        assert_well_formed(&svg);
    }

    #[test]
    fn image_mask_is_a_one_bit_png() {
        let svg = one("^XA^FO10,20^GFA,2,2,1,FF00^FS^XZ");
        assert!(svg.contains("<image x=\"10\" y=\"20\" width=\"8\" height=\"2\" preserveAspectRatio=\"none\""), "{svg}");
        let uri = svg.split("xlink:href=\"data:image/png;base64,").nth(1).unwrap().split('"').next().unwrap();
        use base64::Engine;
        let png = base64::engine::general_purpose::STANDARD.decode(uri).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(png)).read_info().unwrap();
        let info = reader.info();
        assert_eq!((info.width, info.height, info.color_type, info.bit_depth), (8, 2, png::ColorType::Indexed, png::BitDepth::One));
        assert_eq!(info.trns.as_deref(), Some(&[0u8][..]));
        assert_eq!(&info.palette.as_deref().unwrap()[3..], &[0, 0, 0]);
        let mut rows = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut rows).unwrap();
        assert_eq!(rows, [0xFF, 0x00]);

        // In white, to invert, under ^FR.
        let svg = one("^XA^FO10,20^FR^GFA,2,2,1,FF00^FS^XZ");
        assert!(svg.contains("mix-blend-mode:difference"));
        let one_png = |svg: &str| svg.split("base64,").nth(1).unwrap().split('"').next().unwrap().to_owned();
        assert_ne!(one_png(&svg), uri);
    }

    #[test]
    fn copies_reuse_glyphs_and_images() {
        let pages = render_zpl("^XA^PQ2^FO10,10^A0N,30^FDaaa^FS^FO10,50^GFA,2,2,1,FF00^FS^XZ");
        assert_eq!(pages.len(), 2);
        // Each SVG stands alone, with its own definition of the one glyph used.
        for page in &pages {
            assert_eq!(count(page, "<path id="), 1, "{page}");
            assert_eq!(count(page, "<use "), 3);
        }
        let uri = |s: &str| s.split("base64,").nth(1).unwrap().split('"').next().unwrap().to_owned();
        assert_eq!(uri(&pages[0]), uri(&pages[1]));
    }

    #[test]
    fn glyphs_are_defined_once_per_page() {
        let svg = one("^XA^FO10,10^A0N,30^FDabab^FS^FO10,60^A0N,60^FDba^FS^XZ");
        assert_eq!(count(&svg, "<path id="), 2);
        assert_eq!(count(&svg, "<use "), 6);
        // Spaces have no outline: nothing is drawn or defined for them.
        let svg = one("^XA^FO10,10^A0N,30^FDa a^FS^XZ");
        assert_eq!((count(&svg, "<path id="), count(&svg, "<use ")), (1, 2));
    }

    #[test]
    fn cached_outlines_render_like_fresh_ones() {
        let zpl = "^XA^FO10,10^A0N,30^FDab^FS^FO10,60^ADN^FDab^FS^FO10,90^AD,36,20^FDab^FS^XZ";
        let svg = one(zpl);
        assert_eq!(count(&svg, "<path id="), 6, "{svg}");
        assert_eq!(one(zpl), svg);
        std::thread::spawn(move || assert_eq!(one(zpl), svg)).join().unwrap();
    }

    #[test]
    fn glyphs_are_placed_by_advance_and_char_gap() {
        let face = FontId::Triumvirate.face();
        let upem = face.units_per_em() as f32;
        let adv = face.glyph_hor_advance(ttf_parser::GlyphId(FontId::Triumvirate.glyph('A'))).unwrap() as f32 / upem;
        let xs = |zpl: &str| -> Vec<f32> {
            one(zpl)
                .lines()
                .filter(|l| l.starts_with("<use "))
                .map(|l| l.split("matrix(").nth(1).unwrap().split(' ').nth(4).unwrap().parse().unwrap())
                .collect()
        };
        let plain = xs("^XA^FO50,60^A0N,40^FDAA^FS^XZ");
        assert!((plain[1] - plain[0] - adv * 40.0).abs() < 0.01, "{plain:?}");
        let gapped = xs("^XA^FO50,60^A0N,40^FP,8^FDAA^FS^XZ");
        assert!((gapped[1] - gapped[0] - adv * 40.0 - 8.0).abs() < 0.01, "{gapped:?}");
    }

    #[test]
    fn stroked_text_scales_its_outlines_not_its_stroke() {
        let svg = one("^XA^FO50,60^ADN^FP,3^FDXYX^FS^XZ");
        assert!(svg.contains("<g stroke=\"#000\" stroke-width=\""), "{svg}");
        assert!(svg.contains("stroke-linejoin=\"round\">"), "{svg}");
        // Pre-scaled outlines, placed with a translation only, so the stroke width is dots.
        assert_eq!(count(&svg, "<path id="), 2);
        assert_eq!(count(&svg, "<use xlink:href=\"#g0\" transform=\"translate("), 2);
        assert_well_formed(&svg);
    }

    #[test]
    fn custom_fonts_are_drawn() {
        let mut ins = DrawInstruction::DrawText {
            x: 50,
            y: 60,
            text: "Hi".into(),
            font: zpl_parser::command::FontName::Font0,
            height: 40,
            width: 0,
            orientation: zpl_parser::command::Orientation::Normal,
            justification: zpl_parser::command::Justification::Left,
            anchor: zpl_state_manager::TextAnchor::Top,
            block: None,
            direction: zpl_parser::command::FieldDirection::Horizontal,
            char_gap: 0,
            custom_font: None,
            layout: Default::default(),
        };
        let builtin = SvgRenderer::new(400, 300).render(std::slice::from_ref(&ins));
        if let DrawInstruction::DrawText { custom_font, .. } = &mut ins {
            *custom_font = Some(std::sync::Arc::new(FontId::OcrA.data().to_vec()));
        }
        let custom = SvgRenderer::new(400, 300).render(std::slice::from_ref(&ins));
        assert_eq!(count(&custom, "<path id="), 2);
        // OCR-A's outlines, not font 0's.
        let defs = |s: &str| s.lines().filter(|l| l.starts_with("<path id=")).collect::<Vec<_>>().join("\n");
        assert_ne!(defs(&custom), defs(&builtin));
        let face = FontId::OcrA.face();
        let mut expected = String::new();
        face.outline_glyph(ttf_parser::GlyphId(FontId::OcrA.glyph('H')), &mut Probe(&mut expected));
        assert!(custom.contains(&format!("d=\"{expected}")), "{custom}");
    }

    /// The first moveto of an outline, as the SVG writes it.
    struct Probe<'a>(&'a mut String);

    impl ttf_parser::OutlineBuilder for Probe<'_> {
        fn move_to(&mut self, x: f32, y: f32) {
            if self.0.is_empty() {
                let mut p = write::PathData::default();
                p.cmd(b'M');
                p.point(x, y, 2);
                *self.0 = p.d;
            }
        }
        fn line_to(&mut self, _: f32, _: f32) {}
        fn quad_to(&mut self, _: f32, _: f32, _: f32, _: f32) {}
        fn curve_to(&mut self, _: f32, _: f32, _: f32, _: f32, _: f32, _: f32) {}
        fn close(&mut self) {}
    }

    #[test]
    fn clips_are_groups_over_clip_paths() {
        let svg = one("^XA^FO10,10^A0N,30^TBN,60,30^FDclipped text that is far too long^FS^XZ");
        assert!(svg.contains("<clipPath id=\"c"), "{svg}");
        assert!(svg.contains("<g clip-path=\"url(#"), "{svg}");
        assert_well_formed(&svg);
    }

    #[test]
    fn id_prefix_is_sanitised() {
        assert_eq!(SvgRenderer::new(1, 1).with_id_prefix("1<a\"b").prefix, "_1ab");
        let page = PageSetup::default();
        let ins = [DrawInstruction::DrawText {
            x: 10,
            y: 10,
            text: "a".into(),
            font: zpl_parser::command::FontName::Font0,
            height: 30,
            width: 0,
            orientation: zpl_parser::command::Orientation::Normal,
            justification: zpl_parser::command::Justification::Left,
            anchor: zpl_state_manager::TextAnchor::Top,
            block: None,
            direction: zpl_parser::command::FieldDirection::Horizontal,
            char_gap: 0,
            custom_font: None,
            layout: Default::default(),
        }];
        let svg = SvgRenderer::for_page(&page).with_id_prefix("lbl-7").render(&ins);
        assert!(svg.contains("<path id=\"lbl-7g0\"") && svg.contains("<use xlink:href=\"#lbl-7g0\""), "{svg}");
    }

    #[test]
    fn output_is_deterministic() {
        let zpl = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../test.zpl")).unwrap();
        let first = render_zpl(&zpl);
        assert!(!first.is_empty());
        assert_eq!(render_zpl(&zpl), first);
        for page in &first {
            assert_well_formed(page);
        }
    }
}
