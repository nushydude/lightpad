//! Tests of the editor module and its submodules, split by domain with RAII guards.

mod cursors_edit;
mod history_deletions;
mod history_ime_drag;
mod history_undo;
mod line_index;
mod loading_sync;
mod overlays_ink;
mod preview_misc;

use std::cell::Cell;
use std::mem::zeroed;
use std::ptr::{null, null_mut};
use std::thread::LocalKey;

use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_CONTROL, VK_MENU, VK_RETURN};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, MoveWindow, PM_REMOVE, PeekMessageW,
    SW_SHOWNOACTIVATE, ShowWindow, WM_CHAR, WM_KEYDOWN, WS_POPUP,
};

use super::{
    EM_UNDO, GET_SCROLL_POS, REDO, can_redo, can_undo, create, create_preview, hold_keys,
    line_index_is_right, load, message, selection, serialize_richedit_tests, set_view, text,
};

/// RAII host HWND that initializes OLE/`Msftedit.dll` and destroys the host
/// (and any surviving child controls) on drop, even during panic unwinding.
struct TestHost(HWND);

impl TestHost {
    fn new() -> Self {
        serialize_richedit_tests();
        #[link(name = "ole32")]
        unsafe extern "system" {
            fn OleInitialize(reserved: *const std::ffi::c_void) -> i32;
        }
        let hwnd = unsafe {
            // Without it RichEdit crashes when a control with CJK text is destroyed.
            OleInitialize(null());
            LoadLibraryW(windows_sys::w!("Msftedit.dll"));
            CreateWindowExW(
                0,
                windows_sys::w!("STATIC"),
                windows_sys::w!(""),
                WS_POPUP,
                0,
                0,
                400,
                300,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            )
        };
        assert!(!hwnd.is_null(), "failed to create test host window");
        Self(hwnd)
    }

    fn shown() -> Self {
        let host = Self::new();
        unsafe {
            MoveWindow(host.0, 0, 0, 700, 500, 0);
            ShowWindow(host.0, SW_SHOWNOACTIVATE);
        }
        host
    }

    fn hwnd(&self) -> HWND {
        self.0
    }

    fn edit(&self) -> TestEdit {
        let edit = create(self.0, null_mut(), null_mut());
        assert!(!edit.is_null(), "failed to create test RichEdit control");
        TestEdit(edit)
    }

    fn shown_edit(&self, wrap: bool, body: &str) -> TestEdit {
        let edit = self.edit();
        unsafe {
            MoveWindow(edit.0, 0, 0, 700, 500, 0);
            ShowWindow(edit.0, SW_SHOWNOACTIVATE);
        }
        set_view(edit.0, wrap, 100);
        load(edit.0, body, false);
        edit
    }

    fn preview(&self) -> TestEdit {
        let preview = create_preview(self.0, null_mut(), null_mut());
        assert!(!preview.is_null(), "failed to create test preview control");
        TestEdit(preview)
    }
}

impl Drop for TestHost {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let hwnd = std::mem::replace(&mut self.0, null_mut());
            unsafe { DestroyWindow(hwnd) };
        }
    }
}

/// RAII guard for child RichEdit controls created inside loops under a `TestHost`.
struct TestEdit(HWND);

impl TestEdit {
    fn hwnd(&self) -> HWND {
        self.0
    }
}

impl Drop for TestEdit {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let hwnd = std::mem::replace(&mut self.0, null_mut());
            unsafe { DestroyWindow(hwnd) };
        }
    }
}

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
        hold_keys(keys);
        Self
    }
}

impl Drop for HeldKeysGuard {
    fn drop(&mut self) {
        hold_keys(&[]);
    }
}

fn type_text(edit: HWND, text: &str) {
    for unit in text.encode_utf16() {
        message(edit, WM_CHAR, unit as usize, 0);
    }
}

fn scroll_pos(control: HWND) -> (i32, i32) {
    let mut at = POINT { x: 0, y: 0 };
    message(control, GET_SCROLL_POS, 0, &mut at as *mut POINT as isize);
    (at.x, at.y)
}

fn press(edit: HWND, modifiers: &[u16], key: u16) {
    let _held = HeldKeysGuard::hold(modifiers);
    message(edit, WM_KEYDOWN, key as usize, 1);
    // What TranslateMessage would post for Enter, Backspace, and Ctrl+letter.
    let ctrl = modifiers.contains(&VK_CONTROL);
    let alt = modifiers.contains(&VK_MENU);
    if key == VK_RETURN && !alt {
        message(edit, WM_CHAR, 0x0D, 1);
    } else if key == VK_BACK && !alt {
        message(edit, WM_CHAR, if ctrl { 0x7F } else { 0x08 }, 1);
    } else if ctrl && !alt && (b'A' as u16..=b'Z' as u16).contains(&key) {
        message(edit, WM_CHAR, (key & 0x1F) as usize, 1);
    }
}

/// Waits as the app does: a clipboard viewer holds the clipboard until it gets an answer.
fn answer_messages() {
    let until = std::time::Instant::now() + std::time::Duration::from_millis(50);
    while std::time::Instant::now() < until {
        unsafe {
            let mut msg = zeroed();
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Undoes and redoes everything: each step must give a text that the edits went through.
fn check_history(edit: HWND, seen: &[String]) -> Result<(), String> {
    let find = |text: &String| seen.iter().position(|old| old == text);
    let mut at = seen.len() - 1;
    for (command, end) in [(EM_UNDO, 0), (REDO, seen.len() - 1), (EM_UNDO, 0)] {
        let possible = || match command {
            EM_UNDO => can_undo(edit),
            _ => can_redo(edit),
        };
        let mut steps = 0;
        while possible() {
            message(edit, command, 0, 0);
            steps += 1;
            let now = text(edit);
            let next = find(&now).ok_or(format!("{command} {steps}: wrong text"))?;
            if (command == EM_UNDO) != (next < at) || next == at {
                return Err(format!("{command} {steps}: from {at} to {next}"));
            }
            at = next;
            let sel = selection(edit);
            if sel.start != sel.end {
                return Err(format!("{command} {steps}: selected {sel:?}"));
            }
            if !line_index_is_right(edit) {
                return Err(format!("{command} {steps}: line index"));
            }
        }
        if at != end {
            return Err(format!("{command}: stopped at {at} after {steps}"));
        }
    }
    Ok(())
}
