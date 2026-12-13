use std::{
    ffi::OsStr,
    mem::{size_of, zeroed},
    os::windows::ffi::OsStrExt,
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        AlphaBlend, BLENDFUNCTION, COLOR_HIGHLIGHT, CreateCompatibleBitmap, CreateCompatibleDC,
        CreateRectRgn, CreateSolidBrush, DeleteDC, DeleteObject, FillRect, GetDC, GetSysColor,
        GetUpdateRgn, HDC, HFONT, InvalidateRect, ReleaseDC, SelectClipRgn, SelectObject, SetPixel,
    },
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
    },
    UI::{
        Controls::*,
        Input::KeyboardAndMouse::{
            GetDoubleClickTime, GetKeyState, SetFocus, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN,
            VK_END, VK_ESCAPE, VK_HOME, VK_INSERT, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR,
            VK_RETURN, VK_RIGHT, VK_RWIN, VK_SHIFT, VK_TAB, VK_UP,
        },
        WindowsAndMessaging::*,
    },
};

use crate::multi_cursor::{self, Cursors, Op, Outcome, Sel};

const EX_GET_SEL: u32 = WM_USER + 52;
const EX_LIMIT_TEXT: u32 = WM_USER + 53;
const EX_LINE_FROM_CHAR: u32 = WM_USER + 54;
const EX_SET_SEL: u32 = WM_USER + 55;
const GET_OLE_INTERFACE: u32 = WM_USER + 60;
const PASTE_SPECIAL: u32 = WM_USER + 64;
const SET_BACKGROUND: u32 = WM_USER + 67;
const SET_CHAR_FORMAT: u32 = WM_USER + 68;
const GET_EVENT_MASK: u32 = WM_USER + 59;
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
    /// Ctrl+D selections; the primary one is mirrored into RichEdit's own selection.
    cursors: Option<Cursors>,
    /// Buffer length when `cursors` was stored; any outside edit invalidates the cursors.
    cursors_len: i32,
    /// Set when a key handled for every cursor would also produce a WM_CHAR.
    swallow_char: bool,
    paper: u32,
    dark: bool,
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
    if msg == WM_PAINT {
        return unsafe { paint_with_cursors(hwnd, orig_proc, w, l) };
    }
    if let Some(result) = handle_multi_cursor(hwnd, msg, w) {
        return result;
    }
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

/// Returns a referenced `ITextDocument` for the control; the caller must release it.
fn text_document(control: HWND) -> Option<*mut *const usize> {
    let mut ole: *mut *const usize = null_mut();
    if message(control, GET_OLE_INTERFACE, 0, &mut ole as *mut _ as isize) == 0 || ole.is_null() {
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
        (hr >= 0 && !doc.is_null()).then_some(doc)
    }
}

/// Groups several replacements into one undo step via `ITextDocument::BeginEditCollection`.
struct EditCollection {
    doc: *mut *const usize,
}

impl EditCollection {
    fn begin(control: HWND) -> Option<Self> {
        let doc = text_document(control)?;
        unsafe {
            let begin: unsafe extern "system" fn(*mut *const usize) -> i32 =
                std::mem::transmute(*(*doc).add(20));
            let _ = begin(doc);
        }
        Some(Self { doc })
    }
}

impl Drop for EditCollection {
    fn drop(&mut self) {
        unsafe {
            let vtbl = *self.doc;
            let end: unsafe extern "system" fn(*mut *const usize) -> i32 =
                std::mem::transmute(*vtbl.add(21));
            let release: unsafe extern "system" fn(*mut *const usize) -> u32 =
                std::mem::transmute(*vtbl.add(2));
            let _ = end(self.doc);
            release(self.doc);
        }
    }
}

impl TomGuard {
    fn acquire(control: HWND) -> Option<Self> {
        let doc = text_document(control)?;
        unsafe {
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
    if let Some(state) = subclass_state(control) {
        state.paper = color;
        state.dark = dark;
    }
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
            cursors: None,
            cursors_len: 0,
            swallow_char: false,
            paper: crate::chrome::PAPER,
            dark: false,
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
    clear_cursors(control);
    let buffer = wide(text);
    message(control, STOP_GROUP_TYPING, 0, 0);
    message(control, EM_REPLACESEL, 1, buffer.as_ptr() as isize);
    message(control, STOP_GROUP_TYPING, 0, 0);
}

// Multi-cursor (VS Code style Ctrl+D) glue. RichEdit keeps the primary selection; the extra
// selections live in the subclass state, are painted as an overlay, and every edit is applied
// to all of them inside one TOM edit collection so a single Ctrl+Z reverts it.

const CR: u16 = b'\r' as u16;
const LF: u16 = b'\n' as u16;

fn subclass_state<'a>(control: HWND) -> Option<&'a mut EditSubclassState> {
    let ptr = unsafe { GetPropW(control, SUBCLASS_PROP) } as *mut EditSubclassState;
    // Callers keep this borrow short and never send messages while holding it.
    (!ptr.is_null()).then(|| unsafe { &mut *ptr })
}

fn cursors_match_control(control: HWND, cursors: &Cursors, expected_len: i32) -> bool {
    let sel = selection(control);
    let primary = cursors.primary();
    length(control) == expected_len
        && primary.start() == sel.start.max(0) as usize
        && primary.end() == sel.end.max(0) as usize
}

/// Takes the stored cursors out of the state if they still describe the control's contents.
fn take_cursors(control: HWND) -> Option<Cursors> {
    let (cursors, expected) = {
        let state = subclass_state(control)?;
        (state.cursors.take()?, state.cursors_len)
    };
    cursors_match_control(control, &cursors, expected).then_some(cursors)
}

/// Copies the stored cursors (without consuming them) when more than one is active.
fn multi_cursor_snapshot(control: HWND) -> Option<(Cursors, bool)> {
    let (cursors, expected, dark) = {
        let state = subclass_state(control)?;
        let cursors = state.cursors.as_ref().filter(|c| c.is_multi())?.clone();
        (cursors, state.cursors_len, state.dark)
    };
    cursors_match_control(control, &cursors, expected).then_some((cursors, dark))
}

fn store_cursors(control: HWND, cursors: Cursors) {
    let len = length(control);
    if let Some(state) = subclass_state(control) {
        state.cursors = Some(cursors);
        state.cursors_len = len;
    }
}

fn show_primary(control: HWND, cursors: &Cursors, scroll: bool) {
    let primary = cursors.primary();
    if primary.anchor > primary.active {
        message(control, EM_SETSEL, primary.anchor, primary.active as isize);
    } else {
        select(control, primary.anchor as i32, primary.active as i32, false);
    }
    if scroll {
        message(control, EM_SCROLLCARET, 0, 0);
    }
    unsafe { InvalidateRect(control, null(), 0) };
}

fn run_cursor_command(
    control: HWND,
    command: impl FnOnce(&mut Cursors, &[u16]) -> Outcome,
) -> (Outcome, usize) {
    let units = raw_utf16(control);
    let mut cursors = take_cursors(control).unwrap_or_else(|| {
        let sel = selection(control);
        Cursors::single(Sel::range(
            sel.start.max(0) as usize,
            sel.end.max(0) as usize,
        ))
    });
    let outcome = command(&mut cursors, &units);
    show_primary(control, &cursors, true);
    let count = cursors.sels.len();
    store_cursors(control, cursors);
    (outcome, count)
}

/// Ctrl+D: selects the word under the caret, then adds the next occurrence as another cursor.
pub fn add_next_occurrence(control: HWND) -> (Outcome, usize) {
    run_cursor_command(control, |cursors, text| cursors.add_next(text))
}

/// Ctrl+K Ctrl+D: moves the newest selection to the next occurrence.
pub fn skip_occurrence(control: HWND) -> (Outcome, usize) {
    run_cursor_command(control, |cursors, text| cursors.skip(text))
}

/// Ctrl+Shift+L: selects every occurrence of the current selection or word.
pub fn select_all_occurrences(control: HWND) -> (Outcome, usize) {
    run_cursor_command(control, |cursors, text| cursors.select_all(text))
}

/// Ctrl+U: removes the newest cursor and returns how many remain.
pub fn remove_last_cursor(control: HWND) -> usize {
    let Some(mut cursors) = take_cursors(control) else {
        return 1;
    };
    cursors.undo_last();
    show_primary(control, &cursors, true);
    let count = cursors.sels.len();
    store_cursors(control, cursors);
    count
}

/// Drops every extra cursor, leaving RichEdit's own selection untouched.
pub fn clear_cursors(control: HWND) {
    let had_multi = subclass_state(control)
        .and_then(|state| state.cursors.take())
        .is_some_and(|cursors| cursors.is_multi());
    if had_multi {
        unsafe {
            InvalidateRect(control, null(), 0);
            let parent = GetParent(control);
            if !parent.is_null() {
                InvalidateRect(parent, null(), 0);
            }
        }
    }
}

pub fn cursor_count(control: HWND) -> usize {
    multi_cursor_snapshot(control).map_or(1, |(cursors, _)| cursors.sels.len())
}

fn is_read_only(control: HWND) -> bool {
    (unsafe { GetWindowLongW(control, GWL_STYLE) } as u32 & ES_READONLY as u32) != 0
}

fn notify_change(control: HWND) {
    unsafe {
        let parent = GetParent(control);
        if !parent.is_null() {
            let id = GetDlgCtrlID(control) as u32 as usize & 0xFFFF;
            SendMessageW(
                parent,
                WM_COMMAND,
                ((EN_CHANGE as usize) << 16) | id,
                control as isize,
            );
        }
    }
}

fn apply_cursor_ops(control: HWND, cursors: Cursors, ops: Vec<Op>) {
    if ops.is_empty() || is_read_only(control) {
        show_primary(control, &cursors, true);
        store_cursors(control, cursors);
        return;
    }
    let mask = message(control, GET_EVENT_MASK, 0, 0);
    message(control, WM_SETREDRAW, 0, 0);
    message(control, SET_EVENT_MASK, 0, 0);
    {
        let _group = EditCollection::begin(control);
        for op in ops.iter().rev() {
            let range = Selection {
                start: op.start as i32,
                end: op.end as i32,
            };
            message(control, EX_SET_SEL, 0, &range as *const Selection as isize);
            let mut buffer = op.text.clone();
            buffer.push(0);
            message(control, EM_REPLACESEL, 1, buffer.as_ptr() as isize);
        }
    }
    message(control, SET_EVENT_MASK, 0, mask);
    message(control, WM_SETREDRAW, 1, 0);
    show_primary(control, &cursors, true);
    store_cursors(control, cursors);
    notify_change(control);
}

fn clipboard_text(owner: HWND) -> Option<Vec<u16>> {
    unsafe {
        if OpenClipboard(owner) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT as u32);
        let mut out = None;
        if !handle.is_null() {
            let ptr = GlobalLock(handle) as *const u16;
            if !ptr.is_null() {
                let mut len = 0;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                out = Some(std::slice::from_raw_parts(ptr, len).to_vec());
                GlobalUnlock(handle);
            }
        }
        CloseClipboard();
        out
    }
}

fn set_clipboard_text(owner: HWND, units: &[u16]) -> bool {
    unsafe {
        if OpenClipboard(owner) == 0 {
            return false;
        }
        EmptyClipboard();
        let bytes = (units.len() + 1) * 2;
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
        let mut ok = false;
        if !memory.is_null() {
            let ptr = GlobalLock(memory) as *mut u16;
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(units.as_ptr(), ptr, units.len());
                *ptr.add(units.len()) = 0;
                GlobalUnlock(memory);
                ok = !SetClipboardData(CF_UNICODETEXT as u32, memory).is_null();
            }
        }
        CloseClipboard();
        ok
    }
}

fn copy_cursors(control: HWND, cursors: &Cursors, text: &[u16]) {
    let pieces = cursors.selected_texts(text);
    if pieces.is_empty() {
        return;
    }
    let mut out = Vec::new();
    for (index, piece) in pieces.iter().enumerate() {
        if index > 0 {
            out.extend([CR, LF]);
        }
        for &unit in *piece {
            if unit == CR {
                out.extend([CR, LF]);
            } else {
                out.push(unit);
            }
        }
    }
    set_clipboard_text(control, &out);
}

fn normalize_breaks(units: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(units.len());
    let mut iter = units.iter().copied().peekable();
    while let Some(unit) = iter.next() {
        if unit == CR {
            if iter.peek() == Some(&LF) {
                iter.next();
            }
            out.push(CR);
        } else if unit == LF {
            out.push(CR);
        } else {
            out.push(unit);
        }
    }
    out
}

fn paste_cursors(control: HWND, cursors: &mut Cursors) -> Vec<Op> {
    let Some(clip) = clipboard_text(control) else {
        return Vec::new();
    };
    let clip = normalize_breaks(&clip);
    match multi_cursor::split_paste(&clip, cursors.sels.len()) {
        Some(pieces) => cursors.insert_each(&pieces),
        None => cursors.insert(&clip),
    }
}

/// Routes typing, deletion, caret movement and clipboard commands to every cursor while more
/// than one is active. Returns `None` to let RichEdit handle the message itself.
fn handle_multi_cursor(hwnd: HWND, msg: u32, w: WPARAM) -> Option<LRESULT> {
    match msg {
        WM_LBUTTONDOWN
        | WM_RBUTTONDOWN
        | WM_MBUTTONDOWN
        | WM_IME_STARTCOMPOSITION
        | EM_UNDO
        | WM_UNDO
        | REDO
        | WM_SETTEXT
        | SET_TEXT => {
            clear_cursors(hwnd);
            return None;
        }
        WM_KEYDOWN | WM_CHAR | WM_COPY | WM_CUT | WM_PASTE | PASTE_SPECIAL => {}
        _ => return None,
    }
    let swallow = subclass_state(hwnd).is_some_and(|state| std::mem::take(&mut state.swallow_char));
    if msg == WM_CHAR && swallow {
        return Some(0);
    }
    let multi = subclass_state(hwnd)
        .is_some_and(|state| state.cursors.as_ref().is_some_and(Cursors::is_multi));
    if !multi {
        return None;
    }
    let Some(mut cursors) = take_cursors(hwnd) else {
        unsafe { InvalidateRect(hwnd, null(), 0) };
        return None;
    };
    let units = raw_utf16(hwnd);
    let down = |key: u16| unsafe { GetKeyState(key as i32) } < 0;
    let mut swallow_next = false;
    let ops = match msg {
        WM_CHAR => {
            let unit = w as u16;
            if unit < 0x20 || unit == 0x7F {
                Some(Vec::new())
            } else {
                Some(cursors.insert(&[unit]))
            }
        }
        WM_COPY => {
            copy_cursors(hwnd, &cursors, &units);
            Some(Vec::new())
        }
        WM_CUT => {
            copy_cursors(hwnd, &cursors, &units);
            Some(cursors.insert(&[]))
        }
        WM_PASTE | PASTE_SPECIAL => Some(paste_cursors(hwnd, &mut cursors)),
        _ => {
            let (ctrl, shift, alt) = (down(VK_CONTROL), down(VK_SHIFT), down(VK_MENU));
            let key = w as u16;
            let letter = |ch: u8| ctrl && !shift && !alt && key == ch as u16;
            match key {
                VK_CONTROL | VK_SHIFT | VK_MENU | VK_LWIN | VK_RWIN => None,
                VK_ESCAPE => {
                    cursors.collapse();
                    swallow_next = true;
                    Some(Vec::new())
                }
                VK_BACK if !alt => {
                    swallow_next = true;
                    Some(cursors.backspace(&units, ctrl))
                }
                VK_DELETE if shift && !ctrl && !alt => {
                    copy_cursors(hwnd, &cursors, &units);
                    Some(cursors.insert(&[]))
                }
                VK_DELETE if !alt => Some(cursors.delete(&units, ctrl)),
                VK_LEFT | VK_RIGHT if !alt => {
                    cursors.move_horizontal(&units, key == VK_RIGHT, ctrl, shift);
                    Some(Vec::new())
                }
                VK_HOME | VK_END if !ctrl && !alt => {
                    cursors.move_home_end(&units, key == VK_END, shift);
                    Some(Vec::new())
                }
                VK_RETURN if !ctrl && !alt => {
                    swallow_next = true;
                    Some(cursors.insert(&[CR]))
                }
                VK_TAB if !ctrl && !alt => {
                    swallow_next = true;
                    Some(if shift {
                        Vec::new()
                    } else {
                        cursors.insert(&[b'\t' as u16])
                    })
                }
                VK_INSERT if ctrl && !shift && !alt => {
                    copy_cursors(hwnd, &cursors, &units);
                    Some(Vec::new())
                }
                VK_INSERT if shift && !ctrl && !alt => Some(paste_cursors(hwnd, &mut cursors)),
                _ if letter(b'C') => {
                    copy_cursors(hwnd, &cursors, &units);
                    swallow_next = true;
                    Some(Vec::new())
                }
                _ if letter(b'X') => {
                    copy_cursors(hwnd, &cursors, &units);
                    swallow_next = true;
                    Some(cursors.insert(&[]))
                }
                _ if letter(b'V') => {
                    swallow_next = true;
                    Some(paste_cursors(hwnd, &mut cursors))
                }
                _ if ctrl || alt || matches!(key, VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT) => {
                    // Vertical moves, Ctrl+A, Ctrl+Home, ... fall back to a single cursor.
                    cursors.collapse();
                    show_primary(hwnd, &cursors, false);
                    store_cursors(hwnd, cursors);
                    let parent = unsafe { GetParent(hwnd) };
                    if !parent.is_null() {
                        unsafe { InvalidateRect(parent, null(), 0) };
                    }
                    return None;
                }
                _ => None,
            }
        }
    };
    match ops {
        None => {
            store_cursors(hwnd, cursors);
            None
        }
        Some(ops) => {
            let collapsed = !cursors.is_multi();
            apply_cursor_ops(hwnd, cursors, ops);
            if collapsed {
                let parent = unsafe { GetParent(hwnd) };
                if !parent.is_null() {
                    unsafe { InvalidateRect(parent, null(), 0) };
                }
            }
            if swallow_next {
                if let Some(state) = subclass_state(hwnd) {
                    state.swallow_char = true;
                }
            }
            Some(0)
        }
    }
}

fn char_pos(control: HWND, cp: usize) -> POINT {
    let mut pt = POINT { x: 0, y: 0 };
    message(
        control,
        EM_POSFROMCHAR,
        &mut pt as *mut POINT as usize,
        cp as isize,
    );
    pt
}

fn overlay_line_height(control: HWND) -> i32 {
    if message(control, EM_GETLINECOUNT, 0, 0) >= 2 {
        let first = message(control, EM_LINEINDEX, 0, 0).max(0) as usize;
        let second = message(control, EM_LINEINDEX, 1, 0);
        if second > 0 {
            let gap = char_pos(control, second as usize).y - char_pos(control, first).y;
            if gap > 0 {
                return gap;
            }
        }
    }
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(control) }.max(96) as i32;
    let zoom = zoom(control).unwrap_or(100) as i32;
    (19 * dpi / 96 * zoom / 100).max(8)
}

/// Paints RichEdit, then draws the extra selections and carets clipped to the repainted area.
unsafe fn paint_with_cursors(hwnd: HWND, orig: WNDPROC, w: WPARAM, l: LPARAM) -> LRESULT {
    let Some((cursors, dark)) = multi_cursor_snapshot(hwnd) else {
        return unsafe { CallWindowProcW(orig, hwnd, WM_PAINT, w, l) };
    };
    unsafe {
        let region = CreateRectRgn(0, 0, 0, 0);
        let kind = GetUpdateRgn(hwnd, region, 0);
        let result = CallWindowProcW(orig, hwnd, WM_PAINT, w, l);
        if kind > 1 {
            let dc = GetDC(hwnd);
            if !dc.is_null() {
                SelectClipRgn(dc, region);
                draw_cursors(hwnd, dc, &cursors, dark);
                ReleaseDC(hwnd, dc);
            }
        }
        DeleteObject(region as _);
        result
    }
}

unsafe fn draw_cursors(control: HWND, dc: HDC, cursors: &Cursors, dark: bool) {
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    let len = length(control).max(0) as usize;
    let line_h = overlay_line_height(control);
    let char_w = (line_h / 2).max(4);
    let extras = &cursors.sels[..cursors.sels.len().saturating_sub(1)];
    let first_visible = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0);
    let visible_lines = (client.bottom / line_h.max(1)) as isize + 2;

    unsafe {
        let mem = CreateCompatibleDC(dc);
        let pixel = CreateCompatibleBitmap(dc, 1, 1);
        if !mem.is_null() && !pixel.is_null() {
            let old = SelectObject(mem, pixel as _);
            SetPixel(mem, 0, 0, GetSysColor(COLOR_HIGHLIGHT));
            let blend = BLENDFUNCTION {
                BlendOp: 0,
                BlendFlags: 0,
                SourceConstantAlpha: if dark { 140 } else { 100 },
                AlphaFormat: 0,
            };
            for sel in extras.iter().filter(|sel| !sel.is_empty()) {
                let (start, end) = (sel.start().min(len), sel.end().min(len));
                let first =
                    message(control, EX_LINE_FROM_CHAR, 0, start as isize).max(first_visible);
                let last = message(control, EX_LINE_FROM_CHAR, 0, end as isize)
                    .min(first_visible + visible_lines);
                for line in first..=last {
                    let line_start = message(control, EM_LINEINDEX, line as usize, 0);
                    if line_start < 0 {
                        break;
                    }
                    let next = message(control, EM_LINEINDEX, (line + 1) as usize, 0);
                    let next = if next < 0 { len } else { next as usize };
                    let seg_start = start.max(line_start as usize);
                    let seg_end = end.min(next);
                    if seg_start >= seg_end {
                        continue;
                    }
                    let top_left = char_pos(control, seg_start);
                    let right = if seg_end == next && seg_end < len {
                        char_pos(control, seg_end - 1).x + char_w
                    } else {
                        char_pos(control, seg_end).x
                    };
                    let width = (right - top_left.x).max(1);
                    AlphaBlend(
                        dc, top_left.x, top_left.y, width, line_h, mem, 0, 0, 1, 1, blend,
                    );
                }
            }
            SelectObject(mem, old);
        }
        if !pixel.is_null() {
            DeleteObject(pixel as _);
        }
        if !mem.is_null() {
            DeleteDC(mem);
        }

        let brush = CreateSolidBrush(crate::highlight::default_color(dark));
        let caret_w = (line_h / 12).max(2);
        for sel in extras {
            let pt = char_pos(control, sel.active.min(len));
            if pt.y + line_h < 0 || pt.y > client.bottom {
                continue;
            }
            let rect = RECT {
                left: pt.x,
                top: pt.y,
                right: pt.x + caret_w,
                bottom: pt.y + line_h,
            };
            FillRect(dc, &rect, brush);
        }
        DeleteObject(brush as _);
    }
}

// Markdown preview: a read-only RichEdit fed by `markdown_preview::render`.

const GET_CHAR_FORMAT: u32 = WM_USER + 58;
const SET_PARA_FORMAT: u32 = WM_USER + 71;
const SCF_DEFAULT: usize = 0;
const CFM_BOLD: u32 = 0x0001;
const CFM_ITALIC: u32 = 0x0002;
const CFM_UNDERLINE: u32 = 0x0004;
const CFM_STRIKEOUT: u32 = 0x0008;
const CFM_LINK: u32 = 0x0020;
const CFM_SIZE: u32 = 0x8000_0000;
const CFM_FACE: u32 = 0x2000_0000;
const CFM_BACKCOLOR: u32 = 0x0400_0000;
const CFE_AUTOBACKCOLOR: u32 = CFM_BACKCOLOR;
const PFM_STARTINDENT: u32 = 0x0001;
const PFM_OFFSET: u32 = 0x0004;
const PFM_TABSTOPS: u32 = 0x0010;
const PFM_SPACEBEFORE: u32 = 0x0040;
const PFM_SPACEAFTER: u32 = 0x0080;
const ENM_LINK: isize = 0x0400_0000;
pub const EN_LINK: u32 = 0x070B;
/// Twips of the 15 px preview font at 96 DPI; layout twips are scaled against it.
const NOMINAL_PREVIEW_TWIPS: i32 = 225;

#[repr(C)]
struct CharFormat2W {
    base: CharFormatW,
    weight: u16,
    spacing: i16,
    back_color: u32,
    lcid: u32,
    reserved: u32,
    style: i16,
    kerning: u16,
    underline_type: u8,
    animation: u8,
    rev_author: u8,
    underline_color: u8,
}

#[repr(C)]
struct ParaFormat2 {
    cb_size: u32,
    mask: u32,
    numbering: u16,
    effects: u16,
    start_indent: i32,
    right_indent: i32,
    offset: i32,
    alignment: u16,
    tab_count: i16,
    tabs: [i32; 32],
    space_before: i32,
    space_after: i32,
    line_spacing: i32,
    style: i16,
    line_spacing_rule: u8,
    outline_level: u8,
    shading_weight: u16,
    shading_style: u16,
    numbering_start: u16,
    numbering_style: u16,
    numbering_tab: u16,
    border_space: u16,
    border_width: u16,
    borders: u16,
}

/// `EN_LINK` notification payload.
#[repr(C)]
pub struct EnLink {
    pub header: NMHDR,
    pub msg: u32,
    pub w: WPARAM,
    pub l: LPARAM,
    pub range: Selection,
}

struct PreviewColors {
    ink: u32,
    muted: u32,
    link: u32,
    code_ink: u32,
    code_bg: u32,
}

impl PreviewColors {
    fn for_theme(dark: bool) -> Self {
        let rgb = |r: u32, g: u32, b: u32| r | (g << 8) | (b << 16);
        if dark {
            Self {
                ink: crate::highlight::COLOR_DEFAULT_DARK,
                muted: rgb(150, 158, 150),
                link: rgb(110, 170, 240),
                code_ink: rgb(222, 226, 214),
                code_bg: rgb(44, 49, 45),
            }
        } else {
            Self {
                ink: crate::highlight::COLOR_DEFAULT,
                muted: rgb(108, 116, 108),
                link: rgb(28, 98, 186),
                code_ink: rgb(52, 58, 52),
                code_bg: rgb(236, 234, 226),
            }
        }
    }
}

pub fn create_preview(parent: HWND, instance: HINSTANCE, font: HFONT) -> HWND {
    let control = unsafe {
        CreateWindowExW(
            0,
            windows_sys::w!("RICHEDIT50W"),
            windows_sys::w!(""),
            WS_CHILD
                | WS_VSCROLL
                | ES_MULTILINE as u32
                | ES_AUTOVSCROLL as u32
                | ES_READONLY as u32,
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
        message(control, SET_UNDO_LIMIT, 0, 0);
        message(control, SET_TARGET, 0, 0);
        message(control, SET_EVENT_MASK, 0, ENM_LINK);
        set_font(control, font);
    }
    control
}

fn face(name: &str) -> [u16; 32] {
    let mut out = [0u16; 32];
    for (slot, unit) in out.iter_mut().zip(name.encode_utf16().take(31)) {
        *slot = unit;
    }
    out
}

fn preview_char_format(
    style: &crate::markdown_preview::Style,
    base_twips: i32,
    colors: &PreviewColors,
) -> CharFormat2W {
    let mut cf: CharFormat2W = unsafe { zeroed() };
    cf.base.cb_size = size_of::<CharFormat2W>() as u32;
    cf.base.dw_mask = CFM_BOLD
        | CFM_ITALIC
        | CFM_UNDERLINE
        | CFM_STRIKEOUT
        | CFM_LINK
        | CFM_COLOR
        | CFM_FACE
        | CFM_SIZE
        | CFM_BACKCOLOR;
    let mono = style.code || style.mono;
    let scale = match style.heading {
        1 => 1.9,
        2 => 1.5,
        3 => 1.25,
        4 => 1.1,
        6 => 0.95,
        _ if mono => 0.9,
        _ => 1.0,
    };
    cf.base.y_height = (base_twips as f32 * scale).round() as i32;
    cf.base.sz_face_name = face(if mono { "Consolas" } else { "Segoe UI" });
    cf.base.cr_text_color = if style.link {
        colors.link
    } else if style.code {
        colors.code_ink
    } else if style.muted {
        colors.muted
    } else {
        colors.ink
    };
    let mut effects = 0;
    if style.bold {
        effects |= CFM_BOLD;
    }
    if style.italic {
        effects |= CFM_ITALIC;
    }
    if style.strike {
        effects |= CFM_STRIKEOUT;
    }
    if style.link {
        effects |= CFM_UNDERLINE | CFM_LINK;
    }
    if style.code {
        cf.back_color = colors.code_bg;
    } else {
        effects |= CFE_AUTOBACKCOLOR;
    }
    cf.base.dw_effects = effects;
    cf
}

/// Replaces the preview's contents with `rendered`, keeping the scroll position.
pub fn render_preview(control: HWND, rendered: &crate::markdown_preview::Rendered, dark: bool) {
    let colors = PreviewColors::for_theme(dark);
    let mut scroll = POINT { x: 0, y: 0 };
    message(
        control,
        GET_SCROLL_POS,
        0,
        &mut scroll as *mut POINT as isize,
    );
    message(control, WM_SETREDRAW, 0, 0);
    message(control, SET_EVENT_MASK, 0, 0);
    message(control, EM_SETREADONLY, 0, 0);

    let options = TextOptions {
        flags: 0,
        codepage: UTF16_CODEPAGE,
    };
    let buffer = wide(&rendered.text);
    message(
        control,
        SET_TEXT,
        &options as *const _ as usize,
        buffer.as_ptr() as isize,
    );
    {
        let _tom = TomGuard::acquire(control);
        let mut default: CharFormat2W = unsafe { zeroed() };
        default.base.cb_size = size_of::<CharFormat2W>() as u32;
        message(
            control,
            GET_CHAR_FORMAT,
            SCF_DEFAULT,
            &mut default as *mut CharFormat2W as isize,
        );
        let base_twips = if default.base.y_height > 0 {
            default.base.y_height
        } else {
            NOMINAL_PREVIEW_TWIPS
        };
        let twips = |value: i32| value * base_twips / NOMINAL_PREVIEW_TWIPS;
        let plain = preview_char_format(&Default::default(), base_twips, &colors);
        message(
            control,
            SET_CHAR_FORMAT,
            SCF_ALL,
            &plain as *const _ as isize,
        );

        for block in &rendered.blocks {
            let mut pf: ParaFormat2 = unsafe { zeroed() };
            pf.cb_size = size_of::<ParaFormat2>() as u32;
            pf.mask = PFM_STARTINDENT | PFM_OFFSET | PFM_SPACEBEFORE | PFM_SPACEAFTER;
            pf.start_indent = twips(block.layout.indent);
            pf.offset = twips(block.layout.offset);
            pf.space_before = twips(block.layout.space_before);
            pf.space_after = twips(block.layout.space_after);
            if block.layout.offset > 0 {
                pf.mask |= PFM_TABSTOPS;
                pf.tab_count = 1;
                pf.tabs[0] = pf.start_indent + pf.offset;
            }
            select(control, block.start as i32, block.end as i32, false);
            message(control, SET_PARA_FORMAT, 0, &pf as *const _ as isize);
        }
        for span in &rendered.spans {
            if span.style == Default::default() {
                continue;
            }
            let cf = preview_char_format(&span.style, base_twips, &colors);
            select(control, span.start as i32, span.end as i32, false);
            message(
                control,
                SET_CHAR_FORMAT,
                SCF_SELECTION,
                &cf as *const _ as isize,
            );
        }
        select(control, 0, 0, false);
    }
    message(control, SET_SCROLL_POS, 0, &scroll as *const POINT as isize);
    message(control, EM_SETREADONLY, 1, 0);
    message(control, SET_EVENT_MASK, 0, ENM_LINK);
    message(control, WM_SETREDRAW, 1, 0);
    unsafe { InvalidateRect(control, null(), 1) };
}

/// Scrolls the preview so the block rendered from the editor's top visible line is at its top,
/// interpolating between block anchors.
pub fn sync_preview_scroll(edit: HWND, preview: HWND, anchors: &[crate::markdown_preview::Anchor]) {
    if anchors.is_empty() {
        return;
    }
    let first_visible = message(edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize;
    if first_visible == 0 {
        message(
            preview,
            SET_SCROLL_POS,
            0,
            &POINT { x: 0, y: 0 } as *const POINT as isize,
        );
        return;
    }
    let top = message(edit, EM_LINEINDEX, first_visible, 0).max(0) as u32;
    let index = anchors
        .iter()
        .rposition(|anchor| anchor.source <= top)
        .unwrap_or(0);
    let mut scroll = POINT { x: 0, y: 0 };
    message(
        preview,
        GET_SCROLL_POS,
        0,
        &mut scroll as *mut POINT as isize,
    );
    let mut rect = RECT::default();
    message(preview, EM_GETRECT, 0, &mut rect as *mut RECT as isize);
    let doc_y = |cp: u32| char_pos(preview, cp as usize).y - rect.top + scroll.y;
    let here = anchors[index];
    let mut target = doc_y(here.preview) as f64;
    if let Some(next) = anchors.get(index + 1) {
        let span = (next.source - here.source).max(1) as f64;
        let fraction = ((top - here.source) as f64 / span).clamp(0.0, 1.0);
        target += (doc_y(next.preview) as f64 - target) * fraction;
    }
    let target = POINT {
        x: 0,
        y: target.max(0.0).round() as i32,
    };
    message(preview, SET_SCROLL_POS, 0, &target as *const POINT as isize);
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
        assert_eq!(size_of::<CharFormat2W>(), 116);
        assert_eq!(size_of::<ParaFormat2>(), 188);
    }

    fn test_host() -> HWND {
        unsafe {
            windows_sys::Win32::System::LibraryLoader::LoadLibraryW(windows_sys::w!(
                "Msftedit.dll"
            ));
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
        }
    }

    #[test]
    fn ctrl_d_cursors_type_delete_and_undo_as_one_step() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        assert!(!edit.is_null());
        load(edit, "let a = a + a;\nfoo", false);
        select(edit, 4, 4, false);
        assert_eq!(add_next_occurrence(edit), (Outcome::SelectedWord, 1));
        assert_eq!(add_next_occurrence(edit), (Outcome::Added, 2));
        assert_eq!(add_next_occurrence(edit), (Outcome::Added, 3));
        assert_eq!(add_next_occurrence(edit).0, Outcome::NoMatch);
        assert_eq!(cursor_count(edit), 3);

        for ch in "xy".encode_utf16() {
            message(edit, WM_CHAR, ch as usize, 0);
        }
        assert_eq!(text(edit), "let xy = xy + xy;\nfoo");
        message(edit, WM_KEYDOWN, VK_BACK as usize, 0);
        message(edit, WM_CHAR, 0x08, 0);
        assert_eq!(text(edit), "let x = x + x;\nfoo");
        assert_eq!(cursor_count(edit), 3);

        message(edit, EM_UNDO, 0, 0);
        assert_eq!(text(edit), "let xy = xy + xy;\nfoo");
        assert_eq!(cursor_count(edit), 1, "undo drops the extra cursors");

        select(edit, 4, 4, false);
        add_next_occurrence(edit);
        add_next_occurrence(edit);
        assert_eq!(remove_last_cursor(edit), 1);
        add_next_occurrence(edit);
        message(edit, WM_KEYDOWN, VK_ESCAPE as usize, 0);
        assert_eq!(cursor_count(edit), 1);
        assert_eq!(selection(edit), Selection { start: 9, end: 11 });

        select(edit, 0, 0, false);
        assert_eq!(select_all_occurrences(edit), (Outcome::SelectedWord, 1));
        select(edit, 4, 4, false);
        assert_eq!(select_all_occurrences(edit), (Outcome::Added, 3));
        replace(edit, "z");
        assert_eq!(cursor_count(edit), 1, "outside edits clear the cursors");
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn preview_renders_markdown_with_formatting_and_links() {
        let host = test_host();
        let preview = create_preview(host, null_mut(), null_mut());
        assert!(!preview.is_null());
        let rendered = crate::markdown_preview::render("# Hi\n\nSee [site](https://example.com)\n");
        render_preview(preview, &rendered, false);
        assert_eq!(text(preview), "Hi\nSee site");
        let mut cf: CharFormat2W = unsafe { zeroed() };
        cf.base.cb_size = size_of::<CharFormat2W>() as u32;
        select(preview, 0, 2, false);
        message(
            preview,
            GET_CHAR_FORMAT,
            SCF_SELECTION,
            &mut cf as *mut _ as isize,
        );
        assert_ne!(cf.base.dw_effects & CFM_BOLD, 0);
        select(preview, 7, 9, false);
        message(
            preview,
            GET_CHAR_FORMAT,
            SCF_SELECTION,
            &mut cf as *mut _ as isize,
        );
        assert_ne!(cf.base.dw_effects & CFM_LINK, 0);
        assert!(is_read_only(preview));
        unsafe { DestroyWindow(host) };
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
