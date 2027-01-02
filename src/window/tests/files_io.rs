use super::*;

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
        let mut app = TestApp::new();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((file_path.clone(), load(&file_path).unwrap()))));
        let edit = app.windows[win].selected().unwrap().edit;
        editor::select(edit, 0, -1, false);
        editor::replace(edit, "recovered draft text\n");
        app.on_editor_changed(win, edit);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    }
    fs::remove_file(&file_path).unwrap();

    let mut app = TestApp::new();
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

    let mut app = TestApp::new();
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
                    byte_len: 6,
                    utf16_len: 6,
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
}

#[test]
fn aud011_format_on_save_is_atomic_on_stamp_mismatch_and_io_error() {
    let dir = tempfile::tempdir().unwrap();
    let json_path = dir.path().join("data.json");
    fs::write(&json_path, "{\"init\":0}\n").unwrap();

    let mut app = TestApp::new();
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
}

#[test]
fn feature_external_change_detection_clean_and_dirty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("watched.txt");
    fs::write(&path, "line 1\nline 2\nline 3\nline 4\nline 5\n").unwrap();

    let mut app = TestApp::new();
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
}

#[test]
fn bl046_keep_editing_and_confirmed_overwrite_save_only_over_the_accepted_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kept.txt");
    fs::write(&path, "v1\n").unwrap();
    let mut app = TestApp::new();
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
}

#[test]
fn bl046_kept_buffer_counts_as_dirty_until_it_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let path = dir.path().join("kept.txt");
    fs::write(&path, "buffer text\n").unwrap();
    let mut app = TestApp::new();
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
        let mut restarted = TestApp::new();
        restarted.session_dir = Some(session_dir.clone());
        let win = restarted.restore_session(Vec::new()).unwrap();
        let tab = &restarted.windows[win].tabs[0];
        assert_eq!(editor::text(tab.edit), "buffer text\n");
        assert!(tab.dirty() && !tab.disk_conflict);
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
}

#[test]
fn bl046_keep_accepts_the_state_warned_about_not_the_one_at_click_time() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let path = dir.path().join("kept.txt");
    for (dirty, keep) in [(true, Action::ConflictKeep), (false, Action::ExternalKeep)] {
        fs::write(&path, "v1\n").unwrap();
        let mut app = TestApp::new();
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
    }

    // A refused save raises the conflict itself, for the state that refused it.
    fs::write(&path, "v1\n").unwrap();
    let mut app = TestApp::new();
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
    drop(app);

    // Hot Exit restore warns about the state it found, including a missing file.
    for missing in [false, true] {
        if missing {
            fs::remove_file(&path).unwrap();
        } else {
            fs::write(&path, "changed while closed\n").unwrap();
        }
        let mut app = TestApp::new();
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
    }
}

#[test]
fn bl046_keep_cancels_a_running_reload_even_if_the_original_file_is_back() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("kept.txt");
    fs::write(&path, "v1\n").unwrap();
    let original_time = fs::metadata(&path).unwrap().modified().unwrap();
    let mut app = TestApp::new();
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
}

#[test]
fn bl046_explicit_save_recreates_a_clean_file_that_was_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gone.txt");
    fs::write(&path, "still here\n").unwrap();
    let mut app = TestApp::new();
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
}

#[test]
fn bl059_encoding_fallback_is_resolved_by_the_open_worker() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = TestApp::new();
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
}

#[test]
fn bl046_hot_exit_after_keep_only_conflicts_when_the_file_changes_again() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let path = dir.path().join("kept.txt");
    fs::write(&path, "v1\n").unwrap();
    {
        let mut app = TestApp::new();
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
    }
    for conflict in [false, true] {
        if conflict {
            fs::write(&path, "changed while closed\n").unwrap();
        }
        let mut app = TestApp::new();
        app.session_dir = Some(session_dir.clone());
        let win = app.restore_session(Vec::new()).unwrap();
        assert!(app.windows[win].tabs[0].dirty());
        assert_eq!(app.windows[win].tabs[0].disk_conflict, conflict);
        if conflict {
            assert!(!app.save(win, 0));
            assert_eq!(fs::read_to_string(&path).unwrap(), "changed while closed\n");
        }
    }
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

    let mut app = TestApp::new();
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
    drop(app);

    let mut app = TestApp::new();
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

    let mut app = TestApp::new();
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
    drop(app);

    // The draft holds the changed text, so a restored tab still has to ask.
    let mut app = TestApp::new();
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
}

#[test]
fn bl060_missing_bom_survives_hot_exit() {
    let dir = tempfile::tempdir().unwrap();
    let sess_dir = dir.path().join("session");
    let path = dir.path().join("utf16.txt");
    fs::write(&path, [b'O', 0, b'K', 0]).unwrap();
    let mut app = TestApp::new();
    app.session_dir = Some(sess_dir.clone());
    app.settings.restore_session = true;
    let win = app.new_window(false, None).unwrap();
    let loaded = load_with_preferred_encoding(&path, Some(Encoding::Utf16Le)).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), loaded))));
    let edit = app.windows[win].tabs[0].edit;
    editor::load(edit, "OK!", false);
    message(edit, EM_SETMODIFY, 1, 0);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    drop(app);

    let mut app = TestApp::new();
    app.session_dir = Some(sess_dir);
    app.settings.restore_session = true;
    let win = app.restore_session(Vec::new()).unwrap();
    assert!(app.save(win, 0));
    assert_eq!(fs::read(&path).unwrap(), [b'O', 0, b'K', 0, b'!', 0]);
}

#[test]
fn bl003_ordinary_save_and_save_as_prevent_silent_legacy_loss() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.txt");
    fs::write(&path, b"ascii").unwrap();

    let mut app = TestApp::new();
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
}

#[test]
fn bl007_reload_and_clean_session_restore_retain_encoding_and_distinguish_decode_errors() {
    let dir = tempfile::tempdir().unwrap();
    let sess_dir = dir.path().join("session");
    let quotes_path = dir.path().join("quotes.txt");
    let missing_path = dir.path().join("gone.txt");
    let corrupt_path = dir.path().join("corrupt.txt");
    fs::write(&corrupt_path, [0x7F, b'E', b'L', b'F', 0x00, 0x00]).unwrap();

    let mut app = TestApp::new();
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

    // Restart and restore session: quotes.txt restores as Windows-1252; the others stay and say why they are empty.
    let mut app2 = TestApp::new();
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

    let mut app = TestApp::new();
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
}

#[test]
fn bl067_reload_keeps_the_page_and_the_position() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = TestApp::new();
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
}

#[test]
fn bl067_follow_scrolls_with_new_text_until_the_user_scrolls_up() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = TestApp::new();
    let (win, edit) = paged_log(&mut app, &path);
    let top = || message(edit, EM_GETFIRSTVISIBLELINE, 0, 0);
    let status = |app: &App| app.windows[win].chrome_snapshot(false).status;

    // Nothing runs until it is asked for.
    assert!(!app.windows[win].follow_timer);
    app.window_message(win, WM_TIMER, FOLLOW_TIMER, 0);
    assert!(!app.windows[win].tabs[1].follow.polling);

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
    assert!(app.windows[win].tabs[1].follow.active.is_none() && !app.windows[win].follow_timer);
}

#[test]
fn bl067_moving_on_while_the_file_cannot_be_read_cancels_the_jump_to_its_end() {
    let dir = tempfile::tempdir().unwrap();
    let (path, away) = (dir.path().join("app.log"), dir.path().join("away.log"));
    let mut app = TestApp::new();
    let (win, _) = paged_log(&mut app, &path);
    let page = |app: &App| app.windows[win].tabs[1].text_rev().page_start;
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
}

#[test]
fn bl067_a_waiting_jump_survives_a_resize_and_ends_when_the_user_scrolls() {
    let dir = tempfile::tempdir().unwrap();
    let (path, away) = (dir.path().join("app.log"), dir.path().join("away.log"));
    let mut app = TestApp::new();
    let (win, edit) = paged_log(&mut app, &path);
    let page = |app: &App| app.windows[win].tabs[1].text_rev().page_start;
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
}

#[test]
fn bl067_the_second_pane_gets_followed_text_without_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = TestApp::new();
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
}

#[test]
fn bl067_followed_text_is_not_coloured() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.json");
    let line = format!("\"{}\"\n", "x".repeat(200));
    fs::write(&path, line.repeat(42_000)).unwrap();
    let mut app = TestApp::new();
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
    assert!(app.windows[win].tabs[1].follow.active.is_none());
    assert!(app.windows[win].tabs[1].has_highlights);
    assert_ne!(inks(), [plain; 2]);
}

#[test]
fn bl067_follow_goes_on_when_the_pane_gets_shorter() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = TestApp::new();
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
}

#[test]
fn bl067_follow_resumes_from_the_end_of_an_outgrown_page() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = TestApp::new();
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
}

#[test]
fn bl067_follow_survives_rotation_and_reload_and_stops_with_its_tab() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = TestApp::new();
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
    assert!(!app.windows[win].tabs[1].follow.polling);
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
}

#[test]
fn saving_an_rtf_file_keeps_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("letter.rtf");
    let source = "{\\rtf1\\ansi\r\n{\\b Dear} reader\\par\r\n}\r\n";
    fs::write(&path, source).unwrap();
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].selected().unwrap().edit;
    let end = editor::length(edit);
    editor::select(edit, end, end, false);
    editor::replace(edit, "x");
    assert!(app.save(win, 1));
    assert_eq!(fs::read_to_string(&path).unwrap(), format!("{source}x"));
}

#[test]
fn bl091_a_slow_page_is_shown_when_it_arrives() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("app.log");
    let mut app = TestApp::new();
    let (win, edit) = paged_log(&mut app, &path);
    let page = |app: &App| app.windows[win].tabs[1].text_rev().page_start;
    late(|| app.action(win, Action::NextPage));
    assert_eq!(page(&app), 0);
    let tab = &app.windows[win].tabs[1];
    assert!(tab.paging.loading && !tab.is_paged_searching());
    let (label, kind) = app.windows[win].banner_data();
    assert_eq!(label.as_deref(), Some("Reading app.log…"));
    assert!(matches!(kind, BannerKind::Progress(None)));
    // Another turn meanwhile is ignored, without a dialog.
    app.action(win, Action::NextPage);
    assert!(app.deferred.is_empty());
    wait_for(&mut app, "the page", |app| page(app) != 0);
    assert!(!app.windows[win].tabs[1].paging.loading);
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
    assert!(second != 0 && page(&app) == 0 && !app.windows[win].tabs[1].paging.loading);
    app.action(win, Action::NextPage);
    assert_eq!(page(&app), second);
}

#[test]
fn bl083_a_slow_check_still_finds_the_change_unless_the_tab_moved_on() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.txt");
    fs::write(&path, "one").unwrap();
    let mut app = TestApp::new();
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
}

#[test]
fn bl081_a_slow_format_finishes_the_save_later() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.json");
    let mut app = TestApp::new();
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
}

#[test]
fn bl090_a_small_file_is_followed_and_can_be_edited_afterwards() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("small.log");
    fs::write(&path, "one\n").unwrap();
    let mut app = TestApp::new();
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;

    editor::replace(edit, "unsaved ");
    app.on_editor_changed(win, edit);
    app.action(win, Action::FollowFile);
    assert!(app.windows[win].notice.starts_with("Save this file"));
    assert!(!app.windows[win].tabs[0].is_read_only());
    assert!(app.save(win, 0));

    app.action(win, Action::FollowFile);
    wait_for(&mut app, "the viewer", |app| {
        app.windows[win].tabs[0].is_read_only()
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
    assert!(app.windows[win].tabs[0].is_read_only() && app.windows[win].follows_end());

    app.action(win, Action::FollowFile);
    wait_for(&mut app, "the editor", |app| {
        !app.windows[win].tabs[0].is_read_only()
    });
    let window = &app.windows[win];
    assert!(!window.follow_timer && window.tabs[0].follow.active.is_none());
    assert!(!editor::is_read_only(edit) && !window.tabs[0].dirty());
    assert_eq!(editor::text(edit), "unsaved one\ntwo\n");
}
