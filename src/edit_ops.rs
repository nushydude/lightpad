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
}
