use std::{
    cell::{Cell, RefCell},
    mem::zeroed,
    path::PathBuf,
    ptr::null_mut,
};

use windows_sys::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{
        DestroyWindow, DispatchMessageW, GetMessageW, MSG, TranslateMessage,
    },
};

#[cfg(not(test))]
use super::crash::install_crash_handlers;
#[cfg(all(not(test), not(debug_assertions)))]
use super::shell_assoc;
use super::{
    WORK_READY,
    dialogs::alert,
    flows::drain_deferred,
    handoff::{acquire_or_handoff, parse_launch_args},
    state::App,
    update,
};

thread_local! {
    pub(super) static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    pub(super) static PENDING_HANDOFFS: RefCell<Vec<Vec<PathBuf>>> = const { RefCell::new(Vec::new()) };
    pub(super) static EN_CHANGE_PROBE: Cell<Option<HWND>> = const { Cell::new(None) };
    pub(super) static EN_CHANGE_HIT: Cell<bool> = const { Cell::new(false) };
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

pub(super) fn with_app<T>(action: impl FnOnce(&mut App) -> T) -> Option<T> {
    // A window that outlives its thread's data gets its last messages without it.
    APP.try_with(|slot| Some(action(slot.try_borrow_mut().ok()?.as_mut()?)))
        .ok()
        .flatten()
}

pub(super) fn probe_en_change<R>(edit: HWND, f: impl FnOnce() -> R) -> (R, bool) {
    EN_CHANGE_HIT.set(false);
    EN_CHANGE_PROBE.set(Some(edit));
    let res = f();
    EN_CHANGE_PROBE.set(None);
    (res, EN_CHANGE_HIT.take())
}
