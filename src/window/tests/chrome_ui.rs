use super::*;

#[test]
fn centered_dialog_origin_centers_and_clamps_to_work_area() {
    let owner = RECT {
        left: 200,
        top: 100,
        right: 1200,
        bottom: 800,
    };
    let dlg = RECT {
        left: 0,
        top: 0,
        right: 300,
        bottom: 160,
    };
    let work = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1040,
    };
    assert_eq!(centered_origin(owner, dlg, Some(work)), (550, 370));

    // Owner partially off the left/bottom edge still keeps dialog fully inside work area.
    let edge_owner = RECT {
        left: -200,
        top: 900,
        right: 200,
        bottom: 1200,
    };
    assert_eq!(centered_origin(edge_owner, dlg, Some(work)), (0, 880));
}

#[test]
fn untitled_tab_label_previews_content_and_truncates() {
    assert_eq!(untitled_tab_label(""), "Untitled");
    assert_eq!(untitled_tab_label("   \n\t\r\n  "), "Untitled");
    assert_eq!(
        untitled_tab_label("\n\n  Hello world  \nnext"),
        "Hello world"
    );
    assert_eq!(
        untitled_tab_label("{\n  \"name\": \"lightpad\"\n}"),
        "{ \"name\": \"lightpad\""
    );
    assert_eq!(
        untitled_tab_label("alpha   \t  beta    gamma"),
        "alpha beta gamma"
    );
    let long = untitled_tab_label("123456789012345678901234567890abcdef");
    assert_eq!(long.chars().count(), 30);
    assert!(long.ends_with('…'));

    let utf8 =
        untitled_tab_label("😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀extra");
    assert_eq!(utf8.chars().count(), 30);
    assert!(utf8.ends_with('…'));
}

#[test]
fn empty_untitled_tab_not_dirty_and_closing_last_tab_closes_app() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");

    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(true, None).unwrap();

    // Typing into an untitled tab marks it dirty and writes a session snapshot.
    let edit = app.windows[win].tabs[0].edit;
    editor::select(edit, 0, 0, false);
    editor::replace(edit, "temporary text");
    assert!(editor::dirty(edit));
    assert!(app.windows[win].tabs[0].dirty());
    app.snapshot_session();
    assert!(session::load_session(&session_dir).is_some());

    // Emptying an untitled tab clears Tab::dirty() even though RichEdit's modify bit is set.
    editor::select(edit, 0, -1, false);
    editor::replace(edit, "");
    assert!(editor::dirty(edit));
    assert!(!app.windows[win].tabs[0].dirty());

    // Closing the last tab does not prompt, closes the app, and clears session.json.
    app.queue_close_tab(win, 0);
    assert!(app.deferred.is_empty());
    assert!(app.windows.is_empty());
    assert!(session::load_session(&session_dir).is_none());
    if !app.notify_hwnd.is_null() {
        unsafe { DestroyWindow(app.notify_hwnd) };
    }

    // Clearing a saved file to empty still counts as dirty and prompts before closing.
    let file_path = dir.path().join("saved.txt");
    fs::write(&file_path, "original").unwrap();
    let mut app2 = TestApp::new();
    let win2 = app2.new_window(false, None).unwrap();
    let loaded = load(&file_path).unwrap();
    assert!(app2.new_tab(win2, Some((file_path, loaded))));
    let saved_edit = app2.windows[win2].tabs[0].edit;
    editor::select(saved_edit, 0, -1, false);
    editor::replace(saved_edit, "");
    assert!(app2.windows[win2].tabs[0].dirty());
    app2.queue_close_tab(win2, 0);
    assert!(matches!(
        app2.deferred.back(),
        Some(ModalTask::CloseTabFlow { .. })
    ));
    assert_eq!(app2.windows.len(), 1);
    app2.destroy_window(win2);
    if !app2.notify_hwnd.is_null() {
        unsafe { DestroyWindow(app2.notify_hwnd) };
    }
}

#[test]
fn aud007_gutter_width_uses_logical_line_count_under_word_wrap() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    if !app.windows[win].wrap {
        app.action(win, Action::Wrap);
    }
    let edit = app.windows[win].selected().unwrap().edit;

    // One very long logical line that wraps into many visual lines.
    let long_single_line = "word ".repeat(300);
    editor::load(edit, &long_single_line, false);
    app.on_editor_changed(win, edit);
    let vis_lines = message(edit, EM_GETLINECOUNT, 0, 0) as i32;
    assert!(
        vis_lines > 1,
        "expected wrapped line to span >1 visual lines"
    );
    assert_eq!(editor::line_count(edit), 1);
    assert_eq!(
        app.windows[win].active_gutter_width(),
        app.windows[win].chrome.gutter_width(1)
    );

    // Adding 1,000 logical lines widens the gutter width to 4 digits.
    let many_logical = "line\n".repeat(1_000);
    editor::load(edit, &many_logical, false);
    app.on_editor_changed(win, edit);
    assert_eq!(editor::line_count(edit), 1_001);
    assert_eq!(
        app.windows[win].active_gutter_width(),
        app.windows[win].chrome.gutter_width(1_001)
    );
}

#[test]
fn aud009_plain_note_skips_validation_bounded_worker_and_preview_cleanup() {
    let mut app = TestApp::new();
    assert!(!app.settings.live_diagnostics);
    let win = app.new_window(true, None).unwrap();

    // 1. 1 MiB Plain note skips validation worker & highlighting without copying.
    let plain_edit = app.windows[win].tabs[0].edit;
    let big_plain = "a".repeat(1024 * 1024);
    editor::load(plain_edit, &big_plain, false);
    let seq_before = app.windows[win].tabs[0].validation_seq;
    app.run_validation_for_active(win);
    assert_eq!(app.windows[win].tabs[0].validation_seq, seq_before);
    assert_eq!(app.windows[win].tabs[0].validation, ValidationState::Idle);
    assert!(!app.windows[win].tabs[0].has_highlights);
    assert!(app.validation_worker.handle.is_none());

    // 2. Bounded validation worker cancels superseded job and applies latest.
    let dir = tempfile::tempdir().unwrap();
    let json_path = dir.path().join("check.json");
    fs::write(&json_path, "{bad json").unwrap();
    assert!(app.new_tab(win, Some((json_path.clone(), load(&json_path).unwrap()))));
    assert!(!app.settings.live_diagnostics);
    // Live diagnostics off by default -> no validation run automatically.
    assert_eq!(app.windows[win].tabs[1].validation, ValidationState::Idle);
    // On-demand Validate works even when live diagnostics is off.
    app.action(win, Action::ValidateDocument);
    for _ in 0..50 {
        app.finish_jobs();
        if matches!(
            app.windows[win].tabs[1].validation,
            ValidationState::Error(_)
        ) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(
        app.windows[win].tabs[1].validation,
        ValidationState::Error(_)
    ));

    // ToggleLiveDiagnostics enables live diagnostics and cancels superseded jobs on rapid calls.
    app.action(win, Action::ToggleLiveDiagnostics);
    assert!(app.settings.live_diagnostics);
    let json_edit = app.windows[win].tabs[1].edit;
    editor::load(json_edit, "{\"ok\":1}", false);
    app.on_editor_changed(win, json_edit);
    app.run_validation_for_active(win);
    let first_cancel = Arc::clone(app.validation_worker.active_cancel.as_ref().unwrap());
    editor::load(json_edit, "{\"ok\":2}", false);
    app.on_editor_changed(win, json_edit);
    app.run_validation_for_active(win);
    assert!(first_cancel.load(Ordering::Relaxed));
    for _ in 0..50 {
        app.finish_jobs();
        if app.windows[win].tabs[1].validation == ValidationState::Valid {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(app.windows[win].tabs[1].validation, ValidationState::Valid);

    // 3. Markdown preview clears RichEdit & cache when hidden, non-Markdown, or > 2 MiB.
    let md_path = dir.path().join("big.md");
    fs::write(&md_path, "# Hello [link](https://example.com)\n").unwrap();
    assert!(app.new_tab(
        win,
        Some((md_path, load(&dir.path().join("big.md")).unwrap()))
    ));
    app.action(win, Action::ToggleMarkdownPreview);
    assert!(app.windows[win].right_pane_shown);
    assert!(app.windows[win].preview_cache.rendered.rtf.is_empty());
    assert!(!app.windows[win].preview_cache.rendered.links.is_empty());
    assert!(!editor::text(app.windows[win].preview).is_empty());

    // Switching to non-Markdown tab clears preview RichEdit and cached links/anchors.
    app.windows[win].activate(0);
    assert!(!app.windows[win].right_pane_shown);
    assert_eq!(editor::text(app.windows[win].preview), "");
    assert!(app.windows[win].preview_cache.rendered.links.is_empty());
    assert!(app.windows[win].preview_cache.rendered.anchors.is_empty());

    // Switching back and loading > 2 MiB Markdown displays the paused notice & clears caches.
    app.windows[win].activate(2);
    let md_edit = app.windows[win].selected().unwrap().edit;
    let huge_md = "# Title\n".repeat(300_000); // > 2 MiB
    assert!(huge_md.len() > markdown_preview::MAX_PREVIEW_BYTES);
    editor::load(md_edit, &huge_md, false);
    app.on_editor_changed(win, md_edit);
    app.windows[win].update_preview(false);
    assert_eq!(
        editor::text(app.windows[win].preview),
        markdown_preview::MAX_PREVIEW_NOTICE
    );
    assert!(app.windows[win].preview_cache.rendered.links.is_empty());
    assert!(app.windows[win].notice.contains("2 MiB"));
}

#[test]
fn aud014_clipboard_failed_message_updates_status() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    assert!(
        app.window_message(win, editor::WM_APP_CLIPBOARD_FAILED, 0, 0)
            .is_some()
    );
    assert!(app.windows[win].notice.contains("Clipboard busy"));
}

#[test]
fn ux_plain_default_quiet_chrome_and_document_info() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let win_id = app.windows[win].id;
    let tab_id = app.windows[win].tabs[0].id;
    let edit = app.windows[win].tabs[0].edit;

    // Typing "UPDATE shopping list" stays Language::Plain and suggests "Untitled.txt".
    editor::load(edit, "UPDATE shopping list", false);
    app.on_editor_changed(win, edit);
    app.run_validation_for_active(win);
    assert_eq!(app.windows[win].tabs[0].language, Language::Plain);
    assert!(matches!(
        app.prepare_save(win_id, tab_id, false),
        Some(SavePrep::Prompt { initial, .. }) if initial == "Untitled.txt"
    ));

    // Quiet default chrome hides language, format, and parse badge for unlocked Plain Text.
    let snap = app.windows[win].chrome_snapshot(false);
    assert!(!snap.show_language);
    assert!(!snap.can_format);
    assert!(!snap.parse_badge.is_some());

    // Structured file shows language & format controls.
    let json_path = dir.path().join("sample.json");
    fs::write(&json_path, "{\"a\":1}").unwrap();
    assert!(app.new_tab(
        win,
        Some((json_path, load(&dir.path().join("sample.json")).unwrap()))
    ));
    let snap_json = app.windows[win].chrome_snapshot(false);
    assert!(snap_json.show_language);
    assert!(snap_json.can_format);

    // Document Info displays words, chars, lines, language, encoding, EOL, tab text size, and process private memory.
    app.action(win, Action::DocumentInfo);
    app.drain_deferred_for_test();
    let (title, body) = app.test_hooks.infos.pop().unwrap();
    assert_eq!(title, "Document Info");
    assert!(body.contains("Language: JSON"));
    assert!(body.contains("Encoding: UTF-8"));
    assert!(body.contains("Line endings: LF"));
    assert!(body.contains("Tab text size (buffer estimate):"));
    assert!(body.contains("Process private memory (PrivateUsage):"));
}

#[test]
fn format_copy_toast_formats_single_plural_thousands_and_multi_cursor() {
    assert_eq!(format_copy_toast(0, 1), "✓ Copied to clipboard");
    assert_eq!(format_copy_toast(1, 1), "✓ Copied 1 char");
    assert_eq!(format_copy_toast(42, 1), "✓ Copied 42 chars");
    assert_eq!(format_copy_toast(1234, 1), "✓ Copied 1,234 chars");
    assert_eq!(format_copy_toast(15, 3), "✓ Copied 15 chars (3 cursors)");
    assert_eq!(format_copy_toast(1, 2), "✓ Copied 1 char (2 cursors)");
}

#[test]
fn editor_context_menu_enables_items_by_state_and_omits_ai_entries() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].selected().unwrap().edit;

    // Empty buffer: Undo, Redo, Cut, Copy, Delete, Select all are disabled.
    let empty_menu = app.build_menu(win, MenuKind::EditorContext).unwrap();
    let empty_items = read_popup_items(&empty_menu);
    let find_state = |items: &[(String, u32)], prefix: &str| {
        items
            .iter()
            .find(|(label, _)| label.starts_with(prefix))
            .map(|(_, state)| *state)
            .unwrap()
    };
    assert_ne!(find_state(&empty_items, "Undo") & MF_GRAYED, 0);
    assert_ne!(find_state(&empty_items, "Redo") & MF_GRAYED, 0);
    assert_ne!(find_state(&empty_items, "Cut") & MF_GRAYED, 0);
    assert_ne!(find_state(&empty_items, "Copy") & MF_GRAYED, 0);
    assert_ne!(find_state(&empty_items, "Delete") & MF_GRAYED, 0);
    assert_ne!(find_state(&empty_items, "Select all") & MF_GRAYED, 0);
    assert_eq!(find_state(&empty_items, "Find") & MF_GRAYED, 0);
    assert_eq!(find_state(&empty_items, "Replace") & MF_GRAYED, 0);
    // Zero AI entries anywhere in the context menu.
    for (label, _) in &empty_items {
        let lower = label.to_ascii_lowercase();
        assert!(!lower.contains("copilot"));
        assert!(!lower.contains("rewrite"));
        assert!(!lower.contains("summarize"));
        assert!(!lower.contains("ai"));
    }

    // With text and selection + edit history: Cut/Copy/Delete/Undo/Select all enabled.
    editor::load(edit, "hello world", false);
    editor::select(edit, 0, 5, false);
    editor::replace(edit, "hi");
    editor::select(edit, 0, 2, false);
    app.windows[win].wrap = true;
    let sel_menu = app.build_menu(win, MenuKind::EditorContext).unwrap();
    let sel_items = read_popup_items(&sel_menu);
    assert_eq!(find_state(&sel_items, "Undo") & MF_GRAYED, 0);
    assert_eq!(find_state(&sel_items, "Cut") & MF_GRAYED, 0);
    assert_eq!(find_state(&sel_items, "Copy") & MF_GRAYED, 0);
    assert_eq!(find_state(&sel_items, "Delete") & MF_GRAYED, 0);
    assert_eq!(find_state(&sel_items, "Select all") & MF_GRAYED, 0);
    assert_ne!(find_state(&sel_items, "Word wrap") & MF_CHECKED, 0);
    let expected_paste_grayed = !editor::clipboard_has_text();
    assert_eq!(
        (find_state(&sel_items, "Paste") & MF_GRAYED) != 0,
        expected_paste_grayed
    );

    // Read-only large-file viewer disables mutating actions while keeping Copy/Select all/Find.
    let dir = tempfile::tempdir().unwrap();
    let big_path = dir.path().join("ro.txt");
    fs::write(
        &big_path,
        vec![b'a'; document::LARGE_FILE_BYTES as usize + 10],
    )
    .unwrap();
    assert!(app.new_tab(win, Some((big_path.clone(), load(&big_path).unwrap()))));
    let view_edit = app.windows[win].selected().unwrap().edit;
    editor::select(view_edit, 0, 4, false);
    let view_menu = app.build_menu(win, MenuKind::EditorContext).unwrap();
    let view_items = read_popup_items(&view_menu);
    assert_ne!(find_state(&view_items, "Undo") & MF_GRAYED, 0);
    assert_ne!(find_state(&view_items, "Cut") & MF_GRAYED, 0);
    assert_eq!(find_state(&view_items, "Copy") & MF_GRAYED, 0);
    assert_ne!(find_state(&view_items, "Paste") & MF_GRAYED, 0);
    assert_ne!(find_state(&view_items, "Delete") & MF_GRAYED, 0);
    assert_eq!(find_state(&view_items, "Select all") & MF_GRAYED, 0);
    assert_ne!(find_state(&view_items, "Replace") & MF_GRAYED, 0);
}

#[test]
fn copy_action_and_shortcut_show_toast_only_when_selection_copied_and_timer_hides_it() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].selected().unwrap().edit;
    editor::load(edit, "hello lightpad", false);

    // Empty selection: Copy does not show toast.
    editor::select(edit, 0, 0, false);
    app.action(win, Action::Copy);
    assert!(app.windows[win].toast.text.is_none());

    // Selection present: Action::Copy copies and shows toast (retry briefly if OS clipboard busy).
    editor::select(edit, 6, 14, false); // "lightpad" (8 chars)
    for _ in 0..5 {
        app.action(win, Action::Copy);
        if app.windows[win].toast.text.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        app.windows[win].toast.text.as_deref(),
        Some("✓ Copied 8 chars")
    );

    // Timer expiration hides toast.
    app.window_message(win, WM_TIMER, TOAST_TIMER, 0);
    assert!(app.windows[win].toast.text.is_none());

    // Delete removes selection and marks buffer dirty.
    editor::select(edit, 5, 14, false);
    app.action(win, Action::Delete);
    assert_eq!(editor::text(edit), "hello");
    assert!(editor::dirty(edit));
}

#[test]
fn bl063_formatter_and_lexer_panics_are_ordinary_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.json");
    let bad = format!("{{\"a\":\"{}\"}}", format::TEST_PANIC);
    fs::write(&path, &bad).unwrap();
    let mut app = TestApp::new();
    app.format_on_save = true;
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    let wait = |app: &mut App, done: &dyn Fn(&App) -> bool| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(app) {
            assert!(Instant::now() < deadline, "a worker never answered");
            app.finish_jobs();
            thread::sleep(Duration::from_millis(5));
        }
    };

    // Format and Minify report an error and can run again.
    for minify in [false, true, false] {
        app.format(win, minify);
        assert!(app.windows[win].tabs[0].formatting);
        wait(&mut app, &|app| !app.windows[win].tabs[0].formatting);
    }
    app.drain_deferred_for_test();
    assert_eq!(app.test_hooks.alerts.len(), 3);
    assert_eq!(editor::text(edit), bad);

    // Format on save still saves, unformatted.
    let edited = format!("{bad} ");
    editor::load(edit, &edited, false);
    message(edit, EM_SETMODIFY, 1, 0);
    assert!(app.save(win, 0));
    assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    assert!(app.windows[win].notice.contains("format skipped"));

    // The shared validation and highlighting worker reports it and keeps serving.
    app.settings.live_diagnostics = true;
    app.run_validation_for_active(win);
    wait(&mut app, &|app| {
        matches!(
            app.windows[win].tabs[0].validation,
            ValidationState::Error(_)
        )
    });
    assert!(!app.windows[win].tabs[0].has_highlights);
    editor::load(edit, "{\"a\":1}", false);
    app.run_validation_for_active(win);
    wait(&mut app, &|app| {
        app.windows[win].tabs[0].validation == ValidationState::Valid
    });
    assert!(app.windows[win].tabs[0].has_highlights);

    // The preview renders on the UI thread and shows a note instead.
    let path = dir.path().join("bad.md");
    fs::write(&path, format!("# {}\n", format::TEST_PANIC)).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    app.action(win, Action::ToggleMarkdownPreview);
    assert!(editor::text(app.windows[win].preview).contains("can't be previewed"));
}

#[test]
fn phase3_visual_aids_and_distraction_free_mode() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].tabs[0].edit;
    editor::load(edit, "fn main() { let x = (1 + 2); }", false);

    // BL-027: Jump to matching bracket
    editor::select(edit, 10, 10, false); // '{'
    app.action(win, Action::JumpMatchingBracket);
    assert_eq!(editor::selection(edit).start, 29); // '}'

    // BL-029 & BL-030: Toggle whitespace markers & current-line highlight
    assert!(!app.windows[win].visual_aids.show_whitespace);
    app.action(win, Action::ToggleWhitespace);
    assert!(app.windows[win].visual_aids.show_whitespace);
    assert!(app.windows[win].visual_aids.highlight_current_line);
    app.action(win, Action::ToggleHighlightCurrentLine);
    assert!(!app.windows[win].visual_aids.highlight_current_line);

    // BL-031: Distraction-free mode hides chrome & line numbers, and restores them on exit
    app.windows[win].line_numbers = true;
    assert!(app.windows[win].chrome.top() > 0);
    assert!(app.windows[win].chrome.bottom() > 0);
    app.action(win, Action::ToggleDistractionFree);
    assert!(app.windows[win].chrome.is_distraction_free());
    assert_eq!(app.windows[win].chrome.top(), 0);
    assert_eq!(app.windows[win].chrome.bottom(), 0);
    assert!(!app.windows[win].line_numbers);
    app.action(win, Action::ToggleDistractionFree);
    assert!(!app.windows[win].chrome.is_distraction_free());
    assert!(app.windows[win].chrome.top() > 0);
    assert!(app.windows[win].chrome.bottom() > 0);
    assert!(app.windows[win].line_numbers);
}

#[test]
fn dark_theme_recolours_plain_text_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let txt = dir.path().join("a.txt");
    fs::write(&txt, "plain text\n").unwrap();
    let big = dir.path().join("big.log");
    fs::write(&big, "log line\n".repeat(1024 * 1024)).unwrap();
    let light = Some(highlight::default_color(false));
    let dark = Some(highlight::default_color(true));
    let ink = |edit| editor::ink(edit, 0, editor::length(edit));

    let mut app = TestApp::new();
    app.set_theme_mode(ThemeMode::Dark);
    let win = app.new_window(true, None).unwrap();
    for path in [&txt, &big] {
        assert!(app.new_tab(win, Some((path.clone(), load(path).unwrap()))));
    }
    let [scratch, plain, paged] = [0, 1, 2].map(|i| app.windows[win].tabs[i].edit);
    assert!(app.windows[win].tabs[2].is_read_only());
    app.run_validation_for_active(win);
    assert_eq!(ink(plain), dark);
    assert_eq!(ink(paged), dark);
    app.action(win, Action::NextPage);
    assert_eq!(ink(paged), dark);

    fs::write(&txt, "changed on disk\n").unwrap();
    app.windows[win].activate(1);
    app.force_reload_active_tab(win);
    for _ in 0..500 {
        app.finish_jobs();
        if editor::text(plain) == "changed on disk\n" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(editor::text(plain), "changed on disk\n");
    assert_eq!(ink(plain), dark);

    // Toggling recolours active, background and split views without touching dirty or undo.
    editor::replace(scratch, "keep");
    editor::select(scratch, 1, 3, false);
    editor::replace(scratch, "");
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    assert_eq!(ink(clone), dark);
    for (mode, expected) in [(ThemeMode::Light, light), (ThemeMode::Dark, dark)] {
        app.set_theme_mode(mode);
        for edit in [scratch, plain, paged, clone] {
            assert_eq!(ink(edit), expected);
        }
        assert!(!editor::dirty(plain) && !editor::can_undo(plain));
        assert!(editor::dirty(scratch));
    }

    // Undo and redo bring text back in the current theme, not the one it was typed in.
    app.set_theme_mode(ThemeMode::Light);
    app.windows[win].activate(0);
    app.action(win, Action::Undo);
    assert_eq!(editor::text(scratch), "keep");
    assert_eq!(ink(scratch), light);
    app.action(win, Action::Redo);
    assert_eq!(editor::text(scratch), "kp");
    assert_eq!(ink(scratch), light);
    app.action(win, Action::Undo);
    app.action(win, Action::Undo);
    assert_eq!(editor::text(scratch), "");
}

#[test]
fn bl041_top_menu_hover_switch_targets_other_root_menus_only() {
    let mut chrome = Chrome::new(96);
    let rects = chrome.top_menu_rects().expect("top menu rects visible");
    let help_rect = rects.iter().find(|(m, _)| *m == TopMenu::Help).unwrap().1;
    let tabs_rect = rects.iter().find(|(m, _)| *m == TopMenu::Tabs).unwrap().1;

    // Hovering Tabs while Help is open switches to Tabs.
    assert_eq!(
        hovered_other_top_menu(
            &rects,
            TopMenu::Help,
            (tabs_rect.left + tabs_rect.right) / 2,
            (tabs_rect.top + tabs_rect.bottom) / 2,
        ),
        Some(TopMenu::Tabs)
    );
    // Hovering Help while Help is already open does not re-trigger.
    assert_eq!(
        hovered_other_top_menu(
            &rects,
            TopMenu::Help,
            (help_rect.left + help_rect.right) / 2,
            (help_rect.top + help_rect.bottom) / 2,
        ),
        None
    );
    // Hovering inside the dropdown area below the menu bar does not switch.
    assert_eq!(
        hovered_other_top_menu(
            &rects,
            TopMenu::Help,
            (tabs_rect.left + tabs_rect.right) / 2,
            tabs_rect.bottom + 20,
        ),
        None
    );
    // Distraction-free mode hides the top bar, so top_menu_rects returns None.
    chrome.set_distraction_free(true);
    assert!(chrome.top_menu_rects().is_none());
}

#[test]
fn bl064_a_fast_second_click_counts_on_close_plus_and_paging() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    for _ in 0..14 {
        app.new_tab(win, None);
    }
    let y = strip_y(&app, win);
    let ids = |app: &App| -> Vec<u64> { app.windows[win].tabs.iter().map(|t| t.id).collect() };

    let plus = find_hit(&app, win, y, Hit::New);
    fast_clicks(&mut app, win, plus, y);
    assert_eq!(ids(&app).len(), 17);

    // As with two single clicks, the second one closes the tab that slid under the pointer.
    app.windows[win].activate(0);
    let before = ids(&app);
    let close = find_hit(&app, win, y, Hit::Close(1));
    fast_clicks(&mut app, win, close, y);
    assert_eq!(ids(&app), [&before[..1], &before[3..]].concat());

    // Double-clicking the empty strip or bar still does nothing.
    let before = ids(&app);
    let width = client(app.windows[win].hwnd).right;
    fast_clicks(&mut app, win, width - 3, y);
    fast_clicks(&mut app, win, width / 2, 2);
    assert_eq!(ids(&app), before);
    assert_eq!(app.windows[win].active, 0);

    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big.log");
    fs::write(&big, "log line\n".repeat(1024 * 1024)).unwrap();
    assert!(app.new_tab(win, Some((big.clone(), load(&big).unwrap()))));
    let start = |app: &App| match app.windows[win].selected().unwrap().mode {
        Mode::View { start, .. } => start,
        _ => panic!("not paged"),
    };
    app.action(win, Action::NextPage);
    let one = start(&app);
    app.action(win, Action::NextPage);
    let two = start(&app);
    app.action(win, Action::PrevPage);
    app.action(win, Action::PrevPage);
    assert!(start(&app) == 0 && one > 0 && two > one);
    let banner = app.windows[win].chrome.top() + app.windows[win].banner_height() / 2;
    let next = find_hit(&app, win, banner, Hit::ViewNext);
    fast_clicks(&mut app, win, next, banner);
    assert_eq!(start(&app), two);
}

#[test]
fn bl064_the_strip_scrolls_only_to_reveal_the_active_tab() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    for _ in 0..14 {
        app.new_tab(win, None);
    }
    let shows_active = |app: &App, tabs: &[(usize, i32)]| {
        tabs.iter().any(|&(tab, _)| tab == app.windows[win].active)
            && tabs.last().unwrap().0 < app.windows[win].tabs.len()
    };
    let y = strip_y(&app, win);
    let tabs = strip(&app, win);
    assert!(tabs.len() > 2 && tabs.last().unwrap().0 == 14);

    // Clicking a visible tab leaves the strip where it is, so letting go a little further
    // along or above cannot drop the tab somewhere else.
    let order: Vec<u64> = app.windows[win].tabs.iter().map(|t| t.id).collect();
    let (first, x) = tabs[0];
    for (up_x, up_y) in [(x, y), (x + 15, y), (x, 10)] {
        mouse(&mut app, win, WM_LBUTTONDOWN, x, y);
        assert_eq!(app.windows[win].active, first);
        assert_eq!(strip(&app, win), tabs);
        mouse(&mut app, win, WM_LBUTTONUP, up_x, up_y);
        let now: Vec<u64> = app.windows[win].tabs.iter().map(|t| t.id).collect();
        assert_eq!(now, order);
    }

    // One step left scrolls by one tab, and the end by as little as shows it.
    app.windows[win].activate(first - 1);
    assert_eq!(strip(&app, win)[0].0, first - 1);
    app.windows[win].activate(first + 1);
    assert_eq!(strip(&app, win)[0].0, first - 1);
    app.windows[win].activate(14);
    assert_eq!(strip(&app, win), tabs);

    // Resizing, minimising, another DPI and closed tabs keep the strip full and in range.
    app.windows[win].activate(first);
    let hwnd = app.windows[win].hwnd;
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) };
    let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
    let resize = |app: &mut App, width: i32| {
        unsafe {
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                width,
                height,
                SWP_NOMOVE | SWP_NOACTIVATE,
            )
        };
        app.window_message(win, WM_SIZE, 0, 0);
    };
    resize(&mut app, width * 3 / 4);
    assert_eq!(strip(&app, win)[0].0, first);
    resize(&mut app, width);
    assert_eq!(strip(&app, win), tabs);
    app.windows[win].activate(first + 2);
    unsafe { ShowWindow(hwnd, SW_SHOWMINNOACTIVE) };
    app.window_message(win, WM_SIZE, 0, 0);
    unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    app.window_message(win, WM_SIZE, 0, 0);
    assert_eq!(strip(&app, win), tabs);
    let dpi = app.windows[win].chrome.dpi();
    for dpi in [dpi * 2, dpi] {
        app.change_dpi(win, dpi, &rect);
        assert!(shows_active(&app, &strip(&app, win)));
    }
    let full = tabs.len();
    while app.windows[win].tabs.len() > 1 {
        let last = app.windows[win].tabs.len() - 1;
        app.queue_close_tab(win, last);
        app.drain_deferred_for_test();
        let tabs = strip(&app, win);
        assert!(shows_active(&app, &tabs));
        assert!(tabs.len() >= full.min(last));
    }
}

#[test]
fn bl068_search_options_and_results_are_in_the_tab_order() {
    let (mut app, win, edit) = app_with("one two one\none", Language::Plain);
    app.windows[win].show_panel(Panel::Find);
    let c = &app.windows[win].controls;
    let (query, case, word, regex) = (c.query, c.match_case, c.whole_word, c.regex);
    let (hide, refresh, close) = (c.hide, c.results_refresh, c.results_close);
    let list = c.results_list;
    let walk = |app: &mut App, from: HWND, modifiers: &[u16]| {
        let mut order = vec![from];
        loop {
            let at = *order.last().unwrap();
            assert!(press(app, at, modifiers, VK_TAB));
            let next = unsafe { GetFocus() };
            if next == from {
                return order;
            }
            assert!(!order.contains(&next), "Tab is stuck in {order:?}");
            order.push(next);
        }
    };
    let order = walk(&mut app, query, &[]);
    let at = order.iter().position(|&h| h == case).unwrap();
    assert_eq!(order[at..at + 3], [case, word, regex]);
    assert!(!order.contains(&list));

    set_query(&app, win, "one");
    app.find_all(win);
    assert_eq!(app.windows[win].active_results().unwrap().hits.len(), 3);
    let order = walk(&mut app, query, &[]);
    assert_eq!(order[order.len() - 4..], [hide, refresh, close, list]);
    let mut back = walk(&mut app, query, &[VK_SHIFT]);
    back[1..].reverse();
    assert_eq!(back, order);

    // The list keeps the focus while the arrows move through it. Enter jumps.
    let changed = (RESULTS_LIST | (LBN_SELCHANGE << 16)) as WPARAM;
    unsafe { SetFocus(close) };
    assert!(press(&mut app, close, &[], VK_TAB));
    assert_eq!(message(list, LB_GETCURSEL, 0, 0), 0);
    assert!(!press(&mut app, list, &[], VK_DOWN));
    message(list, LB_SETCURSEL, 1, 0);
    app.window_message(win, WM_COMMAND, changed, list as LPARAM);
    assert_eq!(unsafe { GetFocus() }, list);
    assert!(press(&mut app, list, &[], VK_RETURN));
    assert_eq!(unsafe { GetFocus() }, edit);
    assert_eq!(editor::selection(edit).start, 8);

    // A click still jumps straight away.
    unsafe { SetFocus(list) };
    app.shortcut(&MSG {
        hwnd: list,
        message: WM_LBUTTONDOWN,
        wParam: 0,
        lParam: 0,
        time: 0,
        pt: POINT { x: 0, y: 0 },
    });
    message(list, LB_SETCURSEL, 2, 0);
    app.window_message(win, WM_COMMAND, changed, list as LPARAM);
    assert_eq!(unsafe { GetFocus() }, edit);

    // Without the panel the results are a ring of their own, and Enter presses their buttons.
    app.windows[win].show_panel(Panel::Hidden);
    assert_eq!(walk(&mut app, list, &[]), [list, refresh, close]);
    assert!(press(&mut app, close, &[], VK_RETURN));
    assert!(app.windows[win].active_results().is_none());
    assert_eq!(editor::text(edit), "one two one\none");
}

#[test]
fn bl068_banner_buttons_work_from_the_keyboard() {
    let (mut app, win, edit) = app_with("text", Language::Plain);
    assert!(!press(&mut app, edit, &[], VK_F6), "no banner to go to");

    app.windows[win].recovery_banner = Some(("Drafts were kept".into(), true));
    assert!(press(&mut app, edit, &[], VK_F6));
    assert!(press(&mut app, edit, &[], VK_TAB));
    assert!(press(&mut app, edit, &[], VK_RIGHT));
    assert!(press(&mut app, edit, &[], VK_RETURN));
    assert!(app.windows[win].recovery_banner.is_none(), "Dismiss");

    // Holding Enter does not go on into the document.
    let held = MSG {
        hwnd: edit,
        message: WM_KEYDOWN,
        wParam: VK_RETURN as usize,
        lParam: 1 << 30,
        time: 0,
        pt: POINT { x: 0, y: 0 },
    };
    assert!(app.shortcut(&held));
    assert!(!press(&mut app, edit, &[], VK_RETURN));
    assert!(!app.shortcut(&held));

    // Nor does an Enter meant for a button that went away just before.
    app.windows[win].recovery_banner = Some(("Drafts were kept".into(), true));
    assert!(press(&mut app, edit, &[], VK_F6));
    app.windows[win].recovery_banner = None;
    assert!(press(&mut app, edit, &[], VK_RETURN));
    assert!(!press(&mut app, edit, &[], VK_RETURN));

    // Shift+Tab goes round to the last button, and Space presses it.
    app.windows[win].selected_mut().unwrap().disk_conflict = true;
    assert!(press(&mut app, edit, &[], VK_F6));
    assert!(press(&mut app, edit, &[VK_SHIFT], VK_TAB));
    assert!(press(&mut app, edit, &[], VK_SPACE));
    assert!(!app.windows[win].selected().unwrap().disk_conflict);

    // Escape, typing or a click hands the keys back to the text.
    app.windows[win].selected_mut().unwrap().disk_conflict = true;
    assert!(press(&mut app, edit, &[], VK_F6));
    assert!(press(&mut app, edit, &[], VK_ESCAPE));
    assert!(!press(&mut app, edit, &[], VK_RETURN));
    assert!(press(&mut app, edit, &[], VK_F6));
    assert!(!press(&mut app, edit, &[], VK_A));
    assert!(!press(&mut app, edit, &[], VK_RETURN));
    assert!(press(&mut app, edit, &[], VK_F6));
    assert!(!app.shortcut(&MSG {
        message: WM_LBUTTONDOWN,
        ..held
    }));
    assert!(!press(&mut app, edit, &[], VK_RETURN));
    assert!(app.windows[win].selected().unwrap().disk_conflict);

    // The banner stays usable in distraction-free mode.
    app.action(win, Action::ToggleDistractionFree);
    assert!(press(&mut app, edit, &[], VK_F6));
    assert!(press(&mut app, edit, &[VK_SHIFT], VK_TAB));
    assert!(press(&mut app, edit, &[], VK_SPACE));
    assert!(!app.windows[win].selected().unwrap().disk_conflict);
    app.action(win, Action::ToggleDistractionFree);

    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big.json");
    fs::write(&big, format!("[{}1]", "{\"a\":1},".repeat(1_200_000))).unwrap();
    assert!(app.new_tab(win, Some((big.clone(), load(&big).unwrap()))));
    let edit = app.windows[win].active_edit();
    let pretty = |app: &App| {
        matches!(
            app.windows[win].selected().unwrap().mode,
            Mode::View { pretty: true, .. }
        )
    };
    let was = pretty(&app);
    // Back from the first button (Next, there is no previous page): Wrap, then Pretty.
    assert!(press(&mut app, edit, &[], VK_F6));
    assert!(press(&mut app, edit, &[], VK_LEFT));
    assert!(press(&mut app, edit, &[], VK_LEFT));
    assert!(press(&mut app, edit, &[], VK_RETURN));
    assert_eq!(pretty(&app), !was);
    assert!(press(&mut app, edit, &[], VK_SPACE), "the focus stays");
    assert_eq!(pretty(&app), was);
}

#[test]
fn bl068_left_and_right_move_between_menus_but_not_out_of_submenus() {
    let highlight = |menu: HMENU, at: u32| {
        let info = MENUITEMINFOW {
            cbSize: size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_STATE,
            fState: MFS_HILITE,
            ..unsafe { zeroed() }
        };
        assert_ne!(unsafe { SetMenuItemInfoW(menu, at, 1, &info) }, 0);
    };
    let menu = Popup::new();
    menu.item(1, "Plain", 0);
    let beside = |active, key| top_menu_beside(menu.0, active, key);
    // Nothing chosen yet, then a plain item: both keys leave, wrapping at the ends.
    for _ in 0..2 {
        assert_eq!(beside(TopMenu::Edit, VK_LEFT), Some(TopMenu::File));
        assert_eq!(beside(TopMenu::Edit, VK_RIGHT), Some(TopMenu::Search));
        assert_eq!(beside(TopMenu::File, VK_LEFT), Some(TopMenu::Help));
        assert_eq!(beside(TopMenu::Help, VK_RIGHT), Some(TopMenu::File));
        assert_eq!(beside(TopMenu::Help, VK_DOWN), None);
        highlight(menu.0, 0);
    }

    let menu = Popup::new();
    let submenu = Popup::new();
    submenu.item(1, "Inner", 0);
    menu.submenu("More", submenu);
    let beside = |key| top_menu_beside(menu.0, TopMenu::Edit, key);
    highlight(menu.0, 0);
    assert_eq!(beside(VK_RIGHT), None, "opens the submenu");
    assert_eq!(beside(VK_LEFT), Some(TopMenu::File));
    highlight(unsafe { GetSubMenu(menu.0, 0) }, 0);
    assert_eq!(beside(VK_LEFT), None, "closes the submenu");
    assert_eq!(beside(VK_RIGHT), Some(TopMenu::Search));

    // The menu can still get another key while it closes.
    let rects = Chrome::new(96).top_menu_rects().unwrap();
    let hook = TopMenuSwitchHook::install(null_mut(), &menu, TopMenu::Edit, rects);
    for (key, used) in [(VK_RIGHT, 1), (VK_ESCAPE, 0)] {
        let mut msg: MSG = unsafe { zeroed() };
        msg.message = WM_KEYDOWN;
        msg.wParam = key as usize;
        let msg = &msg as *const MSG as LPARAM;
        let result = unsafe { menu_msg_filter_proc(MSGF_MENU as i32, 0, msg) };
        assert_eq!(result, used);
    }
    drop(hook);
    assert_eq!(take_next_top_menu(), Some(TopMenu::Search));
}

#[test]
fn bl068_high_contrast_follows_windows_and_gives_the_theme_back() {
    let white = chrome::rgb(255, 255, 255);
    let yellow = chrome::rgb(255, 255, 0);
    let black_theme = Palette::high_contrast(|index| match index {
        COLOR_WINDOW => 0,
        COLOR_WINDOWTEXT => white,
        _ => yellow,
    });
    let white_theme = Palette::high_contrast(|index| match index {
        COLOR_WINDOW => white,
        COLOR_WINDOWTEXT => 0,
        _ => yellow,
    });
    let (mut app, win, edit) = app_with("fn main() {}", Language::Rust);
    let ink = |edit| editor::ink(edit, 0, editor::length(edit));
    let paper = |app: &mut App| {
        let dc = unsafe { GetDC(app.windows[win].hwnd) };
        app.window_message(win, WM_CTLCOLORSTATIC, dc as usize, 0);
        let colors = unsafe { (GetBkColor(dc), GetTextColor(dc)) };
        unsafe { ReleaseDC(app.windows[win].hwnd, dc) };
        colors
    };
    for (mode, id) in [
        (ThemeMode::Light, WM_SETTINGCHANGE),
        (ThemeMode::Dark, WM_SYSCOLORCHANGE),
        (ThemeMode::Dark, WM_THEMECHANGED),
    ] {
        app.set_theme_mode(mode);
        let dark = mode == ThemeMode::Dark;
        let own = Palette::for_theme(dark);
        assert_eq!(paper(&mut app), (own.paper, own.ink));
        highlight_tab_now(&mut app.windows[win].tabs[0], true, dark);
        assert_eq!(ink(edit), None, "syntax colours");

        app.test_hooks.contrast = Some(black_theme);
        app.window_message(win, id, 0, 0);
        assert_eq!(paper(&mut app), (0, white));
        assert_eq!(ink(edit), Some(white), "no syntax colours");
        assert!(app.windows[win].dark);

        // New tabs, theme changes and another contrast theme follow too.
        assert!(app.new_tab(win, None));
        let added = app.windows[win].active_edit();
        editor::replace(added, "new");
        assert_eq!(ink(added), Some(white));
        app.set_theme_mode(ThemeMode::Light);
        app.set_theme_mode(mode);
        assert_eq!(paper(&mut app), (0, white));
        app.test_hooks.contrast = Some(white_theme);
        app.window_message(win, id, 0, 0);
        assert_eq!(paper(&mut app), (white, 0));
        assert_eq!((ink(edit), ink(added)), (Some(0), Some(0)));

        app.test_hooks.contrast = None;
        app.window_message(win, id, 0, 0);
        assert_eq!(app.settings.theme, mode);
        assert_eq!(app.windows[win].dark, dark);
        assert_eq!(paper(&mut app), (own.paper, own.ink));
        assert_eq!(ink(edit), None, "syntax colours are back");
        assert_eq!(ink(added), Some(own.ink));
        app.windows[win].activate(0);
    }
}

#[test]
fn bl065_settings_changed_in_any_window_are_kept() {
    let mut app = TestApp::new();
    let first = app.new_window(true, None).unwrap();
    let second = app.new_window(true, None).unwrap();
    let before = app.settings.clone();
    for action in [
        Action::Wrap,
        Action::ZoomIn,
        Action::ToggleLineNumbers,
        Action::ToggleSyntax,
        Action::ToggleAlwaysOnTop,
        Action::ToggleMarkdownPreview,
    ] {
        app.action(second, action);
    }
    // Saving for another reason, or changing one thing elsewhere, keeps the rest.
    app.action(first, Action::ToggleSyntax);
    app.action(first, Action::ToggleSyntax);
    app.save_settings();
    let expected = Settings {
        wrap: !before.wrap,
        zoom: before.zoom + 10,
        line_numbers: !before.line_numbers,
        syntax_highlight: before.syntax_highlight,
        always_on_top: !before.always_on_top,
        markdown_preview: !before.markdown_preview,
        window_x: app.settings.window_x,
        window_y: app.settings.window_y,
        window_width: app.settings.window_width,
        window_height: app.settings.window_height,
        ..before
    };
    let kept = app.settings.clone();
    app.destroy_window(second);
    let after_close = app.settings.clone();
    assert_eq!(kept, expected);
    assert_eq!(after_close, expected);
}

#[test]
fn bl065_the_latest_zoom_is_the_one_saved() {
    let mut app = TestApp::new();
    let first = app.new_window(true, None).unwrap();
    let second = app.new_window(true, None).unwrap();
    let before = app.settings.zoom;
    // What Ctrl+wheel does.
    let edit = app.windows[second].selected().unwrap().edit;
    editor::set_view(edit, app.windows[second].wrap, before + 50);
    let hwnd = app.windows[second].hwnd;
    app.window_message(second, WM_PAINT, 0, 0);
    unsafe { ValidateRect(hwnd, null()) };
    app.action(first, Action::ZoomIn);
    let saved = app.settings.zoom;
    assert_eq!(saved, before + 10);
}

#[test]
fn bl065_distraction_free_mode_does_not_change_the_line_number_setting() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    app.action(win, Action::ToggleDistractionFree);
    app.save_settings();
    let saved = app.settings.line_numbers;
    // An explicit choice made in the mode is a setting, and outlives it.
    app.action(win, Action::ToggleLineNumbers);
    app.action(win, Action::ToggleLineNumbers);
    let chosen = app.settings.line_numbers;
    app.action(win, Action::ToggleDistractionFree);
    let shown = app.windows[win].line_numbers;
    assert!(saved);
    assert!(!chosen);
    assert!(!shown);
}

#[test]
fn bl065_distraction_free_mode_shows_the_conflict_banner() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    app.windows[win].tabs[0].disk_conflict = true;
    app.action(win, Action::ToggleDistractionFree);
    let window = &mut app.windows[win];
    let hwnd = window.hwnd;
    window.layout();
    unsafe { InvalidateRect(hwnd, null(), 0) };
    window.paint(None, false);
    let pixel = unsafe {
        let dc = GetDC(hwnd);
        let pixel = windows_sys::Win32::Graphics::Gdi::GetPixel(dc, 3, 3);
        ReleaseDC(hwnd, dc);
        pixel
    };
    let banner = Palette::for_theme(window.dark).banner_bg;
    let y = window.chrome.banner_height() / 2;
    let width = client(hwnd).right;
    let mut hits = Vec::new();
    for x in 0..width {
        let hit = app.hit_window(win, x, y);
        if hits.last() != Some(&hit) {
            hits.push(hit);
        }
    }
    hits.retain(|hit| *hit != Hit::None);
    assert_eq!(
        hits,
        [
            Hit::ConflictReload,
            Hit::ConflictSaveCopy,
            Hit::ConflictKeep
        ]
    );
    assert_eq!(pixel, banner);
}

#[test]
fn bl076_menus_and_keys_match_the_command_table() {
    fn collect(menu: HMENU, ids: &mut HashSet<u32>) {
        for pos in 0..unsafe { GetMenuItemCount(menu) } {
            let submenu = unsafe { GetSubMenu(menu, pos) };
            if submenu.is_null() {
                ids.insert(unsafe { GetMenuItemID(menu, pos) });
            } else {
                collect(submenu, ids);
            }
        }
    }
    let mut shown = HashSet::new();
    let mut see = |app: &App, win: usize| {
        let tops = [
            TopMenu::File,
            TopMenu::Edit,
            TopMenu::Search,
            TopMenu::Format,
            TopMenu::View,
            TopMenu::Tabs,
            TopMenu::Help,
        ];
        let contexts = [
            MenuKind::TabContext,
            MenuKind::EditorContext,
            MenuKind::PreviewContext,
        ];
        for kind in tops.map(MenuKind::Top).into_iter().chain(contexts) {
            collect(app.build_menu(win, kind).unwrap().0, &mut shown);
        }
    };

    let (mut app, win, edit) = app_with("# one\n\ntwo", Language::Markdown);
    app.windows[win].tabs[0].disk_conflict = true;
    app.available_update = Some(UpdateInfo {
        version: "9.9.9".into(),
        notes: String::new(),
        changelog: String::new(),
        compare_url: String::new(),
        url: String::new(),
        sha256: String::new(),
        channel: UpdateChannel::Stable,
    });
    see(&app, win);
    app.windows[win].tabs[0].disk_conflict = false;
    app.windows[win].tabs[0].external_changed = true;
    assert!(app.new_tab(win, None));
    app.windows[win].activate(0);
    app.action(win, Action::CompareWithTab);
    see(&app, win);
    app.action(win, Action::CloseSplit);
    app.windows[win].tabs[0].external_changed = false;
    let dir = tempfile::tempdir().unwrap();
    let big = dir.path().join("big.txt");
    fs::write(&big, "line\n".repeat(2_000_000)).unwrap();
    assert!(app.new_tab(win, Some((big.clone(), load(&big).unwrap()))));
    let paged = app.windows[win].active;
    see(&app, win);

    app.windows[win].activate(0);
    app.windows[win].markdown_preview = true;
    app.windows[win].update_preview(true);
    let mut bad = Vec::new();
    for command in COMMANDS {
        if shown.contains(&(command.action as u32)) == command.menu.is_empty() {
            bad.push(format!("{:?} in the menus", command.action));
        }
        if command.scope == Scope::Native {
            continue;
        }
        for key in command.keys() {
            let tab = if command.scope == Scope::Paged {
                paged
            } else {
                0
            };
            let window = &mut app.windows[win];
            window.activate(tab);
            window.chord_pending = key.chord;
            let hwnd = match command.scope {
                Scope::Preview => window.preview,
                _ => window.active_edit(),
            };
            let end = if command.scope == Scope::SelectedLines {
                6
            } else {
                0
            };
            editor::select(edit, 0, end, false);
            let mut modifiers = Vec::new();
            for (held, modifier) in [
                (key.ctrl, VK_CONTROL),
                (key.shift, VK_SHIFT),
                (key.alt, VK_MENU),
            ] {
                if held {
                    modifiers.push(modifier);
                }
            }
            app.test_hooks.actions = Some(Vec::new());
            let used = press(&mut app, hwnd, &modifiers, key.vk);
            let ran = app.test_hooks.actions.take().unwrap();
            if !used || ran != [command.action] {
                bad.push(format!("{:?} ran {ran:?}", command.action));
            }
        }
    }

    // The search box edits its own text with these.
    app.windows[win].activate(0);
    app.windows[win].show_panel(Panel::Find);
    let query = app.windows[win].controls.query;
    let ctrl = &[VK_CONTROL][..];
    let shift = &[VK_SHIFT][..];
    for (modifiers, key) in [
        (ctrl, VK_C),
        (ctrl, VK_V),
        (ctrl, VK_X),
        (ctrl, VK_Z),
        (ctrl, VK_Y),
        (ctrl, VK_A),
        (ctrl, VK_D),
        (ctrl, VK_L),
        (ctrl, VK_INSERT),
        (shift, VK_INSERT),
        (&[], VK_DELETE),
        (&[], VK_TAB),
        (shift, VK_TAB),
    ] {
        app.test_hooks.actions = Some(Vec::new());
        press(&mut app, query, modifiers, key);
        let ran = app.test_hooks.actions.take().unwrap();
        if !ran.is_empty() {
            bad.push(format!("{modifiers:?} {key} in the search box ran {ran:?}"));
        }
    }
    drop(app);
    assert!(bad.is_empty(), "{bad:?}");
}

#[test]
fn bl093_notices_show_in_distraction_free_mode_once() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    app.windows[win].notice = "Before".into();
    app.windows[win].toast_notice();
    assert_eq!(app.windows[win].toast.text, None);
    app.action(win, Action::ToggleDistractionFree);
    app.windows[win].notice = "Saved".into();
    app.windows[win].toast_notice();
    assert_eq!(app.windows[win].toast.text.as_deref(), Some("Saved"));
    app.windows[win].hide_toast();
    app.windows[win].toast_notice();
    assert_eq!(app.windows[win].toast.text, None);
}

#[test]
fn bl094_wrap_for_one_long_line_is_not_saved() {
    let mut app = TestApp::new();
    app.settings.wrap = false;
    let win = app.new_window(true, None).unwrap();
    assert!(!app.windows[win].wrap);
    app.windows[win].wrap_for(true);
    app.take_view_prefs(win);
    assert!(app.windows[win].wrap && !app.settings.wrap);
    // The user's own choice is.
    app.action(win, Action::Wrap);
    app.action(win, Action::Wrap);
    app.take_view_prefs(win);
    assert!(app.windows[win].wrap && app.settings.wrap);
}

#[test]
fn bl092_the_painted_parts_are_described_and_can_be_pressed() {
    let (mut app, win, edit) = app_with("text", Language::Plain);
    editor::replace(edit, "x");
    app.new_tab(win, None);
    let tree = app.describe(win);
    let key = |tree: &accessibility::Tree, name: &str| {
        let found = tree.elements.iter().find(|part| part.name == name);
        found.unwrap_or_else(|| panic!("no {name}")).key
    };
    for name in ["File", "Help", "New tab", "Open tabs", "Close Untitled"] {
        key(&tree, name);
    }
    let tabs: Vec<_> = tree
        .elements
        .iter()
        .filter(|part| part.role == accessibility::Role::Tab)
        .map(|part| (part.name.as_str(), part.selected))
        .collect();
    assert_eq!(tabs, [("Untitled, unsaved", false), ("Untitled", true)]);
    let mut keys: Vec<u64> = tree.elements.iter().map(|part| part.key).collect();
    keys.sort_unstable();
    keys.dedup();
    assert_eq!(keys.len(), tree.elements.len());

    app.press_element(win, key(&tree, "Untitled, unsaved"));
    assert_eq!(app.windows[win].active, 0);
    app.press_element(win, key(&tree, "New tab"));
    assert_eq!(app.windows[win].tabs.len(), 3);

    app.windows[win].tabs[2].external_changed = true;
    app.windows[win].banner.focus = Some(Hit::ExternalReload);
    let tree = app.describe(win);
    assert_eq!(tree.news[0], "Untitled changed on disk");
    assert_eq!(tree.focus, Some(key(&tree, "Reload")));
    app.press_element(win, key(&tree, "Keep current"));
    assert!(!app.windows[win].tabs[2].external_changed);
}

#[test]
fn bl140_update_ui_survives_channel_switch_and_check_while_installing_or_pending_relaunch() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let info = UpdateInfo {
        version: "9.9.9".into(),
        notes: String::new(),
        changelog: String::new(),
        compare_url: String::new(),
        url: "https://github.com/example/lightpad/releases/download/v9.9.9/lightpad.exe".into(),
        sha256: "0".repeat(64),
        channel: UpdateChannel::Stable,
    };

    // 1. Mid-install: in-flight check Ok(None) and channel switch must not clear available_update.
    app.available_update = Some(info.clone());
    app.installing_update = true;
    app.checking_update = true;
    let check_id = app.update_check_id;
    let win_id = app.windows[win].id;
    let channel = app.update_channel;
    app.finish_update_checked(check_id, Some(win_id), false, channel, Ok(None));
    assert_eq!(
        app.available_update.as_ref().map(|u| u.version.as_str()),
        Some("9.9.9")
    );
    assert!(!app.checking_update);

    app.set_update_channel(win, Action::ChannelPreview);
    assert_eq!(app.update_channel, UpdateChannel::Preview);
    assert_eq!(
        app.available_update.as_ref().map(|u| u.version.as_str()),
        Some("9.9.9")
    );

    // 2. Pending relaunch: channel switch and check Ok(None) keep update control visible,
    // even if available_update were absent.
    app.installing_update = false;
    app.pending_relaunch_exe = Some(PathBuf::from(r"C:\Temp\lightpad.exe"));
    app.set_update_channel(win, Action::ChannelStable);
    assert_eq!(
        app.available_update.as_ref().map(|u| u.version.as_str()),
        Some("9.9.9")
    );
    app.available_update = None;
    assert_eq!(app.update_label().as_deref(), Some("↑ Restart"));
    let tree = app.describe(win);
    assert!(
        tree.elements
            .iter()
            .any(|el| el.name == "Restart to finish update"),
        "expected pending-relaunch update element in accessibility tree"
    );
}
