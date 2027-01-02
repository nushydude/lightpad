use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_CONTROL, VK_DELETE, VK_SHIFT};
use windows_sys::Win32::UI::WindowsAndMessaging::{MoveWindow, WM_CUT, WM_KEYDOWN};

use super::super::history::{surroundings, try_deletion};
use super::super::sync::triggers_shaping_mode;
use super::super::{
    DELETE_QUICKLY, EM_UNDO, QUICK_DELETIONS, apply_highlights, can_undo, check_colors,
    clipboard_text, color_visible, dirty, line_index_is_right, load, message, raw_utf16, select,
    selection, set_view, text,
};
use super::{CellGuard, HeldKeysGuard, TestHost, answer_messages, press};
use crate::highlight::HighlightSpan;

#[test]
fn bl113_deleting_in_a_very_long_line_with_emoji_is_quick_and_does_what_rich_edit_does() {
    let _quick = CellGuard::set(&DELETE_QUICKLY, Some(true));
    let host = TestHost::new();
    let start = "ab cd❤\u{fe0f}ef😀g\nhi jk";
    // Around a caret: plain text, the first and last places, a break, and next to emoji.
    let mut cases: Vec<(i32, i32, &[u16], u16, bool)> = Vec::new();
    for at in [0, 1, 3, 5, 7, 8, 9, 11, 12, 13] {
        cases.push((at, at, &[], VK_BACK, at > 0));
        cases.push((at, at, &[], VK_DELETE, true));
        cases.push((at, at, &[VK_SHIFT], VK_BACK, at > 0));
    }
    for at in 0..=15 {
        cases.push((at, at, &[VK_CONTROL], VK_BACK, false));
        cases.push((at, at, &[VK_CONTROL], VK_DELETE, false));
    }
    for (from, to) in [(0, 2), (1, 9), (12, 13)] {
        cases.push((from, to, &[VK_CONTROL], VK_BACK, false));
        cases.push((from, to, &[VK_CONTROL], VK_DELETE, false));
    }
    for (from, to) in [(0, 2), (1, 9), (5, 7), (3, 14), (12, 13)] {
        cases.push((from, to, &[], VK_BACK, true));
        cases.push((from, to, &[], VK_DELETE, true));
    }
    let mut wrong = Vec::new();
    let long = format!("{start}{}", "a,".repeat(35_000));
    for &(from, to, modifiers, key, quick) in &cases {
        let [own, exact] = [start, &long].map(|body| {
            let edit = host.edit();
            let edit = edit.hwnd();
            unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
            set_view(edit, false, 100);
            load(edit, body, false);
            let before = text(edit);
            select(edit, from, to, true);
            let count = QUICK_DELETIONS.get();
            press(edit, modifiers, key);
            let quick = QUICK_DELETIONS.get() > count;
            let sel = selection(edit);
            let now = text(edit);
            let index = line_index_is_right(edit);
            let modified = now == before || dirty(edit);
            message(edit, EM_UNDO, 0, 0);
            let undone = text(edit) == before;
            let now = now
                .strip_suffix(&"a,".repeat(35_000))
                .unwrap_or(&now)
                .to_owned();
            (now, sel.start, sel.end, index && undone && modified, quick)
        });
        let same = (&own.0, own.1, own.2) == (&exact.0, exact.1, exact.2);
        if !same || !exact.3 || (exact.4 != quick && (quick || modifiers != [VK_CONTROL])) || own.4
        {
            wrong.push((from, to, modifiers, key, own, exact));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bl115_trying_a_deletion_finds_what_rich_edit_removes() {
    let host = TestHost::new();
    let word = format!("a😀{} b", "x".repeat(200));
    let samples = [
        "ab❤\u{fe0f}cd",
        "ab 👍🏽 cd",
        "x👨\u{200d}👩\u{200d}👧y",
        "a🇦🇺🇳🇿🇫🇷b",
        "ae\u{301}\u{323}o\u{308}b",
        "a1\u{fe0f}\u{20e3}2",
        "ab שָׁלוֹם cd",
        "ab ที่นี่ cd",
        "ab नमस्ते क्षि cd",
        "a한\u{1112}\u{1161}\u{11ab}b",
        "a😀\n😀b\n\ne\u{301}\nc",
        "a😀😀 😀  😀b",
        "\u{301}a\u{200d}b\u{200b}c",
        &word,
    ];
    let mut wrong = Vec::new();
    // Text out of reach can have changed the control for good.
    for far in ["", "e\u{301}"] {
        let filler = "lorem ipsum, ".repeat(90);
        let base = format!("{far}{filler}").encode_utf16().count() as i32;
        for sample in samples {
            if !far.is_empty() && sample.encode_utf16().any(triggers_shaping_mode) {
                continue;
            }
            let edit = host.edit();
            let edit = edit.hwnd();
            unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
            load(edit, &format!("{far}{filler}{sample}{filler}"), false);
            let old = raw_utf16(edit);
            let len = sample.encode_utf16().count() as i32;
            for at in (0..=len).filter(|&at| at < 20 || at == len) {
                select(edit, 0, 0, false);
                select(edit, base + at, base + at, false);
                // RichEdit moves a caret out of a surrogate pair.
                if selection(edit).start != base + at {
                    continue;
                }
                for modifiers in [&[][..], &[VK_CONTROL][..]] {
                    for key in [VK_BACK, VK_DELETE] {
                        let _held = HeldKeysGuard::hold(modifiers);
                        let tried = try_deletion(edit, &old, (base + at) as usize, key);
                        drop(_held);
                        select(edit, base + at, base + at, false);
                        press(edit, modifiers, key);
                        let caret = selection(edit).start as usize;
                        let new = raw_utf16(edit);
                        let right = tried.is_some_and(|(start, end)| {
                            start == caret && [&old[..start], &old[end..]].concat() == new
                        });
                        if !right {
                            wrong.push((sample, far, at, modifiers, key, tried, caret));
                        }
                        message(edit, EM_UNDO, 0, 0);
                        assert_eq!(raw_utf16(edit), old);
                    }
                }
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bl115_text_that_joins_all_along_is_left_to_rich_edit() {
    let text: Vec<u16> = "😀".repeat(5_000).encode_utf16().collect();
    assert_eq!(surroundings(&text, 5_000, 64), None);
    let text: Vec<u16> = "ab😀cd".repeat(100).encode_utf16().collect();
    assert_eq!(surroundings(&text, 300, 64), Some((235, 365)));
    assert_eq!(surroundings(&text, 10, 64), Some((0, 77)));
}

#[test]
fn bl115_rich_edit_deletes_by_itself_where_it_is_faster() {
    let host = TestHost::new();
    let json = "{\"id\":123,\"name\":\"abc\"},".repeat(12_500);
    let prose = "lorem ipsum, ".repeat(25_000);
    for (body, quick) in [
        (format!("ab❤\u{fe0f}{json}"), true),
        // This emoji does not change RichEdit for good.
        (format!("ab😀{json}"), false),
        (format!("ab❤\u{fe0f}{prose}"), false),
        (format!("ab❤\u{fe0f}{}{prose}", &json[..50_000]), false),
    ] {
        let edit = host.edit();
        let edit = edit.hwnd();
        unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
        set_view(edit, false, 100);
        load(edit, &body, false);
        let count = QUICK_DELETIONS.get();
        for (at, key) in [(1, VK_BACK), (3, VK_BACK)] {
            select(edit, at, at, false);
            press(edit, &[], key);
        }
        let start: String = body.chars().take(20).collect();
        assert_eq!(
            QUICK_DELETIONS.get() - count,
            if quick { 2 } else { 0 },
            "{start}"
        );
        while can_undo(edit) {
            message(edit, EM_UNDO, 0, 0);
        }
        assert!(text(edit) == body, "{start}");
    }
}

#[test]
fn bl113_a_quick_cut_copies_first() {
    let host = TestHost::new();
    let body = format!("[a❤\u{fe0f} b]{}\nend", "a,".repeat(35_000));
    let after = body.replacen("❤\u{fe0f} ", "", 1);
    for (modifiers, key) in [
        (&[][..], 0),
        (&[VK_SHIFT][..], VK_DELETE),
        (&[VK_CONTROL][..], b'X' as u16),
    ] {
        let edit = host.edit();
        let edit = edit.hwnd();
        unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
        load(edit, &body, false);
        let count = QUICK_DELETIONS.get();
        // Another program can have the clipboard open, and then nothing may be deleted.
        for _ in 0..40 {
            select(edit, 2, 5, false);
            match key {
                0 => _ = message(edit, WM_CUT, 0, 0),
                _ => press(edit, modifiers, key),
            }
            if QUICK_DELETIONS.get() > count {
                break;
            }
            assert_eq!(text(edit), body);
            answer_messages();
        }
        assert_eq!(text(edit), after);
        let copied = (0..40).find_map(|_| {
            clipboard_text(edit).or_else(|| {
                answer_messages();
                None
            })
        });
        assert_eq!(copied, Some("❤\u{fe0f} ".encode_utf16().collect()));
        message(edit, EM_UNDO, 0, 0);
        assert_eq!(text(edit), body);
    }
}

#[test]
fn bl113_quick_deletions_keep_colours_and_undo_together() {
    let _quick = CellGuard::set(&DELETE_QUICKLY, Some(true));
    let host = TestHost::shown();
    let body = format!("[a❤\u{fe0f} b, {}2]", "\"ab\", 12, ".repeat(9_000));
    let edit = host.shown_edit(false, &body);
    let edit = edit.hwnd();
    let red = |start: i32| HighlightSpan {
        start_u16: start,
        end_u16: start + 4,
        color: 0x0000FF,
    };
    let base = body
        .encode_utf16()
        .take_while(|&unit| unit != b'"' as u16)
        .count() as i32;
    let mut spans: Vec<_> = (0..9_000).map(|at| red(base + at * 10)).collect();
    apply_highlights(edit, &spans, 0);
    color_visible(edit);
    // Before the caret is the end of a coloured string.
    let at = base + 25;
    select(edit, at, at, true);
    for _ in 0..3 {
        message(edit, WM_KEYDOWN, VK_BACK as usize, 0);
    }
    color_visible(edit);
    for span in &mut spans[3..] {
        span.start_u16 -= 3;
        span.end_u16 -= 3;
    }
    spans[2].end_u16 = at - 3;
    let (coloured, wrong) = check_colors(edit, &spans, 0);
    message(edit, EM_UNDO, 0, 0);
    let undone = text(edit) == body && !can_undo(edit);
    assert!(coloured > 0);
    assert_eq!(wrong, []);
    assert!(undone);
}
