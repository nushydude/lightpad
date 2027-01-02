use windows_sys::Win32::UI::WindowsAndMessaging::{
    MoveWindow, SW_SHOWNOACTIVATE, ShowWindow, WM_CHAR,
};

use super::super::cursors::{apply_cursor_ops, normalize_breaks, take_cursors};
use super::super::history::records_natively;
use super::super::sync::changed_span;
use super::super::{
    EM_UNDO, REDO, Selection, apply_highlights, can_undo, dirty, ink, line_count, load, load_utf16,
    make_mirror, message, raw_utf16, replace, replace_text, select, select_all_occurrences,
    selection, set_background, set_view, settle_colors, text, unit_at, with_state,
};
use super::TestHost;
use crate::document::Language;

#[test]
fn loaded_typed_and_pasted_text_uses_the_theme_ink() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    for dark in [true, false] {
        let expected = Some(crate::highlight::default_color(dark));
        set_background(edit, 0, dark);
        for body in ["hello\nworld", ""] {
            load(edit, body, false);
            assert!(!dirty(edit) && !can_undo(edit));
            let len = super::super::length(edit);
            assert_eq!(ink(edit, 0, len), expected, "loaded, dark={dark}");
            select(edit, len, len, false);
            message(edit, WM_CHAR, 'x' as usize, 0);
            replace(edit, "yz\nw");
            assert_eq!(
                ink(edit, 0, super::super::length(edit)),
                expected,
                "typed, dark={dark}"
            );
            select(edit, 0, -1, false);
            replace(edit, "again");
            assert_eq!(ink(edit, 0, 5), expected, "replaced, dark={dark}");
        }
        load(edit, "page", true);
        assert_eq!(ink(edit, 0, 4), expected, "read-only, dark={dark}");
    }
}

#[test]
fn rtf_source_stays_plain_text() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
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
}

#[test]
fn load_keeps_pairs_and_line_breaks_across_stream_chunks() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    for lead in ["", "a", "ab", "abc"] {
        let body = format!("{lead}{}", "😀\r\nx漢\n".repeat(4_000));
        load(edit, &body, false);
        assert!(text(edit) == body.replace("\r\n", "\n"), "lead {lead:?}");
    }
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
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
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
}

#[test]
fn replace_text_is_exact_around_joined_characters() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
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
    assert!(
        bad.is_empty(),
        "{} wrong, first {:?}",
        bad.len(),
        &bad[..bad.len().min(5)]
    );
}

#[test]
fn bl112_emoji_dense_load_and_split_are_correct_and_fast() {
    let host = TestHost::shown();
    let edit = host.edit();
    let edit = edit.hwnd();
    let clone = host.edit();
    let clone = clone.hwnd();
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
}

#[test]
fn bl117_long_space_free_wrapped_load_and_load_utf16_fidelity() {
    let host = TestHost::shown();
    let edit = host.edit();
    let edit = edit.hwnd();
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
        message(edit, super::super::EM_GETLINECOUNT, 0, 0) > 1,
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
}
