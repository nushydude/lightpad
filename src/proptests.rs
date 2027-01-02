//! Deterministic property-based tests (BL-146) covering core invariants across codecs,
//! search, diff, syntax highlighting, Markdown preview, multi-cursor editing, and exact undo.

use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed};

fn cfg(cases: u32) -> Config {
    Config {
        cases,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x1164_7EAD_2027_0146),
        ..Config::default()
    }
}

fn any_utf8_text() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            4 => any::<char>(),
            3 => prop::sample::select(vec![
                'a', 'b', 'Z', '0', '_', ' ', '\t', '\n', '\r', '\\', '"', '\'', '/', '*',
                '<', '>', '&', ';', ':', '{', '}', '[', ']', '(', ')', '#', '`', '~', '|',
                '-', '+', '=', '.', ',', '!', '?', '$', '@', '^', '%',
                '\u{00A0}', '\u{00E9}', '\u{2014}', '\u{2026}', '\u{2028}', '\u{2029}',
                '\u{65E5}', '\u{1F600}', '\u{1F504}', '\u{FEFF}', '\u{FFFD}', '\x07', '\0',
            ]),
        ],
        0..80,
    )
    .prop_map(|chars| chars.into_iter().collect())
}

fn non_nul_text() -> impl Strategy<Value = String> {
    any_utf8_text().prop_map(|s| s.replace('\0', ""))
}

fn single_byte_safe_text(win1252: bool) -> impl Strategy<Value = String> {
    let pool: Vec<char> = if win1252 {
        (1u8..=0x7f)
            .chain(0xa0..=0xff)
            .map(char::from)
            .chain([
                '\u{20AC}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
                '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{017D}', '\u{2018}',
                '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}',
                '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{017E}', '\u{0178}', '\n', '\r',
            ])
            .collect()
    } else {
        (1u8..=0x7f)
            .chain(0xa0..=0xff)
            .map(char::from)
            .chain(['\n', '\r'])
            .collect()
    };
    prop::collection::vec(prop::sample::select(pool), 0..80)
        .prop_map(|chars| chars.into_iter().collect())
}

mod codec {
    use super::*;
    use crate::document::{
        Encoding, Eol, FileFormat, Opened, count_text_stats, count_unrepresentable_chars, open,
        open_paged, open_with_encoding, probe_open_failure, save,
    };
    use crate::search::normalize_newlines;

    fn eol_strategy() -> impl Strategy<Value = Eol> {
        prop::sample::select(Eol::ALL.to_vec())
    }

    fn encoding_strategy() -> impl Strategy<Value = Encoding> {
        prop::sample::select(Encoding::ALL.to_vec())
    }

    fn unicode_encoding_strategy() -> impl Strategy<Value = Encoding> {
        prop::sample::select(vec![
            Encoding::Utf8,
            Encoding::Utf8Bom,
            Encoding::Utf16Le,
            Encoding::Utf16Be,
        ])
    }

    fn arbitrary_bytes_strategy() -> impl Strategy<Value = Vec<u8>> {
        let prefix = prop_oneof![
            3 => Just(Vec::new()),
            1 => Just(vec![0xEF, 0xBB, 0xBF]),
            1 => Just(vec![0xFF, 0xFE]),
            1 => Just(vec![0xFE, 0xFF]),
            1 => Just(b"<?xml version=\"1.0\" encoding=\"windows-1252\"?>".to_vec()),
            1 => Just(b"@charset \"iso-8859-1\";".to_vec()),
            1 => Just(b"<!doctype html><meta charset=windows-1252>".to_vec()),
            1 => Just(vec![0xEF]),
            1 => Just(vec![0xFF]),
            1 => Just(vec![0xFE]),
        ];
        (prefix, prop::collection::vec(any::<u8>(), 0..160)).prop_map(|(mut p, tail)| {
            p.extend_from_slice(&tail);
            p
        })
    }

    proptest! {
        #![proptest_config(cfg(48))]

        #[test]
        fn utf8_and_utf16_save_open_roundtrip(
            text in non_nul_text(),
            enc in unicode_encoding_strategy(),
            eol in eol_strategy(),
        ) {
            // Plain UTF-8 starting with U+FEFF encodes as EF BB BF, which open() intentionally
            // detects and strips as a UTF-8 BOM. Strip leading U+FEFF for the plain-UTF-8 case.
            let text = if enc == Encoding::Utf8 {
                text.trim_start_matches('\u{FEFF}').to_string()
            } else {
                text
            };
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("roundtrip.txt");
            let fmt = FileFormat::new(enc, eol);
            save(&path, &text, fmt, None).unwrap();

            let opened = open(&path).unwrap();
            let Opened::Text { text: got, format, .. } = opened else {
                panic!("expected Opened::Text");
            };
            let expected = normalize_newlines(&text);
            prop_assert_eq!(&got, &expected);
            prop_assert_eq!(format.encoding(), enc);
            if expected.contains('\n') {
                prop_assert_eq!(format.eol(), eol);
                prop_assert!(!format.mixed_eol());
            }
            prop_assert_eq!(count_unrepresentable_chars(&text, enc), 0);
        }

        #[test]
        fn win1252_save_open_roundtrip(
            text in single_byte_safe_text(true),
            eol in eol_strategy(),
        ) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("cp1252.txt");
            let enc = Encoding::Windows1252;
            prop_assert_eq!(count_unrepresentable_chars(&text, enc), 0);
            save(&path, &text, FileFormat::new(enc, eol), None).unwrap();
            let opened = open_with_encoding(&path, Some(enc), || false, |_, _| {}).unwrap();
            let Opened::Text { text: got, format, .. } = opened else {
                panic!("expected Opened::Text");
            };
            let expected = normalize_newlines(&text);
            prop_assert_eq!(&got, &expected);
            prop_assert_eq!(format.encoding(), enc);
            if expected.contains('\n') {
                prop_assert_eq!(format.eol(), eol);
            }
        }

        #[test]
        fn latin1_save_open_roundtrip(
            text in single_byte_safe_text(false),
            eol in eol_strategy(),
        ) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("latin1.txt");
            let enc = Encoding::Latin1;
            prop_assert_eq!(count_unrepresentable_chars(&text, enc), 0);
            save(&path, &text, FileFormat::new(enc, eol), None).unwrap();
            let opened = open_with_encoding(&path, Some(enc), || false, |_, _| {}).unwrap();
            let Opened::Text { text: got, format, .. } = opened else {
                panic!("expected Opened::Text");
            };
            let expected = normalize_newlines(&text);
            prop_assert_eq!(&got, &expected);
            prop_assert_eq!(format.encoding(), enc);
            if expected.contains('\n') {
                prop_assert_eq!(format.eol(), eol);
            }
        }

        #[test]
        fn arbitrary_bytes_open_and_probe_never_panic(
            bytes in arbitrary_bytes_strategy(),
            enc in encoding_strategy(),
        ) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("fuzz.bin");
            std::fs::write(&path, &bytes).unwrap();

            if let Ok(Opened::Text { text, .. }) = open(&path) {
                prop_assert!(!text.contains('\0'));
                prop_assert!(!text.contains('\r'));
            }
            if let Ok(Opened::Text { text, .. }) =
                open_with_encoding(&path, Some(enc), || false, |_, _| {})
            {
                prop_assert!(!text.contains('\0'));
                prop_assert!(!text.contains('\r'));
            }
            let _ = open_paged(&path, None, || false, |_, _| {});
            let _ = open_paged(&path, Some(enc), || false, |_, _| {});
            let _ = probe_open_failure(&path);
        }

        #[test]
        fn count_text_stats_invariants(text in any_utf8_text()) {
            let stats = count_text_stats(&text);
            if text.is_empty() {
                prop_assert_eq!(stats.words, 0);
                prop_assert_eq!(stats.chars, 0);
                prop_assert_eq!(stats.utf16_units, 0);
                prop_assert_eq!(stats.lines, 0);
                prop_assert_eq!(stats.non_whitespace_chars, 0);
            } else {
                prop_assert_eq!(stats.chars, text.chars().count());
                prop_assert_eq!(stats.utf16_units, text.encode_utf16().count());
                prop_assert!(stats.non_whitespace_chars <= stats.chars);
                prop_assert!(stats.words <= stats.non_whitespace_chars);
                prop_assert!(stats.lines >= 1);
            }
        }
    }
}

mod search {
    use super::*;
    use crate::search::{
        CompiledQuery, SearchOptions, Utf16Cursor, byte_to_utf16, floor_char_boundary,
        is_whole_word_match, normalize_newlines, to_crlf, utf16_to_byte,
    };

    fn search_text() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                3 => prop::sample::select(vec![
                    'a', 'A', 'b', 'B', '0', '_', ' ', '\t', '\n', '\r', '.', '-', '/',
                    'é', 'É', 'ß', '日', '😀',
                ]),
                1 => any::<char>(),
            ],
            0..96,
        )
        .prop_map(|v| v.into_iter().collect())
    }

    fn safe_regex_pattern() -> impl Strategy<Value = &'static str> {
        prop::sample::select(vec![
            "a",
            "a+",
            "a*",
            "ab|ba",
            "[a-zA-Z0-9_]+",
            r"\w+",
            r"\b[a-z]+\b",
            "^a",
            "a$",
            "(?m)^",
            "(?m)$",
            r"\A",
            r"\z",
            ".*?",
            "(a)(b)?",
            "😀+",
            "é",
        ])
    }

    fn check_bounded_invariants(
        query: &CompiledQuery,
        text: &str,
        raw_s: usize,
        raw_e: usize,
        max_retained: usize,
        whole_word: bool,
    ) -> Result<(), TestCaseError> {
        let s = floor_char_boundary(text, raw_s);
        let e = floor_char_boundary(text, raw_e).max(s);
        let res = query.find_all_bounded_in_range(text, s, e, max_retained);
        prop_assert_eq!(res.matches.len(), res.total.min(max_retained));
        prop_assert_eq!(res.truncated, res.total > res.matches.len());

        let mut prev_end = s;
        for m in &res.matches {
            prop_assert!(m.byte_start >= s && m.byte_start <= m.byte_end && m.byte_end <= e);
            prop_assert!(text.is_char_boundary(m.byte_start));
            prop_assert!(text.is_char_boundary(m.byte_end));
            prop_assert!(m.byte_start >= prev_end);
            prop_assert!(query.matches_range_in_bounds(text, e, *m));
            if whole_word && m.byte_start < m.byte_end {
                prop_assert!(is_whole_word_match(text, m.byte_start, m.byte_end));
            }
            prev_end = m.byte_end;
        }
        Ok(())
    }

    proptest! {
        #![proptest_config(cfg(96))]

        #[test]
        fn literal_find_all_bounded_in_range_invariants(
            text in search_text(),
            needle in search_text().prop_filter("non-empty", |s| !s.is_empty()),
            raw_s in 0usize..128,
            raw_e in 0usize..128,
            max_retained in 0usize..20,
            match_case in any::<bool>(),
            whole_word in any::<bool>(),
        ) {
            let opts = SearchOptions { match_case, regex: false, whole_word };
            let query = CompiledQuery::compile(&needle, opts).unwrap();
            check_bounded_invariants(&query, &text, raw_s, raw_e, max_retained, whole_word)?;
        }

        #[test]
        fn regex_find_all_bounded_in_range_invariants(
            text in search_text(),
            pattern in safe_regex_pattern(),
            raw_s in 0usize..128,
            raw_e in 0usize..128,
            max_retained in 0usize..20,
            match_case in any::<bool>(),
            whole_word in any::<bool>(),
        ) {
            let opts = SearchOptions { match_case, regex: true, whole_word };
            let query = CompiledQuery::compile(pattern, opts).unwrap();
            check_bounded_invariants(&query, &text, raw_s, raw_e, max_retained, whole_word)?;
        }

        #[test]
        fn replace_all_bounded_respects_limit_and_range(
            text in search_text(),
            needle in prop::sample::select(vec!["a", "ab", " ", "é", "😀"]),
            replacement in prop::sample::select(vec!["", "x", "long_replacement", "🚀\n$1"]),
            raw_s in 0usize..128,
            raw_e in 0usize..128,
            limit in 0usize..160,
            match_case in any::<bool>(),
        ) {
            let opts = SearchOptions { match_case, regex: false, whole_word: false };
            let query = CompiledQuery::compile(needle, opts).unwrap();
            let s = floor_char_boundary(&text, raw_s);
            let e = floor_char_boundary(&text, raw_e).max(s);
            let expected_count = query.find_all_bounded_in_range(&text, s, e, 0).total;

            match query.replace_all_bounded_in_range(&text, s, e, replacement, limit) {
                Ok((count, out, new_end)) => {
                    prop_assert_eq!(count, expected_count);
                    prop_assert!(out.encode_utf16().count() <= limit);
                    prop_assert!(out.is_char_boundary(new_end));
                    prop_assert_eq!(&out[..s], &text[..s]);
                    prop_assert_eq!(&out[new_end..], &text[e..]);
                    if count == 0 {
                        prop_assert_eq!(out, text);
                        prop_assert_eq!(new_end, e);
                    }
                }
                Err(err) => {
                    prop_assert_eq!(err.limit_utf16, limit);
                }
            }
        }

        #[test]
        fn utf16_cursor_and_newline_helpers_invariants(
            text in any_utf8_text(),
            offsets in prop::collection::vec(0usize..160, 0..16),
            u16_offsets in prop::collection::vec(-5i32..160, 0..16),
        ) {
            let mut cursor = Utf16Cursor::new(&text);
            for off in offsets {
                let got = cursor.advance_to(off);
                let expected = byte_to_utf16(&text, off);
                prop_assert_eq!(got, expected);
            }
            for u16_off in u16_offsets {
                let byte = utf16_to_byte(&text, u16_off);
                prop_assert!(byte <= text.len());
                prop_assert!(text.is_char_boundary(byte));
            }

            let lf = normalize_newlines(&text);
            prop_assert!(!lf.contains('\r'));
            prop_assert_eq!(normalize_newlines(&lf), lf.clone());

            let crlf = to_crlf(&lf);
            let bytes = crlf.as_bytes();
            for (i, &b) in bytes.iter().enumerate() {
                if b == b'\r' {
                    prop_assert_eq!(bytes.get(i + 1), Some(&b'\n'));
                } else if b == b'\n' {
                    prop_assert!(i > 0 && bytes[i - 1] == b'\r');
                }
            }
            prop_assert_eq!(normalize_newlines(&crlf), lf);
        }
    }
}

mod diff {
    use super::*;
    use crate::diff::{DiffKind, DiffSummary, diff_lines, diff_units};

    fn line_vec(alphabet: usize, max_len: usize) -> impl Strategy<Value = Vec<String>> {
        prop::collection::vec((0..alphabet).prop_map(|i| format!("L{i}")), 0..max_len)
    }

    fn split_lines(text: &str) -> Vec<String> {
        if text.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut start = 0;
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\r' {
                out.push(text[start..i].to_owned());
                i += if bytes.get(i + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                };
                start = i;
            } else if bytes[i] == b'\n' {
                out.push(text[start..i].to_owned());
                i += 1;
                start = i;
            } else {
                i += 1;
            }
        }
        out.push(text[start..].to_owned());
        out
    }

    fn assert_summary_invariants(
        res: &DiffSummary,
        left: &[String],
        right: &[String],
    ) -> Result<(), TestCaseError> {
        let mut rebuilt = Vec::new();
        let mut at = 0usize;
        let mut total_left = 0usize;
        let mut total_right = 0usize;

        for hunk in &res.hunks {
            prop_assert!(hunk.left_len > 0 || hunk.right_len > 0);
            prop_assert!(hunk.left_line >= 1 && hunk.left_line <= left.len().max(1));
            prop_assert!(hunk.right_line >= 1 && hunk.right_line <= right.len().max(1));
            let expected_kind = match (hunk.left_len, hunk.right_len) {
                (_, 0) => DiffKind::Removed,
                (0, _) => DiffKind::Added,
                _ => DiffKind::Changed,
            };
            prop_assert_eq!(hunk.kind, expected_kind);

            let start = if hunk.left_len > 0 {
                hunk.left_line - 1
            } else {
                at + (hunk.right_line - 1 - rebuilt.len())
            };
            prop_assert!(start >= at && start <= left.len());
            rebuilt.extend_from_slice(&left[at..start]);
            if hunk.right_len > 0 {
                prop_assert_eq!(rebuilt.len(), hunk.right_line - 1);
            }
            prop_assert!(rebuilt.len() + hunk.right_len <= right.len());
            rebuilt.extend_from_slice(&right[rebuilt.len()..rebuilt.len() + hunk.right_len]);
            at = start + hunk.left_len;
            total_left += hunk.left_len;
            total_right += hunk.right_len;
        }
        rebuilt.extend_from_slice(&left[at..]);
        prop_assert_eq!(rebuilt, right);
        prop_assert_eq!(res.changed_lines + res.removed_lines, total_left);
        prop_assert_eq!(res.changed_lines + res.added_lines, total_right);

        let [left_bands, right_bands] = res.bands();
        for (bands, expected_total) in [(&left_bands, total_left), (&right_bands, total_right)] {
            let mut sum = 0usize;
            let mut prev_end = 1usize;
            for band in bands {
                prop_assert!(band.start >= prev_end && band.start < band.end);
                sum += band.end - band.start;
                prev_end = band.end;
            }
            prop_assert_eq!(sum, expected_total);
        }
        Ok(())
    }

    proptest! {
        #![proptest_config(cfg(96))]

        #[test]
        fn identical_units_are_empty(units in prop::collection::vec(any::<u16>(), 0..128)) {
            let res = diff_units(&units, &units);
            prop_assert!(res.is_identical());
            prop_assert_eq!(res.added_lines, 0);
            prop_assert_eq!(res.removed_lines, 0);
            prop_assert_eq!(res.changed_lines, 0);
        }

        #[test]
        fn diff_lines_reconstructs_target_and_counts_match(
            left in line_vec(4, 32),
            right in line_vec(4, 32),
        ) {
            let l_text = left.join("\n");
            let r_text = right.join("\n");
            let res = diff_lines(&l_text, &r_text);
            let l_lines = split_lines(&l_text);
            let r_lines = split_lines(&r_text);
            assert_summary_invariants(&res, &l_lines, &r_lines)?;
        }

        #[test]
        fn diff_units_arbitrary_utf16_no_panic_and_valid_counts(
            left in prop::collection::vec(
                prop_oneof![
                    4 => prop::sample::select(vec![b'a' as u16, b'b' as u16, b'\n' as u16, b'\r' as u16, 0xD83D, 0xDE00]),
                    1 => any::<u16>(),
                ],
                0..64,
            ),
            right in prop::collection::vec(
                prop_oneof![
                    4 => prop::sample::select(vec![b'a' as u16, b'b' as u16, b'\n' as u16, b'\r' as u16, 0xD83D, 0xDE00]),
                    1 => any::<u16>(),
                ],
                0..64,
            ),
        ) {
            let res = diff_units(&left, &right);
            let sum_left: usize = res.hunks.iter().map(|h| h.left_len).sum();
            let sum_right: usize = res.hunks.iter().map(|h| h.right_len).sum();
            prop_assert_eq!(res.changed_lines + res.removed_lines, sum_left);
            prop_assert_eq!(res.changed_lines + res.added_lines, sum_right);
        }
    }

    proptest! {
        #![proptest_config(cfg(8))]

        #[test]
        fn heavy_fallback_with_common_prefix_suffix_reconstructs_target(
            prefix_len in 0usize..12,
            suffix_len in 0usize..12,
            include_anchor in any::<bool>(),
            extra_right in 0usize..20,
        ) {
            let mut left = Vec::new();
            let mut right = Vec::new();
            for i in 0..prefix_len {
                let s = format!("pre_{i}");
                left.push(s.clone());
                right.push(s);
            }
            for i in 0..1_100 {
                left.push(format!("a_{}", i % 5));
                if include_anchor && i == 550 {
                    left.push("UNIQUE_ANCHOR".to_owned());
                    right.push("UNIQUE_ANCHOR".to_owned());
                }
                right.push(format!("b_{}", i % 5));
            }
            for i in 0..extra_right {
                right.push(format!("extra_{i}"));
            }
            for i in 0..suffix_len {
                let s = format!("suf_{i}");
                left.push(s.clone());
                right.push(s);
            }
            let res = diff_lines(&left.join("\n"), &right.join("\n"));
            assert_summary_invariants(&res, &left, &right)?;
        }
    }
}

mod highlight {
    use super::*;
    use crate::document::Language;
    use crate::highlight::tokenize;

    const ALL_LANGUAGES: [Language; 15] = [
        Language::Plain,
        Language::Markdown,
        Language::Json,
        Language::Jsonc,
        Language::Xml,
        Language::Html,
        Language::Css,
        Language::JavaScript,
        Language::TypeScript,
        Language::Rust,
        Language::Python,
        Language::Toml,
        Language::Yaml,
        Language::Shell,
        Language::Sql,
    ];

    fn code_text() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop_oneof![
                3 => prop::sample::select(vec![
                    "fn ", "let ", "pub ", "true", "false", "null", "0x1f", "123e-4",
                    "\"str\\\"", "'a'", "'life", "`tmpl`", "// c\n", "/* b */", "# h\n",
                    "-- s\n", "<!--x-->", "<![CDATA[y]]>", "<tag a=\"1\"/>", "&amp;",
                    "#[attr]", "$VAR", "${X}", "@media", "#fff", "a: 1,", "{", "}", "[", "]",
                    "(", ")", "\n", " ", "😀", "é", "日", "\\", "\0",
                ]),
                1 => Just(""),
            ],
            0..40,
        )
        .prop_map(|parts| parts.concat())
    }

    fn utf16_char_boundaries(text: &str) -> Vec<bool> {
        let len = text.encode_utf16().count();
        let mut ok = vec![false; len + 1];
        let mut pos = 0usize;
        ok[0] = true;
        for ch in text.chars() {
            pos += ch.len_utf16();
            ok[pos] = true;
        }
        ok
    }

    proptest! {
        #![proptest_config(cfg(48))]

        #[test]
        fn all_languages_span_invariants(
            text in code_text(),
            dark in any::<bool>(),
        ) {
            let boundaries = utf16_char_boundaries(&text);
            let utf16_len = boundaries.len() - 1;
            for lang in ALL_LANGUAGES {
                let spans = tokenize(lang, &text, dark);
                if lang == Language::Plain || text.is_empty() {
                    prop_assert!(spans.is_empty());
                    continue;
                }
                let mut prev_end = 0i32;
                for span in spans {
                    prop_assert!(span.start_u16 >= prev_end);
                    prop_assert!(span.start_u16 < span.end_u16);
                    prop_assert!((span.end_u16 as usize) <= utf16_len);
                    prop_assert!(boundaries[span.start_u16 as usize]);
                    prop_assert!(boundaries[span.end_u16 as usize]);
                    prev_end = span.end_u16;
                }
            }
        }
    }
}

mod markdown_preview {
    use super::*;
    use crate::markdown_preview::{RenderOptions, render};

    fn markdown_text() -> impl Strategy<Value = String> {
        prop::collection::vec(
            prop::sample::select(vec![
                "# Title\n",
                "## Section é 😀\n",
                "### `code`\n",
                "> quote\n",
                "> # Heading in quote\n",
                "> > nested\n",
                "- item\n",
                "- [x] done\n",
                "- [ ] todo\n",
                "1. first\n",
                "| A | B |\n|---|:-:|\n| 1 | `x` |\n",
                "| [![img](https://e.test/i.png)](https://e.test/l) | v |\n",
                "[link](https://example.com/a)\n",
                "[frag](#section-é-😀)\n",
                "```rs\n\tlet x = \"😀\";\n```\n",
                "---\n",
                "plain **bold** *em* ~~del~~ `c\\{}\\t\\x01`\n",
                "line with \\ {braces} & 日本語\n",
                "<br>\n",
                "<div>html</div>\n",
                "\n",
            ]),
            0..20,
        )
        .prop_map(|parts| parts.concat())
    }

    /// Walks the emitted RTF stream checking brace balance and counting UTF-16 `cp` units
    /// emitted by `markdown_preview::Writer`.
    fn inspect_rtf(rtf: &str) -> Result<u32, String> {
        let bytes = rtf.as_bytes();
        let mut i = 0usize;
        let mut depth = 0i32;
        let mut skip_depth: Option<i32> = None;
        let mut cp = 0u32;

        while i < bytes.len() {
            match bytes[i] {
                b'{' => {
                    depth += 1;
                    i += 1;
                    if skip_depth.is_none()
                        && (bytes[i..].starts_with(b"\\fonttbl")
                            || bytes[i..].starts_with(b"\\colortbl"))
                    {
                        skip_depth = Some(depth);
                    }
                }
                b'}' => {
                    if skip_depth == Some(depth) {
                        skip_depth = None;
                    }
                    depth -= 1;
                    if depth < 0 {
                        return Err("negative brace depth".into());
                    }
                    i += 1;
                }
                b'\\' => {
                    i += 1;
                    if i >= bytes.len() {
                        return Err("trailing backslash".into());
                    }
                    let ch = bytes[i];
                    if matches!(ch, b'\\' | b'{' | b'}' | b'~') {
                        if skip_depth.is_none() {
                            cp += 1;
                        }
                        i += 1;
                        continue;
                    }
                    if ch.is_ascii_alphabetic() {
                        let start = i;
                        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                            i += 1;
                        }
                        let word = &bytes[start..i];
                        // Optional signed numeric parameter.
                        if i < bytes.len() && bytes[i] == b'-' {
                            i += 1;
                        }
                        while i < bytes.len() && bytes[i].is_ascii_digit() {
                            i += 1;
                        }
                        // Consume single space delimiter (except after \uN? where '?' follows).
                        if word == b"u" {
                            if bytes.get(i) == Some(&b'?') {
                                i += 1;
                            }
                            if skip_depth.is_none() {
                                cp += 1;
                            }
                        } else {
                            if bytes.get(i) == Some(&b' ') {
                                i += 1;
                            }
                            if skip_depth.is_none() {
                                cp += match word {
                                    b"par" | b"line" | b"tab" | b"cell" => 1,
                                    b"trowd" | b"row" => 2,
                                    _ => 0,
                                };
                            }
                        }
                    } else {
                        i += 1;
                    }
                }
                _ => {
                    if skip_depth.is_none() {
                        cp += 1;
                    }
                    i += 1;
                }
            }
        }
        if depth != 0 {
            return Err(format!("unbalanced braces: final depth {depth}"));
        }
        Ok(cp)
    }

    proptest! {
        #![proptest_config(cfg(64))]

        #[test]
        fn cp_and_rtf_invariants(
            source in markdown_text(),
            dark in any::<bool>(),
            content_twips in 1000i32..20000,
            base_half_pts in 8i32..60,
        ) {
            let opts = RenderOptions { dark, content_twips, base_half_pts };
            let out = render(&source, opts);

            let has_header = out.rtf.starts_with("{\\rtf1\\ansi\\ansicpg1252\\deff0\\uc1");
            let ends_brace = out.rtf.ends_with('}');
            prop_assert!(has_header);
            prop_assert!(ends_brace);
            let total_cp = inspect_rtf(&out.rtf).map_err(TestCaseError::fail)?;

            if !source.trim().is_empty() {
                let src_u16 = source.encode_utf16().count() as u32;
                prop_assert!(!out.anchors.is_empty());
                prop_assert!(out.anchors.first().is_some_and(|a| a.source <= src_u16));
                prop_assert_eq!(out.anchors.last().map(|a| a.source), Some(src_u16));
                for a in &out.anchors {
                    prop_assert!(a.preview <= total_cp);
                }
                for w in out.anchors.windows(2) {
                    prop_assert!(w[0].source < w[1].source);
                    prop_assert!(w[0].preview <= w[1].preview);
                }
            }

            for link in &out.links {
                prop_assert!(link.start < link.end);
                prop_assert!(link.end <= total_cp);
                prop_assert!(!link.url.is_empty());
                prop_assert!(out.link_at(link.start).is_some());
            }

            for heading in &out.headings {
                prop_assert!(heading.preview <= total_cp);
                if !heading.slug.is_empty() {
                    prop_assert!(out.heading_offset(&heading.slug).is_some());
                }
            }
        }
    }
}

mod multi_cursor {
    use super::*;
    use crate::multi_cursor::{
        Cursors, Sel, apply_ops, box_select, line_and_visual_col, split_paste,
    };

    fn utf16_doc() -> impl Strategy<Value = Vec<u16>> {
        prop::collection::vec(
            prop_oneof![
                5 => prop::sample::select(vec![
                    b'a' as u16, b'A' as u16, b'b' as u16, b'_' as u16, b'0' as u16,
                    b' ' as u16, b'\t' as u16, b'\r' as u16, b'.' as u16,
                ]),
                1 => Just(0xD83D),
                1 => Just(0xDE00),
            ],
            0..64,
        )
    }

    #[derive(Clone, Debug)]
    enum CursorAction {
        AddNext,
        Skip,
        SelectAll,
        UndoLast,
        Collapse,
        AddVertical(bool),
        MoveHoriz {
            forward: bool,
            word: bool,
            extend: bool,
        },
        HomeEnd {
            end: bool,
            extend: bool,
        },
        Normalize,
    }

    fn cursor_action() -> impl Strategy<Value = CursorAction> {
        prop_oneof![
            Just(CursorAction::AddNext),
            Just(CursorAction::Skip),
            Just(CursorAction::SelectAll),
            Just(CursorAction::UndoLast),
            Just(CursorAction::Collapse),
            any::<bool>().prop_map(CursorAction::AddVertical),
            (any::<bool>(), any::<bool>(), any::<bool>()).prop_map(|(forward, word, extend)| {
                CursorAction::MoveHoriz {
                    forward,
                    word,
                    extend,
                }
            }),
            (any::<bool>(), any::<bool>())
                .prop_map(|(end, extend)| CursorAction::HomeEnd { end, extend }),
            Just(CursorAction::Normalize),
        ]
    }

    fn assert_disjoint_in_bounds(c: &Cursors, len: usize) -> Result<(), TestCaseError> {
        prop_assert!(!c.sels.is_empty());
        for sel in &c.sels {
            prop_assert!(sel.start() <= sel.end());
            prop_assert!(sel.end() <= len);
        }
        let sorted = c.sorted();
        for w in sorted.windows(2) {
            prop_assert!(w[0].end() <= w[1].start());
            if w[0].end() == w[1].start() {
                prop_assert!(!w[0].is_empty() && !w[1].is_empty());
            }
        }
        Ok(())
    }

    proptest! {
        #![proptest_config(cfg(96))]

        #[test]
        fn cursor_navigation_maintains_bounds_and_disjointness(
            text in utf16_doc(),
            init_a in 0usize..80,
            init_b in 0usize..80,
            actions in prop::collection::vec(cursor_action(), 0..24),
        ) {
            let len = text.len();
            let mut c = Cursors::single(Sel::range(init_a.min(len), init_b.min(len)));
            for action in actions {
                match action {
                    CursorAction::AddNext => { c.add_next(&text); }
                    CursorAction::Skip => { c.skip(&text); }
                    CursorAction::SelectAll => { c.select_all(&text); }
                    CursorAction::UndoLast => { c.undo_last(); }
                    CursorAction::Collapse => { c.collapse(); }
                    CursorAction::AddVertical(up) => { c.add_cursor_vertical(&text, up); }
                    CursorAction::MoveHoriz { forward, word, extend } => {
                        c.move_horizontal(&text, forward, word, extend);
                    }
                    CursorAction::HomeEnd { end, extend } => {
                        c.move_home_end(&text, end, extend);
                    }
                    CursorAction::Normalize => { c.normalize(); }
                }
                assert_disjoint_in_bounds(&c, len)?;
            }
        }

        #[test]
        fn edit_ops_and_box_select_stay_in_bounds(
            text in utf16_doc(),
            l0 in 0usize..12,
            c0 in 0usize..24,
            l1 in 0usize..12,
            c1 in 0usize..24,
            tab_width in 0usize..8,
            ins in prop::collection::vec(Just(b'x' as u16), 0..4),
        ) {
            let mut c = box_select(&text, l0, c0, l1, c1, tab_width);
            assert_disjoint_in_bounds(&c, text.len())?;

            let _ = line_and_visual_col(&text, c0, tab_width);
            let _ = split_paste(&text, c.sels.len());

            let ops = c.insert(&ins);
            let mut prev_end = 0usize;
            for op in &ops {
                prop_assert!(op.start >= prev_end);
                prop_assert!(op.start <= op.end && op.end <= text.len());
                prev_end = op.end;
            }
            let updated = apply_ops(&text, &ops);
            assert_disjoint_in_bounds(&c, updated.len())?;

            let mut c2 = box_select(&updated, l0, c0, l1, c1, tab_width);
            let del_ops = c2.backspace(&updated, false);
            let after_del = apply_ops(&updated, &del_ops);
            assert_disjoint_in_bounds(&c2, after_del.len())?;

            let mut c3 = box_select(&after_del, l0, c0, l1, c1, tab_width);
            let nl_ops = c3.insert_newline_with_indent(&after_del);
            let after_nl = apply_ops(&after_del, &nl_ops);
            assert_disjoint_in_bounds(&c3, after_nl.len())?;
        }
    }
}

mod edit_history {
    use super::*;
    use crate::edit_history::{EditKind, History};

    fn buf() -> impl Strategy<Value = Vec<u16>> {
        prop::collection::vec(
            prop::sample::select(vec![
                b'a' as u16,
                b'b' as u16,
                b'c' as u16,
                b'\r' as u16,
                0xD83D,
                0xDE00,
            ]),
            0..24,
        )
    }

    fn edit_kind() -> impl Strategy<Value = EditKind> {
        prop::sample::select(vec![
            EditKind::Typing,
            EditKind::Composing,
            EditKind::Command,
        ])
    }

    proptest! {
        #![proptest_config(cfg(96))]

        #[test]
        fn apply_undo_redo_identity_and_change_soundness(
            initial in buf(),
            edits in prop::collection::vec((buf(), -10i32..40, -10i32..40, edit_kind(), any::<bool>()), 0..24),
        ) {
            let mut history = History::new(initial.clone());
            let mut expected_latest = initial.clone();

            for (next, before, after, kind, seal_after) in edits {
                history.record(next.clone(), before, after, kind);
                if seal_after {
                    history.seal();
                }
                expected_latest = next;
                prop_assert_eq!(history.text(), expected_latest.as_slice());
            }

            let mut forward_texts = vec![history.text().to_vec()];
            let mut forward_carets = Vec::new();
            let mut undo_carets = Vec::new();

            while let Some(snap) = history.undo() {
                let prev = forward_texts.last().unwrap();
                let mut applied = prev.clone();
                let s = snap.change.start as usize;
                let oe = snap.change.old_end as usize;
                let ne = snap.change.new_end as usize;
                prop_assert!(s <= oe && oe <= applied.len());
                prop_assert!(s <= ne && ne <= snap.text.len());
                applied.splice(s..oe, snap.text[s..ne].iter().copied());
                prop_assert_eq!(&applied, &snap.text);
                prop_assert_eq!(history.text(), snap.text.as_slice());
                undo_carets.push(snap.caret);
                forward_texts.push(snap.text);
            }

            prop_assert!(!history.has_undo());
            prop_assert_eq!(forward_texts.last().unwrap(), &initial);

            let mut redo_steps = 0usize;
            while let Some(snap) = history.redo() {
                let prev = &forward_texts[forward_texts.len() - 1 - redo_steps];
                let mut applied = prev.clone();
                let s = snap.change.start as usize;
                let oe = snap.change.old_end as usize;
                let ne = snap.change.new_end as usize;
                prop_assert!(s <= oe && oe <= applied.len());
                prop_assert!(s <= ne && ne <= snap.text.len());
                applied.splice(s..oe, snap.text[s..ne].iter().copied());
                prop_assert_eq!(&applied, &snap.text);
                prop_assert_eq!(history.text(), snap.text.as_slice());
                let expected = &forward_texts[forward_texts.len() - 2 - redo_steps];
                prop_assert_eq!(&snap.text, expected);
                forward_carets.push(snap.caret);
                redo_steps += 1;
            }

            prop_assert!(!history.has_redo());
            prop_assert_eq!(redo_steps, undo_carets.len());
            prop_assert_eq!(history.text(), expected_latest.as_slice());

            if history.undo().is_some() {
                prop_assert!(history.has_redo());
                history.record(vec![b'z' as u16], 0, 1, EditKind::Command);
                prop_assert!(!history.has_redo());
            }
        }
    }
}
