use windows_sys::Win32::Foundation::HWND;

use super::{
    CR, LF, raw_utf16,
    sync::{Change, is_simple_utf16_unit},
    with_state,
};

#[derive(Debug, Clone)]
pub(super) struct LineIndex {
    pub(super) starts: Vec<u32>,
    pub(super) len: u32,
}

impl LineIndex {
    pub(super) fn from_utf16(units: &[u16]) -> Self {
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
    pub(super) fn splice(&mut self, change: Change, units: &[u16]) {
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

    pub(super) fn logical_line_count(&self) -> i32 {
        i32::try_from(self.starts.len()).unwrap_or(i32::MAX)
    }

    pub(super) fn longest_line(&self) -> u32 {
        let ends = self.starts[1..].iter().chain([&self.len]);
        let lengths = self.starts.iter().zip(ends).map(|(start, end)| end - start);
        lengths.max().unwrap_or(0)
    }

    /// How much of its line is before `start`, and after `end`. A break right next to them does not
    /// count, as Backspace and Delete remove it.
    pub(super) fn around(&self, start: i32, end: i32) -> (u32, u32) {
        let (start, end) = (start.max(0) as u32, (end.max(0) as u32).min(self.len));
        let first = self.starts.partition_point(|&at| at < start.max(1));
        let last = self.starts.partition_point(|&at| at <= end + 1);
        let line_end = self.starts.get(last).copied().unwrap_or(self.len);
        (start - self.starts[first - 1], line_end.saturating_sub(end))
    }

    pub(super) fn logical_caret(&self, pos: usize) -> (isize, isize) {
        let clamped = pos.min(self.len as usize) as u32;
        let line = self.starts.partition_point(|&start| start <= clamped);
        let line_start = self.starts[line - 1] as usize;
        (line as isize, (clamped as usize - line_start) as isize + 1)
    }

    pub(super) fn logical_line_offset(&self, line_1based: usize) -> Option<i32> {
        if line_1based == 0 {
            return None;
        }
        self.starts
            .get(line_1based - 1)
            .and_then(|&off| i32::try_from(off).ok())
    }

    pub(super) fn is_logical_line_start(&self, char_idx: usize) -> bool {
        u32::try_from(char_idx).is_ok_and(|idx| self.starts.binary_search(&idx).is_ok())
    }
}

pub(super) struct LineIndexState {
    pub(super) index: Option<LineIndex>,
    pub(super) dirty: bool,
    pub(super) builds: u64,
}

impl Default for LineIndexState {
    fn default() -> Self {
        Self {
            index: None,
            dirty: true,
            builds: 0,
        }
    }
}

pub(super) fn invalidate_line_index(control: HWND) {
    with_state(control, |state| {
        state.lines.dirty = true;
    });
}

fn ensure_line_index(control: HWND) {
    let needs_rebuild = with_state(control, |state| {
        state.lines.dirty || state.lines.index.is_none()
    })
    .unwrap_or(false);
    if !needs_rebuild {
        return;
    }
    let units = raw_utf16(control);
    let index = LineIndex::from_utf16(&units);
    with_state(control, |state| {
        state.history.has_joining_chars |= !units.iter().copied().all(is_simple_utf16_unit);
        state.lines.index = Some(index);
        state.lines.dirty = false;
        state.lines.builds += 1;
    });
}

pub(super) fn with_line_index<R>(control: HWND, f: impl FnOnce(&LineIndex) -> R) -> R {
    ensure_line_index(control);
    let mut f = Some(f);
    if let Some(res) = with_state(control, |state| {
        state
            .lines
            .index
            .as_ref()
            .and_then(|index| f.take().map(|call| call(index)))
    })
    .flatten()
    {
        return res;
    }
    let units = raw_utf16(control);
    let index = LineIndex::from_utf16(&units);
    f.take().unwrap()(&index)
}

#[cfg(test)]
pub(super) fn line_index_builds(control: HWND) -> u64 {
    with_state(control, |state| state.lines.builds).unwrap_or(0)
}

/// Whether the kept index, if it is in use, is what a new one would be.
#[cfg(test)]
pub fn line_index_is_right(control: HWND) -> bool {
    let kept = with_state(control, |state| {
        (!state.lines.dirty)
            .then(|| state.lines.index.clone())
            .flatten()
    })
    .flatten();
    let Some(kept) = kept else { return true };
    let new = LineIndex::from_utf16(&raw_utf16(control));
    (kept.starts, kept.len) == (new.starts, new.len)
}

#[cfg(test)]
pub(super) fn logical_caret_utf16(units: &[u16], pos: usize) -> (isize, isize) {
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
pub(super) fn logical_line_offset_utf16(units: &[u16], line_1based: usize) -> Option<i32> {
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
