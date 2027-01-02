use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    ffi::OsString,
    io,
    mem::{size_of, zeroed},
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
    Storage::FileSystem::FileTimeToLocalFileTime,
    System::{
        DataExchange::{
            COPYDATASTRUCT, CloseClipboard, EmptyClipboard, GetClipboardSequenceNumber,
            OpenClipboard, SetClipboardData,
        },
        LibraryLoader::*,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        },
        Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy},
        Threading::{
            CreateMutexW, GetCurrentProcess, GetCurrentThreadId, ReleaseMutex, WaitForSingleObject,
        },
    },
    UI::{
        Controls::{Dialogs::*, *},
        HiDpi::*,
        Input::KeyboardAndMouse::*,
        Shell::*,
        WindowsAndMessaging::*,
    },
};
use windows_sys::w;

use crate::{
    accessibility,
    chrome::{
        self, Banner, Chrome, Gutter, Hit, HitInput, Palette, ParseState, StatusSegments, TopMenu,
    },
    commands::{self, Action, COMMANDS, Key, Scope},
    diff::{self, DiffSummary},
    document::{
        self, Encoding, Eol, FileFormat, Followed, Language, LargeFile, OpenEncodingHint, Opened,
        PAGE_BYTES, Page, Stamp,
    },
    edit_ops,
    editor::{self, message, wide},
    format::{self, Diagnostic, FormatOptions, Indent},
    highlight::{self, HighlightSpan},
    markdown_preview::{self, RenderOptions, Rendered},
    multi_cursor::Outcome,
    picker::{self, OpenTabEntry, PickerItem},
    search::{self, CompiledQuery, SearchOptions, TextMatch},
    session::{
        self, Checkpoint, NewDraft, SavedStamp, SavedTab, SavedWindow, Session, SessionLoad,
        SnapshotOutcome,
    },
    settings::{Settings, ThemeMode},
    shell_assoc::{self, RegistrationState},
    update::{self, UpdateChannel, UpdateInfo},
};

mod actions;
mod chrome_view;
mod describe;
mod dialogs;
mod dialogs_custom;
mod flows;
mod handoff;
mod input;
mod inspect;
mod jobs;
mod menus;
mod messages;
mod paging;
mod panes;
mod save;
mod search_results;
mod search_ui;
mod session_flow;
mod tabs;
mod validation;
mod worker;

use chrome_view::*;
#[cfg(test)]
use dialogs::TestModalUi;
use dialogs::{ModalUi, Win32ModalUi, alert, format_copy_toast, toast_proc};
use flows::*;
use handoff::{
    SingleInstanceGuard, acquire_or_handoff, end_session_message, notify_proc, parse_launch_args,
};
use input::*;
use inspect::*;
use jobs::Job;
use menus::{MenuKind, Popup, TopMenuSwitchHook, take_next_top_menu};
use messages::window_proc;
#[cfg(test)]
use paging::show_page;
use paging::{DiskCheck, PageMatch, PageMove, PageRead, PageThen, format_view_slice, put_page};
use panes::{ComparedText, Comparison, DiffStep, Follow, SplitMode, TextRev};
use save::*;
use search_results::{MatchTarget, SearchHit, SearchResults, select_match};
use search_ui::{Controls, InputHistory, Panel, TabSearchState};
use session_flow::{Autosaving, CloseAttempt};
#[cfg(test)]
use tabs::load;
use tabs::{
    ClosedTab, DraftFile, Loaded, Mode, OpenBatch, ReloadSpec, Restored, Tab, file_label,
    fill_draft_tab, fill_tab, restored_text,
};
use validation::*;
use worker::{Pending, QUICK, Worker, soon};

/// A timer of the notification window.
const TAKEOVER_TIMER: usize = 1;
const WORK_READY: u32 = WM_APP + 1;
const VALIDATE_TIMER: usize = 1;
const PROGRESS_TIMER: usize = 2;
const AUTOSAVE_TIMER: usize = 3;
const SEARCH_TIMER: usize = 4;
const PREVIEW_TIMER: usize = 5;
const TOAST_TIMER: usize = 6;
const SEL_OVERLAY_TIMER: usize = 7;
const COMPARE_TIMER: usize = 8;
const FOLLOW_TIMER: usize = 9;
const HIBERNATE_TIMER: usize = 10;
const FOLLOW_POLL_MS: u32 = 500;
const HIBERNATE_TIMER_MS: u32 = 15_000;
// Wired in `src/window/messages.rs` (`on_timer` -> `HIBERNATE_TIMER`).
const HIBERNATE_IDLE_DURATION: Duration = Duration::from_secs(60);
const HOT_HYDRATED_TABS: usize = 5;
const SEL_OVERLAY_DEBOUNCE_MS: u32 = 120;
const VALIDATE_DEBOUNCE_MS: u32 = 250;
const PROGRESS_REFRESH_MS: u32 = 120;
const COMPARE_DEBOUNCE_MS: u32 = 250;
/// Two texts of up to this many UTF-16 units together are compared again on every edit.
const COMPARE_LIVE_UNITS: i32 = 64 * 1024;
/// Larger pairs than this are compared on another thread.
const COMPARE_UI_UNITS: i32 = 512 * 1024;
const AUTOSAVE_DEBOUNCE_MS: u32 = 5_000;
const AUTOSAVE_MAX_WAIT: Duration = Duration::from_secs(15);
const AUTOSAVE_MAX_BACKOFF: Duration = Duration::from_secs(240);
const SEARCH_DEBOUNCE_MS: u32 = 80;
const PREVIEW_DEBOUNCE_MS: u32 = 80;
const TOAST_DURATION_MS: u32 = 1_800;
const MAX_LIVE_VALIDATE_BYTES: usize = 1024 * 1024;
const SINGLE_INSTANCE_MUTEX: *const u16 = w!("Local\\Lightpad.SingleInstance");
const NOTIFY_CLASS_NAME: *const u16 = w!("Lightpad.Notify");
const NOTIFY_WINDOW_TITLE: *const u16 = w!("Lightpad.SingleInstance");
const TOAST_CLASS_NAME: *const u16 = w!("Lightpad.Toast");
const IPC_ACTIVATE_MAGIC: usize = 0x4C50_4143; // "LPAC"

#[cfg(test)]
thread_local! {
    static LOAD_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
const DWMWA_CAPTION_COLOR: u32 = 35;
const DWMWA_COLOR_DEFAULT: u32 = 0xFFFF_FFFF;
const APP_ICON_ID: usize = shell_assoc::APP_ICON_ID as usize;
const CF_UNICODETEXT_CLIP: u32 = 13;
const FIND_BUTTON: u32 = 701;
const REPLACE_BUTTON: u32 = 702;
const REPLACE_ALL_BUTTON: u32 = 703;
const HIDE_PANEL: u32 = 704;
const MATCH_CASE_BUTTON: u32 = 705;
const FIND_ALL_BUTTON: u32 = 706;
const HIDE_RESULTS_BUTTON: u32 = 707;
const RESULTS_LIST: u32 = 708;
const CLEAR_FIND_BUTTON: u32 = 709;
const REGEX_BUTTON: u32 = 710;
const MULTILINE_BUTTON: u32 = 711;
const WHOLE_WORD_BUTTON: u32 = 715;
const MAX_SEARCH_HISTORY: usize = 32;
const QUERY_EDIT: u32 = 712;
const REPLACE_EDIT: u32 = 713;
const REFRESH_RESULTS_BUTTON: u32 = 714;
const MAX_SEARCH_ALL_HITS: usize = 2_000;
const SS_CENTERIMAGE: u32 = 0x0200;
const MOVE_FIRST: u32 = 1000;
const TAB_FIRST: u32 = 3000;
const LANGUAGE_AUTO: u32 = 4999;
const LANGUAGE_FIRST: u32 = 5000;
const RECENT_FIRST: u32 = 6000;
const RECENT_CLEAR: u32 = 6099;
const REOPEN_ENC_FIRST: u32 = 6200;
const SAVE_ENC_FIRST: u32 = 6220;
const EOL_FIRST: u32 = 6240;

const LANGUAGES: &[Language] = &[
    Language::Plain,
    Language::Markdown,
    Language::Json,
    Language::Jsonc,
    Language::Xml,
    Language::Html,
    Language::Css,
    Language::JavaScript,
    Language::TypeScript,
    Language::Rust,
    Language::Python,
    Language::Toml,
    Language::Yaml,
    Language::Shell,
    Language::Sql,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestKind {
    Open { batch_id: u64 },
    Reload { tab_id: u64 },
    PagedFind { tab_id: u64 },
    PagedFindAll { tab_id: u64 },
}

struct ActiveRequest {
    kind: RequestKind,
    cancelled: Arc<AtomicBool>,
}

/// The settings each window has its own copy of.
#[derive(Clone, Copy)]
struct ViewPrefs {
    wrap: bool,
    zoom: usize,
    line_numbers: bool,
    syntax_highlight: bool,
    always_on_top: bool,
    markdown_preview: bool,
    visual_aids: editor::VisualAids,
}

impl ViewPrefs {
    /// Takes over only what changed, so a window cannot undo what another one saved.
    fn merge_changes(self, new: Self, settings: &mut Settings) {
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

struct Window {
    id: u64,
    hwnd: HWND,
    chrome: Chrome,
    fonts: WindowFonts,
    paper_brush: HBRUSH,
    input_brush: HBRUSH,
    dark: bool,
    tabs: Vec<Tab>,
    active: usize,
    /// The leftmost tab in the strip, which scrolls only to reveal the active tab.
    first_tab: usize,
    closed_tabs: Vec<ClosedTab>,
    controls: Controls,
    cross_tab_results: Option<SearchResults>,
    loaded_search_tab: Option<u64>,
    syncing_search_ui: bool,
    notice: String,
    worker: Worker,
    pending: usize,
    open_batch: Option<OpenBatch>,
    active_requests: HashMap<u64, ActiveRequest>,
    recovery_banner: Option<(String, bool)>,
    wrap: bool,
    /// Wrap was turned on for very long lines, not by the user, so it is not saved.
    auto_wrap: bool,
    line_numbers: bool,
    syntax_highlight: bool,
    always_on_top: bool,
    gutter_width: i32,
    zoom: usize,
    hover: Hit,
    /// The banner button that keys go to instead of the editor (F6), while it is there.
    banner_focus: Option<Hit>,
    /// The key that pressed a banner button and may still be held down.
    banner_key: Option<u16>,
    open_menu: Option<TopMenu>,
    tracking_mouse: bool,
    drag: Option<(usize, POINT)>,
    /// Read-only RichEdit showing the rendered Markdown beside the editor.
    preview: HWND,
    /// Secondary RichEdit used for same-document split view. It mirrors the tab's own editor,
    /// which holds the text and the undo history; only caret, selection and scroll are its own.
    split_clone: HWND,
    split_mode: SplitMode,
    /// The tab in the left pane while the active tab is the one in the right pane.
    split_left: Option<u64>,
    /// The clone, rather than the tab's own editor, is the pane that commands act on.
    clone_focused: bool,
    /// The tab whose text the clone holds, and the revision it matches while it is shown.
    clone_tab: u64,
    clone_rev: Option<TextRev>,
    /// User toggle (Ctrl+K V); the pane only shows for Markdown tabs.
    markdown_preview: bool,
    right_pane_shown: bool,
    /// Client x of the divider line between the left and right panes.
    split_divider_x: i32,
    split_ratio: f32,
    dragging_split: bool,
    split_divider_rect: RECT,
    preview_cache_key: Option<PreviewCacheKey>,
    preview_has_content: bool,
    preview_rendered: Rendered,
    /// Ctrl+K was pressed and the next key completes a chord.
    chord_pending: bool,
    toast: HWND,
    toast_text: Option<String>,
    /// The notice last shown as a toast, while there is no status bar.
    toasted: String,
    visual_aids: editor::VisualAids,
    tab_width: u8,
    /// The line-number setting while distraction-free mode hides them.
    distraction_free_backup: Option<bool>,
    comparison: Option<Comparison>,
    /// Another thread is comparing two texts.
    comparing: bool,
    /// A step that waits for that thread.
    pending_step: Option<(DiffStep, ComparedText)>,
    follow_timer: bool,
    /// What this window last contributed to the settings.
    saved_prefs: ViewPrefs,
    last_title: RefCell<String>,
}

impl Drop for Window {
    fn drop(&mut self) {
        // Ensure child controls are destroyed before GDI brushes (and WindowFonts) are deleted.
        if !self.hwnd.is_null() && unsafe { IsWindow(self.hwnd) != 0 } {
            unsafe { DestroyWindow(self.hwnd) };
            self.hwnd = null_mut();
        }
        unsafe {
            if !self.paper_brush.is_null() {
                DeleteObject(self.paper_brush);
                self.paper_brush = null_mut();
            }
            if !self.input_brush.is_null() {
                DeleteObject(self.input_brush);
                self.input_brush = null_mut();
            }
        }
    }
}

impl Window {
    fn selected(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    fn tab(&self, id: u64) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    fn tab_pos(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = text.into();
        refresh(self.hwnd);
    }

    /// Every live control that shows document text.
    fn editors(&self) -> impl Iterator<Item = HWND> + '_ {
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
    fn wrap_for(&mut self, very_long: bool) {
        if very_long && !self.wrap {
            self.wrap = true;
            self.auto_wrap = true;
            for edit in self.editors() {
                editor::set_view(edit, self.wrap, self.zoom);
            }
        }
    }

    fn selected_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    fn view_prefs(&self) -> ViewPrefs {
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

    fn has_banner(&self) -> bool {
        self.pending > 0
            || self.recovery_banner.is_some()
            || self
                .selected()
                .is_some_and(|t| t.disk_conflict || t.external_changed || t.is_read_only())
    }

    fn banner_height(&self) -> i32 {
        if self.has_banner() {
            self.chrome.banner_height()
        } else {
            0
        }
    }

    fn sync_pending_ui(&mut self) {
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
    fn cancel_open_batch(&mut self, batch_id: u64) -> bool {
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

    fn cancel_tab_requests(&mut self, tab_id: u64) -> bool {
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

    fn cancel_open_and_reload_requests(&mut self) -> bool {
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

    fn cancel_pending(&mut self) -> bool {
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

    fn start_progress_timer(&self) {
        unsafe { SetTimer(self.hwnd, PROGRESS_TIMER, PROGRESS_REFRESH_MS, None) };
    }

    fn stop_progress_timer_if_idle(&self) {
        let searching = self.selected().is_some_and(Tab::is_paged_searching);
        if self.pending == 0 && !searching {
            unsafe { KillTimer(self.hwnd, PROGRESS_TIMER) };
        }
    }

    fn schedule_validation(&self) {
        unsafe { SetTimer(self.hwnd, VALIDATE_TIMER, VALIDATE_DEBOUNCE_MS, None) };
    }

    /// A tab on screen that changed since it was last validated and coloured, the active one first.
    fn stale_pane(&self) -> Option<usize> {
        let left = self.split_left.and(self.left_tab()).map(|tab| tab.id);
        let right = self.right_tab_id();
        let shown = |tab: &Tab| Some(tab.id) == left || Some(tab.id) == right;
        let stale = |pos: &usize| self.tabs.get(*pos).is_some_and(|tab| tab.needs_validation);
        Some(self.active)
            .filter(stale)
            .or_else(|| (0..self.tabs.len()).find(|pos| stale(pos) && shown(&self.tabs[*pos])))
    }

    fn schedule_stale_pane(&self) {
        if self.stale_pane().is_some() {
            self.schedule_validation();
        }
    }

    fn active_gutter_width(&self) -> i32 {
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
enum RecoveryCloseChoice {
    Retry,
    SaveAs,
    Discard,
}

#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    contrast: Option<Palette>,
    save_prompts: VecDeque<i32>,
    save_paths: VecDeque<Option<PathBuf>>,
    recovery_choices: VecDeque<Option<RecoveryCloseChoice>>,
    conflict_reload_confirms: VecDeque<bool>,
    reopen_encoding_confirms: VecDeque<bool>,
    lossy_encoding_confirms: VecDeque<bool>,
    mixed_eol_confirms: VecDeque<bool>,
    altered_text_confirms: VecDeque<bool>,
    lossy_save_choices: VecDeque<LossySaveChoice>,
    picker_choices: VecDeque<Option<usize>>,
    relaunch_results: VecDeque<Result<(), String>>,
    relaunch_calls: Vec<PathBuf>,
    /// Collects the commands instead of running them.
    actions: Option<Vec<Action>>,
    alerts: Vec<String>,
    infos: Vec<(String, String)>,
}

struct App {
    instance: HINSTANCE,
    notify_hwnd: HWND,
    /// The last input was a key, not a click.
    keyboard_used: bool,
    instance_guard: Option<SingleInstanceGuard>,
    last_active_window: Option<u64>,
    windows: Vec<Window>,
    next_id: u64,
    main_thread: u32,
    send: Sender<Job>,
    receive: Receiver<Job>,
    validation_worker: ValidationWorker,
    format_options: FormatOptions,
    format_on_save: bool,
    update_channel: UpdateChannel,
    settings: Settings,
    session_dir: Option<PathBuf>,
    /// The session folder while another instance keeps the session.
    unowned_session: Option<PathBuf>,
    preserved_draft_ids: HashSet<String>,
    manifest_backup_failed: bool,
    recovery_alert: Option<String>,
    /// Why edits are not being backed up, until dismissed or resolved.
    autosave_alert: Option<String>,
    /// Consecutive failed snapshots, and when typing may trigger the next one.
    autosave_retry: Option<(u32, Instant)>,
    autosaving: Option<Autosaving>,
    dirty_since: Option<Instant>,
    checkpoint_max_interval: Duration,
    close_attempt: Option<CloseAttempt>,
    update_discarded_tabs: HashSet<u64>,
    shutting_down_for_update: bool,
    session_saved_for_shutdown: bool,
    available_update: Option<UpdateInfo>,
    pending_relaunch_exe: Option<PathBuf>,
    update_check_id: u64,
    checking_update: bool,
    installing_update: bool,
    deferred: VecDeque<ModalTask>,
    find_history: InputHistory,
    replace_history: InputHistory,
    nav_history: NavHistory,
    #[cfg(test)]
    test_hooks: TestHooks,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static PENDING_HANDOFFS: RefCell<Vec<Vec<PathBuf>>> = const { RefCell::new(Vec::new()) };
    static EN_CHANGE_PROBE: Cell<Option<HWND>> = const { Cell::new(None) };
    static EN_CHANGE_HIT: Cell<bool> = const { Cell::new(false) };
    /// UI-thread registry of dirty, unpersisted `(tab_id -> edit_hwnd)` pairs for panic-hook
    /// emergency flush without borrowing `APP` (which may already be mutably borrowed).
    static DIRTY_TABS: RefCell<HashMap<u64, HWND>> = RefCell::new(HashMap::new());
}

fn sync_dirty_tab(tab: &Tab) {
    let needs_flush = !tab.is_read_only()
        && tab.needs_recovery()
        && (tab.draft_id.is_none() || tab.saved_draft_seq != tab.draft_seq)
        && !tab.edit.is_null();
    let tab_id = tab.id;
    let edit = tab.edit;
    let _ = DIRTY_TABS.try_with(|map| {
        if let Ok(mut map) = map.try_borrow_mut() {
            if needs_flush {
                map.insert(tab_id, edit);
            } else {
                map.remove(&tab_id);
            }
        }
    });
}

fn unregister_dirty_tab(tab_id: u64) {
    let _ = DIRTY_TABS.try_with(|map| {
        if let Ok(mut map) = map.try_borrow_mut() {
            map.remove(&tab_id);
        }
    });
}

fn emergency_flush_from_registry(dir: &Path) -> usize {
    let mut entries = DIRTY_TABS
        .try_with(|map| {
            let map = map.try_borrow().ok()?;
            Some(
                map.iter()
                    .filter(|&(_, &hwnd)| !hwnd.is_null() && unsafe { IsWindow(hwnd) != 0 })
                    .map(|(&id, &hwnd)| (id, hwnd))
                    .collect::<Vec<_>>(),
            )
        })
        .ok()
        .flatten()
        .unwrap_or_default();
    if entries.is_empty() {
        return 0;
    }
    entries.sort_unstable_by_key(|&(id, _)| id);
    let drafts: Vec<(u64, String)> = entries
        .into_iter()
        .map(|(tab_id, hwnd)| (tab_id, editor::text(hwnd)))
        .collect();
    session::emergency_flush_drafts(dir, &drafts).len()
}

#[cfg(not(test))]
static CRASH_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
#[cfg(not(test))]
static CRASH_LOG_PATH_WIDE: std::sync::OnceLock<Vec<u16>> = std::sync::OnceLock::new();
#[cfg(not(test))]
static UI_THREAD_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
#[cfg(not(test))]
static CRASH_OWNS_SESSION: AtomicBool = AtomicBool::new(false);
#[cfg(not(test))]
static CRASH_HANDLING: AtomicBool = AtomicBool::new(false);

fn set_crash_owns_session(owns: bool) {
    #[cfg(not(test))]
    CRASH_OWNS_SESSION.store(owns, Ordering::Release);
    #[cfg(test)]
    let _ = owns;
}

#[cfg(not(test))]
fn format_panic_crash_entry(info: &std::panic::PanicHookInfo<'_>) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("<unnamed>");
    let location = info
        .location()
        .map_or_else(|| "<unknown>".to_string(), |loc| loc.to_string());
    let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    };
    let bt = std::backtrace::Backtrace::capture();
    format!(
        "=== PANIC ts={ts} version={} thread={thread_name} ===\nlocation: {location}\nmessage: {payload}\nbacktrace:\n{bt}\n\n",
        update::CURRENT_VERSION
    )
}

#[cfg(not(test))]
fn emergency_flush_on_ui_thread() -> usize {
    if !CRASH_OWNS_SESSION.load(Ordering::Acquire) {
        return 0;
    }
    let ui_tid = UI_THREAD_ID.load(Ordering::Acquire);
    if ui_tid == 0 || unsafe { GetCurrentThreadId() } != ui_tid {
        return 0;
    }
    let Some(dir) = CRASH_DIR.get() else {
        return 0;
    };
    emergency_flush_from_registry(dir)
}

#[cfg(not(test))]
mod seh {
    use super::*;
    use std::fmt::Write as _;
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE,
        OPEN_ALWAYS,
    };

    struct StackBuf<const N: usize> {
        buf: [u8; N],
        len: usize,
    }

    impl<const N: usize> StackBuf<N> {
        const fn new() -> Self {
            Self {
                buf: [0; N],
                len: 0,
            }
        }

        fn as_bytes(&self) -> &[u8] {
            &self.buf[..self.len]
        }
    }

    impl<const N: usize> std::fmt::Write for StackBuf<N> {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            let avail = N.saturating_sub(self.len);
            let take = s.len().min(avail);
            self.buf[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
            self.len += take;
            Ok(())
        }
    }

    #[repr(C)]
    struct ExceptionRecord {
        exception_code: u32,
        exception_flags: u32,
        exception_record: *mut ExceptionRecord,
        exception_address: *mut std::ffi::c_void,
        number_parameters: u32,
        exception_information: [usize; 15],
    }

    #[repr(C)]
    struct ExceptionPointers {
        exception_record: *mut ExceptionRecord,
        context_record: *mut std::ffi::c_void,
    }

    type UnhandledExceptionFilter =
        Option<unsafe extern "system" fn(*const ExceptionPointers) -> i32>;

    unsafe extern "system" {
        fn SetUnhandledExceptionFilter(
            lp_top_level_exception_filter: UnhandledExceptionFilter,
        ) -> UnhandledExceptionFilter;
        fn WriteFile(
            h_file: HANDLE,
            lp_buffer: *const u8,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }

    const EXCEPTION_CONTINUE_SEARCH: i32 = 0;

    unsafe extern "system" fn unhandled_exception_filter(info: *const ExceptionPointers) -> i32 {
        if CRASH_HANDLING.swap(true, Ordering::SeqCst) {
            return EXCEPTION_CONTINUE_SEARCH;
        }
        let (code, addr) = if !info.is_null() {
            let rec = unsafe { (*info).exception_record };
            if !rec.is_null() {
                unsafe { ((*rec).exception_code, (*rec).exception_address as usize) }
            } else {
                (0, 0)
            }
        } else {
            (0, 0)
        };
        if let Some(log_path_wide) = CRASH_LOG_PATH_WIDE.get() {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let mut buf = StackBuf::<192>::new();
            let _ = write!(
                buf,
                "=== SEH ts={ts} version={} code=0x{code:08X} addr=0x{addr:016X} ===\n\n",
                update::CURRENT_VERSION
            );
            let handle = unsafe {
                CreateFileW(
                    log_path_wide.as_ptr(),
                    FILE_APPEND_DATA,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    null(),
                    OPEN_ALWAYS,
                    FILE_ATTRIBUTE_NORMAL,
                    null_mut(),
                )
            };
            if handle != INVALID_HANDLE_VALUE {
                let data = buf.as_bytes();
                let mut written = 0u32;
                unsafe {
                    let _ = WriteFile(
                        handle,
                        data.as_ptr(),
                        data.len() as u32,
                        &mut written,
                        null_mut(),
                    );
                    CloseHandle(handle);
                }
            }
        }
        EXCEPTION_CONTINUE_SEARCH
    }

    pub(super) fn install() {
        unsafe {
            SetUnhandledExceptionFilter(Some(unhandled_exception_filter));
        }
    }
}

#[cfg(not(test))]
fn install_crash_handlers(data_dir: Option<PathBuf>, owns_session: bool) {
    UI_THREAD_ID.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    set_crash_owns_session(owns_session);
    if let Some(dir) = data_dir {
        let _ = std::fs::create_dir_all(&dir);
        let log_path = dir.join("crash.log");
        let _ = CRASH_LOG_PATH_WIDE.set(wide(&log_path));
        let _ = CRASH_DIR.set(dir);
    }
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !CRASH_HANDLING.swap(true, Ordering::SeqCst) {
            if let Some(dir) = CRASH_DIR.get() {
                let entry = format_panic_crash_entry(info);
                let _ = session::append_crash_log(dir, &entry);
            }
            let _ = emergency_flush_on_ui_thread();
            CRASH_HANDLING.store(false, Ordering::SeqCst);
        }
        prev_hook(info);
    }));
    seh::install();
}

pub fn run() {
    let launch = parse_launch_args(
        std::env::args_os().skip(1),
        std::env::current_dir().ok().as_deref(),
    );
    let Some(guard) = acquire_or_handoff(&launch) else {
        return;
    };
    let owns_session = guard.owns_session();
    if owns_session {
        update::cleanup_old_binary();
    }
    let mut app = match App::new() {
        Ok(mut app) => {
            app.instance_guard = Some(guard);
            app
        }
        Err(error) => {
            alert(null_mut(), error);
            return;
        }
    };
    #[cfg(not(test))]
    install_crash_handlers(app.session_dir.clone(), owns_session);
    unsafe {
        if app.restore_session(launch.paths).is_none() {
            alert(null_mut(), "Lightpad couldn't open its main window.");
            return;
        }
        #[cfg(not(test))]
        if let Some(reason) =
            crate::settings::data_dir_resolution().and_then(|r| r.fallback_reason.as_deref())
        {
            let owner = app.windows.first().map_or(null_mut(), |w| w.hwnd);
            app.push_alert(owner, reason);
        }
        #[cfg(all(not(test), not(debug_assertions)))]
        if let Ok(exe) = std::env::current_exe() {
            shell_assoc::heal_registration_if_moved(&exe);
        }
        app.spawn_startup_update_check();
        APP.with(|slot| slot.replace(Some(app)));
        with_app(|app| app.claim_handoff_title());
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            let consumed = with_app(|app| app.shortcut(&msg)).unwrap_or(false);
            if !consumed && msg.message != WORK_READY {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            with_app(App::sync_pane_focus);
            with_app(App::finish_jobs);
            drain_deferred();
            if with_app(|app| app.windows.is_empty()).unwrap_or(true) {
                break;
            }
        }
        APP.with(|slot| {
            if let Some(app) = slot.borrow_mut().take() {
                if !app.notify_hwnd.is_null() {
                    DestroyWindow(app.notify_hwnd);
                }
            }
        });
    }
}

fn with_app<T>(action: impl FnOnce(&mut App) -> T) -> Option<T> {
    // A window that outlives its thread's data gets its last messages without it.
    APP.try_with(|slot| Some(action(slot.try_borrow_mut().ok()?.as_mut()?)))
        .ok()
        .flatten()
}

fn probe_en_change<R>(edit: HWND, f: impl FnOnce() -> R) -> (R, bool) {
    EN_CHANGE_HIT.set(false);
    EN_CHANGE_PROBE.set(Some(edit));
    let res = f();
    EN_CHANGE_PROBE.set(None);
    (res, EN_CHANGE_HIT.take())
}

fn client(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rect) };
    rect
}

fn ui_text(hwnd: HWND) -> String {
    let mut buffer = vec![0; unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize + 1];
    let len = unsafe { GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

fn refresh(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, null(), 0) };
}

fn font(chrome: &Chrome, face: *const u16, size: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -chrome.scale(size),
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            face,
        )
    }
}

/// Decodes `%XX` escapes in a relative Markdown link (e.g. `my%20notes.md`).
fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(high << 4 | low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

unsafe fn register_window_class(
    class: &WNDCLASSEXW,
    err: &'static str,
) -> Result<(), &'static str> {
    if unsafe { RegisterClassExW(class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS } {
        return Err(err);
    }
    Ok(())
}

const EM_SETTABSTOPS_MSG: u32 = 0x00CB;
const MONITORINFOF_PRIMARY_FLAG: u32 = 1;

/// Converts a clamped tab width (1..=16 characters) into Win32 `EM_SETTABSTOPS` dialog units.
pub(crate) fn tab_stop_dialog_units(tab_width: u8) -> u32 {
    u32::from(crate::settings::clamp_tab_width(tab_width)) * 4
}

pub(super) fn apply_tab_width(edit: HWND, tab_width: u8) {
    let units = tab_stop_dialog_units(tab_width);
    message(edit, EM_SETTABSTOPS_MSG, 1, &units as *const u32 as isize);
}

fn rect_intersection_area(a: RECT, b: RECT) -> i64 {
    let x = (a.right.min(b.right) - a.left.max(b.left)).max(0) as i64;
    let y = (a.bottom.min(b.bottom) - a.top.max(b.top)).max(0) as i64;
    x * y
}

/// Pure multi-monitor clamping helper for saved window placement.
///
/// Ensures saved virtual-screen coordinates stay visible on a currently attached monitor work
/// area (`rcWork`), falling back to `primary_work` when a previously used monitor has been
/// disconnected or resized so the window never opens off-screen.
pub(crate) fn clamp_placement_to_work_areas(
    saved_x: Option<i32>,
    saved_y: Option<i32>,
    width: i32,
    height: i32,
    work_areas: &[RECT],
    primary_work: Option<RECT>,
) -> (Option<i32>, Option<i32>, i32, i32) {
    let fallback = primary_work.or_else(|| work_areas.first().copied());
    let (Some(x), Some(y)) = (saved_x, saved_y) else {
        if let Some(work) = fallback {
            let work_w = (work.right - work.left).max(1);
            let work_h = (work.bottom - work.top).max(1);
            return (
                None,
                None,
                width.min(work_w).max(1),
                height.min(work_h).max(1),
            );
        }
        return (None, None, width.max(1), height.max(1));
    };

    if work_areas.is_empty() && fallback.is_none() {
        return (Some(x), Some(y), width.max(1), height.max(1));
    }

    let saved_rect = RECT {
        left: x,
        top: y,
        right: x.saturating_add(width.max(1)),
        bottom: y.saturating_add(height.max(1)),
    };
    let min_vis_w = width.clamp(1, 120);
    let min_vis_h = height.clamp(1, 80);

    let best = work_areas
        .iter()
        .copied()
        .filter(|work| {
            let overlap_w =
                (saved_rect.right.min(work.right) - saved_rect.left.max(work.left)).max(0);
            let overlap_h =
                (saved_rect.bottom.min(work.bottom) - saved_rect.top.max(work.top)).max(0);
            let title_reachable = y >= work.top - 8 && y < work.bottom - min_vis_h.min(32);
            overlap_w >= min_vis_w && overlap_h >= min_vis_h && title_reachable
        })
        .max_by_key(|&work| rect_intersection_area(saved_rect, work))
        .or(fallback);

    let Some(target) = best else {
        return (Some(x), Some(y), width.max(1), height.max(1));
    };
    let work_w = (target.right - target.left).max(1);
    let work_h = (target.bottom - target.top).max(1);
    let clamped_w = width.min(work_w).max(1);
    let clamped_h = height.min(work_h).max(1);
    let max_x = (target.right - clamped_w).max(target.left);
    let max_y = (target.bottom - clamped_h).max(target.top);
    (
        Some(x.clamp(target.left, max_x)),
        Some(y.clamp(target.top, max_y)),
        clamped_w,
        clamped_h,
    )
}

unsafe extern "system" fn collect_monitor_work_area(
    monitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> i32 {
    let out = unsafe { &mut *(data as *mut (Vec<RECT>, Option<RECT>)) };
    let mut info: MONITORINFO = unsafe { zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
        out.0.push(info.rcWork);
        if info.dwFlags & MONITORINFOF_PRIMARY_FLAG != 0 {
            out.1 = Some(info.rcWork);
        }
    }
    1
}

fn enum_monitor_work_areas() -> (Vec<RECT>, Option<RECT>) {
    let mut out: (Vec<RECT>, Option<RECT>) = (Vec::new(), None);
    unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect_monitor_work_area),
            &mut out as *mut (Vec<RECT>, Option<RECT>) as LPARAM,
        );
    }
    out
}

fn monitor_work_area_for_rect(rect: RECT) -> Option<RECT> {
    let monitor = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_null() {
        return None;
    }
    let mut info: MONITORINFO = unsafe { zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    (unsafe { GetMonitorInfoW(monitor, &mut info) } != 0).then_some(info.rcWork)
}

fn clamp_window_pos(point: POINT, width: i32, height: i32, dpi: u32) -> (i32, i32) {
    let mut x = point.x - chrome::scale_dpi(140, dpi);
    let mut y = point.y - chrome::scale_dpi(22, dpi);
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    if !monitor.is_null() {
        let mut info: MONITORINFO = unsafe { zeroed() };
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            let work = info.rcWork;
            let max_x = (work.right - width).max(work.left);
            let max_y = (work.bottom - height).max(work.top);
            x = x.clamp(work.left, max_x);
            y = y.clamp(work.top, max_y);
        }
    }
    (x, y)
}

fn copy_to_clipboard(hwnd: HWND, text: &str) -> bool {
    let utf16 = wide(text);
    let bytes = utf16.len() * size_of::<u16>();
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if mem.is_null() {
            CloseClipboard();
            return false;
        }
        let ptr = GlobalLock(mem) as *mut u16;
        if ptr.is_null() {
            GlobalFree(mem);
            CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
        GlobalUnlock(mem);
        let ok = !SetClipboardData(CF_UNICODETEXT_CLIP, mem).is_null();
        if !ok {
            GlobalFree(mem);
        }
        CloseClipboard();
        ok
    }
}

fn init_win32_classes() -> Result<(HINSTANCE, u32, HWND), &'static str> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if LoadLibraryExW(w!("Msftedit.dll"), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32).is_null() {
            return Err("Lightpad couldn't load Windows Rich Edit.");
        }
        let instance = GetModuleHandleW(null());
        let mut icon = LoadImageW(
            instance,
            APP_ICON_ID as *const u16,
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        ) as HICON;
        if icon.is_null() {
            icon = LoadIconW(null_mut(), IDI_APPLICATION);
        }
        let mut icon_sm = LoadImageW(
            instance,
            APP_ICON_ID as *const u16,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_SHARED,
        ) as HICON;
        if icon_sm.is_null() {
            icon_sm = icon;
        }
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hIcon: icon,
            hIconSm: icon_sm,
            lpszClassName: w!("Lightpad.Main"),
            ..zeroed()
        };
        register_window_class(&class, "Lightpad couldn't register its window.")?;
        let notify_class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(notify_proc),
            hInstance: instance,
            lpszClassName: NOTIFY_CLASS_NAME,
            ..zeroed()
        };
        register_window_class(
            &notify_class,
            "Lightpad couldn't register its notification window.",
        )?;
        let toast_class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(toast_proc),
            hInstance: instance,
            lpszClassName: TOAST_CLASS_NAME,
            ..zeroed()
        };
        register_window_class(
            &toast_class,
            "Lightpad couldn't register its toast overlay.",
        )?;
        let notify_hwnd = CreateWindowExW(
            0,
            NOTIFY_CLASS_NAME,
            w!(""),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            instance,
            null(),
        );
        Ok((instance, GetCurrentThreadId(), notify_hwnd))
    }
}

fn create_main_hwnd(
    instance: HINSTANCE,
    window_width: i32,
    window_height: i32,
    at: Option<POINT>,
    saved_pos: Option<(i32, i32)>,
) -> Option<(HWND, Chrome)> {
    let initial_dpi = unsafe {
        let dc = GetDC(null_mut());
        if !dc.is_null() {
            let d = GetDeviceCaps(dc, LOGPIXELSX as i32).max(96) as u32;
            ReleaseDC(null_mut(), dc);
            d
        } else {
            96
        }
    };
    let raw_w = chrome::scale_dpi(window_width, initial_dpi);
    let raw_h = chrome::scale_dpi(window_height, initial_dpi);
    let (x, y, init_w, init_h) = if let Some(point) = at {
        let (cx, cy) = clamp_window_pos(point, raw_w, raw_h, initial_dpi);
        (cx, cy, raw_w, raw_h)
    } else if let Some((sx, sy)) = saved_pos {
        let (work_areas, primary_work) = enum_monitor_work_areas();
        let (cx, cy, cw, ch) = clamp_placement_to_work_areas(
            Some(sx),
            Some(sy),
            raw_w,
            raw_h,
            &work_areas,
            primary_work,
        );
        (
            cx.unwrap_or(CW_USEDEFAULT),
            cy.unwrap_or(CW_USEDEFAULT),
            cw,
            ch,
        )
    } else {
        (CW_USEDEFAULT, CW_USEDEFAULT, raw_w, raw_h)
    };
    let initial_title = format!("Lightpad v{}", update::CURRENT_VERSION);
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            w!("Lightpad.Main"),
            wide(&initial_title).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            x,
            y,
            init_w,
            init_h,
            null_mut(),
            null_mut(),
            instance,
            null(),
        )
    };
    if hwnd.is_null() {
        return None;
    }
    let actual_dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let chrome = Chrome::new(actual_dpi);
    if actual_dpi != initial_dpi {
        let mut rc = RECT::default();
        let target_w = chrome.scale(window_width);
        let target_h = chrome.scale(window_height);
        if unsafe { GetWindowRect(hwnd, &mut rc) } != 0 {
            let work = monitor_work_area_for_rect(RECT {
                left: rc.left,
                top: rc.top,
                right: rc.left + target_w,
                bottom: rc.top + target_h,
            });
            let areas: Vec<RECT> = work.into_iter().collect();
            let (cx, cy, cw, ch) = clamp_placement_to_work_areas(
                Some(rc.left),
                Some(rc.top),
                target_w,
                target_h,
                &areas,
                work,
            );
            unsafe {
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    cx.unwrap_or(rc.left),
                    cy.unwrap_or(rc.top),
                    cw,
                    ch,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        } else {
            unsafe {
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    0,
                    0,
                    target_w,
                    target_h,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    Some((hwnd, chrome))
}

fn create_window_children(
    hwnd: HWND,
    instance: HINSTANCE,
    fonts: &WindowFonts,
    dark: bool,
) -> (Controls, HWND, HWND, HWND) {
    let controls = Controls::new(hwnd, instance);
    let toast = unsafe {
        CreateWindowExW(
            0,
            TOAST_CLASS_NAME,
            w!(""),
            WS_CHILD | WS_CLIPSIBLINGS,
            0,
            0,
            0,
            0,
            hwnd,
            null_mut(),
            instance,
            null(),
        )
    };
    unsafe {
        DragAcceptFiles(hwnd, 1);
        theme_title_bar(hwnd, dark);
    }
    for control in controls.ui_handles() {
        message(control, WM_SETFONT, fonts.ui as usize, 1);
        editor::set_control_dark_theme(control, dark);
    }
    for control in controls.mono_handles() {
        message(control, WM_SETFONT, fonts.list as usize, 1);
        editor::set_control_dark_theme(control, dark);
    }
    // `preview` and `split_clone` are created lazily on first use.
    (controls, null_mut(), null_mut(), toast)
}

fn should_clear_split_clone(is_non_null: bool, has_clone_rev: bool, text_len: i32) -> bool {
    is_non_null && (has_clone_rev || text_len > 0)
}

#[cfg(test)]
fn needs_lazy_hwnd(is_null: bool, requested: bool) -> bool {
    is_null && requested
}

impl App {
    fn new() -> Result<Self, &'static str> {
        #[cfg(test)]
        editor::serialize_richedit_tests();
        #[cfg(test)]
        let settings = Settings::default();
        #[cfg(not(test))]
        let settings = Settings::load();
        let (instance, main_thread, notify_hwnd) = init_win32_classes()?;
        let (send, receive) = mpsc::channel();
        let format_options = FormatOptions {
            indent: settings.indent,
        };
        let format_on_save = settings.format_on_save;
        let update_channel = settings.update_channel;
        #[cfg(test)]
        let session_dir = None;
        #[cfg(not(test))]
        let session_dir = crate::settings::data_dir();
        #[cfg(not(test))]
        chrome::set_contrast(chrome::system_contrast());
        Ok(Self {
            instance,
            notify_hwnd,
            keyboard_used: false,
            instance_guard: None,
            last_active_window: None,
            windows: Vec::new(),
            next_id: 1,
            main_thread,
            send,
            receive,
            validation_worker: ValidationWorker::new(),
            format_options,
            format_on_save,
            update_channel,
            settings,
            session_dir,
            unowned_session: None,
            preserved_draft_ids: HashSet::new(),
            manifest_backup_failed: false,
            recovery_alert: None,
            autosave_alert: None,
            autosave_retry: None,
            autosaving: None,
            dirty_since: None,
            checkpoint_max_interval: AUTOSAVE_MAX_WAIT,
            close_attempt: None,
            update_discarded_tabs: HashSet::new(),
            shutting_down_for_update: false,
            session_saved_for_shutdown: false,
            available_update: None,
            pending_relaunch_exe: None,
            update_check_id: 0,
            checking_update: false,
            installing_update: false,
            deferred: VecDeque::new(),
            find_history: InputHistory::default(),
            replace_history: InputHistory::default(),
            nav_history: NavHistory::default(),
            #[cfg(test)]
            test_hooks: TestHooks::default(),
        })
    }

    /// Takes over what changed in one window since the last time. The next save writes it.
    fn take_view_prefs(&mut self, win_idx: usize) {
        let win = &mut self.windows[win_idx];
        let new = win.view_prefs();
        let old = std::mem::replace(&mut win.saved_prefs, new);
        old.merge_changes(new, &mut self.settings);
    }

    fn save_settings(&mut self) {
        self.settings.indent = self.format_options.indent;
        self.settings.format_on_save = self.format_on_save;
        self.settings.update_channel = self.update_channel;
        for index in 0..self.windows.len() {
            self.take_view_prefs(index);
        }
        if let Some(win) = self.windows.first() {
            let mut rc: RECT = unsafe { zeroed() };
            if unsafe { IsIconic(win.hwnd) == 0 && GetWindowRect(win.hwnd, &mut rc) != 0 } {
                let maximized = unsafe { IsZoomed(win.hwnd) != 0 };
                self.settings.window_maximized = maximized;
                if !maximized {
                    let dpi = unsafe { GetDpiForWindow(win.hwnd) }.max(96);
                    let unscale =
                        |px: i32| ((px as i64 * 96 + (dpi as i64 / 2)) / dpi as i64) as i32;
                    self.settings.window_x = Some(rc.left);
                    self.settings.window_y = Some(rc.top);
                    self.settings.window_width = unscale(rc.right - rc.left).clamp(600, 3840);
                    self.settings.window_height = unscale(rc.bottom - rc.top).clamp(360, 2160);
                }
            }
        }
        self.settings.sanitize();
        #[cfg(not(test))]
        self.settings.save();
    }

    pub(super) fn apply_preferences(
        &mut self,
        window_id: u64,
        draft: dialogs_custom::PreferencesDraft,
    ) {
        let prev_theme = self.settings.theme;
        let prev_font = self.settings.font_family.clone();
        let prev_tab_width = self.settings.tab_width;
        let prev_live_diag = self.settings.live_diagnostics;
        let prev_restore = self.settings.restore_session;
        draft.apply_to(&mut self.settings);
        self.settings.sanitize();
        let next_live_diag = self.settings.live_diagnostics;
        let next_restore = self.settings.restore_session;
        self.format_options.indent = self.settings.indent;
        self.format_on_save = self.settings.format_on_save;
        let aids = self.settings.visual_aids();
        let font_family = self.settings.font_family.clone();
        let tab_width = self.settings.tab_width;
        let font_changed = !prev_font.eq_ignore_ascii_case(&font_family);
        let tab_changed = prev_tab_width != tab_width;

        for win in &mut self.windows {
            win.visual_aids = aids;
            win.tab_width = tab_width;
            win.saved_prefs.visual_aids = aids;
            let new_fonts =
                font_changed.then(|| WindowFonts::with_font_family(&win.chrome, &font_family));
            for edit in win.editors() {
                editor::set_visual_aids(edit, aids);
                if let Some(fonts) = &new_fonts {
                    editor::set_font(edit, fonts.edit);
                }
                if tab_changed || font_changed {
                    apply_tab_width(edit, tab_width);
                }
            }
            if let Some(fonts) = new_fonts {
                if !win.preview.is_null() {
                    editor::set_font(win.preview, fonts.preview);
                }
                for control in win.controls.ui_handles() {
                    message(control, WM_SETFONT, fonts.ui as usize, 1);
                }
                for control in win.controls.mono_handles() {
                    message(control, WM_SETFONT, fonts.list as usize, 1);
                }
                win.fonts = fonts;
            }
            refresh(win.hwnd);
        }
        if prev_theme != self.settings.theme {
            self.apply_theme_to_windows(false);
        }
        let target_idx = self.index_by_id(window_id).unwrap_or(0);
        if prev_live_diag != next_live_diag {
            self.set_live_diagnostics(target_idx, next_live_diag);
        }
        if prev_restore != next_restore {
            self.set_restore_session(target_idx, next_restore);
        }
        self.save_settings();
        if let Some(win) = self
            .index_by_id(window_id)
            .and_then(|idx| self.windows.get_mut(idx))
        {
            win.set_notice("Preferences saved");
        }
    }

    /// The user's theme, or in high contrast whether Windows' own colours are dark.
    fn is_dark(&self) -> bool {
        chrome::contrast().map_or_else(|| self.settings.theme.is_dark(), |p| p.is_dark())
    }

    /// Reads the high-contrast setting. Tests inject it instead.
    fn system_contrast(&self) -> Option<Palette> {
        #[cfg(test)]
        return self.test_hooks.contrast;
        #[cfg(not(test))]
        chrome::system_contrast()
    }

    fn apply_theme_to_windows(&mut self, force: bool) {
        let dark = self.is_dark();
        let mut any = false;
        for win in &mut self.windows {
            if force || win.dark != dark {
                win.apply_theme(dark);
                any = true;
            }
        }
        if any {
            self.validation_worker.cancel_current();
            self.schedule_all_stale_panes();
        }
    }

    fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.settings.theme = mode;
        self.apply_theme_to_windows(false);
        self.save_settings();
    }

    fn refresh_system_theme(&mut self) {
        let changed = chrome::set_contrast(self.system_contrast());
        if !changed && self.settings.theme != ThemeMode::System {
            return;
        }
        self.apply_theme_to_windows(changed);
    }

    fn retire_draft(&self, draft_id: &str) {
        if !self.preserved_draft_ids.contains(draft_id) {
            if let Some(dir) = &self.session_dir {
                session::retire_draft(dir, draft_id);
            }
        }
    }

    fn queue_picker(&mut self, win_idx: usize, kind: PickerKind) {
        let window_id = self.windows[win_idx].id;
        self.deferred
            .push_back(ModalTask::ShowPicker { window_id, kind });
    }

    /// Syncs a search or replace edit box's text back into the active tab's search state,
    /// enabling multiline mode if line breaks were entered, and scheduling live search for queries.
    fn sync_search_input_change(&mut self, win_idx: usize, control: HWND, is_query: bool) {
        let window = &mut self.windows[win_idx];
        let panel = window.panel();
        let raw = ui_text(control);
        let normalized = search::normalize_newlines(&raw);
        if let Some(tab) = window.selected_mut() {
            if is_query && panel != Panel::GoTo {
                tab.search.query = normalized;
                self.find_history.reset_cursor();
            } else if !is_query {
                tab.search.replacement = normalized;
                self.replace_history.reset_cursor();
            }
        }
        if matches!(panel, Panel::Find | Panel::Replace)
            && !window.multiline_search()
            && (raw.contains('\n') || raw.contains('\r'))
        {
            if let Some(tab) = window.selected_mut() {
                tab.search.multiline = true;
            }
            message(window.controls.multiline, BM_SETCHECK, 1, 0);
            window.update_panel_hint();
            window.layout();
        }
        if is_query && matches!(panel, Panel::Find | Panel::Replace) {
            window.schedule_live_search();
        }
    }

    fn schedule_all_stale_panes(&self) {
        for window in &self.windows {
            window.schedule_stale_pane();
        }
    }

    /// Brings everything that depends on a tab's text up to date after `edit` changed.
    /// Every edit to an open document goes through here, whoever made it.
    /// Returns what changed in the split clone, if it shows that tab.
    fn text_changed(&mut self, win_idx: usize, edit: HWND) -> Option<editor::Change> {
        self.session_saved_for_shutdown = false;
        let live_diagnostics = self.settings.live_diagnostics;
        let window = self.windows.get_mut(win_idx)?;
        editor::text_edited(edit);
        let pane = edit;
        let edit = if !window.split_clone.is_null() && edit == window.split_clone {
            window.take_clone_edit()?
        } else {
            edit
        };
        let pos = window.tabs.iter().position(|tab| tab.edit == edit)?;
        let tab = &mut window.tabs[pos];
        tab.edit_seq += 1;
        tab.draft_seq += 1;
        tab.validation_seq += 1;
        tab.needs_validation = true;
        if !live_diagnostics {
            tab.validation = ValidationState::Idle;
        }
        tab.refresh_untitled_label();
        sync_dirty_tab(tab);
        let tab_id = tab.id;
        let change = window.sync_clone();
        let offset = editor::selection(pane).start;
        if window.active_gutter_width() != window.gutter_width {
            window.layout();
        }
        window.update_title();
        window.schedule_stale_pane();
        self.nav_history.record_edit(NavLocation { tab_id, offset });
        self.mark_search_results_stale(tab_id);
        self.schedule_autosave(win_idx);
        change
    }

    fn on_editor_changed(&mut self, win_idx: usize, edit: HWND) -> Option<editor::Change> {
        let window = self.windows.get_mut(win_idx)?;
        if edit == window.active_edit() || window.selected().is_some_and(|tab| tab.edit == edit) {
            window.notice.clear();
        }
        self.text_changed(win_idx, edit)
    }

    fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn index(&self, hwnd: HWND) -> Option<usize> {
        self.windows.iter().position(|window| window.hwnd == hwnd)
    }

    fn index_by_id(&self, id: u64) -> Option<usize> {
        self.windows.iter().position(|window| window.id == id)
    }

    fn refresh_all(&self) {
        for window in &self.windows {
            refresh(window.hwnd);
        }
    }

    fn update_label(&self) -> Option<String> {
        self.available_update
            .as_ref()
            .map(|info| format!("↑ v{}", info.version))
            .or_else(|| {
                self.pending_relaunch_exe
                    .as_ref()
                    .map(|_| "↑ Restart".to_string())
            })
    }

    fn push_alert(&mut self, hwnd: HWND, text: impl Into<String>) {
        self.deferred.push_back(ModalTask::Alert {
            hwnd,
            text: text.into(),
        });
    }

    fn new_window(&mut self, blank: bool, at: Option<POINT>) -> Option<usize> {
        let saved_pos = if self.windows.is_empty() && at.is_none() {
            self.settings.window_x.zip(self.settings.window_y)
        } else {
            None
        };
        let (hwnd, chrome) = create_main_hwnd(
            self.instance,
            self.settings.window_width,
            self.settings.window_height,
            at,
            saved_pos,
        )?;
        let dark = self.is_dark();
        let palette = Palette::for_theme(dark);
        let fonts = WindowFonts::with_font_family(&chrome, &self.settings.font_family);
        let visual_aids = self.settings.visual_aids();
        let paper_brush = unsafe { CreateSolidBrush(palette.paper) };
        let input_brush = unsafe { CreateSolidBrush(palette.input_bg) };
        let (controls, preview, split_clone, toast) =
            create_window_children(hwnd, self.instance, &fonts, dark);
        let id = self.id();
        let index = self.windows.len();
        self.windows.push(Window {
            id,
            hwnd,
            chrome,
            fonts,
            paper_brush,
            input_brush,
            dark,
            tabs: Vec::new(),
            active: 0,
            first_tab: 0,
            closed_tabs: Vec::new(),
            controls,
            cross_tab_results: None,
            loaded_search_tab: None,
            syncing_search_ui: false,
            notice: String::new(),
            worker: self.worker(),
            pending: 0,
            open_batch: None,
            active_requests: HashMap::new(),
            recovery_banner: self.recovery_banner(),
            wrap: self.settings.wrap,
            auto_wrap: false,
            line_numbers: self.settings.line_numbers,
            syntax_highlight: self.settings.syntax_highlight,
            always_on_top: self.settings.always_on_top,
            gutter_width: 0,
            zoom: self.settings.zoom,
            hover: Hit::None,
            banner_focus: None,
            banner_key: None,
            open_menu: None,
            tracking_mouse: false,
            drag: None,
            preview,
            split_clone,
            split_mode: SplitMode::None,
            split_left: None,
            clone_focused: false,
            clone_tab: 0,
            clone_rev: None,
            markdown_preview: self.settings.markdown_preview,
            right_pane_shown: false,
            split_divider_x: 0,
            split_ratio: 0.5,
            dragging_split: false,
            split_divider_rect: RECT::default(),
            preview_cache_key: None,
            preview_has_content: false,
            preview_rendered: Rendered::default(),
            chord_pending: false,
            toast,
            toast_text: None,
            toasted: String::new(),
            visual_aids,
            tab_width: self.settings.tab_width,
            distraction_free_backup: None,
            comparison: None,
            comparing: false,
            pending_step: None,
            follow_timer: false,
            saved_prefs: ViewPrefs {
                wrap: self.settings.wrap,
                zoom: self.settings.zoom,
                line_numbers: self.settings.line_numbers,
                syntax_highlight: self.settings.syntax_highlight,
                always_on_top: self.settings.always_on_top,
                markdown_preview: self.settings.markdown_preview,
                visual_aids,
            },
            last_title: RefCell::new(String::new()),
        });
        if self.settings.always_on_top {
            self.windows[index].apply_always_on_top();
        }
        if blank {
            self.new_tab(index, None);
        }
        unsafe {
            ShowWindow(
                hwnd,
                if cfg!(test) {
                    SW_SHOWNOACTIVATE
                } else if self.windows.len() == 1 && self.settings.window_maximized {
                    SW_SHOWMAXIMIZED
                } else {
                    SW_SHOWNORMAL
                },
            )
        };
        self.windows[index].layout();
        self.windows[index].focus_editor();
        Some(index)
    }

    fn cancel_active_operation(&mut self, win_idx: usize) {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return;
        };
        let mut cancelled_any = false;
        let had_open = window.pending > 0 || window.open_batch.is_some();
        let active_tab_id = window.selected().map(|t| t.id);
        let active_tab_searching = window.selected().is_some_and(Tab::is_paged_searching);
        if had_open && window.cancel_open_and_reload_requests() {
            window.notice = "Open cancelled".into();
            cancelled_any = true;
        }
        if active_tab_searching {
            if let Some(tab_id) = active_tab_id {
                window.cancel_tab_requests(tab_id);
                window.notice = "Cancelling search…".into();
                cancelled_any = true;
            }
        }
        if cancelled_any {
            window.stop_progress_timer_if_idle();
            window.layout();
        }
    }

    #[cfg(test)]
    fn cancel_pending(&mut self, win_idx: usize) -> bool {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return false;
        };
        let cancelled_any = window.cancel_pending();
        if cancelled_any {
            window.stop_progress_timer_if_idle();
            window.layout();
        }
        cancelled_any
    }
}

#[cfg(test)]
mod placement_tests {
    use super::*;

    #[test]
    fn clamp_placement_keeps_visible_window_on_secondary_monitor() {
        let primary = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let secondary = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1040,
        };
        let res = clamp_placement_to_work_areas(
            Some(2100),
            Some(120),
            1000,
            700,
            &[primary, secondary],
            Some(primary),
        );
        assert_eq!(res, (Some(2100), Some(120), 1000, 700));
    }

    #[test]
    fn clamp_placement_recovers_disconnected_monitor_to_primary() {
        let primary = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        // Window used to live on a secondary monitor at x=2500 that is now unplugged.
        let (x, y, w, h) = clamp_placement_to_work_areas(
            Some(2500),
            Some(150),
            1000,
            700,
            &[primary],
            Some(primary),
        );
        assert_eq!(x, Some(920));
        assert_eq!(y, Some(150));
        assert_eq!((w, h), (1000, 700));

        // Window larger than a smaller laptop screen clamps both size and origin.
        let small = RECT {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 720,
        };
        let (sx, sy, sw, sh) = clamp_placement_to_work_areas(
            Some(-1600),
            Some(-400),
            1600,
            900,
            &[small],
            Some(small),
        );
        assert_eq!((sx, sy, sw, sh), (Some(0), Some(0), 1280, 720));

        // Missing saved coordinates keep CW_USEDEFAULT intent while clamping oversized dimensions.
        let (nx, ny, nw, nh) =
            clamp_placement_to_work_areas(None, None, 1600, 900, &[small], Some(small));
        assert_eq!((nx, ny, nw, nh), (None, None, 1280, 720));
    }

    #[test]
    fn tab_stop_dialog_units_clamps_safely() {
        assert_eq!(tab_stop_dialog_units(0), 4);
        assert_eq!(tab_stop_dialog_units(2), 8);
        assert_eq!(tab_stop_dialog_units(4), 16);
        assert_eq!(tab_stop_dialog_units(8), 32);
        assert_eq!(tab_stop_dialog_units(99), 64);
    }
}

#[cfg(test)]
mod tests;
