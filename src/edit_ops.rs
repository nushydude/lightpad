use std::collections::HashSet;

use crate::document::Language;

/// Returns `(line_start_byte, line_end_byte)` covering all lines touched by `start..end`.
/// `line_end_byte` excludes the trailing `\n` (if any).
fn line_bounds(text: &str, start: usize, end: usize) -> (usize, usize) {
    let s = start.min(text.len());
    let e = end.max(s).min(text.len());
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
    let mut pos = byte_offset.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    let (mut sel_s, mut sel_e) = (current_sel.0.min(text.len()), current_sel.1.min(text.len()));
    if sel_s > sel_e {
        std::mem::swap(&mut sel_s, &mut sel_e);
    }
    while sel_s > 0 && !text.is_char_boundary(sel_s) {
        sel_s -= 1;
    }
    while sel_e < text.len() && !text.is_char_boundary(sel_e) {
        sel_e += 1;
    }
    let normalized_sel = (sel_s, sel_e);

    let (line_start, line_end) = line_bounds(text, pos, pos);
    let mut candidates: Vec<(usize, usize)> = Vec::new();
    let mut push = |s: usize, e: usize| {
        if s <= pos && pos <= e && s < e {
            candidates.push((s, e));
        }
    };

    // 1. Quotes on the current logical line ("...", '...', `...`).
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

    // 2. Balanced brackets (), [], {} in a +/- 64 KiB window around `pos`.
    const BRACKET_WINDOW: usize = 65_536;
    let mut win_start = pos.saturating_sub(BRACKET_WINDOW);
    while win_start < text.len() && !text.is_char_boundary(win_start) {
        win_start += 1;
    }
    let mut win_end = pos.saturating_add(BRACKET_WINDOW).min(text.len());
    while win_end > 0 && !text.is_char_boundary(win_end) {
        win_end -= 1;
    }
    if win_start < win_end {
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

    // 3. XML/HTML tag inner content (>...</).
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
    if let Some(gt_idx) = back_gt {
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
        if not_self_closing && has_tag_open {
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
    }

    // 4. Single-line angle brackets (<...>).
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

    candidates.sort_by(|a, b| (a.1 - a.0).cmp(&(b.1 - b.0)).then_with(|| b.0.cmp(&a.0)));
    candidates.dedup();

    candidates
        .into_iter()
        .find(|&cand| cand != normalized_sel)
        .unwrap_or((line_start, line_end))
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
    let s = start.min(text.len());
    let e = end.max(s).min(text.len());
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
        Some((out, s.saturating_sub(delta), e.saturating_sub(delta)))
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
        Some((out, s + delta, e + delta))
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

/// Toggles comments on the lines covered by `start..end` for `language`.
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

    let transformed: Vec<String> = match style {
        CommentStyle::Line(prefix) => {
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
                            let split = min_indent.min(l.len());
                            format!("{}{} {}", &l[..split], prefix, &l[split..])
                        }
                    })
                    .collect()
            }
        }
        CommentStyle::Block(open, close) => {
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
    };

    let joined = transformed.join("\n");
    let mut out = String::with_capacity(text.len() + joined.len());
    out.push_str(&text[..ls]);
    out.push_str(&joined);
    out.push_str(&text[le..]);
    let new_end = ls + joined.len();
    Some((out, ls, new_end))
}

/// Sorts lines in the selected range (or whole document if single-line/empty selection).
pub fn sort_lines(
    text: &str,
    start: usize,
    end: usize,
    descending: bool,
) -> (String, usize, usize) {
    let s = start.min(text.len());
    let e = end.max(s).min(text.len());
    let has_multiline_sel = s < e && text[s..e].contains('\n');
    let (ls, le) = if has_multiline_sel {
        line_bounds(text, s, e)
    } else {
        let trimmed_end = text.strip_suffix('\n').map_or(text.len(), str::len);
        (0, trimmed_end)
    };
    let mut lines: Vec<&str> = text[ls..le].split('\n').collect();
    lines.sort_by(|a, b| {
        let ord = a
            .to_ascii_lowercase()
            .cmp(&b.to_ascii_lowercase())
            .then_with(|| a.cmp(b));
        if descending { ord.reverse() } else { ord }
    });
    let joined = lines.join("\n");
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..ls]);
    out.push_str(&joined);
    out.push_str(&text[le..]);
    (out, ls, ls + joined.len())
}

/// Removes duplicate lines in the selected range (or whole document), preserving first-seen order.
/// Returns `(new_text, removed_count, new_sel_start, new_sel_end)`.
pub fn deduplicate_lines(text: &str, start: usize, end: usize) -> (String, usize, usize, usize) {
    let s = start.min(text.len());
    let e = end.max(s).min(text.len());
    let has_multiline_sel = s < e && text[s..e].contains('\n');
    let (ls, le) = if has_multiline_sel {
        line_bounds(text, s, e)
    } else {
        let trimmed_end = text.strip_suffix('\n').map_or(text.len(), str::len);
        (0, trimmed_end)
    };
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    let mut removed = 0usize;
    for line in text[ls..le].split('\n') {
        if seen.insert(line) {
            kept.push(line);
        } else {
            removed += 1;
        }
    }
    let joined = kept.join("\n");
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..ls]);
    out.push_str(&joined);
    out.push_str(&text[le..]);
    (out, removed, ls, ls + joined.len())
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
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..target_s]);
    out.push_str(&converted);
    out.push_str(&text[target_e..]);
    (out, target_s, target_s + converted.len())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
