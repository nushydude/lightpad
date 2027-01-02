//! Pure fuzzy matching, picker filtering, tab disambiguation, and bounded document
//! outline extraction for Command Palette (`Ctrl+Shift+P`), Quick Tab Switcher (`Ctrl+P`),
//! and Document Outline (`Ctrl+Shift+O`).

use std::collections::HashMap;
use std::path::Path;

use crate::document::Language;
use crate::highlight::{
    scan_block_comment, scan_doubled_quoted, scan_js_template, scan_line_end, scan_literal_quoted,
    scan_nested_block_comment, scan_python_triple_quoted, scan_quoted_ex, scan_rust_attribute,
    scan_rust_char_or_lifetime, scan_rust_raw_or_prefixed_string, scan_toml_triple_quoted,
    scan_yaml_block_header,
};

/// Maximum input bytes scanned when building a document outline (keeps UI instant).
const MAX_OUTLINE_BYTES: usize = 1024 * 1024;
/// Maximum outline items emitted so huge documents stay responsive.
const MAX_OUTLINE_ITEMS: usize = 2_000;
/// Maximum UTF-8 bytes kept in a single outline label.
const MAX_LABEL_BYTES: usize = 80;

/// Case-insensitive subsequence fuzzy scorer.
/// Returns `Some(score)` (higher is better) when all query characters appear in `candidate`
/// in order, or `None` when no match exists.
#[cfg(test)]
fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let q = query.trim();
    if q.is_empty() {
        return Some(0);
    }
    let q_chars: Vec<char> = q.chars().map(|c| c.to_ascii_lowercase()).collect();
    fuzzy_score_chars(&q_chars, candidate.chars())
}

fn fuzzy_score_chars(q_chars: &[char], candidate: impl Iterator<Item = char>) -> Option<i32> {
    if q_chars.is_empty() {
        return Some(0);
    }
    let mut score = 0i32;
    let mut qi = 0usize;
    let mut prev_char: Option<char> = None;
    let mut prev_match: Option<usize> = None;
    let mut ci = 0usize;

    for ch in candidate {
        if qi < q_chars.len() && ch.to_ascii_lowercase() == q_chars[qi] {
            score += 10;
            match prev_char {
                None => score += 15,
                Some(prev) => {
                    if matches!(prev, ' ' | '/' | '\\' | '-' | '_' | ':' | '.')
                        || (prev.is_lowercase() && ch.is_uppercase())
                    {
                        score += 12;
                    }
                }
            }
            if prev_match == Some(ci.saturating_sub(1)) {
                score += 8;
            }
            prev_match = Some(ci);
            qi += 1;
        }
        prev_char = Some(ch);
        ci += 1;
        if qi == q_chars.len() && ci >= q_chars.len() + 40 {
            score -= 40;
            return Some(score);
        }
    }
    if qi == q_chars.len() {
        score -= (ci.saturating_sub(q_chars.len()) as i32).min(40);
        Some(score)
    } else {
        None
    }
}

/// Generic picker row rendered in the native quick-picker listbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickerItem {
    pub id: usize,
    pub title: String,
    pub detail: String,
    pub shortcut: String,
}

impl PickerItem {
    pub fn display_row(&self) -> String {
        let mut row = self.title.clone();
        if !self.detail.is_empty() {
            row.push_str("  —  ");
            row.push_str(&self.detail);
        }
        if !self.shortcut.is_empty() {
            row.push_str("   [");
            row.push_str(&self.shortcut);
            row.push(']');
        }
        row
    }
}

/// Filters and ranks `items` against `query` using fuzzy matching over title + detail.
pub fn filter_picker_items(items: &[PickerItem], query: &str) -> Vec<usize> {
    let q = query.trim();
    if q.is_empty() {
        return (0..items.len()).collect();
    }
    let q_chars: Vec<char> = q.chars().map(|c| c.to_ascii_lowercase()).collect();
    let mut scored: Vec<(i32, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(idx, item)| {
            let title_score = fuzzy_score_chars(&q_chars, item.title.chars()).map(|s| s + 20);
            let combined_score = if item.detail.is_empty() {
                None
            } else {
                fuzzy_score_chars(
                    &q_chars,
                    item.title
                        .chars()
                        .chain(std::iter::once(' '))
                        .chain(item.detail.chars()),
                )
            };
            let best = match (title_score, combined_score) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }?;
            Some((best, idx))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, idx)| idx).collect()
}

/// Input descriptor for an open tab shown in the Quick Tab Switcher (`Ctrl+P`).
#[derive(Clone, Debug)]
pub struct OpenTabEntry<'a> {
    pub label: &'a str,
    pub path: Option<&'a Path>,
    pub dirty: bool,
    pub pinned: bool,
    pub window_label: Option<&'a str>,
}

/// Builds picker items for open tabs, automatically adding parent-folder disambiguation
/// whenever two or more open tabs share the same filename.
pub fn build_tab_picker_items(entries: &[OpenTabEntry<'_>]) -> Vec<PickerItem> {
    let lowered: Vec<String> = entries
        .iter()
        .map(|entry| entry.label.to_ascii_lowercase())
        .collect();
    let mut name_counts: HashMap<&str, usize> = HashMap::with_capacity(entries.len());
    for key in &lowered {
        *name_counts.entry(key.as_str()).or_insert(0) += 1;
    }

    entries
        .iter()
        .zip(&lowered)
        .enumerate()
        .map(|(idx, (entry, key))| {
            let mut title = String::new();
            if entry.pinned {
                title.push_str("📌 ");
            }
            if entry.dirty {
                title.push_str("● ");
            }
            title.push_str(entry.label);

            let dup = name_counts.get(key.as_str()).copied().unwrap_or(0) > 1;
            let mut detail = String::new();
            if let Some(path) = entry.path {
                if dup {
                    detail.push_str(&path.display().to_string());
                } else if let Some(parent) = path.parent() {
                    let p_str = parent.display().to_string();
                    if !p_str.is_empty() {
                        detail.push_str(&p_str);
                    }
                }
            }
            if let Some(win_lbl) = entry.window_label {
                if !detail.is_empty() {
                    detail.push_str(" · ");
                }
                detail.push_str(win_lbl);
            }

            PickerItem {
                id: idx,
                title,
                detail,
                shortcut: String::new(),
            }
        })
        .collect()
}

/// One navigable symbol in a document outline (`Ctrl+Shift+O`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlineEntry {
    pub label: String,
    pub line_1based: usize,
    pub byte_offset: usize,
}

/// Returns `true` when Document Outline (`Ctrl+Shift+O`) has an extractor for `language`.
pub fn supports_outline(language: Language) -> bool {
    matches!(
        language,
        Language::Markdown
            | Language::Json
            | Language::Jsonc
            | Language::Rust
            | Language::JavaScript
            | Language::TypeScript
            | Language::Python
            | Language::Toml
            | Language::Yaml
            | Language::Css
            | Language::Sql
    )
}

/// Extracts a bounded outline for supported languages (Markdown, JSON/JSONC, Rust, JS/TS,
/// Python, TOML, YAML, CSS, and SQL). Returns `(entries, truncated)`.
pub fn extract_outline(language: Language, text: &str) -> (Vec<OutlineEntry>, bool) {
    let slice = if text.len() > MAX_OUTLINE_BYTES {
        &text[..crate::search::floor_char_boundary(text, MAX_OUTLINE_BYTES)]
    } else {
        text
    };
    let size_truncated = slice.len() < text.len();
    let (entries, count_truncated) = match language {
        Language::Markdown => extract_markdown_outline(slice),
        Language::Json | Language::Jsonc => extract_json_outline(slice),
        Language::Rust => extract_rust_outline(slice),
        Language::JavaScript | Language::TypeScript => extract_jsts_outline(slice),
        Language::Python => extract_python_outline(slice),
        Language::Toml => extract_toml_outline(slice),
        Language::Yaml => extract_yaml_outline(slice),
        Language::Css => extract_css_outline(slice),
        Language::Sql => extract_sql_outline(slice),
        _ => (Vec::new(), false),
    };
    (entries, size_truncated || count_truncated)
}

fn count_newlines(bytes: &[u8]) -> usize {
    memchr::memchr_iter(b'\n', bytes).count()
}

fn push_outline(
    out: &mut Vec<OutlineEntry>,
    indent_depth: usize,
    label: &str,
    line_1based: usize,
    byte_offset: usize,
) -> bool {
    if out.len() >= MAX_OUTLINE_ITEMS {
        return true;
    }
    let indent = "  ".repeat(indent_depth.min(8));
    out.push(OutlineEntry {
        label: format!("{indent}{label}"),
        line_1based,
        byte_offset,
    });
    false
}

fn normalize_ws_capped(s: &str, max_bytes: usize) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        let need = usize::from(pending_space) + ch.len_utf8();
        if out.len() + need > max_bytes {
            break;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

fn is_ident_start_byte(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_ident_cont_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn scan_ascii_ident(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() && is_ident_cont_byte(bytes[i]) {
        i += 1;
    }
    i
}

fn count_indent_cols(bytes: &[u8], start: usize, end: usize) -> (usize, usize) {
    let mut i = start;
    let mut cols = 0usize;
    while i < end {
        match bytes[i] {
            b' ' => {
                cols += 1;
                i += 1;
            }
            b'\t' => {
                cols += 4;
                i += 1;
            }
            _ => break,
        }
    }
    (i, cols)
}

fn skip_ws_and_c_comments(
    bytes: &[u8],
    mut i: usize,
    line: &mut usize,
    nested_block: bool,
) -> usize {
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\n' => {
                *line += 1;
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = scan_line_end(bytes, i);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = if nested_block {
                    scan_nested_block_comment(bytes, i)
                } else {
                    scan_block_comment(bytes, i)
                };
                *line += count_newlines(&bytes[i..end]);
                i = end;
            }
            _ => break,
        }
    }
    i
}

fn skip_balanced_delim(bytes: &[u8], start: usize, open: u8, close: u8) -> usize {
    let mut i = start + 1;
    let mut depth = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i = scan_line_end(bytes, i);
        } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = scan_nested_block_comment(bytes, i);
        } else if b == b'"' {
            i = scan_quoted_ex(bytes, i, b'"', true, true);
        } else if b == open {
            depth += 1;
            i += 1;
        } else if b == close {
            depth -= 1;
            i += 1;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    bytes.len()
}

fn extract_markdown_outline(text: &str) -> (Vec<OutlineEntry>, bool) {
    let mut out = Vec::new();
    let mut in_fence = false;
    let mut fence_char = b'`';
    let mut fence_len = 0usize;
    let mut offset = 0usize;

    for (line_idx, raw_line) in text.split('\n').enumerate() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fc = trimmed.as_bytes()[0];
            let fl = trimmed.bytes().take_while(|&b| b == fc).count();
            if !in_fence {
                in_fence = true;
                fence_char = fc;
                fence_len = fl;
            } else if fc == fence_char && fl >= fence_len && trimmed[fl..].trim().is_empty() {
                in_fence = false;
            }
        } else if !in_fence && trimmed.starts_with('#') {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes) {
                let rest = &trimmed[hashes..];
                if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                    let heading = strip_atx_closing_hashes(rest.trim());
                    if !heading.is_empty() {
                        if out.len() >= MAX_OUTLINE_ITEMS {
                            return (out, true);
                        }
                        out.push(OutlineEntry {
                            label: format!("{} {}", "#".repeat(hashes), heading),
                            line_1based: line_idx + 1,
                            byte_offset: offset,
                        });
                    }
                }
            }
        }
        offset += raw_line.len() + 1;
    }
    (out, false)
}

fn strip_atx_closing_hashes(s: &str) -> &str {
    let without = s.trim_end_matches('#');
    if without.len() == s.len() {
        s
    } else if without.is_empty() {
        ""
    } else if without.ends_with([' ', '\t']) {
        without.trim_end()
    } else {
        s
    }
}

/// Bounded streaming JSON/JSONC key-path scanner (no full DOM allocation).
fn extract_json_outline(text: &str) -> (Vec<OutlineEntry>, bool) {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut depth = 0usize;
    // Track whether the current container is an object (`true`) or array (`false`).
    let mut containers: Vec<bool> = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    if bytes[i] == b'\n' {
                        line += 1;
                    }
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'{' => {
                containers.push(true);
                depth += 1;
                i += 1;
            }
            b'[' => {
                containers.push(false);
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                containers.pop();
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'"' => {
                let str_start = i;
                let str_line = line;
                i += 1;
                let mut key = String::new();
                while i < bytes.len() {
                    let mut c = bytes[i];
                    if c == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                        c = bytes[i];
                    } else if c == b'"' {
                        i += 1;
                        break;
                    }
                    if c == b'\n' {
                        line += 1;
                    }
                    // Always step by whole characters so slicing stays on a boundary.
                    let Some(ch) = text[i..].chars().next() else {
                        break;
                    };
                    if key.len() < 80 {
                        key.push(ch);
                    }
                    i += ch.len_utf8();
                }
                // Check if this string is an object property key (followed by ':').
                let mut probe = i;
                while probe < bytes.len() && matches!(bytes[probe], b' ' | b'\t' | b'\r' | b'\n') {
                    probe += 1;
                }
                if containers.last() == Some(&true) && bytes.get(probe) == Some(&b':') {
                    if out.len() >= MAX_OUTLINE_ITEMS {
                        return (out, true);
                    }
                    let indent = "  ".repeat(depth.saturating_sub(1).min(8));
                    out.push(OutlineEntry {
                        label: format!("{indent}{key}"),
                        line_1based: str_line,
                        byte_offset: str_start,
                    });
                }
            }
            _ => i += 1,
        }
    }
    (out, false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RustScope {
    Mod,
    Impl,
    Trait,
    Fn,
    Other,
}

fn rust_impl_header(text: &str, start: usize) -> String {
    let bytes = text.as_bytes();
    let limit = (start + 256).min(bytes.len());
    let mut i = start;
    let mut out = String::new();
    let mut angle_depth = 0usize;
    let mut paren_depth = 0usize;
    while i < limit {
        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i = scan_line_end(bytes, i);
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = scan_nested_block_comment(bytes, i);
            continue;
        }
        if angle_depth == 0 && paren_depth == 0 && matches!(b, b'{' | b';') {
            break;
        }
        if angle_depth == 0
            && paren_depth == 0
            && b == b'w'
            && bytes[i..].starts_with(b"where")
            && (i == start || !is_ident_cont_byte(bytes[i - 1]))
            && bytes.get(i + 5).is_none_or(|&c| !is_ident_cont_byte(c))
        {
            break;
        }
        if b == b'<' {
            angle_depth += 1;
        } else if b == b'>' {
            angle_depth = angle_depth.saturating_sub(1);
        } else if b == b'(' {
            paren_depth += 1;
        } else if b == b')' {
            paren_depth = paren_depth.saturating_sub(1);
        }
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    normalize_ws_capped(&out, MAX_LABEL_BYTES.saturating_sub(5))
}

fn extract_rust_outline(text: &str) -> (Vec<OutlineEntry>, bool) {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    let mut scopes: Vec<RustScope> = Vec::new();
    let mut pending_scope: Option<RustScope> = None;
    let mut stmt_start = true;
    let mut decl_start: Option<(usize, usize)> = None;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\n' => {
                line += 1;
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = scan_line_end(bytes, i);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = scan_nested_block_comment(bytes, i);
                line += count_newlines(&bytes[i..end]);
                i = end;
            }
            b'#' if bytes[i..].starts_with(b"#[") || bytes[i..].starts_with(b"#![") => {
                let end = scan_rust_attribute(bytes, i);
                line += count_newlines(&bytes[i..end]);
                i = end;
            }
            b'"' => {
                let end = scan_quoted_ex(bytes, i, b'"', true, true);
                line += count_newlines(&bytes[i..end]);
                i = end;
                stmt_start = false;
                decl_start = None;
            }
            b'r' | b'b' | b'c' => {
                if let Some(end) = scan_rust_raw_or_prefixed_string(bytes, i) {
                    line += count_newlines(&bytes[i..end]);
                    i = end;
                    stmt_start = false;
                    decl_start = None;
                    continue;
                }
                if b == b'b' && bytes.get(i + 1) == Some(&b'\'') {
                    if let Some(end) = scan_rust_char_or_lifetime(text, i + 1) {
                        if end >= i + 3 && bytes[end - 1] == b'\'' {
                            i = end;
                            stmt_start = false;
                            decl_start = None;
                            continue;
                        }
                    }
                }
                // Fall through to identifier handling below.
                let end = scan_ascii_ident(bytes, i + 1);
                let word = &text[i..end];
                if paren_depth == 0 && bracket_depth == 0 && stmt_start && word == "const" {
                    let mut p_line = line;
                    let after = skip_ws_and_c_comments(bytes, end, &mut p_line, true);
                    if bytes[after..].starts_with(b"fn")
                        && bytes.get(after + 2).is_none_or(|&c| !is_ident_cont_byte(c))
                    {
                        if decl_start.is_none() {
                            decl_start = Some((i, line));
                        }
                        i = end;
                        continue;
                    }
                    let in_fn = scopes.contains(&RustScope::Fn);
                    if !in_fn && is_ident_start_byte(bytes.get(after).copied().unwrap_or(0)) {
                        let name_end = scan_ascii_ident(bytes, after + 1);
                        let name = &text[after..name_end];
                        let (d_byte, d_line) = decl_start.unwrap_or((i, line));
                        let depth = scopes.iter().filter(|&&s| s != RustScope::Other).count();
                        if push_outline(&mut out, depth, &format!("const {name}"), d_line, d_byte) {
                            return (out, true);
                        }
                        i = name_end;
                        line = p_line;
                        stmt_start = false;
                        decl_start = None;
                        continue;
                    }
                }
                i = end;
                stmt_start = false;
                decl_start = None;
            }
            b'\'' => {
                if let Some(end) = scan_rust_char_or_lifetime(text, i) {
                    i = end;
                } else {
                    i += 1;
                }
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                i += 1;
            }
            b'{' => {
                if paren_depth == 0 && bracket_depth == 0 {
                    scopes.push(pending_scope.take().unwrap_or(RustScope::Other));
                    stmt_start = true;
                    decl_start = None;
                }
                i += 1;
            }
            b'}' => {
                if paren_depth == 0 && bracket_depth == 0 {
                    scopes.pop();
                    pending_scope = None;
                    stmt_start = true;
                    decl_start = None;
                }
                i += 1;
            }
            b';' => {
                if paren_depth == 0 && bracket_depth == 0 {
                    pending_scope = None;
                    stmt_start = true;
                    decl_start = None;
                }
                i += 1;
            }
            _ if is_ident_start_byte(b) => {
                let prev = i.checked_sub(1).and_then(|p| bytes.get(p).copied());
                let word_start = i;
                let word_end = scan_ascii_ident(bytes, i + 1);
                i = word_end;
                if paren_depth != 0 || bracket_depth != 0 || !stmt_start {
                    continue;
                }
                if matches!(prev, Some(b'.' | b'#')) {
                    stmt_start = false;
                    decl_start = None;
                    continue;
                }
                let word = &text[word_start..word_end];
                match word {
                    "pub" => {
                        if decl_start.is_none() {
                            decl_start = Some((word_start, line));
                        }
                        let mut p_line = line;
                        let after = skip_ws_and_c_comments(bytes, i, &mut p_line, true);
                        if bytes.get(after) == Some(&b'(') {
                            let close = skip_balanced_delim(bytes, after, b'(', b')');
                            line = p_line + count_newlines(&bytes[after..close]);
                            i = close;
                        }
                    }
                    "async" | "unsafe" | "default" => {
                        if decl_start.is_none() {
                            decl_start = Some((word_start, line));
                        }
                    }
                    "extern" => {
                        if decl_start.is_none() {
                            decl_start = Some((word_start, line));
                        }
                        let mut p_line = line;
                        let after = skip_ws_and_c_comments(bytes, i, &mut p_line, true);
                        if bytes.get(after) == Some(&b'"') {
                            let s_end = scan_quoted_ex(bytes, after, b'"', true, true);
                            line = p_line + count_newlines(&bytes[after..s_end]);
                            i = s_end;
                        }
                    }
                    "fn" | "struct" | "enum" | "trait" | "mod" | "type" => {
                        let in_fn = scopes.contains(&RustScope::Fn);
                        if word == "type" && in_fn {
                            stmt_start = false;
                            decl_start = None;
                            continue;
                        }
                        let mut p_line = line;
                        let after = skip_ws_and_c_comments(bytes, i, &mut p_line, true);
                        if is_ident_start_byte(bytes.get(after).copied().unwrap_or(0)) {
                            let name_end = scan_ascii_ident(bytes, after + 1);
                            let name = &text[after..name_end];
                            let (d_byte, d_line) = decl_start.unwrap_or((word_start, line));
                            let depth = scopes.iter().filter(|&&s| s != RustScope::Other).count();
                            let label = format!("{word} {name}");
                            if push_outline(&mut out, depth, &label, d_line, d_byte) {
                                return (out, true);
                            }
                            pending_scope = match word {
                                "mod" => Some(RustScope::Mod),
                                "trait" => Some(RustScope::Trait),
                                "fn" => Some(RustScope::Fn),
                                _ => Some(RustScope::Other),
                            };
                            i = name_end;
                            line = p_line;
                        }
                        stmt_start = false;
                        decl_start = None;
                    }
                    "impl" => {
                        let mut p_line = line;
                        let mut after = skip_ws_and_c_comments(bytes, i, &mut p_line, true);
                        if bytes.get(after) == Some(&b'<') {
                            let end_gen = skip_balanced_delim(bytes, after, b'<', b'>');
                            p_line += count_newlines(&bytes[after..end_gen]);
                            after = skip_ws_and_c_comments(bytes, end_gen, &mut p_line, true);
                        }
                        let header = rust_impl_header(text, after);
                        if !header.is_empty() {
                            let (d_byte, d_line) = decl_start.unwrap_or((word_start, line));
                            let depth = scopes.iter().filter(|&&s| s != RustScope::Other).count();
                            let label = format!("impl {header}");
                            if push_outline(&mut out, depth, &label, d_line, d_byte) {
                                return (out, true);
                            }
                            pending_scope = Some(RustScope::Impl);
                        }
                        line = p_line;
                        i = after;
                        stmt_start = false;
                        decl_start = None;
                    }
                    _ => {
                        stmt_start = false;
                        decl_start = None;
                    }
                }
            }
            _ => {
                if paren_depth == 0 && bracket_depth == 0 && !matches!(b, b',' | b':') {
                    stmt_start = false;
                    decl_start = None;
                }
                i += 1;
            }
        }
    }
    (out, false)
}

fn is_js_arrow_const(bytes: &[u8], start: usize) -> bool {
    let limit = (start + 256).min(bytes.len());
    let mut i = start;
    // Skip optional TypeScript type annotation `: Type` before `=`.
    while i < limit && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    let mut paren = 0usize;
    let mut angle = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    if bytes.get(i) == Some(&b':') {
        i += 1;
        while i < limit {
            let b = bytes[i];
            if b == b'"' || b == b'\'' {
                i = scan_quoted_ex(bytes, i, b, false, true).min(limit);
                continue;
            }
            match b {
                b'(' => paren += 1,
                b')' => paren = paren.saturating_sub(1),
                b'<' => angle += 1,
                b'>' => angle = angle.saturating_sub(1),
                b'[' => bracket += 1,
                b']' => bracket = bracket.saturating_sub(1),
                b'{' => brace += 1,
                b'}' => brace = brace.saturating_sub(1),
                b'=' if paren == 0
                    && angle == 0
                    && bracket == 0
                    && brace == 0
                    && bytes.get(i + 1) != Some(&b'>')
                    && bytes.get(i + 1) != Some(&b'=') =>
                {
                    break;
                }
                b';' | b'\n' if paren == 0 && angle == 0 && bracket == 0 && brace == 0 => {
                    return false;
                }
                _ => {}
            }
            i += 1;
        }
    }
    if bytes.get(i) != Some(&b'=') || bytes.get(i + 1) == Some(&b'>') {
        return false;
    }
    i += 1;
    while i < limit && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    // Optional `async`
    if bytes[i..].starts_with(b"async")
        && bytes
            .get(i + 5)
            .is_some_and(|&c| matches!(c, b' ' | b'\t' | b'(' | b'<'))
    {
        i += 5;
        while i < limit && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
    }
    // Must start with `<`, `(`, or single-param ident.
    if !matches!(bytes.get(i), Some(b'<' | b'('))
        && !bytes.get(i).copied().is_some_and(is_ident_start_byte)
    {
        return false;
    }
    paren = 0;
    angle = 0;
    bracket = 0;
    brace = 0;
    let mut saw_param_list = matches!(bytes.get(i), Some(b'(' | b'<'));
    if !saw_param_list {
        i = scan_ascii_ident(bytes, i + 1);
        while i < limit && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        return bytes[i..].starts_with(b"=>");
    }
    while i < limit {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            i = scan_quoted_ex(bytes, i, b, false, true).min(limit);
            continue;
        }
        if b == b'`' {
            i = scan_js_template(bytes, i).min(limit);
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i = scan_line_end(bytes, i).min(limit);
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = scan_block_comment(bytes, i).min(limit);
            continue;
        }
        if b == b'='
            && bytes.get(i + 1) == Some(&b'>')
            && paren == 0
            && angle == 0
            && bracket == 0
            && brace == 0
        {
            return saw_param_list;
        }
        match b {
            b'(' => paren += 1,
            b')' => {
                paren = paren.saturating_sub(1);
                if paren == 0 && angle == 0 && bracket == 0 && brace == 0 {
                    saw_param_list = true;
                }
            }
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => {
                if paren == 0 && angle == 0 && bracket == 0 && brace == 0 {
                    return false;
                }
                brace += 1;
            }
            b'}' => brace = brace.saturating_sub(1),
            b';' | b',' if paren == 0 && angle == 0 && bracket == 0 && brace == 0 => {
                return false;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn extract_jsts_outline(text: &str) -> (Vec<OutlineEntry>, bool) {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut stmt_start = true;
    let mut seen_default = false;
    let mut decl_start: Option<(usize, usize)> = None;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\n' => {
                line += 1;
                i += 1;
                if paren_depth == 0 {
                    stmt_start = true;
                    seen_default = false;
                    decl_start = None;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = scan_line_end(bytes, i);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = scan_block_comment(bytes, i);
                line += count_newlines(&bytes[i..end]);
                i = end;
            }
            b'"' | b'\'' => {
                let end = scan_quoted_ex(bytes, i, b, false, true);
                line += count_newlines(&bytes[i..end]);
                i = end;
                stmt_start = false;
                seen_default = false;
                decl_start = None;
            }
            b'`' => {
                let end = scan_js_template(bytes, i);
                line += count_newlines(&bytes[i..end]);
                i = end;
                stmt_start = false;
                seen_default = false;
                decl_start = None;
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            b'{' => {
                if paren_depth == 0 {
                    brace_depth += 1;
                    stmt_start = true;
                    seen_default = false;
                    decl_start = None;
                }
                i += 1;
            }
            b'}' => {
                if paren_depth == 0 {
                    brace_depth = brace_depth.saturating_sub(1);
                    stmt_start = true;
                    seen_default = false;
                    decl_start = None;
                }
                i += 1;
            }
            b';' => {
                if paren_depth == 0 {
                    stmt_start = true;
                    seen_default = false;
                    decl_start = None;
                }
                i += 1;
            }
            _ if is_ident_start_byte(b) => {
                let prev = i.checked_sub(1).and_then(|p| bytes.get(p).copied());
                let word_start = i;
                let word_end = scan_ascii_ident(bytes, i + 1);
                i = word_end;
                if paren_depth != 0 || !stmt_start {
                    continue;
                }
                if prev == Some(b'.') {
                    stmt_start = false;
                    seen_default = false;
                    decl_start = None;
                    continue;
                }
                let word = &text[word_start..word_end];
                match word {
                    "export" | "async" | "abstract" | "declare" | "public" | "private"
                    | "protected" | "static" | "readonly" | "override" => {
                        if decl_start.is_none() {
                            decl_start = Some((word_start, line));
                        }
                    }
                    "default" => {
                        if decl_start.is_none() {
                            decl_start = Some((word_start, line));
                        }
                        seen_default = true;
                    }
                    "function" => {
                        let mut p_line = line;
                        let mut after = skip_ws_and_c_comments(bytes, i, &mut p_line, false);
                        if bytes.get(after) == Some(&b'*') {
                            after = skip_ws_and_c_comments(bytes, after + 1, &mut p_line, false);
                        }
                        let (d_byte, d_line) = decl_start.unwrap_or((word_start, line));
                        if is_ident_start_byte(bytes.get(after).copied().unwrap_or(0)) {
                            let name_end = scan_ascii_ident(bytes, after + 1);
                            let name = &text[after..name_end];
                            if push_outline(
                                &mut out,
                                brace_depth,
                                &format!("function {name}"),
                                d_line,
                                d_byte,
                            ) {
                                return (out, true);
                            }
                            i = name_end;
                            line = p_line;
                        } else if seen_default
                            && bytes.get(after) == Some(&b'(')
                            && push_outline(
                                &mut out,
                                brace_depth,
                                "function (default)",
                                d_line,
                                d_byte,
                            )
                        {
                            return (out, true);
                        }
                        stmt_start = false;
                        seen_default = false;
                        decl_start = None;
                    }
                    "class" | "interface" | "type" | "enum" => {
                        let mut p_line = line;
                        let after = skip_ws_and_c_comments(bytes, i, &mut p_line, false);
                        let (d_byte, d_line) = decl_start.unwrap_or((word_start, line));
                        if is_ident_start_byte(bytes.get(after).copied().unwrap_or(0)) {
                            let name_end = scan_ascii_ident(bytes, after + 1);
                            let name = &text[after..name_end];
                            if push_outline(
                                &mut out,
                                brace_depth,
                                &format!("{word} {name}"),
                                d_line,
                                d_byte,
                            ) {
                                return (out, true);
                            }
                            i = name_end;
                            line = p_line;
                        } else if word == "class"
                            && seen_default
                            && push_outline(
                                &mut out,
                                brace_depth,
                                "class (default)",
                                d_line,
                                d_byte,
                            )
                        {
                            return (out, true);
                        }
                        stmt_start = false;
                        seen_default = false;
                        decl_start = None;
                    }
                    "const" => {
                        let mut p_line = line;
                        let after = skip_ws_and_c_comments(bytes, i, &mut p_line, false);
                        let (d_byte, d_line) = decl_start.unwrap_or((word_start, line));
                        if bytes[after..].starts_with(b"enum")
                            && bytes.get(after + 4).is_none_or(|&c| !is_ident_cont_byte(c))
                        {
                            let mut e_line = p_line;
                            let e_after =
                                skip_ws_and_c_comments(bytes, after + 4, &mut e_line, false);
                            if is_ident_start_byte(bytes.get(e_after).copied().unwrap_or(0)) {
                                let name_end = scan_ascii_ident(bytes, e_after + 1);
                                let name = &text[e_after..name_end];
                                if push_outline(
                                    &mut out,
                                    brace_depth,
                                    &format!("enum {name}"),
                                    d_line,
                                    d_byte,
                                ) {
                                    return (out, true);
                                }
                                i = name_end;
                                line = e_line;
                            }
                        } else if is_ident_start_byte(bytes.get(after).copied().unwrap_or(0)) {
                            let name_end = scan_ascii_ident(bytes, after + 1);
                            if is_js_arrow_const(bytes, name_end) {
                                let name = &text[after..name_end];
                                if push_outline(
                                    &mut out,
                                    brace_depth,
                                    &format!("const {name}"),
                                    d_line,
                                    d_byte,
                                ) {
                                    return (out, true);
                                }
                            }
                        }
                        stmt_start = false;
                        seen_default = false;
                        decl_start = None;
                    }
                    _ => {
                        stmt_start = false;
                        seen_default = false;
                        decl_start = None;
                    }
                }
            }
            _ => {
                if paren_depth == 0 {
                    stmt_start = false;
                    seen_default = false;
                    decl_start = None;
                }
                i += 1;
            }
        }
    }
    (out, false)
}

fn extract_python_outline(text: &str) -> (Vec<OutlineEntry>, bool) {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut paren_depth = 0usize;
    let mut indent_stack: Vec<usize> = Vec::new();

    while i < bytes.len() {
        let line_end = scan_line_end(bytes, i);
        if paren_depth == 0 {
            let (first, indent) = count_indent_cols(bytes, i, line_end);
            if first < line_end && bytes[first] != b'#' && bytes[first] != b'\r' {
                while indent_stack.last().is_some_and(|&prev| prev >= indent) {
                    indent_stack.pop();
                }
                let slice = &bytes[first..line_end];
                let parsed = if slice.starts_with(b"def")
                    && slice.get(3).is_some_and(|&c| matches!(c, b' ' | b'\t'))
                {
                    let (n_start, _) = count_indent_cols(bytes, first + 3, line_end);
                    is_ident_start_byte(bytes.get(n_start).copied().unwrap_or(0)).then(|| {
                        let n_end = scan_ascii_ident(bytes, n_start + 1);
                        format!("def {}", &text[n_start..n_end])
                    })
                } else if slice.starts_with(b"class")
                    && slice.get(5).is_some_and(|&c| matches!(c, b' ' | b'\t'))
                {
                    let (n_start, _) = count_indent_cols(bytes, first + 5, line_end);
                    is_ident_start_byte(bytes.get(n_start).copied().unwrap_or(0)).then(|| {
                        let n_end = scan_ascii_ident(bytes, n_start + 1);
                        format!("class {}", &text[n_start..n_end])
                    })
                } else if slice.starts_with(b"async")
                    && slice.get(5).is_some_and(|&c| matches!(c, b' ' | b'\t'))
                {
                    let (d_start, _) = count_indent_cols(bytes, first + 5, line_end);
                    if bytes[d_start..line_end].starts_with(b"def")
                        && bytes
                            .get(d_start + 3)
                            .is_some_and(|&c| matches!(c, b' ' | b'\t'))
                    {
                        let (n_start, _) = count_indent_cols(bytes, d_start + 3, line_end);
                        is_ident_start_byte(bytes.get(n_start).copied().unwrap_or(0)).then(|| {
                            let n_end = scan_ascii_ident(bytes, n_start + 1);
                            format!("async def {}", &text[n_start..n_end])
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(label) = parsed {
                    if push_outline(&mut out, indent_stack.len(), &label, line, first) {
                        return (out, true);
                    }
                    indent_stack.push(indent);
                }
            }
        }

        // Scan line contents (and any multi-line triple-quoted strings starting on this line).
        let mut j = i;
        while j < bytes.len() {
            let b = bytes[j];
            if b == b'\n' {
                line += 1;
                i = j + 1;
                break;
            }
            if b == b'#' {
                j = scan_line_end(bytes, j);
                continue;
            }
            if bytes[j..].starts_with(b"\"\"\"") || bytes[j..].starts_with(b"'''") {
                let end = scan_python_triple_quoted(bytes, j, b);
                line += count_newlines(&bytes[j..end]);
                j = end;
                continue;
            }
            if b == b'"' || b == b'\'' {
                let end = scan_quoted_ex(bytes, j, b, false, true);
                line += count_newlines(&bytes[j..end]);
                j = end;
                continue;
            }
            match b {
                b'(' | b'[' | b'{' => paren_depth += 1,
                b')' | b']' | b'}' => paren_depth = paren_depth.saturating_sub(1),
                _ => {}
            }
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
    }
    (out, false)
}

fn parse_toml_header(bytes: &[u8], start: usize, line_end: usize) -> Option<(usize, usize)> {
    let double = bytes.get(start + 1) == Some(&b'[');
    let mut i = start + if double { 2 } else { 1 };
    let mut dots = 0usize;
    let mut closed = false;
    while i < line_end {
        let b = bytes[i];
        if b == b'"' {
            i = scan_quoted_ex(bytes, i, b'"', false, false).min(line_end);
            continue;
        }
        if b == b'\'' {
            i = scan_literal_quoted(bytes, i, b'\'', false).min(line_end);
            continue;
        }
        if b == b'.' {
            dots += 1;
            i += 1;
            continue;
        }
        if b == b']' {
            let end = if double {
                if bytes.get(i + 1) != Some(&b']') {
                    return None;
                }
                i + 2
            } else {
                i + 1
            };
            let mut tail = end;
            while tail < line_end && matches!(bytes[tail], b' ' | b'\t' | b'\r') {
                tail += 1;
            }
            if tail < line_end && bytes[tail] != b'#' {
                return None;
            }
            i = end;
            closed = true;
            break;
        }
        i += 1;
    }
    closed.then_some((i, dots))
}

fn extract_toml_outline(text: &str) -> (Vec<OutlineEntry>, bool) {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut bracket_depth = 0usize;

    while i < bytes.len() {
        let line_end = scan_line_end(bytes, i);
        let (first, _) = count_indent_cols(bytes, i, line_end);
        if bracket_depth == 0 && first < line_end && bytes[first] == b'[' {
            if let Some((hdr_end, dots)) = parse_toml_header(bytes, first, line_end) {
                let label = normalize_ws_capped(&text[first..hdr_end], MAX_LABEL_BYTES);
                if push_outline(&mut out, dots, &label, line, first) {
                    return (out, true);
                }
            }
        }
        let mut j = i;
        while j < bytes.len() {
            let b = bytes[j];
            if b == b'\n' {
                line += 1;
                i = j + 1;
                break;
            }
            if b == b'#' {
                j = scan_line_end(bytes, j);
                continue;
            }
            if bytes[j..].starts_with(b"\"\"\"") || bytes[j..].starts_with(b"'''") {
                let end = scan_toml_triple_quoted(bytes, j, b);
                line += count_newlines(&bytes[j..end]);
                j = end;
                continue;
            }
            if b == b'"' {
                j = scan_quoted_ex(bytes, j, b'"', false, false);
                continue;
            }
            if b == b'\'' {
                j = scan_literal_quoted(bytes, j, b'\'', false);
                continue;
            }
            if b == b'[' {
                bracket_depth += 1;
            } else if b == b']' {
                bracket_depth = bracket_depth.saturating_sub(1);
            }
            j += 1;
        }
        if j >= bytes.len() {
            break;
        }
    }
    (out, false)
}

fn find_yaml_outline_key(bytes: &[u8], start: usize, end: usize) -> Option<(usize, usize)> {
    if start >= end {
        return None;
    }
    let first = bytes[start];
    if matches!(first, b'#' | b'{' | b'[' | b'|' | b'>' | b'&' | b'*' | b'!') {
        return None;
    }
    if first == b'"' {
        let q_end = scan_quoted_ex(bytes, start, b'"', false, false).min(end);
        if q_end == start + 1 || bytes.get(q_end.saturating_sub(1)) != Some(&b'"') {
            return None;
        }
        let mut after = q_end;
        while after < end && matches!(bytes[after], b' ' | b'\t') {
            after += 1;
        }
        if after < end
            && bytes[after] == b':'
            && (after + 1 == end || matches!(bytes[after + 1], b' ' | b'\t' | b'\r'))
        {
            return Some((q_end, after));
        }
        return None;
    }
    if first == b'\'' {
        let q_end = scan_doubled_quoted(bytes, start, b'\'', false).min(end);
        if q_end == start + 1 || bytes.get(q_end.saturating_sub(1)) != Some(&b'\'') {
            return None;
        }
        let mut after = q_end;
        while after < end && matches!(bytes[after], b' ' | b'\t') {
            after += 1;
        }
        if after < end
            && bytes[after] == b':'
            && (after + 1 == end || matches!(bytes[after + 1], b' ' | b'\t' | b'\r'))
        {
            return Some((q_end, after));
        }
        return None;
    }
    let mut i = start;
    while i < end {
        let b = bytes[i];
        if b == b'#' && (i == start || matches!(bytes[i - 1], b' ' | b'\t')) {
            return None;
        }
        if b == b':' && (i + 1 == end || matches!(bytes[i + 1], b' ' | b'\t' | b'\r')) {
            let mut key_end = i;
            while key_end > start && matches!(bytes[key_end - 1], b' ' | b'\t') {
                key_end -= 1;
            }
            return (key_end > start).then_some((key_end, i));
        }
        i += 1;
    }
    None
}

fn extract_yaml_outline(text: &str) -> (Vec<OutlineEntry>, bool) {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut line_start = 0usize;
    let mut line = 1usize;
    let mut block_min_indent: Option<usize> = None;
    let mut indent_stack: Vec<usize> = Vec::new();

    while line_start < bytes.len() {
        let mut line_end = scan_line_end(bytes, line_start);
        let (mut i, indent) = count_indent_cols(bytes, line_start, line_end);
        let is_blank = i == line_end || (i + 1 == line_end && bytes[i] == b'\r');

        if let Some(min_indent) = block_min_indent {
            if is_blank || indent >= min_indent {
                line += 1;
                line_start = (line_end + 1).min(bytes.len());
                continue;
            }
            block_min_indent = None;
        }

        if !is_blank && bytes[i] != b'#' {
            let is_doc_marker = indent == 0
                && line_end - i >= 3
                && (bytes[i..line_end].starts_with(b"---")
                    || bytes[i..line_end].starts_with(b"..."))
                && (i + 3 == line_end || matches!(bytes[i + 3], b' ' | b'\t' | b'\r'));
            if !is_doc_marker {
                let mut key_indent = indent;
                if bytes[i] == b'-' && (i + 1 < line_end && matches!(bytes[i + 1], b' ' | b'\t')) {
                    let (next_i, extra) = count_indent_cols(bytes, i + 1, line_end);
                    i = next_i;
                    key_indent = indent + 1 + extra;
                }
                if let Some((key_end, colon_pos)) = find_yaml_outline_key(bytes, i, line_end) {
                    while indent_stack.last().is_some_and(|&prev| prev >= key_indent) {
                        indent_stack.pop();
                    }
                    let label = normalize_ws_capped(&text[i..key_end], MAX_LABEL_BYTES);
                    if !label.is_empty()
                        && push_outline(&mut out, indent_stack.len(), &label, line, i)
                    {
                        return (out, true);
                    }
                    indent_stack.push(key_indent);

                    let (val_start, _) = count_indent_cols(bytes, colon_pos + 1, line_end);
                    if let Some(explicit) = scan_yaml_block_header(bytes, val_start, line_end) {
                        block_min_indent = Some(if explicit > 0 {
                            key_indent + explicit
                        } else {
                            key_indent + 1
                        });
                    } else if val_start < line_end && matches!(bytes[val_start], b'"' | b'\'') {
                        let q = bytes[val_start];
                        let q_end = if q == b'\'' {
                            scan_doubled_quoted(bytes, val_start, b'\'', true)
                        } else {
                            scan_quoted_ex(bytes, val_start, b'"', true, true)
                        };
                        if q_end > line_end {
                            line += count_newlines(&bytes[line_end..q_end]);
                            line_end = scan_line_end(bytes, q_end);
                        }
                    }
                }
            }
        }
        line += 1;
        line_start = (line_end + 1).min(bytes.len());
    }
    (out, false)
}

fn extract_css_outline(text: &str) -> (Vec<OutlineEntry>, bool) {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut brace_depth = 0usize;
    let mut header = String::new();
    let mut header_start: Option<(usize, usize)> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let end = scan_block_comment(bytes, i);
            line += count_newlines(&bytes[i..end]);
            i = end;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let end = scan_quoted_ex(bytes, i, b, false, true);
            line += count_newlines(&bytes[i..end]);
            if header_start.is_some() && header.len() < MAX_LABEL_BYTES * 2 {
                let s = &text[i..end];
                let take = crate::search::floor_char_boundary(
                    s,
                    (MAX_LABEL_BYTES * 2).saturating_sub(header.len()),
                );
                header.push_str(&s[..take]);
            }
            i = end;
            continue;
        }
        match b {
            b';' => {
                header.clear();
                header_start = None;
                i += 1;
            }
            b'{' => {
                let label = normalize_ws_capped(&header, MAX_LABEL_BYTES);
                if !label.is_empty() {
                    let (h_byte, h_line) = header_start.unwrap_or((i, line));
                    if push_outline(&mut out, brace_depth, &label, h_line, h_byte) {
                        return (out, true);
                    }
                }
                header.clear();
                header_start = None;
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                header.clear();
                header_start = None;
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
            }
            b'\n' => {
                line += 1;
                if header_start.is_some() && header.len() < MAX_LABEL_BYTES * 2 {
                    header.push(' ');
                }
                i += 1;
            }
            _ => {
                let Some(ch) = text[i..].chars().next() else {
                    break;
                };
                if ch.is_whitespace() {
                    if header_start.is_some() && header.len() < MAX_LABEL_BYTES * 2 {
                        header.push(' ');
                    }
                } else {
                    if header_start.is_none() {
                        header_start = Some((i, line));
                    }
                    if header.len() < MAX_LABEL_BYTES * 2 {
                        header.push(ch);
                    }
                }
                i += ch.len_utf8();
            }
        }
    }
    (out, false)
}

fn skip_sql_ws_and_comments(bytes: &[u8], mut i: usize, line: &mut usize) -> usize {
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' => i += 1,
            b'\n' => {
                *line += 1;
                i += 1;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i = scan_line_end(bytes, i);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let end = scan_block_comment(bytes, i);
                *line += count_newlines(&bytes[i..end]);
                i = end;
            }
            _ => break,
        }
    }
    i
}

fn read_sql_ident_segment(text: &str, i: usize, line: &mut usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    if i >= bytes.len() {
        return None;
    }
    match bytes[i] {
        b'"' => {
            let end = scan_doubled_quoted(bytes, i, b'"', true);
            *line += count_newlines(&bytes[i..end]);
            let inner = text[i..end]
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(&text[i..end]);
            Some((inner.replace("\"\"", "\""), end))
        }
        b'`' => {
            let end = scan_doubled_quoted(bytes, i, b'`', false);
            let inner = text[i..end]
                .strip_prefix('`')
                .and_then(|s| s.strip_suffix('`'))
                .unwrap_or(&text[i..end]);
            Some((inner.to_owned(), end))
        }
        b'[' => {
            let end =
                memchr::memchr(b']', &bytes[i + 1..]).map_or(bytes.len(), |rel| i + 1 + rel + 1);
            let inner = text[i..end]
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(&text[i..end]);
            Some((inner.to_owned(), end))
        }
        b if b.is_ascii_alphabetic() || b == b'_' => {
            let mut end = i + 1;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            Some((text[i..end].to_owned(), end))
        }
        _ => None,
    }
}

fn read_sql_qualified_name(text: &str, start: usize, line: &mut usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let (mut name, mut i) = read_sql_ident_segment(text, start, line)?;
    let mut parts = 0usize;
    while parts < 2 {
        let mut p_line = *line;
        let dot = skip_sql_ws_and_comments(bytes, i, &mut p_line);
        if bytes.get(dot) != Some(&b'.') {
            break;
        }
        let next = skip_sql_ws_and_comments(bytes, dot + 1, &mut p_line);
        let Some((seg, seg_end)) = read_sql_ident_segment(text, next, &mut p_line) else {
            break;
        };
        name.push('.');
        name.push_str(&seg);
        *line = p_line;
        i = seg_end;
        parts += 1;
    }
    Some((
        normalize_ws_capped(&name, MAX_LABEL_BYTES.saturating_sub(12)),
        i,
    ))
}

fn read_sql_word(text: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    if start >= bytes.len() || !(bytes[start].is_ascii_alphabetic() || bytes[start] == b'_') {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    Some((&text[start..end], end))
}

fn extract_sql_outline(text: &str) -> (Vec<OutlineEntry>, bool) {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut paren_depth = 0usize;
    // Tracks the paren_depth at which a CTE `, next_cte AS (` continuation is expected.
    let mut cte_comma_depth: Option<usize> = None;

    while i < bytes.len() {
        i = skip_sql_ws_and_comments(bytes, i, &mut line);
        if i >= bytes.len() {
            break;
        }
        let b = bytes[i];
        match b {
            b'\'' | b'"' => {
                let end = scan_doubled_quoted(bytes, i, b, true);
                line += count_newlines(&bytes[i..end]);
                i = end;
            }
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            b',' if cte_comma_depth == Some(paren_depth) => {
                let mut p_line = line;
                let next = skip_sql_ws_and_comments(bytes, i + 1, &mut p_line);
                let cte_line = p_line;
                if let Some((cte_name, cte_byte, next_pos)) = parse_sql_cte(text, next, &mut p_line)
                {
                    if push_outline(&mut out, 0, &format!("CTE {cte_name}"), cte_line, cte_byte) {
                        return (out, true);
                    }
                    line = p_line;
                    i = next_pos;
                } else {
                    cte_comma_depth = None;
                    i += 1;
                }
            }
            b';' => {
                cte_comma_depth = None;
                i += 1;
            }
            _ if b.is_ascii_alphabetic() || b == b'_' => {
                let word_start = i;
                let word_line = line;
                let Some((word, word_end)) = read_sql_word(text, i) else {
                    i += 1;
                    continue;
                };
                i = word_end;

                if word.eq_ignore_ascii_case("CREATE") && paren_depth == 0 {
                    let mut p_line = line;
                    let mut p = skip_sql_ws_and_comments(bytes, i, &mut p_line);
                    let mut kind: Option<&'static str> = None;
                    for _ in 0..8 {
                        let Some((w, w_end)) = read_sql_word(text, p) else {
                            break;
                        };
                        if w.eq_ignore_ascii_case("TABLE") {
                            kind = Some("TABLE");
                            p = w_end;
                            break;
                        } else if w.eq_ignore_ascii_case("VIEW") {
                            kind = Some("VIEW");
                            p = w_end;
                            break;
                        } else if w.eq_ignore_ascii_case("FUNCTION") {
                            kind = Some("FUNCTION");
                            p = w_end;
                            break;
                        } else if w.eq_ignore_ascii_case("PROCEDURE") {
                            kind = Some("PROCEDURE");
                            p = w_end;
                            break;
                        } else if w.eq_ignore_ascii_case("INDEX") {
                            kind = Some("INDEX");
                            p = w_end;
                            break;
                        } else if w.eq_ignore_ascii_case("TRIGGER") {
                            kind = Some("TRIGGER");
                            p = w_end;
                            break;
                        } else if w.eq_ignore_ascii_case("OR")
                            || w.eq_ignore_ascii_case("REPLACE")
                            || w.eq_ignore_ascii_case("TEMP")
                            || w.eq_ignore_ascii_case("TEMPORARY")
                            || w.eq_ignore_ascii_case("UNIQUE")
                            || w.eq_ignore_ascii_case("MATERIALIZED")
                            || w.eq_ignore_ascii_case("GLOBAL")
                            || w.eq_ignore_ascii_case("LOCAL")
                            || w.eq_ignore_ascii_case("VIRTUAL")
                        {
                            p = skip_sql_ws_and_comments(bytes, w_end, &mut p_line);
                        } else {
                            break;
                        }
                    }
                    if let Some(kind_str) = kind {
                        p = skip_sql_ws_and_comments(bytes, p, &mut p_line);
                        // Optional CONCURRENTLY / IF NOT EXISTS
                        for _ in 0..4 {
                            let Some((w, w_end)) = read_sql_word(text, p) else {
                                break;
                            };
                            if w.eq_ignore_ascii_case("CONCURRENTLY")
                                || w.eq_ignore_ascii_case("IF")
                                || w.eq_ignore_ascii_case("NOT")
                                || w.eq_ignore_ascii_case("EXISTS")
                            {
                                p = skip_sql_ws_and_comments(bytes, w_end, &mut p_line);
                            } else {
                                break;
                            }
                        }
                        if let Some((name, name_end)) =
                            read_sql_qualified_name(text, p, &mut p_line)
                        {
                            if push_outline(
                                &mut out,
                                0,
                                &format!("{kind_str} {name}"),
                                word_line,
                                word_start,
                            ) {
                                return (out, true);
                            }
                            line = p_line;
                            i = name_end;
                        }
                    }
                } else if word.eq_ignore_ascii_case("WITH") && paren_depth == 0 {
                    let mut p_line = line;
                    let mut p = skip_sql_ws_and_comments(bytes, i, &mut p_line);
                    if let Some((w, w_end)) = read_sql_word(text, p) {
                        if w.eq_ignore_ascii_case("RECURSIVE") {
                            p = skip_sql_ws_and_comments(bytes, w_end, &mut p_line);
                        }
                    }
                    let cte_line = p_line;
                    if let Some((cte_name, cte_byte, next_pos)) =
                        parse_sql_cte(text, p, &mut p_line)
                    {
                        if push_outline(&mut out, 0, &format!("CTE {cte_name}"), cte_line, cte_byte)
                        {
                            return (out, true);
                        }
                        cte_comma_depth = Some(paren_depth);
                        line = p_line;
                        i = next_pos;
                    }
                } else if cte_comma_depth == Some(paren_depth) {
                    cte_comma_depth = None;
                }
            }
            _ => i += 1,
        }
    }
    (out, false)
}

fn parse_sql_cte(text: &str, start: usize, line: &mut usize) -> Option<(String, usize, usize)> {
    let bytes = text.as_bytes();
    let (name, mut p) = read_sql_ident_segment(text, start, line)?;
    p = skip_sql_ws_and_comments(bytes, p, line);
    // Optional column list: (col1, col2)
    if bytes.get(p) == Some(&b'(') {
        let close = skip_balanced_delim(bytes, p, b'(', b')');
        *line += count_newlines(&bytes[p..close]);
        p = skip_sql_ws_and_comments(bytes, close, line);
    }
    let (as_word, as_end) = read_sql_word(text, p)?;
    if !as_word.eq_ignore_ascii_case("AS") {
        return None;
    }
    p = skip_sql_ws_and_comments(bytes, as_end, line);
    // Optional PostgreSQL NOT MATERIALIZED / MATERIALIZED
    if let Some((m, m_end)) = read_sql_word(text, p) {
        if m.eq_ignore_ascii_case("NOT") {
            p = skip_sql_ws_and_comments(bytes, m_end, line);
            if let Some((m2, m2_end)) = read_sql_word(text, p) {
                if m2.eq_ignore_ascii_case("MATERIALIZED") {
                    p = skip_sql_ws_and_comments(bytes, m2_end, line);
                }
            }
        } else if m.eq_ignore_ascii_case("MATERIALIZED") {
            p = skip_sql_ws_and_comments(bytes, m_end, line);
        }
    }
    if bytes.get(p) != Some(&b'(') {
        return None;
    }
    Some((
        normalize_ws_capped(&name, MAX_LABEL_BYTES.saturating_sub(4)),
        start,
        p,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matching_ranks_prefix_and_word_boundaries_higher() {
        let s1 = fuzzy_score("dl", "Delete Line").unwrap();
        let s2 = fuzzy_score("dl", "Add literal").unwrap();
        assert!(s1 > s2);
        assert!(fuzzy_score("xyz", "Delete Line").is_none());
        assert_eq!(fuzzy_score("", "Anything"), Some(0));
    }

    #[test]
    fn tab_picker_disambiguates_duplicate_filenames() {
        let p1 = Path::new(r"C:\proj\a\index.rs");
        let p2 = Path::new(r"C:\proj\b\index.rs");
        let p3 = Path::new(r"C:\proj\main.rs");
        let items = build_tab_picker_items(&[
            OpenTabEntry {
                label: "index.rs",
                path: Some(p1),
                dirty: true,
                pinned: false,
                window_label: None,
            },
            OpenTabEntry {
                label: "index.rs",
                path: Some(p2),
                dirty: false,
                pinned: true,
                window_label: None,
            },
            OpenTabEntry {
                label: "main.rs",
                path: Some(p3),
                dirty: false,
                pinned: false,
                window_label: None,
            },
        ]);
        assert!(items[0].title.contains("● index.rs"));
        assert!(items[0].detail.contains(r"a\index.rs"));
        assert!(items[1].title.contains("📌 index.rs"));
        assert!(items[1].detail.contains(r"b\index.rs"));
        assert_eq!(items[2].detail, r"C:\proj");
    }

    #[test]
    fn outline_extracts_markdown_headings_and_json_keys_bounded() {
        let md = "# Title\n```\n# Not a heading\n```\n## Section\n### Sub ###\n";
        let (entries, trunc) = extract_outline(Language::Markdown, md);
        assert!(!trunc);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].label, "# Title");
        assert_eq!(entries[0].line_1based, 1);
        assert_eq!(entries[1].label, "## Section");
        assert_eq!(entries[1].line_1based, 5);
        assert_eq!(entries[2].label, "### Sub");
        assert_eq!(entries[2].line_1based, 6);

        let json = "{\n  \"name\": \"lightpad\",\n  \"nested\": {\n    \"port\": 8080\n  }\n}";
        let (j_entries, j_trunc) = extract_outline(Language::Json, json);
        assert!(!j_trunc);
        assert_eq!(j_entries.len(), 3);
        assert_eq!(j_entries[0].label, "name");
        assert_eq!(j_entries[0].line_1based, 2);
        assert_eq!(j_entries[1].label, "nested");
        assert_eq!(j_entries[2].label, "  port");
        assert_eq!(j_entries[2].line_1based, 4);
    }

    #[test]
    fn json_outline_accepts_backslash_before_multibyte_characters() {
        let (entries, _) = extract_outline(Language::Json, "{\"a\\é\": 1, \"b\\\"c\": 2}");
        let labels: Vec<_> = entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["aé", "b\"c"]);

        // Past the label limit the scanner still only stops on character boundaries.
        let long = "\\漢x".repeat(200);
        let (entries, _) = extract_outline(Language::Json, &format!("{{\"{long}\": 1, \"z\": 2}}"));
        assert_eq!(entries.len(), 2);
        assert!(entries[0].label.len() < 100);
        assert_eq!(entries[1].label, "z");
        extract_outline(Language::Json, "{\"a\\");
    }

    #[test]
    fn audit_regression_markdown_outline_csharp_and_fence_info() {
        let md = "## C#\n```md\n```rust\n# Not a heading\n```\n## Real ##\n";
        let (entries, _) = extract_outline(Language::Markdown, md);
        let labels: Vec<_> = entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["## C#", "## Real"]);
    }

    fn assert_outline_offsets_valid(text: &str, entries: &[OutlineEntry]) {
        let mut prev = 0usize;
        for e in entries {
            assert!(e.byte_offset <= text.len(), "offset out of bounds: {e:?}");
            assert!(
                text.is_char_boundary(e.byte_offset),
                "non-char-boundary offset: {e:?}"
            );
            assert!(
                e.byte_offset >= prev,
                "out-of-order offset: {e:?} after {prev}"
            );
            assert!(e.line_1based >= 1, "invalid line number: {e:?}");
            let expected_line = text[..e.byte_offset]
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                + 1;
            assert_eq!(e.line_1based, expected_line, "line mismatch for {e:?}");
            prev = e.byte_offset;
        }
    }

    #[test]
    fn supports_outline_covers_all_expanded_languages() {
        for lang in [
            Language::Markdown,
            Language::Json,
            Language::Jsonc,
            Language::Rust,
            Language::JavaScript,
            Language::TypeScript,
            Language::Python,
            Language::Toml,
            Language::Yaml,
            Language::Css,
            Language::Sql,
        ] {
            assert!(supports_outline(lang), "expected outline for {lang:?}");
        }
        assert!(!supports_outline(Language::Plain));
    }

    #[test]
    fn rust_outline_handles_nesting_comments_raw_strings_and_emoji_offsets() {
        let src = "\
// fn fake_line() {}
/* outer /* fn fake_nested() {} */ still comment */
/// 😀 doc
pub const MAX: usize = 10;
pub type Id = u64;
pub struct App {}
pub enum Mode { A }
pub trait Run {
    fn go(&self);
}
impl<T> Run for App {
    pub(crate) async fn start() {
        let s = r#\"fn fake_raw() {}\"#;
        const LOCAL: i32 = 1;
    }
}
mod inner {
    pub const INNER_C: u8 = 2;
    pub extern \"C\" fn ffi_call() {}
}
";
        let (entries, trunc) = extract_outline(Language::Rust, src);
        assert!(!trunc);
        assert_outline_offsets_valid(src, &entries);
        let labels: Vec<_> = entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "const MAX",
                "type Id",
                "struct App",
                "enum Mode",
                "trait Run",
                "  fn go",
                "impl Run for App",
                "  fn start",
                "mod inner",
                "  const INNER_C",
                "  fn ffi_call",
            ]
        );
        // Check UTF-16 offset accuracy after emoji doc comment.
        let max_entry = &entries[0];
        let u16_off = src[..max_entry.byte_offset].encode_utf16().count();
        let expected = src[..src.find("pub const MAX").unwrap()]
            .encode_utf16()
            .count();
        assert_eq!(u16_off, expected);
    }

    #[test]
    fn jsts_outline_extracts_symbols_exports_arrows_and_skips_strings_comments() {
        let src = "\
// function fake() {}
/* class Fake {} */
import type { Ignored } from 'x';
const s = `😀 ${`function innerFake() {}`}`;
export async function load(url: string) {
    function helper() {}
}
export default class Store {}
export interface Config { ok: boolean }
export type Name = string;
export const enum Kind { A }
export const add = (a: number, b: number): number => a + b;
const obj = { cb: () => 1 };
const greet = async (who: string) => `hi ${who}`;
";
        let (entries, trunc) = extract_outline(Language::TypeScript, src);
        assert!(!trunc);
        assert_outline_offsets_valid(src, &entries);
        let labels: Vec<_> = entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "function load",
                "  function helper",
                "class Store",
                "interface Config",
                "type Name",
                "enum Kind",
                "const add",
                "const greet",
            ]
        );
    }

    #[test]
    fn python_outline_respects_indentation_and_triple_quotes() {
        let src = "\
# def fake(): pass
\"\"\"
class Fake:
    def nope(self):
        pass
\"\"\"
class Service:
    def __init__(self):
        pass
    async def fetch(self, emoji=\"😀\"):
        \"\"\"escaped \\\"\"\" def nope2(): pass\"\"\"
        return 1
def main():
    pass
";
        let (entries, trunc) = extract_outline(Language::Python, src);
        assert!(!trunc);
        assert_outline_offsets_valid(src, &entries);
        let labels: Vec<_> = entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(
            labels,
            [
                "class Service",
                "  def __init__",
                "  async def fetch",
                "def main",
            ]
        );
    }

    #[test]
    fn toml_and_yaml_outlines_skip_comments_strings_and_block_scalars() {
        let toml = "\
# [fake]
desc = \"\"\"
[not.a.section]
\"\"\"
items = [
  [1, 2],
]
[package]
name = 'C:\\dir\\'
[package.metadata]
[[bin]]
name = \"😀\"
";
        let (t_entries, t_trunc) = extract_outline(Language::Toml, toml);
        assert!(!t_trunc);
        assert_outline_offsets_valid(toml, &t_entries);
        let t_labels: Vec<_> = t_entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(t_labels, ["[package]", "  [package.metadata]", "[[bin]]"]);

        let yaml = "\
---
# fake: 1
server:
  host: localhost # comment
  url: https://example.com/#frag
  \"a: b\": 42
script: |
  not_a_key: value
  nested:
    still_scalar: true
items:
  - name: 😀
    port: 80
";
        let (y_entries, y_trunc) = extract_outline(Language::Yaml, yaml);
        assert!(!y_trunc);
        assert_outline_offsets_valid(yaml, &y_entries);
        let y_labels: Vec<_> = y_entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(
            y_labels,
            [
                "server",
                "  host",
                "  url",
                "  \"a: b\"",
                "script",
                "items",
                "  name",
                "  port",
            ]
        );
    }

    #[test]
    fn css_and_sql_outlines_handle_blocks_comments_strings_and_ctes() {
        let css = "\
@charset \"utf-8\";
/* .fake { color: red; } */
@media (min-width: 600px) {
  .card, .panel {
    content: \"😀 { }\";
    color: red;
  }
}
@keyframes spin {
  from { opacity: 0; }
  to { opacity: 1; }
}
";
        let (c_entries, c_trunc) = extract_outline(Language::Css, css);
        assert!(!c_trunc);
        assert_outline_offsets_valid(css, &c_entries);
        let c_labels: Vec<_> = c_entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(
            c_labels,
            [
                "@media (min-width: 600px)",
                "  .card, .panel",
                "@keyframes spin",
                "  from",
                "  to",
            ]
        );

        let sql = "\
-- CREATE TABLE fake_line (id int);
/* CREATE VIEW fake_block AS SELECT 1; */
SELECT 'CREATE TABLE fake_str (id int); it''s 😀';
CREATE TABLE IF NOT EXISTS public.users (id int);
CREATE OR REPLACE VIEW active_users AS SELECT * FROM users;
CREATE FUNCTION calc_tax(x int) RETURNS int AS $$ BEGIN RETURN x; END; $$;
CREATE PROCEDURE sync_all() LANGUAGE plpgsql AS $$ BEGIN END; $$;
CREATE UNIQUE INDEX CONCURRENTLY idx_users_email ON users (email);
CREATE TRIGGER trg_audit AFTER INSERT ON users FOR EACH ROW EXECUTE PROCEDURE f();
WITH active AS (
  SELECT id FROM users
),
recent(\n  user_id\n) AS (
  SELECT id FROM active
)
SELECT * FROM recent;
";
        let (s_entries, s_trunc) = extract_outline(Language::Sql, sql);
        assert!(!s_trunc);
        assert_outline_offsets_valid(sql, &s_entries);
        let s_labels: Vec<_> = s_entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(
            s_labels,
            [
                "TABLE public.users",
                "VIEW active_users",
                "FUNCTION calc_tax",
                "PROCEDURE sync_all",
                "INDEX idx_users_email",
                "TRIGGER trg_audit",
                "CTE active",
                "CTE recent",
            ]
        );
    }

    #[test]
    fn outline_stays_bounded_on_unclosed_and_huge_inputs() {
        for (lang, text) in [
            (Language::Rust, "/* /* fn unclosed() {} r##\"unclosed"),
            (
                Language::JavaScript,
                "const x = `${`${function unclosed() {}",
            ),
            (Language::Python, "\"\"\"def unclosed():\n    pass"),
            (Language::Toml, "x = \"\"\"\n[unclosed]"),
            (Language::Yaml, "a: |\n  b: c\n\"unclosed"),
            (Language::Css, "/* .unclosed { color: red;"),
            (Language::Sql, "'unclosed''string CREATE TABLE x ("),
        ] {
            let (entries, _) = extract_outline(lang, text);
            assert_outline_offsets_valid(text, &entries);
        }

        // More than MAX_OUTLINE_ITEMS triggers truncation flag cleanly.
        let many_fns = "fn f() {}\n".repeat(MAX_OUTLINE_ITEMS + 50);
        let (entries, truncated) = extract_outline(Language::Rust, &many_fns);
        assert!(truncated);
        assert_eq!(entries.len(), MAX_OUTLINE_ITEMS);
        assert_outline_offsets_valid(&many_fns, &entries);
    }
}
