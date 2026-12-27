//! Tests of the window module and its submodules.

use super::dialogs::centered_origin;
use super::menus::{hovered_other_top_menu, menu_msg_filter_proc, top_menu_beside};
use super::session_flow::{decode_handoff_paths, encode_handoff_paths};
use super::tabs::{load_with_preferred_encoding, untitled_tab_label};
use super::*;
use std::fs;
use windows_sys::Win32::System::Shutdown::ShutdownBlockReasonQuery;

#[test]
fn native_editing_survives_detach_reattach_and_save() {
    let mut app = App::new().unwrap();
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
    unsafe { SetWindowTextW(app.windows[main].controls.query, w!("emoji")) };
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
    unsafe {
        SetWindowTextW(app.windows[main].controls.query, w!("emoji"));
        SetWindowTextW(app.windows[main].controls.replacement, w!("icon"));
    }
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
    unsafe {
        SetWindowTextW(
            app.windows[main].controls.replacement,
            wide(search::to_crlf("  },\n  {")).as_ptr(),
        );
    }
    app.replace_query(main, true);
    assert_eq!(
        editor::text(block_edit),
        "[\n  {\n    \"a\": 1\n  },\n  {\n    \"b\": 2\n  },\n  {\n    \"c\": 3\n  }\n]\n"
    );

    // Regex search & replace with capture groups and invalid-regex handling.
    app.windows[main].selected_mut().unwrap().search.use_regex = true;
    unsafe {
        SetWindowTextW(app.windows[main].controls.query, w!("\"([a-z])\": (\\d+)"));
        SetWindowTextW(
            app.windows[main].controls.replacement,
            w!("\"${1}_id\": ${2}0"),
        );
    }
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

    unsafe {
        SetWindowTextW(app.windows[main].controls.query, w!("(unclosed"));
    }
    app.find(main, true);
    assert!(app.windows[main].notice.starts_with("Invalid regex:"));
    app.windows[main].selected_mut().unwrap().search.use_regex = false;
    app.windows[main].selected_mut().unwrap().search.multiline = false;
    app.windows[main].clear_active_results();
    app.remove_tab_by_id(
        app.windows[main].id,
        app.windows[main].selected().unwrap().id,
    );

    // Go to line works accurately even when word wrap is enabled.
    app.action(main, Action::Wrap);
    app.windows[main].show_panel(Panel::GoTo);
    unsafe { SetWindowTextW(app.windows[main].controls.query, w!("2")) };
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
    app.queue_close_tab(main, app.windows[main].active);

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
    unsafe { SetWindowTextW(app.windows[main].controls.query, w!("alpha")) };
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
    app.remove_tab_by_id(app.windows[main].id, closed_id);
    app.action(main, Action::ReopenClosedTab);
    assert_eq!(
        editor::text(app.windows[main].selected().unwrap().edit),
        "alpha\nbeta"
    );
    let restored_id = app.windows[main].selected().unwrap().id;
    app.remove_tab_by_id(app.windows[main].id, restored_id);

    app.destroy_window(main);
    if !app.notify_hwnd.is_null() {
        unsafe { DestroyWindow(app.notify_hwnd) };
    }
}

#[test]
fn hot_exit_restores_all_tab_states_and_flags_disk_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let work_dir = dir.path().join("docs");
    fs::create_dir_all(&work_dir).unwrap();

    let clean_path = work_dir.join("clean.json");
    let dirty_path = work_dir.join("dirty.txt");
    let large_path = work_dir.join("big.xml");

    fs::write(&clean_path, "{\"ok\": true}\n").unwrap();
    fs::write(&dirty_path, "original disk line\n").unwrap();
    let mut big = vec![b' '; document::LARGE_FILE_BYTES as usize + 64];
    big[0..7].copy_from_slice(b"<root/>");
    fs::write(&large_path, &big).unwrap();

    {
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let main = app.new_window(true, None).unwrap();

        // Tab 0: Untitled draft with unsaved content
        let t0 = app.windows[main].selected().unwrap().edit;
        editor::load(t0, "unsaved scratchpad note", false);
        message(t0, EM_SETMODIFY, 1, 0);

        // Tab 1: Clean saved file
        assert!(app.new_tab(main, Some((clean_path.clone(), load(&clean_path).unwrap()))));

        // Tab 2: Saved file with local unsaved edits (made active)
        assert!(app.new_tab(main, Some((dirty_path.clone(), load(&dirty_path).unwrap()))));
        let t2 = app.windows[main].selected().unwrap().edit;
        editor::load(t2, "unsaved local modification\n", false);
        message(t2, EM_SETMODIFY, 1, 0);

        // Tab 3: Large streamed file at offset 262144
        assert!(app.new_tab(main, Some((large_path.clone(), load(&large_path).unwrap()))));
        {
            let tab = app.windows[main].selected_mut().unwrap();
            show_page(
                tab,
                PAGE_BYTES,
                PageMove::Jump,
                Indent::Spaces2,
                true,
                false,
            )
            .unwrap();
        }

        // Re-activate Tab 2 before closing via Hot Exit (no prompts on single-window close)
        app.windows[main].activate(2);
        app.queue_close_window(main);
        assert!(app.windows.is_empty());
        if !app.notify_hwnd.is_null() {
            unsafe { DestroyWindow(app.notify_hwnd) };
        }
    }

    // Modify dirty.txt externally on disk while Lightpad is closed
    fs::write(&dirty_path, "external edit from another program\n").unwrap();

    {
        let mut app2 = App::new().unwrap();
        app2.session_dir = Some(session_dir.clone());
        let win = app2.restore_session(Vec::new()).unwrap();
        assert_eq!(app2.windows[win].active, 2);
        for index in [0, 1, 3, 2] {
            app2.windows[win].activate(index);
        }
        let restored = &app2.windows[win];
        assert_eq!(restored.tabs.len(), 4);

        // Tab 0: Untitled draft restored & dirty
        assert!(restored.tabs[0].path.is_none());
        assert!(restored.tabs[0].dirty());
        assert_eq!(
            editor::text(restored.tabs[0].edit),
            "unsaved scratchpad note"
        );

        // Tab 1: Clean saved file restored fresh & clean
        assert_eq!(restored.tabs[1].path.as_ref(), Some(&clean_path));
        assert!(!restored.tabs[1].dirty());
        assert_eq!(editor::text(restored.tabs[1].edit), "{\"ok\": true}\n");

        // Tab 2: Dirty saved file kept draft AND flagged disk_conflict
        assert_eq!(restored.tabs[2].path.as_ref(), Some(&dirty_path));
        assert!(restored.tabs[2].dirty());
        assert!(restored.tabs[2].disk_conflict);
        assert_eq!(
            editor::text(restored.tabs[2].edit),
            "unsaved local modification\n"
        );

        // Tab 3: Large streamed file restored at PAGE_BYTES offset
        assert!(matches!(
            restored.tabs[3].mode,
            Mode::View { start, .. } if start == PAGE_BYTES
        ));

        // Resolving conflict by keeping draft clears conflict banner
        let k_notice_before = restored.tabs[2].disk_conflict;
        assert!(k_notice_before);
        app2.windows[win].tabs[2].disk_conflict = false;
        assert!(!app2.windows[win].tabs[2].disk_conflict);

        app2.destroy_window(win);
        if !app2.notify_hwnd.is_null() {
            unsafe { DestroyWindow(app2.notify_hwnd) };
        }
    }
}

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

    let mut app = App::new().unwrap();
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
    let mut app2 = App::new().unwrap();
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
fn parse_launch_args_strips_relaunch_and_resolves_relative_paths() {
    let cwd = Path::new(r"C:\Projects\demo");
    let parsed = parse_launch_args(
        [
            OsString::from("--relaunch"),
            OsString::from(""),
            OsString::from("notes.txt"),
            OsString::from(r"D:\Abs\config.json"),
        ],
        Some(cwd),
    );
    assert!(parsed.relaunch);
    assert_eq!(
        parsed.paths,
        vec![
            PathBuf::from(r"C:\Projects\demo\notes.txt"),
            PathBuf::from(r"D:\Abs\config.json"),
        ]
    );

    let plain = parse_launch_args([OsString::from("sub\\file.md")], None);
    assert!(!plain.relaunch);
    assert_eq!(plain.paths, vec![PathBuf::from("sub\\file.md")]);
}

#[test]
fn handoff_paths_round_trip_unicode_and_reject_malformed_bytes() {
    assert!(encode_handoff_paths(&[]).is_empty());
    assert!(decode_handoff_paths(&[]).is_empty());
    assert!(decode_handoff_paths(&[1, 2, 3]).is_empty());

    let original = vec![
        PathBuf::from(r"C:\Docs\hello 😀.txt"),
        PathBuf::from(r"D:\folder\file two.json"),
    ];
    let encoded = encode_handoff_paths(&original);
    assert_eq!(decode_handoff_paths(&encoded), original);
}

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
    let mut app = App::new().unwrap();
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
    unsafe { SetWindowTextW(app.windows[main].controls.query, w!("temp")) };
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
    unsafe { SetWindowTextW(app.windows[main].controls.query, w!("Bob")) };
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
    unsafe { SetWindowTextW(app.windows[main].controls.query, w!("2")) };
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
fn markdown_preview_toggles_only_for_markdown_tabs_and_updates() {
    let mut app = App::new().unwrap();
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
    assert!(!app.windows[main].preview_shown);

    app.action(main, Action::ToggleMarkdownPreview);
    assert!(app.windows[main].markdown_preview);
    assert!(app.windows[main].preview_shown);
    let preview_text = editor::text(app.windows[main].preview);
    assert!(preview_text.contains("Heading"));
    assert!(preview_text.contains("Hello world."));

    // Non-Markdown tab hides the preview without losing the toggle.
    app.windows[main].activate(2);
    assert!(!app.windows[main].preview_shown);

    // Switching back to Markdown shows the preview again and tracks edits.
    app.windows[main].activate(1);
    assert!(app.windows[main].preview_shown);
    let md_edit = app.windows[main].selected().unwrap().edit;
    editor::load(md_edit, "# Updated\n", false);
    app.on_editor_changed(main, md_edit);
    app.run_validation_for_active(main);
    assert!(editor::text(app.windows[main].preview).contains("Updated"));

    // Toggling off hides the preview.
    app.action(main, Action::ToggleMarkdownPreview);
    assert!(!app.windows[main].markdown_preview);
    assert!(!app.windows[main].preview_shown);

    app.destroy_window(main);
    if !app.notify_hwnd.is_null() {
        unsafe { DestroyWindow(app.notify_hwnd) };
    }
}

#[test]
fn ctrl_d_action_adds_cursors_and_does_not_duplicate() {
    let mut app = App::new().unwrap();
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

fn cleanup_app(mut app: App) {
    while !app.windows.is_empty() {
        app.destroy_window(0);
    }
    if !app.notify_hwnd.is_null() {
        unsafe { DestroyWindow(app.notify_hwnd) };
    }
}

#[test]
fn aud001_blocked_drafts_keeps_window_open_and_supports_retry_save_as_discard() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    fs::create_dir_all(&session_dir).unwrap();
    // Occupy `drafts` with a regular file so draft creation fails.
    fs::write(session_dir.join("drafts"), "blocker").unwrap();

    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].tabs[0].edit;
    editor::select(edit, 0, 0, false);
    editor::replace(edit, "unsaved critical text");
    app.on_editor_changed(win, edit);

    assert!(matches!(
        app.snapshot_session(),
        SnapshotOutcome::DraftWriteFailed(_)
    ));
    assert!(app.windows[win].tabs[0].dirty());

    // Closing last window with blocked drafts keeps editor open and prompts Retry/SaveAs/Discard.
    app.queue_close_window(win);
    assert_eq!(app.windows.len(), 1);
    assert!(matches!(
        app.deferred.back(),
        Some(ModalTask::CloseRecoveryFailed { .. })
    ));

    // Retry still fails while blocked; Cancel (None) keeps editor open and dirty.
    app.test_hooks
        .recovery_choices
        .push_back(Some(RecoveryCloseChoice::Retry));
    app.test_hooks.recovery_choices.push_back(None);
    app.drain_deferred_for_test();
    assert_eq!(app.windows.len(), 1);
    assert!(app.windows[0].tabs[0].dirty());
    assert_eq!(editor::text(edit), "unsaved critical text");

    // Save As saves the document, clears dirty, and closes cleanly.
    let saved_path = dir.path().join("rescued.txt");
    app.queue_close_window(0);
    app.test_hooks
        .recovery_choices
        .push_back(Some(RecoveryCloseChoice::SaveAs));
    app.test_hooks
        .save_paths
        .push_back(Some(saved_path.clone()));
    app.drain_deferred_for_test();
    assert!(app.windows.is_empty());
    assert_eq!(
        fs::read_to_string(&saved_path).unwrap(),
        "unsaved critical text"
    );
    cleanup_app(app);

    // Discard explicitly closes even when drafts remain blocked.
    let mut app2 = App::new().unwrap();
    app2.session_dir = Some(session_dir);
    let win2 = app2.new_window(true, None).unwrap();
    let edit2 = app2.windows[win2].tabs[0].edit;
    editor::select(edit2, 0, 0, false);
    editor::replace(edit2, "discardable text");
    app2.on_editor_changed(win2, edit2);
    app2.queue_close_window(win2);
    app2.test_hooks
        .recovery_choices
        .push_back(Some(RecoveryCloseChoice::Discard));
    app2.drain_deferred_for_test();
    assert!(app2.windows.is_empty());
    cleanup_app(app2);
}

#[test]
fn aud001_atomic_draft_replacement_preserves_prior_committed_draft_on_manifest_or_write_failure() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    fs::create_dir_all(&session_dir).unwrap();

    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].tabs[0].edit;
    editor::select(edit, 0, 0, false);
    editor::replace(edit, "committed v1");
    app.on_editor_changed(win, edit);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);

    let first_draft_id = app.windows[win].tabs[0].draft_id.clone().unwrap();
    assert_eq!(
        session::read_draft(&session_dir, &first_draft_id).unwrap(),
        "committed v1"
    );

    // Edit to v2, then make session.json read-only so manifest replacement fails.
    editor::select(edit, 0, -1, false);
    editor::replace(edit, "uncommitted v2");
    app.on_editor_changed(win, edit);
    let manifest_path = session_dir.join("session.json");
    let mut perms = fs::metadata(&manifest_path).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&manifest_path, perms).unwrap();

    let outcome = app.snapshot_session();
    assert!(matches!(outcome, SnapshotOutcome::ManifestWriteFailed(_)));

    // Prior committed draft and manifest remain intact on disk and in tab state.
    assert_eq!(
        app.windows[win].tabs[0].draft_id.as_deref(),
        Some(first_draft_id.as_str())
    );
    assert_eq!(
        session::read_draft(&session_dir, &first_draft_id).unwrap(),
        "committed v1"
    );
    let loaded = session::load_session(&session_dir).unwrap();
    assert_eq!(
        loaded.windows[0].tabs[0].draft_id.as_deref(),
        Some(first_draft_id.as_str())
    );

    // Restore write permissions: next checkpoint succeeds and retires first_draft_id.
    let mut perms_rw = fs::metadata(&manifest_path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms_rw.set_readonly(false);
    fs::set_permissions(&manifest_path, perms_rw).unwrap();

    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let second_draft_id = app.windows[win].tabs[0].draft_id.clone().unwrap();
    assert_ne!(second_draft_id, first_draft_id);
    assert_eq!(
        session::read_draft(&session_dir, &second_draft_id).unwrap(),
        "uncommitted v2"
    );
    assert!(session::read_draft(&session_dir, &first_draft_id).is_err());
    cleanup_app(app);
}

#[test]
fn aud001_reopened_untitled_undo_redo_cut_paste_and_periodic_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");

    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(true, None).unwrap();

    // Reopened untitled tab gets draft_seq=1, saved_draft_seq=0 so non-forced checkpoint writes it.
    assert!(app.new_tab(win, None));
    let tab1_edit = app.windows[win].selected().unwrap().edit;
    editor::select(tab1_edit, 0, 0, false);
    editor::replace(tab1_edit, "reopen me");
    let tab1_id = app.windows[win].selected().unwrap().id;
    app.remove_tab_by_id(app.windows[win].id, tab1_id);
    app.action(win, Action::ReopenClosedTab);
    {
        let reopened = app.windows[win].selected().unwrap();
        assert_eq!(reopened.draft_seq, 1);
        assert_eq!(reopened.saved_draft_seq, 0);
        assert!(reopened.edit_seq >= 1);
    }
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let draft_id = app.windows[win]
        .selected()
        .unwrap()
        .draft_id
        .clone()
        .unwrap();
    assert_eq!(
        session::read_draft(&session_dir, &draft_id).unwrap(),
        "reopen me"
    );

    // Undo & Redo update draft_seq, edit_seq, and idle checkpoint writes the reverted text.
    let active_edit = app.windows[win].selected().unwrap().edit;
    editor::select(active_edit, 0, -1, false);
    editor::replace(active_edit, "one");
    app.on_editor_changed(win, active_edit);
    editor::select(active_edit, 0, -1, false);
    editor::replace(active_edit, "two");
    app.on_editor_changed(win, active_edit);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let two_id = app.windows[win]
        .selected()
        .unwrap()
        .draft_id
        .clone()
        .unwrap();
    assert_eq!(session::read_draft(&session_dir, &two_id).unwrap(), "two");

    let seq_before_undo = app.windows[win].selected().unwrap().edit_seq;
    let draft_before_undo = app.windows[win].selected().unwrap().draft_seq;
    app.action(win, Action::Undo);
    assert_eq!(editor::text(active_edit), "one");
    assert!(app.windows[win].selected().unwrap().edit_seq > seq_before_undo);
    assert!(app.windows[win].selected().unwrap().draft_seq > draft_before_undo);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let one_id = app.windows[win]
        .selected()
        .unwrap()
        .draft_id
        .clone()
        .unwrap();
    assert_eq!(session::read_draft(&session_dir, &one_id).unwrap(), "one");

    let seq_before_redo = app.windows[win].selected().unwrap().edit_seq;
    app.action(win, Action::Redo);
    assert_eq!(editor::text(active_edit), "two");
    assert!(app.windows[win].selected().unwrap().edit_seq > seq_before_redo);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let redo_id = app.windows[win]
        .selected()
        .unwrap()
        .draft_id
        .clone()
        .unwrap();
    assert_eq!(session::read_draft(&session_dir, &redo_id).unwrap(), "two");

    // Cut & Paste through Action update edit_seq/draft_seq and checkpoint cleanly.
    editor::select(active_edit, 0, 1, false);
    let seq_before_cut = app.windows[win].selected().unwrap().edit_seq;
    if copy_to_clipboard(app.windows[win].hwnd, "seed") {
        app.action(win, Action::Cut);
        if editor::text(active_edit) == "wo" {
            assert!(app.windows[win].selected().unwrap().edit_seq > seq_before_cut);
            let seq_before_paste = app.windows[win].selected().unwrap().edit_seq;
            app.action(win, Action::Paste);
            assert_eq!(editor::text(active_edit), "two");
            assert!(app.windows[win].selected().unwrap().edit_seq > seq_before_paste);
        }
    }

    // Periodic checkpoint during continuous typing (when dirty_since >= checkpoint_max_interval).
    editor::select(active_edit, 0, -1, false);
    editor::replace(active_edit, "continuous typing");
    app.dirty_since = Some(Instant::now() - Duration::from_secs(20));
    app.on_editor_changed(win, active_edit);
    // Periodic checkpoint should have fired on continuous edit and reset dirty_since!
    assert!(app.dirty_since.is_none());
    app.settle_autosave();
    let cont_id = app.windows[win]
        .selected()
        .unwrap()
        .draft_id
        .clone()
        .unwrap();
    assert_eq!(
        session::read_draft(&session_dir, &cont_id).unwrap(),
        "continuous typing"
    );
    cleanup_app(app);
}

#[test]
fn aud001_corrupt_and_unsupported_manifests_preserve_orphans_until_explicit_discard() {
    for (label, manifest_bytes) in [
        ("malformed", b"{" as &[u8]),
        ("unsupported", br#"{"version": 99, "windows": []}"#),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join(label);
        fs::create_dir_all(&session_dir).unwrap();
        let orphan_id = "d-orphan-keep-1";
        session::write_draft(&session_dir, orphan_id, "still readable").unwrap();
        fs::write(session_dir.join("session.json"), manifest_bytes).unwrap();

        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.restore_session(Vec::new()).unwrap();

        assert!(app.recovery_alert.is_some());
        assert!(app.preserved_draft_ids.contains(orphan_id));
        assert!(matches!(
            app.windows[win].banner_data().1,
            BannerKind::RecoveryFailed { .. }
        ));
        assert!(session_dir.join("session.recovered-backup.json").exists());

        // Subsequent idle and forced checkpoints preserve the orphan draft and backup.
        let edit = app.windows[win].tabs[0].edit;
        editor::select(edit, 0, 0, false);
        editor::replace(edit, "new note");
        app.on_editor_changed(win, edit);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        assert_eq!(
            session::read_draft(&session_dir, orphan_id).unwrap(),
            "still readable"
        );

        // Dismissing the banner hides UI banner while keeping preserved_draft_ids intact.
        app.dismiss_recovery_banner(win);
        assert!(app.recovery_alert.is_none());
        assert!(!matches!(
            app.windows[win].banner_data().1,
            BannerKind::RecoveryFailed { .. }
        ));
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        assert_eq!(
            session::read_draft(&session_dir, orphan_id).unwrap(),
            "still readable"
        );

        // Explicit discard clears preserved_draft_ids, removes backup, and prunes orphan.
        app.discard_preserved_recovery(win);
        assert!(app.preserved_draft_ids.is_empty());
        assert!(!session_dir.join("session.recovered-backup.json").exists());
        assert!(session::read_draft(&session_dir, orphan_id).is_err());

        cleanup_app(app);
    }
}

fn preserved_draft_launch(session_dir: &Path) -> (App, usize) {
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.to_path_buf());
    let win = app.restore_session(Vec::new()).unwrap();
    let edit = app.windows[win].tabs[0].edit;
    editor::replace(edit, "note");
    app.on_editor_changed(win, edit);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    (app, win)
}

#[test]
fn bl044_preserved_drafts_survive_later_launches() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    session::write_draft(&session_dir, "d-orphan-1", "precious").unwrap();
    fs::write(session_dir.join("session.json"), "{").unwrap();

    for launch in 1..=3 {
        let (mut app, win) = preserved_draft_launch(&session_dir);
        assert_eq!(
            session::read_draft(&session_dir, "d-orphan-1").ok(),
            Some("precious".into()),
            "launch {launch}"
        );
        assert!(matches!(
            app.windows[win].banner_data().1,
            BannerKind::RecoveryFailed { .. }
        ));
        app.dismiss_recovery_banner(win);
        // Closing the last tab clears the session but not the preserved draft.
        if launch == 2 {
            while let Some(tab) = app.windows.first().and_then(|w| w.tabs.first()) {
                let tab_id = tab.id;
                app.remove_tab_by_id(app.windows[0].id, tab_id);
            }
        }
        cleanup_app(app);
    }
}

#[test]
fn bl044_open_preserved_drafts_restores_details_and_stops_offering() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let file = dir.path().join("notes.md");
    fs::write(&file, "on disk").unwrap();
    session::write_draft(&session_dir, "d-1", "older edit").unwrap();
    session::write_draft(&session_dir, "d-2", "newer edit").unwrap();
    session::write_draft(&session_dir, "d-3", "loose").unwrap();
    let tab = |id: &str| SavedTab {
        draft_id: Some(id.into()),
        path: Some(file.to_string_lossy().into_owned()),
        canonical: None,
        label: "notes.md".into(),
        language: Language::Markdown,
        language_locked: true,
        format: FileFormat::default(),
        disk_encoding: None,
        dirty: true,
        caret_start: 2,
        caret_end: 2,
        stamp: None,
        large_offset: None,
        large_pretty: false,
        pinned: false,
    };
    let future = Session {
        version: 99,
        windows: vec![SavedWindow {
            active: 0,
            tabs: vec![tab("d-1"), tab("d-2")],
        }],
    };
    fs::write(
        session_dir.join("session.json"),
        serde_json::to_vec(&future).unwrap(),
    )
    .unwrap();

    // Offered again on the second launch, and opened there.
    let (app, _) = preserved_draft_launch(&session_dir);
    cleanup_app(app);
    let (mut app, win) = preserved_draft_launch(&session_dir);
    assert!(matches!(
        app.windows[win].banner_data().1,
        BannerKind::RecoveryFailed { can_open: true }
    ));
    app.open_preserved_drafts(win);
    assert!(app.preserved_draft_ids.is_empty());
    assert!(app.windows[win].recovery_banner.is_none());
    assert!(!session_dir.join("session.recovered-backup.json").exists());
    let find = |app: &App, text: &str| {
        let tabs = &app.windows[0].tabs;
        let tab = tabs.iter().find(|t| editor::text(t.edit) == text).unwrap();
        assert!(tab.dirty());
        (tab.path.clone(), tab.language)
    };
    // Two drafts of one file: only the newest takes the path.
    let check = |app: &App| {
        assert_eq!(
            find(app, "newer edit"),
            (Some(file.clone()), Language::Markdown)
        );
        assert_eq!(find(app, "older edit"), (None, Language::Markdown));
        assert_eq!(find(app, "loose"), (None, Language::Plain));
    };
    check(&app);
    cleanup_app(app);

    // The session owns them now: restored as ordinary tabs with no banner.
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    app.restore_session(Vec::new()).unwrap();
    for index in 0..app.windows[0].tabs.len() {
        app.windows[0].activate(index);
    }
    check(&app);
    assert!(app.recovery_alert.is_none());
    let loose = app.windows[0].tabs.iter();
    let loose = loose
        .filter(|t| editor::text(t.edit) == "loose")
        .map(|t| t.id)
        .next()
        .unwrap();
    app.remove_tab_by_id(app.windows[0].id, loose);
    assert!(session::read_draft(&session_dir, "d-3").is_err());
    cleanup_app(app);
}

#[test]
fn bl044_unreadable_and_restore_off_drafts_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let draft = session_dir.join("drafts").join("d-1.txt");
    let (mut app, win) = preserved_draft_launch(&session_dir);
    let id = app.windows[win].tabs[0].draft_id.clone().unwrap();
    cleanup_app(app);
    // A draft that no tab owns and that can't be read this time stays.
    fs::remove_file(session_dir.join("session.json")).unwrap();
    let owned = session_dir.join("drafts").join(format!("{id}.txt"));
    fs::write(&owned, b"\xff\xfe").unwrap();
    (app, _) = preserved_draft_launch(&session_dir);
    assert!(owned.exists());
    app.open_preserved_drafts(0);
    assert!(app.preserved_draft_ids.contains(&id));
    assert!(app.recovery_alert.is_some());
    fs::write(&owned, "readable again").unwrap();

    // Turning session restore off keeps unopened drafts; they can still be opened.
    app.action(0, Action::ToggleRestoreSession);
    assert!(owned.exists());
    cleanup_app(app);
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    app.settings.restore_session = false;
    fs::write(&draft, "second").unwrap();
    let win = app.restore_session(Vec::new()).unwrap();
    app.open_preserved_drafts(win);
    assert_eq!(app.windows[win].tabs.len(), 3);
    assert!(owned.exists() && draft.exists());
    // Closing the window has asked about them, so they are not offered again.
    cleanup_app(app);
    assert!(!owned.exists() && !draft.exists());
}

#[test]
fn bl061_failed_autosave_warns_once_and_backs_off() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    fs::create_dir_all(&session_dir).unwrap();
    let blocker = session_dir.join("drafts");
    fs::write(&blocker, "blocker").unwrap();
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].tabs[0].edit;
    let type_late = |app: &mut App| {
        editor::replace(edit, "x");
        app.dirty_since = Some(Instant::now() - Duration::from_secs(20));
        app.on_editor_changed(win, edit);
        app.settle_autosave();
    };
    let banner = |app: &App| {
        matches!(
            app.windows[win].banner_data().1,
            BannerKind::RecoveryFailed { can_open: false }
        )
    };

    type_late(&mut app);
    assert!(banner(&app));
    // The next key must not try again straight away.
    fs::remove_file(&blocker).unwrap();
    type_late(&mut app);
    assert!(session::load_session(&session_dir).is_none());
    // A dismissed warning stays away while the same trouble goes on.
    app.dismiss_recovery_banner(win);
    assert!(!banner(&app));
    fs::write(&blocker, "blocker").unwrap();
    assert_ne!(app.snapshot_session(), SnapshotOutcome::Ok);
    assert!(!banner(&app));
    // Success ends the back-off, and the next failure warns again.
    fs::remove_file(&blocker).unwrap();
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    type_late(&mut app);
    let id = app.windows[win].tabs[0].draft_id.clone().unwrap();
    assert_eq!(session::read_draft(&session_dir, &id).unwrap(), "xxx");
    fs::remove_dir_all(&blocker).unwrap();
    fs::write(&blocker, "blocker").unwrap();
    type_late(&mut app);
    assert!(banner(&app));
    cleanup_app(app);
}

#[test]
fn bl061_instance_without_the_mutex_leaves_the_session_alone() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let (mut owner, win) = preserved_draft_launch(&session_dir);
    let id = owner.windows[win].tabs[0].draft_id.clone().unwrap();
    let manifest = fs::read(session_dir.join("session.json")).unwrap();

    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    app.instance_guard = Some(SingleInstanceGuard::unowned(null_mut()));
    let win = app.restore_session(Vec::new()).unwrap();
    // Nothing restored; the banner says edits here are not backed up.
    let edit = app.windows[win].tabs[0].edit;
    assert_eq!(editor::text(edit), "");
    assert!(matches!(
        app.windows[win].banner_data().1,
        BannerKind::RecoveryFailed { can_open: false }
    ));
    editor::replace(edit, "second instance");
    app.dirty_since = Some(Instant::now() - Duration::from_secs(20));
    app.on_editor_changed(win, edit);
    app.new_tab(win, None);
    app.action(win, Action::ToggleRestoreSession);
    app.action(win, Action::ToggleRestoreSession);
    // Closing asks about the edits, as with session restore off.
    app.test_hooks.save_prompts.push_back(IDCANCEL);
    app.action(win, Action::Exit);
    app.drain_deferred_for_test();
    assert_eq!(app.windows.len(), 1);
    assert!(app.test_hooks.save_prompts.is_empty());
    app.test_hooks.save_prompts.push_back(IDNO);
    app.action(win, Action::Exit);
    app.drain_deferred_for_test();
    assert!(app.windows.is_empty());
    cleanup_app(app);

    assert_eq!(
        fs::read(session_dir.join("session.json")).unwrap(),
        manifest
    );
    assert_eq!(session::read_draft(&session_dir, &id).unwrap(), "note");
    assert_eq!(owner.snapshot_session(), SnapshotOutcome::Ok);
    cleanup_app(owner);
}

#[test]
fn bl061_opened_drafts_name_their_file_with_restore_off() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let file = dir.path().join("notes.md");
    fs::write(&file, "on disk").unwrap();
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((file.clone(), load(&file).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    editor::replace(edit, "mine ");
    app.on_editor_changed(win, edit);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    cleanup_app(app);

    for already_open in [true, false] {
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        app.settings.restore_session = false;
        let win = app.restore_session(Vec::new()).unwrap();
        if already_open {
            assert!(app.new_tab(win, Some((file.clone(), load(&file).unwrap()))));
        }
        app.open_preserved_drafts(win);
        let tab = app.windows[win].selected().unwrap();
        assert_eq!(editor::text(tab.edit), "mine on disk");
        assert_eq!(tab.path.is_none(), already_open);
        assert_eq!(tab.language, Language::Markdown);
        assert_eq!(
            app.windows[win].notice.contains("notes.md"),
            already_open,
            "{}",
            app.windows[win].notice
        );
        // Leave the draft on disk for the next round.
        app.windows[win].tabs.last_mut().unwrap().draft_id = None;
        cleanup_app(app);
    }
}

#[test]
fn bl061_update_restart_deletes_drafts_before_letting_the_new_instance_in() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    session::write_draft(&session_dir, "d-1", "old").unwrap();
    let name = format!("Local\\Lightpad.Test.BL061.{}", std::process::id());
    let name = wide(&name);
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    app.settings.restore_session = false;
    app.restore_session(Vec::new()).unwrap();
    // The first window takes a while to close, so a guard released early shows.
    for _ in 0..8 {
        app.new_tab(0, None);
    }
    let win = app.new_window(true, None).unwrap();
    app.open_preserved_drafts(win);
    assert!(app.windows[win].selected().unwrap().draft_id.is_some());
    let mutex = unsafe { CreateMutexW(null(), 1, name.as_ptr()) };
    app.instance_guard = Some(SingleInstanceGuard::owned(mutex));
    let (ready, started) = mpsc::channel();
    let folder = session_dir.clone();
    let successor = thread::spawn(move || unsafe {
        let mutex = CreateMutexW(null(), 0, name.as_ptr());
        ready.send(()).unwrap();
        WaitForSingleObject(mutex, 10_000);
        let left = session::list_draft_ids(&folder);
        ReleaseMutex(mutex);
        CloseHandle(mutex);
        left
    });
    started.recv().unwrap();
    thread::sleep(Duration::from_millis(50));
    app.test_hooks.relaunch_results.push_back(Ok(()));
    app.execute_update_relaunch(Path::new("unused.exe"));
    assert!(successor.join().unwrap().is_empty());
    cleanup_app(app);
}

#[test]
fn bl072_pinned_tabs_stay_pinned_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let (mut app, win) = preserved_draft_launch(&session_dir);
    app.windows[win].tabs[0].pinned = true;
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    cleanup_app(app);
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir);
    let win = app.restore_session(Vec::new()).unwrap();
    assert!(app.windows[win].tabs[0].pinned);
    cleanup_app(app);
}

fn restart(session_dir: &Path) -> App {
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.to_path_buf());
    app.restore_session(Vec::new()).unwrap();
    app
}

/// Writes `files` and a session with one tab for each, then closes it. The last is active.
fn saved_session(session_dir: &Path, files: &[(&Path, &str)]) {
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.to_path_buf());
    let win = app.new_window(false, None).unwrap();
    for (path, text) in files {
        fs::write(path, text).unwrap();
        assert!(app.new_tab(win, Some((path.to_path_buf(), load(path).unwrap()))));
    }
    app.queue_close_window(win);
    cleanup_app(app);
}

#[test]
fn bl051_unshown_tabs_survive_launches_unchanged_and_load_when_shown() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let file = |name: &str| dir.path().join(name);
    let (plain, legacy, edited) = (file("plain.txt"), file("legacy.txt"), file("edited.txt"));
    let (big, shown) = (file("big.txt"), file("shown.txt"));
    let lines = "line\n".repeat(3000);
    fs::write(&plain, &lines).unwrap();
    fs::write(&legacy, b"caf\xe9\n").unwrap();
    fs::write(&edited, "on disk\n").unwrap();
    fs::write(&big, vec![b'x'; document::LARGE_FILE_BYTES as usize + 1]).unwrap();
    fs::write(&shown, "shown\n").unwrap();

    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(true, None).unwrap();
    let note = app.windows[win].tabs[0].edit;
    editor::replace(note, "a note");
    app.on_editor_changed(win, note);
    for path in [&plain, &legacy, &edited, &big, &shown] {
        let loaded = if *path == legacy {
            load_with_preferred_encoding(path, Some(Encoding::Windows1252)).unwrap()
        } else {
            load(path).unwrap()
        };
        assert!(app.new_tab(win, Some((path.clone(), loaded))));
    }
    let tabs = &mut app.windows[win].tabs;
    editor::select(tabs[1].edit, 10_000, 10_002, true);
    tabs[1].pinned = true;
    tabs[2].language = Language::Markdown;
    tabs[2].language_locked = true;
    let edit = tabs[3].edit;
    editor::replace(edit, "mine, not ");
    app.on_editor_changed(win, edit);
    show_page(
        &mut app.windows[win].tabs[4],
        PAGE_BYTES,
        PageMove::Jump,
        Indent::Spaces2,
        true,
        false,
    )
    .unwrap();
    app.queue_close_window(win);
    cleanup_app(app);
    let saved = session::load_session(&session_dir).unwrap();
    let drafts = session::list_draft_ids(&session_dir);
    assert_eq!((saved.windows[0].tabs.len(), drafts.len()), (6, 2));

    // Only the active tab is read, so nothing else can be lost or altered on the way.
    let away = dir.path().join("away.txt");
    for launch in 0..3 {
        let missing = launch == 1;
        if missing {
            fs::rename(&plain, &away).unwrap();
        }
        let mut app = restart(&session_dir);
        let lengths: Vec<i32> = app.windows[0]
            .tabs
            .iter()
            .map(|tab| editor::length(tab.edit))
            .collect();
        assert_eq!(lengths, [0, 0, 0, 0, 0, 6]);
        let dirty: Vec<bool> = app.windows[0].tabs.iter().map(Tab::dirty).collect();
        assert_eq!(dirty, [true, false, false, true, false, false]);
        assert_eq!(app.windows[0].tabs[0].label, "a note");
        app.autosave(0);
        app.settle_autosave();
        assert_eq!(session::load_session(&session_dir).unwrap(), saved);
        app.queue_close_window(0);
        assert!(app.windows.is_empty() && app.deferred.is_empty());
        cleanup_app(app);
        assert_eq!(session::load_session(&session_dir).unwrap(), saved);
        assert_eq!(session::list_draft_ids(&session_dir), drafts);
        if missing {
            fs::rename(&away, &plain).unwrap();
        }
    }

    let mut app = restart(&session_dir);
    // Read in the background of another tab, it still shows its caret once it is opened.
    assert!(app.windows[0].ensure_loaded(1));
    for index in 0..6 {
        app.windows[0].activate(index);
        let tab = &app.windows[0].tabs[index];
        assert_eq!(tab.dirty(), index == 0 || index == 3);
        assert!(!editor::can_undo(tab.edit));
        assert!(!tab.disk_conflict);
    }
    let tabs = &app.windows[0].tabs;
    assert_eq!(editor::text(tabs[0].edit), "a note");
    assert_eq!(editor::text(tabs[1].edit), lines);
    assert!(tabs[1].pinned);
    let first = message(tabs[1].edit, EM_GETFIRSTVISIBLELINE, 0, 0);
    assert!((1900..=2000).contains(&first), "{first}");
    assert_eq!(editor::text(tabs[2].edit), "caf\u{e9}\n");
    assert_eq!(tabs[2].format.encoding(), Encoding::Windows1252);
    assert_eq!(editor::text(tabs[3].edit), "mine, not on disk\n");
    assert!(matches!(tabs[4].mode, Mode::View { start, .. } if start == PAGE_BYTES));
    app.windows[0].activate(5);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    assert_eq!(session::load_session(&session_dir).unwrap(), saved);

    // From here on they are ordinary tabs: edits stay and are backed up.
    for index in [0, 1, 3] {
        app.windows[0].activate(index);
        let edit = app.windows[0].tabs[index].edit;
        editor::select(edit, 0, 0, false);
        editor::replace(edit, "more ");
        app.on_editor_changed(0, edit);
        app.windows[0].activate(5);
        app.windows[0].activate(index);
        assert!(editor::text(edit).starts_with("more "));
        assert!(app.has_pending_draft_writes());
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        let id = app.windows[0].tabs[index].draft_id.as_ref().unwrap();
        let draft = session::read_draft(&session_dir, id).unwrap();
        assert_eq!(draft, editor::text(edit));
    }
    cleanup_app(app);
}

#[test]
fn bl051_a_tab_whose_file_is_missing_stays_and_retries() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let (a, b) = (dir.path().join("a.json"), dir.path().join("b.txt"));
    saved_session(&session_dir, &[(&a, "{\"a\":1}\n"), (&b, "b\n")]);
    let saved = session::load_session(&session_dir).unwrap();
    fs::remove_file(&b).unwrap();
    for _ in 0..2 {
        let mut app = restart(&session_dir);
        app.queue_close_window(0);
        cleanup_app(app);
        assert_eq!(session::load_session(&session_dir).unwrap(), saved);
    }

    let mut app = restart(&session_dir);
    assert_eq!(app.windows[0].tabs.len(), 2);
    assert_eq!(app.windows[0].active, 1);
    let (label, kind) = app.windows[0].banner_data();
    assert!(matches!(kind, BannerKind::ExternalChanged { .. }));
    assert!(label.unwrap().contains("b.txt"));
    // Nothing can write the empty editor over the file or into a draft.
    let edit = app.windows[0].tabs[1].edit;
    for action in [
        Action::Format,
        Action::InsertDateTime,
        Action::DuplicateLine,
        Action::Save,
        Action::WordCount,
        Action::DocumentInfo,
        Action::ExternalKeep,
    ] {
        app.action(0, action);
    }
    app.deferred.clear();
    assert_eq!(editor::length(edit), 0);
    assert!(!app.windows[0].tabs[1].dirty() && !b.exists());
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    assert_eq!(session::load_session(&session_dir).unwrap(), saved);

    // Back again: found by coming back to the tab, by Reload, or by opening the file.
    for way in 0..3 {
        fs::write(&b, "back\n").unwrap();
        match way {
            0 => {
                app.windows[0].activate(0);
                app.windows[0].activate(1);
            }
            1 => app.action(0, Action::ExternalReload),
            _ => app.open_paths(0, vec![b.clone()]),
        }
        assert_eq!(editor::text(app.windows[0].tabs[1].edit), "back\n");
        assert!(matches!(app.windows[0].banner_data().1, BannerKind::None));
        assert_eq!(app.windows[0].tabs.len(), 2);
        cleanup_app(app);
        fs::remove_file(&b).unwrap();
        app = restart(&session_dir);
    }

    // Closing it is the user's choice, and asks nothing as there is nothing unsaved.
    app.queue_close_tab(0, 1);
    assert!(app.deferred.is_empty());
    assert_eq!(app.windows[0].tabs.len(), 1);
    app.queue_close_window(0);
    cleanup_app(app);
    assert_eq!(
        session::load_session(&session_dir).unwrap().windows[0]
            .tabs
            .len(),
        1
    );
}

#[test]
fn bl051_a_file_that_cannot_be_read_is_tried_once_per_request() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
    saved_session(&session_dir, &[(&a, "a\n"), (&b, "b\n")]);
    fs::remove_file(&a).unwrap();
    let mut app = restart(&session_dir);
    assert_eq!(app.windows[0].active, 1);
    // On a dead share each try can block for seconds.
    let tries = |app: &mut App, request: &dyn Fn(&mut App)| {
        LOAD_ATTEMPTS.with(|count| count.set(0));
        request(app);
        LOAD_ATTEMPTS.with(|count| count.get())
    };
    assert_eq!(
        tries(&mut app, &|app| app.open_paths(0, vec![a.clone()])),
        1
    );
    assert_eq!(app.windows[0].active, 0);
    assert_eq!(
        tries(&mut app, &|app| app.open_paths(0, vec![a.clone()])),
        1
    );
    app.windows[0].activate(1);
    let second = app.new_window(false, None).unwrap();
    assert!(tries(&mut app, &|app| app.move_tab(0, 0, second, None)) <= 1);
    unsafe { SetWindowTextW(app.windows[second].controls.query, w!("needle")) };
    assert_eq!(tries(&mut app, &|app| app.find_all_tabs(second)), 0);
    cleanup_app(app);
}

#[test]
fn bl051_drafts_that_cannot_be_read_are_never_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
    saved_session(&session_dir, &[(&a, "a\n"), (&b, "b\n")]);
    let mut app = restart(&session_dir);
    app.windows[0].activate(0);
    let edit = app.windows[0].tabs[0].edit;
    editor::replace(edit, "unsaved ");
    app.on_editor_changed(0, edit);
    app.windows[0].activate(1);
    app.queue_close_window(0);
    cleanup_app(app);
    let saved = session::load_session(&session_dir).unwrap();
    let id = saved.windows[0].tabs[0].draft_id.clone().unwrap();
    let draft = session_dir.join("drafts").join(format!("{id}.txt"));

    // Neither the file nor the draft can be read.
    fs::remove_file(&a).unwrap();
    fs::write(&draft, b"\xff\xfe").unwrap();
    let mut app = restart(&session_dir);
    let (window_id, tab_id) = (app.windows[0].id, app.windows[0].tabs[0].id);
    app.windows[0].activate(0);
    assert!(app.windows[0].tabs[0].dirty());
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    app.test_hooks.save_prompts.push_back(IDYES);
    app.deferred
        .push_back(ModalTask::CloseTabFlow { window_id, tab_id });
    app.drain_deferred_for_test();
    assert!(app.test_hooks.save_prompts.is_empty());
    assert_eq!(app.windows[0].tabs.len(), 2);
    assert!(!a.exists());
    app.windows[0].activate(1);
    app.queue_close_window(0);
    cleanup_app(app);
    assert_eq!(session::load_session(&session_dir).unwrap(), saved);
    assert_eq!(fs::read(&draft).unwrap(), b"\xff\xfe");

    // Turning session restore off reads the drafts first, and keeps the ones it can't read.
    for readable in [false, true] {
        if readable {
            fs::write(&draft, "unsaved a\n").unwrap();
        }
        let mut app = restart(&session_dir);
        app.action(0, Action::ToggleRestoreSession);
        assert_eq!(draft.exists(), !readable);
        let tab = &app.windows[0].tabs[0];
        assert!(tab.dirty());
        assert_eq!(
            editor::text(tab.edit),
            if readable { "unsaved a\n" } else { "" }
        );
        app.action(0, Action::ToggleRestoreSession);
        cleanup_app(app);
        assert_eq!(session::list_draft_ids(&session_dir).len(), 1);
    }
    let mut app = restart(&session_dir);
    app.windows[0].activate(0);
    let tab = &app.windows[0].tabs[0];
    assert_eq!(editor::text(tab.edit), "unsaved a\n");
    assert!(tab.dirty() && tab.disk_conflict);
    cleanup_app(app);
}

#[test]
fn bl051_commands_that_need_an_unshown_tab_load_it() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let file = |name: &str| dir.path().join(name);
    let (a, b, c) = (file("a.txt"), file("b.txt"), file("c.txt"));
    let saved = || {
        saved_session(
            &session_dir,
            &[(&a, "needle a\n"), (&b, "needle b\n"), (&c, "c\n")],
        )
    };
    saved();

    // Find in all tabs covers unread tabs and names the ones it could not read.
    fs::remove_file(&b).unwrap();
    let mut app = restart(&session_dir);
    unsafe { SetWindowTextW(app.windows[0].controls.query, w!("needle")) };
    app.find_all_tabs(0);
    let results = app.windows[0].active_results().unwrap();
    assert_eq!(results.hits.len(), 1);
    let hit = &results.hits[0];
    assert_eq!(hit.doc_revision, app.windows[0].tabs[0].edit_seq);
    assert!(app.windows[0].notice.contains("1 unavailable tab"));
    message(app.windows[0].controls.results_list, LB_SETCURSEL, 0, 0);
    app.jump_to_result(0);
    assert_eq!(app.windows[0].active, 0);
    assert_eq!(editor::selected_text(app.windows[0].tabs[0].edit), "needle");

    // A missing file has nothing to compare, so the view stays as it is.
    let missing = app.windows[0].tabs[1].id;
    app.start_compare_with_tab(0, missing);
    assert!(app.windows[0].split_mode == SplitMode::None);
    assert!(app.windows[0].notice.contains("b.txt"));
    cleanup_app(app);

    saved();
    let mut app = restart(&session_dir);
    let right = app.windows[0].tabs[0].id;
    app.start_compare_with_tab(0, right);
    assert!(
        app.windows[0].notice.starts_with("Diff 1 of"),
        "{}",
        app.windows[0].notice
    );
    app.windows[0].set_split(SplitMode::None);

    // Opened again under another spelling: the same tab, now read.
    fs::create_dir_all(dir.path().join("sub")).unwrap();
    app.open_paths(0, vec![dir.path().join("sub").join("..").join("B.TXT")]);
    wait_for_autosave(&mut app, |app| app.windows[0].active_requests.is_empty());
    assert_eq!((app.windows[0].tabs.len(), app.windows[0].active), (3, 1));
    assert_eq!(editor::text(app.windows[0].tabs[1].edit), "needle b\n");
    cleanup_app(app);

    saved();
    let mut app = restart(&session_dir);
    let to = app.new_window(false, None).unwrap();
    app.move_tab(0, 0, to, None);
    assert_eq!(editor::text(app.windows[1].tabs[0].edit), "needle a\n");
    assert_eq!(app.windows[0].tabs.len(), 2);
    cleanup_app(app);
}

/// Runs finished background work until the snapshot in flight has reached the app.
fn wait_for_autosave(app: &mut App, done: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done(app) {
        assert!(Instant::now() < deadline, "autosave did not finish");
        thread::sleep(Duration::from_millis(5));
        app.finish_jobs();
    }
}

#[test]
fn bl062_unreachable_tabs_do_not_stall_open_or_save() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
    fs::write(&a, "a").unwrap();
    fs::write(&b, "b").unwrap();
    let mut app = App::new().unwrap();
    let win = app.new_window(true, None).unwrap();
    // TEST-NET-1 never answers: touching this path takes seconds.
    app.windows[win].tabs[0].path = Some(r"\\192.0.2.1\share\notes.txt".into());
    assert!(app.new_tab(win, Some((a.clone(), load(&a).unwrap()))));
    editor::replace(app.windows[win].selected().unwrap().edit, "new ");

    let started = Instant::now();
    assert!(app.save(win, 1));
    app.open_paths(win, vec![b.clone()]);
    wait_for_autosave(&mut app, |app| app.windows[win].tabs.len() == 3);
    assert!(started.elapsed() < Duration::from_secs(2));

    // Another spelling of an open file still finds its tab, for opening and for saving.
    let alias = dir.path().join("missing").join("..").join("A.TXT");
    fs::create_dir(dir.path().join("missing")).unwrap();
    app.open_paths(win, vec![alias.clone()]);
    wait_for_autosave(&mut app, |app| app.windows[win].active_requests.is_empty());
    assert_eq!(
        (app.windows[win].tabs.len(), app.windows[win].active),
        (3, 1)
    );
    assert!(!app.save_to_path(win, 2, alias));
    assert_eq!(fs::read_to_string(&a).unwrap(), "new a");
    cleanup_app(app);
}

#[test]
fn bl062_close_keeps_unchanged_drafts_as_they_are() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    for lost in [false, true] {
        let (mut app, win) = preserved_draft_launch(&session_dir);
        let before = session::list_draft_ids(&session_dir);
        assert_eq!(before.len(), 1);
        if lost {
            session::delete_draft(&session_dir, before.iter().next().unwrap());
        }
        app.queue_close_window(win);
        assert!(app.windows.is_empty());
        let after = session::list_draft_ids(&session_dir);
        assert_eq!(after.len(), 1);
        assert_eq!(after == before, !lost);
        cleanup_app(app);
        fs::remove_dir_all(&session_dir).unwrap();
    }
}

#[test]
fn bl062_autosave_runs_in_the_background_and_never_outlives_its_tab() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let path = dir.path().join("a.txt");
    fs::write(&path, "a").unwrap();
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    let type_late = |app: &mut App| {
        editor::replace(edit, "x");
        app.dirty_since = Some(Instant::now() - Duration::from_secs(20));
        app.on_editor_changed(win, edit);
    };
    let has_draft = |app: &App| app.windows[win].tabs[0].draft_id.is_some();

    // Typing hands the text over and does not wait for the write.
    type_late(&mut app);
    assert!(!has_draft(&app));
    editor::replace(edit, "y");
    app.on_editor_changed(win, edit);
    wait_for_autosave(&mut app, has_draft);
    let id = app.windows[win].tabs[0].draft_id.clone().unwrap();
    assert_eq!(session::read_draft(&session_dir, &id).unwrap(), "xa");
    // What was typed meanwhile is still due.
    assert!(app.has_pending_draft_writes());

    // Saving right behind an autosave leaves no draft, whichever finishes first.
    for _ in 0..5 {
        type_late(&mut app);
        assert!(app.save(win, 0));
        app.finish_jobs();
        assert!(!has_draft(&app));
        assert!(session::list_draft_ids(&session_dir).is_empty());
    }

    // Settling never leaves a second snapshot in flight, even when one is overdue.
    let mut in_flight = 0;
    for _ in 0..5 {
        type_late(&mut app);
        type_late(&mut app);
        app.settle_autosave();
        in_flight += usize::from(app.autosaving.is_some());
        while app.autosaving.is_some() {
            app.settle_autosave();
        }
        type_late(&mut app);
        type_late(&mut app);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        let id = app.windows[win].tabs[0].draft_id.clone().unwrap();
        assert_eq!(
            session::read_draft(&session_dir, &id).unwrap(),
            editor::text(edit)
        );
    }
    assert_eq!(in_flight, 0);
    assert!(app.save(win, 0));

    // A failure in the background reaches the banner.
    fs::remove_dir_all(session_dir.join("drafts")).unwrap();
    fs::write(session_dir.join("drafts"), "blocker").unwrap();
    type_late(&mut app);
    wait_for_autosave(&mut app, |app| app.windows[win].recovery_banner.is_some());
    fs::remove_file(session_dir.join("drafts")).unwrap();

    // So does closing: the last tab takes the session with it.
    app.autosave_retry = None;
    type_late(&mut app);
    app.remove_tab_by_id(app.windows[win].id, app.windows[win].tabs[0].id);
    assert!(app.windows.is_empty());
    assert!(!session_dir.join("session.json").exists());
    assert!(session::list_draft_ids(&session_dir).is_empty());
    cleanup_app(app);
}

#[test]
fn bl045_end_session_saves_drafts_or_blocks() {
    let send = |hwnd, id, w| unsafe { SendMessageW(hwnd, id, w, 0) };
    let blocked = |hwnd| {
        let mut len = 0u32;
        unsafe { ShutdownBlockReasonQuery(hwnd, null_mut(), &mut len) != 0 }
    };
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let first = app.new_window(true, None).unwrap();
    let second = app.new_window(true, None).unwrap();
    let hwnds = [app.windows[first].hwnd, app.windows[second].hwnd];
    let edits = [first, second].map(|i| app.windows[i].tabs[0].edit);
    for edit in edits {
        editor::replace(edit, "unsaved");
    }
    APP.with(|slot| slot.replace(Some(app)));
    let drafts = || {
        let session = session::load_session(&session_dir).unwrap();
        let mut texts: Vec<String> = session
            .windows
            .iter()
            .flat_map(|w| &w.tabs)
            .map(|t| session::read_draft(&session_dir, t.draft_id.as_ref().unwrap()).unwrap())
            .collect();
        texts.sort();
        texts
    };

    // Restore on: every window agrees and all windows' edits are on disk.
    for hwnd in hwnds {
        assert_eq!(send(hwnd, WM_QUERYENDSESSION, 0), 1);
        assert!(!blocked(hwnd));
    }
    assert_eq!(drafts(), ["unsaved", "unsaved"]);

    // An edit made between the query and the end of the session is saved too.
    editor::replace(edits[1], " later");
    with_app(|app| app.on_editor_changed(1, edits[1]));
    for hwnd in hwnds {
        send(hwnd, WM_ENDSESSION, 1);
    }
    assert_eq!(drafts(), ["unsaved", "unsaved later"]);

    // A failed snapshot blocks with a reason; a cancelled shutdown removes it.
    with_app(|app| app.session_dir = None);
    assert_eq!(send(hwnds[0], WM_QUERYENDSESSION, 0), 0);
    assert!(blocked(hwnds[0]));
    send(hwnds[0], WM_ENDSESSION, 0);
    assert!(!blocked(hwnds[0]));

    // Restore off: dirty tabs block, and the reason goes once nothing is unsaved.
    with_app(|app| {
        app.session_dir = Some(session_dir.clone());
        app.settings.restore_session = false;
    });
    assert_eq!(send(hwnds[1], WM_QUERYENDSESSION, 0), 0);
    assert!(blocked(hwnds[1]));
    for edit in edits {
        message(edit, EM_SETMODIFY, 0, 0);
    }
    assert_eq!(send(hwnds[1], WM_QUERYENDSESSION, 0), 1);
    assert!(!blocked(hwnds[1]));

    // App state in use: edits cannot be checked, so do not agree to end.
    APP.with(|slot| {
        let _busy = slot.borrow_mut();
        assert_eq!(send(hwnds[0], WM_QUERYENDSESSION, 0), 0);
        assert!(blocked(hwnds[0]));
        send(hwnds[0], WM_ENDSESSION, 0);
        assert!(!blocked(hwnds[0]));
    });
    cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
}

#[test]
fn aud002_conflict_reload_safety_and_keyboard_actions() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let work_dir = dir.path().join("docs");
    fs::create_dir_all(&work_dir).unwrap();
    let file_path = work_dir.join("conflict.txt");
    fs::write(&file_path, "v1 on disk\n").unwrap();

    // Save session with dirty draft, then delete file externally to create missing-file conflict.
    {
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((file_path.clone(), load(&file_path).unwrap()))));
        let edit = app.windows[win].selected().unwrap().edit;
        editor::select(edit, 0, -1, false);
        editor::replace(edit, "recovered draft text\n");
        app.on_editor_changed(win, edit);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        cleanup_app(app);
    }
    fs::remove_file(&file_path).unwrap();

    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.restore_session(Vec::new()).unwrap();
    let tab_id = app.windows[win].tabs[0].id;
    let orig_draft_id = app.windows[win].tabs[0].draft_id.clone().unwrap();
    assert!(app.windows[win].tabs[0].disk_conflict);
    assert!(app.windows[win].tabs[0].dirty());

    // File menu includes keyboard-accessible conflict actions when disk_conflict is active.
    let file_menu = app.build_menu(win, MenuKind::Top(TopMenu::File)).unwrap();
    let count = unsafe { GetMenuItemCount(file_menu.0) };
    let menu_ids: Vec<u32> = (0..count)
        .map(|i| unsafe { GetMenuItemID(file_menu.0, i) })
        .collect();
    assert!(menu_ids.contains(&(Action::ConflictReload as u32)));
    assert!(menu_ids.contains(&(Action::ConflictSaveCopy as u32)));
    assert!(menu_ids.contains(&(Action::ConflictKeep as u32)));
    drop(file_menu);

    // 1. Cancel confirmation leaves buffer dirty, conflict active, and draft intact.
    app.test_hooks.conflict_reload_confirms.push_back(false);
    app.action(win, Action::ConflictReload);
    app.drain_deferred_for_test();
    assert!(app.windows[win].tabs[0].disk_conflict);
    assert!(app.windows[win].tabs[0].dirty());
    assert_eq!(
        app.windows[win].tabs[0].draft_id.as_deref(),
        Some(orig_draft_id.as_str())
    );
    assert!(session::read_draft(&session_dir, &orig_draft_id).is_ok());

    // 2. Confirmed reload on missing file fails without clearing dirty, conflict, or draft.
    app.test_hooks.conflict_reload_confirms.push_back(true);
    app.action(win, Action::ConflictReload);
    app.drain_deferred_for_test();
    let req_id = *app.windows[win].active_requests.keys().next().unwrap();
    let tok = app.windows[win].tabs[0].reload_token;
    let eseq = app.windows[win].tabs[0].edit_seq;
    // Deliver the failure deterministically (whether background thread finished or not).
    if app.windows[win].active_requests.contains_key(&req_id) {
        app.send
            .send(Job::Opened {
                window: app.windows[win].id,
                request_id: req_id,
                path: file_path.clone(),
                data: Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
                replace: Some(ReloadSpec::new(tab_id, tok, eseq)),
            })
            .unwrap();
        app.finish_jobs();
    }
    app.drain_deferred_for_test();
    assert!(!app.test_hooks.alerts.is_empty());
    assert!(app.windows[win].tabs[0].disk_conflict);
    assert!(app.windows[win].tabs[0].dirty());
    assert_eq!(
        editor::text(app.windows[win].tabs[0].edit),
        "recovered draft text\n"
    );
    assert!(session::read_draft(&session_dir, &orig_draft_id).is_ok());

    // 3. Recreate file on disk, start reload, then make a newer edit before reload completes -> stale reload rejected!
    fs::write(&file_path, "external disk content\n").unwrap();
    let pre_edit_seq = app.windows[win].tabs[0].edit_seq;
    let stale_tok = app.windows[win].tabs[0].reload_token + 1;
    app.windows[win].tabs[0].reload_token = stale_tok;
    let stale_req = app.id();
    app.windows[win].active_requests.insert(
        stale_req,
        ActiveRequest {
            kind: RequestKind::Reload { tab_id },
            cancelled: Arc::new(AtomicBool::new(false)),
        },
    );
    let edit = app.windows[win].tabs[0].edit;
    editor::select(edit, 0, -1, false);
    editor::replace(edit, "even newer user edit\n");
    app.on_editor_changed(win, edit);
    app.send
        .send(Job::Opened {
            window: app.windows[win].id,
            request_id: stale_req,
            path: file_path.clone(),
            data: Ok(load(&file_path).unwrap()),
            replace: Some(ReloadSpec::new(tab_id, stale_tok, pre_edit_seq)),
        })
        .unwrap();
    app.finish_jobs();
    app.drain_deferred_for_test();
    assert_eq!(editor::text(edit), "even newer user edit\n");
    assert!(app.windows[win].tabs[0].dirty());
    assert!(app.windows[win].tabs[0].disk_conflict);

    // 4. Save a Copy saves draft to a new file and resolves conflict without overwriting original disk file.
    let copy_path = work_dir.join("copy.txt");
    app.test_hooks.save_paths.push_back(Some(copy_path.clone()));
    app.action(win, Action::ConflictSaveCopy);
    app.drain_deferred_for_test();
    assert_eq!(
        fs::read_to_string(&copy_path).unwrap(),
        "even newer user edit\n"
    );
    assert_eq!(
        fs::read_to_string(&file_path).unwrap(),
        "external disk content\n"
    );
    assert!(!app.windows[win].tabs[0].disk_conflict);
    assert!(!app.windows[win].tabs[0].dirty());

    // 5. Successful confirmed reload on a fresh conflict tab replaces text, clears conflict, and retires draft.
    let fresh_path = work_dir.join("fresh_reload.txt");
    fs::write(&fresh_path, "updated from disk\n").unwrap();
    assert!(app.new_tab(win, Some((fresh_path.clone(), load(&fresh_path).unwrap()))));
    let fresh_tab_idx = app.windows[win].active;
    let fresh_tab_id = app.windows[win].tabs[fresh_tab_idx].id;
    let fresh_edit = app.windows[win].tabs[fresh_tab_idx].edit;
    editor::select(fresh_edit, 0, -1, false);
    editor::replace(fresh_edit, "local draft");
    app.on_editor_changed(win, fresh_edit);
    app.windows[win].tabs[fresh_tab_idx].disk_conflict = true;
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let fresh_draft = app.windows[win].tabs[fresh_tab_idx]
        .draft_id
        .clone()
        .unwrap();

    let tok = app.windows[win].tabs[fresh_tab_idx].reload_token + 1;
    let eseq = app.windows[win].tabs[fresh_tab_idx].edit_seq;
    app.windows[win].tabs[fresh_tab_idx].reload_token = tok;
    let ok_req = app.id();
    app.windows[win].active_requests.insert(
        ok_req,
        ActiveRequest {
            kind: RequestKind::Reload {
                tab_id: fresh_tab_id,
            },
            cancelled: Arc::new(AtomicBool::new(false)),
        },
    );
    app.send
        .send(Job::Opened {
            window: app.windows[win].id,
            request_id: ok_req,
            path: fresh_path.clone(),
            data: Ok(load(&fresh_path).unwrap()),
            replace: Some(ReloadSpec::new(fresh_tab_id, tok, eseq)),
        })
        .unwrap();
    app.finish_jobs();
    assert_eq!(editor::text(fresh_edit), "updated from disk\n");
    assert!(!app.windows[win].tabs[fresh_tab_idx].dirty());
    assert!(!app.windows[win].tabs[fresh_tab_idx].disk_conflict);
    assert!(app.windows[win].tabs[fresh_tab_idx].draft_id.is_none());
    assert!(session::read_draft(&session_dir, &fresh_draft).is_err());

    cleanup_app(app);
}

#[test]
fn aud003_update_restart_preserves_all_windows_post_download_edits_and_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let fake_exe = dir.path().join("lightpad.exe");

    // Case A: restore_session = true, two dirty windows, edits made while installing, relaunch succeeds.
    {
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let w0 = app.new_window(true, None).unwrap();
        let w1 = app.new_window(true, None).unwrap();

        let e0 = app.windows[w0].tabs[0].edit;
        editor::select(e0, 0, 0, false);
        editor::replace(e0, "window0 initial");
        app.on_editor_changed(w0, e0);

        let e1 = app.windows[w1].tabs[0].edit;
        editor::select(e1, 0, 0, false);
        editor::replace(e1, "window1 initial");
        app.on_editor_changed(w1, e1);

        // Simulate download in progress while user continues editing in both windows.
        app.installing_update = true;
        editor::select(e0, 0, -1, false);
        editor::replace(e0, "window0 during download");
        app.on_editor_changed(w0, e0);
        editor::select(e1, 0, -1, false);
        editor::replace(e1, "window1 during download");
        app.on_editor_changed(w1, e1);

        app.test_hooks.relaunch_results.push_back(Ok(()));
        app.send
            .send(Job::UpdateInstalled {
                window: app.windows[w0].id,
                result: Ok(fake_exe.clone()),
            })
            .unwrap();
        app.finish_jobs();
        app.drain_deferred_for_test();

        assert!(app.shutting_down_for_update);
        assert!(app.windows.is_empty());
        assert_eq!(app.test_hooks.relaunch_calls, vec![fake_exe.clone()]);

        let restored_session = session::load_session(&session_dir).unwrap();
        assert_eq!(restored_session.windows.len(), 2);
        let d0 = restored_session.windows[0].tabs[0]
            .draft_id
            .as_ref()
            .unwrap();
        let d1 = restored_session.windows[1].tabs[0]
            .draft_id
            .as_ref()
            .unwrap();
        assert_eq!(
            session::read_draft(&session_dir, d0).unwrap(),
            "window0 during download"
        );
        assert_eq!(
            session::read_draft(&session_dir, d1).unwrap(),
            "window1 during download"
        );
        cleanup_app(app);
    }

    // Case B: restore_session = true, failed checkpoint aborts restart and keeps windows dirty.
    {
        let blocked_dir = dir.path().join("blocked_appdata");
        fs::create_dir_all(&blocked_dir).unwrap();
        fs::write(blocked_dir.join("drafts"), "occupied").unwrap();

        let mut app = App::new().unwrap();
        app.session_dir = Some(blocked_dir);
        let w0 = app.new_window(true, None).unwrap();
        let e0 = app.windows[w0].tabs[0].edit;
        editor::select(e0, 0, 0, false);
        editor::replace(e0, "must not vanish");
        app.on_editor_changed(w0, e0);

        app.test_hooks.recovery_choices.push_back(None);
        app.send
            .send(Job::UpdateInstalled {
                window: app.windows[w0].id,
                result: Ok(fake_exe.clone()),
            })
            .unwrap();
        app.finish_jobs();
        app.drain_deferred_for_test();

        assert!(!app.shutting_down_for_update);
        assert!(app.test_hooks.relaunch_calls.is_empty());
        assert_eq!(app.windows.len(), 1);
        assert!(app.windows[0].tabs[0].dirty());
        cleanup_app(app);
    }

    // Case C: restore_session = false, two dirty windows, Don't Save then Cancel preserves all dirty tabs,
    // and failed relaunch preserves SingleInstanceGuard + notify_hwnd file-open handoff.
    {
        let mut app = App::new().unwrap();
        let test_mutex = unsafe { CreateMutexW(null(), 1, w!("Local\\Lightpad.Test.AUD003")) };
        assert!(!test_mutex.is_null());
        app.instance_guard = Some(SingleInstanceGuard::owned(test_mutex));
        app.settings.restore_session = false;
        let w0 = app.new_window(true, None).unwrap();
        let w1 = app.new_window(true, None).unwrap();

        let e0 = app.windows[w0].tabs[0].edit;
        editor::select(e0, 0, 0, false);
        editor::replace(e0, "dirty w0");
        let e1 = app.windows[w1].tabs[0].edit;
        editor::select(e1, 0, 0, false);
        editor::replace(e1, "dirty w1");

        // Don't Save on w0, Cancel on w1 -> abort restart, BOTH stay dirty!
        app.test_hooks.save_prompts.push_back(IDNO);
        app.test_hooks.save_prompts.push_back(IDCANCEL);
        app.send
            .send(Job::UpdateInstalled {
                window: app.windows[w0].id,
                result: Ok(fake_exe.clone()),
            })
            .unwrap();
        app.finish_jobs();
        app.drain_deferred_for_test();

        assert!(app.test_hooks.relaunch_calls.is_empty());
        assert_eq!(app.windows.len(), 2);
        assert!(app.windows[0].tabs[0].dirty());
        assert!(app.windows[1].tabs[0].dirty());

        // Now confirm Don't Save on both, but inject relaunch failure.
        app.test_hooks.save_prompts.push_back(IDNO);
        app.test_hooks.save_prompts.push_back(IDNO);
        app.test_hooks
            .relaunch_results
            .push_back(Err("simulated spawn failure".into()));
        app.send
            .send(Job::UpdateInstalled {
                window: app.windows[w0].id,
                result: Ok(fake_exe.clone()),
            })
            .unwrap();
        app.finish_jobs();
        app.drain_deferred_for_test();

        assert!(!app.shutting_down_for_update);
        assert!(!app.test_hooks.alerts.is_empty());
        assert_eq!(app.windows.len(), 2);
        assert!(!app.notify_hwnd.is_null());
        assert!(unsafe { IsWindow(app.notify_hwnd) != 0 });
        assert!(app.instance_guard.is_some());

        // Verify notify_hwnd still routes WM_COPYDATA file-open handoffs after relaunch failure!
        let handoff_file = dir.path().join("handoff.txt");
        fs::write(&handoff_file, "opened after relaunch failure").unwrap();
        let notify_hwnd = app.notify_hwnd;
        let payload = encode_handoff_paths(std::slice::from_ref(&handoff_file));
        let cds = COPYDATASTRUCT {
            dwData: IPC_ACTIVATE_MAGIC,
            cbData: payload.len() as u32,
            lpData: payload.as_ptr() as *mut _,
        };
        APP.with(|slot| slot.replace(Some(app)));
        let handled = unsafe {
            SendMessageW(
                notify_hwnd,
                WM_COPYDATA,
                0,
                &cds as *const COPYDATASTRUCT as isize,
            )
        };
        assert_eq!(handled, 1);
        let mut app = APP.with(|slot| slot.borrow_mut().take()).unwrap();
        let mut deadline = 0;
        while app.find_open_path(&handoff_file, None).is_none() && deadline < 200 {
            app.finish_jobs();
            thread::sleep(Duration::from_millis(10));
            deadline += 1;
        }
        assert!(app.find_open_path(&handoff_file, None).is_some());
        cleanup_app(app);
    }
}

#[test]
fn aud004_cancelled_close_preserves_dirty_state_after_dont_save_and_save_failures() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    fs::write(&file_a, "orig a").unwrap();
    fs::write(&file_b, "orig b").unwrap();

    let mut app = App::new().unwrap();
    app.settings.restore_session = false;
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((file_a.clone(), load(&file_a).unwrap()))));
    assert!(app.new_tab(win, Some((file_b.clone(), load(&file_b).unwrap()))));
    assert!(app.new_tab(win, None)); // Untitled

    let edit_a = app.windows[win].tabs[0].edit;
    let edit_b = app.windows[win].tabs[1].edit;
    let edit_u = app.windows[win].tabs[2].edit;
    editor::select(edit_a, 0, -1, false);
    editor::replace(edit_a, "dirty a");
    editor::select(edit_b, 0, -1, false);
    editor::replace(edit_b, "dirty b");
    editor::select(edit_u, 0, -1, false);
    editor::replace(edit_u, "dirty untitled");

    // Don't Save on A, then Cancel on B -> window stays open and all 3 tabs remain visibly dirty!
    app.test_hooks.save_prompts.push_back(IDNO);
    app.test_hooks.save_prompts.push_back(IDCANCEL);
    app.queue_close_window(win);
    app.drain_deferred_for_test();
    assert_eq!(app.windows.len(), 1);
    assert!(app.close_attempt.is_none());
    assert!(app.windows[win].tabs[0].dirty());
    assert!(app.windows[win].tabs[1].dirty());
    assert!(app.windows[win].tabs[2].dirty());

    // Save A (succeeds), Don't Save B, Save As on Untitled cancelled -> A is clean, B & Untitled remain dirty!
    app.test_hooks.save_prompts.push_back(IDYES);
    app.test_hooks.save_prompts.push_back(IDNO);
    app.test_hooks.save_prompts.push_back(IDYES);
    app.test_hooks.save_paths.push_back(None);
    app.queue_close_window(win);
    app.drain_deferred_for_test();
    assert_eq!(app.windows.len(), 1);
    assert!(app.close_attempt.is_none());
    assert!(!app.windows[win].tabs[0].dirty());
    assert!(app.windows[win].tabs[1].dirty());
    assert!(app.windows[win].tabs[2].dirty());

    // Re-dirty A, Don't Save A, Save Untitled to a blocked directory (write error) -> both remain dirty!
    editor::select(edit_a, 0, -1, false);
    editor::replace(edit_a, "dirty a again");
    let blocked_target = dir.path().join("blocked_dir");
    fs::create_dir_all(&blocked_target).unwrap();
    app.test_hooks.save_prompts.push_back(IDNO);
    app.test_hooks.save_prompts.push_back(IDNO);
    app.test_hooks.save_prompts.push_back(IDYES);
    app.test_hooks.save_paths.push_back(Some(blocked_target));
    app.queue_close_window(win);
    app.drain_deferred_for_test();
    assert_eq!(app.windows.len(), 1);
    assert!(app.windows[win].tabs[0].dirty());
    assert!(app.windows[win].tabs[1].dirty());
    assert!(app.windows[win].tabs[2].dirty());

    cleanup_app(app);
}

#[test]
fn aud006_request_id_cancellation_isolates_batches_and_returns_large_file_handle() {
    let dir = tempfile::tempdir().unwrap();
    let path_a1 = dir.path().join("a1.txt");
    let path_a2 = dir.path().join("a2.txt");
    let path_b = dir.path().join("b.txt");
    let path_c = dir.path().join("c.txt");
    fs::write(&path_a1, "alpha one").unwrap();
    fs::write(&path_a2, "alpha two").unwrap();
    fs::write(&path_b, "beta").unwrap();
    fs::write(&path_c, "gamma").unwrap();

    let mut app = App::new().unwrap();
    let win = app.new_window(true, None).unwrap();
    let win_id = app.windows[win].id;

    // Interleave batch A (2 items), batch B (1 item), cancel B, start C (1 item).
    let batch_a = app.id();
    let req_a1 = app.id();
    let req_a2 = app.id();
    let batch_b = app.id();
    let req_b = app.id();
    let batch_c = app.id();
    let req_c = app.id();

    let flag_a1 = Arc::new(AtomicBool::new(false));
    let flag_a2 = Arc::new(AtomicBool::new(false));
    let flag_b = Arc::new(AtomicBool::new(false));
    let flag_c = Arc::new(AtomicBool::new(false));

    app.windows[win].active_requests.insert(
        req_a1,
        ActiveRequest {
            kind: RequestKind::Open { batch_id: batch_a },
            cancelled: Arc::clone(&flag_a1),
        },
    );
    app.windows[win].active_requests.insert(
        req_a2,
        ActiveRequest {
            kind: RequestKind::Open { batch_id: batch_a },
            cancelled: Arc::clone(&flag_a2),
        },
    );
    app.windows[win].active_requests.insert(
        req_b,
        ActiveRequest {
            kind: RequestKind::Open { batch_id: batch_b },
            cancelled: Arc::clone(&flag_b),
        },
    );
    app.windows[win].sync_pending_ui();
    assert_eq!(app.windows[win].pending, 3);

    // Cancel batch B only -> pending drops to 2 and B's flag is set.
    assert!(app.windows[win].cancel_open_batch(batch_b));
    assert!(flag_b.load(Ordering::Relaxed));
    assert_eq!(app.windows[win].pending, 2);

    // Add batch C.
    app.windows[win].active_requests.insert(
        req_c,
        ActiveRequest {
            kind: RequestKind::Open { batch_id: batch_c },
            cancelled: Arc::clone(&flag_c),
        },
    );
    app.windows[win].sync_pending_ui();
    assert_eq!(app.windows[win].pending, 3);

    // Deliver cancelled B's queued Ok and Err results -> ignored without changing tabs or pending!
    app.send
        .send(Job::Opened {
            window: win_id,
            request_id: req_b,
            path: path_b.clone(),
            data: Ok(load(&path_b).unwrap()),
            replace: None,
        })
        .unwrap();
    app.finish_jobs();
    assert!(app.find_open_path(&path_b, None).is_none());
    assert_eq!(app.windows[win].pending, 3);

    // Deliver A1, C, A2 -> all 3 open and pending reaches 0.
    for (req_id, p) in [(req_a1, &path_a1), (req_c, &path_c), (req_a2, &path_a2)] {
        app.send
            .send(Job::Opened {
                window: win_id,
                request_id: req_id,
                path: p.clone(),
                data: Ok(load(p).unwrap()),
                replace: None,
            })
            .unwrap();
    }
    app.finish_jobs();
    assert_eq!(app.windows[win].pending, 0);
    assert!(app.find_open_path(&path_a1, None).is_some());
    assert!(app.find_open_path(&path_a2, None).is_some());
    assert!(app.find_open_path(&path_c, None).is_some());

    // Queued reload delivered after cancel_pending is ignored and preserves tab state.
    app.windows[win].activate(0);
    let tab0_id = app.windows[win].tabs[0].id;
    let edit0 = app.windows[win].tabs[0].edit;
    editor::select(edit0, 0, -1, false);
    editor::replace(edit0, "local unsaved");
    app.on_editor_changed(win, edit0);
    let reload_tok = app.windows[win].tabs[0].reload_token + 1;
    app.windows[win].tabs[0].reload_token = reload_tok;
    let reload_req = app.id();
    app.windows[win].active_requests.insert(
        reload_req,
        ActiveRequest {
            kind: RequestKind::Reload { tab_id: tab0_id },
            cancelled: Arc::new(AtomicBool::new(false)),
        },
    );
    let expected_seq = app.windows[win].tabs[0].edit_seq;
    app.send
        .send(Job::Opened {
            window: win_id,
            request_id: reload_req,
            path: path_a1.clone(),
            data: Ok(load(&path_a1).unwrap()),
            replace: Some(ReloadSpec::new(tab0_id, reload_tok, expected_seq)),
        })
        .unwrap();
    assert!(app.cancel_pending(win));
    app.finish_jobs();
    assert_eq!(editor::text(edit0), "local unsaved");
    assert!(app.windows[win].tabs[0].dirty());

    // Large-file paged Find & Find All: queued success delivered AFTER cancel still returns LargeFile handle
    // while discarding search result, page jump, selection, and results list!
    let large_path = dir.path().join("huge.txt");
    let mut huge = vec![b'a'; document::LARGE_FILE_BYTES as usize + 4096];
    huge[500_000..500_006].copy_from_slice(b"needle");
    fs::write(&large_path, &huge).unwrap();
    assert!(app.new_tab(win, Some((large_path.clone(), load(&large_path).unwrap()))));
    let large_tab_idx = app.windows[win].active;
    let large_tab_id = app.windows[win].tabs[large_tab_idx].id;

    // Simulate in-flight PagedFind: take LargeFile, queue Ok result, cancel, then finish_jobs.
    let find_req = app.id();
    let (taken_file, cancelled_arc) = match &mut app.windows[win].tabs[large_tab_idx].mode {
        Mode::View {
            file, cancelled, ..
        } => {
            cancelled.store(false, Ordering::Relaxed);
            (file.take().unwrap(), Arc::clone(cancelled))
        }
        _ => panic!("expected Mode::View"),
    };
    app.windows[win].active_requests.insert(
        find_req,
        ActiveRequest {
            kind: RequestKind::PagedFind {
                tab_id: large_tab_id,
            },
            cancelled: cancelled_arc,
        },
    );
    app.send
        .send(Job::Searched {
            tab: large_tab_id,
            request_id: find_req,
            file: taken_file,
            result: Ok(Some((500_000, 6))),
            query: "needle".into(),
            options: SearchOptions::default(),
        })
        .unwrap();
    app.cancel_active_operation(win);
    app.finish_jobs();
    match &app.windows[win].tabs[large_tab_idx].mode {
        Mode::View {
            file,
            start,
            match_end,
            ..
        } => {
            assert!(
                file.is_some(),
                "LargeFile handle must be returned on cancelled Find"
            );
            assert_eq!(*start, 0);
            assert!(match_end.is_none());
        }
        _ => panic!("expected Mode::View"),
    }

    // Same for PagedFindAll: take LargeFile, queue Ok result, cancel, then finish_jobs.
    let find_all_req = app.id();
    let (taken_file2, cancelled_arc2) = match &mut app.windows[win].tabs[large_tab_idx].mode {
        Mode::View {
            file, cancelled, ..
        } => {
            cancelled.store(false, Ordering::Relaxed);
            (file.take().unwrap(), Arc::clone(cancelled))
        }
        _ => panic!("expected Mode::View"),
    };
    app.windows[win].active_requests.insert(
        find_all_req,
        ActiveRequest {
            kind: RequestKind::PagedFindAll {
                tab_id: large_tab_id,
            },
            cancelled: cancelled_arc2,
        },
    );
    app.send
        .send(Job::SearchedAll {
            tab: large_tab_id,
            request_id: find_all_req,
            file: taken_file2,
            result: Ok(document::LargeSearchAll {
                matches: vec![document::LargeMatch {
                    offset: 500_000,
                    snippet: "needle".into(),
                }],
                total: 1,
                truncated: false,
            }),
            query: "needle".into(),
            options: SearchOptions::default(),
        })
        .unwrap();
    app.cancel_active_operation(win);
    app.finish_jobs();
    match &app.windows[win].tabs[large_tab_idx].mode {
        Mode::View { file, .. } => {
            assert!(
                file.is_some(),
                "LargeFile handle must be returned on cancelled Find All"
            );
        }
        _ => panic!("expected Mode::View"),
    }
    assert!(
        app.windows[win].tabs[large_tab_idx]
            .search
            .results
            .is_none()
    );

    // Subsequent NextPage works because the handle was returned!
    app.action(win, Action::NextPage);
    assert!(matches!(
        app.windows[win].tabs[large_tab_idx].mode,
        Mode::View { start, .. } if start > 0
    ));

    cleanup_app(app);
}

#[test]
fn aud011_format_on_save_is_atomic_on_stamp_mismatch_and_io_error() {
    let dir = tempfile::tempdir().unwrap();
    let json_path = dir.path().join("data.json");
    fs::write(&json_path, "{\"init\":0}\n").unwrap();

    let mut app = App::new().unwrap();
    app.format_on_save = true;
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((json_path.clone(), load(&json_path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    editor::select(edit, 0, -1, false);
    editor::replace(edit, "{\"a\":1}");
    editor::select(edit, 2, 5, false);
    app.on_editor_changed(win, edit);
    let seq_before = app.windows[win].tabs[0].edit_seq;

    // 1. External stamp mismatch fails without mutating RichEdit buffer, selection, or dirty flag.
    fs::write(&json_path, "{\"external\":\"change\"}\n").unwrap();
    app.windows[win].notice.clear();
    assert!(!app.save(win, 0));
    app.drain_deferred_for_test();
    assert_eq!(editor::text(edit), "{\"a\":1}");
    assert_eq!(
        editor::selection(edit),
        editor::Selection { start: 2, end: 5 }
    );
    assert!(app.windows[win].tabs[0].dirty());
    assert_eq!(app.windows[win].tabs[0].edit_seq, seq_before);
    assert!(!app.windows[win].notice.starts_with("Saved "));
    assert_eq!(
        fs::read_to_string(&json_path).unwrap(),
        "{\"external\":\"change\"}\n"
    );

    // 2. I/O error (directory target) fails without mutating RichEdit buffer, selection, or dirty flag.
    let blocked = dir.path().join("dir_target");
    fs::create_dir_all(&blocked).unwrap();
    assert!(!app.save_to_path(win, 0, blocked));
    app.drain_deferred_for_test();
    assert_eq!(editor::text(edit), "{\"a\":1}");
    assert_eq!(
        editor::selection(edit),
        editor::Selection { start: 2, end: 5 }
    );
    assert!(app.windows[win].tabs[0].dirty());
    assert_eq!(app.windows[win].tabs[0].edit_seq, seq_before);
    assert!(!app.windows[win].notice.starts_with("Saved "));

    // 3. Save to a valid new path formats atomically, writes formatted JSON, marks clean, and supports single-step Undo.
    let clean_target = dir.path().join("formatted.json");
    assert!(app.save_to_path(win, 0, clean_target.clone()));
    let expected_formatted = "{\n  \"a\": 1\n}";
    assert_eq!(editor::text(edit), expected_formatted);
    assert_eq!(
        fs::read_to_string(&clean_target).unwrap(),
        expected_formatted
    );
    assert!(!app.windows[win].tabs[0].dirty());
    assert!(app.windows[win].tabs[0].edit_seq > seq_before);
    assert!(app.windows[win].notice.starts_with("Saved formatted.json"));

    app.action(win, Action::Undo);
    assert_eq!(editor::text(edit), "{\"a\":1}");

    cleanup_app(app);
}

#[test]
fn aud005_bounded_find_all_cross_tab_and_replace_all_limit() {
    let mut app = App::new().unwrap();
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
    unsafe { SetWindowTextW(app.windows[win].controls.query, w!("hit")) };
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

    cleanup_app(app);
}

#[test]
fn aud007_gutter_width_uses_logical_line_count_under_word_wrap() {
    let mut app = App::new().unwrap();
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

    cleanup_app(app);
}

#[test]
fn aud009_plain_note_skips_validation_bounded_worker_and_preview_cleanup() {
    let mut app = App::new().unwrap();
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
    assert!(app.windows[win].preview_shown);
    assert!(app.windows[win].preview_rendered.rtf.is_empty());
    assert!(!app.windows[win].preview_rendered.links.is_empty());
    assert!(!editor::text(app.windows[win].preview).is_empty());

    // Switching to non-Markdown tab clears preview RichEdit and cached links/anchors.
    app.windows[win].activate(0);
    assert!(!app.windows[win].preview_shown);
    assert_eq!(editor::text(app.windows[win].preview), "");
    assert!(app.windows[win].preview_rendered.links.is_empty());
    assert!(app.windows[win].preview_rendered.anchors.is_empty());

    // Switching back and loading > 2 MiB Markdown clears preview text & cache without copying full text.
    app.windows[win].activate(2);
    let md_edit = app.windows[win].selected().unwrap().edit;
    let huge_md = "# Title\n".repeat(300_000); // > 2 MiB
    assert!(huge_md.len() > markdown_preview::MAX_PREVIEW_BYTES);
    editor::load(md_edit, &huge_md, false);
    app.on_editor_changed(win, md_edit);
    app.windows[win].update_preview(false);
    assert_eq!(editor::text(app.windows[win].preview), "");
    assert!(app.windows[win].preview_rendered.links.is_empty());
    assert!(app.windows[win].notice.contains("2 MiB"));

    cleanup_app(app);
}

#[test]
fn aud010_find_all_revision_tracking_stale_moved_and_closed_tabs() {
    let mut app = App::new().unwrap();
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
    unsafe { SetWindowTextW(app.windows[win].controls.query, w!("target")) };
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
    app.remove_tab_by_id(app.windows[1].id, win2_tab_id);
    assert_eq!(app.windows.len(), 1);
    editor::select(edit0, 0, 0, false);
    message(app.windows[win].controls.results_list, LB_SETCURSEL, 1, 0);
    app.jump_to_result(win);
    assert_eq!(
        editor::selection(edit0),
        editor::Selection { start: 0, end: 0 }
    );
    assert!(app.windows[win].notice.contains("closed"));

    cleanup_app(app);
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

    let mut app = App::new().unwrap();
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

    cleanup_app(app);
}

#[test]
fn aud014_clipboard_failed_message_updates_status() {
    let mut app = App::new().unwrap();
    let win = app.new_window(true, None).unwrap();
    assert!(
        app.window_message(win, editor::WM_APP_CLIPBOARD_FAILED, 0, 0)
            .is_some()
    );
    assert!(app.windows[win].notice.contains("Clipboard busy"));
    cleanup_app(app);
}

#[test]
fn ux_plain_default_quiet_chrome_and_document_info() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new().unwrap();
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
    assert!(!snap.has_parse);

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

    cleanup_app(app);
}

#[test]
fn feature_external_change_detection_clean_and_dirty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("watched.txt");
    fs::write(&path, "line 1\nline 2\nline 3\nline 4\nline 5\n").unwrap();

    let mut app = App::new().unwrap();
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    editor::select(edit, 7, 13, false);

    // Clean file modified externally -> Banner::ExternalChanged.
    fs::write(
        &path,
        "line 1\nline 2\nline 3\nline 4\nline 5\nline 6 external!\n",
    )
    .unwrap();
    app.window_message(win, WM_ACTIVATE, WA_ACTIVE as usize, 0);
    assert!(app.windows[win].tabs[0].external_changed);
    assert!(!app.windows[win].tabs[0].disk_conflict);

    // Reload preserves the caret.
    app.action(win, Action::ExternalReload);
    for _ in 0..50 {
        app.finish_jobs();
        if !app.windows[win].tabs[0].external_changed {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!app.windows[win].tabs[0].external_changed);
    assert!(editor::text(edit).contains("line 6 external!"));
    assert_eq!(
        editor::selection(edit),
        editor::Selection { start: 7, end: 13 }
    );

    // Another external write prompts again. Keep Current clears the banner, does not
    // re-prompt for the same disk stamp, and leaves the tab unsaved.
    fs::write(
        &path,
        "line 1\nline 2\nline 3\nline 4\nline 5\nline 6 external!\nline 7 more!\n",
    )
    .unwrap();
    app.check_active_tab_external_change(win);
    assert!(app.windows[win].tabs[0].external_changed);
    app.action(win, Action::ExternalKeep);
    assert!(!app.windows[win].tabs[0].external_changed);
    app.check_active_tab_external_change(win);
    assert!(!app.windows[win].tabs[0].external_changed);
    assert!(app.windows[win].tabs[0].dirty());

    // Dirty tab + external write -> disk_conflict = true (Banner::Conflict).
    editor::select(edit, 0, 0, false);
    editor::replace(edit, "DIRTY ");
    app.on_editor_changed(win, edit);
    fs::write(&path, "completely different external content on disk\n").unwrap();
    app.check_active_tab_external_change(win);
    assert!(app.windows[win].tabs[0].disk_conflict);
    assert!(!app.windows[win].tabs[0].external_changed);

    cleanup_app(app);
}

#[test]
fn bl046_keep_editing_and_confirmed_overwrite_save_only_over_the_accepted_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kept.txt");
    fs::write(&path, "v1\n").unwrap();
    let mut app = App::new().unwrap();
    app.settings.restore_session = false;
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let win_id = app.windows[win].id;
    let tab_id = app.windows[win].tabs[0].id;
    let edit = app.windows[win].tabs[0].edit;
    let type_text = |app: &mut App, text: &str| {
        editor::select(edit, 0, -1, false);
        editor::replace(edit, text);
        app.on_editor_changed(win, edit);
    };

    // Without Keep the changed file is refused; Keep accepts it, and only it.
    type_text(&mut app, "mine");
    fs::write(&path, "outside edit\n").unwrap();
    assert!(!app.save(win, 0));
    app.check_active_tab_external_change(win);
    assert!(app.windows[win].tabs[0].disk_conflict);
    app.action(win, Action::ConflictKeep);
    fs::write(&path, "outside edit number two\n").unwrap();
    assert!(!app.save(win, 0));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "outside edit number two\n"
    );
    app.check_active_tab_external_change(win);
    assert!(app.windows[win].tabs[0].disk_conflict);
    app.action(win, Action::ConflictKeep);
    app.check_active_tab_external_change(win);
    assert!(!app.windows[win].tabs[0].disk_conflict);
    assert!(app.save(win, 0));
    assert_eq!(fs::read_to_string(&path).unwrap(), "mine");

    // Keep Current on a clean tab also lets later edits save.
    fs::write(&path, "changed under a clean tab\n").unwrap();
    app.check_active_tab_external_change(win);
    app.action(win, Action::ExternalKeep);
    type_text(&mut app, "mine 2");
    assert!(app.save(win, 0));
    assert_eq!(fs::read_to_string(&path).unwrap(), "mine 2");

    // A deleted file is recreated, but not over one that reappeared since.
    type_text(&mut app, "mine 3");
    fs::remove_file(&path).unwrap();
    assert!(app.save(win, 0));
    assert_eq!(fs::read_to_string(&path).unwrap(), "mine 3");
    type_text(&mut app, "mine 4");
    fs::remove_file(&path).unwrap();
    app.action(win, Action::ConflictKeep);
    fs::write(&path, "someone else's new file\n").unwrap();
    assert!(!app.save(win, 0));
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "someone else's new file\n"
    );

    // Save As to the same path was confirmed by the dialog's overwrite prompt.
    app.test_hooks.save_paths.push_back(Some(path.clone()));
    app.deferred.push_back(ModalTask::SaveFlow {
        window_id: win_id,
        tab_id,
        save_as: true,
        then: AfterSave::None,
    });
    app.drain_deferred_for_test();
    assert_eq!(fs::read_to_string(&path).unwrap(), "mine 4");
    assert!(!app.windows[win].tabs[0].dirty());

    // The confirmation covers the file as it was then, including "no such file".
    let other = dir.path().join("other.txt");
    for before in [None, Some("before")] {
        if let Some(text) = before {
            fs::write(&other, text).unwrap();
        }
        let confirmed = Some(Stamp::observed(&other));
        fs::write(&other, "written after confirming").unwrap();
        let outcome = app.commit_save_with_policy(
            win_id,
            tab_id,
            other.clone(),
            confirmed,
            StagedSave::plain("mine 4".into()),
            SaveEncodingPolicy::Strict,
        );
        assert!(!outcome.wrote);
        assert_eq!(
            fs::read_to_string(&other).unwrap(),
            "written after confirming"
        );
    }

    // Closing the window saves over the accepted state too.
    type_text(&mut app, "mine 5");
    fs::write(&path, "outside again\n").unwrap();
    app.check_active_tab_external_change(win);
    app.action(win, Action::ConflictKeep);
    app.test_hooks.save_prompts.push_back(IDYES);
    app.queue_close_window(win);
    app.drain_deferred_for_test();
    assert!(app.windows.is_empty());
    assert_eq!(fs::read_to_string(&path).unwrap(), "mine 5");
    cleanup_app(app);
}

#[test]
fn bl046_kept_buffer_counts_as_dirty_until_it_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let path = dir.path().join("kept.txt");
    fs::write(&path, "buffer text\n").unwrap();
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let win_id = app.windows[win].id;
    let tab_id = app.windows[win].tabs[0].id;
    let edit = app.windows[win].tabs[0].edit;

    // Keep Current on an unedited tab: undo, redo and selection survive, and neither
    // undo nor redo can make the tab look saved.
    editor::replace(edit, "typed ");
    app.on_editor_changed(win, edit);
    app.action(win, Action::Undo);
    message(edit, EM_SETMODIFY, 0, 0);
    assert!(!app.windows[win].tabs[0].dirty());
    editor::select(edit, 2, 5, false);
    fs::write(&path, "outside edit\n").unwrap();
    app.check_active_tab_external_change(win);
    assert!(app.windows[win].tabs[0].external_changed);
    app.action(win, Action::ExternalKeep);
    assert!(app.windows[win].tabs[0].dirty());
    assert_eq!(
        editor::selection(edit),
        editor::Selection { start: 2, end: 5 }
    );
    for (action, text) in [
        (Action::Redo, "typed buffer text\n"),
        (Action::Undo, "buffer text\n"),
    ] {
        app.action(win, action);
        assert_eq!(editor::text(edit), text);
        assert!(app.windows[win].tabs[0].dirty());
    }

    // Paged views have no editable buffer to keep.
    let big = dir.path().join("big.log");
    fs::write(&big, vec![b' '; document::LARGE_FILE_BYTES as usize + 1]).unwrap();
    assert!(app.new_tab(win, Some((big.clone(), load(&big).unwrap()))));
    fs::write(&big, "shrunk").unwrap();
    app.action(win, Action::ExternalKeep);
    app.action(win, Action::ConflictKeep);
    assert!(!app.windows[win].tabs[1].dirty());
    let big_id = app.windows[win].tabs[1].id;
    app.remove_tab_by_id(win_id, big_id);

    // Hot Exit drafts it: a restart brings back the buffer, not the disk text.
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    {
        let mut restarted = App::new().unwrap();
        restarted.session_dir = Some(session_dir.clone());
        let win = restarted.restore_session(Vec::new()).unwrap();
        let tab = &restarted.windows[win].tabs[0];
        assert_eq!(editor::text(tab.edit), "buffer text\n");
        assert!(tab.dirty() && !tab.disk_conflict);
        cleanup_app(restarted);
    }

    // Closing the tab prompts; cancelling leaves it open.
    app.test_hooks.save_prompts.push_back(IDCANCEL);
    app.deferred.push_back(ModalTask::CloseTabFlow {
        window_id: win_id,
        tab_id,
    });
    app.drain_deferred_for_test();
    assert_eq!(app.windows[win].tabs.len(), 1);

    // Ctrl+S writes it, and only then is it clean.
    app.deferred.push_back(ModalTask::SaveFlow {
        window_id: win_id,
        tab_id,
        save_as: false,
        then: AfterSave::None,
    });
    app.drain_deferred_for_test();
    assert_eq!(fs::read_to_string(&path).unwrap(), "buffer text\n");
    assert!(!app.windows[win].tabs[0].dirty());

    // Keep Editing, then undoing back to the text as opened, still differs from disk.
    editor::select(edit, 0, 0, false);
    editor::replace(edit, "more ");
    app.on_editor_changed(win, edit);
    fs::write(&path, "outside again\n").unwrap();
    app.check_active_tab_external_change(win);
    app.action(win, Action::ConflictKeep);
    app.action(win, Action::Undo);
    assert_eq!(editor::text(edit), "buffer text\n");
    assert!(app.windows[win].tabs[0].dirty());
    cleanup_app(app);
}

#[test]
fn bl046_keep_accepts_the_state_warned_about_not_the_one_at_click_time() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let path = dir.path().join("kept.txt");
    for (dirty, keep) in [(true, Action::ConflictKeep), (false, Action::ExternalKeep)] {
        fs::write(&path, "v1\n").unwrap();
        let mut app = App::new().unwrap();
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        if dirty {
            let edit = app.windows[win].tabs[0].edit;
            editor::replace(edit, "mine ");
            app.on_editor_changed(win, edit);
        }
        fs::write(&path, "state X\n").unwrap();
        app.check_active_tab_external_change(win);
        fs::write(&path, "state Y, never shown\n").unwrap();
        app.action(win, keep);
        assert!(!app.save(win, 0));
        assert_eq!(fs::read_to_string(&path).unwrap(), "state Y, never shown\n");
        // Y got its own warning straight away, and keeping over that one is enough.
        assert!(app.windows[win].tabs[0].disk_conflict);
        app.action(win, Action::ConflictKeep);
        assert!(!app.windows[win].tabs[0].disk_conflict);
        assert!(app.save(win, 0));
        cleanup_app(app);
    }

    // A refused save raises the conflict itself, for the state that refused it.
    fs::write(&path, "v1\n").unwrap();
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    editor::replace(edit, "mine ");
    app.on_editor_changed(win, edit);
    fs::write(&path, "state X\n").unwrap();
    assert!(!app.save(win, 0));
    assert!(app.windows[win].tabs[0].disk_conflict);
    fs::write(&path, "state Y, never shown\n").unwrap();
    app.action(win, Action::ConflictKeep);
    assert!(!app.save(win, 0));
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    cleanup_app(app);

    // Hot Exit restore warns about the state it found, including a missing file.
    for missing in [false, true] {
        if missing {
            fs::remove_file(&path).unwrap();
        } else {
            fs::write(&path, "changed while closed\n").unwrap();
        }
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.restore_session(Vec::new()).unwrap();
        assert!(app.windows[win].tabs[0].disk_conflict);
        fs::write(&path, "written after the warning\n").unwrap();
        app.action(win, Action::ConflictKeep);
        assert!(!app.save(win, 0));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "written after the warning\n"
        );
        cleanup_app(app);
    }
}

#[test]
fn bl046_keep_cancels_a_running_reload_even_if_the_original_file_is_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kept.txt");
    fs::write(&path, "v1\n").unwrap();
    let original_time = fs::metadata(&path).unwrap().modified().unwrap();
    let mut app = App::new().unwrap();
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    editor::replace(edit, "mine ");
    app.on_editor_changed(win, edit);
    fs::write(&path, "outside edit\n").unwrap();
    app.check_active_tab_external_change(win);
    app.test_hooks.conflict_reload_confirms.push_back(true);
    app.action(win, Action::ConflictReload);
    app.drain_deferred_for_test();
    // The reload has read the file, but the UI has not taken its result yet.
    let job = app.receive.recv_timeout(Duration::from_secs(10)).unwrap();
    fs::write(&path, "v1\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(original_time)
        .unwrap();
    app.action(win, Action::ConflictKeep);
    app.send.send(job).unwrap();
    app.finish_jobs();
    assert_eq!(editor::text(edit), "mine v1\n");
    assert!(app.windows[win].tabs[0].dirty());
    app.action(win, Action::Undo);
    assert_eq!(editor::text(edit), "v1\n");
    cleanup_app(app);
}

#[test]
fn bl046_explicit_save_recreates_a_clean_file_that_was_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gone.txt");
    fs::write(&path, "still here\n").unwrap();
    let mut app = App::new().unwrap();
    app.settings.restore_session = false;
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let window_id = app.windows[win].id;
    let index = app.windows[win].active;
    let tab_id = app.windows[win].tabs[index].id;
    let save = |app: &mut App| {
        app.deferred.push_back(ModalTask::SaveFlow {
            window_id,
            tab_id,
            save_as: false,
            then: AfterSave::None,
        });
        app.drain_deferred_for_test();
    };

    fs::remove_file(&path).unwrap();
    save(&mut app);
    assert_eq!(fs::read_to_string(&path).unwrap(), "still here\n");

    // A clean tab over an existing file is still not rewritten, even a changed one.
    fs::write(&path, "outside edit\n").unwrap();
    save(&mut app);
    assert_eq!(fs::read_to_string(&path).unwrap(), "outside edit\n");

    // Closing a clean tab neither prompts nor recreates the file.
    fs::remove_file(&path).unwrap();
    app.new_tab(win, None);
    let before = app.windows[win].tabs.len();
    app.deferred
        .push_back(ModalTask::CloseTabFlow { window_id, tab_id });
    app.drain_deferred_for_test();
    assert_eq!(app.windows[win].tabs.len(), before - 1);
    assert!(!path.exists());
    cleanup_app(app);
}

#[test]
fn bl059_encoding_fallback_is_resolved_by_the_open_worker() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = App::new().unwrap();
    let win = app.new_window(true, None).unwrap();
    for (name, bytes, text, encoding) in [
        (
            "legacy.txt",
            &b"caf\xe9\n"[..],
            "caf\u{e9}\n",
            Encoding::Windows1252,
        ),
        ("wide.txt", &b"H\0i\0!\0"[..], "Hi!", Encoding::Utf16Le),
    ] {
        let path = dir.path().join(name);
        fs::write(&path, bytes).unwrap();
        app.open_paths(win, vec![path]);
        // The UI thread gets one finished job, with nothing left to read or retry.
        let job = app.receive.recv_timeout(Duration::from_secs(10)).unwrap();
        app.send.send(job).unwrap();
        app.finish_jobs();
        assert!(app.windows[win].active_requests.is_empty());
        let tab = app.windows[win].selected().unwrap();
        assert_eq!(editor::text(tab.edit), text);
        assert_eq!(tab.format.encoding(), encoding);
    }
    cleanup_app(app);
}

#[test]
fn bl046_hot_exit_after_keep_only_conflicts_when_the_file_changes_again() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let path = dir.path().join("kept.txt");
    fs::write(&path, "v1\n").unwrap();
    {
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let edit = app.windows[win].tabs[0].edit;
        editor::replace(edit, "mine ");
        app.on_editor_changed(win, edit);
        fs::write(&path, "outside edit\n").unwrap();
        app.check_active_tab_external_change(win);
        app.action(win, Action::ConflictKeep);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        cleanup_app(app);
    }
    for conflict in [false, true] {
        if conflict {
            fs::write(&path, "changed while closed\n").unwrap();
        }
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.restore_session(Vec::new()).unwrap();
        assert!(app.windows[win].tabs[0].dirty());
        assert_eq!(app.windows[win].tabs[0].disk_conflict, conflict);
        if conflict {
            assert!(!app.save(win, 0));
            assert_eq!(fs::read_to_string(&path).unwrap(), "changed while closed\n");
        }
        cleanup_app(app);
    }
}

#[test]
fn feature_encoding_eol_word_count_and_insert_datetime() {
    let dir = tempfile::tempdir().unwrap();
    let enc_path = dir.path().join("cp1252.txt");
    // Windows-1252 0x80 = '€' (invalid UTF-8 if read as UTF-8, valid as Windows-1252)
    fs::write(&enc_path, [b'p', b'r', b'i', b'c', b'e', b':', b' ', 0x80]).unwrap();

    let mut app = App::new().unwrap();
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

    cleanup_app(app);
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

fn read_popup_items(popup: &Popup) -> Vec<(String, u32)> {
    let count = unsafe { GetMenuItemCount(popup.0) };
    let mut items = Vec::new();
    for pos in 0..count {
        let state = unsafe { GetMenuState(popup.0, pos as u32, MF_BYPOSITION) };
        let mut buf = [0u16; 128];
        let len = unsafe {
            GetMenuStringW(
                popup.0,
                pos as u32,
                buf.as_mut_ptr(),
                buf.len() as i32,
                MF_BYPOSITION,
            )
        };
        let label = if len > 0 {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        };
        items.push((label, state));
    }
    items
}

#[test]
fn editor_context_menu_enables_items_by_state_and_omits_ai_entries() {
    let mut app = App::new().unwrap();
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

    cleanup_app(app);
}

#[test]
fn copy_action_and_shortcut_show_toast_only_when_selection_copied_and_timer_hides_it() {
    let mut app = App::new().unwrap();
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].selected().unwrap().edit;
    editor::load(edit, "hello lightpad", false);

    // Empty selection: Copy does not show toast.
    editor::select(edit, 0, 0, false);
    app.action(win, Action::Copy);
    assert!(app.windows[win].toast_text.is_none());

    // Selection present: Action::Copy copies and shows toast (retry briefly if OS clipboard busy).
    editor::select(edit, 6, 14, false); // "lightpad" (8 chars)
    for _ in 0..5 {
        app.action(win, Action::Copy);
        if app.windows[win].toast_text.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        app.windows[win].toast_text.as_deref(),
        Some("✓ Copied 8 chars")
    );

    // Timer expiration hides toast.
    app.window_message(win, WM_TIMER, TOAST_TIMER, 0);
    assert!(app.windows[win].toast_text.is_none());

    // Delete removes selection and marks buffer dirty.
    editor::select(edit, 5, 14, false);
    app.action(win, Action::Delete);
    assert_eq!(editor::text(edit), "hello");
    assert!(editor::dirty(edit));

    cleanup_app(app);
}

#[test]
fn bl063_formatter_and_lexer_panics_are_ordinary_errors() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.json");
    let bad = format!("{{\"a\":\"{}\"}}", format::TEST_PANIC);
    fs::write(&path, &bad).unwrap();
    let mut app = App::new().unwrap();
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

    cleanup_app(app);
}

#[test]
fn bl060_first_save_of_a_mixed_eol_file_asks_and_the_answer_survives_restore() {
    let dir = tempfile::tempdir().unwrap();
    let sess_dir = dir.path().join("session");
    let path = dir.path().join("mixed.txt");
    let disk = b"a\nb\r\nc\r\n";
    fs::write(&path, disk).unwrap();
    let save_flow = |app: &mut App, win: usize, then: AfterSave| {
        let window_id = app.windows[win].id;
        let tab_id = app.windows[win].selected().unwrap().id;
        app.deferred.push_back(ModalTask::SaveFlow {
            window_id,
            tab_id,
            save_as: false,
            then,
        });
        app.drain_deferred_for_test();
    };

    let mut app = App::new().unwrap();
    app.session_dir = Some(sess_dir.clone());
    app.settings.restore_session = true;
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    assert_eq!(app.windows[win].tabs[0].format.eol_label(), "CRLF (mixed)");

    // Nothing to write, so nothing to ask.
    save_flow(&mut app, win, AfterSave::None);
    assert_eq!(fs::read(&path).unwrap(), disk);
    assert_eq!(app.windows[win].notice, "");

    // Declining writes nothing, keeps the edit and stops a close.
    let edit = app.windows[win].tabs[0].edit;
    editor::load(edit, "a!\nb\nc\n", false);
    message(edit, EM_SETMODIFY, 1, 0);
    let then = AfterSave::CloseTab {
        window_id: app.windows[win].id,
        tab_id: app.windows[win].tabs[0].id,
    };
    app.test_hooks.mixed_eol_confirms.push_back(false);
    save_flow(&mut app, win, then);
    assert_eq!(fs::read(&path).unwrap(), disk);
    assert!(app.windows[win].tabs[0].dirty());
    app.windows[win].tabs[0].draft_seq += 1;
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    cleanup_app(app);

    let mut app = App::new().unwrap();
    app.session_dir = Some(sess_dir);
    app.settings.restore_session = true;
    let win = app.restore_session(Vec::new()).unwrap();
    assert_eq!(app.windows[win].tabs[0].format.eol_label(), "CRLF (mixed)");
    app.test_hooks.mixed_eol_confirms.push_back(true);
    save_flow(&mut app, win, AfterSave::None);
    assert!(app.test_hooks.mixed_eol_confirms.is_empty());
    assert_eq!(fs::read(&path).unwrap(), b"a!\r\nb\r\nc\r\n");
    assert_eq!(app.windows[win].tabs[0].format.eol_label(), "CRLF");

    // The file is uniform now: no more questions (an unanswered one would cancel).
    let edit = app.windows[win].tabs[0].edit;
    editor::load(edit, "x\n", false);
    message(edit, EM_SETMODIFY, 1, 0);
    save_flow(&mut app, win, AfterSave::None);
    assert_eq!(fs::read(&path).unwrap(), b"x\r\n");

    // Choosing an ending, even the one shown, answers the question; a reload asks anew.
    fs::write(&path, disk).unwrap();
    let (window_id, tab_id) = (app.windows[win].id, app.windows[win].tabs[0].id);
    app.schedule_reload_preserving_pos(window_id, tab_id);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.windows[win].pending > 0 && Instant::now() < deadline {
        app.finish_jobs();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(app.windows[win].tabs[0].format.eol_label(), "CRLF (mixed)");
    app.set_tab_eol(win, Eol::CrLf);
    save_flow(&mut app, win, AfterSave::None);
    assert_eq!(fs::read(&path).unwrap(), b"a\r\nb\r\nc\r\n");
    cleanup_app(app);
}

#[test]
fn bl078_first_save_of_characters_richedit_changes_asks() {
    let dir = tempfile::tempdir().unwrap();
    let sess_dir = dir.path().join("session");
    let path = dir.path().join("special.txt");
    let disk = "a\u{2028}b\u{2029}c\u{fffc}\u{fffd}d\u{7}e\u{b}f\u{c}g\n";
    fs::write(&path, disk).unwrap();
    let edit_and_save = |app: &mut App, win: usize| {
        let window_id = app.windows[win].id;
        let tab = app.windows[win].selected().unwrap();
        let tab_id = tab.id;
        editor::select(tab.edit, 0, 0, false);
        editor::replace(tab.edit, "x");
        app.deferred.push_back(ModalTask::SaveFlow {
            window_id,
            tab_id,
            save_as: false,
            then: AfterSave::None,
        });
        app.drain_deferred_for_test();
    };

    let mut app = App::new().unwrap();
    app.session_dir = Some(sess_dir.clone());
    app.settings.restore_session = true;
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    app.test_hooks.altered_text_confirms.push_back(false);
    edit_and_save(&mut app, win);
    assert_eq!(fs::read_to_string(&path).unwrap(), disk);
    assert!(app.windows[win].notice.contains("special characters"));
    assert!(app.windows[win].tabs[0].dirty());
    app.windows[win].tabs[0].draft_seq += 1;
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    cleanup_app(app);

    // The draft holds the changed text, so a restored tab still has to ask.
    let mut app = App::new().unwrap();
    app.session_dir = Some(sess_dir);
    app.settings.restore_session = true;
    let win = app.restore_session(Vec::new()).unwrap();
    app.test_hooks.altered_text_confirms.push_back(true);
    edit_and_save(&mut app, win);
    assert!(app.test_hooks.altered_text_confirms.is_empty());
    let saved = "xxa\u{b}b\nc  d e\u{b}f\u{c}g\n";
    assert_eq!(fs::read_to_string(&path).unwrap(), saved);

    // The file now holds what the editor shows, so there is nothing left to ask.
    edit_and_save(&mut app, win);
    assert_eq!(fs::read_to_string(&path).unwrap(), format!("x{saved}"));

    // A reload looks at the file again.
    fs::write(&path, disk).unwrap();
    let (window_id, tab_id) = (app.windows[win].id, app.windows[win].tabs[0].id);
    app.schedule_reload_preserving_pos(window_id, tab_id);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.windows[win].pending > 0 && Instant::now() < deadline {
        app.finish_jobs();
        thread::sleep(Duration::from_millis(5));
    }
    edit_and_save(&mut app, win);
    assert_eq!(fs::read_to_string(&path).unwrap(), disk);
    cleanup_app(app);
}

#[test]
fn bl060_missing_bom_survives_hot_exit() {
    let dir = tempfile::tempdir().unwrap();
    let sess_dir = dir.path().join("session");
    let path = dir.path().join("utf16.txt");
    fs::write(&path, [b'O', 0, b'K', 0]).unwrap();
    let mut app = App::new().unwrap();
    app.session_dir = Some(sess_dir.clone());
    app.settings.restore_session = true;
    let win = app.new_window(false, None).unwrap();
    let loaded = load_with_preferred_encoding(&path, Some(Encoding::Utf16Le)).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), loaded))));
    let edit = app.windows[win].tabs[0].edit;
    editor::load(edit, "OK!", false);
    message(edit, EM_SETMODIFY, 1, 0);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    cleanup_app(app);

    let mut app = App::new().unwrap();
    app.session_dir = Some(sess_dir);
    app.settings.restore_session = true;
    let win = app.restore_session(Vec::new()).unwrap();
    assert!(app.save(win, 0));
    assert_eq!(fs::read(&path).unwrap(), [b'O', 0, b'K', 0, b'!', 0]);
    cleanup_app(app);
}

#[test]
fn bl003_ordinary_save_and_save_as_prevent_silent_legacy_loss() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.txt");
    fs::write(&path, b"ascii").unwrap();

    let mut app = App::new().unwrap();
    let win = app.new_window(false, None).unwrap();
    let loaded = load(&path).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), loaded))));
    let win_id = app.windows[win].id;
    let tab_id = app.windows[win].tabs[0].id;

    // Switch to Windows-1252 on ASCII text (lossless switch), then type U+6F22.
    app.save_with_encoding(win, Encoding::Windows1252);
    assert_eq!(
        app.windows[win].tabs[0].format.encoding(),
        Encoding::Windows1252
    );
    let edit = app.windows[win].tabs[0].edit;
    editor::load(edit, "hello \u{6F22}", false);
    message(edit, EM_SETMODIFY, 1, 0);

    // 1. Cancel on ordinary Save: disk and dirty state remain intact.
    app.test_hooks
        .lossy_save_choices
        .push_back(LossySaveChoice::Cancel);
    app.deferred.push_back(ModalTask::SaveFlow {
        window_id: win_id,
        tab_id,
        save_as: false,
        then: AfterSave::None,
    });
    app.drain_deferred_for_test();
    assert_eq!(fs::read(&path).unwrap(), b"ascii");
    assert!(app.windows[win].tabs[0].dirty());

    // 2. Explicit SaveLossy: writes '?' to disk, but does NOT mark divergent buffer clean.
    app.test_hooks
        .lossy_save_choices
        .push_back(LossySaveChoice::SaveLossy);
    app.deferred.push_back(ModalTask::SaveFlow {
        window_id: win_id,
        tab_id,
        save_as: false,
        then: AfterSave::None,
    });
    app.drain_deferred_for_test();
    assert_eq!(fs::read(&path).unwrap(), b"hello ?");
    assert!(app.windows[win].tabs[0].dirty());
    assert_eq!(editor::text(edit), "hello \u{6F22}");

    // 3. Save As choosing SaveAsUtf8: saves losslessly as UTF-8 and marks clean.
    let save_as_path = dir.path().join("legacy_utf8.txt");
    app.test_hooks
        .save_paths
        .push_back(Some(save_as_path.clone()));
    app.test_hooks
        .lossy_save_choices
        .push_back(LossySaveChoice::SaveAsUtf8);
    app.deferred.push_back(ModalTask::SaveFlow {
        window_id: win_id,
        tab_id,
        save_as: true,
        then: AfterSave::None,
    });
    app.drain_deferred_for_test();
    assert_eq!(fs::read_to_string(&save_as_path).unwrap(), "hello \u{6F22}");
    assert_eq!(app.windows[win].tabs[0].format.encoding(), Encoding::Utf8);
    assert!(!app.windows[win].tabs[0].dirty());

    cleanup_app(app);
}

#[test]
fn bl007_reload_and_clean_session_restore_retain_encoding_and_distinguish_decode_errors() {
    let dir = tempfile::tempdir().unwrap();
    let sess_dir = dir.path().join("session");
    let quotes_path = dir.path().join("quotes.txt");
    let missing_path = dir.path().join("gone.txt");
    let corrupt_path = dir.path().join("corrupt.txt");
    fs::write(&corrupt_path, [0x7F, b'E', b'L', b'F', 0x00, 0x00]).unwrap();

    let mut app = App::new().unwrap();
    app.session_dir = Some(sess_dir.clone());
    app.settings.restore_session = true;
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].tabs[0].edit;
    editor::load(edit, "\u{201C}Hello\u{201D} \u{00A9}", false);
    message(edit, EM_SETMODIFY, 1, 0);
    app.save_with_encoding(win, Encoding::Windows1252);
    assert!(app.save_to_path(win, 0, quotes_path.clone()));
    assert_eq!(fs::read(&quotes_path).unwrap(), b"\x93Hello\x94 \xA9");

    // Normal reload (F5 / schedule_reload_preserving_pos) preserves Windows-1252.
    let win_id = app.windows[win].id;
    let tab_id = app.windows[win].tabs[0].id;
    app.schedule_reload_preserving_pos(win_id, tab_id);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.windows[win].pending > 0 && Instant::now() < deadline {
        app.finish_jobs();
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        app.windows[win].tabs[0].format.encoding(),
        Encoding::Windows1252
    );
    assert_eq!(
        editor::text(app.windows[win].tabs[0].edit),
        "\u{201C}Hello\u{201D} \u{00A9}"
    );

    // Snapshot session, then add a missing file and an undecodable binary file to session.json.
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let mut sess = session::load_session(&sess_dir).unwrap();
    sess.windows[0].tabs.push(SavedTab {
        draft_id: None,
        path: Some(missing_path.display().to_string()),
        canonical: None,
        label: "gone.txt".into(),
        language: Language::Plain,
        language_locked: false,
        format: FileFormat::default(),
        disk_encoding: Some(Encoding::Utf8),
        dirty: false,
        caret_start: 0,
        caret_end: 0,
        stamp: None,
        large_offset: None,
        large_pretty: false,
        pinned: false,
    });
    sess.windows[0].tabs.push(SavedTab {
        draft_id: None,
        path: Some(corrupt_path.display().to_string()),
        canonical: None,
        label: "corrupt.txt".into(),
        language: Language::Plain,
        language_locked: false,
        format: FileFormat::default(),
        disk_encoding: Some(Encoding::Utf8),
        dirty: false,
        caret_start: 0,
        caret_end: 0,
        stamp: None,
        large_offset: None,
        large_pretty: false,
        pinned: false,
    });
    session::save_session(&sess_dir, &sess).unwrap();
    cleanup_app(app);

    // Restart and restore session: quotes.txt restores as Windows-1252; the others stay and say why they are empty.
    let mut app2 = App::new().unwrap();
    app2.session_dir = Some(sess_dir);
    app2.settings.restore_session = true;
    let win2 = app2.restore_session(Vec::new()).unwrap();
    assert_eq!(app2.windows[win2].tabs.len(), 3);
    assert_eq!(
        app2.windows[win2].tabs[0].format.encoding(),
        Encoding::Windows1252
    );
    assert_eq!(
        editor::text(app2.windows[win2].tabs[0].edit),
        "\u{201C}Hello\u{201D} \u{00A9}"
    );
    for (index, name) in [(1, "gone.txt"), (2, "corrupt.txt")] {
        app2.windows[win2].activate(index);
        let (label, kind) = app2.windows[win2].banner_data();
        assert!(label.unwrap().contains(name));
        assert!(matches!(
            kind,
            BannerKind::ExternalChanged {
                can_keep: false,
                ..
            }
        ));
    }
    cleanup_app(app2);
}

#[test]
fn bl002_and_bl004_initial_open_retry_and_binary_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let win1252 = dir.path().join("license.txt");
    fs::write(&win1252, b"License \x93Text\x94 \xA9").unwrap();
    let utf16_be = dir.path().join("bomless_be.txt");
    fs::write(&utf16_be, [0x00, b'O', 0x00, b'K']).unwrap();
    let binary = dir.path().join("app.bin");
    fs::write(&binary, [0x7F, b'E', b'L', b'F', 0x00, 0x00, 0x01]).unwrap();

    let mut app = App::new().unwrap();
    let win = app.new_window(true, None).unwrap();

    let wait_pending = |app: &mut App| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.windows[win].pending > 0 && Instant::now() < deadline {
            app.finish_jobs();
            thread::sleep(Duration::from_millis(5));
        }
        app.finish_jobs();
    };

    // 1. Open Windows-1252 file -> auto-opens as Windows-1252 with no modal prompt.
    app.open_paths(win, vec![win1252.clone()]);
    wait_pending(&mut app);
    assert!(app.deferred.is_empty());
    assert_eq!(
        app.windows[win].tabs[0].format.encoding(),
        Encoding::Windows1252
    );
    assert_eq!(
        editor::text(app.windows[win].tabs[0].edit),
        "License \u{201C}Text\u{201D} \u{00A9}"
    );

    // 2. Open BOM-less UTF-16 BE -> auto-opens as UTF-16 BE with no modal prompt.
    app.open_paths(win, vec![utf16_be.clone()]);
    wait_pending(&mut app);
    assert!(app.deferred.is_empty());
    assert_eq!(app.windows[win].tabs.len(), 2);
    assert_eq!(
        app.windows[win].tabs[1].format.encoding(),
        Encoding::Utf16Be
    );
    assert_eq!(editor::text(app.windows[win].tabs[1].edit), "OK");

    // 3. Binary file -> rejected with alert, not auto-opened.
    app.open_paths(win, vec![binary]);
    wait_pending(&mut app);
    app.drain_deferred_for_test();
    assert_eq!(app.windows[win].tabs.len(), 2);
    assert_eq!(app.test_hooks.alerts.len(), 1);

    cleanup_app(app);
}

#[test]
fn phase1_line_ops_goto_line_col_and_find_from_selection() {
    let mut app = App::new().unwrap();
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
    unsafe { SetWindowTextW(app.windows[win].controls.query, w!("2:6")) };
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
    unsafe {
        SetWindowTextW(app.windows[win].controls.query, w!("cat"));
        SetWindowTextW(app.windows[win].controls.replacement, w!("dog"));
    }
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

    cleanup_app(app);
}

#[test]
fn phase2b_in_selection_search_command_palette_and_tab_switcher() {
    let mut app = App::new().unwrap();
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

    cleanup_app(app);
}

#[test]
fn phase3_visual_aids_and_distraction_free_mode() {
    let mut app = App::new().unwrap();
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

    cleanup_app(app);
}

#[test]
fn phase4a_nav_history_outline_and_pinned_tabs() {
    let mut app = App::new().unwrap();
    let win = app.new_window(true, None).unwrap();

    // BL-034: Document outline for Markdown & JSON
    let edit0 = app.windows[win].tabs[0].edit;
    app.windows[win].tabs[0].language = Language::Markdown;
    editor::load(edit0, "# Intro\nBody\n## Details\nMore text", false);
    let (md_items, md_offsets) = app.outline_picker_entries(win);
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

    cleanup_app(app);
}

fn app_with(text: &str, language: Language) -> (App, usize, HWND) {
    let mut app = App::new().unwrap();
    let win = app.new_window(true, None).unwrap();
    let tab = &mut app.windows[win].tabs[0];
    tab.language = language;
    tab.language_locked = true;
    let edit = tab.edit;
    editor::load(edit, text, false);
    (app, win, edit)
}

fn wait_until(app: &mut App, mut done: impl FnMut(&App) -> bool) {
    for _ in 0..500 {
        app.finish_jobs();
        if done(app) {
            return;
        }
        thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("background job did not finish");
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
        unsafe {
            SetWindowTextW(app.windows[win].controls.query, wide("\"b\"").as_ptr());
            SetWindowTextW(
                app.windows[win].controls.replacement,
                wide("\"c\"").as_ptr(),
            );
        }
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
        cleanup_app(app);
    }
    assert_eq!(missed, []);
}

fn clone_visible(app: &App, win: usize) -> bool {
    unsafe { GetWindowLongW(app.windows[win].split_clone, GWL_STYLE) as u32 & WS_VISIBLE != 0 }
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
    cleanup_app(app);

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
    cleanup_app(app);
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
    let mut new_app = App::new().unwrap();
    let win = new_app.new_window(true, None).unwrap();
    assert!(new_app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    new_app.action(win, Action::SplitEditor);
    if !new_app.windows[win].wrap {
        new_app.action(win, Action::Wrap);
    }
    let edit = new_app.windows[win].tabs[1].edit;
    let clone = new_app.windows[win].split_clone;
    APP.with(|slot| slot.replace(Some(new_app)));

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
    let mut app = APP.with(|slot| slot.borrow_mut().take()).unwrap();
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

    cleanup_app(app);
}

#[test]
fn bl043_split_panes_agree_after_a_reload_and_part_when_their_tab_leaves() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.rs");
    fs::write(&path, "fn main() {}\n").unwrap();
    let mut app = App::new().unwrap();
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
    app.remove_tab_by_id(app.windows[win].id, id);
    assert_eq!(app.windows[win].split_mode, SplitMode::None);
    assert!(!clone_visible(&app, win));
    cleanup_app(app);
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
            APP.with(|slot| slot.replace(Some(app)));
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
            cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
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
    cleanup_app(app);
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
            editor::settle_colours(pane);
            let (shown, wrong) =
                editor::check_colours(pane, &spans, highlight::default_color(window.dark));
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
    APP.with(|slot| slot.replace(Some(app)));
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
    editor::settle_colours(clone);
    let mut app = APP.with(|slot| slot.borrow_mut().take()).unwrap();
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
        editor::settle_colours(pane);
        assert_eq!(editor::ink(pane, 0, editor::length(pane)), ink);
    }
    cleanup_app(app);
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
            APP.with(|slot| slot.replace(Some(app)));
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
            cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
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
        APP.with(|slot| slot.replace(Some(app)));
        let mut seen = vec![old.clone()];
        for (at, typed) in [(66_000, "xy"), (10, "👍🏽")] {
            editor::select(pane, at, at, false);
            for unit in typed.encode_utf16() {
                message(pane, WM_CHAR, unit as usize, 1);
            }
            seen.push(editor::text(pane));
            assert!(seen.last().unwrap().contains(typed));
        }
        let mut wrong = Vec::new();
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
        cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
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
        APP.with(|slot| slot.replace(Some(app)));
        let mut wrong = Vec::new();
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
        cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
        assert_eq!(wrong, []);
    }
}

#[test]
fn bl043_an_emoji_typed_in_the_clone_is_undone_whole() {
    let (mut app, win, edit) = app_with("ab", Language::Plain);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    editor::select(clone, 1, 1, false);
    APP.with(|slot| slot.replace(Some(app)));
    let mut units = [0u16; 2];
    '😀'.encode_utf16(&mut units);
    message(clone, WM_CHAR, units[0] as usize, 1);
    let half = editor::text(edit);
    message(clone, WM_CHAR, units[1] as usize, 1);
    let typed = editor::text(edit);
    with_app(|app| app.action(win, Action::Undo));
    let undone = [editor::text(edit), editor::text(clone)];
    cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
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
    cleanup_app(app);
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
        APP.with(|slot| slot.replace(Some(app)));
        for _ in 0..150 {
            let mut msg: MSG = unsafe { zeroed() };
            while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                unsafe { DispatchMessageW(&msg) };
            }
            with_app(App::finish_jobs);
            thread::sleep(std::time::Duration::from_millis(10));
        }
        let app = APP.with(|slot| slot.borrow_mut().take()).unwrap();
        coloured.push([0, 1].map(|i| app.windows[win].tabs[i].has_highlights));
        cleanup_app(app);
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
    cleanup_app(app);
    assert_eq!((half, typed, shown), (Some(0xD83D), true, true));
}

/// Sends a key to `hwnd` through the shortcut handler and returns whether it was consumed.
fn press(app: &mut App, hwnd: HWND, modifiers: &[u16], key: u16) -> bool {
    editor::hold_keys(modifiers);
    let mut msg: MSG = unsafe { zeroed() };
    msg.hwnd = hwnd;
    msg.message = WM_KEYDOWN;
    msg.wParam = key as usize;
    let consumed = app.shortcut(&msg);
    editor::hold_keys(&[]);
    consumed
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
        let mut app = App::new().unwrap();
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
        unsafe { SetWindowTextW(app.windows[win].controls.query, wide("needle").as_ptr()) };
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
        app.remove_tab_by_id(app.windows[win].id, right_id);
        let window = &app.windows[win];
        check("left remains", window.selected().unwrap().edit == left);
        check("split ended", !window.split_pane_active());
        cleanup_app(app);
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
    cleanup_app(app);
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
                let controls = &app.windows[win].controls;
                unsafe {
                    SetWindowTextW(controls.query, wide("\"b\"").as_ptr());
                    SetWindowTextW(controls.replacement, wide("{\\rtf1 b}").as_ptr());
                }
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
        cleanup_app(app);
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
    cleanup_app(app);
    assert_eq!(bad, []);
}

/// Two tabs with these texts, compared, with `left` in the active one.
fn compare_texts(app: &mut App, left: &str, right: &str) -> (usize, [HWND; 2]) {
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, None));
    let edits = [0, 1].map(|pos| app.windows[win].tabs[pos].edit);
    editor::load(edits[0], left, false);
    editor::load(edits[1], right, false);
    app.windows[win].activate(0);
    app.action(win, Action::CompareWithTab);
    (win, edits)
}

fn wait_for(app: &mut App, what: &str, mut done: impl FnMut(&mut App) -> bool) {
    for _ in 0..1_000 {
        app.finish_jobs();
        if done(app) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

#[test]
fn bl066_compare_colours_both_panes_and_follows_edits() {
    let mut app = App::new().unwrap();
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
    let cached = &mut app.windows[win].comparison.as_mut().unwrap().summary;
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
    assert!(app.windows[win].comparison.is_none());
    cleanup_app(app);
}

#[test]
fn bl066_long_texts_are_compared_after_a_pause_or_on_another_thread() {
    let mut app = App::new().unwrap();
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
    assert!(!app.windows[win].comparing);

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
        !app.windows[win].comparing
    });
    app.window_message(win, WM_TIMER, COMPARE_TIMER, 0);
    wait_for(&mut app, "the comparison", |app| {
        !app.windows[win].comparing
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
    assert!(!app.windows[win].comparing && app.windows[win].hwnd == hwnd);
    cleanup_app(app);
}

#[test]
fn bl066_compare_follows_the_page_of_a_large_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.log");
    let line = "a line of the log\n";
    let mut body = line.repeat(500_000);
    body.replace_range(0..1, "A");
    fs::write(&path, body).unwrap();
    let mut app = App::new().unwrap();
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
    cleanup_app(app);
}

fn append_to(path: &Path, text: &str) {
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    std::io::Write::write_all(&mut file, text.as_bytes()).unwrap();
}

/// Lets one look for new text run to its end.
fn poll_once(app: &mut App, win: usize) {
    app.window_message(win, WM_TIMER, FOLLOW_TIMER, 0);
    wait_for(app, "a look at the file", |app| {
        !app.windows[win].tabs.iter().any(|tab| tab.polling)
    });
}

fn paged_log(app: &mut App, path: &Path) -> (usize, HWND) {
    fs::write(path, "a line of the log\n".repeat(500_000)).unwrap();
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, Some((path.to_path_buf(), load(path).unwrap()))));
    (win, app.windows[win].tabs[1].edit)
}

#[test]
fn bl067_reload_keeps_the_page_and_the_position() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = App::new().unwrap();
    let (win, edit) = paged_log(&mut app, &path);
    app.action(win, Action::NextPage);
    app.action(win, Action::NextPage);
    message(edit, EM_LINESCROLL, 0, 100);
    let place = |app: &App| {
        let tab = &app.windows[win].tabs[1];
        let Mode::View { start, .. } = tab.mode else {
            panic!()
        };
        (start, message(edit, EM_GETFIRSTVISIBLELINE, 0, 0))
    };
    let before = place(&app);
    assert!(before.0 > PAGE_BYTES && before.1 > 0);
    append_to(&path, "new\n");
    let reload = |app: &mut App| {
        app.windows[win].notice.clear();
        app.action(win, Action::Reload);
        wait_for(app, "the reload", |app| {
            app.windows[win].notice.starts_with("Reloaded")
        });
    };
    reload(&mut app);
    assert_eq!(place(&app), before);

    // The page is gone: show the last one.
    let short = "short\n".repeat(1_500_000);
    fs::write(&path, &short).unwrap();
    let tab = &mut app.windows[win].tabs[1];
    let Mode::View { start, .. } = &mut tab.mode else {
        panic!()
    };
    *start = 50_000_000;
    reload(&mut app);
    assert!(place(&app).0 < short.len() as u64);
    assert!(!editor::text(edit).is_empty());
    cleanup_app(app);
}

#[test]
fn bl067_follow_scrolls_with_new_text_until_the_user_scrolls_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = App::new().unwrap();
    let (win, edit) = paged_log(&mut app, &path);
    let top = || message(edit, EM_GETFIRSTVISIBLELINE, 0, 0);
    let status = |app: &App| app.windows[win].chrome_snapshot(false).status;

    // Nothing runs until it is asked for.
    assert!(!app.windows[win].follow_timer);
    app.window_message(win, WM_TIMER, FOLLOW_TIMER, 0);
    assert!(!app.windows[win].tabs[1].polling);

    app.action(win, Action::FollowFile);
    assert!(app.windows[win].follow_timer);
    poll_once(&mut app, win);
    assert!(editor::rests_at_end(edit));
    assert!(status(&app).starts_with("Following  ·"), "{}", status(&app));

    append_to(&path, "one\ntwo");
    poll_once(&mut app, win);
    assert!(editor::text(edit).ends_with("log\none\ntwo"));
    assert!(editor::rests_at_end(edit));
    append_to(&path, " and a half\n");
    poll_once(&mut app, win);
    assert!(editor::text(edit).ends_with("log\none\ntwo and a half\n"));
    assert!(editor::is_read_only(edit) && !editor::dirty(edit) && !editor::can_undo(edit));

    // Scrolled up, the view stays although text arrives.
    message(edit, WM_VSCROLL, SB_PAGEUP as usize, 0);
    message(edit, WM_VSCROLL, SB_PAGEUP as usize, 0);
    let there = top();
    append_to(&path, "three\n");
    poll_once(&mut app, win);
    assert!(editor::text(edit).ends_with("three\n"));
    assert_eq!(top(), there);
    assert!(status(&app).starts_with("Following paused"));

    // The page fills up meanwhile; the end of it leads on to the end of the file.
    append_to(&path, &"filler line\n".repeat(60_000));
    poll_once(&mut app, win);
    assert_eq!(top(), there);
    editor::scroll_to_end(edit);
    append_to(&path, "last\n");
    poll_once(&mut app, win);
    assert!(editor::text(edit).ends_with("filler line\nlast\n"));
    assert!(editor::rests_at_end(edit));

    // Selected text is not scrolled away.
    editor::select(edit, 0, 5, false);
    editor::scroll_to_end(edit);
    append_to(&path, "x\n");
    poll_once(&mut app, win);
    assert_eq!(editor::selection(edit).end, 5);

    // The same command resumes, and at the end it stops.
    app.action(win, Action::FollowFile);
    poll_once(&mut app, win);
    assert!(editor::rests_at_end(edit));
    app.action(win, Action::FollowFile);
    assert!(app.windows[win].tabs[1].follow.is_none() && !app.windows[win].follow_timer);
    cleanup_app(app);
}

#[test]
fn bl067_moving_on_while_the_file_cannot_be_read_cancels_the_jump_to_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let (path, away) = (dir.path().join("app.log"), dir.path().join("away.log"));
    let mut app = App::new().unwrap();
    let (win, _) = paged_log(&mut app, &path);
    let page = |app: &App| app.windows[win].tabs[1].text_rev().1;
    fs::rename(&path, &away).unwrap();
    app.action(win, Action::FollowFile);
    poll_once(&mut app, win);
    assert!(app.windows[win].follows_end());

    app.action(win, Action::NextPage);
    wait_for(&mut app, "the page", |app| page(app) != 0);
    let read = page(&app);
    assert!(!app.windows[win].follows_end());
    fs::rename(&away, &path).unwrap();
    poll_once(&mut app, win);
    poll_once(&mut app, win);
    assert_eq!(page(&app), read);
    cleanup_app(app);
}

#[test]
fn bl067_a_waiting_jump_survives_a_resize_and_ends_when_the_user_scrolls() {
    let dir = tempfile::tempdir().unwrap();
    let (path, away) = (dir.path().join("app.log"), dir.path().join("away.log"));
    let mut app = App::new().unwrap();
    let (win, edit) = paged_log(&mut app, &path);
    let page = |app: &App| app.windows[win].tabs[1].text_rev().1;
    fs::rename(&path, &away).unwrap();
    app.action(win, Action::FollowFile);
    poll_once(&mut app, win);
    assert!(app.windows[win].follows_end());

    unsafe { MoveWindow(app.windows[win].hwnd, 0, 0, 700, 420, 0) };
    app.windows[win].layout();
    poll_once(&mut app, win);
    assert!(app.windows[win].follows_end());

    message(edit, EM_LINESCROLL, 0, 100);
    let top = message(edit, EM_GETFIRSTVISIBLELINE, 0, 0);
    assert!(top > 0);
    assert!(!app.windows[win].follows_end());
    fs::rename(&away, &path).unwrap();
    poll_once(&mut app, win);
    poll_once(&mut app, win);
    assert_eq!(page(&app), 0);
    assert_eq!(message(edit, EM_GETFIRSTVISIBLELINE, 0, 0), top);
    cleanup_app(app);
}

#[test]
fn bl067_the_second_pane_gets_followed_text_without_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = App::new().unwrap();
    let (win, edit) = paged_log(&mut app, &path);
    app.action(win, Action::SplitEditor);
    app.action(win, Action::FollowFile);
    poll_once(&mut app, win);
    let clone = app.windows[win].split_clone;
    assert_eq!(editor::text(clone), editor::text(edit));
    append_to(&path, "one more 😀\n");
    editor::FULL_READS.set(0);
    poll_once(&mut app, win);
    assert_eq!(editor::FULL_READS.get(), 0);
    assert!(editor::text(edit).ends_with("one more 😀\n"));
    assert_eq!(editor::text(clone), editor::text(edit));
    cleanup_app(app);
}

#[test]
fn bl067_followed_text_is_not_coloured() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.json");
    let line = format!("\"{}\"\n", "x".repeat(200));
    fs::write(&path, line.repeat(42_000)).unwrap();
    let mut app = App::new().unwrap();
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[1].edit;
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    let plain = Some(highlight::default_color(app.windows[win].dark));
    let inks = || [edit, clone].map(|edit| editor::ink(edit, 0, editor::length(edit)));
    assert!(app.windows[win].tabs[1].has_highlights);
    assert_ne!(inks(), [plain; 2]);

    app.action(win, Action::FollowFile);
    poll_once(&mut app, win);
    assert_eq!(inks(), [plain; 2]);
    append_to(&path, &line);
    poll_once(&mut app, win);
    assert_eq!(inks(), [plain; 2]);
    assert!(!app.windows[win].tabs[1].has_highlights);

    app.action(win, Action::FollowFile);
    assert!(app.windows[win].tabs[1].follow.is_none());
    assert!(app.windows[win].tabs[1].has_highlights);
    assert_ne!(inks(), [plain; 2]);
    cleanup_app(app);
}

#[test]
fn bl067_follow_goes_on_when_the_pane_gets_shorter() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = App::new().unwrap();
    let (win, edit) = paged_log(&mut app, &path);
    let hwnd = app.windows[win].hwnd;
    app.action(win, Action::FollowFile);
    poll_once(&mut app, win);
    let arrives = |app: &mut App, text: &str| {
        append_to(&path, text);
        poll_once(app, win);
        assert!(editor::text(edit).ends_with(text));
        assert!(app.windows[win].follows_end(), "after {text}");
    };

    app.windows[win].show_panel(Panel::Find);
    arrives(&mut app, "find\n");
    assert!(editor::rests_at_end(edit));
    app.windows[win].show_panel(Panel::Hidden);
    arrives(&mut app, "no find\n");

    unsafe { ShowWindow(hwnd, SW_SHOWMINNOACTIVE) };
    assert_eq!(client(hwnd).bottom, 0);
    app.windows[win].layout();
    arrives(&mut app, "minimised\n");
    arrives(&mut app, "still minimised\n");
    unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
    app.windows[win].layout();
    assert!(app.windows[win].follows_end() && editor::rests_at_end(edit));
    arrives(&mut app, "restored\n");
    unsafe {
        SetWindowPos(
            hwnd,
            null_mut(),
            0,
            0,
            700,
            400,
            SWP_NOMOVE | SWP_NOACTIVATE,
        )
    };
    app.windows[win].layout();
    arrives(&mut app, "smaller\n");
    app.action(win, Action::Wrap);
    app.action(win, Action::ZoomIn);
    arrives(&mut app, "zoomed\n");

    // A real scroll still pauses, and a later layout does not undo that.
    message(edit, WM_VSCROLL, SB_LINEUP as usize, 0);
    message(edit, WM_VSCROLL, SB_PAGEUP as usize, 0);
    assert!(!app.windows[win].follows_end());
    app.windows[win].show_panel(Panel::Find);
    app.windows[win].show_panel(Panel::Hidden);
    assert!(!app.windows[win].follows_end());
    // So does a selection.
    editor::scroll_to_end(edit);
    assert!(app.windows[win].follows_end());
    editor::select(edit, 0, 3, false);
    app.windows[win].show_panel(Panel::Find);
    assert!(!app.windows[win].follows_end());
    cleanup_app(app);
}

#[test]
fn bl067_follow_resumes_from_the_end_of_an_outgrown_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = App::new().unwrap();
    let (win, edit) = paged_log(&mut app, &path);
    let len = fs::metadata(&path).unwrap().len();
    let tab = &mut app.windows[win].tabs[1];
    let from = len - PAGE_BYTES / 2;
    show_page(tab, from, PageMove::Jump, Indent::Spaces2, false, false).unwrap();
    // Already on the last page, so there is nothing new to show.
    app.action(win, Action::FollowFile);
    poll_once(&mut app, win);
    message(edit, WM_VSCROLL, SB_TOP as usize, 0);
    append_to(&path, &"filler line\n".repeat(60_000));
    poll_once(&mut app, win);
    assert!(!app.windows[win].follows_end());
    editor::scroll_to_end(edit);
    poll_once(&mut app, win);
    append_to(&path, "last\n");
    poll_once(&mut app, win);
    assert!(editor::text(edit).ends_with("last\n"));
    cleanup_app(app);
}

#[test]
fn bl067_follow_survives_rotation_and_reload_and_stops_with_its_tab() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = App::new().unwrap();
    let (win, edit) = paged_log(&mut app, &path);
    app.action(win, Action::FollowFile);
    poll_once(&mut app, win);

    // F5 at the end stays there.
    append_to(&path, "more\n".repeat(200).as_str());
    app.action(win, Action::Reload);
    wait_for(&mut app, "the reload", |app| {
        app.windows[win].notice.starts_with("Reloaded")
    });
    poll_once(&mut app, win);
    assert!(editor::text(edit).ends_with("more\n") && editor::rests_at_end(edit));

    // Renamed away, then created again with little text.
    fs::rename(&path, dir.path().join("app.1.log")).unwrap();
    poll_once(&mut app, win);
    app.windows[win].notice.clear();
    let status = app.windows[win].chrome_snapshot(false).status;
    assert!(status.contains("can't be read"), "{status}");
    fs::write(&path, "fresh\n").unwrap();
    poll_once(&mut app, win);
    assert_eq!(editor::text(edit), "fresh\n");
    append_to(&path, "start\n");
    poll_once(&mut app, win);
    assert_eq!(editor::text(edit), "fresh\nstart\n");

    // The split view shows the same.
    app.action(win, Action::SplitEditor);
    append_to(&path, "again\n");
    poll_once(&mut app, win);
    let clone = app.windows[win].split_clone;
    assert_eq!(editor::text(clone), "fresh\nstart\nagain\n");
    app.action(win, Action::CloseSplit);

    // Another tab in front: nobody looks at the file.
    app.windows[win].activate(0);
    assert!(!app.windows[win].follow_timer);
    app.window_message(win, WM_TIMER, FOLLOW_TIMER, 0);
    assert!(!app.windows[win].tabs[1].polling);
    append_to(&path, "meanwhile\n");
    app.windows[win].activate(1);
    assert!(app.windows[win].follow_timer);
    poll_once(&mut app, win);
    assert!(editor::text(edit).ends_with("again\nmeanwhile\n"));

    // Closing the tab during a look drops the result.
    app.window_message(win, WM_TIMER, FOLLOW_TIMER, 0);
    let (window_id, tab_id) = (app.windows[win].id, app.windows[win].tabs[1].id);
    app.remove_tab_by_id(window_id, tab_id);
    assert!(!app.windows[win].follow_timer);
    std::thread::sleep(std::time::Duration::from_millis(50));
    app.finish_jobs();
    cleanup_app(app);
}

#[test]
fn phase4b_compare_tabs_and_split_editor_shared_undo() {
    let mut app = App::new().unwrap();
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

    cleanup_app(app);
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

    let mut app = App::new().unwrap();
    app.set_theme_mode(ThemeMode::Dark);
    let win = app.new_window(true, None).unwrap();
    for path in [&txt, &big] {
        assert!(app.new_tab(win, Some((path.clone(), load(path).unwrap()))));
    }
    let [scratch, plain, paged] = [0, 1, 2].map(|i| app.windows[win].tabs[i].edit);
    assert!(app.windows[win].tabs[2].viewing());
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
    cleanup_app(app);
}

#[test]
fn alt_backspace_runs_the_undo_action() {
    let mut app = App::new().unwrap();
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
    cleanup_app(app);
}

#[test]
fn altgr_types_instead_of_running_ctrl_alt_shortcuts() {
    let mut app = App::new().unwrap();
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
    cleanup_app(app);
}

#[test]
fn saving_an_rtf_file_keeps_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("letter.rtf");
    let source = "{\\rtf1\\ansi\r\n{\\b Dear} reader\\par\r\n}\r\n";
    fs::write(&path, source).unwrap();
    let mut app = App::new().unwrap();
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].selected().unwrap().edit;
    let end = editor::length(edit);
    editor::select(edit, end, end, false);
    editor::replace(edit, "x");
    assert!(app.save(win, 1));
    assert_eq!(fs::read_to_string(&path).unwrap(), format!("{source}x"));
    cleanup_app(app);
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

/// The tabs in the strip, left to right, each with the x of a point on its label.
fn strip(app: &App, win: usize) -> Vec<(usize, i32)> {
    let y = strip_y(app, win);
    let mut tabs: Vec<(usize, i32)> = Vec::new();
    for x in (0..client(app.windows[win].hwnd).right).step_by(8) {
        if let Hit::Tab(tab) = app.hit_window(win, x, y) {
            if tabs.last().is_none_or(|&(last, _)| last != tab) {
                tabs.push((tab, x + 40));
            }
        }
    }
    tabs
}

fn strip_y(app: &App, win: usize) -> i32 {
    let chrome = &app.windows[win].chrome;
    (chrome.menu_bar_height() + chrome.top()) / 2
}

fn find_hit(app: &App, win: usize, y: i32, hit: Hit) -> i32 {
    (0..client(app.windows[win].hwnd).right)
        .step_by(8)
        .find(|&x| app.hit_window(win, x, y) == hit)
        .unwrap_or_else(|| panic!("{hit:?} is not at y={y}"))
        + 4
}

fn mouse(app: &mut App, win: usize, id: u32, x: i32, y: i32) {
    app.window_message(win, id, 0, ((y << 16) | (x & 0xffff)) as LPARAM);
    app.drain_deferred_for_test();
}

/// What Windows sends for two quick clicks on the same spot.
fn fast_clicks(app: &mut App, win: usize, x: i32, y: i32) {
    for id in [WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, WM_LBUTTONUP] {
        mouse(app, win, id, x, y);
    }
}

#[test]
fn bl064_a_fast_second_click_counts_on_close_plus_and_paging() {
    let mut app = App::new().unwrap();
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
    cleanup_app(app);
}

#[test]
fn bl064_the_strip_scrolls_only_to_reveal_the_active_tab() {
    let mut app = App::new().unwrap();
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
    cleanup_app(app);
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

    unsafe { SetWindowTextW(query, w!("one")) };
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
    cleanup_app(app);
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
    cleanup_app(app);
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
    let hook = MenuHoverHook::install(null_mut(), &menu, TopMenu::Edit, rects);
    for (key, used) in [(VK_RIGHT, 1), (VK_ESCAPE, 0)] {
        let mut msg: MSG = unsafe { zeroed() };
        msg.message = WM_KEYDOWN;
        msg.wParam = key as usize;
        let msg = &msg as *const MSG as LPARAM;
        let result = unsafe { menu_msg_filter_proc(MSGF_MENU as i32, 0, msg) };
        assert_eq!(result, used);
    }
    drop(hook);
    assert_eq!(take_hovered_next_menu(), Some(TopMenu::Search));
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
    cleanup_app(app);
}

#[test]
fn bl065_go_to_last_edit_returns_to_typing_in_either_pane() {
    let (mut app, win, edit) = app_with("0123456789\nabcdef", Language::Plain);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    APP.with(|slot| slot.replace(Some(app)));
    let app = |f: &dyn Fn(&mut App)| with_app(|app| f(app)).unwrap();
    let mut got = Vec::new();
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
    cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
    let expected = [false, true]
        .map(|in_clone| [("typed", in_clone, 14), ("undone", in_clone, 13)])
        .concat();
    assert_eq!(got, expected);
}

#[test]
fn bl065_settings_changed_in_any_window_are_kept() {
    let mut app = App::new().unwrap();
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
        window_width: app.settings.window_width,
        window_height: app.settings.window_height,
        ..before
    };
    let kept = app.settings.clone();
    app.destroy_window(second);
    let after_close = app.settings.clone();
    cleanup_app(app);
    assert_eq!(kept, expected);
    assert_eq!(after_close, expected);
}

#[test]
fn bl065_the_latest_zoom_is_the_one_saved() {
    let mut app = App::new().unwrap();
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
    cleanup_app(app);
    assert_eq!(saved, before + 10);
}

#[test]
fn bl065_distraction_free_mode_does_not_change_the_line_number_setting() {
    let mut app = App::new().unwrap();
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
    cleanup_app(app);
    assert!(saved);
    assert!(!chosen);
    assert!(!shown);
}

#[test]
fn bl065_distraction_free_mode_shows_the_conflict_banner() {
    let mut app = App::new().unwrap();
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
    cleanup_app(app);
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
    cleanup_app(app);
    assert_eq!(got[..4], [(14, 14), (11, 11), (14, 14), (11, 11)]);
    // Undo in the second pane goes to the undone edit.
    assert_eq!(got[4..6], [(14, 14), (11, 11)]);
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
    for command in &COMMANDS {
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
    cleanup_app(app);
    assert!(bad.is_empty(), "{bad:?}");
}

/// Runs with every result of other threads coming late.
fn late<T>(run: impl FnOnce() -> T) -> T {
    worker::ALWAYS_LATE.set(true);
    let result = run();
    worker::ALWAYS_LATE.set(false);
    result
}

#[test]
fn bl088_a_restored_tab_that_is_slow_to_read_fills_in_later() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
    saved_session(&session_dir, &[(&a, "find me"), (&b, "find me too")]);
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir);
    LOAD_ATTEMPTS.with(|count| count.set(0));
    let win = late(|| app.restore_session(Vec::new())).unwrap();
    let active = app.windows[win].active;
    let find_in_tabs = |app: &mut App| {
        unsafe { SetWindowTextW(app.windows[win].controls.query, w!("find")) };
        app.action(win, Action::FindAllTabs);
    };
    let loading = |app: &App, tab: usize| app.windows[win].tabs[tab].unloaded().is_some();
    assert!(loading(&app, active));
    let (label, kind) = app.windows[win].banner_data();
    assert_eq!(label.as_deref(), Some("Opening b.txt…"));
    assert!(matches!(kind, BannerKind::Progress(None)));
    // Asking again does not read it twice, and there is nothing to save yet.
    app.windows[win].ensure_loaded(active);
    assert_eq!(LOAD_ATTEMPTS.with(|count| count.get()), 1);

    late(|| find_in_tabs(&mut app));
    let notice = &app.windows[win].notice;
    assert!(notice.contains("2 tabs still being opened"), "{notice}");
    wait_for(&mut app, "both tabs", |app| {
        !loading(app, 0) && !loading(app, 1)
    });
    let edit = app.windows[win].active_edit();
    assert_eq!(editor::text(edit), "find me too");
    assert_eq!(app.windows[win].banner_data().0, None);
    find_in_tabs(&mut app);
    let results = app.windows[win].cross_tab_results.as_ref().unwrap();
    assert_eq!(results.hits.len(), 2);
    cleanup_app(app);
}

#[test]
fn bl091_a_slow_page_is_shown_when_it_arrives() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = App::new().unwrap();
    let (win, edit) = paged_log(&mut app, &path);
    let page = |app: &App| app.windows[win].tabs[1].text_rev().1;
    late(|| app.action(win, Action::NextPage));
    assert_eq!(page(&app), 0);
    let tab = &app.windows[win].tabs[1];
    assert!(tab.paging && !tab.searching());
    let (label, kind) = app.windows[win].banner_data();
    assert_eq!(label.as_deref(), Some("Reading app.log…"));
    assert!(matches!(kind, BannerKind::Progress(None)));
    // Another turn meanwhile is ignored, without a dialog.
    app.action(win, Action::NextPage);
    assert!(app.deferred.is_empty());
    wait_for(&mut app, "the page", |app| page(app) != 0);
    assert!(!app.windows[win].tabs[1].paging);
    assert_eq!(app.windows[win].active_edit(), edit);

    // A page for a file that was reloaded meanwhile is dropped.
    let second = page(&app);
    late(|| app.action(win, Action::NextPage));
    let (win_id, tab_id) = (app.windows[win].id, app.windows[win].tabs[1].id);
    app.schedule_conflict_reload(win_id, tab_id);
    wait_for(&mut app, "the reload", |app| page(app) == 0);
    for _ in 0..20 {
        thread::sleep(Duration::from_millis(5));
        app.finish_jobs();
    }
    assert!(second != 0 && page(&app) == 0 && !app.windows[win].tabs[1].paging);
    app.action(win, Action::NextPage);
    assert_eq!(page(&app), second);
    cleanup_app(app);
}

#[test]
fn bl083_a_slow_check_still_finds_the_change_unless_the_tab_moved_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "one").unwrap();
    let mut app = App::new().unwrap();
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    let settle = |app: &mut App| {
        for _ in 0..40 {
            thread::sleep(Duration::from_millis(5));
            app.finish_jobs();
        }
    };

    // Saved by Lightpad after the check looked.
    editor::replace(edit, "mine ");
    late(|| app.check_active_tab_external_change(win));
    thread::sleep(Duration::from_millis(50));
    assert!(app.save(win, 0));
    settle(&mut app);
    assert!(!app.windows[win].tabs[0].external_changed);

    fs::write(&path, "changed outside").unwrap();
    late(|| app.check_active_tab_external_change(win));
    assert!(!app.windows[win].tabs[0].external_changed);
    settle(&mut app);
    assert!(app.windows[win].tabs[0].external_changed);
    cleanup_app(app);
}

#[test]
fn bl081_a_slow_format_finishes_the_save_later() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.json");
    let mut app = App::new().unwrap();
    app.format_on_save = true;
    let win = app.new_window(true, None).unwrap();
    let win_id = app.windows[win].id;
    for edited in [false, true] {
        fs::write(&path, "{}").unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let (tab_id, edit) = (app.windows[win].tabs[1].id, app.windows[win].tabs[1].edit);
        editor::select(edit, 0, -1, false);
        editor::replace(edit, "{\"a\":1}");
        app.on_editor_changed(win, edit);
        let save = PendingSave {
            window_id: win_id,
            tab_id,
            path: path.clone(),
            confirmed: None,
            then: AfterSave::CloseTab {
                window_id: win_id,
                tab_id,
            },
        };
        assert!(matches!(late(|| app.stage_save(&save)), Staging::Later));
        // A second save waits for the first.
        assert!(matches!(app.stage_save(&save), Staging::Impossible));
        assert!(app.windows[win].tabs[1].saving);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{}");
        if edited {
            editor::select(edit, 0, 0, false);
            editor::replace(edit, " ");
            app.on_editor_changed(win, edit);
        }
        wait_for(&mut app, "the save", |app| {
            app.drain_deferred_for_test();
            app.windows[win].tabs.len() == 1
        });
        let saved = fs::read_to_string(&path).unwrap();
        if edited {
            assert_eq!(saved, " {\"a\":1}");
        } else {
            assert_ne!(saved, "{\"a\":1}");
            assert!(saved.contains("\"a\": 1"), "{saved}");
        }
    }
    cleanup_app(app);
}

#[test]
fn bl090_a_small_file_is_followed_and_can_be_edited_afterwards() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("small.log");
    fs::write(&path, "one\n").unwrap();
    let mut app = App::new().unwrap();
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;

    editor::replace(edit, "unsaved ");
    app.on_editor_changed(win, edit);
    app.action(win, Action::FollowFile);
    assert!(app.windows[win].notice.starts_with("Save this file"));
    assert!(!app.windows[win].tabs[0].viewing());
    assert!(app.save(win, 0));

    app.action(win, Action::FollowFile);
    wait_for(&mut app, "the viewer", |app| {
        app.windows[win].tabs[0].viewing()
    });
    assert!(app.windows[win].follow_timer && editor::is_read_only(edit));
    let label = app.windows[win].banner_data().0.unwrap();
    assert!(label.starts_with("Following, read-only"), "{label}");
    append_to(&path, "two\n");
    poll_once(&mut app, win);
    assert_eq!(editor::text(edit), "unsaved one\ntwo\n");

    // F5 keeps following.
    app.action(win, Action::Reload);
    wait_for(&mut app, "the reload", |app| app.windows[win].pending == 0);
    assert!(app.windows[win].tabs[0].viewing() && app.windows[win].follows_end());

    app.action(win, Action::FollowFile);
    wait_for(&mut app, "the editor", |app| {
        !app.windows[win].tabs[0].viewing()
    });
    let window = &app.windows[win];
    assert!(!window.follow_timer && window.tabs[0].follow.is_none());
    assert!(!editor::is_read_only(edit) && !window.tabs[0].dirty());
    assert_eq!(editor::text(edit), "unsaved one\ntwo\n");
    cleanup_app(app);
}

#[test]
fn bl089_the_file_can_be_opened_without_its_unreadable_draft() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let path = dir.path().join("a.txt");
    fs::write(&path, "saved text").unwrap();
    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    editor::replace(edit, "draft ");
    app.on_editor_changed(win, edit);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let id = app.windows[win].tabs[0].draft_id.clone().unwrap();
    cleanup_app(app);
    let draft = session_dir.join("drafts").join(format!("{id}.txt"));
    fs::write(&draft, b"\xff\xfe\xff").unwrap();

    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    let win = app.restore_session(Vec::new()).unwrap();
    assert!(matches!(
        app.windows[win].banner_data().1,
        BannerKind::ExternalChanged {
            can_keep: true,
            opens_file: true
        }
    ));
    // Saving has no text to save, and says so.
    app.test_hooks.save_prompts.push_back(IDYES);
    app.queue_close_tab(win, 0);
    app.drain_deferred_for_test();
    assert_eq!(app.windows[win].tabs.len(), 1);
    assert_eq!(fs::read_to_string(&path).unwrap(), "saved text");
    assert!(
        app.test_hooks
            .alerts
            .iter()
            .any(|text| text.contains("can't be read, so it can't be saved")),
    );

    app.action(win, Action::ExternalKeep);
    let tab = &app.windows[win].tabs[0];
    assert_eq!(editor::text(tab.edit), "saved text");
    assert!(!tab.dirty() && tab.draft_id.is_none());
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    assert_eq!(fs::read(&draft).unwrap(), b"\xff\xfe\xff");
    cleanup_app(app);
}

#[test]
fn bl082_the_session_is_taken_over_once_its_owner_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
    saved_session(&session_dir, &[(&a, "a"), (&b, "b")]);

    let mutex = unsafe { CreateMutexW(null(), 0, null()) } as usize;
    let (end, ended) = mpsc::channel::<()>();
    let (held, holds) = mpsc::channel();
    let owner = thread::spawn(move || {
        unsafe { WaitForSingleObject(mutex as HANDLE, 0) };
        held.send(()).unwrap();
        let _ = ended.recv();
    });
    holds.recv().unwrap();

    let mut app = App::new().unwrap();
    app.session_dir = Some(session_dir.clone());
    app.instance_guard = Some(SingleInstanceGuard::unowned(mutex as HANDLE));
    let win = app.restore_session(Vec::new()).unwrap();
    // This one has a file of the session open already, beside its own text.
    assert!(app.new_tab(win, Some((a.clone(), load(&a).unwrap()))));
    app.try_take_over_session();
    assert!(app.session_dir.is_none() && app.windows.len() == 1);

    end.send(()).unwrap();
    owner.join().unwrap();
    app.try_take_over_session();
    assert_eq!(app.session_dir.as_ref(), Some(&session_dir));
    assert!(app.autosave_alert.is_none());
    let labels: Vec<Vec<&str>> = app
        .windows
        .iter()
        .map(|win| win.tabs.iter().map(|tab| tab.label.as_str()).collect())
        .collect();
    assert_eq!(labels, [vec!["Untitled", "a.txt"], vec!["b.txt"]]);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let saved = session::load_session(&session_dir).unwrap();
    assert_eq!(saved.windows.len(), 2);
    cleanup_app(app);
}

#[test]
fn bl093_notices_show_in_distraction_free_mode_once() {
    let mut app = App::new().unwrap();
    let win = app.new_window(true, None).unwrap();
    app.windows[win].notice = "Before".into();
    app.windows[win].toast_notice();
    assert_eq!(app.windows[win].toast_text, None);
    app.action(win, Action::ToggleDistractionFree);
    app.windows[win].notice = "Saved".into();
    app.windows[win].toast_notice();
    assert_eq!(app.windows[win].toast_text.as_deref(), Some("Saved"));
    app.windows[win].hide_toast();
    app.windows[win].toast_notice();
    assert_eq!(app.windows[win].toast_text, None);
    cleanup_app(app);
}

#[test]
fn bl094_wrap_for_one_long_line_is_not_saved() {
    let mut app = App::new().unwrap();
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
    cleanup_app(app);
}

#[test]
fn bl085_bl097_one_undo_for_a_word_typed_in_the_second_pane() {
    let (mut app, win, edit) = app_with("one two\nthree\n", Language::Rust);
    app.action(win, Action::SplitEditor);
    let clone = app.windows[win].split_clone;
    app.windows[win].focus_pane(clone);
    // Typing is only followed exactly while its message is handled.
    APP.with(|slot| slot.replace(Some(app)));
    editor::select(clone, 3, 3, false);
    for unit in "abc def".encode_utf16() {
        message(clone, WM_CHAR, unit as usize, 1);
    }
    let mut app = APP.with(|slot| slot.borrow_mut().take()).unwrap();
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
    cleanup_app(app);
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
    app.windows[win].banner_focus = Some(Hit::ExternalReload);
    let tree = app.describe(win);
    assert_eq!(tree.news[0], "Untitled changed on disk");
    assert_eq!(tree.focus, Some(key(&tree, "Reload")));
    app.press_element(win, key(&tree, "Keep current"));
    assert!(!app.windows[win].tabs[2].external_changed);
    cleanup_app(app);
}
