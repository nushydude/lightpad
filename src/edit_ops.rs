use std::collections::HashSet;

use crate::document::Language;

/// Returns `(line_start_byte, line_end_byte)` covering all lines touched by `start..end`.
/// `line_end_byte` excludes the trailing `\n` (if any).
fn line_bounds(text: &str, start: usize, end: usize) -> (usize, usize) {
    let s = crate::search::floor_char_boundary(text, start);
    let e = crate::search::floor_char_boundary(text, end).max(s);
    let line_start = text[..s].rfind('\n').map_or(0, |idx| idx + 1);
    let probe_end = if e > s && e > 0 && text.as_bytes()[e - 1] == b'\n' {
        e - 1
    } else {
        e
    };
    let line_end = text[probe_end..]
        .find('\n')
        .map_or(text.len(), |rel| probe_end + rel);
    (line_start, line_end)
}

/// Computes the byte range to select on a triple-click at `byte_offset`.
///
/// Prefers the tightest non-empty enclosing delimiter pair (`"..."`, `'...'`,
/// `` `...` ``, `(...)`, `[...]`, `{...}`, XML/HTML `>...</`, or single-line
/// `<...>`) containing `byte_offset` that differs from `current_sel`, falling
/// back to the full logical line (excluding its trailing `\n`).
pub fn triple_click_range(
    text: &str,
    byte_offset: usize,
    current_sel: (usize, usize),
) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }
    let pos = crate::search::floor_char_boundary(text, byte_offset);
    let (mut sel_s, mut sel_e) = (current_sel.0.min(text.len()), current_sel.1.min(text.len()));
    if sel_s > sel_e {
        std::mem::swap(&mut sel_s, &mut sel_e);
    }
    sel_s = crate::search::floor_char_boundary(text, sel_s);
    while sel_e < text.len() && !text.is_char_boundary(sel_e) {
        sel_e += 1;
    }
    let normalized_sel = (sel_s, sel_e);

    let (line_start, line_end) = line_bounds(text, pos, pos);
    const BRACKET_WINDOW: usize = 65_536;
    let mut win_start = pos.saturating_sub(BRACKET_WINDOW);
    while win_start < text.len() && !text.is_char_boundary(win_start) {
        win_start += 1;
    }
    let win_end = crate::search::floor_char_boundary(text, pos.saturating_add(BRACKET_WINDOW));

    let mut candidates = Vec::new();
    let mut push = |s: usize, e: usize| {
        if s <= pos && pos <= e && s < e {
            candidates.push((s, e));
        }
    };
    collect_quote_candidates(text, line_start, line_end, &mut push);
    collect_bracket_candidates(text, win_start, win_end, &mut push);
    collect_tag_inner_candidate(text, pos, win_start, win_end, &mut push);
    collect_angle_bracket_candidate(text, pos, line_start, line_end, &mut push);

    candidates.sort_by(|a, b| (a.1 - a.0).cmp(&(b.1 - b.0)).then_with(|| b.0.cmp(&a.0)));
    candidates.dedup();
    candidates
        .into_iter()
        .find(|&cand| cand != normalized_sel)
        .unwrap_or((line_start, line_end))
}

fn collect_quote_candidates(
    text: &str,
    line_start: usize,
    line_end: usize,
    push: &mut impl FnMut(usize, usize),
) {
    let line = &text[line_start..line_end];
    for quote in ['"', '\'', '`'] {
        let mut open: Option<usize> = None;
        let mut escaped = false;
        for (i, ch) in line.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if open.is_some() && ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == quote {
                if quote == '\'' {
                    let prev_alnum = line[..i]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_ascii_alphanumeric());
                    let next_alnum = line[i + 1..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphanumeric());
                    if prev_alnum && next_alnum {
                        continue;
                    }
                }
                if let Some(inner_start) = open {
                    push(line_start + inner_start, line_start + i);
                    open = None;
                } else {
                    open = Some(i + quote.len_utf8());
                }
            }
        }
    }
}

fn collect_bracket_candidates(
    text: &str,
    win_start: usize,
    win_end: usize,
    push: &mut impl FnMut(usize, usize),
) {
    if win_start >= win_end {
        return;
    }
    let mut stack: Vec<(u8, usize)> = Vec::new();
    for (rel, b) in text[win_start..win_end].bytes().enumerate() {
        let abs = win_start + rel;
        match b {
            b'(' | b'[' | b'{' => stack.push((b, abs)),
            b')' | b']' | b'}' => {
                let expected = match b {
                    b')' => b'(',
                    b']' => b'[',
                    _ => b'{',
                };
                if let Some(idx) = stack.iter().rposition(|&(op, _)| op == expected) {
                    let (_, open_abs) = stack[idx];
                    stack.truncate(idx);
                    push(open_abs + 1, abs);
                }
            }
            _ => {}
        }
    }
}

fn collect_tag_inner_candidate(
    text: &str,
    pos: usize,
    win_start: usize,
    win_end: usize,
    push: &mut impl FnMut(usize, usize),
) {
    let bytes = text.as_bytes();
    let back_bytes = pos.saturating_sub(win_start);
    let back_gt = (0..back_bytes)
        .rev()
        .map(|off| win_start + off)
        .find_map(|idx| match bytes[idx] {
            b'>' => Some(Some(idx)),
            b'<' => Some(None),
            _ => None,
        })
        .flatten();
    let Some(gt_idx) = back_gt else { return };
    let not_self_closing = gt_idx == 0 || bytes[gt_idx - 1] != b'/';
    let tag_start_floor = gt_idx.saturating_sub(2_048);
    let has_tag_open = (tag_start_floor..gt_idx)
        .rev()
        .find_map(|idx| match bytes[idx] {
            b'<' => Some(true),
            b'>' => Some(false),
            _ => None,
        })
        .unwrap_or(false);
    if !not_self_closing || !has_tag_open {
        return;
    }
    let fwd_lt = (pos..win_end)
        .find_map(|idx| match bytes[idx] {
            b'<' => Some(Some(idx)),
            b'>' => Some(None),
            _ => None,
        })
        .flatten();
    if let Some(lt_idx) = fwd_lt {
        if text[lt_idx..].starts_with("</") {
            push(gt_idx + 1, lt_idx);
        }
    }
}

fn collect_angle_bracket_candidate(
    text: &str,
    pos: usize,
    line_start: usize,
    line_end: usize,
    push: &mut impl FnMut(usize, usize),
) {
    let bytes = text.as_bytes();
    let line_pos = pos.clamp(line_start, line_end);
    let prev_lt = (line_start..line_pos)
        .rev()
        .find_map(|idx| match bytes[idx] {
            b'<' => Some(Some(idx)),
            b'>' => Some(None),
            _ => None,
        });
    if let Some(Some(lt_idx)) = prev_lt {
        let next_gt = (line_pos..line_end).find_map(|idx| match bytes[idx] {
            b'>' => Some(Some(idx)),
            b'<' => Some(None),
            _ => None,
        });
        if let Some(Some(gt_idx)) = next_gt {
            push(lt_idx + 1, gt_idx);
        }
    }
}

/// Duplicates the selected text (if non-empty) or the current line below itself.
/// Returns `(new_text, new_sel_start, new_sel_end)`.
pub fn duplicate_line_or_selection(text: &str, start: usize, end: usize) -> (String, usize, usize) {
    let s = start.min(text.len());
    let e = end.max(s).min(text.len());
    if s < e {
        let chunk = &text[s..e];
        let mut out = String::with_capacity(text.len() + chunk.len());
        out.push_str(&text[..e]);
        out.push_str(chunk);
        out.push_str(&text[e..]);
        return (out, e, e + chunk.len());
    }
    let (ls, le) = line_bounds(text, s, s);
    let line = &text[ls..le];
    let col = s - ls;
    let mut out = String::with_capacity(text.len() + line.len() + 1);
    out.push_str(&text[..le]);
    out.push('\n');
    out.push_str(line);
    out.push_str(&text[le..]);
    let new_caret = le + 1 + col;
    (out, new_caret, new_caret)
}

/// Moves the line(s) covered by `start..end` up or down by one line.
/// Returns `None` if the block is already at the document boundary.
pub fn move_lines(
    text: &str,
    start: usize,
    end: usize,
    up: bool,
) -> Option<(String, usize, usize)> {
    let s = crate::search::floor_char_boundary(text, start);
    let e = crate::search::floor_char_boundary(text, end).max(s);
    let (ls, le) = line_bounds(text, s, e);
    if up {
        if ls == 0 {
            return None;
        }
        let prev_end = ls - 1;
        let prev_start = text[..prev_end].rfind('\n').map_or(0, |idx| idx + 1);
        let prev_line = &text[prev_start..prev_end];
        let block = &text[ls..le];
        let mut out = String::with_capacity(text.len());
        out.push_str(&text[..prev_start]);
        out.push_str(block);
        out.push('\n');
        out.push_str(prev_line);
        out.push_str(&text[le..]);
        let delta = ls - prev_start;
        let new_s = s.saturating_sub(delta).min(out.len());
        let new_e = e.saturating_sub(delta).max(new_s).min(out.len());
        Some((out, new_s, new_e))
    } else {
        if le >= text.len() {
            return None;
        }
        let next_start = le + 1;
        let next_end = text[next_start..]
            .find('\n')
            .map_or(text.len(), |rel| next_start + rel);
        let block = &text[ls..le];
        let next_line = &text[next_start..next_end];
        let mut out = String::with_capacity(text.len());
        out.push_str(&text[..ls]);
        out.push_str(next_line);
        out.push('\n');
        out.push_str(block);
        out.push_str(&text[next_end..]);
        let delta = next_line.len() + 1;
        let new_s = s.saturating_add(delta).min(out.len());
        let new_e = e.saturating_add(delta).max(new_s).min(out.len());
        Some((out, new_s, new_e))
    }
}

enum CommentStyle {
    Line(&'static str),
    Block(&'static str, &'static str),
}

fn comment_style(language: Language) -> Option<CommentStyle> {
    match language {
        Language::JavaScript | Language::TypeScript | Language::Rust | Language::Jsonc => {
            Some(CommentStyle::Line("//"))
        }
        Language::Python | Language::Shell | Language::Toml | Language::Yaml => {
            Some(CommentStyle::Line("#"))
        }
        Language::Sql => Some(CommentStyle::Line("--")),
        Language::Xml | Language::Html => Some(CommentStyle::Block("<!--", "-->")),
        Language::Css => Some(CommentStyle::Block("/*", "*/")),
        Language::Plain | Language::Json | Language::Markdown => None,
    }
}

/// Where a caret at `col` of `old` belongs once commenting has turned that line into `new`.
fn caret_after_comment(old: &str, new: &str, col: usize, style: CommentStyle) -> usize {
    let (open, tail) = match style {
        CommentStyle::Line(prefix) => (prefix, 0),
        CommentStyle::Block(open, close) => (open, close.len() + 1),
    };
    let added = new.trim_end().len() > old.trim_end().len();
    let commented = if added { new } else { old };
    let Some(at) = commented.find(open).filter(|&at| col >= at) else {
        return col;
    };
    let lead = open.len() + usize::from(commented[at + open.len()..].starts_with(' '));
    if added {
        (col + lead).min(new.len() - tail)
    } else {
        (col.saturating_sub(lead)).max(at).min(new.len())
    }
}

/// Toggles comments on the lines covered by `start..end` for `language`.
/// A caret stays on its text; a selection grows to the whole lines.
pub fn toggle_comment(
    text: &str,
    start: usize,
    end: usize,
    language: Language,
) -> Option<(String, usize, usize)> {
    let style = comment_style(language)?;
    let s = start.min(text.len());
    let e = end.max(s).min(text.len());
    let (ls, le) = line_bounds(text, s, e);
    let slice = &text[ls..le];
    let lines: Vec<&str> = slice.split('\n').collect();
    let has_non_empty = lines.iter().any(|line| !line.trim().is_empty());

    let transformed = match style {
        CommentStyle::Line(prefix) => toggle_line_comments(&lines, has_non_empty, prefix),
        CommentStyle::Block(open, close) => {
            toggle_block_comments(&lines, has_non_empty, open, close)
        }
    };

    let joined = transformed.join("\n");
    let out = splice_range(text, ls, le, &joined);
    if s == e {
        let caret = ls + caret_after_comment(slice, &joined, s - ls, style);
        return Some((out, caret, caret));
    }
    let new_end = ls + joined.len();
    Some((out, ls, new_end))
}

fn toggle_line_comments(lines: &[&str], has_non_empty: bool, prefix: &str) -> Vec<String> {
    let all_commented = has_non_empty
        && lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .all(|l| l.trim_start().starts_with(prefix));
    if all_commented {
        lines
            .iter()
            .map(|l| {
                let indent = l.len() - l.trim_start().len();
                let rest = &l[indent..];
                if let Some(after) = rest.strip_prefix(prefix) {
                    let stripped = after.strip_prefix(' ').unwrap_or(after);
                    format!("{}{}", &l[..indent], stripped)
                } else {
                    (*l).to_owned()
                }
            })
            .collect()
    } else {
        let min_indent = lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.len() - l.trim_start().len())
            .min()
            .unwrap_or(0);
        lines
            .iter()
            .map(|l| {
                if l.trim().is_empty() && has_non_empty {
                    (*l).to_owned()
                } else {
                    // Lines may indent with different-width characters (space, NBSP).
                    let split = crate::search::floor_char_boundary(l, min_indent);
                    format!("{}{} {}", &l[..split], prefix, &l[split..])
                }
            })
            .collect()
    }
}

fn toggle_block_comments(
    lines: &[&str],
    has_non_empty: bool,
    open: &str,
    close: &str,
) -> Vec<String> {
    let all_commented = has_non_empty
        && lines.iter().filter(|l| !l.trim().is_empty()).all(|l| {
            let t = l.trim();
            t.starts_with(open) && t.ends_with(close) && t.len() >= open.len() + close.len()
        });
    lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() && has_non_empty {
                return (*l).to_owned();
            }
            let indent = l.len() - l.trim_start().len();
            let trimmed = l[indent..].trim_end();
            if all_commented {
                let inner = trimmed
                    .strip_prefix(open)
                    .and_then(|r| r.strip_suffix(close))
                    .unwrap_or(trimmed);
                let inner = inner.strip_prefix(' ').unwrap_or(inner);
                let inner = inner.strip_suffix(' ').unwrap_or(inner);
                format!("{}{}", &l[..indent], inner)
            } else {
                format!("{}{} {} {}", &l[..indent], open, trimmed, close)
            }
        })
        .collect()
}

fn splice_range(text: &str, start: usize, end: usize, replacement: &str) -> String {
    let mut out = String::with_capacity(text.len() - (end - start) + replacement.len());
    out.push_str(&text[..start]);
    out.push_str(replacement);
    out.push_str(&text[end..]);
    out
}

fn map_line_block(
    text: &str,
    start: usize,
    end: usize,
    transform: impl FnOnce(&mut Vec<&str>),
) -> (String, usize, usize) {
    let (ls, le) = target_line_block(text, start, end);
    let mut lines: Vec<&str> = text[ls..le].split('\n').collect();
    transform(&mut lines);
    let joined = lines.join("\n");
    let new_end = ls + joined.len();
    (splice_range(text, ls, le, &joined), ls, new_end)
}

/// Sorts lines in the selected range (or whole document if single-line/empty selection).
pub fn sort_lines(
    text: &str,
    start: usize,
    end: usize,
    descending: bool,
) -> (String, usize, usize) {
    map_line_block(text, start, end, |lines| {
        lines.sort_by(|a, b| {
            let ord = a
                .bytes()
                .map(|c| c.to_ascii_lowercase())
                .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
                .then_with(|| a.cmp(b));
            if descending { ord.reverse() } else { ord }
        });
    })
}

/// Removes duplicate lines in the selected range (or whole document), preserving first-seen order.
/// Returns `(new_text, removed_count, new_sel_start, new_sel_end)`.
pub fn deduplicate_lines(text: &str, start: usize, end: usize) -> (String, usize, usize, usize) {
    let mut removed = 0usize;
    let (out, ls, le) = map_line_block(text, start, end, |lines| {
        let mut seen = HashSet::with_capacity(lines.len());
        lines.retain(|line| {
            if seen.insert(*line) {
                true
            } else {
                removed += 1;
                false
            }
        });
    });
    (out, removed, ls, le)
}

/// Trims trailing spaces and tabs from every line in `text`.
/// Returns `(new_text, modified_line_count)`.
pub fn trim_trailing_whitespace(text: &str) -> (String, usize) {
    let mut out = String::with_capacity(text.len());
    let mut modified = 0usize;
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_end_matches([' ', '\t']);
        if trimmed.len() != line.len() {
            modified += 1;
        }
        out.push_str(trimmed);
    }
    (out, modified)
}

/// Deletes each logical line touched by `ranges` (each as a `(start, end)` byte span) once.
/// Handles the last line without a trailing newline cleanly.
/// Returns `(new_text, new_caret, new_caret)`.
fn delete_lines_ranges(text: &str, ranges: &[(usize, usize)]) -> (String, usize, usize) {
    if text.is_empty() || ranges.is_empty() {
        return (text.to_owned(), 0, 0);
    }
    let mut spans: Vec<(usize, usize)> = ranges
        .iter()
        .map(|&(s, e)| line_bounds(text, s, e))
        .collect();
    spans.sort_unstable();
    // Merge overlapping or adjacent line spans (e.g. consecutive lines separated by '\n').
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (ls, le) in spans {
        if let Some(last) = merged.last_mut() {
            if ls <= last.1.saturating_add(1) {
                last.1 = last.1.max(le);
                continue;
            }
        }
        merged.push((ls, le));
    }

    // Expand each merged span to consume one newline delimiter so no stray blank line remains.
    let mut removals: Vec<(usize, usize)> = Vec::with_capacity(merged.len());
    for (ls, le) in merged {
        let (rem_s, rem_e) = if le < text.len() {
            (ls, le + 1)
        } else if ls > 0 {
            (ls - 1, le)
        } else {
            (0, text.len())
        };
        if let Some(last) = removals.last_mut() {
            if rem_s <= last.1 {
                last.1 = last.1.max(rem_e);
                continue;
            }
        }
        removals.push((rem_s, rem_e));
    }

    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut first_caret: Option<usize> = None;
    for (rem_s, rem_e) in removals {
        if rem_s > cursor {
            out.push_str(&text[cursor..rem_s]);
        }
        if first_caret.is_none() {
            first_caret = Some(out.len());
        }
        cursor = rem_e;
    }
    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }
    let caret = first_caret.unwrap_or(0).min(out.len());
    (out, caret, caret)
}

/// Deletes the current or selected logical lines.
pub fn delete_lines(text: &str, start: usize, end: usize) -> (String, usize, usize) {
    delete_lines_ranges(text, &[(start, end)])
}

/// Inserts a blank line above (`above = true`) or below (`above = false`) the line containing `pos`
/// without splitting the current line's text, carrying forward the current line's leading whitespace.
pub fn insert_blank_line(text: &str, pos: usize, above: bool) -> (String, usize, usize) {
    let p = pos.min(text.len());
    let (ls, le) = line_bounds(text, p, p);
    let indent_len = text[ls..le]
        .bytes()
        .take_while(|&b| b == b' ' || b == b'\t')
        .count();
    let indent = &text[ls..ls + indent_len];
    let mut out = String::with_capacity(text.len() + indent.len() + 1);
    if above {
        out.push_str(&text[..ls]);
        out.push_str(indent);
        out.push('\n');
        out.push_str(&text[ls..]);
        let caret = ls + indent.len();
        (out, caret, caret)
    } else {
        out.push_str(&text[..le]);
        out.push('\n');
        out.push_str(indent);
        out.push_str(&text[le..]);
        let caret = le + 1 + indent.len();
        (out, caret, caret)
    }
}

/// Indents (`outdent = false`) or outdents (`outdent = true`) all logical lines touched by `start..end`
/// by one configured `indent` level, preserving selection bounds across the shifted lines.
/// Returns `None` if no line changed.
pub fn indent_lines(
    text: &str,
    start: usize,
    end: usize,
    indent: &str,
    outdent: bool,
) -> Option<(String, usize, usize)> {
    let s = start.min(text.len());
    let e = end.max(s).min(text.len());
    let (ls, le) = line_bounds(text, s, e);
    let slice = &text[ls..le];
    let tab_spaces = if indent == "\t" {
        4usize
    } else {
        indent.len().max(1)
    };
    let mut out_block = String::with_capacity(slice.len() + 32);
    let mut changed = false;
    let mut new_s = s;
    let mut new_e = e;
    let mut line_start_abs = ls;

    for (idx, line) in slice.split('\n').enumerate() {
        if idx > 0 {
            out_block.push('\n');
        }
        let new_line_start = ls + out_block.len();
        let delta: isize = if outdent {
            let remove = if line.starts_with('\t') {
                1
            } else {
                line.bytes()
                    .take(tab_spaces)
                    .take_while(|&b| b == b' ')
                    .count()
            };
            if remove > 0 {
                changed = true;
            }
            out_block.push_str(&line[remove..]);
            -(remove as isize)
        } else if line.is_empty() && slice.contains('\n') {
            0
        } else {
            changed = true;
            out_block.push_str(indent);
            out_block.push_str(line);
            indent.len() as isize
        };

        let line_end_abs = line_start_abs + line.len();
        if delta != 0 {
            if idx == 0 && (s > line_start_abs || s == e) {
                new_s = (new_s as isize + delta).max(new_line_start as isize) as usize;
            }
            if e > line_start_abs || (e == line_start_abs && s == e) {
                new_e = (new_e as isize + delta).max(new_line_start as isize) as usize;
            }
        }
        line_start_abs = line_end_abs + 1;
    }

    if !changed {
        return None;
    }
    let out = splice_range(text, ls, le, &out_block);
    let max = out.len();
    let ns = new_s.min(max);
    let ne = new_e.max(ns).min(max);
    Some((out, ns, ne))
}

/// Selects the current logical line (including its trailing `\n` when present).
/// Repeated calls extend the selection through subsequent logical lines.
pub fn select_expand_line(text: &str, start: usize, end: usize) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }
    let s = start.min(text.len());
    let e = end.max(s).min(text.len());
    let ls = text[..s].rfind('\n').map_or(0, |idx| idx + 1);
    if s == e {
        let le = text[s..].find('\n').map_or(text.len(), |rel| s + rel + 1);
        return (ls, le);
    }
    if s == ls && e > ls && text.as_bytes()[e - 1] == b'\n' {
        if e >= text.len() {
            return (ls, text.len());
        }
        let next_e = text[e..].find('\n').map_or(text.len(), |rel| e + rel + 1);
        return (ls, next_e);
    }
    let new_end = if e > s && text.as_bytes()[e - 1] == b'\n' {
        e
    } else {
        text[e..].find('\n').map_or(text.len(), |rel| e + rel + 1)
    };
    (ls, new_end)
}

/// Natural order comparison: numeric runs compare by value (`item2` < `item10`),
/// non-digits compare case-insensitively with exact tie-breaking.
fn cmp_natural(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut ai = 0;
    let mut bi = 0;
    let mut leading_zero_tie = Ordering::Equal;

    while ai < ab.len() && bi < bb.len() {
        if ab[ai].is_ascii_digit() && bb[bi].is_ascii_digit() {
            let a_start = ai;
            while ai < ab.len() && ab[ai].is_ascii_digit() {
                ai += 1;
            }
            let b_start = bi;
            while bi < bb.len() && bb[bi].is_ascii_digit() {
                bi += 1;
            }
            let a_run = &ab[a_start..ai];
            let b_run = &bb[b_start..bi];
            let a_trim = a_run
                .iter()
                .position(|&c| c != b'0')
                .map_or(&a_run[a_run.len() - 1..], |p| &a_run[p..]);
            let b_trim = b_run
                .iter()
                .position(|&c| c != b'0')
                .map_or(&b_run[b_run.len() - 1..], |p| &b_run[p..]);
            match a_trim
                .len()
                .cmp(&b_trim.len())
                .then_with(|| a_trim.cmp(b_trim))
            {
                Ordering::Equal => {
                    if leading_zero_tie == Ordering::Equal {
                        leading_zero_tie = a_run.len().cmp(&b_run.len());
                    }
                }
                non_eq => return non_eq,
            }
        } else {
            let ac = a[ai..].chars().next().unwrap();
            let bc = b[bi..].chars().next().unwrap();
            let ord = ac.to_ascii_lowercase().cmp(&bc.to_ascii_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
            ai += ac.len_utf8();
            bi += bc.len_utf8();
        }
    }
    (ab.len() - ai)
        .cmp(&(bb.len() - bi))
        .then(leading_zero_tie)
        .then_with(|| a.cmp(b))
}

fn target_line_block(text: &str, start: usize, end: usize) -> (usize, usize) {
    let s = start.min(text.len());
    let e = end.max(s).min(text.len());
    let has_multiline_sel = s < e && text[s..e].contains('\n');
    if has_multiline_sel {
        line_bounds(text, s, e)
    } else {
        let trimmed_end = text.strip_suffix('\n').map_or(text.len(), str::len);
        (0, trimmed_end)
    }
}

/// Sorts lines in natural order (`item2` before `item10`).
pub fn sort_lines_natural(
    text: &str,
    start: usize,
    end: usize,
    descending: bool,
) -> (String, usize, usize) {
    map_line_block(text, start, end, |lines| {
        lines.sort_by(|a, b| {
            let ord = cmp_natural(a, b);
            if descending { ord.reverse() } else { ord }
        });
    })
}

/// Reverses line order in the selected range (or whole document), preserving final newline state.
pub fn reverse_lines(text: &str, start: usize, end: usize) -> (String, usize, usize) {
    map_line_block(text, start, end, |lines| lines.reverse())
}

/// Removes zero-length lines in the selected range (or whole document), preserving whitespace-only lines.
/// Returns `(new_text, removed_count, new_sel_start, new_sel_end)`.
pub fn remove_empty_lines(text: &str, start: usize, end: usize) -> (String, usize, usize, usize) {
    if text.is_empty() {
        return (String::new(), 0, 0, 0);
    }
    let (ls, le) = target_line_block(text, start, end);
    let mut kept = Vec::new();
    let mut removed = 0usize;
    for line in text[ls..le].split('\n') {
        if line.is_empty() {
            removed += 1;
        } else {
            kept.push(line);
        }
    }
    let joined = kept.join("\n");
    let drop_sep = joined.is_empty() && ls == 0 && text[le..].starts_with('\n');
    let out = splice_range(text, ls, le + usize::from(drop_sep), &joined);
    (out, removed, ls, ls + joined.len())
}

/// Transforms selection (or current line if empty) to UPPERCASE or lowercase.
pub fn transform_case(text: &str, start: usize, end: usize, upper: bool) -> (String, usize, usize) {
    let s = start.min(text.len());
    let e = end.max(s).min(text.len());
    let (target_s, target_e) = if s < e {
        (s, e)
    } else {
        line_bounds(text, s, s)
    };
    let converted = if upper {
        text[target_s..target_e].to_uppercase()
    } else {
        text[target_s..target_e].to_lowercase()
    };
    let new_end = target_s + converted.len();
    (
        splice_range(text, target_s, target_e, &converted),
        target_s,
        new_end,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_toggle_handles_mixed_width_indentation() {
        let text = " a\n\u{a0}b\n\u{3000} c";
        let (commented, s, e) = toggle_comment(text, 0, text.len(), Language::Rust).unwrap();
        assert_eq!(commented, " // a\n// \u{a0}b\n// \u{3000} c");
        let (restored, ..) = toggle_comment(&commented, s, e, Language::Rust).unwrap();
        assert_eq!(restored, text);
    }

    #[test]
    fn duplicate_and_move_lines() {
        let doc = "alpha\nbeta\ngamma";
        let (dup, s, e) = duplicate_line_or_selection(doc, 8, 8);
        assert_eq!(dup, "alpha\nbeta\nbeta\ngamma");
        assert_eq!((s, e), (13, 13));

        let (up, us, ue) = move_lines(doc, 6, 10, true).unwrap();
        assert_eq!(up, "beta\nalpha\ngamma");
        assert_eq!(&up[us..ue], "beta");

        let (down, ds, de) = move_lines(doc, 6, 10, false).unwrap();
        assert_eq!(down, "alpha\ngamma\nbeta");
        assert_eq!(&down[ds..de], "beta");
        assert!(move_lines(doc, 0, 2, true).is_none());
    }

    #[test]
    fn bl141_move_lines_clamps_trailing_newline_utf8_and_overflow_bounds() {
        // Selecting "beta\n" (including the delimiter) and moving down to the last line
        // must clamp the end offset to out.len() instead of returning out.len() + 1.
        let doc = "alpha\nbeta\ngamma";
        let (down, ds, de) = move_lines(doc, 6, 11, false).unwrap();
        assert_eq!(down, "alpha\ngamma\nbeta");
        assert_eq!((ds, de), (12, down.len()));
        assert_eq!(&down[ds..de], "beta");

        // Mid-UTF-8 byte offsets clamp safely to char boundaries.
        let utf8 = "é\n😀\nz";
        let (moved_up, us, ue) = move_lines(utf8, 4, 6, true).unwrap();
        assert_eq!(moved_up, "😀\né\nz");
        assert!(moved_up.is_char_boundary(us));
        assert!(moved_up.is_char_boundary(ue));

        // Huge bounds and empty documents stay safe.
        assert!(move_lines("", 0, usize::MAX, true).is_none());
        assert!(move_lines("", 0, usize::MAX, false).is_none());
        assert!(move_lines(doc, 6, usize::MAX, false).is_none());
        let (up, us, ue) = move_lines(doc, 6, usize::MAX, true).unwrap();
        assert_eq!(up, "beta\ngamma\nalpha");
        assert_eq!((us, ue), (0, 10));
    }

    #[test]
    fn toggle_comments_for_line_and_block_languages() {
        let rs = "  let a = 1;\n  let b = 2;";
        let (commented, s, e) = toggle_comment(rs, 0, rs.len(), Language::Rust).unwrap();
        assert_eq!(commented, "  // let a = 1;\n  // let b = 2;");
        let (uncommented, _, _) = toggle_comment(&commented, s, e, Language::Rust).unwrap();
        assert_eq!(uncommented, rs);

        let xml = "  <item>1</item>";
        let (c_xml, xs, xe) = toggle_comment(xml, 0, xml.len(), Language::Xml).unwrap();
        assert_eq!(c_xml, "  <!-- <item>1</item> -->");
        let (u_xml, _, _) = toggle_comment(&c_xml, xs, xe, Language::Xml).unwrap();
        assert_eq!(u_xml, xml);
    }

    #[test]
    fn sort_dedup_trim_and_case() {
        let (sorted, _, _) = sort_lines("banana\nApple\ncherry\n", 0, 0, false);
        assert_eq!(sorted, "Apple\nbanana\ncherry\n");

        let (deduped, removed, _, _) = deduplicate_lines("a\nb\na\nc\nb\n", 0, 0);
        assert_eq!(removed, 2);
        assert_eq!(deduped, "a\nb\nc\n");

        let (trimmed, count) = trim_trailing_whitespace("hi   \nworld\t\nok");
        assert_eq!(count, 2);
        assert_eq!(trimmed, "hi\nworld\nok");

        let (upper, _, _) = transform_case("hello world", 0, 5, true);
        assert_eq!(upper, "HELLO world");
    }

    #[test]
    fn triple_click_selects_delimiters_and_falls_back_to_line() {
        // Double quotes, single quotes with apostrophe, backticks, escaped quotes.
        let quotes = r#"say "hello \"world\"" and 'don't stop' or `a b`"#;
        let p_world = quotes.find("world").unwrap();
        let (s, e) = triple_click_range(quotes, p_world, (0, 0));
        assert_eq!(&quotes[s..e], r#"hello \"world\""#);

        let p_stop = quotes.find("stop").unwrap();
        let (s, e) = triple_click_range(quotes, p_stop, (0, 0));
        assert_eq!(&quotes[s..e], "don't stop");

        let p_tick = quotes.find("a b").unwrap();
        let (s, e) = triple_click_range(quotes, p_tick, (0, 0));
        assert_eq!(&quotes[s..e], "a b");

        // Nested brackets: picks innermost, expands if current_sel matches it.
        let nested = "foo(bar[baz])";
        let p_baz = nested.find("baz").unwrap();
        assert_eq!(
            triple_click_range(nested, p_baz, (0, 0)),
            (p_baz, p_baz + 3)
        );
        // Double-click already selected "baz" -> triple-click expands to "bar[baz]".
        let p_bar = nested.find("bar").unwrap();
        let (s, e) = triple_click_range(nested, p_baz, (p_baz, p_baz + 3));
        assert_eq!(&nested[s..e], "bar[baz]");
        assert_eq!(s, p_bar);

        // JSON URL.
        let json = r#"  "url": "https://example.com/a/b","#;
        let p_ex = json.find("example").unwrap();
        let (s, e) = triple_click_range(json, p_ex, (0, 0));
        assert_eq!(&json[s..e], "https://example.com/a/b");

        // XML tag text content vs non-XML comparison.
        let xml = "<g:title>Botanic Garden Bowl</g:title>";
        let p_garden = xml.find("Garden").unwrap();
        let (s, e) = triple_click_range(xml, p_garden, (0, 0));
        assert_eq!(&xml[s..e], "Botanic Garden Bowl");

        let cmp_line = "if a > b && c < d";
        let p_and = cmp_line.find("&&").unwrap();
        let (s, e) = triple_click_range(cmp_line, p_and, (0, 0));
        assert_eq!(&cmp_line[s..e], cmp_line);

        // Single-line angle brackets.
        let generic = "let x: Vec<String> = Vec::new();";
        let p_str = generic.find("String").unwrap();
        let (s, e) = triple_click_range(generic, p_str, (0, 0));
        assert_eq!(&generic[s..e], "String");

        // Multi-line block and Unicode text.
        let block = "{\n  alpha: 😀beta\n}\nplain second line\n";
        let p_beta = block.find("beta").unwrap();
        let (s, e) = triple_click_range(block, p_beta, (0, 0));
        assert_eq!(&block[s..e], "\n  alpha: 😀beta\n");

        // Plain line fallback (excluding trailing '\n').
        let p_plain = block.find("second").unwrap();
        let (s, e) = triple_click_range(block, p_plain, (0, 0));
        assert_eq!(&block[s..e], "plain second line");
    }

    #[test]
    fn bl011_bl012_bl013_line_delete_insert_and_select_expand() {
        // BL-011: Delete current, selected, multi-range, and last line without trailing newline.
        let (out, s, e) = delete_lines("a\nb\nc", 2, 2);
        assert_eq!(out, "a\nc");
        assert_eq!((s, e), (2, 2));

        let (out, s, e) = delete_lines("a\nb\nc", 4, 4);
        assert_eq!(out, "a\nb");
        assert_eq!((s, e), (3, 3));

        let (out, s, e) = delete_lines("only", 1, 2);
        assert_eq!(out, "");
        assert_eq!((s, e), (0, 0));

        // Duplicate cursors on the same line delete that line only once.
        let (out, _, _) = delete_lines_ranges("one\ntwo\nthree", &[(4, 4), (6, 6)]);
        assert_eq!(out, "one\nthree");

        // BL-012: Insert blank line below and above without splitting text.
        let (below, bs, be) = insert_blank_line("hello\nworld", 2, false);
        assert_eq!(below, "hello\n\nworld");
        assert_eq!((bs, be), (6, 6));

        let (above, as_, ae) = insert_blank_line("hello\nworld", 8, true);
        assert_eq!(above, "hello\n\nworld");
        assert_eq!((as_, ae), (6, 6));

        let (above0, a0s, a0e) = insert_blank_line("hello", 3, true);
        assert_eq!(above0, "\nhello");
        assert_eq!((a0s, a0e), (0, 0));

        // BL-013: Select and expand by whole lines.
        let doc = "first\nsecond\nthird";
        let (s1, e1) = select_expand_line(doc, 2, 2);
        assert_eq!(&doc[s1..e1], "first\n");
        let (s2, e2) = select_expand_line(doc, s1, e1);
        assert_eq!(&doc[s2..e2], "first\nsecond\n");
        let (s3, e3) = select_expand_line(doc, s2, e2);
        assert_eq!(&doc[s3..e3], "first\nsecond\nthird");
    }

    #[test]
    fn bl017_bl018_bl019_remove_empty_natural_sort_and_reverse() {
        // BL-017: Removes only zero-length lines, preserving whitespace-only lines.
        let (cleaned, removed, _, _) = remove_empty_lines("a\n\n   \n\t\n\nb\n", 0, 0);
        assert_eq!(removed, 2);
        assert_eq!(cleaned, "a\n   \n\t\nb\n");

        // BL-018: Natural sort places item2 before item10.
        let (nat, _, _) = sort_lines_natural("item10\nitem2\nitem1\nitem20\n", 0, 0, false);
        assert_eq!(nat, "item1\nitem2\nitem10\nitem20\n");
        let (nat_desc, _, _) = sort_lines_natural("item2\nitem10\n", 0, 0, true);
        assert_eq!(nat_desc, "item10\nitem2\n");

        // BL-019: Reverse line order preserving trailing newline state.
        let (rev1, _, _) = reverse_lines("a\nb\nc\n", 0, 0);
        assert_eq!(rev1, "c\nb\na\n");
        let (rev2, _, _) = reverse_lines("a\nb\nc", 0, 0);
        assert_eq!(rev2, "c\nb\na");
    }

    #[test]
    fn bl025_and_bl026_indent_outdent_and_continue_indentation() {
        // BL-025: Indent and outdent selected lines preserving selection
        let doc = "alpha\nbeta\ngamma";
        let (ind, s, e) = indent_lines(doc, 0, 10, "  ", false).unwrap();
        assert_eq!(ind, "  alpha\n  beta\ngamma");
        assert_eq!((s, e), (0, 14));
        let (out, s2, e2) = indent_lines(&ind, s, e, "  ", true).unwrap();
        assert_eq!(out, doc);
        assert_eq!((s2, e2), (0, 10));

        // Tab indent/outdent
        let (tab_ind, ts, te) = indent_lines("a\nb", 0, 3, "\t", false).unwrap();
        assert_eq!(tab_ind, "\ta\n\tb");
        let (tab_out, _, _) = indent_lines(&tab_ind, ts, te, "\t", true).unwrap();
        assert_eq!(tab_out, "a\nb");
        assert!(indent_lines("a\nb", 0, 3, "  ", true).is_none());

        // BL-026: insert_blank_line carries leading spaces/tabs
        let (below, bs, be) = insert_blank_line("    hello\nworld", 6, false);
        assert_eq!(below, "    hello\n    \nworld");
        assert_eq!((bs, be), (14, 14));

        let (above, as_, ae) = insert_blank_line("\t\tfoo", 3, true);
        assert_eq!(above, "\t\t\n\t\tfoo");
        assert_eq!((as_, ae), (2, 2));
    }

    #[test]
    fn bl065_toggle_comment_keeps_a_caret_on_its_text() {
        // '|' is the caret. Each line is commented, then uncommented.
        for (language, line, commented, back) in [
            (Language::Rust, "  a|b", "  // a|b", "  a|b"),
            (Language::Rust, "  |ab", "  // |ab", "  |ab"),
            (Language::Rust, "|  ab", "|  // ab", "|  ab"),
            (Language::Rust, "ab|", "// ab|", "ab|"),
            (Language::Rust, "|", "// |", "|"),
            (Language::Python, "é|x", "# é|x", "é|x"),
            (Language::Css, " a|b", " /* a|b */", " a|b"),
            (Language::Css, "a  |", "/* a| */", "a|"),
            (Language::Css, "a       |", "/* a| */", "a|"),
            (Language::Css, "|", "/* | */", "|"),
            (Language::Html, "<p>|</p>", "<!-- <p>|</p> -->", "<p>|</p>"),
        ] {
            let toggle = |marked: &str| {
                let at = marked.find('|').unwrap();
                let text = format!("x\n{}\ny", marked.replace('|', ""));
                let (mut out, start, end) =
                    toggle_comment(&text, at + 2, at + 2, language).unwrap();
                assert_eq!(start, end);
                out.insert(start, '|');
                out[2..out.len() - 2].to_owned()
            };
            assert_eq!(toggle(line), commented);
            assert_eq!(toggle(commented), back);
        }
        // A caret inside the marker goes to where the marker was.
        let (out, start, end) = toggle_comment("  // ab", 3, 3, Language::Rust).unwrap();
        assert_eq!((out.as_str(), start, end), ("  ab", 2, 2));
        let (out, start, end) = toggle_comment("/* a */", 7, 7, Language::Css).unwrap();
        assert_eq!((out.as_str(), start, end), ("a", 1, 1));
    }

    #[test]
    fn audit_regression_remove_empty_cmp_natural_and_indent() {
        // Leading empty-line selection must not delete the rest of the document.
        let (out, removed, _, _) = remove_empty_lines("\n\nhello\nworld", 0, 2);
        assert_eq!(out, "hello\nworld");
        assert_eq!(removed, 2);

        // cmp_natural must be a strict weak order (transitive across leading-zero pairs).
        let mut items = ["1b", "01a", "01", "1", "01b", "1a"];
        items.sort_by(|a, b| cmp_natural(a, b));
        for i in 0..items.len() {
            for j in i + 1..items.len() {
                assert_eq!(
                    cmp_natural(items[i], items[j]),
                    std::cmp::Ordering::Less,
                    "{} vs {}",
                    items[i],
                    items[j]
                );
                assert_eq!(cmp_natural(items[j], items[i]), std::cmp::Ordering::Greater);
            }
        }

        // Indenting with collapsed caret at col 0 keeps caret collapsed; multi-line outdent clamps post-edit.
        let (indented, s, e) = indent_lines("abc", 0, 0, "  ", false).unwrap();
        assert_eq!((indented.as_str(), s, e), ("  abc", 2, 2));
        let (outdented, s, e) = indent_lines("    aaa\n    bbb", 0, 10, "    ", true).unwrap();
        assert_eq!((outdented.as_str(), s, e), ("aaa\nbbb", 0, 4));
    }
}
