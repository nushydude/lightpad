//! Find-all / cross-tab search results, results drawer UI, stale tracking and jumping to matches.

use super::*;
use crate::window::search_ui::{PagedSearchHandle, clamped_selection_bytes};

#[derive(Clone, Copy)]
pub(super) enum MatchTarget {
    Edit { start: i32, end: i32 },
    Large { offset: u64, byte_len: usize },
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
    pub(super) stale: bool,
    pub(super) hits: Vec<SearchHit>,
    pub(super) header: String,
    pub(super) rows: Vec<String>,
}

impl SearchResults {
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
        self.cross_tab_results = None;
        if let Some(tab) = self.selected_mut() {
            tab.search.results = results;
        }
        self.refresh_results_controls();
        self.layout();
    }

    pub(super) fn set_cross_tab_results(&mut self, results: Option<SearchResults>) {
        self.cross_tab_results = results;
        self.refresh_results_controls();
        self.layout();
    }

    pub(super) fn clear_active_results(&mut self) {
        if self.cross_tab_results.is_some() {
            self.cross_tab_results = None;
        } else if let Some(tab) = self.selected_mut() {
            tab.search.results = None;
        }
        self.refresh_results_controls();
        self.layout();
    }
}

impl App {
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
            window.notice = format!("No matches for \"{query_preview}\"");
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

        let truncated = total > hits.len();
        let mode_tag = if options.regex { " (regex)" } else { "" };
        let header = if truncated {
            format!(
                "Find all{mode_tag}: \"{query_preview}\" — {total} matches (showing first {}) · click a result to jump",
                hits.len()
            )
        } else {
            format!(
                "Find all{mode_tag}: \"{query_preview}\" — {total} match{} · click a result to jump",
                if total == 1 { "" } else { "es" }
            )
        };
        window.notice = format!("Found {total} match{}", if total == 1 { "" } else { "es" });
        window.set_tab_results(Some(SearchResults {
            query,
            options,
            cross_tab: false,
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
        let Some((query, options, cross_tab)) = self.windows[win_idx]
            .active_results()
            .map(|r| (r.query.clone(), r.options, r.cross_tab))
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
        if cross_tab {
            self.find_all_tabs(win_idx);
        } else {
            self.find_all(win_idx);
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
                        hit.target,
                        res.query.clone(),
                        res.options,
                    )
                })
            })
        else {
            return;
        };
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
        let mode_tag = if options.regex { " (regex)" } else { "" };
        let header = if total > hits.len() {
            format!(
                "Find in all tabs{mode_tag}: \"{query_preview}\" — {total} matches (showing first {}) in {tabs_with_hits} tab{} · click to jump",
                hits.len(),
                if tabs_with_hits == 1 { "" } else { "s" },
            )
        } else {
            format!(
                "Find in all tabs{mode_tag}: \"{query_preview}\" — {total} match{} in {tabs_with_hits} tab{} · click to jump",
                if total == 1 { "" } else { "es" },
                if tabs_with_hits == 1 { "" } else { "s" },
            )
        };
        window.notice = format!(
            "Found {total} match{} across {tabs_with_hits} tab{}{unavailable}",
            if total == 1 { "" } else { "es" },
            if tabs_with_hits == 1 { "" } else { "s" },
        );
        window.set_cross_tab_results(Some(SearchResults {
            query,
            options,
            cross_tab: true,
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
