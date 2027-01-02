use super::*;

#[test]
fn markdown_preview_toggles_only_for_markdown_tabs_and_updates() {
    let mut app = TestApp::new();
    let main = app.new_window(true, None).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let md_path = dir.path().join("notes.md");
    let txt_path = dir.path().join("plain.txt");
    fs::write(&md_path, "# Heading\n\nHello **world**.\n").unwrap();
    fs::write(&txt_path, "Plain text\n").unwrap();

    assert!(app.new_tab(
        main,
        Some((md_path, load(&dir.path().join("notes.md")).unwrap()))
    ));
    assert!(app.new_tab(
        main,
        Some((txt_path, load(&dir.path().join("plain.txt")).unwrap()))
    ));

    app.windows[main].activate(1);
    assert!(!app.windows[main].right_pane_shown);

    app.action(main, Action::ToggleMarkdownPreview);
    assert!(app.windows[main].markdown_preview);
    assert!(app.windows[main].right_pane_shown);
    let preview_text = editor::text(app.windows[main].preview);
    assert!(preview_text.contains("Heading"));
    assert!(preview_text.contains("Hello world."));

    // Non-Markdown tab hides the preview without losing the toggle.
    app.windows[main].activate(2);
    assert!(!app.windows[main].right_pane_shown);

    // Switching back to Markdown shows the preview again and tracks edits.
    app.windows[main].activate(1);
    assert!(app.windows[main].right_pane_shown);
    let md_edit = app.windows[main].selected().unwrap().edit;
    editor::load(md_edit, "# Updated\n", false);
    app.on_editor_changed(main, md_edit);
    app.run_validation_for_active(main);
    assert!(editor::text(app.windows[main].preview).contains("Updated"));

    // Toggling off hides the preview.
    app.action(main, Action::ToggleMarkdownPreview);
    assert!(!app.windows[main].markdown_preview);
    assert!(!app.windows[main].right_pane_shown);

    app.destroy_window(main);
    if !app.notify_hwnd.is_null() {
        unsafe { DestroyWindow(app.notify_hwnd) };
    }
}

#[test]
fn bl043_split_clone_never_overwrites_the_document() {
    let mut bad = Vec::new();
    let mut check = |name: &'static str, ok: bool| {
        if !ok {
            bad.push(name);
        }
    };
    // A line action, a date and a minify in the document, each followed by a key in the clone.
    let (mut app, win, edit) = app_with("[1,\n2]", Language::Json);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    type Step = fn(&mut App, usize);
    let steps: [(&str, Step); 3] = [
        ("line action", |app, win| {
            app.action(win, Action::DuplicateLine)
        }),
        ("undo", |app, win| app.action(win, Action::Undo)),
        ("format", |app, win| {
            app.action(win, Action::MinifyJson);
            wait_until(app, |app| !app.windows[win].tabs[0].formatting);
        }),
    ];
    for (name, step) in steps {
        step(&mut app, win);
        let expected = editor::text(edit);
        check(name, editor::text(clone) == expected);
        editor::select(clone, 0, 0, false);
        editor::replace(clone, " ");
        app.on_editor_changed(win, clone);
        check(name, editor::text(edit) == format!(" {expected}"));
        app.action(win, Action::Undo);
        check(name, editor::text(edit) == expected);
        check(name, editor::text(clone) == expected);
    }
    drop(app);

    // The clone shows a tab that became active in the right pane.
    let (mut app, win, _) = app_with("AAA", Language::Plain);
    app.new_tab(win, None);
    let (b, b_id) = (app.windows[win].tabs[1].edit, app.windows[win].tabs[1].id);
    editor::load(b, "all of B", false);
    app.windows[win].activate(0);
    app.windows[win].split_mode = SplitMode::SplitEditor { right_tab_id: b_id };
    app.windows[win].layout();
    app.windows[win].activate(1);
    let clone = app.windows[win].split_clone;
    check("shown", clone_visible(&app, win));
    check("shown text", editor::text(clone) == "all of B");
    editor::replace(clone, "x");
    app.on_editor_changed(win, clone);
    check("typed after activate", editor::text(b) == "xall of B");

    // Comparing never shows it, whichever tab is active.
    app.windows[win].activate(0);
    app.start_compare_with_tab(win, b_id);
    app.windows[win].activate(1);
    check("compare", !clone_visible(&app, win));
    drop(app);
    assert_eq!(bad, [""; 0]);
}

/// Keys and commands reach the app through its window procedure here, as in the real program.
#[test]
fn bl043_both_panes_and_the_file_agree_after_every_operation() {
    fn app<T>(f: impl FnOnce(&mut App) -> T) -> T {
        with_app(f).unwrap()
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.rs");
    let original = "fn main() {\n    one();\n}\n// 😀 two 😀\nlast\n".repeat(4);
    fs::write(&path, &original).unwrap();
    let mut test_app = TestApp::new();
    let win = test_app.new_window(true, None).unwrap();
    assert!(test_app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    test_app.action(win, Action::SplitEditor);
    if !test_app.windows[win].wrap {
        test_app.action(win, Action::Wrap);
    }
    let edit = test_app.windows[win].tabs[1].edit;
    let clone = test_app.windows[win].split_clone;
    let failed = test_app.with_tls(|| {
        let mut seed = 7u32;
        let mut random = |limit: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % limit
        };
        // Sequences RichEdit treats as one character, and parts that join their neighbours.
        let joined = [
            "👩\u{200d}💻",
            "👩\u{200d}👩\u{200d}👧",
            "❤\u{fe0f}",
            "\u{fe0f}",
            "\u{200d}",
            "👍🏽",
            "🏽",
            "1\u{fe0f}\u{20e3}",
            "🇬🇧",
            "🇫",
            "e\u{301}",
            "\u{301}",
            "\u{1112}\u{1161}\u{11ab}",
            "\u{1161}",
            "한",
            "क\u{94d}ष",
            "🏴\u{E0067}\u{E007F}",
            "世",
            "й",
        ];
        let mut failed = None;
        for step in 0..400 {
            let pane = if random(2) == 0 { edit } else { clone };
            if random(3) == 0 {
                let at = random(editor::length(pane) as u32 + 1) as i32;
                editor::select(pane, at, at + random(6) as i32, false);
            }
            let op = random(33);
            let key = |key: u16| {
                message(pane, WM_KEYDOWN, key as usize, 1);
            };
            match op {
                0..=8 => {
                    message(pane, WM_CHAR, (b'a' as u32 + random(26)) as usize, 1);
                }
                9 | 10 => {
                    key(VK_BACK);
                    message(pane, WM_CHAR, 8, 1);
                }
                11 => key(VK_DELETE),
                12 => {
                    key(VK_RETURN);
                    message(pane, WM_CHAR, 13, 1);
                }
                13 => editor::replace(pane, "x\n{\\rtf1 é😀}\n"),
                23..=30 => {
                    let typed = joined[random(joined.len() as u32) as usize];
                    for unit in typed.encode_utf16() {
                        message(pane, WM_CHAR, unit as usize, 1);
                    }
                }
                31 => editor::replace(pane, joined[random(joined.len() as u32) as usize]),
                14..=16 => app(|app| app.action(win, Action::Undo)),
                17 => app(|app| app.action(win, Action::Redo)),
                18 => app(|app| app.action(win, Action::DuplicateLine)),
                19 => app(|app| app.action(win, Action::DeleteLine)),
                20 => app(|app| app.action(win, Action::ToggleComment)),
                21 => app(|app| app.set_theme_mode(ThemeMode::Dark)),
                22 => app(|app| app.windows[win].layout()),
                _ => app(|app| {
                    app.windows[win].activate(0);
                    app.windows[win].activate(1);
                }),
            }
            let indexed = [edit, clone].into_iter().all(editor::line_index_is_right);
            if !indexed || editor::text(edit) != editor::text(clone) || editor::can_undo(clone) {
                failed = Some((step, op, pane == clone));
                break;
            }
        }
        failed
    });
    let mut app = test_app;
    assert_eq!(failed, None);

    let last = editor::text(edit);
    assert!(app.save(win, 1));
    assert_eq!(fs::read_to_string(&path).unwrap(), last);

    // Edits from either pane are in one history.
    for (pane, text) in [(clone, "ab"), (edit, "c"), (clone, "d")] {
        for unit in text.encode_utf16() {
            editor::select(pane, 3, 5, false);
            message(pane, WM_CHAR, unit as usize, 1);
            app.on_editor_changed(win, pane);
        }
    }
    assert_ne!(editor::text(edit), last);
    for _ in 0..4 {
        app.action(win, Action::Undo);
        assert_eq!(editor::text(edit), editor::text(clone));
    }
    assert_eq!(editor::text(edit), last);
}

#[test]
fn bl043_split_panes_agree_after_a_reload_and_part_when_their_tab_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.rs");
    fs::write(&path, "fn main() {}\n").unwrap();
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    app.action(win, Action::SplitEditor);
    let edit = app.windows[win].tabs[1].edit;
    let clone = app.windows[win].split_clone;
    // Reload, a tab moved away and a closed tab.
    fs::write(&path, "from disk").unwrap();
    let (win_id, tab_id) = (app.windows[win].id, app.windows[win].tabs[1].id);
    app.schedule_conflict_reload(win_id, tab_id);
    wait_until(&mut app, |_| editor::text(edit) == "from disk");
    assert_eq!(editor::text(clone), "from disk");
    editor::replace(clone, "still ");
    app.on_editor_changed(win, clone);
    assert_eq!(editor::text(edit), editor::text(clone));
    app.detach(win, 1, None);
    assert_eq!(app.windows[win].split_mode, SplitMode::None);
    assert!(!clone_visible(&app, win));
    assert!(editor::text(edit).contains("still "));
    app.new_tab(win, None);
    app.action(win, Action::SplitEditor);
    let id = app.windows[win].tabs[1].id;
    let win_id = app.windows[win].id;
    app.remove_tab_by_id(win_id, id);
    assert_eq!(app.windows[win].split_mode, SplitMode::None);
    assert!(!clone_visible(&app, win));
}

#[test]
fn bl050_a_key_never_reads_the_whole_document() {
    let mut read = Vec::new();
    for wrap in [false, true] {
        for split in [false, true] {
            let body = format!("{:20}let a = (b + c); // \"d\"\n", "").repeat(2_000);
            let (mut app, win, edit) = app_with(&body, Language::Rust);
            if app.windows[win].wrap != wrap {
                app.action(win, Action::Wrap);
            }
            if split {
                app.action(win, Action::SplitEditor);
            }
            let clone = app.windows[win].split_clone;
            app.with_tls(|| {
                for pane in [edit, clone].into_iter().take(1 + usize::from(split)) {
                    let at = if pane == edit { 20_010 } else { 40_010 };
                    editor::select(pane, at, at, true);
                    // The index is built once, by painting or the first key, and then kept.
                    editor::line_count(edit);
                    editor::line_count(clone);
                    let lines = editor::line_count(edit);
                    for (name, msg, key) in [
                        ("char", WM_CHAR, 'x' as usize),
                        ("backspace", WM_KEYDOWN, VK_BACK as usize),
                        ("delete", WM_KEYDOWN, VK_DELETE as usize),
                        ("enter", WM_KEYDOWN, VK_RETURN as usize),
                        ("bracket", WM_CHAR, ')' as usize),
                    ] {
                        let before = editor::FULL_READS.get();
                        message(pane, msg, key, 1);
                        with_app(|app| {
                            let window = &app.windows[win];
                            editor::visible_lines(edit, wrap, 600);
                            window.chrome_snapshot(false);
                            editor::refresh_selection_overlays(window.active_edit(), true);
                        });
                        if editor::FULL_READS.get() != before {
                            read.push((name, wrap, split, pane == clone));
                        }
                    }
                    assert_eq!(editor::line_count(edit), lines + 1);
                    assert!(editor::line_index_is_right(edit));
                    assert!(editor::line_index_is_right(clone));
                }
            });
        }
    }
    assert_eq!(read, []);
}

#[test]
fn bl049_time_to_apply_new_colours() {
    let body =
        "    fn item(x: u32) -> Option<u32> { let y = \"abc\"; None } // note\n".repeat(1_500);
    let (mut app, win, edit) = app_with(&body, Language::Rust);
    let middle = editor::length(edit) / 2;
    editor::select(edit, middle, middle, true);
    let mut times = Vec::new();
    for _ in 0..9 {
        message(edit, WM_CHAR, 'x' as usize, 1);
        app.on_editor_changed(win, edit);
        app.run_validation_for_active(win);
        // Time only the turn that applies the result.
        let mut last = Duration::ZERO;
        while app.windows[win].tabs[0].needs_validation {
            thread::sleep(Duration::from_millis(5));
            let start = Instant::now();
            app.finish_jobs();
            last = start.elapsed();
        }
        times.push(last);
    }
    times.sort();
    println!(
        "colours applied in {:?} (median), {:?} (worst)",
        times[4], times[8]
    );
    // Far above the usual time, as other programs can slow this down.
    assert!(times[4] < Duration::from_millis(500));
}

#[test]
fn bl049_both_panes_keep_their_colours_through_edits() {
    let line = "let a = \"b\"; // é😀\n";
    let (mut app, win, edit) = app_with(&line.repeat(4_000), Language::Rust);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    let check = |app: &App, place: &str| {
        let window = &app.windows[win];
        let spans = highlight::tokenize(window.tabs[0].language, &editor::text(edit), window.dark);
        for pane in [edit, clone] {
            editor::settle_colors(pane);
            let (shown, wrong) =
                editor::check_colors(pane, &spans, highlight::default_color(window.dark));
            assert!(shown > 0, "nothing shown: {place}");
            assert_eq!(wrong, [], "{place}, clone={}", pane == clone);
        }
    };
    let validate = |app: &mut App| {
        app.run_validation_for_active(win);
        wait_until(app, |app| !app.windows[win].tabs[0].needs_validation);
    };
    app.windows[win].tabs[0].needs_validation = true;
    validate(&mut app);
    check(&app, "opened");
    let middle = editor::length(edit) / 2;
    editor::select(clone, middle, middle, true);
    check(&app, "panes apart");

    // The clone shows text below the edits.
    app.with_tls(|| {
        editor::select(edit, 0, 0, true);
        for unit in "let new = 1;".encode_utf16() {
            message(edit, WM_CHAR, unit as usize, 1);
        }
        for _ in 0..70 {
            message(edit, WM_KEYDOWN, VK_RETURN as usize, 1);
            message(edit, WM_CHAR, 13, 1);
        }
        // Text that was not on screen before is coloured without waiting for the new spans.
        let end = editor::length(clone);
        editor::select(clone, end, end, true);
        editor::settle_colors(clone);
    });
    assert!(app.windows[win].tabs[0].needs_validation);
    editor::select(edit, 40 * 90, 40 * 90, true);
    check(&app, "typed");
    validate(&mut app);
    check(&app, "typed, new spans");

    editor::select(edit, 0, 0, true);
    editor::replace(edit, "/* ");
    app.on_editor_changed(win, edit);
    validate(&mut app);
    check(&app, "all a comment");
    app.action(win, Action::Undo);
    validate(&mut app);
    check(&app, "undone");
    app.set_theme_mode(ThemeMode::Dark);
    check(&app, "dark");
    app.windows[win].tabs[0].language = Language::Python;
    validate(&mut app);
    check(&app, "language");
    app.action(win, Action::ToggleSyntax);
    let ink = Some(highlight::default_color(true));
    for pane in [edit, clone] {
        editor::settle_colors(pane);
        assert_eq!(editor::ink(pane, 0, editor::length(pane)), ink);
    }
}

#[test]
fn bl043_joined_characters_reach_both_panes_unchanged() {
    let mut bad = Vec::new();
    for (name, first, then) in [
        ("heart", "❤\u{fe0f}", ""),
        ("family", "👩\u{200d}👩", ""),
        ("undo", "👩\u{200d}👩", "z"),
        ("skin", "👍🏽", ""),
        ("keycap", "1\u{fe0f}\u{20e3}", ""),
        ("flag", "🇬🇧", ""),
        ("accent", "e\u{301}", ""),
        ("jamo", "\u{1112}\u{1161}\u{11ab}", ""),
    ] {
        for in_clone in [true, false] {
            let (mut app, win, edit) = app_with("ab", Language::Plain);
            app.action(win, Action::SplitEditor);
            let clone = app.windows[win].split_clone;
            let pane = if in_clone { clone } else { edit };
            editor::select(pane, 1, 1, false);
            app.with_tls(|| {
                let type_text = |text: &str| {
                    for unit in text.encode_utf16() {
                        message(pane, WM_CHAR, unit as usize, 1);
                    }
                };
                type_text(first);
                let typed = [editor::text(edit), editor::text(clone)];
                let mut ok = typed.iter().all(|text| *text == format!("a{first}b"));
                if !then.is_empty() {
                    with_app(|app| app.action(win, Action::Undo));
                    ok &= editor::text(edit) == editor::text(clone);
                    type_text(then);
                    let text = editor::text(edit);
                    ok &= text == editor::text(clone) && text.matches(then).count() == 1;
                }
                if !ok {
                    bad.push((name, in_clone, typed));
                }
            });
        }
    }
    assert_eq!(bad, []);
}

#[test]
fn bl109_undo_is_exact_in_both_panes_of_a_very_long_line_with_emoji() {
    let old = format!("[a❤\u{fe0f} b,{}2]\nnext", "a,".repeat(35_000));
    for in_clone in [true, false] {
        let (mut app, win, edit) = app_with(&old, Language::Plain);
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        let pane = if in_clone { clone } else { edit };
        let mut wrong = Vec::new();
        app.with_tls(|| {
            let mut seen = vec![old.clone()];
            for (at, typed) in [(66_000, "xy"), (10, "👍🏽")] {
                editor::select(pane, at, at, false);
                for unit in typed.encode_utf16() {
                    message(pane, WM_CHAR, unit as usize, 1);
                }
                seen.push(editor::text(pane));
                assert!(seen.last().unwrap().contains(typed));
            }
            let mut step = |action: Action, expected: &str| {
                with_app(|app| app.action(win, action));
                if [edit, clone]
                    .iter()
                    .any(|&pane| editor::text(pane) != expected)
                {
                    wrong.push((in_clone, format!("{action:?}")));
                }
            };
            step(Action::Undo, &seen[1]);
            step(Action::Undo, &seen[0]);
            step(Action::Redo, &seen[1]);
            step(Action::Redo, &seen[2]);
        });
        assert_eq!(wrong, []);
    }
}

#[test]
fn bl113_bl114_deleting_and_dropping_reach_both_panes_of_a_very_long_line_with_emoji() {
    let old = format!("[a❤\u{fe0f} b,{}2]\nnext", "a,".repeat(35_000));
    for (in_clone, quickly) in [(false, true), (true, true), (false, false), (true, false)] {
        editor::DELETE_QUICKLY.set(Some(quickly));
        let (mut app, win, edit) = app_with(&old, Language::Plain);
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        let pane = if in_clone { clone } else { edit };
        let mut wrong = Vec::new();
        app.with_tls(|| {
            let mut expect = |what: &str, expected: &str| {
                for shown in [edit, clone] {
                    if editor::text(shown) != expected {
                        wrong.push((in_clone, quickly, what.to_owned(), shown == clone));
                    }
                }
            };
            let quick = editor::QUICK_DELETIONS.get();
            editor::select(pane, 60_000, 60_000, false);
            for _ in 0..3 {
                message(pane, WM_KEYDOWN, VK_BACK as usize, 1);
            }
            let mut erased: Vec<u16> = old.encode_utf16().collect();
            erased.drain(59_997..60_000);
            let erased = String::from_utf16(&erased).unwrap();
            expect("erased", &erased);
            let quick = editor::QUICK_DELETIONS.get() - quick;
            assert_eq!(quick, if quickly { 3 } else { 0 });
            editor::select(pane, 1, 1, true);
            let mut place = POINT { x: 0, y: 0 };
            message(pane, EM_POSFROMCHAR, &mut place as *mut POINT as usize, 1);
            place.y += 2;
            unsafe { ClientToScreen(pane, &mut place) };
            crate::ole_drop::drop_text(pane, "xyz", place.x, place.y);
            unsafe {
                let mut msg = std::mem::zeroed();
                while PeekMessageW(&mut msg, pane, 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&msg);
                }
            }
            // It lands where the control finds the place, which is not next to an emoji's parts.
            let dropped = editor::text(pane);
            assert_eq!(dropped.replacen("xyz", "", 1), erased);
            assert_ne!(dropped, erased);
            expect("dropped", &dropped);
            for (action, expected) in [
                (Action::Undo, &erased),
                (Action::Undo, &old),
                (Action::Redo, &erased),
                (Action::Redo, &dropped),
            ] {
                with_app(|app| app.action(win, action));
                expect(&format!("{action:?}"), expected);
            }
        });
        assert_eq!(wrong, []);
    }
}

#[test]
fn bl043_an_emoji_typed_in_the_clone_is_undone_whole() {
    let (mut app, win, edit) = app_with("ab", Language::Plain);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    editor::select(clone, 1, 1, false);
    let (half, typed, undone) = app.with_tls(|| {
        let mut units = [0u16; 2];
        '😀'.encode_utf16(&mut units);
        message(clone, WM_CHAR, units[0] as usize, 1);
        let half = editor::text(edit);
        message(clone, WM_CHAR, units[1] as usize, 1);
        let typed = editor::text(edit);
        with_app(|app| app.action(win, Action::Undo));
        let undone = [editor::text(edit), editor::text(clone)];
        (half, typed, undone)
    });
    assert_eq!((half.as_str(), typed.as_str()), ("ab", "a😀b"));
    assert_eq!(undone, ["ab", "ab"]);
}

#[test]
fn bl043_clone_is_editable_after_a_viewed_file_becomes_a_document() {
    let (mut app, win, edit) = app_with("page", Language::Plain);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    let read_only =
        |edit| unsafe { GetWindowLongW(edit, GWL_STYLE) } as u32 & ES_READONLY as u32 != 0;
    // What the clone holds while its tab shows a page of a large file.
    editor::load(clone, "page", true);
    editor::load(edit, "small", false);
    app.on_editor_changed(win, edit);
    let result = (editor::text(clone), read_only(clone));
    drop(app);
    assert_eq!(result, ("small".into(), false));
}

#[test]
fn bl048_the_pane_left_behind_still_gets_its_colours() {
    let mut coloured = Vec::new();
    // An edit just before the focus moves, and one that arrives after it moved.
    for edit_first in [true, false] {
        let (mut app, win, left) = app_with("", Language::Rust);
        app.new_tab(win, None);
        app.windows[win].tabs[1].language = Language::Rust;
        app.windows[win].tabs[1].language_locked = true;
        let right = app.windows[win].tabs[1].edit;
        app.windows[win].activate(0);
        app.test_hooks.picker_choices.push_back(Some(0));
        app.action(win, Action::SplitWithTab);
        app.drain_deferred_for_test();
        assert!(app.windows[win].right_tab_id().is_some());
        app.windows[win].focus_pane(left);
        for (edit, other) in [(left, right), (right, left)] {
            if !edit_first {
                app.windows[win].focus_pane(other);
            }
            editor::replace(edit, "fn main() {}");
            app.on_editor_changed(win, edit);
            app.windows[win].focus_pane(other);
        }
        app.with_tls(|| {
            for _ in 0..150 {
                let mut msg: MSG = unsafe { zeroed() };
                while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                    unsafe { DispatchMessageW(&msg) };
                }
                with_app(App::finish_jobs);
                thread::sleep(std::time::Duration::from_millis(10));
            }
        });
        coloured.push([0, 1].map(|i| app.windows[win].tabs[i].has_highlights));
    }
    assert_eq!(coloured, [[true, true]; 2]);
}

#[test]
fn bl043_half_a_character_is_the_same_in_both_panes() {
    let (mut app, win, edit) = app_with("a👩\u{200d}💻b", Language::Plain);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    let units = |edit| (0..editor::length(edit)).map(move |at| editor::unit_at(edit, at));
    let same = || units(edit).eq(units(clone));
    editor::select(edit, 0, 0, false);
    message(edit, WM_CHAR, 0xD83D, 1);
    app.on_editor_changed(win, edit);
    let typed = same();
    app.new_tab(win, None);
    app.windows[win].activate(0);
    let shown = same();
    let half = editor::unit_at(edit, 0);
    drop(app);
    assert_eq!((half, typed, shown), (Some(0xD83D), true, true));
}

#[test]
fn bl048_commands_go_to_the_focused_pane() {
    let mut bad = Vec::new();
    let mut check = |name: &'static str, ok: bool| {
        if !ok {
            bad.push(name);
        }
    };
    let dir = tempfile::tempdir().unwrap();
    let ctrl = [VK_CONTROL];
    let ctrl_shift = [VK_CONTROL, VK_SHIFT];
    for compare in [false, true] {
        let mut app = TestApp::new();
        let win = app.new_window(true, None).unwrap();
        for name in ["left.txt", "right.txt"] {
            let path = dir.path().join(name);
            fs::write(&path, format!("{name}\nneedle\nneedle")).unwrap();
            assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        }
        app.windows[win].activate(1);
        let [left, right] = [1, 2].map(|i| app.windows[win].tabs[i].edit);
        let right_id = app.windows[win].tabs[2].id;
        if compare {
            app.start_compare_with_tab(win, right_id);
        } else {
            app.test_hooks.picker_choices.push_back(Some(1));
            app.action(win, Action::SplitWithTab);
            app.drain_deferred_for_test();
        }
        let visible = |edit| unsafe { GetWindowLongW(edit, GWL_STYLE) } as u32 & WS_VISIBLE != 0;
        check("both visible", visible(left) && visible(right));
        for edit in [left, right] {
            editor::select(edit, 0, 0, false);
        }
        press(&mut app, right, &ctrl_shift, VK_K);
        check("line action", editor::text(right) == "needle\nneedle");
        press(&mut app, right, &ctrl, VK_S);
        app.drain_deferred_for_test();
        let on_disk = |name: &str| fs::read_to_string(dir.path().join(name)).unwrap();
        check("save", on_disk("right.txt") == "needle\nneedle");
        check(
            "left kept",
            editor::text(left) == "left.txt\nneedle\nneedle",
        );
        check("still split", visible(left) && visible(right));
        press(&mut app, right, &ctrl, VK_Z);
        check("undo", editor::text(right) == "right.txt\nneedle\nneedle");
        app.windows[win].update_title();
        check(
            "title",
            ui_text(app.windows[win].hwnd).contains("right.txt"),
        );
        press(&mut app, right, &ctrl, VK_F);
        set_query(&app, win, "needle");
        app.find(win, true);
        check("find", editor::selected_text(right) == "needle");
        check("find left", editor::selected_text(left).is_empty());
        let window = &mut app.windows[win];
        check("panel", visible(window.controls.query));
        window.focus_editor();

        // Back in the left pane.
        press(&mut app, left, &ctrl_shift, VK_K);
        check("left action", editor::text(left) == "needle\nneedle");
        app.window_message(win, WM_CONTEXTMENU, right as usize, -1);
        check("right menu", !app.deferred.is_empty());
        app.deferred.clear();
        app.action(win, Action::DeleteLine);
        check("menu target", editor::text(right) == "right.txt\nneedle");
        check("panes stay", visible(left) && visible(right));

        // Closing the tab on the right leaves the left one.
        let win_id = app.windows[win].id;
        app.remove_tab_by_id(win_id, right_id);
        let window = &app.windows[win];
        check("left remains", window.selected().unwrap().edit == left);
        check("split ended", !window.split_pane_active());
    }

    let (mut app, win, edit) = app_with("one\ntwo\nthree", Language::Plain);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    editor::select(edit, 1, 1, false);
    editor::select(clone, 5, 5, false);
    press(&mut app, clone, &ctrl_shift, VK_K);
    check("clone line action", editor::text(edit) == "one\nthree");
    check("clone caret", editor::selection(clone).start == 4);
    check("own caret", editor::selection(edit).start == 1);
    press(&mut app, clone, &ctrl, VK_Z);
    check("clone undo", editor::text(edit) == "one\ntwo\nthree");
    check(
        "undo caret",
        (4..=9).contains(&editor::selection(clone).start),
    );
    check("own caret kept", editor::selection(edit).start == 1);
    editor::select(clone, 4, 7, false);
    let status = app.windows[win].chrome_snapshot(false).status;
    check(
        "status",
        status.contains("Ln 2") && status.contains("3 selected"),
    );
    app.window_message(win, WM_CONTEXTMENU, clone as usize, -1);
    check("clone menu", !app.deferred.is_empty());
    app.deferred.clear();
    app.action(win, Action::SelectAll);
    check(
        "select all",
        editor::selected_text(clone) == "one\ntwo\nthree",
    );
    check("select all left", editor::selected_text(edit).is_empty());
    app.action(win, Action::Delete);
    check("delete", editor::text(edit).is_empty());
    app.action(win, Action::Undo);
    check("delete undone", editor::text(clone) == "one\ntwo\nthree");
    unsafe { SetFocus(edit) };
    app.sync_pane_focus();
    check("focus left", app.windows[win].active_edit() == edit);
    unsafe { SetFocus(clone) };
    app.sync_pane_focus();
    check("focus clone", app.windows[win].active_edit() == clone);
    press(&mut app, edit, &ctrl_shift, VK_K);
    check("left line action", editor::text(clone) == "two\nthree");
    drop(app);
    assert_eq!(bad, [""; 0]);
}

#[test]
fn bl052_commands_replace_only_what_changed() {
    let mut bad = Vec::new();
    let mut check = |command: &'static str, what: &'static str, ok: bool| {
        if !ok {
            bad.push((command, what));
        }
    };
    let source = "{\"a\": 1,\n \"b\":   😀,\n\"c\": 3}".replace('😀', "\"😀\"");
    let commands: [(&str, Action); 3] = [
        ("duplicate", Action::DuplicateLine),
        ("delete", Action::DeleteLine),
        ("format", Action::Format),
    ];
    for (name, action) in commands
        .into_iter()
        .chain([("replace all", Action::Replace)])
    {
        let (mut app, win, edit) = app_with(&source, Language::Json);
        let end = editor::length(edit);
        let red = highlight::HighlightSpan {
            start_u16: end - 1,
            end_u16: end,
            color: 0x0000_00FF,
        };
        editor::apply_highlights(edit, &[red], highlight::default_color(false));
        editor::select(edit, 12, 12, false);
        match action {
            Action::Replace => {
                app.windows[win].show_panel(Panel::Replace);
                set_query(&app, win, "\"b\"");
                set_replacement(&app, win, "{\\rtf1 b}");
                app.replace_query(win, true);
                check(name, "rtf", editor::text(edit).contains(" {\\rtf1 b}:"));
            }
            _ => app.action(win, action),
        }
        wait_until(&mut app, |app| !app.windows[win].tabs[0].formatting);
        let edited = editor::text(edit);
        check(name, "edited", edited != source);
        if name != "format" {
            let end = editor::length(edit);
            let ink = editor::ink(edit, end - 1, end);
            check(name, "untouched text", ink == Some(red.color));
        }

        app.action(win, Action::Undo);
        check(name, "one undo step", editor::text(edit) == source);
        check(name, "no more undo", !editor::can_undo(edit));
        let caret = editor::selection(edit);
        check(name, "caret", (caret.start, caret.end) == (12, 12));
        app.action(win, Action::Redo);
        check(name, "redo", editor::text(edit) == edited);
        check(name, "redo caret", !editor::has_selection(edit));
    }

    // Nothing to change means nothing to save or undo.
    let (mut app, win, edit) = app_with("UPPER", Language::Plain);
    editor::select(edit, 0, 5, false);
    app.action(win, Action::ToUppercase);
    let clean = !editor::dirty(edit) && !editor::can_undo(edit);
    check("uppercase", "clean", clean);

    // Moving to another monitor updates the second pane too.
    editor::load(edit, "a\nb", false);
    app.action(win, Action::SplitEditor);
    let bounds = RECT {
        left: 0,
        top: 0,
        right: 900,
        bottom: 700,
    };
    app.change_dpi(win, 144, &bounds);
    let window = &app.windows[win];
    let line_height = |edit| {
        let y = |pos| message(edit, EM_POSFROMCHAR, pos, 0) >> 16;
        y(2) - y(0)
    };
    let heights = [edit, window.split_clone].map(line_height);
    check("dpi", "font", heights[0] > 0 && heights[0] == heights[1]);
    drop(app);
    assert_eq!(bad, []);
}

#[test]
fn bl066_compare_colours_both_panes_and_follows_edits() {
    let mut app = TestApp::new();
    let (win, [left, right]) =
        compare_texts(&mut app, "same\nold\ngone\nlast", "same\nnew\nlast\nmore");
    let lines = |edit| -> Vec<(DiffKind, usize, usize)> {
        let bands = editor::diff_bands(edit);
        bands.iter().map(|b| (b.kind, b.start, b.end)).collect()
    };
    use diff::DiffKind::{self, Added, Changed, Removed};
    assert_eq!(lines(left), [(Changed, 2, 3), (Removed, 3, 4)]);
    assert_eq!(lines(right), [(Changed, 2, 3), (Added, 4, 5)]);
    assert!(!editor::dirty(left) && !editor::can_undo(left));

    // F7 uses the comparison that is already there.
    let cached = &mut app.windows[win]
        .compare
        .comparison
        .as_mut()
        .unwrap()
        .summary;
    cached.added_lines = 77;
    app.action(win, Action::NextDiff);
    let notice = &app.windows[win].notice;
    assert!(notice.contains("Diff 2 of 2") && notice.contains("+77"));

    // An edit in either pane brings both up to date, and so does undoing it.
    editor::select(right, 0, 0, false);
    editor::replace(right, "top\n");
    app.on_editor_changed(win, right);
    assert_eq!(
        lines(right),
        [(Added, 1, 2), (Changed, 3, 4), (Added, 5, 6)]
    );
    app.windows[win].focus_pane(right);
    assert_eq!(lines(right).len(), 3);
    app.action(win, Action::Undo);
    assert_eq!(lines(right), [(Changed, 2, 3), (Added, 4, 5)]);
    editor::select(left, 0, -1, false);
    editor::replace(left, "same\nnew\nlast\nmore");
    app.on_editor_changed(win, left);
    assert_eq!((lines(left), lines(right)), (vec![], vec![]));
    app.action(win, Action::NextDiff);
    assert!(app.windows[win].notice.contains("identical"));

    // The colours go when the comparison does.
    editor::replace(left, "\nx");
    app.on_editor_changed(win, left);
    assert_eq!(lines(left).len(), 1);
    app.action(win, Action::CloseSplit);
    assert_eq!((lines(left), lines(right)), (vec![], vec![]));
    assert!(app.windows[win].compare.comparison.is_none());
}

#[test]
fn bl066_long_texts_are_compared_after_a_pause_or_on_another_thread() {
    let mut app = TestApp::new();
    let text = |lines: usize| -> String { (0..lines).map(|i| format!("line {i}\n")).collect() };
    let bands = |edit| editor::diff_bands(edit).len();

    // Too long for every key, short enough for the UI thread.
    let medium = text(10_000);
    let (win, [left, right]) = compare_texts(&mut app, &medium, &medium);
    assert!(app.windows[win].notice.contains("identical"));
    editor::select(left, 0, 0, false);
    editor::replace(left, "x");
    app.on_editor_changed(win, left);
    assert_eq!(bands(right), 0);
    let hwnd = app.windows[win].hwnd;
    app.window_message(win, WM_TIMER, COMPARE_TIMER, 0);
    assert_eq!((bands(left), bands(right)), (1, 1));
    assert!(!app.windows[win].compare.comparing);

    // Longer ones never run here, and the step waits for the result.
    let long = text(60_000);
    editor::load(left, &format!("{long}left"), false);
    editor::load(right, &format!("{long}right"), false);
    app.on_editor_changed(win, left);
    app.on_editor_changed(win, right);
    app.action(win, Action::NextDiff);
    assert_eq!(app.windows[win].notice, "Comparing…");
    // The text changes before the result arrives, so the step must not move the caret.
    editor::select(left, 0, 0, false);
    editor::replace(left, "x");
    app.on_editor_changed(win, left);
    wait_for(&mut app, "the outdated comparison", |app| {
        !app.windows[win].compare.comparing
    });
    app.window_message(win, WM_TIMER, COMPARE_TIMER, 0);
    wait_for(&mut app, "the comparison", |app| {
        !app.windows[win].compare.comparing
    });
    assert_eq!((bands(left), bands(right)), (2, 2));
    assert_eq!(editor::selection(left).start, 1);
    assert!(!app.windows[win].notice.contains("Diff"));

    // A step asked for after the edit still waits for its result.
    editor::replace(left, "y");
    app.on_editor_changed(win, left);
    app.action(win, Action::NextDiff);
    wait_for(&mut app, "the comparison", |app| {
        app.windows[win].notice.contains("of 2")
    });
    assert_eq!((bands(left), bands(right)), (2, 2));
    assert!(!app.windows[win].compare.comparing && app.windows[win].hwnd == hwnd);
}

#[test]
fn bl066_compare_follows_the_page_of_a_large_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.log");
    let line = "a line of the log\n";
    let mut body = line.repeat(500_000);
    body.replace_range(0..1, "A");
    fs::write(&path, body).unwrap();
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let plain = app.windows[win].tabs[0].edit;
    editor::load(plain, &line.repeat(3), false);
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let paged = app.windows[win].tabs[1].edit;
    app.action(win, Action::CompareWithTab);
    assert!(app.windows[win].notice.contains("Diff 1 of"));
    assert!(!editor::diff_bands(paged).is_empty());
    app.action(win, Action::NextPage);
    assert!(editor::diff_bands(paged).is_empty());
    app.window_message(win, WM_TIMER, COMPARE_TIMER, 0);
    assert!(!editor::diff_bands(paged).is_empty());
}

#[test]
fn phase4b_compare_tabs_and_split_editor_shared_undo() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, None));

    // BL-032 / BL-037 / BL-038: Compare two in-memory unsaved tabs with Next/Prev Diff
    let edit0 = app.windows[win].tabs[0].edit;
    let edit1 = app.windows[win].tabs[1].edit;
    editor::load(edit0, "line1\nold2\nline3\nold4", false);
    editor::load(edit1, "line1\nnew2\nline3\nnew4", false);
    app.windows[win].activate(0);
    app.action(win, Action::CompareWithTab);
    assert!(matches!(
        app.windows[win].split_mode,
        SplitMode::Compare { hunk_index: 0, .. }
    ));
    assert!(
        app.windows[win].notice.contains("Diff 1 of 2"),
        "notice: {}",
        app.windows[win].notice
    );
    app.action(win, Action::NextDiff);
    assert!(app.windows[win].notice.contains("Diff 2 of 2"));
    app.action(win, Action::PrevDiff);
    assert!(app.windows[win].notice.contains("Diff 1 of 2"));
    app.action(win, Action::CloseSplit);
    assert_eq!(app.windows[win].split_mode, SplitMode::None);

    // BL-036 / BL-039 / BL-040: Split editor same-document view shares edits & undo
    editor::load(edit0, "first line\nsecond line\nthird line", false);
    app.windows[win].activate(0);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    assert_eq!(editor::text(clone), "first line\nsecond line\nthird line");
    // Independent caret positions in the two views
    editor::select(edit0, 0, 0, false);
    editor::select(clone, 23, 23, false);
    assert_eq!(editor::selection(edit0).start, 0);
    assert_eq!(editor::selection(clone).start, 23);

    // Edit in clone propagates to primary & shares undo
    editor::replace(clone, "EDITED ");
    app.on_editor_changed(win, clone);
    assert_eq!(
        editor::text(edit0),
        "first line\nsecond line\nEDITED third line"
    );
    app.action(win, Action::Undo);
    assert_eq!(editor::text(edit0), "first line\nsecond line\nthird line");
    assert_eq!(editor::text(clone), "first line\nsecond line\nthird line");

    // Split with second tab shows two distinct open tabs side by side
    let tab1_id = app.windows[win].tabs[1].id;
    app.windows[win].split_mode = SplitMode::SplitEditor {
        right_tab_id: tab1_id,
    };
    app.windows[win].layout();
    assert!(app.windows[win].split_pane_active());
}

#[test]
fn bl085_bl097_one_undo_for_a_word_typed_in_the_second_pane() {
    let (mut app, win, edit) = app_with("one two\nthree\n", Language::Rust);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    app.windows[win].focus_pane(clone);
    // Typing is only followed exactly while its message is handled.
    app.with_tls(|| {
        editor::select(clone, 3, 3, false);
        for unit in "abc def".encode_utf16() {
            message(clone, WM_CHAR, unit as usize, 1);
        }
    });
    assert_eq!(editor::text(edit), "oneabc def two\nthree\n");
    for expected in ["oneabc  two\nthree\n", "one two\nthree\n"] {
        app.action(win, Action::Undo);
        assert_eq!(editor::text(edit), expected);
        assert_eq!(editor::text(clone), expected);
    }
    app.action(win, Action::Redo);
    app.action(win, Action::Redo);
    assert_eq!(editor::text(edit), "oneabc def two\nthree\n");
    app.action(win, Action::Undo);
    app.action(win, Action::Undo);

    // A command from the second pane gives the caret its old column back.
    editor::select(clone, 5, 5, false);
    app.action(win, Action::ToggleComment);
    assert_eq!(editor::text(edit), "// one two\nthree\n");
    app.action(win, Action::Undo);
    assert_eq!(editor::text(edit), "one two\nthree\n");
    assert_eq!(editor::selection(clone).start, 5);
}

#[test]
fn bl142_same_window_move_tab_preserves_split_and_compare_state() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, None));
    assert!(app.new_tab(win, None));
    let id0 = app.windows[win].tabs[0].id;
    let id1 = app.windows[win].tabs[1].id;
    let id2 = app.windows[win].tabs[2].id;
    editor::load(app.windows[win].tabs[0].edit, "alpha\n", false);
    editor::load(app.windows[win].tabs[1].edit, "beta\n", false);
    editor::load(app.windows[win].tabs[2].edit, "gamma\n", false);

    // Split mode: tab 0 on left, tab 2 active on right.
    app.windows[win].activate(2);
    app.windows[win].split_left = Some(id0);
    app.windows[win].split_mode = SplitMode::SplitEditor { right_tab_id: id2 };
    app.windows[win].layout();
    assert_eq!(app.windows[win].selected().unwrap().id, id2);

    // Reorder tab 2 to index 0 within the same window: active tab, split_left, and split_mode stay intact.
    app.move_tab(win, 2, win, Some(0));
    assert_eq!(app.windows[win].tabs[0].id, id2);
    assert_eq!(app.windows[win].selected().unwrap().id, id2);
    assert_eq!(app.windows[win].split_left, Some(id0));
    assert_eq!(
        app.windows[win].split_mode,
        SplitMode::SplitEditor { right_tab_id: id2 }
    );

    // Compare mode: tab 0 vs tab 1, reorder tab 1 to index 2.
    let pos1 = app.windows[win].tab_pos(id1).unwrap();
    app.windows[win].activate(pos1);
    app.windows[win].split_left = Some(id0);
    app.windows[win].split_mode = SplitMode::Compare {
        right_tab_id: id1,
        hunk_index: 0,
    };
    app.windows[win].layout();

    app.move_tab(win, pos1, win, Some(2));
    assert_eq!(app.windows[win].selected().unwrap().id, id1);
    assert_eq!(app.windows[win].split_left, Some(id0));
    assert_eq!(
        app.windows[win].split_mode,
        SplitMode::Compare {
            right_tab_id: id1,
            hunk_index: 0,
        }
    );
}

#[test]
fn bl149_hibernate_rehydrates_clean_and_dirty_tabs_and_preserves_state() {
    let dir = tempfile::tempdir().unwrap();
    let clean_path = dir.path().join("clean.txt");
    let dirty_path = dir.path().join("dirty.txt");
    let body = (0..120)
        .map(|i| format!("line {i} payload\n"))
        .collect::<String>();
    std::fs::write(&clean_path, &body).unwrap();
    std::fs::write(&dirty_path, "disk original\n").unwrap();

    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, Some((clean_path.clone(), load(&clean_path).unwrap()))));
    assert!(app.new_tab(win, Some((dirty_path.clone(), load(&dirty_path).unwrap()))));

    // Set caret, scroll top, and search query on clean tab (index 1).
    app.windows[win].show_tab(1, None);
    let clean_edit = app.windows[win].tabs[1].edit;
    let caret = 300;
    editor::select(clean_edit, caret, caret, true);
    message(clean_edit, EM_LINESCROLL, 0, 20);
    let scroll_before = message(clean_edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
    assert!(scroll_before > 0);
    app.windows[win].show_panel(Panel::Find);
    unsafe {
        SetWindowTextW(app.windows[win].controls.query, w!("payload"));
    }
    app.windows[win].tabs[1].search.query = "payload".into();

    // Dirty tab (index 2) without a flushed session draft must stay dirty across hibernation
    // and serialize a draft during checkpoint.
    app.windows[win].show_tab(2, None);
    let dirty_edit = app.windows[win].tabs[2].edit;
    editor::load(dirty_edit, "unsaved edit needle\n", false);
    message(dirty_edit, EM_SETMODIFY, 1, 0);
    app.windows[win].tabs[2].draft_seq += 1;

    // Make untitled tab (index 0) active and age tabs 1 & 2 past idle duration.
    app.windows[win].show_tab(0, None);
    let old = Instant::now() - Duration::from_secs(120);
    app.windows[win].tabs[1].hibernate.last_active_at = old;
    app.windows[win].tabs[2].hibernate.last_active_at = old;

    // Hot limit 1 keeps only the active tab live; tabs 1 and 2 hibernate.
    let evicted = app.hibernate_idle_tabs_at(win, Instant::now(), 1, Duration::from_secs(60));
    assert_eq!(evicted, 2);
    assert!(app.windows[win].tabs[1].unloaded().is_some());
    assert!(app.windows[win].tabs[1].edit.is_null());
    assert!(!app.windows[win].tabs[1].dirty());
    assert!(app.windows[win].tabs[2].unloaded().is_some());
    assert!(app.windows[win].tabs[2].edit.is_null());
    assert!(app.windows[win].tabs[2].dirty());

    // Snapshot must flush a real draft file for the in-memory hibernated dirty tab instead of
    // writing `dirty: true, draft_id: None`.
    let session_dir = dir.path().join("session");
    app.session_dir = Some(session_dir.clone());
    app.settings.restore_session = true;
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let loaded_session = match session::load_session_status(&session_dir) {
        session::SessionLoad::Loaded(s) => s,
        other => panic!("expected saved session, got {other:?}"),
    };
    let saved_dirty = loaded_session.windows[0]
        .tabs
        .iter()
        .find(|t| t.path.as_deref() == Some(dirty_path.to_string_lossy().as_ref()))
        .unwrap();
    assert!(saved_dirty.dirty);
    let draft_id = saved_dirty
        .draft_id
        .as_deref()
        .expect("draft_id must be flushed")
        .to_owned();
    assert_eq!(
        session::read_draft(&session_dir, &draft_id).unwrap(),
        "unsaved edit needle\n"
    );

    // A second checkpoint (e.g. next autosave/exit) must preserve the draft_id and never prune
    // the draft file of an in-memory hibernated dirty tab.
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let loaded_session_2 = match session::load_session_status(&session_dir) {
        session::SessionLoad::Loaded(s) => s,
        other => panic!("expected second saved session, got {other:?}"),
    };
    let saved_dirty_2 = loaded_session_2.windows[0]
        .tabs
        .iter()
        .find(|t| t.path.as_deref() == Some(dirty_path.to_string_lossy().as_ref()))
        .unwrap();
    assert!(saved_dirty_2.dirty);
    assert_eq!(saved_dirty_2.draft_id.as_deref(), Some(draft_id.as_str()));
    assert_eq!(
        session::read_draft(&session_dir, &draft_id).unwrap(),
        "unsaved edit needle\n"
    );

    // Rehydrating clean tab preserves path, caret, scroll top, and search state.
    app.windows[win].show_tab(1, None);
    assert!(app.windows[win].tabs[1].unloaded().is_none());
    let rehydrated = app.windows[win].tabs[1].edit;
    assert!(!rehydrated.is_null());
    assert_eq!(editor::selection(rehydrated).start, caret);
    assert_eq!(
        app.windows[win].tabs[1].path.as_deref(),
        Some(clean_path.as_path())
    );
    assert_eq!(app.windows[win].tabs[1].search.query, "payload");
    assert!(message(rehydrated, EM_GETFIRSTVISIBLELINE, 0, 0) > 0);

    // Rehydrating dirty tab restores unsaved text and dirty flag.
    app.windows[win].show_tab(2, None);
    assert!(app.windows[win].tabs[2].unloaded().is_none());
    assert!(app.windows[win].tabs[2].dirty());
    assert_eq!(
        editor::text(app.windows[win].tabs[2].edit),
        "unsaved edit needle\n"
    );
}

#[test]
fn bl149_find_all_tabs_streams_unloaded_without_hydrating_zero_match_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let miss_path = dir.path().join("miss.txt");
    let hit_path = dir.path().join("hit.txt");
    std::fs::write(&miss_path, "nothing relevant here\n").unwrap();
    std::fs::write(&hit_path, "unique_needle_xyz\n").unwrap();

    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, Some((miss_path.clone(), load(&miss_path).unwrap()))));
    assert!(app.new_tab(win, Some((hit_path.clone(), load(&hit_path).unwrap()))));
    app.windows[win].show_tab(0, None);
    let old = Instant::now() - Duration::from_secs(120);
    app.windows[win].tabs[1].hibernate.last_active_at = old;
    app.windows[win].tabs[2].hibernate.last_active_at = old;
    assert_eq!(
        app.hibernate_idle_tabs_at(win, Instant::now(), 1, Duration::from_secs(60)),
        2
    );
    assert!(app.windows[win].tabs[1].edit.is_null());
    assert!(app.windows[win].tabs[2].edit.is_null());

    app.windows[win].show_panel(Panel::Find);
    unsafe {
        SetWindowTextW(app.windows[win].controls.query, w!("unique_needle_xyz"));
    }
    app.find_all_tabs(win);

    // 0-match unloaded tab stays unloaded with null HWND; matching tab hydrates with hits.
    assert!(app.windows[win].tabs[1].unloaded().is_some());
    assert!(app.windows[win].tabs[1].edit.is_null());
    assert!(app.windows[win].tabs[2].unloaded().is_none());
    assert!(!app.windows[win].tabs[2].edit.is_null());
    assert_eq!(app.windows[win].active_results().unwrap().hits.len(), 1);
}
