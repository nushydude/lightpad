//! Launch hand-off, session checkpoints and restore, the recovery banner, closing and update restart.

use super::*;

#[derive(Default)]
struct DraftMarks {
    /// Tab, new draft and the `draft_seq` whose text it holds.
    written: Vec<(u64, String, u64)>,
    cleared: Vec<u64>,
}

/// A snapshot being written on a thread. There is at most one, so writes stay in order.
pub(super) struct Autosaving {
    done: Receiver<SnapshotOutcome>,
    marks: DraftMarks,
    /// Another one came due meanwhile.
    again: bool,
}

fn lost_snapshot() -> SnapshotOutcome {
    SnapshotOutcome::ManifestWriteFailed("the background write stopped".into())
}

pub(super) struct CloseAttempt {
    window_id: u64,
    discarded_tabs: HashSet<u64>,
}

fn plural<'a>(count: usize, singular: &'a str, many: &'a str) -> &'a str {
    if count == 1 { singular } else { many }
}

fn count_drafts(count: usize) -> String {
    format!("{count} unsaved {}", plural(count, "draft", "drafts"))
}

fn untitled_draft_stub() -> SavedTab {
    SavedTab {
        draft_id: None,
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
    }
}

enum RecoveryTarget {
    Close { for_exit: bool },
    Update(PathBuf),
}

fn format_snapshot_error(outcome: &SnapshotOutcome) -> String {
    match outcome {
        SnapshotOutcome::Ok => String::new(),
        SnapshotOutcome::StorageUnavailable => "Session recovery folder is unavailable.".into(),
        SnapshotOutcome::DraftWriteFailed(errs) => {
            format!("Couldn't write unsaved drafts ({}).", errs.join("; "))
        }
        SnapshotOutcome::ManifestWriteFailed(err) => {
            format!("Couldn't write session manifest ({err}).")
        }
    }
}

#[derive(Default)]
struct RestoreCounts {
    restored_tabs: usize,
    restored_drafts: usize,
    missing_drafts: usize,
}

impl App {
    pub(super) fn has_pending_draft_writes(&self) -> bool {
        self.windows.iter().any(|win| {
            win.tabs.iter().any(|tab| {
                !tab.is_read_only()
                    && tab.needs_recovery()
                    && (tab.draft_id.is_none() || tab.saved_draft_seq != tab.draft_seq)
            })
        })
    }

    /// Whether this instance saves and restores the session: it may not when another one owns it.
    pub(super) fn keeps_session(&self) -> bool {
        self.settings.restore_session && self.session_dir.is_some()
    }

    pub(super) fn recovery_banner(&self) -> Option<(String, bool)> {
        if let Some(text) = &self.autosave.alert {
            return Some((text.clone(), false));
        }
        let can_open = !self.preserved_draft_ids.is_empty();
        self.recovery_alert.clone().map(|text| (text, can_open))
    }

    pub(super) fn sync_recovery_banner(&mut self) {
        let banner = self.recovery_banner();
        for win in &mut self.windows {
            if win.recovery_banner != banner {
                win.recovery_banner = banner.clone();
                win.layout();
            }
        }
    }

    fn record_recovery_failure(&mut self, dir: &Path, status: &SessionLoad) {
        let quarantine_note = match session::quarantine_manifest(dir) {
            Ok(Some(_)) => {
                self.manifest_backup_failed = false;
                " (manifest backed up)"
            }
            Ok(None) => {
                self.manifest_backup_failed = false;
                ""
            }
            Err(_) => {
                self.manifest_backup_failed = true;
                " (manifest backup failed)"
            }
        };
        let reason = match status {
            SessionLoad::UnsupportedVersion(v) => {
                format!(
                    "Previous session uses unsupported version v{v}; old drafts preserved{quarantine_note}"
                )
            }
            SessionLoad::Malformed(_) => {
                format!(
                    "Previous session file was malformed; old drafts preserved{quarantine_note}"
                )
            }
            SessionLoad::Unreadable(_) => {
                format!(
                    "Previous session file couldn't be read; old drafts preserved{quarantine_note}"
                )
            }
            SessionLoad::Missing | SessionLoad::Loaded(_) => return,
        };
        self.recovery_alert = Some(reason);
    }

    pub(super) fn dismiss_recovery_banner(&mut self, win_idx: usize) {
        let autosave = self.autosave.alert.take().is_some();
        if !autosave {
            self.recovery_alert = None;
        }
        self.sync_recovery_banner();
        if let Some(win) = self.windows.get_mut(win_idx) {
            win.notice = if autosave {
                "Edits are still not backed up — save your work".into()
            } else if self.preserved_draft_ids.is_empty() {
                "Recovery banner dismissed".into()
            } else {
                "Recovery banner hidden — old drafts remain preserved".into()
            };
            refresh(win.hwnd);
        }
    }

    pub(super) fn discard_preserved_recovery(&mut self, win_idx: usize) {
        let previous = std::mem::take(&mut self.preserved_draft_ids);
        let prev_alert = self.recovery_alert.take();
        let prev_backup_failed = std::mem::take(&mut self.manifest_backup_failed);
        if let Some(dir) = self.session_dir.clone() {
            if self.settings.restore_session {
                let outcome = self.snapshot_session();
                if outcome != SnapshotOutcome::Ok {
                    self.preserved_draft_ids = previous;
                    self.recovery_alert = prev_alert;
                    self.manifest_backup_failed = prev_backup_failed;
                    self.sync_recovery_banner();
                    if let Some(win) = self.windows.get_mut(win_idx) {
                        win.notice = format!(
                            "Couldn't discard recovery artifacts — {}",
                            format_snapshot_error(&outcome)
                        );
                        refresh(win.hwnd);
                    }
                    return;
                }
            }
            session::delete_backups(&dir);
            for id in &previous {
                session::delete_draft(&dir, id);
            }
        }
        self.sync_recovery_banner();
        if let Some(win) = self.windows.get_mut(win_idx) {
            win.notice = "Discarded old recovery artifacts".into();
            refresh(win.hwnd);
        }
    }

    pub(super) fn open_preserved_drafts(&mut self, win_idx: usize) {
        let Some(dir) = self.session_dir.clone() else {
            return;
        };
        let mut details = session::backup_tabs(&dir);
        let mut ids: Vec<String> = self.preserved_draft_ids.iter().cloned().collect();
        // IDs start with a timestamp: the newest draft of a file gets its path.
        ids.sort_unstable_by(|a, b| b.cmp(a));
        let mut opened = 0usize;
        let mut detached = Vec::new();
        for id in ids {
            let text = match session::read_draft(&dir, &id) {
                Ok(text) => text,
                Err(err) => {
                    if err.kind() == io::ErrorKind::NotFound {
                        self.preserved_draft_ids.remove(&id);
                    }
                    continue;
                }
            };
            let mut saved = details.remove(&id).unwrap_or_else(untitled_draft_stub);
            saved.draft_id = Some(id.clone());
            let mut file = None;
            if let Some(path) = &saved.path {
                let real = std::fs::canonicalize(path).ok();
                if self
                    .find_open_path(Path::new(path), real.as_deref())
                    .is_some()
                {
                    file = Some(file_label(Path::new(path)));
                    saved.path = None;
                }
            }
            if self.restore_draft_tab(win_idx, saved, &text) {
                detached.extend(file);
                self.preserved_draft_ids.remove(&id);
                opened += 1;
            }
        }
        let outcome = self.snapshot_session();
        let left = self.preserved_draft_ids.len();
        if left == 0 && self.settings.restore_session && outcome == SnapshotOutcome::Ok {
            session::delete_backups(&dir);
        }
        self.recovery_alert =
            (left > 0).then(|| format!("Couldn't open {}; kept on disk", count_drafts(left)));
        self.sync_recovery_banner();
        let mut notice = format!("Opened {}", count_drafts(opened));
        if !detached.is_empty() {
            notice.push_str(" · opened as Untitled because the file has a tab: ");
            notice.push_str(&detached.join(", "));
        }
        self.windows[win_idx].notice = notice;
        self.windows[win_idx].update_title();
        self.windows[win_idx].layout();
        self.run_validation_for_active(win_idx);
        refresh(self.windows[win_idx].hwnd);
    }

    pub(super) fn schedule_autosave(&mut self, win_idx: usize) {
        if !self.keeps_session() {
            return;
        }
        if self.has_pending_draft_writes() {
            let now = Instant::now();
            let since = *self.autosave.dirty_since.get_or_insert(now);
            let elapsed = now.saturating_duration_since(since);
            if elapsed >= self.autosave.max_interval {
                self.autosave(win_idx);
                return;
            }
            let remaining_ms = self
                .autosave
                .max_interval
                .saturating_sub(elapsed)
                .as_millis()
                .min(u128::from(AUTOSAVE_DEBOUNCE_MS)) as u32;
            if let Some(win) = self.windows.get(win_idx) {
                unsafe { SetTimer(win.hwnd, AUTOSAVE_TIMER, remaining_ms.max(50), None) };
            }
        } else if let Some(win) = self.windows.get(win_idx) {
            unsafe { SetTimer(win.hwnd, AUTOSAVE_TIMER, AUTOSAVE_DEBOUNCE_MS, None) };
        }
    }

    fn ensure_manifest_backed_up(&mut self, base_dir: &Path) -> Result<(), String> {
        if !self.manifest_backup_failed {
            return Ok(());
        }
        match session::backup_manifest(base_dir) {
            Ok(_) => {
                self.manifest_backup_failed = false;
                Ok(())
            }
            Err(err) => Err(format!("existing manifest backup failed: {err}")),
        }
    }

    /// Saves the session in the background, unless a recent failure is still being waited out.
    pub(super) fn autosave(&mut self, win_idx: usize) {
        if !self.keeps_session() {
            return;
        }
        if let Some((_, retry_at)) = self.autosave.retry {
            let wait = retry_at.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                self.arm_autosave(win_idx, wait);
                return;
            }
        }
        if let Some(running) = &mut self.autosave.saving {
            running.again = true;
            return;
        }
        let Some(base_dir) = self.session_dir.clone() else {
            return;
        };
        if let Err(err) = self.ensure_manifest_backed_up(&base_dir) {
            self.note_snapshot(&SnapshotOutcome::ManifestWriteFailed(err));
            return;
        }
        let (checkpoint, marks) = self.take_checkpoint(base_dir);
        self.autosave.dirty_since = None;
        let (send, done) = mpsc::channel();
        let worker = self.worker();
        self.autosave.saving = Some(Autosaving {
            done,
            marks,
            again: false,
        });
        let write = move || {
            if send.send(checkpoint.write()).is_ok() {
                worker.wake();
            }
        };
        if thread::Builder::new().spawn(write).is_err() {
            self.poll_autosave();
        }
    }

    fn arm_autosave(&self, win_idx: usize, wait: Duration) {
        if let Some(win) = self.windows.get(win_idx) {
            unsafe {
                SetTimer(
                    win.hwnd,
                    AUTOSAVE_TIMER,
                    wait.as_millis().max(50) as u32,
                    None,
                )
            };
        }
    }

    /// Warns about the first failure of a run, and spaces out the attempts that follow.
    fn note_snapshot(&mut self, outcome: &SnapshotOutcome) {
        if *outcome == SnapshotOutcome::Ok {
            if self.autosave.retry.take().is_some() && self.autosave.alert.take().is_some() {
                self.sync_recovery_banner();
            }
            return;
        }
        let failures = self.autosave.retry.map_or(0, |(count, _)| count) + 1;
        let wait = (AUTOSAVE_MAX_WAIT * (1 << (failures - 1).min(4))).min(AUTOSAVE_MAX_BACKOFF);
        self.autosave.retry = Some((failures, Instant::now() + wait));
        self.arm_autosave(0, wait);
        if failures == 1 {
            self.autosave.alert = Some(format!(
                "Unsaved edits are not backed up. {}",
                format_snapshot_error(outcome)
            ));
            self.sync_recovery_banner();
        }
    }

    /// Saves the session before returning. For closing and other steps that rely on it.
    pub(super) fn snapshot_session(&mut self) -> SnapshotOutcome {
        self.settle_autosave();
        if !self.settings.restore_session {
            return SnapshotOutcome::Ok;
        }
        let Some(base_dir) = self.session_dir.clone() else {
            return SnapshotOutcome::StorageUnavailable;
        };
        if let Err(err) = self.ensure_manifest_backed_up(&base_dir) {
            let outcome = SnapshotOutcome::ManifestWriteFailed(err);
            self.note_snapshot(&outcome);
            return outcome;
        }
        let (checkpoint, marks) = self.take_checkpoint(base_dir);
        self.autosave.dirty_since = None;
        let outcome = checkpoint.write();
        self.finish_checkpoint(marks, &outcome);
        outcome
    }

    /// Collects what a snapshot writes. Reads the text of changed tabs, but writes nothing.
    fn take_checkpoint(&self, base_dir: PathBuf) -> (Checkpoint, DraftMarks) {
        let mut windows_out = Vec::with_capacity(self.windows.len());
        let mut drafts = Vec::new();
        let mut marks = DraftMarks::default();

        for win in &self.windows {
            let multi = win.tabs.len() > 1;
            let mut tabs_out = Vec::with_capacity(win.tabs.len());
            let mut active_out = 0usize;
            for (orig_idx, tab) in win.tabs.iter().enumerate() {
                let is_active = orig_idx == win.active;
                if multi && tab.is_blank_untitled() && !is_active {
                    if tab.draft_id.is_some() {
                        marks.cleared.push(tab.id);
                    }
                    continue;
                }
                if is_active {
                    active_out = tabs_out.len();
                }
                let path_str = tab.path.as_ref().map(|p| p.to_string_lossy().into_owned());
                let canonical = tab.canonical.as_ref();
                let canonical = canonical.and_then(|p| p.to_str()).map(str::to_owned);
                match &tab.mode {
                    // The entry it came from still says all there is to know, except when an
                    // in-memory hibernated dirty tab has not been flushed to a draft yet.
                    Mode::Unloaded(unloaded) => {
                        let mut saved = SavedTab {
                            language: tab.language,
                            language_locked: tab.language_locked,
                            pinned: tab.pinned,
                            ..unloaded.saved.clone()
                        };
                        if let Some(text) = unloaded.hibernated_text.as_deref() {
                            let kept = tab.draft_id.clone().filter(|id| {
                                tab.saved_draft_seq == tab.draft_seq
                                    && session::draft_exists(&base_dir, id)
                            });
                            let id = kept.unwrap_or_else(|| {
                                let id = session::new_draft_id(tab.id);
                                drafts.push(NewDraft {
                                    id: id.clone(),
                                    label: tab.label.clone(),
                                    text: text.to_owned(),
                                });
                                marks.written.push((tab.id, id.clone(), tab.draft_seq));
                                id
                            });
                            saved.draft_id = Some(id);
                            saved.dirty = true;
                        }
                        tabs_out.push(saved);
                    }
                    Mode::View { start, pretty, .. } => {
                        if tab.draft_id.is_some() {
                            marks.cleared.push(tab.id);
                        }
                        if path_str.is_some() {
                            tabs_out.push(SavedTab {
                                draft_id: None,
                                path: path_str,
                                canonical,
                                label: tab.label.clone(),
                                language: tab.language,
                                language_locked: tab.language_locked,
                                format: tab.format,
                                disk_encoding: tab.disk_encoding.or(Some(tab.format.encoding())),
                                dirty: false,
                                caret_start: 0,
                                caret_end: 0,
                                stamp: None,
                                large_offset: Some(*start),
                                large_pretty: *pretty,
                                pinned: tab.pinned,
                            });
                        }
                    }
                    Mode::Edit { stamp } => {
                        let needs_draft = tab.needs_recovery();
                        let sel = editor::selection(tab.edit);
                        let saved_stamp = stamp.as_ref().map(SavedStamp::from);
                        let next_draft_id = if needs_draft {
                            let kept = tab.draft_id.clone().filter(|id| {
                                tab.saved_draft_seq == tab.draft_seq
                                    && session::draft_exists(&base_dir, id)
                            });
                            kept.or_else(|| {
                                let id = session::new_draft_id(tab.id);
                                drafts.push(NewDraft {
                                    id: id.clone(),
                                    label: tab.label.clone(),
                                    text: editor::text(tab.edit),
                                });
                                marks.written.push((tab.id, id.clone(), tab.draft_seq));
                                Some(id)
                            })
                        } else {
                            if tab.draft_id.is_some() {
                                marks.cleared.push(tab.id);
                            }
                            None
                        };
                        tabs_out.push(SavedTab {
                            draft_id: next_draft_id,
                            path: path_str,
                            canonical,
                            label: tab.label.clone(),
                            language: tab.language,
                            language_locked: tab.language_locked,
                            format: tab.format,
                            disk_encoding: tab.disk_encoding,
                            dirty: needs_draft,
                            caret_start: sel.start,
                            caret_end: sel.end,
                            stamp: saved_stamp,
                            large_offset: None,
                            large_pretty: false,
                            pinned: tab.pinned,
                        });
                    }
                }
            }
            if !tabs_out.is_empty() {
                windows_out.push(SavedWindow {
                    active: active_out.min(tabs_out.len() - 1),
                    tabs: tabs_out,
                });
            }
        }

        let checkpoint = Checkpoint {
            base_dir,
            session: Session {
                version: session::SESSION_VERSION,
                windows: windows_out,
            },
            drafts,
            preserve: self.preserved_draft_ids.clone(),
        };
        (checkpoint, marks)
    }

    /// Records what a snapshot wrote, or warns that it could not.
    fn finish_checkpoint(&mut self, marks: DraftMarks, outcome: &SnapshotOutcome) {
        if *outcome == SnapshotOutcome::Ok {
            let mut tabs: HashMap<u64, &mut Tab> = self
                .windows
                .iter_mut()
                .flat_map(|win| &mut win.tabs)
                .map(|tab| (tab.id, tab))
                .collect();
            for (tab_id, id, seq) in marks.written {
                if let Some(tab) = tabs.get_mut(&tab_id) {
                    tab.draft_id = Some(id.clone());
                    tab.saved_draft_seq = seq;
                    if let Some(unloaded) = tab.unloaded_mut() {
                        unloaded.saved.draft_id = Some(id);
                        unloaded.saved.dirty = true;
                    }
                    sync_dirty_tab(tab);
                }
            }
            for tab_id in marks.cleared {
                if let Some(tab) = tabs.get_mut(&tab_id) {
                    tab.draft_id = None;
                    sync_dirty_tab(tab);
                }
            }
        }
        self.note_snapshot(outcome);
    }

    /// Takes the result of a background snapshot if it is there.
    pub(super) fn poll_autosave(&mut self) {
        let Some(running) = &self.autosave.saving else {
            return;
        };
        let outcome = match running.done.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => lost_snapshot(),
        };
        self.finish_autosave(outcome);
    }

    /// Waits for a background snapshot. Needed before anything else changes the session folder or
    /// drops a draft, or that snapshot could bring the draft back.
    pub(super) fn settle_autosave(&mut self) {
        if let Some(running) = &self.autosave.saving {
            let outcome = running.done.recv().unwrap_or_else(|_| lost_snapshot());
            self.finish_autosave(outcome);
        }
    }

    fn finish_autosave(&mut self, outcome: SnapshotOutcome) {
        let Some(running) = self.autosave.saving.take() else {
            return;
        };
        self.finish_checkpoint(running.marks, &outcome);
        if running.again {
            // By timer, as whoever waited for this snapshot needs none to be in flight now.
            self.arm_autosave(0, Duration::ZERO);
        }
    }

    fn restore_draft_tab(&mut self, win_idx: usize, saved: SavedTab, text: &str) -> bool {
        if !self.new_tab(win_idx, None) {
            return false;
        }
        let syntax_highlight = self.windows[win_idx].syntax_highlight;
        let dark = self.windows[win_idx].dark;
        let Some(tab) = self.windows[win_idx].selected_mut() else {
            return false;
        };
        let file = saved
            .path
            .as_deref()
            .map(|path| DraftFile::read(Path::new(path)));
        fill_draft_tab(tab, saved, file, text, syntax_highlight, dark);
        true
    }

    /// Takes over the session once the instance that kept it is gone.
    pub(super) fn try_take_over_session(&mut self) {
        // A dialog may belong to a window that this would close.
        let busy = self
            .windows
            .iter()
            .any(|win| unsafe { IsWindowEnabled(win.hwnd) } == 0);
        let owns = |guard: &mut SingleInstanceGuard| guard.acquire();
        if busy || !self.instance_guard.as_mut().is_some_and(owns) {
            return;
        }
        unsafe { KillTimer(self.notify_hwnd, TAKEOVER_TIMER) };
        self.session_dir = self.unowned_session.take();
        self.autosave.alert = None;
        set_crash_owns_session(true);
        self.claim_handoff_title();
        let before = self.windows.len();
        self.restore_session(Vec::new());
        if self.windows.len() > before {
            let blank = self.windows[..before].iter().position(|win| {
                win.pending == 0 && matches!(&win.tabs[..], [tab] if tab.is_blank_untitled())
            });
            let notice = self.windows[0].notice.clone();
            self.windows[before].notice = notice;
            if let Some(blank) = blank {
                self.destroy_window(blank);
            }
        }
        for index in 0..self.windows.len() {
            self.windows[index].layout();
            self.schedule_autosave(index);
        }
    }

    pub(super) fn restore_session(&mut self, cli_paths: Vec<PathBuf>) -> Option<usize> {
        if self
            .instance_guard
            .as_ref()
            .is_some_and(|guard| !guard.owns_session())
        {
            // Writing here would prune the drafts of the instance that owns the folder.
            self.unowned_session = self.session_dir.take();
            if !self.notify_hwnd.is_null() {
                unsafe { SetTimer(self.notify_hwnd, TAKEOVER_TIMER, 2_000, None) };
            }
            if self.settings.restore_session {
                self.autosave.alert = Some(
                    "Another Lightpad is running and keeps the session. Edits here are not backed up; save your work."
                        .into(),
                );
            }
        }
        let base_dir = self.session_dir.clone();
        // Every draft on disk that no tab reopens below stays preserved, whatever the reason.
        if let Some(dir) = base_dir.as_deref() {
            self.preserved_draft_ids = session::list_draft_ids(dir);
        }
        let saved = self.load_saved_session(base_dir.as_deref());
        let taking_over = !self.windows.is_empty();
        let mut counts = RestoreCounts::default();
        let mut saved_draft_ids = Vec::new();

        if let Some(session) = saved {
            saved_draft_ids.extend(
                session
                    .windows
                    .iter()
                    .flat_map(|win| &win.tabs)
                    .filter_map(|tab| tab.draft_id.clone()),
            );
            for saved_win in session.windows {
                self.restore_saved_window(saved_win, base_dir.as_ref(), taking_over, &mut counts);
            }
        }

        if self.windows.is_empty() {
            self.new_window(true, None)?;
        }
        self.finalize_session_restore(base_dir.as_deref(), &saved_draft_ids, counts);
        if !cli_paths.is_empty() {
            self.open_paths(0, cli_paths);
        }
        Some(0)
    }

    fn load_saved_session(&mut self, base_dir: Option<&Path>) -> Option<Session> {
        if !self.settings.restore_session {
            return None;
        }
        let dir = base_dir?;
        match session::load_session_status(dir) {
            SessionLoad::Loaded(session) => Some(session),
            SessionLoad::Missing => None,
            status @ (SessionLoad::Unreadable(_)
            | SessionLoad::Malformed(_)
            | SessionLoad::UnsupportedVersion(_)) => {
                self.record_recovery_failure(dir, &status);
                None
            }
        }
    }

    fn restore_saved_window(
        &mut self,
        saved_win: SavedWindow,
        base_dir: Option<&PathBuf>,
        taking_over: bool,
        counts: &mut RestoreCounts,
    ) {
        if saved_win.tabs.is_empty() {
            return;
        }
        let Some(win_idx) = self.new_window(false, None) else {
            return;
        };
        let mut active_target = 0usize;
        for (saved_i, mut saved_tab) in saved_win.tabs.into_iter().enumerate() {
            let id = saved_tab.draft_id.as_deref();
            let gone = id.is_some_and(|id| {
                base_dir
                    .map(PathBuf::as_path)
                    .is_none_or(|dir| session::draft_is_gone(dir, id))
            });
            if gone || (saved_tab.dirty && id.is_none()) {
                // The app stopped after the work was saved or closed, and before the
                // session could say so.
                let retired = id.zip(base_dir.map(PathBuf::as_path));
                if !retired.is_some_and(|(id, dir)| session::draft_is_retired(dir, id)) {
                    counts.missing_drafts += 1;
                }
                saved_tab.draft_id = None;
                if saved_tab.path.is_none() {
                    continue;
                }
                saved_tab.dirty = false;
            }
            if taking_over {
                if let Some(path) = saved_tab.path.clone() {
                    let stored_canonical = saved_tab.canonical.as_deref().map(PathBuf::from);
                    let real = stored_canonical.or_else(|| std::fs::canonicalize(&path).ok());
                    if self
                        .find_open_path(Path::new(&path), real.as_deref())
                        .is_some()
                    {
                        if saved_tab.draft_id.is_none() {
                            continue;
                        }
                        // Detach the draft so it preserves unsaved text without duplicating the open file path.
                        saved_tab.path = None;
                        saved_tab.canonical = None;
                        saved_tab.stamp = None;
                    }
                }
            }
            let unread = saved_tab.path.is_some() || saved_tab.draft_id.is_some();
            let tab = if let (true, Some(dir)) = (unread, base_dir) {
                counts.restored_tabs += 1;
                counts.restored_drafts += usize::from(saved_tab.draft_id.is_some());
                let indent = self.format_options.indent;
                Tab::unread(self.id(), saved_tab, dir.clone(), indent)
            } else {
                let edit = self.windows[win_idx].create_editor(self.instance);
                if edit.is_null() {
                    continue;
                }
                let mut tab = Tab::new(self.id(), edit);
                tab.pinned = saved_tab.pinned;
                tab
            };
            let window = &mut self.windows[win_idx];
            if saved_i == saved_win.active {
                active_target = window.tabs.len();
            }
            window.tabs.push(tab);
        }

        if taking_over && self.windows[win_idx].tabs.is_empty() {
            self.destroy_window(win_idx);
            return;
        }
        if self.windows[win_idx].tabs.is_empty() {
            self.new_tab(win_idx, None);
        } else {
            self.windows[win_idx].activate(active_target);
        }
        self.windows[win_idx].update_title();
        self.windows[win_idx].layout();
        self.run_validation_for_active(win_idx);
    }

    fn finalize_session_restore(
        &mut self,
        base_dir: Option<&Path>,
        saved_draft_ids: &[String],
        counts: RestoreCounts,
    ) {
        for tab in self.windows.iter().flat_map(|win| &win.tabs) {
            if let Some(id) = &tab.draft_id {
                self.preserved_draft_ids.remove(id);
            }
        }
        if let Some(dir) = base_dir {
            // The next snapshot drops these tabs, so keep their details with the drafts. With
            // restore off the manifest was not read, but may still describe them.
            if ((!self.settings.restore_session && !self.preserved_draft_ids.is_empty())
                || saved_draft_ids
                    .iter()
                    .any(|id| self.preserved_draft_ids.contains(id)))
                && session::backup_manifest(dir).is_err()
            {
                self.manifest_backup_failed = true;
            }
        }
        if counts.missing_drafts > 0 && self.recovery_alert.is_none() {
            self.recovery_alert = Some(format!(
                "{} saved {} couldn't be restored from disk",
                counts.missing_drafts,
                plural(counts.missing_drafts, "draft", "drafts"),
            ));
        }
        if !self.preserved_draft_ids.is_empty() && self.recovery_alert.is_none() {
            self.recovery_alert = Some(format!(
                "{} kept from an earlier session",
                count_drafts(self.preserved_draft_ids.len())
            ));
        }
        self.sync_recovery_banner();

        if counts.restored_tabs > 0 || counts.missing_drafts > 0 {
            let mut parts = Vec::new();
            if counts.restored_tabs > 0 {
                let tab_word = plural(counts.restored_tabs, "tab", "tabs");
                if counts.restored_drafts > 0 {
                    parts.push(format!(
                        "Restored {} {tab_word} ({})",
                        counts.restored_tabs,
                        count_drafts(counts.restored_drafts),
                    ));
                } else {
                    parts.push(format!("Restored {} {tab_word}", counts.restored_tabs));
                }
            }
            if counts.missing_drafts > 0 {
                parts.push(format!(
                    "{} unreadable {}",
                    counts.missing_drafts,
                    plural(counts.missing_drafts, "draft", "drafts"),
                ));
            }
            self.windows[0].set_notice(parts.join(" · "));
        }
    }

    pub(super) fn next_close_window_dirty(
        &mut self,
        window_id: u64,
    ) -> Option<(HWND, u64, String)> {
        let win_idx = self.index_by_id(window_id)?;
        let already_for_window = self
            .close_attempt
            .as_ref()
            .is_some_and(|a| a.window_id == window_id);
        if !already_for_window {
            self.close_attempt = Some(CloseAttempt {
                window_id,
                discarded_tabs: HashSet::new(),
            });
        }
        let found_idx = {
            let discarded = &self
                .close_attempt
                .as_ref()
                .expect("close_attempt initialized")
                .discarded_tabs;
            self.windows[win_idx]
                .tabs
                .iter()
                .position(|tab| tab.dirty() && !discarded.contains(&tab.id))
        };
        if let Some(tab_idx) = found_idx {
            self.windows[win_idx].activate(tab_idx);
            let tab = &self.windows[win_idx].tabs[tab_idx];
            Some((self.windows[win_idx].hwnd, tab.id, tab.label.clone()))
        } else {
            self.close_attempt = None;
            self.destroy_window(win_idx);
            None
        }
    }

    pub(super) fn record_close_window_discard(&mut self, window_id: u64, tab_id: u64) {
        if self.index_by_id(window_id).is_none() {
            self.close_attempt = None;
            return;
        }
        let attempt = self.close_attempt.get_or_insert_with(|| CloseAttempt {
            window_id,
            discarded_tabs: HashSet::new(),
        });
        if attempt.window_id != window_id {
            attempt.window_id = window_id;
            attempt.discarded_tabs.clear();
        }
        attempt.discarded_tabs.insert(tab_id);
        self.deferred
            .push_front(ModalTask::CloseWindowFlow { window_id });
    }

    fn first_recovery_tab(&self, preferred_window_id: u64) -> Option<(u64, u64)> {
        if let Some(win_idx) = self.index_by_id(preferred_window_id) {
            let win = &self.windows[win_idx];
            if let Some(tab) = win.selected().filter(|t| t.needs_recovery()) {
                return Some((win.id, tab.id));
            }
            if let Some(tab) = win.tabs.iter().find(|t| t.needs_recovery()) {
                return Some((win.id, tab.id));
            }
        }
        for win in &self.windows {
            if let Some(tab) = win.tabs.iter().find(|t| t.needs_recovery()) {
                return Some((win.id, tab.id));
            }
        }
        None
    }

    fn snapshot_or_error(&mut self, has_unsaved: bool) -> Option<String> {
        let outcome = self.snapshot_session();
        (has_unsaved && outcome != SnapshotOutcome::Ok).then(|| format_snapshot_error(&outcome))
    }

    fn handle_recovery_choice(
        &mut self,
        window_id: u64,
        target: RecoveryTarget,
        choice: Option<RecoveryCloseChoice>,
    ) {
        match choice {
            None => {
                if let Some(idx) = self.index_by_id(window_id) {
                    let msg = match target {
                        RecoveryTarget::Close { .. } => {
                            "Close cancelled — unsaved edits preserved in editor"
                        }
                        RecoveryTarget::Update(_) => {
                            "Update restart cancelled — unsaved edits preserved"
                        }
                    };
                    self.windows[idx].set_notice(msg);
                }
            }
            Some(RecoveryCloseChoice::Retry) => match target {
                RecoveryTarget::Close { for_exit } => {
                    self.finish_recovery_close_save(window_id, for_exit);
                }
                RecoveryTarget::Update(exe) => self.begin_update_restart(window_id, exe),
            },
            Some(RecoveryCloseChoice::SaveAs) => {
                if let Some((dirty_win_id, tab_id)) = self.first_recovery_tab(window_id) {
                    let then = match target {
                        RecoveryTarget::Close { for_exit } => AfterSave::CloseRecoveryRetry {
                            window_id,
                            for_exit,
                        },
                        RecoveryTarget::Update(exe) => {
                            AfterSave::RestartUpdateRecoveryRetry { window_id, exe }
                        }
                    };
                    self.deferred.push_front(ModalTask::SaveFlow {
                        window_id: dirty_win_id,
                        tab_id,
                        save_as: true,
                        then,
                    });
                } else {
                    match target {
                        RecoveryTarget::Close { for_exit } => {
                            self.finish_recovery_close_save(window_id, for_exit);
                        }
                        RecoveryTarget::Update(exe) => self.begin_update_restart(window_id, exe),
                    }
                }
            }
            Some(RecoveryCloseChoice::Discard) => match target {
                RecoveryTarget::Close { for_exit: true } => self.close_all_windows_immediately(),
                RecoveryTarget::Close { for_exit: false } => {
                    if let Some(idx) = self.index_by_id(window_id) {
                        self.destroy_window(idx);
                    }
                }
                RecoveryTarget::Update(exe) => self.execute_update_relaunch(&exe),
            },
        }
    }

    pub(super) fn handle_close_recovery_choice(
        &mut self,
        window_id: u64,
        for_exit: bool,
        choice: Option<RecoveryCloseChoice>,
    ) {
        self.handle_recovery_choice(window_id, RecoveryTarget::Close { for_exit }, choice);
    }

    pub(super) fn finish_recovery_close_save(&mut self, window_id: u64, for_exit: bool) {
        if for_exit {
            self.exit_app();
        } else if let Some(idx) = self.index_by_id(window_id) {
            self.queue_close_window(idx);
        }
    }

    pub(super) fn begin_update_restart(&mut self, window_id: u64, exe: PathBuf) {
        if self.keeps_session() {
            let has_unsaved = self
                .windows
                .iter()
                .any(|w| w.tabs.iter().any(Tab::needs_recovery));
            let err = self.snapshot_or_error(has_unsaved);
            self.save_settings();
            if let Some(reason) = err {
                self.deferred.push_front(ModalTask::UpdateRecoveryFailed {
                    window_id,
                    exe,
                    reason,
                });
                return;
            }
            self.execute_update_relaunch(&exe);
            return;
        }
        self.update_discarded_tabs.clear();
        self.deferred
            .push_front(ModalTask::RestartAfterSaves { window_id, exe });
    }

    pub(super) fn next_update_restart_dirty(
        &mut self,
        exe: &Path,
    ) -> Option<(u64, HWND, u64, String)> {
        for win_idx in 0..self.windows.len() {
            let found_idx = self.windows[win_idx]
                .tabs
                .iter()
                .position(|tab| tab.dirty() && !self.update_discarded_tabs.contains(&tab.id));
            if let Some(tab_idx) = found_idx {
                self.windows[win_idx].activate(tab_idx);
                let w = &self.windows[win_idx];
                let tab = &w.tabs[tab_idx];
                return Some((w.id, w.hwnd, tab.id, tab.label.clone()));
            }
        }
        self.update_discarded_tabs.clear();
        self.execute_update_relaunch(exe);
        None
    }

    pub(super) fn handle_update_recovery_choice(
        &mut self,
        window_id: u64,
        exe: PathBuf,
        choice: Option<RecoveryCloseChoice>,
    ) {
        self.handle_recovery_choice(window_id, RecoveryTarget::Update(exe), choice);
    }

    fn perform_relaunch(&mut self, exe: &Path) -> Result<(), String> {
        #[cfg(test)]
        {
            self.test_hooks.relaunch_calls.push(exe.to_path_buf());
            if let Some(res) = self.test_hooks.relaunch_results.pop_front() {
                return res;
            }
        }
        update::relaunch(exe)
    }

    pub(super) fn execute_update_relaunch(&mut self, exe: &Path) {
        match self.perform_relaunch(exe) {
            Ok(()) => {
                self.shutting_down_for_update = true;
                if !self.notify_hwnd.is_null() {
                    unsafe { DestroyWindow(self.notify_hwnd) };
                    self.notify_hwnd = null_mut();
                }
                self.save_settings();
                while !self.windows.is_empty() {
                    self.destroy_window(0);
                }
                // Last: the new instance reads the session folder as soon as it gets the mutex.
                self.instance_guard = None;
            }
            Err(error) => {
                self.shutting_down_for_update = false;
                self.ensure_handoff_alive();
                let target = self
                    .last_active_window
                    .and_then(|id| self.index_by_id(id))
                    .or_else(|| (!self.windows.is_empty()).then_some(0));
                if let Some(idx) = target {
                    let hwnd = self.windows[idx].hwnd;
                    self.windows[idx].notice = error.clone();
                    self.push_alert(hwnd, error);
                }
            }
        }
    }

    pub(super) fn queue_close_window(&mut self, win_idx: usize) {
        let Some(win) = self.windows.get(win_idx) else {
            return;
        };
        let window_id = win.id;
        if self.keeps_session() && self.windows.len() == 1 {
            let has_unsaved = win.tabs.iter().any(Tab::needs_recovery);
            if let Some(reason) = self.snapshot_or_error(has_unsaved) {
                self.deferred.push_back(ModalTask::CloseRecoveryFailed {
                    window_id,
                    reason,
                    for_exit: false,
                });
                return;
            }
            self.destroy_window(win_idx);
            return;
        }
        if win.tabs.iter().any(Tab::dirty) {
            self.deferred
                .push_back(ModalTask::CloseWindowFlow { window_id });
        } else {
            self.destroy_window(win_idx);
        }
    }

    fn close_all_windows_immediately(&mut self) {
        self.settle_autosave();
        self.save_settings();
        self.close_attempt = None;
        for win in &mut self.windows {
            win.cancel_pending();
        }
        let windows = std::mem::take(&mut self.windows);
        for mut window in windows {
            if !window.hwnd.is_null() && unsafe { IsWindow(window.hwnd) != 0 } {
                unsafe { DestroyWindow(window.hwnd) };
            }
            window.hwnd = null_mut();
        }
        unsafe { PostQuitMessage(0) };
    }

    pub(super) fn end_session_blocker(&mut self) -> Option<&'static str> {
        let mut tabs = self.windows.iter().flat_map(|win| &win.tabs);
        if !self.keeps_session() {
            return tabs
                .any(Tab::dirty)
                .then_some("Lightpad has unsaved changes. Save or close them first.");
        }
        if self.session_saved_for_shutdown {
            return None;
        }
        let has_unsaved = tabs.any(Tab::needs_recovery);
        let saved = self.snapshot_session() == SnapshotOutcome::Ok;
        if saved {
            self.session_saved_for_shutdown = true;
        }
        (has_unsaved && !saved)
            .then_some("Lightpad couldn't save your unsaved changes for the next start.")
    }

    pub(super) fn exit_app(&mut self) {
        let has_unsaved = self
            .windows
            .iter()
            .any(|w| w.tabs.iter().any(Tab::needs_recovery));
        if let Some(reason) = self.snapshot_or_error(has_unsaved) {
            if let Some(win) = self.windows.first() {
                let window_id = win.id;
                self.deferred.push_back(ModalTask::CloseRecoveryFailed {
                    window_id,
                    reason,
                    for_exit: true,
                });
            }
            return;
        }
        self.close_all_windows_immediately();
    }

    pub(super) fn destroy_window(&mut self, win_idx: usize) {
        self.settle_autosave();
        self.save_settings();
        if self.close_attempt.as_ref().is_some_and(|a| {
            self.windows
                .get(win_idx)
                .is_some_and(|w| w.id == a.window_id)
        }) {
            self.close_attempt = None;
        }
        let mut window = self.windows.remove(win_idx);
        window.cancel_pending();
        if let (false, Some(dir)) = (self.settings.restore_session, &self.session_dir) {
            for id in window.tabs.iter().filter_map(|tab| tab.draft_id.as_ref()) {
                session::delete_draft(dir, id);
            }
        }
        for tab in &window.tabs {
            unregister_dirty_tab(tab.id);
        }
        unsafe {
            DestroyWindow(window.hwnd);
            window.hwnd = null_mut();
            if self.windows.is_empty() {
                PostQuitMessage(0);
            }
        }
        if !self.windows.is_empty() && self.keeps_session() && !self.shutting_down_for_update {
            let _ = self.snapshot_session();
        }
    }
}
