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
        let mut reload_error: Option<(HWND, String)> = None;
        let mut revalidate_win: Option<usize> = None;
        let mut autosave_win: Option<usize> = None;
        let mut reloaded_tab_id: Option<u64> = None;
        let mut restore: Option<(HWND, (i32, i32, i32))> = None;
        let indent = self.format_options.indent;
        if data.is_ok() {
            self.settle_autosave();
        }
        let preserved = &self.preserved_draft_ids;
        let session_dir = self.session_dir.clone();
        for (win_idx, win) in self.windows.iter_mut().enumerate() {
            let Some(tab_pos) = win.tabs.iter().position(|tab| tab.id == spec.tab_id) else {
                continue;
            };
            let followed_end = tab_pos == win.active && win.follows_end();
            let tab = &mut win.tabs[tab_pos];
            if tab.reload_token != spec.reload_token {
                break;
            }
            if tab.edit_seq != spec.expected_edit_seq {
                win.notice = "Reload skipped because the document was edited".into();
                if tab.disk_conflict {
                    reload_error = Some((
                        win.hwnd,
                        format!(
                            "{} was edited while reloading from disk; keeping your latest edits.",
                            tab.label
                        ),
                    ));
                }
                win.update_title();
                win.layout();
                break;
            }
            match data {
                Ok(loaded) => {
                    let old_draft = tab.draft_id.take();
                    if let (Some(draft_id), Some(dir)) = (old_draft, &session_dir) {
                        if !preserved.contains(&draft_id) {
                            session::retire_draft(dir, &draft_id);
                        }
                    }
                    let auto_wrap = fill_tab(tab, path, loaded, indent);
                    tab.small_view = spec.paged;
                    if let Some(follow) = spec.follow {
                        tab.follow = follow.then(Follow::from_end);
                    }
                    restore = spec.restore_pos.map(|pos| (tab.edit, pos));
                    if let Some(follow) = &mut tab.follow {
                        if followed_end {
                            follow.jump = true;
                            follow.jump_from = None;
                        }
                    }
                    tab.saved_draft_seq = tab.draft_seq;
                    reloaded_tab_id = Some(tab.id);
                    win.notice = match spec.follow {
                        Some(true) => {
                            format!("Following {} (read-only)", tab.label)
                        }
                        Some(false) => {
                            format!("{} can be edited again", tab.label)
                        }
                        None => format!("Reloaded {}", tab.label),
                    };
                    win.sync_follow_timer();
                    win.wrap_for(auto_wrap);
                    if win.active == tab_pos {
                        win.sync_panel_for_mode();
                        win.layout();
                        revalidate_win = Some(win_idx);
                    }
                    autosave_win = Some(win_idx);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    win.notice = "Reload cancelled".into();
                }
                Err(error) => {
                    win.notice = format!(
                        "Couldn't reload {} — keeping current buffer",
                        path.display()
                    );
                    reload_error = Some((
                        win.hwnd,
                        format!("Couldn't reload {}.\n\n{error}", path.display()),
                    ));
                }
            }
            win.update_title();
            win.layout();
            break;
        }
        if let Some(tab_id) = reloaded_tab_id {
            self.mark_search_results_stale(tab_id);
        }
        if let Some(win_idx) = autosave_win {
            self.schedule_autosave(win_idx);
        }
        if let Some(win_idx) = revalidate_win {
            self.run_validation_for_active(win_idx);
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
        if let Some((hwnd, msg)) = reload_error {
            self.push_alert(hwnd, msg);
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
                    self.windows[win_idx].reopen_tab(tab_idx);
                    unsafe { SetForegroundWindow(hwnd) };
                    self.windows[index].layout();
                    return;
                }
                let reuse_blank = self.windows[index].tabs.len() == 1
                    && self.windows[index].selected().is_some_and(|tab| {
                        tab.path.is_none() && !tab.dirty() && editor::length(tab.edit) == 0
                    });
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
        let mut search_err: Option<(HWND, String)> = None;
        let mut found = None;
        for (index, window) in self.windows.iter_mut().enumerate() {
            let Some(pos) = window.tabs.iter().position(|tab| tab.id == id) else {
                continue;
            };
            let tab = &mut window.tabs[pos];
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
                window.stop_progress_timer_if_idle();
                window.layout();
                break;
            }
            if let Mode::View { cancelled, .. } = &mut tab.mode {
                cancelled.store(false, Ordering::Relaxed);
            }
            match result {
                Ok(Some((offset, matched_bytes))) => {
                    found = Some((
                        index,
                        pos,
                        PageMatch {
                            offset,
                            matched_bytes: Some(matched_bytes),
                            query,
                            options,
                        },
                    ));
                }
                Ok(None) => {
                    window.notice = if !options.regex
                        && document::count_unrepresentable_chars(&query, tab.format.encoding()) > 0
                    {
                        format!(
                            "No matches — query cannot be encoded in {}",
                            tab.format.label()
                        )
                    } else {
                        "No matches".into()
                    };
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    window.notice = "Search cancelled".into();
                }
                Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                    window.notice = error.to_string();
                }
                Err(error) => {
                    search_err = Some((window.hwnd, error.to_string()));
                }
            }
            window.stop_progress_timer_if_idle();
            window.layout();
            break;
        }
        if let Some((index, pos, found)) = found {
            self.open_match(index, pos, found);
        }
        if let Some((hwnd, msg)) = search_err {
            self.push_alert(hwnd, msg);
        }
    }

    pub(super) fn finish_reveal_failed(&mut self, window: u64, path: PathBuf) {
        if let Some(index) = self.index_by_id(window) {
            let window = &mut self.windows[index];
            window.notice = format!(
                "Couldn't show {} in Explorer; it may have been moved or deleted",
                file_label(&path)
            );
            refresh(window.hwnd);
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
        win.comparing = false;
        match win.compared_text() {
            Some((shown, edits)) if shown == text => {
                win.show_comparison(text, edits, summary);
            }
            // The text has changed since, so compare it again after a pause.
            _ => win.sync_comparison(),
        }
        if let Some((step, _)) = win.pending_step.take() {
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
        let mut search_err: Option<(HWND, String)> = None;
        for window in &mut self.windows {
            let is_active = window.selected().is_some_and(|tab| tab.id == id);
            let Some(tab) = window.tabs.iter_mut().find(|tab| tab.id == id) else {
                continue;
            };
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
                window.stop_progress_timer_if_idle();
                window.layout();
                break;
            }
            let doc_revision = tab.edit_seq;
            let Mode::View {
                total: file_total,
                cancelled,
                ..
            } = &mut tab.mode
            else {
                break;
            };
            cancelled.store(false, Ordering::Relaxed);
            let file_len = *file_total;
            let query_preview = search::compact_preview(&query, 60);
            let mut refresh_active_results = false;
            match result {
                Ok(all) => {
                    if all.matches.is_empty() {
                        tab.search.results = None;
                        refresh_active_results = is_active;
                        window.notice = if !options.regex
                            && document::count_unrepresentable_chars(&query, tab.format.encoding())
                                > 0
                        {
                            format!(
                                "No matches — query cannot be encoded in {}",
                                tab.format.label()
                            )
                        } else {
                            format!("No matches for \"{query_preview}\"")
                        };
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
                                target: MatchTarget::Large { offset: m.offset },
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
                Err(error) => {
                    search_err = Some((window.hwnd, error.to_string()));
                }
            }
            if refresh_active_results {
                window.cross_tab_results = None;
                window.refresh_results_controls();
            }
            window.stop_progress_timer_if_idle();
            window.layout();
            break;
        }
        if let Some((hwnd, msg)) = search_err {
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
        let mut format_err: Option<(HWND, String)> = None;
        let mut revalidate_win: Option<usize> = None;
        let mut formatted: Option<(usize, HWND)> = None;
        for (win_idx, window) in self.windows.iter_mut().enumerate() {
            let Some(tab_pos) = window.tabs.iter().position(|tab| tab.id == id) else {
                continue;
            };
            let tab = &mut window.tabs[tab_pos];
            tab.formatting = false;
            let edit = tab.edit;
            if tab.viewing() || tab.language != language || editor::text(edit) != before {
                window.notice = "The document changed while formatting".into();
            } else {
                match result {
                    Ok(after) if before == after => {
                        window.notice = "Document already formatted".into();
                        tab.validation = ValidationState::Valid;
                    }
                    Ok(after) => {
                        editor::replace_text(edit, &after);
                        editor::collapse_selection(edit);
                        formatted = Some((win_idx, edit));
                        window.notice = label.into();
                        if window.active == tab_pos {
                            revalidate_win = Some(win_idx);
                        }
                    }
                    Err(error) => {
                        format_err = Some((window.hwnd, error));
                    }
                }
            }
            window.update_title();
            break;
        }
        if let Some((win_idx, edit)) = formatted {
            self.text_changed(win_idx, edit);
        }
        if let Some(win_idx) = revalidate_win {
            self.run_validation_for_active(win_idx);
        }
        if let Some((hwnd, msg)) = format_err {
            self.push_alert(hwnd, msg);
        }
    }

    pub(super) fn finish_validated(
        &mut self,
        id: u64,
        seq: u64,
        language: Language,
        result: Option<Result<(), Diagnostic>>,
        spans: Vec<HighlightSpan>,
        explicit: bool,
    ) {
        let live_diagnostics = self.settings.live_diagnostics;
        for window in &mut self.windows {
            let syntax_highlight = window.syntax_highlight;
            let Some(tab) = window.tabs.iter_mut().find(|tab| tab.id == id) else {
                continue;
            };
            if tab.validation_seq == seq && tab.language == language && !tab.viewing() {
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
                            ValidationState::Error(diag) => {
                                format!("⚠ {}", diag.detail())
                            }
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
            break;
        }
        for window in &self.windows {
            window.schedule_stale_pane();
        }
    }

    pub(super) fn finish_update_checked(
        &mut self,
        window: Option<u64>,
        manual: bool,
        channel: UpdateChannel,
        result: Result<Option<UpdateInfo>, String>,
    ) {
        self.checking_update = false;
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
