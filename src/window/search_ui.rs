//! The find, replace and go-to panel, live search, find next/prev and replace.

use super::*;

pub(super) fn clamped_selection_bytes(
    text: &str,
    max_u16: i32,
    (sel_s, sel_e): (i32, i32),
) -> (usize, usize, i32) {
    let clamped_s = sel_s.clamp(0, max_u16);
    let clamped_e = sel_e.clamp(clamped_s, max_u16);
    let bs = search::utf16_to_byte(text, clamped_s);
    let be = bs + search::utf16_to_byte(&text[bs..], clamped_e - clamped_s);
    (bs, be, clamped_s)
}

fn would_exceed_edit_limit(doc_u16: usize, old_u16: usize, new_u16: usize, limit: usize) -> bool {
    doc_u16.saturating_sub(old_u16).saturating_add(new_u16) > limit
}

const MAX_FIND_TICK_SCAN_BYTES: usize = 1_048_576;
const MAX_FIND_TICKS: usize = 200;

/// Computes bounded normalized vertical tick positions (`0.0..=1.0`) for Find matches in `text`.
/// Scans at most `MAX_FIND_TICK_SCAN_BYTES` so huge documents stay responsive.
pub(super) fn compute_find_tick_positions(
    text: &str,
    compiled: &CompiledQuery,
    range_bytes: Option<(usize, usize)>,
    max_ticks: usize,
) -> Vec<f32> {
    if text.is_empty() || max_ticks == 0 {
        return Vec::new();
    }
    let mut scan_end = text.len().min(MAX_FIND_TICK_SCAN_BYTES);
    while scan_end < text.len() && !text.is_char_boundary(scan_end) {
        scan_end -= 1;
    }
    let (rs, re) = match range_bytes {
        Some((s, e)) => {
            let s = s.min(scan_end);
            let e = e.max(s).min(scan_end);
            (s, e)
        }
        None => (0, scan_end),
    };
    if rs >= re {
        return Vec::new();
    }
    let denom = text.len().max(1) as f32;
    let mut positions = Vec::with_capacity(max_ticks.min(64));
    compiled.for_each_match_in_range(text, rs, re, |m| {
        positions.push((m.byte_start as f32 / denom).clamp(0.0, 1.0));
        positions.len() < max_ticks
    });
    positions
}

#[derive(Clone)]
struct CachedQuery {
    query: String,
    options: SearchOptions,
    compiled: Arc<CompiledQuery>,
}

#[derive(Clone, Default)]
pub(super) struct TabSearchState {
    panel: Panel,
    pub(super) query: String,
    pub(super) replacement: String,
    pub(super) match_case: bool,
    pub(super) whole_word: bool,
    pub(super) in_selection: Option<(i32, i32)>,
    pub(super) use_regex: bool,
    pub(super) multiline: bool,
    pub(super) anchor: Option<i32>,
    pub(super) results: Option<SearchResults>,
    cached_query: Option<CachedQuery>,
}

impl TabSearchState {
    pub(super) fn compile_cached(
        &mut self,
        query: &str,
        options: SearchOptions,
    ) -> Result<Arc<CompiledQuery>, String> {
        if let Some(hit) = &self.cached_query {
            if hit.query == query && hit.options == options {
                return Ok(Arc::clone(&hit.compiled));
            }
        }
        let compiled = Arc::new(CompiledQuery::compile(query, options)?);
        self.cached_query = Some(CachedQuery {
            query: query.to_owned(),
            options,
            compiled: Arc::clone(&compiled),
        });
        Ok(compiled)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Panel {
    #[default]
    Hidden,
    Find,
    Replace,
    GoTo,
}

pub(super) struct Controls {
    pub(super) query_label: HWND,
    pub(super) replacement_label: HWND,
    pub(super) query: HWND,
    pub(super) replacement: HWND,
    pub(super) clear_query: HWND,
    pub(super) match_case: HWND,
    pub(super) whole_word: HWND,
    pub(super) regex: HWND,
    pub(super) multiline: HWND,
    pub(super) panel_hint: HWND,
    pub(super) find: HWND,
    pub(super) find_all: HWND,
    pub(super) replace: HWND,
    pub(super) all: HWND,
    pub(super) hide: HWND,
    pub(super) results_header: HWND,
    pub(super) results_refresh: HWND,
    pub(super) results_close: HWND,
    pub(super) results_list: HWND,
}

impl Controls {
    pub(super) fn new(parent: HWND, instance: HINSTANCE) -> Self {
        let create = |class, label, style, id, extended| unsafe {
            CreateWindowExW(
                extended,
                class,
                label,
                WS_CHILD | style,
                0,
                0,
                0,
                0,
                parent,
                id as usize as _,
                instance,
                null(),
            )
        };
        let edit = |id| {
            let handle = create(
                w!("EDIT"),
                w!(""),
                WS_TABSTOP
                    | WS_VSCROLL
                    | ES_MULTILINE as u32
                    | ES_AUTOHSCROLL as u32
                    | ES_AUTOVSCROLL as u32
                    | ES_WANTRETURN as u32,
                id,
                WS_EX_CLIENTEDGE,
            );
            message(handle, EM_SETLIMITTEXT, 65_536, 0);
            handle
        };
        let button = |label, id| {
            create(
                w!("BUTTON"),
                label,
                WS_TABSTOP | BS_PUSHBUTTON as u32,
                id,
                0,
            )
        };
        let checkbox = |label, id| {
            create(
                w!("BUTTON"),
                label,
                WS_TABSTOP | BS_AUTOCHECKBOX as u32,
                id,
                0,
            )
        };
        let listbox = create(
            w!("LISTBOX"),
            w!(""),
            WS_TABSTOP | WS_VSCROLL | WS_HSCROLL | LBS_NOTIFY as u32 | LBS_NOINTEGRALHEIGHT as u32,
            RESULTS_LIST,
            WS_EX_CLIENTEDGE,
        );
        Self {
            query_label: create(w!("STATIC"), w!("Find"), SS_CENTERIMAGE, 0, 0),
            replacement_label: create(w!("STATIC"), w!("Replace"), SS_CENTERIMAGE, 0, 0),
            query: edit(QUERY_EDIT),
            replacement: edit(REPLACE_EDIT),
            clear_query: button(w!("Clear"), CLEAR_FIND_BUTTON),
            match_case: checkbox(w!("Aa"), MATCH_CASE_BUTTON),
            whole_word: checkbox(w!("\\b"), WHOLE_WORD_BUTTON),
            regex: checkbox(w!(".*"), REGEX_BUTTON),
            multiline: checkbox(w!("Multi"), MULTILINE_BUTTON),
            panel_hint: create(w!("STATIC"), w!(""), SS_CENTERIMAGE, 0, 0),
            find: button(w!("Find next"), FIND_BUTTON),
            find_all: button(w!("Find all"), FIND_ALL_BUTTON),
            replace: button(w!("Replace"), REPLACE_BUTTON),
            all: button(w!("Replace all"), REPLACE_ALL_BUTTON),
            hide: button(w!("×"), HIDE_PANEL),
            results_header: create(w!("STATIC"), w!(""), SS_CENTERIMAGE, 0, 0),
            results_refresh: button(w!("Refresh"), REFRESH_RESULTS_BUTTON),
            results_close: button(w!("×"), HIDE_RESULTS_BUTTON),
            results_list: listbox,
        }
    }

    pub(super) fn ui_handles(&self) -> [HWND; 16] {
        [
            self.query_label,
            self.replacement_label,
            self.clear_query,
            self.match_case,
            self.whole_word,
            self.regex,
            self.multiline,
            self.panel_hint,
            self.find,
            self.find_all,
            self.replace,
            self.all,
            self.hide,
            self.results_header,
            self.results_refresh,
            self.results_close,
        ]
    }

    pub(super) fn mono_handles(&self) -> [HWND; 3] {
        [self.query, self.replacement, self.results_list]
    }

    fn panel_handles(&self) -> [HWND; 15] {
        [
            self.query_label,
            self.replacement_label,
            self.query,
            self.replacement,
            self.clear_query,
            self.match_case,
            self.whole_word,
            self.regex,
            self.multiline,
            self.panel_hint,
            self.find,
            self.find_all,
            self.replace,
            self.all,
            self.hide,
        ]
    }

    fn tab_order(&self, panel: Panel) -> Vec<HWND> {
        let mut order = match panel {
            Panel::Hidden => return Vec::new(),
            Panel::GoTo => return vec![self.query, self.find, self.hide],
            Panel::Find | Panel::Replace => vec![
                self.query,
                self.clear_query,
                self.match_case,
                self.whole_word,
                self.regex,
                self.multiline,
                self.find,
                self.find_all,
                self.hide,
            ],
        };
        if panel == Panel::Replace {
            order.extend([self.replacement, self.replace, self.all]);
        }
        order
    }

    pub(super) fn is_text_input(&self, hwnd: HWND) -> bool {
        hwnd == self.query || hwnd == self.replacement
    }

    pub(super) fn contains(&self, hwnd: HWND) -> bool {
        self.panel_handles().contains(&hwnd)
    }
}

impl Window {
    pub(super) fn panel(&self) -> Panel {
        self.selected().map_or(Panel::Hidden, |t| t.search.panel)
    }

    pub(super) fn match_case(&self) -> bool {
        self.selected().is_some_and(|t| t.search.match_case)
    }

    pub(super) fn whole_word(&self) -> bool {
        self.selected().is_some_and(|t| t.search.whole_word)
    }

    pub(super) fn use_regex(&self) -> bool {
        self.selected().is_some_and(|t| t.search.use_regex)
    }

    pub(super) fn multiline_search(&self) -> bool {
        self.selected().is_some_and(|t| t.search.multiline)
    }

    pub(super) fn search_options(&self) -> SearchOptions {
        SearchOptions {
            match_case: self.match_case(),
            regex: self.use_regex(),
            whole_word: self.whole_word(),
        }
    }

    pub(super) fn is_multiline_panel(&self) -> bool {
        self.multiline_search() && matches!(self.panel(), Panel::Find | Panel::Replace)
    }

    pub(super) fn query_text(&self) -> String {
        if self.panel() == Panel::GoTo {
            self.selected()
                .map_or_else(String::new, |t| t.search.query.clone())
        } else {
            search::normalize_newlines(&ui_text(self.controls.query))
        }
    }

    fn replacement_text(&self) -> String {
        search::normalize_newlines(&ui_text(self.controls.replacement))
    }

    pub(super) fn save_active_search_ui(&mut self) {
        let Some(loaded_id) = self.loaded_search_tab else {
            return;
        };
        let query_raw = search::normalize_newlines(&ui_text(self.controls.query));
        let replacement_raw = search::normalize_newlines(&ui_text(self.controls.replacement));
        if let Some(tab) = self.tab_mut(loaded_id) {
            if tab.search.panel != Panel::GoTo {
                tab.search.query = query_raw;
            }
            tab.search.replacement = replacement_raw;
        }
    }

    pub(super) fn sync_search_controls(
        &self,
        query: Option<&str>,
        replacement: Option<&str>,
        options: SearchOptions,
        multiline: Option<bool>,
    ) {
        unsafe {
            if let Some(query) = query {
                if query.is_empty() {
                    SetWindowTextW(self.controls.query, w!(""));
                } else {
                    SetWindowTextW(self.controls.query, wide(search::to_crlf(query)).as_ptr());
                }
            }
            if let Some(replacement) = replacement {
                SetWindowTextW(
                    self.controls.replacement,
                    wide(search::to_crlf(replacement)).as_ptr(),
                );
            }
        }
        message(
            self.controls.match_case,
            BM_SETCHECK,
            usize::from(options.match_case),
            0,
        );
        message(
            self.controls.whole_word,
            BM_SETCHECK,
            usize::from(options.whole_word),
            0,
        );
        message(
            self.controls.regex,
            BM_SETCHECK,
            usize::from(options.regex),
            0,
        );
        if let Some(multiline) = multiline {
            message(
                self.controls.multiline,
                BM_SETCHECK,
                usize::from(multiline),
                0,
            );
        }
    }

    pub(super) fn load_active_search_ui(&mut self) {
        self.syncing_search_ui = true;
        self.loaded_search_tab = self.selected().map(|t| t.id);
        let panel = self.panel();
        if let Some(tab) = self.selected() {
            let query = if panel == Panel::GoTo {
                ""
            } else {
                tab.search.query.as_str()
            };
            let options = SearchOptions {
                match_case: tab.search.match_case,
                whole_word: tab.search.whole_word,
                regex: tab.search.use_regex,
            };
            self.sync_search_controls(
                Some(query),
                Some(tab.search.replacement.as_str()),
                options,
                Some(tab.search.multiline),
            );
        } else {
            self.sync_search_controls(Some(""), Some(""), SearchOptions::default(), Some(false));
        }
        self.apply_panel_labels(panel);
        if self.cross_tab_results.is_none() {
            self.refresh_results_controls();
        }
        self.syncing_search_ui = false;
        let show_find = matches!(panel, Panel::Find | Panel::Replace);
        let edit = self.active_edit();
        if !edit.is_null() {
            if show_find {
                let query = self.query_text();
                let options = self.search_options();
                let in_sel = self
                    .selected()
                    .filter(|t| !t.is_read_only())
                    .and_then(|t| t.search.in_selection);
                if query.is_empty() {
                    self.clear_find_overlays();
                } else if let Some(compiled) = self
                    .selected_mut()
                    .and_then(|t| t.search.compile_cached(&query, options).ok())
                {
                    let doc = editor::text(edit);
                    self.sync_find_overlays(edit, Some(compiled), Some(&doc), in_sel);
                } else {
                    self.clear_find_overlays();
                }
            } else {
                self.clear_find_overlays();
            }
        }
    }

    pub(super) fn compile_panel_query(
        &mut self,
        query: &str,
        options: SearchOptions,
    ) -> Option<Arc<CompiledQuery>> {
        let result = match self.selected_mut() {
            Some(tab) => tab.search.compile_cached(query, options),
            None => CompiledQuery::compile(query, options).map(Arc::new),
        };
        match result {
            Ok(compiled) => Some(compiled),
            Err(err) => {
                self.set_notice(err);
                None
            }
        }
    }

    pub(super) fn begin_paged_search(
        &mut self,
        request_id: u64,
        kind: RequestKind,
        initial_offset: u64,
    ) -> Option<PagedSearchHandle> {
        let tab = self.selected_mut()?;
        let Mode::View {
            file,
            search_done,
            search_hits,
            cancelled,
            ..
        } = &mut tab.mode
        else {
            return None;
        };
        let source = file.take()?;
        cancelled.store(false, Ordering::Relaxed);
        search_done.store(initial_offset, Ordering::Relaxed);
        search_hits.store(0, Ordering::Relaxed);
        let cancelled = Arc::clone(cancelled);
        let progress = Arc::clone(search_done);
        let hits = Arc::clone(search_hits);
        self.active_requests.insert(
            request_id,
            ActiveRequest {
                kind,
                cancelled: Arc::clone(&cancelled),
            },
        );
        self.notice.clear();
        self.start_progress_timer();
        self.layout();
        Some(PagedSearchHandle {
            file: source,
            cancelled,
            progress,
            hits,
        })
    }

    pub(super) fn update_panel_hint(&self) {
        let hint = if self.use_regex() {
            "Ctrl+Enter: new line · Replace supports $1, \\n, \\t"
        } else {
            "Ctrl+Enter: new line · Enter: Find next"
        };
        unsafe { SetWindowTextW(self.controls.panel_hint, wide(hint).as_ptr()) };
    }

    pub(super) fn panel_height(&self) -> i32 {
        let panel_kind = self.panel();
        if panel_kind == Panel::Hidden {
            return 0;
        }
        let show_find_opts = matches!(panel_kind, Panel::Find | Panel::Replace);
        let replace = panel_kind == Panel::Replace;
        let multiline = self.is_multiline_panel();
        self.chrome
            .find_panel_layout(
                client(self.hwnd).right,
                0,
                show_find_opts,
                replace,
                multiline,
            )
            .height
    }

    pub(super) fn schedule_live_search(&self) {
        if matches!(self.panel(), Panel::Find | Panel::Replace) {
            unsafe { SetTimer(self.hwnd, SEARCH_TIMER, SEARCH_DEBOUNCE_MS, None) };
        }
    }

    pub(super) fn cancel_live_search(&self) {
        unsafe { KillTimer(self.hwnd, SEARCH_TIMER) };
    }

    pub(super) fn results_height(&self) -> i32 {
        self.editor_vertical_bounds().2
    }

    pub(super) fn clear_find_overlays(&self) {
        for tab in &self.tabs {
            if !tab.edit.is_null() {
                editor::set_find_query(tab.edit, None);
            }
        }
        if !self.split_clone.is_null() {
            editor::set_find_query(self.split_clone, None);
        }
        let rail_changed = self.chrome.set_find_ticks(self.hwnd, Vec::new());
        if !rail_changed {
            let c = client(self.hwnd);
            let (top, h, _) = self.editor_vertical_bounds();
            self.chrome.invalidate_edge_rail(self.hwnd, c.right, top, h);
        }
    }

    pub(super) fn sync_find_overlays(
        &self,
        edit: HWND,
        compiled: Option<Arc<CompiledQuery>>,
        text: Option<&str>,
        in_selection: Option<(i32, i32)>,
    ) -> bool {
        let Some(compiled) = compiled else {
            editor::set_find_query(edit, None);
            let rail_changed = self.chrome.set_find_ticks(self.hwnd, Vec::new());
            if !rail_changed {
                let c = client(self.hwnd);
                let (top, h, _) = self.editor_vertical_bounds();
                self.chrome.invalidate_edge_rail(self.hwnd, c.right, top, h);
            }
            return rail_changed;
        };
        editor::set_find_query(edit, Some((Arc::clone(&compiled), in_selection)));
        let ticks = if let Some(doc) = text {
            let max_u16 = editor::length(edit);
            let range_bytes = in_selection.map(|sel| {
                let (bs, be, _) = clamped_selection_bytes(doc, max_u16, sel);
                (bs, be)
            });
            compute_find_tick_positions(doc, &compiled, range_bytes, MAX_FIND_TICKS)
        } else {
            Vec::new()
        };
        let rail_changed = self.chrome.set_find_ticks(self.hwnd, ticks);
        if !rail_changed {
            let c = client(self.hwnd);
            let (top, h, _) = self.editor_vertical_bounds();
            self.chrome.invalidate_edge_rail(self.hwnd, c.right, top, h);
        }
        rail_changed
    }

    pub(super) fn clear_search_inputs(&mut self) {
        let is_replace = self.panel() == Panel::Replace;
        self.syncing_search_ui = true;
        unsafe {
            SetWindowTextW(self.controls.query, w!(""));
            if is_replace {
                SetWindowTextW(self.controls.replacement, w!(""));
            }
            SetFocus(self.controls.query);
        }
        self.syncing_search_ui = false;
        self.cancel_live_search();
        let anchor = if let Some(tab) = self.selected_mut() {
            tab.search.query.clear();
            if is_replace {
                tab.search.replacement.clear();
            }
            tab.search.anchor
        } else {
            None
        };
        if let (Some(anchor), Some(tab)) = (anchor, self.selected()) {
            if !tab.is_read_only() {
                let edit = self.active_edit();
                let pos = anchor.clamp(0, editor::length(edit));
                editor::select(edit, pos, pos, false);
            }
        }
        self.clear_find_overlays();
        self.layout();
        self.notice.clear();
        if self.active_results().is_some() {
            self.clear_active_results();
        } else {
            refresh(self.hwnd);
        }
    }

    pub(super) fn sync_panel_for_mode(&mut self) {
        if let Some(tab) = self.selected_mut() {
            if tab.is_read_only() && tab.search.panel == Panel::Replace {
                tab.search.panel = Panel::Hidden;
            }
        }
        let panel = self.panel();
        if panel == Panel::GoTo || panel == Panel::Find {
            self.apply_panel_labels(panel);
        }
    }

    /// What Tab goes round: the open panel, then the results below the editor.
    pub(super) fn tab_order(&self) -> Vec<HWND> {
        let c = &self.controls;
        let mut order = c.tab_order(self.panel());
        if self.results_height() > 0 {
            order.extend([c.results_refresh, c.results_close, c.results_list]);
        }
        order
    }

    fn apply_panel_labels(&self, panel: Panel) {
        let large = self.selected().is_some_and(Tab::is_paged);
        let (label, button) = match panel {
            Panel::GoTo if large => (w!("Jump to"), w!("Go to")),
            Panel::GoTo => (w!("Line"), w!("Go to line")),
            _ => (w!("Find"), w!("Find next")),
        };
        unsafe {
            SetWindowTextW(self.controls.query_label, label);
            SetWindowTextW(self.controls.find, button);
        }
        self.update_panel_hint();
    }

    pub(super) fn show_panel(&mut self, panel: Panel) {
        self.save_active_search_ui();
        let mut prefilled_from_selection = false;
        let is_paged = self.selected().is_some_and(Tab::is_paged);
        if matches!(panel, Panel::Find | Panel::Replace) {
            let edit = self.active_edit();
            let sel_start = editor::selection(edit).start;
            let selected = editor::selected_text(edit);
            if let Some(tab) = self.selected_mut() {
                tab.search.anchor = Some(sel_start);
                if tab.search.in_selection.is_none()
                    && !selected.is_empty()
                    && selected.chars().count() <= 8_192
                {
                    let has_breaks = selected.contains('\n') || selected.contains('\r');
                    if has_breaks {
                        tab.search.multiline = true;
                        tab.search.query = search::normalize_newlines(&selected);
                        prefilled_from_selection = true;
                    } else if selected.chars().count() <= 512 {
                        tab.search.query = search::normalize_newlines(&selected);
                        prefilled_from_selection = true;
                    }
                }
                tab.search.panel = panel;
            }
        } else {
            self.cancel_live_search();
            if let Some(tab) = self.selected_mut() {
                tab.search.anchor = None;
                tab.search.panel = panel;
            }
        }
        self.load_active_search_ui();
        if !matches!(panel, Panel::Find | Panel::Replace) {
            self.clear_find_overlays();
        }
        self.notice.clear();
        if panel == Panel::GoTo && is_paged {
            self.notice = "Tip: enter a byte offset, % (e.g. 25%), or size (e.g. 100MB)".into();
        }
        self.layout();
        if matches!(panel, Panel::Find | Panel::Replace) && !self.query_text().is_empty() {
            self.schedule_live_search();
        }
        if panel == Panel::Hidden {
            self.focus_editor();
        } else if panel == Panel::Replace && prefilled_from_selection {
            unsafe { SetFocus(self.controls.replacement) };
            message(self.controls.replacement, EM_SETSEL, 0, -1);
        } else {
            unsafe { SetFocus(self.controls.query) };
            message(self.controls.query, EM_SETSEL, 0, -1);
        }
    }
}

pub(super) struct PagedSearchHandle {
    pub(super) file: LargeFile,
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) progress: Arc<AtomicU64>,
    pub(super) hits: Arc<AtomicU64>,
}

const MAX_SEARCH_HISTORY_ENTRY_BYTES: usize = 4 * 1024;

#[derive(Default)]
pub(super) struct InputHistory {
    pub(super) entries: Vec<String>,
    cursor: Option<usize>,
    draft: String,
}

impl InputHistory {
    pub(super) fn push(&mut self, value: &str) {
        if value.is_empty() {
            return;
        }
        self.cursor = None;
        self.draft.clear();
        if value.len() > MAX_SEARCH_HISTORY_ENTRY_BYTES {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|e| e == value) {
            self.entries.remove(pos);
        }
        self.entries.insert(0, value.to_owned());
        self.entries.truncate(MAX_SEARCH_HISTORY);
    }

    pub(super) fn reset_cursor(&mut self) {
        self.cursor = None;
        self.draft.clear();
    }

    pub(super) fn step(&mut self, current: &str, up: bool) -> Option<String> {
        if self.entries.is_empty() {
            return None;
        }
        if up {
            match self.cursor {
                None => {
                    self.draft = current.to_owned();
                    self.cursor = Some(0);
                    Some(self.entries[0].clone())
                }
                Some(idx) if idx + 1 < self.entries.len() => {
                    let next = idx + 1;
                    self.cursor = Some(next);
                    Some(self.entries[next].clone())
                }
                Some(_) => None,
            }
        } else {
            match self.cursor {
                None => None,
                Some(0) => {
                    self.cursor = None;
                    Some(std::mem::take(&mut self.draft))
                }
                Some(idx) => {
                    let next = idx - 1;
                    self.cursor = Some(next);
                    Some(self.entries[next].clone())
                }
            }
        }
    }
}

impl App {
    pub(super) fn live_search(&mut self, win_idx: usize) {
        if !matches!(self.windows[win_idx].panel(), Panel::Find | Panel::Replace) {
            return;
        }
        let window = &mut self.windows[win_idx];
        let query = window.query_text();
        if query.is_empty() {
            window.clear_find_overlays();
            window.notice.clear();
            if let Some(tab) = window.selected() {
                if let (Some(anchor), false) = (tab.search.anchor, tab.is_read_only()) {
                    let edit = window.active_edit();
                    let pos = anchor.clamp(0, editor::length(edit));
                    editor::select(edit, pos, pos, false);
                }
            }
            window.layout();
            return;
        }
        self.refresh_filter_if_active(win_idx);
        let window = &mut self.windows[win_idx];
        let options = window.search_options();
        let Some(compiled) = window.compile_panel_query(&query, options) else {
            window.clear_find_overlays();
            window.layout();
            return;
        };
        let Some(tab) = window.selected() else {
            return;
        };
        let anchor_opt = tab.search.anchor;
        let in_selection = tab.search.in_selection;
        let edit = window.active_edit();
        let viewing = tab.is_read_only();
        let paged = tab.is_paged();
        let text = editor::text(edit);
        let rail_changed = window.sync_find_overlays(
            edit,
            Some(Arc::clone(&compiled)),
            Some(&text),
            if viewing { None } else { in_selection },
        );
        let max_u16 = editor::length(edit);
        let anchor_u16 = anchor_opt
            .unwrap_or_else(|| editor::selection(edit).start)
            .clamp(0, max_u16);
        let anchor_byte = search::utf16_to_byte(&text, anchor_u16);
        let found_hit = if let (Some(sel), false) = (in_selection, viewing) {
            let (bs, be, _) = clamped_selection_bytes(&text, max_u16, sel);
            compiled.find_from_in_range(&text, bs, be, anchor_byte)
        } else {
            compiled.find_from(&text, anchor_byte)
        };
        if let Some((found, current, total)) = found_hit {
            let start_u16 = search::byte_to_utf16(&text, found.byte_start);
            let end_u16 = start_u16
                + search::byte_to_utf16(
                    &text[found.byte_start..],
                    found.byte_end - found.byte_start,
                );
            editor::select(edit, start_u16, end_u16, true);
            window.notice = if paged {
                format!("Match {current} of {total} on page · Enter to search full file")
            } else if in_selection.is_some() {
                format!("Match {current} of {total} (in selection)")
            } else {
                format!("Match {current} of {total}")
            };
        } else {
            if !viewing {
                editor::select(edit, anchor_u16, anchor_u16, false);
            }
            window.notice = if paged {
                "Not on this page · press Enter to search full file".into()
            } else {
                "No matches".into()
            };
        }
        if rail_changed {
            window.layout();
        } else {
            refresh(window.hwnd);
        }
    }

    pub(super) fn find_from_selection(&mut self, win_idx: usize, forward: bool) {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return;
        };
        let edit = window.active_edit();
        let panel = window.panel();
        let Some(tab) = window.selected_mut() else {
            return;
        };
        let sel = editor::selection(edit);
        let needle = if sel.end > sel.start {
            editor::selected_text(edit)
        } else {
            window.notice = "Select text to find next occurrence".into();
            refresh(window.hwnd);
            return;
        };
        if needle.is_empty() {
            return;
        }
        let multiline = needle.contains('\n');
        let multiline_changed = tab.search.multiline != multiline;
        tab.search.query = needle.clone();
        tab.search.use_regex = false;
        tab.search.multiline = multiline;
        window.syncing_search_ui = true;
        if panel != Panel::GoTo {
            unsafe {
                SetWindowTextW(
                    window.controls.query,
                    wide(search::to_crlf(&needle)).as_ptr(),
                );
            }
        }
        message(window.controls.regex, BM_SETCHECK, 0, 0);
        message(
            window.controls.multiline,
            BM_SETCHECK,
            usize::from(multiline),
            0,
        );
        window.update_panel_hint();
        if multiline_changed && matches!(panel, Panel::Find | Panel::Replace) {
            window.layout();
        }
        window.syncing_search_ui = false;
        self.find(win_idx, forward);
    }

    pub(super) fn find(&mut self, win_idx: usize, forward: bool) {
        let request_id = self.id();
        self.windows[win_idx].cancel_live_search();
        let query = self.windows[win_idx].query_text();
        if query.is_empty() {
            self.windows[win_idx].show_panel(Panel::Find);
            return;
        }
        self.find_history.push(&query);
        let window = &mut self.windows[win_idx];
        let options = window.search_options();
        let Some(compiled) = window.compile_panel_query(&query, options) else {
            return;
        };
        let edit = window.active_edit();
        let Some(tab) = window.selected() else {
            return;
        };
        let id = tab.id;
        if let Mode::View {
            start,
            end,
            pretty,
            match_end,
            ..
        } = &tab.mode
        {
            let page_start = *start;
            let page_end = *end;
            let is_pretty = *pretty;
            let sel_start_u16 = editor::selection(edit).start;
            let prev_match = match_end
                .as_ref()
                .filter(|(last, last_opts, _, _)| *last == query && *last_opts == options)
                .map(|(_, _, prev_start, prev_end)| (*prev_start, *prev_end));
            let offset = if forward {
                prev_match.map_or(page_start, |(_, prev_end)| prev_end)
            } else {
                prev_match.map_or(page_start, |(prev_start, _)| prev_start)
            };
            let Some(PagedSearchHandle {
                file: mut source,
                cancelled,
                progress,
                ..
            }) = window.begin_paged_search(
                request_id,
                RequestKind::PagedFind { tab_id: id },
                offset,
            )
            else {
                return;
            };
            let worker = self.worker();
            thread::spawn(move || {
                let stopped = || cancelled.load(Ordering::Relaxed);
                let result = if forward {
                    source
                        .find_with_progress(&query, offset, options, stopped, |pos, _| {
                            progress.store(pos, Ordering::Relaxed);
                        })
                        .and_then(|result| {
                            if result.is_none() && offset > 0 {
                                source.find_in_range_with_progress(
                                    &query,
                                    0,
                                    offset,
                                    options,
                                    stopped,
                                    |pos, _| {
                                        progress.store(pos, Ordering::Relaxed);
                                    },
                                )
                            } else {
                                Ok(result)
                            }
                        })
                } else {
                    let before_res = if let Some((prev_start, _)) = prev_match {
                        Ok(prev_start)
                    } else if is_pretty {
                        Ok(page_start)
                    } else {
                        source.utf16_to_raw_offset(page_start, page_end, sel_start_u16)
                    };
                    before_res.and_then(|before| {
                        source.find_prev_with_progress(
                            &query,
                            before,
                            true,
                            options,
                            stopped,
                            |pos, _| {
                                progress.store(pos, Ordering::Relaxed);
                            },
                        )
                    })
                };
                worker.send(Job::Searched {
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

        let in_selection = tab.search.in_selection;
        let text = editor::text(edit);
        let rail_changed =
            window.sync_find_overlays(edit, Some(Arc::clone(&compiled)), Some(&text), in_selection);
        let max_u16 = editor::length(edit);
        let caret = editor::selection(edit);
        let caret_start = search::utf16_to_byte(&text, caret.start);
        let caret_end = search::utf16_to_byte(&text, caret.end);
        let found_hit = if let Some(sel) = in_selection {
            let (bs, be, _) = clamped_selection_bytes(&text, max_u16, sel);
            compiled.find_relative_in_range(&text, bs, be, caret_start, caret_end, forward)
        } else {
            compiled.find_relative(&text, caret_start, caret_end, forward)
        };
        if let Some((found, current, total)) = found_hit {
            let start_u16 = search::byte_to_utf16(&text, found.byte_start);
            let end_u16 = search::byte_to_utf16(&text, found.byte_end);
            editor::select(edit, start_u16, end_u16, true);
            if let Some(tab) = window.selected_mut() {
                tab.search.anchor = Some(start_u16);
            }
            let focused = unsafe { GetFocus() };
            if focused != window.controls.query && focused != window.controls.replacement {
                unsafe { SetFocus(edit) };
            }
            window.notice = if in_selection.is_some() {
                format!("Match {current} of {total} (in selection)")
            } else {
                format!("Match {current} of {total}")
            };
        } else {
            window.notice = if in_selection.is_some() {
                "No matches in selection".into()
            } else {
                "No matches".into()
            };
        }
        if rail_changed {
            window.layout();
        } else {
            refresh(window.hwnd);
        }
    }

    pub(super) fn replace_query(&mut self, win_idx: usize, all: bool) {
        let options = self.windows[win_idx].search_options();
        let query = self.windows[win_idx].query_text();
        let replacement = self.windows[win_idx].replacement_text();
        let Some(tab) = self.windows[win_idx].selected() else {
            return;
        };
        if query.is_empty() || tab.is_read_only() {
            return;
        }
        self.find_history.push(&query);
        self.replace_history.push(&replacement);
        let Some(compiled) = self.windows[win_idx].compile_panel_query(&query, options) else {
            return;
        };
        let edit = self.windows[win_idx].active_edit();
        let in_selection = self.windows[win_idx]
            .selected()
            .and_then(|t| t.search.in_selection);
        let source = editor::text(edit);
        if all {
            self.replace_all(
                win_idx,
                edit,
                &compiled,
                &source,
                &replacement,
                in_selection,
            );
        } else {
            self.replace_next(
                win_idx,
                edit,
                &compiled,
                &source,
                &replacement,
                in_selection,
            );
        }
    }

    fn replace_all(
        &mut self,
        win_idx: usize,
        edit: HWND,
        compiled: &CompiledQuery,
        source: &str,
        replacement: &str,
        in_selection: Option<(i32, i32)>,
    ) {
        let hwnd = self.windows[win_idx].hwnd;
        let max_u16 = editor::length(edit);
        let replaced = if let Some(sel) = in_selection {
            let (bs, be, s_clamped) = clamped_selection_bytes(source, max_u16, sel);
            compiled
                .replace_all_bounded_in_range_opt(source, bs, be, replacement, editor::EDIT_LIMIT)
                .map(|(count, out, new_be)| {
                    let new_e_u16 = out
                        .as_deref()
                        .map_or(sel.1, |text| search::byte_to_utf16(text, new_be));
                    (count, out, Some((s_clamped, new_e_u16)))
                })
        } else {
            compiled
                .replace_all_bounded_opt(source, replacement, editor::EDIT_LIMIT)
                .map(|(count, out)| (count, out, None))
        };
        let Ok((count, output, updated_sel)) = replaced else {
            self.push_alert(
                hwnd,
                "The replacement would exceed Lightpad's editable buffer limit.",
            );
            return;
        };
        if let Some(output) = output.filter(|out| count > 0 && out != source) {
            editor::replace_text(edit, &output);
            editor::collapse_selection(edit);
            self.text_changed(win_idx, edit);
            if let (Some(new_sel), Some(tab)) = (updated_sel, self.windows[win_idx].selected_mut())
            {
                tab.search.in_selection = Some(new_sel);
            }
            let win = &self.windows[win_idx];
            if matches!(win.panel(), Panel::Find | Panel::Replace) {
                let next_sel = win.selected().and_then(|t| t.search.in_selection);
                let query = win.query_text();
                let opts = win.search_options();
                let compiled = (!query.is_empty())
                    .then(|| CompiledQuery::compile(&query, opts).ok())
                    .flatten()
                    .map(Arc::new);
                let _ = win.sync_find_overlays(edit, compiled, Some(&output), next_sel);
            }
        }
        self.windows[win_idx].notice = if in_selection.is_some() {
            format!(
                "Replaced {count} match{} in selection",
                if count == 1 { "" } else { "es" }
            )
        } else {
            format!(
                "Replaced {count} match{}",
                if count == 1 { "" } else { "es" }
            )
        };
        refresh(hwnd);
    }

    fn replace_next(
        &mut self,
        win_idx: usize,
        edit: HWND,
        compiled: &CompiledQuery,
        source: &str,
        replacement: &str,
        in_selection: Option<(i32, i32)>,
    ) {
        let selected = editor::selection(edit);
        let within_sel = in_selection
            .is_none_or(|(sel_s, sel_e)| selected.start >= sel_s && selected.end <= sel_e);
        let range_end = in_selection.map_or(source.len(), |sel| {
            clamped_selection_bytes(source, editor::length(edit), sel).1
        });
        let sel_range = TextMatch {
            byte_start: search::utf16_to_byte(source, selected.start),
            byte_end: search::utf16_to_byte(source, selected.end),
        };
        let matches_current = within_sel
            && (selected.start < selected.end || compiled.is_regex())
            && compiled.matches_range_in_bounds(source, range_end, sel_range);
        if matches_current {
            let expanded =
                compiled.expand_replacement_in_bounds(source, range_end, sel_range, replacement);
            let before_len = editor::length(edit).max(0) as usize;
            let old_u16 = (selected.end - selected.start).max(0) as usize;
            let new_u16 = expanded.encode_utf16().count();
            if would_exceed_edit_limit(before_len, old_u16, new_u16, editor::EDIT_LIMIT) {
                let hwnd = self.windows[win_idx].hwnd;
                self.push_alert(
                    hwnd,
                    "The replacement would exceed Lightpad's editable buffer limit.",
                );
                return;
            }
            editor::replace(edit, &expanded);
            let after_len = editor::length(edit).max(0) as usize;
            let delta_u16 = after_len as i32 - before_len as i32;
            self.text_changed(win_idx, edit);
            if let Some((sel_s, sel_e)) = in_selection {
                if let Some(tab) = self.windows[win_idx].selected_mut() {
                    tab.search.in_selection = Some((sel_s, (sel_e + delta_u16).max(sel_s)));
                }
            }
        }
        self.find(win_idx, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_next_edit_limit_guard() {
        assert!(!would_exceed_edit_limit(100, 10, 10, 100));
        assert!(!would_exceed_edit_limit(95, 5, 10, 100));
        assert!(would_exceed_edit_limit(95, 5, 11, 100));
        assert!(would_exceed_edit_limit(usize::MAX - 2, 0, 10, 100));
    }

    #[test]
    fn tab_search_state_caches_compiled_query() {
        let mut state = TabSearchState::default();
        let opts = SearchOptions {
            match_case: false,
            regex: true,
            whole_word: false,
        };
        let q1 = state.compile_cached(r"foo\d+", opts).unwrap();
        let q2 = state.compile_cached(r"foo\d+", opts).unwrap();
        assert!(Arc::ptr_eq(&q1, &q2));

        let opts_case = SearchOptions {
            match_case: true,
            ..opts
        };
        let q3 = state.compile_cached(r"foo\d+", opts_case).unwrap();
        assert!(!Arc::ptr_eq(&q1, &q3));

        let q4 = state.compile_cached(r"bar\d+", opts_case).unwrap();
        assert!(!Arc::ptr_eq(&q3, &q4));
    }

    #[test]
    fn input_history_clears_draft_and_caps_entry_size() {
        let mut h = InputHistory::default();
        h.push("first");
        assert_eq!(h.step("in-progress", true).as_deref(), Some("first"));
        assert_eq!(h.draft, "in-progress");

        // push clears draft and cursor.
        h.push("second");
        assert!(h.draft.is_empty());
        assert_eq!(h.cursor, None);

        // reset_cursor clears draft and cursor.
        assert_eq!(h.step("another-draft", true).as_deref(), Some("second"));
        assert_eq!(h.draft, "another-draft");
        h.reset_cursor();
        assert!(h.draft.is_empty());
        assert_eq!(h.cursor, None);

        // Oversized entry is rejected and still clears draft.
        assert_eq!(h.step("temp-draft", true).as_deref(), Some("second"));
        let huge = "x".repeat(MAX_SEARCH_HISTORY_ENTRY_BYTES + 1);
        h.push(&huge);
        assert!(h.draft.is_empty());
        assert_eq!(h.entries.len(), 2);
        assert_eq!(h.entries[0], "second");

        // Stepping back down from cursor 0 returns and clears draft.
        assert_eq!(h.step("keep-me", true).as_deref(), Some("second"));
        assert_eq!(h.step("ignored", false).as_deref(), Some("keep-me"));
        assert!(h.draft.is_empty());
    }

    #[test]
    fn bl155_compute_find_tick_positions_bounds_and_normalizes() {
        let doc = "alpha beta\n".repeat(300);
        let compiled = CompiledQuery::compile("alpha", SearchOptions::default()).unwrap();
        let ticks = compute_find_tick_positions(&doc, &compiled, None, 200);
        assert_eq!(ticks.len(), 200);
        assert!(ticks.iter().all(|&p| (0.0..=1.0).contains(&p)));
        assert_eq!(ticks[0], 0.0);

        let sub = compute_find_tick_positions(&doc, &compiled, Some((0, 22)), 200);
        assert_eq!(sub.len(), 2);

        assert!(compute_find_tick_positions("", &compiled, None, 200).is_empty());
        assert!(compute_find_tick_positions(&doc, &compiled, None, 0).is_empty());
    }
}
