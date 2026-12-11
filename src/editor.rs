use std::{ffi::OsStr, os::windows::ffi::OsStrExt, ptr::null_mut};

use windows_sys::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::HFONT,
    UI::{Controls::*, WindowsAndMessaging::*},
};

const EX_GET_SEL: u32 = WM_USER + 52;
const EX_LIMIT_TEXT: u32 = WM_USER + 53;
const EX_LINE_FROM_CHAR: u32 = WM_USER + 54;
const EX_SET_SEL: u32 = WM_USER + 55;
const SET_BACKGROUND: u32 = WM_USER + 67;
const SET_EVENT_MASK: u32 = WM_USER + 69;
const SET_TARGET: u32 = WM_USER + 72;
const GET_TEXT_RANGE: u32 = WM_USER + 75;
const SET_UNDO_LIMIT: u32 = WM_USER + 82;
pub const REDO: u32 = WM_USER + 84;
const STOP_GROUP_TYPING: u32 = WM_USER + 88;
const SET_TEXT_MODE: u32 = WM_USER + 89;
const GET_TEXT: u32 = WM_USER + 94;
const GET_TEXT_LENGTH: u32 = WM_USER + 95;
const SET_TEXT: u32 = WM_USER + 97;
#[cfg(test)]
const FIND_TEXT: u32 = WM_USER + 124;
const GET_ZOOM: u32 = WM_USER + 224;
const SET_ZOOM: u32 = WM_USER + 225;
pub const SEL_CHANGE: u32 = 0x0702;

const TM_PLAINTEXT: usize = 1;
const ENM_CHANGE: isize = 0x0000_0001;
const ENM_SELCHANGE: isize = 0x0008_0000;
const GTL_PRECISE: u32 = 0x0002;
const GTL_NUMCHARS: u32 = 0x0008;
#[cfg(test)]
const FR_DOWN: usize = 0x0001;
#[cfg(test)]
const FR_MATCHCASE: usize = 0x0004;
const UTF16_CODEPAGE: u32 = 1200;

pub const EDIT_LIMIT: usize = 64 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub start: i32,
    pub end: i32,
}

#[repr(C)]
struct TextRange {
    range: Selection,
    text: *mut u16,
}

#[cfg(test)]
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

pub fn create(parent: HWND, instance: HINSTANCE, font: HFONT) -> HWND {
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
        message(control, SET_TEXT_MODE, TM_PLAINTEXT, 0);
        message(control, EX_LIMIT_TEXT, 0, EDIT_LIMIT as isize);
        message(control, SET_UNDO_LIMIT, 256, 0);
        message(control, SET_BACKGROUND, 0, crate::chrome::PAPER as isize);
        message(control, SET_EVENT_MASK, 0, ENM_CHANGE | ENM_SELCHANGE);
        set_font(control, font);
    }
    control
}

pub fn set_font(control: HWND, font: HFONT) {
    message(control, WM_SETFONT, font as usize, 1);
}

pub fn set_padding(control: HWND, horizontal: i32, top: i32, bottom: i32) {
    let mut rect = RECT::default();
    if unsafe { GetClientRect(control, &mut rect) } != 0 {
        rect.left = horizontal.min(rect.right);
        rect.right = (rect.right - horizontal).max(rect.left);
        rect.top = top.min(rect.bottom);
        rect.bottom = (rect.bottom - bottom).max(rect.top);
        message(control, EM_SETRECT, 0, &rect as *const RECT as isize);
    }
}

pub fn set_view(control: HWND, wrap: bool, zoom: usize) {
    message(control, SET_TARGET, 0, isize::from(!wrap));
    message(control, SET_ZOOM, zoom, 100);
}

pub fn zoom(control: HWND) -> Option<usize> {
    let mut num: i32 = 0;
    let mut den: i32 = 0;
    if message(
        control,
        GET_ZOOM,
        &mut num as *mut i32 as usize,
        &mut den as *mut i32 as isize,
    ) != 0
        && num > 0
        && den > 0
    {
        return Some(((num as f64 / den as f64) * 100.0).round() as usize);
    }
    None
}

pub fn load(control: HWND, text: &str, read_only: bool) {
    message(control, EM_SETREADONLY, 0, 0);
    let options = TextOptions {
        flags: 0,
        codepage: UTF16_CODEPAGE,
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
        flags: GTL_PRECISE | GTL_NUMCHARS,
        codepage: UTF16_CODEPAGE,
    };
    message(control, GET_TEXT_LENGTH, &options as *const _ as usize, 0).max(0) as i32
}

fn raw_utf16(control: HWND) -> Vec<u16> {
    let mut buffer = vec![0u16; length(control) as usize + 1];
    let options = GetText {
        byte_length: (buffer.len() * 2) as u32,
        flags: 0,
        codepage: UTF16_CODEPAGE,
        default_character: std::ptr::null(),
        used_default: null_mut(),
    };
    let count = message(
        control,
        GET_TEXT,
        &options as *const _ as usize,
        buffer.as_mut_ptr() as isize,
    );
    buffer.truncate(count.max(0) as usize);
    buffer
}

pub fn text(control: HWND) -> String {
    let buffer = raw_utf16(control);
    String::from_utf16_lossy(&buffer).replace('\r', "\n")
}

pub fn selection(control: HWND) -> Selection {
    let mut selection = Selection::default();
    message(control, EX_GET_SEL, 0, &mut selection as *mut _ as isize);
    selection
}

pub fn selected_text(control: HWND) -> String {
    let sel = selection(control);
    if sel.end <= sel.start {
        return String::new();
    }
    let len = (sel.end - sel.start) as usize;
    let mut buffer = vec![0u16; len + 1];
    let mut tr = TextRange {
        range: sel,
        text: buffer.as_mut_ptr(),
    };
    let copied = message(control, GET_TEXT_RANGE, 0, &mut tr as *mut _ as isize);
    String::from_utf16_lossy(&buffer[..copied.max(0) as usize]).replace('\r', "\n")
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

#[cfg(test)]
pub fn find(
    control: HWND,
    needle: &str,
    start: i32,
    end: i32,
    forward: bool,
    match_case: bool,
) -> Option<Selection> {
    let query = wide(needle);
    let mut args = FindText {
        range: Selection { start, end },
        text: query.as_ptr(),
        found: Selection::default(),
    };
    let flags = if match_case { FR_MATCHCASE } else { 0 } | if forward { FR_DOWN } else { 0 };
    let found = message(control, FIND_TEXT, flags, &mut args as *mut _ as isize);
    (found >= 0).then_some(args.found)
}

pub fn dirty(control: HWND) -> bool {
    message(control, EM_GETMODIFY, 0, 0) != 0
}

pub fn caret(control: HWND, wrap: bool) -> (isize, isize) {
    if !wrap {
        let line = message(control, EX_LINE_FROM_CHAR, 0, -1);
        let start = message(control, EM_LINEINDEX, line as usize, 0);
        return (line + 1, selection(control).start as isize - start + 1);
    }
    let pos = selection(control).start.max(0) as usize;
    let units = raw_utf16(control);
    logical_caret_utf16(&units, pos)
}

pub fn line_offset(control: HWND, wrap: bool, line_1based: i32) -> Option<i32> {
    if line_1based <= 0 {
        return None;
    }
    if !wrap {
        let offset = message(control, EM_LINEINDEX, (line_1based - 1) as usize, 0) as i32;
        return (offset >= 0).then_some(offset);
    }
    let units = raw_utf16(control);
    logical_line_offset_utf16(&units, line_1based as usize)
}

fn logical_caret_utf16(units: &[u16], pos: usize) -> (isize, isize) {
    let clamped = pos.min(units.len());
    let mut line: isize = 1;
    let mut line_start: usize = 0;
    for (idx, &unit) in units[..clamped].iter().enumerate() {
        if unit == b'\r' as u16 || unit == b'\n' as u16 {
            line += 1;
            line_start = idx + 1;
        }
    }
    (line, (clamped - line_start) as isize + 1)
}

fn logical_line_offset_utf16(units: &[u16], line_1based: usize) -> Option<i32> {
    if line_1based == 0 {
        return None;
    }
    if line_1based == 1 {
        return Some(0);
    }
    let mut line = 1usize;
    for (idx, &unit) in units.iter().enumerate() {
        if unit == b'\r' as u16 || unit == b'\n' as u16 {
            line += 1;
            if line == line_1based {
                return i32::try_from(idx + 1).ok();
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_line_helpers_match_utf16_offsets() {
        let units: Vec<u16> = "first\r😀second\rthird".encode_utf16().collect();
        assert_eq!(logical_caret_utf16(&units, 0), (1, 1));
        assert_eq!(logical_caret_utf16(&units, 5), (1, 6));
        assert_eq!(logical_caret_utf16(&units, 6), (2, 1));
        assert_eq!(logical_caret_utf16(&units, 8), (2, 3));
        assert_eq!(logical_line_offset_utf16(&units, 1), Some(0));
        assert_eq!(logical_line_offset_utf16(&units, 2), Some(6));
        assert_eq!(logical_line_offset_utf16(&units, 3), Some(15));
        assert_eq!(logical_line_offset_utf16(&units, 4), None);
    }
}
