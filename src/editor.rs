use std::{ffi::OsStr, os::windows::ffi::OsStrExt, ptr::null_mut};

use windows_sys::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
    Graphics::Gdi::HFONT,
    UI::{Controls::*, WindowsAndMessaging::*},
};

const EX_GET_SEL: u32 = WM_USER + 52;
const EX_LINE_FROM_CHAR: u32 = WM_USER + 54;
const EX_SET_SEL: u32 = WM_USER + 55;
const EX_LIMIT_TEXT: u32 = WM_USER + 53;
const SET_BACKGROUND: u32 = WM_USER + 67;
const SET_EVENT_MASK: u32 = WM_USER + 69;
const SET_TARGET: u32 = WM_USER + 72;
const SET_UNDO_LIMIT: u32 = WM_USER + 82;
pub const REDO: u32 = WM_USER + 84;
const STOP_GROUP_TYPING: u32 = WM_USER + 88;
const SET_TEXT_MODE: u32 = WM_USER + 89;
const GET_TEXT: u32 = WM_USER + 94;
const GET_TEXT_LENGTH: u32 = WM_USER + 95;
const SET_TEXT: u32 = WM_USER + 97;
const FIND_TEXT: u32 = WM_USER + 124;
const SET_ZOOM: u32 = WM_USER + 225;
pub const SEL_CHANGE: u32 = 0x0702;
pub const EDIT_LIMIT: usize = 64 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub start: i32,
    pub end: i32,
}

#[repr(C)]
struct FindText {
    range: Selection,
    text: *const u16,
    found: Selection,
}

#[repr(C)]
struct GetText {
    byte_length: u32,
    flags: u32,
    codepage: u32,
    default_character: *const u8,
    used_default: *mut i32,
}

#[repr(C)]
struct TextOptions {
    flags: u32,
    codepage: u32,
}

pub fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

pub fn message(window: HWND, id: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { SendMessageW(window, id, w, l) }
}

pub fn create(parent: HWND, instance: HINSTANCE, font: HFONT, margin: i32) -> HWND {
    let control = unsafe {
        CreateWindowExW(
            0,
            windows_sys::w!("RICHEDIT50W"),
            windows_sys::w!(""),
            WS_CHILD
                | WS_TABSTOP
                | WS_HSCROLL
                | WS_VSCROLL
                | ES_MULTILINE as u32
                | ES_AUTOHSCROLL as u32
                | ES_AUTOVSCROLL as u32
                | ES_NOHIDESEL as u32,
            0,
            0,
            0,
            0,
            parent,
            null_mut(),
            instance,
            null_mut(),
        )
    };
    if !control.is_null() {
        message(control, SET_TEXT_MODE, 1, 0); // TM_PLAINTEXT
        message(control, EX_LIMIT_TEXT, 0, EDIT_LIMIT as isize);
        message(control, SET_UNDO_LIMIT, 256, 0);
        message(
            control,
            SET_BACKGROUND,
            0,
            crate::chrome::rgb(250, 249, 245) as isize,
        );
        message(control, SET_EVENT_MASK, 0, 0x0008_0001); // ENM_CHANGE | ENM_SELCHANGE
        set_font(control, font, margin);
    }
    control
}

pub fn set_font(control: HWND, font: HFONT, margin: i32) {
    message(control, WM_SETFONT, font as usize, 1);
    message(control, EM_SETMARGINS, 3, (margin | margin << 16) as isize);
}

pub fn set_view(control: HWND, wrap: bool, zoom: usize) {
    message(control, SET_TARGET, 0, isize::from(!wrap));
    message(control, SET_ZOOM, zoom, 100);
}

pub fn load(control: HWND, text: &str, read_only: bool) {
    message(control, EM_SETREADONLY, 0, 0);
    let options = TextOptions {
        flags: 0,
        codepage: 1200,
    };
    let buffer = wide(text);
    message(
        control,
        SET_TEXT,
        &options as *const _ as usize,
        buffer.as_ptr() as isize,
    );
    message(control, EM_EMPTYUNDOBUFFER, 0, 0);
    message(control, EM_SETMODIFY, 0, 0);
    message(control, EM_SETREADONLY, usize::from(read_only), 0);
}

pub fn length(control: HWND) -> i32 {
    let options = TextOptions {
        flags: 2 | 8,
        codepage: 1200,
    }; // GTL_PRECISE | GTL_NUMCHARS
    message(control, GET_TEXT_LENGTH, &options as *const _ as usize, 0).max(0) as i32
}

pub fn text(control: HWND) -> String {
    let mut buffer = vec![0u16; length(control) as usize + 1];
    let options = GetText {
        byte_length: (buffer.len() * 2) as u32,
        flags: 0,
        codepage: 1200,
        default_character: std::ptr::null(),
        used_default: null_mut(),
    };
    let count = message(
        control,
        GET_TEXT,
        &options as *const _ as usize,
        buffer.as_mut_ptr() as isize,
    );
    String::from_utf16_lossy(&buffer[..count.max(0) as usize]).replace('\r', "\n")
}

pub fn selection(control: HWND) -> Selection {
    let mut selection = Selection::default();
    message(control, EX_GET_SEL, 0, &mut selection as *mut _ as isize);
    selection
}

pub fn select(control: HWND, start: i32, end: i32, scroll: bool) {
    let range = Selection { start, end };
    message(control, EX_SET_SEL, 0, &range as *const _ as isize);
    if scroll {
        message(control, EM_SCROLLCARET, 0, 0);
    }
}

pub fn replace(control: HWND, text: &str) {
    let buffer = wide(text);
    message(control, STOP_GROUP_TYPING, 0, 0);
    message(control, EM_REPLACESEL, 1, buffer.as_ptr() as isize);
    message(control, STOP_GROUP_TYPING, 0, 0);
}

pub fn find(control: HWND, needle: &str, start: i32, end: i32, forward: bool) -> Option<Selection> {
    let query = wide(needle);
    let mut args = FindText {
        range: Selection { start, end },
        text: query.as_ptr(),
        found: Selection::default(),
    };
    let found = message(
        control,
        FIND_TEXT,
        4 | usize::from(forward),
        &mut args as *mut _ as isize,
    );
    (found >= 0).then_some(args.found)
}

pub fn dirty(control: HWND) -> bool {
    message(control, EM_GETMODIFY, 0, 0) != 0
}

pub fn caret(control: HWND) -> (isize, isize) {
    let line = message(control, EX_LINE_FROM_CHAR, 0, -1);
    let start = message(control, EM_LINEINDEX, line as usize, 0);
    (line + 1, selection(control).start as isize - start + 1)
}
