//! Pure fuzzy matching, picker filtering, tab disambiguation, and bounded document
//! outline extraction for Command Palette (`Ctrl+Shift+P`), Quick Tab Switcher (`Ctrl+P`),
//! and Document Outline (`Ctrl+Shift+O`).

use std::collections::HashMap;
use std::path::Path;

use crate::document::Language;

/// Maximum input bytes scanned when building a document outline (keeps UI instant).
const MAX_OUTLINE_BYTES: usize = 1024 * 1024;
/// Maximum outline items emitted so huge JSON/Markdown documents stay responsive.
const MAX_OUTLINE_ITEMS: usize = 2_000;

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

/// Extracts a bounded outline for Markdown (ATX headings) or JSON/JSONC (object keys &
/// top-level/nested structure). Returns `(entries, truncated)`.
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
        _ => (Vec::new(), false),
    };
    (entries, size_truncated || count_truncated)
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
}
