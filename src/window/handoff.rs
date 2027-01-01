//! Single-instance mutex, launch argument parsing, IPC handoff, and session end notifications.

use super::*;

/// The single-instance mutex. An instance that does not own it keeps it open to notice when the
/// owner is gone.
pub(super) struct SingleInstanceGuard {
    mutex: HANDLE,
    owned: bool,
}

fn wait_for_mutex(mutex: HANDLE, timeout_ms: u32) -> bool {
    matches!(
        unsafe { WaitForSingleObject(mutex, timeout_ms) },
        WAIT_OBJECT_0 | WAIT_ABANDONED
    )
}

impl SingleInstanceGuard {
    /// False when another Lightpad holds the mutex, and with it the session folder.
    pub(super) fn owns_session(&self) -> bool {
        self.owned
    }

    pub(super) fn owned(mutex: HANDLE) -> Self {
        Self { mutex, owned: true }
    }

    pub(super) fn unowned(mutex: HANDLE) -> Self {
        Self {
            mutex,
            owned: false,
        }
    }

    /// Takes the mutex if its owner is gone. Only the thread that calls this owns it.
    pub(super) fn acquire(&mut self) -> bool {
        if !self.owned && !self.mutex.is_null() {
            self.owned = wait_for_mutex(self.mutex, 0);
        }
        self.owned
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.mutex.is_null() {
            unsafe {
                if self.owned {
                    ReleaseMutex(self.mutex);
                }
                CloseHandle(self.mutex);
            }
        }
    }
}

pub(super) struct LaunchArgs {
    pub(super) relaunch: bool,
    pub(super) paths: Vec<PathBuf>,
}

pub(super) fn parse_launch_args(
    args: impl IntoIterator<Item = OsString>,
    cwd: Option<&Path>,
) -> LaunchArgs {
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

pub(super) fn encode_handoff_paths(paths: &[PathBuf]) -> Vec<u8> {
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

pub(super) fn decode_handoff_paths(bytes: &[u8]) -> Vec<PathBuf> {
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
pub(super) fn acquire_or_handoff(launch: &LaunchArgs) -> Option<SingleInstanceGuard> {
    let mutex = unsafe { CreateMutexW(null(), 1, SINGLE_INSTANCE_MUTEX) };
    if mutex.is_null() {
        return Some(SingleInstanceGuard::unowned(mutex));
    }
    let already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if !already_exists {
        return Some(SingleInstanceGuard::owned(mutex));
    }
    if launch.relaunch {
        return Some(if wait_for_mutex(mutex, 15_000) {
            SingleInstanceGuard::owned(mutex)
        } else {
            SingleInstanceGuard::unowned(mutex)
        });
    }
    if try_send_handoff(&launch.paths) {
        unsafe { CloseHandle(mutex) };
        return None;
    }
    if wait_for_mutex(mutex, 500) {
        return Some(SingleInstanceGuard::owned(mutex));
    }
    if try_send_handoff(&launch.paths) {
        unsafe { CloseHandle(mutex) };
        return None;
    }
    Some(SingleInstanceGuard::unowned(mutex))
}

impl App {
    pub(super) fn handle_handoff(&mut self, paths: Vec<PathBuf>) {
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

    pub(super) fn ensure_handoff_alive(&mut self) {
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
                if err != ERROR_ALREADY_EXISTS || wait_for_mutex(mutex, 100) {
                    self.instance_guard = Some(SingleInstanceGuard::owned(mutex));
                } else {
                    unsafe { CloseHandle(mutex) };
                }
            }
        }
    }
}

pub(super) unsafe extern "system" fn notify_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    if msg == WORK_READY {
        with_app(App::finish_jobs);
        return 0;
    }
    if msg == WM_TIMER && w == TAKEOVER_TIMER {
        with_app(App::try_take_over_session);
        return 0;
    }
    if msg == WM_COPYDATA && l != 0 {
        let cds = unsafe { &*(l as *const COPYDATASTRUCT) };
        if cds.dwData == IPC_ACTIVATE_MAGIC {
            let bytes = if cds.cbData == 0 || cds.lpData.is_null() {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) }
            };
            let paths = decode_handoff_paths(bytes);
            let handled = APP
                .try_with(|slot| match slot.try_borrow_mut() {
                    Ok(mut guard) => match guard.as_mut() {
                        Some(app) => {
                            app.handle_handoff(paths);
                            1
                        }
                        None => 0,
                    },
                    Err(_) => {
                        PENDING_HANDOFFS.with(|q| q.borrow_mut().push(paths));
                        unsafe { PostMessageW(hwnd, WORK_READY, 0, 0) };
                        1
                    }
                })
                .unwrap_or(0);
            return handled;
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

/// Windows is about to end the session: save everything, or block while edits would be lost.
pub(super) fn end_session_message(hwnd: HWND, msg: u32, w: WPARAM) -> LRESULT {
    unsafe { ShutdownBlockReasonDestroy(hwnd) };
    if msg == WM_ENDSESSION {
        with_app(|app| {
            if w != 0 {
                if !app.session_saved_for_shutdown {
                    app.save_settings();
                    if app.snapshot_session() == SnapshotOutcome::Ok {
                        app.session_saved_for_shutdown = true;
                    }
                }
            } else {
                app.session_saved_for_shutdown = false;
            }
        });
        return 0;
    }
    let reason = APP
        .try_with(|slot| match slot.try_borrow_mut() {
            Ok(mut app) => app.as_mut().and_then(|app| app.end_session_blocker()),
            Err(_) => Some("Lightpad is busy and may have unsaved changes."),
        })
        .ok()
        .flatten();
    if let Some(reason) = reason {
        unsafe { ShutdownBlockReasonCreate(hwnd, wide(reason).as_ptr()) };
        return 0;
    }
    1
}
