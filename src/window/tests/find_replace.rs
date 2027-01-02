use super::*;

#[test]
fn parse_large_jump_handles_percentages_sizes_and_bytes() {
    assert_eq!(parse_large_jump("25%", 1000), Some(250));
    assert_eq!(parse_large_jump("50.5%", 1000), Some(505));
    assert_eq!(parse_large_jump("2MB", 10_000_000), Some(2 * 1024 * 1024));
    assert_eq!(parse_large_jump("512kb", 10_000_000), Some(512 * 1024));
    assert_eq!(parse_large_jump("123,456", 10_000_000), Some(123_456));
    assert_eq!(parse_large_jump("150%", 1000), None);
    assert_eq!(parse_large_jump("abc", 1000), None);
}

#[test]
fn per_tab_find_replace_state_is_isolated_and_new_tabs_start_hidden() {
    let mut app = TestApp::new();
    let main = app.new_window(true, None).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path1 = dir.path().join("one.txt");
    let path2 = dir.path().join("two.txt");
    let path3 = dir.path().join("three.txt");
    let path4 = dir.path().join("four.txt");
    fs::write(&path1, "Bob met bob and Bob again\nsecond line\n").unwrap();
    fs::write(&path2, "Cat sat by Cat\n").unwrap();
    fs::write(&path3, "Plain third file\n").unwrap();
    fs::write(&path4, "Fourth file\n").unwrap();

    // Tab 0 starts hidden and empty.
    assert_eq!(app.windows[main].panel(), Panel::Hidden);
    assert_eq!(ui_text(app.windows[main].controls.query), "");

    // Reusing the blank initial tab after Find was opened resets the Find UI for the new file.
    app.windows[main].show_panel(Panel::Find);
    set_query(&app, main, "temp");
    let req_id = app.id();
    app.windows[main].active_requests.insert(
        req_id,
        ActiveRequest {
            kind: RequestKind::Open { batch_id: req_id },
            cancelled: Arc::new(AtomicBool::new(false)),
        },
    );
    app.send
        .send(Job::Opened {
            window: app.windows[main].id,
            request_id: req_id,
            path: path1.clone(),
            data: Ok(load(&path1).unwrap()),
            replace: None,
        })
        .unwrap();
    app.finish_jobs();
    assert_eq!(app.windows[main].tabs.len(), 1);
    assert_eq!(app.windows[main].panel(), Panel::Hidden);
    assert_eq!(ui_text(app.windows[main].controls.query), "");

    // Tab 0: Find "Bob" with match_case and Find All results.
    app.windows[main].show_panel(Panel::Find);
    set_query(&app, main, "Bob");
    app.windows[main].selected_mut().unwrap().search.match_case = true;
    message(app.windows[main].controls.match_case, BM_SETCHECK, 1, 0);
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

    // Opening Tab 1 starts with Find hidden and empty inputs.
    assert!(app.new_tab(main, Some((path2.clone(), load(&path2).unwrap()))));
    assert_eq!(app.windows[main].panel(), Panel::Hidden);
    assert_eq!(ui_text(app.windows[main].controls.query), "");
    assert_eq!(ui_text(app.windows[main].controls.replacement), "");
    assert!(app.windows[main].active_results().is_none());

    // Tab 1: Replace "Cat" -> "Dog" with regex checked.
    app.windows[main].show_panel(Panel::Replace);
    unsafe {
        SetWindowTextW(app.windows[main].controls.query, w!("Cat"));
        SetWindowTextW(app.windows[main].controls.replacement, w!("Dog"));
    }
    app.windows[main].selected_mut().unwrap().search.use_regex = true;
    message(app.windows[main].controls.regex, BM_SETCHECK, 1, 0);

    // Opening Tab 2 leaves it with no find/replace UI.
    assert!(app.new_tab(main, Some((path3.clone(), load(&path3).unwrap()))));
    assert_eq!(app.windows[main].panel(), Panel::Hidden);
    assert_eq!(ui_text(app.windows[main].controls.query), "");
    assert_eq!(ui_text(app.windows[main].controls.replacement), "");

    // Switch back to Tab 0 ("Bob" Find + results + match_case).
    app.windows[main].activate(0);
    assert_eq!(app.windows[main].panel(), Panel::Find);
    assert_eq!(ui_text(app.windows[main].controls.query), "Bob");
    assert!(app.windows[main].match_case());
    assert!(!app.windows[main].use_regex());
    assert_eq!(
        app.windows[main]
            .active_results()
            .as_ref()
            .unwrap()
            .hits
            .len(),
        2
    );

    // Using GoTo on Tab 0 does not clobber its saved Find query "Bob".
    app.windows[main].show_panel(Panel::GoTo);
    set_query(&app, main, "2");
    app.go_to(main);
    assert_eq!(app.windows[main].panel(), Panel::Hidden);
    assert_eq!(app.windows[main].query_text(), "Bob");
    app.windows[main].show_panel(Panel::Find);
    assert_eq!(ui_text(app.windows[main].controls.query), "Bob");

    // Switch to Tab 1 ("Cat" -> "Dog" Replace + regex, no results).
    app.windows[main].activate(1);
    assert_eq!(app.windows[main].panel(), Panel::Replace);
    assert_eq!(ui_text(app.windows[main].controls.query), "Cat");
    assert_eq!(ui_text(app.windows[main].controls.replacement), "Dog");
    assert!(app.windows[main].use_regex());
    assert!(!app.windows[main].match_case());
    assert!(app.windows[main].active_results().is_none());

    // Switch to Tab 2 (still Hidden).
    app.windows[main].activate(2);
    assert_eq!(app.windows[main].panel(), Panel::Hidden);

    // Opening another file starts hidden.
    assert!(app.new_tab(main, Some((path4.clone(), load(&path4).unwrap()))));
    assert_eq!(app.windows[main].panel(), Panel::Hidden);
    assert_eq!(ui_text(app.windows[main].controls.query), "");

    // Detaching Tab 1 preserves its Replace state in the new window and Tab 0's Find state in main.
    app.windows[main].activate(1);
    app.detach(main, 1, None);
    assert_eq!(app.windows.len(), 2);
    assert_eq!(app.windows[1].panel(), Panel::Replace);
    assert_eq!(ui_text(app.windows[1].controls.query), "Cat");
    assert_eq!(ui_text(app.windows[1].controls.replacement), "Dog");
    assert!(app.windows[1].use_regex());

    app.windows[main].activate(0);
    assert_eq!(app.windows[main].panel(), Panel::Find);
    assert_eq!(ui_text(app.windows[main].controls.query), "Bob");

    app.destroy_window(1);
    app.destroy_window(main);
    if !app.notify_hwnd.is_null() {
        unsafe { DestroyWindow(app.notify_hwnd) };
    }
}

#[test]
fn aud005_bounded_find_all_cross_tab_and_replace_all_limit() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();

    // Tab 0: 1,500 matches of "hit"
    let edit0 = app.windows[win].tabs[0].edit;
    let doc0 = "hit\n".repeat(1_500);
    editor::load(edit0, &doc0, false);
    app.on_editor_changed(win, edit0);

    // Tab 1: 1,200 matches of "hit" -> total 2,700 across tabs, capped at 2,000 retained rows.
    assert!(app.new_tab(win, None));
    let edit1 = app.windows[win].selected().unwrap().edit;
    let doc1 = "hit\n".repeat(1_200);
    editor::load(edit1, &doc1, false);
    app.on_editor_changed(win, edit1);

    // Single-tab Find All on Tab 0: 1,500 matches, exact header & revision.
    app.windows[win].activate(0);
    app.windows[win].show_panel(Panel::Find);
    set_query(&app, win, "hit");
    app.find_all(win);
    let single_res = app.windows[win].active_results().unwrap();
    assert_eq!(single_res.hits.len(), 1_500);
    assert_eq!(single_res.rows.len(), 1_500);

    // Cross-tab Find All: exact total 2,700, retained rows capped at 2,000.
    app.find_all_tabs(win);
    let cross_res = app.windows[win].cross_tab_results.as_ref().unwrap();
    assert_eq!(cross_res.hits.len(), MAX_SEARCH_ALL_HITS);
    assert_eq!(cross_res.rows.len(), MAX_SEARCH_ALL_HITS);
    assert!(cross_res.header.contains("2700 matches"));
    assert!(cross_res.header.contains("showing first 2000"));

    // Replace All exceeding EDIT_LIMIT triggers alert and leaves text, selection, and undo intact.
    app.windows[win].activate(0);
    let small_doc = "a".repeat(70_000);
    editor::load(edit0, &small_doc, false);
    app.on_editor_changed(win, edit0);
    editor::select(edit0, 10, 20, false);
    let seq_before = app.windows[win].tabs[0].edit_seq;
    app.windows[win].show_panel(Panel::Replace);
    let huge_repl = "b".repeat(1_000);
    unsafe {
        SetWindowTextW(app.windows[win].controls.query, w!("a"));
        SetWindowTextW(
            app.windows[win].controls.replacement,
            wide(&huge_repl).as_ptr(),
        );
    }
    app.replace_query(win, true);
    app.drain_deferred_for_test();
    assert!(!app.test_hooks.alerts.is_empty());
    assert_eq!(editor::length(edit0), 70_000);
    assert_eq!(
        editor::selection(edit0),
        editor::Selection { start: 10, end: 20 }
    );
    assert_eq!(app.windows[win].tabs[0].edit_seq, seq_before);

    // Normal Replace All applies as a single undoable edit and bumps edit_seq.
    unsafe {
        SetWindowTextW(app.windows[win].controls.query, w!("a"));
        SetWindowTextW(app.windows[win].controls.replacement, w!("z"));
    }
    editor::load(edit0, "a one a two", false);
    app.on_editor_changed(win, edit0);
    let seq_before_ok = app.windows[win].tabs[0].edit_seq;
    app.replace_query(win, true);
    assert_eq!(editor::text(edit0), "z one z two");
    assert!(app.windows[win].tabs[0].edit_seq > seq_before_ok);
    app.action(win, Action::Undo);
    assert_eq!(editor::text(edit0), "a one a two");
}

#[test]
fn aud010_find_all_revision_tracking_stale_moved_and_closed_tabs() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let edit0 = app.windows[win].tabs[0].edit;
    editor::load(edit0, "alpha target beta\n", false);
    app.on_editor_changed(win, edit0);

    assert!(app.new_tab(win, None));
    let edit1 = app.windows[win].tabs[1].edit;
    editor::load(edit1, "gamma target delta\n", false);
    app.on_editor_changed(win, edit1);

    // Single-tab Find All on Tab 1.
    app.windows[win].show_panel(Panel::Find);
    set_query(&app, win, "target");
    app.find_all(win);
    assert!(
        !app.windows[win].tabs[1]
            .search
            .results
            .as_ref()
            .unwrap()
            .stale
    );

    // Editing Tab 1 marks its Find All results stale and prevents stale jump.
    editor::load(edit1, "1234567890 gamma target delta\n", false);
    app.on_editor_changed(win, edit1);
    assert!(
        app.windows[win].tabs[1]
            .search
            .results
            .as_ref()
            .unwrap()
            .stale
    );
    assert!(
        app.windows[win].tabs[1]
            .search
            .results
            .as_ref()
            .unwrap()
            .header
            .starts_with("⚠ Outdated")
    );
    message(app.windows[win].controls.results_list, LB_SETCURSEL, 0, 0);
    editor::select(edit1, 0, 0, false);
    app.jump_to_result(win);
    assert_eq!(
        editor::selection(edit1),
        editor::Selection { start: 0, end: 0 }
    );
    assert!(app.windows[win].notice.contains("outdated"));

    // Refresh re-runs Find All and updates revision & offsets.
    app.refresh_active_results(win);
    assert!(
        !app.windows[win].tabs[1]
            .search
            .results
            .as_ref()
            .unwrap()
            .stale
    );
    message(app.windows[win].controls.results_list, LB_SETCURSEL, 0, 0);
    app.jump_to_result(win);
    assert_eq!(editor::selected_text(edit1), "target");

    // Cross-tab Find All handles moved tab (resolves across windows) and closed tab cleanly.
    app.find_all_tabs(win);
    assert_eq!(
        app.windows[win]
            .cross_tab_results
            .as_ref()
            .unwrap()
            .hits
            .len(),
        2
    );
    // Detach Tab 1 into window 2, then jump to Tab 1's hit from window 0.
    app.detach(win, 1, None);
    assert_eq!(app.windows.len(), 2);
    message(app.windows[win].controls.results_list, LB_SETCURSEL, 1, 0);
    editor::select(edit1, 0, 0, false);
    app.jump_to_result(win);
    assert_eq!(editor::selected_text(edit1), "target");

    // Close window 2 (closing Tab 1), then jump to Tab 1's hit from window 0 -> clean notice, no jump.
    let win2_tab_id = app.windows[1].tabs[0].id;
    let win2_id = app.windows[1].id;
    app.remove_tab_by_id(win2_id, win2_tab_id);
    assert_eq!(app.windows.len(), 1);
    editor::select(edit0, 0, 0, false);
    message(app.windows[win].controls.results_list, LB_SETCURSEL, 1, 0);
    app.jump_to_result(win);
    assert_eq!(
        editor::selection(edit0),
        editor::Selection { start: 0, end: 0 }
    );
    assert!(app.windows[win].notice.contains("closed"));
}

#[test]
fn aud013_large_file_crlf_jump_selects_exact_first_hit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crlf_large.txt");
    let mut content = Vec::new();
    for _ in 0..100 {
        content.extend_from_slice(b"x\r\n"); // 300 raw bytes, 200 normalized UTF-16 units
    }
    content.extend_from_slice(b"hit hit\r\n"); // first "hit" at raw offset 300 -> UTF-16 200..203
    content.resize(document::LARGE_FILE_BYTES as usize + 1024, b' ');
    fs::write(&path, &content).unwrap();

    let mut app = TestApp::new();
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(
        win,
        Some((path, load(&dir.path().join("crlf_large.txt")).unwrap()))
    ));
    let found = PageMatch {
        offset: 300,
        matched_bytes: Some(3),
        query: "hit".into(),
        options: SearchOptions::default(),
    };
    app.open_match(win, 0, found);
    assert_eq!(app.windows[win].notice, "Match at byte 300");
    let tab = app.windows[win].selected().unwrap();
    assert_eq!(
        editor::selection(tab.edit),
        editor::Selection {
            start: 200,
            end: 203
        }
    );
}

#[test]
fn bl145_large_find_all_forwards_byte_len_to_jump() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("large_find_all.txt");
    let offset = 4096usize;
    let span_len = document::PAGE_BYTES as usize;
    let mut target = Vec::with_capacity(5 + span_len + 3);
    target.extend_from_slice(b"START");
    target.resize(5 + span_len, b'b');
    target.extend_from_slice(b"END");
    let mut content = vec![b'a'; document::LARGE_FILE_BYTES as usize + 1024];
    content[offset..offset + target.len()].copy_from_slice(&target);
    fs::write(&path, &content).unwrap();

    let mut app = TestApp::new();
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    app.windows[win].show_panel(Panel::Find);
    set_query(&app, win, r"STARTb+END");
    app.windows[win].tabs[0].search.use_regex = true;
    message(app.windows[win].controls.regex, BM_SETCHECK, 1, 0);

    // Drive real background Find All and wait for Job::SearchedAll.
    app.find_all(win);
    let deadline = Instant::now() + Duration::from_secs(30);
    while app.windows[win].tabs[0].search.results.is_none() && Instant::now() < deadline {
        app.finish_jobs();
        thread::sleep(Duration::from_millis(10));
    }
    app.finish_jobs();

    let hit = &app.windows[win].tabs[0]
        .search
        .results
        .as_ref()
        .expect("Find All should complete")
        .hits[0];
    match hit.target {
        MatchTarget::Large {
            offset: hit_offset,
            byte_len,
        } => {
            assert_eq!(hit_offset, offset as u64);
            assert_eq!(byte_len, target.len());
        }
        _ => panic!("expected MatchTarget::Large"),
    }

    // Drive real async jump_to_result and wait for Job::PageRead.
    // Because the match spans past the loaded page (`START` at 1024, `END` past PAGE_BYTES),
    // the old `matched_bytes.is_none()` regex fallback cannot match on the loaded page and
    // would leave selection collapsed at 1024..1024; honoring `matched_bytes` clamps to 1024..PAGE_BYTES.
    message(app.windows[win].controls.results_list, LB_SETCURSEL, 0, 0);
    app.jump_to_result(win);
    let expected_start = (offset - 1024) as u64;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        app.finish_jobs();
        if let Mode::View { start, .. } = app.windows[win].tabs[0].mode {
            if !app.windows[win].tabs[0].paging.loading && start == expected_start {
                break;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    app.finish_jobs();

    let tab = app.windows[win].selected().unwrap();
    assert_eq!(
        editor::selection(tab.edit),
        editor::Selection {
            start: 1024,
            end: document::PAGE_BYTES as i32,
        }
    );
    match &tab.mode {
        Mode::View { match_end, .. } => {
            assert_eq!(
                match_end.as_ref().map(|(_, _, _, end)| *end),
                Some((offset + target.len()) as u64)
            );
        }
        _ => panic!("expected Mode::View"),
    }
}

#[test]
fn bl145_in_selection_cleared_on_edit_and_adjusted_on_replace_next() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].tabs[0].edit;
    editor::load(edit, "prefix foo mid foo suffix", false);

    // Restrict search to "foo mid foo" (UTF-16 range 7..18).
    editor::select(edit, 7, 18, false);
    app.action(win, Action::ToggleInSelection);
    assert_eq!(app.windows[win].tabs[0].search.in_selection, Some((7, 18)));

    // Replace Next with a non-BMP emoji ("😀" = 2 UTF-16 units vs "foo" = 3 -> delta -1)
    // must preserve and adjust in_selection to 7..17, then advance to the second "foo".
    app.windows[win].show_panel(Panel::Replace);
    set_query(&app, win, "foo");
    set_replacement(&app, win, "😀");
    app.find(win, true);
    assert_eq!(
        editor::selection(edit),
        editor::Selection { start: 7, end: 10 }
    );
    app.replace_query(win, false);
    assert_eq!(app.windows[win].tabs[0].search.in_selection, Some((7, 17)));
    assert_eq!(editor::text(edit), "prefix 😀 mid foo suffix");
    assert_eq!(
        editor::selection(edit),
        editor::Selection { start: 14, end: 17 }
    );

    // A second Replace Next with a longer replacement ("longer" = 6 UTF-16 units -> delta +3)
    // grows in_selection to 7..20.
    set_replacement(&app, win, "longer");
    app.replace_query(win, false);
    assert_eq!(app.windows[win].tabs[0].search.in_selection, Some((7, 20)));
    assert_eq!(editor::text(edit), "prefix 😀 mid longer suffix");

    // Direct user edit clears stale in_selection via on_editor_changed -> text_changed.
    editor::select(edit, 0, 0, false);
    editor::replace(edit, "X");
    app.on_editor_changed(win, edit);
    assert_eq!(app.windows[win].tabs[0].search.in_selection, None);
}

#[test]
fn phase2b_in_selection_search_command_palette_and_tab_switcher() {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].tabs[0].edit;
    editor::load(edit, "alpha foo beta foo gamma foo", false);

    // BL-023: Limit Find and Replace to selection ("beta foo gamma" = 10..24)
    editor::select(edit, 10, 24, false);
    app.action(win, Action::ToggleInSelection);
    assert_eq!(app.windows[win].tabs[0].search.in_selection, Some((10, 24)));
    app.windows[win].show_panel(Panel::Replace);
    unsafe {
        SetWindowTextW(app.windows[win].controls.query, w!("foo"));
        SetWindowTextW(app.windows[win].controls.replacement, w!("QUUX"));
    }
    // Find navigates within selection while keeping original range intact
    app.find(win, true);
    let sel = editor::selection(edit);
    assert_eq!((sel.start, sel.end), (15, 18));
    assert_eq!(app.windows[win].tabs[0].search.in_selection, Some((10, 24)));
    // Replace All only replaces inside the selection and updates its end bound
    app.replace_query(win, true);
    assert_eq!(editor::text(edit), "alpha foo beta QUUX gamma foo");
    assert_eq!(app.windows[win].tabs[0].search.in_selection, Some((10, 25)));

    // BL-021: Command Palette respects availability and runs chosen command
    editor::load(edit, "one\ntwo", false);
    let (cmd_items, cmd_actions) = app.command_palette_entries(win);
    let rev_idx = cmd_actions
        .iter()
        .position(|&a| a == Action::ReverseLines)
        .expect("ReverseLines available on editable tab");
    assert!(cmd_items[rev_idx].title.contains("Reverse Line Order"));
    app.test_hooks.picker_choices.push_back(Some(rev_idx));
    app.action(win, Action::CommandPalette);
    app.drain_deferred_for_test();
    assert_eq!(editor::text(edit), "two\none");

    // BL-022: Quick Tab Switcher distinguishes duplicate names and switches tab
    assert!(app.new_tab(win, None));
    app.windows[win].tabs[0].label = "main.rs".into();
    app.windows[win].tabs[0].path = Some(PathBuf::from(r"C:\proj\a\main.rs"));
    app.windows[win].tabs[1].label = "main.rs".into();
    app.windows[win].tabs[1].path = Some(PathBuf::from(r"C:\proj\b\main.rs"));
    let (tab_items, _) = app.tab_picker_entries(win);
    assert_eq!(tab_items.len(), 2);
    assert!(tab_items[0].detail.contains(r"a\main.rs"));
    assert!(tab_items[1].detail.contains(r"b\main.rs"));
    assert_eq!(app.windows[win].active, 1);
    app.test_hooks.picker_choices.push_back(Some(0));
    app.action(win, Action::QuickSwitchTab);
    app.drain_deferred_for_test();
    assert_eq!(app.windows[win].active, 0);
}

#[test]
fn bl159_single_hit_done_batch_populates_results_listbox() {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("only.txt");
    std::fs::write(&file_path, "single_folder_hit_xyz\n").unwrap();

    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    app.windows[win].show_panel(Panel::Find);
    unsafe {
        SetWindowTextW(app.windows[win].controls.query, w!("single_folder_hit_xyz"));
    }
    app.find_in_folder(win, dir.path().to_path_buf());
    // Pump worker jobs until the folder search completes (including single-hit `done == true`).
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        app.finish_jobs();
        if let Some(res) = app.windows[win].active_results() {
            if !res.hits.is_empty()
                && !res.header.contains("searching")
                && !res.header.contains("Searching")
            {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let res = app.windows[win]
        .active_results()
        .expect("folder search results should be shown");
    assert_eq!(res.hits.len(), 1);
    assert_eq!(res.rows.len(), 1);
    let list_count = message(app.windows[win].controls.results_list, LB_GETCOUNT, 0, 0);
    assert_eq!(list_count, 1);
}
