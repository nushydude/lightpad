use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_RETURN, VK_RIGHT};
use windows_sys::Win32::UI::WindowsAndMessaging::{MoveWindow, WM_CHAR, WM_KEYDOWN, WM_PAINT};

use super::super::line_index::{
    LineIndex, line_index_builds, logical_caret_utf16, logical_line_offset_utf16,
};
use super::super::{
    CR, Change, EM_UNDO, LF, REDO, add_next_occurrence, caret, invalidate_line_index, line_count,
    line_index_is_right, line_offset, load, message, replace, select, set_padding, set_view,
    visible_lines,
};
use super::TestHost;

#[test]
fn logical_line_helpers_match_utf16_offsets() {
    let units: Vec<u16> = "first\r😀second\rthird".encode_utf16().collect();
    assert_eq!(logical_caret_utf16(&units, 0), (1, 1));
    assert_eq!(logical_caret_utf16(&units, 5), (1, 6));
    assert_eq!(logical_caret_utf16(&units, 6), (2, 1));
    assert_eq!(logical_caret_utf16(&units, 8), (2, 3));
    assert_eq!(logical_line_offset_utf16(&units, 1), Some(0));
    assert_eq!(logical_line_offset_utf16(&units, 2), Some(6));
    assert_eq!(logical_line_offset_utf16(&units, 3), Some(15));
    assert_eq!(logical_line_offset_utf16(&units, 4), None);
}

#[test]
fn line_index_matches_utf16_semantics_for_prose_lf_dense_and_emoji() {
    // Empty
    let empty = LineIndex::from_utf16(&[]);
    assert_eq!(empty.logical_line_count(), 1);
    assert_eq!(empty.logical_caret(0), (1, 1));
    assert_eq!(empty.logical_line_offset(0), None);
    assert_eq!(empty.logical_line_offset(1), Some(0));
    assert_eq!(empty.logical_line_offset(2), None);
    assert!(empty.is_logical_line_start(0));
    assert!(!empty.is_logical_line_start(1));

    // Prose with mixed CR, LF, CRLF, trailing break, and surrogate-pair emoji
    let prose: Vec<u16> = "first\r😀second\nthird\r\nfourth\r"
        .encode_utf16()
        .collect();
    let prose_idx = LineIndex::from_utf16(&prose);
    let expected_breaks = prose.iter().filter(|&&u| u == CR || u == LF).count() as i32 + 1;
    assert_eq!(prose_idx.logical_line_count(), expected_breaks);
    for pos in 0..=prose.len() + 2 {
        assert_eq!(
            prose_idx.logical_caret(pos),
            logical_caret_utf16(&prose, pos),
            "caret mismatch at pos {pos}"
        );
    }
    for line in 0..=(expected_breaks as usize + 2) {
        assert_eq!(
            prose_idx.logical_line_offset(line),
            logical_line_offset_utf16(&prose, line),
            "line offset mismatch at line {line}"
        );
    }
    for ci in 0..=prose.len() + 1 {
        let expected = ci == 0 || prose.get(ci - 1).is_some_and(|&u| u == CR || u == LF);
        assert_eq!(
            prose_idx.is_logical_line_start(ci),
            expected,
            "line start mismatch at {ci}"
        );
    }

    // LF-dense document
    let lf_dense: Vec<u16> = "a\n".repeat(4096).encode_utf16().collect();
    let dense_idx = LineIndex::from_utf16(&lf_dense);
    assert_eq!(dense_idx.logical_line_count(), 4097);
    assert_eq!(dense_idx.logical_line_offset(4097), Some(8192));
    assert_eq!(dense_idx.logical_caret(8192), (4097, 1));
    assert!(dense_idx.is_logical_line_start(4000));
    assert!(!dense_idx.is_logical_line_start(4001));

    // Long single line containing emoji
    let mut long_emoji_str = "word ".repeat(300);
    long_emoji_str.push_str("😀🎉");
    long_emoji_str.push_str(&" tail".repeat(200));
    long_emoji_str.push('\r');
    long_emoji_str.push_str("line2 😀");
    let long_emoji: Vec<u16> = long_emoji_str.encode_utf16().collect();
    let long_idx = LineIndex::from_utf16(&long_emoji);
    assert_eq!(long_idx.logical_line_count(), 2);
    let line2_off = long_idx.logical_line_offset(2).unwrap() as usize;
    assert_eq!(long_idx.logical_caret(line2_off), (2, 1));
    assert_eq!(long_idx.logical_caret(line2_off + 8), (2, 9));
    assert!(long_idx.is_logical_line_start(0));
    assert!(long_idx.is_logical_line_start(line2_off));
    assert!(!long_idx.is_logical_line_start(1500));
}

#[test]
fn bl050_a_spliced_line_index_is_the_one_a_rebuild_gives() {
    let mut seed = 11u32;
    let mut random = |limit: usize| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 16) as usize % limit
    };
    let mut text: Vec<u16> = "a\rb\n\r\rcd".encode_utf16().collect();
    let mut index = LineIndex::from_utf16(&text);
    for _ in 0..2_000 {
        let start = random(text.len() + 1);
        let end = (start + random(4)).min(text.len());
        let units: Vec<u16> = (0..random(4))
            .map(|_| [CR, LF, 97, 98][random(4)])
            .collect();
        text.splice(start..end, units.iter().copied());
        let change = Change {
            start: start as i32,
            old_end: end as i32,
            new_end: (start + units.len()) as i32,
        };
        index.splice(change, &units);
        let new = LineIndex::from_utf16(&text);
        assert_eq!((&index.starts, index.len), (&new.starts, new.len));
    }
}

#[test]
fn bl050_joining_characters_typed_over_a_selection_keep_the_line_index_right() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    let mut bad = Vec::new();
    for body in ["ab\ncd\nef", "a❤\nb\n\nc", "ab\n🏽", "ab👍🏽cd"] {
        for unit in [0xFE0F, 0x200D, 0x301, 0x61, 0x0D] {
            for start in 0..=body.encode_utf16().count() as i32 {
                for end in start..=body.encode_utf16().count() as i32 {
                    load(edit, body, false);
                    select(edit, start, end, true);
                    caret(edit, true);
                    message(edit, WM_CHAR, unit, 0);
                    if !line_index_is_right(edit) {
                        bad.push((body, unit, start, end));
                    }
                }
            }
        }
    }
    assert_eq!(bad, []);
}

#[test]
fn wrapped_line_index_reuses_cache_and_invalidates_only_on_mutations() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    unsafe { MoveWindow(edit, 0, 0, 140, 240, 0) };
    set_view(edit, true, 100);

    let long_line = "alpha beta gamma delta epsilon zeta eta theta iota kappa ".repeat(6);
    let doc = format!("{long_line}😀\nsecond line\nthird line");
    load(edit, &doc, false);
    assert_eq!(line_index_builds(edit), 0);

    // First wrapped lookup builds the index once.
    assert_eq!(line_count(edit), 3);
    assert_eq!(line_index_builds(edit), 1);

    // Repeated caret, line_offset, visible_lines, selection, zoom, width, scroll, and paint
    // must reuse the cached index without rebuilding.
    select(edit, 20, 20, false);
    assert_eq!(caret(edit, true), (1, 21));
    assert_eq!(
        line_offset(edit, true, 2),
        Some((long_line.len() + 2 + 1) as i32)
    );
    let (gutter, total) = visible_lines(edit, true, 240);
    assert_eq!(total, 3);
    assert!(gutter.iter().all(|g| g.line >= 1 && g.line <= 3));
    assert_eq!(line_index_builds(edit), 1);

    // Width, zoom, scroll, non-mutating keydown, and paint must NOT invalidate.
    set_view(edit, true, 150);
    set_padding(edit, 12, 8, 8);
    unsafe { MoveWindow(edit, 0, 0, 260, 200, 0) };
    message(edit, WM_KEYDOWN, VK_RIGHT as usize, 0);
    message(edit, WM_PAINT, 0, 0);
    let _ = caret(edit, true);
    let _ = visible_lines(edit, true, 200);
    let _ = line_offset(edit, true, 3);
    assert_eq!(
        line_index_builds(edit),
        1,
        "width/zoom/scroll/paint/nav must not invalidate LineIndex"
    );

    // Content mutations MUST invalidate.
    select(edit, 0, 0, false);
    replace(edit, "new\n");
    assert_eq!(line_count(edit), 4);
    assert_eq!(line_index_builds(edit), 2);
    assert_eq!(caret(edit, true), (2, 1));
    assert_eq!(line_index_builds(edit), 2);

    // Typing carries the index along.
    message(edit, WM_CHAR, 'x' as usize, 0);
    assert_eq!(caret(edit, true), (2, 2));
    message(edit, WM_KEYDOWN, VK_RETURN as usize, 0);
    assert_eq!(line_count(edit), 5);
    assert_eq!(line_index_builds(edit), 2);

    // EM_UNDO invalidates.
    message(edit, EM_UNDO, 0, 0);
    assert_eq!(line_count(edit), 4);
    assert_eq!(line_index_builds(edit), 3);

    // REDO invalidates.
    message(edit, REDO, 0, 0);
    assert_eq!(line_count(edit), 5);
    assert_eq!(line_index_builds(edit), 4);

    message(edit, WM_KEYDOWN, VK_BACK as usize, 0);
    message(edit, WM_CHAR, 0x08, 0);
    assert_eq!(line_count(edit), 4);
    assert_eq!(line_index_builds(edit), 4);

    // Explicit invalidation works.
    invalidate_line_index(edit);
    assert_eq!(line_count(edit), 4);
    assert_eq!(line_index_builds(edit), 5);

    // Multi-cursor ops invalidate.
    load(edit, "foo x\nfoo y", false);
    let _ = line_count(edit);
    let before_multi = line_index_builds(edit);
    select(edit, 0, 0, false);
    add_next_occurrence(edit);
    add_next_occurrence(edit);
    message(edit, WM_KEYDOWN, VK_RETURN as usize, 0);
    assert_eq!(line_count(edit), 4);
    assert_eq!(line_index_builds(edit), before_multi + 1);
}
