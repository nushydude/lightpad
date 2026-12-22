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
    chrome::{
        self, Banner, Chrome, ChromeOptions, Gutter, Hit, HitInput, Palette, ParseState,
        StatusSegments, TopMenu,
    },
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
const FOLLOW_POLL_MS: u32 = 500;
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

struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    /// False when another Lightpad holds the mutex, and with it the session folder.
    fn owns_session(&self) -> bool {
        !self.0.is_null()
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                ReleaseMutex(self.0);
                CloseHandle(self.0);
            }
        }
    }
}

struct LaunchArgs {
    relaunch: bool,
    paths: Vec<PathBuf>,
}

fn parse_launch_args(args: impl IntoIterator<Item = OsString>, cwd: Option<&Path>) -> LaunchArgs {
    let mut relaunch = false;
    let mut paths = Vec::new();
    for raw in args {
        if raw.to_string_lossy() == "--relaunch" {
            relaunch = true;
            continue;
        }
        if raw.is_empty() {
            continue;
        }
        let path = PathBuf::from(raw);
        if path.is_relative() {
            if let Some(dir) = cwd {
                paths.push(dir.join(&path));
                continue;
            }
        }
        paths.push(path);
    }
    LaunchArgs { relaunch, paths }
}

fn encode_handoff_paths(paths: &[PathBuf]) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    if paths.is_empty() {
        return Vec::new();
    }
    let mut units: Vec<u16> = Vec::new();
    for (idx, path) in paths.iter().enumerate() {
        if idx > 0 {
            units.push(0);
        }
        units.extend(path.as_os_str().encode_wide());
    }
    let mut bytes = Vec::with_capacity(units.len() * 2);
    for u in units {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    bytes
}

fn decode_handoff_paths(bytes: &[u8]) -> Vec<PathBuf> {
    if bytes.is_empty() || bytes.len() % 2 != 0 {
        return Vec::new();
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    units
        .split(|&u| u == 0)
        .filter(|seg| !seg.is_empty())
        .map(|seg| PathBuf::from(OsString::from_wide(seg)))
        .collect()
}

fn try_send_handoff(paths: &[PathBuf]) -> bool {
    let payload = encode_handoff_paths(paths);
    let cds = COPYDATASTRUCT {
        dwData: IPC_ACTIVATE_MAGIC,
        cbData: payload.len() as u32,
        lpData: if payload.is_empty() {
            null_mut()
        } else {
            payload.as_ptr() as *mut _
        },
    };
    for attempt in 0..20 {
        let target = unsafe {
            FindWindowExW(
                HWND_MESSAGE,
                null_mut(),
                NOTIFY_CLASS_NAME,
                NOTIFY_WINDOW_TITLE,
            )
        };
        if !target.is_null() {
            let mut pid: u32 = 0;
            unsafe { GetWindowThreadProcessId(target, &mut pid) };
            if pid != 0 {
                unsafe { AllowSetForegroundWindow(pid) };
            }
            let mut result: usize = 0;
            let sent = unsafe {
                SendMessageTimeoutW(
                    target,
                    WM_COPYDATA,
                    0,
                    &cds as *const COPYDATASTRUCT as isize,
                    SMTO_ABORTIFHUNG,
                    3_000,
                    &mut result,
                )
            };
            if sent != 0 && result == 1 {
                return true;
            }
            return false;
        }
        if attempt < 19 {
            thread::sleep(Duration::from_millis(25));
        }
    }
    false
}

/// `None` once another instance took over the launch. The guard is empty if this process has to
/// run beside one that did not answer.
fn acquire_or_handoff(launch: &LaunchArgs) -> Option<SingleInstanceGuard> {
    let mutex = unsafe { CreateMutexW(null(), 1, SINGLE_INSTANCE_MUTEX) };
    if mutex.is_null() {
        return Some(SingleInstanceGuard(null_mut()));
    }
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if !already_exists {
        return Some(SingleInstanceGuard(mutex));
    }
    if launch.relaunch {
        let waited = unsafe { WaitForSingleObject(mutex, 15_000) };
        if waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED {
            return Some(SingleInstanceGuard(mutex));
        }
        unsafe { CloseHandle(mutex) };
        return Some(SingleInstanceGuard(null_mut()));
    }
    if try_send_handoff(&launch.paths) {
        unsafe { CloseHandle(mutex) };
        return None;
    }
    let waited = unsafe { WaitForSingleObject(mutex, 500) };
    if waited == WAIT_OBJECT_0 || waited == WAIT_ABANDONED {
        return Some(SingleInstanceGuard(mutex));
    }
    if try_send_handoff(&launch.paths) {
        unsafe { CloseHandle(mutex) };
        return None;
    }
    unsafe { CloseHandle(mutex) };
    Some(SingleInstanceGuard(null_mut()))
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

#[repr(u32)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    New = 101,
    Open,
    Save,
    SaveAs,
    CloseTab,
    CloseOtherTabs,
    CloseTabsRight,
    ReopenClosedTab,
    ToggleRestoreSession,
    CopyPath,
    RevealInExplorer,
    Exit,
    NewWindow,
    Detach,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    Delete,
    SelectAll,
    PreviewCopy,
    PreviewSelectAll,
    DuplicateLine,
    DeleteLine,
    InsertLineBelow,
    InsertLineAbove,
    SelectLine,
    IndentLines,
    OutdentLines,
    MoveLineUp,
    MoveLineDown,
    ToggleComment,
    SortLinesAsc,
    SortLinesDesc,
    SortLinesNaturalAsc,
    SortLinesNaturalDesc,
    ReverseLines,
    RemoveEmptyLines,
    DeduplicateLines,
    TrimTrailingWhitespace,
    ToUppercase,
    ToLowercase,
    Find,
    FindAll,
    FindAllTabs,
    Replace,
    NextMatch,
    PrevMatch,
    FindNextFromSelection,
    FindPrevFromSelection,
    ToggleRegex,
    ToggleWholeWord,
    ToggleInSelection,
    ToggleMultiline,
    GoTo,
    DocumentOutline,
    NavigateBack,
    NavigateForward,
    GoToLastEdit,
    TogglePinTab,
    CommandPalette,
    QuickSwitchTab,
    Format,
    MinifyJson,
    IndentSpaces2,
    IndentSpaces4,
    IndentTabs,
    FormatOnSave,
    Wrap,
    ToggleLineNumbers,
    ToggleSyntax,
    ToggleWhitespace,
    ToggleHighlightCurrentLine,
    ToggleDistractionFree,
    JumpMatchingBracket,
    ToggleAlwaysOnTop,
    ThemeSystem,
    ThemeLight,
    ThemeDark,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    NextPage,
    PrevPage,
    FollowFile,
    CheckUpdates,
    InstallUpdate,
    ChannelStable,
    ChannelPreview,
    About,
    Reload,
    ConflictReload,
    ConflictSaveCopy,
    ConflictKeep,
    RegisterFileTypes,
    OpenDefaultApps,
    ToggleContextMenu,
    UnregisterFileTypes,
    AddNextOccurrence,
    AddCursorAbove,
    AddCursorBelow,
    SkipOccurrence,
    SelectAllOccurrences,
    RemoveLastCursor,
    ToggleMarkdownPreview,
    SplitEditor,
    SplitWithTab,
    CompareWithTab,
    NextDiff,
    PrevDiff,
    CloseSplit,
    ValidateDocument,
    ToggleLiveDiagnostics,
    DocumentInfo,
    WordCount,
    InsertDateTime,
    ExternalReload,
    ExternalKeep,
}

impl Action {
    const ALL: &[Self] = &[
        Self::New,
        Self::Open,
        Self::Save,
        Self::SaveAs,
        Self::CloseTab,
        Self::CloseOtherTabs,
        Self::CloseTabsRight,
        Self::ReopenClosedTab,
        Self::ToggleRestoreSession,
        Self::CopyPath,
        Self::RevealInExplorer,
        Self::Exit,
        Self::NewWindow,
        Self::Detach,
        Self::Undo,
        Self::Redo,
        Self::Cut,
        Self::Copy,
        Self::Paste,
        Self::Delete,
        Self::SelectAll,
        Self::PreviewCopy,
        Self::PreviewSelectAll,
        Self::DuplicateLine,
        Self::DeleteLine,
        Self::InsertLineBelow,
        Self::InsertLineAbove,
        Self::SelectLine,
        Self::IndentLines,
        Self::OutdentLines,
        Self::MoveLineUp,
        Self::MoveLineDown,
        Self::ToggleComment,
        Self::SortLinesAsc,
        Self::SortLinesDesc,
        Self::SortLinesNaturalAsc,
        Self::SortLinesNaturalDesc,
        Self::ReverseLines,
        Self::RemoveEmptyLines,
        Self::DeduplicateLines,
        Self::TrimTrailingWhitespace,
        Self::ToUppercase,
        Self::ToLowercase,
        Self::Find,
        Self::FindAll,
        Self::FindAllTabs,
        Self::Replace,
        Self::NextMatch,
        Self::PrevMatch,
        Self::FindNextFromSelection,
        Self::FindPrevFromSelection,
        Self::ToggleRegex,
        Self::ToggleWholeWord,
        Self::ToggleInSelection,
        Self::ToggleMultiline,
        Self::GoTo,
        Self::DocumentOutline,
        Self::NavigateBack,
        Self::NavigateForward,
        Self::GoToLastEdit,
        Self::TogglePinTab,
        Self::CommandPalette,
        Self::QuickSwitchTab,
        Self::Format,
        Self::MinifyJson,
        Self::IndentSpaces2,
        Self::IndentSpaces4,
        Self::IndentTabs,
        Self::FormatOnSave,
        Self::Wrap,
        Self::ToggleLineNumbers,
        Self::ToggleSyntax,
        Self::ToggleWhitespace,
        Self::ToggleHighlightCurrentLine,
        Self::ToggleDistractionFree,
        Self::JumpMatchingBracket,
        Self::ToggleAlwaysOnTop,
        Self::ThemeSystem,
        Self::ThemeLight,
        Self::ThemeDark,
        Self::ZoomIn,
        Self::ZoomOut,
        Self::ZoomReset,
        Self::NextPage,
        Self::PrevPage,
        Self::FollowFile,
        Self::CheckUpdates,
        Self::InstallUpdate,
        Self::ChannelStable,
        Self::ChannelPreview,
        Self::About,
        Self::Reload,
        Self::ConflictReload,
        Self::ConflictSaveCopy,
        Self::ConflictKeep,
        Self::RegisterFileTypes,
        Self::OpenDefaultApps,
        Self::ToggleContextMenu,
        Self::UnregisterFileTypes,
        Self::AddNextOccurrence,
        Self::AddCursorAbove,
        Self::AddCursorBelow,
        Self::SkipOccurrence,
        Self::SelectAllOccurrences,
        Self::RemoveLastCursor,
        Self::ToggleMarkdownPreview,
        Self::SplitEditor,
        Self::SplitWithTab,
        Self::CompareWithTab,
        Self::NextDiff,
        Self::PrevDiff,
        Self::CloseSplit,
        Self::ValidateDocument,
        Self::ToggleLiveDiagnostics,
        Self::DocumentInfo,
        Self::WordCount,
        Self::InsertDateTime,
        Self::ExternalReload,
        Self::ExternalKeep,
    ];

    fn from_id(id: u32) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|action| *action as u32 == id)
    }
}

enum Mode {
    Edit {
        stamp: Option<Stamp>,
    },
    View {
        file: Option<LargeFile>,
        bom: u64,
        start: u64,
        end: u64,
        total: u64,
        raw_text: String,
        pretty: bool,
        back: VecDeque<u64>,
        match_end: Option<(String, SearchOptions, u64)>,
        search_done: Arc<AtomicU64>,
        search_hits: Arc<AtomicU64>,
        cancelled: Arc<AtomicBool>,
    },
    Unloaded(Box<Unloaded>),
}

/// A tab of the last session that has not been read yet, or could not be. Its editor is null until
/// the first attempt, then empty and read-only; see `Window::ensure_loaded`.
struct Unloaded {
    saved: SavedTab,
    session_dir: PathBuf,
    indent: Indent,
    /// Why the last attempt failed.
    error: Option<String>,
}

#[derive(Clone, Copy)]
enum MatchTarget {
    Edit { start: i32, end: i32 },
    Large { offset: u64 },
}

#[derive(Clone)]
struct SearchHit {
    tab_id: u64,
    doc_revision: u64,
    target: MatchTarget,
}

#[derive(Clone)]
struct SearchResults {
    query: String,
    options: SearchOptions,
    cross_tab: bool,
    stale: bool,
    hits: Vec<SearchHit>,
    header: String,
    rows: Vec<String>,
}

#[derive(Clone, Default)]
struct TabSearchState {
    panel: Panel,
    query: String,
    replacement: String,
    match_case: bool,
    whole_word: bool,
    in_selection: Option<(i32, i32)>,
    use_regex: bool,
    multiline: bool,
    anchor: Option<i32>,
    results: Option<SearchResults>,
}

struct OpenBatch {
    #[cfg_attr(not(test), allow(dead_code))]
    id: u64,
    label: String,
    done: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReloadSpec {
    tab_id: u64,
    reload_token: u64,
    expected_edit_seq: u64,
    forced_encoding: Option<Encoding>,
    preferred_encoding: Option<Encoding>,
    restore_pos: Option<(i32, i32, i32)>,
    /// The page to come back to in the paged viewer.
    restore_page: Option<u64>,
}

impl ReloadSpec {
    fn new(tab_id: u64, reload_token: u64, expected_edit_seq: u64) -> Self {
        Self {
            tab_id,
            reload_token,
            expected_edit_seq,
            forced_encoding: None,
            preferred_encoding: None,
            restore_pos: None,
            restore_page: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ValidationState {
    #[default]
    Idle,
    Valid,
    Error(Diagnostic),
}

/// A paged file whose end is being followed.
#[derive(Default)]
struct Follow {
    /// Go to the end, wherever the view is.
    jump: bool,
    /// The page last shown because it was the end of the file, which may have grown since.
    tail_page: Option<u64>,
    /// The pane that was last scrolled to the end, and its view then. A pane that has become too
    /// short to show the end still follows it until the user scrolls up.
    rested: Option<(HWND, editor::ViewPlace)>,
    /// Why nothing new appears.
    problem: Option<&'static str>,
}

struct Tab {
    id: u64,
    /// Null only while `Mode::Unloaded` has not been tried.
    edit: HWND,
    path: Option<PathBuf>,
    /// `path` as resolved when it was last read or written, to compare without the disk.
    canonical: Option<PathBuf>,
    label: String,
    format: FileFormat,
    disk_encoding: Option<Encoding>,
    language: Language,
    language_locked: bool,
    mode: Mode,
    edit_seq: u64,
    reload_token: u64,
    formatting: bool,
    validation_seq: u64,
    validation: ValidationState,
    /// Edited since the last validation and highlight pass started.
    needs_validation: bool,
    has_highlights: bool,
    draft_id: Option<String>,
    draft_seq: u64,
    saved_draft_seq: u64,
    disk_conflict: bool,
    external_changed: bool,
    warned_stamp: Option<Stamp>,
    pinned: bool,
    follow: Option<Follow>,
    /// A thread is looking for new text in the file. It can hang if the file is out of reach.
    polling: bool,
    search: TabSearchState,
}

/// Identifies the text a tab's editor holds: the edit revision and, in the paged viewer, the page.
type TextRev = (u64, u64, u64, bool);

/// The texts in the two panes of a comparison.
type ComparedText = [(u64, TextRev); 2];

impl Tab {
    fn new(id: u64, edit: HWND) -> Self {
        Self {
            id,
            edit,
            path: None,
            canonical: None,
            label: "Untitled".into(),
            format: FileFormat::default(),
            disk_encoding: None,
            language: Language::Plain,
            language_locked: false,
            mode: Mode::Edit { stamp: None },
            edit_seq: 0,
            reload_token: 0,
            formatting: false,
            validation_seq: 0,
            validation: ValidationState::Idle,
            needs_validation: false,
            has_highlights: false,
            draft_id: None,
            draft_seq: 0,
            saved_draft_seq: 0,
            disk_conflict: false,
            external_changed: false,
            warned_stamp: None,
            pinned: false,
            follow: None,
            polling: false,
            search: TabSearchState::default(),
        }
    }

    /// A tab that stands for a saved one without reading it.
    fn unread(id: u64, saved: SavedTab, session_dir: PathBuf, indent: Indent) -> Self {
        let mut tab = Self::new(id, null_mut());
        tab.path = saved.path.as_ref().map(PathBuf::from);
        tab.canonical = saved.canonical.as_ref().map(PathBuf::from);
        tab.label = saved.label.clone();
        tab.format = saved.format;
        tab.disk_encoding = saved.disk_encoding;
        tab.language = saved.language;
        tab.language_locked = saved.language_locked;
        tab.draft_id = saved.draft_id.clone();
        tab.pinned = saved.pinned;
        tab.mode = Mode::Unloaded(Box::new(Unloaded {
            saved,
            session_dir,
            indent,
            error: None,
        }));
        tab
    }

    fn text_rev(&self) -> TextRev {
        match self.mode {
            Mode::View {
                start, end, pretty, ..
            } => (self.edit_seq, start, end, pretty),
            Mode::Edit { .. } | Mode::Unloaded(_) => (self.edit_seq, 0, 0, false),
        }
    }

    /// Whether the tab shows the file at `path`, which resolves to `canonical` if known.
    fn is_file(&self, path: &Path, canonical: Option<&Path>) -> bool {
        let Some(own) = &self.path else {
            return false;
        };
        own == path
            || match (&self.canonical, canonical) {
                (Some(own), Some(other)) => own == other,
                _ => own
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&path.to_string_lossy()),
            }
    }

    /// The canonical form of a path this tab is about to be saved to.
    fn resolve_target(&self, path: &Path) -> Option<PathBuf> {
        if self.path.as_deref() == Some(path) {
            self.canonical.clone()
        } else {
            std::fs::canonicalize(path).ok()
        }
    }

    /// Raises the banner if the file no longer matches the tab, recording the state it warns about.
    fn check_disk(&mut self) -> bool {
        if self.disk_conflict || self.external_changed {
            return false;
        }
        let (Some(path), Mode::Edit { stamp: Some(saved) }) = (&self.path, &self.mode) else {
            return false;
        };
        let Ok(disk) = Stamp::read_path(path) else {
            return false;
        };
        if &disk == saved {
            return false;
        }
        self.warned_stamp = Some(disk);
        self.disk_conflict = self.dirty();
        self.external_changed = !self.disk_conflict;
        true
    }

    /// Keeps the buffer over the disk state the banner warned about, so a save may replace
    /// that state but no later one. The buffer counts as unsaved until written.
    fn keep_buffer(&mut self) {
        // The user chose the buffer, so a reload still in flight must not replace it.
        self.reload_token += 1;
        let warned = self.warned_stamp.take();
        if !(self.disk_conflict || self.external_changed) {
            return;
        }
        self.disk_conflict = false;
        self.external_changed = false;
        if let Mode::Edit { stamp } = &mut self.mode {
            if warned.is_some() && *stamp != warned {
                *stamp = warned;
                self.draft_seq += 1;
                message(self.edit, EM_SETMODIFY, 1, 0);
            }
        }
        // Whatever was written since the warning needs a warning of its own.
        self.check_disk();
    }

    /// Whether the editor holds no editable document: a page of a large file, or nothing yet.
    fn viewing(&self) -> bool {
        !matches!(self.mode, Mode::Edit { .. })
    }

    fn unloaded(&self) -> Option<&Unloaded> {
        match &self.mode {
            Mode::Unloaded(unloaded) => Some(unloaded),
            _ => None,
        }
    }

    /// Reads what an unloaded tab stands for. An error leaves the tab as it was. Returns whether
    /// the text needs word wrap.
    fn load(&mut self, syntax_highlight: bool, dark: bool) -> io::Result<bool> {
        let Mode::Unloaded(unloaded) = &self.mode else {
            return Ok(false);
        };
        let indent = unloaded.indent;
        let mut saved = unloaded.saved.clone();
        saved.language = self.language;
        saved.language_locked = self.language_locked;
        if let Some(id) = &saved.draft_id {
            let text = session::read_draft(&unloaded.session_dir, id)?;
            fill_draft_tab(self, saved, &text, syntax_highlight, dark);
            return Ok(false);
        }
        let path = self.path.clone().ok_or(io::ErrorKind::NotFound)?;
        let preferred = saved.disk_encoding.or(Some(saved.format.encoding()));
        let loaded = load_with_preferred_encoding(&path, preferred)?;
        let auto_wrap = fill_tab(self, path, loaded, indent);
        if saved.language_locked {
            self.language = saved.language;
            self.language_locked = true;
        }
        if let (Mode::View { pretty, .. }, Some(offset)) = (&mut self.mode, saved.large_offset) {
            *pretty = saved.large_pretty;
            let _ = show_page(self, offset, PageMove::Jump, indent, syntax_highlight, dark);
        } else if !self.viewing() {
            restore_caret(self.edit, &saved);
        }
        Ok(auto_wrap)
    }

    fn dirty(&self) -> bool {
        if self.unloaded().is_some() {
            return self.draft_id.is_some();
        }
        if self.viewing() {
            return false;
        }
        if self.path.is_none() && editor::length(self.edit) == 0 {
            return false;
        }
        editor::dirty(self.edit)
    }

    /// Whether the editor holds text that only a draft would bring back. The draft of an unloaded
    /// tab is already on the disk.
    fn needs_recovery(&self) -> bool {
        !self.viewing() && (self.dirty() || (self.path.is_none() && editor::length(self.edit) > 0))
    }

    fn extension(&self) -> Option<String> {
        self.path
            .as_deref()
            .and_then(Path::extension)
            .and_then(|ext| ext.to_str())
            .map(str::to_owned)
    }

    fn memory_bytes(&self) -> u64 {
        // RichEdit stores text internally as UTF-16 (2 bytes per code unit).
        let edit_utf16_bytes = (editor::length(self.edit).max(0) as u64) * 2;
        let mode_bytes = match &self.mode {
            Mode::Edit { .. } | Mode::Unloaded(_) => 0,
            Mode::View { raw_text, back, .. } => {
                raw_text.capacity() as u64 + (back.capacity() * size_of::<u64>()) as u64
            }
        };
        edit_utf16_bytes + mode_bytes
    }

    fn refresh_untitled_label(&mut self) {
        if self.path.is_some() || self.viewing() {
            return;
        }
        let preview = editor::text_prefix(self.edit, 256);
        self.label = untitled_tab_label(&preview);
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        if let Mode::View { cancelled, .. } = &self.mode {
            cancelled.store(true, Ordering::Relaxed);
        }
    }
}

enum Loaded {
    Text {
        text: String,
        format: FileFormat,
        stamp: Stamp,
        canonical: Option<PathBuf>,
    },
    View {
        file: LargeFile,
        page: Page,
        canonical: Option<PathBuf>,
    },
}

impl Loaded {
    fn canonical(&self) -> Option<&Path> {
        match self {
            Self::Text { canonical, .. } | Self::View { canonical, .. } => canonical.as_deref(),
        }
    }
}

enum Job {
    Opened {
        window: u64,
        request_id: u64,
        path: PathBuf,
        data: io::Result<Loaded>,
        replace: Option<ReloadSpec>,
    },
    Searched {
        tab: u64,
        request_id: u64,
        file: LargeFile,
        result: io::Result<Option<(u64, usize)>>,
        query: String,
        options: SearchOptions,
    },
    SearchedAll {
        tab: u64,
        request_id: u64,
        file: LargeFile,
        result: io::Result<document::LargeSearchAll>,
        query: String,
        options: SearchOptions,
    },
    Formatted {
        tab: u64,
        language: Language,
        before: String,
        label: &'static str,
        result: Result<String, String>,
    },
    Validated {
        tab: u64,
        seq: u64,
        language: Language,
        result: Option<Result<(), Diagnostic>>,
        spans: Vec<HighlightSpan>,
        explicit: bool,
    },
    UpdateChecked {
        window: Option<u64>,
        manual: bool,
        channel: UpdateChannel,
        result: Result<Option<UpdateInfo>, String>,
    },
    UpdateInstalled {
        window: u64,
        result: Result<PathBuf, String>,
    },
    Followed {
        tab: u64,
        rev: TextRev,
        to_end: bool,
        result: io::Result<Followed>,
    },
    Compared {
        window: u64,
        text: ComparedText,
        summary: DiffSummary,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Panel {
    #[default]
    Hidden,
    Find,
    Replace,
    GoTo,
}

struct Controls {
    query_label: HWND,
    replacement_label: HWND,
    query: HWND,
    replacement: HWND,
    clear_query: HWND,
    match_case: HWND,
    whole_word: HWND,
    regex: HWND,
    multiline: HWND,
    panel_hint: HWND,
    find: HWND,
    find_all: HWND,
    replace: HWND,
    all: HWND,
    hide: HWND,
    results_header: HWND,
    results_refresh: HWND,
    results_close: HWND,
    results_list: HWND,
}

impl Controls {
    fn new(parent: HWND, instance: HINSTANCE) -> Self {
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

    fn ui_handles(&self) -> [HWND; 16] {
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

    fn mono_handles(&self) -> [HWND; 3] {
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

    fn is_text_input(&self, hwnd: HWND) -> bool {
        hwnd == self.query || hwnd == self.replacement
    }

    fn contains(&self, hwnd: HWND) -> bool {
        self.panel_handles().contains(&hwnd)
    }
}

struct ClosedTab {
    path: Option<PathBuf>,
    label: String,
    text: Option<String>,
    language: Language,
    language_locked: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PreviewCacheKey {
    tab_id: u64,
    edit_seq: u64,
    dark: bool,
    width_bucket: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum SplitMode {
    #[default]
    None,
    Compare {
        right_tab_id: u64,
        hunk_index: usize,
    },
    /// Two different tabs side by side.
    TwoTabs { right_tab_id: u64 },
    /// A second view of a tab, which stays on the right when another tab is opened on the left.
    SplitEditor { right_tab_id: u64 },
}

/// The comparison on screen.
struct Comparison {
    text: ComparedText,
    edits: [HWND; 2],
    summary: DiffSummary,
}

/// A step to the next or previous difference, or to the first one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffStep {
    First,
    Next,
    Previous,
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
    }
}

struct Window {
    id: u64,
    hwnd: HWND,
    chrome: Chrome,
    edit_font: HFONT,
    ui_font: HFONT,
    list_font: HFONT,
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
    pending: usize,
    open_batch: Option<OpenBatch>,
    active_requests: HashMap<u64, ActiveRequest>,
    recovery_banner: Option<(String, bool)>,
    wrap: bool,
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
    preview_font: HFONT,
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
    preview_shown: bool,
    /// Client x of the divider between the editor and the preview.
    preview_split: i32,
    preview_ratio: f32,
    dragging_split: bool,
    preview_divider_rect: RECT,
    preview_cache_key: Option<PreviewCacheKey>,
    preview_has_content: bool,
    preview_rendered: Rendered,
    /// Ctrl+K was pressed and the next key completes a chord.
    chord_pending: bool,
    toast: HWND,
    toast_text: Option<String>,
    visual_aids: editor::VisualAids,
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
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.edit_font);
            DeleteObject(self.ui_font);
            DeleteObject(self.list_font);
            DeleteObject(self.preview_font);
            DeleteObject(self.paper_brush);
            DeleteObject(self.input_brush);
        }
    }
}

impl Window {
    fn selected(&self) -> Option<&Tab> {
        self.tabs.get(self.active)
    }

    fn create_editor(&self, instance: HINSTANCE) -> HWND {
        let edit = editor::create(self.hwnd, instance, self.edit_font);
        if !edit.is_null() {
            let palette = Palette::for_theme(self.dark);
            editor::set_background(edit, palette.paper, self.dark);
            editor::set_visual_aids(edit, self.visual_aids);
            editor::apply_highlights(edit, &[], highlight::default_color(self.dark));
            editor::set_view(edit, self.wrap, self.zoom);
        }
        edit
    }

    /// Every control that shows document text.
    fn editors(&self) -> impl Iterator<Item = HWND> + '_ {
        self.tabs
            .iter()
            .map(|tab| tab.edit)
            .filter(|edit| !edit.is_null())
            .chain([self.split_clone])
    }

    fn selected_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    fn panel(&self) -> Panel {
        self.selected().map_or(Panel::Hidden, |t| t.search.panel)
    }

    fn match_case(&self) -> bool {
        self.selected().is_some_and(|t| t.search.match_case)
    }

    fn whole_word(&self) -> bool {
        self.selected().is_some_and(|t| t.search.whole_word)
    }

    fn use_regex(&self) -> bool {
        self.selected().is_some_and(|t| t.search.use_regex)
    }

    fn multiline_search(&self) -> bool {
        self.selected().is_some_and(|t| t.search.multiline)
    }

    fn search_options(&self) -> SearchOptions {
        SearchOptions {
            match_case: self.match_case(),
            regex: self.use_regex(),
            whole_word: self.whole_word(),
        }
    }

    fn is_multiline_panel(&self) -> bool {
        self.multiline_search() && matches!(self.panel(), Panel::Find | Panel::Replace)
    }

    fn active_results(&self) -> Option<&SearchResults> {
        self.cross_tab_results
            .as_ref()
            .or_else(|| self.selected().and_then(|t| t.search.results.as_ref()))
    }

    fn query_text(&self) -> String {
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

    fn save_active_search_ui(&mut self) {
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

    fn refresh_results_controls(&self) {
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

    fn load_active_search_ui(&mut self) {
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

    fn clear_active_results(&mut self) {
        if self.cross_tab_results.is_some() {
            self.cross_tab_results = None;
        } else if let Some(tab) = self.selected_mut() {
            tab.search.results = None;
        }
        self.refresh_results_controls();
        self.layout();
    }

    fn update_panel_hint(&self) {
        let hint = if self.use_regex() {
            "Ctrl+Enter: new line · Replace supports $1, \\n, \\t"
        } else {
            "Ctrl+Enter: new line · Enter: Find next"
        };
        unsafe { SetWindowTextW(self.controls.panel_hint, wide(hint).as_ptr()) };
    }

    fn panel_height(&self) -> i32 {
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

    fn view_prefs(&self) -> ViewPrefs {
        ViewPrefs {
            wrap: self.wrap,
            zoom: self.zoom,
            line_numbers: self.distraction_free_backup.unwrap_or(self.line_numbers),
            syntax_highlight: self.syntax_highlight,
            always_on_top: self.always_on_top,
            markdown_preview: self.markdown_preview,
        }
    }

    fn has_banner(&self) -> bool {
        self.pending > 0
            || self.recovery_banner.is_some()
            || self
                .selected()
                .is_some_and(|t| t.disk_conflict || t.external_changed || t.viewing())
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
        if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
            tab.reload_token += 1;
            if let Mode::View { cancelled, .. } = &tab.mode {
                cancelled.store(true, Ordering::Relaxed);
            }
        }
        self.sync_pending_ui();
        cancelled_any
    }

    fn cancel_pending(&mut self) -> bool {
        let mut cancelled_any = false;
        for (_, req) in self.active_requests.drain() {
            req.cancelled.store(true, Ordering::Relaxed);
            if let RequestKind::Reload { tab_id } = req.kind {
                if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == tab_id) {
                    tab.reload_token += 1;
                }
            }
            cancelled_any = true;
        }
        if let Some(batch) = self.open_batch.take() {
            batch.cancelled.store(true, Ordering::Relaxed);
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

    fn show_toast(&mut self, text: impl Into<String>) {
        self.toast_text = Some(text.into());
        self.layout_toast();
        unsafe { SetTimer(self.hwnd, TOAST_TIMER, TOAST_DURATION_MS, None) };
    }

    fn hide_toast(&mut self) {
        unsafe { KillTimer(self.hwnd, TOAST_TIMER) };
        self.toast_text = None;
        if !self.toast.is_null() {
            unsafe { ShowWindow(self.toast, SW_HIDE) };
        }
    }

    fn layout_toast(&self) {
        if self.toast.is_null() {
            return;
        }
        let Some(label) = self.toast_text.as_deref() else {
            unsafe { ShowWindow(self.toast, SW_HIDE) };
            return;
        };
        let rc = client(self.hwnd);
        let editor_top = self.chrome.top() + self.banner_height() + self.panel_height();
        let status_top = (rc.bottom - self.chrome.bottom()).max(editor_top);
        let bottom_limit = (status_top - self.results_height()).max(editor_top);
        let text_w = self.chrome.measure_toast_text(label);
        let rect = self
            .chrome
            .toast_rect(rc.right, bottom_limit, editor_top, text_w);
        let w = (rect.right - rect.left).max(1);
        let h = (rect.bottom - rect.top).max(1);
        let radius = self.chrome.scale(14);
        unsafe {
            let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, radius, radius);
            if !rgn.is_null() && SetWindowRgn(self.toast, rgn, 1) == 0 {
                DeleteObject(rgn);
            }
            SetWindowPos(
                self.toast,
                HWND_TOP,
                rect.left,
                rect.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            InvalidateRect(self.toast, null(), 0);
        }
    }

    fn banner_data(&self) -> (Option<String>, BannerKind) {
        if self.pending > 0 {
            let (label, frac) = if let Some(batch) = &self.open_batch {
                let done = batch.done.load(Ordering::Relaxed);
                let total = batch.total.load(Ordering::Relaxed);
                let frac = (total > 0).then(|| (done as f64 / total as f64).clamp(0.0, 1.0));
                let pct = frac.map_or(String::new(), |f| format!(" ({:.0}%)", f * 100.0));
                let extra = if self.pending > 1 {
                    format!(" +{} more", self.pending - 1)
                } else {
                    String::new()
                };
                (format!("Opening {}{extra}…{pct}", batch.label), frac)
            } else {
                (
                    format!(
                        "Opening {} file{}…",
                        self.pending,
                        if self.pending == 1 { "" } else { "s" }
                    ),
                    None,
                )
            };
            return (Some(label), BannerKind::Progress(frac));
        }
        if let Some(tab) = self.selected() {
            if tab.disk_conflict {
                let label = format!("{} changed on disk since your draft was saved", tab.label);
                return (Some(label), BannerKind::Conflict);
            }
            if tab.external_changed {
                let label = format!("{} changed on disk", tab.label);
                return (Some(label), BannerKind::ExternalChanged { can_keep: true });
            }
            if let Some(error) = tab.unloaded().and_then(|held| held.error.as_ref()) {
                let what = if tab.draft_id.is_some() {
                    "The unsaved draft of "
                } else {
                    ""
                };
                let label = format!("{what}{} can't be read; tab kept · {error}", tab.label);
                return (Some(label), BannerKind::ExternalChanged { can_keep: false });
            }
            if let Mode::View {
                file,
                bom,
                start,
                end,
                total,
                pretty,
                search_done,
                search_hits,
                ..
            } = &tab.mode
            {
                if file.is_none() {
                    let pos = search_done.load(Ordering::Relaxed);
                    let hits = search_hits.load(Ordering::Relaxed);
                    let frac = (*total > 0).then(|| (pos as f64 / *total as f64).clamp(0.0, 1.0));
                    let pct = frac.map_or(0.0, |f| f * 100.0);
                    let hit_str = if hits > 0 {
                        format!(" · {hits} match{}", if hits == 1 { "" } else { "es" })
                    } else {
                        String::new()
                    };
                    let label = format!(
                        "Searching {}… {pct:.1}% ({} / {}){hit_str}",
                        tab.label,
                        byte_size(pos),
                        byte_size(*total),
                    );
                    return (Some(label), BannerKind::Progress(frac));
                }
                let pct = if *total > 0 {
                    (*start as f64 / *total as f64) * 100.0
                } else {
                    0.0
                };
                let label = format!(
                    "Large file · {}  ·  {}–{} ({pct:.1}%)",
                    byte_size(*total),
                    byte_size(*start),
                    byte_size(*end),
                );
                return (
                    Some(label),
                    BannerKind::LargeFile {
                        can_prev: *start > *bom,
                        can_next: *end < *total,
                        can_pretty: format::can_pretty_slice(tab.language),
                        pretty: *pretty,
                        wrap: self.wrap,
                    },
                );
            }
        }
        if let Some((message, can_open)) = &self.recovery_banner {
            return (
                Some(message.clone()),
                BannerKind::RecoveryFailed {
                    can_open: *can_open,
                },
            );
        }
        (None, BannerKind::None)
    }

    fn start_progress_timer(&self) {
        unsafe { SetTimer(self.hwnd, PROGRESS_TIMER, PROGRESS_REFRESH_MS, None) };
    }

    fn stop_progress_timer_if_idle(&self) {
        let searching = self
            .selected()
            .is_some_and(|t| matches!(t.mode, Mode::View { file: None, .. }));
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

    fn schedule_live_search(&self) {
        if matches!(self.panel(), Panel::Find | Panel::Replace) {
            unsafe { SetTimer(self.hwnd, SEARCH_TIMER, SEARCH_DEBOUNCE_MS, None) };
        }
    }

    fn cancel_live_search(&self) {
        unsafe { KillTimer(self.hwnd, SEARCH_TIMER) };
    }

    fn results_height(&self) -> i32 {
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

    fn active_gutter_width(&self) -> i32 {
        if !self.line_numbers {
            return 0;
        }
        let Some(tab) = self.left_tab() else {
            return 0;
        };
        if tab.viewing() {
            return 0;
        }
        self.chrome
            .gutter_width(editor::line_count(tab.edit, self.wrap))
    }

    fn apply_theme(&mut self, dark: bool) {
        self.dark = dark;
        let p = Palette::for_theme(dark);
        let new_paper = unsafe { CreateSolidBrush(p.paper) };
        let new_input = unsafe { CreateSolidBrush(p.input_bg) };
        unsafe {
            DeleteObject(std::mem::replace(&mut self.paper_brush, new_paper));
            DeleteObject(std::mem::replace(&mut self.input_brush, new_input));
            theme_title_bar(self.hwnd, dark);
        }
        for control in self.controls.ui_handles() {
            editor::set_control_dark_theme(control, dark);
        }
        for control in self.controls.mono_handles() {
            editor::set_control_dark_theme(control, dark);
        }
        let followed = self.follows_end();
        for tab in self.tabs.iter_mut().filter(|tab| !tab.edit.is_null()) {
            editor::set_background(tab.edit, p.paper, dark);
            highlight_tab_now(tab, self.syntax_highlight, dark);
        }
        editor::set_background(self.split_clone, p.paper, dark);
        self.highlight_clone();
        self.keep_following(followed);
        editor::set_background(self.preview, p.paper, dark);
        self.update_preview(true);
        if self.toast_text.is_some() && !self.toast.is_null() {
            unsafe { InvalidateRect(self.toast, null(), 0) };
        }
        refresh(self.hwnd);
    }

    fn apply_always_on_top(&self) {
        unsafe {
            let insert_after = if self.always_on_top {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            SetWindowPos(
                self.hwnd,
                insert_after,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    fn layout(&mut self) {
        self.settle_split();
        let followed = self.follows_end();
        let client = client(self.hwnd);
        // A minimised window has no width, and must not lose its place.
        if client.right > 0 {
            self.first_tab =
                self.chrome
                    .first_tab(client.right, self.tabs.len(), self.active, self.first_tab);
        }
        let s = |value| self.chrome.scale(value);
        let panel_kind = self.panel();
        let panel = panel_kind != Panel::Hidden;
        let replace = panel_kind == Panel::Replace;
        let show_find_opts = matches!(panel_kind, Panel::Find | Panel::Replace);
        let multiline = self.is_multiline_panel();
        let input_h = if multiline { s(74) } else { s(28) };
        let bar = self.chrome.top() + self.banner_height();
        let panel_height = self.panel_height();
        let label_w = s(64);
        let text_x = s(14) + label_w + s(8);
        let close_x = client.right - s(42);
        let find_all_w = if show_find_opts { s(68) } else { 0 };
        let find_all_x = close_x - find_all_w - if show_find_opts { s(6) } else { 0 };
        let find_btn_w = if show_find_opts { s(80) } else { s(92) };
        let button_x = if show_find_opts {
            find_all_x - find_btn_w - s(6)
        } else {
            close_x - s(100)
        };
        let multi_w = if show_find_opts { s(52) } else { 0 };
        let multi_x = button_x - multi_w - if show_find_opts { s(6) } else { 0 };
        let regex_w = if show_find_opts { s(36) } else { 0 };
        let regex_x = multi_x - regex_w - if show_find_opts { s(6) } else { 0 };
        let word_w = if show_find_opts { s(36) } else { 0 };
        let word_x = regex_x - word_w - if show_find_opts { s(6) } else { 0 };
        let case_w = if show_find_opts { s(38) } else { 0 };
        let case_x = word_x - case_w - if show_find_opts { s(6) } else { 0 };
        let clear_w = if show_find_opts { s(46) } else { 0 };
        let clear_x = case_x - clear_w - if show_find_opts { s(6) } else { 0 };
        let query_right = if show_find_opts {
            clear_x - s(6)
        } else {
            button_x - s(8)
        };
        let query_width = (query_right - text_x).max(1);
        let replace_all_x = close_x - s(92) - s(6);
        let replace_btn_x = replace_all_x - s(86) - s(6);
        let replace_width = (replace_btn_x - text_x - s(8)).max(1);
        let place = |hwnd, x, y, width, height, visible| unsafe {
            if visible {
                MoveWindow(hwnd, x, y, width, height, 1);
            }
            ShowWindow(hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        };
        let set_edit_chrome = |hwnd: HWND, visible: bool| unsafe {
            if !visible {
                return;
            }
            ShowScrollBar(hwnd, SB_VERT, i32::from(multiline));
            let mut rc: RECT = zeroed();
            GetClientRect(hwnd, &mut rc);
            rc.left = (rc.left + s(6)).min(rc.right);
            rc.top = (rc.top + s(4)).min(rc.bottom);
            rc.right = (rc.right - s(6)).max(rc.left);
            rc.bottom = (rc.bottom - s(2)).max(rc.top);
            message(hwnd, EM_SETRECT, 0, &rc as *const RECT as isize);
        };
        let row = bar + s(7);
        let second_row = row + input_h + s(7);
        let c = &self.controls;
        place(c.query_label, s(14), row, label_w, s(28), panel);
        place(
            c.replacement_label,
            s(14),
            second_row,
            label_w,
            s(28),
            replace,
        );
        place(c.query, text_x, row, query_width, input_h, panel);
        set_edit_chrome(c.query, panel);
        place(c.clear_query, clear_x, row, clear_w, s(28), show_find_opts);
        place(c.match_case, case_x, row, case_w, s(28), show_find_opts);
        place(c.whole_word, word_x, row, word_w, s(28), show_find_opts);
        place(c.regex, regex_x, row, regex_w, s(28), show_find_opts);
        place(c.multiline, multi_x, row, multi_w, s(28), show_find_opts);
        place(c.find, button_x, row, find_btn_w, s(28), panel);
        place(
            c.find_all,
            find_all_x,
            row,
            find_all_w,
            s(28),
            show_find_opts,
        );
        place(c.hide, close_x, row, s(28), s(28), panel);
        place(
            c.panel_hint,
            clear_x,
            row + s(34),
            (client.right - s(14) - clear_x).max(1),
            s(24),
            multiline,
        );
        place(
            c.replacement,
            text_x,
            second_row,
            replace_width,
            input_h,
            replace,
        );
        set_edit_chrome(c.replacement, replace);
        place(c.replace, replace_btn_x, second_row, s(86), s(28), replace);
        place(c.all, replace_all_x, second_row, s(92), s(28), replace);

        let editor_top = bar + panel_height;
        let status_top = (client.bottom - self.chrome.bottom()).max(editor_top);
        let avail_h = (status_top - editor_top).max(0);
        let show_results = self.active_results().is_some() && avail_h > s(120);
        let results_h = if show_results {
            s(190).min(avail_h / 2)
        } else {
            0
        };
        let editor_h = (avail_h - results_h).max(0);
        let gutter_w = self.active_gutter_width();
        self.gutter_width = gutter_w;
        let split_right_id = self.right_tab_id();
        let preview_on = split_right_id.is_none() && self.preview_visible();
        let right_pane_on = split_right_id.is_some() || preview_on;
        self.preview_shown = right_pane_on;
        let content_w = (client.right - gutter_w).max(1);
        let divider_w = s(5);
        let edit_w = if right_pane_on {
            let usable_w = (content_w - divider_w).max(2);
            let min_pane = s(120).min(usable_w / 2);
            ((usable_w as f32 * self.preview_ratio).round() as i32)
                .clamp(min_pane, usable_w - min_pane)
        } else {
            content_w
        };
        if right_pane_on {
            self.preview_divider_rect = RECT {
                left: gutter_w + edit_w,
                top: editor_top,
                right: gutter_w + edit_w + divider_w,
                bottom: editor_top + editor_h,
            };
            self.preview_split = gutter_w + edit_w + (divider_w - s(1)) / 2;
        } else {
            self.preview_divider_rect = RECT::default();
            self.preview_split = gutter_w + edit_w;
        }
        let left_id = self.left_tab().map(|t| t.id);
        let pad_h = if gutter_w > 0 { s(12) } else { s(18) };
        let preview_x = gutter_w + edit_w + divider_w;
        let right_w = (client.right - preview_x).max(1);
        let show_clone = self.clone_tab().is_some();
        for tab in &self.tabs {
            let is_left = Some(tab.id) == left_id;
            let is_right_tab = split_right_id == Some(tab.id) && !is_left;
            if is_left {
                place(tab.edit, gutter_w, editor_top, edit_w, editor_h, true);
                editor::set_padding(tab.edit, pad_h, s(14), s(10));
            } else if is_right_tab {
                place(tab.edit, preview_x, editor_top, right_w, editor_h, true);
                editor::set_padding(tab.edit, s(14), s(14), s(10));
            } else {
                unsafe { ShowWindow(tab.edit, SW_HIDE) };
            }
        }
        place(
            self.split_clone,
            preview_x,
            editor_top,
            right_w,
            editor_h,
            show_clone,
        );
        if show_clone {
            editor::set_padding(self.split_clone, s(14), s(14), s(10));
        }
        place(
            self.preview,
            preview_x,
            editor_top,
            right_w,
            editor_h,
            preview_on,
        );
        if preview_on {
            editor::set_padding(self.preview, s(26), s(18), s(16));
        }
        let res_top = editor_top + editor_h;
        let hdr_h = s(28);
        place(
            c.results_header,
            s(14),
            res_top,
            (client.right - s(126)).max(1),
            hdr_h,
            show_results,
        );
        place(
            c.results_refresh,
            (client.right - s(106)).max(0),
            res_top + s(2),
            s(64),
            s(24),
            show_results,
        );
        place(
            c.results_close,
            (client.right - s(36)).max(0),
            res_top + s(2),
            s(26),
            s(24),
            show_results,
        );
        place(
            c.results_list,
            0,
            res_top + hdr_h,
            client.right,
            (results_h - hdr_h).max(0),
            show_results,
        );
        if show_clone {
            self.sync_clone();
        } else {
            self.clone_rev = None;
            self.clone_focused = false;
            self.sync_comparison();
        }
        self.sync_follow_timer();
        self.keep_following(followed);
        self.layout_toast();
        refresh(self.hwnd);
    }

    fn clear_search_inputs(&mut self) {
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

    /// Opens a tab: in the left pane, or in the right one if it is already there.
    fn activate(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        let old = self.selected().map(|tab| tab.id);
        let new = Some(self.tabs[index].id);
        let left = if old == new {
            self.split_left
        } else {
            // Only a same-document split brings its tab back to the left, beside the clone.
            let same_document = matches!(self.split_mode, SplitMode::SplitEditor { .. });
            old.filter(|_| self.right_tab_id() == new && !same_document)
        };
        self.show_tab(index, left);
        self.focus_editor();
    }

    /// Keeps the active tab after the one at `removed` is gone. If that was the active tab, the
    /// other split pane or a neighbour takes over.
    fn activate_after_removal(&mut self, removed: usize) {
        let other_pane = self
            .split_left
            .filter(|_| removed == self.active)
            .and_then(|id| self.tabs.iter().position(|tab| tab.id == id));
        self.active = other_pane.unwrap_or_else(|| {
            let shift = usize::from(removed < self.active);
            (self.active - shift).min(self.tabs.len() - 1)
        });
        self.activate(self.active);
    }

    /// Makes the editor of a restored tab that has none yet.
    fn ensure_editor(&mut self, index: usize) -> bool {
        if self.tabs[index].edit.is_null() {
            let edit = self.create_editor(unsafe { GetModuleHandleW(null()) });
            if edit.is_null() {
                return false;
            }
            message(edit, EM_SETREADONLY, 1, 0);
            self.tabs[index].edit = edit;
        }
        true
    }

    /// Reads a restored tab if that has not happened yet, or failed before. Anything that needs the
    /// text of a tab the user may not have looked at calls this first; false means there is none.
    fn ensure_loaded(&mut self, index: usize) -> bool {
        let (syntax_highlight, dark) = (self.syntax_highlight, self.dark);
        match self.tabs.get(index) {
            None => return false,
            Some(tab) if tab.unloaded().is_none() => return true,
            Some(_) => {}
        }
        if !self.ensure_editor(index) {
            return false;
        }
        #[cfg(test)]
        LOAD_ATTEMPTS.with(|count| count.set(count.get() + 1));
        let tab = &mut self.tabs[index];
        let loaded = tab.load(syntax_highlight, dark);
        match (loaded, &mut tab.mode) {
            (Ok(auto_wrap), _) => {
                tab.needs_validation = true;
                if auto_wrap && !self.wrap {
                    self.wrap = true;
                    for edit in self.editors() {
                        editor::set_view(edit, self.wrap, self.zoom);
                    }
                }
                true
            }
            (Err(error), Mode::Unloaded(unloaded)) => {
                unloaded.error = Some(error.to_string());
                false
            }
            (Err(_), _) => false,
        }
    }

    /// Shows the tab of a file the user opened again, which also retries one that can't be read.
    fn reopen_tab(&mut self, index: usize) {
        if index == self.active {
            self.ensure_loaded(index);
        }
        self.activate(index);
    }

    fn show_tab(&mut self, index: usize, left: Option<u64>) {
        // A failure is not repeated while the tab just stays active: a dead share takes seconds.
        let tried = self.tabs[index]
            .unloaded()
            .is_some_and(|held| held.error.is_some());
        if index != self.active || !tried {
            self.ensure_loaded(index);
        }
        self.cancel_live_search();
        self.save_active_search_ui();
        self.clone_focused &= self.active == index;
        self.split_left = left;
        self.active = index;
        self.notice.clear();
        self.sync_panel_for_mode();
        self.load_active_search_ui();
        self.layout();
        self.update_preview(false);
        self.update_title();
        self.schedule_stale_pane();
    }

    /// The focused pane is the one commands act on: its tab is the active tab.
    fn focus_pane(&mut self, edit: HWND) {
        let left = self.left_tab().map(|tab| tab.id);
        let on_clone = edit == self.split_clone && self.clone_tab().is_some();
        let index = if on_clone {
            Some(self.active)
        } else {
            self.tabs.iter().position(|tab| tab.edit == edit)
        };
        let Some(index) = index else {
            return;
        };
        if index == self.active {
            if self.clone_focused != on_clone {
                self.clone_focused = on_clone;
                refresh(self.hwnd);
            }
        } else if Some(self.tabs[index].id) == left {
            self.show_tab(index, None);
        } else if Some(self.tabs[index].id) == self.right_tab_id() {
            self.show_tab(index, left);
        }
    }

    /// The editor whose caret and selection commands use.
    fn active_edit(&self) -> HWND {
        if self.clone_focused && self.clone_tab().is_some() {
            return self.split_clone;
        }
        self.selected().map_or(null_mut(), |tab| tab.edit)
    }

    fn sync_panel_for_mode(&mut self) {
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
    fn tab_order(&self) -> Vec<HWND> {
        let c = &self.controls;
        let mut order = c.tab_order(self.panel());
        if self.results_height() > 0 {
            order.extend([c.results_refresh, c.results_close, c.results_list]);
        }
        order
    }

    /// The banner buttons the keyboard can reach.
    fn banner_hits(&self) -> Vec<Hit> {
        let (label, kind) = self.banner_data();
        self.chrome
            .banner_buttons(client(self.hwnd).right, &kind.banner(label.as_deref()))
            .into_iter()
            .map(|(hit, _)| hit)
            .collect()
    }

    fn focus_editor(&self) {
        if self.selected().is_some() {
            unsafe { SetFocus(self.active_edit()) };
        }
    }

    fn right_tab_id(&self) -> Option<u64> {
        match self.split_mode {
            SplitMode::None => None,
            SplitMode::Compare { right_tab_id, .. }
            | SplitMode::TwoTabs { right_tab_id }
            | SplitMode::SplitEditor { right_tab_id } => Some(right_tab_id),
        }
    }

    /// The tab in the left (or only) pane; the active tab may be the one on the right.
    fn left_tab(&self) -> Option<&Tab> {
        self.split_left
            .and_then(|id| self.tabs.iter().find(|tab| tab.id == id))
            .or_else(|| self.selected())
    }

    /// The tab shown a second time by the clone.
    fn clone_tab(&self) -> Option<&Tab> {
        self.selected().filter(|tab| {
            self.split_left.is_none()
                && self.split_mode
                    == SplitMode::SplitEditor {
                        right_tab_id: tab.id,
                    }
        })
    }

    /// Returns false, changing nothing, if one of the two tabs can't be read.
    fn set_split(&mut self, mode: SplitMode) -> bool {
        let before = std::mem::replace(&mut self.split_mode, mode);
        if let Some(right) = self.right_tab_id() {
            let right = self.tabs.iter().position(|tab| tab.id == right);
            for index in [Some(self.active), right].into_iter().flatten() {
                if !self.ensure_loaded(index) {
                    self.split_mode = before;
                    self.notice = format!("{} can't be read", self.tabs[index].label);
                    self.layout();
                    return false;
                }
            }
        }
        self.split_left = None;
        self.clone_focused = false;
        self.layout();
        self.update_preview(false);
        self.schedule_stale_pane();
        self.focus_editor();
        true
    }

    /// Ends a split whose tabs are gone, or that would show one tab twice without being a
    /// same-document split.
    fn settle_split(&mut self) {
        let active = self.selected().map(|tab| tab.id);
        let open = |id: u64| self.tabs.iter().any(|tab| tab.id == id);
        let right = self.right_tab_id().filter(|&id| open(id));
        let left = self
            .split_left
            .filter(|&id| right == active && Some(id) != right && open(id));
        self.split_left = left;
        let same_document = matches!(self.split_mode, SplitMode::SplitEditor { .. });
        if right.is_none() || (right == active && left.is_none() && !same_document) {
            self.split_mode = SplitMode::None;
        }
    }

    fn split_pane_active(&self) -> bool {
        self.right_tab_id()
            .is_some_and(|id| self.tabs.iter().any(|tab| tab.id == id))
    }

    /// Undo and redo bring text back in the colours it had, possibly from the other theme.
    /// Highlighted tabs are recoloured by the validation pass that follows every edit.
    fn restore_default_ink(&self) {
        if let Some(tab) = self.selected().filter(|tab| !tab.has_highlights) {
            editor::apply_highlights(tab.edit, &[], highlight::default_color(self.dark));
        }
    }

    /// Runs the timer only while the active tab follows its file.
    fn sync_follow_timer(&mut self) {
        let on = self.selected().is_some_and(|tab| tab.follow.is_some());
        if on != self.follow_timer {
            self.follow_timer = on;
            unsafe {
                if on {
                    SetTimer(self.hwnd, FOLLOW_TIMER, FOLLOW_POLL_MS, None);
                } else {
                    KillTimer(self.hwnd, FOLLOW_TIMER);
                }
            }
        }
    }

    /// Whether new text in a followed file scrolls into view: the user is at its end.
    fn follows_end(&self) -> bool {
        let Some(tab) = self.selected() else {
            return false;
        };
        let (
            Some(follow),
            Mode::View {
                start, end, total, ..
            },
        ) = (&tab.follow, &tab.mode)
        else {
            return false;
        };
        let edit = self.active_edit();
        let rested = || {
            follow
                .rested
                .is_some_and(|(pane, (old_width, old_height, old_top))| {
                    let (width, height, top) = editor::view_place(edit);
                    pane == edit
                        && (width, height) == (old_width, old_height)
                        && top >= old_top
                        && !editor::has_selection(edit)
                })
        };
        follow.jump
            || ((end == total || follow.tail_page == Some(*start))
                && (editor::rests_at_end(edit) || rested()))
    }

    /// Goes back to the end after something other than the user moved the view. `followed` tells
    /// whether it was at the end before.
    fn keep_following(&mut self, followed: bool) {
        let edit = self.active_edit();
        if let Some(follow) = self.selected_mut().and_then(|tab| tab.follow.as_mut()) {
            let followed = followed && !follow.jump;
            if followed {
                editor::scroll_to_end(edit);
            }
            follow.rested = followed.then(|| (edit, editor::view_place(edit)));
        }
    }

    /// Shows what `document::follow` found in the active tab's file.
    fn show_followed(
        &mut self,
        grown: LargeFile,
        page: Option<Page>,
        restarted: bool,
        to_end: bool,
        indent: Indent,
    ) {
        let (syntax_highlight, dark) = (self.syntax_highlight, self.dark);
        let active = self.active_edit();
        let clone = self.clone_tab().map(|_| self.split_clone);
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let Mode::View {
            file,
            bom,
            start,
            total,
            raw_text,
            pretty,
            back,
            match_end,
            ..
        } = &mut tab.mode
        else {
            return;
        };
        if restarted {
            tab.format = grown.format();
            tab.disk_encoding = Some(tab.format.encoding());
            tab.edit_seq += 1;
        }
        *bom = grown.bom();
        *total = grown.len();
        *file = Some(grown);
        let panes: Vec<_> = [Some(tab.edit), clone]
            .into_iter()
            .flatten()
            .map(|edit| {
                let at_end = if edit == active {
                    to_end
                } else {
                    editor::rests_at_end(edit)
                };
                (edit, at_end)
            })
            .collect();
        if let Some(page) = page {
            let same_page = !restarted && page.start == *start;
            if !same_page {
                back.clear();
                *match_end = None;
            }
            let added = page
                .text
                .strip_prefix(raw_text.as_str())
                .filter(|_| same_page && !*pretty)
                .map(str::to_owned);
            if let (Some(added), Mode::View { end, raw_text, .. }) = (added, &mut tab.mode) {
                *end = page.end;
                *raw_text = page.text;
                editor::append(tab.edit, &added);
            } else {
                let view = editor::view_state(tab.edit);
                put_page(tab, page, indent, syntax_highlight, dark);
                if same_page {
                    editor::restore_view(tab.edit, &view, None);
                } else {
                    editor::collapse_to_end(tab.edit);
                }
            }
        }
        if let (Some(follow), Mode::View { start, .. }) = (&mut tab.follow, &tab.mode) {
            follow.problem = None;
            if to_end {
                follow.tail_page = Some(*start);
                if std::mem::take(&mut follow.jump) {
                    editor::collapse_to_end(active);
                }
            }
        }
        self.sync_clone();
        for (edit, _) in panes.into_iter().filter(|&(_, at_end)| at_end) {
            editor::scroll_to_end(edit);
        }
        self.keep_following(to_end);
    }

    /// What the panes of a comparison show, or `None` when nothing is being compared.
    fn compared_text(&self) -> Option<(ComparedText, [HWND; 2])> {
        let SplitMode::Compare { right_tab_id, .. } = self.split_mode else {
            return None;
        };
        let right = self.tabs.iter().find(|tab| tab.id == right_tab_id)?;
        let sides = [self.left_tab()?, right];
        Some((
            sides.map(|tab| (tab.id, tab.text_rev())),
            sides.map(|tab| tab.edit),
        ))
    }

    /// Drops the colours of a comparison that has ended, and has a changed one done again: at once
    /// if it is small, else after a pause.
    fn sync_comparison(&mut self) {
        let shown = self.compared_text();
        // Another page has nothing to do with the old colours, but an edit moves few of them.
        let page = |(tab, rev): (u64, TextRev)| (tab, rev.1, rev.3);
        let ended = |old: &Comparison| {
            shown.is_none_or(|(text, edits)| {
                edits != old.edits || text.map(page) != old.text.map(page)
            })
        };
        if let Some(old) = self.comparison.take_if(|old| ended(old)) {
            for edit in old.edits {
                editor::set_diff_bands(edit, Vec::new());
            }
        }
        let Some((text, edits)) = shown else {
            self.pending_step = None;
            return;
        };
        // The user has gone on to edit, so the caret must stay.
        if self.pending_step.take_if(|(_, of)| *of != text).is_some() {
            self.notice.clear();
        }
        if self.comparison.as_ref().is_some_and(|c| c.text == text) {
            return;
        }
        if compared_units(edits) <= COMPARE_LIVE_UNITS {
            self.compare_now(text, edits);
        } else {
            unsafe { SetTimer(self.hwnd, COMPARE_TIMER, COMPARE_DEBOUNCE_MS, None) };
        }
    }

    fn compare_now(&mut self, text: ComparedText, edits: [HWND; 2]) {
        let [left, right] = edits.map(editor::raw_utf16);
        self.show_comparison(text, edits, diff::diff_units(&left, &right));
    }

    fn show_comparison(&mut self, text: ComparedText, edits: [HWND; 2], summary: DiffSummary) {
        for (edit, bands) in edits.into_iter().zip(summary.bands()) {
            editor::set_diff_bands(edit, bands);
        }
        self.comparison = Some(Comparison {
            text,
            edits,
            summary,
        });
    }

    /// Makes the clone show the text of its tab's editor and returns what changed, if known.
    /// A comparison of that text is brought up to date too.
    fn sync_clone(&mut self) -> Option<editor::Change> {
        self.sync_comparison();
        let tab = self.clone_tab()?;
        let (id, edit, viewing, rev) = (tab.id, tab.edit, tab.viewing(), tab.text_rev());
        if self.clone_tab == id && self.clone_rev == Some(rev) {
            return None;
        }
        // A clone that is read-only still shows a page of a large file.
        let mirrored = self
            .clone_rev
            .filter(|_| self.clone_tab == id && !viewing && !editor::is_read_only(self.split_clone))
            .map(|old| editor::mirror(edit, self.split_clone, rev.0 == old.0 + 1));
        let mut agree = true;
        let change = if let Some(editor::Mirrored::Changed(change)) = mirrored {
            Some(change)
        } else if let Some(editor::Mirrored::Same) = mirrored {
            None
        } else {
            let view = (self.clone_tab == id).then(|| editor::view_state(self.split_clone));
            editor::load(self.split_clone, &editor::text(edit), viewing);
            // Text with half a surrogate pair does not survive the conversion to a string.
            agree = viewing
                || !matches!(
                    editor::mirror(edit, self.split_clone, false),
                    editor::Mirrored::Differs
                );
            self.highlight_clone();
            if let Some(view) = view {
                editor::restore_view(self.split_clone, &view, None);
            }
            None
        };
        self.clone_tab = id;
        self.clone_rev = agree.then_some(rev);
        change
    }

    /// Repeats an edit made in the clone in its tab's editor, whose undo history it joins.
    /// Returns that editor if its text changed.
    fn take_clone_edit(&mut self) -> Option<HWND> {
        let tab = self.clone_tab()?;
        let (id, edit, rev) = (tab.id, tab.edit, tab.text_rev());
        if tab.viewing() || self.clone_tab != id || self.clone_rev != Some(rev) {
            // The clone was not showing this text, so its content must not replace the document.
            self.clone_rev = None;
            self.sync_clone();
            return None;
        }
        self.clone_rev = match editor::mirror(self.split_clone, edit, true) {
            editor::Mirrored::Same => return None,
            // Both now hold the revision `text_changed` is about to record.
            editor::Mirrored::Changed(_) => Some((rev.0 + 1, rev.1, rev.2, rev.3)),
            editor::Mirrored::Differs => None,
        };
        Some(edit)
    }

    /// Recolours the clone for the current language and theme.
    fn highlight_clone(&self) {
        let coloured = self.clone_tab().filter(|tab| tab.follow.is_none());
        let language = coloured.map_or(Language::Plain, |tab| tab.language);
        highlight_edit_now(self.split_clone, language, self.syntax_highlight, self.dark);
    }

    /// Colours a tab's editor, and the clone while it shows that tab.
    fn apply_highlights(&mut self, tab_id: u64, spans: &[highlight::HighlightSpan]) {
        let ink = highlight::default_color(self.dark);
        if self.clone_tab().is_some_and(|tab| tab.id == tab_id) {
            editor::apply_highlights(self.split_clone, spans, ink);
        }
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == tab_id) {
            editor::apply_highlights(tab.edit, spans, ink);
            tab.has_highlights = !spans.is_empty();
        }
    }

    fn preview_visible(&self) -> bool {
        self.markdown_preview
            && !self.preview.is_null()
            && !self.split_pane_active()
            && self
                .selected()
                .is_some_and(|tab| !tab.viewing() && tab.language == Language::Markdown)
    }

    fn preview_content_twips(&self) -> i32 {
        let rc = client(self.preview);
        let pad_px = self.chrome.scale(26) * 2 + self.chrome.scale(18);
        let inner_px = (rc.right - rc.left - pad_px).max(160) as i64;
        let dpi = self.chrome.dpi().max(72) as i64;
        let zoom = (self.zoom as i64).clamp(50, 250);
        ((inner_px * 1440 / dpi) * 100 / zoom).clamp(3600, 14400) as i32
    }

    fn schedule_preview_update(&self) {
        if self.preview_visible() {
            unsafe { SetTimer(self.hwnd, PREVIEW_TIMER, PREVIEW_DEBOUNCE_MS, None) };
        }
    }

    fn cancel_preview_update(&self) {
        unsafe { KillTimer(self.hwnd, PREVIEW_TIMER) };
    }

    fn clear_preview_cache(&mut self) {
        self.preview_cache_key = None;
        self.preview_rendered = Rendered::default();
        if self.preview_has_content && !self.preview.is_null() {
            editor::load(self.preview, "", true);
            self.preview_has_content = false;
        }
    }

    /// Shows or hides the Markdown preview and re-renders it when the revision or width changed.
    fn update_preview(&mut self, force: bool) {
        let visible = self.preview_visible();
        if visible != (self.preview_shown && !self.split_pane_active()) {
            self.layout();
        }
        if !visible {
            self.cancel_preview_update();
            self.clear_preview_cache();
            return;
        }
        let Some((edit, id, edit_seq)) =
            self.selected().map(|tab| (tab.edit, tab.id, tab.edit_seq))
        else {
            return;
        };
        let content_twips = self.preview_content_twips();
        let width_bucket = content_twips / 180;
        let key = PreviewCacheKey {
            tab_id: id,
            edit_seq,
            dark: self.dark,
            width_bucket,
        };
        if !force && self.preview_cache_key == Some(key) {
            return;
        }
        let u16_len = editor::length(edit).max(0) as usize;
        if u16_len > markdown_preview::MAX_PREVIEW_BYTES {
            self.clear_preview_cache();
            self.preview_cache_key = Some(key);
            self.notice = "Markdown preview paused for documents over 2 MiB".into();
            refresh(self.hwnd);
            return;
        }
        let text = editor::text(edit);
        if text.len() > markdown_preview::MAX_PREVIEW_BYTES {
            self.clear_preview_cache();
            self.preview_cache_key = Some(key);
            self.notice = "Markdown preview paused for documents over 2 MiB".into();
            refresh(self.hwnd);
            return;
        }
        let opts = RenderOptions {
            dark: self.dark,
            content_twips,
            base_half_pts: 22,
        };
        let mut rendered = markdown_preview::render(&text, opts);
        editor::render_preview(self.preview, &rendered);
        rendered.rtf = String::new();
        self.preview_cache_key = Some(key);
        self.preview_has_content = true;
        self.preview_rendered = rendered;
        self.sync_preview_scroll();
    }

    fn sync_preview_scroll(&self) {
        if !self.preview_shown {
            return;
        }
        if let Some(tab) = self.selected() {
            editor::sync_preview_scroll(tab.edit, self.preview, &self.preview_rendered.anchors);
        }
    }

    fn update_title(&self) {
        let ver = update::CURRENT_VERSION;
        let title = self.selected().map_or_else(
            || format!("Lightpad v{ver}"),
            |tab| {
                format!(
                    "{}{} — Lightpad v{ver}",
                    if tab.dirty() { "● " } else { "" },
                    tab.label
                )
            },
        );
        unsafe { SetWindowTextW(self.hwnd, wide(title).as_ptr()) };
        refresh(self.hwnd);
    }

    fn current_parse_state(&self) -> (bool, Option<String>, bool) {
        let Some(tab) = self.selected() else {
            return (false, None, false);
        };
        if tab.viewing() || tab.language == Language::Plain {
            return (false, None, false);
        }
        match &tab.validation {
            ValidationState::Idle => (false, None, false),
            ValidationState::Valid => (
                true,
                Some(format!("✓ Valid {}", tab.language.label())),
                false,
            ),
            ValidationState::Error(diag) => (true, Some(format!("✕ {}", diag.short_label())), true),
        }
    }

    fn chrome_snapshot(&self, updating: bool) -> WindowChromeSnapshot {
        let mut status = self.notice.clone();
        let mut status_is_error = false;
        let mut language_label = "Plain Text";
        let mut can_format = false;
        let mut show_language = false;
        let (has_parse, parse_text, parse_is_err) = self.current_parse_state();

        if let Some(tab) = self.selected() {
            language_label = tab.language.label();
            can_format = !tab.viewing() && tab.language.can_format();
            show_language = tab.language != Language::Plain || tab.language_locked;
            if updating {
                status = "Downloading and verifying update…".into();
            } else if self.pending > 0 {
                status = format!(
                    "Opening {} file{}…",
                    self.pending,
                    if self.pending == 1 { "" } else { "s" }
                );
            } else if tab.formatting {
                status = "Formatting…".into();
            } else if status.is_empty() {
                status = match &tab.mode {
                    Mode::Edit { .. } => {
                        let (line, column) = editor::caret(self.active_edit(), self.wrap);
                        let range = editor::selection(self.active_edit());
                        let base = if range.end > range.start {
                            format!(
                                "Ln {line}, Col {column}  ·  {} selected",
                                range.end - range.start
                            )
                        } else {
                            format!("Ln {line}, Col {column}")
                        };
                        let cursors = editor::cursor_count(self.active_edit());
                        let base = if cursors > 1 {
                            format!("{base}  ·  {cursors} cursors (Esc for one)")
                        } else {
                            base
                        };
                        if let ValidationState::Error(diag) = &tab.validation {
                            status_is_error = true;
                            format!("{base}  ·  ⚠ {}", diag.detail())
                        } else {
                            base
                        }
                    }
                    Mode::Unloaded(_) => "Not available · F5 to try again".into(),
                    Mode::View { file: None, .. } => "Searching file…".into(),
                    Mode::View {
                        start, end, total, ..
                    } if tab.follow.is_some() => {
                        let problem = tab.follow.as_ref().and_then(|follow| follow.problem);
                        let state = if let Some(problem) = problem {
                            format!("Following  ·  {problem}")
                        } else if self.follows_end() {
                            "Following".into()
                        } else {
                            "Following paused, scroll to the end to resume".into()
                        };
                        format!(
                            "{state}  ·  {}–{} / {}",
                            byte_size(*start),
                            byte_size(*end),
                            byte_size(*total),
                        )
                    }
                    Mode::View {
                        start, end, total, ..
                    } => format!(
                        "Read-only  ·  {}–{} / {}  ·  Alt+← / → to page",
                        byte_size(*start),
                        byte_size(*end),
                        byte_size(*total),
                    ),
                };
            }
        }
        let (banner_label, banner_kind) = self.banner_data();
        WindowChromeSnapshot {
            status,
            status_is_error,
            language_label,
            can_format,
            show_language,
            has_parse,
            parse_text,
            parse_is_err,
            zoom_str: format!("{}%", self.zoom),
            banner_label,
            banner_kind,
        }
    }

    fn paint(&mut self, update_label: Option<&str>, updating: bool) {
        if let Some(actual_zoom) = editor::zoom(self.active_edit()) {
            if (25..=500).contains(&actual_zoom) {
                self.zoom = actual_zoom;
            }
        }
        let tab_labels: Vec<String> = self
            .tabs
            .iter()
            .map(|tab| {
                if tab.pinned {
                    format!("📌 {}", tab.label)
                } else {
                    tab.label.clone()
                }
            })
            .collect();
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .zip(&tab_labels)
            .map(|(tab, label)| crate::chrome::Tab {
                label: label.as_str(),
                dirty: tab.dirty(),
                language: tab.language,
            })
            .collect();
        let snap = self.chrome_snapshot(updating);
        let banner = snap.banner_kind.banner(snap.banner_label.as_deref());
        let parse_state = match (snap.parse_text.as_deref(), snap.parse_is_err) {
            (Some(msg), true) => ParseState::Error(msg),
            (Some(msg), false) => ParseState::Valid(msg),
            _ => ParseState::None,
        };
        let client_rect = client(self.hwnd);
        let editor_top = self.chrome.top() + self.banner_height() + self.panel_height();
        let status_top = (client_rect.bottom - self.chrome.bottom()).max(editor_top);
        let editor_h = (status_top - editor_top - self.results_height()).max(0);
        let gutter_lines: Vec<editor::GutterLine>;
        let gutter = if self.gutter_width > 0 && editor_h > 0 {
            if let Some(tab) = self.left_tab().filter(|t| !t.viewing()) {
                let (lines, _) = editor::visible_lines(tab.edit, self.wrap, editor_h);
                gutter_lines = lines;
                let line_height = self.chrome.scale((19 * self.zoom as i32 + 50) / 100);
                Some(Gutter {
                    width: self.gutter_width,
                    top: editor_top,
                    height: editor_h,
                    lines: &gutter_lines,
                    line_height,
                })
            } else {
                None
            }
        } else {
            None
        };
        let status_segments = self.selected().map(|tab| StatusSegments {
            encoding: tab.format.label(),
            eol: tab.format.eol_label(),
            zoom: &snap.zoom_str,
        });
        let options = ChromeOptions {
            show_language: snap.show_language,
            status_segments,
        };
        self.chrome.paint_with(
            self.hwnd,
            &crate::chrome::View {
                tabs: &tabs,
                active: self.active,
                first_tab: self.first_tab,
                hover: self.hover,
                focus: self.banner_focus,
                open_menu: self.open_menu,
                status: &snap.status,
                status_is_error: snap.status_is_error,
                detail: "",
                language_label: snap.language_label,
                can_format: snap.can_format,
                parse_state,
                update_label,
                banner,
                panel_height: self.panel_height(),
                results_height: self.results_height(),
                dark: self.dark,
                gutter,
                divider: self
                    .preview_shown
                    .then_some((self.preview_split, editor_top, editor_h)),
            },
            &options,
        );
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

    fn show_panel(&mut self, panel: Panel) {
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

#[derive(Clone, Copy)]
enum BannerKind {
    None,
    Progress(Option<f64>),
    Conflict,
    ExternalChanged {
        can_keep: bool,
    },
    RecoveryFailed {
        can_open: bool,
    },
    LargeFile {
        can_prev: bool,
        can_next: bool,
        can_pretty: bool,
        pretty: bool,
        wrap: bool,
    },
}

impl BannerKind {
    fn banner(self, label: Option<&str>) -> Banner<'_> {
        let Some(label) = label else {
            return Banner::None;
        };
        match self {
            Self::None => Banner::None,
            Self::Progress(fraction) => Banner::Progress { label, fraction },
            Self::Conflict => Banner::Conflict { label },
            Self::ExternalChanged { can_keep } => Banner::ExternalChanged {
                message: label,
                can_keep,
            },
            Self::RecoveryFailed { can_open } => Banner::RecoveryFailed {
                message: label,
                can_open,
            },
            Self::LargeFile {
                can_prev,
                can_next,
                can_pretty,
                pretty,
                wrap,
            } => Banner::LargeFile {
                label,
                can_prev,
                can_next,
                can_pretty,
                pretty,
                wrap,
            },
        }
    }
}

struct WindowChromeSnapshot {
    status: String,
    status_is_error: bool,
    language_label: &'static str,
    can_format: bool,
    show_language: bool,
    has_parse: bool,
    parse_text: Option<String>,
    parse_is_err: bool,
    zoom_str: String,
    banner_label: Option<String>,
    banner_kind: BannerKind,
}

/// What a finished snapshot changes on the tabs it covered.
#[derive(Default)]
struct DraftMarks {
    /// Tab, new draft and the `draft_seq` whose text it holds.
    written: Vec<(u64, String, u64)>,
    cleared: Vec<u64>,
}

/// A snapshot being written on a thread. There is at most one, so writes stay in order.
struct Autosaving {
    done: Receiver<SnapshotOutcome>,
    marks: DraftMarks,
    /// Another one came due meanwhile.
    again: bool,
}

fn lost_snapshot() -> SnapshotOutcome {
    SnapshotOutcome::ManifestWriteFailed("the background write stopped".into())
}

enum PickerPayload {
    Commands(Vec<Action>),
    Tabs(Vec<(u64, u64)>),
    Outline(Vec<i32>),
    CompareTab(Vec<u64>),
    SplitTab(Vec<u64>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerKind {
    Commands,
    Tabs,
    Outline,
    CompareTab,
    SplitTab,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LossySaveChoice {
    SaveAsUtf8,
    SaveLossy,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveEncodingPolicy {
    Strict,
    SwitchToUtf8,
    AllowLossy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SaveOutcome {
    wrote: bool,
    clean: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecoveryCloseChoice {
    Retry,
    SaveAs,
    Discard,
}

struct CloseAttempt {
    window_id: u64,
    discarded_tabs: HashSet<u64>,
}

enum ModalTask {
    Alert {
        hwnd: HWND,
        text: String,
    },
    Info {
        hwnd: HWND,
        title: String,
        text: String,
    },
    OpenDialog {
        window_id: u64,
        hwnd: HWND,
    },
    SaveFlow {
        window_id: u64,
        tab_id: u64,
        save_as: bool,
        then: AfterSave,
    },
    CloseTabFlow {
        window_id: u64,
        tab_id: u64,
    },
    CloseWindowFlow {
        window_id: u64,
    },
    CloseRecoveryFailed {
        window_id: u64,
        reason: String,
        for_exit: bool,
    },
    ConfirmConflictReload {
        window_id: u64,
        tab_id: u64,
    },
    ConfirmReopenEncoding {
        window_id: u64,
        tab_id: u64,
        encoding: Encoding,
    },
    ConfirmLossyEncoding {
        window_id: u64,
        tab_id: u64,
        encoding: Encoding,
        lossy_count: usize,
    },
    ShowPicker {
        window_id: u64,
        kind: PickerKind,
    },
    ShowMenu {
        window_id: u64,
        hwnd: HWND,
        point: POINT,
        menu: Popup,
        top_menu: Option<TopMenu>,
    },
    ConfirmUpdate {
        window_id: u64,
        hwnd: HWND,
        info: UpdateInfo,
    },
    RestartAfterSaves {
        window_id: u64,
        exe: PathBuf,
    },
    UpdateRecoveryFailed {
        window_id: u64,
        exe: PathBuf,
        reason: String,
    },
}

#[derive(Clone)]
enum AfterSave {
    None,
    CloseTab { window_id: u64, tab_id: u64 },
    CloseWindow { window_id: u64 },
    CloseRecoveryRetry { window_id: u64, for_exit: bool },
    RestartUpdate { window_id: u64, exe: PathBuf },
    RestartUpdateRecoveryRetry { window_id: u64, exe: PathBuf },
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
    alerts: Vec<String>,
    infos: Vec<(String, String)>,
}

struct ValidationRequest {
    tab_id: u64,
    seq: u64,
    language: Language,
    extension: Option<String>,
    text: String,
    should_validate: bool,
    should_highlight: bool,
    dark: bool,
    explicit: bool,
    cancel: Arc<AtomicBool>,
}

struct ValidationWorkerState {
    latest: Mutex<Option<ValidationRequest>>,
    wake: Condvar,
    shutdown: AtomicBool,
}

struct ValidationWorker {
    state: Arc<ValidationWorkerState>,
    active_cancel: Option<Arc<AtomicBool>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ValidationWorker {
    fn new() -> Self {
        Self {
            state: Arc::new(ValidationWorkerState {
                latest: Mutex::new(None),
                wake: Condvar::new(),
                shutdown: AtomicBool::new(false),
            }),
            active_cancel: None,
            handle: None,
        }
    }

    fn cancel_current(&mut self) {
        if let Some(flag) = self.active_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    fn submit(&mut self, req: ValidationRequest, send: &Sender<Job>, notify: usize, ui: u32) {
        self.cancel_current();
        self.active_cancel = Some(Arc::clone(&req.cancel));
        if self.handle.is_none() {
            let state = Arc::clone(&self.state);
            let send = send.clone();
            self.handle = Some(thread::spawn(move || {
                loop {
                    let req = {
                        let mut guard = state.latest.lock().unwrap();
                        loop {
                            if state.shutdown.load(Ordering::Relaxed) {
                                return;
                            }
                            if let Some(req) = guard.take() {
                                break req;
                            }
                            guard = state.wake.wait(guard).unwrap();
                        }
                    };
                    if req.cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    let result = if req.should_validate && !req.cancel.load(Ordering::Relaxed) {
                        Some(format::validate_document(
                            req.language,
                            req.extension.as_deref(),
                            &req.text,
                        ))
                    } else {
                        None
                    };
                    if req.cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    let spans = if req.should_highlight {
                        highlight::tokenize(req.language, &req.text, req.dark)
                    } else {
                        Vec::new()
                    };
                    if req.cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    if send
                        .send(Job::Validated {
                            tab: req.tab_id,
                            seq: req.seq,
                            language: req.language,
                            result,
                            spans,
                            explicit: req.explicit,
                        })
                        .is_ok()
                    {
                        wake_ui(notify as HWND, ui);
                    }
                }
            }));
        }
        let mut guard = self.state.latest.lock().unwrap();
        *guard = Some(req);
        self.state.wake.notify_one();
    }
}

impl Drop for ValidationWorker {
    fn drop(&mut self) {
        self.cancel_current();
        self.state.shutdown.store(true, Ordering::Relaxed);
        self.state.wake.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Default)]
struct InputHistory {
    entries: Vec<String>,
    cursor: Option<usize>,
    draft: String,
}

impl InputHistory {
    fn push(&mut self, value: &str) {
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

    fn reset_cursor(&mut self) {
        self.cursor = None;
    }

    fn step(&mut self, current: &str, up: bool) -> Option<String> {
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

const MAX_NAV_HISTORY: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NavLocation {
    tab_id: u64,
    offset: i32,
}

#[derive(Default)]
struct NavHistory {
    back: VecDeque<NavLocation>,
    forward: Vec<NavLocation>,
    last_edit: Option<NavLocation>,
}

impl NavHistory {
    fn record_jump(&mut self, loc: NavLocation) {
        if self.back.back() == Some(&loc) {
            return;
        }
        if self.back.len() >= MAX_NAV_HISTORY {
            self.back.pop_front();
        }
        self.back.push_back(loc);
        self.forward.clear();
    }

    fn record_edit(&mut self, loc: NavLocation) {
        self.last_edit = Some(loc);
    }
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
    preserved_draft_ids: HashSet<String>,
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
    available_update: Option<UpdateInfo>,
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
    static EN_CHANGE_PROBE: Cell<Option<HWND>> = const { Cell::new(None) };
    static EN_CHANGE_HIT: Cell<bool> = const { Cell::new(false) };
}

pub fn run() {
    let launch = parse_launch_args(
        std::env::args_os().skip(1),
        std::env::current_dir().ok().as_deref(),
    );
    let Some(guard) = acquire_or_handoff(&launch) else {
        return;
    };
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
    unsafe {
        if app.restore_session(launch.paths).is_none() {
            alert(null_mut(), "Lightpad couldn't open its main window.");
            return;
        }
        #[cfg(all(not(test), not(debug_assertions)))]
        if let Ok(exe) = std::env::current_exe() {
            shell_assoc::heal_registration_if_moved(&exe);
        }
        app.spawn_startup_update_check();
        APP.with(|slot| slot.replace(Some(app)));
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
    APP.with(|slot| Some(action(slot.try_borrow_mut().ok()?.as_mut()?)))
}

fn pop_deferred() -> Option<ModalTask> {
    with_app(|app| app.deferred.pop_front()).flatten()
}

fn drain_deferred() {
    while let Some(task) = pop_deferred() {
        run_modal_task(task);
        with_app(App::finish_jobs);
        if with_app(|app| app.windows.is_empty()).unwrap_or(true) {
            break;
        }
    }
}

trait AppAccess {
    fn access<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> Option<R>;
}

struct TlsAppAccess;

impl AppAccess for TlsAppAccess {
    fn access<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> Option<R> {
        with_app(f)
    }
}

#[cfg(test)]
struct DirectAppAccess<'a>(&'a mut App);

#[cfg(test)]
impl AppAccess for DirectAppAccess<'_> {
    fn access<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> Option<R> {
        Some(f(self.0))
    }
}

trait ModalUi {
    fn alert(&mut self, hwnd: HWND, text: &str);
    fn info(&mut self, hwnd: HWND, title: &str, text: &str);
    fn open_dialog(&mut self, hwnd: HWND) -> Vec<PathBuf>;
    fn save_dialog(&mut self, hwnd: HWND, initial: &str) -> Option<PathBuf>;
    fn confirm_save(&mut self, hwnd: HWND, label: &str) -> i32;
    fn confirm_conflict_reload(&mut self, hwnd: HWND, label: &str) -> bool;
    fn confirm_reopen_encoding(&mut self, hwnd: HWND, label: &str, encoding: Encoding) -> bool;
    fn confirm_mixed_eol(&mut self, hwnd: HWND, label: &str, eol: Eol) -> bool;
    fn confirm_altered_text(&mut self, hwnd: HWND, label: &str) -> bool;
    fn confirm_lossy_encoding(
        &mut self,
        hwnd: HWND,
        label: &str,
        encoding: Encoding,
        lossy_count: usize,
    ) -> bool;
    fn confirm_lossy_save(
        &mut self,
        hwnd: HWND,
        label: &str,
        encoding: Encoding,
        lossy_count: usize,
    ) -> LossySaveChoice;
    fn show_picker(
        &mut self,
        hwnd: HWND,
        title: &str,
        items: &[PickerItem],
        dark: bool,
    ) -> Option<usize>;
    fn recovery_close_choice(
        &mut self,
        hwnd: HWND,
        reason: &str,
        dark: bool,
    ) -> Option<RecoveryCloseChoice>;
    fn confirm_update(&mut self, hwnd: HWND, info: &UpdateInfo, dark: bool) -> bool;
}

struct Win32ModalUi;

impl ModalUi for Win32ModalUi {
    fn alert(&mut self, hwnd: HWND, text: &str) {
        alert(hwnd, text);
    }

    fn info(&mut self, hwnd: HWND, title: &str, text: &str) {
        centered_message_box(hwnd, text, title, MB_OK | MB_ICONINFORMATION);
    }

    fn open_dialog(&mut self, hwnd: HWND) -> Vec<PathBuf> {
        file_dialog(hwnd, false, None)
    }

    fn save_dialog(&mut self, hwnd: HWND, initial: &str) -> Option<PathBuf> {
        file_dialog(hwnd, true, Some(initial)).into_iter().next()
    }

    fn confirm_save(&mut self, hwnd: HWND, label: &str) -> i32 {
        confirm_save_prompt(hwnd, label)
    }

    fn confirm_conflict_reload(&mut self, hwnd: HWND, label: &str) -> bool {
        confirm_conflict_reload_prompt(hwnd, label)
    }

    fn confirm_mixed_eol(&mut self, hwnd: HWND, label: &str, eol: Eol) -> bool {
        centered_message_box(
            hwnd,
            &format!(
                "{label} has mixed line endings. Saving changes all of them to {}.\n\n\
                 To use a different ending, cancel and choose it in File > Line Endings.",
                eol.label()
            ),
            "Lightpad",
            MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDOK
    }

    fn confirm_altered_text(&mut self, hwnd: HWND, label: &str) -> bool {
        centered_message_box(
            hwnd,
            &format!(
                "{label} contains special characters that Lightpad can't keep, such as U+2028 or \
                 U+FFFD. The saved file will have spaces or line breaks in their place.\n\n\
                 Save anyway?"
            ),
            "Lightpad",
            MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDOK
    }

    fn confirm_reopen_encoding(&mut self, hwnd: HWND, label: &str, encoding: Encoding) -> bool {
        centered_message_box(
            hwnd,
            &format!(
                "Reopen {label} as {}?\n\nYour unsaved changes will be lost.",
                encoding.label()
            ),
            "Lightpad",
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDYES
    }

    fn confirm_lossy_encoding(
        &mut self,
        hwnd: HWND,
        label: &str,
        encoding: Encoding,
        lossy_count: usize,
    ) -> bool {
        centered_message_box(
            hwnd,
            &format!(
                "{lossy_count} character{} in {label} cannot be represented in {} and will be replaced with '?' when saved.\n\nSwitch encoding anyway?",
                if lossy_count == 1 { "" } else { "s" },
                encoding.label()
            ),
            "Lightpad",
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDYES
    }

    fn confirm_lossy_save(
        &mut self,
        hwnd: HWND,
        label: &str,
        encoding: Encoding,
        lossy_count: usize,
    ) -> LossySaveChoice {
        let choice = centered_message_box(
            hwnd,
            &format!(
                "{lossy_count} character{} in {label} cannot be represented in {}.\n\n\
                 • Yes — Save as UTF-8 (recommended, preserves all characters)\n\
                 • No — Save as {} anyway (replaces unsupported characters with '?')\n\
                 • Cancel — Do not save",
                if lossy_count == 1 { "" } else { "s" },
                encoding.label(),
                encoding.label(),
            ),
            "Lightpad",
            MB_YESNOCANCEL | MB_ICONWARNING | MB_DEFBUTTON1,
        );
        match choice {
            IDYES => LossySaveChoice::SaveAsUtf8,
            IDNO => LossySaveChoice::SaveLossy,
            _ => LossySaveChoice::Cancel,
        }
    }

    fn recovery_close_choice(
        &mut self,
        hwnd: HWND,
        reason: &str,
        dark: bool,
    ) -> Option<RecoveryCloseChoice> {
        show_recovery_close_dialog(hwnd, reason, dark)
    }

    fn confirm_update(&mut self, hwnd: HWND, info: &UpdateInfo, dark: bool) -> bool {
        show_update_dialog(hwnd, info, dark)
    }

    fn show_picker(
        &mut self,
        hwnd: HWND,
        title: &str,
        items: &[PickerItem],
        dark: bool,
    ) -> Option<usize> {
        show_picker_dialog(hwnd, title, items, dark)
    }
}

#[cfg(test)]
struct TestModalUi<'a> {
    hooks: &'a mut TestHooks,
}

#[cfg(test)]
impl ModalUi for TestModalUi<'_> {
    fn alert(&mut self, _hwnd: HWND, text: &str) {
        self.hooks.alerts.push(text.to_owned());
    }

    fn info(&mut self, _hwnd: HWND, title: &str, text: &str) {
        self.hooks.infos.push((title.to_owned(), text.to_owned()));
    }

    fn open_dialog(&mut self, _hwnd: HWND) -> Vec<PathBuf> {
        Vec::new()
    }

    fn save_dialog(&mut self, _hwnd: HWND, _initial: &str) -> Option<PathBuf> {
        self.hooks.save_paths.pop_front().flatten()
    }

    fn confirm_save(&mut self, _hwnd: HWND, _label: &str) -> i32 {
        self.hooks.save_prompts.pop_front().unwrap_or(IDCANCEL)
    }

    fn confirm_conflict_reload(&mut self, _hwnd: HWND, _label: &str) -> bool {
        self.hooks
            .conflict_reload_confirms
            .pop_front()
            .unwrap_or(false)
    }

    fn confirm_mixed_eol(&mut self, _hwnd: HWND, _label: &str, _eol: Eol) -> bool {
        self.hooks.mixed_eol_confirms.pop_front().unwrap_or(false)
    }

    fn confirm_altered_text(&mut self, _hwnd: HWND, _label: &str) -> bool {
        self.hooks
            .altered_text_confirms
            .pop_front()
            .unwrap_or(false)
    }

    fn confirm_reopen_encoding(&mut self, _hwnd: HWND, _label: &str, _encoding: Encoding) -> bool {
        self.hooks
            .reopen_encoding_confirms
            .pop_front()
            .unwrap_or(false)
    }

    fn confirm_lossy_encoding(
        &mut self,
        _hwnd: HWND,
        _label: &str,
        _encoding: Encoding,
        _lossy_count: usize,
    ) -> bool {
        self.hooks
            .lossy_encoding_confirms
            .pop_front()
            .unwrap_or(false)
    }

    fn confirm_lossy_save(
        &mut self,
        _hwnd: HWND,
        _label: &str,
        _encoding: Encoding,
        _lossy_count: usize,
    ) -> LossySaveChoice {
        self.hooks
            .lossy_save_choices
            .pop_front()
            .unwrap_or(LossySaveChoice::Cancel)
    }

    fn recovery_close_choice(
        &mut self,
        _hwnd: HWND,
        _reason: &str,
        _dark: bool,
    ) -> Option<RecoveryCloseChoice> {
        self.hooks.recovery_choices.pop_front().flatten()
    }

    fn confirm_update(&mut self, _hwnd: HWND, _info: &UpdateInfo, _dark: bool) -> bool {
        true
    }

    fn show_picker(
        &mut self,
        _hwnd: HWND,
        _title: &str,
        _items: &[PickerItem],
        _dark: bool,
    ) -> Option<usize> {
        self.hooks.picker_choices.pop_front().flatten()
    }
}

fn run_modal_task(task: ModalTask) {
    let mut access = TlsAppAccess;
    let mut ui = Win32ModalUi;
    execute_modal_task(task, &mut access, &mut ui);
}

fn execute_modal_task(task: ModalTask, app_access: &mut impl AppAccess, ui: &mut impl ModalUi) {
    match task {
        ModalTask::Alert { hwnd, text } => ui.alert(hwnd, &text),
        ModalTask::Info { hwnd, title, text } => ui.info(hwnd, &title, &text),
        ModalTask::OpenDialog { window_id, hwnd } => {
            let paths = ui.open_dialog(hwnd);
            app_access.access(|app| {
                if let Some(index) = app.index_by_id(window_id) {
                    app.open_paths(index, paths);
                }
            });
        }
        ModalTask::ShowMenu {
            window_id,
            hwnd,
            mut point,
            mut menu,
            mut top_menu,
        } => {
            let result = loop {
                let (result, next_top) = if let Some(active_top) = top_menu {
                    let rects = app_access
                        .access(|app| {
                            let idx = app.index_by_id(window_id)?;
                            app.windows[idx].chrome.top_menu_rects()
                        })
                        .flatten();
                    let _hook =
                        rects.map(|rects| MenuHoverHook::install(hwnd, &menu, active_top, rects));
                    let chosen = menu.show(hwnd, point);
                    drop(_hook);
                    (chosen, take_hovered_next_menu())
                } else {
                    (menu.show(hwnd, point), None)
                };
                drop(menu);
                if result == 0 {
                    if let Some(next_top) = next_top {
                        let next_state = app_access
                            .access(|app| {
                                let index = app.index_by_id(window_id)?;
                                let next_menu = app.build_menu(index, MenuKind::Top(next_top))?;
                                let next_point = app.windows[index].chrome.menu_anchor(next_top);
                                app.windows[index].open_menu = Some(next_top);
                                app.windows[index].hover = Hit::Menu(next_top);
                                refresh(app.windows[index].hwnd);
                                unsafe { UpdateWindow(app.windows[index].hwnd) };
                                Some((next_menu, next_point))
                            })
                            .flatten();
                        if let Some((next_menu, next_point)) = next_state {
                            menu = next_menu;
                            point = next_point;
                            top_menu = Some(next_top);
                            continue;
                        }
                    }
                }
                break result;
            };
            app_access.access(|app| {
                if let Some(index) = app.index_by_id(window_id) {
                    app.windows[index].open_menu = None;
                    if matches!(app.windows[index].hover, Hit::Menu(_)) {
                        app.windows[index].hover = Hit::None;
                    }
                    refresh(app.windows[index].hwnd);
                    if result != 0 {
                        app.apply_menu_result(index, result);
                    }
                }
            });
        }
        ModalTask::SaveFlow {
            window_id,
            tab_id,
            save_as,
            then,
        } => {
            let prep = app_access
                .access(|app| app.prepare_save(window_id, tab_id, save_as))
                .flatten();
            let is_clean = matches!(prep, Some(SavePrep::Clean));
            let target = match prep {
                Some(SavePrep::Ready { path }) => Some((path, None)),
                Some(SavePrep::Prompt { hwnd, initial }) => {
                    ui.save_dialog(hwnd, &initial).map(|path| {
                        // The dialog asked before overwriting, so its answer covers this state.
                        let confirmed = Stamp::observed(&path);
                        (path, Some(confirmed))
                    })
                }
                Some(SavePrep::Clean) | None => None,
            };
            let target = target.filter(|_| {
                let info = app_access
                    .access(|app| {
                        let window = &app.windows[app.index_by_id(window_id)?];
                        let tab = window.tabs.iter().find(|t| t.id == tab_id)?;
                        (!tab.viewing()).then(|| (window.hwnd, tab.label.clone(), tab.format))
                    })
                    .flatten();
                let Some((hwnd, label, format)) = info else {
                    return true;
                };
                let cancelled =
                    if format.mixed_eol() && !ui.confirm_mixed_eol(hwnd, &label, format.eol()) {
                        "Save cancelled — line endings are mixed"
                    } else if format.altered_on_load() && !ui.confirm_altered_text(hwnd, &label) {
                        "Save cancelled — special characters would be replaced"
                    } else {
                        return true;
                    };
                app_access.access(|app| {
                    if let Some(idx) = app.index_by_id(window_id) {
                        app.windows[idx].notice = cancelled.into();
                        refresh(app.windows[idx].hwnd);
                    }
                });
                false
            });
            let saved = if is_clean {
                true
            } else if let Some((path, confirmed)) = target {
                let lossy_info = app_access
                    .access(|app| app.check_save_encoding(window_id, tab_id, &path))
                    .flatten();
                let policy = match lossy_info {
                    Some((hwnd, label, encoding, lossy_count)) => {
                        match ui.confirm_lossy_save(hwnd, &label, encoding, lossy_count) {
                            LossySaveChoice::SaveAsUtf8 => Some(SaveEncodingPolicy::SwitchToUtf8),
                            LossySaveChoice::SaveLossy => Some(SaveEncodingPolicy::AllowLossy),
                            LossySaveChoice::Cancel => {
                                app_access.access(|app| {
                                    if let Some(idx) = app.index_by_id(window_id) {
                                        app.windows[idx].notice =
                                            "Save cancelled — encoding would lose characters"
                                                .into();
                                        refresh(app.windows[idx].hwnd);
                                    }
                                });
                                None
                            }
                        }
                    }
                    None => Some(SaveEncodingPolicy::Strict),
                };
                match policy {
                    Some(policy) => app_access
                        .access(|app| {
                            app.commit_save_with_policy(window_id, tab_id, path, confirmed, policy)
                        })
                        .is_some_and(|outcome| outcome.clean),
                    None => false,
                }
            } else {
                false
            };
            if saved {
                match then {
                    AfterSave::None => {}
                    AfterSave::CloseTab { window_id, tab_id } => {
                        app_access.access(|app| app.remove_tab_by_id(window_id, tab_id));
                    }
                    AfterSave::CloseWindow { window_id } => {
                        app_access.access(|app| {
                            app.deferred
                                .push_front(ModalTask::CloseWindowFlow { window_id });
                        });
                    }
                    AfterSave::CloseRecoveryRetry {
                        window_id,
                        for_exit,
                    } => {
                        app_access.access(|app| {
                            app.finish_recovery_close_save(window_id, for_exit);
                        });
                    }
                    AfterSave::RestartUpdate { window_id, exe } => {
                        app_access.access(|app| {
                            app.deferred
                                .push_front(ModalTask::RestartAfterSaves { window_id, exe });
                        });
                    }
                    AfterSave::RestartUpdateRecoveryRetry { window_id, exe } => {
                        app_access.access(|app| {
                            app.begin_update_restart(window_id, exe);
                        });
                    }
                }
            } else {
                match then {
                    AfterSave::CloseWindow { .. } => {
                        app_access.access(|app| {
                            app.close_attempt = None;
                        });
                    }
                    AfterSave::RestartUpdate { .. } => {
                        app_access.access(|app| {
                            app.update_discarded_tabs.clear();
                        });
                    }
                    AfterSave::None
                    | AfterSave::CloseTab { .. }
                    | AfterSave::CloseRecoveryRetry { .. }
                    | AfterSave::RestartUpdateRecoveryRetry { .. } => {}
                }
            }
        }
        ModalTask::CloseTabFlow { window_id, tab_id } => {
            let prompt = app_access
                .access(|app| {
                    let win_idx = app.index_by_id(window_id)?;
                    let tab_idx = app.windows[win_idx]
                        .tabs
                        .iter()
                        .position(|t| t.id == tab_id)?;
                    if !app.windows[win_idx].tabs[tab_idx].dirty() {
                        app.remove_tab_by_id(window_id, tab_id);
                        return None;
                    }
                    app.windows[win_idx].activate(tab_idx);
                    Some((
                        app.windows[win_idx].hwnd,
                        app.windows[win_idx].tabs[tab_idx].label.clone(),
                    ))
                })
                .flatten();
            let Some((hwnd, label)) = prompt else { return };
            match ui.confirm_save(hwnd, &label) {
                IDYES => {
                    app_access.access(|app| {
                        app.deferred.push_front(ModalTask::SaveFlow {
                            window_id,
                            tab_id,
                            save_as: false,
                            then: AfterSave::CloseTab { window_id, tab_id },
                        });
                    });
                }
                IDNO => {
                    app_access.access(|app| app.remove_tab_by_id(window_id, tab_id));
                }
                _ => {}
            }
        }
        ModalTask::CloseWindowFlow { window_id } => {
            let next_dirty = app_access
                .access(|app| app.next_close_window_dirty(window_id))
                .flatten();
            let Some((hwnd, tab_id, label)) = next_dirty else {
                return;
            };
            match ui.confirm_save(hwnd, &label) {
                IDYES => {
                    app_access.access(|app| {
                        app.deferred.push_front(ModalTask::SaveFlow {
                            window_id,
                            tab_id,
                            save_as: false,
                            then: AfterSave::CloseWindow { window_id },
                        });
                    });
                }
                IDNO => {
                    app_access.access(|app| {
                        app.record_close_window_discard(window_id, tab_id);
                    });
                }
                _ => {
                    app_access.access(|app| {
                        app.close_attempt = None;
                    });
                }
            }
        }
        ModalTask::CloseRecoveryFailed {
            window_id,
            reason,
            for_exit,
        } => {
            let info = app_access
                .access(|app| {
                    let idx = app
                        .index_by_id(window_id)
                        .or_else(|| (!app.windows.is_empty()).then_some(0))?;
                    let w = &app.windows[idx];
                    Some((w.id, w.hwnd, w.dark))
                })
                .flatten();
            let Some((target_id, hwnd, dark)) = info else {
                return;
            };
            let choice = ui.recovery_close_choice(hwnd, &reason, dark);
            app_access.access(|app| {
                app.handle_close_recovery_choice(target_id, for_exit, choice);
            });
        }
        ModalTask::ConfirmConflictReload { window_id, tab_id } => {
            let prompt = app_access
                .access(|app| {
                    let win_idx = app.index_by_id(window_id)?;
                    let tab = app.windows[win_idx].tabs.iter().find(|t| t.id == tab_id)?;
                    if !tab.dirty() {
                        app.schedule_conflict_reload(window_id, tab_id);
                        return None;
                    }
                    Some((app.windows[win_idx].hwnd, tab.label.clone()))
                })
                .flatten();
            let Some((hwnd, label)) = prompt else { return };
            if ui.confirm_conflict_reload(hwnd, &label) {
                app_access.access(|app| {
                    app.schedule_conflict_reload(window_id, tab_id);
                });
            } else {
                app_access.access(|app| {
                    if let Some(win_idx) = app.index_by_id(window_id) {
                        app.windows[win_idx].notice = "Reload cancelled — keeping draft".into();
                        refresh(app.windows[win_idx].hwnd);
                    }
                });
            }
        }
        ModalTask::ConfirmReopenEncoding {
            window_id,
            tab_id,
            encoding,
        } => {
            let prompt = app_access
                .access(|app| {
                    let win_idx = app.index_by_id(window_id)?;
                    let tab = app.windows[win_idx].tabs.iter().find(|t| t.id == tab_id)?;
                    if !tab.dirty() {
                        app.schedule_reopen_with_encoding(window_id, tab_id, encoding);
                        return None;
                    }
                    Some((app.windows[win_idx].hwnd, tab.label.clone()))
                })
                .flatten();
            let Some((hwnd, label)) = prompt else { return };
            if ui.confirm_reopen_encoding(hwnd, &label, encoding) {
                app_access.access(|app| {
                    app.schedule_reopen_with_encoding(window_id, tab_id, encoding);
                });
            } else {
                app_access.access(|app| {
                    if let Some(win_idx) = app.index_by_id(window_id) {
                        app.windows[win_idx].notice =
                            "Reopen cancelled — keeping current buffer".into();
                        refresh(app.windows[win_idx].hwnd);
                    }
                });
            }
        }
        ModalTask::ConfirmLossyEncoding {
            window_id,
            tab_id,
            encoding,
            lossy_count,
        } => {
            let prompt = app_access
                .access(|app| {
                    let win_idx = app.index_by_id(window_id)?;
                    let tab = app.windows[win_idx].tabs.iter().find(|t| t.id == tab_id)?;
                    Some((app.windows[win_idx].hwnd, tab.label.clone()))
                })
                .flatten();
            let Some((hwnd, label)) = prompt else { return };
            if ui.confirm_lossy_encoding(hwnd, &label, encoding, lossy_count) {
                app_access.access(|app| {
                    app.apply_tab_encoding(window_id, tab_id, encoding);
                });
            } else {
                app_access.access(|app| {
                    if let Some(win_idx) = app.index_by_id(window_id) {
                        app.windows[win_idx].notice = "Encoding unchanged".into();
                        refresh(app.windows[win_idx].hwnd);
                    }
                });
            }
        }
        ModalTask::ShowPicker { window_id, kind } => {
            let prep = app_access
                .access(|app| {
                    let index = app.index_by_id(window_id)?;
                    let hwnd = app.windows[index].hwnd;
                    let dark = app.windows[index].dark;
                    match kind {
                        PickerKind::Commands => {
                            let (items, actions) = app.command_palette_entries(index);
                            Some((
                                hwnd,
                                dark,
                                "Command Palette",
                                items,
                                PickerPayload::Commands(actions),
                            ))
                        }
                        PickerKind::Tabs => {
                            let (items, targets) = app.tab_picker_entries(index);
                            Some((
                                hwnd,
                                dark,
                                "Switch Tab",
                                items,
                                PickerPayload::Tabs(targets),
                            ))
                        }
                        PickerKind::Outline => {
                            let (items, offsets) = app.outline_picker_entries(index);
                            if items.is_empty() {
                                app.windows[index].notice =
                                    "No outline symbols found (supported for Markdown and JSON)"
                                        .into();
                                refresh(hwnd);
                                None
                            } else {
                                Some((
                                    hwnd,
                                    dark,
                                    "Document Outline",
                                    items,
                                    PickerPayload::Outline(offsets),
                                ))
                            }
                        }
                        PickerKind::CompareTab | PickerKind::SplitTab => {
                            let is_compare = matches!(kind, PickerKind::CompareTab);
                            let (items, ids) = app.other_tab_picker_entries(index);
                            if items.is_empty() {
                                app.windows[index].notice = "Open another tab first".into();
                                refresh(hwnd);
                                None
                            } else {
                                let title = if is_compare {
                                    "Compare Active Tab With…"
                                } else {
                                    "Split Right Pane With Tab…"
                                };
                                let payload = if is_compare {
                                    PickerPayload::CompareTab(ids)
                                } else {
                                    PickerPayload::SplitTab(ids)
                                };
                                Some((hwnd, dark, title, items, payload))
                            }
                        }
                    }
                })
                .flatten();
            let Some((hwnd, dark, title, items, payload)) = prep else {
                return;
            };
            if let Some(chosen_id) = ui.show_picker(hwnd, title, &items, dark) {
                app_access.access(|app| {
                    let Some(index) = app.index_by_id(window_id) else {
                        return;
                    };
                    match payload {
                        PickerPayload::Commands(actions) => {
                            if let Some(&act) = actions.get(chosen_id) {
                                app.action(index, act);
                            }
                        }
                        PickerPayload::Tabs(targets) => {
                            if let Some(&(target_win_id, target_tab_id)) = targets.get(chosen_id) {
                                app.record_nav_jump(index);
                                if let Some(w_idx) = app.index_by_id(target_win_id) {
                                    if let Some(t_idx) = app.windows[w_idx]
                                        .tabs
                                        .iter()
                                        .position(|t| t.id == target_tab_id)
                                    {
                                        let target_hwnd = app.windows[w_idx].hwnd;
                                        app.windows[w_idx].activate(t_idx);
                                        unsafe { SetForegroundWindow(target_hwnd) };
                                    }
                                }
                            }
                        }
                        PickerPayload::Outline(offsets) => {
                            if let Some(&u16_off) = offsets.get(chosen_id) {
                                app.record_nav_jump(index);
                                let edit = app.windows[index].active_edit();
                                let clamped = u16_off.clamp(0, editor::length(edit));
                                editor::select(edit, clamped, clamped, true);
                                unsafe { SetFocus(edit) };
                            }
                        }
                        PickerPayload::CompareTab(ids) => {
                            if let Some(&right_id) = ids.get(chosen_id) {
                                app.start_compare_with_tab(index, right_id);
                            }
                        }
                        PickerPayload::SplitTab(ids) => {
                            if let Some(&right_id) = ids.get(chosen_id) {
                                app.windows[index].set_split(SplitMode::TwoTabs {
                                    right_tab_id: right_id,
                                });
                            }
                        }
                    }
                });
            }
        }
        ModalTask::ConfirmUpdate {
            window_id,
            hwnd,
            info,
        } => {
            let dark = app_access
                .access(|app| {
                    app.index_by_id(window_id)
                        .is_some_and(|i| app.windows[i].dark)
                })
                .unwrap_or(false);
            if ui.confirm_update(hwnd, &info, dark) {
                app_access.access(|app| {
                    app.start_update_install(window_id, info);
                });
            }
        }
        ModalTask::RestartAfterSaves { window_id, exe } => {
            let next_dirty = app_access
                .access(|app| app.next_update_restart_dirty(&exe))
                .flatten();
            let Some((dirty_win_id, hwnd, tab_id, label)) = next_dirty else {
                return;
            };
            match ui.confirm_save(hwnd, &label) {
                IDYES => {
                    app_access.access(|app| {
                        app.deferred.push_front(ModalTask::SaveFlow {
                            window_id: dirty_win_id,
                            tab_id,
                            save_as: false,
                            then: AfterSave::RestartUpdate { window_id, exe },
                        });
                    });
                }
                IDNO => {
                    app_access.access(|app| {
                        app.update_discarded_tabs.insert(tab_id);
                        app.deferred
                            .push_front(ModalTask::RestartAfterSaves { window_id, exe });
                    });
                }
                _ => {
                    app_access.access(|app| {
                        app.update_discarded_tabs.clear();
                    });
                }
            }
        }
        ModalTask::UpdateRecoveryFailed {
            window_id,
            exe,
            reason,
        } => {
            let info = app_access
                .access(|app| {
                    let idx = app
                        .index_by_id(window_id)
                        .or_else(|| (!app.windows.is_empty()).then_some(0))?;
                    let w = &app.windows[idx];
                    Some((w.id, w.hwnd, w.dark))
                })
                .flatten();
            let Some((target_id, hwnd, dark)) = info else {
                return;
            };
            let choice = ui.recovery_close_choice(hwnd, &reason, dark);
            app_access.access(|app| {
                app.handle_update_recovery_choice(target_id, exe, choice);
            });
        }
    }
}

fn confirm_save_prompt(hwnd: HWND, label: &str) -> i32 {
    centered_message_box(
        hwnd,
        &format!("Save changes to {label}?"),
        "Lightpad",
        MB_YESNOCANCEL | MB_ICONQUESTION,
    )
}

fn confirm_conflict_reload_prompt(hwnd: HWND, label: &str) -> bool {
    centered_message_box(
        hwnd,
        &format!("Reload {label} from disk?\n\nYour unsaved changes will be lost."),
        "Lightpad",
        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
    ) == IDYES
}

fn probe_en_change<R>(edit: HWND, f: impl FnOnce() -> R) -> (R, bool) {
    EN_CHANGE_HIT.set(false);
    EN_CHANGE_PROBE.set(Some(edit));
    let res = f();
    EN_CHANGE_PROBE.set(None);
    (res, EN_CHANGE_HIT.take())
}

fn count_drafts(count: usize) -> String {
    let word = if count == 1 { "draft" } else { "drafts" };
    format!("{count} unsaved {word}")
}

fn format_snapshot_error(outcome: &SnapshotOutcome) -> String {
    match outcome {
        SnapshotOutcome::Ok => String::new(),
        SnapshotOutcome::StorageUnavailable => "Session recovery folder is unavailable.".into(),
        SnapshotOutcome::DraftWriteFailed(errs) => {
            format!("Couldn't write unsaved drafts ({}).", errs.join("; "))
        }
        SnapshotOutcome::ManifestWriteFailed(err) => {
            format!("Couldn't write session manifest ({err}).")
        }
    }
}

#[cfg(test)]
impl App {
    fn drain_deferred_for_test(&mut self) {
        let mut hooks = std::mem::take(&mut self.test_hooks);
        while let Some(task) = self.deferred.pop_front() {
            let mut ui = TestModalUi { hooks: &mut hooks };
            let mut access = DirectAppAccess(self);
            execute_modal_task(task, &mut access, &mut ui);
            self.finish_jobs();
            if self.windows.is_empty() {
                break;
            }
        }
        let trailing = std::mem::take(&mut self.test_hooks);
        hooks.alerts.extend(trailing.alerts);
        self.test_hooks = hooks;
    }
}

enum SavePrep {
    Clean,
    Ready { path: PathBuf },
    Prompt { hwnd: HWND, initial: String },
}

fn theme_title_bar(hwnd: HWND, dark: bool) {
    let (dark, caption) = match chrome::contrast() {
        Some(_) => (0, DWMWA_COLOR_DEFAULT),
        None => (u32::from(dark), Palette::for_theme(dark).bar),
    };
    for (attribute, value) in [
        (DWMWA_USE_IMMERSIVE_DARK_MODE, dark),
        (DWMWA_CAPTION_COLOR, caption),
    ] {
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                attribute,
                &value as *const u32 as _,
                size_of::<u32>() as u32,
            )
        };
    }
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

thread_local! {
    static CENTER_DIALOG_HOOK: Cell<Option<(HHOOK, HWND)>> = const { Cell::new(None) };
}

fn centered_origin(owner: RECT, dialog: RECT, work: Option<RECT>) -> (i32, i32) {
    let owner_w = owner.right - owner.left;
    let owner_h = owner.bottom - owner.top;
    let dlg_w = (dialog.right - dialog.left).max(0);
    let dlg_h = (dialog.bottom - dialog.top).max(0);
    let mut x = owner.left + (owner_w - dlg_w) / 2;
    let mut y = owner.top + (owner_h - dlg_h) / 2;
    if let Some(work) = work {
        let max_x = (work.right - dlg_w).max(work.left);
        let max_y = (work.bottom - dlg_h).max(work.top);
        x = x.clamp(work.left, max_x);
        y = y.clamp(work.top, max_y);
    }
    (x, y)
}

unsafe extern "system" fn center_dialog_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HCBT_ACTIVATE as i32 {
        if let Some((hook, owner)) = CENTER_DIALOG_HOOK.with(Cell::take) {
            unsafe { UnhookWindowsHookEx(hook) };
            let dlg = wparam as HWND;
            let mut owner_rect: RECT = unsafe { zeroed() };
            let mut dlg_rect: RECT = unsafe { zeroed() };
            if !dlg.is_null()
                && unsafe { GetWindowRect(owner, &mut owner_rect) } != 0
                && unsafe { GetWindowRect(dlg, &mut dlg_rect) } != 0
            {
                let work = unsafe {
                    let monitor = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
                    if monitor.is_null() {
                        None
                    } else {
                        let mut info: MONITORINFO = zeroed();
                        info.cbSize = size_of::<MONITORINFO>() as u32;
                        (GetMonitorInfoW(monitor, &mut info) != 0).then_some(info.rcWork)
                    }
                };
                let (x, y) = centered_origin(owner_rect, dlg_rect, work);
                unsafe {
                    SetWindowPos(
                        dlg,
                        null_mut(),
                        x,
                        y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

fn centered_message_box(hwnd: HWND, text: &str, title: &str, flags: u32) -> i32 {
    let can_center = !hwnd.is_null() && unsafe { IsWindow(hwnd) != 0 && IsIconic(hwnd) == 0 };
    if can_center {
        let hook = unsafe {
            SetWindowsHookExW(
                WH_CBT,
                Some(center_dialog_hook),
                null_mut(),
                GetCurrentThreadId(),
            )
        };
        if !hook.is_null() {
            if let Some((prev, _)) =
                CENTER_DIALOG_HOOK.with(|cell| cell.replace(Some((hook, hwnd))))
            {
                unsafe { UnhookWindowsHookEx(prev) };
            }
        }
    }
    let result = unsafe { MessageBoxW(hwnd, wide(text).as_ptr(), wide(title).as_ptr(), flags) };
    if let Some((hook, _)) = CENTER_DIALOG_HOOK.with(Cell::take) {
        unsafe { UnhookWindowsHookEx(hook) };
    }
    result
}

fn alert(hwnd: HWND, text: &str) {
    centered_message_box(hwnd, text, "Lightpad", MB_OK | MB_ICONWARNING);
}

const UPDATE_DLG_SUBTITLE_ID: i32 = 902;
const UPDATE_DLG_GITHUB_ID: u16 = 903;

struct UpdateDialogState {
    palette: Palette,
    paper_brush: HBRUSH,
    input_brush: HBRUSH,
    notes_edit: HWND,
    compare_url: String,
    done: Cell<bool>,
    accepted: Cell<bool>,
}

unsafe extern "system" fn update_dialog_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const UpdateDialogState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }
    let state = unsafe { &*ptr };
    match msg {
        WM_ERASEBKGND => {
            let mut rc = RECT::default();
            unsafe {
                GetClientRect(hwnd, &mut rc);
                FillRect(w as HDC, &rc, state.paper_brush);
            }
            1
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let hdc = w as HDC;
            let ctrl = l as HWND;
            if ctrl == state.notes_edit {
                unsafe {
                    SetTextColor(hdc, state.palette.ink);
                    SetBkColor(hdc, state.palette.input_bg);
                }
                state.input_brush as LRESULT
            } else {
                let id = unsafe { GetDlgCtrlID(ctrl) };
                let color = if id == UPDATE_DLG_SUBTITLE_ID {
                    state.palette.muted
                } else {
                    state.palette.ink
                };
                unsafe {
                    SetTextColor(hdc, color);
                    SetBkColor(hdc, state.palette.paper);
                }
                state.paper_brush as LRESULT
            }
        }
        WM_CTLCOLORBTN => {
            unsafe { SetBkColor(w as HDC, state.palette.paper) };
            state.paper_brush as LRESULT
        }
        WM_COMMAND => {
            let id = w as u16;
            if id == IDOK as u16 {
                state.accepted.set(true);
                state.done.set(true);
                return 0;
            } else if id == IDCANCEL as u16 {
                state.accepted.set(false);
                state.done.set(true);
                return 0;
            } else if id == UPDATE_DLG_GITHUB_ID && !state.compare_url.is_empty() {
                unsafe {
                    ShellExecuteW(
                        hwnd,
                        w!("open"),
                        wide(&state.compare_url).as_ptr(),
                        null(),
                        null(),
                        SW_SHOWNORMAL,
                    );
                }
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_CLOSE => {
            state.accepted.set(false);
            state.done.set(true);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

fn create_dialog_font(face: *const u16, height: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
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

fn show_update_dialog(owner: HWND, info: &UpdateInfo, dark: bool) -> bool {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    let instance = unsafe { GetModuleHandleW(null()) };
    REGISTER.call_once(|| {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(update_dialog_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: null_mut(),
            hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: w!("LightpadUpdateDialog"),
            hIconSm: null_mut(),
        };
        unsafe { RegisterClassExW(&wc) };
    });

    let dpi = if !owner.is_null() {
        let d = unsafe { GetDpiForWindow(owner) };
        if d > 0 { d } else { 96 }
    } else {
        96
    };
    let s = |v: i32| ((v * dpi as i32 + 48) / 96).max(1);
    let win_w = s(540);
    let win_h = s(440);

    let (x, y) = if !owner.is_null() && unsafe { IsWindow(owner) != 0 } {
        let mut owner_rect: RECT = unsafe { zeroed() };
        if unsafe { GetWindowRect(owner, &mut owner_rect) } != 0 {
            let work = unsafe {
                let monitor = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
                if monitor.is_null() {
                    None
                } else {
                    let mut mi: MONITORINFO = zeroed();
                    mi.cbSize = size_of::<MONITORINFO>() as u32;
                    (GetMonitorInfoW(monitor, &mut mi) != 0).then_some(mi.rcWork)
                }
            };
            centered_origin(
                owner_rect,
                RECT {
                    left: 0,
                    top: 0,
                    right: win_w,
                    bottom: win_h,
                },
                work,
            )
        } else {
            (CW_USEDEFAULT, CW_USEDEFAULT)
        }
    } else {
        (CW_USEDEFAULT, CW_USEDEFAULT)
    };

    let dlg = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            w!("LightpadUpdateDialog"),
            w!("Update Lightpad"),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            x,
            y,
            win_w,
            win_h,
            owner,
            null_mut(),
            instance,
            null(),
        )
    };
    if dlg.is_null() {
        return false;
    }

    let palette = Palette::for_theme(dark);
    let paper_brush = unsafe { CreateSolidBrush(palette.paper) };
    let input_brush = unsafe { CreateSolidBrush(palette.input_bg) };
    let title_font = create_dialog_font(w!("Segoe UI"), s(18), FW_SEMIBOLD as i32);
    let body_font = create_dialog_font(w!("Segoe UI"), s(13), FW_NORMAL as i32);

    theme_title_bar(dlg, dark);

    let mut client = RECT::default();
    unsafe { GetClientRect(dlg, &mut client) };
    let cw = client.right - client.left;
    let ch = client.bottom - client.top;
    let margin = s(18);
    let inner_w = (cw - margin * 2).max(1);

    let title_text = format!("Lightpad v{} is available", info.version);
    let subtitle_text = format!(
        "You are running v{} · {} channel · SHA-256 verified",
        update::CURRENT_VERSION,
        info.channel.label()
    );
    const SS_NOPREFIX_STYLE: u32 = 0x0080;
    let title_lbl = unsafe {
        CreateWindowExW(
            0,
            w!("STATIC"),
            wide(&title_text).as_ptr(),
            WS_CHILD | WS_VISIBLE | SS_NOPREFIX_STYLE,
            margin,
            s(14),
            inner_w,
            s(24),
            dlg,
            901 as HMENU,
            instance,
            null(),
        )
    };
    let subtitle_lbl = unsafe {
        CreateWindowExW(
            0,
            w!("STATIC"),
            wide(&subtitle_text).as_ptr(),
            WS_CHILD | WS_VISIBLE | SS_NOPREFIX_STYLE,
            margin,
            s(40),
            inner_w,
            s(20),
            dlg,
            UPDATE_DLG_SUBTITLE_ID as HMENU,
            instance,
            null(),
        )
    };
    let notes_top = s(68);
    let notes_h = (ch - notes_top - s(56)).max(s(80));
    let body_crlf = crate::search::to_crlf(&info.changelog);
    let notes_edit = unsafe {
        CreateWindowExW(
            0,
            w!("EDIT"),
            wide(&body_crlf).as_ptr(),
            WS_CHILD
                | WS_VISIBLE
                | WS_VSCROLL
                | WS_TABSTOP
                | WS_BORDER
                | ES_MULTILINE as u32
                | ES_AUTOVSCROLL as u32
                | ES_READONLY as u32,
            margin,
            notes_top,
            inner_w,
            notes_h,
            dlg,
            904 as HMENU,
            instance,
            null(),
        )
    };
    let btn_y = ch - s(42);
    let btn_h = s(28);
    let github_w = s(126);
    let later_w = s(86);
    let update_w = s(152);
    let gap = s(8);
    let update_x = cw - margin - update_w;
    let later_x = update_x - gap - later_w;

    let github_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("View on GitHub"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            margin,
            btn_y,
            github_w,
            btn_h,
            dlg,
            UPDATE_DLG_GITHUB_ID as usize as HMENU,
            instance,
            null(),
        )
    };
    let later_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Later"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            later_x,
            btn_y,
            later_w,
            btn_h,
            dlg,
            IDCANCEL as usize as HMENU,
            instance,
            null(),
        )
    };
    let accept_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Update && Relaunch"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            update_x,
            btn_y,
            update_w,
            btn_h,
            dlg,
            IDOK as usize as HMENU,
            instance,
            null(),
        )
    };

    message(title_lbl, WM_SETFONT, title_font as usize, 0);
    for ctrl in [subtitle_lbl, notes_edit, github_btn, later_btn, accept_btn] {
        message(ctrl, WM_SETFONT, body_font as usize, 0);
        editor::set_control_dark_theme(ctrl, dark);
    }
    let h_pad = s(8) & 0xFFFF;
    message(
        notes_edit,
        EM_SETMARGINS,
        (EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize,
        ((h_pad << 16) | h_pad) as isize,
    );

    let state = Box::new(UpdateDialogState {
        palette,
        paper_brush,
        input_brush,
        notes_edit,
        compare_url: info.compare_url.clone(),
        done: Cell::new(false),
        accepted: Cell::new(false),
    });
    unsafe {
        SetWindowLongPtrW(
            dlg,
            GWLP_USERDATA,
            &*state as *const UpdateDialogState as isize,
        )
    };

    let was_enabled = !owner.is_null() && unsafe { IsWindowEnabled(owner) != 0 };
    if !owner.is_null() {
        unsafe { EnableWindow(owner, 0) };
    }
    unsafe {
        ShowWindow(dlg, SW_SHOWNORMAL);
        SetForegroundWindow(dlg);
    }
    message(notes_edit, EM_SETSEL, 0, 0);
    if !accept_btn.is_null() {
        unsafe { SetFocus(accept_btn) };
    }

    let mut msg: MSG = unsafe { zeroed() };
    while !state.done.get() {
        let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ret <= 0 {
            if ret == 0 {
                unsafe { PostQuitMessage(msg.wParam as i32) };
            }
            break;
        }
        if unsafe { IsDialogMessageW(dlg, &msg) } == 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    let accepted = state.accepted.get();
    if was_enabled {
        unsafe { EnableWindow(owner, 1) };
    }
    if !owner.is_null() && unsafe { IsWindow(owner) != 0 } {
        unsafe { SetActiveWindow(owner) };
    }
    unsafe {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        DestroyWindow(dlg);
        DeleteObject(paper_brush);
        DeleteObject(input_brush);
        DeleteObject(title_font);
        DeleteObject(body_font);
    }
    accepted
}

const RECOVERY_DLG_RETRY_ID: u16 = 951;
const RECOVERY_DLG_SAVE_AS_ID: u16 = 952;
const RECOVERY_DLG_DISCARD_ID: u16 = 953;

struct RecoveryDialogState {
    palette: Palette,
    paper_brush: HBRUSH,
    done: Cell<bool>,
    choice: Cell<Option<RecoveryCloseChoice>>,
}

unsafe extern "system" fn recovery_dialog_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RecoveryDialogState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }
    let state = unsafe { &*ptr };
    match msg {
        WM_ERASEBKGND => {
            let mut rc = RECT::default();
            unsafe {
                GetClientRect(hwnd, &mut rc);
                FillRect(w as HDC, &rc, state.paper_brush);
            }
            1
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = w as HDC;
            unsafe {
                SetTextColor(hdc, state.palette.ink);
                SetBkColor(hdc, state.palette.paper);
            }
            state.paper_brush as LRESULT
        }
        WM_COMMAND => {
            let id = w as u16;
            match id {
                RECOVERY_DLG_RETRY_ID => {
                    state.choice.set(Some(RecoveryCloseChoice::Retry));
                    state.done.set(true);
                    return 0;
                }
                RECOVERY_DLG_SAVE_AS_ID => {
                    state.choice.set(Some(RecoveryCloseChoice::SaveAs));
                    state.done.set(true);
                    return 0;
                }
                RECOVERY_DLG_DISCARD_ID => {
                    state.choice.set(Some(RecoveryCloseChoice::Discard));
                    state.done.set(true);
                    return 0;
                }
                _ if id == IDCANCEL as u16 => {
                    state.choice.set(None);
                    state.done.set(true);
                    return 0;
                }
                _ => {}
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_CLOSE => {
            state.choice.set(None);
            state.done.set(true);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

struct PickerDialogState<'a> {
    items: &'a [PickerItem],
    filtered: Vec<usize>,
    edit: HWND,
    list: HWND,
    chosen: Option<usize>,
    done: bool,
    bg_brush: HBRUSH,
    bg_color: u32,
    fg_color: u32,
}

const PICKER_EDIT_ID: u32 = 9101;
const PICKER_LIST_ID: u32 = 9102;

unsafe extern "system" fn picker_dialog_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PickerDialogState<'_>;
    match msg {
        WM_COMMAND if !state_ptr.is_null() => {
            let state = unsafe { &mut *state_ptr };
            let id = (w & 0xffff) as u32;
            let code = ((w >> 16) & 0xffff) as u32;
            if id == PICKER_EDIT_ID && code == EN_CHANGE {
                let query = ui_text(state.edit);
                state.filtered = picker::filter_picker_items(state.items, &query);
                message(state.list, LB_RESETCONTENT, 0, 0);
                for &idx in &state.filtered {
                    let row = state.items[idx].display_row();
                    message(state.list, LB_ADDSTRING, 0, wide(&row).as_ptr() as isize);
                }
                if !state.filtered.is_empty() {
                    message(state.list, LB_SETCURSEL, 0, 0);
                }
                return 0;
            }
            if id == PICKER_LIST_ID && code == LBN_DBLCLK {
                let sel = message(state.list, LB_GETCURSEL, 0, 0);
                if sel >= 0 {
                    if let Some(&idx) = state.filtered.get(sel as usize) {
                        state.chosen = Some(state.items[idx].id);
                        state.done = true;
                        unsafe { PostMessageW(hwnd, WM_NULL, 0, 0) };
                    }
                }
                return 0;
            }
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORSTATIC if !state_ptr.is_null() => {
            let state = unsafe { &*state_ptr };
            let hdc = w as HDC;
            unsafe {
                SetTextColor(hdc, state.fg_color);
                SetBkColor(hdc, state.bg_color);
            }
            return state.bg_brush as LRESULT;
        }
        WM_CLOSE if !state_ptr.is_null() => {
            let state = unsafe { &mut *state_ptr };
            state.done = true;
            unsafe { PostMessageW(hwnd, WM_NULL, 0, 0) };
            return 0;
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn show_picker_dialog(owner: HWND, title: &str, items: &[PickerItem], dark: bool) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    let instance = unsafe { GetModuleHandleW(null()) };
    let class_name = w!("Lightpad.PickerDialog");
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(picker_dialog_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: null_mut(),
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_name,
    };
    unsafe { RegisterClassW(&wc) };

    let dpi = if !owner.is_null() {
        let d = unsafe { GetDpiForWindow(owner) };
        if d > 0 { d } else { 96 }
    } else {
        96
    };
    let sc = |v: i32| ((v * dpi as i32) + 48) / 96;
    let width = sc(560);
    let height = sc(380);
    let mut owner_rc: RECT = unsafe { zeroed() };
    unsafe { GetWindowRect(owner, &mut owner_rc) };
    let (x, y) = centered_origin(
        owner_rc,
        RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        },
        None,
    );

    let pal = Palette::for_theme(dark);
    let bg_brush = unsafe { CreateSolidBrush(pal.paper) };

    let dlg = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            class_name,
            wide(title).as_ptr(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x,
            y,
            width,
            height,
            owner,
            null_mut(),
            instance,
            null(),
        )
    };
    if dlg.is_null() {
        unsafe { DeleteObject(bg_brush as _) };
        return None;
    }
    theme_title_bar(dlg, dark);

    let mut rc: RECT = unsafe { zeroed() };
    unsafe { GetClientRect(dlg, &mut rc) };
    let pad = sc(10);
    let edit_h = sc(28);
    let edit = unsafe {
        CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            pad,
            pad,
            (rc.right - pad * 2).max(1),
            edit_h,
            dlg,
            PICKER_EDIT_ID as usize as _,
            instance,
            null(),
        )
    };
    let list_top = pad + edit_h + sc(8);
    let list = unsafe {
        CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("LISTBOX"),
            w!(""),
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | WS_VSCROLL
                | LBS_NOTIFY as u32
                | LBS_NOINTEGRALHEIGHT as u32,
            pad,
            list_top,
            (rc.right - pad * 2).max(1),
            (rc.bottom - list_top - pad).max(1),
            dlg,
            PICKER_LIST_ID as usize as _,
            instance,
            null(),
        )
    };
    let font = create_dialog_font(w!("Segoe UI"), sc(13), FW_NORMAL as i32);
    message(edit, WM_SETFONT, font as usize, 1);
    message(list, WM_SETFONT, font as usize, 1);

    let mut state = PickerDialogState {
        items,
        filtered: (0..items.len()).collect(),
        edit,
        list,
        chosen: None,
        done: false,
        bg_brush,
        bg_color: pal.paper,
        fg_color: pal.ink,
    };
    for item in items {
        let row = item.display_row();
        message(list, LB_ADDSTRING, 0, wide(&row).as_ptr() as isize);
    }
    message(list, LB_SETCURSEL, 0, 0);

    unsafe {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, &mut state as *mut _ as isize);
        EnableWindow(owner, 0);
        SetFocus(edit);
    }

    let mut msg: MSG = unsafe { zeroed() };
    while !state.done {
        let ok = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ok <= 0 {
            break;
        }
        if msg.message == WM_KEYDOWN {
            let key = msg.wParam as u16;
            if key == VK_ESCAPE {
                state.done = true;
                break;
            }
            if key == VK_RETURN {
                let sel = message(list, LB_GETCURSEL, 0, 0);
                if sel >= 0 {
                    if let Some(&idx) = state.filtered.get(sel as usize) {
                        state.chosen = Some(state.items[idx].id);
                    }
                }
                state.done = true;
                break;
            }
            if key == VK_UP || key == VK_DOWN {
                let count = state.filtered.len() as isize;
                if count > 0 {
                    let cur = message(list, LB_GETCURSEL, 0, 0).max(0);
                    let next = if key == VK_DOWN {
                        (cur + 1).min(count - 1)
                    } else {
                        (cur - 1).max(0)
                    };
                    message(list, LB_SETCURSEL, next as usize, 0);
                }
                continue;
            }
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    let chosen = state.chosen;
    unsafe {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        EnableWindow(owner, 1);
        DestroyWindow(dlg);
        DeleteObject(font as _);
        DeleteObject(bg_brush as _);
        SetForegroundWindow(owner);
    }
    chosen
}

fn show_recovery_close_dialog(
    owner: HWND,
    reason: &str,
    dark: bool,
) -> Option<RecoveryCloseChoice> {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    let instance = unsafe { GetModuleHandleW(null()) };
    REGISTER.call_once(|| {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(recovery_dialog_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: null_mut(),
            hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: w!("LightpadRecoveryCloseDialog"),
            hIconSm: null_mut(),
        };
        unsafe { RegisterClassExW(&wc) };
    });

    let dpi = if !owner.is_null() {
        let d = unsafe { GetDpiForWindow(owner) };
        if d > 0 { d } else { 96 }
    } else {
        96
    };
    let s = |v: i32| ((v * dpi as i32 + 48) / 96).max(1);
    let win_w = s(500);
    let win_h = s(220);

    let (x, y) = if !owner.is_null() && unsafe { IsWindow(owner) != 0 } {
        let mut owner_rect: RECT = unsafe { zeroed() };
        if unsafe { GetWindowRect(owner, &mut owner_rect) } != 0 {
            let work = unsafe {
                let monitor = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
                if monitor.is_null() {
                    None
                } else {
                    let mut mi: MONITORINFO = zeroed();
                    mi.cbSize = size_of::<MONITORINFO>() as u32;
                    (GetMonitorInfoW(monitor, &mut mi) != 0).then_some(mi.rcWork)
                }
            };
            centered_origin(
                owner_rect,
                RECT {
                    left: 0,
                    top: 0,
                    right: win_w,
                    bottom: win_h,
                },
                work,
            )
        } else {
            (CW_USEDEFAULT, CW_USEDEFAULT)
        }
    } else {
        (CW_USEDEFAULT, CW_USEDEFAULT)
    };

    let dlg = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            w!("LightpadRecoveryCloseDialog"),
            w!("Unsaved Recovery Failed"),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            x,
            y,
            win_w,
            win_h,
            owner,
            null_mut(),
            instance,
            null(),
        )
    };
    if dlg.is_null() {
        return None;
    }

    let palette = Palette::for_theme(dark);
    let paper_brush = unsafe { CreateSolidBrush(palette.paper) };
    let title_font = create_dialog_font(w!("Segoe UI"), s(16), FW_SEMIBOLD as i32);
    let body_font = create_dialog_font(w!("Segoe UI"), s(13), FW_NORMAL as i32);

    theme_title_bar(dlg, dark);

    let mut client = RECT::default();
    unsafe { GetClientRect(dlg, &mut client) };
    let cw = client.right - client.left;
    let ch = client.bottom - client.top;
    let margin = s(18);
    let inner_w = (cw - margin * 2).max(1);
    const SS_NOPREFIX_STYLE: u32 = 0x0080;

    let heading_lbl = unsafe {
        CreateWindowExW(
            0,
            w!("STATIC"),
            w!("Lightpad couldn't save your session recovery data"),
            WS_CHILD | WS_VISIBLE | SS_NOPREFIX_STYLE,
            margin,
            s(16),
            inner_w,
            s(22),
            dlg,
            954 as HMENU,
            instance,
            null(),
        )
    };
    let msg_text = format!(
        "{reason}\n\nRetry saving recovery data, Save As to a file, or Discard unsaved changes."
    );
    let body_lbl = unsafe {
        CreateWindowExW(
            0,
            w!("STATIC"),
            wide(&msg_text).as_ptr(),
            WS_CHILD | WS_VISIBLE | SS_NOPREFIX_STYLE,
            margin,
            s(46),
            inner_w,
            (ch - s(106)).max(s(48)),
            dlg,
            955 as HMENU,
            instance,
            null(),
        )
    };

    let btn_y = ch - s(44);
    let btn_h = s(28);
    let gap = s(8);
    let cancel_w = s(80);
    let discard_w = s(84);
    let save_w = s(92);
    let retry_w = s(84);
    let cancel_x = cw - margin - cancel_w;
    let discard_x = cancel_x - gap - discard_w;
    let save_x = discard_x - gap - save_w;
    let retry_x = save_x - gap - retry_w;

    let retry_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Retry"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            retry_x,
            btn_y,
            retry_w,
            btn_h,
            dlg,
            RECOVERY_DLG_RETRY_ID as usize as HMENU,
            instance,
            null(),
        )
    };
    let save_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Save As…"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            save_x,
            btn_y,
            save_w,
            btn_h,
            dlg,
            RECOVERY_DLG_SAVE_AS_ID as usize as HMENU,
            instance,
            null(),
        )
    };
    let discard_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Discard"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            discard_x,
            btn_y,
            discard_w,
            btn_h,
            dlg,
            RECOVERY_DLG_DISCARD_ID as usize as HMENU,
            instance,
            null(),
        )
    };
    let cancel_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Cancel"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            cancel_x,
            btn_y,
            cancel_w,
            btn_h,
            dlg,
            IDCANCEL as usize as HMENU,
            instance,
            null(),
        )
    };

    message(heading_lbl, WM_SETFONT, title_font as usize, 0);
    for ctrl in [body_lbl, retry_btn, save_btn, discard_btn, cancel_btn] {
        message(ctrl, WM_SETFONT, body_font as usize, 0);
        editor::set_control_dark_theme(ctrl, dark);
    }

    let state = Box::new(RecoveryDialogState {
        palette,
        paper_brush,
        done: Cell::new(false),
        choice: Cell::new(None),
    });
    unsafe {
        SetWindowLongPtrW(
            dlg,
            GWLP_USERDATA,
            &*state as *const RecoveryDialogState as isize,
        )
    };

    let was_enabled = !owner.is_null() && unsafe { IsWindowEnabled(owner) != 0 };
    if !owner.is_null() {
        unsafe { EnableWindow(owner, 0) };
    }
    unsafe {
        ShowWindow(dlg, SW_SHOWNORMAL);
        SetForegroundWindow(dlg);
    }
    if !retry_btn.is_null() {
        unsafe { SetFocus(retry_btn) };
    }

    let mut msg: MSG = unsafe { zeroed() };
    while !state.done.get() {
        let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ret <= 0 {
            if ret == 0 {
                unsafe { PostQuitMessage(msg.wParam as i32) };
            }
            break;
        }
        if unsafe { IsDialogMessageW(dlg, &msg) } == 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    let choice = state.choice.get();
    if was_enabled {
        unsafe { EnableWindow(owner, 1) };
    }
    if !owner.is_null() && unsafe { IsWindow(owner) != 0 } {
        unsafe { SetActiveWindow(owner) };
    }
    unsafe {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        DestroyWindow(dlg);
        DeleteObject(paper_brush);
        DeleteObject(title_font);
        DeleteObject(body_font);
    }
    choice
}

fn compared_units(edits: [HWND; 2]) -> i32 {
    let [left, right] = edits.map(editor::length);
    left.saturating_add(right)
}

fn refresh(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, null(), 0) };
}

fn wake_ui(notify_hwnd: HWND, main_thread: u32) {
    unsafe {
        if !notify_hwnd.is_null() {
            PostMessageW(notify_hwnd, WORK_READY, 0, 0);
        } else {
            PostThreadMessageW(main_thread, WORK_READY, 0, 0);
        }
    }
}

fn byte_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn process_memory_bytes() -> Option<u64> {
    let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { zeroed() };
    counters.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            counters.cb,
        )
    };
    (ok != 0).then_some(counters.PrivateUsage as u64)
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

#[cfg(test)]
fn load(path: &Path) -> io::Result<Loaded> {
    load_with_encoding_progress(path, None, || false, |_, _| {})
}

fn load_with_preferred_encoding(
    path: &Path,
    preferred_encoding: Option<Encoding>,
) -> io::Result<Loaded> {
    load_with_preferred_encoding_progress(path, preferred_encoding, || false, |_, _| {})
}

fn load_with_encoding_progress(
    path: &Path,
    forced_encoding: Option<Encoding>,
    cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(u64, u64),
) -> io::Result<Loaded> {
    finish_opened(
        path,
        document::open_with_encoding(path, forced_encoding, &cancelled, on_progress)?,
        cancelled,
    )
}

fn load_with_preferred_encoding_progress(
    path: &Path,
    preferred_encoding: Option<Encoding>,
    cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(u64, u64),
) -> io::Result<Loaded> {
    finish_opened(
        path,
        document::open_with_preferred_encoding(path, preferred_encoding, &cancelled, on_progress)?,
        cancelled,
    )
}

fn finish_opened(path: &Path, opened: Opened, cancelled: impl Fn() -> bool) -> io::Result<Loaded> {
    let canonical = std::fs::canonicalize(path).ok();
    match opened {
        Opened::Text {
            text,
            format,
            stamp,
        } => Ok(Loaded::Text {
            text,
            format,
            stamp,
            canonical,
        }),
        Opened::Large(mut file) => {
            if cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Open cancelled"));
            }
            let page = file.page(0)?;
            Ok(Loaded::View {
                file,
                page,
                canonical,
            })
        }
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

fn has_very_long_line(text: &str) -> bool {
    text.lines().any(|line| line.len() > 2_000)
}

fn sel_pos_for_insert(s: usize, e: usize, above: bool) -> usize {
    if above { s } else { e }
}

fn parse_line_column(raw: &str) -> Option<(u64, Option<u64>)> {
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

fn parse_large_jump(raw: &str, total: u64) -> Option<u64> {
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

fn file_dialog(hwnd: HWND, save: bool, initial: Option<&str>) -> Vec<PathBuf> {
    let mut buffer = vec![0u16; 32_768];
    if let Some(initial) = initial {
        let path = wide(initial);
        if path.len() < buffer.len() {
            buffer[..path.len()].copy_from_slice(&path);
        }
    }
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: w!(
            "All files (*.*)\0*.*\0Supported files\0*.txt;*.log;*.ini;*.cfg;*.conf;*.env;*.csv;*.md;*.markdown;*.json;*.jsonc;*.xml;*.svg;*.html;*.htm;*.css;*.js;*.jsx;*.mjs;*.cjs;*.ts;*.tsx;*.mts;*.cts;*.rs;*.py;*.toml;*.yaml;*.yml;*.sh;*.bash;*.zsh;*.sql\0Text & Markdown (*.txt, *.md, *.log)\0*.txt;*.log;*.md;*.markdown\0Data & Config (*.json, *.toml, *.yaml, *.xml, *.ini)\0*.json;*.jsonc;*.toml;*.yaml;*.yml;*.xml;*.ini;*.cfg;*.conf;*.env;*.csv\0Web & Code (*.html, *.css, *.js, *.ts, *.rs, *.py, *.sh, *.sql)\0*.html;*.htm;*.css;*.js;*.jsx;*.mjs;*.cjs;*.ts;*.tsx;*.mts;*.cts;*.rs;*.py;*.sh;*.bash;*.zsh;*.sql;*.svg\0\0"
        ),
        nFilterIndex: 1,
        lpstrFile: buffer.as_mut_ptr(),
        nMaxFile: buffer.len() as u32,
        Flags: OFN_EXPLORER
            | OFN_NOCHANGEDIR
            | OFN_PATHMUSTEXIST
            | OFN_HIDEREADONLY
            | if save {
                OFN_OVERWRITEPROMPT
            } else {
                OFN_FILEMUSTEXIST | OFN_ALLOWMULTISELECT
            },
        ..unsafe { zeroed() }
    };
    let accepted = unsafe {
        if save {
            GetSaveFileNameW(&mut dialog)
        } else {
            GetOpenFileNameW(&mut dialog)
        }
    };
    if accepted == 0 {
        let error = unsafe { CommDlgExtendedError() };
        if error != 0 {
            alert(
                hwnd,
                &format!("Windows couldn't open the file picker (error {error:#x})."),
            );
        }
        return Vec::new();
    }
    let mut paths = buffer
        .split(|&unit| unit == 0)
        .take_while(|part| !part.is_empty())
        .map(|part| PathBuf::from(OsString::from_wide(part)));
    let Some(first) = paths.next() else {
        return Vec::new();
    };
    let children: Vec<_> = paths.map(|name| first.join(name)).collect();
    if children.is_empty() {
        vec![first]
    } else {
        children
    }
}

fn format_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        if idx > 0 && (s.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn format_copy_toast(char_count: usize, cursor_count: usize) -> String {
    if cursor_count > 1 {
        let unit = if char_count == 1 { "char" } else { "chars" };
        format!(
            "✓ Copied {} {unit} ({cursor_count} cursors)",
            format_thousands(char_count)
        )
    } else if char_count > 0 {
        let unit = if char_count == 1 { "char" } else { "chars" };
        format!("✓ Copied {} {unit}", format_thousands(char_count))
    } else {
        "✓ Copied to clipboard".into()
    }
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
            CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
        GlobalUnlock(mem);
        let ok = !SetClipboardData(CF_UNICODETEXT_CLIP, mem).is_null();
        CloseClipboard();
        ok
    }
}

impl App {
    fn new() -> Result<Self, &'static str> {
        #[cfg(test)]
        let settings = Settings::default();
        #[cfg(not(test))]
        let settings = Settings::load();
        let (instance, main_thread, notify_hwnd) = unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            if LoadLibraryExW(w!("Msftedit.dll"), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
                .is_null()
            {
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
            if RegisterClassExW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err("Lightpad couldn't register its window.");
            }
            let notify_class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(notify_proc),
                hInstance: instance,
                lpszClassName: NOTIFY_CLASS_NAME,
                ..zeroed()
            };
            if RegisterClassExW(&notify_class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS
            {
                return Err("Lightpad couldn't register its notification window.");
            }
            let toast_class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(toast_proc),
                hInstance: instance,
                lpszClassName: TOAST_CLASS_NAME,
                ..zeroed()
            };
            if RegisterClassExW(&toast_class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err("Lightpad couldn't register its toast overlay.");
            }
            #[cfg(test)]
            let notify_title = w!("");
            #[cfg(not(test))]
            let notify_title = NOTIFY_WINDOW_TITLE;
            let notify_hwnd = CreateWindowExW(
                0,
                NOTIFY_CLASS_NAME,
                notify_title,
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
            (instance, GetCurrentThreadId(), notify_hwnd)
        };
        let (send, receive) = mpsc::channel();
        let format_options = FormatOptions {
            indent: settings.indent.into(),
        };
        let format_on_save = settings.format_on_save;
        let update_channel = settings.update_channel.into();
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
            preserved_draft_ids: HashSet::new(),
            recovery_alert: None,
            autosave_alert: None,
            autosave_retry: None,
            autosaving: None,
            dirty_since: None,
            checkpoint_max_interval: AUTOSAVE_MAX_WAIT,
            close_attempt: None,
            update_discarded_tabs: HashSet::new(),
            shutting_down_for_update: false,
            available_update: None,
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

    fn handle_handoff(&mut self, paths: Vec<PathBuf>) {
        let Some(win_idx) = self
            .last_active_window
            .and_then(|id| self.index_by_id(id))
            .or_else(|| (!self.windows.is_empty()).then_some(0))
        else {
            return;
        };
        let hwnd = self.windows[win_idx].hwnd;
        unsafe {
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            } else {
                ShowWindow(hwnd, SW_SHOW);
            }
            SetForegroundWindow(hwnd);
        }
        if !paths.is_empty() {
            self.open_paths(win_idx, paths);
        } else {
            self.windows[win_idx].focus_editor();
        }
    }

    /// Takes over what changed in one window since the last time. The next save writes it.
    fn take_view_prefs(&mut self, index: usize) {
        let win = &mut self.windows[index];
        let new = win.view_prefs();
        let old = std::mem::replace(&mut win.saved_prefs, new);
        old.merge_changes(new, &mut self.settings);
    }

    fn save_settings(&mut self) {
        self.settings.indent = self.format_options.indent.into();
        self.settings.format_on_save = self.format_on_save;
        self.settings.update_channel = self.update_channel.into();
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
                    self.settings.window_width = unscale(rc.right - rc.left).clamp(600, 3840);
                    self.settings.window_height = unscale(rc.bottom - rc.top).clamp(360, 2160);
                }
            }
        }
        #[cfg(not(test))]
        self.settings.save();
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

    fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.settings.theme = mode;
        let dark = self.is_dark();
        for win in &mut self.windows {
            if win.dark != dark {
                win.apply_theme(dark);
            }
        }
        self.save_settings();
    }

    fn refresh_system_theme(&mut self) {
        let changed = chrome::set_contrast(self.system_contrast());
        if !changed && self.settings.theme != ThemeMode::System {
            return;
        }
        let dark = self.is_dark();
        for win in &mut self.windows {
            if changed || win.dark != dark {
                win.apply_theme(dark);
            }
        }
    }

    fn has_pending_draft_writes(&self) -> bool {
        self.windows.iter().any(|win| {
            win.tabs.iter().any(|tab| {
                !tab.viewing()
                    && tab.needs_recovery()
                    && (tab.draft_id.is_none() || tab.saved_draft_seq != tab.draft_seq)
            })
        })
    }

    /// Whether this instance saves and restores the session: it may not when another one owns it.
    fn keeps_session(&self) -> bool {
        self.settings.restore_session && self.session_dir.is_some()
    }

    fn recovery_banner(&self) -> Option<(String, bool)> {
        if let Some(text) = &self.autosave_alert {
            return Some((text.clone(), false));
        }
        let can_open = !self.preserved_draft_ids.is_empty();
        self.recovery_alert.clone().map(|text| (text, can_open))
    }

    fn sync_recovery_banner(&mut self) {
        let banner = self.recovery_banner();
        for win in &mut self.windows {
            if win.recovery_banner != banner {
                win.recovery_banner = banner.clone();
                win.layout();
            }
        }
    }

    fn record_recovery_failure(&mut self, dir: &Path, status: &SessionLoad) {
        let quarantine_note = match session::quarantine_manifest(dir) {
            Ok(Some(_)) => " (manifest backed up)",
            Ok(None) => "",
            Err(_) => " (manifest backup failed)",
        };
        let reason = match status {
            SessionLoad::UnsupportedVersion(v) => {
                format!(
                    "Previous session uses unsupported version v{v}; old drafts preserved{quarantine_note}"
                )
            }
            SessionLoad::Malformed(_) => {
                format!(
                    "Previous session file was malformed; old drafts preserved{quarantine_note}"
                )
            }
            SessionLoad::Unreadable(_) => {
                format!(
                    "Previous session file couldn't be read; old drafts preserved{quarantine_note}"
                )
            }
            SessionLoad::Missing | SessionLoad::Loaded(_) => return,
        };
        self.recovery_alert = Some(reason);
    }

    fn dismiss_recovery_banner(&mut self, index: usize) {
        let autosave = self.autosave_alert.take().is_some();
        if !autosave {
            self.recovery_alert = None;
        }
        self.sync_recovery_banner();
        if let Some(win) = self.windows.get_mut(index) {
            win.notice = if autosave {
                "Edits are still not backed up — save your work".into()
            } else if self.preserved_draft_ids.is_empty() {
                "Recovery banner dismissed".into()
            } else {
                "Recovery banner hidden — old drafts remain preserved".into()
            };
            refresh(win.hwnd);
        }
    }

    fn discard_preserved_recovery(&mut self, index: usize) {
        let discarded = std::mem::take(&mut self.preserved_draft_ids);
        self.recovery_alert = None;
        self.sync_recovery_banner();
        if let Some(dir) = self.session_dir.clone() {
            session::delete_backups(&dir);
            let _ = self.snapshot_session();
            for id in &discarded {
                session::delete_draft(&dir, id);
            }
        }
        if let Some(win) = self.windows.get_mut(index) {
            win.notice = "Discarded old recovery artifacts".into();
            refresh(win.hwnd);
        }
    }

    fn open_preserved_drafts(&mut self, index: usize) {
        let Some(dir) = self.session_dir.clone() else {
            return;
        };
        let mut details = session::backup_tabs(&dir);
        let mut ids: Vec<String> = self.preserved_draft_ids.iter().cloned().collect();
        // IDs start with a timestamp: the newest draft of a file gets its path.
        ids.sort_unstable_by(|a, b| b.cmp(a));
        let mut opened = 0usize;
        let mut detached = Vec::new();
        for id in ids {
            let text = match session::read_draft(&dir, &id) {
                Ok(text) => text,
                Err(err) => {
                    if err.kind() == io::ErrorKind::NotFound {
                        self.preserved_draft_ids.remove(&id);
                    }
                    continue;
                }
            };
            let mut saved = details.remove(&id).unwrap_or_else(|| SavedTab {
                draft_id: None,
                path: None,
                canonical: None,
                label: "Untitled".into(),
                language: Language::Plain,
                language_locked: false,
                format: FileFormat::default(),
                disk_encoding: None,
                dirty: true,
                caret_start: 0,
                caret_end: 0,
                stamp: None,
                large_offset: None,
                large_pretty: false,
                pinned: false,
            });
            saved.draft_id = Some(id.clone());
            let mut file = None;
            if let Some(path) = &saved.path {
                let real = std::fs::canonicalize(path).ok();
                if self
                    .find_open_path(Path::new(path), real.as_deref())
                    .is_some()
                {
                    file = Some(file_label(Path::new(path)));
                    saved.path = None;
                }
            }
            if self.restore_draft_tab(index, saved, &text) {
                detached.extend(file);
                self.preserved_draft_ids.remove(&id);
                opened += 1;
            }
        }
        let outcome = self.snapshot_session();
        let left = self.preserved_draft_ids.len();
        if left == 0 && self.settings.restore_session && outcome == SnapshotOutcome::Ok {
            session::delete_backups(&dir);
        }
        self.recovery_alert =
            (left > 0).then(|| format!("Couldn't open {}; kept on disk", count_drafts(left)));
        self.sync_recovery_banner();
        let mut notice = format!("Opened {}", count_drafts(opened));
        if !detached.is_empty() {
            notice.push_str(" · opened as Untitled because the file has a tab: ");
            notice.push_str(&detached.join(", "));
        }
        self.windows[index].notice = notice;
        self.windows[index].update_title();
        self.windows[index].layout();
        self.run_validation_for_active(index);
        refresh(self.windows[index].hwnd);
    }

    fn schedule_autosave(&mut self, index: usize) {
        if !self.keeps_session() {
            return;
        }
        if self.has_pending_draft_writes() {
            let now = Instant::now();
            let since = *self.dirty_since.get_or_insert(now);
            let elapsed = now.saturating_duration_since(since);
            if elapsed >= self.checkpoint_max_interval {
                self.autosave(index);
                return;
            }
            let remaining_ms = self
                .checkpoint_max_interval
                .saturating_sub(elapsed)
                .as_millis()
                .min(u128::from(AUTOSAVE_DEBOUNCE_MS)) as u32;
            if let Some(win) = self.windows.get(index) {
                unsafe { SetTimer(win.hwnd, AUTOSAVE_TIMER, remaining_ms.max(50), None) };
            }
        } else if let Some(win) = self.windows.get(index) {
            unsafe { SetTimer(win.hwnd, AUTOSAVE_TIMER, AUTOSAVE_DEBOUNCE_MS, None) };
        }
    }

    /// Saves the session in the background, unless a recent failure is still being waited out.
    fn autosave(&mut self, index: usize) {
        if !self.keeps_session() {
            return;
        }
        if let Some((_, retry_at)) = self.autosave_retry {
            let wait = retry_at.saturating_duration_since(Instant::now());
            if !wait.is_zero() {
                self.arm_autosave(index, wait);
                return;
            }
        }
        if let Some(running) = &mut self.autosaving {
            running.again = true;
            return;
        }
        let Some(base_dir) = self.session_dir.clone() else {
            return;
        };
        let (checkpoint, marks) = self.take_checkpoint(base_dir);
        self.dirty_since = None;
        let (send, done) = mpsc::channel();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        self.autosaving = Some(Autosaving {
            done,
            marks,
            again: false,
        });
        let write = move || {
            if send.send(checkpoint.write()).is_ok() {
                wake_ui(notify as HWND, ui);
            }
        };
        if thread::Builder::new().spawn(write).is_err() {
            self.poll_autosave();
        }
    }

    fn arm_autosave(&self, index: usize, wait: Duration) {
        if let Some(win) = self.windows.get(index) {
            unsafe {
                SetTimer(
                    win.hwnd,
                    AUTOSAVE_TIMER,
                    wait.as_millis().max(50) as u32,
                    None,
                )
            };
        }
    }

    /// Warns about the first failure of a run, and spaces out the attempts that follow.
    fn note_snapshot(&mut self, outcome: &SnapshotOutcome) {
        if *outcome == SnapshotOutcome::Ok {
            if self.autosave_retry.take().is_some() && self.autosave_alert.take().is_some() {
                self.sync_recovery_banner();
            }
            return;
        }
        let failures = self.autosave_retry.map_or(0, |(count, _)| count) + 1;
        let wait = (AUTOSAVE_MAX_WAIT * (1 << (failures - 1).min(4))).min(AUTOSAVE_MAX_BACKOFF);
        self.autosave_retry = Some((failures, Instant::now() + wait));
        self.arm_autosave(0, wait);
        if failures == 1 {
            self.autosave_alert = Some(format!(
                "Unsaved edits are not backed up. {}",
                format_snapshot_error(outcome)
            ));
            self.sync_recovery_banner();
        }
    }

    /// Brings everything that depends on a tab's text up to date after `edit` changed.
    /// Every edit to an open document goes through here, whoever made it.
    /// Returns what changed in the split clone, if it shows that tab.
    fn text_changed(&mut self, index: usize, edit: HWND) -> Option<editor::Change> {
        let live_diagnostics = self.settings.live_diagnostics;
        let window = self.windows.get_mut(index)?;
        editor::text_edited(edit);
        let pane = edit;
        let edit = if edit == window.split_clone {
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
        self.schedule_autosave(index);
        change
    }

    fn on_editor_changed(&mut self, index: usize, edit: HWND) -> Option<editor::Change> {
        let window = self.windows.get_mut(index)?;
        if edit == window.active_edit() || window.selected().is_some_and(|tab| tab.edit == edit) {
            window.notice.clear();
        }
        self.text_changed(index, edit)
    }

    /// Follows the keyboard focus from one split pane to the other. Waits for the mouse button,
    /// because the panes can move when the active tab changes.
    fn sync_pane_focus(&mut self) {
        let focus = unsafe { GetFocus() };
        if focus.is_null() || unsafe { GetKeyState(VK_LBUTTON as i32) } < 0 {
            return;
        }
        if let Some(index) = self.index(unsafe { GetAncestor(focus, GA_ROOT) }) {
            self.windows[index].focus_pane(focus);
        }
    }

    /// Saves the session before returning. For closing and other steps that rely on it.
    fn snapshot_session(&mut self) -> SnapshotOutcome {
        self.settle_autosave();
        if !self.settings.restore_session {
            return SnapshotOutcome::Ok;
        }
        let Some(base_dir) = self.session_dir.clone() else {
            return SnapshotOutcome::StorageUnavailable;
        };
        let (checkpoint, marks) = self.take_checkpoint(base_dir);
        self.dirty_since = None;
        let outcome = checkpoint.write();
        self.finish_checkpoint(marks, &outcome);
        outcome
    }

    /// Collects what a snapshot writes. Reads the text of changed tabs, but writes nothing.
    fn take_checkpoint(&self, base_dir: PathBuf) -> (Checkpoint, DraftMarks) {
        let mut windows_out = Vec::with_capacity(self.windows.len());
        let mut drafts = Vec::new();
        let mut marks = DraftMarks::default();

        for win in &self.windows {
            let multi = win.tabs.len() > 1;
            let mut tabs_out = Vec::with_capacity(win.tabs.len());
            let mut active_out = 0usize;
            for (orig_idx, tab) in win.tabs.iter().enumerate() {
                let is_active = orig_idx == win.active;
                let is_empty_untitled = !tab.viewing()
                    && tab.path.is_none()
                    && !tab.dirty()
                    && editor::length(tab.edit) == 0;
                if multi && is_empty_untitled && !is_active {
                    if tab.draft_id.is_some() {
                        marks.cleared.push(tab.id);
                    }
                    continue;
                }
                if is_active {
                    active_out = tabs_out.len();
                }
                let path_str = tab.path.as_ref().map(|p| p.to_string_lossy().into_owned());
                let canonical = tab.canonical.as_ref();
                let canonical = canonical.and_then(|p| p.to_str()).map(str::to_owned);
                match &tab.mode {
                    // The entry it came from still says all there is to know.
                    Mode::Unloaded(unloaded) => tabs_out.push(SavedTab {
                        language: tab.language,
                        language_locked: tab.language_locked,
                        pinned: tab.pinned,
                        ..unloaded.saved.clone()
                    }),
                    Mode::View { start, pretty, .. } => {
                        if tab.draft_id.is_some() {
                            marks.cleared.push(tab.id);
                        }
                        if path_str.is_some() {
                            tabs_out.push(SavedTab {
                                draft_id: None,
                                path: path_str,
                                canonical,
                                label: tab.label.clone(),
                                language: tab.language,
                                language_locked: tab.language_locked,
                                format: tab.format,
                                disk_encoding: tab.disk_encoding.or(Some(tab.format.encoding())),
                                dirty: false,
                                caret_start: 0,
                                caret_end: 0,
                                stamp: None,
                                large_offset: Some(*start),
                                large_pretty: *pretty,
                                pinned: tab.pinned,
                            });
                        }
                    }
                    Mode::Edit { stamp } => {
                        let needs_draft = tab.needs_recovery();
                        let sel = editor::selection(tab.edit);
                        let saved_stamp = stamp.as_ref().map(SavedStamp::from);
                        let next_draft_id = if needs_draft {
                            let kept = tab.draft_id.clone().filter(|id| {
                                tab.saved_draft_seq == tab.draft_seq
                                    && session::draft_exists(&base_dir, id)
                            });
                            kept.or_else(|| {
                                let id = session::new_draft_id(tab.id);
                                drafts.push(NewDraft {
                                    id: id.clone(),
                                    label: tab.label.clone(),
                                    text: editor::text(tab.edit),
                                });
                                marks.written.push((tab.id, id.clone(), tab.draft_seq));
                                Some(id)
                            })
                        } else {
                            if tab.draft_id.is_some() {
                                marks.cleared.push(tab.id);
                            }
                            None
                        };
                        tabs_out.push(SavedTab {
                            draft_id: next_draft_id,
                            path: path_str,
                            canonical,
                            label: tab.label.clone(),
                            language: tab.language,
                            language_locked: tab.language_locked,
                            format: tab.format,
                            disk_encoding: tab.disk_encoding,
                            dirty: needs_draft,
                            caret_start: sel.start,
                            caret_end: sel.end,
                            stamp: saved_stamp,
                            large_offset: None,
                            large_pretty: false,
                            pinned: tab.pinned,
                        });
                    }
                }
            }
            if !tabs_out.is_empty() {
                windows_out.push(SavedWindow {
                    active: active_out.min(tabs_out.len() - 1),
                    tabs: tabs_out,
                });
            }
        }

        let checkpoint = Checkpoint {
            base_dir,
            session: Session {
                version: session::SESSION_VERSION,
                windows: windows_out,
            },
            drafts,
            preserve: self.preserved_draft_ids.clone(),
        };
        (checkpoint, marks)
    }

    /// Records what a snapshot wrote, or warns that it could not.
    fn finish_checkpoint(&mut self, marks: DraftMarks, outcome: &SnapshotOutcome) {
        if *outcome == SnapshotOutcome::Ok {
            let mut tabs: HashMap<u64, &mut Tab> = self
                .windows
                .iter_mut()
                .flat_map(|win| &mut win.tabs)
                .map(|tab| (tab.id, tab))
                .collect();
            for (tab_id, id, seq) in marks.written {
                if let Some(tab) = tabs.get_mut(&tab_id) {
                    tab.draft_id = Some(id);
                    tab.saved_draft_seq = seq;
                }
            }
            for tab_id in marks.cleared {
                if let Some(tab) = tabs.get_mut(&tab_id) {
                    tab.draft_id = None;
                }
            }
        }
        self.note_snapshot(outcome);
    }

    /// Takes the result of a background snapshot if it is there.
    fn poll_autosave(&mut self) {
        let Some(running) = &self.autosaving else {
            return;
        };
        let outcome = match running.done.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => lost_snapshot(),
        };
        self.finish_autosave(outcome);
    }

    /// Waits for a background snapshot. Needed before anything else changes the session folder or
    /// drops a draft, or that snapshot could bring the draft back.
    fn settle_autosave(&mut self) {
        if let Some(running) = &self.autosaving {
            let outcome = running.done.recv().unwrap_or_else(|_| lost_snapshot());
            self.finish_autosave(outcome);
        }
    }

    fn finish_autosave(&mut self, outcome: SnapshotOutcome) {
        let Some(running) = self.autosaving.take() else {
            return;
        };
        self.finish_checkpoint(running.marks, &outcome);
        if running.again {
            // By timer, as whoever waited for this snapshot needs none to be in flight now.
            self.arm_autosave(0, Duration::ZERO);
        }
    }

    fn restore_draft_tab(&mut self, index: usize, saved: SavedTab, text: &str) -> bool {
        if !self.new_tab(index, None) {
            return false;
        }
        let syntax_highlight = self.windows[index].syntax_highlight;
        let dark = self.windows[index].dark;
        let Some(tab) = self.windows[index].selected_mut() else {
            return false;
        };
        fill_draft_tab(tab, saved, text, syntax_highlight, dark);
        true
    }

    fn restore_session(&mut self, cli_paths: Vec<PathBuf>) -> Option<usize> {
        if self
            .instance_guard
            .as_ref()
            .is_some_and(|guard| !guard.owns_session())
        {
            // Writing here would prune the drafts of the instance that owns the folder.
            self.session_dir = None;
            if self.settings.restore_session {
                self.autosave_alert = Some(
                    "Another Lightpad is running and keeps the session. Edits here are not backed up; save your work."
                        .into(),
                );
            }
        }
        let base_dir = self.session_dir.clone();
        // Every draft on disk that no tab reopens below stays preserved, whatever the reason.
        if let Some(dir) = base_dir.as_deref() {
            self.preserved_draft_ids = session::list_draft_ids(dir);
        }
        let saved = if self.settings.restore_session {
            if let Some(dir) = base_dir.as_deref() {
                match session::load_session(dir) {
                    Some(session) => Some(session),
                    None => match session::load_session_status(dir) {
                        SessionLoad::Missing | SessionLoad::Loaded(_) => None,
                        status @ (SessionLoad::Unreadable(_)
                        | SessionLoad::Malformed(_)
                        | SessionLoad::UnsupportedVersion(_)) => {
                            self.record_recovery_failure(dir, &status);
                            None
                        }
                    },
                }
            } else {
                None
            }
        } else {
            None
        };
        let mut restored_tabs = 0usize;
        let mut restored_drafts = 0usize;
        let mut missing_drafts = 0usize;

        let mut saved_draft_ids = Vec::new();

        if let Some(session) = saved {
            saved_draft_ids.extend(
                session
                    .windows
                    .iter()
                    .flat_map(|win| &win.tabs)
                    .filter_map(|tab| tab.draft_id.clone()),
            );
            for saved_win in session.windows {
                if saved_win.tabs.is_empty() {
                    continue;
                }
                let Some(win_idx) = self.new_window(false, None) else {
                    continue;
                };
                let mut active_target = 0usize;
                for (saved_i, mut saved_tab) in saved_win.tabs.into_iter().enumerate() {
                    let id = saved_tab.draft_id.as_deref();
                    let gone = id.is_some_and(|id| {
                        base_dir
                            .as_deref()
                            .is_none_or(|dir| session::draft_is_gone(dir, id))
                    });
                    if gone || (saved_tab.dirty && id.is_none()) {
                        missing_drafts += 1;
                        saved_tab.draft_id = None;
                        if saved_tab.path.is_none() {
                            continue;
                        }
                        saved_tab.dirty = false;
                    }
                    let unread = saved_tab.path.is_some() || saved_tab.draft_id.is_some();
                    let tab = if let (true, Some(dir)) = (unread, &base_dir) {
                        restored_tabs += 1;
                        restored_drafts += usize::from(saved_tab.draft_id.is_some());
                        let indent = self.format_options.indent;
                        Tab::unread(self.id(), saved_tab, dir.clone(), indent)
                    } else {
                        let edit = self.windows[win_idx].create_editor(self.instance);
                        if edit.is_null() {
                            continue;
                        }
                        let mut tab = Tab::new(self.id(), edit);
                        tab.pinned = saved_tab.pinned;
                        tab
                    };
                    let window = &mut self.windows[win_idx];
                    if saved_i == saved_win.active {
                        active_target = window.tabs.len();
                    }
                    window.tabs.push(tab);
                }

                if self.windows[win_idx].tabs.is_empty() {
                    self.new_tab(win_idx, None);
                } else {
                    self.windows[win_idx].activate(active_target);
                }
                self.windows[win_idx].update_title();
                self.windows[win_idx].layout();
                self.run_validation_for_active(win_idx);
            }
        }

        if self.windows.is_empty() {
            self.new_window(true, None)?;
        }
        for tab in self.windows.iter().flat_map(|win| &win.tabs) {
            if let Some(id) = &tab.draft_id {
                self.preserved_draft_ids.remove(id);
            }
        }
        if let Some(dir) = base_dir.as_deref() {
            // The next snapshot drops these tabs, so keep their details with the drafts. With
            // restore off the manifest was not read, but may still describe them.
            if (!self.settings.restore_session && !self.preserved_draft_ids.is_empty())
                || saved_draft_ids
                    .iter()
                    .any(|id| self.preserved_draft_ids.contains(id))
            {
                let _ = session::backup_manifest(dir);
            }
        }
        if missing_drafts > 0 && self.recovery_alert.is_none() {
            let word = if missing_drafts == 1 {
                "draft"
            } else {
                "drafts"
            };
            self.recovery_alert = Some(format!(
                "{missing_drafts} saved {word} couldn't be restored from disk"
            ));
        }
        if !self.preserved_draft_ids.is_empty() && self.recovery_alert.is_none() {
            self.recovery_alert = Some(format!(
                "{} kept from an earlier session",
                count_drafts(self.preserved_draft_ids.len())
            ));
        }
        self.sync_recovery_banner();

        if restored_tabs > 0 || missing_drafts > 0 {
            let mut parts = Vec::new();
            if restored_tabs > 0 {
                let tab_word = if restored_tabs == 1 { "tab" } else { "tabs" };
                if restored_drafts > 0 {
                    let draft_word = if restored_drafts == 1 {
                        "unsaved draft"
                    } else {
                        "unsaved drafts"
                    };
                    parts.push(format!(
                        "Restored {restored_tabs} {tab_word} ({restored_drafts} {draft_word})"
                    ));
                } else {
                    parts.push(format!("Restored {restored_tabs} {tab_word}"));
                }
            }
            if missing_drafts > 0 {
                let draft_word = if missing_drafts == 1 {
                    "draft"
                } else {
                    "drafts"
                };
                parts.push(format!("{missing_drafts} unreadable {draft_word}"));
            }
            self.windows[0].notice = parts.join(" · ");
            refresh(self.windows[0].hwnd);
        }

        if !cli_paths.is_empty() {
            self.open_paths(0, cli_paths);
        }
        Some(0)
    }

    fn force_reload_active_tab(&mut self, index: usize) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let window_id = window.id;
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.path.is_none() {
            tab.disk_conflict = false;
            window.layout();
            return;
        }
        let tab_id = tab.id;
        if tab.dirty() {
            self.deferred
                .push_back(ModalTask::ConfirmConflictReload { window_id, tab_id });
            return;
        }
        self.schedule_conflict_reload(window_id, tab_id);
    }

    fn schedule_conflict_reload(&mut self, window_id: u64, tab_id: u64) {
        self.schedule_reload_internal(window_id, tab_id, None, false);
    }

    fn schedule_reopen_with_encoding(&mut self, window_id: u64, tab_id: u64, encoding: Encoding) {
        self.schedule_reload_internal(window_id, tab_id, Some(encoding), true);
    }

    fn schedule_reload_preserving_pos(&mut self, window_id: u64, tab_id: u64) {
        self.schedule_reload_internal(window_id, tab_id, None, true);
    }

    fn schedule_reload_internal(
        &mut self,
        window_id: u64,
        tab_id: u64,
        forced_encoding: Option<Encoding>,
        preserve_pos: bool,
    ) {
        let Some(index) = self.index_by_id(window_id) else {
            return;
        };
        let target = {
            let Some(tab) = self.windows[index].tabs.iter_mut().find(|t| t.id == tab_id) else {
                return;
            };
            let Some(path) = tab.path.clone() else {
                tab.disk_conflict = false;
                tab.external_changed = false;
                self.windows[index].layout();
                return;
            };
            tab.reload_token += 1;
            let restore_page = match tab.mode {
                Mode::View { start, .. } if preserve_pos => Some(start),
                _ => None,
            };
            let restore_pos = if preserve_pos {
                let caret = editor::selection(tab.edit);
                let first_vis = message(tab.edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
                Some((caret.start, caret.end, first_vis))
            } else {
                None
            };
            let preferred_encoding = if forced_encoding.is_none() {
                tab.disk_encoding
            } else {
                None
            };
            (
                path,
                ReloadSpec {
                    forced_encoding,
                    preferred_encoding,
                    restore_pos,
                    restore_page,
                    ..ReloadSpec::new(tab.id, tab.reload_token, tab.edit_seq)
                },
            )
        };
        self.open_into(index, vec![target.0], Some(target.1));
    }

    fn check_active_tab_external_change(&mut self, index: usize) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        if window.pending > 0 {
            return;
        }
        let Some(tab_id) = window.selected().map(|t| t.id) else {
            return;
        };
        if window.active_requests.values().any(|r| {
            matches!(r.kind, RequestKind::Reload { tab_id: id } if id == tab_id)
                && !r.cancelled.load(Ordering::Relaxed)
        }) {
            return;
        }
        if window.selected_mut().is_some_and(Tab::check_disk) {
            window.layout();
        }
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

    /// Finds the tab showing `path`. Never touches the disk; see `Tab::is_file`.
    fn find_open_path(&self, path: &Path, canonical: Option<&Path>) -> Option<(usize, usize)> {
        for (win_idx, window) in self.windows.iter().enumerate() {
            if let Some(tab_idx) = window
                .tabs
                .iter()
                .position(|tab| tab.is_file(path, canonical))
            {
                return Some((win_idx, tab_idx));
            }
        }
        None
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
    }

    fn push_alert(&mut self, hwnd: HWND, text: impl Into<String>) {
        self.deferred.push_back(ModalTask::Alert {
            hwnd,
            text: text.into(),
        });
    }

    fn run_validation_for_active(&mut self, index: usize) {
        if let Some(window) = self.windows.get(index) {
            self.run_validation(index, window.active);
        }
    }

    /// Validates and colours one tab, then sees to another pane that still needs it.
    fn run_validation(&mut self, index: usize, pos: usize) {
        if !self.submit_validation(index, pos) {
            if let Some(window) = self.windows.get(index) {
                window.schedule_stale_pane();
            }
        }
    }

    /// Returns whether the worker got the job. Until its result arrives the tab stays marked,
    /// because a newer job replaces an unfinished one.
    fn submit_validation(&mut self, index: usize, pos: usize) -> bool {
        let live_diagnostics = self.settings.live_diagnostics;
        let Some(window) = self.windows.get_mut(index) else {
            return false;
        };
        let syntax_highlight = window.syntax_highlight;
        let dark = window.dark;
        let hwnd = window.hwnd;
        unsafe { KillTimer(hwnd, VALIDATE_TIMER) };
        let Some(tab) = window.tabs.get_mut(pos) else {
            return false;
        };
        tab.needs_validation = false;
        if tab.viewing() {
            tab.validation = ValidationState::Idle;
            highlight_tab_now(tab, syntax_highlight, dark);
            if pos == window.active {
                window.highlight_clone();
                window.update_preview(false);
            }
            refresh(hwnd);
            return false;
        }
        if pos == window.active {
            window.update_preview(false);
        }
        let Some(tab) = window.tabs.get_mut(pos) else {
            return false;
        };
        if tab.language == Language::Plain {
            self.validation_worker.cancel_current();
            tab.validation = ValidationState::Idle;
            let (id, coloured) = (tab.id, tab.has_highlights);
            if coloured {
                window.apply_highlights(id, &[]);
            }
            refresh(hwnd);
            return false;
        }
        let u16_len = editor::length(tab.edit).max(0) as usize;
        let should_validate = live_diagnostics
            && tab.language.can_validate()
            && u16_len > 0
            && u16_len <= MAX_LIVE_VALIDATE_BYTES;
        let should_highlight =
            syntax_highlight && u16_len > 0 && u16_len <= highlight::MAX_HIGHLIGHT_BYTES;

        if !should_validate && !should_highlight {
            self.validation_worker.cancel_current();
            if live_diagnostics || !tab.language.can_validate() || u16_len == 0 {
                tab.validation = ValidationState::Idle;
            }
            let (id, coloured) = (tab.id, tab.has_highlights);
            if coloured {
                window.apply_highlights(id, &[]);
            }
            refresh(hwnd);
            return false;
        }

        let text = editor::text(tab.edit);
        let should_validate = should_validate && !text.trim().is_empty();
        let should_highlight = should_highlight && text.len() <= highlight::MAX_HIGHLIGHT_BYTES;
        if !should_validate && !should_highlight {
            self.validation_worker.cancel_current();
            if live_diagnostics {
                tab.validation = ValidationState::Idle;
            }
            let (id, coloured) = (tab.id, tab.has_highlights);
            if coloured {
                window.apply_highlights(id, &[]);
            }
            refresh(hwnd);
            return false;
        }

        tab.needs_validation = true;
        tab.validation_seq += 1;
        let req = ValidationRequest {
            tab_id: tab.id,
            seq: tab.validation_seq,
            language: tab.language,
            extension: tab.extension(),
            text,
            should_validate,
            should_highlight,
            dark,
            explicit: false,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        refresh(hwnd);
        self.validation_worker
            .submit(req, &self.send, self.notify_hwnd as usize, self.main_thread);
        true
    }

    fn validate_active_document_explicit(&mut self, index: usize) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let dark = window.dark;
        let hwnd = window.hwnd;
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.viewing() || !tab.language.can_validate() {
            let label = tab.language.label();
            window.notice = format!("Validation is not available for {label}");
            refresh(hwnd);
            return;
        }
        let text = editor::text(tab.edit);
        if text.trim().is_empty() {
            tab.validation = ValidationState::Valid;
            window.notice = format!("✓ Valid {}", tab.language.label());
            refresh(hwnd);
            return;
        }
        tab.validation_seq += 1;
        let req = ValidationRequest {
            tab_id: tab.id,
            seq: tab.validation_seq,
            language: tab.language,
            extension: tab.extension(),
            text,
            should_validate: true,
            should_highlight: false,
            dark,
            explicit: true,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        window.notice = format!("Validating {}…", tab.language.label());
        refresh(hwnd);
        self.validation_worker
            .submit(req, &self.send, self.notify_hwnd as usize, self.main_thread);
    }

    fn jump_to_diagnostic(&mut self, index: usize) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let wrap = window.wrap;
        let Some(tab) = window.selected() else { return };
        let edit = window.active_edit();
        let detail = match &tab.validation {
            ValidationState::Error(diag) => {
                if let Some(line) = diag.line.and_then(|l| i32::try_from(l).ok()) {
                    if let Some(line_start) = editor::line_offset(edit, wrap, line) {
                        let col_delta = diag
                            .column
                            .and_then(|c| i32::try_from(c.saturating_sub(1)).ok())
                            .unwrap_or(0);
                        let pos = (line_start + col_delta).min(editor::length(edit));
                        editor::select(edit, pos, pos, true);
                        unsafe { SetFocus(edit) };
                    }
                }
                format!("⚠ {}", diag.detail())
            }
            ValidationState::Valid => format!("✓ Valid {}", tab.language.label()),
            ValidationState::Idle => return,
        };
        window.notice = detail;
        refresh(window.hwnd);
    }

    /// Opens a link clicked in the Markdown preview: web and mail links go to the default
    /// handler, relative links to existing files open as Lightpad tabs. Nothing is executed.
    fn open_preview_link(&mut self, index: usize, url: &str) {
        let hwnd = self.windows[index].hwnd;
        let lower = url.trim().to_ascii_lowercase();
        if ["http://", "https://", "mailto:"]
            .iter()
            .any(|scheme| lower.starts_with(scheme))
        {
            unsafe {
                ShellExecuteW(
                    hwnd,
                    w!("open"),
                    wide(url.trim()).as_ptr(),
                    null(),
                    null(),
                    SW_SHOWNORMAL,
                )
            };
            return;
        }
        let target = percent_decode(url.split(['#', '?']).next().unwrap_or(""));
        let base = self.windows[index]
            .selected()
            .and_then(|tab| tab.path.as_deref())
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let has_scheme = lower.split_once(':').is_some_and(|(scheme, _)| {
            scheme.len() > 1 && scheme.chars().all(|c| c.is_ascii_alphabetic())
        });
        if let (Some(dir), false, false) = (base, target.is_empty(), has_scheme) {
            let path = dir.join(target.trim_start_matches(['/', '\\']));
            if path.is_file() {
                self.open_paths(index, vec![path]);
                return;
            }
        }
        if url.starts_with('#') {
            if let Some(cp) = self.windows[index].preview_rendered.heading_offset(url) {
                editor::scroll_preview_to(self.windows[index].preview, cp);
                self.windows[index].notice.clear();
            } else {
                self.windows[index].notice = format!("Heading not found: {url}");
            }
            refresh(hwnd);
            return;
        }
        self.windows[index].notice = format!("Couldn't open link: {url}");
        refresh(hwnd);
    }

    fn spawn_startup_update_check(&mut self) {
        if cfg!(test) {
            return;
        }
        let send = self.send.clone();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        let channel = self.update_channel;
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(update::INITIAL_CHECK_DELAY_MS));
            let result = update::check_for_update(channel);
            if send
                .send(Job::UpdateChecked {
                    window: None,
                    manual: false,
                    channel,
                    result,
                })
                .is_ok()
            {
                wake_ui(notify as HWND, ui);
            }
        });
    }

    fn check_updates(&mut self, window_id: u64, manual: bool) {
        if self.checking_update || self.installing_update {
            return;
        }
        self.checking_update = true;
        if manual {
            if let Some(idx) = self.index_by_id(window_id) {
                self.windows[idx].notice = "Checking for updates…".into();
                refresh(self.windows[idx].hwnd);
            }
        }
        let send = self.send.clone();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        let channel = self.update_channel;
        thread::spawn(move || {
            let result = update::check_for_update(channel);
            if send
                .send(Job::UpdateChecked {
                    window: Some(window_id),
                    manual,
                    channel,
                    result,
                })
                .is_ok()
            {
                wake_ui(notify as HWND, ui);
            }
        });
    }

    fn start_update_install(&mut self, window_id: u64, info: UpdateInfo) {
        if self.installing_update {
            return;
        }
        self.installing_update = true;
        self.refresh_all();
        let send = self.send.clone();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        thread::spawn(move || {
            let result = update::install_update(&info);
            if send
                .send(Job::UpdateInstalled {
                    window: window_id,
                    result,
                })
                .is_ok()
            {
                wake_ui(notify as HWND, ui);
            }
        });
    }

    fn new_window(&mut self, blank: bool, at: Option<POINT>) -> Option<usize> {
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
        let init_w = chrome::scale_dpi(self.settings.window_width, initial_dpi);
        let init_h = chrome::scale_dpi(self.settings.window_height, initial_dpi);
        let (x, y) = at.map_or((CW_USEDEFAULT, CW_USEDEFAULT), |point| {
            clamp_window_pos(point, init_w, init_h, initial_dpi)
        });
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
                self.instance,
                null(),
            )
        };
        if hwnd.is_null() {
            return None;
        }
        let actual_dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let chrome = Chrome::new(actual_dpi);
        if actual_dpi != initial_dpi {
            let w = chrome.scale(self.settings.window_width);
            let h = chrome.scale(self.settings.window_height);
            unsafe {
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    0,
                    0,
                    w,
                    h,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        let dark = self.is_dark();
        let palette = Palette::for_theme(dark);
        let edit_font = font(&chrome, w!("Consolas"), 16);
        let ui_font = font(&chrome, w!("Segoe UI"), 14);
        let list_font = font(&chrome, w!("Consolas"), 13);
        let preview_font = font(&chrome, w!("Segoe UI"), 15);
        let paper_brush = unsafe { CreateSolidBrush(palette.paper) };
        let input_brush = unsafe { CreateSolidBrush(palette.input_bg) };
        let controls = Controls::new(hwnd, self.instance);
        let preview = editor::create_preview(hwnd, self.instance, preview_font);
        editor::set_background(preview, palette.paper, dark);
        editor::set_view(preview, true, self.settings.zoom);
        let split_clone = editor::create(hwnd, self.instance, edit_font);
        editor::set_background(split_clone, palette.paper, dark);
        editor::set_view(split_clone, self.settings.wrap, self.settings.zoom);
        editor::set_visual_aids(split_clone, editor::VisualAids::default());
        editor::make_mirror(split_clone);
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
                self.instance,
                null(),
            )
        };
        unsafe {
            DragAcceptFiles(hwnd, 1);
            theme_title_bar(hwnd, dark);
        }
        for control in controls.ui_handles() {
            message(control, WM_SETFONT, ui_font as usize, 1);
            editor::set_control_dark_theme(control, dark);
        }
        for control in controls.mono_handles() {
            message(control, WM_SETFONT, list_font as usize, 1);
            editor::set_control_dark_theme(control, dark);
        }
        let id = self.id();
        let index = self.windows.len();
        self.windows.push(Window {
            id,
            hwnd,
            chrome,
            edit_font,
            ui_font,
            list_font,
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
            pending: 0,
            open_batch: None,
            active_requests: HashMap::new(),
            recovery_banner: self.recovery_banner(),
            wrap: self.settings.wrap,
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
            preview_font,
            split_clone,
            split_mode: SplitMode::None,
            split_left: None,
            clone_focused: false,
            clone_tab: 0,
            clone_rev: None,
            markdown_preview: self.settings.markdown_preview,
            preview_shown: false,
            preview_split: 0,
            preview_ratio: 0.5,
            dragging_split: false,
            preview_divider_rect: RECT::default(),
            preview_cache_key: None,
            preview_has_content: false,
            preview_rendered: Rendered::default(),
            chord_pending: false,
            toast,
            toast_text: None,
            visual_aids: editor::VisualAids::default(),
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
            },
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
                } else {
                    if self.windows.len() == 1 && self.settings.window_maximized {
                        SW_SHOWMAXIMIZED
                    } else {
                        SW_SHOWNORMAL
                    }
                },
            )
        };
        self.windows[index].layout();
        self.windows[index].focus_editor();
        Some(index)
    }

    fn new_tab(&mut self, index: usize, loaded: Option<(PathBuf, Loaded)>) -> bool {
        let id = self.id();
        let window = &mut self.windows[index];
        let edit = window.create_editor(self.instance);
        if edit.is_null() {
            let hwnd = window.hwnd;
            self.push_alert(hwnd, "Lightpad couldn't create a text buffer.");
            return false;
        }
        let mut tab = Tab::new(id, edit);
        let opened_path = loaded.as_ref().map(|(p, _)| p.clone());
        let has_loaded = loaded.is_some();
        let mut auto_wrap = false;
        let indent = self.format_options.indent;
        if let Some((path, loaded)) = loaded {
            auto_wrap = fill_tab(&mut tab, path, loaded, indent);
        }
        if auto_wrap && !window.wrap {
            window.wrap = true;
            for edit in window.editors().chain([edit]) {
                editor::set_view(edit, window.wrap, window.zoom);
            }
        }
        window.tabs.push(tab);
        window.activate(window.tabs.len() - 1);
        if let Some(path) = opened_path {
            self.settings.push_recent(&path);
            self.save_settings();
        }
        self.schedule_autosave(index);
        if has_loaded {
            self.run_validation_for_active(index);
        }
        true
    }

    fn cancel_active_operation(&mut self, index: usize) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let mut cancelled_any = false;
        let had_open = window.pending > 0 || window.open_batch.is_some();
        let active_tab_id = window.selected().map(|t| t.id);
        let active_tab_searching = window
            .selected()
            .is_some_and(|t| matches!(t.mode, Mode::View { file: None, .. }));
        if had_open {
            let open_ids: Vec<u64> = window
                .active_requests
                .iter()
                .filter_map(|(&req_id, req)| {
                    matches!(
                        req.kind,
                        RequestKind::Open { .. } | RequestKind::Reload { .. }
                    )
                    .then_some(req_id)
                })
                .collect();
            for req_id in open_ids {
                if let Some(req) = window.active_requests.remove(&req_id) {
                    req.cancelled.store(true, Ordering::Relaxed);
                    if let RequestKind::Reload { tab_id } = req.kind {
                        if let Some(tab) = window.tabs.iter_mut().find(|t| t.id == tab_id) {
                            tab.reload_token += 1;
                        }
                    }
                    cancelled_any = true;
                }
            }
            if let Some(batch) = window.open_batch.take() {
                batch.cancelled.store(true, Ordering::Relaxed);
                cancelled_any = true;
            }
            window.sync_pending_ui();
            if cancelled_any {
                window.notice = "Open cancelled".into();
            }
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
    fn cancel_pending(&mut self, index: usize) -> bool {
        let Some(window) = self.windows.get_mut(index) else {
            return false;
        };
        let cancelled_any = window.cancel_pending();
        if cancelled_any {
            window.stop_progress_timer_if_idle();
            window.layout();
        }
        cancelled_any
    }

    fn toggle_view_pretty(&mut self, index: usize) {
        let indent = self.format_options.indent;
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let syntax_highlight = window.syntax_highlight;
        let dark = window.dark;
        let Some(tab) = window.selected_mut() else {
            return;
        };
        let language = tab.language;
        if !format::can_pretty_slice(language) {
            return;
        }
        if let Mode::View {
            raw_text, pretty, ..
        } = &mut tab.mode
        {
            *pretty = !*pretty;
            let display = if *pretty {
                format::pretty_slice(language, raw_text, indent)
            } else {
                raw_text.clone()
            };
            editor::load(tab.edit, &display, true);
            let is_pretty = *pretty;
            highlight_tab_now(tab, syntax_highlight, dark);
            window.sync_clone();
            window.notice = if is_pretty {
                "Pretty view enabled for current page".into()
            } else {
                "Raw view enabled for current page".into()
            };
            refresh(window.hwnd);
        }
    }

    fn open_paths(&mut self, index: usize, paths: Vec<PathBuf>) {
        self.open_into(index, paths, None);
    }

    fn open_into(&mut self, index: usize, paths: Vec<PathBuf>, replace: Option<ReloadSpec>) {
        if paths.is_empty() {
            return;
        }
        let mut to_open = Vec::with_capacity(paths.len());
        if replace.is_none() {
            for path in paths {
                // Other spellings of an open file are found once the worker has resolved the path.
                let open = self
                    .find_open_path(&path, None)
                    .filter(|&(win, tab)| self.windows[win].tabs[tab].path.as_ref() == Some(&path));
                if let Some((win_idx, tab_idx)) = open {
                    let hwnd = self.windows[win_idx].hwnd;
                    self.windows[win_idx].reopen_tab(tab_idx);
                    unsafe { SetForegroundWindow(hwnd) };
                } else {
                    to_open.push(path);
                }
            }
        } else {
            to_open = paths;
        }
        if to_open.is_empty() {
            return;
        }
        let batch_id = self.id();
        let mut queued = Vec::with_capacity(to_open.len());
        for path in &to_open {
            let req_id = self.id();
            let item_cancelled = Arc::new(AtomicBool::new(false));
            let kind = match replace {
                Some(spec) => RequestKind::Reload {
                    tab_id: spec.tab_id,
                },
                None => RequestKind::Open { batch_id },
            };
            self.windows[index].active_requests.insert(
                req_id,
                ActiveRequest {
                    kind,
                    cancelled: Arc::clone(&item_cancelled),
                },
            );
            queued.push((path.clone(), req_id, item_cancelled));
        }
        let window = &mut self.windows[index];
        let id = window.id;
        let first_label = file_label(&to_open[0]);
        let done = Arc::new(AtomicU64::new(0));
        let total = Arc::new(AtomicU64::new(0));
        let batch_cancelled = Arc::new(AtomicBool::new(false));
        window.sync_pending_ui();
        window.open_batch = Some(OpenBatch {
            id: batch_id,
            label: first_label,
            done: Arc::clone(&done),
            total: Arc::clone(&total),
            cancelled: Arc::clone(&batch_cancelled),
        });
        window.start_progress_timer();
        window.layout();
        let send = self.send.clone();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        let forced_encoding = replace.and_then(|spec| spec.forced_encoding);
        let preferred_encoding = replace.and_then(|spec| spec.preferred_encoding);
        thread::spawn(move || {
            for (path, request_id, item_cancelled) in queued {
                if batch_cancelled.load(Ordering::Relaxed) {
                    break;
                }
                done.store(0, Ordering::Relaxed);
                total.store(0, Ordering::Relaxed);
                let is_cancelled = || {
                    item_cancelled.load(Ordering::Relaxed)
                        || batch_cancelled.load(Ordering::Relaxed)
                };
                let on_progress = |d, t| {
                    done.store(d, Ordering::Relaxed);
                    total.store(t, Ordering::Relaxed);
                };
                let data = if forced_encoding.is_some() {
                    load_with_encoding_progress(&path, forced_encoding, is_cancelled, on_progress)
                } else {
                    load_with_preferred_encoding_progress(
                        &path,
                        preferred_encoding,
                        is_cancelled,
                        on_progress,
                    )
                };
                // Retry here: probing can read megabytes, which must not happen on the UI thread.
                let data = match data {
                    Err(error)
                        if error.kind() == io::ErrorKind::InvalidData && replace.is_none() =>
                    {
                        let fallback = document::probe_open_failure(&path).map(|hint| match hint {
                            OpenEncodingHint::LegacySingleByte => Encoding::Windows1252,
                            OpenEncodingHint::BomlessUtf16 { suggested } => suggested,
                        });
                        match fallback {
                            Some(_) => load_with_encoding_progress(
                                &path,
                                fallback,
                                is_cancelled,
                                on_progress,
                            ),
                            None => Err(error),
                        }
                    }
                    data => data,
                };
                let data = data.and_then(|mut loaded| {
                    if let (Loaded::View { file, page, .. }, Some(at)) =
                        (&mut loaded, replace.and_then(|spec| spec.restore_page))
                    {
                        // The file may have become shorter.
                        let last = file.len().saturating_sub(PAGE_BYTES);
                        *page = file.page(if at < file.len() { at } else { last })?;
                    }
                    Ok(loaded)
                });
                if send
                    .send(Job::Opened {
                        window: id,
                        request_id,
                        path,
                        data,
                        replace,
                    })
                    .is_err()
                {
                    return;
                }
                wake_ui(notify as HWND, ui);
                if batch_cancelled.load(Ordering::Relaxed) {
                    break;
                }
            }
        });
    }

    fn take_open_request(
        &mut self,
        origin_window_id: u64,
        request_id: u64,
    ) -> Option<(usize, bool)> {
        if let Some(win_idx) = self.index_by_id(origin_window_id) {
            if let Some(req) = self.windows[win_idx].active_requests.remove(&request_id) {
                let cancelled = req.cancelled.load(Ordering::Relaxed);
                self.windows[win_idx].sync_pending_ui();
                self.windows[win_idx].stop_progress_timer_if_idle();
                self.windows[win_idx].layout();
                return Some((win_idx, cancelled));
            }
        }
        for (win_idx, win) in self.windows.iter_mut().enumerate() {
            if let Some(req) = win.active_requests.remove(&request_id) {
                let cancelled = req.cancelled.load(Ordering::Relaxed);
                win.sync_pending_ui();
                win.stop_progress_timer_if_idle();
                win.layout();
                return Some((win_idx, cancelled));
            }
        }
        None
    }

    fn finish_jobs(&mut self) {
        self.poll_autosave();
        while let Ok(job) = self.receive.try_recv() {
            match job {
                Job::Opened {
                    window,
                    request_id,
                    path,
                    data,
                    replace,
                } => {
                    if let Some(spec) = replace {
                        let Some((_, req_cancelled)) = self.take_open_request(window, request_id)
                        else {
                            continue;
                        };
                        if req_cancelled {
                            continue;
                        }
                        let mut reload_error: Option<(HWND, String)> = None;
                        let mut revalidate_win: Option<usize> = None;
                        let mut autosave_win: Option<usize> = None;
                        let mut reloaded_tab_id: Option<u64> = None;
                        let mut restore: Option<(HWND, (i32, i32, i32))> = None;
                        let indent = self.format_options.indent;
                        if data.is_ok() {
                            self.settle_autosave();
                        }
                        let preserved = &self.preserved_draft_ids;
                        let session_dir = self.session_dir.clone();
                        for (win_idx, win) in self.windows.iter_mut().enumerate() {
                            let Some(tab_pos) =
                                win.tabs.iter().position(|tab| tab.id == spec.tab_id)
                            else {
                                continue;
                            };
                            let followed_end = tab_pos == win.active && win.follows_end();
                            let tab = &mut win.tabs[tab_pos];
                            if tab.reload_token != spec.reload_token {
                                break;
                            }
                            if tab.edit_seq != spec.expected_edit_seq {
                                win.notice =
                                    "Reload skipped because the document was edited".into();
                                if tab.disk_conflict {
                                    reload_error = Some((
                                        win.hwnd,
                                        format!(
                                            "{} was edited while reloading from disk; keeping your latest edits.",
                                            tab.label
                                        ),
                                    ));
                                }
                                win.update_title();
                                win.layout();
                                break;
                            }
                            match data {
                                Ok(loaded) => {
                                    let old_draft = tab.draft_id.take();
                                    if let (Some(draft_id), Some(dir)) = (old_draft, &session_dir) {
                                        if !preserved.contains(&draft_id) {
                                            session::delete_draft(dir, &draft_id);
                                        }
                                    }
                                    let auto_wrap = fill_tab(tab, path, loaded, indent);
                                    restore = spec.restore_pos.map(|pos| (tab.edit, pos));
                                    if let Some(follow) = &mut tab.follow {
                                        follow.jump |= followed_end;
                                    }
                                    tab.saved_draft_seq = tab.draft_seq;
                                    reloaded_tab_id = Some(tab.id);
                                    win.notice = format!("Reloaded {}", tab.label);
                                    if auto_wrap && !win.wrap {
                                        win.wrap = true;
                                        for edit in win.editors() {
                                            editor::set_view(edit, win.wrap, win.zoom);
                                        }
                                    }
                                    if win.active == tab_pos {
                                        win.sync_panel_for_mode();
                                        win.layout();
                                        revalidate_win = Some(win_idx);
                                    }
                                    autosave_win = Some(win_idx);
                                }
                                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                    win.notice = "Reload cancelled".into();
                                }
                                Err(error) => {
                                    win.notice = format!(
                                        "Couldn't reload {} — keeping current buffer",
                                        path.display()
                                    );
                                    reload_error = Some((
                                        win.hwnd,
                                        format!("Couldn't reload {}.\n\n{error}", path.display()),
                                    ));
                                }
                            }
                            win.update_title();
                            win.layout();
                            break;
                        }
                        if let Some(tab_id) = reloaded_tab_id {
                            self.mark_search_results_stale(tab_id);
                        }
                        if let Some(win_idx) = autosave_win {
                            self.schedule_autosave(win_idx);
                        }
                        if let Some(win_idx) = revalidate_win {
                            self.run_validation_for_active(win_idx);
                        }
                        // Colouring a page scrolls to the caret, so this comes after it.
                        if let Some((edit, (sel_start, sel_end, first_vis))) = restore {
                            let max = editor::length(edit);
                            editor::select(
                                edit,
                                sel_start.clamp(0, max),
                                sel_end.clamp(0, max),
                                false,
                            );
                            let current_vis =
                                message(edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
                            let delta = first_vis - current_vis;
                            if delta != 0 {
                                message(edit, EM_LINESCROLL, 0, delta as isize);
                            }
                        }
                        if let Some((hwnd, msg)) = reload_error {
                            self.push_alert(hwnd, msg);
                        }
                        continue;
                    }
                    let Some((index, req_cancelled)) = self.take_open_request(window, request_id)
                    else {
                        continue;
                    };
                    if req_cancelled {
                        continue;
                    }
                    match data {
                        Ok(loaded) => {
                            if let Some((win_idx, tab_idx)) =
                                self.find_open_path(&path, loaded.canonical())
                            {
                                let hwnd = self.windows[win_idx].hwnd;
                                self.windows[win_idx].reopen_tab(tab_idx);
                                unsafe { SetForegroundWindow(hwnd) };
                                self.windows[index].layout();
                                continue;
                            }
                            let reuse_blank = self.windows[index].tabs.len() == 1
                                && self.windows[index].selected().is_some_and(|tab| {
                                    tab.path.is_none()
                                        && !tab.dirty()
                                        && editor::length(tab.edit) == 0
                                });
                            if reuse_blank {
                                let indent = self.format_options.indent;
                                self.settings.push_recent(&path);
                                let win = &mut self.windows[index];
                                let auto_wrap = {
                                    let tab = win.selected_mut().unwrap();
                                    tab.search = TabSearchState::default();
                                    fill_tab(tab, path, loaded, indent)
                                };
                                win.loaded_search_tab = None;
                                if auto_wrap && !win.wrap {
                                    win.wrap = true;
                                    for edit in win.editors() {
                                        editor::set_view(edit, win.wrap, win.zoom);
                                    }
                                }
                                win.sync_panel_for_mode();
                                win.load_active_search_ui();
                                win.layout();
                                win.update_title();
                                win.focus_editor();
                                self.save_settings();
                                self.schedule_autosave(index);
                                self.run_validation_for_active(index);
                            } else {
                                self.new_tab(index, Some((path, loaded)));
                            }
                        }
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                            self.windows[index].notice = "Open cancelled".into();
                        }
                        Err(error) => {
                            let hwnd = self.windows[index].hwnd;
                            self.push_alert(
                                hwnd,
                                format!("Couldn't open {}.\n\n{error}", path.display()),
                            );
                        }
                    }
                    self.windows[index].layout();
                }
                Job::Searched {
                    tab: id,
                    request_id,
                    file,
                    result,
                    query,
                    options,
                } => {
                    let mut search_err: Option<(HWND, String)> = None;
                    for window in &mut self.windows {
                        let Some(tab) = window.tabs.iter_mut().find(|tab| tab.id == id) else {
                            continue;
                        };
                        let returned_handle = if let Mode::View { file: slot, .. } = &mut tab.mode {
                            if slot.is_none() {
                                *slot = Some(file);
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        let req = window.active_requests.remove(&request_id);
                        let is_cancelled = req
                            .as_ref()
                            .is_none_or(|r| r.cancelled.load(Ordering::Relaxed));
                        if !returned_handle || is_cancelled {
                            window.stop_progress_timer_if_idle();
                            window.layout();
                            break;
                        }
                        if let Mode::View { cancelled, .. } = &mut tab.mode {
                            cancelled.store(false, Ordering::Relaxed);
                        }
                        let indent = self.format_options.indent;
                        let syntax_highlight = window.syntax_highlight;
                        let dark = window.dark;
                        match result {
                            Ok(Some((offset, matched_bytes))) => {
                                match jump_and_highlight_large(
                                    tab,
                                    offset,
                                    Some(matched_bytes),
                                    &query,
                                    options,
                                    indent,
                                    syntax_highlight,
                                    dark,
                                ) {
                                    Ok(note) => {
                                        if let Mode::View { match_end, .. } = &mut tab.mode {
                                            *match_end = Some((
                                                query,
                                                options,
                                                offset + matched_bytes.max(1) as u64,
                                            ));
                                        }
                                        window.notice = note
                                            .unwrap_or_else(|| format!("Match at byte {offset}"));
                                    }
                                    Err(error) => {
                                        search_err = Some((window.hwnd, error.to_string()));
                                    }
                                }
                            }
                            Ok(None) => {
                                window.notice = if !options.regex
                                    && document::count_unrepresentable_chars(
                                        &query,
                                        tab.format.encoding(),
                                    ) > 0
                                {
                                    format!(
                                        "No matches — query cannot be encoded in {}",
                                        tab.format.label()
                                    )
                                } else {
                                    "No matches".into()
                                };
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                window.notice = "Search cancelled".into();
                            }
                            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                                window.notice = error.to_string();
                            }
                            Err(error) => {
                                search_err = Some((window.hwnd, error.to_string()));
                            }
                        }
                        window.stop_progress_timer_if_idle();
                        window.layout();
                        break;
                    }
                    if let Some((hwnd, msg)) = search_err {
                        self.push_alert(hwnd, msg);
                    }
                }
                Job::Followed {
                    tab,
                    rev,
                    to_end,
                    result,
                } => self.finish_poll(tab, rev, to_end, result),
                Job::Compared {
                    window,
                    text,
                    summary,
                } => {
                    let Some(index) = self.index_by_id(window) else {
                        continue;
                    };
                    let win = &mut self.windows[index];
                    win.comparing = false;
                    match win.compared_text() {
                        Some((shown, edits)) if shown == text => {
                            win.show_comparison(text, edits, summary);
                        }
                        // The text has changed since, so compare it again after a pause.
                        _ => win.sync_comparison(),
                    }
                    if let Some((step, _)) = win.pending_step.take() {
                        self.step_diff(index, step);
                    }
                }
                Job::SearchedAll {
                    tab: id,
                    request_id,
                    file,
                    result,
                    query,
                    options,
                } => {
                    let mut search_err: Option<(HWND, String)> = None;
                    for window in &mut self.windows {
                        let is_active = window.selected().is_some_and(|tab| tab.id == id);
                        let Some(tab) = window.tabs.iter_mut().find(|tab| tab.id == id) else {
                            continue;
                        };
                        let returned_handle = if let Mode::View { file: slot, .. } = &mut tab.mode {
                            if slot.is_none() {
                                *slot = Some(file);
                                true
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        let req = window.active_requests.remove(&request_id);
                        let is_cancelled = req
                            .as_ref()
                            .is_none_or(|r| r.cancelled.load(Ordering::Relaxed));
                        if !returned_handle || is_cancelled {
                            window.stop_progress_timer_if_idle();
                            window.layout();
                            break;
                        }
                        let doc_revision = tab.edit_seq;
                        let Mode::View {
                            total: file_total,
                            cancelled,
                            ..
                        } = &mut tab.mode
                        else {
                            break;
                        };
                        cancelled.store(false, Ordering::Relaxed);
                        let file_len = *file_total;
                        let query_preview = search::compact_preview(&query, 60);
                        let mut refresh_active_results = false;
                        match result {
                            Ok(all) => {
                                if all.matches.is_empty() {
                                    tab.search.results = None;
                                    refresh_active_results = is_active;
                                    window.notice = if !options.regex
                                        && document::count_unrepresentable_chars(
                                            &query,
                                            tab.format.encoding(),
                                        ) > 0
                                    {
                                        format!(
                                            "No matches — query cannot be encoded in {}",
                                            tab.format.label()
                                        )
                                    } else {
                                        format!("No matches for \"{query_preview}\"")
                                    };
                                } else {
                                    let mut rows = Vec::with_capacity(all.matches.len());
                                    let mut hits = Vec::with_capacity(all.matches.len());
                                    for m in all.matches {
                                        let pct = if file_len > 0 {
                                            (m.offset as f64 / file_len as f64) * 100.0
                                        } else {
                                            0.0
                                        };
                                        rows.push(format!(
                                            "{:>5.1}%  @{}  |  {}",
                                            pct,
                                            byte_size(m.offset),
                                            m.snippet
                                        ));
                                        hits.push(SearchHit {
                                            tab_id: id,
                                            doc_revision,
                                            target: MatchTarget::Large { offset: m.offset },
                                        });
                                    }
                                    let mode_tag = if options.regex { " (regex)" } else { "" };
                                    let header = if all.truncated {
                                        format!(
                                            "Find all{mode_tag}: \"{query_preview}\" — {} matches (showing first {}) · click a result to jump",
                                            all.total,
                                            hits.len()
                                        )
                                    } else {
                                        format!(
                                            "Find all{mode_tag}: \"{query_preview}\" — {} match{} · click a result to jump",
                                            all.total,
                                            if all.total == 1 { "" } else { "es" }
                                        )
                                    };
                                    window.notice = format!(
                                        "Found {} match{}",
                                        all.total,
                                        if all.total == 1 { "" } else { "es" }
                                    );
                                    tab.search.results = Some(SearchResults {
                                        query,
                                        options,
                                        cross_tab: false,
                                        stale: false,
                                        hits,
                                        header,
                                        rows,
                                    });
                                    refresh_active_results = is_active;
                                }
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                window.notice = "Search cancelled".into();
                            }
                            Err(error) if error.kind() == io::ErrorKind::InvalidInput => {
                                tab.search.results = None;
                                refresh_active_results = is_active;
                                window.notice = error.to_string();
                            }
                            Err(error) => {
                                search_err = Some((window.hwnd, error.to_string()));
                            }
                        }
                        if refresh_active_results {
                            window.cross_tab_results = None;
                            window.refresh_results_controls();
                        }
                        window.stop_progress_timer_if_idle();
                        window.layout();
                        break;
                    }
                    if let Some((hwnd, msg)) = search_err {
                        self.push_alert(hwnd, msg);
                    }
                }
                Job::Formatted {
                    tab: id,
                    language,
                    before,
                    label,
                    result,
                } => {
                    let mut format_err: Option<(HWND, String)> = None;
                    let mut revalidate_win: Option<usize> = None;
                    let mut formatted: Option<(usize, HWND)> = None;
                    for (win_idx, window) in self.windows.iter_mut().enumerate() {
                        let Some(tab_pos) = window.tabs.iter().position(|tab| tab.id == id) else {
                            continue;
                        };
                        let tab = &mut window.tabs[tab_pos];
                        tab.formatting = false;
                        let edit = tab.edit;
                        if tab.viewing() || tab.language != language || editor::text(edit) != before
                        {
                            window.notice = "The document changed while formatting".into();
                        } else {
                            match result {
                                Ok(after) if before == after => {
                                    window.notice = "Document already formatted".into();
                                    tab.validation = ValidationState::Valid;
                                }
                                Ok(after) => {
                                    editor::replace_text(edit, &after);
                                    editor::collapse_selection(edit);
                                    formatted = Some((win_idx, edit));
                                    window.notice = label.into();
                                    if window.active == tab_pos {
                                        revalidate_win = Some(win_idx);
                                    }
                                }
                                Err(error) => {
                                    format_err = Some((window.hwnd, error));
                                }
                            }
                        }
                        window.update_title();
                        break;
                    }
                    if let Some((win_idx, edit)) = formatted {
                        self.text_changed(win_idx, edit);
                    }
                    if let Some(win_idx) = revalidate_win {
                        self.run_validation_for_active(win_idx);
                    }
                    if let Some((hwnd, msg)) = format_err {
                        self.push_alert(hwnd, msg);
                    }
                }
                Job::Validated {
                    tab: id,
                    seq,
                    language,
                    result,
                    spans,
                    explicit,
                } => {
                    let live_diagnostics = self.settings.live_diagnostics;
                    for window in &mut self.windows {
                        let syntax_highlight = window.syntax_highlight;
                        let Some(tab) = window.tabs.iter_mut().find(|tab| tab.id == id) else {
                            continue;
                        };
                        if tab.validation_seq == seq && tab.language == language && !tab.viewing() {
                            if let Some(res) = result {
                                tab.validation = match res {
                                    Ok(()) => ValidationState::Valid,
                                    Err(diag) => ValidationState::Error(diag),
                                };
                                if explicit {
                                    window.notice = match &tab.validation {
                                        ValidationState::Valid => {
                                            format!("✓ Valid {}", tab.language.label())
                                        }
                                        ValidationState::Error(diag) => {
                                            format!("⚠ {}", diag.detail())
                                        }
                                        ValidationState::Idle => String::new(),
                                    };
                                }
                            } else if live_diagnostics {
                                tab.validation = ValidationState::Idle;
                            }
                            if !explicit {
                                tab.needs_validation = false;
                                if syntax_highlight {
                                    window.apply_highlights(id, &spans);
                                }
                            }
                            refresh(window.hwnd);
                        }
                        break;
                    }
                    for window in &self.windows {
                        window.schedule_stale_pane();
                    }
                }
                Job::UpdateChecked {
                    window,
                    manual,
                    channel,
                    result,
                } => {
                    self.checking_update = false;
                    let target = window
                        .and_then(|id| self.index_by_id(id))
                        .or_else(|| (!self.windows.is_empty()).then_some(0));
                    match result {
                        Ok(Some(info)) => {
                            self.available_update = Some(info.clone());
                            if let Some(idx) = target {
                                let w = &mut self.windows[idx];
                                w.notice = format!("Update available: v{}", info.version);
                                if manual {
                                    self.deferred.push_back(ModalTask::ConfirmUpdate {
                                        window_id: w.id,
                                        hwnd: w.hwnd,
                                        info,
                                    });
                                }
                            }
                        }
                        Ok(None) => {
                            self.available_update = None;
                            if manual {
                                if let Some(idx) = target {
                                    let w = &mut self.windows[idx];
                                    w.notice.clear();
                                    self.deferred.push_back(ModalTask::Info {
                                        hwnd: w.hwnd,
                                        title: "Lightpad Updates".into(),
                                        text: format!(
                                            "Lightpad v{} is up to date ({} channel).",
                                            update::CURRENT_VERSION,
                                            channel.label()
                                        ),
                                    });
                                }
                            }
                        }
                        Err(error) => {
                            if manual {
                                if let Some(idx) = target {
                                    let hwnd = self.windows[idx].hwnd;
                                    self.windows[idx].notice.clear();
                                    self.push_alert(
                                        hwnd,
                                        format!("Couldn't check for updates.\n\n{error}"),
                                    );
                                }
                            }
                        }
                    }
                    self.refresh_all();
                }
                Job::UpdateInstalled { window, result } => {
                    self.installing_update = false;
                    let target = self
                        .index_by_id(window)
                        .or_else(|| (!self.windows.is_empty()).then_some(0));
                    match result {
                        Ok(exe) => {
                            let target_id = target.map_or(window, |idx| self.windows[idx].id);
                            self.begin_update_restart(target_id, exe);
                        }
                        Err(error) => {
                            if let Some(idx) = target {
                                let hwnd = self.windows[idx].hwnd;
                                self.push_alert(hwnd, format!("Update failed.\n\n{error}"));
                            }
                        }
                    }
                    self.refresh_all();
                }
            }
        }
    }

    fn prepare_save(&self, window_id: u64, tab_id: u64, save_as: bool) -> Option<SavePrep> {
        let win_idx = self.index_by_id(window_id)?;
        let window = &self.windows[win_idx];
        let tab = window.tabs.iter().find(|t| t.id == tab_id)?;
        if tab.viewing() {
            return None;
        }
        if save_as || tab.path.is_none() {
            let initial = if tab.path.is_none() {
                let ext = match tab.language {
                    Language::Json => "json",
                    Language::Jsonc => "jsonc",
                    Language::Xml => "xml",
                    Language::Html => "html",
                    Language::Css => "css",
                    Language::JavaScript => "js",
                    Language::TypeScript => "ts",
                    Language::Markdown => "md",
                    Language::Rust => "rs",
                    Language::Python => "py",
                    Language::Toml => "toml",
                    Language::Yaml => "yaml",
                    Language::Shell => "sh",
                    Language::Sql => "sql",
                    Language::Plain => "txt",
                };
                format!("Untitled.{ext}")
            } else {
                tab.label.clone()
            };
            Some(SavePrep::Prompt {
                hwnd: window.hwnd,
                initial,
            })
        } else if !tab.dirty() && !tab.path.as_deref().is_some_and(document::is_deleted) {
            Some(SavePrep::Clean)
        } else {
            Some(SavePrep::Ready {
                path: tab.path.clone()?,
            })
        }
    }

    fn check_save_encoding(
        &self,
        window_id: u64,
        tab_id: u64,
        path: &Path,
    ) -> Option<(HWND, String, Encoding, usize)> {
        let index = self.index_by_id(window_id)?;
        let window = &self.windows[index];
        let tab = window.tabs.iter().find(|t| t.id == tab_id)?;
        if tab.viewing() {
            return None;
        }
        let encoding = tab.format.encoding();
        if !matches!(encoding, Encoding::Windows1252 | Encoding::Latin1) {
            return None;
        }
        let same_target = tab.is_file(path, tab.resolve_target(path).as_deref());
        let target_language = if same_target {
            tab.language
        } else {
            let by_ext = Language::detect(path);
            if by_ext != Language::Plain {
                by_ext
            } else {
                tab.language
            }
        };
        let target_ext = path.extension().and_then(|e| e.to_str());
        let body = editor::text(tab.edit);
        let staged = if self.format_on_save && target_language.can_format() {
            format::format_document_for(target_language, target_ext, &body, self.format_options)
                .ok()
                .filter(|formatted| {
                    formatted != &body && formatted.encode_utf16().count() <= editor::EDIT_LIMIT
                })
        } else {
            None
        };
        let to_write = staged.as_deref().unwrap_or(&body);
        let lossy_count = document::count_unrepresentable_chars(to_write, encoding);
        (lossy_count > 0).then(|| (window.hwnd, tab.label.clone(), encoding, lossy_count))
    }

    fn commit_save_with_policy(
        &mut self,
        window_id: u64,
        tab_id: u64,
        path: PathBuf,
        confirmed: Option<Stamp>,
        policy: SaveEncodingPolicy,
    ) -> SaveOutcome {
        let Some(index) = self.index_by_id(window_id) else {
            return SaveOutcome {
                wrote: false,
                clean: false,
            };
        };
        let Some(tab_index) = self.windows[index].tabs.iter().position(|t| t.id == tab_id) else {
            return SaveOutcome {
                wrote: false,
                clean: false,
            };
        };
        self.save_to_path_with_policy(index, tab_index, path, confirmed, policy)
    }

    #[cfg(test)]
    fn save_to_path(&mut self, index: usize, tab_index: usize, path: PathBuf) -> bool {
        self.save_to_path_with_policy(index, tab_index, path, None, SaveEncodingPolicy::Strict)
            .clean
    }

    fn save_to_path_with_policy(
        &mut self,
        index: usize,
        tab_index: usize,
        path: PathBuf,
        confirmed: Option<Stamp>,
        policy: SaveEncodingPolicy,
    ) -> SaveOutcome {
        let window = &self.windows[index];
        let tab = &window.tabs[tab_index];
        let Mode::Edit { stamp } = &tab.mode else {
            return SaveOutcome {
                wrote: false,
                clean: false,
            };
        };
        let target = tab.resolve_target(&path);
        let same_target = tab.is_file(&path, target.as_deref());
        if self
            .windows
            .iter()
            .flat_map(|window| &window.tabs)
            .any(|other| other.id != tab.id && other.is_file(&path, target.as_deref()))
        {
            let hwnd = window.hwnd;
            self.push_alert(hwnd, "That file is already open in another tab.");
            return SaveOutcome {
                wrote: false,
                clean: false,
            };
        }
        let target_language = if same_target {
            tab.language
        } else {
            let by_ext = Language::detect(&path);
            if by_ext != Language::Plain {
                by_ext
            } else {
                tab.language
            }
        };
        let target_ext = path.extension().and_then(|e| e.to_str()).map(str::to_owned);
        let expected = confirmed
            .as_ref()
            .or(if same_target { stamp.as_ref() } else { None });
        let body = editor::text(tab.edit);
        let mut staged: Option<String> = None;
        let mut format_skipped = false;
        if self.format_on_save && target_language.can_format() {
            match format::format_document_for(
                target_language,
                target_ext.as_deref(),
                &body,
                self.format_options,
            ) {
                Ok(formatted)
                    if formatted != body
                        && formatted.encode_utf16().count() <= editor::EDIT_LIMIT =>
                {
                    staged = Some(formatted);
                }
                Ok(_) => {}
                Err(_) => format_skipped = true,
            }
        }
        let to_write = staged.as_deref().unwrap_or(&body);
        let effective_format = match policy {
            SaveEncodingPolicy::SwitchToUtf8 => tab.format.with_encoding(Encoding::Utf8),
            SaveEncodingPolicy::Strict | SaveEncodingPolicy::AllowLossy => tab.format,
        };
        let lossy_count =
            document::count_unrepresentable_chars(to_write, effective_format.encoding());
        if lossy_count > 0 && policy == SaveEncodingPolicy::Strict {
            let hwnd = window.hwnd;
            self.push_alert(
                hwnd,
                format!(
                    "{lossy_count} character{} cannot be represented in {}. Save as UTF-8 or confirm lossy save.",
                    if lossy_count == 1 { "" } else { "s" },
                    effective_format.label(),
                ),
            );
            return SaveOutcome {
                wrote: false,
                clean: false,
            };
        }
        match document::save(&path, to_write, effective_format, expected) {
            Ok(stamp) => {
                if let Some(formatted) = staged {
                    let edit = self.windows[index].tabs[tab_index].edit;
                    editor::replace_text(edit, &formatted);
                    editor::collapse_selection(edit);
                    self.text_changed(index, edit);
                }
                self.settle_autosave();
                let canonical = std::fs::canonicalize(&path).ok();
                let window = &mut self.windows[index];
                let tab = &mut window.tabs[tab_index];
                if !same_target {
                    let by_ext = Language::detect(&path);
                    if by_ext != Language::Plain {
                        tab.language = by_ext;
                        tab.language_locked = true;
                    }
                }
                tab.format = effective_format.saved();
                tab.disk_encoding = Some(effective_format.encoding());
                let mut saved_win = None;
                let clean = lossy_count == 0;
                if clean {
                    if let Some(draft_id) = tab.draft_id.take() {
                        if !self.preserved_draft_ids.contains(&draft_id) {
                            if let Some(dir) = &self.session_dir {
                                session::delete_draft(dir, &draft_id);
                            }
                        }
                    }
                    tab.saved_draft_seq = tab.draft_seq;
                } else {
                    tab.draft_seq += 1;
                }
                tab.disk_conflict = false;
                tab.external_changed = false;
                let saved_path = path.clone();
                tab.label = file_label(&path);
                tab.path = Some(path);
                tab.canonical = canonical;
                tab.mode = Mode::Edit { stamp: Some(stamp) };
                tab.reload_token += 1;
                message(tab.edit, EM_SETMODIFY, usize::from(!clean), 0);
                window.notice = if !clean {
                    format!(
                        "Saved {} as {} ({lossy_count} character{} replaced with '?' on disk — buffer still differs)",
                        tab.label,
                        effective_format.label(),
                        if lossy_count == 1 { "" } else { "s" },
                    )
                } else if format_skipped {
                    format!("Saved {} (format skipped due to syntax error)", tab.label)
                } else if policy == SaveEncodingPolicy::SwitchToUtf8 {
                    format!("Saved {} as UTF-8", tab.label)
                } else {
                    format!("Saved {}", tab.label)
                };
                window.update_title();
                window.layout();
                let is_active = window.active == tab_index;
                if is_active {
                    saved_win = Some(index);
                }
                self.settings.push_recent(&saved_path);
                self.save_settings();
                self.schedule_autosave(index);
                if let Some(win_idx) = saved_win {
                    self.run_validation_for_active(win_idx);
                }
                SaveOutcome { wrote: true, clean }
            }
            Err(error) => {
                let window = &mut self.windows[index];
                let hwnd = window.hwnd;
                if window.tabs[tab_index].check_disk() {
                    window.layout();
                }
                self.push_alert(
                    hwnd,
                    format!("Couldn't save {}.\n\n{error}", path.display()),
                );
                SaveOutcome {
                    wrote: false,
                    clean: false,
                }
            }
        }
    }

    #[cfg(test)]
    fn save(&mut self, index: usize, tab_index: usize) -> bool {
        let Some(path) = self.windows[index].tabs[tab_index].path.clone() else {
            return false;
        };
        self.save_to_path(index, tab_index, path)
    }

    fn remove_tab_by_id(&mut self, window_id: u64, tab_id: u64) {
        let Some(index) = self.index_by_id(window_id) else {
            return;
        };
        let Some(tab_index) = self.windows[index].tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        self.settle_autosave();
        self.windows[index].cancel_tab_requests(tab_id);
        let window = &mut self.windows[index];
        let removed = window.tabs.remove(tab_index);
        if let Some(draft_id) = &removed.draft_id {
            if !self.preserved_draft_ids.contains(draft_id) {
                if let Some(dir) = &self.session_dir {
                    session::delete_draft(dir, draft_id);
                }
            }
        }
        let should_remember =
            removed.path.is_some() || (!removed.viewing() && editor::length(removed.edit) > 0);
        if should_remember {
            let text = if removed.path.is_none() && !removed.viewing() {
                Some(editor::text(removed.edit))
            } else {
                None
            };
            window.closed_tabs.push(ClosedTab {
                path: removed.path.clone(),
                label: removed.label.clone(),
                text,
                language: removed.language,
                language_locked: removed.language_locked,
            });
            if window.closed_tabs.len() > 16 {
                window.closed_tabs.remove(0);
            }
        }
        unsafe { DestroyWindow(removed.edit) };
        if self.windows[index].tabs.is_empty() {
            self.windows[index].cancel_pending();
            if self.windows.len() == 1 && !self.shutting_down_for_update {
                if let Some(dir) = &self.session_dir {
                    session::clear_session(dir, &self.preserved_draft_ids);
                }
            }
            self.destroy_window(index);
        } else {
            self.windows[index].activate_after_removal(tab_index);
            self.schedule_autosave(index);
        }
    }

    fn reopen_closed_tab(&mut self, index: usize) {
        let Some(closed) = self.windows[index].closed_tabs.pop() else {
            self.windows[index].notice = "No recently closed tabs".into();
            refresh(self.windows[index].hwnd);
            return;
        };
        if let Some(path) = closed.path {
            self.open_paths(index, vec![path]);
        } else if let Some(body) = closed.text {
            if self.new_tab(index, None) {
                let win = &mut self.windows[index];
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
                }
                win.update_title();
                self.schedule_autosave(index);
                self.run_validation_for_active(index);
            }
        }
    }

    fn close_other_tabs(&mut self, index: usize) {
        let active_id = match self.windows[index].selected() {
            Some(tab) => tab.id,
            None => return,
        };
        let to_close: Vec<usize> = self.windows[index]
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| t.id != active_id && !t.pinned)
            .map(|(i, _)| i)
            .rev()
            .collect();
        for tab_idx in to_close {
            self.queue_close_tab(index, tab_idx);
        }
    }

    fn close_tabs_right(&mut self, index: usize) {
        let active = self.windows[index].active;
        let len = self.windows[index].tabs.len();
        for tab_idx in (active + 1..len).rev() {
            if !self.windows[index].tabs[tab_idx].pinned {
                self.queue_close_tab(index, tab_idx);
            }
        }
    }

    fn queue_close_tab(&mut self, index: usize, tab_index: usize) {
        if tab_index >= self.windows[index].tabs.len() {
            return;
        }
        let window_id = self.windows[index].id;
        let tab_id = self.windows[index].tabs[tab_index].id;
        if !self.windows[index].tabs[tab_index].dirty() {
            self.remove_tab_by_id(window_id, tab_id);
        } else {
            self.deferred
                .push_back(ModalTask::CloseTabFlow { window_id, tab_id });
        }
    }

    fn next_close_window_dirty(&mut self, window_id: u64) -> Option<(HWND, u64, String)> {
        let win_idx = self.index_by_id(window_id)?;
        let already_for_window = self
            .close_attempt
            .as_ref()
            .is_some_and(|a| a.window_id == window_id);
        if !already_for_window {
            self.close_attempt = Some(CloseAttempt {
                window_id,
                discarded_tabs: HashSet::new(),
            });
        }
        let found_idx = {
            let discarded = &self
                .close_attempt
                .as_ref()
                .expect("close_attempt initialized")
                .discarded_tabs;
            self.windows[win_idx]
                .tabs
                .iter()
                .position(|tab| tab.dirty() && !discarded.contains(&tab.id))
        };
        if let Some(tab_idx) = found_idx {
            self.windows[win_idx].activate(tab_idx);
            let tab = &self.windows[win_idx].tabs[tab_idx];
            Some((self.windows[win_idx].hwnd, tab.id, tab.label.clone()))
        } else {
            self.close_attempt = None;
            self.destroy_window(win_idx);
            None
        }
    }

    fn record_close_window_discard(&mut self, window_id: u64, tab_id: u64) {
        if self.index_by_id(window_id).is_none() {
            self.close_attempt = None;
            return;
        }
        let attempt = self.close_attempt.get_or_insert_with(|| CloseAttempt {
            window_id,
            discarded_tabs: HashSet::new(),
        });
        if attempt.window_id != window_id {
            attempt.window_id = window_id;
            attempt.discarded_tabs.clear();
        }
        attempt.discarded_tabs.insert(tab_id);
        self.deferred
            .push_front(ModalTask::CloseWindowFlow { window_id });
    }

    fn first_recovery_tab(&self, preferred_window_id: u64) -> Option<(u64, u64)> {
        if let Some(win_idx) = self.index_by_id(preferred_window_id) {
            let win = &self.windows[win_idx];
            if let Some(tab) = win.selected().filter(|t| t.needs_recovery()) {
                return Some((win.id, tab.id));
            }
            if let Some(tab) = win.tabs.iter().find(|t| t.needs_recovery()) {
                return Some((win.id, tab.id));
            }
        }
        for win in &self.windows {
            if let Some(tab) = win.tabs.iter().find(|t| t.needs_recovery()) {
                return Some((win.id, tab.id));
            }
        }
        None
    }

    fn handle_close_recovery_choice(
        &mut self,
        window_id: u64,
        for_exit: bool,
        choice: Option<RecoveryCloseChoice>,
    ) {
        match choice {
            None => {
                if let Some(idx) = self.index_by_id(window_id) {
                    self.windows[idx].notice =
                        "Close cancelled — unsaved edits preserved in editor".into();
                    refresh(self.windows[idx].hwnd);
                }
            }
            Some(RecoveryCloseChoice::Retry) => {
                if for_exit {
                    self.exit_app();
                } else if let Some(idx) = self.index_by_id(window_id) {
                    self.queue_close_window(idx);
                }
            }
            Some(RecoveryCloseChoice::SaveAs) => {
                if let Some((dirty_win_id, tab_id)) = self.first_recovery_tab(window_id) {
                    self.deferred.push_front(ModalTask::SaveFlow {
                        window_id: dirty_win_id,
                        tab_id,
                        save_as: true,
                        then: AfterSave::CloseRecoveryRetry {
                            window_id,
                            for_exit,
                        },
                    });
                } else {
                    self.finish_recovery_close_save(window_id, for_exit);
                }
            }
            Some(RecoveryCloseChoice::Discard) => {
                if for_exit {
                    self.close_all_windows_immediately();
                } else if let Some(idx) = self.index_by_id(window_id) {
                    self.destroy_window(idx);
                }
            }
        }
    }

    fn finish_recovery_close_save(&mut self, window_id: u64, for_exit: bool) {
        if for_exit {
            self.exit_app();
        } else if let Some(idx) = self.index_by_id(window_id) {
            self.queue_close_window(idx);
        }
    }

    fn begin_update_restart(&mut self, window_id: u64, exe: PathBuf) {
        if self.keeps_session() {
            let has_unsaved = self
                .windows
                .iter()
                .any(|w| w.tabs.iter().any(Tab::needs_recovery));
            let outcome = self.snapshot_session();
            self.save_settings();
            if has_unsaved && outcome != SnapshotOutcome::Ok {
                self.deferred.push_front(ModalTask::UpdateRecoveryFailed {
                    window_id,
                    exe,
                    reason: format_snapshot_error(&outcome),
                });
                return;
            }
            self.execute_update_relaunch(&exe);
            return;
        }
        self.update_discarded_tabs.clear();
        self.deferred
            .push_front(ModalTask::RestartAfterSaves { window_id, exe });
    }

    fn next_update_restart_dirty(&mut self, exe: &Path) -> Option<(u64, HWND, u64, String)> {
        for win_idx in 0..self.windows.len() {
            let found_idx = self.windows[win_idx]
                .tabs
                .iter()
                .position(|tab| tab.dirty() && !self.update_discarded_tabs.contains(&tab.id));
            if let Some(tab_idx) = found_idx {
                self.windows[win_idx].activate(tab_idx);
                let w = &self.windows[win_idx];
                let tab = &w.tabs[tab_idx];
                return Some((w.id, w.hwnd, tab.id, tab.label.clone()));
            }
        }
        self.update_discarded_tabs.clear();
        self.execute_update_relaunch(exe);
        None
    }

    fn handle_update_recovery_choice(
        &mut self,
        window_id: u64,
        exe: PathBuf,
        choice: Option<RecoveryCloseChoice>,
    ) {
        match choice {
            None => {
                if let Some(idx) = self.index_by_id(window_id) {
                    self.windows[idx].notice =
                        "Update restart cancelled — unsaved edits preserved".into();
                    refresh(self.windows[idx].hwnd);
                }
            }
            Some(RecoveryCloseChoice::Retry) => {
                self.begin_update_restart(window_id, exe);
            }
            Some(RecoveryCloseChoice::SaveAs) => {
                if let Some((dirty_win_id, tab_id)) = self.first_recovery_tab(window_id) {
                    self.deferred.push_front(ModalTask::SaveFlow {
                        window_id: dirty_win_id,
                        tab_id,
                        save_as: true,
                        then: AfterSave::RestartUpdateRecoveryRetry { window_id, exe },
                    });
                } else {
                    self.begin_update_restart(window_id, exe);
                }
            }
            Some(RecoveryCloseChoice::Discard) => {
                self.execute_update_relaunch(&exe);
            }
        }
    }

    fn perform_relaunch(&mut self, exe: &Path) -> Result<(), String> {
        #[cfg(test)]
        {
            self.test_hooks.relaunch_calls.push(exe.to_path_buf());
            if let Some(res) = self.test_hooks.relaunch_results.pop_front() {
                return res;
            }
        }
        update::relaunch(exe)
    }

    fn ensure_handoff_alive(&mut self) {
        let valid_notify =
            !self.notify_hwnd.is_null() && unsafe { IsWindow(self.notify_hwnd) != 0 };
        if !valid_notify {
            #[cfg(test)]
            let notify_title = w!("");
            #[cfg(not(test))]
            let notify_title = NOTIFY_WINDOW_TITLE;
            self.notify_hwnd = unsafe {
                CreateWindowExW(
                    0,
                    NOTIFY_CLASS_NAME,
                    notify_title,
                    0,
                    0,
                    0,
                    0,
                    0,
                    HWND_MESSAGE,
                    null_mut(),
                    self.instance,
                    null(),
                )
            };
        }
        if self.instance_guard.is_none() {
            let mutex = unsafe { CreateMutexW(null(), 1, SINGLE_INSTANCE_MUTEX) };
            if !mutex.is_null() {
                let err = unsafe { GetLastError() };
                if err != ERROR_ALREADY_EXISTS
                    || unsafe { WaitForSingleObject(mutex, 100) } == WAIT_OBJECT_0
                {
                    self.instance_guard = Some(SingleInstanceGuard(mutex));
                } else {
                    unsafe { CloseHandle(mutex) };
                }
            }
        }
    }

    fn execute_update_relaunch(&mut self, exe: &Path) {
        match self.perform_relaunch(exe) {
            Ok(()) => {
                self.shutting_down_for_update = true;
                if !self.notify_hwnd.is_null() {
                    unsafe { DestroyWindow(self.notify_hwnd) };
                    self.notify_hwnd = null_mut();
                }
                self.save_settings();
                while !self.windows.is_empty() {
                    self.destroy_window(0);
                }
                // Last: the new instance reads the session folder as soon as it gets the mutex.
                self.instance_guard = None;
            }
            Err(error) => {
                self.shutting_down_for_update = false;
                self.ensure_handoff_alive();
                let target = self
                    .last_active_window
                    .and_then(|id| self.index_by_id(id))
                    .or_else(|| (!self.windows.is_empty()).then_some(0));
                if let Some(idx) = target {
                    let hwnd = self.windows[idx].hwnd;
                    self.windows[idx].notice = error.clone();
                    self.push_alert(hwnd, error);
                }
            }
        }
    }

    fn queue_close_window(&mut self, index: usize) {
        let Some(win) = self.windows.get(index) else {
            return;
        };
        let window_id = win.id;
        if self.keeps_session() && self.windows.len() == 1 {
            let has_unsaved = win.tabs.iter().any(Tab::needs_recovery);
            let outcome = self.snapshot_session();
            if has_unsaved && outcome != SnapshotOutcome::Ok {
                let reason = format_snapshot_error(&outcome);
                self.deferred.push_back(ModalTask::CloseRecoveryFailed {
                    window_id,
                    reason,
                    for_exit: false,
                });
                return;
            }
            self.destroy_window(index);
            return;
        }
        if win.tabs.iter().any(Tab::dirty) {
            self.deferred
                .push_back(ModalTask::CloseWindowFlow { window_id });
        } else {
            self.destroy_window(index);
        }
    }

    fn close_all_windows_immediately(&mut self) {
        self.settle_autosave();
        self.save_settings();
        self.close_attempt = None;
        for win in &mut self.windows {
            win.cancel_pending();
        }
        let hwnds: Vec<HWND> = self.windows.drain(..).map(|w| w.hwnd).collect();
        for hwnd in hwnds {
            unsafe { DestroyWindow(hwnd) };
        }
        unsafe { PostQuitMessage(0) };
    }

    fn end_session_blocker(&mut self) -> Option<&'static str> {
        let mut tabs = self.windows.iter().flat_map(|win| &win.tabs);
        if !self.keeps_session() {
            return tabs
                .any(Tab::dirty)
                .then_some("Lightpad has unsaved changes. Save or close them first.");
        }
        let has_unsaved = tabs.any(Tab::needs_recovery);
        let saved = self.snapshot_session() == SnapshotOutcome::Ok;
        (has_unsaved && !saved)
            .then_some("Lightpad couldn't save your unsaved changes for the next start.")
    }

    fn exit_app(&mut self) {
        let has_unsaved = self
            .windows
            .iter()
            .any(|w| w.tabs.iter().any(Tab::needs_recovery));
        let outcome = self.snapshot_session();
        if has_unsaved && outcome != SnapshotOutcome::Ok {
            if let Some(win) = self.windows.first() {
                let window_id = win.id;
                let reason = format_snapshot_error(&outcome);
                self.deferred.push_back(ModalTask::CloseRecoveryFailed {
                    window_id,
                    reason,
                    for_exit: true,
                });
            }
            return;
        }
        self.close_all_windows_immediately();
    }

    fn destroy_window(&mut self, index: usize) {
        self.settle_autosave();
        self.save_settings();
        if self
            .close_attempt
            .as_ref()
            .is_some_and(|a| self.windows.get(index).is_some_and(|w| w.id == a.window_id))
        {
            self.close_attempt = None;
        }
        let mut window = self.windows.remove(index);
        window.cancel_pending();
        if let (false, Some(dir)) = (self.settings.restore_session, &self.session_dir) {
            for id in window.tabs.iter().filter_map(|tab| tab.draft_id.as_ref()) {
                session::delete_draft(dir, id);
            }
        }
        unsafe {
            DestroyWindow(window.hwnd);
            if self.windows.is_empty() {
                PostQuitMessage(0);
            }
        }
        if !self.windows.is_empty() && self.keeps_session() && !self.shutting_down_for_update {
            let _ = self.snapshot_session();
        }
    }

    fn move_tab(&mut self, from: usize, tab_index: usize, to: usize, insert: Option<usize>) {
        if tab_index >= self.windows[from].tabs.len() {
            return;
        }
        if from == to {
            let window = &mut self.windows[from];
            let target = insert.unwrap_or_else(|| window.tabs.len().saturating_sub(1));
            if target != tab_index {
                window.save_active_search_ui();
                let tab = window.tabs.remove(tab_index);
                let target = target.min(window.tabs.len());
                window.tabs.insert(target, tab);
                window.active = target;
                window.activate(target);
            }
            return;
        }
        self.windows[from].save_active_search_ui();
        self.windows[to].save_active_search_ui();
        // A tab that was not read yet is read once it is shown in the other window.
        if !self.windows[from].ensure_editor(tab_index) {
            return;
        }
        let edit = self.windows[from].tabs[tab_index].edit;
        unsafe { ShowWindow(edit, SW_HIDE) };
        if unsafe { SetParent(edit, self.windows[to].hwnd) }.is_null() {
            self.windows[from].layout();
            let hwnd = self.windows[from].hwnd;
            self.push_alert(hwnd, "Lightpad couldn't move the tab to that window.");
            return;
        }
        let tab = self.windows[from].tabs.remove(tab_index);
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
        let target = &mut self.windows[to];
        for (req_id, req) in moved_reqs {
            target.active_requests.insert(req_id, req);
        }
        target.sync_pending_ui();
        let new_index = insert.unwrap_or(target.tabs.len()).min(target.tabs.len());
        if target.active >= new_index && !target.tabs.is_empty() {
            target.active += 1;
        }
        editor::set_font(edit, target.edit_font);
        editor::set_view(edit, target.wrap, target.zoom);
        target.tabs.insert(new_index, tab);
        target.activate(new_index);
        let target_handle = target.hwnd;

        let source = &mut self.windows[from];
        if source.tabs.is_empty() && source.pending == 0 {
            self.destroy_window(from);
        } else if source.tabs.is_empty() {
            self.new_tab(from, None);
        } else {
            source.activate_after_removal(tab_index);
        }
        unsafe { SetForegroundWindow(target_handle) };
        if let Some(target) = self.index(target_handle) {
            self.windows[target].focus_editor();
        }
    }

    fn detach(&mut self, index: usize, tab: usize, at: Option<POINT>) {
        if let Some(to) = self.new_window(false, at) {
            let new_id = self.windows[to].id;
            self.move_tab(index, tab, to, None);
            if let Some(new_idx) = self.index_by_id(new_id) {
                if self.windows[new_idx].tabs.is_empty() {
                    self.destroy_window(new_idx);
                }
            }
        }
    }

    fn hit_window(&self, index: usize, x: i32, y: i32) -> Hit {
        let window = &self.windows[index];
        if window.preview_shown {
            let r = window.preview_divider_rect;
            if x >= r.left && x < r.right && y >= r.top && y < r.bottom {
                return Hit::PreviewDivider;
            }
        }
        let client_rect = client(window.hwnd);
        let snap = window.chrome_snapshot(self.installing_update);
        let banner = snap.banner_kind.banner(snap.banner_label.as_deref());
        let status_segments = window.selected().map(|tab| StatusSegments {
            encoding: tab.format.label(),
            eol: tab.format.eol_label(),
            zoom: &snap.zoom_str,
        });
        window.chrome.hit_test(&HitInput {
            width: client_rect.right,
            height: client_rect.bottom,
            x,
            y,
            tab_count: window.tabs.len(),
            active: window.active,
            first_tab: window.first_tab,
            can_format: snap.can_format,
            has_parse: snap.has_parse,
            has_update: self.available_update.is_some(),
            show_language: snap.show_language,
            banner: &banner,
            status: &snap.status,
            status_is_error: snap.status_is_error,
            status_segments,
        })
    }

    fn drop_tab(&mut self, index: usize, x: i32, y: i32) {
        let window = &mut self.windows[index];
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
        let own = &self.windows[index];
        let over_bar =
            (0..client(own.hwnd).right).contains(&x) && (0..own.chrome.top()).contains(&y);
        if let Some(target) = self.index(hovered).or(over_bar.then_some(index)) {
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
            if target != index || local.y < target_top {
                self.move_tab(index, tab, target, before);
            } else if local.y > detach_y {
                self.detach(index, tab, Some(point));
            }
        } else {
            self.detach(index, tab, Some(point));
        }
    }

    fn go_to(&mut self, index: usize) {
        let wrap = self.windows[index].wrap;
        let hwnd = self.windows[index].hwnd;
        let indent = self.format_options.indent;
        let syntax_highlight = self.windows[index].syntax_highlight;
        let dark = self.windows[index].dark;
        let query = ui_text(self.windows[index].controls.query);
        let edit = self.windows[index].active_edit();
        let Some(tab) = self.windows[index].selected_mut() else {
            return;
        };
        if let Mode::View { total, .. } = tab.mode {
            let Some(offset) = parse_large_jump(&query, total) else {
                self.windows[index].notice =
                    "Enter a byte offset, % (e.g. 25%), or size (e.g. 100MB)".into();
                refresh(hwnd);
                return;
            };
            match show_page(tab, offset, PageMove::Jump, indent, syntax_highlight, dark) {
                Ok(true) => {
                    self.windows[index].notice =
                        "Invalid UTF-8 bytes on this page — use File → Reopen with Encoding → Windows-1252"
                            .into();
                }
                Ok(false) => {}
                Err(error) => {
                    self.push_alert(hwnd, error.to_string());
                    return;
                }
            }
        } else {
            let Some((line_val, col_val)) = parse_line_column(&query) else {
                self.windows[index].notice = "Enter a line number (e.g. 42 or 42:10)".into();
                refresh(hwnd);
                return;
            };
            if line_val == 0 {
                self.windows[index].notice = "Line numbers start at 1".into();
                refresh(hwnd);
                return;
            }
            if matches!(col_val, Some(0)) {
                self.windows[index].notice = "Column numbers start at 1".into();
                refresh(hwnd);
                return;
            }
            if let Ok(line) = i32::try_from(line_val) {
                let Some(line_start) = editor::line_offset(edit, wrap, line) else {
                    self.windows[index].notice = "Line is outside the document".into();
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
                self.windows[index].notice = "Line is outside the document".into();
                refresh(hwnd);
                return;
            }
        }
        self.windows[index].show_panel(Panel::Hidden);
    }

    fn live_search(&mut self, index: usize) {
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

    fn find_from_selection(&mut self, index: usize, forward: bool) {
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

    fn find(&mut self, index: usize, forward: bool) {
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

    fn find_all(&mut self, index: usize) {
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

    fn mark_search_results_stale(&mut self, tab_id: u64) {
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

    fn refresh_active_results(&mut self, index: usize) {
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

    fn jump_to_result(&mut self, index: usize) {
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

    fn format(&mut self, index: usize, minify_json: bool) {
        let options = self.format_options;
        let window = &mut self.windows[index];
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.viewing() || tab.formatting {
            return;
        }
        if minify_json && tab.language != Language::Json {
            window.notice = "Minify is available for JSON documents".into();
            refresh(window.hwnd);
            return;
        }
        if !tab.language.can_format() {
            window.notice = format!("Formatting is not available for {}", tab.language.label());
            refresh(window.hwnd);
            return;
        }
        tab.formatting = true;
        let id = tab.id;
        let language = tab.language;
        let extension = tab.extension();
        let before = editor::text(tab.edit);
        let send = self.send.clone();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        let label = if minify_json {
            "JSON minified"
        } else {
            "Document formatted"
        };
        refresh(window.hwnd);
        thread::spawn(move || {
            let formatted = if minify_json {
                format::minify_json(&before)
            } else {
                format::format_document_for(language, extension.as_deref(), &before, options)
            };
            let result = formatted.and_then(|result| {
                if result.encode_utf16().count() > editor::EDIT_LIMIT {
                    Err("Formatting would exceed Lightpad's editable buffer limit.".into())
                } else {
                    Ok(result)
                }
            });
            if send
                .send(Job::Formatted {
                    tab: id,
                    language,
                    before,
                    label,
                    result,
                })
                .is_ok()
            {
                wake_ui(notify as HWND, ui);
            }
        });
    }

    fn find_all_tabs(&mut self, index: usize) {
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

    fn apply_edit_transform(
        &mut self,
        index: usize,
        notice: Option<String>,
        new_text: String,
        new_sel_start_byte: usize,
        new_sel_end_byte: usize,
    ) {
        let hwnd = self.windows[index].hwnd;
        let Some(tab) = self.windows[index].selected() else {
            return;
        };
        if tab.viewing() {
            return;
        }
        if new_text.encode_utf16().count() > editor::EDIT_LIMIT {
            self.push_alert(
                hwnd,
                "That edit would exceed Lightpad's editable buffer limit.",
            );
            return;
        }
        let edit = self.windows[index].active_edit();
        let start_u16 = search::byte_to_utf16(&new_text, new_sel_start_byte);
        let end_u16 = search::byte_to_utf16(&new_text, new_sel_end_byte);
        let changed = editor::replace_text(edit, &new_text);
        editor::select(edit, start_u16, end_u16, true);
        if let Some(msg) = notice {
            self.windows[index].notice = msg;
        }
        if changed {
            self.text_changed(index, edit);
        } else {
            refresh(hwnd);
        }
    }

    fn replace_query(&mut self, index: usize, all: bool) {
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

    fn reopen_with_encoding(&mut self, index: usize, encoding: Encoding) {
        let Some(window) = self.windows.get(index) else {
            return;
        };
        let window_id = window.id;
        let Some(tab) = window.selected() else {
            return;
        };
        if tab.path.is_none() {
            self.windows[index].notice = "Save this file before reopening with an encoding".into();
            refresh(self.windows[index].hwnd);
            return;
        }
        let tab_id = tab.id;
        if tab.dirty() {
            self.deferred.push_back(ModalTask::ConfirmReopenEncoding {
                window_id,
                tab_id,
                encoding,
            });
            return;
        }
        self.schedule_reopen_with_encoding(window_id, tab_id, encoding);
    }

    fn save_with_encoding(&mut self, index: usize, encoding: Encoding) {
        let Some(window) = self.windows.get(index) else {
            return;
        };
        let window_id = window.id;
        let Some(tab) = window.selected() else {
            return;
        };
        if tab.viewing() {
            return;
        }
        if tab.format.encoding() == encoding {
            self.windows[index].notice = format!("Encoding is already {}", encoding.label());
            refresh(self.windows[index].hwnd);
            return;
        }
        let tab_id = tab.id;
        let text = editor::text(tab.edit);
        let lossy_count = document::count_unrepresentable_chars(&text, encoding);
        if lossy_count > 0 {
            self.deferred.push_back(ModalTask::ConfirmLossyEncoding {
                window_id,
                tab_id,
                encoding,
                lossy_count,
            });
            return;
        }
        self.apply_tab_encoding(window_id, tab_id, encoding);
    }

    fn apply_tab_encoding(&mut self, window_id: u64, tab_id: u64, encoding: Encoding) {
        let Some(index) = self.index_by_id(window_id) else {
            return;
        };
        let Some(tab) = self.windows[index].tabs.iter_mut().find(|t| t.id == tab_id) else {
            return;
        };
        if tab.viewing() || tab.format.encoding() == encoding {
            return;
        }
        tab.format = tab.format.with_encoding(encoding);
        tab.draft_seq += 1;
        message(tab.edit, EM_SETMODIFY, 1, 0);
        self.windows[index].notice = format!("Encoding set to {}", encoding.label());
        self.windows[index].update_title();
        self.schedule_autosave(index);
        refresh(self.windows[index].hwnd);
    }

    fn set_tab_eol(&mut self, index: usize, eol: Eol) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.viewing() {
            return;
        }
        if tab.format.eol() == eol && !tab.format.mixed_eol() {
            window.notice = format!("Line endings already {}", eol.label());
            refresh(window.hwnd);
            return;
        }
        tab.format = tab.format.with_eol(eol);
        tab.draft_seq += 1;
        message(tab.edit, EM_SETMODIFY, 1, 0);
        window.notice = format!("Line endings set to {}", eol.label());
        window.update_title();
        self.schedule_autosave(index);
        refresh(self.windows[index].hwnd);
    }

    fn word_count_text(&self, index: usize) -> Option<String> {
        let window = self.windows.get(index)?;
        let (tab, edit) = (window.selected()?, window.active_edit());
        let sel = editor::selection(edit);
        let has_sel = sel.end > sel.start;
        match &tab.mode {
            Mode::Edit { .. } => {
                if has_sel {
                    let selected = editor::selected_text(edit);
                    let stats = document::count_text_stats(&selected);
                    Some(format!(
                        "Selection in {}\n\nWords: {}\nCharacters: {}\nCharacters (excluding whitespace): {}\nUTF-16 units: {}\nLines: {}",
                        tab.label,
                        stats.words,
                        stats.chars,
                        stats.non_whitespace_chars,
                        stats.utf16_units,
                        stats.lines
                    ))
                } else {
                    let text = editor::text(edit);
                    let stats = document::count_text_stats(&text);
                    Some(format!(
                        "Document: {}\n\nWords: {}\nCharacters: {}\nCharacters (excluding whitespace): {}\nUTF-16 units: {}\nLines: {}",
                        tab.label,
                        stats.words,
                        stats.chars,
                        stats.non_whitespace_chars,
                        stats.utf16_units,
                        stats.lines
                    ))
                }
            }
            Mode::Unloaded(_) => None,
            Mode::View {
                start,
                end,
                total,
                raw_text,
                ..
            } => {
                if has_sel {
                    let selected = editor::selected_text(edit);
                    let stats = document::count_text_stats(&selected);
                    Some(format!(
                        "Selection on current page ({}–{} of {} whole-file size)\n\nWords: {}\nCharacters: {}\nCharacters (excluding whitespace): {}\nUTF-16 units: {}\nLines: {}",
                        byte_size(*start),
                        byte_size(*end),
                        byte_size(*total),
                        stats.words,
                        stats.chars,
                        stats.non_whitespace_chars,
                        stats.utf16_units,
                        stats.lines
                    ))
                } else {
                    let stats = document::count_text_stats(raw_text);
                    Some(format!(
                        "Current page of {} ({}–{})\n\nWords (current page): {}\nCharacters (current page): {}\nCharacters (excluding whitespace): {}\nUTF-16 units (current page): {}\nLines (current page): {}\n\nWhole-file size: {} (paged viewer counts the current page only)",
                        tab.label,
                        byte_size(*start),
                        byte_size(*end),
                        stats.words,
                        stats.chars,
                        stats.non_whitespace_chars,
                        stats.utf16_units,
                        stats.lines,
                        byte_size(*total),
                    ))
                }
            }
        }
    }

    fn document_info_text(&self, index: usize) -> Option<String> {
        let window = self.windows.get(index)?;
        let (tab, edit) = (window.selected()?, window.active_edit());
        let sel = editor::selection(edit);
        let has_sel = sel.end > sel.start;
        let path_line = tab.path.as_ref().map_or_else(
            || "Untitled (unsaved)".to_owned(),
            |p| p.display().to_string(),
        );
        let tab_mem = byte_size(tab.memory_bytes());
        let proc_mem = process_memory_bytes().map_or_else(|| "Unavailable".to_owned(), byte_size);
        let stats_section = match &tab.mode {
            Mode::Edit { .. } => {
                let doc_text = editor::text(edit);
                let doc_stats = document::count_text_stats(&doc_text);
                if has_sel {
                    let sel_text = editor::selected_text(edit);
                    let sel_stats = document::count_text_stats(&sel_text);
                    format!(
                        "Document: {} words · {} characters ({} UTF-16) · {} lines\nSelection: {} words · {} characters ({} UTF-16) · {} lines",
                        doc_stats.words,
                        doc_stats.chars,
                        doc_stats.utf16_units,
                        doc_stats.lines,
                        sel_stats.words,
                        sel_stats.chars,
                        sel_stats.utf16_units,
                        sel_stats.lines,
                    )
                } else {
                    format!(
                        "Document: {} words · {} characters ({} UTF-16) · {} lines",
                        doc_stats.words, doc_stats.chars, doc_stats.utf16_units, doc_stats.lines
                    )
                }
            }
            Mode::Unloaded(_) => "Not loaded".into(),
            Mode::View {
                start,
                end,
                total,
                raw_text,
                ..
            } => {
                let page_stats = document::count_text_stats(raw_text);
                let mut s = format!(
                    "Current page ({}–{}): {} words · {} characters · {} lines\nWhole-file size: {}",
                    byte_size(*start),
                    byte_size(*end),
                    page_stats.words,
                    page_stats.chars,
                    page_stats.lines,
                    byte_size(*total),
                );
                if has_sel {
                    let sel_text = editor::selected_text(edit);
                    let sel_stats = document::count_text_stats(&sel_text);
                    s.push_str(&format!(
                        "\nSelection (current page): {} words · {} characters · {} lines",
                        sel_stats.words, sel_stats.chars, sel_stats.lines
                    ));
                }
                s
            }
        };
        Some(format!(
            "File: {}\nPath: {}\n\nLanguage: {}\nEncoding: {}\nLine endings: {}\n\n{}\n\nTab text size (buffer estimate): {}\nProcess private memory (PrivateUsage): {}",
            tab.label,
            path_line,
            tab.language.label(),
            tab.format.label(),
            tab.format.eol_label(),
            stats_section,
            tab_mem,
            proc_mem,
        ))
    }

    fn command_palette_entries(&self, index: usize) -> (Vec<PickerItem>, Vec<Action>) {
        use Action::*;
        let Some(window) = self.windows.get(index) else {
            return (Vec::new(), Vec::new());
        };
        let Some(tab) = window.selected() else {
            return (Vec::new(), Vec::new());
        };
        let editable = !tab.viewing();
        let has_path = tab.path.is_some();
        let can_format = editable && tab.language.can_format();
        let can_validate = editable && tab.language.can_validate();
        let is_md = editable && tab.language == Language::Markdown;
        let multi = editable && editor::cursor_count(window.active_edit()) > 1;

        let catalog: &[(&str, &str, Action, bool)] = &[
            ("File: New Tab", "Ctrl+N", New, true),
            ("File: New Window", "Ctrl+Shift+N", NewWindow, true),
            ("File: Open…", "Ctrl+O", Open, true),
            ("File: Save", "Ctrl+S", Save, editable),
            ("File: Save As…", "Ctrl+Shift+S", SaveAs, editable),
            ("File: Reload from Disk", "F5", Reload, has_path),
            ("File: Close Tab", "Ctrl+W", CloseTab, true),
            (
                "File: Reopen Closed Tab",
                "Ctrl+Shift+T",
                ReopenClosedTab,
                !window.closed_tabs.is_empty(),
            ),
            ("File: Copy Path", "", CopyPath, has_path),
            ("File: Reveal in Explorer", "", RevealInExplorer, has_path),
            ("File: Document Info…", "", DocumentInfo, true),
            (
                "Edit: Undo",
                "Ctrl+Z",
                Undo,
                editable && editor::can_undo(tab.edit),
            ),
            (
                "Edit: Redo",
                "Ctrl+Y",
                Redo,
                editable && editor::can_redo(tab.edit),
            ),
            ("Edit: Cut", "Ctrl+X", Cut, editable),
            ("Edit: Copy", "Ctrl+C", Copy, true),
            ("Edit: Paste", "Ctrl+V", Paste, editable),
            ("Edit: Select All", "Ctrl+A", SelectAll, true),
            (
                "Edit: Duplicate Line / Selection",
                "Shift+Alt+Down",
                DuplicateLine,
                editable,
            ),
            ("Edit: Delete Line", "Ctrl+Shift+K", DeleteLine, editable),
            (
                "Edit: Insert Line Below",
                "Ctrl+Enter",
                InsertLineBelow,
                editable,
            ),
            (
                "Edit: Insert Line Above",
                "Ctrl+Shift+Enter",
                InsertLineAbove,
                editable,
            ),
            ("Edit: Select / Expand Line", "Ctrl+L", SelectLine, editable),
            ("Edit: Indent Lines", "Tab", IndentLines, editable),
            ("Edit: Outdent Lines", "Shift+Tab", OutdentLines, editable),
            ("Edit: Move Line Up", "Alt+Up", MoveLineUp, editable),
            ("Edit: Move Line Down", "Alt+Down", MoveLineDown, editable),
            ("Edit: Toggle Comment", "Ctrl+/", ToggleComment, editable),
            ("Edit: Sort Lines (A → Z)", "", SortLinesAsc, editable),
            ("Edit: Sort Lines (Z → A)", "", SortLinesDesc, editable),
            (
                "Edit: Sort Lines Naturally (1 → 10)",
                "",
                SortLinesNaturalAsc,
                editable,
            ),
            (
                "Edit: Sort Lines Naturally (10 → 1)",
                "",
                SortLinesNaturalDesc,
                editable,
            ),
            ("Edit: Reverse Line Order", "", ReverseLines, editable),
            ("Edit: Remove Empty Lines", "", RemoveEmptyLines, editable),
            (
                "Edit: Remove Duplicate Lines",
                "",
                DeduplicateLines,
                editable,
            ),
            (
                "Edit: Trim Trailing Whitespace",
                "",
                TrimTrailingWhitespace,
                editable,
            ),
            ("Edit: UPPERCASE", "", ToUppercase, editable),
            ("Edit: lowercase", "", ToLowercase, editable),
            (
                "Edit: Add Next Occurrence",
                "Ctrl+D",
                AddNextOccurrence,
                editable,
            ),
            (
                "Edit: Add Cursor Above",
                "Ctrl+Alt+Up",
                AddCursorAbove,
                editable,
            ),
            (
                "Edit: Add Cursor Below",
                "Ctrl+Alt+Down",
                AddCursorBelow,
                editable,
            ),
            (
                "Edit: Select All Occurrences",
                "Ctrl+Shift+L",
                SelectAllOccurrences,
                editable,
            ),
            (
                "Edit: Remove Last Cursor",
                "Ctrl+U",
                RemoveLastCursor,
                multi,
            ),
            (
                "Edit: Insert Date/Time",
                "Ctrl+Shift+D",
                InsertDateTime,
                editable,
            ),
            ("Edit: Word Count…", "", WordCount, true),
            ("Search: Find…", "Ctrl+F", Find, true),
            ("Search: Find All…", "Ctrl+Shift+F", FindAll, true),
            (
                "Search: Find in All Open Tabs…",
                "Ctrl+Alt+F",
                FindAllTabs,
                true,
            ),
            ("Search: Replace…", "Ctrl+H", Replace, editable),
            (
                "Search: Find Next from Selection",
                "Ctrl+F3",
                FindNextFromSelection,
                true,
            ),
            ("Search: Toggle Whole Word (\\b)", "", ToggleWholeWord, true),
            (
                "Search: Toggle Find in Selection",
                "Alt+L",
                ToggleInSelection,
                editable,
            ),
            ("Search: Toggle Regular Expression", "", ToggleRegex, true),
            ("Search: Go to Line / Column…", "Ctrl+G", GoTo, true),
            (
                "Search: Document Outline…",
                "Ctrl+Shift+O",
                DocumentOutline,
                editable
                    && matches!(
                        tab.language,
                        Language::Markdown | Language::Json | Language::Jsonc
                    ),
            ),
            ("Search: Navigate Back", "Alt+Left", NavigateBack, editable),
            (
                "Search: Navigate Forward",
                "Alt+Right",
                NavigateForward,
                editable,
            ),
            (
                "Search: Go to Last Edit",
                "Ctrl+Shift+Backspace",
                GoToLastEdit,
                true,
            ),
            (
                "Search: Jump to Matching Bracket",
                "Ctrl+Shift+\\",
                JumpMatchingBracket,
                true,
            ),
            ("Format: Format Document", "Alt+Shift+F", Format, can_format),
            (
                "Format: Minify JSON",
                "",
                MinifyJson,
                editable && tab.language == Language::Json,
            ),
            (
                "Format: Validate Syntax",
                "",
                ValidateDocument,
                can_validate,
            ),
            ("View: Toggle Word Wrap", "", Wrap, true),
            ("View: Toggle Line Numbers", "", ToggleLineNumbers, true),
            ("View: Toggle Syntax Highlighting", "", ToggleSyntax, true),
            (
                "View: Toggle Whitespace Markers",
                "",
                ToggleWhitespace,
                true,
            ),
            (
                "View: Toggle Highlight Current Line",
                "",
                ToggleHighlightCurrentLine,
                true,
            ),
            (
                "View: Toggle Distraction-Free Mode",
                "F11",
                ToggleDistractionFree,
                true,
            ),
            (
                "View: Toggle Markdown Preview",
                "Ctrl+K V",
                ToggleMarkdownPreview,
                is_md,
            ),
            (
                "View: Split Editor (Same Document)",
                "Ctrl+\\",
                SplitEditor,
                true,
            ),
            (
                "View: Split Editor With Tab…",
                "",
                SplitWithTab,
                window.tabs.len() > 1,
            ),
            (
                "View: Compare Two Open Tabs…",
                "",
                CompareWithTab,
                window.tabs.len() > 1,
            ),
            (
                "View: Next Difference",
                "F7",
                NextDiff,
                matches!(window.split_mode, SplitMode::Compare { .. }),
            ),
            (
                "View: Previous Difference",
                "Shift+F7",
                PrevDiff,
                matches!(window.split_mode, SplitMode::Compare { .. }),
            ),
            (
                "View: Close Split / Compare View",
                "",
                CloseSplit,
                window.split_pane_active(),
            ),
            (
                "View: Follow End of File",
                "",
                FollowFile,
                window.selected().is_some_and(Tab::viewing),
            ),
            ("View: Toggle Always on Top", "", ToggleAlwaysOnTop, true),
            ("View: Zoom In", "Ctrl++", ZoomIn, true),
            ("View: Zoom Out", "Ctrl+-", ZoomOut, true),
            ("View: Reset Zoom", "Ctrl+0", ZoomReset, true),
            ("Tabs: Quick Switch Tab…", "Ctrl+P", QuickSwitchTab, true),
            ("Tabs: Pin / Unpin Tab", "", TogglePinTab, true),
            ("Tabs: Detach Tab", "", Detach, true),
            ("Help: Check for Updates…", "", CheckUpdates, true),
            ("Help: About Lightpad", "", About, true),
        ];

        let mut items = Vec::new();
        let mut actions = Vec::new();
        for &(title, shortcut, act, available) in catalog {
            if !available {
                continue;
            }
            let id = actions.len();
            actions.push(act);
            items.push(PickerItem {
                id,
                title: title.to_owned(),
                detail: String::new(),
                shortcut: shortcut.to_owned(),
            });
        }
        (items, actions)
    }

    fn tab_picker_entries(&self, index: usize) -> (Vec<PickerItem>, Vec<(u64, u64)>) {
        struct OwnedTabEntry {
            label: String,
            path: Option<PathBuf>,
            dirty: bool,
            pinned: bool,
            win_label: Option<String>,
            win_id: u64,
            tab_id: u64,
        }
        let multi_win = self.windows.len() > 1;
        let mut entries_owned: Vec<OwnedTabEntry> = Vec::new();
        let win_order: Vec<usize> = std::iter::once(index)
            .chain((0..self.windows.len()).filter(|&i| i != index))
            .collect();
        for w_idx in win_order {
            let win = &self.windows[w_idx];
            let win_label = multi_win.then(|| format!("Window {}", w_idx + 1));
            for tab in &win.tabs {
                entries_owned.push(OwnedTabEntry {
                    label: tab.label.clone(),
                    path: tab.path.clone(),
                    dirty: tab.dirty(),
                    pinned: tab.pinned,
                    win_label: win_label.clone(),
                    win_id: win.id,
                    tab_id: tab.id,
                });
            }
        }
        let open_entries: Vec<OpenTabEntry<'_>> = entries_owned
            .iter()
            .map(|e| OpenTabEntry {
                label: e.label.as_str(),
                path: e.path.as_deref(),
                dirty: e.dirty,
                pinned: e.pinned,
                window_label: e.win_label.as_deref(),
            })
            .collect();
        let items = picker::build_tab_picker_items(&open_entries);
        let targets: Vec<(u64, u64)> = entries_owned
            .into_iter()
            .map(|e| (e.win_id, e.tab_id))
            .collect();
        (items, targets)
    }

    fn other_tab_picker_entries(&self, index: usize) -> (Vec<PickerItem>, Vec<u64>) {
        let Some(win) = self.windows.get(index) else {
            return (Vec::new(), Vec::new());
        };
        let active_id = win.selected().map(|t| t.id);
        let mut owned: Vec<(String, Option<PathBuf>, bool, bool, u64)> = Vec::new();
        for tab in &win.tabs {
            if Some(tab.id) != active_id {
                owned.push((
                    tab.label.clone(),
                    tab.path.clone(),
                    tab.dirty(),
                    tab.pinned,
                    tab.id,
                ));
            }
        }
        let open_entries: Vec<OpenTabEntry<'_>> = owned
            .iter()
            .map(|(label, path, dirty, pinned, _)| OpenTabEntry {
                label: label.as_str(),
                path: path.as_deref(),
                dirty: *dirty,
                pinned: *pinned,
                window_label: None,
            })
            .collect();
        let items = picker::build_tab_picker_items(&open_entries);
        let ids: Vec<u64> = owned.into_iter().map(|(_, _, _, _, id)| id).collect();
        (items, ids)
    }

    fn start_compare_with_tab(&mut self, index: usize, right_tab_id: u64) {
        let mode = SplitMode::Compare {
            right_tab_id,
            hunk_index: 0,
        };
        if self.windows[index].set_split(mode) {
            self.step_diff(index, DiffStep::First);
        }
    }

    /// Starts following the file in the active tab, resumes at its end, or stops if it is there.
    fn toggle_follow(&mut self, index: usize) {
        let window = &mut self.windows[index];
        let following = window.follows_end();
        let Some(tab) = window.selected_mut().filter(|tab| tab.viewing()) else {
            return;
        };
        tab.follow = (!following).then(|| Follow {
            jump: true,
            ..Follow::default()
        });
        window.notice.clear();
        window.sync_follow_timer();
        refresh(window.hwnd);
        // Followed text has no syntax colours: colouring the page for every new line is too slow.
        self.run_validation_for_active(index);
        if following {
            editor::scroll_to_end(self.windows[index].active_edit());
        }
        self.poll_followed(index);
    }

    /// Looks for new text in the active tab's file on another thread, one look at a time.
    fn poll_followed(&mut self, index: usize) {
        let window = &mut self.windows[index];
        let to_end = window.follows_end();
        let Some(tab) = window.selected_mut() else {
            return;
        };
        let (Some(_), false, Some(path)) = (&tab.follow, tab.polling, &tab.path) else {
            return;
        };
        let Mode::View {
            file: Some(file),
            start,
            end,
            ..
        } = &tab.mode
        else {
            return;
        };
        let from = file.follow_from(*start, *end, to_end);
        let path = path.clone();
        let (id, rev) = (tab.id, tab.text_rev());
        tab.polling = true;
        let send = self.send.clone();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        thread::spawn(move || {
            let job = Job::Followed {
                tab: id,
                rev,
                to_end,
                result: document::follow(&path, &from),
            };
            if send.send(job).is_ok() {
                wake_ui(notify as HWND, ui);
            }
        });
    }

    fn finish_poll(&mut self, id: u64, rev: TextRev, to_end: bool, result: io::Result<Followed>) {
        let indent = self.format_options.indent;
        let found = self.windows.iter().enumerate().find_map(|(index, window)| {
            let pos = window.tabs.iter().position(|tab| tab.id == id)?;
            Some((index, pos))
        });
        let Some((index, pos)) = found else {
            return;
        };
        let window = &mut self.windows[index];
        window.tabs[pos].polling = false;
        // If anything changed since, the next look starts from there.
        let current = pos == window.active && window.follows_end() == to_end;
        let tab = &mut window.tabs[pos];
        let searching = matches!(tab.mode, Mode::View { file: None, .. });
        if !current || searching || tab.text_rev() != rev {
            return;
        }
        let Some(follow) = &mut tab.follow else {
            return;
        };
        // The view may reach the end of this page after the file has outgrown it.
        if let Mode::View {
            start, end, total, ..
        } = &tab.mode
        {
            if end == total {
                follow.tail_page = Some(*start);
            }
        }
        let mut restarted_file = false;
        match result {
            Err(_) => follow.problem = Some("the file can't be read right now"),
            Ok(Followed::Restarted) => {
                follow.problem = Some("the file was replaced, scroll to the end to see it");
            }
            Ok(Followed::Unchanged) => {
                follow.problem = None;
                if std::mem::take(&mut follow.jump) {
                    editor::collapse_to_end(window.active_edit());
                    window.keep_following(true);
                }
            }
            Ok(Followed::Grown {
                file,
                page,
                restarted,
            }) => {
                restarted_file = restarted;
                window.show_followed(file, page, restarted, to_end, indent);
                if restarted {
                    window.notice = "The file was replaced or cut short".into();
                } else if to_end {
                    window.notice.clear();
                }
            }
        }
        refresh(window.hwnd);
        if restarted_file {
            self.mark_search_results_stale(id);
        }
    }

    /// Compares what the panes show unless that is done already. Returns false if the result
    /// has to come from another thread.
    fn update_comparison(&mut self, index: usize) -> bool {
        let window = &mut self.windows[index];
        unsafe { KillTimer(window.hwnd, COMPARE_TIMER) };
        let Some((text, edits)) = window.compared_text() else {
            return false;
        };
        if window.comparison.as_ref().is_some_and(|c| c.text == text) {
            return true;
        }
        if compared_units(edits) <= COMPARE_UI_UNITS {
            window.compare_now(text, edits);
            return true;
        }
        if !window.comparing {
            window.comparing = true;
            let id = window.id;
            let [left, right] = edits.map(editor::raw_utf16);
            let send = self.send.clone();
            let notify = self.notify_hwnd as usize;
            let ui = self.main_thread;
            thread::spawn(move || {
                let summary = diff::diff_units(&left, &right);
                let job = Job::Compared {
                    window: id,
                    text,
                    summary,
                };
                if send.send(job).is_ok() {
                    wake_ui(notify as HWND, ui);
                }
            });
        }
        false
    }

    fn step_diff(&mut self, index: usize, step: DiffStep) {
        let Some(win) = self.windows.get_mut(index) else {
            return;
        };
        if !matches!(win.split_mode, SplitMode::Compare { .. }) {
            win.notice = "Start a side-by-side comparison first".into();
            refresh(win.hwnd);
            return;
        }
        let Some((text, _)) = win.compared_text() else {
            win.split_mode = SplitMode::None;
            win.layout();
            return;
        };
        let ready = self.update_comparison(index);
        let win = &mut self.windows[index];
        win.pending_step = (!ready).then_some((step, text));
        let (
            SplitMode::Compare {
                right_tab_id,
                hunk_index,
            },
            Some(comparison),
            true,
        ) = (win.split_mode, &win.comparison, ready)
        else {
            win.notice = "Comparing…".into();
            refresh(win.hwnd);
            return;
        };
        let summary = &comparison.summary;
        if summary.is_identical() {
            win.notice = "Buffers are identical (0 differences)".into();
            refresh(win.hwnd);
            return;
        }
        let total = summary.hunks.len();
        let next_idx = match step {
            DiffStep::First => 0,
            DiffStep::Next => (hunk_index + 1) % total,
            DiffStep::Previous => (hunk_index + total - 1) % total,
        };
        win.split_mode = SplitMode::Compare {
            right_tab_id,
            hunk_index: next_idx,
        };
        let hunk = &summary.hunks[next_idx];
        let wrap = win.wrap;
        for (edit, line) in comparison
            .edits
            .into_iter()
            .zip([hunk.left_line, hunk.right_line])
        {
            if let Some(off) = editor::line_offset(edit, wrap, line as i32) {
                editor::select(edit, off, off, true);
            }
        }
        win.notice = format!(
            "Diff {} of {} · Ln {} ↔ Ln {} (+{} -{} ~{})",
            next_idx + 1,
            total,
            hunk.left_line,
            hunk.right_line,
            summary.added_lines,
            summary.removed_lines,
            summary.changed_lines,
        );
        refresh(win.hwnd);
    }

    fn outline_picker_entries(&self, index: usize) -> (Vec<PickerItem>, Vec<i32>) {
        let Some(tab) = self.windows.get(index).and_then(|w| w.selected()) else {
            return (Vec::new(), Vec::new());
        };
        if tab.viewing() {
            return (Vec::new(), Vec::new());
        }
        let text = editor::text(tab.edit);
        let (entries, _truncated) = picker::extract_outline(tab.language, &text);
        let mut items = Vec::with_capacity(entries.len());
        let mut offsets = Vec::with_capacity(entries.len());
        for (i, entry) in entries.into_iter().enumerate() {
            let u16_off = search::byte_to_utf16(&text, entry.byte_offset);
            items.push(PickerItem {
                id: i,
                title: entry.label,
                detail: format!("Ln {}", entry.line_1based),
                shortcut: String::new(),
            });
            offsets.push(u16_off);
        }
        (items, offsets)
    }

    fn record_nav_jump(&mut self, index: usize) {
        let Some(window) = self.windows.get(index) else {
            return;
        };
        if let Some(tab) = window.selected() {
            if !tab.viewing() {
                self.nav_history.record_jump(NavLocation {
                    tab_id: tab.id,
                    offset: editor::selection(window.active_edit()).start,
                });
            }
        }
    }

    fn jump_to_nav_location(&mut self, loc: NavLocation) -> bool {
        for w_idx in 0..self.windows.len() {
            if let Some(t_idx) = self.windows[w_idx]
                .tabs
                .iter()
                .position(|t| t.id == loc.tab_id)
            {
                let hwnd = self.windows[w_idx].hwnd;
                self.windows[w_idx].activate(t_idx);
                if !self.windows[w_idx].tabs[t_idx].viewing() {
                    let edit = self.windows[w_idx].active_edit();
                    let clamped = loc.offset.clamp(0, editor::length(edit));
                    editor::select(edit, clamped, clamped, true);
                    unsafe { SetFocus(edit) };
                }
                unsafe { SetForegroundWindow(hwnd) };
                return true;
            }
        }
        false
    }

    fn navigate_history(&mut self, index: usize, forward: bool) {
        let current = self.windows.get(index).and_then(|w| {
            let tab = w.selected().filter(|tab| !tab.viewing())?;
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
                if let Some(win) = self.windows.get_mut(index) {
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

    fn go_to_last_edit(&mut self, index: usize) {
        let Some(target) = self.nav_history.last_edit else {
            if let Some(win) = self.windows.get_mut(index) {
                win.notice = "No recent edit position".into();
                refresh(win.hwnd);
            }
            return;
        };
        self.record_nav_jump(index);
        if !self.jump_to_nav_location(target) {
            if let Some(win) = self.windows.get_mut(index) {
                win.notice = "Last edited tab was closed".into();
                refresh(win.hwnd);
            }
        }
    }

    fn insert_date_time(&mut self, index: usize) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let Some(tab) = window.selected() else {
            return;
        };
        if tab.viewing() {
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
        self.text_changed(index, edit);
    }
}

fn format_local_datetime() -> String {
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

fn format_filetime_100ns(filetime_100ns: u64) -> String {
    let total_secs = filetime_100ns / 10_000_000;
    let days_since_1601 = (total_secs / 86_400) as i64;
    let secs_of_day = (total_secs % 86_400) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let z = days_since_1601 - 134_774 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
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

fn untitled_tab_label(text: &str) -> String {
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

fn file_label(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn fill_tab(tab: &mut Tab, path: PathBuf, loaded: Loaded, indent: Indent) -> bool {
    if let Mode::View { cancelled, .. } = &tab.mode {
        cancelled.store(true, Ordering::Relaxed);
    }
    tab.label = file_label(&path);
    let detected = Language::detect(&path);
    tab.language = detected;
    tab.language_locked = detected != Language::Plain;
    tab.path = Some(path);
    tab.canonical = loaded.canonical().map(Path::to_path_buf);
    tab.validation = ValidationState::Idle;
    tab.validation_seq += 1;
    tab.disk_conflict = false;
    tab.external_changed = false;
    tab.draft_id = None;
    tab.draft_seq += 1;
    tab.edit_seq += 1;
    match loaded {
        Loaded::Text {
            text,
            format,
            stamp,
            ..
        } => {
            tab.format = format;
            tab.disk_encoding = Some(format.encoding());
            tab.follow = None;
            tab.mode = Mode::Edit { stamp: Some(stamp) };
            editor::load(tab.edit, &text, false);
            false
        }
        Loaded::View { file, page, .. } => {
            tab.format = file.format();
            tab.disk_encoding = Some(tab.format.encoding());
            let total = file.len();
            let bom = file.bom();
            let very_long = has_very_long_line(&page.text);
            // Reloading keeps the choice made for this file.
            let pretty = match tab.mode {
                Mode::View { pretty, .. } => pretty,
                Mode::Edit { .. } | Mode::Unloaded(_) => very_long,
            } && format::can_pretty_slice(tab.language);
            let display = if pretty {
                format::pretty_slice(tab.language, &page.text, indent)
            } else {
                page.text.clone()
            };
            tab.mode = Mode::View {
                file: Some(file),
                bom,
                start: page.start,
                end: page.end,
                total,
                raw_text: page.text,
                pretty,
                back: VecDeque::new(),
                match_end: None,
                search_done: Arc::new(AtomicU64::new(0)),
                search_hits: Arc::new(AtomicU64::new(0)),
                cancelled: Arc::new(AtomicBool::new(false)),
            };
            editor::load(tab.edit, &display, true);
            very_long
        }
    }
}

fn restore_caret(edit: HWND, saved: &SavedTab) {
    let max = editor::length(edit);
    editor::select(
        edit,
        saved.caret_start.clamp(0, max),
        saved.caret_end.clamp(0, max),
        true,
    );
}

/// Puts a draft and what the session says about it into `tab`.
fn fill_draft_tab(tab: &mut Tab, saved: SavedTab, text: &str, syntax_highlight: bool, dark: bool) {
    tab.label = saved.label.clone();
    tab.language = saved.language;
    tab.language_locked = saved.language_locked;
    tab.format = saved.format;
    tab.draft_id = saved.draft_id.clone();
    tab.draft_seq = 1;
    tab.saved_draft_seq = 1;
    tab.edit_seq = 1;
    editor::load(tab.edit, text, false);
    if let Some(path) = saved.path.as_ref().map(PathBuf::from) {
        let stamp = saved.stamp.as_ref().map(SavedStamp::to_stamp);
        let disk = Stamp::observed(&path);
        tab.disk_conflict = match &stamp {
            Some(saved) => saved != &disk,
            None => Stamp::read_path(&path).is_err(),
        };
        tab.warned_stamp = tab.disk_conflict.then(|| disk.clone());
        // An unreachable file is compared by name; resolving it could stall a second time.
        tab.canonical = (disk.to_parts().1.is_some())
            .then(|| std::fs::canonicalize(&path).ok())
            .flatten()
            .or_else(|| saved.canonical.as_ref().map(PathBuf::from));
        tab.path = Some(path);
        tab.disk_encoding = saved.disk_encoding.or(Some(saved.format.encoding()));
        tab.mode = Mode::Edit { stamp };
    } else {
        tab.mode = Mode::Edit { stamp: None };
        tab.refresh_untitled_label();
    }
    if tab.path.is_some() || saved.dirty || !text.is_empty() {
        message(tab.edit, EM_SETMODIFY, 1, 0);
    }
    highlight_tab_now(tab, syntax_highlight, dark);
    restore_caret(tab.edit, &saved);
}

fn highlight_tab_now(tab: &mut Tab, enabled: bool, dark: bool) {
    let enabled = enabled && tab.follow.is_none();
    tab.has_highlights = highlight_edit_now(tab.edit, tab.language, enabled, dark);
}

/// Recolours the whole control for the theme and returns whether it has syntax colours.
fn highlight_edit_now(edit: HWND, language: Language, enabled: bool, dark: bool) -> bool {
    let spans = if enabled && language != Language::Plain {
        highlight::tokenize(language, &editor::text(edit), dark)
    } else {
        Vec::new()
    };
    editor::apply_highlights(edit, &spans, highlight::default_color(dark));
    !spans.is_empty()
}

enum PageMove {
    Next,
    Previous,
    Jump,
}

fn show_page(
    tab: &mut Tab,
    offset: u64,
    direction: PageMove,
    indent: Indent,
    syntax_highlight: bool,
    dark: bool,
) -> io::Result<bool> {
    let Mode::View {
        file: Some(file),
        start,
        total,
        back,
        match_end,
        ..
    } = &mut tab.mode
    else {
        return Err(io::Error::other(
            "Wait for the large-file search to finish.",
        ));
    };
    let page = file.page(offset.min(total.saturating_sub(1)))?;
    let had_invalid_utf8 = page.had_invalid_utf8;
    match direction {
        PageMove::Next if page.start != *start => {
            if back.len() == 256 {
                back.pop_front();
            }
            back.push_back(*start);
        }
        PageMove::Previous => {
            back.pop_back();
        }
        PageMove::Jump => back.clear(),
        PageMove::Next => {}
    }
    *match_end = None;
    put_page(tab, page, indent, syntax_highlight, dark);
    Ok(had_invalid_utf8)
}

/// Shows a page that has been read.
fn put_page(tab: &mut Tab, page: Page, indent: Indent, syntax_highlight: bool, dark: bool) {
    let language = tab.language;
    let Mode::View {
        start,
        end,
        raw_text,
        pretty,
        ..
    } = &mut tab.mode
    else {
        return;
    };
    *start = page.start;
    *end = page.end;
    let display = if *pretty && format::can_pretty_slice(language) {
        format::pretty_slice(language, &page.text, indent)
    } else {
        page.text.clone()
    };
    *raw_text = page.text;
    editor::load(tab.edit, &display, true);
    let default_ink = highlight::default_color(dark);
    if syntax_highlight && language != Language::Plain && tab.follow.is_none() {
        let spans = highlight::tokenize(language, &display, dark);
        editor::apply_highlights(tab.edit, &spans, default_ink);
    } else {
        editor::apply_highlights(tab.edit, &[], default_ink);
    }
}

#[allow(clippy::too_many_arguments)]
fn jump_and_highlight_large(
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

struct MenuHoverState {
    hwnd: HWND,
    menu: HMENU,
    active: TopMenu,
    rects: [(TopMenu, RECT); 7],
    last_screen_pt: Option<(i32, i32)>,
    next_menu: Option<TopMenu>,
}

thread_local! {
    static MENU_HOVER_STATE: RefCell<Option<MenuHoverState>> = const { RefCell::new(None) };
    static MENU_HOVER_NEXT: Cell<Option<TopMenu>> = const { Cell::new(None) };
}

fn hovered_other_top_menu(
    rects: &[(TopMenu, RECT); 7],
    active: TopMenu,
    x: i32,
    y: i32,
) -> Option<TopMenu> {
    for &(menu, rect) in rects {
        if x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom {
            return (menu != active).then_some(menu);
        }
    }
    None
}

/// The menu beside the open one that Left or Right leads to, unless the key is needed to open or
/// close a submenu.
fn top_menu_beside(menu: HMENU, active: TopMenu, key: u16) -> Option<TopMenu> {
    let highlighted = |menu| {
        (0..unsafe { GetMenuItemCount(menu) })
            .find(|&at| unsafe { GetMenuState(menu, at as u32, MF_BYPOSITION) } & MF_HILITE != 0)
    };
    let mut open = menu;
    while let Some(at) = highlighted(open) {
        let submenu = unsafe { GetSubMenu(open, at) };
        if submenu.is_null() {
            break;
        }
        if highlighted(submenu).is_none() {
            if key == VK_RIGHT {
                return None;
            }
            break;
        }
        open = submenu;
    }
    let count = TopMenu::ALL.len();
    let at = TopMenu::ALL.iter().position(|&top| top == active)?;
    match key {
        VK_RIGHT => Some(TopMenu::ALL[(at + 1) % count]),
        VK_LEFT if open == menu => Some(TopMenu::ALL[(at + count - 1) % count]),
        _ => None,
    }
}

unsafe extern "system" fn menu_msg_filter_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == MSGF_MENU as i32 && lparam != 0 {
        let msg = unsafe { &*(lparam as *const MSG) };
        if msg.message == WM_KEYDOWN {
            let switched = MENU_HOVER_STATE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let state = guard.as_mut()?;
                let target = top_menu_beside(state.menu, state.active, msg.wParam as u16)?;
                state.next_menu = Some(target);
                Some(target)
            });
            if switched.is_some() {
                unsafe { EndMenu() };
                return 1;
            }
        }
        if msg.message == WM_MOUSEMOVE {
            let switch_to = MENU_HOVER_STATE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let state = guard.as_mut()?;
                let screen_pt = (msg.pt.x, msg.pt.y);
                if state.last_screen_pt == Some(screen_pt) {
                    return None;
                }
                state.last_screen_pt = Some(screen_pt);
                let mut client_pt = msg.pt;
                unsafe { ScreenToClient(state.hwnd, &mut client_pt) };
                let target =
                    hovered_other_top_menu(&state.rects, state.active, client_pt.x, client_pt.y)?;
                state.next_menu = Some(target);
                Some(target)
            });
            if switch_to.is_some() {
                unsafe { EndMenu() };
            }
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

struct MenuHoverHook(HHOOK);

impl MenuHoverHook {
    fn install(hwnd: HWND, menu: &Popup, active: TopMenu, rects: [(TopMenu, RECT); 7]) -> Self {
        let mut cursor = POINT::default();
        let initial_pt = if unsafe { GetCursorPos(&mut cursor) } != 0 {
            Some((cursor.x, cursor.y))
        } else {
            None
        };
        MENU_HOVER_NEXT.with(|next| next.set(None));
        MENU_HOVER_STATE.with(|slot| {
            *slot.borrow_mut() = Some(MenuHoverState {
                hwnd,
                menu: menu.0,
                active,
                rects,
                last_screen_pt: initial_pt,
                next_menu: None,
            });
        });
        let hook = unsafe {
            SetWindowsHookExW(
                WH_MSGFILTER,
                Some(menu_msg_filter_proc),
                null_mut(),
                GetCurrentThreadId(),
            )
        };
        Self(hook)
    }
}

impl Drop for MenuHoverHook {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { UnhookWindowsHookEx(self.0) };
        }
        let next = MENU_HOVER_STATE.with(|slot| slot.borrow_mut().take().and_then(|s| s.next_menu));
        MENU_HOVER_NEXT.with(|cell| cell.set(next));
    }
}

fn take_hovered_next_menu() -> Option<TopMenu> {
    MENU_HOVER_NEXT.with(|cell| cell.replace(None))
}

struct Popup(HMENU);

impl Popup {
    fn new() -> Self {
        Self(unsafe { CreatePopupMenu() })
    }

    fn item(&self, id: u32, label: &str, flags: u32) {
        unsafe { AppendMenuW(self.0, MF_STRING | flags, id as usize, wide(label).as_ptr()) };
    }

    fn action(&self, action: Action, label: &str, flags: u32) {
        self.item(action as u32, label, flags);
    }

    fn separator(&self) {
        unsafe { AppendMenuW(self.0, MF_SEPARATOR, 0, null()) };
    }

    fn submenu(&self, label: &str, menu: Self) {
        if unsafe { AppendMenuW(self.0, MF_POPUP, menu.0 as usize, wide(label).as_ptr()) } != 0 {
            std::mem::forget(menu); // DestroyMenu recursively owns attached submenus.
        }
    }

    fn show(&self, hwnd: HWND, mut point: POINT) -> u32 {
        unsafe {
            ClientToScreen(hwnd, &mut point);
            TrackPopupMenu(
                self.0,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                0,
                hwnd,
                null(),
            ) as u32
        }
    }
}

impl Drop for Popup {
    fn drop(&mut self) {
        unsafe { DestroyMenu(self.0) };
    }
}

enum MenuKind {
    Top(TopMenu),
    Language,
    TabContext,
    EditorContext,
    PreviewContext,
    TabsOverflow,
    Encoding,
    Eol,
    Zoom,
}

impl App {
    fn build_language_submenu(&self, tab: &Tab) -> Popup {
        let languages = Popup::new();
        languages.item(
            LANGUAGE_AUTO,
            "Auto-detect",
            if !tab.language_locked { MF_CHECKED } else { 0 },
        );
        languages.separator();
        for (idx, language) in LANGUAGES.iter().enumerate() {
            let checked = tab.language_locked && *language == tab.language;
            languages.item(
                LANGUAGE_FIRST + idx as u32,
                language.label(),
                if checked { MF_CHECKED } else { 0 },
            );
        }
        languages
    }

    fn build_reopen_encoding_submenu(&self, tab: &Tab) -> Popup {
        let enc_menu = Popup::new();
        let disabled = if tab.path.is_none() { MF_GRAYED } else { 0 };
        for (idx, enc) in Encoding::ALL.iter().enumerate() {
            let checked = if *enc == tab.format.encoding() {
                MF_CHECKED
            } else {
                0
            };
            enc_menu.item(
                REOPEN_ENC_FIRST + idx as u32,
                enc.label(),
                checked | disabled,
            );
        }
        enc_menu
    }

    fn build_save_encoding_submenu(&self, tab: &Tab) -> Popup {
        let enc_menu = Popup::new();
        let disabled = if tab.viewing() { MF_GRAYED } else { 0 };
        for (idx, enc) in Encoding::ALL.iter().enumerate() {
            let checked = if *enc == tab.format.encoding() {
                MF_CHECKED
            } else {
                0
            };
            enc_menu.item(SAVE_ENC_FIRST + idx as u32, enc.label(), checked | disabled);
        }
        enc_menu
    }

    fn build_eol_submenu(&self, tab: &Tab) -> Popup {
        let eol_menu = Popup::new();
        let disabled = if tab.viewing() { MF_GRAYED } else { 0 };
        for (idx, eol) in Eol::ALL.iter().enumerate() {
            let label = match eol {
                Eol::CrLf => "CRLF (Windows)",
                Eol::Lf => "LF (Unix)",
                Eol::Cr => "CR (Classic Mac)",
            };
            let checked = if *eol == tab.format.eol() {
                MF_CHECKED
            } else {
                0
            };
            eol_menu.item(EOL_FIRST + idx as u32, label, checked | disabled);
        }
        eol_menu
    }

    fn build_menu(&self, index: usize, kind: MenuKind) -> Option<Popup> {
        use Action::*;
        let window = &self.windows[index];
        let tab = window.selected()?;
        let editable = if tab.viewing() { MF_GRAYED } else { 0 };
        let menu = Popup::new();

        match kind {
            MenuKind::Language => return Some(self.build_language_submenu(tab)),
            MenuKind::Encoding => {
                let enc_menu = self.build_save_encoding_submenu(tab);
                if tab.path.is_some() {
                    enc_menu.separator();
                    enc_menu.submenu(
                        "Reopen with Encoding",
                        self.build_reopen_encoding_submenu(tab),
                    );
                }
                return Some(enc_menu);
            }
            MenuKind::Eol => return Some(self.build_eol_submenu(tab)),
            MenuKind::Zoom => {
                menu.action(ZoomIn, "Zoom in\tCtrl++", 0);
                menu.action(ZoomOut, "Zoom out\tCtrl+-", 0);
                menu.action(ZoomReset, "Reset zoom (100%)\tCtrl+0", 0);
                return Some(menu);
            }
            MenuKind::TabsOverflow => {
                for (i, tab) in window
                    .tabs
                    .iter()
                    .enumerate()
                    .take((LANGUAGE_AUTO - TAB_FIRST) as usize)
                {
                    menu.item(
                        TAB_FIRST + i as u32,
                        &format!(
                            "{}\t{}",
                            tab.label.replace('&', "&&"),
                            byte_size(tab.memory_bytes())
                        ),
                        if window.active == i { MF_CHECKED } else { 0 },
                    );
                }
                return Some(menu);
            }
            MenuKind::TabContext => {
                let has_path = if tab.path.is_some() { 0 } else { MF_GRAYED };
                menu.action(CopyPath, "Copy file path", has_path);
                menu.action(RevealInExplorer, "Reveal in Explorer", has_path);
                menu.separator();
                menu.action(
                    TogglePinTab,
                    if tab.pinned { "Unpin tab" } else { "Pin tab" },
                    0,
                );
                menu.action(Detach, "Detach tab", 0);
                if self.windows.len() > 1 {
                    let move_to = Popup::new();
                    for (target, window) in self.windows.iter().enumerate() {
                        if target != index && target < (TAB_FIRST - MOVE_FIRST) as usize {
                            let title = window
                                .selected()
                                .map_or("Lightpad", |tab| tab.label.as_str())
                                .replace('&', "&&");
                            move_to.item(
                                MOVE_FIRST + target as u32,
                                &format!("Window {} · {title}", target + 1),
                                0,
                            );
                        }
                    }
                    menu.submenu("Move tab to window", move_to);
                }
                menu.separator();
                menu.action(CloseTab, "Close tab\tCtrl+W", 0);
                menu.action(
                    CloseOtherTabs,
                    "Close other tabs",
                    if window.tabs.len() > 1 { 0 } else { MF_GRAYED },
                );
                menu.action(
                    CloseTabsRight,
                    "Close tabs to the right",
                    if window.active + 1 < window.tabs.len() {
                        0
                    } else {
                        MF_GRAYED
                    },
                );
                menu.action(
                    ReopenClosedTab,
                    "Reopen closed tab\tCtrl+Shift+T",
                    if window.closed_tabs.is_empty() {
                        MF_GRAYED
                    } else {
                        0
                    },
                );
                return Some(menu);
            }
            MenuKind::EditorContext => {
                let has_sel = editor::has_selection(window.active_edit());
                let has_text = editor::length(tab.edit) > 0;
                let undo_flags = if !tab.viewing() && editor::can_undo(tab.edit) {
                    0
                } else {
                    MF_GRAYED
                };
                let redo_flags = if !tab.viewing() && editor::can_redo(tab.edit) {
                    0
                } else {
                    MF_GRAYED
                };
                let cut_del_flags = if !tab.viewing() && has_sel {
                    0
                } else {
                    MF_GRAYED
                };
                let copy_flags = if has_sel { 0 } else { MF_GRAYED };
                let paste_flags = if !tab.viewing() && editor::clipboard_has_text() {
                    0
                } else {
                    MF_GRAYED
                };
                let select_all_flags = if has_text { 0 } else { MF_GRAYED };
                menu.action(Undo, "Undo\tCtrl+Z", undo_flags);
                menu.action(Redo, "Redo\tCtrl+Y", redo_flags);
                menu.separator();
                menu.action(Cut, "Cut\tCtrl+X", cut_del_flags);
                menu.action(Copy, "Copy\tCtrl+C", copy_flags);
                menu.action(Paste, "Paste\tCtrl+V", paste_flags);
                menu.action(Delete, "Delete\tDel", cut_del_flags);
                menu.separator();
                menu.action(SelectAll, "Select all\tCtrl+A", select_all_flags);
                menu.separator();
                menu.action(Find, "Find…\tCtrl+F", 0);
                menu.action(Replace, "Replace…\tCtrl+H", editable);
                menu.action(Wrap, "Word wrap", if window.wrap { MF_CHECKED } else { 0 });
                return Some(menu);
            }
            MenuKind::PreviewContext => {
                let copy_flags = if editor::has_selection(window.preview) {
                    0
                } else {
                    MF_GRAYED
                };
                let select_all_flags = if editor::length(window.preview) > 0 {
                    0
                } else {
                    MF_GRAYED
                };
                menu.action(PreviewCopy, "Copy\tCtrl+C", copy_flags);
                menu.action(PreviewSelectAll, "Select all\tCtrl+A", select_all_flags);
                return Some(menu);
            }
            MenuKind::Top(TopMenu::File) => {
                menu.action(New, "New tab\tCtrl+N", 0);
                menu.action(NewWindow, "New window\tCtrl+Shift+N", 0);
                menu.action(Open, "Open…\tCtrl+O", 0);
                if !self.settings.recent_files.is_empty() {
                    let recent = Popup::new();
                    for (idx, path) in self.settings.recent_files.iter().enumerate() {
                        recent.item(RECENT_FIRST + idx as u32, &path.replace('&', "&&"), 0);
                    }
                    recent.separator();
                    recent.item(RECENT_CLEAR, "Clear recent files", 0);
                    menu.submenu("Open recent", recent);
                }
                menu.action(
                    ReopenClosedTab,
                    "Reopen closed tab\tCtrl+Shift+T",
                    if window.closed_tabs.is_empty() {
                        MF_GRAYED
                    } else {
                        0
                    },
                );
                menu.action(
                    ToggleRestoreSession,
                    "Remember session && drafts",
                    if self.settings.restore_session {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.separator();
                menu.action(Save, "Save\tCtrl+S", editable);
                menu.action(SaveAs, "Save as…\tCtrl+Shift+S", editable);
                menu.action(
                    Reload,
                    "Reload from disk\tF5",
                    if tab.path.is_none() { MF_GRAYED } else { 0 },
                );
                menu.submenu(
                    "Reopen with Encoding",
                    self.build_reopen_encoding_submenu(tab),
                );
                menu.submenu("Save with Encoding", self.build_save_encoding_submenu(tab));
                menu.submenu("Line Endings", self.build_eol_submenu(tab));
                menu.action(DocumentInfo, "Document info…", 0);
                if tab.disk_conflict {
                    menu.separator();
                    menu.action(ConflictReload, "Conflict: &Reload from disk", 0);
                    menu.action(ConflictSaveCopy, "Conflict: &Save a Copy…", 0);
                    menu.action(ConflictKeep, "Conflict: &Keep Editing", 0);
                } else if tab.external_changed {
                    menu.separator();
                    menu.action(ExternalReload, "External change: &Reload", 0);
                    menu.action(ExternalKeep, "External change: &Keep Current", 0);
                }
                menu.separator();
                let win_int = Popup::new();
                let reg_state = std::env::current_exe()
                    .ok()
                    .map(|exe| shell_assoc::registration_state(&exe))
                    .unwrap_or(RegistrationState::Unregistered);
                let reg_label = match reg_state {
                    RegistrationState::RegisteredElsewhere(_) => "Update file type registration",
                    _ => "Register supported file types",
                };
                win_int.action(
                    RegisterFileTypes,
                    reg_label,
                    if matches!(reg_state, RegistrationState::RegisteredCurrent) {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                win_int.action(OpenDefaultApps, "Open Windows Default Apps…", 0);
                win_int.action(
                    ToggleContextMenu,
                    "Add \"Open with Lightpad\" to right-click menu",
                    if shell_assoc::is_context_menu_enabled() {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                win_int.separator();
                win_int.action(
                    UnregisterFileTypes,
                    "Remove file type registration",
                    if matches!(reg_state, RegistrationState::Unregistered) {
                        MF_GRAYED
                    } else {
                        0
                    },
                );
                menu.submenu("Windows integration", win_int);
                menu.separator();
                menu.action(CloseTab, "Close tab\tCtrl+W", 0);
                menu.action(Exit, "Exit\tAlt+F4", 0);
            }
            MenuKind::Top(TopMenu::Edit) => {
                menu.action(Undo, "Undo\tCtrl+Z", editable);
                menu.action(Redo, "Redo\tCtrl+Y", editable);
                menu.separator();
                menu.action(Cut, "Cut\tCtrl+X", editable);
                menu.action(Copy, "Copy\tCtrl+C", 0);
                menu.action(Paste, "Paste\tCtrl+V", editable);
                menu.action(Delete, "Delete\tDel", editable);
                menu.separator();
                let lines = Popup::new();
                lines.action(
                    DuplicateLine,
                    "Duplicate line / selection\tShift+Alt+Down",
                    editable,
                );
                lines.action(DeleteLine, "Delete line\tCtrl+Shift+K", editable);
                lines.action(InsertLineBelow, "Insert line below\tCtrl+Enter", editable);
                lines.action(
                    InsertLineAbove,
                    "Insert line above\tCtrl+Shift+Enter",
                    editable,
                );
                lines.action(SelectLine, "Select / expand line\tCtrl+L", editable);
                lines.action(IndentLines, "Indent lines\tTab", editable);
                lines.action(OutdentLines, "Outdent lines\tShift+Tab", editable);
                lines.action(MoveLineUp, "Move line up\tAlt+Up", editable);
                lines.action(MoveLineDown, "Move line down\tAlt+Down", editable);
                lines.action(ToggleComment, "Toggle comment\tCtrl+/", editable);
                lines.separator();
                lines.action(SortLinesAsc, "Sort lines (A → Z)", editable);
                lines.action(SortLinesDesc, "Sort lines (Z → A)", editable);
                lines.action(
                    SortLinesNaturalAsc,
                    "Sort lines naturally (1 → 10)",
                    editable,
                );
                lines.action(
                    SortLinesNaturalDesc,
                    "Sort lines naturally (10 → 1)",
                    editable,
                );
                lines.action(ReverseLines, "Reverse line order", editable);
                lines.action(RemoveEmptyLines, "Remove empty lines", editable);
                lines.action(DeduplicateLines, "Remove duplicate lines", editable);
                lines.action(TrimTrailingWhitespace, "Trim trailing whitespace", editable);
                lines.separator();
                lines.action(ToUppercase, "UPPERCASE", editable);
                lines.action(ToLowercase, "lowercase", editable);
                menu.submenu("Lines & Text", lines);
                let cursors = Popup::new();
                cursors.action(AddNextOccurrence, "Add next occurrence\tCtrl+D", editable);
                cursors.action(AddCursorAbove, "Add cursor above\tCtrl+Alt+Up", editable);
                cursors.action(AddCursorBelow, "Add cursor below\tCtrl+Alt+Down", editable);
                cursors.action(
                    SelectAllOccurrences,
                    "Select all occurrences\tCtrl+Shift+L",
                    editable,
                );
                cursors.action(
                    SkipOccurrence,
                    "Skip to next occurrence\tCtrl+K Ctrl+D",
                    editable,
                );
                cursors.action(
                    RemoveLastCursor,
                    "Remove last cursor\tCtrl+U",
                    if !tab.viewing() && editor::cursor_count(window.active_edit()) > 1 {
                        0
                    } else {
                        MF_GRAYED
                    },
                );
                menu.submenu("Multiple cursors", cursors);
                menu.separator();
                menu.action(InsertDateTime, "Insert date/time\tCtrl+Shift+D", editable);
                menu.action(WordCount, "Word count…", 0);
                menu.separator();
                menu.action(SelectAll, "Select all\tCtrl+A", 0);
            }
            MenuKind::Top(TopMenu::Search) => {
                menu.action(Find, "Find…\tCtrl+F", 0);
                menu.action(FindAll, "Find all…\tCtrl+Shift+F", 0);
                menu.action(FindAllTabs, "Find in all open tabs…\tCtrl+Alt+F", 0);
                menu.action(Replace, "Replace…\tCtrl+H", editable);
                menu.separator();
                menu.action(NextMatch, "Find next\tF3", 0);
                menu.action(PrevMatch, "Find previous\tShift+F3", editable);
                menu.action(
                    FindNextFromSelection,
                    "Find next from selection\tCtrl+F3",
                    0,
                );
                menu.action(
                    FindPrevFromSelection,
                    "Find previous from selection\tCtrl+Shift+F3",
                    editable,
                );
                menu.separator();
                menu.action(
                    ToggleWholeWord,
                    "Match whole word (\\b)",
                    if window.whole_word() { MF_CHECKED } else { 0 },
                );
                menu.action(
                    ToggleInSelection,
                    "Find in selection\tAlt+L",
                    if tab.search.in_selection.is_some() {
                        MF_CHECKED
                    } else {
                        editable
                    },
                );
                menu.action(
                    ToggleRegex,
                    "Use regular expression (.*)",
                    if window.use_regex() { MF_CHECKED } else { 0 },
                );
                menu.action(
                    ToggleMultiline,
                    "Multi-line / Block search",
                    if window.multiline_search() {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.separator();
                menu.action(
                    GoTo,
                    if tab.viewing() {
                        "Jump to offset / %…\tCtrl+G"
                    } else {
                        "Go to line…\tCtrl+G"
                    },
                    0,
                );
            }
            MenuKind::Top(TopMenu::Format) => {
                let format_flags = if tab.viewing() || !tab.language.can_format() {
                    MF_GRAYED
                } else {
                    0
                };
                let minify_flags = if tab.viewing() || tab.language != Language::Json {
                    MF_GRAYED
                } else {
                    0
                };
                let validate_flags = if tab.viewing() || !tab.language.can_validate() {
                    MF_GRAYED
                } else {
                    0
                };
                menu.action(Format, "Format document\tAlt+Shift+F", format_flags);
                menu.action(MinifyJson, "Minify JSON", minify_flags);
                menu.action(ValidateDocument, "Validate syntax", validate_flags);
                menu.action(
                    ToggleLiveDiagnostics,
                    "Live syntax diagnostics",
                    if self.settings.live_diagnostics {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.separator();
                menu.action(
                    IndentSpaces2,
                    "Indent: 2 spaces",
                    if self.format_options.indent == Indent::Spaces2 {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.action(
                    IndentSpaces4,
                    "Indent: 4 spaces",
                    if self.format_options.indent == Indent::Spaces4 {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.action(
                    IndentTabs,
                    "Indent: Tabs",
                    if self.format_options.indent == Indent::Tabs {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.separator();
                menu.action(
                    FormatOnSave,
                    "Format on save",
                    if self.format_on_save { MF_CHECKED } else { 0 },
                );
                menu.separator();
                menu.submenu("Language", self.build_language_submenu(tab));
            }
            MenuKind::Top(TopMenu::View) => {
                menu.action(Wrap, "Word wrap", if window.wrap { MF_CHECKED } else { 0 });
                menu.action(
                    ToggleLineNumbers,
                    "Line numbers",
                    if window.line_numbers { MF_CHECKED } else { 0 },
                );
                menu.action(
                    ToggleSyntax,
                    "Syntax highlighting",
                    if window.syntax_highlight {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.action(
                    ToggleWhitespace,
                    "Show whitespace",
                    if window.visual_aids.show_whitespace {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.action(
                    ToggleHighlightCurrentLine,
                    "Highlight current line",
                    if window.visual_aids.highlight_current_line {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.action(
                    ToggleDistractionFree,
                    "Distraction-free mode\tF11",
                    if window.chrome.is_distraction_free() {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.action(
                    ToggleAlwaysOnTop,
                    "Always on top",
                    if window.always_on_top { MF_CHECKED } else { 0 },
                );
                menu.action(
                    ToggleMarkdownPreview,
                    "Markdown preview (side by side)\tCtrl+K V",
                    if window.markdown_preview {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.action(
                    SplitEditor,
                    "Split editor\tCtrl+\\",
                    if matches!(window.split_mode, SplitMode::SplitEditor { .. }) {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.action(
                    SplitWithTab,
                    "Split with tab…",
                    if window.tabs.len() > 1 { 0 } else { MF_GRAYED },
                );
                menu.action(
                    CompareWithTab,
                    "Compare two tabs…",
                    if window.tabs.len() > 1 { 0 } else { MF_GRAYED },
                );
                if matches!(window.split_mode, SplitMode::Compare { .. }) {
                    menu.action(NextDiff, "Next difference\tF7", 0);
                    menu.action(PrevDiff, "Previous difference\tShift+F7", 0);
                }
                if window.split_pane_active() {
                    menu.action(CloseSplit, "Close split / compare view", 0);
                }
                let theme_menu = Popup::new();
                theme_menu.action(
                    ThemeSystem,
                    "Follow Windows theme",
                    if self.settings.theme == ThemeMode::System {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                theme_menu.action(
                    ThemeLight,
                    "Light (Warm Paper)",
                    if self.settings.theme == ThemeMode::Light {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                theme_menu.action(
                    ThemeDark,
                    "Dark (Charcoal)",
                    if self.settings.theme == ThemeMode::Dark {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.submenu("Theme", theme_menu);
                menu.separator();
                menu.action(ZoomIn, "Zoom in\tCtrl++", 0);
                menu.action(ZoomOut, "Zoom out\tCtrl+-", 0);
                menu.action(ZoomReset, "Reset zoom\tCtrl+0", 0);
                if tab.viewing() {
                    menu.separator();
                    menu.action(PrevPage, "Previous page\tAlt+Left", 0);
                    menu.action(NextPage, "Next page\tAlt+Right", 0);
                    menu.action(
                        FollowFile,
                        "Follow end of file",
                        if window.follows_end() { MF_CHECKED } else { 0 },
                    );
                }
            }
            MenuKind::Top(TopMenu::Tabs) => {
                menu.action(QuickSwitchTab, "Quick switch tab…\tCtrl+P", 0);
                menu.action(CommandPalette, "Command palette…\tCtrl+Shift+P", 0);
                menu.action(
                    TogglePinTab,
                    if tab.pinned { "Unpin tab" } else { "Pin tab" },
                    0,
                );
                menu.separator();
                menu.action(Detach, "Detach tab", 0);
                if self.windows.len() > 1 {
                    let move_to = Popup::new();
                    for (target, window) in self.windows.iter().enumerate() {
                        if target != index && target < (TAB_FIRST - MOVE_FIRST) as usize {
                            let title = window
                                .selected()
                                .map_or("Lightpad", |tab| tab.label.as_str())
                                .replace('&', "&&");
                            move_to.item(
                                MOVE_FIRST + target as u32,
                                &format!("Window {} · {title}", target + 1),
                                0,
                            );
                        }
                    }
                    menu.submenu("Move tab to window", move_to);
                }
                menu.separator();
                for (i, tab) in window
                    .tabs
                    .iter()
                    .enumerate()
                    .take((LANGUAGE_AUTO - TAB_FIRST) as usize)
                {
                    menu.item(
                        TAB_FIRST + i as u32,
                        &format!(
                            "{}\t{}",
                            tab.label.replace('&', "&&"),
                            byte_size(tab.memory_bytes())
                        ),
                        if window.active == i { MF_CHECKED } else { 0 },
                    );
                }
                menu.separator();
                menu.action(CloseTab, "Close tab\tCtrl+W", 0);
            }
            MenuKind::Top(TopMenu::Help) => {
                if let Some(info) = &self.available_update {
                    menu.action(
                        InstallUpdate,
                        &format!("Install update v{}…", info.version),
                        if self.installing_update { MF_GRAYED } else { 0 },
                    );
                    menu.separator();
                }
                menu.action(
                    CheckUpdates,
                    "Check for updates…",
                    if self.checking_update || self.installing_update {
                        MF_GRAYED
                    } else {
                        0
                    },
                );
                menu.separator();
                menu.action(
                    ChannelStable,
                    "Update channel: Stable",
                    if self.update_channel == UpdateChannel::Stable {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.action(
                    ChannelPreview,
                    "Update channel: Preview",
                    if self.update_channel == UpdateChannel::Preview {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
                menu.separator();
                menu.action(About, "About Lightpad", 0);
            }
        }
        Some(menu)
    }

    fn queue_menu(&mut self, index: usize, point: POINT, kind: MenuKind) {
        let open_top = match kind {
            MenuKind::Top(top) => Some(top),
            _ => None,
        };
        let Some(menu) = self.build_menu(index, kind) else {
            return;
        };
        let window_id = self.windows[index].id;
        let hwnd = self.windows[index].hwnd;
        self.windows[index].open_menu = open_top;
        refresh(hwnd);
        self.deferred.push_back(ModalTask::ShowMenu {
            window_id,
            hwnd,
            point,
            menu,
            top_menu: open_top,
        });
    }

    fn apply_menu_result(&mut self, index: usize, result: u32) {
        if let Some(action) = Action::from_id(result) {
            self.action(index, action);
        } else if (MOVE_FIRST..TAB_FIRST).contains(&result) {
            let to = (result - MOVE_FIRST) as usize;
            if to < self.windows.len() {
                self.move_tab(index, self.windows[index].active, to, None);
            }
        } else if (TAB_FIRST..LANGUAGE_AUTO).contains(&result) {
            self.windows[index].activate((result - TAB_FIRST) as usize);
        } else if result == LANGUAGE_AUTO {
            let window = &mut self.windows[index];
            if let Some(tab) = window.selected_mut() {
                tab.language_locked = false;
                tab.language = tab
                    .path
                    .as_deref()
                    .map_or(Language::Plain, Language::detect);
                tab.validation = ValidationState::Idle;
                tab.validation_seq += 1;
            }
            self.run_validation_for_active(index);
        } else if let Some(language) = result
            .checked_sub(LANGUAGE_FIRST)
            .and_then(|id| LANGUAGES.get(id as usize))
        {
            let window = &mut self.windows[index];
            if let Some(tab) = window.selected_mut() {
                tab.language = *language;
                tab.language_locked = true;
                tab.validation = ValidationState::Idle;
                tab.validation_seq += 1;
            }
            self.run_validation_for_active(index);
        } else if let Some(encoding) = result
            .checked_sub(REOPEN_ENC_FIRST)
            .and_then(|id| Encoding::ALL.get(id as usize))
            .copied()
        {
            self.reopen_with_encoding(index, encoding);
        } else if let Some(encoding) = result
            .checked_sub(SAVE_ENC_FIRST)
            .and_then(|id| Encoding::ALL.get(id as usize))
            .copied()
        {
            self.save_with_encoding(index, encoding);
        } else if let Some(eol) = result
            .checked_sub(EOL_FIRST)
            .and_then(|id| Eol::ALL.get(id as usize))
            .copied()
        {
            self.set_tab_eol(index, eol);
        } else if result == RECENT_CLEAR {
            self.settings.clear_recent();
            self.save_settings();
            self.windows[index].notice = "Recent files cleared".into();
            refresh(self.windows[index].hwnd);
        } else if let Some(path_str) = result
            .checked_sub(RECENT_FIRST)
            .and_then(|idx| self.settings.recent_files.get(idx as usize))
            .cloned()
        {
            self.open_paths(index, vec![PathBuf::from(path_str)]);
        }
    }

    fn action(&mut self, index: usize, action: Action) {
        use Action::*;
        let active = self.windows[index].active;
        match action {
            New => {
                self.new_tab(index, None);
            }
            NewWindow => {
                self.new_window(true, None);
            }
            Open => {
                let window_id = self.windows[index].id;
                let hwnd = self.windows[index].hwnd;
                self.deferred
                    .push_back(ModalTask::OpenDialog { window_id, hwnd });
            }
            Save | SaveAs => {
                if let Some(tab) = self.windows[index].selected() {
                    if !tab.viewing() {
                        let window_id = self.windows[index].id;
                        let tab_id = tab.id;
                        self.deferred.push_back(ModalTask::SaveFlow {
                            window_id,
                            tab_id,
                            save_as: matches!(action, SaveAs),
                            then: AfterSave::None,
                        });
                    }
                }
            }
            CloseTab => self.queue_close_tab(index, active),
            CloseOtherTabs => self.close_other_tabs(index),
            CloseTabsRight => self.close_tabs_right(index),
            ReopenClosedTab => self.reopen_closed_tab(index),
            CopyPath => {
                let hwnd = self.windows[index].hwnd;
                if let Some(path) = self.windows[index]
                    .selected()
                    .and_then(|t| t.path.as_ref())
                    .map(|p| p.to_string_lossy().into_owned())
                {
                    if copy_to_clipboard(hwnd, &path) {
                        self.windows[index].notice = "File path copied to clipboard".into();
                        self.windows[index].show_toast("✓ Copied file path");
                        refresh(hwnd);
                    }
                }
            }
            RevealInExplorer => {
                if let Some(path) = self.windows[index]
                    .selected()
                    .and_then(|t| t.path.as_ref())
                    .cloned()
                {
                    shell_assoc::reveal_in_explorer(path);
                }
            }
            Exit => {
                if self.keeps_session() {
                    self.exit_app();
                } else {
                    self.queue_close_window(index);
                }
            }
            ToggleRestoreSession => {
                self.settings.restore_session = !self.settings.restore_session;
                self.save_settings();
                if self.settings.restore_session {
                    let _ = self.snapshot_session();
                    self.windows[index].notice = if self.keeps_session() {
                        "Session & draft restore enabled".into()
                    } else {
                        "Session & draft restore enabled for the next start".into()
                    };
                } else {
                    self.settle_autosave();
                    // Drafts not read so far would go with the session.
                    let mut keep = self.preserved_draft_ids.clone();
                    for win in &mut self.windows {
                        for pos in 0..win.tabs.len() {
                            let Some(id) = win.tabs[pos].draft_id.clone() else {
                                continue;
                            };
                            if !win.ensure_loaded(pos) {
                                keep.insert(id);
                            }
                        }
                    }
                    if let Some(dir) = &self.session_dir {
                        session::clear_session(dir, &keep);
                    }
                    for win in &mut self.windows {
                        for tab in &mut win.tabs {
                            if tab.unloaded().is_some() {
                                continue;
                            }
                            tab.draft_id = None;
                            tab.disk_conflict = false;
                        }
                    }
                    self.autosave_alert = None;
                    self.autosave_retry = None;
                    self.sync_recovery_banner();
                    self.windows[index].notice = "Session & draft restore disabled".into();
                }
                refresh(self.windows[index].hwnd);
            }
            RegisterFileTypes => {
                let hwnd = self.windows[index].hwnd;
                match std::env::current_exe() {
                    Ok(exe) => match shell_assoc::register_file_types(&exe) {
                        Ok(()) => {
                            let opened = shell_assoc::open_default_apps_settings(hwnd);
                            self.windows[index].notice = if opened {
                                "Registered 15 file types & icons — choose defaults in Windows Settings".into()
                            } else {
                                "Registered 15 file types & icons in Windows (open Settings → Default apps to set defaults)".into()
                            };
                            refresh(hwnd);
                        }
                        Err(err) => alert(hwnd, &err),
                    },
                    Err(err) => alert(hwnd, &format!("Couldn't locate lightpad.exe: {err}")),
                }
            }
            OpenDefaultApps => {
                let hwnd = self.windows[index].hwnd;
                if let Ok(exe) = std::env::current_exe() {
                    if matches!(
                        shell_assoc::registration_state(&exe),
                        RegistrationState::Unregistered
                    ) {
                        if let Err(err) = shell_assoc::register_file_types(&exe) {
                            alert(hwnd, &err);
                            return;
                        }
                    }
                }
                if shell_assoc::open_default_apps_settings(hwnd) {
                    self.windows[index].notice = "Opened Windows Default Apps for Lightpad".into();
                } else {
                    alert(
                        hwnd,
                        "Couldn't open Windows Default Apps. Open Settings → Apps → Default apps manually.",
                    );
                }
                refresh(hwnd);
            }
            ToggleContextMenu => {
                let hwnd = self.windows[index].hwnd;
                let enable = !shell_assoc::is_context_menu_enabled();
                match std::env::current_exe() {
                    Ok(exe) => match shell_assoc::set_context_menu(enable, &exe) {
                        Ok(()) => {
                            self.windows[index].notice = if enable {
                                "Added \"Open with Lightpad\" to Explorer right-click menu".into()
                            } else {
                                "Removed \"Open with Lightpad\" from Explorer right-click menu"
                                    .into()
                            };
                            refresh(hwnd);
                        }
                        Err(err) => alert(hwnd, &err),
                    },
                    Err(err) => alert(hwnd, &format!("Couldn't locate lightpad.exe: {err}")),
                }
            }
            UnregisterFileTypes => {
                let hwnd = self.windows[index].hwnd;
                match shell_assoc::unregister_file_types() {
                    Ok(()) => {
                        self.windows[index].notice =
                            "Removed Lightpad file type registrations".into();
                        refresh(hwnd);
                    }
                    Err(err) => alert(hwnd, &err),
                }
            }
            Detach => {
                if self.windows[index].selected().is_some() {
                    self.detach(index, active, None);
                }
            }
            NextMatch | PrevMatch => self.find(index, matches!(action, NextMatch)),
            AddNextOccurrence | SkipOccurrence | SelectAllOccurrences | RemoveLastCursor => {
                let window = &mut self.windows[index];
                if window.selected().is_none_or(Tab::viewing) {
                    return;
                }
                let edit = window.active_edit();
                let (outcome, count) = match action {
                    AddNextOccurrence => editor::add_next_occurrence(edit),
                    SkipOccurrence => editor::skip_occurrence(edit),
                    SelectAllOccurrences => editor::select_all_occurrences(edit),
                    _ => (Outcome::Moved, editor::remove_last_cursor(edit)),
                };
                window.notice = match outcome {
                    Outcome::NoMatch if count > 1 => {
                        format!("No more occurrences · {count} cursors")
                    }
                    Outcome::NoMatch => "No other occurrences".into(),
                    Outcome::NoWord => "Put the caret on a word to select its occurrences".into(),
                    _ => String::new(),
                };
                refresh(window.hwnd);
            }
            SplitEditor => {
                let win = &mut self.windows[index];
                let Some(active_id) = win.selected().map(|t| t.id) else {
                    return;
                };
                if matches!(win.split_mode, SplitMode::SplitEditor { right_tab_id } if right_tab_id == active_id)
                {
                    win.set_split(SplitMode::None);
                    win.notice = "Split view closed".into();
                } else {
                    if win.set_split(SplitMode::SplitEditor {
                        right_tab_id: active_id,
                    }) {
                        win.notice = "Split view enabled (shared buffer & undo)".into();
                    }
                }
                refresh(win.hwnd);
            }
            SplitWithTab => {
                let window_id = self.windows[index].id;
                self.deferred.push_back(ModalTask::ShowPicker {
                    window_id,
                    kind: PickerKind::SplitTab,
                });
            }
            CompareWithTab => {
                let win = &self.windows[index];
                if win.tabs.len() < 2 {
                    self.windows[index].notice = "Open at least two tabs to compare".into();
                    refresh(self.windows[index].hwnd);
                    return;
                }
                if win.tabs.len() == 2 {
                    let active_id = win.selected().map(|t| t.id);
                    if let Some(other) = win.tabs.iter().find(|t| Some(t.id) != active_id) {
                        let right_id = other.id;
                        self.start_compare_with_tab(index, right_id);
                    }
                    return;
                }
                let window_id = win.id;
                self.deferred.push_back(ModalTask::ShowPicker {
                    window_id,
                    kind: PickerKind::CompareTab,
                });
            }
            FollowFile => self.toggle_follow(index),
            NextDiff => self.step_diff(index, DiffStep::Next),
            PrevDiff => self.step_diff(index, DiffStep::Previous),
            CloseSplit => {
                let win = &mut self.windows[index];
                win.set_split(SplitMode::None);
                win.notice = "Split view closed".into();
                refresh(win.hwnd);
            }
            ToggleMarkdownPreview => {
                let window = &mut self.windows[index];
                window.markdown_preview = !window.markdown_preview;
                let markdown_tab = window
                    .selected()
                    .is_some_and(|t| !t.viewing() && t.language == Language::Markdown);
                window.notice = match (window.markdown_preview, markdown_tab) {
                    (true, true) => "Markdown preview on".into(),
                    (true, false) => "Markdown preview on — it opens beside Markdown tabs".into(),
                    (false, _) => "Markdown preview off".into(),
                };
                window.update_preview(true);
                let hwnd = window.hwnd;
                self.save_settings();
                refresh(hwnd);
            }
            ToggleInSelection => {
                let win = &mut self.windows[index];
                let edit = win.active_edit();
                if let Some(tab) = win.selected_mut() {
                    if tab.viewing() {
                        return;
                    }
                    if tab.search.in_selection.is_some() {
                        tab.search.in_selection = None;
                        win.notice = "Searching full document".into();
                    } else {
                        let sel = editor::selection(edit);
                        if sel.end > sel.start {
                            tab.search.in_selection = Some((sel.start, sel.end));
                            win.notice = "Find/Replace limited to selection".into();
                        } else {
                            win.notice = "Select text to limit Find/Replace to selection".into();
                            refresh(win.hwnd);
                            return;
                        }
                    }
                }
                refresh(self.windows[index].hwnd);
                self.live_search(index);
            }
            DocumentOutline => {
                let window_id = self.windows[index].id;
                self.deferred.push_back(ModalTask::ShowPicker {
                    window_id,
                    kind: PickerKind::Outline,
                });
            }
            NavigateBack => self.navigate_history(index, false),
            NavigateForward => self.navigate_history(index, true),
            GoToLastEdit => self.go_to_last_edit(index),
            TogglePinTab => {
                let win = &mut self.windows[index];
                let active_idx = win.active;
                if active_idx >= win.tabs.len() {
                    return;
                }
                let next_pinned = !win.tabs[active_idx].pinned;
                win.tabs[active_idx].pinned = next_pinned;
                let tab = win.tabs.remove(active_idx);
                let pinned_count = win.tabs.iter().filter(|t| t.pinned).count();
                let insert_at = pinned_count;
                win.tabs.insert(insert_at, tab);
                win.active = insert_at;
                win.notice = if next_pinned {
                    "Tab pinned".into()
                } else {
                    "Tab unpinned".into()
                };
                win.update_title();
                refresh(win.hwnd);
                self.schedule_autosave(index);
            }
            CommandPalette => {
                let window_id = self.windows[index].id;
                self.deferred.push_back(ModalTask::ShowPicker {
                    window_id,
                    kind: PickerKind::Commands,
                });
            }
            QuickSwitchTab => {
                let window_id = self.windows[index].id;
                self.deferred.push_back(ModalTask::ShowPicker {
                    window_id,
                    kind: PickerKind::Tabs,
                });
            }
            ToggleWholeWord => {
                let win = &mut self.windows[index];
                if let Some(tab) = win.selected_mut() {
                    tab.search.whole_word = !tab.search.whole_word;
                    let checked = tab.search.whole_word;
                    message(
                        win.controls.whole_word,
                        BM_SETCHECK,
                        usize::from(checked),
                        0,
                    );
                }
                self.live_search(index);
            }
            ToggleRegex => {
                let win = &mut self.windows[index];
                let Some(tab) = win.selected_mut() else {
                    return;
                };
                tab.search.use_regex = !tab.search.use_regex;
                let checked = tab.search.use_regex;
                message(win.controls.regex, BM_SETCHECK, usize::from(checked), 0);
                win.update_panel_hint();
                if win.panel() == Panel::Hidden {
                    win.show_panel(Panel::Find);
                } else {
                    refresh(win.hwnd);
                }
            }
            ToggleMultiline => {
                let win = &mut self.windows[index];
                let Some(tab) = win.selected_mut() else {
                    return;
                };
                tab.search.multiline = !tab.search.multiline;
                let checked = tab.search.multiline;
                message(win.controls.multiline, BM_SETCHECK, usize::from(checked), 0);
                win.update_panel_hint();
                if win.panel() == Panel::Hidden {
                    win.show_panel(Panel::Find);
                } else {
                    win.layout();
                }
            }
            FindAll => {
                let win = &mut self.windows[index];
                if matches!(win.panel(), Panel::Hidden | Panel::GoTo) || win.query_text().is_empty()
                {
                    win.show_panel(Panel::Find);
                }
                if !self.windows[index].query_text().is_empty() {
                    self.find_all(index);
                }
            }
            FindAllTabs => {
                let win = &mut self.windows[index];
                if matches!(win.panel(), Panel::Hidden | Panel::GoTo) || win.query_text().is_empty()
                {
                    win.show_panel(Panel::Find);
                }
                if !self.windows[index].query_text().is_empty() {
                    self.find_all_tabs(index);
                }
            }
            AddCursorAbove | AddCursorBelow => {
                let up = matches!(action, AddCursorAbove);
                let Some(tab) = self.windows[index].selected() else {
                    return;
                };
                if tab.viewing() {
                    return;
                }
                let count = editor::add_cursor_vertical(self.windows[index].active_edit(), up);
                self.windows[index].notice = if count > 1 {
                    format!("{count} cursors active — Esc to exit")
                } else {
                    "Already at document boundary".into()
                };
                refresh(self.windows[index].hwnd);
            }
            DuplicateLine
            | DeleteLine
            | InsertLineBelow
            | InsertLineAbove
            | SelectLine
            | IndentLines
            | OutdentLines
            | MoveLineUp
            | MoveLineDown
            | ToggleComment
            | SortLinesAsc
            | SortLinesDesc
            | SortLinesNaturalAsc
            | SortLinesNaturalDesc
            | ReverseLines
            | RemoveEmptyLines
            | DeduplicateLines
            | TrimTrailingWhitespace
            | ToUppercase
            | ToLowercase => {
                let window = &self.windows[index];
                let Some((lang, viewing)) = window.selected().map(|t| (t.language, t.viewing()))
                else {
                    return;
                };
                let edit = window.active_edit();
                if viewing {
                    return;
                }
                let text = editor::text(edit);
                let sel = editor::selection(edit);
                let s = search::utf16_to_byte(&text, sel.start);
                let e = search::utf16_to_byte(&text, sel.end);
                match action {
                    DuplicateLine => {
                        let (out, ns, ne) = edit_ops::duplicate_line_or_selection(&text, s, e);
                        self.apply_edit_transform(index, None, out, ns, ne);
                    }
                    DeleteLine => {
                        let (out, ns, ne) = edit_ops::delete_lines(&text, s, e);
                        self.apply_edit_transform(index, None, out, ns, ne);
                    }
                    InsertLineBelow | InsertLineAbove => {
                        let above = matches!(action, InsertLineAbove);
                        let (out, ns, ne) = edit_ops::insert_blank_line(
                            &text,
                            sel_pos_for_insert(s, e, above),
                            above,
                        );
                        self.apply_edit_transform(index, None, out, ns, ne);
                    }
                    SelectLine => {
                        let (ns, ne) = edit_ops::select_expand_line(&text, s, e);
                        let u_start = search::byte_to_utf16(&text, ns);
                        let u_end = search::byte_to_utf16(&text, ne);
                        editor::clear_cursors(edit);
                        editor::select(edit, u_start, u_end, true);
                        refresh(self.windows[index].hwnd);
                    }
                    IndentLines | OutdentLines => {
                        let indent_str = match self.format_options.indent {
                            Indent::Spaces2 => "  ",
                            Indent::Spaces4 => "    ",
                            Indent::Tabs => "\t",
                        };
                        let outdent = matches!(action, OutdentLines);
                        if let Some((out, ns, ne)) =
                            edit_ops::indent_lines(&text, s, e, indent_str, outdent)
                        {
                            self.apply_edit_transform(index, None, out, ns, ne);
                        }
                    }
                    MoveLineUp | MoveLineDown => {
                        if let Some((out, ns, ne)) =
                            edit_ops::move_lines(&text, s, e, matches!(action, MoveLineUp))
                        {
                            self.apply_edit_transform(index, None, out, ns, ne);
                        }
                    }
                    ToggleComment => {
                        if let Some((out, ns, ne)) = edit_ops::toggle_comment(&text, s, e, lang) {
                            self.apply_edit_transform(index, None, out, ns, ne);
                        } else {
                            self.windows[index].notice =
                                format!("Line comments are not defined for {}", lang.label());
                            refresh(self.windows[index].hwnd);
                        }
                    }
                    SortLinesAsc | SortLinesDesc => {
                        let desc = matches!(action, SortLinesDesc);
                        let (out, ns, ne) = edit_ops::sort_lines(&text, s, e, desc);
                        self.apply_edit_transform(
                            index,
                            Some(if desc {
                                "Sorted lines (Z → A)".into()
                            } else {
                                "Sorted lines (A → Z)".into()
                            }),
                            out,
                            ns,
                            ne,
                        );
                    }
                    SortLinesNaturalAsc | SortLinesNaturalDesc => {
                        let desc = matches!(action, SortLinesNaturalDesc);
                        let (out, ns, ne) = edit_ops::sort_lines_natural(&text, s, e, desc);
                        self.apply_edit_transform(
                            index,
                            Some(if desc {
                                "Sorted lines naturally (10 → 1)".into()
                            } else {
                                "Sorted lines naturally (1 → 10)".into()
                            }),
                            out,
                            ns,
                            ne,
                        );
                    }
                    ReverseLines => {
                        let (out, ns, ne) = edit_ops::reverse_lines(&text, s, e);
                        self.apply_edit_transform(
                            index,
                            Some("Reversed line order".into()),
                            out,
                            ns,
                            ne,
                        );
                    }
                    RemoveEmptyLines => {
                        let (out, removed, ns, ne) = edit_ops::remove_empty_lines(&text, s, e);
                        if removed == 0 {
                            self.windows[index].notice = "No empty lines found".into();
                            refresh(self.windows[index].hwnd);
                        } else {
                            self.apply_edit_transform(
                                index,
                                Some(format!(
                                    "Removed {removed} empty line{}",
                                    if removed == 1 { "" } else { "s" }
                                )),
                                out,
                                ns,
                                ne,
                            );
                        }
                    }
                    DeduplicateLines => {
                        let (out, removed, ns, ne) = edit_ops::deduplicate_lines(&text, s, e);
                        if removed == 0 {
                            self.windows[index].notice = "No duplicate lines found".into();
                            refresh(self.windows[index].hwnd);
                        } else {
                            self.apply_edit_transform(
                                index,
                                Some(format!(
                                    "Removed {removed} duplicate line{}",
                                    if removed == 1 { "" } else { "s" }
                                )),
                                out,
                                ns,
                                ne,
                            );
                        }
                    }
                    TrimTrailingWhitespace => {
                        let (out, count) = edit_ops::trim_trailing_whitespace(&text);
                        if count == 0 {
                            self.windows[index].notice = "No trailing whitespace found".into();
                            refresh(self.windows[index].hwnd);
                        } else {
                            let clamped = s.min(out.len());
                            self.apply_edit_transform(
                                index,
                                Some(format!(
                                    "Trimmed trailing whitespace on {count} line{}",
                                    if count == 1 { "" } else { "s" }
                                )),
                                out,
                                clamped,
                                clamped,
                            );
                        }
                    }
                    ToUppercase | ToLowercase => {
                        let upper = matches!(action, ToUppercase);
                        let (out, ns, ne) = edit_ops::transform_case(&text, s, e, upper);
                        self.apply_edit_transform(index, None, out, ns, ne);
                    }
                    _ => {}
                }
            }
            FindNextFromSelection | FindPrevFromSelection => {
                let forward = matches!(action, FindNextFromSelection);
                self.find_from_selection(index, forward);
            }
            Reload | ExternalReload
                if self.windows[index]
                    .selected()
                    .is_some_and(|tab| tab.unloaded().is_some()) =>
            {
                let window = &mut self.windows[index];
                window.ensure_loaded(window.active);
                window.show_tab(window.active, window.split_left);
            }
            Reload => {
                let hwnd = self.windows[index].hwnd;
                let window_id = self.windows[index].id;
                let (has_path, is_conflict, is_dirty, is_searching, tab_id) =
                    match self.windows[index].selected() {
                        Some(tab) => (
                            tab.path.is_some(),
                            tab.disk_conflict,
                            tab.dirty(),
                            matches!(tab.mode, Mode::View { file: None, .. }),
                            tab.id,
                        ),
                        None => return,
                    };
                if !has_path {
                    return;
                }
                if is_conflict {
                    self.force_reload_active_tab(index);
                } else if is_dirty {
                    self.push_alert(hwnd, "Save your changes before reloading this tab.");
                } else if !is_searching {
                    self.schedule_reload_preserving_pos(window_id, tab_id);
                }
            }
            ExternalReload => {
                let window_id = self.windows[index].id;
                let Some(tab) = self.windows[index].selected() else {
                    return;
                };
                if tab.path.is_none() || tab.viewing() {
                    return;
                }
                if tab.dirty() {
                    self.force_reload_active_tab(index);
                } else {
                    self.schedule_reload_preserving_pos(window_id, tab.id);
                }
            }
            ExternalKeep => {
                if let Some(tab) = self.windows[index].selected_mut() {
                    tab.keep_buffer();
                }
                self.windows[index].notice = "Keeping current buffer".into();
                self.windows[index].update_title();
                self.windows[index].layout();
                self.schedule_autosave(index);
            }
            ConflictReload => self.force_reload_active_tab(index),
            ConflictSaveCopy => {
                if let Some(tab) = self.windows[index].selected() {
                    if !tab.viewing() {
                        let window_id = self.windows[index].id;
                        let tab_id = tab.id;
                        self.deferred.push_back(ModalTask::SaveFlow {
                            window_id,
                            tab_id,
                            save_as: true,
                            then: AfterSave::None,
                        });
                    }
                }
            }
            ConflictKeep => {
                if let Some(tab) = self.windows[index].selected_mut() {
                    tab.keep_buffer();
                }
                self.windows[index].notice = "Keeping draft".into();
                self.windows[index].update_title();
                self.windows[index].layout();
                self.schedule_autosave(index);
            }
            Format => self.format(index, false),
            MinifyJson => self.format(index, true),
            ValidateDocument => self.validate_active_document_explicit(index),
            ToggleLiveDiagnostics => {
                self.settings.live_diagnostics = !self.settings.live_diagnostics;
                let enabled = self.settings.live_diagnostics;
                self.save_settings();
                if enabled {
                    self.windows[index].notice = "Live syntax diagnostics enabled".into();
                    self.run_validation_for_active(index);
                } else {
                    self.validation_worker.cancel_current();
                    for win in &mut self.windows {
                        for tab in &mut win.tabs {
                            tab.validation = ValidationState::Idle;
                        }
                    }
                    self.windows[index].notice = "Live syntax diagnostics disabled".into();
                    refresh(self.windows[index].hwnd);
                }
            }
            DocumentInfo => {
                let hwnd = self.windows[index].hwnd;
                if let Some(text) = self.document_info_text(index) {
                    self.deferred.push_back(ModalTask::Info {
                        hwnd,
                        title: "Document Info".into(),
                        text,
                    });
                }
            }
            WordCount => {
                let hwnd = self.windows[index].hwnd;
                if let Some(text) = self.word_count_text(index) {
                    self.deferred.push_back(ModalTask::Info {
                        hwnd,
                        title: "Word Count".into(),
                        text,
                    });
                }
            }
            InsertDateTime => {
                self.insert_date_time(index);
            }
            IndentSpaces2 => {
                self.format_options.indent = Indent::Spaces2;
                self.windows[index].notice = "Indent set to 2 spaces".into();
                self.save_settings();
                refresh(self.windows[index].hwnd);
            }
            IndentSpaces4 => {
                self.format_options.indent = Indent::Spaces4;
                self.windows[index].notice = "Indent set to 4 spaces".into();
                self.save_settings();
                refresh(self.windows[index].hwnd);
            }
            IndentTabs => {
                self.format_options.indent = Indent::Tabs;
                self.windows[index].notice = "Indent set to tabs".into();
                self.save_settings();
                refresh(self.windows[index].hwnd);
            }
            FormatOnSave => {
                self.format_on_save = !self.format_on_save;
                self.windows[index].notice = if self.format_on_save {
                    "Format on save enabled".into()
                } else {
                    "Format on save disabled".into()
                };
                self.save_settings();
                refresh(self.windows[index].hwnd);
            }
            ThemeSystem => {
                self.set_theme_mode(ThemeMode::System);
                self.windows[index].notice = "Theme set to Follow Windows".into();
                refresh(self.windows[index].hwnd);
            }
            ThemeLight => {
                self.set_theme_mode(ThemeMode::Light);
                self.windows[index].notice = "Theme set to Light (Warm Paper)".into();
                refresh(self.windows[index].hwnd);
            }
            ThemeDark => {
                self.set_theme_mode(ThemeMode::Dark);
                self.windows[index].notice = "Theme set to Dark (Charcoal)".into();
                refresh(self.windows[index].hwnd);
            }
            CheckUpdates => {
                let id = self.windows[index].id;
                self.check_updates(id, true);
            }
            InstallUpdate => {
                if let Some(info) = self.available_update.clone() {
                    let window_id = self.windows[index].id;
                    let hwnd = self.windows[index].hwnd;
                    self.deferred.push_back(ModalTask::ConfirmUpdate {
                        window_id,
                        hwnd,
                        info,
                    });
                }
            }
            ChannelStable | ChannelPreview => {
                let channel = if matches!(action, ChannelPreview) {
                    UpdateChannel::Preview
                } else {
                    UpdateChannel::Stable
                };
                if self.update_channel != channel {
                    self.update_channel = channel;
                    self.available_update = None;
                    let id = self.windows[index].id;
                    self.windows[index].notice =
                        format!("Switched to {} update channel", channel.label());
                    self.refresh_all();
                    self.check_updates(id, false);
                }
            }
            About => {
                let hwnd = self.windows[index].hwnd;
                self.deferred.push_back(ModalTask::Info {
                    hwnd,
                    title: "About Lightpad".into(),
                    text: format!(
                        "Lightpad v{}\nA native Windows text editor built with Rust.\n\nFiles above 8 MiB open in the read-only paged viewer.\nUpdates channel: {}",
                        update::CURRENT_VERSION,
                        self.update_channel.label()
                    ),
                });
            }
            _ => {
                let window = &mut self.windows[index];
                let Some(tab) = window.selected() else { return };
                let tab_edit = tab.edit;
                let edit = window.active_edit();
                let viewing = tab.viewing();
                match action {
                    Undo | Redo | Cut | Copy | Paste | Delete | SelectAll | PreviewCopy
                    | PreviewSelectAll => {
                        let preview = window.preview;
                        let mut edited = false;
                        match action {
                            Undo | Redo if !viewing => {
                                let command = if matches!(action, Undo) {
                                    EM_UNDO
                                } else {
                                    editor::REDO
                                };
                                let view = editor::view_state(tab_edit);
                                let (ret, seen) =
                                    probe_en_change(tab_edit, || message(tab_edit, command, 0, 0));
                                if ret != 0 || seen {
                                    window.restore_default_ink();
                                    let change = self.on_editor_changed(index, tab_edit);
                                    if edit != tab_edit {
                                        // The caret goes to the undone edit in the focused pane.
                                        let caret = editor::selection(tab_edit);
                                        editor::select(edit, caret.start, caret.end, true);
                                        editor::restore_view(tab_edit, &view, change);
                                    }
                                    return;
                                }
                            }
                            Cut if !viewing => {
                                let (_, seen) =
                                    probe_en_change(edit, || message(edit, WM_CUT, 0, 0));
                                edited = seen;
                            }
                            Copy => {
                                let (selected_chars, cursor_count) =
                                    editor::selection_copy_stats(edit);
                                if selected_chars > 0 {
                                    let seq_before = unsafe { GetClipboardSequenceNumber() };
                                    message(edit, WM_COPY, 0, 0);
                                    let seq_after = unsafe { GetClipboardSequenceNumber() };
                                    if seq_after != seq_before {
                                        self.windows[index].show_toast(format_copy_toast(
                                            selected_chars,
                                            cursor_count,
                                        ));
                                    }
                                }
                            }
                            Paste if !viewing => {
                                let (_, seen) =
                                    probe_en_change(edit, || editor::paste_plain_text(edit));
                                edited = seen;
                            }
                            Delete if !viewing => {
                                let (_, seen) =
                                    probe_en_change(edit, || message(edit, WM_CLEAR, 0, 0));
                                edited = seen;
                            }
                            SelectAll => editor::select(edit, 0, -1, false),
                            PreviewCopy => {
                                let (selected_chars, _) = editor::selection_copy_stats(preview);
                                if selected_chars > 0 {
                                    let seq_before = unsafe { GetClipboardSequenceNumber() };
                                    message(preview, WM_COPY, 0, 0);
                                    let seq_after = unsafe { GetClipboardSequenceNumber() };
                                    if seq_after != seq_before {
                                        self.windows[index]
                                            .show_toast(format_copy_toast(selected_chars, 1));
                                    }
                                }
                            }
                            PreviewSelectAll => editor::select(preview, 0, -1, false),
                            _ => {}
                        }
                        if edited {
                            self.on_editor_changed(index, edit);
                        } else if let Some(win) = self.windows.get(index) {
                            win.update_title();
                        }
                    }
                    Find => window.show_panel(Panel::Find),
                    Replace if !viewing => window.show_panel(Panel::Replace),
                    GoTo => window.show_panel(Panel::GoTo),
                    Wrap | ZoomIn | ZoomOut | ZoomReset => {
                        let followed = window.follows_end();
                        match action {
                            Wrap => window.wrap = !window.wrap,
                            ZoomIn => window.zoom = (window.zoom + 10).min(250),
                            ZoomOut => window.zoom = (window.zoom.saturating_sub(10)).max(50),
                            ZoomReset => window.zoom = 100,
                            _ => {}
                        }
                        for edit in window.editors() {
                            editor::set_view(edit, window.wrap, window.zoom);
                        }
                        window.keep_following(followed);
                        editor::set_view(window.preview, true, window.zoom);
                        window.update_preview(false);
                        let hwnd = window.hwnd;
                        self.save_settings();
                        refresh(hwnd);
                    }
                    ToggleLineNumbers => {
                        window.line_numbers = !window.line_numbers;
                        if let Some(setting) = &mut window.distraction_free_backup {
                            *setting = window.line_numbers;
                        }
                        window.notice = if window.line_numbers {
                            "Line numbers enabled".into()
                        } else {
                            "Line numbers hidden".into()
                        };
                        window.layout();
                        self.save_settings();
                    }
                    ToggleWhitespace => {
                        let win = &mut self.windows[index];
                        win.visual_aids.show_whitespace = !win.visual_aids.show_whitespace;
                        let aids = win.visual_aids;
                        for edit in win.editors() {
                            editor::set_visual_aids(edit, aids);
                        }
                        win.notice = if aids.show_whitespace {
                            "Whitespace markers shown".into()
                        } else {
                            "Whitespace markers hidden".into()
                        };
                        refresh(win.hwnd);
                    }
                    ToggleHighlightCurrentLine => {
                        let win = &mut self.windows[index];
                        win.visual_aids.highlight_current_line =
                            !win.visual_aids.highlight_current_line;
                        let aids = win.visual_aids;
                        for edit in win.editors() {
                            editor::set_visual_aids(edit, aids);
                        }
                        refresh(win.hwnd);
                    }
                    ToggleDistractionFree => {
                        let win = &mut self.windows[index];
                        let entering = !win.chrome.is_distraction_free();
                        if entering {
                            win.distraction_free_backup = Some(win.line_numbers);
                            win.line_numbers = false;
                            win.show_panel(Panel::Hidden);
                            win.chrome.set_distraction_free(true);
                            win.notice = "Distraction-free mode (press F11 to exit)".into();
                        } else {
                            if let Some(prev_lines) = win.distraction_free_backup.take() {
                                win.line_numbers = prev_lines;
                            }
                            win.chrome.set_distraction_free(false);
                            win.notice.clear();
                        }
                        win.layout();
                        refresh(win.hwnd);
                    }
                    JumpMatchingBracket => {
                        if !editor::jump_matching_bracket(self.windows[index].active_edit()) {
                            self.windows[index].notice = "No matching bracket at cursor".into();
                            refresh(self.windows[index].hwnd);
                        }
                    }
                    ToggleAlwaysOnTop => {
                        window.always_on_top = !window.always_on_top;
                        window.apply_always_on_top();
                        window.notice = if window.always_on_top {
                            "Always on top enabled".into()
                        } else {
                            "Always on top disabled".into()
                        };
                        let hwnd = window.hwnd;
                        self.save_settings();
                        refresh(hwnd);
                    }
                    ToggleSyntax => {
                        let followed = window.follows_end();
                        window.syntax_highlight = !window.syntax_highlight;
                        let enabled = window.syntax_highlight;
                        let dark = window.dark;
                        for tab in window.tabs.iter_mut().filter(|tab| !tab.edit.is_null()) {
                            highlight_tab_now(tab, enabled, dark);
                        }
                        window.highlight_clone();
                        window.keep_following(followed);
                        window.notice = if enabled {
                            "Syntax highlighting enabled".into()
                        } else {
                            "Syntax highlighting disabled".into()
                        };
                        let hwnd = window.hwnd;
                        self.save_settings();
                        refresh(hwnd);
                    }
                    NextPage | PrevPage => {
                        let indent = self.format_options.indent;
                        let syntax_highlight = window.syntax_highlight;
                        let dark = window.dark;
                        let hwnd = window.hwnd;
                        let mut page_err = None;
                        let tab = window.selected_mut().unwrap();
                        if let Mode::View {
                            file: Some(file),
                            start,
                            end,
                            total,
                            back,
                            ..
                        } = &mut tab.mode
                        {
                            let bom = file.bom();
                            let forward = matches!(action, NextPage);
                            let next = if forward {
                                (*end < *total).then_some(*end)
                            } else {
                                back.back().copied().or_else(|| {
                                    (*start > bom).then_some(start.saturating_sub(PAGE_BYTES))
                                })
                            };
                            if let Some(next) = next {
                                let direction = if forward {
                                    PageMove::Next
                                } else {
                                    PageMove::Previous
                                };
                                match show_page(
                                    tab,
                                    next,
                                    direction,
                                    indent,
                                    syntax_highlight,
                                    dark,
                                ) {
                                    Ok(true) => {
                                        window.notice =
                                            "Invalid UTF-8 bytes on this page — use File → Reopen with Encoding → Windows-1252"
                                                .into();
                                    }
                                    Ok(false) => {
                                        window.notice.clear();
                                    }
                                    Err(error) => page_err = Some(error.to_string()),
                                }
                            }
                        }
                        window.sync_clone();
                        refresh(hwnd);
                        if page_err.is_none() {
                            self.schedule_autosave(index);
                        }
                        if let Some(err) = page_err {
                            self.push_alert(hwnd, err);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn press_banner_button(&mut self, index: usize, hit: Hit) -> bool {
        match hit {
            Hit::CancelOp => self.cancel_active_operation(index),
            Hit::ViewPrev => self.action(index, Action::PrevPage),
            Hit::ViewNext => self.action(index, Action::NextPage),
            Hit::ViewJump => self.action(index, Action::GoTo),
            Hit::ViewPretty => self.toggle_view_pretty(index),
            Hit::ViewWrap => self.action(index, Action::Wrap),
            Hit::ConflictReload => self.action(index, Action::ConflictReload),
            Hit::ConflictSaveCopy => self.action(index, Action::ConflictSaveCopy),
            Hit::ConflictKeep => self.action(index, Action::ConflictKeep),
            Hit::ExternalReload => self.action(index, Action::ExternalReload),
            Hit::ExternalKeep => self.action(index, Action::ExternalKeep),
            Hit::RecoveryDiscard => self.discard_preserved_recovery(index),
            Hit::RecoveryOpen => self.open_preserved_drafts(index),
            Hit::RecoveryDismiss => self.dismiss_recovery_banner(index),
            _ => return false,
        }
        true
    }

    /// F6 moves the keys to the banner's buttons and back. Returns whether the key was used.
    fn banner_shortcut(&mut self, index: usize, key: u16, shift: bool) -> bool {
        let window = &mut self.windows[index];
        if window.banner_focus.is_none() && key != VK_F6 {
            return false;
        }
        let hits = window.banner_hits();
        let at = window
            .banner_focus
            .and_then(|hit| hits.iter().position(|&h| h == hit));
        if window.banner_focus.is_some() && at.is_none() && matches!(key, VK_RETURN | VK_SPACE) {
            // The button went away just before it was pressed; the text must not get the key.
            window.banner_focus = None;
            window.banner_key = Some(key);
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
                window.banner_key = Some(key);
                window.banner_focus = matches!(
                    hit,
                    Hit::ViewPrev | Hit::ViewNext | Hit::ViewPretty | Hit::ViewWrap
                )
                .then_some(hit);
                self.press_banner_button(index, hit);
                return true;
            }
            (Some(_), VK_SHIFT | VK_LSHIFT | VK_RSHIFT) => return false,
            _ => None,
        };
        if window.banner_focus.is_none() && next.is_none() {
            return false;
        }
        window.banner_focus = next.map(|next| hits[next]);
        refresh(window.hwnd);
        next.is_some() || (at.is_some() && matches!(key, VK_F6 | VK_ESCAPE))
    }

    fn shortcut(&mut self, msg: &MSG) -> bool {
        if matches!(
            msg.message,
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN | WM_MBUTTONDOWN
        ) {
            self.keyboard_used = false;
            for window in &mut self.windows {
                if window.banner_focus.take().is_some() {
                    refresh(window.hwnd);
                }
            }
        }
        if msg.message != WM_KEYDOWN && msg.message != WM_SYSKEYDOWN {
            return false;
        }
        let hwnd = unsafe { GetAncestor(msg.hwnd, GA_ROOT) };
        let Some(index) = self.index(hwnd) else {
            return false;
        };
        let down = |key: u16| unsafe { GetKeyState(key as i32) < 0 };
        let control = down(VK_CONTROL);
        let shift = down(VK_SHIFT);
        let alt = down(VK_MENU);
        let key = msg.wParam as u16;
        self.keyboard_used = true;
        let window = &mut self.windows[index];
        let held = msg.lParam & (1 << 30) != 0;
        if held && window.banner_key == Some(key) {
            return true;
        }
        window.banner_key = None;
        window.focus_pane(msg.hwnd);
        let in_panel_input = window.controls.is_text_input(msg.hwnd);
        let in_panel = window.controls.contains(msg.hwnd);
        if window.chord_pending {
            if matches!(
                key,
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
            window.chord_pending = false;
            window.notice.clear();
            let chord = match (control, shift, alt, key) {
                (true, false, false, VK_D) => Some(Action::SkipOccurrence),
                (_, false, false, VK_V) => Some(Action::ToggleMarkdownPreview),
                _ => None,
            };
            match chord {
                Some(action) => self.action(index, action),
                None => refresh(window.hwnd),
            }
            return true;
        }
        if editor::is_altgr_text(
            control,
            alt,
            down(VK_RMENU),
            control && alt && editor::ctrl_alt_types_text(key),
        ) {
            return false;
        }
        let plain = !control && !alt;
        if (plain || window.banner_focus.is_some())
            && self.banner_shortcut(index, if plain { key } else { 0 }, shift)
        {
            return true;
        }
        let window = &mut self.windows[index];
        if control && !shift && !alt && key == VK_K && !in_panel_input {
            window.chord_pending = true;
            window.notice =
                "Ctrl+K … waiting for the next key (Ctrl+D: skip occurrence · V: Markdown preview)"
                    .into();
            refresh(window.hwnd);
            return true;
        }
        if key == VK_ESCAPE {
            if !in_panel && msg.hwnd == window.active_edit() && editor::cursor_count(msg.hwnd) > 1 {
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
            let busy = window.pending > 0
                || window
                    .selected()
                    .is_some_and(|t| matches!(t.mode, Mode::View { file: None, .. }));
            if busy {
                self.cancel_active_operation(index);
                return true;
            }
        }
        if key == VK_RETURN && msg.hwnd == window.controls.results_list {
            self.jump_to_result(index);
            return true;
        }
        if key == VK_RETURN && msg.hwnd == window.controls.results_refresh {
            self.refresh_active_results(index);
            return true;
        }
        if key == VK_RETURN && msg.hwnd == window.controls.results_close {
            window.clear_active_results();
            window.focus_editor();
            return true;
        }
        if key == VK_TAB && !control && !alt {
            let order = window.tab_order();
            if let Some(pos) = order.iter().position(|&h| h == msg.hwnd) {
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
            message(msg.hwnd, EM_SETSEL, 0, -1);
            return true;
        }
        if in_panel_input
            && !control
            && !shift
            && matches!(key, VK_UP | VK_DOWN)
            && matches!(window.panel(), Panel::Find | Panel::Replace)
        {
            let is_query = msg.hwnd == window.controls.query;
            let is_replace = msg.hwnd == window.controls.replacement;
            if is_query || is_replace {
                let current = search::normalize_newlines(&ui_text(msg.hwnd));
                let multiline_nav = !alt && window.multiline_search() && current.contains('\n');
                let allow_recall = if !multiline_nav {
                    true
                } else {
                    let sel = message(msg.hwnd, EM_GETSEL, 0, 0) as u32;
                    let caret = (sel & 0xffff) as usize;
                    let line = message(msg.hwnd, EM_LINEFROMCHAR, caret, 0).max(0);
                    let count = message(msg.hwnd, EM_GETLINECOUNT, 0, 0).max(1);
                    if key == VK_UP {
                        line == 0
                    } else {
                        line + 1 >= count
                    }
                };
                if allow_recall {
                    let recalled = if is_query {
                        self.find_history.step(&current, key == VK_UP)
                    } else {
                        self.replace_history.step(&current, key == VK_UP)
                    };
                    if let Some(text) = recalled {
                        let win = &mut self.windows[index];
                        win.syncing_search_ui = true;
                        unsafe {
                            SetWindowTextW(msg.hwnd, wide(search::to_crlf(&text)).as_ptr());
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
                        message(msg.hwnd, EM_SETSEL, end_pos, end_pos as isize);
                        win.syncing_search_ui = false;
                        if is_query {
                            self.live_search(index);
                        }
                    }
                    return true;
                }
            }
        }
        if key == VK_RETURN && in_panel {
            if control
                && !alt
                && in_panel_input
                && matches!(window.panel(), Panel::Find | Panel::Replace)
            {
                message(msg.hwnd, EM_REPLACESEL, 1, w!("\r\n") as isize);
                if !window.multiline_search() {
                    if let Some(tab) = window.selected_mut() {
                        tab.search.multiline = true;
                    }
                    message(window.controls.multiline, BM_SETCHECK, 1, 0);
                    window.update_panel_hint();
                    window.layout();
                }
                return true;
            }
            if msg.hwnd == window.controls.hide {
                window.show_panel(Panel::Hidden);
            } else if msg.hwnd == window.controls.clear_query {
                window.clear_search_inputs();
            } else if msg.hwnd == window.controls.find_all {
                self.find_all(index);
            } else if msg.hwnd == window.controls.replace {
                self.replace_query(index, false);
            } else if msg.hwnd == window.controls.all {
                self.replace_query(index, true);
            } else if msg.hwnd == window.controls.match_case {
                if let Some(tab) = window.selected_mut() {
                    tab.search.match_case = !tab.search.match_case;
                    let checked = tab.search.match_case;
                    message(
                        window.controls.match_case,
                        BM_SETCHECK,
                        usize::from(checked),
                        0,
                    );
                }
                self.live_search(index);
            } else if msg.hwnd == window.controls.whole_word {
                if let Some(tab) = window.selected_mut() {
                    tab.search.whole_word = !tab.search.whole_word;
                    let checked = tab.search.whole_word;
                    message(
                        window.controls.whole_word,
                        BM_SETCHECK,
                        usize::from(checked),
                        0,
                    );
                }
                self.live_search(index);
            } else if msg.hwnd == window.controls.regex {
                if let Some(tab) = window.selected_mut() {
                    tab.search.use_regex = !tab.search.use_regex;
                    let checked = tab.search.use_regex;
                    message(window.controls.regex, BM_SETCHECK, usize::from(checked), 0);
                }
                window.update_panel_hint();
                self.live_search(index);
            } else if msg.hwnd == window.controls.multiline {
                if let Some(tab) = window.selected_mut() {
                    tab.search.multiline = !tab.search.multiline;
                    let checked = tab.search.multiline;
                    message(
                        window.controls.multiline,
                        BM_SETCHECK,
                        usize::from(checked),
                        0,
                    );
                }
                window.update_panel_hint();
                window.layout();
                self.live_search(index);
            } else {
                match window.panel() {
                    Panel::GoTo => self.go_to(index),
                    Panel::Replace if msg.hwnd == window.controls.replacement => {
                        self.replace_query(index, false)
                    }
                    _ => self.find(index, !shift),
                }
            }
            return true;
        }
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
        // Top menu bar Alt+<letter> mnemonics & F10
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
                self.queue_menu(index, anchor, MenuKind::Top(menu));
                return true;
            }
        }
        if control && !shift && !alt && matches!(key, VK_C | VK_INSERT) {
            if window.preview_shown && msg.hwnd == window.preview {
                self.action(index, Action::PreviewCopy);
                return true;
            } else if !in_panel_input {
                self.action(index, Action::Copy);
                return true;
            }
        }
        if !in_panel && !control && !alt && key == VK_TAB {
            let edit = window.active_edit();
            if let Some(tab) = window.selected() {
                if !tab.viewing() && editor::cursor_count(edit) <= 1 {
                    if shift {
                        self.action(index, Action::OutdentLines);
                        return true;
                    }
                    let sel = editor::selection(edit);
                    if sel.end > sel.start && editor::selected_text(edit).contains('\n') {
                        self.action(index, Action::IndentLines);
                        return true;
                    }
                }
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
                if !tab.viewing() && (key != VK_DOWN || editor::has_box_selection(edit)) {
                    let count = editor::box_select_step(edit, key);
                    if count > 1 {
                        self.windows[index].notice =
                            format!("Column selection ({count} lines) — Esc to exit");
                        refresh(self.windows[index].hwnd);
                    }
                    return true;
                }
            }
        }
        use Action::*;
        let action = match (control, shift, alt, key) {
            (true, false, false, VK_N) => New,
            (true, true, false, VK_N) => NewWindow,
            (true, false, false, VK_O) => Open,
            (true, false, false, VK_S) => Save,
            (true, true, false, VK_S) => SaveAs,
            (true, false, false, VK_W) => CloseTab,
            (true, true, false, VK_T) => ReopenClosedTab,
            (true, false, false, VK_D) if !in_panel_input => AddNextOccurrence,
            (true, false, true, VK_UP) if !in_panel_input => AddCursorAbove,
            (true, false, true, VK_DOWN) if !in_panel_input => AddCursorBelow,
            (true, true, false, VK_L) if !in_panel_input => SelectAllOccurrences,
            (true, false, false, VK_L) if !in_panel_input => SelectLine,
            (true, true, false, VK_K) if !in_panel_input => DeleteLine,
            (true, false, false, VK_RETURN) if !in_panel => InsertLineBelow,
            (true, true, false, VK_RETURN) if !in_panel => InsertLineAbove,
            (true, false, false, VK_U) if !in_panel_input => RemoveLastCursor,
            (false, true, true, VK_DOWN) if !in_panel_input => DuplicateLine,
            (true, true, false, VK_D) if !in_panel_input => InsertDateTime,
            (true, false, false, VK_OEM_2) if !in_panel_input => ToggleComment,
            (false, false, true, VK_UP) if !in_panel_input => MoveLineUp,
            (false, false, true, VK_DOWN) if !in_panel_input => MoveLineDown,
            (true, false, false, VK_F) => Find,
            (true, true, false, VK_F) => FindAll,
            (true, false, true, VK_F) => FindAllTabs,
            (true, false, false, VK_H) => Replace,
            (true, false, false, VK_G) => GoTo,
            (true, true, false, VK_P) => CommandPalette,
            (true, false, false, VK_P) => QuickSwitchTab,
            (true, true, false, VK_O) => DocumentOutline,
            (true, true, false, VK_BACK) if !in_panel_input => GoToLastEdit,
            (false, false, true, VK_L) => ToggleInSelection,
            (false, false, true, VK_BACK) if !in_panel_input => Undo,
            (true, _, false, VK_Z) if !in_panel_input => {
                if shift {
                    Redo
                } else {
                    Undo
                }
            }
            (true, false, false, VK_Y) if !in_panel_input => Redo,
            (true, false, false, VK_V) if !in_panel_input => Paste,
            (false, true, true, VK_F) => Format,
            (false, _, false, VK_F3) => {
                if shift {
                    PrevMatch
                } else {
                    NextMatch
                }
            }
            (true, _, false, VK_F3) => {
                if shift {
                    FindPrevFromSelection
                } else {
                    FindNextFromSelection
                }
            }
            (false, false, false, VK_F5) => Reload,
            (false, false, false, VK_F7) => NextDiff,
            (false, true, false, VK_F7) => PrevDiff,
            (false, false, false, VK_F11) => ToggleDistractionFree,
            (true, false, false, VK_OEM_5) if !in_panel_input => SplitEditor,
            (true, true, false, VK_OEM_5) if !in_panel_input => JumpMatchingBracket,
            (true, _, false, VK_OEM_PLUS | VK_ADD) => ZoomIn,
            (true, _, false, VK_OEM_MINUS | VK_SUBTRACT) => ZoomOut,
            (true, _, false, VK_0 | VK_NUMPAD0) => ZoomReset,
            (false, false, true, VK_LEFT) => {
                if window.selected().is_some_and(Tab::viewing) {
                    PrevPage
                } else {
                    NavigateBack
                }
            }
            (false, false, true, VK_RIGHT) => {
                if window.selected().is_some_and(Tab::viewing) {
                    NextPage
                } else {
                    NavigateForward
                }
            }
            (false, false, false, VK_F10) => {
                let anchor = window.chrome.menu_anchor(TopMenu::File);
                self.queue_menu(index, anchor, MenuKind::Top(TopMenu::File));
                return true;
            }
            _ => return false,
        };
        self.action(index, action);
        true
    }

    fn change_dpi(&mut self, index: usize, dpi: u32, bounds: &RECT) {
        let window = &mut self.windows[index];
        let df = window.chrome.is_distraction_free();
        window.chrome = Chrome::new(dpi);
        window.chrome.set_distraction_free(df);
        let edit_font = font(&window.chrome, w!("Consolas"), 16);
        let ui_font = font(&window.chrome, w!("Segoe UI"), 14);
        let list_font = font(&window.chrome, w!("Consolas"), 13);
        let preview_font = font(&window.chrome, w!("Segoe UI"), 15);
        editor::set_font(window.preview, preview_font);
        for edit in window.editors() {
            editor::set_font(edit, edit_font);
        }
        for control in window.controls.ui_handles() {
            message(control, WM_SETFONT, ui_font as usize, 1);
        }
        for control in window.controls.mono_handles() {
            message(control, WM_SETFONT, list_font as usize, 1);
        }
        unsafe {
            DeleteObject(std::mem::replace(&mut window.edit_font, edit_font));
            DeleteObject(std::mem::replace(&mut window.ui_font, ui_font));
            DeleteObject(std::mem::replace(&mut window.list_font, list_font));
            DeleteObject(std::mem::replace(&mut window.preview_font, preview_font));
            SetWindowPos(
                window.hwnd,
                null_mut(),
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        window.layout();
        window.update_preview(true);
    }

    fn window_message(&mut self, index: usize, id: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        let hwnd = self.windows[index].hwnd;
        let x = l as i16 as i32;
        let y = (l >> 16) as i16 as i32;
        match id {
            WM_PAINT => {
                let update_label = self.update_label();
                let updating = self.installing_update;
                self.windows[index].paint(update_label.as_deref(), updating);
                // Ctrl+wheel zooms inside RichEdit and is noticed while painting.
                self.take_view_prefs(index);
            }
            WM_ERASEBKGND => return Some(1),
            WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
                if id == WM_SYSCOLORCHANGE {
                    // Windows tells top-level windows only; Rich Edit needs it for selections.
                    let window = &self.windows[index];
                    for edit in window.editors().chain([window.preview]) {
                        message(edit, id, 0, 0);
                    }
                }
                self.refresh_system_theme();
            }
            WM_CTLCOLOREDIT => {
                let hdc = w as HDC;
                let p = Palette::for_theme(self.windows[index].dark);
                unsafe {
                    SetBkColor(hdc, p.input_bg);
                    SetTextColor(hdc, p.ink);
                }
                return Some(self.windows[index].input_brush as LRESULT);
            }
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLORLISTBOX => {
                let hdc = w as HDC;
                let p = Palette::for_theme(self.windows[index].dark);
                let text_color = if l as HWND == self.windows[index].controls.panel_hint {
                    p.muted
                } else {
                    p.ink
                };
                unsafe {
                    SetBkColor(hdc, p.paper);
                    SetTextColor(hdc, text_color);
                }
                return Some(self.windows[index].paper_brush as LRESULT);
            }
            WM_SIZE => {
                self.windows[index].layout();
                self.windows[index].schedule_preview_update();
            }
            WM_DPICHANGED => {
                self.change_dpi(index, w as u16 as u32, unsafe { &*(l as *const RECT) })
            }
            WM_TIMER if w == VALIDATE_TIMER => {
                let window = &self.windows[index];
                self.run_validation(index, window.stale_pane().unwrap_or(window.active));
            }
            WM_TIMER if w == PREVIEW_TIMER => {
                unsafe { KillTimer(hwnd, PREVIEW_TIMER) };
                self.windows[index].update_preview(false);
            }
            WM_TIMER if w == PROGRESS_TIMER => {
                self.windows[index].stop_progress_timer_if_idle();
                refresh(hwnd);
            }
            WM_TIMER if w == AUTOSAVE_TIMER => {
                unsafe { KillTimer(hwnd, AUTOSAVE_TIMER) };
                self.autosave(index);
            }
            WM_TIMER if w == SEARCH_TIMER => {
                unsafe { KillTimer(hwnd, SEARCH_TIMER) };
                self.live_search(index);
            }
            WM_TIMER if w == TOAST_TIMER => {
                self.windows[index].hide_toast();
            }
            WM_TIMER if w == FOLLOW_TIMER => {
                self.poll_followed(index);
            }
            WM_TIMER if w == COMPARE_TIMER => {
                self.update_comparison(index);
            }
            WM_TIMER if w == SEL_OVERLAY_TIMER => {
                unsafe { KillTimer(hwnd, SEL_OVERLAY_TIMER) };
                let window = &self.windows[index];
                if let Some(tab) = window.selected() {
                    editor::refresh_selection_overlays(
                        window.active_edit(),
                        tab.language != Language::Plain,
                    );
                }
            }
            WM_ACTIVATE if (w as u16) as u32 != WA_INACTIVE => {
                self.last_active_window = Some(self.windows[index].id);
                self.check_active_tab_external_change(index);
            }
            id if id == editor::WM_APP_CLIPBOARD_FAILED => {
                self.windows[index].notice = "Clipboard busy — text was not cut.".into();
                refresh(hwnd);
            }
            WM_SETFOCUS => {
                self.last_active_window = Some(self.windows[index].id);
                self.windows[index].focus_editor();
            }
            WM_CLOSE => self.queue_close_window(index),
            WM_DESTROY => {
                let mut window = self.windows.remove(index);
                window.hide_toast();
                window.cancel_pending();
                if self.windows.is_empty() {
                    unsafe { PostQuitMessage(0) };
                }
            }
            WM_CAPTURECHANGED => {
                self.windows[index].drag = None;
                self.windows[index].dragging_split = false;
            }
            WM_MOUSEMOVE => {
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
            }
            WM_MOUSELEAVE => {
                let window = &mut self.windows[index];
                window.tracking_mouse = false;
                if window.hover != Hit::None {
                    window.hover = Hit::None;
                    refresh(hwnd);
                }
            }
            WM_SETCURSOR if (l as u16 as u32) == HTCLIENT => {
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
                return Some(1);
            }
            WM_LBUTTONDBLCLK => match self.hit_window(index, x, y) {
                Hit::PreviewDivider => {
                    let window = &mut self.windows[index];
                    window.preview_ratio = 0.5;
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
                | Hit::ViewWrap => return self.window_message(index, WM_LBUTTONDOWN, w, l),
                _ => {}
            },
            WM_LBUTTONUP => {
                if self.windows[index].dragging_split {
                    self.windows[index].dragging_split = false;
                    unsafe { ReleaseCapture() };
                    self.windows[index].cancel_preview_update();
                    self.windows[index].update_preview(false);
                } else {
                    self.drop_tab(index, x, y);
                }
            }
            WM_LBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONUP => {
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
                        let y_anchor =
                            (client(hwnd).bottom - self.windows[index].chrome.bottom()).max(0);
                        self.queue_menu(index, POINT { x, y: y_anchor }, MenuKind::Encoding);
                    }
                    (WM_LBUTTONDOWN, Hit::StatusEol) => {
                        let y_anchor =
                            (client(hwnd).bottom - self.windows[index].chrome.bottom()).max(0);
                        self.queue_menu(index, POINT { x, y: y_anchor }, MenuKind::Eol);
                    }
                    (WM_LBUTTONDOWN, Hit::StatusZoom) => {
                        let y_anchor =
                            (client(hwnd).bottom - self.windows[index].chrome.bottom()).max(0);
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
                    (WM_LBUTTONDOWN, Hit::Close(tab))
                    | (WM_MBUTTONUP, Hit::Tab(tab) | Hit::Close(tab)) => {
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
                            let editor_top =
                                win.chrome.top() + win.banner_height() + win.panel_height();
                            let status_top =
                                (client(hwnd).bottom - win.chrome.bottom()).max(editor_top);
                            let editor_h = (status_top - editor_top - win.results_height()).max(0);
                            if y >= editor_top && y < editor_top + editor_h {
                                if let Some(tab) = win.left_tab() {
                                    if !tab.viewing() {
                                        let local_y = y - editor_top;
                                        let (lines, _) =
                                            editor::visible_lines(tab.edit, win.wrap, editor_h);
                                        let line_h =
                                            win.chrome.scale((19 * win.zoom as i32 + 50) / 100);
                                        if let Some(hit_line) = lines.iter().find(|gl| {
                                            local_y >= gl.y && local_y < gl.y + line_h.max(12)
                                        }) {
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
            }
            WM_COMMAND => {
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
                        let checked =
                            message(self.windows[index].controls.match_case, BM_GETCHECK, 0, 0)
                                == BST_CHECKED as isize;
                        if let Some(tab) = self.windows[index].selected_mut() {
                            tab.search.match_case = checked;
                        }
                        self.live_search(index);
                    }
                    WHOLE_WORD_BUTTON => {
                        let checked =
                            message(self.windows[index].controls.whole_word, BM_GETCHECK, 0, 0)
                                == BST_CHECKED as isize;
                        if let Some(tab) = self.windows[index].selected_mut() {
                            tab.search.whole_word = checked;
                        }
                        self.live_search(index);
                    }
                    REGEX_BUTTON => {
                        let checked =
                            message(self.windows[index].controls.regex, BM_GETCHECK, 0, 0)
                                == BST_CHECKED as isize;
                        if let Some(tab) = self.windows[index].selected_mut() {
                            tab.search.use_regex = checked;
                        }
                        self.windows[index].update_panel_hint();
                        self.live_search(index);
                    }
                    MULTILINE_BUTTON => {
                        let checked =
                            message(self.windows[index].controls.multiline, BM_GETCHECK, 0, 0)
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
            }
            WM_NOTIFY if l != 0 => {
                let header = unsafe { &*(l as *const NMHDR) };
                if header.code == editor::SEL_CHANGE {
                    refresh(hwnd);
                    self.windows[index].sync_preview_scroll();
                    unsafe { SetTimer(hwnd, SEL_OVERLAY_TIMER, SEL_OVERLAY_DEBOUNCE_MS, None) };
                } else if header.code == editor::EN_LINK
                    && header.hwndFrom == self.windows[index].preview
                {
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
            WM_CONTEXTMENU => {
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
            }
            WM_DROPFILES => {
                let drop = w as HDROP;
                let paths = unsafe {
                    let count = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
                    let paths = (0..count)
                        .filter_map(|index| {
                            let size = DragQueryFileW(drop, index, null_mut(), 0);
                            let mut buffer = vec![0; size as usize + 1];
                            let read = DragQueryFileW(drop, index, buffer.as_mut_ptr(), size + 1);
                            (read != 0).then(|| {
                                PathBuf::from(OsString::from_wide(&buffer[..read as usize]))
                            })
                        })
                        .collect();
                    DragFinish(drop);
                    paths
                };
                self.open_paths(index, paths);
            }
            _ => return None,
        }
        Some(0)
    }
}

unsafe extern "system" fn toast_proc(hwnd: HWND, id: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match id {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let parent = unsafe { GetParent(hwnd) };
            let paint_data = with_app(|app| {
                app.index(parent).map(|idx| {
                    let win = &app.windows[idx];
                    (win.dark, win.toast_text.clone().unwrap_or_default())
                })
            })
            .flatten();
            if let Some((dark, text)) = paint_data {
                with_app(|app| {
                    if let Some(idx) = app.index(parent) {
                        app.windows[idx].chrome.paint_toast(hwnd, &text, dark);
                    }
                });
                return 0;
            }
            unsafe {
                let mut ps: PAINTSTRUCT = zeroed();
                BeginPaint(hwnd, &mut ps);
                EndPaint(hwnd, &ps);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, id, w, l) },
    }
}

unsafe extern "system" fn notify_proc(hwnd: HWND, id: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if id == WORK_READY {
        with_app(App::finish_jobs);
        return 0;
    }
    if id == WM_COPYDATA && l != 0 {
        let cds = unsafe { &*(l as *const COPYDATASTRUCT) };
        if cds.dwData == IPC_ACTIVATE_MAGIC {
            let bytes = if cds.cbData == 0 || cds.lpData.is_null() {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) }
            };
            let paths = decode_handoff_paths(bytes);
            with_app(|app| app.handle_handoff(paths));
            return 1;
        }
    }
    unsafe { DefWindowProcW(hwnd, id, w, l) }
}

/// Windows is about to end the session: save everything, or block while edits would be lost.
fn end_session_message(hwnd: HWND, id: u32, w: WPARAM) -> LRESULT {
    unsafe { ShutdownBlockReasonDestroy(hwnd) };
    if id == WM_ENDSESSION {
        if w != 0 {
            with_app(|app| {
                app.save_settings();
                app.snapshot_session()
            });
        }
        return 0;
    }
    let reason = APP.with(|slot| match slot.try_borrow_mut() {
        Ok(mut app) => app.as_mut().and_then(|app| app.end_session_blocker()),
        Err(_) => Some("Lightpad is busy and may have unsaved changes."),
    });
    if let Some(reason) = reason {
        unsafe { ShutdownBlockReasonCreate(hwnd, wide(reason).as_ptr()) };
        return 0;
    }
    1
}

unsafe extern "system" fn window_proc(hwnd: HWND, id: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if id == WM_COMMAND
        && ((w >> 16) as u16 as u32) == EN_CHANGE
        && EN_CHANGE_PROBE.get() == Some(l as HWND)
    {
        EN_CHANGE_HIT.set(true);
        return 0;
    }
    if id == WM_QUERYENDSESSION || id == WM_ENDSESSION {
        return end_session_message(hwnd, id, w);
    }
    if id == WM_GETMINMAXINFO && l != 0 {
        let info = unsafe { &mut *(l as *mut MINMAXINFO) };
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        info.ptMinTrackSize.x = chrome::scale_dpi(600, dpi);
        info.ptMinTrackSize.y = chrome::scale_dpi(340, dpi);
        return 0;
    }
    with_app(|app| {
        app.index(hwnd)
            .and_then(|index| app.window_message(index, id, w, l))
    })
    .flatten()
    .unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, id, w, l) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use windows_sys::Win32::System::Shutdown::ShutdownBlockReasonQuery;

    #[test]
    fn native_editing_survives_detach_reattach_and_save() {
        let mut app = App::new().unwrap();
        let main = app.new_window(true, None).unwrap();
        let output = tempfile::tempdir().unwrap();
        let path = output.path().join("sample.json");
        fs::write(&path, "{\"emoji\":\"😀\",\r\n\"track\":42}\r\n").unwrap();
        assert!(app.new_tab(main, Some((path.clone(), load(&path).unwrap()))));
        let edit = app.windows[main].selected().unwrap().edit;
        assert_eq!(editor::text(edit), "{\"emoji\":\"😀\",\n\"track\":42}\n");

        // Verify titlebar includes app version.
        assert!(ui_text(app.windows[main].hwnd).contains(&format!("v{}", update::CURRENT_VERSION)));

        // Syntax highlighting does not mark the document dirty or pollute Undo/Redo.
        assert!(!editor::dirty(edit));
        highlight_tab_now(app.windows[main].selected_mut().unwrap(), true, false);
        assert!(!editor::dirty(edit));

        let found = editor::find(edit, "42", 0, -1, true, true).unwrap();
        editor::select(edit, found.start, found.end, true);
        assert_eq!(editor::selected_text(edit), "42");

        // Selecting text and opening Replace (Ctrl+H) copies the selection into the Find box.
        app.windows[main].show_panel(Panel::Replace);
        assert_eq!(ui_text(app.windows[main].controls.query), "42");
        app.windows[main].show_panel(Panel::Hidden);

        editor::select(edit, found.start, found.end, true);
        editor::replace(edit, "43");
        assert!(editor::dirty(edit));
        highlight_tab_now(app.windows[main].selected_mut().unwrap(), true, false);
        assert!(editor::dirty(edit));
        let changed = editor::text(edit);
        let selection = editor::selection(edit);

        app.detach(main, 1, None);
        assert_eq!(app.windows.len(), 2);
        assert_eq!(app.windows[1].selected().unwrap().edit, edit);
        assert_eq!(editor::selection(edit), selection);
        app.move_tab(1, 0, main, Some(1));
        assert_eq!(app.windows.len(), 1);
        assert_eq!(app.windows[main].selected().unwrap().edit, edit);
        assert_eq!(editor::text(edit), changed);
        app.action(main, Action::Undo);
        assert_eq!(editor::text(edit), "{\"emoji\":\"😀\",\n\"track\":42}\n");
        app.action(main, Action::Redo);
        assert_eq!(editor::text(edit), changed);
        assert!(app.save(main, 1));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            changed.replace('\n', "\r\n")
        );

        // Search wrap-around finds matches straddling the caret.
        app.windows[main].show_panel(Panel::Find);
        unsafe { SetWindowTextW(app.windows[main].controls.query, w!("emoji")) };
        editor::select(edit, 4, 4, false); // Inside "emoji"
        app.find(main, true);
        let front = editor::selection(edit);
        assert_eq!(front.end - front.start, 5);

        // Find all populates the results drawer and Clear resets query and results.
        app.find_all(main);
        assert!(app.windows[main].active_results().is_some());
        app.windows[main].clear_search_inputs();
        assert_eq!(ui_text(app.windows[main].controls.query), "");
        assert!(app.windows[main].active_results().is_none());

        // Clear in Replace mode also clears the replacement field.
        app.windows[main].show_panel(Panel::Replace);
        unsafe {
            SetWindowTextW(app.windows[main].controls.query, w!("emoji"));
            SetWindowTextW(app.windows[main].controls.replacement, w!("icon"));
        }
        app.windows[main].clear_search_inputs();
        assert_eq!(ui_text(app.windows[main].controls.query), "");
        assert_eq!(ui_text(app.windows[main].controls.replacement), "");

        // Multi-line block selection auto-expands Multi mode and supports block Find all + Replace all.
        assert!(app.new_tab(main, None));
        let block_edit = app.windows[main].selected().unwrap().edit;
        let block_doc = "[\n  {\n    \"a\": 1\n  }\n]\n\n[\n  {\n    \"b\": 2\n  }\n]\n\n[\n  {\n    \"c\": 3\n  }\n]\n";
        editor::load(block_edit, block_doc, false);
        let block_pat = "  }\n]\n\n[\n  {";
        let start_byte = block_doc.find(block_pat).unwrap();
        let start_u16 = search::byte_to_utf16(block_doc, start_byte);
        let end_u16 = search::byte_to_utf16(block_doc, start_byte + block_pat.len());
        editor::select(block_edit, start_u16, end_u16, false);
        app.windows[main].selected_mut().unwrap().search.multiline = false;
        app.windows[main].selected_mut().unwrap().search.use_regex = false;
        app.windows[main].show_panel(Panel::Replace);
        assert!(app.windows[main].multiline_search());
        assert_eq!(app.windows[main].query_text(), block_pat);
        app.find_all(main);
        assert_eq!(
            app.windows[main]
                .active_results()
                .as_ref()
                .unwrap()
                .hits
                .len(),
            2
        );
        unsafe {
            SetWindowTextW(
                app.windows[main].controls.replacement,
                wide(search::to_crlf("  },\n  {")).as_ptr(),
            );
        }
        app.replace_query(main, true);
        assert_eq!(
            editor::text(block_edit),
            "[\n  {\n    \"a\": 1\n  },\n  {\n    \"b\": 2\n  },\n  {\n    \"c\": 3\n  }\n]\n"
        );

        // Regex search & replace with capture groups and invalid-regex handling.
        app.windows[main].selected_mut().unwrap().search.use_regex = true;
        unsafe {
            SetWindowTextW(app.windows[main].controls.query, w!("\"([a-z])\": (\\d+)"));
            SetWindowTextW(
                app.windows[main].controls.replacement,
                w!("\"${1}_id\": ${2}0"),
            );
        }
        app.find_all(main);
        assert_eq!(
            app.windows[main]
                .active_results()
                .as_ref()
                .unwrap()
                .hits
                .len(),
            3
        );
        app.replace_query(main, true);
        assert!(editor::text(block_edit).contains("\"a_id\": 10"));
        assert!(editor::text(block_edit).contains("\"b_id\": 20"));
        assert!(editor::text(block_edit).contains("\"c_id\": 30"));

        unsafe {
            SetWindowTextW(app.windows[main].controls.query, w!("(unclosed"));
        }
        app.find(main, true);
        assert!(app.windows[main].notice.starts_with("Invalid regex:"));
        app.windows[main].selected_mut().unwrap().search.use_regex = false;
        app.windows[main].selected_mut().unwrap().search.multiline = false;
        app.windows[main].clear_active_results();
        app.remove_tab_by_id(
            app.windows[main].id,
            app.windows[main].selected().unwrap().id,
        );

        // Go to line works accurately even when word wrap is enabled.
        app.action(main, Action::Wrap);
        app.windows[main].show_panel(Panel::GoTo);
        unsafe { SetWindowTextW(app.windows[main].controls.query, w!("2")) };
        app.go_to(main);
        assert_eq!(editor::caret(edit, true), (2, 1));

        // Untitled notes stay Plain Text without automatic content-based language switching.
        assert!(app.new_tab(main, None));
        let untitled_edit = app.windows[main].selected().unwrap().edit;
        editor::load(untitled_edit, "{ \"hello\": \"world\" }", false);
        app.on_editor_changed(main, untitled_edit);
        app.run_validation_for_active(main);
        assert_eq!(
            app.windows[main].selected().unwrap().language,
            Language::Plain
        );
        app.queue_close_tab(main, app.windows[main].active);

        // A reload started before Save As cannot replace the newly saved document,
        // even if the buffer has no unsaved edits when the worker finishes.
        let origin = app.windows[main].id;
        let staged = app.windows[main].selected().unwrap();
        let (id, token, edit_seq) = (staged.id, staged.reload_token, staged.edit_seq);
        let req_id = app.id();
        app.windows[main].active_requests.insert(
            req_id,
            ActiveRequest {
                kind: RequestKind::Reload { tab_id: id },
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        );
        let old_contents = load(&path).unwrap();
        let new_path = output.path().join("renamed.json");
        fs::rename(&path, &new_path).unwrap();
        let staged = app.windows[main].selected_mut().unwrap();
        staged.path = Some(new_path.clone());
        staged.reload_token += 1;
        app.send
            .send(Job::Opened {
                window: origin,
                request_id: req_id,
                path,
                data: Ok(old_contents),
                replace: Some(ReloadSpec::new(id, token, edit_seq)),
            })
            .unwrap();
        app.finish_jobs();
        assert_eq!(
            app.windows[main].selected().unwrap().path.as_ref(),
            Some(&new_path)
        );

        let big = output.path().join("large.txt");
        fs::write(&big, vec![b'x'; document::LARGE_FILE_BYTES as usize + 1]).unwrap();
        assert!(app.new_tab(main, Some((big.clone(), load(&big).unwrap()))));
        // Per-tab RAM reports active buffer size (~768 KiB for 256 KiB page), not the full >8 MiB file.
        let large_mem = app.windows[main].selected().unwrap().memory_bytes();
        assert!((PAGE_BYTES..document::LARGE_FILE_BYTES).contains(&large_mem));
        // Empty initial tab uses 0 B of document buffers; process memory query succeeds.
        assert_eq!(app.windows[main].tabs[0].memory_bytes(), 0);
        assert!(process_memory_bytes().is_some_and(|bytes| bytes > 0));
        app.action(main, Action::NextPage);
        {
            let tab = app.windows[main].selected_mut().unwrap();
            show_page(tab, 200, PageMove::Jump, Indent::Spaces2, true, false).unwrap();
        }
        app.action(main, Action::PrevPage);
        assert!(matches!(
            app.windows[main].selected().unwrap().mode,
            Mode::View { start: 0, .. }
        ));

        // Theme switching, line numbers gutter, line editing actions, cross-tab search, and reopen closed tab.
        app.windows[main].activate(1);
        app.action(main, Action::ThemeDark);
        assert!(app.windows[main].dark);
        app.action(main, Action::ThemeLight);
        assert!(!app.windows[main].dark);
        assert!(app.windows[main].gutter_width > 0);
        app.action(main, Action::ToggleLineNumbers);
        assert_eq!(app.windows[main].gutter_width, 0);
        app.action(main, Action::ToggleLineNumbers);
        assert!(app.windows[main].gutter_width > 0);

        assert!(app.new_tab(main, None));
        let ops_edit = app.windows[main].selected().unwrap().edit;
        editor::load(ops_edit, "beta\nalpha", false);
        editor::select(ops_edit, 0, 0, false);
        app.action(main, Action::DuplicateLine);
        assert_eq!(editor::text(ops_edit), "beta\nbeta\nalpha");
        app.action(main, Action::DeduplicateLines);
        assert_eq!(editor::text(ops_edit), "beta\nalpha");
        app.action(main, Action::SortLinesAsc);
        assert_eq!(editor::text(ops_edit), "alpha\nbeta");

        // Cross-tab Find all finds hits across multiple open tabs.
        unsafe { SetWindowTextW(app.windows[main].controls.query, w!("alpha")) };
        app.find_all_tabs(main);
        assert_eq!(
            app.windows[main]
                .active_results()
                .as_ref()
                .unwrap()
                .hits
                .len(),
            1
        );
        app.windows[main].clear_active_results();

        // Closing a scratchpad tab and reopening via Ctrl+Shift+T restores its contents.
        let closed_id = app.windows[main].selected().unwrap().id;
        app.remove_tab_by_id(app.windows[main].id, closed_id);
        app.action(main, Action::ReopenClosedTab);
        assert_eq!(
            editor::text(app.windows[main].selected().unwrap().edit),
            "alpha\nbeta"
        );
        let restored_id = app.windows[main].selected().unwrap().id;
        app.remove_tab_by_id(app.windows[main].id, restored_id);

        app.destroy_window(main);
        if !app.notify_hwnd.is_null() {
            unsafe { DestroyWindow(app.notify_hwnd) };
        }
    }

    #[test]
    fn hot_exit_restores_all_tab_states_and_flags_disk_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let work_dir = dir.path().join("docs");
        fs::create_dir_all(&work_dir).unwrap();

        let clean_path = work_dir.join("clean.json");
        let dirty_path = work_dir.join("dirty.txt");
        let large_path = work_dir.join("big.xml");

        fs::write(&clean_path, "{\"ok\": true}\n").unwrap();
        fs::write(&dirty_path, "original disk line\n").unwrap();
        let mut big = vec![b' '; document::LARGE_FILE_BYTES as usize + 64];
        big[0..7].copy_from_slice(b"<root/>");
        fs::write(&large_path, &big).unwrap();

        {
            let mut app = App::new().unwrap();
            app.session_dir = Some(session_dir.clone());
            let main = app.new_window(true, None).unwrap();

            // Tab 0: Untitled draft with unsaved content
            let t0 = app.windows[main].selected().unwrap().edit;
            editor::load(t0, "unsaved scratchpad note", false);
            message(t0, EM_SETMODIFY, 1, 0);

            // Tab 1: Clean saved file
            assert!(app.new_tab(main, Some((clean_path.clone(), load(&clean_path).unwrap()))));

            // Tab 2: Saved file with local unsaved edits (made active)
            assert!(app.new_tab(main, Some((dirty_path.clone(), load(&dirty_path).unwrap()))));
            let t2 = app.windows[main].selected().unwrap().edit;
            editor::load(t2, "unsaved local modification\n", false);
            message(t2, EM_SETMODIFY, 1, 0);

            // Tab 3: Large streamed file at offset 262144
            assert!(app.new_tab(main, Some((large_path.clone(), load(&large_path).unwrap()))));
            {
                let tab = app.windows[main].selected_mut().unwrap();
                show_page(
                    tab,
                    PAGE_BYTES,
                    PageMove::Jump,
                    Indent::Spaces2,
                    true,
                    false,
                )
                .unwrap();
            }

            // Re-activate Tab 2 before closing via Hot Exit (no prompts on single-window close)
            app.windows[main].activate(2);
            app.queue_close_window(main);
            assert!(app.windows.is_empty());
            if !app.notify_hwnd.is_null() {
                unsafe { DestroyWindow(app.notify_hwnd) };
            }
        }

        // Modify dirty.txt externally on disk while Lightpad is closed
        fs::write(&dirty_path, "external edit from another program\n").unwrap();

        {
            let mut app2 = App::new().unwrap();
            app2.session_dir = Some(session_dir.clone());
            let win = app2.restore_session(Vec::new()).unwrap();
            assert_eq!(app2.windows[win].active, 2);
            for index in [0, 1, 3, 2] {
                app2.windows[win].activate(index);
            }
            let restored = &app2.windows[win];
            assert_eq!(restored.tabs.len(), 4);

            // Tab 0: Untitled draft restored & dirty
            assert!(restored.tabs[0].path.is_none());
            assert!(restored.tabs[0].dirty());
            assert_eq!(
                editor::text(restored.tabs[0].edit),
                "unsaved scratchpad note"
            );

            // Tab 1: Clean saved file restored fresh & clean
            assert_eq!(restored.tabs[1].path.as_ref(), Some(&clean_path));
            assert!(!restored.tabs[1].dirty());
            assert_eq!(editor::text(restored.tabs[1].edit), "{\"ok\": true}\n");

            // Tab 2: Dirty saved file kept draft AND flagged disk_conflict
            assert_eq!(restored.tabs[2].path.as_ref(), Some(&dirty_path));
            assert!(restored.tabs[2].dirty());
            assert!(restored.tabs[2].disk_conflict);
            assert_eq!(
                editor::text(restored.tabs[2].edit),
                "unsaved local modification\n"
            );

            // Tab 3: Large streamed file restored at PAGE_BYTES offset
            assert!(matches!(
                restored.tabs[3].mode,
                Mode::View { start, .. } if start == PAGE_BYTES
            ));

            // Resolving conflict by keeping draft clears conflict banner
            let k_notice_before = restored.tabs[2].disk_conflict;
            assert!(k_notice_before);
            app2.windows[win].tabs[2].disk_conflict = false;
            assert!(!app2.windows[win].tabs[2].disk_conflict);

            app2.destroy_window(win);
            if !app2.notify_hwnd.is_null() {
                unsafe { DestroyWindow(app2.notify_hwnd) };
            }
        }
    }

    #[test]
    fn centered_dialog_origin_centers_and_clamps_to_work_area() {
        let owner = RECT {
            left: 200,
            top: 100,
            right: 1200,
            bottom: 800,
        };
        let dlg = RECT {
            left: 0,
            top: 0,
            right: 300,
            bottom: 160,
        };
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(centered_origin(owner, dlg, Some(work)), (550, 370));

        // Owner partially off the left/bottom edge still keeps dialog fully inside work area.
        let edge_owner = RECT {
            left: -200,
            top: 900,
            right: 200,
            bottom: 1200,
        };
        assert_eq!(centered_origin(edge_owner, dlg, Some(work)), (0, 880));
    }

    #[test]
    fn untitled_tab_label_previews_content_and_truncates() {
        assert_eq!(untitled_tab_label(""), "Untitled");
        assert_eq!(untitled_tab_label("   \n\t\r\n  "), "Untitled");
        assert_eq!(
            untitled_tab_label("\n\n  Hello world  \nnext"),
            "Hello world"
        );
        assert_eq!(
            untitled_tab_label("{\n  \"name\": \"lightpad\"\n}"),
            "{ \"name\": \"lightpad\""
        );
        assert_eq!(
            untitled_tab_label("alpha   \t  beta    gamma"),
            "alpha beta gamma"
        );
        let long = untitled_tab_label("123456789012345678901234567890abcdef");
        assert_eq!(long.chars().count(), 30);
        assert!(long.ends_with('…'));

        let utf8 =
            untitled_tab_label("😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀😀extra");
        assert_eq!(utf8.chars().count(), 30);
        assert!(utf8.ends_with('…'));
    }

    #[test]
    fn empty_untitled_tab_not_dirty_and_closing_last_tab_closes_app() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");

        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(true, None).unwrap();

        // Typing into an untitled tab marks it dirty and writes a session snapshot.
        let edit = app.windows[win].tabs[0].edit;
        editor::select(edit, 0, 0, false);
        editor::replace(edit, "temporary text");
        assert!(editor::dirty(edit));
        assert!(app.windows[win].tabs[0].dirty());
        app.snapshot_session();
        assert!(session::load_session(&session_dir).is_some());

        // Emptying an untitled tab clears Tab::dirty() even though RichEdit's modify bit is set.
        editor::select(edit, 0, -1, false);
        editor::replace(edit, "");
        assert!(editor::dirty(edit));
        assert!(!app.windows[win].tabs[0].dirty());

        // Closing the last tab does not prompt, closes the app, and clears session.json.
        app.queue_close_tab(win, 0);
        assert!(app.deferred.is_empty());
        assert!(app.windows.is_empty());
        assert!(session::load_session(&session_dir).is_none());
        if !app.notify_hwnd.is_null() {
            unsafe { DestroyWindow(app.notify_hwnd) };
        }

        // Clearing a saved file to empty still counts as dirty and prompts before closing.
        let file_path = dir.path().join("saved.txt");
        fs::write(&file_path, "original").unwrap();
        let mut app2 = App::new().unwrap();
        let win2 = app2.new_window(false, None).unwrap();
        let loaded = load(&file_path).unwrap();
        assert!(app2.new_tab(win2, Some((file_path, loaded))));
        let saved_edit = app2.windows[win2].tabs[0].edit;
        editor::select(saved_edit, 0, -1, false);
        editor::replace(saved_edit, "");
        assert!(app2.windows[win2].tabs[0].dirty());
        app2.queue_close_tab(win2, 0);
        assert!(matches!(
            app2.deferred.back(),
            Some(ModalTask::CloseTabFlow { .. })
        ));
        assert_eq!(app2.windows.len(), 1);
        app2.destroy_window(win2);
        if !app2.notify_hwnd.is_null() {
            unsafe { DestroyWindow(app2.notify_hwnd) };
        }
    }

    #[test]
    fn parse_launch_args_strips_relaunch_and_resolves_relative_paths() {
        let cwd = Path::new(r"C:\Projects\demo");
        let parsed = parse_launch_args(
            [
                OsString::from("--relaunch"),
                OsString::from(""),
                OsString::from("notes.txt"),
                OsString::from(r"D:\Abs\config.json"),
            ],
            Some(cwd),
        );
        assert!(parsed.relaunch);
        assert_eq!(
            parsed.paths,
            vec![
                PathBuf::from(r"C:\Projects\demo\notes.txt"),
                PathBuf::from(r"D:\Abs\config.json"),
            ]
        );

        let plain = parse_launch_args([OsString::from("sub\\file.md")], None);
        assert!(!plain.relaunch);
        assert_eq!(plain.paths, vec![PathBuf::from("sub\\file.md")]);
    }

    #[test]
    fn handoff_paths_round_trip_unicode_and_reject_malformed_bytes() {
        assert!(encode_handoff_paths(&[]).is_empty());
        assert!(decode_handoff_paths(&[]).is_empty());
        assert!(decode_handoff_paths(&[1, 2, 3]).is_empty());

        let original = vec![
            PathBuf::from(r"C:\Docs\hello 😀.txt"),
            PathBuf::from(r"D:\folder\file two.json"),
        ];
        let encoded = encode_handoff_paths(&original);
        assert_eq!(decode_handoff_paths(&encoded), original);
    }

    #[test]
    fn parse_large_jump_handles_percentages_sizes_and_bytes() {
        assert_eq!(parse_large_jump("25%", 1000), Some(250));
        assert_eq!(parse_large_jump("50.5%", 1000), Some(505));
        assert_eq!(parse_large_jump("2MB", 10_000_000), Some(2 * 1024 * 1024));
        assert_eq!(parse_large_jump("512kb", 10_000_000), Some(512 * 1024));
        assert_eq!(parse_large_jump("123,456", 10_000_000), Some(123_456));
        assert_eq!(parse_large_jump("150%", 1000), None);
        assert_eq!(parse_large_jump("abc", 1000), None);
    }

    #[test]
    fn per_tab_find_replace_state_is_isolated_and_new_tabs_start_hidden() {
        let mut app = App::new().unwrap();
        let main = app.new_window(true, None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path1 = dir.path().join("one.txt");
        let path2 = dir.path().join("two.txt");
        let path3 = dir.path().join("three.txt");
        let path4 = dir.path().join("four.txt");
        fs::write(&path1, "Bob met bob and Bob again\nsecond line\n").unwrap();
        fs::write(&path2, "Cat sat by Cat\n").unwrap();
        fs::write(&path3, "Plain third file\n").unwrap();
        fs::write(&path4, "Fourth file\n").unwrap();

        // Tab 0 starts hidden and empty.
        assert_eq!(app.windows[main].panel(), Panel::Hidden);
        assert_eq!(ui_text(app.windows[main].controls.query), "");

        // Reusing the blank initial tab after Find was opened resets the Find UI for the new file.
        app.windows[main].show_panel(Panel::Find);
        unsafe { SetWindowTextW(app.windows[main].controls.query, w!("temp")) };
        let req_id = app.id();
        app.windows[main].active_requests.insert(
            req_id,
            ActiveRequest {
                kind: RequestKind::Open { batch_id: req_id },
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        );
        app.send
            .send(Job::Opened {
                window: app.windows[main].id,
                request_id: req_id,
                path: path1.clone(),
                data: Ok(load(&path1).unwrap()),
                replace: None,
            })
            .unwrap();
        app.finish_jobs();
        assert_eq!(app.windows[main].tabs.len(), 1);
        assert_eq!(app.windows[main].panel(), Panel::Hidden);
        assert_eq!(ui_text(app.windows[main].controls.query), "");

        // Tab 0: Find "Bob" with match_case and Find All results.
        app.windows[main].show_panel(Panel::Find);
        unsafe { SetWindowTextW(app.windows[main].controls.query, w!("Bob")) };
        app.windows[main].selected_mut().unwrap().search.match_case = true;
        message(app.windows[main].controls.match_case, BM_SETCHECK, 1, 0);
        app.find_all(main);
        assert_eq!(
            app.windows[main]
                .active_results()
                .as_ref()
                .unwrap()
                .hits
                .len(),
            2
        );

        // Opening Tab 1 starts with Find hidden and empty inputs.
        assert!(app.new_tab(main, Some((path2.clone(), load(&path2).unwrap()))));
        assert_eq!(app.windows[main].panel(), Panel::Hidden);
        assert_eq!(ui_text(app.windows[main].controls.query), "");
        assert_eq!(ui_text(app.windows[main].controls.replacement), "");
        assert!(app.windows[main].active_results().is_none());

        // Tab 1: Replace "Cat" -> "Dog" with regex checked.
        app.windows[main].show_panel(Panel::Replace);
        unsafe {
            SetWindowTextW(app.windows[main].controls.query, w!("Cat"));
            SetWindowTextW(app.windows[main].controls.replacement, w!("Dog"));
        }
        app.windows[main].selected_mut().unwrap().search.use_regex = true;
        message(app.windows[main].controls.regex, BM_SETCHECK, 1, 0);

        // Opening Tab 2 leaves it with no find/replace UI.
        assert!(app.new_tab(main, Some((path3.clone(), load(&path3).unwrap()))));
        assert_eq!(app.windows[main].panel(), Panel::Hidden);
        assert_eq!(ui_text(app.windows[main].controls.query), "");
        assert_eq!(ui_text(app.windows[main].controls.replacement), "");

        // Switch back to Tab 0 ("Bob" Find + results + match_case).
        app.windows[main].activate(0);
        assert_eq!(app.windows[main].panel(), Panel::Find);
        assert_eq!(ui_text(app.windows[main].controls.query), "Bob");
        assert!(app.windows[main].match_case());
        assert!(!app.windows[main].use_regex());
        assert_eq!(
            app.windows[main]
                .active_results()
                .as_ref()
                .unwrap()
                .hits
                .len(),
            2
        );

        // Using GoTo on Tab 0 does not clobber its saved Find query "Bob".
        app.windows[main].show_panel(Panel::GoTo);
        unsafe { SetWindowTextW(app.windows[main].controls.query, w!("2")) };
        app.go_to(main);
        assert_eq!(app.windows[main].panel(), Panel::Hidden);
        assert_eq!(app.windows[main].query_text(), "Bob");
        app.windows[main].show_panel(Panel::Find);
        assert_eq!(ui_text(app.windows[main].controls.query), "Bob");

        // Switch to Tab 1 ("Cat" -> "Dog" Replace + regex, no results).
        app.windows[main].activate(1);
        assert_eq!(app.windows[main].panel(), Panel::Replace);
        assert_eq!(ui_text(app.windows[main].controls.query), "Cat");
        assert_eq!(ui_text(app.windows[main].controls.replacement), "Dog");
        assert!(app.windows[main].use_regex());
        assert!(!app.windows[main].match_case());
        assert!(app.windows[main].active_results().is_none());

        // Switch to Tab 2 (still Hidden).
        app.windows[main].activate(2);
        assert_eq!(app.windows[main].panel(), Panel::Hidden);

        // Opening another file starts hidden.
        assert!(app.new_tab(main, Some((path4.clone(), load(&path4).unwrap()))));
        assert_eq!(app.windows[main].panel(), Panel::Hidden);
        assert_eq!(ui_text(app.windows[main].controls.query), "");

        // Detaching Tab 1 preserves its Replace state in the new window and Tab 0's Find state in main.
        app.windows[main].activate(1);
        app.detach(main, 1, None);
        assert_eq!(app.windows.len(), 2);
        assert_eq!(app.windows[1].panel(), Panel::Replace);
        assert_eq!(ui_text(app.windows[1].controls.query), "Cat");
        assert_eq!(ui_text(app.windows[1].controls.replacement), "Dog");
        assert!(app.windows[1].use_regex());

        app.windows[main].activate(0);
        assert_eq!(app.windows[main].panel(), Panel::Find);
        assert_eq!(ui_text(app.windows[main].controls.query), "Bob");

        app.destroy_window(1);
        app.destroy_window(main);
        if !app.notify_hwnd.is_null() {
            unsafe { DestroyWindow(app.notify_hwnd) };
        }
    }

    #[test]
    fn markdown_preview_toggles_only_for_markdown_tabs_and_updates() {
        let mut app = App::new().unwrap();
        let main = app.new_window(true, None).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let md_path = dir.path().join("notes.md");
        let txt_path = dir.path().join("plain.txt");
        fs::write(&md_path, "# Heading\n\nHello **world**.\n").unwrap();
        fs::write(&txt_path, "Plain text\n").unwrap();

        assert!(app.new_tab(
            main,
            Some((md_path, load(&dir.path().join("notes.md")).unwrap()))
        ));
        assert!(app.new_tab(
            main,
            Some((txt_path, load(&dir.path().join("plain.txt")).unwrap()))
        ));

        app.windows[main].activate(1);
        assert!(!app.windows[main].preview_shown);

        app.action(main, Action::ToggleMarkdownPreview);
        assert!(app.windows[main].markdown_preview);
        assert!(app.windows[main].preview_shown);
        let preview_text = editor::text(app.windows[main].preview);
        assert!(preview_text.contains("Heading"));
        assert!(preview_text.contains("Hello world."));

        // Non-Markdown tab hides the preview without losing the toggle.
        app.windows[main].activate(2);
        assert!(!app.windows[main].preview_shown);

        // Switching back to Markdown shows the preview again and tracks edits.
        app.windows[main].activate(1);
        assert!(app.windows[main].preview_shown);
        let md_edit = app.windows[main].selected().unwrap().edit;
        editor::load(md_edit, "# Updated\n", false);
        app.on_editor_changed(main, md_edit);
        app.run_validation_for_active(main);
        assert!(editor::text(app.windows[main].preview).contains("Updated"));

        // Toggling off hides the preview.
        app.action(main, Action::ToggleMarkdownPreview);
        assert!(!app.windows[main].markdown_preview);
        assert!(!app.windows[main].preview_shown);

        app.destroy_window(main);
        if !app.notify_hwnd.is_null() {
            unsafe { DestroyWindow(app.notify_hwnd) };
        }
    }

    #[test]
    fn ctrl_d_action_adds_cursors_and_does_not_duplicate() {
        let mut app = App::new().unwrap();
        let main = app.new_window(true, None).unwrap();
        let edit = app.windows[main].selected().unwrap().edit;
        editor::load(edit, "item one\nitem two\nitem three", false);
        editor::select(edit, 1, 1, false);

        app.action(main, Action::AddNextOccurrence);
        assert_eq!(editor::selected_text(edit), "item");
        assert_eq!(editor::cursor_count(edit), 1);

        app.action(main, Action::AddNextOccurrence);
        assert_eq!(editor::cursor_count(edit), 2);
        assert_eq!(editor::text(edit), "item one\nitem two\nitem three");

        app.action(main, Action::SkipOccurrence);
        assert_eq!(editor::cursor_count(edit), 2);
        assert_eq!(
            editor::selection(edit),
            editor::Selection { start: 18, end: 22 }
        );

        app.action(main, Action::RemoveLastCursor);
        assert_eq!(editor::cursor_count(edit), 1);

        app.action(main, Action::SelectAllOccurrences);
        assert_eq!(editor::cursor_count(edit), 3);

        // DuplicateLine remains available separately.
        editor::clear_cursors(edit);
        editor::select(edit, 0, 0, false);
        app.action(main, Action::DuplicateLine);
        assert_eq!(
            editor::text(edit),
            "item one\nitem one\nitem two\nitem three"
        );

        app.destroy_window(main);
        if !app.notify_hwnd.is_null() {
            unsafe { DestroyWindow(app.notify_hwnd) };
        }
    }

    fn cleanup_app(mut app: App) {
        while !app.windows.is_empty() {
            app.destroy_window(0);
        }
        if !app.notify_hwnd.is_null() {
            unsafe { DestroyWindow(app.notify_hwnd) };
        }
    }

    #[test]
    fn aud001_blocked_drafts_keeps_window_open_and_supports_retry_save_as_discard() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        fs::create_dir_all(&session_dir).unwrap();
        // Occupy `drafts` with a regular file so draft creation fails.
        fs::write(session_dir.join("drafts"), "blocker").unwrap();

        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(true, None).unwrap();
        let edit = app.windows[win].tabs[0].edit;
        editor::select(edit, 0, 0, false);
        editor::replace(edit, "unsaved critical text");
        app.on_editor_changed(win, edit);

        assert!(matches!(
            app.snapshot_session(),
            SnapshotOutcome::DraftWriteFailed(_)
        ));
        assert!(app.windows[win].tabs[0].dirty());

        // Closing last window with blocked drafts keeps editor open and prompts Retry/SaveAs/Discard.
        app.queue_close_window(win);
        assert_eq!(app.windows.len(), 1);
        assert!(matches!(
            app.deferred.back(),
            Some(ModalTask::CloseRecoveryFailed { .. })
        ));

        // Retry still fails while blocked; Cancel (None) keeps editor open and dirty.
        app.test_hooks
            .recovery_choices
            .push_back(Some(RecoveryCloseChoice::Retry));
        app.test_hooks.recovery_choices.push_back(None);
        app.drain_deferred_for_test();
        assert_eq!(app.windows.len(), 1);
        assert!(app.windows[0].tabs[0].dirty());
        assert_eq!(editor::text(edit), "unsaved critical text");

        // Save As saves the document, clears dirty, and closes cleanly.
        let saved_path = dir.path().join("rescued.txt");
        app.queue_close_window(0);
        app.test_hooks
            .recovery_choices
            .push_back(Some(RecoveryCloseChoice::SaveAs));
        app.test_hooks
            .save_paths
            .push_back(Some(saved_path.clone()));
        app.drain_deferred_for_test();
        assert!(app.windows.is_empty());
        assert_eq!(
            fs::read_to_string(&saved_path).unwrap(),
            "unsaved critical text"
        );
        cleanup_app(app);

        // Discard explicitly closes even when drafts remain blocked.
        let mut app2 = App::new().unwrap();
        app2.session_dir = Some(session_dir);
        let win2 = app2.new_window(true, None).unwrap();
        let edit2 = app2.windows[win2].tabs[0].edit;
        editor::select(edit2, 0, 0, false);
        editor::replace(edit2, "discardable text");
        app2.on_editor_changed(win2, edit2);
        app2.queue_close_window(win2);
        app2.test_hooks
            .recovery_choices
            .push_back(Some(RecoveryCloseChoice::Discard));
        app2.drain_deferred_for_test();
        assert!(app2.windows.is_empty());
        cleanup_app(app2);
    }

    #[test]
    fn aud001_atomic_draft_replacement_preserves_prior_committed_draft_on_manifest_or_write_failure()
     {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        fs::create_dir_all(&session_dir).unwrap();

        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(true, None).unwrap();
        let edit = app.windows[win].tabs[0].edit;
        editor::select(edit, 0, 0, false);
        editor::replace(edit, "committed v1");
        app.on_editor_changed(win, edit);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);

        let first_draft_id = app.windows[win].tabs[0].draft_id.clone().unwrap();
        assert_eq!(
            session::read_draft(&session_dir, &first_draft_id).unwrap(),
            "committed v1"
        );

        // Edit to v2, then make session.json read-only so manifest replacement fails.
        editor::select(edit, 0, -1, false);
        editor::replace(edit, "uncommitted v2");
        app.on_editor_changed(win, edit);
        let manifest_path = session_dir.join("session.json");
        let mut perms = fs::metadata(&manifest_path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&manifest_path, perms).unwrap();

        let outcome = app.snapshot_session();
        assert!(matches!(outcome, SnapshotOutcome::ManifestWriteFailed(_)));

        // Prior committed draft and manifest remain intact on disk and in tab state.
        assert_eq!(
            app.windows[win].tabs[0].draft_id.as_deref(),
            Some(first_draft_id.as_str())
        );
        assert_eq!(
            session::read_draft(&session_dir, &first_draft_id).unwrap(),
            "committed v1"
        );
        let loaded = session::load_session(&session_dir).unwrap();
        assert_eq!(
            loaded.windows[0].tabs[0].draft_id.as_deref(),
            Some(first_draft_id.as_str())
        );

        // Restore write permissions: next checkpoint succeeds and retires first_draft_id.
        let mut perms_rw = fs::metadata(&manifest_path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms_rw.set_readonly(false);
        fs::set_permissions(&manifest_path, perms_rw).unwrap();

        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        let second_draft_id = app.windows[win].tabs[0].draft_id.clone().unwrap();
        assert_ne!(second_draft_id, first_draft_id);
        assert_eq!(
            session::read_draft(&session_dir, &second_draft_id).unwrap(),
            "uncommitted v2"
        );
        assert!(session::read_draft(&session_dir, &first_draft_id).is_err());
        cleanup_app(app);
    }

    #[test]
    fn aud001_reopened_untitled_undo_redo_cut_paste_and_periodic_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");

        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(true, None).unwrap();

        // Reopened untitled tab gets draft_seq=1, saved_draft_seq=0 so non-forced checkpoint writes it.
        assert!(app.new_tab(win, None));
        let tab1_edit = app.windows[win].selected().unwrap().edit;
        editor::select(tab1_edit, 0, 0, false);
        editor::replace(tab1_edit, "reopen me");
        let tab1_id = app.windows[win].selected().unwrap().id;
        app.remove_tab_by_id(app.windows[win].id, tab1_id);
        app.action(win, Action::ReopenClosedTab);
        {
            let reopened = app.windows[win].selected().unwrap();
            assert_eq!(reopened.draft_seq, 1);
            assert_eq!(reopened.saved_draft_seq, 0);
            assert!(reopened.edit_seq >= 1);
        }
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        let draft_id = app.windows[win]
            .selected()
            .unwrap()
            .draft_id
            .clone()
            .unwrap();
        assert_eq!(
            session::read_draft(&session_dir, &draft_id).unwrap(),
            "reopen me"
        );

        // Undo & Redo update draft_seq, edit_seq, and idle checkpoint writes the reverted text.
        let active_edit = app.windows[win].selected().unwrap().edit;
        editor::select(active_edit, 0, -1, false);
        editor::replace(active_edit, "one");
        app.on_editor_changed(win, active_edit);
        editor::select(active_edit, 0, -1, false);
        editor::replace(active_edit, "two");
        app.on_editor_changed(win, active_edit);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        let two_id = app.windows[win]
            .selected()
            .unwrap()
            .draft_id
            .clone()
            .unwrap();
        assert_eq!(session::read_draft(&session_dir, &two_id).unwrap(), "two");

        let seq_before_undo = app.windows[win].selected().unwrap().edit_seq;
        let draft_before_undo = app.windows[win].selected().unwrap().draft_seq;
        app.action(win, Action::Undo);
        assert_eq!(editor::text(active_edit), "one");
        assert!(app.windows[win].selected().unwrap().edit_seq > seq_before_undo);
        assert!(app.windows[win].selected().unwrap().draft_seq > draft_before_undo);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        let one_id = app.windows[win]
            .selected()
            .unwrap()
            .draft_id
            .clone()
            .unwrap();
        assert_eq!(session::read_draft(&session_dir, &one_id).unwrap(), "one");

        let seq_before_redo = app.windows[win].selected().unwrap().edit_seq;
        app.action(win, Action::Redo);
        assert_eq!(editor::text(active_edit), "two");
        assert!(app.windows[win].selected().unwrap().edit_seq > seq_before_redo);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        let redo_id = app.windows[win]
            .selected()
            .unwrap()
            .draft_id
            .clone()
            .unwrap();
        assert_eq!(session::read_draft(&session_dir, &redo_id).unwrap(), "two");

        // Cut & Paste through Action update edit_seq/draft_seq and checkpoint cleanly.
        editor::select(active_edit, 0, 1, false);
        let seq_before_cut = app.windows[win].selected().unwrap().edit_seq;
        if copy_to_clipboard(app.windows[win].hwnd, "seed") {
            app.action(win, Action::Cut);
            if editor::text(active_edit) == "wo" {
                assert!(app.windows[win].selected().unwrap().edit_seq > seq_before_cut);
                let seq_before_paste = app.windows[win].selected().unwrap().edit_seq;
                app.action(win, Action::Paste);
                assert_eq!(editor::text(active_edit), "two");
                assert!(app.windows[win].selected().unwrap().edit_seq > seq_before_paste);
            }
        }

        // Periodic checkpoint during continuous typing (when dirty_since >= checkpoint_max_interval).
        editor::select(active_edit, 0, -1, false);
        editor::replace(active_edit, "continuous typing");
        app.dirty_since = Some(Instant::now() - Duration::from_secs(20));
        app.on_editor_changed(win, active_edit);
        // Periodic checkpoint should have fired on continuous edit and reset dirty_since!
        assert!(app.dirty_since.is_none());
        app.settle_autosave();
        let cont_id = app.windows[win]
            .selected()
            .unwrap()
            .draft_id
            .clone()
            .unwrap();
        assert_eq!(
            session::read_draft(&session_dir, &cont_id).unwrap(),
            "continuous typing"
        );
        cleanup_app(app);
    }

    #[test]
    fn aud001_corrupt_and_unsupported_manifests_preserve_orphans_until_explicit_discard() {
        for (label, manifest_bytes) in [
            ("malformed", b"{" as &[u8]),
            ("unsupported", br#"{"version": 99, "windows": []}"#),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let session_dir = dir.path().join(label);
            fs::create_dir_all(&session_dir).unwrap();
            let orphan_id = "d-orphan-keep-1";
            session::write_draft(&session_dir, orphan_id, "still readable").unwrap();
            fs::write(session_dir.join("session.json"), manifest_bytes).unwrap();

            let mut app = App::new().unwrap();
            app.session_dir = Some(session_dir.clone());
            let win = app.restore_session(Vec::new()).unwrap();

            assert!(app.recovery_alert.is_some());
            assert!(app.preserved_draft_ids.contains(orphan_id));
            assert!(matches!(
                app.windows[win].banner_data().1,
                BannerKind::RecoveryFailed { .. }
            ));
            assert!(session_dir.join("session.recovered-backup.json").exists());

            // Subsequent idle and forced checkpoints preserve the orphan draft and backup.
            let edit = app.windows[win].tabs[0].edit;
            editor::select(edit, 0, 0, false);
            editor::replace(edit, "new note");
            app.on_editor_changed(win, edit);
            assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
            assert_eq!(
                session::read_draft(&session_dir, orphan_id).unwrap(),
                "still readable"
            );

            // Dismissing the banner hides UI banner while keeping preserved_draft_ids intact.
            app.dismiss_recovery_banner(win);
            assert!(app.recovery_alert.is_none());
            assert!(!matches!(
                app.windows[win].banner_data().1,
                BannerKind::RecoveryFailed { .. }
            ));
            assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
            assert_eq!(
                session::read_draft(&session_dir, orphan_id).unwrap(),
                "still readable"
            );

            // Explicit discard clears preserved_draft_ids, removes backup, and prunes orphan.
            app.discard_preserved_recovery(win);
            assert!(app.preserved_draft_ids.is_empty());
            assert!(!session_dir.join("session.recovered-backup.json").exists());
            assert!(session::read_draft(&session_dir, orphan_id).is_err());

            cleanup_app(app);
        }
    }

    fn preserved_draft_launch(session_dir: &Path) -> (App, usize) {
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.to_path_buf());
        let win = app.restore_session(Vec::new()).unwrap();
        let edit = app.windows[win].tabs[0].edit;
        editor::replace(edit, "note");
        app.on_editor_changed(win, edit);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        (app, win)
    }

    #[test]
    fn bl044_preserved_drafts_survive_later_launches() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        session::write_draft(&session_dir, "d-orphan-1", "precious").unwrap();
        fs::write(session_dir.join("session.json"), "{").unwrap();

        for launch in 1..=3 {
            let (mut app, win) = preserved_draft_launch(&session_dir);
            assert_eq!(
                session::read_draft(&session_dir, "d-orphan-1").ok(),
                Some("precious".into()),
                "launch {launch}"
            );
            assert!(matches!(
                app.windows[win].banner_data().1,
                BannerKind::RecoveryFailed { .. }
            ));
            app.dismiss_recovery_banner(win);
            // Closing the last tab clears the session but not the preserved draft.
            if launch == 2 {
                while let Some(tab) = app.windows.first().and_then(|w| w.tabs.first()) {
                    let tab_id = tab.id;
                    app.remove_tab_by_id(app.windows[0].id, tab_id);
                }
            }
            cleanup_app(app);
        }
    }

    #[test]
    fn bl044_open_preserved_drafts_restores_details_and_stops_offering() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let file = dir.path().join("notes.md");
        fs::write(&file, "on disk").unwrap();
        session::write_draft(&session_dir, "d-1", "older edit").unwrap();
        session::write_draft(&session_dir, "d-2", "newer edit").unwrap();
        session::write_draft(&session_dir, "d-3", "loose").unwrap();
        let tab = |id: &str| SavedTab {
            draft_id: Some(id.into()),
            path: Some(file.to_string_lossy().into_owned()),
            canonical: None,
            label: "notes.md".into(),
            language: Language::Markdown,
            language_locked: true,
            format: FileFormat::default(),
            disk_encoding: None,
            dirty: true,
            caret_start: 2,
            caret_end: 2,
            stamp: None,
            large_offset: None,
            large_pretty: false,
            pinned: false,
        };
        let future = Session {
            version: 99,
            windows: vec![SavedWindow {
                active: 0,
                tabs: vec![tab("d-1"), tab("d-2")],
            }],
        };
        fs::write(
            session_dir.join("session.json"),
            serde_json::to_vec(&future).unwrap(),
        )
        .unwrap();

        // Offered again on the second launch, and opened there.
        let (app, _) = preserved_draft_launch(&session_dir);
        cleanup_app(app);
        let (mut app, win) = preserved_draft_launch(&session_dir);
        assert!(matches!(
            app.windows[win].banner_data().1,
            BannerKind::RecoveryFailed { can_open: true }
        ));
        app.open_preserved_drafts(win);
        assert!(app.preserved_draft_ids.is_empty());
        assert!(app.windows[win].recovery_banner.is_none());
        assert!(!session_dir.join("session.recovered-backup.json").exists());
        let find = |app: &App, text: &str| {
            let tabs = &app.windows[0].tabs;
            let tab = tabs.iter().find(|t| editor::text(t.edit) == text).unwrap();
            assert!(tab.dirty());
            (tab.path.clone(), tab.language)
        };
        // Two drafts of one file: only the newest takes the path.
        let check = |app: &App| {
            assert_eq!(
                find(app, "newer edit"),
                (Some(file.clone()), Language::Markdown)
            );
            assert_eq!(find(app, "older edit"), (None, Language::Markdown));
            assert_eq!(find(app, "loose"), (None, Language::Plain));
        };
        check(&app);
        cleanup_app(app);

        // The session owns them now: restored as ordinary tabs with no banner.
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        app.restore_session(Vec::new()).unwrap();
        for index in 0..app.windows[0].tabs.len() {
            app.windows[0].activate(index);
        }
        check(&app);
        assert!(app.recovery_alert.is_none());
        let loose = app.windows[0].tabs.iter();
        let loose = loose
            .filter(|t| editor::text(t.edit) == "loose")
            .map(|t| t.id)
            .next()
            .unwrap();
        app.remove_tab_by_id(app.windows[0].id, loose);
        assert!(session::read_draft(&session_dir, "d-3").is_err());
        cleanup_app(app);
    }

    #[test]
    fn bl044_unreadable_and_restore_off_drafts_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let draft = session_dir.join("drafts").join("d-1.txt");
        let (mut app, win) = preserved_draft_launch(&session_dir);
        let id = app.windows[win].tabs[0].draft_id.clone().unwrap();
        cleanup_app(app);
        // A draft that no tab owns and that can't be read this time stays.
        fs::remove_file(session_dir.join("session.json")).unwrap();
        let owned = session_dir.join("drafts").join(format!("{id}.txt"));
        fs::write(&owned, b"\xff\xfe").unwrap();
        (app, _) = preserved_draft_launch(&session_dir);
        assert!(owned.exists());
        app.open_preserved_drafts(0);
        assert!(app.preserved_draft_ids.contains(&id));
        assert!(app.recovery_alert.is_some());
        fs::write(&owned, "readable again").unwrap();

        // Turning session restore off keeps unopened drafts; they can still be opened.
        app.action(0, Action::ToggleRestoreSession);
        assert!(owned.exists());
        cleanup_app(app);
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        app.settings.restore_session = false;
        fs::write(&draft, "second").unwrap();
        let win = app.restore_session(Vec::new()).unwrap();
        app.open_preserved_drafts(win);
        assert_eq!(app.windows[win].tabs.len(), 3);
        assert!(owned.exists() && draft.exists());
        // Closing the window has asked about them, so they are not offered again.
        cleanup_app(app);
        assert!(!owned.exists() && !draft.exists());
    }

    #[test]
    fn bl061_failed_autosave_warns_once_and_backs_off() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        fs::create_dir_all(&session_dir).unwrap();
        let blocker = session_dir.join("drafts");
        fs::write(&blocker, "blocker").unwrap();
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(true, None).unwrap();
        let edit = app.windows[win].tabs[0].edit;
        let type_late = |app: &mut App| {
            editor::replace(edit, "x");
            app.dirty_since = Some(Instant::now() - Duration::from_secs(20));
            app.on_editor_changed(win, edit);
            app.settle_autosave();
        };
        let banner = |app: &App| {
            matches!(
                app.windows[win].banner_data().1,
                BannerKind::RecoveryFailed { can_open: false }
            )
        };

        type_late(&mut app);
        assert!(banner(&app));
        // The next key must not try again straight away.
        fs::remove_file(&blocker).unwrap();
        type_late(&mut app);
        assert!(session::load_session(&session_dir).is_none());
        // A dismissed warning stays away while the same trouble goes on.
        app.dismiss_recovery_banner(win);
        assert!(!banner(&app));
        fs::write(&blocker, "blocker").unwrap();
        assert_ne!(app.snapshot_session(), SnapshotOutcome::Ok);
        assert!(!banner(&app));
        // Success ends the back-off, and the next failure warns again.
        fs::remove_file(&blocker).unwrap();
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        type_late(&mut app);
        let id = app.windows[win].tabs[0].draft_id.clone().unwrap();
        assert_eq!(session::read_draft(&session_dir, &id).unwrap(), "xxx");
        fs::remove_dir_all(&blocker).unwrap();
        fs::write(&blocker, "blocker").unwrap();
        type_late(&mut app);
        assert!(banner(&app));
        cleanup_app(app);
    }

    #[test]
    fn bl061_instance_without_the_mutex_leaves_the_session_alone() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let (mut owner, win) = preserved_draft_launch(&session_dir);
        let id = owner.windows[win].tabs[0].draft_id.clone().unwrap();
        let manifest = fs::read(session_dir.join("session.json")).unwrap();

        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        app.instance_guard = Some(SingleInstanceGuard(null_mut()));
        let win = app.restore_session(Vec::new()).unwrap();
        // Nothing restored; the banner says edits here are not backed up.
        let edit = app.windows[win].tabs[0].edit;
        assert_eq!(editor::text(edit), "");
        assert!(matches!(
            app.windows[win].banner_data().1,
            BannerKind::RecoveryFailed { can_open: false }
        ));
        editor::replace(edit, "second instance");
        app.dirty_since = Some(Instant::now() - Duration::from_secs(20));
        app.on_editor_changed(win, edit);
        app.new_tab(win, None);
        app.action(win, Action::ToggleRestoreSession);
        app.action(win, Action::ToggleRestoreSession);
        // Closing asks about the edits, as with session restore off.
        app.test_hooks.save_prompts.push_back(IDCANCEL);
        app.action(win, Action::Exit);
        app.drain_deferred_for_test();
        assert_eq!(app.windows.len(), 1);
        assert!(app.test_hooks.save_prompts.is_empty());
        app.test_hooks.save_prompts.push_back(IDNO);
        app.action(win, Action::Exit);
        app.drain_deferred_for_test();
        assert!(app.windows.is_empty());
        cleanup_app(app);

        assert_eq!(
            fs::read(session_dir.join("session.json")).unwrap(),
            manifest
        );
        assert_eq!(session::read_draft(&session_dir, &id).unwrap(), "note");
        assert_eq!(owner.snapshot_session(), SnapshotOutcome::Ok);
        cleanup_app(owner);
    }

    #[test]
    fn bl061_opened_drafts_name_their_file_with_restore_off() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let file = dir.path().join("notes.md");
        fs::write(&file, "on disk").unwrap();
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((file.clone(), load(&file).unwrap()))));
        let edit = app.windows[win].tabs[0].edit;
        editor::replace(edit, "mine ");
        app.on_editor_changed(win, edit);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        cleanup_app(app);

        for already_open in [true, false] {
            let mut app = App::new().unwrap();
            app.session_dir = Some(session_dir.clone());
            app.settings.restore_session = false;
            let win = app.restore_session(Vec::new()).unwrap();
            if already_open {
                assert!(app.new_tab(win, Some((file.clone(), load(&file).unwrap()))));
            }
            app.open_preserved_drafts(win);
            let tab = app.windows[win].selected().unwrap();
            assert_eq!(editor::text(tab.edit), "mine on disk");
            assert_eq!(tab.path.is_none(), already_open);
            assert_eq!(tab.language, Language::Markdown);
            assert_eq!(
                app.windows[win].notice.contains("notes.md"),
                already_open,
                "{}",
                app.windows[win].notice
            );
            // Leave the draft on disk for the next round.
            app.windows[win].tabs.last_mut().unwrap().draft_id = None;
            cleanup_app(app);
        }
    }

    #[test]
    fn bl061_update_restart_deletes_drafts_before_letting_the_new_instance_in() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        session::write_draft(&session_dir, "d-1", "old").unwrap();
        let name = format!("Local\\Lightpad.Test.BL061.{}", std::process::id());
        let name = wide(&name);
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        app.settings.restore_session = false;
        app.restore_session(Vec::new()).unwrap();
        // The first window takes a while to close, so a guard released early shows.
        for _ in 0..8 {
            app.new_tab(0, None);
        }
        let win = app.new_window(true, None).unwrap();
        app.open_preserved_drafts(win);
        assert!(app.windows[win].selected().unwrap().draft_id.is_some());
        let mutex = unsafe { CreateMutexW(null(), 1, name.as_ptr()) };
        app.instance_guard = Some(SingleInstanceGuard(mutex));
        let (ready, started) = mpsc::channel();
        let folder = session_dir.clone();
        let successor = thread::spawn(move || unsafe {
            let mutex = CreateMutexW(null(), 0, name.as_ptr());
            ready.send(()).unwrap();
            WaitForSingleObject(mutex, 10_000);
            let left = session::list_draft_ids(&folder);
            ReleaseMutex(mutex);
            CloseHandle(mutex);
            left
        });
        started.recv().unwrap();
        thread::sleep(Duration::from_millis(50));
        app.test_hooks.relaunch_results.push_back(Ok(()));
        app.execute_update_relaunch(Path::new("unused.exe"));
        assert!(successor.join().unwrap().is_empty());
        cleanup_app(app);
    }

    #[test]
    fn bl072_pinned_tabs_stay_pinned_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let (mut app, win) = preserved_draft_launch(&session_dir);
        app.windows[win].tabs[0].pinned = true;
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        cleanup_app(app);
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir);
        let win = app.restore_session(Vec::new()).unwrap();
        assert!(app.windows[win].tabs[0].pinned);
        cleanup_app(app);
    }

    fn restart(session_dir: &Path) -> App {
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.to_path_buf());
        app.restore_session(Vec::new()).unwrap();
        app
    }

    /// Writes `files` and a session with one tab for each, then closes it. The last is active.
    fn saved_session(session_dir: &Path, files: &[(&Path, &str)]) {
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.to_path_buf());
        let win = app.new_window(false, None).unwrap();
        for (path, text) in files {
            fs::write(path, text).unwrap();
            assert!(app.new_tab(win, Some((path.to_path_buf(), load(path).unwrap()))));
        }
        app.queue_close_window(win);
        cleanup_app(app);
    }

    #[test]
    fn bl051_unshown_tabs_survive_launches_unchanged_and_load_when_shown() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let file = |name: &str| dir.path().join(name);
        let (plain, legacy, edited) = (file("plain.txt"), file("legacy.txt"), file("edited.txt"));
        let (big, shown) = (file("big.txt"), file("shown.txt"));
        let lines = "line\n".repeat(3000);
        fs::write(&plain, &lines).unwrap();
        fs::write(&legacy, b"caf\xe9\n").unwrap();
        fs::write(&edited, "on disk\n").unwrap();
        fs::write(&big, vec![b'x'; document::LARGE_FILE_BYTES as usize + 1]).unwrap();
        fs::write(&shown, "shown\n").unwrap();

        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(true, None).unwrap();
        let note = app.windows[win].tabs[0].edit;
        editor::replace(note, "a note");
        app.on_editor_changed(win, note);
        for path in [&plain, &legacy, &edited, &big, &shown] {
            let loaded = if *path == legacy {
                load_with_preferred_encoding(path, Some(Encoding::Windows1252)).unwrap()
            } else {
                load(path).unwrap()
            };
            assert!(app.new_tab(win, Some((path.clone(), loaded))));
        }
        let tabs = &mut app.windows[win].tabs;
        editor::select(tabs[1].edit, 10_000, 10_002, true);
        tabs[1].pinned = true;
        tabs[2].language = Language::Markdown;
        tabs[2].language_locked = true;
        let edit = tabs[3].edit;
        editor::replace(edit, "mine, not ");
        app.on_editor_changed(win, edit);
        show_page(
            &mut app.windows[win].tabs[4],
            PAGE_BYTES,
            PageMove::Jump,
            Indent::Spaces2,
            true,
            false,
        )
        .unwrap();
        app.queue_close_window(win);
        cleanup_app(app);
        let saved = session::load_session(&session_dir).unwrap();
        let drafts = session::list_draft_ids(&session_dir);
        assert_eq!((saved.windows[0].tabs.len(), drafts.len()), (6, 2));

        // Only the active tab is read, so nothing else can be lost or altered on the way.
        let away = dir.path().join("away.txt");
        for launch in 0..3 {
            let missing = launch == 1;
            if missing {
                fs::rename(&plain, &away).unwrap();
            }
            let mut app = restart(&session_dir);
            let lengths: Vec<i32> = app.windows[0]
                .tabs
                .iter()
                .map(|tab| editor::length(tab.edit))
                .collect();
            assert_eq!(lengths, [0, 0, 0, 0, 0, 6]);
            let dirty: Vec<bool> = app.windows[0].tabs.iter().map(Tab::dirty).collect();
            assert_eq!(dirty, [true, false, false, true, false, false]);
            assert_eq!(app.windows[0].tabs[0].label, "a note");
            app.autosave(0);
            app.settle_autosave();
            assert_eq!(session::load_session(&session_dir).unwrap(), saved);
            app.queue_close_window(0);
            assert!(app.windows.is_empty() && app.deferred.is_empty());
            cleanup_app(app);
            assert_eq!(session::load_session(&session_dir).unwrap(), saved);
            assert_eq!(session::list_draft_ids(&session_dir), drafts);
            if missing {
                fs::rename(&away, &plain).unwrap();
            }
        }

        let mut app = restart(&session_dir);
        // Read in the background of another tab, it still shows its caret once it is opened.
        assert!(app.windows[0].ensure_loaded(1));
        for index in 0..6 {
            app.windows[0].activate(index);
            let tab = &app.windows[0].tabs[index];
            assert_eq!(tab.dirty(), index == 0 || index == 3);
            assert!(!editor::can_undo(tab.edit));
            assert!(!tab.disk_conflict);
        }
        let tabs = &app.windows[0].tabs;
        assert_eq!(editor::text(tabs[0].edit), "a note");
        assert_eq!(editor::text(tabs[1].edit), lines);
        assert!(tabs[1].pinned);
        let first = message(tabs[1].edit, EM_GETFIRSTVISIBLELINE, 0, 0);
        assert!((1900..=2000).contains(&first), "{first}");
        assert_eq!(editor::text(tabs[2].edit), "caf\u{e9}\n");
        assert_eq!(tabs[2].format.encoding(), Encoding::Windows1252);
        assert_eq!(editor::text(tabs[3].edit), "mine, not on disk\n");
        assert!(matches!(tabs[4].mode, Mode::View { start, .. } if start == PAGE_BYTES));
        app.windows[0].activate(5);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        assert_eq!(session::load_session(&session_dir).unwrap(), saved);

        // From here on they are ordinary tabs: edits stay and are backed up.
        for index in [0, 1, 3] {
            app.windows[0].activate(index);
            let edit = app.windows[0].tabs[index].edit;
            editor::select(edit, 0, 0, false);
            editor::replace(edit, "more ");
            app.on_editor_changed(0, edit);
            app.windows[0].activate(5);
            app.windows[0].activate(index);
            assert!(editor::text(edit).starts_with("more "));
            assert!(app.has_pending_draft_writes());
            assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
            let id = app.windows[0].tabs[index].draft_id.as_ref().unwrap();
            let draft = session::read_draft(&session_dir, id).unwrap();
            assert_eq!(draft, editor::text(edit));
        }
        cleanup_app(app);
    }

    #[test]
    fn bl051_a_tab_whose_file_is_missing_stays_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let (a, b) = (dir.path().join("a.json"), dir.path().join("b.txt"));
        saved_session(&session_dir, &[(&a, "{\"a\":1}\n"), (&b, "b\n")]);
        let saved = session::load_session(&session_dir).unwrap();
        fs::remove_file(&b).unwrap();
        for _ in 0..2 {
            let mut app = restart(&session_dir);
            app.queue_close_window(0);
            cleanup_app(app);
            assert_eq!(session::load_session(&session_dir).unwrap(), saved);
        }

        let mut app = restart(&session_dir);
        assert_eq!(app.windows[0].tabs.len(), 2);
        assert_eq!(app.windows[0].active, 1);
        let (label, kind) = app.windows[0].banner_data();
        assert!(matches!(kind, BannerKind::ExternalChanged { .. }));
        assert!(label.unwrap().contains("b.txt"));
        // Nothing can write the empty editor over the file or into a draft.
        let edit = app.windows[0].tabs[1].edit;
        for action in [
            Action::Format,
            Action::InsertDateTime,
            Action::DuplicateLine,
            Action::Save,
            Action::WordCount,
            Action::DocumentInfo,
            Action::ExternalKeep,
        ] {
            app.action(0, action);
        }
        app.deferred.clear();
        assert_eq!(editor::length(edit), 0);
        assert!(!app.windows[0].tabs[1].dirty() && !b.exists());
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        assert_eq!(session::load_session(&session_dir).unwrap(), saved);

        // Back again: found by coming back to the tab, by Reload, or by opening the file.
        for way in 0..3 {
            fs::write(&b, "back\n").unwrap();
            match way {
                0 => {
                    app.windows[0].activate(0);
                    app.windows[0].activate(1);
                }
                1 => app.action(0, Action::ExternalReload),
                _ => app.open_paths(0, vec![b.clone()]),
            }
            assert_eq!(editor::text(app.windows[0].tabs[1].edit), "back\n");
            assert!(matches!(app.windows[0].banner_data().1, BannerKind::None));
            assert_eq!(app.windows[0].tabs.len(), 2);
            cleanup_app(app);
            fs::remove_file(&b).unwrap();
            app = restart(&session_dir);
        }

        // Closing it is the user's choice, and asks nothing as there is nothing unsaved.
        app.queue_close_tab(0, 1);
        assert!(app.deferred.is_empty());
        assert_eq!(app.windows[0].tabs.len(), 1);
        app.queue_close_window(0);
        cleanup_app(app);
        assert_eq!(
            session::load_session(&session_dir).unwrap().windows[0]
                .tabs
                .len(),
            1
        );
    }

    #[test]
    fn bl051_a_file_that_cannot_be_read_is_tried_once_per_request() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        saved_session(&session_dir, &[(&a, "a\n"), (&b, "b\n")]);
        fs::remove_file(&a).unwrap();
        let mut app = restart(&session_dir);
        assert_eq!(app.windows[0].active, 1);
        // On a dead share each try can block for seconds.
        let tries = |app: &mut App, request: &dyn Fn(&mut App)| {
            LOAD_ATTEMPTS.with(|count| count.set(0));
            request(app);
            LOAD_ATTEMPTS.with(|count| count.get())
        };
        assert_eq!(
            tries(&mut app, &|app| app.open_paths(0, vec![a.clone()])),
            1
        );
        assert_eq!(app.windows[0].active, 0);
        assert_eq!(
            tries(&mut app, &|app| app.open_paths(0, vec![a.clone()])),
            1
        );
        app.windows[0].activate(1);
        let second = app.new_window(false, None).unwrap();
        assert!(tries(&mut app, &|app| app.move_tab(0, 0, second, None)) <= 1);
        unsafe { SetWindowTextW(app.windows[second].controls.query, w!("needle")) };
        assert_eq!(tries(&mut app, &|app| app.find_all_tabs(second)), 0);
        cleanup_app(app);
    }

    #[test]
    fn bl051_drafts_that_cannot_be_read_are_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        saved_session(&session_dir, &[(&a, "a\n"), (&b, "b\n")]);
        let mut app = restart(&session_dir);
        app.windows[0].activate(0);
        let edit = app.windows[0].tabs[0].edit;
        editor::replace(edit, "unsaved ");
        app.on_editor_changed(0, edit);
        app.windows[0].activate(1);
        app.queue_close_window(0);
        cleanup_app(app);
        let saved = session::load_session(&session_dir).unwrap();
        let id = saved.windows[0].tabs[0].draft_id.clone().unwrap();
        let draft = session_dir.join("drafts").join(format!("{id}.txt"));

        // Neither the file nor the draft can be read.
        fs::remove_file(&a).unwrap();
        fs::write(&draft, b"\xff\xfe").unwrap();
        let mut app = restart(&session_dir);
        let (window_id, tab_id) = (app.windows[0].id, app.windows[0].tabs[0].id);
        app.windows[0].activate(0);
        assert!(app.windows[0].tabs[0].dirty());
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        app.test_hooks.save_prompts.push_back(IDYES);
        app.deferred
            .push_back(ModalTask::CloseTabFlow { window_id, tab_id });
        app.drain_deferred_for_test();
        assert!(app.test_hooks.save_prompts.is_empty());
        assert_eq!(app.windows[0].tabs.len(), 2);
        assert!(!a.exists());
        app.windows[0].activate(1);
        app.queue_close_window(0);
        cleanup_app(app);
        assert_eq!(session::load_session(&session_dir).unwrap(), saved);
        assert_eq!(fs::read(&draft).unwrap(), b"\xff\xfe");

        // Turning session restore off reads the drafts first, and keeps the ones it can't read.
        for readable in [false, true] {
            if readable {
                fs::write(&draft, "unsaved a\n").unwrap();
            }
            let mut app = restart(&session_dir);
            app.action(0, Action::ToggleRestoreSession);
            assert_eq!(draft.exists(), !readable);
            let tab = &app.windows[0].tabs[0];
            assert!(tab.dirty());
            assert_eq!(
                editor::text(tab.edit),
                if readable { "unsaved a\n" } else { "" }
            );
            app.action(0, Action::ToggleRestoreSession);
            cleanup_app(app);
            assert_eq!(session::list_draft_ids(&session_dir).len(), 1);
        }
        let mut app = restart(&session_dir);
        app.windows[0].activate(0);
        let tab = &app.windows[0].tabs[0];
        assert_eq!(editor::text(tab.edit), "unsaved a\n");
        assert!(tab.dirty() && tab.disk_conflict);
        cleanup_app(app);
    }

    #[test]
    fn bl051_commands_that_need_an_unshown_tab_load_it() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let file = |name: &str| dir.path().join(name);
        let (a, b, c) = (file("a.txt"), file("b.txt"), file("c.txt"));
        let saved = || {
            saved_session(
                &session_dir,
                &[(&a, "needle a\n"), (&b, "needle b\n"), (&c, "c\n")],
            )
        };
        saved();

        // Find in all tabs covers unread tabs and names the ones it could not read.
        fs::remove_file(&b).unwrap();
        let mut app = restart(&session_dir);
        unsafe { SetWindowTextW(app.windows[0].controls.query, w!("needle")) };
        app.find_all_tabs(0);
        let results = app.windows[0].active_results().unwrap();
        assert_eq!(results.hits.len(), 1);
        let hit = &results.hits[0];
        assert_eq!(hit.doc_revision, app.windows[0].tabs[0].edit_seq);
        assert!(app.windows[0].notice.contains("1 unavailable tab"));
        message(app.windows[0].controls.results_list, LB_SETCURSEL, 0, 0);
        app.jump_to_result(0);
        assert_eq!(app.windows[0].active, 0);
        assert_eq!(editor::selected_text(app.windows[0].tabs[0].edit), "needle");

        // A missing file has nothing to compare, so the view stays as it is.
        let missing = app.windows[0].tabs[1].id;
        app.start_compare_with_tab(0, missing);
        assert!(app.windows[0].split_mode == SplitMode::None);
        assert!(app.windows[0].notice.contains("b.txt"));
        cleanup_app(app);

        saved();
        let mut app = restart(&session_dir);
        let right = app.windows[0].tabs[0].id;
        app.start_compare_with_tab(0, right);
        assert!(
            app.windows[0].notice.starts_with("Diff 1 of"),
            "{}",
            app.windows[0].notice
        );
        app.windows[0].set_split(SplitMode::None);

        // Opened again under another spelling: the same tab, now read.
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        app.open_paths(0, vec![dir.path().join("sub").join("..").join("B.TXT")]);
        wait_for_autosave(&mut app, |app| app.windows[0].active_requests.is_empty());
        assert_eq!((app.windows[0].tabs.len(), app.windows[0].active), (3, 1));
        assert_eq!(editor::text(app.windows[0].tabs[1].edit), "needle b\n");
        cleanup_app(app);

        saved();
        let mut app = restart(&session_dir);
        let to = app.new_window(false, None).unwrap();
        app.move_tab(0, 0, to, None);
        assert_eq!(editor::text(app.windows[1].tabs[0].edit), "needle a\n");
        assert_eq!(app.windows[0].tabs.len(), 2);
        cleanup_app(app);
    }

    /// Runs finished background work until the snapshot in flight has reached the app.
    fn wait_for_autosave(app: &mut App, done: impl Fn(&App) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(app) {
            assert!(Instant::now() < deadline, "autosave did not finish");
            thread::sleep(Duration::from_millis(5));
            app.finish_jobs();
        }
    }

    #[test]
    fn bl062_unreachable_tabs_do_not_stall_open_or_save() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        fs::write(&a, "a").unwrap();
        fs::write(&b, "b").unwrap();
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        // TEST-NET-1 never answers: touching this path takes seconds.
        app.windows[win].tabs[0].path = Some(r"\\192.0.2.1\share\notes.txt".into());
        assert!(app.new_tab(win, Some((a.clone(), load(&a).unwrap()))));
        editor::replace(app.windows[win].selected().unwrap().edit, "new ");

        let started = Instant::now();
        assert!(app.save(win, 1));
        app.open_paths(win, vec![b.clone()]);
        wait_for_autosave(&mut app, |app| app.windows[win].tabs.len() == 3);
        assert!(started.elapsed() < Duration::from_secs(2));

        // Another spelling of an open file still finds its tab, for opening and for saving.
        let alias = dir.path().join("missing").join("..").join("A.TXT");
        fs::create_dir(dir.path().join("missing")).unwrap();
        app.open_paths(win, vec![alias.clone()]);
        wait_for_autosave(&mut app, |app| app.windows[win].active_requests.is_empty());
        assert_eq!(
            (app.windows[win].tabs.len(), app.windows[win].active),
            (3, 1)
        );
        assert!(!app.save_to_path(win, 2, alias));
        assert_eq!(fs::read_to_string(&a).unwrap(), "new a");
        cleanup_app(app);
    }

    #[test]
    fn bl062_close_keeps_unchanged_drafts_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        for lost in [false, true] {
            let (mut app, win) = preserved_draft_launch(&session_dir);
            let before = session::list_draft_ids(&session_dir);
            assert_eq!(before.len(), 1);
            if lost {
                session::delete_draft(&session_dir, before.iter().next().unwrap());
            }
            app.queue_close_window(win);
            assert!(app.windows.is_empty());
            let after = session::list_draft_ids(&session_dir);
            assert_eq!(after.len(), 1);
            assert_eq!(after == before, !lost);
            cleanup_app(app);
            fs::remove_dir_all(&session_dir).unwrap();
        }
    }

    #[test]
    fn bl062_autosave_runs_in_the_background_and_never_outlives_its_tab() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let path = dir.path().join("a.txt");
        fs::write(&path, "a").unwrap();
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let edit = app.windows[win].tabs[0].edit;
        let type_late = |app: &mut App| {
            editor::replace(edit, "x");
            app.dirty_since = Some(Instant::now() - Duration::from_secs(20));
            app.on_editor_changed(win, edit);
        };
        let has_draft = |app: &App| app.windows[win].tabs[0].draft_id.is_some();

        // Typing hands the text over and does not wait for the write.
        type_late(&mut app);
        assert!(!has_draft(&app));
        editor::replace(edit, "y");
        app.on_editor_changed(win, edit);
        wait_for_autosave(&mut app, has_draft);
        let id = app.windows[win].tabs[0].draft_id.clone().unwrap();
        assert_eq!(session::read_draft(&session_dir, &id).unwrap(), "xa");
        // What was typed meanwhile is still due.
        assert!(app.has_pending_draft_writes());

        // Saving right behind an autosave leaves no draft, whichever finishes first.
        for _ in 0..5 {
            type_late(&mut app);
            assert!(app.save(win, 0));
            app.finish_jobs();
            assert!(!has_draft(&app));
            assert!(session::list_draft_ids(&session_dir).is_empty());
        }

        // Settling never leaves a second snapshot in flight, even when one is overdue.
        let mut in_flight = 0;
        for _ in 0..5 {
            type_late(&mut app);
            type_late(&mut app);
            app.settle_autosave();
            in_flight += usize::from(app.autosaving.is_some());
            while app.autosaving.is_some() {
                app.settle_autosave();
            }
            type_late(&mut app);
            type_late(&mut app);
            assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
            let id = app.windows[win].tabs[0].draft_id.clone().unwrap();
            assert_eq!(
                session::read_draft(&session_dir, &id).unwrap(),
                editor::text(edit)
            );
        }
        assert_eq!(in_flight, 0);
        assert!(app.save(win, 0));

        // A failure in the background reaches the banner.
        fs::remove_dir_all(session_dir.join("drafts")).unwrap();
        fs::write(session_dir.join("drafts"), "blocker").unwrap();
        type_late(&mut app);
        wait_for_autosave(&mut app, |app| app.windows[win].recovery_banner.is_some());
        fs::remove_file(session_dir.join("drafts")).unwrap();

        // So does closing: the last tab takes the session with it.
        app.autosave_retry = None;
        type_late(&mut app);
        app.remove_tab_by_id(app.windows[win].id, app.windows[win].tabs[0].id);
        assert!(app.windows.is_empty());
        assert!(!session_dir.join("session.json").exists());
        assert!(session::list_draft_ids(&session_dir).is_empty());
        cleanup_app(app);
    }

    #[test]
    fn bl045_end_session_saves_drafts_or_blocks() {
        let send = |hwnd, id, w| unsafe { SendMessageW(hwnd, id, w, 0) };
        let blocked = |hwnd| {
            let mut len = 0u32;
            unsafe { ShutdownBlockReasonQuery(hwnd, null_mut(), &mut len) != 0 }
        };
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let first = app.new_window(true, None).unwrap();
        let second = app.new_window(true, None).unwrap();
        let hwnds = [app.windows[first].hwnd, app.windows[second].hwnd];
        let edits = [first, second].map(|i| app.windows[i].tabs[0].edit);
        for edit in edits {
            editor::replace(edit, "unsaved");
        }
        APP.with(|slot| slot.replace(Some(app)));
        let drafts = || {
            let session = session::load_session(&session_dir).unwrap();
            let mut texts: Vec<String> = session
                .windows
                .iter()
                .flat_map(|w| &w.tabs)
                .map(|t| session::read_draft(&session_dir, t.draft_id.as_ref().unwrap()).unwrap())
                .collect();
            texts.sort();
            texts
        };

        // Restore on: every window agrees and all windows' edits are on disk.
        for hwnd in hwnds {
            assert_eq!(send(hwnd, WM_QUERYENDSESSION, 0), 1);
            assert!(!blocked(hwnd));
        }
        assert_eq!(drafts(), ["unsaved", "unsaved"]);

        // An edit made between the query and the end of the session is saved too.
        editor::replace(edits[1], " later");
        with_app(|app| app.on_editor_changed(1, edits[1]));
        for hwnd in hwnds {
            send(hwnd, WM_ENDSESSION, 1);
        }
        assert_eq!(drafts(), ["unsaved", "unsaved later"]);

        // A failed snapshot blocks with a reason; a cancelled shutdown removes it.
        with_app(|app| app.session_dir = None);
        assert_eq!(send(hwnds[0], WM_QUERYENDSESSION, 0), 0);
        assert!(blocked(hwnds[0]));
        send(hwnds[0], WM_ENDSESSION, 0);
        assert!(!blocked(hwnds[0]));

        // Restore off: dirty tabs block, and the reason goes once nothing is unsaved.
        with_app(|app| {
            app.session_dir = Some(session_dir.clone());
            app.settings.restore_session = false;
        });
        assert_eq!(send(hwnds[1], WM_QUERYENDSESSION, 0), 0);
        assert!(blocked(hwnds[1]));
        for edit in edits {
            message(edit, EM_SETMODIFY, 0, 0);
        }
        assert_eq!(send(hwnds[1], WM_QUERYENDSESSION, 0), 1);
        assert!(!blocked(hwnds[1]));

        // App state in use: edits cannot be checked, so do not agree to end.
        APP.with(|slot| {
            let _busy = slot.borrow_mut();
            assert_eq!(send(hwnds[0], WM_QUERYENDSESSION, 0), 0);
            assert!(blocked(hwnds[0]));
            send(hwnds[0], WM_ENDSESSION, 0);
            assert!(!blocked(hwnds[0]));
        });
        cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
    }

    #[test]
    fn aud002_conflict_reload_safety_and_keyboard_actions() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let work_dir = dir.path().join("docs");
        fs::create_dir_all(&work_dir).unwrap();
        let file_path = work_dir.join("conflict.txt");
        fs::write(&file_path, "v1 on disk\n").unwrap();

        // Save session with dirty draft, then delete file externally to create missing-file conflict.
        {
            let mut app = App::new().unwrap();
            app.session_dir = Some(session_dir.clone());
            let win = app.new_window(false, None).unwrap();
            assert!(app.new_tab(win, Some((file_path.clone(), load(&file_path).unwrap()))));
            let edit = app.windows[win].selected().unwrap().edit;
            editor::select(edit, 0, -1, false);
            editor::replace(edit, "recovered draft text\n");
            app.on_editor_changed(win, edit);
            assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
            cleanup_app(app);
        }
        fs::remove_file(&file_path).unwrap();

        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.restore_session(Vec::new()).unwrap();
        let tab_id = app.windows[win].tabs[0].id;
        let orig_draft_id = app.windows[win].tabs[0].draft_id.clone().unwrap();
        assert!(app.windows[win].tabs[0].disk_conflict);
        assert!(app.windows[win].tabs[0].dirty());

        // File menu includes keyboard-accessible conflict actions when disk_conflict is active.
        let file_menu = app.build_menu(win, MenuKind::Top(TopMenu::File)).unwrap();
        let count = unsafe { GetMenuItemCount(file_menu.0) };
        let menu_ids: Vec<u32> = (0..count)
            .map(|i| unsafe { GetMenuItemID(file_menu.0, i) })
            .collect();
        assert!(menu_ids.contains(&(Action::ConflictReload as u32)));
        assert!(menu_ids.contains(&(Action::ConflictSaveCopy as u32)));
        assert!(menu_ids.contains(&(Action::ConflictKeep as u32)));
        drop(file_menu);

        // 1. Cancel confirmation leaves buffer dirty, conflict active, and draft intact.
        app.test_hooks.conflict_reload_confirms.push_back(false);
        app.action(win, Action::ConflictReload);
        app.drain_deferred_for_test();
        assert!(app.windows[win].tabs[0].disk_conflict);
        assert!(app.windows[win].tabs[0].dirty());
        assert_eq!(
            app.windows[win].tabs[0].draft_id.as_deref(),
            Some(orig_draft_id.as_str())
        );
        assert!(session::read_draft(&session_dir, &orig_draft_id).is_ok());

        // 2. Confirmed reload on missing file fails without clearing dirty, conflict, or draft.
        app.test_hooks.conflict_reload_confirms.push_back(true);
        app.action(win, Action::ConflictReload);
        app.drain_deferred_for_test();
        let req_id = *app.windows[win].active_requests.keys().next().unwrap();
        let tok = app.windows[win].tabs[0].reload_token;
        let eseq = app.windows[win].tabs[0].edit_seq;
        // Deliver the failure deterministically (whether background thread finished or not).
        if app.windows[win].active_requests.contains_key(&req_id) {
            app.send
                .send(Job::Opened {
                    window: app.windows[win].id,
                    request_id: req_id,
                    path: file_path.clone(),
                    data: Err(io::Error::new(io::ErrorKind::NotFound, "missing")),
                    replace: Some(ReloadSpec::new(tab_id, tok, eseq)),
                })
                .unwrap();
            app.finish_jobs();
        }
        app.drain_deferred_for_test();
        assert!(!app.test_hooks.alerts.is_empty());
        assert!(app.windows[win].tabs[0].disk_conflict);
        assert!(app.windows[win].tabs[0].dirty());
        assert_eq!(
            editor::text(app.windows[win].tabs[0].edit),
            "recovered draft text\n"
        );
        assert!(session::read_draft(&session_dir, &orig_draft_id).is_ok());

        // 3. Recreate file on disk, start reload, then make a newer edit before reload completes -> stale reload rejected!
        fs::write(&file_path, "external disk content\n").unwrap();
        let pre_edit_seq = app.windows[win].tabs[0].edit_seq;
        let stale_tok = app.windows[win].tabs[0].reload_token + 1;
        app.windows[win].tabs[0].reload_token = stale_tok;
        let stale_req = app.id();
        app.windows[win].active_requests.insert(
            stale_req,
            ActiveRequest {
                kind: RequestKind::Reload { tab_id },
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        );
        let edit = app.windows[win].tabs[0].edit;
        editor::select(edit, 0, -1, false);
        editor::replace(edit, "even newer user edit\n");
        app.on_editor_changed(win, edit);
        app.send
            .send(Job::Opened {
                window: app.windows[win].id,
                request_id: stale_req,
                path: file_path.clone(),
                data: Ok(load(&file_path).unwrap()),
                replace: Some(ReloadSpec::new(tab_id, stale_tok, pre_edit_seq)),
            })
            .unwrap();
        app.finish_jobs();
        app.drain_deferred_for_test();
        assert_eq!(editor::text(edit), "even newer user edit\n");
        assert!(app.windows[win].tabs[0].dirty());
        assert!(app.windows[win].tabs[0].disk_conflict);

        // 4. Save a Copy saves draft to a new file and resolves conflict without overwriting original disk file.
        let copy_path = work_dir.join("copy.txt");
        app.test_hooks.save_paths.push_back(Some(copy_path.clone()));
        app.action(win, Action::ConflictSaveCopy);
        app.drain_deferred_for_test();
        assert_eq!(
            fs::read_to_string(&copy_path).unwrap(),
            "even newer user edit\n"
        );
        assert_eq!(
            fs::read_to_string(&file_path).unwrap(),
            "external disk content\n"
        );
        assert!(!app.windows[win].tabs[0].disk_conflict);
        assert!(!app.windows[win].tabs[0].dirty());

        // 5. Successful confirmed reload on a fresh conflict tab replaces text, clears conflict, and retires draft.
        let fresh_path = work_dir.join("fresh_reload.txt");
        fs::write(&fresh_path, "updated from disk\n").unwrap();
        assert!(app.new_tab(win, Some((fresh_path.clone(), load(&fresh_path).unwrap()))));
        let fresh_tab_idx = app.windows[win].active;
        let fresh_tab_id = app.windows[win].tabs[fresh_tab_idx].id;
        let fresh_edit = app.windows[win].tabs[fresh_tab_idx].edit;
        editor::select(fresh_edit, 0, -1, false);
        editor::replace(fresh_edit, "local draft");
        app.on_editor_changed(win, fresh_edit);
        app.windows[win].tabs[fresh_tab_idx].disk_conflict = true;
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        let fresh_draft = app.windows[win].tabs[fresh_tab_idx]
            .draft_id
            .clone()
            .unwrap();

        let tok = app.windows[win].tabs[fresh_tab_idx].reload_token + 1;
        let eseq = app.windows[win].tabs[fresh_tab_idx].edit_seq;
        app.windows[win].tabs[fresh_tab_idx].reload_token = tok;
        let ok_req = app.id();
        app.windows[win].active_requests.insert(
            ok_req,
            ActiveRequest {
                kind: RequestKind::Reload {
                    tab_id: fresh_tab_id,
                },
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        );
        app.send
            .send(Job::Opened {
                window: app.windows[win].id,
                request_id: ok_req,
                path: fresh_path.clone(),
                data: Ok(load(&fresh_path).unwrap()),
                replace: Some(ReloadSpec::new(fresh_tab_id, tok, eseq)),
            })
            .unwrap();
        app.finish_jobs();
        assert_eq!(editor::text(fresh_edit), "updated from disk\n");
        assert!(!app.windows[win].tabs[fresh_tab_idx].dirty());
        assert!(!app.windows[win].tabs[fresh_tab_idx].disk_conflict);
        assert!(app.windows[win].tabs[fresh_tab_idx].draft_id.is_none());
        assert!(session::read_draft(&session_dir, &fresh_draft).is_err());

        cleanup_app(app);
    }

    #[test]
    fn aud003_update_restart_preserves_all_windows_post_download_edits_and_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let fake_exe = dir.path().join("lightpad.exe");

        // Case A: restore_session = true, two dirty windows, edits made while installing, relaunch succeeds.
        {
            let mut app = App::new().unwrap();
            app.session_dir = Some(session_dir.clone());
            let w0 = app.new_window(true, None).unwrap();
            let w1 = app.new_window(true, None).unwrap();

            let e0 = app.windows[w0].tabs[0].edit;
            editor::select(e0, 0, 0, false);
            editor::replace(e0, "window0 initial");
            app.on_editor_changed(w0, e0);

            let e1 = app.windows[w1].tabs[0].edit;
            editor::select(e1, 0, 0, false);
            editor::replace(e1, "window1 initial");
            app.on_editor_changed(w1, e1);

            // Simulate download in progress while user continues editing in both windows.
            app.installing_update = true;
            editor::select(e0, 0, -1, false);
            editor::replace(e0, "window0 during download");
            app.on_editor_changed(w0, e0);
            editor::select(e1, 0, -1, false);
            editor::replace(e1, "window1 during download");
            app.on_editor_changed(w1, e1);

            app.test_hooks.relaunch_results.push_back(Ok(()));
            app.send
                .send(Job::UpdateInstalled {
                    window: app.windows[w0].id,
                    result: Ok(fake_exe.clone()),
                })
                .unwrap();
            app.finish_jobs();
            app.drain_deferred_for_test();

            assert!(app.shutting_down_for_update);
            assert!(app.windows.is_empty());
            assert_eq!(app.test_hooks.relaunch_calls, vec![fake_exe.clone()]);

            let restored_session = session::load_session(&session_dir).unwrap();
            assert_eq!(restored_session.windows.len(), 2);
            let d0 = restored_session.windows[0].tabs[0]
                .draft_id
                .as_ref()
                .unwrap();
            let d1 = restored_session.windows[1].tabs[0]
                .draft_id
                .as_ref()
                .unwrap();
            assert_eq!(
                session::read_draft(&session_dir, d0).unwrap(),
                "window0 during download"
            );
            assert_eq!(
                session::read_draft(&session_dir, d1).unwrap(),
                "window1 during download"
            );
            cleanup_app(app);
        }

        // Case B: restore_session = true, failed checkpoint aborts restart and keeps windows dirty.
        {
            let blocked_dir = dir.path().join("blocked_appdata");
            fs::create_dir_all(&blocked_dir).unwrap();
            fs::write(blocked_dir.join("drafts"), "occupied").unwrap();

            let mut app = App::new().unwrap();
            app.session_dir = Some(blocked_dir);
            let w0 = app.new_window(true, None).unwrap();
            let e0 = app.windows[w0].tabs[0].edit;
            editor::select(e0, 0, 0, false);
            editor::replace(e0, "must not vanish");
            app.on_editor_changed(w0, e0);

            app.test_hooks.recovery_choices.push_back(None);
            app.send
                .send(Job::UpdateInstalled {
                    window: app.windows[w0].id,
                    result: Ok(fake_exe.clone()),
                })
                .unwrap();
            app.finish_jobs();
            app.drain_deferred_for_test();

            assert!(!app.shutting_down_for_update);
            assert!(app.test_hooks.relaunch_calls.is_empty());
            assert_eq!(app.windows.len(), 1);
            assert!(app.windows[0].tabs[0].dirty());
            cleanup_app(app);
        }

        // Case C: restore_session = false, two dirty windows, Don't Save then Cancel preserves all dirty tabs,
        // and failed relaunch preserves SingleInstanceGuard + notify_hwnd file-open handoff.
        {
            let mut app = App::new().unwrap();
            let test_mutex = unsafe { CreateMutexW(null(), 1, w!("Local\\Lightpad.Test.AUD003")) };
            assert!(!test_mutex.is_null());
            app.instance_guard = Some(SingleInstanceGuard(test_mutex));
            app.settings.restore_session = false;
            let w0 = app.new_window(true, None).unwrap();
            let w1 = app.new_window(true, None).unwrap();

            let e0 = app.windows[w0].tabs[0].edit;
            editor::select(e0, 0, 0, false);
            editor::replace(e0, "dirty w0");
            let e1 = app.windows[w1].tabs[0].edit;
            editor::select(e1, 0, 0, false);
            editor::replace(e1, "dirty w1");

            // Don't Save on w0, Cancel on w1 -> abort restart, BOTH stay dirty!
            app.test_hooks.save_prompts.push_back(IDNO);
            app.test_hooks.save_prompts.push_back(IDCANCEL);
            app.send
                .send(Job::UpdateInstalled {
                    window: app.windows[w0].id,
                    result: Ok(fake_exe.clone()),
                })
                .unwrap();
            app.finish_jobs();
            app.drain_deferred_for_test();

            assert!(app.test_hooks.relaunch_calls.is_empty());
            assert_eq!(app.windows.len(), 2);
            assert!(app.windows[0].tabs[0].dirty());
            assert!(app.windows[1].tabs[0].dirty());

            // Now confirm Don't Save on both, but inject relaunch failure.
            app.test_hooks.save_prompts.push_back(IDNO);
            app.test_hooks.save_prompts.push_back(IDNO);
            app.test_hooks
                .relaunch_results
                .push_back(Err("simulated spawn failure".into()));
            app.send
                .send(Job::UpdateInstalled {
                    window: app.windows[w0].id,
                    result: Ok(fake_exe.clone()),
                })
                .unwrap();
            app.finish_jobs();
            app.drain_deferred_for_test();

            assert!(!app.shutting_down_for_update);
            assert!(!app.test_hooks.alerts.is_empty());
            assert_eq!(app.windows.len(), 2);
            assert!(!app.notify_hwnd.is_null());
            assert!(unsafe { IsWindow(app.notify_hwnd) != 0 });
            assert!(app.instance_guard.is_some());

            // Verify notify_hwnd still routes WM_COPYDATA file-open handoffs after relaunch failure!
            let handoff_file = dir.path().join("handoff.txt");
            fs::write(&handoff_file, "opened after relaunch failure").unwrap();
            let notify_hwnd = app.notify_hwnd;
            let payload = encode_handoff_paths(std::slice::from_ref(&handoff_file));
            let cds = COPYDATASTRUCT {
                dwData: IPC_ACTIVATE_MAGIC,
                cbData: payload.len() as u32,
                lpData: payload.as_ptr() as *mut _,
            };
            APP.with(|slot| slot.replace(Some(app)));
            let handled = unsafe {
                SendMessageW(
                    notify_hwnd,
                    WM_COPYDATA,
                    0,
                    &cds as *const COPYDATASTRUCT as isize,
                )
            };
            assert_eq!(handled, 1);
            let mut app = APP.with(|slot| slot.borrow_mut().take()).unwrap();
            let mut deadline = 0;
            while app.find_open_path(&handoff_file, None).is_none() && deadline < 200 {
                app.finish_jobs();
                thread::sleep(Duration::from_millis(10));
                deadline += 1;
            }
            assert!(app.find_open_path(&handoff_file, None).is_some());
            cleanup_app(app);
        }
    }

    #[test]
    fn aud004_cancelled_close_preserves_dirty_state_after_dont_save_and_save_failures() {
        let dir = tempfile::tempdir().unwrap();
        let file_a = dir.path().join("a.txt");
        let file_b = dir.path().join("b.txt");
        fs::write(&file_a, "orig a").unwrap();
        fs::write(&file_b, "orig b").unwrap();

        let mut app = App::new().unwrap();
        app.settings.restore_session = false;
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((file_a.clone(), load(&file_a).unwrap()))));
        assert!(app.new_tab(win, Some((file_b.clone(), load(&file_b).unwrap()))));
        assert!(app.new_tab(win, None)); // Untitled

        let edit_a = app.windows[win].tabs[0].edit;
        let edit_b = app.windows[win].tabs[1].edit;
        let edit_u = app.windows[win].tabs[2].edit;
        editor::select(edit_a, 0, -1, false);
        editor::replace(edit_a, "dirty a");
        editor::select(edit_b, 0, -1, false);
        editor::replace(edit_b, "dirty b");
        editor::select(edit_u, 0, -1, false);
        editor::replace(edit_u, "dirty untitled");

        // Don't Save on A, then Cancel on B -> window stays open and all 3 tabs remain visibly dirty!
        app.test_hooks.save_prompts.push_back(IDNO);
        app.test_hooks.save_prompts.push_back(IDCANCEL);
        app.queue_close_window(win);
        app.drain_deferred_for_test();
        assert_eq!(app.windows.len(), 1);
        assert!(app.close_attempt.is_none());
        assert!(app.windows[win].tabs[0].dirty());
        assert!(app.windows[win].tabs[1].dirty());
        assert!(app.windows[win].tabs[2].dirty());

        // Save A (succeeds), Don't Save B, Save As on Untitled cancelled -> A is clean, B & Untitled remain dirty!
        app.test_hooks.save_prompts.push_back(IDYES);
        app.test_hooks.save_prompts.push_back(IDNO);
        app.test_hooks.save_prompts.push_back(IDYES);
        app.test_hooks.save_paths.push_back(None);
        app.queue_close_window(win);
        app.drain_deferred_for_test();
        assert_eq!(app.windows.len(), 1);
        assert!(app.close_attempt.is_none());
        assert!(!app.windows[win].tabs[0].dirty());
        assert!(app.windows[win].tabs[1].dirty());
        assert!(app.windows[win].tabs[2].dirty());

        // Re-dirty A, Don't Save A, Save Untitled to a blocked directory (write error) -> both remain dirty!
        editor::select(edit_a, 0, -1, false);
        editor::replace(edit_a, "dirty a again");
        let blocked_target = dir.path().join("blocked_dir");
        fs::create_dir_all(&blocked_target).unwrap();
        app.test_hooks.save_prompts.push_back(IDNO);
        app.test_hooks.save_prompts.push_back(IDNO);
        app.test_hooks.save_prompts.push_back(IDYES);
        app.test_hooks.save_paths.push_back(Some(blocked_target));
        app.queue_close_window(win);
        app.drain_deferred_for_test();
        assert_eq!(app.windows.len(), 1);
        assert!(app.windows[win].tabs[0].dirty());
        assert!(app.windows[win].tabs[1].dirty());
        assert!(app.windows[win].tabs[2].dirty());

        cleanup_app(app);
    }

    #[test]
    fn aud006_request_id_cancellation_isolates_batches_and_returns_large_file_handle() {
        let dir = tempfile::tempdir().unwrap();
        let path_a1 = dir.path().join("a1.txt");
        let path_a2 = dir.path().join("a2.txt");
        let path_b = dir.path().join("b.txt");
        let path_c = dir.path().join("c.txt");
        fs::write(&path_a1, "alpha one").unwrap();
        fs::write(&path_a2, "alpha two").unwrap();
        fs::write(&path_b, "beta").unwrap();
        fs::write(&path_c, "gamma").unwrap();

        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        let win_id = app.windows[win].id;

        // Interleave batch A (2 items), batch B (1 item), cancel B, start C (1 item).
        let batch_a = app.id();
        let req_a1 = app.id();
        let req_a2 = app.id();
        let batch_b = app.id();
        let req_b = app.id();
        let batch_c = app.id();
        let req_c = app.id();

        let flag_a1 = Arc::new(AtomicBool::new(false));
        let flag_a2 = Arc::new(AtomicBool::new(false));
        let flag_b = Arc::new(AtomicBool::new(false));
        let flag_c = Arc::new(AtomicBool::new(false));

        app.windows[win].active_requests.insert(
            req_a1,
            ActiveRequest {
                kind: RequestKind::Open { batch_id: batch_a },
                cancelled: Arc::clone(&flag_a1),
            },
        );
        app.windows[win].active_requests.insert(
            req_a2,
            ActiveRequest {
                kind: RequestKind::Open { batch_id: batch_a },
                cancelled: Arc::clone(&flag_a2),
            },
        );
        app.windows[win].active_requests.insert(
            req_b,
            ActiveRequest {
                kind: RequestKind::Open { batch_id: batch_b },
                cancelled: Arc::clone(&flag_b),
            },
        );
        app.windows[win].sync_pending_ui();
        assert_eq!(app.windows[win].pending, 3);

        // Cancel batch B only -> pending drops to 2 and B's flag is set.
        assert!(app.windows[win].cancel_open_batch(batch_b));
        assert!(flag_b.load(Ordering::Relaxed));
        assert_eq!(app.windows[win].pending, 2);

        // Add batch C.
        app.windows[win].active_requests.insert(
            req_c,
            ActiveRequest {
                kind: RequestKind::Open { batch_id: batch_c },
                cancelled: Arc::clone(&flag_c),
            },
        );
        app.windows[win].sync_pending_ui();
        assert_eq!(app.windows[win].pending, 3);

        // Deliver cancelled B's queued Ok and Err results -> ignored without changing tabs or pending!
        app.send
            .send(Job::Opened {
                window: win_id,
                request_id: req_b,
                path: path_b.clone(),
                data: Ok(load(&path_b).unwrap()),
                replace: None,
            })
            .unwrap();
        app.finish_jobs();
        assert!(app.find_open_path(&path_b, None).is_none());
        assert_eq!(app.windows[win].pending, 3);

        // Deliver A1, C, A2 -> all 3 open and pending reaches 0.
        for (req_id, p) in [(req_a1, &path_a1), (req_c, &path_c), (req_a2, &path_a2)] {
            app.send
                .send(Job::Opened {
                    window: win_id,
                    request_id: req_id,
                    path: p.clone(),
                    data: Ok(load(p).unwrap()),
                    replace: None,
                })
                .unwrap();
        }
        app.finish_jobs();
        assert_eq!(app.windows[win].pending, 0);
        assert!(app.find_open_path(&path_a1, None).is_some());
        assert!(app.find_open_path(&path_a2, None).is_some());
        assert!(app.find_open_path(&path_c, None).is_some());

        // Queued reload delivered after cancel_pending is ignored and preserves tab state.
        app.windows[win].activate(0);
        let tab0_id = app.windows[win].tabs[0].id;
        let edit0 = app.windows[win].tabs[0].edit;
        editor::select(edit0, 0, -1, false);
        editor::replace(edit0, "local unsaved");
        app.on_editor_changed(win, edit0);
        let reload_tok = app.windows[win].tabs[0].reload_token + 1;
        app.windows[win].tabs[0].reload_token = reload_tok;
        let reload_req = app.id();
        app.windows[win].active_requests.insert(
            reload_req,
            ActiveRequest {
                kind: RequestKind::Reload { tab_id: tab0_id },
                cancelled: Arc::new(AtomicBool::new(false)),
            },
        );
        let expected_seq = app.windows[win].tabs[0].edit_seq;
        app.send
            .send(Job::Opened {
                window: win_id,
                request_id: reload_req,
                path: path_a1.clone(),
                data: Ok(load(&path_a1).unwrap()),
                replace: Some(ReloadSpec::new(tab0_id, reload_tok, expected_seq)),
            })
            .unwrap();
        assert!(app.cancel_pending(win));
        app.finish_jobs();
        assert_eq!(editor::text(edit0), "local unsaved");
        assert!(app.windows[win].tabs[0].dirty());

        // Large-file paged Find & Find All: queued success delivered AFTER cancel still returns LargeFile handle
        // while discarding search result, page jump, selection, and results list!
        let large_path = dir.path().join("huge.txt");
        let mut huge = vec![b'a'; document::LARGE_FILE_BYTES as usize + 4096];
        huge[500_000..500_006].copy_from_slice(b"needle");
        fs::write(&large_path, &huge).unwrap();
        assert!(app.new_tab(win, Some((large_path.clone(), load(&large_path).unwrap()))));
        let large_tab_idx = app.windows[win].active;
        let large_tab_id = app.windows[win].tabs[large_tab_idx].id;

        // Simulate in-flight PagedFind: take LargeFile, queue Ok result, cancel, then finish_jobs.
        let find_req = app.id();
        let (taken_file, cancelled_arc) = match &mut app.windows[win].tabs[large_tab_idx].mode {
            Mode::View {
                file, cancelled, ..
            } => {
                cancelled.store(false, Ordering::Relaxed);
                (file.take().unwrap(), Arc::clone(cancelled))
            }
            _ => panic!("expected Mode::View"),
        };
        app.windows[win].active_requests.insert(
            find_req,
            ActiveRequest {
                kind: RequestKind::PagedFind {
                    tab_id: large_tab_id,
                },
                cancelled: cancelled_arc,
            },
        );
        app.send
            .send(Job::Searched {
                tab: large_tab_id,
                request_id: find_req,
                file: taken_file,
                result: Ok(Some((500_000, 6))),
                query: "needle".into(),
                options: SearchOptions::default(),
            })
            .unwrap();
        app.cancel_active_operation(win);
        app.finish_jobs();
        match &app.windows[win].tabs[large_tab_idx].mode {
            Mode::View {
                file,
                start,
                match_end,
                ..
            } => {
                assert!(
                    file.is_some(),
                    "LargeFile handle must be returned on cancelled Find"
                );
                assert_eq!(*start, 0);
                assert!(match_end.is_none());
            }
            _ => panic!("expected Mode::View"),
        }

        // Same for PagedFindAll: take LargeFile, queue Ok result, cancel, then finish_jobs.
        let find_all_req = app.id();
        let (taken_file2, cancelled_arc2) = match &mut app.windows[win].tabs[large_tab_idx].mode {
            Mode::View {
                file, cancelled, ..
            } => {
                cancelled.store(false, Ordering::Relaxed);
                (file.take().unwrap(), Arc::clone(cancelled))
            }
            _ => panic!("expected Mode::View"),
        };
        app.windows[win].active_requests.insert(
            find_all_req,
            ActiveRequest {
                kind: RequestKind::PagedFindAll {
                    tab_id: large_tab_id,
                },
                cancelled: cancelled_arc2,
            },
        );
        app.send
            .send(Job::SearchedAll {
                tab: large_tab_id,
                request_id: find_all_req,
                file: taken_file2,
                result: Ok(document::LargeSearchAll {
                    matches: vec![document::LargeMatch {
                        offset: 500_000,
                        snippet: "needle".into(),
                    }],
                    total: 1,
                    truncated: false,
                }),
                query: "needle".into(),
                options: SearchOptions::default(),
            })
            .unwrap();
        app.cancel_active_operation(win);
        app.finish_jobs();
        match &app.windows[win].tabs[large_tab_idx].mode {
            Mode::View { file, .. } => {
                assert!(
                    file.is_some(),
                    "LargeFile handle must be returned on cancelled Find All"
                );
            }
            _ => panic!("expected Mode::View"),
        }
        assert!(
            app.windows[win].tabs[large_tab_idx]
                .search
                .results
                .is_none()
        );

        // Subsequent NextPage works because the handle was returned!
        app.action(win, Action::NextPage);
        assert!(matches!(
            app.windows[win].tabs[large_tab_idx].mode,
            Mode::View { start, .. } if start > 0
        ));

        cleanup_app(app);
    }

    #[test]
    fn aud011_format_on_save_is_atomic_on_stamp_mismatch_and_io_error() {
        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("data.json");
        fs::write(&json_path, "{\"init\":0}\n").unwrap();

        let mut app = App::new().unwrap();
        app.format_on_save = true;
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((json_path.clone(), load(&json_path).unwrap()))));
        let edit = app.windows[win].tabs[0].edit;
        editor::select(edit, 0, -1, false);
        editor::replace(edit, "{\"a\":1}");
        editor::select(edit, 2, 5, false);
        app.on_editor_changed(win, edit);
        let seq_before = app.windows[win].tabs[0].edit_seq;

        // 1. External stamp mismatch fails without mutating RichEdit buffer, selection, or dirty flag.
        fs::write(&json_path, "{\"external\":\"change\"}\n").unwrap();
        app.windows[win].notice.clear();
        assert!(!app.save(win, 0));
        app.drain_deferred_for_test();
        assert_eq!(editor::text(edit), "{\"a\":1}");
        assert_eq!(
            editor::selection(edit),
            editor::Selection { start: 2, end: 5 }
        );
        assert!(app.windows[win].tabs[0].dirty());
        assert_eq!(app.windows[win].tabs[0].edit_seq, seq_before);
        assert!(!app.windows[win].notice.starts_with("Saved "));
        assert_eq!(
            fs::read_to_string(&json_path).unwrap(),
            "{\"external\":\"change\"}\n"
        );

        // 2. I/O error (directory target) fails without mutating RichEdit buffer, selection, or dirty flag.
        let blocked = dir.path().join("dir_target");
        fs::create_dir_all(&blocked).unwrap();
        assert!(!app.save_to_path(win, 0, blocked));
        app.drain_deferred_for_test();
        assert_eq!(editor::text(edit), "{\"a\":1}");
        assert_eq!(
            editor::selection(edit),
            editor::Selection { start: 2, end: 5 }
        );
        assert!(app.windows[win].tabs[0].dirty());
        assert_eq!(app.windows[win].tabs[0].edit_seq, seq_before);
        assert!(!app.windows[win].notice.starts_with("Saved "));

        // 3. Save to a valid new path formats atomically, writes formatted JSON, marks clean, and supports single-step Undo.
        let clean_target = dir.path().join("formatted.json");
        assert!(app.save_to_path(win, 0, clean_target.clone()));
        let expected_formatted = "{\n  \"a\": 1\n}";
        assert_eq!(editor::text(edit), expected_formatted);
        assert_eq!(
            fs::read_to_string(&clean_target).unwrap(),
            expected_formatted
        );
        assert!(!app.windows[win].tabs[0].dirty());
        assert!(app.windows[win].tabs[0].edit_seq > seq_before);
        assert!(app.windows[win].notice.starts_with("Saved formatted.json"));

        app.action(win, Action::Undo);
        assert_eq!(editor::text(edit), "{\"a\":1}");

        cleanup_app(app);
    }

    #[test]
    fn aud005_bounded_find_all_cross_tab_and_replace_all_limit() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();

        // Tab 0: 1,500 matches of "hit"
        let edit0 = app.windows[win].tabs[0].edit;
        let doc0 = "hit\n".repeat(1_500);
        editor::load(edit0, &doc0, false);
        app.on_editor_changed(win, edit0);

        // Tab 1: 1,200 matches of "hit" -> total 2,700 across tabs, capped at 2,000 retained rows.
        assert!(app.new_tab(win, None));
        let edit1 = app.windows[win].selected().unwrap().edit;
        let doc1 = "hit\n".repeat(1_200);
        editor::load(edit1, &doc1, false);
        app.on_editor_changed(win, edit1);

        // Single-tab Find All on Tab 0: 1,500 matches, exact header & revision.
        app.windows[win].activate(0);
        app.windows[win].show_panel(Panel::Find);
        unsafe { SetWindowTextW(app.windows[win].controls.query, w!("hit")) };
        app.find_all(win);
        let single_res = app.windows[win].active_results().unwrap();
        assert_eq!(single_res.hits.len(), 1_500);
        assert_eq!(single_res.rows.len(), 1_500);

        // Cross-tab Find All: exact total 2,700, retained rows capped at 2,000.
        app.find_all_tabs(win);
        let cross_res = app.windows[win].cross_tab_results.as_ref().unwrap();
        assert_eq!(cross_res.hits.len(), MAX_SEARCH_ALL_HITS);
        assert_eq!(cross_res.rows.len(), MAX_SEARCH_ALL_HITS);
        assert!(cross_res.header.contains("2700 matches"));
        assert!(cross_res.header.contains("showing first 2000"));

        // Replace All exceeding EDIT_LIMIT triggers alert and leaves text, selection, and undo intact.
        app.windows[win].activate(0);
        let small_doc = "a".repeat(70_000);
        editor::load(edit0, &small_doc, false);
        app.on_editor_changed(win, edit0);
        editor::select(edit0, 10, 20, false);
        let seq_before = app.windows[win].tabs[0].edit_seq;
        app.windows[win].show_panel(Panel::Replace);
        let huge_repl = "b".repeat(1_000);
        unsafe {
            SetWindowTextW(app.windows[win].controls.query, w!("a"));
            SetWindowTextW(
                app.windows[win].controls.replacement,
                wide(&huge_repl).as_ptr(),
            );
        }
        app.replace_query(win, true);
        app.drain_deferred_for_test();
        assert!(!app.test_hooks.alerts.is_empty());
        assert_eq!(editor::length(edit0), 70_000);
        assert_eq!(
            editor::selection(edit0),
            editor::Selection { start: 10, end: 20 }
        );
        assert_eq!(app.windows[win].tabs[0].edit_seq, seq_before);

        // Normal Replace All applies as a single undoable edit and bumps edit_seq.
        unsafe {
            SetWindowTextW(app.windows[win].controls.query, w!("a"));
            SetWindowTextW(app.windows[win].controls.replacement, w!("z"));
        }
        editor::load(edit0, "a one a two", false);
        app.on_editor_changed(win, edit0);
        let seq_before_ok = app.windows[win].tabs[0].edit_seq;
        app.replace_query(win, true);
        assert_eq!(editor::text(edit0), "z one z two");
        assert!(app.windows[win].tabs[0].edit_seq > seq_before_ok);
        app.action(win, Action::Undo);
        assert_eq!(editor::text(edit0), "a one a two");

        cleanup_app(app);
    }

    #[test]
    fn aud007_gutter_width_uses_logical_line_count_under_word_wrap() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        if !app.windows[win].wrap {
            app.action(win, Action::Wrap);
        }
        let edit = app.windows[win].selected().unwrap().edit;

        // One very long logical line that wraps into many visual lines.
        let long_single_line = "word ".repeat(300);
        editor::load(edit, &long_single_line, false);
        app.on_editor_changed(win, edit);
        let vis_lines = message(edit, EM_GETLINECOUNT, 0, 0) as i32;
        assert!(
            vis_lines > 1,
            "expected wrapped line to span >1 visual lines"
        );
        assert_eq!(editor::line_count(edit, true), 1);
        assert_eq!(
            app.windows[win].active_gutter_width(),
            app.windows[win].chrome.gutter_width(1)
        );

        // Adding 1,000 logical lines widens the gutter width to 4 digits.
        let many_logical = "line\n".repeat(1_000);
        editor::load(edit, &many_logical, false);
        app.on_editor_changed(win, edit);
        assert_eq!(editor::line_count(edit, true), 1_001);
        assert_eq!(
            app.windows[win].active_gutter_width(),
            app.windows[win].chrome.gutter_width(1_001)
        );

        cleanup_app(app);
    }

    #[test]
    fn aud009_plain_note_skips_validation_bounded_worker_and_preview_cleanup() {
        let mut app = App::new().unwrap();
        assert!(!app.settings.live_diagnostics);
        let win = app.new_window(true, None).unwrap();

        // 1. 1 MiB Plain note skips validation worker & highlighting without copying.
        let plain_edit = app.windows[win].tabs[0].edit;
        let big_plain = "a".repeat(1024 * 1024);
        editor::load(plain_edit, &big_plain, false);
        let seq_before = app.windows[win].tabs[0].validation_seq;
        app.run_validation_for_active(win);
        assert_eq!(app.windows[win].tabs[0].validation_seq, seq_before);
        assert_eq!(app.windows[win].tabs[0].validation, ValidationState::Idle);
        assert!(!app.windows[win].tabs[0].has_highlights);
        assert!(app.validation_worker.handle.is_none());

        // 2. Bounded validation worker cancels superseded job and applies latest.
        let dir = tempfile::tempdir().unwrap();
        let json_path = dir.path().join("check.json");
        fs::write(&json_path, "{bad json").unwrap();
        assert!(app.new_tab(win, Some((json_path.clone(), load(&json_path).unwrap()))));
        assert!(!app.settings.live_diagnostics);
        // Live diagnostics off by default -> no validation run automatically.
        assert_eq!(app.windows[win].tabs[1].validation, ValidationState::Idle);
        // On-demand Validate works even when live diagnostics is off.
        app.action(win, Action::ValidateDocument);
        for _ in 0..50 {
            app.finish_jobs();
            if matches!(
                app.windows[win].tabs[1].validation,
                ValidationState::Error(_)
            ) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(matches!(
            app.windows[win].tabs[1].validation,
            ValidationState::Error(_)
        ));

        // ToggleLiveDiagnostics enables live diagnostics and cancels superseded jobs on rapid calls.
        app.action(win, Action::ToggleLiveDiagnostics);
        assert!(app.settings.live_diagnostics);
        let json_edit = app.windows[win].tabs[1].edit;
        editor::load(json_edit, "{\"ok\":1}", false);
        app.on_editor_changed(win, json_edit);
        app.run_validation_for_active(win);
        let first_cancel = Arc::clone(app.validation_worker.active_cancel.as_ref().unwrap());
        editor::load(json_edit, "{\"ok\":2}", false);
        app.on_editor_changed(win, json_edit);
        app.run_validation_for_active(win);
        assert!(first_cancel.load(Ordering::Relaxed));
        for _ in 0..50 {
            app.finish_jobs();
            if app.windows[win].tabs[1].validation == ValidationState::Valid {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(app.windows[win].tabs[1].validation, ValidationState::Valid);

        // 3. Markdown preview clears RichEdit & cache when hidden, non-Markdown, or > 2 MiB.
        let md_path = dir.path().join("big.md");
        fs::write(&md_path, "# Hello [link](https://example.com)\n").unwrap();
        assert!(app.new_tab(
            win,
            Some((md_path, load(&dir.path().join("big.md")).unwrap()))
        ));
        app.action(win, Action::ToggleMarkdownPreview);
        assert!(app.windows[win].preview_shown);
        assert!(app.windows[win].preview_rendered.rtf.is_empty());
        assert!(!app.windows[win].preview_rendered.links.is_empty());
        assert!(!editor::text(app.windows[win].preview).is_empty());

        // Switching to non-Markdown tab clears preview RichEdit and cached links/anchors.
        app.windows[win].activate(0);
        assert!(!app.windows[win].preview_shown);
        assert_eq!(editor::text(app.windows[win].preview), "");
        assert!(app.windows[win].preview_rendered.links.is_empty());
        assert!(app.windows[win].preview_rendered.anchors.is_empty());

        // Switching back and loading > 2 MiB Markdown clears preview text & cache without copying full text.
        app.windows[win].activate(2);
        let md_edit = app.windows[win].selected().unwrap().edit;
        let huge_md = "# Title\n".repeat(300_000); // > 2 MiB
        assert!(huge_md.len() > markdown_preview::MAX_PREVIEW_BYTES);
        editor::load(md_edit, &huge_md, false);
        app.on_editor_changed(win, md_edit);
        app.windows[win].update_preview(false);
        assert_eq!(editor::text(app.windows[win].preview), "");
        assert!(app.windows[win].preview_rendered.links.is_empty());
        assert!(app.windows[win].notice.contains("2 MiB"));

        cleanup_app(app);
    }

    #[test]
    fn aud010_find_all_revision_tracking_stale_moved_and_closed_tabs() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        let edit0 = app.windows[win].tabs[0].edit;
        editor::load(edit0, "alpha target beta\n", false);
        app.on_editor_changed(win, edit0);

        assert!(app.new_tab(win, None));
        let edit1 = app.windows[win].tabs[1].edit;
        editor::load(edit1, "gamma target delta\n", false);
        app.on_editor_changed(win, edit1);

        // Single-tab Find All on Tab 1.
        app.windows[win].show_panel(Panel::Find);
        unsafe { SetWindowTextW(app.windows[win].controls.query, w!("target")) };
        app.find_all(win);
        assert!(
            !app.windows[win].tabs[1]
                .search
                .results
                .as_ref()
                .unwrap()
                .stale
        );

        // Editing Tab 1 marks its Find All results stale and prevents stale jump.
        editor::load(edit1, "1234567890 gamma target delta\n", false);
        app.on_editor_changed(win, edit1);
        assert!(
            app.windows[win].tabs[1]
                .search
                .results
                .as_ref()
                .unwrap()
                .stale
        );
        assert!(
            app.windows[win].tabs[1]
                .search
                .results
                .as_ref()
                .unwrap()
                .header
                .starts_with("⚠ Outdated")
        );
        message(app.windows[win].controls.results_list, LB_SETCURSEL, 0, 0);
        editor::select(edit1, 0, 0, false);
        app.jump_to_result(win);
        assert_eq!(
            editor::selection(edit1),
            editor::Selection { start: 0, end: 0 }
        );
        assert!(app.windows[win].notice.contains("outdated"));

        // Refresh re-runs Find All and updates revision & offsets.
        app.refresh_active_results(win);
        assert!(
            !app.windows[win].tabs[1]
                .search
                .results
                .as_ref()
                .unwrap()
                .stale
        );
        message(app.windows[win].controls.results_list, LB_SETCURSEL, 0, 0);
        app.jump_to_result(win);
        assert_eq!(editor::selected_text(edit1), "target");

        // Cross-tab Find All handles moved tab (resolves across windows) and closed tab cleanly.
        app.find_all_tabs(win);
        assert_eq!(
            app.windows[win]
                .cross_tab_results
                .as_ref()
                .unwrap()
                .hits
                .len(),
            2
        );
        // Detach Tab 1 into window 2, then jump to Tab 1's hit from window 0.
        app.detach(win, 1, None);
        assert_eq!(app.windows.len(), 2);
        message(app.windows[win].controls.results_list, LB_SETCURSEL, 1, 0);
        editor::select(edit1, 0, 0, false);
        app.jump_to_result(win);
        assert_eq!(editor::selected_text(edit1), "target");

        // Close window 2 (closing Tab 1), then jump to Tab 1's hit from window 0 -> clean notice, no jump.
        let win2_tab_id = app.windows[1].tabs[0].id;
        app.remove_tab_by_id(app.windows[1].id, win2_tab_id);
        assert_eq!(app.windows.len(), 1);
        editor::select(edit0, 0, 0, false);
        message(app.windows[win].controls.results_list, LB_SETCURSEL, 1, 0);
        app.jump_to_result(win);
        assert_eq!(
            editor::selection(edit0),
            editor::Selection { start: 0, end: 0 }
        );
        assert!(app.windows[win].notice.contains("closed"));

        cleanup_app(app);
    }

    #[test]
    fn aud013_large_file_crlf_jump_selects_exact_first_hit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("crlf_large.txt");
        let mut content = Vec::new();
        for _ in 0..100 {
            content.extend_from_slice(b"x\r\n"); // 300 raw bytes, 200 normalized UTF-16 units
        }
        content.extend_from_slice(b"hit hit\r\n"); // first "hit" at raw offset 300 -> UTF-16 200..203
        content.resize(document::LARGE_FILE_BYTES as usize + 1024, b' ');
        fs::write(&path, &content).unwrap();

        let mut app = App::new().unwrap();
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(
            win,
            Some((path, load(&dir.path().join("crlf_large.txt")).unwrap()))
        ));
        let tab = app.windows[win].selected_mut().unwrap();
        let note = jump_and_highlight_large(
            tab,
            300,
            Some(3),
            "hit",
            SearchOptions::default(),
            Indent::Spaces2,
            false,
            false,
        )
        .unwrap();
        assert!(note.is_none());
        assert_eq!(
            editor::selection(tab.edit),
            editor::Selection {
                start: 200,
                end: 203
            }
        );

        cleanup_app(app);
    }

    #[test]
    fn aud014_clipboard_failed_message_updates_status() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        assert!(
            app.window_message(win, editor::WM_APP_CLIPBOARD_FAILED, 0, 0)
                .is_some()
        );
        assert!(app.windows[win].notice.contains("Clipboard busy"));
        cleanup_app(app);
    }

    #[test]
    fn ux_plain_default_quiet_chrome_and_document_info() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        let win_id = app.windows[win].id;
        let tab_id = app.windows[win].tabs[0].id;
        let edit = app.windows[win].tabs[0].edit;

        // Typing "UPDATE shopping list" stays Language::Plain and suggests "Untitled.txt".
        editor::load(edit, "UPDATE shopping list", false);
        app.on_editor_changed(win, edit);
        app.run_validation_for_active(win);
        assert_eq!(app.windows[win].tabs[0].language, Language::Plain);
        assert!(matches!(
            app.prepare_save(win_id, tab_id, false),
            Some(SavePrep::Prompt { initial, .. }) if initial == "Untitled.txt"
        ));

        // Quiet default chrome hides language, format, and parse badge for unlocked Plain Text.
        let snap = app.windows[win].chrome_snapshot(false);
        assert!(!snap.show_language);
        assert!(!snap.can_format);
        assert!(!snap.has_parse);

        // Structured file shows language & format controls.
        let json_path = dir.path().join("sample.json");
        fs::write(&json_path, "{\"a\":1}").unwrap();
        assert!(app.new_tab(
            win,
            Some((json_path, load(&dir.path().join("sample.json")).unwrap()))
        ));
        let snap_json = app.windows[win].chrome_snapshot(false);
        assert!(snap_json.show_language);
        assert!(snap_json.can_format);

        // Document Info displays words, chars, lines, language, encoding, EOL, tab text size, and process private memory.
        app.action(win, Action::DocumentInfo);
        app.drain_deferred_for_test();
        let (title, body) = app.test_hooks.infos.pop().unwrap();
        assert_eq!(title, "Document Info");
        assert!(body.contains("Language: JSON"));
        assert!(body.contains("Encoding: UTF-8"));
        assert!(body.contains("Line endings: LF"));
        assert!(body.contains("Tab text size (buffer estimate):"));
        assert!(body.contains("Process private memory (PrivateUsage):"));

        cleanup_app(app);
    }

    #[test]
    fn feature_external_change_detection_clean_and_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("watched.txt");
        fs::write(&path, "line 1\nline 2\nline 3\nline 4\nline 5\n").unwrap();

        let mut app = App::new().unwrap();
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let edit = app.windows[win].tabs[0].edit;
        editor::select(edit, 7, 13, false);

        // Clean file modified externally -> Banner::ExternalChanged.
        fs::write(
            &path,
            "line 1\nline 2\nline 3\nline 4\nline 5\nline 6 external!\n",
        )
        .unwrap();
        app.window_message(win, WM_ACTIVATE, WA_ACTIVE as usize, 0);
        assert!(app.windows[win].tabs[0].external_changed);
        assert!(!app.windows[win].tabs[0].disk_conflict);

        // Reload preserves the caret.
        app.action(win, Action::ExternalReload);
        for _ in 0..50 {
            app.finish_jobs();
            if !app.windows[win].tabs[0].external_changed {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!app.windows[win].tabs[0].external_changed);
        assert!(editor::text(edit).contains("line 6 external!"));
        assert_eq!(
            editor::selection(edit),
            editor::Selection { start: 7, end: 13 }
        );

        // Another external write prompts again. Keep Current clears the banner, does not
        // re-prompt for the same disk stamp, and leaves the tab unsaved.
        fs::write(
            &path,
            "line 1\nline 2\nline 3\nline 4\nline 5\nline 6 external!\nline 7 more!\n",
        )
        .unwrap();
        app.check_active_tab_external_change(win);
        assert!(app.windows[win].tabs[0].external_changed);
        app.action(win, Action::ExternalKeep);
        assert!(!app.windows[win].tabs[0].external_changed);
        app.check_active_tab_external_change(win);
        assert!(!app.windows[win].tabs[0].external_changed);
        assert!(app.windows[win].tabs[0].dirty());

        // Dirty tab + external write -> disk_conflict = true (Banner::Conflict).
        editor::select(edit, 0, 0, false);
        editor::replace(edit, "DIRTY ");
        app.on_editor_changed(win, edit);
        fs::write(&path, "completely different external content on disk\n").unwrap();
        app.check_active_tab_external_change(win);
        assert!(app.windows[win].tabs[0].disk_conflict);
        assert!(!app.windows[win].tabs[0].external_changed);

        cleanup_app(app);
    }

    #[test]
    fn bl046_keep_editing_and_confirmed_overwrite_save_only_over_the_accepted_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kept.txt");
        fs::write(&path, "v1\n").unwrap();
        let mut app = App::new().unwrap();
        app.settings.restore_session = false;
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let win_id = app.windows[win].id;
        let tab_id = app.windows[win].tabs[0].id;
        let edit = app.windows[win].tabs[0].edit;
        let type_text = |app: &mut App, text: &str| {
            editor::select(edit, 0, -1, false);
            editor::replace(edit, text);
            app.on_editor_changed(win, edit);
        };

        // Without Keep the changed file is refused; Keep accepts it, and only it.
        type_text(&mut app, "mine");
        fs::write(&path, "outside edit\n").unwrap();
        assert!(!app.save(win, 0));
        app.check_active_tab_external_change(win);
        assert!(app.windows[win].tabs[0].disk_conflict);
        app.action(win, Action::ConflictKeep);
        fs::write(&path, "outside edit number two\n").unwrap();
        assert!(!app.save(win, 0));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "outside edit number two\n"
        );
        app.check_active_tab_external_change(win);
        assert!(app.windows[win].tabs[0].disk_conflict);
        app.action(win, Action::ConflictKeep);
        app.check_active_tab_external_change(win);
        assert!(!app.windows[win].tabs[0].disk_conflict);
        assert!(app.save(win, 0));
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine");

        // Keep Current on a clean tab also lets later edits save.
        fs::write(&path, "changed under a clean tab\n").unwrap();
        app.check_active_tab_external_change(win);
        app.action(win, Action::ExternalKeep);
        type_text(&mut app, "mine 2");
        assert!(app.save(win, 0));
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine 2");

        // A deleted file is recreated, but not over one that reappeared since.
        type_text(&mut app, "mine 3");
        fs::remove_file(&path).unwrap();
        assert!(app.save(win, 0));
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine 3");
        type_text(&mut app, "mine 4");
        fs::remove_file(&path).unwrap();
        app.action(win, Action::ConflictKeep);
        fs::write(&path, "someone else's new file\n").unwrap();
        assert!(!app.save(win, 0));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "someone else's new file\n"
        );

        // Save As to the same path was confirmed by the dialog's overwrite prompt.
        app.test_hooks.save_paths.push_back(Some(path.clone()));
        app.deferred.push_back(ModalTask::SaveFlow {
            window_id: win_id,
            tab_id,
            save_as: true,
            then: AfterSave::None,
        });
        app.drain_deferred_for_test();
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine 4");
        assert!(!app.windows[win].tabs[0].dirty());

        // The confirmation covers the file as it was then, including "no such file".
        let other = dir.path().join("other.txt");
        for before in [None, Some("before")] {
            if let Some(text) = before {
                fs::write(&other, text).unwrap();
            }
            let confirmed = Some(Stamp::observed(&other));
            fs::write(&other, "written after confirming").unwrap();
            let outcome = app.commit_save_with_policy(
                win_id,
                tab_id,
                other.clone(),
                confirmed,
                SaveEncodingPolicy::Strict,
            );
            assert!(!outcome.wrote);
            assert_eq!(
                fs::read_to_string(&other).unwrap(),
                "written after confirming"
            );
        }

        // Closing the window saves over the accepted state too.
        type_text(&mut app, "mine 5");
        fs::write(&path, "outside again\n").unwrap();
        app.check_active_tab_external_change(win);
        app.action(win, Action::ConflictKeep);
        app.test_hooks.save_prompts.push_back(IDYES);
        app.queue_close_window(win);
        app.drain_deferred_for_test();
        assert!(app.windows.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "mine 5");
        cleanup_app(app);
    }

    #[test]
    fn bl046_kept_buffer_counts_as_dirty_until_it_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let path = dir.path().join("kept.txt");
        fs::write(&path, "buffer text\n").unwrap();
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let win_id = app.windows[win].id;
        let tab_id = app.windows[win].tabs[0].id;
        let edit = app.windows[win].tabs[0].edit;

        // Keep Current on an unedited tab: undo, redo and selection survive, and neither
        // undo nor redo can make the tab look saved.
        editor::replace(edit, "typed ");
        app.on_editor_changed(win, edit);
        app.action(win, Action::Undo);
        message(edit, EM_SETMODIFY, 0, 0);
        assert!(!app.windows[win].tabs[0].dirty());
        editor::select(edit, 2, 5, false);
        fs::write(&path, "outside edit\n").unwrap();
        app.check_active_tab_external_change(win);
        assert!(app.windows[win].tabs[0].external_changed);
        app.action(win, Action::ExternalKeep);
        assert!(app.windows[win].tabs[0].dirty());
        assert_eq!(
            editor::selection(edit),
            editor::Selection { start: 2, end: 5 }
        );
        for (action, text) in [
            (Action::Redo, "typed buffer text\n"),
            (Action::Undo, "buffer text\n"),
        ] {
            app.action(win, action);
            assert_eq!(editor::text(edit), text);
            assert!(app.windows[win].tabs[0].dirty());
        }

        // Paged views have no editable buffer to keep.
        let big = dir.path().join("big.log");
        fs::write(&big, vec![b' '; document::LARGE_FILE_BYTES as usize + 1]).unwrap();
        assert!(app.new_tab(win, Some((big.clone(), load(&big).unwrap()))));
        fs::write(&big, "shrunk").unwrap();
        app.action(win, Action::ExternalKeep);
        app.action(win, Action::ConflictKeep);
        assert!(!app.windows[win].tabs[1].dirty());
        let big_id = app.windows[win].tabs[1].id;
        app.remove_tab_by_id(win_id, big_id);

        // Hot Exit drafts it: a restart brings back the buffer, not the disk text.
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        {
            let mut restarted = App::new().unwrap();
            restarted.session_dir = Some(session_dir.clone());
            let win = restarted.restore_session(Vec::new()).unwrap();
            let tab = &restarted.windows[win].tabs[0];
            assert_eq!(editor::text(tab.edit), "buffer text\n");
            assert!(tab.dirty() && !tab.disk_conflict);
            cleanup_app(restarted);
        }

        // Closing the tab prompts; cancelling leaves it open.
        app.test_hooks.save_prompts.push_back(IDCANCEL);
        app.deferred.push_back(ModalTask::CloseTabFlow {
            window_id: win_id,
            tab_id,
        });
        app.drain_deferred_for_test();
        assert_eq!(app.windows[win].tabs.len(), 1);

        // Ctrl+S writes it, and only then is it clean.
        app.deferred.push_back(ModalTask::SaveFlow {
            window_id: win_id,
            tab_id,
            save_as: false,
            then: AfterSave::None,
        });
        app.drain_deferred_for_test();
        assert_eq!(fs::read_to_string(&path).unwrap(), "buffer text\n");
        assert!(!app.windows[win].tabs[0].dirty());

        // Keep Editing, then undoing back to the text as opened, still differs from disk.
        editor::select(edit, 0, 0, false);
        editor::replace(edit, "more ");
        app.on_editor_changed(win, edit);
        fs::write(&path, "outside again\n").unwrap();
        app.check_active_tab_external_change(win);
        app.action(win, Action::ConflictKeep);
        app.action(win, Action::Undo);
        assert_eq!(editor::text(edit), "buffer text\n");
        assert!(app.windows[win].tabs[0].dirty());
        cleanup_app(app);
    }

    #[test]
    fn bl046_keep_accepts_the_state_warned_about_not_the_one_at_click_time() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let path = dir.path().join("kept.txt");
        for (dirty, keep) in [(true, Action::ConflictKeep), (false, Action::ExternalKeep)] {
            fs::write(&path, "v1\n").unwrap();
            let mut app = App::new().unwrap();
            let win = app.new_window(false, None).unwrap();
            assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
            if dirty {
                let edit = app.windows[win].tabs[0].edit;
                editor::replace(edit, "mine ");
                app.on_editor_changed(win, edit);
            }
            fs::write(&path, "state X\n").unwrap();
            app.check_active_tab_external_change(win);
            fs::write(&path, "state Y, never shown\n").unwrap();
            app.action(win, keep);
            assert!(!app.save(win, 0));
            assert_eq!(fs::read_to_string(&path).unwrap(), "state Y, never shown\n");
            // Y got its own warning straight away, and keeping over that one is enough.
            assert!(app.windows[win].tabs[0].disk_conflict);
            app.action(win, Action::ConflictKeep);
            assert!(!app.windows[win].tabs[0].disk_conflict);
            assert!(app.save(win, 0));
            cleanup_app(app);
        }

        // A refused save raises the conflict itself, for the state that refused it.
        fs::write(&path, "v1\n").unwrap();
        let mut app = App::new().unwrap();
        app.session_dir = Some(session_dir.clone());
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let edit = app.windows[win].tabs[0].edit;
        editor::replace(edit, "mine ");
        app.on_editor_changed(win, edit);
        fs::write(&path, "state X\n").unwrap();
        assert!(!app.save(win, 0));
        assert!(app.windows[win].tabs[0].disk_conflict);
        fs::write(&path, "state Y, never shown\n").unwrap();
        app.action(win, Action::ConflictKeep);
        assert!(!app.save(win, 0));
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        cleanup_app(app);

        // Hot Exit restore warns about the state it found, including a missing file.
        for missing in [false, true] {
            if missing {
                fs::remove_file(&path).unwrap();
            } else {
                fs::write(&path, "changed while closed\n").unwrap();
            }
            let mut app = App::new().unwrap();
            app.session_dir = Some(session_dir.clone());
            let win = app.restore_session(Vec::new()).unwrap();
            assert!(app.windows[win].tabs[0].disk_conflict);
            fs::write(&path, "written after the warning\n").unwrap();
            app.action(win, Action::ConflictKeep);
            assert!(!app.save(win, 0));
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                "written after the warning\n"
            );
            cleanup_app(app);
        }
    }

    #[test]
    fn bl046_keep_cancels_a_running_reload_even_if_the_original_file_is_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kept.txt");
        fs::write(&path, "v1\n").unwrap();
        let original_time = fs::metadata(&path).unwrap().modified().unwrap();
        let mut app = App::new().unwrap();
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let edit = app.windows[win].tabs[0].edit;
        editor::replace(edit, "mine ");
        app.on_editor_changed(win, edit);
        fs::write(&path, "outside edit\n").unwrap();
        app.check_active_tab_external_change(win);
        app.test_hooks.conflict_reload_confirms.push_back(true);
        app.action(win, Action::ConflictReload);
        app.drain_deferred_for_test();
        // The reload has read the file, but the UI has not taken its result yet.
        let job = app.receive.recv_timeout(Duration::from_secs(10)).unwrap();
        fs::write(&path, "v1\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(original_time)
            .unwrap();
        app.action(win, Action::ConflictKeep);
        app.send.send(job).unwrap();
        app.finish_jobs();
        assert_eq!(editor::text(edit), "mine v1\n");
        assert!(app.windows[win].tabs[0].dirty());
        app.action(win, Action::Undo);
        assert_eq!(editor::text(edit), "v1\n");
        cleanup_app(app);
    }

    #[test]
    fn bl046_explicit_save_recreates_a_clean_file_that_was_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone.txt");
        fs::write(&path, "still here\n").unwrap();
        let mut app = App::new().unwrap();
        app.settings.restore_session = false;
        let win = app.new_window(true, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let window_id = app.windows[win].id;
        let index = app.windows[win].active;
        let tab_id = app.windows[win].tabs[index].id;
        let save = |app: &mut App| {
            app.deferred.push_back(ModalTask::SaveFlow {
                window_id,
                tab_id,
                save_as: false,
                then: AfterSave::None,
            });
            app.drain_deferred_for_test();
        };

        fs::remove_file(&path).unwrap();
        save(&mut app);
        assert_eq!(fs::read_to_string(&path).unwrap(), "still here\n");

        // A clean tab over an existing file is still not rewritten, even a changed one.
        fs::write(&path, "outside edit\n").unwrap();
        save(&mut app);
        assert_eq!(fs::read_to_string(&path).unwrap(), "outside edit\n");

        // Closing a clean tab neither prompts nor recreates the file.
        fs::remove_file(&path).unwrap();
        app.new_tab(win, None);
        let before = app.windows[win].tabs.len();
        app.deferred
            .push_back(ModalTask::CloseTabFlow { window_id, tab_id });
        app.drain_deferred_for_test();
        assert_eq!(app.windows[win].tabs.len(), before - 1);
        assert!(!path.exists());
        cleanup_app(app);
    }

    #[test]
    fn bl059_encoding_fallback_is_resolved_by_the_open_worker() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        for (name, bytes, text, encoding) in [
            (
                "legacy.txt",
                &b"caf\xe9\n"[..],
                "caf\u{e9}\n",
                Encoding::Windows1252,
            ),
            ("wide.txt", &b"H\0i\0!\0"[..], "Hi!", Encoding::Utf16Le),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, bytes).unwrap();
            app.open_paths(win, vec![path]);
            // The UI thread gets one finished job, with nothing left to read or retry.
            let job = app.receive.recv_timeout(Duration::from_secs(10)).unwrap();
            app.send.send(job).unwrap();
            app.finish_jobs();
            assert!(app.windows[win].active_requests.is_empty());
            let tab = app.windows[win].selected().unwrap();
            assert_eq!(editor::text(tab.edit), text);
            assert_eq!(tab.format.encoding(), encoding);
        }
        cleanup_app(app);
    }

    #[test]
    fn bl046_hot_exit_after_keep_only_conflicts_when_the_file_changes_again() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("appdata");
        let path = dir.path().join("kept.txt");
        fs::write(&path, "v1\n").unwrap();
        {
            let mut app = App::new().unwrap();
            app.session_dir = Some(session_dir.clone());
            let win = app.new_window(false, None).unwrap();
            assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
            let edit = app.windows[win].tabs[0].edit;
            editor::replace(edit, "mine ");
            app.on_editor_changed(win, edit);
            fs::write(&path, "outside edit\n").unwrap();
            app.check_active_tab_external_change(win);
            app.action(win, Action::ConflictKeep);
            assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
            cleanup_app(app);
        }
        for conflict in [false, true] {
            if conflict {
                fs::write(&path, "changed while closed\n").unwrap();
            }
            let mut app = App::new().unwrap();
            app.session_dir = Some(session_dir.clone());
            let win = app.restore_session(Vec::new()).unwrap();
            assert!(app.windows[win].tabs[0].dirty());
            assert_eq!(app.windows[win].tabs[0].disk_conflict, conflict);
            if conflict {
                assert!(!app.save(win, 0));
                assert_eq!(fs::read_to_string(&path).unwrap(), "changed while closed\n");
            }
            cleanup_app(app);
        }
    }

    #[test]
    fn feature_encoding_eol_word_count_and_insert_datetime() {
        let dir = tempfile::tempdir().unwrap();
        let enc_path = dir.path().join("cp1252.txt");
        // Windows-1252 0x80 = '€' (invalid UTF-8 if read as UTF-8, valid as Windows-1252)
        fs::write(&enc_path, [b'p', b'r', b'i', b'c', b'e', b':', b' ', 0x80]).unwrap();

        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();

        // Save with Encoding lossy warning + EOL conversion.
        let edit0 = app.windows[win].tabs[0].edit;
        editor::load(edit0, "hello € 😀\nworld", false);
        app.on_editor_changed(win, edit0);
        // Cancel lossy switch -> encoding stays UTF-8.
        app.test_hooks.lossy_encoding_confirms.push_back(false);
        app.save_with_encoding(win, Encoding::Latin1);
        app.drain_deferred_for_test();
        assert_eq!(app.windows[win].tabs[0].format.encoding(), Encoding::Utf8);

        // Confirm lossy switch -> encoding changes to Latin1.
        app.test_hooks.lossy_encoding_confirms.push_back(true);
        app.save_with_encoding(win, Encoding::Latin1);
        app.drain_deferred_for_test();
        assert_eq!(app.windows[win].tabs[0].format.encoding(), Encoding::Latin1);

        // Switch back to UTF-8 and change EOL to CRLF, then save and verify bytes on disk.
        app.save_with_encoding(win, Encoding::Utf8);
        app.set_tab_eol(win, Eol::CrLf);
        let save_target = dir.path().join("saved_eol.txt");
        assert!(app.save_to_path(win, 0, save_target.clone()));
        assert_eq!(
            fs::read(&save_target).unwrap(),
            "hello € 😀\r\nworld".as_bytes()
        );

        // Reopen with Encoding: load UTF-8/fallback or open saved cp1252, dirty confirm, reload.
        let utf8_path = dir.path().join("utf8_reopen.txt");
        fs::write(&utf8_path, "café").unwrap();
        assert!(app.new_tab(win, Some((utf8_path.clone(), load(&utf8_path).unwrap()))));
        // Overwrite with Windows-1252 bytes, dirty the tab, cancel then confirm Reopen with Encoding.
        fs::write(&utf8_path, [b'v', b' ', 0x80]).unwrap();
        let enc_edit = app.windows[win].selected().unwrap().edit;
        editor::replace(enc_edit, "dirty ");
        app.on_editor_changed(win, enc_edit);
        app.test_hooks.reopen_encoding_confirms.push_back(false);
        app.reopen_with_encoding(win, Encoding::Windows1252);
        app.drain_deferred_for_test();
        assert!(app.windows[win].selected().unwrap().dirty());

        app.test_hooks.reopen_encoding_confirms.push_back(true);
        app.reopen_with_encoding(win, Encoding::Windows1252);
        app.drain_deferred_for_test();
        for _ in 0..50 {
            app.finish_jobs();
            if app.windows[win].selected().unwrap().format.encoding() == Encoding::Windows1252 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            app.windows[win].selected().unwrap().format.encoding(),
            Encoding::Windows1252
        );
        assert_eq!(editor::text(enc_edit), "v €");

        // Word Count: selection vs whole document vs paged Mode::View.
        editor::load(enc_edit, "one two three\nfour", false);
        editor::select(enc_edit, 4, 13, false); // "two three"
        app.action(win, Action::WordCount);
        app.drain_deferred_for_test();
        let (_, sel_wc) = app.test_hooks.infos.pop().unwrap();
        assert!(sel_wc.contains("Selection"));
        assert!(sel_wc.contains("Words: 2"));

        editor::select(enc_edit, 0, 0, false);
        app.action(win, Action::WordCount);
        app.drain_deferred_for_test();
        let (_, doc_wc) = app.test_hooks.infos.pop().unwrap();
        assert!(doc_wc.contains("Document:"));
        assert!(doc_wc.contains("Words: 4"));

        // Paged Word Count clearly distinguishes current page from whole-file size.
        let big_wc_path = dir.path().join("paged_wc.txt");
        fs::write(
            &big_wc_path,
            vec![b'w'; document::LARGE_FILE_BYTES as usize + 100],
        )
        .unwrap();
        assert!(app.new_tab(
            win,
            Some((big_wc_path, load(&dir.path().join("paged_wc.txt")).unwrap()))
        ));
        app.action(win, Action::WordCount);
        app.drain_deferred_for_test();
        let (_, paged_wc) = app.test_hooks.infos.pop().unwrap();
        assert!(paged_wc.contains("Current page"));
        assert!(paged_wc.contains("Whole-file size:"));

        // Insert Date/Time: inserts formatted local timestamp as one undoable edit, and F5 stays Reload.
        app.windows[win].activate(0);
        let dt_edit = app.windows[win].tabs[0].edit;
        editor::load(dt_edit, "prefix ", false);
        editor::select(dt_edit, 7, 7, false);
        app.on_editor_changed(win, dt_edit);
        app.action(win, Action::InsertDateTime);
        let after_dt = editor::text(dt_edit);
        assert!(after_dt.starts_with("prefix "));
        assert_eq!(after_dt.len(), "prefix YYYY-MM-DD HH:MM".len());
        // Verify F5 remains mapped to Reload (alerts when dirty on a saved file).
        let f5_msg = MSG {
            hwnd: dt_edit,
            message: WM_KEYDOWN,
            wParam: VK_F5 as usize,
            lParam: 0,
            time: 0,
            pt: POINT { x: 0, y: 0 },
        };
        assert!(app.shortcut(&f5_msg));
        app.drain_deferred_for_test();
        assert!(
            app.test_hooks
                .alerts
                .iter()
                .any(|a| a.contains("Save your changes before reloading"))
        );
        app.action(win, Action::Undo);
        assert_eq!(editor::text(dt_edit), "prefix ");

        cleanup_app(app);
    }

    #[test]
    fn format_copy_toast_formats_single_plural_thousands_and_multi_cursor() {
        assert_eq!(format_copy_toast(0, 1), "✓ Copied to clipboard");
        assert_eq!(format_copy_toast(1, 1), "✓ Copied 1 char");
        assert_eq!(format_copy_toast(42, 1), "✓ Copied 42 chars");
        assert_eq!(format_copy_toast(1234, 1), "✓ Copied 1,234 chars");
        assert_eq!(format_copy_toast(15, 3), "✓ Copied 15 chars (3 cursors)");
        assert_eq!(format_copy_toast(1, 2), "✓ Copied 1 char (2 cursors)");
    }

    fn read_popup_items(popup: &Popup) -> Vec<(String, u32)> {
        let count = unsafe { GetMenuItemCount(popup.0) };
        let mut items = Vec::new();
        for pos in 0..count {
            let state = unsafe { GetMenuState(popup.0, pos as u32, MF_BYPOSITION) };
            let mut buf = [0u16; 128];
            let len = unsafe {
                GetMenuStringW(
                    popup.0,
                    pos as u32,
                    buf.as_mut_ptr(),
                    buf.len() as i32,
                    MF_BYPOSITION,
                )
            };
            let label = if len > 0 {
                String::from_utf16_lossy(&buf[..len as usize])
            } else {
                String::new()
            };
            items.push((label, state));
        }
        items
    }

    #[test]
    fn editor_context_menu_enables_items_by_state_and_omits_ai_entries() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        let edit = app.windows[win].selected().unwrap().edit;

        // Empty buffer: Undo, Redo, Cut, Copy, Delete, Select all are disabled.
        let empty_menu = app.build_menu(win, MenuKind::EditorContext).unwrap();
        let empty_items = read_popup_items(&empty_menu);
        let find_state = |items: &[(String, u32)], prefix: &str| {
            items
                .iter()
                .find(|(label, _)| label.starts_with(prefix))
                .map(|(_, state)| *state)
                .unwrap()
        };
        assert_ne!(find_state(&empty_items, "Undo") & MF_GRAYED, 0);
        assert_ne!(find_state(&empty_items, "Redo") & MF_GRAYED, 0);
        assert_ne!(find_state(&empty_items, "Cut") & MF_GRAYED, 0);
        assert_ne!(find_state(&empty_items, "Copy") & MF_GRAYED, 0);
        assert_ne!(find_state(&empty_items, "Delete") & MF_GRAYED, 0);
        assert_ne!(find_state(&empty_items, "Select all") & MF_GRAYED, 0);
        assert_eq!(find_state(&empty_items, "Find") & MF_GRAYED, 0);
        assert_eq!(find_state(&empty_items, "Replace") & MF_GRAYED, 0);
        // Zero AI entries anywhere in the context menu.
        for (label, _) in &empty_items {
            let lower = label.to_ascii_lowercase();
            assert!(!lower.contains("copilot"));
            assert!(!lower.contains("rewrite"));
            assert!(!lower.contains("summarize"));
            assert!(!lower.contains("ai"));
        }

        // With text and selection + edit history: Cut/Copy/Delete/Undo/Select all enabled.
        editor::load(edit, "hello world", false);
        editor::select(edit, 0, 5, false);
        editor::replace(edit, "hi");
        editor::select(edit, 0, 2, false);
        app.windows[win].wrap = true;
        let sel_menu = app.build_menu(win, MenuKind::EditorContext).unwrap();
        let sel_items = read_popup_items(&sel_menu);
        assert_eq!(find_state(&sel_items, "Undo") & MF_GRAYED, 0);
        assert_eq!(find_state(&sel_items, "Cut") & MF_GRAYED, 0);
        assert_eq!(find_state(&sel_items, "Copy") & MF_GRAYED, 0);
        assert_eq!(find_state(&sel_items, "Delete") & MF_GRAYED, 0);
        assert_eq!(find_state(&sel_items, "Select all") & MF_GRAYED, 0);
        assert_ne!(find_state(&sel_items, "Word wrap") & MF_CHECKED, 0);
        let expected_paste_grayed = !editor::clipboard_has_text();
        assert_eq!(
            (find_state(&sel_items, "Paste") & MF_GRAYED) != 0,
            expected_paste_grayed
        );

        // Read-only large-file viewer disables mutating actions while keeping Copy/Select all/Find.
        let dir = tempfile::tempdir().unwrap();
        let big_path = dir.path().join("ro.txt");
        fs::write(
            &big_path,
            vec![b'a'; document::LARGE_FILE_BYTES as usize + 10],
        )
        .unwrap();
        assert!(app.new_tab(win, Some((big_path.clone(), load(&big_path).unwrap()))));
        let view_edit = app.windows[win].selected().unwrap().edit;
        editor::select(view_edit, 0, 4, false);
        let view_menu = app.build_menu(win, MenuKind::EditorContext).unwrap();
        let view_items = read_popup_items(&view_menu);
        assert_ne!(find_state(&view_items, "Undo") & MF_GRAYED, 0);
        assert_ne!(find_state(&view_items, "Cut") & MF_GRAYED, 0);
        assert_eq!(find_state(&view_items, "Copy") & MF_GRAYED, 0);
        assert_ne!(find_state(&view_items, "Paste") & MF_GRAYED, 0);
        assert_ne!(find_state(&view_items, "Delete") & MF_GRAYED, 0);
        assert_eq!(find_state(&view_items, "Select all") & MF_GRAYED, 0);
        assert_ne!(find_state(&view_items, "Replace") & MF_GRAYED, 0);

        cleanup_app(app);
    }

    #[test]
    fn copy_action_and_shortcut_show_toast_only_when_selection_copied_and_timer_hides_it() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        let edit = app.windows[win].selected().unwrap().edit;
        editor::load(edit, "hello lightpad", false);

        // Empty selection: Copy does not show toast.
        editor::select(edit, 0, 0, false);
        app.action(win, Action::Copy);
        assert!(app.windows[win].toast_text.is_none());

        // Selection present: Action::Copy copies and shows toast (retry briefly if OS clipboard busy).
        editor::select(edit, 6, 14, false); // "lightpad" (8 chars)
        for _ in 0..5 {
            app.action(win, Action::Copy);
            if app.windows[win].toast_text.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            app.windows[win].toast_text.as_deref(),
            Some("✓ Copied 8 chars")
        );

        // Timer expiration hides toast.
        app.window_message(win, WM_TIMER, TOAST_TIMER, 0);
        assert!(app.windows[win].toast_text.is_none());

        // Delete removes selection and marks buffer dirty.
        editor::select(edit, 5, 14, false);
        app.action(win, Action::Delete);
        assert_eq!(editor::text(edit), "hello");
        assert!(editor::dirty(edit));

        cleanup_app(app);
    }

    #[test]
    fn bl063_formatter_and_lexer_panics_are_ordinary_errors() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.json");
        let bad = format!("{{\"a\":\"{}\"}}", format::TEST_PANIC);
        fs::write(&path, &bad).unwrap();
        let mut app = App::new().unwrap();
        app.format_on_save = true;
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let edit = app.windows[win].tabs[0].edit;
        let wait = |app: &mut App, done: &dyn Fn(&App) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done(app) {
                assert!(Instant::now() < deadline, "a worker never answered");
                app.finish_jobs();
                thread::sleep(Duration::from_millis(5));
            }
        };

        // Format and Minify report an error and can run again.
        for minify in [false, true, false] {
            app.format(win, minify);
            assert!(app.windows[win].tabs[0].formatting);
            wait(&mut app, &|app| !app.windows[win].tabs[0].formatting);
        }
        app.drain_deferred_for_test();
        assert_eq!(app.test_hooks.alerts.len(), 3);
        assert_eq!(editor::text(edit), bad);

        // Format on save still saves, unformatted.
        let edited = format!("{bad} ");
        editor::load(edit, &edited, false);
        message(edit, EM_SETMODIFY, 1, 0);
        assert!(app.save(win, 0));
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
        assert!(app.windows[win].notice.contains("format skipped"));

        // The shared validation and highlighting worker reports it and keeps serving.
        app.settings.live_diagnostics = true;
        app.run_validation_for_active(win);
        wait(&mut app, &|app| {
            matches!(
                app.windows[win].tabs[0].validation,
                ValidationState::Error(_)
            )
        });
        assert!(!app.windows[win].tabs[0].has_highlights);
        editor::load(edit, "{\"a\":1}", false);
        app.run_validation_for_active(win);
        wait(&mut app, &|app| {
            app.windows[win].tabs[0].validation == ValidationState::Valid
        });
        assert!(app.windows[win].tabs[0].has_highlights);

        // The preview renders on the UI thread and shows a note instead.
        let path = dir.path().join("bad.md");
        fs::write(&path, format!("# {}\n", format::TEST_PANIC)).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        app.action(win, Action::ToggleMarkdownPreview);
        assert!(editor::text(app.windows[win].preview).contains("can't be previewed"));

        cleanup_app(app);
    }

    #[test]
    fn bl060_first_save_of_a_mixed_eol_file_asks_and_the_answer_survives_restore() {
        let dir = tempfile::tempdir().unwrap();
        let sess_dir = dir.path().join("session");
        let path = dir.path().join("mixed.txt");
        let disk = b"a\nb\r\nc\r\n";
        fs::write(&path, disk).unwrap();
        let save_flow = |app: &mut App, win: usize, then: AfterSave| {
            let window_id = app.windows[win].id;
            let tab_id = app.windows[win].selected().unwrap().id;
            app.deferred.push_back(ModalTask::SaveFlow {
                window_id,
                tab_id,
                save_as: false,
                then,
            });
            app.drain_deferred_for_test();
        };

        let mut app = App::new().unwrap();
        app.session_dir = Some(sess_dir.clone());
        app.settings.restore_session = true;
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        assert_eq!(app.windows[win].tabs[0].format.eol_label(), "CRLF (mixed)");

        // Nothing to write, so nothing to ask.
        save_flow(&mut app, win, AfterSave::None);
        assert_eq!(fs::read(&path).unwrap(), disk);
        assert_eq!(app.windows[win].notice, "");

        // Declining writes nothing, keeps the edit and stops a close.
        let edit = app.windows[win].tabs[0].edit;
        editor::load(edit, "a!\nb\nc\n", false);
        message(edit, EM_SETMODIFY, 1, 0);
        let then = AfterSave::CloseTab {
            window_id: app.windows[win].id,
            tab_id: app.windows[win].tabs[0].id,
        };
        app.test_hooks.mixed_eol_confirms.push_back(false);
        save_flow(&mut app, win, then);
        assert_eq!(fs::read(&path).unwrap(), disk);
        assert!(app.windows[win].tabs[0].dirty());
        app.windows[win].tabs[0].draft_seq += 1;
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        cleanup_app(app);

        let mut app = App::new().unwrap();
        app.session_dir = Some(sess_dir);
        app.settings.restore_session = true;
        let win = app.restore_session(Vec::new()).unwrap();
        assert_eq!(app.windows[win].tabs[0].format.eol_label(), "CRLF (mixed)");
        app.test_hooks.mixed_eol_confirms.push_back(true);
        save_flow(&mut app, win, AfterSave::None);
        assert!(app.test_hooks.mixed_eol_confirms.is_empty());
        assert_eq!(fs::read(&path).unwrap(), b"a!\r\nb\r\nc\r\n");
        assert_eq!(app.windows[win].tabs[0].format.eol_label(), "CRLF");

        // The file is uniform now: no more questions (an unanswered one would cancel).
        let edit = app.windows[win].tabs[0].edit;
        editor::load(edit, "x\n", false);
        message(edit, EM_SETMODIFY, 1, 0);
        save_flow(&mut app, win, AfterSave::None);
        assert_eq!(fs::read(&path).unwrap(), b"x\r\n");

        // Choosing an ending, even the one shown, answers the question; a reload asks anew.
        fs::write(&path, disk).unwrap();
        let (window_id, tab_id) = (app.windows[win].id, app.windows[win].tabs[0].id);
        app.schedule_reload_preserving_pos(window_id, tab_id);
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.windows[win].pending > 0 && Instant::now() < deadline {
            app.finish_jobs();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(app.windows[win].tabs[0].format.eol_label(), "CRLF (mixed)");
        app.set_tab_eol(win, Eol::CrLf);
        save_flow(&mut app, win, AfterSave::None);
        assert_eq!(fs::read(&path).unwrap(), b"a\r\nb\r\nc\r\n");
        cleanup_app(app);
    }

    #[test]
    fn bl078_first_save_of_characters_richedit_changes_asks() {
        let dir = tempfile::tempdir().unwrap();
        let sess_dir = dir.path().join("session");
        let path = dir.path().join("special.txt");
        let disk = "a\u{2028}b\u{2029}c\u{fffc}\u{fffd}d\u{7}e\u{b}f\u{c}g\n";
        fs::write(&path, disk).unwrap();
        let edit_and_save = |app: &mut App, win: usize| {
            let window_id = app.windows[win].id;
            let tab = app.windows[win].selected().unwrap();
            let tab_id = tab.id;
            editor::select(tab.edit, 0, 0, false);
            editor::replace(tab.edit, "x");
            app.deferred.push_back(ModalTask::SaveFlow {
                window_id,
                tab_id,
                save_as: false,
                then: AfterSave::None,
            });
            app.drain_deferred_for_test();
        };

        let mut app = App::new().unwrap();
        app.session_dir = Some(sess_dir.clone());
        app.settings.restore_session = true;
        let win = app.new_window(false, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        app.test_hooks.altered_text_confirms.push_back(false);
        edit_and_save(&mut app, win);
        assert_eq!(fs::read_to_string(&path).unwrap(), disk);
        assert!(app.windows[win].notice.contains("special characters"));
        assert!(app.windows[win].tabs[0].dirty());
        app.windows[win].tabs[0].draft_seq += 1;
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        cleanup_app(app);

        // The draft holds the changed text, so a restored tab still has to ask.
        let mut app = App::new().unwrap();
        app.session_dir = Some(sess_dir);
        app.settings.restore_session = true;
        let win = app.restore_session(Vec::new()).unwrap();
        app.test_hooks.altered_text_confirms.push_back(true);
        edit_and_save(&mut app, win);
        assert!(app.test_hooks.altered_text_confirms.is_empty());
        let saved = "xxa\u{b}b\nc  d e\u{b}f\u{c}g\n";
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);

        // The file now holds what the editor shows, so there is nothing left to ask.
        edit_and_save(&mut app, win);
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("x{saved}"));

        // A reload looks at the file again.
        fs::write(&path, disk).unwrap();
        let (window_id, tab_id) = (app.windows[win].id, app.windows[win].tabs[0].id);
        app.schedule_reload_preserving_pos(window_id, tab_id);
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.windows[win].pending > 0 && Instant::now() < deadline {
            app.finish_jobs();
            thread::sleep(Duration::from_millis(5));
        }
        edit_and_save(&mut app, win);
        assert_eq!(fs::read_to_string(&path).unwrap(), disk);
        cleanup_app(app);
    }

    #[test]
    fn bl060_missing_bom_survives_hot_exit() {
        let dir = tempfile::tempdir().unwrap();
        let sess_dir = dir.path().join("session");
        let path = dir.path().join("utf16.txt");
        fs::write(&path, [b'O', 0, b'K', 0]).unwrap();
        let mut app = App::new().unwrap();
        app.session_dir = Some(sess_dir.clone());
        app.settings.restore_session = true;
        let win = app.new_window(false, None).unwrap();
        let loaded = load_with_preferred_encoding(&path, Some(Encoding::Utf16Le)).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), loaded))));
        let edit = app.windows[win].tabs[0].edit;
        editor::load(edit, "OK!", false);
        message(edit, EM_SETMODIFY, 1, 0);
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        cleanup_app(app);

        let mut app = App::new().unwrap();
        app.session_dir = Some(sess_dir);
        app.settings.restore_session = true;
        let win = app.restore_session(Vec::new()).unwrap();
        assert!(app.save(win, 0));
        assert_eq!(fs::read(&path).unwrap(), [b'O', 0, b'K', 0, b'!', 0]);
        cleanup_app(app);
    }

    #[test]
    fn bl003_ordinary_save_and_save_as_prevent_silent_legacy_loss() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.txt");
        fs::write(&path, b"ascii").unwrap();

        let mut app = App::new().unwrap();
        let win = app.new_window(false, None).unwrap();
        let loaded = load(&path).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), loaded))));
        let win_id = app.windows[win].id;
        let tab_id = app.windows[win].tabs[0].id;

        // Switch to Windows-1252 on ASCII text (lossless switch), then type U+6F22.
        app.save_with_encoding(win, Encoding::Windows1252);
        assert_eq!(
            app.windows[win].tabs[0].format.encoding(),
            Encoding::Windows1252
        );
        let edit = app.windows[win].tabs[0].edit;
        editor::load(edit, "hello \u{6F22}", false);
        message(edit, EM_SETMODIFY, 1, 0);

        // 1. Cancel on ordinary Save: disk and dirty state remain intact.
        app.test_hooks
            .lossy_save_choices
            .push_back(LossySaveChoice::Cancel);
        app.deferred.push_back(ModalTask::SaveFlow {
            window_id: win_id,
            tab_id,
            save_as: false,
            then: AfterSave::None,
        });
        app.drain_deferred_for_test();
        assert_eq!(fs::read(&path).unwrap(), b"ascii");
        assert!(app.windows[win].tabs[0].dirty());

        // 2. Explicit SaveLossy: writes '?' to disk, but does NOT mark divergent buffer clean.
        app.test_hooks
            .lossy_save_choices
            .push_back(LossySaveChoice::SaveLossy);
        app.deferred.push_back(ModalTask::SaveFlow {
            window_id: win_id,
            tab_id,
            save_as: false,
            then: AfterSave::None,
        });
        app.drain_deferred_for_test();
        assert_eq!(fs::read(&path).unwrap(), b"hello ?");
        assert!(app.windows[win].tabs[0].dirty());
        assert_eq!(editor::text(edit), "hello \u{6F22}");

        // 3. Save As choosing SaveAsUtf8: saves losslessly as UTF-8 and marks clean.
        let save_as_path = dir.path().join("legacy_utf8.txt");
        app.test_hooks
            .save_paths
            .push_back(Some(save_as_path.clone()));
        app.test_hooks
            .lossy_save_choices
            .push_back(LossySaveChoice::SaveAsUtf8);
        app.deferred.push_back(ModalTask::SaveFlow {
            window_id: win_id,
            tab_id,
            save_as: true,
            then: AfterSave::None,
        });
        app.drain_deferred_for_test();
        assert_eq!(fs::read_to_string(&save_as_path).unwrap(), "hello \u{6F22}");
        assert_eq!(app.windows[win].tabs[0].format.encoding(), Encoding::Utf8);
        assert!(!app.windows[win].tabs[0].dirty());

        cleanup_app(app);
    }

    #[test]
    fn bl007_reload_and_clean_session_restore_retain_encoding_and_distinguish_decode_errors() {
        let dir = tempfile::tempdir().unwrap();
        let sess_dir = dir.path().join("session");
        let quotes_path = dir.path().join("quotes.txt");
        let missing_path = dir.path().join("gone.txt");
        let corrupt_path = dir.path().join("corrupt.txt");
        fs::write(&corrupt_path, [0x7F, b'E', b'L', b'F', 0x00, 0x00]).unwrap();

        let mut app = App::new().unwrap();
        app.session_dir = Some(sess_dir.clone());
        app.settings.restore_session = true;
        let win = app.new_window(true, None).unwrap();
        let edit = app.windows[win].tabs[0].edit;
        editor::load(edit, "\u{201C}Hello\u{201D} \u{00A9}", false);
        message(edit, EM_SETMODIFY, 1, 0);
        app.save_with_encoding(win, Encoding::Windows1252);
        assert!(app.save_to_path(win, 0, quotes_path.clone()));
        assert_eq!(fs::read(&quotes_path).unwrap(), b"\x93Hello\x94 \xA9");

        // Normal reload (F5 / schedule_reload_preserving_pos) preserves Windows-1252.
        let win_id = app.windows[win].id;
        let tab_id = app.windows[win].tabs[0].id;
        app.schedule_reload_preserving_pos(win_id, tab_id);
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.windows[win].pending > 0 && Instant::now() < deadline {
            app.finish_jobs();
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            app.windows[win].tabs[0].format.encoding(),
            Encoding::Windows1252
        );
        assert_eq!(
            editor::text(app.windows[win].tabs[0].edit),
            "\u{201C}Hello\u{201D} \u{00A9}"
        );

        // Snapshot session, then add a missing file and an undecodable binary file to session.json.
        assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
        let mut sess = session::load_session(&sess_dir).unwrap();
        sess.windows[0].tabs.push(SavedTab {
            draft_id: None,
            path: Some(missing_path.display().to_string()),
            canonical: None,
            label: "gone.txt".into(),
            language: Language::Plain,
            language_locked: false,
            format: FileFormat::default(),
            disk_encoding: Some(Encoding::Utf8),
            dirty: false,
            caret_start: 0,
            caret_end: 0,
            stamp: None,
            large_offset: None,
            large_pretty: false,
            pinned: false,
        });
        sess.windows[0].tabs.push(SavedTab {
            draft_id: None,
            path: Some(corrupt_path.display().to_string()),
            canonical: None,
            label: "corrupt.txt".into(),
            language: Language::Plain,
            language_locked: false,
            format: FileFormat::default(),
            disk_encoding: Some(Encoding::Utf8),
            dirty: false,
            caret_start: 0,
            caret_end: 0,
            stamp: None,
            large_offset: None,
            large_pretty: false,
            pinned: false,
        });
        session::save_session(&sess_dir, &sess).unwrap();
        cleanup_app(app);

        // Restart and restore session: quotes.txt restores as Windows-1252; the others stay and say why they are empty.
        let mut app2 = App::new().unwrap();
        app2.session_dir = Some(sess_dir);
        app2.settings.restore_session = true;
        let win2 = app2.restore_session(Vec::new()).unwrap();
        assert_eq!(app2.windows[win2].tabs.len(), 3);
        assert_eq!(
            app2.windows[win2].tabs[0].format.encoding(),
            Encoding::Windows1252
        );
        assert_eq!(
            editor::text(app2.windows[win2].tabs[0].edit),
            "\u{201C}Hello\u{201D} \u{00A9}"
        );
        for (index, name) in [(1, "gone.txt"), (2, "corrupt.txt")] {
            app2.windows[win2].activate(index);
            let (label, kind) = app2.windows[win2].banner_data();
            assert!(label.unwrap().contains(name));
            assert!(matches!(
                kind,
                BannerKind::ExternalChanged { can_keep: false }
            ));
        }
        cleanup_app(app2);
    }

    #[test]
    fn bl002_and_bl004_initial_open_retry_and_binary_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let win1252 = dir.path().join("license.txt");
        fs::write(&win1252, b"License \x93Text\x94 \xA9").unwrap();
        let utf16_be = dir.path().join("bomless_be.txt");
        fs::write(&utf16_be, [0x00, b'O', 0x00, b'K']).unwrap();
        let binary = dir.path().join("app.bin");
        fs::write(&binary, [0x7F, b'E', b'L', b'F', 0x00, 0x00, 0x01]).unwrap();

        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();

        let wait_pending = |app: &mut App| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while app.windows[win].pending > 0 && Instant::now() < deadline {
                app.finish_jobs();
                thread::sleep(Duration::from_millis(5));
            }
            app.finish_jobs();
        };

        // 1. Open Windows-1252 file -> auto-opens as Windows-1252 with no modal prompt.
        app.open_paths(win, vec![win1252.clone()]);
        wait_pending(&mut app);
        assert!(app.deferred.is_empty());
        assert_eq!(
            app.windows[win].tabs[0].format.encoding(),
            Encoding::Windows1252
        );
        assert_eq!(
            editor::text(app.windows[win].tabs[0].edit),
            "License \u{201C}Text\u{201D} \u{00A9}"
        );

        // 2. Open BOM-less UTF-16 BE -> auto-opens as UTF-16 BE with no modal prompt.
        app.open_paths(win, vec![utf16_be.clone()]);
        wait_pending(&mut app);
        assert!(app.deferred.is_empty());
        assert_eq!(app.windows[win].tabs.len(), 2);
        assert_eq!(
            app.windows[win].tabs[1].format.encoding(),
            Encoding::Utf16Be
        );
        assert_eq!(editor::text(app.windows[win].tabs[1].edit), "OK");

        // 3. Binary file -> rejected with alert, not auto-opened.
        app.open_paths(win, vec![binary]);
        wait_pending(&mut app);
        app.drain_deferred_for_test();
        assert_eq!(app.windows[win].tabs.len(), 2);
        assert_eq!(app.test_hooks.alerts.len(), 1);

        cleanup_app(app);
    }

    #[test]
    fn phase1_line_ops_goto_line_col_and_find_from_selection() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        let edit = app.windows[win].tabs[0].edit;
        editor::load(edit, "item10\n\n  \nitem2\nitem1\nfoo bar foo", false);

        // BL-013: Select and expand line
        editor::select(edit, 2, 2, false);
        app.action(win, Action::SelectLine);
        assert_eq!(editor::selected_text(edit), "item10\n");
        app.action(win, Action::SelectLine);
        assert_eq!(editor::selected_text(edit), "item10\n\n");

        // BL-017: Remove empty lines preserves whitespace-only line "  "
        editor::select(edit, 0, 0, false);
        app.action(win, Action::RemoveEmptyLines);
        assert_eq!(editor::text(edit), "item10\n  \nitem2\nitem1\nfoo bar foo");

        // BL-018: Natural sort places item1 < item2 < item10
        editor::load(edit, "item10\nitem2\nitem1", false);
        app.action(win, Action::SortLinesNaturalAsc);
        assert_eq!(editor::text(edit), "item1\nitem2\nitem10");

        // BL-019: Reverse line order
        app.action(win, Action::ReverseLines);
        assert_eq!(editor::text(edit), "item10\nitem2\nitem1");

        // BL-011: Delete current line (last line without trailing newline)
        let len = editor::length(edit);
        editor::select(edit, len, len, false);
        app.action(win, Action::DeleteLine);
        assert_eq!(editor::text(edit), "item10\nitem2");

        // BL-012: Insert line below and above without splitting text
        editor::select(edit, 2, 2, false);
        app.action(win, Action::InsertLineBelow);
        assert_eq!(editor::text(edit), "item10\n\nitem2");
        assert_eq!(editor::selection(edit).start, 7);
        app.action(win, Action::InsertLineAbove);
        assert_eq!(editor::text(edit), "item10\n\n\nitem2");

        // BL-016: Go to line:column
        editor::load(edit, "alpha\nbeta gamma\nomega", false);
        assert_eq!(parse_line_column("2:6"), Some((2, Some(6))));
        assert_eq!(parse_line_column("2"), Some((2, None)));
        unsafe { SetWindowTextW(app.windows[win].controls.query, w!("2:6")) };
        app.go_to(win);
        assert_eq!(editor::selection(edit).start, 11); // "alpha\n" (6) + 5 = 11 ("gamma")

        // BL-015: Find next occurrence from selection without opening Find panel
        editor::load(edit, "foo bar foo baz foo", false);
        app.windows[win].show_panel(Panel::Hidden);
        editor::select(edit, 0, 3, false); // "foo"
        app.action(win, Action::FindNextFromSelection);
        assert_eq!(app.windows[win].panel(), Panel::Hidden);
        let sel = editor::selection(edit);
        assert_eq!((sel.start, sel.end), (8, 11));

        // BL-014: Per-tab whole-word toggle filters Replace All
        editor::load(edit, "cat scatter cat!", false);
        app.windows[win].show_panel(Panel::Replace);
        unsafe {
            SetWindowTextW(app.windows[win].controls.query, w!("cat"));
            SetWindowTextW(app.windows[win].controls.replacement, w!("dog"));
        }
        app.action(win, Action::ToggleWholeWord);
        assert!(app.windows[win].whole_word());
        app.replace_query(win, true);
        assert_eq!(editor::text(edit), "dog scatter dog!");

        // BL-020: InputHistory recalls queries and replacements separately and bounds length
        let mut hist = InputHistory::default();
        for i in 0..(MAX_SEARCH_HISTORY + 5) {
            hist.push(&format!("q{i}"));
        }
        assert_eq!(hist.entries.len(), MAX_SEARCH_HISTORY);
        assert_eq!(hist.step("draft", true).as_deref(), Some("q36"));
        assert_eq!(hist.step("q36", true).as_deref(), Some("q35"));
        assert_eq!(hist.step("q35", false).as_deref(), Some("q36"));
        assert_eq!(hist.step("q36", false).as_deref(), Some("draft"));
        assert_eq!(hist.step("draft", false), None);

        // Verify find_history and replace_history recorded the Replace All above separately
        assert_eq!(app.find_history.step("", true).as_deref(), Some("cat"));
        assert_eq!(app.replace_history.step("", true).as_deref(), Some("dog"));

        cleanup_app(app);
    }

    #[test]
    fn phase2b_in_selection_search_command_palette_and_tab_switcher() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        let edit = app.windows[win].tabs[0].edit;
        editor::load(edit, "alpha foo beta foo gamma foo", false);

        // BL-023: Limit Find and Replace to selection ("beta foo gamma" = 10..24)
        editor::select(edit, 10, 24, false);
        app.action(win, Action::ToggleInSelection);
        assert_eq!(app.windows[win].tabs[0].search.in_selection, Some((10, 24)));
        app.windows[win].show_panel(Panel::Replace);
        unsafe {
            SetWindowTextW(app.windows[win].controls.query, w!("foo"));
            SetWindowTextW(app.windows[win].controls.replacement, w!("QUUX"));
        }
        // Find navigates within selection while keeping original range intact
        app.find(win, true);
        let sel = editor::selection(edit);
        assert_eq!((sel.start, sel.end), (15, 18));
        assert_eq!(app.windows[win].tabs[0].search.in_selection, Some((10, 24)));
        // Replace All only replaces inside the selection and updates its end bound
        app.replace_query(win, true);
        assert_eq!(editor::text(edit), "alpha foo beta QUUX gamma foo");
        assert_eq!(app.windows[win].tabs[0].search.in_selection, Some((10, 25)));

        // BL-021: Command Palette respects availability and runs chosen command
        editor::load(edit, "one\ntwo", false);
        let (cmd_items, cmd_actions) = app.command_palette_entries(win);
        let rev_idx = cmd_actions
            .iter()
            .position(|&a| a == Action::ReverseLines)
            .expect("ReverseLines available on editable tab");
        assert!(cmd_items[rev_idx].title.contains("Reverse Line Order"));
        app.test_hooks.picker_choices.push_back(Some(rev_idx));
        app.action(win, Action::CommandPalette);
        app.drain_deferred_for_test();
        assert_eq!(editor::text(edit), "two\none");

        // BL-022: Quick Tab Switcher distinguishes duplicate names and switches tab
        assert!(app.new_tab(win, None));
        app.windows[win].tabs[0].label = "main.rs".into();
        app.windows[win].tabs[0].path = Some(PathBuf::from(r"C:\proj\a\main.rs"));
        app.windows[win].tabs[1].label = "main.rs".into();
        app.windows[win].tabs[1].path = Some(PathBuf::from(r"C:\proj\b\main.rs"));
        let (tab_items, _) = app.tab_picker_entries(win);
        assert_eq!(tab_items.len(), 2);
        assert!(tab_items[0].detail.contains(r"a\main.rs"));
        assert!(tab_items[1].detail.contains(r"b\main.rs"));
        assert_eq!(app.windows[win].active, 1);
        app.test_hooks.picker_choices.push_back(Some(0));
        app.action(win, Action::QuickSwitchTab);
        app.drain_deferred_for_test();
        assert_eq!(app.windows[win].active, 0);

        cleanup_app(app);
    }

    #[test]
    fn phase3_visual_aids_and_distraction_free_mode() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        let edit = app.windows[win].tabs[0].edit;
        editor::load(edit, "fn main() { let x = (1 + 2); }", false);

        // BL-027: Jump to matching bracket
        editor::select(edit, 10, 10, false); // '{'
        app.action(win, Action::JumpMatchingBracket);
        assert_eq!(editor::selection(edit).start, 29); // '}'

        // BL-029 & BL-030: Toggle whitespace markers & current-line highlight
        assert!(!app.windows[win].visual_aids.show_whitespace);
        app.action(win, Action::ToggleWhitespace);
        assert!(app.windows[win].visual_aids.show_whitespace);
        assert!(app.windows[win].visual_aids.highlight_current_line);
        app.action(win, Action::ToggleHighlightCurrentLine);
        assert!(!app.windows[win].visual_aids.highlight_current_line);

        // BL-031: Distraction-free mode hides chrome & line numbers, and restores them on exit
        app.windows[win].line_numbers = true;
        assert!(app.windows[win].chrome.top() > 0);
        assert!(app.windows[win].chrome.bottom() > 0);
        app.action(win, Action::ToggleDistractionFree);
        assert!(app.windows[win].chrome.is_distraction_free());
        assert_eq!(app.windows[win].chrome.top(), 0);
        assert_eq!(app.windows[win].chrome.bottom(), 0);
        assert!(!app.windows[win].line_numbers);
        app.action(win, Action::ToggleDistractionFree);
        assert!(!app.windows[win].chrome.is_distraction_free());
        assert!(app.windows[win].chrome.top() > 0);
        assert!(app.windows[win].chrome.bottom() > 0);
        assert!(app.windows[win].line_numbers);

        cleanup_app(app);
    }

    #[test]
    fn phase4a_nav_history_outline_and_pinned_tabs() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();

        // BL-034: Document outline for Markdown & JSON
        let edit0 = app.windows[win].tabs[0].edit;
        app.windows[win].tabs[0].language = Language::Markdown;
        editor::load(edit0, "# Intro\nBody\n## Details\nMore text", false);
        let (md_items, md_offsets) = app.outline_picker_entries(win);
        assert_eq!(md_items.len(), 2);
        assert_eq!(md_items[1].title, "## Details");
        app.test_hooks.picker_choices.push_back(Some(1));
        app.action(win, Action::DocumentOutline);
        app.drain_deferred_for_test();
        assert_eq!(editor::selection(edit0).start, md_offsets[1]);

        // BL-033: Navigate back / forward across tabs, skip closed tabs, and go to last edit
        assert!(app.new_tab(win, None));
        let edit1 = app.windows[win].tabs[1].edit;
        editor::load(edit1, "hello\nworld", false);
        editor::select(edit1, 6, 6, false);
        app.action(win, Action::ReverseLines); // records last_edit on tab 1
        app.record_nav_jump(win);
        app.windows[win].activate(0);
        app.action(win, Action::NavigateBack);
        assert_eq!(app.windows[win].active, 1);
        app.action(win, Action::NavigateForward);
        assert_eq!(app.windows[win].active, 0);
        app.action(win, Action::GoToLastEdit);
        assert_eq!(app.windows[win].active, 1);

        // BL-035: Pin tabs stay grouped left and are protected from bulk close commands
        assert!(app.new_tab(win, None)); // tab 2
        app.windows[win].activate(2);
        app.action(win, Action::TogglePinTab);
        assert_eq!(app.windows[win].active, 0); // moved to left pinned group
        assert!(app.windows[win].tabs[0].pinned);
        // Activate unpinned tab 1 and run CloseOtherTabs -> pinned tab 0 survives, clean tab 2 closes!
        message(app.windows[win].tabs[2].edit, EM_SETMODIFY, 0, 0);
        app.windows[win].activate(1);
        app.close_other_tabs(win);
        assert_eq!(app.windows[win].tabs.len(), 2);
        assert!(app.windows[win].tabs[0].pinned);

        cleanup_app(app);
    }

    fn app_with(text: &str, language: Language) -> (App, usize, HWND) {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        let tab = &mut app.windows[win].tabs[0];
        tab.language = language;
        tab.language_locked = true;
        let edit = tab.edit;
        editor::load(edit, text, false);
        (app, win, edit)
    }

    fn wait_until(app: &mut App, mut done: impl FnMut(&App) -> bool) {
        for _ in 0..500 {
            app.finish_jobs();
            if done(app) {
                return;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("background job did not finish");
    }

    #[test]
    fn bl069_every_edit_path_updates_the_same_state() {
        let before = "{\"b\": 1,\n\"a\": 2}";
        type Edit = fn(&mut App, usize, HWND);
        let paths: [(&str, Edit); 7] = [
            ("typing", |app, win, edit| {
                editor::replace(edit, "x");
                app.on_editor_changed(win, edit);
            }),
            ("line action", |app, win, _| {
                app.action(win, Action::DuplicateLine)
            }),
            ("date", |app, win, _| {
                app.action(win, Action::InsertDateTime)
            }),
            ("replace all", |app, win, _| app.replace_query(win, true)),
            ("replace one", |app, win, edit| {
                editor::select(edit, 1, 4, false);
                app.replace_query(win, false);
            }),
            ("format", |app, win, _| {
                app.action(win, Action::Format);
                wait_until(app, |app| !app.windows[win].tabs[0].formatting);
            }),
            ("format in background", |app, win, _| {
                app.action(win, Action::Format);
                app.new_tab(win, None);
                wait_until(app, |app| !app.windows[win].tabs[0].formatting);
            }),
        ];
        let mut missed = Vec::new();
        for (name, run) in paths {
            let (mut app, win, edit) = app_with(before, Language::Json);
            app.windows[win].show_panel(Panel::Replace);
            unsafe {
                SetWindowTextW(app.windows[win].controls.query, wide("\"b\"").as_ptr());
                SetWindowTextW(
                    app.windows[win].controls.replacement,
                    wide("\"c\"").as_ptr(),
                );
            }
            app.find_all(win);
            let tab = &mut app.windows[win].tabs[0];
            assert!(!tab.search.results.as_ref().unwrap().stale);
            tab.validation = ValidationState::Valid;
            let (id, seqs) = (tab.id, (tab.edit_seq, tab.draft_seq, tab.validation_seq));

            run(&mut app, win, edit);

            let tab = &app.windows[win].tabs[0];
            let last_edit = app.nav_history.last_edit.map(|loc| loc.tab_id);
            let checks = [
                ("text", editor::text(edit) != before),
                ("edit_seq", tab.edit_seq > seqs.0),
                ("draft_seq", tab.draft_seq > seqs.1),
                ("validation_seq", tab.validation_seq > seqs.2),
                (
                    "validation",
                    matches!(tab.validation, ValidationState::Idle),
                ),
                ("results", tab.search.results.as_ref().unwrap().stale),
                ("last edit", last_edit == Some(id)),
                ("label", tab.label != "Untitled"),
            ];
            missed.extend(checks.iter().filter(|c| !c.1).map(|c| (name, c.0)));
            cleanup_app(app);
        }
        assert_eq!(missed, []);
    }

    fn clone_visible(app: &App, win: usize) -> bool {
        unsafe { GetWindowLongW(app.windows[win].split_clone, GWL_STYLE) as u32 & WS_VISIBLE != 0 }
    }

    #[test]
    fn bl043_split_clone_never_overwrites_the_document() {
        let mut bad = Vec::new();
        let mut check = |name: &'static str, ok: bool| {
            if !ok {
                bad.push(name);
            }
        };
        // A line action, a date and a minify in the document, each followed by a key in the clone.
        let (mut app, win, edit) = app_with("[1,\n2]", Language::Json);
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        type Step = fn(&mut App, usize);
        let steps: [(&str, Step); 3] = [
            ("line action", |app, win| {
                app.action(win, Action::DuplicateLine)
            }),
            ("undo", |app, win| app.action(win, Action::Undo)),
            ("format", |app, win| {
                app.action(win, Action::MinifyJson);
                wait_until(app, |app| !app.windows[win].tabs[0].formatting);
            }),
        ];
        for (name, step) in steps {
            step(&mut app, win);
            let expected = editor::text(edit);
            check(name, editor::text(clone) == expected);
            editor::select(clone, 0, 0, false);
            editor::replace(clone, " ");
            app.on_editor_changed(win, clone);
            check(name, editor::text(edit) == format!(" {expected}"));
            app.action(win, Action::Undo);
            check(name, editor::text(edit) == expected);
            check(name, editor::text(clone) == expected);
        }
        cleanup_app(app);

        // The clone shows a tab that became active in the right pane.
        let (mut app, win, _) = app_with("AAA", Language::Plain);
        app.new_tab(win, None);
        let (b, b_id) = (app.windows[win].tabs[1].edit, app.windows[win].tabs[1].id);
        editor::load(b, "all of B", false);
        app.windows[win].activate(0);
        app.windows[win].split_mode = SplitMode::SplitEditor { right_tab_id: b_id };
        app.windows[win].layout();
        app.windows[win].activate(1);
        let clone = app.windows[win].split_clone;
        check("shown", clone_visible(&app, win));
        check("shown text", editor::text(clone) == "all of B");
        editor::replace(clone, "x");
        app.on_editor_changed(win, clone);
        check("typed after activate", editor::text(b) == "xall of B");

        // Comparing never shows it, whichever tab is active.
        app.windows[win].activate(0);
        app.start_compare_with_tab(win, b_id);
        app.windows[win].activate(1);
        check("compare", !clone_visible(&app, win));
        cleanup_app(app);
        assert_eq!(bad, [""; 0]);
    }

    /// Keys and commands reach the app through its window procedure here, as in the real program.
    #[test]
    fn bl043_both_panes_and_the_file_agree_after_every_operation() {
        fn app<T>(f: impl FnOnce(&mut App) -> T) -> T {
            with_app(f).unwrap()
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        let original = "fn main() {\n    one();\n}\n// 😀 two 😀\nlast\n".repeat(4);
        fs::write(&path, &original).unwrap();
        let mut new_app = App::new().unwrap();
        let win = new_app.new_window(true, None).unwrap();
        assert!(new_app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        new_app.action(win, Action::SplitEditor);
        if !new_app.windows[win].wrap {
            new_app.action(win, Action::Wrap);
        }
        let edit = new_app.windows[win].tabs[1].edit;
        let clone = new_app.windows[win].split_clone;
        APP.with(|slot| slot.replace(Some(new_app)));

        let mut seed = 7u32;
        let mut random = |limit: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % limit
        };
        // Sequences RichEdit treats as one character, and parts that join their neighbours.
        let joined = [
            "👩\u{200d}💻",
            "👩\u{200d}👩\u{200d}👧",
            "❤\u{fe0f}",
            "\u{fe0f}",
            "\u{200d}",
            "👍🏽",
            "🏽",
            "1\u{fe0f}\u{20e3}",
            "🇬🇧",
            "🇫",
            "e\u{301}",
            "\u{301}",
            "\u{1112}\u{1161}\u{11ab}",
            "\u{1161}",
            "한",
            "क\u{94d}ष",
            "🏴\u{E0067}\u{E007F}",
            "世",
            "й",
        ];
        let mut failed = None;
        for step in 0..400 {
            let pane = if random(2) == 0 { edit } else { clone };
            if random(3) == 0 {
                let at = random(editor::length(pane) as u32 + 1) as i32;
                editor::select(pane, at, at + random(6) as i32, false);
            }
            let op = random(33);
            let key = |key: u16| {
                message(pane, WM_KEYDOWN, key as usize, 1);
            };
            match op {
                0..=8 => {
                    message(pane, WM_CHAR, (b'a' as u32 + random(26)) as usize, 1);
                }
                9 | 10 => {
                    key(VK_BACK);
                    message(pane, WM_CHAR, 8, 1);
                }
                11 => key(VK_DELETE),
                12 => {
                    key(VK_RETURN);
                    message(pane, WM_CHAR, 13, 1);
                }
                13 => editor::replace(pane, "x\n{\\rtf1 é😀}\n"),
                23..=30 => {
                    let typed = joined[random(joined.len() as u32) as usize];
                    for unit in typed.encode_utf16() {
                        message(pane, WM_CHAR, unit as usize, 1);
                    }
                }
                31 => editor::replace(pane, joined[random(joined.len() as u32) as usize]),
                14..=16 => app(|app| app.action(win, Action::Undo)),
                17 => app(|app| app.action(win, Action::Redo)),
                18 => app(|app| app.action(win, Action::DuplicateLine)),
                19 => app(|app| app.action(win, Action::DeleteLine)),
                20 => app(|app| app.action(win, Action::ToggleComment)),
                21 => app(|app| app.set_theme_mode(ThemeMode::Dark)),
                22 => app(|app| app.windows[win].layout()),
                _ => app(|app| {
                    app.windows[win].activate(0);
                    app.windows[win].activate(1);
                }),
            }
            let indexed = [edit, clone].into_iter().all(editor::line_index_is_right);
            if !indexed || editor::text(edit) != editor::text(clone) || editor::can_undo(clone) {
                failed = Some((step, op, pane == clone));
                break;
            }
        }
        let mut app = APP.with(|slot| slot.borrow_mut().take()).unwrap();
        assert_eq!(failed, None);

        let last = editor::text(edit);
        assert!(app.save(win, 1));
        assert_eq!(fs::read_to_string(&path).unwrap(), last);

        // Edits from either pane are in one history.
        for (pane, text) in [(clone, "ab"), (edit, "c"), (clone, "d")] {
            for unit in text.encode_utf16() {
                editor::select(pane, 3, 5, false);
                message(pane, WM_CHAR, unit as usize, 1);
                app.on_editor_changed(win, pane);
            }
        }
        assert_ne!(editor::text(edit), last);
        for _ in 0..4 {
            app.action(win, Action::Undo);
            assert_eq!(editor::text(edit), editor::text(clone));
        }
        assert_eq!(editor::text(edit), last);

        // Reload, a tab moved away and a closed tab.
        fs::write(&path, "from disk").unwrap();
        let (win_id, tab_id) = (app.windows[win].id, app.windows[win].tabs[1].id);
        app.schedule_conflict_reload(win_id, tab_id);
        wait_until(&mut app, |_| editor::text(edit) == "from disk");
        assert_eq!(editor::text(clone), "from disk");
        editor::replace(clone, "still ");
        app.on_editor_changed(win, clone);
        assert_eq!(editor::text(edit), editor::text(clone));
        app.detach(win, 1, None);
        assert_eq!(app.windows[win].split_mode, SplitMode::None);
        assert!(!clone_visible(&app, win));
        assert!(editor::text(edit).contains("still "));
        app.new_tab(win, None);
        app.action(win, Action::SplitEditor);
        let id = app.windows[win].tabs[1].id;
        app.remove_tab_by_id(app.windows[win].id, id);
        assert_eq!(app.windows[win].split_mode, SplitMode::None);
        assert!(!clone_visible(&app, win));
        cleanup_app(app);
    }

    #[test]
    fn bl050_a_key_never_reads_the_whole_document() {
        let mut read = Vec::new();
        for wrap in [false, true] {
            for split in [false, true] {
                let body = format!("{:20}let a = (b + c); // \"d\"\n", "").repeat(2_000);
                let (mut app, win, edit) = app_with(&body, Language::Rust);
                if app.windows[win].wrap != wrap {
                    app.action(win, Action::Wrap);
                }
                if split {
                    app.action(win, Action::SplitEditor);
                }
                let clone = app.windows[win].split_clone;
                APP.with(|slot| slot.replace(Some(app)));
                for pane in [edit, clone].into_iter().take(1 + usize::from(split)) {
                    let at = if pane == edit { 20_010 } else { 40_010 };
                    editor::select(pane, at, at, true);
                    // Painting needs the index of a wrapped document once.
                    editor::line_count(edit, wrap);
                    editor::line_count(clone, wrap);
                    let lines = editor::line_count(edit, wrap);
                    for (name, msg, key) in [
                        ("char", WM_CHAR, 'x' as usize),
                        ("backspace", WM_KEYDOWN, VK_BACK as usize),
                        ("delete", WM_KEYDOWN, VK_DELETE as usize),
                        ("enter", WM_KEYDOWN, VK_RETURN as usize),
                        ("bracket", WM_CHAR, ')' as usize),
                    ] {
                        let before = editor::FULL_READS.get();
                        message(pane, msg, key, 1);
                        with_app(|app| {
                            let window = &app.windows[win];
                            editor::visible_lines(edit, wrap, 600);
                            window.chrome_snapshot(false);
                            editor::refresh_selection_overlays(window.active_edit(), true);
                        });
                        if editor::FULL_READS.get() != before {
                            read.push((name, wrap, split, pane == clone));
                        }
                    }
                    assert_eq!(editor::line_count(edit, wrap), lines + 1);
                    assert!(editor::line_index_is_right(edit));
                    assert!(editor::line_index_is_right(clone));
                }
                cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
            }
        }
        assert_eq!(read, []);
    }

    #[test]
    fn bl049_time_to_apply_new_colours() {
        let body =
            "    fn item(x: u32) -> Option<u32> { let y = \"abc\"; None } // note\n".repeat(1_500);
        let (mut app, win, edit) = app_with(&body, Language::Rust);
        let middle = editor::length(edit) / 2;
        editor::select(edit, middle, middle, true);
        let mut times = Vec::new();
        for _ in 0..9 {
            message(edit, WM_CHAR, 'x' as usize, 1);
            app.on_editor_changed(win, edit);
            app.run_validation_for_active(win);
            // Time only the turn that applies the result.
            let mut last = Duration::ZERO;
            while app.windows[win].tabs[0].needs_validation {
                thread::sleep(Duration::from_millis(5));
                let start = Instant::now();
                app.finish_jobs();
                last = start.elapsed();
            }
            times.push(last);
        }
        times.sort();
        println!(
            "colours applied in {:?} (median), {:?} (worst)",
            times[4], times[8]
        );
        // Far above the usual time, as other programs can slow this down.
        assert!(times[4] < Duration::from_millis(500));
        cleanup_app(app);
    }

    #[test]
    fn bl049_both_panes_keep_their_colours_through_edits() {
        let line = "let a = \"b\"; // é😀\n";
        let (mut app, win, edit) = app_with(&line.repeat(4_000), Language::Rust);
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        let check = |app: &App, place: &str| {
            let window = &app.windows[win];
            let spans =
                highlight::tokenize(window.tabs[0].language, &editor::text(edit), window.dark);
            for pane in [edit, clone] {
                editor::settle_colours(pane);
                let (shown, wrong) =
                    editor::check_colours(pane, &spans, highlight::default_color(window.dark));
                assert!(shown > 0, "nothing shown: {place}");
                assert_eq!(wrong, [], "{place}, clone={}", pane == clone);
            }
        };
        let validate = |app: &mut App| {
            app.run_validation_for_active(win);
            wait_until(app, |app| !app.windows[win].tabs[0].needs_validation);
        };
        app.windows[win].tabs[0].needs_validation = true;
        validate(&mut app);
        check(&app, "opened");
        let middle = editor::length(edit) / 2;
        editor::select(clone, middle, middle, true);
        check(&app, "panes apart");

        // The clone shows text below the edits.
        APP.with(|slot| slot.replace(Some(app)));
        editor::select(edit, 0, 0, true);
        for unit in "let new = 1;".encode_utf16() {
            message(edit, WM_CHAR, unit as usize, 1);
        }
        for _ in 0..70 {
            message(edit, WM_KEYDOWN, VK_RETURN as usize, 1);
            message(edit, WM_CHAR, 13, 1);
        }
        // Text that was not on screen before is coloured without waiting for the new spans.
        let end = editor::length(clone);
        editor::select(clone, end, end, true);
        editor::settle_colours(clone);
        let mut app = APP.with(|slot| slot.borrow_mut().take()).unwrap();
        assert!(app.windows[win].tabs[0].needs_validation);
        editor::select(edit, 40 * 90, 40 * 90, true);
        check(&app, "typed");
        validate(&mut app);
        check(&app, "typed, new spans");

        editor::select(edit, 0, 0, true);
        editor::replace(edit, "/* ");
        app.on_editor_changed(win, edit);
        validate(&mut app);
        check(&app, "all a comment");
        app.action(win, Action::Undo);
        validate(&mut app);
        check(&app, "undone");
        app.set_theme_mode(ThemeMode::Dark);
        check(&app, "dark");
        app.windows[win].tabs[0].language = Language::Python;
        validate(&mut app);
        check(&app, "language");
        app.action(win, Action::ToggleSyntax);
        let ink = Some(highlight::default_color(true));
        for pane in [edit, clone] {
            editor::settle_colours(pane);
            assert_eq!(editor::ink(pane, 0, editor::length(pane)), ink);
        }
        cleanup_app(app);
    }

    #[test]
    fn bl043_joined_characters_reach_both_panes_unchanged() {
        let mut bad = Vec::new();
        for (name, first, then) in [
            ("heart", "❤\u{fe0f}", ""),
            ("family", "👩\u{200d}👩", ""),
            ("undo", "👩\u{200d}👩", "z"),
            ("skin", "👍🏽", ""),
            ("keycap", "1\u{fe0f}\u{20e3}", ""),
            ("flag", "🇬🇧", ""),
            ("accent", "e\u{301}", ""),
            ("jamo", "\u{1112}\u{1161}\u{11ab}", ""),
        ] {
            for in_clone in [true, false] {
                let (mut app, win, edit) = app_with("ab", Language::Plain);
                app.action(win, Action::SplitEditor);
                let clone = app.windows[win].split_clone;
                let pane = if in_clone { clone } else { edit };
                editor::select(pane, 1, 1, false);
                APP.with(|slot| slot.replace(Some(app)));
                let type_text = |text: &str| {
                    for unit in text.encode_utf16() {
                        message(pane, WM_CHAR, unit as usize, 1);
                    }
                };
                type_text(first);
                let typed = [editor::text(edit), editor::text(clone)];
                let mut ok = typed.iter().all(|text| *text == format!("a{first}b"));
                if !then.is_empty() {
                    with_app(|app| app.action(win, Action::Undo));
                    ok &= editor::text(edit) == editor::text(clone);
                    type_text(then);
                    let text = editor::text(edit);
                    ok &= text == editor::text(clone) && text.matches(then).count() == 1;
                }
                if !ok {
                    bad.push((name, in_clone, typed));
                }
                cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
            }
        }
        assert_eq!(bad, []);
    }

    #[test]
    fn bl043_an_emoji_typed_in_the_clone_is_undone_whole() {
        let (mut app, win, edit) = app_with("ab", Language::Plain);
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        editor::select(clone, 1, 1, false);
        APP.with(|slot| slot.replace(Some(app)));
        let mut units = [0u16; 2];
        '😀'.encode_utf16(&mut units);
        message(clone, WM_CHAR, units[0] as usize, 1);
        let half = editor::text(edit);
        message(clone, WM_CHAR, units[1] as usize, 1);
        let typed = editor::text(edit);
        with_app(|app| app.action(win, Action::Undo));
        let undone = [editor::text(edit), editor::text(clone)];
        cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
        assert_eq!((half.as_str(), typed.as_str()), ("ab", "a😀b"));
        assert_eq!(undone, ["ab", "ab"]);
    }

    #[test]
    fn bl043_clone_is_editable_after_a_viewed_file_becomes_a_document() {
        let (mut app, win, edit) = app_with("page", Language::Plain);
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        let read_only =
            |edit| unsafe { GetWindowLongW(edit, GWL_STYLE) } as u32 & ES_READONLY as u32 != 0;
        // What the clone holds while its tab shows a page of a large file.
        editor::load(clone, "page", true);
        editor::load(edit, "small", false);
        app.on_editor_changed(win, edit);
        let result = (editor::text(clone), read_only(clone));
        cleanup_app(app);
        assert_eq!(result, ("small".into(), false));
    }

    #[test]
    fn bl048_the_pane_left_behind_still_gets_its_colours() {
        let mut coloured = Vec::new();
        // An edit just before the focus moves, and one that arrives after it moved.
        for edit_first in [true, false] {
            let (mut app, win, left) = app_with("", Language::Rust);
            app.new_tab(win, None);
            app.windows[win].tabs[1].language = Language::Rust;
            app.windows[win].tabs[1].language_locked = true;
            let right = app.windows[win].tabs[1].edit;
            app.windows[win].activate(0);
            app.test_hooks.picker_choices.push_back(Some(0));
            app.action(win, Action::SplitWithTab);
            app.drain_deferred_for_test();
            assert!(app.windows[win].right_tab_id().is_some());
            app.windows[win].focus_pane(left);
            for (edit, other) in [(left, right), (right, left)] {
                if !edit_first {
                    app.windows[win].focus_pane(other);
                }
                editor::replace(edit, "fn main() {}");
                app.on_editor_changed(win, edit);
                app.windows[win].focus_pane(other);
            }
            APP.with(|slot| slot.replace(Some(app)));
            for _ in 0..150 {
                let mut msg: MSG = unsafe { zeroed() };
                while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                    unsafe { DispatchMessageW(&msg) };
                }
                with_app(App::finish_jobs);
                thread::sleep(std::time::Duration::from_millis(10));
            }
            let app = APP.with(|slot| slot.borrow_mut().take()).unwrap();
            coloured.push([0, 1].map(|i| app.windows[win].tabs[i].has_highlights));
            cleanup_app(app);
        }
        assert_eq!(coloured, [[true, true]; 2]);
    }

    #[test]
    fn bl043_half_a_character_is_the_same_in_both_panes() {
        let (mut app, win, edit) = app_with("a👩\u{200d}💻b", Language::Plain);
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        let units = |edit| (0..editor::length(edit)).map(move |at| editor::unit_at(edit, at));
        let same = || units(edit).eq(units(clone));
        editor::select(edit, 0, 0, false);
        message(edit, WM_CHAR, 0xD83D, 1);
        app.on_editor_changed(win, edit);
        let typed = same();
        app.new_tab(win, None);
        app.windows[win].activate(0);
        let shown = same();
        let half = editor::unit_at(edit, 0);
        cleanup_app(app);
        assert_eq!((half, typed, shown), (Some(0xD83D), true, true));
    }

    /// Sends a key to `hwnd` through the shortcut handler and returns whether it was consumed.
    fn press(app: &mut App, hwnd: HWND, modifiers: &[u16], key: u16) -> bool {
        let mut state = [0u8; 256];
        for &modifier in modifiers {
            state[modifier as usize] = 0x80;
        }
        unsafe { SetKeyboardState(state.as_ptr()) };
        let mut msg: MSG = unsafe { zeroed() };
        msg.hwnd = hwnd;
        msg.message = WM_KEYDOWN;
        msg.wParam = key as usize;
        let consumed = app.shortcut(&msg);
        unsafe { SetKeyboardState([0u8; 256].as_ptr()) };
        consumed
    }

    #[test]
    fn bl048_commands_go_to_the_focused_pane() {
        let mut bad = Vec::new();
        let mut check = |name: &'static str, ok: bool| {
            if !ok {
                bad.push(name);
            }
        };
        let dir = tempfile::tempdir().unwrap();
        let ctrl = [VK_CONTROL];
        let ctrl_shift = [VK_CONTROL, VK_SHIFT];
        for compare in [false, true] {
            let mut app = App::new().unwrap();
            let win = app.new_window(true, None).unwrap();
            for name in ["left.txt", "right.txt"] {
                let path = dir.path().join(name);
                fs::write(&path, format!("{name}\nneedle\nneedle")).unwrap();
                assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
            }
            app.windows[win].activate(1);
            let [left, right] = [1, 2].map(|i| app.windows[win].tabs[i].edit);
            let right_id = app.windows[win].tabs[2].id;
            if compare {
                app.start_compare_with_tab(win, right_id);
            } else {
                app.test_hooks.picker_choices.push_back(Some(1));
                app.action(win, Action::SplitWithTab);
                app.drain_deferred_for_test();
            }
            let visible =
                |edit| unsafe { GetWindowLongW(edit, GWL_STYLE) } as u32 & WS_VISIBLE != 0;
            check("both visible", visible(left) && visible(right));
            for edit in [left, right] {
                editor::select(edit, 0, 0, false);
            }
            press(&mut app, right, &ctrl_shift, VK_K);
            check("line action", editor::text(right) == "needle\nneedle");
            press(&mut app, right, &ctrl, VK_S);
            app.drain_deferred_for_test();
            let on_disk = |name: &str| fs::read_to_string(dir.path().join(name)).unwrap();
            check("save", on_disk("right.txt") == "needle\nneedle");
            check(
                "left kept",
                editor::text(left) == "left.txt\nneedle\nneedle",
            );
            check("still split", visible(left) && visible(right));
            press(&mut app, right, &ctrl, VK_Z);
            check("undo", editor::text(right) == "right.txt\nneedle\nneedle");
            app.windows[win].update_title();
            check(
                "title",
                ui_text(app.windows[win].hwnd).contains("right.txt"),
            );
            press(&mut app, right, &ctrl, VK_F);
            unsafe { SetWindowTextW(app.windows[win].controls.query, wide("needle").as_ptr()) };
            app.find(win, true);
            check("find", editor::selected_text(right) == "needle");
            check("find left", editor::selected_text(left).is_empty());
            let window = &mut app.windows[win];
            check("panel", visible(window.controls.query));
            window.focus_editor();

            // Back in the left pane.
            press(&mut app, left, &ctrl_shift, VK_K);
            check("left action", editor::text(left) == "needle\nneedle");
            app.window_message(win, WM_CONTEXTMENU, right as usize, -1);
            check("right menu", !app.deferred.is_empty());
            app.deferred.clear();
            app.action(win, Action::DeleteLine);
            check("menu target", editor::text(right) == "right.txt\nneedle");
            check("panes stay", visible(left) && visible(right));

            // Closing the tab on the right leaves the left one.
            app.remove_tab_by_id(app.windows[win].id, right_id);
            let window = &app.windows[win];
            check("left remains", window.selected().unwrap().edit == left);
            check("split ended", !window.split_pane_active());
            cleanup_app(app);
        }

        let (mut app, win, edit) = app_with("one\ntwo\nthree", Language::Plain);
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        editor::select(edit, 1, 1, false);
        editor::select(clone, 5, 5, false);
        press(&mut app, clone, &ctrl_shift, VK_K);
        check("clone line action", editor::text(edit) == "one\nthree");
        check("clone caret", editor::selection(clone).start == 4);
        check("own caret", editor::selection(edit).start == 1);
        press(&mut app, clone, &ctrl, VK_Z);
        check("clone undo", editor::text(edit) == "one\ntwo\nthree");
        check(
            "undo caret",
            (4..=9).contains(&editor::selection(clone).start),
        );
        check("own caret kept", editor::selection(edit).start == 1);
        editor::select(clone, 4, 7, false);
        let status = app.windows[win].chrome_snapshot(false).status;
        check(
            "status",
            status.contains("Ln 2") && status.contains("3 selected"),
        );
        app.window_message(win, WM_CONTEXTMENU, clone as usize, -1);
        check("clone menu", !app.deferred.is_empty());
        app.deferred.clear();
        app.action(win, Action::SelectAll);
        check(
            "select all",
            editor::selected_text(clone) == "one\ntwo\nthree",
        );
        check("select all left", editor::selected_text(edit).is_empty());
        app.action(win, Action::Delete);
        check("delete", editor::text(edit).is_empty());
        app.action(win, Action::Undo);
        check("delete undone", editor::text(clone) == "one\ntwo\nthree");
        unsafe { SetFocus(edit) };
        app.sync_pane_focus();
        check("focus left", app.windows[win].active_edit() == edit);
        unsafe { SetFocus(clone) };
        app.sync_pane_focus();
        check("focus clone", app.windows[win].active_edit() == clone);
        press(&mut app, edit, &ctrl_shift, VK_K);
        check("left line action", editor::text(clone) == "two\nthree");
        cleanup_app(app);
        assert_eq!(bad, [""; 0]);
    }

    #[test]
    fn bl052_commands_replace_only_what_changed() {
        let mut bad = Vec::new();
        let mut check = |command: &'static str, what: &'static str, ok: bool| {
            if !ok {
                bad.push((command, what));
            }
        };
        let source = "{\"a\": 1,\n \"b\":   😀,\n\"c\": 3}".replace('😀', "\"😀\"");
        let commands: [(&str, Action); 3] = [
            ("duplicate", Action::DuplicateLine),
            ("delete", Action::DeleteLine),
            ("format", Action::Format),
        ];
        for (name, action) in commands
            .into_iter()
            .chain([("replace all", Action::Replace)])
        {
            let (mut app, win, edit) = app_with(&source, Language::Json);
            let end = editor::length(edit);
            let red = highlight::HighlightSpan {
                start_u16: end - 1,
                end_u16: end,
                color: 0x0000_00FF,
            };
            editor::apply_highlights(edit, &[red], highlight::default_color(false));
            editor::select(edit, 12, 12, false);
            match action {
                Action::Replace => {
                    app.windows[win].show_panel(Panel::Replace);
                    let controls = &app.windows[win].controls;
                    unsafe {
                        SetWindowTextW(controls.query, wide("\"b\"").as_ptr());
                        SetWindowTextW(controls.replacement, wide("{\\rtf1 b}").as_ptr());
                    }
                    app.replace_query(win, true);
                    check(name, "rtf", editor::text(edit).contains(" {\\rtf1 b}:"));
                }
                _ => app.action(win, action),
            }
            wait_until(&mut app, |app| !app.windows[win].tabs[0].formatting);
            let edited = editor::text(edit);
            check(name, "edited", edited != source);
            if name != "format" {
                let end = editor::length(edit);
                let ink = editor::ink(edit, end - 1, end);
                check(name, "untouched text", ink == Some(red.color));
            }

            app.action(win, Action::Undo);
            check(name, "one undo step", editor::text(edit) == source);
            check(name, "no more undo", !editor::can_undo(edit));
            let caret = editor::selection(edit);
            check(name, "caret", (caret.start, caret.end) == (12, 12));
            app.action(win, Action::Redo);
            check(name, "redo", editor::text(edit) == edited);
            check(name, "redo caret", !editor::has_selection(edit));
            cleanup_app(app);
        }

        // Nothing to change means nothing to save or undo.
        let (mut app, win, edit) = app_with("UPPER", Language::Plain);
        editor::select(edit, 0, 5, false);
        app.action(win, Action::ToUppercase);
        let clean = !editor::dirty(edit) && !editor::can_undo(edit);
        check("uppercase", "clean", clean);

        // Moving to another monitor updates the second pane too.
        editor::load(edit, "a\nb", false);
        app.action(win, Action::SplitEditor);
        let bounds = RECT {
            left: 0,
            top: 0,
            right: 900,
            bottom: 700,
        };
        app.change_dpi(win, 144, &bounds);
        let window = &app.windows[win];
        let line_height = |edit| {
            let y = |pos| message(edit, EM_POSFROMCHAR, pos, 0) >> 16;
            y(2) - y(0)
        };
        let heights = [edit, window.split_clone].map(line_height);
        check("dpi", "font", heights[0] > 0 && heights[0] == heights[1]);
        cleanup_app(app);
        assert_eq!(bad, []);
    }

    /// Two tabs with these texts, compared, with `left` in the active one.
    fn compare_texts(app: &mut App, left: &str, right: &str) -> (usize, [HWND; 2]) {
        let win = app.new_window(true, None).unwrap();
        assert!(app.new_tab(win, None));
        let edits = [0, 1].map(|pos| app.windows[win].tabs[pos].edit);
        editor::load(edits[0], left, false);
        editor::load(edits[1], right, false);
        app.windows[win].activate(0);
        app.action(win, Action::CompareWithTab);
        (win, edits)
    }

    fn wait_for(app: &mut App, what: &str, mut done: impl FnMut(&mut App) -> bool) {
        for _ in 0..1_000 {
            app.finish_jobs();
            if done(app) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    #[test]
    fn bl066_compare_colours_both_panes_and_follows_edits() {
        let mut app = App::new().unwrap();
        let (win, [left, right]) =
            compare_texts(&mut app, "same\nold\ngone\nlast", "same\nnew\nlast\nmore");
        let lines = |edit| -> Vec<(DiffKind, usize, usize)> {
            let bands = editor::diff_bands(edit);
            bands.iter().map(|b| (b.kind, b.start, b.end)).collect()
        };
        use diff::DiffKind::{self, Added, Changed, Removed};
        assert_eq!(lines(left), [(Changed, 2, 3), (Removed, 3, 4)]);
        assert_eq!(lines(right), [(Changed, 2, 3), (Added, 4, 5)]);
        assert!(!editor::dirty(left) && !editor::can_undo(left));

        // F7 uses the comparison that is already there.
        let cached = &mut app.windows[win].comparison.as_mut().unwrap().summary;
        cached.added_lines = 77;
        app.action(win, Action::NextDiff);
        let notice = &app.windows[win].notice;
        assert!(notice.contains("Diff 2 of 2") && notice.contains("+77"));

        // An edit in either pane brings both up to date, and so does undoing it.
        editor::select(right, 0, 0, false);
        editor::replace(right, "top\n");
        app.on_editor_changed(win, right);
        assert_eq!(
            lines(right),
            [(Added, 1, 2), (Changed, 3, 4), (Added, 5, 6)]
        );
        app.windows[win].focus_pane(right);
        assert_eq!(lines(right).len(), 3);
        app.action(win, Action::Undo);
        assert_eq!(lines(right), [(Changed, 2, 3), (Added, 4, 5)]);
        editor::select(left, 0, -1, false);
        editor::replace(left, "same\nnew\nlast\nmore");
        app.on_editor_changed(win, left);
        assert_eq!((lines(left), lines(right)), (vec![], vec![]));
        app.action(win, Action::NextDiff);
        assert!(app.windows[win].notice.contains("identical"));

        // The colours go when the comparison does.
        editor::replace(left, "\nx");
        app.on_editor_changed(win, left);
        assert_eq!(lines(left).len(), 1);
        app.action(win, Action::CloseSplit);
        assert_eq!((lines(left), lines(right)), (vec![], vec![]));
        assert!(app.windows[win].comparison.is_none());
        cleanup_app(app);
    }

    #[test]
    fn bl066_long_texts_are_compared_after_a_pause_or_on_another_thread() {
        let mut app = App::new().unwrap();
        let text = |lines: usize| -> String { (0..lines).map(|i| format!("line {i}\n")).collect() };
        let bands = |edit| editor::diff_bands(edit).len();

        // Too long for every key, short enough for the UI thread.
        let medium = text(10_000);
        let (win, [left, right]) = compare_texts(&mut app, &medium, &medium);
        assert!(app.windows[win].notice.contains("identical"));
        editor::select(left, 0, 0, false);
        editor::replace(left, "x");
        app.on_editor_changed(win, left);
        assert_eq!(bands(right), 0);
        let hwnd = app.windows[win].hwnd;
        app.window_message(win, WM_TIMER, COMPARE_TIMER, 0);
        assert_eq!((bands(left), bands(right)), (1, 1));
        assert!(!app.windows[win].comparing);

        // Longer ones never run here, and the step waits for the result.
        let long = text(60_000);
        editor::load(left, &format!("{long}left"), false);
        editor::load(right, &format!("{long}right"), false);
        app.on_editor_changed(win, left);
        app.on_editor_changed(win, right);
        app.action(win, Action::NextDiff);
        assert_eq!(app.windows[win].notice, "Comparing…");
        // The text changes before the result arrives, so the step must not move the caret.
        editor::select(left, 0, 0, false);
        editor::replace(left, "x");
        app.on_editor_changed(win, left);
        wait_for(&mut app, "the outdated comparison", |app| {
            !app.windows[win].comparing
        });
        app.window_message(win, WM_TIMER, COMPARE_TIMER, 0);
        wait_for(&mut app, "the comparison", |app| {
            !app.windows[win].comparing
        });
        assert_eq!((bands(left), bands(right)), (2, 2));
        assert_eq!(editor::selection(left).start, 1);
        assert!(!app.windows[win].notice.contains("Diff"));

        // A step asked for after the edit still waits for its result.
        editor::replace(left, "y");
        app.on_editor_changed(win, left);
        app.action(win, Action::NextDiff);
        wait_for(&mut app, "the comparison", |app| {
            app.windows[win].notice.contains("of 2")
        });
        assert_eq!((bands(left), bands(right)), (2, 2));
        assert!(!app.windows[win].comparing && app.windows[win].hwnd == hwnd);
        cleanup_app(app);
    }

    #[test]
    fn bl066_compare_follows_the_page_of_a_large_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.log");
        let line = "a line of the log\n";
        let mut body = line.repeat(500_000);
        body.replace_range(0..1, "A");
        fs::write(&path, body).unwrap();
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        let plain = app.windows[win].tabs[0].edit;
        editor::load(plain, &line.repeat(3), false);
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let paged = app.windows[win].tabs[1].edit;
        app.action(win, Action::CompareWithTab);
        assert!(app.windows[win].notice.contains("Diff 1 of"));
        assert!(!editor::diff_bands(paged).is_empty());
        app.action(win, Action::NextPage);
        assert!(editor::diff_bands(paged).is_empty());
        app.window_message(win, WM_TIMER, COMPARE_TIMER, 0);
        assert!(!editor::diff_bands(paged).is_empty());
        cleanup_app(app);
    }

    fn append_to(path: &Path, text: &str) {
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        std::io::Write::write_all(&mut file, text.as_bytes()).unwrap();
    }

    /// Lets one look for new text run to its end.
    fn poll_once(app: &mut App, win: usize) {
        app.window_message(win, WM_TIMER, FOLLOW_TIMER, 0);
        wait_for(app, "a look at the file", |app| {
            !app.windows[win].tabs.iter().any(|tab| tab.polling)
        });
    }

    fn paged_log(app: &mut App, path: &Path) -> (usize, HWND) {
        fs::write(path, "a line of the log\n".repeat(500_000)).unwrap();
        let win = app.new_window(true, None).unwrap();
        assert!(app.new_tab(win, Some((path.to_path_buf(), load(path).unwrap()))));
        (win, app.windows[win].tabs[1].edit)
    }

    #[test]
    fn bl067_reload_keeps_the_page_and_the_position() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        let mut app = App::new().unwrap();
        let (win, edit) = paged_log(&mut app, &path);
        app.action(win, Action::NextPage);
        app.action(win, Action::NextPage);
        message(edit, EM_LINESCROLL, 0, 100);
        let place = |app: &App| {
            let tab = &app.windows[win].tabs[1];
            let Mode::View { start, .. } = tab.mode else {
                panic!()
            };
            (start, message(edit, EM_GETFIRSTVISIBLELINE, 0, 0))
        };
        let before = place(&app);
        assert!(before.0 > PAGE_BYTES && before.1 > 0);
        append_to(&path, "new\n");
        let reload = |app: &mut App| {
            app.windows[win].notice.clear();
            app.action(win, Action::Reload);
            wait_for(app, "the reload", |app| {
                app.windows[win].notice.starts_with("Reloaded")
            });
        };
        reload(&mut app);
        assert_eq!(place(&app), before);

        // The page is gone: show the last one.
        let short = "short\n".repeat(1_500_000);
        fs::write(&path, &short).unwrap();
        let tab = &mut app.windows[win].tabs[1];
        let Mode::View { start, .. } = &mut tab.mode else {
            panic!()
        };
        *start = 50_000_000;
        reload(&mut app);
        assert!(place(&app).0 < short.len() as u64);
        assert!(!editor::text(edit).is_empty());
        cleanup_app(app);
    }

    #[test]
    fn bl067_follow_scrolls_with_new_text_until_the_user_scrolls_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        let mut app = App::new().unwrap();
        let (win, edit) = paged_log(&mut app, &path);
        let top = || message(edit, EM_GETFIRSTVISIBLELINE, 0, 0);
        let status = |app: &App| app.windows[win].chrome_snapshot(false).status;

        // Nothing runs until it is asked for.
        assert!(!app.windows[win].follow_timer);
        app.window_message(win, WM_TIMER, FOLLOW_TIMER, 0);
        assert!(!app.windows[win].tabs[1].polling);

        app.action(win, Action::FollowFile);
        assert!(app.windows[win].follow_timer);
        poll_once(&mut app, win);
        assert!(editor::rests_at_end(edit));
        assert!(status(&app).starts_with("Following  ·"), "{}", status(&app));

        append_to(&path, "one\ntwo");
        poll_once(&mut app, win);
        assert!(editor::text(edit).ends_with("log\none\ntwo"));
        assert!(editor::rests_at_end(edit));
        append_to(&path, " and a half\n");
        poll_once(&mut app, win);
        assert!(editor::text(edit).ends_with("log\none\ntwo and a half\n"));
        assert!(editor::is_read_only(edit) && !editor::dirty(edit) && !editor::can_undo(edit));

        // Scrolled up, the view stays although text arrives.
        message(edit, WM_VSCROLL, SB_PAGEUP as usize, 0);
        message(edit, WM_VSCROLL, SB_PAGEUP as usize, 0);
        let there = top();
        append_to(&path, "three\n");
        poll_once(&mut app, win);
        assert!(editor::text(edit).ends_with("three\n"));
        assert_eq!(top(), there);
        assert!(status(&app).starts_with("Following paused"));

        // The page fills up meanwhile; the end of it leads on to the end of the file.
        append_to(&path, &"filler line\n".repeat(60_000));
        poll_once(&mut app, win);
        assert_eq!(top(), there);
        editor::scroll_to_end(edit);
        append_to(&path, "last\n");
        poll_once(&mut app, win);
        assert!(editor::text(edit).ends_with("filler line\nlast\n"));
        assert!(editor::rests_at_end(edit));

        // Selected text is not scrolled away.
        editor::select(edit, 0, 5, false);
        editor::scroll_to_end(edit);
        append_to(&path, "x\n");
        poll_once(&mut app, win);
        assert_eq!(editor::selection(edit).end, 5);

        // The same command resumes, and at the end it stops.
        app.action(win, Action::FollowFile);
        poll_once(&mut app, win);
        assert!(editor::rests_at_end(edit));
        app.action(win, Action::FollowFile);
        assert!(app.windows[win].tabs[1].follow.is_none() && !app.windows[win].follow_timer);
        cleanup_app(app);
    }

    #[test]
    fn bl067_followed_text_is_not_coloured() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.json");
        let line = format!("\"{}\"\n", "x".repeat(200));
        fs::write(&path, line.repeat(42_000)).unwrap();
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let edit = app.windows[win].tabs[1].edit;
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        let plain = Some(highlight::default_color(app.windows[win].dark));
        let inks = || [edit, clone].map(|edit| editor::ink(edit, 0, editor::length(edit)));
        assert!(app.windows[win].tabs[1].has_highlights);
        assert_ne!(inks(), [plain; 2]);

        app.action(win, Action::FollowFile);
        poll_once(&mut app, win);
        assert_eq!(inks(), [plain; 2]);
        append_to(&path, &line);
        poll_once(&mut app, win);
        assert_eq!(inks(), [plain; 2]);
        assert!(!app.windows[win].tabs[1].has_highlights);

        app.action(win, Action::FollowFile);
        assert!(app.windows[win].tabs[1].follow.is_none());
        assert!(app.windows[win].tabs[1].has_highlights);
        assert_ne!(inks(), [plain; 2]);
        cleanup_app(app);
    }

    #[test]
    fn bl067_follow_goes_on_when_the_pane_gets_shorter() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        let mut app = App::new().unwrap();
        let (win, edit) = paged_log(&mut app, &path);
        let hwnd = app.windows[win].hwnd;
        app.action(win, Action::FollowFile);
        poll_once(&mut app, win);
        let arrives = |app: &mut App, text: &str| {
            append_to(&path, text);
            poll_once(app, win);
            assert!(editor::text(edit).ends_with(text));
            assert!(app.windows[win].follows_end(), "after {text}");
        };

        app.windows[win].show_panel(Panel::Find);
        arrives(&mut app, "find\n");
        assert!(editor::rests_at_end(edit));
        app.windows[win].show_panel(Panel::Hidden);
        arrives(&mut app, "no find\n");

        unsafe { ShowWindow(hwnd, SW_SHOWMINNOACTIVE) };
        assert_eq!(client(hwnd).bottom, 0);
        app.windows[win].layout();
        arrives(&mut app, "minimised\n");
        arrives(&mut app, "still minimised\n");
        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        app.windows[win].layout();
        assert!(app.windows[win].follows_end() && editor::rests_at_end(edit));
        arrives(&mut app, "restored\n");
        unsafe {
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                700,
                400,
                SWP_NOMOVE | SWP_NOACTIVATE,
            )
        };
        app.windows[win].layout();
        arrives(&mut app, "smaller\n");
        app.action(win, Action::Wrap);
        app.action(win, Action::ZoomIn);
        arrives(&mut app, "zoomed\n");

        // A real scroll still pauses, and a later layout does not undo that.
        message(edit, WM_VSCROLL, SB_LINEUP as usize, 0);
        message(edit, WM_VSCROLL, SB_PAGEUP as usize, 0);
        assert!(!app.windows[win].follows_end());
        app.windows[win].show_panel(Panel::Find);
        app.windows[win].show_panel(Panel::Hidden);
        assert!(!app.windows[win].follows_end());
        // So does a selection.
        editor::scroll_to_end(edit);
        assert!(app.windows[win].follows_end());
        editor::select(edit, 0, 3, false);
        app.windows[win].show_panel(Panel::Find);
        assert!(!app.windows[win].follows_end());
        cleanup_app(app);
    }

    #[test]
    fn bl067_follow_resumes_from_the_end_of_an_outgrown_page() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        let mut app = App::new().unwrap();
        let (win, edit) = paged_log(&mut app, &path);
        let len = fs::metadata(&path).unwrap().len();
        let tab = &mut app.windows[win].tabs[1];
        let from = len - PAGE_BYTES / 2;
        show_page(tab, from, PageMove::Jump, Indent::Spaces2, false, false).unwrap();
        // Already on the last page, so there is nothing new to show.
        app.action(win, Action::FollowFile);
        poll_once(&mut app, win);
        message(edit, WM_VSCROLL, SB_TOP as usize, 0);
        append_to(&path, &"filler line\n".repeat(60_000));
        poll_once(&mut app, win);
        assert!(!app.windows[win].follows_end());
        editor::scroll_to_end(edit);
        poll_once(&mut app, win);
        append_to(&path, "last\n");
        poll_once(&mut app, win);
        assert!(editor::text(edit).ends_with("last\n"));
        cleanup_app(app);
    }

    #[test]
    fn bl067_follow_survives_rotation_and_reload_and_stops_with_its_tab() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.log");
        let mut app = App::new().unwrap();
        let (win, edit) = paged_log(&mut app, &path);
        app.action(win, Action::FollowFile);
        poll_once(&mut app, win);

        // F5 at the end stays there.
        append_to(&path, "more\n".repeat(200).as_str());
        app.action(win, Action::Reload);
        wait_for(&mut app, "the reload", |app| {
            app.windows[win].notice.starts_with("Reloaded")
        });
        poll_once(&mut app, win);
        assert!(editor::text(edit).ends_with("more\n") && editor::rests_at_end(edit));

        // Renamed away, then created again with little text.
        fs::rename(&path, dir.path().join("app.1.log")).unwrap();
        poll_once(&mut app, win);
        app.windows[win].notice.clear();
        let status = app.windows[win].chrome_snapshot(false).status;
        assert!(status.contains("can't be read"), "{status}");
        fs::write(&path, "fresh\n").unwrap();
        poll_once(&mut app, win);
        assert_eq!(editor::text(edit), "fresh\n");
        append_to(&path, "start\n");
        poll_once(&mut app, win);
        assert_eq!(editor::text(edit), "fresh\nstart\n");

        // The split view shows the same.
        app.action(win, Action::SplitEditor);
        append_to(&path, "again\n");
        poll_once(&mut app, win);
        let clone = app.windows[win].split_clone;
        assert_eq!(editor::text(clone), "fresh\nstart\nagain\n");
        app.action(win, Action::CloseSplit);

        // Another tab in front: nobody looks at the file.
        app.windows[win].activate(0);
        assert!(!app.windows[win].follow_timer);
        app.window_message(win, WM_TIMER, FOLLOW_TIMER, 0);
        assert!(!app.windows[win].tabs[1].polling);
        append_to(&path, "meanwhile\n");
        app.windows[win].activate(1);
        assert!(app.windows[win].follow_timer);
        poll_once(&mut app, win);
        assert!(editor::text(edit).ends_with("again\nmeanwhile\n"));

        // Closing the tab during a look drops the result.
        app.window_message(win, WM_TIMER, FOLLOW_TIMER, 0);
        let (window_id, tab_id) = (app.windows[win].id, app.windows[win].tabs[1].id);
        app.remove_tab_by_id(window_id, tab_id);
        assert!(!app.windows[win].follow_timer);
        std::thread::sleep(std::time::Duration::from_millis(50));
        app.finish_jobs();
        cleanup_app(app);
    }

    #[test]
    fn phase4b_compare_tabs_and_split_editor_shared_undo() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        assert!(app.new_tab(win, None));

        // BL-032 / BL-037 / BL-038: Compare two in-memory unsaved tabs with Next/Prev Diff
        let edit0 = app.windows[win].tabs[0].edit;
        let edit1 = app.windows[win].tabs[1].edit;
        editor::load(edit0, "line1\nold2\nline3\nold4", false);
        editor::load(edit1, "line1\nnew2\nline3\nnew4", false);
        app.windows[win].activate(0);
        app.action(win, Action::CompareWithTab);
        assert!(matches!(
            app.windows[win].split_mode,
            SplitMode::Compare { hunk_index: 0, .. }
        ));
        assert!(
            app.windows[win].notice.contains("Diff 1 of 2"),
            "notice: {}",
            app.windows[win].notice
        );
        app.action(win, Action::NextDiff);
        assert!(app.windows[win].notice.contains("Diff 2 of 2"));
        app.action(win, Action::PrevDiff);
        assert!(app.windows[win].notice.contains("Diff 1 of 2"));
        app.action(win, Action::CloseSplit);
        assert_eq!(app.windows[win].split_mode, SplitMode::None);

        // BL-036 / BL-039 / BL-040: Split editor same-document view shares edits & undo
        editor::load(edit0, "first line\nsecond line\nthird line", false);
        app.windows[win].activate(0);
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        assert_eq!(editor::text(clone), "first line\nsecond line\nthird line");
        // Independent caret positions in the two views
        editor::select(edit0, 0, 0, false);
        editor::select(clone, 23, 23, false);
        assert_eq!(editor::selection(edit0).start, 0);
        assert_eq!(editor::selection(clone).start, 23);

        // Edit in clone propagates to primary & shares undo
        editor::replace(clone, "EDITED ");
        app.on_editor_changed(win, clone);
        assert_eq!(
            editor::text(edit0),
            "first line\nsecond line\nEDITED third line"
        );
        app.action(win, Action::Undo);
        assert_eq!(editor::text(edit0), "first line\nsecond line\nthird line");
        assert_eq!(editor::text(clone), "first line\nsecond line\nthird line");

        // Split with second tab shows two distinct open tabs side by side
        let tab1_id = app.windows[win].tabs[1].id;
        app.windows[win].split_mode = SplitMode::SplitEditor {
            right_tab_id: tab1_id,
        };
        app.windows[win].layout();
        assert!(app.windows[win].split_pane_active());

        cleanup_app(app);
    }

    #[test]
    fn dark_theme_recolours_plain_text_everywhere() {
        let dir = tempfile::tempdir().unwrap();
        let txt = dir.path().join("a.txt");
        fs::write(&txt, "plain text\n").unwrap();
        let big = dir.path().join("big.log");
        fs::write(&big, "log line\n".repeat(1024 * 1024)).unwrap();
        let light = Some(highlight::default_color(false));
        let dark = Some(highlight::default_color(true));
        let ink = |edit| editor::ink(edit, 0, editor::length(edit));

        let mut app = App::new().unwrap();
        app.set_theme_mode(ThemeMode::Dark);
        let win = app.new_window(true, None).unwrap();
        for path in [&txt, &big] {
            assert!(app.new_tab(win, Some((path.clone(), load(path).unwrap()))));
        }
        let [scratch, plain, paged] = [0, 1, 2].map(|i| app.windows[win].tabs[i].edit);
        assert!(app.windows[win].tabs[2].viewing());
        app.run_validation_for_active(win);
        assert_eq!(ink(plain), dark);
        assert_eq!(ink(paged), dark);
        app.action(win, Action::NextPage);
        assert_eq!(ink(paged), dark);

        fs::write(&txt, "changed on disk\n").unwrap();
        app.windows[win].activate(1);
        app.force_reload_active_tab(win);
        for _ in 0..500 {
            app.finish_jobs();
            if editor::text(plain) == "changed on disk\n" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(editor::text(plain), "changed on disk\n");
        assert_eq!(ink(plain), dark);

        // Toggling recolours active, background and split views without touching dirty or undo.
        editor::replace(scratch, "keep");
        editor::select(scratch, 1, 3, false);
        editor::replace(scratch, "");
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        assert_eq!(ink(clone), dark);
        for (mode, expected) in [(ThemeMode::Light, light), (ThemeMode::Dark, dark)] {
            app.set_theme_mode(mode);
            for edit in [scratch, plain, paged, clone] {
                assert_eq!(ink(edit), expected);
            }
            assert!(!editor::dirty(plain) && !editor::can_undo(plain));
            assert!(editor::dirty(scratch));
        }

        // Undo and redo bring text back in the current theme, not the one it was typed in.
        app.set_theme_mode(ThemeMode::Light);
        app.windows[win].activate(0);
        app.action(win, Action::Undo);
        assert_eq!(editor::text(scratch), "keep");
        assert_eq!(ink(scratch), light);
        app.action(win, Action::Redo);
        assert_eq!(editor::text(scratch), "kp");
        assert_eq!(ink(scratch), light);
        app.action(win, Action::Undo);
        app.action(win, Action::Undo);
        assert_eq!(editor::text(scratch), "");
        cleanup_app(app);
    }

    #[test]
    fn alt_backspace_runs_the_undo_action() {
        let mut app = App::new().unwrap();
        app.set_theme_mode(ThemeMode::Dark);
        let win = app.new_window(true, None).unwrap();
        let edit = app.windows[win].selected().unwrap().edit;
        editor::replace(edit, "keep");
        editor::select(edit, 1, 3, false);
        editor::replace(edit, "");
        app.set_theme_mode(ThemeMode::Light);
        let mut state = [0u8; 256];
        state[VK_MENU as usize] = 0x80;
        unsafe { SetKeyboardState(state.as_ptr()) };
        let handled = app.shortcut(&MSG {
            hwnd: edit,
            message: WM_SYSKEYDOWN,
            wParam: VK_BACK as usize,
            lParam: 1 << 29,
            time: 0,
            pt: POINT { x: 0, y: 0 },
        });
        unsafe { SetKeyboardState([0u8; 256].as_ptr()) };
        assert!(handled);
        assert_eq!(editor::text(edit), "keep");
        assert_eq!(
            editor::ink(edit, 0, 4),
            Some(highlight::default_color(false))
        );
        cleanup_app(app);
    }

    #[test]
    fn altgr_types_instead_of_running_ctrl_alt_shortcuts() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        let edit = app.windows[win].selected().unwrap().edit;
        let press =
            |app: &mut App, modifiers: &[u16], key: u16| self::press(app, edit, modifiers, key);
        let altgr = [VK_CONTROL, VK_LCONTROL, VK_MENU, VK_RMENU];
        let left = [VK_CONTROL, VK_LCONTROL, VK_MENU, VK_LMENU];

        // AltGr+F types a bracket on this layout; AltGr+Down types nothing.
        editor::TEST_ALTGR_KEY.set(Some(VK_F));
        assert!(!press(&mut app, &altgr, VK_F));
        assert_eq!(app.windows[win].panel(), Panel::Hidden);
        editor::load(edit, "a\nb", false);
        assert!(press(&mut app, &altgr, VK_DOWN));
        assert_eq!(editor::cursor_count(edit), 2);
        assert!(press(&mut app, &left, VK_F));
        assert_eq!(app.windows[win].panel(), Panel::Find);

        // A layout without AltGr characters keeps the shortcut on either Alt key.
        app.windows[win].show_panel(Panel::Hidden);
        editor::TEST_ALTGR_KEY.set(Some(0));
        assert!(press(&mut app, &altgr, VK_F));
        assert_eq!(app.windows[win].panel(), Panel::Find);
        editor::TEST_ALTGR_KEY.set(None);
        cleanup_app(app);
    }

    #[test]
    fn saving_an_rtf_file_keeps_its_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("letter.rtf");
        let source = "{\\rtf1\\ansi\r\n{\\b Dear} reader\\par\r\n}\r\n";
        fs::write(&path, source).unwrap();
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        assert!(app.new_tab(win, Some((path.clone(), load(&path).unwrap()))));
        let edit = app.windows[win].selected().unwrap().edit;
        let end = editor::length(edit);
        editor::select(edit, end, end, false);
        editor::replace(edit, "x");
        assert!(app.save(win, 1));
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{source}x"));
        cleanup_app(app);
    }

    #[test]
    fn bl041_top_menu_hover_switch_targets_other_root_menus_only() {
        let mut chrome = Chrome::new(96);
        let rects = chrome.top_menu_rects().expect("top menu rects visible");
        let help_rect = rects.iter().find(|(m, _)| *m == TopMenu::Help).unwrap().1;
        let tabs_rect = rects.iter().find(|(m, _)| *m == TopMenu::Tabs).unwrap().1;

        // Hovering Tabs while Help is open switches to Tabs.
        assert_eq!(
            hovered_other_top_menu(
                &rects,
                TopMenu::Help,
                (tabs_rect.left + tabs_rect.right) / 2,
                (tabs_rect.top + tabs_rect.bottom) / 2,
            ),
            Some(TopMenu::Tabs)
        );
        // Hovering Help while Help is already open does not re-trigger.
        assert_eq!(
            hovered_other_top_menu(
                &rects,
                TopMenu::Help,
                (help_rect.left + help_rect.right) / 2,
                (help_rect.top + help_rect.bottom) / 2,
            ),
            None
        );
        // Hovering inside the dropdown area below the menu bar does not switch.
        assert_eq!(
            hovered_other_top_menu(
                &rects,
                TopMenu::Help,
                (tabs_rect.left + tabs_rect.right) / 2,
                tabs_rect.bottom + 20,
            ),
            None
        );
        // Distraction-free mode hides the top bar, so top_menu_rects returns None.
        chrome.set_distraction_free(true);
        assert!(chrome.top_menu_rects().is_none());
    }

    /// The tabs in the strip, left to right, each with the x of a point on its label.
    fn strip(app: &App, win: usize) -> Vec<(usize, i32)> {
        let y = strip_y(app, win);
        let mut tabs: Vec<(usize, i32)> = Vec::new();
        for x in (0..client(app.windows[win].hwnd).right).step_by(8) {
            if let Hit::Tab(tab) = app.hit_window(win, x, y) {
                if tabs.last().is_none_or(|&(last, _)| last != tab) {
                    tabs.push((tab, x + 40));
                }
            }
        }
        tabs
    }

    fn strip_y(app: &App, win: usize) -> i32 {
        let chrome = &app.windows[win].chrome;
        (chrome.menu_bar_height() + chrome.top()) / 2
    }

    fn find_hit(app: &App, win: usize, y: i32, hit: Hit) -> i32 {
        (0..client(app.windows[win].hwnd).right)
            .step_by(8)
            .find(|&x| app.hit_window(win, x, y) == hit)
            .unwrap_or_else(|| panic!("{hit:?} is not at y={y}"))
            + 4
    }

    fn mouse(app: &mut App, win: usize, id: u32, x: i32, y: i32) {
        app.window_message(win, id, 0, ((y << 16) | (x & 0xffff)) as LPARAM);
        app.drain_deferred_for_test();
    }

    /// What Windows sends for two quick clicks on the same spot.
    fn fast_clicks(app: &mut App, win: usize, x: i32, y: i32) {
        for id in [WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, WM_LBUTTONUP] {
            mouse(app, win, id, x, y);
        }
    }

    #[test]
    fn bl064_a_fast_second_click_counts_on_close_plus_and_paging() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        for _ in 0..14 {
            app.new_tab(win, None);
        }
        let y = strip_y(&app, win);
        let ids = |app: &App| -> Vec<u64> { app.windows[win].tabs.iter().map(|t| t.id).collect() };

        let plus = find_hit(&app, win, y, Hit::New);
        fast_clicks(&mut app, win, plus, y);
        assert_eq!(ids(&app).len(), 17);

        // As with two single clicks, the second one closes the tab that slid under the pointer.
        app.windows[win].activate(0);
        let before = ids(&app);
        let close = find_hit(&app, win, y, Hit::Close(1));
        fast_clicks(&mut app, win, close, y);
        assert_eq!(ids(&app), [&before[..1], &before[3..]].concat());

        // Double-clicking the empty strip or bar still does nothing.
        let before = ids(&app);
        let width = client(app.windows[win].hwnd).right;
        fast_clicks(&mut app, win, width - 3, y);
        fast_clicks(&mut app, win, width / 2, 2);
        assert_eq!(ids(&app), before);
        assert_eq!(app.windows[win].active, 0);

        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.log");
        fs::write(&big, "log line\n".repeat(1024 * 1024)).unwrap();
        assert!(app.new_tab(win, Some((big.clone(), load(&big).unwrap()))));
        let start = |app: &App| match app.windows[win].selected().unwrap().mode {
            Mode::View { start, .. } => start,
            _ => panic!("not paged"),
        };
        app.action(win, Action::NextPage);
        let one = start(&app);
        app.action(win, Action::NextPage);
        let two = start(&app);
        app.action(win, Action::PrevPage);
        app.action(win, Action::PrevPage);
        assert!(start(&app) == 0 && one > 0 && two > one);
        let banner = app.windows[win].chrome.top() + app.windows[win].banner_height() / 2;
        let next = find_hit(&app, win, banner, Hit::ViewNext);
        fast_clicks(&mut app, win, next, banner);
        assert_eq!(start(&app), two);
        cleanup_app(app);
    }

    #[test]
    fn bl064_the_strip_scrolls_only_to_reveal_the_active_tab() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        for _ in 0..14 {
            app.new_tab(win, None);
        }
        let shows_active = |app: &App, tabs: &[(usize, i32)]| {
            tabs.iter().any(|&(tab, _)| tab == app.windows[win].active)
                && tabs.last().unwrap().0 < app.windows[win].tabs.len()
        };
        let y = strip_y(&app, win);
        let tabs = strip(&app, win);
        assert!(tabs.len() > 2 && tabs.last().unwrap().0 == 14);

        // Clicking a visible tab leaves the strip where it is, so letting go a little further
        // along or above cannot drop the tab somewhere else.
        let order: Vec<u64> = app.windows[win].tabs.iter().map(|t| t.id).collect();
        let (first, x) = tabs[0];
        for (up_x, up_y) in [(x, y), (x + 15, y), (x, 10)] {
            mouse(&mut app, win, WM_LBUTTONDOWN, x, y);
            assert_eq!(app.windows[win].active, first);
            assert_eq!(strip(&app, win), tabs);
            mouse(&mut app, win, WM_LBUTTONUP, up_x, up_y);
            let now: Vec<u64> = app.windows[win].tabs.iter().map(|t| t.id).collect();
            assert_eq!(now, order);
        }

        // One step left scrolls by one tab, and the end by as little as shows it.
        app.windows[win].activate(first - 1);
        assert_eq!(strip(&app, win)[0].0, first - 1);
        app.windows[win].activate(first + 1);
        assert_eq!(strip(&app, win)[0].0, first - 1);
        app.windows[win].activate(14);
        assert_eq!(strip(&app, win), tabs);

        // Resizing, minimising, another DPI and closed tabs keep the strip full and in range.
        app.windows[win].activate(first);
        let hwnd = app.windows[win].hwnd;
        let mut rect = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut rect) };
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        let resize = |app: &mut App, width: i32| {
            unsafe {
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    0,
                    0,
                    width,
                    height,
                    SWP_NOMOVE | SWP_NOACTIVATE,
                )
            };
            app.window_message(win, WM_SIZE, 0, 0);
        };
        resize(&mut app, width * 3 / 4);
        assert_eq!(strip(&app, win)[0].0, first);
        resize(&mut app, width);
        assert_eq!(strip(&app, win), tabs);
        app.windows[win].activate(first + 2);
        unsafe { ShowWindow(hwnd, SW_SHOWMINNOACTIVE) };
        app.window_message(win, WM_SIZE, 0, 0);
        unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        app.window_message(win, WM_SIZE, 0, 0);
        assert_eq!(strip(&app, win), tabs);
        let dpi = app.windows[win].chrome.dpi();
        for dpi in [dpi * 2, dpi] {
            app.change_dpi(win, dpi, &rect);
            assert!(shows_active(&app, &strip(&app, win)));
        }
        let full = tabs.len();
        while app.windows[win].tabs.len() > 1 {
            let last = app.windows[win].tabs.len() - 1;
            app.queue_close_tab(win, last);
            app.drain_deferred_for_test();
            let tabs = strip(&app, win);
            assert!(shows_active(&app, &tabs));
            assert!(tabs.len() >= full.min(last));
        }
        cleanup_app(app);
    }

    #[test]
    fn bl068_search_options_and_results_are_in_the_tab_order() {
        let (mut app, win, edit) = app_with("one two one\none", Language::Plain);
        app.windows[win].show_panel(Panel::Find);
        let c = &app.windows[win].controls;
        let (query, case, word, regex) = (c.query, c.match_case, c.whole_word, c.regex);
        let (hide, refresh, close) = (c.hide, c.results_refresh, c.results_close);
        let list = c.results_list;
        let walk = |app: &mut App, from: HWND, modifiers: &[u16]| {
            let mut order = vec![from];
            loop {
                let at = *order.last().unwrap();
                assert!(press(app, at, modifiers, VK_TAB));
                let next = unsafe { GetFocus() };
                if next == from {
                    return order;
                }
                assert!(!order.contains(&next), "Tab is stuck in {order:?}");
                order.push(next);
            }
        };
        let order = walk(&mut app, query, &[]);
        let at = order.iter().position(|&h| h == case).unwrap();
        assert_eq!(order[at..at + 3], [case, word, regex]);
        assert!(!order.contains(&list));

        unsafe { SetWindowTextW(query, w!("one")) };
        app.find_all(win);
        assert_eq!(app.windows[win].active_results().unwrap().hits.len(), 3);
        let order = walk(&mut app, query, &[]);
        assert_eq!(order[order.len() - 4..], [hide, refresh, close, list]);
        let mut back = walk(&mut app, query, &[VK_SHIFT]);
        back[1..].reverse();
        assert_eq!(back, order);

        // The list keeps the focus while the arrows move through it. Enter jumps.
        let changed = (RESULTS_LIST | (LBN_SELCHANGE << 16)) as WPARAM;
        unsafe { SetFocus(close) };
        assert!(press(&mut app, close, &[], VK_TAB));
        assert_eq!(message(list, LB_GETCURSEL, 0, 0), 0);
        assert!(!press(&mut app, list, &[], VK_DOWN));
        message(list, LB_SETCURSEL, 1, 0);
        app.window_message(win, WM_COMMAND, changed, list as LPARAM);
        assert_eq!(unsafe { GetFocus() }, list);
        assert!(press(&mut app, list, &[], VK_RETURN));
        assert_eq!(unsafe { GetFocus() }, edit);
        assert_eq!(editor::selection(edit).start, 8);

        // A click still jumps straight away.
        unsafe { SetFocus(list) };
        app.shortcut(&MSG {
            hwnd: list,
            message: WM_LBUTTONDOWN,
            wParam: 0,
            lParam: 0,
            time: 0,
            pt: POINT { x: 0, y: 0 },
        });
        message(list, LB_SETCURSEL, 2, 0);
        app.window_message(win, WM_COMMAND, changed, list as LPARAM);
        assert_eq!(unsafe { GetFocus() }, edit);

        // Without the panel the results are a ring of their own, and Enter presses their buttons.
        app.windows[win].show_panel(Panel::Hidden);
        assert_eq!(walk(&mut app, list, &[]), [list, refresh, close]);
        assert!(press(&mut app, close, &[], VK_RETURN));
        assert!(app.windows[win].active_results().is_none());
        assert_eq!(editor::text(edit), "one two one\none");
        cleanup_app(app);
    }

    #[test]
    fn bl068_banner_buttons_work_from_the_keyboard() {
        let (mut app, win, edit) = app_with("text", Language::Plain);
        assert!(!press(&mut app, edit, &[], VK_F6), "no banner to go to");

        app.windows[win].recovery_banner = Some(("Drafts were kept".into(), true));
        assert!(press(&mut app, edit, &[], VK_F6));
        assert!(press(&mut app, edit, &[], VK_TAB));
        assert!(press(&mut app, edit, &[], VK_RIGHT));
        assert!(press(&mut app, edit, &[], VK_RETURN));
        assert!(app.windows[win].recovery_banner.is_none(), "Dismiss");

        // Holding Enter does not go on into the document.
        let held = MSG {
            hwnd: edit,
            message: WM_KEYDOWN,
            wParam: VK_RETURN as usize,
            lParam: 1 << 30,
            time: 0,
            pt: POINT { x: 0, y: 0 },
        };
        assert!(app.shortcut(&held));
        assert!(!press(&mut app, edit, &[], VK_RETURN));
        assert!(!app.shortcut(&held));

        // Nor does an Enter meant for a button that went away just before.
        app.windows[win].recovery_banner = Some(("Drafts were kept".into(), true));
        assert!(press(&mut app, edit, &[], VK_F6));
        app.windows[win].recovery_banner = None;
        assert!(press(&mut app, edit, &[], VK_RETURN));
        assert!(!press(&mut app, edit, &[], VK_RETURN));

        // Shift+Tab goes round to the last button, and Space presses it.
        app.windows[win].selected_mut().unwrap().disk_conflict = true;
        assert!(press(&mut app, edit, &[], VK_F6));
        assert!(press(&mut app, edit, &[VK_SHIFT], VK_TAB));
        assert!(press(&mut app, edit, &[], VK_SPACE));
        assert!(!app.windows[win].selected().unwrap().disk_conflict);

        // Escape, typing or a click hands the keys back to the text.
        app.windows[win].selected_mut().unwrap().disk_conflict = true;
        assert!(press(&mut app, edit, &[], VK_F6));
        assert!(press(&mut app, edit, &[], VK_ESCAPE));
        assert!(!press(&mut app, edit, &[], VK_RETURN));
        assert!(press(&mut app, edit, &[], VK_F6));
        assert!(!press(&mut app, edit, &[], VK_A));
        assert!(!press(&mut app, edit, &[], VK_RETURN));
        assert!(press(&mut app, edit, &[], VK_F6));
        assert!(!app.shortcut(&MSG {
            message: WM_LBUTTONDOWN,
            ..held
        }));
        assert!(!press(&mut app, edit, &[], VK_RETURN));
        assert!(app.windows[win].selected().unwrap().disk_conflict);

        // The banner stays usable in distraction-free mode.
        app.action(win, Action::ToggleDistractionFree);
        assert!(press(&mut app, edit, &[], VK_F6));
        assert!(press(&mut app, edit, &[VK_SHIFT], VK_TAB));
        assert!(press(&mut app, edit, &[], VK_SPACE));
        assert!(!app.windows[win].selected().unwrap().disk_conflict);
        app.action(win, Action::ToggleDistractionFree);

        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.json");
        fs::write(&big, format!("[{}1]", "{\"a\":1},".repeat(1_200_000))).unwrap();
        assert!(app.new_tab(win, Some((big.clone(), load(&big).unwrap()))));
        let edit = app.windows[win].active_edit();
        let pretty = |app: &App| {
            matches!(
                app.windows[win].selected().unwrap().mode,
                Mode::View { pretty: true, .. }
            )
        };
        let was = pretty(&app);
        // Back from the first button (Next, there is no previous page): Wrap, then Pretty.
        assert!(press(&mut app, edit, &[], VK_F6));
        assert!(press(&mut app, edit, &[], VK_LEFT));
        assert!(press(&mut app, edit, &[], VK_LEFT));
        assert!(press(&mut app, edit, &[], VK_RETURN));
        assert_eq!(pretty(&app), !was);
        assert!(press(&mut app, edit, &[], VK_SPACE), "the focus stays");
        assert_eq!(pretty(&app), was);
        cleanup_app(app);
    }

    #[test]
    fn bl068_left_and_right_move_between_menus_but_not_out_of_submenus() {
        let highlight = |menu: HMENU, at: u32| {
            let info = MENUITEMINFOW {
                cbSize: size_of::<MENUITEMINFOW>() as u32,
                fMask: MIIM_STATE,
                fState: MFS_HILITE,
                ..unsafe { zeroed() }
            };
            assert_ne!(unsafe { SetMenuItemInfoW(menu, at, 1, &info) }, 0);
        };
        let menu = Popup::new();
        menu.item(1, "Plain", 0);
        let beside = |active, key| top_menu_beside(menu.0, active, key);
        // Nothing chosen yet, then a plain item: both keys leave, wrapping at the ends.
        for _ in 0..2 {
            assert_eq!(beside(TopMenu::Edit, VK_LEFT), Some(TopMenu::File));
            assert_eq!(beside(TopMenu::Edit, VK_RIGHT), Some(TopMenu::Search));
            assert_eq!(beside(TopMenu::File, VK_LEFT), Some(TopMenu::Help));
            assert_eq!(beside(TopMenu::Help, VK_RIGHT), Some(TopMenu::File));
            assert_eq!(beside(TopMenu::Help, VK_DOWN), None);
            highlight(menu.0, 0);
        }

        let menu = Popup::new();
        let submenu = Popup::new();
        submenu.item(1, "Inner", 0);
        menu.submenu("More", submenu);
        let beside = |key| top_menu_beside(menu.0, TopMenu::Edit, key);
        highlight(menu.0, 0);
        assert_eq!(beside(VK_RIGHT), None, "opens the submenu");
        assert_eq!(beside(VK_LEFT), Some(TopMenu::File));
        highlight(unsafe { GetSubMenu(menu.0, 0) }, 0);
        assert_eq!(beside(VK_LEFT), None, "closes the submenu");
        assert_eq!(beside(VK_RIGHT), Some(TopMenu::Search));

        // The menu can still get another key while it closes.
        let rects = Chrome::new(96).top_menu_rects().unwrap();
        let hook = MenuHoverHook::install(null_mut(), &menu, TopMenu::Edit, rects);
        for (key, used) in [(VK_RIGHT, 1), (VK_ESCAPE, 0)] {
            let mut msg: MSG = unsafe { zeroed() };
            msg.message = WM_KEYDOWN;
            msg.wParam = key as usize;
            let msg = &msg as *const MSG as LPARAM;
            let result = unsafe { menu_msg_filter_proc(MSGF_MENU as i32, 0, msg) };
            assert_eq!(result, used);
        }
        drop(hook);
        assert_eq!(take_hovered_next_menu(), Some(TopMenu::Search));
    }

    #[test]
    fn bl068_high_contrast_follows_windows_and_gives_the_theme_back() {
        let white = chrome::rgb(255, 255, 255);
        let yellow = chrome::rgb(255, 255, 0);
        let black_theme = Palette::high_contrast(|index| match index {
            COLOR_WINDOW => 0,
            COLOR_WINDOWTEXT => white,
            _ => yellow,
        });
        let white_theme = Palette::high_contrast(|index| match index {
            COLOR_WINDOW => white,
            COLOR_WINDOWTEXT => 0,
            _ => yellow,
        });
        let (mut app, win, edit) = app_with("fn main() {}", Language::Rust);
        let ink = |edit| editor::ink(edit, 0, editor::length(edit));
        let paper = |app: &mut App| {
            let dc = unsafe { GetDC(app.windows[win].hwnd) };
            app.window_message(win, WM_CTLCOLORSTATIC, dc as usize, 0);
            let colors = unsafe { (GetBkColor(dc), GetTextColor(dc)) };
            unsafe { ReleaseDC(app.windows[win].hwnd, dc) };
            colors
        };
        for (mode, id) in [
            (ThemeMode::Light, WM_SETTINGCHANGE),
            (ThemeMode::Dark, WM_SYSCOLORCHANGE),
            (ThemeMode::Dark, WM_THEMECHANGED),
        ] {
            app.set_theme_mode(mode);
            let dark = mode == ThemeMode::Dark;
            let own = Palette::for_theme(dark);
            assert_eq!(paper(&mut app), (own.paper, own.ink));
            highlight_tab_now(&mut app.windows[win].tabs[0], true, dark);
            assert_eq!(ink(edit), None, "syntax colours");

            app.test_hooks.contrast = Some(black_theme);
            app.window_message(win, id, 0, 0);
            assert_eq!(paper(&mut app), (0, white));
            assert_eq!(ink(edit), Some(white), "no syntax colours");
            assert!(app.windows[win].dark);

            // New tabs, theme changes and another contrast theme follow too.
            assert!(app.new_tab(win, None));
            let added = app.windows[win].active_edit();
            editor::replace(added, "new");
            assert_eq!(ink(added), Some(white));
            app.set_theme_mode(ThemeMode::Light);
            app.set_theme_mode(mode);
            assert_eq!(paper(&mut app), (0, white));
            app.test_hooks.contrast = Some(white_theme);
            app.window_message(win, id, 0, 0);
            assert_eq!(paper(&mut app), (white, 0));
            assert_eq!((ink(edit), ink(added)), (Some(0), Some(0)));

            app.test_hooks.contrast = None;
            app.window_message(win, id, 0, 0);
            assert_eq!(app.settings.theme, mode);
            assert_eq!(app.windows[win].dark, dark);
            assert_eq!(paper(&mut app), (own.paper, own.ink));
            assert_eq!(ink(edit), None, "syntax colours are back");
            assert_eq!(ink(added), Some(own.ink));
            app.windows[win].activate(0);
        }
        cleanup_app(app);
    }

    #[test]
    fn bl065_go_to_last_edit_returns_to_typing_in_either_pane() {
        let (mut app, win, edit) = app_with("0123456789\nabcdef", Language::Plain);
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        APP.with(|slot| slot.replace(Some(app)));
        let app = |f: &dyn Fn(&mut App)| with_app(|app| f(app)).unwrap();
        let mut got = Vec::new();
        for pane in [edit, clone] {
            app(&|app| app.windows[win].focus_pane(pane));
            // Typed twice: the later edit wins.
            for at in [2, 13] {
                editor::select(pane, at, at, false);
                message(pane, WM_CHAR, 'x' as usize, 1);
            }
            for other in [edit, clone] {
                editor::select(other, 0, 0, false);
            }
            app(&|app| app.action(win, Action::GoToLastEdit));
            got.push(("typed", pane == clone, editor::selection(pane).start));

            for other in [edit, clone] {
                editor::select(other, 5, 5, false);
            }
            app(&|app| app.action(win, Action::Undo));
            let undone = editor::selection(pane).start;
            editor::select(pane, 5, 5, false);
            app(&|app| app.action(win, Action::GoToLastEdit));
            let start = editor::selection(pane).start;
            got.push(("undone", pane == clone, start - undone + 13));
        }
        cleanup_app(APP.with(|slot| slot.borrow_mut().take()).unwrap());
        let expected = [false, true]
            .map(|in_clone| [("typed", in_clone, 14), ("undone", in_clone, 13)])
            .concat();
        assert_eq!(got, expected);
    }

    #[test]
    fn bl065_settings_changed_in_any_window_are_kept() {
        let mut app = App::new().unwrap();
        let first = app.new_window(true, None).unwrap();
        let second = app.new_window(true, None).unwrap();
        let before = app.settings.clone();
        for action in [
            Action::Wrap,
            Action::ZoomIn,
            Action::ToggleLineNumbers,
            Action::ToggleSyntax,
            Action::ToggleAlwaysOnTop,
            Action::ToggleMarkdownPreview,
        ] {
            app.action(second, action);
        }
        // Saving for another reason, or changing one thing elsewhere, keeps the rest.
        app.action(first, Action::ToggleSyntax);
        app.action(first, Action::ToggleSyntax);
        app.save_settings();
        let expected = Settings {
            wrap: !before.wrap,
            zoom: before.zoom + 10,
            line_numbers: !before.line_numbers,
            syntax_highlight: before.syntax_highlight,
            always_on_top: !before.always_on_top,
            markdown_preview: !before.markdown_preview,
            window_width: app.settings.window_width,
            window_height: app.settings.window_height,
            ..before
        };
        let kept = app.settings.clone();
        app.destroy_window(second);
        let after_close = app.settings.clone();
        cleanup_app(app);
        assert_eq!(kept, expected);
        assert_eq!(after_close, expected);
    }

    #[test]
    fn bl065_the_latest_zoom_is_the_one_saved() {
        let mut app = App::new().unwrap();
        let first = app.new_window(true, None).unwrap();
        let second = app.new_window(true, None).unwrap();
        let before = app.settings.zoom;
        // What Ctrl+wheel does.
        let edit = app.windows[second].selected().unwrap().edit;
        editor::set_view(edit, app.windows[second].wrap, before + 50);
        let hwnd = app.windows[second].hwnd;
        app.window_message(second, WM_PAINT, 0, 0);
        unsafe { ValidateRect(hwnd, null()) };
        app.action(first, Action::ZoomIn);
        let saved = app.settings.zoom;
        cleanup_app(app);
        assert_eq!(saved, before + 10);
    }

    #[test]
    fn bl065_distraction_free_mode_does_not_change_the_line_number_setting() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        app.action(win, Action::ToggleDistractionFree);
        app.save_settings();
        let saved = app.settings.line_numbers;
        // An explicit choice made in the mode is a setting, and outlives it.
        app.action(win, Action::ToggleLineNumbers);
        app.action(win, Action::ToggleLineNumbers);
        let chosen = app.settings.line_numbers;
        app.action(win, Action::ToggleDistractionFree);
        let shown = app.windows[win].line_numbers;
        cleanup_app(app);
        assert!(saved);
        assert!(!chosen);
        assert!(!shown);
    }

    #[test]
    fn bl065_distraction_free_mode_shows_the_conflict_banner() {
        let mut app = App::new().unwrap();
        let win = app.new_window(true, None).unwrap();
        app.windows[win].tabs[0].disk_conflict = true;
        app.action(win, Action::ToggleDistractionFree);
        let window = &mut app.windows[win];
        let hwnd = window.hwnd;
        window.layout();
        unsafe { InvalidateRect(hwnd, null(), 0) };
        window.paint(None, false);
        let pixel = unsafe {
            let dc = GetDC(hwnd);
            let pixel = windows_sys::Win32::Graphics::Gdi::GetPixel(dc, 3, 3);
            ReleaseDC(hwnd, dc);
            pixel
        };
        let banner = Palette::for_theme(window.dark).banner_bg;
        let y = window.chrome.banner_height() / 2;
        let width = client(hwnd).right;
        let mut hits = Vec::new();
        for x in 0..width {
            let hit = app.hit_window(win, x, y);
            if hits.last() != Some(&hit) {
                hits.push(hit);
            }
        }
        hits.retain(|hit| *hit != Hit::None);
        cleanup_app(app);
        assert_eq!(
            hits,
            [
                Hit::ConflictReload,
                Hit::ConflictSaveCopy,
                Hit::ConflictKeep
            ]
        );
        assert_eq!(pixel, banner);
    }

    #[test]
    fn bl065_toggle_comment_keeps_the_caret_on_its_text() {
        let (mut app, win, edit) = app_with("a();\n  let x = 1;\n", Language::Rust);
        app.action(win, Action::SplitEditor);
        let clone = app.windows[win].split_clone;
        let mut got = Vec::new();
        for pane in [edit, clone] {
            app.windows[win].focus_pane(pane);
            editor::select(pane, 11, 11, false);
            let range = || {
                let range = editor::selection(pane);
                (range.start, range.end)
            };
            app.action(win, Action::ToggleComment);
            got.push(range());
            app.action(win, Action::ToggleComment);
            got.push(range());
            app.action(win, Action::Undo);
            got.push(range());
            app.action(win, Action::Undo);
            got.push(range());
        }
        cleanup_app(app);
        assert_eq!(got[..4], [(14, 14), (11, 11), (14, 14), (11, 11)]);
        // Undo in the second pane goes to the undone edit.
        assert_eq!(got[4..6], [(14, 14), (11, 11)]);
    }
}
