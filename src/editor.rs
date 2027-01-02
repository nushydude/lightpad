mod cursors;
mod history;
mod ink;
mod line_index;
mod overlays;
mod preview;
mod sync;
#[cfg(test)]
mod tests;
mod tom;

use std::{
    ffi::OsStr,
    mem::{size_of, zeroed},
    os::windows::ffi::OsStrExt,
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{HFONT, InvalidateRect},
    System::DataExchange::IsClipboardFormatAvailable,
    UI::{
        Controls::*,
        Input::KeyboardAndMouse::{
            GetDoubleClickTime, GetKeyState, GetKeyboardLayout, MAPVK_VK_TO_VSC, MapVirtualKeyExW,
            ReleaseCapture, SetCapture, SetFocus, ToUnicodeEx, VK_BACK, VK_CONTROL, VK_DELETE,
            VK_INSERT, VK_MENU, VK_OEM_PLUS, VK_RETURN, VK_SHIFT, VK_TAB,
        },
        WindowsAndMessaging::*,
    },
};

use crate::edit_history::EditKind;

#[cfg(not(test))]
use cursors::clipboard_text;
use cursors::{
    CursorState, handle_multi_cursor, multi_cursor_snapshot, show_primary, store_cursors,
};
use history::{
    DRAG_SOURCE, Edit, HistoryState, Recording, UNDO_LIMIT, delete_quickly, finish_ime_composition,
    handle_history, insert_dropped, is_alt_backspace, prepare_drag, prepare_ime_composition,
    record_message, record_unannounced, report_deletion,
};
use ink::{COLOR_TIMER, color_visible, invalidate_ink_view, queue_colors};
use line_index::{LineIndex, LineIndexState, invalidate_line_index, with_line_index};
use overlays::{
    OverlayState, char_pos, destroy_diagnostic_tooltip, handle_overlay_mouse_leave,
    handle_overlay_mouse_move, hide_diagnostic_tooltip, invalidate_find_highlights,
    overlay_line_height, paint_with_cursors, units_around,
};
use preview::{SFF_SELECTION, STREAM_IN, stream_plain};
use sync::{
    SyncState, begin_typing, end_typing, is_mirror, is_simple_utf16_unit, logical_line_start,
    read_line_slice, triggers_shaping_mode,
};
use tom::{BASE_EVENT_MASK, InvalidateOnDrop, RedrawEventGuard, SuppressState, TomFreezeGuard};

pub use cursors::{
    add_cursor_vertical, add_next_occurrence, box_select_step, clear_cursors, cursor_count,
    has_box_selection, remove_last_cursor, select_all_occurrences, skip_occurrence,
};
#[cfg(test)]
pub use cursors::{clipboard_text, set_clipboard_text};
pub use history::{records_drops, take_drop};
pub use ink::{apply_highlights, restore_default_ink};
#[cfg(test)]
pub use ink::{check_colors, ink, settle_colors};
#[cfg(test)]
pub use line_index::line_index_is_right;
#[cfg(test)]
pub use overlays::diff_bands;
pub use overlays::{
    DiagnosticSpan, VisualAids, align_diff_pair, diff_tick_positions, jump_matching_bracket,
    refresh_selection_overlays, set_diagnostic_spans, set_diff_bands, set_diff_inline,
    set_find_query, set_visual_aids,
};
pub use preview::{
    EN_LINK, EnLink, create_preview, render_preview, scroll_preview_to, sync_preview_scroll,
};
#[cfg(test)]
pub use sync::unit_at;
pub use sync::{
    Change, Mirrored, make_mirror, mirror, replace_text, restore_view, text_edited, view_state,
};

pub(super) const EX_GET_SEL: u32 = WM_USER + 52;
pub(super) const EX_LIMIT_TEXT: u32 = WM_USER + 53;
pub(super) const EX_LINE_FROM_CHAR: u32 = WM_USER + 54;
pub(super) const EX_SET_SEL: u32 = WM_USER + 55;
pub(super) const GET_OLE_INTERFACE: u32 = WM_USER + 60;
pub(super) const PASTE_SPECIAL: u32 = WM_USER + 64;
pub(super) const SET_BACKGROUND: u32 = WM_USER + 67;
pub(super) const SET_CHAR_FORMAT: u32 = WM_USER + 68;
pub(super) const GET_EVENT_MASK: u32 = WM_USER + 59;
pub(super) const SET_EVENT_MASK: u32 = WM_USER + 69;
pub(super) const SET_TARGET: u32 = WM_USER + 72;
pub(super) const GET_TEXT_RANGE: u32 = WM_USER + 75;
pub(super) const FIND_WORD_BREAK: u32 = WM_USER + 76;
pub(super) const SET_UNDO_LIMIT: u32 = WM_USER + 82;
pub const REDO: u32 = WM_USER + 84;
pub(super) const CAN_REDO: u32 = WM_USER + 85;
pub(super) const STOP_GROUP_TYPING: u32 = WM_USER + 88;
pub(super) const SET_TEXT_MODE: u32 = WM_USER + 89;
pub(super) const GET_TEXT: u32 = WM_USER + 94;
pub(super) const GET_TEXT_LENGTH: u32 = WM_USER + 95;
pub(super) const SET_TEXT: u32 = WM_USER + 97;
#[cfg(test)]
pub(super) const FIND_TEXT: u32 = WM_USER + 124;
pub(super) const GET_SCROLL_POS: u32 = WM_USER + 221;
pub(super) const SET_SCROLL_POS: u32 = WM_USER + 222;
pub(super) const GET_ZOOM: u32 = WM_USER + 224;
pub(super) const SET_ZOOM: u32 = WM_USER + 225;
pub const SEL_CHANGE: u32 = 0x0702;
pub const WM_APP_CLIPBOARD_FAILED: u32 = WM_APP + 0x55;
/// Sent to an editor by itself, at the position in `WPARAM`.
pub(super) const INSERT_DROPPED: u32 = WM_APP + 0x58;
pub(super) const SUBCLASS_PROP: *const u16 = windows_sys::w!("LightpadEditSubclass");

#[derive(Default)]
struct ClickState {
    last_dblclk_time: u32,
    last_dblclk_pt: POINT,
    has_dblclk: bool,
    swallow_lbutton_up: bool,
}

struct EditSubclassState {
    orig_proc: WNDPROC,
    /// Keeps the OLE drop callback alive and refcounted while the control exists.
    _drops: crate::ole_drop::CallbackHandle,
    click: ClickState,
    cursor: CursorState,
    lines: LineIndexState,
    sync: SyncState,
    history: HistoryState,
    overlay: OverlayState,
    suppress: SuppressState,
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
        destroy_diagnostic_tooltip(hwnd);
        let state = unsafe { Box::from_raw(raw_ptr) };
        unsafe {
            RemovePropW(hwnd, SUBCLASS_PROP);
            let orig_raw = state.orig_proc.map_or(0, |f| f as usize as isize);
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, orig_raw);
            return CallWindowProcW(state.orig_proc, hwnd, msg, w, l);
        }
    }

    let Some(orig_proc) = with_state(hwnd, |state| state.orig_proc) else {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    };
    if msg == WM_PAINT {
        let result = unsafe { paint_with_cursors(hwnd, orig_proc, w, l) };
        queue_colors(hwnd);
        return result;
    }
    if msg == WM_TIMER && w == COLOR_TIMER {
        unsafe { KillTimer(hwnd, COLOR_TIMER) };
        color_visible(hwnd);
        return 0;
    }
    if msg == INSERT_DROPPED {
        insert_dropped(hwnd, w as i32);
        return 0;
    }
    if let Some(result) = handle_multi_cursor(hwnd, msg, w) {
        return result;
    }
    match msg {
        WM_IME_STARTCOMPOSITION => prepare_ime_composition(hwnd),
        WM_IME_ENDCOMPOSITION | WM_KILLFOCUS => finish_ime_composition(hwnd),
        _ => {}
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
        with_state(hwnd, |state| {
            state.sync.run = None;
        });
    }
    if mutates_text {
        invalidate_line_index(hwnd);
        invalidate_find_highlights(hwnd);
    }

    if let Some(result) = unsafe { dispatch_subclass_event(hwnd, orig_proc, msg, w, l) } {
        return result;
    }

    if msg == WM_CHAR && is_mirror(hwnd) && unsafe { handle_mirror_char(hwnd, orig_proc, w, l) } {
        return 0;
    }

    // Handling a key sends other messages through here, which must leave `typing` alone.
    if typing {
        begin_typing(hwnd);
    }
    let mouse = matches!(msg, WM_LBUTTONDOWN | WM_MOUSEMOVE | WM_LBUTTONUP | WM_TIMER);
    let prev_drag_source = DRAG_SOURCE.get();
    if mouse && prev_drag_source.is_null() {
        DRAG_SOURCE.set(hwnd);
    }
    let result = unsafe { CallWindowProcW(orig_proc, hwnd, msg, w, l) };
    DRAG_SOURCE.set(prev_drag_source);
    if msg == WM_SIZE {
        apply_deferred_wrap(hwnd);
    }
    if mouse {
        record_unannounced(hwnd);
    }
    if typing {
        end_typing(hwnd);
    }
    if mutates_text {
        invalidate_line_index(hwnd);
        invalidate_find_highlights(hwnd);
    }
    result
}

unsafe fn dispatch_subclass_event(
    hwnd: HWND,
    orig_proc: WNDPROC,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> Option<LRESULT> {
    match msg {
        WM_LBUTTONDBLCLK => {
            let pt = point_from_lparam(l);
            let now = unsafe { GetMessageTime() as u32 };
            with_state(hwnd, |state| {
                let click = &mut state.click;
                click.last_dblclk_time = now;
                click.last_dblclk_pt = pt;
                click.has_dblclk = true;
                click.swallow_lbutton_up = false;
            });
        }
        WM_LBUTTONDOWN => {
            hide_diagnostic_tooltip(hwnd);
            if unsafe { handle_lbutton_down(hwnd, l) } {
                return Some(0);
            }
        }
        WM_MOUSEMOVE => {
            let (box_dragging, swallow_up) = with_state(hwnd, |state| {
                (state.cursor.box_dragging, state.click.swallow_lbutton_up)
            })
            .unwrap_or((false, false));
            if box_dragging {
                unsafe { handle_box_drag_move(hwnd, l) };
                return Some(0);
            }
            if swallow_up {
                return Some(0);
            }
            let pt = point_from_lparam(l);
            handle_overlay_mouse_move(hwnd, pt.x, pt.y);
        }
        WM_MOUSELEAVE => {
            handle_overlay_mouse_leave(hwnd);
        }
        WM_LBUTTONUP => {
            let (was_box_dragging, swallow_up) = with_state(hwnd, |state| {
                (
                    std::mem::take(&mut state.cursor.box_dragging),
                    std::mem::take(&mut state.click.swallow_lbutton_up),
                )
            })
            .unwrap_or((false, false));
            if was_box_dragging {
                unsafe { ReleaseCapture() };
                return Some(0);
            }
            if swallow_up {
                return Some(0);
            }
        }
        WM_CAPTURECHANGED if l != hwnd as LPARAM => {
            // Capture moved elsewhere (e.g. Alt+Tab or system dialog); do not call ReleaseCapture.
            with_state(hwnd, |state| {
                state.cursor.box_dragging = false;
            });
        }
        WM_KEYDOWN
            if w as u16 == VK_RETURN
                && !is_read_only(hwnd)
                && !key_down(VK_CONTROL)
                && !key_down(VK_MENU) =>
        {
            if unsafe { handle_return_keydown(hwnd, orig_proc) } {
                return Some(0);
            }
        }
        WM_PASTE => {
            paste_plain_text(hwnd);
            return Some(0);
        }
        WM_KEYDOWN => {
            let key = w as u16;
            let (ctrl, shift, alt) = (key_down(VK_CONTROL), key_down(VK_SHIFT), key_down(VK_MENU));
            let paste = is_rich_paste(key, ctrl, shift, alt);
            if paste {
                paste_plain_text(hwnd);
            }
            if paste || is_format_shortcut(key, ctrl, shift, alt) {
                with_state(hwnd, |state| {
                    state.cursor.swallow_char = (b'A' as u16..=b'Z' as u16).contains(&key);
                });
                return Some(0);
            }
        }
        WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_KILLFOCUS => {
            hide_diagnostic_tooltip(hwnd);
            let release = with_state(hwnd, |state| {
                state.click.has_dblclk = false;
                state.click.swallow_lbutton_up = false;
                std::mem::take(&mut state.cursor.box_dragging)
            })
            .unwrap_or(false);
            if release {
                unsafe { ReleaseCapture() };
            }
        }
        WM_CONTEXTMENU => {
            let parent = unsafe { GetParent(hwnd) };
            if !parent.is_null() {
                unsafe { SendMessageW(parent, WM_CONTEXTMENU, hwnd as WPARAM, l) };
                return Some(0);
            }
        }
        _ => {}
    }
    None
}

fn line_and_visual_col_at(
    hwnd: HWND,
    char_u16: usize,
    tab_width: usize,
) -> ((usize, usize), usize) {
    let (line_0based, line_start, clamped) = with_line_index(hwnd, |index| {
        let clamped = char_u16.min(index.len as usize);
        let (line_1based, _) = index.logical_caret(clamped);
        let line_0based = (line_1based - 1).max(0) as usize;
        let line_start = index.starts[line_0based] as usize;
        (line_0based, line_start, clamped)
    });
    if line_start >= clamped {
        return ((line_0based, 0), clamped);
    }
    let (base, buf) = match read_line_slice(hwnd, line_start as i32, clamped as i32) {
        Some(units) => (line_start as i32, units),
        None => units_around(hwnd, line_start as i32, clamped as i32),
    };
    let rel_s = (line_start as i32 - base).max(0) as usize;
    let rel_e = (clamped as i32 - base).clamp(rel_s as i32, buf.len() as i32) as usize;
    let (_, col) =
        crate::multi_cursor::line_and_visual_col(&buf[rel_s..rel_e], rel_e - rel_s, tab_width);
    ((line_0based, col), clamped)
}

fn box_select_at(
    hwnd: HWND,
    anchor: (usize, usize),
    active: (usize, usize),
    tab_width: usize,
) -> crate::multi_cursor::Cursors {
    let (anchor_rel, active_rel, band_start, band_end) = with_line_index(hwnd, |index| {
        let last_line = index.starts.len().saturating_sub(1);
        let a_line = anchor.0.min(last_line);
        let b_line = active.0.min(last_line);
        let top = a_line.min(b_line);
        let bottom = a_line.max(b_line);
        let start = index.starts[top] as usize;
        let end = index.starts.get(bottom + 1).copied().unwrap_or(index.len) as usize;
        (a_line - top, b_line - top, start, end)
    });
    let (base, buf) = units_around(hwnd, band_start as i32, band_end as i32);
    let rel_s = (band_start as i32 - base).max(0) as usize;
    let rel_e = (band_end as i32 - base).clamp(rel_s as i32, buf.len() as i32) as usize;
    let mut cursors = crate::multi_cursor::box_select(
        &buf[rel_s..rel_e],
        anchor_rel,
        anchor.1,
        active_rel,
        active.1,
        tab_width,
    );
    for sel in &mut cursors.sels {
        sel.anchor += band_start;
        sel.active += band_start;
    }
    cursors
}

unsafe fn handle_lbutton_down(hwnd: HWND, l: LPARAM) -> bool {
    let pt = point_from_lparam(l);
    if key_down(VK_MENU) && !key_down(VK_CONTROL) && !key_down(VK_SHIFT) {
        unsafe {
            SetFocus(hwnd);
            SetCapture(hwnd);
        }
        let char_u16 = char_from_pos(hwnd, pt) as usize;
        let (anchor, pos) = line_and_visual_col_at(hwnd, char_u16, 4);
        with_state(hwnd, |state| {
            state.cursor.box_anchor = Some(anchor);
            state.cursor.box_active = Some(anchor);
            state.cursor.box_dragging = true;
            state.click.has_dblclk = false;
        });
        select(hwnd, pos as i32, pos as i32, false);
        store_cursors(
            hwnd,
            crate::multi_cursor::Cursors::single(crate::multi_cursor::Sel::caret(pos)),
        );
        return true;
    }
    let now = unsafe { GetMessageTime() as u32 };
    let (max_dx, max_dy, max_dt) = unsafe {
        (
            (GetSystemMetrics(SM_CXDOUBLECLK) / 2).max(4),
            (GetSystemMetrics(SM_CYDOUBLECLK) / 2).max(4),
            GetDoubleClickTime(),
        )
    };
    let is_triple = with_state(hwnd, |state| {
        let click = &mut state.click;
        let hit = click.has_dblclk
            && now.wrapping_sub(click.last_dblclk_time) <= max_dt
            && (pt.x - click.last_dblclk_pt.x).abs() <= max_dx
            && (pt.y - click.last_dblclk_pt.y).abs() <= max_dy;
        click.has_dblclk = false;
        if hit {
            click.swallow_lbutton_up = true;
        }
        hit
    })
    .unwrap_or(false);
    if is_triple {
        unsafe { SetFocus(hwnd) };
        let char_u16 = char_from_pos(hwnd, pt);
        let body = text(hwnd);
        let byte_pos = crate::search::utf16_to_byte(&body, char_u16);
        let sel = selection(hwnd);
        let cur_sel = (
            crate::search::utf16_to_byte(&body, sel.start),
            crate::search::utf16_to_byte(&body, sel.end),
        );
        let (s_byte, e_byte) = crate::edit_ops::triple_click_range(&body, byte_pos, cur_sel);
        let s_u16 = crate::search::byte_to_utf16(&body, s_byte);
        let e_u16 = crate::search::byte_to_utf16(&body, e_byte);
        select(hwnd, s_u16, e_u16, false);
        return true;
    }
    prepare_drag(hwnd, pt);
    false
}

unsafe fn handle_box_drag_move(hwnd: HWND, l: LPARAM) {
    let pt = point_from_lparam(l);
    let char_u16 = char_from_pos(hwnd, pt) as usize;
    let (active, _) = line_and_visual_col_at(hwnd, char_u16, 4);
    let Some((changed, anchor)) = with_state(hwnd, |state| {
        let cursor = &mut state.cursor;
        let changed = cursor.box_active != Some(active);
        cursor.box_active = Some(active);
        (changed, cursor.box_anchor.unwrap_or(active))
    }) else {
        return;
    };
    if changed {
        let cursors = box_select_at(hwnd, anchor, active, 4);
        show_primary(hwnd, &cursors, false);
        store_cursors(hwnd, cursors);
        invalidate_with_parent(hwnd);
    }
}

unsafe fn handle_return_keydown(hwnd: HWND, orig_proc: WNDPROC) -> bool {
    // RichEdit's own Shift+Enter inserts a 0x0B "soft" break, so it is handled here too.
    let shift = key_down(VK_SHIFT);
    let sel = selection(hwnd);
    let limit = sel.start.min(length(hwnd));
    let blank = |unit: u16| unit == b' ' as u16 || unit == b'\t' as u16;
    let mut indent = Vec::new();
    let mut at = logical_line_start(hwnd, limit);
    let mut chunk = 64i32;
    while at < limit {
        let end = (at + chunk).min(limit);
        let Some(slice) = read_line_slice(hwnd, at, end) else {
            break;
        };
        let count = slice.iter().take_while(|&&unit| blank(unit)).count();
        indent.extend_from_slice(&slice[..count]);
        if count < slice.len() {
            break;
        }
        at = end;
        chunk = (chunk * 4).min(4096);
    }
    if !shift && indent.is_empty() {
        return false;
    }
    let mut payload = Vec::with_capacity(indent.len() + 2);
    payload.push(CR);
    payload.extend_from_slice(&indent);
    payload.push(0);
    message(hwnd, STOP_GROUP_TYPING, 0, 0);
    begin_typing(hwnd);
    unsafe { CallWindowProcW(orig_proc, hwnd, EM_REPLACESEL, 1, payload.as_ptr() as isize) };
    end_typing(hwnd);
    message(hwnd, STOP_GROUP_TYPING, 0, 0);
    with_state(hwnd, |state| {
        state.cursor.swallow_char = true;
    });
    true
}

unsafe fn handle_mirror_char(hwnd: HWND, orig_proc: WNDPROC, w: WPARAM, l: LPARAM) -> bool {
    let unit = w as u16;
    if is_high_surrogate(unit) {
        with_state(hwnd, |state| {
            state.sync.high_surrogate = Some(w);
        });
        return true;
    }
    let high = with_state(hwnd, |state| state.sync.high_surrogate.take()).flatten();
    if let Some(high) = high.filter(|_| is_low_surrogate(unit)) {
        // Only the second half reports a change, so the document gets the whole character.
        let mask = message(hwnd, GET_EVENT_MASK, 0, 0);
        message(hwnd, SET_EVENT_MASK, 0, 0);
        unsafe { CallWindowProcW(orig_proc, hwnd, WM_CHAR, high, l) };
        message(hwnd, SET_EVENT_MASK, 0, mask);
    }
    false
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
    return HELD_KEYS
        .try_with(|held| held.borrow().contains(&key))
        .unwrap_or(false);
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

pub(super) const TM_RICHTEXT: usize = 2;
pub(super) const SCF_DEFAULT: usize = 0x0000;
pub(super) const SCF_SELECTION: usize = 0x0001;
pub(super) const SCF_ALL: usize = 0x0004;
pub(super) const CFM_COLOR: u32 = 0x4000_0000;
pub(super) const CF_TEXT_CLIP: u32 = 1;
pub(super) const CF_UNICODETEXT: usize = 13;
pub(super) const GTL_PRECISE: u32 = 0x0002;
pub(super) const GTL_NUMCHARS: u32 = 0x0008;
#[cfg(test)]
pub(super) const FR_DOWN: usize = 0x0001;
#[cfg(test)]
pub(super) const FR_MATCHCASE: usize = 0x0004;
pub(super) const UTF16_CODEPAGE: u32 = 1200;

pub const EDIT_LIMIT: usize = 64 * 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    pub start: i32,
    pub end: i32,
}

#[repr(C)]
pub(super) struct TextRange {
    range: Selection,
    text: *mut u16,
}

#[cfg(test)]
#[repr(C)]
pub(super) struct FindText {
    range: Selection,
    text: *const u16,
    found: Selection,
}

#[repr(C, packed(4))]
pub(super) struct GetText {
    byte_length: u32,
    flags: u32,
    codepage: u32,
    default_character: *const u8,
    used_default: *mut i32,
}

#[repr(C)]
pub(super) struct TextOptions {
    flags: u32,
    codepage: u32,
}

#[repr(C)]
pub(super) struct CharFormatW {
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

pub fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain(Some(0)).collect()
}

pub fn message(window: HWND, id: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { SendMessageW(window, id, w, l) }
}

pub(super) fn scroll_pos(control: HWND) -> POINT {
    let mut pt = POINT { x: 0, y: 0 };
    message(control, GET_SCROLL_POS, 0, &mut pt as *mut POINT as isize);
    pt
}

pub(super) fn set_scroll_pos(control: HWND, pt: POINT) {
    message(control, SET_SCROLL_POS, 0, &pt as *const POINT as isize);
}

pub(super) fn point_from_lparam(l: LPARAM) -> POINT {
    POINT {
        x: (l as i16) as i32,
        y: ((l >> 16) as i16) as i32,
    }
}

pub(super) fn char_from_pos(control: HWND, pt: POINT) -> i32 {
    message(control, EM_CHARFROMPOS, 0, &pt as *const POINT as isize).max(0) as i32
}

pub(super) fn read_range_into(control: HWND, start: i32, end: i32, buf: &mut Vec<u16>) -> usize {
    let len = (end - start).max(0) as usize;
    if len == 0 {
        buf.clear();
        return 0;
    }
    buf.resize(len + 1, 0);
    let mut range = TextRange {
        range: Selection { start, end },
        text: buf.as_mut_ptr(),
    };
    (message(control, GET_TEXT_RANGE, 0, &mut range as *mut _ as isize).max(0) as usize).min(len)
}

pub(super) fn read_range(control: HWND, start: i32, end: i32) -> Vec<u16> {
    let mut buf = Vec::new();
    let copied = read_range_into(control, start, end, &mut buf);
    buf.truncate(copied);
    buf
}

pub(super) fn invalidate_parent(control: HWND) {
    let parent = unsafe { GetParent(control) };
    if !parent.is_null() {
        unsafe { InvalidateRect(parent, null(), 0) };
    }
}

pub(super) fn invalidate_with_parent(control: HWND) {
    unsafe { InvalidateRect(control, null(), 0) };
    invalidate_parent(control);
}

pub(super) fn is_high_surrogate(unit: u16) -> bool {
    (0xD800..0xDC00).contains(&unit)
}

pub(super) fn is_low_surrogate(unit: u16) -> bool {
    (0xDC00..0xE000).contains(&unit)
}

pub(super) fn is_safe_slice_boundary(units: &[u16], at: usize) -> bool {
    at == 0
        || at == units.len()
        || (is_simple_utf16_unit(units[at - 1]) && is_simple_utf16_unit(units[at]))
}

/// Collects `(char_start, y)` for every visual row starting from `EM_GETFIRSTVISIBLELINE`
/// whose `y < max_height`, along with `first_visible` and the `y` of the first row past `max_height`.
pub(super) fn collect_visible_rows(
    control: HWND,
    max_height: i32,
) -> (usize, Vec<(usize, i32)>, Option<i32>) {
    let first_vis = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize;
    let mut rows = Vec::with_capacity(48);
    let mut next_y = None;
    for row in first_vis.. {
        let start = message(control, EM_LINEINDEX, row, 0);
        if start < 0 {
            break;
        }
        let y = char_pos(control, start as usize).y;
        if y >= max_height {
            next_y = Some(y);
            break;
        }
        rows.push((start as usize, y));
    }
    (first_vis, rows, next_y)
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
    with_state(control, |state| {
        state.overlay.dark = dark;
    });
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
            _drops: drops,
            click: ClickState::default(),
            cursor: CursorState::default(),
            lines: LineIndexState::default(),
            sync: SyncState::default(),
            history: HistoryState::default(),
            overlay: OverlayState::default(),
            suppress: SuppressState::default(),
        });
        let state_ptr = Box::into_raw(state);
        unsafe { SetPropW(control, SUBCLASS_PROP, state_ptr as HANDLE) };
    }
    control
}

pub fn set_font(control: HWND, font: HFONT) {
    message(control, WM_SETFONT, font as usize, 1);
    invalidate_ink_view(control);
}

pub fn set_padding(control: HWND, horizontal: i32, top: i32, bottom: i32) {
    let mut rect = RECT::default();
    if unsafe { GetClientRect(control, &mut rect) } != 0 {
        rect.left = horizontal.min(rect.right);
        rect.right = (rect.right - horizontal).max(rect.left);
        rect.top = top.min(rect.bottom);
        rect.bottom = (rect.bottom - bottom).max(rect.top);
        message(control, EM_SETRECT, 0, &rect as *const RECT as isize);
        invalidate_ink_view(control);
    }
}

fn client_width(control: HWND) -> i32 {
    let mut rect = RECT::default();
    if unsafe { GetClientRect(control, &mut rect) } != 0 {
        rect.right - rect.left
    } else {
        0
    }
}

fn apply_deferred_wrap(control: HWND) {
    let should_apply = with_state(control, |state| {
        if state.sync.wrap_wanted && !state.sync.wrap_applied && client_width(control) > 0 {
            state.sync.wrap_applied = true;
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if should_apply {
        message(control, SET_TARGET, 0, 0);
        invalidate_ink_view(control);
    }
}

pub fn set_view(control: HWND, wrap: bool, zoom: usize) {
    // Subclassed editors defer word wrap until they have a non-zero layout width so RichEdit
    // avoids pathological reflow during initial creation/load. Non-subclassed preview controls
    // receive SET_TARGET immediately.
    let defer = wrap && client_width(control) <= 0 && with_state(control, |_| ()).is_some();
    let apply_wrap = wrap && !defer;
    message(control, SET_TARGET, 0, isize::from(!apply_wrap));
    message(control, SET_ZOOM, zoom, 100);
    with_state(control, |state| {
        state.sync.wrap_wanted = wrap;
        state.sync.wrap_applied = apply_wrap;
    });
    invalidate_ink_view(control);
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

pub fn load(control: HWND, text: &str, read_only: bool) {
    let units: Vec<u16> = text.encode_utf16().collect();
    load_utf16(control, &units, read_only);
}

/// Streams UTF-16 code units directly into `control` without a UTF-16 → UTF-8 → UTF-16
/// round-trip. Suppresses redraw/events and freezes TOM layout, applies default ink before
/// streaming, and defers word-wrap target layout until the control has a non-zero width.
pub fn load_utf16(control: HWND, units: &[u16], read_only: bool) {
    clear_cursors(control);
    let (dark, wrap_wanted) = with_state(control, |state| {
        state.overlay.ink = None;
        state.history.pending_drop_caret = None;
        state.history.pending_drop_units = None;
        state.history.composing = false;
        (state.overlay.dark, state.sync.wrap_wanted)
    })
    .unwrap_or((false, false));
    let default_color = crate::highlight::default_color(dark);
    let _guard = RedrawEventGuard::suppress(control, InvalidateOnDrop::IfShown);
    let _tom = TomFreezeGuard::acquire(control);
    let _quiet = Recording::quiet(control);
    message(control, EM_SETREADONLY, 0, 0);
    // Stream in no-wrap mode so RichEdit avoids repeated pathological line-breaking reflow on
    // long space-free stretches and emoji-dense text; restore wrap afterwards only once width > 0.
    if wrap_wanted {
        message(control, SET_TARGET, 0, 1);
    }
    // Clear existing text first so setting default ink is O(1), then apply default ink before
    // streaming so RichEdit never re-runs a full-document format pass over the loaded text.
    stream_plain(control, &[], 0);
    let base_cf = CharFormatW::color(default_color);
    message(
        control,
        SET_CHAR_FORMAT,
        SCF_DEFAULT,
        &base_cf as *const CharFormatW as isize,
    );
    message(
        control,
        SET_CHAR_FORMAT,
        SCF_ALL,
        &base_cf as *const CharFormatW as isize,
    );
    stream_plain(control, units, 0);
    if wrap_wanted {
        let has_width = client_width(control) > 0;
        if has_width {
            message(control, SET_TARGET, 0, 0);
        }
        with_state(control, |state| {
            state.sync.wrap_applied = has_width;
        });
    }
    invalidate_line_index(control);
    message(control, EM_EMPTYUNDOBUFFER, 0, 0);
    message(control, EM_SETMODIFY, 0, 0);
    message(control, EM_SETREADONLY, usize::from(read_only), 0);
    with_state(control, |state| {
        state.history.shaping_locked |= units.iter().copied().any(triggers_shaping_mode);
        state.overlay.base_ink = Some(default_color);
        state.overlay.mixed_ink = false;
    });
}

/// Adds `text` to the end of a read-only control. The view stays where it is, and so does the
/// selection, except that a caret at the end stays at the end.
pub fn append(control: HWND, text: &str) {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = length(control);
    let _quiet = Recording::quiet(control);
    let mut view = view_state(control);
    let _guard = RedrawEventGuard::suppress(control, InvalidateOnDrop::Always(0));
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
}

/// The width and height of a control and the first character in view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewPlace {
    pub width: i32,
    pub height: i32,
    pub top: i32,
}

pub fn view_place(control: HWND) -> ViewPlace {
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    ViewPlace {
        width: client.right,
        height: client.bottom,
        top: view_state(control).top,
    }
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
    String::from_utf16_lossy(&read_range(control, 0, len)).replace('\r', "\n")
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
    String::from_utf16_lossy(&read_range(control, sel.start, sel.end)).replace('\r', "\n")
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

pub(super) fn replace_selection(control: HWND, mut units: Vec<u16>) {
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

pub(super) fn replace_with_units(control: HWND, units: Vec<u16>) {
    clear_cursors(control);
    let sel = selection(control);
    let _recording = Recording::begin(
        control,
        EditKind::Command,
        sel.start,
        Edit::Span(sel, &units),
    );
    invalidate_line_index(control);
    message(control, STOP_GROUP_TYPING, 0, 0);
    replace_selection(control, units);
    message(control, STOP_GROUP_TYPING, 0, 0);
    invalidate_line_index(control);
}

pub(super) const CR: u16 = b'\r' as u16;
pub(super) const LF: u16 = b'\n' as u16;

/// Scoped access to `control`'s subclass state so borrows cannot escape across re-entrant Win32
/// `SendMessageW` calls.
fn with_state<R>(control: HWND, f: impl FnOnce(&mut EditSubclassState) -> R) -> Option<R> {
    let ptr = unsafe { GetPropW(control, SUBCLASS_PROP) } as *mut EditSubclassState;
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `ptr` stays valid until `WM_NCDESTROY`, and the closure cannot return references
    // into `EditSubclassState`. Callers must not send re-entrant messages to `control` inside `f`.
    Some(unsafe { f(&mut *ptr) })
}
pub(super) fn is_mutating_keydown(w: WPARAM) -> bool {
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

pub(super) fn is_mutating_message(msg: u32, w: WPARAM) -> bool {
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
        || is_alt_backspace(msg, w, key_down(VK_CONTROL), key_down(VK_SHIFT))
}

/// Keys whose edit lies between the selection before and after them, unless characters that join
/// are next to it.
pub(super) fn is_typing_message(msg: u32, w: WPARAM) -> bool {
    match msg {
        WM_CHAR => (w >= 0x20 && is_simple_utf16_unit(w as u16)) || matches!(w, 0x08 | 0x09 | 0x0D),
        WM_KEYDOWN => matches!(w as u16, VK_BACK | VK_DELETE | VK_RETURN | VK_TAB),
        _ => false,
    }
}

pub fn is_read_only(control: HWND) -> bool {
    (unsafe { GetWindowLongW(control, GWL_STYLE) } as u32 & ES_READONLY as u32) != 0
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
    let (active_line, _) = caret(control, wrap);
    let active_line = active_line as i32;
    let (first_vis, rows, _) = collect_visible_rows(control, max_height);

    if !wrap {
        let mut out: Vec<GutterLine> = rows
            .iter()
            .enumerate()
            .map(|(offset, &(_, y))| {
                let line = (first_vis + offset + 1) as i32;
                GutterLine {
                    line,
                    y,
                    active: line == active_line,
                }
            })
            .collect();
        if out.is_empty() {
            out.push(GutterLine {
                line: 1,
                y: char_pos(control, 0).y,
                active: active_line == 1,
            });
        }
        return (out, line_count(control));
    }

    // Word-wrap mode: show logical line numbers only on the first visual row of each logical line.
    let first_char = rows.first().map_or(0, |&(ci, _)| ci);
    let (total_logical, mut out) = with_line_index(control, |index| {
        let total = index.logical_line_count();
        let mut logical = index.logical_caret(first_char).0 as i32;
        let mut out = Vec::with_capacity(rows.len());
        let mut seen_first_logical = false;
        for &(ci, y) in &rows {
            if index.is_logical_line_start(ci) {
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
        (total, out)
    });
    if out.is_empty() && first_vis == 0 {
        out.push(GutterLine {
            line: 1,
            y: char_pos(control, 0).y,
            active: active_line == 1,
        });
    }
    (out, total_logical)
}
