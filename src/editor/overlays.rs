use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::*,
    UI::{Controls::*, WindowsAndMessaging::*},
};

use crate::diff::{DiffBand, DiffKind};
use crate::multi_cursor::Cursors;

use super::{
    CR, EX_LINE_FROM_CHAR, Selection, char_from_pos, collect_visible_rows,
    cursors::multi_cursor_snapshot,
    ink::Ink,
    length,
    line_index::with_line_index,
    message, read_range, read_range_into, select, selection,
    sync::{is_simple_utf16_unit, unit_at},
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

/// Finds the matching bracket `(pos_a, pos_b)` for a delimiter at or immediately before `caret`.
/// Bounded to `MAX_BRACKET_SCAN` UTF-16 units; returns `None` if unmatched or not on a bracket.
pub(super) fn find_matching_bracket(units: &[u16], caret: usize) -> Option<(usize, usize)> {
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

/// Colors the lines that differ from the other pane, in ascending order.
pub fn set_diff_bands(control: HWND, bands: Vec<DiffBand>) {
    let changed = with_state(control, |state| {
        if state.overlay.diff_bands != bands {
            state.overlay.diff_bands = bands;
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
    let left = unit_at(control, at - 1)?;
    let right = unit_at(control, at)?;
    Some(is_simple_utf16_unit(left) && is_simple_utf16_unit(right))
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

/// `find_matching_bracket` for a control, reading only the text it can look at.
pub(super) fn bracket_pair_at(control: HWND, caret: i32) -> Option<(usize, usize)> {
    let reach = MAX_BRACKET_SCAN as i32 + 2;
    let (start, units) = units_around(control, caret - reach, caret + reach);
    let (a, b) = find_matching_bracket(&units, usize::try_from(caret - start).ok()?)?;
    Some((a + start as usize, b + start as usize))
}

/// `find_selection_occurrences` for a control, reading only the text it can look at.
pub(super) fn occurrences_of(control: HWND, sel: Selection) -> Vec<(usize, usize)> {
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
    let (aids, dark, bracket_pair, occurrences, comparing) = match with_state(hwnd, |state| {
        (
            state.overlay.visual_aids,
            state.overlay.dark,
            state.overlay.bracket_pair,
            state.overlay.occurrence_hits.clone(),
            !state.overlay.diff_bands.is_empty(),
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
        || bracket_pair.is_some();
    if !needs_tint && !aids.show_whitespace {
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
                let tinter = if needs_tint {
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
    let mut client = RECT::default();
    unsafe { GetClientRect(control, &mut client) };
    let line_h = overlay_line_height(control);
    let char_w = (line_h / 2).max(4);
    let len = length(control).max(0) as usize;
    let contrast = crate::chrome::contrast();

    if let Some(tinter) = tinter {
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
            );
        }
    }
    if aids.show_whitespace && len > 0 {
        unsafe {
            draw_whitespace_markers(control, dc, client, line_h, char_w, dark, contrast);
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_tinted_overlays(
    control: HWND,
    dc: HDC,
    tinter: &AlphaTinter,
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
) {
    // Tints the text, or frames it in high contrast, where a tint could make it unreadable.
    let mark = |left: i32, top: i32, width: i32, height: i32, tint: u32, alpha: u8| {
        let rect = RECT {
            left,
            top,
            right: left + width,
            bottom: top + height,
        };
        if let Some(palette) = contrast {
            unsafe {
                let brush = CreateSolidBrush(palette.ink);
                FrameRect(dc, &rect, brush);
                DeleteObject(brush as _);
            }
            return;
        }
        unsafe { tinter.blend_rect(dc, rect, tint, alpha) };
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
