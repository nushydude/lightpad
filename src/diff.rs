//! Pure in-memory line diff engine for side-by-side tab comparison (no Git required).

use std::{
    collections::HashMap,
    hash::{BuildHasher, RandomState},
};

/// Most lines that may differ in an exact comparison. Its trace takes 2 MB at this limit.
const MAX_EDITS: usize = 1_000;
/// Most work for an exact comparison, whatever the size of the files.
const MAX_STEPS: usize = 4_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    Removed,
    Added,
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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffSummary {
    pub hunks: Vec<DiffHunk>,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub changed_lines: usize,
}

impl DiffSummary {
    pub fn is_identical(&self) -> bool {
        self.hunks.is_empty()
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
    let units = |text: &str| text.encode_utf16().collect::<Vec<_>>();
    diff_units(&units(left), &units(right))
}

/// Computes line-level diff hunks between two UTF-16 texts, whose line breaks may differ.
/// Exact while few lines differ. Past `MAX_EDITS` or `MAX_STEPS` it lines the texts up on lines
/// that occur once in each, and what still differs too much becomes one changed block.
pub fn diff_units(left: &[u16], right: &[u16]) -> DiffSummary {
    let hasher = RandomState::new();
    let a = line_hashes(left, &hasher);
    let b = line_hashes(right, &hasher);
    let mut ops = Vec::with_capacity(a.len() + b.len());
    let mut steps = MAX_STEPS;
    if !solve(&a, &b, &mut steps, &mut ops) {
        ops.clear();
        steps = MAX_STEPS;
        solve_between_anchors(&a, &b, &mut steps, &mut ops);
    }
    summarize(&ops, a.len(), b.len())
}

/// One 64-bit hash per line, so that comparing lines takes the same time whatever their length.
fn line_hashes(text: &[u16], hasher: &RandomState) -> Vec<u64> {
    let mut lines = Vec::new();
    if text.is_empty() {
        return lines;
    }
    let mut start = 0;
    for (at, &unit) in text.iter().enumerate() {
        if unit == b'\n' as u16 && at > 0 && text[at - 1] == b'\r' as u16 {
            start = at + 1;
        } else if unit == b'\r' as u16 || unit == b'\n' as u16 {
            lines.push(hasher.hash_one(&text[start..at]));
            start = at + 1;
        }
    }
    lines.push(hasher.hash_one(&text[start..]));
    lines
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
    if a.len().abs_diff(b.len()) > MAX_EDITS {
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
    'search: for d in 0..=MAX_EDITS.min(a.len() + b.len()) {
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
}
