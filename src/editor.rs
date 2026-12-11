use std::{
    ffi::OsStr,
    mem::{size_of, zeroed},
    os::windows::ffi::OsStrExt,
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{HFONT, InvalidateRect},
    UI::{
        Controls::*,
        Input::KeyboardAndMouse::{GetDoubleClickTime, SetFocus},
        WindowsAndMessaging::*,
    },
};

const EX_GET_SEL: u32 = WM_USER + 52;
const EX_LIMIT_TEXT: u32 = WM_USER + 53;
const EX_LINE_FROM_CHAR: u32 = WM_USER + 54;
const EX_SET_SEL: u32 = WM_USER + 55;
const GET_OLE_INTERFACE: u32 = WM_USER + 60;
const PASTE_SPECIAL: u32 = WM_USER + 64;
const SET_BACKGROUND: u32 = WM_USER + 67;
const SET_CHAR_FORMAT: u32 = WM_USER + 68;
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
const GET_SCROLL_POS: u32 = WM_USER + 221;
const SET_SCROLL_POS: u32 = WM_USER + 222;
const GET_ZOOM: u32 = WM_USER + 224;
const SET_ZOOM: u32 = WM_USER + 225;
pub const SEL_CHANGE: u32 = 0x0702;
const SUBCLASS_PROP: *const u16 = windows_sys::w!("LightpadEditSubclass");

struct EditSubclassState {
    orig_proc: WNDPROC,
    last_dblclk_time: u32,
    last_dblclk_pt: POINT,
    has_dblclk: bool,
    swallow_lbutton_up: bool,
}

unsafe extern "system" fn edit_subclass_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let raw_ptr = unsafe { GetPropW(hwnd, SUBCLASS_PROP) } as *mut EditSubclassState;
    if raw_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }

    if msg == WM_NCDESTROY {
        let state = unsafe { Box::from_raw(raw_ptr) };
        unsafe {
            RemovePropW(hwnd, SUBCLASS_PROP);
            let orig_raw = state.orig_proc.map_or(0, |f| f as usize as isize);
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, orig_raw);
            return CallWindowProcW(state.orig_proc, hwnd, msg, w, l);
        }
    }

    let orig_proc = unsafe { (*raw_ptr).orig_proc };
    match msg {
        WM_LBUTTONDBLCLK => {
            let pt = POINT {
                x: (l as i16) as i32,
                y: ((l >> 16) as i16) as i32,
            };
            let now = unsafe { GetMessageTime() as u32 };
            unsafe {
                let state = &mut *raw_ptr;
                state.last_dblclk_time = now;
                state.last_dblclk_pt = pt;
                state.has_dblclk = true;
                state.swallow_lbutton_up = false;
            }
        }
        WM_LBUTTONDOWN => {
            let pt = POINT {
                x: (l as i16) as i32,
                y: ((l >> 16) as i16) as i32,
            };
            let now = unsafe { GetMessageTime() as u32 };
            let (max_dx, max_dy, max_dt) = unsafe {
                (
                    (GetSystemMetrics(SM_CXDOUBLECLK) / 2).max(4),
                    (GetSystemMetrics(SM_CYDOUBLECLK) / 2).max(4),
                    GetDoubleClickTime(),
                )
            };
            let is_triple = unsafe {
                let state = &mut *raw_ptr;
                let hit = state.has_dblclk
                    && now.wrapping_sub(state.last_dblclk_time) <= max_dt
                    && (pt.x - state.last_dblclk_pt.x).abs() <= max_dx
                    && (pt.y - state.last_dblclk_pt.y).abs() <= max_dy;
                state.has_dblclk = false;
                if hit {
                    state.swallow_lbutton_up = true;
                }
                hit
            };
            if is_triple {
                unsafe { SetFocus(hwnd) };
                let char_u16 =
                    message(hwnd, EM_CHARFROMPOS, 0, &pt as *const POINT as isize).max(0) as i32;
                let body = text(hwnd);
                let byte_pos = crate::search::utf16_to_byte(&body, char_u16);
                let sel = selection(hwnd);
                let cur_sel = (
                    crate::search::utf16_to_byte(&body, sel.start),
                    crate::search::utf16_to_byte(&body, sel.end),
                );
                let (s_byte, e_byte) =
                    crate::edit_ops::triple_click_range(&body, byte_pos, cur_sel);
                let s_u16 = crate::search::byte_to_utf16(&body, s_byte);
                let e_u16 = crate::search::byte_to_utf16(&body, e_byte);
                select(hwnd, s_u16, e_u16, false);
                return 0;
            }
        }
        WM_MOUSEMOVE if unsafe { (*raw_ptr).swallow_lbutton_up } => {
            return 0;
        }
        WM_LBUTTONUP => {
            let swallowed = unsafe {
                let state = &mut *raw_ptr;
                let was = state.swallow_lbutton_up;
                state.swallow_lbutton_up = false;
                was
            };
            if swallowed {
                return 0;
            }
        }
        WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_KILLFOCUS => unsafe {
            let state = &mut *raw_ptr;
            state.has_dblclk = false;
            state.swallow_lbutton_up = false;
        },
        _ => {}
    }

    unsafe { CallWindowProcW(orig_proc, hwnd, msg, w, l) }
}

const TM_RICHTEXT: usize = 2;
const SCF_SELECTION: usize = 0x0001;
const SCF_ALL: usize = 0x0004;
const CFM_COLOR: u32 = 0x4000_0000;
const CF_UNICODETEXT: usize = 13;
const TOM_SUSPEND: i32 = -9_999_995;
const TOM_RESUME: i32 = -9_999_994;
const ENM_CHANGE: isize = 0x0000_0001;
const ENM_SCROLL: isize = 0x0000_0004;
const ENM_SELCHANGE: isize = 0x0008_0000;
const BASE_EVENT_MASK: isize = ENM_CHANGE | ENM_SCROLL | ENM_SELCHANGE;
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

#[repr(C)]
struct CharFormatW {
    cb_size: u32,
    dw_mask: u32,
    dw_effects: u32,
    y_height: i32,
    y_offset: i32,
    cr_text_color: u32,
    b_char_set: u8,
    b_pitch_and_family: u8,
    sz_face_name: [u16; 32],
}

impl CharFormatW {
    fn color(rgb: u32) -> Self {
        let mut cf: Self = unsafe { zeroed() };
        cf.cb_size = size_of::<Self>() as u32;
        cf.dw_mask = CFM_COLOR;
        cf.cr_text_color = rgb;
        cf
    }
}

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

// IID_ITextDocument = {8CC497C0-A1DF-11CE-8098-00AA0047BE5D}
const IID_ITEXTDOCUMENT: Guid = Guid {
    data1: 0x8CC4_97C0,
    data2: 0xA1DF,
    data3: 0x11CE,
    data4: [0x80, 0x98, 0x00, 0xAA, 0x00, 0x47, 0xBE, 0x5D],
};

struct TomGuard {
    doc: *mut *const usize,
}

impl TomGuard {
    fn acquire(control: HWND) -> Option<Self> {
        let mut ole: *mut *const usize = null_mut();
        if message(control, GET_OLE_INTERFACE, 0, &mut ole as *mut _ as isize) == 0 || ole.is_null()
        {
            return None;
        }
        unsafe {
            let vtbl = *ole;
            let qi: unsafe extern "system" fn(
                *mut *const usize,
                *const Guid,
                *mut *mut *const usize,
            ) -> i32 = std::mem::transmute(*vtbl.add(0));
            let release: unsafe extern "system" fn(*mut *const usize) -> u32 =
                std::mem::transmute(*vtbl.add(2));
            let mut doc: *mut *const usize = null_mut();
            let hr = qi(ole, &IID_ITEXTDOCUMENT, &mut doc);
            release(ole);
            if hr < 0 || doc.is_null() {
                return None;
            }
            let doc_vtbl = *doc;
            let freeze: unsafe extern "system" fn(*mut *const usize, *mut i32) -> i32 =
                std::mem::transmute(*doc_vtbl.add(18));
            let undo: unsafe extern "system" fn(*mut *const usize, i32, *mut i32) -> i32 =
                std::mem::transmute(*doc_vtbl.add(22));
            let mut count = 0i32;
            let _ = freeze(doc, &mut count);
            let mut prop = 0i32;
            let _ = undo(doc, TOM_SUSPEND, &mut prop);
            Some(Self { doc })
        }
    }
}

impl Drop for TomGuard {
    fn drop(&mut self) {
        unsafe {
            let doc_vtbl = *self.doc;
            let unfreeze: unsafe extern "system" fn(*mut *const usize, *mut i32) -> i32 =
                std::mem::transmute(*doc_vtbl.add(19));
            let undo: unsafe extern "system" fn(*mut *const usize, i32, *mut i32) -> i32 =
                std::mem::transmute(*doc_vtbl.add(22));
            let release: unsafe extern "system" fn(*mut *const usize) -> u32 =
                std::mem::transmute(*doc_vtbl.add(2));
            let mut prop = 0i32;
            let _ = undo(self.doc, TOM_RESUME, &mut prop);
            let mut count = 0i32;
            let _ = unfreeze(self.doc, &mut count);
            release(self.doc);
        }
    }
}

pub fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

pub fn message(window: HWND, id: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { SendMessageW(window, id, w, l) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GutterLine {
    pub line: i32,
    pub y: i32,
    pub active: bool,
}

#[link(name = "uxtheme")]
unsafe extern "system" {
    fn SetWindowTheme(hwnd: HWND, sub_app: *const u16, sub_id: *const u16) -> i32;
}

pub fn set_control_dark_theme(control: HWND, dark: bool) {
    unsafe {
        if dark {
            SetWindowTheme(control, windows_sys::w!("DarkMode_Explorer"), null());
        } else {
            SetWindowTheme(control, windows_sys::w!("Explorer"), null());
        }
    }
}

pub fn set_background(control: HWND, color: u32, dark: bool) {
    message(control, SET_BACKGROUND, 0, color as isize);
    set_control_dark_theme(control, dark);
    unsafe { InvalidateRect(control, null(), 1) };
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
        message(control, SET_TEXT_MODE, TM_RICHTEXT, 0);
        message(control, EX_LIMIT_TEXT, 0, EDIT_LIMIT as isize);
        message(control, SET_UNDO_LIMIT, 256, 0);
        message(control, SET_BACKGROUND, 0, crate::chrome::PAPER as isize);
        message(control, SET_EVENT_MASK, 0, BASE_EVENT_MASK);
        set_font(control, font);
        let sub_proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
            edit_subclass_proc;
        let orig_raw =
            unsafe { SetWindowLongPtrW(control, GWLP_WNDPROC, sub_proc as usize as isize) };
        let orig_proc: WNDPROC = unsafe { std::mem::transmute::<isize, WNDPROC>(orig_raw) };
        let state = Box::new(EditSubclassState {
            orig_proc,
            last_dblclk_time: 0,
            last_dblclk_pt: POINT { x: 0, y: 0 },
            has_dblclk: false,
            swallow_lbutton_up: false,
        });
        let state_ptr = Box::into_raw(state);
        unsafe { SetPropW(control, SUBCLASS_PROP, state_ptr as HANDLE) };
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

pub fn paste_plain_text(control: HWND) {
    message(control, PASTE_SPECIAL, CF_UNICODETEXT, 0);
}

pub fn apply_highlights(
    control: HWND,
    spans: &[crate::highlight::HighlightSpan],
    default_color: u32,
) {
    let was_dirty = dirty(control);
    let was_readonly =
        (unsafe { GetWindowLongW(control, GWL_STYLE) } as u32 & ES_READONLY as u32) != 0;
    let saved_sel = selection(control);
    let mut saved_scroll = POINT { x: 0, y: 0 };
    message(
        control,
        GET_SCROLL_POS,
        0,
        &mut saved_scroll as *mut POINT as isize,
    );

    message(control, WM_SETREDRAW, 0, 0);
    message(control, SET_EVENT_MASK, 0, 0);
    if was_readonly {
        message(control, EM_SETREADONLY, 0, 0);
    }
    let _tom = TomGuard::acquire(control);

    let base_cf = CharFormatW::color(default_color);
    message(
        control,
        SET_CHAR_FORMAT,
        SCF_ALL,
        &base_cf as *const CharFormatW as isize,
    );

    let max_len = length(control);
    let mut cf = CharFormatW::color(default_color);
    for span in spans {
        if span.start_u16 >= max_len {
            break;
        }
        let end = span.end_u16.min(max_len);
        if end <= span.start_u16 {
            continue;
        }
        let range = Selection {
            start: span.start_u16,
            end,
        };
        message(control, EX_SET_SEL, 0, &range as *const Selection as isize);
        cf.cr_text_color = span.color;
        message(
            control,
            SET_CHAR_FORMAT,
            SCF_SELECTION,
            &cf as *const CharFormatW as isize,
        );
    }

    message(
        control,
        EX_SET_SEL,
        0,
        &saved_sel as *const Selection as isize,
    );
    message(
        control,
        SET_SCROLL_POS,
        0,
        &saved_scroll as *const POINT as isize,
    );
    drop(_tom);
    if was_readonly {
        message(control, EM_SETREADONLY, 1, 0);
    }
    message(control, EM_SETMODIFY, usize::from(was_dirty), 0);
    message(control, SET_EVENT_MASK, 0, BASE_EVENT_MASK);
    message(control, WM_SETREDRAW, 1, 0);
    unsafe { InvalidateRect(control, null(), 0) };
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
    let base_cf = CharFormatW::color(crate::highlight::COLOR_DEFAULT);
    message(
        control,
        SET_CHAR_FORMAT,
        SCF_ALL,
        &base_cf as *const CharFormatW as isize,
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

pub fn text_prefix(control: HWND, max_chars: i32) -> String {
    let len = length(control).min(max_chars.max(0));
    if len <= 0 {
        return String::new();
    }
    let mut buffer = vec![0u16; len as usize + 1];
    let mut tr = TextRange {
        range: Selection { start: 0, end: len },
        text: buffer.as_mut_ptr(),
    };
    let copied = message(control, GET_TEXT_RANGE, 0, &mut tr as *mut _ as isize);
    String::from_utf16_lossy(&buffer[..copied.max(0) as usize]).replace('\r', "\n")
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

pub fn select_line(control: HWND, wrap: bool, line_1based: i32) {
    let Some(start) = line_offset(control, wrap, line_1based) else {
        return;
    };
    let end = line_offset(control, wrap, line_1based + 1).unwrap_or_else(|| length(control));
    select(control, start, end, true);
}

pub fn visible_lines(control: HWND, wrap: bool, max_height: i32) -> (Vec<GutterLine>, i32) {
    if max_height <= 0 {
        return (Vec::new(), 1);
    }
    let first_vis = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize;
    let vis_count = message(control, EM_GETLINECOUNT, 0, 0).max(1) as usize;
    let (active_line, _) = caret(control, wrap);
    let active_line = active_line as i32;

    let pos_y = |char_idx: i32| -> i32 {
        let mut pt = POINT { x: 0, y: 0 };
        message(
            control,
            EM_POSFROMCHAR,
            &mut pt as *mut POINT as usize,
            char_idx as isize,
        );
        pt.y
    };

    if !wrap {
        let mut out = Vec::with_capacity(48);
        for v in first_vis..vis_count {
            let char_idx = message(control, EM_LINEINDEX, v, 0) as i32;
            if char_idx < 0 {
                break;
            }
            let y = pos_y(char_idx);
            if y >= max_height {
                break;
            }
            let line = (v + 1) as i32;
            out.push(GutterLine {
                line,
                y,
                active: line == active_line,
            });
        }
        if out.is_empty() {
            out.push(GutterLine {
                line: 1,
                y: pos_y(0),
                active: active_line == 1,
            });
        }
        return (out, vis_count as i32);
    }

    // Word-wrap mode: show logical line numbers only on the first visual row of each logical line.
    let units = raw_utf16(control);
    let total_logical = units
        .iter()
        .filter(|&&u| u == b'\r' as u16 || u == b'\n' as u16)
        .count() as i32
        + 1;
    let first_char = message(control, EM_LINEINDEX, first_vis, 0).max(0) as usize;
    let (logical, _) = logical_caret_utf16(&units, first_char);
    let mut logical = logical as i32;
    let mut out = Vec::with_capacity(48);
    let mut seen_first_logical = false;

    for v in first_vis..vis_count {
        let char_idx = message(control, EM_LINEINDEX, v, 0);
        if char_idx < 0 {
            break;
        }
        let ci = char_idx as usize;
        let y = pos_y(ci as i32);
        if y >= max_height {
            break;
        }
        let starts_logical = ci == 0
            || units
                .get(ci - 1)
                .is_some_and(|&u| u == b'\r' as u16 || u == b'\n' as u16);
        if starts_logical {
            if seen_first_logical {
                logical += 1;
            }
            seen_first_logical = true;
            out.push(GutterLine {
                line: logical,
                y,
                active: logical == active_line,
            });
        } else if !seen_first_logical {
            // Wrapped continuation scrolled to top: don't emit a duplicate number,
            // and advance `logical` when the next real line begins.
            seen_first_logical = true;
        }
    }
    if out.is_empty() && first_vis == 0 {
        out.push(GutterLine {
            line: 1,
            y: pos_y(0),
            active: active_line == 1,
        });
    }
    (out, total_logical)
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
    fn char_format_struct_matches_win32_layout() {
        assert_eq!(size_of::<CharFormatW>(), 92);
    }

    #[test]
    fn tom_suspend_preserves_undo_for_highlights() {
        unsafe {
            windows_sys::Win32::System::LibraryLoader::LoadLibraryW(windows_sys::w!(
                "Msftedit.dll"
            ));
        }
        let host = unsafe {
            CreateWindowExW(
                0,
                windows_sys::w!("STATIC"),
                windows_sys::w!(""),
                WS_POPUP,
                0,
                0,
                200,
                200,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            )
        };
        let edit = create(host, null_mut(), null_mut());
        assert!(!edit.is_null());
        load(edit, "{\"a\": 42}", false);
        select(edit, 6, 8, false);
        replace(edit, "43");
        assert_eq!(text(edit), "{\"a\": 43}");
        let spans =
            crate::highlight::tokenize(crate::document::Language::Json, "{\"a\": 43}", false);
        assert!(!spans.is_empty());
        apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
        assert!(dirty(edit));
        message(edit, EM_UNDO, 0, 0);
        let after_undo_1 = text(edit);
        unsafe { DestroyWindow(host) };
        assert_eq!(after_undo_1, "{\"a\": 42}");
    }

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

    #[test]
    fn text_prefix_reads_bounded_utf16_range() {
        unsafe {
            windows_sys::Win32::System::LibraryLoader::LoadLibraryW(windows_sys::w!(
                "Msftedit.dll"
            ));
        }
        let host = unsafe {
            CreateWindowExW(
                0,
                windows_sys::w!("STATIC"),
                windows_sys::w!(""),
                WS_POPUP,
                0,
                0,
                200,
                200,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            )
        };
        let edit = create(host, null_mut(), null_mut());
        assert!(!edit.is_null());
        load(edit, "hello 😀\nworld", false);
        assert_eq!(text_prefix(edit, 5), "hello");
        assert_eq!(text_prefix(edit, 64), "hello 😀\nworld");
        unsafe { DestroyWindow(host) };
    }
}
