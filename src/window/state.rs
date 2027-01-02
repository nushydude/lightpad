#[cfg(test)]
use std::path::PathBuf;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf as StdPathBuf,
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender},
    },
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{HINSTANCE, HWND, POINT, RECT},
    Graphics::Gdi::{DeleteObject, HBRUSH},
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{DestroyWindow, IsWindow, KillTimer, SW_HIDE, SetTimer, ShowWindow},
};

use crate::settings::Settings;

#[cfg(test)]
use super::commands::Action;
#[cfg(test)]
use super::save::LossySaveChoice;
use super::{
    PROGRESS_REFRESH_MS, PROGRESS_TIMER, TOAST_TIMER, VALIDATE_DEBOUNCE_MS, VALIDATE_TIMER,
    chrome::{Chrome, Hit, Palette, TopMenu},
    chrome_view::{PreviewCacheKey, WindowFonts},
    editor,
    flows::ModalTask,
    format::FormatOptions,
    handoff::SingleInstanceGuard,
    input::NavHistory,
    jobs::Job,
    markdown_preview::Rendered,
    panes::{ComparedText, Comparison, DiffStep, SplitMode, TextRev},
    search_results,
    search_results::SearchResults,
    search_ui::{Controls, InputHistory},
    session_flow::{Autosaving, CloseAttempt},
    tabs::{ClosedTab, Mode, OpenBatch, Tab},
    update::{UpdateChannel, UpdateInfo},
    validation::ValidationWorker,
    win32_util::{apply_tab_width, refresh, should_clear_split_clone},
    worker::Worker,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RequestKind {
    Open { batch_id: u64 },
    Reload { tab_id: u64 },
    PagedFind { tab_id: u64 },
    PagedFindAll { tab_id: u64 },
}

pub(super) struct ActiveRequest {
    pub(super) kind: RequestKind,
    pub(super) cancelled: Arc<AtomicBool>,
}

/// The settings each window has its own copy of.
#[derive(Clone, Copy)]
pub(super) struct ViewPrefs {
    pub(super) wrap: bool,
    pub(super) zoom: usize,
    pub(super) line_numbers: bool,
    pub(super) syntax_highlight: bool,
    pub(super) always_on_top: bool,
    pub(super) markdown_preview: bool,
    pub(super) visual_aids: editor::VisualAids,
}

impl ViewPrefs {
    /// Takes over only what changed, so a window cannot undo what another one saved.
    pub(super) fn merge_changes(self, new: Self, settings: &mut Settings) {
        fn merge<T: PartialEq>(old: T, new: T, setting: &mut T) {
            if old != new {
                *setting = new;
            }
        }
        merge(self.wrap, new.wrap, &mut settings.wrap);
        merge(self.zoom, new.zoom, &mut settings.zoom);
        merge(
            self.line_numbers,
            new.line_numbers,
            &mut settings.line_numbers,
        );
        merge(
            self.syntax_highlight,
            new.syntax_highlight,
            &mut settings.syntax_highlight,
        );
        merge(
            self.always_on_top,
            new.always_on_top,
            &mut settings.always_on_top,
        );
        merge(
            self.markdown_preview,
            new.markdown_preview,
            &mut settings.markdown_preview,
        );
        merge(
            self.visual_aids.show_whitespace,
            new.visual_aids.show_whitespace,
            &mut settings.show_whitespace,
        );
        merge(
            self.visual_aids.highlight_current_line,
            new.visual_aids.highlight_current_line,
            &mut settings.highlight_current_line,
        );
        merge(
            self.visual_aids.highlight_brackets,
            new.visual_aids.highlight_brackets,
            &mut settings.highlight_brackets,
        );
        merge(
            self.visual_aids.highlight_occurrences,
            new.visual_aids.highlight_occurrences,
            &mut settings.highlight_occurrences,
        );
    }
}

/// Owned GDI background brushes for a window's editor paper and input controls.
pub(super) struct ThemeBrushes {
    pub(super) paper: HBRUSH,
    pub(super) input: HBRUSH,
}

/// Keyboard focus state for interactive banner buttons (`F6`).
#[derive(Default)]
pub(super) struct BannerState {
    /// The banner button that keys go to instead of the editor (F6), while it is there.
    pub(super) focus: Option<Hit>,
    /// The key that pressed a banner button and may still be held down.
    pub(super) key: Option<u16>,
}

/// Geometry and drag state of the split-pane divider between left and right panes.
pub(super) struct SplitDivider {
    /// Client x of the divider line between the left and right panes.
    pub(super) x: i32,
    pub(super) ratio: f32,
    pub(super) dragging: bool,
    pub(super) rect: RECT,
}

impl Default for SplitDivider {
    fn default() -> Self {
        Self {
            x: 0,
            ratio: 0.5,
            dragging: false,
            rect: RECT::default(),
        }
    }
}

/// Cached RTF render output for the Markdown preview pane.
#[derive(Default)]
pub(super) struct PreviewCache {
    pub(super) key: Option<PreviewCacheKey>,
    pub(super) has_content: bool,
    pub(super) rendered: Rendered,
}

/// Transient click-through copy/status toast overlay state.
pub(super) struct ToastState {
    pub(super) hwnd: HWND,
    pub(super) text: Option<String>,
    /// The notice last shown as a toast, while there is no status bar.
    pub(super) last_notice: String,
}

/// Active side-by-side tab comparison state and background diff coordination.
#[derive(Default)]
pub(super) struct CompareState {
    pub(super) comparison: Option<Comparison>,
    /// Another thread is comparing two texts.
    pub(super) comparing: bool,
    /// A step that waits for that thread.
    pub(super) pending_step: Option<(DiffStep, ComparedText)>,
}

/// App-level Hot Exit autosave scheduling, backoff, and alert state.
pub(super) struct AutosaveState {
    /// Why edits are not being backed up, until dismissed or resolved.
    pub(super) alert: Option<String>,
    /// Consecutive failed snapshots, and when typing may trigger the next one.
    pub(super) retry: Option<(u32, Instant)>,
    pub(super) saving: Option<Autosaving>,
    pub(super) dirty_since: Option<Instant>,
    pub(super) max_interval: Duration,
}

pub(super) struct Window {
    pub(super) id: u64,
    pub(super) hwnd: HWND,
    pub(super) chrome: Chrome,
    pub(super) fonts: WindowFonts,
    pub(super) brushes: ThemeBrushes,
    pub(super) dark: bool,
    pub(super) tabs: Vec<Tab>,
    pub(super) active: usize,
    /// The leftmost tab in the strip, which scrolls only to reveal the active tab.
    pub(super) first_tab: usize,
    pub(super) closed_tabs: Vec<ClosedTab>,
    pub(super) controls: Controls,
    pub(super) cross_tab_results: Option<SearchResults>,
    pub(super) loaded_search_tab: Option<u64>,
    pub(super) syncing_search_ui: bool,
    pub(super) notice: String,
    pub(super) worker: Worker,
    pub(super) pending: usize,
    pub(super) open_batch: Option<OpenBatch>,
    pub(super) active_requests: HashMap<u64, ActiveRequest>,
    pub(super) recovery_banner: Option<(String, bool)>,
    pub(super) wrap: bool,
    /// Wrap was turned on for very long lines, not by the user, so it is not saved.
    pub(super) auto_wrap: bool,
    pub(super) line_numbers: bool,
    pub(super) syntax_highlight: bool,
    pub(super) always_on_top: bool,
    pub(super) gutter_width: i32,
    pub(super) zoom: usize,
    pub(super) hover: Hit,
    pub(super) banner: BannerState,
    pub(super) open_menu: Option<TopMenu>,
    pub(super) tracking_mouse: bool,
    pub(super) drag: Option<(usize, POINT)>,
    /// Read-only RichEdit showing the rendered Markdown beside the editor.
    pub(super) preview: HWND,
    /// Secondary RichEdit used for same-document split view. It mirrors the tab's own editor,
    /// which holds the text and the undo history; only caret, selection and scroll are its own.
    pub(super) split_clone: HWND,
    pub(super) split_mode: SplitMode,
    /// The tab in the left pane while the active tab is the one in the right pane.
    pub(super) split_left: Option<u64>,
    /// The clone, rather than the tab's own editor, is the pane that commands act on.
    pub(super) clone_focused: bool,
    /// The tab whose text the clone holds, and the revision it matches while it is shown.
    pub(super) clone_tab: u64,
    pub(super) clone_rev: Option<TextRev>,
    /// User toggle (Ctrl+K V); the pane only shows for Markdown tabs.
    pub(super) markdown_preview: bool,
    pub(super) right_pane_shown: bool,
    pub(super) split_divider: SplitDivider,
    pub(super) preview_cache: PreviewCache,
    /// Ctrl+K was pressed and the next key completes a chord.
    pub(super) chord_pending: bool,
    pub(super) toast: ToastState,
    pub(super) visual_aids: editor::VisualAids,
    pub(super) tab_width: u8,
    /// The line-number setting while distraction-free mode hides them.
    pub(super) distraction_free_backup: Option<bool>,
    pub(super) compare: CompareState,
    pub(super) follow_timer: bool,
    /// What this window last contributed to the settings.
    pub(super) saved_prefs: ViewPrefs,
    pub(super) last_title: RefCell<String>,
}

impl Drop for Window {
    fn drop(&mut self) {
        // Ensure child controls are destroyed before GDI brushes (and WindowFonts) are deleted.
        if !self.hwnd.is_null() && unsafe { IsWindow(self.hwnd) != 0 } {
            unsafe { DestroyWindow(self.hwnd) };
            self.hwnd = null_mut();
        }
        unsafe {
            if !self.brushes.paper.is_null() {
                DeleteObject(self.brushes.paper);
                self.brushes.paper = null_mut();
            }
            if !self.brushes.input.is_null() {
                DeleteObject(self.brushes.input);
                self.brushes.input = null_mut();
            }
        }
    }
}

impl Window {
    pub(super) fn selected(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    pub(super) fn tab(&self, id: u64) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    pub(super) fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    pub(super) fn tab_pos(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    pub(super) fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = text.into();
        refresh(self.hwnd);
    }

    /// Every live control that shows document text.
    pub(super) fn editors(&self) -> impl Iterator<Item = HWND> + '_ {
        self.tabs
            .iter()
            .map(|tab| tab.edit)
            .filter(|edit| !edit.is_null())
            .chain((!self.split_clone.is_null()).then_some(self.split_clone))
    }

    /// Lazily creates the secondary RichEdit used for same-document split editing.
    pub(super) fn ensure_split_clone(&mut self) -> HWND {
        if !self.split_clone.is_null() {
            return self.split_clone;
        }
        let instance = unsafe { GetModuleHandleW(null()) };
        let split_clone = editor::create(self.hwnd, instance, self.fonts.edit);
        if split_clone.is_null() {
            return null_mut();
        }
        let palette = Palette::for_theme(self.dark);
        editor::set_background(split_clone, palette.paper, self.dark);
        editor::set_view(split_clone, self.wrap, self.zoom);
        editor::set_visual_aids(split_clone, self.visual_aids);
        apply_tab_width(split_clone, self.tab_width);
        editor::make_mirror(split_clone);
        unsafe { ShowWindow(split_clone, SW_HIDE) };
        self.split_clone = split_clone;
        split_clone
    }

    /// Drops the text held in the split-view mirror when it is hidden.
    pub(super) fn clear_split_clone(&mut self) {
        if !self.split_clone.is_null()
            && should_clear_split_clone(
                true,
                self.clone_rev.is_some(),
                editor::length(self.split_clone),
            )
        {
            editor::load(self.split_clone, "", false);
        }
        self.clone_tab = 0;
        self.clone_rev = None;
        self.clone_focused = false;
    }

    /// Lazily creates the read-only RichEdit used for side-by-side Markdown preview.
    pub(super) fn ensure_preview(&mut self) -> HWND {
        if !self.preview.is_null() {
            return self.preview;
        }
        let instance = unsafe { GetModuleHandleW(null()) };
        let preview = editor::create_preview(self.hwnd, instance, self.fonts.preview);
        if preview.is_null() {
            return null_mut();
        }
        let palette = Palette::for_theme(self.dark);
        editor::set_background(preview, palette.paper, self.dark);
        editor::set_view(preview, true, self.zoom);
        unsafe { ShowWindow(preview, SW_HIDE) };
        self.preview = preview;
        preview
    }

    /// Turns word wrap on if a document with very long lines needs it.
    pub(super) fn wrap_for(&mut self, very_long: bool) {
        if very_long && !self.wrap {
            self.wrap = true;
            self.auto_wrap = true;
            for edit in self.editors() {
                editor::set_view(edit, self.wrap, self.zoom);
            }
        }
    }

    pub(super) fn selected_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    pub(super) fn view_prefs(&self) -> ViewPrefs {
        ViewPrefs {
            wrap: self.wrap && !self.auto_wrap,
            zoom: self.zoom,
            line_numbers: self.distraction_free_backup.unwrap_or(self.line_numbers),
            syntax_highlight: self.syntax_highlight,
            always_on_top: self.always_on_top,
            markdown_preview: self.markdown_preview,
            visual_aids: self.visual_aids,
        }
    }

    pub(super) fn has_banner(&self) -> bool {
        self.pending > 0
            || self.recovery_banner.is_some()
            || self
                .selected()
                .is_some_and(|t| t.disk_conflict || t.external_changed || t.is_read_only())
    }

    pub(super) fn banner_height(&self) -> i32 {
        if self.has_banner() {
            self.chrome.banner_height()
        } else {
            0
        }
    }

    pub(super) fn sync_pending_ui(&mut self) {
        self.pending = self
            .active_requests
            .values()
            .filter(|r| {
                !r.cancelled.load(Ordering::Relaxed)
                    && matches!(
                        r.kind,
                        RequestKind::Open { .. } | RequestKind::Reload { .. }
                    )
            })
            .count();
        if self.pending == 0 {
            self.open_batch = None;
        }
    }

    #[cfg(test)]
    pub(super) fn cancel_open_batch(&mut self, batch_id: u64) -> bool {
        let mut cancelled_any = false;
        self.active_requests.retain(|_, req| {
            if matches!(req.kind, RequestKind::Open { batch_id: id, .. } if id == batch_id) {
                req.cancelled.store(true, Ordering::Relaxed);
                cancelled_any = true;
                false
            } else {
                true
            }
        });
        if self.open_batch.as_ref().is_some_and(|b| b.id == batch_id) {
            if let Some(batch) = self.open_batch.take() {
                batch.cancelled.store(true, Ordering::Relaxed);
                cancelled_any = true;
            }
        }
        self.sync_pending_ui();
        cancelled_any
    }

    pub(super) fn cancel_tab_requests(&mut self, tab_id: u64) -> bool {
        let mut cancelled_any = false;
        self.active_requests.retain(|_, req| {
            let matches_tab = match req.kind {
                RequestKind::Reload { tab_id: id }
                | RequestKind::PagedFind { tab_id: id }
                | RequestKind::PagedFindAll { tab_id: id } => id == tab_id,
                RequestKind::Open { .. } => false,
            };
            if matches_tab {
                req.cancelled.store(true, Ordering::Relaxed);
                cancelled_any = true;
                false
            } else {
                true
            }
        });
        if let Some(tab) = self.tab_mut(tab_id) {
            tab.reload_token += 1;
            if let Mode::View { cancelled, .. } = &tab.mode {
                cancelled.store(true, Ordering::Relaxed);
            }
        }
        self.sync_pending_ui();
        cancelled_any
    }

    pub(super) fn cancel_open_and_reload_requests(&mut self) -> bool {
        let mut cancelled_any = false;
        let mut reload_tabs = Vec::new();
        self.active_requests.retain(|_, req| {
            if matches!(
                req.kind,
                RequestKind::Open { .. } | RequestKind::Reload { .. }
            ) {
                req.cancelled.store(true, Ordering::Relaxed);
                if let RequestKind::Reload { tab_id } = req.kind {
                    reload_tabs.push(tab_id);
                }
                cancelled_any = true;
                false
            } else {
                true
            }
        });
        for tab_id in reload_tabs {
            if let Some(tab) = self.tab_mut(tab_id) {
                tab.reload_token += 1;
            }
        }
        if let Some(batch) = self.open_batch.take() {
            batch.cancelled.store(true, Ordering::Relaxed);
            cancelled_any = true;
        }
        self.sync_pending_ui();
        cancelled_any
    }

    pub(super) fn cancel_pending(&mut self) -> bool {
        search_results::cancel_folder_search(self.id);
        self.clear_compare_prefs();
        let mut cancelled_any = self.cancel_open_and_reload_requests();
        for (_, req) in self.active_requests.drain() {
            req.cancelled.store(true, Ordering::Relaxed);
            cancelled_any = true;
        }
        for tab in &mut self.tabs {
            if let Mode::View {
                file: None,
                cancelled,
                ..
            } = &tab.mode
            {
                cancelled.store(true, Ordering::Relaxed);
                cancelled_any = true;
            }
        }
        self.pending = 0;
        unsafe { KillTimer(self.hwnd, TOAST_TIMER) };
        cancelled_any
    }

    pub(super) fn start_progress_timer(&self) {
        unsafe { SetTimer(self.hwnd, PROGRESS_TIMER, PROGRESS_REFRESH_MS, None) };
    }

    pub(super) fn stop_progress_timer_if_idle(&self) {
        let searching = self.selected().is_some_and(Tab::is_paged_searching);
        if self.pending == 0 && !searching {
            unsafe { KillTimer(self.hwnd, PROGRESS_TIMER) };
        }
    }

    pub(super) fn schedule_validation(&self) {
        unsafe { SetTimer(self.hwnd, VALIDATE_TIMER, VALIDATE_DEBOUNCE_MS, None) };
    }

    /// A tab on screen that changed since it was last validated and coloured, the active one first.
    pub(super) fn stale_pane(&self) -> Option<usize> {
        let left = self.split_left.and(self.left_tab()).map(|tab| tab.id);
        let right = self.right_tab_id();
        let shown = |tab: &Tab| Some(tab.id) == left || Some(tab.id) == right;
        let stale = |pos: &usize| self.tabs.get(*pos).is_some_and(|tab| tab.needs_validation);
        Some(self.active)
            .filter(stale)
            .or_else(|| (0..self.tabs.len()).find(|pos| stale(pos) && shown(&self.tabs[*pos])))
    }

    pub(super) fn schedule_stale_pane(&self) {
        if self.stale_pane().is_some() {
            self.schedule_validation();
        }
    }

    pub(super) fn active_gutter_width(&self) -> i32 {
        if !self.line_numbers {
            return 0;
        }
        let Some(tab) = self.left_tab() else {
            return 0;
        };
        if tab.is_read_only() {
            return 0;
        }
        self.chrome.gutter_width(editor::line_count(tab.edit))
    }
}

pub(super) enum SearchOptionKind {
    MatchCase,
    WholeWord,
    Regex,
    Multiline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RecoveryCloseChoice {
    Retry,
    SaveAs,
    Discard,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct TestHooks {
    pub(super) contrast: Option<Palette>,
    pub(super) save_prompts: VecDeque<i32>,
    pub(super) save_paths: VecDeque<Option<PathBuf>>,
    pub(super) recovery_choices: VecDeque<Option<RecoveryCloseChoice>>,
    pub(super) conflict_reload_confirms: VecDeque<bool>,
    pub(super) reopen_encoding_confirms: VecDeque<bool>,
    pub(super) lossy_encoding_confirms: VecDeque<bool>,
    pub(super) mixed_eol_confirms: VecDeque<bool>,
    pub(super) altered_text_confirms: VecDeque<bool>,
    pub(super) lossy_save_choices: VecDeque<LossySaveChoice>,
    pub(super) picker_choices: VecDeque<Option<usize>>,
    pub(super) relaunch_results: VecDeque<Result<(), String>>,
    pub(super) relaunch_calls: Vec<PathBuf>,
    /// Collects the commands instead of running them.
    pub(super) actions: Option<Vec<Action>>,
    pub(super) alerts: Vec<String>,
    pub(super) infos: Vec<(String, String)>,
}

pub(super) struct App {
    pub(super) instance: HINSTANCE,
    pub(super) notify_hwnd: HWND,
    /// The last input was a key, not a click.
    pub(super) keyboard_used: bool,
    pub(super) instance_guard: Option<SingleInstanceGuard>,
    pub(super) last_active_window: Option<u64>,
    pub(super) windows: Vec<Window>,
    pub(super) next_id: u64,
    pub(super) main_thread: u32,
    pub(super) send: Sender<Job>,
    pub(super) receive: Receiver<Job>,
    pub(super) validation_worker: ValidationWorker,
    pub(super) format_options: FormatOptions,
    pub(super) format_on_save: bool,
    pub(super) update_channel: UpdateChannel,
    pub(super) settings: Settings,
    pub(super) session_dir: Option<StdPathBuf>,
    /// The session folder while another instance keeps the session.
    pub(super) unowned_session: Option<StdPathBuf>,
    pub(super) preserved_draft_ids: HashSet<String>,
    pub(super) manifest_backup_failed: bool,
    pub(super) recovery_alert: Option<String>,
    pub(super) autosave: AutosaveState,
    pub(super) close_attempt: Option<CloseAttempt>,
    pub(super) update_discarded_tabs: HashSet<u64>,
    pub(super) shutting_down_for_update: bool,
    pub(super) session_saved_for_shutdown: bool,
    pub(super) available_update: Option<UpdateInfo>,
    pub(super) pending_relaunch_exe: Option<StdPathBuf>,
    pub(super) update_check_id: u64,
    pub(super) checking_update: bool,
    pub(super) installing_update: bool,
    pub(super) deferred: VecDeque<ModalTask>,
    pub(super) find_history: InputHistory,
    pub(super) replace_history: InputHistory,
    pub(super) nav_history: NavHistory,
    #[cfg(test)]
    pub(super) test_hooks: TestHooks,
}
