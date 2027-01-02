use super::*;

#[test]
fn literal_multiline_block_search_and_replace() {
    let doc = "[\n  {\n    \"a\": 1\n  }\n]\n\n[\n  {\n    \"b\": 2\n  }\n]\n\n[\n  {\n    \"c\": 3\n  }\n]\n";
    let block = "  }\n]\n\n[\n  {";
    let replacement = "  },\n  {";
    let query = CompiledQuery::compile(
        block,
        SearchOptions {
            match_case: true,
            regex: false,
            whole_word: false,
        },
    )
    .unwrap();

    let hits = query.find_all(doc);
    assert_eq!(hits.len(), 2);
    assert_eq!(&doc[hits[0].byte_start..hits[0].byte_end], block);
    assert_eq!(&doc[hits[1].byte_start..hits[1].byte_end], block);

    let (count, replaced) = query.replace_all(doc, replacement);
    assert_eq!(count, 2);
    assert_eq!(
        replaced,
        "[\n  {\n    \"a\": 1\n  },\n  {\n    \"b\": 2\n  },\n  {\n    \"c\": 3\n  }\n]\n"
    );
}

#[test]
fn regex_search_multiline_and_capture_replace() {
    let doc = "item_1 = 100\nITEM_2 = 200\nitem_3 = 300\n";
    let query = CompiledQuery::compile(
        r"^(item)_(\d+)\s*=\s*(\d+)$",
        SearchOptions {
            match_case: false,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();

    let hits = query.find_all(doc);
    assert_eq!(hits.len(), 3);
    assert!(query.matches_range(doc, hits[1]));
    assert_eq!(
        query.expand_replacement(doc, hits[1], "$1[$2]: $3"),
        "ITEM[2]: 200"
    );

    let (count, replaced) = query.replace_all(doc, r"$1#$2\t->\t$3");
    assert_eq!(count, 3);
    assert_eq!(
        replaced,
        "item#1\t->\t100\nITEM#2\t->\t200\nitem#3\t->\t300\n"
    );
}

#[test]
fn regex_zero_length_and_invalid_pattern_are_safe() {
    let err = CompiledQuery::compile(
        r"(unclosed",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    );
    assert!(err.is_err());

    let q = CompiledQuery::compile(
        r"^",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    let hits = q.find_all("a\nb\nc");
    assert_eq!(hits.len(), 3);
}

#[test]
fn utf16_conversion_handles_emojis_and_newlines() {
    let text = "a😀\nb";
    assert_eq!(byte_to_utf16(text, 0), 0);
    assert_eq!(byte_to_utf16(text, 1), 1);
    assert_eq!(byte_to_utf16(text, 5), 3); // 😀 is 4 UTF-8 bytes, 2 UTF-16 units
    assert_eq!(byte_to_utf16(text, 6), 4);
    assert_eq!(utf16_to_byte(text, 3), 5);
    assert_eq!(utf16_to_byte(text, 4), 6);
}

#[test]
fn newline_normalization_and_crlf_roundtrip() {
    assert_eq!(normalize_newlines("a\r\nb\rc\nd"), "a\nb\nc\nd");
    assert_eq!(to_crlf("a\nb\r\nc"), "a\r\nb\r\nc");
}

#[test]
fn find_from_stays_anchored_and_wraps() {
    let doc = "alpha f fo foo bar";
    let opts = SearchOptions {
        match_case: true,
        regex: false,
        whole_word: false,
    };
    let anchor = 6; // byte index of "f" in "f fo foo"
    let q1 = CompiledQuery::compile("f", opts).unwrap();
    assert_eq!(
        q1.find_from(doc, anchor),
        Some((
            TextMatch {
                byte_start: 6,
                byte_end: 7
            },
            1,
            3
        ))
    );

    let q2 = CompiledQuery::compile("fo", opts).unwrap();
    assert_eq!(
        q2.find_from(doc, anchor),
        Some((
            TextMatch {
                byte_start: 8,
                byte_end: 10
            },
            1,
            2
        ))
    );

    let q3 = CompiledQuery::compile("foo", opts).unwrap();
    assert_eq!(
        q3.find_from(doc, anchor),
        Some((
            TextMatch {
                byte_start: 11,
                byte_end: 14
            },
            1,
            1
        ))
    );

    // Past the last match wraps around to the first match.
    assert_eq!(
        q1.find_from(doc, 15),
        Some((
            TextMatch {
                byte_start: 6,
                byte_end: 7
            },
            1,
            3
        ))
    );
}

#[test]
fn find_all_bounded_1mib_and_8mib_dense_matches() {
    let q = CompiledQuery::compile(
        "a",
        SearchOptions {
            match_case: true,
            regex: false,
            whole_word: false,
        },
    )
    .unwrap();

    let one_mib = "a".repeat(1024 * 1024);
    let bounded_1m = q.find_all_bounded(&one_mib, 2000);
    assert_eq!(bounded_1m.matches.len(), 2000);
    assert!(bounded_1m.matches.capacity() <= 2048);
    assert_eq!(bounded_1m.total, 1_048_576);
    assert!(bounded_1m.truncated);
    assert_eq!(
        bounded_1m.matches[0],
        TextMatch {
            byte_start: 0,
            byte_end: 1
        }
    );
    assert_eq!(
        bounded_1m.matches[1999],
        TextMatch {
            byte_start: 1999,
            byte_end: 2000
        }
    );

    let eight_mib = "a".repeat(8 * 1024 * 1024);
    let bounded_8m = q.find_all_bounded(&eight_mib, 2000);
    assert_eq!(bounded_8m.matches.len(), 2000);
    assert!(bounded_8m.matches.capacity() <= 2048);
    assert_eq!(bounded_8m.total, 8_388_608);
    assert!(bounded_8m.truncated);

    // Zero retention still counts exact total without allocation.
    let bounded_zero = q.find_all_bounded(&one_mib, 0);
    assert!(bounded_zero.matches.is_empty());
    assert_eq!(bounded_zero.matches.capacity(), 0);
    assert_eq!(bounded_zero.total, 1_048_576);
    assert!(bounded_zero.truncated);

    // Non-truncated case.
    let small = q.find_all_bounded("aba", 2000);
    assert_eq!(small.matches.len(), 2);
    assert_eq!(small.total, 2);
    assert!(!small.truncated);
}

#[test]
fn for_each_match_covers_all_modes_and_ascii_ci_fallback() {
    let text = "Alpha café ALPHA 😀 alpha";
    // Explicit ASCII CI fallback (ci_regex: None)
    let ascii_ci = CompiledQuery::Literal {
        needle: "alpha".to_owned(),
        match_case: false,
        whole_word: false,
        ci_regex: None,
    };
    let mut collected = Vec::new();
    ascii_ci.for_each_match(text, |m| {
        collected.push(m);
        true
    });
    assert_eq!(collected.len(), 3);
    assert_eq!(
        &text[collected[0].byte_start..collected[0].byte_end],
        "Alpha"
    );
    assert_eq!(
        &text[collected[1].byte_start..collected[1].byte_end],
        "ALPHA"
    );
    assert_eq!(
        &text[collected[2].byte_start..collected[2].byte_end],
        "alpha"
    );

    // Early stop after 2 matches
    let mut early = Vec::new();
    ascii_ci.for_each_match(text, |m| {
        early.push(m);
        early.len() < 2
    });
    assert_eq!(early.len(), 2);

    // Non-alpha first byte in ASCII CI fallback & multi-byte boundary safety
    let punct_ci = CompiledQuery::Literal {
        needle: "1a".to_owned(),
        match_case: false,
        whole_word: false,
        ci_regex: None,
    };
    assert_eq!(punct_ci.find_all("1A 1a 2a").len(), 2);

    // Compiled CI regex mode
    let ci_re = CompiledQuery::compile(
        "alpha",
        SearchOptions {
            match_case: false,
            regex: false,
            whole_word: false,
        },
    )
    .unwrap();
    assert_eq!(ci_re.find_all(text), collected);
}

#[test]
fn find_from_and_find_relative_wraparound_zero_length_and_unicode() {
    // Unicode + wraparound forward & backward
    let doc = "😀 alpha βeta 😀 alpha";
    let q = CompiledQuery::compile(
        "alpha",
        SearchOptions {
            match_case: true,
            regex: false,
            whole_word: false,
        },
    )
    .unwrap();
    let first_alpha = doc.find("alpha").unwrap();
    let second_alpha = doc.rfind("alpha").unwrap();

    assert_eq!(
        q.find_relative(doc, 0, 0, true),
        Some((
            TextMatch {
                byte_start: first_alpha,
                byte_end: first_alpha + 5,
            },
            1,
            2
        ))
    );
    // Forward from end of first match finds second match.
    assert_eq!(
        q.find_relative(doc, first_alpha, first_alpha + 5, true),
        Some((
            TextMatch {
                byte_start: second_alpha,
                byte_end: second_alpha + 5,
            },
            2,
            2
        ))
    );
    // Forward from end of second match wraps to first match.
    assert_eq!(
        q.find_relative(doc, second_alpha, second_alpha + 5, true),
        Some((
            TextMatch {
                byte_start: first_alpha,
                byte_end: first_alpha + 5,
            },
            1,
            2
        ))
    );
    // Backward from start wraps to last match.
    assert_eq!(
        q.find_relative(doc, first_alpha, first_alpha, false),
        Some((
            TextMatch {
                byte_start: second_alpha,
                byte_end: second_alpha + 5,
            },
            2,
            2
        ))
    );
    // Backward from second match finds first match.
    assert_eq!(
        q.find_relative(doc, second_alpha, second_alpha + 5, false),
        Some((
            TextMatch {
                byte_start: first_alpha,
                byte_end: first_alpha + 5,
            },
            1,
            2
        ))
    );

    // Zero-length regex (`^`) with Unicode lines
    let zq = CompiledQuery::compile(
        r"^",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    let zdoc = "😀\nβ\nc";
    let line2 = zdoc.find('β').unwrap();
    let line3 = zdoc.find('c').unwrap();
    assert_eq!(
        zq.find_from(zdoc, line2),
        Some((
            TextMatch {
                byte_start: line2,
                byte_end: line2,
            },
            2,
            3
        ))
    );
    // Forward relative at zero-length match skips current position and advances to line 3.
    assert_eq!(
        zq.find_relative(zdoc, line2, line2, true),
        Some((
            TextMatch {
                byte_start: line3,
                byte_end: line3,
            },
            3,
            3
        ))
    );
    // Forward relative from last zero-length match wraps to match 1.
    assert_eq!(
        zq.find_relative(zdoc, line3, line3, true),
        Some((
            TextMatch {
                byte_start: 0,
                byte_end: 0,
            },
            1,
            3
        ))
    );
}

#[test]
fn replace_all_bounded_enforces_limit_and_expands_regex_captures() {
    // Literal expansion exceeding small limit
    let lit = CompiledQuery::compile(
        "x",
        SearchOptions {
            match_case: true,
            regex: false,
            whole_word: false,
        },
    )
    .unwrap();
    let huge_rep = "y".repeat(1000);
    assert_eq!(
        lit.replace_all_bounded("x x", &huge_rep, 64),
        Err(ReplaceLimitError { limit_utf16: 64 })
    );
    // Surrogate pairs count 2 UTF-16 code units each: "😀😀" = 4 units.
    assert_eq!(
        lit.replace_all_bounded("x", "😀😀", 3),
        Err(ReplaceLimitError { limit_utf16: 3 })
    );
    assert_eq!(
        lit.replace_all_bounded("x", "😀😀", 4),
        Ok((1, "😀😀".to_owned()))
    );
    // Zero matches still respects output UTF-16 limit.
    assert_eq!(
        lit.replace_all_bounded("abcdef", "z", 5),
        Err(ReplaceLimitError { limit_utf16: 5 })
    );
    assert_eq!(
        lit.replace_all_bounded("abcdef", "z", 6),
        Ok((0, "abcdef".to_owned()))
    );

    // Regex captures: $0, $1, ${name}, $$, escapes \n \r \t \\ \$
    let re = CompiledQuery::compile(
        r"(?P<key>\w+)=(\d+)",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    let src = "foo=12 bar=34";
    let tpl = r"$0 -> ${key}:$2\t$$\n\\\$";
    let hits = re.find_all(src);
    let expected_first = re.expand_replacement(src, hits[0], tpl);
    assert_eq!(expected_first, "foo=12 -> foo:12\t$\n\\$");

    let (count, out) = re.replace_all_bounded(src, tpl, 200).unwrap();
    assert_eq!(count, 2);
    assert_eq!(out, "foo=12 -> foo:12\t$\n\\$ bar=34 -> bar:34\t$\n\\$");
    assert_eq!(re.replace_all(src, tpl), (count, out.clone()));

    // Oversized regex capture expansion rejected before exceeding limit.
    let out_u16 = out.encode_utf16().count();
    assert_eq!(
        re.replace_all_bounded(src, tpl, out_u16 - 1),
        Err(ReplaceLimitError {
            limit_utf16: out_u16 - 1
        })
    );
    // Huge $0 capture rejected even with tiny template
    let big_src = "a".repeat(5000);
    let big_re = CompiledQuery::compile(
        r"a+",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    assert_eq!(
        big_re.replace_all_bounded(&big_src, "$0", 100),
        Err(ReplaceLimitError { limit_utf16: 100 })
    );
}

#[test]
fn extract_match_line_infos_handles_lf_crlf_and_multiline_matches() {
    assert!(extract_match_line_infos("hello", &[], 120).is_empty());

    let crlf_doc = "  first line  \r\nsecond hit one hit two\r\n  third 😀 line\r\n";
    let q = CompiledQuery::compile(
        "hit",
        SearchOptions {
            match_case: true,
            regex: false,
            whole_word: false,
        },
    )
    .unwrap();
    let hits = q.find_all(crlf_doc);
    assert_eq!(hits.len(), 2);
    let infos = extract_match_line_infos(crlf_doc, &hits, 140);
    assert_eq!(
        infos,
        vec![
            MatchLineInfo {
                line: 2,
                snippet: "second hit one hit two".to_owned(),
            },
            MatchLineInfo {
                line: 2,
                snippet: "second hit one hit two".to_owned(),
            },
        ]
    );

    // Multi-line LF doc with trimming, truncation, multi-line match, and trailing EOF match.
    let lf_doc = "   alpha   \n  beta match\n  gamma match  \n";
    let multi_q = CompiledQuery::compile(
        r"match\n  gamma",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    let multi_hits = multi_q.find_all(lf_doc);
    assert_eq!(multi_hits.len(), 1);
    let multi_infos = extract_match_line_infos(lf_doc, &multi_hits, 40);
    assert_eq!(
        multi_infos,
        vec![MatchLineInfo {
            line: 2,
            snippet: "match ↵   gamma".to_owned(),
        }]
    );

    let line_q = CompiledQuery::compile(
        r"(alpha|gamma|^\z)",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    let line_hits = line_q.find_all(lf_doc);
    let trunc_infos = extract_match_line_infos(lf_doc, &line_hits, 5);
    assert_eq!(
        trunc_infos,
        vec![
            MatchLineInfo {
                line: 1,
                snippet: "alpha".to_owned(),
            },
            MatchLineInfo {
                line: 3,
                snippet: "gamma".to_owned(),
            },
            MatchLineInfo {
                line: 4,
                snippet: String::new(),
            },
        ]
    );
}

#[test]
fn bl014_whole_word_matching_unicode_literal_regex_and_replace() {
    let doc = "foo foobar bar_foo (foo) café cafés café!";
    let q_cs = CompiledQuery::compile(
        "foo",
        SearchOptions {
            match_case: true,
            regex: false,
            whole_word: true,
        },
    )
    .unwrap();
    let hits = q_cs.find_all(doc);
    assert_eq!(hits.len(), 2);
    assert_eq!(&doc[hits[0].byte_start..hits[0].byte_end], "foo");
    assert_eq!(hits[0].byte_start, 0);
    assert_eq!(&doc[hits[1].byte_start..hits[1].byte_end], "foo");
    assert!(q_cs.matches_range(doc, hits[0]));
    assert!(!q_cs.matches_range(
        doc,
        TextMatch {
            byte_start: 4,
            byte_end: 7,
        }
    ));

    let (count, replaced) = q_cs.replace_all(doc, "qux");
    assert_eq!(count, 2);
    assert_eq!(replaced, "qux foobar bar_foo (qux) café cafés café!");

    // Unicode whole-word matching (case-insensitive)
    let q_uni = CompiledQuery::compile(
        "CAFÉ",
        SearchOptions {
            match_case: false,
            regex: false,
            whole_word: true,
        },
    )
    .unwrap();
    let uni_hits = q_uni.find_all(doc);
    assert_eq!(uni_hits.len(), 2); // "café" and "café!", NOT "cafés"

    // Regex whole-word matching
    let q_re = CompiledQuery::compile(
        "foo|café",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: true,
        },
    )
    .unwrap();
    assert_eq!(q_re.find_all(doc).len(), 4);
}

#[test]
fn bl023_find_and_replace_in_selection_range() {
    let doc = "foo bar foo baz foo";
    let q = CompiledQuery::compile("foo", SearchOptions::default()).unwrap();
    // Restrict to "bar foo baz" (bytes 4..15)
    let (m, idx, total) = q.find_relative_in_range(doc, 4, 15, 4, 4, true).unwrap();
    assert_eq!((idx, total), (1, 1));
    assert_eq!((m.byte_start, m.byte_end), (8, 11));

    let all = q.find_all_bounded_in_range(doc, 4, 15, 100);
    assert_eq!(all.total, 1);
    assert_eq!(all.matches[0].byte_start, 8);

    let (count, replaced, new_end) = q
        .replace_all_bounded_in_range(doc, 4, 15, "QUUX", 10_000)
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(replaced, "foo bar QUUX baz foo");
    assert_eq!(&replaced[4..new_end], "bar QUUX baz");
}

#[test]
fn audit_regression_whole_word_in_range_and_overlaps() {
    // In-range whole-word search must respect characters outside the selection.
    let q_ww = CompiledQuery::compile(
        "foo",
        SearchOptions {
            match_case: false,
            regex: false,
            whole_word: true,
        },
    )
    .unwrap();
    let all = q_ww.find_all_bounded_in_range("foobar foo", 0, 3, 100);
    assert_eq!(all.total, 0);
    assert_eq!(
        q_ww.replace_all_bounded_in_range("foobar", 0, 3, "baz", 100)
            .unwrap()
            .0,
        0
    );

    // Case-insensitive overlapping whole-word matches must not be skipped.
    let q_rep = CompiledQuery::compile(
        "a a",
        SearchOptions {
            match_case: false,
            regex: false,
            whole_word: true,
        },
    )
    .unwrap();
    let hits = q_rep.find_all("xa a a");
    assert_eq!(hits.len(), 1);
    assert_eq!((hits[0].byte_start, hits[0].byte_end), (3, 6));

    // Regex whole-word must match patterns with non-word outer punctuation.
    let q_punct = CompiledQuery::compile(
        r"\(foo\)",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: true,
        },
    )
    .unwrap();
    assert_eq!(q_punct.find_all(" (foo) ").len(), 1);

    // Regex whole-word alternation where an earlier branch is a prefix of a valid match
    // (e.g. `foo|foobar` on `"foobar"`) must still find, match, and expand the full word.
    let q_alt = CompiledQuery::compile(
        r"(foo)|(foobar)|\(c\)",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: true,
        },
    )
    .unwrap();
    let alt_text = "foo1 foobar (c) foo";
    let alt_hits = q_alt.find_all(alt_text);
    assert_eq!(
        alt_hits,
        vec![
            TextMatch {
                byte_start: 5,
                byte_end: 11,
            },
            TextMatch {
                byte_start: 12,
                byte_end: 15,
            },
            TextMatch {
                byte_start: 16,
                byte_end: 19,
            },
        ]
    );
    assert!(q_alt.matches_range(alt_text, alt_hits[0]));
    assert!(!q_alt.matches_range(
        alt_text,
        TextMatch {
            byte_start: 5,
            byte_end: 8,
        }
    ));
    assert_eq!(
        q_alt.expand_replacement(alt_text, alt_hits[0], "[$2]"),
        "[foobar]"
    );
    let (rep_count, rep_out) = q_alt.replace_all(alt_text, "[$1$2]");
    assert_eq!(rep_count, 3);
    assert_eq!(rep_out, "foo1 [foobar] [] [foo]");
    // In-range whole-word still checks characters outside the selection.
    assert_eq!(
        q_alt.find_all_bounded_in_range("foobar", 0, 3, 100).total,
        0
    );

    // In-range greedy regex search/replace must stay bounded to the selection slice
    // instead of rescanning the remainder of a large document per character.
    let mut big_doc = "abc\ndef\n".to_owned();
    big_doc.push_str(&"x".repeat(200_000));
    let q_greedy = CompiledQuery::compile(
        r"[\s\S]+",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    let bounded = q_greedy.find_all_bounded_in_range(&big_doc, 0, 5, 10);
    assert_eq!(bounded.total, 1);
    assert_eq!(
        bounded.matches,
        vec![TextMatch {
            byte_start: 0,
            byte_end: 5,
        }]
    );
    let (greedy_count, greedy_out, new_end) = q_greedy
        .replace_all_bounded_in_range(&big_doc, 0, 5, "Z", 300_000)
        .unwrap();
    assert_eq!(greedy_count, 1);
    assert_eq!(new_end, 1);
    assert!(greedy_out.starts_with("Zef\n"));
    // matches_range_in_bounds and expand_replacement_in_bounds agree with in-range search.
    let sel_hit = TextMatch {
        byte_start: 0,
        byte_end: 5,
    };
    assert!(q_greedy.matches_range_in_bounds(&big_doc, 5, sel_hit));
    assert_eq!(
        q_greedy.expand_replacement_in_bounds(&big_doc, 5, sel_hit, "[$0]"),
        "[abc\nd]"
    );
    let q_end = CompiledQuery::compile(
        r"(foo)$",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    let foo_hit = TextMatch {
        byte_start: 0,
        byte_end: 3,
    };
    // BL-145: `$` must not falsely match mid-line at the end of a selection.
    assert!(!q_end.matches_range_in_bounds("foobar", 3, foo_hit));
    assert_eq!(q_end.find_all_bounded_in_range("foobar", 0, 3, 10).total, 0);
    assert_eq!(
        q_end
            .replace_all_bounded_in_range("foobar", 0, 3, "[$1]", 100)
            .unwrap(),
        (0, "foobar".to_owned(), 3)
    );
    // `$` still matches when the selection ends at a genuine line boundary.
    assert!(q_end.matches_range_in_bounds("foo\nbar", 3, foo_hit));
    assert_eq!(
        q_end
            .find_all_bounded_in_range("foo\nbar", 0, 3, 10)
            .matches,
        vec![foo_hit]
    );
    assert_eq!(
        q_end.expand_replacement_in_bounds("foo\nbar", 3, foo_hit, "[$1]"),
        "[foo]"
    );
    // `\z` must not match at selection end unless selection ends at true EOF.
    let q_eof = CompiledQuery::compile(
        r"(foo)\z",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    assert!(!q_eof.matches_range_in_bounds("foo\nbar", 3, foo_hit));
    assert_eq!(
        q_eof.find_all_bounded_in_range("foo\nbar", 0, 3, 10).total,
        0
    );
    assert!(q_eof.matches_range_in_bounds("foo", 3, foo_hit));
    assert_eq!(q_eof.find_all_bounded_in_range("foo", 0, 3, 10).total, 1);
    // Escaped `\$` and `[$]` are literals, not end anchors.
    assert!(!pattern_uses_end_anchor(r"foo\$"));
    assert!(!pattern_uses_end_anchor(r"foo[$]"));
    assert!(!pattern_uses_end_anchor(r"foo[]$a]"));
    assert!(!pattern_uses_end_anchor(r"foo[^]$a]"));
    assert!(pattern_uses_end_anchor(r"foo$"));
    assert!(pattern_uses_end_anchor(r"foo\z"));
    // `\Q...\E`, nested classes, and `(?x)` `#` comments must not hide `$`/`\z`.
    assert!(pattern_uses_end_anchor(r"\Q[\E$"));
    assert!(pattern_uses_end_anchor("(?x)foo # [\n$"));
    assert!(pattern_uses_end_anchor(r"[[a-z]&&[^c]]$"));

    // Whole-word fallback `word_re` must still enforce end anchors at `range_end`.
    let q_ww_end = CompiledQuery::compile(
        r"f|foo$",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: true,
        },
    )
    .unwrap();
    assert!(!q_ww_end.matches_range_in_bounds("foo-bar", 3, foo_hit));
    assert_eq!(
        q_ww_end
            .find_all_bounded_in_range("foo-bar", 0, 3, 10)
            .total,
        0
    );
    assert_eq!(
        q_ww_end
            .replace_all_bounded_in_range("foo-bar", 0, 3, "X", 100)
            .unwrap(),
        (0, "foo-bar".to_owned(), 3)
    );
    // At a genuine line break, whole-word `f|foo$` does match `"foo"`.
    assert!(q_ww_end.matches_range_in_bounds("foo\nbar", 3, foo_hit));
    assert_eq!(
        q_ww_end
            .find_all_bounded_in_range("foo\nbar", 0, 3, 10)
            .matches,
        vec![foo_hit]
    );
    assert_eq!(
        q_ww_end
            .replace_all_bounded_in_range("foo\nbar", 0, 3, "X", 100)
            .unwrap(),
        (1, "X\nbar".to_owned(), 1)
    );

    // Alternation combining a greedy non-anchored branch with an end-anchored branch must
    // still match inside the selection, while rejecting anchored-only branches at selection end.
    let q_greedy_or_end = CompiledQuery::compile(
        r"\w+|bar$",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    assert!(q_greedy_or_end.matches_range_in_bounds("foobar", 3, foo_hit));
    assert_eq!(
        q_greedy_or_end
            .find_all_bounded_in_range("foobar", 0, 3, 10)
            .matches,
        vec![foo_hit]
    );
    assert_eq!(
        q_greedy_or_end
            .replace_all_bounded_in_range("foobar", 0, 3, "X", 100)
            .unwrap(),
        (1, "Xbar".to_owned(), 1)
    );

    let q_a_or_end = CompiledQuery::compile(
        r"a+|b$",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    let aa_hit = TextMatch {
        byte_start: 0,
        byte_end: 2,
    };
    assert!(q_a_or_end.matches_range_in_bounds("aaa", 2, aa_hit));
    assert_eq!(
        q_a_or_end
            .find_all_bounded_in_range("aaa", 0, 2, 10)
            .matches,
        vec![aa_hit]
    );

    // Anchored branch paired with a longer branch must NOT falsely accept the anchored prefix.
    let q_trap = CompiledQuery::compile(
        r"foo$|foobar",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    assert!(!q_trap.matches_range_in_bounds("foobar", 3, foo_hit));
    assert_eq!(
        q_trap.find_all_bounded_in_range("foobar", 0, 3, 10).total,
        0
    );

    // Nested classes and `(?x)` `#` comment end anchors must not falsely match mid-line at selection end.
    let q_nested_end = CompiledQuery::compile(
        r"[[a-z]&&[^c]]$",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    assert_eq!(
        q_nested_end.find_all_bounded_in_range("ab", 0, 1, 10).total,
        0
    );
    assert_eq!(
        q_nested_end
            .find_all_bounded_in_range("a\nb", 0, 1, 10)
            .total,
        1
    );

    let q_x_comment = CompiledQuery::compile(
        "(?x)foo # [\n$",
        SearchOptions {
            match_case: true,
            regex: true,
            whole_word: false,
        },
    )
    .unwrap();
    assert_eq!(
        q_x_comment
            .find_all_bounded_in_range("foo bar", 0, 3, 10)
            .total,
        0
    );
    assert_eq!(
        q_x_comment
            .find_all_bounded_in_range("foo\nbar", 0, 3, 10)
            .total,
        1
    );

    // Whole-word in bounds still checks characters beyond range_end in full text.
    assert!(!q_alt.matches_range_in_bounds("foobar", 3, foo_hit));

    // ReplaceLimitError in range reports the caller's full limit, not inner_limit.
    let q_lit = CompiledQuery::compile("a", SearchOptions::default()).unwrap();
    assert_eq!(
        q_lit.replace_all_bounded_in_range("xx a yy", 3, 4, "123456", 10),
        Err(ReplaceLimitError { limit_utf16: 10 })
    );
}
