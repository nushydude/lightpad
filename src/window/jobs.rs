//! What the UI thread does with the results of other threads.

use super::*;

impl App {
    pub(super) fn finish_reload(
        &mut self,
        window: u64,
        request_id: u64,
        path: PathBuf,
        data: io::Result<Loaded>,
        spec: ReloadSpec,
    ) {
        let Some((_, req_cancelled)) = self.take_open_request(window, request_id) else {
            return;
        };
        if req_cancelled {
            return;
        }
        let Some((win_idx, tab_pos)) = self.find_tab(spec.tab_id) else {
            return;
        };
        if data.is_ok() {
            self.settle_autosave();
        }
        let indent = self.format_options.indent;
        let followed_end =
            tab_pos == self.windows[win_idx].active && self.windows[win_idx].follows_end();
        let tab = &self.windows[win_idx].tabs[tab_pos];
        if tab.reload_token != spec.reload_token {
            return;
        }
        if tab.edit_seq != spec.expected_edit_seq {
            let conflict_msg = tab.disk_conflict.then(|| {
                format!(
                    "{} was edited while reloading from disk; keeping your latest edits.",
                    tab.label
                )
            });
            let win = &mut self.windows[win_idx];
            let hwnd = win.hwnd;
            win.notice = "Reload skipped because the document was edited".into();
            win.update_title();
            win.layout();
            if let Some(msg) = conflict_msg {
                self.push_alert(hwnd, msg);
            }
            return;
        }
        let mut restore: Option<(HWND, (i32, i32, i32))> = None;
        match data {
            Ok(loaded) => {
                if let Some(draft_id) = self.windows[win_idx].tabs[tab_pos].draft_id.take() {
                    self.retire_draft(&draft_id);
                }
                let win = &mut self.windows[win_idx];
                let tab = &mut win.tabs[tab_pos];
                let auto_wrap = fill_tab(tab, path, loaded, indent);
                tab.paging.small_view = spec.paged;
                if let Some(follow) = spec.follow {
                    tab.follow.active = follow.then(Follow::from_end);
                }
                restore = spec.restore_pos.map(|pos| (tab.edit, pos));
                if let Some(follow) = &mut tab.follow.active {
                    if followed_end {
                        follow.jump = true;
                        follow.jump_from = None;
                    }
                }
                tab.saved_draft_seq = tab.draft_seq;
                sync_dirty_tab(tab);
                let reloaded_tab_id = tab.id;
                win.notice = match spec.follow {
                    Some(true) => format!("Following {} (read-only)", tab.label),
                    Some(false) => format!("{} can be edited again", tab.label),
                    None => format!("Reloaded {}", tab.label),
                };
                win.sync_follow_timer();
                win.wrap_for(auto_wrap);
                let is_active = win.active == tab_pos;
                if is_active {
                    win.sync_panel_for_mode();
                } else {
                    win.schedule_stale_pane();
                }
                win.update_title();
                win.layout();
                self.mark_search_results_stale(reloaded_tab_id);
                self.schedule_autosave(win_idx);
                if is_active {
                    self.run_validation_for_active(win_idx);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                let win = &mut self.windows[win_idx];
                win.notice = "Reload cancelled".into();
                win.update_title();
                win.layout();
            }
            Err(error) => {
                let win = &mut self.windows[win_idx];
                let hwnd = win.hwnd;
                win.notice = format!(
                    "Couldn't reload {} — keeping current buffer",
                    path.display()
                );
                win.update_title();
                win.layout();
                self.push_alert(
                    hwnd,
                    format!("Couldn't reload {}.\n\n{error}", path.display()),
                );
            }
        }
        // Colouring a page scrolls to the caret, so this comes after it.
        if let Some((edit, (sel_start, sel_end, first_vis))) = restore {
            let max = editor::length(edit);
            editor::select(edit, sel_start.clamp(0, max), sel_end.clamp(0, max), false);
            let current_vis = message(edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
            let delta = first_vis - current_vis;
            if delta != 0 {
                message(edit, EM_LINESCROLL, 0, delta as isize);
            }
        }
    }

    pub(super) fn finish_opened(
        &mut self,
        window: u64,
        request_id: u64,
        path: PathBuf,
        data: io::Result<Loaded>,
        replace: Option<ReloadSpec>,
    ) {
        if let Some(spec) = replace {
            self.finish_reload(window, request_id, path, data, spec);
            return;
        }
        let Some((index, req_cancelled)) = self.take_open_request(window, request_id) else {
            return;
        };
        if req_cancelled {
            return;
        }
        match data {
            Ok(loaded) => {
                if let Some((win_idx, tab_idx)) = self.find_open_path(&path, loaded.canonical()) {
                    let hwnd = self.windows[win_idx].hwnd;
                    self.windows[win_idx].focus_or_retry_tab(tab_idx);
                    unsafe { SetForegroundWindow(hwnd) };
                    self.windows[index].layout();
                    return;
                }
                let reuse_blank = self.windows[index].tabs.len() == 1
                    && self.windows[index]
                        .selected()
                        .is_some_and(Tab::is_blank_untitled);
                if reuse_blank {
                    let indent = self.format_options.indent;
                    self.settings.push_recent(&path);
                    let win = &mut self.windows[index];
                    let auto_wrap = {
                        let tab = win.selected_mut().unwrap();
                        tab.search = TabSearchState::default();
                        fill_tab(tab, path, loaded, indent)
                    };
                    win.loaded_search_tab = None;
                    win.wrap_for(auto_wrap);
                    win.sync_panel_for_mode();
                    win.load_active_search_ui();
                    win.layout();
                    win.update_title();
                    win.focus_editor();
                    self.save_settings();
                    self.schedule_autosave(index);
                    self.run_validation_for_active(index);
                } else {
                    self.new_tab(index, Some((path, loaded)));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                self.windows[index].notice = "Open cancelled".into();
            }
            Err(error) => {
                let hwnd = self.windows[index].hwnd;
                self.push_alert(
                    hwnd,
                    format!("Couldn't open {}.\n\n{error}", path.display()),
                );
            }
        }
        self.windows[index].layout();
    }

    pub(super) fn finish_searched(
        &mut self,
        id: u64,
        request_id: u64,
        file: LargeFile,
        result: io::Result<Option<(u64, usize)>>,
        query: String,
        options: SearchOptions,
    ) {
        let Some((index, pos)) = self.find_tab(id) else {
            return;
        };
        let window = &mut self.windows[index];
        if !complete_large_search_slot(window, pos, request_id, file) {
            return;
        }
        let hwnd = window.hwnd;
        let format = window.tabs[pos].format;
        let mut found = None;
        let mut search_err = None;
        match result {
            Ok(Some((offset, matched_bytes))) => {
                found = Some(PageMatch {
                    offset,
                    matched_bytes: Some(matched_bytes),
                    query,
                    options,
                });
            }
            Ok(None) => {
                window.notice = unencodable_query_notice(&query, options, format)
                    .unwrap_or_else(|| "No matches".into());
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                window.notice = "Search cancelled".into();
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                window.notice = error.to_string();
            }
            Err(error) => search_err = Some(error.to_string()),
        }
        window.stop_progress_timer_if_idle();
        window.layout();
        if let Some(found) = found {
            self.open_match(index, pos, found);
        }
        if let Some(msg) = search_err {
            self.push_alert(hwnd, msg);
        }
    }

    pub(super) fn finish_reveal_failed(&mut self, window: u64, path: PathBuf) {
        if let Some(index) = self.index_by_id(window) {
            self.windows[index].set_notice(format!(
                "Couldn't show {} in Explorer; it may have been moved or deleted",
                file_label(&path)
            ));
        }
    }

    pub(super) fn finish_save_formatted(&mut self, mut save: PendingSave, staged: StagedSave) {
        if let Some((index, pos)) = self.find_tab(save.tab_id) {
            let window = &mut self.windows[index];
            window.tabs[pos].saving = false;
            window.notice.clear();
            refresh(window.hwnd);
            // The tab may have been moved to another window.
            save.window_id = window.id;
            if let AfterSave::CloseTab { window_id, .. }
            | AfterSave::CloseTabBatch { window_id, .. } = &mut save.then
            {
                *window_id = window.id;
            }
        }
        self.deferred
            .push_front(ModalTask::FinishSave { save, staged });
    }

    pub(super) fn finish_compared(
        &mut self,
        window: u64,
        text: ComparedText,
        summary: DiffSummary,
    ) {
        let Some(index) = self.index_by_id(window) else {
            return;
        };
        let win = &mut self.windows[index];
        win.compare.comparing = false;
        match win.compared_text() {
            Some((shown, edits)) if shown == text => {
                win.show_comparison(text, edits, summary);
            }
            // The text has changed since, so compare it again after a pause.
            _ => win.sync_comparison(),
        }
        if let Some((step, _)) = win.compare.pending_step.take() {
            self.step_diff(index, step);
        }
    }

    pub(super) fn finish_searched_all(
        &mut self,
        id: u64,
        request_id: u64,
        file: LargeFile,
        result: io::Result<document::LargeSearchAll>,
        query: String,
        options: SearchOptions,
    ) {
        let Some((index, pos)) = self.find_tab(id) else {
            return;
        };
        let window = &mut self.windows[index];
        let is_active = window.active == pos;
        if !complete_large_search_slot(window, pos, request_id, file) {
            return;
        }
        let hwnd = window.hwnd;
        let tab = &mut window.tabs[pos];
        let doc_revision = tab.edit_seq;
        let Mode::View {
            total: file_total, ..
        } = &tab.mode
        else {
            return;
        };
        let file_len = *file_total;
        let query_preview = search::compact_preview(&query, 60);
        let mut refresh_active_results = false;
        let mut search_err = None;
        match result {
            Ok(all) => {
                if all.matches.is_empty() {
                    tab.search.results = None;
                    refresh_active_results = is_active;
                    window.notice = unencodable_query_notice(&query, options, tab.format)
                        .unwrap_or_else(|| format!("No matches for \"{query_preview}\""));
                } else {
                    let mut rows = Vec::with_capacity(all.matches.len());
                    let mut hits = Vec::with_capacity(all.matches.len());
                    for m in all.matches {
                        let pct = if file_len > 0 {
                            (m.offset as f64 / file_len as f64) * 100.0
                        } else {
                            0.0
                        };
                        rows.push(format!(
                            "{:>5.1}%  @{}  |  {}",
                            pct,
                            byte_size(m.offset),
                            m.snippet
                        ));
                        hits.push(SearchHit {
                            tab_id: id,
                            doc_revision,
                            target: MatchTarget::Large {
                                offset: m.offset,
                                byte_len: m.byte_len,
                            },
                        });
                    }
                    let mode_tag = if options.regex { " (regex)" } else { "" };
                    let header = if all.truncated {
                        format!(
                            "Find all{mode_tag}: \"{query_preview}\" — {} matches (showing first {}) · click a result to jump",
                            all.total,
                            hits.len()
                        )
                    } else {
                        format!(
                            "Find all{mode_tag}: \"{query_preview}\" — {} match{} · click a result to jump",
                            all.total,
                            if all.total == 1 { "" } else { "es" }
                        )
                    };
                    window.notice = format!(
                        "Found {} match{}",
                        all.total,
                        if all.total == 1 { "" } else { "es" }
                    );
                    tab.search.results = Some(SearchResults {
                        query,
                        options,
                        cross_tab: false,
                        folder: None,
                        stale: false,
                        hits,
                        header,
                        rows,
                    });
                    refresh_active_results = is_active;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                window.notice = "Search cancelled".into();
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                tab.search.results = None;
                refresh_active_results = is_active;
                window.notice = error.to_string();
            }
            Err(error) => search_err = Some(error.to_string()),
        }
        if refresh_active_results {
            window.cross_tab_results = None;
            window.refresh_results_controls();
        }
        window.stop_progress_timer_if_idle();
        window.layout();
        if let Some(msg) = search_err {
            self.push_alert(hwnd, msg);
        }
    }

    pub(super) fn finish_formatted(
        &mut self,
        id: u64,
        language: Language,
        before: String,
        label: &'static str,
        result: Result<String, String>,
    ) {
        let Some((win_idx, tab_pos)) = self.find_tab(id) else {
            return;
        };
        let window = &mut self.windows[win_idx];
        let hwnd = window.hwnd;
        let is_active = window.active == tab_pos;
        let tab = &mut window.tabs[tab_pos];
        tab.formatting = false;
        let edit = tab.edit;
        if tab.is_read_only() || tab.language != language || editor::text(edit) != before {
            window.notice = "The document changed while formatting".into();
            window.update_title();
            return;
        }
        match result {
            Ok(after) if before == after => {
                window.notice = "Document already formatted".into();
                if tab.language.can_validate() {
                    tab.validation = ValidationState::Valid;
                }
                window.update_title();
            }
            Ok(after) => {
                editor::replace_text(edit, &after);
                editor::collapse_selection(edit);
                window.notice = label.into();
                window.update_title();
                self.text_changed(win_idx, edit);
                if is_active {
                    self.run_validation_for_active(win_idx);
                }
            }
            Err(error) => {
                window.update_title();
                self.push_alert(hwnd, error);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_validated(
        &mut self,
        id: u64,
        seq: u64,
        language: Language,
        dark: bool,
        result: Option<Result<(), Diagnostic>>,
        spans: Vec<HighlightSpan>,
        explicit: bool,
    ) {
        let live_diagnostics = self.settings.live_diagnostics;
        if let Some((win_idx, tab_pos)) = self.find_tab(id) {
            let window = &mut self.windows[win_idx];
            let syntax_highlight = window.syntax_highlight;
            let win_dark = window.dark;
            let tab = &mut window.tabs[tab_pos];
            if tab.validation_seq == seq
                && tab.language == language
                && !tab.is_read_only()
                && (explicit || win_dark == dark)
            {
                if let Some(res) = result {
                    tab.validation = match res {
                        Ok(()) => ValidationState::Valid,
                        Err(diag) => ValidationState::Error(diag),
                    };
                    if explicit {
                        window.notice = match &tab.validation {
                            ValidationState::Valid => {
                                format!("✓ Valid {}", tab.language.label())
                            }
                            ValidationState::Error(diag) => format!("⚠ {}", diag.detail()),
                            ValidationState::Idle => String::new(),
                        };
                    }
                } else if live_diagnostics {
                    tab.validation = ValidationState::Idle;
                }
                if !explicit {
                    tab.needs_validation = false;
                    if syntax_highlight {
                        window.apply_highlights(id, &spans);
                    }
                }
                refresh(window.hwnd);
            }
        }
        self.schedule_all_stale_panes();
    }

    pub(super) fn finish_update_checked(
        &mut self,
        check_id: u64,
        window: Option<u64>,
        manual: bool,
        channel: UpdateChannel,
        result: Result<Option<UpdateInfo>, String>,
    ) {
        if check_id != self.update_check_id || channel != self.update_channel {
            return;
        }
        self.checking_update = false;
        if self.installing_update || self.pending_relaunch_exe.is_some() {
            return;
        }
        let target = window
            .and_then(|id| self.index_by_id(id))
            .or_else(|| (!self.windows.is_empty()).then_some(0));
        match result {
            Ok(Some(info)) => {
                self.available_update = Some(info.clone());
                if let Some(idx) = target {
                    let w = &mut self.windows[idx];
                    w.notice = format!("Update available: v{}", info.version);
                    if manual {
                        self.deferred.push_back(ModalTask::ConfirmUpdate {
                            window_id: w.id,
                            hwnd: w.hwnd,
                            info,
                        });
                    }
                }
            }
            Ok(None) => {
                self.available_update = None;
                if manual {
                    if let Some(idx) = target {
                        let w = &mut self.windows[idx];
                        w.notice.clear();
                        self.deferred.push_back(ModalTask::Info {
                            hwnd: w.hwnd,
                            title: "Lightpad Updates".into(),
                            text: format!(
                                "Lightpad v{} is up to date ({} channel).",
                                update::CURRENT_VERSION,
                                channel.label()
                            ),
                        });
                    }
                }
            }
            Err(error) => {
                if manual {
                    if let Some(idx) = target {
                        let hwnd = self.windows[idx].hwnd;
                        self.windows[idx].notice.clear();
                        self.push_alert(hwnd, format!("Couldn't check for updates.\n\n{error}"));
                    }
                }
            }
        }
        self.refresh_all();
    }

    pub(super) fn finish_update_installed(&mut self, window: u64, result: Result<PathBuf, String>) {
        self.installing_update = false;
        let target = self
            .index_by_id(window)
            .or_else(|| (!self.windows.is_empty()).then_some(0));
        match result {
            Ok(exe) => {
                self.pending_relaunch_exe = Some(exe.clone());
                let target_id = target.map_or(window, |idx| self.windows[idx].id);
                self.begin_update_restart(target_id, exe);
            }
            Err(error) => {
                if let Some(idx) = target {
                    let hwnd = self.windows[idx].hwnd;
                    self.push_alert(hwnd, format!("Update failed.\n\n{error}"));
                }
            }
        }
        self.refresh_all();
    }
}

fn complete_large_search_slot(
    window: &mut Window,
    tab_idx: usize,
    request_id: u64,
    file: LargeFile,
) -> bool {
    let tab = &mut window.tabs[tab_idx];
    let returned_handle = if let Mode::View { file: slot, .. } = &mut tab.mode {
        if slot.is_none() {
            *slot = Some(file);
            true
        } else {
            false
        }
    } else {
        false
    };
    let req = window.active_requests.remove(&request_id);
    let is_cancelled = req
        .as_ref()
        .is_none_or(|r| r.cancelled.load(Ordering::Relaxed));
    if !returned_handle || is_cancelled {
        if returned_handle && is_cancelled {
            window.notice = "Search cancelled".into();
        }
        window.stop_progress_timer_if_idle();
        window.layout();
        return false;
    }
    if let Mode::View { cancelled, .. } = &mut tab.mode {
        cancelled.store(false, Ordering::Relaxed);
    }
    true
}

fn unencodable_query_notice(
    query: &str,
    options: SearchOptions,
    format: FileFormat,
) -> Option<String> {
    (!options.regex && document::count_unrepresentable_chars(query, format.encoding()) > 0)
        .then(|| format!("No matches — query cannot be encoded in {}", format.label()))
}

pub(super) enum Job {
    Opened {
        window: u64,
        request_id: u64,
        path: PathBuf,
        data: io::Result<Loaded>,
        replace: Option<ReloadSpec>,
    },
    Searched {
        tab: u64,
        request_id: u64,
        file: LargeFile,
        result: io::Result<Option<(u64, usize)>>,
        query: String,
        options: SearchOptions,
    },
    SearchedAll {
        tab: u64,
        request_id: u64,
        file: LargeFile,
        result: io::Result<document::LargeSearchAll>,
        query: String,
        options: SearchOptions,
    },
    FilteredLines {
        tab: u64,
        request_id: u64,
        file: LargeFile,
        result: io::Result<search::LargeFilterResult>,
        query: String,
        options: SearchOptions,
        invert: bool,
    },
    FolderSearched {
        window: u64,
        request_id: u64,
        folder: PathBuf,
        query: String,
        options: SearchOptions,
        batch: search::FolderSearchBatch,
    },
    Formatted {
        tab: u64,
        language: Language,
        before: String,
        label: &'static str,
        result: Result<String, String>,
    },
    Validated {
        tab: u64,
        seq: u64,
        language: Language,
        dark: bool,
        result: Option<Result<(), Diagnostic>>,
        spans: Vec<HighlightSpan>,
        explicit: bool,
    },
    UpdateChecked {
        check_id: u64,
        window: Option<u64>,
        manual: bool,
        channel: UpdateChannel,
        result: Result<Option<UpdateInfo>, String>,
    },
    UpdateInstalled {
        window: u64,
        result: Result<PathBuf, String>,
    },
    UpdateChangelogReady {
        window: u64,
        info: UpdateInfo,
    },
    Followed {
        tab: u64,
        rev: TextRev,
        to_end: bool,
        result: io::Result<Followed>,
    },
    Compared {
        window: u64,
        text: ComparedText,
        summary: DiffSummary,
    },
    RevealFailed {
        window: u64,
        path: PathBuf,
    },
    TabRead {
        tab: u64,
        read: io::Result<Restored>,
    },
    PageRead(Box<PageRead>),
    DiskChecked(DiskCheck),
    SaveFormatted {
        save: PendingSave,
        staged: StagedSave,
    },
}

pub(super) const STARTUP_UPDATE_TIMER: usize = 2;

static LOADING_CHANGELOG: AtomicBool = AtomicBool::new(false);

struct ChangelogGuard;

impl Drop for ChangelogGuard {
    fn drop(&mut self) {
        LOADING_CHANGELOG.store(false, Ordering::Release);
    }
}

impl App {
    pub(super) fn spawn_startup_update_check(&mut self) {
        if cfg!(test) || self.notify_hwnd.is_null() {
            return;
        }
        unsafe {
            SetTimer(
                self.notify_hwnd,
                STARTUP_UPDATE_TIMER,
                update::INITIAL_CHECK_DELAY_MS as u32,
                None,
            );
        }
    }

    pub(super) fn start_changelog_enrichment(&mut self, window_id: u64, mut info: UpdateInfo) {
        if LOADING_CHANGELOG
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        if let Some(idx) = self.index_by_id(window_id) {
            let win = &mut self.windows[idx];
            win.notice = "Loading release notes…".into();
            let c = client(win.hwnd);
            win.chrome.invalidate_status(win.hwnd, c.right, c.bottom);
        }
        let worker = self.worker();
        let spawned = thread::Builder::new()
            .name("lightpad-changelog".into())
            .spawn(move || {
                let _guard = ChangelogGuard;
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    update::enrich_update_changelog(&mut info);
                }));
                worker.send(Job::UpdateChangelogReady {
                    window: window_id,
                    info,
                });
            });
        if spawned.is_err() {
            LOADING_CHANGELOG.store(false, Ordering::Release);
            if let Some(idx) = self.index_by_id(window_id) {
                let w = &mut self.windows[idx];
                if w.notice == "Loading release notes…" {
                    w.notice.clear();
                    let c = client(w.hwnd);
                    w.chrome.invalidate_status(w.hwnd, c.right, c.bottom);
                }
            }
        }
    }

    pub(super) fn finish_update_changelog(&mut self, window_id: u64, info: UpdateInfo) {
        if self.installing_update || self.pending_relaunch_exe.is_some() {
            return;
        }
        if self
            .available_update
            .as_ref()
            .is_some_and(|cur| cur.version == info.version && cur.channel == info.channel)
        {
            self.available_update = Some(info.clone());
        }
        if let Some(idx) = self.index_by_id(window_id) {
            let w = &mut self.windows[idx];
            if w.notice == "Loading release notes…" {
                w.notice.clear();
                let c = client(w.hwnd);
                w.chrome.invalidate_status(w.hwnd, c.right, c.bottom);
            }
            self.deferred.push_back(ModalTask::ShowUpdateDialog {
                window_id: w.id,
                hwnd: w.hwnd,
                info,
            });
        }
    }

    pub(super) fn check_updates(&mut self, window_id: u64) {
        if self.checking_update || self.installing_update {
            return;
        }
        if self.pending_relaunch_exe.is_some() {
            if let Some(idx) = self.index_by_id(window_id) {
                self.windows[idx]
                    .set_notice("Update already installed — restart Lightpad to finish");
            }
            return;
        }
        self.start_update_check(window_id, true);
    }

    pub(super) fn start_update_check(&mut self, window_id: u64, manual: bool) {
        if self.installing_update || self.pending_relaunch_exe.is_some() {
            return;
        }
        self.update_check_id += 1;
        let check_id = self.update_check_id;
        self.checking_update = true;
        if manual {
            if let Some(idx) = self.index_by_id(window_id) {
                self.windows[idx].notice = "Checking for updates…".into();
                refresh(self.windows[idx].hwnd);
            }
        }
        let worker = self.worker();
        let channel = self.update_channel;
        thread::spawn(move || {
            let result = update::check_for_update(channel);
            worker.send(Job::UpdateChecked {
                check_id,
                window: Some(window_id),
                manual,
                channel,
                result,
            });
        });
    }

    pub(super) fn start_update_install(&mut self, window_id: u64, info: UpdateInfo) {
        if self.installing_update {
            return;
        }
        if let Some(exe) = self.pending_relaunch_exe.clone() {
            self.begin_update_restart(window_id, exe);
            return;
        }
        self.installing_update = true;
        self.refresh_all();
        let worker = self.worker();
        thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                update::install_update(&info)
            }))
            .unwrap_or_else(|_| Err("Update installer panicked unexpectedly.".into()));
            worker.send(Job::UpdateInstalled {
                window: window_id,
                result,
            });
        });
    }

    pub(super) fn finish_jobs(&mut self) {
        let queued_handoffs = PENDING_HANDOFFS.with(|slot| std::mem::take(&mut *slot.borrow_mut()));
        for paths in queued_handoffs {
            self.handle_handoff(paths);
        }
        self.poll_autosave();
        while let Ok(job) = self.receive.try_recv() {
            match job {
                Job::Opened {
                    window,
                    request_id,
                    path,
                    data,
                    replace,
                } => self.finish_opened(window, request_id, path, data, replace),
                Job::Searched {
                    tab: id,
                    request_id,
                    file,
                    result,
                    query,
                    options,
                } => self.finish_searched(id, request_id, file, result, query, options),
                Job::RevealFailed { window, path } => self.finish_reveal_failed(window, path),
                Job::TabRead { tab, read } => self.finish_tab_read(tab, read),
                Job::PageRead(read) => self.finish_page(*read),
                Job::DiskChecked(check) => self.finish_disk_check(check),
                Job::SaveFormatted { save, staged } => self.finish_save_formatted(save, staged),
                Job::Followed {
                    tab,
                    rev,
                    to_end,
                    result,
                } => self.finish_poll(tab, rev, to_end, result),
                Job::Compared {
                    window,
                    text,
                    summary,
                } => self.finish_compared(window, text, summary),
                Job::SearchedAll {
                    tab: id,
                    request_id,
                    file,
                    result,
                    query,
                    options,
                } => self.finish_searched_all(id, request_id, file, result, query, options),
                Job::FilteredLines {
                    tab: id,
                    request_id,
                    file,
                    result,
                    query,
                    options,
                    invert,
                } => {
                    self.finish_filtered_lines(id, request_id, file, result, query, options, invert)
                }
                Job::FolderSearched {
                    window,
                    request_id,
                    folder,
                    query,
                    options,
                    batch,
                } => self.finish_folder_searched(window, request_id, folder, query, options, batch),
                Job::Formatted {
                    tab: id,
                    language,
                    before,
                    label,
                    result,
                } => self.finish_formatted(id, language, before, label, result),
                Job::Validated {
                    tab: id,
                    seq,
                    language,
                    dark,
                    result,
                    spans,
                    explicit,
                } => self.finish_validated(id, seq, language, dark, result, spans, explicit),
                Job::UpdateChecked {
                    check_id,
                    window,
                    manual,
                    channel,
                    result,
                } => self.finish_update_checked(check_id, window, manual, channel, result),
                Job::UpdateInstalled { window, result } => {
                    self.finish_update_installed(window, result)
                }
                Job::UpdateChangelogReady { window, info } => {
                    self.finish_update_changelog(window, info)
                }
            }
        }
    }
}
