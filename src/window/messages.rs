//! The window messages that take more than a few lines.

use super::*;

impl App {
    pub(super) fn on_mouse_move(
        &mut self,
        index: usize,
        hwnd: HWND,
        x: i32,
        y: i32,
    ) -> Option<LRESULT> {
        if !self.windows[index].tracking_mouse {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            if unsafe { TrackMouseEvent(&mut tme) } != 0 {
                self.windows[index].tracking_mouse = true;
            }
        }
        if self.windows[index].dragging_split {
            let window = &mut self.windows[index];
            let content_w = (client(hwnd).right - window.gutter_width).max(1);
            let divider_w = window.chrome.scale(5);
            let usable_w = (content_w - divider_w).max(2);
            window.preview_ratio =
                ((x - window.gutter_width) as f32 / usable_w as f32).clamp(0.2, 0.8);
            window.layout();
            window.schedule_preview_update();
            return None;
        }
        let hit = self.hit_window(index, x, y);
        if hit != self.windows[index].hover {
            self.windows[index].hover = hit;
            refresh(hwnd);
        }
        Some(0)
    }

    pub(super) fn on_set_cursor(&mut self, index: usize) -> Option<LRESULT> {
        let cursor = if self.windows[index].dragging_split
            || self.windows[index].hover == Hit::PreviewDivider
        {
            IDC_SIZEWE
        } else {
            let clickable = matches!(
                self.windows[index].hover,
                Hit::Update
                    | Hit::FormatBtn
                    | Hit::LanguageBtn
                    | Hit::ParseBadge
                    | Hit::New
                    | Hit::TabsOverflow
                    | Hit::CancelOp
                    | Hit::ViewPrev
                    | Hit::ViewNext
                    | Hit::ViewJump
                    | Hit::ViewPretty
                    | Hit::ViewWrap
                    | Hit::ConflictReload
                    | Hit::ConflictSaveCopy
                    | Hit::ConflictKeep
                    | Hit::ExternalReload
                    | Hit::ExternalKeep
                    | Hit::RecoveryDiscard
                    | Hit::RecoveryOpen
                    | Hit::RecoveryDismiss
                    | Hit::StatusInfo
                    | Hit::StatusEncoding
                    | Hit::StatusEol
                    | Hit::StatusZoom
            );
            if clickable { IDC_HAND } else { IDC_ARROW }
        };
        unsafe { SetCursor(LoadCursorW(null_mut(), cursor)) };
        Some(1)
    }

    pub(super) fn on_button(
        &mut self,
        index: usize,
        hwnd: HWND,
        id: u32,
        x: i32,
        y: i32,
    ) -> Option<LRESULT> {
        let hit = self.hit_window(index, x, y);
        if id == WM_LBUTTONDOWN && self.press_banner_button(index, hit) {
            return Some(0);
        }
        match (id, hit) {
            (WM_LBUTTONDOWN, Hit::Menu(top)) => {
                let anchor = self.windows[index].chrome.menu_anchor(top);
                self.queue_menu(index, anchor, MenuKind::Top(top));
            }
            (WM_LBUTTONDOWN, Hit::LanguageBtn) => {
                let anchor = self.windows[index]
                    .chrome
                    .language_anchor(client(hwnd).right);
                self.queue_menu(index, anchor, MenuKind::Language);
            }
            (WM_LBUTTONDOWN, Hit::FormatBtn) => self.action(index, Action::Format),
            (WM_LBUTTONDOWN, Hit::ParseBadge) => self.jump_to_diagnostic(index),
            (WM_LBUTTONDOWN, Hit::StatusInfo) => self.action(index, Action::DocumentInfo),
            (WM_LBUTTONDOWN, Hit::StatusEncoding) => {
                let y_anchor = (client(hwnd).bottom - self.windows[index].chrome.bottom()).max(0);
                self.queue_menu(index, POINT { x, y: y_anchor }, MenuKind::Encoding);
            }
            (WM_LBUTTONDOWN, Hit::StatusEol) => {
                let y_anchor = (client(hwnd).bottom - self.windows[index].chrome.bottom()).max(0);
                self.queue_menu(index, POINT { x, y: y_anchor }, MenuKind::Eol);
            }
            (WM_LBUTTONDOWN, Hit::StatusZoom) => {
                let y_anchor = (client(hwnd).bottom - self.windows[index].chrome.bottom()).max(0);
                self.queue_menu(index, POINT { x, y: y_anchor }, MenuKind::Zoom);
            }
            (WM_LBUTTONDOWN, Hit::Update) => self.action(index, Action::InstallUpdate),
            (WM_LBUTTONDOWN, Hit::New) => self.action(index, Action::New),
            (WM_LBUTTONDOWN, Hit::TabsOverflow) => {
                let window = &self.windows[index];
                self.queue_menu(
                    index,
                    POINT {
                        x: client(hwnd).right - window.chrome.scale(48),
                        y: window.chrome.top(),
                    },
                    MenuKind::TabsOverflow,
                );
            }
            (WM_LBUTTONDOWN, Hit::Close(tab)) | (WM_MBUTTONUP, Hit::Tab(tab) | Hit::Close(tab)) => {
                self.queue_close_tab(index, tab)
            }
            (WM_LBUTTONDOWN, Hit::Tab(tab)) => {
                self.windows[index].activate(tab);
                self.windows[index].drag = Some((tab, POINT { x, y }));
                unsafe { SetCapture(hwnd) };
            }
            (WM_RBUTTONUP, Hit::Tab(tab) | Hit::Close(tab)) => {
                self.windows[index].activate(tab);
                self.queue_menu(index, POINT { x, y }, MenuKind::TabContext);
            }
            (WM_LBUTTONDOWN, Hit::PreviewDivider) => {
                self.windows[index].dragging_split = true;
                unsafe { SetCapture(hwnd) };
            }
            (WM_LBUTTONDOWN, Hit::None) => {
                let win = &self.windows[index];
                if win.gutter_width > 0 && x < win.gutter_width {
                    let editor_top = win.chrome.top() + win.banner_height() + win.panel_height();
                    let status_top = (client(hwnd).bottom - win.chrome.bottom()).max(editor_top);
                    let editor_h = (status_top - editor_top - win.results_height()).max(0);
                    if y >= editor_top && y < editor_top + editor_h {
                        if let Some(tab) = win.left_tab() {
                            if !tab.viewing() {
                                let local_y = y - editor_top;
                                let (lines, _) =
                                    editor::visible_lines(tab.edit, win.wrap, editor_h);
                                let line_h = win.chrome.scale((19 * win.zoom as i32 + 50) / 100);
                                if let Some(hit_line) = lines
                                    .iter()
                                    .find(|gl| local_y >= gl.y && local_y < gl.y + line_h.max(12))
                                {
                                    editor::select_line(tab.edit, win.wrap, hit_line.line);
                                    let edit = tab.edit;
                                    unsafe { SetFocus(edit) };
                                    self.windows[index].focus_pane(edit);
                                    refresh(hwnd);
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Some(0)
    }

    pub(super) fn on_command(
        &mut self,
        index: usize,
        hwnd: HWND,
        w: WPARAM,
        l: LPARAM,
    ) -> Option<LRESULT> {
        let id = w as u16 as u32;
        let code = (w >> 16) as u16 as u32;
        match id {
            FIND_BUTTON if self.windows[index].panel() == Panel::GoTo => self.go_to(index),
            FIND_BUTTON => self.find(index, true),
            FIND_ALL_BUTTON => self.find_all(index),
            CLEAR_FIND_BUTTON => self.windows[index].clear_search_inputs(),
            REPLACE_BUTTON => self.replace_query(index, false),
            REPLACE_ALL_BUTTON => self.replace_query(index, true),
            HIDE_PANEL => self.windows[index].show_panel(Panel::Hidden),
            REFRESH_RESULTS_BUTTON => self.refresh_active_results(index),
            HIDE_RESULTS_BUTTON => {
                self.windows[index].clear_active_results();
                self.windows[index].focus_editor();
            }
            // Moving through the list with the keyboard stays there until Enter.
            RESULTS_LIST
                if code == LBN_DBLCLK || (code == LBN_SELCHANGE && !self.keyboard_used) =>
            {
                self.jump_to_result(index);
            }
            MATCH_CASE_BUTTON => {
                let checked = message(self.windows[index].controls.match_case, BM_GETCHECK, 0, 0)
                    == BST_CHECKED as isize;
                if let Some(tab) = self.windows[index].selected_mut() {
                    tab.search.match_case = checked;
                }
                self.live_search(index);
            }
            WHOLE_WORD_BUTTON => {
                let checked = message(self.windows[index].controls.whole_word, BM_GETCHECK, 0, 0)
                    == BST_CHECKED as isize;
                if let Some(tab) = self.windows[index].selected_mut() {
                    tab.search.whole_word = checked;
                }
                self.live_search(index);
            }
            REGEX_BUTTON => {
                let checked = message(self.windows[index].controls.regex, BM_GETCHECK, 0, 0)
                    == BST_CHECKED as isize;
                if let Some(tab) = self.windows[index].selected_mut() {
                    tab.search.use_regex = checked;
                }
                self.windows[index].update_panel_hint();
                self.live_search(index);
            }
            MULTILINE_BUTTON => {
                let checked = message(self.windows[index].controls.multiline, BM_GETCHECK, 0, 0)
                    == BST_CHECKED as isize;
                if let Some(tab) = self.windows[index].selected_mut() {
                    tab.search.multiline = checked;
                }
                self.windows[index].update_panel_hint();
                self.windows[index].layout();
                self.live_search(index);
            }
            QUERY_EDIT | REPLACE_EDIT if code == EN_CHANGE => {
                let window = &mut self.windows[index];
                if window.syncing_search_ui {
                    return Some(0);
                }
                let panel = window.panel();
                let val = ui_text(l as HWND);
                let normalized = search::normalize_newlines(&val);
                if let Some(tab) = window.selected_mut() {
                    if id == QUERY_EDIT && panel != Panel::GoTo {
                        tab.search.query = normalized;
                        self.find_history.reset_cursor();
                    } else if id == REPLACE_EDIT {
                        tab.search.replacement = normalized;
                        self.replace_history.reset_cursor();
                    }
                }
                if matches!(panel, Panel::Find | Panel::Replace)
                    && !window.multiline_search()
                    && (val.contains('\n') || val.contains('\r'))
                {
                    if let Some(tab) = window.selected_mut() {
                        tab.search.multiline = true;
                    }
                    message(window.controls.multiline, BM_SETCHECK, 1, 0);
                    window.update_panel_hint();
                    window.layout();
                }
                if id == QUERY_EDIT && matches!(panel, Panel::Find | Panel::Replace) {
                    window.schedule_live_search();
                }
            }
            _ if code == EN_VSCROLL
                && self.windows[index]
                    .left_tab()
                    .is_some_and(|tab| tab.edit as isize == l) =>
            {
                refresh(hwnd);
                self.windows[index].sync_preview_scroll();
            }
            _ if code == EN_CHANGE => {
                self.on_editor_changed(index, l as HWND);
            }
            _ => {}
        }
        Some(0)
    }

    pub(super) fn on_notify(&mut self, index: usize, hwnd: HWND, l: LPARAM) {
        let header = unsafe { &*(l as *const NMHDR) };
        if header.code == editor::SEL_CHANGE {
            refresh(hwnd);
            self.windows[index].sync_preview_scroll();
            unsafe { SetTimer(hwnd, SEL_OVERLAY_TIMER, SEL_OVERLAY_DEBOUNCE_MS, None) };
        } else if header.code == editor::EN_LINK && header.hwndFrom == self.windows[index].preview {
            let link = unsafe { &*(l as *const editor::EnLink) };
            if link.msg == WM_LBUTTONUP {
                let url = self.windows[index]
                    .preview_rendered
                    .link_at(link.range.start.max(0) as u32)
                    .map(str::to_owned);
                if let Some(url) = url {
                    self.open_preview_link(index, &url);
                }
            }
        }
    }

    pub(super) fn on_context_menu(
        &mut self,
        index: usize,
        hwnd: HWND,
        w: WPARAM,
        x: i32,
        y: i32,
    ) -> Option<LRESULT> {
        let target = w as HWND;
        let window = &mut self.windows[index];
        window.focus_pane(target);
        let kind = if window.selected().is_some() && window.active_edit() == target {
            MenuKind::EditorContext
        } else if window.preview_shown && window.preview == target {
            MenuKind::PreviewContext
        } else {
            return None;
        };
        let mut pt = POINT { x, y };
        unsafe {
            if GetFocus() != target {
                SetFocus(target);
            }
            if x == -1 && y == -1 {
                let mut caret = POINT { x: 16, y: 16 };
                if GetCaretPos(&mut caret) == 0 {
                    caret = POINT { x: 16, y: 16 };
                }
                let target_rc = client(target);
                caret.x = caret.x.clamp(8, (target_rc.right - 8).max(8));
                caret.y = caret.y.clamp(8, (target_rc.bottom - 8).max(8));
                ClientToScreen(target, &mut caret);
                pt = caret;
            }
            ScreenToClient(hwnd, &mut pt);
        }
        self.queue_menu(index, pt, kind);
        Some(0)
    }

    pub(super) fn on_drop_files(&mut self, index: usize, w: WPARAM) {
        let drop = w as HDROP;
        let paths = unsafe {
            let count = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
            let paths = (0..count)
                .filter_map(|index| {
                    let size = DragQueryFileW(drop, index, null_mut(), 0);
                    let mut buffer = vec![0; size as usize + 1];
                    let read = DragQueryFileW(drop, index, buffer.as_mut_ptr(), size + 1);
                    (read != 0)
                        .then(|| PathBuf::from(OsString::from_wide(&buffer[..read as usize])))
                })
                .collect();
            DragFinish(drop);
            paths
        };
        self.open_paths(index, paths);
    }
}
