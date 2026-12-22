//! The find, replace and go-to panel, live search, find in all tabs and the results list.

use super::*;

#[derive(Clone, Copy)]
pub(super) enum MatchTarget {
    Edit { start: i32, end: i32 },
    Large { offset: u64 },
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
    anchor: Option<i32>,
    pub(super) results: Option<SearchResults>,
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
        match panel {
            Panel::Hidden => Vec::new(),
            Panel::GoTo => vec![self.query, self.find, self.hide],
            Panel::Find => vec![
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
            Panel::Replace => vec![
                self.query,
                self.clear_query,
                self.match_case,
                self.whole_word,
                self.regex,
                self.multiline,
                self.find,
                self.find_all,
                self.hide,
                self.replacement,
                self.replace,
                self.all,
            ],
        }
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

    fn search_options(&self) -> SearchOptions {
        SearchOptions {
            match_case: self.match_case(),
            regex: self.use_regex(),
            whole_word: self.whole_word(),
        }
    }

    pub(super) fn is_multiline_panel(&self) -> bool {
        self.multiline_search() && matches!(self.panel(), Panel::Find | Panel::Replace)
    }

    pub(super) fn active_results(&self) -> Option<&SearchResults> {
        self.cross_tab_results
            .as_ref()
            .or_else(|| self.selected().and_then(|t| t.search.results.as_ref()))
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
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == loaded_id) {
            if tab.search.panel != Panel::GoTo {
                tab.search.query = query_raw;
            }
            tab.search.replacement = replacement_raw;
        }
    }

    pub(super) fn refresh_results_controls(&self) {
        message(self.controls.results_list, LB_RESETCONTENT, 0, 0);
        if let Some(res) = self.active_results() {
            unsafe { SetWindowTextW(self.controls.results_header, wide(&res.header).as_ptr()) };
            if !res.rows.is_empty() {
                let mut max_chars = 0usize;
                for row in &res.rows {
                    max_chars = max_chars.max(row.chars().count());
                    message(
                        self.controls.results_list,
                        LB_ADDSTRING,
                        0,
                        wide(row).as_ptr() as isize,
                    );
                }
                message(
                    self.controls.results_list,
                    LB_SETHORIZONTALEXTENT,
                    (max_chars * self.chrome.scale(8) as usize).min(4096),
                    0,
                );
            }
        }
    }

    pub(super) fn load_active_search_ui(&mut self) {
        self.syncing_search_ui = true;
        let (active_id, panel, query, replacement, match_case, whole_word, use_regex, multiline) =
            self.selected()
                .map(|t| {
                    (
                        Some(t.id),
                        t.search.panel,
                        t.search.query.clone(),
                        t.search.replacement.clone(),
                        t.search.match_case,
                        t.search.whole_word,
                        t.search.use_regex,
                        t.search.multiline,
                    )
                })
                .unwrap_or((
                    None,
                    Panel::Hidden,
                    String::new(),
                    String::new(),
                    false,
                    false,
                    false,
                    false,
                ));
        self.loaded_search_tab = active_id;
        unsafe {
            if panel == Panel::GoTo {
                SetWindowTextW(self.controls.query, w!(""));
            } else {
                SetWindowTextW(self.controls.query, wide(search::to_crlf(&query)).as_ptr());
            }
            SetWindowTextW(
                self.controls.replacement,
                wide(search::to_crlf(&replacement)).as_ptr(),
            );
        }
        message(
            self.controls.match_case,
            BM_SETCHECK,
            usize::from(match_case),
            0,
        );
        message(
            self.controls.whole_word,
            BM_SETCHECK,
            usize::from(whole_word),
            0,
        );
        message(self.controls.regex, BM_SETCHECK, usize::from(use_regex), 0);
        message(
            self.controls.multiline,
            BM_SETCHECK,
            usize::from(multiline),
            0,
        );
        self.apply_panel_labels(panel);
        self.refresh_results_controls();
        self.syncing_search_ui = false;
    }

    fn set_tab_results(&mut self, results: Option<SearchResults>) {
        self.cross_tab_results = None;
        if let Some(tab) = self.selected_mut() {
            tab.search.results = results;
        }
        self.refresh_results_controls();
        self.layout();
    }

    fn set_cross_tab_results(&mut self, results: Option<SearchResults>) {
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

    pub(super) fn update_panel_hint(&self) {
        let hint = if self.use_regex() {
            "Ctrl+Enter: new line · Replace supports $1, \\n, \\t"
        } else {
            "Ctrl+Enter: new line · Enter: Find next"
        };
        unsafe { SetWindowTextW(self.controls.panel_hint, wide(hint).as_ptr()) };
    }

    pub(super) fn panel_height(&self) -> i32 {
        let multiline = self.multiline_search();
        self.chrome.scale(match self.panel() {
            Panel::Hidden => 0,
            Panel::GoTo => 42,
            Panel::Find if multiline => 88,
            Panel::Find => 42,
            Panel::Replace if multiline => 168,
            Panel::Replace => 78,
        })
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
        if self.active_results().is_none() {
            return 0;
        }
        let client = client(self.hwnd);
        let editor_top = self.chrome.top() + self.banner_height() + self.panel_height();
        let status_top = (client.bottom - self.chrome.bottom()).max(editor_top);
        let avail_h = (status_top - editor_top).max(0);
        if avail_h > self.chrome.scale(120) {
            self.chrome.scale(190).min(avail_h / 2)
        } else {
            0
        }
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
            if !tab.viewing() {
                let edit = self.active_edit();
                let pos = anchor.clamp(0, editor::length(edit));
                editor::select(edit, pos, pos, false);
            }
        }
        self.notice.clear();
        if self.active_results().is_some() {
            self.clear_active_results();
        } else {
            refresh(self.hwnd);
        }
    }

    pub(super) fn sync_panel_for_mode(&mut self) {
        if let Some(tab) = self.selected_mut() {
            if tab.viewing() && tab.search.panel == Panel::Replace {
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
        let large = self.selected().is_some_and(Tab::viewing);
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
        let is_viewing = self.selected().is_some_and(Tab::viewing);
        if matches!(panel, Panel::Find | Panel::Replace) {
            let edit = self.active_edit();
            let sel_start = editor::selection(edit).start;
            let selected = editor::selected_text(edit);
            if let Some(tab) = self.selected_mut() {
                tab.search.anchor = Some(sel_start);
                if !selected.is_empty() && selected.chars().count() <= 8_192 {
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
        self.notice.clear();
        if panel == Panel::GoTo && is_viewing {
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
        if let Some(pos) = self.entries.iter().position(|e| e == value) {
            self.entries.remove(pos);
        }
        self.entries.insert(0, value.to_owned());
        self.entries.truncate(MAX_SEARCH_HISTORY);
        self.cursor = None;
    }

    pub(super) fn reset_cursor(&mut self) {
        self.cursor = None;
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
                    Some(self.draft.clone())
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
    pub(super) fn live_search(&mut self, index: usize) {
        if !matches!(self.windows[index].panel(), Panel::Find | Panel::Replace) {
            return;
        }
        let window = &mut self.windows[index];
        let query = window.query_text();
        if query.is_empty() {
            window.notice.clear();
            if let Some(tab) = window.selected() {
                if let (Some(anchor), false) = (tab.search.anchor, tab.viewing()) {
                    let edit = window.active_edit();
                    let pos = anchor.clamp(0, editor::length(edit));
                    editor::select(edit, pos, pos, false);
                }
            }
            refresh(window.hwnd);
            return;
        }
        let options = window.search_options();
        let compiled = match CompiledQuery::compile(&query, options) {
            Ok(c) => c,
            Err(err) => {
                window.notice = err;
                refresh(window.hwnd);
                return;
            }
        };
        let Some(tab) = window.selected() else {
            return;
        };
        let anchor_opt = tab.search.anchor;
        let in_selection = tab.search.in_selection;
        let edit = window.active_edit();
        let viewing = tab.viewing();
        let text = editor::text(edit);
        let max_u16 = editor::length(edit);
        let anchor_u16 = anchor_opt
            .unwrap_or_else(|| editor::selection(edit).start)
            .clamp(0, max_u16);
        let anchor_byte = search::utf16_to_byte(&text, anchor_u16);
        let found_hit = if let (Some((sel_s, sel_e)), false) = (in_selection, viewing) {
            let bs = search::utf16_to_byte(&text, sel_s.clamp(0, max_u16));
            let be = search::utf16_to_byte(&text, sel_e.clamp(0, max_u16));
            compiled.find_from_in_range(&text, bs, be, anchor_byte)
        } else {
            compiled.find_from(&text, anchor_byte)
        };
        if let Some((found, current, total)) = found_hit {
            let start_u16 = search::byte_to_utf16(&text, found.byte_start);
            let end_u16 = search::byte_to_utf16(&text, found.byte_end);
            editor::select(edit, start_u16, end_u16, true);
            window.notice = if viewing {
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
            window.notice = if viewing {
                "Not on this page · press Enter to search full file".into()
            } else {
                "No matches".into()
            };
        }
        refresh(window.hwnd);
    }

    pub(super) fn find_from_selection(&mut self, index: usize, forward: bool) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let edit = window.active_edit();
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
        tab.search.query = needle.clone();
        tab.search.use_regex = false;
        tab.search.multiline = multiline;
        unsafe {
            SetWindowTextW(
                window.controls.query,
                wide(search::to_crlf(&needle)).as_ptr(),
            );
        }
        message(window.controls.regex, BM_SETCHECK, 0, 0);
        message(
            window.controls.multiline,
            BM_SETCHECK,
            usize::from(multiline),
            0,
        );
        self.find(index, forward);
    }

    pub(super) fn find(&mut self, index: usize, forward: bool) {
        let request_id = self.id();
        self.windows[index].cancel_live_search();
        let query = self.windows[index].query_text();
        if query.is_empty() {
            self.windows[index].show_panel(Panel::Find);
            return;
        }
        self.find_history.push(&query);
        let window = &mut self.windows[index];
        let options = window.search_options();
        let compiled = match CompiledQuery::compile(&query, options) {
            Ok(c) => c,
            Err(err) => {
                window.notice = err;
                refresh(window.hwnd);
                return;
            }
        };
        let edit = window.active_edit();
        let Some(tab) = window.selected_mut() else {
            return;
        };
        let id = tab.id;
        if let Mode::View {
            file,
            start,
            match_end,
            search_done,
            search_hits,
            cancelled,
            ..
        } = &mut tab.mode
        {
            if !forward {
                window.notice = "Large files support forward search (or use Find all)".into();
                refresh(window.hwnd);
                return;
            }
            let Some(mut source) = file.take() else {
                return;
            };
            let offset = match_end
                .as_ref()
                .filter(|(last, last_opts, _)| *last == query && *last_opts == options)
                .map_or(*start, |(_, _, end)| *end);
            cancelled.store(false, Ordering::Relaxed);
            search_done.store(offset, Ordering::Relaxed);
            search_hits.store(0, Ordering::Relaxed);
            let send = self.send.clone();
            let notify = self.notify_hwnd as usize;
            let ui = self.main_thread;
            let cancelled = Arc::clone(cancelled);
            let progress = Arc::clone(search_done);
            window.active_requests.insert(
                request_id,
                ActiveRequest {
                    kind: RequestKind::PagedFind { tab_id: id },
                    cancelled: Arc::clone(&cancelled),
                },
            );
            window.notice.clear();
            window.start_progress_timer();
            window.layout();
            thread::spawn(move || {
                let stopped = || cancelled.load(Ordering::Relaxed);
                let result = source
                    .find_with_progress(&query, offset, options, stopped, |pos, _| {
                        progress.store(pos, Ordering::Relaxed);
                    })
                    .and_then(|result| {
                        if result.is_none() && offset > 0 {
                            source.find_with_progress(&query, 0, options, stopped, |pos, _| {
                                progress.store(pos, Ordering::Relaxed);
                            })
                        } else {
                            Ok(result)
                        }
                    });
                if send
                    .send(Job::Searched {
                        tab: id,
                        request_id,
                        file: source,
                        result,
                        query,
                        options,
                    })
                    .is_ok()
                {
                    wake_ui(notify as HWND, ui);
                }
            });
            return;
        }

        let in_selection = tab.search.in_selection;
        let text = editor::text(edit);
        let max_u16 = editor::length(edit);
        let caret = editor::selection(edit);
        let caret_start = search::utf16_to_byte(&text, caret.start);
        let caret_end = search::utf16_to_byte(&text, caret.end);
        let found_hit = if let Some((sel_s, sel_e)) = in_selection {
            let bs = search::utf16_to_byte(&text, sel_s.clamp(0, max_u16));
            let be = search::utf16_to_byte(&text, sel_e.clamp(0, max_u16));
            compiled.find_relative_in_range(&text, bs, be, caret_start, caret_end, forward)
        } else {
            compiled.find_relative(&text, caret_start, caret_end, forward)
        };
        if let Some((found, current, total)) = found_hit {
            let start_u16 = search::byte_to_utf16(&text, found.byte_start);
            let end_u16 = search::byte_to_utf16(&text, found.byte_end);
            editor::select(edit, start_u16, end_u16, true);
            tab.search.anchor = Some(start_u16);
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
        refresh(window.hwnd);
    }

    pub(super) fn find_all(&mut self, index: usize) {
        let request_id = self.id();
        let query = self.windows[index].query_text();
        if query.is_empty() {
            self.windows[index].show_panel(Panel::Find);
            return;
        }
        self.find_history.push(&query);
        let window = &mut self.windows[index];
        let options = window.search_options();
        let compiled = match CompiledQuery::compile(&query, options) {
            Ok(c) => c,
            Err(err) => {
                window.set_tab_results(None);
                window.notice = err;
                refresh(window.hwnd);
                return;
            }
        };
        let Some(tab) = window.selected_mut() else {
            return;
        };
        let id = tab.id;
        if let Mode::View {
            file,
            search_done,
            search_hits,
            cancelled,
            ..
        } = &mut tab.mode
        {
            let Some(mut source) = file.take() else {
                return;
            };
            cancelled.store(false, Ordering::Relaxed);
            search_done.store(0, Ordering::Relaxed);
            search_hits.store(0, Ordering::Relaxed);
            let send = self.send.clone();
            let notify = self.notify_hwnd as usize;
            let ui = self.main_thread;
            let cancelled = Arc::clone(cancelled);
            let progress = Arc::clone(search_done);
            let hits_counter = Arc::clone(search_hits);
            window.active_requests.insert(
                request_id,
                ActiveRequest {
                    kind: RequestKind::PagedFindAll { tab_id: id },
                    cancelled: Arc::clone(&cancelled),
                },
            );
            window.notice.clear();
            window.start_progress_timer();
            window.layout();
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
                if send
                    .send(Job::SearchedAll {
                        tab: id,
                        request_id,
                        file: source,
                        result,
                        query,
                        options,
                    })
                    .is_ok()
                {
                    wake_ui(notify as HWND, ui);
                }
            });
            return;
        }

        let doc_revision = tab.edit_seq;
        let in_selection = tab.search.in_selection;
        let edit = tab.edit;
        let text = editor::text(edit);
        let bounded = if let Some((sel_s, sel_e)) = in_selection {
            let max_u16 = editor::length(edit);
            let bs = search::utf16_to_byte(&text, sel_s.clamp(0, max_u16));
            let be = search::utf16_to_byte(&text, sel_e.clamp(0, max_u16));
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
        let mark_res = |res: &mut SearchResults| {
            if !res.stale {
                res.stale = true;
                if !res.header.starts_with("⚠ Outdated · ") {
                    res.header = format!("⚠ Outdated · {}", res.header);
                }
            }
        };
        for win in &mut self.windows {
            let mut update_header = false;
            let active_id = win.selected().map(|t| t.id);
            if let Some(res) = &mut win.cross_tab_results {
                if res.hits.iter().any(|h| h.tab_id == tab_id) {
                    mark_res(res);
                    update_header = true;
                }
            }
            for tab in &mut win.tabs {
                if tab.id == tab_id {
                    if let Some(res) = &mut tab.search.results {
                        mark_res(res);
                        if win.cross_tab_results.is_none() && active_id == Some(tab_id) {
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

    pub(super) fn refresh_active_results(&mut self, index: usize) {
        let Some((query, options, cross_tab)) = self.windows[index]
            .active_results()
            .map(|r| (r.query.clone(), r.options, r.cross_tab))
        else {
            return;
        };
        {
            let win = &mut self.windows[index];
            win.syncing_search_ui = true;
            unsafe {
                SetWindowTextW(win.controls.query, wide(search::to_crlf(&query)).as_ptr());
            }
            message(
                win.controls.match_case,
                BM_SETCHECK,
                usize::from(options.match_case),
                0,
            );
            message(
                win.controls.regex,
                BM_SETCHECK,
                usize::from(options.regex),
                0,
            );
            if let Some(tab) = win.selected_mut() {
                tab.search.query = query;
                tab.search.match_case = options.match_case;
                tab.search.use_regex = options.regex;
            }
            win.syncing_search_ui = false;
        }
        if cross_tab {
            self.find_all_tabs(index);
        } else {
            self.find_all(index);
        }
    }

    pub(super) fn jump_to_result(&mut self, index: usize) {
        let indent = self.format_options.indent;
        let sel = message(
            self.windows[index].controls.results_list,
            LB_GETCURSEL,
            0,
            0,
        );
        if sel < 0 {
            return;
        }
        let Some((tab_id, doc_revision, target, query, options)) =
            self.windows[index].active_results().and_then(|res| {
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
        let location = self.windows.iter().enumerate().find_map(|(win_idx, w)| {
            w.tabs
                .iter()
                .position(|t| t.id == tab_id)
                .map(|tab_pos| (win_idx, tab_pos))
        });
        let Some((target_win_idx, target_tab_pos)) = location else {
            let win = &mut self.windows[index];
            if let Some(res) = win.cross_tab_results.as_mut() {
                if !res.stale {
                    res.stale = true;
                    if !res.header.starts_with("⚠ Outdated · ") {
                        res.header = format!("⚠ Outdated · {}", res.header);
                    }
                    unsafe {
                        SetWindowTextW(win.controls.results_header, wide(&res.header).as_ptr());
                    }
                }
            }
            win.notice = "That tab was closed — click Refresh to re-run Find all".into();
            refresh(win.hwnd);
            return;
        };
        if self.windows[target_win_idx].tabs[target_tab_pos].edit_seq != doc_revision {
            self.mark_search_results_stale(tab_id);
            self.windows[index].notice =
                "Search results are outdated after document edits — click Refresh to re-run".into();
            refresh(self.windows[index].hwnd);
            return;
        }
        if self.windows[target_win_idx].active != target_tab_pos {
            self.windows[target_win_idx].activate(target_tab_pos);
        }
        if target_win_idx != index {
            unsafe { SetForegroundWindow(self.windows[target_win_idx].hwnd) };
        }
        let hwnd = self.windows[target_win_idx].hwnd;
        let syntax_highlight = self.windows[target_win_idx].syntax_highlight;
        let dark = self.windows[target_win_idx].dark;
        match target {
            MatchTarget::Edit { start, end } => {
                let edit = self.windows[target_win_idx].active_edit();
                let max = editor::length(edit);
                editor::select(edit, start.min(max), end.min(max), true);
                unsafe { SetFocus(edit) };
            }
            MatchTarget::Large { offset } => {
                let tab = &mut self.windows[target_win_idx].tabs[target_tab_pos];
                match jump_and_highlight_large(
                    tab,
                    offset,
                    None,
                    &query,
                    options,
                    indent,
                    syntax_highlight,
                    dark,
                ) {
                    Ok(note) => {
                        self.windows[target_win_idx].notice =
                            note.unwrap_or_else(|| format!("Match at byte {offset}"));
                    }
                    Err(error) => {
                        self.push_alert(hwnd, error.to_string());
                    }
                }
                self.windows[target_win_idx].sync_clone();
            }
        }
        refresh(hwnd);
    }

    pub(super) fn find_all_tabs(&mut self, index: usize) {
        let query = self.windows[index].query_text();
        if query.is_empty() {
            self.windows[index].show_panel(Panel::Find);
            return;
        }
        self.find_history.push(&query);
        let window = &mut self.windows[index];
        let options = window.search_options();
        let compiled = match CompiledQuery::compile(&query, options) {
            Ok(c) => c,
            Err(err) => {
                window.set_cross_tab_results(None);
                window.notice = err;
                refresh(window.hwnd);
                return;
            }
        };
        let mut hits = Vec::new();
        let mut rows = Vec::new();
        let mut total = 0usize;
        let mut tabs_with_hits = 0usize;
        let mut skipped_large = 0usize;
        let mut unavailable = 0usize;

        for pos in 0..window.tabs.len() {
            // A tab that could not be read is tried again when it is shown, not on each search.
            let failed = window.tabs[pos]
                .unloaded()
                .is_some_and(|held| held.error.is_some());
            if failed || !window.ensure_loaded(pos) {
                unavailable += 1;
                continue;
            }
            let tab = &window.tabs[pos];
            if tab.viewing() {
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

        let unavailable = match unavailable {
            0 => String::new(),
            1 => " · 1 unavailable tab skipped".into(),
            n => format!(" · {n} unavailable tabs skipped"),
        };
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

    pub(super) fn replace_query(&mut self, index: usize, all: bool) {
        let hwnd = self.windows[index].hwnd;
        let options = self.windows[index].search_options();
        let query = self.windows[index].query_text();
        let replacement = self.windows[index].replacement_text();
        let Some(tab) = self.windows[index].selected() else {
            return;
        };
        if query.is_empty() || tab.viewing() {
            return;
        }
        self.find_history.push(&query);
        self.replace_history.push(&replacement);
        let compiled = match CompiledQuery::compile(&query, options) {
            Ok(c) => c,
            Err(err) => {
                self.windows[index].notice = err;
                refresh(hwnd);
                return;
            }
        };
        let edit = self.windows[index].active_edit();
        let in_selection = tab.search.in_selection;
        let source = editor::text(edit);
        let max_u16 = editor::length(edit);
        if all {
            let (count, output, updated_sel) = if let Some((sel_s, sel_e)) = in_selection {
                let s_clamped = sel_s.clamp(0, max_u16);
                let e_clamped = sel_e.clamp(s_clamped, max_u16);
                let bs = search::utf16_to_byte(&source, s_clamped);
                let be = search::utf16_to_byte(&source, e_clamped);
                match compiled.replace_all_bounded_in_range(
                    &source,
                    bs,
                    be,
                    &replacement,
                    editor::EDIT_LIMIT,
                ) {
                    Ok((count, out, new_be)) => {
                        let new_e_u16 = search::byte_to_utf16(&out, new_be);
                        (count, out, Some((s_clamped, new_e_u16)))
                    }
                    Err(_err) => {
                        self.push_alert(
                            hwnd,
                            "The replacement would exceed Lightpad's editable buffer limit.",
                        );
                        return;
                    }
                }
            } else {
                match compiled.replace_all_bounded(&source, &replacement, editor::EDIT_LIMIT) {
                    Ok((count, out)) => (count, out, None),
                    Err(_err) => {
                        self.push_alert(
                            hwnd,
                            "The replacement would exceed Lightpad's editable buffer limit.",
                        );
                        return;
                    }
                }
            };
            if count > 0 && output != source {
                editor::replace_text(edit, &output);
                editor::collapse_selection(edit);
                if let (Some(new_sel), Some(tab)) =
                    (updated_sel, self.windows[index].selected_mut())
                {
                    tab.search.in_selection = Some(new_sel);
                }
                self.text_changed(index, edit);
            }
            self.windows[index].notice = if in_selection.is_some() {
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
        } else {
            let selected = editor::selection(edit);
            let within_sel = in_selection
                .is_none_or(|(sel_s, sel_e)| selected.start >= sel_s && selected.end <= sel_e);
            let sel_range = TextMatch {
                byte_start: search::utf16_to_byte(&source, selected.start),
                byte_end: search::utf16_to_byte(&source, selected.end),
            };
            let matches_current = within_sel
                && (selected.start < selected.end || compiled.is_regex())
                && compiled.matches_range(&source, sel_range);
            if matches_current {
                let expanded = compiled.expand_replacement(&source, sel_range, &replacement);
                let old_u16 = selected.end - selected.start;
                let new_u16 = expanded.encode_utf16().count() as i32;
                let delta_u16 = new_u16 - old_u16;
                editor::replace(edit, &expanded);
                if let Some(tab) = self.windows[index].selected_mut() {
                    if let Some((sel_s, sel_e)) = tab.search.in_selection {
                        tab.search.in_selection = Some((sel_s, (sel_e + delta_u16).max(sel_s)));
                    }
                }
                self.text_changed(index, edit);
            }
            self.find(index, true);
        }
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

#[allow(clippy::too_many_arguments)]
pub(super) fn jump_and_highlight_large(
    tab: &mut Tab,
    offset: u64,
    matched_bytes: Option<usize>,
    query: &str,
    options: SearchOptions,
    indent: Indent,
    syntax_highlight: bool,
    dark: bool,
) -> io::Result<Option<String>> {
    // Load ~1 KiB of leading context so the match isn't cramped on line 1.
    let target_start = offset.saturating_sub(1024);
    show_page(
        tab,
        target_start,
        PageMove::Jump,
        indent,
        syntax_highlight,
        dark,
    )?;

    let compiled = CompiledQuery::compile(query, options).ok();
    let (raw_u16_range, is_pretty, raw_start_byte) = {
        let Mode::View {
            file: Some(file),
            start,
            end,
            raw_text,
            pretty,
            ..
        } = &mut tab.mode
        else {
            return Ok(None);
        };
        let page = Page {
            start: *start,
            end: *end,
            text: std::mem::take(raw_text),
            had_invalid_utf8: false,
        };
        let mapped = match matched_bytes {
            Some(len) => file.map_raw_range_to_utf16(&page, offset, len)?,
            None => file.map_raw_range_to_utf16(&page, offset, 0)?,
        };
        *raw_text = page.text;
        let Some((u16_start, mut u16_end)) = mapped else {
            return Ok(Some(format!(
                "Match at raw offset {offset} is outside the loaded page"
            )));
        };
        let raw_byte_start = search::utf16_to_byte(raw_text, u16_start);
        if matched_bytes.is_none() {
            if let Some(ref c) = compiled {
                if let Some((m, _, _)) = c.find_from(raw_text, raw_byte_start) {
                    if m.byte_start == raw_byte_start {
                        u16_end = search::byte_to_utf16(raw_text, m.byte_end);
                    }
                }
            }
        }
        ((u16_start, u16_end), *pretty, raw_byte_start)
    };

    if !is_pretty {
        editor::select(tab.edit, raw_u16_range.0, raw_u16_range.1, true);
        unsafe { SetFocus(tab.edit) };
        return Ok(None);
    }

    // In Pretty mode, try mapping the exact occurrence index if Pretty did not split/alter matches.
    let pretty_sel = compiled.as_ref().and_then(|c| {
        let Mode::View { raw_text, .. } = &tab.mode else {
            return None;
        };
        let raw_hits = c.find_all(raw_text);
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
        editor::select(tab.edit, s, e, true);
        unsafe { SetFocus(tab.edit) };
        return Ok(None);
    }

    // Pretty mode prevented exact raw-offset mapping: fall back cleanly to raw view.
    if let Mode::View {
        raw_text, pretty, ..
    } = &mut tab.mode
    {
        *pretty = false;
        editor::load(tab.edit, raw_text, true);
    }
    highlight_tab_now(tab, syntax_highlight, dark);
    editor::select(tab.edit, raw_u16_range.0, raw_u16_range.1, true);
    unsafe { SetFocus(tab.edit) };
    Ok(Some(format!(
        "Match at byte {offset} (switched from Pretty to Raw view for exact highlight)"
    )))
}
