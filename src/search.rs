use regex::{Regex, RegexBuilder};

const REGEX_SIZE_LIMIT: usize = 10 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchOptions {
    pub match_case: bool,
    pub regex: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextMatch {
    pub byte_start: usize,
    pub byte_end: usize,
}

pub enum CompiledQuery {
    Literal {
        needle: String,
        match_case: bool,
        ci_regex: Option<Regex>,
    },
    Regex(Regex),
}

impl CompiledQuery {
    pub fn compile(pattern: &str, options: SearchOptions) -> Result<Self, String> {
        if pattern.is_empty() {
            return Err("Search pattern is empty".into());
        }
        if options.regex {
            let re = RegexBuilder::new(pattern)
                .case_insensitive(!options.match_case)
                .multi_line(true)
                .size_limit(REGEX_SIZE_LIMIT)
                .build()
                .map_err(|err| format_regex_error(&err))?;
            Ok(Self::Regex(re))
        } else {
            let ci_regex = if options.match_case {
                None
            } else {
                RegexBuilder::new(&regex::escape(pattern))
                    .case_insensitive(true)
                    .size_limit(REGEX_SIZE_LIMIT)
                    .build()
                    .ok()
            };
            Ok(Self::Literal {
                needle: pattern.to_owned(),
                match_case: options.match_case,
                ci_regex,
            })
        }
    }

    pub fn is_regex(&self) -> bool {
        matches!(self, Self::Regex(_))
    }

    pub fn find_all(&self, text: &str) -> Vec<TextMatch> {
        match self {
            Self::Regex(re) => regex_find_all(re, text),
            Self::Literal {
                ci_regex: Some(re), ..
            } => regex_find_all(re, text),
            Self::Literal {
                needle,
                match_case: true,
                ..
            } => {
                let mut hits = Vec::new();
                let finder = memchr::memmem::Finder::new(needle.as_bytes());
                let bytes = text.as_bytes();
                let mut pos = 0usize;
                while pos <= bytes.len() {
                    let Some(found) = finder.find(&bytes[pos..]) else {
                        break;
                    };
                    let start = pos + found;
                    let end = start + needle.len();
                    hits.push(TextMatch {
                        byte_start: start,
                        byte_end: end,
                    });
                    pos = end;
                }
                hits
            }
            Self::Literal {
                needle,
                match_case: false,
                ci_regex: None,
            } => ascii_ci_find_all(text, needle),
        }
    }

    /// Finds the first match at or after `from_byte`, wrapping to the start of `text`.
    /// Returns `(matched_range, 1_based_match_index, total_match_count)`.
    pub fn find_from(&self, text: &str, from_byte: usize) -> Option<(TextMatch, usize, usize)> {
        let hits = self.find_all(text);
        let total = hits.len();
        if total == 0 {
            return None;
        }
        let chosen_idx = hits
            .iter()
            .position(|m| m.byte_start >= from_byte)
            .unwrap_or(0);
        Some((hits[chosen_idx], chosen_idx + 1, total))
    }

    /// Finds the next (or previous) match relative to `caret_start..caret_end`.
    /// Returns `(matched_range, 1_based_match_index, total_match_count)`.
    pub fn find_relative(
        &self,
        text: &str,
        caret_start: usize,
        caret_end: usize,
        forward: bool,
    ) -> Option<(TextMatch, usize, usize)> {
        let hits = self.find_all(text);
        let total = hits.len();
        if total == 0 {
            return None;
        }
        let chosen_idx = if forward {
            hits.iter()
                .position(|m| {
                    m.byte_start >= caret_end
                        && !(m.byte_start == m.byte_end && m.byte_start == caret_start)
                })
                .unwrap_or(0)
        } else {
            hits.iter()
                .rposition(|m| m.byte_start < caret_start)
                .unwrap_or(total - 1)
        };
        Some((hits[chosen_idx], chosen_idx + 1, total))
    }

    /// Returns true if `range` is an exact match for this query in `text`.
    pub fn matches_range(&self, text: &str, range: TextMatch) -> bool {
        if range.byte_start > range.byte_end || range.byte_end > text.len() {
            return false;
        }
        if !text.is_char_boundary(range.byte_start) || !text.is_char_boundary(range.byte_end) {
            return false;
        }
        match self {
            Self::Regex(re) => re
                .find_at(text, range.byte_start)
                .is_some_and(|m| m.start() == range.byte_start && m.end() == range.byte_end),
            Self::Literal {
                ci_regex: Some(re), ..
            } => re
                .find_at(text, range.byte_start)
                .is_some_and(|m| m.start() == range.byte_start && m.end() == range.byte_end),
            Self::Literal {
                needle,
                match_case: true,
                ..
            } => &text[range.byte_start..range.byte_end] == needle,
            Self::Literal {
                needle,
                match_case: false,
                ci_regex: None,
            } => text[range.byte_start..range.byte_end].eq_ignore_ascii_case(needle),
        }
    }

    /// Expands `replacement` for a single match at `range` in `text`.
    /// In regex mode, supports `$0`, `$1`, `${name}`, `$$`, and escape sequences `\n`, `\r`, `\t`, `\\`, `\$`.
    pub fn expand_replacement(&self, text: &str, range: TextMatch, replacement: &str) -> String {
        match self {
            Self::Literal { .. } => replacement.to_owned(),
            Self::Regex(re) => {
                let template = prepare_regex_replacement(replacement);
                if let Some(caps) = re.captures_at(text, range.byte_start) {
                    let mut out = String::new();
                    caps.expand(&template, &mut out);
                    out
                } else {
                    replacement.to_owned()
                }
            }
        }
    }

    /// Replaces all non-overlapping occurrences in `text`, returning `(count, output)`.
    pub fn replace_all(&self, text: &str, replacement: &str) -> (usize, String) {
        match self {
            Self::Regex(re) => {
                let template = prepare_regex_replacement(replacement);
                let mut count = 0usize;
                let mut out = String::with_capacity(text.len());
                let mut last_end = 0usize;
                for caps in re.captures_iter(text) {
                    let Some(m) = caps.get(0) else {
                        continue;
                    };
                    count += 1;
                    out.push_str(&text[last_end..m.start()]);
                    caps.expand(&template, &mut out);
                    last_end = m.end();
                }
                if count == 0 {
                    return (0, text.to_owned());
                }
                out.push_str(&text[last_end..]);
                (count, out)
            }
            Self::Literal { .. } => {
                let hits = self.find_all(text);
                if hits.is_empty() {
                    return (0, text.to_owned());
                }
                let mut out = String::with_capacity(text.len());
                let mut last_end = 0usize;
                for m in &hits {
                    out.push_str(&text[last_end..m.byte_start]);
                    out.push_str(replacement);
                    last_end = m.byte_end;
                }
                out.push_str(&text[last_end..]);
                (hits.len(), out)
            }
        }
    }
}

fn regex_find_all(re: &Regex, text: &str) -> Vec<TextMatch> {
    let mut hits = Vec::new();
    let mut pos = 0usize;
    while pos <= text.len() {
        let Some(m) = re.find_at(text, pos) else {
            break;
        };
        hits.push(TextMatch {
            byte_start: m.start(),
            byte_end: m.end(),
        });
        if m.end() > m.start() {
            pos = m.end();
        } else if m.end() < text.len() {
            let next = text[m.end()..].chars().next().map_or(1, char::len_utf8);
            pos = m.end() + next;
        } else {
            break;
        }
    }
    hits
}

fn ascii_ci_find_all(text: &str, needle: &str) -> Vec<TextMatch> {
    let needle_lower = needle.to_ascii_lowercase();
    if needle_lower.is_empty() {
        return Vec::new();
    }
    let text_lower = text.to_ascii_lowercase();
    let finder = memchr::memmem::Finder::new(needle_lower.as_bytes());
    let bytes = text_lower.as_bytes();
    let mut hits = Vec::new();
    let mut pos = 0usize;
    while pos <= bytes.len() {
        let Some(found) = finder.find(&bytes[pos..]) else {
            break;
        };
        let start = pos + found;
        let end = start + needle_lower.len();
        if text.is_char_boundary(start) && text.is_char_boundary(end) {
            hits.push(TextMatch {
                byte_start: start,
                byte_end: end,
            });
            pos = end;
        } else {
            pos = start + 1;
        }
    }
    hits
}

/// Converts `\n`, `\r`, `\t`, `\\`, and `\$` escapes in a regex replacement string
/// into characters understood by `regex::Captures::expand`.
pub fn prepare_regex_replacement(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some('$') => out.push_str("$$"),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn format_regex_error(err: &regex::Error) -> String {
    let text = err.to_string();
    // Pick the most concise informative line from regex_syntax's multi-line error output.
    for line in text.lines().rev() {
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('^') && !trimmed.starts_with('~') {
            if let Some(rest) = trimmed.strip_prefix("error:") {
                return format!("Invalid regex: {}", rest.trim());
            }
            return format!("Invalid regex: {trimmed}");
        }
    }
    "Invalid regex pattern".into()
}

/// Normalizes CRLF and CR line endings to LF (`\n`).
pub fn normalize_newlines(input: &str) -> String {
    if !input.contains('\r') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            out.push('\n');
            i += 1 + usize::from(bytes.get(i + 1) == Some(&b'\n'));
        } else {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] != b'\r' {
                i += 1;
            }
            out.push_str(&input[start..i]);
        }
    }
    out
}

/// Converts line endings to CRLF (`\r\n`) for Win32 multi-line EDIT controls.
pub fn to_crlf(input: &str) -> String {
    let normalized = normalize_newlines(input);
    if !normalized.contains('\n') {
        return normalized;
    }
    normalized.replace('\n', "\r\n")
}

/// Converts a UTF-16 code unit offset (as used by RichEdit) to a UTF-8 byte offset in `text`.
pub fn utf16_to_byte(text: &str, utf16_pos: i32) -> usize {
    let target = utf16_pos.max(0) as usize;
    let mut u16_acc = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if u16_acc >= target {
            return byte_idx;
        }
        u16_acc += ch.len_utf16();
    }
    text.len()
}

/// Converts a UTF-8 byte offset in `text` to a UTF-16 code unit offset (as used by RichEdit).
pub fn byte_to_utf16(text: &str, byte_pos: usize) -> i32 {
    let clamped = byte_pos.min(text.len());
    let mut boundary = clamped;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    text[..boundary].encode_utf16().count() as i32
}

/// Batch-converts sorted `TextMatch` byte ranges into `(start_u16, end_u16)` pairs in O(N) time.
pub fn matches_to_utf16(text: &str, matches: &[TextMatch]) -> Vec<(i32, i32)> {
    let mut out = Vec::with_capacity(matches.len());
    let mut byte_cursor = 0usize;
    let mut u16_cursor = 0i32;
    let advance = |target: usize, byte_cursor: &mut usize, u16_cursor: &mut i32| {
        let clamped = target.min(text.len());
        if clamped > *byte_cursor {
            *u16_cursor += text[*byte_cursor..clamped].encode_utf16().count() as i32;
            *byte_cursor = clamped;
        }
        *u16_cursor
    };
    for m in matches {
        let start = advance(m.byte_start, &mut byte_cursor, &mut u16_cursor);
        let end = advance(m.byte_end, &mut byte_cursor, &mut u16_cursor);
        out.push((start, end));
    }
    out
}

/// Formats a compact single-line preview of a potentially multi-line match or query.
pub fn compact_preview(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut prev_space = false;
    for ch in text.chars() {
        if count >= max_chars {
            out.push('…');
            break;
        }
        match ch {
            '\r' => {}
            '\n' => {
                out.push_str(" ↵ ");
                count += 3;
                prev_space = true;
            }
            '\t' => {
                if !prev_space {
                    out.push(' ');
                    count += 1;
                    prev_space = true;
                }
            }
            c => {
                out.push(c);
                count += 1;
                prev_space = c == ' ';
            }
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_multiline_block_search_and_replace() {
        let doc = "[\n  {\n    \"a\": 1\n  }\n]\n\n[\n  {\n    \"b\": 2\n  }\n]\n\n[\n  {\n    \"c\": 3\n  }\n]\n";
        let block = "  }\n]\n\n[\n  {";
        let replacement = "  },\n  {";
        let query = CompiledQuery::compile(
            block,
            SearchOptions {
                match_case: true,
                regex: false,
            },
        )
        .unwrap();

        let hits = query.find_all(doc);
        assert_eq!(hits.len(), 2);
        assert_eq!(&doc[hits[0].byte_start..hits[0].byte_end], block);
        assert_eq!(&doc[hits[1].byte_start..hits[1].byte_end], block);

        let (count, replaced) = query.replace_all(doc, replacement);
        assert_eq!(count, 2);
        assert_eq!(
            replaced,
            "[\n  {\n    \"a\": 1\n  },\n  {\n    \"b\": 2\n  },\n  {\n    \"c\": 3\n  }\n]\n"
        );
    }

    #[test]
    fn regex_search_multiline_and_capture_replace() {
        let doc = "item_1 = 100\nITEM_2 = 200\nitem_3 = 300\n";
        let query = CompiledQuery::compile(
            r"^(item)_(\d+)\s*=\s*(\d+)$",
            SearchOptions {
                match_case: false,
                regex: true,
            },
        )
        .unwrap();

        let hits = query.find_all(doc);
        assert_eq!(hits.len(), 3);
        assert!(query.matches_range(doc, hits[1]));
        assert_eq!(
            query.expand_replacement(doc, hits[1], "$1[$2]: $3"),
            "ITEM[2]: 200"
        );

        let (count, replaced) = query.replace_all(doc, r"$1#$2\t->\t$3");
        assert_eq!(count, 3);
        assert_eq!(
            replaced,
            "item#1\t->\t100\nITEM#2\t->\t200\nitem#3\t->\t300\n"
        );
    }

    #[test]
    fn regex_zero_length_and_invalid_pattern_are_safe() {
        let err = CompiledQuery::compile(
            r"(unclosed",
            SearchOptions {
                match_case: true,
                regex: true,
            },
        );
        assert!(err.is_err());

        let q = CompiledQuery::compile(
            r"^",
            SearchOptions {
                match_case: true,
                regex: true,
            },
        )
        .unwrap();
        let hits = q.find_all("a\nb\nc");
        assert_eq!(hits.len(), 3);
    }

    #[test]
    fn utf16_conversion_handles_emojis_and_newlines() {
        let text = "a😀\nb";
        assert_eq!(byte_to_utf16(text, 0), 0);
        assert_eq!(byte_to_utf16(text, 1), 1);
        assert_eq!(byte_to_utf16(text, 5), 3); // 😀 is 4 UTF-8 bytes, 2 UTF-16 units
        assert_eq!(byte_to_utf16(text, 6), 4);
        assert_eq!(utf16_to_byte(text, 3), 5);
        assert_eq!(utf16_to_byte(text, 4), 6);
    }

    #[test]
    fn newline_normalization_and_crlf_roundtrip() {
        assert_eq!(normalize_newlines("a\r\nb\rc\nd"), "a\nb\nc\nd");
        assert_eq!(to_crlf("a\nb\r\nc"), "a\r\nb\r\nc");
    }

    #[test]
    fn find_from_stays_anchored_and_wraps() {
        let doc = "alpha f fo foo bar";
        let opts = SearchOptions {
            match_case: true,
            regex: false,
        };
        let anchor = 6; // byte index of "f" in "f fo foo"
        let q1 = CompiledQuery::compile("f", opts).unwrap();
        assert_eq!(
            q1.find_from(doc, anchor),
            Some((
                TextMatch {
                    byte_start: 6,
                    byte_end: 7
                },
                1,
                3
            ))
        );

        let q2 = CompiledQuery::compile("fo", opts).unwrap();
        assert_eq!(
            q2.find_from(doc, anchor),
            Some((
                TextMatch {
                    byte_start: 8,
                    byte_end: 10
                },
                1,
                2
            ))
        );

        let q3 = CompiledQuery::compile("foo", opts).unwrap();
        assert_eq!(
            q3.find_from(doc, anchor),
            Some((
                TextMatch {
                    byte_start: 11,
                    byte_end: 14
                },
                1,
                1
            ))
        );

        // Past the last match wraps around to the first match.
        assert_eq!(
            q1.find_from(doc, 15),
            Some((
                TextMatch {
                    byte_start: 6,
                    byte_end: 7
                },
                1,
                3
            ))
        );
    }
}
