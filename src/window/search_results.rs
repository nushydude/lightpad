//! Find-all / cross-tab / folder search results, results drawer UI, copy, stale tracking and jumping to matches.

use super::*;
use crate::window::search_ui::{PagedSearchHandle, clamped_selection_bytes};

#[derive(Clone)]
pub(super) enum MatchTarget {
    Edit {
        start: i32,
        end: i32,
    },
    Large {
        offset: u64,
        byte_len: usize,
    },
    File {
        path: PathBuf,
        utf16_start: i32,
        utf16_end: i32,
    },
}

#[derive(Clone)]
pub(super) struct SearchHit {
    pub(super) tab_id: u64,
    pub(super) doc_revision: u64,
    pub(super) target: MatchTarget,
}

#[derive(Clone)]
pub(super) struct SearchResults {
    pub(super) query: String,
    pub(super) options: SearchOptions,
    pub(super) cross_tab: bool,
    pub(super) folder: Option<PathBuf>,
    pub(super) stale: bool,
    pub(super) hits: Vec<SearchHit>,
    pub(super) header: String,
    pub(super) rows: Vec<String>,
}

struct ActiveFolderSearch {
    request_id: u64,
    cancelled: Arc<AtomicBool>,
}

thread_local! {
    static FOLDER_SEARCHES: RefCell<HashMap<u64, ActiveFolderSearch>> = RefCell::new(HashMap::new());
}

pub(super) fn cancel_folder_search(window_id: u64) {
    FOLDER_SEARCHES.with(|map| {
        if let Some(active) = map.borrow_mut().remove(&window_id) {
            active.cancelled.store(true, Ordering::Relaxed);
        }
    });
}

fn folder_label(folder: &Path) -> String {
    folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| folder.to_string_lossy().into_owned())
}

impl SearchResults {
    pub(super) fn filter_mode(&self) -> Option<bool> {
        search::filter_mode_from_header(&self.header)
    }

    pub(super) fn mark_stale(&mut self) -> bool {
        if self.stale {
            return false;
        }
        self.stale = true;
        if !self.header.starts_with("⚠ Outdated · ") {
            self.header = format!("⚠ Outdated · {}", self.header);
        }
        true
    }
}

impl Window {
    pub(super) fn active_results(&self) -> Option<&SearchResults> {
        self.cross_tab_results
            .as_ref()
            .or_else(|| self.selected().and_then(|t| t.search.results.as_ref()))
    }

    pub(super) fn refresh_results_controls(&self) {
        let list = self.controls.results_list;
        let prev_sel = message(list, LB_GETCURSEL, 0, 0);
        message(list, WM_SETREDRAW, 0, 0);
        message(list, LB_RESETCONTENT, 0, 0);
        if let Some(res) = self.active_results() {
            unsafe { SetWindowTextW(self.controls.results_header, wide(&res.header).as_ptr()) };
            if !res.rows.is_empty() {
                let bytes: usize = res.rows.iter().map(|r| (r.len() + 1) * 2).sum();
                message(list, LB_INITSTORAGE, res.rows.len(), bytes as isize);
                let mut max_chars = 0usize;
                for row in &res.rows {
                    max_chars = max_chars.max(row.chars().count());
                    message(list, LB_ADDSTRING, 0, wide(row).as_ptr() as isize);
                }
                message(
                    list,
                    LB_SETHORIZONTALEXTENT,
                    (max_chars * self.chrome.scale(8) as usize).min(4096),
                    0,
                );
                if prev_sel >= 0 && (prev_sel as usize) < res.rows.len() {
                    message(list, LB_SETCURSEL, prev_sel as usize, 0);
                }
            } else {
                message(list, LB_SETHORIZONTALEXTENT, 0, 0);
            }
        } else {
            message(list, LB_SETHORIZONTALEXTENT, 0, 0);
        }
        message(list, WM_SETREDRAW, 1, 0);
        unsafe { InvalidateRect(list, null(), 1) };
    }

    pub(super) fn set_tab_results(&mut self, results: Option<SearchResults>) {
        cancel_folder_search(self.id);
        self.cross_tab_results = None;
        if let Some(tab) = self.selected_mut() {
            tab.search.results = results;
        }
        self.refresh_results_controls();
        self.layout();
    }

    pub(super) fn set_cross_tab_results(&mut self, results: Option<SearchResults>) {
        cancel_folder_search(self.id);
        self.cross_tab_results = results;
        self.refresh_results_controls();
        self.layout();
    }

    pub(super) fn clear_active_results(&mut self) {
        cancel_folder_search(self.id);
        if self.cross_tab_results.is_some() {
            self.cross_tab_results = None;
        } else if let Some(tab) = self.selected_mut() {
            tab.search.results = None;
        }
        self.refresh_results_controls();
        self.layout();
    }
}

struct ComGuard(bool);

impl ComGuard {
    fn init() -> Self {
        let hr = unsafe {
            windows_sys::Win32::System::Com::CoInitializeEx(
                null(),
                windows_sys::Win32::System::Com::COINIT_APARTMENTTHREADED as u32,
            )
        };
        Self(hr == S_OK || hr == S_FALSE)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows_sys::Win32::System::Com::CoUninitialize() };
        }
    }
}

unsafe extern "system" fn browse_folder_callback(
    hwnd: HWND,
    msg: u32,
    _lparam: LPARAM,
    data: LPARAM,
) -> i32 {
    if msg == BFFM_INITIALIZED && data != 0 {
        unsafe { SendMessageW(hwnd, BFFM_SETSELECTIONW, 1, data) };
    }
    0
}

pub(super) fn pick_folder_dialog(owner: HWND, initial: Option<&Path>) -> Option<PathBuf> {
    let _com = ComGuard::init();
    let initial_wide = initial.filter(|p| p.is_dir()).map(wide);
    let title = wide("Choose a folder to search");
    let bi = BROWSEINFOW {
        hwndOwner: owner,
        pidlRoot: null_mut(),
        pszDisplayName: null_mut(),
        lpszTitle: title.as_ptr(),
        ulFlags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_NONEWFOLDERBUTTON | BIF_EDITBOX,
        lpfn: Some(browse_folder_callback),
        lParam: initial_wide.as_ref().map_or(0, |w| w.as_ptr() as isize),
        iImage: 0,
    };
    let pidl = unsafe { SHBrowseForFolderW(&bi) };
    if pidl.is_null() {
        return None;
    }
    let mut path_buf = vec![0u16; 32_768];
    let ok = unsafe { SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr()) };
    unsafe { windows_sys::Win32::System::Com::CoTaskMemFree(pidl.cast()) };
    if ok == 0 {
        return None;
    }
    let len = path_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(path_buf.len());
    (len > 0).then(|| PathBuf::from(OsString::from_wide(&path_buf[..len])))
}

impl App {
    pub(super) fn run_find_in_folder(&mut self, win_idx: usize) {
        let win = &mut self.windows[win_idx];
        if matches!(win.panel(), Panel::Hidden | Panel::GoTo) || win.query_text().is_empty() {
            win.show_panel(Panel::Find);
            if self.windows[win_idx].query_text().is_empty() {
                self.windows[win_idx].set_notice("Enter a search query, then run Find in Folder");
                return;
            }
        }
        let window_id = self.windows[win_idx].id;
        let hwnd = self.windows[win_idx].hwnd;
        let initial = self.windows[win_idx]
            .selected()
            .and_then(|t| t.path.as_deref())
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        self.deferred.push_back(ModalTask::FindInFolder {
            window_id,
            hwnd,
            initial,
        });
    }

    pub(super) fn find_in_folder(&mut self, win_idx: usize, folder: PathBuf) {
        if !folder.is_dir() {
            self.windows[win_idx]
                .set_notice(format!("Folder does not exist: {}", folder.display()));
            return;
        }
        let query = self.windows[win_idx].query_text();
        if query.is_empty() {
            self.windows[win_idx].show_panel(Panel::Find);
            return;
        }
        self.find_history.push(&query);
        let options = self.windows[win_idx].search_options();
        if self.windows[win_idx]
            .compile_panel_query(&query, options)
            .is_none()
        {
            self.windows[win_idx].set_cross_tab_results(None);
            return;
        }
        let request_id = self.id();
        let window_id = self.windows[win_idx].id;
        let cancelled = Arc::new(AtomicBool::new(false));
        let label = folder_label(&folder);
        let header = search::format_results_header(
            search::ResultsScope::Folder(&label),
            &query,
            options,
            0,
            0,
            0,
            false,
            true,
        );
        {
            let win = &mut self.windows[win_idx];
            win.notice = format!("Searching in \"{label}\"…");
            win.set_cross_tab_results(Some(SearchResults {
                query: query.clone(),
                options,
                cross_tab: false,
                folder: Some(folder.clone()),
                stale: false,
                hits: Vec::new(),
                header,
                rows: Vec::new(),
            }));
        }
        FOLDER_SEARCHES.with(|map| {
            map.borrow_mut().insert(
                window_id,
                ActiveFolderSearch {
                    request_id,
                    cancelled: Arc::clone(&cancelled),
                },
            );
        });
        let worker = self.worker();
        let config = search::FolderSearchConfig {
            max_hits: MAX_SEARCH_ALL_HITS,
            ..Default::default()
        };
        let folder_for_thread = folder.clone();
        let query_for_thread = query.clone();
        let spawned = thread::Builder::new()
            .name("lightpad-folder-search".into())
            .spawn(move || {
                let mut last_send = Instant::now();
                let mut pending_hits: Vec<search::FolderMatch> = Vec::new();
                let mut last_stats = search::FolderSearchStats::default();
                let result = search::search_folder_with_progress(
                    &folder_for_thread,
                    &query_for_thread,
                    options,
                    &config,
                    &cancelled,
                    |batch| {
                        last_stats = batch.stats;
                        if !batch.new_hits.is_empty() {
                            pending_hits.extend(batch.new_hits);
                        }
                        if batch.done
                            || (!pending_hits.is_empty()
                                && last_send.elapsed() >= Duration::from_millis(120))
                        {
                            let send_hits = std::mem::take(&mut pending_hits);
                            worker.send(Job::FolderSearched {
                                window: window_id,
                                request_id,
                                folder: folder_for_thread.clone(),
                                query: query_for_thread.clone(),
                                options,
                                batch: search::FolderSearchBatch {
                                    new_hits: send_hits,
                                    stats: last_stats.clone(),
                                    done: batch.done,
                                },
                            });
                            last_send = Instant::now();
                        }
                    },
                );
                if let Err(err) = result {
                    worker.send(Job::FolderSearched {
                        window: window_id,
                        request_id,
                        folder: folder_for_thread,
                        query: query_for_thread,
                        options,
                        batch: search::FolderSearchBatch {
                            new_hits: Vec::new(),
                            stats: search::FolderSearchStats {
                                cancelled: true,
                                ..last_stats
                            },
                            done: true,
                        },
                    });
                    let _ = err;
                }
            });
        if spawned.is_err() {
            cancel_folder_search(window_id);
            self.windows[win_idx].set_cross_tab_results(None);
            self.windows[win_idx].set_notice("Couldn't start folder search worker");
        }
    }

    pub(super) fn finish_folder_searched(
        &mut self,
        window_id: u64,
        request_id: u64,
        folder: PathBuf,
        query: String,
        options: SearchOptions,
        batch: search::FolderSearchBatch,
    ) {
        let is_current = FOLDER_SEARCHES.with(|map| {
            let mut map = map.borrow_mut();
            match map.get(&window_id) {
                Some(active) if active.request_id == request_id => {
                    if batch.done {
                        map.remove(&window_id);
                    }
                    true
                }
                _ => false,
            }
        });
        if !is_current {
            return;
        }
        let Some(win_idx) = self.index_by_id(window_id) else {
            cancel_folder_search(window_id);
            return;
        };
        let label = folder_label(&folder);
        let query_preview = search::compact_preview(&query, 50);
        let stats = batch.stats;
        let win = &mut self.windows[win_idx];

        if batch.done && stats.total_hits == 0 && !stats.cancelled {
            win.cross_tab_results = None;
            win.refresh_results_controls();
            win.notice = format!(
                "No matches for \"{query_preview}\" in \"{label}\" ({} file{} scanned)",
                stats.files_scanned,
                if stats.files_scanned == 1 { "" } else { "s" }
            );
            win.layout();
            return;
        }

        let Some(res) = win.cross_tab_results.as_mut() else {
            return;
        };
        let list = win.controls.results_list;
        let prev_max_chars = res
            .rows
            .iter()
            .map(|r| r.chars().count())
            .max()
            .unwrap_or(0);
        let mut max_chars = prev_max_chars;
        for m in batch.new_hits {
            let row = search::format_folder_row(&m.rel_path, m.line, &m.snippet);
            max_chars = max_chars.max(row.chars().count());
            if !batch.done {
                message(list, LB_ADDSTRING, 0, wide(&row).as_ptr() as isize);
            }
            res.rows.push(row);
            res.hits.push(SearchHit {
                tab_id: 0,
                doc_revision: 0,
                target: MatchTarget::File {
                    path: m.path,
                    utf16_start: m.utf16_start,
                    utf16_end: m.utf16_end,
                },
            });
        }
        let shown = res.hits.len();
        let header = if stats.cancelled {
            format!(
                "Find in folder \"{label}\"{}: \"{query_preview}\" — cancelled ({shown} match{} found)",
                if options.regex { " (regex)" } else { "" },
                if shown == 1 { "" } else { "es" }
            )
        } else {
            search::format_results_header(
                search::ResultsScope::Folder(&label),
                &query,
                options,
                stats.total_hits,
                shown,
                stats.files_with_hits,
                stats.truncated,
                !batch.done,
            )
        };
        res.header = header;
        if batch.done {
            if shown > 1 {
                // Sort deterministically by (path, line, utf16_start) so line 2 precedes line 10.
                let mut order: Vec<usize> = (0..res.rows.len()).collect();
                let sort_key = |idx: usize| {
                    let row_line = res.rows[idx]
                        .split(" |  ")
                        .next()
                        .and_then(|prefix| prefix.rsplit_once(':'))
                        .and_then(|(p, l)| Some((p, l.parse::<usize>().ok()?)));
                    let u16_start = match &res.hits[idx].target {
                        MatchTarget::File { utf16_start, .. } => *utf16_start,
                        MatchTarget::Edit { start, .. } => *start,
                        MatchTarget::Large { offset, .. } => (*offset).min(i32::MAX as u64) as i32,
                    };
                    match row_line {
                        Some((p, l)) => (p, l, u16_start),
                        None => (res.rows[idx].as_str(), 0, u16_start),
                    }
                };
                order.sort_by(|&a, &b| sort_key(a).cmp(&sort_key(b)));
                let sorted_rows: Vec<String> = order.iter().map(|&i| res.rows[i].clone()).collect();
                let sorted_hits: Vec<SearchHit> =
                    order.iter().map(|&i| res.hits[i].clone()).collect();
                res.rows = sorted_rows;
                res.hits = sorted_hits;
            }
            win.refresh_results_controls();
        } else {
            unsafe { SetWindowTextW(win.controls.results_header, wide(&res.header).as_ptr()) };
            if max_chars > prev_max_chars {
                message(
                    list,
                    LB_SETHORIZONTALEXTENT,
                    (max_chars * win.chrome.scale(8) as usize).min(4096),
                    0,
                );
            }
        }
        if batch.done {
            let mut extra = String::new();
            if stats.skipped_binary > 0 {
                extra.push_str(&format!(" · {} binary skipped", stats.skipped_binary));
            }
            if stats.skipped_large > 0 {
                extra.push_str(&format!(" · {} large skipped", stats.skipped_large));
            }
            win.notice = if stats.cancelled {
                format!(
                    "Folder search cancelled ({shown} match{} found)",
                    if shown == 1 { "" } else { "es" }
                )
            } else {
                format!(
                    "Found {} match{} in {} file{} ({} scanned){extra}",
                    stats.total_hits,
                    if stats.total_hits == 1 { "" } else { "es" },
                    stats.files_with_hits,
                    if stats.files_with_hits == 1 { "" } else { "s" },
                    stats.files_scanned
                )
            };
        }
        refresh(win.hwnd);
    }

    pub(super) fn copy_selected_result(&mut self, win_idx: usize) {
        let win = &self.windows[win_idx];
        let sel = message(win.controls.results_list, LB_GETCURSEL, 0, 0);
        if sel < 0 {
            return;
        }
        let text = win
            .active_results()
            .and_then(|res| search::format_copied_results(&res.rows, &[sel as usize]));
        let Some(text) = text else {
            return;
        };
        let hwnd = win.hwnd;
        if copy_to_clipboard(hwnd, &text) {
            self.windows[win_idx].notice = "Copied search result to clipboard".into();
            self.windows[win_idx].show_toast("✓ Copied result");
            refresh(hwnd);
        }
    }

    pub(super) fn find_all(&mut self, win_idx: usize) {
        let request_id = self.id();
        let query = self.windows[win_idx].query_text();
        if query.is_empty() {
            self.windows[win_idx].show_panel(Panel::Find);
            return;
        }
        self.find_history.push(&query);
        let window = &mut self.windows[win_idx];
        let options = window.search_options();
        let Some(compiled) = window.compile_panel_query(&query, options) else {
            window.set_tab_results(None);
            return;
        };
        let Some(tab) = window.selected() else {
            return;
        };
        let id = tab.id;
        if tab.is_paged() {
            let Some(PagedSearchHandle {
                file: mut source,
                cancelled,
                progress,
                hits: hits_counter,
            }) = window.begin_paged_search(request_id, RequestKind::PagedFindAll { tab_id: id }, 0)
            else {
                return;
            };
            let worker = self.worker();
            thread::spawn(move || {
                let stopped = || cancelled.load(Ordering::Relaxed);
                let result = source.find_all_with_progress(
                    &query,
                    options,
                    MAX_SEARCH_ALL_HITS,
                    stopped,
                    |pos, count| {
                        progress.store(pos, Ordering::Relaxed);
                        hits_counter.store(count as u64, Ordering::Relaxed);
                    },
                );
                worker.send(Job::SearchedAll {
                    tab: id,
                    request_id,
                    file: source,
                    result,
                    query,
                    options,
                });
            });
            return;
        }

        let doc_revision = tab.edit_seq;
        let in_selection = tab.search.in_selection;
        let edit = tab.edit;
        let text = editor::text(edit);
        let bounded = if let Some(sel) = in_selection {
            let (bs, be, _) = clamped_selection_bytes(&text, editor::length(edit), sel);
            compiled.find_all_bounded_in_range(&text, bs, be, MAX_SEARCH_ALL_HITS)
        } else {
            compiled.find_all_bounded(&text, MAX_SEARCH_ALL_HITS)
        };
        let total = bounded.total;
        let query_preview = search::compact_preview(&query, 60);
        if total == 0 {
            window.set_tab_results(None);
            window.notice = if in_selection.is_some() {
                format!("No matches for \"{query_preview}\" (in selection)")
            } else {
                format!("No matches for \"{query_preview}\"")
            };
            refresh(window.hwnd);
            return;
        }

        let mut hits = Vec::with_capacity(bounded.matches.len());
        let mut rows = Vec::with_capacity(bounded.matches.len());
        append_edit_search_rows(
            id,
            doc_revision,
            None,
            &text,
            &bounded.matches,
            140,
            &mut hits,
            &mut rows,
        );

        let scope = if in_selection.is_some() {
            search::ResultsScope::Selection
        } else {
            search::ResultsScope::Document
        };
        let header = search::format_results_header(
            scope,
            &query,
            options,
            total,
            hits.len(),
            1,
            total > hits.len(),
            false,
        );
        window.notice = if in_selection.is_some() {
            format!(
                "Found {total} match{} (in selection)",
                if total == 1 { "" } else { "es" }
            )
        } else {
            format!("Found {total} match{}", if total == 1 { "" } else { "es" })
        };
        window.set_tab_results(Some(SearchResults {
            query,
            options,
            cross_tab: false,
            folder: None,
            stale: false,
            hits,
            header,
            rows,
        }));
    }

    pub(super) fn mark_search_results_stale(&mut self, tab_id: u64) {
        for win in &mut self.windows {
            let mut update_header = false;
            let active_id = win.selected().map(|t| t.id);
            if let Some(res) = &mut win.cross_tab_results {
                if res.hits.iter().any(|h| h.tab_id == tab_id) && res.mark_stale() {
                    update_header = true;
                }
            }
            for tab in &mut win.tabs {
                if tab.id == tab_id {
                    tab.search.in_selection = None;
                    if let Some(res) = &mut tab.search.results {
                        if res.mark_stale()
                            && win.cross_tab_results.is_none()
                            && active_id == Some(tab_id)
                        {
                            update_header = true;
                        }
                    }
                }
            }
            if update_header {
                if let Some(res) = win.active_results() {
                    unsafe {
                        SetWindowTextW(win.controls.results_header, wide(&res.header).as_ptr())
                    };
                }
            }
        }
    }

    pub(super) fn refresh_active_results(&mut self, win_idx: usize) {
        let Some((query, options, cross_tab, folder, filter_invert)) =
            self.windows[win_idx].active_results().map(|r| {
                (
                    r.query.clone(),
                    r.options,
                    r.cross_tab,
                    r.folder.clone(),
                    r.filter_mode(),
                )
            })
        else {
            return;
        };
        {
            let win = &mut self.windows[win_idx];
            let panel = win.panel();
            let enable_multiline = query.contains('\n');
            let multiline_changed = enable_multiline
                && !win.multiline_search()
                && matches!(panel, Panel::Find | Panel::Replace);
            win.syncing_search_ui = true;
            win.sync_search_controls(
                (panel != Panel::GoTo).then_some(query.as_str()),
                None,
                options,
                enable_multiline.then_some(true),
            );
            if let Some(tab) = win.selected_mut() {
                tab.search.query = query;
                tab.search.match_case = options.match_case;
                tab.search.whole_word = options.whole_word;
                tab.search.use_regex = options.regex;
                if enable_multiline {
                    tab.search.multiline = true;
                }
            }
            win.update_panel_hint();
            if multiline_changed {
                win.layout();
            }
            win.syncing_search_ui = false;
        }
        if let Some(invert) = filter_invert {
            self.filter_lines(win_idx, invert);
        } else if let Some(folder) = folder {
            self.find_in_folder(win_idx, folder);
        } else if cross_tab {
            self.find_all_tabs(win_idx);
        } else {
            self.find_all(win_idx);
        }
    }

    pub(super) fn run_filter_lines(&mut self, win_idx: usize, invert: bool) {
        let win = &mut self.windows[win_idx];
        if matches!(win.panel(), Panel::Hidden | Panel::GoTo) || win.query_text().is_empty() {
            win.show_panel(Panel::Find);
            if self.windows[win_idx].query_text().is_empty() {
                self.windows[win_idx].set_notice(if invert {
                    "Enter a query, then run Filter Lines (Exclude)"
                } else {
                    "Enter a query, then run Filter Lines (Grep View)"
                });
                return;
            }
        }
        self.filter_lines(win_idx, invert);
    }

    /// Live-updates an already-open Line Filter (Grep View) on editable tabs as the query changes.
    pub(super) fn refresh_filter_if_active(&mut self, win_idx: usize) {
        let Some(invert) = self.windows[win_idx]
            .active_results()
            .and_then(SearchResults::filter_mode)
        else {
            return;
        };
        if self.windows[win_idx].selected().is_some_and(Tab::is_paged) {
            return;
        }
        if self.windows[win_idx].query_text().is_empty() {
            return;
        }
        self.filter_lines(win_idx, invert);
    }

    pub(super) fn filter_lines(&mut self, win_idx: usize, invert: bool) {
        let request_id = self.id();
        let query = self.windows[win_idx].query_text();
        if query.is_empty() {
            self.windows[win_idx].show_panel(Panel::Find);
            return;
        }
        self.find_history.push(&query);
        let window = &mut self.windows[win_idx];
        let options = window.search_options();
        let Some(compiled) = window.compile_panel_query(&query, options) else {
            window.set_tab_results(None);
            return;
        };
        let Some(tab) = window.selected() else {
            return;
        };
        let id = tab.id;
        if tab.is_paged() {
            let Some(PagedSearchHandle {
                file: mut source,
                cancelled,
                progress,
                hits: hits_counter,
            }) = window.begin_paged_search(request_id, RequestKind::PagedFindAll { tab_id: id }, 0)
            else {
                return;
            };
            let worker = self.worker();
            thread::spawn(move || {
                let stopped = || cancelled.load(Ordering::Relaxed);
                let result = source.filter_lines_with_progress(
                    &query,
                    options,
                    invert,
                    MAX_SEARCH_ALL_HITS,
                    240,
                    stopped,
                    |pos, count| {
                        progress.store(pos, Ordering::Relaxed);
                        hits_counter.store(count as u64, Ordering::Relaxed);
                    },
                );
                worker.send(Job::FilteredLines {
                    tab: id,
                    request_id,
                    file: source,
                    result,
                    query,
                    options,
                    invert,
                });
            });
            return;
        }

        let doc_revision = tab.edit_seq;
        let in_selection = tab.search.in_selection;
        let edit = tab.edit;
        let text = editor::text(edit);
        let filter_opts = search::LineFilterOptions {
            invert,
            max_lines: MAX_SEARCH_ALL_HITS,
            max_snippet_chars: 240,
        };
        let filtered = if let Some(sel) = in_selection {
            let (bs, be, _) = clamped_selection_bytes(&text, editor::length(edit), sel);
            search::filter_lines_in_range(&compiled, &text, bs, be, filter_opts)
        } else {
            search::filter_lines_in_range(&compiled, &text, 0, text.len(), filter_opts)
        };
        let query_preview = search::compact_preview(&query, 60);
        if filtered.total_matching == 0 {
            window.set_tab_results(None);
            window.notice = match (invert, in_selection.is_some()) {
                (true, true) => format!("All lines matched \"{query_preview}\" (in selection)"),
                (true, false) => format!("All lines matched \"{query_preview}\""),
                (false, true) => format!("No lines matching \"{query_preview}\" (in selection)"),
                (false, false) => format!("No lines matching \"{query_preview}\""),
            };
            refresh(window.hwnd);
            return;
        }

        let mut hits = Vec::with_capacity(filtered.lines.len());
        let mut rows = Vec::with_capacity(filtered.lines.len());
        for line in filtered.lines {
            rows.push(search::format_filter_row(line.line, &line.text));
            hits.push(SearchHit {
                tab_id: id,
                doc_revision,
                target: MatchTarget::Edit {
                    start: line.utf16_start,
                    end: line.utf16_end,
                },
            });
        }
        let header = search::format_filter_header(
            &query,
            options,
            invert,
            in_selection.is_some(),
            filtered.total_matching,
            hits.len(),
            filtered.total_lines,
            filtered.truncated,
        );
        window.notice = format!(
            "Filtered {} of {} line{}",
            filtered.total_matching,
            filtered.total_lines,
            if filtered.total_lines == 1 { "" } else { "s" }
        );
        window.set_tab_results(Some(SearchResults {
            query,
            options,
            cross_tab: false,
            folder: None,
            stale: false,
            hits,
            header,
            rows,
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_filtered_lines(
        &mut self,
        id: u64,
        request_id: u64,
        file: LargeFile,
        result: io::Result<search::LargeFilterResult>,
        query: String,
        options: SearchOptions,
        invert: bool,
    ) {
        let Some((index, pos)) = self.find_tab(id) else {
            return;
        };
        let window = &mut self.windows[index];
        let is_active = window.active == pos;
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
            if returned_handle && is_cancelled {
                window.notice = "Filter cancelled".into();
            }
            window.stop_progress_timer_if_idle();
            window.layout();
            return;
        }
        if let Mode::View { cancelled, .. } = &mut tab.mode {
            cancelled.store(false, Ordering::Relaxed);
        }
        let hwnd = window.hwnd;
        let doc_revision = tab.edit_seq;
        let format = tab.format;
        let Mode::View {
            total: file_total, ..
        } = &tab.mode
        else {
            return;
        };
        let file_len = *file_total;
        let query_preview = search::compact_preview(&query, 60);
        let mut refresh_active = false;
        let mut search_err = None;
        match result {
            Ok(filtered) => {
                if filtered.lines.is_empty() {
                    tab.search.results = None;
                    refresh_active = is_active;
                    let unencodable = (!options.regex
                        && document::count_unrepresentable_chars(&query, format.encoding()) > 0)
                        .then(|| {
                            format!("No matches — query cannot be encoded in {}", format.label())
                        });
                    window.notice = unencodable.unwrap_or_else(|| {
                        if invert {
                            format!("All lines matched \"{query_preview}\"")
                        } else {
                            format!("No lines matching \"{query_preview}\"")
                        }
                    });
                } else {
                    let mut rows = Vec::with_capacity(filtered.lines.len());
                    let mut hits = Vec::with_capacity(filtered.lines.len());
                    for line in filtered.lines {
                        let pct = if file_len > 0 {
                            (line.offset as f64 / file_len as f64) * 100.0
                        } else {
                            0.0
                        };
                        rows.push(format!(
                            "{:>5.1}%  @{}  |  {}",
                            pct,
                            byte_size(line.offset),
                            line.snippet
                        ));
                        hits.push(SearchHit {
                            tab_id: id,
                            doc_revision,
                            target: MatchTarget::Large {
                                offset: line.offset,
                                byte_len: line.byte_len,
                            },
                        });
                    }
                    let header = search::format_filter_header(
                        &query,
                        options,
                        invert,
                        false,
                        filtered.total_matching,
                        hits.len(),
                        filtered.total_lines,
                        filtered.truncated,
                    );
                    window.notice = format!(
                        "Filtered {} of {} line{}",
                        filtered.total_matching,
                        filtered.total_lines,
                        if filtered.total_lines == 1 { "" } else { "s" }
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
                    refresh_active = is_active;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                window.notice = "Filter cancelled".into();
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                tab.search.results = None;
                refresh_active = is_active;
                window.notice = error.to_string();
            }
            Err(error) => search_err = Some(error.to_string()),
        }
        if refresh_active {
            window.cross_tab_results = None;
            window.refresh_results_controls();
        }
        window.stop_progress_timer_if_idle();
        window.layout();
        if let Some(msg) = search_err {
            self.push_alert(hwnd, msg);
        }
    }

    pub(super) fn jump_to_result(&mut self, win_idx: usize) {
        let sel = message(
            self.windows[win_idx].controls.results_list,
            LB_GETCURSEL,
            0,
            0,
        );
        if sel < 0 {
            return;
        }
        let Some((tab_id, doc_revision, target, query, options)) =
            self.windows[win_idx].active_results().and_then(|res| {
                res.hits.get(sel as usize).map(|hit| {
                    (
                        hit.tab_id,
                        hit.doc_revision,
                        hit.target.clone(),
                        res.query.clone(),
                        res.options,
                    )
                })
            })
        else {
            return;
        };
        if let MatchTarget::File {
            path,
            utf16_start,
            utf16_end,
        } = target
        {
            let canon = std::fs::canonicalize(&path).ok();
            if let Some((target_win_idx, target_tab_pos)) =
                self.find_open_path(&path, canon.as_deref())
            {
                if self.windows[target_win_idx].active != target_tab_pos {
                    self.windows[target_win_idx].activate(target_tab_pos);
                }
                if target_win_idx != win_idx {
                    unsafe { SetForegroundWindow(self.windows[target_win_idx].hwnd) };
                }
                if !self.windows[target_win_idx].tabs[target_tab_pos].is_read_only() {
                    let edit = self.windows[target_win_idx].active_edit();
                    let max = editor::length(edit);
                    editor::select(
                        edit,
                        utf16_start.clamp(0, max),
                        utf16_end.clamp(0, max),
                        true,
                    );
                    unsafe { SetFocus(edit) };
                }
                refresh(self.windows[target_win_idx].hwnd);
                return;
            }
            let window_id = self.windows[win_idx].id;
            let request_id = self.id();
            let req_cancelled = Arc::new(AtomicBool::new(false));
            self.windows[win_idx].active_requests.insert(
                request_id,
                ActiveRequest {
                    kind: RequestKind::Open {
                        batch_id: request_id,
                    },
                    cancelled: Arc::clone(&req_cancelled),
                },
            );
            let open_path = path.clone();
            let late_path = path.clone();
            let worker = self.worker();
            let loaded = worker.run(
                move || {
                    let cancelled = || req_cancelled.load(Ordering::Relaxed);
                    document::open_with_encoding(&open_path, None, cancelled, |_, _| {}).and_then(
                        |opened| {
                            let canonical = std::fs::canonicalize(&open_path).ok();
                            match opened {
                                Opened::Text {
                                    text,
                                    format,
                                    stamp,
                                } => Ok(Loaded::Text {
                                    text,
                                    format,
                                    stamp,
                                    canonical,
                                }),
                                Opened::Large(mut file) => {
                                    let page = file.page(0)?;
                                    Ok(Loaded::View {
                                        file,
                                        page,
                                        canonical,
                                    })
                                }
                            }
                        },
                    )
                },
                move |data| Job::Opened {
                    window: window_id,
                    request_id,
                    path: late_path,
                    data,
                    replace: None,
                },
            );
            let Some(data) = loaded else {
                self.windows[win_idx].sync_pending_ui();
                self.windows[win_idx].set_notice("Opening file…");
                return;
            };
            self.windows[win_idx].active_requests.remove(&request_id);
            self.windows[win_idx].sync_pending_ui();
            match data {
                Ok(loaded) => {
                    if self.new_tab(win_idx, Some((path, loaded))) {
                        let tab_pos = self.windows[win_idx].active;
                        if !self.windows[win_idx].tabs[tab_pos].is_read_only() {
                            let edit = self.windows[win_idx].active_edit();
                            let max = editor::length(edit);
                            editor::select(
                                edit,
                                utf16_start.clamp(0, max),
                                utf16_end.clamp(0, max),
                                true,
                            );
                            unsafe { SetFocus(edit) };
                        }
                        refresh(self.windows[win_idx].hwnd);
                    }
                }
                Err(err) => {
                    let hwnd = self.windows[win_idx].hwnd;
                    self.push_alert(hwnd, format!("Couldn't open {}.\n\n{err}", path.display()));
                }
            }
            return;
        }
        let Some((target_win_idx, target_tab_pos)) = self.find_tab(tab_id) else {
            let win = &mut self.windows[win_idx];
            if let Some(res) = win.cross_tab_results.as_mut() {
                if res.mark_stale() {
                    unsafe {
                        SetWindowTextW(win.controls.results_header, wide(&res.header).as_ptr());
                    }
                }
            }
            win.set_notice("That tab was closed — click Refresh to re-run Find all");
            return;
        };
        if self.windows[target_win_idx].tabs[target_tab_pos].edit_seq != doc_revision {
            self.mark_search_results_stale(tab_id);
            self.windows[win_idx].notice =
                "Search results are outdated after document edits — click Refresh to re-run".into();
            refresh(self.windows[win_idx].hwnd);
            return;
        }
        if self.windows[target_win_idx].active != target_tab_pos {
            self.windows[target_win_idx].activate(target_tab_pos);
        }
        if target_win_idx != win_idx {
            unsafe { SetForegroundWindow(self.windows[target_win_idx].hwnd) };
        }
        let hwnd = self.windows[target_win_idx].hwnd;
        match target {
            MatchTarget::Edit { start, end } => {
                let edit = self.windows[target_win_idx].active_edit();
                let max = editor::length(edit);
                editor::select(edit, start.min(max), end.min(max), true);
                unsafe { SetFocus(edit) };
            }
            MatchTarget::Large { offset, byte_len } => {
                let found = PageMatch {
                    offset,
                    matched_bytes: Some(byte_len),
                    query,
                    options,
                };
                self.open_match(target_win_idx, target_tab_pos, found);
            }
            MatchTarget::File { .. } => {}
        }
        refresh(hwnd);
    }

    /// Opens the page around a match, with about 1 KiB before it so that it isn't on the first line.
    pub(super) fn open_match(&mut self, win_idx: usize, tab_idx: usize, found: PageMatch) {
        let from = found.offset.saturating_sub(1024);
        self.open_page(win_idx, tab_idx, from, PageThen::Match(found));
    }

    pub(super) fn find_all_tabs(&mut self, win_idx: usize) {
        let query = self.windows[win_idx].query_text();
        if query.is_empty() {
            self.windows[win_idx].show_panel(Panel::Find);
            return;
        }
        self.find_history.push(&query);
        let window = &mut self.windows[win_idx];
        let options = window.search_options();
        let Some(compiled) = window.compile_panel_query(&query, options) else {
            window.set_cross_tab_results(None);
            return;
        };
        let mut hits = Vec::new();
        let mut rows = Vec::new();
        let mut total = 0usize;
        let mut tabs_with_hits = 0usize;
        let mut skipped_large = 0usize;
        let mut unavailable = 0usize;
        let mut loading = 0usize;

        // Stream untried unloaded tabs from disk without allocating RichEdit HWNDs or calling
        // `ensure_loaded_by` on tabs that have zero matches.
        let until = soon();
        let untried: Vec<usize> = (0..window.tabs.len())
            .filter(|&pos| {
                window.tabs[pos]
                    .unloaded()
                    .is_some_and(|held| held.error.is_none() && !held.loading)
            })
            .collect();
        let mut pending_reads: HashMap<usize, Pending<io::Result<Restored>>> = untried
            .into_iter()
            .filter_map(|pos| Some((pos, window.start_unloaded_read(pos)?)))
            .collect();

        for pos in 0..window.tabs.len() {
            if let Some(pending) = pending_reads.remove(&pos) {
                let Some(read) = pending.wait(until) else {
                    loading += 1;
                    continue;
                };
                let restored = match read {
                    Ok(restored) => restored,
                    Err(error) => {
                        if let Some(unloaded) = window.tabs[pos].unloaded_mut() {
                            unloaded.loading = false;
                            unloaded.error = Some(error.to_string());
                        }
                        unavailable += 1;
                        continue;
                    }
                };
                let Some(text) = restored_text(&restored) else {
                    if let Some(unloaded) = window.tabs[pos].unloaded_mut() {
                        unloaded.loading = false;
                    }
                    skipped_large += 1;
                    continue;
                };
                let remaining = MAX_SEARCH_ALL_HITS.saturating_sub(hits.len());
                let bounded = compiled.find_all_bounded(text, remaining);
                if bounded.total == 0 {
                    // Drop the streamed buffer and leave the tab unloaded (no HWND allocated).
                    if let Some(unloaded) = window.tabs[pos].unloaded_mut() {
                        unloaded.loading = false;
                    }
                    continue;
                }
                let tab_id = window.tabs[pos].id;
                let tab_label = window.tabs[pos].label.clone();
                let hits_before = hits.len();
                let rows_before = rows.len();
                if !bounded.matches.is_empty() {
                    append_edit_search_rows(
                        tab_id,
                        0,
                        Some(&tab_label),
                        text,
                        &bounded.matches,
                        120,
                        &mut hits,
                        &mut rows,
                    );
                    // Hydrate only tabs with returned clickable hits, avoiding a second disk read.
                    if window.finish_load(pos, Ok(restored)) {
                        let rev = window.tabs[pos].edit_seq;
                        for hit in &mut hits[hits_before..] {
                            hit.doc_revision = rev;
                        }
                    } else {
                        hits.truncate(hits_before);
                        rows.truncate(rows_before);
                        unavailable += 1;
                        continue;
                    }
                } else if let Some(unloaded) = window.tabs[pos].unloaded_mut() {
                    unloaded.loading = false;
                }
                tabs_with_hits += 1;
                total += bounded.total;
                continue;
            }
            if let Some(held) = window.tabs[pos].unloaded() {
                if let Some(text) = held.hibernated_text.as_deref() {
                    let remaining = MAX_SEARCH_ALL_HITS.saturating_sub(hits.len());
                    let bounded = compiled.find_all_bounded(text, remaining);
                    if bounded.total == 0 {
                        continue;
                    }
                    let tab_id = window.tabs[pos].id;
                    let tab_label = window.tabs[pos].label.clone();
                    let hits_before = hits.len();
                    let rows_before = rows.len();
                    let has_rows = !bounded.matches.is_empty();
                    if has_rows {
                        let text_owned = text.to_owned();
                        append_edit_search_rows(
                            tab_id,
                            0,
                            Some(&tab_label),
                            &text_owned,
                            &bounded.matches,
                            120,
                            &mut hits,
                            &mut rows,
                        );
                        if !window.ensure_editor(pos) {
                            hits.truncate(hits_before);
                            rows.truncate(rows_before);
                            unavailable += 1;
                            continue;
                        }
                        let path = window.tabs[pos].path.clone();
                        let restored = if let Some(path) = path {
                            let worker_text = text_owned.clone();
                            let pending = window.worker.start(
                                move || {
                                    Ok(Restored::Draft {
                                        text: worker_text,
                                        file: Some(DraftFile::read(&path)),
                                    })
                                },
                                move |read| Job::TabRead { tab: tab_id, read },
                            );
                            let Some(read) = pending.wait(until) else {
                                if let Some(unloaded) = window.tabs[pos].unloaded_mut() {
                                    unloaded.loading = true;
                                }
                                loading += 1;
                                hits.truncate(hits_before);
                                rows.truncate(rows_before);
                                continue;
                            };
                            read
                        } else {
                            Ok(Restored::Draft {
                                text: text_owned,
                                file: None,
                            })
                        };
                        if window.finish_load(pos, restored) {
                            let rev = window.tabs[pos].edit_seq;
                            for hit in &mut hits[hits_before..] {
                                hit.doc_revision = rev;
                            }
                        } else {
                            hits.truncate(hits_before);
                            rows.truncate(rows_before);
                            unavailable += 1;
                            continue;
                        }
                    }
                    tabs_with_hits += 1;
                    total += bounded.total;
                    continue;
                }
                if held.loading {
                    loading += 1;
                } else {
                    unavailable += 1;
                }
                continue;
            }
            let tab = &window.tabs[pos];
            if tab.is_read_only() {
                skipped_large += 1;
                continue;
            }
            let remaining = MAX_SEARCH_ALL_HITS.saturating_sub(hits.len());
            let text = editor::text(tab.edit);
            let bounded = compiled.find_all_bounded(&text, remaining);
            if bounded.total == 0 {
                continue;
            }
            tabs_with_hits += 1;
            total += bounded.total;
            if !bounded.matches.is_empty() {
                append_edit_search_rows(
                    tab.id,
                    tab.edit_seq,
                    Some(&tab.label),
                    &text,
                    &bounded.matches,
                    120,
                    &mut hits,
                    &mut rows,
                );
            }
        }

        let mut unavailable = match unavailable {
            0 => String::new(),
            1 => " · 1 unavailable tab skipped".into(),
            n => format!(" · {n} unavailable tabs skipped"),
        };
        if loading > 0 {
            let word = if loading == 1 { "tab" } else { "tabs" };
            unavailable.push_str(&format!(
                " · {loading} {word} still being opened, search again soon"
            ));
        }
        let query_preview = search::compact_preview(&query, 50);
        if total == 0 {
            window.set_cross_tab_results(None);
            window.notice = if skipped_large > 0 {
                format!("No matches across open editable tabs ({skipped_large} large tab skipped)")
            } else {
                format!("No matches for \"{query_preview}\" across open tabs")
            };
            window.notice.push_str(&unavailable);
            refresh(window.hwnd);
            return;
        }
        let header = search::format_results_header(
            search::ResultsScope::AllTabs,
            &query,
            options,
            total,
            hits.len(),
            tabs_with_hits,
            total > hits.len(),
            false,
        );
        window.notice = format!(
            "Found {total} match{} across {tabs_with_hits} tab{}{unavailable}",
            if total == 1 { "" } else { "es" },
            if tabs_with_hits == 1 { "" } else { "s" },
        );
        window.set_cross_tab_results(Some(SearchResults {
            query,
            options,
            cross_tab: true,
            folder: None,
            stale: false,
            hits,
            header,
            rows,
        }));
    }
}

#[allow(clippy::too_many_arguments)]
fn append_edit_search_rows(
    tab_id: u64,
    doc_revision: u64,
    tab_prefix: Option<&str>,
    text: &str,
    matches: &[TextMatch],
    max_snippet_chars: usize,
    hits: &mut Vec<SearchHit>,
    rows: &mut Vec<String>,
) {
    if matches.is_empty() {
        return;
    }
    let infos = search::extract_match_line_infos(text, matches, max_snippet_chars);
    let u16_ranges = search::matches_to_utf16(text, matches);
    for (info, &(start_u16, end_u16)) in infos.iter().zip(u16_ranges.iter()) {
        let row = match tab_prefix {
            Some(label) => format!("[{label}]  Ln {:>4} |  {}", info.line, info.snippet),
            None => format!("Ln {:>4} |  {}", info.line, info.snippet),
        };
        rows.push(row);
        hits.push(SearchHit {
            tab_id,
            doc_revision,
            target: MatchTarget::Edit {
                start: start_u16,
                end: end_u16,
            },
        });
    }
}

/// Selects a match on the page that was opened for it. `mapped` is where it is in the page's text.
/// Returns what to tell the user, if anything is unusual.
pub(super) fn select_match(
    tab: &mut Tab,
    mapped: Option<(i32, i32)>,
    found: &PageMatch,
    syntax_highlight: bool,
    dark: bool,
    focus: bool,
) -> Option<String> {
    let (offset, matched_bytes) = (found.offset, found.matched_bytes);
    let compiled = CompiledQuery::compile(&found.query, found.options).ok();
    let (raw_u16_range, is_pretty, raw_start_byte) = {
        let Mode::View {
            raw_text, pretty, ..
        } = &tab.mode
        else {
            return None;
        };
        let Some((u16_start, mut u16_end)) = mapped else {
            return Some(format!(
                "Match at raw offset {offset} is outside the loaded page"
            ));
        };
        let raw_owned;
        let raw = match raw_text.as_deref() {
            Some(s) => s,
            None => {
                raw_owned = editor::text(tab.edit);
                raw_owned.as_str()
            }
        };
        let raw_byte_start = search::utf16_to_byte(raw, u16_start);
        if matched_bytes.is_none() {
            if let Some(ref c) = compiled {
                if let Some((m, _, _)) = c.find_from(raw, raw_byte_start) {
                    if m.byte_start == raw_byte_start {
                        u16_end = search::byte_to_utf16(raw, m.byte_end);
                    }
                }
            }
        }
        ((u16_start, u16_end), *pretty, raw_byte_start)
    };

    let select_and_focus = |edit: HWND, start: i32, end: i32| {
        editor::select(edit, start, end, true);
        if focus {
            unsafe { SetFocus(edit) };
        }
    };

    if !is_pretty {
        select_and_focus(tab.edit, raw_u16_range.0, raw_u16_range.1);
        return None;
    }

    // In Pretty mode, try mapping the exact occurrence index if Pretty did not split/alter matches.
    let pretty_sel = compiled.as_ref().and_then(|c| {
        let Mode::View { raw_text, .. } = &tab.mode else {
            return None;
        };
        let raw_hits = c.find_all(raw_text.as_deref()?);
        let nth = raw_hits
            .iter()
            .position(|m| m.byte_start == raw_start_byte)?;
        let displayed = editor::text(tab.edit);
        let disp_hits = c.find_all(&displayed);
        if disp_hits.len() != raw_hits.len() {
            return None;
        }
        let chosen = disp_hits.get(nth)?;
        Some((
            search::byte_to_utf16(&displayed, chosen.byte_start),
            search::byte_to_utf16(&displayed, chosen.byte_end),
        ))
    });

    if let Some((s, e)) = pretty_sel {
        select_and_focus(tab.edit, s, e);
        return None;
    }

    // Pretty mode prevented exact raw-offset mapping: fall back cleanly to raw view.
    if let Mode::View {
        raw_text, pretty, ..
    } = &mut tab.mode
    {
        *pretty = false;
        if let Some(raw) = raw_text.take() {
            editor::load(tab.edit, &raw, true);
        }
    }
    highlight_tab_now(tab, syntax_highlight, dark);
    select_and_focus(tab.edit, raw_u16_range.0, raw_u16_range.1);
    Some(format!(
        "Match at byte {offset} (switched from Pretty to Raw view for exact highlight)"
    ))
}
