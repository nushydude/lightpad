use std::{cell::RefCell, collections::HashMap, path::Path};
#[cfg(not(test))]
use std::{
    path::PathBuf,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::IsWindow};

use super::{editor, session, tabs::Tab};
#[cfg(not(test))]
use super::{editor::wide, update};

thread_local! {
    /// UI-thread registry of dirty, unpersisted `(tab_id -> edit_hwnd)` pairs for panic-hook
    /// emergency flush without borrowing `APP` (which may already be mutably borrowed).
    static DIRTY_TABS: RefCell<HashMap<u64, HWND>> = RefCell::new(HashMap::new());
}

pub(super) fn sync_dirty_tab(tab: &Tab) {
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

pub(super) fn unregister_dirty_tab(tab_id: u64) {
    let _ = DIRTY_TABS.try_with(|map| {
        if let Ok(mut map) = map.try_borrow_mut() {
            map.remove(&tab_id);
        }
    });
}

pub(super) fn emergency_flush_from_registry(dir: &Path) -> usize {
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
static CRASH_DIR: OnceLock<PathBuf> = OnceLock::new();
#[cfg(not(test))]
static CRASH_LOG_PATH_WIDE: OnceLock<Vec<u16>> = OnceLock::new();
#[cfg(not(test))]
static UI_THREAD_ID: AtomicU32 = AtomicU32::new(0);
#[cfg(not(test))]
static CRASH_OWNS_SESSION: AtomicBool = AtomicBool::new(false);
#[cfg(not(test))]
static CRASH_HANDLING: AtomicBool = AtomicBool::new(false);

pub(super) fn set_crash_owns_session(owns: bool) {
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
    if ui_tid == 0
        || unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() } != ui_tid
    {
        return 0;
    }
    let Some(dir) = CRASH_DIR.get() else {
        return 0;
    };
    emergency_flush_from_registry(dir)
}

#[cfg(not(test))]
mod seh {
    use std::{
        ffi::c_void,
        fmt::Write as _,
        ptr::{null, null_mut},
        sync::atomic::Ordering,
        time::{SystemTime, UNIX_EPOCH},
    };

    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            CreateFileW, FILE_APPEND_DATA, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ,
            FILE_SHARE_WRITE, OPEN_ALWAYS,
        },
    };

    use super::{CRASH_HANDLING, CRASH_LOG_PATH_WIDE, update};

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
        exception_address: *mut c_void,
        number_parameters: u32,
        exception_information: [usize; 15],
    }

    #[repr(C)]
    struct ExceptionPointers {
        exception_record: *mut ExceptionRecord,
        context_record: *mut c_void,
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
            lp_overlapped: *mut c_void,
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
pub(super) fn install_crash_handlers(data_dir: Option<PathBuf>, owns_session: bool) {
    UI_THREAD_ID.store(
        unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() },
        Ordering::Release,
    );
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
