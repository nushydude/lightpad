//! The window messages that take more than a few lines.

use super::*;

impl App {
    pub(super) fn on_mouse_move(
        &mut self,
        win_idx: usize,
        hwnd: HWND,
        x: i32,
        y: i32,
    ) -> Option<LRESULT> {
        if !self.windows[win_idx].tracking_mouse {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            if unsafe { TrackMouseEvent(&mut tme) } != 0 {
                self.windows[win_idx].tracking_mouse = true;
            }
        }
        if self.windows[win_idx].split_divider.dragging {
            let window = &mut self.windows[win_idx];
            let rail_w = window.chrome.edge_rail_width(hwnd);
            let content_w = (client(hwnd).right - window.gutter_width - rail_w).max(1);
            let divider_w = window.chrome.scale(5);
            let usable_w = (content_w - divider_w).max(2);
            let next_ratio = ((x - window.gutter_width) as f32 / usable_w as f32).clamp(0.2, 0.8);
            if (next_ratio - window.split_divider.ratio).abs() > f32::EPSILON {
                window.split_divider.ratio = next_ratio;
                window.layout();
                window.schedule_preview_update();
            }
            return Some(0);
        }
        let hit = self.hit_window(win_idx, x, y);
        if hit != self.windows[win_idx].hover {
            self.windows[win_idx].hover = hit;
            refresh(hwnd);
        }
        Some(0)
    }

    pub(super) fn on_set_cursor(&mut self, win_idx: usize) -> Option<LRESULT> {
        let hover = self.windows[win_idx].hover;
        let cursor = if self.windows[win_idx].split_divider.dragging || hover == Hit::PreviewDivider
        {
            IDC_SIZEWE
        } else if matches!(
            hover,
            Hit::None | Hit::Menu(_) | Hit::Tab(_) | Hit::Close(_)
        ) {
            IDC_ARROW
        } else {
            IDC_HAND
        };
        unsafe { SetCursor(LoadCursorW(null_mut(), cursor)) };
        Some(1)
    }

    pub(super) fn on_button(
        &mut self,
        win_idx: usize,
        hwnd: HWND,
        msg: u32,
        x: i32,
        y: i32,
    ) -> Option<LRESULT> {
        let hit = self.hit_window(win_idx, x, y);
        if msg == WM_LBUTTONDOWN && self.press_banner_button(win_idx, hit) {
            return Some(0);
        }
        match (msg, hit) {
            (WM_LBUTTONDOWN, Hit::Menu(top)) => {
                let anchor = self.windows[win_idx].chrome.menu_anchor(top);
                self.queue_menu(win_idx, anchor, MenuKind::Top(top));
            }
            (WM_LBUTTONDOWN, Hit::LanguageBtn) => {
                let anchor = self.windows[win_idx]
                    .chrome
                    .language_anchor(client(hwnd).right);
                self.queue_menu(win_idx, anchor, MenuKind::Language);
            }
            (WM_LBUTTONDOWN, Hit::FormatBtn) => self.action(win_idx, Action::Format),
            (WM_LBUTTONDOWN, Hit::ParseBadge) => self.jump_to_diagnostic(win_idx),
            (WM_LBUTTONDOWN, Hit::StatusInfo) => self.action(win_idx, Action::DocumentInfo),
            (WM_LBUTTONDOWN, Hit::StatusEncoding | Hit::StatusEol | Hit::StatusZoom) => {
                let y_anchor = (client(hwnd).bottom - self.windows[win_idx].chrome.bottom()).max(0);
                let kind = match hit {
                    Hit::StatusEncoding => MenuKind::Encoding,
                    Hit::StatusEol => MenuKind::Eol,
                    _ => MenuKind::Zoom,
                };
                self.queue_menu(win_idx, POINT { x, y: y_anchor }, kind);
            }
            (WM_LBUTTONDOWN, Hit::Update) if !self.installing_update => {
                self.action(win_idx, Action::InstallUpdate)
            }
            (WM_LBUTTONDOWN, Hit::Update) => {}
            (WM_LBUTTONDOWN, Hit::New) => self.action(win_idx, Action::New),
            (WM_LBUTTONDOWN, Hit::TabsOverflow) => {
                let window = &self.windows[win_idx];
                self.queue_menu(
                    win_idx,
                    POINT {
                        x: client(hwnd).right - window.chrome.scale(48),
                        y: window.chrome.top(),
                    },
                    MenuKind::TabsOverflow,
                );
            }
            (WM_LBUTTONDOWN, Hit::Close(tab)) | (WM_MBUTTONUP, Hit::Tab(tab) | Hit::Close(tab)) => {
                self.queue_close_tab(win_idx, tab)
            }
            (WM_LBUTTONDOWN, Hit::Tab(tab)) => {
                self.windows[win_idx].activate(tab);
                self.windows[win_idx].drag = Some((tab, POINT { x, y }));
                unsafe { SetCapture(hwnd) };
            }
            (WM_RBUTTONUP, Hit::Tab(tab) | Hit::Close(tab)) => {
                self.windows[win_idx].activate(tab);
                self.queue_menu(win_idx, POINT { x, y }, MenuKind::TabContext);
            }
            (WM_LBUTTONDOWN, Hit::PreviewDivider) => {
                self.windows[win_idx].split_divider.dragging = true;
                unsafe { SetCapture(hwnd) };
            }
            (WM_LBUTTONDOWN, Hit::None) => {
                let win = &self.windows[win_idx];
                if win.gutter_width > 0 && x < win.gutter_width {
                    let (editor_top, editor_h, _) = win.editor_vertical_bounds();
                    if y >= editor_top && y < editor_top + editor_h {
                        if let Some(tab) = win.left_tab() {
                            if !tab.is_read_only() {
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
                                    self.windows[win_idx].focus_pane(edit);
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
        win_idx: usize,
        hwnd: HWND,
        w: WPARAM,
        l: LPARAM,
    ) -> Option<LRESULT> {
        let id = w as u16 as u32;
        let code = (w >> 16) as u16 as u32;
        match id {
            FIND_BUTTON if self.windows[win_idx].panel() == Panel::GoTo => self.go_to(win_idx),
            FIND_BUTTON => self.find(win_idx, true),
            FIND_ALL_BUTTON => self.find_all(win_idx),
            CLEAR_FIND_BUTTON => self.windows[win_idx].clear_search_inputs(),
            REPLACE_BUTTON => self.replace_query(win_idx, false),
            REPLACE_ALL_BUTTON => self.replace_query(win_idx, true),
            HIDE_PANEL => self.windows[win_idx].show_panel(Panel::Hidden),
            REFRESH_RESULTS_BUTTON => self.refresh_active_results(win_idx),
            HIDE_RESULTS_BUTTON => {
                self.windows[win_idx].clear_active_results();
                self.windows[win_idx].focus_editor();
            }
            // Moving through the list with the keyboard stays there until Enter.
            RESULTS_LIST
                if code == LBN_DBLCLK || (code == LBN_SELCHANGE && !self.keyboard_used) =>
            {
                self.jump_to_result(win_idx);
            }
            MATCH_CASE_BUTTON | WHOLE_WORD_BUTTON | REGEX_BUTTON | MULTILINE_BUTTON => {
                let c = &self.windows[win_idx].controls;
                let (ctrl, kind) = match id {
                    MATCH_CASE_BUTTON => (c.match_case, SearchOptionKind::MatchCase),
                    WHOLE_WORD_BUTTON => (c.whole_word, SearchOptionKind::WholeWord),
                    REGEX_BUTTON => (c.regex, SearchOptionKind::Regex),
                    _ => (c.multiline, SearchOptionKind::Multiline),
                };
                let checked = message(ctrl, BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
                self.set_search_option(win_idx, kind, checked, false);
            }
            QUERY_EDIT | REPLACE_EDIT if code == EN_CHANGE => {
                if !self.windows[win_idx].syncing_search_ui {
                    self.sync_search_input_change(win_idx, l as HWND, id == QUERY_EDIT);
                }
            }
            _ if code == EN_VSCROLL
                && self.windows[win_idx]
                    .left_tab()
                    .is_some_and(|tab| tab.edit as isize == l) =>
            {
                let win = &self.windows[win_idx];
                if win.gutter_width > 0 {
                    let (editor_top, editor_h, _) = win.editor_vertical_bounds();
                    win.chrome
                        .invalidate_gutter(hwnd, win.gutter_width, editor_top, editor_h);
                }
                if editor::zoom(win.active_edit()).is_some_and(|z| z != win.zoom) {
                    let c = client(hwnd);
                    win.chrome.invalidate_status(hwnd, c.right, c.bottom);
                }
                win.sync_preview_scroll();
            }
            _ if code == EN_CHANGE => {
                self.on_editor_changed(win_idx, l as HWND);
            }
            _ => {}
        }
        Some(0)
    }

    pub(super) fn on_notify(&mut self, win_idx: usize, hwnd: HWND, l: LPARAM) {
        let header = unsafe { &*(l as *const NMHDR) };
        if header.code == editor::SEL_CHANGE {
            let win = &self.windows[win_idx];
            let c = client(hwnd);
            win.chrome.invalidate_status(hwnd, c.right, c.bottom);
            if win.gutter_width > 0 {
                let (editor_top, editor_h, _) = win.editor_vertical_bounds();
                win.chrome
                    .invalidate_gutter(hwnd, win.gutter_width, editor_top, editor_h);
            }
            win.sync_preview_scroll();
            unsafe { SetTimer(hwnd, SEL_OVERLAY_TIMER, SEL_OVERLAY_DEBOUNCE_MS, None) };
        } else if header.code == editor::EN_LINK
            && !self.windows[win_idx].preview.is_null()
            && header.hwndFrom == self.windows[win_idx].preview
        {
            let link = unsafe { &*(l as *const editor::EnLink) };
            let msg = link.msg;
            let range = link.range;
            if msg == WM_LBUTTONUP {
                let url = self.windows[win_idx]
                    .preview_cache
                    .rendered
                    .link_at(range.start.max(0) as u32)
                    .map(str::to_owned);
                if let Some(url) = url {
                    self.open_preview_link(win_idx, &url);
                }
            }
        }
    }

    pub(super) fn on_context_menu(
        &mut self,
        win_idx: usize,
        hwnd: HWND,
        w: WPARAM,
        x: i32,
        y: i32,
    ) -> Option<LRESULT> {
        let target = w as HWND;
        let window = &mut self.windows[win_idx];
        window.focus_pane(target);
        let kind = if window.selected().is_some() && window.active_edit() == target {
            MenuKind::EditorContext
        } else if window.right_pane_shown && !window.preview.is_null() && window.preview == target {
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
        self.queue_menu(win_idx, pt, kind);
        Some(0)
    }

    pub(super) fn on_drop_files(&mut self, win_idx: usize, w: WPARAM) {
        let drop = w as HDROP;
        let paths = unsafe {
            let count = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
            let paths = (0..count)
                .filter_map(|file_idx| {
                    let size = DragQueryFileW(drop, file_idx, null_mut(), 0);
                    let mut buffer = vec![0; size as usize + 1];
                    let read = DragQueryFileW(drop, file_idx, buffer.as_mut_ptr(), size + 1);
                    (read != 0)
                        .then(|| PathBuf::from(OsString::from_wide(&buffer[..read as usize])))
                })
                .collect();
            DragFinish(drop);
            paths
        };
        self.open_paths(win_idx, paths);
    }
}

impl App {
    fn on_timer(&mut self, win_idx: usize, hwnd: HWND, timer_id: WPARAM) {
        match timer_id {
            VALIDATE_TIMER => {
                let window = &self.windows[win_idx];
                self.run_validation(win_idx, window.stale_pane().unwrap_or(window.active));
            }
            PREVIEW_TIMER => {
                unsafe { KillTimer(hwnd, PREVIEW_TIMER) };
                self.windows[win_idx].update_preview(false);
            }
            PROGRESS_TIMER => {
                self.windows[win_idx].stop_progress_timer_if_idle();
                refresh(hwnd);
            }
            AUTOSAVE_TIMER => {
                unsafe { KillTimer(hwnd, AUTOSAVE_TIMER) };
                self.autosave(win_idx);
            }
            SEARCH_TIMER => {
                unsafe { KillTimer(hwnd, SEARCH_TIMER) };
                self.live_search(win_idx);
            }
            TOAST_TIMER => self.windows[win_idx].hide_toast(),
            HIBERNATE_TIMER => self.hibernate_idle_tabs(win_idx),
            FOLLOW_TIMER => self.poll_followed(win_idx),
            COMPARE_TIMER => {
                self.update_comparison(win_idx);
            }
            SEL_OVERLAY_TIMER => {
                unsafe { KillTimer(hwnd, SEL_OVERLAY_TIMER) };
                let window = &self.windows[win_idx];
                if let Some(tab) = window.selected() {
                    editor::refresh_selection_overlays(
                        window.active_edit(),
                        tab.language != Language::Plain,
                    );
                }
            }
            _ => {}
        }
    }

    pub(super) fn window_message(
        &mut self,
        win_idx: usize,
        msg: u32,
        w: WPARAM,
        l: LPARAM,
    ) -> Option<LRESULT> {
        let hwnd = self.windows[win_idx].hwnd;
        let x = l as i16 as i32;
        let y = (l >> 16) as i16 as i32;
        match msg {
            WM_PAINT => {
                let update_label = self.update_label();
                let updating = self.installing_update;
                let prev_rail = self.windows[win_idx].chrome.edge_rail_width(hwnd);
                let snap = self.windows[win_idx].paint(update_label.as_deref(), updating);
                if self.windows[win_idx].chrome.edge_rail_width(hwnd) != prev_rail {
                    self.windows[win_idx].layout();
                }
                // Ctrl+wheel zooms inside RichEdit and is noticed while painting.
                self.take_view_prefs(win_idx);
                self.describe_if_wanted(win_idx, &snap);
            }
            accessibility::PRESSED => self.press_element(win_idx, w as u64),
            WM_ERASEBKGND => return Some(1),
            WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
                if msg == WM_SYSCOLORCHANGE {
                    // Windows tells top-level windows only; Rich Edit needs it for selections.
                    let window = &self.windows[win_idx];
                    for edit in window
                        .editors()
                        .chain((!window.preview.is_null()).then_some(window.preview))
                    {
                        message(edit, msg, 0, 0);
                    }
                }
                self.refresh_system_theme();
            }
            WM_CTLCOLOREDIT => {
                let hdc = w as HDC;
                let p = Palette::for_theme(self.windows[win_idx].dark);
                unsafe {
                    SetBkColor(hdc, p.input_bg);
                    SetTextColor(hdc, p.ink);
                }
                return Some(self.windows[win_idx].brushes.input as LRESULT);
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLORLISTBOX => {
                let hdc = w as HDC;
                let p = Palette::for_theme(self.windows[win_idx].dark);
                let text_color = if l as HWND == self.windows[win_idx].controls.panel_hint {
                    p.muted
                } else {
                    p.ink
                };
                unsafe {
                    SetBkColor(hdc, p.paper);
                    SetTextColor(hdc, text_color);
                }
                return Some(self.windows[win_idx].brushes.paper as LRESULT);
            }
            WM_SIZE => {
                self.windows[win_idx].layout();
                self.windows[win_idx].schedule_preview_update();
            }
            WM_DPICHANGED => {
                self.change_dpi(win_idx, w as u16 as u32, unsafe { &*(l as *const RECT) })
            }
            WM_TIMER => self.on_timer(win_idx, hwnd, w),
            WM_ACTIVATE if (w as u16) as u32 != WA_INACTIVE => {
                self.last_active_window = Some(self.windows[win_idx].id);
                self.check_active_tab_external_change(win_idx);
            }
            WM_ACTIVATE => {
                let window = &mut self.windows[win_idx];
                if std::mem::take(&mut window.chord_pending) {
                    window.notice.clear();
                    let c = client(hwnd);
                    window.chrome.invalidate_status(hwnd, c.right, c.bottom);
                }
            }
            msg if msg == editor::WM_APP_CLIPBOARD_FAILED => {
                let window = &mut self.windows[win_idx];
                window.notice = "Clipboard busy — text was not cut.".into();
                let c = client(hwnd);
                window.chrome.invalidate_status(hwnd, c.right, c.bottom);
            }
            WM_SETFOCUS => {
                self.last_active_window = Some(self.windows[win_idx].id);
                self.windows[win_idx].focus_editor();
            }
            WM_CLOSE => self.queue_close_window(win_idx),
            WM_DESTROY => {
                let window = &mut self.windows[win_idx];
                window.hide_toast();
                window.cancel_pending();
            }
            WM_NCDESTROY => {
                let mut window = self.windows.remove(win_idx);
                window.chrome.clear_edge_ticks(hwnd);
                window.hwnd = null_mut();
                if self.windows.is_empty() {
                    unsafe { PostQuitMessage(0) };
                }
            }
            WM_CAPTURECHANGED => {
                self.windows[win_idx].drag = None;
                self.windows[win_idx].split_divider.dragging = false;
            }
            WM_MOUSEMOVE => return self.on_mouse_move(win_idx, hwnd, x, y),
            WM_MOUSELEAVE => {
                let window = &mut self.windows[win_idx];
                window.tracking_mouse = false;
                if window.hover != Hit::None {
                    window.hover = Hit::None;
                    refresh(hwnd);
                }
            }
            WM_SETCURSOR if (l as u16 as u32) == HTCLIENT => return self.on_set_cursor(win_idx),
            WM_LBUTTONDBLCLK => match self.hit_window(win_idx, x, y) {
                Hit::PreviewDivider => {
                    let window = &mut self.windows[win_idx];
                    window.split_divider.ratio = 0.5;
                    window.layout();
                    window.update_preview(false);
                }
                // Repeatable buttons take the second click of a quick pair as one more click.
                // Menus and one-time answers do not: a double-click there is a single request.
                Hit::New
                | Hit::Tab(_)
                | Hit::Close(_)
                | Hit::ViewPrev
                | Hit::ViewNext
                | Hit::ViewPretty
                | Hit::ViewWrap => return self.window_message(win_idx, WM_LBUTTONDOWN, w, l),
                _ => {}
            },
            WM_LBUTTONUP => {
                if self.windows[win_idx].split_divider.dragging {
                    self.windows[win_idx].split_divider.dragging = false;
                    unsafe { ReleaseCapture() };
                    self.windows[win_idx].cancel_preview_update();
                    self.windows[win_idx].update_preview(false);
                } else {
                    self.drop_tab(win_idx, x, y);
                }
            }
            WM_LBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONUP => {
                return self.on_button(win_idx, hwnd, msg, x, y);
            }
            WM_COMMAND => return self.on_command(win_idx, hwnd, w, l),
            WM_NOTIFY if l != 0 => self.on_notify(win_idx, hwnd, l),
            WM_CONTEXTMENU => return self.on_context_menu(win_idx, hwnd, w, x, y),
            WM_DROPFILES => self.on_drop_files(win_idx, w),
            _ => return None,
        }
        Some(0)
    }
}

pub(super) unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    if msg == WM_COMMAND
        && ((w >> 16) as u16 as u32) == EN_CHANGE
        && EN_CHANGE_PROBE.get() == Some(l as HWND)
    {
        EN_CHANGE_HIT.set(true);
        return 0;
    }
    if msg == WM_QUERYENDSESSION || msg == WM_ENDSESSION {
        return end_session_message(hwnd, msg, w);
    }
    match msg {
        WM_GETOBJECT => {
            let describe = || with_app(|app| Some(app.describe(app.index(hwnd)?))).flatten();
            if let Some(result) = accessibility::answer(hwnd, w, l, describe) {
                return result;
            }
        }
        accessibility::TELL => {
            accessibility::tell(hwnd);
            return 0;
        }
        WM_DESTROY => accessibility::forget(hwnd),
        _ => {}
    }
    if msg == WM_GETMINMAXINFO && l != 0 {
        let info = unsafe { &mut *(l as *mut MINMAXINFO) };
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        info.ptMinTrackSize.x = chrome::scale_dpi(600, dpi);
        info.ptMinTrackSize.y = chrome::scale_dpi(340, dpi);
        return 0;
    }
    with_app(|app| {
        app.index(hwnd)
            .and_then(|index| app.window_message(index, msg, w, l))
    })
    .flatten()
    .unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, w, l) })
}
