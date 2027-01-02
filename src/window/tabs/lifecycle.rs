//! Tab creation, activation, switching, reloading, and open-request dispatch.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Instant,
};

use windows_sys::Win32::{
    Foundation::{HINSTANCE, HWND},
    UI::{Controls::EM_GETFIRSTVISIBLELINE, WindowsAndMessaging::SetForegroundWindow},
};

use crate::{
    chrome::Palette,
    document::Encoding,
    editor::{self, message},
    highlight, session,
    window::{
        ActiveRequest, App, Job, ModalTask, RequestKind, SplitMode, Window, apply_tab_width,
        sync_dirty_tab,
    },
};

use super::{
    io_restore::{file_label, fill_tab, open_file_in_worker},
    mode::{Loaded, Mode, OpenBatch, ReloadSpec, Restored},
    state::Tab,
};

impl Window {
    pub(in crate::window) fn create_editor(&self, instance: HINSTANCE) -> HWND {
        let edit = editor::create(self.hwnd, instance, self.fonts.edit);
        if !edit.is_null() {
            let palette = Palette::for_theme(self.dark);
            editor::set_background(edit, palette.paper, self.dark);
            editor::set_visual_aids(edit, self.visual_aids);
            apply_tab_width(edit, self.tab_width);
            editor::apply_highlights(edit, &[], highlight::default_color(self.dark));
            editor::set_view(edit, self.wrap, self.zoom);
        }
        edit
    }

    /// Opens a tab: in the left pane, or in the right one if it is already there.
    pub(in crate::window) fn activate(&mut self, tab_idx: usize) {
        if tab_idx >= self.tabs.len() {
            return;
        }
        let old = self.selected().map(|tab| tab.id);
        let new = Some(self.tabs[tab_idx].id);
        let left = if old == new {
            self.split_left
        } else {
            // Only a same-document split brings its tab back to the left, beside the clone.
            let same_document = matches!(self.split_mode, SplitMode::SplitEditor { .. });
            old.filter(|_| self.right_tab_id() == new && !same_document)
        };
        self.show_tab(tab_idx, left);
        self.focus_editor();
    }

    /// Keeps the active tab after the one at `removed` is gone. If that was the active tab, the
    /// other split pane or a neighbour takes over.
    pub(super) fn activate_after_removal(&mut self, removed: usize) {
        let other_pane = self
            .split_left
            .filter(|_| removed == self.active)
            .and_then(|id| self.tabs.iter().position(|tab| tab.id == id));
        let next = other_pane.unwrap_or_else(|| {
            let shift = usize::from(removed < self.active);
            (self.active - shift).min(self.tabs.len() - 1)
        });
        if removed == self.active {
            self.active = usize::MAX;
        } else {
            self.active = next;
        }
        self.activate(next);
    }

    /// Shows the tab of a file the user opened again, which also retries one that can't be read.
    pub(in crate::window) fn focus_or_retry_tab(&mut self, tab_idx: usize) {
        if tab_idx == self.active {
            self.ensure_loaded(tab_idx);
        }
        self.activate(tab_idx);
    }

    pub(in crate::window) fn show_tab(&mut self, tab_idx: usize, left: Option<u64>) {
        let prev_id = self.selected().map(|tab| tab.id);
        // Keep the previously active tab hot for instant Ctrl+Tab ping-ponging.
        let now = Instant::now();
        if let Some(prev) = self.tabs.get_mut(self.active) {
            prev.hibernate.last_active_at = now;
        }
        if let Some(next) = self.tabs.get_mut(tab_idx) {
            next.hibernate.last_active_at = now;
        }
        // A failure is not repeated while the tab just stays active: a dead share takes seconds.
        let tried = self.tabs[tab_idx]
            .unloaded()
            .is_some_and(|held| held.error.is_some());
        if tab_idx != self.active || !tried {
            self.ensure_loaded(tab_idx);
        }
        self.cancel_live_search();
        self.save_active_search_ui();
        self.clone_focused &= self.active == tab_idx;
        self.split_left = left;
        self.active = tab_idx;
        self.notice.clear();
        self.sync_panel_for_mode();
        self.load_active_search_ui();
        self.layout();
        self.update_preview(false);
        self.update_title();
        self.schedule_stale_pane();
        self.sync_hibernate_timer();
        if self.selected().map(|tab| tab.id) != prev_id {
            self.check_active_tab_external_change_and_apply();
        }
    }
}

impl App {
    pub(in crate::window) fn force_reload_active_tab(&mut self, win_idx: usize) {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return;
        };
        let window_id = window.id;
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.path.is_none() {
            tab.disk_conflict = false;
            window.layout();
            return;
        }
        let tab_id = tab.id;
        if tab.dirty() {
            self.deferred
                .push_back(ModalTask::ConfirmConflictReload { window_id, tab_id });
            return;
        }
        self.schedule_conflict_reload(window_id, tab_id);
    }

    pub(in crate::window) fn schedule_conflict_reload(&mut self, window_id: u64, tab_id: u64) {
        self.schedule_reload_internal(window_id, tab_id, None, false, None);
    }

    /// Brings a file that could be edited into the paged viewer to follow its end, or back.
    pub(in crate::window) fn schedule_follow(&mut self, window_id: u64, tab_id: u64, follow: bool) {
        self.schedule_reload_internal(window_id, tab_id, None, false, Some(follow));
    }

    pub(in crate::window) fn schedule_reopen_with_encoding(
        &mut self,
        window_id: u64,
        tab_id: u64,
        encoding: Encoding,
    ) {
        self.schedule_reload_internal(window_id, tab_id, Some(encoding), true, None);
    }

    pub(in crate::window) fn schedule_reload_preserving_pos(
        &mut self,
        window_id: u64,
        tab_id: u64,
    ) {
        self.schedule_reload_internal(window_id, tab_id, None, true, None);
    }

    fn schedule_reload_internal(
        &mut self,
        window_id: u64,
        tab_id: u64,
        forced_encoding: Option<Encoding>,
        preserve_pos: bool,
        follow: Option<bool>,
    ) {
        let Some(index) = self.index_by_id(window_id) else {
            return;
        };
        let target = {
            let Some(tab) = self.windows[index].tab_mut(tab_id) else {
                return;
            };
            let Some(path) = tab.path.clone() else {
                tab.disk_conflict = false;
                tab.external_changed = false;
                self.windows[index].layout();
                return;
            };
            tab.reload_token += 1;
            let restore_page = match tab.mode {
                Mode::View { start, .. } if preserve_pos => Some(start),
                _ => None,
            };
            let restore_pos = if preserve_pos {
                let caret = editor::selection(tab.edit);
                let first_vis = message(tab.edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
                Some((caret.start, caret.end, first_vis))
            } else {
                None
            };
            let preferred_encoding = if forced_encoding.is_none() {
                tab.disk_encoding
            } else {
                None
            };
            (
                path,
                ReloadSpec {
                    forced_encoding,
                    preferred_encoding,
                    restore_pos,
                    restore_page,
                    paged: follow.unwrap_or(tab.paging.small_view),
                    follow,
                    ..ReloadSpec::new(tab.id, tab.reload_token, tab.edit_seq)
                },
            )
        };
        self.open_into(index, vec![target.0], Some(target.1));
    }

    pub(in crate::window) fn find_tab(&self, id: u64) -> Option<(usize, usize)> {
        self.windows.iter().enumerate().find_map(|(index, window)| {
            let pos = window.tabs.iter().position(|tab| tab.id == id)?;
            Some((index, pos))
        })
    }

    /// Takes over a restored tab that took long to read.
    pub(in crate::window) fn finish_tab_read(&mut self, id: u64, read: io::Result<Restored>) {
        let Some((index, pos)) = self.find_tab(id) else {
            return;
        };
        let window = &mut self.windows[index];
        window.finish_load(pos, read);
        if pos == window.active {
            window.show_tab(pos, window.split_left);
            self.run_validation_for_active(index);
        } else {
            window.layout();
        }
    }

    /// Opens the file of a tab whose draft can't be read. The draft stays on the disk, and is
    /// offered again at the next start.
    pub(in crate::window) fn open_file_without_draft(&mut self, win_idx: usize) {
        let window = &mut self.windows[win_idx];
        let active = window.active;
        let Some(tab) = window.selected_mut().filter(|tab| tab.path.is_some()) else {
            return;
        };
        let Mode::Unloaded(unloaded) = &mut tab.mode else {
            return;
        };
        let Some(id) = unloaded.saved.draft_id.take() else {
            return;
        };
        unloaded.saved.dirty = false;
        tab.draft_id = None;
        sync_dirty_tab(tab);
        self.preserved_draft_ids.insert(id);
        if let Some(dir) = &self.session_dir {
            // The next snapshot no longer says which file the draft belongs to.
            if session::backup_manifest(dir).is_err() {
                self.manifest_backup_failed = true;
            }
        }
        window.ensure_loaded(active);
        window.show_tab(active, window.split_left);
        window.notice = "Opened the saved file; the unreadable draft is kept on disk".into();
        self.schedule_autosave(win_idx);
        self.run_validation_for_active(win_idx);
    }

    /// Reads a page of the paged viewer and does with it what `then` says.
    pub(in crate::window) fn find_open_path(
        &self,
        path: &Path,
        canonical: Option<&Path>,
    ) -> Option<(usize, usize)> {
        for (win_idx, window) in self.windows.iter().enumerate() {
            if let Some(tab_idx) = window
                .tabs
                .iter()
                .position(|tab| tab.is_file(path, canonical))
            {
                return Some((win_idx, tab_idx));
            }
        }
        None
    }

    pub(in crate::window) fn new_tab(
        &mut self,
        win_idx: usize,
        loaded: Option<(PathBuf, Loaded)>,
    ) -> bool {
        let id = self.id();
        let window = &mut self.windows[win_idx];
        let edit = window.create_editor(self.instance);
        if edit.is_null() {
            let hwnd = window.hwnd;
            self.push_alert(hwnd, "Lightpad couldn't create a text buffer.");
            return false;
        }
        let mut tab = Tab::new(id, edit);
        let opened_path = loaded.as_ref().map(|(p, _)| p.clone());
        let has_loaded = loaded.is_some();
        let mut auto_wrap = false;
        let indent = self.format_options.indent;
        if let Some((path, loaded)) = loaded {
            auto_wrap = fill_tab(&mut tab, path, loaded, indent);
        }
        window.tabs.push(tab);
        window.wrap_for(auto_wrap);
        window.activate(window.tabs.len() - 1);
        if let Some(path) = opened_path {
            self.settings.push_recent(&path);
            self.save_settings();
        }
        self.schedule_autosave(win_idx);
        if has_loaded {
            self.run_validation_for_active(win_idx);
        }
        true
    }

    pub(in crate::window) fn open_paths(&mut self, win_idx: usize, paths: Vec<PathBuf>) {
        self.open_into(win_idx, paths, None);
    }

    fn open_into(&mut self, win_idx: usize, paths: Vec<PathBuf>, replace: Option<ReloadSpec>) {
        if paths.is_empty() {
            return;
        }
        let mut to_open = Vec::with_capacity(paths.len());
        if replace.is_none() {
            for path in paths {
                // Other spellings of an open file are found once the worker has resolved the path.
                let open = self
                    .find_open_path(&path, None)
                    .filter(|&(win, tab)| self.windows[win].tabs[tab].path.as_ref() == Some(&path));
                if let Some((open_win, open_tab)) = open {
                    let hwnd = self.windows[open_win].hwnd;
                    self.windows[open_win].focus_or_retry_tab(open_tab);
                    unsafe { SetForegroundWindow(hwnd) };
                } else {
                    to_open.push(path);
                }
            }
        } else {
            to_open = paths;
        }
        if to_open.is_empty() {
            return;
        }
        let batch_id = self.id();
        let mut queued = Vec::with_capacity(to_open.len());
        for path in &to_open {
            let req_id = self.id();
            let item_cancelled = Arc::new(AtomicBool::new(false));
            let kind = match replace {
                Some(spec) => RequestKind::Reload {
                    tab_id: spec.tab_id,
                },
                None => RequestKind::Open { batch_id },
            };
            self.windows[win_idx].active_requests.insert(
                req_id,
                ActiveRequest {
                    kind,
                    cancelled: Arc::clone(&item_cancelled),
                },
            );
            queued.push((path.clone(), req_id, item_cancelled));
        }
        let window = &mut self.windows[win_idx];
        let id = window.id;
        let first_label = file_label(&to_open[0]);
        let done = Arc::new(AtomicU64::new(0));
        let total = Arc::new(AtomicU64::new(0));
        let batch_cancelled = Arc::new(AtomicBool::new(false));
        window.sync_pending_ui();
        window.open_batch = Some(OpenBatch {
            id: batch_id,
            label: first_label,
            done: Arc::clone(&done),
            total: Arc::clone(&total),
            cancelled: Arc::clone(&batch_cancelled),
        });
        window.start_progress_timer();
        window.layout();
        let worker = self.worker();
        thread::spawn(move || {
            for (path, request_id, item_cancelled) in queued {
                if batch_cancelled.load(Ordering::Relaxed) {
                    break;
                }
                done.store(0, Ordering::Relaxed);
                total.store(0, Ordering::Relaxed);
                let is_cancelled = || {
                    item_cancelled.load(Ordering::Relaxed)
                        || batch_cancelled.load(Ordering::Relaxed)
                };
                let on_progress = |d, t| {
                    done.store(d, Ordering::Relaxed);
                    total.store(t, Ordering::Relaxed);
                };
                let data = open_file_in_worker(&path, replace, is_cancelled, on_progress);
                if !worker.try_send(Job::Opened {
                    window: id,
                    request_id,
                    path,
                    data,
                    replace,
                }) {
                    return;
                }
                if batch_cancelled.load(Ordering::Relaxed) {
                    break;
                }
            }
        });
    }

    pub(in crate::window) fn take_open_request(
        &mut self,
        origin_window_id: u64,
        request_id: u64,
    ) -> Option<(usize, bool)> {
        let win_idx = self
            .index_by_id(origin_window_id)
            .filter(|&i| self.windows[i].active_requests.contains_key(&request_id))
            .or_else(|| {
                self.windows
                    .iter()
                    .position(|w| w.active_requests.contains_key(&request_id))
            })?;
        let win = &mut self.windows[win_idx];
        let req = win.active_requests.remove(&request_id)?;
        let cancelled = req.cancelled.load(Ordering::Relaxed);
        win.sync_pending_ui();
        win.stop_progress_timer_if_idle();
        win.layout();
        Some((win_idx, cancelled))
    }
}
