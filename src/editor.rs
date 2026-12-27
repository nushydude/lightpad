use std::{
    cell::LazyCell,
    ffi::OsStr,
    mem::{size_of, zeroed},
    os::windows::ffi::OsStrExt,
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{
        AlphaBlend, BLENDFUNCTION, COLOR_HIGHLIGHT, CreateCompatibleBitmap, CreateCompatibleDC,
        CreatePen, CreateRectRgn, CreateSolidBrush, DeleteDC, DeleteObject, FillRect, FrameRect,
        GetDC, GetSysColor, GetUpdateRgn, HDC, HFONT, InvalidateRect, LineTo, MoveToEx, PS_SOLID,
        ReleaseDC, SelectClipRgn, SelectObject, SetPixel,
    },
    System::{
        DataExchange::{
            CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
            IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
        },
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
    },
    UI::{
        Controls::*,
        Input::KeyboardAndMouse::{
            GetDoubleClickTime, GetKeyState, GetKeyboardLayout, MAPVK_VK_TO_VSC, MapVirtualKeyExW,
            ReleaseCapture, SetCapture, SetFocus, ToUnicodeEx, VK_BACK, VK_CONTROL, VK_DELETE,
            VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_INSERT, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT,
            VK_OEM_PLUS, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_RWIN, VK_SHIFT, VK_TAB, VK_UP,
        },
        WindowsAndMessaging::*,
    },
};

use crate::diff::{DiffBand, DiffKind};
use crate::edit_history::{History, Kind};
use crate::highlight::HighlightSpan;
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
const FIND_WORD_BREAK: u32 = WM_USER + 76;
const SET_UNDO_LIMIT: u32 = WM_USER + 82;
pub const REDO: u32 = WM_USER + 84;
const CAN_REDO: u32 = WM_USER + 85;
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
pub const WM_APP_CLIPBOARD_FAILED: u32 = WM_APP + 0x55;
/// Sent to an editor by itself, at the position in `WPARAM`.
const INSERT_DROPPED: u32 = WM_APP + 0x58;
const SUBCLASS_PROP: *const u16 = windows_sys::w!("LightpadEditSubclass");

#[derive(Debug, Clone)]
struct LineIndex {
    starts: Vec<u32>,
    len: u32,
}

impl LineIndex {
    fn from_utf16(units: &[u16]) -> Self {
        let mut starts = vec![0u32];
        for (idx, &unit) in units.iter().enumerate() {
            if unit == CR || unit == LF {
                if let Ok(next) = u32::try_from(idx + 1) {
                    starts.push(next);
                }
            }
        }
        Self {
            starts,
            len: u32::try_from(units.len()).unwrap_or(u32::MAX),
        }
    }

    /// Makes the index of the text before `change` one of the text after it. `units` is what the
    /// changed span holds now.
    fn splice(&mut self, change: Change, units: &[u16]) {
        let [start, old_end, new_end] =
            [change.start, change.old_end, change.new_end].map(|at| at as u32);
        let from = self.starts.partition_point(|&at| at <= start);
        let to = self.starts.partition_point(|&at| at <= old_end);
        for at in &mut self.starts[to..] {
            *at = *at - old_end + new_end;
        }
        let breaks = (start + 1..)
            .zip(units)
            .filter(|&(_, &unit)| unit == CR || unit == LF)
            .map(|(next, _)| next);
        self.starts.splice(from..to, breaks);
        self.len = self.len - old_end + new_end;
    }

    fn logical_line_count(&self) -> i32 {
        i32::try_from(self.starts.len()).unwrap_or(i32::MAX)
    }

    fn longest_line(&self) -> u32 {
        let ends = self.starts[1..].iter().chain([&self.len]);
        let lengths = self.starts.iter().zip(ends).map(|(start, end)| end - start);
        lengths.max().unwrap_or(0)
    }

    /// How much of its line is before `start`, and after `end`. A break right next to them does not
    /// count, as Backspace and Delete remove it.
    fn around(&self, start: i32, end: i32) -> (u32, u32) {
        let (start, end) = (start.max(0) as u32, (end.max(0) as u32).min(self.len));
        let first = self.starts.partition_point(|&at| at < start.max(1));
        let last = self.starts.partition_point(|&at| at <= end + 1);
        let line_end = self.starts.get(last).copied().unwrap_or(self.len);
        (start - self.starts[first - 1], line_end.saturating_sub(end))
    }

    fn logical_caret(&self, pos: usize) -> (isize, isize) {
        let clamped = pos.min(self.len as usize) as u32;
        let line = self.starts.partition_point(|&start| start <= clamped);
        let line_start = self.starts[line - 1] as usize;
        (line as isize, (clamped as usize - line_start) as isize + 1)
    }

    fn logical_line_offset(&self, line_1based: usize) -> Option<i32> {
        if line_1based == 0 {
            return None;
        }
        self.starts
            .get(line_1based - 1)
            .and_then(|&off| i32::try_from(off).ok())
    }

    fn is_logical_line_start(&self, char_idx: usize) -> bool {
        u32::try_from(char_idx).is_ok_and(|idx| self.starts.binary_search(&idx).is_ok())
    }
}

/// Visual overlay options for an editor control (BL-027..BL-030).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisualAids {
    pub highlight_current_line: bool,
    pub show_whitespace: bool,
    pub highlight_brackets: bool,
    pub highlight_occurrences: bool,
}

impl Default for VisualAids {
    fn default() -> Self {
        Self {
            highlight_current_line: true,
            show_whitespace: false,
            highlight_brackets: true,
            highlight_occurrences: true,
        }
    }
}

const MAX_BRACKET_SCAN: usize = 65_536;
const MAX_OCCURRENCE_SCAN: usize = 262_144;
const MAX_OCCURRENCE_HITS: usize = 200;

/// Finds the matching bracket `(pos_a, pos_b)` for a delimiter at or immediately before `caret`.
/// Bounded to `MAX_BRACKET_SCAN` UTF-16 units; returns `None` if unmatched or not on a bracket.
pub fn find_matching_bracket(units: &[u16], caret: usize) -> Option<(usize, usize)> {
    if units.is_empty() {
        return None;
    }
    let classify = |u: u16| -> Option<(u16, bool)> {
        match u as u8 as char {
            '(' if u < 128 => Some((b')' as u16, true)),
            '[' if u < 128 => Some((b']' as u16, true)),
            '{' if u < 128 => Some((b'}' as u16, true)),
            ')' if u < 128 => Some((b'(' as u16, false)),
            ']' if u < 128 => Some((b'[' as u16, false)),
            '}' if u < 128 => Some((b'{' as u16, false)),
            _ => None,
        }
    };
    let (origin, (target, forward)) = if let Some(&u) = units.get(caret) {
        if let Some(info) = classify(u) {
            (caret, info)
        } else if caret > 0 {
            let prev = caret - 1;
            (prev, classify(*units.get(prev)?)?)
        } else {
            return None;
        }
    } else if caret > 0 {
        let prev = caret - 1;
        (prev, classify(*units.get(prev)?)?)
    } else {
        return None;
    };

    let open = units[origin];
    let mut depth = 1usize;
    if forward {
        let limit = (origin + 1 + MAX_BRACKET_SCAN).min(units.len());
        for (i, &u) in units.iter().enumerate().take(limit).skip(origin + 1) {
            if u == open {
                depth += 1;
            } else if u == target {
                depth -= 1;
                if depth == 0 {
                    return Some((origin, i));
                }
            }
        }
    } else {
        let floor = origin.saturating_sub(MAX_BRACKET_SCAN);
        for i in (floor..origin).rev() {
            let u = units[i];
            if u == open {
                depth += 1;
            } else if u == target {
                depth -= 1;
                if depth == 0 {
                    return Some((i, origin));
                }
            }
        }
    }
    None
}

/// Finds up to `max_hits` other exact occurrences of `units[sel_start..sel_end]` (excluding
/// `sel_start..sel_end` itself) within a bounded scan window, without touching Find state.
pub fn find_selection_occurrences(
    units: &[u16],
    sel_start: usize,
    sel_end: usize,
    max_hits: usize,
) -> Vec<(usize, usize)> {
    if sel_start >= sel_end || sel_end > units.len() || max_hits == 0 {
        return Vec::new();
    }
    let needle = &units[sel_start..sel_end];
    if needle.len() > 256
        || needle.iter().any(|&u| u == CR || u == b'\n' as u16)
        || needle
            .iter()
            .all(|&u| u == b' ' as u16 || u == b'\t' as u16)
    {
        return Vec::new();
    }
    let scan_end = units.len().min(MAX_OCCURRENCE_SCAN);
    if needle.len() > scan_end {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut i = 0usize;
    let last = scan_end - needle.len();
    while i <= last {
        if &units[i..i + needle.len()] == needle {
            let end = i + needle.len();
            if !(i == sel_start && end == sel_end) {
                hits.push((i, end));
                if hits.len() >= max_hits {
                    break;
                }
            }
            i = end;
        } else {
            i += 1;
        }
    }
    hits
}

/// Syntax colours of a document. RichEdit slows down with the number of coloured spans it holds,
/// so only the text on screen and some around it has them; painting asks for more.
struct Ink {
    spans: Vec<HighlightSpan>,
    default_color: u32,
    coloured: Vec<(i32, i32)>,
    /// The text changed in an unknown way, so `spans` must be replaced before they are used.
    stale: bool,
    queued: bool,
}

impl Ink {
    fn follow(&mut self, change: Change) {
        let from = self
            .spans
            .partition_point(|span| span.end_u16 <= change.start);
        for span in &mut self.spans[from..] {
            span.start_u16 = change.map(span.start_u16);
            span.end_u16 = change.map(span.end_u16);
        }
        for (start, end) in &mut self.coloured {
            *start = change.map(*start);
            // Text typed at the end takes the colour before it.
            *end = if *end == change.start {
                change.new_end
            } else {
                change.map(*end)
            };
        }
    }
}

/// Text typed in a mirror and repeated in the control that keeps the history.
struct TypedRun {
    start: i32,
    units: Vec<u16>,
    undo_caret: i32,
}

/// The longest text that typing in a mirror adds to one undo step.
const MAX_RUN: usize = 64;

thread_local! {
    /// RichEdit is handling the mouse in one of the editors. Dragging text out of it happens
    /// within that.
    static IN_MOUSE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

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
    line_index: Option<LineIndex>,
    line_index_dirty: bool,
    line_index_builds: u64,
    /// Selection and length before the typing message being handled, until its edit is noted.
    typing: Option<(Selection, i32, bool)>,
    /// The edit made by the typing message being handled, for `mirror`.
    typed: Option<Change>,
    /// Where the caret was before `replace_text` changed a mirror, for `mirror`.
    replaced_at: Option<i32>,
    /// The typing in a mirror that this control repeated last, as one undo step.
    run: Option<TypedRun>,
    /// The colour of the whole text, and whether undo could bring back any other.
    base_ink: Option<u32>,
    mixed_ink: bool,
    /// First half of a character being typed into a mirror, held until the second half arrives.
    high_surrogate: Option<WPARAM>,
    is_mirror: bool,
    /// Never read, but the control uses it until it is gone.
    _drops: Box<crate::ole_drop::Callback>,
    /// Whether the control may have held characters that join, which changes it for good.
    joined: bool,
    /// Whether RichEdit has changed for good, so that it no longer forgets its undo steps (see
    /// `changes_rich_edit`).
    settled: bool,
    /// Stands in for RichEdit's history where that is not exact, which is off meanwhile.
    history: Option<Box<History>>,
    /// How many `Recording`s there are; only the outermost one records.
    recording: u32,
    /// Where the caret was before text was dropped that `history` does not have yet.
    dropped: Option<i32>,
    /// Dropped text that is inserted once the drop is over.
    to_insert: Option<Vec<u16>>,
    /// An edit made by this module that `text_edited` is about to hear of.
    noted: Option<Change>,
    ink: Option<Ink>,
    box_anchor: Option<(usize, usize)>,
    box_active: Option<(usize, usize)>,
    box_dragging: bool,
    visual_aids: VisualAids,
    bracket_pair: Option<(usize, usize)>,
    occurrence_hits: Vec<(usize, usize)>,
    /// Lines that differ from the other pane while comparing.
    diff_bands: Vec<DiffBand>,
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
        let result = unsafe { paint_with_cursors(hwnd, orig_proc, w, l) };
        queue_colours(hwnd);
        return result;
    }
    if msg == WM_TIMER && w == COLOUR_TIMER {
        unsafe { KillTimer(hwnd, COLOUR_TIMER) };
        colour_visible(hwnd);
        return 0;
    }
    if msg == INSERT_DROPPED {
        insert_dropped(hwnd, w as i32);
        return 0;
    }
    if let Some(result) = handle_multi_cursor(hwnd, msg, w) {
        return result;
    }
    if let Some(result) = handle_history(hwnd, msg, w) {
        return result;
    }
    let recording = record_message(hwnd, msg, w, l);
    if delete_quickly(hwnd, msg, w) {
        drop(recording);
        report_deletion(hwnd);
        return 0;
    }
    let typing = is_typing_message(msg, w);
    let mutates_text = !typing && is_mutating_message(msg, w);
    if typing || mutates_text {
        unsafe { (*raw_ptr).run = None };
    }
    if mutates_text {
        invalidate_line_index(hwnd);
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
            let alt = key_down(VK_MENU);
            let ctrl = key_down(VK_CONTROL);
            let shift = key_down(VK_SHIFT);
            if alt && !ctrl && !shift {
                unsafe {
                    SetFocus(hwnd);
                    SetCapture(hwnd);
                }
                let char_u16 =
                    message(hwnd, EM_CHARFROMPOS, 0, &pt as *const POINT as isize).max(0) as usize;
                let units = raw_utf16(hwnd);
                let anchor = crate::multi_cursor::line_and_visual_col(&units, char_u16, 4);
                unsafe {
                    let state = &mut *raw_ptr;
                    state.box_anchor = Some(anchor);
                    state.box_active = Some(anchor);
                    state.box_dragging = true;
                    state.has_dblclk = false;
                }
                let pos = char_u16.min(units.len()) as i32;
                select(hwnd, pos, pos, false);
                return 0;
            }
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
            prepare_drag(hwnd, &pt);
        }
        WM_MOUSEMOVE if unsafe { (*raw_ptr).box_dragging } => {
            let pt = POINT {
                x: (l as i16) as i32,
                y: ((l >> 16) as i16) as i32,
            };
            let char_u16 =
                message(hwnd, EM_CHARFROMPOS, 0, &pt as *const POINT as isize).max(0) as usize;
            let units = raw_utf16(hwnd);
            let active = crate::multi_cursor::line_and_visual_col(&units, char_u16, 4);
            let anchor = unsafe {
                let state = &mut *raw_ptr;
                state.box_active = Some(active);
                state.box_anchor.unwrap_or(active)
            };
            let cursors =
                crate::multi_cursor::box_select(&units, anchor.0, anchor.1, active.0, active.1, 4);
            show_primary(hwnd, &cursors, false);
            store_cursors(hwnd, cursors);
            unsafe {
                InvalidateRect(hwnd, null(), 0);
                let parent = GetParent(hwnd);
                if !parent.is_null() {
                    InvalidateRect(parent, null(), 0);
                }
            }
            return 0;
        }
        WM_MOUSEMOVE if unsafe { (*raw_ptr).swallow_lbutton_up } => {
            return 0;
        }
        WM_LBUTTONUP => {
            let was_box = unsafe {
                let state = &mut *raw_ptr;
                let was = state.box_dragging;
                state.box_dragging = false;
                was
            };
            if was_box {
                unsafe { ReleaseCapture() };
                return 0;
            }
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
        WM_KEYDOWN
            if w as u16 == VK_RETURN
                && !is_read_only(hwnd)
                && !key_down(VK_CONTROL)
                && !key_down(VK_MENU) =>
        {
            // RichEdit's own Shift+Enter inserts a 0x0B "soft" break, so it is handled here too.
            let shift = key_down(VK_SHIFT);
            let sel = selection(hwnd);
            let blank = |&unit: &u16| unit == b' ' as u16 || unit == b'\t' as u16;
            let indent: Vec<u16> = (logical_line_start(hwnd, sel.start)..sel.start)
                .map_while(|at| unit_at(hwnd, at).filter(blank))
                .collect();
            if shift || !indent.is_empty() {
                let mut payload = Vec::with_capacity(indent.len() + 2);
                payload.push(CR);
                payload.extend_from_slice(&indent);
                payload.push(0);
                message(hwnd, STOP_GROUP_TYPING, 0, 0);
                begin_typing(hwnd);
                unsafe {
                    CallWindowProcW(orig_proc, hwnd, EM_REPLACESEL, 1, payload.as_ptr() as isize)
                };
                end_typing(hwnd);
                message(hwnd, STOP_GROUP_TYPING, 0, 0);
                unsafe {
                    (*raw_ptr).swallow_char = true;
                }
                return 0;
            }
        }
        WM_PASTE => {
            paste_plain_text(hwnd);
            return 0;
        }
        WM_KEYDOWN => {
            let key = w as u16;
            let down = key_down;
            let (ctrl, shift, alt) = (down(VK_CONTROL), down(VK_SHIFT), down(VK_MENU));
            let paste = is_rich_paste(key, ctrl, shift, alt);
            if paste {
                paste_plain_text(hwnd);
            }
            if paste || is_format_shortcut(key, ctrl, shift, alt) {
                if let Some(state) = subclass_state(hwnd) {
                    state.swallow_char = (b'A' as u16..=b'Z' as u16).contains(&key);
                }
                return 0;
            }
        }
        WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_KILLFOCUS => unsafe {
            let state = &mut *raw_ptr;
            state.has_dblclk = false;
            state.swallow_lbutton_up = false;
            if state.box_dragging {
                state.box_dragging = false;
                ReleaseCapture();
            }
        },
        WM_CONTEXTMENU => {
            let parent = unsafe { GetParent(hwnd) };
            if !parent.is_null() {
                unsafe { SendMessageW(parent, WM_CONTEXTMENU, hwnd as WPARAM, l) };
                return 0;
            }
        }
        _ => {}
    }

    if msg == WM_CHAR && is_mirror(hwnd) {
        if (0xD800..0xDC00).contains(&w) {
            unsafe { (*raw_ptr).high_surrogate = Some(w) };
            return 0;
        }
        let high = unsafe { (*raw_ptr).high_surrogate.take() };
        if let Some(high) = high.filter(|_| (0xDC00..0xE000).contains(&w)) {
            // Only the second half reports a change, so the document gets the whole character.
            let mask = message(hwnd, GET_EVENT_MASK, 0, 0);
            message(hwnd, SET_EVENT_MASK, 0, 0);
            unsafe { CallWindowProcW(orig_proc, hwnd, msg, high, l) };
            message(hwnd, SET_EVENT_MASK, 0, mask);
        }
    }

    // Handling a key sends other messages through here, which must leave `typing` alone.
    if typing {
        begin_typing(hwnd);
    }
    let mouse = matches!(msg, WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_LBUTTONUP | WM_TIMER);
    let was_in_mouse = IN_MOUSE.get();
    IN_MOUSE.set(was_in_mouse || mouse);
    let result = unsafe { CallWindowProcW(orig_proc, hwnd, msg, w, l) };
    IN_MOUSE.set(was_in_mouse);
    if mouse {
        record_unannounced(hwnd);
    }
    if typing {
        end_typing(hwnd);
    }
    if mutates_text {
        invalidate_line_index(hwnd);
    }
    result
}

/// Keys that would make RichEdit paste the richest clipboard format.
fn is_rich_paste(key: u16, ctrl: bool, shift: bool, alt: bool) -> bool {
    !alt && ((key == VK_INSERT && shift && !ctrl) || (key == b'V' as u16 && ctrl))
}

/// RichEdit's built-in alignment, spacing and character-style keys. They leave no trace in the
/// saved text, so every Ctrl+letter it would not use for editing is ignored.
fn is_format_shortcut(key: u16, ctrl: bool, shift: bool, alt: bool) -> bool {
    if !ctrl || alt {
        return false;
    }
    match u8::try_from(key).unwrap_or(0) {
        b'A' => shift,
        b'C' | b'V' | b'X' | b'Y' | b'Z' => false,
        b'B'..=b'Z' => true,
        b'1' | b'2' | b'5' => !shift,
        _ => key == VK_OEM_PLUS,
    }
}

/// Whether a key is held down. Tests only see the keys that they hold themselves.
pub fn key_down(key: u16) -> bool {
    #[cfg(test)]
    return HELD_KEYS.with_borrow(|held| held.contains(&key));
    #[cfg(not(test))]
    return unsafe { GetKeyState(key as i32) } < 0;
}

/// Holds these keys and no others, for Lightpad and for Rich Edit itself. Real input can take them
/// from Rich Edit at any time.
#[cfg(test)]
pub fn hold_keys(keys: &[u16]) {
    let mut state = [0u8; 256];
    for &key in keys {
        state[key as usize] = 0x80;
    }
    HELD_KEYS.set(keys.to_vec());
    unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::SetKeyboardState(state.as_ptr()) };
}

#[cfg(test)]
thread_local! {
    static HELD_KEYS: std::cell::RefCell<Vec<u16>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Stands in for a keyboard layout where Ctrl+Alt with this one key types a character.
    pub static TEST_ALTGR_KEY: std::cell::Cell<Option<u16>> = const { std::cell::Cell::new(None) };
}

/// Whether Ctrl+Alt+`key`, which is what AltGr+`key` reports, types a character on the
/// current keyboard layout.
pub fn ctrl_alt_types_text(key: u16) -> bool {
    #[cfg(test)]
    if let Some(typed) = TEST_ALTGR_KEY.get() {
        return key == typed;
    }
    let mut state = [0u8; 256];
    state[VK_CONTROL as usize] = 0x80;
    state[VK_MENU as usize] = 0x80;
    if key_down(VK_SHIFT) {
        state[VK_SHIFT as usize] = 0x80;
    }
    let mut out = [0u16; 8];
    let count = unsafe {
        let layout = GetKeyboardLayout(0);
        let scan = MapVirtualKeyExW(key as u32, MAPVK_VK_TO_VSC, layout);
        // Flag 4 leaves a pending dead key alone.
        ToUnicodeEx(
            key as u32,
            scan,
            state.as_ptr(),
            out.as_mut_ptr(),
            out.len() as i32,
            4,
            layout,
        )
    };
    is_typed_text(count, out[0])
}

/// Interprets a `ToUnicodeEx` result: negative is a dead key, control codes are not text.
fn is_typed_text(count: i32, first: u16) -> bool {
    count < 0 || (count > 0 && first >= 0x20 && first != 0x7F)
}

/// AltGr arrives as Ctrl plus the right Alt key. The left Alt key, and right Alt with a key that
/// types nothing, stay available for Ctrl+Alt shortcuts.
pub fn is_altgr_text(ctrl: bool, alt: bool, right_alt: bool, types_text: bool) -> bool {
    ctrl && alt && right_alt && types_text
}

const TM_RICHTEXT: usize = 2;
const SCF_SELECTION: usize = 0x0001;
const SCF_ALL: usize = 0x0004;
const CFM_COLOR: u32 = 0x4000_0000;
const CF_TEXT_CLIP: u32 = 1;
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

    /// Colours through one `ITextRange`, which leaves the selection alone and is much faster than
    /// selecting each span.
    fn colour(&self, spans: &[HighlightSpan]) {
        type Range =
            unsafe extern "system" fn(*mut *const usize, i32, i32, *mut *mut *const usize) -> i32;
        type GetFont = unsafe extern "system" fn(*mut *const usize, *mut *mut *const usize) -> i32;
        type SetRange = unsafe extern "system" fn(*mut *const usize, i32, i32) -> i32;
        type SetForeColor = unsafe extern "system" fn(*mut *const usize, i32) -> i32;
        type Release = unsafe extern "system" fn(*mut *const usize) -> u32;
        unsafe {
            let new_range: Range = std::mem::transmute(*(*self.doc).add(24));
            let mut range: *mut *const usize = null_mut();
            if new_range(self.doc, 0, 0, &mut range) < 0 || range.is_null() {
                return;
            }
            let get_font: GetFont = std::mem::transmute(*(*range).add(18));
            let mut font: *mut *const usize = null_mut();
            // The font follows the range when that moves.
            if get_font(range, &mut font) >= 0 && !font.is_null() {
                let set_range: SetRange = std::mem::transmute(*(*range).add(28));
                let set_color: SetForeColor = std::mem::transmute(*(*font).add(25));
                for span in spans {
                    // A failed move would colour the previous span; an empty range, the caret.
                    if span.end_u16 > span.start_u16
                        && set_range(range, span.start_u16, span.end_u16) >= 0
                    {
                        set_color(font, span.color as i32);
                    }
                }
                let release: Release = std::mem::transmute(*(*font).add(2));
                release(font);
            }
            let release: Release = std::mem::transmute(*(*range).add(2));
            release(range);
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
        // The dark control theme has fixed colours; the normal one follows high contrast.
        if dark && crate::chrome::contrast().is_none() {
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

/// RichEdit's process-wide font cache is not safe to fill from several threads (it crashes in
/// `GetCharWidth32W`). The app has one UI thread; tests each have their own, so the first control
/// a test thread creates makes the others wait until that thread ends. A test that makes other
/// windows first calls this before: a window whose thread waits would block whoever activates
/// another one.
#[cfg(test)]
pub fn serialize_richedit_tests() {
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, EnumThreadWindows, GetClassNameW,
    };
    static LOCK: Mutex<()> = Mutex::new(());
    #[allow(dead_code)]
    struct Held(crate::test_turn::Turn, MutexGuard<'static, ()>);
    impl Drop for Held {
        /// Removes the windows that a failed test left, before another test creates some.
        fn drop(&mut self) {
            unsafe extern "system" fn destroy(window: HWND, _: LPARAM) -> i32 {
                // Input methods and OLE have windows here too, and take care of them.
                let mut class = [0u16; 32];
                let len = unsafe { GetClassNameW(window, class.as_mut_ptr(), 32) };
                let class = String::from_utf16_lossy(&class[..len.max(0) as usize]);
                if class.starts_with("Lightpad") || class == "Static" {
                    unsafe { DestroyWindow(window) };
                }
                1
            }
            unsafe { EnumThreadWindows(GetCurrentThreadId(), Some(destroy), 0) };
        }
    }
    thread_local! {
        static HELD: std::cell::RefCell<Option<Held>> = const { std::cell::RefCell::new(None) };
    }
    HELD.with_borrow_mut(|held| {
        held.get_or_insert_with(|| {
            let lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
            Held(crate::test_turn::Turn::take(), lock)
        });
    });
}

pub fn create(parent: HWND, instance: HINSTANCE, font: HFONT) -> HWND {
    #[cfg(test)]
    serialize_richedit_tests();
    let control = unsafe {
        CreateWindowExW(
            0,
            windows_sys::w!("RICHEDIT50W"),
            windows_sys::w!(""),
            WS_CHILD
                | WS_CLIPSIBLINGS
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
        message(control, SET_UNDO_LIMIT, UNDO_LIMIT, 0);
        message(control, SET_BACKGROUND, 0, crate::chrome::PAPER as isize);
        message(control, SET_EVENT_MASK, 0, BASE_EVENT_MASK);
        set_font(control, font);
        // The control only gets this before `edit_subclass_proc`, which needs its state, is in place.
        let drops = crate::ole_drop::attach(control);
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
            line_index: None,
            line_index_dirty: true,
            line_index_builds: 0,
            typing: None,
            typed: None,
            replaced_at: None,
            run: None,
            base_ink: None,
            mixed_ink: false,
            high_surrogate: None,
            is_mirror: false,
            _drops: drops,
            joined: false,
            settled: false,
            history: None,
            recording: 0,
            dropped: None,
            to_insert: None,
            noted: None,
            ink: None,
            box_anchor: None,
            box_active: None,
            box_dragging: false,
            visual_aids: VisualAids::default(),
            bracket_pair: None,
            occurrence_hits: Vec::new(),
            diff_bands: Vec::new(),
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

/// Colours `spans`, which are in order, and gives everything else the default colour.
pub fn apply_highlights(control: HWND, spans: &[HighlightSpan], default_color: u32) {
    // Syntax colours are not chosen to be readable on a contrast theme's background.
    let spans = if crate::chrome::contrast().is_some() {
        &[]
    } else {
        spans
    };
    let ink = (!spans.is_empty()).then(|| Ink {
        spans: spans.to_vec(),
        default_color,
        coloured: Vec::new(),
        stale: false,
        queued: false,
    });
    let plain = ink.is_none();
    if let Some(state) = subclass_state(control) {
        state.ink = ink;
    }
    if plain {
        set_colours(control, default_color, &[]);
    } else {
        colour_visible(control);
    }
}

const COLOUR_TIMER: usize = 0x4C50;
/// Rows with more text than this are only coloured where they are on screen.
const LONG_ROW: i32 = 256;
/// RichEdit takes tens of milliseconds to colour more than this.
const MAX_COLOURED: usize = 4_000;

/// The text on screen, with up to a screen around it if `wide` and a few rows if not.
fn text_in_view(control: HWND, wide: bool) -> Vec<(i32, i32)> {
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    let char_at = |x: i32, y: i32| {
        let point = POINT { x, y };
        message(control, EM_CHARFROMPOS, 0, &point as *const POINT as isize) as i32
    };
    let len = length(control);
    let row_start = |row: i32| {
        let start = message(control, EM_LINEINDEX, row as usize, 0) as i32;
        if start < 0 { len } else { start }
    };
    let first = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
    let bottom = char_at(0, client.bottom).max(0);
    let last = message(control, EX_LINE_FROM_CHAR, 0, bottom as isize) as i32;
    let last = last.max(first);
    let rows = if wide {
        (last - first).clamp(16, 64)
    } else {
        4
    };
    let (top, end) = ((first - rows).max(0), last + rows + 1);
    let all = (row_start(top), row_start(end));
    if all.1 - all.0 <= (end - top) * LONG_ROW {
        return vec![all];
    }

    let columns = if wide { 128 } else { 64 };
    let mut scroll = POINT { x: 0, y: 0 };
    message(
        control,
        GET_SCROLL_POS,
        0,
        &mut scroll as *mut POINT as isize,
    );
    let mut ranges: Vec<(i32, i32)> = Vec::new();
    let mut start = all.0;
    for row in top..end {
        let next = row_start(row + 1);
        let (mut from, mut to) = (start, next);
        if next - start > LONG_ROW {
            if !(first..=last).contains(&row) {
                to = from;
            } else if scroll.x == 0 {
                // No character is narrower than this at the smallest zoom.
                to = (start + client.right / 4 + columns).min(next);
            } else {
                let y = char_pos(control, start as usize).y + 1;
                from = (char_at(0, y) - columns).clamp(start, next);
                to = (char_at(client.right, y) + 1 + columns).clamp(from, next);
            }
        }
        match ranges.last_mut() {
            Some(range) if range.1 == from => range.1 = to,
            _ if to > from => ranges.push((from, to)),
            _ => {}
        }
        start = next;
    }
    ranges
}

fn covers(outer: &[(i32, i32)], inner: &[(i32, i32)]) -> bool {
    inner
        .iter()
        .all(|&(from, to)| outer.iter().any(|&(a, b)| a <= from && to <= b))
}

/// Asks for colours if some text on screen, or almost on screen, has none yet. They are not set
/// right away because RichEdit can paint in the middle of its own work.
fn queue_colours(control: HWND) {
    let waiting = |ink: &Ink| !ink.stale && !ink.queued;
    if !subclass_state(control).is_some_and(|state| state.ink.as_ref().is_some_and(waiting)) {
        return;
    }
    let view = text_in_view(control, false);
    let Some(ink) = subclass_state(control).and_then(|state| state.ink.as_mut()) else {
        return;
    };
    if !covers(&ink.coloured, &view) {
        ink.queued = true;
        unsafe { SetTimer(control, COLOUR_TIMER, USER_TIMER_MINIMUM, None) };
    }
}

/// The parts of `spans` that lie in `ranges`.
fn spans_in(spans: &[HighlightSpan], ranges: &[(i32, i32)]) -> Vec<HighlightSpan> {
    let mut parts = Vec::new();
    for &(from, to) in ranges {
        let first = spans.partition_point(|span| span.end_u16 <= from);
        let shown = spans[first..].iter().take_while(|span| span.start_u16 < to);
        parts.extend(shown.map(|span| HighlightSpan {
            start_u16: span.start_u16.max(from),
            end_u16: span.end_u16.min(to),
            color: span.color,
        }));
    }
    parts
}

/// Moves the syntax colours to the text on screen.
fn colour_visible(control: HWND) {
    let view = text_in_view(control, false);
    let mut ranges = text_in_view(control, true);
    let Some(ink) = subclass_state(control).and_then(|state| state.ink.as_mut()) else {
        return;
    };
    ink.queued = false;
    if ink.stale {
        return;
    }
    let mut parts = spans_in(&ink.spans, &ranges);
    if parts.len() > MAX_COLOURED || !covers(&ranges, &view) {
        parts = spans_in(&ink.spans, &view);
        ranges = view;
    }
    let default_color = ink.default_color;
    ink.coloured = ranges;
    set_colours(control, default_color, &parts);
}

/// Stops painting until `resume_redraw`. Does nothing to a hidden control: turning its painting
/// back on would show it, on top of the tab that is active.
fn pause_redraw(control: HWND) -> bool {
    let shown = unsafe { GetWindowLongW(control, GWL_STYLE) } as u32 & WS_VISIBLE != 0;
    if shown {
        message(control, WM_SETREDRAW, 0, 0);
    }
    shown
}

fn resume_redraw(control: HWND, shown: bool) {
    if shown {
        message(control, WM_SETREDRAW, 1, 0);
    }
}

/// Gives the whole text `default_color` and then `spans` their own. This is no edit: selection,
/// scroll position, undo history and the modified flag stay as they are.
fn set_colours(control: HWND, default_color: u32, spans: &[HighlightSpan]) {
    if let Some(state) = subclass_state(control) {
        let other = state.base_ink.is_some_and(|ink| ink != default_color);
        state.mixed_ink |= other || !spans.is_empty();
        state.base_ink = Some(default_color);
    }
    let was_dirty = dirty(control);
    let was_readonly = is_read_only(control);
    let mask = message(control, GET_EVENT_MASK, 0, 0);
    let mut scroll = POINT { x: 0, y: 0 };
    let at = &mut scroll as *mut POINT as isize;
    message(control, GET_SCROLL_POS, 0, at);
    let shown = pause_redraw(control);
    message(control, SET_EVENT_MASK, 0, 0);
    if was_readonly {
        message(control, EM_SETREADONLY, 0, 0);
    }
    let tom = TomGuard::acquire(control);
    let base_cf = CharFormatW::color(default_color);
    message(
        control,
        SET_CHAR_FORMAT,
        SCF_ALL,
        &base_cf as *const CharFormatW as isize,
    );
    if let Some(tom) = &tom {
        tom.colour(spans);
    }
    drop(tom);
    // Ending the freeze scrolled to the caret.
    message(control, SET_SCROLL_POS, 0, at);
    if was_readonly {
        message(control, EM_SETREADONLY, 1, 0);
    }
    message(control, EM_SETMODIFY, usize::from(was_dirty), 0);
    message(control, SET_EVENT_MASK, 0, mask);
    resume_redraw(control, shown);
    unsafe { InvalidateRect(control, null(), 0) };
}

pub fn load(control: HWND, text: &str, read_only: bool) {
    clear_cursors(control);
    if let Some(state) = subclass_state(control) {
        state.ink = None;
    }
    message(control, EM_SETREADONLY, 0, 0);
    let units: Vec<u16> = text.encode_utf16().collect();
    let _quiet = Recording::quiet(control);
    stream_plain(control, &units, 0);
    if let Some(state) = subclass_state(control) {
        state.settled |= units.iter().copied().any(changes_rich_edit);
    }
    invalidate_line_index(control);
    let dark = subclass_state(control).is_some_and(|state| state.dark);
    let base_cf = CharFormatW::color(crate::highlight::default_color(dark));
    message(
        control,
        SET_CHAR_FORMAT,
        SCF_ALL,
        &base_cf as *const CharFormatW as isize,
    );
    message(control, EM_EMPTYUNDOBUFFER, 0, 0);
    message(control, EM_SETMODIFY, 0, 0);
    message(control, EM_SETREADONLY, usize::from(read_only), 0);
    if let Some(state) = subclass_state(control) {
        state.base_ink = Some(crate::highlight::default_color(dark));
        state.mixed_ink = false;
    }
}

/// Gives text that undo or redo brought back the default colour. Does nothing if the text never
/// had another one, as colouring a large document takes a while.
pub fn restore_default_ink(control: HWND, default_color: u32) {
    let plain =
        |state: &mut EditSubclassState| !state.mixed_ink && state.base_ink == Some(default_color);
    if !subclass_state(control).is_some_and(plain) {
        apply_highlights(control, &[], default_color);
    }
}

/// Adds `text` to the end of a read-only control. The view stays where it is, and so does the
/// selection, except that a caret at the end stays at the end.
pub fn append(control: HWND, text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = length(control);
    let _quiet = Recording::quiet(control);
    let mut view = view_state(control);
    let mask = message(control, GET_EVENT_MASK, 0, 0);
    let shown = pause_redraw(control);
    message(control, SET_EVENT_MASK, 0, 0);
    message(control, EM_SETREADONLY, 0, 0);
    select(control, end, end, false);
    stream_plain(control, &units, SFF_SELECTION);
    invalidate_line_index(control);
    if view.selection.start == end {
        let end = length(control);
        view.selection = Selection { start: end, end };
    }
    restore_view(control, &view, None);
    message(control, EM_EMPTYUNDOBUFFER, 0, 0);
    message(control, EM_SETMODIFY, 0, 0);
    message(control, EM_SETREADONLY, 1, 0);
    message(control, SET_EVENT_MASK, 0, mask);
    resume_redraw(control, shown);
    unsafe { InvalidateRect(control, null(), 0) };
}

/// The width and height of a control and the first character in view.
pub type ViewPlace = (i32, i32, i32);

pub fn view_place(control: HWND) -> ViewPlace {
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    (client.right, client.bottom, view_state(control).top)
}

/// Whether the end of the text is in view and nothing is selected.
pub fn rests_at_end(control: HWND) -> bool {
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    let end = length(control).max(0) as usize;
    let middle = char_pos(control, end).y + overlay_line_height(control) / 2;
    middle <= client.bottom && !has_selection(control)
}

/// Moves the caret and the view to the end of the text.
pub fn collapse_to_end(control: HWND) {
    let end = length(control);
    select(control, end, end, false);
    scroll_to_end(control);
}

pub fn scroll_to_end(control: HWND) {
    // RichEdit scrolls only as far as it has laid out, and asking for a position lays out the text.
    char_pos(control, length(control).max(0) as usize);
    message(control, WM_VSCROLL, SB_BOTTOM as usize, 0);
}

pub fn length(control: HWND) -> i32 {
    let options = TextOptions {
        flags: GTL_PRECISE | GTL_NUMCHARS,
        codepage: UTF16_CODEPAGE,
    };
    message(control, GET_TEXT_LENGTH, &options as *const _ as usize, 0).max(0) as i32
}

#[cfg(test)]
thread_local! {
    /// Counts reads of a whole document.
    pub static FULL_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Decides in place of `slow_stretch`.
    pub static DELETE_QUICKLY: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// Counts deletions that did not go through RichEdit's own.
    pub static QUICK_DELETIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub fn raw_utf16(control: HWND) -> Vec<u16> {
    #[cfg(test)]
    FULL_READS.set(FULL_READS.get() + 1);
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

pub fn can_undo(control: HWND) -> bool {
    message(control, EM_CANUNDO, 0, 0) != 0
}

pub fn can_redo(control: HWND) -> bool {
    message(control, CAN_REDO, 0, 0) != 0
}

pub fn clipboard_has_text() -> bool {
    unsafe {
        IsClipboardFormatAvailable(CF_UNICODETEXT as u32) != 0
            || IsClipboardFormatAvailable(CF_TEXT_CLIP) != 0
    }
}

pub fn has_selection(control: HWND) -> bool {
    if let Some((cursors, _)) = multi_cursor_snapshot(control) {
        return cursors.sorted().iter().any(|s| !s.is_empty());
    }
    let sel = selection(control);
    sel.end > sel.start
}

pub fn selection_copy_stats(control: HWND) -> (usize, usize) {
    if let Some((cursors, _)) = multi_cursor_snapshot(control) {
        let sorted = cursors.sorted();
        let total: usize = sorted
            .iter()
            .map(|s| s.end().saturating_sub(s.start()))
            .sum();
        return (total, sorted.len());
    }
    let sel = selection(control);
    (((sel.end - sel.start).max(0) as usize), 1)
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

/// Leaves only a caret at the start of the selection and scrolls to it.
pub fn collapse_selection(control: HWND) {
    let caret = selection(control).start;
    select(control, caret, caret, true);
}

/// Feeds `units` to RichEdit as text only; `EM_SETTEXTEX` and `EM_REPLACESEL` would render a
/// string that starts with `{\rtf1` instead of keeping its source.
fn stream_plain(control: HWND, units: &[u16], flags: usize) {
    let mut cursor = StreamCursor {
        bytes: unsafe { std::slice::from_raw_parts(units.as_ptr().cast(), size_of_val(units)) },
        pos: 0,
    };
    let mut stream = EditStream {
        cookie: &mut cursor as *mut StreamCursor<'_> as usize,
        error: 0,
        callback: stream_in_callback,
    };
    message(
        control,
        STREAM_IN,
        SF_TEXT | SF_UNICODE | flags,
        &mut stream as *mut EditStream as isize,
    );
}

/// Replaces the selection as one undoable edit.
fn replace_selection(control: HWND, mut units: Vec<u16>) {
    const RTF: [u16; 5] = [
        b'{' as u16,
        b'\\' as u16,
        b'r' as u16,
        b't' as u16,
        b'f' as u16,
    ];
    if units.starts_with(&RTF) {
        stream_plain(control, &units, SFF_SELECTION);
    } else {
        units.push(0);
        message(control, EM_REPLACESEL, 1, units.as_ptr() as isize);
    }
}

pub fn replace(control: HWND, text: &str) {
    replace_with_units(control, text.encode_utf16().collect());
}

fn replace_with_units(control: HWND, units: Vec<u16>) {
    clear_cursors(control);
    let sel = selection(control);
    let _recording = Recording::begin(control, Kind::Command, sel.start, Edit::Span(sel, &units));
    invalidate_line_index(control);
    message(control, STOP_GROUP_TYPING, 0, 0);
    replace_selection(control, units);
    message(control, STOP_GROUP_TYPING, 0, 0);
    invalidate_line_index(control);
}

/// One replaced span in UTF-16 units: `start..old_end` became `start..new_end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub start: i32,
    pub old_end: i32,
    pub new_end: i32,
}

impl Change {
    /// Where a position in the old text is in the new one.
    pub fn map(self, pos: i32) -> i32 {
        if pos <= self.start {
            pos
        } else if pos >= self.old_end {
            pos + self.new_end - self.old_end
        } else {
            pos.min(self.new_end)
        }
    }
}

/// The smallest span that turns `old` into `new` without cutting a surrogate pair.
pub fn changed_span(old: &[u16], new: &[u16]) -> Option<Change> {
    if old == new {
        return None;
    }
    let inside_pair = |units: &[u16], at: usize| {
        at > 0
            && units
                .get(at)
                .is_some_and(|unit| (0xDC00..0xE000).contains(unit))
            && (0xD800..0xDC00).contains(&units[at - 1])
    };
    let mut start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if inside_pair(old, start) || inside_pair(new, start) {
        start -= 1;
    }
    let mut tail = old[start..]
        .iter()
        .rev()
        .zip(new[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if inside_pair(old, old.len() - tail) || inside_pair(new, new.len() - tail) {
        tail -= 1;
    }
    Some(Change {
        start: start as i32,
        old_end: (old.len() - tail) as i32,
        new_end: (new.len() - tail) as i32,
    })
}

/// Whether RichEdit never joins `unit` with what is next to it. It moves the ends of a range out
/// of emoji sequences, combining marks and the like, so only common units are listed.
fn stands_alone(unit: u16) -> bool {
    matches!(unit,
        0..=0x2FF
        | 0x370..=0x482
        | 0x48A..=0x58F
        | 0x5D0..=0x5EA
        | 0x621..=0x64A
        | 0x1E00..=0x1FFF
        | 0x2010..=0x2027
        | 0x2500..=0x257F
        | 0x3000..=0x3029
        | 0x3041..=0x3096
        | 0x30A1..=0x30FA
        | 0x4E00..=0x9FFF
        | 0xAC00..=0xD7A3
        | 0xFF01..=0xFF5E)
}

/// Whether `unit` is one of those that change a RichEdit control for good when the first of them
/// arrives, at which point it forgets its undo steps and gets the current one wrong: combining
/// marks, U+FE0F, and scripts that are written from right to left or need shaping. These are the
/// ones for which that was measured, with the gaps between them filled. Emoji alone do not do it.
/// Outside the first 64K units, the first half of a pair decides, as they are typed in halves.
fn changes_rich_edit(unit: u16) -> bool {
    matches!(unit,
        0x300..=0x36F
        | 0x590..=0x109F
        | 0x1100..=0x139F
        | 0x1780..=0x18AF
        | 0x1900..=0x1A1F
        | 0x200F
        | 0x202A..=0x202E
        | 0x20AA
        | 0x20D0..=0x20FF
        | 0x2D30..=0x2DDF
        | 0x3099..=0x309A
        | 0xA800..=0xA82F
        | 0xA900..=0xA92F
        | 0xA960..=0xA97F
        | 0xA980..=0xA9DF
        | 0xAA00..=0xAA7F
        | 0xD7B0..=0xD7FF
        | 0xD800
        | 0xD802..=0xD804
        | 0xD80C..=0xD80D
        | 0xD83A
        | 0xFDF2
        | 0xFE0E..=0xFE0F)
}

/// Grows `change` until RichEdit can replace exactly that span.
fn widen(change: Change, old: &[u16], new: &[u16]) -> Change {
    let safe = |units: &[u16], at: usize| {
        at == 0 || at == units.len() || (stands_alone(units[at - 1]) && stands_alone(units[at]))
    };
    let mut start = change.start as usize;
    while !safe(old, start) || !safe(new, start) {
        start -= 1;
    }
    let mut tail = old.len() - change.old_end as usize;
    while !safe(old, old.len() - tail) || !safe(new, new.len() - tail) {
        tail -= 1;
    }
    Change {
        start: start as i32,
        old_end: (old.len() - tail) as i32,
        new_end: (new.len() - tail) as i32,
    }
}

/// One UTF-16 unit of the text. Asking for a range instead can return its neighbours, because
/// RichEdit moves the ends of ranges.
pub fn unit_at(control: HWND, at: i32) -> Option<u16> {
    let line = message(control, EX_LINE_FROM_CHAR, 0, at as isize).max(0) as usize;
    let offset = usize::try_from(at - message(control, EM_LINEINDEX, line, 0) as i32).ok()?;
    let mut buffer = vec![0u16; offset + 2];
    // The message takes the size of the buffer in its first unit.
    buffer[0] = u16::try_from(buffer.len()).ok()?;
    let copied = message(control, EM_GETLINE, line, buffer.as_mut_ptr() as isize);
    (copied as usize > offset).then(|| buffer[offset])
}

/// The longest edit read unit by unit. Enter copies the indentation, so a key can insert a lot.
const MAX_TYPED: i32 = 256;

/// Where the logical line that holds `at` starts.
fn logical_line_start(control: HWND, at: i32) -> i32 {
    let row = message(control, EX_LINE_FROM_CHAR, 0, at as isize).max(0) as usize;
    let start = message(control, EM_LINEINDEX, row, 0).max(0) as i32;
    if start == 0 || matches!(unit_at(control, start - 1), Some(CR | LF)) {
        return start;
    }
    // The line wraps, so it can have any number of rows above this one.
    let (_, column) = with_line_index(control, |index| index.logical_caret(at as usize));
    at - (column as i32 - 1)
}

/// The text of a short range, if all of it stands alone.
fn simple_units(control: HWND, start: i32, end: i32) -> Option<Vec<u16>> {
    if end - start > MAX_TYPED {
        return None;
    }
    (start..end)
        .map(|at| unit_at(control, at).filter(|&unit| stands_alone(unit)))
        .collect()
}

/// `widen`'s test for one place in a control, without reading the whole text.
fn safe_boundary(control: HWND, at: i32) -> bool {
    at == 0 || at == length(control) || simple_units(control, at - 1, at + 1).is_some()
}

/// The nearest place to `at` where text can be inserted without joining what follows it.
fn insertable(text: &[u16], at: usize) -> usize {
    let free = |&at: &usize| text.get(at).is_none_or(|&unit| stands_alone(unit));
    let at = at.min(text.len());
    (0..=at)
        .rev()
        .find(free)
        .or_else(|| (at..=text.len()).find(free))
        .unwrap_or(text.len())
}

fn begin_typing(control: HWND) {
    let (sel, len) = (selection(control), length(control));
    let simple = [sel.start, sel.end.min(len)]
        .iter()
        .all(|&at| simple_units(control, (at - 1).max(0), (at + 1).min(len)).is_some());
    let before = (sel, len, simple);
    if let Some(state) = subclass_state(control) {
        state.typing = Some(before);
    }
}

fn end_typing(control: HWND) {
    // Nobody may have been told about the change.
    if subclass_state(control).is_some_and(|state| state.typing.is_some()) {
        text_edited(control);
    }
    if let Some(state) = subclass_state(control) {
        state.typed = None;
    }
}

/// Brings what is kept about the text up to date after an edit that was not made by this module.
pub fn text_edited(control: HWND) {
    if let Some(state) = subclass_state(control) {
        if let Some(change) = state.noted.take() {
            state.typed = Some(change);
            return;
        }
    }
    let change = typed_change(control);
    match change {
        Some(change) => note_change(control, change, None),
        None => {
            invalidate_line_index(control);
            expire_colours(control);
        }
    }
    if let Some(state) = subclass_state(control) {
        // What was typed or pasted may be gone before the index is built again.
        state.joined |= change.is_none();
        state.typed = change;
    }
}

/// Carries what is kept about the text over an edit that is known exactly. `units` is what the
/// changed span holds now, which is read from the control if it is not given.
fn note_change(control: HWND, change: Change, units: Option<&[u16]>) {
    let len = length(control);
    let current = |state: &EditSubclassState| {
        !state.line_index_dirty
            && state
                .line_index
                .as_ref()
                .is_some_and(|index| index.len as i32 - change.old_end + change.new_end == len)
    };
    let Some(state) = subclass_state(control) else {
        return;
    };
    if let Some(ink) = &mut state.ink {
        ink.follow(change);
    }
    if !current(state) {
        state.line_index_dirty = true;
        return;
    }
    let read = || {
        (change.start..change.new_end)
            .map(|at| unit_at(control, at))
            .collect::<Option<Vec<u16>>>()
    };
    let units = match units {
        Some(units) => Some(units.to_vec()),
        None if change.new_end - change.start <= MAX_TYPED => read(),
        None => None,
    };
    let Some(state) = subclass_state(control) else {
        return;
    };
    match (units, &mut state.line_index) {
        (Some(units), Some(index)) => {
            state.joined |= !units.iter().copied().all(stands_alone);
            index.splice(change, &units);
        }
        _ => state.line_index_dirty = true,
    }
}

/// The edit made by the typing message being handled, known without reading the document.
fn typed_change(control: HWND) -> Option<Change> {
    let (before, old_len, simple) = subclass_state(control)?.typing.take()?;
    let after = selection(control);
    let new_len = length(control);
    let start = before.start.min(after.start);
    // A selection can include the final paragraph mark, which the length does not count.
    let tail = (old_len - before.end).min(new_len - after.end).max(0);
    let change = Change {
        start,
        old_end: old_len - tail,
        new_end: new_len - tail,
    };
    // Next to characters that join, RichEdit can also change text outside the selection.
    let around = (start - 1).max(0)..(change.new_end + 1).min(new_len);
    (simple
        && change.old_end >= start
        && change.new_end >= start
        && simple_units(control, around.start, around.end).is_some())
    .then_some(change)
}

/// Replaces a range as plain text (even if it starts with `{\rtf`) and moves the selection.
/// Returns false, without an edit, if RichEdit moved the ends of the range.
fn set_range(control: HWND, start: i32, end: i32, units: &[u16]) -> bool {
    select(control, start, end, false);
    let sel = selection(control);
    if (sel.start, sel.end) != (start, end) {
        return false;
    }
    if units.is_empty() {
        replace_selection(control, Vec::new());
    } else {
        // Much faster than `EM_REPLACESEL` or TOM on text that needs font fallback.
        stream_plain(control, units, SFF_SELECTION);
    }
    true
}

/// Selection and first visible character, so an edit can leave a view where it was.
pub struct ViewState {
    selection: Selection,
    top: i32,
}

pub fn view_state(control: HWND) -> ViewState {
    let line = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize;
    ViewState {
        selection: selection(control),
        top: message(control, EM_LINEINDEX, line, 0).max(0) as i32,
    }
}

pub fn restore_view(control: HWND, view: &ViewState, change: Option<Change>) {
    let map = |pos| change.map_or(pos, |change| change.map(pos));
    select(
        control,
        map(view.selection.start),
        map(view.selection.end),
        false,
    );
    let line = message(control, EX_LINE_FROM_CHAR, 0, map(view.top) as isize);
    let current = message(control, EM_GETFIRSTVISIBLELINE, 0, 0);
    if line != current {
        message(control, EM_LINESCROLL, 0, line - current);
    }
}

/// Makes RichEdit change for good (see `changes_rich_edit`) where nothing is recorded. It has no undo
/// steps to forget now, and keeps those that come. This is not done for every control, as RichEdit
/// can't select in lines of over 64K units afterwards.
fn settle(control: HWND) {
    type Undo = unsafe extern "system" fn(*mut *const usize, i32, *mut i32) -> i32;
    type Release = unsafe extern "system" fn(*mut *const usize) -> u32;
    let Some(doc) = text_document(control) else {
        return;
    };
    let was_dirty = dirty(control);
    let view = view_state(control);
    let mask = message(control, GET_EVENT_MASK, 0, 0);
    let shown = pause_redraw(control);
    let index_dirty = subclass_state(control).is_none_or(|state| state.line_index_dirty);
    message(control, SET_EVENT_MASK, 0, 0);
    unsafe {
        let undo: Undo = std::mem::transmute(*(*doc).add(22));
        if undo(doc, TOM_SUSPEND, null_mut()) >= 0 {
            // Nothing follows the end that these could join.
            let end = length(control);
            if set_range(control, end, end, &[b'x' as u16, 0x301]) {
                set_range(control, end, end + 2, &[]);
            }
            undo(doc, TOM_RESUME, null_mut());
        }
        let release: Release = std::mem::transmute(*(*doc).add(2));
        release(doc);
    }
    if let Some(state) = subclass_state(control) {
        state.line_index_dirty = index_dirty;
        state.settled = true;
    }
    restore_view(control, &view, None);
    message(control, EM_SETMODIFY, usize::from(was_dirty), 0);
    message(control, SET_EVENT_MASK, 0, mask);
    resume_redraw(control, shown);
}

/// Replaces `span` with `units` as one undo step, keeping the selection and the view on the same
/// text, which moved as `change` says. Undo and redo put the caret at `undo_caret`, which must
/// be `insertable`; `None` is for a control that keeps no history.
/// `whole` gets whether RichEdit replaced exactly that span. If the text came out wrong it returns
/// what it should be, which then replaces everything. Returns whether the text is right.
fn apply_change(
    control: HWND,
    change: Change,
    span: Change,
    units: &[u16],
    undo_caret: Option<i32>,
    whole: impl FnOnce(bool) -> Option<Vec<u16>>,
) -> bool {
    clear_cursors(control);
    if !units.iter().copied().all(stands_alone) {
        if let Some(state) = subclass_state(control) {
            state.joined = true;
        }
    }
    let index_dirty = subclass_state(control).is_none_or(|state| state.line_index_dirty);
    let mut rewritten = false;
    let view = view_state(control);
    let mask = message(control, GET_EVENT_MASK, 0, 0);
    let shown = pause_redraw(control);
    message(control, SET_EVENT_MASK, 0, 0);
    message(control, STOP_GROUP_TYPING, 0, 0);
    let right = {
        let _group = EditCollection::begin(control);
        let mut exact = true;
        if let Some(caret) = undo_caret {
            // Undo restores the caret of a selection edit but not of a range edit, so the step
            // starts with a selection edit that cancels itself out.
            if set_range(control, caret, caret, &[b'x' as u16]) {
                exact = set_range(control, caret, caret + 1, &[]);
            }
        }
        exact = set_range(control, span.start, span.old_end, units) && exact;
        whole(exact).is_none_or(|text| {
            rewritten = true;
            select(control, 0, -1, false);
            stream_plain(control, &text, SFF_SELECTION);
            raw_utf16(control) == text
        })
    };
    message(control, STOP_GROUP_TYPING, 0, 0);
    restore_view(control, &view, Some(change));
    message(control, SET_EVENT_MASK, 0, mask);
    resume_redraw(control, shown);
    if rewritten {
        expire_colours(control);
    } else {
        // The messages above marked the index as out of date.
        if let Some(state) = subclass_state(control) {
            state.line_index_dirty = index_dirty;
        }
        note_change(control, span, Some(units));
    }
    unsafe { InvalidateRect(control, null(), 0) };
    right
}

/// Turns `old`, the whole text of `control`, into `new` and checks the result.
fn apply_diff(
    control: HWND,
    change: Change,
    old: Vec<u16>,
    new: &[u16],
    undo_caret: Option<i32>,
) -> bool {
    let mut span = widen(change, &old, new);
    if span.new_end == span.start
        && in_exact_line(control)
        && slow_stretch(control, &old, span.start as usize, span.old_end as usize)
    {
        // Putting a neighbour of the deleted text in its place is not slow like deleting.
        if span.start > 0 {
            span.start -= 1;
        } else if (span.old_end as usize) < old.len() {
            span.old_end += 1;
            span.new_end += 1;
        }
        span = widen(span, &old, new);
    }
    let undo_caret = undo_caret.map(|at| insertable(&old, at.max(0) as usize) as i32);
    let units = &new[span.start as usize..span.new_end as usize];
    drop(old);
    apply_change(control, change, span, units, undo_caret, |_| {
        (raw_utf16(control) != new).then(|| new.to_vec())
    })
}

/// Turns the whole text into `new` by replacing only the span that differs, as one undo step.
/// The caret and view stay on the same text, and undo puts the caret back where it was.
/// Returns false when there is nothing to change.
pub fn replace_text(control: HWND, new: &str) -> bool {
    let new = normalize_breaks(&new.encode_utf16().collect::<Vec<_>>());
    let old = raw_utf16(control);
    let Some(change) = changed_span(&old, &new) else {
        return false;
    };
    let caret = selection(control).start.min(old.len() as i32);
    let _recording = Recording::begin(control, Kind::Command, caret, Edit::Whole(&new));
    let undo_caret = records_natively(control).then_some(caret);
    apply_diff(control, change, old, &new, undo_caret);
    if let Some(state) = subclass_state(control).filter(|state| state.is_mirror) {
        state.replaced_at = Some(caret);
    }
    true
}

/// Repeats typing in a mirror. A word typed without a pause elsewhere becomes one undo step, as if
/// it had been typed in `control` itself: the step so far is undone and made again with the new
/// text, because RichEdit can't join steps.
fn repeat_typing(
    control: HWND,
    change: Change,
    mut units: Vec<u16>,
    undo_caret: i32,
    whole: impl FnOnce(bool) -> Option<Vec<u16>>,
) -> bool {
    let run = subclass_state(control).and_then(|state| state.run.take());
    let typed = change.old_end == change.start && units.len() == 1;
    let blank = |unit: Option<&u16>| {
        unit.is_none_or(|&unit| [b' ' as u16, b'\t' as u16, CR].contains(&unit))
    };
    let joins = |run: &TypedRun| {
        typed
            && change.start == run.start + run.units.len() as i32
            && run.units.len() < MAX_RUN
            && (!blank(run.units.last()) || blank(units.first()))
            && units[0] != CR
            // Undo is not reliable next to characters that join.
            && subclass_state(control).is_some_and(|state| !state.joined)
            && can_undo(control)
            && !can_redo(control)
    };
    let (mut span, mut caret) = (change, undo_caret);
    if let Some(run) = run.filter(joins) {
        let view = view_state(control);
        let mask = message(control, GET_EVENT_MASK, 0, 0);
        let index_dirty = subclass_state(control).is_none_or(|state| state.line_index_dirty);
        let shown = pause_redraw(control);
        message(control, SET_EVENT_MASK, 0, 0);
        let before = length(control);
        message(control, EM_UNDO, 0, 0);
        let undone = Change {
            start: run.start,
            old_end: change.start,
            new_end: run.start,
        };
        let right = length(control) == before - run.units.len() as i32;
        if right {
            if let Some(state) = subclass_state(control) {
                state.line_index_dirty = index_dirty;
            }
            note_change(control, undone, Some(&[]));
            span = Change {
                start: run.start,
                old_end: run.start,
                new_end: change.new_end,
            };
            caret = run.undo_caret;
            units.splice(0..0, run.units);
        } else {
            message(control, REDO, 0, 0);
        }
        restore_view(control, &view, right.then_some(undone));
        message(control, SET_EVENT_MASK, 0, mask);
        // The view is right only once the text is back, so it moves with the whole step.
        let right = apply_change(control, span, span, &units, Some(caret), whole);
        restore_view(control, &view, Some(change));
        resume_redraw(control, shown);
        remember_run(control, typed && right, span.start, units, caret);
        return right;
    }
    let right = apply_change(control, change, span, &units, Some(caret), whole);
    remember_run(control, typed && right, span.start, units, caret);
    right
}

fn remember_run(control: HWND, keep: bool, start: i32, units: Vec<u16>, undo_caret: i32) {
    if let Some(state) = subclass_state(control) {
        state.run = keep.then_some(TypedRun {
            start,
            units,
            undo_caret,
        });
    }
}

/// What `mirror` did.
pub enum Mirrored {
    Same,
    Changed(Change),
    /// The target was edited but does not hold the text of the source.
    Differs,
}

/// Repeats in `target` what changed in `source`. `one_edit` promises that both held the same text
/// until the current edit, so typing does not have to compare the documents.
pub fn mirror(source: HWND, target: HWND, one_edit: bool) -> Mirrored {
    let replaced_at = subclass_state(source).and_then(|state| state.replaced_at.take());
    let caret = |change: Change| replaced_at.unwrap_or(change.old_end);
    let done = |change, right| {
        if right {
            Mirrored::Changed(change)
        } else {
            Mirrored::Differs
        }
    };
    let typed = subclass_state(source).and_then(|state| state.typed.take());
    let typed = typed.filter(|_| one_edit);
    if let Some(change) = typed {
        let moved = change.old_end > change.start || change.new_end > change.start;
        if moved
            && length(target) - change.old_end == length(source) - change.new_end
            && safe_boundary(source, change.start)
            && safe_boundary(source, change.new_end)
            && safe_boundary(target, change.start)
            && safe_boundary(target, change.old_end)
        {
            if let Some(units) = simple_units(source, change.start, change.new_end) {
                let whole = |exact: bool| {
                    (!exact || length(target) != length(source)).then(|| raw_utf16(source))
                };
                let caret = caret(change);
                let sel = Selection {
                    start: change.start,
                    end: change.old_end,
                };
                let edit = Edit::Span(sel, &units);
                let _recording =
                    Recording::begin(target, Kind::Typing, caret, edit).ending_at(change.new_end);
                let right = if records_natively(target) {
                    repeat_typing(target, change, units, caret, whole)
                } else if units.is_empty() && in_exact_line(target) {
                    apply_diff(target, change, raw_utf16(target), &raw_utf16(source), None)
                } else {
                    apply_change(target, change, change, &units, None, whole)
                };
                return done(change, right);
            }
        }
    }
    let (old, new) = (raw_utf16(target), raw_utf16(source));
    let Some(change) = changed_span(&old, &new) else {
        return Mirrored::Same;
    };
    // The same text can come of a change next to the one that was typed.
    let typed = typed.filter(|typed| {
        replaced_at.is_none()
            && typed.new_end - typed.old_end == change.new_end - change.old_end
            && typed.map(change.old_end) == change.new_end
    });
    // RichEdit does not tell what is far into a long line, so Backspace there is not in `typed`.
    let erased = change.old_end - change.start;
    let place = selection(source);
    let typed = typed.or_else(|| {
        let one = change.new_end == change.start && erased <= 2;
        (one_edit && one && replaced_at.is_none() && place.start == place.end).then_some(Change {
            start: place.start,
            old_end: place.start + erased,
            new_end: place.start,
        })
    });
    let after = typed.map_or(change.new_end, |typed| typed.new_end);
    let caret = typed.map_or_else(|| caret(change), |typed| typed.old_end);
    // One character, which can have two units, was typed rather than pasted.
    let one = change.old_end == change.start && change.new_end - change.start <= 2;
    let kind = if typed.is_some() || (one && replaced_at.is_none()) {
        Kind::Typing
    } else {
        Kind::Command
    };
    let _recording = Recording::begin(target, kind, caret, Edit::Whole(&new)).ending_at(after);
    let undo_caret = records_natively(target).then_some(caret);
    done(change, apply_diff(target, change, old, &new, undo_caret))
}

/// RichEdit's own undo loses its place in lines of 64K units and more with characters that join,
/// and in some a little shorter. Edits that involve such a line go into a `History` instead.
const EXACT_LINE: u32 = 48_000;

/// What an edit is about to do, as far as it is known.
enum Edit<'a> {
    /// It replaces about this span with these units.
    Span(Selection, &'a [u16]),
    /// It turns the whole text into this.
    Whole(&'a [u16]),
    /// It moves the selection, which is these units, to somewhere else.
    Moved(&'a [u16]),
}

impl Edit<'_> {
    /// Whether it makes the control change for good (see `changes_rich_edit`).
    fn unsettles(&self, control: HWND) -> bool {
        let (Edit::Span(_, units) | Edit::Whole(units) | Edit::Moved(units)) = self;
        subclass_state(control).is_some_and(|state| !state.settled)
            && units.iter().copied().any(changes_rich_edit)
    }
}

/// Whether `edit` would make RichEdit forget steps that can still be undone.
fn forgets_steps(control: HWND, edit: &Edit) -> bool {
    edit.unsettles(control) && can_undo(control)
}

/// Whether RichEdit's own undo could be wrong for `edit`, before or after it, because of long lines.
fn needs_exact_history(control: HWND, edit: &Edit) -> bool {
    let is_break = |&unit: &u16| unit == CR || unit == LF;
    let (Edit::Span(_, units) | Edit::Whole(units) | Edit::Moved(units)) = *edit;
    let len = match edit {
        Edit::Span(..) | Edit::Moved(_) => length(control) as usize + units.len(),
        Edit::Whole(_) => units.len().max(length(control) as usize),
    };
    if len <= EXACT_LINE as usize {
        return false;
    }
    let sel = selection(control);
    let longest = with_line_index(control, |index| match *edit {
        Edit::Span(sel, _) => {
            let (head, tail) = index.around(sel.start, sel.end);
            let mut parts: Vec<u32> = units
                .split(is_break)
                .map(|part| part.len() as u32)
                .collect();
            parts[0] += head;
            *parts.last_mut().unwrap() += tail;
            parts.into_iter().chain([index.longest_line()]).max()
        }
        Edit::Whole(_) => {
            let parts = units.split(is_break).map(|part| part.len() as u32);
            parts.chain([index.longest_line()]).max()
        }
        Edit::Moved(_) => {
            let parts = units.split(is_break).map(|part| part.len() as u32);
            let (head, tail) = index.around(sel.start, sel.end);
            let inserted = parts.max().unwrap_or(0) + index.longest_line();
            Some(inserted.max(head + tail))
        }
    });
    let joined = subclass_state(control).is_some_and(|state| state.joined);
    longest > Some(EXACT_LINE) && (joined || !units.iter().copied().all(stands_alone))
}

/// Whether RichEdit keeps the history of what is edited now.
fn records_natively(control: HWND) -> bool {
    subclass_state(control).is_some_and(|state| !state.is_mirror && state.history.is_none())
}

/// How many steps RichEdit keeps.
const UNDO_LIMIT: usize = 256;
/// How long taking over RichEdit's steps may take. Steps older than what fits are lost.
const TAKE_OVER: std::time::Duration = std::time::Duration::from_millis(300);

/// Moves RichEdit's undo steps into a `History` and turns its own off. They must still be right, so
/// this comes before the edit that needs it.
fn start_history(control: HWND) {
    let text = raw_utf16(control);
    let mut history = Box::new(History::new(text.clone()));
    if can_undo(control) {
        let started = std::time::Instant::now();
        let was_dirty = dirty(control);
        let view = view_state(control);
        let mask = message(control, GET_EVENT_MASK, 0, 0);
        let shown = pause_redraw(control);
        let ink = subclass_state(control).and_then(|state| state.ink.take());
        message(control, SET_EVENT_MASK, 0, 0);
        let (mut new, mut after) = (text.clone(), view.selection.start);
        while can_undo(control) && started.elapsed() < TAKE_OVER {
            if message(control, EM_UNDO, 0, 0) == 0 {
                break;
            }
            let (old, before) = (raw_utf16(control), selection(control).start);
            history.prepend(&old, &new, before, after);
            (new, after) = (old, before);
        }
        message(control, SET_UNDO_LIMIT, 0, 0);
        if let Some(change) = changed_span(&new, &text) {
            apply_diff(control, change, new, &text, None);
        }
        if let Some(state) = subclass_state(control) {
            // The text is the same again, but what came back has no colours.
            state.ink = ink.map(|ink| Ink {
                coloured: Vec::new(),
                ..ink
            });
        }
        restore_view(control, &view, None);
        message(control, EM_SETMODIFY, usize::from(was_dirty), 0);
        message(control, SET_EVENT_MASK, 0, mask);
        resume_redraw(control, shown);
    }
    message(control, SET_UNDO_LIMIT, 0, 0);
    if let Some(state) = subclass_state(control) {
        state.history = Some(history);
        state.joined = true;
    }
}

/// Whether the control holds a line for which an exact history is kept, here or in the other pane.
fn in_exact_line(control: HWND) -> bool {
    let Some(state) = subclass_state(control) else {
        return false;
    };
    state.history.is_some()
        || (state.is_mirror && needs_exact_history(control, &Edit::Span(selection(control), &[])))
}

/// Whether RichEdit takes longer to delete `start..end` than `delete_quickly`. Once it has changed
/// for good (see `changes_rich_edit`), its time grows with the stretch without white space around
/// the place, as in minified JSON: 0.4 s at 300K units, where both take about as long, and 2.3 s at
/// 1.5M. In ordinary text and shorter stretches RichEdit is the faster one, up to ten times.
fn slow_stretch(control: HWND, text: &[u16], start: usize, end: usize) -> bool {
    const LONG: usize = 300_000;
    #[cfg(test)]
    if let Some(quick) = DELETE_QUICKLY.get() {
        return quick;
    }
    if !subclass_state(control).is_some_and(|state| state.settled) {
        return false;
    }
    let solid = |unit: &&u16| !matches!(**unit, 0x09 | 0x0A | 0x0D | 0x20);
    let before = text[..start].iter().rev().take_while(solid).count();
    let after = text[end..].iter().take_while(solid).count();
    before + after >= LONG
}

/// What Backspace or Delete removes next to a caret, if that is certain without asking RichEdit.
fn unit_to_delete(text: &[u16], caret: usize, forward: bool) -> Option<(usize, usize)> {
    let start = if forward {
        caret
    } else {
        caret.checked_sub(1)?
    };
    let around = text.get(start.saturating_sub(1)..(start + 2).min(text.len()))?;
    (start < text.len() && around.iter().copied().all(stands_alone)).then_some((start, start + 1))
}

/// What Ctrl+Backspace or Ctrl+Delete removes next to a caret, if that is certain without trying.
fn word_to_delete(
    control: HWND,
    text: &[u16],
    caret: usize,
    forward: bool,
) -> Option<(usize, usize)> {
    const MOVE_WORD_LEFT: usize = 4;
    const MOVE_WORD_RIGHT: usize = 5;
    let way = if forward {
        MOVE_WORD_RIGHT
    } else {
        MOVE_WORD_LEFT
    };
    let at = usize::try_from(message(control, FIND_WORD_BREAK, way, caret as isize)).ok()?;
    let (start, end) = (at.min(caret), at.max(caret).min(text.len()));
    let around = text.get(start.saturating_sub(1)..(end + 1).min(text.len()))?;
    (start < end && around.iter().copied().all(stands_alone)).then_some((start, end))
}

/// The part of `text` that reaches at least `reach` units to both sides of `caret`, and on to where
/// `widen` would stop. `None` if that is far away.
fn surroundings(text: &[u16], caret: usize, reach: usize) -> Option<(usize, usize)> {
    const FAR: usize = 4_096;
    let safe = |&at: &usize| {
        at == 0 || at == text.len() || (stands_alone(text[at - 1]) && stands_alone(text[at]))
    };
    let first = caret.saturating_sub(reach);
    let last = (caret + reach).min(text.len());
    let start = (first.saturating_sub(FAR)..=first).rev().find(safe)?;
    let end = (last..=(last + FAR).min(text.len())).find(safe)?;
    Some((start, end))
}

/// What a key that deletes removes next to a caret, found by pressing it in another control that
/// holds only the text around the caret. RichEdit has its own rules for characters that join, but
/// they do not depend on text further away.
fn try_deletion(control: HWND, text: &[u16], caret: usize, key: u16) -> Option<(usize, usize)> {
    /// How close to the end of its text the other control may delete. A word can go on there.
    const MARGIN: usize = 8;
    // Nothing to remove, and RichEdit may beep.
    if caret == if key == VK_DELETE { text.len() } else { 0 } {
        return None;
    }
    let font = message(control, WM_GETFONT, 0, 0) as HFONT;
    let trial = create(HWND_MESSAGE, null_mut(), font);
    if trial.is_null() {
        return None;
    }
    // Some rules are different once a control has changed for good.
    if subclass_state(control).is_some_and(|state| state.settled) {
        settle(trial);
    }
    let removed = [64, 1_024].into_iter().find_map(|reach| {
        let (from, to) = surroundings(text, caret, reach)?;
        let old = &text[from..to];
        load(trial, &String::from_utf16(old).ok()?, false);
        let at = (caret - from) as i32;
        select(trial, at, at, false);
        let sel = selection(trial);
        if (sel.start, sel.end) != (at, at) || raw_utf16(trial) != old {
            return None;
        }
        message(trial, WM_KEYDOWN, key as usize, 1);
        let new = raw_utf16(trial);
        let start = selection(trial).start as usize;
        let end = start + old.len().checked_sub(new.len())?;
        let whole =
            (from == 0 || start >= MARGIN) && (to == text.len() || end + MARGIN <= old.len());
        let right = start < end
            && end <= old.len()
            && new[..start] == old[..start]
            && new[start..] == old[end..];
        (whole && right).then_some((from + start, from + end))
    });
    unsafe { DestroyWindow(trial) };
    removed
}

/// Does what a message that deletes text would do, if RichEdit takes long for that, or for a cut.
fn delete_quickly(control: HWND, msg: u32, w: WPARAM) -> bool {
    let (ctrl, shift, alt) = (key_down(VK_CONTROL), key_down(VK_SHIFT), key_down(VK_MENU));
    let key = if msg == WM_KEYDOWN && !alt {
        w as u16
    } else {
        0
    };
    let cut = msg == WM_CUT
        || (key == VK_DELETE && shift && !ctrl)
        || (key == b'X' as u16 && ctrl && !shift);
    let plain = key == VK_BACK || (key == VK_DELETE && !shift);
    if !(cut || plain || msg == WM_CLEAR) || is_read_only(control) || !in_exact_line(control) {
        return false;
    }
    let old = raw_utf16(control);
    let sel = selection(control);
    // The selection can include the final paragraph mark, which stays.
    let (start, end) = (sel.start as usize, (sel.end as usize).min(old.len()));
    // Cutting is always done here, as nothing may be deleted if the clipboard is busy.
    if start > end || !(cut || slow_stretch(control, &old, start, end)) {
        return false;
    }
    let range = if plain && ctrl {
        // RichEdit does not delete the selection then, but the word next to its start.
        word_to_delete(control, &old, start, key == VK_DELETE)
            .or_else(|| try_deletion(control, &old, start, key))
    } else if start < end {
        Some((start, end))
    } else if plain && sel.start == sel.end {
        unit_to_delete(&old, start, key == VK_DELETE)
            .or_else(|| try_deletion(control, &old, start, key))
    } else {
        None
    };
    let Some((start, end)) = range else {
        return false;
    };
    if cut {
        let orig_proc = subclass_state(control).and_then(|state| state.orig_proc);
        let copies = unsafe { GetClipboardSequenceNumber() };
        unsafe { CallWindowProcW(orig_proc, control, WM_COPY, 0, 0) };
        if unsafe { GetClipboardSequenceNumber() } == copies {
            notify_clipboard_failed(control);
            return true;
        }
    }
    let mut new = old.clone();
    new.drain(start..end);
    let change = Change {
        start: start as i32,
        old_end: end as i32,
        new_end: start as i32,
    };
    if let Some(state) = subclass_state(control) {
        state.run = None;
    }
    apply_diff(control, change, old, &new, None);
    select(control, change.start, change.start, true);
    message(control, EM_SETMODIFY, 1, 0);
    if let Some(state) = subclass_state(control) {
        state.noted = Some(change);
    }
    #[cfg(test)]
    QUICK_DELETIONS.set(QUICK_DELETIONS.get() + 1);
    true
}

/// Tells the window about what `delete_quickly` did, once it is recorded.
fn report_deletion(control: HWND) {
    // A failed cut changes nothing.
    if subclass_state(control).is_none_or(|state| state.noted.is_none()) {
        return;
    }
    notify_change(control);
    if let Some(state) = subclass_state(control) {
        state.noted = None;
        state.typed = None;
    }
}

/// Starts a `History` if dragging the selection away could need one. RichEdit's steps can't be
/// taken over once the drag has begun, as that changes the text for a moment.
fn prepare_drag(control: HWND, at: &POINT) {
    let sel = selection(control);
    if sel.start == sel.end
        || length(control) <= EXACT_LINE as i32
        || !records_natively(control)
        || is_read_only(control)
    {
        return;
    }
    let hit = message(control, EM_CHARFROMPOS, 0, at as *const POINT as isize) as i32;
    if !(sel.start..=sel.end).contains(&hit) {
        return;
    }
    let text = raw_utf16(control);
    let units = &text[sel.start as usize..(sel.end as usize).min(text.len())];
    if needs_exact_history(control, &Edit::Moved(units)) {
        start_history(control);
    }
}

/// Whether dropping text on the control concerns its history. Pasting asks the same callback, but
/// records what it does itself.
pub fn records_drops(control: HWND) -> bool {
    subclass_state(control).is_some_and(|state| !state.is_mirror && state.recording == 0)
        && !is_read_only(control)
}

/// Decides about `units`, which RichEdit is about to insert at the selection without a message.
/// Returns whether they will be inserted here instead, for the exact history. That waits until the
/// drop is over: RichEdit crashes if its undo changes during a drag.
pub fn take_drop(control: HWND, units: Vec<u16>) -> bool {
    let sel = selection(control);
    if IN_MOUSE.get() {
        // The text comes from an editor, which removes it from its old place right after this, so
        // it can't wait. `prepare_drag` has started the history if the drag stays in one editor.
        if let Some(state) = subclass_state(control) {
            state.settled |= units.iter().copied().any(changes_rich_edit);
            state.dropped = state.history.is_some().then_some(sel.start);
        }
        return false;
    }
    let edit = Edit::Span(sel, &units);
    if records_natively(control) && !edit.unsettles(control) && !needs_exact_history(control, &edit)
    {
        return false;
    }
    if let Some(state) = subclass_state(control) {
        state.to_insert = Some(units);
    }
    unsafe { PostMessageW(control, INSERT_DROPPED, sel.start as WPARAM, 0) != 0 }
}

/// Inserts what `take_drop` kept, and selects it as RichEdit does.
fn insert_dropped(control: HWND, at: i32) {
    let Some(units) = subclass_state(control).and_then(|state| state.to_insert.take()) else {
        return;
    };
    select(control, at, at, false);
    replace_with_units(control, units);
    select(control, at, selection(control).end, true);
}

/// Records dropped or dragged text, which arrives and leaves without a message.
fn record_unannounced(control: HWND) {
    let Some(state) = subclass_state(control) else {
        return;
    };
    // A move is one step, and is over once RichEdit has handled the mouse.
    if state.recording > 0 || IN_MOUSE.get() {
        return;
    }
    let Some(len) = state.history.as_ref().map(|history| history.text().len()) else {
        return;
    };
    let dropped = state.dropped.take();
    if dropped.is_some() || length(control) as usize != len {
        let caret = selection(control).start;
        record(control, dropped.unwrap_or(caret), caret, Kind::Command);
    }
}

/// Puts the edit made while it exists into the control's `History`, if it has or needs one.
struct Recording {
    control: HWND,
    kind: Kind,
    before: i32,
    after: Option<i32>,
}

impl Recording {
    /// Records nothing, and keeps the messages sent meanwhile from being recorded.
    fn quiet(control: HWND) -> Self {
        if let Some(state) = subclass_state(control) {
            state.recording += 1;
        }
        Self {
            control,
            kind: Kind::Command,
            before: -1,
            after: None,
        }
    }

    fn begin(control: HWND, kind: Kind, caret: i32, edit: Edit) -> Self {
        let outer = subclass_state(control)
            .is_some_and(|state| state.recording == 0 && !state.is_mirror)
            && !is_read_only(control);
        if outer {
            record_unannounced(control);
        }
        let mut recording = Self::quiet(control);
        if !outer {
            return recording;
        }
        recording.kind = kind;
        recording.before = caret;
        let steps = |state: &EditSubclassState| state.history.as_ref().map(|all| all.has_undo());
        match subclass_state(control).and_then(|state| steps(state)) {
            Some(true) => {}
            None => {
                if forgets_steps(control, &edit) || needs_exact_history(control, &edit) {
                    start_history(control);
                }
            }
            // Everything in it is undone, so RichEdit can start again.
            Some(false) => {
                if !needs_exact_history(control, &edit) {
                    end_history(control);
                }
            }
        }
        if edit.unsettles(control) {
            settle(control);
        }
        recording
    }

    fn ending_at(mut self, caret: i32) -> Self {
        self.after = Some(caret);
        self
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let Some(state) = subclass_state(self.control) else {
            return;
        };
        state.recording -= 1;
        if state.recording == 0 && self.before >= 0 {
            let after = self.after.unwrap_or_else(|| selection(self.control).start);
            record(self.control, self.before, after, self.kind);
        }
    }
}

fn end_history(control: HWND) {
    if subclass_state(control).is_some_and(|state| state.history.take().is_some()) {
        message(control, SET_UNDO_LIMIT, UNDO_LIMIT, 0);
    }
}

/// Records what changed since the last step, if the control has a `History`.
fn record(control: HWND, before: i32, after: i32, kind: Kind) {
    if records_natively(control) {
        return;
    }
    let now = raw_utf16(control);
    if let Some(history) = subclass_state(control).and_then(|state| state.history.as_mut()) {
        history.record(now, before, after, kind);
    }
}

/// Starts recording the edit that a message makes.
fn record_message(control: HWND, msg: u32, w: WPARAM, l: LPARAM) -> Option<Recording> {
    let undoes = matches!(msg, EM_UNDO | WM_UNDO | REDO)
        || (msg == WM_KEYDOWN && matches!(w as u8, b'Z' | b'Y'))
        || msg == WM_SYSKEYDOWN;
    // Whatever streams text in does its own recording.
    if undoes || msg == STREAM_IN || !(is_typing_message(msg, w) || is_mutating_message(msg, w)) {
        return None;
    }
    if subclass_state(control).is_none_or(|state| state.is_mirror || state.recording > 0) {
        return None;
    }
    let (kind, units) = match msg {
        WM_CHAR if w >= 0x20 => (Kind::Typing, vec![w as u16]),
        WM_CHAR | WM_KEYDOWN if !matches!(w as u16, VK_INSERT) && !key_down(VK_CONTROL) => {
            (Kind::Typing, Vec::new())
        }
        // It could bring anything.
        WM_IME_CHAR => (Kind::Composing, vec![w as u16, 0x200D]),
        WM_IME_COMPOSITION => (Kind::Composing, vec![0x200D]),
        EM_REPLACESEL if l != 0 => {
            let text = l as *const u16;
            let units = (0..).map(|at| unsafe { *text.add(at) });
            (Kind::Command, units.take_while(|&unit| unit != 0).collect())
        }
        WM_KEYDOWN if !matches!(w as u16, VK_INSERT) && w != b'V' as usize => {
            (Kind::Command, Vec::new())
        }
        WM_PASTE | PASTE_SPECIAL | WM_KEYDOWN => {
            let units = clipboard_text(control).unwrap_or_else(|| {
                // Another program can have the clipboard open now and be done when RichEdit pastes,
                // so the text could be anything.
                if clipboard_has_text() {
                    vec![0x200D, 0xFE0F]
                } else {
                    Vec::new()
                }
            });
            (Kind::Command, units)
        }
        _ => (Kind::Command, Vec::new()),
    };
    let sel = selection(control);
    Some(Recording::begin(
        control,
        kind,
        sel.start,
        Edit::Span(sel, &units),
    ))
}

/// Answers the messages about undo while the control has a `History`.
fn handle_history(control: HWND, msg: u32, w: WPARAM) -> Option<LRESULT> {
    if matches!(msg, EM_CANUNDO | CAN_REDO) {
        record_unannounced(control);
    }
    let state = subclass_state(control)?;
    let history = state.history.as_mut()?;
    let ctrl_key = |key: u8| {
        msg == WM_KEYDOWN
            && w == key as usize
            && key_down(VK_CONTROL)
            && !key_down(VK_SHIFT)
            && !key_down(VK_MENU)
    };
    match msg {
        EM_CANUNDO => Some(history.has_undo() as LRESULT),
        CAN_REDO => Some(history.has_redo() as LRESULT),
        EM_UNDO | WM_UNDO => Some(step_history(control, false) as LRESULT),
        REDO => Some(step_history(control, true) as LRESULT),
        WM_KEYDOWN if ctrl_key(b'Z') || ctrl_key(b'Y') => {
            step_history(control, w == b'Y' as usize);
            Some(0)
        }
        WM_SYSKEYDOWN if w as u16 == VK_BACK => {
            step_history(control, false);
            Some(0)
        }
        // Making an edit sends it too, which must not end the group that the edit is part of.
        STOP_GROUP_TYPING if state.recording == 0 => {
            history.seal();
            None
        }
        EM_EMPTYUNDOBUFFER => {
            end_history(control);
            None
        }
        _ => None,
    }
}

/// Undoes or redoes one step of a control with a `History`.
fn step_history(control: HWND, redo: bool) -> bool {
    if is_read_only(control) || subclass_state(control).is_none_or(|state| state.recording > 0) {
        return false;
    }
    record_unannounced(control);
    let caret = selection(control).start;
    record(control, caret, caret, Kind::Command);
    let _quiet = Recording::quiet(control);
    let Some(history) = subclass_state(control).and_then(|state| state.history.as_mut()) else {
        return false;
    };
    let old = history.text().to_vec();
    let Some(target) = (if redo { history.redo() } else { history.undo() }) else {
        return false;
    };
    if !apply_diff(control, target.change, old, &target.text, None) {
        // RichEdit does not hold the text that the other steps are about.
        end_history(control);
    }
    select(control, target.caret, target.caret, true);
    message(control, EM_SETMODIFY, 1, 0);
    notify_change(control);
    true
}

/// Marks a control that shows another control's text: it keeps no undo history of its own.
pub fn make_mirror(control: HWND) {
    message(control, SET_UNDO_LIMIT, 0, 0);
    if let Some(state) = subclass_state(control) {
        state.is_mirror = true;
    }
}

fn is_mirror(control: HWND) -> bool {
    subclass_state(control).is_some_and(|state| state.is_mirror)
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

pub fn invalidate_line_index(control: HWND) {
    if let Some(state) = subclass_state(control) {
        state.line_index_dirty = true;
    }
}

/// Stops the use of the syntax colours until new ones arrive.
fn expire_colours(control: HWND) {
    if let Some(ink) = subclass_state(control).and_then(|state| state.ink.as_mut()) {
        ink.stale = true;
    }
}

fn ensure_line_index(control: HWND) {
    let needs_rebuild = subclass_state(control)
        .is_some_and(|state| state.line_index_dirty || state.line_index.is_none());
    if needs_rebuild {
        let units = raw_utf16(control);
        let index = LineIndex::from_utf16(&units);
        if let Some(state) = subclass_state(control) {
            state.joined |= !units.iter().copied().all(stands_alone);
            state.line_index = Some(index);
            state.line_index_dirty = false;
            state.line_index_builds += 1;
        }
    }
}

fn with_line_index<R>(control: HWND, f: impl FnOnce(&LineIndex) -> R) -> R {
    ensure_line_index(control);
    if let Some(state) = subclass_state(control) {
        if let Some(index) = state.line_index.as_ref() {
            return f(index);
        }
    }
    let units = raw_utf16(control);
    let index = LineIndex::from_utf16(&units);
    f(&index)
}

fn is_mutating_keydown(w: WPARAM) -> bool {
    let key = w as u16;
    let down = key_down;
    let ctrl = down(VK_CONTROL);
    let shift = down(VK_SHIFT);
    let alt = down(VK_MENU);
    if alt {
        return false;
    }
    matches!(key, VK_BACK | VK_DELETE)
        || (!ctrl && matches!(key, VK_RETURN | VK_TAB))
        || (key == VK_INSERT && shift && !ctrl)
        || (ctrl && matches!(key as u8, b'V' | b'X' | b'Z' | b'Y'))
}

fn is_mutating_message(msg: u32, w: WPARAM) -> bool {
    matches!(
        msg,
        WM_SETTEXT
            | SET_TEXT
            | WM_PASTE
            | PASTE_SPECIAL
            | WM_CUT
            | WM_CLEAR
            | EM_UNDO
            | WM_UNDO
            | REDO
            | EM_REPLACESEL
            | STREAM_IN
            | WM_IME_CHAR
            | WM_IME_COMPOSITION
    ) || (msg == WM_CHAR && (w >= 0x20 || matches!(w as u16, 0x08 | 0x09 | 0x0D)))
        || (msg == WM_KEYDOWN && is_mutating_keydown(w))
        || (msg == WM_SYSKEYDOWN && w as u16 == VK_BACK)
}

/// Keys whose edit lies between the selection before and after them, unless characters that join
/// are next to it.
fn is_typing_message(msg: u32, w: WPARAM) -> bool {
    match msg {
        WM_CHAR => (w >= 0x20 && stands_alone(w as u16)) || matches!(w, 0x08 | 0x09 | 0x0D),
        WM_KEYDOWN => matches!(w as u16, VK_BACK | VK_DELETE | VK_RETURN | VK_TAB),
        _ => false,
    }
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

/// Ctrl+Alt+Up / Ctrl+Alt+Down: adds a caret on the adjacent logical line at the preferred column.
pub fn add_cursor_vertical(control: HWND, up: bool) -> usize {
    if is_read_only(control) {
        return 1;
    }
    let units = raw_utf16(control);
    let mut cursors = take_cursors(control).unwrap_or_else(|| {
        let sel = selection(control);
        Cursors::single(Sel::range(
            (sel.start.max(0) as usize).min(units.len()),
            (sel.end.max(0) as usize).min(units.len()),
        ))
    });
    if let Some(state) = subclass_state(control) {
        state.box_anchor = None;
        state.box_active = None;
    }
    cursors.add_cursor_vertical(&units, up);
    show_primary(control, &cursors, true);
    let count = cursors.sels.len();
    store_cursors(control, cursors);
    unsafe {
        InvalidateRect(control, null(), 0);
        let parent = GetParent(control);
        if !parent.is_null() {
            InvalidateRect(parent, null(), 0);
        }
    }
    count
}

/// Alt+Shift+Arrow: creates or extends a rectangular column (box) selection by one row or column.
pub fn box_select_step(control: HWND, key: u16) -> usize {
    if is_read_only(control) {
        return 1;
    }
    let units = raw_utf16(control);
    let lines = crate::multi_cursor::logical_lines(&units);
    let max_line = lines.len().saturating_sub(1);
    let (anchor, mut active) = {
        let existing = subclass_state(control).and_then(|s| s.box_anchor.zip(s.box_active));
        if let Some(pair) = existing {
            pair
        } else {
            let sel = selection(control);
            let pos = (sel.end.max(0) as usize).min(units.len());
            let lc = crate::multi_cursor::line_and_visual_col(&units, pos, 4);
            (lc, lc)
        }
    };
    match key {
        VK_UP => active.0 = active.0.saturating_sub(1),
        VK_DOWN => active.0 = (active.0 + 1).min(max_line),
        VK_LEFT => active.1 = active.1.saturating_sub(1),
        VK_RIGHT => active.1 = active.1.saturating_add(1),
        _ => return cursor_count(control),
    }
    if let Some(state) = subclass_state(control) {
        state.box_anchor = Some(anchor);
        state.box_active = Some(active);
    }
    let cursors =
        crate::multi_cursor::box_select(&units, anchor.0, anchor.1, active.0, active.1, 4);
    show_primary(control, &cursors, true);
    let count = cursors.sels.len();
    store_cursors(control, cursors);
    unsafe {
        InvalidateRect(control, null(), 0);
        let parent = GetParent(control);
        if !parent.is_null() {
            InvalidateRect(parent, null(), 0);
        }
    }
    count
}

pub fn set_visual_aids(control: HWND, aids: VisualAids) {
    if let Some(state) = subclass_state(control) {
        state.visual_aids = aids;
        if !aids.highlight_brackets {
            state.bracket_pair = None;
        }
        if !aids.highlight_occurrences {
            state.occurrence_hits.clear();
        }
        unsafe { InvalidateRect(control, null(), 0) };
    }
}

/// Colours the lines that differ from the other pane, in ascending order.
pub fn set_diff_bands(control: HWND, bands: Vec<DiffBand>) {
    if let Some(state) = subclass_state(control) {
        if state.diff_bands != bands {
            state.diff_bands = bands;
            unsafe { InvalidateRect(control, null(), 0) };
        }
    }
}

#[cfg(test)]
pub fn diff_bands(control: HWND) -> Vec<DiffBand> {
    subclass_state(control).map_or_else(Vec::new, |state| state.diff_bands.clone())
}

/// The visible rows that differ: their kind, top and bottom.
fn visible_diff_rows(control: HWND, height: i32) -> Vec<(DiffKind, i32, i32)> {
    if subclass_state(control).is_none_or(|state| state.diff_bands.is_empty()) {
        return Vec::new();
    }
    let first = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize;
    let mut rows: Vec<(usize, i32)> = Vec::new();
    let mut end = None;
    for row in first.. {
        let start = message(control, EM_LINEINDEX, row, 0);
        if start < 0 {
            break;
        }
        let y = char_pos(control, start as usize).y;
        if y >= height {
            end = Some(y);
            break;
        }
        rows.push((start as usize, y));
    }
    let end = end.unwrap_or_else(|| {
        rows.last()
            .map_or(0, |&(_, y)| y + overlay_line_height(control))
    });
    // A wrapped line has several rows, which all get its colour.
    let lines: Vec<usize> = with_line_index(control, |index| {
        let line = |&(start, _): &(usize, i32)| index.logical_caret(start).0 as usize;
        rows.iter().map(line).collect()
    });
    let bottoms = rows.iter().skip(1).map(|&(_, y)| y).chain([end]);
    let Some(state) = subclass_state(control) else {
        return Vec::new();
    };
    let bands = &state.diff_bands;
    lines
        .into_iter()
        .zip(&rows)
        .zip(bottoms)
        .filter_map(|((line, &(_, top)), bottom)| {
            let band = bands.get(bands.partition_point(|band| band.end <= line))?;
            (band.start <= line).then_some((band.kind, top, bottom))
        })
        .collect()
}

/// The text of `start..end`, grown to ends that RichEdit does not move, and where it starts.
fn units_around(control: HWND, start: i32, end: i32) -> (i32, Vec<u16>) {
    let len = length(control);
    let (mut start, mut end) = (start.clamp(0, len), end.clamp(0, len));
    while !safe_boundary(control, start) {
        start -= 1;
    }
    while !safe_boundary(control, end) {
        end += 1;
    }
    let mut buffer = vec![0u16; (end - start).max(0) as usize + 1];
    let mut range = TextRange {
        range: Selection { start, end },
        text: buffer.as_mut_ptr(),
    };
    let copied = message(control, GET_TEXT_RANGE, 0, &mut range as *mut _ as isize);
    buffer.truncate(copied.max(0) as usize);
    (start, buffer)
}

/// `find_matching_bracket` for a control, reading only the text it can look at.
fn bracket_pair_at(control: HWND, caret: i32) -> Option<(usize, usize)> {
    let reach = MAX_BRACKET_SCAN as i32 + 2;
    let (start, units) = units_around(control, caret - reach, caret + reach);
    let (a, b) = find_matching_bracket(&units, usize::try_from(caret - start).ok()?)?;
    Some((a + start as usize, b + start as usize))
}

/// `find_selection_occurrences` for a control, reading only the text it can look at.
fn occurrences_of(control: HWND, sel: Selection) -> Vec<(usize, usize)> {
    let scan = MAX_OCCURRENCE_SCAN as i32;
    if sel.end - sel.start > 256 {
        return Vec::new();
    }
    let (_, mut units) = units_around(control, 0, scan);
    let mut start = sel.start.max(0) as usize;
    let len = (sel.end - sel.start) as usize;
    if start + len > units.len() {
        // The selection is not in the part that is searched, so its text goes after that part.
        let (from, own) = units_around(control, sel.start, sel.end);
        let own = own.get((sel.start - from) as usize..).unwrap_or_default();
        units.truncate(start.min(units.len()));
        start = units.len();
        units.extend(own.iter().take(len));
    }
    find_selection_occurrences(&units, start, start + len, MAX_OCCURRENCE_HITS)
}

/// Recomputes bracket-match and selection-occurrence overlays for `control`.
pub fn refresh_selection_overlays(control: HWND, allow_brackets: bool) {
    let Some(state) = subclass_state(control) else {
        return;
    };
    let aids = state.visual_aids;
    let is_multi = state.cursors.as_ref().is_some_and(Cursors::is_multi);
    let sel = selection(control);
    let new_bracket = if aids.highlight_brackets && allow_brackets && sel.start == sel.end {
        bracket_pair_at(control, sel.start)
    } else {
        None
    };
    let new_occurrences = if aids.highlight_occurrences && !is_multi && sel.end > sel.start {
        occurrences_of(control, sel)
    } else {
        Vec::new()
    };

    let changed = state.bracket_pair != new_bracket || state.occurrence_hits != new_occurrences;
    state.bracket_pair = new_bracket;
    state.occurrence_hits = new_occurrences;
    if changed || aids.highlight_current_line {
        unsafe { InvalidateRect(control, null(), 0) };
    }
}

/// Jumps the caret to the matching bracket if the caret sits at or next to a paired delimiter.
pub fn jump_matching_bracket(control: HWND) -> bool {
    let sel = selection(control);
    let units = raw_utf16(control);
    let pos = sel.start.max(0) as usize;
    let Some((a, b)) = find_matching_bracket(&units, pos) else {
        return false;
    };
    let target = if pos == a || (pos > 0 && pos - 1 == a) {
        b
    } else {
        a
    };
    let target_i32 = target as i32;
    select(control, target_i32, target_i32, true);
    refresh_selection_overlays(control, true);
    true
}

pub fn has_box_selection(control: HWND) -> bool {
    subclass_state(control).is_some_and(|s| s.box_anchor.is_some())
}

/// Drops every extra cursor, leaving RichEdit's own selection untouched.
pub fn clear_cursors(control: HWND) {
    let had_multi = subclass_state(control)
        .map(|state| {
            state.box_anchor = None;
            state.box_active = None;
            state
                .cursors
                .take()
                .is_some_and(|cursors| cursors.is_multi())
        })
        .unwrap_or(false);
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

pub fn is_read_only(control: HWND) -> bool {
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
    let added = ops.iter().map(|op| op.text.len()).sum::<usize>();
    let unsettles = |op: &Op| op.text.iter().copied().any(changes_rich_edit);
    let long = length(control) as usize + added > EXACT_LINE as usize;
    let new = if long || ops.iter().any(unsettles) {
        let mut new = raw_utf16(control);
        for op in ops.iter().rev() {
            new.splice(op.start..op.end, op.text.iter().copied());
        }
        new
    } else {
        Vec::new()
    };
    let caret = selection(control).start;
    let recording = Recording::begin(control, Kind::Command, caret, Edit::Whole(&new));
    invalidate_line_index(control);
    let mask = message(control, GET_EVENT_MASK, 0, 0);
    let shown = pause_redraw(control);
    message(control, SET_EVENT_MASK, 0, 0);
    {
        let _group = EditCollection::begin(control);
        for op in ops.iter().rev() {
            let range = Selection {
                start: op.start as i32,
                end: op.end as i32,
            };
            message(control, EX_SET_SEL, 0, &range as *const Selection as isize);
            replace_selection(control, op.text.clone());
        }
    }
    message(control, SET_EVENT_MASK, 0, mask);
    resume_redraw(control, shown);
    invalidate_line_index(control);
    show_primary(control, &cursors, true);
    store_cursors(control, cursors);
    drop(recording);
    notify_change(control);
}

fn extract_nul_terminated_utf16(units: &[u16]) -> Option<Vec<u16>> {
    let nul_pos = units.iter().position(|&u| u == 0)?;
    Some(units[..nul_pos].to_vec())
}

pub fn clipboard_text(owner: HWND) -> Option<Vec<u16>> {
    unsafe {
        if OpenClipboard(owner) == 0 {
            return None;
        }
        let handle = GetClipboardData(CF_UNICODETEXT as u32);
        let mut out = None;
        if !handle.is_null() {
            let global_size = GlobalSize(handle);
            let max_units = global_size / size_of::<u16>();
            if max_units > 0 {
                let ptr = GlobalLock(handle) as *const u16;
                if !ptr.is_null() {
                    let units = std::slice::from_raw_parts(ptr, max_units);
                    out = extract_nul_terminated_utf16(units);
                    GlobalUnlock(handle);
                }
            }
        }
        CloseClipboard();
        out
    }
}

pub fn set_clipboard_text(owner: HWND, units: &[u16]) -> bool {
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

fn notify_clipboard_failed(control: HWND) {
    unsafe {
        let parent = GetParent(control);
        if !parent.is_null() {
            PostMessageW(parent, WM_APP_CLIPBOARD_FAILED, 0, 0);
        }
    }
}

fn format_copied_cursors(cursors: &Cursors, text: &[u16]) -> Option<Vec<u16>> {
    let pieces = cursors.selected_texts(text);
    if pieces.is_empty() {
        return None;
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
    Some(out)
}

fn copy_cursors_with(
    cursors: &Cursors,
    text: &[u16],
    write_clipboard: impl FnOnce(&[u16]) -> bool,
) -> Option<bool> {
    let out = format_copied_cursors(cursors, text)?;
    Some(write_clipboard(&out))
}

fn copy_cursors(control: HWND, cursors: &Cursors, text: &[u16]) -> bool {
    match copy_cursors_with(cursors, text, |units| set_clipboard_text(control, units)) {
        Some(true) => true,
        Some(false) => {
            notify_clipboard_failed(control);
            false
        }
        None => false,
    }
}

struct CutOutcome {
    ops: Vec<Op>,
    clipboard_failed: bool,
}

fn cut_cursors_with(
    cursors: &mut Cursors,
    text: &[u16],
    write_clipboard: impl FnOnce(&[u16]) -> bool,
) -> CutOutcome {
    match copy_cursors_with(cursors, text, write_clipboard) {
        Some(true) => CutOutcome {
            ops: cursors.insert(&[]),
            clipboard_failed: false,
        },
        Some(false) => CutOutcome {
            ops: Vec::new(),
            clipboard_failed: true,
        },
        None => CutOutcome {
            ops: Vec::new(),
            clipboard_failed: false,
        },
    }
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

fn paste_cursors_with(
    cursors: &mut Cursors,
    read_clipboard: impl FnOnce() -> Option<Vec<u16>>,
) -> Vec<Op> {
    let Some(clip) = read_clipboard() else {
        return Vec::new();
    };
    let clip = normalize_breaks(&clip);
    if clip.is_empty() {
        return Vec::new();
    }
    match multi_cursor::split_paste(&clip, cursors.sels.len()) {
        Some(pieces) => cursors.insert_each(&pieces),
        None => cursors.insert(&clip),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MultiCursorClipboardCmd {
    Copy { swallow_char: bool },
    Cut { swallow_char: bool },
    Paste { swallow_char: bool },
}

fn classify_clipboard_cmd(
    msg: u32,
    w: WPARAM,
    ctrl: bool,
    shift: bool,
    alt: bool,
) -> Option<MultiCursorClipboardCmd> {
    match msg {
        WM_COPY => Some(MultiCursorClipboardCmd::Copy {
            swallow_char: false,
        }),
        WM_CUT => Some(MultiCursorClipboardCmd::Cut {
            swallow_char: false,
        }),
        WM_PASTE | PASTE_SPECIAL => Some(MultiCursorClipboardCmd::Paste {
            swallow_char: false,
        }),
        WM_KEYDOWN => {
            let key = w as u16;
            if key == VK_DELETE && shift && !ctrl && !alt {
                Some(MultiCursorClipboardCmd::Cut {
                    swallow_char: false,
                })
            } else if key == VK_INSERT && ctrl && !shift && !alt {
                Some(MultiCursorClipboardCmd::Copy {
                    swallow_char: false,
                })
            } else if key == VK_INSERT && shift && !ctrl && !alt {
                Some(MultiCursorClipboardCmd::Paste {
                    swallow_char: false,
                })
            } else if ctrl && !shift && !alt && key == b'C' as u16 {
                Some(MultiCursorClipboardCmd::Copy { swallow_char: true })
            } else if ctrl && !shift && !alt && key == b'X' as u16 {
                Some(MultiCursorClipboardCmd::Cut { swallow_char: true })
            } else if ctrl && !alt && key == b'V' as u16 {
                Some(MultiCursorClipboardCmd::Paste { swallow_char: true })
            } else {
                None
            }
        }
        _ => None,
    }
}

struct ClipboardExecResult {
    ops: Vec<Op>,
    swallow_next: bool,
    clipboard_failed: bool,
}

fn execute_clipboard_cmd(
    cmd: MultiCursorClipboardCmd,
    cursors: &mut Cursors,
    text: &[u16],
    read_clipboard: impl FnOnce() -> Option<Vec<u16>>,
    write_clipboard: impl FnOnce(&[u16]) -> bool,
) -> ClipboardExecResult {
    match cmd {
        MultiCursorClipboardCmd::Copy { swallow_char } => ClipboardExecResult {
            ops: Vec::new(),
            swallow_next: swallow_char,
            clipboard_failed: matches!(
                copy_cursors_with(cursors, text, write_clipboard),
                Some(false)
            ),
        },
        MultiCursorClipboardCmd::Cut { swallow_char } => {
            let cut = cut_cursors_with(cursors, text, write_clipboard);
            ClipboardExecResult {
                ops: cut.ops,
                swallow_next: swallow_char,
                clipboard_failed: cut.clipboard_failed,
            }
        }
        MultiCursorClipboardCmd::Paste { swallow_char } => ClipboardExecResult {
            ops: paste_cursors_with(cursors, read_clipboard),
            swallow_next: swallow_char,
            clipboard_failed: false,
        },
    }
}

fn cut_cursors(control: HWND, cursors: &mut Cursors, text: &[u16]) -> Vec<Op> {
    if copy_cursors(control, cursors, text) {
        cursors.insert(&[])
    } else {
        Vec::new()
    }
}

/// Routes typing, deletion, caret movement and clipboard commands to every cursor while more
/// than one is active. Returns `None` to let RichEdit handle the message itself.
fn handle_multi_cursor(hwnd: HWND, msg: u32, w: WPARAM) -> Option<LRESULT> {
    match msg {
        WM_LBUTTONDOWN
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
        WM_KEYDOWN | WM_CHAR | WM_COPY | WM_CUT | WM_PASTE | PASTE_SPECIAL | WM_CLEAR => {}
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
    let units = LazyCell::new(|| raw_utf16(hwnd));
    let down = key_down;
    let mut swallow_next = false;
    let (ctrl, shift, alt) = if msg == WM_KEYDOWN {
        (down(VK_CONTROL), down(VK_SHIFT), down(VK_MENU))
    } else {
        (false, false, false)
    };
    let ops = if let Some(cmd) = classify_clipboard_cmd(msg, w, ctrl, shift, alt) {
        match cmd {
            MultiCursorClipboardCmd::Cut { swallow_char } => {
                swallow_next = swallow_char;
                Some(cut_cursors(hwnd, &mut cursors, &units))
            }
            _ => {
                let res = execute_clipboard_cmd(
                    cmd,
                    &mut cursors,
                    &units,
                    || clipboard_text(hwnd),
                    |clip| set_clipboard_text(hwnd, clip),
                );
                swallow_next = res.swallow_next;
                if res.clipboard_failed {
                    notify_clipboard_failed(hwnd);
                }
                Some(res.ops)
            }
        }
    } else {
        match msg {
            WM_CLEAR => Some(cursors.insert(&[])),
            WM_CHAR => {
                let unit = w as u16;
                if unit < 0x20 || unit == 0x7F {
                    Some(Vec::new())
                } else {
                    Some(cursors.insert(&[unit]))
                }
            }
            _ => {
                let key = w as u16;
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
                        Some(cursors.insert_newline_with_indent(&units))
                    }
                    VK_TAB if !ctrl && !alt => {
                        swallow_next = true;
                        Some(if shift {
                            Vec::new()
                        } else {
                            cursors.insert(&[b'\t' as u16])
                        })
                    }
                    // AltGr: the character follows as WM_CHAR and goes to every cursor.
                    _ if ctrl && alt && ctrl_alt_types_text(key) => None,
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
    let second = message(control, EM_LINEINDEX, 1, 0);
    if second > 0 {
        let gap = char_pos(control, second as usize).y - char_pos(control, 0).y;
        if gap > 0 {
            return gap;
        }
    }
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(control) }.max(96) as i32;
    let zoom = zoom(control).unwrap_or(100) as i32;
    (19 * dpi / 96 * zoom / 100).max(8)
}

/// Paints RichEdit, then draws the extra selections and carets clipped to the repainted area.
unsafe fn paint_with_cursors(hwnd: HWND, orig: WNDPROC, w: WPARAM, l: LPARAM) -> LRESULT {
    let multi = multi_cursor_snapshot(hwnd);
    let (aids, dark, bracket_pair, occurrences, comparing) = match subclass_state(hwnd) {
        Some(state) => (
            state.visual_aids,
            state.dark,
            state.bracket_pair,
            state.occurrence_hits.clone(),
            !state.diff_bands.is_empty(),
        ),
        None => {
            return unsafe { CallWindowProcW(orig, hwnd, WM_PAINT, w, l) };
        }
    };
    let needs_overlay = multi.is_some()
        || aids.highlight_current_line
        || aids.show_whitespace
        || bracket_pair.is_some()
        || !occurrences.is_empty()
        || comparing;
    if !needs_overlay {
        return unsafe { CallWindowProcW(orig, hwnd, WM_PAINT, w, l) };
    }
    unsafe {
        let region = CreateRectRgn(0, 0, 0, 0);
        let kind = GetUpdateRgn(hwnd, region, 0);
        let result = CallWindowProcW(orig, hwnd, WM_PAINT, w, l);
        if kind > 1 {
            let dc = GetDC(hwnd);
            if !dc.is_null() {
                SelectClipRgn(dc, region);
                draw_visual_overlays(
                    hwnd,
                    dc,
                    aids,
                    dark,
                    bracket_pair,
                    &occurrences,
                    multi.is_some(),
                );
                if let Some((cursors, cur_dark)) = multi {
                    draw_cursors(hwnd, dc, &cursors, cur_dark);
                }
                ReleaseDC(hwnd, dc);
            }
        }
        DeleteObject(region as _);
        result
    }
}

unsafe fn draw_visual_overlays(
    control: HWND,
    dc: HDC,
    aids: VisualAids,
    dark: bool,
    bracket_pair: Option<(usize, usize)>,
    occurrences: &[(usize, usize)],
    has_multi: bool,
) {
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    let line_h = overlay_line_height(control);
    let char_w = (line_h / 2).max(4);
    let len = length(control).max(0) as usize;
    let contrast = crate::chrome::contrast();

    unsafe {
        let mem = CreateCompatibleDC(dc);
        let pixel = CreateCompatibleBitmap(dc, 1, 1);
        if !mem.is_null() && !pixel.is_null() {
            let old = SelectObject(mem, pixel as _);
            // Tints the text, or frames it in high contrast, where a tint could make it unreadable.
            let mark = |left: i32, top: i32, width: i32, height: i32, tint: u32, alpha: u8| {
                if let Some(palette) = contrast {
                    let brush = CreateSolidBrush(palette.ink);
                    let frame = RECT {
                        left,
                        top,
                        right: left + width,
                        bottom: top + height,
                    };
                    FrameRect(dc, &frame, brush);
                    DeleteObject(brush as _);
                    return;
                }
                SetPixel(mem, 0, 0, tint);
                let blend = BLENDFUNCTION {
                    BlendOp: 0,
                    BlendFlags: 0,
                    SourceConstantAlpha: alpha,
                    AlphaFormat: 0,
                };
                AlphaBlend(dc, left, top, width, height, mem, 0, 0, 1, 1, blend);
            };

            // Lines that differ from the other pane (BL-066).
            for (kind, top, bottom) in visible_diff_rows(control, client.bottom) {
                let color = match kind {
                    DiffKind::Removed => 0x0030_40E0,
                    DiffKind::Added => 0x0050_A030,
                    DiffKind::Changed => 0x0020_A0E0,
                };
                let (width, height) = (client.right.max(1), (bottom - top).max(1));
                mark(0, top, width, height, color, if dark { 70 } else { 50 });
            }

            // 1. Current line highlight (BL-030): subtle full-width band keeping text/selection legible.
            if aids.highlight_current_line && !has_multi {
                let sel = selection(control);
                if sel.start == sel.end {
                    let pt = char_pos(control, sel.start.max(0) as usize);
                    if pt.y >= -line_h && pt.y < client.bottom {
                        let (tint, alpha) = if dark {
                            (0x00FF_FFFF, 16)
                        } else {
                            (0x0000_0000, 10)
                        };
                        mark(0, pt.y, client.right.max(1), line_h, tint, alpha);
                    }
                }
            }

            // 2. Selection occurrence highlights (BL-028).
            if !occurrences.is_empty() {
                let (tint, alpha) = if dark {
                    (0x00E0_B840, 75)
                } else {
                    (0x00C0_9020, 55)
                };
                for &(s, e) in occurrences {
                    if e > len || s >= e {
                        continue;
                    }
                    let p0 = char_pos(control, s);
                    if p0.y < -line_h || p0.y > client.bottom {
                        continue;
                    }
                    let p1 = char_pos(control, e);
                    let w = (p1.x - p0.x).max(char_w);
                    mark(p0.x, p0.y, w, line_h, tint, alpha);
                }
            }

            // 3. Matching bracket pair highlight (BL-027).
            if let Some((a, b)) = bracket_pair {
                let (tint, alpha) = if dark {
                    (0x00FF_C860, 95)
                } else {
                    (0x00D8_7A10, 70)
                };
                for pos in [a, b] {
                    if pos >= len {
                        continue;
                    }
                    let p0 = char_pos(control, pos);
                    if p0.y < -line_h || p0.y > client.bottom {
                        continue;
                    }
                    let p1 = char_pos(control, pos + 1);
                    let w = if p1.y == p0.y && p1.x > p0.x {
                        p1.x - p0.x
                    } else {
                        char_w
                    };
                    mark(p0.x, p0.y, w, line_h, tint, alpha);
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

        // 4. Whitespace markers on visible lines only (BL-029).
        if aids.show_whitespace && len > 0 {
            let first_vis = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize;
            let vis_count = (client.bottom / line_h.max(1)) as usize + 2;
            let faint = if dark { 0x0066_6666 } else { 0x00B0_B0B0 };
            let marker_color = crate::chrome::contrast().map_or(faint, |palette| palette.ink);
            let brush = CreateSolidBrush(marker_color);
            let pen = CreatePen(PS_SOLID, 1, marker_color);
            let old_pen = SelectObject(dc, pen as _);
            for line_idx in first_vis..first_vis + vis_count {
                let start = message(control, EM_LINEINDEX, line_idx, 0);
                if start < 0 {
                    break;
                }
                let line_len = message(control, EM_LINELENGTH, start as usize, 0).max(0) as usize;
                if line_len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; line_len + 1];
                let mut tr = TextRange {
                    range: Selection {
                        start: start as i32,
                        end: (start as usize + line_len) as i32,
                    },
                    text: buf.as_mut_ptr(),
                };
                let copied =
                    message(control, GET_TEXT_RANGE, 0, &mut tr as *mut _ as isize).max(0) as usize;
                for (rel, &u) in buf[..copied].iter().enumerate() {
                    if u != b' ' as u16 && u != b'\t' as u16 {
                        continue;
                    }
                    let pos = start as usize + rel;
                    let p0 = char_pos(control, pos);
                    if p0.y < -line_h || p0.y > client.bottom || p0.x > client.right {
                        continue;
                    }
                    let mid_y = p0.y + line_h / 2;
                    if u == b' ' as u16 {
                        let cx = p0.x + (char_w / 2).max(2);
                        let dot = RECT {
                            left: cx - 1,
                            top: mid_y - 1,
                            right: cx + 1,
                            bottom: mid_y + 1,
                        };
                        FillRect(dc, &dot, brush);
                    } else {
                        let p1 = char_pos(control, pos + 1);
                        let tab_w = if p1.y == p0.y && p1.x > p0.x + 4 {
                            (p1.x - p0.x - 3).min(char_w * 4)
                        } else {
                            char_w
                        };
                        let x0 = p0.x + 2;
                        let x1 = x0 + tab_w.max(4);
                        MoveToEx(dc, x0, mid_y, null_mut());
                        LineTo(dc, x1, mid_y);
                        MoveToEx(dc, x1 - 3, mid_y - 2, null_mut());
                        LineTo(dc, x1, mid_y);
                        MoveToEx(dc, x1 - 3, mid_y + 2, null_mut());
                        LineTo(dc, x1, mid_y);
                    }
                }
            }
            SelectObject(dc, old_pen);
            DeleteObject(pen as _);
            DeleteObject(brush as _);
        }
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

// Markdown preview: a read-only RichEdit fed RTF by `markdown_preview::render`.

#[cfg(test)]
const GET_CHAR_FORMAT: u32 = WM_USER + 58;
const STREAM_IN: u32 = WM_USER + 73;
const SF_TEXT: usize = 0x0001;
const SF_RTF: usize = 0x0002;
const SF_UNICODE: usize = 0x0010;
const SFF_SELECTION: usize = 0x8000;
#[cfg(test)]
const CFM_BOLD: u32 = 0x0001;
const CFM_LINK: u32 = 0x0020;
const ENM_LINK: isize = 0x0400_0000;
pub const EN_LINK: u32 = 0x070B;

#[repr(C, packed(4))]
struct EditStream {
    cookie: usize,
    error: u32,
    callback: unsafe extern "system" fn(usize, *mut u8, i32, *mut i32) -> u32,
}

struct StreamCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

unsafe extern "system" fn stream_in_callback(
    cookie: usize,
    buff: *mut u8,
    cb: i32,
    pcb: *mut i32,
) -> u32 {
    if cookie == 0 || buff.is_null() || pcb.is_null() || cb <= 0 {
        if !pcb.is_null() {
            unsafe { *pcb = 0 };
        }
        return 0;
    }
    let cursor = unsafe { &mut *(cookie as *mut StreamCursor<'_>) };
    let remaining = cursor.bytes.len().saturating_sub(cursor.pos);
    // An even count keeps UTF-16 units whole.
    let count = remaining.min(cb as usize & !1);
    if count > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(cursor.bytes.as_ptr().add(cursor.pos), buff, count);
        }
        cursor.pos += count;
    }
    unsafe { *pcb = count as i32 };
    0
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

pub fn create_preview(parent: HWND, instance: HINSTANCE, font: HFONT) -> HWND {
    #[cfg(test)]
    serialize_richedit_tests();
    let control = unsafe {
        CreateWindowExW(
            0,
            windows_sys::w!("RICHEDIT50W"),
            windows_sys::w!(""),
            WS_CHILD
                | WS_CLIPSIBLINGS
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

/// Replaces the preview's contents with `rendered` (RTF), keeping scroll and zoom.
pub fn render_preview(control: HWND, rendered: &crate::markdown_preview::Rendered) {
    let mut scroll = POINT { x: 0, y: 0 };
    message(
        control,
        GET_SCROLL_POS,
        0,
        &mut scroll as *mut POINT as isize,
    );
    let current_zoom = zoom(control);
    let shown = pause_redraw(control);
    message(control, SET_EVENT_MASK, 0, 0);
    message(control, EM_SETREADONLY, 0, 0);

    let mut cursor = StreamCursor {
        bytes: rendered.rtf.as_bytes(),
        pos: 0,
    };
    let mut stream = EditStream {
        cookie: &mut cursor as *mut StreamCursor<'_> as usize,
        error: 0,
        callback: stream_in_callback,
    };
    message(
        control,
        STREAM_IN,
        SF_RTF,
        &mut stream as *mut EditStream as isize,
    );

    if !rendered.links.is_empty() {
        let _tom = TomGuard::acquire(control);
        // Apply only CFM_LINK so we never override RichEdit's automatic Unicode/emoji font
        // binding (`IMF_AUTOFONT`) or the RTF colors/sizes.
        let mut cf: CharFormatW = unsafe { zeroed() };
        cf.cb_size = size_of::<CharFormatW>() as u32;
        cf.dw_mask = CFM_LINK;
        cf.dw_effects = CFM_LINK;
        for link in &rendered.links {
            select(control, link.start as i32, link.end as i32, false);
            message(
                control,
                SET_CHAR_FORMAT,
                SCF_SELECTION,
                &cf as *const CharFormatW as isize,
            );
        }
        select(control, 0, 0, false);
    }

    if let Some(z) = current_zoom {
        if z != 100 {
            message(control, SET_ZOOM, z, 100);
        }
    }
    message(control, SET_SCROLL_POS, 0, &scroll as *const POINT as isize);
    message(control, EM_SETREADONLY, 1, 0);
    message(control, SET_EVENT_MASK, 0, ENM_LINK);
    resume_redraw(control, shown);
    unsafe { InvalidateRect(control, null(), 1) };
}

/// Scrolls the preview so the UTF-16 offset `cp` sits near the top of the viewport.
pub fn scroll_preview_to(preview: HWND, cp: u32) {
    let mut scroll = POINT { x: 0, y: 0 };
    message(
        preview,
        GET_SCROLL_POS,
        0,
        &mut scroll as *mut POINT as isize,
    );
    let mut rect = RECT::default();
    message(preview, EM_GETRECT, 0, &mut rect as *mut RECT as isize);
    let y = (char_pos(preview, cp as usize).y - rect.top + scroll.y).max(0);
    let target = POINT { x: 0, y };
    message(preview, SET_SCROLL_POS, 0, &target as *const POINT as isize);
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

/// The number of lines, not counting wrapped rows. `EM_GETLINECOUNT` is not used on documents because
/// it lays out the whole document, which takes seconds in a large one with emoji.
pub fn line_count(control: HWND) -> i32 {
    with_line_index(control, LineIndex::logical_line_count)
}

pub fn caret(control: HWND, wrap: bool) -> (isize, isize) {
    if !wrap {
        let line = message(control, EX_LINE_FROM_CHAR, 0, -1);
        let start = message(control, EM_LINEINDEX, line as usize, 0);
        return (line + 1, selection(control).start as isize - start + 1);
    }
    let pos = selection(control).start.max(0) as usize;
    with_line_index(control, |index| index.logical_caret(pos))
}

pub fn line_offset(control: HWND, wrap: bool, line_1based: i32) -> Option<i32> {
    if line_1based <= 0 {
        return None;
    }
    if !wrap {
        let offset = message(control, EM_LINEINDEX, (line_1based - 1) as usize, 0) as i32;
        return (offset >= 0).then_some(offset);
    }
    with_line_index(control, |index| {
        index.logical_line_offset(line_1based as usize)
    })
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
        for v in first_vis.. {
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
        return (out, line_count(control));
    }

    // Word-wrap mode: show logical line numbers only on the first visual row of each logical line.
    let fallback_index = if subclass_state(control).is_none() {
        Some(LineIndex::from_utf16(&raw_utf16(control)))
    } else {
        ensure_line_index(control);
        None
    };
    let query_index = |f: &dyn Fn(&LineIndex) -> (i32, i32)| -> (i32, i32) {
        if let Some(ref index) = fallback_index {
            f(index)
        } else {
            with_line_index(control, f)
        }
    };
    let first_char = message(control, EM_LINEINDEX, first_vis, 0).max(0) as usize;
    let (total_logical, mut logical) = query_index(&|index| {
        (
            index.logical_line_count(),
            index.logical_caret(first_char).0 as i32,
        )
    });
    let mut out = Vec::with_capacity(48);
    let mut seen_first_logical = false;

    for v in first_vis.. {
        let char_idx = message(control, EM_LINEINDEX, v, 0);
        if char_idx < 0 {
            break;
        }
        let ci = char_idx as usize;
        let y = pos_y(ci as i32);
        if y >= max_height {
            break;
        }
        let starts_logical = if let Some(ref index) = fallback_index {
            index.is_logical_line_start(ci)
        } else {
            with_line_index(control, |index| index.is_logical_line_start(ci))
        };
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

/// Paints the control and lets it colour what that showed, as the message loop would.
#[cfg(test)]
pub fn settle_colours(control: HWND) {
    let queued = || {
        subclass_state(control)
            .and_then(|state| state.ink.as_ref())
            .is_some_and(|ink| ink.queued)
    };
    for turn in 0.. {
        assert!(turn < 3, "colouring asks for more colouring");
        // Sent, as a window that others cover gets no such message.
        message(control, WM_PAINT, 0, 0);
        if !queued() {
            break;
        }
        message(control, WM_TIMER, COLOUR_TIMER, 0);
    }
}

/// The colours of single characters, read without moving the selection.
#[cfg(test)]
fn colours_at(control: HWND, places: &[i32]) -> Vec<u32> {
    type Range =
        unsafe extern "system" fn(*mut *const usize, i32, i32, *mut *mut *const usize) -> i32;
    type GetFont = unsafe extern "system" fn(*mut *const usize, *mut *mut *const usize) -> i32;
    type GetForeColor = unsafe extern "system" fn(*mut *const usize, *mut i32) -> i32;
    type Release = unsafe extern "system" fn(*mut *const usize) -> u32;
    let doc = text_document(control).unwrap();
    let mut colours = Vec::new();
    unsafe {
        let release = |object: *mut *const usize| {
            let release: Release = std::mem::transmute(*(*object).add(2));
            release(object);
        };
        let new_range: Range = std::mem::transmute(*(*doc).add(24));
        for &at in places {
            let (mut range, mut font) = (null_mut(), null_mut());
            let mut colour = 0;
            assert!(new_range(doc, at, at + 1, &mut range) >= 0);
            let get_font: GetFont = std::mem::transmute(*(*range).add(18));
            assert!(get_font(range, &mut font) >= 0);
            let get_colour: GetForeColor = std::mem::transmute(*(*font).add(24));
            get_colour(font, &mut colour);
            colours.push(colour as u32);
            release(font);
            release(range);
        }
        release(doc);
    }
    colours
}

/// Looks at some 200 characters on screen. Returns how many have a syntax colour, and place and
/// colour of those that do not have the colour `spans` gives them.
#[cfg(test)]
pub fn check_colours(
    control: HWND,
    spans: &[HighlightSpan],
    default_color: u32,
) -> (usize, Vec<(i32, u32)>) {
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    let near = text_in_view(control, false);
    let step = near.iter().map(|(from, to)| to - from).sum::<i32>() / 200 + 1;
    let mut places: Vec<i32> = near
        .iter()
        .flat_map(|&(from, to)| (from..to).step_by(step as usize))
        .collect();
    // A range can't start inside an emoji.
    places.retain(|&at| !matches!(unit_at(control, at), Some(0xDC00..0xE000)));
    places.retain(|&at| {
        let at = char_pos(control, at as usize);
        (0..client.bottom).contains(&at.y) && (0..client.right).contains(&at.x)
    });
    let expected = |at: i32| {
        let after = spans.partition_point(|span| span.end_u16 <= at);
        let span = spans.get(after).filter(|span| span.start_u16 <= at);
        span.map_or(default_color, |span| span.color)
    };
    let colours = colours_at(control, &places);
    let wrong = places.iter().copied().zip(colours);
    (
        places
            .iter()
            .filter(|&&at| expected(at) != default_color)
            .count(),
        wrong
            .filter(|&(at, colour)| colour != expected(at))
            .collect(),
    )
}

#[cfg(test)]
pub fn line_index_builds(control: HWND) -> u64 {
    subclass_state(control).map_or(0, |state| state.line_index_builds)
}

/// Whether the kept index, if it is in use, is what a new one would be.
#[cfg(test)]
pub fn line_index_is_right(control: HWND) -> bool {
    let kept = subclass_state(control)
        .filter(|state| !state.line_index_dirty)
        .and_then(|state| state.line_index.clone());
    let Some(kept) = kept else { return true };
    let new = LineIndex::from_utf16(&raw_utf16(control));
    (kept.starts, kept.len) == (new.starts, new.len)
}

/// The single text colour of `start..end`, or `None` when the range mixes colours.
#[cfg(test)]
pub fn ink(control: HWND, start: i32, end: i32) -> Option<u32> {
    let saved = selection(control);
    select(control, start, end, false);
    let mut cf = CharFormatW::color(0);
    message(
        control,
        GET_CHAR_FORMAT,
        SCF_SELECTION,
        &mut cf as *mut _ as isize,
    );
    select(control, saved.start, saved.end, false);
    (cf.dw_mask & CFM_COLOR != 0).then_some(cf.cr_text_color)
}

#[cfg(test)]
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

#[cfg(test)]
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
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RMENU;

    #[test]
    fn char_format_struct_matches_win32_layout() {
        assert_eq!(size_of::<CharFormatW>(), 92);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(size_of::<EditStream>(), 20);
        #[cfg(target_pointer_width = "32")]
        assert_eq!(size_of::<EditStream>(), 12);
    }

    fn test_host() -> HWND {
        serialize_richedit_tests();
        #[link(name = "ole32")]
        unsafe extern "system" {
            fn OleInitialize(reserved: *const std::ffi::c_void) -> i32;
        }
        unsafe {
            // Without it RichEdit crashes when a control with CJK text is destroyed.
            OleInitialize(null());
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
        let md = "# 🔄 Title\n\n---\n\n| Col1 | Col2 |\n|---|---|\n| | [cell](https://cell.example) |\n\n> Quoted\n\n```rust\nlet x = 1;\n```\n\nSee [site](https://example.com)!\n";
        let rendered = crate::markdown_preview::render(md, Default::default());
        render_preview(preview, &rendered);

        let body = text(preview);
        assert!(body.contains("Title"));
        assert!(body.contains("cell"));
        assert!(body.contains("Quoted"));
        assert!(body.contains("let x = 1;"));
        assert!(body.contains("See site!"));

        let mut cf: CharFormatW = unsafe { zeroed() };
        cf.cb_size = size_of::<CharFormatW>() as u32;
        // H1 starts at cp 2 (after `\trowd`).
        select(preview, 2, 10, false);
        message(
            preview,
            GET_CHAR_FORMAT,
            SCF_SELECTION,
            &mut cf as *mut _ as isize,
        );
        assert_ne!(cf.dw_effects & CFM_BOLD, 0);

        // Verify every recorded link has CFM_LINK on its exact character range and NOT before/after.
        assert_eq!(rendered.links.len(), 2);
        for link in &rendered.links {
            let mut range_cf: CharFormatW = unsafe { zeroed() };
            range_cf.cb_size = size_of::<CharFormatW>() as u32;
            select(preview, link.start as i32, link.end as i32, false);
            message(
                preview,
                GET_CHAR_FORMAT,
                SCF_SELECTION,
                &mut range_cf as *mut _ as isize,
            );
            assert_ne!(
                range_cf.dw_effects & CFM_LINK,
                0,
                "missing link on {}",
                link.url
            );

            let mut after_cf: CharFormatW = unsafe { zeroed() };
            after_cf.cb_size = size_of::<CharFormatW>() as u32;
            select(preview, link.end as i32, link.end as i32 + 1, false);
            message(
                preview,
                GET_CHAR_FORMAT,
                SCF_SELECTION,
                &mut after_cf as *mut _ as isize,
            );
            assert_eq!(
                after_cf.dw_effects & CFM_LINK,
                0,
                "link leaked past {}",
                link.url
            );
        }
        assert!(is_read_only(preview));
        unsafe { DestroyWindow(host) };
    }

    fn shown_host() -> HWND {
        let host = test_host();
        unsafe {
            MoveWindow(host, 0, 0, 700, 500, 0);
            ShowWindow(host, SW_SHOWNOACTIVATE);
        }
        host
    }

    fn shown_edit(host: HWND, wrap: bool, body: &str) -> HWND {
        let edit = create(host, null_mut(), null_mut());
        unsafe {
            MoveWindow(edit, 0, 0, 700, 500, 0);
            ShowWindow(edit, SW_SHOWNOACTIVATE);
        }
        set_view(edit, wrap, 100);
        load(edit, body, false);
        edit
    }

    fn scroll_pos(control: HWND) -> (i32, i32) {
        let mut at = POINT { x: 0, y: 0 };
        message(control, GET_SCROLL_POS, 0, &mut at as *mut POINT as isize);
        (at.x, at.y)
    }

    #[test]
    fn bl049_whatever_is_shown_has_its_colours() {
        use crate::document::Language;
        let host = shown_host();
        let code =
            "fn item(x: u32) -> Option<u32> { let y = \"é😀\"; None } // note\n".repeat(3_000);
        let long = format!("[{}]\n", "12, true, \"é\", ".repeat(300)).repeat(12);
        let comment = format!("fn a() {{}}\n/*{}*/\nfn b() {{}}\n", "text\n".repeat(4_000));
        for (body, language) in [
            (&code, Language::Rust),
            (&long, Language::Json),
            (&comment, Language::Rust),
        ] {
            let spans = crate::highlight::tokenize(language, body, false);
            for wrap in [false, true] {
                let edit = shown_edit(host, wrap, body);
                apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
                let len = length(edit);
                let check = |place: &str| {
                    settle_colours(edit);
                    let (shown, wrong) =
                        check_colours(edit, &spans, crate::highlight::COLOR_DEFAULT);
                    assert!(shown > 0, "nothing to check: {language:?} {wrap} {place}");
                    assert_eq!(wrong, [], "{language:?} wrap={wrap} {place}");
                };
                check("loaded");
                // Commands that find nothing to do bring no new spans.
                message(edit, EM_UNDO, 0, 0);
                message(edit, WM_CUT, 0, 0);
                select(edit, len, len, true);
                check("end");
                select(edit, len / 2, len / 2 + 5, true);
                check("middle");
                for _ in 0..8 {
                    message(edit, WM_VSCROLL, SB_PAGEUP as usize, 0);
                    check("page up");
                }
                for _ in 0..60 {
                    message(edit, EM_LINESCROLL, 0, 3);
                }
                check("scrolled");
                message(edit, EM_LINESCROLL, 0, -100_000);
                select(edit, len / 24, len / 24, true);
                check("sideways");
                message(edit, SET_ZOOM, 50, 100);
                check("zoomed out");
                unsafe { MoveWindow(edit, 0, 0, 1_400, 1_000, 1) };
                check("resized");
                set_view(edit, !wrap, 100);
                check("wrap changed");
                unsafe { DestroyWindow(edit) };
            }
        }
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn bl049_colouring_is_not_an_edit() {
        let host = shown_host();
        let body = "let a = \"b\"; // note\n".repeat(2_000);
        for wrap in [false, true] {
            let edit = shown_edit(host, wrap, &body);
            let at = length(edit) / 2;
            select(edit, at, at, true);
            message(edit, WM_CHAR, 'x' as usize, 0);
            message(edit, STOP_GROUP_TYPING, 0, 0);
            message(edit, WM_CHAR, 'y' as usize, 0);
            message(edit, EM_UNDO, 0, 0);
            message(edit, SET_SCROLL_POS, 0, {
                let (x, y) = scroll_pos(edit);
                &POINT { x, y: y + 7 } as *const POINT as isize
            });
            let spans =
                crate::highlight::tokenize(crate::document::Language::Rust, &text(edit), false);
            for modified in [true, false] {
                message(edit, EM_SETMODIFY, usize::from(modified), 0);
                // Backward: the caret is at the start.
                message(edit, EM_SETSEL, at as usize + 9, at as isize + 3);
                let state = || {
                    (
                        scroll_pos(edit),
                        (selection(edit).start, selection(edit).end),
                        dirty(edit),
                        (can_undo(edit), can_redo(edit)),
                        message(edit, GET_EVENT_MASK, 0, 0),
                    )
                };
                let before = state();
                apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
                assert_eq!(state(), before);
                assert_eq!(before.2, modified);
                assert!(before.3.0 && before.3.1);
            }
            message(edit, REDO, 0, 0);
            message(edit, EM_UNDO, 0, 0);
            message(edit, EM_UNDO, 0, 0);
            assert_eq!(text(edit), body);
            unsafe { DestroyWindow(edit) };
        }
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn bl049_colouring_keeps_the_caret_end_of_a_selection() {
        let host = shown_host();
        let body = "let a = \"b\";\n".repeat(20);
        let spans = crate::highlight::tokenize(crate::document::Language::Rust, &body, false);
        let edit = shown_edit(host, false, &body);
        for (anchor, active, moved) in [(9, 3, (4, 9)), (3, 9, (3, 10))] {
            // Real keyboard or focus activity can take the made-up Shift away; then try again.
            let mut held = false;
            for _ in 0..100 {
                message(edit, EM_SETSEL, anchor, active);
                apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
                // Shift+Right moves the end that has the caret.
                hold_keys(&[VK_SHIFT]);
                message(edit, WM_KEYDOWN, VK_RIGHT as usize, 0);
                held = unsafe { GetKeyState(VK_SHIFT as i32) } < 0;
                hold_keys(&[]);
                if held {
                    break;
                }
            }
            assert!(held);
            let sel = selection(edit);
            assert_eq!((sel.start, sel.end), moved);
        }
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn bl049_colouring_leaves_the_view_when_the_caret_is_off_screen() {
        let host = shown_host();
        let body = "let a = \"b\"; // note\n".repeat(2_000);
        let spans = crate::highlight::tokenize(crate::document::Language::Rust, &body, false);
        for hidden in [false, true] {
            for wrap in [false, true] {
                let edit = shown_edit(host, wrap, &body);
                if hidden {
                    unsafe { ShowWindow(edit, SW_HIDE) };
                }
                for caret in [length(edit), 0] {
                    select(edit, caret, caret, true);
                    let line = message(edit, EM_GETFIRSTVISIBLELINE, 0, 0);
                    message(edit, EM_LINESCROLL, 0, 1_000 - line);
                    let view = || {
                        (
                            message(edit, EM_GETFIRSTVISIBLELINE, 0, 0),
                            scroll_pos(edit),
                        )
                    };
                    let before = view();
                    assert_eq!(before.0, 1_000);
                    for spans in [&spans[..], &[]] {
                        apply_highlights(edit, spans, crate::highlight::COLOR_DEFAULT);
                        assert_eq!(view(), before, "hidden={hidden} wrap={wrap} caret={caret}");
                        let shown = unsafe { GetWindowLongW(edit, GWL_STYLE) } as u32 & WS_VISIBLE;
                        assert_eq!(shown == 0, hidden, "colouring shows a hidden tab");
                    }
                }
                unsafe { DestroyWindow(edit) };
            }
        }
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn tom_suspend_preserves_undo_for_highlights() {
        unsafe {
            windows_sys::Win32::System::LibraryLoader::LoadLibraryW(windows_sys::w!(
                "Msftedit.dll"
            ));
        }
        serialize_richedit_tests();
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
    fn loaded_typed_and_pasted_text_uses_the_theme_ink() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        for dark in [true, false] {
            let expected = Some(crate::highlight::default_color(dark));
            set_background(edit, 0, dark);
            for body in ["hello\nworld", ""] {
                load(edit, body, false);
                assert!(!dirty(edit) && !can_undo(edit));
                let len = length(edit);
                assert_eq!(ink(edit, 0, len), expected, "loaded, dark={dark}");
                select(edit, len, len, false);
                message(edit, WM_CHAR, 'x' as usize, 0);
                replace(edit, "yz\nw");
                assert_eq!(ink(edit, 0, length(edit)), expected, "typed, dark={dark}");
                select(edit, 0, -1, false);
                replace(edit, "again");
                assert_eq!(ink(edit, 0, 5), expected, "replaced, dark={dark}");
            }
            load(edit, "page", true);
            assert_eq!(ink(edit, 0, 4), expected, "read-only, dark={dark}");
        }
        unsafe { DestroyWindow(host) };
    }

    fn press(edit: HWND, modifiers: &[u16], key: u16) {
        hold_keys(modifiers);
        message(edit, WM_KEYDOWN, key as usize, 1);
        // What TranslateMessage would post for Enter and Ctrl+letter.
        let ctrl = modifiers.contains(&VK_CONTROL);
        if key == VK_RETURN {
            message(edit, WM_CHAR, 0x0D, 1);
        } else if ctrl
            && !modifiers.contains(&VK_MENU)
            && (b'A' as u16..=b'Z' as u16).contains(&key)
        {
            message(edit, WM_CHAR, (key & 0x1F) as usize, 1);
        }
        hold_keys(&[]);
    }

    #[test]
    fn rtf_source_stays_plain_text() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        let rtf = "{\\rtf1\\ansi hello \\b bold\\b0 é😀}\n";
        load(edit, rtf, false);
        assert_eq!(text(edit), rtf);
        assert!(!dirty(edit) && !can_undo(edit));
        assert_eq!(selection(edit), Selection { start: 0, end: 0 });

        // Whole-document transforms and pastes go through `replace`.
        select(edit, 0, -1, false);
        replace(edit, rtf);
        assert_eq!(text(edit), rtf);
        assert!(dirty(edit));
        load(edit, "abc", false);
        select(edit, 1, 2, false);
        replace(edit, rtf);
        assert_eq!(text(edit), format!("a{rtf}c"));
        let caret = 1 + rtf.encode_utf16().count() as i32;
        assert_eq!(
            selection(edit),
            Selection {
                start: caret,
                end: caret
            }
        );
        message(edit, EM_UNDO, 0, 0);
        assert_eq!(text(edit), "abc");

        load(edit, "x x", false);
        select(edit, 0, 1, false);
        select_all_occurrences(edit);
        let mut cursors = take_cursors(edit).unwrap();
        let clip = normalize_breaks(&rtf.encode_utf16().collect::<Vec<_>>());
        let ops = cursors.insert(&clip);
        apply_cursor_ops(edit, cursors, ops);
        assert_eq!(text(edit), format!("{rtf} {rtf}"));
        message(edit, EM_UNDO, 0, 0);
        assert_eq!(text(edit), "x x");
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn load_keeps_pairs_and_line_breaks_across_stream_chunks() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        for lead in ["", "a", "ab", "abc"] {
            let body = format!("{lead}{}", "😀\r\nx漢\n".repeat(4_000));
            load(edit, &body, false);
            assert!(text(edit) == body.replace("\r\n", "\n"), "lead {lead:?}");
        }
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn altgr_is_text_only_when_the_right_alt_key_types_something() {
        assert!(is_altgr_text(true, true, true, true));
        assert!(!is_altgr_text(true, true, false, true), "left Ctrl+Alt");
        assert!(!is_altgr_text(true, true, true, false), "no character");
        assert!(!is_altgr_text(true, false, false, true), "Ctrl only");
        assert!(!is_altgr_text(false, true, true, true), "Alt only");

        assert!(is_typed_text(1, b'[' as u16));
        assert!(is_typed_text(-1, 0), "dead key");
        assert!(!is_typed_text(0, 0), "no mapping");
        assert!(!is_typed_text(1, 0x06), "control code");
        // Arrow keys type nothing on any layout, so Ctrl+Alt+Up/Down keep working.
        assert!(!ctrl_alt_types_text(VK_UP) && !ctrl_alt_types_text(VK_DOWN));
    }

    #[test]
    fn altgr_characters_reach_every_cursor() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        TEST_ALTGR_KEY.set(Some(b'F' as u16));
        load(edit, "x x x", false);
        select(edit, 0, 1, false);
        select_all_occurrences(edit);
        let altgr = [VK_CONTROL, VK_MENU, VK_RMENU];
        press(edit, &altgr, VK_CONTROL);
        press(edit, &altgr, VK_MENU);
        press(edit, &altgr, b'F' as u16);
        assert_eq!(cursor_count(edit), 3);
        message(edit, WM_CHAR, '[' as usize, 1);
        assert_eq!(text(edit), "[ [ [");
        // A combination that types nothing still drops to one cursor.
        press(edit, &altgr, b'G' as u16);
        assert_eq!(cursor_count(edit), 1);
        TEST_ALTGR_KEY.set(None);
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn paste_and_format_keys_are_classified() {
        // Ctrl+Shift+V pastes at every caret too (BL-079).
        for shift in [false, true] {
            assert!(matches!(
                classify_clipboard_cmd(WM_KEYDOWN, b'V' as usize, true, shift, false),
                Some(MultiCursorClipboardCmd::Paste { swallow_char: true })
            ));
        }
        let v = b'V' as u16;
        assert!(is_rich_paste(VK_INSERT, false, true, false));
        assert!(is_rich_paste(v, true, false, false) && is_rich_paste(v, true, true, false));
        assert!(!is_rich_paste(VK_INSERT, true, false, false), "copy");
        assert!(!is_rich_paste(v, true, false, true), "Ctrl+Alt");
        assert!(!is_rich_paste(v, false, true, false), "typing");
        for key in "ACVXYZ".bytes() {
            assert!(!is_format_shortcut(key as u16, true, false, false));
        }
        assert!(
            is_format_shortcut(b'A' as u16, true, true, false),
            "all caps"
        );
        assert!(is_format_shortcut(b'E' as u16, true, false, false));
        assert!(!is_format_shortcut(b'E' as u16, true, false, true), "AltGr");
        assert!(!is_format_shortcut(b'E' as u16, false, false, false));
        assert!(!is_format_shortcut(VK_LEFT, true, false, false));
    }

    #[test]
    fn shift_enter_inserts_an_ordinary_line_break() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        load(edit, "ab\n  cd", false);
        select(edit, 1, 1, false);
        press(edit, &[VK_SHIFT], VK_RETURN);
        assert_eq!(text(edit), "a\nb\n  cd");
        message(edit, EM_UNDO, 0, 0);
        assert_eq!(text(edit), "ab\n  cd");
        select(edit, 6, 6, false);
        press(edit, &[VK_SHIFT], VK_RETURN);
        assert_eq!(text(edit), "ab\n  c\n  d");
        load(edit, "ab", true);
        press(edit, &[VK_SHIFT], VK_RETURN);
        assert_eq!(text(edit), "ab");
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn formatting_shortcuts_change_nothing() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        for shift in [false, true] {
            for key in "BDEFGHIJKLMNOPQRSTUVW125\u{BB}".chars() {
                if key == 'V' || (shift && key.is_ascii_digit()) {
                    continue;
                }
                load(edit, "one two\nthree", false);
                select(edit, 1, 5, false);
                let mods: &[u16] = if shift {
                    &[VK_CONTROL, VK_SHIFT]
                } else {
                    &[VK_CONTROL]
                };
                press(edit, mods, key as u16);
                assert_eq!(text(edit), "one two\nthree", "{key:?} shift={shift}");
                assert!(!can_undo(edit), "{key:?} shift={shift}");
                message(edit, WM_CHAR, 'z' as usize, 1);
                assert_eq!(text(edit), "ozwo\nthree", "{key:?} shift={shift}");
            }
        }
        unsafe { DestroyWindow(host) };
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
        serialize_richedit_tests();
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

    #[test]
    fn line_index_matches_utf16_semantics_for_prose_lf_dense_and_emoji() {
        // Empty
        let empty = LineIndex::from_utf16(&[]);
        assert_eq!(empty.logical_line_count(), 1);
        assert_eq!(empty.logical_caret(0), (1, 1));
        assert_eq!(empty.logical_line_offset(0), None);
        assert_eq!(empty.logical_line_offset(1), Some(0));
        assert_eq!(empty.logical_line_offset(2), None);
        assert!(empty.is_logical_line_start(0));
        assert!(!empty.is_logical_line_start(1));

        // Prose with mixed CR, LF, CRLF, trailing break, and surrogate-pair emoji
        let prose: Vec<u16> = "first\r😀second\nthird\r\nfourth\r"
            .encode_utf16()
            .collect();
        let prose_idx = LineIndex::from_utf16(&prose);
        let expected_breaks = prose.iter().filter(|&&u| u == CR || u == LF).count() as i32 + 1;
        assert_eq!(prose_idx.logical_line_count(), expected_breaks);
        for pos in 0..=prose.len() + 2 {
            assert_eq!(
                prose_idx.logical_caret(pos),
                logical_caret_utf16(&prose, pos),
                "caret mismatch at pos {pos}"
            );
        }
        for line in 0..=(expected_breaks as usize + 2) {
            assert_eq!(
                prose_idx.logical_line_offset(line),
                logical_line_offset_utf16(&prose, line),
                "line offset mismatch at line {line}"
            );
        }
        for ci in 0..=prose.len() + 1 {
            let expected = ci == 0 || prose.get(ci - 1).is_some_and(|&u| u == CR || u == LF);
            assert_eq!(
                prose_idx.is_logical_line_start(ci),
                expected,
                "line start mismatch at {ci}"
            );
        }

        // LF-dense document
        let lf_dense: Vec<u16> = "a\n".repeat(4096).encode_utf16().collect();
        let dense_idx = LineIndex::from_utf16(&lf_dense);
        assert_eq!(dense_idx.logical_line_count(), 4097);
        assert_eq!(dense_idx.logical_line_offset(4097), Some(8192));
        assert_eq!(dense_idx.logical_caret(8192), (4097, 1));
        assert!(dense_idx.is_logical_line_start(4000));
        assert!(!dense_idx.is_logical_line_start(4001));

        // Long single line containing emoji
        let mut long_emoji_str = "word ".repeat(300);
        long_emoji_str.push_str("😀🎉");
        long_emoji_str.push_str(&" tail".repeat(200));
        long_emoji_str.push('\r');
        long_emoji_str.push_str("line2 😀");
        let long_emoji: Vec<u16> = long_emoji_str.encode_utf16().collect();
        let long_idx = LineIndex::from_utf16(&long_emoji);
        assert_eq!(long_idx.logical_line_count(), 2);
        let line2_off = long_idx.logical_line_offset(2).unwrap() as usize;
        assert_eq!(long_idx.logical_caret(line2_off), (2, 1));
        assert_eq!(long_idx.logical_caret(line2_off + 8), (2, 9));
        assert!(long_idx.is_logical_line_start(0));
        assert!(long_idx.is_logical_line_start(line2_off));
        assert!(!long_idx.is_logical_line_start(1500));
    }

    #[test]
    fn bl050_a_spliced_line_index_is_the_one_a_rebuild_gives() {
        let mut seed = 11u32;
        let mut random = |limit: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as usize % limit
        };
        let mut text: Vec<u16> = "a\rb\n\r\rcd".encode_utf16().collect();
        let mut index = LineIndex::from_utf16(&text);
        for _ in 0..2_000 {
            let start = random(text.len() + 1);
            let end = (start + random(4)).min(text.len());
            let units: Vec<u16> = (0..random(4))
                .map(|_| [CR, LF, 97, 98][random(4)])
                .collect();
            text.splice(start..end, units.iter().copied());
            let change = Change {
                start: start as i32,
                old_end: end as i32,
                new_end: (start + units.len()) as i32,
            };
            index.splice(change, &units);
            let new = LineIndex::from_utf16(&text);
            assert_eq!((&index.starts, index.len), (&new.starts, new.len));
        }
    }

    #[test]
    fn bl052_undo_is_exact_in_a_very_long_line_next_to_joined_characters() {
        let host = test_host();
        let mut wrong = Vec::new();
        let row = "a,".repeat(35_000);
        for (old, new) in [
            // The edit is far from the caret, spans the whole line, adds the first emoji, or
            // repeats a long line that has one.
            (
                format!("a❤\u{fe0f} b\n{row}2]"),
                format!("a❤\u{fe0f} b\n{row}3]"),
            ),
            (
                format!("[a❤\u{fe0f} b,{row}2]"),
                format!("// [a❤\u{fe0f} b,{row}3]"),
            ),
            (
                format!("[a❤\u{fe0f} b,{row}2]"),
                format!("// [a❤\u{fe0f} b,{row}2]"),
            ),
            (
                format!("[a❤\u{fe0f} b,{row}2]\n"),
                format!("[a❤\u{fe0f} b,{row}2]\n// "),
            ),
            (format!("{row}2]"), format!("{row}❤\u{fe0f}")),
            (
                format!("a❤\u{fe0f} b,{row}\n"),
                format!("a❤\u{fe0f} b,{row}\na❤\u{fe0f} b,{row}\n"),
            ),
        ] {
            for at in [100, 59_000, 90_000] {
                let edit = create(host, null_mut(), null_mut());
                set_view(edit, false, 100);
                unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
                load(edit, &old, false);
                select(edit, at, at, false);
                replace_text(edit, &new);
                let edited = text(edit) == new;
                message(edit, EM_UNDO, 0, 0);
                let undone = text(edit) == old;
                let sel = selection(edit);
                let caret = sel.start == sel.end;
                if !(edited && undone && caret) {
                    wrong.push((new.len(), at, edited, undone, caret));
                }
                unsafe { DestroyWindow(edit) };
            }
        }
        unsafe { DestroyWindow(host) };
        assert!(wrong.is_empty(), "{wrong:?}");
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

    #[test]
    fn bl109_history_is_exact_in_very_long_lines_with_emoji() {
        check_long_line_history(false);
    }

    #[test]
    fn bl109_history_is_exact_in_very_long_wrapped_lines_with_emoji() {
        check_long_line_history(true);
    }

    fn check_long_line_history(wrap: bool) {
        type Edit = fn(HWND);
        fn type_text(edit: HWND, text: &str) {
            for unit in text.encode_utf16() {
                message(edit, WM_CHAR, unit as usize, 0);
            }
        }
        fn at(edit: HWND, at: i32) {
            select(edit, at, at, true);
        }
        let row = "a,".repeat(35_000);
        let long = format!("[a❤\u{fe0f} b,{row}👩\u{200d}💻2]\nnext");
        let split = format!(
            "[a❤\u{fe0f} b,\n{}\n2]",
            format!("{}\n", "a,".repeat(9_000)).repeat(4)
        );
        let short = "[a❤\u{fe0f} b]\nplain\n".to_owned();
        let ascii = format!("{row}\nnext");
        let cases: &[(&str, &String, &[Edit])] = &[
            (
                "replace twice",
                &long,
                &[
                    |e| {
                        replace_text(e, &text(e).replace("2]", "3]"));
                    },
                    |e| {
                        replace_text(e, &text(e).replace("[a", "// [a"));
                    },
                ],
            ),
            (
                "typing",
                &long,
                &[
                    |e| {
                        at(e, 10);
                        type_text(e, "xyz");
                    },
                    |e| {
                        at(e, 69_000);
                        type_text(e, "q");
                    },
                    |e| {
                        at(e, 40_000);
                        message(e, WM_KEYDOWN, VK_BACK as usize, 0);
                    },
                    |e| {
                        at(e, 2);
                        type_text(e, "👍🏽");
                    },
                    |e| {
                        at(e, length(e));
                        type_text(e, "end");
                    },
                ],
            ),
            (
                "enter and join",
                &long,
                &[
                    |e| {
                        at(e, 30_000);
                        message(e, WM_KEYDOWN, VK_RETURN as usize, 0);
                        message(e, WM_CHAR, 13, 0);
                    },
                    |e| {
                        at(e, 30_001);
                        message(e, WM_KEYDOWN, VK_BACK as usize, 0);
                        // Or this would be the first text again.
                        message(e, WM_KEYDOWN, VK_BACK as usize, 0);
                    },
                    |e| {
                        select(e, 5, 60_000, false);
                        message(e, WM_CLEAR, 0, 0);
                    },
                ],
            ),
            (
                "minify",
                &split,
                &[
                    |e| {
                        at(e, 3);
                        type_text(e, "k");
                    },
                    |e| {
                        replace_text(e, &text(e).replace('\n', ""));
                    },
                    |e| {
                        at(e, 5);
                        type_text(e, "k");
                    },
                ],
            ),
            (
                "format",
                &long,
                &[
                    |e| {
                        replace_text(e, &text(e).replace("a,a,a,a,", "a,a,a,a,\n"));
                    },
                    |e| {
                        at(e, 5);
                        type_text(e, "k");
                    },
                    |e| {
                        replace_text(e, &text(e).replace('\n', ""));
                    },
                ],
            ),
            (
                "insert",
                &short,
                &[
                    |e| {
                        at(e, 1);
                        type_text(e, "k");
                    },
                    |e| {
                        at(e, length(e));
                        replace(e, &format!("❤\u{fe0f}{}", "b,".repeat(35_000)));
                    },
                    |e| {
                        at(e, 0);
                        type_text(e, "k");
                    },
                ],
            ),
            (
                "insert by command",
                &short,
                &[
                    |e| {
                        at(e, length(e));
                        replace_text(e, &format!("{}{}❤\u{fe0f}", text(e), "b,".repeat(35_000)));
                    },
                    |e| {
                        at(e, 0);
                        replace_text(e, &format!("{}{}", "c;".repeat(35_000), text(e)));
                    },
                ],
            ),
            (
                "first emoji",
                &ascii,
                &[
                    |e| {
                        at(e, 100);
                        type_text(e, "❤\u{fe0f}");
                    },
                    |e| {
                        at(e, 60_100);
                        type_text(e, "👍🏽");
                    },
                ],
            ),
            (
                "wrap changes",
                &long,
                &[
                    |e| {
                        at(e, 9);
                        type_text(e, "k");
                    },
                    |e| {
                        let on = message(e, EM_GETLINECOUNT, 0, 0) > 2;
                        set_view(e, !on, 100);
                        at(e, 50_000);
                        type_text(e, "k");
                    },
                    |e| {
                        let on = message(e, EM_GETLINECOUNT, 0, 0) > 2;
                        set_view(e, !on, 100);
                        replace_text(e, &text(e).replace("2]", "3]"));
                    },
                ],
            ),
            (
                "several cursors",
                &long,
                &[|e| {
                    at(e, 1);
                    store_cursors(
                        e,
                        Cursors {
                            whole_word: false,
                            preferred_col: None,
                            sels: vec![Sel::caret(1), Sel::caret(40_000), Sel::caret(70_000)],
                        },
                    );
                    message(e, WM_CHAR, 'z' as usize, 0);
                }],
            ),
        ];
        let host = test_host();
        let mut wrong = Vec::new();
        for (name, old, edits) in cases {
            let edit = create(host, null_mut(), null_mut());
            unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
            set_view(edit, wrap, 100);
            load(edit, old, false);
            let mut seen = vec![text(edit)];
            for step in *edits {
                step(edit);
                let now = text(edit);
                assert_ne!(Some(&now), seen.last(), "{name}: a step did nothing");
                seen.push(now);
            }
            if let Err(fault) = check_history(edit, &seen) {
                wrong.push(format!("{name}, wrap {wrap}: {fault}"));
            }
            unsafe { DestroyWindow(edit) };
        }
        unsafe { DestroyWindow(host) };
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn bl113_deleting_in_a_very_long_line_with_emoji_is_quick_and_does_what_rich_edit_does() {
        DELETE_QUICKLY.set(Some(true));
        let host = test_host();
        let start = "ab cd❤\u{fe0f}ef😀g\nhi jk";
        // Around a caret: plain text, the first and last places, a break, and next to emoji.
        let mut cases: Vec<(i32, i32, &[u16], u16, bool)> = Vec::new();
        for at in [0, 1, 3, 5, 7, 8, 9, 11, 12, 13] {
            cases.push((at, at, &[], VK_BACK, at > 0));
            cases.push((at, at, &[], VK_DELETE, true));
            cases.push((at, at, &[VK_SHIFT], VK_BACK, at > 0));
        }
        for at in 0..=15 {
            cases.push((at, at, &[VK_CONTROL], VK_BACK, false));
            cases.push((at, at, &[VK_CONTROL], VK_DELETE, false));
        }
        for (from, to) in [(0, 2), (1, 9), (12, 13)] {
            cases.push((from, to, &[VK_CONTROL], VK_BACK, false));
            cases.push((from, to, &[VK_CONTROL], VK_DELETE, false));
        }
        for (from, to) in [(0, 2), (1, 9), (5, 7), (3, 14), (12, 13)] {
            cases.push((from, to, &[], VK_BACK, true));
            cases.push((from, to, &[], VK_DELETE, true));
        }
        let mut wrong = Vec::new();
        let long = format!("{start}{}", "a,".repeat(35_000));
        for &(from, to, modifiers, key, quick) in &cases {
            let [own, exact] = [start, &long].map(|body| {
                let edit = create(host, null_mut(), null_mut());
                unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
                set_view(edit, false, 100);
                load(edit, body, false);
                let before = text(edit);
                select(edit, from, to, true);
                let count = QUICK_DELETIONS.get();
                press(edit, modifiers, key);
                let quick = QUICK_DELETIONS.get() > count;
                let sel = selection(edit);
                let now = text(edit);
                let index = line_index_is_right(edit);
                let modified = now == before || dirty(edit);
                message(edit, EM_UNDO, 0, 0);
                let undone = text(edit) == before;
                unsafe { DestroyWindow(edit) };
                let now = now
                    .strip_suffix(&"a,".repeat(35_000))
                    .unwrap_or(&now)
                    .to_owned();
                (now, sel.start, sel.end, index && undone && modified, quick)
            });
            let same = (&own.0, own.1, own.2) == (&exact.0, exact.1, exact.2);
            if !same
                || !exact.3
                || (exact.4 != quick && (quick || modifiers != [VK_CONTROL]))
                || own.4
            {
                wrong.push((from, to, modifiers, key, own, exact));
            }
        }
        unsafe { DestroyWindow(host) };
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn bl115_trying_a_deletion_finds_what_rich_edit_removes() {
        let host = test_host();
        let word = format!("a😀{} b", "x".repeat(200));
        let samples = [
            "ab❤\u{fe0f}cd",
            "ab 👍🏽 cd",
            "x👨\u{200d}👩\u{200d}👧y",
            "a🇦🇺🇳🇿🇫🇷b",
            "ae\u{301}\u{323}o\u{308}b",
            "a1\u{fe0f}\u{20e3}2",
            "ab שָׁלוֹם cd",
            "ab ที่นี่ cd",
            "ab नमस्ते क्षि cd",
            "a한\u{1112}\u{1161}\u{11ab}b",
            "a😀\n😀b\n\ne\u{301}\nc",
            "a😀😀 😀  😀b",
            "\u{301}a\u{200d}b\u{200b}c",
            &word,
        ];
        let mut wrong = Vec::new();
        // Text out of reach can have changed the control for good.
        for far in ["", "e\u{301}"] {
            let filler = "lorem ipsum, ".repeat(90);
            let base = format!("{far}{filler}").encode_utf16().count() as i32;
            for sample in samples {
                if !far.is_empty() && sample.encode_utf16().any(changes_rich_edit) {
                    continue;
                }
                let edit = create(host, null_mut(), null_mut());
                unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
                load(edit, &format!("{far}{filler}{sample}{filler}"), false);
                let old = raw_utf16(edit);
                let len = sample.encode_utf16().count() as i32;
                for at in (0..=len).filter(|&at| at < 20 || at == len) {
                    select(edit, 0, 0, false);
                    select(edit, base + at, base + at, false);
                    // RichEdit moves a caret out of a surrogate pair.
                    if selection(edit).start != base + at {
                        continue;
                    }
                    for modifiers in [&[][..], &[VK_CONTROL][..]] {
                        for key in [VK_BACK, VK_DELETE] {
                            hold_keys(modifiers);
                            let tried = try_deletion(edit, &old, (base + at) as usize, key);
                            hold_keys(&[]);
                            select(edit, base + at, base + at, false);
                            press(edit, modifiers, key);
                            let caret = selection(edit).start as usize;
                            let new = raw_utf16(edit);
                            let right = tried.is_some_and(|(start, end)| {
                                start == caret && [&old[..start], &old[end..]].concat() == new
                            });
                            if !right {
                                wrong.push((sample, far, at, modifiers, key, tried, caret));
                            }
                            message(edit, EM_UNDO, 0, 0);
                            assert_eq!(raw_utf16(edit), old);
                        }
                    }
                }
                unsafe { DestroyWindow(edit) };
            }
        }
        unsafe { DestroyWindow(host) };
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn bl115_text_that_joins_all_along_is_left_to_rich_edit() {
        let text: Vec<u16> = "😀".repeat(5_000).encode_utf16().collect();
        assert_eq!(surroundings(&text, 5_000, 64), None);
        let text: Vec<u16> = "ab😀cd".repeat(100).encode_utf16().collect();
        assert_eq!(surroundings(&text, 300, 64), Some((235, 365)));
        assert_eq!(surroundings(&text, 10, 64), Some((0, 77)));
    }

    #[test]
    fn bl115_rich_edit_deletes_by_itself_where_it_is_faster() {
        let host = test_host();
        let json = "{\"id\":123,\"name\":\"abc\"},".repeat(12_500);
        let prose = "lorem ipsum, ".repeat(25_000);
        for (body, quick) in [
            (format!("ab❤\u{fe0f}{json}"), true),
            // This emoji does not change RichEdit for good.
            (format!("ab😀{json}"), false),
            (format!("ab❤\u{fe0f}{prose}"), false),
            (format!("ab❤\u{fe0f}{}{prose}", &json[..50_000]), false),
        ] {
            let edit = create(host, null_mut(), null_mut());
            unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
            set_view(edit, false, 100);
            load(edit, &body, false);
            let count = QUICK_DELETIONS.get();
            for (at, key) in [(1, VK_BACK), (3, VK_BACK)] {
                select(edit, at, at, false);
                press(edit, &[], key);
            }
            let start: String = body.chars().take(20).collect();
            assert_eq!(
                QUICK_DELETIONS.get() - count,
                if quick { 2 } else { 0 },
                "{start}"
            );
            while can_undo(edit) {
                message(edit, EM_UNDO, 0, 0);
            }
            assert!(text(edit) == body, "{start}");
            unsafe { DestroyWindow(edit) };
        }
        unsafe { DestroyWindow(host) };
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

    #[test]
    fn bl113_a_quick_cut_copies_first() {
        let host = test_host();
        let body = format!("[a❤\u{fe0f} b]{}\nend", "a,".repeat(35_000));
        let after = body.replacen("❤\u{fe0f} ", "", 1);
        for (modifiers, key) in [
            (&[][..], 0),
            (&[VK_SHIFT][..], VK_DELETE),
            (&[VK_CONTROL][..], b'X' as u16),
        ] {
            let edit = create(host, null_mut(), null_mut());
            unsafe { MoveWindow(edit, 0, 0, 400, 300, 0) };
            load(edit, &body, false);
            let count = QUICK_DELETIONS.get();
            // Another program can have the clipboard open, and then nothing may be deleted.
            for _ in 0..40 {
                select(edit, 2, 5, false);
                match key {
                    0 => _ = message(edit, WM_CUT, 0, 0),
                    _ => press(edit, modifiers, key),
                }
                if QUICK_DELETIONS.get() > count {
                    break;
                }
                assert_eq!(text(edit), body);
                answer_messages();
            }
            assert_eq!(text(edit), after);
            let copied = (0..40).find_map(|_| {
                clipboard_text(edit).or_else(|| {
                    answer_messages();
                    None
                })
            });
            assert_eq!(copied, Some("❤\u{fe0f} ".encode_utf16().collect()));
            message(edit, EM_UNDO, 0, 0);
            assert_eq!(text(edit), body);
            unsafe { DestroyWindow(edit) };
        }
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn bl113_quick_deletions_keep_colours_and_undo_together() {
        DELETE_QUICKLY.set(Some(true));
        let host = shown_host();
        let body = format!("[a❤\u{fe0f} b, {}2]", "\"ab\", 12, ".repeat(9_000));
        let edit = shown_edit(host, false, &body);
        let red = |start: i32| HighlightSpan {
            start_u16: start,
            end_u16: start + 4,
            color: 0x0000FF,
        };
        let base = body
            .encode_utf16()
            .take_while(|&unit| unit != b'"' as u16)
            .count() as i32;
        let mut spans: Vec<_> = (0..9_000).map(|at| red(base + at * 10)).collect();
        apply_highlights(edit, &spans, 0);
        colour_visible(edit);
        // Before the caret is the end of a coloured string.
        let at = base + 25;
        select(edit, at, at, true);
        for _ in 0..3 {
            message(edit, WM_KEYDOWN, VK_BACK as usize, 0);
        }
        colour_visible(edit);
        for span in &mut spans[3..] {
            span.start_u16 -= 3;
            span.end_u16 -= 3;
        }
        spans[2].end_u16 = at - 3;
        let (coloured, wrong) = check_colours(edit, &spans, 0);
        message(edit, EM_UNDO, 0, 0);
        let undone = text(edit) == body && !can_undo(edit);
        unsafe { DestroyWindow(host) };
        assert!(coloured > 0);
        assert_eq!(wrong, []);
        assert!(undone);
    }

    #[test]
    fn bl114_history_is_exact_after_text_is_dropped() {
        fn drop_at(edit: HWND, at: i32, units: &str) {
            select(edit, at, at, true);
            let mut place = char_pos(edit, at as usize);
            place.y += 2;
            unsafe { windows_sys::Win32::Graphics::Gdi::ClientToScreen(edit, &mut place) };
            crate::ole_drop::drop_text(edit, units, place.x, place.y);
            answer_messages();
        }
        let host = shown_host();
        let long = "b,".repeat(35_000);
        let mut wrong = Vec::new();
        for (name, old, dropped, exact) in [
            (
                "emoji line",
                "[a]\nplain".to_owned(),
                format!("❤\u{fe0f}{long}"),
                true,
            ),
            (
                "line beside emoji",
                "[a❤\u{fe0f} b]\nplain".to_owned(),
                long.clone(),
                true,
            ),
            (
                "emoji in line",
                format!("[a] {long}\nnext"),
                "👩\u{200d}💻".to_owned(),
                true,
            ),
            (
                "in exact line",
                format!("[a] ❤\u{fe0f}{long}\nnext"),
                "xyz".to_owned(),
                true,
            ),
            (
                "short",
                "[a❤\u{fe0f} b]\nplain".to_owned(),
                "xyz".to_owned(),
                false,
            ),
        ] {
            for typed_first in [false, true] {
                let edit = shown_edit(host, false, &old);
                let mut seen = vec![text(edit)];
                if typed_first {
                    select(edit, 1, 1, true);
                    message(edit, WM_CHAR, 'k' as usize, 0);
                    seen.push(text(edit));
                }
                drop_at(edit, 1, &dropped);
                seen.push(text(edit));
                let landed = seen.last().unwrap().contains(&dropped);
                let took_over = !records_natively(edit);
                let can = can_undo(edit);
                select(edit, 0, 0, true);
                message(edit, WM_CHAR, 'q' as usize, 0);
                seen.push(text(edit));
                // Undo of RichEdit's own selects what was dropped.
                let checked = match exact {
                    true => check_history(edit, &seen),
                    false => Ok(()),
                };
                if !landed || !can || took_over != exact || checked.is_err() {
                    wrong.push((name, typed_first, landed, can, took_over, checked));
                }
                unsafe { DestroyWindow(edit) };
            }
        }
        unsafe { DestroyWindow(host) };
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn bl114_a_drag_inside_the_text_is_one_exact_step() {
        let host = shown_host();
        // Moving the emoji into the long line makes it one that RichEdit's undo is wrong in.
        let edit = shown_edit(
            host,
            false,
            &format!("[❤\u{fe0f}]\n{}", "b,".repeat(20_000)),
        );
        let mut seen = vec![text(edit)];
        select(edit, length(edit), length(edit), true);
        message(
            edit,
            EM_REPLACESEL,
            1,
            wide("b,".repeat(5_000)).as_ptr() as isize,
        );
        seen.push(text(edit));
        select(edit, 1, 3, true);
        let mut place = char_pos(edit, 2);
        place.y += 2;
        prepare_drag(edit, &place);
        let kept = (
            text(edit) == seen[1],
            selection(edit).start,
            selection(edit).end,
        );
        let ready = !records_natively(edit);
        // What RichEdit does meanwhile: it inserts the text and removes it from its old place.
        IN_MOUSE.set(true);
        select(edit, 100, 100, false);
        let taken = take_drop(edit, "❤\u{fe0f}".encode_utf16().collect());
        let orig = subclass_state(edit).unwrap().orig_proc;
        let change = |start: i32, end: i32, units: &str| {
            let range = Selection { start, end };
            let units = wide(units);
            unsafe {
                CallWindowProcW(orig, edit, EX_SET_SEL, 0, &range as *const _ as isize);
                CallWindowProcW(orig, edit, EM_REPLACESEL, 1, units.as_ptr() as isize);
            }
            can_undo(edit)
        };
        change(100, 100, "❤\u{fe0f}");
        change(1, 3, "");
        IN_MOUSE.set(false);
        assert!(!taken);
        record_unannounced(edit);
        seen.push(text(edit));
        let checked = check_history(edit, &seen);
        unsafe { DestroyWindow(host) };
        assert_eq!(kept, (true, 1, 3));
        assert!(ready);
        checked.unwrap();
    }

    #[test]
    fn bl050_joining_characters_typed_over_a_selection_keep_the_line_index_right() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        let mut bad = Vec::new();
        for body in ["ab\ncd\nef", "a❤\nb\n\nc", "ab\n🏽", "ab👍🏽cd"] {
            for unit in [0xFE0F, 0x200D, 0x301, 0x61, 0x0D] {
                for start in 0..=body.encode_utf16().count() as i32 {
                    for end in start..=body.encode_utf16().count() as i32 {
                        load(edit, body, false);
                        select(edit, start, end, true);
                        caret(edit, true);
                        message(edit, WM_CHAR, unit, 0);
                        if !line_index_is_right(edit) {
                            bad.push((body, unit, start, end));
                        }
                    }
                }
            }
        }
        unsafe {
            DestroyWindow(edit);
            DestroyWindow(host);
        }
        assert_eq!(bad, []);
    }

    #[test]
    fn bl050_overlays_match_a_search_of_the_whole_text() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        // Emoji sequences at every offset, so the parts that are read start and end inside them.
        let filler = "👩\u{200d}👩\u{200d}👧 ab 😀\n".repeat(4_000);
        let body = format!("(word {filler}word) word{filler}[word]{filler}{filler}{filler}word");
        load(edit, &body, false);
        let units = raw_utf16(edit);
        let find = |word: &str| {
            let word: Vec<u16> = word.encode_utf16().collect();
            let hits = units.windows(word.len()).enumerate();
            hits.filter(|(_, found)| *found == word)
                .map(|(at, _)| at)
                .collect::<Vec<_>>()
        };
        assert!(*find("word").last().unwrap() > MAX_OCCURRENCE_SCAN);
        for at in find("(").into_iter().chain(find(")")).chain(find("[")) {
            for caret in [at, at + 1, at + 2] {
                let whole = find_matching_bracket(&units, caret);
                assert_eq!(bracket_pair_at(edit, caret as i32), whole, "caret {caret}");
            }
        }
        for start in find("word") {
            let sel = Selection {
                start: start as i32,
                end: start as i32 + 4,
            };
            let whole = find_selection_occurrences(&units, start, start + 4, MAX_OCCURRENCE_HITS);
            assert!(!whole.is_empty());
            assert_eq!(occurrences_of(edit, sel), whole, "word at {start}");
        }
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn wrapped_line_index_reuses_cache_and_invalidates_only_on_mutations() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        assert!(!edit.is_null());
        unsafe { MoveWindow(edit, 0, 0, 140, 240, 0) };
        set_view(edit, true, 100);

        let long_line = "alpha beta gamma delta epsilon zeta eta theta iota kappa ".repeat(6);
        let doc = format!("{long_line}😀\nsecond line\nthird line");
        load(edit, &doc, false);
        assert_eq!(line_index_builds(edit), 0);

        // First wrapped lookup builds the index once.
        assert_eq!(line_count(edit), 3);
        assert_eq!(line_index_builds(edit), 1);

        // Repeated caret, line_offset, visible_lines, selection, zoom, width, scroll, and paint
        // must reuse the cached index without rebuilding.
        select(edit, 20, 20, false);
        assert_eq!(caret(edit, true), (1, 21));
        assert_eq!(
            line_offset(edit, true, 2),
            Some((long_line.len() + 2 + 1) as i32)
        );
        let (gutter, total) = visible_lines(edit, true, 240);
        assert_eq!(total, 3);
        assert!(gutter.iter().all(|g| g.line >= 1 && g.line <= 3));
        assert_eq!(line_index_builds(edit), 1);

        // Width, zoom, scroll, non-mutating keydown, and paint must NOT invalidate.
        set_view(edit, true, 150);
        set_padding(edit, 12, 8, 8);
        unsafe { MoveWindow(edit, 0, 0, 260, 200, 0) };
        message(edit, WM_KEYDOWN, VK_RIGHT as usize, 0);
        message(edit, WM_PAINT, 0, 0);
        let _ = caret(edit, true);
        let _ = visible_lines(edit, true, 200);
        let _ = line_offset(edit, true, 3);
        assert_eq!(
            line_index_builds(edit),
            1,
            "width/zoom/scroll/paint/nav must not invalidate LineIndex"
        );

        // Content mutations MUST invalidate.
        select(edit, 0, 0, false);
        replace(edit, "new\n");
        assert_eq!(line_count(edit), 4);
        assert_eq!(line_index_builds(edit), 2);
        assert_eq!(caret(edit, true), (2, 1));
        assert_eq!(line_index_builds(edit), 2);

        // Typing carries the index along.
        message(edit, WM_CHAR, 'x' as usize, 0);
        assert_eq!(caret(edit, true), (2, 2));
        message(edit, WM_KEYDOWN, VK_RETURN as usize, 0);
        assert_eq!(line_count(edit), 5);
        assert_eq!(line_index_builds(edit), 2);

        // EM_UNDO invalidates.
        message(edit, EM_UNDO, 0, 0);
        assert_eq!(line_count(edit), 4);
        assert_eq!(line_index_builds(edit), 3);

        // REDO invalidates.
        message(edit, REDO, 0, 0);
        assert_eq!(line_count(edit), 5);
        assert_eq!(line_index_builds(edit), 4);

        message(edit, WM_KEYDOWN, VK_BACK as usize, 0);
        message(edit, WM_CHAR, 0x08, 0);
        assert_eq!(line_count(edit), 4);
        assert_eq!(line_index_builds(edit), 4);

        // Explicit invalidation works.
        invalidate_line_index(edit);
        assert_eq!(line_count(edit), 4);
        assert_eq!(line_index_builds(edit), 5);

        // Multi-cursor ops invalidate.
        load(edit, "foo x\nfoo y", false);
        let _ = line_count(edit);
        let before_multi = line_index_builds(edit);
        select(edit, 0, 0, false);
        add_next_occurrence(edit);
        add_next_occurrence(edit);
        message(edit, WM_KEYDOWN, VK_RETURN as usize, 0);
        assert_eq!(line_count(edit), 4);
        assert_eq!(line_index_builds(edit), before_multi + 1);

        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn extract_nul_terminated_utf16_enforces_bounds_and_terminator() {
        assert_eq!(extract_nul_terminated_utf16(&[]), None);
        assert_eq!(
            extract_nul_terminated_utf16(&[b'a' as u16, b'b' as u16]),
            None
        );
        assert_eq!(extract_nul_terminated_utf16(&[0]), Some(Vec::new()));
        assert_eq!(
            extract_nul_terminated_utf16(&[b'h' as u16, b'i' as u16, 0, b'z' as u16]),
            Some(vec![b'h' as u16, b'i' as u16])
        );
        let mut emoji: Vec<u16> = "a😀\r\nb".encode_utf16().collect();
        assert_eq!(extract_nul_terminated_utf16(&emoji), None);
        emoji.push(0);
        emoji.push(b'!' as u16);
        assert_eq!(
            extract_nul_terminated_utf16(&emoji),
            Some("a😀\r\nb".encode_utf16().collect())
        );
    }

    #[test]
    fn multi_cursor_cut_routes_preserve_text_and_selections_on_clipboard_failure() {
        let doc: Vec<u16> = "alpha one\ralpha two".encode_utf16().collect();
        let initial_cursors = Cursors {
            sels: vec![Sel::range(0, 5), Sel::range(10, 15)],
            whole_word: false,
            preferred_col: None,
        };
        let routes = [
            (WM_CUT, 0usize, false, false, false, false),
            (WM_KEYDOWN, VK_DELETE as usize, false, true, false, false),
            (WM_KEYDOWN, b'X' as usize, true, false, false, true),
        ];

        for &(msg, w, ctrl, shift, alt, expected_swallow) in &routes {
            let cmd = classify_clipboard_cmd(msg, w, ctrl, shift, alt).expect("cut route");
            let mut cursors = initial_cursors.clone();
            let res = execute_clipboard_cmd(cmd, &mut cursors, &doc, || None, |_| false);
            assert!(res.clipboard_failed);
            assert!(res.ops.is_empty());
            assert_eq!(res.swallow_next, expected_swallow);
            assert_eq!(cursors, initial_cursors);
            assert_eq!(multi_cursor::apply_ops(&doc, &res.ops), doc);
        }
    }

    #[test]
    fn multi_cursor_cut_routes_write_clipboard_and_undo_as_single_batch() {
        let doc: Vec<u16> = "alpha one\ralpha two".encode_utf16().collect();
        let initial_cursors = Cursors {
            sels: vec![Sel::range(0, 5), Sel::range(10, 15)],
            whole_word: false,
            preferred_col: None,
        };
        let routes = [
            (WM_CUT, 0usize, false, false, false),
            (WM_KEYDOWN, VK_DELETE as usize, false, true, false),
            (WM_KEYDOWN, b'X' as usize, true, false, false),
        ];

        for &(msg, w, ctrl, shift, alt) in &routes {
            let cmd = classify_clipboard_cmd(msg, w, ctrl, shift, alt).expect("cut route");
            let mut cursors = initial_cursors.clone();
            let mut written = None;
            let res = execute_clipboard_cmd(
                cmd,
                &mut cursors,
                &doc,
                || None,
                |units| {
                    written = Some(units.to_vec());
                    true
                },
            );
            assert!(!res.clipboard_failed);
            assert_eq!(written, Some("alpha\r\nalpha".encode_utf16().collect()));
            assert_eq!(
                multi_cursor::apply_ops(&doc, &res.ops),
                " one\r two".encode_utf16().collect::<Vec<u16>>()
            );
            assert_eq!(cursors.sels, vec![Sel::caret(0), Sel::caret(5)]);
        }

        // Empty selections do not attempt clipboard write or emit failure.
        let mut empty_cursors = Cursors {
            sels: vec![Sel::caret(0), Sel::caret(10)],
            whole_word: false,
            preferred_col: None,
        };
        let mut write_called = false;
        let cut = cut_cursors_with(&mut empty_cursors, &doc, |_| {
            write_called = true;
            false
        });
        assert!(!write_called);
        assert!(!cut.clipboard_failed);
        assert!(cut.ops.is_empty());

        // Applying cut ops on a live RichEdit control undoes as a single undo step.
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        assert!(!edit.is_null());
        load(edit, "alpha one\nalpha two", false);
        select(edit, 0, 0, false);
        assert_eq!(select_all_occurrences(edit), (Outcome::Added, 2));
        let mut live_cursors = take_cursors(edit).unwrap();
        let units = raw_utf16(edit);
        let cut = cut_cursors_with(&mut live_cursors, &units, |_| true);
        assert!(!cut.clipboard_failed);
        apply_cursor_ops(edit, live_cursors, cut.ops);
        assert_eq!(text(edit), " one\n two");
        message(edit, EM_UNDO, 0, 0);
        assert_eq!(text(edit), "alpha one\nalpha two");
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn multi_cursor_paste_handles_empty_unreadable_unterminated_and_terminated() {
        let doc: Vec<u16> = "xx yy".encode_utf16().collect();
        let initial_cursors = Cursors {
            sels: vec![Sel::range(0, 2), Sel::range(3, 5)],
            whole_word: false,
            preferred_col: None,
        };
        let paste_cmd = classify_clipboard_cmd(WM_PASTE, 0, false, false, false).unwrap();

        // Unreadable clipboard (OpenClipboard / GetClipboardData / GlobalLock failed)
        let mut c1 = initial_cursors.clone();
        let r1 = execute_clipboard_cmd(paste_cmd, &mut c1, &doc, || None, |_| false);
        assert!(r1.ops.is_empty());
        assert_eq!(c1, initial_cursors);

        // Empty raw allocation (no NUL)
        let mut c2 = initial_cursors.clone();
        let r2 = execute_clipboard_cmd(
            paste_cmd,
            &mut c2,
            &doc,
            || extract_nul_terminated_utf16(&[]),
            |_| false,
        );
        assert!(r2.ops.is_empty());
        assert_eq!(c2, initial_cursors);

        // NUL-terminated empty string
        let mut c3 = initial_cursors.clone();
        let r3 = execute_clipboard_cmd(
            paste_cmd,
            &mut c3,
            &doc,
            || extract_nul_terminated_utf16(&[0]),
            |_| false,
        );
        assert!(r3.ops.is_empty());
        assert_eq!(c3, initial_cursors);

        // Unterminated payload within GlobalSize extent
        let mut c4 = initial_cursors.clone();
        let unterminated: Vec<u16> = "bad".encode_utf16().collect();
        let r4 = execute_clipboard_cmd(
            paste_cmd,
            &mut c4,
            &doc,
            || extract_nul_terminated_utf16(&unterminated),
            |_| false,
        );
        assert!(r4.ops.is_empty());
        assert_eq!(c4, initial_cursors);

        // Valid NUL-terminated multi-line payload splits one line per cursor
        let mut c5 = initial_cursors.clone();
        let mut valid_multi: Vec<u16> = "11\r\n22".encode_utf16().collect();
        valid_multi.push(0);
        valid_multi.push(b'X' as u16); // trailing garbage after NUL ignored
        let r5 = execute_clipboard_cmd(
            paste_cmd,
            &mut c5,
            &doc,
            || extract_nul_terminated_utf16(&valid_multi),
            |_| false,
        );
        assert_eq!(
            multi_cursor::apply_ops(&doc, &r5.ops),
            "11 22".encode_utf16().collect::<Vec<u16>>()
        );

        // Valid NUL-terminated single-line payload inserts at every cursor
        let mut c6 = initial_cursors;
        let valid_single = wide("ok");
        let r6 = execute_clipboard_cmd(
            paste_cmd,
            &mut c6,
            &doc,
            || extract_nul_terminated_utf16(&valid_single),
            |_| false,
        );
        assert_eq!(
            multi_cursor::apply_ops(&doc, &r6.ops),
            "ok ok".encode_utf16().collect::<Vec<u16>>()
        );
    }

    #[test]
    fn clipboard_failure_posts_wm_app_clipboard_failed_to_parent() {
        assert_eq!(WM_APP_CLIPBOARD_FAILED, WM_APP + 0x55);
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        assert!(!edit.is_null());
        notify_clipboard_failed(edit);
        let mut msg: MSG = unsafe { zeroed() };
        let got = unsafe {
            PeekMessageW(
                &mut msg,
                host,
                WM_APP_CLIPBOARD_FAILED,
                WM_APP_CLIPBOARD_FAILED,
                PM_REMOVE,
            )
        };
        assert_ne!(got, 0);
        assert_eq!(msg.message, WM_APP_CLIPBOARD_FAILED);
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn can_undo_can_redo_and_selection_copy_stats_track_single_and_multi_cursor() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        load(edit, "alpha beta alpha", false);
        assert!(!can_undo(edit));
        assert!(!can_redo(edit));
        assert!(!has_selection(edit));
        assert_eq!(selection_copy_stats(edit), (0, 1));

        // Single-cursor edit enables Undo, then Undo enables Redo.
        select(edit, 6, 10, false);
        assert!(has_selection(edit));
        assert_eq!(selection_copy_stats(edit), (4, 1));
        replace(edit, "gamma");
        assert!(can_undo(edit));
        assert!(!can_redo(edit));
        message(edit, EM_UNDO, 0, 0);
        assert!(can_redo(edit));

        // Multi-cursor selections report aggregate character count and cursor count.
        select(edit, 0, 5, false); // "alpha"
        let (_, count) = add_next_occurrence(edit);
        assert_eq!(count, 2);
        assert!(has_selection(edit));
        assert_eq!(selection_copy_stats(edit), (10, 2));

        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn right_click_preserves_multi_cursor_and_wm_clear_deletes_all_selections() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        load(edit, "foo bar foo", false);
        select(edit, 0, 3, false); // "foo"
        let (_, count) = add_next_occurrence(edit);
        assert_eq!(count, 2);

        // Right-clicking does not collapse active multi-cursors.
        message(edit, WM_RBUTTONDOWN, 0, 0);
        assert_eq!(cursor_count(edit), 2);
        assert!(has_selection(edit));

        // WM_CLEAR deletes all multi-cursor selections atomically.
        message(edit, WM_CLEAR, 0, 0);
        assert_eq!(text(edit), " bar ");
        assert!(!has_selection(edit));

        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn bl027_bl028_bl029_bl030_brackets_occurrences_and_visual_aids() {
        // BL-027: Matching brackets handle nesting and unmatched delimiters.
        let units: Vec<u16> = "fn f(a[0]) { return (1 + 2); }".encode_utf16().collect();
        assert_eq!(find_matching_bracket(&units, 4), Some((4, 9))); // '(' -> ')'
        assert_eq!(find_matching_bracket(&units, 9), Some((4, 9))); // ')' -> '('
        assert_eq!(find_matching_bracket(&units, 6), Some((6, 8))); // '[' -> ']'
        assert_eq!(find_matching_bracket(&units, 11), Some((11, 29))); // '{' -> '}'
        let unmatched: Vec<u16> = "fn f(a[0]".encode_utf16().collect();
        assert_eq!(find_matching_bracket(&unmatched, 4), None);

        // BL-028: Selection occurrences exclude primary selection, cap at max_hits, ignore multiline/whitespace.
        let occ_units: Vec<u16> = "foo bar foo baz foo".encode_utf16().collect();
        assert_eq!(
            find_selection_occurrences(&occ_units, 0, 3, 10),
            vec![(8, 11), (16, 19)]
        );
        assert_eq!(
            find_selection_occurrences(&occ_units, 0, 3, 1),
            vec![(8, 11)]
        );
        assert!(find_selection_occurrences(&occ_units, 3, 4, 10).is_empty()); // whitespace only

        // Jump matching bracket in a live RichEdit control.
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        load(edit, "{ a: [1, 2] }", false);
        select(edit, 0, 0, false);
        assert!(jump_matching_bracket(edit));
        assert_eq!(selection(edit).start, 12);
        assert!(jump_matching_bracket(edit));
        assert_eq!(selection(edit).start, 0);

        // BL-029 / BL-030: toggling visual aids does not mutate document text.
        set_visual_aids(
            edit,
            VisualAids {
                highlight_current_line: true,
                show_whitespace: true,
                highlight_brackets: true,
                highlight_occurrences: true,
            },
        );
        assert_eq!(text(edit), "{ a: [1, 2] }");
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn changed_span_is_minimal_and_keeps_pairs_whole() {
        let units = |text: &str| text.encode_utf16().collect::<Vec<_>>();
        let span = |old: &str, new: &str| {
            changed_span(&units(old), &units(new)).map(|c| (c.start, c.old_end, c.new_end))
        };
        assert_eq!(span("same", "same"), None);
        assert_eq!(span("", "ab"), Some((0, 0, 2)));
        assert_eq!(span("ab", ""), Some((0, 2, 0)));
        assert_eq!(span("one two", "one 2 two"), Some((4, 4, 6)));
        assert_eq!(span("aaa", "aaaa"), Some((3, 3, 4)));
        assert_eq!(span("a\rb\rc", "a\rc"), Some((2, 4, 2)));
        // The two emoji share their first unit, the last two their second one.
        assert_eq!(span("x😀y", "x😁y"), Some((1, 3, 3)));
        assert_eq!(span("x\u{1F600}y", "x\u{1FA00}y"), Some((1, 3, 3)));
        assert_eq!(span("😀", "😀😀"), Some((2, 2, 4)));
    }

    #[test]
    fn replace_text_keeps_rtf_source_breaks_and_nul_free_text_exact() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        let texts = [
            "one\ntwo\n",
            "one\n{\\rtf1\\ansi {\\b x}}\ntwo\n",
            "{\\rtf1 all}",
            "",
            "\n\n😀\n",
            "\n😁\n\n",
            "crlf\r\nmixed\n",
        ];
        load(edit, texts[0], false);
        for text_now in &texts[1..] {
            let before = text(edit);
            select(edit, 1, 1, false);
            assert!(replace_text(edit, text_now));
            assert_eq!(text(edit), text_now.replace("\r\n", "\n"));
            message(edit, EM_UNDO, 0, 0);
            assert_eq!(text(edit), before);
            message(edit, REDO, 0, 0);
            assert!(!replace_text(edit, text_now));
        }
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn the_first_joined_character_in_an_editor_can_be_undone() {
        let host = test_host();
        let mut bad = Vec::new();
        for (old, new) in [
            ("cafe one\ncafe two\n", "cafe\u{301} one\ncafe\u{301} two\n"),
            ("I ❤ you", "I ❤\u{fe0f} you"),
            ("a\nb", "ae\u{301}\nb"),
            ("ab cd", "ab ไทย cd"),
            ("ab cd", "ab שלום cd"),
            ("ab cd", "ab कि cd"),
        ] {
            // Only a control that never held such text shows the fault.
            let edit = create(host, null_mut(), null_mut());
            load(edit, old, false);
            // The second round must keep the history that the first one made.
            replace_text(edit, new);
            replace_text(edit, old);
            replace_text(edit, new);
            let mut seen = vec![text(edit)];
            for step in [EM_UNDO, EM_UNDO, EM_UNDO, REDO, REDO, REDO] {
                message(edit, step, 0, 0);
                seen.push(text(edit));
            }
            if seen != [new, old, new, old, new, old, new] {
                bad.push((new, seen));
            }
            unsafe { DestroyWindow(edit) };
        }
        unsafe { DestroyWindow(host) };
        assert_eq!(bad, []);
    }

    #[test]
    fn replace_text_is_exact_around_joined_characters() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        let mut bad = Vec::new();
        let mut check = |old: &str, new: &str, caret: i32| {
            load(edit, old, false);
            select(edit, caret, caret, false);
            replace_text(edit, new);
            let replaced = raw_utf16(edit);
            let single = |at| unit_at(edit, at as i32);
            if (0..replaced.len()).any(|at| single(at) != Some(replaced[at])) {
                bad.push((old.to_owned(), new.to_owned(), -1));
            }
            message(edit, EM_UNDO, 0, 0);
            let undone = raw_utf16(edit);
            message(edit, REDO, 0, 0);
            let units = |text: &str| normalize_breaks(&text.encode_utf16().collect::<Vec<_>>());
            if replaced != units(new) || undone != units(old) || raw_utf16(edit) != replaced {
                bad.push((old.to_owned(), new.to_owned(), caret));
            }
        };
        for (old, new) in [
            ("dev 👩\u{200d}💻 end", "dev 👩\u{200d}🔬 end"),
            ("x❤\u{fe0f}y", "x❤y"),
            ("x👍🏽y", "x👍y"),
            ("x👩\u{200d}💻y", "x👩y"),
            ("1\u{fe0f}\u{20e3} a", "2\u{fe0f}\u{20e3} a"),
            ("🇧", "🏽1"),
            ("\n\u{fe0f}a", "\n\n\u{fe0f}a"),
        ] {
            check(old, new, 0);
            check(old, new, 1);
        }
        // Neighbours that RichEdit may treat as one character, in every kind of order.
        let parts = [
            "a",
            "1",
            " ",
            "\n",
            "\t",
            "👩",
            "\u{200d}",
            "💻",
            "❤",
            "\u{fe0f}",
            "🏽",
            "\u{20e3}",
            "🇬",
            "🇧",
            "\u{301}",
            "\u{1112}",
            "\u{1161}",
            "\u{11ab}",
            "한",
            "क",
            "\u{94d}",
            "ष",
            "\u{E0067}",
            "\u{E007F}",
            "א",
            "\u{5b8}",
            "世",
            "й",
            "か",
            "\u{3099}",
            "\u{600}",
        ];
        let mut seed = 7u32;
        let mut random = |limit: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as usize % limit
        };
        for _ in 0..1500 {
            let mut list: Vec<&str> = (0..random(9)).map(|_| parts[random(parts.len())]).collect();
            let old = list.concat();
            let at = random(list.len() + 1);
            let end = at + random(list.len() - at + 1).min(2);
            let new = (0..random(3)).map(|_| parts[random(parts.len())]);
            list.splice(at..end, new.collect::<Vec<_>>());
            check(
                &old,
                &list.concat(),
                random(old.encode_utf16().count() + 1) as i32,
            );
        }
        unsafe { DestroyWindow(host) };
        assert!(
            bad.is_empty(),
            "{} wrong, first {:?}",
            bad.len(),
            &bad[..bad.len().min(5)]
        );
    }

    #[test]
    fn bl066_diff_rows_follow_wrapping_and_scrolling() {
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        unsafe { MoveWindow(edit, 0, 0, 300, 100, 0) };
        set_view(edit, true, 100);
        let long = "word ".repeat(60);
        load(edit, &format!("one\n{long}\nthree\nfour"), false);
        let band = |kind, start, end| DiffBand { kind, start, end };
        set_diff_bands(
            edit,
            vec![band(DiffKind::Changed, 2, 3), band(DiffKind::Removed, 4, 5)],
        );
        let line_top = |line| {
            let start = line_offset(edit, true, line).unwrap();
            char_pos(edit, start as usize).y
        };
        let rows = visible_diff_rows(edit, 10_000);
        let changed: Vec<_> = rows.iter().filter(|r| r.0 == DiffKind::Changed).collect();
        assert!(changed.len() > 2, "{rows:?}");
        assert_eq!(changed[0].1, line_top(2));
        assert!(changed.windows(2).all(|pair| pair[0].2 == pair[1].1));
        assert_eq!(changed.last().unwrap().2, line_top(3));
        let removed = rows.last().unwrap();
        assert_eq!((removed.0, removed.1), (DiffKind::Removed, line_top(4)));
        assert!(removed.2 > removed.1);

        // Scrolled into the middle of the wrapped line.
        message(edit, EM_LINESCROLL, 0, 2);
        let scrolled = visible_diff_rows(edit, 10_000);
        assert_eq!(scrolled.len(), rows.len() - 1);
        assert_eq!(scrolled[0].0, DiffKind::Changed);

        // Colours leave the text, its undo history and the unsaved state alone.
        assert!(!dirty(edit) && !can_undo(edit));
        assert_eq!(
            ink(edit, 0, 5),
            Some(crate::highlight::default_color(false))
        );
        set_diff_bands(edit, Vec::new());
        assert!(visible_diff_rows(edit, 10_000).is_empty());
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn bl066_diff_rows_are_painted_in_both_themes() {
        use windows_sys::Win32::Graphics::Gdi::GetPixel;
        let host = test_host();
        let edit = create(host, null_mut(), null_mut());
        unsafe {
            SetWindowPos(
                host,
                null_mut(),
                0,
                0,
                340,
                240,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
            MoveWindow(edit, 0, 0, 300, 200, 0);
        }
        load(edit, "one\ntwo\nthree", false);
        set_visual_aids(
            edit,
            VisualAids {
                highlight_current_line: false,
                ..VisualAids::default()
            },
        );
        let top = |line: i32| char_pos(edit, line_offset(edit, true, line).unwrap() as usize).y;
        for dark in [false, true] {
            let paper = crate::chrome::Palette::for_theme(dark).paper;
            set_background(edit, paper, dark);
            let mut client = RECT::default();
            let sample = |kind: Option<DiffKind>| unsafe {
                let dc = GetDC(edit);
                let mem = CreateCompatibleDC(dc);
                let bitmap = CreateCompatibleBitmap(dc, 300, 200);
                let old = SelectObject(mem, bitmap as _);
                let brush = CreateSolidBrush(paper);
                FillRect(
                    mem,
                    &RECT {
                        left: 0,
                        top: 0,
                        right: 300,
                        bottom: 200,
                    },
                    brush,
                );
                let bands = kind.map(|kind| DiffBand {
                    kind,
                    start: 2,
                    end: 3,
                });
                set_diff_bands(edit, bands.into_iter().collect());
                let aids = subclass_state(edit).unwrap().visual_aids;
                draw_visual_overlays(edit, mem, aids, dark, None, &[], false);
                let colors = [1, 2, 3].map(|line| GetPixel(mem, 250, top(line) + 3));
                SelectObject(mem, old);
                DeleteObject(bitmap as _);
                DeleteObject(brush as _);
                DeleteDC(mem);
                ReleaseDC(edit, dc);
                colors
            };
            unsafe { GetClientRect(edit, &mut client) };
            assert!(client.bottom > top(3));
            let plain = sample(None);
            assert_eq!(plain, [paper; 3]);
            let mut seen = vec![paper];
            for kind in [DiffKind::Changed, DiffKind::Removed, DiffKind::Added] {
                let colors = sample(Some(kind));
                assert_eq!([colors[0], colors[2]], [paper; 2]);
                assert!(!seen.contains(&colors[1]), "{kind:?} dark: {dark}");
                seen.push(colors[1]);
            }
        }
        unsafe { DestroyWindow(host) };
    }

    /// Edits a control that never held a character that changes RichEdit for good, then checks that
    /// everything can be undone and redone.
    #[test]
    fn bl086_the_first_accent_or_emoji_keeps_the_undo_steps() {
        type Bring = fn(HWND, &str);
        fn type_text(edit: HWND, text: &str) {
            for unit in text.encode_utf16() {
                message(edit, WM_CHAR, unit as usize, 0);
            }
        }
        /// Other programs, such as the clipboard history, can have the clipboard open for a moment.
        fn paste(edit: HWND, text: &str) {
            let units: Vec<u16> = text.encode_utf16().collect();
            let before = self::text(edit);
            for _ in 0..40 {
                if set_clipboard_text(edit, &units) {
                    message(edit, WM_PASTE, 0, 0);
                    if self::text(edit) != before {
                        break;
                    }
                }
                answer_messages();
            }
        }
        fn whole(edit: HWND, text: &str) {
            let now = self::text(edit);
            assert!(replace_text(edit, &format!("{text}{now}{text}")));
        }
        fn cursors(edit: HWND, text: &str) {
            select(edit, 0, 3, false);
            assert_eq!(add_next_occurrence(edit).1, 2);
            let mut cursors = take_cursors(edit).unwrap();
            let units = || Some(text.encode_utf16().collect());
            let ops = paste_cursors_with(&mut cursors, units);
            apply_cursor_ops(edit, cursors, ops);
            clear_cursors(edit);
            let end = selection(edit).end;
            select(edit, end, end, false);
        }
        fn ime(edit: HWND, text: &str) {
            for unit in text.encode_utf16() {
                message(edit, WM_IME_CHAR, unit as usize, 0);
            }
        }
        fn drop(edit: HWND, text: &str) {
            assert!(take_drop(edit, text.encode_utf16().collect()));
            answer_messages();
        }
        let host = shown_host();
        let mut wrong = Vec::new();
        let ways: [(&str, Bring); 7] = [
            ("type", type_text),
            ("paste", paste),
            ("replace", replace),
            ("whole", whole),
            ("cursors", cursors),
            ("ime", ime),
            ("drop", drop),
        ];
        for (name, bring) in ways {
            for mark in ["e\u{301}", "❤\u{fe0f}", "ไทย", "שלום", "कि", "\u{1e900}"]
            {
                for steps_before in [0, 3] {
                    let edit = shown_edit(host, false, "one two one\nnext");
                    let mut seen = vec![text(edit)];
                    for at in 0..steps_before {
                        select(edit, 11, 11, false);
                        replace(edit, &format!("<{at}>"));
                        seen.push(text(edit));
                    }
                    message(edit, EM_SETMODIFY, 0, 0);
                    select(edit, 4, 4, false);
                    message(edit, STOP_GROUP_TYPING, 0, 0);
                    // Each character can be a step.
                    if matches!(name, "type" | "ime") {
                        for part in mark.chars() {
                            bring(edit, &part.to_string());
                            seen.push(text(edit));
                        }
                    } else {
                        bring(edit, mark);
                        seen.push(text(edit));
                    }
                    let brought = seen.last().unwrap().contains(mark);
                    let modified = dirty(edit);
                    let took_over = !records_natively(edit);
                    // Typing the letter that the mark goes on is a step as well.
                    let letter = !mark.encode_utf16().next().is_some_and(changes_rich_edit);
                    let typed = matches!(name, "type" | "ime");
                    let to_keep = steps_before > 0 || (typed && letter);
                    // An ordinary edit afterwards.
                    select(edit, 0, 0, false);
                    replace(edit, "z");
                    seen.push(text(edit));
                    let checked = walk(edit, &seen);
                    if !brought || !modified || took_over != to_keep || checked.is_err() {
                        wrong.push((
                            name,
                            mark,
                            steps_before,
                            brought,
                            modified,
                            took_over,
                            checked,
                        ));
                    }
                    unsafe { DestroyWindow(edit) };
                }
            }
        }
        unsafe { DestroyWindow(host) };
        assert!(wrong.is_empty(), "{} wrong: {wrong:#?}", wrong.len());

        /// Like `check_history`, but RichEdit's own undo may select what it brought back.
        fn walk(edit: HWND, seen: &[String]) -> Result<(), String> {
            for (command, end) in [(EM_UNDO, 0), (REDO, seen.len() - 1), (EM_UNDO, 0)] {
                for step in 0..seen.len() * 2 {
                    message(edit, command, 0, 0);
                    let now = text(edit);
                    if !seen.contains(&now) {
                        return Err(format!("{command} {step}: {now:?}"));
                    }
                }
                if text(edit) != seen[end] {
                    return Err(format!("{command} ends at {:?}", text(edit)));
                }
            }
            Ok(())
        }
    }

    #[test]
    fn bl086_rich_edit_keeps_the_history_where_nothing_is_lost() {
        let host = shown_host();
        for (body, typed, native) in [
            // Characters that change nothing, and a control that has already changed.
            ("one", "é→€😀世👍🏽", true),
            ("cafe\u{301}", "e\u{301}", true),
            ("one", "e\u{301}", false),
        ] {
            let edit = shown_edit(host, false, body);
            replace(edit, "first ");
            replace(edit, typed);
            assert_eq!(records_natively(edit), native, "{typed}");
            let mut steps = 0;
            while can_undo(edit) {
                message(edit, EM_UNDO, 0, 0);
                steps += 1;
            }
            assert_eq!((text(edit).as_str(), steps), (body, 2), "{typed}");
            // Once everything is undone, RichEdit takes over again, for good.
            replace(edit, "e\u{301}");
            replace(edit, "x");
            assert!(records_natively(edit), "{typed}");
            unsafe { DestroyWindow(edit) };
        }
        unsafe { DestroyWindow(host) };
    }

    #[test]
    fn bl086_taking_over_the_steps_keeps_colours_and_view() {
        use crate::document::Language;
        let host = shown_host();
        let body = "fn item(x: u32) -> u32 { 12 } // note\n".repeat(400);
        let edit = shown_edit(host, false, &body);
        for _ in 0..5 {
            select(edit, 0, 0, false);
            replace(edit, "let a = 1;\n");
        }
        let at = 6_000;
        select(edit, at, at, true);
        let now = text(edit);
        let spans = crate::highlight::tokenize(Language::Rust, &now, false);
        apply_highlights(edit, &spans, crate::highlight::COLOR_DEFAULT);
        settle_colours(edit);
        let top = view_place(edit);
        start_history(edit);
        settle(edit);
        settle_colours(edit);
        let (shown, wrong) = check_colours(edit, &spans, crate::highlight::COLOR_DEFAULT);
        assert!(shown > 0);
        assert_eq!(wrong, []);
        assert_eq!(text(edit), now);
        assert_eq!(view_place(edit), top);
        assert_eq!(selection(edit), Selection { start: at, end: at });
        assert!(line_index_is_right(edit));
        unsafe { DestroyWindow(edit) };
        unsafe { DestroyWindow(host) };
    }
}
