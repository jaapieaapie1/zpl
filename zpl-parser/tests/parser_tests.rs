use zpl_parser::{
    Parser,
    command::{
        BlockJustification, Code128Mode, Command, CompressionType, DiagonalDirection, Encoding,
        FontName, Justification, LineColor, Orientation, QrErrorCorrection, QrModel,
    },
};

#[test]
fn test_start_format() {
    let parser = Parser::new("^XA");
    let result = parser.parse().unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0], Command::StartFormat);
}

#[test]
fn test_end_format() {
    let parser = Parser::new("^XZ");
    let result = parser.parse().unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0], Command::EndFormat);
}

#[test]
fn test_field_separator() {
    let parser = Parser::new("^FS");
    let result = parser.parse().unwrap();
    assert_eq!(result.len(), 1);
    assert_eq!(result[0], Command::FieldSeperator);
}

#[test]
fn test_field_data() {
    let parser = Parser::new("^FDHello World^FS");
    let result = parser.parse().unwrap();
    assert_eq!(result.len(), 2);
    assert_eq!(
        result[0],
        Command::FielData {
            data: "Hello World".to_string()
        }
    );
}

#[test]
fn test_field_origin_minimal() {
    let parser = Parser::new("^FO100,200");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::FieldOrigin {
            x: 100,
            y: 200,
            justification: None
        }
    );
}

#[test]
fn test_field_origin_with_justification() {
    let parser = Parser::new("^FO100,200,1");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::FieldOrigin {
            x: 100,
            y: 200,
            justification: Some(Justification::Right)
        }
    );
}

#[test]
fn test_label_home() {
    let parser = Parser::new("^LH50,100");
    let result = parser.parse().unwrap();
    assert_eq!(result[0], Command::LabelHome { x: 50, y: 100 });
}

#[test]
fn test_label_top() {
    let parser = Parser::new("^LT10");
    let result = parser.parse().unwrap();
    assert_eq!(result[0], Command::LabelTop { offset: 10 });
}

#[test]
fn test_label_top_negative() {
    let parser = Parser::new("^LT-5");
    let result = parser.parse().unwrap();
    assert_eq!(result[0], Command::LabelTop { offset: -5 });
}

#[test]
fn test_print_width() {
    let parser = Parser::new("^PW800");
    let result = parser.parse().unwrap();
    assert_eq!(result[0], Command::PrintWidth { width: 800 });
}

#[test]
fn test_label_length_minimal() {
    let parser = Parser::new("^LL600");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::LabelLength {
            length: 600,
            apply_to_all_media: None
        }
    );
}

#[test]
fn test_label_length_with_flag() {
    let parser = Parser::new("^LL600,Y");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::LabelLength {
            length: 600,
            apply_to_all_media: Some(true)
        }
    );
}

#[test]
fn test_font_minimal() {
    let parser = Parser::new("^A0");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::Font {
            font: FontName::Font0,
            orientation: None,
            height: None,
            width: None
        }
    );
}

#[test]
fn test_font_with_all_params() {
    let parser = Parser::new("^A0N,50,40");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::Font {
            font: FontName::Font0,
            orientation: Some(Orientation::Normal),
            height: Some(50),
            width: Some(40)
        }
    );
}

#[test]
fn test_change_font() {
    let parser = Parser::new("^CFA,30");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::ChangeFont {
            font: FontName::FontA,
            height: Some(30),
            width: None
        }
    );
}

#[test]
fn test_field_typeset() {
    let parser = Parser::new("^FT100,200");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::FieldTypeset {
            x: 100,
            y: 200,
            justification: None
        }
    );
}

#[test]
fn test_field_block() {
    let parser = Parser::new("^FB300,5,0,L,0");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::FieldBlock {
            width: 300,
            max_lines: 5,
            line_spacing: 0,
            justification: BlockJustification::Left,
            hanging_indent: 0
        }
    );
}

#[test]
fn test_graphic_box_minimal() {
    let parser = Parser::new("^GB100,50,5");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::GraphicBox {
            width: 100,
            height: 50,
            thickness: 5,
            line_color: LineColor::Black,
            rounding: 0
        }
    );
}

#[test]
fn test_graphic_box_full() {
    let parser = Parser::new("^GB100,50,5,W,10");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::GraphicBox {
            width: 100,
            height: 50,
            thickness: 5,
            line_color: LineColor::White,
            rounding: 10
        }
    );
}

#[test]
fn test_graphic_field_ascii() {
    let parser = Parser::new("^GFA,100,100,10,48656C6C6F");
    let result = parser.parse().unwrap();

    if let Command::GraphicField {
        compression,
        binary_byte_count,
        graphic_field_count,
        bytes_per_row,
        data,
    } = &result[0]
    {
        assert_eq!(compression, &CompressionType::Ascii);
        assert_eq!(binary_byte_count, &100);
        assert_eq!(graphic_field_count, &100);
        assert_eq!(bytes_per_row, &10);
        assert_eq!(data, &vec![0x48, 0x65, 0x6C, 0x6C, 0x6F]);
    } else {
        panic!("Expected GraphicField command");
    }
}

#[test]
fn test_graphic_field_binary_takes_byte_count() {
    // Binary data is exactly `b` bytes and may contain prefixes, delimiters and whitespace;
    // bytes above 0x7F arrive as one Latin-1 character each.
    let parser = Parser::new("^GFB,6,6,2,^,\n \u{ff}\u{80}^FS^FO1,2");
    let result = parser.parse().unwrap();
    let Command::GraphicField { compression, data, .. } = &result[0] else {
        panic!("Expected GraphicField command, got {:?}", result[0]);
    };
    assert_eq!(compression, &CompressionType::Binary);
    assert_eq!(data, &vec![b'^', b',', b'\n', b' ', 0xFF, 0x80]);
    assert!(matches!(result[1..], [Command::FieldSeperator, Command::FieldOrigin { x: 1, y: 2, .. }]), "{result:?}");
}

#[test]
fn test_graphic_circle_minimal() {
    let parser = Parser::new("^GC50");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::GraphicCircle {
            diameter: 50,
            thickness: 1,
            color: LineColor::Black
        }
    );
}

#[test]
fn test_graphic_circle_full() {
    let parser = Parser::new("^GC100,5,W");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::GraphicCircle {
            diameter: 100,
            thickness: 5,
            color: LineColor::White
        }
    );
}

#[test]
fn test_graphic_diagonal_line_minimal() {
    let parser = Parser::new("^GD100,50,2");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::GraphicDiagonalLine {
            width: 100,
            height: 50,
            thickness: 2,
            color: LineColor::Black,
            direction: DiagonalDirection::RightToLeft
        }
    );
}

#[test]
fn test_graphic_diagonal_line_full() {
    let parser = Parser::new("^GD100,50,2,W,R");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::GraphicDiagonalLine {
            width: 100,
            height: 50,
            thickness: 2,
            color: LineColor::White,
            direction: DiagonalDirection::RightToLeft
        }
    );
}

#[test]
fn test_code128_minimal() {
    let parser = Parser::new("^BCN");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::Code128 {
            orientation: Some(Orientation::Normal),
            height: None,
            print_interpetation_line: true,
            print_above: false,
            check_digit: false,
            mode: Code128Mode::AutoMode
        }
    );
}

#[test]
fn test_code128_full() {
    let parser = Parser::new("^BCR,100,Y,Y,N,A");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::Code128 {
            orientation: Some(Orientation::Rotated90),
            height: Some(100),
            print_interpetation_line: true,
            print_above: true,
            check_digit: false,
            mode: Code128Mode::Auto
        }
    );
}

#[test]
fn test_barcode_field_defaults() {
    let parser = Parser::new("^BY2,3.0,10");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::BarcodeFieldDefaults {
            module_width: 2,
            wide_bar_ratio: 3.0,
            height: 10
        }
    );
}

#[test]
fn test_qr_code_minimal() {
    let parser = Parser::new("^BQN");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::QrCode {
            orientation: Some(Orientation::Normal),
            model: QrModel::Model2,
            magnification: 2,
            error_correction: QrErrorCorrection::HighReliability,
            mask: Some(7)
        }
    );
}

#[test]
fn test_qr_code_full() {
    let parser = Parser::new("^BQR,1,5,H,3");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::QrCode {
            orientation: Some(Orientation::Rotated90),
            model: QrModel::Model1,
            magnification: 5,
            error_correction: QrErrorCorrection::UltraHighReliability,
            mask: Some(3)
        }
    );
}

#[test]
fn test_code39_minimal() {
    let parser = Parser::new("^B3,N");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::Code39 {
            orientation: Orientation::Normal,
            height: None,
            print_interpetation_line: true,
            print_above: false,
            check_digit: false
        }
    );
}

#[test]
fn test_code39_full() {
    let parser = Parser::new("^B3R,Y,100,N,Y");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::Code39 {
            orientation: Orientation::Rotated90,
            height: Some(100),
            print_interpetation_line: false,
            print_above: true,
            check_digit: true
        }
    );
}

#[test]
fn test_character_encoding_default() {
    let parser = Parser::new("^CI");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::CharacterEncoding {
            encoding: Encoding::Usa1
        }
    );
}

#[test]
fn test_character_encoding_utf8() {
    let parser = Parser::new("^CI28");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::CharacterEncoding {
            encoding: Encoding::Utf8
        }
    );
}

#[test]
fn test_print_quantity_minimal() {
    let parser = Parser::new("^PQ10");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::PrintQuantity {
            total: 10,
            pause_count: None,
            replicate_count: None,
            override_pause: false
        }
    );
}

#[test]
fn test_print_quantity_full() {
    let parser = Parser::new("^PQ50,10,2,Y");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::PrintQuantity {
            total: 50,
            pause_count: Some(10),
            replicate_count: Some(2),
            override_pause: true
        }
    );
}

#[test]
fn test_media_darkness() {
    let parser = Parser::new("^MD-5");
    let result = parser.parse().unwrap();
    assert_eq!(result[0], Command::MediaDarkness { value: -5 });
}

#[test]
fn test_comment() {
    let parser = Parser::new("^FXThis is a comment^FS");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::Comment {
            text: "This is a comment".to_string()
        }
    );
}

#[test]
fn test_comment_empty() {
    let parser = Parser::new("^FX^FS");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::Comment {
            text: String::new()
        }
    );
}

#[test]
fn test_complete_label() {
    let zpl = r#"^XA^FO50,50^A0N,30,30^FDHello World^FS^FO50,100^BCN,100,Y,N,N^FD123456^FS^XZ"#;
    let parser = Parser::new(zpl);
    let result = parser.parse().unwrap();

    assert_eq!(result[0], Command::StartFormat);
    assert!(matches!(result[1], Command::FieldOrigin { .. }));
    assert!(matches!(result[2], Command::Font { .. }));
    assert!(matches!(result[3], Command::FielData { .. }));
    assert_eq!(result[4], Command::FieldSeperator);
    assert!(matches!(result[5], Command::FieldOrigin { .. }));
    assert!(matches!(result[6], Command::Code128 { .. }));
    assert!(matches!(result[7], Command::FielData { .. }));
    assert_eq!(result[8], Command::FieldSeperator);
    assert_eq!(result[9], Command::EndFormat);
}

#[test]
fn test_orientation_values() {
    let parser = Parser::new("^A0N^A0R^A0I^A0B");
    let result = parser.parse().unwrap();

    assert_eq!(
        result[0],
        Command::Font {
            font: FontName::Font0,
            orientation: Some(Orientation::Normal),
            height: None,
            width: None
        }
    );

    assert_eq!(
        result[1],
        Command::Font {
            font: FontName::Font0,
            orientation: Some(Orientation::Rotated90),
            height: None,
            width: None
        }
    );

    assert_eq!(
        result[2],
        Command::Font {
            font: FontName::Font0,
            orientation: Some(Orientation::Rotated180),
            height: None,
            width: None
        }
    );

    assert_eq!(
        result[3],
        Command::Font {
            font: FontName::Font0,
            orientation: Some(Orientation::Rotated270),
            height: None,
            width: None
        }
    );
}

#[test]
fn test_justification_values() {
    let parser = Parser::new("^FO0,0,0^FO0,0,1^FO0,0,2");
    let result = parser.parse().unwrap();

    assert_eq!(
        result[0],
        Command::FieldOrigin {
            x: 0,
            y: 0,
            justification: Some(Justification::Left)
        }
    );

    assert_eq!(
        result[1],
        Command::FieldOrigin {
            x: 0,
            y: 0,
            justification: Some(Justification::Right)
        }
    );

    assert_eq!(
        result[2],
        Command::FieldOrigin {
            x: 0,
            y: 0,
            justification: Some(Justification::Auto)
        }
    );
}

#[test]
fn test_block_justification_values() {
    let parser = Parser::new("^FB100,1,0,L^FB100,1,0,C^FB100,1,0,R^FB100,1,0,J");
    let result = parser.parse().unwrap();

    if let Command::FieldBlock { justification, .. } = result[0] {
        assert_eq!(justification, BlockJustification::Left);
    }

    if let Command::FieldBlock { justification, .. } = result[1] {
        assert_eq!(justification, BlockJustification::Center);
    }

    if let Command::FieldBlock { justification, .. } = result[2] {
        assert_eq!(justification, BlockJustification::Right);
    }

    if let Command::FieldBlock { justification, .. } = result[3] {
        assert_eq!(justification, BlockJustification::Justified);
    }
}

#[test]
fn test_line_color_values() {
    let parser = Parser::new("^GB100,50,1,B^GB100,50,1,W");
    let result = parser.parse().unwrap();

    if let Command::GraphicBox { line_color, .. } = result[0] {
        assert_eq!(line_color, LineColor::Black);
    }

    if let Command::GraphicBox { line_color, .. } = result[1] {
        assert_eq!(line_color, LineColor::White);
    }
}

#[test]
fn test_compression_types() {
    let parser = Parser::new("^GFA,10,10,1,FF^GFB,2,2,1,FF^GFC,10,10,1,FF");
    let result = parser.parse().unwrap();

    if let Command::GraphicField { compression, .. } = result[0] {
        assert_eq!(compression, CompressionType::Ascii);
    }

    if let Command::GraphicField { compression, .. } = result[1] {
        assert_eq!(compression, CompressionType::Binary);
    }

    if let Command::GraphicField { compression, .. } = result[2] {
        assert_eq!(compression, CompressionType::CompressedBinary);
    }
}

#[test]
fn test_font_names() {
    let fonts = vec![
        ("^A0", FontName::Font0),
        ("^AA", FontName::FontA),
        ("^AB", FontName::FontB),
        ("^AZ", FontName::Custom('Z')),
    ];

    for (zpl, expected_font) in fonts {
        let parser = Parser::new(zpl);
        let result = parser.parse().unwrap();

        if let Command::Font { font, .. } = result[0] {
            assert_eq!(font, expected_font);
        } else {
            panic!("Expected Font command");
        }
    }
}

#[test]
fn test_encoding_values() {
    let encodings = vec![
        ("^CI0", Encoding::Usa1),
        ("^CI1", Encoding::Usa2),
        ("^CI13", Encoding::Zebra),
        ("^CI28", Encoding::Utf8),
    ];

    for (zpl, expected_encoding) in encodings {
        let parser = Parser::new(zpl);
        let result = parser.parse().unwrap();

        if let Command::CharacterEncoding { encoding } = result[0] {
            assert_eq!(encoding, expected_encoding);
        } else {
            panic!("Expected CharacterEncoding command");
        }
    }
}

#[test]
fn test_qr_error_correction_values() {
    let parser = Parser::new("^BQN,2,1,H^BQN,2,1,Q^BQN,2,1,M^BQN,2,1,L");
    let result = parser.parse().unwrap();

    if let Command::QrCode {
        error_correction, ..
    } = result[0]
    {
        assert_eq!(error_correction, QrErrorCorrection::UltraHighReliability);
    }

    if let Command::QrCode {
        error_correction, ..
    } = result[1]
    {
        assert_eq!(error_correction, QrErrorCorrection::HighReliability);
    }

    if let Command::QrCode {
        error_correction, ..
    } = result[2]
    {
        assert_eq!(error_correction, QrErrorCorrection::Standard);
    }

    if let Command::QrCode {
        error_correction, ..
    } = result[3]
    {
        assert_eq!(error_correction, QrErrorCorrection::HighDensity);
    }
}

#[test]
fn test_diagonal_direction_values() {
    // docs/commands/zpl/GD.md: R (or /) is the right-leaning diagonal, L (or \) the left-leaning one.
    let parser = Parser::new(r"^GD100,50,2,B,R^GD100,50,2,B,L^GD100,50,2,B,/^GD100,50,2,B,\");
    let result = parser.parse().unwrap();
    let direction = |i: usize| match result[i] {
        Command::GraphicDiagonalLine { direction, .. } => direction,
        ref other => panic!("{other:?}"),
    };
    assert_eq!(direction(0), DiagonalDirection::RightToLeft);
    assert_eq!(direction(1), DiagonalDirection::LeftToRight);
    assert_eq!(direction(2), DiagonalDirection::RightToLeft);
    assert_eq!(direction(3), DiagonalDirection::LeftToRight);
}

#[test]
fn test_empty_parameters_use_defaults() {
    let parser = Parser::new("^FO0,0");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::FieldOrigin {
            x: 0,
            y: 0,
            justification: None
        }
    );
}

#[test]
fn test_mixed_empty_parameters() {
    let parser = Parser::new("^A0,,50");
    let result = parser.parse().unwrap();
    assert_eq!(
        result[0],
        Command::Font {
            font: FontName::Font0,
            orientation: None,
            height: None,
            width: Some(50)
        }
    );
}

#[test]
fn test_field_data_ends_at_next_command() {
    let result = Parser::new("^FDabc^FO1,2^FS").parse().unwrap();
    assert_eq!(result[0], Command::FielData { data: "abc".into() });
    assert!(matches!(result[1], Command::FieldOrigin { x: 1, y: 2, .. }));
}

#[test]
fn test_field_variable_is_field_data() {
    let result = Parser::new("^FVhello world^FS").parse().unwrap();
    assert_eq!(result[0], Command::FielData { data: "hello world".into() });
}

#[test]
fn test_field_hex_indicator() {
    let result = Parser::new("^FH\\^FD^FH^FD").parse().unwrap();
    assert_eq!(result[0], Command::FieldHexIndicator { indicator: '\\' });
    assert_eq!(result[2], Command::FieldHexIndicator { indicator: '_' });
}

#[test]
fn test_graphic_field_data_spans_lines() {
    let result = Parser::new("^GFA,4,4,2,\nFFFF\n0000\n^FS").parse().unwrap();
    let Command::GraphicField { data, .. } = &result[0] else { panic!() };
    assert_eq!(data, &[0xFF, 0xFF, 0x00, 0x00]);
}

#[test]
fn test_download_graphic() {
    let result = Parser::new("~DGR:LOGO.GRF,4,2,\nFFFF\n00FF\n^XA").parse().unwrap();
    assert_eq!(
        result[0],
        Command::DownloadGraphic { name: "R:LOGO.GRF".into(), bytes_per_row: 2, data: vec![0xFF, 0xFF, 0x00, 0xFF] }
    );
}

#[test]
fn test_linear_barcodes() {
    use zpl_parser::command::LinearKind;
    let result = Parser::new("^BEN,100,Y,N^B2R,50,N,N,Y^BKN,N,40,Y,N,B,D^BUN,80,Y,N,N").parse().unwrap();
    assert_eq!(
        result[0],
        Command::LinearBarcode {
            kind: LinearKind::Ean13,
            orientation: Some(Orientation::Normal),
            height: Some(100),
            print_interpretation_line: true,
            print_above: false
        }
    );
    assert!(matches!(
        result[1],
        Command::LinearBarcode { kind: LinearKind::Interleaved2of5 { check_digit: true }, height: Some(50), .. }
    ));
    assert!(matches!(
        result[2],
        Command::LinearBarcode { kind: LinearKind::Codabar { start: 'B', stop: 'D', check_digit: false }, height: Some(40), .. }
    ));
    assert!(matches!(result[3], Command::LinearBarcode { kind: LinearKind::UpcA { print_check_digit: false }, .. }));
}

#[test]
fn test_matrix_barcodes() {
    let result = Parser::new("^BXN,6,200,,,6,_^B7N,4,5,3^BON,4,N,0").parse().unwrap();
    assert_eq!(
        result[0],
        Command::DataMatrix {
            orientation: Some(Orientation::Normal),
            module_height: Some(6),
            columns: 0,
            rows: 0,
            escape: Some('_'),
            rectangular: false
        }
    );
    assert_eq!(
        result[1],
        Command::Pdf417 {
            orientation: Some(Orientation::Normal),
            row_height: Some(4),
            security: Some(5),
            columns: 3,
            rows: 0,
            truncated: false
        }
    );
    assert_eq!(result[2], Command::Aztec { orientation: Some(Orientation::Normal), magnification: Some(4), ecc: 0 });
}

#[test]
fn test_label_and_field_settings() {
    let result = Parser::new("^LRY^POI^PMY^LS-20^FWR,1^FPV,3^TBN,200,100^FN3^GE100,50,2,B^GSN,20,20").parse().unwrap();
    assert_eq!(result[0], Command::LabelReverse { enabled: true });
    assert_eq!(result[1], Command::PrintOrientation { inverted: true });
    assert_eq!(result[2], Command::PrintMirror { enabled: true });
    assert_eq!(result[3], Command::LabelShift { shift: -20 });
    assert_eq!(
        result[4],
        Command::FieldOrientation { orientation: Orientation::Rotated90, justification: Some(Justification::Right) }
    );
    assert_eq!(
        result[5],
        Command::FieldParameter { direction: zpl_parser::command::FieldDirection::Vertical, char_gap: 3 }
    );
    assert_eq!(result[6], Command::TextBlock { orientation: Some(Orientation::Normal), width: 200, height: 100 });
    assert_eq!(result[7], Command::FieldNumber { number: 3 });
    assert_eq!(result[8], Command::GraphicEllipse { width: 100, height: 50, thickness: 2, color: LineColor::Black });
    assert!(matches!(result[9], Command::GraphicSymbol { height: Some(20), .. }));
}

#[test]
fn test_advanced_text() {
    use zpl_parser::command::TextLayout;
    let result = Parser::new("^PA0,1,1,0^PA").parse().unwrap();
    assert_eq!(
        result[0],
        Command::AdvancedText { layout: TextLayout { default_glyph: false, bidi: true, shaping: true, opentype: false } }
    );
    assert_eq!(result[1], Command::AdvancedText { layout: TextLayout::default() });
}

#[test]
fn test_serialization() {
    let result = Parser::new("^SNA007,-2,Y^SN^SFAAdd%d,1%1^SFnnA^SNx,y^SFQX").parse().unwrap();
    assert_eq!(result[0], Command::SerializationData { start: "A007".into(), increment: -2, leading_zeros: true });
    assert_eq!(result[1], Command::SerializationData { start: "1".into(), increment: 1, leading_zeros: false });
    assert_eq!(result[2], Command::SerializationField { mask: "AADD%D".into(), increment: "1%1".into() });
    assert_eq!(result[3], Command::SerializationField { mask: "NNA".into(), increment: "1".into() });
    // A bad increment or mask skips the command.
    assert!(matches!(result[4], Command::Unknown { .. }));
    assert!(matches!(result[5], Command::Unknown { .. }));
}

#[test]
fn test_units_follow_printer_resolution() {
    let origin = |zpl: &str, dpmm| match Parser::with_dpmm(zpl, dpmm).parse().unwrap()[1] {
        Command::FieldOrigin { x, y, .. } => (x, y),
        ref other => panic!("{other:?}"),
    };
    // Inches are the nominal 152, 203, 300 and 600 dpi, not 25.4 mm (docs/commands/zpl/MU.md).
    for (dpmm, mm, inch, half_inch) in [(6, (60, 15), 152, 76), (8, (80, 20), 203, 102), (12, (120, 30), 300, 150), (24, (240, 60), 600, 300)] {
        assert_eq!(origin("^MUM^FO10,2.5", dpmm), mm, "{dpmm}");
        assert_eq!(origin("^MUI^FO1,0.5", dpmm), (inch, half_inch), "{dpmm}");
        assert_eq!(origin("^MUD^FO10,20", dpmm), (10, 20), "{dpmm}");
    }
    // MU.md's own example on an 8 dots/mm (203 dpi) printer: ^MUi^FO.493,.493^GB5.044,.631,.631
    // is ^FO100,100^GB1024,128,128.
    let result = Parser::new("^MUi^FO.493,.493^GB5.044,.631,.631").parse().unwrap();
    assert!(matches!(result[1], Command::FieldOrigin { x: 100, y: 100, .. }), "{:?}", result[1]);
    assert!(matches!(result[2], Command::GraphicBox { width: 1024, height: 128, thickness: 128, .. }), "{:?}", result[2]);
    // ^BY's module width is a length too.
    let module = |zpl: &str| match Parser::new(zpl).parse().unwrap()[1] {
        Command::BarcodeFieldDefaults { module_width, .. } => module_width,
        ref other => panic!("{other:?}"),
    };
    assert_eq!(module("^MUM^BY0.25"), 2);
    assert_eq!(module("^MUD^BY3"), 3);
    // Parser::new is 8 dots/mm.
    assert_eq!(origin("^MUM^FO10,1", 8), match Parser::new("^MUM^FO10,1").parse().unwrap()[1] {
        Command::FieldOrigin { x, y, .. } => (x, y),
        _ => unreachable!(),
    });
}

#[test]
fn test_format_conversion_and_half_density() {
    let result = Parser::new("^MUd,200,600^MUd,150^MUd,200,400^JMB^JMA^JM").parse().unwrap();
    assert_eq!(result[0], Command::FormatConversion { base: 200, desired: 600 });
    // Without both values (or with unsupported ones) only the units change.
    assert_eq!(result[1], Command::Comment { text: String::new() });
    assert_eq!(result[2], Command::Comment { text: String::new() });
    assert_eq!(result[3], Command::DotsPerMm { half: true });
    assert_eq!(result[4], Command::DotsPerMm { half: false });
    assert_eq!(result[5], Command::DotsPerMm { half: false });

    // Millimetres stay millimetres when the format is scaled: ^JMB halves the dots per mm
    // of the format, ^MUd,200,600 thirds them. Dots are left to the page scale.
    let origin = |zpl: &str| match Parser::with_dpmm(zpl, 12).parse().unwrap().last() {
        Some(Command::FieldOrigin { x, .. }) => *x,
        other => panic!("{other:?}"),
    };
    assert_eq!(origin("^JMB^MUM^FO10,0"), 60);
    assert_eq!(origin("^MUM,200,600^FO12,0"), 48);
    assert_eq!(origin("^MUD,200,600^FO12,0"), 12);
}

#[test]
fn test_font_comma_after_letter_leaves_orientation_empty() {
    // ^AF,N,13,26: orientation empty, "N" in the height slot (not a size, so not given),
    // width 13; the extra parameter is ignored.
    let result = Parser::new("^AF,N,13,26^AF,N,40,40").parse().unwrap();
    assert_eq!(
        result,
        vec![
            Command::Font { font: FontName::FontF, orientation: None, height: None, width: Some(13) },
            Command::Font { font: FontName::FontF, orientation: None, height: None, width: Some(40) },
        ]
    );
}

#[test]
fn test_field_origin_ignores_minus_sign() {
    let result = Parser::new("^FO156,-1257^FT-30,20").parse().unwrap();
    assert_eq!(result[0], Command::FieldOrigin { x: 156, y: 1257, justification: None });
    assert_eq!(result[1], Command::FieldTypeset { x: 30, y: 20, justification: None });
}

fn graphic_data(zpl: &str) -> (u32, Vec<u8>) {
    Parser::new(zpl)
        .parse()
        .unwrap()
        .into_iter()
        .find_map(|c| match c {
            Command::GraphicField { bytes_per_row, data, .. } | Command::DownloadGraphic { bytes_per_row, data, .. } => {
                Some((bytes_per_row, data))
            }
            _ => None,
        })
        .expect("graphic")
}

#[test]
fn ascii_graphic_row_commands_stop_at_the_declared_size() {
    // Each comma used to add a row of 4294967295 bytes.
    let (bytes_per_row, data) = graphic_data("^XA^GFA,1,1,4294967295,,,^FS^XZ");
    assert_eq!(bytes_per_row, 99_999);
    assert_eq!(data, [0]);
    // Data past the declared count is dropped.
    assert_eq!(graphic_data("^XA^GFA,2,2,1,FF:::^FS^XZ").1, [0xFF, 0xFF]);
    assert_eq!(graphic_data("~DGR:A.GRF,2,1,FF:::").1, [0xFF, 0xFF]);
    // No declared count: no more rows than reach the page.
    let rows = graphic_data(&format!("^XA^GFA,0,0,1,FF{}^FS^XZ", ":".repeat(40_000))).1.len();
    assert_eq!(rows, 32_768);
}

fn z64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(bytes).unwrap();
    base64::engine::general_purpose::STANDARD.encode(encoder.finish().unwrap())
}

#[test]
fn z64_graphic_inflates_no_further_than_the_declared_size() {
    // 4 MB of zeros deflates to a few kilobytes.
    let bomb = z64(&vec![0u8; 4 << 20]);
    assert!(bomb.len() < 8 << 10);
    assert_eq!(graphic_data(&format!("^XA^GFA,100,100,10,:Z64:{bomb}:0000^FS^XZ")).1.len(), 100);
    assert_eq!(graphic_data(&format!("~DGR:A.GRF,100,10,:Z64:{bomb}:0000")).1.len(), 100);
    // ~DY (and an undeclared size): at most a page of rows.
    let (_, data) = graphic_data(&format!("~DYR:A,A,G,0,1,:Z64:{bomb}:0000"));
    assert_eq!(data.len(), 32_768);
    // Within the declared size the data is unchanged.
    let small = z64(&[0xAB; 300]);
    assert_eq!(graphic_data(&format!("^XA^GFA,300,300,10,:Z64:{small}:0000^FS^XZ")).1, vec![0xAB; 300]);
}

#[test]
fn download_object_binary_keeps_bytes() {
    // ~DY format B: one byte per character (Latin-1 input), carets and tildes included.
    let zpl = "~DYR:LOGO,B,G,4,1,\u{80}^~\u{ff}^XA^XZ";
    let (bytes_per_row, data) = graphic_data(zpl);
    assert_eq!(bytes_per_row, 1);
    assert_eq!(data, [0x80, b'^', b'~', 0xFF]);
    let fonts: Vec<Vec<u8>> = Parser::new("~DYE:F.TTF,B,T,3,,\u{e9}~\u{1}^XA^XZ")
        .parse()
        .unwrap()
        .into_iter()
        .filter_map(|c| match c {
            Command::DownloadFont { data, .. } => Some(data),
            _ => None,
        })
        .collect();
    assert_eq!(fonts, [vec![0xE9, b'~', 1]]);
}

fn too_large(result: Result<Vec<Command>, zpl_parser::error::ParseError>) -> usize {
    match result {
        Err(zpl_parser::error::ParseError::DecodedDataTooLarge { limit, .. }) => limit,
        other => panic!("expected DecodedDataTooLarge, got {:?}", other.map(|c| c.len())),
    }
}

#[test]
fn graphics_share_one_decode_budget() {
    // Each ^GF stays within its own page-sized cap (4000 x 32768), but together they used
    // to decode to gigabytes: 16 of these took 2.1 GB from 525 KB of input.
    let bomb = format!("^GFA,131072000,131072000,4000,{}^FS", ",".repeat(100));
    let zpl = format!("^XA{}^XZ", bomb.repeat(4));
    assert_eq!(too_large(Parser::new(&zpl).max_decoded_bytes(1 << 20).parse()), 1 << 20);
    // Within the budget nothing changes: exactly the budget is allowed.
    let one = Parser::new(&format!("^XA{bomb}^XZ")).max_decoded_bytes(400_000).parse().unwrap();
    assert!(matches!(&one[1], Command::GraphicField { data, .. } if data.len() == 400_000 && data.iter().all(|&b| b == 0)));
    // The default budget stops a single page-sized graphic too.
    let page = format!("^XA^GFA,131072000,131072000,4000,{}^FS^XZ", ",".repeat(32_768));
    assert_eq!(too_large(Parser::new(&page).parse()), zpl_parser::DEFAULT_MAX_DECODED_BYTES);
}

#[test]
fn decode_budget_carries_across_inputs() {
    // Several documents parsed one after the other share one budget: each starts with what
    // the ones before it decoded.
    let doc = format!("^XA^GFA,131072000,131072000,4000,{}^FS^XZ", ",".repeat(100));
    let mut parser = Parser::new(&doc).max_decoded_bytes(1_000_000);
    while parser.parse_next().unwrap().is_some() {}
    let used = parser.decoded_bytes();
    assert_eq!(used, 400_000);
    let mut parser = Parser::new(&doc).max_decoded_bytes(1_000_000).decoded_bytes_used(used);
    while parser.parse_next().unwrap().is_some() {}
    let used = parser.decoded_bytes();
    assert_eq!(used, 800_000);
    let third = Parser::new(&doc).max_decoded_bytes(1_000_000).decoded_bytes_used(used).parse();
    assert_eq!(too_large(third), 1_000_000);
    // Already past the budget (or at it): any decoded data is refused, plain text is not.
    let over = Parser::new(&doc).decoded_bytes_used(usize::MAX).parse();
    assert_eq!(too_large(over), zpl_parser::DEFAULT_MAX_DECODED_BYTES);
    assert!(Parser::new("^XA^FDhi^FS^XZ").decoded_bytes_used(usize::MAX).parse().is_ok());
    // By default nothing is used yet.
    assert_eq!(Parser::new(&doc).decoded_bytes(), 0);
}

#[test]
fn z64_graphics_and_fonts_share_the_decode_budget() {
    let bomb = z64(&vec![0u8; 300_000]);
    for zpl in [
        format!("^XA^GFA,0,0,4000,:Z64:{bomb}:0000^FS^GFA,0,0,4000,:Z64:{bomb}:0000^FS^XZ"),
        format!("~DGR:A.GRF,0,4000,:Z64:{bomb}:0000~DGR:B.GRF,0,4000,:Z64:{bomb}:0000"),
        format!("~DYR:A,B,G,0,4000,:Z64:{bomb}:0000~DYR:B,B,G,0,4000,:Z64:{bomb}:0000"),
        format!("~DYR:A,B,T,0,,:Z64:{bomb}:0000~DYR:B,A,T,0,,:Z64:{bomb}:0000"),
        format!("~DUR:A.FNT,1,{}~DUR:B.FNT,1,{}", "00".repeat(300_000), "00".repeat(300_000)),
    ] {
        assert_eq!(too_large(Parser::new(&zpl).max_decoded_bytes(500_000).parse()), 500_000, "{}", &zpl[..20]);
        assert!(Parser::new(&zpl).max_decoded_bytes(600_000).parse().is_ok(), "{}", &zpl[..20]);
    }
}

#[test]
fn download_object_z64_uses_a_plausible_declared_size() {
    let bomb = z64(&vec![0u8; 100_000]);
    // Far above the encoded length: the declared size is the decoded one.
    assert_eq!(graphic_data(&format!("~DYR:A,B,G,5000,10,:Z64:{bomb}:0000")).1.len(), 5000);
    // Close to the encoded length it may count encoded bytes: only the page bounds it.
    let t = bomb.len() + 12;
    assert_eq!(graphic_data(&format!("~DYR:A,B,G,{t},10,:Z64:{bomb}:0000")).1.len(), 100_000);
}

#[test]
fn download_object_binary_starting_with_a_colon_stays_binary() {
    assert_eq!(graphic_data("~DYR:A,B,G,2,1,:\u{ff}^XA^XZ").1, [b':', 0xFF]);
    assert_eq!(graphic_data("~DYR:A,B,G,3,1, :\u{ff}^XA^XZ").1, [b' ', b':', 0xFF]);
    let fonts: Vec<Vec<u8>> = Parser::new("~DYE:F.TTF,B,T,3,,:\u{ff}A^XA~DYE:G.TTF,B,T,2,, :^XZ")
        .parse()
        .unwrap()
        .into_iter()
        .filter_map(|c| match c {
            Command::DownloadFont { data, .. } => Some(data),
            _ => None,
        })
        .collect();
    assert_eq!(fonts, [vec![b':', 0xFF, b'A'], vec![b' ', b':']]);
    // Z64 still decodes when the data starts with the marker.
    let small = z64(&[0xAB; 30]);
    assert_eq!(graphic_data(&format!("~DYR:A,B,G,30,1,:Z64:{small}:0000^XA^XZ")).1, vec![0xAB; 30]);
}
