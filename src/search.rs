use regex::{Regex, RegexBuilder};

const REGEX_SIZE_LIMIT: usize = 10 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchOptions {
    pub match_case: bool,
    pub regex: bool,
    pub whole_word: bool,
}

#[inline]
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

#[inline]
fn is_whole_word_match(text: &str, byte_start: usize, byte_end: usize) -> bool {
    if byte_start >= byte_end || byte_end > text.len() {
        return false;
    }
    let matched = &text[byte_start..byte_end];
    let starts_word = matched.chars().next().is_some_and(is_word_char);
    let ends_word = matched.chars().next_back().is_some_and(is_word_char);
    let left_ok = !starts_word
        || text[..byte_start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
    let right_ok = !ends_word
        || text[byte_end..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
    left_ok && right_ok
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextMatch {
    pub byte_start: usize,
    pub byte_end: usize,
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundedMatches {
    pub matches: Vec<TextMatch>,
    pub total: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplaceLimitError {
    pub limit_utf16: usize,
}

impl std::fmt::Display for ReplaceLimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Replacement output would exceed the limit of {} UTF-16 code units",
            self.limit_utf16
        )
    }
}

impl std::error::Error for ReplaceLimitError {}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchLineInfo {
    pub line: usize,
    pub snippet: String,
}

pub enum CompiledQuery {
    Literal {
        needle: String,
        match_case: bool,
        whole_word: bool,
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
            let source: std::borrow::Cow<'_, str> = if options.whole_word {
                std::borrow::Cow::Owned(format!(r"(?:\b(?:{pattern})\b)"))
            } else {
                std::borrow::Cow::Borrowed(pattern)
            };
            let re = RegexBuilder::new(&source)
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
                whole_word: options.whole_word,
                ci_regex,
            })
        }
    }

    pub fn is_regex(&self) -> bool {
        matches!(self, Self::Regex(_))
    }

    /// Streams all non-overlapping matches in `text` without allocating a match vector.
    /// Stops early if `on_match` returns `false`.
    pub fn for_each_match(&self, text: &str, mut on_match: impl FnMut(TextMatch) -> bool) {
        match self {
            Self::Regex(re) => regex_for_each(re, text, &mut on_match),
            Self::Literal {
                ci_regex: Some(re),
                whole_word,
                ..
            } => regex_for_each(re, text, &mut |m| {
                if !whole_word || is_whole_word_match(text, m.byte_start, m.byte_end) {
                    on_match(m)
                } else {
                    true
                }
            }),
            Self::Literal {
                needle,
                match_case: true,
                whole_word,
                ..
            } => {
                if needle.is_empty() {
                    return;
                }
                let finder = memchr::memmem::Finder::new(needle.as_bytes());
                let bytes = text.as_bytes();
                let mut pos = 0usize;
                while pos + needle.len() <= bytes.len() {
                    let Some(found) = finder.find(&bytes[pos..]) else {
                        break;
                    };
                    let start = pos + found;
                    let end = start + needle.len();
                    if *whole_word && !is_whole_word_match(text, start, end) {
                        let step = text[start..].chars().next().map_or(1, char::len_utf8);
                        pos = start + step;
                        continue;
                    }
                    if !on_match(TextMatch {
                        byte_start: start,
                        byte_end: end,
                    }) {
                        break;
                    }
                    pos = end;
                }
            }
            Self::Literal {
                needle,
                match_case: false,
                whole_word,
                ci_regex: None,
            } => ascii_ci_for_each(text, needle, &mut |m| {
                if !whole_word || is_whole_word_match(text, m.byte_start, m.byte_end) {
                    on_match(m)
                } else {
                    true
                }
            }),
        }
    }

    pub fn find_all(&self, text: &str) -> Vec<TextMatch> {
        let mut hits = Vec::new();
        self.for_each_match(text, |m| {
            hits.push(m);
            true
        });
        hits
    }

    /// Streams `text` in O(1) extra memory, retaining at most `max_retained` hits
    /// while counting the exact `total` number of matches across the full document.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn find_all_bounded(&self, text: &str, max_retained: usize) -> BoundedMatches {
        let mut matches = Vec::with_capacity(max_retained.min(2048));
        let mut total = 0usize;
        self.for_each_match(text, |m| {
            total += 1;
            if matches.len() < max_retained {
                matches.push(m);
            }
            true
        });
        let truncated = total > matches.len();
        BoundedMatches {
            matches,
            total,
            truncated,
        }
    }

    /// Streams matches restricted to `byte_range = (range_start, range_end)`.
    pub fn find_all_bounded_in_range(
        &self,
        text: &str,
        range_start: usize,
        range_end: usize,
        max_retained: usize,
    ) -> BoundedMatches {
        let s = range_start.min(text.len());
        let e = range_end.max(s).min(text.len());
        if !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            return BoundedMatches {
                matches: Vec::new(),
                total: 0,
                truncated: false,
            };
        }
        let mut res = self.find_all_bounded(&text[s..e], max_retained);
        for m in &mut res.matches {
            m.byte_start += s;
            m.byte_end += s;
        }
        res
    }

    /// Finds the first match at or after `from_byte` within `range_start..range_end`, wrapping inside the range.
    pub fn find_from_in_range(
        &self,
        text: &str,
        range_start: usize,
        range_end: usize,
        from_byte: usize,
    ) -> Option<(TextMatch, usize, usize)> {
        let s = range_start.min(text.len());
        let e = range_end.max(s).min(text.len());
        if !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            return None;
        }
        let rel_from = from_byte.clamp(s, e) - s;
        self.find_from(&text[s..e], rel_from)
            .map(|(m, idx, total)| {
                (
                    TextMatch {
                        byte_start: m.byte_start + s,
                        byte_end: m.byte_end + s,
                    },
                    idx,
                    total,
                )
            })
    }

    /// Finds the next or previous match relative to `caret_start..caret_end` within `range_start..range_end`.
    pub fn find_relative_in_range(
        &self,
        text: &str,
        range_start: usize,
        range_end: usize,
        caret_start: usize,
        caret_end: usize,
        forward: bool,
    ) -> Option<(TextMatch, usize, usize)> {
        let s = range_start.min(text.len());
        let e = range_end.max(s).min(text.len());
        if !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            return None;
        }
        let rel_s = caret_start.clamp(s, e) - s;
        let rel_e = caret_end.clamp(s, e) - s;
        self.find_relative(&text[s..e], rel_s, rel_e, forward)
            .map(|(m, idx, total)| {
                (
                    TextMatch {
                        byte_start: m.byte_start + s,
                        byte_end: m.byte_end + s,
                    },
                    idx,
                    total,
                )
            })
    }

    /// Replaces all matches strictly within `range_start..range_end`, returning
    /// `(count, new_full_text, new_range_end_byte)`.
    pub fn replace_all_bounded_in_range(
        &self,
        text: &str,
        range_start: usize,
        range_end: usize,
        replacement: &str,
        max_utf16_units: usize,
    ) -> Result<(usize, String, usize), ReplaceLimitError> {
        let s = range_start.min(text.len());
        let e = range_end.max(s).min(text.len());
        if !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            return Ok((0, text.to_owned(), e));
        }
        let outer_u16 = text[..s].encode_utf16().count() + text[e..].encode_utf16().count();
        let inner_limit = max_utf16_units.saturating_sub(outer_u16);
        let (count, replaced_slice) =
            self.replace_all_bounded(&text[s..e], replacement, inner_limit)?;
        if count == 0 {
            return Ok((0, text.to_owned(), e));
        }
        let mut out = String::with_capacity(s + replaced_slice.len() + (text.len() - e));
        out.push_str(&text[..s]);
        out.push_str(&replaced_slice);
        let new_end = out.len();
        out.push_str(&text[e..]);
        Ok((count, out, new_end))
    }

    /// Finds the first match at or after `from_byte`, wrapping to the start of `text`.
    /// Returns `(matched_range, 1_based_match_index, total_match_count)`.
    pub fn find_from(&self, text: &str, from_byte: usize) -> Option<(TextMatch, usize, usize)> {
        let mut total = 0usize;
        let mut first: Option<TextMatch> = None;
        let mut chosen: Option<(TextMatch, usize)> = None;
        self.for_each_match(text, |m| {
            total += 1;
            if first.is_none() {
                first = Some(m);
            }
            if chosen.is_none() && m.byte_start >= from_byte {
                chosen = Some((m, total));
            }
            true
        });
        chosen
            .or_else(|| first.map(|m| (m, 1)))
            .map(|(m, idx)| (m, idx, total))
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
        let mut total = 0usize;
        let mut first: Option<TextMatch> = None;
        let mut last: Option<TextMatch> = None;
        let mut chosen: Option<(TextMatch, usize)> = None;
        self.for_each_match(text, |m| {
            total += 1;
            if first.is_none() {
                first = Some(m);
            }
            last = Some(m);
            if forward {
                if chosen.is_none()
                    && m.byte_start >= caret_end
                    && !(m.byte_start == m.byte_end && m.byte_start == caret_start)
                {
                    chosen = Some((m, total));
                }
            } else if m.byte_start < caret_start {
                chosen = Some((m, total));
            }
            true
        });
        if let Some((m, idx)) = chosen {
            Some((m, idx, total))
        } else if forward {
            first.map(|m| (m, 1, total))
        } else {
            last.map(|m| (m, total, total))
        }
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
                ci_regex: Some(re),
                whole_word,
                ..
            } => {
                (!whole_word || is_whole_word_match(text, range.byte_start, range.byte_end))
                    && re
                        .find_at(text, range.byte_start)
                        .is_some_and(|m| m.start() == range.byte_start && m.end() == range.byte_end)
            }
            Self::Literal {
                needle,
                match_case: true,
                whole_word,
                ..
            } => {
                (!whole_word || is_whole_word_match(text, range.byte_start, range.byte_end))
                    && &text[range.byte_start..range.byte_end] == needle
            }
            Self::Literal {
                needle,
                match_case: false,
                whole_word,
                ci_regex: None,
            } => {
                (!whole_word || is_whole_word_match(text, range.byte_start, range.byte_end))
                    && text[range.byte_start..range.byte_end].eq_ignore_ascii_case(needle)
            }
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
    #[cfg(test)]
    pub fn replace_all(&self, text: &str, replacement: &str) -> (usize, String) {
        self.replace_all_impl(text, replacement, None)
            .expect("unbounded replace_all cannot exceed UTF-16 limit")
    }

    /// Replaces all non-overlapping occurrences in `text`, checking cumulative UTF-16 code
    /// units before appending each segment/expansion so oversized outputs fail fast without
    /// allocating past `max_utf16_units`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn replace_all_bounded(
        &self,
        text: &str,
        replacement: &str,
        max_utf16_units: usize,
    ) -> Result<(usize, String), ReplaceLimitError> {
        self.replace_all_impl(text, replacement, Some(max_utf16_units))
    }

    fn replace_all_impl(
        &self,
        text: &str,
        replacement: &str,
        max_utf16_units: Option<usize>,
    ) -> Result<(usize, String), ReplaceLimitError> {
        let initial_cap = match max_utf16_units {
            Some(limit) => text.len().min(limit.saturating_mul(3)),
            None => text.len(),
        };
        let mut out: Option<String> = None;
        let mut used_u16 = 0usize;
        let mut count = 0usize;
        let mut last_end = 0usize;

        match self {
            Self::Regex(re) => {
                let mut parsed_template: Option<(String, Vec<ReplSegment>)> = None;
                for caps in re.captures_iter(text) {
                    let Some(m) = caps.get(0) else {
                        continue;
                    };
                    let prefix = &text[last_end..m.start()];
                    count += 1;
                    if let Some(limit) = max_utf16_units {
                        check_piece_u16(prefix, &mut used_u16, limit)?;
                    }
                    if parsed_template.is_none() {
                        let template = prepare_regex_replacement(replacement);
                        let segments = parse_replacement_segments(re, &template);
                        parsed_template = Some((template, segments));
                    }
                    let buf = out.get_or_insert_with(|| String::with_capacity(initial_cap));
                    buf.push_str(prefix);

                    if let Some((template, segments)) = parsed_template.as_ref() {
                        for seg in segments {
                            let piece = match seg {
                                ReplSegment::Literal(range) => &template[range.clone()],
                                ReplSegment::Group(Some(idx)) => {
                                    caps.get(*idx).map_or("", |g| g.as_str())
                                }
                                ReplSegment::Group(None) => "",
                            };
                            if piece.is_empty() {
                                continue;
                            }
                            if let Some(limit) = max_utf16_units {
                                check_piece_u16(piece, &mut used_u16, limit)?;
                            }
                            buf.push_str(piece);
                        }
                    }
                    last_end = m.end();
                }
            }
            Self::Literal { .. } => {
                let mut limit_err: Option<ReplaceLimitError> = None;
                self.for_each_match(text, |m| {
                    let prefix = &text[last_end..m.byte_start];
                    if let Some(limit) = max_utf16_units {
                        if let Err(err) = check_piece_u16(prefix, &mut used_u16, limit)
                            .and_then(|()| check_piece_u16(replacement, &mut used_u16, limit))
                        {
                            limit_err = Some(err);
                            return false;
                        }
                    }
                    count += 1;
                    let buf = out.get_or_insert_with(|| String::with_capacity(initial_cap));
                    buf.push_str(prefix);
                    buf.push_str(replacement);
                    last_end = m.byte_end;
                    true
                });
                if let Some(err) = limit_err {
                    return Err(err);
                }
            }
        }

        let tail = &text[last_end..];
        if let Some(limit) = max_utf16_units {
            check_piece_u16(tail, &mut used_u16, limit)?;
        }
        let Some(mut buf) = out else {
            return Ok((0, text.to_owned()));
        };
        buf.push_str(tail);
        Ok((count, buf))
    }
}

fn check_piece_u16(
    piece: &str,
    used_u16: &mut usize,
    limit_utf16: usize,
) -> Result<(), ReplaceLimitError> {
    let remaining = limit_utf16 - *used_u16;
    let Some(piece_u16) = utf16_len_bounded(piece, remaining) else {
        return Err(ReplaceLimitError { limit_utf16 });
    };
    *used_u16 += piece_u16;
    Ok(())
}

fn utf16_len_bounded(s: &str, remaining_u16: usize) -> Option<usize> {
    if s.len() <= remaining_u16 {
        return Some(s.encode_utf16().count());
    }
    let mut count = 0usize;
    for ch in s.chars() {
        count += ch.len_utf16();
        if count > remaining_u16 {
            return None;
        }
    }
    Some(count)
}

enum ReplSegment {
    Literal(std::ops::Range<usize>),
    Group(Option<usize>),
}

fn parse_replacement_segments(re: &Regex, template: &str) -> Vec<ReplSegment> {
    let mut segments = Vec::new();
    let bytes = template.as_bytes();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let Some(rel) = memchr::memchr(b'$', &bytes[pos..]) else {
            segments.push(ReplSegment::Literal(pos..bytes.len()));
            break;
        };
        if rel > 0 {
            segments.push(ReplSegment::Literal(pos..pos + rel));
            pos += rel;
        }
        if bytes.get(pos + 1) == Some(&b'$') {
            segments.push(ReplSegment::Literal(pos..pos + 1));
            pos += 2;
            continue;
        }
        if let Some((group, end_rel)) = find_cap_ref(re, &bytes[pos..]) {
            segments.push(ReplSegment::Group(group));
            pos += end_rel;
        } else {
            segments.push(ReplSegment::Literal(pos..pos + 1));
            pos += 1;
        }
    }
    segments
}

fn find_cap_ref(re: &Regex, rep: &[u8]) -> Option<(Option<usize>, usize)> {
    if rep.len() <= 1 || rep[0] != b'$' {
        return None;
    }
    if rep[1] == b'{' {
        let mut i = 2usize;
        while i < rep.len() && rep[i] != b'}' {
            i += 1;
        }
        if i >= rep.len() {
            return None;
        }
        let cap = std::str::from_utf8(&rep[2..i]).ok()?;
        let group = resolve_capture_ref(re, cap);
        return Some((group, i + 1));
    }
    let mut cap_end = 1usize;
    while rep
        .get(cap_end)
        .is_some_and(|&b| matches!(b, b'0'..=b'9' | b'a'..=b'z' | b'A'..=b'Z' | b'_'))
    {
        cap_end += 1;
    }
    if cap_end == 1 {
        return None;
    }
    let cap = std::str::from_utf8(&rep[1..cap_end]).ok()?;
    Some((resolve_capture_ref(re, cap), cap_end))
}

fn resolve_capture_ref(re: &Regex, cap: &str) -> Option<usize> {
    if let Ok(idx) = cap.parse::<usize>() {
        Some(idx)
    } else {
        re.capture_names()
            .enumerate()
            .find_map(|(idx, name)| (name == Some(cap)).then_some(idx))
    }
}

fn regex_for_each(re: &Regex, text: &str, on_match: &mut impl FnMut(TextMatch) -> bool) {
    let mut pos = 0usize;
    while pos <= text.len() {
        let Some(m) = re.find_at(text, pos) else {
            break;
        };
        if !on_match(TextMatch {
            byte_start: m.start(),
            byte_end: m.end(),
        }) {
            break;
        }
        if m.end() > m.start() {
            pos = m.end();
        } else if m.end() < text.len() {
            let next = text[m.end()..].chars().next().map_or(1, char::len_utf8);
            pos = m.end() + next;
        } else {
            break;
        }
    }
}

fn ascii_ci_for_each(text: &str, needle: &str, on_match: &mut impl FnMut(TextMatch) -> bool) {
    let needle_bytes = needle.as_bytes();
    let bytes = text.as_bytes();
    if needle_bytes.is_empty() || bytes.len() < needle_bytes.len() {
        return;
    }
    let first = needle_bytes[0];
    let first_is_alpha = first.is_ascii_alphabetic();
    let lower = first.to_ascii_lowercase();
    let upper = first.to_ascii_uppercase();
    let mut pos = 0usize;
    while pos + needle_bytes.len() <= bytes.len() {
        let search_limit = bytes.len() - needle_bytes.len() + 1;
        let found = if first_is_alpha {
            memchr::memchr2(lower, upper, &bytes[pos..search_limit])
        } else {
            memchr::memchr(first, &bytes[pos..search_limit])
        };
        let Some(rel) = found else {
            break;
        };
        let start = pos + rel;
        let end = start + needle_bytes.len();
        if bytes[start..end].eq_ignore_ascii_case(needle_bytes)
            && text.is_char_boundary(start)
            && text.is_char_boundary(end)
        {
            if !on_match(TextMatch {
                byte_start: start,
                byte_end: end,
            }) {
                break;
            }
            pos = end;
        } else {
            pos = start + 1;
        }
    }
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

fn floor_char_boundary(text: &str, idx: usize) -> usize {
    let mut pos = idx.min(text.len());
    while pos > 0 && !text.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

/// Converts a UTF-8 byte offset in `text` to a UTF-16 code unit offset (as used by RichEdit).
pub fn byte_to_utf16(text: &str, byte_pos: usize) -> i32 {
    let boundary = floor_char_boundary(text, byte_pos);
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

/// Extracts 1-based line numbers and trimmed snippets for sorted `matches` in a single
/// monotonic O(text.len()) pass without allocating a per-line `Vec` for the whole file.
#[cfg_attr(not(test), allow(dead_code))]
pub fn extract_match_line_infos(
    text: &str,
    matches: &[TextMatch],
    max_snippet_chars: usize,
) -> Vec<MatchLineInfo> {
    if matches.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(matches.len());
    let mut cursor = 0usize;
    let mut line_num = 1usize;
    let mut line_start = 0usize;
    let mut cached_line_end: Option<usize> = None;

    for m in matches {
        let m_start = floor_char_boundary(text, m.byte_start);
        let m_end = floor_char_boundary(text, m.byte_end).max(m_start);
        if m_start < line_start {
            cursor = 0;
            line_num = 1;
            line_start = 0;
            cached_line_end = None;
        }
        while cursor < m_start {
            if let Some(rel) = memchr::memchr(b'\n', &bytes[cursor..m_start]) {
                cursor += rel + 1;
                line_num += 1;
                line_start = cursor;
                cached_line_end = None;
            } else {
                cursor = m_start;
                break;
            }
        }
        let end_probe = m_end.saturating_sub(usize::from(m_end > m_start));
        let snippet = if bytes[m_start..end_probe].contains(&b'\n') {
            compact_preview(&text[m_start..m_end], max_snippet_chars)
        } else {
            let line_end = match cached_line_end {
                Some(end) => end,
                None => {
                    let end = memchr::memchr(b'\n', &bytes[line_start..])
                        .map_or(bytes.len(), |rel| line_start + rel);
                    cached_line_end = Some(end);
                    end
                }
            };
            text[line_start..line_end]
                .trim()
                .chars()
                .take(max_snippet_chars)
                .collect()
        };
        out.push(MatchLineInfo {
            line: line_num,
            snippet,
        });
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
                whole_word: false,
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
                whole_word: false,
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
                whole_word: false,
            },
        );
        assert!(err.is_err());

        let q = CompiledQuery::compile(
            r"^",
            SearchOptions {
                match_case: true,
                regex: true,
                whole_word: false,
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
            whole_word: false,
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

    #[test]
    fn find_all_bounded_1mib_and_8mib_dense_matches() {
        let q = CompiledQuery::compile(
            "a",
            SearchOptions {
                match_case: true,
                regex: false,
                whole_word: false,
            },
        )
        .unwrap();

        let one_mib = "a".repeat(1024 * 1024);
        let bounded_1m = q.find_all_bounded(&one_mib, 2000);
        assert_eq!(bounded_1m.matches.len(), 2000);
        assert!(bounded_1m.matches.capacity() <= 2048);
        assert_eq!(bounded_1m.total, 1_048_576);
        assert!(bounded_1m.truncated);
        assert_eq!(
            bounded_1m.matches[0],
            TextMatch {
                byte_start: 0,
                byte_end: 1
            }
        );
        assert_eq!(
            bounded_1m.matches[1999],
            TextMatch {
                byte_start: 1999,
                byte_end: 2000
            }
        );

        let eight_mib = "a".repeat(8 * 1024 * 1024);
        let bounded_8m = q.find_all_bounded(&eight_mib, 2000);
        assert_eq!(bounded_8m.matches.len(), 2000);
        assert!(bounded_8m.matches.capacity() <= 2048);
        assert_eq!(bounded_8m.total, 8_388_608);
        assert!(bounded_8m.truncated);

        // Zero retention still counts exact total without allocation.
        let bounded_zero = q.find_all_bounded(&one_mib, 0);
        assert!(bounded_zero.matches.is_empty());
        assert_eq!(bounded_zero.matches.capacity(), 0);
        assert_eq!(bounded_zero.total, 1_048_576);
        assert!(bounded_zero.truncated);

        // Non-truncated case.
        let small = q.find_all_bounded("aba", 2000);
        assert_eq!(small.matches.len(), 2);
        assert_eq!(small.total, 2);
        assert!(!small.truncated);
    }

    #[test]
    fn for_each_match_covers_all_modes_and_ascii_ci_fallback() {
        let text = "Alpha café ALPHA 😀 alpha";
        // Explicit ASCII CI fallback (ci_regex: None)
        let ascii_ci = CompiledQuery::Literal {
            needle: "alpha".to_owned(),
            match_case: false,
            whole_word: false,
            ci_regex: None,
        };
        let mut collected = Vec::new();
        ascii_ci.for_each_match(text, |m| {
            collected.push(m);
            true
        });
        assert_eq!(collected.len(), 3);
        assert_eq!(
            &text[collected[0].byte_start..collected[0].byte_end],
            "Alpha"
        );
        assert_eq!(
            &text[collected[1].byte_start..collected[1].byte_end],
            "ALPHA"
        );
        assert_eq!(
            &text[collected[2].byte_start..collected[2].byte_end],
            "alpha"
        );

        // Early stop after 2 matches
        let mut early = Vec::new();
        ascii_ci.for_each_match(text, |m| {
            early.push(m);
            early.len() < 2
        });
        assert_eq!(early.len(), 2);

        // Non-alpha first byte in ASCII CI fallback & multi-byte boundary safety
        let punct_ci = CompiledQuery::Literal {
            needle: "1a".to_owned(),
            match_case: false,
            whole_word: false,
            ci_regex: None,
        };
        assert_eq!(punct_ci.find_all("1A 1a 2a").len(), 2);

        // Compiled CI regex mode
        let ci_re = CompiledQuery::compile(
            "alpha",
            SearchOptions {
                match_case: false,
                regex: false,
                whole_word: false,
            },
        )
        .unwrap();
        assert_eq!(ci_re.find_all(text), collected);
    }

    #[test]
    fn find_from_and_find_relative_wraparound_zero_length_and_unicode() {
        // Unicode + wraparound forward & backward
        let doc = "😀 alpha βeta 😀 alpha";
        let q = CompiledQuery::compile(
            "alpha",
            SearchOptions {
                match_case: true,
                regex: false,
                whole_word: false,
            },
        )
        .unwrap();
        let first_alpha = doc.find("alpha").unwrap();
        let second_alpha = doc.rfind("alpha").unwrap();

        assert_eq!(
            q.find_relative(doc, 0, 0, true),
            Some((
                TextMatch {
                    byte_start: first_alpha,
                    byte_end: first_alpha + 5,
                },
                1,
                2
            ))
        );
        // Forward from end of first match finds second match.
        assert_eq!(
            q.find_relative(doc, first_alpha, first_alpha + 5, true),
            Some((
                TextMatch {
                    byte_start: second_alpha,
                    byte_end: second_alpha + 5,
                },
                2,
                2
            ))
        );
        // Forward from end of second match wraps to first match.
        assert_eq!(
            q.find_relative(doc, second_alpha, second_alpha + 5, true),
            Some((
                TextMatch {
                    byte_start: first_alpha,
                    byte_end: first_alpha + 5,
                },
                1,
                2
            ))
        );
        // Backward from start wraps to last match.
        assert_eq!(
            q.find_relative(doc, first_alpha, first_alpha, false),
            Some((
                TextMatch {
                    byte_start: second_alpha,
                    byte_end: second_alpha + 5,
                },
                2,
                2
            ))
        );
        // Backward from second match finds first match.
        assert_eq!(
            q.find_relative(doc, second_alpha, second_alpha + 5, false),
            Some((
                TextMatch {
                    byte_start: first_alpha,
                    byte_end: first_alpha + 5,
                },
                1,
                2
            ))
        );

        // Zero-length regex (`^`) with Unicode lines
        let zq = CompiledQuery::compile(
            r"^",
            SearchOptions {
                match_case: true,
                regex: true,
                whole_word: false,
            },
        )
        .unwrap();
        let zdoc = "😀\nβ\nc";
        let line2 = zdoc.find('β').unwrap();
        let line3 = zdoc.find('c').unwrap();
        assert_eq!(
            zq.find_from(zdoc, line2),
            Some((
                TextMatch {
                    byte_start: line2,
                    byte_end: line2,
                },
                2,
                3
            ))
        );
        // Forward relative at zero-length match skips current position and advances to line 3.
        assert_eq!(
            zq.find_relative(zdoc, line2, line2, true),
            Some((
                TextMatch {
                    byte_start: line3,
                    byte_end: line3,
                },
                3,
                3
            ))
        );
        // Forward relative from last zero-length match wraps to match 1.
        assert_eq!(
            zq.find_relative(zdoc, line3, line3, true),
            Some((
                TextMatch {
                    byte_start: 0,
                    byte_end: 0,
                },
                1,
                3
            ))
        );
    }

    #[test]
    fn replace_all_bounded_enforces_limit_and_expands_regex_captures() {
        // Literal expansion exceeding small limit
        let lit = CompiledQuery::compile(
            "x",
            SearchOptions {
                match_case: true,
                regex: false,
                whole_word: false,
            },
        )
        .unwrap();
        let huge_rep = "y".repeat(1000);
        assert_eq!(
            lit.replace_all_bounded("x x", &huge_rep, 64),
            Err(ReplaceLimitError { limit_utf16: 64 })
        );
        // Surrogate pairs count 2 UTF-16 code units each: "😀😀" = 4 units.
        assert_eq!(
            lit.replace_all_bounded("x", "😀😀", 3),
            Err(ReplaceLimitError { limit_utf16: 3 })
        );
        assert_eq!(
            lit.replace_all_bounded("x", "😀😀", 4),
            Ok((1, "😀😀".to_owned()))
        );
        // Zero matches still respects output UTF-16 limit.
        assert_eq!(
            lit.replace_all_bounded("abcdef", "z", 5),
            Err(ReplaceLimitError { limit_utf16: 5 })
        );
        assert_eq!(
            lit.replace_all_bounded("abcdef", "z", 6),
            Ok((0, "abcdef".to_owned()))
        );

        // Regex captures: $0, $1, ${name}, $$, escapes \n \r \t \\ \$
        let re = CompiledQuery::compile(
            r"(?P<key>\w+)=(\d+)",
            SearchOptions {
                match_case: true,
                regex: true,
                whole_word: false,
            },
        )
        .unwrap();
        let src = "foo=12 bar=34";
        let tpl = r"$0 -> ${key}:$2\t$$\n\\\$";
        let hits = re.find_all(src);
        let expected_first = re.expand_replacement(src, hits[0], tpl);
        assert_eq!(expected_first, "foo=12 -> foo:12\t$\n\\$");

        let (count, out) = re.replace_all_bounded(src, tpl, 200).unwrap();
        assert_eq!(count, 2);
        assert_eq!(out, "foo=12 -> foo:12\t$\n\\$ bar=34 -> bar:34\t$\n\\$");
        assert_eq!(re.replace_all(src, tpl), (count, out.clone()));

        // Oversized regex capture expansion rejected before exceeding limit.
        let out_u16 = out.encode_utf16().count();
        assert_eq!(
            re.replace_all_bounded(src, tpl, out_u16 - 1),
            Err(ReplaceLimitError {
                limit_utf16: out_u16 - 1
            })
        );
        // Huge $0 capture rejected even with tiny template
        let big_src = "a".repeat(5000);
        let big_re = CompiledQuery::compile(
            r"a+",
            SearchOptions {
                match_case: true,
                regex: true,
                whole_word: false,
            },
        )
        .unwrap();
        assert_eq!(
            big_re.replace_all_bounded(&big_src, "$0", 100),
            Err(ReplaceLimitError { limit_utf16: 100 })
        );
    }

    #[test]
    fn extract_match_line_infos_handles_lf_crlf_and_multiline_matches() {
        assert!(extract_match_line_infos("hello", &[], 120).is_empty());

        let crlf_doc = "  first line  \r\nsecond hit one hit two\r\n  third 😀 line\r\n";
        let q = CompiledQuery::compile(
            "hit",
            SearchOptions {
                match_case: true,
                regex: false,
                whole_word: false,
            },
        )
        .unwrap();
        let hits = q.find_all(crlf_doc);
        assert_eq!(hits.len(), 2);
        let infos = extract_match_line_infos(crlf_doc, &hits, 140);
        assert_eq!(
            infos,
            vec![
                MatchLineInfo {
                    line: 2,
                    snippet: "second hit one hit two".to_owned(),
                },
                MatchLineInfo {
                    line: 2,
                    snippet: "second hit one hit two".to_owned(),
                },
            ]
        );

        // Multi-line LF doc with trimming, truncation, multi-line match, and trailing EOF match.
        let lf_doc = "   alpha   \n  beta match\n  gamma match  \n";
        let multi_q = CompiledQuery::compile(
            r"match\n  gamma",
            SearchOptions {
                match_case: true,
                regex: true,
                whole_word: false,
            },
        )
        .unwrap();
        let multi_hits = multi_q.find_all(lf_doc);
        assert_eq!(multi_hits.len(), 1);
        let multi_infos = extract_match_line_infos(lf_doc, &multi_hits, 40);
        assert_eq!(
            multi_infos,
            vec![MatchLineInfo {
                line: 2,
                snippet: "match ↵   gamma".to_owned(),
            }]
        );

        let line_q = CompiledQuery::compile(
            r"(alpha|gamma|^\z)",
            SearchOptions {
                match_case: true,
                regex: true,
                whole_word: false,
            },
        )
        .unwrap();
        let line_hits = line_q.find_all(lf_doc);
        let trunc_infos = extract_match_line_infos(lf_doc, &line_hits, 5);
        assert_eq!(
            trunc_infos,
            vec![
                MatchLineInfo {
                    line: 1,
                    snippet: "alpha".to_owned(),
                },
                MatchLineInfo {
                    line: 3,
                    snippet: "gamma".to_owned(),
                },
                MatchLineInfo {
                    line: 4,
                    snippet: String::new(),
                },
            ]
        );
    }

    #[test]
    fn bl014_whole_word_matching_unicode_literal_regex_and_replace() {
        let doc = "foo foobar bar_foo (foo) café cafés café!";
        let q_cs = CompiledQuery::compile(
            "foo",
            SearchOptions {
                match_case: true,
                regex: false,
                whole_word: true,
            },
        )
        .unwrap();
        let hits = q_cs.find_all(doc);
        assert_eq!(hits.len(), 2);
        assert_eq!(&doc[hits[0].byte_start..hits[0].byte_end], "foo");
        assert_eq!(hits[0].byte_start, 0);
        assert_eq!(&doc[hits[1].byte_start..hits[1].byte_end], "foo");
        assert!(q_cs.matches_range(doc, hits[0]));
        assert!(!q_cs.matches_range(
            doc,
            TextMatch {
                byte_start: 4,
                byte_end: 7,
            }
        ));

        let (count, replaced) = q_cs.replace_all(doc, "qux");
        assert_eq!(count, 2);
        assert_eq!(replaced, "qux foobar bar_foo (qux) café cafés café!");

        // Unicode whole-word matching (case-insensitive)
        let q_uni = CompiledQuery::compile(
            "CAFÉ",
            SearchOptions {
                match_case: false,
                regex: false,
                whole_word: true,
            },
        )
        .unwrap();
        let uni_hits = q_uni.find_all(doc);
        assert_eq!(uni_hits.len(), 2); // "café" and "café!", NOT "cafés"

        // Regex whole-word matching
        let q_re = CompiledQuery::compile(
            "foo|café",
            SearchOptions {
                match_case: true,
                regex: true,
                whole_word: true,
            },
        )
        .unwrap();
        assert_eq!(q_re.find_all(doc).len(), 4);
    }

    #[test]
    fn bl023_find_and_replace_in_selection_range() {
        let doc = "foo bar foo baz foo";
        let q = CompiledQuery::compile("foo", SearchOptions::default()).unwrap();
        // Restrict to "bar foo baz" (bytes 4..15)
        let (m, idx, total) = q.find_relative_in_range(doc, 4, 15, 4, 4, true).unwrap();
        assert_eq!((idx, total), (1, 1));
        assert_eq!((m.byte_start, m.byte_end), (8, 11));

        let all = q.find_all_bounded_in_range(doc, 4, 15, 100);
        assert_eq!(all.total, 1);
        assert_eq!(all.matches[0].byte_start, 8);

        let (count, replaced, new_end) = q
            .replace_all_bounded_in_range(doc, 4, 15, "QUUX", 10_000)
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(replaced, "foo bar QUUX baz foo");
        assert_eq!(&replaced[4..new_end], "bar QUUX baz");
    }
}
