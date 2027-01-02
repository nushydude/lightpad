use std::ptr::null;
use windows_sys::Win32::{
    Foundation::{HWND, WPARAM},
    Graphics::Gdi::InvalidateRect,
    UI::Controls::*,
};

use crate::edit_history::EditKind;

use super::{
    CR, EX_LINE_FROM_CHAR, EditSubclassState, LF, REDO, SET_UNDO_LIMIT, STOP_GROUP_TYPING,
    Selection, can_redo, can_undo, clear_cursors,
    cursors::normalize_breaks,
    dirty,
    history::{
        Edit, Recording, in_exact_line, mark_pending_delta_fallback, needs_pending_delta,
        record_pending_delta, records_natively, slow_stretch,
    },
    ink::expire_colors,
    is_high_surrogate, is_low_surrogate, is_safe_slice_boundary, length,
    line_index::{invalidate_line_index, with_line_index},
    message,
    overlays::safe_boundary_step,
    preview::{SFF_SELECTION, stream_plain},
    raw_utf16, replace_selection, select, selection,
    tom::{
        EditCollection, InvalidateOnDrop, RedrawEventGuard, TOM_RESUME, TOM_SUSPEND, TextDocument,
    },
    with_state,
};

/// Text typed in a mirror and repeated in the control that keeps the history.
pub(super) struct TypedRun {
    pub(super) start: i32,
    pub(super) units: Vec<u16>,
    pub(super) undo_caret: i32,
}

/// The longest text that typing in a mirror adds to one undo step.
pub(super) const MAX_RUN: usize = 64;

pub(super) struct PendingTyping {
    pub(super) before: Selection,
    pub(super) old_len: i32,
    pub(super) simple: bool,
}

#[derive(Default)]
pub(super) struct SyncState {
    /// Selection and length before the typing message being handled, until its edit is noted.
    pub(super) typing: Option<PendingTyping>,
    /// The edit made by the typing message being handled, for `mirror`.
    pub(super) typed: Option<Change>,
    /// Where the caret was before `replace_text` changed a mirror, for `mirror`.
    pub(super) replaced_at: Option<i32>,
    /// The typing in a mirror that this control repeated last, as one undo step.
    pub(super) run: Option<TypedRun>,
    /// First half of a character being typed into a mirror, held until the second half arrives.
    pub(super) high_surrogate: Option<WPARAM>,
    pub(super) is_mirror: bool,
    /// An edit made by this module that `text_edited` is about to hear of.
    pub(super) noted: Option<Change>,
    /// Whether word wrap was requested via `set_view`.
    pub(super) wrap_wanted: bool,
    /// Whether `SET_TARGET(0, 0)` has been applied for the current `wrap_wanted`.
    pub(super) wrap_applied: bool,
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
pub(super) fn changed_span(old: &[u16], new: &[u16]) -> Option<Change> {
    if old == new {
        return None;
    }
    let inside_pair = |units: &[u16], at: usize| {
        at > 0
            && units.get(at).is_some_and(|&u| is_low_surrogate(u))
            && is_high_surrogate(units[at - 1])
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
pub(super) fn is_simple_utf16_unit(unit: u16) -> bool {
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

/// Whether `unit` switches RichEdit permanently into complex-shaping mode on first arrival,
/// at which point it forgets its undo steps and gets the current one wrong: combining marks,
/// U+FE0F, and scripts that are written right-to-left or need shaping. Emoji alone do not do it.
/// Outside the first 64K units, the first half of a pair decides, as they are typed in halves.
pub(super) fn triggers_shaping_mode(unit: u16) -> bool {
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
pub(super) fn widen(change: Change, old: &[u16], new: &[u16]) -> Change {
    let mut start = change.start as usize;
    while !is_safe_slice_boundary(old, start) || !is_safe_slice_boundary(new, start) {
        start -= 1;
    }
    let mut tail = old.len() - change.old_end as usize;
    while !is_safe_slice_boundary(old, old.len() - tail)
        || !is_safe_slice_boundary(new, new.len() - tail)
    {
        tail -= 1;
    }
    Change {
        start: start as i32,
        old_end: (old.len() - tail) as i32,
        new_end: (new.len() - tail) as i32,
    }
}

/// Reads `start..end` UTF-16 units via `EM_GETLINE` (one message per visual row, instead of one
/// per unit), avoiding `EM_GETTEXTRANGE` range-widening. Returns `None` if a row offset exceeds
/// `EM_GETLINE`'s `u16` buffer limit or the range runs past the end of the control.
pub(super) fn read_line_slice(control: HWND, start: i32, end: i32) -> Option<Vec<u16>> {
    if start < 0 || end < start {
        return None;
    }
    let total = (end - start) as usize;
    if total == 0 {
        return Some(Vec::new());
    }
    let mut out = Vec::with_capacity(total);
    let mut cur = start;
    while cur < end {
        let row = message(control, EX_LINE_FROM_CHAR, 0, cur as isize).max(0) as usize;
        let row_start = message(control, EM_LINEINDEX, row, 0) as i32;
        if row_start < 0 {
            return None;
        }
        let rel_start = usize::try_from(cur - row_start).ok()?;
        let need = (end - cur) as usize;
        let rel_end = rel_start.checked_add(need)?;
        // EM_GETLINE takes the buffer length in its first u16, so offsets >= 65,534 cannot fit.
        let buf_len = u16::try_from(rel_end.checked_add(1)?).ok()?;
        let mut buffer = vec![0u16; buf_len as usize];
        buffer[0] = buf_len;
        let copied =
            message(control, EM_GETLINE, row, buffer.as_mut_ptr() as isize).max(0) as usize;
        if copied <= rel_start {
            return None;
        }
        let take_end = copied.min(rel_end);
        out.extend_from_slice(&buffer[rel_start..take_end]);
        cur += (take_end - rel_start) as i32;
    }
    Some(out)
}

/// One UTF-16 unit of the text. Asking for a range instead can return its neighbours, because
/// RichEdit moves the ends of ranges.
pub fn unit_at(control: HWND, at: i32) -> Option<u16> {
    let end = at.checked_add(1)?;
    read_line_slice(control, at, end)?.into_iter().next()
}

/// The longest edit read unit by unit. Enter copies the indentation, so a key can insert a lot.
pub(super) const MAX_TYPED: i32 = 256;

/// Where the logical line that holds `at` starts.
pub(super) fn logical_line_start(control: HWND, at: i32) -> i32 {
    let row = message(control, EX_LINE_FROM_CHAR, 0, at as isize).max(0) as usize;
    let start = message(control, EM_LINEINDEX, row, 0).max(0) as i32;
    if start == 0 || matches!(unit_at(control, start - 1), Some(CR | LF)) {
        return start;
    }
    // The line wraps, so it can have any number of rows above this one.
    let (_, column) = with_line_index(control, |index| index.logical_caret(at as usize));
    at - (column as i32 - 1)
}

/// The text of a short range, if all of it is simple UTF-16 units.
pub(super) fn simple_units(control: HWND, start: i32, end: i32) -> Option<Vec<u16>> {
    if end - start > MAX_TYPED {
        return None;
    }
    let units = read_line_slice(control, start, end)?;
    units
        .iter()
        .copied()
        .all(is_simple_utf16_unit)
        .then_some(units)
}

/// `widen`'s test for one place in a control, without reading the whole text.
pub(super) fn safe_boundary(control: HWND, at: i32) -> bool {
    safe_boundary_step(control, at, length(control)) == Some(true)
}

/// The nearest place to `at` where text can be inserted without joining what follows it.
pub(super) fn insertable(text: &[u16], at: usize) -> usize {
    let free = |&at: &usize| text.get(at).is_none_or(|&unit| is_simple_utf16_unit(unit));
    let at = at.min(text.len());
    (0..=at)
        .rev()
        .find(free)
        .or_else(|| (at..=text.len()).find(free))
        .unwrap_or(text.len())
}

pub(super) fn begin_typing(control: HWND) {
    let (sel, len) = (selection(control), length(control));
    let end = sel.end.min(len);
    let simple = simple_units(control, (sel.start - 1).max(0), (sel.start + 1).min(len)).is_some()
        && (end == sel.start
            || simple_units(control, (end - 1).max(0), (end + 1).min(len)).is_some());
    with_state(control, |state| {
        state.sync.typing = Some(PendingTyping {
            before: sel,
            old_len: len,
            simple,
        });
    });
}

pub(super) fn end_typing(control: HWND) {
    // Nobody may have been told about the change.
    if with_state(control, |state| state.sync.typing.is_some()).unwrap_or(false) {
        text_edited(control);
    }
    with_state(control, |state| {
        state.sync.typed = None;
    });
}

/// Brings what is kept about the text up to date after an edit that was not made by this module.
pub fn text_edited(control: HWND) {
    if with_state(control, |state| {
        state.cursor.box_anchor = None;
        state.cursor.box_active = None;
        if let Some(change) = state.sync.noted.take() {
            state.sync.typed = Some(change);
            true
        } else {
            false
        }
    })
    .unwrap_or(false)
    {
        return;
    }
    let change = typed_change(control);
    match change {
        Some(change) => {
            let units = note_change(control, change, None);
            if needs_pending_delta(control) {
                let inserted = units.or_else(|| {
                    (change.new_end - change.start <= MAX_TYPED)
                        .then(|| read_line_slice(control, change.start, change.new_end))
                        .flatten()
                });
                record_pending_delta(control, change, inserted.as_deref());
            } else {
                mark_pending_delta_fallback(control);
            }
        }
        None => {
            invalidate_line_index(control);
            expire_colors(control);
            mark_pending_delta_fallback(control);
        }
    }
    with_state(control, |state| {
        // What was typed or pasted may be gone before the index is built again.
        state.history.has_joining_chars |= change.is_none();
        state.sync.typed = change;
    });
}

/// Carries what is kept about the text over an edit that is known exactly. `units` is what the
/// changed span holds now, which is read from the control if it is not given.
pub(super) fn note_change(
    control: HWND,
    change: Change,
    units: Option<&[u16]>,
) -> Option<Vec<u16>> {
    let len = length(control);
    let current = |state: &EditSubclassState| {
        !state.lines.dirty
            && state
                .lines
                .index
                .as_ref()
                .is_some_and(|index| index.len as i32 - change.old_end + change.new_end == len)
    };
    let should_splice = with_state(control, |state| {
        if let Some(ink) = &mut state.overlay.ink {
            ink.follow(change);
        }
        if !current(state) {
            state.lines.dirty = true;
            false
        } else {
            true
        }
    })
    .unwrap_or(false);
    if !should_splice {
        return None;
    }
    let units = match units {
        Some(units) => Some(units.to_vec()),
        None if change.new_end - change.start <= MAX_TYPED => {
            read_line_slice(control, change.start, change.new_end)
        }
        None => None,
    };
    with_state(control, |state| {
        match (units.as_deref(), &mut state.lines.index) {
            (Some(units), Some(index)) => {
                state.history.has_joining_chars |= !units.iter().copied().all(is_simple_utf16_unit);
                index.splice(change, units);
            }
            _ => state.lines.dirty = true,
        }
    });
    units
}

/// The edit made by the typing message being handled, known without reading the document.
pub(super) fn typed_change(control: HWND) -> Option<Change> {
    let PendingTyping {
        before,
        old_len,
        simple,
    } = with_state(control, |state| state.sync.typing.take()).flatten()?;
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
pub(super) fn set_range(control: HWND, start: i32, end: i32, units: &[u16]) -> bool {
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
    pub(super) selection: Selection,
    pub(super) top: i32,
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

/// Permanently switches RichEdit into shaping mode (see `triggers_shaping_mode`) while undo is
/// suspended so it has no undo steps to forget later. Not done unconditionally because RichEdit
/// cannot select inside lines over 64K units afterward.
pub(super) fn lock_shaping_mode(control: HWND) {
    let Some(doc) = TextDocument::acquire(control) else {
        return;
    };
    let was_dirty = dirty(control);
    let view = view_state(control);
    let index_dirty = with_state(control, |state| state.lines.dirty).unwrap_or(true);
    let _guard = RedrawEventGuard::suppress(control, InvalidateOnDrop::None);
    if doc.undo(TOM_SUSPEND) >= 0 {
        // Nothing follows the end that these could join.
        let end = length(control);
        if set_range(control, end, end, &[b'x' as u16, 0x301]) {
            set_range(control, end, end + 2, &[]);
        }
        let _ = doc.undo(TOM_RESUME);
    }
    drop(doc);
    with_state(control, |state| {
        state.lines.dirty = index_dirty;
        state.history.shaping_locked = true;
    });
    restore_view(control, &view, None);
    message(control, EM_SETMODIFY, usize::from(was_dirty), 0);
}

/// Replaces `span` with `units` as one undo step, keeping the selection and the view on the same
/// text, which moved as `change` says. Undo and redo put the caret at `undo_caret`, which must
/// be `insertable`; `None` is for a control that keeps no history.
/// `whole` gets whether RichEdit replaced exactly that span. If the text came out wrong it returns
/// what it should be, which then replaces everything. Returns whether the text is right.
pub(super) fn apply_change(
    control: HWND,
    change: Change,
    span: Change,
    units: &[u16],
    undo_caret: Option<i32>,
    whole: impl FnOnce(bool) -> Option<Vec<u16>>,
) -> bool {
    clear_cursors(control);
    if !units.iter().copied().all(is_simple_utf16_unit) {
        with_state(control, |state| {
            state.history.has_joining_chars = true;
        });
    }
    let index_dirty = with_state(control, |state| state.lines.dirty).unwrap_or(true);
    let mut rewritten = false;
    let view = view_state(control);
    let right = {
        let _guard = RedrawEventGuard::suppress(control, InvalidateOnDrop::None);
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
        right
    };
    if rewritten {
        expire_colors(control);
        mark_pending_delta_fallback(control);
    } else {
        // The messages above marked the index as out of date.
        with_state(control, |state| {
            state.lines.dirty = index_dirty;
        });
        note_change(control, span, Some(units));
        if undo_caret.is_none() && span == change {
            record_pending_delta(control, span, Some(units));
        } else {
            mark_pending_delta_fallback(control);
        }
    }
    unsafe { InvalidateRect(control, null(), 0) };
    right
}

/// Turns `old`, the whole text of `control`, into `new` and checks the result.
pub(super) fn apply_diff(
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
    let _recording = Recording::begin(control, EditKind::Command, caret, Edit::Whole(&new));
    let undo_caret = records_natively(control).then_some(caret);
    apply_diff(control, change, old, &new, undo_caret);
    with_state(control, |state| {
        if state.sync.is_mirror {
            state.sync.replaced_at = Some(caret);
        }
    });
    true
}

/// Repeats typing in a mirror. A word typed without a pause elsewhere becomes one undo step, as if
/// it had been typed in `control` itself: the step so far is undone and made again with the new
/// text, because RichEdit can't join steps.
pub(super) fn repeat_typing(
    control: HWND,
    change: Change,
    mut units: Vec<u16>,
    undo_caret: i32,
    whole: impl FnOnce(bool) -> Option<Vec<u16>>,
) -> bool {
    let run = with_state(control, |state| state.sync.run.take()).flatten();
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
            && with_state(control, |state| !state.history.has_joining_chars).unwrap_or(false)
            && can_undo(control)
            && !can_redo(control)
    };
    let (mut span, mut caret) = (change, undo_caret);
    if let Some(run) = run.filter(joins) {
        let view = view_state(control);
        let index_dirty = with_state(control, |state| state.lines.dirty).unwrap_or(true);
        let mut guard = RedrawEventGuard::suppress(control, InvalidateOnDrop::IfShown);
        let before = length(control);
        message(control, EM_UNDO, 0, 0);
        let undone = Change {
            start: run.start,
            old_end: change.start,
            new_end: run.start,
        };
        let right = length(control) == before - run.units.len() as i32;
        if right {
            with_state(control, |state| {
                state.lines.dirty = index_dirty;
            });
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
        guard.restore_events();
        // The view is right only once the text is back, so it moves with the whole step.
        let right = apply_change(control, span, span, &units, Some(caret), whole);
        restore_view(control, &view, Some(change));
        drop(guard);
        remember_run(control, typed && right, span.start, units, caret);
        return right;
    }
    let right = apply_change(control, change, span, &units, Some(caret), whole);
    remember_run(control, typed && right, span.start, units, caret);
    right
}

pub(super) fn remember_run(
    control: HWND,
    keep: bool,
    start: i32,
    units: Vec<u16>,
    undo_caret: i32,
) {
    with_state(control, |state| {
        state.sync.run = keep.then_some(TypedRun {
            start,
            units,
            undo_caret,
        });
    });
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
    let replaced_at = with_state(source, |state| state.sync.replaced_at.take()).flatten();
    let caret = |change: Change| replaced_at.unwrap_or(change.old_end);
    let done = |change, right| {
        if right {
            Mirrored::Changed(change)
        } else {
            Mirrored::Differs
        }
    };
    let typed = with_state(source, |state| state.sync.typed.take()).flatten();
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
                let _recording = Recording::begin(target, EditKind::Typing, caret, edit)
                    .ending_at(change.new_end);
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
        EditKind::Typing
    } else {
        EditKind::Command
    };
    let _recording = Recording::begin(target, kind, caret, Edit::Whole(&new)).ending_at(after);
    let undo_caret = records_natively(target).then_some(caret);
    done(change, apply_diff(target, change, old, &new, undo_caret))
}

/// Marks a control that shows another control's text: it keeps no undo history of its own.
pub fn make_mirror(control: HWND) {
    message(control, SET_UNDO_LIMIT, 0, 0);
    with_state(control, |state| {
        state.sync.is_mirror = true;
    });
}

pub(super) fn is_mirror(control: HWND) -> bool {
    with_state(control, |state| state.sync.is_mirror).unwrap_or(false)
}
