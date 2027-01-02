use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DeleteDC, DeleteObject, FillRect,
    GetDC, GetPixel, ReleaseDC, SelectObject,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_RIGHT, VK_SHIFT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetClientRect, GetWindowLongW, MoveWindow, SB_PAGEUP, SW_HIDE, SWP_NOACTIVATE,
    SWP_NOZORDER, SetWindowPos, ShowWindow, WM_CHAR, WM_CUT, WM_KEYDOWN, WM_VSCROLL, WS_VISIBLE,
};

use super::super::overlays::{
    AlphaTinter, MAX_OCCURRENCE_HITS, MAX_OCCURRENCE_SCAN, bracket_pair_at, draw_visual_overlays,
    find_matching_bracket, find_selection_occurrences, occurrences_of, visible_diff_rows,
};
use super::super::{
    EM_GETFIRSTVISIBLELINE, EM_LINESCROLL, EM_SETMODIFY, EM_SETSEL, EM_UNDO, GET_EVENT_MASK,
    GetKeyState, REDO, SET_SCROLL_POS, SET_ZOOM, STOP_GROUP_TYPING, Selection, VisualAids,
    apply_highlights, can_redo, can_undo, char_pos, check_colors, dirty, ink,
    jump_matching_bracket, length, line_offset, load, message, raw_utf16, replace, select,
    selection, set_background, set_diff_bands, set_view, set_visual_aids, settle_colors, text,
    with_state,
};
use super::{HeldKeysGuard, TestHost, scroll_pos};
use crate::diff::{DiffBand, DiffKind};
use crate::document::Language;

#[test]
fn bl049_whatever_is_shown_has_its_colours() {
    let host = TestHost::shown();
    let code = "fn item(x: u32) -> Option<u32> { let y = \"é😀\"; None } // note\n".repeat(3_000);
    let long = format!("[{}]\n", "12, true, \"é\", ".repeat(300)).repeat(12);
    let comment = format!("fn a() {{}}\n/*{}*/\nfn b() {{}}\n", "text\n".repeat(4_000));
    for (body, language) in [
        (&code, Language::Rust),
        (&long, Language::Json),
        (&comment, Language::Rust),
    ] {
        let spans = crate::highlight::tokenize(language, body, false);
        for wrap in [false, true] {
            let edit = host.shown_edit(wrap, body);
            let edit = edit.hwnd();
            apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
            let len = length(edit);
            let check = |place: &str| {
                settle_colors(edit);
                let (shown, wrong) = check_colors(edit, &spans, crate::highlight::COLOR_DEFAULT);
                assert!(shown > 0, "nothing to check: {language:?} {wrap} {place}");
                assert_eq!(wrong, [], "{language:?} wrap={wrap} {place}");
            };
            check("loaded");
            // Commands that find nothing to do bring no new spans.
            message(edit, EM_UNDO, 0, 0);
            message(edit, WM_CUT, 0, 0);
            select(edit, len, len, true);
            check("end");
            select(edit, len / 2, len / 2 + 5, true);
            check("middle");
            for _ in 0..8 {
                message(edit, WM_VSCROLL, SB_PAGEUP as usize, 0);
                check("page up");
            }
            for _ in 0..60 {
                message(edit, EM_LINESCROLL, 0, 3);
            }
            check("scrolled");
            message(edit, EM_LINESCROLL, 0, -100_000);
            select(edit, len / 24, len / 24, true);
            check("sideways");
            message(edit, SET_ZOOM, 50, 100);
            check("zoomed out");
            unsafe { MoveWindow(edit, 0, 0, 1_400, 1_000, 1) };
            check("resized");
            set_view(edit, !wrap, 100);
            check("wrap changed");
        }
    }
}

#[test]
fn bl049_colouring_is_not_an_edit() {
    let host = TestHost::shown();
    let body = "let a = \"b\"; // note\n".repeat(2_000);
    for wrap in [false, true] {
        let edit = host.shown_edit(wrap, &body);
        let edit = edit.hwnd();
        let at = length(edit) / 2;
        select(edit, at, at, true);
        message(edit, WM_CHAR, 'x' as usize, 0);
        message(edit, STOP_GROUP_TYPING, 0, 0);
        message(edit, WM_CHAR, 'y' as usize, 0);
        message(edit, EM_UNDO, 0, 0);
        message(edit, SET_SCROLL_POS, 0, {
            let (x, y) = scroll_pos(edit);
            &POINT { x, y: y + 7 } as *const POINT as isize
        });
        let spans = crate::highlight::tokenize(Language::Rust, &text(edit), false);
        for modified in [true, false] {
            message(edit, EM_SETMODIFY, usize::from(modified), 0);
            // Backward: the caret is at the start.
            message(edit, EM_SETSEL, at as usize + 9, at as isize + 3);
            let state = || {
                (
                    scroll_pos(edit),
                    (selection(edit).start, selection(edit).end),
                    dirty(edit),
                    (can_undo(edit), can_redo(edit)),
                    message(edit, GET_EVENT_MASK, 0, 0),
                )
            };
            let before = state();
            apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
            assert_eq!(state(), before);
            assert_eq!(before.2, modified);
            assert!(before.3.0 && before.3.1);
        }
        message(edit, REDO, 0, 0);
        message(edit, EM_UNDO, 0, 0);
        message(edit, EM_UNDO, 0, 0);
        assert_eq!(text(edit), body);
    }
}

#[test]
fn bl049_colouring_keeps_the_caret_end_of_a_selection() {
    let host = TestHost::shown();
    let body = "let a = \"b\";\n".repeat(20);
    let spans = crate::highlight::tokenize(Language::Rust, &body, false);
    let edit = host.shown_edit(false, &body);
    let edit = edit.hwnd();
    for (anchor, active, moved) in [(9, 3, (4, 9)), (3, 9, (3, 10))] {
        // Real keyboard or focus activity can take the made-up Shift away; then try again.
        let mut held = false;
        for _ in 0..100 {
            message(edit, EM_SETSEL, anchor, active);
            apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
            // Shift+Right moves the end that has the caret.
            let _keys = HeldKeysGuard::hold(&[VK_SHIFT]);
            message(edit, WM_KEYDOWN, VK_RIGHT as usize, 0);
            held = unsafe { GetKeyState(VK_SHIFT as i32) } < 0;
            drop(_keys);
            if held {
                break;
            }
        }
        assert!(held);
        let sel = selection(edit);
        assert_eq!((sel.start, sel.end), moved);
    }
}

#[test]
fn bl049_colouring_leaves_the_view_when_the_caret_is_off_screen() {
    let host = TestHost::shown();
    let body = "let a = \"b\"; // note\n".repeat(2_000);
    let spans = crate::highlight::tokenize(Language::Rust, &body, false);
    for hidden in [false, true] {
        for wrap in [false, true] {
            let edit = host.shown_edit(wrap, &body);
            let edit = edit.hwnd();
            if hidden {
                unsafe { ShowWindow(edit, SW_HIDE) };
            }
            for caret in [length(edit), 0] {
                select(edit, caret, caret, true);
                let line = message(edit, EM_GETFIRSTVISIBLELINE, 0, 0);
                message(edit, EM_LINESCROLL, 0, 1_000 - line);
                let view = || {
                    (
                        message(edit, EM_GETFIRSTVISIBLELINE, 0, 0),
                        scroll_pos(edit),
                    )
                };
                let before = view();
                assert_eq!(before.0, 1_000);
                for spans in [&spans[..], &[]] {
                    apply_highlights(edit, spans, crate::highlight::COLOR_DEFAULT);
                    assert_eq!(view(), before, "hidden={hidden} wrap={wrap} caret={caret}");
                    let shown = unsafe { GetWindowLongW(edit, GWL_STYLE) } as u32 & WS_VISIBLE;
                    assert_eq!(shown == 0, hidden, "colouring shows a hidden tab");
                }
            }
        }
    }
}

#[test]
fn tom_suspend_preserves_undo_for_highlights() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    load(edit, "{\"a\": 42}", false);
    select(edit, 6, 8, false);
    replace(edit, "43");
    assert_eq!(text(edit), "{\"a\": 43}");
    let spans = crate::highlight::tokenize(Language::Json, "{\"a\": 43}", false);
    assert!(!spans.is_empty());
    apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
    assert!(dirty(edit));
    message(edit, EM_UNDO, 0, 0);
    assert_eq!(text(edit), "{\"a\": 42}");
}

#[test]
fn bl050_overlays_match_a_search_of_the_whole_text() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    // Emoji sequences at every offset, so the parts that are read start and end inside them.
    let filler = "👩\u{200d}👩\u{200d}👧 ab 😀\n".repeat(4_000);
    let body = format!("(word {filler}word) word{filler}[word]{filler}{filler}{filler}word");
    load(edit, &body, false);
    let units = raw_utf16(edit);
    let find = |word: &str| {
        let word: Vec<u16> = word.encode_utf16().collect();
        let hits = units.windows(word.len()).enumerate();
        hits.filter(|(_, found)| *found == word)
            .map(|(at, _)| at)
            .collect::<Vec<_>>()
    };
    assert!(*find("word").last().unwrap() > MAX_OCCURRENCE_SCAN);
    for at in find("(").into_iter().chain(find(")")).chain(find("[")) {
        for caret in [at, at + 1, at + 2] {
            let whole = find_matching_bracket(&units, caret);
            assert_eq!(bracket_pair_at(edit, caret as i32), whole, "caret {caret}");
        }
    }
    for start in find("word") {
        let sel = Selection {
            start: start as i32,
            end: start as i32 + 4,
        };
        let whole = find_selection_occurrences(&units, start, start + 4, MAX_OCCURRENCE_HITS);
        assert!(!whole.is_empty());
        assert_eq!(occurrences_of(edit, sel), whole, "word at {start}");
    }
}

#[test]
fn bl027_bl028_bl029_bl030_brackets_occurrences_and_visual_aids() {
    // BL-027: Matching brackets handle nesting and unmatched delimiters.
    let units: Vec<u16> = "fn f(a[0]) { return (1 + 2); }".encode_utf16().collect();
    assert_eq!(find_matching_bracket(&units, 4), Some((4, 9))); // '(' -> ')'
    assert_eq!(find_matching_bracket(&units, 9), Some((4, 9))); // ')' -> '('
    assert_eq!(find_matching_bracket(&units, 6), Some((6, 8))); // '[' -> ']'
    assert_eq!(find_matching_bracket(&units, 11), Some((11, 29))); // '{' -> '}'
    let unmatched: Vec<u16> = "fn f(a[0]".encode_utf16().collect();
    assert_eq!(find_matching_bracket(&unmatched, 4), None);

    // BL-028: Selection occurrences exclude primary selection, cap at max_hits, ignore multiline/whitespace.
    let occ_units: Vec<u16> = "foo bar foo baz foo".encode_utf16().collect();
    assert_eq!(
        find_selection_occurrences(&occ_units, 0, 3, 10),
        vec![(8, 11), (16, 19)]
    );
    assert_eq!(
        find_selection_occurrences(&occ_units, 0, 3, 1),
        vec![(8, 11)]
    );
    assert!(find_selection_occurrences(&occ_units, 3, 4, 10).is_empty()); // whitespace only

    // Jump matching bracket in a live RichEdit control.
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    load(edit, "{ a: [1, 2] }", false);
    select(edit, 0, 0, false);
    assert!(jump_matching_bracket(edit));
    assert_eq!(selection(edit).start, 12);
    assert!(jump_matching_bracket(edit));
    assert_eq!(selection(edit).start, 0);

    // BL-029 / BL-030: toggling visual aids does not mutate document text.
    set_visual_aids(
        edit,
        VisualAids {
            highlight_current_line: true,
            show_whitespace: true,
            highlight_brackets: true,
            highlight_occurrences: true,
        },
    );
    assert_eq!(text(edit), "{ a: [1, 2] }");
}

#[test]
fn bl066_diff_rows_follow_wrapping_and_scrolling() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    unsafe { MoveWindow(edit, 0, 0, 300, 100, 0) };
    set_view(edit, true, 100);
    let long = "word ".repeat(60);
    load(edit, &format!("one\n{long}\nthree\nfour"), false);
    let band = |kind, start, end| DiffBand { kind, start, end };
    set_diff_bands(
        edit,
        vec![band(DiffKind::Changed, 2, 3), band(DiffKind::Removed, 4, 5)],
    );
    let line_top = |line| {
        let start = line_offset(edit, true, line).unwrap();
        char_pos(edit, start as usize).y
    };
    let rows = visible_diff_rows(edit, 10_000);
    let changed: Vec<_> = rows.iter().filter(|r| r.0 == DiffKind::Changed).collect();
    assert!(changed.len() > 2, "{rows:?}");
    assert_eq!(changed[0].1, line_top(2));
    assert!(changed.windows(2).all(|pair| pair[0].2 == pair[1].1));
    assert_eq!(changed.last().unwrap().2, line_top(3));
    let removed = rows.last().unwrap();
    assert_eq!((removed.0, removed.1), (DiffKind::Removed, line_top(4)));
    assert!(removed.2 > removed.1);

    // Scrolled into the middle of the wrapped line.
    message(edit, EM_LINESCROLL, 0, 2);
    let scrolled = visible_diff_rows(edit, 10_000);
    assert_eq!(scrolled.len(), rows.len() - 1);
    assert_eq!(scrolled[0].0, DiffKind::Changed);

    // Colours leave the text, its undo history and the unsaved state alone.
    assert!(!dirty(edit) && !can_undo(edit));
    assert_eq!(
        ink(edit, 0, 5),
        Some(crate::highlight::default_color(false))
    );
    set_diff_bands(edit, Vec::new());
    assert!(visible_diff_rows(edit, 10_000).is_empty());
}

#[test]
fn bl066_diff_rows_are_painted_in_both_themes() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    unsafe {
        SetWindowPos(
            host.hwnd(),
            null_mut(),
            0,
            0,
            340,
            240,
            SWP_NOACTIVATE | SWP_NOZORDER,
        );
        MoveWindow(edit, 0, 0, 300, 200, 0);
    }
    load(edit, "one\ntwo\nthree", false);
    set_visual_aids(
        edit,
        VisualAids {
            highlight_current_line: false,
            ..VisualAids::default()
        },
    );
    let top = |line: i32| char_pos(edit, line_offset(edit, true, line).unwrap() as usize).y;
    for dark in [false, true] {
        let paper = crate::chrome::Palette::for_theme(dark).paper;
        set_background(edit, paper, dark);
        let mut client = RECT::default();
        let sample = |kind: Option<DiffKind>| unsafe {
            let dc = GetDC(edit);
            let mem = CreateCompatibleDC(dc);
            let bitmap = CreateCompatibleBitmap(dc, 300, 200);
            let old = SelectObject(mem, bitmap as _);
            let brush = CreateSolidBrush(paper);
            FillRect(
                mem,
                &RECT {
                    left: 0,
                    top: 0,
                    right: 300,
                    bottom: 200,
                },
                brush,
            );
            let bands = kind.map(|kind| DiffBand {
                kind,
                start: 2,
                end: 3,
            });
            set_diff_bands(edit, bands.into_iter().collect());
            let aids = with_state(edit, |state| state.overlay.visual_aids).unwrap();
            let tinter = AlphaTinter::new(mem);
            draw_visual_overlays(edit, mem, tinter.as_ref(), aids, dark, None, &[], false);
            let colors = [1, 2, 3].map(|line| GetPixel(mem, 250, top(line) + 3));
            SelectObject(mem, old);
            DeleteObject(bitmap as _);
            DeleteObject(brush as _);
            DeleteDC(mem);
            ReleaseDC(edit, dc);
            colors
        };
        unsafe { GetClientRect(edit, &mut client) };
        assert!(client.bottom > top(3));
        let plain = sample(None);
        assert_eq!(plain, [paper; 3]);
        let mut seen = vec![paper];
        for kind in [DiffKind::Changed, DiffKind::Removed, DiffKind::Added] {
            let colors = sample(Some(kind));
            assert_eq!([colors[0], colors[2]], [paper; 2]);
            assert!(!seen.contains(&colors[1]), "{kind:?} dark: {dark}");
            seen.push(colors[1]);
        }
    }
}
