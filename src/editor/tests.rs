use crate::diff::{DiffBand, DiffKind};
use crate::highlight::HighlightSpan;
use crate::multi_cursor::{self, Cursors, Outcome, Sel};
use windows_sys::Win32::{
    Graphics::Gdi::{
        CreateCompatibleBitmap, CreateCompatibleDC, CreateSolidBrush, DeleteDC, DeleteObject,
        FillRect, GetDC, ReleaseDC, SelectObject,
    },
    UI::Input::KeyboardAndMouse::{VK_DOWN, VK_ESCAPE, VK_LEFT, VK_RIGHT, VK_RMENU, VK_UP},
};

use super::cursors::{
    ClipboardAction, ClipboardCmd, apply_cursor_ops, classify_clipboard_cmd, cut_cursors_with,
    execute_clipboard_cmd, extract_nul_terminated_utf16, normalize_breaks, notify_clipboard_failed,
    paste_cursors_with, take_cursors,
};
use super::history::{records_natively, start_history, surroundings, try_deletion};
use super::line_index::{
    LineIndex, line_index_builds, logical_caret_utf16, logical_line_offset_utf16,
};
use super::overlays::{
    AlphaTinter, MAX_OCCURRENCE_HITS, MAX_OCCURRENCE_SCAN, bracket_pair_at, draw_visual_overlays,
    find_matching_bracket, find_selection_occurrences, occurrences_of, visible_diff_rows,
};
use super::preview::{CFM_BOLD, CFM_LINK, EditStream, GET_CHAR_FORMAT};
use super::sync::{changed_span, lock_shaping_mode, triggers_shaping_mode};
use super::*;

#[test]
fn char_format_struct_matches_win32_layout() {
    assert_eq!(size_of::<CharFormatW>(), 92);
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(size_of::<EditStream>(), 20);
        assert_eq!(size_of::<GetText>(), 28);
        assert_eq!(size_of::<EnLink>(), 52);
        assert_eq!(std::mem::offset_of!(EnLink, range), 44);
    }
    #[cfg(target_pointer_width = "32")]
    {
        assert_eq!(size_of::<EditStream>(), 12);
        assert_eq!(size_of::<GetText>(), 20);
        assert_eq!(size_of::<EnLink>(), 32);
        assert_eq!(std::mem::offset_of!(EnLink, range), 24);
    }
}

fn type_text(edit: HWND, text: &str) {
    for unit in text.encode_utf16() {
        message(edit, WM_CHAR, unit as usize, 0);
    }
}

fn test_host() -> HWND {
    serialize_richedit_tests();
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleInitialize(reserved: *const std::ffi::c_void) -> i32;
    }
    unsafe {
        // Without it RichEdit crashes when a control with CJK text is destroyed.
        OleInitialize(null());
        windows_sys::Win32::System::LibraryLoader::LoadLibraryW(windows_sys::w!("Msftedit.dll"));
        CreateWindowExW(
            0,
            windows_sys::w!("STATIC"),
            windows_sys::w!(""),
            WS_POPUP,
            0,
            0,
            400,
            300,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        )
    }
}

#[test]
fn ctrl_d_cursors_type_delete_and_undo_as_one_step() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    assert!(!edit.is_null());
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
    unsafe { DestroyWindow(host) };
}

#[test]
fn preview_renders_markdown_with_formatting_and_links() {
    let host = test_host();
    let preview = create_preview(host, null_mut(), null_mut());
    assert!(!preview.is_null());
    let md = "# 🔄 Title\n\n---\n\n| Col1 | Col2 |\n|---|---|\n| | [cell](https://cell.example) |\n\n> Quoted\n\n```rust\nlet x = 1;\n```\n\nSee [site](https://example.com)!\n";
    let rendered = crate::markdown_preview::render(md, Default::default());
    render_preview(preview, &rendered);

    let body = text(preview);
    assert!(body.contains("Title"));
    assert!(body.contains("cell"));
    assert!(body.contains("Quoted"));
    assert!(body.contains("let x = 1;"));
    assert!(body.contains("See site!"));

    let mut cf: CharFormatW = unsafe { zeroed() };
    cf.cb_size = size_of::<CharFormatW>() as u32;
    // H1 starts at cp 2 (after `\trowd`).
    select(preview, 2, 10, false);
    message(
        preview,
        GET_CHAR_FORMAT,
        SCF_SELECTION,
        &mut cf as *mut _ as isize,
    );
    assert_ne!(cf.dw_effects & CFM_BOLD, 0);

    // Verify every recorded link has CFM_LINK on its exact character range and NOT before/after.
    assert_eq!(rendered.links.len(), 2);
    for link in &rendered.links {
        let mut range_cf: CharFormatW = unsafe { zeroed() };
        range_cf.cb_size = size_of::<CharFormatW>() as u32;
        select(preview, link.start as i32, link.end as i32, false);
        message(
            preview,
            GET_CHAR_FORMAT,
            SCF_SELECTION,
            &mut range_cf as *mut _ as isize,
        );
        assert_ne!(
            range_cf.dw_effects & CFM_LINK,
            0,
            "missing link on {}",
            link.url
        );

        let mut after_cf: CharFormatW = unsafe { zeroed() };
        after_cf.cb_size = size_of::<CharFormatW>() as u32;
        select(preview, link.end as i32, link.end as i32 + 1, false);
        message(
            preview,
            GET_CHAR_FORMAT,
            SCF_SELECTION,
            &mut after_cf as *mut _ as isize,
        );
        assert_eq!(
            after_cf.dw_effects & CFM_LINK,
            0,
            "link leaked past {}",
            link.url
        );
    }
    assert!(is_read_only(preview));
    unsafe { DestroyWindow(host) };
}

fn shown_host() -> HWND {
    let host = test_host();
    unsafe {
        MoveWindow(host, 0, 0, 700, 500, 0);
        ShowWindow(host, SW_SHOWNOACTIVATE);
    }
    host
}

fn shown_edit(host: HWND, wrap: bool, body: &str) -> HWND {
    let edit = create(host, null_mut(), null_mut());
    unsafe {
        MoveWindow(edit, 0, 0, 700, 500, 0);
        ShowWindow(edit, SW_SHOWNOACTIVATE);
    }
    set_view(edit, wrap, 100);
    load(edit, body, false);
    edit
}

fn scroll_pos(control: HWND) -> (i32, i32) {
    let mut at = POINT { x: 0, y: 0 };
    message(control, GET_SCROLL_POS, 0, &mut at as *mut POINT as isize);
    (at.x, at.y)
}

#[test]
fn bl049_whatever_is_shown_has_its_colours() {
    use crate::document::Language;
    let host = shown_host();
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
            let edit = shown_edit(host, wrap, body);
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
            unsafe { DestroyWindow(edit) };
        }
    }
    unsafe { DestroyWindow(host) };
}

#[test]
fn bl049_colouring_is_not_an_edit() {
    let host = shown_host();
    let body = "let a = \"b\"; // note\n".repeat(2_000);
    for wrap in [false, true] {
        let edit = shown_edit(host, wrap, &body);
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
        let spans = crate::highlight::tokenize(crate::document::Language::Rust, &text(edit), false);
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
        unsafe { DestroyWindow(edit) };
    }
    unsafe { DestroyWindow(host) };
}

#[test]
fn bl049_colouring_keeps_the_caret_end_of_a_selection() {
    let host = shown_host();
    let body = "let a = \"b\";\n".repeat(20);
    let spans = crate::highlight::tokenize(crate::document::Language::Rust, &body, false);
    let edit = shown_edit(host, false, &body);
    for (anchor, active, moved) in [(9, 3, (4, 9)), (3, 9, (3, 10))] {
        // Real keyboard or focus activity can take the made-up Shift away; then try again.
        let mut held = false;
        for _ in 0..100 {
            message(edit, EM_SETSEL, anchor, active);
            apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
            // Shift+Right moves the end that has the caret.
            hold_keys(&[VK_SHIFT]);
            message(edit, WM_KEYDOWN, VK_RIGHT as usize, 0);
            held = unsafe { GetKeyState(VK_SHIFT as i32) } < 0;
            hold_keys(&[]);
            if held {
                break;
            }
        }
        assert!(held);
        let sel = selection(edit);
        assert_eq!((sel.start, sel.end), moved);
    }
    unsafe { DestroyWindow(host) };
}

#[test]
fn bl049_colouring_leaves_the_view_when_the_caret_is_off_screen() {
    let host = shown_host();
    let body = "let a = \"b\"; // note\n".repeat(2_000);
    let spans = crate::highlight::tokenize(crate::document::Language::Rust, &body, false);
    for hidden in [false, true] {
        for wrap in [false, true] {
            let edit = shown_edit(host, wrap, &body);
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
            unsafe { DestroyWindow(edit) };
        }
    }
    unsafe { DestroyWindow(host) };
}

#[test]
fn tom_suspend_preserves_undo_for_highlights() {
    unsafe {
        windows_sys::Win32::System::LibraryLoader::LoadLibraryW(windows_sys::w!("Msftedit.dll"));
    }
    serialize_richedit_tests();
    let host = unsafe {
        CreateWindowExW(
            0,
            windows_sys::w!("STATIC"),
            windows_sys::w!(""),
            WS_POPUP,
            0,
            0,
            200,
            200,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        )
    };
    let edit = create(host, null_mut(), null_mut());
    assert!(!edit.is_null());
    load(edit, "{\"a\": 42}", false);
    select(edit, 6, 8, false);
    replace(edit, "43");
    assert_eq!(text(edit), "{\"a\": 43}");
    let spans = crate::highlight::tokenize(crate::document::Language::Json, "{\"a\": 43}", false);
    assert!(!spans.is_empty());
    apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
    assert!(dirty(edit));
    message(edit, EM_UNDO, 0, 0);
    let after_undo_1 = text(edit);
    unsafe { DestroyWindow(host) };
    assert_eq!(after_undo_1, "{\"a\": 42}");
}

#[test]
fn loaded_typed_and_pasted_text_uses_the_theme_ink() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    for dark in [true, false] {
        let expected = Some(crate::highlight::default_color(dark));
        set_background(edit, 0, dark);
        for body in ["hello\nworld", ""] {
            load(edit, body, false);
            assert!(!dirty(edit) && !can_undo(edit));
            let len = length(edit);
            assert_eq!(ink(edit, 0, len), expected, "loaded, dark={dark}");
            select(edit, len, len, false);
            message(edit, WM_CHAR, 'x' as usize, 0);
            replace(edit, "yz\nw");
            assert_eq!(ink(edit, 0, length(edit)), expected, "typed, dark={dark}");
            select(edit, 0, -1, false);
            replace(edit, "again");
            assert_eq!(ink(edit, 0, 5), expected, "replaced, dark={dark}");
        }
        load(edit, "page", true);
        assert_eq!(ink(edit, 0, 4), expected, "read-only, dark={dark}");
    }
    unsafe { DestroyWindow(host) };
}

fn press(edit: HWND, modifiers: &[u16], key: u16) {
    hold_keys(modifiers);
    message(edit, WM_KEYDOWN, key as usize, 1);
    // What TranslateMessage would post for Enter, Backspace, and Ctrl+letter.
    let ctrl = modifiers.contains(&VK_CONTROL);
    let alt = modifiers.contains(&VK_MENU);
    if key == VK_RETURN && !alt {
        message(edit, WM_CHAR, 0x0D, 1);
    } else if key == VK_BACK && !alt {
        message(edit, WM_CHAR, if ctrl { 0x7F } else { 0x08 }, 1);
    } else if ctrl && !alt && (b'A' as u16..=b'Z' as u16).contains(&key) {
        message(edit, WM_CHAR, (key & 0x1F) as usize, 1);
    }
    hold_keys(&[]);
}

#[test]
fn rtf_source_stays_plain_text() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    let rtf = "{\\rtf1\\ansi hello \\b bold\\b0 é😀}\n";
    load(edit, rtf, false);
    assert_eq!(text(edit), rtf);
    assert!(!dirty(edit) && !can_undo(edit));
    assert_eq!(selection(edit), Selection { start: 0, end: 0 });

    // Whole-document transforms and pastes go through `replace`.
    select(edit, 0, -1, false);
    replace(edit, rtf);
    assert_eq!(text(edit), rtf);
    assert!(dirty(edit));
    load(edit, "abc", false);
    select(edit, 1, 2, false);
    replace(edit, rtf);
    assert_eq!(text(edit), format!("a{rtf}c"));
    let caret = 1 + rtf.encode_utf16().count() as i32;
    assert_eq!(
        selection(edit),
        Selection {
            start: caret,
            end: caret
        }
    );
    message(edit, EM_UNDO, 0, 0);
    assert_eq!(text(edit), "abc");

    load(edit, "x x", false);
    select(edit, 0, 1, false);
    select_all_occurrences(edit);
    let mut cursors = take_cursors(edit).unwrap();
    let clip = normalize_breaks(&rtf.encode_utf16().collect::<Vec<_>>());
    let ops = cursors.insert(&clip);
    apply_cursor_ops(edit, cursors, ops);
    assert_eq!(text(edit), format!("{rtf} {rtf}"));
    message(edit, EM_UNDO, 0, 0);
    assert_eq!(text(edit), "x x");
    unsafe { DestroyWindow(host) };
}

#[test]
fn load_keeps_pairs_and_line_breaks_across_stream_chunks() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    for lead in ["", "a", "ab", "abc"] {
        let body = format!("{lead}{}", "😀\r\nx漢\n".repeat(4_000));
        load(edit, &body, false);
        assert!(text(edit) == body.replace("\r\n", "\n"), "lead {lead:?}");
    }
    unsafe { DestroyWindow(host) };
}

#[test]
fn altgr_is_text_only_when_the_right_alt_key_types_something() {
    assert!(is_altgr_text(true, true, true, true));
    assert!(!is_altgr_text(true, true, false, true), "left Ctrl+Alt");
    assert!(!is_altgr_text(true, true, true, false), "no character");
    assert!(!is_altgr_text(true, false, false, true), "Ctrl only");
    assert!(!is_altgr_text(false, true, true, true), "Alt only");

    assert!(is_typed_text(1, b'[' as u16));
    assert!(is_typed_text(-1, 0), "dead key");
    assert!(!is_typed_text(0, 0), "no mapping");
    assert!(!is_typed_text(1, 0x06), "control code");
    // Arrow keys type nothing on any layout, so Ctrl+Alt+Up/Down keep working.
    assert!(!ctrl_alt_types_text(VK_UP) && !ctrl_alt_types_text(VK_DOWN));
}

#[test]
fn altgr_characters_reach_every_cursor() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    TEST_ALTGR_KEY.set(Some(b'F' as u16));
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
    TEST_ALTGR_KEY.set(None);
    unsafe { DestroyWindow(host) };
}

#[test]
fn paste_and_format_keys_are_classified() {
    // Ctrl+Shift+V pastes at every caret too (BL-079).
    for shift in [false, true] {
        assert_eq!(
            classify_clipboard_cmd(WM_KEYDOWN, b'V' as usize, true, shift, false),
            Some(ClipboardCmd {
                action: ClipboardAction::Paste,
                swallow_char: true,
            })
        );
    }
    let v = b'V' as u16;
    assert!(is_rich_paste(VK_INSERT, false, true, false));
    assert!(is_rich_paste(v, true, false, false) && is_rich_paste(v, true, true, false));
    assert!(!is_rich_paste(VK_INSERT, true, false, false), "copy");
    assert!(!is_rich_paste(v, true, false, true), "Ctrl+Alt");
    assert!(!is_rich_paste(v, false, true, false), "typing");
    for key in "ACVXYZ".bytes() {
        assert!(!is_format_shortcut(key as u16, true, false, false));
    }
    assert!(
        is_format_shortcut(b'A' as u16, true, true, false),
        "all caps"
    );
    assert!(is_format_shortcut(b'E' as u16, true, false, false));
    assert!(!is_format_shortcut(b'E' as u16, true, false, true), "AltGr");
    assert!(!is_format_shortcut(b'E' as u16, false, false, false));
    assert!(!is_format_shortcut(VK_LEFT, true, false, false));
}

#[test]
fn shift_enter_inserts_an_ordinary_line_break() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    load(edit, "ab\n  cd", false);
    select(edit, 1, 1, false);
    press(edit, &[VK_SHIFT], VK_RETURN);
    assert_eq!(text(edit), "a\nb\n  cd");
    message(edit, EM_UNDO, 0, 0);
    assert_eq!(text(edit), "ab\n  cd");
    select(edit, 6, 6, false);
    press(edit, &[VK_SHIFT], VK_RETURN);
    assert_eq!(text(edit), "ab\n  c\n  d");
    load(edit, "ab", true);
    press(edit, &[VK_SHIFT], VK_RETURN);
    assert_eq!(text(edit), "ab");
    unsafe { DestroyWindow(host) };
}

#[test]
fn formatting_shortcuts_change_nothing() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    for shift in [false, true] {
        for key in "BDEFGHIJKLMNOPQRSTUVW125\u{BB}".chars() {
            if key == 'V' || (shift && key.is_ascii_digit()) {
                continue;
            }
            load(edit, "one two\nthree", false);
            select(edit, 1, 5, false);
            let mods: &[u16] = if shift {
                &[VK_CONTROL, VK_SHIFT]
            } else {
                &[VK_CONTROL]
            };
            press(edit, mods, key as u16);
            assert_eq!(text(edit), "one two\nthree", "{key:?} shift={shift}");
            assert!(!can_undo(edit), "{key:?} shift={shift}");
            message(edit, WM_CHAR, 'z' as usize, 1);
            assert_eq!(text(edit), "ozwo\nthree", "{key:?} shift={shift}");
        }
    }
    unsafe { DestroyWindow(host) };
}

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
fn text_prefix_reads_bounded_utf16_range() {
    unsafe {
        windows_sys::Win32::System::LibraryLoader::LoadLibraryW(windows_sys::w!("Msftedit.dll"));
    }
    serialize_richedit_tests();
    let host = unsafe {
        CreateWindowExW(
            0,
            windows_sys::w!("STATIC"),
            windows_sys::w!(""),
            WS_POPUP,
            0,
            0,
            200,
            200,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        )
    };
    let edit = create(host, null_mut(), null_mut());
    assert!(!edit.is_null());
    load(edit, "hello 😀\nworld", false);
    assert_eq!(text_prefix(edit, 5), "hello");
    assert_eq!(text_prefix(edit, 64), "hello 😀\nworld");
    unsafe { DestroyWindow(host) };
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
fn bl052_undo_is_exact_in_a_very_long_line_next_to_joined_characters() {
    let host = test_host();
    let mut wrong = Vec::new();
    let row = "a,".repeat(35_000);
    for (old, new) in [
        // The edit is far from the caret, spans the whole line, adds the first emoji, or
        // repeats a long line that has one.
        (
            format!("a❤\u{fe0f} b\n{row}2]"),
            format!("a❤\u{fe0f} b\n{row}3]"),
        ),
        (
            format!("[a❤\u{fe0f} b,{row}2]"),
            format!("// [a❤\u{fe0f} b,{row}3]"),
        ),
        (
            format!("[a❤\u{fe0f} b,{row}2]"),
            format!("// [a❤\u{fe0f} b,{row}2]"),
        ),
        (
            format!("[a❤\u{fe0f} b,{row}2]\n"),
            format!("[a❤\u{fe0f} b,{row}2]\n// "),
        ),
        (format!("{row}2]"), format!("{row}❤\u{fe0f}")),
        (
            format!("a❤\u{fe0f} b,{row}\n"),
            format!("a❤\u{fe0f} b,{row}\na❤\u{fe0f} b,{row}\n"),
        ),
    ] {
        for at in [100, 59_000, 90_000] {
            let edit = create(host, null_mut(), null_mut());
            set_view(edit, false, 100);
            unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
            load(edit, &old, false);
            select(edit, at, at, false);
            replace_text(edit, &new);
            let edited = text(edit) == new;
            message(edit, EM_UNDO, 0, 0);
            let undone = text(edit) == old;
            let sel = selection(edit);
            let caret = sel.start == sel.end;
            if !(edited && undone && caret) {
                wrong.push((new.len(), at, edited, undone, caret));
            }
            unsafe { DestroyWindow(edit) };
        }
    }
    unsafe { DestroyWindow(host) };
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// Undoes and redoes everything: each step must give a text that the edits went through.
fn check_history(edit: HWND, seen: &[String]) -> Result<(), String> {
    let find = |text: &String| seen.iter().position(|old| old == text);
    let mut at = seen.len() - 1;
    for (command, end) in [(EM_UNDO, 0), (REDO, seen.len() - 1), (EM_UNDO, 0)] {
        let possible = || match command {
            EM_UNDO => can_undo(edit),
            _ => can_redo(edit),
        };
        let mut steps = 0;
        while possible() {
            message(edit, command, 0, 0);
            steps += 1;
            let now = text(edit);
            let next = find(&now).ok_or(format!("{command} {steps}: wrong text"))?;
            if (command == EM_UNDO) != (next < at) || next == at {
                return Err(format!("{command} {steps}: from {at} to {next}"));
            }
            at = next;
            let sel = selection(edit);
            if sel.start != sel.end {
                return Err(format!("{command} {steps}: selected {sel:?}"));
            }
            if !line_index_is_right(edit) {
                return Err(format!("{command} {steps}: line index"));
            }
        }
        if at != end {
            return Err(format!("{command}: stopped at {at} after {steps}"));
        }
    }
    Ok(())
}

#[test]
fn bl109_history_is_exact_in_very_long_lines_with_emoji() {
    check_long_line_history(false);
}

#[test]
fn bl109_history_is_exact_in_very_long_wrapped_lines_with_emoji() {
    check_long_line_history(true);
}

fn check_long_line_history(wrap: bool) {
    type Edit = fn(HWND);
    fn at(edit: HWND, at: i32) {
        select(edit, at, at, true);
    }
    let row = "a,".repeat(35_000);
    let long = format!("[a❤\u{fe0f} b,{row}👩\u{200d}💻2]\nnext");
    let split = format!(
        "[a❤\u{fe0f} b,\n{}\n2]",
        format!("{}\n", "a,".repeat(9_000)).repeat(4)
    );
    let short = "[a❤\u{fe0f} b]\nplain\n".to_owned();
    let ascii = format!("{row}\nnext");
    let cases: &[(&str, &String, &[Edit])] = &[
        (
            "replace twice",
            &long,
            &[
                |e| {
                    replace_text(e, &text(e).replace("2]", "3]"));
                },
                |e| {
                    replace_text(e, &text(e).replace("[a", "// [a"));
                },
            ],
        ),
        (
            "typing",
            &long,
            &[
                |e| {
                    at(e, 10);
                    type_text(e, "xyz");
                },
                |e| {
                    at(e, 69_000);
                    type_text(e, "q");
                },
                |e| {
                    at(e, 40_000);
                    message(e, WM_KEYDOWN, VK_BACK as usize, 0);
                },
                |e| {
                    at(e, 2);
                    type_text(e, "👍🏽");
                },
                |e| {
                    at(e, length(e));
                    type_text(e, "end");
                },
            ],
        ),
        (
            "enter and join",
            &long,
            &[
                |e| {
                    at(e, 30_000);
                    message(e, WM_KEYDOWN, VK_RETURN as usize, 0);
                    message(e, WM_CHAR, 13, 0);
                },
                |e| {
                    at(e, 30_001);
                    message(e, WM_KEYDOWN, VK_BACK as usize, 0);
                    // Or this would be the first text again.
                    message(e, WM_KEYDOWN, VK_BACK as usize, 0);
                },
                |e| {
                    select(e, 5, 60_000, false);
                    message(e, WM_CLEAR, 0, 0);
                },
            ],
        ),
        (
            "minify",
            &split,
            &[
                |e| {
                    at(e, 3);
                    type_text(e, "k");
                },
                |e| {
                    replace_text(e, &text(e).replace('\n', ""));
                },
                |e| {
                    at(e, 5);
                    type_text(e, "k");
                },
            ],
        ),
        (
            "format",
            &long,
            &[
                |e| {
                    replace_text(e, &text(e).replace("a,a,a,a,", "a,a,a,a,\n"));
                },
                |e| {
                    at(e, 5);
                    type_text(e, "k");
                },
                |e| {
                    replace_text(e, &text(e).replace('\n', ""));
                },
            ],
        ),
        (
            "insert",
            &short,
            &[
                |e| {
                    at(e, 1);
                    type_text(e, "k");
                },
                |e| {
                    at(e, length(e));
                    replace(e, &format!("❤\u{fe0f}{}", "b,".repeat(35_000)));
                },
                |e| {
                    at(e, 0);
                    type_text(e, "k");
                },
            ],
        ),
        (
            "insert by command",
            &short,
            &[
                |e| {
                    at(e, length(e));
                    replace_text(e, &format!("{}{}❤\u{fe0f}", text(e), "b,".repeat(35_000)));
                },
                |e| {
                    at(e, 0);
                    replace_text(e, &format!("{}{}", "c;".repeat(35_000), text(e)));
                },
            ],
        ),
        (
            "first emoji",
            &ascii,
            &[
                |e| {
                    at(e, 100);
                    type_text(e, "❤\u{fe0f}");
                },
                |e| {
                    at(e, 60_100);
                    type_text(e, "👍🏽");
                },
            ],
        ),
        (
            "wrap changes",
            &long,
            &[
                |e| {
                    at(e, 9);
                    type_text(e, "k");
                },
                |e| {
                    let on = message(e, EM_GETLINECOUNT, 0, 0) > 2;
                    set_view(e, !on, 100);
                    at(e, 50_000);
                    type_text(e, "k");
                },
                |e| {
                    let on = message(e, EM_GETLINECOUNT, 0, 0) > 2;
                    set_view(e, !on, 100);
                    replace_text(e, &text(e).replace("2]", "3]"));
                },
            ],
        ),
        (
            "several cursors",
            &long,
            &[|e| {
                at(e, 1);
                store_cursors(
                    e,
                    Cursors {
                        whole_word: false,
                        preferred_col: None,
                        sels: vec![Sel::caret(1), Sel::caret(40_000), Sel::caret(70_000)],
                    },
                );
                message(e, WM_CHAR, 'z' as usize, 0);
            }],
        ),
    ];
    let host = test_host();
    let mut wrong = Vec::new();
    for (name, old, edits) in cases {
        let edit = create(host, null_mut(), null_mut());
        unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
        set_view(edit, wrap, 100);
        load(edit, old, false);
        let mut seen = vec![text(edit)];
        for step in *edits {
            step(edit);
            let now = text(edit);
            assert_ne!(Some(&now), seen.last(), "{name}: a step did nothing");
            seen.push(now);
        }
        if let Err(fault) = check_history(edit, &seen) {
            wrong.push(format!("{name}, wrap {wrap}: {fault}"));
        }
        unsafe { DestroyWindow(edit) };
    }
    unsafe { DestroyWindow(host) };
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bl113_deleting_in_a_very_long_line_with_emoji_is_quick_and_does_what_rich_edit_does() {
    DELETE_QUICKLY.set(Some(true));
    let host = test_host();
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
            let edit = create(host, null_mut(), null_mut());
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
            unsafe { DestroyWindow(edit) };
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
    unsafe { DestroyWindow(host) };
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bl115_trying_a_deletion_finds_what_rich_edit_removes() {
    let host = test_host();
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
            let edit = create(host, null_mut(), null_mut());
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
                        hold_keys(modifiers);
                        let tried = try_deletion(edit, &old, (base + at) as usize, key);
                        hold_keys(&[]);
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
            unsafe { DestroyWindow(edit) };
        }
    }
    unsafe { DestroyWindow(host) };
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
    let host = test_host();
    let json = "{\"id\":123,\"name\":\"abc\"},".repeat(12_500);
    let prose = "lorem ipsum, ".repeat(25_000);
    for (body, quick) in [
        (format!("ab❤\u{fe0f}{json}"), true),
        // This emoji does not change RichEdit for good.
        (format!("ab😀{json}"), false),
        (format!("ab❤\u{fe0f}{prose}"), false),
        (format!("ab❤\u{fe0f}{}{prose}", &json[..50_000]), false),
    ] {
        let edit = create(host, null_mut(), null_mut());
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
        unsafe { DestroyWindow(edit) };
    }
    unsafe { DestroyWindow(host) };
}

/// Waits as the app does: a clipboard viewer holds the clipboard until it gets an answer.
fn answer_messages() {
    let until = std::time::Instant::now() + std::time::Duration::from_millis(50);
    while std::time::Instant::now() < until {
        unsafe {
            let mut msg = zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[test]
fn bl113_a_quick_cut_copies_first() {
    let host = test_host();
    let body = format!("[a❤\u{fe0f} b]{}\nend", "a,".repeat(35_000));
    let after = body.replacen("❤\u{fe0f} ", "", 1);
    for (modifiers, key) in [
        (&[][..], 0),
        (&[VK_SHIFT][..], VK_DELETE),
        (&[VK_CONTROL][..], b'X' as u16),
    ] {
        let edit = create(host, null_mut(), null_mut());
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
        unsafe { DestroyWindow(edit) };
    }
    unsafe { DestroyWindow(host) };
}

#[test]
fn bl113_quick_deletions_keep_colours_and_undo_together() {
    DELETE_QUICKLY.set(Some(true));
    let host = shown_host();
    let body = format!("[a❤\u{fe0f} b, {}2]", "\"ab\", 12, ".repeat(9_000));
    let edit = shown_edit(host, false, &body);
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
    unsafe { DestroyWindow(host) };
    assert!(coloured > 0);
    assert_eq!(wrong, []);
    assert!(undone);
}

#[test]
fn bl114_history_is_exact_after_text_is_dropped() {
    fn drop_at(edit: HWND, at: i32, units: &str) {
        select(edit, at, at, true);
        let mut place = char_pos(edit, at as usize);
        place.y += 2;
        unsafe { windows_sys::Win32::Graphics::Gdi::ClientToScreen(edit, &mut place) };
        crate::ole_drop::drop_text(edit, units, place.x, place.y);
        answer_messages();
    }
    let host = shown_host();
    let long = "b,".repeat(35_000);
    let mut wrong = Vec::new();
    for (name, old, dropped, exact) in [
        (
            "emoji line",
            "[a]\nplain".to_owned(),
            format!("❤\u{fe0f}{long}"),
            true,
        ),
        (
            "line beside emoji",
            "[a❤\u{fe0f} b]\nplain".to_owned(),
            long.clone(),
            true,
        ),
        (
            "emoji in line",
            format!("[a] {long}\nnext"),
            "👩\u{200d}💻".to_owned(),
            true,
        ),
        (
            "in exact line",
            format!("[a] ❤\u{fe0f}{long}\nnext"),
            "xyz".to_owned(),
            true,
        ),
        (
            "short",
            "[a❤\u{fe0f} b]\nplain".to_owned(),
            "xyz".to_owned(),
            false,
        ),
    ] {
        for typed_first in [false, true] {
            let edit = shown_edit(host, false, &old);
            let mut seen = vec![text(edit)];
            if typed_first {
                select(edit, 1, 1, true);
                message(edit, WM_CHAR, 'k' as usize, 0);
                seen.push(text(edit));
            }
            drop_at(edit, 1, &dropped);
            seen.push(text(edit));
            let landed = seen.last().unwrap().contains(&dropped);
            let took_over = !records_natively(edit);
            let can = can_undo(edit);
            select(edit, 0, 0, true);
            message(edit, WM_CHAR, 'q' as usize, 0);
            seen.push(text(edit));
            // Undo of RichEdit's own selects what was dropped.
            let checked = match exact {
                true => check_history(edit, &seen),
                false => Ok(()),
            };
            if !landed || !can || took_over != exact || checked.is_err() {
                wrong.push((name, typed_first, landed, can, took_over, checked));
            }
            unsafe { DestroyWindow(edit) };
        }
    }
    unsafe { DestroyWindow(host) };
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bl114_a_drag_inside_the_text_is_one_exact_step() {
    let host = shown_host();
    // Moving the emoji into the long line makes it one that RichEdit's undo is wrong in.
    let edit = shown_edit(
        host,
        false,
        &format!("[❤\u{fe0f}]\n{}", "b,".repeat(20_000)),
    );
    let mut seen = vec![text(edit)];
    select(edit, length(edit), length(edit), true);
    message(
        edit,
        EM_REPLACESEL,
        1,
        wide("b,".repeat(5_000)).as_ptr() as isize,
    );
    seen.push(text(edit));
    select(edit, 1, 3, true);
    let mut place = char_pos(edit, 2);
    place.y += 2;
    prepare_drag(edit, place);
    let kept = (
        text(edit) == seen[1],
        selection(edit).start,
        selection(edit).end,
    );
    let ready = !records_natively(edit);
    // What RichEdit does meanwhile: it inserts the text and removes it from its old place.
    DRAG_SOURCE.set(edit);
    select(edit, 100, 100, false);
    let taken = take_drop(edit, "❤\u{fe0f}".encode_utf16().collect());
    let orig = with_state(edit, |state| state.orig_proc).unwrap();
    let change = |start: i32, end: i32, units: &str| {
        let range = Selection { start, end };
        let units = wide(units);
        unsafe {
            CallWindowProcW(orig, edit, EX_SET_SEL, 0, &range as *const _ as isize);
            CallWindowProcW(orig, edit, EM_REPLACESEL, 1, units.as_ptr() as isize);
        }
        can_undo(edit)
    };
    change(100, 100, "❤\u{fe0f}");
    change(1, 3, "");
    DRAG_SOURCE.set(null_mut());
    assert!(!taken);
    record_unannounced(edit);
    seen.push(text(edit));
    let checked = check_history(edit, &seen);
    unsafe { DestroyWindow(host) };
    assert_eq!(kept, (true, 1, 3));
    assert!(ready);
    checked.unwrap();
}

#[test]
fn bl050_joining_characters_typed_over_a_selection_keep_the_line_index_right() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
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
    unsafe {
        DestroyWindow(edit);
        DestroyWindow(host);
    }
    assert_eq!(bad, []);
}

#[test]
fn bl050_overlays_match_a_search_of_the_whole_text() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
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
    unsafe { DestroyWindow(host) };
}

#[test]
fn wrapped_line_index_reuses_cache_and_invalidates_only_on_mutations() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    assert!(!edit.is_null());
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

    unsafe { DestroyWindow(host) };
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
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    assert!(!edit.is_null());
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
    unsafe { DestroyWindow(host) };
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
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    assert!(!edit.is_null());
    notify_clipboard_failed(edit);
    let mut msg: MSG = unsafe { zeroed() };
    let got = unsafe {
        PeekMessageW(
            &mut msg,
            host,
            WM_APP_CLIPBOARD_FAILED,
            WM_APP_CLIPBOARD_FAILED,
            PM_REMOVE,
        )
    };
    assert_ne!(got, 0);
    assert_eq!(msg.message, WM_APP_CLIPBOARD_FAILED);
    unsafe { DestroyWindow(host) };
}

#[test]
fn can_undo_can_redo_and_selection_copy_stats_track_single_and_multi_cursor() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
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

    unsafe { DestroyWindow(host) };
}

#[test]
fn right_click_preserves_multi_cursor_and_wm_clear_deletes_all_selections() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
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

    unsafe { DestroyWindow(host) };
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
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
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
    unsafe { DestroyWindow(host) };
}

#[test]
fn changed_span_is_minimal_and_keeps_pairs_whole() {
    let units = |text: &str| text.encode_utf16().collect::<Vec<_>>();
    let span = |old: &str, new: &str| {
        changed_span(&units(old), &units(new)).map(|c| (c.start, c.old_end, c.new_end))
    };
    assert_eq!(span("same", "same"), None);
    assert_eq!(span("", "ab"), Some((0, 0, 2)));
    assert_eq!(span("ab", ""), Some((0, 2, 0)));
    assert_eq!(span("one two", "one 2 two"), Some((4, 4, 6)));
    assert_eq!(span("aaa", "aaaa"), Some((3, 3, 4)));
    assert_eq!(span("a\rb\rc", "a\rc"), Some((2, 4, 2)));
    // The two emoji share their first unit, the last two their second one.
    assert_eq!(span("x😀y", "x😁y"), Some((1, 3, 3)));
    assert_eq!(span("x\u{1F600}y", "x\u{1FA00}y"), Some((1, 3, 3)));
    assert_eq!(span("😀", "😀😀"), Some((2, 2, 4)));
}

#[test]
fn replace_text_keeps_rtf_source_breaks_and_nul_free_text_exact() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    let texts = [
        "one\ntwo\n",
        "one\n{\\rtf1\\ansi {\\b x}}\ntwo\n",
        "{\\rtf1 all}",
        "",
        "\n\n😀\n",
        "\n😁\n\n",
        "crlf\r\nmixed\n",
    ];
    load(edit, texts[0], false);
    for text_now in &texts[1..] {
        let before = text(edit);
        select(edit, 1, 1, false);
        assert!(replace_text(edit, text_now));
        assert_eq!(text(edit), text_now.replace("\r\n", "\n"));
        message(edit, EM_UNDO, 0, 0);
        assert_eq!(text(edit), before);
        message(edit, REDO, 0, 0);
        assert!(!replace_text(edit, text_now));
    }
    unsafe { DestroyWindow(host) };
}

#[test]
fn the_first_joined_character_in_an_editor_can_be_undone() {
    let host = test_host();
    let mut bad = Vec::new();
    for (old, new) in [
        ("cafe one\ncafe two\n", "cafe\u{301} one\ncafe\u{301} two\n"),
        ("I ❤ you", "I ❤\u{fe0f} you"),
        ("a\nb", "ae\u{301}\nb"),
        ("ab cd", "ab ไทย cd"),
        ("ab cd", "ab שלום cd"),
        ("ab cd", "ab कि cd"),
    ] {
        // Only a control that never held such text shows the fault.
        let edit = create(host, null_mut(), null_mut());
        load(edit, old, false);
        // The second round must keep the history that the first one made.
        replace_text(edit, new);
        replace_text(edit, old);
        replace_text(edit, new);
        let mut seen = vec![text(edit)];
        for step in [EM_UNDO, EM_UNDO, EM_UNDO, REDO, REDO, REDO] {
            message(edit, step, 0, 0);
            seen.push(text(edit));
        }
        if seen != [new, old, new, old, new, old, new] {
            bad.push((new, seen));
        }
        unsafe { DestroyWindow(edit) };
    }
    unsafe { DestroyWindow(host) };
    assert_eq!(bad, []);
}

#[test]
fn replace_text_is_exact_around_joined_characters() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    let mut bad = Vec::new();
    let mut check = |old: &str, new: &str, caret: i32| {
        load(edit, old, false);
        select(edit, caret, caret, false);
        replace_text(edit, new);
        let replaced = raw_utf16(edit);
        let single = |at| unit_at(edit, at as i32);
        if (0..replaced.len()).any(|at| single(at) != Some(replaced[at])) {
            bad.push((old.to_owned(), new.to_owned(), -1));
        }
        message(edit, EM_UNDO, 0, 0);
        let undone = raw_utf16(edit);
        message(edit, REDO, 0, 0);
        let units = |text: &str| normalize_breaks(&text.encode_utf16().collect::<Vec<_>>());
        if replaced != units(new) || undone != units(old) || raw_utf16(edit) != replaced {
            bad.push((old.to_owned(), new.to_owned(), caret));
        }
    };
    for (old, new) in [
        ("dev 👩\u{200d}💻 end", "dev 👩\u{200d}🔬 end"),
        ("x❤\u{fe0f}y", "x❤y"),
        ("x👍🏽y", "x👍y"),
        ("x👩\u{200d}💻y", "x👩y"),
        ("1\u{fe0f}\u{20e3} a", "2\u{fe0f}\u{20e3} a"),
        ("🇧", "🏽1"),
        ("\n\u{fe0f}a", "\n\n\u{fe0f}a"),
    ] {
        check(old, new, 0);
        check(old, new, 1);
    }
    // Neighbours that RichEdit may treat as one character, in every kind of order.
    let parts = [
        "a",
        "1",
        " ",
        "\n",
        "\t",
        "👩",
        "\u{200d}",
        "💻",
        "❤",
        "\u{fe0f}",
        "🏽",
        "\u{20e3}",
        "🇬",
        "🇧",
        "\u{301}",
        "\u{1112}",
        "\u{1161}",
        "\u{11ab}",
        "한",
        "क",
        "\u{94d}",
        "ष",
        "\u{E0067}",
        "\u{E007F}",
        "א",
        "\u{5b8}",
        "世",
        "й",
        "か",
        "\u{3099}",
        "\u{600}",
    ];
    let mut seed = 7u32;
    let mut random = |limit: usize| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        (seed >> 16) as usize % limit
    };
    for _ in 0..1500 {
        let mut list: Vec<&str> = (0..random(9)).map(|_| parts[random(parts.len())]).collect();
        let old = list.concat();
        let at = random(list.len() + 1);
        let end = at + random(list.len() - at + 1).min(2);
        let new = (0..random(3)).map(|_| parts[random(parts.len())]);
        list.splice(at..end, new.collect::<Vec<_>>());
        check(
            &old,
            &list.concat(),
            random(old.encode_utf16().count() + 1) as i32,
        );
    }
    unsafe { DestroyWindow(host) };
    assert!(
        bad.is_empty(),
        "{} wrong, first {:?}",
        bad.len(),
        &bad[..bad.len().min(5)]
    );
}

#[test]
fn bl066_diff_rows_follow_wrapping_and_scrolling() {
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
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
    unsafe { DestroyWindow(host) };
}

#[test]
fn bl066_diff_rows_are_painted_in_both_themes() {
    use windows_sys::Win32::Graphics::Gdi::GetPixel;
    let host = test_host();
    let edit = create(host, null_mut(), null_mut());
    unsafe {
        SetWindowPos(
            host,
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
    unsafe { DestroyWindow(host) };
}

/// Edits a control that never held a character that changes RichEdit for good, then checks that
/// everything can be undone and redone.
#[test]
fn bl086_the_first_accent_or_emoji_keeps_the_undo_steps() {
    type Bring = fn(HWND, &str);
    /// Other programs, such as the clipboard history, can have the clipboard open for a moment.
    fn paste(edit: HWND, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        let before = self::text(edit);
        for _ in 0..40 {
            if set_clipboard_text(edit, &units) {
                message(edit, WM_PASTE, 0, 0);
                if self::text(edit) != before {
                    break;
                }
            }
            answer_messages();
        }
    }
    fn whole(edit: HWND, text: &str) {
        let now = self::text(edit);
        assert!(replace_text(edit, &format!("{text}{now}{text}")));
    }
    fn cursors(edit: HWND, text: &str) {
        select(edit, 0, 3, false);
        assert_eq!(add_next_occurrence(edit).1, 2);
        let mut cursors = take_cursors(edit).unwrap();
        let units = || Some(text.encode_utf16().collect());
        let ops = paste_cursors_with(&mut cursors, units);
        apply_cursor_ops(edit, cursors, ops);
        clear_cursors(edit);
        let end = selection(edit).end;
        select(edit, end, end, false);
    }
    fn ime(edit: HWND, text: &str) {
        for unit in text.encode_utf16() {
            message(edit, WM_IME_CHAR, unit as usize, 0);
        }
    }
    fn drop(edit: HWND, text: &str) {
        assert!(take_drop(edit, text.encode_utf16().collect()));
        answer_messages();
    }
    let host = shown_host();
    let mut wrong = Vec::new();
    let ways: [(&str, Bring); 7] = [
        ("type", type_text),
        ("paste", paste),
        ("replace", replace),
        ("whole", whole),
        ("cursors", cursors),
        ("ime", ime),
        ("drop", drop),
    ];
    for (name, bring) in ways {
        for mark in ["e\u{301}", "❤\u{fe0f}", "ไทย", "שלום", "कि", "\u{1e900}"] {
            for steps_before in [0, 3] {
                let edit = shown_edit(host, false, "one two one\nnext");
                let mut seen = vec![text(edit)];
                for at in 0..steps_before {
                    select(edit, 11, 11, false);
                    replace(edit, &format!("<{at}>"));
                    seen.push(text(edit));
                }
                message(edit, EM_SETMODIFY, 0, 0);
                select(edit, 4, 4, false);
                message(edit, STOP_GROUP_TYPING, 0, 0);
                // Each character can be a step.
                if matches!(name, "type" | "ime") {
                    for part in mark.chars() {
                        bring(edit, &part.to_string());
                        seen.push(text(edit));
                    }
                } else {
                    bring(edit, mark);
                    seen.push(text(edit));
                }
                let brought = seen.last().unwrap().contains(mark);
                let modified = dirty(edit);
                let took_over = !records_natively(edit);
                // Typing the letter that the mark goes on is a step as well.
                let letter = !mark
                    .encode_utf16()
                    .next()
                    .is_some_and(triggers_shaping_mode);
                let typed = matches!(name, "type" | "ime");
                let to_keep = steps_before > 0 || (typed && letter);
                // An ordinary edit afterwards.
                select(edit, 0, 0, false);
                replace(edit, "z");
                seen.push(text(edit));
                let checked = walk(edit, &seen);
                if !brought || !modified || took_over != to_keep || checked.is_err() {
                    wrong.push((
                        name,
                        mark,
                        steps_before,
                        brought,
                        modified,
                        took_over,
                        checked,
                    ));
                }
                unsafe { DestroyWindow(edit) };
            }
        }
    }
    unsafe { DestroyWindow(host) };
    assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());

    /// Like `check_history`, but RichEdit's own undo may select what it brought back.
    fn walk(edit: HWND, seen: &[String]) -> Result<(), String> {
        for (command, end) in [(EM_UNDO, 0), (REDO, seen.len() - 1), (EM_UNDO, 0)] {
            for step in 0..seen.len() * 2 {
                message(edit, command, 0, 0);
                let now = text(edit);
                if !seen.contains(&now) {
                    return Err(format!("{command} {step}: {now:?}"));
                }
            }
            if text(edit) != seen[end] {
                return Err(format!("{command} ends at {:?}", text(edit)));
            }
        }
        Ok(())
    }
}

#[test]
fn bl086_rich_edit_keeps_the_history_where_nothing_is_lost() {
    let host = shown_host();
    for (body, typed, native) in [
        // Characters that change nothing, and a control that has already changed.
        ("one", "é→€😀世👍🏽", true),
        ("cafe\u{301}", "e\u{301}", true),
        ("one", "e\u{301}", false),
    ] {
        let edit = shown_edit(host, false, body);
        replace(edit, "first ");
        replace(edit, typed);
        assert_eq!(records_natively(edit), native, "{typed}");
        let mut steps = 0;
        while can_undo(edit) {
            message(edit, EM_UNDO, 0, 0);
            steps += 1;
        }
        assert_eq!((text(edit).as_str(), steps), (body, 2), "{typed}");
        // Once everything is undone, RichEdit takes over again, for good.
        replace(edit, "e\u{301}");
        replace(edit, "x");
        assert!(records_natively(edit), "{typed}");
        unsafe { DestroyWindow(edit) };
    }
    unsafe { DestroyWindow(host) };
}

#[test]
fn bl086_taking_over_the_steps_keeps_colours_and_view() {
    use crate::document::Language;
    let host = shown_host();
    let body = "fn item(x: u32) -> u32 { 12 } // note\n".repeat(400);
    let edit = shown_edit(host, false, &body);
    for _ in 0..5 {
        select(edit, 0, 0, false);
        replace(edit, "let a = 1;\n");
    }
    let at = 6_000;
    select(edit, at, at, true);
    let now = text(edit);
    let spans = crate::highlight::tokenize(Language::Rust, &now, false);
    apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
    settle_colors(edit);
    let top = view_place(edit);
    start_history(edit);
    lock_shaping_mode(edit);
    settle_colors(edit);
    let (shown, wrong) = check_colors(edit, &spans, crate::highlight::COLOR_DEFAULT);
    assert!(shown > 0);
    assert_eq!(wrong, []);
    assert_eq!(text(edit), now);
    assert_eq!(view_place(edit), top);
    assert_eq!(selection(edit), Selection { start: at, end: at });
    assert!(line_index_is_right(edit));
    unsafe { DestroyWindow(edit) };
    unsafe { DestroyWindow(host) };
}

#[test]
fn bl112_emoji_dense_load_and_split_are_correct_and_fast() {
    use crate::document::Language;
    let host = shown_host();
    let edit = create(host, null_mut(), null_mut());
    let clone = create(host, null_mut(), null_mut());
    make_mirror(clone);
    unsafe {
        ShowWindow(edit, SW_SHOWNOACTIVATE);
        ShowWindow(clone, SW_SHOWNOACTIVATE);
    }
    // Deferred wrap: control is still 0x0 here.
    set_view(edit, true, 100);
    set_view(clone, true, 100);
    assert_eq!(
        with_state(edit, |s| (s.sync.wrap_wanted, s.sync.wrap_applied)),
        Some((true, false))
    );

    // Pre-color with syntax highlighting to verify pre-stream default ink resets everything.
    let colored_src = "fn main() { let x = 42; }\n";
    load(edit, colored_src, false);
    let spans = crate::highlight::tokenize(Language::Rust, colored_src, false);
    apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
    settle_colors(edit);

    // Emoji-dense document with joined ZWJ sequences, hearts (U+FE0F), and skin-tone modifiers.
    let unit = "👨\u{200d}👩\u{200d}👧\u{200d}👦 ❤\u{fe0f} 😀 👍🏽 line\n";
    let body = unit.repeat(4_000); // ~240 KB of emoji-dense UTF-8
    let started = std::time::Instant::now();
    load(edit, &body, false);
    let load_elapsed = started.elapsed();

    // Wrap remains deferred until the control receives a non-zero width.
    assert_eq!(
        with_state(edit, |s| (s.sync.wrap_wanted, s.sync.wrap_applied)),
        Some((true, false))
    );

    unsafe { MoveWindow(edit, 0, 0, 640, 400, 0) };
    assert_eq!(
        with_state(edit, |s| (s.sync.wrap_wanted, s.sync.wrap_applied)),
        Some((true, true))
    );
    assert_eq!(text(edit), body);
    assert_eq!(line_count(edit), 4_001);
    assert_eq!(
        ink(edit, 0, 12),
        Some(crate::highlight::default_color(false)),
        "default ink applied before streaming must replace previous syntax colors"
    );

    // Split clone path uses load_utf16 directly without UTF-16 -> UTF-8 -> UTF-16 round-trip.
    let units = raw_utf16(edit);
    let split_started = std::time::Instant::now();
    load_utf16(clone, &units, false);
    let split_elapsed = split_started.elapsed();
    unsafe { MoveWindow(clone, 0, 0, 640, 400, 0) };
    assert_eq!(raw_utf16(clone), units);
    assert!(!records_natively(clone), "mirror stays undo-less");
    assert!(
        load_elapsed < std::time::Duration::from_secs(10)
            && split_elapsed < std::time::Duration::from_secs(10),
        "emoji-dense load={load_elapsed:?}, split={split_elapsed:?}"
    );
    unsafe { DestroyWindow(host) };
}

#[test]
fn bl116_ime_start_composition_preserves_exact_undo_from_first_accent() {
    let host = shown_host();
    let walk_exact = |edit: HWND, seen: &[String]| {
        for step in (0..seen.len() - 1).rev() {
            assert!(can_undo(edit), "missing undo at step {step}");
            message(edit, EM_UNDO, 0, 0);
            assert_eq!(text(edit), seen[step], "undo mismatch at step {step}");
        }
        assert!(!can_undo(edit));
        for (step, expected) in seen.iter().enumerate().skip(1) {
            assert!(can_redo(edit), "missing redo at step {step}");
            message(edit, REDO, 0, 0);
            assert_eq!(text(edit), *expected, "redo mismatch at step {step}");
        }
        assert!(!can_redo(edit));
    };

    // Case A: prior edits exist; WM_IME_STARTCOMPOSITION captures exact history before the
    // composition delivers an accent/shaping-mode character.
    for mark in ["e\u{301}", "ไทย", "❤\u{fe0f}"] {
        let edit = shown_edit(host, false, "one two\nnext");
        let mut seen = vec![text(edit)];
        for at in 0..3 {
            select(edit, 7, 7, false);
            replace(edit, &format!("<{at}>"));
            seen.push(text(edit));
        }
        assert!(records_natively(edit));
        select(edit, 4, 4, false);
        message(edit, STOP_GROUP_TYPING, 0, 0);

        message(edit, WM_IME_STARTCOMPOSITION, 0, 0);
        assert!(
            !records_natively(edit),
            "WM_IME_STARTCOMPOSITION must capture exact history when prior steps exist"
        );
        assert_eq!(with_state(edit, |s| s.history.composing), Some(true));

        // Simulate IME delivering the composed characters (WM_IME_COMPOSITION -> EM_REPLACESEL).
        for unit in mark.encode_utf16() {
            message(edit, WM_IME_CHAR, unit as usize, 0);
            seen.push(text(edit));
        }
        message(edit, WM_IME_ENDCOMPOSITION, 0, 0);
        assert_eq!(with_state(edit, |s| s.history.composing), Some(false));
        assert!(seen.last().unwrap().contains(mark));

        // Individual IME units may group adjacent Composing edits in exact history; verify every
        // undo/redo lands on a captured snapshot and starts/ends cleanly.
        for (command, end_idx) in [(EM_UNDO, 0), (REDO, seen.len() - 1), (EM_UNDO, 0)] {
            for _ in 0..seen.len() * 2 {
                if (command == EM_UNDO && !can_undo(edit)) || (command == REDO && !can_redo(edit)) {
                    break;
                }
                message(edit, command, 0, 0);
                let now = text(edit);
                assert!(
                    seen.contains(&now),
                    "mark={mark:?} cmd={command} unexpected text {now:?}"
                );
            }
            assert_eq!(text(edit), seen[end_idx], "mark={mark:?} cmd={command}");
        }
        unsafe { DestroyWindow(edit) };
    }

    // Case B: 0 prior edits on a short line -> exact history stays active across composition so
    // the first accent step is preserved even though RichEdit suppresses native undo while composing.
    {
        let edit = shown_edit(host, false, "plain text");
        let before = text(edit);
        assert!(records_natively(edit));
        assert!(!can_undo(edit));
        message(edit, WM_IME_STARTCOMPOSITION, 0, 0);
        assert!(!records_natively(edit));
        assert_eq!(with_state(edit, |s| s.history.composing), Some(true));
        message(edit, WM_IME_COMPOSITION, 0, 0);
        select(edit, 5, 5, false);
        message(edit, EM_REPLACESEL, 1, wide("e\u{301}").as_ptr() as isize);
        let after = text(edit);
        message(edit, WM_IME_ENDCOMPOSITION, 0, 0);
        assert_eq!(with_state(edit, |s| s.history.composing), Some(false));
        assert!(after.contains("e\u{301}"));
        assert!(can_undo(edit));
        message(edit, EM_UNDO, 0, 0);
        assert_eq!(text(edit), before);
        assert!(can_redo(edit));
        message(edit, REDO, 0, 0);
        assert_eq!(text(edit), after);
        message(edit, EM_UNDO, 0, 0);
        assert_eq!(text(edit), before);
        unsafe { DestroyWindow(edit) };
    }

    // Case C: 0 prior edits on a long line (> 48K) -> exact history stays active across
    // composition instead of being ended on the first WM_IME_COMPOSITION message.
    {
        let long = "a".repeat(50_000);
        let edit = shown_edit(host, false, &long);
        let mut seen = vec![text(edit)];
        assert!(records_natively(edit));
        message(edit, WM_IME_STARTCOMPOSITION, 0, 0);
        assert!(!records_natively(edit));
        assert_eq!(with_state(edit, |s| s.history.composing), Some(true));
        select(edit, 10, 10, false);
        message(edit, WM_IME_CHAR, b'e' as usize, 0);
        message(edit, WM_IME_CHAR, 0x301, 0);
        seen.push(text(edit));
        message(edit, WM_IME_ENDCOMPOSITION, 0, 0);
        assert_eq!(with_state(edit, |s| s.history.composing), Some(false));
        assert!(!records_natively(edit));
        walk_exact(edit, &seen);
        unsafe { DestroyWindow(edit) };
    }

    // Case D: cancelling composition clears `composing` cleanly.
    {
        let edit = shown_edit(host, false, "cancel me");
        message(edit, WM_IME_STARTCOMPOSITION, 0, 0);
        assert_eq!(with_state(edit, |s| s.history.composing), Some(true));
        message(edit, WM_IME_ENDCOMPOSITION, 0, 0);
        assert_eq!(with_state(edit, |s| s.history.composing), Some(false));
        unsafe { DestroyWindow(edit) };
    }
    unsafe { DestroyWindow(host) };
}

#[test]
fn bl116_cross_pane_drag_defers_through_insert_dropped_and_preserves_undo() {
    let host = shown_host();
    let source = shown_edit(host, false, "e\u{301} ❤\u{fe0f}");
    for mark in ["e\u{301}", "❤\u{fe0f}"] {
        let target = shown_edit(host, false, "one two\nnext");
        let mut seen = vec![text(target)];
        for at in 0..2 {
            select(target, 7, 7, false);
            replace(target, &format!("<{at}>"));
            seen.push(text(target));
        }
        assert!(records_natively(target));
        select(target, 4, 4, false);

        // Cross-pane drag: DRAG_SOURCE is `source` (!= `target`).
        DRAG_SOURCE.set(source);
        let taken = take_drop(target, mark.encode_utf16().collect());
        DRAG_SOURCE.set(null_mut());
        assert!(
            taken,
            "cross-pane drag of {mark:?} must defer through INSERT_DROPPED"
        );
        // Before INSERT_DROPPED runs, target text is untouched.
        assert_eq!(text(target), *seen.last().unwrap());
        answer_messages();
        seen.push(text(target));
        assert!(seen.last().unwrap().contains(mark));
        assert!(!records_natively(target));
        check_history(target, &seen).unwrap();
        unsafe { DestroyWindow(target) };
    }

    // Same-pane drag: DRAG_SOURCE == control returns false (handled inline with prepare_drag).
    let target = shown_edit(host, false, "plain");
    DRAG_SOURCE.set(target);
    let same_pane = take_drop(target, "e\u{301}".encode_utf16().collect());
    DRAG_SOURCE.set(null_mut());
    assert!(
        !same_pane,
        "same-pane drag must not defer to INSERT_DROPPED"
    );
    unsafe { DestroyWindow(host) };
}

#[test]
fn bl117_long_space_free_wrapped_load_and_load_utf16_fidelity() {
    let host = shown_host();
    let edit = create(host, null_mut(), null_mut());
    unsafe { ShowWindow(edit, SW_SHOWNOACTIVATE) };

    // Part A: load_utf16 fidelity across empty, emoji/surrogates, CRLF, and literal RTF.
    let cases: [(&str, Vec<u16>, Vec<u16>); 6] = [
        ("empty", vec![], vec![]),
        (
            "ascii",
            "hello world".encode_utf16().collect(),
            "hello world".encode_utf16().collect(),
        ),
        (
            "emoji and zwj",
            "a😀b❤\u{fe0f}c👩\u{200d}👧d".encode_utf16().collect(),
            "a😀b❤\u{fe0f}c👩\u{200d}👧d".encode_utf16().collect(),
        ),
        (
            "crlf normalized to cr",
            "a\r\nb\rc\nd".encode_utf16().collect(),
            "a\rb\rc\rd".encode_utf16().collect(),
        ),
        (
            "literal rtf",
            r"{\rtf1\ansi {\b bold}}".encode_utf16().collect(),
            r"{\rtf1\ansi {\b bold}}".encode_utf16().collect(),
        ),
        (
            "unpaired surrogate",
            vec![b'x' as u16, 0xD83D, b'y' as u16],
            vec![b'x' as u16, 0xD83D, b'y' as u16],
        ),
    ];
    for (name, input, expected) in cases {
        load_utf16(edit, &input, false);
        assert_eq!(raw_utf16(edit), expected, "load_utf16 case {name}");
    }

    // Part B: deferred wrap lifecycle (0 width -> load -> resize -> disable).
    set_view(edit, true, 100);
    assert_eq!(
        with_state(edit, |s| (s.sync.wrap_wanted, s.sync.wrap_applied)),
        Some((true, false))
    );
    let repro = format!(
        "abcd ef❤\u{fe0f}gh{}{}",
        "a,".repeat(10_000),
        "prose".repeat(20_000)
    );
    let t0 = std::time::Instant::now();
    load(edit, &repro, false);
    let deferred_elapsed = t0.elapsed();
    assert_eq!(
        with_state(edit, |s| (s.sync.wrap_wanted, s.sync.wrap_applied)),
        Some((true, false))
    );
    unsafe { MoveWindow(edit, 0, 0, 500, 350, 0) };
    assert_eq!(
        with_state(edit, |s| (s.sync.wrap_wanted, s.sync.wrap_applied)),
        Some((true, true))
    );
    assert_eq!(text(edit), repro);
    assert!(
        message(edit, EM_GETLINECOUNT, 0, 0) > 1,
        "wrapped view must wrap long line"
    );

    // Part C: reloading into an already-sized wrapped control also stays correct and fast.
    let t1 = std::time::Instant::now();
    load(edit, &repro, false);
    let sized_elapsed = t1.elapsed();
    assert_eq!(text(edit), repro);
    assert_eq!(
        with_state(edit, |s| (s.sync.wrap_wanted, s.sync.wrap_applied)),
        Some((true, true))
    );
    assert!(
        deferred_elapsed < std::time::Duration::from_secs(10)
            && sized_elapsed < std::time::Duration::from_secs(10),
        "BL-117 load deferred={deferred_elapsed:?}, sized={sized_elapsed:?}"
    );

    set_view(edit, false, 100);
    assert_eq!(
        with_state(edit, |s| (s.sync.wrap_wanted, s.sync.wrap_applied)),
        Some((false, false))
    );
    unsafe { DestroyWindow(host) };
}
