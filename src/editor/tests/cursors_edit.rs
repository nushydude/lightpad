use std::mem::zeroed;

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    VK_BACK, VK_CONTROL, VK_DELETE, VK_ESCAPE, VK_MENU, VK_RMENU,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MSG, PM_REMOVE, PeekMessageW, WM_APP, WM_CHAR, WM_CLEAR, WM_CUT, WM_KEYDOWN, WM_PASTE,
    WM_RBUTTONDOWN,
};

use super::super::cursors::{
    apply_cursor_ops, classify_clipboard_cmd, cut_cursors_with, execute_clipboard_cmd,
    extract_nul_terminated_utf16, notify_clipboard_failed, take_cursors,
};
use super::super::{
    EM_UNDO, Selection, TEST_ALTGR_KEY, WM_APP_CLIPBOARD_FAILED, add_next_occurrence, can_redo,
    can_undo, cursor_count, has_selection, load, message, raw_utf16, remove_last_cursor, replace,
    select, select_all_occurrences, selection, selection_copy_stats, text, wide,
};
use super::{CellGuard, TestHost, press};
use crate::multi_cursor::{self, Cursors, Outcome, Sel};

#[test]
fn ctrl_d_cursors_type_delete_and_undo_as_one_step() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    load(edit, "let a = a + a;\nfoo", false);
    select(edit, 4, 4, false);
    assert_eq!(add_next_occurrence(edit), (Outcome::SelectedWord, 1));
    assert_eq!(add_next_occurrence(edit), (Outcome::Added, 2));
    assert_eq!(add_next_occurrence(edit), (Outcome::Added, 3));
    assert_eq!(add_next_occurrence(edit).0, Outcome::NoMatch);
    assert_eq!(cursor_count(edit), 3);

    for ch in "xy".encode_utf16() {
        message(edit, WM_CHAR, ch as usize, 0);
    }
    assert_eq!(text(edit), "let xy = xy + xy;\nfoo");
    message(edit, WM_KEYDOWN, VK_BACK as usize, 0);
    message(edit, WM_CHAR, 0x08, 0);
    assert_eq!(text(edit), "let x = x + x;\nfoo");
    assert_eq!(cursor_count(edit), 3);

    message(edit, EM_UNDO, 0, 0);
    assert_eq!(text(edit), "let xy = xy + xy;\nfoo");
    assert_eq!(cursor_count(edit), 1, "undo drops the extra cursors");

    select(edit, 4, 4, false);
    add_next_occurrence(edit);
    add_next_occurrence(edit);
    assert_eq!(remove_last_cursor(edit), 1);
    add_next_occurrence(edit);
    message(edit, WM_KEYDOWN, VK_ESCAPE as usize, 0);
    assert_eq!(cursor_count(edit), 1);
    assert_eq!(selection(edit), Selection { start: 9, end: 11 });

    select(edit, 0, 0, false);
    assert_eq!(select_all_occurrences(edit), (Outcome::SelectedWord, 1));
    select(edit, 4, 4, false);
    assert_eq!(select_all_occurrences(edit), (Outcome::Added, 3));
    replace(edit, "z");
    assert_eq!(cursor_count(edit), 1, "outside edits clear the cursors");
}

#[test]
fn altgr_characters_reach_every_cursor() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    let _altgr = CellGuard::set(&TEST_ALTGR_KEY, Some(b'F' as u16));
    load(edit, "x x x", false);
    select(edit, 0, 1, false);
    select_all_occurrences(edit);
    let altgr = [VK_CONTROL, VK_MENU, VK_RMENU];
    press(edit, &altgr, VK_CONTROL);
    press(edit, &altgr, VK_MENU);
    press(edit, &altgr, b'F' as u16);
    assert_eq!(cursor_count(edit), 3);
    message(edit, WM_CHAR, '[' as usize, 1);
    assert_eq!(text(edit), "[ [ [");
    // A combination that types nothing still drops to one cursor.
    press(edit, &altgr, b'G' as u16);
    assert_eq!(cursor_count(edit), 1);
}

#[test]
fn extract_nul_terminated_utf16_enforces_bounds_and_terminator() {
    assert_eq!(extract_nul_terminated_utf16(&[]), None);
    assert_eq!(
        extract_nul_terminated_utf16(&[b'a' as u16, b'b' as u16]),
        None
    );
    assert_eq!(extract_nul_terminated_utf16(&[0]), Some(Vec::new()));
    assert_eq!(
        extract_nul_terminated_utf16(&[b'h' as u16, b'i' as u16, 0, b'z' as u16]),
        Some(vec![b'h' as u16, b'i' as u16])
    );
    let mut emoji: Vec<u16> = "a😀\r\nb".encode_utf16().collect();
    assert_eq!(extract_nul_terminated_utf16(&emoji), None);
    emoji.push(0);
    emoji.push(b'!' as u16);
    assert_eq!(
        extract_nul_terminated_utf16(&emoji),
        Some("a😀\r\nb".encode_utf16().collect())
    );
}

#[test]
fn multi_cursor_cut_routes_preserve_text_and_selections_on_clipboard_failure() {
    let doc: Vec<u16> = "alpha one\ralpha two".encode_utf16().collect();
    let initial_cursors = Cursors {
        sels: vec![Sel::range(0, 5), Sel::range(10, 15)],
        whole_word: false,
        preferred_col: None,
    };
    let routes = [
        (WM_CUT, 0usize, false, false, false, false),
        (WM_KEYDOWN, VK_DELETE as usize, false, true, false, false),
        (WM_KEYDOWN, b'X' as usize, true, false, false, true),
    ];

    for &(msg, w, ctrl, shift, alt, expected_swallow) in &routes {
        let cmd = classify_clipboard_cmd(msg, w, ctrl, shift, alt).expect("cut route");
        let mut cursors = initial_cursors.clone();
        let res = execute_clipboard_cmd(cmd, &mut cursors, &doc, || None, |_| false);
        assert!(res.clipboard_failed);
        assert!(res.ops.is_empty());
        assert_eq!(res.swallow_next, expected_swallow);
        assert_eq!(cursors, initial_cursors);
        assert_eq!(multi_cursor::apply_ops(&doc, &res.ops), doc);
    }
}

#[test]
fn multi_cursor_cut_routes_write_clipboard_and_undo_as_single_batch() {
    let doc: Vec<u16> = "alpha one\ralpha two".encode_utf16().collect();
    let initial_cursors = Cursors {
        sels: vec![Sel::range(0, 5), Sel::range(10, 15)],
        whole_word: false,
        preferred_col: None,
    };
    let routes = [
        (WM_CUT, 0usize, false, false, false),
        (WM_KEYDOWN, VK_DELETE as usize, false, true, false),
        (WM_KEYDOWN, b'X' as usize, true, false, false),
    ];

    for &(msg, w, ctrl, shift, alt) in &routes {
        let cmd = classify_clipboard_cmd(msg, w, ctrl, shift, alt).expect("cut route");
        let mut cursors = initial_cursors.clone();
        let mut written = None;
        let res = execute_clipboard_cmd(
            cmd,
            &mut cursors,
            &doc,
            || None,
            |units| {
                written = Some(units.to_vec());
                true
            },
        );
        assert!(!res.clipboard_failed);
        assert_eq!(written, Some("alpha\r\nalpha".encode_utf16().collect()));
        assert_eq!(
            multi_cursor::apply_ops(&doc, &res.ops),
            " one\r two".encode_utf16().collect::<Vec<u16>>()
        );
        assert_eq!(cursors.sels, vec![Sel::caret(0), Sel::caret(5)]);
    }

    // Empty selections do not attempt clipboard write or emit failure.
    let mut empty_cursors = Cursors {
        sels: vec![Sel::caret(0), Sel::caret(10)],
        whole_word: false,
        preferred_col: None,
    };
    let mut write_called = false;
    let cut = cut_cursors_with(&mut empty_cursors, &doc, |_| {
        write_called = true;
        false
    });
    assert!(!write_called);
    assert!(!cut.clipboard_failed);
    assert!(cut.ops.is_empty());

    // Applying cut ops on a live RichEdit control undoes as a single undo step.
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    load(edit, "alpha one\nalpha two", false);
    select(edit, 0, 0, false);
    assert_eq!(select_all_occurrences(edit), (Outcome::Added, 2));
    let mut live_cursors = take_cursors(edit).unwrap();
    let units = raw_utf16(edit);
    let cut = cut_cursors_with(&mut live_cursors, &units, |_| true);
    assert!(!cut.clipboard_failed);
    apply_cursor_ops(edit, live_cursors, cut.ops);
    assert_eq!(text(edit), " one\n two");
    message(edit, EM_UNDO, 0, 0);
    assert_eq!(text(edit), "alpha one\nalpha two");
}

#[test]
fn multi_cursor_paste_handles_empty_unreadable_unterminated_and_terminated() {
    let doc: Vec<u16> = "xx yy".encode_utf16().collect();
    let initial_cursors = Cursors {
        sels: vec![Sel::range(0, 2), Sel::range(3, 5)],
        whole_word: false,
        preferred_col: None,
    };
    let paste_cmd = classify_clipboard_cmd(WM_PASTE, 0, false, false, false).unwrap();

    // Unreadable clipboard (OpenClipboard / GetClipboardData / GlobalLock failed)
    let mut c1 = initial_cursors.clone();
    let r1 = execute_clipboard_cmd(paste_cmd, &mut c1, &doc, || None, |_| false);
    assert!(r1.ops.is_empty());
    assert_eq!(c1, initial_cursors);

    // Empty raw allocation (no NUL)
    let mut c2 = initial_cursors.clone();
    let r2 = execute_clipboard_cmd(
        paste_cmd,
        &mut c2,
        &doc,
        || extract_nul_terminated_utf16(&[]),
        |_| false,
    );
    assert!(r2.ops.is_empty());
    assert_eq!(c2, initial_cursors);

    // NUL-terminated empty string
    let mut c3 = initial_cursors.clone();
    let r3 = execute_clipboard_cmd(
        paste_cmd,
        &mut c3,
        &doc,
        || extract_nul_terminated_utf16(&[0]),
        |_| false,
    );
    assert!(r3.ops.is_empty());
    assert_eq!(c3, initial_cursors);

    // Unterminated payload within GlobalSize extent
    let mut c4 = initial_cursors.clone();
    let unterminated: Vec<u16> = "bad".encode_utf16().collect();
    let r4 = execute_clipboard_cmd(
        paste_cmd,
        &mut c4,
        &doc,
        || extract_nul_terminated_utf16(&unterminated),
        |_| false,
    );
    assert!(r4.ops.is_empty());
    assert_eq!(c4, initial_cursors);

    // Valid NUL-terminated multi-line payload splits one line per cursor
    let mut c5 = initial_cursors.clone();
    let mut valid_multi: Vec<u16> = "11\r\n22".encode_utf16().collect();
    valid_multi.push(0);
    valid_multi.push(b'X' as u16); // trailing garbage after NUL ignored
    let r5 = execute_clipboard_cmd(
        paste_cmd,
        &mut c5,
        &doc,
        || extract_nul_terminated_utf16(&valid_multi),
        |_| false,
    );
    assert_eq!(
        multi_cursor::apply_ops(&doc, &r5.ops),
        "11 22".encode_utf16().collect::<Vec<u16>>()
    );

    // Valid NUL-terminated single-line payload inserts at every cursor
    let mut c6 = initial_cursors;
    let valid_single = wide("ok");
    let r6 = execute_clipboard_cmd(
        paste_cmd,
        &mut c6,
        &doc,
        || extract_nul_terminated_utf16(&valid_single),
        |_| false,
    );
    assert_eq!(
        multi_cursor::apply_ops(&doc, &r6.ops),
        "ok ok".encode_utf16().collect::<Vec<u16>>()
    );
}

#[test]
fn clipboard_failure_posts_wm_app_clipboard_failed_to_parent() {
    assert_eq!(WM_APP_CLIPBOARD_FAILED, WM_APP + 0x55);
    let host = TestHost::new();
    let edit = host.edit();
    notify_clipboard_failed(edit.hwnd());
    let mut msg: MSG = unsafe { zeroed() };
    let got = unsafe {
        PeekMessageW(
            &mut msg,
            host.hwnd(),
            WM_APP_CLIPBOARD_FAILED,
            WM_APP_CLIPBOARD_FAILED,
            PM_REMOVE,
        )
    };
    assert_ne!(got, 0);
    assert_eq!(msg.message, WM_APP_CLIPBOARD_FAILED);
}

#[test]
fn can_undo_can_redo_and_selection_copy_stats_track_single_and_multi_cursor() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    load(edit, "alpha beta alpha", false);
    assert!(!can_undo(edit));
    assert!(!can_redo(edit));
    assert!(!has_selection(edit));
    assert_eq!(selection_copy_stats(edit), (0, 1));

    // Single-cursor edit enables Undo, then Undo enables Redo.
    select(edit, 6, 10, false);
    assert!(has_selection(edit));
    assert_eq!(selection_copy_stats(edit), (4, 1));
    replace(edit, "gamma");
    assert!(can_undo(edit));
    assert!(!can_redo(edit));
    message(edit, EM_UNDO, 0, 0);
    assert!(can_redo(edit));

    // Multi-cursor selections report aggregate character count and cursor count.
    select(edit, 0, 5, false); // "alpha"
    let (_, count) = add_next_occurrence(edit);
    assert_eq!(count, 2);
    assert!(has_selection(edit));
    assert_eq!(selection_copy_stats(edit), (10, 2));
}

#[test]
fn right_click_preserves_multi_cursor_and_wm_clear_deletes_all_selections() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    load(edit, "foo bar foo", false);
    select(edit, 0, 3, false); // "foo"
    let (_, count) = add_next_occurrence(edit);
    assert_eq!(count, 2);

    // Right-clicking does not collapse active multi-cursors.
    message(edit, WM_RBUTTONDOWN, 0, 0);
    assert_eq!(cursor_count(edit), 2);
    assert!(has_selection(edit));

    // WM_CLEAR deletes all multi-cursor selections atomically.
    message(edit, WM_CLEAR, 0, 0);
    assert_eq!(text(edit), " bar ");
    assert!(!has_selection(edit));
}
