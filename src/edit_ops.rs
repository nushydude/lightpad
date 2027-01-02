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

/// Returns the byte span to transform: the selection when non-empty, otherwise the whole buffer.
pub fn transform_target_range(text: &str, start: usize, end: usize) -> (usize, usize) {
    let s = crate::search::floor_char_boundary(text, start);
    let e = crate::search::floor_char_boundary(text, end).max(s);
    if s < e { (s, e) } else { (0, text.len()) }
}

/// Applies `transform` to the selected byte range (or the entire buffer if empty),
/// returning the updated text and selection bounds covering the replacement.
pub fn transform_selection_or_all<E>(
    text: &str,
    start: usize,
    end: usize,
    transform: impl FnOnce(&str) -> Result<String, E>,
) -> Result<(String, usize, usize), E> {
    let (ts, te) = transform_target_range(text, start, end);
    let converted = transform(&text[ts..te])?;
    let new_end = ts + converted.len();
    Ok((splice_range(text, ts, te, &converted), ts, new_end))
}

/// Returns the trimmed selection when non-empty, otherwise the trimmed line at `pos`,
/// falling back to the trimmed whole document if the line is empty.
pub fn peek_target(text: &str, start: usize, end: usize) -> &str {
    let s = crate::search::floor_char_boundary(text, start);
    let e = crate::search::floor_char_boundary(text, end).max(s);
    if s < e {
        return text[s..e].trim();
    }
    let (ls, le) = line_bounds(text, s, s);
    let line = text[ls..le].trim();
    if !line.is_empty() { line } else { text.trim() }
}

/// Strips ANSI/ECMA-48 escape sequences (CSI, OSC, DCS/SOS/PM/APC, nF charset, and 2-byte ESC)
/// while preserving all surrounding UTF-8 text. Returns `(cleaned_text, removed_count)`.
pub fn strip_ansi(text: &str) -> (String, usize) {
    let bytes = text.as_bytes();
    if !bytes.contains(&0x1B) {
        return (text.to_owned(), 0);
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut removed = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] != 0x1B {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let seq_end = ansi_sequence_end(bytes, i);
        if seq_end > i + 1 {
            removed += 1;
            i = seq_end;
        } else {
            // Standalone ESC at EOF or before an unrecognized byte: drop only if trailing? Keep it
            // untouched unless it starts a valid sequence so we never corrupt unexpected data.
            out.push(bytes[i]);
            i += 1;
        }
    }

    // `0x1B` never occurs inside a multi-byte UTF-8 sequence, and only ASCII escape bytes were
    // removed, so `out` is guaranteed valid UTF-8.
    let cleaned = String::from_utf8(out).expect("ANSI stripping preserves UTF-8 boundaries");
    (cleaned, removed)
}

fn ansi_sequence_end(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let Some(&next) = bytes.get(start + 1) else {
        return start + 1;
    };
    match next {
        // CSI: ESC [ params(0x30..=0x3F) intermediates(0x20..=0x2F) final(0x40..=0x7E)
        b'[' => {
            let mut j = start + 2;
            while j < len && (0x30..=0x3F).contains(&bytes[j]) {
                j += 1;
            }
            while j < len && (0x20..=0x2F).contains(&bytes[j]) {
                j += 1;
            }
            if j < len && (0x40..=0x7E).contains(&bytes[j]) {
                j + 1
            } else {
                j
            }
        }
        // OSC / DCS / SOS / PM / APC: terminated by BEL (OSC only) or ST (ESC \),
        // bounded before CR/LF so an unterminated sequence never swallows following lines.
        b']' | b'P' | b'X' | b'^' | b'_' => {
            let allow_bel = next == b']';
            let mut j = start + 2;
            while j < len {
                let b = bytes[j];
                if allow_bel && b == 0x07 {
                    return j + 1;
                }
                if b == 0x1B && bytes.get(j + 1) == Some(&b'\\') {
                    return j + 2;
                }
                if b == b'\n' || b == b'\r' {
                    return j;
                }
                j += 1;
            }
            j
        }
        // nF sequences (e.g., charset designation ESC ( B, ESC ) 0)
        0x20..=0x2F => {
            let mut j = start + 2;
            while j < len && (0x20..=0x2F).contains(&bytes[j]) {
                j += 1;
            }
            if j < len && (0x30..=0x7E).contains(&bytes[j]) {
                j + 1
            } else {
                start + 1
            }
        }
        // Simple 2-byte ESC sequences (Fe 0x40..=0x5F, Fs 0x60..=0x7E, Fp 0x30..=0x3F)
        0x30..=0x7E => start + 2,
        _ => start + 1,
    }
}

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes `bytes` using standard RFC 4648 Base64 with `=` padding.
pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut chunks = bytes.chunks_exact(3);
    for chunk in &mut chunks {
        let n = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | (chunk[2] as u32);
        out.push(B64_STD[((n >> 18) & 0x3F) as usize] as char);
        out.push(B64_STD[((n >> 12) & 0x3F) as usize] as char);
        out.push(B64_STD[((n >> 6) & 0x3F) as usize] as char);
        out.push(B64_STD[(n & 0x3F) as usize] as char);
    }
    match chunks.remainder() {
        [a] => {
            let n = (*a as u32) << 16;
            out.push(B64_STD[((n >> 18) & 0x3F) as usize] as char);
            out.push(B64_STD[((n >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        [a, b] => {
            let n = ((*a as u32) << 16) | ((*b as u32) << 8);
            out.push(B64_STD[((n >> 18) & 0x3F) as usize] as char);
            out.push(B64_STD[((n >> 12) & 0x3F) as usize] as char);
            out.push(B64_STD[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Encodes UTF-8 text as standard RFC 4648 Base64.
pub fn base64_encode_text(text: &str) -> String {
    base64_encode(text.as_bytes())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum B64Alphabet {
    Any,
    Standard,
    UrlSafe,
}

fn decode_b64_bytes(input: &str, mode: B64Alphabet) -> Result<Vec<u8>, String> {
    let mut vals: Vec<u8> = Vec::with_capacity(input.len());
    let mut detected = mode;
    let mut pad_count = 0usize;
    let mut seen_pad = false;

    for (idx, b) in input.bytes().enumerate() {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            continue;
        }
        if b == b'=' {
            seen_pad = true;
            pad_count += 1;
            if pad_count > 2 {
                return Err(format!("Invalid Base64: excessive padding at byte {idx}"));
            }
            continue;
        }
        if seen_pad {
            return Err(format!(
                "Invalid Base64: unexpected data after padding at byte {idx}"
            ));
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'/' => {
                if detected == B64Alphabet::UrlSafe {
                    let ch = b as char;
                    return Err(format!(
                        "Invalid Base64: unexpected standard character '{ch}' in URL-safe input at byte {idx}"
                    ));
                }
                detected = B64Alphabet::Standard;
                if b == b'+' { 62 } else { 63 }
            }
            b'-' | b'_' => {
                if detected == B64Alphabet::Standard {
                    let ch = b as char;
                    return Err(format!(
                        "Invalid Base64: unexpected URL-safe character '{ch}' in standard input at byte {idx}"
                    ));
                }
                detected = B64Alphabet::UrlSafe;
                if b == b'-' { 62 } else { 63 }
            }
            _ => {
                let ch = input[idx..].chars().next().unwrap_or(b as char);
                return Err(format!(
                    "Invalid Base64: unexpected character '{ch}' at byte {idx}"
                ));
            }
        };
        vals.push(val);
    }

    if vals.is_empty() {
        if pad_count > 0 {
            return Err("Invalid Base64: padding without data".into());
        }
        return Ok(Vec::new());
    }
    if pad_count > 0 && (vals.len() + pad_count) % 4 != 0 {
        return Err("Invalid Base64: padded length is not a multiple of 4".into());
    }
    let rem = vals.len() % 4;
    if rem == 1 {
        return Err("Invalid Base64: invalid length (cannot decode a single 6-bit symbol)".into());
    }
    if (rem == 2 && pad_count == 1) || (rem == 3 && pad_count == 2) {
        return Err("Invalid Base64: incorrect padding count".into());
    }

    let mut out = Vec::with_capacity((vals.len() * 3) / 4);
    let mut chunks = vals.chunks_exact(4);
    for c in &mut chunks {
        let n =
            ((c[0] as u32) << 18) | ((c[1] as u32) << 12) | ((c[2] as u32) << 6) | (c[3] as u32);
        out.push(((n >> 16) & 0xFF) as u8);
        out.push(((n >> 8) & 0xFF) as u8);
        out.push((n & 0xFF) as u8);
    }
    match chunks.remainder() {
        [a, b] => {
            if b & 0x0F != 0 {
                return Err("Invalid Base64: non-zero trailing padding bits".into());
            }
            let n = ((*a as u32) << 18) | ((*b as u32) << 12);
            out.push(((n >> 16) & 0xFF) as u8);
        }
        [a, b, c] => {
            if c & 0x03 != 0 {
                return Err("Invalid Base64: non-zero trailing padding bits".into());
            }
            let n = ((*a as u32) << 18) | ((*b as u32) << 12) | ((*c as u32) << 6);
            out.push(((n >> 16) & 0xFF) as u8);
            out.push(((n >> 8) & 0xFF) as u8);
        }
        _ => {}
    }
    Ok(out)
}

/// Decodes standard or URL-safe Base64 (with or without `=` padding; rejects mixed alphabets).
pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    decode_b64_bytes(input, B64Alphabet::Any)
}

/// Decodes standard or URL-safe Base64 and validates that the output is UTF-8 text.
pub fn base64_decode_text(input: &str) -> Result<String, String> {
    let bytes = base64_decode(input)?;
    String::from_utf8(bytes).map_err(|err| {
        format!(
            "Invalid Base64 text: decoded bytes are not valid UTF-8 (byte offset {})",
            err.utf8_error().valid_up_to()
        )
    })
}

/// Decodes strict URL-safe Base64 (RFC 7515 JWT segments; rejects `+` and `/`).
fn base64url_decode(input: &str) -> Result<Vec<u8>, String> {
    decode_b64_bytes(input, B64Alphabet::UrlSafe)
}

const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// Percent-encodes UTF-8 bytes per RFC 3986 (leaving `A-Z a-z 0-9 - . _ ~` unreserved).
pub fn url_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &b in text.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX_UPPER[(b >> 4) as usize] as char);
            out.push(HEX_UPPER[(b & 0x0F) as usize] as char);
        }
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-decodes RFC 3986 sequences strictly (keeps `+` literal) and validates UTF-8.
pub fn url_decode(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return Err(format!(
                    "Invalid URL encoding: incomplete percent sequence at byte {i}"
                ));
            }
            let hi = hex_nibble(bytes[i + 1]);
            let lo = hex_nibble(bytes[i + 2]);
            match (hi, lo) {
                (Some(h), Some(l)) => {
                    out.push((h << 4) | l);
                    i += 3;
                }
                _ => {
                    let bad = String::from_utf8_lossy(&bytes[i..i + 3]);
                    return Err(format!(
                        "Invalid URL encoding: invalid hex escape '{bad}' at byte {i}"
                    ));
                }
            }
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|err| {
        format!(
            "Invalid URL encoding: decoded bytes are not valid UTF-8 (byte offset {})",
            err.utf8_error().valid_up_to()
        )
    })
}

/// Converts JSON to readable, conservatively quoted YAML.
pub fn json_to_yaml(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("JSON → YAML failed: input is empty".into());
    }
    let value: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|err| format!("JSON → YAML failed: {err}"))?;
    let mut out = String::new();
    emit_yaml_value(&value, 0, &mut out);
    Ok(out)
}

fn push_indent(out: &mut String, indent: usize) {
    for _ in 0..indent {
        out.push(' ');
    }
}

fn is_yaml_ambiguous_scalar(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace) {
        return true;
    }
    if matches!(
        s.to_ascii_lowercase().as_str(),
        "true"
            | "false"
            | "yes"
            | "no"
            | "on"
            | "off"
            | "y"
            | "n"
            | "null"
            | "~"
            | ".inf"
            | "+.inf"
            | "-.inf"
            | ".nan"
    ) {
        return true;
    }
    if s.bytes().next().is_some_and(|b| {
        matches!(
            b,
            b'-' | b'?'
                | b':'
                | b','
                | b'['
                | b']'
                | b'{'
                | b'}'
                | b'#'
                | b'&'
                | b'*'
                | b'!'
                | b'|'
                | b'>'
                | b'\''
                | b'"'
                | b'%'
                | b'@'
                | b'`'
        )
    }) {
        return true;
    }
    if s.ends_with(':')
        || s.contains(": ")
        || s.contains(":\t")
        || s.contains(" #")
        || s.contains('\t')
        || s.contains('[')
        || s.contains(']')
        || s.contains('{')
        || s.contains('}')
        || s.contains(',')
    {
        return true;
    }
    if s.chars().any(|c| c.is_control()) {
        return true;
    }
    if s.parse::<f64>().is_ok() {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    let unsigned = lower.strip_prefix(['+', '-']).unwrap_or(&lower);
    unsigned.starts_with("0x") || unsigned.starts_with("0o") || unsigned.starts_with("0b")
}

fn format_yaml_string(s: &str) -> String {
    if !is_yaml_ambiguous_scalar(s) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\0' => out.push_str("\\0"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xFFFF {
                    out.push_str(&format!("\\u{code:04X}"));
                } else {
                    out.push_str(&format!("\\U{code:08X}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn emit_yaml_value(value: &serde_json::Value, indent: usize, out: &mut String) {
    use serde_json::Value;
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => out.push_str(&format_yaml_string(s)),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                    push_indent(out, indent);
                }
                match item {
                    Value::Object(map) if !map.is_empty() => {
                        out.push_str("- ");
                        emit_yaml_map_entries(map, indent + 2, true, out);
                    }
                    Value::Array(nested) if !nested.is_empty() => {
                        out.push_str("-\n");
                        push_indent(out, indent + 2);
                        emit_yaml_value(item, indent + 2, out);
                    }
                    _ => {
                        out.push_str("- ");
                        emit_yaml_value(item, indent + 2, out);
                    }
                }
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            emit_yaml_map_entries(map, indent, false, out);
        }
    }
}

fn emit_yaml_map_entries(
    map: &serde_json::Map<String, serde_json::Value>,
    indent: usize,
    first_inline: bool,
    out: &mut String,
) {
    use serde_json::Value;
    for (idx, (k, v)) in map.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
            push_indent(out, indent);
        } else if !first_inline {
            // Caller already positioned cursor at `indent`.
        }
        out.push_str(&format_yaml_string(k));
        match v {
            Value::Object(child) if !child.is_empty() => {
                out.push_str(":\n");
                push_indent(out, indent + 2);
                emit_yaml_value(v, indent + 2, out);
            }
            Value::Array(child) if !child.is_empty() => {
                out.push_str(":\n");
                push_indent(out, indent + 2);
                emit_yaml_value(v, indent + 2, out);
            }
            _ => {
                out.push_str(": ");
                emit_yaml_value(v, indent + 2, out);
            }
        }
    }
}

struct YamlLine<'a> {
    no: usize,
    indent: usize,
    content: &'a str,
}

/// Converts a conservative subset of YAML to pretty-printed JSON.
/// Returns a descriptive error on unsupported YAML features instead of silently corrupting data.
pub fn yaml_to_json(input: &str) -> Result<String, String> {
    let mut lines: Vec<YamlLine<'_>> = Vec::new();
    let mut seen_doc_start = false;
    let mut seen_doc_end = false;

    for (idx, raw) in input.split('\n').enumerate() {
        let no = idx + 1;
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let leading_ws_end = raw.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
        let rest = &raw[leading_ws_end..];
        if rest.is_empty() || rest.starts_with('#') {
            continue;
        }
        if raw[..leading_ws_end].contains('\t') {
            return Err(format!(
                "YAML → JSON failed: tab indentation is not supported (line {no})"
            ));
        }
        let content = strip_yaml_comment(rest, no)?;
        let content = content.trim_end_matches([' ', '\t']);
        if content.is_empty() {
            continue;
        }
        if seen_doc_end {
            return Err(format!(
                "YAML → JSON failed: multiple YAML documents are not supported (line {no})"
            ));
        }
        if leading_ws_end == 0 && (content == "---" || content.starts_with("--- ")) {
            if seen_doc_start || !lines.is_empty() {
                return Err(format!(
                    "YAML → JSON failed: multiple YAML documents are not supported (line {no})"
                ));
            }
            seen_doc_start = true;
            if content.len() > 3 {
                let tail = content[3..].trim_start();
                if !tail.is_empty() {
                    return Err(format!(
                        "YAML → JSON failed: inline document after '---' is not supported (line {no})"
                    ));
                }
            }
            continue;
        }
        if leading_ws_end == 0 && content == "..." {
            seen_doc_end = true;
            continue;
        }
        if leading_ws_end == 0 && content.starts_with("%YAML") {
            return Err(format!(
                "YAML → JSON failed: YAML directives are not supported (line {no})"
            ));
        }
        lines.push(YamlLine {
            no,
            indent: leading_ws_end,
            content,
        });
    }

    if lines.is_empty() {
        return Err("YAML → JSON failed: input is empty".into());
    }

    let mut parser = YamlParser {
        lines: &lines,
        pos: 0,
    };
    let value = parser.parse_block(lines[0].indent, false, 0)?;
    if parser.pos < parser.lines.len() {
        let extra = &parser.lines[parser.pos];
        return Err(format!(
            "YAML → JSON failed: unexpected indentation or trailing content on line {}",
            extra.no
        ));
    }
    serde_json::to_string_pretty(&value).map_err(|err| format!("YAML → JSON failed: {err}"))
}

fn strip_yaml_comment(s: &str, line_no: usize) -> Result<&str, String> {
    let bytes = s.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                if bytes.get(i + 1) == Some(&b'\'') {
                    i += 1;
                } else {
                    in_single = false;
                }
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => {
                    return Ok(&s[..i]);
                }
                _ => {}
            }
        }
        i += 1;
    }
    if in_double || in_single {
        return Err(format!(
            "YAML → JSON failed: unterminated quoted string on line {line_no}"
        ));
    }
    Ok(s)
}

fn reject_unsupported_yaml_value(s: &str, line_no: usize) -> Result<(), String> {
    let t = s.trim_start();
    if t.starts_with('&') {
        return Err(format!(
            "YAML → JSON failed: anchors ('&') are not supported (line {line_no})"
        ));
    }
    if t.starts_with('*') {
        return Err(format!(
            "YAML → JSON failed: aliases ('*') are not supported (line {line_no})"
        ));
    }
    if t.starts_with('!') {
        return Err(format!(
            "YAML → JSON failed: explicit tags ('!') are not supported (line {line_no})"
        ));
    }
    if t.starts_with('|') || t.starts_with('>') {
        let marker = t.chars().next().unwrap_or('|');
        return Err(format!(
            "YAML → JSON failed: block scalars ('{marker}') are not supported (line {line_no})"
        ));
    }
    Ok(())
}

fn is_seq_entry(s: &str) -> bool {
    s == "-" || s.starts_with("- ") || s.starts_with("-\t")
}

/// Splits a YAML mapping line into `(key, value_after_colon)` if it contains a mapping separator.
fn split_yaml_mapping(s: &str, line_no: usize) -> Result<Option<(String, &str)>, String> {
    if s.starts_with('?') && (s.len() == 1 || matches!(s.as_bytes()[1], b' ' | b'\t')) {
        return Err(format!(
            "YAML → JSON failed: explicit complex keys ('?') are not supported (line {line_no})"
        ));
    }
    if s.starts_with('"') || s.starts_with('\'') {
        let (key, rest) = parse_yaml_quoted_prefix(s, line_no)?;
        let rest_trimmed = rest.trim_start_matches([' ', '\t']);
        if let Some(after_colon) = rest_trimmed.strip_prefix(':') {
            if after_colon.is_empty() || after_colon.starts_with([' ', '\t']) {
                return Ok(Some((key, after_colon.trim_start_matches([' ', '\t']))));
            }
        }
        return Ok(None);
    }
    if s.starts_with('[') || s.starts_with('{') {
        return Ok(None);
    }
    let bytes = s.as_bytes();
    let mut bracket_depth = 0usize;
    for i in 0..bytes.len() {
        match bytes[i] {
            b'[' | b'{' => bracket_depth += 1,
            b']' | b'}' => bracket_depth = bracket_depth.saturating_sub(1),
            b':' if bracket_depth == 0 => {
                let is_sep = i + 1 == bytes.len() || matches!(bytes[i + 1], b' ' | b'\t');
                if is_sep {
                    let raw_key = s[..i].trim();
                    if raw_key.starts_with('&')
                        || raw_key.starts_with('*')
                        || raw_key.starts_with('!')
                    {
                        reject_unsupported_yaml_value(raw_key, line_no)?;
                    }
                    if raw_key == "<<" {
                        return Err(format!(
                            "YAML → JSON failed: merge keys ('<<') are not supported (line {line_no})"
                        ));
                    }
                    if raw_key.is_empty() {
                        return Err(format!(
                            "YAML → JSON failed: empty mapping key on line {line_no}"
                        ));
                    }
                    let val = s[i + 1..].trim_start_matches([' ', '\t']);
                    return Ok(Some((raw_key.to_owned(), val)));
                }
            }
            _ => {}
        }
    }
    Ok(None)
}

fn parse_yaml_quoted_prefix(s: &str, line_no: usize) -> Result<(String, &str), String> {
    if let Some(rest) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.char_indices();
        while let Some((idx, ch)) = chars.next() {
            match ch {
                '"' => return Ok((out, &rest[idx + 1..])),
                '\\' => {
                    let (_, esc) = chars.next().ok_or_else(|| {
                        format!("YAML → JSON failed: incomplete escape sequence on line {line_no}")
                    })?;
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        '0' => out.push('\0'),
                        'b' => out.push('\u{08}'),
                        'f' => out.push('\u{0C}'),
                        'a' => out.push('\u{07}'),
                        'v' => out.push('\u{0B}'),
                        'e' => out.push('\u{1B}'),
                        'u' => {
                            let code = parse_hex_escape(&mut chars, 4, line_no)?;
                            let ch = char::from_u32(code).ok_or_else(|| {
                                format!(
                                    "YAML → JSON failed: invalid unicode escape \\u{code:04X} on line {line_no}"
                                )
                            })?;
                            out.push(ch);
                        }
                        'U' => {
                            let code = parse_hex_escape(&mut chars, 8, line_no)?;
                            let ch = char::from_u32(code).ok_or_else(|| {
                                format!(
                                    "YAML → JSON failed: invalid unicode escape \\U{code:08X} on line {line_no}"
                                )
                            })?;
                            out.push(ch);
                        }
                        other => {
                            return Err(format!(
                                "YAML → JSON failed: unsupported escape '\\{other}' on line {line_no}"
                            ));
                        }
                    }
                }
                c => out.push(c),
            }
        }
        Err(format!(
            "YAML → JSON failed: unterminated double-quoted string on line {line_no}"
        ))
    } else if let Some(rest) = s.strip_prefix('\'') {
        let mut out = String::new();
        let mut chars = rest.char_indices().peekable();
        while let Some((idx, ch)) = chars.next() {
            if ch == '\'' {
                if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    return Ok((out, &rest[idx + 1..]));
                }
            } else {
                out.push(ch);
            }
        }
        Err(format!(
            "YAML → JSON failed: unterminated single-quoted string on line {line_no}"
        ))
    } else {
        Err(format!(
            "YAML → JSON failed: expected quoted string on line {line_no}"
        ))
    }
}

fn parse_hex_escape(
    chars: &mut std::str::CharIndices<'_>,
    digits: usize,
    line_no: usize,
) -> Result<u32, String> {
    let mut val = 0u32;
    for _ in 0..digits {
        let (_, ch) = chars.next().ok_or_else(|| {
            format!("YAML → JSON failed: truncated unicode escape on line {line_no}")
        })?;
        let d = ch.to_digit(16).ok_or_else(|| {
            format!("YAML → JSON failed: invalid hex digit '{ch}' in escape on line {line_no}")
        })?;
        val = (val << 4) | d;
    }
    Ok(val)
}

fn parse_yaml_plain_scalar(s: &str, line_no: usize) -> Result<serde_json::Value, String> {
    use serde_json::{Number, Value};
    if s.is_empty() || matches!(s, "null" | "Null" | "NULL" | "~") {
        return Ok(Value::Null);
    }
    if matches!(s, "true" | "True" | "TRUE") {
        return Ok(Value::Bool(true));
    }
    if matches!(s, "false" | "False" | "FALSE") {
        return Ok(Value::Bool(false));
    }
    if matches!(
        s.to_ascii_lowercase().as_str(),
        ".inf" | "+.inf" | "-.inf" | ".nan"
    ) {
        return Err(format!(
            "YAML → JSON failed: '{s}' cannot be represented in JSON (line {line_no})"
        ));
    }
    if s.contains(": ") || s.contains(":\t") {
        return Err(format!(
            "YAML → JSON failed: unquoted ':' inside scalar on line {line_no}"
        ));
    }
    // Avoid silently mangling leading-zero codes such as "01234" or octal/hex literals.
    let unsigned = s.strip_prefix(['+', '-']).unwrap_or(s);
    let is_leading_zero_int = unsigned.len() > 1
        && unsigned.starts_with('0')
        && unsigned.bytes().all(|b| b.is_ascii_digit());
    if !is_leading_zero_int && !unsigned.is_empty() {
        if unsigned.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = s.parse::<i64>() {
                return Ok(Value::Number(Number::from(n)));
            }
            if let Ok(n) = s.parse::<u64>() {
                return Ok(Value::Number(Number::from(n)));
            }
        }
        if let Ok(f) = s.parse::<f64>() {
            if unsigned.bytes().next().is_some_and(|b| b.is_ascii_digit())
                && f.is_finite()
                && !s.contains(['_', 'x', 'X', 'o', 'O', 'b', 'B'])
            {
                if let Some(num) = Number::from_f64(f) {
                    return Ok(Value::Number(num));
                }
            }
        }
    }
    Ok(Value::String(s.to_owned()))
}

fn parse_yaml_scalar_or_flow(
    s: &str,
    line_no: usize,
    depth: usize,
) -> Result<serde_json::Value, String> {
    let t = s.trim();
    reject_unsupported_yaml_value(t, line_no)?;
    if t.starts_with('"') || t.starts_with('\'') {
        let (val, rest) = parse_yaml_quoted_prefix(t, line_no)?;
        if !rest.trim().is_empty() {
            return Err(format!(
                "YAML → JSON failed: unexpected trailing characters after quoted string on line {line_no}"
            ));
        }
        return Ok(serde_json::Value::String(val));
    }
    if t.starts_with('[') || t.starts_with('{') {
        let (val, rest) = parse_yaml_flow(t, line_no, depth)?;
        if !rest.trim().is_empty() {
            return Err(format!(
                "YAML → JSON failed: unexpected trailing content after flow collection on line {line_no}"
            ));
        }
        return Ok(val);
    }
    parse_yaml_plain_scalar(t, line_no)
}

const MAX_YAML_DEPTH: usize = 64;

fn check_yaml_depth(depth: usize, line_no: usize) -> Result<(), String> {
    if depth >= MAX_YAML_DEPTH {
        return Err(format!(
            "YAML → JSON failed: nesting exceeds maximum depth of {MAX_YAML_DEPTH} (line {line_no})"
        ));
    }
    Ok(())
}

fn parse_yaml_flow(
    s: &str,
    line_no: usize,
    depth: usize,
) -> Result<(serde_json::Value, &str), String> {
    use serde_json::{Map, Value};
    check_yaml_depth(depth, line_no)?;
    let t = s.trim_start_matches([' ', '\t']);
    reject_unsupported_yaml_value(t, line_no)?;
    if let Some(mut rest) = t.strip_prefix('[') {
        let mut arr = Vec::new();
        loop {
            rest = rest.trim_start_matches([' ', '\t']);
            if let Some(after) = rest.strip_prefix(']') {
                return Ok((Value::Array(arr), after));
            }
            let (elem, next) = parse_yaml_flow_elem(rest, b']', line_no, depth + 1)?;
            arr.push(elem);
            rest = next.trim_start_matches([' ', '\t']);
            if let Some(after) = rest.strip_prefix(',') {
                rest = after;
                continue;
            }
            if let Some(after) = rest.strip_prefix(']') {
                return Ok((Value::Array(arr), after));
            }
            return Err(format!(
                "YAML → JSON failed: expected ',' or ']' in flow sequence on line {line_no}"
            ));
        }
    }
    if let Some(mut rest) = t.strip_prefix('{') {
        let mut map = Map::new();
        loop {
            rest = rest.trim_start_matches([' ', '\t']);
            if let Some(after) = rest.strip_prefix('}') {
                return Ok((Value::Object(map), after));
            }
            let (key, after_key) = if rest.starts_with('"') || rest.starts_with('\'') {
                parse_yaml_quoted_prefix(rest, line_no)?
            } else {
                let end = rest.find(':').ok_or_else(|| {
                    format!("YAML → JSON failed: expected ':' in flow mapping on line {line_no}")
                })?;
                let k = rest[..end].trim();
                if k.is_empty() {
                    return Err(format!(
                        "YAML → JSON failed: empty key in flow mapping on line {line_no}"
                    ));
                }
                if k == "<<" {
                    return Err(format!(
                        "YAML → JSON failed: merge keys ('<<') are not supported (line {line_no})"
                    ));
                }
                reject_unsupported_yaml_value(k, line_no)?;
                (k.to_owned(), &rest[end..])
            };
            let after_colon = after_key
                .trim_start_matches([' ', '\t'])
                .strip_prefix(':')
                .ok_or_else(|| {
                    format!("YAML → JSON failed: expected ':' after flow key on line {line_no}")
                })?;
            let (val, next) = parse_yaml_flow_elem(after_colon, b'}', line_no, depth + 1)?;
            if map.contains_key(&key) {
                return Err(format!(
                    "YAML → JSON failed: duplicate key '{key}' on line {line_no}"
                ));
            }
            map.insert(key, val);
            rest = next.trim_start_matches([' ', '\t']);
            if let Some(after) = rest.strip_prefix(',') {
                rest = after;
                continue;
            }
            if let Some(after) = rest.strip_prefix('}') {
                return Ok((Value::Object(map), after));
            }
            return Err(format!(
                "YAML → JSON failed: expected ',' or '}}' in flow mapping on line {line_no}"
            ));
        }
    }
    Err(format!(
        "YAML → JSON failed: expected flow collection on line {line_no}"
    ))
}

fn parse_yaml_flow_elem(
    s: &str,
    close: u8,
    line_no: usize,
    depth: usize,
) -> Result<(serde_json::Value, &str), String> {
    let t = s.trim_start_matches([' ', '\t']);
    reject_unsupported_yaml_value(t, line_no)?;
    if t.starts_with('"') || t.starts_with('\'') {
        let (val, rest) = parse_yaml_quoted_prefix(t, line_no)?;
        return Ok((serde_json::Value::String(val), rest));
    }
    if t.starts_with('[') || t.starts_with('{') {
        return parse_yaml_flow(t, line_no, depth);
    }
    let bytes = t.as_bytes();
    let end = bytes
        .iter()
        .position(|&b| b == b',' || b == close)
        .ok_or_else(|| format!("YAML → JSON failed: unclosed flow collection on line {line_no}"))?;
    let scalar = t[..end].trim();
    Ok((parse_yaml_plain_scalar(scalar, line_no)?, &t[end..]))
}

struct YamlParser<'a> {
    lines: &'a [YamlLine<'a>],
    pos: usize,
}

impl<'a> YamlParser<'a> {
    fn parse_block(
        &mut self,
        expected_indent: usize,
        allow_inline_single: bool,
        depth: usize,
    ) -> Result<serde_json::Value, String> {
        let Some(first) = self.lines.get(self.pos) else {
            return Ok(serde_json::Value::Null);
        };
        check_yaml_depth(depth, first.no)?;
        if first.indent != expected_indent {
            return Err(format!(
                "YAML → JSON failed: inconsistent indentation on line {}",
                first.no
            ));
        }
        if is_seq_entry(first.content) {
            return self.parse_sequence(expected_indent, depth);
        }
        if split_yaml_mapping(first.content, first.no)?.is_some() {
            return self.parse_mapping(expected_indent, depth);
        }
        if allow_inline_single || self.pos == 0 {
            let line = first;
            self.pos += 1;
            return parse_yaml_scalar_or_flow(line.content, line.no, depth);
        }
        Err(format!(
            "YAML → JSON failed: unexpected scalar on line {}",
            first.no
        ))
    }

    fn parse_sequence(&mut self, indent: usize, depth: usize) -> Result<serde_json::Value, String> {
        let mut items = Vec::new();
        while let Some(line) = self.lines.get(self.pos) {
            if line.indent < indent {
                break;
            }
            if line.indent > indent {
                return Err(format!(
                    "YAML → JSON failed: inconsistent indentation on line {}",
                    line.no
                ));
            }
            if !is_seq_entry(line.content) {
                break;
            }
            check_yaml_depth(depth, line.no)?;
            let line_no = line.no;
            let raw_after = line.content.strip_prefix('-').unwrap_or("");
            let ws_len = raw_after
                .bytes()
                .take_while(|&b| b == b' ' || b == b'\t')
                .count();
            let after = &raw_after[ws_len..];
            self.pos += 1;

            if after.is_empty() {
                if let Some(next) = self.lines.get(self.pos) {
                    if next.indent > indent {
                        items.push(self.parse_block(next.indent, true, depth + 1)?);
                        continue;
                    }
                }
                items.push(serde_json::Value::Null);
            } else if let Some((k, v)) = split_yaml_mapping(after, line_no)? {
                let item_indent = indent + 1 + ws_len;
                let mut map = serde_json::Map::new();
                let val = self.parse_map_entry_value(item_indent, v, line_no, false, depth + 1)?;
                map.insert(k, val);
                self.parse_mapping_tail(item_indent, &mut map, depth + 1)?;
                items.push(serde_json::Value::Object(map));
            } else {
                reject_unsupported_yaml_value(after, line_no)?;
                items.push(parse_yaml_scalar_or_flow(after, line_no, depth + 1)?);
            }
        }
        Ok(serde_json::Value::Array(items))
    }

    fn parse_mapping(&mut self, indent: usize, depth: usize) -> Result<serde_json::Value, String> {
        let mut map = serde_json::Map::new();
        self.parse_mapping_tail(indent, &mut map, depth)?;
        Ok(serde_json::Value::Object(map))
    }

    fn parse_mapping_tail(
        &mut self,
        indent: usize,
        map: &mut serde_json::Map<String, serde_json::Value>,
        depth: usize,
    ) -> Result<(), String> {
        while let Some(line) = self.lines.get(self.pos) {
            if line.indent < indent {
                break;
            }
            if line.indent > indent {
                return Err(format!(
                    "YAML → JSON failed: inconsistent indentation on line {}",
                    line.no
                ));
            }
            if is_seq_entry(line.content) {
                break;
            }
            let Some((key, raw_val)) = split_yaml_mapping(line.content, line.no)? else {
                return Err(format!(
                    "YAML → JSON failed: expected 'key: value' mapping entry on line {}",
                    line.no
                ));
            };
            let line_no = line.no;
            self.pos += 1;
            if map.contains_key(&key) {
                return Err(format!(
                    "YAML → JSON failed: duplicate key '{key}' on line {line_no}"
                ));
            }
            let val = self.parse_map_entry_value(indent, raw_val, line_no, true, depth)?;
            map.insert(key, val);
        }
        Ok(())
    }

    fn parse_map_entry_value(
        &mut self,
        key_indent: usize,
        raw_val: &str,
        line_no: usize,
        allow_indentless_seq: bool,
        depth: usize,
    ) -> Result<serde_json::Value, String> {
        if raw_val.is_empty() {
            if let Some(next) = self.lines.get(self.pos) {
                if next.indent > key_indent {
                    return self.parse_block(next.indent, true, depth + 1);
                }
                if allow_indentless_seq && next.indent == key_indent && is_seq_entry(next.content) {
                    return self.parse_sequence(key_indent, depth + 1);
                }
            }
            return Ok(serde_json::Value::Null);
        }
        reject_unsupported_yaml_value(raw_val, line_no)?;
        parse_yaml_scalar_or_flow(raw_val, line_no, depth)
    }
}

const MIN_UNIX_SECS: i64 = -62_135_596_800; // 0001-01-01T00:00:00Z
const MAX_UNIX_SECS: i64 = 253_402_300_799; // 9999-12-31T23:59:59Z

fn civil_from_unix_secs(secs: i64) -> (i64, u32, u32, u32, u32, u32, &'static str) {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // 1970-01-01 was a Thursday (index 4 where Sunday = 0).
    const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let weekday = WEEKDAYS[(days + 4).rem_euclid(7) as usize];

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = y + i64::from(month <= 2);
    (year, month, day, hour, minute, second, weekday)
}

fn format_iso_utc(secs: i64, subsec_ns: u32) -> String {
    let (y, m, d, hh, mm, ss, _) = civil_from_unix_secs(secs);
    if subsec_ns == 0 {
        format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
    } else {
        let frac = format!("{subsec_ns:09}");
        let trimmed = frac.trim_end_matches('0');
        format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{trimmed}Z")
    }
}

/// Formats a local timestamp `(local_secs_since_epoch, offset_secs)` as `YYYY-MM-DD HH:MM:SS ±HH:MM`.
pub fn format_local_with_offset(local_secs: i64, subsec_ns: u32, offset_secs: i64) -> String {
    let (y, m, d, hh, mm, ss, _) = civil_from_unix_secs(local_secs);
    let sign = if offset_secs >= 0 { '+' } else { '-' };
    let abs_off = offset_secs.unsigned_abs();
    let off_h = abs_off / 3600;
    let off_m = (abs_off % 3600) / 60;
    if subsec_ns == 0 {
        format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} {sign}{off_h:02}:{off_m:02}")
    } else {
        let frac = format!("{subsec_ns:09}");
        let trimmed = frac.trim_end_matches('0');
        format!(
            "{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}.{trimmed} {sign}{off_h:02}:{off_m:02}"
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EpochUnit {
    Seconds,
    Milliseconds,
    Microseconds,
    Nanoseconds,
}

impl EpochUnit {
    fn label(self) -> &'static str {
        match self {
            Self::Seconds => "Unix seconds",
            Self::Milliseconds => "Unix milliseconds",
            Self::Microseconds => "Unix microseconds",
            Self::Nanoseconds => "Unix nanoseconds",
        }
    }
}

fn parse_unix_timestamp(raw: &str) -> Result<(i64, u32, EpochUnit), String> {
    let cleaned = raw
        .trim()
        .trim_end_matches([',', ';'])
        .trim()
        .trim_matches(['"', '\''])
        .trim();
    if cleaned.is_empty() {
        return Err("Select or place the cursor on a Unix timestamp (s, ms, µs, or ns)".into());
    }
    let normalized = cleaned.replace('_', "");
    let (neg, unsigned) = if let Some(rest) = normalized.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = normalized.strip_prefix('+') {
        (false, rest)
    } else {
        (false, normalized.as_str())
    };
    if unsigned.is_empty() {
        return Err(format!("Not a valid Unix timestamp: \"{cleaned}\""));
    }

    let (int_part, frac_part) = match unsigned.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (unsigned, None),
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("Not a valid Unix timestamp: \"{cleaned}\""));
    }

    if let Some(frac) = frac_part {
        if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return Err(format!("Not a valid Unix timestamp: \"{cleaned}\""));
        }
        let abs_secs = int_part
            .parse::<i128>()
            .map_err(|_| format!("Timestamp out of range: \"{cleaned}\""))?;
        if abs_secs >= 100_000_000_000 {
            return Err(format!(
                "Fractional timestamps are only supported for Unix seconds: \"{cleaned}\""
            ));
        }
        let mut frac_ns: u32 = 0;
        let mut scale = 100_000_000u32;
        for b in frac.bytes().take(9) {
            frac_ns += u32::from(b - b'0') * scale;
            scale /= 10;
        }
        let signed_ns: i128 = if neg {
            -(abs_secs * 1_000_000_000 + i128::from(frac_ns))
        } else {
            abs_secs * 1_000_000_000 + i128::from(frac_ns)
        };
        let total_secs = signed_ns.div_euclid(1_000_000_000);
        let subsec_ns = signed_ns.rem_euclid(1_000_000_000) as u32;
        if !(i128::from(MIN_UNIX_SECS)..=i128::from(MAX_UNIX_SECS)).contains(&total_secs) {
            return Err("Timestamp is out of supported range (years 0001–9999)".into());
        }
        return Ok((total_secs as i64, subsec_ns, EpochUnit::Seconds));
    }

    let abs_val = int_part
        .parse::<i128>()
        .map_err(|_| format!("Timestamp out of range: \"{cleaned}\""))?;
    let unit = if abs_val < 100_000_000_000 {
        EpochUnit::Seconds
    } else if abs_val < 100_000_000_000_000 {
        EpochUnit::Milliseconds
    } else if abs_val < 100_000_000_000_000_000 {
        EpochUnit::Microseconds
    } else {
        EpochUnit::Nanoseconds
    };
    let signed_val = if neg { -abs_val } else { abs_val };
    let signed_ns: i128 = match unit {
        EpochUnit::Seconds => signed_val
            .checked_mul(1_000_000_000)
            .ok_or_else(|| "Timestamp is out of supported range (years 0001–9999)".to_owned())?,
        EpochUnit::Milliseconds => signed_val
            .checked_mul(1_000_000)
            .ok_or_else(|| "Timestamp is out of supported range (years 0001–9999)".to_owned())?,
        EpochUnit::Microseconds => signed_val
            .checked_mul(1_000)
            .ok_or_else(|| "Timestamp is out of supported range (years 0001–9999)".to_owned())?,
        EpochUnit::Nanoseconds => signed_val,
    };
    let total_secs = signed_ns.div_euclid(1_000_000_000);
    let subsec_ns = signed_ns.rem_euclid(1_000_000_000) as u32;
    if !(i128::from(MIN_UNIX_SECS)..=i128::from(MAX_UNIX_SECS)).contains(&total_secs) {
        return Err("Timestamp is out of supported range (years 0001–9999)".into());
    }
    Ok((total_secs as i64, subsec_ns, unit))
}

/// Formats a human-readable summary of a Unix timestamp (seconds, ms, µs, or ns).
/// `format_local` optionally converts `(utc_secs, subsec_ns)` to a local time string.
pub fn peek_timestamp_with_local(
    input: &str,
    format_local: impl FnOnce(i64, u32) -> Option<String>,
) -> Result<String, String> {
    let (secs, subsec_ns, unit) = parse_unix_timestamp(input)?;
    let (y, m, d, hh, mm, ss, weekday) = civil_from_unix_secs(secs);
    let iso = format_iso_utc(secs, subsec_ns);
    let local = format_local(secs, subsec_ns).unwrap_or_else(|| "Unavailable".into());
    let ms = i128::from(secs) * 1000 + i128::from(subsec_ns / 1_000_000);
    let raw_trimmed = input.trim().trim_end_matches([',', ';']).trim();
    Ok(format!(
        "Input: {raw_trimmed} ({})\n\nUTC (ISO-8601): {iso}\nUTC (readable): {weekday}, {y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02} UTC\nLocal:          {local}\n\nUnix seconds:       {secs}\nUnix milliseconds:  {ms}",
        unit.label()
    ))
}

/// Pure UTC timestamp peek helper.
#[cfg(test)]
pub fn peek_timestamp(input: &str) -> Result<String, String> {
    peek_timestamp_with_local(input, |_, _| None)
}

fn format_relative_duration(abs_secs: u64) -> String {
    if abs_secs == 0 {
        return "0s".into();
    }
    let days = abs_secs / 86_400;
    let hours = (abs_secs % 86_400) / 3600;
    let mins = (abs_secs % 3600) / 60;
    let secs = abs_secs % 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

/// Decodes a JWT header and payload (base64url) without verifying the signature,
/// pretty-printing both JSON objects and annotating `iat`, `nbf`, and `exp` claims.
pub fn peek_jwt_with_local(
    input: &str,
    now_secs: i64,
    format_local: impl Fn(i64) -> Option<String>,
) -> Result<String, String> {
    let mut token = input
        .trim()
        .trim_end_matches([',', ';'])
        .trim()
        .trim_matches(['"', '\''])
        .trim();
    if token.len() >= 7 && token[..7].eq_ignore_ascii_case("bearer ") {
        token = token[7..].trim();
    }
    if token.is_empty() {
        return Err("Select or place the cursor on a JWT token (header.payload.signature)".into());
    }
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return Err(format!(
            "Invalid JWT: expected 3 dot-separated segments, found {}",
            parts.len()
        ));
    }
    if parts[0].is_empty() || parts[1].is_empty() {
        return Err("Invalid JWT: header and payload segments must not be empty".into());
    }

    let header_bytes =
        base64url_decode(parts[0]).map_err(|e| format!("Invalid JWT header: {e}"))?;
    let payload_bytes =
        base64url_decode(parts[1]).map_err(|e| format!("Invalid JWT payload: {e}"))?;
    let sig_desc = if parts[2].is_empty() {
        "empty (unsigned token) — NOT verified".to_owned()
    } else {
        let sig_bytes = base64url_decode(parts[2])
            .map_err(|e| format!("Invalid JWT signature segment: {e}"))?;
        format!("{} bytes present — NOT verified", sig_bytes.len())
    };

    let header_str = String::from_utf8(header_bytes)
        .map_err(|_| "Invalid JWT header: decoded bytes are not valid UTF-8".to_owned())?;
    let payload_str = String::from_utf8(payload_bytes)
        .map_err(|_| "Invalid JWT payload: decoded bytes are not valid UTF-8".to_owned())?;

    let header_val: serde_json::Value =
        serde_json::from_str(&header_str).map_err(|e| format!("Invalid JWT header JSON: {e}"))?;
    let payload_val: serde_json::Value =
        serde_json::from_str(&payload_str).map_err(|e| format!("Invalid JWT payload JSON: {e}"))?;

    let header_pretty = serde_json::to_string_pretty(&header_val)
        .map_err(|e| format!("Invalid JWT header JSON: {e}"))?;
    let payload_pretty = serde_json::to_string_pretty(&payload_val)
        .map_err(|e| format!("Invalid JWT payload JSON: {e}"))?;

    let alg = header_val
        .get("alg")
        .and_then(|v| v.as_str())
        .unwrap_or("(unspecified)");

    let mut out = String::new();
    out.push_str("⚠ Signature NOT verified — decoded for inspection only.\n");
    out.push_str(&format!("Algorithm: {alg}\n"));
    out.push_str(&format!("Signature: {sig_desc}\n"));

    if let Some(obj) = payload_val.as_object() {
        let mut claim_lines = Vec::new();
        for claim in ["iat", "nbf", "exp"] {
            if let Some(raw_num) = obj.get(claim).and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
            }) {
                if !(MIN_UNIX_SECS..=MAX_UNIX_SECS).contains(&raw_num) {
                    claim_lines.push(format!("{claim}: {raw_num} (out of displayable range)"));
                    continue;
                }
                let iso = format_iso_utc(raw_num, 0);
                let local_suffix = format_local(raw_num)
                    .map(|l| format!(" | local {l}"))
                    .unwrap_or_default();
                let status = match claim {
                    "exp" => {
                        if now_secs >= raw_num {
                            format!(
                                "EXPIRED ({} ago)",
                                format_relative_duration(now_secs.abs_diff(raw_num))
                            )
                        } else {
                            format!(
                                "valid (expires in {})",
                                format_relative_duration(now_secs.abs_diff(raw_num))
                            )
                        }
                    }
                    "nbf" => {
                        if now_secs >= raw_num {
                            "valid".to_owned()
                        } else {
                            format!(
                                "NOT yet valid (in {})",
                                format_relative_duration(now_secs.abs_diff(raw_num))
                            )
                        }
                    }
                    _ => {
                        if now_secs >= raw_num {
                            format!(
                                "issued {} ago",
                                format_relative_duration(now_secs.abs_diff(raw_num))
                            )
                        } else {
                            format!(
                                "in {} (future)",
                                format_relative_duration(now_secs.abs_diff(raw_num))
                            )
                        }
                    }
                };
                claim_lines.push(format!("{claim}: {iso}{local_suffix} — {status}"));
            }
        }
        if !claim_lines.is_empty() {
            out.push_str("\nTimestamps:\n");
            for line in claim_lines {
                out.push_str("  ");
                out.push_str(&line);
                out.push('\n');
            }
        }
    }

    out.push_str("\nHeader:\n");
    out.push_str(&header_pretty);
    out.push_str("\n\nPayload:\n");
    out.push_str(&payload_pretty);
    Ok(out)
}

/// Pure UTC JWT peek helper.
#[cfg(test)]
pub fn peek_jwt(input: &str, now_secs: i64) -> Result<String, String> {
    peek_jwt_with_local(input, now_secs, |_| None)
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

    #[test]
    fn bl160_strip_ansi_csi_osc_and_simple_sequences() {
        let plain = "hello 😀 world";
        assert_eq!(strip_ansi(plain), (plain.to_owned(), 0));

        let csi = "\x1b[1;38;2;255;0;0mError:\x1b[0m \x1b[32mOK\x1b[m";
        assert_eq!(strip_ansi(csi), ("Error: OK".to_owned(), 4));

        // OSC terminated by BEL and ST (ESC \), plus hyperlink and UTF-8 text.
        let osc =
            "\x1b]0;Window Title\x07café \x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\ 😀";
        assert_eq!(strip_ansi(osc), ("café link 😀".to_owned(), 3));

        // Charset nF sequence + simple 2-byte ESC sequences.
        let misc = "\x1b(B\x1b7saved\x1b8\x1b=end";
        assert_eq!(strip_ansi(misc), ("savedend".to_owned(), 4));

        // Unterminated OSC stops at newline instead of swallowing the rest of the file.
        let unterminated = "\x1b]0;broken title\nkeep this line";
        assert_eq!(strip_ansi(unterminated), ("\nkeep this line".to_owned(), 1));
    }

    #[test]
    fn bl160_base64_round_trip_urlsafe_unpadded_and_errors() {
        for (raw, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("foobar", "Zm9vYmFy"),
            ("hello 😀 world", "aGVsbG8g8J+YgCB3b3JsZA=="),
        ] {
            let encoded = base64_encode_text(raw);
            assert_eq!(encoded, expected);
            assert_eq!(base64_decode_text(&encoded).unwrap(), raw);
        }

        // URL-safe alphabet and unpadded tolerance + whitespace wrapping.
        let bytes = [0xFB, 0xEF, 0xBE, 0xFF];
        let std_enc = base64_encode(&bytes);
        assert_eq!(std_enc, "++++/w==");
        assert_eq!(base64_decode("++++/w==").unwrap(), bytes);
        assert_eq!(base64_decode("----_w==").unwrap(), bytes);
        assert_eq!(base64_decode("----_w").unwrap(), bytes);
        assert_eq!(base64_decode_text("  Zm9v\r\nYg  ").unwrap(), "foob");
        assert_eq!(base64_decode_text("Zg").unwrap(), "f");
        assert_eq!(base64_decode_text("Zm8").unwrap(), "fo");

        // Strict error cases (never panic or silently drop bad bytes).
        assert!(base64_decode("abc$").is_err());
        assert!(base64_decode("a").is_err());
        assert!(base64_decode("a=").is_err());
        assert!(base64_decode("Zg=").is_err());
        assert!(base64_decode("Zg==A").is_err());
        assert!(base64_decode("+-").is_err()); // mixed standard + URL-safe
        assert!(base64_decode("AB").is_err()); // non-zero trailing pad bits
        assert!(base64_decode_text("//8=").is_err()); // valid base64, invalid UTF-8
    }

    #[test]
    fn bl160_url_encode_decode_rfc3986_and_errors() {
        let unreserved = "AZaz09-._~";
        assert_eq!(url_encode(unreserved), unreserved);
        assert_eq!(url_decode(unreserved).unwrap(), unreserved);

        let complex = "hello world+a/b?k=v&emoji=😀 café";
        let enc = url_encode(complex);
        assert_eq!(
            enc,
            "hello%20world%2Ba%2Fb%3Fk%3Dv%26emoji%3D%F0%9F%98%80%20caf%C3%A9"
        );
        assert_eq!(url_decode(&enc).unwrap(), complex);

        // RFC 3986 keeps '+' literal (does not convert to space).
        assert_eq!(url_decode("a+b%20c").unwrap(), "a+b c");
        // Lowercase hex escapes decode cleanly.
        assert_eq!(url_decode("%c3%a9").unwrap(), "é");

        // Invalid sequences and invalid UTF-8 return Err.
        assert!(url_decode("%").is_err());
        assert!(url_decode("%2").is_err());
        assert!(url_decode("%ZZ").is_err());
        assert!(url_decode("%FF").is_err());
        assert!(url_decode("%C3%28").is_err());
    }

    #[test]
    fn bl160_json_yaml_round_trip_nesting_quoting_and_errors() {
        let json = r#"{
  "name": "lightpad",
  "bool_str": "true",
  "num_str": "42",
  "null_str": "null",
  "colon": "a: b",
  "emoji": "🚀",
  "empty_arr": [],
  "empty_obj": {},
  "nested": {
    "items": [
      {"id": 1, "active": true, "note": null},
      {"id": 2, "active": false, "note": "line1\nline2"}
    ],
    "matrix": [[1, 2], [3, 4]]
  }
}"#;
        let yaml = json_to_yaml(json).unwrap();
        assert!(yaml.contains("bool_str: \"true\""));
        assert!(yaml.contains("num_str: \"42\""));
        assert!(yaml.contains("null_str: \"null\""));
        assert!(yaml.contains("colon: \"a: b\""));

        let round_trip = yaml_to_json(&yaml).unwrap();
        let orig_val: serde_json::Value = serde_json::from_str(json).unwrap();
        let rt_val: serde_json::Value = serde_json::from_str(&round_trip).unwrap();
        assert_eq!(orig_val, rt_val);

        // Comments, document markers, flow style, single quotes, and indentless sequences.
        let hand_yaml = "---\n# header comment\ntitle: 'it''s fine'\ntags: [rust, win32]\nmeta: {a: 1, b: \"x: y\"}\nitems:\n- first\n- second\n...\n";
        let converted: serde_json::Value =
            serde_json::from_str(&yaml_to_json(hand_yaml).unwrap()).unwrap();
        assert_eq!(converted["title"], "it's fine");
        assert_eq!(converted["tags"], serde_json::json!(["rust", "win32"]));
        assert_eq!(converted["meta"]["b"], "x: y");
        assert_eq!(converted["items"], serde_json::json!(["first", "second"]));

        // Unsupported / invalid constructs return Err instead of silent corruption.
        assert!(json_to_yaml("").is_err());
        assert!(json_to_yaml("{bad").is_err());
        assert!(yaml_to_json("").is_err());
        assert!(yaml_to_json("a: &anc val").is_err());
        assert!(yaml_to_json("a: *alias").is_err());
        assert!(yaml_to_json("a: !!str 123").is_err());
        assert!(yaml_to_json("<<: *base").is_err());
        assert!(yaml_to_json("text: |\n  hello").is_err());
        assert!(yaml_to_json("text: >\n  hello").is_err());
        assert!(yaml_to_json("a: 1\n\tb: 2").is_err());
        assert!(yaml_to_json("a: 1\na: 2").is_err());
        assert!(yaml_to_json("---\na: 1\n---\nb: 2").is_err());
        assert!(yaml_to_json("x: .inf").is_err());
        assert!(yaml_to_json("x: \"unterminated").is_err());
    }

    #[test]
    fn bl160_peek_timestamp_units_and_errors() {
        let s = peek_timestamp("1700000000").unwrap();
        assert!(s.contains("Unix seconds"));
        assert!(s.contains("2023-11-14T22:13:20Z"));
        assert!(s.contains("Tue, 2023-11-14 22:13:20 UTC"));

        let ms = peek_timestamp("1700000000123").unwrap();
        assert!(ms.contains("Unix milliseconds"));
        assert!(ms.contains("2023-11-14T22:13:20.123Z"));

        let us = peek_timestamp("1700000000123456").unwrap();
        assert!(us.contains("Unix microseconds"));
        assert!(us.contains("2023-11-14T22:13:20.123456Z"));

        let ns = peek_timestamp("1700000000123456789").unwrap();
        assert!(ns.contains("Unix nanoseconds"));
        assert!(ns.contains("2023-11-14T22:13:20.123456789Z"));

        // Pre-1970 negative epoch, float seconds, JSON quote/comma tolerance.
        let neg = peek_timestamp("-86400").unwrap();
        assert!(neg.contains("1969-12-31T00:00:00Z"));
        let frac = peek_timestamp("\"1700000000.5\",").unwrap();
        assert!(frac.contains("2023-11-14T22:13:20.5Z"));
        let zero = peek_timestamp("0").unwrap();
        assert!(zero.contains("1970-01-01T00:00:00Z"));

        // Invalid inputs return Err.
        assert!(peek_timestamp("").is_err());
        assert!(peek_timestamp("not-a-timestamp").is_err());
        assert!(peek_timestamp("1700000000000.5").is_err());
        assert!(peek_timestamp("999999999999999999999999").is_err());
    }

    #[test]
    fn bl160_peek_jwt_decodes_claims_expiry_and_warns_unverified() {
        let b64url = |s: &str| {
            base64_encode_text(s)
                .replace('+', "-")
                .replace('/', "_")
                .trim_end_matches('=')
                .to_owned()
        };
        let header = b64url(r#"{"alg":"HS256","typ":"JWT"}"#);
        let payload =
            b64url(r#"{"sub":"alice","iat":1700000000,"nbf":1700000060,"exp":1700003600}"#);
        let sig = b64url("fake-sig");
        let token = format!("Bearer {header}.{payload}.{sig}");

        // Active token (between nbf and exp).
        let active = peek_jwt(&token, 1_700_000_120).unwrap();
        assert!(active.contains("Signature NOT verified"));
        assert!(active.contains("Algorithm: HS256"));
        assert!(active.contains("NOT verified"));
        assert!(active.contains("iat: 2023-11-14T22:13:20Z"));
        assert!(active.contains("nbf: 2023-11-14T22:14:20Z — valid"));
        assert!(active.contains("exp: 2023-11-14T23:13:20Z — valid (expires in "));
        assert!(active.contains("\"sub\": \"alice\""));

        // Expired token & not-yet-valid token.
        let expired = peek_jwt(&token, 1_700_007_200).unwrap();
        assert!(expired.contains("EXPIRED (1h 0m ago)"));
        let future = peek_jwt(&token, 1_699_999_940).unwrap();
        assert!(future.contains("NOT yet valid"));

        // Unsigned JWT (`alg: none`).
        let none_tok = format!(
            "{}.{}.",
            b64url(r#"{"alg":"none"}"#),
            b64url(r#"{"ok":true}"#)
        );
        let unsigned = peek_jwt(&none_tok, 1_700_000_000).unwrap();
        assert!(unsigned.contains("unsigned token"));
        assert!(unsigned.contains("Signature NOT verified"));

        // Invalid tokens return Err.
        assert!(peek_jwt("", 0).is_err());
        assert!(peek_jwt("not.a.valid.jwt", 0).is_err());
        assert!(peek_jwt("onlytwo.parts", 0).is_err());
        assert!(peek_jwt(&format!("!!.{payload}.sig"), 0).is_err());
        assert!(peek_jwt(&format!("{header}.{}.sig", b64url("{bad-json")), 0).is_err());
    }

    #[test]
    fn bl160_transform_selection_or_all_and_peek_target() {
        let doc = "prefix hello world suffix";
        let (out, ns, ne) =
            transform_selection_or_all(doc, 7, 18, |s| Ok::<_, String>(url_encode(s))).unwrap();
        assert_eq!(out, "prefix hello%20world suffix");
        assert_eq!((ns, ne), (7, 20));

        let (out2, ns2, ne2) =
            transform_selection_or_all("a b", 0, 0, |s| Ok::<_, String>(url_encode(s))).unwrap();
        assert_eq!(out2, "a%20b");
        assert_eq!((ns2, ne2), (0, 5));

        assert_eq!(
            peek_target("line1\n  1700000000  \nline3", 10, 10),
            "1700000000"
        );
        assert_eq!(peek_target("abc 123 def", 4, 7), "123");
    }

    #[test]
    fn bl160_yaml_to_json_rejects_deep_nesting_without_stack_overflow() {
        let deep_flow = format!("{}{}", "[".repeat(500), "]".repeat(500));
        let err = yaml_to_json(&deep_flow).unwrap_err();
        assert!(err.contains("maximum depth"));

        let mut deep_block = String::new();
        for i in 0..500usize {
            deep_block.push_str(&"  ".repeat(i));
            deep_block.push_str(&format!("k{i}:\n"));
        }
        deep_block.push_str(&"  ".repeat(500));
        deep_block.push_str("v: 1\n");
        let err2 = yaml_to_json(&deep_block).unwrap_err();
        assert!(err2.contains("maximum depth"));

        let mut deep_indentless = String::new();
        for i in 0..500usize {
            let pad = "  ".repeat(i);
            deep_indentless.push_str(&format!("{pad}k{i}:\n{pad}- a: 1\n"));
        }
        let err3 = yaml_to_json(&deep_indentless).unwrap_err();
        assert!(err3.contains("maximum depth"));
    }
}
