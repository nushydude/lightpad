use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
    Graphics::Gdi::HFONT,
    System::DataExchange::GetClipboardSequenceNumber,
    UI::{Controls::*, Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
};

use crate::edit_history::{EditKind, History};

use super::{
    CAN_REDO, CR, EditSubclassState, FIND_WORD_BREAK, INSERT_DROPPED, LF, PASTE_SPECIAL, REDO,
    SET_UNDO_LIMIT, STOP_GROUP_TYPING, Selection, can_undo, char_from_pos, clipboard_has_text,
    clipboard_text, create,
    cursors::{notify_change, notify_clipboard_failed},
    dirty,
    ink::Ink,
    is_mutating_message, is_read_only, is_safe_slice_boundary, is_typing_message, key_down, length,
    line_index::with_line_index,
    load, message,
    preview::STREAM_IN,
    raw_utf16, replace_with_units, select, selection,
    sync::{
        Change, apply_diff, changed_span, is_simple_utf16_unit, lock_shaping_mode, restore_view,
        triggers_shaping_mode, view_state,
    },
    tom::{InvalidateOnDrop, RedrawEventGuard},
    with_state,
};
#[cfg(test)]
use super::{DELETE_QUICKLY, QUICK_DELETIONS};

thread_local! {
    /// The editor whose mouse message RichEdit is currently handling. Dragging text out of it
    /// happens within that, so a drop on the same HWND is an intra-pane drag while a drop on any
    /// other HWND is a cross-pane drag.
    pub(super) static DRAG_SOURCE: std::cell::Cell<HWND> = const { std::cell::Cell::new(null_mut()) };
}

/// Exact edit delta captured for the outermost active `Recording`, avoiding a full-doc copy/diff.
#[derive(Default)]
pub(super) enum PendingDelta {
    #[default]
    None,
    Exact {
        change: Change,
        units: Vec<u16>,
    },
    Fallback,
}

#[derive(Default)]
pub(super) struct HistoryState {
    /// Whether the control may have held characters that join, which changes it for good.
    pub(super) has_joining_chars: bool,
    /// Whether RichEdit has entered shaping mode permanently (see `triggers_shaping_mode`).
    pub(super) shaping_locked: bool,
    /// Stands in for RichEdit's history where that is not exact, which is off meanwhile.
    pub(super) exact: Option<Box<History>>,
    /// How many `Recording`s there are; only the outermost one records.
    pub(super) recording_depth: u32,
    /// Exact delta for the active `Recording`, if a single known edit occurred.
    pub(super) pending_delta: PendingDelta,
    /// Where the caret was before text was dropped that `exact` does not have yet.
    pub(super) pending_drop_caret: Option<i32>,
    /// Whether an IME composition is active (between `WM_IME_STARTCOMPOSITION` and end/killfocus).
    pub(super) composing: bool,
    /// Dropped text that is inserted once the drop is over.
    pub(super) pending_drop_units: Option<Vec<u16>>,
}

pub(super) fn needs_pending_delta(control: HWND) -> bool {
    with_state(control, |state| {
        state.history.exact.is_some()
            && state.history.recording_depth > 0
            && matches!(state.history.pending_delta, PendingDelta::None)
    })
    .unwrap_or(false)
}

pub(super) fn record_pending_delta(control: HWND, change: Change, units: Option<&[u16]>) {
    if !needs_pending_delta(control) {
        mark_pending_delta_fallback(control);
        return;
    }
    let Some(units) = units else {
        mark_pending_delta_fallback(control);
        return;
    };
    with_state(control, |state| {
        if state.history.exact.is_some() && state.history.recording_depth > 0 {
            state.history.pending_delta = match state.history.pending_delta {
                PendingDelta::None => PendingDelta::Exact {
                    change,
                    units: units.to_vec(),
                },
                PendingDelta::Exact { .. } | PendingDelta::Fallback => PendingDelta::Fallback,
            };
        }
    });
}

pub(super) fn mark_pending_delta_fallback(control: HWND) {
    with_state(control, |state| {
        if state.history.exact.is_some() && state.history.recording_depth > 0 {
            state.history.pending_delta = PendingDelta::Fallback;
        }
    });
}

/// RichEdit's own undo loses its place in lines of 64K units and more with characters that join,
/// and in some a little shorter. Edits that involve such a line go into a `History` instead.
pub(super) const LONG_LINE_HISTORY_THRESHOLD: u32 = 48_000;

/// What an edit is about to do, as far as it is known.
pub(super) enum Edit<'a> {
    /// It replaces about this span with these units.
    Span(Selection, &'a [u16]),
    /// It turns the whole text into this.
    Whole(&'a [u16]),
    /// It moves the selection, which is these units, to somewhere else.
    Moved(&'a [u16]),
}

impl Edit<'_> {
    /// Whether it makes the control enter shaping mode permanently (see `triggers_shaping_mode`).
    fn unsettles(&self, control: HWND) -> bool {
        let (Edit::Span(_, units) | Edit::Whole(units) | Edit::Moved(units)) = self;
        with_state(control, |state| !state.history.shaping_locked).unwrap_or(false)
            && units.iter().copied().any(triggers_shaping_mode)
    }
}

/// Whether `edit` would make RichEdit forget steps that can still be undone.
pub(super) fn forgets_steps(control: HWND, edit: &Edit) -> bool {
    edit.unsettles(control) && can_undo(control)
}

/// Whether RichEdit's own undo could be wrong for `edit`, before or after it, because of long lines.
pub(super) fn needs_exact_history(control: HWND, edit: &Edit) -> bool {
    let is_break = |&unit: &u16| unit == CR || unit == LF;
    let (Edit::Span(_, units) | Edit::Whole(units) | Edit::Moved(units)) = *edit;
    let len = match edit {
        Edit::Span(..) | Edit::Moved(_) => length(control) as usize + units.len(),
        Edit::Whole(_) => units.len().max(length(control) as usize),
    };
    if len <= LONG_LINE_HISTORY_THRESHOLD as usize {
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
    let has_joining = with_state(control, |state| state.history.has_joining_chars).unwrap_or(false);
    longest > Some(LONG_LINE_HISTORY_THRESHOLD)
        && (has_joining || !units.iter().copied().all(is_simple_utf16_unit))
}

/// Whether RichEdit keeps the history of what is edited now.
pub(super) fn records_natively(control: HWND) -> bool {
    with_state(control, |state| {
        !state.sync.is_mirror && state.history.exact.is_none()
    })
    .unwrap_or(false)
}

/// How many steps RichEdit keeps.
pub(super) const UNDO_LIMIT: usize = 256;
/// How long taking over RichEdit's steps may take. Steps older than what fits are lost.
pub(super) const TAKE_OVER: std::time::Duration = std::time::Duration::from_millis(300);

/// Moves RichEdit's undo steps into a `History` and turns its own off. They must still be right, so
/// this comes before the edit that needs it.
pub(super) fn start_history(control: HWND) {
    let text = raw_utf16(control);
    let mut history = Box::new(History::new(text.clone()));
    if can_undo(control) {
        let started = std::time::Instant::now();
        let was_dirty = dirty(control);
        let view = view_state(control);
        let ink = with_state(control, |state| state.overlay.ink.take()).flatten();
        let _guard = RedrawEventGuard::suppress(control, InvalidateOnDrop::IfShown);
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
        with_state(control, |state| {
            // The text is the same again, but what came back has no colors.
            state.overlay.ink = ink.map(|ink| Ink {
                colored: Vec::new(),
                ..ink
            });
        });
        restore_view(control, &view, None);
        message(control, EM_SETMODIFY, usize::from(was_dirty), 0);
    }
    message(control, SET_UNDO_LIMIT, 0, 0);
    with_state(control, |state| {
        state.history.exact = Some(history);
        state.history.has_joining_chars = true;
    });
}

/// Whether the control holds a line for which an exact history is kept, here or in the other pane.
pub(super) fn in_exact_line(control: HWND) -> bool {
    let Some((has_exact, is_mirror)) = with_state(control, |state| {
        (state.history.exact.is_some(), state.sync.is_mirror)
    }) else {
        return false;
    };
    has_exact || (is_mirror && needs_exact_history(control, &Edit::Span(selection(control), &[])))
}

/// Whether RichEdit takes longer to delete `start..end` than `delete_quickly`. Once it has entered
/// shaping mode (see `triggers_shaping_mode`), its time grows with the stretch without white space
/// around the place, as in minified JSON: 0.4 s at 300K units, where both take about as long, and
/// 2.3 s at 1.5M. In ordinary text and shorter stretches RichEdit is the faster one, up to ten times.
pub(super) fn slow_stretch(control: HWND, text: &[u16], start: usize, end: usize) -> bool {
    const LONG: usize = 300_000;
    #[cfg(test)]
    if let Some(quick) = DELETE_QUICKLY.get() {
        return quick;
    }
    if !with_state(control, |state| state.history.shaping_locked).unwrap_or(false) {
        return false;
    }
    let solid = |unit: &&u16| !matches!(**unit, 0x09 | 0x0A | 0x0D | 0x20);
    let before = text[..start].iter().rev().take_while(solid).count();
    let after = text[end..].iter().take_while(solid).count();
    before + after >= LONG
}

/// What Backspace or Delete removes next to a caret, if that is certain without asking RichEdit.
pub(super) fn unit_to_delete(text: &[u16], caret: usize, forward: bool) -> Option<(usize, usize)> {
    let start = if forward {
        caret
    } else {
        caret.checked_sub(1)?
    };
    let around = text.get(start.saturating_sub(1)..(start + 2).min(text.len()))?;
    (start < text.len() && around.iter().copied().all(is_simple_utf16_unit))
        .then_some((start, start + 1))
}

/// What Ctrl+Backspace or Ctrl+Delete removes next to a caret, if that is certain without trying.
pub(super) fn word_to_delete(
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
    (start < end && around.iter().copied().all(is_simple_utf16_unit)).then_some((start, end))
}

/// The part of `text` that reaches at least `reach` units to both sides of `caret`, and on to where
/// `widen` would stop. `None` if that is far away.
pub(super) fn surroundings(text: &[u16], caret: usize, reach: usize) -> Option<(usize, usize)> {
    const FAR: usize = 4_096;
    let first = caret.saturating_sub(reach);
    let last = (caret + reach).min(text.len());
    let start = (first.saturating_sub(FAR)..=first)
        .rev()
        .find(|&at| is_safe_slice_boundary(text, at))?;
    let end = (last..=(last + FAR).min(text.len())).find(|&at| is_safe_slice_boundary(text, at))?;
    Some((start, end))
}

/// What a key that deletes removes next to a caret, found by pressing it in another control that
/// holds only the text around the caret. RichEdit has its own rules for characters that join, but
/// they do not depend on text further away.
pub(super) fn try_deletion(
    control: HWND,
    text: &[u16],
    caret: usize,
    key: u16,
) -> Option<(usize, usize)> {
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
    // Some rules are different once a control has entered shaping mode.
    if with_state(control, |state| state.history.shaping_locked).unwrap_or(false) {
        lock_shaping_mode(trial);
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
pub(super) fn delete_quickly(control: HWND, msg: u32, w: WPARAM) -> bool {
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
    let swallow_next_char =
        msg == WM_KEYDOWN && (key == VK_BACK || (key == b'X' as u16 && ctrl && !shift));
    if cut {
        let orig_proc = with_state(control, |state| state.orig_proc).flatten();
        let copies = unsafe { GetClipboardSequenceNumber() };
        unsafe { CallWindowProcW(orig_proc, control, WM_COPY, 0, 0) };
        if unsafe { GetClipboardSequenceNumber() } == copies {
            if swallow_next_char {
                with_state(control, |state| {
                    state.cursor.swallow_char = true;
                });
            }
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
    with_state(control, |state| {
        state.sync.run = None;
    });
    apply_diff(control, change, old, &new, None);
    select(control, change.start, change.start, true);
    message(control, EM_SETMODIFY, 1, 0);
    with_state(control, |state| {
        state.sync.noted = Some(change);
        if swallow_next_char {
            state.cursor.swallow_char = true;
        }
    });
    #[cfg(test)]
    QUICK_DELETIONS.set(QUICK_DELETIONS.get() + 1);
    true
}

/// Tells the window about what `delete_quickly` did, once it is recorded.
pub(super) fn report_deletion(control: HWND) {
    // A failed cut changes nothing.
    if !with_state(control, |state| state.sync.noted.is_some()).unwrap_or(false) {
        return;
    }
    notify_change(control);
    with_state(control, |state| {
        state.sync.noted = None;
        state.sync.typed = None;
    });
}

/// Starts a `History` if dragging the selection away could need one. RichEdit's steps can't be
/// taken over once the drag has begun, as that changes the text for a moment.
pub(super) fn prepare_drag(control: HWND, at: POINT) {
    let sel = selection(control);
    if sel.start == sel.end
        || length(control) <= LONG_LINE_HISTORY_THRESHOLD as i32
        || !records_natively(control)
        || is_read_only(control)
    {
        return;
    }
    let hit = char_from_pos(control, at);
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
    with_state(control, |state| {
        !state.sync.is_mirror && state.history.recording_depth == 0
    })
    .unwrap_or(false)
        && !is_read_only(control)
}

/// Decides about `units`, which RichEdit is about to insert at the selection without a message.
/// Returns whether they will be inserted here instead, for the exact history. That waits until the
/// drop is over: RichEdit crashes if its undo changes during a drag.
pub fn take_drop(control: HWND, units: Vec<u16>) -> bool {
    let sel = selection(control);
    if DRAG_SOURCE.get() == control {
        // The text comes from this same editor, which removes it from its old place right after
        // this, so it can't wait. `prepare_drag` has started the history if needed.
        with_state(control, |state| {
            state.history.shaping_locked |= units.iter().copied().any(triggers_shaping_mode);
            state.history.pending_drop_caret = state.history.exact.is_some().then_some(sel.start);
        });
        return false;
    }
    // External drops and cross-pane drags (`DRAG_SOURCE != control`) defer through
    // `INSERT_DROPPED` whenever exact history or shaping-mode protection is needed.
    let edit = Edit::Span(sel, &units);
    if records_natively(control) && !edit.unsettles(control) && !needs_exact_history(control, &edit)
    {
        return false;
    }
    with_state(control, |state| {
        state.history.pending_drop_units = Some(units);
    });
    unsafe { PostMessageW(control, INSERT_DROPPED, sel.start as WPARAM, 0) != 0 }
}

/// Inserts what `take_drop` kept, and selects it as RichEdit does.
pub(super) fn insert_dropped(control: HWND, at: i32) {
    let Some(units) =
        with_state(control, |state| state.history.pending_drop_units.take()).flatten()
    else {
        return;
    };
    let clamped = at.clamp(0, length(control));
    select(control, clamped, clamped, false);
    replace_with_units(control, units);
    select(control, clamped, selection(control).end, true);
}

/// Records dropped or dragged text, which arrives and leaves without a message.
pub(super) fn record_unannounced(control: HWND) {
    let Some((len, dropped)) = with_state(control, |state| {
        // A move is one step, and is over once RichEdit has handled the mouse.
        if state.history.recording_depth > 0 || DRAG_SOURCE.get() == control {
            return None;
        }
        let len = state.history.exact.as_ref()?.text().len();
        let dropped = state.history.pending_drop_caret.take();
        Some((len, dropped))
    })
    .flatten() else {
        return;
    };
    if dropped.is_some() || length(control) as usize != len {
        let caret = selection(control).start;
        record(control, dropped.unwrap_or(caret), caret, EditKind::Command);
    }
}

/// Puts the edit made while it exists into the control's `History`, if it has or needs one.
pub(super) struct Recording {
    control: HWND,
    kind: EditKind,
    before: i32,
    after: Option<i32>,
}

impl Recording {
    /// Records nothing, and keeps the messages sent meanwhile from being recorded.
    pub(super) fn quiet(control: HWND) -> Self {
        with_state(control, |state| {
            state.history.recording_depth += 1;
        });
        Self {
            control,
            kind: EditKind::Command,
            before: -1,
            after: None,
        }
    }

    pub(super) fn begin(control: HWND, kind: EditKind, caret: i32, edit: Edit) -> Self {
        let outer = with_state(control, |state| {
            state.history.recording_depth == 0 && !state.sync.is_mirror
        })
        .unwrap_or(false)
            && !is_read_only(control);
        if outer {
            record_unannounced(control);
        }
        let mut recording = Self::quiet(control);
        if !outer {
            return recording;
        }
        with_state(control, |state| {
            state.history.pending_delta = PendingDelta::None;
        });
        recording.kind = kind;
        recording.before = caret;
        let steps =
            |state: &mut EditSubclassState| state.history.exact.as_deref().map(History::has_undo);
        match with_state(control, steps).flatten() {
            Some(true) => {}
            None => {
                if forgets_steps(control, &edit) || needs_exact_history(control, &edit) {
                    start_history(control);
                }
            }
            // Everything in it is undone, so RichEdit can start again (unless IME composition is active).
            Some(false) => {
                let composing =
                    with_state(control, |state| state.history.composing).unwrap_or(false);
                if !composing && !needs_exact_history(control, &edit) {
                    end_history(control);
                }
            }
        }
        if edit.unsettles(control) {
            lock_shaping_mode(control);
        }
        recording
    }

    pub(super) fn ending_at(mut self, caret: i32) -> Self {
        self.after = Some(caret);
        self
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let should_record = with_state(self.control, |state| {
            state.history.recording_depth = state.history.recording_depth.saturating_sub(1);
            let outer = state.history.recording_depth == 0;
            if outer && self.before < 0 {
                state.history.pending_delta = PendingDelta::None;
            }
            outer && self.before >= 0
        })
        .unwrap_or(false);
        if should_record {
            let after = self.after.unwrap_or_else(|| selection(self.control).start);
            record(self.control, self.before, after, self.kind);
        }
    }
}

pub(super) fn end_history(control: HWND) {
    if with_state(control, |state| state.history.exact.take().is_some()).unwrap_or(false) {
        message(control, SET_UNDO_LIMIT, UNDO_LIMIT, 0);
    }
}

/// Records what changed since the last step, if the control has a `History`.
pub(super) fn record(control: HWND, before: i32, after: i32, kind: EditKind) {
    if records_natively(control) {
        return;
    }
    let delta = with_state(control, |state| {
        std::mem::take(&mut state.history.pending_delta)
    })
    .unwrap_or(PendingDelta::None);
    if let PendingDelta::Exact { change, units } = delta {
        let len = length(control).max(0) as usize;
        let recorded = with_state(control, |state| {
            let Some(history) = state.history.exact.as_mut() else {
                return true;
            };
            let removed = (change.old_end - change.start).max(0) as usize;
            let expected = history.text().len().saturating_sub(removed) + units.len();
            expected == len && history.record_change(change, &units, before, after, kind)
        })
        .unwrap_or(true);
        if recorded {
            return;
        }
    }
    let now = raw_utf16(control);
    with_state(control, |state| {
        if let Some(history) = state.history.exact.as_mut() {
            history.record(now, before, after, kind);
        }
    });
}

/// Captures exact undo history before an IME composition begins, since `WM_IME_COMPOSITION` does
/// not reveal in advance whether it will insert a character that forces RichEdit into shaping
/// mode and wipes its native undo stack.
pub(super) fn prepare_ime_composition(control: HWND) {
    if is_read_only(control) {
        return;
    }
    let Some((is_mirror, recording_depth, shaping_locked, has_exact)) =
        with_state(control, |state| {
            (
                state.sync.is_mirror,
                state.history.recording_depth,
                state.history.shaping_locked,
                state.history.exact.is_some(),
            )
        })
    else {
        return;
    };
    if is_mirror || recording_depth > 0 {
        return;
    }
    with_state(control, |state| {
        state.history.composing = true;
    });
    if has_exact || shaping_locked {
        return;
    }
    start_history(control);
}

/// Clears the active IME composition marker on `WM_IME_ENDCOMPOSITION` or `WM_KILLFOCUS`.
pub(super) fn finish_ime_composition(control: HWND) {
    with_state(control, |state| {
        state.history.composing = false;
    });
}

/// Starts recording the edit that a message makes.
pub(super) fn record_message(control: HWND, msg: u32, w: WPARAM, l: LPARAM) -> Option<Recording> {
    let undoes = matches!(msg, EM_UNDO | WM_UNDO | REDO)
        || (msg == WM_KEYDOWN && matches!(w as u8, b'Z' | b'Y'))
        || msg == WM_SYSKEYDOWN;
    // Whatever streams text in does its own recording.
    if undoes || msg == STREAM_IN || !(is_typing_message(msg, w) || is_mutating_message(msg, w)) {
        return None;
    }
    let skip = with_state(control, |state| {
        state.sync.is_mirror || state.history.recording_depth > 0
    })
    .unwrap_or(true);
    if skip {
        return None;
    }
    let (kind, units) = match msg {
        WM_CHAR if w >= 0x20 => (EditKind::Typing, vec![w as u16]),
        WM_CHAR | WM_KEYDOWN if !matches!(w as u16, VK_INSERT) && !key_down(VK_CONTROL) => {
            (EditKind::Typing, Vec::new())
        }
        // It could bring anything.
        WM_IME_CHAR => (EditKind::Composing, vec![w as u16, 0x200D]),
        WM_IME_COMPOSITION => (EditKind::Composing, vec![0x200D]),
        EM_REPLACESEL if l != 0 => {
            let text = l as *const u16;
            let units = (0..).map(|at| unsafe { *text.add(at) });
            (
                EditKind::Command,
                units.take_while(|&unit| unit != 0).collect(),
            )
        }
        WM_KEYDOWN if !matches!(w as u16, VK_INSERT) && w != b'V' as usize => {
            (EditKind::Command, Vec::new())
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
            (EditKind::Command, units)
        }
        _ => (EditKind::Command, Vec::new()),
    };
    let sel = selection(control);
    Some(Recording::begin(
        control,
        kind,
        sel.start,
        Edit::Span(sel, &units),
    ))
}

/// Whether a window message should seal the current exact `History` typing/composition group.
pub(super) fn should_seal_exact_history(msg: u32) -> bool {
    matches!(
        msg,
        STOP_GROUP_TYPING
            | WM_IME_STARTCOMPOSITION
            | WM_IME_ENDCOMPOSITION
            | WM_LBUTTONDOWN
            | WM_KILLFOCUS
    )
}

/// Whether a message is plain `Alt+Backspace` (Undo), excluding `Ctrl+Alt+Backspace` and
/// `Shift+Alt+Backspace`.
pub(super) fn is_alt_backspace(msg: u32, w: WPARAM, ctrl: bool, shift: bool) -> bool {
    msg == WM_SYSKEYDOWN && w as u16 == VK_BACK && !ctrl && !shift
}

/// Answers the messages about undo while the control has a `History`.
pub(super) fn handle_history(control: HWND, msg: u32, w: WPARAM) -> Option<LRESULT> {
    if matches!(msg, EM_CANUNDO | CAN_REDO) {
        record_unannounced(control);
    }
    let (has_undo, has_redo, recording_depth) = with_state(control, |state| {
        let history = state.history.exact.as_ref()?;
        Some((
            history.has_undo(),
            history.has_redo(),
            state.history.recording_depth,
        ))
    })??;
    let ctrl_key = |key: u8| {
        msg == WM_KEYDOWN
            && w == key as usize
            && key_down(VK_CONTROL)
            && !key_down(VK_SHIFT)
            && !key_down(VK_MENU)
    };
    match msg {
        EM_CANUNDO => Some(has_undo as LRESULT),
        CAN_REDO => Some(has_redo as LRESULT),
        EM_UNDO | WM_UNDO => Some(step_history(control, false) as LRESULT),
        REDO => Some(step_history(control, true) as LRESULT),
        WM_KEYDOWN if ctrl_key(b'Z') || ctrl_key(b'Y') => {
            with_state(control, |state| {
                state.cursor.swallow_char = true;
            });
            step_history(control, w == b'Y' as usize);
            Some(0)
        }
        _ if is_alt_backspace(msg, w, key_down(VK_CONTROL), key_down(VK_SHIFT)) => {
            step_history(control, false);
            Some(0)
        }
        // Making an edit sends it too, which must not end the group that the edit is part of.
        _ if should_seal_exact_history(msg) && recording_depth == 0 => {
            with_state(control, |state| {
                if let Some(history) = state.history.exact.as_mut() {
                    history.seal();
                }
            });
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
pub(super) fn step_history(control: HWND, redo: bool) -> bool {
    if is_read_only(control)
        || with_state(control, |state| state.history.recording_depth > 0).unwrap_or(true)
    {
        return false;
    }
    record_unannounced(control);
    let caret = selection(control).start;
    record(control, caret, caret, EditKind::Command);
    let _quiet = Recording::quiet(control);
    let Some((old, target)) = with_state(control, |state| {
        let history = state.history.exact.as_mut()?;
        let old = history.text().to_vec();
        let target = if redo { history.redo() } else { history.undo() }?;
        Some((old, target))
    })
    .flatten() else {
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

#[cfg(test)]
mod bl141_tests {
    use super::*;

    #[test]
    fn bl141_exact_history_seal_messages_and_alt_backspace() {
        for msg in [
            STOP_GROUP_TYPING,
            WM_IME_STARTCOMPOSITION,
            WM_IME_ENDCOMPOSITION,
            WM_LBUTTONDOWN,
            WM_KILLFOCUS,
        ] {
            assert!(should_seal_exact_history(msg), "msg {msg:#x} should seal");
        }
        assert!(!should_seal_exact_history(WM_CHAR));
        assert!(!should_seal_exact_history(WM_MOUSEMOVE));

        assert!(is_alt_backspace(
            WM_SYSKEYDOWN,
            VK_BACK as usize,
            false,
            false
        ));
        assert!(!is_alt_backspace(
            WM_SYSKEYDOWN,
            VK_BACK as usize,
            true,
            false
        ));
        assert!(!is_alt_backspace(
            WM_SYSKEYDOWN,
            VK_BACK as usize,
            false,
            true
        ));
        assert!(!is_alt_backspace(
            WM_KEYDOWN,
            VK_BACK as usize,
            false,
            false
        ));
        assert!(!is_alt_backspace(
            WM_SYSKEYDOWN,
            VK_DELETE as usize,
            false,
            false
        ));
    }

    #[test]
    fn bl148_second_edit_in_one_recording_marks_fallback() {
        let mut state = PendingDelta::None;
        let record_next = |delta: &mut PendingDelta, change: Change, units: &[u16]| {
            *delta = match *delta {
                PendingDelta::None => PendingDelta::Exact {
                    change,
                    units: units.to_vec(),
                },
                PendingDelta::Exact { .. } | PendingDelta::Fallback => PendingDelta::Fallback,
            };
        };
        let c1 = Change {
            start: 0,
            old_end: 0,
            new_end: 1,
        };
        let c2 = Change {
            start: 1,
            old_end: 2,
            new_end: 1,
        };
        record_next(&mut state, c1, &[b'a' as u16]);
        assert!(matches!(state, PendingDelta::Exact { .. }));
        // A second delta inside the same Recording must downgrade to Fallback so `History::record`
        // cannot apply only the first delta when total document length happens to match.
        record_next(&mut state, c2, &[]);
        assert!(matches!(state, PendingDelta::Fallback));
    }
}
