//! Closing, reopening, reordering, detaching, drag-drop, and tab-picker helpers.

use windows_sys::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{ClientToScreen, ScreenToClient},
    UI::{
        Controls::EM_SETMODIFY,
        Input::KeyboardAndMouse::ReleaseCapture,
        WindowsAndMessaging::{
            DestroyWindow, GA_ROOT, GetAncestor, SW_HIDE, SetForegroundWindow, SetParent,
            ShowWindow, WindowFromPoint,
        },
    },
};

use crate::{
    chrome::Hit,
    editor::{self, message},
    picker::{self, OpenTabEntry, PickerItem},
    session,
    window::{App, RequestKind, apply_tab_width, client, sync_dirty_tab, unregister_dirty_tab},
};

use super::{
    mode::{ClosedTab, push_closed_tab},
    state::Tab,
};

impl App {
    pub(in crate::window) fn remove_tab_by_id(&mut self, window_id: u64, tab_id: u64) {
        let Some(win_idx) = self.index_by_id(window_id) else {
            return;
        };
        let Some(tab_idx) = self.windows[win_idx].tab_pos(tab_id) else {
            return;
        };
        self.settle_autosave();
        self.windows[win_idx].cancel_tab_requests(tab_id);
        let removed = self.windows[win_idx].tabs.remove(tab_idx);
        if let Some(draft_id) = &removed.draft_id {
            self.retire_draft(draft_id);
        }
        let window = &mut self.windows[win_idx];
        let text = if removed.path.is_none() {
            if !removed.is_read_only()
                && !removed.edit.is_null()
                && editor::length(removed.edit) > 0
            {
                Some(editor::text(removed.edit))
            } else {
                removed
                    .unloaded()
                    .and_then(|u| u.hibernated_text.clone())
                    .filter(|t| !t.is_empty())
            }
        } else {
            None
        };
        if removed.path.is_some() || text.is_some() {
            push_closed_tab(
                &mut window.closed_tabs,
                ClosedTab {
                    path: removed.path.clone(),
                    label: removed.label.clone(),
                    text,
                    language: removed.language,
                    language_locked: removed.language_locked,
                },
            );
        }
        unregister_dirty_tab(removed.id);
        if !removed.edit.is_null() {
            unsafe { DestroyWindow(removed.edit) };
        }
        if self.windows[win_idx].tabs.is_empty() {
            self.windows[win_idx].cancel_pending();
            if self.windows.len() == 1 && !self.shutting_down_for_update {
                if let Some(dir) = &self.session_dir {
                    session::clear_session(dir, &self.preserved_draft_ids);
                }
            }
            self.destroy_window(win_idx);
        } else {
            self.windows[win_idx].activate_after_removal(tab_idx);
            self.windows[win_idx].sync_hibernate_timer();
            self.schedule_autosave(win_idx);
        }
    }

    pub(in crate::window) fn reopen_closed_tab(&mut self, win_idx: usize) {
        let Some(closed) = self.windows[win_idx].closed_tabs.pop() else {
            self.windows[win_idx].set_notice("No recently closed tabs");
            return;
        };
        if let Some(path) = closed.path {
            self.open_paths(win_idx, vec![path]);
        } else if let Some(body) = closed.text {
            if self.new_tab(win_idx, None) {
                let win = &mut self.windows[win_idx];
                if let Some(tab) = win.selected_mut() {
                    tab.label = closed.label;
                    tab.language = closed.language;
                    tab.language_locked = closed.language_locked;
                    editor::load(tab.edit, &body, false);
                    tab.refresh_untitled_label();
                    message(tab.edit, EM_SETMODIFY, 1, 0);
                    tab.draft_seq = 1;
                    tab.saved_draft_seq = 0;
                    tab.edit_seq += 1;
                    sync_dirty_tab(tab);
                }
                win.update_title();
                win.layout();
                self.schedule_autosave(win_idx);
                self.run_validation_for_active(win_idx);
            }
        }
    }

    pub(in crate::window) fn close_other_tabs(&mut self, win_idx: usize) {
        let active_id = match self.windows[win_idx].selected() {
            Some(tab) => tab.id,
            None => return,
        };
        let to_close: Vec<u64> = self.windows[win_idx]
            .tabs
            .iter()
            .filter(|t| t.id != active_id && !t.pinned)
            .map(|t| t.id)
            .rev()
            .collect();
        self.queue_close_tabs(win_idx, to_close);
    }

    pub(in crate::window) fn close_tabs_right(&mut self, win_idx: usize) {
        let active = self.windows[win_idx].active;
        let to_close: Vec<u64> = self.windows[win_idx]
            .tabs
            .get(active + 1..)
            .into_iter()
            .flatten()
            .filter(|t| !t.pinned)
            .map(|t| t.id)
            .rev()
            .collect();
        self.queue_close_tabs(win_idx, to_close);
    }

    pub(in crate::window) fn queue_close_tab(&mut self, win_idx: usize, tab_idx: usize) {
        if let Some(tab_id) = self.windows[win_idx].tabs.get(tab_idx).map(|t| t.id) {
            self.queue_close_tabs(win_idx, vec![tab_id]);
        }
    }

    pub(in crate::window) fn move_tab(
        &mut self,
        from: usize,
        tab_idx: usize,
        to: usize,
        insert: Option<usize>,
    ) {
        if tab_idx >= self.windows[from].tabs.len() {
            return;
        }
        if from == to {
            let window = &mut self.windows[from];
            let moving_pinned = window.tabs[tab_idx].pinned;
            let pinned_remaining = window
                .tabs
                .iter()
                .enumerate()
                .filter(|&(i, t)| i != tab_idx && t.pinned)
                .count();
            let raw_target = insert.unwrap_or_else(|| window.tabs.len().saturating_sub(1));
            let target = clamp_tab_insert(
                moving_pinned,
                pinned_remaining,
                window.tabs.len().saturating_sub(1),
                raw_target,
            );
            if target != tab_idx {
                let active_id = window.selected().map(|t| t.id);
                let split_left = window.split_left;
                window.save_active_search_ui();
                let tab = window.tabs.remove(tab_idx);
                window.tabs.insert(target, tab);
                // Reordering never changes which tab is active or which tabs sit in Split/Compare panes.
                window.active = active_id
                    .and_then(|id| window.tab_pos(id))
                    .unwrap_or(target);
                window.split_left = split_left;
                window.settle_split();
                window.layout();
                window.update_title();
                self.schedule_autosave(from);
            }
            return;
        }
        self.windows[from].save_active_search_ui();
        self.windows[to].save_active_search_ui();
        // A tab that was not read yet is read once it is shown in the other window.
        if !self.windows[from].ensure_editor(tab_idx) {
            return;
        }
        let edit = self.windows[from].tabs[tab_idx].edit;
        unsafe { ShowWindow(edit, SW_HIDE) };
        if unsafe { SetParent(edit, self.windows[to].hwnd) }.is_null() {
            self.windows[from].layout();
            let hwnd = self.windows[from].hwnd;
            self.push_alert(hwnd, "Lightpad couldn't move the tab to that window.");
            return;
        }
        let tab = self.windows[from].tabs.remove(tab_idx);
        let moved_tab_id = tab.id;
        let moved_req_ids: Vec<u64> = self.windows[from]
            .active_requests
            .iter()
            .filter_map(|(&req_id, req)| {
                let belongs = matches!(
                    req.kind,
                    RequestKind::Reload { tab_id }
                        | RequestKind::PagedFind { tab_id }
                        | RequestKind::PagedFindAll { tab_id }
                        if tab_id == moved_tab_id
                );
                belongs.then_some(req_id)
            })
            .collect();
        let mut moved_reqs = Vec::with_capacity(moved_req_ids.len());
        for req_id in moved_req_ids {
            if let Some(req) = self.windows[from].active_requests.remove(&req_id) {
                moved_reqs.push((req_id, req));
            }
        }
        self.windows[from].sync_pending_ui();
        let has_moved_reqs = !moved_reqs.is_empty() || tab.is_paged_searching();
        let target = &mut self.windows[to];
        for (req_id, req) in moved_reqs {
            target.active_requests.insert(req_id, req);
        }
        target.sync_pending_ui();
        if has_moved_reqs {
            target.start_progress_timer();
        }
        let pinned_count = target.tabs.iter().filter(|t| t.pinned).count();
        let raw_insert = insert.unwrap_or(target.tabs.len());
        let new_index = clamp_tab_insert(tab.pinned, pinned_count, target.tabs.len(), raw_insert);
        if target.active >= new_index && !target.tabs.is_empty() {
            target.active += 1;
        }
        editor::set_font(edit, target.fonts.edit);
        editor::set_view(edit, target.wrap, target.zoom);
        editor::set_visual_aids(edit, target.visual_aids);
        apply_tab_width(edit, target.tab_width);
        target.tabs.insert(new_index, tab);
        target.activate(new_index);
        let target_handle = target.hwnd;

        let source = &mut self.windows[from];
        if source.tabs.is_empty() && source.pending == 0 {
            self.destroy_window(from);
        } else if source.tabs.is_empty() {
            self.new_tab(from, None);
        } else {
            source.activate_after_removal(tab_idx);
        }
        unsafe { SetForegroundWindow(target_handle) };
        if let Some(target) = self.index(target_handle) {
            self.windows[target].focus_editor();
            self.schedule_autosave(target);
        }
    }

    pub(in crate::window) fn detach(&mut self, win_idx: usize, tab_idx: usize, at: Option<POINT>) {
        if let Some(to) = self.new_window(false, at) {
            let new_id = self.windows[to].id;
            self.move_tab(win_idx, tab_idx, to, None);
            if let Some(new_idx) = self.index_by_id(new_id) {
                if self.windows[new_idx].tabs.is_empty() {
                    self.destroy_window(new_idx);
                }
            }
        }
    }

    pub(in crate::window) fn drop_tab(&mut self, win_idx: usize, x: i32, y: i32) {
        let window = &mut self.windows[win_idx];
        let Some((tab, start)) = window.drag.take() else {
            return;
        };
        unsafe { ReleaseCapture() };
        let margin = window.chrome.scale(7);
        if (x - start.x).abs() < margin && (y - start.y).abs() < margin {
            return;
        }
        let mut point = POINT { x, y };
        unsafe { ClientToScreen(window.hwnd, &mut point) };
        let hovered = unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) };
        // Another program's window over this strip does not turn the drop into a detach.
        let own = &self.windows[win_idx];
        let over_bar =
            (0..client(own.hwnd).right).contains(&x) && (0..own.chrome.top()).contains(&y);
        if let Some(target) = self.index(hovered).or(over_bar.then_some(win_idx)) {
            let mut local = point;
            unsafe { ScreenToClient(self.windows[target].hwnd, &mut local) };
            // Above the strip, the drop still goes to the tab below the pointer.
            let hit_y = local.y.max(self.windows[target].chrome.menu_bar_height());
            let hit = self.hit_window(target, local.x, hit_y);
            let before = match hit {
                Hit::Tab(tab) | Hit::Close(tab) => Some(tab),
                _ => None,
            };
            let target_top = self.windows[target].chrome.top();
            let detach_y = target_top + self.windows[target].chrome.scale(32);
            if target != win_idx || local.y < target_top {
                self.move_tab(win_idx, tab, target, before);
            } else if local.y > detach_y {
                self.detach(win_idx, tab, Some(point));
            }
        } else {
            self.detach(win_idx, tab, Some(point));
        }
    }

    pub(in crate::window) fn tab_picker_entries(
        &self,
        win_idx: usize,
    ) -> (Vec<PickerItem>, Vec<(u64, u64)>) {
        let multi_win = self.windows.len() > 1;
        build_tab_picker(
            std::iter::once(win_idx)
                .chain((0..self.windows.len()).filter(|&i| i != win_idx))
                .flat_map(|w_idx| {
                    let win = &self.windows[w_idx];
                    let win_label = multi_win.then(|| format!("Window {}", w_idx + 1));
                    win.tabs
                        .iter()
                        .map(move |tab| (tab, win_label.clone(), (win.id, tab.id)))
                }),
        )
    }
}

/// Clamps a destination index so pinned tabs stay grouped in `0..pinned_count`.
pub(super) fn clamp_tab_insert(
    is_pinned: bool,
    pinned_count: usize,
    total_without_tab: usize,
    raw: usize,
) -> usize {
    if is_pinned {
        raw.min(pinned_count).min(total_without_tab)
    } else {
        raw.clamp(pinned_count, total_without_tab)
    }
}

pub(in crate::window) fn build_tab_picker<'a, T>(
    rows: impl IntoIterator<Item = (&'a Tab, Option<String>, T)>,
) -> (Vec<PickerItem>, Vec<T>) {
    let rows: Vec<_> = rows.into_iter().collect();
    let entries: Vec<OpenTabEntry<'_>> = rows
        .iter()
        .map(|(tab, win_label, _)| OpenTabEntry {
            label: tab.label.as_str(),
            path: tab.path.as_deref(),
            dirty: tab.dirty(),
            pinned: tab.pinned,
            window_label: win_label.as_deref(),
        })
        .collect();
    let items = picker::build_tab_picker_items(&entries);
    let targets = rows.into_iter().map(|(_, _, id)| id).collect();
    (items, targets)
}

pub(in crate::window) fn untitled_tab_label(text: &str) -> String {
    let mut non_empty = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(first) = non_empty.next() else {
        return "Untitled".into();
    };
    let mut combined = String::from(first);
    if first.chars().count() <= 3 {
        if let Some(second) = non_empty.next() {
            combined.push(' ');
            combined.push_str(second);
        }
    }
    let normalized = combined.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return "Untitled".into();
    }
    const MAX_PREVIEW_CHARS: usize = 30;
    let mut preview = String::new();
    let mut chars = normalized.chars().peekable();
    let mut count = 0usize;
    while let Some(ch) = chars.next() {
        if count + 1 == MAX_PREVIEW_CHARS && chars.peek().is_some() {
            preview.push('…');
            break;
        }
        preview.push(ch);
        count += 1;
    }
    preview
}
