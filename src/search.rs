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
pub(crate) fn is_whole_word_match(text: &str, byte_start: usize, byte_end: usize) -> bool {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchLineInfo {
    pub line: usize,
    pub snippet: String,
}

pub struct EndAnchorGuard {
    has_text_end_anchor: bool,
    has_crlf_end_anchor: bool,
    no_end_re: Option<Regex>,
    no_text_end_re: Option<Regex>,
    word_no_end_re: Option<Regex>,
    word_no_text_end_re: Option<Regex>,
}

impl EndAnchorGuard {
    fn can_short_circuit_newline(&self, text: &str, range_end: usize) -> bool {
        !self.has_text_end_anchor
            && !self.has_crlf_end_anchor
            && text.as_bytes().get(range_end) == Some(&b'\n')
    }

    fn fallback_re(&self, at_newline: bool, is_word: bool) -> Option<&Regex> {
        if at_newline && !self.has_crlf_end_anchor {
            if is_word {
                self.word_no_text_end_re.as_ref()
            } else {
                self.no_text_end_re.as_ref()
            }
        } else if is_word {
            self.word_no_end_re.as_ref()
        } else {
            self.no_end_re.as_ref()
        }
    }
}

pub enum CompiledQuery {
    Literal {
        needle: String,
        match_case: bool,
        whole_word: bool,
        ci_regex: Option<Regex>,
    },
    Regex {
        re: Regex,
        word_re: Option<Regex>,
        whole_word: bool,
        end_anchor: Option<Box<EndAnchorGuard>>,
    },
}

impl CompiledQuery {
    pub fn compile(pattern: &str, options: SearchOptions) -> Result<Self, String> {
        if pattern.is_empty() {
            return Err("Search pattern is empty".into());
        }
        if options.regex {
            let build = |pat: &str| {
                RegexBuilder::new(pat)
                    .case_insensitive(!options.match_case)
                    .multi_line(true)
                    .size_limit(REGEX_SIZE_LIMIT)
                    .build()
            };
            let re = build(pattern).map_err(|err| format_regex_error(&err))?;
            let word_re = if options.whole_word {
                build(&format!(r"(?:\b(?:{pattern})\b)")).ok()
            } else {
                None
            };
            let analysis = analyze_end_anchors(pattern);
            let end_anchor = if analysis.has_end_anchor {
                let no_end_re = build(&analysis.no_end_pattern).ok();
                let word_no_end_re = if options.whole_word {
                    build(&format!(r"(?:\b(?:{})\b)", analysis.no_end_pattern)).ok()
                } else {
                    None
                };
                let (no_text_end_re, word_no_text_end_re) = if analysis.has_text_end_anchor {
                    let base = build(&analysis.no_text_end_pattern).ok();
                    let word = if options.whole_word {
                        build(&format!(r"(?:\b(?:{})\b)", analysis.no_text_end_pattern)).ok()
                    } else {
                        None
                    };
                    (base, word)
                } else {
                    (None, None)
                };
                Some(Box::new(EndAnchorGuard {
                    has_text_end_anchor: analysis.has_text_end_anchor,
                    has_crlf_end_anchor: analysis.has_crlf_end_anchor,
                    no_end_re,
                    no_text_end_re,
                    word_no_end_re,
                    word_no_text_end_re,
                }))
            } else {
                None
            };
            Ok(Self::Regex {
                re,
                word_re,
                whole_word: options.whole_word,
                end_anchor,
            })
        } else {
            let ci_regex = if options.match_case || pattern.is_ascii() {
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
        matches!(self, Self::Regex { .. })
    }

    /// Streams all non-overlapping matches in `text` without allocating a match vector.
    /// Stops early if `on_match` returns `false`.
    fn for_each_match(&self, text: &str, on_match: impl FnMut(TextMatch) -> bool) {
        self.for_each_match_in_range(text, 0, text.len(), on_match);
    }

    /// Streams all non-overlapping matches contained within `range_start..range_end`.
    /// Lookbehind context before `range_start` and the `whole_word` check inspect the full
    /// `text`, while regex matching stops at `range_end` so greedy patterns stay bounded.
    pub fn for_each_match_in_range(
        &self,
        text: &str,
        range_start: usize,
        range_end: usize,
        mut on_match: impl FnMut(TextMatch) -> bool,
    ) {
        let s = range_start.min(text.len());
        let e = range_end.max(s).min(text.len());
        if !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            return;
        }
        match self {
            Self::Regex {
                re,
                word_re,
                whole_word,
                end_anchor,
            } => regex_for_each_in_range(
                re,
                word_re.as_ref(),
                text,
                s,
                e,
                *whole_word,
                end_anchor.as_deref(),
                &mut on_match,
            ),
            Self::Literal {
                ci_regex: Some(re),
                whole_word,
                ..
            } => regex_for_each_in_range(re, None, text, s, e, *whole_word, None, &mut on_match),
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
                let mut pos = s;
                while pos + needle.len() <= e {
                    let Some(found) = finder.find(&bytes[pos..e]) else {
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
            } => ascii_ci_for_each_in_range(text, needle, s, e, *whole_word, &mut on_match),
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
    pub fn find_all_bounded(&self, text: &str, max_retained: usize) -> BoundedMatches {
        self.find_all_bounded_in_range(text, 0, text.len(), max_retained)
    }

    /// Streams matches restricted to `byte_range = (range_start, range_end)`.
    pub fn find_all_bounded_in_range(
        &self,
        text: &str,
        range_start: usize,
        range_end: usize,
        max_retained: usize,
    ) -> BoundedMatches {
        let mut matches = Vec::with_capacity(max_retained.min(2048));
        let mut total = 0usize;
        self.for_each_match_in_range(text, range_start, range_end, |m| {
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
        let from = from_byte.clamp(s, e);
        let mut total = 0usize;
        let mut first: Option<TextMatch> = None;
        let mut chosen: Option<(TextMatch, usize)> = None;
        self.for_each_match_in_range(text, s, e, |m| {
            total += 1;
            if first.is_none() {
                first = Some(m);
            }
            if chosen.is_none() && m.byte_start >= from {
                chosen = Some((m, total));
            }
            true
        });
        chosen
            .or_else(|| first.map(|m| (m, 1)))
            .map(|(m, idx)| (m, idx, total))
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
        let c_start = caret_start.clamp(s, e);
        let c_end = caret_end.clamp(s, e);
        let mut total = 0usize;
        let mut first: Option<TextMatch> = None;
        let mut last: Option<TextMatch> = None;
        let mut chosen: Option<(TextMatch, usize)> = None;
        self.for_each_match_in_range(text, s, e, |m| {
            total += 1;
            if first.is_none() {
                first = Some(m);
            }
            last = Some(m);
            if forward {
                if chosen.is_none()
                    && m.byte_start >= c_end
                    && !(m.byte_start == m.byte_end && m.byte_start == c_start)
                {
                    chosen = Some((m, total));
                }
            } else if m.byte_start < c_start {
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

    /// Replaces all matches strictly within `range_start..range_end`, returning
    /// `(count, new_full_text, new_range_end_byte)`.
    #[cfg(test)]
    pub fn replace_all_bounded_in_range(
        &self,
        text: &str,
        range_start: usize,
        range_end: usize,
        replacement: &str,
        max_utf16_units: usize,
    ) -> Result<(usize, String, usize), ReplaceLimitError> {
        let (count, out, new_end) = self.replace_all_bounded_in_range_opt(
            text,
            range_start,
            range_end,
            replacement,
            max_utf16_units,
        )?;
        Ok((count, out.unwrap_or_else(|| text.to_owned()), new_end))
    }

    /// Like `replace_all_bounded_in_range`, returning `None` for the output string when
    /// `count == 0` so large documents are not cloned unnecessarily.
    pub fn replace_all_bounded_in_range_opt(
        &self,
        text: &str,
        range_start: usize,
        range_end: usize,
        replacement: &str,
        max_utf16_units: usize,
    ) -> Result<(usize, Option<String>, usize), ReplaceLimitError> {
        let s = range_start.min(text.len());
        let e = range_end.max(s).min(text.len());
        if !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            return Ok((0, None, e));
        }
        self.replace_all_impl(text, s, e, replacement, Some(max_utf16_units))
    }

    /// Finds the first match at or after `from_byte`, wrapping to the start of `text`.
    /// Returns `(matched_range, 1_based_match_index, total_match_count)`.
    pub fn find_from(&self, text: &str, from_byte: usize) -> Option<(TextMatch, usize, usize)> {
        self.find_from_in_range(text, 0, text.len(), from_byte)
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
        self.find_relative_in_range(text, 0, text.len(), caret_start, caret_end, forward)
    }

    /// Returns true if `range` is an exact match for this query in `text`.
    #[cfg(test)]
    pub fn matches_range(&self, text: &str, range: TextMatch) -> bool {
        self.matches_range_in_bounds(text, text.len(), range)
    }

    /// Returns true if `range` is an exact match for this query when regex scanning stops at
    /// `range_end` (matching `for_each_match_in_range`), while `whole_word` still checks full `text`.
    pub fn matches_range_in_bounds(&self, text: &str, range_end: usize, range: TextMatch) -> bool {
        let bound = range_end.min(text.len());
        if range.byte_start > range.byte_end || range.byte_end > bound {
            return false;
        }
        if !text.is_char_boundary(range.byte_start)
            || !text.is_char_boundary(range.byte_end)
            || !text.is_char_boundary(bound)
        {
            return false;
        }
        let whole_word = match self {
            Self::Regex { whole_word, .. } | Self::Literal { whole_word, .. } => *whole_word,
        };
        if whole_word && !is_whole_word_match(text, range.byte_start, range.byte_end) {
            return false;
        }
        let haystack = &text[..bound];
        match self {
            Self::Regex {
                re,
                word_re,
                end_anchor,
                ..
            } => {
                let exact = |regex: &Regex, is_word: bool| {
                    let matched = regex.find_at(haystack, range.byte_start).is_some_and(|m| {
                        m.start() == range.byte_start && m.end() == range.byte_end
                    });
                    if matched {
                        let Some(guard) = end_anchor.as_deref() else {
                            return true;
                        };
                        if range.byte_end < bound || bound == text.len() {
                            return true;
                        }
                        if guard.can_short_circuit_newline(text, bound) {
                            return true;
                        }
                        if regex.find_at(text, range.byte_start).is_some_and(|fm| {
                            fm.start() == range.byte_start && fm.end() == range.byte_end
                        }) {
                            return true;
                        }
                        let at_newline = text.as_bytes()[bound] == b'\n';
                        return guard
                            .fallback_re(at_newline, is_word)
                            .and_then(|fb| fb.find_at(haystack, range.byte_start))
                            .is_some_and(|fm| {
                                fm.start() == range.byte_start && fm.end() == range.byte_end
                            });
                    }
                    // When an end-anchor branch falsely won on `haystack` (e.g. `foo$|f` on
                    // `"foobar"` `0..3`), check whether the boundary-stripped fallback matches
                    // this exact shorter span.
                    if bound < text.len() {
                        if let Some(guard) = end_anchor.as_deref() {
                            if !guard.can_short_circuit_newline(text, bound) {
                                let at_newline = text.as_bytes()[bound] == b'\n';
                                return guard
                                    .fallback_re(at_newline, is_word)
                                    .and_then(|fb| fb.find_at(haystack, range.byte_start))
                                    .is_some_and(|fm| {
                                        fm.start() == range.byte_start && fm.end() == range.byte_end
                                    });
                            }
                        }
                    }
                    false
                };
                exact(re, false) || word_re.as_ref().is_some_and(|wre| exact(wre, true))
            }
            Self::Literal {
                ci_regex: Some(re), ..
            } => re
                .find_at(haystack, range.byte_start)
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
                ..
            } => text[range.byte_start..range.byte_end].eq_ignore_ascii_case(needle),
        }
    }

    /// Expands `replacement` for a single match at `range` in `text`.
    /// In regex mode, supports `$0`, `$1`, `${name}`, `$$`, and escape sequences `\n`, `\r`, `\t`, `\\`, `\$`.
    #[cfg(test)]
    pub fn expand_replacement(&self, text: &str, range: TextMatch, replacement: &str) -> String {
        self.expand_replacement_in_bounds(text, text.len(), range, replacement)
    }

    /// Like `expand_replacement`, with regex capturing bounded to `&text[..range_end]`.
    pub fn expand_replacement_in_bounds(
        &self,
        text: &str,
        range_end: usize,
        range: TextMatch,
        replacement: &str,
    ) -> String {
        let bound = range_end.min(text.len());
        let haystack = if text.is_char_boundary(bound) {
            &text[..bound]
        } else {
            text
        };
        match self {
            Self::Literal { .. } => replacement.to_owned(),
            Self::Regex {
                re,
                word_re,
                end_anchor,
                ..
            } => {
                let template = prepare_regex_replacement(replacement);
                let exact_caps = |regex: &Regex| {
                    regex
                        .captures_at(haystack, range.byte_start)
                        .filter(|caps| {
                            caps.get(0).is_some_and(|m| {
                                m.start() == range.byte_start && m.end() == range.byte_end
                            })
                        })
                };
                let fallback_caps = |is_word: bool| {
                    if bound >= text.len() {
                        return None;
                    }
                    let guard = end_anchor.as_deref()?;
                    if guard.can_short_circuit_newline(text, bound) {
                        return None;
                    }
                    let at_newline = text.as_bytes()[bound] == b'\n';
                    guard.fallback_re(at_newline, is_word).and_then(exact_caps)
                };
                let caps = exact_caps(re)
                    .or_else(|| word_re.as_ref().and_then(exact_caps))
                    .or_else(|| fallback_caps(false))
                    .or_else(|| fallback_caps(true))
                    .or_else(|| re.captures_at(haystack, range.byte_start));
                if let Some(caps) = caps {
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
        let (count, out, _) = self
            .replace_all_impl(text, 0, text.len(), replacement, None)
            .expect("unbounded replace_all cannot exceed UTF-16 limit");
        (count, out.unwrap_or_else(|| text.to_owned()))
    }

    /// Replaces all non-overlapping occurrences in `text`, checking cumulative UTF-16 code
    /// units before appending each segment/expansion so oversized outputs fail fast without
    /// allocating past `max_utf16_units`.
    #[cfg(test)]
    pub fn replace_all_bounded(
        &self,
        text: &str,
        replacement: &str,
        max_utf16_units: usize,
    ) -> Result<(usize, String), ReplaceLimitError> {
        let (count, out) = self.replace_all_bounded_opt(text, replacement, max_utf16_units)?;
        Ok((count, out.unwrap_or_else(|| text.to_owned())))
    }

    /// Like `replace_all_bounded`, returning `None` for the output string when `count == 0`
    /// so large documents are not cloned unnecessarily.
    pub fn replace_all_bounded_opt(
        &self,
        text: &str,
        replacement: &str,
        max_utf16_units: usize,
    ) -> Result<(usize, Option<String>), ReplaceLimitError> {
        let (count, out, _) =
            self.replace_all_impl(text, 0, text.len(), replacement, Some(max_utf16_units))?;
        Ok((count, out))
    }

    fn replace_all_impl(
        &self,
        text: &str,
        range_start: usize,
        range_end: usize,
        replacement: &str,
        max_utf16_units: Option<usize>,
    ) -> Result<(usize, Option<String>, usize), ReplaceLimitError> {
        let initial_cap = match max_utf16_units {
            Some(limit) => text.len().min(limit.saturating_mul(3)),
            None => text.len(),
        };
        let mut out: Option<String> = None;
        let mut used_u16 = 0usize;
        let mut count = 0usize;
        let mut last_end = 0usize;

        match self {
            Self::Regex {
                re,
                word_re,
                whole_word,
                end_anchor,
            } => {
                let haystack = &text[..range_end];
                let guard = end_anchor.as_deref();
                let mut parsed_template: Option<(String, Vec<ReplSegment>)> = None;
                let mut cached_word: Option<Option<regex::Captures<'_>>> = None;
                let mut pos = range_start;
                while pos <= range_end {
                    let Some(mut caps) = re.captures_at(haystack, pos) else {
                        break;
                    };
                    let Some(mut m) = caps.get(0) else {
                        break;
                    };
                    if let Some(guard) = guard {
                        if m.end() == range_end && range_end < text.len() {
                            match check_end_anchor_caps(
                                re,
                                guard,
                                false,
                                text,
                                haystack,
                                range_end,
                                m.start(),
                                m.end(),
                            ) {
                                EndAnchorCaps::Accept => {}
                                EndAnchorCaps::Replace(fc) => {
                                    m = fc.get(0).unwrap();
                                    caps = fc;
                                }
                                EndAnchorCaps::Break => break,
                                EndAnchorCaps::Jump(next) => {
                                    pos = next;
                                    continue;
                                }
                                EndAnchorCaps::Step => {
                                    if m.start() < range_end {
                                        let step = text[m.start()..]
                                            .chars()
                                            .next()
                                            .map_or(1, char::len_utf8);
                                        pos = m.start() + step;
                                        continue;
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    if *whole_word && !is_whole_word_match(text, m.start(), m.end()) {
                        let word_hit = word_re.as_ref().and_then(|wre| {
                            let stale = match &cached_word {
                                None => true,
                                Some(Some(wc)) => wc.get(0).is_none_or(|wm| wm.start() < m.start()),
                                Some(None) => false,
                            };
                            if stale {
                                cached_word = Some(wre.captures_at(haystack, m.start()));
                            }
                            let matches_here = cached_word
                                .as_ref()
                                .and_then(Option::as_ref)
                                .and_then(|wc| wc.get(0))
                                .is_some_and(|wm| {
                                    wm.start() == m.start()
                                        && is_whole_word_match(text, wm.start(), wm.end())
                                });
                            if matches_here {
                                cached_word.take().flatten()
                            } else {
                                None
                            }
                        });
                        if let Some(wc) = word_hit {
                            let mut wm = wc.get(0).unwrap();
                            let mut wc = wc;
                            let mut word_ok = true;
                            if let (Some(guard), Some(wre)) = (guard, word_re.as_ref()) {
                                if wm.end() == range_end && range_end < text.len() {
                                    match check_end_anchor_caps(
                                        wre,
                                        guard,
                                        true,
                                        text,
                                        haystack,
                                        range_end,
                                        wm.start(),
                                        wm.end(),
                                    ) {
                                        EndAnchorCaps::Accept => {}
                                        EndAnchorCaps::Replace(fc) => {
                                            let fm = fc.get(0).unwrap();
                                            if is_whole_word_match(text, fm.start(), fm.end()) {
                                                wm = fm;
                                                wc = fc;
                                            } else {
                                                word_ok = false;
                                            }
                                        }
                                        EndAnchorCaps::Break
                                        | EndAnchorCaps::Jump(_)
                                        | EndAnchorCaps::Step => {
                                            word_ok = false;
                                        }
                                    }
                                }
                            }
                            if word_ok {
                                m = wm;
                                caps = wc;
                            } else if m.start() < range_end {
                                let step =
                                    text[m.start()..].chars().next().map_or(1, char::len_utf8);
                                pos = m.start() + step;
                                continue;
                            } else {
                                break;
                            }
                        } else if m.start() < range_end {
                            let step = text[m.start()..].chars().next().map_or(1, char::len_utf8);
                            pos = m.start() + step;
                            continue;
                        } else {
                            break;
                        }
                    }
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
                    let Some(next_pos) = advance_regex_pos(text, m.start(), m.end(), range_end)
                    else {
                        break;
                    };
                    pos = next_pos;
                }
            }
            Self::Literal { .. } => {
                let mut limit_err: Option<ReplaceLimitError> = None;
                self.for_each_match_in_range(text, range_start, range_end, |m| {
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

        let in_range_tail = &text[last_end..range_end];
        if let Some(limit) = max_utf16_units {
            check_piece_u16(in_range_tail, &mut used_u16, limit)?;
        }
        let after_range = &text[range_end..];
        if let Some(limit) = max_utf16_units {
            check_piece_u16(after_range, &mut used_u16, limit)?;
        }
        let Some(mut buf) = out else {
            return Ok((0, None, range_end));
        };
        buf.push_str(in_range_tail);
        let new_range_end = buf.len();
        buf.push_str(after_range);
        Ok((count, Some(buf), new_range_end))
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

fn advance_regex_pos(text: &str, start: usize, end: usize, range_end: usize) -> Option<usize> {
    if end > start {
        Some(end)
    } else if end < range_end {
        let next = text[end..].chars().next().map_or(1, char::len_utf8);
        Some(end + next)
    } else {
        None
    }
}

/// Advances a monotonic `word_re` cache to `at` and returns the match if it starts at `at`
/// and passes `is_whole_word_match` against `full_text`.
pub(crate) fn cached_word_match<'t>(
    word_re: Option<&Regex>,
    haystack: &'t str,
    full_text: &str,
    at: usize,
    cached: &mut Option<Option<regex::Match<'t>>>,
) -> Option<regex::Match<'t>> {
    let wre = word_re?;
    let stale = match *cached {
        None => true,
        Some(Some(wm)) => wm.start() < at,
        Some(None) => false,
    };
    if stale {
        *cached = Some(wre.find_at(haystack, at));
    }
    cached
        .flatten()
        .filter(|wm| wm.start() == at && is_whole_word_match(full_text, wm.start(), wm.end()))
}

enum EndAnchorCheck<'t> {
    Accept,
    Replace(regex::Match<'t>),
    Break,
    Jump(usize),
    Step,
}

enum EndAnchorCaps<'t> {
    Accept,
    Replace(regex::Captures<'t>),
    Break,
    Jump(usize),
    Step,
}

#[allow(clippy::too_many_arguments)]
fn check_end_anchor_match<'t>(
    re: &Regex,
    guard: &EndAnchorGuard,
    is_word: bool,
    text: &'t str,
    haystack: &'t str,
    range_end: usize,
    m_start: usize,
    m_end: usize,
) -> EndAnchorCheck<'t> {
    if guard.can_short_circuit_newline(text, range_end) {
        return EndAnchorCheck::Accept;
    }
    let full = re.find_at(text, m_start);
    if let Some(fm) = full {
        if fm.start() == m_start && fm.end() == m_end {
            return EndAnchorCheck::Accept;
        }
    }
    let at_newline = text.as_bytes()[range_end] == b'\n';
    let fb = guard
        .fallback_re(at_newline, is_word)
        .and_then(|f| f.find_at(haystack, m_start));
    if let Some(fm) = fb {
        if fm.start() == m_start {
            return EndAnchorCheck::Replace(fm);
        }
    }
    match (full, fb) {
        (None, None) => EndAnchorCheck::Break,
        (Some(fm), None) if fm.start() >= range_end => EndAnchorCheck::Break,
        (Some(fm), Some(fbm)) => {
            let next = fm.start().min(fbm.start());
            if next >= range_end {
                EndAnchorCheck::Break
            } else if next > m_start {
                EndAnchorCheck::Jump(next)
            } else {
                EndAnchorCheck::Step
            }
        }
        (Some(fm), None) if fm.start() > m_start => EndAnchorCheck::Jump(fm.start()),
        (None, Some(fbm)) if fbm.start() > m_start => EndAnchorCheck::Jump(fbm.start()),
        _ => EndAnchorCheck::Step,
    }
}

#[allow(clippy::too_many_arguments)]
fn check_end_anchor_caps<'t>(
    re: &Regex,
    guard: &EndAnchorGuard,
    is_word: bool,
    text: &'t str,
    haystack: &'t str,
    range_end: usize,
    m_start: usize,
    m_end: usize,
) -> EndAnchorCaps<'t> {
    if guard.can_short_circuit_newline(text, range_end) {
        return EndAnchorCaps::Accept;
    }
    let full = re.find_at(text, m_start);
    if let Some(fm) = full {
        if fm.start() == m_start && fm.end() == m_end {
            return EndAnchorCaps::Accept;
        }
    }
    let at_newline = text.as_bytes()[range_end] == b'\n';
    let fb = guard
        .fallback_re(at_newline, is_word)
        .and_then(|f| f.captures_at(haystack, m_start));
    if let Some(fc) = fb {
        let fb_start = fc.get(0).map_or(usize::MAX, |m| m.start());
        if fb_start == m_start {
            return EndAnchorCaps::Replace(fc);
        }
        let next = full.map_or(fb_start, |fm| fm.start().min(fb_start));
        return if next >= range_end {
            EndAnchorCaps::Break
        } else if next > m_start {
            EndAnchorCaps::Jump(next)
        } else {
            EndAnchorCaps::Step
        };
    }
    match full {
        None => EndAnchorCaps::Break,
        Some(fm) if fm.start() >= range_end => EndAnchorCaps::Break,
        Some(fm) if fm.start() > m_start => EndAnchorCaps::Jump(fm.start()),
        Some(_) => EndAnchorCaps::Step,
    }
}

struct EndAnchorAnalysis {
    has_end_anchor: bool,
    has_text_end_anchor: bool,
    has_crlf_end_anchor: bool,
    no_end_pattern: String,
    no_text_end_pattern: String,
}

#[derive(Clone, Copy)]
struct FlagFrame {
    multiline: bool,
    extended: bool,
    crlf: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClassStart {
    AfterOpen,
    AfterCaret,
    Body,
}

/// Scans `pattern` respecting escapes, `\Q...\E`, nested character classes (including leading `]`
/// and `^]`), inline flags `(?...)`, and `(?x)` `#` comments. Produces rewritten variants with
/// end anchors replaced by the never-matching non-capturing group `(?:[^\s\S])`.
fn analyze_end_anchors(pattern: &str) -> EndAnchorAnalysis {
    const NEVER: &str = "(?:[^\\s\\S])";
    let mut frames = vec![FlagFrame {
        multiline: true,
        extended: false,
        crlf: false,
    }];
    let mut class_depth = 0usize;
    let mut class_start = ClassStart::Body;
    let mut in_quote = false;
    let mut has_end_anchor = false;
    let mut has_text_end_anchor = false;
    let mut has_crlf_end_anchor = false;
    let mut no_end_pattern = String::with_capacity(pattern.len());
    let mut no_text_end_pattern = String::with_capacity(pattern.len());

    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quote {
            if ch == '\\' && chars.peek() == Some(&'E') {
                chars.next();
                in_quote = false;
                no_end_pattern.push_str("\\E");
                no_text_end_pattern.push_str("\\E");
            } else {
                no_end_pattern.push(ch);
                no_text_end_pattern.push(ch);
            }
            continue;
        }
        if class_depth > 0 {
            match ch {
                '\\' => {
                    no_end_pattern.push('\\');
                    no_text_end_pattern.push('\\');
                    if let Some(next) = chars.next() {
                        no_end_pattern.push(next);
                        no_text_end_pattern.push(next);
                        if next == 'Q' {
                            in_quote = true;
                        }
                        class_start = ClassStart::Body;
                    }
                }
                '[' => {
                    class_depth += 1;
                    class_start = ClassStart::AfterOpen;
                    no_end_pattern.push('[');
                    no_text_end_pattern.push('[');
                }
                '^' if class_start == ClassStart::AfterOpen => {
                    class_start = ClassStart::AfterCaret;
                    no_end_pattern.push('^');
                    no_text_end_pattern.push('^');
                }
                ']' if class_start != ClassStart::Body => {
                    class_start = ClassStart::Body;
                    no_end_pattern.push(']');
                    no_text_end_pattern.push(']');
                }
                ']' => {
                    class_depth -= 1;
                    no_end_pattern.push(']');
                    no_text_end_pattern.push(']');
                }
                _ => {
                    class_start = ClassStart::Body;
                    no_end_pattern.push(ch);
                    no_text_end_pattern.push(ch);
                }
            }
            continue;
        }

        let current = *frames.last().unwrap();
        if current.extended && ch == '#' {
            no_end_pattern.push('#');
            no_text_end_pattern.push('#');
            for c in chars.by_ref() {
                no_end_pattern.push(c);
                no_text_end_pattern.push(c);
                if c == '\n' {
                    break;
                }
            }
            continue;
        }

        match ch {
            '\\' => match chars.next() {
                Some('Q') => {
                    in_quote = true;
                    no_end_pattern.push_str("\\Q");
                    no_text_end_pattern.push_str("\\Q");
                }
                Some('z' | 'Z') => {
                    has_end_anchor = true;
                    has_text_end_anchor = true;
                    no_end_pattern.push_str(NEVER);
                    no_text_end_pattern.push_str(NEVER);
                }
                Some(next) => {
                    no_end_pattern.push('\\');
                    no_end_pattern.push(next);
                    no_text_end_pattern.push('\\');
                    no_text_end_pattern.push(next);
                }
                None => {
                    no_end_pattern.push('\\');
                    no_text_end_pattern.push('\\');
                }
            },
            '[' => {
                class_depth = 1;
                class_start = ClassStart::AfterOpen;
                no_end_pattern.push('[');
                no_text_end_pattern.push('[');
            }
            '(' => {
                no_end_pattern.push('(');
                no_text_end_pattern.push('(');
                if chars.peek() == Some(&'?') {
                    chars.next();
                    no_end_pattern.push('?');
                    no_text_end_pattern.push('?');
                    let is_flag_char =
                        |c: &char| matches!(c, 'i' | 'm' | 's' | 'u' | 'x' | 'R' | 'U' | '-');
                    if chars.peek().is_some_and(is_flag_char) {
                        let mut updated = current;
                        let mut neg = false;
                        while let Some(&fc) = chars.peek().filter(|c| is_flag_char(c)) {
                            chars.next();
                            no_end_pattern.push(fc);
                            no_text_end_pattern.push(fc);
                            match fc {
                                '-' => neg = true,
                                'm' => updated.multiline = !neg,
                                'x' => updated.extended = !neg,
                                'R' => updated.crlf = !neg,
                                _ => {}
                            }
                        }
                        match chars.peek().copied() {
                            Some(')') => {
                                chars.next();
                                no_end_pattern.push(')');
                                no_text_end_pattern.push(')');
                                *frames.last_mut().unwrap() = updated;
                            }
                            Some(':') => {
                                chars.next();
                                no_end_pattern.push(':');
                                no_text_end_pattern.push(':');
                                frames.push(updated);
                            }
                            _ => frames.push(current),
                        }
                    } else {
                        frames.push(current);
                    }
                } else {
                    frames.push(current);
                }
            }
            ')' => {
                no_end_pattern.push(')');
                no_text_end_pattern.push(')');
                if frames.len() > 1 {
                    frames.pop();
                }
            }
            '$' => {
                has_end_anchor = true;
                if !current.multiline {
                    has_text_end_anchor = true;
                }
                if current.crlf {
                    has_crlf_end_anchor = true;
                }
                no_end_pattern.push_str(NEVER);
                if current.multiline {
                    no_text_end_pattern.push('$');
                } else {
                    no_text_end_pattern.push_str(NEVER);
                }
            }
            _ => {
                no_end_pattern.push(ch);
                no_text_end_pattern.push(ch);
            }
        }
    }

    EndAnchorAnalysis {
        has_end_anchor,
        has_text_end_anchor,
        has_crlf_end_anchor,
        no_end_pattern,
        no_text_end_pattern,
    }
}

/// Conservatively reports whether `pattern` contains an unescaped `$`, `\z`, or `\Z`
/// outside a character class `[...]`, `\Q...\E` literal quote, or `(?x)` comment.
#[cfg(test)]
fn pattern_uses_end_anchor(pattern: &str) -> bool {
    analyze_end_anchors(pattern).has_end_anchor
}

#[allow(clippy::too_many_arguments)]
fn regex_for_each_in_range(
    re: &Regex,
    word_re: Option<&Regex>,
    text: &str,
    range_start: usize,
    range_end: usize,
    whole_word: bool,
    end_anchor: Option<&EndAnchorGuard>,
    on_match: &mut impl FnMut(TextMatch) -> bool,
) {
    let haystack = &text[..range_end];
    let mut cached_word: Option<Option<regex::Match<'_>>> = None;
    let mut pos = range_start;
    while pos <= range_end {
        let Some(mut m) = re.find_at(haystack, pos) else {
            break;
        };
        if let Some(guard) = end_anchor {
            if m.end() == range_end && range_end < text.len() {
                match check_end_anchor_match(
                    re,
                    guard,
                    false,
                    text,
                    haystack,
                    range_end,
                    m.start(),
                    m.end(),
                ) {
                    EndAnchorCheck::Accept => {}
                    EndAnchorCheck::Replace(fm) => {
                        m = fm;
                    }
                    EndAnchorCheck::Break => break,
                    EndAnchorCheck::Jump(next) => {
                        pos = next;
                        continue;
                    }
                    EndAnchorCheck::Step => {
                        if m.start() < range_end {
                            let step = text[m.start()..].chars().next().map_or(1, char::len_utf8);
                            pos = m.start() + step;
                            continue;
                        }
                        break;
                    }
                }
            }
        }
        if whole_word && !is_whole_word_match(text, m.start(), m.end()) {
            if let Some(mut wm) =
                cached_word_match(word_re, haystack, text, m.start(), &mut cached_word)
            {
                let mut word_ok = true;
                if let (Some(guard), Some(wre)) = (end_anchor, word_re) {
                    if wm.end() == range_end && range_end < text.len() {
                        match check_end_anchor_match(
                            wre,
                            guard,
                            true,
                            text,
                            haystack,
                            range_end,
                            wm.start(),
                            wm.end(),
                        ) {
                            EndAnchorCheck::Accept => {}
                            EndAnchorCheck::Replace(fm) => {
                                if is_whole_word_match(text, fm.start(), fm.end()) {
                                    wm = fm;
                                } else {
                                    word_ok = false;
                                }
                            }
                            EndAnchorCheck::Break
                            | EndAnchorCheck::Jump(_)
                            | EndAnchorCheck::Step => {
                                word_ok = false;
                            }
                        }
                    }
                }
                if word_ok {
                    m = wm;
                } else if m.start() < range_end {
                    let step = text[m.start()..].chars().next().map_or(1, char::len_utf8);
                    pos = m.start() + step;
                    continue;
                } else {
                    break;
                }
            } else if m.start() < range_end {
                let step = text[m.start()..].chars().next().map_or(1, char::len_utf8);
                pos = m.start() + step;
                continue;
            } else {
                break;
            }
        }
        if !on_match(TextMatch {
            byte_start: m.start(),
            byte_end: m.end(),
        }) {
            break;
        }
        let Some(next_pos) = advance_regex_pos(text, m.start(), m.end(), range_end) else {
            break;
        };
        pos = next_pos;
    }
}

fn ascii_ci_for_each_in_range(
    text: &str,
    needle: &str,
    range_start: usize,
    range_end: usize,
    whole_word: bool,
    on_match: &mut impl FnMut(TextMatch) -> bool,
) {
    let needle_bytes = needle.as_bytes();
    let bytes = text.as_bytes();
    if needle_bytes.is_empty() || range_end.saturating_sub(range_start) < needle_bytes.len() {
        return;
    }
    let first = needle_bytes[0];
    let first_is_alpha = first.is_ascii_alphabetic();
    let lower = first.to_ascii_lowercase();
    let upper = first.to_ascii_uppercase();
    let mut pos = range_start;
    while pos + needle_bytes.len() <= range_end {
        let search_limit = range_end - needle_bytes.len() + 1;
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
            if whole_word && !is_whole_word_match(text, start, end) {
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
        } else {
            pos = start + 1;
        }
    }
}

/// Converts `\n`, `\r`, `\t`, `\\`, and `\$` escapes in a regex replacement string
/// into characters understood by `regex::Captures::expand`.
fn prepare_regex_replacement(raw: &str) -> String {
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
    let mut breaks = memchr::memchr_iter(b'\r', input.as_bytes()).peekable();
    if breaks.peek().is_none() {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut start = 0;
    for end in breaks {
        out.push_str(&input[start..end]);
        out.push('\n');
        start = end + 1 + usize::from(input.as_bytes().get(end + 1) == Some(&b'\n'));
    }
    out.push_str(&input[start..]);
    out
}

/// Normalizes CRLF and CR line endings in an owned `String` without reallocating when no `\r` exists.
pub fn normalize_newlines_owned(text: String) -> String {
    if memchr::memchr(b'\r', text.as_bytes()).is_none() {
        return text;
    }
    normalize_newlines(&text)
}

/// Converts line endings to CRLF (`\r\n`) for Win32 multi-line EDIT controls in a single pass.
pub fn to_crlf(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut pos = 0;
    let mut out: Option<String> = None;
    while let Some(rel) = memchr::memchr2(b'\r', b'\n', &bytes[pos..]) {
        let at = pos + rel;
        if bytes[at] == b'\r' && bytes.get(at + 1) == Some(&b'\n') {
            if let Some(buf) = out.as_mut() {
                buf.push_str(&input[pos..at + 2]);
            }
            pos = at + 2;
        } else {
            let buf = out.get_or_insert_with(|| {
                let mut s = String::with_capacity(input.len() + 16);
                s.push_str(&input[..pos]);
                s
            });
            buf.push_str(&input[pos..at]);
            buf.push_str("\r\n");
            pos = at + 1;
        }
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&input[pos..]);
            buf
        }
        None => input.to_owned(),
    }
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

/// Returns the greatest UTF-8 char boundary in `text` at or before `byte_pos`.
pub fn floor_char_boundary(text: &str, byte_pos: usize) -> usize {
    let mut boundary = byte_pos.min(text.len());
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    boundary
}

/// Converts a UTF-8 byte offset in `text` to a UTF-16 code unit offset (as used by RichEdit).
pub fn byte_to_utf16(text: &str, byte_pos: usize) -> i32 {
    let boundary = floor_char_boundary(text, byte_pos);
    text[..boundary].encode_utf16().count() as i32
}

/// Monotonic UTF-8 byte offset to UTF-16 code unit cursor (O(N) across sorted offsets).
pub struct Utf16Cursor<'a> {
    text: &'a str,
    byte: usize,
    u16_pos: i32,
    #[cfg(test)]
    scanned: usize,
}

impl<'a> Utf16Cursor<'a> {
    pub const fn new(text: &'a str) -> Self {
        Self {
            text,
            byte: 0,
            u16_pos: 0,
            #[cfg(test)]
            scanned: 0,
        }
    }

    pub fn advance_to(&mut self, byte_pos: usize) -> i32 {
        let clamped = floor_char_boundary(self.text, byte_pos);
        if clamped < self.byte {
            self.byte = 0;
            self.u16_pos = 0;
        }
        if clamped > self.byte {
            #[cfg(test)]
            {
                self.scanned += clamped - self.byte;
            }
            self.u16_pos += self.text[self.byte..clamped].encode_utf16().count() as i32;
            self.byte = clamped;
        }
        self.u16_pos
    }

    #[cfg(test)]
    pub fn scanned_bytes(&self) -> usize {
        self.scanned
    }
}

/// Batch-converts sorted `TextMatch` byte ranges into `(start_u16, end_u16)` pairs in O(N) time.
pub fn matches_to_utf16(text: &str, matches: &[TextMatch]) -> Vec<(i32, i32)> {
    let mut out = Vec::with_capacity(matches.len());
    let mut cursor = Utf16Cursor::new(text);
    for m in matches {
        let start = cursor.advance_to(m.byte_start);
        let end = cursor.advance_to(m.byte_end);
        out.push((start, end));
    }
    out
}

/// Extracts 1-based line numbers and trimmed snippets for sorted `matches` in a single
/// monotonic O(text.len()) pass without allocating a per-line `Vec` for the whole file.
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

// ---------------------------------------------------------------------------
// Live Log / Line Filter (Grep View)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineFilterOptions {
    pub invert: bool,
    pub max_lines: usize,
    pub max_snippet_chars: usize,
}

impl Default for LineFilterOptions {
    fn default() -> Self {
        Self {
            invert: false,
            max_lines: 2_000,
            max_snippet_chars: 240,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilteredLine {
    /// 1-based line number in the full source document.
    pub line: usize,
    /// UTF-8 byte offset of the line start in the full source document.
    pub byte_start: usize,
    /// UTF-8 byte offset of the line end (excluding trailing CR/LF).
    pub byte_end: usize,
    /// Full-document UTF-16 code unit offset of the line start.
    pub utf16_start: i32,
    /// Full-document UTF-16 code unit offset of the line end.
    pub utf16_end: i32,
    /// Display snippet (trailing CR stripped, NUL replaced, capped at `max_snippet_chars`).
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LineFilterResult {
    pub lines: Vec<FilteredLine>,
    /// Total number of lines matching the filter across the scanned range.
    pub total_matching: usize,
    /// Total number of lines scanned in the range.
    pub total_lines: usize,
    /// True when `total_matching > lines.len()`.
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LargeFilteredLine {
    /// Raw file byte offset of the line start.
    pub offset: u64,
    /// Raw file byte length of the line (excluding trailing line ending).
    pub byte_len: usize,
    /// Display snippet (decoded, sanitized, capped at `max_snippet_chars`).
    pub snippet: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LargeFilterResult {
    pub lines: Vec<LargeFilteredLine>,
    pub total_matching: usize,
    pub total_lines: usize,
    pub truncated: bool,
}

/// Returns whether a single line (without trailing newline) passes the filter.
#[inline]
pub fn line_matches(compiled: &CompiledQuery, line: &str, invert: bool) -> bool {
    let mut matched = false;
    compiled.for_each_match_in_range(line, 0, line.len(), |_| {
        matched = true;
        false
    });
    if invert { !matched } else { matched }
}

/// Formats a single line for display in the Line Filter (Grep View) Results drawer.
pub fn truncate_line_snippet(line: &str, max_chars: usize) -> String {
    let cleaned = line.strip_suffix('\r').unwrap_or(line);
    let mut out = String::new();
    let mut chars = cleaned.chars();
    let mut count = 0usize;
    while count < max_chars {
        let Some(ch) = chars.next() else {
            return out;
        };
        match ch {
            '\r' | '\n' => out.push(' '),
            '\t' => out.push_str("    "),
            '\0' => out.push('\u{FFFD}'),
            c => out.push(c),
        }
        count += 1;
    }
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// Streams lines in `range_start..range_end`, retaining at most `options.max_lines` matching
/// lines while preserving true 1-based line numbers and full-document UTF-16 jump coordinates.
/// Does not allocate a per-line `Vec` for the full text.
pub fn filter_lines_streaming(
    compiled: &CompiledQuery,
    text: &str,
    range_start: usize,
    range_end: usize,
    options: LineFilterOptions,
    cancelled: impl Fn() -> bool,
) -> Result<LineFilterResult, std::io::Error> {
    let s = floor_char_boundary(text, range_start);
    let e = floor_char_boundary(text, range_end).max(s);
    if s == e {
        return Ok(LineFilterResult::default());
    }
    let bytes = text.as_bytes();
    let mut line_num = if s > 0 {
        memchr::memchr_iter(b'\n', &bytes[..s]).count() + 1
    } else {
        1
    };
    let mut cursor = s;
    let mut u16_cursor = Utf16Cursor::new(text);
    let mut lines = Vec::new();
    let mut total_matching = 0usize;
    let mut total_lines = 0usize;

    while cursor < e {
        if total_lines & 0x0FFF == 0 && cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Filter cancelled",
            ));
        }
        let next_nl = memchr::memchr(b'\n', &bytes[cursor..e]).map(|rel| cursor + rel);
        let raw_line_end = next_nl.unwrap_or(e);
        let line_end = if raw_line_end > cursor && bytes[raw_line_end - 1] == b'\r' {
            raw_line_end - 1
        } else {
            raw_line_end
        };
        let line_str = &text[cursor..line_end];
        total_lines += 1;
        if line_matches(compiled, line_str, options.invert) {
            total_matching += 1;
            if lines.len() < options.max_lines {
                let utf16_start = u16_cursor.advance_to(cursor);
                let utf16_end = u16_cursor.advance_to(line_end);
                lines.push(FilteredLine {
                    line: line_num,
                    byte_start: cursor,
                    byte_end: line_end,
                    utf16_start,
                    utf16_end,
                    text: truncate_line_snippet(line_str, options.max_snippet_chars),
                });
            }
        }
        match next_nl {
            Some(nl) => {
                cursor = nl + 1;
                line_num += 1;
            }
            None => break,
        }
    }

    Ok(LineFilterResult {
        truncated: total_matching > lines.len(),
        lines,
        total_matching,
        total_lines,
    })
}

#[cfg(test)]
pub fn filter_lines(
    compiled: &CompiledQuery,
    text: &str,
    options: LineFilterOptions,
) -> LineFilterResult {
    filter_lines_in_range(compiled, text, 0, text.len(), options)
}

pub fn filter_lines_in_range(
    compiled: &CompiledQuery,
    text: &str,
    range_start: usize,
    range_end: usize,
    options: LineFilterOptions,
) -> LineFilterResult {
    filter_lines_streaming(compiled, text, range_start, range_end, options, || false)
        .expect("non-cancellable filter_lines cannot be interrupted")
}

#[allow(clippy::too_many_arguments)]
pub fn format_filter_header(
    query: &str,
    options: SearchOptions,
    invert: bool,
    in_selection: bool,
    total_matching: usize,
    shown: usize,
    total_lines: usize,
    truncated: bool,
) -> String {
    let query_preview = compact_preview(query, 60);
    let mode_tag = if options.regex { " (regex)" } else { "" };
    let exclude_tag = if invert { " (exclude)" } else { "" };
    let sel_tag = if in_selection { " (in selection)" } else { "" };
    if truncated {
        format!(
            "Filter lines{exclude_tag}{sel_tag}{mode_tag}: \"{query_preview}\" — {total_matching} of {total_lines} lines (showing first {shown}) · click to jump"
        )
    } else {
        let line_s = if total_lines == 1 { "" } else { "s" };
        format!(
            "Filter lines{exclude_tag}{sel_tag}{mode_tag}: \"{query_preview}\" — {total_matching} of {total_lines} line{line_s} · click to jump"
        )
    }
}

pub fn format_filter_row(line: usize, text: &str) -> String {
    format!("Ln {line:>4} |  {text}")
}

/// Parses a Results drawer header produced by `format_filter_header` (even when marked outdated).
/// Returns `Some(invert)` for Line Filter views and `None` for other result scopes.
pub fn filter_mode_from_header(header: &str) -> Option<bool> {
    let hdr = header.strip_prefix("⚠ Outdated · ").unwrap_or(header);
    if hdr.starts_with("Filter lines (exclude)") {
        Some(true)
    } else if hdr.starts_with("Filter lines") {
        Some(false)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Results drawer formatting helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultsScope<'a> {
    Document,
    Selection,
    AllTabs,
    Folder(&'a str),
}

#[allow(clippy::too_many_arguments)]
pub fn format_results_header(
    scope: ResultsScope<'_>,
    query: &str,
    options: SearchOptions,
    total: usize,
    shown: usize,
    container_count: usize,
    truncated: bool,
    in_progress: bool,
) -> String {
    let preview_limit = match scope {
        ResultsScope::Document | ResultsScope::Selection => 60,
        ResultsScope::AllTabs | ResultsScope::Folder(_) => 50,
    };
    let query_preview = compact_preview(query, preview_limit);
    let mode_tag = if options.regex { " (regex)" } else { "" };
    let plural = if total == 1 { "" } else { "es" };
    let shown_plural = if shown == 1 { "" } else { "es" };
    match scope {
        ResultsScope::Document => {
            if truncated {
                format!(
                    "Find all{mode_tag}: \"{query_preview}\" — {total} matches (showing first {shown}) · click a result to jump"
                )
            } else {
                format!(
                    "Find all{mode_tag}: \"{query_preview}\" — {total} match{plural} · click a result to jump"
                )
            }
        }
        ResultsScope::Selection => {
            if truncated {
                format!(
                    "Find all (in selection){mode_tag}: \"{query_preview}\" — {total} matches (showing first {shown}) · click a result to jump"
                )
            } else {
                format!(
                    "Find all (in selection){mode_tag}: \"{query_preview}\" — {total} match{plural} · click a result to jump"
                )
            }
        }
        ResultsScope::AllTabs => {
            let tab_s = if container_count == 1 { "" } else { "s" };
            if truncated {
                format!(
                    "Find in all tabs{mode_tag}: \"{query_preview}\" — {total} matches (showing first {shown}) in {container_count} tab{tab_s} · click to jump"
                )
            } else {
                format!(
                    "Find in all tabs{mode_tag}: \"{query_preview}\" — {total} match{plural} in {container_count} tab{tab_s} · click to jump"
                )
            }
        }
        ResultsScope::Folder(name) => {
            if in_progress {
                format!(
                    "Find in folder \"{name}\"{mode_tag}: \"{query_preview}\" — searching… {shown} match{shown_plural} so far"
                )
            } else {
                let file_s = if container_count == 1 { "" } else { "s" };
                if truncated {
                    format!(
                        "Find in folder \"{name}\"{mode_tag}: \"{query_preview}\" — {total}+ matches (showing first {shown}) in {container_count} file{file_s} · click to jump"
                    )
                } else {
                    format!(
                        "Find in folder \"{name}\"{mode_tag}: \"{query_preview}\" — {total} match{plural} in {container_count} file{file_s} · click to jump"
                    )
                }
            }
        }
    }
}

pub fn format_folder_row(rel_path: &str, line: usize, snippet: &str) -> String {
    format!("{rel_path}:{line} |  {snippet}")
}

/// Formats selected Results drawer rows for clipboard copy (`\r\n` joined).
/// Returns `None` if no valid rows are selected.
pub fn format_copied_results(rows: &[String], selected_indices: &[usize]) -> Option<String> {
    let mut parts: Vec<&str> = Vec::with_capacity(selected_indices.len());
    for &idx in selected_indices {
        if let Some(row) = rows.get(idx) {
            parts.push(row.as_str());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\r\n"))
    }
}

// ---------------------------------------------------------------------------
// Bounded-parallel Find in Folder
// ---------------------------------------------------------------------------

pub const DEFAULT_FOLDER_MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
pub const DEFAULT_FOLDER_MAX_FILES: usize = 50_000;
pub const MAX_FOLDER_WORKERS: usize = 4;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const FOLDER_QUEUE_BOUND: usize = 128;
const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", ".hg", ".svn"];

pub fn default_folder_workers() -> usize {
    std::thread::available_parallelism().map_or(2, |n| n.get().clamp(1, MAX_FOLDER_WORKERS))
}

#[derive(Clone, Debug)]
pub struct FolderSearchConfig {
    pub max_hits: usize,
    pub max_file_bytes: u64,
    pub max_files: usize,
    pub max_workers: usize,
    pub max_snippet_chars: usize,
}

impl Default for FolderSearchConfig {
    fn default() -> Self {
        Self {
            max_hits: 2_000,
            max_file_bytes: DEFAULT_FOLDER_MAX_FILE_BYTES,
            max_files: DEFAULT_FOLDER_MAX_FILES,
            max_workers: default_folder_workers(),
            max_snippet_chars: 120,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderMatch {
    pub path: std::path::PathBuf,
    pub rel_path: String,
    pub line: usize,
    pub byte_start: usize,
    pub byte_end: usize,
    pub utf16_start: i32,
    pub utf16_end: i32,
    pub snippet: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderSearchStats {
    pub total_hits: usize,
    pub files_scanned: usize,
    pub files_with_hits: usize,
    pub skipped_binary: usize,
    pub skipped_large: usize,
    pub skipped_errors: usize,
    pub cancelled: bool,
    pub truncated: bool,
}

#[cfg(test)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderSearchResult {
    pub hits: Vec<FolderMatch>,
    pub stats: FolderSearchStats,
}

#[derive(Clone, Debug)]
pub struct FolderSearchBatch {
    pub new_hits: Vec<FolderMatch>,
    pub stats: FolderSearchStats,
    pub done: bool,
}

fn should_skip_dir(name: &std::ffi::OsStr) -> bool {
    let Some(s) = name.to_str() else {
        return false;
    };
    SKIP_DIRS.iter().any(|skip| s.eq_ignore_ascii_case(skip))
}

enum ReadTextOutcome {
    Text(String),
    Binary,
    TooLarge,
}

fn read_searchable_text(
    path: &std::path::Path,
    max_file_bytes: u64,
    cancelled: &std::sync::atomic::AtomicBool,
) -> std::io::Result<ReadTextOutcome> {
    use std::io::Read;
    use std::sync::atomic::Ordering;

    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Ok(ReadTextOutcome::Binary);
    }
    if meta.len() > max_file_bytes {
        return Ok(ReadTextOutcome::TooLarge);
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "cancelled",
        ));
    }
    let mut file = std::fs::File::open(path)?;
    let mut sniff = vec![0u8; BINARY_SNIFF_BYTES.min(meta.len() as usize)];
    let mut sniff_len = 0usize;
    while sniff_len < sniff.len() {
        let n = file.read(&mut sniff[sniff_len..])?;
        if n == 0 {
            break;
        }
        sniff_len += n;
    }
    sniff.truncate(sniff_len);
    let is_utf16_le = sniff.starts_with(&[0xFF, 0xFE]);
    let is_utf16_be = !is_utf16_le && sniff.starts_with(&[0xFE, 0xFF]);
    if !is_utf16_le && !is_utf16_be && sniff.contains(&0) {
        return Ok(ReadTextOutcome::Binary);
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "cancelled",
        ));
    }

    let mut bytes = sniff;
    let remaining_cap = max_file_bytes.saturating_sub(bytes.len() as u64) + 1;
    let mut rest = file.take(remaining_cap);
    rest.read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_file_bytes {
        return Ok(ReadTextOutcome::TooLarge);
    }

    if is_utf16_le || is_utf16_be {
        let payload = &bytes[2..];
        if payload.len() % 2 != 0 {
            return Ok(ReadTextOutcome::Binary);
        }
        let units: Vec<u16> = payload
            .chunks_exact(2)
            .map(|c| {
                if is_utf16_le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        let Ok(text) = String::from_utf16(&units) else {
            return Ok(ReadTextOutcome::Binary);
        };
        if text.contains('\0') {
            return Ok(ReadTextOutcome::Binary);
        }
        return Ok(ReadTextOutcome::Text(normalize_newlines_owned(text)));
    }

    if bytes.contains(&0) {
        return Ok(ReadTextOutcome::Binary);
    }
    let payload = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let Ok(text) = std::str::from_utf8(payload) else {
        return Ok(ReadTextOutcome::Binary);
    };
    Ok(ReadTextOutcome::Text(normalize_newlines(text)))
}

fn format_rel_path(root: &std::path::Path, path: &std::path::Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
pub fn search_folder(
    root: &std::path::Path,
    query: &str,
    options: SearchOptions,
    config: &FolderSearchConfig,
    cancelled: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<FolderSearchResult, String> {
    let mut out = FolderSearchResult::default();
    search_folder_with_progress(root, query, options, config, cancelled, |batch| {
        out.hits.extend(batch.new_hits);
        out.stats = batch.stats;
    })?;
    out.hits.sort_by(|a, b| {
        a.rel_path
            .cmp(&b.rel_path)
            .then(a.line.cmp(&b.line))
            .then(a.byte_start.cmp(&b.byte_start))
    });
    Ok(out)
}

/// Walks `root` recursively across at most `MAX_FOLDER_WORKERS` worker threads,
/// skipping binary files, huge files, `.git`/`target`/`node_modules`/`.hg`/`.svn`,
/// and symlink loops. Streams batches of matches via `on_batch` and always finishes
/// with a final batch where `done == true`.
pub fn search_folder_with_progress(
    root: &std::path::Path,
    query: &str,
    options: SearchOptions,
    config: &FolderSearchConfig,
    cancelled: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    mut on_batch: impl FnMut(FolderSearchBatch),
) -> Result<(), String> {
    use std::collections::HashSet;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    if !root.is_dir() {
        return Err(format!("Folder does not exist: {}", root.display()));
    }
    let compiled = Arc::new(CompiledQuery::compile(query, options)?);
    let worker_count = config.max_workers.clamp(1, MAX_FOLDER_WORKERS);
    let max_hits = config.max_hits;
    let max_file_bytes = config.max_file_bytes;
    let max_snippet_chars = config.max_snippet_chars;
    let hit_cap_reached = Arc::new(AtomicBool::new(false));
    let shared_stats = Arc::new(Mutex::new(FolderSearchStats::default()));
    let (batch_tx, batch_rx) = mpsc::channel::<FolderSearchBatch>();
    let (path_tx, path_rx) = mpsc::sync_channel::<std::path::PathBuf>(FOLDER_QUEUE_BOUND);
    let path_rx = Arc::new(Mutex::new(path_rx));
    let root_owned = root.to_path_buf();

    std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let compiled = Arc::clone(&compiled);
            let path_rx = Arc::clone(&path_rx);
            let batch_tx = batch_tx.clone();
            let shared_stats = Arc::clone(&shared_stats);
            let hit_cap_reached = Arc::clone(&hit_cap_reached);
            let cancelled = Arc::clone(cancelled);
            let root_ref = root_owned.as_path();
            handles.push(scope.spawn(move || {
                loop {
                    if cancelled.load(Ordering::Relaxed) || hit_cap_reached.load(Ordering::Relaxed)
                    {
                        break;
                    }
                    let next = {
                        let Ok(rx) = path_rx.lock() else {
                            break;
                        };
                        rx.recv().ok()
                    };
                    let Some(path) = next else {
                        break;
                    };
                    if cancelled.load(Ordering::Relaxed) || hit_cap_reached.load(Ordering::Relaxed)
                    {
                        break;
                    }
                    let text = match read_searchable_text(&path, max_file_bytes, &cancelled) {
                        Ok(ReadTextOutcome::Text(text)) => text,
                        Ok(ReadTextOutcome::Binary) => {
                            if let Ok(mut s) = shared_stats.lock() {
                                s.skipped_binary += 1;
                            }
                            continue;
                        }
                        Ok(ReadTextOutcome::TooLarge) => {
                            if let Ok(mut s) = shared_stats.lock() {
                                s.skipped_large += 1;
                            }
                            continue;
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => break,
                        Err(_) => {
                            if let Ok(mut s) = shared_stats.lock() {
                                s.skipped_errors += 1;
                            }
                            continue;
                        }
                    };

                    let bounded = compiled.find_all_bounded(&text, max_hits);
                    let mut new_hits = Vec::new();
                    let snapshot = {
                        let Ok(mut s) = shared_stats.lock() else {
                            break;
                        };
                        s.files_scanned += 1;
                        if bounded.total > 0 {
                            let retained_so_far = s.total_hits.min(max_hits);
                            let remaining = max_hits.saturating_sub(retained_so_far);
                            if remaining > 0 {
                                s.files_with_hits += 1;
                                let take = bounded.matches.len().min(remaining);
                                let slice = &bounded.matches[..take];
                                let infos =
                                    extract_match_line_infos(&text, slice, max_snippet_chars);
                                let u16_ranges = matches_to_utf16(&text, slice);
                                let rel_path = format_rel_path(root_ref, &path);
                                new_hits.reserve(take);
                                for ((m, info), &(utf16_start, utf16_end)) in
                                    slice.iter().zip(infos).zip(u16_ranges.iter())
                                {
                                    new_hits.push(FolderMatch {
                                        path: path.clone(),
                                        rel_path: rel_path.clone(),
                                        line: info.line,
                                        byte_start: m.byte_start,
                                        byte_end: m.byte_end,
                                        utf16_start,
                                        utf16_end,
                                        snippet: info.snippet,
                                    });
                                }
                            }
                            s.total_hits += bounded.total;
                            if bounded.total > remaining
                                || retained_so_far + bounded.matches.len().min(remaining)
                                    >= max_hits
                            {
                                s.truncated = true;
                                hit_cap_reached.store(true, Ordering::Relaxed);
                            }
                        }
                        s.clone()
                    };

                    if !new_hits.is_empty() {
                        let _ = batch_tx.send(FolderSearchBatch {
                            new_hits,
                            stats: snapshot,
                            done: false,
                        });
                    }
                }
            }));
        }
        drop(batch_tx);
        drop(path_rx);

        // Drain any completed batches while walking on the coordinator thread so
        // progress streams without unbounded buffering.
        let drain_ready = |on_batch: &mut dyn FnMut(FolderSearchBatch)| {
            while let Ok(batch) = batch_rx.try_recv() {
                on_batch(batch);
            }
        };

        let mut stack = vec![root_owned.clone()];
        let mut visited_dirs = HashSet::new();
        let mut files_queued = 0usize;
        while let Some(dir) = stack.pop() {
            drain_ready(&mut on_batch);
            if cancelled.load(Ordering::Relaxed)
                || hit_cap_reached.load(Ordering::Relaxed)
                || files_queued >= config.max_files
            {
                break;
            }
            let Ok(canon) = std::fs::canonicalize(&dir) else {
                if let Ok(mut s) = shared_stats.lock() {
                    s.skipped_errors += 1;
                }
                continue;
            };
            if !visited_dirs.insert(canon) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                if let Ok(mut s) = shared_stats.lock() {
                    s.skipped_errors += 1;
                }
                continue;
            };
            let mut dirs = Vec::new();
            let mut files = Vec::new();
            for entry in entries.flatten() {
                if cancelled.load(Ordering::Relaxed) || hit_cap_reached.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() {
                    continue;
                }
                let entry_path = entry.path();
                if ft.is_dir() {
                    if !should_skip_dir(&entry.file_name()) {
                        dirs.push(entry_path);
                    }
                } else if ft.is_file() {
                    files.push(entry_path);
                }
            }
            dirs.sort();
            files.sort();
            for subdir in dirs.into_iter().rev() {
                stack.push(subdir);
            }
            for file_path in files {
                if cancelled.load(Ordering::Relaxed)
                    || hit_cap_reached.load(Ordering::Relaxed)
                    || files_queued >= config.max_files
                {
                    break;
                }
                files_queued += 1;
                if path_tx.send(file_path).is_err() {
                    break;
                }
                drain_ready(&mut on_batch);
            }
        }
        drop(path_tx);

        for batch in batch_rx {
            on_batch(batch);
        }
        for handle in handles {
            let _ = handle.join();
        }
    });

    let mut final_stats = shared_stats.lock().map(|s| s.clone()).unwrap_or_default();
    if cancelled.load(Ordering::Relaxed) {
        final_stats.cancelled = true;
    }
    on_batch(FolderSearchBatch {
        new_hits: Vec::new(),
        stats: final_stats,
        done: true,
    });
    Ok(())
}

#[cfg(test)]
#[path = "search_tests.rs"]
mod tests;

#[cfg(test)]
mod bl150_tests {
    use super::*;

    #[test]
    fn ascii_ci_literal_fast_path_skips_regex_compile() {
        let q = CompiledQuery::compile(
            "Hello",
            SearchOptions {
                match_case: false,
                regex: false,
                whole_word: true,
            },
        )
        .unwrap();
        assert!(matches!(
            q,
            CompiledQuery::Literal {
                ci_regex: None,
                match_case: false,
                whole_word: true,
                ..
            }
        ));
        let text = "say hello, HELLOworld, café HeLLo!";
        let hits = q.find_all(text);
        assert_eq!(hits.len(), 2);
        assert_eq!(&text[hits[0].byte_start..hits[0].byte_end], "hello");
        assert_eq!(&text[hits[1].byte_start..hits[1].byte_end], "HeLLo");

        let unicode = CompiledQuery::compile(
            "café",
            SearchOptions {
                match_case: false,
                regex: false,
                whole_word: false,
            },
        )
        .unwrap();
        assert!(matches!(
            unicode,
            CompiledQuery::Literal {
                ci_regex: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn replace_all_impl_returns_none_when_zero_matches() {
        let text = "abcdefgh".repeat(1024);
        let lit = CompiledQuery::compile("NO_SUCH_NEEDLE", SearchOptions::default()).unwrap();
        assert_eq!(
            lit.replace_all_impl(&text, 0, text.len(), "X", Some(text.len())),
            Ok((0, None, text.len()))
        );
        assert_eq!(
            lit.replace_all_bounded_opt(&text, "X", text.len()),
            Ok((0, None))
        );
        assert_eq!(
            lit.replace_all_bounded_in_range_opt(&text, 0, 100, "X", text.len()),
            Ok((0, None, 100))
        );
        let re = CompiledQuery::compile(
            r"zzz\d+",
            SearchOptions {
                regex: true,
                ..SearchOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            re.replace_all_bounded_opt(&text, "X", text.len()),
            Ok((0, None))
        );
        // Limit check still fires even when zero matches are found.
        assert_eq!(
            lit.replace_all_bounded_opt(&text, "X", 10),
            Err(ReplaceLimitError { limit_utf16: 10 })
        );
        // When matches exist, output is Some(...).
        let hit = CompiledQuery::compile("abc", SearchOptions::default()).unwrap();
        let (count, out) = hit.replace_all_bounded_opt("abc def", "XYZ", 100).unwrap();
        assert_eq!(count, 1);
        assert_eq!(out.as_deref(), Some("XYZ def"));
    }
}

#[cfg(test)]
mod bl159_tests {
    use super::*;
    use std::sync::{Arc, atomic::AtomicBool};

    #[test]
    fn results_header_distinguishes_all_scopes() {
        let opts = SearchOptions::default();
        let regex_opts = SearchOptions {
            regex: true,
            ..opts
        };

        let doc_hdr =
            format_results_header(ResultsScope::Document, "foo", opts, 3, 3, 1, false, false);
        assert!(doc_hdr.starts_with("Find all: \"foo\""));
        assert!(!doc_hdr.contains("in selection"));

        let sel_hdr =
            format_results_header(ResultsScope::Selection, "foo", opts, 1, 1, 1, false, false);
        assert!(sel_hdr.starts_with("Find all (in selection): \"foo\""));
        assert!(sel_hdr.contains("1 match "));

        let sel_trunc = format_results_header(
            ResultsScope::Selection,
            "foo",
            regex_opts,
            2500,
            2000,
            1,
            true,
            false,
        );
        assert!(sel_trunc.starts_with("Find all (in selection) (regex):"));
        assert!(sel_trunc.contains("showing first 2000"));

        let tabs_hdr = format_results_header(
            ResultsScope::AllTabs,
            "hit",
            opts,
            2700,
            2000,
            2,
            true,
            false,
        );
        assert!(tabs_hdr.contains("Find in all tabs:"));
        assert!(tabs_hdr.contains("2700 matches"));
        assert!(tabs_hdr.contains("showing first 2000"));
        assert!(tabs_hdr.contains("in 2 tabs"));

        let folder_prog = format_results_header(
            ResultsScope::Folder("repo"),
            "todo",
            opts,
            5,
            5,
            2,
            false,
            true,
        );
        assert!(folder_prog.contains("Find in folder \"repo\""));
        assert!(folder_prog.contains("searching…"));

        let folder_done = format_results_header(
            ResultsScope::Folder("repo"),
            "todo",
            opts,
            5,
            5,
            2,
            false,
            false,
        );
        assert!(folder_done.contains("Find in folder \"repo\""));
        assert!(folder_done.contains("5 matches in 2 files"));
    }

    #[test]
    fn format_copied_results_handles_empty_and_out_of_bounds() {
        let rows = vec![
            "a.rs:1 |  alpha".to_owned(),
            "b.rs:2 |  beta".to_owned(),
            "c.rs:3 |  gamma".to_owned(),
        ];
        assert_eq!(format_copied_results(&rows, &[]), None);
        assert_eq!(format_copied_results(&rows, &[99]), None);
        assert_eq!(
            format_copied_results(&rows, &[1]),
            Some("b.rs:2 |  beta".to_owned())
        );
        assert_eq!(
            format_copied_results(&rows, &[0, 99, 2]),
            Some("a.rs:1 |  alpha\r\nc.rs:3 |  gamma".to_owned())
        );
    }

    #[test]
    fn parallel_folder_search_skips_binary_ignored_dirs_and_large_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/nested")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();

        std::fs::write(root.join("src/a.txt"), "one\nNEEDLE here\nthree\n").unwrap();
        std::fs::write(root.join("src/nested/b.rs"), "fn f() { // needle }\n").unwrap();
        std::fs::write(root.join(".git/config"), "needle in git\n").unwrap();
        std::fs::write(root.join("target/debug/out.txt"), "needle in target\n").unwrap();
        std::fs::write(
            root.join("node_modules/pkg/index.js"),
            "needle in node_modules\n",
        )
        .unwrap();
        std::fs::write(root.join("bin.dat"), b"needle\0binary\n").unwrap();
        std::fs::write(root.join("late_nul.dat"), {
            let mut v = vec![b'a'; BINARY_SNIFF_BYTES + 128];
            v[BINARY_SNIFF_BYTES + 10] = 0;
            v.extend_from_slice(b"needle");
            v
        })
        .unwrap();
        std::fs::write(
            root.join("huge.txt"),
            "needle ".repeat((BINARY_SNIFF_BYTES / 7) + 512),
        )
        .unwrap();

        let cfg = FolderSearchConfig {
            max_hits: 100,
            max_file_bytes: (BINARY_SNIFF_BYTES + 1024) as u64,
            max_files: 100,
            max_workers: 4,
            max_snippet_chars: 120,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let res =
            search_folder(root, "needle", SearchOptions::default(), &cfg, &cancelled).unwrap();
        assert_eq!(res.hits.len(), 2);
        assert_eq!(res.hits[0].rel_path, "src/a.txt");
        assert_eq!(res.hits[0].line, 2);
        assert_eq!(res.hits[1].rel_path, "src/nested/b.rs");
        assert_eq!(res.hits[1].line, 1);
        assert_eq!(res.stats.files_scanned, 2);
        assert_eq!(res.stats.files_with_hits, 2);
        assert_eq!(res.stats.skipped_binary, 2);
        assert_eq!(res.stats.skipped_large, 1);
        assert!(!res.stats.cancelled);
        assert!(!res.stats.truncated);
    }

    #[test]
    fn folder_search_respects_cancellation_and_hit_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for i in 0..20 {
            std::fs::write(root.join(format!("file_{i:02}.txt")), "hit\nhit\nhit\n").unwrap();
        }

        // Pre-cancelled search returns cancelled with 0 hits.
        let cancelled = Arc::new(AtomicBool::new(true));
        let res = search_folder(
            root,
            "hit",
            SearchOptions::default(),
            &FolderSearchConfig::default(),
            &cancelled,
        )
        .unwrap();
        assert!(res.stats.cancelled);
        assert!(res.hits.is_empty());

        // Hit cap bounds retained hits and sets truncated.
        let cancelled = Arc::new(AtomicBool::new(false));
        let cfg = FolderSearchConfig {
            max_hits: 5,
            max_workers: 4,
            ..Default::default()
        };
        let res = search_folder(root, "hit", SearchOptions::default(), &cfg, &cancelled).unwrap();
        assert_eq!(res.hits.len(), 5);
        assert!(res.stats.truncated);
        assert!(res.stats.total_hits >= 5);
    }

    #[test]
    fn folder_search_maps_utf16_offsets_with_bom_crlf_and_emoji() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // UTF-8 BOM + "café 😀\r\nTARGET end"
        // Normalized BOM-stripped text: "café 😀\nTARGET end"
        // UTF-16 units: c(1) a(1) f(1) é(1) ' '(1) 😀(2) '\n'(1) => 8; "TARGET" => 8..14
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("café 😀\r\nTARGET end".as_bytes());
        std::fs::write(root.join("utf8.txt"), bytes).unwrap();

        let cancelled = Arc::new(AtomicBool::new(false));
        let res = search_folder(
            root,
            "TARGET",
            SearchOptions::default(),
            &FolderSearchConfig::default(),
            &cancelled,
        )
        .unwrap();
        assert_eq!(res.hits.len(), 1);
        let hit = &res.hits[0];
        assert_eq!(hit.line, 2);
        assert_eq!(hit.utf16_start, 8);
        assert_eq!(hit.utf16_end, 14);
        assert_eq!(hit.snippet, "TARGET end");

        // UTF-16LE BOM file is also searchable with accurate UTF-16 offsets.
        let mut u16_bytes = vec![0xFF, 0xFE];
        for unit in "hi 😀\r\nTARGET!".encode_utf16() {
            u16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(root.join("utf16.txt"), u16_bytes).unwrap();
        let res2 = search_folder(
            root,
            "TARGET",
            SearchOptions::default(),
            &FolderSearchConfig {
                max_workers: 1,
                ..Default::default()
            },
            &cancelled,
        )
        .unwrap();
        let u16_hit = res2
            .hits
            .iter()
            .find(|h| h.rel_path == "utf16.txt")
            .unwrap();
        assert_eq!(u16_hit.line, 2);
        // h(1) i(1) ' '(1) 😀(2) '\n'(1) => 6; "TARGET" => 6..12
        assert_eq!(u16_hit.utf16_start, 6);
        assert_eq!(u16_hit.utf16_end, 12);
    }

    #[test]
    fn folder_search_rejects_missing_dir_and_invalid_regex() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let missing = std::env::temp_dir().join("lightpad_definitely_missing_folder_bl159");
        assert!(
            search_folder(
                &missing,
                "x",
                SearchOptions::default(),
                &FolderSearchConfig::default(),
                &cancelled,
            )
            .is_err()
        );
        let dir = tempfile::tempdir().unwrap();
        assert!(
            search_folder(
                dir.path(),
                "(unclosed",
                SearchOptions {
                    regex: true,
                    ..Default::default()
                },
                &FolderSearchConfig::default(),
                &cancelled,
            )
            .is_err()
        );
    }

    #[test]
    fn folder_search_completes_without_deadlock_when_hit_cap_fills_queue() {
        let dir = tempfile::tempdir().unwrap();
        // More than FOLDER_QUEUE_BOUND (128) files so workers exiting early on hit cap
        // would deadlock `path_tx.send` if the coordinator retained its `path_rx` clone.
        for i in 0..180usize {
            std::fs::write(
                dir.path().join(format!("f_{i:03}.txt")),
                "alpha needle beta\nalpha needle gamma\n",
            )
            .unwrap();
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let root = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let res = search_folder(
                &root,
                "needle",
                SearchOptions::default(),
                &FolderSearchConfig {
                    max_hits: 5,
                    ..Default::default()
                },
                &cancelled,
            );
            let _ = tx.send(res);
        });
        let res = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("folder search must not deadlock when hit cap triggers early worker exit")
            .unwrap();
        assert!(res.stats.truncated);
        assert_eq!(res.hits.len(), 5);
    }
}

#[cfg(test)]
mod bl156_tests {
    use super::*;

    #[test]
    fn filter_lines_literal_ci_whole_word_and_regex() {
        let doc = "INFO startup complete\nerror: disk full\nERRORCODE 42\nWarn: low memory\nError: timeout\n";

        let lit = CompiledQuery::compile("error", SearchOptions::default()).unwrap();
        let res = filter_lines(&lit, doc, LineFilterOptions::default());
        assert_eq!(res.total_lines, 5);
        assert_eq!(res.total_matching, 3);
        assert!(!res.truncated);
        assert_eq!(
            res.lines.iter().map(|l| l.line).collect::<Vec<_>>(),
            vec![2, 3, 5]
        );
        assert_eq!(res.lines[0].text, "error: disk full");

        let exact = CompiledQuery::compile(
            "Error",
            SearchOptions {
                match_case: true,
                whole_word: true,
                regex: false,
            },
        )
        .unwrap();
        let res = filter_lines(&exact, doc, LineFilterOptions::default());
        assert_eq!(
            res.lines.iter().map(|l| l.line).collect::<Vec<_>>(),
            vec![5]
        );

        let re = CompiledQuery::compile(
            r"^(warn|error):",
            SearchOptions {
                match_case: false,
                regex: true,
                whole_word: false,
            },
        )
        .unwrap();
        let res = filter_lines(&re, doc, LineFilterOptions::default());
        assert_eq!(
            res.lines.iter().map(|l| l.line).collect::<Vec<_>>(),
            vec![2, 4, 5]
        );
    }

    #[test]
    fn filter_lines_invert_matches_grep_v_without_phantom_trailing_line() {
        let doc = "INFO ok\nERROR bad\nINFO ready\n";
        let q = CompiledQuery::compile("ERROR", SearchOptions::default()).unwrap();
        let res = filter_lines(
            &q,
            doc,
            LineFilterOptions {
                invert: true,
                ..Default::default()
            },
        );
        assert_eq!(res.total_lines, 3);
        assert_eq!(res.total_matching, 2);
        assert_eq!(
            res.lines
                .iter()
                .map(|l| (l.line, l.text.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "INFO ok"), (3, "INFO ready")]
        );

        // Interior empty line is preserved and not skipped.
        let with_blank = "a\n\nb\n";
        let all = filter_lines(
            &q,
            with_blank,
            LineFilterOptions {
                invert: true,
                ..Default::default()
            },
        );
        assert_eq!(all.total_lines, 3);
        assert_eq!(all.total_matching, 3);
        assert_eq!(all.lines[1].line, 2);
        assert_eq!(all.lines[1].text, "");

        // Empty input yields 0 lines.
        let empty = filter_lines(&q, "", LineFilterOptions::default());
        assert_eq!(empty.total_lines, 0);
        assert_eq!(empty.total_matching, 0);
        assert!(empty.lines.is_empty());
    }

    #[test]
    fn filter_lines_in_range_preserves_line_numbers_and_utf16_coords() {
        let doc = "intro 😀\nfirst\nsecond HIT 😀 end\nthird\nfourth HIT\n";
        let range_start = doc.find("second").unwrap();
        let range_end = doc.find("fourth").unwrap();
        let q = CompiledQuery::compile("HIT", SearchOptions::default()).unwrap();
        let res = filter_lines_in_range(
            &q,
            doc,
            range_start,
            range_end,
            LineFilterOptions::default(),
        );
        assert_eq!(res.total_lines, 2);
        assert_eq!(res.total_matching, 1);
        let hit = &res.lines[0];
        assert_eq!(hit.line, 3);
        assert_eq!(hit.text, "second HIT 😀 end");
        assert_eq!(&doc[hit.byte_start..hit.byte_end], "second HIT 😀 end");
        assert_eq!(hit.utf16_start, byte_to_utf16(doc, hit.byte_start));
        assert_eq!(hit.utf16_end, byte_to_utf16(doc, hit.byte_end));
        assert_eq!(utf16_to_byte(doc, hit.utf16_start), hit.byte_start);
        assert_eq!(utf16_to_byte(doc, hit.utf16_end), hit.byte_end);
    }

    #[test]
    fn filter_lines_truncation_crlf_nul_and_cancellation() {
        let doc = "line1 HIT\r\nline2\0HIT\r\nline3 HIT\r\nline4 HIT\r\n";
        let q = CompiledQuery::compile("HIT", SearchOptions::default()).unwrap();
        let res = filter_lines(
            &q,
            doc,
            LineFilterOptions {
                invert: false,
                max_lines: 2,
                max_snippet_chars: 7,
            },
        );
        assert_eq!(res.total_lines, 4);
        assert_eq!(res.total_matching, 4);
        assert!(res.truncated);
        assert_eq!(res.lines.len(), 2);
        assert_eq!(res.lines[0].text, "line1 H…");
        assert_eq!(res.lines[1].text, "line2\u{FFFD}H…");
        assert_eq!(
            &doc[res.lines[0].byte_start..res.lines[0].byte_end],
            "line1 HIT"
        );

        let err =
            filter_lines_streaming(&q, doc, 0, doc.len(), LineFilterOptions::default(), || true)
                .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    }

    #[test]
    fn filter_header_row_and_mode_roundtrip() {
        let opts = SearchOptions::default();
        let regex_opts = SearchOptions {
            regex: true,
            ..opts
        };

        let hdr = format_filter_header("ERROR", opts, false, false, 12, 12, 100, false);
        assert!(hdr.starts_with("Filter lines: \"ERROR\""));
        assert!(hdr.contains("12 of 100 lines"));
        assert_eq!(filter_mode_from_header(&hdr), Some(false));
        assert_eq!(
            filter_mode_from_header(&format!("⚠ Outdated · {hdr}")),
            Some(false)
        );

        let inv = format_filter_header("DEBUG", regex_opts, true, true, 50, 20, 80, true);
        assert!(inv.starts_with("Filter lines (exclude) (in selection) (regex): \"DEBUG\""));
        assert!(inv.contains("50 of 80 lines (showing first 20)"));
        assert_eq!(filter_mode_from_header(&inv), Some(true));
        assert_eq!(
            filter_mode_from_header(&format!("⚠ Outdated · {inv}")),
            Some(true)
        );

        assert_eq!(filter_mode_from_header("Find all: \"x\" — 1 match"), None);
        assert_eq!(format_filter_row(7, "hello"), "Ln    7 |  hello");
    }
}
