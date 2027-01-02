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
        DataExchange::{COPYDATASTRUCT, GetClipboardSequenceNumber},
        LibraryLoader::*,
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
        self, Encoding, Eol, FileFormat, Followed, Language, LargeFile, Opened, PAGE_BYTES, Page,
        Stamp,
    },
    edit_ops,
    editor::{self, message, wide},
    format::{self, Diagnostic, FormatOptions, Indent},
    highlight::{self, HighlightSpan},
    markdown_preview::{self, RenderOptions, Rendered},
    multi_cursor::Outcome,
    picker::{self, PickerItem},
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
mod crash;
mod describe;
mod dialogs;
mod dialogs_custom;
mod flows;
mod handoff;
mod input;
mod inspect;
mod jobs;
mod lifecycle;
mod menus;
mod messages;
mod paging;
mod panes;
mod runtime;
mod save;
mod search_results;
mod search_ui;
mod session_flow;
mod state;
mod tabs;
mod validation;
mod win32_util;
mod worker;

use chrome_view::*;
#[cfg(test)]
use crash::emergency_flush_from_registry;
use crash::{set_crash_owns_session, sync_dirty_tab, unregister_dirty_tab};
#[cfg(test)]
use dialogs::TestModalUi;
use dialogs::{ModalUi, Win32ModalUi, format_copy_toast};
use flows::*;
#[cfg(test)]
use handoff::parse_launch_args;
use handoff::{SingleInstanceGuard, end_session_message};
#[cfg(test)]
use input::*;
use inspect::*;
use jobs::Job;
use menus::{MenuKind, Popup, TopMenuSwitchHook, take_next_top_menu};
#[cfg(test)]
use paging::show_page;
use paging::{DiskCheck, PageMatch, PageMove, PageRead, PageThen, format_view_slice, put_page};
use panes::{ComparedText, DiffStep, Follow, SplitMode, TextRev};
pub use runtime::run;
use runtime::{APP, EN_CHANGE_HIT, EN_CHANGE_PROBE, PENDING_HANDOFFS, probe_en_change, with_app};
use save::*;
use search_results::{MatchTarget, SearchHit, SearchResults, select_match};
#[cfg(test)]
use search_ui::InputHistory;
use search_ui::{Controls, Panel, TabSearchState};
#[cfg(test)]
use state::TestHooks;
use state::{ActiveRequest, App, RecoveryCloseChoice, RequestKind, SearchOptionKind, Window};
#[cfg(test)]
use tabs::load;
use tabs::{
    DraftFile, Loaded, Mode, ReloadSpec, Restored, Tab, file_label, fill_draft_tab, fill_tab,
    restored_text,
};
use validation::*;
use win32_util::{
    apply_tab_width, client, copy_to_clipboard, font, percent_decode, refresh, ui_text,
};
#[cfg(test)]
use win32_util::{needs_lazy_hwnd, should_clear_split_clone};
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
    static LOAD_ATTEMPTS: Cell<usize> = const { Cell::new(0) };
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

#[cfg(test)]
mod tests;
