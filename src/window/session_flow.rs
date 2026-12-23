//! Launch hand-off, session checkpoints and restore, the recovery banner, closing and update restart.

use super::*;

/// The single-instance mutex. An instance that does not own it keeps it open to notice when the
/// owner is gone.
pub(super) struct SingleInstanceGuard {
    mutex: HANDLE,
    owned: bool,
}

impl SingleInstanceGuard {
    /// False when another Lightpad holds the mutex, and with it the session folder.
    fn owns_session(&self) -> bool {
        self.owned
    }

    pub(super) fn owned(mutex: HANDLE) -> Self {
        Self { mutex, owned: true }
    }

    pub(super) fn unowned(mutex: HANDLE) -> Self {
        Self {
            mutex,
            owned: false,
        }
    }

    /// Takes the mutex if its owner is gone. Only the thread that calls this owns it.
    fn acquire(&mut self) -> bool {
        if !self.owned && !self.mutex.is_null() {
            let waited = unsafe { WaitForSingleObject(self.mutex, 0) };
            self.owned = waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED;
        }
        self.owned
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.mutex.is_null() {
            unsafe {
                if self.owned {
                    ReleaseMutex(self.mutex);
                }
                CloseHandle(self.mutex);
            }
        }
    }
}

pub(super) struct LaunchArgs {
    pub(super) relaunch: bool,
    pub(super) paths: Vec<PathBuf>,
}

pub(super) fn parse_launch_args(
    args: impl IntoIterator<Item = OsString>,
    cwd: Option<&Path>,
) -> LaunchArgs {
    let mut relaunch = false;
    let mut paths = Vec::new();
    for raw in args {
        if raw.to_string_lossy() == "--relaunch" {
            relaunch = true;
            continue;
        }
        if raw.is_empty() {
            continue;
        }
        let path = PathBuf::from(raw);
        if path.is_relative() {
            if let Some(dir) = cwd {
                paths.push(dir.join(&path));
                continue;
            }
        }
        paths.push(path);
    }
    LaunchArgs { relaunch, paths }
}

pub(super) fn encode_handoff_paths(paths: &[PathBuf]) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    if paths.is_empty() {
        return Vec::new();
    }
    let mut units: Vec<u16> = Vec::new();
    for (idx, path) in paths.iter().enumerate() {
        if idx > 0 {
            units.push(0);
        }
        units.extend(path.as_os_str().encode_wide());
    }
    let mut bytes = Vec::with_capacity(units.len() * 2);
    for u in units {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    bytes
}

pub(super) fn decode_handoff_paths(bytes: &[u8]) -> Vec<PathBuf> {
    if bytes.is_empty() || bytes.len() % 2 != 0 {
        return Vec::new();
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    units
        .split(|&u| u == 0)
        .filter(|seg| !seg.is_empty())
        .map(|seg| PathBuf::from(OsString::from_wide(seg)))
        .collect()
}

fn try_send_handoff(paths: &[PathBuf]) -> bool {
    let payload = encode_handoff_paths(paths);
    let cds = COPYDATASTRUCT {
        dwData: IPC_ACTIVATE_MAGIC,
        cbData: payload.len() as u32,
        lpData: if payload.is_empty() {
            null_mut()
        } else {
            payload.as_ptr() as *mut _
        },
    };
    for attempt in 0..20 {
        let target = unsafe {
            FindWindowExW(
                HWND_MESSAGE,
                null_mut(),
                NOTIFY_CLASS_NAME,
                NOTIFY_WINDOW_TITLE,
            )
        };
        if !target.is_null() {
            let mut pid: u32 = 0;
            unsafe { GetWindowThreadProcessId(target, &mut pid) };
            if pid != 0 {
                unsafe { AllowSetForegroundWindow(pid) };
            }
            let mut result: usize = 0;
            let sent = unsafe {
                SendMessageTimeoutW(
                    target,
                    WM_COPYDATA,
                    0,
                    &cds as *const COPYDATASTRUCT as isize,
                    SMTO_ABORTIFHUNG,
                    3_000,
                    &mut result,
                )
            };
            if sent != 0 && result == 1 {
                return true;
            }
            return false;
        }
        if attempt < 19 {
            thread::sleep(Duration::from_millis(25));
        }
    }
    false
}

/// `None` once another instance took over the launch. The guard is empty if this process has to
/// run beside one that did not answer.
pub(super) fn acquire_or_handoff(launch: &LaunchArgs) -> Option<SingleInstanceGuard> {
    let mutex = unsafe { CreateMutexW(null(), 1, SINGLE_INSTANCE_MUTEX) };
    if mutex.is_null() {
        return Some(SingleInstanceGuard::unowned(mutex));
    }
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if !already_exists {
        return Some(SingleInstanceGuard::owned(mutex));
    }
    if launch.relaunch {
        let waited = unsafe { WaitForSingleObject(mutex, 15_000) };
        if waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED {
            return Some(SingleInstanceGuard::owned(mutex));
        }
        return Some(SingleInstanceGuard::unowned(mutex));
    }
    if try_send_handoff(&launch.paths) {
        unsafe { CloseHandle(mutex) };
        return None;
    }
    let waited = unsafe { WaitForSingleObject(mutex, 500) };
    if waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED {
        return Some(SingleInstanceGuard::owned(mutex));
    }
    if try_send_handoff(&launch.paths) {
        unsafe { CloseHandle(mutex) };
        return None;
    }
    Some(SingleInstanceGuard::unowned(mutex))
}

/// What a finished snapshot changes on the tabs it covered.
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

fn count_drafts(count: usize) -> String {
    let word = if count == 1 { "draft" } else { "drafts" };
    format!("{count} unsaved {word}")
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

impl App {
    fn handle_handoff(&mut self, paths: Vec<PathBuf>) {
        let Some(win_idx) = self
            .last_active_window
            .and_then(|id| self.index_by_id(id))
            .or_else(|| (!self.windows.is_empty()).then_some(0))
        else {
            return;
        };
        let hwnd = self.windows[win_idx].hwnd;
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else {
                ShowWindow(hwnd, SW_SHOW);
            }
            SetForegroundWindow(hwnd);
        }
        if !paths.is_empty() {
            self.open_paths(win_idx, paths);
        } else {
            self.windows[win_idx].focus_editor();
        }
    }

    pub(super) fn has_pending_draft_writes(&self) -> bool {
        self.windows.iter().any(|win| {
            win.tabs.iter().any(|tab| {
                !tab.viewing()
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
        if let Some(text) = &self.autosave_alert {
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
            Ok(Some(_)) => " (manifest backed up)",
            Ok(None) => "",
            Err(_) => " (manifest backup failed)",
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

    pub(super) fn dismiss_recovery_banner(&mut self, index: usize) {
        let autosave = self.autosave_alert.take().is_some();
        if !autosave {
            self.recovery_alert = None;
        }
        self.sync_recovery_banner();
        if let Some(win) = self.windows.get_mut(index) {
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

    pub(super) fn discard_preserved_recovery(&mut self, index: usize) {
        let discarded = std::mem::take(&mut self.preserved_draft_ids);
        self.recovery_alert = None;
        self.sync_recovery_banner();
        if let Some(dir) = self.session_dir.clone() {
            session::delete_backups(&dir);
            let _ = self.snapshot_session();
            for id in &discarded {
                session::delete_draft(&dir, id);
            }
        }
        if let Some(win) = self.windows.get_mut(index) {
            win.notice = "Discarded old recovery artifacts".into();
            refresh(win.hwnd);
        }
    }

    pub(super) fn open_preserved_drafts(&mut self, index: usize) {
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
            let mut saved = details.remove(&id).unwrap_or_else(|| SavedTab {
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
            });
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
            if self.restore_draft_tab(index, saved, &text) {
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
        self.windows[index].notice = notice;
        self.windows[index].update_title();
        self.windows[index].layout();
        self.run_validation_for_active(index);
        refresh(self.windows[index].hwnd);
    }

    pub(super) fn schedule_autosave(&mut self, index: usize) {
        if !self.keeps_session() {
            return;
        }
        if self.has_pending_draft_writes() {
            let now = Instant::now();
            let since = *self.dirty_since.get_or_insert(now);
            let elapsed = now.saturating_duration_since(since);
            if elapsed >= self.checkpoint_max_interval {
                self.autosave(index);
                return;
            }
            let remaining_ms = self
                .checkpoint_max_interval
                .saturating_sub(elapsed)
                .as_millis()
                .min(u128::from(AUTOSAVE_DEBOUNCE_MS)) as u32;
            if let Some(win) = self.windows.get(index) {
                unsafe { SetTimer(win.hwnd, AUTOSAVE_TIMER, remaining_ms.max(50), None) };
            }
        } else if let Some(win) = self.windows.get(index) {
            unsafe { SetTimer(win.hwnd, AUTOSAVE_TIMER, AUTOSAVE_DEBOUNCE_MS, None) };
        }
    }

    /// Saves the session in the background, unless a recent failure is still being waited out.
    pub(super) fn autosave(&mut self, index: usize) {
        if !self.keeps_session() {
            return;
        }
        if let Some((_, retry_at)) = self.autosave_retry {
            let wait = retry_at.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                self.arm_autosave(index, wait);
                return;
            }
        }
        if let Some(running) = &mut self.autosaving {
            running.again = true;
            return;
        }
        let Some(base_dir) = self.session_dir.clone() else {
            return;
        };
        let (checkpoint, marks) = self.take_checkpoint(base_dir);
        self.dirty_since = None;
        let (send, done) = mpsc::channel();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        self.autosaving = Some(Autosaving {
            done,
            marks,
            again: false,
        });
        let write = move || {
            if send.send(checkpoint.write()).is_ok() {
                wake_ui(notify as HWND, ui);
            }
        };
        if thread::Builder::new().spawn(write).is_err() {
            self.poll_autosave();
        }
    }

    fn arm_autosave(&self, index: usize, wait: Duration) {
        if let Some(win) = self.windows.get(index) {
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
            if self.autosave_retry.take().is_some() && self.autosave_alert.take().is_some() {
                self.sync_recovery_banner();
            }
            return;
        }
        let failures = self.autosave_retry.map_or(0, |(count, _)| count) + 1;
        let wait = (AUTOSAVE_MAX_WAIT * (1 << (failures - 1).min(4))).min(AUTOSAVE_MAX_BACKOFF);
        self.autosave_retry = Some((failures, Instant::now() + wait));
        self.arm_autosave(0, wait);
        if failures == 1 {
            self.autosave_alert = Some(format!(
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
        let (checkpoint, marks) = self.take_checkpoint(base_dir);
        self.dirty_since = None;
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
                let is_empty_untitled = !tab.viewing()
                    && tab.path.is_none()
                    && !tab.dirty()
                    && editor::length(tab.edit) == 0;
                if multi && is_empty_untitled && !is_active {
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
                    // The entry it came from still says all there is to know.
                    Mode::Unloaded(unloaded) => tabs_out.push(SavedTab {
                        language: tab.language,
                        language_locked: tab.language_locked,
                        pinned: tab.pinned,
                        ..unloaded.saved.clone()
                    }),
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
                    tab.draft_id = Some(id);
                    tab.saved_draft_seq = seq;
                }
            }
            for tab_id in marks.cleared {
                if let Some(tab) = tabs.get_mut(&tab_id) {
                    tab.draft_id = None;
                }
            }
        }
        self.note_snapshot(outcome);
    }

    /// Takes the result of a background snapshot if it is there.
    pub(super) fn poll_autosave(&mut self) {
        let Some(running) = &self.autosaving else {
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
        if let Some(running) = &self.autosaving {
            let outcome = running.done.recv().unwrap_or_else(|_| lost_snapshot());
            self.finish_autosave(outcome);
        }
    }

    fn finish_autosave(&mut self, outcome: SnapshotOutcome) {
        let Some(running) = self.autosaving.take() else {
            return;
        };
        self.finish_checkpoint(running.marks, &outcome);
        if running.again {
            // By timer, as whoever waited for this snapshot needs none to be in flight now.
            self.arm_autosave(0, Duration::ZERO);
        }
    }

    fn restore_draft_tab(&mut self, index: usize, saved: SavedTab, text: &str) -> bool {
        if !self.new_tab(index, None) {
            return false;
        }
        let syntax_highlight = self.windows[index].syntax_highlight;
        let dark = self.windows[index].dark;
        let Some(tab) = self.windows[index].selected_mut() else {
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
        self.autosave_alert = None;
        let before = self.windows.len();
        self.restore_session(Vec::new());
        if self.windows.len() > before {
            let blank = self.windows[..before].iter().position(|win| {
                win.pending == 0
                    && matches!(&win.tabs[..], [tab] if tab.path.is_none() && !tab.dirty()
                        && !tab.viewing() && editor::length(tab.edit) == 0)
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
                self.autosave_alert = Some(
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
        let saved = if self.settings.restore_session {
            if let Some(dir) = base_dir.as_deref() {
                match session::load_session(dir) {
                    Some(session) => Some(session),
                    None => match session::load_session_status(dir) {
                        SessionLoad::Missing | SessionLoad::Loaded(_) => None,
                        status @ (SessionLoad::Unreadable(_)
                        | SessionLoad::Malformed(_)
                        | SessionLoad::UnsupportedVersion(_)) => {
                            self.record_recovery_failure(dir, &status);
                            None
                        }
                    },
                }
            } else {
                None
            }
        } else {
            None
        };
        let taking_over = !self.windows.is_empty();
        let mut restored_tabs = 0usize;
        let mut restored_drafts = 0usize;
        let mut missing_drafts = 0usize;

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
                if saved_win.tabs.is_empty() {
                    continue;
                }
                let Some(win_idx) = self.new_window(false, None) else {
                    continue;
                };
                let mut active_target = 0usize;
                for (saved_i, mut saved_tab) in saved_win.tabs.into_iter().enumerate() {
                    let id = saved_tab.draft_id.as_deref();
                    let gone = id.is_some_and(|id| {
                        base_dir
                            .as_deref()
                            .is_none_or(|dir| session::draft_is_gone(dir, id))
                    });
                    if gone || (saved_tab.dirty && id.is_none()) {
                        // The app stopped after the work was saved or closed, and before the
                        // session could say so.
                        let retired = id.zip(base_dir.as_deref());
                        if !retired.is_some_and(|(id, dir)| session::draft_is_retired(dir, id)) {
                            missing_drafts += 1;
                        }
                        saved_tab.draft_id = None;
                        if saved_tab.path.is_none() {
                            continue;
                        }
                        saved_tab.dirty = false;
                    }
                    let open_already = taking_over
                        && saved_tab.draft_id.is_none()
                        && saved_tab.path.as_deref().is_some_and(|path| {
                            let canonical = saved_tab.canonical.as_deref().map(Path::new);
                            self.find_open_path(Path::new(path), canonical).is_some()
                        });
                    if open_already {
                        continue;
                    }
                    let unread = saved_tab.path.is_some() || saved_tab.draft_id.is_some();
                    let tab = if let (true, Some(dir)) = (unread, &base_dir) {
                        restored_tabs += 1;
                        restored_drafts += usize::from(saved_tab.draft_id.is_some());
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
                    continue;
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
        }

        if self.windows.is_empty() {
            self.new_window(true, None)?;
        }
        for tab in self.windows.iter().flat_map(|win| &win.tabs) {
            if let Some(id) = &tab.draft_id {
                self.preserved_draft_ids.remove(id);
            }
        }
        if let Some(dir) = base_dir.as_deref() {
            // The next snapshot drops these tabs, so keep their details with the drafts. With
            // restore off the manifest was not read, but may still describe them.
            if (!self.settings.restore_session && !self.preserved_draft_ids.is_empty())
                || saved_draft_ids
                    .iter()
                    .any(|id| self.preserved_draft_ids.contains(id))
            {
                let _ = session::backup_manifest(dir);
            }
        }
        if missing_drafts > 0 && self.recovery_alert.is_none() {
            let word = if missing_drafts == 1 {
                "draft"
            } else {
                "drafts"
            };
            self.recovery_alert = Some(format!(
                "{missing_drafts} saved {word} couldn't be restored from disk"
            ));
        }
        if !self.preserved_draft_ids.is_empty() && self.recovery_alert.is_none() {
            self.recovery_alert = Some(format!(
                "{} kept from an earlier session",
                count_drafts(self.preserved_draft_ids.len())
            ));
        }
        self.sync_recovery_banner();

        if restored_tabs > 0 || missing_drafts > 0 {
            let mut parts = Vec::new();
            if restored_tabs > 0 {
                let tab_word = if restored_tabs == 1 { "tab" } else { "tabs" };
                if restored_drafts > 0 {
                    let draft_word = if restored_drafts == 1 {
                        "unsaved draft"
                    } else {
                        "unsaved drafts"
                    };
                    parts.push(format!(
                        "Restored {restored_tabs} {tab_word} ({restored_drafts} {draft_word})"
                    ));
                } else {
                    parts.push(format!("Restored {restored_tabs} {tab_word}"));
                }
            }
            if missing_drafts > 0 {
                let draft_word = if missing_drafts == 1 {
                    "draft"
                } else {
                    "drafts"
                };
                parts.push(format!("{missing_drafts} unreadable {draft_word}"));
            }
            self.windows[0].notice = parts.join(" · ");
            refresh(self.windows[0].hwnd);
        }

        if !cli_paths.is_empty() {
            self.open_paths(0, cli_paths);
        }
        Some(0)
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

    pub(super) fn handle_close_recovery_choice(
        &mut self,
        window_id: u64,
        for_exit: bool,
        choice: Option<RecoveryCloseChoice>,
    ) {
        match choice {
            None => {
                if let Some(idx) = self.index_by_id(window_id) {
                    self.windows[idx].notice =
                        "Close cancelled — unsaved edits preserved in editor".into();
                    refresh(self.windows[idx].hwnd);
                }
            }
            Some(RecoveryCloseChoice::Retry) => {
                if for_exit {
                    self.exit_app();
                } else if let Some(idx) = self.index_by_id(window_id) {
                    self.queue_close_window(idx);
                }
            }
            Some(RecoveryCloseChoice::SaveAs) => {
                if let Some((dirty_win_id, tab_id)) = self.first_recovery_tab(window_id) {
                    self.deferred.push_front(ModalTask::SaveFlow {
                        window_id: dirty_win_id,
                        tab_id,
                        save_as: true,
                        then: AfterSave::CloseRecoveryRetry {
                            window_id,
                            for_exit,
                        },
                    });
                } else {
                    self.finish_recovery_close_save(window_id, for_exit);
                }
            }
            Some(RecoveryCloseChoice::Discard) => {
                if for_exit {
                    self.close_all_windows_immediately();
                } else if let Some(idx) = self.index_by_id(window_id) {
                    self.destroy_window(idx);
                }
            }
        }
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
            let outcome = self.snapshot_session();
            self.save_settings();
            if has_unsaved && outcome != SnapshotOutcome::Ok {
                self.deferred.push_front(ModalTask::UpdateRecoveryFailed {
                    window_id,
                    exe,
                    reason: format_snapshot_error(&outcome),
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
        match choice {
            None => {
                if let Some(idx) = self.index_by_id(window_id) {
                    self.windows[idx].notice =
                        "Update restart cancelled — unsaved edits preserved".into();
                    refresh(self.windows[idx].hwnd);
                }
            }
            Some(RecoveryCloseChoice::Retry) => {
                self.begin_update_restart(window_id, exe);
            }
            Some(RecoveryCloseChoice::SaveAs) => {
                if let Some((dirty_win_id, tab_id)) = self.first_recovery_tab(window_id) {
                    self.deferred.push_front(ModalTask::SaveFlow {
                        window_id: dirty_win_id,
                        tab_id,
                        save_as: true,
                        then: AfterSave::RestartUpdateRecoveryRetry { window_id, exe },
                    });
                } else {
                    self.begin_update_restart(window_id, exe);
                }
            }
            Some(RecoveryCloseChoice::Discard) => {
                self.execute_update_relaunch(&exe);
            }
        }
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

    fn ensure_handoff_alive(&mut self) {
        let valid_notify =
            !self.notify_hwnd.is_null() && unsafe { IsWindow(self.notify_hwnd) != 0 };
        if !valid_notify {
            #[cfg(test)]
            let notify_title = w!("");
            #[cfg(not(test))]
            let notify_title = NOTIFY_WINDOW_TITLE;
            self.notify_hwnd = unsafe {
                CreateWindowExW(
                    0,
                    NOTIFY_CLASS_NAME,
                    notify_title,
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    null_mut(),
                    self.instance,
                    null(),
                )
            };
        }
        if self.instance_guard.is_none() {
            let mutex = unsafe { CreateMutexW(null(), 1, SINGLE_INSTANCE_MUTEX) };
            if !mutex.is_null() {
                let err = unsafe { GetLastError() };
                if err != ERROR_ALREADY_EXISTS
                    || unsafe { WaitForSingleObject(mutex, 100) } == WAIT_OBJECT_0
                {
                    self.instance_guard = Some(SingleInstanceGuard::owned(mutex));
                } else {
                    unsafe { CloseHandle(mutex) };
                }
            }
        }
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

    pub(super) fn queue_close_window(&mut self, index: usize) {
        let Some(win) = self.windows.get(index) else {
            return;
        };
        let window_id = win.id;
        if self.keeps_session() && self.windows.len() == 1 {
            let has_unsaved = win.tabs.iter().any(Tab::needs_recovery);
            let outcome = self.snapshot_session();
            if has_unsaved && outcome != SnapshotOutcome::Ok {
                let reason = format_snapshot_error(&outcome);
                self.deferred.push_back(ModalTask::CloseRecoveryFailed {
                    window_id,
                    reason,
                    for_exit: false,
                });
                return;
            }
            self.destroy_window(index);
            return;
        }
        if win.tabs.iter().any(Tab::dirty) {
            self.deferred
                .push_back(ModalTask::CloseWindowFlow { window_id });
        } else {
            self.destroy_window(index);
        }
    }

    fn close_all_windows_immediately(&mut self) {
        self.settle_autosave();
        self.save_settings();
        self.close_attempt = None;
        for win in &mut self.windows {
            win.cancel_pending();
        }
        let hwnds: Vec<HWND> = self.windows.drain(..).map(|w| w.hwnd).collect();
        for hwnd in hwnds {
            unsafe { DestroyWindow(hwnd) };
        }
        unsafe { PostQuitMessage(0) };
    }

    fn end_session_blocker(&mut self) -> Option<&'static str> {
        let mut tabs = self.windows.iter().flat_map(|win| &win.tabs);
        if !self.keeps_session() {
            return tabs
                .any(Tab::dirty)
                .then_some("Lightpad has unsaved changes. Save or close them first.");
        }
        let has_unsaved = tabs.any(Tab::needs_recovery);
        let saved = self.snapshot_session() == SnapshotOutcome::Ok;
        (has_unsaved && !saved)
            .then_some("Lightpad couldn't save your unsaved changes for the next start.")
    }

    pub(super) fn exit_app(&mut self) {
        let has_unsaved = self
            .windows
            .iter()
            .any(|w| w.tabs.iter().any(Tab::needs_recovery));
        let outcome = self.snapshot_session();
        if has_unsaved && outcome != SnapshotOutcome::Ok {
            if let Some(win) = self.windows.first() {
                let window_id = win.id;
                let reason = format_snapshot_error(&outcome);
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

    pub(super) fn destroy_window(&mut self, index: usize) {
        self.settle_autosave();
        self.save_settings();
        if self
            .close_attempt
            .as_ref()
            .is_some_and(|a| self.windows.get(index).is_some_and(|w| w.id == a.window_id))
        {
            self.close_attempt = None;
        }
        let mut window = self.windows.remove(index);
        window.cancel_pending();
        if let (false, Some(dir)) = (self.settings.restore_session, &self.session_dir) {
            for id in window.tabs.iter().filter_map(|tab| tab.draft_id.as_ref()) {
                session::delete_draft(dir, id);
            }
        }
        unsafe {
            DestroyWindow(window.hwnd);
            if self.windows.is_empty() {
                PostQuitMessage(0);
            }
        }
        if !self.windows.is_empty() && self.keeps_session() && !self.shutting_down_for_update {
            let _ = self.snapshot_session();
        }
    }
}

pub(super) unsafe extern "system" fn notify_proc(
    hwnd: HWND,
    id: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    if id == WORK_READY {
        with_app(App::finish_jobs);
        return 0;
    }
    if id == WM_TIMER && w == TAKEOVER_TIMER {
        with_app(App::try_take_over_session);
        return 0;
    }
    if id == WM_COPYDATA && l != 0 {
        let cds = unsafe { &*(l as *const COPYDATASTRUCT) };
        if cds.dwData == IPC_ACTIVATE_MAGIC {
            let bytes = if cds.cbData == 0 || cds.lpData.is_null() {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) }
            };
            let paths = decode_handoff_paths(bytes);
            with_app(|app| app.handle_handoff(paths));
            return 1;
        }
    }
    unsafe { DefWindowProcW(hwnd, id, w, l) }
}

/// Windows is about to end the session: save everything, or block while edits would be lost.
pub(super) fn end_session_message(hwnd: HWND, id: u32, w: WPARAM) -> LRESULT {
    unsafe { ShutdownBlockReasonDestroy(hwnd) };
    if id == WM_ENDSESSION {
        if w != 0 {
            with_app(|app| {
                app.save_settings();
                app.snapshot_session()
            });
        }
        return 0;
    }
    let reason = APP
        .try_with(|slot| match slot.try_borrow_mut() {
            Ok(mut app) => app.as_mut().and_then(|app| app.end_session_blocker()),
            Err(_) => Some("Lightpad is busy and may have unsaved changes."),
        })
        .ok()
        .flatten();
    if let Some(reason) = reason {
        unsafe { ShutdownBlockReasonCreate(hwnd, wide(reason).as_ptr()) };
        return 0;
    }
    1
}
