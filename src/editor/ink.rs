use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    UI::{Controls::*, WindowsAndMessaging::*},
};

use crate::highlight::HighlightSpan;

#[cfg(test)]
use super::{
    CFM_COLOR, SCF_SELECTION, is_low_surrogate, preview::GET_CHAR_FORMAT, select, selection,
    tom::TextDocument, unit_at,
};
use super::{
    Change, CharFormatW, EX_LINE_FROM_CHAR, EditSubclassState, SCF_ALL, SET_CHAR_FORMAT,
    char_from_pos, dirty, is_read_only, length, message,
    overlays::char_pos,
    scroll_pos, set_scroll_pos,
    tom::{InvalidateOnDrop, RedrawEventGuard, TomFreezeUndoGuard},
    with_state, zoom,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ViewportKey {
    pub(super) width: i32,
    pub(super) height: i32,
    pub(super) first_line: i32,
    pub(super) scroll_x: i32,
    pub(super) scroll_y: i32,
    pub(super) doc_len: i32,
    pub(super) zoom: i32,
}

fn viewport_key(control: HWND) -> ViewportKey {
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    let scroll = scroll_pos(control);
    ViewportKey {
        width: client.right,
        height: client.bottom,
        first_line: message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32,
        scroll_x: scroll.x,
        scroll_y: scroll.y,
        doc_len: length(control),
        zoom: zoom(control).unwrap_or(100) as i32,
    }
}

/// Syntax colors of a document. RichEdit slows down with the number of colored spans it holds,
/// so only the text on screen and some around it has them; painting asks for more.
pub(super) struct Ink {
    pub(super) spans: Vec<HighlightSpan>,
    pub(super) default_color: u32,
    pub(super) colored: Vec<(i32, i32)>,
    /// Cached viewport bounds for which `colored` already covers the visible text.
    pub(super) last_view: Option<ViewportKey>,
    /// The text changed in an unknown way, so `spans` must be replaced before they are used.
    pub(super) stale: bool,
    pub(super) queued: bool,
}

impl Ink {
    pub(super) fn follow(&mut self, change: Change) {
        self.last_view = None;
        let from = self
            .spans
            .partition_point(|span| span.end_u16 <= change.start);
        for span in &mut self.spans[from..] {
            span.start_u16 = change.map(span.start_u16);
            span.end_u16 = change.map(span.end_u16);
        }
        for (start, end) in &mut self.colored {
            *start = change.map(*start);
            // Text typed at the end takes the color before it.
            *end = if *end == change.start {
                change.new_end
            } else {
                change.map(*end)
            };
        }
    }
}

pub(super) fn invalidate_ink_view(control: HWND) {
    with_state(control, |state| {
        if let Some(ink) = state.overlay.ink.as_mut() {
            ink.last_view = None;
        }
    });
}

/// Colors `spans`, which are in order, and gives everything else the default color.
pub fn apply_highlights(control: HWND, spans: &[HighlightSpan], default_color: u32) {
    // Syntax colors are not chosen to be readable on a contrast theme's background.
    let spans = if crate::chrome::contrast().is_some() {
        &[]
    } else {
        spans
    };
    let ink = (!spans.is_empty()).then(|| Ink {
        spans: spans.to_vec(),
        default_color,
        colored: Vec::new(),
        last_view: None,
        stale: false,
        queued: false,
    });
    let plain = ink.is_none();
    with_state(control, |state| {
        state.overlay.ink = ink;
    });
    if plain {
        set_colors(control, default_color, &[]);
    } else {
        color_visible(control);
    }
}

pub(super) const COLOR_TIMER: usize = 0x4C50;
/// Rows with more text than this are only colored where they are on screen.
pub(super) const LONG_ROW: i32 = 256;
/// RichEdit takes tens of milliseconds to color more than this.
pub(super) const MAX_COLORED: usize = 4_000;

/// The text on screen, with up to a screen around it if `wide` and a few rows if not.
pub(super) fn text_in_view(control: HWND, wide: bool) -> Vec<(i32, i32)> {
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    let char_at = |x: i32, y: i32| char_from_pos(control, POINT { x, y });
    let len = length(control);
    let row_start = |row: i32| {
        let start = message(control, EM_LINEINDEX, row as usize, 0) as i32;
        if start < 0 { len } else { start }
    };
    let first = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
    let bottom = char_at(0, client.bottom);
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
    let scroll = scroll_pos(control);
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

pub(super) fn covers(outer: &[(i32, i32)], inner: &[(i32, i32)]) -> bool {
    inner
        .iter()
        .all(|&(from, to)| outer.iter().any(|&(a, b)| a <= from && to <= b))
}

/// Asks for colors if some text on screen, or almost on screen, has none yet. They are not set
/// right away because RichEdit can paint in the middle of its own work.
pub(super) fn queue_colors(control: HWND) {
    let waiting = |ink: &Ink| !ink.stale && !ink.queued;
    let cached = with_state(control, |state| {
        let ink = state.overlay.ink.as_ref()?;
        waiting(ink).then_some(ink.last_view)
    })
    .flatten();
    let Some(cached) = cached else {
        return;
    };
    let key = viewport_key(control);
    if cached == Some(key) {
        return;
    }
    let view = text_in_view(control, false);
    let needs_timer = with_state(control, |state| {
        let Some(ink) = state.overlay.ink.as_mut() else {
            return false;
        };
        if !covers(&ink.colored, &view) {
            ink.last_view = None;
            ink.queued = true;
            true
        } else {
            ink.last_view = Some(key);
            false
        }
    })
    .unwrap_or(false);
    if needs_timer {
        unsafe { SetTimer(control, COLOR_TIMER, USER_TIMER_MINIMUM, None) };
    }
}

/// The parts of `spans` that lie in `ranges`.
pub(super) fn spans_in(spans: &[HighlightSpan], ranges: &[(i32, i32)]) -> Vec<HighlightSpan> {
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

/// Moves the syntax colors to the text on screen.
pub(super) fn color_visible(control: HWND) {
    let should_color = with_state(control, |state| {
        if let Some(ink) = state.overlay.ink.as_mut() {
            ink.queued = false;
            !ink.stale
        } else {
            false
        }
    })
    .unwrap_or(false);
    if !should_color {
        return;
    }
    let view = text_in_view(control, false);
    let ranges = text_in_view(control, true);
    let key = viewport_key(control);
    let Some((default_color, parts)) = with_state(control, |state| {
        let ink = state.overlay.ink.as_mut()?;
        if ink.stale {
            return None;
        }
        let mut ranges = ranges;
        let mut parts = spans_in(&ink.spans, &ranges);
        if parts.len() > MAX_COLORED || !covers(&ranges, &view) {
            parts = spans_in(&ink.spans, &view);
            ranges = view;
        }
        let default_color = ink.default_color;
        ink.colored = ranges;
        ink.last_view = Some(key);
        Some((default_color, parts))
    })
    .flatten() else {
        return;
    };
    set_colors(control, default_color, &parts);
}

/// Gives the whole text `default_color` and then `spans` their own. This is no edit: selection,
/// scroll position, undo history and the modified flag stay as they are.
pub(super) fn set_colors(control: HWND, default_color: u32, spans: &[HighlightSpan]) {
    with_state(control, |state| {
        let other = state
            .overlay
            .base_ink
            .is_some_and(|ink| ink != default_color);
        state.overlay.mixed_ink |= other || !spans.is_empty();
        state.overlay.base_ink = Some(default_color);
    });
    let was_dirty = dirty(control);
    let was_readonly = is_read_only(control);
    let scroll = scroll_pos(control);
    let _guard = RedrawEventGuard::suppress(control, InvalidateOnDrop::Always(0));
    if was_readonly {
        message(control, EM_SETREADONLY, 0, 0);
    }
    let tom = TomFreezeUndoGuard::acquire(control);
    let base_cf = CharFormatW::color(default_color);
    message(
        control,
        SET_CHAR_FORMAT,
        SCF_ALL,
        &base_cf as *const CharFormatW as isize,
    );
    if let Some(tom) = &tom {
        tom.color(spans);
    }
    drop(tom);
    // Ending the freeze scrolled to the caret.
    set_scroll_pos(control, scroll);
    if was_readonly {
        message(control, EM_SETREADONLY, 1, 0);
    }
    message(control, EM_SETMODIFY, usize::from(was_dirty), 0);
}

/// Gives text that undo or redo brought back the default color. Does nothing if the text never
/// had another one, as coloring a large document takes a while.
pub fn restore_default_ink(control: HWND, default_color: u32) {
    let plain = |state: &mut EditSubclassState| {
        !state.overlay.mixed_ink && state.overlay.base_ink == Some(default_color)
    };
    if !with_state(control, plain).unwrap_or(false) {
        apply_highlights(control, &[], default_color);
    }
}

pub(super) fn expire_colors(control: HWND) {
    with_state(control, |state| {
        if let Some(ink) = state.overlay.ink.as_mut() {
            ink.stale = true;
            ink.last_view = None;
        }
    });
}

/// Paints the control and lets it color what that showed, as the message loop would.
#[cfg(test)]
pub fn settle_colors(control: HWND) {
    let queued = || {
        with_state(control, |state| {
            state.overlay.ink.as_ref().is_some_and(|ink| ink.queued)
        })
        .unwrap_or(false)
    };
    for turn in 0.. {
        assert!(turn < 3, "coloring asks for more coloring");
        // Sent, as a window that others cover gets no such message.
        message(control, WM_PAINT, 0, 0);
        if !queued() {
            break;
        }
        message(control, WM_TIMER, COLOR_TIMER, 0);
    }
}

/// The colors of single characters, read without moving the selection.
#[cfg(test)]
pub(super) fn colors_at(control: HWND, places: &[i32]) -> Vec<u32> {
    let doc = TextDocument::acquire(control).unwrap();
    places
        .iter()
        .map(|&at| doc.range(at, at + 1).unwrap().font().unwrap().fore_color())
        .collect()
}

/// Looks at some 200 characters on screen. Returns how many have a syntax color, and place and
/// color of those that do not have the color `spans` gives them.
#[cfg(test)]
pub fn check_colors(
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
    places.retain(|&at| !unit_at(control, at).is_some_and(is_low_surrogate));
    places.retain(|&at| {
        let at = char_pos(control, at as usize);
        (0..client.bottom).contains(&at.y) && (0..client.right).contains(&at.x)
    });
    let expected = |at: i32| {
        let after = spans.partition_point(|span| span.end_u16 <= at);
        let span = spans.get(after).filter(|span| span.start_u16 <= at);
        span.map_or(default_color, |span| span.color)
    };
    let colors = colors_at(control, &places);
    let wrong = places.iter().copied().zip(colors);
    (
        places
            .iter()
            .filter(|&&at| expected(at) != default_color)
            .count(),
        wrong.filter(|&(at, color)| color != expected(at)).collect(),
    )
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
mod bl148_tests {
    use super::*;

    #[test]
    fn bl148_ink_follow_clears_cached_viewport_key() {
        let mut ink = Ink {
            spans: Vec::new(),
            default_color: 0,
            colored: vec![(0, 100)],
            last_view: Some(ViewportKey {
                width: 800,
                height: 600,
                first_line: 0,
                scroll_x: 0,
                scroll_y: 0,
                doc_len: 100,
                zoom: 100,
            }),
            stale: false,
            queued: false,
        };
        ink.follow(Change {
            start: 10,
            old_end: 10,
            new_end: 11,
        });
        assert_eq!(ink.last_view, None);
        assert_eq!(ink.colored, vec![(0, 101)]);
    }
}
