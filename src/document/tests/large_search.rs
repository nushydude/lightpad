use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::time::Duration;

use super::super::codec::{decode_large_slice, encode_windows1252_char, normalize};
use super::super::large::{NormToRawMapper, next_norm_step};
use super::super::{
    Encoding, Eol, FileFormat, LARGE_FILE_BYTES, LargeFile, Opened, PAGE_BYTES, open,
    open_with_encoding,
};
use super::{encode_utf16, paged, search_opts};

/// A paged file with a line break or `Needle` split by each 1 MiB chunk edge, and the
/// exact raw offsets where `Needle` was written.
fn chunk_edge_file(enc: Encoding, dir: &Path) -> (LargeFile, Vec<u64>) {
    let utf16 = matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be);
    let enc_bytes = |text: &str| match enc {
        Encoding::Utf16Le | Encoding::Utf16Be => encode_utf16(text, enc),
        Encoding::Windows1252 => text
            .chars()
            .map(|c| encode_windows1252_char(c).unwrap())
            .collect(),
        _ => text.as_bytes().to_vec(),
    };
    let line = enc_bytes("caf\u{e9} plain filler\r\n");
    let hit = enc_bytes("\r\nNeedle\r\n");
    let skip = if utf16 { 4 } else { 2 };
    let mut bytes = match enc {
        Encoding::Utf16Le => vec![0xff, 0xfe],
        Encoding::Utf16Be => vec![0xfe, 0xff],
        _ => Vec::new(),
    };
    let mut offsets = Vec::new();
    let mib = 1024 * 1024;
    let unit = if utf16 { 2 } else { 1 };
    for chunk in 1..=4usize {
        // Shift the hit by one code unit per chunk so CR, LF and the word all get split.
        let at = chunk * mib + bytes.len().min(2) * usize::from(utf16) - unit * chunk;
        while bytes.len() + line.len() <= at {
            bytes.extend_from_slice(&line);
        }
        while bytes.len() < at {
            bytes.extend_from_slice(&enc_bytes(" "));
        }
        offsets.push((bytes.len() + skip) as u64);
        bytes.extend_from_slice(&hit);
        if chunk == 3 && matches!(enc, Encoding::Utf8) {
            bytes.extend_from_slice(b"\xff\xe2\x82 bad \xf0\x9f\r\n");
        }
    }
    while bytes.len() < 4 * mib + 100_000 {
        bytes.extend_from_slice(&line);
    }
    let path = dir.join("edges.log");
    fs::write(&path, bytes).unwrap();
    let file = LargeFile {
        tail: Vec::new(),
        len: fs::metadata(&path).unwrap().len(),
        file: File::open(&path).unwrap(),
        encoding: enc,
        bom: if utf16 { 2 } else { 0 },
        format: FileFormat::new(enc, Eol::CrLf),
    };
    (file, offsets)
}

#[test]
fn bl060_paged_search_does_not_split_crlf_at_a_chunk_edge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.txt");
    const MIB: usize = 1024 * 1024;
    let options = crate::search::SearchOptions {
        match_case: true,
        regex: false,
        whole_word: false,
    };
    for encoding in [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be] {
        let unit = if encoding == Encoding::Utf8 { 1 } else { 2 };
        let put = |bytes: &mut Vec<u8>, at: usize, text: &str| {
            for (i, b) in text.bytes().enumerate() {
                let low = if encoding == Encoding::Utf16Be { 1 } else { 0 };
                bytes[at + i * unit + low] = b;
            }
        };
        let mut bytes = Vec::new();
        for _ in 0..(LARGE_FILE_BYTES as usize + MIB) / unit {
            let word = u16::from(b'a');
            match encoding {
                Encoding::Utf8 => bytes.push(b'a'),
                Encoding::Utf16Le => bytes.extend(word.to_le_bytes()),
                _ => bytes.extend(word.to_be_bytes()),
            }
        }
        // Mixed from the start, a CRLF across a chunk edge, and a lone CR at the very end.
        put(&mut bytes, 0, "\r\n\r");
        let edge = 2 * MIB - unit;
        put(&mut bytes, edge, "\r\n");
        put(&mut bytes, 4 * MIB - unit, "\r");
        let last = bytes.len() - unit;
        put(&mut bytes, last, "\r");
        fs::write(&path, &bytes).unwrap();
        let Opened::Large(mut file) =
            open_with_encoding(&path, Some(encoding), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        assert!(file.format().mixed_eol());
        let all = file
            .find_all_with_progress("\n", options, 10, || false, |_, _| {})
            .unwrap();
        let offsets: Vec<_> = all.matches.iter().map(|m| m.offset as usize).collect();
        let expected = [0, 2 * unit, edge, 4 * MIB - unit, last];
        assert_eq!(offsets, expected, "{encoding:?}");
        let found = file
            .find_with_progress("a\n", 4 * unit as u64, options, || false, |_, _| {})
            .unwrap();
        assert_eq!(
            found,
            Some(((edge - unit) as u64, 3 * unit)),
            "{encoding:?}"
        );
    }
}

#[test]
fn large_find_all_supports_case_insensitive_search_and_snippets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.xml");
    let mut bytes = vec![b' '; LARGE_FILE_BYTES as usize + 64];
    bytes[100..118].copy_from_slice(b"<item>Alpha</item>");
    let mid = 2 * 1024 * 1024;
    bytes[mid..mid + 18].copy_from_slice(b"<item>ALPHA</item>");
    fs::write(&path, bytes).unwrap();
    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let insensitive = file
        .find_all_with_progress(
            "alpha",
            crate::search::SearchOptions {
                match_case: false,
                regex: false,
                whole_word: false,
            },
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(insensitive.total, 2);
    assert_eq!(insensitive.matches.len(), 2);
    assert_eq!(insensitive.matches[0].offset, 106);
    assert_eq!(insensitive.matches[1].offset, mid as u64 + 6);
    assert!(insensitive.matches[0].snippet.contains("Alpha"));

    let sensitive = file
        .find_all_with_progress(
            "ALPHA",
            crate::search::SearchOptions {
                match_case: true,
                regex: false,
                whole_word: false,
            },
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(sensitive.total, 1);
    assert_eq!(sensitive.matches[0].offset, mid as u64 + 6);

    let regex_all = file
        .find_all_with_progress(
            r"<item>alpha</item>",
            crate::search::SearchOptions {
                match_case: false,
                regex: true,
                whole_word: false,
            },
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(regex_all.total, 2);
    assert_eq!(regex_all.matches[0].offset, 100);
    assert_eq!(regex_all.matches[1].offset, mid as u64);
}

#[test]
fn large_file_supports_multiline_block_and_regex_across_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("blocks.json");
    let mut bytes = vec![b' '; LARGE_FILE_BYTES as usize + 128];
    // Put CRLF early so file EOL is detected as CRLF.
    bytes[0..2].copy_from_slice(b"\r\n");
    let block_crlf = b"  }\r\n]\r\n\r\n[\r\n  {";
    // Place a block right across the 1 MiB chunk boundary!
    let cross = 1024 * 1024 - 6;
    bytes[cross..cross + block_crlf.len()].copy_from_slice(block_crlf);
    fs::write(&path, bytes).unwrap();

    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let block_lf = "  }\n]\n\n[\n  {";
    let lit = file
        .find_with_progress(
            block_lf,
            0,
            crate::search::SearchOptions {
                match_case: true,
                regex: false,
                whole_word: false,
            },
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(lit, Some((cross as u64, block_crlf.len())));

    let re = file
        .find_with_progress(
            r"\}\n\]\n\n\[\n\s+\{",
            0,
            crate::search::SearchOptions {
                match_case: true,
                regex: true,
                whole_word: false,
            },
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(re, Some(((cross + 2) as u64, block_crlf.len() - 2)));
}

#[test]
fn aud008_regex_respects_file_boundaries_anchors_and_long_cross_chunk_matches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("regex_bounds.txt");
    let len = LARGE_FILE_BYTES as usize + 1;
    let mut bytes = vec![b'a'; len];
    // Put Q right at the first 1 MiB chunk edge (1,048,575) and 'x' at actual EOF.
    bytes[1_048_575] = b'Q';
    bytes[len - 1] = b'x';
    fs::write(&path, &bytes).unwrap();

    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let opts = crate::search::SearchOptions {
        match_case: true,
        regex: true,
        whole_word: false,
    };
    // Q\z must NOT match at the internal 1 MiB edge!
    assert_eq!(
        file.find_with_progress(r"Q\z", 0, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    assert_eq!(
        file.find_all_with_progress(r"Q\z", opts, 10, || false, |_, _| {})
            .unwrap()
            .total,
        0
    );
    // x\z MUST match at actual EOF.
    assert_eq!(
        file.find_with_progress(r"x\z", 0, opts, || false, |_, _| {})
            .unwrap(),
        Some((len as u64 - 1, 1))
    );

    // \A must only match at file start, never at start > bom or internal chunk boundaries.
    let path2 = dir.path().join("regex_anchors.txt");
    let mut b2 = vec![b'z'; len];
    b2[0..5].copy_from_slice(b"first");
    b2[983_040..983_046].copy_from_slice(b"second"); // at 1 MiB - 64 KiB carry boundary
    b2[1_048_575] = b'\n';
    b2[1_048_576..1_048_582].copy_from_slice(b"lineup");
    b2[2_097_150..2_097_157].copy_from_slice(b"tailend");
    b2[2_097_157] = b'X';
    b2[3_145_720..3_145_726].copy_from_slice(b"endlfX");
    b2[3_145_725] = b'\n';
    // Cross-boundary match longer than 64 KiB carry (80,000 bytes spanning 4 MiB edge)
    let cross_start = 4 * 1024 * 1024 - 40_000;
    let cross_end = 4 * 1024 * 1024 + 40_000;
    b2[cross_start] = b'A';
    for byte in &mut b2[cross_start + 1..cross_end] {
        *byte = b'm';
    }
    b2[cross_end] = b'B';
    fs::write(&path2, &b2).unwrap();

    let Opened::Large(mut f2) = open(&path2).unwrap() else {
        panic!()
    };
    assert_eq!(
        f2.find_with_progress(r"\Afirst", 0, opts, || false, |_, _| {})
            .unwrap(),
        Some((0, 5))
    );
    assert_eq!(
        f2.find_with_progress(r"\Asecond", 0, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    assert_eq!(
        f2.find_with_progress(r"\Asecond", 983_040, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    assert_eq!(
        f2.find_with_progress(r"\Alineup", 1_048_576, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    // ^lineup is preceded by \n at 1,048,575 -> matches!
    assert_eq!(
        f2.find_with_progress(r"^lineup", 1_048_576, opts, || false, |_, _| {})
            .unwrap(),
        Some((1_048_576, 6))
    );
    // ^second is preceded by 'z' -> does not match!
    assert_eq!(
        f2.find_with_progress(r"^second", 983_040, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    // tailend$ followed by 'X' at 2 MiB boundary -> does NOT match!
    assert_eq!(
        f2.find_with_progress(r"tailend$", 0, opts, || false, |_, _| {})
            .unwrap(),
        None
    );
    // endlf$ followed by '\n' -> matches!
    assert_eq!(
        f2.find_with_progress(r"endlf$", 0, opts, || false, |_, _| {})
            .unwrap(),
        Some((3_145_720, 5))
    );
    // Cross-boundary match longer than 64 KiB carry (>80,000 bytes).
    assert_eq!(
        f2.find_with_progress(r"Am+B", 0, opts, || false, |_, _| {})
            .unwrap(),
        Some((cross_start as u64, cross_end - cross_start + 1))
    );
    let all_long = f2
        .find_all_with_progress(r"Am+B", opts, 10, || false, |_, _| {})
        .unwrap();
    assert_eq!(all_long.total, 1);
    assert_eq!(all_long.matches[0].offset, cross_start as u64);

    // Empty matches (^ on newlines) do not stall or duplicate across chunks.
    let empty_hits = f2
        .find_all_with_progress(r"^", opts, 10, || false, |_, _| {})
        .unwrap();
    assert_eq!(empty_hits.total, 3);
    assert_eq!(empty_hits.matches[0].offset, 0);
    assert_eq!(empty_hits.matches[1].offset, 1_048_576);
    assert_eq!(empty_hits.matches[2].offset, 3_145_726);
}

#[test]
fn bl053_bl054_paged_search_finds_every_match_in_every_encoding_and_mode() {
    for enc in [
        Encoding::Utf16Le,
        Encoding::Utf16Be,
        Encoding::Utf8,
        Encoding::Windows1252,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut file, offsets) = chunk_edge_file(enc, dir.path());
        for (needle, opts) in [
            ("needle", search_opts(false, false)),
            ("needle", search_opts(false, true)),
            ("^needle$", search_opts(true, false)),
        ] {
            let all = file
                .find_all_with_progress(needle, opts, 100, || false, |_, _| {})
                .unwrap();
            let found: Vec<_> = all.matches.iter().map(|m| m.offset).collect();
            assert_eq!(found, offsets, "{enc:?} {needle}");
            assert_eq!(all.total, offsets.len());

            let mut from = 0;
            for &offset in &offsets {
                let (at, len) = file
                    .find_with_progress(needle, from, opts, || false, |_, _| {})
                    .unwrap()
                    .unwrap();
                assert_eq!(at, offset, "{enc:?} {needle}");
                from = at + len as u64;
            }
        }
    }
}

#[test]
fn bl054_norm_steps_match_a_full_decode_and_stay_linear() {
    // Every window of awkward bytes must step exactly like decoding the whole buffer.
    let alphabet: [&[u8]; 9] = [
        b"a",
        b"\r",
        b"\n",
        b"\xc3\xa9",
        b"\xe2\x82",
        b"\xf0\x9f\x98\x80",
        b"\xf0\x9f",
        b"\xff",
        b"\xed\xa0\x80",
    ];
    let n = alphabet.len();
    for code in 0..n.pow(4) {
        let mut raw = Vec::new();
        let mut rest = code;
        for _ in 0..4 {
            raw.extend_from_slice(alphabet[rest % n]);
            rest /= n;
        }
        for enc in [Encoding::Utf8, Encoding::Latin1, Encoding::Windows1252] {
            let text = normalize(decode_large_slice(&raw, enc).unwrap().0);
            let (mut ri, mut chars) = (0, text.chars());
            while let Some((step, utf8, utf16)) = next_norm_step(&raw, ri, enc) {
                let ch = chars.next().unwrap();
                assert_eq!((utf8, utf16), (ch.len_utf8(), ch.len_utf16()), "{raw:x?}");
                ri += step;
            }
            assert_eq!((ri, chars.next()), (raw.len(), None), "{raw:x?}");
        }
    }

    // Quadratic stepping needs minutes here; linear stepping needs milliseconds.
    let raw = b"INFO nothing to see here at all\r\n".repeat(64 * 1024);
    let mut mapper = NormToRawMapper::new(&raw, Encoding::Utf8, false);
    let started = std::time::Instant::now();
    let lines = raw.len() / 33;
    for line in (0..=lines).step_by(256) {
        assert_eq!(mapper.advance_to_norm(line * 32), line * 33);
        assert!(started.elapsed() < Duration::from_secs(10), "not linear");
    }
}

#[test]
fn bl054_regex_search_cancels_between_matches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("many.log");
    fs::write(&path, b"hit\r\n".repeat(LARGE_FILE_BYTES as usize / 5 + 64)).unwrap();
    let Opened::Large(mut file) = open(&path).unwrap() else {
        panic!()
    };
    let polls = std::cell::Cell::new(0);
    let progress = std::cell::Cell::new(0);
    let err = file
        .find_all_with_progress(
            "hit",
            search_opts(false, true),
            10,
            || {
                polls.set(polls.get() + 1);
                polls.get() > 5
            },
            |_, _| progress.set(progress.get() + 1),
        )
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Interrupted);
    assert_eq!(progress.get(), 0, "cancel waited for the end of a chunk");
}

#[test]
fn bl008_paged_literal_search_does_not_substitute_question_mark() {
    let dir = tempfile::tempdir().unwrap();
    let len = LARGE_FILE_BYTES as usize + 64;

    for enc in [Encoding::Latin1, Encoding::Windows1252] {
        let path = dir.path().join(format!("search_{enc:?}.txt"));
        let mut bytes = vec![b' '; len];
        bytes[100..103].copy_from_slice(b"A?B");
        // "café" in both Latin-1 and Windows-1252 is b"caf\xe9"
        bytes[200..204].copy_from_slice(b"caf\xe9");
        if enc == Encoding::Windows1252 {
            // "€9"
            bytes[300..302].copy_from_slice(&[0x80, b'9']);
        }
        fs::write(&path, &bytes).unwrap();
        let Opened::Large(mut lf) =
            open_with_encoding(&path, Some(enc), || false, |_, _| {}).unwrap()
        else {
            panic!()
        };
        // Unencodable query must NOT match A?B
        assert_eq!(lf.find("A\u{6F22}B", 0, || false).unwrap(), None);
        let all = lf
            .find_all_with_progress(
                "A\u{6F22}B",
                crate::search::SearchOptions::default(),
                100,
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(all.total, 0);
        assert!(all.matches.is_empty());

        // Literal ? still matches A?B
        assert_eq!(lf.find("A?B", 0, || false).unwrap(), Some(100));
        // Supported accented query still matches
        assert_eq!(lf.find("caf\u{00E9}", 0, || false).unwrap(), Some(200));
        if enc == Encoding::Windows1252 {
            assert_eq!(lf.find("\u{20AC}9", 0, || false).unwrap(), Some(300));
        }
    }
}

#[test]
fn bl110_regex_matches_are_paired_across_chunks() {
    // An odd number of quotes in the text that a chunk repeats would pair up the wrong ones.
    let line = "\"key\": \"some value\", 12\n";
    let count = 2 * 1024 * 1024 / line.len() + 7;
    let (_dir, mut file) = paged(line.repeat(count).as_bytes());
    let all = file
        .find_all_with_progress(
            "\"[^\"]*\"",
            search_opts(true, false),
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(all.total, 2 * count);
}

#[test]
fn bl074_the_missing_line_ending_is_looked_for_once() {
    let text = "ab\r\n".repeat(300_000);
    let (_dir, mut file) = paged(text.as_bytes());
    let started = std::time::Instant::now();
    let all = file
        .find_all_with_progress("ab\n", search_opts(false, false), 10, || false, |_, _| {})
        .unwrap();
    assert_eq!(all.total, 300_000);
    // It took minutes.
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
}

#[test]
fn bl145_large_match_lengths_and_page_spanning_clamp() {
    let mut bytes = vec![b'x'; PAGE_BYTES as usize - 2];
    bytes.extend_from_slice("ab\r\n😀cd".as_bytes());
    bytes.extend_from_slice(&[b'y'; 64]);
    let (_dir, mut file) = paged(&bytes);

    let lit = file
        .find_all_with_progress("ab\ncd", search_opts(false, false), 10, || false, |_, _| {})
        .unwrap();
    assert_eq!(lit.total, 0);

    let lit_hit = file
        .find_all_with_progress(
            "ab\n😀cd",
            search_opts(false, false),
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(lit_hit.total, 1);
    let m = &lit_hit.matches[0];
    assert_eq!(m.offset, PAGE_BYTES - 2);
    assert_eq!(m.byte_len, "ab\r\n😀cd".len());
    // "ab\n😀cd" in UTF-16: 2 + 1 + 2 + 2 = 7 code units.
    assert_eq!(m.utf16_len, 7);

    let re_hit = file
        .find_all_with_progress(
            r"ab\n😀c+",
            search_opts(true, false),
            10,
            || false,
            |_, _| {},
        )
        .unwrap();
    assert_eq!(re_hit.total, 1);
    assert_eq!(re_hit.matches[0].byte_len, "ab\r\n😀c".len());
    assert_eq!(re_hit.matches[0].utf16_len, 6);

    // Page-spanning match starting inside page 0 clamps its end to page.end instead of None.
    let page0 = file.page(0).unwrap();
    let clamped = file
        .map_raw_range_to_utf16(&page0, m.offset, m.byte_len)
        .unwrap()
        .expect("page-spanning match must clamp to page end");
    let page_u16_len = page0.text.encode_utf16().count() as i32;
    assert_eq!(clamped.1, page_u16_len);
    assert!(clamped.0 < clamped.1);
    // Match starting strictly past page.end still returns None.
    assert_eq!(
        file.map_raw_range_to_utf16(&page0, page0.end + 1, 2)
            .unwrap(),
        None
    );
}
