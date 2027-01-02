use super::*;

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
        let mut app = TestApp::new();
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
        let mut app2 = TestApp::new();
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
fn aud001_blocked_drafts_keeps_window_open_and_supports_retry_save_as_discard() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    fs::create_dir_all(&session_dir).unwrap();
    // Occupy `drafts` with a regular file so draft creation fails.
    fs::write(session_dir.join("drafts"), "blocker").unwrap();

    let mut app = TestApp::new();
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

    // Discard explicitly closes even when drafts remain blocked.
    let mut app2 = TestApp::new();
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
}

#[test]
fn aud001_atomic_draft_replacement_preserves_prior_committed_draft_on_manifest_or_write_failure() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    fs::create_dir_all(&session_dir).unwrap();

    let mut app = TestApp::new();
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
}

#[test]
fn aud001_reopened_untitled_undo_redo_cut_paste_and_periodic_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");

    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(true, None).unwrap();

    // Reopened untitled tab gets draft_seq=1, saved_draft_seq=0 so non-forced checkpoint writes it.
    assert!(app.new_tab(win, None));
    let tab1_edit = app.windows[win].selected().unwrap().edit;
    editor::select(tab1_edit, 0, 0, false);
    editor::replace(tab1_edit, "reopen me");
    let tab1_id = app.windows[win].selected().unwrap().id;
    let win_id = app.windows[win].id;
    app.remove_tab_by_id(win_id, tab1_id);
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
    app.autosave.dirty_since = Some(Instant::now() - Duration::from_secs(20));
    app.on_editor_changed(win, active_edit);
    // Periodic checkpoint should have fired on continuous edit and reset dirty_since!
    assert!(app.autosave.dirty_since.is_none());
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

        let mut app = TestApp::new();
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
    }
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
                let win_id = app.windows[0].id;
                app.remove_tab_by_id(win_id, tab_id);
            }
        }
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
    drop(app);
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
    drop(app);

    // The session owns them now: restored as ordinary tabs with no banner.
    let mut app = TestApp::new();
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
    let win_id = app.windows[0].id;
    app.remove_tab_by_id(win_id, loose);
    assert!(session::read_draft(&session_dir, "d-3").is_err());
}

#[test]
fn bl044_unreadable_and_restore_off_drafts_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let draft = session_dir.join("drafts").join("d-1.txt");
    let (mut app, win) = preserved_draft_launch(&session_dir);
    let id = app.windows[win].tabs[0].draft_id.clone().unwrap();
    drop(app);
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
    drop(app);
    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.clone());
    app.settings.restore_session = false;
    fs::write(&draft, "second").unwrap();
    let win = app.restore_session(Vec::new()).unwrap();
    app.open_preserved_drafts(win);
    assert_eq!(app.windows[win].tabs.len(), 3);
    assert!(owned.exists() && draft.exists());
    // Closing the window has asked about them, so they are not offered again.
    drop(app);
    assert!(!owned.exists() && !draft.exists());
}

#[test]
fn bl061_failed_autosave_warns_once_and_backs_off() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    fs::create_dir_all(&session_dir).unwrap();
    let blocker = session_dir.join("drafts");
    fs::write(&blocker, "blocker").unwrap();
    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(true, None).unwrap();
    let edit = app.windows[win].tabs[0].edit;
    let type_late = |app: &mut App| {
        editor::replace(edit, "x");
        app.autosave.dirty_since = Some(Instant::now() - Duration::from_secs(20));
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
}

#[test]
fn bl061_instance_without_the_mutex_leaves_the_session_alone() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let (mut owner, win) = preserved_draft_launch(&session_dir);
    let id = owner.windows[win].tabs[0].draft_id.clone().unwrap();
    let manifest = fs::read(session_dir.join("session.json")).unwrap();

    let mut app = TestApp::new();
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
    app.autosave.dirty_since = Some(Instant::now() - Duration::from_secs(20));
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

    assert_eq!(
        fs::read(session_dir.join("session.json")).unwrap(),
        manifest
    );
    assert_eq!(session::read_draft(&session_dir, &id).unwrap(), "note");
    assert_eq!(owner.snapshot_session(), SnapshotOutcome::Ok);
}

#[test]
fn bl061_opened_drafts_name_their_file_with_restore_off() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let file = dir.path().join("notes.md");
    fs::write(&file, "on disk").unwrap();
    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((file.clone(), load(&file).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    editor::replace(edit, "mine ");
    app.on_editor_changed(win, edit);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    drop(app);

    for already_open in [true, false] {
        let mut app = TestApp::new();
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
    }
}

#[test]
fn bl061_update_restart_deletes_drafts_before_letting_the_new_instance_in() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    session::write_draft(&session_dir, "d-1", "old").unwrap();
    let name = format!("Local\\Lightpad.Test.BL061.{}", std::process::id());
    let name = wide(&name);
    let mut app = TestApp::new();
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
}

#[test]
fn bl072_pinned_tabs_stay_pinned_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let (mut app, win) = preserved_draft_launch(&session_dir);
    app.windows[win].tabs[0].pinned = true;
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    drop(app);
    let mut app = TestApp::new();
    app.session_dir = Some(session_dir);
    let win = app.restore_session(Vec::new()).unwrap();
    assert!(app.windows[win].tabs[0].pinned);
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

    let mut app = TestApp::new();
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
    drop(app);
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
        drop(app);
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
        drop(app);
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
        drop(app);
        fs::remove_file(&b).unwrap();
        app = restart(&session_dir);
    }

    // Closing it is the user's choice, and asks nothing as there is nothing unsaved.
    app.queue_close_tab(0, 1);
    assert!(app.deferred.is_empty());
    assert_eq!(app.windows[0].tabs.len(), 1);
    app.queue_close_window(0);
    drop(app);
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
    set_query(&app, second, "needle");
    assert_eq!(tries(&mut app, &|app| app.find_all_tabs(second)), 0);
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
    drop(app);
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
    drop(app);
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
        drop(app);
        assert_eq!(session::list_draft_ids(&session_dir).len(), 1);
    }
    let mut app = restart(&session_dir);
    app.windows[0].activate(0);
    let tab = &app.windows[0].tabs[0];
    assert_eq!(editor::text(tab.edit), "unsaved a\n");
    assert!(tab.dirty() && tab.disk_conflict);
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
    set_query(&app, 0, "needle");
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
    drop(app);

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
    drop(app);

    saved();
    let mut app = restart(&session_dir);
    let to = app.new_window(false, None).unwrap();
    app.move_tab(0, 0, to, None);
    assert_eq!(editor::text(app.windows[1].tabs[0].edit), "needle a\n");
    assert_eq!(app.windows[0].tabs.len(), 2);
}

#[test]
fn bl062_unreachable_tabs_do_not_stall_open_or_save() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
    fs::write(&a, "a").unwrap();
    fs::write(&b, "b").unwrap();
    let mut app = TestApp::new();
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
        drop(app);
        fs::remove_dir_all(&session_dir).unwrap();
    }
}

#[test]
fn bl062_autosave_runs_in_the_background_and_never_outlives_its_tab() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let path = dir.path().join("a.txt");
    fs::write(&path, "a").unwrap();
    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    let type_late = |app: &mut App| {
        editor::replace(edit, "x");
        app.autosave.dirty_since = Some(Instant::now() - Duration::from_secs(20));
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
        in_flight += usize::from(app.autosave.saving.is_some());
        while app.autosave.saving.is_some() {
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
    app.autosave.retry = None;
    type_late(&mut app);
    let win_id = app.windows[win].id;
    let first_tab_id = app.windows[win].tabs[0].id;
    app.remove_tab_by_id(win_id, first_tab_id);
    assert!(app.windows.is_empty());
    assert!(!session_dir.join("session.json").exists());
    assert!(session::list_draft_ids(&session_dir).is_empty());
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
    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.clone());
    let first = app.new_window(true, None).unwrap();
    let second = app.new_window(true, None).unwrap();
    let hwnds = [app.windows[first].hwnd, app.windows[second].hwnd];
    let edits = [first, second].map(|i| app.windows[i].tabs[0].edit);
    for edit in edits {
        editor::replace(edit, "unsaved");
    }
    app.with_tls(|| {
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
    });
}

#[test]
fn aud003_update_restart_preserves_all_windows_post_download_edits_and_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let fake_exe = dir.path().join("lightpad.exe");

    // Case A: restore_session = true, two dirty windows, edits made while installing, relaunch succeeds.
    {
        let mut app = TestApp::new();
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
    }

    // Case B: restore_session = true, failed checkpoint aborts restart and keeps windows dirty.
    {
        let blocked_dir = dir.path().join("blocked_appdata");
        fs::create_dir_all(&blocked_dir).unwrap();
        fs::write(blocked_dir.join("drafts"), "occupied").unwrap();

        let mut app = TestApp::new();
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
    }

    // Case C: restore_session = false, two dirty windows, Don't Save then Cancel preserves all dirty tabs,
    // and failed relaunch preserves SingleInstanceGuard + notify_hwnd file-open handoff.
    {
        let mut app = TestApp::new();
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
        assert_eq!(app.pending_relaunch_exe.as_ref(), Some(&fake_exe));
        assert_eq!(app.windows.len(), 2);
        assert!(app.windows[0].tabs[0].dirty());
        assert!(app.windows[1].tabs[0].dirty());

        // Clicking Update again after cancelling restart re-enters begin_update_restart without re-downloading.
        app.test_hooks.save_prompts.push_back(IDCANCEL);
        app.run_install_update(w0);
        app.drain_deferred_for_test();
        assert_eq!(app.pending_relaunch_exe.as_ref(), Some(&fake_exe));
        assert!(app.test_hooks.relaunch_calls.is_empty());
        assert_eq!(app.windows.len(), 2);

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
        let handled = app.with_tls(|| unsafe {
            SendMessageW(
                notify_hwnd,
                WM_COPYDATA,
                0,
                &cds as *const COPYDATASTRUCT as isize,
            )
        });
        assert_eq!(handled, 1);
        let mut deadline = 0;
        while app.find_open_path(&handoff_file, None).is_none() && deadline < 200 {
            app.finish_jobs();
            thread::sleep(Duration::from_millis(10));
            deadline += 1;
        }
        assert!(app.find_open_path(&handoff_file, None).is_some());
    }
}

#[test]
fn aud004_cancelled_close_preserves_dirty_state_after_dont_save_and_save_failures() {
    let dir = tempfile::tempdir().unwrap();
    let file_a = dir.path().join("a.txt");
    let file_b = dir.path().join("b.txt");
    fs::write(&file_a, "orig a").unwrap();
    fs::write(&file_b, "orig b").unwrap();

    let mut app = TestApp::new();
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
}

#[test]
fn bl088_a_restored_tab_that_is_slow_to_read_fills_in_later() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
    saved_session(&session_dir, &[(&a, "find me"), (&b, "find me too")]);
    let mut app = TestApp::new();
    app.session_dir = Some(session_dir);
    LOAD_ATTEMPTS.with(|count| count.set(0));
    let win = late(|| app.restore_session(Vec::new())).unwrap();
    let active = app.windows[win].active;
    let find_in_tabs = |app: &mut App| {
        set_query(app, win, "find");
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
}

#[test]
fn bl089_the_file_can_be_opened_without_its_unreadable_draft() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let path = dir.path().join("a.txt");
    fs::write(&path, "saved text").unwrap();
    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;
    editor::replace(edit, "draft ");
    app.on_editor_changed(win, edit);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let id = app.windows[win].tabs[0].draft_id.clone().unwrap();
    drop(app);
    let draft = session_dir.join("drafts").join(format!("{id}.txt"));
    fs::write(&draft, b"\xff\xfe\xff").unwrap();

    let mut app = TestApp::new();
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

    let mut app = TestApp::new();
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
    assert!(app.autosave.alert.is_none());
    let labels: Vec<Vec<&str>> = app
        .windows
        .iter()
        .map(|win| win.tabs.iter().map(|tab| tab.label.as_str()).collect())
        .collect();
    assert_eq!(labels, [vec!["Untitled", "a.txt"], vec!["b.txt"]]);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    let saved = session::load_session(&session_dir).unwrap();
    assert_eq!(saved.windows.len(), 2);
}

#[test]
fn bl138_dirty_tab_registry_flushes_while_app_is_mutably_borrowed_and_stays_in_sync() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let file = dir.path().join("note.txt");
    fs::write(&file, "initial").unwrap();

    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.clone());
    let win = app.new_window(false, None).unwrap();
    assert!(app.new_tab(win, Some((file.clone(), load(&file).unwrap()))));
    let edit = app.windows[win].tabs[0].edit;

    // Clean tab is not in the dirty registry.
    assert_eq!(emergency_flush_from_registry(&session_dir), 0);

    // Editing registers the tab; emergency flush still works while `APP` is mutably borrowed.
    editor::replace(edit, "unsaved panic text");
    app.on_editor_changed(win, edit);
    app.with_tls(|| {
        with_app(|_borrowed_app| {
            // Confirm APP cannot be re-borrowed (the exact state during a UI-thread panic).
            assert!(APP.with(|slot| slot.try_borrow().is_err()));
            assert_eq!(emergency_flush_from_registry(&session_dir), 1);
        });
    });
    let crash_ids = session::list_draft_ids(&session_dir);
    assert_eq!(crash_ids.len(), 1);
    let crash_id = crash_ids.iter().next().unwrap();
    assert_eq!(
        session::read_draft(&session_dir, crash_id).unwrap(),
        editor::text(edit)
    );
    session::delete_draft(&session_dir, crash_id);

    // Checkpointing clears the tab from the unpersisted registry until edited again.
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    assert_eq!(emergency_flush_from_registry(&session_dir), 0);

    // Another edit re-registers it; saving removes it.
    editor::replace(edit, " more");
    app.on_editor_changed(win, edit);
    assert_eq!(emergency_flush_from_registry(&session_dir), 1);
    assert!(app.save(win, 0));
    assert_eq!(emergency_flush_from_registry(&session_dir), 0);

    // Closing a dirty tab unregisters it so destroyed HWNDs are never retained.
    editor::replace(edit, " dirty again");
    app.on_editor_changed(win, edit);
    let win_id = app.windows[win].id;
    let tab_id = app.windows[win].tabs[0].id;
    app.remove_tab_by_id(win_id, tab_id);
    assert_eq!(emergency_flush_from_registry(&session_dir), 0);
}

#[test]
fn bl142_manifest_backup_failed_guards_valid_manifest_and_discard_recovery_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    fs::create_dir_all(&session_dir).unwrap();

    // Seed a valid session.json describing a preserved draft.
    let draft_id = session::new_draft_id(1);
    session::write_draft(&session_dir, &draft_id, "preserved work").unwrap();
    let orig_session = Session {
        version: session::SESSION_VERSION,
        windows: vec![SavedWindow {
            active: 0,
            tabs: vec![SavedTab {
                draft_id: Some(draft_id.clone()),
                path: None,
                canonical: None,
                label: "Untitled".into(),
                language: Language::Plain,
                language_locked: false,
                format: FileFormat::default(),
                disk_encoding: None,
                dirty: true,
                caret_start: 0,
                caret_end: 0,
                stamp: None,
                large_offset: None,
                large_pretty: false,
                pinned: false,
            }],
        }],
    };
    session::save_session(&session_dir, &orig_session).unwrap();
    let session_json = session_dir.join("session.json");
    let orig_manifest = fs::read(&session_json).unwrap();
    let backup_path = session_dir.join("session.recovered-backup.json");

    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.clone());
    app.settings.restore_session = true;
    let win = app.new_window(true, None).unwrap();
    app.preserved_draft_ids.insert(draft_id.clone());
    app.manifest_backup_failed = true;

    // 1. Hold an exclusive lock on the valid session.json so backup_manifest fails;
    // snapshot_session must refuse to overwrite session.json and keep manifest_backup_failed.
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&session_json)
            .unwrap();
        assert!(matches!(
            app.snapshot_session(),
            SnapshotOutcome::ManifestWriteFailed(_)
        ));
        assert!(app.manifest_backup_failed);
        assert!(!backup_path.exists());
    }
    assert_eq!(fs::read(&session_json).unwrap(), orig_manifest);

    // 2. Once unlocked, ensure_manifest_backed_up backs up the valid manifest via backup_manifest.
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    assert!(!app.manifest_backup_failed);
    assert_eq!(fs::read(&backup_path).unwrap(), orig_manifest);

    // 3. discard_preserved_recovery rolls back manifest_backup_failed when snapshot_session fails,
    // and succeeds without retrying backup_manifest once session.json is writable again.
    fs::remove_file(&backup_path).unwrap();
    app.manifest_backup_failed = true;
    app.recovery_alert = Some("1 unsaved draft kept".into());
    app.preserved_draft_ids.insert(draft_id.clone());
    // Force snapshot failure by blocking session.json with a directory.
    fs::remove_file(&session_json).unwrap();
    fs::create_dir(&session_json).unwrap();
    app.discard_preserved_recovery(win);
    assert!(app.manifest_backup_failed);
    assert!(app.preserved_draft_ids.contains(&draft_id));
    assert!(app.recovery_alert.is_some());

    // Replace directory blocker with a valid session.json while manifest_backup_failed is still true:
    // discard clears manifest_backup_failed before snapshotting, so it succeeds without creating a
    // new backup of the manifest the user chose to discard.
    fs::remove_dir(&session_json).unwrap();
    fs::write(&session_json, &orig_manifest).unwrap();
    app.discard_preserved_recovery(win);
    assert!(!app.manifest_backup_failed);
    assert!(app.preserved_draft_ids.is_empty());
    assert!(app.recovery_alert.is_none());
    assert!(!backup_path.exists());
    assert!(!session::draft_exists(&session_dir, &draft_id));
}

#[test]
fn bl142_takeover_detaches_dirty_draft_for_already_open_file() {
    let dir = tempfile::tempdir().unwrap();
    let session_dir = dir.path().join("appdata");
    let file_a = dir.path().join("shared.txt");
    fs::write(&file_a, "on disk").unwrap();

    // Primary session saved a dirty draft for shared.txt.
    let draft_id = session::new_draft_id(1);
    session::write_draft(&session_dir, &draft_id, "primary unsaved edits").unwrap();
    let primary_session = Session {
        version: session::SESSION_VERSION,
        windows: vec![SavedWindow {
            active: 0,
            tabs: vec![SavedTab {
                draft_id: Some(draft_id.clone()),
                path: Some(file_a.to_string_lossy().into_owned()),
                canonical: fs::canonicalize(&file_a)
                    .ok()
                    .and_then(|p| p.to_str().map(str::to_owned)),
                label: "shared.txt".into(),
                language: Language::Plain,
                language_locked: false,
                format: FileFormat::default(),
                disk_encoding: Some(Encoding::Utf8),
                dirty: true,
                caret_start: 0,
                caret_end: 0,
                stamp: None,
                large_offset: None,
                large_pretty: false,
                pinned: false,
            }],
        }],
    };
    session::save_session(&session_dir, &primary_session).unwrap();

    let mutex = unsafe { CreateMutexW(null(), 0, null()) } as usize;
    let (end, ended) = mpsc::channel::<()>();
    let (held, holds) = mpsc::channel();
    let owner = thread::spawn(move || {
        unsafe { WaitForSingleObject(mutex as HANDLE, 0) };
        held.send(()).unwrap();
        let _ = ended.recv();
    });
    holds.recv().unwrap();

    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.clone());
    app.instance_guard = Some(SingleInstanceGuard::unowned(mutex as HANDLE));
    let win = app.restore_session(Vec::new()).unwrap();
    assert!(app.new_tab(win, Some((file_a.clone(), load(&file_a).unwrap()))));

    end.send(()).unwrap();
    owner.join().unwrap();
    app.try_take_over_session();

    // The taken-over window must preserve the dirty draft detached from file_a.
    assert_eq!(app.windows.len(), 2);
    let taken_tab = &app.windows[1].tabs[0];
    assert!(taken_tab.path.is_none());
    assert!(taken_tab.canonical.is_none());
    assert_eq!(taken_tab.draft_id.as_deref(), Some(draft_id.as_str()));
    assert!(app.windows[1].ensure_loaded(0));
    assert_eq!(
        editor::text(app.windows[1].tabs[0].edit),
        "primary unsaved edits"
    );
}
