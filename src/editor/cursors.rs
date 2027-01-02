use std::{cell::LazyCell, ptr::null};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HWND, LRESULT, WPARAM},
    Graphics::Gdi::InvalidateRect,
    System::{DataExchange::*, Memory::*},
    UI::{Controls::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

use crate::edit_history::EditKind;
use crate::multi_cursor::{self, Cursors, Op, Outcome, Sel};

use super::{
    CF_UNICODETEXT, CR, EX_SET_SEL, LF, PASTE_SPECIAL, REDO, SET_TEXT, Selection,
    WM_APP_CLIPBOARD_FAILED, ctrl_alt_types_text,
    history::{Edit, LONG_LINE_HISTORY_THRESHOLD, Recording, is_alt_backspace},
    invalidate_parent, invalidate_with_parent, is_high_surrogate, is_low_surrogate, is_read_only,
    key_down, length, line_count,
    line_index::invalidate_line_index,
    message, raw_utf16, replace_selection, select, selection,
    sync::triggers_shaping_mode,
    tom::{EditCollection, InvalidateOnDrop, RedrawEventGuard},
    with_state,
};

#[derive(Default)]
pub(super) struct CursorState {
    /// Ctrl+D selections; the primary one is mirrored into RichEdit's own selection.
    pub(super) cursors: Option<Cursors>,
    /// Buffer length when `cursors` was stored; any outside edit invalidates the cursors.
    pub(super) cursors_len: i32,
    /// Set when a key handled for every cursor would also produce a WM_CHAR.
    pub(super) swallow_char: bool,
    pub(super) box_anchor: Option<(usize, usize)>,
    pub(super) box_active: Option<(usize, usize)>,
    pub(super) box_dragging: bool,
}

pub(super) fn cursors_match_control(control: HWND, cursors: &Cursors, expected_len: i32) -> bool {
    let sel = selection(control);
    let primary = cursors.primary();
    length(control) == expected_len
        && primary.start() == sel.start.max(0) as usize
        && primary.end() == sel.end.max(0) as usize
}

/// Takes the stored cursors out of the state if they still describe the control's contents.
pub(super) fn take_cursors(control: HWND) -> Option<Cursors> {
    let (cursors, expected) = with_state(control, |state| {
        Some((state.cursor.cursors.take()?, state.cursor.cursors_len))
    })
    .flatten()?;
    cursors_match_control(control, &cursors, expected).then_some(cursors)
}

/// Copies the stored cursors (without consuming them) when more than one is active.
pub(super) fn multi_cursor_snapshot(control: HWND) -> Option<(Cursors, bool)> {
    let (cursors, expected, dark) = with_state(control, |state| {
        let cursors = state
            .cursor
            .cursors
            .as_ref()
            .filter(|c| c.is_multi())?
            .clone();
        Some((cursors, state.cursor.cursors_len, state.overlay.dark))
    })
    .flatten()?;
    cursors_match_control(control, &cursors, expected).then_some((cursors, dark))
}

pub(super) fn store_cursors(control: HWND, cursors: Cursors) {
    let len = length(control);
    with_state(control, |state| {
        state.cursor.cursors = Some(cursors);
        state.cursor.cursors_len = len;
    });
}

pub(super) fn show_primary(control: HWND, cursors: &Cursors, scroll: bool) {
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

pub(super) fn update_cursors<R>(
    control: HWND,
    command: impl FnOnce(&mut Cursors, &[u16]) -> R,
) -> (R, usize) {
    let units = raw_utf16(control);
    let mut cursors = take_cursors(control).unwrap_or_else(|| {
        let sel = selection(control);
        Cursors::single(Sel::range(
            (sel.start.max(0) as usize).min(units.len()),
            (sel.end.max(0) as usize).min(units.len()),
        ))
    });
    with_state(control, |state| {
        state.cursor.box_anchor = None;
        state.cursor.box_active = None;
    });
    let out = command(&mut cursors, &units);
    show_primary(control, &cursors, true);
    let count = cursors.sels.len();
    store_cursors(control, cursors);
    (out, count)
}

/// Ctrl+D: selects the word under the caret, then adds the next occurrence as another cursor.
pub fn add_next_occurrence(control: HWND) -> (Outcome, usize) {
    update_cursors(control, |cursors, text| cursors.add_next(text))
}

/// Ctrl+K Ctrl+D: moves the newest selection to the next occurrence.
pub fn skip_occurrence(control: HWND) -> (Outcome, usize) {
    update_cursors(control, |cursors, text| cursors.skip(text))
}

/// Ctrl+Shift+L: selects every occurrence of the current selection or word.
pub fn select_all_occurrences(control: HWND) -> (Outcome, usize) {
    update_cursors(control, |cursors, text| cursors.select_all(text))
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
    let (_, count) = update_cursors(control, |cursors, text| {
        cursors.add_cursor_vertical(text, up)
    });
    invalidate_parent(control);
    count
}

/// Alt+Shift+Arrow: creates or extends a rectangular column (box) selection by one row or column.
pub fn box_select_step(control: HWND, key: u16) -> usize {
    if is_read_only(control) {
        return 1;
    }
    let units = raw_utf16(control);
    let max_line = (line_count(control) - 1).max(0) as usize;
    let (anchor, mut active) = {
        let existing = with_state(control, |s| {
            let pair = s.cursor.box_anchor.zip(s.cursor.box_active)?;
            let cursor_info = s.cursor.cursors.clone().map(|c| (c, s.cursor.cursors_len));
            Some((pair, cursor_info))
        })
        .flatten();
        let valid_pair = existing.and_then(|(pair, cursor_info)| {
            let valid = match cursor_info {
                Some((cursors, len)) => cursors_match_control(control, &cursors, len),
                None => false,
            };
            valid.then_some(pair)
        });
        if let Some(pair) = valid_pair {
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
    with_state(control, |state| {
        state.cursor.box_anchor = Some(anchor);
        state.cursor.box_active = Some(active);
    });
    let cursors =
        crate::multi_cursor::box_select(&units, anchor.0, anchor.1, active.0, active.1, 4);
    show_primary(control, &cursors, true);
    let count = cursors.sels.len();
    store_cursors(control, cursors);
    invalidate_parent(control);
    count
}

pub fn has_box_selection(control: HWND) -> bool {
    with_state(control, |s| s.cursor.box_anchor.is_some()).unwrap_or(false)
}

/// Drops every extra cursor, leaving RichEdit's own selection untouched.
pub fn clear_cursors(control: HWND) {
    let had_multi = with_state(control, |state| {
        state.cursor.box_anchor = None;
        state.cursor.box_active = None;
        state
            .cursor
            .cursors
            .take()
            .is_some_and(|cursors| cursors.is_multi())
    })
    .unwrap_or(false);
    if had_multi {
        invalidate_with_parent(control);
    }
}

pub fn cursor_count(control: HWND) -> usize {
    multi_cursor_snapshot(control).map_or(1, |(cursors, _)| cursors.sels.len())
}

pub(super) fn notify_change(control: HWND) {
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

/// Returns `true` when `ops` are strictly ordered, non-overlapping, and fit within `buf_len`.
pub(super) fn ops_fit_buffer(buf_len: usize, ops: &[Op]) -> bool {
    let mut prev_end = 0usize;
    for op in ops {
        if op.start < prev_end || op.start > op.end || op.end > buf_len {
            return false;
        }
        prev_end = op.end;
    }
    true
}

/// Clamps all cursor offsets to `len` and normalizes overlaps (e.g. after `EDIT_LIMIT` truncation).
pub(super) fn clamp_cursors_to_len(cursors: &mut Cursors, len: usize) {
    let mut clamped = false;
    for sel in &mut cursors.sels {
        if sel.anchor > len {
            sel.anchor = len;
            clamped = true;
        }
        if sel.active > len {
            sel.active = len;
            clamped = true;
        }
    }
    if clamped {
        cursors.normalize();
    }
}

/// Whether a message received while a single-row box selection is active should clear `box_anchor`.
pub(super) fn clears_single_row_box(
    msg: u32,
    w: WPARAM,
    ctrl: bool,
    shift: bool,
    alt: bool,
) -> bool {
    match msg {
        WM_COPY => false,
        WM_CHAR | WM_CUT | WM_PASTE | PASTE_SPECIAL | WM_CLEAR => true,
        WM_KEYDOWN => {
            let key = w as u16;
            if matches!(key, VK_CONTROL | VK_SHIFT | VK_MENU | VK_LWIN | VK_RWIN) {
                return false;
            }
            !matches!(
                classify_clipboard_cmd(msg, w, ctrl, shift, alt),
                Some(ClipboardCmd {
                    action: ClipboardAction::Copy,
                    ..
                })
            )
        }
        _ => false,
    }
}

pub(super) fn apply_cursor_ops(control: HWND, mut cursors: Cursors, ops: Vec<Op>) {
    if ops.is_empty() {
        let buf_len = length(control).max(0) as usize;
        clamp_cursors_to_len(&mut cursors, buf_len);
        show_primary(control, &cursors, true);
        store_cursors(control, cursors);
        return;
    }
    if is_read_only(control) {
        return;
    }
    let buf_len = length(control).max(0) as usize;
    if !ops_fit_buffer(buf_len, &ops) {
        clear_cursors(control);
        return;
    }
    let added = ops
        .iter()
        .fold(0usize, |acc, op| acc.saturating_add(op.text.len()));
    let unsettles = |op: &Op| op.text.iter().copied().any(triggers_shaping_mode);
    let long = buf_len.saturating_add(added) > LONG_LINE_HISTORY_THRESHOLD as usize;
    let new = if long || ops.iter().any(unsettles) {
        let current = raw_utf16(control);
        if ops_fit_buffer(current.len(), &ops) {
            multi_cursor::apply_ops(&current, &ops)
        } else {
            clear_cursors(control);
            return;
        }
    } else {
        Vec::new()
    };
    let caret = selection(control).start;
    let recording = Recording::begin(control, EditKind::Command, caret, Edit::Whole(&new));
    with_state(control, |state| {
        state.sync.run = None;
    });
    invalidate_line_index(control);
    {
        let _guard = RedrawEventGuard::suppress(control, InvalidateOnDrop::None);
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
    invalidate_line_index(control);
    let post_len = length(control).max(0) as usize;
    clamp_cursors_to_len(&mut cursors, post_len);
    show_primary(control, &cursors, true);
    store_cursors(control, cursors);
    drop(recording);
    notify_change(control);
}

pub(super) fn extract_nul_terminated_utf16(units: &[u16]) -> Option<Vec<u16>> {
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
            if !ok {
                GlobalFree(memory);
            }
        }
        CloseClipboard();
        ok
    }
}

pub(super) fn notify_clipboard_failed(control: HWND) {
    unsafe {
        let parent = GetParent(control);
        if !parent.is_null() {
            PostMessageW(parent, WM_APP_CLIPBOARD_FAILED, 0, 0);
        }
    }
}

pub(super) fn format_copied_cursors(cursors: &Cursors, text: &[u16]) -> Option<Vec<u16>> {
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

pub(super) fn copy_cursors_with(
    cursors: &Cursors,
    text: &[u16],
    write_clipboard: impl FnOnce(&[u16]) -> bool,
) -> Option<bool> {
    let out = format_copied_cursors(cursors, text)?;
    Some(write_clipboard(&out))
}

pub(super) struct CutOutcome {
    pub(super) ops: Vec<Op>,
    pub(super) clipboard_failed: bool,
}

pub(super) fn cut_cursors_with(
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

pub(super) fn normalize_breaks(units: &[u16]) -> Vec<u16> {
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

pub(super) fn paste_cursors_with(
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
pub(super) enum ClipboardAction {
    Copy,
    Cut,
    Paste,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ClipboardCmd {
    pub(super) action: ClipboardAction,
    pub(super) swallow_char: bool,
}

pub(super) fn classify_clipboard_cmd(
    msg: u32,
    w: WPARAM,
    ctrl: bool,
    shift: bool,
    alt: bool,
) -> Option<ClipboardCmd> {
    let cmd = |action, swallow_char| {
        Some(ClipboardCmd {
            action,
            swallow_char,
        })
    };
    match msg {
        WM_COPY => cmd(ClipboardAction::Copy, false),
        WM_CUT => cmd(ClipboardAction::Cut, false),
        WM_PASTE | PASTE_SPECIAL => cmd(ClipboardAction::Paste, false),
        WM_KEYDOWN if !alt => match (w as u16, ctrl, shift) {
            (VK_DELETE, false, true) => cmd(ClipboardAction::Cut, false),
            (VK_INSERT, true, false) => cmd(ClipboardAction::Copy, false),
            (VK_INSERT, false, true) => cmd(ClipboardAction::Paste, false),
            (k, true, false) if k == b'C' as u16 => cmd(ClipboardAction::Copy, true),
            (k, true, false) if k == b'X' as u16 => cmd(ClipboardAction::Cut, true),
            (k, true, _) if k == b'V' as u16 => cmd(ClipboardAction::Paste, true),
            _ => None,
        },
        _ => None,
    }
}

pub(super) struct ClipboardExecResult {
    pub(super) ops: Vec<Op>,
    pub(super) swallow_next: bool,
    pub(super) clipboard_failed: bool,
}

pub(super) fn execute_clipboard_cmd(
    cmd: ClipboardCmd,
    cursors: &mut Cursors,
    text: &[u16],
    read_clipboard: impl FnOnce() -> Option<Vec<u16>>,
    write_clipboard: impl FnOnce(&[u16]) -> bool,
) -> ClipboardExecResult {
    let (ops, clipboard_failed) = match cmd.action {
        ClipboardAction::Copy => (
            Vec::new(),
            matches!(
                copy_cursors_with(cursors, text, write_clipboard),
                Some(false)
            ),
        ),
        ClipboardAction::Cut => {
            let cut = cut_cursors_with(cursors, text, write_clipboard);
            (cut.ops, cut.clipboard_failed)
        }
        ClipboardAction::Paste => (paste_cursors_with(cursors, read_clipboard), false),
    };
    ClipboardExecResult {
        ops,
        swallow_next: cmd.swallow_char,
        clipboard_failed,
    }
}

/// Routes typing, deletion, caret movement and clipboard commands to every cursor while more
/// than one is active. Returns `None` to let RichEdit handle the message itself.
pub(super) fn handle_multi_cursor(hwnd: HWND, msg: u32, w: WPARAM) -> Option<LRESULT> {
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
        WM_SYSKEYDOWN if is_alt_backspace(msg, w, key_down(VK_CONTROL), key_down(VK_SHIFT)) => {
            clear_cursors(hwnd);
            return None;
        }
        WM_KEYDOWN | WM_CHAR | WM_COPY | WM_CUT | WM_PASTE | PASTE_SPECIAL | WM_CLEAR => {}
        _ => return None,
    }
    let swallow =
        with_state(hwnd, |state| std::mem::take(&mut state.cursor.swallow_char)).unwrap_or(false);
    if msg == WM_CHAR && swallow {
        return Some(0);
    }
    let multi = with_state(hwnd, |state| {
        state.cursor.cursors.as_ref().is_some_and(Cursors::is_multi)
    })
    .unwrap_or(false);
    if !multi {
        if has_box_selection(hwnd) {
            if msg == WM_KEYDOWN && w as u16 == VK_ESCAPE {
                clear_cursors(hwnd);
                with_state(hwnd, |state| {
                    state.cursor.swallow_char = true;
                });
                return Some(0);
            }
            let (ctrl, shift, alt) = if msg == WM_KEYDOWN {
                (key_down(VK_CONTROL), key_down(VK_SHIFT), key_down(VK_MENU))
            } else {
                (false, false, false)
            };
            if clears_single_row_box(msg, w, ctrl, shift, alt) {
                clear_cursors(hwnd);
            }
        }
        return None;
    }
    let Some(mut cursors) = take_cursors(hwnd) else {
        unsafe { InvalidateRect(hwnd, null(), 0) };
        return None;
    };
    let read_only = is_read_only(hwnd);
    let units = LazyCell::new(|| raw_utf16(hwnd));
    let mut swallow_next = false;
    let (ctrl, shift, alt) = if msg == WM_KEYDOWN {
        (key_down(VK_CONTROL), key_down(VK_SHIFT), key_down(VK_MENU))
    } else {
        (false, false, false)
    };
    let ops = if let Some(cmd) = classify_clipboard_cmd(msg, w, ctrl, shift, alt) {
        if read_only && matches!(cmd.action, ClipboardAction::Cut | ClipboardAction::Paste) {
            swallow_next = cmd.swallow_char;
            Some(Vec::new())
        } else {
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
    } else if msg == WM_CLEAR {
        Some(if read_only {
            Vec::new()
        } else {
            cursors.insert(&[])
        })
    } else if msg == WM_CHAR {
        if read_only {
            store_cursors(hwnd, cursors);
            return Some(0);
        }
        match handle_multi_cursor_char(hwnd, &mut cursors, w) {
            MultiCursorChar::Consumed => {
                store_cursors(hwnd, cursors);
                return Some(0);
            }
            MultiCursorChar::Ops(ops) => Some(ops),
        }
    } else if read_only && !alt && matches!(w as u16, VK_BACK | VK_DELETE | VK_RETURN | VK_TAB) {
        swallow_next = matches!(w as u16, VK_BACK | VK_RETURN | VK_TAB);
        Some(Vec::new())
    } else {
        match handle_multi_cursor_keydown(
            hwnd,
            &mut cursors,
            &units,
            w as u16,
            ctrl,
            shift,
            alt,
            &mut swallow_next,
        ) {
            MultiCursorKey::PassThrough => return None,
            MultiCursorKey::StoreAndPass => None,
            MultiCursorKey::Ops(ops) => Some(ops),
        }
    };
    match ops {
        None => {
            store_cursors(hwnd, cursors);
            None
        }
        Some(ops) => {
            let collapsed = !cursors.is_multi();
            with_state(hwnd, |state| {
                state.cursor.box_anchor = None;
                state.cursor.box_active = None;
                if msg != WM_CHAR {
                    state.sync.high_surrogate = None;
                }
            });
            apply_cursor_ops(hwnd, cursors, ops);
            if collapsed {
                invalidate_parent(hwnd);
            }
            if swallow_next {
                with_state(hwnd, |state| {
                    state.cursor.swallow_char = true;
                });
            }
            Some(0)
        }
    }
}

enum MultiCursorChar {
    Consumed,
    Ops(Vec<Op>),
}

fn handle_multi_cursor_char(hwnd: HWND, cursors: &mut Cursors, w: WPARAM) -> MultiCursorChar {
    let unit = w as u16;
    if is_high_surrogate(unit) {
        with_state(hwnd, |state| {
            state.sync.high_surrogate = Some(w);
        });
        return MultiCursorChar::Consumed;
    }
    let high = with_state(hwnd, |state| state.sync.high_surrogate.take()).flatten();
    let ops = if is_low_surrogate(unit) {
        match high {
            Some(high) => cursors.insert(&[high as u16, unit]),
            None => Vec::new(),
        }
    } else if unit < 0x20 || unit == 0x7F {
        Vec::new()
    } else {
        cursors.insert(&[unit])
    };
    MultiCursorChar::Ops(ops)
}

enum MultiCursorKey {
    PassThrough,
    StoreAndPass,
    Ops(Vec<Op>),
}

#[allow(clippy::too_many_arguments)]
fn handle_multi_cursor_keydown(
    hwnd: HWND,
    cursors: &mut Cursors,
    units: &LazyCell<Vec<u16>, impl FnOnce() -> Vec<u16>>,
    key: u16,
    ctrl: bool,
    shift: bool,
    alt: bool,
    swallow_next: &mut bool,
) -> MultiCursorKey {
    match key {
        VK_CONTROL | VK_SHIFT | VK_MENU | VK_LWIN | VK_RWIN => MultiCursorKey::StoreAndPass,
        VK_ESCAPE => {
            cursors.collapse();
            *swallow_next = true;
            MultiCursorKey::Ops(Vec::new())
        }
        VK_BACK if !alt => {
            *swallow_next = true;
            MultiCursorKey::Ops(cursors.backspace(units, ctrl))
        }
        VK_DELETE if !alt => MultiCursorKey::Ops(cursors.delete(units, ctrl)),
        VK_LEFT | VK_RIGHT if !alt => {
            cursors.move_horizontal(units, key == VK_RIGHT, ctrl, shift);
            MultiCursorKey::Ops(Vec::new())
        }
        VK_HOME | VK_END if !ctrl && !alt => {
            cursors.move_home_end(units, key == VK_END, shift);
            MultiCursorKey::Ops(Vec::new())
        }
        VK_RETURN if !ctrl && !alt => {
            *swallow_next = true;
            MultiCursorKey::Ops(cursors.insert_newline_with_indent(units))
        }
        VK_TAB if !ctrl && !alt => {
            *swallow_next = true;
            MultiCursorKey::Ops(if shift {
                Vec::new()
            } else {
                cursors.insert(&[b'\t' as u16])
            })
        }
        // AltGr: the character follows as WM_CHAR and goes to every cursor.
        _ if ctrl && alt && ctrl_alt_types_text(key) => MultiCursorKey::StoreAndPass,
        _ if ctrl || alt || matches!(key, VK_UP | VK_DOWN | VK_PRIOR | VK_NEXT) => {
            // Vertical moves, Ctrl+A, Ctrl+Home, ... fall back to a single cursor.
            cursors.collapse();
            with_state(hwnd, |state| {
                state.cursor.box_anchor = None;
                state.cursor.box_active = None;
                state.sync.high_surrogate = None;
            });
            show_primary(hwnd, cursors, false);
            store_cursors(
                hwnd,
                std::mem::replace(
                    cursors,
                    Cursors::single(Sel {
                        anchor: 0,
                        active: 0,
                    }),
                ),
            );
            invalidate_parent(hwnd);
            MultiCursorKey::PassThrough
        }
        _ => MultiCursorKey::StoreAndPass,
    }
}

#[cfg(test)]
mod bl141_tests {
    use super::*;

    #[test]
    fn bl141_ops_fit_buffer_and_clamp_cursors() {
        let valid = [
            Op {
                start: 1,
                end: 2,
                text: vec![b'x' as u16],
            },
            Op {
                start: 4,
                end: 5,
                text: vec![],
            },
        ];
        assert!(ops_fit_buffer(5, &valid));
        assert!(!ops_fit_buffer(4, &valid));
        let overlapping = [
            Op {
                start: 1,
                end: 4,
                text: vec![],
            },
            Op {
                start: 3,
                end: 5,
                text: vec![],
            },
        ];
        assert!(!ops_fit_buffer(10, &overlapping));
        let reversed = [Op {
            start: 4,
            end: 2,
            text: vec![],
        }];
        assert!(!ops_fit_buffer(10, &reversed));

        let mut cursors = Cursors {
            sels: vec![Sel::range(2, 10), Sel::caret(12)],
            whole_word: false,
            preferred_col: None,
        };
        clamp_cursors_to_len(&mut cursors, 5);
        assert_eq!(cursors.sels, vec![Sel::range(2, 5)]);
    }

    #[test]
    fn bl141_single_row_box_anchor_clear_classification() {
        // Modifier keys and copy commands preserve single-row box_anchor.
        for mod_key in [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN] {
            assert!(!clears_single_row_box(
                WM_KEYDOWN,
                mod_key as usize,
                false,
                false,
                false
            ));
        }
        assert!(!clears_single_row_box(WM_COPY, 0, false, false, false));
        assert!(!clears_single_row_box(
            WM_KEYDOWN,
            b'C' as usize,
            true,
            false,
            false
        ));
        assert!(!clears_single_row_box(
            WM_KEYDOWN,
            VK_INSERT as usize,
            true,
            false,
            false
        ));

        // Navigation, typing, and editing commands clear single-row box_anchor.
        assert!(clears_single_row_box(
            WM_KEYDOWN,
            VK_RIGHT as usize,
            false,
            false,
            false
        ));
        assert!(clears_single_row_box(
            WM_KEYDOWN,
            VK_BACK as usize,
            false,
            false,
            false
        ));
        assert!(clears_single_row_box(
            WM_CHAR,
            b'a' as usize,
            false,
            false,
            false
        ));
        assert!(clears_single_row_box(WM_PASTE, 0, false, false, false));
        assert!(clears_single_row_box(WM_CUT, 0, false, false, false));
        assert!(clears_single_row_box(WM_CLEAR, 0, false, false, false));
    }
}
