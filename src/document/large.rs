use std::io::{self, Read, Seek, SeekFrom};

use super::{
    Encoding, Eol, FileFormat, FollowFrom, LargeFile, LargeMatch, LargeSearchAll, PAGE_BYTES, Page,
    codec::{decode_large_slice, normalize, utf16_word, whole_chars},
    invalid,
    io::read_up_to,
};

const SEARCH_CHUNK_BYTES: u64 = 1024 * 1024;
const MAX_FILTER_LINE_BYTES: usize = 4 * 1024 * 1024;

impl LargeFile {
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn bom(&self) -> u64 {
        self.bom
    }
    pub fn format(&self) -> FileFormat {
        self.format
    }
    /// A starting point for `follow`, for a view that shows `start..end`. With `to_end` the view
    /// moves to the end of the file, and otherwise stays where it is.
    pub fn follow_from(&self, start: u64, end: u64, to_end: bool) -> FollowFrom {
        FollowFrom {
            len: self.len,
            encoding: self.encoding,
            bom: self.bom,
            format: self.format,
            tail: self.tail.clone(),
            start,
            end,
            to_end,
        }
    }
    pub(super) fn remember_tail(&mut self) -> io::Result<()> {
        let count = self.len.min(256);
        self.tail = self.read_at(self.len - count, count as usize)?;
        Ok(())
    }
    /// Leaves out a character that is not written completely yet.
    pub(super) fn drop_partial_char(&mut self) -> io::Result<()> {
        let text = self.len.saturating_sub(self.bom);
        // The parity of the count keeps UTF-16 units aligned.
        let count = text.min(4 + text % 2);
        let end = self.read_at(self.len - count, count as usize)?;
        let whole = whole_chars(&end, self.encoding) as u64;
        self.len = self.len - count + whole;
        Ok(())
    }
    /// The start of the first line after `from`, or `from` if there is none close by.
    pub(super) fn line_start_after(&mut self, from: u64) -> io::Result<u64> {
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let bom = self.bom.min(self.len);
        let from = from.min(self.len);
        let from = from
            - if utf16 {
                from.saturating_sub(bom) % 2
            } else {
                0
            };
        let count = self.len.saturating_sub(from).min(PAGE_BYTES / 4) as usize;
        let data = self.read_at(from, count)?;
        let line_end = if utf16 {
            data.chunks_exact(2)
                .position(|unit| utf16_word(unit, self.encoding) == b'\n' as u16)
                .map(|at| at * 2 + 2)
        } else {
            memchr::memchr(b'\n', &data).map(|at| at + 1)
        };
        Ok(from + line_end.unwrap_or(0) as u64)
    }
    pub(super) fn read_at(&mut self, start: u64, count: usize) -> io::Result<Vec<u8>> {
        self.file.seek(SeekFrom::Start(start))?;
        let mut bytes = vec![0; count];
        let used = read_up_to(&mut self.file, &mut bytes)?;
        bytes.truncate(used);
        Ok(bytes)
    }
    pub fn page(&mut self, requested: u64) -> io::Result<Page> {
        self.page_and_map(requested, None).map(|(page, _)| page)
    }

    /// Reads the page containing `requested` and maps `[raw_start, raw_start + raw_len)`
    /// directly from the already-read page bytes without re-reading from disk.
    pub fn page_with_match(
        &mut self,
        requested: u64,
        raw_start: u64,
        raw_len: usize,
    ) -> io::Result<(Page, Option<(i32, i32)>)> {
        self.page_and_map(requested, Some((raw_start, raw_len)))
    }

    fn page_and_map(
        &mut self,
        requested: u64,
        match_range: Option<(u64, usize)>,
    ) -> io::Result<(Page, Option<(i32, i32)>)> {
        let bom = self.bom.min(self.len);
        let mut start = requested.max(bom).min(self.len);
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let utf8 = matches!(self.encoding, Encoding::Utf8 | Encoding::Utf8Bom);
        if utf16 {
            start -= start.saturating_sub(bom) % 2;
        }
        // Include a few surrounding bytes to align both ends with character and CRLF boundaries.
        let before = start.saturating_sub(4).max(bom);
        let data = self.read_at(
            before,
            (self.len.saturating_sub(before).min(PAGE_BYTES + 8)) as usize,
        )?;
        let mut offset = (start - before) as usize;
        if offset > data.len() || (start < self.len && offset == data.len()) {
            return Err(io::Error::other("File was truncated. Reload it from disk."));
        }
        if utf16 {
            if offset >= 2
                && offset + 1 < data.len()
                && (0xdc00..=0xdfff).contains(&utf16_word(&data[offset..offset + 2], self.encoding))
            {
                offset -= 2;
            }
            if offset >= 2
                && offset + 1 < data.len()
                && utf16_word(&data[offset..offset + 2], self.encoding) == 10
                && utf16_word(&data[offset - 2..offset], self.encoding) == 13
            {
                offset -= 2;
            }
        } else {
            if utf8 {
                while offset > 0 && offset < data.len() && data[offset] & 0xc0 == 0x80 {
                    offset -= 1;
                }
            }
            if offset > 0
                && offset < data.len()
                && data[offset] == b'\n'
                && data[offset - 1] == b'\r'
            {
                offset -= 1;
            }
        }
        start = before + offset as u64;
        let mut end = (offset + PAGE_BYTES as usize).min(data.len());
        if end < data.len() {
            let trimmed = offset + whole_chars(&data[offset..end], self.encoding);
            if trimmed > offset {
                end = trimmed;
            }
        } else if utf16 {
            end -= (end - offset) % 2;
        }
        if utf16 {
            if end + 1 < data.len()
                && end > offset + 2
                && utf16_word(&data[end - 2..end], self.encoding) == 13
                && utf16_word(&data[end..end + 2], self.encoding) == 10
            {
                end -= 2;
            }
        } else if end < data.len()
            && end > offset + 1
            && data[end - 1] == b'\r'
            && data[end] == b'\n'
        {
            end -= 1;
        }
        if start < self.len && end <= offset {
            return Err(io::Error::other("File was truncated. Reload it from disk."));
        }
        let page_end = before + end as u64;
        let raw_slice = &data[offset..end];
        let mapped = match match_range {
            Some((raw_start, raw_len)) => map_raw_slice_to_utf16(
                raw_slice,
                self.encoding,
                start,
                page_end,
                raw_start,
                raw_len,
            )?,
            None => None,
        };
        let (decoded_text, had_invalid_utf8) = decode_large_slice(raw_slice, self.encoding)?;
        let mut text = normalize(decoded_text);
        if text.contains('\0') {
            // RichEdit cannot hold a NUL. Pages are read-only, so this never reaches the file.
            text = text.replace('\0', "\u{FFFD}");
        }
        Ok((
            Page {
                start,
                end: page_end,
                text,
                had_invalid_utf8,
            },
            mapped,
        ))
    }

    /// Maps a raw file byte range `[raw_start, raw_start + raw_len)` within `page`
    /// to exact normalized UTF-16 `(start, end)` indices in `page.text`.
    #[cfg(test)]
    pub fn map_raw_range_to_utf16(
        &mut self,
        page: &Page,
        raw_start: u64,
        raw_len: usize,
    ) -> io::Result<Option<(i32, i32)>> {
        if page.end < page.start || page.end - page.start > PAGE_BYTES {
            return Err(invalid("Page range exceeds PAGE_BYTES"));
        }
        if raw_start < page.start || raw_start > page.end || (raw_start == page.end && raw_len > 0)
        {
            return Ok(None);
        }
        let page_len = (page.end - page.start) as usize;
        if page_len == 0 {
            return Ok(Some((0, 0)));
        }
        let raw = self.read_at(page.start, page_len)?;
        if raw.len() < page_len {
            return Err(io::Error::other("File was truncated. Reload it from disk."));
        }
        map_raw_slice_to_utf16(
            &raw,
            self.encoding,
            page.start,
            page.end,
            raw_start,
            raw_len,
        )
    }

    /// Maps a normalized UTF-16 code unit offset inside `[page_start, page_end)` back to its
    /// exact raw file byte offset.
    pub fn utf16_to_raw_offset(
        &mut self,
        page_start: u64,
        page_end: u64,
        utf16_pos: i32,
    ) -> io::Result<u64> {
        let bom = self.bom.min(self.len);
        let p_start = page_start.clamp(bom, self.len);
        let p_end = page_end.clamp(p_start, self.len);
        if p_end - p_start > PAGE_BYTES {
            return Err(invalid("Page range exceeds PAGE_BYTES"));
        }
        let target = utf16_pos.max(0) as usize;
        if target == 0 || p_start == p_end {
            return Ok(p_start);
        }
        let raw = self.read_at(p_start, (p_end - p_start) as usize)?;
        let mut ri = 0usize;
        let mut u16_acc = 0usize;
        while let Some((step_raw, _, step_u16)) = next_norm_step(&raw, ri, self.encoding) {
            if u16_acc >= target {
                break;
            }
            ri += step_raw;
            u16_acc += step_u16;
        }
        Ok((p_start + ri as u64).min(p_end))
    }

    fn encode_single_pattern(&self, text: &str, match_case: bool) -> Option<Vec<u8>> {
        let needle_cow: std::borrow::Cow<'_, str> = if match_case {
            std::borrow::Cow::Borrowed(text)
        } else {
            std::borrow::Cow::Owned(text.to_ascii_lowercase())
        };
        match self.encoding {
            Encoding::Utf8 | Encoding::Utf8Bom => Some(needle_cow.as_bytes().to_vec()),
            Encoding::Latin1 | Encoding::Windows1252 => needle_cow
                .chars()
                .map(|c| self.encoding.encode_single_byte(c))
                .collect::<Option<Vec<u8>>>(),
            Encoding::Utf16Le | Encoding::Utf16Be => Some(
                needle_cow
                    .encode_utf16()
                    .flat_map(|w| self.encoding.encode_u16(w))
                    .collect(),
            ),
        }
    }

    fn encode_patterns(&self, needle: &str, match_case: bool) -> Vec<Vec<u8>> {
        let normalized = crate::search::normalize_newlines(needle);
        if !normalized.contains('\n') {
            return match self.encode_single_pattern(&normalized, match_case) {
                Some(p) if !p.is_empty() => vec![p],
                _ => Vec::new(),
            };
        }
        let mut variants = Vec::with_capacity(3);
        let Some(lf) = self.encode_single_pattern(&normalized, match_case) else {
            return Vec::new();
        };
        let Some(crlf) = self.encode_single_pattern(&normalized.replace('\n', "\r\n"), match_case)
        else {
            return Vec::new();
        };
        if !crlf.is_empty() {
            variants.push(crlf);
        }
        if !lf.is_empty() {
            variants.push(lf);
        }
        if self.format.eol == Eol::Cr || self.format.mixed_eol {
            if let Some(cr) =
                self.encode_single_pattern(&normalized.replace('\n', "\r"), match_case)
            {
                if !cr.is_empty() {
                    variants.push(cr);
                }
            }
        }
        variants
    }

    /// Whether a match ending where `buffer` does may stop between CR and LF. The next chunk
    /// finds it again, whole.
    fn may_split_crlf(&self, buffer: &[u8], match_end: usize, buffer_end: u64) -> bool {
        match_end == buffer.len()
            && buffer_end < self.len
            && buffer.ends_with(match self.encoding {
                Encoding::Utf16Le => b"\r\0",
                Encoding::Utf16Be => b"\0\r",
                _ => b"\r",
            })
    }

    fn lower_search_buf(&self, src: &[u8], dst: &mut Vec<u8>) {
        dst.clear();
        dst.extend_from_slice(src);
        match self.encoding {
            Encoding::Utf8 | Encoding::Utf8Bom | Encoding::Latin1 | Encoding::Windows1252 => {
                dst.make_ascii_lowercase();
            }
            Encoding::Utf16Le => {
                for pair in dst.chunks_exact_mut(2) {
                    if pair[1] == 0 && pair[0].is_ascii_uppercase() {
                        pair[0] = pair[0].to_ascii_lowercase();
                    }
                }
            }
            Encoding::Utf16Be => {
                for pair in dst.chunks_exact_mut(2) {
                    if pair[0] == 0 && pair[1].is_ascii_uppercase() {
                        pair[1] = pair[1].to_ascii_lowercase();
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub fn find(
        &mut self,
        needle: &str,
        start: u64,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Option<u64>> {
        self.find_with_progress(
            needle,
            start,
            crate::search::SearchOptions {
                match_case: true,
                regex: false,
                whole_word: false,
            },
            cancelled,
            |_, _| {},
        )
        .map(|hit| hit.map(|(offset, _)| offset))
    }

    pub fn find_with_progress(
        &mut self,
        needle: &str,
        start: u64,
        options: crate::search::SearchOptions,
        cancelled: impl Fn() -> bool,
        on_progress: impl FnMut(u64, u64),
    ) -> io::Result<Option<(u64, usize)>> {
        self.find_in_range_with_progress_opt(needle, start, None, options, cancelled, on_progress)
    }

    /// Finds the first match whose start offset lies in `start..end` (with enough lookahead
    /// past `end` so matches starting before `end` and straddling `end` are still found).
    pub fn find_in_range_with_progress(
        &mut self,
        needle: &str,
        start: u64,
        end: u64,
        options: crate::search::SearchOptions,
        cancelled: impl Fn() -> bool,
        on_progress: impl FnMut(u64, u64),
    ) -> io::Result<Option<(u64, usize)>> {
        self.find_in_range_with_progress_opt(
            needle,
            start,
            Some(end.min(self.len)),
            options,
            cancelled,
            on_progress,
        )
    }

    fn find_in_range_with_progress_opt(
        &mut self,
        needle: &str,
        start: u64,
        end_limit: Option<u64>,
        options: crate::search::SearchOptions,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, u64),
    ) -> io::Result<Option<(u64, usize)>> {
        if end_limit.is_some_and(|limit| limit <= start.max(self.bom)) {
            return Ok(None);
        }
        if needle.is_empty() {
            return Ok(Some((start.max(self.bom).min(self.len), 0)));
        }
        if let Some((pattern, regex_opts)) = regex_fallback(needle, options) {
            return self.find_regex_with_progress(
                &pattern,
                start,
                end_limit,
                regex_opts,
                cancelled,
                on_progress,
            );
        }
        let progress_total = end_limit.unwrap_or(self.len);
        let mut found = None;
        self.scan_literal_chunks(
            needle,
            start,
            end_limit,
            options.match_case,
            cancelled,
            |pos, _| on_progress(pos.min(progress_total), progress_total),
            |_, _, candidate, pat_len| {
                found = Some((candidate, pat_len));
                std::ops::ControlFlow::Break(())
            },
        )?;
        Ok(found)
    }

    pub fn find_all_with_progress(
        &mut self,
        needle: &str,
        options: crate::search::SearchOptions,
        max_results: usize,
        cancelled: impl Fn() -> bool,
        on_progress: impl FnMut(u64, usize),
    ) -> io::Result<LargeSearchAll> {
        if needle.is_empty() {
            return Ok(LargeSearchAll {
                matches: Vec::new(),
                total: 0,
                truncated: false,
            });
        }
        if let Some((pattern, regex_opts)) = regex_fallback(needle, options) {
            return self.find_all_regex_with_progress(
                &pattern,
                regex_opts,
                max_results,
                cancelled,
                on_progress,
            );
        }
        let encoding = self.encoding;
        let mut matches = Vec::new();
        let total = self.scan_literal_chunks(
            needle,
            0,
            None,
            options.match_case,
            cancelled,
            on_progress,
            |buffer, rel, candidate, pat_len| {
                if matches.len() < max_results {
                    let snippet = snippet_from_buffer_with_encoding(buffer, encoding, rel, pat_len);
                    let end = rel.saturating_add(pat_len).min(buffer.len());
                    let utf16_len = raw_utf16_len(&buffer[rel.min(end)..end], encoding);
                    matches.push(LargeMatch {
                        offset: candidate,
                        byte_len: pat_len,
                        utf16_len,
                        snippet,
                    });
                }
                std::ops::ControlFlow::Continue(())
            },
        )?;
        Ok(LargeSearchAll {
            truncated: total > matches.len(),
            matches,
            total,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_literal_chunks(
        &mut self,
        needle: &str,
        start: u64,
        end_limit: Option<u64>,
        match_case: bool,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, usize),
        mut on_match: impl FnMut(&[u8], usize, u64, usize) -> std::ops::ControlFlow<()>,
    ) -> io::Result<usize> {
        let patterns = self.encode_patterns(needle, match_case);
        if patterns.is_empty() {
            return Ok(0);
        }
        let max_pat_len = patterns.iter().map(Vec::len).max().unwrap_or(1);
        let finders: Vec<_> = patterns
            .iter()
            .map(|p| (memchr::memmem::Finder::new(p), p.len()))
            .collect();
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let bom = self.bom.min(self.len);
        let mut pos = start.max(bom).min(self.len);
        if utf16 && pos.saturating_sub(bom) % 2 != 0 {
            pos = (pos + 1).min(self.len);
        }
        let scan_end = end_limit.map_or(self.len, |limit| {
            limit
                .saturating_add(max_pat_len as u64 + if utf16 { 2 } else { 1 })
                .min(self.len)
        });
        let chunk_bytes: u64 = SEARCH_CHUNK_BYTES;
        // An odd carry would misalign the code units of every later chunk.
        let carry_len = max_pat_len.saturating_sub(if utf16 { 2 } else { 1 });
        let mut buffer = Vec::with_capacity(chunk_bytes as usize + carry_len);
        let mut scratch = Vec::new();
        let mut total = 0usize;
        let mut last_match_end: u64 = 0;
        self.file.seek(SeekFrom::Start(pos))?;

        while pos < scan_end {
            if cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Search cancelled",
                ));
            }
            let carried = buffer.len();
            let read = (&mut self.file)
                .take((scan_end - pos).min(chunk_bytes))
                .read_to_end(&mut buffer)?;
            if read == 0 {
                break;
            }
            let haystack: &[u8] = if match_case {
                &buffer
            } else {
                self.lower_search_buf(&buffer, &mut scratch);
                &scratch
            };
            let base = pos - carried as u64;
            let mut cursor = 0;
            let mut earliest = EarliestMatch::new(&finders, haystack);
            while let Some((rel, pat_len)) = earliest.find(cursor) {
                let candidate = base + rel as u64;
                if end_limit.is_some_and(|limit| candidate >= limit) {
                    return Ok(total);
                }
                if (!utf16 || candidate.saturating_sub(bom) % 2 == 0)
                    && candidate >= last_match_end
                    && !self.may_split_crlf(&buffer, rel + pat_len, pos + read as u64)
                {
                    total += 1;
                    last_match_end = candidate + pat_len as u64;
                    if on_match(&buffer, rel, candidate, pat_len).is_break() {
                        return Ok(total);
                    }
                    cursor = rel + pat_len;
                } else {
                    cursor = rel + 1;
                }
            }
            pos += read as u64;
            on_progress(pos, total);
            let first = buffer.len().saturating_sub(carry_len);
            buffer.copy_within(first.., 0);
            buffer.truncate(buffer.len() - first);
        }
        Ok(total)
    }

    fn trim_chunk_end(&self, data: &[u8], at_eof: bool) -> usize {
        if at_eof || data.is_empty() {
            return data.len();
        }
        let mut end = whole_chars(data, self.encoding);
        if matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be) {
            if end >= 2 && utf16_word(&data[end - 2..end], self.encoding) == 13 {
                end -= 2;
            }
        } else if end > 0 && data[end - 1] == b'\r' {
            end -= 1;
        }
        end
    }

    fn align_carry_start(&self, data: &[u8], requested: usize) -> usize {
        let mut start = requested.min(data.len());
        match self.encoding {
            Encoding::Utf16Le | Encoding::Utf16Be => {
                start -= start % 2;
                if start + 1 < data.len() {
                    let word = utf16_word(&data[start..start + 2], self.encoding);
                    if (0xdc00..=0xdfff).contains(&word) {
                        start = (start + 2).min(data.len());
                    }
                }
                if start >= 2
                    && start + 1 < data.len()
                    && utf16_word(&data[start - 2..start], self.encoding) == 13
                    && utf16_word(&data[start..start + 2], self.encoding) == 10
                {
                    start = (start + 2).min(data.len());
                }
            }
            Encoding::Utf8 | Encoding::Utf8Bom => {
                while start < data.len() && (data[start] & 0xc0) == 0x80 {
                    start += 1;
                }
                if start > 0
                    && start < data.len()
                    && data[start - 1] == b'\r'
                    && data[start] == b'\n'
                {
                    start += 1;
                }
            }
            Encoding::Latin1 | Encoding::Windows1252 => {
                if start > 0
                    && start < data.len()
                    && data[start - 1] == b'\r'
                    && data[start] == b'\n'
                {
                    start += 1;
                }
            }
        }
        start
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_regex_chunks(
        &mut self,
        pattern: &str,
        start: u64,
        end_limit: Option<u64>,
        options: crate::search::SearchOptions,
        cancelled: impl Fn() -> bool,
        mut on_event: impl FnMut(RegexScanEvent<'_>) -> bool,
    ) -> io::Result<()> {
        let compiled = crate::search::CompiledQuery::compile(pattern, options)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let (re, word_re, whole_word) = match &compiled {
            crate::search::CompiledQuery::Regex {
                re,
                word_re,
                whole_word,
                ..
            } => (re, word_re.as_ref(), *whole_word),
            _ => unreachable!("regex compilation always yields Regex"),
        };
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let bom = self.bom.min(self.len);
        let mut pos = start.max(bom).min(self.len);
        if utf16 && pos.saturating_sub(bom) % 2 != 0 {
            pos = (pos + 1).min(self.len);
        }
        // Where the search goes on. A chunk starts with text that was searched before, and starting
        // over inside an earlier match would pair up later ones wrongly.
        let mut resume = pos;
        let chunk_bytes: u64 = SEARCH_CHUNK_BYTES;
        let carry_bytes: usize = 64 * 1024;
        let lookahead_bytes: usize = 4 * 1024;
        let scan_end = end_limit.map_or(self.len, |limit| {
            limit
                .saturating_add(lookahead_bytes as u64 + 8)
                .min(self.len)
        });
        let mut buffer = Vec::with_capacity(chunk_bytes as usize + carry_bytes);

        // Seed real-file lookbehind context when starting past BOM so \A, ^, and \b see true context.
        if pos > bom {
            let mut read_from = pos.saturating_sub(16).max(bom);
            if utf16 {
                read_from -= read_from.saturating_sub(bom) % 2;
            }
            let pre_len = (pos - read_from) as usize;
            buffer = self.read_at(read_from, pre_len)?;
            let actual_pos = read_from + buffer.len() as u64;
            if read_from > bom && !buffer.is_empty() {
                let mut skip = self.align_carry_start(&buffer, 0);
                if utf16 {
                    if skip + 1 < buffer.len()
                        && utf16_word(&buffer[skip..skip + 2], self.encoding) == 10
                    {
                        skip = (skip + 2).min(buffer.len());
                    }
                } else if skip < buffer.len() && buffer[skip] == b'\n' {
                    skip += 1;
                }
                buffer.drain(..skip.min(buffer.len()));
            }
            buffer.reserve(chunk_bytes as usize + carry_bytes);
            pos = actual_pos;
        }
        self.file.seek(SeekFrom::Start(pos))?;

        while pos < scan_end {
            if cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Search cancelled",
                ));
            }
            let carried = buffer.len();
            let read = (&mut self.file)
                .take((scan_end - pos).min(chunk_bytes))
                .read_to_end(&mut buffer)?;
            if read == 0 {
                break;
            }
            let next_pos = pos + read as u64;
            let at_eof = next_pos >= self.len;
            let valid_len = self.trim_chunk_end(&buffer, at_eof);
            let slice = &buffer[..valid_len];
            let base = pos - carried as u64;
            let has_lookbehind = base > self.bom;
            let has_lookahead = !at_eof;
            let max_raw_start = if has_lookahead {
                valid_len.saturating_sub(lookahead_bytes)
            } else {
                valid_len
            };

            let (norm_cow, identity) = decode_chunk_for_regex(slice, self.encoding)?;
            let mut mapper = NormToRawMapper::new(slice, self.encoding, identity);
            let min_raw_start = resume.saturating_sub(base) as usize;
            let mut scan_pos = if min_raw_start > 0 {
                mapper.advance_to_raw(min_raw_start)
            } else {
                0
            };
            if has_lookbehind {
                let first_char_len = norm_cow.chars().next().map_or(0, char::len_utf8);
                scan_pos = scan_pos.max(first_char_len);
            }

            let mut cached_word: Option<Option<regex::Match<'_>>> = None;
            while scan_pos <= norm_cow.len() {
                if cancelled() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Search cancelled",
                    ));
                }
                let Some(mut m) = re.find_at(&norm_cow, scan_pos) else {
                    break;
                };
                let raw_start = mapper.advance_to_norm(m.start());
                if end_limit.is_some_and(|limit| base + raw_start as u64 >= limit) {
                    return Ok(());
                }
                if has_lookahead && raw_start >= max_raw_start {
                    break;
                }
                if whole_word && !crate::search::is_whole_word_match(&norm_cow, m.start(), m.end())
                {
                    if let Some(wm) = crate::search::cached_word_match(
                        word_re,
                        &norm_cow,
                        &norm_cow,
                        m.start(),
                        &mut cached_word,
                    ) {
                        m = wm;
                    } else if m.start() < norm_cow.len() {
                        let next = norm_cow[m.start()..]
                            .chars()
                            .next()
                            .map_or(1, char::len_utf8);
                        scan_pos = m.start() + next;
                        continue;
                    } else {
                        break;
                    }
                }
                if has_lookahead && m.end() == norm_cow.len() {
                    break;
                }
                let raw_end = mapper.advance_to_norm(m.end());
                let candidate = base + raw_start as u64;
                if end_limit.is_some_and(|limit| candidate >= limit) {
                    return Ok(());
                }
                if candidate >= resume
                    && !on_event(RegexScanEvent::Match {
                        candidate,
                        raw_start,
                        raw_len: raw_end.saturating_sub(raw_start),
                        slice,
                    })
                {
                    return Ok(());
                }
                if m.end() > m.start() {
                    scan_pos = m.end();
                } else if m.end() < norm_cow.len() {
                    let next = norm_cow[m.end()..].chars().next().map_or(1, char::len_utf8);
                    scan_pos = m.end() + next;
                } else {
                    break;
                }
                resume = resume.max(base + mapper.advance_to_norm(scan_pos) as u64);
            }

            pos = next_pos;
            if !on_event(RegexScanEvent::Progress(pos)) {
                return Ok(());
            }
            let target = valid_len.saturating_sub(carry_bytes);
            let keep_from = self.align_carry_start(&buffer[..valid_len], target);
            buffer.copy_within(keep_from.., 0);
            buffer.truncate(buffer.len() - keep_from);
        }
        Ok(())
    }

    fn find_regex_with_progress(
        &mut self,
        pattern: &str,
        start: u64,
        end_limit: Option<u64>,
        options: crate::search::SearchOptions,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, u64),
    ) -> io::Result<Option<(u64, usize)>> {
        let total_len = end_limit.unwrap_or(self.len);
        let mut found = None;
        self.scan_regex_chunks(
            pattern,
            start,
            end_limit,
            options,
            cancelled,
            |event| match event {
                RegexScanEvent::Match {
                    candidate, raw_len, ..
                } => {
                    found = Some((candidate, raw_len));
                    false
                }
                RegexScanEvent::Progress(pos) => {
                    on_progress(pos.min(total_len), total_len);
                    true
                }
            },
        )?;
        Ok(found)
    }

    fn find_all_regex_with_progress(
        &mut self,
        pattern: &str,
        options: crate::search::SearchOptions,
        max_results: usize,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, usize),
    ) -> io::Result<LargeSearchAll> {
        let mut matches = Vec::new();
        let mut total = 0usize;
        let mut last_match_end: u64 = 0;
        let encoding = self.encoding;
        let bom = self.bom.min(self.len);
        self.scan_regex_chunks(
            pattern,
            bom,
            None,
            options,
            cancelled,
            |event| match event {
                RegexScanEvent::Match {
                    candidate,
                    raw_start,
                    raw_len,
                    slice,
                } => {
                    if candidate >= last_match_end {
                        total += 1;
                        last_match_end = candidate + raw_len.max(1) as u64;
                        if matches.len() < max_results {
                            let snippet = snippet_from_buffer_with_encoding(
                                slice,
                                encoding,
                                raw_start,
                                raw_len.min(120),
                            );
                            let end = raw_start.saturating_add(raw_len).min(slice.len());
                            let utf16_len =
                                raw_utf16_len(&slice[raw_start.min(end)..end], encoding);
                            matches.push(LargeMatch {
                                offset: candidate,
                                byte_len: raw_len,
                                utf16_len,
                                snippet,
                            });
                        }
                    }
                    true
                }
                RegexScanEvent::Progress(pos) => {
                    on_progress(pos, total);
                    true
                }
            },
        )?;

        Ok(LargeSearchAll {
            truncated: total > matches.len(),
            matches,
            total,
        })
    }

    #[cfg(test)]
    pub fn find_prev(
        &mut self,
        needle: &str,
        before: u64,
        wrap: bool,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Option<u64>> {
        self.find_prev_with_progress(
            needle,
            before,
            wrap,
            crate::search::SearchOptions {
                match_case: true,
                regex: false,
                whole_word: false,
            },
            cancelled,
            |_, _| {},
        )
        .map(|hit| hit.map(|(offset, _)| offset))
    }

    /// Finds the last match whose start offset lies strictly before `before_offset`,
    /// scanning backward in bounded overlapping chunks. When `wrap` is true and no match
    /// exists in `bom..before_offset`, wraps around and searches `before_offset..self.len`.
    pub fn find_prev_with_progress(
        &mut self,
        needle: &str,
        before_offset: u64,
        wrap: bool,
        options: crate::search::SearchOptions,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, u64),
    ) -> io::Result<Option<(u64, usize)>> {
        let bom = self.bom.min(self.len);
        let limit = before_offset.clamp(bom, self.len);
        let total_span = if wrap {
            self.len.saturating_sub(bom)
        } else {
            limit.saturating_sub(bom)
        };
        if needle.is_empty() {
            return Ok((limit > bom || wrap).then_some((limit, 0)));
        }
        let first_span = limit.saturating_sub(bom);
        let hit = self.find_prev_in_range_with_chunk(
            needle,
            bom,
            limit,
            SEARCH_CHUNK_BYTES,
            options,
            &cancelled,
            |done, _| on_progress(done.min(first_span), total_span),
        )?;
        if hit.is_some() || !wrap || limit >= self.len {
            return Ok(hit);
        }
        self.find_prev_in_range_with_chunk(
            needle,
            limit,
            self.len,
            SEARCH_CHUNK_BYTES,
            options,
            cancelled,
            |done, _| on_progress(first_span.saturating_add(done).min(total_span), total_span),
        )
    }

    fn align_offset_down(&mut self, offset: u64, min_start: u64) -> u64 {
        let bom = self.bom.min(self.len);
        let floor = min_start.max(bom).min(self.len);
        let mut pos = offset.clamp(floor, self.len);
        match self.encoding {
            Encoding::Utf16Le | Encoding::Utf16Be => {
                pos -= pos.saturating_sub(bom) % 2;
                if pos > floor && pos + 1 < self.len {
                    if let Ok(pair) = self.read_at(pos, 2) {
                        if pair.len() == 2
                            && (0xdc00..=0xdfff).contains(&utf16_word(&pair, self.encoding))
                        {
                            pos = pos.saturating_sub(2).max(floor);
                        }
                    }
                }
            }
            Encoding::Utf8 | Encoding::Utf8Bom => {
                if pos > floor && pos < self.len {
                    let probe_from = pos.saturating_sub(3).max(floor);
                    let probe_len = (pos - probe_from + 1).min(self.len - probe_from) as usize;
                    if let Ok(probe) = self.read_at(probe_from, probe_len) {
                        let mut rel = (pos - probe_from) as usize;
                        while rel > 0 && rel < probe.len() && (probe[rel] & 0xc0) == 0x80 {
                            rel -= 1;
                        }
                        pos = probe_from + rel as u64;
                    }
                }
            }
            Encoding::Latin1 | Encoding::Windows1252 => {}
        }
        pos.max(floor)
    }

    #[allow(clippy::too_many_arguments)]
    fn find_prev_in_range_with_chunk(
        &mut self,
        needle: &str,
        start: u64,
        before_offset: u64,
        chunk_bytes: u64,
        options: crate::search::SearchOptions,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, u64),
    ) -> io::Result<Option<(u64, usize)>> {
        let bom = self.bom.min(self.len);
        let min_start = start.max(bom).min(self.len);
        let limit = before_offset.max(bom).min(self.len);
        if limit <= min_start {
            return Ok(None);
        }
        if needle.is_empty() {
            return Ok(Some((limit, 0)));
        }
        let step = chunk_bytes.max(1);
        let total_span = limit - min_start;
        let mut band_end = limit;

        if let Some((pattern, regex_opts)) = regex_fallback(needle, options) {
            while band_end > min_start {
                if cancelled() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Search cancelled",
                    ));
                }
                let raw_start = band_end.saturating_sub(step).max(min_start);
                let band_start = self.align_offset_down(raw_start, min_start);
                if band_start >= band_end {
                    break;
                }
                let mut last: Option<(u64, usize)> = None;
                self.scan_regex_chunks(
                    &pattern,
                    band_start,
                    Some(band_end),
                    regex_opts,
                    &cancelled,
                    |event| {
                        if let RegexScanEvent::Match {
                            candidate, raw_len, ..
                        } = event
                        {
                            last = Some((candidate, raw_len));
                        }
                        true
                    },
                )?;
                on_progress(limit - band_start, total_span);
                if last.is_some() {
                    return Ok(last);
                }
                band_end = band_start;
            }
            return Ok(None);
        }

        let patterns = self.encode_patterns(needle, options.match_case);
        if patterns.is_empty() {
            return Ok(None);
        }
        let max_pat_len = patterns.iter().map(Vec::len).max().unwrap_or(1) as u64;

        while band_end > min_start {
            if cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Search cancelled",
                ));
            }
            let raw_start = band_end.saturating_sub(step).max(min_start);
            let band_start = self.align_offset_down(raw_start, min_start);
            if band_start >= band_end {
                break;
            }
            let mut last: Option<(u64, usize)> = None;
            self.scan_literal_chunks(
                needle,
                band_start,
                Some(band_end),
                options.match_case,
                &cancelled,
                |_, _| {},
                |_, _, candidate, pat_len| {
                    last = Some((candidate, pat_len));
                    std::ops::ControlFlow::Continue(())
                },
            )?;
            if let Some((cand, _)) = last {
                // Re-check a one-pattern lookbehind when the hit sits right at the chunk edge
                // so left-to-right non-overlapping parity matches forward Find All (e.g. "aa" in "aaa").
                if band_start > min_start && cand < band_start.saturating_add(max_pat_len) {
                    let lb_start =
                        self.align_offset_down(band_start.saturating_sub(max_pat_len), min_start);
                    if lb_start < band_start {
                        let mut last_lb: Option<(u64, usize)> = None;
                        self.scan_literal_chunks(
                            needle,
                            lb_start,
                            Some(band_end),
                            options.match_case,
                            &cancelled,
                            |_, _| {},
                            |_, _, candidate, pat_len| {
                                last_lb = Some((candidate, pat_len));
                                std::ops::ControlFlow::Continue(())
                            },
                        )?;
                        on_progress(limit - band_start, total_span);
                        return Ok(last_lb.or(last));
                    }
                }
                on_progress(limit - band_start, total_span);
                return Ok(last);
            }
            on_progress(limit - band_start, total_span);
            band_end = band_start;
        }
        Ok(None)
    }

    /// Streams the file line-by-line in bounded chunks, returning matching (or inverted)
    /// lines with exact raw file byte offsets for click-to-jump via `page_with_match`.
    #[allow(clippy::too_many_arguments)]
    pub fn filter_lines_with_progress(
        &mut self,
        query: &str,
        options: crate::search::SearchOptions,
        invert: bool,
        max_lines: usize,
        max_snippet_chars: usize,
        cancelled: impl Fn() -> bool,
        on_progress: impl FnMut(u64, usize),
    ) -> io::Result<crate::search::LargeFilterResult> {
        self.filter_lines_with_chunk(
            query,
            options,
            invert,
            max_lines,
            max_snippet_chars,
            SEARCH_CHUNK_BYTES,
            cancelled,
            on_progress,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn filter_lines_with_chunk(
        &mut self,
        query: &str,
        options: crate::search::SearchOptions,
        invert: bool,
        max_lines: usize,
        max_snippet_chars: usize,
        chunk_bytes: u64,
        cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(u64, usize),
    ) -> io::Result<crate::search::LargeFilterResult> {
        let compiled = crate::search::CompiledQuery::compile(query, options)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        let bom = self.bom.min(self.len);
        let utf16 = matches!(self.encoding, Encoding::Utf16Le | Encoding::Utf16Be);
        let encoding = self.encoding;
        let step = chunk_bytes.max(16);
        let mut pos = bom;
        let mut pending: Vec<u8> = Vec::new();
        let mut pending_offset: u64 = bom;
        let mut lines = Vec::new();
        let mut total_matching = 0usize;
        let mut total_lines = 0usize;
        self.file.seek(SeekFrom::Start(pos))?;

        let emit_line =
            |line_offset: u64,
             raw_line: &[u8],
             total_lines: &mut usize,
             total_matching: &mut usize,
             lines: &mut Vec<crate::search::LargeFilteredLine>| {
                *total_lines += 1;
                let decoded = decode_large_slice(raw_line, encoding)
                    .map(|(text, _)| text)
                    .unwrap_or_default();
                let trimmed = decoded.strip_suffix('\r').unwrap_or(&decoded);
                let sanitized = if trimmed.contains('\0') {
                    std::borrow::Cow::Owned(trimmed.replace('\0', "\u{FFFD}"))
                } else {
                    std::borrow::Cow::Borrowed(trimmed)
                };
                if crate::search::line_matches(&compiled, &sanitized, invert) {
                    *total_matching += 1;
                    if lines.len() < max_lines {
                        lines.push(crate::search::LargeFilteredLine {
                            offset: line_offset,
                            byte_len: raw_line.len(),
                            snippet: crate::search::truncate_line_snippet(
                                &sanitized,
                                max_snippet_chars,
                            ),
                        });
                    }
                }
            };

        while pos < self.len {
            if cancelled() {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Filter cancelled",
                ));
            }
            let read = (&mut self.file)
                .take((self.len - pos).min(step))
                .read_to_end(&mut pending)?;
            if read == 0 {
                break;
            }
            pos += read as u64;
            let at_eof = pos >= self.len;
            let mut cursor = 0usize;

            loop {
                if total_lines & 0x0FFF == 0 && cancelled() {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Filter cancelled",
                    ));
                }
                let found_break = if utf16 {
                    let units = pending[cursor..].chunks_exact(2);
                    units.enumerate().find_map(|(idx, pair)| {
                        let w = utf16_word(pair, encoding);
                        (w == 10 || w == 13).then_some((cursor + idx * 2, w))
                    })
                } else {
                    memchr::memchr2(b'\r', b'\n', &pending[cursor..]).map(|rel| {
                        let at = cursor + rel;
                        (at, pending[at] as u16)
                    })
                };

                let Some((brk_at, brk_word)) = found_break else {
                    break;
                };
                if brk_word == 13 {
                    let unit_len = if utf16 { 2 } else { 1 };
                    let after_cr = brk_at + unit_len;
                    if after_cr >= pending.len() && !at_eof {
                        // Hold CR across the chunk boundary so CRLF stays one line break.
                        break;
                    }
                    let line_offset = pending_offset + cursor as u64;
                    emit_line(
                        line_offset,
                        &pending[cursor..brk_at],
                        &mut total_lines,
                        &mut total_matching,
                        &mut lines,
                    );
                    let is_crlf = if utf16 {
                        after_cr + 1 < pending.len()
                            && utf16_word(&pending[after_cr..after_cr + 2], encoding) == 10
                    } else {
                        after_cr < pending.len() && pending[after_cr] == b'\n'
                    };
                    cursor = after_cr + if is_crlf { unit_len } else { 0 };
                } else {
                    let unit_len = if utf16 { 2 } else { 1 };
                    let line_offset = pending_offset + cursor as u64;
                    emit_line(
                        line_offset,
                        &pending[cursor..brk_at],
                        &mut total_lines,
                        &mut total_matching,
                        &mut lines,
                    );
                    cursor = brk_at + unit_len;
                }
            }

            if cursor > 0 {
                pending_offset += cursor as u64;
                pending.drain(..cursor);
            }

            // Guard against pathologically long single-line files without exhausting RAM.
            if !at_eof && pending.len() >= MAX_FILTER_LINE_BYTES {
                let cut = whole_chars(&pending, encoding);
                if cut > 0 {
                    emit_line(
                        pending_offset,
                        &pending[..cut],
                        &mut total_lines,
                        &mut total_matching,
                        &mut lines,
                    );
                    pending_offset += cut as u64;
                    pending.drain(..cut);
                }
            }

            on_progress(pos, total_matching);
        }

        if !pending.is_empty() {
            emit_line(
                pending_offset,
                &pending,
                &mut total_lines,
                &mut total_matching,
                &mut lines,
            );
        }

        Ok(crate::search::LargeFilterResult {
            truncated: total_matching > lines.len(),
            lines,
            total_matching,
            total_lines,
        })
    }
}

enum RegexScanEvent<'a> {
    Match {
        candidate: u64,
        raw_start: usize,
        raw_len: usize,
        slice: &'a [u8],
    },
    Progress(u64),
}

fn regex_fallback(
    needle: &str,
    options: crate::search::SearchOptions,
) -> Option<(String, crate::search::SearchOptions)> {
    if options.regex {
        Some((needle.to_string(), options))
    } else if options.whole_word || (!options.match_case && !needle.is_ascii()) {
        Some((
            regex::escape(&crate::search::normalize_newlines(needle)),
            crate::search::SearchOptions {
                regex: true,
                ..options
            },
        ))
    } else {
        None
    }
}

fn snippet_from_buffer_with_encoding(
    buffer: &[u8],
    enc: Encoding,
    at: usize,
    pat_len: usize,
) -> String {
    let utf16 = matches!(enc, Encoding::Utf16Le | Encoding::Utf16Be);
    let pad = if utf16 { 96 } else { 48 };
    let mut s = at.saturating_sub(pad);
    let mut e = (at + pat_len + pad).min(buffer.len());
    if utf16 {
        s -= s % 2;
        e -= (e - s) % 2;
    } else if matches!(enc, Encoding::Utf8 | Encoding::Utf8Bom) {
        while s < at && (buffer[s] & 0xc0) == 0x80 {
            s += 1;
        }
        while e > at + pat_len && e < buffer.len() && (buffer[e] & 0xc0) == 0x80 {
            e -= 1;
        }
    }
    let raw = decode_large_slice(&buffer[s..e], enc)
        .map(|(text, _)| text)
        .unwrap_or_default();
    raw.chars()
        .map(|c| match c {
            '\r' | '\n' | '\t' => ' ',
            '\0' => '\u{FFFD}',
            _ => c,
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn raw_utf16_len(raw: &[u8], enc: Encoding) -> usize {
    let mut ri = 0usize;
    let mut u16_len = 0usize;
    while let Some((step_raw, _, step_u16)) = next_norm_step(raw, ri, enc) {
        ri += step_raw;
        u16_len += step_u16;
    }
    u16_len
}

/// Returns `(step_raw_bytes, step_norm_utf8_bytes, step_norm_utf16_units)` at `raw[ri..]`.
pub(super) fn next_norm_step(
    raw: &[u8],
    ri: usize,
    enc: Encoding,
) -> Option<(usize, usize, usize)> {
    match enc {
        Encoding::Utf8 | Encoding::Utf8Bom => {
            if ri >= raw.len() {
                return None;
            }
            // One character is at most 4 bytes; validating more makes a full walk quadratic.
            let head = &raw[ri..raw.len().min(ri + 4)];
            let (ch, ch_raw_len) = match std::str::from_utf8(head) {
                Ok(valid) => {
                    let ch = valid.chars().next().unwrap();
                    (ch, ch.len_utf8())
                }
                Err(err) => {
                    let ok = err.valid_up_to();
                    if ok > 0 {
                        let ch = std::str::from_utf8(&head[..ok])
                            .unwrap()
                            .chars()
                            .next()
                            .unwrap();
                        (ch, ch.len_utf8())
                    } else {
                        let bad_len = err.error_len().unwrap_or(head.len());
                        ('\u{FFFD}', bad_len)
                    }
                }
            };
            if ch == '\r' {
                let step = 1 + usize::from(raw.get(ri + 1) == Some(&b'\n'));
                Some((step, 1, 1))
            } else {
                Some((ch_raw_len, ch.len_utf8(), ch.len_utf16()))
            }
        }
        Encoding::Latin1 | Encoding::Windows1252 => {
            if ri >= raw.len() {
                return None;
            }
            let b = raw[ri];
            if b == b'\r' {
                Some((1 + usize::from(raw.get(ri + 1) == Some(&b'\n')), 1, 1))
            } else {
                let ch = enc.decode_single_byte(b);
                Some((1, ch.len_utf8(), ch.len_utf16()))
            }
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            if ri + 1 >= raw.len() {
                return None;
            }
            let w0 = utf16_word(&raw[ri..ri + 2], enc);
            if w0 == 13 {
                let is_crlf = ri + 3 < raw.len() && utf16_word(&raw[ri + 2..ri + 4], enc) == 10;
                Some((if is_crlf { 4 } else { 2 }, 1, 1))
            } else if (0xd800..=0xdbff).contains(&w0) && ri + 3 < raw.len() {
                let w1 = utf16_word(&raw[ri + 2..ri + 4], enc);
                if (0xdc00..=0xdfff).contains(&w1) {
                    Some((4, 4, 2))
                } else {
                    Some((2, 3, 1))
                }
            } else {
                let ch = char::from_u32(u32::from(w0)).unwrap_or('\u{FFFD}');
                Some((2, ch.len_utf8(), ch.len_utf16()))
            }
        }
    }
}

pub(super) struct NormToRawMapper<'a> {
    raw: &'a [u8],
    enc: Encoding,
    identity: bool,
    ri: usize,
    ni: usize,
}

impl<'a> NormToRawMapper<'a> {
    pub(super) fn new(raw: &'a [u8], enc: Encoding, identity: bool) -> Self {
        Self {
            raw,
            enc,
            identity,
            ri: 0,
            ni: 0,
        }
    }

    pub(super) fn advance_to_norm(&mut self, target_ni: usize) -> usize {
        if self.identity {
            return target_ni.min(self.raw.len());
        }
        while self.ni < target_ni {
            let Some((step_raw, step_norm_utf8, _)) = next_norm_step(self.raw, self.ri, self.enc)
            else {
                return self.raw.len();
            };
            self.ri += step_raw;
            self.ni += step_norm_utf8;
        }
        self.ri
    }

    pub(super) fn advance_to_raw(&mut self, target_ri: usize) -> usize {
        if self.identity {
            if let Ok(s) = std::str::from_utf8(self.raw) {
                let mut pos = target_ri.min(s.len());
                while pos < s.len() && !s.is_char_boundary(pos) {
                    pos += 1;
                }
                self.ri = pos;
                self.ni = pos;
                return pos;
            }
        }
        while self.ri < target_ri {
            let Some((step_raw, step_norm_utf8, _)) = next_norm_step(self.raw, self.ri, self.enc)
            else {
                break;
            };
            self.ri += step_raw;
            self.ni += step_norm_utf8;
        }
        self.ni
    }
}

/// Finds the earliest match of several patterns in one chunk. It remembers where each pattern
/// comes next, so one that is rare or absent is not searched for again after every match.
struct EarliestMatch<'a> {
    finders: &'a [(memchr::memmem::Finder<'a>, usize)],
    haystack: &'a [u8],
    next: Vec<Option<usize>>,
}

impl<'a> EarliestMatch<'a> {
    fn new(finders: &'a [(memchr::memmem::Finder<'a>, usize)], haystack: &'a [u8]) -> Self {
        let next = finders.iter().map(|(f, _)| f.find(haystack)).collect();
        Self {
            finders,
            haystack,
            next,
        }
    }

    /// The first match at or after `from`, which must not go back, and its length.
    fn find(&mut self, from: usize) -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize)> = None;
        for ((finder, pat_len), next) in self.finders.iter().zip(&mut self.next) {
            if next.is_some_and(|at| at < from) {
                *next = finder.find(&self.haystack[from..]).map(|at| from + at);
            }
            if let Some(at) = *next {
                if best.is_none_or(|(best_at, _)| at < best_at) {
                    best = Some((at, *pat_len));
                }
            }
        }
        best
    }
}

pub(super) fn decode_chunk_for_regex(
    raw: &[u8],
    enc: Encoding,
) -> io::Result<(std::borrow::Cow<'_, str>, bool)> {
    if matches!(enc, Encoding::Utf8 | Encoding::Utf8Bom) && !raw.contains(&b'\r') {
        if let Ok(valid) = std::str::from_utf8(raw) {
            return Ok((std::borrow::Cow::Borrowed(valid), true));
        }
    }
    let (decoded, _) = decode_large_slice(raw, enc)?;
    let decoded = normalize(decoded);
    Ok((std::borrow::Cow::Owned(decoded), false))
}

fn map_raw_slice_to_utf16(
    raw: &[u8],
    enc: Encoding,
    page_start: u64,
    page_end: u64,
    raw_start: u64,
    raw_len: usize,
) -> io::Result<Option<(i32, i32)>> {
    if page_end < page_start || page_end - page_start > PAGE_BYTES {
        return Err(invalid("Page range exceeds PAGE_BYTES"));
    }
    let raw_end = raw_start.saturating_add(raw_len as u64);
    if raw_start < page_start || raw_start > page_end || (raw_start == page_end && raw_len > 0) {
        return Ok(None);
    }
    if raw.is_empty() {
        return Ok(Some((0, 0)));
    }
    let clamped_raw_end = raw_end.min(page_end);
    let target_start = (raw_start - page_start) as usize;
    let target_end = (clamped_raw_end - page_start) as usize;

    let mut ri = 0usize;
    let mut utf16_pos = 0usize;
    let mut out_start = (target_start == 0).then_some(0usize);
    let mut out_end = (target_end == 0).then_some(0usize);

    while let Some((step_raw, _, step_u16)) = next_norm_step(raw, ri, enc) {
        let next_ri = ri + step_raw;
        let next_u16 = utf16_pos + step_u16;
        if out_start.is_none() && target_start < next_ri {
            out_start = Some(utf16_pos);
        }
        if out_end.is_none() && target_end <= next_ri {
            out_end = Some(if target_end <= ri {
                utf16_pos
            } else {
                next_u16
            });
        }
        ri = next_ri;
        utf16_pos = next_u16;
        if out_start.is_some() && out_end.is_some() {
            break;
        }
    }

    let s = out_start.unwrap_or(utf16_pos);
    let e = out_end.unwrap_or(utf16_pos);
    let s_i32 = i32::try_from(s).map_err(|_| invalid("UTF-16 offset overflow"))?;
    let e_i32 = i32::try_from(e).map_err(|_| invalid("UTF-16 offset overflow"))?;
    Ok(Some((s_i32, e_i32)))
}

#[cfg(test)]
mod bl150_tests {
    use crate::document::{LargeFile, Opened, open_paged};
    use crate::search::SearchOptions;
    use std::io::Write;
    use std::path::Path;

    fn open_large(path: &Path) -> LargeFile {
        match open_paged(path, None, || false, |_, _| {}).unwrap() {
            Opened::Large(file) => file,
            Opened::Text { .. } => panic!("expected Opened::Large"),
        }
    }

    #[test]
    fn find_in_range_stops_at_end_for_literal_and_regex() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        let before = "x".repeat(128);
        let after = " ".repeat(128);
        write!(temp, "{before}NEEDLE{after}NEEDLE").unwrap();
        temp.flush().unwrap();
        let first_offset = before.len() as u64;
        let second_offset = (before.len() + "NEEDLE".len() + after.len()) as u64;

        let mut file = open_large(temp.path());
        let lit_opts = SearchOptions::default();
        assert_eq!(
            file.find_in_range_with_progress(
                "NEEDLE",
                0,
                first_offset,
                lit_opts,
                || false,
                |_, _| {}
            )
            .unwrap(),
            None
        );
        assert_eq!(
            file.find_in_range_with_progress(
                "NEEDLE",
                0,
                first_offset + 1,
                lit_opts,
                || false,
                |_, _| {}
            )
            .unwrap(),
            Some((first_offset, 6))
        );
        // Does not re-scan past end_limit to find the second match.
        assert_eq!(
            file.find_in_range_with_progress(
                "NEEDLE",
                first_offset + 6,
                second_offset,
                lit_opts,
                || false,
                |_, _| {}
            )
            .unwrap(),
            None
        );

        let re_opts = SearchOptions {
            regex: true,
            ..SearchOptions::default()
        };
        assert_eq!(
            file.find_in_range_with_progress(
                r"NEED\w+",
                0,
                first_offset + 1,
                re_opts,
                || false,
                |_, _| {}
            )
            .unwrap(),
            Some((first_offset, 6))
        );
        assert_eq!(
            file.find_in_range_with_progress(
                r"NEED\w+",
                first_offset + 6,
                second_offset,
                re_opts,
                || false,
                |_, _| {}
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn find_in_range_never_scans_past_end_across_chunks() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        let chunk = vec![b'a'; 1024 * 1024];
        temp.write_all(&chunk).unwrap();
        temp.write_all(&chunk).unwrap();
        temp.write_all(b"TAIL").unwrap();
        temp.flush().unwrap();
        let mut file = open_large(temp.path());
        let mut max_pos = 0u64;
        let hit = file
            .find_in_range_with_progress(
                "TAIL",
                0,
                512 * 1024,
                SearchOptions::default(),
                || false,
                |pos, total| {
                    assert_eq!(total, 512 * 1024);
                    max_pos = max_pos.max(pos);
                },
            )
            .unwrap();
        assert_eq!(hit, None);
        assert!(max_pos <= 512 * 1024);
    }

    #[test]
    fn page_with_match_matches_map_raw_range_to_utf16() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        let content = "line1\r\nhello 😀 HIT end\r\nline3";
        temp.write_all(content.as_bytes()).unwrap();
        temp.flush().unwrap();
        let hit_offset = content.find("HIT").unwrap() as u64;

        let mut file = open_large(temp.path());
        let (page, mapped) = file.page_with_match(hit_offset, hit_offset, 3).unwrap();
        let expected_page = file.page(hit_offset).unwrap();
        let expected_map = file
            .map_raw_range_to_utf16(&expected_page, hit_offset, 3)
            .unwrap();
        assert_eq!(page.start, expected_page.start);
        assert_eq!(page.end, expected_page.end);
        assert_eq!(page.text, expected_page.text);
        assert_eq!(page.had_invalid_utf8, expected_page.had_invalid_utf8);
        assert_eq!(mapped, expected_map);
        assert!(mapped.is_some());

        let (page2, out_of_range) = file.page_with_match(0, page.end + 10, 3).unwrap();
        assert_eq!(page2.start, 0);
        assert_eq!(out_of_range, None);
    }
}

#[cfg(test)]
mod bl156_tests {
    use super::SEARCH_CHUNK_BYTES;
    use crate::document::{LargeFile, Opened, open_paged};
    use crate::search::SearchOptions;
    use std::io::Write;
    use std::path::Path;

    fn open_large(path: &Path) -> LargeFile {
        match open_paged(path, None, || false, |_, _| {}).unwrap() {
            Opened::Large(file) => file,
            Opened::Text { .. } => panic!("expected Opened::Large"),
        }
    }

    #[test]
    fn find_prev_crosses_chunk_edges_and_wraps() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        let mut data = vec![b'.'; 320];
        let p1 = 5usize;
        let p2 = 62usize; // straddles 64-byte chunk edge!
        let p3 = 128usize; // starts right on 64-byte chunk edge!
        let p4 = 250usize;
        for pos in [p1, p2, p3, p4] {
            data[pos..pos + 6].copy_from_slice(b"NEEDLE");
        }
        temp.write_all(&data).unwrap();
        temp.flush().unwrap();

        let mut file = open_large(temp.path());
        let opts = SearchOptions::default();

        // Walk backward through every occurrence using 64-byte chunks.
        let r4 = file
            .find_prev_in_range_with_chunk("NEEDLE", 0, 320, 64, opts, || false, |_, _| {})
            .unwrap();
        assert_eq!(r4, Some((p4 as u64, 6)));

        let r3 = file
            .find_prev_in_range_with_chunk("NEEDLE", 0, p4 as u64, 64, opts, || false, |_, _| {})
            .unwrap();
        assert_eq!(r3, Some((p3 as u64, 6)));

        let r2 = file
            .find_prev_in_range_with_chunk("NEEDLE", 0, p3 as u64, 64, opts, || false, |_, _| {})
            .unwrap();
        assert_eq!(r2, Some((p2 as u64, 6)));

        let r1 = file
            .find_prev_in_range_with_chunk("NEEDLE", 0, p2 as u64, 64, opts, || false, |_, _| {})
            .unwrap();
        assert_eq!(r1, Some((p1 as u64, 6)));

        let none = file
            .find_prev_in_range_with_chunk("NEEDLE", 0, p1 as u64, 64, opts, || false, |_, _| {})
            .unwrap();
        assert_eq!(none, None);

        // Wrap-around from before first match lands on the last match in the file.
        assert_eq!(
            file.find_prev("NEEDLE", p1 as u64, false, || false)
                .unwrap(),
            None
        );
        assert_eq!(
            file.find_prev("NEEDLE", p1 as u64, true, || false).unwrap(),
            Some(p4 as u64)
        );
    }

    #[test]
    fn find_prev_crosses_production_1mib_chunk_boundary() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        let edge = SEARCH_CHUNK_BYTES as usize;
        let mut data = vec![b'x'; edge + 1024];
        data[edge - 3..edge + 3].copy_from_slice(b"BRIDGE");
        data[100..106].copy_from_slice(b"BRIDGE");
        temp.write_all(&data).unwrap();
        temp.flush().unwrap();

        let mut file = open_large(temp.path());
        assert_eq!(
            file.find_prev("BRIDGE", data.len() as u64, false, || false)
                .unwrap(),
            Some((edge - 3) as u64)
        );
        assert_eq!(
            file.find_prev("BRIDGE", (edge - 3) as u64, false, || false)
                .unwrap(),
            Some(100)
        );
    }

    #[test]
    fn find_prev_overlapping_literal_matches_forward_parity() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        // "baaa" with chunk edge splitting the "aaa" run:
        // forward find_all("aa") finds [1..3], NOT [2..4].
        let mut data = vec![b'.'; 128];
        data[62..66].copy_from_slice(b"baaa");
        temp.write_all(&data).unwrap();
        temp.flush().unwrap();

        let mut file = open_large(temp.path());
        let hit = file
            .find_prev_in_range_with_chunk(
                "aa",
                0,
                128,
                64,
                SearchOptions::default(),
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(hit, Some((63, 2)));
    }

    #[test]
    fn find_prev_regex_utf8_zero_match_and_cancellation() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        let text = "héllo café_01 😀\nworld café_02\nend\n";
        temp.write_all(text.as_bytes()).unwrap();
        temp.flush().unwrap();
        let off1 = text.find("café_01").unwrap() as u64;
        let off2 = text.find("café_02").unwrap() as u64;
        let len1 = "café_01".len();
        let len2 = "café_02".len();

        let mut file = open_large(temp.path());
        let re_opts = SearchOptions {
            match_case: false,
            regex: true,
            whole_word: true,
        };
        assert_eq!(
            file.find_prev_in_range_with_chunk(
                r"CAFÉ_\d+",
                0,
                text.len() as u64,
                16,
                re_opts,
                || false,
                |_, _| {}
            )
            .unwrap(),
            Some((off2, len2))
        );
        assert_eq!(
            file.find_prev_in_range_with_chunk(
                r"CAFÉ_\d+",
                0,
                off2,
                16,
                re_opts,
                || false,
                |_, _| {}
            )
            .unwrap(),
            Some((off1, len1))
        );
        // Zero match.
        assert_eq!(
            file.find_prev_with_progress(
                r"missing_\d+",
                text.len() as u64,
                true,
                re_opts,
                || false,
                |_, _| {}
            )
            .unwrap(),
            None
        );
        // Cancellation returns Interrupted.
        let err = file
            .find_prev_with_progress(
                "café",
                text.len() as u64,
                true,
                SearchOptions::default(),
                || true,
                |_, _| {},
            )
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    }

    #[test]
    fn find_prev_utf16_le_respects_bom_and_alignment() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        let content = "hi 😀\r\nTAG one\r\nTAG two\r\n";
        let mut bytes = vec![0xFF, 0xFE];
        for unit in content.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        temp.write_all(&bytes).unwrap();
        temp.flush().unwrap();

        let tag1_off = 2 + content[..content.find("TAG one").unwrap()]
            .encode_utf16()
            .count() as u64
            * 2;
        let tag2_off = 2 + content[..content.find("TAG two").unwrap()]
            .encode_utf16()
            .count() as u64
            * 2;

        let mut file = open_large(temp.path());
        assert_eq!(
            file.find_prev_in_range_with_chunk(
                "TAG",
                0,
                bytes.len() as u64,
                16,
                SearchOptions::default(),
                || false,
                |_, _| {}
            )
            .unwrap(),
            Some((tag2_off, 6))
        );
        assert_eq!(
            file.find_prev_in_range_with_chunk(
                "TAG",
                0,
                tag2_off,
                16,
                SearchOptions::default(),
                || false,
                |_, _| {}
            )
            .unwrap(),
            Some((tag1_off, 6))
        );
        // Wrap around from tag1 lands back on tag2.
        assert_eq!(
            file.find_prev("TAG", tag1_off, true, || false).unwrap(),
            Some(tag2_off)
        );
    }

    #[test]
    fn filter_lines_streams_across_chunks_with_crlf_and_page_with_match() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        let content = "INFO start\r\nERROR first 😀 fail\r\nWARN mid\r\nERROR second fail\r\n";
        temp.write_all(content.as_bytes()).unwrap();
        temp.flush().unwrap();
        let err1_off = content.find("ERROR first").unwrap() as u64;
        let err2_off = content.find("ERROR second").unwrap() as u64;

        let mut file = open_large(temp.path());
        let res = file
            .filter_lines_with_chunk(
                "error",
                SearchOptions::default(),
                false,
                100,
                120,
                17,
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(res.total_lines, 4);
        assert_eq!(res.total_matching, 2);
        assert!(!res.truncated);
        assert_eq!(res.lines[0].offset, err1_off);
        assert_eq!(res.lines[0].snippet, "ERROR first 😀 fail");
        assert_eq!(res.lines[1].offset, err2_off);
        assert_eq!(res.lines[1].snippet, "ERROR second fail");

        // Jump-back coordinate mapping via page_with_match selects exact line.
        let (page, mapped) = file
            .page_with_match(
                res.lines[0].offset,
                res.lines[0].offset,
                res.lines[0].byte_len,
            )
            .unwrap();
        let (s, e) = mapped.unwrap();
        let u16_slice: Vec<u16> = page.text.encode_utf16().collect();
        let selected = String::from_utf16(&u16_slice[s as usize..e as usize]).unwrap();
        assert_eq!(selected, "ERROR first 😀 fail");

        // Invert mode returns INFO and WARN lines.
        let inv = file
            .filter_lines_with_chunk(
                "error",
                SearchOptions::default(),
                true,
                100,
                120,
                17,
                || false,
                |_, _| {},
            )
            .unwrap();
        assert_eq!(inv.total_lines, 4);
        assert_eq!(inv.total_matching, 2);
        assert_eq!(inv.lines[0].snippet, "INFO start");
        assert_eq!(inv.lines[1].snippet, "WARN mid");

        // Cancellation returns Interrupted.
        let err = file
            .filter_lines_with_chunk(
                "error",
                SearchOptions::default(),
                false,
                100,
                120,
                17,
                || true,
                |_, _| {},
            )
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    }

    #[test]
    fn utf16_to_raw_offset_handles_bom_crlf_and_surrogates() {
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        let mut raw = vec![0xEF, 0xBB, 0xBF];
        raw.extend_from_slice("ab😀\r\nTARGET\r\n".as_bytes());
        temp.write_all(&raw).unwrap();
        temp.flush().unwrap();

        let mut file = open_large(temp.path());
        let page = file.page(0).unwrap();
        let expected_target = raw.windows(6).position(|w| w == b"TARGET").unwrap() as u64;
        // UTF-16 units in normalized text: a(1) b(1) 😀(2) \n(1) = 5
        assert_eq!(
            file.utf16_to_raw_offset(page.start, page.end, 5).unwrap(),
            expected_target
        );
        assert_eq!(
            file.utf16_to_raw_offset(page.start, page.end, 0).unwrap(),
            page.start
        );
    }
}
