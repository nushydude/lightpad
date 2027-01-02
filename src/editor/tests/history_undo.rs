use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_RETURN};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    MoveWindow, WM_CHAR, WM_CLEAR, WM_IME_CHAR, WM_KEYDOWN, WM_PASTE,
};

use super::super::cursors::{apply_cursor_ops, paste_cursors_with, take_cursors};
use super::super::history::{records_natively, start_history};
use super::super::sync::{lock_shaping_mode, triggers_shaping_mode};
use super::super::{
    EM_GETLINECOUNT, EM_SETMODIFY, EM_UNDO, REDO, STOP_GROUP_TYPING, Selection,
    add_next_occurrence, apply_highlights, can_undo, check_colors, clear_cursors, dirty, length,
    line_index_is_right, load, message, replace, replace_text, select, selection,
    set_clipboard_text, set_view, settle_colors, store_cursors, take_drop, text, view_place,
};
use super::{TestHost, answer_messages, check_history, type_text};
use crate::document::Language;
use crate::multi_cursor::{Cursors, Sel};

#[test]
fn bl052_undo_is_exact_in_a_very_long_line_next_to_joined_characters() {
    let host = TestHost::new();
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
            let edit = host.edit();
            let edit = edit.hwnd();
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
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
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
    let host = TestHost::new();
    let mut wrong = Vec::new();
    for (name, old, edits) in cases {
        let edit = host.edit();
        let edit = edit.hwnd();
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
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn the_first_joined_character_in_an_editor_can_be_undone() {
    let host = TestHost::new();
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
        let edit = host.edit();
        let edit = edit.hwnd();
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
    }
    assert_eq!(bad, []);
}

/// Edits a control that never held a character that changes RichEdit for good, then checks that
/// everything can be undone and redone.
#[test]
fn bl086_the_first_accent_or_emoji_keeps_the_undo_steps() {
    type Bring = fn(HWND, &str);
    /// Other programs, such as the clipboard history, can have the clipboard open for a moment.
    fn paste(edit: HWND, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        let before = super::super::text(edit);
        for _ in 0..40 {
            if set_clipboard_text(edit, &units) {
                message(edit, WM_PASTE, 0, 0);
                if super::super::text(edit) != before {
                    break;
                }
            }
            answer_messages();
        }
    }
    fn whole(edit: HWND, text: &str) {
        let now = super::super::text(edit);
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
    fn drop_text(edit: HWND, text: &str) {
        assert!(take_drop(edit, text.encode_utf16().collect()));
        answer_messages();
    }
    let host = TestHost::shown();
    let mut wrong = Vec::new();
    let ways: [(&str, Bring); 7] = [
        ("type", type_text),
        ("paste", paste),
        ("replace", replace),
        ("whole", whole),
        ("cursors", cursors),
        ("ime", ime),
        ("drop", drop_text),
    ];
    for (name, bring) in ways {
        for mark in ["e\u{301}", "❤\u{fe0f}", "ไทย", "שלום", "कि", "\u{1e900}"] {
            for steps_before in [0, 3] {
                let edit = host.shown_edit(false, "one two one\nnext");
                let edit = edit.hwnd();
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
            }
        }
    }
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
    let host = TestHost::shown();
    for (body, typed, native) in [
        // Characters that change nothing, and a control that has already changed.
        ("one", "é→€😀世👍🏽", true),
        ("cafe\u{301}", "e\u{301}", true),
        ("one", "e\u{301}", false),
    ] {
        let edit = host.shown_edit(false, body);
        let edit = edit.hwnd();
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
    }
}

#[test]
fn bl086_taking_over_the_steps_keeps_colours_and_view() {
    let host = TestHost::shown();
    let body = "fn item(x: u32) -> u32 { 12 } // note\n".repeat(400);
    let edit = host.shown_edit(false, &body);
    let edit = edit.hwnd();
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
}
