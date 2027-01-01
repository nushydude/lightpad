use super::*;

#[test]
fn native_editing_survives_detach_reattach_and_save() {
    let mut app = TestApp::new();
    let main = app.new_window(true, None).unwrap();
    let output = tempfile::tempdir().unwrap();
    let path = output.path().join("sample.json");
    fs::write(&path, "{\"emoji\":\"😀\",\r\n\"track\":42}\r\n").unwrap();
    assert!(app.new_tab(main, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[main].selected().unwrap().edit;
    assert_eq!(editor::text(edit), "{\"emoji\":\"😀\",\n\"track\":42}\n");

    // Verify titlebar includes app version.
    assert!(ui_text(app.windows[main].hwnd).contains(&format!("v{}", update::CURRENT_VERSION)));

    // Syntax highlighting does not mark the document dirty or pollute Undo/Redo.
    assert!(!editor::dirty(edit));
    highlight_tab_now(app.windows[main].selected_mut().unwrap(), true, false);
    assert!(!editor::dirty(edit));

    let found = editor::find(edit, "42", 0, -1, true, true).unwrap();
    editor::select(edit, found.start, found.end, true);
    assert_eq!(editor::selected_text(edit), "42");

    // Selecting text and opening Replace (Ctrl+H) copies the selection into the Find box.
    app.windows[main].show_panel(Panel::Replace);
    assert_eq!(ui_text(app.windows[main].controls.query), "42");
    app.windows[main].show_panel(Panel::Hidden);

    editor::select(edit, found.start, found.end, true);
    editor::replace(edit, "43");
    assert!(editor::dirty(edit));
    highlight_tab_now(app.windows[main].selected_mut().unwrap(), true, false);
    assert!(editor::dirty(edit));
    let changed = editor::text(edit);
    let selection = editor::selection(edit);

    app.detach(main, 1, None);
    assert_eq!(app.windows.len(), 2);
    assert_eq!(app.windows[1].selected().unwrap().edit, edit);
    assert_eq!(editor::selection(edit), selection);
    app.move_tab(1, 0, main, Some(1));
    assert_eq!(app.windows.len(), 1);
    assert_eq!(app.windows[main].selected().unwrap().edit, edit);
    assert_eq!(editor::text(edit), changed);
    app.action(main, Action::Undo);
    assert_eq!(editor::text(edit), "{\"emoji\":\"😀\",\n\"track\":42}\n");
    app.action(main, Action::Redo);
    assert_eq!(editor::text(edit), changed);
    assert!(app.save(main, 1));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        changed.replace('\n', "\r\n")
    );

    // Search wrap-around finds matches straddling the caret.
    app.windows[main].show_panel(Panel::Find);
    set_query(&app, main, "emoji");
    editor::select(edit, 4, 4, false); // Inside "emoji"
    app.find(main, true);
    let front = editor::selection(edit);
    assert_eq!(front.end - front.start, 5);

    // Find all populates the results drawer and Clear resets query and results.
    app.find_all(main);
    assert!(app.windows[main].active_results().is_some());
    app.windows[main].clear_search_inputs();
    assert_eq!(ui_text(app.windows[main].controls.query), "");
    assert!(app.windows[main].active_results().is_none());

    // Clear in Replace mode also clears the replacement field.
    app.windows[main].show_panel(Panel::Replace);
    set_query(&app, main, "emoji");
    set_replacement(&app, main, "icon");
    app.windows[main].clear_search_inputs();
    assert_eq!(ui_text(app.windows[main].controls.query), "");
    assert_eq!(ui_text(app.windows[main].controls.replacement), "");

    // Multi-line block selection auto-expands Multi mode and supports block Find all + Replace all.
    assert!(app.new_tab(main, None));
    let block_edit = app.windows[main].selected().unwrap().edit;
    let block_doc = "[\n  {\n    \"a\": 1\n  }\n]\n\n[\n  {\n    \"b\": 2\n  }\n]\n\n[\n  {\n    \"c\": 3\n  }\n]\n";
    editor::load(block_edit, block_doc, false);
    let block_pat = "  }\n]\n\n[\n  {";
    let start_byte = block_doc.find(block_pat).unwrap();
    let start_u16 = search::byte_to_utf16(block_doc, start_byte);
    let end_u16 = search::byte_to_utf16(block_doc, start_byte + block_pat.len());
    editor::select(block_edit, start_u16, end_u16, false);
    app.windows[main].selected_mut().unwrap().search.multiline = false;
    app.windows[main].selected_mut().unwrap().search.use_regex = false;
    app.windows[main].show_panel(Panel::Replace);
    assert!(app.windows[main].multiline_search());
    assert_eq!(app.windows[main].query_text(), block_pat);
    app.find_all(main);
    assert_eq!(
        app.windows[main]
            .active_results()
            .as_ref()
            .unwrap()
            .hits
            .len(),
        2
    );
    set_replacement(&app, main, "  },\n  {");
    app.replace_query(main, true);
    assert_eq!(
        editor::text(block_edit),
        "[\n  {\n    \"a\": 1\n  },\n  {\n    \"b\": 2\n  },\n  {\n    \"c\": 3\n  }\n]\n"
    );

    // Regex search & replace with capture groups and invalid-regex handling.
    app.windows[main].selected_mut().unwrap().search.use_regex = true;
    set_query(&app, main, "\"([a-z])\": (\\d+)");
    set_replacement(&app, main, "\"${1}_id\": ${2}0");
    app.find_all(main);
    assert_eq!(
        app.windows[main]
            .active_results()
            .as_ref()
            .unwrap()
            .hits
            .len(),
        3
    );
    app.replace_query(main, true);
    assert!(editor::text(block_edit).contains("\"a_id\": 10"));
    assert!(editor::text(block_edit).contains("\"b_id\": 20"));
    assert!(editor::text(block_edit).contains("\"c_id\": 30"));

    set_query(&app, main, "(unclosed");
    app.find(main, true);
    assert!(app.windows[main].notice.starts_with("Invalid regex:"));
    app.windows[main].selected_mut().unwrap().search.use_regex = false;
    app.windows[main].selected_mut().unwrap().search.multiline = false;
    app.windows[main].clear_active_results();
    let main_id = app.windows[main].id;
    let block_tab_id = app.windows[main].selected().unwrap().id;
    app.remove_tab_by_id(main_id, block_tab_id);

    // Go to line works accurately even when word wrap is enabled.
    app.action(main, Action::Wrap);
    app.windows[main].show_panel(Panel::GoTo);
    set_query(&app, main, "2");
    app.go_to(main);
    assert_eq!(editor::caret(edit, true), (2, 1));

    // Untitled notes stay Plain Text without automatic content-based language switching.
    assert!(app.new_tab(main, None));
    let untitled_edit = app.windows[main].selected().unwrap().edit;
    editor::load(untitled_edit, "{ \"hello\": \"world\" }", false);
    app.on_editor_changed(main, untitled_edit);
    app.run_validation_for_active(main);
    assert_eq!(
        app.windows[main].selected().unwrap().language,
        Language::Plain
    );
    let active = app.windows[main].active;
    app.queue_close_tab(main, active);

    // A reload started before Save As cannot replace the newly saved document,
    // even if the buffer has no unsaved edits when the worker finishes.
    let origin = app.windows[main].id;
    let staged = app.windows[main].selected().unwrap();
    let (id, token, edit_seq) = (staged.id, staged.reload_token, staged.edit_seq);
    let req_id = app.id();
    app.windows[main].active_requests.insert(
        req_id,
        ActiveRequest {
            kind: RequestKind::Reload { tab_id: id },
            cancelled: Arc::new(AtomicBool::new(false)),
        },
    );
    let old_contents = load(&path).unwrap();
    let new_path = output.path().join("renamed.json");
    fs::rename(&path, &new_path).unwrap();
    let staged = app.windows[main].selected_mut().unwrap();
    staged.path = Some(new_path.clone());
    staged.reload_token += 1;
    app.send
        .send(Job::Opened {
            window: origin,
            request_id: req_id,
            path,
            data: Ok(old_contents),
            replace: Some(ReloadSpec::new(id, token, edit_seq)),
        })
        .unwrap();
    app.finish_jobs();
    assert_eq!(
        app.windows[main].selected().unwrap().path.as_ref(),
        Some(&new_path)
    );

    let big = output.path().join("large.txt");
    fs::write(&big, vec![b'x'; document::LARGE_FILE_BYTES as usize + 1]).unwrap();
    assert!(app.new_tab(main, Some((big.clone(), load(&big).unwrap()))));
    // Per-tab RAM reports active buffer size (~768 KiB for 256 KiB page), not the full >8 MiB file.
    let large_mem = app.windows[main].selected().unwrap().memory_bytes();
    assert!((PAGE_BYTES..document::LARGE_FILE_BYTES).contains(&large_mem));
    // Empty initial tab uses 0 B of document buffers; process memory query succeeds.
    assert_eq!(app.windows[main].tabs[0].memory_bytes(), 0);
    assert!(process_memory_bytes().is_some_and(|bytes| bytes > 0));
    app.action(main, Action::NextPage);
    {
        let tab = app.windows[main].selected_mut().unwrap();
        show_page(tab, 200, PageMove::Jump, Indent::Spaces2, true, false).unwrap();
    }
    app.action(main, Action::PrevPage);
    assert!(matches!(
        app.windows[main].selected().unwrap().mode,
        Mode::View { start: 0, .. }
    ));

    // Theme switching, line numbers gutter, line editing actions, cross-tab search, and reopen closed tab.
    app.windows[main].activate(1);
    app.action(main, Action::ThemeDark);
    assert!(app.windows[main].dark);
    app.action(main, Action::ThemeLight);
    assert!(!app.windows[main].dark);
    assert!(app.windows[main].gutter_width > 0);
    app.action(main, Action::ToggleLineNumbers);
    assert_eq!(app.windows[main].gutter_width, 0);
    app.action(main, Action::ToggleLineNumbers);
    assert!(app.windows[main].gutter_width > 0);

    assert!(app.new_tab(main, None));
    let ops_edit = app.windows[main].selected().unwrap().edit;
    editor::load(ops_edit, "beta\nalpha", false);
    editor::select(ops_edit, 0, 0, false);
    app.action(main, Action::DuplicateLine);
    assert_eq!(editor::text(ops_edit), "beta\nbeta\nalpha");
    app.action(main, Action::DeduplicateLines);
    assert_eq!(editor::text(ops_edit), "beta\nalpha");
    app.action(main, Action::SortLinesAsc);
    assert_eq!(editor::text(ops_edit), "alpha\nbeta");

    // Cross-tab Find all finds hits across multiple open tabs.
    set_query(&app, main, "alpha");
    app.find_all_tabs(main);
    assert_eq!(
        app.windows[main]
            .active_results()
            .as_ref()
            .unwrap()
            .hits
            .len(),
        1
    );
    app.windows[main].clear_active_results();

    // Closing a scratchpad tab and reopening via Ctrl+Shift+T restores its contents.
    let closed_id = app.windows[main].selected().unwrap().id;
    let main_id = app.windows[main].id;
    app.remove_tab_by_id(main_id, closed_id);
    app.action(main, Action::ReopenClosedTab);
    assert_eq!(
        editor::text(app.windows[main].selected().unwrap().edit),
        "alpha\nbeta"
    );
    let restored_id = app.windows[main].selected().unwrap().id;
    app.remove_tab_by_id(main_id, restored_id);

    app.destroy_window(main);
    if !app.notify_hwnd.is_null() {
        unsafe { DestroyWindow(app.notify_hwnd) };
    }
}

#[test]
fn ctrl_d_action_adds_cursors_and_does_not_duplicate() {
    let mut app = TestApp::new();
    let main = app.new_window(true, None).unwrap();
    let edit = app.windows[main].selected().unwrap().edit;
    editor::load(edit, "item one\nitem two\nitem three", false);
    editor::select(edit, 1, 1, false);

    app.action(main, Action::AddNextOccurrence);
    assert_eq!(editor::selected_text(edit), "item");
    assert_eq!(editor::cursor_count(edit), 1);

    app.action(main, Action::AddNextOccurrence);
    assert_eq!(editor::cursor_count(edit), 2);
    assert_eq!(editor::text(edit), "item one\nitem two\nitem three");

    app.action(main, Action::SkipOccurrence);
    assert_eq!(editor::cursor_count(edit), 2);
    assert_eq!(
        editor::selection(edit),
        editor::Selection { start: 18, end: 22 }
    );

    app.action(main, Action::RemoveLastCursor);
    assert_eq!(editor::cursor_count(edit), 1);

    app.action(main, Action::SelectAllOccurrences);
    assert_eq!(editor::cursor_count(edit), 3);

    // DuplicateLine remains available separately.
    editor::clear_cursors(edit);
    editor::select(edit, 0, 0, false);
    app.action(main, Action::DuplicateLine);
    assert_eq!(
        editor::text(edit),
        "item one\nitem one\nitem two\nitem three"
    );

    app.destroy_window(main);
    if !app.notify_hwnd.is_null() {
        unsafe { DestroyWindow(app.notify_hwnd) };
    }
}

#[test]
fn feature_encoding_eol_word_count_and_insert_datetime() {
    let dir = tempfile::tempdir().unwrap();
    let enc_path = dir.path().join("cp1252.txt");
    // Windows-1252 0x80 = '€' (invalid UTF-8 if read as UTF-8, valid as Windows-1252)
    fs::write(&enc_path, [b'p', b'r', b'i', b'c', b'e', b':', b' ', 0x80]).unwrap();

    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();

    // Save with Encoding lossy warning + EOL conversion.
    let edit0 = app.windows[win].tabs[0].edit;
    editor::load(edit0, "hello € 😀\nworld", false);
    app.on_editor_changed(win, edit0);
    // Cancel lossy switch -> encoding stays UTF-8.
    app.test_hooks.lossy_encoding_confirms.push_back(false);
    app.save_with_encoding(win, Encoding::Latin1);
    app.drain_deferred_for_test();
    assert_eq!(app.windows[win].tabs[0].format.encoding(), Encoding::Utf8);

    // Confirm lossy switch -> encoding changes to Latin1.
    app.test_hooks.lossy_encoding_confirms.push_back(true);
    app.save_with_encoding(win, Encoding::Latin1);
    app.drain_deferred_for_test();
    assert_eq!(app.windows[win].tabs[0].format.encoding(), Encoding::Latin1);

    // Switch back to UTF-8 and change EOL to CRLF, then save and verify bytes on disk.
    app.save_with_encoding(win, Encoding::Utf8);
    app.set_tab_eol(win, Eol::CrLf);
    let save_target = dir.path().join("saved_eol.txt");
    assert!(app.save_to_path(win, 0, save_target.clone()));
    assert_eq!(
        fs::read(&save_target).unwrap(),
        "hello € 😀\r\nworld".as_bytes()
    );

    // Reopen with Encoding: load UTF-8/fallback or open saved cp1252, dirty confirm, reload.
    let utf8_path = dir.path().join("utf8_reopen.txt");
    fs::write(&utf8_path, "café").unwrap();
    assert!(app.new_tab(win, Some((utf8_path.clone(), load(&utf8_path).unwrap()))));
    // Overwrite with Windows-1252 bytes, dirty the tab, cancel then confirm Reopen with Encoding.
    fs::write(&utf8_path, [b'v', b' ', 0x80]).unwrap();
    let enc_edit = app.windows[win].selected().unwrap().edit;
    editor::replace(enc_edit, "dirty ");
    app.on_editor_changed(win, enc_edit);
    app.test_hooks.reopen_encoding_confirms.push_back(false);
    app.reopen_with_encoding(win, Encoding::Windows1252);
    app.drain_deferred_for_test();
    assert!(app.windows[win].selected().unwrap().dirty());

    app.test_hooks.reopen_encoding_confirms.push_back(true);
    app.reopen_with_encoding(win, Encoding::Windows1252);
    app.drain_deferred_for_test();
    for _ in 0..50 {
        app.finish_jobs();
        if app.windows[win].selected().unwrap().format.encoding() == Encoding::Windows1252 {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        app.windows[win].selected().unwrap().format.encoding(),
        Encoding::Windows1252
    );
    assert_eq!(editor::text(enc_edit), "v €");

    // Word Count: selection vs whole document vs paged Mode::View.
    editor::load(enc_edit, "one two three\nfour", false);
    editor::select(enc_edit, 4, 13, false); // "two three"
    app.action(win, Action::WordCount);
    app.drain_deferred_for_test();
    let (_, sel_wc) = app.test_hooks.infos.pop().unwrap();
    assert!(sel_wc.contains("Selection"));
    assert!(sel_wc.contains("Words: 2"));

    editor::select(enc_edit, 0, 0, false);
    app.action(win, Action::WordCount);
    app.drain_deferred_for_test();
    let (_, doc_wc) = app.test_hooks.infos.pop().unwrap();
    assert!(doc_wc.contains("Document:"));
    assert!(doc_wc.contains("Words: 4"));

    // Paged Word Count clearly distinguishes current page from whole-file size.
    let big_wc_path = dir.path().join("paged_wc.txt");
    fs::write(
        &big_wc_path,
        vec![b'w'; document::LARGE_FILE_BYTES as usize + 100],
    )
    .unwrap();
    assert!(app.new_tab(
        win,
        Some((big_wc_path, load(&dir.path().join("paged_wc.txt")).unwrap()))
    ));
    app.action(win, Action::WordCount);
    app.drain_deferred_for_test();
    let (_, paged_wc) = app.test_hooks.infos.pop().unwrap();
    assert!(paged_wc.contains("Current page"));
    assert!(paged_wc.contains("Whole-file size:"));

    // Insert Date/Time: inserts formatted local timestamp as one undoable edit, and F5 stays Reload.
    app.windows[win].activate(0);
    let dt_edit = app.windows[win].tabs[0].edit;
    editor::load(dt_edit, "prefix ", false);
    editor::select(dt_edit, 7, 7, false);
    app.on_editor_changed(win, dt_edit);
    app.action(win, Action::InsertDateTime);
    let after_dt = editor::text(dt_edit);
    assert!(after_dt.starts_with("prefix "));
    assert_eq!(after_dt.len(), "prefix YYYY-MM-DD HH:MM".len());
    // Verify F5 remains mapped to Reload (alerts when dirty on a saved file).
    let f5_msg = MSG {
        hwnd: dt_edit,
        message: WM_KEYDOWN,
        wParam: VK_F5 as usize,
        lParam: 0,
        time: 0,
        pt: POINT { x: 0, y: 0 },
    };
    assert!(app.shortcut(&f5_msg));
    app.drain_deferred_for_test();
    assert!(
        app.test_hooks
            .alerts
            .iter()
            .any(|a| a.contains("Save your changes before reloading"))
    );
    app.action(win, Action::Undo);
    assert_eq!(editor::text(dt_edit), "prefix ");
}

#[test]
fn phase1_line_ops_goto_line_col_and_find_from_selection() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].tabs[0].edit;
    editor::load(edit, "item10\n\n  \nitem2\nitem1\nfoo bar foo", false);

    // BL-013: Select and expand line
    editor::select(edit, 2, 2, false);
    app.action(win, Action::SelectLine);
    assert_eq!(editor::selected_text(edit), "item10\n");
    app.action(win, Action::SelectLine);
    assert_eq!(editor::selected_text(edit), "item10\n\n");

    // BL-017: Remove empty lines preserves whitespace-only line "  "
    editor::select(edit, 0, 0, false);
    app.action(win, Action::RemoveEmptyLines);
    assert_eq!(editor::text(edit), "item10\n  \nitem2\nitem1\nfoo bar foo");

    // BL-018: Natural sort places item1 < item2 < item10
    editor::load(edit, "item10\nitem2\nitem1", false);
    app.action(win, Action::SortLinesNaturalAsc);
    assert_eq!(editor::text(edit), "item1\nitem2\nitem10");

    // BL-019: Reverse line order
    app.action(win, Action::ReverseLines);
    assert_eq!(editor::text(edit), "item10\nitem2\nitem1");

    // BL-011: Delete current line (last line without trailing newline)
    let len = editor::length(edit);
    editor::select(edit, len, len, false);
    app.action(win, Action::DeleteLine);
    assert_eq!(editor::text(edit), "item10\nitem2");

    // BL-012: Insert line below and above without splitting text
    editor::select(edit, 2, 2, false);
    app.action(win, Action::InsertLineBelow);
    assert_eq!(editor::text(edit), "item10\n\nitem2");
    assert_eq!(editor::selection(edit).start, 7);
    app.action(win, Action::InsertLineAbove);
    assert_eq!(editor::text(edit), "item10\n\n\nitem2");

    // BL-016: Go to line:column
    editor::load(edit, "alpha\nbeta gamma\nomega", false);
    assert_eq!(parse_line_column("2:6"), Some((2, Some(6))));
    assert_eq!(parse_line_column("2"), Some((2, None)));
    set_query(&app, win, "2:6");
    app.go_to(win);
    assert_eq!(editor::selection(edit).start, 11); // "alpha\n" (6) + 5 = 11 ("gamma")

    // BL-015: Find next occurrence from selection without opening Find panel
    editor::load(edit, "foo bar foo baz foo", false);
    app.windows[win].show_panel(Panel::Hidden);
    editor::select(edit, 0, 3, false); // "foo"
    app.action(win, Action::FindNextFromSelection);
    assert_eq!(app.windows[win].panel(), Panel::Hidden);
    let sel = editor::selection(edit);
    assert_eq!((sel.start, sel.end), (8, 11));

    // BL-014: Per-tab whole-word toggle filters Replace All
    editor::load(edit, "cat scatter cat!", false);
    app.windows[win].show_panel(Panel::Replace);
    set_query(&app, win, "cat");
    set_replacement(&app, win, "dog");
    app.action(win, Action::ToggleWholeWord);
    assert!(app.windows[win].whole_word());
    app.replace_query(win, true);
    assert_eq!(editor::text(edit), "dog scatter dog!");

    // BL-020: InputHistory recalls queries and replacements separately and bounds length
    let mut hist = InputHistory::default();
    for i in 0..(MAX_SEARCH_HISTORY + 5) {
        hist.push(&format!("q{i}"));
    }
    assert_eq!(hist.entries.len(), MAX_SEARCH_HISTORY);
    assert_eq!(hist.step("draft", true).as_deref(), Some("q36"));
    assert_eq!(hist.step("q36", true).as_deref(), Some("q35"));
    assert_eq!(hist.step("q35", false).as_deref(), Some("q36"));
    assert_eq!(hist.step("q36", false).as_deref(), Some("draft"));
    assert_eq!(hist.step("draft", false), None);

    // Verify find_history and replace_history recorded the Replace All above separately
    assert_eq!(app.find_history.step("", true).as_deref(), Some("cat"));
    assert_eq!(app.replace_history.step("", true).as_deref(), Some("dog"));
}

#[test]
fn phase4a_nav_history_outline_and_pinned_tabs() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();

    // BL-034: Document outline for Markdown & JSON
    let edit0 = app.windows[win].tabs[0].edit;
    app.windows[win].tabs[0].language = Language::Markdown;
    editor::load(edit0, "# Intro\nBody\n## Details\nMore text", false);
    let (_, md_items, md_offsets) = app.outline_picker_entries(win);
    assert_eq!(md_items.len(), 2);
    assert_eq!(md_items[1].title, "## Details");
    app.test_hooks.picker_choices.push_back(Some(1));
    app.action(win, Action::DocumentOutline);
    app.drain_deferred_for_test();
    assert_eq!(editor::selection(edit0).start, md_offsets[1]);

    // BL-033: Navigate back / forward across tabs, skip closed tabs, and go to last edit
    assert!(app.new_tab(win, None));
    let edit1 = app.windows[win].tabs[1].edit;
    editor::load(edit1, "hello\nworld", false);
    editor::select(edit1, 6, 6, false);
    app.action(win, Action::ReverseLines); // records last_edit on tab 1
    app.record_nav_jump(win);
    app.windows[win].activate(0);
    app.action(win, Action::NavigateBack);
    assert_eq!(app.windows[win].active, 1);
    app.action(win, Action::NavigateForward);
    assert_eq!(app.windows[win].active, 0);
    app.action(win, Action::GoToLastEdit);
    assert_eq!(app.windows[win].active, 1);

    // BL-035: Pin tabs stay grouped left and are protected from bulk close commands
    assert!(app.new_tab(win, None)); // tab 2
    app.windows[win].activate(2);
    app.action(win, Action::TogglePinTab);
    assert_eq!(app.windows[win].active, 0); // moved to left pinned group
    assert!(app.windows[win].tabs[0].pinned);
    // Activate unpinned tab 1 and run CloseOtherTabs -> pinned tab 0 survives, clean tab 2 closes!
    message(app.windows[win].tabs[2].edit, EM_SETMODIFY, 0, 0);
    app.windows[win].activate(1);
    app.close_other_tabs(win);
    assert_eq!(app.windows[win].tabs.len(), 2);
    assert!(app.windows[win].tabs[0].pinned);
}

#[test]
fn bl069_every_edit_path_updates_the_same_state() {
    let before = "{\"b\": 1,\n\"a\": 2}";
    type Edit = fn(&mut App, usize, HWND);
    let paths: [(&str, Edit); 7] = [
        ("typing", |app, win, edit| {
            editor::replace(edit, "x");
            app.on_editor_changed(win, edit);
        }),
        ("line action", |app, win, _| {
            app.action(win, Action::DuplicateLine)
        }),
        ("date", |app, win, _| {
            app.action(win, Action::InsertDateTime)
        }),
        ("replace all", |app, win, _| app.replace_query(win, true)),
        ("replace one", |app, win, edit| {
            editor::select(edit, 1, 4, false);
            app.replace_query(win, false);
        }),
        ("format", |app, win, _| {
            app.action(win, Action::Format);
            wait_until(app, |app| !app.windows[win].tabs[0].formatting);
        }),
        ("format in background", |app, win, _| {
            app.action(win, Action::Format);
            app.new_tab(win, None);
            wait_until(app, |app| !app.windows[win].tabs[0].formatting);
        }),
    ];
    let mut missed = Vec::new();
    for (name, run) in paths {
        let (mut app, win, edit) = app_with(before, Language::Json);
        app.windows[win].show_panel(Panel::Replace);
        set_query(&app, win, "\"b\"");
        set_replacement(&app, win, "\"c\"");
        app.find_all(win);
        let tab = &mut app.windows[win].tabs[0];
        assert!(!tab.search.results.as_ref().unwrap().stale);
        tab.validation = ValidationState::Valid;
        let (id, seqs) = (tab.id, (tab.edit_seq, tab.draft_seq, tab.validation_seq));

        run(&mut app, win, edit);

        let tab = &app.windows[win].tabs[0];
        let last_edit = app.nav_history.last_edit.map(|loc| loc.tab_id);
        let checks = [
            ("text", editor::text(edit) != before),
            ("edit_seq", tab.edit_seq > seqs.0),
            ("draft_seq", tab.draft_seq > seqs.1),
            ("validation_seq", tab.validation_seq > seqs.2),
            (
                "validation",
                matches!(tab.validation, ValidationState::Idle),
            ),
            ("results", tab.search.results.as_ref().unwrap().stale),
            ("last edit", last_edit == Some(id)),
            ("label", tab.label != "Untitled"),
        ];
        missed.extend(checks.iter().filter(|c| !c.1).map(|c| (name, c.0)));
    }
    assert_eq!(missed, []);
}

#[test]
fn alt_backspace_runs_the_undo_action() {
    let mut app = TestApp::new();
    app.set_theme_mode(ThemeMode::Dark);
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].selected().unwrap().edit;
    editor::replace(edit, "keep");
    editor::select(edit, 1, 3, false);
    editor::replace(edit, "");
    app.set_theme_mode(ThemeMode::Light);
    editor::hold_keys(&[VK_MENU]);
    let handled = app.shortcut(&MSG {
        hwnd: edit,
        message: WM_SYSKEYDOWN,
        wParam: VK_BACK as usize,
        lParam: 1 << 29,
        time: 0,
        pt: POINT { x: 0, y: 0 },
    });
    editor::hold_keys(&[]);
    assert!(handled);
    assert_eq!(editor::text(edit), "keep");
    assert_eq!(
        editor::ink(edit, 0, 4),
        Some(highlight::default_color(false))
    );
}

#[test]
fn altgr_types_instead_of_running_ctrl_alt_shortcuts() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].selected().unwrap().edit;
    let press = |app: &mut App, modifiers: &[u16], key: u16| self::press(app, edit, modifiers, key);
    let altgr = [VK_CONTROL, VK_LCONTROL, VK_MENU, VK_RMENU];
    let left = [VK_CONTROL, VK_LCONTROL, VK_MENU, VK_LMENU];

    // AltGr+F types a bracket on this layout; AltGr+Down types nothing.
    editor::TEST_ALTGR_KEY.set(Some(VK_F));
    assert!(!press(&mut app, &altgr, VK_F));
    assert_eq!(app.windows[win].panel(), Panel::Hidden);
    editor::load(edit, "a\nb", false);
    assert!(press(&mut app, &altgr, VK_DOWN));
    assert_eq!(editor::cursor_count(edit), 2);
    assert!(press(&mut app, &left, VK_F));
    assert_eq!(app.windows[win].panel(), Panel::Find);

    // A layout without AltGr characters keeps the shortcut on either Alt key.
    app.windows[win].show_panel(Panel::Hidden);
    editor::TEST_ALTGR_KEY.set(Some(0));
    assert!(press(&mut app, &altgr, VK_F));
    assert_eq!(app.windows[win].panel(), Panel::Find);
    editor::TEST_ALTGR_KEY.set(None);
}

#[test]
fn bl065_go_to_last_edit_returns_to_typing_in_either_pane() {
    let (mut app, win, edit) = app_with("0123456789\nabcdef", Language::Plain);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    let mut got = Vec::new();
    app.with_tls(|| {
        let app = |f: &dyn Fn(&mut App)| with_app(|app| f(app)).unwrap();
        for pane in [edit, clone] {
            app(&|app| app.windows[win].focus_pane(pane));
            // Typed twice: the later edit wins.
            for at in [2, 13] {
                editor::select(pane, at, at, false);
                message(pane, WM_CHAR, 'x' as usize, 1);
            }
            for other in [edit, clone] {
                editor::select(other, 0, 0, false);
            }
            app(&|app| app.action(win, Action::GoToLastEdit));
            got.push(("typed", pane == clone, editor::selection(pane).start));

            for other in [edit, clone] {
                editor::select(other, 5, 5, false);
            }
            app(&|app| app.action(win, Action::Undo));
            let undone = editor::selection(pane).start;
            editor::select(pane, 5, 5, false);
            app(&|app| app.action(win, Action::GoToLastEdit));
            let start = editor::selection(pane).start;
            got.push(("undone", pane == clone, start - undone + 13));
        }
    });
    let expected = [false, true]
        .map(|in_clone| [("typed", in_clone, 14), ("undone", in_clone, 13)])
        .concat();
    assert_eq!(got, expected);
}

#[test]
fn bl065_toggle_comment_keeps_the_caret_on_its_text() {
    let (mut app, win, edit) = app_with("a();\n  let x = 1;\n", Language::Rust);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    let mut got = Vec::new();
    for pane in [edit, clone] {
        app.windows[win].focus_pane(pane);
        editor::select(pane, 11, 11, false);
        let range = || {
            let range = editor::selection(pane);
            (range.start, range.end)
        };
        app.action(win, Action::ToggleComment);
        got.push(range());
        app.action(win, Action::ToggleComment);
        got.push(range());
        app.action(win, Action::Undo);
        got.push(range());
        app.action(win, Action::Undo);
        got.push(range());
    }
    drop(app);
    assert_eq!(got[..4], [(14, 14), (11, 11), (14, 14), (11, 11)]);
    // Undo in the second pane goes to the undone edit.
    assert_eq!(got[4..6], [(14, 14), (11, 11)]);
}
