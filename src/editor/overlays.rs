use std::ptr::{null, null_mut};
use std::sync::Arc;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::*,
    UI::{
        Controls::*,
        Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent},
        WindowsAndMessaging::*,
    },
};

use crate::diff::{DiffBand, DiffKind, InlineSpan};
use crate::multi_cursor::Cursors;
use crate::search::CompiledQuery;

use super::{
    CR, EX_LINE_FROM_CHAR, Selection, char_from_pos, collect_visible_rows,
    cursors::multi_cursor_snapshot,
    ink::Ink,
    length,
    line_index::with_line_index,
    message, read_range, read_range_into, select, selection,
    sync::{is_simple_utf16_unit, read_line_slice},
    with_state, zoom,
};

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

pub(super) const MAX_BRACKET_SCAN: usize = 65_536;
pub(super) const MAX_OCCURRENCE_SCAN: usize = 262_144;
pub(super) const MAX_OCCURRENCE_HITS: usize = 200;
pub const MAX_FIND_VIEWPORT_UNITS: usize = 65_536;
pub const MAX_FIND_HITS: usize = 500;
pub(super) const MAX_DIAG_UNDERLINE_CHARS: usize = 120;
pub(super) const MAX_SQUIGGLE_SEGMENTS: usize = 512;

/// An inline diagnostic span anchored to a 1-based line (and optional 1-based column).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticSpan {
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub message: String,
}

/// Compiled Find query paired with optional UTF-16 `in_selection` bounds.
pub type FindQuerySpec = (Arc<CompiledQuery>, Option<(i32, i32)>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ViewportFindKey {
    first_vis: usize,
    last_vis: usize,
    doc_len: usize,
    client_h: i32,
    query_gen: u64,
    in_selection: Option<(i32, i32)>,
}

/// Scans `units` (starting at document UTF-16 offset `base_u16`) with `compiled`,
/// optionally restricted to document UTF-16 bounds `in_selection`, returning at most
/// `max_hits` sorted non-overlapping document-relative UTF-16 `(start, end)` ranges.
pub(super) fn find_matches_in_utf16_window(
    units: &[u16],
    base_u16: usize,
    compiled: &CompiledQuery,
    in_selection: Option<(i32, i32)>,
    max_hits: usize,
) -> Vec<(usize, usize)> {
    if max_hits == 0 || units.is_empty() {
        return Vec::new();
    }
    let window_end_u16 = base_u16 + units.len();
    let (range_start_u16, range_end_u16) = match in_selection {
        Some((s, e)) => {
            let s = s.max(0) as usize;
            let e = e.max(s as i32) as usize;
            if e <= base_u16 || s >= window_end_u16 {
                return Vec::new();
            }
            (s.max(base_u16) - base_u16, e.min(window_end_u16) - base_u16)
        }
        None => (0, units.len()),
    };
    if range_start_u16 >= range_end_u16 {
        return Vec::new();
    }
    // `String::from_utf16_lossy` replaces each lone surrogate (1 UTF-16 unit) with U+FFFD
    // (also 1 UTF-16 unit), keeping UTF-16 offsets 1:1 aligned with `units`.
    let text = String::from_utf16_lossy(units);
    let range_start_byte = crate::search::utf16_to_byte(&text, range_start_u16 as i32);
    let range_end_byte = range_start_byte
        + crate::search::utf16_to_byte(
            &text[range_start_byte..],
            (range_end_u16 - range_start_u16) as i32,
        );
    let mut hits = Vec::new();
    let mut prev_byte = 0usize;
    let mut prev_u16 = 0usize;
    compiled.for_each_match_in_range(&text, range_start_byte, range_end_byte, |m| {
        if m.byte_end <= m.byte_start || m.byte_start < prev_byte {
            return true;
        }
        let rel_start_u16 = prev_u16
            + crate::search::byte_to_utf16(&text[prev_byte..], m.byte_start - prev_byte) as usize;
        let rel_end_u16 = rel_start_u16
            + crate::search::byte_to_utf16(&text[m.byte_start..], m.byte_end - m.byte_start)
                as usize;
        prev_byte = m.byte_end;
        prev_u16 = rel_end_u16;
        hits.push((base_u16 + rel_start_u16, base_u16 + rel_end_u16));
        hits.len() < max_hits
    });
    hits
}

/// Computes the UTF-16 `(start, end)` range to underline for a diagnostic on a single logical line.
/// `line_start` and `line_end` are document-relative UTF-16 offsets (excluding trailing `\r`/`\n`).
/// `line_units` must be `&doc[line_start..line_end]`.
pub(super) fn diagnostic_utf16_span(
    line_start: usize,
    line_end: usize,
    line_units: &[u16],
    column: Option<usize>,
    doc_len: usize,
) -> Option<(usize, usize)> {
    if doc_len == 0 {
        return None;
    }
    let line_len = line_end.saturating_sub(line_start).min(line_units.len());
    if line_len == 0 {
        let anchor = line_start.min(doc_len);
        return Some((anchor, anchor));
    }
    let is_word =
        |u: u16| (u < 128 && (u as u8 as char).is_ascii_alphanumeric()) || u == b'_' as u16;
    let (rel_s, rel_e) = match column {
        Some(col) => {
            let off = col.saturating_sub(1).min(line_len);
            if off >= line_len {
                (line_len.saturating_sub(1), line_len)
            } else if is_word(line_units[off]) {
                let mut end = off + 1;
                while end < line_len
                    && end - off < MAX_DIAG_UNDERLINE_CHARS
                    && is_word(line_units[end])
                {
                    end += 1;
                }
                (off, end)
            } else {
                (off, (off + 1).min(line_len))
            }
        }
        None => {
            let trimmed_s = line_units[..line_len]
                .iter()
                .position(|&u| u != b' ' as u16 && u != b'\t' as u16)
                .unwrap_or(0);
            let trimmed_e = line_units[..line_len]
                .iter()
                .rposition(|&u| u != b' ' as u16 && u != b'\t' as u16)
                .map_or(line_len, |idx| idx + 1);
            let e = trimmed_e
                .max(trimmed_s + 1)
                .min(trimmed_s + MAX_DIAG_UNDERLINE_CHARS)
                .min(line_len);
            (trimmed_s, e)
        }
    };
    Some((line_start + rel_s, line_start + rel_e))
}

/// Generates zigzag squiggly polyline points from `x0` to `x1` anchored on `y_base`.
/// Bounded to `MAX_SQUIGGLE_SEGMENTS + 1` points so wide lines never stall GDI.
pub(super) fn diagnostic_squiggle_points(x0: i32, x1: i32, y_base: i32, line_h: i32) -> Vec<POINT> {
    let start_x = x0;
    let end_x = x1.max(x0 + 4);
    let amp = (line_h / 9).clamp(2, 3);
    let step = amp + 1;
    let count = ((end_x - start_x) / step).clamp(2, MAX_SQUIGGLE_SEGMENTS as i32) as usize;
    let mut pts = Vec::with_capacity(count + 1);
    for i in 0..=count {
        let px = if i == count {
            end_x
        } else {
            start_x + i as i32 * step
        };
        let py = if i % 2 == 0 { y_base } else { y_base - amp };
        pts.push(POINT { x: px, y: py });
    }
    pts
}

/// Returns the tooltip message of the first diagnostic hit rect containing `(x, y)`.
pub(super) fn hit_test_diagnostic_rect(rects: &[(RECT, String)], x: i32, y: i32) -> Option<&str> {
    rects
        .iter()
        .find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
        .map(|(_, msg)| msg.as_str())
}

/// Converts sorted `DiffBand`s into bounded normalized `(position, kind)` tick marks.
pub(super) fn diff_band_tick_positions(
    bands: &[DiffBand],
    total_lines: usize,
    max_ticks: usize,
) -> Vec<(f32, DiffKind)> {
    if bands.is_empty() || total_lines == 0 || max_ticks == 0 {
        return Vec::new();
    }
    let denom = total_lines.max(1) as f32;
    let mut raw = Vec::with_capacity(bands.len().min(max_ticks * 2));
    for band in bands {
        let pos = (band.start.saturating_sub(1) as f32 / denom).clamp(0.0, 1.0);
        raw.push((pos, band.kind));
    }
    if raw.len() <= max_ticks {
        return raw;
    }
    let step = raw.len() as f32 / max_ticks as f32;
    (0..max_ticks)
        .map(|i| raw[((i as f32 * step) as usize).min(raw.len() - 1)])
        .collect()
}

fn classify_bracket(u: u16) -> Option<(u16, bool)> {
    if u >= 128 {
        return None;
    }
    match u as u8 as char {
        '(' => Some((b')' as u16, true)),
        '[' => Some((b']' as u16, true)),
        '{' => Some((b'}' as u16, true)),
        ')' => Some((b'(' as u16, false)),
        ']' => Some((b'[' as u16, false)),
        '}' => Some((b'{' as u16, false)),
        _ => None,
    }
}

/// Probes only the 2 UTF-16 units around `caret` (`right` at `caret`, then `left` at `caret - 1`).
/// Returns `(origin, open_unit, target_unit, forward)` when touching a bracket.
pub(super) fn probe_bracket(
    caret: usize,
    left: Option<u16>,
    right: Option<u16>,
) -> Option<(usize, u16, u16, bool)> {
    if let Some(u) = right {
        if let Some((target, forward)) = classify_bracket(u) {
            return Some((caret, u, target, forward));
        }
    }
    if caret > 0 {
        if let Some(u) = left {
            if let Some((target, forward)) = classify_bracket(u) {
                return Some((caret - 1, u, target, forward));
            }
        }
    }
    None
}

/// Scans in a single direction from `origin` within `units`, bounded to `MAX_BRACKET_SCAN`.
pub(super) fn scan_bracket_direction(
    units: &[u16],
    origin: usize,
    open: u16,
    target: u16,
    forward: bool,
) -> Option<(usize, usize)> {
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

/// Finds the matching bracket `(pos_a, pos_b)` for a delimiter at or immediately before `caret`.
/// Bounded to `MAX_BRACKET_SCAN` UTF-16 units; returns `None` if unmatched or not on a bracket.
#[cfg(test)]
pub(super) fn find_matching_bracket(units: &[u16], caret: usize) -> Option<(usize, usize)> {
    if units.is_empty() {
        return None;
    }
    let left = caret.checked_sub(1).and_then(|i| units.get(i).copied());
    let right = units.get(caret).copied();
    let (origin, open, target, forward) = probe_bracket(caret, left, right)?;
    scan_bracket_direction(units, origin, open, target, forward)
}

fn is_valid_occurrence_needle(needle: &[u16]) -> bool {
    !needle.is_empty()
        && needle.len() <= 256
        && !needle.iter().any(|&u| u == CR || u == b'\n' as u16)
        && !needle
            .iter()
            .all(|&u| u == b' ' as u16 || u == b'\t' as u16)
}

/// Computes the bounded scan window `[start, end)` of size at most `max_scan` centered on `center`.
pub(super) fn occurrence_scan_window(
    doc_len: usize,
    center: usize,
    max_scan: usize,
) -> (usize, usize) {
    if doc_len <= max_scan {
        return (0, doc_len);
    }
    let half = max_scan / 2;
    let start = center.saturating_sub(half).min(doc_len - max_scan);
    (start, start + max_scan)
}

/// Searches `window` (which starts at document offset `window_start`) for up to `max_hits` exact
/// occurrences of `needle`, excluding `sel_start..sel_end`, returning document-relative offsets.
pub(super) fn find_selection_occurrences_in(
    window: &[u16],
    window_start: usize,
    needle: &[u16],
    sel_start: usize,
    sel_end: usize,
    max_hits: usize,
) -> Vec<(usize, usize)> {
    if max_hits == 0 || needle.len() > window.len() || !is_valid_occurrence_needle(needle) {
        return Vec::new();
    }
    let mut hits = Vec::new();
    let mut i = 0usize;
    let last = window.len() - needle.len();
    while i <= last {
        if &window[i..i + needle.len()] == needle {
            let abs_start = window_start + i;
            let abs_end = abs_start + needle.len();
            if !(abs_start == sel_start && abs_end == sel_end) {
                hits.push((abs_start, abs_end));
                if hits.len() >= max_hits {
                    break;
                }
            }
            i += needle.len();
        } else {
            i += 1;
        }
    }
    hits
}

/// Finds up to `max_hits` other exact occurrences of `units[sel_start..sel_end]` (excluding
/// `sel_start..sel_end` itself) within a bounded scan window, without touching Find state.
#[cfg(test)]
pub(super) fn find_selection_occurrences(
    units: &[u16],
    sel_start: usize,
    sel_end: usize,
    max_hits: usize,
) -> Vec<(usize, usize)> {
    if sel_start >= sel_end || sel_end > units.len() || max_hits == 0 {
        return Vec::new();
    }
    let needle = &units[sel_start..sel_end];
    let scan_end = units.len().min(MAX_OCCURRENCE_SCAN);
    find_selection_occurrences_in(&units[..scan_end], 0, needle, sel_start, sel_end, max_hits)
}

#[derive(Default)]
pub(super) struct OverlayState {
    pub(super) dark: bool,
    /// The color of the whole text, and whether undo could bring back any other.
    pub(super) base_ink: Option<u32>,
    pub(super) mixed_ink: bool,
    pub(super) ink: Option<Ink>,
    pub(super) visual_aids: VisualAids,
    pub(super) bracket_pair: Option<(usize, usize)>,
    pub(super) occurrence_hits: Vec<(usize, usize)>,
    /// Lines that differ from the other pane while comparing.
    pub(super) diff_bands: Vec<DiffBand>,
    /// Word/char-level inline diff highlights within paired `Changed` lines.
    pub(super) diff_inline: Vec<InlineSpan>,
    /// Color tint kind for inline spans (`Removed` on left pane, `Added` on right pane).
    pub(super) diff_inline_kind: DiffKind,
    /// Active Find query for viewport-bounded match highlights (BL-155).
    pub(super) find_query: Option<FindQuerySpec>,
    pub(super) find_query_gen: u64,
    pub(super) find_hits: Vec<(usize, usize)>,
    pub(super) find_hits_key: Option<ViewportFindKey>,
    pub(super) find_manual_hits: bool,
    /// Active inline diagnostic error underlines & hover tooltip state (BL-155).
    pub(super) diag_spans: Vec<DiagnosticSpan>,
    pub(super) diag_hit_rects: Vec<(RECT, String)>,
    pub(super) diag_tooltip: Option<HWND>,
    pub(super) diag_tooltip_text: Vec<u16>,
    pub(super) diag_tooltip_visible: bool,
    pub(super) diag_tracking_mouse: bool,
}

pub fn set_visual_aids(control: HWND, aids: VisualAids) {
    if with_state(control, |state| {
        state.overlay.visual_aids = aids;
        if !aids.highlight_brackets {
            state.overlay.bracket_pair = None;
        }
        if !aids.highlight_occurrences {
            state.overlay.occurrence_hits.clear();
        }
    })
    .is_some()
    {
        unsafe { InvalidateRect(control, null(), 0) };
    }
}

/// Sets or clears the active Find query used to highlight visible matches in the editor viewport.
pub fn set_find_query(control: HWND, query: Option<FindQuerySpec>) {
    let changed = with_state(control, |state| {
        let same_none = query.is_none() && state.overlay.find_query.is_none();
        let same_some = match (&query, &state.overlay.find_query) {
            (Some((a, asel)), Some((b, bsel))) => Arc::ptr_eq(a, b) && asel == bsel,
            _ => false,
        };
        if same_none || (same_some && !state.overlay.find_manual_hits) {
            return false;
        }
        state.overlay.find_query = query;
        state.overlay.find_query_gen = state.overlay.find_query_gen.wrapping_add(1);
        state.overlay.find_hits.clear();
        state.overlay.find_hits_key = None;
        state.overlay.find_manual_hits = false;
        true
    })
    .unwrap_or(false);
    if changed {
        unsafe { InvalidateRect(control, null(), 0) };
    }
}

/// Bumps the find-highlight revision so edited content re-scans the viewport on the next paint.
pub fn invalidate_find_highlights(control: HWND) {
    let has_query = with_state(control, |state| {
        if state.overlay.find_query.is_some() {
            state.overlay.find_query_gen = state.overlay.find_query_gen.wrapping_add(1);
            state.overlay.find_hits_key = None;
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if has_query {
        unsafe { InvalidateRect(control, null(), 0) };
    }
}

/// Sets explicit viewport Find-match UTF-16 ranges (useful for callers and tests).
#[allow(dead_code)]
pub fn set_find_highlights(control: HWND, mut hits: Vec<(usize, usize)>) {
    hits.truncate(MAX_FIND_HITS);
    let changed = with_state(control, |state| {
        if state.overlay.find_hits != hits || !state.overlay.find_manual_hits {
            state.overlay.find_hits = hits;
            state.overlay.find_manual_hits = true;
            state.overlay.find_query = None;
            state.overlay.find_hits_key = None;
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if changed {
        unsafe { InvalidateRect(control, null(), 0) };
    }
}

#[cfg(test)]
#[allow(dead_code)]
pub fn find_highlights(control: HWND) -> Vec<(usize, usize)> {
    with_state(control, |state| state.overlay.find_hits.clone()).unwrap_or_default()
}

/// Sets inline diagnostic error underlines and hover tooltip messages for `control`.
pub fn set_diagnostic_spans(control: HWND, spans: Vec<DiagnosticSpan>) {
    let changed = with_state(control, |state| {
        if state.overlay.diag_spans != spans {
            state.overlay.diag_spans = spans;
            state.overlay.diag_hit_rects.clear();
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if changed {
        hide_diagnostic_tooltip(control);
        unsafe { InvalidateRect(control, null(), 0) };
    }
}

/// Returns the diagnostic tooltip text at editor client coordinates `(x, y)`, if any.
#[allow(dead_code)]
pub fn diagnostic_tooltip_at(control: HWND, x: i32, y: i32) -> Option<String> {
    with_state(control, |state| {
        hit_test_diagnostic_rect(&state.overlay.diag_hit_rects, x, y).map(str::to_owned)
    })
    .flatten()
}

/// Returns bounded normalized `(position, kind)` tick marks for the active pane's diff bands.
pub fn diff_tick_positions(control: HWND, max_ticks: usize) -> Vec<(f32, DiffKind)> {
    let bands = with_state(control, |state| state.overlay.diff_bands.clone()).unwrap_or_default();
    if bands.is_empty() {
        return Vec::new();
    }
    let total_lines = with_line_index(control, |index| index.logical_line_count().max(1) as usize);
    diff_band_tick_positions(&bands, total_lines, max_ticks)
}

unsafe fn ensure_diag_tooltip(control: HWND) -> Option<HWND> {
    let existing = with_state(control, |state| state.overlay.diag_tooltip).flatten();
    if let Some(tip) = existing.filter(|t| !t.is_null()) {
        return Some(tip);
    }
    let tip = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            windows_sys::w!("tooltips_class32"),
            null(),
            WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            control,
            null_mut(),
            null_mut(),
            null(),
        )
    };
    if tip.is_null() {
        return None;
    }
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(control) }.max(96);
    let max_w = crate::chrome::scale_dpi(380, dpi) as isize;
    unsafe {
        SendMessageW(tip, TTM_SETMAXTIPWIDTH, 0, max_w);
    }
    let empty: [u16; 1] = [0];
    let mut ti = TTTOOLINFOW {
        cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32,
        uFlags: TTF_TRACK | TTF_ABSOLUTE,
        hwnd: control,
        uId: 1,
        rect: RECT::default(),
        hinst: null_mut(),
        lpszText: empty.as_ptr() as *mut u16,
        lParam: 0,
        lpReserved: null_mut(),
    };
    unsafe {
        SendMessageW(tip, TTM_ADDTOOLW, 0, &mut ti as *mut _ as isize);
    }
    with_state(control, |state| {
        state.overlay.diag_tooltip = Some(tip);
    });
    Some(tip)
}

/// Shows or updates the native diagnostic hover tooltip when hovering an error underline.
pub fn handle_overlay_mouse_move(control: HWND, x: i32, y: i32) {
    let Some((has_diags, already_tracking, hit_msg)) = with_state(control, |state| {
        let has_diags = !state.overlay.diag_spans.is_empty();
        let hit_msg = has_diags
            .then(|| {
                hit_test_diagnostic_rect(&state.overlay.diag_hit_rects, x, y).map(str::to_owned)
            })
            .flatten();
        (has_diags, state.overlay.diag_tracking_mouse, hit_msg)
    }) else {
        return;
    };
    if !has_diags {
        hide_diagnostic_tooltip(control);
        return;
    }
    if !already_tracking {
        let mut tme = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: control,
            dwHoverTime: 0,
        };
        if unsafe { TrackMouseEvent(&mut tme) } != 0 {
            with_state(control, |state| {
                state.overlay.diag_tracking_mouse = true;
            });
        }
    }
    let Some(msg) = hit_msg else {
        hide_diagnostic_tooltip(control);
        return;
    };
    let Some(tip) = (unsafe { ensure_diag_tooltip(control) }) else {
        return;
    };
    let wide_msg: Vec<u16> = msg.encode_utf16().chain(std::iter::once(0)).collect();
    let changed_text = with_state(control, |state| {
        let changed = state.overlay.diag_tooltip_text != wide_msg;
        if changed {
            state.overlay.diag_tooltip_text = wide_msg.clone();
        }
        changed
    })
    .unwrap_or(false);
    let mut pt = POINT { x, y };
    unsafe { ClientToScreen(control, &mut pt) };
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(control) }.max(96);
    let sx = pt.x + crate::chrome::scale_dpi(12, dpi);
    let sy = pt.y + crate::chrome::scale_dpi(18, dpi);
    let pos_lparam = ((sy as u16 as u32) << 16 | (sx as u16 as u32)) as isize;
    let mut ti = TTTOOLINFOW {
        cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32,
        uFlags: TTF_TRACK | TTF_ABSOLUTE,
        hwnd: control,
        uId: 1,
        rect: RECT::default(),
        hinst: null_mut(),
        lpszText: wide_msg.as_ptr() as *mut u16,
        lParam: 0,
        lpReserved: null_mut(),
    };
    unsafe {
        if changed_text {
            SendMessageW(tip, TTM_UPDATETIPTEXTW, 0, &mut ti as *mut _ as isize);
        }
        SendMessageW(tip, TTM_TRACKPOSITION, 0, pos_lparam);
        SendMessageW(tip, TTM_TRACKACTIVATE, 1, &mut ti as *mut _ as isize);
    }
    with_state(control, |state| {
        state.overlay.diag_tooltip_visible = true;
    });
}

/// Clears mouse-leave tracking and hides any visible diagnostic tooltip.
pub fn handle_overlay_mouse_leave(control: HWND) {
    with_state(control, |state| {
        state.overlay.diag_tracking_mouse = false;
    });
    hide_diagnostic_tooltip(control);
}

/// Hides the native diagnostic hover tooltip without destroying the HWND.
pub fn hide_diagnostic_tooltip(control: HWND) {
    let tip = with_state(control, |state| {
        if !state.overlay.diag_tooltip_visible {
            return None;
        }
        state.overlay.diag_tooltip_visible = false;
        state.overlay.diag_tooltip
    })
    .flatten();
    if let Some(tip) = tip.filter(|t| !t.is_null()) {
        let mut ti = TTTOOLINFOW {
            cbSize: std::mem::size_of::<TTTOOLINFOW>() as u32,
            uFlags: TTF_TRACK | TTF_ABSOLUTE,
            hwnd: control,
            uId: 1,
            rect: RECT::default(),
            hinst: null_mut(),
            lpszText: null_mut(),
            lParam: 0,
            lpReserved: null_mut(),
        };
        unsafe { SendMessageW(tip, TTM_TRACKACTIVATE, 0, &mut ti as *mut _ as isize) };
    }
}

/// Destroys the lazy native diagnostic tooltip HWND if created (call on `WM_NCDESTROY`).
pub fn destroy_diagnostic_tooltip(control: HWND) {
    let tip = with_state(control, |state| {
        state.overlay.diag_tooltip_visible = false;
        state.overlay.diag_tracking_mouse = false;
        state.overlay.diag_tooltip.take()
    })
    .flatten();
    if let Some(tip) = tip.filter(|t| !t.is_null()) {
        unsafe { DestroyWindow(tip) };
    }
}

/// Colors the lines that differ from the other pane, in ascending order.
/// Clearing bands also clears any inline diff highlights.
pub fn set_diff_bands(control: HWND, bands: Vec<DiffBand>) {
    let changed = with_state(control, |state| {
        let bands_changed = state.overlay.diff_bands != bands;
        let cleared_inline = bands.is_empty() && !state.overlay.diff_inline.is_empty();
        if bands_changed {
            state.overlay.diff_bands = bands;
        }
        if cleared_inline {
            state.overlay.diff_inline.clear();
        }
        bands_changed || cleared_inline
    })
    .unwrap_or(false);
    if changed {
        unsafe { InvalidateRect(control, null(), 0) };
    }
}

/// Sets word/char-level inline diff highlight spans (sorted, 1-based line-relative UTF-16 ranges).
pub fn set_diff_inline(control: HWND, kind: DiffKind, spans: Vec<InlineSpan>) {
    let changed = with_state(control, |state| {
        if state.overlay.diff_inline_kind != kind || state.overlay.diff_inline != spans {
            state.overlay.diff_inline_kind = kind;
            state.overlay.diff_inline = spans;
            true
        } else {
            false
        }
    })
    .unwrap_or(false);
    if changed {
        unsafe { InvalidateRect(control, null(), 0) };
    }
}

/// Pure binary-search slice helper returning all sorted `spans` belonging to 1-based `line`.
pub(super) fn inline_spans_for_line(spans: &[InlineSpan], line: usize) -> &[InlineSpan] {
    let start = spans.partition_point(|s| s.line < line);
    let end = start + spans[start..].partition_point(|s| s.line == line);
    &spans[start..end]
}

/// Computes the shared anchor visual row (about one-third down the shorter pane)
/// so both compare panes display the jumped hunk at the same vertical position.
pub(super) fn shared_anchor_row(
    left_vis: i32,
    right_vis: i32,
    left_row: i32,
    right_row: i32,
) -> i32 {
    let desired = left_vis.max(1).min(right_vis.max(1)) / 3;
    desired.min(left_row.max(0)).min(right_row.max(0))
}

/// Scrolls both compare panes so `left_off` and `right_off` align horizontally at a shared row.
pub fn align_diff_pair(left: HWND, left_off: i32, right: HWND, right_off: i32) {
    let mut lc = RECT::default();
    let mut rc = RECT::default();
    unsafe {
        GetClientRect(left, &mut lc);
        GetClientRect(right, &mut rc);
    }
    let lh = overlay_line_height(left).max(1);
    let rh = overlay_line_height(right).max(1);
    let left_vis = (lc.bottom / lh).max(1);
    let right_vis = (rc.bottom / rh).max(1);
    let left_row = message(left, EX_LINE_FROM_CHAR, 0, left_off.max(0) as isize).max(0) as i32;
    let right_row = message(right, EX_LINE_FROM_CHAR, 0, right_off.max(0) as isize).max(0) as i32;
    let anchor = shared_anchor_row(left_vis, right_vis, left_row, right_row);
    for (edit, target_row) in [(left, left_row), (right, right_row)] {
        let cur_top = message(edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
        let delta = (target_row - anchor) - cur_top;
        if delta != 0 {
            message(edit, EM_LINESCROLL, 0, delta as isize);
        }
    }
}

/// Returns `(kind, absolute_utf16_ranges)` for inline diff spans on visible logical lines.
fn visible_diff_inline_ranges(control: HWND, height: i32) -> (DiffKind, Vec<(usize, usize)>) {
    let (has_inline, kind) = with_state(control, |state| {
        (
            !state.overlay.diff_inline.is_empty(),
            state.overlay.diff_inline_kind,
        )
    })
    .unwrap_or((false, DiffKind::Changed));
    if !has_inline {
        return (kind, Vec::new());
    }
    let (_, rows, _) = collect_visible_rows(control, height);
    if rows.is_empty() {
        return (kind, Vec::new());
    }
    let mut lines: Vec<(usize, usize)> = Vec::new();
    with_line_index(control, |index| {
        let mut last_line = 0usize;
        for &(row_start, _) in &rows {
            let line = index.logical_caret(row_start).0 as usize;
            if line != last_line {
                last_line = line;
                if let Some(&line_start) = index.starts.get(line.saturating_sub(1)) {
                    lines.push((line, line_start as usize));
                }
            }
        }
    });
    let ranges = with_state(control, |state| {
        let spans = &state.overlay.diff_inline;
        let mut out = Vec::new();
        for (line, line_start) in lines {
            for span in inline_spans_for_line(spans, line) {
                out.push((line_start + span.start, line_start + span.end));
            }
        }
        out
    })
    .unwrap_or_default();
    (kind, ranges)
}

#[cfg(test)]
pub fn diff_bands(control: HWND) -> Vec<DiffBand> {
    with_state(control, |state| state.overlay.diff_bands.clone()).unwrap_or_default()
}

/// The visible rows that differ: their kind, top and bottom.
pub(super) fn visible_diff_rows(control: HWND, height: i32) -> Vec<(DiffKind, i32, i32)> {
    if !with_state(control, |state| !state.overlay.diff_bands.is_empty()).unwrap_or(false) {
        return Vec::new();
    }
    let (_, rows, end) = collect_visible_rows(control, height);
    let end = end.unwrap_or_else(|| {
        rows.last()
            .map_or(0, |&(_, y)| y + overlay_line_height(control))
    });
    // A wrapped line has several rows, which all get its color.
    let lines: Vec<usize> = with_line_index(control, |index| {
        let line = |&(start, _): &(usize, i32)| index.logical_caret(start).0 as usize;
        rows.iter().map(line).collect()
    });
    let bottoms = rows.iter().skip(1).map(|&(_, y)| y).chain([end]);
    with_state(control, |state| {
        let bands = &state.overlay.diff_bands;
        lines
            .into_iter()
            .zip(&rows)
            .zip(bottoms)
            .filter_map(|((line, &(_, top)), bottom)| {
                let band = bands.get(bands.partition_point(|band| band.end <= line))?;
                (band.start <= line).then_some((band.kind, top, bottom))
            })
            .collect()
    })
    .unwrap_or_default()
}

pub(super) fn safe_boundary_step(control: HWND, at: i32, len: i32) -> Option<bool> {
    if at <= 0 || at >= len {
        return Some(true);
    }
    let pair = read_line_slice(control, at - 1, at + 1)?;
    if pair.len() < 2 {
        return None;
    }
    Some(is_simple_utf16_unit(pair[0]) && is_simple_utf16_unit(pair[1]))
}

/// The text of `start..end`, grown to ends that RichEdit does not move, and where it starts.
pub(super) fn units_around(control: HWND, start: i32, end: i32) -> (i32, Vec<u16>) {
    let len = length(control);
    let (mut start, mut end) = (start.clamp(0, len), end.clamp(0, len));
    for _ in 0..64 {
        match safe_boundary_step(control, start, len) {
            Some(false) => start -= 1,
            _ => break,
        }
    }
    for _ in 0..64 {
        match safe_boundary_step(control, end, len) {
            Some(false) => end += 1,
            _ => break,
        }
    }
    (start, read_range(control, start, end))
}

/// `find_matching_bracket` for a control: probes only the 2 UTF-16 units around `caret`, then
/// scans in a single direction when touching a bracket.
pub(super) fn bracket_pair_at(control: HWND, caret: i32) -> Option<(usize, usize)> {
    let len = length(control);
    if len <= 0 || caret < 0 || caret > len {
        return None;
    }
    let probe_lo = (caret - 1).max(0);
    let probe_hi = (caret + 1).min(len);
    let (probe_base, probe) = match read_line_slice(control, probe_lo, probe_hi) {
        Some(units) => (probe_lo, units),
        None => units_around(control, probe_lo, probe_hi),
    };
    let left = (caret > 0)
        .then(|| {
            usize::try_from(caret - 1 - probe_base)
                .ok()
                .and_then(|i| probe.get(i).copied())
        })
        .flatten();
    let right = (caret < len)
        .then(|| {
            usize::try_from(caret - probe_base)
                .ok()
                .and_then(|i| probe.get(i).copied())
        })
        .flatten();
    let (origin, open, target, forward) = probe_bracket(caret as usize, left, right)?;
    let origin_i32 = origin as i32;
    let (win_start, win_end) = if forward {
        (origin_i32, origin_i32 + MAX_BRACKET_SCAN as i32 + 1)
    } else {
        (origin_i32 - MAX_BRACKET_SCAN as i32, origin_i32 + 1)
    };
    let (start, units) = units_around(control, win_start, win_end);
    let rel_origin = usize::try_from(origin_i32 - start).ok()?;
    let (a, b) = scan_bracket_direction(&units, rel_origin, open, target, forward)?;
    Some((a + start as usize, b + start as usize))
}

fn viewport_center_char(control: HWND, len: i32) -> usize {
    if len <= 0 {
        return 0;
    }
    let first_line = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize;
    let top_char = message(control, EM_LINEINDEX, first_line, 0).clamp(0, len as isize) as usize;
    let mut client = RECT::default();
    if unsafe { GetClientRect(control, &mut client) } != 0 && client.bottom > 0 {
        let bottom_char = char_from_pos(
            control,
            POINT {
                x: 0,
                y: client.bottom,
            },
        )
        .clamp(0, len) as usize;
        return top_char.saturating_add(bottom_char) / 2;
    }
    top_char
}

/// `find_selection_occurrences` for a control, centering the bounded scan window around the
/// visible viewport so occurrence highlighting works past 262K without scanning off-screen hits.
pub(super) fn occurrences_of(control: HWND, sel: Selection) -> Vec<(usize, usize)> {
    let sel_start = sel.start.max(0) as usize;
    let sel_end = sel.end.max(0) as usize;
    if sel_end <= sel_start || sel_end - sel_start > 256 {
        return Vec::new();
    }
    let doc_len = length(control).max(0) as usize;
    if doc_len == 0 || sel_end > doc_len {
        return Vec::new();
    }
    let center = viewport_center_char(control, doc_len as i32);
    let (win_start, win_end) = occurrence_scan_window(doc_len, center, MAX_OCCURRENCE_SCAN);
    let (actual_start, units) = units_around(control, win_start as i32, win_end as i32);
    let base = actual_start.max(0) as usize;
    let slice_start = win_start.saturating_sub(base).min(units.len());
    let slice_end = (slice_start + MAX_OCCURRENCE_SCAN).min(units.len());
    let scan_units = &units[slice_start..slice_end];
    let scan_base = base + slice_start;
    let own_buf: Vec<u16>;
    let needle = if sel_start >= base && sel_end <= base + units.len() {
        &units[sel_start - base..sel_end - base]
    } else {
        let (from, own) = units_around(control, sel_start as i32, sel_end as i32);
        let rel_s = (sel_start as i32 - from).max(0) as usize;
        let rel_e = (sel_end as i32 - from).clamp(rel_s as i32, own.len() as i32) as usize;
        own_buf = own[rel_s..rel_e].to_vec();
        &own_buf
    };
    find_selection_occurrences_in(
        scan_units,
        scan_base,
        needle,
        sel_start,
        sel_end,
        MAX_OCCURRENCE_HITS,
    )
}

/// Recomputes bracket-match and selection-occurrence overlays for `control`.
pub fn refresh_selection_overlays(control: HWND, allow_brackets: bool) {
    let Some((aids, is_multi)) = with_state(control, |state| {
        (
            state.overlay.visual_aids,
            state.cursor.cursors.as_ref().is_some_and(Cursors::is_multi),
        )
    }) else {
        return;
    };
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

    let Some(changed) = with_state(control, |state| {
        let changed = state.overlay.bracket_pair != new_bracket
            || state.overlay.occurrence_hits != new_occurrences;
        state.overlay.bracket_pair = new_bracket;
        state.overlay.occurrence_hits = new_occurrences;
        changed
    }) else {
        return;
    };
    if changed || aids.highlight_current_line {
        unsafe { InvalidateRect(control, null(), 0) };
    }
}

/// Jumps the caret to the matching bracket if the caret sits at or next to a paired delimiter.
pub fn jump_matching_bracket(control: HWND) -> bool {
    let sel = selection(control);
    let pos = sel.start.max(0) as usize;
    let Some((a, b)) = bracket_pair_at(control, sel.start) else {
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

pub(super) fn char_pos(control: HWND, cp: usize) -> POINT {
    let mut pt = POINT { x: 0, y: 0 };
    message(
        control,
        EM_POSFROMCHAR,
        &mut pt as *mut POINT as usize,
        cp as isize,
    );
    pt
}

pub(super) fn overlay_line_height(control: HWND) -> i32 {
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

/// Shared 1x1 memory DC + bitmap for alpha-blended highlight rectangles in a single `WM_PAINT`.
pub(super) struct AlphaTinter {
    mem: HDC,
    pixel: HBITMAP,
    old: HGDIOBJ,
}

impl AlphaTinter {
    pub(super) unsafe fn new(dc: HDC) -> Option<Self> {
        let mem = unsafe { CreateCompatibleDC(dc) };
        if mem.is_null() {
            return None;
        }
        let pixel = unsafe { CreateCompatibleBitmap(dc, 1, 1) };
        if pixel.is_null() {
            unsafe { DeleteDC(mem) };
            return None;
        }
        let old = unsafe { SelectObject(mem, pixel as _) };
        Some(Self { mem, pixel, old })
    }

    unsafe fn blend_rect(&self, dc: HDC, rect: RECT, color: u32, alpha: u8) {
        unsafe {
            SetPixel(self.mem, 0, 0, color);
            let blend = BLENDFUNCTION {
                BlendOp: 0,
                BlendFlags: 0,
                SourceConstantAlpha: alpha,
                AlphaFormat: 0,
            };
            AlphaBlend(
                dc,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                self.mem,
                0,
                0,
                1,
                1,
                blend,
            );
        }
    }
}

impl Drop for AlphaTinter {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem, self.old);
            DeleteObject(self.pixel as _);
            DeleteDC(self.mem);
        }
    }
}

/// Paints RichEdit, then draws the extra selections and carets clipped to the repainted area.
pub(super) unsafe fn paint_with_cursors(
    hwnd: HWND,
    orig: WNDPROC,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let multi = multi_cursor_snapshot(hwnd);
    let (aids, dark, bracket_pair, occurrences, comparing, has_find, has_diag) =
        match with_state(hwnd, |state| {
            let occurrences = if state.overlay.occurrence_hits.is_empty() {
                Vec::new()
            } else {
                state.overlay.occurrence_hits.clone()
            };
            let has_find = state.overlay.find_query.is_some()
                || (state.overlay.find_manual_hits && !state.overlay.find_hits.is_empty());
            let has_diag = !state.overlay.diag_spans.is_empty();
            (
                state.overlay.visual_aids,
                state.overlay.dark,
                state.overlay.bracket_pair,
                occurrences,
                !state.overlay.diff_bands.is_empty() || !state.overlay.diff_inline.is_empty(),
                has_find,
                has_diag,
            )
        }) {
            Some(snapshot) => snapshot,
            None => {
                return unsafe { CallWindowProcW(orig, hwnd, WM_PAINT, w, l) };
            }
        };
    let needs_tint = multi.is_some()
        || comparing
        || aids.highlight_current_line
        || !occurrences.is_empty()
        || bracket_pair.is_some()
        || has_find;
    if !needs_tint && !aids.show_whitespace && !has_diag {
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
                let contrast = crate::chrome::contrast();
                let tinter = if needs_tint && contrast.is_none() {
                    AlphaTinter::new(dc)
                } else {
                    None
                };
                draw_visual_overlays(
                    hwnd,
                    dc,
                    tinter.as_ref(),
                    aids,
                    dark,
                    bracket_pair,
                    &occurrences,
                    multi.is_some(),
                );
                if let Some((cursors, cur_dark)) = multi {
                    draw_cursors(hwnd, dc, tinter.as_ref(), &cursors, cur_dark);
                }
                drop(tinter);
                ReleaseDC(hwnd, dc);
            }
        }
        DeleteObject(region as _);
        result
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) unsafe fn draw_visual_overlays(
    control: HWND,
    dc: HDC,
    tinter: Option<&AlphaTinter>,
    aids: VisualAids,
    dark: bool,
    bracket_pair: Option<(usize, usize)>,
    occurrences: &[(usize, usize)],
    has_multi: bool,
) {
    let (has_find, has_diag) = with_state(control, |state| {
        let has_find = state.overlay.find_query.is_some()
            || (state.overlay.find_manual_hits && !state.overlay.find_hits.is_empty());
        let has_diag = !state.overlay.diag_spans.is_empty();
        (has_find, has_diag)
    })
    .unwrap_or((false, false));
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    let line_h = overlay_line_height(control);
    let char_w = (line_h / 2).max(4);
    let len = length(control).max(0) as usize;
    let contrast = crate::chrome::contrast();

    if tinter.is_some() || contrast.is_some() {
        unsafe {
            draw_tinted_overlays(
                control,
                dc,
                tinter,
                client,
                line_h,
                char_w,
                len,
                aids,
                dark,
                contrast,
                bracket_pair,
                occurrences,
                has_multi,
                has_find,
            );
        }
    }
    if aids.show_whitespace && len > 0 {
        unsafe {
            draw_whitespace_markers(control, dc, client, line_h, char_w, dark, contrast);
        }
    }
    if has_diag && len > 0 {
        unsafe {
            draw_diagnostic_underlines(control, dc, client, line_h, char_w, len, dark, contrast);
        }
    }
}

/// Computes (and caches) visible Find-match UTF-16 ranges for the current viewport.
fn viewport_find_hits(control: HWND, client_h: i32, doc_len: usize) -> Vec<(usize, usize)> {
    let Some((manual, query_opt, query_gen, cached_key, cached_hits, lines_dirty)) =
        with_state(control, |state| {
            (
                state.overlay.find_manual_hits,
                state.overlay.find_query.clone(),
                state.overlay.find_query_gen,
                state.overlay.find_hits_key,
                state.overlay.find_hits.clone(),
                state.lines.dirty,
            )
        })
    else {
        return Vec::new();
    };
    if manual {
        return cached_hits;
    }
    let Some((compiled, in_selection)) = query_opt else {
        return Vec::new();
    };
    if doc_len == 0 {
        return Vec::new();
    }
    let first_vis = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize;
    let line_h = overlay_line_height(control).max(1);
    let vis_rows = (client_h / line_h).max(1) as usize + 2;
    let last_vis = first_vis + vis_rows;
    let key = ViewportFindKey {
        first_vis,
        last_vis,
        doc_len,
        client_h,
        query_gen,
        in_selection,
    };
    if !lines_dirty && cached_key == Some(key) {
        return cached_hits;
    }
    let start_i32 = message(control, EM_LINEINDEX, first_vis, 0) as i32;
    if start_i32 < 0 {
        return Vec::new();
    }
    let end_i32 = {
        let next = message(control, EM_LINEINDEX, last_vis, 0) as i32;
        if next < 0 { doc_len as i32 } else { next }
    };
    let win_start = start_i32.clamp(0, doc_len as i32) as usize;
    let win_end = end_i32
        .clamp(win_start as i32, doc_len as i32)
        .min((win_start + MAX_FIND_VIEWPORT_UNITS) as i32) as usize;
    let (actual_start, units) = units_around(control, win_start as i32, win_end as i32);
    let hits = find_matches_in_utf16_window(
        &units,
        actual_start.max(0) as usize,
        &compiled,
        in_selection,
        MAX_FIND_HITS,
    );
    with_state(control, |state| {
        if !state.overlay.find_manual_hits && state.overlay.find_query_gen == query_gen {
            state.overlay.find_hits = hits.clone();
            state.overlay.find_hits_key = (!state.lines.dirty).then_some(key);
        }
    });
    hits
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_utf16_span_rects(
    control: HWND,
    client: RECT,
    line_h: i32,
    char_w: i32,
    len: usize,
    s: usize,
    e: usize,
    first_vis: isize,
    vis_rows: isize,
    mut draw_rect: impl FnMut(RECT),
) {
    if e > len || s >= e {
        return;
    }
    let p0 = char_pos(control, s);
    let p1 = char_pos(control, e);
    if p0.y == p1.y {
        if p0.y >= -line_h && p0.y < client.bottom {
            let w = (p1.x - p0.x).max((char_w / 2).max(3));
            draw_rect(RECT {
                left: p0.x,
                top: p0.y,
                right: p0.x + w,
                bottom: p0.y + line_h,
            });
        }
        return;
    }
    let first = message(control, EX_LINE_FROM_CHAR, 0, s as isize).max(first_vis);
    let last = message(control, EX_LINE_FROM_CHAR, 0, e as isize).min(first_vis + vis_rows);
    for row in first..=last {
        let row_start = message(control, EM_LINEINDEX, row as usize, 0);
        if row_start < 0 {
            break;
        }
        let next = message(control, EM_LINEINDEX, (row + 1) as usize, 0);
        let next = if next < 0 { len } else { next as usize };
        let seg_s = s.max(row_start as usize);
        let seg_e = e.min(next);
        if seg_s >= seg_e {
            continue;
        }
        let top_left = char_pos(control, seg_s);
        if top_left.y < -line_h || top_left.y >= client.bottom {
            continue;
        }
        let right_x = if seg_e == next && seg_e < len {
            char_pos(control, seg_e - 1).x + char_w
        } else {
            char_pos(control, seg_e).x
        };
        let w = (right_x - top_left.x).max((char_w / 2).max(3));
        draw_rect(RECT {
            left: top_left.x,
            top: top_left.y,
            right: top_left.x + w,
            bottom: top_left.y + line_h,
        });
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_diagnostic_underlines(
    control: HWND,
    dc: HDC,
    client: RECT,
    line_h: i32,
    char_w: i32,
    len: usize,
    dark: bool,
    contrast: Option<crate::chrome::Palette>,
) {
    let spans = with_state(control, |state| state.overlay.diag_spans.clone()).unwrap_or_default();
    if spans.is_empty() {
        return;
    }
    let first_vis = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0);
    let vis_rows = (client.bottom / line_h.max(1)) as isize + 2;
    let color = match contrast {
        Some(palette) => palette.ink,
        None if dark => crate::chrome::rgb(246, 116, 108),
        None => crate::chrome::rgb(208, 46, 38),
    };
    let pen = unsafe { CreatePen(PS_SOLID, 1, color) };
    let old_pen = if !pen.is_null() {
        unsafe { SelectObject(dc, pen as _) }
    } else {
        null_mut()
    };
    let mut hit_rects: Vec<(RECT, String)> = Vec::with_capacity(spans.len());
    for span in spans {
        let target_line = span.line.unwrap_or(1).max(1);
        let Some((line_start, line_end)) = with_line_index(control, |index| {
            let line_start = index.logical_line_offset(target_line)? as usize;
            let raw_end = index
                .starts
                .get(target_line)
                .map_or(index.len as usize, |&next| next as usize);
            Some((line_start, raw_end))
        }) else {
            continue;
        };
        let (base, units) = units_around(control, line_start as i32, line_end as i32);
        let rel_s = (line_start as i32 - base).max(0) as usize;
        let rel_e = (line_end as i32 - base).clamp(rel_s as i32, units.len() as i32) as usize;
        let mut line_units = &units[rel_s..rel_e];
        while line_units
            .last()
            .is_some_and(|&u| u == CR || u == b'\n' as u16)
        {
            line_units = &line_units[..line_units.len() - 1];
        }
        let trimmed_end = line_start + line_units.len();
        let Some((s, e)) =
            diagnostic_utf16_span(line_start, trimmed_end, line_units, span.column, len)
        else {
            continue;
        };
        let mut draw_squiggle = |rect: RECT| {
            let y_base = (rect.bottom - 1).max(rect.top + 2);
            let pts = diagnostic_squiggle_points(rect.left, rect.right, y_base, line_h);
            if pts.len() >= 2 && !pen.is_null() {
                unsafe { Polyline(dc, pts.as_ptr(), pts.len() as i32) };
            }
            hit_rects.push((rect, span.message.clone()));
        };
        if s == e {
            let pt = char_pos(control, s.min(len));
            if pt.y >= -line_h && pt.y < client.bottom {
                draw_squiggle(RECT {
                    left: pt.x,
                    top: pt.y,
                    right: pt.x + char_w.max(6),
                    bottom: pt.y + line_h,
                });
            }
        } else {
            unsafe {
                draw_utf16_span_rects(
                    control,
                    client,
                    line_h,
                    char_w,
                    len,
                    s,
                    e,
                    first_vis,
                    vis_rows,
                    draw_squiggle,
                );
            }
        }
    }
    if !pen.is_null() {
        unsafe {
            SelectObject(dc, old_pen);
            DeleteObject(pen as _);
        }
    }
    with_state(control, |state| {
        state.overlay.diag_hit_rects = hit_rects;
    });
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_tinted_overlays(
    control: HWND,
    dc: HDC,
    tinter: Option<&AlphaTinter>,
    client: RECT,
    line_h: i32,
    char_w: i32,
    len: usize,
    aids: VisualAids,
    dark: bool,
    contrast: Option<crate::chrome::Palette>,
    bracket_pair: Option<(usize, usize)>,
    occurrences: &[(usize, usize)],
    has_multi: bool,
    has_find: bool,
) {
    let contrast_brush = contrast.map(|palette| unsafe { CreateSolidBrush(palette.ink) });
    // Tints the text, or frames it in high contrast, where a tint could make it unreadable.
    let mark = |left: i32, top: i32, width: i32, height: i32, tint: u32, alpha: u8| {
        let rect = RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        };
        if let Some(brush) = contrast_brush {
            if !brush.is_null() {
                unsafe { FrameRect(dc, &rect, brush) };
            }
            return;
        }
        if let Some(tinter) = tinter {
            unsafe { tinter.blend_rect(dc, rect, tint, alpha) };
        }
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

    // Word/char-level inline diff highlights (BL-157).
    let (inline_kind, inline_ranges) = visible_diff_inline_ranges(control, client.bottom);
    if !inline_ranges.is_empty() {
        let inline_color = match inline_kind {
            DiffKind::Removed => 0x0030_40E0,
            DiffKind::Added => 0x0050_A030,
            DiffKind::Changed => 0x0020_A0E0,
        };
        let inline_alpha = if dark { 105 } else { 80 };
        let first_vis = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0);
        let vis_rows = (client.bottom / line_h.max(1)) as isize + 2;
        for (s, e) in inline_ranges {
            if e > len || s >= e {
                continue;
            }
            let p0 = char_pos(control, s);
            let p1 = char_pos(control, e);
            let draw_inline = |rect: RECT| {
                if let Some(brush) = contrast_brush {
                    if !brush.is_null() {
                        let underline = RECT {
                            left: rect.left,
                            top: (rect.bottom - 2).max(rect.top),
                            right: rect.right,
                            bottom: rect.bottom,
                        };
                        unsafe { FillRect(dc, &underline, brush) };
                    }
                    return;
                }
                if let Some(tinter) = tinter {
                    unsafe { tinter.blend_rect(dc, rect, inline_color, inline_alpha) };
                }
            };
            if p0.y == p1.y {
                if p0.y >= -line_h && p0.y < client.bottom {
                    let w = (p1.x - p0.x).max((char_w / 2).max(3));
                    draw_inline(RECT {
                        left: p0.x,
                        top: p0.y,
                        right: p0.x + w,
                        bottom: p0.y + line_h,
                    });
                }
            } else {
                let first = message(control, EX_LINE_FROM_CHAR, 0, s as isize).max(first_vis);
                let last =
                    message(control, EX_LINE_FROM_CHAR, 0, e as isize).min(first_vis + vis_rows);
                for row in first..=last {
                    let row_start = message(control, EM_LINEINDEX, row as usize, 0);
                    if row_start < 0 {
                        break;
                    }
                    let next = message(control, EM_LINEINDEX, (row + 1) as usize, 0);
                    let next = if next < 0 { len } else { next as usize };
                    let seg_s = s.max(row_start as usize);
                    let seg_e = e.min(next);
                    if seg_s >= seg_e {
                        continue;
                    }
                    let top_left = char_pos(control, seg_s);
                    if top_left.y < -line_h || top_left.y >= client.bottom {
                        continue;
                    }
                    let right_x = if seg_e == next && seg_e < len {
                        char_pos(control, seg_e - 1).x + char_w
                    } else {
                        char_pos(control, seg_e).x
                    };
                    let w = (right_x - top_left.x).max((char_w / 2).max(3));
                    draw_inline(RECT {
                        left: top_left.x,
                        top: top_left.y,
                        right: top_left.x + w,
                        bottom: top_left.y + line_h,
                    });
                }
            }
        }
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

    // 1.5. Viewport Find-match highlights (BL-155).
    if has_find && len > 0 {
        let find_hits = viewport_find_hits(control, client.bottom, len);
        if !find_hits.is_empty() {
            let sel = selection(control);
            let sel_range = (sel.start.max(0) as usize, sel.end.max(0) as usize);
            let (tint, alpha) = if dark {
                (crate::chrome::rgb(218, 165, 32), 85)
            } else {
                (crate::chrome::rgb(250, 204, 60), 90)
            };
            let first_vis = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0);
            let vis_rows = (client.bottom / line_h.max(1)) as isize + 2;
            for (s, e) in find_hits {
                if (s, e) == sel_range {
                    continue;
                }
                unsafe {
                    draw_utf16_span_rects(
                        control,
                        client,
                        line_h,
                        char_w,
                        len,
                        s,
                        e,
                        first_vis,
                        vis_rows,
                        |rect| {
                            mark(
                                rect.left,
                                rect.top,
                                rect.right - rect.left,
                                rect.bottom - rect.top,
                                tint,
                                alpha,
                            );
                        },
                    );
                }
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

    if let Some(brush) = contrast_brush {
        if !brush.is_null() {
            unsafe { DeleteObject(brush as _) };
        }
    }
}

unsafe fn draw_whitespace_markers(
    control: HWND,
    dc: HDC,
    client: RECT,
    line_h: i32,
    char_w: i32,
    dark: bool,
    contrast: Option<crate::chrome::Palette>,
) {
    let first_vis = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize;
    let vis_count = (client.bottom / line_h.max(1)) as usize + 2;
    let faint = if dark { 0x0066_6666 } else { 0x00B0_B0B0 };
    let marker_color = contrast.map_or(faint, |palette| palette.ink);
    unsafe {
        let brush = CreateSolidBrush(marker_color);
        let pen = CreatePen(PS_SOLID, 1, marker_color);
        let old_pen = SelectObject(dc, pen as _);
        let mut buf: Vec<u16> = Vec::new();
        for line_idx in first_vis..first_vis + vis_count {
            let start = message(control, EM_LINEINDEX, line_idx, 0);
            if start < 0 {
                break;
            }
            let line_len = message(control, EM_LINELENGTH, start as usize, 0).max(0) as usize;
            if line_len == 0 {
                continue;
            }
            let line_start = start as usize;
            let mut range_start = line_start;
            let mut range_end = line_start + line_len;
            if line_len > 512 {
                let line_y = char_pos(control, line_start).y + 1;
                let vis_left = char_from_pos(control, POINT { x: 0, y: line_y }) as usize;
                let vis_right = char_from_pos(
                    control,
                    POINT {
                        x: client.right,
                        y: line_y,
                    },
                ) as usize;
                range_start = vis_left.saturating_sub(4).clamp(line_start, range_end);
                range_end = vis_right.saturating_add(4).clamp(range_start, range_end);
            }
            let copied = read_range_into(control, range_start as i32, range_end as i32, &mut buf);
            if copied == 0 {
                continue;
            }
            for (rel, &u) in buf[..copied].iter().enumerate() {
                if u != b' ' as u16 && u != b'\t' as u16 {
                    continue;
                }
                let pos = range_start + rel;
                let p0 = char_pos(control, pos);
                if p0.y < -line_h
                    || p0.y > client.bottom
                    || p0.x > client.right
                    || p0.x < -char_w * 4
                {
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

pub(super) unsafe fn draw_cursors(
    control: HWND,
    dc: HDC,
    tinter: Option<&AlphaTinter>,
    cursors: &Cursors,
    dark: bool,
) {
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    let len = length(control).max(0) as usize;
    let line_h = overlay_line_height(control);
    let char_w = (line_h / 2).max(4);
    let extras = &cursors.sels[..cursors.sels.len().saturating_sub(1)];
    let first_visible = message(control, EM_GETFIRSTVISIBLELINE, 0, 0).max(0);
    let visible_lines = (client.bottom / line_h.max(1)) as isize + 2;

    unsafe {
        if let Some(tinter) = tinter {
            let color = GetSysColor(COLOR_HIGHLIGHT);
            let alpha = if dark { 140 } else { 100 };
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
                    let rect = RECT {
                        left: top_left.x,
                        top: top_left.y,
                        right: top_left.x + width,
                        bottom: top_left.y + line_h,
                    };
                    tinter.blend_rect(dc, rect, color, alpha);
                }
            }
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

#[cfg(test)]
mod bl148_tests {
    use super::*;

    fn u(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    #[test]
    fn bl148_probe_bracket_checks_only_adjacent_two_units_and_prefers_right() {
        assert_eq!(probe_bracket(5, Some(b'a' as u16), Some(b'b' as u16)), None);
        assert_eq!(probe_bracket(0, Some(b'(' as u16), Some(b'a' as u16)), None);
        assert_eq!(
            probe_bracket(5, Some(b')' as u16), Some(b'(' as u16)),
            Some((5, b'(' as u16, b')' as u16, true))
        );
        assert_eq!(
            probe_bracket(5, Some(b')' as u16), Some(b'a' as u16)),
            Some((4, b')' as u16, b'(' as u16, false))
        );
        assert_eq!(probe_bracket(5, Some(0xD83D), Some(0xDE00)), None);
    }

    #[test]
    fn bl148_scan_bracket_direction_respects_direction_and_bound() {
        let units = u("(a[b]c)");
        assert_eq!(
            scan_bracket_direction(&units, 0, b'(' as u16, b')' as u16, true),
            Some((0, 6))
        );
        assert_eq!(
            scan_bracket_direction(&units, 6, b')' as u16, b'(' as u16, false),
            Some((0, 6))
        );
        // Forward scan from a closing bracket finds nothing because it only scans forward.
        assert_eq!(
            scan_bracket_direction(&units, 6, b')' as u16, b'(' as u16, true),
            None
        );

        let mut far = vec![b'(' as u16];
        far.extend(std::iter::repeat_n(b'x' as u16, MAX_BRACKET_SCAN));
        far.push(b')' as u16);
        assert_eq!(
            scan_bracket_direction(&far, 0, b'(' as u16, b')' as u16, true),
            None
        );
        far.remove(1);
        assert_eq!(
            scan_bracket_direction(&far, 0, b'(' as u16, b')' as u16, true),
            Some((0, MAX_BRACKET_SCAN))
        );
    }

    #[test]
    fn bl148_occurrence_window_centers_past_262k_and_shifts_offsets() {
        let doc_len = MAX_OCCURRENCE_SCAN * 3;
        assert_eq!(
            occurrence_scan_window(100, 50, MAX_OCCURRENCE_SCAN),
            (0, 100)
        );
        assert_eq!(
            occurrence_scan_window(doc_len, 0, MAX_OCCURRENCE_SCAN),
            (0, MAX_OCCURRENCE_SCAN)
        );
        assert_eq!(
            occurrence_scan_window(doc_len, doc_len, MAX_OCCURRENCE_SCAN),
            (doc_len - MAX_OCCURRENCE_SCAN, doc_len)
        );
        let center = MAX_OCCURRENCE_SCAN + 100_000;
        let (ws, we) = occurrence_scan_window(doc_len, center, MAX_OCCURRENCE_SCAN);
        assert_eq!(we - ws, MAX_OCCURRENCE_SCAN);
        assert_eq!(ws, center - MAX_OCCURRENCE_SCAN / 2);

        let mut window = vec![b' ' as u16; 100];
        let needle = u("needle");
        window[10..16].copy_from_slice(&needle);
        window[40..46].copy_from_slice(&needle);
        window[80..86].copy_from_slice(&needle);
        let window_start = 300_000;
        let hits = find_selection_occurrences_in(
            &window,
            window_start,
            &needle,
            window_start + 40,
            window_start + 46,
            MAX_OCCURRENCE_HITS,
        );
        assert_eq!(
            hits,
            vec![
                (window_start + 10, window_start + 16),
                (window_start + 80, window_start + 86)
            ]
        );
        assert!(
            find_selection_occurrences_in(&window, window_start, &u("  "), 0, 2, 10).is_empty()
        );
        assert!(
            find_selection_occurrences_in(&window, window_start, &u("a\nb"), 0, 3, 10).is_empty()
        );
    }

    #[test]
    fn bl157_inline_span_lookup_and_shared_anchor_row() {
        let spans = vec![
            InlineSpan {
                line: 2,
                start: 1,
                end: 4,
            },
            InlineSpan {
                line: 2,
                start: 7,
                end: 9,
            },
            InlineSpan {
                line: 5,
                start: 0,
                end: 3,
            },
            InlineSpan {
                line: 10,
                start: 2,
                end: 5,
            },
        ];
        assert!(inline_spans_for_line(&spans, 1).is_empty());
        assert_eq!(inline_spans_for_line(&spans, 2).len(), 2);
        assert_eq!(inline_spans_for_line(&spans, 5), &spans[2..3]);
        assert!(inline_spans_for_line(&spans, 6).is_empty());
        assert_eq!(inline_spans_for_line(&spans, 10), &spans[3..4]);

        // Shared anchor keeps both panes aligned at ~1/3 of the shorter viewport, clamped to top.
        assert_eq!(shared_anchor_row(30, 30, 50, 80), 10);
        assert_eq!(shared_anchor_row(30, 18, 50, 80), 6);
        assert_eq!(shared_anchor_row(30, 30, 2, 80), 2);
        assert_eq!(shared_anchor_row(30, 30, 50, 0), 0);
    }

    #[test]
    fn bl155_find_matches_in_utf16_window_maps_unicode_and_bounds() {
        let doc = "hello 🌍 world\nhello rust\nHELLO again";
        let units = u(doc);
        let base = 100usize;
        let compiled = CompiledQuery::compile(
            "hello",
            crate::search::SearchOptions {
                match_case: false,
                regex: false,
                whole_word: true,
            },
        )
        .unwrap();
        let hits = find_matches_in_utf16_window(&units, base, &compiled, None, 10);
        assert_eq!(hits.len(), 3);
        let slice_of =
            |(s, e): (usize, usize)| String::from_utf16_lossy(&units[s - base..e - base]);
        assert_eq!(slice_of(hits[0]), "hello");
        assert_eq!(slice_of(hits[1]), "hello");
        assert_eq!(slice_of(hits[2]), "HELLO");

        // Respects max_hits bound.
        assert_eq!(
            find_matches_in_utf16_window(&units, base, &compiled, None, 2).len(),
            2
        );

        // Respects in_selection bounds (exclude first match).
        let sel_hits = find_matches_in_utf16_window(
            &units,
            base,
            &compiled,
            Some(((base + 10) as i32, (base + units.len()) as i32)),
            10,
        );
        assert_eq!(sel_hits, hits[1..].to_vec());

        // Handles lone surrogate without shifting subsequent match offsets.
        let mut with_surrogate = vec![0xD800u16, b' ' as u16];
        with_surrogate.extend(u("hello world"));
        let sur_hits = find_matches_in_utf16_window(&with_surrogate, 0, &compiled, None, 10);
        assert_eq!(sur_hits, vec![(2, 7)]);
    }

    #[test]
    fn bl155_diagnostic_span_and_squiggle_and_tooltip_hit_test() {
        let line = u("  let bad_token = 42;");
        // Word token underline from column 7 ("bad_token").
        assert_eq!(
            diagnostic_utf16_span(10, 31, &line, Some(7), 100),
            Some((16, 25))
        );
        // Punctuation column underlines single char.
        assert_eq!(
            diagnostic_utf16_span(10, 31, &line, Some(21), 100),
            Some((30, 31))
        );
        // Past EOL clamps to last character.
        assert_eq!(
            diagnostic_utf16_span(10, 31, &line, Some(99), 100),
            Some((30, 31))
        );
        // No column underlines trimmed line content.
        assert_eq!(
            diagnostic_utf16_span(10, 31, &line, None, 100),
            Some((12, 31))
        );
        // Empty line in non-empty doc yields anchor point; empty doc yields None.
        assert_eq!(diagnostic_utf16_span(5, 5, &[], Some(1), 20), Some((5, 5)));
        assert_eq!(diagnostic_utf16_span(0, 0, &[], Some(1), 0), None);

        // Squiggle points stay bounded and alternate y.
        let pts = diagnostic_squiggle_points(10, 50, 30, 18);
        assert!(pts.len() >= 3 && pts.len() <= MAX_SQUIGGLE_SEGMENTS + 1);
        assert_eq!(pts.first().unwrap().x, 10);
        assert_eq!(pts.last().unwrap().x, 50);
        assert_ne!(pts[0].y, pts[1].y);

        let huge_pts = diagnostic_squiggle_points(0, 50_000, 30, 18);
        assert_eq!(huge_pts.len(), MAX_SQUIGGLE_SEGMENTS + 1);

        // Tooltip hit-testing checks half-open rect bounds.
        let rects = vec![
            (
                RECT {
                    left: 10,
                    top: 20,
                    right: 50,
                    bottom: 40,
                },
                "unexpected token".to_owned(),
            ),
            (
                RECT {
                    left: 60,
                    top: 20,
                    right: 90,
                    bottom: 40,
                },
                "missing brace".to_owned(),
            ),
        ];
        assert_eq!(
            hit_test_diagnostic_rect(&rects, 10, 20),
            Some("unexpected token")
        );
        assert_eq!(hit_test_diagnostic_rect(&rects, 50, 20), None);
        assert_eq!(
            hit_test_diagnostic_rect(&rects, 75, 39),
            Some("missing brace")
        );
        assert_eq!(hit_test_diagnostic_rect(&rects, 75, 40), None);

        // Diff band tick positions normalize and cap cleanly.
        let bands: Vec<DiffBand> = (1..=50)
            .map(|i| DiffBand {
                start: i,
                end: i + 1,
                kind: DiffKind::Changed,
            })
            .collect();
        let ticks = diff_band_tick_positions(&bands, 100, 10);
        assert_eq!(ticks.len(), 10);
        assert!(ticks.iter().all(|(p, _)| (0.0..=1.0).contains(p)));
        assert!(diff_band_tick_positions(&[], 100, 10).is_empty());
        assert!(diff_band_tick_positions(&bands, 0, 10).is_empty());
    }
}
