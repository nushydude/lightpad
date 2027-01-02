use std::{fs::File, io, path::Path};

use super::{Encoding, Eol, FileFormat, LARGE_FILE_BYTES, invalid, io::read_up_to};

const WIN1252_HIGH: [char; 32] = [
    '\u{20AC}', '\u{FFFD}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{FFFD}', '\u{017D}', '\u{FFFD}',
    '\u{FFFD}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{FFFD}', '\u{017E}', '\u{0178}',
];

pub(super) fn decode_windows1252_byte(b: u8) -> char {
    if (0x80..=0x9f).contains(&b) {
        WIN1252_HIGH[(b - 0x80) as usize]
    } else {
        b as char
    }
}

pub(super) fn encode_windows1252_char(ch: char) -> Option<u8> {
    let code = ch as u32;
    if code <= 0x7f || (0xa0..=0xff).contains(&code) {
        return Some(code as u8);
    }
    if ch == '\u{FFFD}' {
        return None;
    }
    WIN1252_HIGH
        .iter()
        .position(|&mapped| mapped == ch)
        .map(|idx| 0x80 + idx as u8)
}

/// Counts characters in `text` that cannot be represented losslessly in `encoding`.
pub fn count_unrepresentable_chars(text: &str, encoding: Encoding) -> usize {
    if encoding.is_utf8() || encoding.is_utf16() {
        return 0;
    }
    text.chars()
        .filter(|&c| encoding.encode_single_byte(c).is_none())
        .count()
}

pub(super) fn detect_bom(bytes: &[u8]) -> Option<(Encoding, usize)> {
    for enc in [Encoding::Utf8Bom, Encoding::Utf16Le, Encoding::Utf16Be] {
        let bom = enc.bom_bytes();
        if bytes.starts_with(bom) {
            return Some((enc, bom.len()));
        }
    }
    None
}

pub(super) fn encoding(bytes: &[u8]) -> (Encoding, usize) {
    detect_bom(bytes).unwrap_or((Encoding::Utf8, 0))
}

pub(super) fn forced_encoding_and_bom(prefix: &[u8], forced: Encoding) -> (Encoding, usize) {
    let expected_bom = match forced {
        Encoding::Utf8 => Encoding::Utf8Bom.bom_bytes(),
        other => other.bom_bytes(),
    };
    let bom = if !expected_bom.is_empty() && prefix.starts_with(expected_bom) {
        expected_bom.len()
    } else {
        0
    };
    (forced, bom)
}

pub(super) fn utf16_word(slice: &[u8], enc: Encoding) -> u16 {
    enc.decode_u16([slice[0], slice[1]])
}

pub(super) fn decode(bytes: &[u8], enc: Encoding) -> io::Result<String> {
    let text = decode_with_nuls(bytes, enc)?;
    if text.contains('\0') {
        return Err(invalid("Binary files are not supported"));
    }
    Ok(text)
}

pub(super) fn decode_with_nuls(bytes: &[u8], enc: Encoding) -> io::Result<String> {
    Ok(match enc {
        Encoding::Utf8 | Encoding::Utf8Bom => std::str::from_utf8(bytes)
            .map_err(|_| invalid("File is not valid UTF-8"))?
            .to_owned(),
        Encoding::Latin1 | Encoding::Windows1252 => {
            bytes.iter().map(|&b| enc.decode_single_byte(b)).collect()
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            if bytes.len() % 2 != 0 {
                return Err(invalid("File has incomplete UTF-16 data"));
            }
            let words: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|b| enc.decode_u16([b[0], b[1]]))
                .collect();
            String::from_utf16(&words).map_err(|_| invalid("File is not valid UTF-16"))?
        }
    })
}

/// The length of `bytes` without a character that is cut off at the end.
pub(super) fn whole_chars(bytes: &[u8], enc: Encoding) -> usize {
    let len = bytes.len();
    match enc {
        Encoding::Utf8 | Encoding::Utf8Bom => {
            for at in (len.saturating_sub(3)..len).rev() {
                let expected = match bytes[at] {
                    0x80..=0xbf => continue,
                    0xc2..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf4 => 4,
                    _ => 1,
                };
                return if at + expected > len { at } else { len };
            }
            len
        }
        Encoding::Utf16Le | Encoding::Utf16Be => {
            let even = len - len % 2;
            if even >= 2 && (0xd800..=0xdbff).contains(&utf16_word(&bytes[even - 2..even], enc)) {
                even - 2
            } else {
                even
            }
        }
        Encoding::Windows1252 | Encoding::Latin1 => len,
    }
}

pub(super) fn decode_large_slice(bytes: &[u8], enc: Encoding) -> io::Result<(String, bool)> {
    match decode_with_nuls(bytes, enc) {
        Ok(text) => Ok((text, false)),
        Err(_) if enc.is_utf8() => {
            // Large files whose initial sample was valid UTF-8 may contain invalid UTF-8
            // bytes deeper in the file; replace invalid sequences honestly with U+FFFD and
            // flag `had_invalid_utf8` so the UI can surface the encoding ambiguity.
            Ok((String::from_utf8_lossy(bytes).into_owned(), true))
        }
        Err(_) if enc.is_utf16() => {
            // Unpaired surrogates are shown in the same way. They are not flagged, as another
            // encoding would not read the page any better.
            let words: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|word| utf16_word(word, enc))
                .collect();
            Ok((String::from_utf16_lossy(&words), false))
        }
        Err(err) => Err(err),
    }
}

fn parse_declared_charset_name(name: &str) -> Option<Encoding> {
    match name.trim().to_ascii_lowercase().as_str() {
        "windows-1252" | "cp1252" | "x-cp1252" => Some(Encoding::Windows1252),
        "iso-8859-1" | "iso_8859-1" | "latin1" | "latin-1" => Some(Encoding::Latin1),
        _ => None,
    }
}

fn extract_attr_value<'a>(tag: &'a str, attr: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let attr_bytes = attr.as_bytes();
    let mut i = 0;
    while i + attr_bytes.len() < bytes.len() {
        let boundary = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || matches!(bytes[i - 1], b';' | b'"' | b'\'');
        if boundary && bytes[i..i + attr_bytes.len()].eq_ignore_ascii_case(attr_bytes) {
            let mut j = i + attr_bytes.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'=') {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j >= bytes.len() {
                    return None;
                }
                if matches!(bytes[j], b'"' | b'\'') {
                    let quote = bytes[j];
                    let start = j + 1;
                    if let Some(rel_end) = bytes[start..].iter().position(|&b| b == quote) {
                        return Some(&tag[start..start + rel_end]);
                    }
                } else {
                    let start = j;
                    let mut end = start;
                    while end < bytes.len()
                        && !bytes[end].is_ascii_whitespace()
                        && !matches!(bytes[end], b';' | b'>' | b'"' | b'\'' | b'/')
                    {
                        end += 1;
                    }
                    if end > start {
                        return Some(&tag[start..end]);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

pub(super) fn sniff_declared_encoding(sample: &[u8]) -> Option<Encoding> {
    let limit = sample.len().min(1024);
    let head = &sample[..limit];
    if head.contains(&0) {
        return None;
    }
    // Convert ASCII bytes losslessly and replace non-ASCII bytes with space so
    // structural tag scanning never panics on UTF-8 boundaries.
    let ascii: String = head
        .iter()
        .map(|&b| if b.is_ascii() { b as char } else { ' ' })
        .collect();
    let trimmed = ascii.trim_start_matches(|c: char| c.is_ascii_whitespace());

    // 1. XML declaration: `<?xml ... encoding="..." ?>`
    if trimmed.len() >= 6
        && trimmed.as_bytes()[..5].eq_ignore_ascii_case(b"<?xml")
        && trimmed.as_bytes()[5].is_ascii_whitespace()
    {
        if let Some(end) = trimmed.find("?>") {
            if let Some(val) = extract_attr_value(&trimmed[5..end], "encoding") {
                return parse_declared_charset_name(val);
            }
        }
        return None;
    }

    // 2. CSS `@charset "...";`
    if trimmed.len() >= 9
        && trimmed.as_bytes()[..8].eq_ignore_ascii_case(b"@charset")
        && trimmed.as_bytes()[8].is_ascii_whitespace()
    {
        let rest = trimmed[8..].trim_start_matches(|c: char| c.is_ascii_whitespace());
        let quote = rest.as_bytes().first().copied()?;
        if matches!(quote, b'"' | b'\'') {
            if let Some(end) = rest[1..].find(quote as char) {
                return parse_declared_charset_name(&rest[1..1 + end]);
            }
        }
        return None;
    }

    // 3. HTML `<meta ... charset=...>` (only for markup documents starting with `<`)
    if trimmed.starts_with('<') {
        let lower_head = trimmed.to_ascii_lowercase();
        let looks_like_html = lower_head.starts_with("<!doctype")
            || lower_head.starts_with("<html")
            || lower_head.starts_with("<head")
            || lower_head.starts_with("<meta");
        if looks_like_html {
            let mut pos = 0;
            while let Some(rel) = lower_head[pos..].find("<meta") {
                let tag_start = pos + rel + 5;
                if trimmed
                    .as_bytes()
                    .get(tag_start)
                    .is_some_and(u8::is_ascii_whitespace)
                {
                    if let Some(rel_end) = trimmed[tag_start..].find('>') {
                        let tag_body = &trimmed[tag_start..tag_start + rel_end];
                        if let Some(val) = extract_attr_value(tag_body, "charset") {
                            if let Some(enc) = parse_declared_charset_name(val) {
                                return Some(enc);
                            }
                        }
                        pos = tag_start + rel_end + 1;
                        continue;
                    }
                }
                pos = tag_start;
            }
        }
    }

    None
}

pub(super) fn normalize(text: String) -> String {
    crate::search::normalize_newlines_owned(text)
}

/// The most common line ending of `text`, or the first of equally common ones, and whether
/// there are others.
pub(super) fn detect_eol(text: &str) -> (Eol, bool) {
    let bytes = text.as_bytes();
    let ending_at = |at: usize| match bytes[at] {
        b'\n' => Eol::Lf,
        _ if bytes.get(at + 1) == Some(&b'\n') => Eol::CrLf,
        _ => Eol::Cr,
    };
    let Some(first) = memchr::memchr2(b'\r', b'\n', bytes).map(ending_at) else {
        return (Eol::Lf, false);
    };
    let (mut crlf, mut cr) = (0, 0);
    for at in memchr::memchr_iter(b'\r', bytes) {
        match ending_at(at) {
            Eol::CrLf => crlf += 1,
            _ => cr += 1,
        }
    }
    let lf = memchr::memchr_iter(b'\n', bytes).count() - crlf;
    let counts = [(Eol::Lf, lf), (Eol::CrLf, crlf), (Eol::Cr, cr)];
    let most = lf.max(crlf).max(cr);
    let eol = if counts.contains(&(first, most)) {
        first
    } else {
        counts
            .into_iter()
            .find(|&(_, count)| count == most)
            .map_or(first, |(eol, _)| eol)
    };
    (eol, most < lf + crlf + cr)
}

/// Whether RichEdit changes `text`, whichever message loads it: U+2028 becomes a vertical tab,
/// U+2029 a line break, and U+0007, U+FDD0..=U+FDEF and U+FFF9..=U+FFFF become spaces.
pub(super) fn is_altered_on_load(text: &str) -> bool {
    let bytes = text.as_bytes();
    memchr::memchr3_iter(0x07, 0xe2, 0xef, bytes).any(|at| {
        matches!(
            bytes[at..],
            [0x07, ..]
                | [0xe2, 0x80, 0xa8 | 0xa9, ..]
                | [0xef, 0xb7, 0x90..=0xaf, ..]
                | [0xef, 0xbf, 0xb9..=0xbf, ..]
        )
    })
}

/// The format of a file opened as `encoding`, after skipping `bom` bytes.
pub(super) fn opened_format(text: &str, encoding: Encoding, bom: usize) -> FileFormat {
    let (eol, mixed_eol) = detect_eol(text);
    FileFormat {
        encoding,
        eol,
        mixed_eol,
        no_bom: bom == 0 && matches!(encoding, Encoding::Utf16Le | Encoding::Utf16Be),
        altered_on_load: is_altered_on_load(text),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenEncodingHint {
    LegacySingleByte,
    BomlessUtf16 { suggested: Encoding },
}

/// Whether `sample` is valid UTF-8, allowing for a character cut off by truncation.
fn is_utf8_sample(sample: &[u8], truncated: bool) -> bool {
    match std::str::from_utf8(sample) {
        Ok(_) => true,
        Err(err) => truncated && err.error_len().is_none(),
    }
}

/// Tells 8-bit text with stray NULs from UTF-16, where few byte pairs are both text.
/// Japanese UTF-16 comes closest (hiragana is 0x30 plus a printable byte), but it is not
/// valid UTF-8, so only valid UTF-8 gets the looser limit.
pub(super) fn is_single_byte_text(sample: &[u8], truncated: bool) -> bool {
    let pairs = sample.len() / 2;
    if pairs == 0 {
        return false;
    }
    let utf8 = is_utf8_sample(sample, truncated);
    let nuls = memchr::memchr_iter(0, sample).count();
    // Binary data and dense NUL padding must never pass as single-byte text.
    if nuls * 20 > sample.len() {
        return false;
    }
    let is_text = |b: u8| {
        b.is_ascii_graphic()
            || matches!(b, b' ' | b'\t' | b'\r' | b'\n')
            || (utf8 && b >= 0x80)
            || (!utf8
                && (b >= 0xa0
                    || ((0x80..=0x9f).contains(&b) && decode_windows1252_byte(b) != '\u{FFFD}')))
    };
    let mut text_pairs = 0usize;
    let mut even_bins = [0usize; 16];
    let mut odd_bins = [0usize; 16];
    for pair in sample.chunks_exact(2) {
        if is_text(pair[0]) && is_text(pair[1]) {
            text_pairs += 1;
        }
        even_bins[(pair[0] >> 4) as usize] += 1;
        odd_bins[(pair[1] >> 4) as usize] += 1;
    }
    // UTF-16 splits high and low bytes across even and odd lanes, producing strong lane skew
    // across non-ASCII scripts (Hangul, Hanzi, Kana, Cyrillic, etc.) unlike 8-bit text.
    if !utf8 && pairs >= 8 {
        let l1_diff: usize = even_bins
            .iter()
            .zip(odd_bins.iter())
            .map(|(e, o)| e.abs_diff(*o))
            .sum();
        if l1_diff > pairs {
            return false;
        }
    }
    text_pairs * 4 > pairs * if utf8 { 2 } else { 3 }
}

fn score_utf16_candidate(sample: &[u8], enc: Encoding, truncated: bool) -> Option<usize> {
    let mut slice = &sample[..sample.len() - (sample.len() % 2)];
    if slice.is_empty() {
        return None;
    }
    if truncated && slice.len() >= 2 {
        let last = utf16_word(&slice[slice.len() - 2..], enc);
        if (0xd800..=0xdbff).contains(&last) {
            slice = &slice[..slice.len() - 2];
        }
    }
    if slice.is_empty() {
        return None;
    }
    let text = decode(slice, enc).ok()?;
    let mut total = 0usize;
    let mut printable_ascii = 0usize;
    let mut bad_ctrl = 0usize;
    for ch in text.chars() {
        total += 1;
        if ch.is_ascii_graphic() || matches!(ch, ' ' | '\t' | '\r' | '\n') {
            printable_ascii += 1;
        } else if (ch as u32) < 0x20 || ch == '\u{007F}' {
            bad_ctrl += 1;
        }
    }
    if total == 0 || bad_ctrl * 20 > total {
        return None;
    }
    Some(printable_ascii)
}

/// Inspects a file that failed auto-detected opening to determine whether a
/// legacy single-byte encoding (Windows-1252 / ISO-8859-1) or BOM-less UTF-16
/// retry should be offered, while rejecting genuine binary files.
pub fn probe_open_failure(path: &Path) -> Option<OpenEncodingHint> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    const SAMPLE_BYTES: usize = 64 * 1024;
    // Files that would be opened whole are checked whole, as a late byte can fail them.
    let sample_cap = if len > LARGE_FILE_BYTES {
        SAMPLE_BYTES
    } else {
        len as usize
    };
    let mut sample = vec![0u8; sample_cap];
    let used = read_up_to(&mut file, &mut sample).ok()?;
    sample.truncate(used);
    if sample.is_empty() || detect_bom(&sample).is_some() {
        return None;
    }
    let legacy = !is_utf8_sample(&sample, (sample.len() as u64) < len);
    if !sample.contains(&0) {
        return legacy.then_some(OpenEncodingHint::LegacySingleByte);
    }
    sample.truncate(SAMPLE_BYTES);
    let truncated = (sample.len() as u64) < len;
    if is_single_byte_text(&sample, truncated) {
        // Only paged files can show NULs, so there is nothing to offer for a small one.
        return (legacy && len > LARGE_FILE_BYTES).then_some(OpenEncodingHint::LegacySingleByte);
    }
    if len < 2 || len % 2 != 0 {
        return None;
    }
    let le = score_utf16_candidate(&sample, Encoding::Utf16Le, truncated);
    let be = score_utf16_candidate(&sample, Encoding::Utf16Be, truncated);
    match (le, be) {
        (Some(le_score), Some(be_score)) => Some(OpenEncodingHint::BomlessUtf16 {
            suggested: if be_score > le_score {
                Encoding::Utf16Be
            } else {
                Encoding::Utf16Le
            },
        }),
        (Some(_), None) => Some(OpenEncodingHint::BomlessUtf16 {
            suggested: Encoding::Utf16Le,
        }),
        (None, Some(_)) => Some(OpenEncodingHint::BomlessUtf16 {
            suggested: Encoding::Utf16Be,
        }),
        (None, None) => None,
    }
}
