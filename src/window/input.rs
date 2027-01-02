//! Keyboard shortcuts, banner keyboard navigation, Go To Line/Offset, navigation history, and date/time insertion.

use super::*;

pub(super) const MAX_NAV_HISTORY: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct NavLocation {
    pub(super) tab_id: u64,
    pub(super) offset: i32,
}

#[derive(Default)]
pub(super) struct NavHistory {
    pub(super) back: VecDeque<NavLocation>,
    pub(super) forward: Vec<NavLocation>,
    pub(super) last_edit: Option<NavLocation>,
}

impl NavHistory {
    pub(super) fn record_jump(&mut self, loc: NavLocation) {
        if self.back.back() == Some(&loc) {
            return;
        }
        if self.back.len() >= MAX_NAV_HISTORY {
            self.back.pop_front();
        }
        self.back.push_back(loc);
        self.forward.clear();
    }

    pub(super) fn record_edit(&mut self, loc: NavLocation) {
        self.last_edit = Some(loc);
    }
}

pub(super) fn parse_line_column(raw: &str) -> Option<(u64, Option<u64>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((line_part, col_part)) = trimmed.split_once(':') {
        let line = line_part.trim().parse::<u64>().ok()?;
        let col_str = col_part.trim();
        let col = if col_str.is_empty() {
            None
        } else {
            Some(col_str.parse::<u64>().ok()?)
        };
        Some((line, col))
    } else {
        Some((trimmed.parse::<u64>().ok()?, None))
    }
}

pub(super) fn parse_large_jump(raw: &str, total: u64) -> Option<u64> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if let Some(pct_str) = s.strip_suffix('%') {
        let pct = pct_str.trim().parse::<f64>().ok()?;
        if !(0.0..=100.0).contains(&pct) {
            return None;
        }
        return Some(((pct / 100.0) * total as f64).round() as u64);
    }
    for (suffix, mult) in [
        ("gib", 1024.0 * 1024.0 * 1024.0),
        ("gb", 1024.0 * 1024.0 * 1024.0),
        ("mib", 1024.0 * 1024.0),
        ("mb", 1024.0 * 1024.0),
        ("kib", 1024.0),
        ("kb", 1024.0),
        ("b", 1.0),
    ] {
        if let Some(num_str) = s.strip_suffix(suffix) {
            let val = num_str.trim().parse::<f64>().ok()?;
            if val < 0.0 || !val.is_finite() {
                return None;
            }
            return Some((val * mult).round() as u64);
        }
    }
    s.replace([',', '_'], "").parse::<u64>().ok()
}

pub(super) fn format_local_datetime() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let utc_100ns =
        (dur.as_secs() + 11_644_473_600) * 10_000_000 + (dur.subsec_nanos() as u64 / 100);
    let utc_ft = FILETIME {
        dwLowDateTime: utc_100ns as u32,
        dwHighDateTime: (utc_100ns >> 32) as u32,
    };
    let mut local_ft: FILETIME = unsafe { zeroed() };
    let ok = unsafe { FileTimeToLocalFileTime(&utc_ft, &mut local_ft) != 0 };
    let local_100ns = if ok {
        ((local_ft.dwHighDateTime as u64) << 32) | (local_ft.dwLowDateTime as u64)
    } else {
        utc_100ns
    };
    format_filetime_100ns(local_100ns)
}

fn in_results_controls(controls: &Controls, target: HWND) -> bool {
    target == controls.results_list
        || target == controls.results_refresh
        || target == controls.results_close
        || target == controls.results_header
}

#[allow(clippy::too_many_arguments)]
fn scope_matches(
    scope: Scope,
    in_panel: bool,
    in_panel_input: bool,
    in_results: bool,
    in_preview: bool,
    viewing: bool,
    one_cursor: impl FnOnce() -> bool,
    selected_multiline: impl FnOnce() -> bool,
) -> bool {
    match scope {
        Scope::Anywhere => true,
        Scope::OutsideInputs => !in_panel_input && !in_results && !in_preview,
        Scope::OutsidePanel => !in_panel && !in_results && !in_preview,
        Scope::Preview => in_preview,
        Scope::Paged => viewing,
        Scope::NotPaged => !viewing,
        Scope::OneCursor => !in_results && !in_preview && one_cursor(),
        Scope::SelectedLines => !in_results && !in_preview && one_cursor() && selected_multiline(),
        Scope::Native => false,
    }
}

impl App {
    pub(super) fn go_to(&mut self, win_idx: usize) {
        let wrap = self.windows[win_idx].wrap;
        let hwnd = self.windows[win_idx].hwnd;
        let query = ui_text(self.windows[win_idx].controls.query);
        let edit = self.windows[win_idx].active_edit();
        let Some(tab) = self.windows[win_idx].selected_mut() else {
            return;
        };
        if let Mode::View { total, .. } = tab.mode {
            let Some(offset) = parse_large_jump(&query, total) else {
                self.windows[win_idx].notice =
                    "Enter a byte offset, % (e.g. 25%), or size (e.g. 100MB)".into();
                refresh(hwnd);
                return;
            };
            let active = self.windows[win_idx].active;
            self.open_page(win_idx, active, offset, PageThen::GoTo);
            return;
        } else {
            let Some((line_val, col_val)) = parse_line_column(&query) else {
                self.windows[win_idx].notice = "Enter a line number (e.g. 42 or 42:10)".into();
                refresh(hwnd);
                return;
            };
            if line_val == 0 {
                self.windows[win_idx].notice = "Line numbers start at 1".into();
                refresh(hwnd);
                return;
            }
            if matches!(col_val, Some(0)) {
                self.windows[win_idx].notice = "Column numbers start at 1".into();
                refresh(hwnd);
                return;
            }
            if let Ok(line) = i32::try_from(line_val) {
                let Some(line_start) = editor::line_offset(edit, wrap, line) else {
                    self.windows[win_idx].notice = "Line is outside the document".into();
                    refresh(hwnd);
                    return;
                };
                let target = if let Some(col_val) = col_val {
                    let line_end = editor::line_offset(edit, wrap, line + 1)
                        .map_or_else(|| editor::length(edit), |next| (next - 1).max(line_start));
                    let col_off = i32::try_from(col_val - 1).unwrap_or(i32::MAX);
                    line_start.saturating_add(col_off).min(line_end)
                } else {
                    line_start
                };
                let cur_loc = NavLocation {
                    tab_id: tab.id,
                    offset: editor::selection(edit).start,
                };
                self.nav_history.record_jump(cur_loc);
                editor::select(edit, target, target, true);
            } else {
                self.windows[win_idx].notice = "Line is outside the document".into();
                refresh(hwnd);
                return;
            }
        }
        self.windows[win_idx].show_panel(Panel::Hidden);
    }

    pub(super) fn record_nav_jump(&mut self, win_idx: usize) {
        let Some(window) = self.windows.get(win_idx) else {
            return;
        };
        if let Some(tab) = window.selected() {
            if !tab.is_read_only() {
                self.nav_history.record_jump(NavLocation {
                    tab_id: tab.id,
                    offset: editor::selection(window.active_edit()).start,
                });
            }
        }
    }

    pub(super) fn jump_to_nav_location(&mut self, loc: NavLocation) -> bool {
        let Some((w_idx, t_idx)) = self.find_tab(loc.tab_id) else {
            return false;
        };
        let hwnd = self.windows[w_idx].hwnd;
        self.windows[w_idx].activate(t_idx);
        if !self.windows[w_idx].tabs[t_idx].is_read_only() {
            let edit = self.windows[w_idx].active_edit();
            let clamped = loc.offset.clamp(0, editor::length(edit));
            editor::select(edit, clamped, clamped, true);
            unsafe { SetFocus(edit) };
        }
        unsafe { SetForegroundWindow(hwnd) };
        true
    }

    pub(super) fn navigate_history(&mut self, win_idx: usize, forward: bool) {
        let current = self.windows.get(win_idx).and_then(|w| {
            let tab = w.selected().filter(|tab| !tab.is_read_only())?;
            Some(NavLocation {
                tab_id: tab.id,
                offset: editor::selection(w.active_edit()).start,
            })
        });
        loop {
            let next = if forward {
                self.nav_history.forward.pop()
            } else {
                self.nav_history.back.pop_back()
            };
            let Some(target) = next else {
                if let Some(win) = self.windows.get_mut(win_idx) {
                    win.notice = if forward {
                        "No forward navigation history".into()
                    } else {
                        "No back navigation history".into()
                    };
                    refresh(win.hwnd);
                }
                return;
            };
            if self.jump_to_nav_location(target) {
                if let Some(cur) = current {
                    if forward {
                        if self.nav_history.back.len() >= MAX_NAV_HISTORY {
                            self.nav_history.back.pop_front();
                        }
                        self.nav_history.back.push_back(cur);
                    } else {
                        self.nav_history.forward.push(cur);
                    }
                }
                return;
            }
        }
    }

    pub(super) fn go_to_last_edit(&mut self, win_idx: usize) {
        let Some(target) = self.nav_history.last_edit else {
            if let Some(win) = self.windows.get_mut(win_idx) {
                win.notice = "No recent edit position".into();
                refresh(win.hwnd);
            }
            return;
        };
        if self.find_tab(target.tab_id).is_none() {
            if let Some(win) = self.windows.get_mut(win_idx) {
                win.notice = "Last edited tab was closed".into();
                refresh(win.hwnd);
            }
            return;
        }
        self.record_nav_jump(win_idx);
        self.jump_to_nav_location(target);
    }

    pub(super) fn insert_date_time(&mut self, win_idx: usize) {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return;
        };
        let Some(tab) = window.selected() else {
            return;
        };
        if tab.is_read_only() {
            return;
        }
        let stamp = format_local_datetime();
        let edit = window.active_edit();
        if editor::length(edit).max(0) as usize + stamp.encode_utf16().count() > editor::EDIT_LIMIT
        {
            let hwnd = window.hwnd;
            self.push_alert(
                hwnd,
                "Inserting date/time would exceed Lightpad's editable buffer limit.",
            );
            return;
        }
        editor::replace(edit, &stamp);
        window.notice = format!("Inserted {stamp}");
        self.text_changed(win_idx, edit);
    }

    /// F6 moves the keys to the banner's buttons and back. Returns whether the key was used.
    pub(super) fn banner_shortcut(&mut self, win_idx: usize, key: u16, shift: bool) -> bool {
        let window = &mut self.windows[win_idx];
        if window.banner.focus.is_none() && key != VK_F6 {
            return false;
        }
        let hits = window.banner_hits();
        let at = window
            .banner
            .focus
            .and_then(|hit| hits.iter().position(|&h| h == hit));
        if window.banner.focus.is_some() && at.is_none() && matches!(key, VK_RETURN | VK_SPACE) {
            // The button went away just before it was pressed; the text must not get the key.
            window.banner.focus = None;
            window.banner.key = Some(key);
            return true;
        }
        let count = hits.len();
        let next = match (at, key) {
            (None, VK_F6) if count > 0 => Some(if shift { count - 1 } else { 0 }),
            (Some(at), VK_LEFT) => Some((at + count - 1) % count),
            (Some(at), VK_TAB) if shift => Some((at + count - 1) % count),
            (Some(at), VK_RIGHT | VK_TAB) => Some((at + 1) % count),
            (Some(at), VK_RETURN | VK_SPACE) => {
                let hit = hits[at];
                // The paged viewer's switches can be pressed again. The others are done with,
                // and what is left of a long key press must not reach the text.
                window.banner.key = Some(key);
                window.banner.focus = matches!(
                    hit,
                    Hit::ViewPrev | Hit::ViewNext | Hit::ViewPretty | Hit::ViewWrap
                )
                .then_some(hit);
                self.press_banner_button(win_idx, hit);
                return true;
            }
            (Some(_), VK_SHIFT | VK_LSHIFT | VK_RSHIFT) => return false,
            _ => None,
        };
        if window.banner.focus.is_none() && next.is_none() {
            return false;
        }
        window.banner.focus = next.map(|next| hits[next]);
        refresh(window.hwnd);
        next.is_some() || (at.is_some() && matches!(key, VK_F6 | VK_ESCAPE))
    }

    pub(super) fn shortcut(&mut self, msg: &MSG) -> bool {
        if matches!(
            msg.message,
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_MBUTTONDOWN
        ) {
            self.clear_keyboard_modes();
        }
        if msg.message != WM_KEYDOWN && msg.message != WM_SYSKEYDOWN {
            return false;
        }
        let hwnd = unsafe { GetAncestor(msg.hwnd, GA_ROOT) };
        let Some(index) = self.index(hwnd) else {
            return false;
        };
        let (control, shift, alt) = (
            editor::key_down(VK_CONTROL),
            editor::key_down(VK_SHIFT),
            editor::key_down(VK_MENU),
        );
        let key = msg.wParam as u16;
        let pressed = Key {
            chord: false,
            ctrl: control,
            shift,
            alt,
            vk: key,
        };
        self.keyboard_used = true;
        let window = &mut self.windows[index];
        if (msg.lParam & (1 << 30) != 0) && window.banner.key == Some(key) {
            return true;
        }
        window.banner.key = None;
        window.focus_pane(msg.hwnd);
        let in_panel_input = window.controls.is_text_input(msg.hwnd);
        let in_panel = window.controls.contains(msg.hwnd);
        let in_results = in_results_controls(&window.controls, msg.hwnd);
        let in_preview = window.right_pane_shown && msg.hwnd == window.preview;

        if window.chord_pending {
            return self.shortcut_chord(index, pressed);
        }
        if editor::is_altgr_text(
            control,
            alt,
            editor::key_down(VK_RMENU),
            control && alt && editor::ctrl_alt_types_text(key),
        ) {
            return false;
        }
        let plain = !control && !alt;
        if (plain || self.windows[index].banner.focus.is_some())
            && self.banner_shortcut(index, if plain { key } else { 0 }, shift)
        {
            return true;
        }
        if control && !shift && !alt && key == VK_K && !in_panel_input {
            let window = &mut self.windows[index];
            window.chord_pending = true;
            window.notice = commands::CHORD_HINT.into();
            refresh(window.hwnd);
            return true;
        }
        if self.shortcut_panel_and_results(
            index,
            msg.hwnd,
            key,
            control,
            shift,
            alt,
            in_panel,
            in_panel_input,
        ) {
            return true;
        }
        if self.shortcut_navigation_and_menus(
            index,
            key,
            control,
            shift,
            alt,
            in_panel || in_results || in_preview,
        ) {
            return true;
        }
        self.shortcut_command_table(
            index,
            msg.hwnd,
            pressed,
            in_panel,
            in_panel_input,
            in_results,
            in_preview,
        )
    }

    fn clear_keyboard_modes(&mut self) {
        self.keyboard_used = false;
        for window in &mut self.windows {
            let mut changed = window.banner.focus.take().is_some();
            if std::mem::take(&mut window.chord_pending) {
                window.notice.clear();
                changed = true;
            }
            if changed {
                refresh(window.hwnd);
            }
        }
    }

    fn shortcut_chord(&mut self, win_idx: usize, mut pressed: Key) -> bool {
        if matches!(
            pressed.vk,
            VK_CONTROL
                | VK_SHIFT
                | VK_MENU
                | VK_LCONTROL
                | VK_RCONTROL
                | VK_LSHIFT
                | VK_RSHIFT
                | VK_LMENU
                | VK_RMENU
        ) {
            return false;
        }
        let window = &mut self.windows[win_idx];
        window.chord_pending = false;
        window.notice.clear();
        pressed.chord = true;
        match commands::for_key(pressed, |scope| scope == Scope::Anywhere) {
            Some(action) => self.action(win_idx, action),
            None => refresh(window.hwnd),
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn shortcut_panel_and_results(
        &mut self,
        win_idx: usize,
        target: HWND,
        key: u16,
        control: bool,
        shift: bool,
        alt: bool,
        in_panel: bool,
        in_panel_input: bool,
    ) -> bool {
        let window = &mut self.windows[win_idx];
        if key == VK_ESCAPE {
            if !in_panel && target == window.active_edit() && editor::cursor_count(target) > 1 {
                return false;
            }
            if window.panel() != Panel::Hidden {
                window.show_panel(Panel::Hidden);
                return true;
            }
            if window.active_results().is_some() {
                window.clear_active_results();
                window.focus_editor();
                return true;
            }
            let busy = window.pending > 0 || window.selected().is_some_and(Tab::is_paged_searching);
            if busy {
                self.cancel_active_operation(win_idx);
                return true;
            }
        }
        if control
            && !shift
            && !alt
            && (key == b'C' as u16 || key == VK_INSERT)
            && target == window.controls.results_list
        {
            self.copy_selected_result(win_idx);
            return true;
        }
        if key == VK_RETURN {
            if target == window.controls.results_list {
                self.jump_to_result(win_idx);
                return true;
            }
            if target == window.controls.results_refresh {
                self.refresh_active_results(win_idx);
                return true;
            }
            if target == window.controls.results_close {
                window.clear_active_results();
                window.focus_editor();
                return true;
            }
        }
        if key == VK_TAB && !control && !alt {
            let order = window.tab_order();
            if let Some(pos) = order.iter().position(|&h| h == target) {
                let next = if shift {
                    (pos + order.len() - 1) % order.len()
                } else {
                    (pos + 1) % order.len()
                };
                unsafe { SetFocus(order[next]) };
                if window.controls.is_text_input(order[next]) {
                    message(order[next], EM_SETSEL, 0, -1);
                } else if order[next] == window.controls.results_list
                    && message(order[next], LB_GETCURSEL, 0, 0) < 0
                {
                    message(order[next], LB_SETCURSEL, 0, 0);
                }
                return true;
            }
        }
        if control && !shift && !alt && key == b'A' as u16 && in_panel_input {
            message(target, EM_SETSEL, 0, -1);
            return true;
        }
        if in_panel_input
            && !control
            && !shift
            && matches!(key, VK_UP | VK_DOWN)
            && matches!(window.panel(), Panel::Find | Panel::Replace)
            && self.shortcut_panel_history(win_idx, target, key, alt)
        {
            return true;
        }
        if key == VK_RETURN && in_panel {
            self.shortcut_panel_return(win_idx, target, control, shift, alt, in_panel_input);
            return true;
        }
        false
    }

    fn shortcut_panel_history(
        &mut self,
        win_idx: usize,
        target: HWND,
        key: u16,
        alt: bool,
    ) -> bool {
        let window = &self.windows[win_idx];
        let is_query = target == window.controls.query;
        let is_replace = target == window.controls.replacement;
        if !is_query && !is_replace {
            return false;
        }
        let current = search::normalize_newlines(&ui_text(target));
        let multiline_nav = !alt && window.multiline_search() && current.contains('\n');
        let allow_recall = if !multiline_nav {
            true
        } else {
            let sel = message(target, EM_GETSEL, 0, 0) as u32;
            let caret = (sel & 0xffff) as usize;
            let line = message(target, EM_LINEFROMCHAR, caret, 0).max(0);
            let count = message(target, EM_GETLINECOUNT, 0, 0).max(1);
            if key == VK_UP {
                line == 0
            } else {
                line + 1 >= count
            }
        };
        if !allow_recall {
            return false;
        }
        let recalled = if is_query {
            self.find_history.step(&current, key == VK_UP)
        } else {
            self.replace_history.step(&current, key == VK_UP)
        };
        if let Some(text) = recalled {
            let win = &mut self.windows[win_idx];
            win.syncing_search_ui = true;
            unsafe {
                SetWindowTextW(target, wide(search::to_crlf(&text)).as_ptr());
            }
            if let Some(tab) = win.selected_mut() {
                if is_query {
                    tab.search.query = text.clone();
                } else {
                    tab.search.replacement = text.clone();
                }
            }
            let end_pos = if text.contains('\n') {
                0
            } else {
                text.encode_utf16().count()
            };
            message(target, EM_SETSEL, end_pos, end_pos as isize);
            win.syncing_search_ui = false;
            if is_query {
                self.live_search(win_idx);
            }
        }
        true
    }

    fn shortcut_panel_return(
        &mut self,
        win_idx: usize,
        target: HWND,
        control: bool,
        shift: bool,
        alt: bool,
        in_panel_input: bool,
    ) {
        let window = &mut self.windows[win_idx];
        if control
            && !alt
            && in_panel_input
            && matches!(window.panel(), Panel::Find | Panel::Replace)
        {
            let is_query = target == window.controls.query;
            message(target, EM_REPLACESEL, 1, w!("\r\n") as isize);
            self.sync_search_input_change(win_idx, target, is_query);
            return;
        }
        if target == window.controls.hide {
            window.show_panel(Panel::Hidden);
        } else if target == window.controls.clear_query {
            window.clear_search_inputs();
        } else if target == window.controls.find_all {
            self.find_all(win_idx);
        } else if target == window.controls.replace {
            self.replace_query(win_idx, false);
        } else if target == window.controls.all {
            self.replace_query(win_idx, true);
        } else if target == window.controls.match_case {
            self.toggle_search_option(win_idx, SearchOptionKind::MatchCase, false);
        } else if target == window.controls.whole_word {
            self.toggle_search_option(win_idx, SearchOptionKind::WholeWord, false);
        } else if target == window.controls.regex {
            self.toggle_search_option(win_idx, SearchOptionKind::Regex, false);
        } else if target == window.controls.multiline {
            self.toggle_search_option(win_idx, SearchOptionKind::Multiline, false);
        } else {
            match window.panel() {
                Panel::GoTo => self.go_to(win_idx),
                Panel::Replace if target == window.controls.replacement => {
                    self.replace_query(win_idx, false)
                }
                _ => self.find(win_idx, !shift),
            }
        }
    }

    fn shortcut_navigation_and_menus(
        &mut self,
        win_idx: usize,
        key: u16,
        control: bool,
        shift: bool,
        alt: bool,
        in_panel: bool,
    ) -> bool {
        let window = &mut self.windows[win_idx];
        if control && !alt && key == VK_TAB && !window.tabs.is_empty() {
            let count = window.tabs.len();
            let next = (window.active + if shift { count - 1 } else { 1 }) % count;
            window.activate(next);
            return true;
        }
        if control && !alt && (b'1' as u16..=b'9' as u16).contains(&key) {
            let tab = if key == b'9' as u16 {
                window.tabs.len().saturating_sub(1)
            } else {
                (key - b'1' as u16) as usize
            };
            window.activate(tab);
            return true;
        }
        if !control && !shift && alt {
            let top = match key {
                VK_F => Some(TopMenu::File),
                VK_E => Some(TopMenu::Edit),
                VK_S => Some(TopMenu::Search),
                VK_O => Some(TopMenu::Format),
                VK_V => Some(TopMenu::View),
                VK_T => Some(TopMenu::Tabs),
                VK_H => Some(TopMenu::Help),
                _ => None,
            };
            if let Some(menu) = top {
                let anchor = window.chrome.menu_anchor(menu);
                self.queue_menu(win_idx, anchor, MenuKind::Top(menu));
                return true;
            }
        }
        if !in_panel
            && !control
            && shift
            && alt
            && matches!(key, VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT)
        {
            let edit = window.active_edit();
            if let Some(tab) = window.selected() {
                if !tab.is_read_only() && (key != VK_DOWN || editor::has_box_selection(edit)) {
                    let count = editor::box_select_step(edit, key);
                    if count > 1 {
                        self.windows[win_idx].notice =
                            format!("Column selection ({count} lines) — Esc to exit");
                        refresh(self.windows[win_idx].hwnd);
                    }
                    return true;
                }
            }
        }
        if key == VK_F10 && !control && !shift && !alt {
            let anchor = window.chrome.menu_anchor(TopMenu::File);
            self.queue_menu(win_idx, anchor, MenuKind::Top(TopMenu::File));
            return true;
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    fn shortcut_command_table(
        &mut self,
        win_idx: usize,
        _target: HWND,
        pressed: Key,
        in_panel: bool,
        in_panel_input: bool,
        in_results: bool,
        in_preview: bool,
    ) -> bool {
        let window = &self.windows[win_idx];
        let viewing = window.selected().is_some_and(Tab::is_read_only);
        let one_cursor = || {
            !in_panel
                && !viewing
                && !window.tabs.is_empty()
                && editor::cursor_count(window.active_edit()) <= 1
        };
        let action = commands::for_key(pressed, |scope| {
            scope_matches(
                scope,
                in_panel,
                in_panel_input,
                in_results,
                in_preview,
                viewing,
                one_cursor,
                || editor::selected_text(window.active_edit()).contains('\n'),
            )
        });
        let Some(action) = action else {
            return false;
        };
        self.action(win_idx, action);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_matches_blocks_editor_actions_from_preview_and_results() {
        // Focus in editor: editor scopes allowed, Preview scope blocked.
        assert!(scope_matches(
            Scope::OutsideInputs,
            false,
            false,
            false,
            false,
            false,
            || true,
            || true,
        ));
        assert!(scope_matches(
            Scope::OutsidePanel,
            false,
            false,
            false,
            false,
            false,
            || true,
            || true,
        ));
        assert!(!scope_matches(
            Scope::Preview,
            false,
            false,
            false,
            false,
            false,
            || true,
            || true,
        ));

        // Focus in Markdown preview: only Anywhere and Preview match.
        assert!(scope_matches(
            Scope::Anywhere,
            false,
            false,
            false,
            true,
            false,
            || true,
            || true,
        ));
        assert!(scope_matches(
            Scope::Preview,
            false,
            false,
            false,
            true,
            false,
            || true,
            || true,
        ));
        assert!(!scope_matches(
            Scope::OutsideInputs,
            false,
            false,
            false,
            true,
            false,
            || true,
            || true,
        ));
        assert!(!scope_matches(
            Scope::OutsidePanel,
            false,
            false,
            false,
            true,
            false,
            || true,
            || true,
        ));
        assert!(!scope_matches(
            Scope::OneCursor,
            false,
            false,
            false,
            true,
            false,
            || true,
            || true,
        ));
        assert!(!scope_matches(
            Scope::SelectedLines,
            false,
            false,
            false,
            true,
            false,
            || true,
            || true,
        ));

        // Focus in Search Results: editor-editing scopes are blocked.
        assert!(!scope_matches(
            Scope::OutsideInputs,
            false,
            false,
            true,
            false,
            false,
            || true,
            || true,
        ));
        assert!(!scope_matches(
            Scope::OutsidePanel,
            false,
            false,
            true,
            false,
            false,
            || true,
            || true,
        ));
        assert!(!scope_matches(
            Scope::OneCursor,
            false,
            false,
            true,
            false,
            false,
            || true,
            || true,
        ));
        assert!(scope_matches(
            Scope::Anywhere,
            false,
            false,
            true,
            false,
            false,
            || true,
            || true,
        ));
    }
}
