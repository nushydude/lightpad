use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    ffi::OsString,
    io,
    mem::{size_of, zeroed},
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::Duration,
};

use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
    System::{
        DataExchange::{
            COPYDATASTRUCT, CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        },
        LibraryLoader::*,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        },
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
    chrome::{self, Banner, Chrome, Gutter, Hit, Palette, ParseState, TopMenu},
    document::{self, FileFormat, Language, LargeFile, Opened, PAGE_BYTES, Page, Stamp},
    edit_ops,
    editor::{self, message, wide},
    format::{self, Diagnostic, FormatOptions, Indent},
    highlight::{self, HighlightSpan},
    markdown_preview::{self, RenderOptions, Rendered},
    multi_cursor::Outcome,
    search::{self, CompiledQuery, SearchOptions, TextMatch},
    session::{self, SavedStamp, SavedTab, SavedWindow, Session},
    settings::{Settings, ThemeMode},
    shell_assoc::{self, RegistrationState},
    update::{self, UpdateChannel, UpdateInfo},
};

const WORK_READY: u32 = WM_APP + 1;
const VALIDATE_TIMER: usize = 1;
const PROGRESS_TIMER: usize = 2;
const AUTOSAVE_TIMER: usize = 3;
const SEARCH_TIMER: usize = 4;
const VALIDATE_DEBOUNCE_MS: u32 = 250;
const PROGRESS_REFRESH_MS: u32 = 120;
const AUTOSAVE_DEBOUNCE_MS: u32 = 5_000;
const SEARCH_DEBOUNCE_MS: u32 = 80;
const SINGLE_INSTANCE_MUTEX: *const u16 = w!("Local\\Lightpad.SingleInstance");
const NOTIFY_CLASS_NAME: *const u16 = w!("Lightpad.Notify");
const NOTIFY_WINDOW_TITLE: *const u16 = w!("Lightpad.SingleInstance");
const IPC_ACTIVATE_MAGIC: usize = 0x4C50_4143; // "LPAC"

struct SingleInstanceGuard(HANDLE);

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
        let waited = unsafe { WaitForSingleObject(mutex, 5_000) };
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
const QUERY_EDIT: u32 = 712;
const REPLACE_EDIT: u32 = 713;
const MAX_SEARCH_ALL_HITS: usize = 2_000;
const SS_CENTERIMAGE: u32 = 0x0200;
const MOVE_FIRST: u32 = 1000;
const TAB_FIRST: u32 = 3000;
const LANGUAGE_AUTO: u32 = 4999;
const LANGUAGE_FIRST: u32 = 5000;
const RECENT_FIRST: u32 = 6000;
const RECENT_CLEAR: u32 = 6099;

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
#[derive(Clone, Copy)]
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
    SelectAll,
    DuplicateLine,
    MoveLineUp,
    MoveLineDown,
    ToggleComment,
    SortLinesAsc,
    SortLinesDesc,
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
    ToggleRegex,
    ToggleMultiline,
    GoTo,
    Format,
    MinifyJson,
    IndentSpaces2,
    IndentSpaces4,
    IndentTabs,
    FormatOnSave,
    Wrap,
    ToggleLineNumbers,
    ToggleSyntax,
    ToggleAlwaysOnTop,
    ThemeSystem,
    ThemeLight,
    ThemeDark,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    NextPage,
    PrevPage,
    CheckUpdates,
    InstallUpdate,
    ChannelStable,
    ChannelPreview,
    About,
    Reload,
    RegisterFileTypes,
    OpenDefaultApps,
    ToggleContextMenu,
    UnregisterFileTypes,
    AddNextOccurrence,
    SkipOccurrence,
    SelectAllOccurrences,
    RemoveLastCursor,
    ToggleMarkdownPreview,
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
        Self::SelectAll,
        Self::DuplicateLine,
        Self::MoveLineUp,
        Self::MoveLineDown,
        Self::ToggleComment,
        Self::SortLinesAsc,
        Self::SortLinesDesc,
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
        Self::ToggleRegex,
        Self::ToggleMultiline,
        Self::GoTo,
        Self::Format,
        Self::MinifyJson,
        Self::IndentSpaces2,
        Self::IndentSpaces4,
        Self::IndentTabs,
        Self::FormatOnSave,
        Self::Wrap,
        Self::ToggleLineNumbers,
        Self::ToggleSyntax,
        Self::ToggleAlwaysOnTop,
        Self::ThemeSystem,
        Self::ThemeLight,
        Self::ThemeDark,
        Self::ZoomIn,
        Self::ZoomOut,
        Self::ZoomReset,
        Self::NextPage,
        Self::PrevPage,
        Self::CheckUpdates,
        Self::InstallUpdate,
        Self::ChannelStable,
        Self::ChannelPreview,
        Self::About,
        Self::Reload,
        Self::RegisterFileTypes,
        Self::OpenDefaultApps,
        Self::ToggleContextMenu,
        Self::UnregisterFileTypes,
        Self::AddNextOccurrence,
        Self::SkipOccurrence,
        Self::SelectAllOccurrences,
        Self::RemoveLastCursor,
        Self::ToggleMarkdownPreview,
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
}

#[derive(Clone, Copy)]
enum MatchTarget {
    Edit { start: i32, end: i32 },
    Large { offset: u64 },
}

#[derive(Clone)]
struct SearchHit {
    tab_id: u64,
    target: MatchTarget,
}

#[derive(Clone)]
struct SearchResults {
    query: String,
    options: SearchOptions,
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
    use_regex: bool,
    multiline: bool,
    anchor: Option<i32>,
    results: Option<SearchResults>,
}

struct OpenBatch {
    label: String,
    done: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ValidationState {
    #[default]
    Idle,
    Valid,
    Error(Diagnostic),
}

struct Tab {
    id: u64,
    edit: HWND,
    path: Option<PathBuf>,
    label: String,
    format: FileFormat,
    language: Language,
    language_locked: bool,
    mode: Mode,
    reload_token: u64,
    formatting: bool,
    validation_seq: u64,
    validation: ValidationState,
    draft_id: Option<String>,
    draft_seq: u64,
    saved_draft_seq: u64,
    disk_conflict: bool,
    search: TabSearchState,
}

impl Tab {
    fn viewing(&self) -> bool {
        matches!(self.mode, Mode::View { .. })
    }

    fn dirty(&self) -> bool {
        if self.viewing() {
            return false;
        }
        if self.path.is_none() && editor::length(self.edit) == 0 {
            return false;
        }
        editor::dirty(self.edit)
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
            Mode::Edit { .. } => 0,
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
    },
    View {
        file: LargeFile,
        page: Page,
    },
}

enum Job {
    Opened {
        window: u64,
        path: PathBuf,
        data: io::Result<Loaded>,
        replace: Option<(u64, u64)>,
    },
    Searched {
        tab: u64,
        file: LargeFile,
        result: io::Result<Option<(u64, usize)>>,
        query: String,
        options: SearchOptions,
    },
    SearchedAll {
        tab: u64,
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
    regex: HWND,
    multiline: HWND,
    panel_hint: HWND,
    find: HWND,
    find_all: HWND,
    replace: HWND,
    all: HWND,
    hide: HWND,
    results_header: HWND,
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
            regex: checkbox(w!(".*"), REGEX_BUTTON),
            multiline: checkbox(w!("Multi"), MULTILINE_BUTTON),
            panel_hint: create(w!("STATIC"), w!(""), SS_CENTERIMAGE, 0, 0),
            find: button(w!("Find next"), FIND_BUTTON),
            find_all: button(w!("Find all"), FIND_ALL_BUTTON),
            replace: button(w!("Replace"), REPLACE_BUTTON),
            all: button(w!("Replace all"), REPLACE_ALL_BUTTON),
            hide: button(w!("×"), HIDE_PANEL),
            results_header: create(w!("STATIC"), w!(""), SS_CENTERIMAGE, 0, 0),
            results_close: button(w!("×"), HIDE_RESULTS_BUTTON),
            results_list: listbox,
        }
    }

    fn ui_handles(&self) -> [HWND; 14] {
        [
            self.query_label,
            self.replacement_label,
            self.clear_query,
            self.match_case,
            self.regex,
            self.multiline,
            self.panel_hint,
            self.find,
            self.find_all,
            self.replace,
            self.all,
            self.hide,
            self.results_header,
            self.results_close,
        ]
    }

    fn mono_handles(&self) -> [HWND; 3] {
        [self.query, self.replacement, self.results_list]
    }

    fn panel_handles(&self) -> [HWND; 14] {
        [
            self.query_label,
            self.replacement_label,
            self.query,
            self.replacement,
            self.clear_query,
            self.match_case,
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
    closed_tabs: Vec<ClosedTab>,
    controls: Controls,
    cross_tab_results: Option<SearchResults>,
    loaded_search_tab: Option<u64>,
    syncing_search_ui: bool,
    notice: String,
    pending: usize,
    open_batch: Option<OpenBatch>,
    wrap: bool,
    line_numbers: bool,
    syntax_highlight: bool,
    always_on_top: bool,
    gutter_width: i32,
    zoom: usize,
    hover: Hit,
    open_menu: Option<TopMenu>,
    tracking_mouse: bool,
    drag: Option<(usize, POINT)>,
    /// Read-only RichEdit showing the rendered Markdown beside the editor.
    preview: HWND,
    preview_font: HFONT,
    /// User toggle (Ctrl+K V); the pane only shows for Markdown tabs.
    markdown_preview: bool,
    preview_shown: bool,
    /// Client x of the divider between the editor and the preview.
    preview_split: i32,
    preview_ratio: f32,
    dragging_split: bool,
    preview_width_twips: i32,
    preview_divider_rect: RECT,
    preview_tab: Option<u64>,
    preview_source: String,
    preview_rendered: Rendered,
    /// Ctrl+K was pressed and the next key completes a chord.
    chord_pending: bool,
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

    fn selected_mut(&mut self) -> Option<&mut Tab> {
        self.tabs.get_mut(self.active)
    }

    fn panel(&self) -> Panel {
        self.selected().map_or(Panel::Hidden, |t| t.search.panel)
    }

    fn match_case(&self) -> bool {
        self.selected().is_some_and(|t| t.search.match_case)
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
        let (active_id, panel, query, replacement, match_case, use_regex, multiline) = self
            .selected()
            .map(|t| {
                (
                    Some(t.id),
                    t.search.panel,
                    t.search.query.clone(),
                    t.search.replacement.clone(),
                    t.search.match_case,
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

    fn has_banner(&self) -> bool {
        self.pending > 0
            || self
                .selected()
                .is_some_and(|t| t.disk_conflict || t.viewing())
    }

    fn banner_height(&self) -> i32 {
        if self.has_banner() {
            self.chrome.banner_height()
        } else {
            0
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
        let Some(tab) = self.selected() else {
            return 0;
        };
        if tab.viewing() {
            return 0;
        }
        let vis_lines = message(tab.edit, EM_GETLINECOUNT, 0, 0).max(1) as i32;
        self.chrome.gutter_width(vis_lines)
    }

    fn apply_theme(&mut self, dark: bool) {
        self.dark = dark;
        let p = Palette::for_theme(dark);
        let new_paper = unsafe { CreateSolidBrush(p.paper) };
        let new_input = unsafe { CreateSolidBrush(p.input_bg) };
        unsafe {
            DeleteObject(std::mem::replace(&mut self.paper_brush, new_paper));
            DeleteObject(std::mem::replace(&mut self.input_brush, new_input));
            let dark_flag: u32 = u32::from(dark);
            DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark_flag as *const _ as _,
                size_of::<u32>() as u32,
            );
            let caption = p.bar;
            DwmSetWindowAttribute(
                self.hwnd,
                DWMWA_CAPTION_COLOR,
                &caption as *const _ as _,
                size_of::<u32>() as u32,
            );
        }
        for control in self.controls.ui_handles() {
            editor::set_control_dark_theme(control, dark);
        }
        for control in self.controls.mono_handles() {
            editor::set_control_dark_theme(control, dark);
        }
        for tab in &self.tabs {
            editor::set_background(tab.edit, p.paper, dark);
            highlight_tab_now(tab, self.syntax_highlight, dark);
        }
        editor::set_background(self.preview, p.paper, dark);
        self.update_preview(true);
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
        let client = client(self.hwnd);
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
        let case_w = if show_find_opts { s(38) } else { 0 };
        let case_x = regex_x - case_w - if show_find_opts { s(6) } else { 0 };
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
        let preview_on = self.preview_visible();
        self.preview_shown = preview_on;
        let content_w = (client.right - gutter_w).max(1);
        let divider_w = s(5);
        let edit_w = if preview_on {
            let usable_w = (content_w - divider_w).max(2);
            let min_pane = s(120).min(usable_w / 2);
            ((usable_w as f32 * self.preview_ratio).round() as i32)
                .clamp(min_pane, usable_w - min_pane)
        } else {
            content_w
        };
        if preview_on {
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
        if let Some(tab) = self.selected() {
            place(tab.edit, gutter_w, editor_top, edit_w, editor_h, true);
            let pad_h = if gutter_w > 0 { s(12) } else { s(18) };
            editor::set_padding(tab.edit, pad_h, s(14), s(10));
        }
        let preview_x = gutter_w + edit_w + divider_w;
        place(
            self.preview,
            preview_x,
            editor_top,
            (client.right - preview_x).max(1),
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
            (client.right - s(56)).max(1),
            hdr_h,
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
                let pos = anchor.clamp(0, editor::length(tab.edit));
                editor::select(tab.edit, pos, pos, false);
            }
        }
        self.notice.clear();
        if self.active_results().is_some() {
            self.clear_active_results();
        } else {
            refresh(self.hwnd);
        }
    }

    fn activate(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.cancel_live_search();
        self.save_active_search_ui();
        if self.active != index {
            if let Some(old) = self.selected() {
                unsafe { ShowWindow(old.edit, SW_HIDE) };
            }
        }
        self.active = index;
        self.notice.clear();
        self.sync_panel_for_mode();
        self.load_active_search_ui();
        self.layout();
        self.update_preview(false);
        self.focus_editor();
        self.update_title();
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

    fn focus_editor(&self) {
        if let Some(tab) = self.selected() {
            unsafe { SetFocus(tab.edit) };
        }
    }

    fn preview_visible(&self) -> bool {
        self.markdown_preview
            && !self.preview.is_null()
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

    /// Shows or hides the Markdown preview and re-renders it when the source or width changed.
    fn update_preview(&mut self, force: bool) {
        let visible = self.preview_visible();
        if visible != self.preview_shown {
            self.layout();
        }
        if !visible {
            return;
        }
        let Some((edit, id)) = self.selected().map(|tab| (tab.edit, tab.id)) else {
            return;
        };
        let text = editor::text(edit);
        let content_twips = self.preview_content_twips();
        let width_changed = (content_twips - self.preview_width_twips).abs() >= 180;
        if !force && !width_changed && self.preview_tab == Some(id) && self.preview_source == text {
            return;
        }
        let opts = RenderOptions {
            dark: self.dark,
            content_twips,
            base_half_pts: 22,
        };
        let rendered = if text.len() > markdown_preview::MAX_PREVIEW_BYTES {
            Rendered::notice(
                "This document is larger than 2 MiB, so the live preview is paused.",
                opts,
            )
        } else {
            markdown_preview::render(&text, opts)
        };
        editor::render_preview(self.preview, &rendered);
        self.preview_tab = Some(id);
        self.preview_source = text;
        self.preview_rendered = rendered;
        self.preview_width_twips = content_twips;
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
        if tab.viewing() {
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

    fn paint(&mut self, update_label: Option<&str>, updating: bool) {
        if let Some(tab) = self.selected() {
            if let Some(actual_zoom) = editor::zoom(tab.edit) {
                if (25..=500).contains(&actual_zoom) {
                    self.zoom = actual_zoom;
                }
            }
        }
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .map(|tab| crate::chrome::Tab {
                label: &tab.label,
                dirty: tab.dirty(),
                language: tab.language,
            })
            .collect();
        let mut status = self.notice.clone();
        let mut status_is_error = false;
        let mut detail = String::new();
        let mut language_label = "Plain Text";
        let mut can_format = false;
        let (_, parse_text, parse_is_err) = self.current_parse_state();

        if let Some(tab) = self.selected() {
            language_label = tab.language.label();
            can_format = !tab.viewing() && tab.language.can_format();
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
                        let (line, column) = editor::caret(tab.edit, self.wrap);
                        let range = editor::selection(tab.edit);
                        let base = if range.end > range.start {
                            format!(
                                "Ln {line}, Col {column}  ·  {} selected",
                                range.end - range.start
                            )
                        } else {
                            format!("Ln {line}, Col {column}")
                        };
                        let cursors = editor::cursor_count(tab.edit);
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
                    Mode::View { file: None, .. } => "Searching file…".into(),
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
            let tab_mem = byte_size(tab.memory_bytes());
            let ram_label = match process_memory_bytes() {
                Some(app_mem) => format!("Tab {tab_mem} (App {})", byte_size(app_mem)),
                None => format!("Tab {tab_mem}"),
            };
            let auto_tag = if !tab.language_locked && tab.language != Language::Plain {
                " (Auto)"
            } else {
                ""
            };
            detail = format!(
                "{ram_label}  ·  {}{}  ·  {}  ·  {}  ·  {}%",
                tab.language.label(),
                auto_tag,
                tab.format.label(),
                tab.format.eol_label(),
                self.zoom,
            );
        }
        let (banner_label, banner_kind) = self.banner_data();
        let banner = match (&banner_label, banner_kind) {
            (Some(label), BannerKind::Progress(fraction)) => Banner::Progress { label, fraction },
            (
                Some(label),
                BannerKind::LargeFile {
                    can_prev,
                    can_next,
                    can_pretty,
                    pretty,
                    wrap,
                },
            ) => Banner::LargeFile {
                label,
                can_prev,
                can_next,
                can_pretty,
                pretty,
                wrap,
            },
            (Some(label), BannerKind::Conflict) => Banner::Conflict { label },
            _ => Banner::None,
        };
        let parse_state = match (parse_text.as_deref(), parse_is_err) {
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
            if let Some(tab) = self.selected().filter(|t| !t.viewing()) {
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
        self.chrome.paint(
            self.hwnd,
            &crate::chrome::View {
                tabs: &tabs,
                active: self.active,
                hover: self.hover,
                open_menu: self.open_menu,
                status: &status,
                status_is_error,
                detail: &detail,
                language_label,
                can_format,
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
            let selected_info = self.selected().map(|tab| {
                (
                    editor::selection(tab.edit).start,
                    editor::selected_text(tab.edit),
                )
            });
            if let (Some((sel_start, selected)), Some(tab)) = (selected_info, self.selected_mut()) {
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
    LargeFile {
        can_prev: bool,
        can_next: bool,
        can_pretty: bool,
        pretty: bool,
        wrap: bool,
    },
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
    ShowMenu {
        window_id: u64,
        hwnd: HWND,
        point: POINT,
        menu: Popup,
    },
    ConfirmUpdate {
        window_id: u64,
        hwnd: HWND,
        info: UpdateInfo,
    },
    InstallAfterSaves {
        window_id: u64,
        info: UpdateInfo,
    },
}

#[derive(Clone)]
enum AfterSave {
    None,
    CloseTab { window_id: u64, tab_id: u64 },
    CloseWindow { window_id: u64 },
    InstallUpdate { window_id: u64, info: UpdateInfo },
}

struct App {
    instance: HINSTANCE,
    notify_hwnd: HWND,
    instance_guard: Option<SingleInstanceGuard>,
    last_active_window: Option<u64>,
    windows: Vec<Window>,
    next_id: u64,
    main_thread: u32,
    send: Sender<Job>,
    receive: Receiver<Job>,
    format_options: FormatOptions,
    format_on_save: bool,
    update_channel: UpdateChannel,
    settings: Settings,
    session_dir: Option<PathBuf>,
    available_update: Option<UpdateInfo>,
    checking_update: bool,
    installing_update: bool,
    deferred: VecDeque<ModalTask>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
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

fn run_modal_task(task: ModalTask) {
    match task {
        ModalTask::Alert { hwnd, text } => alert(hwnd, &text),
        ModalTask::Info { hwnd, title, text } => {
            centered_message_box(hwnd, &text, &title, MB_OK | MB_ICONINFORMATION);
        }
        ModalTask::OpenDialog { window_id, hwnd } => {
            let paths = file_dialog(hwnd, false, None);
            with_app(|app| {
                if let Some(index) = app.index_by_id(window_id) {
                    app.open_paths(index, paths);
                }
            });
        }
        ModalTask::ShowMenu {
            window_id,
            hwnd,
            point,
            menu,
        } => {
            let result = menu.show(hwnd, point);
            drop(menu);
            with_app(|app| {
                if let Some(index) = app.index_by_id(window_id) {
                    app.windows[index].open_menu = None;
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
            let prep = with_app(|app| app.prepare_save(window_id, tab_id, save_as)).flatten();
            let saved = match prep {
                Some(SavePrep::Clean) => true,
                Some(SavePrep::Ready { path }) => {
                    with_app(|app| app.commit_save(window_id, tab_id, path)).unwrap_or(false)
                }
                Some(SavePrep::Prompt { hwnd, initial }) => {
                    if let Some(path) = file_dialog(hwnd, true, Some(&initial)).into_iter().next() {
                        with_app(|app| app.commit_save(window_id, tab_id, path)).unwrap_or(false)
                    } else {
                        false
                    }
                }
                None => false,
            };
            if saved {
                match then {
                    AfterSave::None => {}
                    AfterSave::CloseTab { window_id, tab_id } => {
                        with_app(|app| app.remove_tab_by_id(window_id, tab_id));
                    }
                    AfterSave::CloseWindow { window_id } => {
                        with_app(|app| {
                            app.deferred
                                .push_front(ModalTask::CloseWindowFlow { window_id });
                        });
                    }
                    AfterSave::InstallUpdate { window_id, info } => {
                        with_app(|app| {
                            app.deferred
                                .push_front(ModalTask::InstallAfterSaves { window_id, info });
                        });
                    }
                }
            }
        }
        ModalTask::CloseTabFlow { window_id, tab_id } => {
            let prompt = with_app(|app| {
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
            match confirm_save_prompt(hwnd, &label) {
                IDYES => {
                    with_app(|app| {
                        app.deferred.push_front(ModalTask::SaveFlow {
                            window_id,
                            tab_id,
                            save_as: false,
                            then: AfterSave::CloseTab { window_id, tab_id },
                        });
                    });
                }
                IDNO => {
                    with_app(|app| app.remove_tab_by_id(window_id, tab_id));
                }
                _ => {}
            }
        }
        ModalTask::CloseWindowFlow { window_id } => {
            let next_dirty = with_app(|app| {
                let win_idx = app.index_by_id(window_id)?;
                if let Some(tab_idx) = app.windows[win_idx].tabs.iter().position(Tab::dirty) {
                    app.windows[win_idx].activate(tab_idx);
                    let tab = &app.windows[win_idx].tabs[tab_idx];
                    Some((app.windows[win_idx].hwnd, tab.id, tab.label.clone()))
                } else {
                    app.destroy_window(win_idx);
                    None
                }
            })
            .flatten();
            let Some((hwnd, tab_id, label)) = next_dirty else {
                return;
            };
            match confirm_save_prompt(hwnd, &label) {
                IDYES => {
                    with_app(|app| {
                        app.deferred.push_front(ModalTask::SaveFlow {
                            window_id,
                            tab_id,
                            save_as: false,
                            then: AfterSave::CloseWindow { window_id },
                        });
                    });
                }
                IDNO => {
                    with_app(|app| {
                        if let Some(win_idx) = app.index_by_id(window_id) {
                            if let Some(tab) =
                                app.windows[win_idx].tabs.iter().find(|t| t.id == tab_id)
                            {
                                message(tab.edit, EM_SETMODIFY, 0, 0);
                            }
                            app.deferred
                                .push_front(ModalTask::CloseWindowFlow { window_id });
                        }
                    });
                }
                _ => {}
            }
        }
        ModalTask::ConfirmUpdate {
            window_id,
            hwnd,
            info,
        } => {
            let dark = with_app(|app| {
                app.index_by_id(window_id)
                    .is_some_and(|i| app.windows[i].dark)
            })
            .unwrap_or(false);
            if show_update_dialog(hwnd, &info, dark) {
                with_app(|app| {
                    app.deferred
                        .push_front(ModalTask::InstallAfterSaves { window_id, info });
                });
            }
        }
        ModalTask::InstallAfterSaves { window_id, info } => {
            let next_dirty = with_app(|app| {
                if app.settings.restore_session {
                    app.snapshot_session(true);
                    app.save_settings();
                    app.start_update_install(window_id, info.clone());
                    return None;
                }
                for win_idx in 0..app.windows.len() {
                    if let Some(tab_idx) = app.windows[win_idx].tabs.iter().position(Tab::dirty) {
                        app.windows[win_idx].activate(tab_idx);
                        let w = &app.windows[win_idx];
                        let tab = &w.tabs[tab_idx];
                        return Some((w.id, w.hwnd, tab.id, tab.label.clone()));
                    }
                }
                app.start_update_install(window_id, info.clone());
                None
            })
            .flatten();
            let Some((dirty_win_id, hwnd, tab_id, label)) = next_dirty else {
                return;
            };
            match confirm_save_prompt(hwnd, &label) {
                IDYES => {
                    with_app(|app| {
                        app.deferred.push_front(ModalTask::SaveFlow {
                            window_id: dirty_win_id,
                            tab_id,
                            save_as: false,
                            then: AfterSave::InstallUpdate { window_id, info },
                        });
                    });
                }
                IDNO => {
                    with_app(|app| {
                        if let Some(win_idx) = app.index_by_id(dirty_win_id) {
                            if let Some(tab) =
                                app.windows[win_idx].tabs.iter().find(|t| t.id == tab_id)
                            {
                                message(tab.edit, EM_SETMODIFY, 0, 0);
                            }
                            app.deferred
                                .push_front(ModalTask::InstallAfterSaves { window_id, info });
                        }
                    });
                }
                _ => {}
            }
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

enum SavePrep {
    Clean,
    Ready { path: PathBuf },
    Prompt { hwnd: HWND, initial: String },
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

    unsafe {
        let dark_flag = u32::from(dark);
        DwmSetWindowAttribute(
            dlg,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_flag as *const _ as _,
            size_of::<u32>() as u32,
        );
        let caption = palette.bar;
        DwmSetWindowAttribute(
            dlg,
            DWMWA_CAPTION_COLOR,
            &caption as *const _ as _,
            size_of::<u32>() as u32,
        );
    }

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

fn load(path: &Path) -> io::Result<Loaded> {
    load_with_progress(path, || false, |_, _| {})
}

fn load_with_progress(
    path: &Path,
    cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(u64, u64),
) -> io::Result<Loaded> {
    match document::open_with_progress(path, &cancelled, on_progress)? {
        Opened::Text {
            text,
            format,
            stamp,
        } => Ok(Loaded::Text {
            text,
            format,
            stamp,
        }),
        Opened::Large(mut file) => {
            if cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Open cancelled"));
            }
            let page = file.page(0)?;
            Ok(Loaded::View { file, page })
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
        Ok(Self {
            instance,
            notify_hwnd,
            instance_guard: None,
            last_active_window: None,
            windows: Vec::new(),
            next_id: 1,
            main_thread,
            send,
            receive,
            format_options,
            format_on_save,
            update_channel,
            settings,
            session_dir,
            available_update: None,
            checking_update: false,
            installing_update: false,
            deferred: VecDeque::new(),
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

    fn save_settings(&mut self) {
        self.settings.indent = self.format_options.indent.into();
        self.settings.format_on_save = self.format_on_save;
        self.settings.update_channel = self.update_channel.into();
        if let Some(win) = self.windows.first() {
            self.settings.wrap = win.wrap;
            self.settings.zoom = win.zoom;
            self.settings.line_numbers = win.line_numbers;
            self.settings.syntax_highlight = win.syntax_highlight;
            self.settings.always_on_top = win.always_on_top;
            self.settings.markdown_preview = win.markdown_preview;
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

    fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.settings.theme = mode;
        let dark = mode.is_dark();
        for win in &mut self.windows {
            if win.dark != dark {
                win.apply_theme(dark);
            }
        }
        self.save_settings();
    }

    fn refresh_system_theme(&mut self) {
        if self.settings.theme != ThemeMode::System {
            return;
        }
        let dark = ThemeMode::System.is_dark();
        for win in &mut self.windows {
            if win.dark != dark {
                win.apply_theme(dark);
            }
        }
    }

    fn schedule_autosave(&self, index: usize) {
        if !self.settings.restore_session || self.session_dir.is_none() {
            return;
        }
        if let Some(win) = self.windows.get(index) {
            unsafe { SetTimer(win.hwnd, AUTOSAVE_TIMER, AUTOSAVE_DEBOUNCE_MS, None) };
        }
    }

    fn snapshot_session(&mut self, force_write_drafts: bool) {
        if !self.settings.restore_session {
            return;
        }
        let Some(base_dir) = self.session_dir.clone() else {
            return;
        };
        let mut windows_out = Vec::with_capacity(self.windows.len());
        for win in &mut self.windows {
            let multi = win.tabs.len() > 1;
            let mut tabs_out = Vec::with_capacity(win.tabs.len());
            let mut active_out = 0usize;
            for (orig_idx, tab) in win.tabs.iter_mut().enumerate() {
                let is_active = orig_idx == win.active;
                let is_empty_untitled = !tab.viewing()
                    && tab.path.is_none()
                    && !tab.dirty()
                    && editor::length(tab.edit) == 0;
                if multi && is_empty_untitled && !is_active {
                    if let Some(old_id) = tab.draft_id.take() {
                        session::delete_draft(&base_dir, &old_id);
                    }
                    continue;
                }
                if is_active {
                    active_out = tabs_out.len();
                }
                let path_str = tab.path.as_ref().map(|p| p.to_string_lossy().into_owned());
                match &tab.mode {
                    Mode::View { start, pretty, .. } => {
                        let start = *start;
                        let pretty = *pretty;
                        if let Some(old_id) = tab.draft_id.take() {
                            session::delete_draft(&base_dir, &old_id);
                        }
                        if path_str.is_some() {
                            tabs_out.push(SavedTab {
                                draft_id: None,
                                path: path_str,
                                label: tab.label.clone(),
                                language: tab.language,
                                language_locked: tab.language_locked,
                                format: tab.format,
                                dirty: false,
                                caret_start: 0,
                                caret_end: 0,
                                stamp: None,
                                large_offset: Some(start),
                                large_pretty: pretty,
                            });
                        }
                    }
                    Mode::Edit { stamp } => {
                        let is_dirty = tab.dirty();
                        let text_len = editor::length(tab.edit);
                        let needs_draft = is_dirty || (tab.path.is_none() && text_len > 0);
                        let sel = editor::selection(tab.edit);
                        let saved_stamp = stamp.as_ref().map(SavedStamp::from);
                        if needs_draft {
                            if tab.draft_id.is_none() {
                                tab.draft_id = Some(session::new_draft_id(tab.id));
                            }
                            if force_write_drafts || tab.saved_draft_seq != tab.draft_seq {
                                if let Some(ref draft_id) = tab.draft_id {
                                    let body = editor::text(tab.edit);
                                    if session::write_draft(&base_dir, draft_id, &body).is_ok() {
                                        tab.saved_draft_seq = tab.draft_seq;
                                    }
                                }
                            }
                        } else if let Some(old_id) = tab.draft_id.take() {
                            session::delete_draft(&base_dir, &old_id);
                        }
                        tabs_out.push(SavedTab {
                            draft_id: tab.draft_id.clone(),
                            path: path_str,
                            label: tab.label.clone(),
                            language: tab.language,
                            language_locked: tab.language_locked,
                            format: tab.format,
                            dirty: needs_draft,
                            caret_start: sel.start,
                            caret_end: sel.end,
                            stamp: saved_stamp,
                            large_offset: None,
                            large_pretty: false,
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
        let session = Session {
            version: session::SESSION_VERSION,
            windows: windows_out,
        };
        let _ = session::save_session(&base_dir, &session);
    }

    fn restore_session(&mut self, cli_paths: Vec<PathBuf>) -> Option<usize> {
        let base_dir = self.session_dir.clone();
        let saved = if self.settings.restore_session {
            base_dir.as_deref().and_then(session::load_session)
        } else {
            None
        };
        let mut restored_tabs = 0usize;
        let mut restored_drafts = 0usize;
        let mut missing_files = 0usize;

        if let Some(session) = saved {
            for saved_win in session.windows {
                if saved_win.tabs.is_empty() {
                    continue;
                }
                let Some(win_idx) = self.new_window(false, None) else {
                    continue;
                };
                let mut active_target = 0usize;
                let indent = self.format_options.indent;
                let syntax_highlight = self.windows[win_idx].syntax_highlight;
                let dark = self.windows[win_idx].dark;

                for (saved_i, saved_tab) in saved_win.tabs.into_iter().enumerate() {
                    let was_active = saved_i == saved_win.active;
                    let added = match saved_tab.path.as_deref() {
                        None => {
                            if let Some(ref draft_id) = saved_tab.draft_id {
                                let draft_text = base_dir
                                    .as_deref()
                                    .and_then(|dir| session::read_draft(dir, draft_id).ok());
                                if let Some(text) = draft_text {
                                    if self.new_tab(win_idx, None) {
                                        if let Some(tab) = self.windows[win_idx].selected_mut() {
                                            tab.label = saved_tab.label;
                                            tab.language = saved_tab.language;
                                            tab.language_locked = saved_tab.language_locked;
                                            tab.format = saved_tab.format;
                                            tab.draft_id = saved_tab.draft_id;
                                            tab.draft_seq = 1;
                                            tab.saved_draft_seq = 1;
                                            editor::load(tab.edit, &text, false);
                                            tab.refresh_untitled_label();
                                            if saved_tab.dirty || !text.is_empty() {
                                                message(tab.edit, EM_SETMODIFY, 1, 0);
                                            }
                                            highlight_tab_now(tab, syntax_highlight, dark);
                                            let max = editor::length(tab.edit);
                                            editor::select(
                                                tab.edit,
                                                saved_tab.caret_start.clamp(0, max),
                                                saved_tab.caret_end.clamp(0, max),
                                                true,
                                            );
                                        }
                                        restored_tabs += 1;
                                        restored_drafts += 1;
                                        true
                                    } else {
                                        false
                                    }
                                } else {
                                    false
                                }
                            } else if !saved_tab.dirty {
                                self.new_tab(win_idx, None)
                            } else {
                                false
                            }
                        }
                        Some(path_str) if saved_tab.large_offset.is_some() => {
                            let path = PathBuf::from(path_str);
                            match load(&path) {
                                Ok(loaded) => {
                                    let ok = self.new_tab(win_idx, Some((path, loaded)));
                                    if ok {
                                        if let Some(tab) = self.windows[win_idx].selected_mut() {
                                            if saved_tab.language_locked {
                                                tab.language = saved_tab.language;
                                                tab.language_locked = true;
                                            }
                                            if let Mode::View { pretty, .. } = &mut tab.mode {
                                                *pretty = saved_tab.large_pretty;
                                            }
                                            let _ = show_page(
                                                tab,
                                                saved_tab.large_offset.unwrap_or(0),
                                                PageMove::Jump,
                                                indent,
                                                syntax_highlight,
                                                dark,
                                            );
                                        }
                                        restored_tabs += 1;
                                    }
                                    ok
                                }
                                Err(_) => {
                                    missing_files += 1;
                                    false
                                }
                            }
                        }
                        Some(path_str) if saved_tab.dirty && saved_tab.draft_id.is_some() => {
                            let path = PathBuf::from(path_str);
                            let draft_text = saved_tab.draft_id.as_deref().and_then(|id| {
                                base_dir
                                    .as_deref()
                                    .and_then(|dir| session::read_draft(dir, id).ok())
                            });
                            if let Some(text) = draft_text {
                                let orig_stamp = saved_tab.stamp.as_ref().map(SavedStamp::to_stamp);
                                let disk_conflict = match (&orig_stamp, Stamp::read_path(&path)) {
                                    (Some(a), Ok(b)) => a != &b,
                                    (Some(_), Err(_)) | (None, Err(_)) => true,
                                    (None, Ok(_)) => false,
                                };
                                if self.new_tab(win_idx, None) {
                                    if let Some(tab) = self.windows[win_idx].selected_mut() {
                                        tab.path = Some(path);
                                        tab.label = saved_tab.label;
                                        tab.language = saved_tab.language;
                                        tab.language_locked = saved_tab.language_locked;
                                        tab.format = saved_tab.format;
                                        tab.mode = Mode::Edit { stamp: orig_stamp };
                                        tab.draft_id = saved_tab.draft_id;
                                        tab.draft_seq = 1;
                                        tab.saved_draft_seq = 1;
                                        tab.disk_conflict = disk_conflict;
                                        editor::load(tab.edit, &text, false);
                                        message(tab.edit, EM_SETMODIFY, 1, 0);
                                        highlight_tab_now(tab, syntax_highlight, dark);
                                        let max = editor::length(tab.edit);
                                        editor::select(
                                            tab.edit,
                                            saved_tab.caret_start.clamp(0, max),
                                            saved_tab.caret_end.clamp(0, max),
                                            true,
                                        );
                                    }
                                    restored_tabs += 1;
                                    restored_drafts += 1;
                                    true
                                } else {
                                    false
                                }
                            } else {
                                match load(&path) {
                                    Ok(loaded) => {
                                        let ok = self.new_tab(win_idx, Some((path, loaded)));
                                        if ok {
                                            if let Some(tab) = self.windows[win_idx].selected_mut()
                                            {
                                                if saved_tab.language_locked {
                                                    tab.language = saved_tab.language;
                                                    tab.language_locked = true;
                                                }
                                            }
                                            restored_tabs += 1;
                                        }
                                        ok
                                    }
                                    Err(_) => {
                                        missing_files += 1;
                                        false
                                    }
                                }
                            }
                        }
                        Some(path_str) => {
                            let path = PathBuf::from(path_str);
                            match load(&path) {
                                Ok(loaded) => {
                                    let ok = self.new_tab(win_idx, Some((path, loaded)));
                                    if ok {
                                        if let Some(tab) = self.windows[win_idx].selected_mut() {
                                            if saved_tab.language_locked {
                                                tab.language = saved_tab.language;
                                                tab.language_locked = true;
                                            }
                                            let max = editor::length(tab.edit);
                                            editor::select(
                                                tab.edit,
                                                saved_tab.caret_start.clamp(0, max),
                                                saved_tab.caret_end.clamp(0, max),
                                                true,
                                            );
                                        }
                                        restored_tabs += 1;
                                    }
                                    ok
                                }
                                Err(_) => {
                                    missing_files += 1;
                                    false
                                }
                            }
                        }
                    };
                    if added && was_active && !self.windows[win_idx].tabs.is_empty() {
                        active_target = self.windows[win_idx].tabs.len() - 1;
                    }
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

        if restored_tabs > 0 || missing_files > 0 {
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
            if missing_files > 0 {
                let file_word = if missing_files == 1 { "file" } else { "files" };
                parts.push(format!("{missing_files} missing {file_word} skipped"));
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
        let session_dir = self.session_dir.clone();
        let mut target = None;
        if let Some(tab) = window.selected_mut() {
            let Some(path) = tab.path.clone() else {
                tab.disk_conflict = false;
                window.layout();
                return;
            };
            tab.disk_conflict = false;
            if let Some(draft_id) = tab.draft_id.take() {
                if let Some(dir) = &session_dir {
                    session::delete_draft(dir, &draft_id);
                }
            }
            message(tab.edit, EM_SETMODIFY, 0, 0);
            tab.reload_token += 1;
            target = Some((path, (tab.id, tab.reload_token)));
        }
        window.layout();
        if let Some((path, tok)) = target {
            self.open_into(index, vec![path], Some(tok));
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

    fn find_open_path(&self, path: &Path) -> Option<(usize, usize)> {
        for (win_idx, window) in self.windows.iter().enumerate() {
            if let Some(tab_idx) = window
                .tabs
                .iter()
                .position(|tab| tab.path.as_ref().is_some_and(|old| paths_match(old, path)))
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
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let syntax_highlight = window.syntax_highlight;
        let dark = window.dark;
        let hwnd = window.hwnd;
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.viewing() {
            tab.validation = ValidationState::Idle;
            highlight_tab_now(tab, syntax_highlight, dark);
            window.update_preview(false);
            refresh(hwnd);
            return;
        }
        let text = editor::text(tab.edit);
        if !tab.language_locked {
            let detected = Language::detect_content(&text).unwrap_or(Language::Plain);
            if detected != tab.language {
                tab.language = detected;
            }
        }
        window.update_preview(false);
        let Some(tab) = window.selected_mut() else {
            return;
        };
        let should_validate = tab.language.can_validate() && !text.trim().is_empty();
        let should_highlight =
            syntax_highlight && tab.language != Language::Plain && !text.is_empty();
        if !should_validate && !should_highlight {
            tab.validation = ValidationState::Idle;
            editor::apply_highlights(tab.edit, &[], highlight::default_color(dark));
            refresh(hwnd);
            return;
        }
        tab.validation_seq += 1;
        let tab_id = tab.id;
        let seq = tab.validation_seq;
        let language = tab.language;
        let extension = tab.extension();
        let send = self.send.clone();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        refresh(hwnd);
        thread::spawn(move || {
            let result = should_validate
                .then(|| format::validate_document(language, extension.as_deref(), &text));
            let spans = if should_highlight {
                highlight::tokenize(language, &text, dark)
            } else {
                Vec::new()
            };
            if send
                .send(Job::Validated {
                    tab: tab_id,
                    seq,
                    language,
                    result,
                    spans,
                })
                .is_ok()
            {
                wake_ui(notify as HWND, ui);
            }
        });
    }

    fn jump_to_diagnostic(&mut self, index: usize) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let wrap = window.wrap;
        let Some(tab) = window.selected() else { return };
        let edit = tab.edit;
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
        let dark = self.settings.theme.is_dark();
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
        unsafe {
            DragAcceptFiles(hwnd, 1);
            let dark_flag = u32::from(dark);
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark_flag as *const _ as _,
                size_of::<u32>() as u32,
            );
            let caption = palette.bar;
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_CAPTION_COLOR,
                &caption as *const _ as _,
                size_of::<u32>() as u32,
            );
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
            closed_tabs: Vec::new(),
            controls,
            cross_tab_results: None,
            loaded_search_tab: None,
            syncing_search_ui: false,
            notice: String::new(),
            pending: 0,
            open_batch: None,
            wrap: self.settings.wrap,
            line_numbers: self.settings.line_numbers,
            syntax_highlight: self.settings.syntax_highlight,
            always_on_top: self.settings.always_on_top,
            gutter_width: 0,
            zoom: self.settings.zoom,
            hover: Hit::None,
            open_menu: None,
            tracking_mouse: false,
            drag: None,
            preview,
            preview_font,
            markdown_preview: self.settings.markdown_preview,
            preview_shown: false,
            preview_split: 0,
            preview_ratio: 0.5,
            dragging_split: false,
            preview_width_twips: 0,
            preview_divider_rect: RECT::default(),
            preview_tab: None,
            preview_source: String::new(),
            preview_rendered: Rendered::default(),
            chord_pending: false,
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
        let edit = editor::create(window.hwnd, self.instance, window.edit_font);
        if edit.is_null() {
            let hwnd = window.hwnd;
            self.push_alert(hwnd, "Lightpad couldn't create a text buffer.");
            return false;
        }
        let dark = window.dark;
        let palette = Palette::for_theme(dark);
        editor::set_background(edit, palette.paper, dark);
        editor::apply_highlights(edit, &[], highlight::default_color(dark));
        let mut tab = Tab {
            id,
            edit,
            path: None,
            label: "Untitled".into(),
            format: FileFormat::default(),
            language: Language::Plain,
            language_locked: false,
            mode: Mode::Edit { stamp: None },
            reload_token: 0,
            formatting: false,
            validation_seq: 0,
            validation: ValidationState::Idle,
            draft_id: None,
            draft_seq: 0,
            saved_draft_seq: 0,
            disk_conflict: false,
            search: TabSearchState::default(),
        };
        let opened_path = loaded.as_ref().map(|(p, _)| p.clone());
        let has_loaded = loaded.is_some();
        let mut auto_wrap = false;
        let indent = self.format_options.indent;
        if let Some((path, loaded)) = loaded {
            auto_wrap = fill_tab(&mut tab, path, loaded, indent);
        }
        if auto_wrap && !window.wrap {
            window.wrap = true;
            for existing in &window.tabs {
                editor::set_view(existing.edit, window.wrap, window.zoom);
            }
        }
        editor::set_view(edit, window.wrap, window.zoom);
        window.tabs.push(tab);
        window.activate(window.tabs.len() - 1);
        if let Some(path) = opened_path {
            self.settings.push_recent(&path);
            self.save_settings();
        }
        self.schedule_autosave(index);
        if has_loaded {
            self.run_validation_for_active(index);
            self.windows[index].update_preview(false);
        }
        true
    }

    fn cancel_active_operation(&mut self, index: usize) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let mut cancelled_any = false;
        if let Some(batch) = window.open_batch.take() {
            batch.cancelled.store(true, Ordering::Relaxed);
            window.pending = 0;
            window.notice = "Open cancelled".into();
            cancelled_any = true;
        }
        if let Some(tab) = window.selected_mut() {
            if let Mode::View {
                file: None,
                cancelled,
                ..
            } = &tab.mode
            {
                cancelled.store(true, Ordering::Relaxed);
                window.notice = "Cancelling search…".into();
                cancelled_any = true;
            }
        }
        if cancelled_any {
            window.stop_progress_timer_if_idle();
            window.layout();
        }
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

    fn open_into(&mut self, index: usize, paths: Vec<PathBuf>, replace: Option<(u64, u64)>) {
        if paths.is_empty() {
            return;
        }
        let mut to_open = Vec::with_capacity(paths.len());
        if replace.is_none() {
            for path in paths {
                if let Some((win_idx, tab_idx)) = self.find_open_path(&path) {
                    let hwnd = self.windows[win_idx].hwnd;
                    self.windows[win_idx].activate(tab_idx);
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
        let window = &mut self.windows[index];
        let id = window.id;
        let first_label = file_label(&to_open[0]);
        let done = Arc::new(AtomicU64::new(0));
        let total = Arc::new(AtomicU64::new(0));
        let cancelled = Arc::new(AtomicBool::new(false));
        window.pending += to_open.len();
        window.open_batch = Some(OpenBatch {
            label: first_label,
            done: Arc::clone(&done),
            total: Arc::clone(&total),
            cancelled: Arc::clone(&cancelled),
        });
        window.start_progress_timer();
        window.layout();
        let send = self.send.clone();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        thread::spawn(move || {
            for path in to_open {
                done.store(0, Ordering::Relaxed);
                total.store(0, Ordering::Relaxed);
                let data = load_with_progress(
                    &path,
                    || cancelled.load(Ordering::Relaxed),
                    |d, t| {
                        done.store(d, Ordering::Relaxed);
                        total.store(t, Ordering::Relaxed);
                    },
                );
                if send
                    .send(Job::Opened {
                        window: id,
                        path,
                        data,
                        replace,
                    })
                    .is_err()
                {
                    return;
                }
                wake_ui(notify as HWND, ui);
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
            }
        });
    }

    fn finish_jobs(&mut self) {
        while let Ok(job) = self.receive.try_recv() {
            match job {
                Job::Opened {
                    window,
                    path,
                    data,
                    replace,
                } => {
                    if let Some((tab_id, token)) = replace {
                        if let Some(origin) =
                            self.windows.iter_mut().find(|entry| entry.id == window)
                        {
                            origin.pending = origin.pending.saturating_sub(1);
                            if origin.pending == 0 {
                                origin.open_batch = None;
                                origin.stop_progress_timer_if_idle();
                            }
                            origin.layout();
                        }
                        let mut reload_error: Option<(HWND, String)> = None;
                        let mut revalidate_win: Option<usize> = None;
                        let indent = self.format_options.indent;
                        for (win_idx, win) in self.windows.iter_mut().enumerate() {
                            let Some(tab_pos) = win.tabs.iter().position(|tab| tab.id == tab_id)
                            else {
                                continue;
                            };
                            let tab = &mut win.tabs[tab_pos];
                            if tab.reload_token == token && !tab.dirty() {
                                match data {
                                    Ok(loaded) => {
                                        let auto_wrap = fill_tab(tab, path, loaded, indent);
                                        if auto_wrap && !win.wrap {
                                            win.wrap = true;
                                            for t in &win.tabs {
                                                editor::set_view(t.edit, win.wrap, win.zoom);
                                            }
                                        }
                                        if win.active == tab_pos {
                                            win.sync_panel_for_mode();
                                            win.layout();
                                            revalidate_win = Some(win_idx);
                                        }
                                    }
                                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                                        win.notice = "Reload cancelled".into();
                                    }
                                    Err(error) => {
                                        reload_error = Some((
                                            win.hwnd,
                                            format!(
                                                "Couldn't reload {}.\n\n{error}",
                                                path.display()
                                            ),
                                        ));
                                    }
                                }
                                win.update_title();
                            }
                            break;
                        }
                        if let Some(win_idx) = revalidate_win {
                            self.run_validation_for_active(win_idx);
                        }
                        if let Some((hwnd, msg)) = reload_error {
                            self.push_alert(hwnd, msg);
                        }
                        continue;
                    }
                    let Some(index) = self.windows.iter().position(|entry| entry.id == window)
                    else {
                        continue;
                    };
                    let batch_cancelled = self.windows[index]
                        .open_batch
                        .as_ref()
                        .is_some_and(|b| b.cancelled.load(Ordering::Relaxed));
                    self.windows[index].pending = self.windows[index].pending.saturating_sub(1);
                    if self.windows[index].pending == 0 {
                        self.windows[index].open_batch = None;
                        self.windows[index].stop_progress_timer_if_idle();
                    }
                    if batch_cancelled {
                        self.windows[index].layout();
                        continue;
                    }
                    match data {
                        Ok(loaded) => {
                            if let Some((win_idx, tab_idx)) = self.find_open_path(&path) {
                                let hwnd = self.windows[win_idx].hwnd;
                                self.windows[win_idx].activate(tab_idx);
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
                                    for t in &win.tabs {
                                        editor::set_view(t.edit, win.wrap, win.zoom);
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
                        let Mode::View {
                            file: slot,
                            cancelled,
                            ..
                        } = &mut tab.mode
                        else {
                            break;
                        };
                        if slot.is_some() {
                            break;
                        }
                        *slot = Some(file);
                        cancelled.store(false, Ordering::Relaxed);
                        let indent = self.format_options.indent;
                        let syntax_highlight = window.syntax_highlight;
                        let dark = window.dark;
                        match result {
                            Ok(Some((offset, matched_bytes))) => {
                                match jump_and_highlight_large(
                                    tab,
                                    offset,
                                    &query,
                                    options,
                                    indent,
                                    syntax_highlight,
                                    dark,
                                ) {
                                    Ok(()) => {
                                        if let Mode::View { match_end, .. } = &mut tab.mode {
                                            *match_end = Some((
                                                query,
                                                options,
                                                offset + matched_bytes.max(1) as u64,
                                            ));
                                        }
                                        window.notice = format!("Match at byte {offset}");
                                    }
                                    Err(error) => {
                                        search_err = Some((window.hwnd, error.to_string()));
                                    }
                                }
                            }
                            Ok(None) => window.notice = "No matches".into(),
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
                Job::SearchedAll {
                    tab: id,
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
                        let Mode::View {
                            file: slot,
                            total: file_total,
                            cancelled,
                            ..
                        } = &mut tab.mode
                        else {
                            break;
                        };
                        if slot.is_some() {
                            break;
                        }
                        *slot = Some(file);
                        cancelled.store(false, Ordering::Relaxed);
                        let file_len = *file_total;
                        let query_preview = search::compact_preview(&query, 60);
                        let mut refresh_active_results = false;
                        match result {
                            Ok(all) => {
                                if all.matches.is_empty() {
                                    tab.search.results = None;
                                    refresh_active_results = is_active;
                                    window.notice = format!("No matches for \"{query_preview}\"");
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
                                    let caret = editor::selection(edit);
                                    editor::select(edit, 0, -1, false);
                                    editor::replace(edit, &after);
                                    let offset = caret.start.min(editor::length(edit));
                                    editor::select(edit, offset, offset, true);
                                    tab.draft_seq += 1;
                                    tab.refresh_untitled_label();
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
                    if let Some(win_idx) = revalidate_win {
                        self.schedule_autosave(win_idx);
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
                } => {
                    for window in &mut self.windows {
                        let syntax_highlight = window.syntax_highlight;
                        let dark = window.dark;
                        let Some(tab) = window.tabs.iter_mut().find(|tab| tab.id == id) else {
                            continue;
                        };
                        if tab.validation_seq == seq && tab.language == language && !tab.viewing() {
                            tab.validation = match result {
                                Some(Ok(())) => ValidationState::Valid,
                                Some(Err(diag)) => ValidationState::Error(diag),
                                None => ValidationState::Idle,
                            };
                            if syntax_highlight {
                                editor::apply_highlights(
                                    tab.edit,
                                    &spans,
                                    highlight::default_color(dark),
                                );
                            }
                            refresh(window.hwnd);
                        }
                        break;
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
                            if !self.notify_hwnd.is_null() {
                                unsafe { DestroyWindow(self.notify_hwnd) };
                                self.notify_hwnd = null_mut();
                            }
                            self.instance_guard = None;
                            match update::relaunch(&exe) {
                                Ok(()) => {
                                    while !self.windows.is_empty() {
                                        self.destroy_window(0);
                                    }
                                }
                                Err(error) => {
                                    if let Some(idx) = target {
                                        let hwnd = self.windows[idx].hwnd;
                                        self.push_alert(hwnd, error);
                                    }
                                }
                            }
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
        } else if !tab.dirty() {
            Some(SavePrep::Clean)
        } else {
            Some(SavePrep::Ready {
                path: tab.path.clone()?,
            })
        }
    }

    fn commit_save(&mut self, window_id: u64, tab_id: u64, path: PathBuf) -> bool {
        let Some(index) = self.index_by_id(window_id) else {
            return false;
        };
        let Some(tab_index) = self.windows[index].tabs.iter().position(|t| t.id == tab_id) else {
            return false;
        };
        self.save_to_path(index, tab_index, path)
    }

    fn save_to_path(&mut self, index: usize, tab_index: usize, path: PathBuf) -> bool {
        let window = &self.windows[index];
        let tab = &window.tabs[tab_index];
        let Mode::Edit { stamp } = &tab.mode else {
            return false;
        };
        let same_target = tab.path.as_ref().is_some_and(|old| paths_match(old, &path));
        if self
            .windows
            .iter()
            .flat_map(|window| &window.tabs)
            .any(|other| {
                other.id != tab.id
                    && other
                        .path
                        .as_ref()
                        .is_some_and(|old| paths_match(old, &path))
            })
        {
            let hwnd = window.hwnd;
            self.push_alert(hwnd, "That file is already open in another tab.");
            return false;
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
        let expected = if same_target { stamp.as_ref() } else { None };
        let mut body = editor::text(tab.edit);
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
                    let caret = editor::selection(tab.edit);
                    editor::select(tab.edit, 0, -1, false);
                    editor::replace(tab.edit, &formatted);
                    let offset = caret.start.min(editor::length(tab.edit));
                    editor::select(tab.edit, offset, offset, true);
                    body = formatted;
                }
                Ok(_) => {}
                Err(_) => format_skipped = true,
            }
        }
        match document::save(&path, &body, tab.format, expected) {
            Ok(stamp) => {
                let window = &mut self.windows[index];
                let tab = &mut window.tabs[tab_index];
                if !same_target {
                    let by_ext = Language::detect(&path);
                    if by_ext != Language::Plain {
                        tab.language = by_ext;
                        tab.language_locked = true;
                    }
                }
                let mut saved_win = None;
                if let Some(draft_id) = tab.draft_id.take() {
                    if let Some(dir) = &self.session_dir {
                        session::delete_draft(dir, &draft_id);
                    }
                }
                tab.disk_conflict = false;
                tab.saved_draft_seq = tab.draft_seq;
                let saved_path = path.clone();
                tab.label = file_label(&path);
                tab.path = Some(path);
                tab.mode = Mode::Edit { stamp: Some(stamp) };
                tab.reload_token += 1;
                message(tab.edit, EM_SETMODIFY, 0, 0);
                window.notice = if format_skipped {
                    format!("Saved {} (format skipped due to syntax error)", tab.label)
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
                true
            }
            Err(error) => {
                let hwnd = window.hwnd;
                self.push_alert(
                    hwnd,
                    format!("Couldn't save {}.\n\n{error}", path.display()),
                );
                false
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
        let window = &mut self.windows[index];
        let removed = window.tabs.remove(tab_index);
        if let Some(draft_id) = &removed.draft_id {
            if let Some(dir) = &self.session_dir {
                session::delete_draft(dir, draft_id);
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
            if let Some(batch) = &self.windows[index].open_batch {
                batch.cancelled.store(true, Ordering::Relaxed);
            }
            if self.windows.len() == 1 {
                if let Some(dir) = &self.session_dir {
                    session::clear_session(dir);
                }
            }
            self.destroy_window(index);
        } else {
            let window = &mut self.windows[index];
            let next = window
                .active
                .saturating_sub(usize::from(tab_index < window.active))
                .min(window.tabs.len() - 1);
            window.activate(next);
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
                }
                win.update_title();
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
            .filter(|(_, t)| t.id != active_id)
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
            self.queue_close_tab(index, tab_idx);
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

    fn queue_close_window(&mut self, index: usize) {
        if self.settings.restore_session && self.windows.len() == 1 {
            self.snapshot_session(true);
            self.destroy_window(index);
            return;
        }
        let window_id = self.windows[index].id;
        if self.windows[index].tabs.iter().any(Tab::dirty) {
            self.deferred
                .push_back(ModalTask::CloseWindowFlow { window_id });
        } else {
            self.destroy_window(index);
        }
    }

    fn exit_app(&mut self) {
        self.snapshot_session(true);
        self.save_settings();
        let hwnds: Vec<HWND> = self.windows.drain(..).map(|w| w.hwnd).collect();
        for hwnd in hwnds {
            unsafe { DestroyWindow(hwnd) };
        }
        unsafe { PostQuitMessage(0) };
    }

    fn destroy_window(&mut self, index: usize) {
        self.save_settings();
        let window = self.windows.remove(index);
        unsafe {
            DestroyWindow(window.hwnd);
            if self.windows.is_empty() {
                PostQuitMessage(0);
            }
        }
        if !self.windows.is_empty() && self.settings.restore_session {
            self.snapshot_session(true);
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
        let edit = self.windows[from].tabs[tab_index].edit;
        unsafe { ShowWindow(edit, SW_HIDE) };
        if unsafe { SetParent(edit, self.windows[to].hwnd) }.is_null() {
            self.windows[from].layout();
            let hwnd = self.windows[from].hwnd;
            self.push_alert(hwnd, "Lightpad couldn't move the tab to that window.");
            return;
        }
        let tab = self.windows[from].tabs.remove(tab_index);
        let target = &mut self.windows[to];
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
            let active = source
                .active
                .saturating_sub(usize::from(tab_index < source.active))
                .min(source.tabs.len() - 1);
            source.activate(active);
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
        let can_format = window
            .selected()
            .is_some_and(|t| !t.viewing() && t.language.can_format());
        let (has_parse, _, _) = window.current_parse_state();
        let (banner_label, banner_kind) = window.banner_data();
        let banner = match (&banner_label, banner_kind) {
            (Some(label), BannerKind::Progress(fraction)) => Banner::Progress { label, fraction },
            (
                Some(label),
                BannerKind::LargeFile {
                    can_prev,
                    can_next,
                    can_pretty,
                    pretty,
                    wrap,
                },
            ) => Banner::LargeFile {
                label,
                can_prev,
                can_next,
                can_pretty,
                pretty,
                wrap,
            },
            (Some(label), BannerKind::Conflict) => Banner::Conflict { label },
            _ => Banner::None,
        };
        window.chrome.hit(
            client(window.hwnd).right,
            x,
            y,
            window.tabs.len(),
            window.active,
            can_format,
            has_parse,
            self.available_update.is_some(),
            &banner,
        )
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
        if let Some(target) = self.index(hovered) {
            let mut local = point;
            unsafe { ScreenToClient(hovered, &mut local) };
            let hit = self.hit_window(target, local.x, local.y);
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
            if let Err(error) =
                show_page(tab, offset, PageMove::Jump, indent, syntax_highlight, dark)
            {
                self.push_alert(hwnd, error.to_string());
                return;
            }
        } else {
            let Ok(value) = query.trim().parse::<u64>() else {
                self.windows[index].notice = "Enter a number".into();
                refresh(hwnd);
                return;
            };
            if let Ok(line) = i32::try_from(value) {
                if line == 0 {
                    self.windows[index].notice = "Line numbers start at 1".into();
                    refresh(hwnd);
                    return;
                }
                let Some(offset) = editor::line_offset(tab.edit, wrap, line) else {
                    self.windows[index].notice = "Line is outside the document".into();
                    refresh(hwnd);
                    return;
                };
                editor::select(tab.edit, offset, offset, true);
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
                    let pos = anchor.clamp(0, editor::length(tab.edit));
                    editor::select(tab.edit, pos, pos, false);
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
        let edit = tab.edit;
        let viewing = tab.viewing();
        let text = editor::text(edit);
        let max_u16 = editor::length(edit);
        let anchor_u16 = anchor_opt
            .unwrap_or_else(|| editor::selection(edit).start)
            .clamp(0, max_u16);
        let anchor_byte = search::utf16_to_byte(&text, anchor_u16);
        if let Some((found, current, total)) = compiled.find_from(&text, anchor_byte) {
            let start_u16 = search::byte_to_utf16(&text, found.byte_start);
            let end_u16 = search::byte_to_utf16(&text, found.byte_end);
            editor::select(edit, start_u16, end_u16, true);
            window.notice = if viewing {
                format!("Match {current} of {total} on page · Enter to search full file")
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

    fn find(&mut self, index: usize, forward: bool) {
        let window = &mut self.windows[index];
        window.cancel_live_search();
        let query = window.query_text();
        if query.is_empty() {
            window.show_panel(Panel::Find);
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

        let edit = tab.edit;
        let text = editor::text(edit);
        let caret = editor::selection(edit);
        let caret_start = search::utf16_to_byte(&text, caret.start);
        let caret_end = search::utf16_to_byte(&text, caret.end);
        if let Some((found, current, total)) =
            compiled.find_relative(&text, caret_start, caret_end, forward)
        {
            let start_u16 = search::byte_to_utf16(&text, found.byte_start);
            let end_u16 = search::byte_to_utf16(&text, found.byte_end);
            editor::select(edit, start_u16, end_u16, true);
            tab.search.anchor = Some(start_u16);
            let focused = unsafe { GetFocus() };
            if focused != window.controls.query && focused != window.controls.replacement {
                unsafe { SetFocus(edit) };
            }
            window.notice = format!("Match {current} of {total}");
        } else {
            window.notice = "No matches".into();
        }
        refresh(window.hwnd);
    }

    fn find_all(&mut self, index: usize) {
        let window = &mut self.windows[index];
        let query = window.query_text();
        if query.is_empty() {
            window.show_panel(Panel::Find);
            return;
        }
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

        let edit = tab.edit;
        let text = editor::text(edit);
        let all_matches = compiled.find_all(&text);
        let total = all_matches.len();
        let query_preview = search::compact_preview(&query, 60);
        if total == 0 {
            window.set_tab_results(None);
            window.notice = format!("No matches for \"{query_preview}\"");
            refresh(window.hwnd);
            return;
        }

        let lines: Vec<&str> = text.split('\n').collect();
        let mut line_starts_byte = Vec::with_capacity(lines.len());
        let mut acc_byte = 0usize;
        for line in &lines {
            line_starts_byte.push(acc_byte);
            acc_byte += line.len() + 1;
        }

        let shown = &all_matches[..total.min(MAX_SEARCH_ALL_HITS)];
        let u16_ranges = search::matches_to_utf16(&text, shown);
        let mut hits = Vec::with_capacity(shown.len());
        let mut rows = Vec::with_capacity(shown.len());

        for (m, &(start_u16, end_u16)) in shown.iter().zip(u16_ranges.iter()) {
            let start_line = match line_starts_byte.binary_search(&m.byte_start) {
                Ok(i) => i,
                Err(i) => i.saturating_sub(1),
            };
            let end_probe = m
                .byte_end
                .saturating_sub(usize::from(m.byte_end > m.byte_start));
            let end_line = match line_starts_byte.binary_search(&end_probe) {
                Ok(i) => i,
                Err(i) => i.saturating_sub(1),
            };
            if end_line > start_line {
                let preview = search::compact_preview(&text[m.byte_start..m.byte_end], 140);
                rows.push(format!(
                    "Ln {:>4}–{:<4}     |  {preview}",
                    start_line + 1,
                    end_line + 1
                ));
            } else {
                let col = text[line_starts_byte[start_line]..m.byte_start]
                    .chars()
                    .count()
                    + 1;
                let snippet: String = lines
                    .get(start_line)
                    .copied()
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(140)
                    .collect();
                rows.push(format!(
                    "Ln {:>4}, Col {:<3} |  {snippet}",
                    start_line + 1,
                    col
                ));
            }
            hits.push(SearchHit {
                tab_id: id,
                target: MatchTarget::Edit {
                    start: start_u16,
                    end: end_u16,
                },
            });
        }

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
            hits,
            header,
            rows,
        }));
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
        let Some((tab_id, target, query, options)) =
            self.windows[index].active_results().and_then(|res| {
                res.hits
                    .get(sel as usize)
                    .map(|hit| (hit.tab_id, hit.target, res.query.clone(), res.options))
            })
        else {
            return;
        };
        let Some(tab_pos) = self.windows[index].tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        if self.windows[index].active != tab_pos {
            self.windows[index].activate(tab_pos);
        }
        let hwnd = self.windows[index].hwnd;
        let syntax_highlight = self.windows[index].syntax_highlight;
        let dark = self.windows[index].dark;
        let tab = &mut self.windows[index].tabs[tab_pos];
        match target {
            MatchTarget::Edit { start, end } => {
                let max = editor::length(tab.edit);
                let s = start.min(max);
                let e = end.min(max);
                editor::select(tab.edit, s, e, true);
                unsafe { SetFocus(tab.edit) };
            }
            MatchTarget::Large { offset } => {
                match jump_and_highlight_large(
                    tab,
                    offset,
                    &query,
                    options,
                    indent,
                    syntax_highlight,
                    dark,
                ) {
                    Ok(()) => {
                        self.windows[index].notice = format!("Match at byte {offset}");
                    }
                    Err(error) => {
                        self.push_alert(hwnd, error.to_string());
                    }
                }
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
        let window = &mut self.windows[index];
        let query = window.query_text();
        if query.is_empty() {
            window.show_panel(Panel::Find);
            return;
        }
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

        for tab in &window.tabs {
            if tab.viewing() {
                skipped_large += 1;
                continue;
            }
            let text = editor::text(tab.edit);
            let matches = compiled.find_all(&text);
            if matches.is_empty() {
                continue;
            }
            tabs_with_hits += 1;
            total += matches.len();
            let remaining = MAX_SEARCH_ALL_HITS.saturating_sub(hits.len());
            if remaining == 0 {
                continue;
            }
            let lines: Vec<&str> = text.split('\n').collect();
            let mut line_starts_byte = Vec::with_capacity(lines.len());
            let mut acc_byte = 0usize;
            for line in &lines {
                line_starts_byte.push(acc_byte);
                acc_byte += line.len() + 1;
            }
            let shown = &matches[..matches.len().min(remaining)];
            let u16_ranges = search::matches_to_utf16(&text, shown);
            for (m, &(start_u16, end_u16)) in shown.iter().zip(u16_ranges.iter()) {
                let start_line = match line_starts_byte.binary_search(&m.byte_start) {
                    Ok(i) => i,
                    Err(i) => i.saturating_sub(1),
                };
                let end_probe = m
                    .byte_end
                    .saturating_sub(usize::from(m.byte_end > m.byte_start));
                let end_line = match line_starts_byte.binary_search(&end_probe) {
                    Ok(i) => i,
                    Err(i) => i.saturating_sub(1),
                };
                let preview = if end_line > start_line {
                    search::compact_preview(&text[m.byte_start..m.byte_end], 120)
                } else {
                    lines
                        .get(start_line)
                        .copied()
                        .unwrap_or("")
                        .trim()
                        .chars()
                        .take(120)
                        .collect()
                };
                rows.push(format!(
                    "[{}]  Ln {:>4} |  {preview}",
                    tab.label,
                    start_line + 1
                ));
                hits.push(SearchHit {
                    tab_id: tab.id,
                    target: MatchTarget::Edit {
                        start: start_u16,
                        end: end_u16,
                    },
                });
            }
        }

        let query_preview = search::compact_preview(&query, 50);
        if total == 0 {
            window.set_cross_tab_results(None);
            window.notice = if skipped_large > 0 {
                format!("No matches across open editable tabs ({skipped_large} large tab skipped)")
            } else {
                format!("No matches for \"{query_preview}\" across open tabs")
            };
            refresh(window.hwnd);
            return;
        }
        let mode_tag = if options.regex { " (regex)" } else { "" };
        let header = format!(
            "Find in all tabs{mode_tag}: \"{query_preview}\" — {total} match{} in {tabs_with_hits} tab{} · click to jump",
            if total == 1 { "" } else { "es" },
            if tabs_with_hits == 1 { "" } else { "s" },
        );
        window.notice = format!(
            "Found {total} match{} across {tabs_with_hits} tab{}",
            if total == 1 { "" } else { "es" },
            if tabs_with_hits == 1 { "" } else { "s" },
        );
        window.set_cross_tab_results(Some(SearchResults {
            query,
            options,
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
        let edit = tab.edit;
        let start_u16 = search::byte_to_utf16(&new_text, new_sel_start_byte);
        let end_u16 = search::byte_to_utf16(&new_text, new_sel_end_byte);
        editor::select(edit, 0, -1, false);
        editor::replace(edit, &new_text);
        editor::select(edit, start_u16, end_u16, true);
        if let Some(msg) = notice {
            self.windows[index].notice = msg;
        }
        if let Some(tab) = self.windows[index].selected_mut() {
            tab.draft_seq += 1;
            tab.refresh_untitled_label();
        }
        self.windows[index].update_title();
        self.schedule_autosave(index);
        self.windows[index].schedule_validation();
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
        let compiled = match CompiledQuery::compile(&query, options) {
            Ok(c) => c,
            Err(err) => {
                self.windows[index].notice = err;
                refresh(hwnd);
                return;
            }
        };
        let edit = tab.edit;
        let source = editor::text(edit);
        if all {
            let (count, output) = compiled.replace_all(&source, &replacement);
            if count > 0 && output != source {
                if output.encode_utf16().count() > editor::EDIT_LIMIT {
                    self.push_alert(
                        hwnd,
                        "The replacement would exceed Lightpad's editable buffer limit.",
                    );
                    return;
                }
                let caret = editor::selection(edit);
                editor::select(edit, 0, -1, false);
                editor::replace(edit, &output);
                let offset = caret.start.min(editor::length(edit));
                editor::select(edit, offset, offset, true);
                if let Some(tab) = self.windows[index].selected_mut() {
                    tab.draft_seq += 1;
                    tab.refresh_untitled_label();
                }
                self.schedule_autosave(index);
            }
            self.windows[index].notice = format!(
                "Replaced {count} match{}",
                if count == 1 { "" } else { "es" }
            );
            self.windows[index].update_title();
            self.windows[index].schedule_validation();
        } else {
            let selected = editor::selection(edit);
            let sel_range = TextMatch {
                byte_start: search::utf16_to_byte(&source, selected.start),
                byte_end: search::utf16_to_byte(&source, selected.end),
            };
            let matches_current = (selected.start < selected.end || compiled.is_regex())
                && compiled.matches_range(&source, sel_range);
            if matches_current {
                let expanded = compiled.expand_replacement(&source, sel_range, &replacement);
                editor::replace(edit, &expanded);
                if let Some(tab) = self.windows[index].selected_mut() {
                    tab.draft_seq += 1;
                    tab.refresh_untitled_label();
                }
                self.schedule_autosave(index);
                self.windows[index].update_title();
                self.windows[index].schedule_validation();
            }
            self.find(index, true);
        }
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

fn paths_match(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    if let (Ok(l), Ok(r)) = (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        return l == r;
    }
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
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
    tab.validation = ValidationState::Idle;
    tab.validation_seq += 1;
    tab.disk_conflict = false;
    tab.draft_id = None;
    tab.draft_seq += 1;
    match loaded {
        Loaded::Text {
            text,
            format,
            stamp,
        } => {
            tab.format = format;
            tab.mode = Mode::Edit { stamp: Some(stamp) };
            editor::load(tab.edit, &text, false);
            false
        }
        Loaded::View { file, page } => {
            tab.format = file.format();
            let total = file.len();
            let bom = file.bom();
            let very_long = has_very_long_line(&page.text);
            let pretty = very_long && format::can_pretty_slice(tab.language);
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

fn highlight_tab_now(tab: &Tab, enabled: bool, dark: bool) {
    let default_ink = highlight::default_color(dark);
    if !enabled || tab.language == Language::Plain {
        editor::apply_highlights(tab.edit, &[], default_ink);
        return;
    }
    let text = editor::text(tab.edit);
    let spans = highlight::tokenize(tab.language, &text, dark);
    editor::apply_highlights(tab.edit, &spans, default_ink);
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
) -> io::Result<()> {
    let language = tab.language;
    let Mode::View {
        file: Some(file),
        start,
        end,
        total,
        raw_text,
        pretty,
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
    *start = page.start;
    *end = page.end;
    *match_end = None;
    let display = if *pretty && format::can_pretty_slice(language) {
        format::pretty_slice(language, &page.text, indent)
    } else {
        page.text.clone()
    };
    *raw_text = page.text;
    editor::load(tab.edit, &display, true);
    let default_ink = highlight::default_color(dark);
    if syntax_highlight && language != Language::Plain {
        let spans = highlight::tokenize(language, &display, dark);
        editor::apply_highlights(tab.edit, &spans, default_ink);
    } else {
        editor::apply_highlights(tab.edit, &[], default_ink);
    }
    Ok(())
}

fn jump_and_highlight_large(
    tab: &mut Tab,
    offset: u64,
    query: &str,
    options: SearchOptions,
    indent: Indent,
    syntax_highlight: bool,
    dark: bool,
) -> io::Result<()> {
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

    let Ok(compiled) = CompiledQuery::compile(query, options) else {
        return Ok(());
    };

    // Count how many times `query` appears in the raw text before `offset` so we highlight
    // the exact occurrence (even when `Pretty` view added indentation/newlines).
    let occurrence_index = if let Mode::View {
        start, raw_text, ..
    } = &tab.mode
    {
        let rel_bytes = offset.saturating_sub(*start) as usize;
        let prefix_len = if tab.format.label().starts_with("UTF-16") {
            let u16_units = rel_bytes / 2;
            let mut acc = 0usize;
            let mut byte_end = 0usize;
            for (idx, ch) in raw_text.char_indices() {
                if acc >= u16_units {
                    byte_end = idx;
                    break;
                }
                acc += ch.len_utf16();
                byte_end = idx + ch.len_utf8();
            }
            byte_end
        } else {
            let mut b = rel_bytes.min(raw_text.len());
            while b > 0 && !raw_text.is_char_boundary(b) {
                b -= 1;
            }
            b
        };
        compiled.find_all(&raw_text[..prefix_len]).len()
    } else {
        0
    };

    let find_nth = |edit: HWND, nth: usize| -> Option<editor::Selection> {
        let displayed = editor::text(edit);
        let hits = compiled.find_all(&displayed);
        let chosen = hits.get(nth).or_else(|| hits.last())?;
        Some(editor::Selection {
            start: search::byte_to_utf16(&displayed, chosen.byte_start),
            end: search::byte_to_utf16(&displayed, chosen.byte_end),
        })
    };

    let mut found = find_nth(tab.edit, occurrence_index);
    if found.is_none() {
        // If Pretty view split the searched term across tags/newlines, fall back to raw view.
        let mut fell_back = false;
        if let Mode::View {
            raw_text, pretty, ..
        } = &mut tab.mode
        {
            if *pretty {
                *pretty = false;
                editor::load(tab.edit, raw_text, true);
                fell_back = true;
            }
        }
        if fell_back {
            highlight_tab_now(tab, syntax_highlight, dark);
            found = find_nth(tab.edit, occurrence_index);
        }
    }
    if let Some(sel) = found {
        editor::select(tab.edit, sel.start, sel.end, true);
        unsafe { SetFocus(tab.edit) };
    }
    Ok(())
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
    TabsOverflow,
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

    fn build_menu(&self, index: usize, kind: MenuKind) -> Option<Popup> {
        use Action::*;
        let window = &self.windows[index];
        let tab = window.selected()?;
        let editable = if tab.viewing() { MF_GRAYED } else { 0 };
        let menu = Popup::new();

        match kind {
            MenuKind::Language => return Some(self.build_language_submenu(tab)),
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
                menu.action(Detach, "Detach tab\tCtrl+Shift+D", 0);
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
                menu.separator();
                let lines = Popup::new();
                lines.action(
                    DuplicateLine,
                    "Duplicate line / selection\tShift+Alt+Down",
                    editable,
                );
                lines.action(MoveLineUp, "Move line up\tAlt+Up", editable);
                lines.action(MoveLineDown, "Move line down\tAlt+Down", editable);
                lines.action(ToggleComment, "Toggle comment\tCtrl+/", editable);
                lines.separator();
                lines.action(SortLinesAsc, "Sort lines (A → Z)", editable);
                lines.action(SortLinesDesc, "Sort lines (Z → A)", editable);
                lines.action(DeduplicateLines, "Remove duplicate lines", editable);
                lines.action(TrimTrailingWhitespace, "Trim trailing whitespace", editable);
                lines.separator();
                lines.action(ToUppercase, "UPPERCASE", editable);
                lines.action(ToLowercase, "lowercase", editable);
                menu.submenu("Lines & Text", lines);
                let cursors = Popup::new();
                cursors.action(AddNextOccurrence, "Add next occurrence\tCtrl+D", editable);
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
                    if !tab.viewing() && editor::cursor_count(tab.edit) > 1 {
                        0
                    } else {
                        MF_GRAYED
                    },
                );
                menu.submenu("Multiple cursors", cursors);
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
                menu.separator();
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
                menu.action(Format, "Format document\tAlt+Shift+F", format_flags);
                menu.action(MinifyJson, "Minify JSON", minify_flags);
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
                }
            }
            MenuKind::Top(TopMenu::Tabs) => {
                menu.action(Detach, "Detach tab\tCtrl+Shift+D", 0);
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
                tab.validation = ValidationState::Idle;
                tab.validation_seq += 1;
            }
            self.run_validation_for_active(index);
            self.windows[index].update_preview(false);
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
            self.windows[index].update_preview(false);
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
                    let arg = format!("/select,\"{}\"", path.display());
                    let _ = std::process::Command::new("explorer.exe").arg(arg).spawn();
                }
            }
            Exit => {
                if self.settings.restore_session {
                    self.exit_app();
                } else {
                    self.queue_close_window(index);
                }
            }
            ToggleRestoreSession => {
                self.settings.restore_session = !self.settings.restore_session;
                self.save_settings();
                if self.settings.restore_session {
                    self.snapshot_session(true);
                    self.windows[index].notice = "Session & draft restore enabled".into();
                } else {
                    if let Some(dir) = &self.session_dir {
                        session::clear_session(dir);
                    }
                    for win in &mut self.windows {
                        for tab in &mut win.tabs {
                            tab.draft_id = None;
                            tab.disk_conflict = false;
                        }
                    }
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
                let Some(edit) = window.selected().filter(|t| !t.viewing()).map(|t| t.edit) else {
                    return;
                };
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
            DuplicateLine
            | MoveLineUp
            | MoveLineDown
            | ToggleComment
            | SortLinesAsc
            | SortLinesDesc
            | DeduplicateLines
            | TrimTrailingWhitespace
            | ToUppercase
            | ToLowercase => {
                let Some((edit, lang, viewing)) = self.windows[index]
                    .selected()
                    .map(|t| (t.edit, t.language, t.viewing()))
                else {
                    return;
                };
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
            Reload => {
                let hwnd = self.windows[index].hwnd;
                let mut reload_target = None;
                let mut dirty_err = false;
                if let Some(tab) = self.windows[index].selected_mut() {
                    let Some(path) = tab.path.clone() else { return };
                    if tab.dirty() {
                        dirty_err = true;
                    } else if !matches!(tab.mode, Mode::View { file: None, .. }) {
                        tab.reload_token += 1;
                        reload_target = Some((path, (tab.id, tab.reload_token)));
                    }
                }
                if dirty_err {
                    self.push_alert(hwnd, "Save your changes before reloading this tab.");
                } else if let Some((path, target)) = reload_target {
                    self.open_into(index, vec![path], Some(target));
                }
            }
            Format => self.format(index, false),
            MinifyJson => self.format(index, true),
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
                let edit = tab.edit;
                let viewing = tab.viewing();
                match action {
                    Undo | Redo | Cut | Copy | Paste | SelectAll => {
                        match action {
                            Undo if !viewing => {
                                message(edit, EM_UNDO, 0, 0);
                                window.schedule_validation();
                            }
                            Redo if !viewing => {
                                message(edit, editor::REDO, 0, 0);
                                window.schedule_validation();
                            }
                            Cut if !viewing => {
                                message(edit, WM_CUT, 0, 0);
                                window.schedule_validation();
                            }
                            Copy => {
                                message(edit, WM_COPY, 0, 0);
                            }
                            Paste if !viewing => {
                                editor::paste_plain_text(edit);
                                window.schedule_validation();
                            }
                            SelectAll => editor::select(edit, 0, -1, false),
                            _ => {}
                        }
                        window.update_title();
                    }
                    Find => window.show_panel(Panel::Find),
                    Replace if !viewing => window.show_panel(Panel::Replace),
                    GoTo => window.show_panel(Panel::GoTo),
                    Wrap | ZoomIn | ZoomOut | ZoomReset => {
                        match action {
                            Wrap => window.wrap = !window.wrap,
                            ZoomIn => window.zoom = (window.zoom + 10).min(250),
                            ZoomOut => window.zoom = (window.zoom.saturating_sub(10)).max(50),
                            ZoomReset => window.zoom = 100,
                            _ => {}
                        }
                        for tab in &window.tabs {
                            editor::set_view(tab.edit, window.wrap, window.zoom);
                        }
                        editor::set_view(window.preview, true, window.zoom);
                        window.update_preview(false);
                        let hwnd = window.hwnd;
                        self.save_settings();
                        refresh(hwnd);
                    }
                    ToggleLineNumbers => {
                        window.line_numbers = !window.line_numbers;
                        window.notice = if window.line_numbers {
                            "Line numbers enabled".into()
                        } else {
                            "Line numbers hidden".into()
                        };
                        window.layout();
                        self.save_settings();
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
                        window.syntax_highlight = !window.syntax_highlight;
                        let enabled = window.syntax_highlight;
                        let dark = window.dark;
                        for tab in &window.tabs {
                            highlight_tab_now(tab, enabled, dark);
                        }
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
                                    Ok(()) => {
                                        window.notice.clear();
                                    }
                                    Err(error) => page_err = Some(error.to_string()),
                                }
                            }
                        }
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

    fn shortcut(&mut self, msg: &MSG) -> bool {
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
        let window = &mut self.windows[index];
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
        if control && !shift && !alt && key == VK_K && !in_panel_input {
            window.chord_pending = true;
            window.notice =
                "Ctrl+K … waiting for the next key (Ctrl+D: skip occurrence · V: Markdown preview)"
                    .into();
            refresh(window.hwnd);
            return true;
        }
        if key == VK_ESCAPE {
            if !in_panel
                && window
                    .selected()
                    .is_some_and(|t| msg.hwnd == t.edit && editor::cursor_count(t.edit) > 1)
            {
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
        if key == VK_TAB && !control && !alt && window.panel() != Panel::Hidden && in_panel {
            let order = window.controls.tab_order(window.panel());
            if let Some(pos) = order.iter().position(|&h| h == msg.hwnd) {
                let next = if shift {
                    (pos + order.len() - 1) % order.len()
                } else {
                    (pos + 1) % order.len()
                };
                unsafe { SetFocus(order[next]) };
                if window.controls.is_text_input(order[next]) {
                    message(order[next], EM_SETSEL, 0, -1);
                }
                return true;
            }
        }
        if control && !shift && !alt && key == b'A' as u16 && in_panel_input {
            message(msg.hwnd, EM_SETSEL, 0, -1);
            return true;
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
            (true, true, false, VK_L) if !in_panel_input => SelectAllOccurrences,
            (true, false, false, VK_U) if !in_panel_input => RemoveLastCursor,
            (false, true, true, VK_DOWN) if !in_panel_input => DuplicateLine,
            (true, true, false, VK_D) => Detach,
            (true, false, false, VK_OEM_2) if !in_panel_input => ToggleComment,
            (false, false, true, VK_UP) if !in_panel_input => MoveLineUp,
            (false, false, true, VK_DOWN) if !in_panel_input => MoveLineDown,
            (true, false, false, VK_F) => Find,
            (true, true, false, VK_F) => FindAll,
            (true, false, true, VK_F) => FindAllTabs,
            (true, false, false, VK_H) => Replace,
            (true, false, false, VK_G) => GoTo,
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
            (false, false, false, VK_F5) => Reload,
            (true, _, false, VK_OEM_PLUS | VK_ADD) => ZoomIn,
            (true, _, false, VK_OEM_MINUS | VK_SUBTRACT) => ZoomOut,
            (true, _, false, VK_0 | VK_NUMPAD0) => ZoomReset,
            (false, false, true, VK_LEFT) => PrevPage,
            (false, false, true, VK_RIGHT) => NextPage,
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
        window.chrome = Chrome::new(dpi);
        let edit_font = font(&window.chrome, w!("Consolas"), 16);
        let ui_font = font(&window.chrome, w!("Segoe UI"), 14);
        let list_font = font(&window.chrome, w!("Consolas"), 13);
        let preview_font = font(&window.chrome, w!("Segoe UI"), 15);
        editor::set_font(window.preview, preview_font);
        for tab in &window.tabs {
            editor::set_font(tab.edit, edit_font);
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
            }
            WM_ERASEBKGND => return Some(1),
            WM_SETTINGCHANGE => {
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
                self.windows[index].update_preview(false);
            }
            WM_DPICHANGED => {
                self.change_dpi(index, w as u16 as u32, unsafe { &*(l as *const RECT) })
            }
            WM_TIMER if w == VALIDATE_TIMER => {
                unsafe { KillTimer(hwnd, VALIDATE_TIMER) };
                self.run_validation_for_active(index);
                if let Some(window) = self.windows.get_mut(index) {
                    window.update_preview(false);
                }
            }
            WM_TIMER if w == PROGRESS_TIMER => {
                self.windows[index].stop_progress_timer_if_idle();
                refresh(hwnd);
            }
            WM_TIMER if w == AUTOSAVE_TIMER => {
                unsafe { KillTimer(hwnd, AUTOSAVE_TIMER) };
                self.snapshot_session(false);
            }
            WM_TIMER if w == SEARCH_TIMER => {
                unsafe { KillTimer(hwnd, SEARCH_TIMER) };
                self.live_search(index);
            }
            WM_ACTIVATE if (w as u16) as u32 != WA_INACTIVE => {
                self.last_active_window = Some(self.windows[index].id);
            }
            WM_SETFOCUS => {
                self.last_active_window = Some(self.windows[index].id);
                self.windows[index].focus_editor();
            }
            WM_CLOSE => self.queue_close_window(index),
            WM_DESTROY => {
                self.windows.remove(index);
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
                    window.update_preview(false);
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
                            | Hit::ConflictKeep
                    );
                    if clickable { IDC_HAND } else { IDC_ARROW }
                };
                unsafe { SetCursor(LoadCursorW(null_mut(), cursor)) };
                return Some(1);
            }
            WM_LBUTTONDBLCLK => {
                if self.hit_window(index, x, y) == Hit::PreviewDivider {
                    let window = &mut self.windows[index];
                    window.preview_ratio = 0.5;
                    window.layout();
                    window.update_preview(false);
                }
            }
            WM_LBUTTONUP => {
                if self.windows[index].dragging_split {
                    self.windows[index].dragging_split = false;
                    unsafe { ReleaseCapture() };
                    self.windows[index].update_preview(false);
                } else {
                    self.drop_tab(index, x, y);
                }
            }
            WM_LBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONUP => {
                let hit = self.hit_window(index, x, y);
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
                    (WM_LBUTTONDOWN, Hit::CancelOp) => self.cancel_active_operation(index),
                    (WM_LBUTTONDOWN, Hit::ViewPrev) => self.action(index, Action::PrevPage),
                    (WM_LBUTTONDOWN, Hit::ViewNext) => self.action(index, Action::NextPage),
                    (WM_LBUTTONDOWN, Hit::ViewJump) => self.action(index, Action::GoTo),
                    (WM_LBUTTONDOWN, Hit::ViewPretty) => self.toggle_view_pretty(index),
                    (WM_LBUTTONDOWN, Hit::ViewWrap) => self.action(index, Action::Wrap),
                    (WM_LBUTTONDOWN, Hit::ConflictReload) => self.force_reload_active_tab(index),
                    (WM_LBUTTONDOWN, Hit::ConflictKeep) => {
                        if let Some(tab) = self.windows[index].selected_mut() {
                            tab.disk_conflict = false;
                        }
                        self.windows[index].notice = "Keeping draft".into();
                        self.windows[index].layout();
                        self.schedule_autosave(index);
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
                                if let Some(tab) = win.selected() {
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
                                            unsafe { SetFocus(tab.edit) };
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
                    HIDE_RESULTS_BUTTON => {
                        self.windows[index].clear_active_results();
                        self.windows[index].focus_editor();
                    }
                    RESULTS_LIST if code == LBN_SELCHANGE || code == LBN_DBLCLK => {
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
                            } else if id == REPLACE_EDIT {
                                tab.search.replacement = normalized;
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
                            .selected()
                            .is_some_and(|tab| tab.edit as isize == l) =>
                    {
                        refresh(hwnd);
                        self.windows[index].sync_preview_scroll();
                    }
                    _ if code == EN_CHANGE => {
                        let window = &mut self.windows[index];
                        if window.selected().is_some_and(|tab| tab.edit as isize == l) {
                            window.notice.clear();
                            if let Some(tab) = window.selected_mut() {
                                tab.validation_seq += 1;
                                tab.draft_seq += 1;
                                tab.refresh_untitled_label();
                            }
                            if window.active_gutter_width() != window.gutter_width {
                                window.layout();
                            }
                            window.schedule_validation();
                            window.update_title();
                            self.schedule_autosave(index);
                        }
                    }
                    _ => {}
                }
            }
            WM_NOTIFY if l != 0 => {
                let header = unsafe { &*(l as *const NMHDR) };
                if header.code == editor::SEL_CHANGE {
                    refresh(hwnd);
                    self.windows[index].sync_preview_scroll();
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

unsafe extern "system" fn window_proc(hwnd: HWND, id: u32, w: WPARAM, l: LPARAM) -> LRESULT {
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
        highlight_tab_now(app.windows[main].selected().unwrap(), true, false);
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
        highlight_tab_now(app.windows[main].selected().unwrap(), true, false);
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

        // Auto-detect on an untitled buffer detects JSON immediately.
        assert!(app.new_tab(main, None));
        let untitled_edit = app.windows[main].selected().unwrap().edit;
        editor::load(untitled_edit, "{ \"hello\": \"world\" }", false);
        app.run_validation_for_active(main);
        assert_eq!(
            app.windows[main].selected().unwrap().language,
            Language::Json
        );
        app.queue_close_tab(main, app.windows[main].active);

        // A reload started before Save As cannot replace the newly saved document,
        // even if the buffer has no unsaved edits when the worker finishes.
        let origin = app.windows[main].id;
        let staged = app.windows[main].selected().unwrap();
        let (id, token) = (staged.id, staged.reload_token);
        let old_contents = load(&path).unwrap();
        let new_path = output.path().join("renamed.json");
        fs::rename(&path, &new_path).unwrap();
        let staged = app.windows[main].selected_mut().unwrap();
        staged.path = Some(new_path.clone());
        staged.reload_token += 1;
        app.send
            .send(Job::Opened {
                window: origin,
                path,
                data: Ok(old_contents),
                replace: Some((id, token)),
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
            let restored = &app2.windows[win];

            assert_eq!(restored.tabs.len(), 4);
            assert_eq!(restored.active, 2);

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
        app.snapshot_session(true);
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
        app.send
            .send(Job::Opened {
                window: app.windows[main].id,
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
}
