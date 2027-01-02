//! Tests of the window module and its submodules, split by domain.

mod chrome_ui;
mod editing;
mod files_io;
mod find_replace;
mod hot_exit;
mod panes;

use std::cell::Cell;
use std::fs;
use std::ops::{Deref, DerefMut};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::thread::LocalKey;
use windows_sys::Win32::System::Shutdown::ShutdownBlockReasonQuery;

use super::dialogs::centered_origin;
use super::handoff::{decode_handoff_paths, encode_handoff_paths};
use super::menus::{hovered_other_top_menu, menu_msg_filter_proc, top_menu_beside};
use super::tabs::{load_with_preferred_encoding, untitled_tab_label};
use super::*;

/// Restores a `thread_local! Cell<T>` to its previous value on drop (even on panic).
struct CellGuard<T: Copy + 'static> {
    key: &'static LocalKey<Cell<T>>,
    prev: T,
}

impl<T: Copy + 'static> CellGuard<T> {
    fn set(key: &'static LocalKey<Cell<T>>, value: T) -> Self {
        let prev = key.get();
        key.set(value);
        Self { key, prev }
    }
}

impl<T: Copy + 'static> Drop for CellGuard<T> {
    fn drop(&mut self) {
        self.key.set(self.prev);
    }
}

/// Releases simulated keyboard modifier state on drop (even on panic).
struct HeldKeysGuard;

impl HeldKeysGuard {
    fn hold(keys: &[u16]) -> Self {
        editor::hold_keys(keys);
        Self
    }
}

impl Drop for HeldKeysGuard {
    fn drop(&mut self) {
        editor::hold_keys(&[]);
    }
}

/// RAII wrapper around `App` that destroys all test windows and the notify window on drop
/// (including on test panic), preventing HWND/GDI leaks and double-panics during unwinding.
struct TestApp(Option<App>);

impl TestApp {
    fn new() -> Self {
        Self(Some(App::new().unwrap()))
    }

    /// Runs `body` with this `App` installed in `APP` TLS, always reclaiming it
    /// and restoring any prior TLS slot value (even on panic) so `Drop` destroys
    /// every window before thread TLS teardown.
    fn with_tls<R>(&mut self, body: impl FnOnce() -> R) -> R {
        struct Guard<'a> {
            slot: &'a mut Option<App>,
            prev: Option<App>,
        }
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                let prev = self.prev.take();
                *self.slot = APP.with(|slot| slot.replace(prev));
            }
        }
        let app = self.0.take().expect("TestApp already taken");
        let prev = APP.with(|slot| slot.replace(Some(app)));
        let _guard = Guard {
            slot: &mut self.0,
            prev,
        };
        body()
    }
}

impl Deref for TestApp {
    type Target = App;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("TestApp already dropped")
    }
}

impl DerefMut for TestApp {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("TestApp already dropped")
    }
}

impl Drop for TestApp {
    fn drop(&mut self) {
        if let Some(app) = self.0.take() {
            cleanup_app(app);
        }
    }
}

fn cleanup_app(mut app: App) {
    // Guard against double-panic aborts if `destroy_window` panics while unwinding.
    while !app.windows.is_empty() {
        let res = catch_unwind(AssertUnwindSafe(|| app.destroy_window(0)));
        if res.is_err() {
            for win in app.windows.drain(..) {
                if !win.hwnd.is_null() {
                    unsafe { DestroyWindow(win.hwnd) };
                }
            }
            break;
        }
    }
    if !app.notify_hwnd.is_null() {
        let notify = std::mem::replace(&mut app.notify_hwnd, null_mut());
        unsafe { DestroyWindow(notify) };
    }
}

fn set_query(app: &App, win: usize, text: &str) {
    unsafe {
        SetWindowTextW(
            app.windows[win].controls.query,
            wide(search::to_crlf(text)).as_ptr(),
        );
    }
}

fn set_replacement(app: &App, win: usize, text: &str) {
    unsafe {
        SetWindowTextW(
            app.windows[win].controls.replacement,
            wide(search::to_crlf(text)).as_ptr(),
        );
    }
}

fn preserved_draft_launch(session_dir: &Path) -> (TestApp, usize) {
    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.to_path_buf());
    let win = app.restore_session(Vec::new()).unwrap();
    let edit = app.windows[win].tabs[0].edit;
    editor::replace(edit, "note");
    app.on_editor_changed(win, edit);
    assert_eq!(app.snapshot_session(), SnapshotOutcome::Ok);
    (app, win)
}

fn restart(session_dir: &Path) -> TestApp {
    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.to_path_buf());
    app.restore_session(Vec::new()).unwrap();
    app
}

/// Writes `files` and a session with one tab for each, then closes it. The last is active.
fn saved_session(session_dir: &Path, files: &[(&Path, &str)]) {
    let mut app = TestApp::new();
    app.session_dir = Some(session_dir.to_path_buf());
    let win = app.new_window(false, None).unwrap();
    for (path, text) in files {
        fs::write(path, text).unwrap();
        assert!(app.new_tab(win, Some((path.to_path_buf(), load(path).unwrap()))));
    }
    app.queue_close_window(win);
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

fn app_with(text: &str, language: Language) -> (TestApp, usize, HWND) {
    let mut app = TestApp::new();
    let win = app.new_window(true, None).unwrap();
    let tab = &mut app.windows[win].tabs[0];
    tab.language = language;
    tab.language_locked = true;
    let edit = tab.edit;
    editor::load(edit, text, false);
    (app, win, edit)
}

fn wait_until(app: &mut App, mut done: impl FnMut(&App) -> bool) {
    wait_for(app, "background job", |app| done(app));
}

fn clone_visible(app: &App, win: usize) -> bool {
    unsafe { GetWindowLongW(app.windows[win].split_clone, GWL_STYLE) as u32 & WS_VISIBLE != 0 }
}

/// Sends a key to `hwnd` through the shortcut handler and returns whether it was consumed.
fn press(app: &mut App, hwnd: HWND, modifiers: &[u16], key: u16) -> bool {
    let _held = HeldKeysGuard::hold(modifiers);
    let mut msg: MSG = unsafe { zeroed() };
    msg.hwnd = hwnd;
    msg.message = WM_KEYDOWN;
    msg.wParam = key as usize;
    app.shortcut(&msg)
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

fn append_to(path: &Path, text: &str) {
    let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
    std::io::Write::write_all(&mut file, text.as_bytes()).unwrap();
}

/// Lets one look for new text run to its end.
fn poll_once(app: &mut App, win: usize) {
    app.window_message(win, WM_TIMER, FOLLOW_TIMER, 0);
    wait_for(app, "a look at the file", |app| {
        !app.windows[win].tabs.iter().any(|tab| tab.follow.polling)
    });
}

fn paged_log(app: &mut App, path: &Path) -> (usize, HWND) {
    fs::write(path, "a line of the log\n".repeat(500_000)).unwrap();
    let win = app.new_window(true, None).unwrap();
    assert!(app.new_tab(win, Some((path.to_path_buf(), load(path).unwrap()))));
    (win, app.windows[win].tabs[1].edit)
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

/// Runs with every result of other threads coming late (restored even on panic).
fn late<T>(run: impl FnOnce() -> T) -> T {
    let _late = CellGuard::set(&worker::ALWAYS_LATE, true);
    run()
}
