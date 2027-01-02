use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, WM_CHAR, WM_IME_CHAR, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION,
    WM_IME_STARTCOMPOSITION,
};

use super::super::history::records_natively;
use super::super::{
    DRAG_SOURCE, EM_REPLACESEL, EM_UNDO, EX_SET_SEL, REDO, STOP_GROUP_TYPING, Selection, can_redo,
    can_undo, char_pos, length, message, prepare_drag, record_unannounced, replace, select,
    selection, take_drop, text, wide, with_state,
};
use super::{CellGuard, TestHost, answer_messages, check_history};

#[test]
fn bl114_history_is_exact_after_text_is_dropped() {
    fn drop_at(edit: HWND, at: i32, units: &str) {
        select(edit, at, at, true);
        let mut place = char_pos(edit, at as usize);
        place.y += 2;
        unsafe { ClientToScreen(edit, &mut place) };
        crate::ole_drop::drop_text(edit, units, place.x, place.y);
        answer_messages();
    }
    let host = TestHost::shown();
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
            let edit = host.shown_edit(false, &old);
            let edit = edit.hwnd();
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
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bl114_a_drag_inside_the_text_is_one_exact_step() {
    let host = TestHost::shown();
    // Moving the emoji into the long line makes it one that RichEdit's undo is wrong in.
    let edit = host.shown_edit(false, &format!("[❤\u{fe0f}]\n{}", "b,".repeat(20_000)));
    let edit = edit.hwnd();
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
    let drag_guard = CellGuard::set(&DRAG_SOURCE, edit);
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
    drop(drag_guard);
    assert!(!taken);
    record_unannounced(edit);
    seen.push(text(edit));
    let checked = check_history(edit, &seen);
    assert_eq!(kept, (true, 1, 3));
    assert!(ready);
    checked.unwrap();
}

#[test]
fn bl116_ime_start_composition_preserves_exact_undo_from_first_accent() {
    let host = TestHost::shown();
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
        let edit = host.shown_edit(false, "one two\nnext");
        let edit = edit.hwnd();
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
    }

    // Case B: 0 prior edits on a short line -> exact history stays active across composition so
    // the first accent step is preserved even though RichEdit suppresses native undo while composing.
    {
        let edit = host.shown_edit(false, "plain text");
        let edit = edit.hwnd();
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
    }

    // Case C: 0 prior edits on a long line (> 48K) -> exact history stays active across
    // composition instead of being ended on the first WM_IME_COMPOSITION message.
    {
        let long = "a".repeat(50_000);
        let edit = host.shown_edit(false, &long);
        let edit = edit.hwnd();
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
    }

    // Case D: cancelling composition clears `composing` cleanly.
    {
        let edit = host.shown_edit(false, "cancel me");
        let edit = edit.hwnd();
        message(edit, WM_IME_STARTCOMPOSITION, 0, 0);
        assert_eq!(with_state(edit, |s| s.history.composing), Some(true));
        message(edit, WM_IME_ENDCOMPOSITION, 0, 0);
        assert_eq!(with_state(edit, |s| s.history.composing), Some(false));
    }
}

#[test]
fn bl116_cross_pane_drag_defers_through_insert_dropped_and_preserves_undo() {
    let host = TestHost::shown();
    let source = host.shown_edit(false, "e\u{301} ❤\u{fe0f}");
    let source = source.hwnd();
    for mark in ["e\u{301}", "❤\u{fe0f}"] {
        let target = host.shown_edit(false, "one two\nnext");
        let target = target.hwnd();
        let mut seen = vec![text(target)];
        for at in 0..2 {
            select(target, 7, 7, false);
            replace(target, &format!("<{at}>"));
            seen.push(text(target));
        }
        assert!(records_natively(target));
        select(target, 4, 4, false);

        // Cross-pane drag: DRAG_SOURCE is `source` (!= `target`).
        let drag_guard = CellGuard::set(&DRAG_SOURCE, source);
        let taken = take_drop(target, mark.encode_utf16().collect());
        drop(drag_guard);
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
    }

    // Same-pane drag: DRAG_SOURCE == control returns false (handled inline with prepare_drag).
    let target = host.shown_edit(false, "plain");
    let target = target.hwnd();
    let _drag_guard = CellGuard::set(&DRAG_SOURCE, target);
    let same_pane = take_drop(target, "e\u{301}".encode_utf16().collect());
    assert!(
        !same_pane,
        "same-pane drag must not defer to INSERT_DROPPED"
    );
}
