//! Pure multi-cursor model behind VS Code style Ctrl+D editing.
//!
//! RichEdit owns only one selection, so `editor.rs` mirrors the primary selection into the control
//! and keeps the extra selections here. Every offset is a UTF-16 code unit in RichEdit's buffer,
//! where each line break is a single `\r`.

/// One selection; `active` is where the caret sits and `anchor` is the fixed end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sel {
    pub anchor: usize,
    pub active: usize,
}

impl Sel {
    pub fn caret(pos: usize) -> Self {
        Self {
            anchor: pos,
            active: pos,
        }
    }

    pub fn range(start: usize, end: usize) -> Self {
        Self {
            anchor: start,
            active: end,
        }
    }

    pub fn start(self) -> usize {
        self.anchor.min(self.active)
    }

    pub fn end(self) -> usize {
        self.anchor.max(self.active)
    }

    pub fn is_empty(self) -> bool {
        self.anchor == self.active
    }

    pub fn move_to(&mut self, target: usize, extend: bool) {
        if extend {
            self.active = target;
        } else {
            self.anchor = target;
            self.active = target;
        }
    }
}

/// A replacement of `start..end` with `text`, in original-document offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Op {
    pub start: usize,
    pub end: usize,
    pub text: Vec<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// An empty caret was expanded to the word around it.
    SelectedWord,
    /// Another occurrence was added as a new selection.
    Added,
    /// The newest selection moved to the next occurrence (Ctrl+K Ctrl+D).
    Moved,
    /// No further occurrence exists.
    NoMatch,
    /// The caret is not on a word, so there is nothing to search for.
    NoWord,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursors {
    /// Insertion order; the last entry is the primary selection mirrored by RichEdit.
    pub sels: Vec<Sel>,
    /// Set when Ctrl+D started from an empty caret: later matches are whole-word and
    /// case-sensitive, exactly like VS Code. Otherwise matching ignores case.
    pub whole_word: bool,
    /// Preferred visual/UTF-16 column remembered across consecutive vertical cursor additions.
    pub preferred_col: Option<usize>,
}

const CR: u16 = b'\r' as u16;
const LF: u16 = b'\n' as u16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Word,
    Space,
    Break,
    Punct,
}

fn class(unit: u16) -> Class {
    if unit == CR || unit == LF || unit == 0x0B {
        Class::Break
    } else if unit == b' ' as u16 || unit == b'\t' as u16 {
        Class::Space
    } else if is_word(unit) {
        Class::Word
    } else {
        Class::Punct
    }
}

fn is_word(unit: u16) -> bool {
    unit == b'_' as u16 || char::from_u32(unit as u32).is_some_and(char::is_alphanumeric)
}

fn to_lowercase_bmp(unit: u16) -> u16 {
    if unit < 0x80 {
        return (unit as u8).to_ascii_lowercase() as u16;
    }
    let Some(ch) = char::from_u32(unit as u32) else {
        return unit;
    };
    let mut lower = ch.to_lowercase();
    match (lower.next(), lower.next()) {
        (Some(single), None) if (single as u32) <= 0xFFFF => single as u32 as u16,
        _ => unit,
    }
}

/// Returns the word touching `pos`, preferring the word to the right of the caret.
fn word_at(text: &[u16], pos: usize) -> Option<(usize, usize)> {
    let pos = pos.min(text.len());
    let on_right = text.get(pos).is_some_and(|&u| is_word(u));
    let on_left = pos > 0 && is_word(text[pos - 1]);
    if !on_right && !on_left {
        return None;
    }
    let mut start = pos;
    while start > 0 && is_word(text[start - 1]) {
        start -= 1;
    }
    let mut end = pos;
    while end < text.len() && is_word(text[end]) {
        end += 1;
    }
    Some((start, end))
}

fn matches_at(text: &[u16], needle: &[u16], at: usize, case_sensitive: bool) -> bool {
    let Some(window) = text.get(at..at + needle.len()) else {
        return false;
    };
    if case_sensitive {
        window == needle
    } else {
        window
            .iter()
            .zip(needle)
            .all(|(&a, &b)| a == b || to_lowercase_bmp(a) == to_lowercase_bmp(b))
    }
}

fn whole_word_at(text: &[u16], start: usize, end: usize) -> bool {
    (start == 0 || !is_word(text[start - 1])) && (end >= text.len() || !is_word(text[end]))
}

fn overlaps(taken: &[Sel], start: usize, end: usize) -> bool {
    taken
        .iter()
        .any(|sel| start < sel.end() && sel.start() < end)
}

/// Finds the next occurrence of `needle` at or after `from`, wrapping to the top of the
/// document, skipping any occurrence that overlaps a selection in `taken`.
fn find_next(
    text: &[u16],
    needle: &[u16],
    from: usize,
    whole_word: bool,
    case_sensitive: bool,
    taken: &[Sel],
) -> Option<usize> {
    if needle.is_empty() || needle.len() > text.len() {
        return None;
    }
    let last = text.len() - needle.len();
    let from = from.min(last + 1);
    (from..=last).chain(0..from).find(|&at| {
        matches_at(text, needle, at, case_sensitive)
            && (!whole_word || whole_word_at(text, at, at + needle.len()))
            && !overlaps(taken, at, at + needle.len())
    })
}

fn prev_char(text: &[u16], pos: usize) -> usize {
    if pos >= 2
        && (0xDC00..=0xDFFF).contains(&text[pos - 1])
        && (0xD800..=0xDBFF).contains(&text[pos - 2])
    {
        pos - 2
    } else {
        pos.saturating_sub(1)
    }
}

fn next_char(text: &[u16], pos: usize) -> usize {
    if pos >= text.len() {
        return text.len();
    }
    if (0xD800..=0xDBFF).contains(&text[pos])
        && text
            .get(pos + 1)
            .is_some_and(|u| (0xDC00..=0xDFFF).contains(u))
    {
        pos + 2
    } else {
        pos + 1
    }
}

fn word_left(text: &[u16], pos: usize) -> usize {
    let mut i = pos.min(text.len());
    while i > 0 && class(text[i - 1]) == Class::Space {
        i -= 1;
    }
    if i > 0 {
        let run = class(text[i - 1]);
        if run == Class::Break {
            return if i == pos { i - 1 } else { i };
        }
        while i > 0 && class(text[i - 1]) == run {
            i -= 1;
        }
    }
    i
}

fn word_right(text: &[u16], pos: usize) -> usize {
    let mut i = pos.min(text.len());
    while i < text.len() && class(text[i]) == Class::Space {
        i += 1;
    }
    if i < text.len() {
        let run = class(text[i]);
        if run == Class::Break {
            return if i == pos { i + 1 } else { i };
        }
        while i < text.len() && class(text[i]) == run {
            i += 1;
        }
    }
    i
}

fn line_start(text: &[u16], pos: usize) -> usize {
    text[..pos.min(text.len())]
        .iter()
        .rposition(|&u| u == CR || u == LF)
        .map_or(0, |i| i + 1)
}

fn line_end(text: &[u16], pos: usize) -> usize {
    let pos = pos.min(text.len());
    text[pos..]
        .iter()
        .position(|&u| u == CR || u == LF)
        .map_or(text.len(), |i| pos + i)
}

impl Cursors {
    pub fn single(sel: Sel) -> Self {
        Self {
            sels: vec![sel],
            whole_word: false,
            preferred_col: None,
        }
    }

    pub fn primary(&self) -> Sel {
        self.sels.last().copied().unwrap_or(Sel::caret(0))
    }

    pub fn is_multi(&self) -> bool {
        self.sels.len() > 1
    }

    /// Selections sorted by document position.
    pub fn sorted(&self) -> Vec<Sel> {
        let mut out = self.sels.clone();
        out.sort_by_key(|sel| (sel.start(), sel.end()));
        out
    }

    fn expand_empty_to_words(&mut self, text: &[u16]) -> bool {
        let mut any = false;
        for sel in &mut self.sels {
            if sel.is_empty() {
                if let Some((start, end)) = word_at(text, sel.active) {
                    *sel = Sel::range(start, end);
                    any = true;
                }
            }
        }
        if any && self.sels.len() == 1 {
            self.whole_word = true;
        }
        self.normalize();
        any
    }

    fn search(&self, text: &[u16], from: usize, taken: &[Sel]) -> Option<(usize, usize)> {
        let primary = self.primary();
        let needle = text.get(primary.start()..primary.end())?;
        find_next(text, needle, from, self.whole_word, self.whole_word, taken)
            .map(|start| (start, start + needle.len()))
    }

    /// Ctrl+D: selects the word under an empty caret, otherwise adds the next occurrence.
    pub fn add_next(&mut self, text: &[u16]) -> Outcome {
        if self.sels.iter().any(|sel| sel.is_empty()) {
            return if self.expand_empty_to_words(text) {
                Outcome::SelectedWord
            } else {
                Outcome::NoWord
            };
        }
        match self.search(text, self.primary().end(), &self.sels) {
            Some((start, end)) => {
                self.sels.push(Sel::range(start, end));
                Outcome::Added
            }
            None => Outcome::NoMatch,
        }
    }

    /// Ctrl+K Ctrl+D: moves the newest selection to the next occurrence.
    pub fn skip(&mut self, text: &[u16]) -> Outcome {
        if self.primary().is_empty() {
            return self.add_next(text);
        }
        let others = &self.sels[..self.sels.len() - 1];
        match self.search(text, self.primary().end(), others) {
            Some((start, end)) => {
                *self.sels.last_mut().expect("at least one selection") = Sel::range(start, end);
                Outcome::Moved
            }
            None => Outcome::NoMatch,
        }
    }

    /// Ctrl+Shift+L: selects every occurrence of the primary selection (or word under caret).
    pub fn select_all(&mut self, text: &[u16]) -> Outcome {
        let mut outcome = Outcome::Added;
        if self.primary().is_empty() {
            self.sels = vec![self.primary()];
            if !self.expand_empty_to_words(text) {
                return Outcome::NoWord;
            }
            outcome = Outcome::SelectedWord;
        }
        let primary = self.primary();
        let taken = [primary];
        let mut found = Vec::new();
        let mut from = 0;
        // Each search starts after the last match and skips anything overlapping `primary`.
        while let Some((start, end)) = self.search(text, from, &taken) {
            if start < from {
                break;
            }
            found.push(Sel::range(start, end));
            from = end;
        }
        let added = !found.is_empty();
        found.push(primary);
        self.sels = found;
        if added { Outcome::Added } else { outcome }
    }

    /// Ctrl+U: removes the newest selection.
    pub fn undo_last(&mut self) -> bool {
        if self.sels.len() > 1 {
            self.sels.pop();
            true
        } else {
            false
        }
    }

    pub fn collapse(&mut self) {
        let primary = self.primary();
        self.sels = vec![primary];
        self.preferred_col = None;
    }

    /// Ctrl+Alt+Up / Ctrl+Alt+Down: adds a caret on the adjacent logical line at the
    /// preferred column (clamped on short lines). Returns `true` if a new cursor was added.
    pub fn add_cursor_vertical(&mut self, text: &[u16], up: bool) -> bool {
        if self.sels.is_empty() {
            return false;
        }
        let sorted = self.sorted();
        let edge = if up {
            sorted.first().copied().unwrap()
        } else {
            sorted.last().copied().unwrap()
        };
        let pos = edge.active.min(text.len());
        let ls = line_start(text, pos);
        let col = self.preferred_col.unwrap_or(pos - ls);
        let target_bounds = if up {
            if ls == 0 {
                return false;
            }
            let prev_end = ls - 1;
            let prev_start = line_start(text, prev_end);
            (prev_start, prev_end)
        } else {
            let le = line_end(text, pos);
            if le >= text.len() {
                return false;
            }
            let next_start = le + 1;
            let next_end = line_end(text, next_start);
            (next_start, next_end)
        };
        let mut target = (target_bounds.0 + col).min(target_bounds.1);
        // Never land between a UTF-16 high and low surrogate.
        if target > target_bounds.0
            && target < text.len()
            && (0xDC00..=0xDFFF).contains(&text[target])
            && (0xD800..=0xDBFF).contains(&text[target - 1])
        {
            target -= 1;
        }
        let before = self.sels.len();
        self.sels.push(Sel::caret(target));
        self.normalize();
        self.preferred_col = Some(col);
        self.sels.len() > before
    }

    /// Merges overlapping selections and duplicate carets, keeping the primary last.
    pub fn normalize(&mut self) {
        if self.sels.len() < 2 {
            return;
        }
        let primary_index = self.sels.len() - 1;
        let mut order: Vec<usize> = (0..self.sels.len()).collect();
        order.sort_by_key(|&i| (self.sels[i].start(), self.sels[i].end()));
        // (merged selection, first insertion index, contains primary)
        let mut merged: Vec<(Sel, usize, bool)> = Vec::new();
        for i in order {
            let sel = self.sels[i];
            if let Some((last, first, has_primary)) = merged.last_mut() {
                let touching = sel.start() == last.end() && (sel.is_empty() || last.is_empty());
                if sel.start() < last.end() || touching {
                    let start = last.start().min(sel.start());
                    let end = last.end().max(sel.end());
                    *last = if start == end {
                        Sel::caret(start)
                    } else {
                        Sel::range(start, end)
                    };
                    *first = (*first).min(i);
                    *has_primary |= i == primary_index;
                    continue;
                }
            }
            merged.push((sel, i, i == primary_index));
        }
        merged.sort_by_key(|&(_, first, has_primary)| (has_primary, first));
        self.sels = merged.into_iter().map(|(sel, _, _)| sel).collect();
    }

    /// Replaces every selection using `f(rank, sel) -> (start, end, text)` where `rank` is the
    /// selection's position in document order, then leaves a caret after each insertion.
    fn edit(&mut self, mut f: impl FnMut(usize, Sel) -> (usize, usize, Vec<u16>)) -> Vec<Op> {
        self.preferred_col = None;
        let mut order: Vec<usize> = (0..self.sels.len()).collect();
        order.sort_by_key(|&i| (self.sels[i].start(), self.sels[i].end()));
        let mut ops = Vec::with_capacity(order.len());
        let mut delta: isize = 0;
        let mut prev_end = 0usize;
        for (rank, &i) in order.iter().enumerate() {
            let (start, end, text) = f(rank, self.sels[i]);
            let start = start.max(prev_end);
            let end = end.max(start);
            let caret = (start as isize + delta) as usize + text.len();
            delta += text.len() as isize - (end - start) as isize;
            prev_end = end;
            self.sels[i] = Sel::caret(caret);
            if start != end || !text.is_empty() {
                ops.push(Op { start, end, text });
            }
        }
        self.normalize();
        ops
    }

    /// Types `text` at every selection.
    pub fn insert(&mut self, text: &[u16]) -> Vec<Op> {
        self.edit(|_, sel| (sel.start(), sel.end(), text.to_vec()))
    }

    /// Inserts a newline (`\r`) at every selection, carrying forward each line's leading
    /// spaces/tabs up to the selection start.
    pub fn insert_newline_with_indent(&mut self, text: &[u16]) -> Vec<Op> {
        self.edit(|_, sel| {
            let s = sel.start().min(text.len());
            let ls = line_start(text, s);
            let indent: Vec<u16> = text[ls..s]
                .iter()
                .copied()
                .take_while(|&u| u == b' ' as u16 || u == b'\t' as u16)
                .collect();
            let mut piece = Vec::with_capacity(1 + indent.len());
            piece.push(CR);
            piece.extend_from_slice(&indent);
            (sel.start(), sel.end(), piece)
        })
    }

    /// Pastes one piece per selection in document order (VS Code's multi-line paste).
    pub fn insert_each(&mut self, pieces: &[Vec<u16>]) -> Vec<Op> {
        self.edit(|rank, sel| {
            let piece = pieces.get(rank).cloned().unwrap_or_default();
            (sel.start(), sel.end(), piece)
        })
    }

    fn delete_step(&mut self, text: &[u16], forward: bool, word: bool) -> Vec<Op> {
        self.edit(|_, sel| {
            if !sel.is_empty() {
                return (sel.start(), sel.end(), Vec::new());
            }
            let pos = sel.active.min(text.len());
            let (start, end) = match (forward, word) {
                (false, true) => (word_left(text, pos), pos),
                (false, false) => (prev_char(text, pos), pos),
                (true, true) => (pos, word_right(text, pos)),
                (true, false) => (pos, next_char(text, pos)),
            };
            (start, end, Vec::new())
        })
    }

    pub fn backspace(&mut self, text: &[u16], word: bool) -> Vec<Op> {
        self.delete_step(text, false, word)
    }

    pub fn delete(&mut self, text: &[u16], word: bool) -> Vec<Op> {
        self.delete_step(text, true, word)
    }

    pub fn move_horizontal(&mut self, text: &[u16], forward: bool, word: bool, extend: bool) {
        self.preferred_col = None;
        for sel in &mut self.sels {
            if !extend && !word && !sel.is_empty() {
                *sel = Sel::caret(if forward { sel.end() } else { sel.start() });
                continue;
            }
            let target = match (forward, word) {
                (true, true) => word_right(text, sel.active),
                (true, false) => next_char(text, sel.active),
                (false, true) => word_left(text, sel.active),
                (false, false) => prev_char(text, sel.active),
            };
            sel.move_to(target, extend);
        }
        self.normalize();
    }

    /// Home toggles between the first non-blank character and column 1; End goes to line end.
    pub fn move_home_end(&mut self, text: &[u16], end: bool, extend: bool) {
        self.preferred_col = None;
        for sel in &mut self.sels {
            let pos = sel.active.min(text.len());
            let target = if end {
                line_end(text, pos)
            } else {
                let start = line_start(text, pos);
                let indent = text[start..]
                    .iter()
                    .take_while(|&&u| u == b' ' as u16 || u == b'\t' as u16)
                    .count();
                let first = start + indent;
                if pos == first { start } else { first }
            };
            sel.move_to(target, extend);
        }
        self.normalize();
    }

    /// Text of each non-empty selection in document order.
    pub fn selected_texts<'a>(&self, text: &'a [u16]) -> Vec<&'a [u16]> {
        self.sorted()
            .into_iter()
            .filter(|sel| !sel.is_empty())
            .filter_map(|sel| text.get(sel.start()..sel.end().min(text.len())))
            .collect()
    }
}

/// Collects `(start, end)` UTF-16 ranges for every logical line in `text`.
fn logical_lines(text: &[u16]) -> Vec<(usize, usize)> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (i, &u) in text.iter().enumerate() {
        if u == CR || u == LF {
            lines.push((start, i));
            start = i + 1;
        }
    }
    lines.push((start, text.len()));
    lines
}

/// Computes the `(0-based logical line, visual column)` for a UTF-16 `offset`, expanding tabs.
pub fn line_and_visual_col(text: &[u16], offset: usize, tab_width: usize) -> (usize, usize) {
    let pos = offset.min(text.len());
    let tw = tab_width.max(1);
    let mut line = 0usize;
    let mut col = 0usize;
    let mut i = 0usize;
    while i < pos {
        let u = text[i];
        if u == CR || u == LF {
            line += 1;
            col = 0;
            i += 1;
        } else if u == b'\t' as u16 {
            col += tw - (col % tw);
            i += 1;
        } else {
            col += 1;
            i = next_char(text, i).min(pos);
        }
    }
    (line, col)
}

/// Maps a visual column (with tab stops of `tab_width`) on `text[line_start..line_end]`
/// to the nearest UTF-16 offset on that line.
fn offset_for_visual_col(
    text: &[u16],
    line_start: usize,
    line_end: usize,
    target_col: usize,
    tab_width: usize,
) -> usize {
    let tw = tab_width.max(1);
    let mut col = 0usize;
    let mut i = line_start;
    while i < line_end {
        if col >= target_col {
            break;
        }
        let u = text[i];
        let step_col = if u == b'\t' as u16 {
            tw - (col % tw)
        } else {
            1
        };
        if col + step_col > target_col && (col + step_col - target_col) > (target_col - col) {
            break;
        }
        col += step_col;
        i = next_char(text, i);
    }
    i.min(line_end)
}

/// Builds a rectangular column (box) selection across logical lines `anchor_line..=active_line`
/// and visual columns `anchor_col..=active_col`, reusing `Cursors` for typing, deletion,
/// row-wise copy/cut/paste, and grouped undo.
pub fn box_select(
    text: &[u16],
    anchor_line: usize,
    anchor_col: usize,
    active_line: usize,
    active_col: usize,
    tab_width: usize,
) -> Cursors {
    let lines = logical_lines(text);
    if lines.is_empty() {
        return Cursors::single(Sel::caret(0));
    }
    let last_line = lines.len() - 1;
    let l0 = anchor_line.min(last_line);
    let l1 = active_line.min(last_line);
    let (top, bottom) = if l0 <= l1 { (l0, l1) } else { (l1, l0) };
    let mut sels = Vec::with_capacity(bottom - top + 1);
    let mut active_sel = None;
    for (idx, &(ls, le)) in lines.iter().enumerate().take(bottom + 1).skip(top) {
        let a = offset_for_visual_col(text, ls, le, anchor_col, tab_width);
        let b = offset_for_visual_col(text, ls, le, active_col, tab_width);
        let sel = Sel::range(a, b);
        if idx == l1 {
            active_sel = Some(sel);
        } else {
            sels.push(sel);
        }
    }
    if let Some(primary) = active_sel {
        sels.push(primary);
    }
    let mut cursors = Cursors {
        sels,
        whole_word: false,
        preferred_col: Some(active_col),
    };
    cursors.normalize();
    cursors
}

/// Splits clipboard text into one piece per cursor when the line count matches, as VS Code does.
pub fn split_paste(clip: &[u16], cursors: usize) -> Option<Vec<Vec<u16>>> {
    if cursors < 2 {
        return None;
    }
    let body = clip.strip_suffix(&[CR]).unwrap_or(clip);
    let pieces: Vec<Vec<u16>> = body.split(|&u| u == CR).map(<[u16]>::to_vec).collect();
    (pieces.len() == cursors).then_some(pieces)
}

/// Applies `ops` (ascending, non-overlapping) to `text` in a single O(N) pass.
pub fn apply_ops(text: &[u16], ops: &[Op]) -> Vec<u16> {
    let mut out = Vec::with_capacity(text.len());
    let mut cursor = 0;
    for op in ops {
        out.extend_from_slice(&text[cursor..op.start]);
        out.extend_from_slice(&op.text);
        cursor = op.end;
    }
    out.extend_from_slice(&text[cursor..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn s(units: &[u16]) -> String {
        String::from_utf16_lossy(units)
    }

    fn ranges(cursors: &Cursors) -> Vec<(usize, usize)> {
        cursors
            .sels
            .iter()
            .map(|sel| (sel.start(), sel.end()))
            .collect()
    }

    #[test]
    fn ctrl_d_selects_word_then_adds_whole_word_case_sensitive_matches() {
        let text = u("foo food Foo foo\rfoo");
        let mut c = Cursors::single(Sel::caret(1));
        assert_eq!(c.add_next(&text), Outcome::SelectedWord);
        assert!(c.whole_word);
        assert_eq!(ranges(&c), vec![(0, 3)]);
        assert_eq!(c.add_next(&text), Outcome::Added);
        assert_eq!(ranges(&c), vec![(0, 3), (13, 16)]);
        assert_eq!(c.add_next(&text), Outcome::Added);
        assert_eq!(ranges(&c), vec![(0, 3), (13, 16), (17, 20)]);
        assert_eq!(c.add_next(&text), Outcome::NoMatch);
        assert!(c.undo_last());
        assert_eq!(ranges(&c), vec![(0, 3), (13, 16)]);
    }

    #[test]
    fn ctrl_d_from_selection_ignores_case_and_wraps() {
        let text = u("ab AB xab ab");
        let mut c = Cursors::single(Sel::range(10, 12));
        assert_eq!(c.add_next(&text), Outcome::Added);
        assert_eq!(c.primary(), Sel::range(0, 2));
        assert_eq!(c.add_next(&text), Outcome::Added);
        assert_eq!(c.primary(), Sel::range(3, 5));
        assert_eq!(c.add_next(&text), Outcome::Added);
        assert_eq!(c.primary(), Sel::range(7, 9));
        assert_eq!(c.add_next(&text), Outcome::NoMatch);
    }

    #[test]
    fn caret_off_a_word_reports_no_word() {
        let text = u("a  b");
        let mut c = Cursors::single(Sel::caret(2));
        assert_eq!(c.add_next(&text), Outcome::NoWord);
    }

    #[test]
    fn skip_moves_newest_selection_and_select_all_collects_every_match() {
        let text = u("x y x y x");
        let mut c = Cursors::single(Sel::caret(0));
        c.add_next(&text);
        c.add_next(&text);
        assert_eq!(ranges(&c), vec![(0, 1), (4, 5)]);
        assert_eq!(c.skip(&text), Outcome::Moved);
        assert_eq!(ranges(&c), vec![(0, 1), (8, 9)]);

        let mut all = Cursors::single(Sel::caret(4));
        assert_eq!(all.select_all(&text), Outcome::Added);
        assert_eq!(ranges(&all), vec![(0, 1), (8, 9), (4, 5)]);
    }

    #[test]
    fn typing_backspace_and_delete_apply_at_every_cursor() {
        let text = u("let a = a + a;");
        let mut c = Cursors::single(Sel::caret(4));
        c.add_next(&text);
        c.add_next(&text);
        c.add_next(&text);
        assert_eq!(c.sels.len(), 3);
        let ops = c.insert(&u("count"));
        let text = apply_ops(&text, &ops);
        assert_eq!(s(&text), "let count = count + count;");
        assert!(c.sels.iter().all(|sel| sel.is_empty()));
        assert_eq!(c.primary(), Sel::caret(25));

        let ops = c.backspace(&text, false);
        let text = apply_ops(&text, &ops);
        assert_eq!(s(&text), "let coun = coun + coun;");

        let ops = c.backspace(&text, true);
        let text = apply_ops(&text, &ops);
        assert_eq!(s(&text), "let  =  + ;");

        let mut d = Cursors {
            sels: vec![Sel::caret(0), Sel::caret(5)],
            whole_word: false,
            preferred_col: None,
        };
        let ops = d.delete(&text, false);
        assert_eq!(s(&apply_ops(&text, &ops)), "et    + ;");
    }

    #[test]
    fn adjacent_backspaces_merge_and_never_overlap() {
        let text = u("abc");
        let mut c = Cursors {
            sels: vec![Sel::caret(1), Sel::caret(2)],
            whole_word: false,
            preferred_col: None,
        };
        let ops = c.backspace(&text, false);
        assert_eq!(s(&apply_ops(&text, &ops)), "c");
        assert_eq!(c.sels, vec![Sel::caret(0)]);
    }

    #[test]
    fn backspace_removes_whole_surrogate_pairs() {
        let text = u("a😀b😀");
        let mut c = Cursors {
            sels: vec![Sel::caret(3), Sel::caret(6)],
            whole_word: false,
            preferred_col: None,
        };
        let ops = c.backspace(&text, false);
        assert_eq!(s(&apply_ops(&text, &ops)), "ab");
    }

    #[test]
    fn movement_collapses_extends_and_handles_home_end() {
        let text = u("  one\r  two");
        let mut c = Cursors {
            sels: vec![Sel::range(2, 5), Sel::range(8, 11)],
            whole_word: false,
            preferred_col: None,
        };
        c.move_horizontal(&text, false, false, false);
        assert_eq!(c.sels, vec![Sel::caret(2), Sel::caret(8)]);
        c.move_home_end(&text, false, false);
        assert_eq!(c.sels, vec![Sel::caret(0), Sel::caret(6)]);
        c.move_home_end(&text, false, false);
        assert_eq!(c.sels, vec![Sel::caret(2), Sel::caret(8)]);
        c.move_home_end(&text, true, true);
        assert_eq!(c.sels, vec![Sel::range(2, 5), Sel::range(8, 11)]);
        c.move_horizontal(&text, true, true, false);
        assert_eq!(c.sels, vec![Sel::caret(6), Sel::caret(11)]);
    }

    #[test]
    fn normalize_merges_overlaps_and_keeps_primary_last() {
        let mut c = Cursors {
            sels: vec![Sel::range(0, 4), Sel::caret(9), Sel::range(2, 6)],
            whole_word: false,
            preferred_col: None,
        };
        c.normalize();
        assert_eq!(c.sels, vec![Sel::caret(9), Sel::range(0, 6)]);
    }

    #[test]
    fn paste_splits_lines_only_when_count_matches_cursors() {
        assert_eq!(split_paste(&u("a\rb\r"), 2), Some(vec![u("a"), u("b")]));
        assert_eq!(split_paste(&u("a\rb"), 3), None);
        assert_eq!(split_paste(&u("a"), 1), None);
        let text = u("x x");
        let mut c = Cursors {
            sels: vec![Sel::range(2, 3), Sel::range(0, 1)],
            whole_word: false,
            preferred_col: None,
        };
        let ops = c.insert_each(&[u("1"), u("2")]);
        assert_eq!(s(&apply_ops(&text, &ops)), "1 2");
        assert_eq!(c.selected_texts(&text).len(), 0);
    }

    #[test]
    fn bl024_bl026_bl010_vertical_cursors_auto_indent_and_box_selection() {
        // BL-024: Add cursor above/below preserves preferred column across short lines.
        let text = u("abcdef\rxy\r123456");
        let mut c = Cursors::single(Sel::caret(4)); // line 0, col 4 ("abcd|ef")
        assert!(c.add_cursor_vertical(&text, false)); // line 1 ("xy|") clamped to 2
        assert!(c.add_cursor_vertical(&text, false)); // line 2 ("1234|56") restores col 4!
        assert_eq!(ranges(&c), vec![(4, 4), (9, 9), (14, 14)]);
        let ops = c.insert(&u("!"));
        assert_eq!(s(&apply_ops(&text, &ops)), "abcd!ef\rxy!\r1234!56");

        // BL-026: Multi-cursor Enter carries leading whitespace per cursor (spaces & tabs).
        let indented = u("  alpha\r\tbeta");
        let mut ic = Cursors::single(Sel::caret(7));
        ic.sels.push(Sel::caret(13));
        let ops = ic.insert_newline_with_indent(&indented);
        assert_eq!(s(&apply_ops(&indented, &ops)), "  alpha\r  \r\tbeta\r\t");

        // BL-010: Box selection handles tabs, short lines, typing, and row-wise copy/paste.
        let box_doc = u("\tfoo123\rshort\r    bar456");
        // Columns 4..7 across all 3 lines: "\t" expands to 4 cols -> selects "foo", "t", "bar"!
        let mut bc = box_select(&box_doc, 0, 4, 2, 7, 4);
        let copied: Vec<String> = bc.selected_texts(&box_doc).into_iter().map(s).collect();
        assert_eq!(copied, vec!["foo", "t", "bar"]);
        let ops = bc.insert(&u("XYZ"));
        assert_eq!(
            s(&apply_ops(&box_doc, &ops)),
            "\tXYZ123\rshorXYZ\r    XYZ456"
        );

        // Surrogate-pair safety: add_cursor_vertical does not split emoji; visual col counts scalars.
        let emoji_lines = u("ab\r😀x");
        let mut ec = Cursors::single(Sel::caret(1));
        assert!(ec.add_cursor_vertical(&emoji_lines, false));
        // Col 1 on line 1 ("😀x") must snap to start of 😀 (index 3), not mid-surrogate (4).
        assert_eq!(ec.sels[1], Sel::caret(3));
        assert_eq!(line_and_visual_col(&u("😀a"), 3, 4), (0, 2));

        // select_all must not produce overlapping selections with primary.
        let aaa = u("aaa");
        let mut sc = Cursors::single(Sel::range(1, 3));
        sc.select_all(&aaa);
        let ops = sc.insert(&u("x"));
        assert_eq!(s(&apply_ops(&aaa, &ops)), "ax");
    }
}
