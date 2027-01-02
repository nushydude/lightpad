//! LRU background tab hibernation, timer arming, and tab rehydration.

use std::{
    io,
    path::Path,
    ptr::null_mut,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use windows_sys::Win32::UI::WindowsAndMessaging::{DestroyWindow, KillTimer, SetTimer};

use crate::{
    editor::{self, message},
    format::Indent,
    session::{self, SavedStamp, SavedTab},
    window::{
        App, HIBERNATE_IDLE_DURATION, HIBERNATE_TIMER, HOT_HYDRATED_TABS, ValidationState, Window,
        put_page, unregister_dirty_tab,
    },
};

use super::{
    io_restore::{fill_draft_tab, fill_tab, restore_caret},
    mode::{Loaded, Mode, Restored, Unloaded},
    state::Tab,
};

const EM_GETFIRSTVISIBLELINE: u32 = windows_sys::Win32::UI::Controls::EM_GETFIRSTVISIBLELINE;
const HIBERNATE_TIMER_MS: u32 = crate::window::HIBERNATE_TIMER_MS;

#[derive(Clone, Copy, Debug)]
pub(super) struct HibernateCandidate {
    pub(super) index: usize,
    pub(super) last_active_at: Instant,
    pub(super) eligible: bool,
    pub(super) hydrated: bool,
}

/// Selects indices of hydrated, eligible tabs to hibernate so at most `hot_limit`
/// most recently used hydrated tabs stay live, and only tabs idle for at least
/// `idle_after` are evicted.
pub(super) fn select_tabs_to_hibernate(
    candidates: &[HibernateCandidate],
    now: Instant,
    hot_limit: usize,
    idle_after: Duration,
) -> Vec<usize> {
    let mut hydrated: Vec<&HibernateCandidate> = candidates.iter().filter(|c| c.hydrated).collect();
    if hydrated.len() <= hot_limit {
        return Vec::new();
    }
    hydrated.sort_by(|a, b| {
        b.last_active_at
            .cmp(&a.last_active_at)
            .then(b.index.cmp(&a.index))
    });
    hydrated[hot_limit..]
        .iter()
        .filter(|c| c.eligible && now.saturating_duration_since(c.last_active_at) >= idle_after)
        .map(|c| c.index)
        .collect()
}

impl Tab {
    /// Whether this tab is eligible to be hibernated right now (excluding LRU/idle checks).
    fn can_hibernate(&self) -> bool {
        if self.edit.is_null()
            || self.unloaded().is_some()
            || self.formatting
            || self.follow.polling
            || self.paging.loading
            || self.checking
            || self.saving
            || self.follow.active.is_some()
            || self.disk_conflict
            || self.external_changed
            || self.is_paged_searching()
        {
            return false;
        }
        match &self.mode {
            Mode::Edit { .. } => self.path.is_some() || self.dirty(),
            Mode::View { .. } => self.path.is_some() && !self.paging.small_view,
            Mode::Unloaded(_) => false,
        }
    }

    /// Drops this tab's RichEdit HWND/LineIndex/highlights and moves it into `Mode::Unloaded`.
    /// Returns `true` if hibernated, or `false` if skipped (e.g. dirty without flushed draft).
    fn hibernate(
        &mut self,
        session_dir: Option<&Path>,
        indent: Indent,
        allow_in_memory_dirty: bool,
    ) -> bool {
        if !self.can_hibernate() {
            return false;
        }
        let path_str = self.path.as_ref().map(|p| p.to_string_lossy().into_owned());
        let canonical = self
            .canonical
            .as_ref()
            .and_then(|p| p.to_str())
            .map(str::to_owned);
        let (saved, scroll_top_line, hibernated_text) = match &self.mode {
            Mode::Edit { stamp } => {
                let dirty = self.dirty();
                let sel = editor::selection(self.edit);
                let top_line = message(self.edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
                let (draft_id, in_mem_text) = if dirty {
                    let flushed = self.draft_id.as_deref().is_some_and(|id| {
                        self.saved_draft_seq == self.draft_seq
                            && session_dir.is_some_and(|dir| session::draft_exists(dir, id))
                    });
                    if flushed {
                        (self.draft_id.clone(), None)
                    } else if allow_in_memory_dirty {
                        (None, Some(editor::text(self.edit)))
                    } else {
                        return false;
                    }
                } else {
                    (None, None)
                };
                let saved = SavedTab {
                    draft_id,
                    path: path_str,
                    canonical,
                    label: self.label.clone(),
                    language: self.language,
                    language_locked: self.language_locked,
                    format: self.format,
                    disk_encoding: self.disk_encoding.or(Some(self.format.encoding())),
                    dirty,
                    caret_start: sel.start,
                    caret_end: sel.end,
                    stamp: stamp.as_ref().map(SavedStamp::from),
                    large_offset: None,
                    large_pretty: false,
                    pinned: self.pinned,
                };
                (saved, Some(top_line), in_mem_text)
            }
            Mode::View {
                start,
                pretty,
                cancelled,
                ..
            } => {
                cancelled.store(true, Ordering::Relaxed);
                let saved = SavedTab {
                    draft_id: None,
                    path: path_str,
                    canonical,
                    label: self.label.clone(),
                    language: self.language,
                    language_locked: self.language_locked,
                    format: self.format,
                    disk_encoding: self.disk_encoding.or(Some(self.format.encoding())),
                    dirty: false,
                    caret_start: 0,
                    caret_end: 0,
                    stamp: None,
                    large_offset: Some(*start),
                    large_pretty: *pretty,
                    pinned: self.pinned,
                };
                (saved, None, None)
            }
            Mode::Unloaded(_) => return false,
        };
        unregister_dirty_tab(self.id);
        let old_edit = std::mem::replace(&mut self.edit, null_mut());
        if !old_edit.is_null() {
            unsafe { DestroyWindow(old_edit) };
        }
        self.has_highlights = false;
        self.validation = ValidationState::Idle;
        self.validation_seq += 1;
        self.needs_validation = false;
        self.draft_id = saved.draft_id.clone();
        self.mode = Mode::Unloaded(Box::new(Unloaded {
            saved,
            session_dir: session_dir.map(Path::to_path_buf).unwrap_or_default(),
            indent,
            error: None,
            loading: false,
            scroll_top_line,
            hibernated_text,
        }));
        true
    }

    /// Fills an unloaded tab. An error leaves the tab as it was. Returns whether the text needs
    /// word wrap.
    pub(super) fn load(
        &mut self,
        read: io::Result<Restored>,
        syntax_highlight: bool,
        dark: bool,
    ) -> io::Result<bool> {
        let Mode::Unloaded(unloaded) = &self.mode else {
            return Ok(false);
        };
        let indent = unloaded.indent;
        let scroll_top_line = unloaded.scroll_top_line;
        let mut saved = unloaded.saved.clone();
        saved.language = self.language;
        saved.language_locked = self.language_locked;
        let loaded = match read? {
            Restored::Draft { text, file } => {
                fill_draft_tab(self, saved, file, &text, syntax_highlight, dark);
                self.hibernate.pending_scroll_top = scroll_top_line;
                return Ok(false);
            }
            Restored::File(loaded) => loaded,
        };
        let path = self.path.clone().ok_or(io::ErrorKind::NotFound)?;
        let page = match (&loaded, saved.large_offset) {
            (Loaded::View { page, .. }, Some(_)) => Some(page.clone()),
            _ => None,
        };
        let auto_wrap = fill_tab(self, path, loaded, indent);
        if saved.language_locked {
            self.language = saved.language;
            self.language_locked = true;
        }
        if let (Mode::View { pretty, .. }, Some(page)) = (&mut self.mode, page) {
            *pretty = saved.large_pretty;
            put_page(self, page, indent, syntax_highlight, dark);
        } else if !self.is_read_only() {
            restore_caret(self.edit, &saved);
            self.hibernate.pending_scroll_top = scroll_top_line;
        }
        Ok(auto_wrap)
    }
}

impl Window {
    /// Arms or disarms `HIBERNATE_TIMER` based on whether more than `HOT_HYDRATED_TABS` are live.
    pub(in crate::window) fn sync_hibernate_timer(&self) {
        let hydrated = self.tabs.iter().filter(|t| t.unloaded().is_none()).count();
        unsafe {
            if hydrated > HOT_HYDRATED_TABS {
                SetTimer(self.hwnd, HIBERNATE_TIMER, HIBERNATE_TIMER_MS, None);
            } else {
                KillTimer(self.hwnd, HIBERNATE_TIMER);
            }
        }
    }
}

impl App {
    /// Hibernates idle background tabs beyond `HOT_HYDRATED_TABS` when `HIBERNATE_TIMER` fires.
    pub(in crate::window) fn hibernate_idle_tabs(&mut self, win_idx: usize) {
        self.hibernate_idle_tabs_at(
            win_idx,
            Instant::now(),
            HOT_HYDRATED_TABS,
            HIBERNATE_IDLE_DURATION,
        );
    }

    pub(in crate::window) fn hibernate_idle_tabs_at(
        &mut self,
        win_idx: usize,
        now: Instant,
        hot_limit: usize,
        idle_after: Duration,
    ) -> usize {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return 0;
        };
        let active = window.active;
        let left_id = window.left_tab().map(|t| t.id);
        let right_id = window.right_tab_id();
        let candidates: Vec<HibernateCandidate> = window
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let shown = index == active || Some(tab.id) == left_id || Some(tab.id) == right_id;
                HibernateCandidate {
                    index,
                    last_active_at: tab.hibernate.last_active_at,
                    eligible: !shown && tab.can_hibernate(),
                    hydrated: tab.unloaded().is_none(),
                }
            })
            .collect();
        let evict = select_tabs_to_hibernate(&candidates, now, hot_limit, idle_after);
        if evict.is_empty() {
            window.sync_hibernate_timer();
            return 0;
        }
        let session_dir = self.session_dir.clone();
        let allow_in_memory_dirty = session_dir.is_none();
        let indent = self.format_options.indent;
        let mut hibernated = 0usize;
        let mut needs_autosave = false;
        for idx in evict {
            let tab = &mut window.tabs[idx];
            if tab.hibernate(session_dir.as_deref(), indent, allow_in_memory_dirty) {
                hibernated += 1;
            } else if tab.dirty() && session_dir.is_some() {
                needs_autosave = true;
            }
        }
        window.sync_hibernate_timer();
        if needs_autosave {
            self.schedule_autosave(win_idx);
        }
        hibernated
    }
}
