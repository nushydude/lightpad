use std::fs;

use super::super::{
    Encoding, LARGE_FILE_BYTES, OpenEncodingHint, Opened, PAGE_BYTES, open, open_with_encoding,
    probe_open_failure,
};
use super::{encode_utf16, paged, search_opts};

#[test]
fn bl060_sample_ending_inside_a_crlf_is_not_mixed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    let mut bytes = b"xx".to_vec();
    bytes.extend(b"abc\r\n".repeat(LARGE_FILE_BYTES as usize / 5 + 1));
    assert_eq!(&bytes[64 * 1024 - 1..64 * 1024 + 1], b"\r\n");
    fs::write(&path, bytes).unwrap();
    let Opened::Large(file) = open(&path).unwrap() else {
        panic!()
    };
    assert_eq!(file.format().eol_label(), "CRLF");
}

#[test]
fn large_page_and_search_cross_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x");
    let mut bytes = vec![b'a'; LARGE_FILE_BYTES as usize + 1];
    let at = PAGE_BYTES as usize - 2;
    bytes[at..at + 4].copy_from_slice("😀".as_bytes());
    fs::write(&path, bytes).unwrap();
    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let first = file.page(0).unwrap();
    let second = file.page(first.end).unwrap();
    assert_eq!(first.end, at as u64);
    assert_eq!(second.start, first.end);
    assert!(second.text.starts_with('😀'));
    assert_eq!(file.find("a😀a", 0, || false).unwrap(), Some(at as u64 - 1));
}

#[test]
fn utf16_pages_preserve_surrogates_and_crlf() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x");
    let mut bytes = vec![0xff, 0xfe];
    for _ in 0..(PAGE_BYTES / 2 - 1) {
        bytes.extend_from_slice(&[b'a', 0]);
    }
    for word in "😀\r\nnext".encode_utf16() {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.resize(LARGE_FILE_BYTES as usize + 2, 0);
    // Fill the tail with valid UTF-16 text rather than NUL characters.
    let tail = 2 + PAGE_BYTES as usize - 2 + "😀\r\nnext".encode_utf16().count() * 2;
    for pair in bytes[tail..].chunks_exact_mut(2) {
        pair.copy_from_slice(&[b'a', 0]);
    }
    fs::write(&path, bytes).unwrap();
    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let first = file.page(0).unwrap();
    let second = file.page(first.end).unwrap();
    assert_eq!(first.end, PAGE_BYTES);
    assert!(second.text.starts_with("😀\nnext"));
    assert_eq!(
        file.find("😀\r\nnext", 0, || false).unwrap(),
        Some(first.end)
    );
}

#[test]
fn aud015_latin1_and_win1252_paging_makes_strict_forward_progress() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("latin1.txt");
    let len = LARGE_FILE_BYTES as usize + 1;
    let mut bytes = vec![0xa3; len];
    // Mix CRLF right across the first PAGE_BYTES boundary.
    bytes[PAGE_BYTES as usize - 1] = b'\r';
    bytes[PAGE_BYTES as usize] = b'\n';
    fs::write(&path, &bytes).unwrap();

    let Opened::Large(mut file) =
        open_with_encoding(&path, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(file.format().encoding(), Encoding::Latin1);

    let first = file.page(0).unwrap();
    assert_eq!(first.start, 0);
    assert_eq!(first.end, PAGE_BYTES - 1);
    assert_eq!(first.text.chars().count(), PAGE_BYTES as usize - 1);
    assert!(first.text.chars().all(|c| c == '£'));

    let second = file.page(first.end).unwrap();
    assert_eq!(second.start, first.end);
    assert!(second.end > second.start);
    assert!(second.text.starts_with("\n£"));

    // Jumping inside a high-byte run starts at the exact requested offset without backtracking.
    let jumped = file.page(12_345).unwrap();
    assert_eq!(jumped.start, 12_345);
    assert_eq!(jumped.end, 12_345 + PAGE_BYTES);
    assert!(jumped.text.starts_with("£££"));

    // Walk all pages to EOF verifying strict forward progress and complete coverage.
    let mut cursor = 0u64;
    let mut pages = 0usize;
    while cursor < file.len() {
        let p = file.page(cursor).unwrap();
        assert!(p.end > p.start);
        assert!(!p.text.is_empty());
        cursor = p.end;
        pages += 1;
    }
    assert_eq!(cursor, file.len());
    assert!(pages >= 33);

    // Windows-1252 forced open & paging over 0x80..=0x9F bytes.
    let cp_path = dir.path().join("cp1252.txt");
    let mut cp_bytes = vec![0x80; len];
    cp_bytes[1] = 0x93;
    cp_bytes[2] = 0x94;
    fs::write(&cp_path, cp_bytes).unwrap();
    let Opened::Large(mut cp_file) =
        open_with_encoding(&cp_path, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(cp_file.format().encoding(), Encoding::Windows1252);
    let cp_page = cp_file.page(0).unwrap();
    assert_eq!(cp_page.end, PAGE_BYTES);
    assert!(cp_page.text.starts_with("€\u{201C}\u{201D}€"));
}

#[test]
fn aud015_truncated_large_file_errors_instead_of_zero_progress() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("trunc.txt");
    fs::write(&path, vec![0xa3; LARGE_FILE_BYTES as usize + 1]).unwrap();
    let Opened::Large(mut file) =
        open_with_encoding(&path, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    fs::write(&path, b"tiny").unwrap();
    let err = file
        .page(PAGE_BYTES)
        .err()
        .expect("must error on truncation");
    assert!(err.to_string().contains("truncated"));
}

#[test]
fn aud013_map_raw_range_to_utf16_handles_crlf_utf16_astral_and_single_byte() {
    let dir = tempfile::tempdir().unwrap();

    // 1. CRLF duplicate hits
    let crlf_path = dir.path().join("crlf_jump.txt");
    let mut bytes = Vec::new();
    for _ in 0..100 {
        bytes.extend_from_slice(b"x\r\n");
    }
    let first_hit_raw = bytes.len() as u64;
    bytes.extend_from_slice(b"hit hit\r\n");
    bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&crlf_path, bytes).unwrap();
    let Opened::Large(mut crlf_file) = open(&crlf_path).unwrap() else {
        panic!()
    };
    let page = crlf_file.page(0).unwrap();
    let found = crlf_file.find("hit", 0, || false).unwrap().unwrap();
    assert_eq!(found, first_hit_raw);
    assert_eq!(
        crlf_file
            .map_raw_range_to_utf16(&page, first_hit_raw, 3)
            .unwrap(),
        Some((200, 203))
    );
    assert_eq!(
        crlf_file
            .map_raw_range_to_utf16(&page, first_hit_raw + 4, 3)
            .unwrap(),
        Some((204, 207))
    );
    assert_eq!(
        crlf_file
            .map_raw_range_to_utf16(&page, page.end + 10, 3)
            .unwrap(),
        None
    );

    // 2. UTF-16 LE BOM + astral surrogate + CRLF
    let u16_path = dir.path().join("u16_jump.txt");
    let mut u16_bytes = vec![0xff, 0xfe];
    let prefix = "😀\r\nx ";
    for w in prefix.encode_utf16() {
        u16_bytes.extend_from_slice(&w.to_le_bytes());
    }
    let hit1_raw = u16_bytes.len() as u64;
    for w in "hit hit".encode_utf16() {
        u16_bytes.extend_from_slice(&w.to_le_bytes());
    }
    while u16_bytes.len() <= LARGE_FILE_BYTES as usize + 2 {
        u16_bytes.extend_from_slice(&[b' ', 0]);
    }
    fs::write(&u16_path, u16_bytes).unwrap();
    let Opened::Large(mut u16_file) = open(&u16_path).unwrap() else {
        panic!()
    };
    let u16_page = u16_file.page(0).unwrap();
    // "😀\nx " in UTF-16: 2 (😀) + 1 (\n) + 1 (x) + 1 (' ') = 5 code units.
    assert_eq!(
        u16_file
            .map_raw_range_to_utf16(&u16_page, hit1_raw, 6)
            .unwrap(),
        Some((5, 8))
    );
    assert_eq!(
        u16_file
            .map_raw_range_to_utf16(&u16_page, hit1_raw + 8, 6)
            .unwrap(),
        Some((9, 12))
    );

    // 3. UTF-8 astral + CRLF
    let u8_path = dir.path().join("u8_jump.txt");
    let mut u8_bytes = Vec::new();
    u8_bytes.extend_from_slice("😀\r\nhit".as_bytes());
    u8_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&u8_path, u8_bytes).unwrap();
    let Opened::Large(mut u8_file) = open(&u8_path).unwrap() else {
        panic!()
    };
    let u8_page = u8_file.page(0).unwrap();
    assert_eq!(
        u8_file.map_raw_range_to_utf16(&u8_page, 6, 3).unwrap(),
        Some((3, 6))
    );

    // 4. Latin-1 & Windows-1252 with CRLF
    let cp_path = dir.path().join("cp_jump.txt");
    let mut cp_bytes = vec![0x80, b'\r', b'\n', 0x93, b'h', b'i', b't', 0x94];
    cp_bytes.resize(LARGE_FILE_BYTES as usize + 64, b' ');
    fs::write(&cp_path, &cp_bytes).unwrap();
    let Opened::Large(mut cp_file) =
        open_with_encoding(&cp_path, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    let cp_page = cp_file.page(0).unwrap();
    assert_eq!(
        cp_file.map_raw_range_to_utf16(&cp_page, 4, 3).unwrap(),
        Some((3, 6))
    );

    let Opened::Large(mut l1_file) =
        open_with_encoding(&cp_path, Some(Encoding::Latin1), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    let l1_page = l1_file.page(0).unwrap();
    assert_eq!(
        l1_file.map_raw_range_to_utf16(&l1_page, 4, 3).unwrap(),
        Some((3, 6))
    );
}

#[test]
fn bl059_stray_nul_is_not_utf16_and_paged_files_show_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nul.log");
    let log = "2026-12-22 INFO service started ok\n";

    // Small text files with NULs are refused rather than opened as gibberish: RichEdit
    // cannot hold a NUL, so an editable buffer could not be saved back intact.
    for (body, at) in [
        (log.repeat(40).into_bytes(), 300),
        (log.repeat(40).into_bytes(), 301),
        (log.repeat(4000).into_bytes(), 100_000),
        ("Привет, мир: журнал\n".repeat(40).into_bytes(), 200),
        (b"caf\xe9 ferm\xe9 le lundi\n".repeat(40), 21),
    ] {
        let mut body = body;
        let at = at + body[at..].iter().position(|&b| b == b' ').unwrap();
        body[at] = 0;
        if body.len() % 2 == 1 {
            body.push(b'\n');
        }
        fs::write(&path, &body).unwrap();
        assert!(open(&path).is_err());
        assert_eq!(probe_open_failure(&path), None, "{at}");
    }

    // Genuine BOM-less UTF-16 is still recognised, including longer CJK/Hangul lines with <=5% NULs.
    for text in [
        "Hello, world\r\n",
        "这是一个测试文件，里面有中文。\r\n第二行\r\n",
        "这是两个中文测试段落用于验证编码检测准确性\r\n",
        "한국어문서테스트입니다한국어문서테스트입니다\r\n",
        "これはテストです。もののけのことをかんがえていた\r\n",
        "日本語の漢字と平仮名が混在する長い文章のテストです\r\n",
        "Привет, мир: журнал\r\nвторая строка\r\n",
    ] {
        for enc in [Encoding::Utf16Le, Encoding::Utf16Be] {
            fs::write(&path, encode_utf16(text, enc)).unwrap();
            assert!(open(&path).is_err());
            assert_eq!(
                probe_open_failure(&path),
                Some(OpenEncodingHint::BomlessUtf16 { suggested: enc }),
                "{enc:?} {text}"
            );
        }
    }

    // The whole of a small file is probed, not just the first 64 KiB.
    let mut late = log.repeat(4000).into_bytes();
    late[100_000] = 0x93;
    fs::write(&path, &late).unwrap();
    assert_eq!(
        probe_open_failure(&path),
        Some(OpenEncodingHint::LegacySingleByte)
    );

    // Paged files are read-only, so NULs show as U+FFFD in the sample and beyond it.
    let mut big = log
        .repeat(LARGE_FILE_BYTES as usize / log.len() + 64)
        .into_bytes();
    let deep = 3 * 1024 * 1024;
    big[300] = 0;
    big[deep] = 0;
    big[deep + 1..deep + 8].copy_from_slice(b"needle ");
    fs::write(&path, &big).unwrap();
    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let first = file.page(0).unwrap();
    assert_eq!(first.text.chars().nth(300), Some('\u{fffd}'));
    let page = file.page(deep as u64).unwrap();
    assert!(page.text.starts_with("\u{fffd}needle"));
    assert!(!page.text.contains('\0'));
    assert_eq!(
        file.map_raw_range_to_utf16(&page, deep as u64 + 1, 6)
            .unwrap(),
        Some((1, 7))
    );
    for opts in [search_opts(false, true), search_opts(false, false)] {
        let all = file
            .find_all_with_progress("needle", opts, 10, || false, |_, _| {})
            .unwrap();
        assert_eq!(all.total, 1);
        assert_eq!(all.matches[0].offset, deep as u64 + 1);
        assert!(all.matches[0].snippet.contains("\u{fffd}needle"));
    }

    // Large BOM-less UTF-16 still gets its hint, and mostly-NUL data is still refused.
    fs::write(
        &path,
        encode_utf16(
            &log.repeat(LARGE_FILE_BYTES as usize / 64),
            Encoding::Utf16Le,
        ),
    )
    .unwrap();
    assert!(open(&path).is_err());
    assert_eq!(
        probe_open_failure(&path),
        Some(OpenEncodingHint::BomlessUtf16 {
            suggested: Encoding::Utf16Le
        })
    );
    fs::write(&path, vec![0; LARGE_FILE_BYTES as usize + 2]).unwrap();
    assert!(open(&path).is_err());
    assert_eq!(probe_open_failure(&path), None);
}

#[test]
fn bl006_paged_windows1252_ambiguity_before_and_after_sample() {
    let dir = tempfile::tempdir().unwrap();
    let len = LARGE_FILE_BYTES as usize + 64;

    // 1. Undeclared 0x93/0x94 within first 64 KiB fails UTF-8 instead of silently becoming Latin-1
    let early = dir.path().join("early_1252.txt");
    let mut bytes = vec![b'a'; len];
    bytes[100] = 0x93;
    bytes[101] = b'X';
    bytes[102] = 0x94;
    fs::write(&early, &bytes).unwrap();
    assert!(open(&early).is_err());
    assert_eq!(
        probe_open_failure(&early),
        Some(OpenEncodingHint::LegacySingleByte)
    );
    let Opened::Large(mut lf) =
        open_with_encoding(&early, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(lf.format().encoding(), Encoding::Windows1252);
    let p = lf.page(0).unwrap();
    assert!(!p.had_invalid_utf8);
    assert!(p.text.contains("\u{201C}X\u{201D}"));

    // 2. Undeclared 0x93/0x94 after 64 KiB sample flags had_invalid_utf8 on that page
    //    and uses U+FFFD (not Latin-1 C1 control chars); reopening as Windows-1252 makes
    //    display, encoding label, and search consistent.
    let late = dir.path().join("late_1252.txt");
    let mut late_bytes = vec![b'a'; len];
    let pos = (PAGE_BYTES as usize) + 1024;
    late_bytes[pos] = 0x93;
    late_bytes[pos + 1] = b'Q';
    late_bytes[pos + 2] = 0x94;
    fs::write(&late, &late_bytes).unwrap();
    let Opened::Large(mut utf8_lf) = open(&late).unwrap() else {
        panic!()
    };
    assert_eq!(utf8_lf.format().encoding(), Encoding::Utf8);
    let p0 = utf8_lf.page(0).unwrap();
    assert!(!p0.had_invalid_utf8);
    let p_late = utf8_lf.page(pos as u64).unwrap();
    assert!(p_late.had_invalid_utf8);
    assert!(p_late.text.contains("\u{FFFD}Q\u{FFFD}"));
    assert!(!p_late.text.contains('\u{0093}'));

    let Opened::Large(mut cp_lf) =
        open_with_encoding(&late, Some(Encoding::Windows1252), || false, |_, _| {}).unwrap()
    else {
        panic!()
    };
    assert_eq!(cp_lf.format().encoding(), Encoding::Windows1252);
    let p_cp = cp_lf.page(pos as u64).unwrap();
    assert!(!p_cp.had_invalid_utf8);
    assert!(p_cp.text.contains("\u{201C}Q\u{201D}"));
    let hit = cp_lf.find("\u{201C}Q\u{201D}", 0, || false).unwrap();
    assert_eq!(hit, Some(pos as u64));
}

#[test]
fn bl075_an_unpaired_surrogate_does_not_hide_the_page() {
    let mut bytes = vec![0xFF, 0xFE];
    for word in [b'a' as u16, 0xD800, b'b' as u16, b'\n' as u16] {
        bytes.extend(word.to_le_bytes());
    }
    let (_dir, mut file) = paged(&bytes);
    let page = file.page(0).unwrap();
    assert_eq!(page.text, "a\u{FFFD}b\n");
    assert!(!page.had_invalid_utf8);
    let options = search_opts(true, false);
    let found = file
        .find_with_progress("b$", 0, options, || false, |_, _| {})
        .unwrap();
    assert_eq!(found, Some((6, 2)));
}
