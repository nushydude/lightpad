use std::{
    cell::RefCell,
    collections::VecDeque,
    ffi::OsString,
    io,
    mem::{size_of, zeroed},
    os::windows::ffi::OsStringExt,
    path::PathBuf,
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
};

use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
    System::{LibraryLoader::*, Threading::GetCurrentThreadId},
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
    chrome::{Chrome, Hit},
    document::{self, FileFormat, Language, LargeFile, Opened, PAGE_BYTES, Page, Stamp},
    editor::{self, message, wide},
    format,
};

const WORK_READY: u32 = WM_APP + 1;
const FIND_BUTTON: u32 = 701;
const REPLACE_BUTTON: u32 = 702;
const REPLACE_ALL_BUTTON: u32 = 703;
const HIDE_PANEL: u32 = 704;
const SS_CENTERIMAGE: u32 = 0x0200;
const MOVE_FIRST: u32 = 1000;
const TAB_FIRST: u32 = 3000;
const LANGUAGE_FIRST: u32 = 5000;

const LANGUAGES: &[Language] = &[
    Language::Plain,
    Language::Markdown,
    Language::Json,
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
    NewWindow,
    Detach,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
    Find,
    Replace,
    NextMatch,
    PrevMatch,
    GoTo,
    Format,
    Wrap,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    NextPage,
    PrevPage,
    About,
    Reload,
}

impl Action {
    const ALL: &[Self] = &[
        Self::New,
        Self::Open,
        Self::Save,
        Self::SaveAs,
        Self::CloseTab,
        Self::NewWindow,
        Self::Detach,
        Self::Undo,
        Self::Redo,
        Self::Cut,
        Self::Copy,
        Self::Paste,
        Self::SelectAll,
        Self::Find,
        Self::Replace,
        Self::NextMatch,
        Self::PrevMatch,
        Self::GoTo,
        Self::Format,
        Self::Wrap,
        Self::ZoomIn,
        Self::ZoomOut,
        Self::ZoomReset,
        Self::NextPage,
        Self::PrevPage,
        Self::About,
        Self::Reload,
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
        start: u64,
        end: u64,
        total: u64,
        back: VecDeque<u64>,
        match_end: Option<(String, u64)>,
        cancelled: Arc<AtomicBool>,
    },
}

struct Tab {
    id: u64,
    edit: HWND,
    path: Option<PathBuf>,
    label: String,
    format: FileFormat,
    language: Language,
    mode: Mode,
    reload_token: u64,
    formatting: bool,
}

impl Tab {
    fn viewing(&self) -> bool {
        matches!(self.mode, Mode::View { .. })
    }

    fn dirty(&self) -> bool {
        !self.viewing() && editor::dirty(self.edit)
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
        result: io::Result<Option<u64>>,
        query: String,
    },
    Formatted {
        tab: u64,
        language: Language,
        before: String,
        result: Result<String, String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Panel {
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
    find: HWND,
    replace: HWND,
    all: HWND,
    hide: HWND,
}

impl Controls {
    fn new(parent: HWND, instance: HINSTANCE) -> Self {
        let create = |class, label, style, id, extended| unsafe {
            CreateWindowExW(
                extended,
                class,
                label,
                WS_CHILD | WS_TABSTOP | style,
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
        let edit = |cue| {
            let handle = create(
                w!("EDIT"),
                w!(""),
                ES_AUTOHSCROLL as u32,
                0,
                WS_EX_CLIENTEDGE,
            );
            message(handle, EM_SETCUEBANNER, 1, cue as isize);
            message(handle, EM_SETLIMITTEXT, 16_384, 0);
            handle
        };
        let button = |label, id| create(w!("BUTTON"), label, BS_PUSHBUTTON as u32, id, 0);
        Self {
            query_label: create(w!("STATIC"), w!("Find"), SS_CENTERIMAGE, 0, 0),
            replacement_label: create(w!("STATIC"), w!("Replace"), SS_CENTERIMAGE, 0, 0),
            query: edit(w!("Find text")),
            replacement: edit(w!("Replace with")),
            find: button(w!("Find next"), FIND_BUTTON),
            replace: button(w!("Replace"), REPLACE_BUTTON),
            all: button(w!("Replace all"), REPLACE_ALL_BUTTON),
            hide: button(w!("×"), HIDE_PANEL),
        }
    }

    fn handles(&self) -> [HWND; 8] {
        [
            self.query_label,
            self.replacement_label,
            self.query,
            self.replacement,
            self.find,
            self.replace,
            self.all,
            self.hide,
        ]
    }
}

struct Window {
    id: u64,
    hwnd: HWND,
    chrome: Chrome,
    edit_font: HFONT,
    ui_font: HFONT,
    tabs: Vec<Tab>,
    active: usize,
    controls: Controls,
    panel: Panel,
    notice: String,
    pending: usize,
    wrap: bool,
    zoom: usize,
    drag: Option<(usize, POINT)>,
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.edit_font);
            DeleteObject(self.ui_font);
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

    fn panel_height(&self) -> i32 {
        self.chrome.scale(match self.panel {
            Panel::Hidden => 0,
            Panel::Find | Panel::GoTo => 38,
            Panel::Replace => 72,
        })
    }

    fn layout(&self) {
        let client = client(self.hwnd);
        let s = |value| self.chrome.scale(value);
        let panel = self.panel != Panel::Hidden;
        let replace = self.panel == Panel::Replace;
        let bar = self.chrome.top();
        let panel_height = self.panel_height();
        let text_x = s(74);
        let close_x = client.right - s(43);
        let button_x = close_x - s(99);
        let query_width = (button_x - text_x - s(8)).max(1);
        let place = |hwnd, x, y, width, height, visible| unsafe {
            if visible {
                MoveWindow(hwnd, x, y, width, height, 1);
            }
            ShowWindow(hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
        };
        let row = bar + s(5);
        let second_row = row + s(34);
        let c = &self.controls;
        place(c.query_label, s(15), row, s(59), s(28), panel);
        place(
            c.replacement_label,
            s(15),
            second_row,
            s(59),
            s(28),
            replace,
        );
        place(c.query, text_x, row, query_width, s(28), panel);
        place(c.find, button_x, row, s(92), s(28), panel);
        place(c.hide, close_x, row, s(29), s(28), panel);
        place(
            c.replacement,
            text_x,
            second_row,
            (query_width - s(97)).max(1),
            s(28),
            replace,
        );
        place(
            c.replace,
            button_x - s(97),
            second_row,
            s(89),
            s(28),
            replace,
        );
        place(c.all, button_x, second_row, s(92), s(28), replace);
        if let Some(tab) = self.selected() {
            let y = bar + panel_height;
            place(
                tab.edit,
                0,
                y,
                client.right,
                (client.bottom - y - self.chrome.bottom()).max(0),
                true,
            );
        }
        refresh(self.hwnd);
    }

    fn activate(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if let Some(old) = self.selected() {
            unsafe { ShowWindow(old.edit, SW_HIDE) };
        }
        self.active = index;
        self.notice.clear();
        if self.tabs[index].viewing() && self.panel == Panel::Replace {
            self.panel = Panel::Hidden;
        }
        if self.panel == Panel::GoTo {
            self.panel = Panel::Hidden;
        }
        self.layout();
        self.focus_editor();
        self.update_title();
    }

    fn focus_editor(&self) {
        if let Some(tab) = self.selected() {
            unsafe { SetFocus(tab.edit) };
        }
    }

    fn update_title(&self) {
        let title = self.selected().map_or_else(
            || "Lightpad".to_owned(),
            |tab| {
                format!(
                    "{}{} — Lightpad",
                    if tab.dirty() { "● " } else { "" },
                    tab.label
                )
            },
        );
        unsafe { SetWindowTextW(self.hwnd, wide(title).as_ptr()) };
        refresh(self.hwnd);
    }

    fn paint(&self) {
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .map(|tab| crate::chrome::Tab {
                label: &tab.label,
                dirty: tab.dirty(),
            })
            .collect();
        let mut status = self.notice.clone();
        let mut detail = String::new();
        if let Some(tab) = self.selected() {
            if self.pending > 0 {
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
                        let (line, column) = editor::caret(tab.edit);
                        let range = editor::selection(tab.edit);
                        if range.end > range.start {
                            format!(
                                "Ln {line}, Col {column}     {} selected",
                                range.end - range.start
                            )
                        } else {
                            format!("Ln {line}, Col {column}")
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
            detail = format!(
                "{}    {}    {}    {}%",
                tab.language.label(),
                tab.format.label(),
                tab.format.eol_label(),
                self.zoom,
            );
        }
        self.chrome.paint(
            self.hwnd,
            &crate::chrome::View {
                tabs: &tabs,
                active: self.active,
                status: &status,
                detail: &detail,
                panel_height: self.panel_height(),
            },
        );
    }

    fn show_panel(&mut self, panel: Panel) {
        self.panel = panel;
        let large = self.selected().is_some_and(Tab::viewing);
        let (label, cue, button) = match panel {
            Panel::GoTo if large => (w!("Byte offset"), w!("Offset (0-based)"), w!("Go to byte")),
            Panel::GoTo => (w!("Line"), w!("Line number (1-based)"), w!("Go to line")),
            _ => (
                w!("Find"),
                w!("Find text (case-sensitive)"),
                w!("Find next"),
            ),
        };
        message(self.controls.query, EM_SETCUEBANNER, 1, cue as isize);
        unsafe {
            SetWindowTextW(self.controls.query_label, label);
            SetWindowTextW(self.controls.find, button);
            if panel == Panel::GoTo {
                SetWindowTextW(self.controls.query, w!(""));
            }
        }
        self.notice.clear();
        self.layout();
        if panel == Panel::Hidden {
            self.focus_editor();
        } else {
            unsafe { SetFocus(self.controls.query) };
            message(self.controls.query, EM_SETSEL, 0, -1);
        }
    }
}

struct App {
    instance: HINSTANCE,
    windows: Vec<Window>,
    next_id: u64,
    main_thread: u32,
    send: Sender<Job>,
    receive: Receiver<Job>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

pub fn run() {
    let mut app = match App::new() {
        Ok(app) => app,
        Err(error) => {
            alert(null_mut(), error);
            return;
        }
    };
    unsafe {
        let Some(window) = app.new_window(true, None) else {
            alert(null_mut(), "Lightpad couldn't open its main window.");
            return;
        };
        let paths = std::env::args_os().skip(1).map(PathBuf::from).collect();
        app.open_paths(window, paths);
        APP.with(|slot| slot.replace(Some(app)));
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            let consumed = with_app(|app| app.shortcut(&msg)).unwrap_or(false);
            if !consumed && msg.message != WORK_READY {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            with_app(App::finish_jobs);
        }
    }
}

fn with_app<T>(action: impl FnOnce(&mut App) -> T) -> Option<T> {
    APP.with(|slot| Some(action(slot.try_borrow_mut().ok()?.as_mut()?)))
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

fn alert(hwnd: HWND, text: &str) {
    unsafe {
        MessageBoxW(
            hwnd,
            wide(text).as_ptr(),
            w!("Lightpad"),
            MB_OK | MB_ICONWARNING,
        )
    };
}

fn refresh(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, null(), 0) };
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

fn font(chrome: &Chrome, face: *const u16, size: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -chrome.scale(size),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1,
            0,
            0,
            5,
            0,
            face,
        )
    }
}

fn load(path: &std::path::Path) -> io::Result<Loaded> {
    match document::open(path)? {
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
            let page = file.page(0)?;
            Ok(Loaded::View { file, page })
        }
    }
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
        lpstrFilter: w!("All files (*.*)\0*.*\0Text files (*.txt)\0*.txt\0\0"),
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

impl App {
    fn new() -> Result<Self, &'static str> {
        let (instance, main_thread) = unsafe {
            SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            if LoadLibraryExW(w!("Msftedit.dll"), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32)
                .is_null()
            {
                return Err("Lightpad couldn't load Windows Rich Edit.");
            }
            let instance = GetModuleHandleW(null());
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                hIcon: LoadIconW(null_mut(), IDI_APPLICATION),
                lpszClassName: w!("Lightpad.Main"),
                ..zeroed()
            };
            if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err("Lightpad couldn't register its window.");
            }
            (instance, GetCurrentThreadId())
        };
        let (send, receive) = mpsc::channel();
        Ok(Self {
            instance,
            windows: Vec::new(),
            next_id: 1,
            main_thread,
            send,
            receive,
        })
    }

    fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn index(&self, hwnd: HWND) -> Option<usize> {
        self.windows.iter().position(|window| window.hwnd == hwnd)
    }

    fn new_window(&mut self, blank: bool, at: Option<POINT>) -> Option<usize> {
        let (x, y) = at.map_or((CW_USEDEFAULT, CW_USEDEFAULT), |point| {
            (point.x - 140, point.y - 22)
        });
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                w!("Lightpad.Main"),
                w!("Lightpad"),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                x,
                y,
                1060,
                720,
                null_mut(),
                null_mut(),
                self.instance,
                null(),
            )
        };
        if hwnd.is_null() {
            return None;
        }
        let chrome = Chrome::new(unsafe { GetDpiForWindow(hwnd) }.max(96));
        let edit_font = font(&chrome, w!("Consolas"), 16);
        let ui_font = font(&chrome, w!("Segoe UI"), 14);
        let controls = Controls::new(hwnd, self.instance);
        unsafe {
            DragAcceptFiles(hwnd, 1);
            // Windows honors these caption colors when supported by the desktop theme.
            let caption = crate::chrome::rgb(245, 244, 239);
            DwmSetWindowAttribute(hwnd, 35, &caption as *const _ as _, size_of::<u32>() as u32);
        }
        for control in controls.handles() {
            message(control, WM_SETFONT, ui_font as usize, 1);
        }
        let id = self.id();
        let index = self.windows.len();
        self.windows.push(Window {
            id,
            hwnd,
            chrome,
            edit_font,
            ui_font,
            tabs: Vec::new(),
            active: 0,
            controls,
            panel: Panel::Hidden,
            notice: String::new(),
            pending: 0,
            wrap: false,
            zoom: 100,
            drag: None,
        });
        if blank {
            self.new_tab(index, None);
        }
        unsafe {
            ShowWindow(
                hwnd,
                if cfg!(test) {
                    SW_SHOWNOACTIVATE
                } else {
                    SW_SHOWNORMAL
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
        let edit = editor::create(
            window.hwnd,
            self.instance,
            window.edit_font,
            window.chrome.scale(17),
        );
        if edit.is_null() {
            alert(window.hwnd, "Lightpad couldn't create a text buffer.");
            return false;
        }
        let mut tab = Tab {
            id,
            edit,
            path: None,
            label: "Untitled".into(),
            format: FileFormat::default(),
            language: Language::Plain,
            mode: Mode::Edit { stamp: None },
            reload_token: 0,
            formatting: false,
        };
        if let Some((path, loaded)) = loaded {
            fill_tab(&mut tab, path, loaded);
        }
        editor::set_view(edit, window.wrap, window.zoom);
        window.tabs.push(tab);
        window.activate(window.tabs.len() - 1);
        true
    }

    fn open_paths(&mut self, index: usize, paths: Vec<PathBuf>) {
        self.open_into(index, paths, None);
    }

    fn open_into(&mut self, index: usize, mut paths: Vec<PathBuf>, replace: Option<(u64, u64)>) {
        if paths.is_empty() {
            return;
        }
        let window = &mut self.windows[index];
        let id = window.id;
        if replace.is_none() {
            paths.retain(|path| {
                if let Some(index) = window
                    .tabs
                    .iter()
                    .position(|tab| tab.path.as_ref() == Some(path))
                {
                    window.activate(index);
                    false
                } else {
                    true
                }
            });
        }
        if paths.is_empty() {
            return;
        }
        window.pending += paths.len();
        refresh(window.hwnd);
        let send = self.send.clone();
        let ui = self.main_thread;
        thread::spawn(move || {
            for path in paths {
                let data = load(&path);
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
                unsafe { PostThreadMessageW(ui, WORK_READY, 0, 0) };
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
                            refresh(origin.hwnd);
                        }
                        for window in &mut self.windows {
                            let Some(tab) = window.tabs.iter_mut().find(|tab| tab.id == tab_id)
                            else {
                                continue;
                            };
                            if tab.reload_token == token && !tab.dirty() {
                                match data {
                                    Ok(loaded) => fill_tab(tab, path, loaded),
                                    Err(error) => alert(
                                        window.hwnd,
                                        &format!("Couldn't reload {}.\n\n{error}", path.display()),
                                    ),
                                }
                                window.update_title();
                            }
                            break;
                        }
                        continue;
                    }
                    let Some(index) = self.windows.iter().position(|entry| entry.id == window)
                    else {
                        continue;
                    };
                    self.windows[index].pending = self.windows[index].pending.saturating_sub(1);
                    match data {
                        Ok(loaded) => {
                            let window = &mut self.windows[index];
                            if let Some(tab_index) = window
                                .tabs
                                .iter()
                                .position(|tab| tab.path.as_ref() == Some(&path))
                            {
                                window.activate(tab_index);
                                continue;
                            }
                            if window.tabs.len() == 1
                                && window.selected().is_some_and(|tab| {
                                    tab.path.is_none()
                                        && !tab.dirty()
                                        && editor::length(tab.edit) == 0
                                })
                            {
                                fill_tab(window.selected_mut().unwrap(), path, loaded);
                                window.update_title();
                                window.focus_editor();
                            } else {
                                self.new_tab(index, Some((path, loaded)));
                            }
                        }
                        Err(error) => alert(
                            self.windows[index].hwnd,
                            &format!("Couldn't open {}.\n\n{error}", path.display()),
                        ),
                    }
                    refresh(self.windows[index].hwnd);
                }
                Job::Searched {
                    tab: id,
                    file,
                    result,
                    query,
                } => {
                    for window in &mut self.windows {
                        let Some(tab) = window.tabs.iter_mut().find(|tab| tab.id == id) else {
                            continue;
                        };
                        let Mode::View { file: slot, .. } = &mut tab.mode else {
                            break;
                        };
                        // A reload can replace the underlying file while an old search completes.
                        if slot.is_some() {
                            break;
                        }
                        *slot = Some(file);
                        match result {
                            Ok(Some(offset)) => match show_page(tab, offset, PageMove::Jump) {
                                Ok(()) => {
                                    if let Some(found) = editor::find(tab.edit, &query, 0, -1, true)
                                    {
                                        editor::select(tab.edit, found.start, found.end, true);
                                    }
                                    if let Mode::View { match_end, .. } = &mut tab.mode {
                                        let bytes = if tab.format.label().starts_with("UTF-16") {
                                            query.encode_utf16().count() * 2
                                        } else {
                                            query.len()
                                        };
                                        *match_end = Some((query, offset + bytes as u64));
                                    }
                                    window.notice = format!("Match at byte {offset}");
                                }
                                Err(error) => alert(window.hwnd, &error.to_string()),
                            },
                            Ok(None) => window.notice = "No matches".into(),
                            Err(error) => alert(window.hwnd, &error.to_string()),
                        }
                        refresh(window.hwnd);
                        break;
                    }
                }
                Job::Formatted {
                    tab: id,
                    language,
                    before,
                    result,
                } => {
                    for window in &mut self.windows {
                        let Some(tab) = window.tabs.iter_mut().find(|tab| tab.id == id) else {
                            continue;
                        };
                        tab.formatting = false;
                        let edit = tab.edit;
                        if tab.viewing() || tab.language != language || editor::text(edit) != before
                        {
                            window.notice = "The document changed while formatting".into();
                        } else {
                            match result {
                                Ok(after) if before == after => {
                                    window.notice = "Document already formatted".into()
                                }
                                Ok(after) => {
                                    let caret = editor::selection(edit);
                                    editor::select(edit, 0, -1, false);
                                    editor::replace(edit, &after);
                                    let offset = caret.start.min(editor::length(edit));
                                    editor::select(edit, offset, offset, true);
                                    window.notice = "Document formatted".into();
                                }
                                Err(error) => alert(window.hwnd, &error),
                            }
                        }
                        window.update_title();
                        break;
                    }
                }
            }
        }
    }

    fn save(&mut self, index: usize, tab_index: usize, save_as: bool) -> bool {
        let window = &self.windows[index];
        let tab = &window.tabs[tab_index];
        let Mode::Edit { stamp } = &tab.mode else {
            return false;
        };
        let chosen = if save_as || tab.path.is_none() {
            file_dialog(
                window.hwnd,
                true,
                Some(if tab.path.is_none() {
                    "Untitled.txt"
                } else {
                    &tab.label
                }),
            )
            .into_iter()
            .next()
        } else if !tab.dirty() {
            return true;
        } else {
            tab.path.clone()
        };
        let Some(path) = chosen else { return false };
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
            alert(window.hwnd, "That file is already open in another tab.");
            return false;
        }
        let expected = if same_target { stamp.as_ref() } else { None };
        let body = editor::text(tab.edit);
        match document::save(&path, &body, tab.format, expected) {
            Ok(stamp) => {
                let window = &mut self.windows[index];
                let tab = &mut window.tabs[tab_index];
                if !same_target {
                    tab.language = Language::detect(&path);
                }
                tab.label = file_label(&path);
                tab.path = Some(path);
                tab.mode = Mode::Edit { stamp: Some(stamp) };
                tab.reload_token += 1;
                message(tab.edit, EM_SETMODIFY, 0, 0);
                window.notice = format!("Saved {}", tab.label);
                window.update_title();
                true
            }
            Err(error) => {
                alert(
                    window.hwnd,
                    &format!("Couldn't save {}.\n\n{error}", path.display()),
                );
                false
            }
        }
    }

    fn confirm_close(&mut self, index: usize, tab_index: usize) -> bool {
        let window = &self.windows[index];
        let tab = &window.tabs[tab_index];
        if !tab.dirty() {
            return true;
        }
        let prompt = wide(format!("Save changes to {}?", tab.label));
        match unsafe {
            MessageBoxW(
                window.hwnd,
                prompt.as_ptr(),
                w!("Lightpad"),
                MB_YESNOCANCEL | MB_ICONQUESTION,
            )
        } {
            IDYES => self.save(index, tab_index, false),
            IDNO => true,
            _ => false,
        }
    }

    fn close_tab(&mut self, index: usize, tab_index: usize) {
        if tab_index >= self.windows[index].tabs.len() || !self.confirm_close(index, tab_index) {
            return;
        }
        let window = &mut self.windows[index];
        let removed = window.tabs.remove(tab_index);
        unsafe { DestroyWindow(removed.edit) };
        if window.tabs.is_empty() {
            self.new_tab(index, None);
        } else {
            let next = window
                .active
                .saturating_sub(usize::from(tab_index < window.active))
                .min(window.tabs.len() - 1);
            window.activate(next);
        }
    }

    fn close_window(&mut self, index: usize) {
        for tab in 0..self.windows[index].tabs.len() {
            if !self.confirm_close(index, tab) {
                return;
            }
        }
        self.destroy_window(index);
    }

    fn destroy_window(&mut self, index: usize) {
        let window = self.windows.remove(index);
        unsafe {
            DestroyWindow(window.hwnd);
            if self.windows.is_empty() {
                PostQuitMessage(0);
            }
        }
    }

    fn move_tab(&mut self, from: usize, tab_index: usize, to: usize, insert: Option<usize>) {
        if tab_index >= self.windows[from].tabs.len() {
            return;
        }
        if from == to {
            if let Some(target) = insert.filter(|target| *target != tab_index) {
                let window = &mut self.windows[from];
                let tab = window.tabs.remove(tab_index);
                let target = target.min(window.tabs.len());
                window.tabs.insert(target, tab);
                window.activate(target);
            }
            return;
        }
        let edit = self.windows[from].tabs[tab_index].edit;
        unsafe { ShowWindow(edit, SW_HIDE) };
        if unsafe { SetParent(edit, self.windows[to].hwnd) }.is_null() {
            self.windows[from].layout();
            alert(
                self.windows[from].hwnd,
                "Lightpad couldn't move the tab to that window.",
            );
            return;
        }
        let tab = self.windows[from].tabs.remove(tab_index);
        let target = &mut self.windows[to];
        let new_index = insert.unwrap_or(target.tabs.len()).min(target.tabs.len());
        if target.active >= new_index && !target.tabs.is_empty() {
            target.active += 1;
        }
        editor::set_font(edit, target.edit_font, target.chrome.scale(17));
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
            self.move_tab(index, tab, to, None);
            if self
                .windows
                .get(to)
                .is_some_and(|window| window.tabs.is_empty())
            {
                self.destroy_window(to);
            }
        }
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
            let window = &self.windows[target];
            let hit = window.chrome.hit(
                client(hovered).right,
                local.x,
                local.y,
                window.tabs.len(),
                window.active,
            );
            let before = match hit {
                Hit::Tab(tab) | Hit::Close(tab) => Some(tab),
                _ => None,
            };
            if target != index || local.y < window.chrome.top() {
                self.move_tab(index, tab, target, before);
            } else if local.y > window.chrome.top() + window.chrome.scale(32) {
                self.detach(index, tab, Some(point));
            }
        } else {
            self.detach(index, tab, Some(point));
        }
    }

    fn go_to(&mut self, index: usize) {
        let window = &mut self.windows[index];
        let query = ui_text(window.controls.query);
        let Ok(value) = query.trim().parse::<u64>() else {
            window.notice = "Enter a number".into();
            refresh(window.hwnd);
            return;
        };
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.viewing() {
            if let Err(error) = show_page(tab, value, PageMove::Jump) {
                alert(window.hwnd, &error.to_string());
                return;
            }
        } else if let Ok(line) = i32::try_from(value) {
            if line == 0 {
                window.notice = "Line numbers start at 1".into();
                refresh(window.hwnd);
                return;
            }
            let offset = message(tab.edit, EM_LINEINDEX, (line - 1) as usize, 0) as i32;
            if offset < 0 {
                window.notice = "Line is outside the document".into();
                refresh(window.hwnd);
                return;
            }
            editor::select(tab.edit, offset, offset, true);
        } else {
            window.notice = "Line is outside the document".into();
            refresh(window.hwnd);
            return;
        }
        window.show_panel(Panel::Hidden);
    }

    fn find(&mut self, index: usize, forward: bool) {
        let window = &mut self.windows[index];
        let query = ui_text(window.controls.query);
        if query.is_empty() {
            window.show_panel(Panel::Find);
            return;
        }
        let Some(tab) = window.selected_mut() else {
            return;
        };
        let id = tab.id;
        if let Mode::View {
            file,
            start,
            match_end,
            cancelled,
            ..
        } = &mut tab.mode
        {
            if !forward {
                window.notice = "Large files support forward search".into();
                refresh(window.hwnd);
                return;
            }
            let Some(mut source) = file.take() else {
                return;
            };
            let offset = match_end
                .as_ref()
                .filter(|(last, _)| *last == query)
                .map_or(*start, |(_, end)| *end);
            let send = self.send.clone();
            let ui = self.main_thread;
            let cancelled = Arc::clone(cancelled);
            window.notice.clear();
            refresh(window.hwnd);
            thread::spawn(move || {
                let stopped = || cancelled.load(Ordering::Relaxed);
                let result = source.find(&query, offset, stopped).and_then(|result| {
                    if result.is_none() && offset > 0 {
                        source.find(&query, 0, stopped)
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
                    })
                    .is_ok()
                {
                    unsafe { PostThreadMessageW(ui, WORK_READY, 0, 0) };
                }
            });
            return;
        }

        let edit = tab.edit;
        let caret = editor::selection(edit);
        let found = if forward {
            editor::find(edit, &query, caret.end, -1, true)
                .or_else(|| editor::find(edit, &query, 0, caret.end, true))
        } else {
            editor::find(edit, &query, caret.start, 0, false)
                .or_else(|| editor::find(edit, &query, editor::length(edit), caret.start, false))
        };
        if let Some(found) = found {
            editor::select(edit, found.start, found.end, true);
            window.notice = "Match selected".into();
        } else {
            window.notice = "No matches".into();
        }
        refresh(window.hwnd);
    }

    fn format(&mut self, index: usize) {
        let window = &mut self.windows[index];
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.viewing() || tab.formatting {
            return;
        }
        tab.formatting = true;
        let id = tab.id;
        let language = tab.language;
        let before = editor::text(tab.edit);
        let send = self.send.clone();
        let ui = self.main_thread;
        refresh(window.hwnd);
        thread::spawn(move || {
            let result = format::format_document(language, &before).and_then(|result| {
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
                    result,
                })
                .is_ok()
            {
                unsafe { PostThreadMessageW(ui, WORK_READY, 0, 0) };
            }
        });
    }

    fn replace_query(&mut self, index: usize, all: bool) {
        let window = &mut self.windows[index];
        let query = ui_text(window.controls.query);
        let replacement = ui_text(window.controls.replacement);
        let Some(tab) = window.selected() else { return };
        if query.is_empty() || tab.viewing() {
            return;
        }
        let edit = tab.edit;
        if all {
            let source = editor::text(edit);
            let count = source.matches(&query).count();
            if count > 0 && query != replacement {
                let expansion = replacement.len().saturating_sub(query.len());
                if source.len().saturating_add(count.saturating_mul(expansion)) > editor::EDIT_LIMIT
                {
                    alert(
                        window.hwnd,
                        "The replacement would exceed Lightpad's editable buffer limit.",
                    );
                    return;
                }
                let output = source.replace(&query, &replacement);
                editor::select(edit, 0, -1, false);
                editor::replace(edit, &output);
            }
            window.notice = format!("{count} matches");
            window.update_title();
        } else {
            let selected = editor::selection(edit);
            if selected.start < selected.end
                && editor::find(edit, &query, selected.start, selected.end, true) == Some(selected)
            {
                editor::replace(edit, &replacement);
                window.update_title();
            }
            self.find(index, true);
        }
    }
}

fn file_label(path: &std::path::Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

fn paths_match(left: &std::path::Path, right: &std::path::Path) -> bool {
    left == right
        || std::fs::canonicalize(left)
            .ok()
            .zip(std::fs::canonicalize(right).ok())
            .is_some_and(|(left, right)| left == right)
}

fn fill_tab(tab: &mut Tab, path: PathBuf, loaded: Loaded) {
    tab.label = file_label(&path);
    tab.language = Language::detect(&path);
    tab.path = Some(path);
    match loaded {
        Loaded::Text {
            text,
            format,
            stamp,
        } => {
            tab.format = format;
            tab.mode = Mode::Edit { stamp: Some(stamp) };
            editor::load(tab.edit, &text, false);
        }
        Loaded::View { file, page } => {
            tab.format = file.format();
            let total = file.len();
            tab.mode = Mode::View {
                file: Some(file),
                start: page.start,
                end: page.end,
                total,
                back: VecDeque::new(),
                match_end: None,
                cancelled: Arc::new(AtomicBool::new(false)),
            };
            editor::load(tab.edit, &page.text, true);
        }
    }
}

enum PageMove {
    Next,
    Previous,
    Jump,
}

fn show_page(tab: &mut Tab, offset: u64, direction: PageMove) -> io::Result<()> {
    let Mode::View {
        file: Some(file),
        start,
        end,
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
    editor::load(tab.edit, &page.text, true);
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

impl App {
    fn menu(&mut self, index: usize, point: POINT, tab_menu: bool) {
        use Action::*;
        let window = &self.windows[index];
        let Some(tab) = window.selected() else { return };
        let editable = if tab.viewing() { MF_GRAYED } else { 0 };
        let menu = Popup::new();

        if !tab_menu {
            let file = Popup::new();
            file.action(New, "New tab\tCtrl+N", 0);
            file.action(NewWindow, "New window\tCtrl+Shift+N", 0);
            file.action(Open, "Open…\tCtrl+O", 0);
            file.separator();
            file.action(Save, "Save\tCtrl+S", editable);
            file.action(SaveAs, "Save as…\tCtrl+Shift+S", editable);
            file.action(
                Reload,
                "Reload from disk\tF5",
                if tab.path.is_none() { MF_GRAYED } else { 0 },
            );
            menu.submenu("File", file);

            let edit = Popup::new();
            for (action, label, flags) in [
                (Undo, "Undo\tCtrl+Z", editable),
                (Redo, "Redo\tCtrl+Y", editable),
                (Cut, "Cut\tCtrl+X", editable),
                (Copy, "Copy\tCtrl+C", 0),
                (Paste, "Paste\tCtrl+V", editable),
                (SelectAll, "Select all\tCtrl+A", 0),
                (Find, "Find…\tCtrl+F", 0),
                (Replace, "Replace…\tCtrl+H", editable),
                (NextMatch, "Find next\tF3", 0),
                (PrevMatch, "Find previous\tShift+F3", editable),
                (
                    GoTo,
                    if tab.viewing() {
                        "Go to byte…\tCtrl+G"
                    } else {
                        "Go to line…\tCtrl+G"
                    },
                    0,
                ),
                (Format, "Format document\tAlt+Shift+F", editable),
            ] {
                edit.action(action, label, flags);
            }
            let languages = Popup::new();
            for (index, language) in LANGUAGES.iter().enumerate() {
                languages.item(
                    LANGUAGE_FIRST + index as u32,
                    language.label(),
                    if *language == tab.language {
                        MF_CHECKED
                    } else {
                        0
                    },
                );
            }
            edit.submenu("Language", languages);
            menu.submenu("Edit", edit);

            let view = Popup::new();
            view.action(Wrap, "Word wrap", if window.wrap { MF_CHECKED } else { 0 });
            view.action(ZoomIn, "Zoom in\tCtrl++", 0);
            view.action(ZoomOut, "Zoom out\tCtrl+-", 0);
            view.action(ZoomReset, "Reset zoom\tCtrl+0", 0);
            if tab.viewing() {
                view.separator();
                view.action(PrevPage, "Previous page\tAlt+Left", 0);
                view.action(NextPage, "Next page\tAlt+Right", 0);
            }
            menu.submenu("View", view);
        }

        let tabs = if tab_menu { None } else { Some(Popup::new()) };
        let commands = tabs.as_ref().unwrap_or(&menu);
        commands.action(Detach, "Detach tab\tCtrl+Shift+D", 0);
        if self.windows.len() > 1 {
            let move_to = Popup::new();
            for (target, window) in self.windows.iter().enumerate() {
                if target != index && target < (TAB_FIRST - MOVE_FIRST) as usize {
                    let title = window
                        .selected()
                        .map_or("Lightpad", |tab| tab.label.as_str());
                    move_to.item(
                        MOVE_FIRST + target as u32,
                        &format!("Window {} · {title}", target + 1),
                        0,
                    );
                }
            }
            commands.submenu("Move tab to window", move_to);
        }
        if !tab_menu {
            commands.separator();
            for (i, tab) in window
                .tabs
                .iter()
                .enumerate()
                .take((LANGUAGE_FIRST - TAB_FIRST) as usize)
            {
                commands.item(
                    TAB_FIRST + i as u32,
                    &tab.label.replace('&', "&&"),
                    if window.active == i { MF_CHECKED } else { 0 },
                );
            }
            commands.separator();
        }
        commands.action(CloseTab, "Close tab\tCtrl+W", 0);
        if let Some(tabs) = tabs {
            menu.submenu("Tabs", tabs);
            menu.separator();
            menu.action(About, "About Lightpad", 0);
        }
        let result = menu.show(window.hwnd, point);
        if let Some(action) = Action::from_id(result) {
            self.action(index, action);
        } else if (MOVE_FIRST..TAB_FIRST).contains(&result) {
            let to = (result - MOVE_FIRST) as usize;
            if to < self.windows.len() {
                self.move_tab(index, self.windows[index].active, to, None);
            }
        } else if (TAB_FIRST..LANGUAGE_FIRST).contains(&result) {
            self.windows[index].activate((result - TAB_FIRST) as usize);
        } else if let Some(language) = result
            .checked_sub(LANGUAGE_FIRST)
            .and_then(|id| LANGUAGES.get(id as usize))
        {
            let window = &mut self.windows[index];
            if let Some(tab) = window.selected_mut() {
                tab.language = *language;
            }
            refresh(window.hwnd);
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
                let paths = file_dialog(self.windows[index].hwnd, false, None);
                self.open_paths(index, paths);
            }
            Save | SaveAs => {
                if self.windows[index]
                    .selected()
                    .is_some_and(|tab| !tab.viewing())
                {
                    self.save(index, active, matches!(action, SaveAs));
                }
            }
            CloseTab => self.close_tab(index, active),
            Detach => {
                if self.windows[index].selected().is_some() {
                    self.detach(index, active, None);
                }
            }
            NextMatch | PrevMatch => self.find(index, matches!(action, NextMatch)),
            Reload => {
                let window = &mut self.windows[index];
                let hwnd = window.hwnd;
                if let Some(tab) = window.selected_mut() {
                    let Some(path) = tab.path.clone() else { return };
                    if tab.dirty() {
                        alert(hwnd, "Save your changes before reloading this tab.");
                        return;
                    }
                    if matches!(tab.mode, Mode::View { file: None, .. }) {
                        return;
                    }
                    tab.reload_token += 1;
                    let target = (tab.id, tab.reload_token);
                    self.open_into(index, vec![path], Some(target));
                }
            }
            Format => self.format(index),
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
                            }
                            Redo if !viewing => {
                                message(edit, editor::REDO, 0, 0);
                            }
                            Cut if !viewing => {
                                message(edit, WM_CUT, 0, 0);
                            }
                            Copy => {
                                message(edit, WM_COPY, 0, 0);
                            }
                            Paste if !viewing => {
                                message(edit, WM_PASTE, 0, 0);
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
                            ZoomOut => window.zoom = (window.zoom - 10).max(50),
                            ZoomReset => window.zoom = 100,
                            _ => {}
                        }
                        for tab in &window.tabs {
                            editor::set_view(tab.edit, window.wrap, window.zoom);
                        }
                        refresh(window.hwnd);
                    }
                    NextPage | PrevPage => {
                        let tab = window.selected_mut().unwrap();
                        if let Mode::View {
                            file: Some(_),
                            start,
                            end,
                            total,
                            back,
                            ..
                        } = &mut tab.mode
                        {
                            let forward = matches!(action, NextPage);
                            let next = if forward {
                                (*end < *total).then_some(*end)
                            } else {
                                back.back().copied().or_else(|| {
                                    (*start > 0).then_some(start.saturating_sub(PAGE_BYTES))
                                })
                            };
                            if let Some(next) = next {
                                let direction = if forward {
                                    PageMove::Next
                                } else {
                                    PageMove::Previous
                                };
                                match show_page(tab, next, direction) {
                                    Ok(()) => {
                                        window.notice.clear();
                                    }
                                    Err(error) => alert(window.hwnd, &error.to_string()),
                                }
                            }
                        }
                        refresh(window.hwnd);
                    }
                    About => unsafe {
                        MessageBoxW(
                            window.hwnd,
                            w!(
                                "Lightpad 0.1.0\nA native Windows text editor built with Rust.\n\nFiles above 8 MiB open in the read-only paged viewer."
                            ),
                            w!("About Lightpad"),
                            MB_OK | MB_ICONINFORMATION,
                        );
                    },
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
        let in_panel = [window.controls.query, window.controls.replacement].contains(&msg.hwnd);
        if key == VK_ESCAPE && window.panel != Panel::Hidden {
            window.show_panel(Panel::Hidden);
            return true;
        }
        if key == VK_RETURN && in_panel {
            match window.panel {
                Panel::GoTo => self.go_to(index),
                Panel::Replace if msg.hwnd == window.controls.replacement => {
                    self.replace_query(index, false)
                }
                _ => self.find(index, !shift),
            }
            return true;
        }
        if control && key == VK_TAB && !window.tabs.is_empty() {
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
        use Action::*;
        let action = match (control, shift, alt, key) {
            (true, false, false, 78) => New,
            (true, true, false, 78) => NewWindow,
            (true, false, false, 79) => Open,
            (true, false, false, 83) => Save,
            (true, true, false, 83) => SaveAs,
            (true, _, false, 87) => CloseTab,
            (true, true, false, 68) => Detach,
            (true, _, false, 70) => Find,
            (true, _, false, 72) => Replace,
            (true, _, false, 71) => GoTo,
            (true, _, false, 90) if !in_panel => {
                if shift {
                    Redo
                } else {
                    Undo
                }
            }
            (true, _, false, 89) if !in_panel => Redo,
            (false, true, true, 70) => Format,
            (false, _, false, VK_F3) => {
                if shift {
                    PrevMatch
                } else {
                    NextMatch
                }
            }
            (false, _, false, VK_F5) => Reload,
            (true, _, false, VK_OEM_PLUS | VK_ADD) => ZoomIn,
            (true, _, false, VK_OEM_MINUS | VK_SUBTRACT) => ZoomOut,
            (true, _, false, 48) => ZoomReset,
            (false, _, true, VK_LEFT) => PrevPage,
            (false, _, true, VK_RIGHT) => NextPage,
            (false, _, false, VK_F10) => {
                let x = client(hwnd).right - window.chrome.scale(18);
                let y = window.chrome.scale(48);
                self.menu(index, POINT { x, y }, false);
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
        for tab in &window.tabs {
            editor::set_font(tab.edit, edit_font, window.chrome.scale(17));
        }
        for control in window.controls.handles() {
            message(control, WM_SETFONT, ui_font as usize, 1);
        }
        unsafe {
            DeleteObject(std::mem::replace(&mut window.edit_font, edit_font));
            DeleteObject(std::mem::replace(&mut window.ui_font, ui_font));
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
    }

    fn window_message(&mut self, index: usize, id: u32, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
        let hwnd = self.windows[index].hwnd;
        let x = l as i16 as i32;
        let y = (l >> 16) as i16 as i32;
        match id {
            WM_PAINT => self.windows[index].paint(),
            WM_ERASEBKGND => return Some(1),
            WM_SIZE => self.windows[index].layout(),
            WM_DPICHANGED => {
                self.change_dpi(index, w as u16 as u32, unsafe { &*(l as *const RECT) })
            }
            WM_SETFOCUS => self.windows[index].focus_editor(),
            WM_CLOSE => self.close_window(index),
            WM_CAPTURECHANGED => self.windows[index].drag = None,
            WM_LBUTTONUP => self.drop_tab(index, x, y),
            WM_LBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONUP => {
                let window = &self.windows[index];
                let hit =
                    window
                        .chrome
                        .hit(client(hwnd).right, x, y, window.tabs.len(), window.active);
                match (id, hit) {
                    (WM_LBUTTONDOWN, Hit::New) => self.action(index, Action::New),
                    (WM_LBUTTONDOWN, Hit::Open) => self.action(index, Action::Open),
                    (WM_LBUTTONDOWN, Hit::Menu) => {
                        let window = &self.windows[index];
                        self.menu(
                            index,
                            POINT {
                                x: client(hwnd).right - window.chrome.scale(44),
                                y: window.chrome.scale(47),
                            },
                            false,
                        );
                    }
                    (WM_LBUTTONDOWN, Hit::Close(tab))
                    | (WM_MBUTTONUP, Hit::Tab(tab) | Hit::Close(tab)) => self.close_tab(index, tab),
                    (WM_LBUTTONDOWN, Hit::Tab(tab)) => {
                        self.windows[index].activate(tab);
                        self.windows[index].drag = Some((tab, POINT { x, y }));
                        unsafe { SetCapture(hwnd) };
                    }
                    (WM_RBUTTONUP, Hit::Tab(tab) | Hit::Close(tab)) => {
                        self.windows[index].activate(tab);
                        self.menu(index, POINT { x, y }, true);
                    }
                    _ => {}
                }
            }
            WM_COMMAND => {
                let id = w as u16 as u32;
                match id {
                    FIND_BUTTON if self.windows[index].panel == Panel::GoTo => self.go_to(index),
                    FIND_BUTTON => self.find(index, true),
                    REPLACE_BUTTON => self.replace_query(index, false),
                    REPLACE_ALL_BUTTON => self.replace_query(index, true),
                    HIDE_PANEL => self.windows[index].show_panel(Panel::Hidden),
                    _ if (w >> 16) as u16 as u32 == EN_CHANGE => {
                        let window = &mut self.windows[index];
                        if window.selected().is_some_and(|tab| tab.edit as isize == l) {
                            window.notice.clear();
                            window.update_title();
                        }
                    }
                    _ => {}
                }
            }
            WM_NOTIFY if l != 0 => {
                let header = unsafe { &*(l as *const NMHDR) };
                if header.code == editor::SEL_CHANGE {
                    refresh(hwnd);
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

unsafe extern "system" fn window_proc(hwnd: HWND, id: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if id == WM_GETMINMAXINFO && l != 0 {
        let info = unsafe { &mut *(l as *mut MINMAXINFO) };
        let chrome = Chrome::new(unsafe { GetDpiForWindow(hwnd) }.max(96));
        info.ptMinTrackSize.x = chrome.scale(515);
        info.ptMinTrackSize.y = chrome.scale(340);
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
        let found = editor::find(edit, "42", 0, -1, true).unwrap();
        editor::select(edit, found.start, found.end, true);
        editor::replace(edit, "43");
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
        assert!(app.save(main, 1, false));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            changed.replace('\n', "\r\n")
        );

        app.windows[main].show_panel(Panel::Find);
        unsafe { SetWindowTextW(app.windows[main].controls.query, w!("emoji")) };
        app.find(main, true);
        let front = editor::selection(edit);
        assert_eq!(front.end - front.start, 5);
        app.windows[main].show_panel(Panel::GoTo);
        unsafe { SetWindowTextW(app.windows[main].controls.query, w!("2")) };
        app.go_to(main);
        assert_eq!(editor::caret(edit), (2, 1));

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
        app.action(main, Action::NextPage);
        let tab = app.windows[main].selected_mut().unwrap();
        show_page(tab, 200, PageMove::Jump).unwrap();
        app.action(main, Action::PrevPage);
        assert!(matches!(
            app.windows[main].selected().unwrap().mode,
            Mode::View { start: 0, .. }
        ));

        app.destroy_window(main);
    }
}
