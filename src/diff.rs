//! Pure in-memory line diff engine for side-by-side tab comparison (no Git required).

use std::collections::HashMap;

/// Maximum lines per side for full LCS matrix diffing; larger inputs use a bounded
/// linear-time line-by-line diff fallback so UI stays responsive.
const MAX_LCS_LINES: usize = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffKind {
    Equal,
    Removed,
    Added,
    Changed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffHunk {
    pub kind: DiffKind,
    /// 1-based line number on the left side (clamped to >= 1).
    pub left_line: usize,
    /// 1-based line number on the right side (clamped to >= 1).
    pub right_line: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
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
}

/// Computes line-level diff hunks between two in-memory UTF-8 strings (`left` and `right`).
/// Trims common prefix/suffix lines first for O(N) fast paths on nearly-identical buffers.
pub fn diff_lines(left: &str, right: &str) -> DiffSummary {
    let a: Vec<&str> = if left.is_empty() {
        Vec::new()
    } else {
        left.split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect()
    };
    let b: Vec<&str> = if right.is_empty() {
        Vec::new()
    } else {
        right
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect()
    };

    let mut prefix = 0usize;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut a_end = a.len();
    let mut b_end = b.len();
    while a_end > prefix && b_end > prefix && a[a_end - 1] == b[b_end - 1] {
        a_end -= 1;
        b_end -= 1;
    }

    if prefix == a_end && prefix == b_end {
        return DiffSummary {
            hunks: Vec::new(),
            added_lines: 0,
            removed_lines: 0,
            changed_lines: 0,
        };
    }

    let mid_a = &a[prefix..a_end];
    let mid_b = &b[prefix..b_end];

    let ops = if mid_a.len() <= MAX_LCS_LINES && mid_b.len() <= MAX_LCS_LINES {
        lcs_diff(mid_a, mid_b)
    } else {
        linear_diff(mid_a, mid_b)
    };

    // Collapse contiguous edit ops into navigable hunks.
    let mut hunks = Vec::new();
    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;
    let mut changed_lines = 0usize;

    let mut i = 0usize;
    let mut la = prefix;
    let mut lb = prefix;
    while i < ops.len() {
        match ops[i] {
            EditOp::Equal => {
                la += 1;
                lb += 1;
                i += 1;
            }
            EditOp::Remove | EditOp::Insert => {
                let hunk_left = la + 1;
                let hunk_right = lb + 1;
                let mut rem = 0usize;
                let mut ins = 0usize;
                while i < ops.len() && ops[i] != EditOp::Equal {
                    match ops[i] {
                        EditOp::Remove => {
                            rem += 1;
                            la += 1;
                        }
                        EditOp::Insert => {
                            ins += 1;
                            lb += 1;
                        }
                        EditOp::Equal => break,
                    }
                    i += 1;
                }
                let kind = match (rem > 0, ins > 0) {
                    (true, true) => {
                        let paired = rem.min(ins);
                        changed_lines += paired;
                        removed_lines += rem - paired;
                        added_lines += ins - paired;
                        DiffKind::Changed
                    }
                    (true, false) => {
                        removed_lines += rem;
                        DiffKind::Removed
                    }
                    (false, true) => {
                        added_lines += ins;
                        DiffKind::Added
                    }
                    (false, false) => DiffKind::Equal,
                };
                hunks.push(DiffHunk {
                    kind,
                    left_line: hunk_left.min(a.len().max(1)),
                    right_line: hunk_right.min(b.len().max(1)),
                });
            }
        }
    }

    DiffSummary {
        hunks,
        added_lines,
        removed_lines,
        changed_lines,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditOp {
    Equal,
    Remove,
    Insert,
}

/// Standard DP LCS diff on interned line IDs (fast u32 comparisons, exact minimal hunks).
fn lcs_diff(a: &[&str], b: &[&str]) -> Vec<EditOp> {
    let mut ids: HashMap<&str, u32> = HashMap::with_capacity(a.len() + b.len());
    let mut next_id = 0u32;
    let a_ids: Vec<u32> = a
        .iter()
        .map(|&s| {
            *ids.entry(s).or_insert_with(|| {
                let id = next_id;
                next_id += 1;
                id
            })
        })
        .collect();
    let b_ids: Vec<u32> = b
        .iter()
        .map(|&s| {
            *ids.entry(s).or_insert_with(|| {
                let id = next_id;
                next_id += 1;
                id
            })
        })
        .collect();

    let n = a_ids.len();
    let m = b_ids.len();
    let cols = m + 1;
    let mut dp = vec![0u32; (n + 1) * cols];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            dp[i * cols + j] = if a_ids[i] == b_ids[j] {
                dp[(i + 1) * cols + (j + 1)] + 1
            } else {
                dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
            };
        }
    }

    let mut ops = Vec::with_capacity(n + m);
    let mut i = 0;
    let mut j = 0;
    while i < n && j < m {
        if a_ids[i] == b_ids[j] {
            ops.push(EditOp::Equal);
            i += 1;
            j += 1;
        } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
            ops.push(EditOp::Remove);
            i += 1;
        } else {
            ops.push(EditOp::Insert);
            j += 1;
        }
    }
    while i < n {
        ops.push(EditOp::Remove);
        i += 1;
    }
    while j < m {
        ops.push(EditOp::Insert);
        j += 1;
    }
    ops
}

/// Bounded linear-time fallback for very large files (> MAX_LCS_LINES differing span).
fn linear_diff(a: &[&str], b: &[&str]) -> Vec<EditOp> {
    let mut ops = Vec::with_capacity(a.len() + b.len());
    let shared = a.len().min(b.len());
    for i in 0..shared {
        if a[i] == b[i] {
            ops.push(EditOp::Equal);
        } else {
            ops.push(EditOp::Remove);
            ops.push(EditOp::Insert);
        }
    }
    for _ in shared..a.len() {
        ops.push(EditOp::Remove);
    }
    for _ in shared..b.len() {
        ops.push(EditOp::Insert);
    }
    ops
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
            }
        );
        assert_eq!(
            res.hunks[1],
            DiffHunk {
                kind: DiffKind::Removed,
                left_line: 4,
                right_line: 4,
            }
        );
        assert_eq!(
            res.hunks[2],
            DiffHunk {
                kind: DiffKind::Added,
                left_line: 5,
                right_line: 5,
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
}
