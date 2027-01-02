//! Pure in-memory line diff engine for side-by-side tab comparison (no Git required).

use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
};

/// Most lines that may differ in an exact comparison. Its trace takes 2 MB at this limit.
const MAX_EDITS: usize = 1_000;
/// Most work for an exact comparison, whatever the size of the files.
const MAX_STEPS: usize = 4_000_000;
/// Most changed line pairs for which word/char inline spans are computed.
const MAX_INLINE_PAIRS: usize = 512;
/// Most UTF-16 units per line before inline diffing falls back to prefix/suffix trimming.
const MAX_INLINE_LINE_UNITS: usize = 4_096;
/// Most tokens per line for bounded Myers word diffing.
const MAX_INLINE_TOKENS: usize = 256;
/// Most token edits allowed in a single inline word diff.
const MAX_INLINE_EDITS: usize = 128;
/// Most Myers steps allowed for a single inline word diff.
const MAX_INLINE_STEPS: usize = 100_000;
/// Maximum total inline spans retained per side to keep memory strictly bounded.
const MAX_INLINE_SPANS: usize = 2_048;

/// Comparison options for line and inline diffing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiffOptions {
    /// When true, ignores horizontal whitespace differences (`' '`, `'\t'`, NBSP,
    /// ideographic space, VT, FF) on each line and skips whitespace-only inline spans.
    pub ignore_whitespace: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiffKind {
    Removed,
    Added,
    #[default]
    Changed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffHunk {
    pub kind: DiffKind,
    /// 1-based line number on the left side (clamped to the last line).
    pub left_line: usize,
    /// 1-based line number on the right side (clamped to the last line).
    pub right_line: usize,
    pub left_len: usize,
    pub right_len: usize,
}

/// Lines `start..end` (1-based) of one side that differ in the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffBand {
    pub kind: DiffKind,
    pub start: usize,
    pub end: usize,
}

/// A half-open UTF-16 span within a single 1-based logical line that differs from its paired line.
/// Offsets never split a UTF-16 surrogate pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InlineSpan {
    /// 1-based logical line number.
    pub line: usize,
    /// Inclusive UTF-16 start offset relative to the start of `line`.
    pub start: usize,
    /// Exclusive UTF-16 end offset relative to the start of `line`.
    pub end: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffSummary {
    pub hunks: Vec<DiffHunk>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub changed_lines: usize,
    pub left_inline: Vec<InlineSpan>,
    pub right_inline: Vec<InlineSpan>,
}

impl DiffSummary {
    pub fn is_identical(&self) -> bool {
        self.hunks.is_empty()
    }

    /// The inline word/char highlight spans on the left and right sides.
    pub fn inline_spans(&self) -> [&[InlineSpan]; 2] {
        [&self.left_inline, &self.right_inline]
    }

    /// Compact summary text suitable for instant status/notice display.
    pub fn counts_text(&self) -> String {
        if self.is_identical() {
            "0 differences (identical)".into()
        } else {
            format!(
                "{} hunk{} (+{} -{} ~{})",
                self.hunks.len(),
                if self.hunks.len() == 1 { "" } else { "s" },
                self.added_lines,
                self.removed_lines,
                self.changed_lines,
            )
        }
    }

    /// Maps a 1-based line on one side to its aligned 1-based line on the opposing side.
    pub fn align_line(&self, from_left: bool, line_1based: usize) -> usize {
        let target = line_1based.max(1);
        let mut shift: isize = 0;
        for hunk in &self.hunks {
            let (src_start, src_len, dst_start, dst_len) = if from_left {
                (
                    hunk.left_line,
                    hunk.left_len,
                    hunk.right_line,
                    hunk.right_len,
                )
            } else {
                (
                    hunk.right_line,
                    hunk.right_len,
                    hunk.left_line,
                    hunk.left_len,
                )
            };
            if src_len == 0 {
                if target < src_start {
                    break;
                }
                shift += dst_len as isize;
                continue;
            }
            if target < src_start {
                break;
            }
            let src_end = src_start + src_len;
            if target < src_end {
                if dst_len == 0 {
                    return dst_start.max(1);
                }
                let offset = (target - src_start).min(dst_len - 1);
                return (dst_start + offset).max(1);
            }
            shift += dst_len as isize - src_len as isize;
        }
        (target as isize + shift).max(1) as usize
    }

    /// The lines to colour on the left and on the right. Within a hunk, lines pair up as changed
    /// from the top, as in the line counts; the rest exist on one side only.
    pub fn bands(&self) -> [Vec<DiffBand>; 2] {
        let mut sides = [Vec::new(), Vec::new()];
        for hunk in &self.hunks {
            let paired = hunk.left_len.min(hunk.right_len);
            let of_side = [
                (hunk.left_line, hunk.left_len, DiffKind::Removed),
                (hunk.right_line, hunk.right_len, DiffKind::Added),
            ];
            for (bands, (line, len, rest)) in sides.iter_mut().zip(of_side) {
                for (kind, start, end) in [
                    (DiffKind::Changed, line, line + paired),
                    (rest, line + paired, line + len),
                ] {
                    if start < end {
                        bands.push(DiffBand { kind, start, end });
                    }
                }
            }
        }
        sides
    }
}

#[cfg(test)]
pub fn diff_lines(left: &str, right: &str) -> DiffSummary {
    diff_lines_with_options(left, right, DiffOptions::default())
}

#[cfg(test)]
pub fn diff_lines_with_options(left: &str, right: &str, options: DiffOptions) -> DiffSummary {
    let units = |text: &str| text.encode_utf16().collect::<Vec<_>>();
    diff_units_with_options(&units(left), &units(right), options)
}

/// Computes line-level diff hunks between two UTF-16 texts, whose line breaks may differ.
/// Exact while few lines differ. Past `MAX_EDITS` or `MAX_STEPS` it lines the texts up on lines
/// that occur once in each, and what still differs too much becomes one changed block.
#[cfg(test)]
pub fn diff_units(left: &[u16], right: &[u16]) -> DiffSummary {
    diff_units_with_options(left, right, DiffOptions::default())
}

/// Same as [`diff_units`], applying `options` and populating bounded word/char inline spans
/// for paired `Changed` lines.
pub fn diff_units_with_options(left: &[u16], right: &[u16], options: DiffOptions) -> DiffSummary {
    let hasher = RandomState::new();
    let left_ranges = split_line_ranges(left);
    let right_ranges = split_line_ranges(right);
    let a = line_hashes_from_ranges(left, &left_ranges, options, &hasher);
    let b = line_hashes_from_ranges(right, &right_ranges, options, &hasher);
    let mut ops = Vec::with_capacity(a.len() + b.len());
    let mut steps = MAX_STEPS;
    if !solve(&a, &b, &mut steps, &mut ops) {
        ops.clear();
        steps = MAX_STEPS;
        solve_between_anchors(&a, &b, &mut steps, &mut ops);
    }
    let mut summary = summarize(&ops, a.len(), b.len());
    compute_inline_spans(
        left,
        &left_ranges,
        right,
        &right_ranges,
        options,
        &hasher,
        &mut summary,
    );
    summary
}

fn is_diff_whitespace(unit: u16) -> bool {
    matches!(unit, 0x0020 | 0x0009 | 0x00A0 | 0x3000 | 0x000B | 0x000C)
}

fn is_high_surrogate(unit: u16) -> bool {
    (0xD800..0xDC00).contains(&unit)
}

fn is_low_surrogate(unit: u16) -> bool {
    (0xDC00..0xE000).contains(&unit)
}

fn is_word_unit(unit: u16) -> bool {
    if unit < 128 {
        let b = unit as u8;
        b.is_ascii_alphanumeric() || b == b'_'
    } else {
        !is_diff_whitespace(unit)
            && !is_high_surrogate(unit)
            && !is_low_surrogate(unit)
            && char::from_u32(unit as u32).is_some_and(char::is_alphanumeric)
    }
}

/// Half-open UTF-16 ranges of every line, excluding `\r` / `\n` line terminators.
fn split_line_ranges(text: &[u16]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    if text.is_empty() {
        return ranges;
    }
    let mut start = 0;
    for (at, &unit) in text.iter().enumerate() {
        if unit == b'\n' as u16 && at > 0 && text[at - 1] == b'\r' as u16 {
            start = at + 1;
        } else if unit == b'\r' as u16 || unit == b'\n' as u16 {
            ranges.push((start, at));
            start = at + 1;
        }
    }
    ranges.push((start, text.len()));
    ranges
}

/// One 64-bit hash per line, so that comparing lines takes the same time whatever their length.
fn line_hashes_from_ranges(
    text: &[u16],
    ranges: &[(usize, usize)],
    options: DiffOptions,
    hasher: &RandomState,
) -> Vec<u64> {
    use std::hash::Hasher;
    ranges
        .iter()
        .map(|&(start, end)| {
            let slice = &text[start..end];
            if !options.ignore_whitespace {
                return hasher.hash_one(slice);
            }
            let mut h = hasher.build_hasher();
            let mut count = 0usize;
            for &unit in slice {
                if !is_diff_whitespace(unit) {
                    h.write_u16(unit);
                    count += 1;
                }
            }
            h.write_usize(count);
            h.finish()
        })
        .collect()
}

/// Computes bounded word/char inline spans for paired `Changed` lines in `summary`.
fn compute_inline_spans(
    left: &[u16],
    left_ranges: &[(usize, usize)],
    right: &[u16],
    right_ranges: &[(usize, usize)],
    options: DiffOptions,
    hasher: &RandomState,
    summary: &mut DiffSummary,
) {
    let mut pairs_done = 0usize;
    for hunk in &summary.hunks {
        let paired = hunk.left_len.min(hunk.right_len);
        for offset in 0..paired {
            if pairs_done >= MAX_INLINE_PAIRS
                || (summary.left_inline.len() >= MAX_INLINE_SPANS
                    && summary.right_inline.len() >= MAX_INLINE_SPANS)
            {
                return;
            }
            let l_line = hunk.left_line + offset;
            let r_line = hunk.right_line + offset;
            let (Some(&(ls, le)), Some(&(rs, re))) =
                (left_ranges.get(l_line - 1), right_ranges.get(r_line - 1))
            else {
                continue;
            };
            pairs_done += 1;
            let l_slice = &left[ls..le];
            let r_slice = &right[rs..re];
            if l_slice == r_slice {
                continue;
            }
            diff_line_inline(
                &mut InlineSide {
                    units: l_slice,
                    line: l_line,
                    spans: &mut summary.left_inline,
                },
                &mut InlineSide {
                    units: r_slice,
                    line: r_line,
                    spans: &mut summary.right_inline,
                },
                options,
                hasher,
            );
        }
    }
}

#[derive(Clone, Copy)]
struct Token {
    start: usize,
    end: usize,
    hash: u64,
}

fn tokenize_line(line: &[u16], ignore_ws: bool, hasher: &RandomState) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < line.len() {
        let u = line[i];
        let start = i;
        if is_diff_whitespace(u) {
            i += 1;
            while i < line.len() && is_diff_whitespace(line[i]) {
                i += 1;
            }
            if ignore_ws {
                continue;
            }
        } else if is_word_unit(u) {
            i += 1;
            while i < line.len() && is_word_unit(line[i]) {
                i += 1;
            }
        } else if is_high_surrogate(u) && i + 1 < line.len() && is_low_surrogate(line[i + 1]) {
            i += 2;
        } else {
            i += 1;
        }
        tokens.push(Token {
            start,
            end: i,
            hash: hasher.hash_one(&line[start..i]),
        });
    }
    tokens
}

/// Returns `(prefix, suffix)` lengths in UTF-16 units that match on both slices without ever
/// splitting a valid UTF-16 surrogate pair.
fn trim_common_utf16(a: &[u16], b: &[u16]) -> (usize, usize) {
    let max_prefix = a.len().min(b.len());
    let mut prefix = 0;
    while prefix < max_prefix && a[prefix] == b[prefix] {
        prefix += 1;
    }
    // Never leave a high surrogate inside the matched prefix when its low surrogate differed.
    if prefix > 0
        && prefix < a.len()
        && is_high_surrogate(a[prefix - 1])
        && is_low_surrogate(a[prefix])
    {
        prefix -= 1;
    }
    if prefix > 0
        && prefix < b.len()
        && is_high_surrogate(b[prefix - 1])
        && is_low_surrogate(b[prefix])
    {
        prefix = prefix.saturating_sub(1);
    }
    let rem_a = a.len() - prefix;
    let rem_b = b.len() - prefix;
    let max_suffix = rem_a.min(rem_b);
    let mut suffix = 0;
    while suffix < max_suffix && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix] {
        suffix += 1;
    }
    // Never leave a low surrogate inside the matched suffix when its high surrogate differed.
    if suffix > 0
        && suffix < rem_a
        && is_low_surrogate(a[a.len() - suffix])
        && is_high_surrogate(a[a.len() - suffix - 1])
    {
        suffix -= 1;
    }
    if suffix > 0
        && suffix < rem_b
        && is_low_surrogate(b[b.len() - suffix])
        && is_high_surrogate(b[b.len() - suffix - 1])
    {
        suffix = suffix.saturating_sub(1);
    }
    (prefix, suffix)
}

fn push_inline_span(out: &mut Vec<InlineSpan>, line: usize, start: usize, end: usize) {
    if start >= end || out.len() >= MAX_INLINE_SPANS {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.line == line && start <= last.end {
            last.end = last.end.max(end);
            return;
        }
    }
    out.push(InlineSpan { line, start, end });
}

struct InlineSide<'a> {
    units: &'a [u16],
    line: usize,
    spans: &'a mut Vec<InlineSpan>,
}

fn push_refined_pair(
    left: &mut InlineSide<'_>,
    right: &mut InlineSide<'_>,
    l_range: (usize, usize),
    r_range: (usize, usize),
    ignore_ws: bool,
) {
    let (ls, le) = l_range;
    let (rs, re) = r_range;
    let l_sub = &left.units[ls..le];
    let r_sub = &right.units[rs..re];
    let (prefix, suffix) = trim_common_utf16(l_sub, r_sub);
    let l_mid_s = ls + prefix;
    let l_mid_e = le - suffix;
    let r_mid_s = rs + prefix;
    let r_mid_e = re - suffix;
    if !ignore_ws
        || left.units[l_mid_s..l_mid_e]
            .iter()
            .any(|&u| !is_diff_whitespace(u))
    {
        push_inline_span(left.spans, left.line, l_mid_s, l_mid_e);
    }
    if !ignore_ws
        || right.units[r_mid_s..r_mid_e]
            .iter()
            .any(|&u| !is_diff_whitespace(u))
    {
        push_inline_span(right.spans, right.line, r_mid_s, r_mid_e);
    }
}

fn diff_line_inline(
    left: &mut InlineSide<'_>,
    right: &mut InlineSide<'_>,
    options: DiffOptions,
    hasher: &RandomState,
) {
    if left.units.len() > MAX_INLINE_LINE_UNITS || right.units.len() > MAX_INLINE_LINE_UNITS {
        let l_len = left.units.len();
        let r_len = right.units.len();
        push_refined_pair(
            left,
            right,
            (0, l_len),
            (0, r_len),
            options.ignore_whitespace,
        );
        return;
    }

    let lt = tokenize_line(left.units, options.ignore_whitespace, hasher);
    let rt = tokenize_line(right.units, options.ignore_whitespace, hasher);
    if lt.len() > MAX_INLINE_TOKENS || rt.len() > MAX_INLINE_TOKENS {
        let l_len = left.units.len();
        let r_len = right.units.len();
        push_refined_pair(
            left,
            right,
            (0, l_len),
            (0, r_len),
            options.ignore_whitespace,
        );
        return;
    }

    let la: Vec<u64> = lt.iter().map(|t| t.hash).collect();
    let rb: Vec<u64> = rt.iter().map(|t| t.hash).collect();
    let (prefix, mid_a, mid_b, suffix) = trim_common(&la, &rb);
    if mid_a.is_empty() && mid_b.is_empty() {
        return;
    }
    let mut ops = Vec::with_capacity(mid_a.len() + mid_b.len());
    let mut steps = MAX_INLINE_STEPS;
    let solved = if mid_a.is_empty() || mid_b.is_empty() {
        push(&mut ops, EditOp::Remove, mid_a.len());
        push(&mut ops, EditOp::Insert, mid_b.len());
        true
    } else {
        myers_with_limit(mid_a, mid_b, MAX_INLINE_EDITS, &mut steps, &mut ops)
    };
    if !solved {
        let l_start = lt[prefix].start;
        let l_end = lt[lt.len() - suffix - 1].end;
        let r_start = rt[prefix].start;
        let r_end = rt[rt.len() - suffix - 1].end;
        push_refined_pair(
            left,
            right,
            (l_start, l_end),
            (r_start, r_end),
            options.ignore_whitespace,
        );
        return;
    }

    let mut ia = prefix;
    let mut ib = prefix;
    for run in ops.chunk_by(|x, y| (*x == EditOp::Equal) == (*y == EditOp::Equal)) {
        if run[0] == EditOp::Equal {
            ia += run.len();
            ib += run.len();
            continue;
        }
        let rem = run.iter().filter(|op| **op == EditOp::Remove).count();
        let ins = run.len() - rem;
        if rem > 0 && ins > 0 {
            let l_range = (lt[ia].start, lt[ia + rem - 1].end);
            let r_range = (rt[ib].start, rt[ib + ins - 1].end);
            push_refined_pair(left, right, l_range, r_range, options.ignore_whitespace);
        } else if rem > 0 {
            for tok in &lt[ia..ia + rem] {
                push_inline_span(left.spans, left.line, tok.start, tok.end);
            }
        } else {
            for tok in &rt[ib..ib + ins] {
                push_inline_span(right.spans, right.line, tok.start, tok.end);
            }
        }
        ia += rem;
        ib += ins;
    }
}

/// Collapses contiguous edit ops into navigable hunks.
fn summarize(ops: &[EditOp], left_total: usize, right_total: usize) -> DiffSummary {
    let mut summary = DiffSummary::default();
    let (mut la, mut lb) = (0, 0);
    for run in ops.chunk_by(|x, y| (*x == EditOp::Equal) == (*y == EditOp::Equal)) {
        if run[0] == EditOp::Equal {
            la += run.len();
            lb += run.len();
            continue;
        }
        let removed = run.iter().filter(|op| **op == EditOp::Remove).count();
        let inserted = run.len() - removed;
        let paired = removed.min(inserted);
        summary.changed_lines += paired;
        summary.removed_lines += removed - paired;
        summary.added_lines += inserted - paired;
        summary.hunks.push(DiffHunk {
            kind: match (removed, inserted) {
                (_, 0) => DiffKind::Removed,
                (0, _) => DiffKind::Added,
                _ => DiffKind::Changed,
            },
            left_line: (la + 1).min(left_total.max(1)),
            right_line: (lb + 1).min(right_total.max(1)),
            left_len: removed,
            right_len: inserted,
        });
        la += removed;
        lb += inserted;
    }
    summary
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditOp {
    Equal,
    Remove,
    Insert,
}

fn push(ops: &mut Vec<EditOp>, op: EditOp, count: usize) {
    ops.resize(ops.len() + count, op);
}

fn trim_common<'a>(a: &'a [u64], b: &'a [u64]) -> (usize, &'a [u64], &'a [u64], usize) {
    let prefix = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[prefix..], &b[prefix..]);
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a, b) = (&a[..a.len() - suffix], &b[..b.len() - suffix]);
    (prefix, a, b, suffix)
}

/// Appends the shortest edit from `a` to `b`, or returns false when that takes too much work.
fn solve(a: &[u64], b: &[u64], steps: &mut usize, ops: &mut Vec<EditOp>) -> bool {
    let (prefix, a, b, suffix) = trim_common(a, b);
    push(ops, EditOp::Equal, prefix);
    if a.is_empty() || b.is_empty() {
        push(ops, EditOp::Remove, a.len());
        push(ops, EditOp::Insert, b.len());
    } else if !myers(a, b, steps, ops) {
        return false;
    }
    push(ops, EditOp::Equal, suffix);
    true
}

/// Myers' greedy diff, giving up after `MAX_EDITS` edits or when `steps` runs out.
fn myers(a: &[u64], b: &[u64], steps: &mut usize, ops: &mut Vec<EditOp>) -> bool {
    myers_with_limit(a, b, MAX_EDITS, steps, ops)
}

/// Myers' greedy diff bounded by `max_edits` edits and `steps` diagonal explorations.
fn myers_with_limit(
    a: &[u64],
    b: &[u64],
    max_edits: usize,
    steps: &mut usize,
    ops: &mut Vec<EditOp>,
) -> bool {
    if a.len().abs_diff(b.len()) > max_edits {
        return false;
    }
    // The furthest `x` on each diagonal `k = x - y` after `d` edits, for k = -d, -d + 2, ..= d.
    let mut trace: Vec<u32> = Vec::new();
    let row = |d: usize| d * (d + 1) / 2;
    // Where the best path to diagonal `2 * i - d` comes from: its start and whether it inserts.
    let step = |trace: &[u32], d: usize, i: usize| -> (usize, bool) {
        let before = |i: usize| trace[row(d - 1) + i] as usize;
        if i == 0 || (i != d && before(i - 1) < before(i)) {
            (before(i), true)
        } else {
            (before(i - 1) + 1, false)
        }
    };
    let mut found = None;
    'search: for d in 0..=max_edits.min(a.len() + b.len()) {
        for i in 0..=d {
            let mut x = if d == 0 { 0 } else { step(&trace, d, i).0 };
            let mut y = x + d - 2 * i;
            let from = x;
            while x < a.len() && y < b.len() && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            trace.push(x as u32);
            if x >= a.len() && y >= b.len() {
                found = Some((d, i));
                break 'search;
            }
            let Some(left) = steps.checked_sub(1 + x - from) else {
                *steps = 0;
                return false;
            };
            *steps = left;
        }
    }
    let Some((mut d, mut i)) = found else {
        return false;
    };
    let first = ops.len();
    let mut x = a.len();
    while d > 0 {
        let (from, insert) = step(&trace, d, i);
        push(ops, EditOp::Equal, x - from);
        if insert {
            ops.push(EditOp::Insert);
            x = from;
        } else {
            ops.push(EditOp::Remove);
            x = from - 1;
            i -= 1;
        }
        d -= 1;
    }
    push(ops, EditOp::Equal, x);
    ops[first..].reverse();
    true
}

/// Compares the text between lines that occur exactly once on each side and in the same order.
fn solve_between_anchors(a: &[u64], b: &[u64], steps: &mut usize, ops: &mut Vec<EditOp>) {
    let pairs = anchors(a, b);
    if pairs.is_empty() {
        // Trying the whole again cannot help.
        *steps = 0;
    }
    let (mut from_a, mut from_b) = (0, 0);
    for (to_a, to_b) in pairs.into_iter().chain([(a.len(), b.len())]) {
        let (gap_a, gap_b) = (&a[from_a..to_a], &b[from_b..to_b]);
        let done = ops.len();
        if !solve(gap_a, gap_b, steps, ops) {
            ops.truncate(done);
            let (prefix, mid_a, mid_b, suffix) = trim_common(gap_a, gap_b);
            push(ops, EditOp::Equal, prefix);
            push(ops, EditOp::Remove, mid_a.len());
            push(ops, EditOp::Insert, mid_b.len());
            push(ops, EditOp::Equal, suffix);
        }
        if to_a < a.len() {
            ops.push(EditOp::Equal);
        }
        (from_a, from_b) = (to_a + 1, to_b + 1);
    }
}

fn anchors(a: &[u64], b: &[u64]) -> Vec<(usize, usize)> {
    #[derive(Default)]
    struct LineStats {
        count: [u32; 2],
        last: [u32; 2],
    }
    let mut lines: HashMap<u64, LineStats> = HashMap::new();
    for (side, text) in [a, b].into_iter().enumerate() {
        for (at, line) in text.iter().enumerate() {
            let seen = lines.entry(*line).or_default();
            seen.count[side] = seen.count[side].saturating_add(1);
            seen.last[side] = at as u32;
        }
    }
    let pairs: Vec<(u32, u32)> = a
        .iter()
        .enumerate()
        .filter_map(|(at, line)| {
            let seen = &lines[line];
            (seen.count == [1, 1]).then_some((at as u32, seen.last[1]))
        })
        .collect();
    // Longest run of pairs that is in order on both sides (patience sorting).
    let mut tails: Vec<usize> = Vec::new();
    let mut before: Vec<Option<usize>> = Vec::with_capacity(pairs.len());
    for (at, pair) in pairs.iter().enumerate() {
        let len = tails.partition_point(|&tail| pairs[tail].1 < pair.1);
        before.push(len.checked_sub(1).map(|last| tails[last]));
        if len == tails.len() {
            tails.push(at);
        } else {
            tails[len] = at;
        }
    }
    let mut run = Vec::with_capacity(tails.len());
    let mut next = tails.last().copied();
    while let Some(at) = next {
        run.push((pairs[at].0 as usize, pairs[at].1 as usize));
        next = before[at];
    }
    run.reverse();
    run
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_buffers_produce_zero_hunks() {
        let res = diff_lines("a\nb\nc", "a\nb\nc");
        assert!(res.is_identical());
        assert_eq!(res.added_lines, 0);
        assert_eq!(res.removed_lines, 0);
        assert_eq!(res.changed_lines, 0);
    }

    #[test]
    fn detects_added_removed_and_changed_hunks_with_line_numbers() {
        let left = "line1\nold2\nline3\nremoved4\nline5";
        let right = "line1\nnew2\nline3\nline5\nadded6";
        let res = diff_lines(left, right);
        assert_eq!(res.hunks.len(), 3);
        assert_eq!(
            res.hunks[0],
            DiffHunk {
                kind: DiffKind::Changed,
                left_line: 2,
                right_line: 2,
                left_len: 1,
                right_len: 1,
            }
        );
        assert_eq!(
            res.hunks[1],
            DiffHunk {
                kind: DiffKind::Removed,
                left_line: 4,
                right_line: 4,
                left_len: 1,
                right_len: 0,
            }
        );
        assert_eq!(
            res.hunks[2],
            DiffHunk {
                kind: DiffKind::Added,
                left_line: 5,
                right_line: 5,
                left_len: 0,
                right_len: 1,
            }
        );
        assert_eq!(res.changed_lines, 1);
        assert_eq!(res.removed_lines, 1);
        assert_eq!(res.added_lines, 1);
    }

    #[test]
    fn handles_empty_and_crlf_buffers() {
        let res = diff_lines("a\r\nb", "a\nb");
        assert!(res.is_identical());

        let res2 = diff_lines("", "one\ntwo");
        assert_eq!(res2.hunks.len(), 1);
        assert_eq!(res2.added_lines, 2);
    }

    fn numbered(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(|i| format!("line {i}")).collect()
    }

    #[test]
    fn bl066_long_files_keep_their_alignment() {
        // One new first line, one line changed near the end.
        let left = numbered(0..5_000);
        let mut right = left.clone();
        right.insert(0, "new".into());
        right[4_990] = "changed".into();
        let res = diff_lines(&left.join("\n"), &right.join("\n"));
        assert_eq!(res.hunks.len(), 2);
        let counts = (res.added_lines, res.removed_lines, res.changed_lines);
        assert_eq!(counts, (1, 0, 1));
    }

    /// Applies the hunks to `left`; the result must be `right`.
    fn rebuilt(res: &DiffSummary, left: &[String], right: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        let mut at = 0;
        for hunk in &res.hunks {
            // A line number is clamped only when the hunk has no lines on that side.
            let start = if hunk.left_len > 0 {
                hunk.left_line - 1
            } else {
                at + (hunk.right_line - 1 - out.len())
            };
            out.extend_from_slice(&left[at..start]);
            assert!(hunk.right_len == 0 || out.len() == hunk.right_line - 1);
            out.extend_from_slice(&right[out.len()..out.len() + hunk.right_len]);
            at = start + hunk.left_len;
        }
        out.extend_from_slice(&left[at..]);
        out
    }

    #[test]
    fn bl066_exact_diffs_are_valid_and_shortest() {
        // Small alphabets give many equal lines, so many ways to line them up.
        let mut seed = 7u32;
        let mut next = |below: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % below
        };
        for round in 0..400 {
            let mut side = || -> Vec<String> {
                let len = 1 + next(14);
                (0..len).map(|_| next(2 + round % 4).to_string()).collect()
            };
            let (a, b) = (side(), side());
            let res = diff_lines(&a.join("\n"), &b.join("\n"));
            assert_eq!(rebuilt(&res, &a, &b), b, "{a:?} {b:?}");
            let mut lcs = vec![vec![0; b.len() + 1]; a.len() + 1];
            for i in 0..a.len() {
                for j in 0..b.len() {
                    lcs[i + 1][j + 1] = if a[i] == b[j] {
                        lcs[i][j] + 1
                    } else {
                        lcs[i][j + 1].max(lcs[i + 1][j])
                    };
                }
            }
            let edits: usize = res.hunks.iter().map(|h| h.left_len + h.right_len).sum();
            assert_eq!(edits, a.len() + b.len() - 2 * lcs[a.len()][b.len()]);
        }
    }

    #[test]
    fn bl066_heavy_edits_stay_bounded_and_line_up_on_unique_lines() {
        // Every third line differs: far past the exact limit.
        let left = numbered(0..30_000);
        let mut right = left.clone();
        for line in right.iter_mut().step_by(3) {
            line.push('!');
        }
        let res = diff_lines(&left.join("\n"), &right.join("\n"));
        assert_eq!((res.hunks.len(), res.changed_lines), (10_000, 10_000));
        assert_eq!(rebuilt(&res, &left, &right), right);

        // Nothing to line up on: one changed block.
        let left = ["a", "b", "c"].repeat(4_000).join("\n");
        let right = ["c", "x", "x", "b"].repeat(4_000).join("\n");
        let res = diff_lines(&left, &right);
        assert_eq!(res.hunks.len(), 1);
        assert_eq!((res.changed_lines, res.added_lines), (12_000, 4_000));
    }

    #[test]
    fn bl066_bands_separate_changed_lines_from_one_sided_ones() {
        let band = |kind, start, end| DiffBand { kind, start, end };
        let [left, right] = diff_lines("same\nold\ngone\nlast", "new\nsame\nnow\nlast").bands();
        assert_eq!(
            left,
            [band(DiffKind::Changed, 2, 3), band(DiffKind::Removed, 3, 4)]
        );
        assert_eq!(
            right,
            [band(DiffKind::Added, 1, 2), band(DiffKind::Changed, 3, 4)]
        );
    }

    #[test]
    fn bl145_fallback_preserves_common_prefix_and_suffix() {
        let mut left = vec!["hdr".to_owned(); 20];
        let mut right = vec!["hdr".to_owned(); 20];
        left.extend(["a", "b", "c"].repeat(4_000).into_iter().map(str::to_owned));
        right.extend(
            ["c", "x", "x", "b"]
                .repeat(4_000)
                .into_iter()
                .map(str::to_owned),
        );
        left.extend(vec!["ftr".to_owned(); 15]);
        right.extend(vec!["ftr".to_owned(); 15]);
        let res = diff_lines(&left.join("\n"), &right.join("\n"));
        assert_eq!(res.hunks.len(), 1);
        assert_eq!(res.hunks[0].left_line, 21);
        assert_eq!(res.hunks[0].right_line, 21);
        assert_eq!((res.changed_lines, res.added_lines), (12_000, 4_000));
        assert_eq!(rebuilt(&res, &left, &right), right);
    }

    fn slice_u16(text: &str, span: InlineSpan) -> String {
        let units: Vec<u16> = text.encode_utf16().collect();
        String::from_utf16(&units[span.start..span.end]).expect("span must not split surrogate")
    }

    #[test]
    fn bl157_inline_word_and_char_spans_highlight_only_changes() {
        let left = "let count = old_value + 1;";
        let right = "let count = new_value + 2;";
        let res = diff_lines(left, right);
        assert_eq!(res.hunks.len(), 1);
        let [l_spans, r_spans] = res.inline_spans();
        assert_eq!(l_spans.len(), 2, "{l_spans:?}");
        assert_eq!(r_spans.len(), 2, "{r_spans:?}");
        assert_eq!(slice_u16(left, l_spans[0]), "old");
        assert_eq!(slice_u16(right, r_spans[0]), "new");
        assert_eq!(slice_u16(left, l_spans[1]), "1");
        assert_eq!(slice_u16(right, r_spans[1]), "2");

        // Pure insertion inside a changed line highlights only the inserted text on the right.
        let l2 = "hello world";
        let r2 = "hello big world";
        let res2 = diff_lines(l2, r2);
        assert!(res2.left_inline.is_empty(), "{:?}", res2.left_inline);
        let inserted: String = res2
            .right_inline
            .iter()
            .map(|&s| slice_u16(r2, s))
            .collect();
        assert_eq!(inserted.trim(), "big");
    }

    #[test]
    fn bl157_inline_spans_never_split_utf16_surrogate_pairs() {
        // Both emoji share high surrogate 0xD83D.
        let left = "a😀b";
        let right = "a😎b";
        let res = diff_lines(left, right);
        assert_eq!(
            res.left_inline,
            [InlineSpan {
                line: 1,
                start: 1,
                end: 3
            }]
        );
        assert_eq!(
            res.right_inline,
            [InlineSpan {
                line: 1,
                start: 1,
                end: 3
            }]
        );
        assert_eq!(slice_u16(left, res.left_inline[0]), "😀");
        assert_eq!(slice_u16(right, res.right_inline[0]), "😎");

        // Same low surrogate, different high surrogate.
        let a: Vec<u16> = vec![b'x' as u16, 0xD83D, 0xDE00];
        let b: Vec<u16> = vec![b'x' as u16, 0xD83E, 0xDE00];
        let (p, s) = trim_common_utf16(&a, &b);
        assert_eq!((p, s), (1, 0));

        // Unpaired surrogates do not panic and remain valid indices.
        let u_left = vec![0xD800, b'a' as u16, 0xDC00];
        let u_right = vec![0xD800, b'b' as u16, 0xDC00];
        let res_u = diff_units(&u_left, &u_right);
        assert_eq!(
            res_u.left_inline,
            [InlineSpan {
                line: 1,
                start: 1,
                end: 2
            }]
        );
        assert_eq!(
            res_u.right_inline,
            [InlineSpan {
                line: 1,
                start: 1,
                end: 2
            }]
        );
    }

    #[test]
    fn bl157_ignore_whitespace_skips_space_only_diffs_and_inline_ws() {
        let left = "  fn main() {\n    let x = 1;\n\tlet y = 2;\n}";
        let right = "fn main(){\nlet x=1;\n  let y = 3;\n}";
        let strict = diff_lines(left, right);
        assert_eq!(strict.changed_lines, 3);

        let opts = DiffOptions {
            ignore_whitespace: true,
        };
        let relaxed = diff_lines_with_options(left, right, opts);
        assert_eq!(relaxed.hunks.len(), 1);
        assert_eq!(relaxed.hunks[0].left_line, 3);
        assert_eq!(relaxed.changed_lines, 1);
        assert_eq!(slice_u16("\tlet y = 2;", relaxed.left_inline[0]), "2");
        assert_eq!(slice_u16("  let y = 3;", relaxed.right_inline[0]), "3");

        // Identical ignoring whitespace yields 0 hunks.
        let eq = diff_lines_with_options("a   b\tc\u{00A0}d", "abcd", opts);
        assert!(eq.is_identical());
        assert!(eq.left_inline.is_empty() && eq.right_inline.is_empty());
        assert_eq!(eq.counts_text(), "0 differences (identical)");
    }

    #[test]
    fn bl157_inline_fallback_stays_bounded_for_long_lines_and_many_tokens() {
        // Line longer than MAX_INLINE_LINE_UNITS uses O(N) prefix/suffix fallback.
        let prefix = "a".repeat(MAX_INLINE_LINE_UNITS + 50);
        let left = format!("{prefix}OLDtail");
        let right = format!("{prefix}NEWtail");
        let res = diff_lines(&left, &right);
        assert_eq!(res.left_inline.len(), 1);
        assert_eq!(res.right_inline.len(), 1);
        assert_eq!(slice_u16(&left, res.left_inline[0]), "OLD");
        assert_eq!(slice_u16(&right, res.right_inline[0]), "NEW");

        // Line with more tokens than MAX_INLINE_TOKENS also falls back safely.
        let left_toks = (0..MAX_INLINE_TOKENS + 20)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let right_toks = left_toks.replacen("w10 ", "CHANGED ", 1);
        let res_tok = diff_lines(&left_toks, &right_toks);
        assert_eq!(res_tok.left_inline.len(), 1);
        assert_eq!(res_tok.right_inline.len(), 1);
        assert_eq!(slice_u16(&left_toks, res_tok.left_inline[0]), "w10");
        assert_eq!(slice_u16(&right_toks, res_tok.right_inline[0]), "CHANGED");

        // Many changed pairs are capped at MAX_INLINE_PAIRS.
        let l_many = (0..MAX_INLINE_PAIRS + 100)
            .map(|i| format!("left_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let r_many = (0..MAX_INLINE_PAIRS + 100)
            .map(|i| format!("right_{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let res_many = diff_lines(&l_many, &r_many);
        let max_line_l = res_many
            .left_inline
            .iter()
            .map(|s| s.line)
            .max()
            .unwrap_or(0);
        assert!(max_line_l <= MAX_INLINE_PAIRS, "max_line_l={max_line_l}");
        assert!(res_many.left_inline.len() <= MAX_INLINE_SPANS);
        assert!(res_many.right_inline.len() <= MAX_INLINE_SPANS);
    }

    #[test]
    fn bl157_summary_counts_text_and_align_line_mapping() {
        let left = "l1\nold2\nold3\nl4\nremoved5\nl6\nl7";
        let right = "l1\nnew2\nl4\nl6\nadd_a\nadd_b\nl7";
        let res = diff_lines(left, right);
        assert_eq!(res.counts_text(), "3 hunks (+2 -2 ~1)");
        assert_eq!(res.align_line(true, 1), 1);
        assert_eq!(res.align_line(true, 2), 2);
        assert_eq!(res.align_line(true, 3), 2); // clamped inside changed hunk
        assert_eq!(res.align_line(true, 4), 3); // shifted by -1
        assert_eq!(res.align_line(true, 5), 4); // removed line maps to right anchor
        assert_eq!(res.align_line(true, 6), 4);
        assert_eq!(res.align_line(true, 7), 7); // shifted after insertion
        assert_eq!(res.align_line(false, 5), 7); // inside insertion maps to left anchor
        assert_eq!(res.align_line(false, 7), 7);

        let single = diff_lines("a\nb", "a\nc");
        assert_eq!(single.counts_text(), "1 hunk (+0 -0 ~1)");
    }
}
