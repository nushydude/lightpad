use std::fs;
use std::path::Path;

use super::super::codec::{detect_eol, is_altered_on_load, is_single_byte_text, opened_format};
use super::super::io::parent_dir;
use super::super::{
    Encoding, Eol, FileFormat, LARGE_FILE_BYTES, OpenEncodingHint, Opened, TextStats,
    count_text_stats, count_unrepresentable_chars, open, open_with_encoding,
    open_with_preferred_encoding, probe_open_failure, save,
};
use super::{encode_utf16, paged};

#[test]
fn encoding_and_newlines_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    fs::write(&path, [0xff, 0xfe, b'a', 0, 13, 0, 10, 0, b'b', 0]).unwrap();
    let Opened::Text {
        text,
        format,
        stamp,
    } = open(&path).unwrap()
    else {
        panic!()
    };
    assert_eq!(text, "a\nb");
    assert_eq!(format.label(), "UTF-16 LE");
    assert_eq!(format.eol_label(), "CRLF");
    save(&path, &text, format, Some(&stamp)).unwrap();
    assert_eq!(
        fs::read(path).unwrap(),
        [0xff, 0xfe, b'a', 0, 13, 0, 10, 0, b'b', 0]
    );
}

#[test]
fn bl078_only_characters_richedit_changes_are_detected() {
    let altered = |c: u32| matches!(c, 0x07 | 0x2028 | 0x2029 | 0xfdd0..=0xfdef | 0xfff9..=0xffff);
    for c in (0..0x1_1000).filter_map(char::from_u32) {
        assert_eq!(
            is_altered_on_load(&format!("a{c}b")),
            altered(c as u32),
            "{:x}",
            c as u32
        );
    }
}

#[test]
fn bl060_mixed_line_endings_are_detected_and_the_most_common_wins() {
    for (text, expected) in [
        ("", (Eol::Lf, false)),
        ("a", (Eol::Lf, false)),
        ("a\nb\n", (Eol::Lf, false)),
        ("a\r\nb\r\n", (Eol::CrLf, false)),
        ("a\rb\r", (Eol::Cr, false)),
        ("a\nb\r\nc\r\n", (Eol::CrLf, true)),
        ("a\r\nb\nc\n", (Eol::Lf, true)),
        ("a\r\nb\nc", (Eol::CrLf, true)),
        ("a\nb\r\nc\r", (Eol::Lf, true)),
        ("a\n\r", (Eol::Lf, true)),
        ("a\r\r\nb\r\n", (Eol::CrLf, true)),
    ] {
        assert_eq!(detect_eol(text), expected, "{text:?}");
    }
    let format = opened_format("a\nb\r\nc\r\n", Encoding::Utf8, 0);
    assert_eq!(format.eol_label(), "CRLF (mixed)");
    assert_eq!(format.saved().eol_label(), "CRLF");
    assert_eq!(format.with_eol(Eol::Lf).eol_label(), "LF");
}

#[test]
fn bl060_utf16_without_a_bom_is_saved_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    let bytes = [b'a', 0, 13, 0, 10, 0, b'b', 0];
    fs::write(&path, bytes).unwrap();
    let open = || {
        let Opened::Text { text, format, .. } =
            open_with_preferred_encoding(&path, Some(Encoding::Utf16Le), || false, |_, _| {})
                .unwrap()
        else {
            panic!()
        };
        (text, format)
    };
    let (text, format) = open();
    save(&path, &text, format, None).unwrap();
    assert_eq!(fs::read(&path).unwrap(), bytes);
    save(&path, &text, format.with_encoding(Encoding::Utf16Be), None).unwrap();
    assert_eq!(fs::read(&path).unwrap(), [0, b'a', 0, 13, 0, 10, 0, b'b']);
    // A format kept through UTF-8 is an ordinary UTF-16 file again.
    let format = format.with_encoding(Encoding::Utf8).saved();
    save(&path, "a", format.with_encoding(Encoding::Utf16Le), None).unwrap();
    assert_eq!(fs::read(&path).unwrap(), [0xff, 0xfe, b'a', 0]);
    assert!(!open().1.no_bom);
}

#[test]
fn bl060_format_from_an_older_session_still_loads() {
    let format: FileFormat =
        serde_json::from_str(r#"{"encoding":"utf16le","eol":"crlf"}"#).unwrap();
    assert_eq!(format, FileFormat::new(Encoding::Utf16Le, Eol::CrLf));
}

#[test]
fn rejects_binary_and_invalid_utf8() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x");
    for bytes in [&b"a\0b"[..], &b"\xff"[..]] {
        fs::write(&path, bytes).unwrap();
        assert!(open(&path).is_err());
    }
}

#[test]
fn windows1252_encoding_eol_and_unrepresentable_counts() {
    assert_eq!(Encoding::ALL.len(), 6);
    assert_eq!(Eol::ALL.len(), 3);
    let fmt = FileFormat::new(Encoding::Windows1252, Eol::CrLf);
    assert_eq!(fmt.encoding(), Encoding::Windows1252);
    assert_eq!(fmt.eol(), Eol::CrLf);
    assert_eq!(fmt.label(), "Windows-1252");
    assert_eq!(fmt.eol_label(), "CRLF");
    assert_eq!(fmt.with_encoding(Encoding::Latin1).label(), "ISO-8859-1");
    assert_eq!(fmt.with_eol(Eol::Lf).eol_label(), "LF");

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("win1252.txt");
    // Test full CP1252 special range plus undefined 0x81,0x8D,0x8F,0x90,0x9D.
    let raw = vec![
        0x80, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x8b, 0x8c, 0x8e, 0x91, 0x92,
        0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0x9b, 0x9c, 0x9e, 0x9f, b'\r', b'\n', 0xa3,
        0xff,
    ];
    fs::write(&path, &raw).unwrap();
    let Opened::Text {
        text,
        format,
        stamp,
    } = open_with_encoding(&path, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Windows1252);
    assert_eq!(format.eol(), Eol::CrLf);
    assert_eq!(text, "€‚ƒ„…†‡ˆ‰Š‹ŒŽ‘’“”•–—˜™š›œžŸ\n£ÿ");
    assert_eq!(count_unrepresentable_chars(&text, Encoding::Windows1252), 0);
    // In ISO-8859-1, €..Ÿ (27 chars) are unrepresentable; £ and ÿ are representable.
    assert_eq!(count_unrepresentable_chars(&text, Encoding::Latin1), 27);
    assert_eq!(count_unrepresentable_chars("€😀", Encoding::Windows1252), 1);
    assert_eq!(count_unrepresentable_chars("€😀", Encoding::Utf8), 0);

    // Save back and verify exact byte round-trip.
    save(&path, &text, format, Some(&stamp)).unwrap();
    assert_eq!(fs::read(&path).unwrap(), raw);

    // Undefined 0x81, 0x8D, 0x8F, 0x90, 0x9D consistently decode to U+FFFD and count as unrepresentable.
    let undef_path = dir.path().join("undef.txt");
    fs::write(&undef_path, [0x81, 0x8d, 0x8f, 0x90, 0x9d]).unwrap();
    let Opened::Text { text: undef, .. } = open_with_encoding(
        &undef_path,
        Some(Encoding::Windows1252),
        || false,
        |_, _| {},
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(undef, "\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}\u{FFFD}");
    assert_eq!(
        count_unrepresentable_chars(&undef, Encoding::Windows1252),
        5
    );

    // Large-file declaration sniffing distinguishes Windows-1252 / CP1252 from ISO-8859-1.
    let big_cp = dir.path().join("big_cp1252.html");
    let mut big_bytes = b"<meta charset=windows-1252>\x80".to_vec();
    big_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&big_cp, big_bytes).unwrap();
    let Opened::Large(mut big_f) = open(&big_cp).unwrap() else {
        panic!()
    };
    assert_eq!(big_f.format().encoding(), Encoding::Windows1252);
    assert!(big_f.page(0).unwrap().text.contains('€'));

    let big_cp2 = dir.path().join("big_cp1252_xml.xml");
    let mut big_bytes2 = b"<?xml version='1.0' encoding='cp1252'?>\x80".to_vec();
    big_bytes2.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&big_cp2, big_bytes2).unwrap();
    let Opened::Large(big_f2) = open(&big_cp2).unwrap() else {
        panic!()
    };
    assert_eq!(big_f2.format().encoding(), Encoding::Windows1252);
}

#[test]
fn text_stats_counts_words_chars_utf16_and_lines() {
    assert_eq!(count_text_stats(""), TextStats::default());
    assert_eq!(
        count_text_stats("   \t\n  "),
        TextStats {
            words: 0,
            chars: 7,
            utf16_units: 7,
            lines: 2,
            non_whitespace_chars: 0,
        }
    );
    assert_eq!(
        count_text_stats("Hello, 😀!\r\nSecond\tline e\u{0301}"),
        TextStats {
            words: 5,
            chars: 25,
            utf16_units: 26,
            lines: 2,
            non_whitespace_chars: 20,
        }
    );
}

#[test]
fn bl002_and_bl004_probe_and_open_legacy_and_bomless_utf16() {
    let dir = tempfile::tempdir().unwrap();

    // BL-002: synthetic Windows-1252 smart punctuation + copyright (no BOM, no NUL)
    let win1252_path = dir.path().join("license.txt");
    let raw = b"Don\x92t copy \x93Lightpad\x94 \xA9 2026\r\n";
    fs::write(&win1252_path, raw).unwrap();
    assert!(open(&win1252_path).is_err());
    assert_eq!(
        probe_open_failure(&win1252_path),
        Some(OpenEncodingHint::LegacySingleByte)
    );
    let Opened::Text { text, format, .. } = open_with_encoding(
        &win1252_path,
        Some(Encoding::Windows1252),
        || false,
        |_, _| {},
    )
    .unwrap() else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Windows1252);
    assert_eq!(
        text,
        "Don\u{2019}t copy \u{201C}Lightpad\u{201D} \u{00A9} 2026\n"
    );
    let saved_path = dir.path().join("license_saved.txt");
    save(&saved_path, &text, format, None).unwrap();
    assert_eq!(fs::read(&saved_path).unwrap(), raw);

    // Valid UTF-8 opens directly
    let utf8_path = dir.path().join("valid.txt");
    fs::write(&utf8_path, "Hello “world” ©\n").unwrap();
    assert!(open(&utf8_path).is_ok());

    // BL-004: BOM-less UTF-16 LE and UTF-16 BE
    let le_path = dir.path().join("bomless_le.txt");
    fs::write(&le_path, [0x48, 0x00, 0x69, 0x00, 0x21, 0x00]).unwrap();
    assert!(open(&le_path).is_err());
    assert_eq!(
        probe_open_failure(&le_path),
        Some(OpenEncodingHint::BomlessUtf16 {
            suggested: Encoding::Utf16Le
        })
    );
    let Opened::Text { text, format, .. } =
        open_with_encoding(&le_path, Some(Encoding::Utf16Le), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf16Le);
    assert_eq!(text, "Hi!");

    let be_path = dir.path().join("bomless_be.txt");
    fs::write(&be_path, [0x00, 0x48, 0x00, 0x69, 0x00, 0x21]).unwrap();
    assert!(open(&be_path).is_err());
    assert_eq!(
        probe_open_failure(&be_path),
        Some(OpenEncodingHint::BomlessUtf16 {
            suggested: Encoding::Utf16Be
        })
    );
    let Opened::Text { text, format, .. } =
        open_with_encoding(&be_path, Some(Encoding::Utf16Be), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf16Be);
    assert_eq!(text, "Hi!");

    // Odd length, malformed surrogates, and binary with NUL words are rejected
    let odd_path = dir.path().join("odd.bin");
    fs::write(&odd_path, [0x48, 0x00, 0x69]).unwrap();
    assert_eq!(probe_open_failure(&odd_path), None);
    assert!(open_with_encoding(&odd_path, Some(Encoding::Utf16Le), || false, |_, _| {}).is_err());

    let bad_surrogate = dir.path().join("bad_surr.bin");
    fs::write(&bad_surrogate, [0xD8, 0xD8, 0x41, 0x00]).unwrap();
    assert_eq!(probe_open_failure(&bad_surrogate), None);
    assert!(
        open_with_encoding(&bad_surrogate, Some(Encoding::Utf16Le), || false, |_, _| {}).is_err()
    );

    let bin_path = dir.path().join("binary.bin");
    fs::write(&bin_path, [0x7F, b'E', b'L', b'F', 0x00, 0x00, 0x01, 0x02]).unwrap();
    assert_eq!(probe_open_failure(&bin_path), None);
}

#[test]
fn bl005_declared_legacy_encodings_consistent_across_8mib_and_precedence() {
    let dir = tempfile::tempdir().unwrap();

    // XML windows-1252 with 0x93 below and above 8 MiB
    let xml_small = dir.path().join("small_1252.xml");
    let mut small_bytes =
        b"<?xml version=\"1.0\" encoding=\"windows-1252\"?><t>\x93hi\x94</t>".to_vec();
    fs::write(&xml_small, &small_bytes).unwrap();
    let Opened::Text { text, format, .. } = open(&xml_small).unwrap() else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Windows1252);
    assert!(text.contains("\u{201C}hi\u{201D}"));

    let xml_large = dir.path().join("large_1252.xml");
    small_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&xml_large, &small_bytes).unwrap();
    let Opened::Large(mut lf) = open(&xml_large).unwrap() else {
        panic!()
    };
    assert_eq!(lf.format().encoding(), Encoding::Windows1252);
    assert!(lf.page(0).unwrap().text.contains("\u{201C}hi\u{201D}"));

    // XML iso-8859-1 with 0xE9 below and above 8 MiB
    let iso_small = dir.path().join("small_iso.xml");
    let mut iso_bytes = b"<?xml version='1.0' encoding='ISO-8859-1'?><t>caf\xe9</t>".to_vec();
    fs::write(&iso_small, &iso_bytes).unwrap();
    let Opened::Text { text, format, .. } = open(&iso_small).unwrap() else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Latin1);
    assert!(text.contains("caf\u{00E9}"));

    let iso_large = dir.path().join("large_iso.xml");
    iso_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&iso_large, &iso_bytes).unwrap();
    let Opened::Large(mut iso_lf) = open(&iso_large).unwrap() else {
        panic!()
    };
    assert_eq!(iso_lf.format().encoding(), Encoding::Latin1);
    assert!(iso_lf.page(0).unwrap().text.contains("caf\u{00E9}"));

    // BOM takes precedence over declared XML encoding
    let bom_xml = dir.path().join("bom_wins.xml");
    let mut bom_bytes = vec![0xEF, 0xBB, 0xBF];
    bom_bytes.extend_from_slice(
        "<?xml version=\"1.0\" encoding=\"windows-1252\"?><t>café</t>".as_bytes(),
    );
    fs::write(&bom_xml, &bom_bytes).unwrap();
    let Opened::Text { text, format, .. } = open(&bom_xml).unwrap() else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf8Bom);
    assert!(text.contains("café"));

    // Manual override takes precedence over declared XML encoding
    let Opened::Text { format, .. } =
        open_with_encoding(&xml_small, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Latin1);

    // Plain UTF-8 log mentioning charset=windows-1252 stays UTF-8 below and above 8 MiB
    let log_small = dir.path().join("log_small.log");
    let mut log_bytes =
        "2026-12-20 INFO header Content-Type: text/html; charset=windows-1252 café\n"
            .as_bytes()
            .to_vec();
    fs::write(&log_small, &log_bytes).unwrap();
    let Opened::Text { text, format, .. } = open(&log_small).unwrap() else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf8);
    assert!(text.contains("café"));

    let log_large = dir.path().join("log_large.log");
    log_bytes.resize(LARGE_FILE_BYTES as usize + 64, b'a');
    fs::write(&log_large, &log_bytes).unwrap();
    let Opened::Large(log_lf) = open(&log_large).unwrap() else {
        panic!()
    };
    assert_eq!(log_lf.format().encoding(), Encoding::Utf8);
}

#[test]
fn bl009_reopen_utf8_bom_as_plain_utf8_strips_signature_only() {
    let dir = tempfile::tempdir().unwrap();

    // Editable file: BOM + interior U+FEFF
    let path = dir.path().join("signed.txt");
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice("hello\u{FEFF}world".as_bytes());
    fs::write(&path, &bytes).unwrap();

    let Opened::Text { text, format, .. } =
        open_with_encoding(&path, Some(Encoding::Utf8), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf8);
    assert_eq!(text, "hello\u{FEFF}world");
    assert!(!text.starts_with('\u{FEFF}'));

    let saved = dir.path().join("plain.txt");
    save(&saved, &text, format, None).unwrap();
    let written = fs::read(&saved).unwrap();
    assert!(!written.starts_with(&[0xEF, 0xBB, 0xBF]));
    assert_eq!(written, "hello\u{FEFF}world".as_bytes());

    // Paged file: BOM skipped, bom() == 3, page starts at byte 3 without U+FEFF
    let big = dir.path().join("signed_big.txt");
    let mut big_bytes = vec![0xEF, 0xBB, 0xBF];
    big_bytes.extend_from_slice("A\u{FEFF}B".as_bytes());
    big_bytes.resize(LARGE_FILE_BYTES as usize + 64, b'x');
    fs::write(&big, &big_bytes).unwrap();
    let Opened::Large(mut lf) =
        open_with_encoding(&big, Some(Encoding::Utf8), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(lf.format().encoding(), Encoding::Utf8);
    assert_eq!(lf.bom(), 3);
    let p = lf.page(0).unwrap();
    assert_eq!(p.start, 3);
    assert!(p.text.starts_with("A\u{FEFF}B"));
}

#[test]
fn bl007_preferred_encoding_preserves_legacy_and_honors_changed_boms() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("quotes.txt");
    fs::write(&path, b"\x93smart\x94").unwrap();

    let Opened::Text { text, format, .. } =
        open_with_preferred_encoding(&path, Some(Encoding::Windows1252), || false, |_, _| {})
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Windows1252);
    assert_eq!(text, "\u{201C}smart\u{201D}");

    // File externally rewritten with a UTF-8 BOM: BOM wins over previous Windows-1252
    let mut bom_utf8 = vec![0xEF, 0xBB, 0xBF];
    bom_utf8.extend_from_slice("“smart”".as_bytes());
    fs::write(&path, &bom_utf8).unwrap();
    let Opened::Text { text, format, .. } =
        open_with_preferred_encoding(&path, Some(Encoding::Windows1252), || false, |_, _| {})
            .unwrap()
    else {
        panic!()
    };
    assert_eq!(format.encoding(), Encoding::Utf8Bom);
    assert_eq!(text, "\u{201C}smart\u{201D}");
}

#[test]
fn bl143_bom_cap_bare_path_with_encoding_and_single_byte_text() {
    // 1. BOM-only and truncated-BOM files opened paged must never underflow.
    let (_dir, mut bom_only) = paged(&[0xFF, 0xFE]);
    assert_eq!(bom_only.len(), 2);
    assert_eq!(bom_only.bom(), 2);
    assert_eq!(bom_only.page(0).unwrap().text, "");
    let (_dir, mut bom_odd) = paged(&[0xFF, 0xFE, b'a']);
    assert_eq!(bom_odd.len(), 2);
    assert_eq!(bom_odd.page(0).unwrap().text, "");

    // 2. with_encoding clears no_bom when transitioning through a non-UTF-16 encoding even
    // without calling saved().
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("no_bom.txt");
    let raw = [b'a', 0, b'b', 0];
    fs::write(&path, raw).unwrap();
    let Opened::Text { format, .. } =
        open_with_preferred_encoding(&path, Some(Encoding::Utf16Le), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert!(format.no_bom);
    let through_utf8 = format
        .with_encoding(Encoding::Utf8)
        .with_encoding(Encoding::Utf16Le);
    assert!(!through_utf8.no_bom);
    save(&path, "ab", through_utf8, None).unwrap();
    assert_eq!(fs::read(&path).unwrap(), [0xFF, 0xFE, b'a', 0, b'b', 0]);

    // 3. parent_dir resolves bare relative paths to "." for write_in_place backup creation.
    assert_eq!(parent_dir(Path::new("bare.txt")), Path::new("."));
    assert_eq!(parent_dir(Path::new("")), Path::new("."));
    assert_eq!(parent_dir(Path::new("dir/file.txt")), Path::new("dir"));

    // 4. is_single_byte_text accepts Win1252 printable bytes with a stray NUL, rejects
    // dense NULs, undefined Win1252 control slots, and BOM-less UTF-16 CJK/Hangul/Kana text.
    let mut win1252_log = b"caf\xe9 \x80 \x93hello\x94\n".repeat(30);
    win1252_log[12] = 0;
    assert!(is_single_byte_text(&win1252_log, false));
    assert!(!is_single_byte_text(b"aaaa\0\0", false));
    assert!(!is_single_byte_text(b"\x81\x8d\x8f\x90\x9d\x00", false));
    for utf16_text in [
        "これはテストです。もののけのことをかんがえていた\r\n",
        "한국어문서테스트입니다한국어문서테스트입니다\r\n",
        "这是两个中文测试段落用于验证编码检测准确性\r\n",
        "日本語の漢字と平仮名が混在する長い文章のテストです\r\n",
    ] {
        for enc in [Encoding::Utf16Le, Encoding::Utf16Be] {
            assert!(
                !is_single_byte_text(&encode_utf16(utf16_text, enc), false),
                "expected UTF-16 {enc:?} to be rejected as single-byte text: {utf16_text}"
            );
        }
    }
}
