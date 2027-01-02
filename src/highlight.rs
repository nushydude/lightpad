use crate::{chrome::rgb, document::Language, format::catch_panic};

/// Skip highlighting documents larger than 512 KiB to keep UI rendering instant.
/// Large-file viewer pages (~256 KiB, ~350 KiB when pretty-printed) still fit comfortably.
pub const MAX_HIGHLIGHT_BYTES: usize = 512 * 1024;

#[cfg(test)]
pub const COLOR_DEFAULT: u32 = crate::chrome::INK;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum TokenKind {
    Comment = 0,
    Keyword = 1,
    String = 2,
    Number = 3,
    Property = 4,
    Tag = 5,
    Punct = 6,
}

const LIGHT_PALETTE: [u32; 7] = [
    rgb(115, 126, 117), // Comment
    rgb(142, 46, 112),  // Keyword
    rgb(42, 118, 68),   // String
    rgb(176, 86, 18),   // Number
    rgb(30, 92, 148),   // Property
    rgb(23, 112, 102),  // Tag
    rgb(112, 118, 112), // Punct
];

const DARK_PALETTE: [u32; 7] = [
    rgb(122, 138, 126), // Comment
    rgb(214, 148, 206), // Keyword
    rgb(138, 206, 152), // String
    rgb(236, 178, 108), // Number
    rgb(126, 186, 238), // Property
    rgb(104, 204, 190), // Tag
    rgb(154, 164, 156), // Punct
];

pub fn default_color(dark: bool) -> u32 {
    crate::chrome::Palette::for_theme(dark).ink
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HighlightSpan {
    pub start_u16: i32,
    pub end_u16: i32,
    pub color: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ByteSpan {
    start: usize,
    end: usize,
    kind: TokenKind,
}

/// Tokenizes `text` for `language` and returns merged UTF-16 color spans.
/// Returns an empty list for `Language::Plain` or texts exceeding `MAX_HIGHLIGHT_BYTES`.
pub fn tokenize(language: Language, text: &str, dark: bool) -> Vec<HighlightSpan> {
    if language == Language::Plain || text.is_empty() || text.len() > MAX_HIGHLIGHT_BYTES {
        return Vec::new();
    }
    catch_panic(text, |text| lex(language, text, dark)).unwrap_or_default()
}

fn lex(language: Language, text: &str, dark: bool) -> Vec<HighlightSpan> {
    let mut spans = Vec::new();
    match language {
        Language::Plain => return Vec::new(),
        Language::Json => lex_json(text, false, &mut spans),
        Language::Jsonc => lex_json(text, true, &mut spans),
        Language::Xml | Language::Html => lex_markup(text, &mut spans),
        Language::Css => lex_css(text, &mut spans),
        Language::JavaScript | Language::TypeScript => {
            lex_code(text, CodeDialect::JsTs, &mut spans)
        }
        Language::Rust => lex_code(text, CodeDialect::Rust, &mut spans),
        Language::Python => lex_code(text, CodeDialect::Python, &mut spans),
        Language::Shell => lex_code(text, CodeDialect::Shell, &mut spans),
        Language::Sql => lex_code(text, CodeDialect::Sql, &mut spans),
        Language::Toml => lex_toml(text, &mut spans),
        Language::Yaml => lex_yaml(text, &mut spans),
        Language::Markdown => lex_markdown(text, &mut spans),
    }
    if spans.is_empty() {
        return Vec::new();
    }

    let palette = if dark { &DARK_PALETTE } else { &LIGHT_PALETTE };
    let mut out = Vec::with_capacity(spans.len());
    let mut cursor = crate::search::Utf16Cursor::new(text);
    for span in spans {
        if !text.is_char_boundary(span.start) || !text.is_char_boundary(span.end) {
            continue;
        }
        let start_u16 = cursor.advance_to(span.start);
        let end_u16 = cursor.advance_to(span.end);
        if end_u16 > start_u16 {
            out.push(HighlightSpan {
                start_u16,
                end_u16,
                color: palette[span.kind as usize],
            });
        }
    }
    out
}

fn push(out: &mut Vec<ByteSpan>, start: usize, end: usize, kind: TokenKind) {
    if end <= start {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.kind == kind && last.end == start {
            last.end = end;
            return;
        }
    }
    out.push(ByteSpan { start, end, kind });
}

fn step_char(text: &str, i: usize) -> usize {
    i + text[i..].chars().next().map_or(1, char::len_utf8)
}

fn is_number_start(bytes: &[u8], i: usize) -> bool {
    bytes[i].is_ascii_digit()
        || (bytes[i] == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
}

pub(crate) fn scan_quoted_ex(
    bytes: &[u8],
    start: usize,
    quote: u8,
    allow_newlines: bool,
    allow_line_cont: bool,
) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if !allow_newlines && !allow_line_cont && (next == b'\n' || next == b'\r') {
                return i + 1;
            }
            if !allow_newlines && next == b'\r' && bytes.get(i + 2) == Some(&b'\n') {
                i += 3;
                continue;
            }
            i += 2;
            continue;
        }
        if b == quote {
            return i + 1;
        }
        if !allow_newlines && b == b'\n' {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

pub(crate) fn scan_literal_quoted(
    bytes: &[u8],
    start: usize,
    quote: u8,
    allow_newlines: bool,
) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == quote {
            return i + 1;
        }
        if !allow_newlines && b == b'\n' {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

pub(crate) fn scan_doubled_quoted(
    bytes: &[u8],
    start: usize,
    quote: u8,
    allow_newlines: bool,
) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        if !allow_newlines && b == b'\n' {
            return i;
        }
        i += 1;
    }
    bytes.len()
}

pub(crate) fn scan_line_end(bytes: &[u8], start: usize) -> usize {
    memchr::memchr(b'\n', &bytes[start..]).map_or(bytes.len(), |rel| start + rel)
}

pub(crate) fn scan_block_comment(bytes: &[u8], start: usize) -> usize {
    memchr::memmem::find(&bytes[start + 2..], b"*/").map_or(bytes.len(), |rel| start + 2 + rel + 2)
}

pub(crate) fn scan_nested_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    let mut depth = 1usize;
    while i < bytes.len() {
        let Some(rel) = memchr::memchr2(b'/', b'*', &bytes[i..]) else {
            return bytes.len();
        };
        i += rel;
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += 1;
        }
    }
    bytes.len()
}

pub(crate) fn scan_rust_raw_or_prefixed_string(bytes: &[u8], start: usize) -> Option<usize> {
    let mut j = match bytes[start] {
        b'r' => start + 1,
        b'b' | b'c' => {
            if bytes.get(start + 1) == Some(&b'r') {
                start + 2
            } else if bytes.get(start + 1) == Some(&b'"') {
                return Some(scan_quoted_ex(bytes, start + 1, b'"', true, true));
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let hash_start = j;
    while j < bytes.len() && bytes[j] == b'#' {
        j += 1;
    }
    if bytes.get(j) != Some(&b'"') {
        return None;
    }
    let hashes = j - hash_start;
    let mut i = j + 1;
    while i < bytes.len() {
        let Some(rel) = memchr::memchr(b'"', &bytes[i..]) else {
            return Some(bytes.len());
        };
        let q = i + rel;
        let mut matched = 0usize;
        while matched < hashes && bytes.get(q + 1 + matched) == Some(&b'#') {
            matched += 1;
        }
        if matched == hashes {
            return Some(q + 1 + hashes);
        }
        // Bytes q+1..q+1+matched are all '#', so the next possible '"' is at q+1+matched.
        i = q + 1 + matched;
    }
    Some(bytes.len())
}

pub(crate) fn scan_python_triple_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 3;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote && bytes.get(i + 1) == Some(&quote) && bytes.get(i + 2) == Some(&quote)
        {
            return i + 3;
        }
        i += 1;
    }
    bytes.len()
}

pub(crate) fn scan_toml_triple_quoted(bytes: &[u8], start: usize, quote: u8) -> usize {
    let escapes = quote == b'"';
    let mut i = start + 3;
    while i < bytes.len() {
        if escapes && bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote && bytes.get(i + 1) == Some(&quote) && bytes.get(i + 2) == Some(&quote)
        {
            let mut end = i + 3;
            // TOML allows up to 2 extra quote chars inside the closing delimiter (e.g. `"""""`).
            let mut extra = 0usize;
            while extra < 2 && bytes.get(end) == Some(&quote) {
                end += 1;
                extra += 1;
            }
            return end;
        }
        i += 1;
    }
    bytes.len()
}

pub(crate) fn scan_js_template(bytes: &[u8], start: usize) -> usize {
    enum Frame {
        Text,
        Expr(usize),
    }
    let mut stack = vec![Frame::Text];
    let mut i = start + 1;
    while i < bytes.len() {
        match stack.last_mut() {
            None => return i,
            Some(Frame::Text) => {
                let b = bytes[i];
                if b == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else if b == b'`' {
                    stack.pop();
                    i += 1;
                    if stack.is_empty() {
                        return i;
                    }
                } else if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
                    stack.push(Frame::Expr(0));
                    i += 2;
                } else {
                    i += 1;
                }
            }
            Some(Frame::Expr(depth)) => {
                let b = bytes[i];
                if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    i = scan_line_end(bytes, i);
                } else if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    i = scan_block_comment(bytes, i);
                } else if b == b'"' || b == b'\'' {
                    i = scan_quoted_ex(bytes, i, b, false, true);
                } else if b == b'`' {
                    stack.push(Frame::Text);
                    i += 1;
                } else if b == b'{' {
                    *depth += 1;
                    i += 1;
                } else if b == b'}' {
                    if *depth == 0 {
                        stack.pop();
                    } else {
                        *depth -= 1;
                    }
                    i += 1;
                } else {
                    i += 1;
                }
            }
        }
    }
    bytes.len()
}

pub(crate) fn scan_rust_attribute(bytes: &[u8], start: usize) -> usize {
    let mut i = if bytes[start..].starts_with(b"#![") {
        start + 3
    } else {
        start + 2
    };
    let mut depth = 1usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            i = scan_line_end(bytes, i);
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i = scan_nested_block_comment(bytes, i);
            continue;
        }
        if b == b'"' {
            i = scan_quoted_ex(bytes, i, b'"', true, true);
            continue;
        }
        if matches!(b, b'r' | b'b' | b'c') {
            if let Some(end) = scan_rust_raw_or_prefixed_string(bytes, i) {
                i = end;
                continue;
            }
        }
        if b == b'[' {
            depth += 1;
        } else if b == b']' {
            depth -= 1;
            if depth == 0 {
                return i + 1;
            }
        }
        i += 1;
    }
    bytes.len()
}

pub(crate) fn scan_yaml_block_header(bytes: &[u8], start: usize, end: usize) -> Option<usize> {
    if start >= end || !matches!(bytes[start], b'|' | b'>') {
        return None;
    }
    let mut i = start + 1;
    let mut explicit_indent: Option<usize> = None;
    let mut seen_chomp = false;
    while i < end && i < start + 3 {
        let b = bytes[i];
        if matches!(b, b'-' | b'+') && !seen_chomp {
            seen_chomp = true;
            i += 1;
        } else if (b'1'..=b'9').contains(&b) && explicit_indent.is_none() {
            explicit_indent = Some((b - b'0') as usize);
            i += 1;
        } else {
            break;
        }
    }
    while i < end && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i < end && bytes[i] != b'#' && bytes[i] != b'\r' {
        return None;
    }
    Some(explicit_indent.unwrap_or(0))
}

fn scan_number(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    if bytes[i] == b'-' {
        i += 1;
    }
    if i + 1 < bytes.len()
        && bytes[i] == b'0'
        && matches!(bytes[i + 1], b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
    {
        i += 2;
        while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
            i += 1;
        }
        return i;
    }
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
        i += 1;
    }
    if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        let exp = i;
        i += 1;
        if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let digits = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
        if i == digits {
            i = exp;
        }
    }
    i
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn lex_json(text: &str, comments: bool, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if comments && b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                let end = scan_line_end(bytes, i);
                push(out, i, end, TokenKind::Comment);
                i = end;
                continue;
            }
            if bytes[i + 1] == b'*' {
                let end = scan_block_comment(bytes, i);
                push(out, i, end, TokenKind::Comment);
                i = end;
                continue;
            }
        }
        if b == b'"' {
            let end = scan_quoted_ex(bytes, i, b'"', false, false);
            // Look ahead past whitespace (and comments in JSONC) for ':' to distinguish object keys.
            let mut look = end;
            loop {
                while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                    look += 1;
                }
                if comments && bytes.get(look) == Some(&b'/') {
                    if bytes.get(look + 1) == Some(&b'/') {
                        look = scan_line_end(bytes, look);
                        continue;
                    }
                    if bytes.get(look + 1) == Some(&b'*') {
                        look = scan_block_comment(bytes, look);
                        continue;
                    }
                }
                break;
            }
            let kind = if look < bytes.len() && bytes[look] == b':' {
                TokenKind::Property
            } else {
                TokenKind::String
            };
            push(out, i, end, kind);
            i = end;
            continue;
        }
        if is_number_start(bytes, i) {
            let end = scan_number(bytes, i);
            push(out, i, end, TokenKind::Number);
            i = end;
            continue;
        }
        if b.is_ascii_alphabetic() {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            if matches!(&text[start..i], "true" | "false" | "null") {
                push(out, start, i, TokenKind::Number);
            }
            continue;
        }
        if matches!(b, b'{' | b'}' | b'[' | b']' | b':' | b',') {
            push(out, i, i + 1, TokenKind::Punct);
            i += 1;
            continue;
        }
        i = step_char(text, i);
    }
}

fn lex_markup(text: &str, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'<' {
            // Comment <!-- ... -->
            if bytes[i..].starts_with(b"<!--") {
                let end = memchr::memmem::find(&bytes[i + 4..], b"-->")
                    .map_or(bytes.len(), |rel| i + 4 + rel + 3);
                push(out, i, end, TokenKind::Comment);
                i = end;
                continue;
            }
            // CDATA <![CDATA[ ... ]]>
            if bytes[i..].starts_with(b"<![CDATA[") {
                let end = memchr::memmem::find(&bytes[i + 9..], b"]]>")
                    .map_or(bytes.len(), |rel| i + 9 + rel + 3);
                push(out, i, i + 9, TokenKind::Keyword);
                if end >= i + 12 && bytes[end - 3..end] == *b"]]>" {
                    push(out, end - 3, end, TokenKind::Keyword);
                }
                i = end;
                continue;
            }
            // Processing instruction <? ... ?> or DOCTYPE <!DOCTYPE ...>
            if bytes.get(i + 1) == Some(&b'?') {
                let end = memchr::memmem::find(&bytes[i + 2..], b"?>")
                    .map_or(bytes.len(), |rel| i + 2 + rel + 2);
                lex_tag_body(text, i, end, out);
                i = end;
                continue;
            }
            if bytes.get(i + 1) == Some(&b'!') {
                let end = scan_tag_end(bytes, i + 2);
                push(out, i, end, TokenKind::Keyword);
                i = end;
                continue;
            }
            // Regular opening or closing tag <name attr="val">
            if bytes
                .get(i + 1)
                .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'/' || *c == b'_')
            {
                let end = scan_tag_end(bytes, i + 1);
                lex_tag_body(text, i, end, out);
                i = end;
                continue;
            }
        }
        // XML/HTML entities like &amp; &lt; &#x2013;
        if b == b'&' {
            let mut j = i + 1;
            while j < bytes.len()
                && j - i <= 12
                && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'#')
            {
                j += 1;
            }
            if j > i + 1 && j < bytes.len() && bytes[j] == b';' {
                push(out, i, j + 1, TokenKind::Number);
                i = j + 1;
                continue;
            }
        }
        i = step_char(text, i);
    }
}

fn scan_tag_end(bytes: &[u8], mut i: usize) -> usize {
    let mut quote: u8 = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn lex_tag_body(text: &str, start: usize, end: usize, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut i = start;
    // Opening '<', '</', or '<?'
    let open_end = if bytes.get(i + 1).is_some_and(|&c| c == b'/' || c == b'?') {
        (i + 2).min(end)
    } else {
        (i + 1).min(end)
    };
    push(out, i, open_end, TokenKind::Punct);
    i = open_end;

    // Tag name (allows namespace prefixes like g:price, xml-stylesheet)
    let name_start = i;
    while i < end
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b':' | b'-' | b'_' | b'.'))
    {
        i += 1;
    }
    if i > name_start {
        push(out, name_start, i, TokenKind::Tag);
    }

    // Attributes inside tag
    while i < end {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'/' || b == b'?' || b == b'>' {
            let p_start = i;
            while i < end && matches!(bytes[i], b'/' | b'?' | b'>') {
                i += 1;
            }
            push(out, p_start, i, TokenKind::Punct);
            continue;
        }
        if b == b'"' || b == b'\'' {
            let val_end = scan_quoted_no_escape(bytes, i, end, b);
            push(out, i, val_end, TokenKind::String);
            i = val_end;
            continue;
        }
        if b == b'=' {
            push(out, i, i + 1, TokenKind::Punct);
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' || b == b':' {
            let attr_start = i;
            while i < end
                && (bytes[i].is_ascii_alphanumeric()
                    || matches!(bytes[i], b':' | b'-' | b'_' | b'.'))
            {
                i += 1;
            }
            push(out, attr_start, i, TokenKind::Property);
            continue;
        }
        i = step_char(text, i);
    }
}

fn scan_quoted_no_escape(bytes: &[u8], start: usize, limit: usize, quote: u8) -> usize {
    memchr::memchr(quote, &bytes[start + 1..limit]).map_or(limit, |rel| start + 1 + rel + 1)
}

fn lex_css(text: &str, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut brace_depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let end = scan_block_comment(bytes, i);
            push(out, i, end, TokenKind::Comment);
            i = end;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let end = scan_quoted_ex(bytes, i, b, false, true);
            push(out, i, end, TokenKind::String);
            i = end;
            continue;
        }
        if b == b'{' {
            brace_depth += 1;
            push(out, i, i + 1, TokenKind::Punct);
            i += 1;
            continue;
        }
        if b == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
            push(out, i, i + 1, TokenKind::Punct);
            i += 1;
            continue;
        }
        if b == b'@' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                i += 1;
            }
            push(out, start, i, TokenKind::Keyword);
            continue;
        }
        if b == b'#' && bytes.get(i + 1).is_some_and(u8::is_ascii_hexdigit) {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                i += 1;
            }
            push(
                out,
                start,
                i,
                if brace_depth > 0 {
                    TokenKind::Number
                } else {
                    TokenKind::Tag
                },
            );
            continue;
        }
        if is_number_start(bytes, i) {
            let mut end = scan_number(bytes, i);
            while end < bytes.len() && (bytes[end].is_ascii_alphabetic() || bytes[end] == b'%') {
                end += 1;
            }
            push(out, i, end, TokenKind::Number);
            i = end;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'-' || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
            {
                i += 1;
            }
            let mut look = i;
            while look < bytes.len() && matches!(bytes[look], b' ' | b'\t') {
                look += 1;
            }
            if brace_depth > 0 && bytes.get(look) == Some(&b':') {
                push(out, start, i, TokenKind::Property);
            } else if brace_depth == 0 {
                push(out, start, i, TokenKind::Tag);
            }
            continue;
        }
        i = step_char(text, i);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CodeDialect {
    JsTs,
    Rust,
    Python,
    Shell,
    Sql,
}

fn lex_code(text: &str, dialect: CodeDialect, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];

        // Comments
        let is_line_comment = match dialect {
            CodeDialect::JsTs | CodeDialect::Rust => b == b'/' && bytes.get(i + 1) == Some(&b'/'),
            CodeDialect::Python | CodeDialect::Shell => b == b'#',
            CodeDialect::Sql => b == b'-' && bytes.get(i + 1) == Some(&b'-'),
        };
        if is_line_comment {
            let end = scan_line_end(bytes, i);
            push(out, i, end, TokenKind::Comment);
            i = end;
            continue;
        }
        if matches!(
            dialect,
            CodeDialect::JsTs | CodeDialect::Rust | CodeDialect::Sql
        ) && b == b'/'
            && bytes.get(i + 1) == Some(&b'*')
        {
            let end = if dialect == CodeDialect::Rust {
                scan_nested_block_comment(bytes, i)
            } else {
                scan_block_comment(bytes, i)
            };
            push(out, i, end, TokenKind::Comment);
            i = end;
            continue;
        }

        // Python triple-quoted strings (respects backslash escapes)
        if dialect == CodeDialect::Python
            && (bytes[i..].starts_with(b"\"\"\"") || bytes[i..].starts_with(b"'''"))
        {
            let end = scan_python_triple_quoted(bytes, i, b);
            push(out, i, end, TokenKind::String);
            i = end;
            continue;
        }

        // Rust attributes #[...] / #![...] (respects strings & nested brackets)
        if dialect == CodeDialect::Rust
            && (bytes[i..].starts_with(b"#[") || bytes[i..].starts_with(b"#!["))
        {
            let end = scan_rust_attribute(bytes, i);
            push(out, i, end, TokenKind::Property);
            i = end;
            continue;
        }

        // Rust raw / byte / c-strings: r"..", r#".."#, br#".."#, cr#".."#, b"..", c".."
        if dialect == CodeDialect::Rust && matches!(b, b'r' | b'b' | b'c') {
            if let Some(end) = scan_rust_raw_or_prefixed_string(bytes, i) {
                push(out, i, end, TokenKind::String);
                i = end;
                continue;
            }
            if b == b'b' && bytes.get(i + 1) == Some(&b'\'') {
                if let Some(end) = scan_rust_char_or_lifetime(text, i + 1) {
                    if end >= i + 3 && bytes[end - 1] == b'\'' {
                        push(out, i, end, TokenKind::String);
                        i = end;
                        continue;
                    }
                }
            }
        }

        // Strings
        if dialect == CodeDialect::Sql && (b == b'\'' || b == b'"') {
            let end = scan_doubled_quoted(bytes, i, b, true);
            push(out, i, end, TokenKind::String);
            i = end;
            continue;
        }
        if dialect == CodeDialect::JsTs && b == b'`' {
            let end = scan_js_template(bytes, i);
            push(out, i, end, TokenKind::String);
            i = end;
            continue;
        }
        if dialect == CodeDialect::Shell && b == b'\'' {
            let end = scan_literal_quoted(bytes, i, b'\'', true);
            push(out, i, end, TokenKind::String);
            i = end;
            continue;
        }
        if b == b'"'
            || (b == b'`' && dialect == CodeDialect::Shell)
            || (b == b'\'' && dialect != CodeDialect::Rust)
        {
            let multiline = b == b'`' || dialect == CodeDialect::Rust;
            let end = scan_quoted_ex(bytes, i, b, multiline, true);
            push(out, i, end, TokenKind::String);
            i = end;
            continue;
        }
        // Rust char literal vs lifetime
        if dialect == CodeDialect::Rust && b == b'\'' {
            if let Some(end) = scan_rust_char_or_lifetime(text, i) {
                let is_char = end >= i + 2 && bytes[end - 1] == b'\'';
                push(
                    out,
                    i,
                    end,
                    if is_char {
                        TokenKind::String
                    } else {
                        TokenKind::Property
                    },
                );
                i = end;
                continue;
            }
        }

        // Shell variables ($VAR, ${VAR})
        if dialect == CodeDialect::Shell && b == b'$' {
            let start = i;
            i += 1;
            if bytes.get(i) == Some(&b'{') {
                i = memchr::memchr(b'}', &bytes[i..]).map_or(bytes.len(), |rel| i + rel + 1);
            } else {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
            }
            if i > start + 1 {
                push(out, start, i, TokenKind::Property);
            }
            continue;
        }

        // Numbers
        if b.is_ascii_digit() {
            let end = scan_number(bytes, i);
            push(out, i, end, TokenKind::Number);
            i = end;
            continue;
        }

        // Identifiers / Keywords / Types
        if is_ident_start(b) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_cont(bytes[i]) {
                i += 1;
            }
            let word = &text[start..i];
            if is_keyword(dialect, word) {
                push(out, start, i, TokenKind::Keyword);
            } else if is_constant(dialect, word) {
                push(out, start, i, TokenKind::Number);
            } else if matches!(
                dialect,
                CodeDialect::Rust | CodeDialect::JsTs | CodeDialect::Python
            ) && word.as_bytes()[0].is_ascii_uppercase()
                && word.bytes().any(|c| c.is_ascii_lowercase())
            {
                push(out, start, i, TokenKind::Tag);
            } else if bytes.get(i) == Some(&b'(')
                || (dialect == CodeDialect::Rust && bytes.get(i) == Some(&b'!'))
            {
                push(out, start, i, TokenKind::Property);
            }
            continue;
        }

        i = step_char(text, i);
    }
}

pub(crate) fn scan_rust_char_or_lifetime(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if start + 1 >= bytes.len() {
        return None;
    }
    // Escaped char literal like '\n', '\'', '\x7f', '\u{1F600}'
    if bytes[start + 1] == b'\\' {
        if start + 2 >= bytes.len() {
            return None;
        }
        let next = bytes[start + 2];
        if next == b'u' && bytes.get(start + 3) == Some(&b'{') {
            let mut i = start + 4;
            while i < bytes.len() && i - start <= 14 && bytes[i] != b'\n' {
                if bytes[i] == b'}' {
                    return (bytes.get(i + 1) == Some(&b'\'')).then_some(i + 2);
                }
                i += 1;
            }
            return None;
        }
        if next == b'x' {
            return (bytes.get(start + 5) == Some(&b'\'')).then_some(start + 6);
        }
        return (bytes.get(start + 3) == Some(&b'\'')).then_some(start + 4);
    }
    // Single scalar char literal (ASCII or multi-byte UTF-8) like 'a' or 'é'
    if let Some(ch) = text[start + 1..].chars().next() {
        if ch != '\n' && ch != '\'' {
            let after = start + 1 + ch.len_utf8();
            if bytes.get(after) == Some(&b'\'') {
                return Some(after + 1);
            }
        }
    }
    // Lifetime like 'a or 'static
    if bytes[start + 1].is_ascii_alphabetic() || bytes[start + 1] == b'_' {
        let mut i = start + 2;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        return Some(i);
    }
    None
}

const JS_TS_KEYWORDS: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "default",
    "delete",
    "do",
    "else",
    "enum",
    "export",
    "extends",
    "finally",
    "for",
    "from",
    "function",
    "if",
    "implements",
    "import",
    "in",
    "instanceof",
    "interface",
    "let",
    "new",
    "of",
    "private",
    "protected",
    "public",
    "readonly",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "try",
    "type",
    "typeof",
    "var",
    "void",
    "while",
    "yield",
];

const RUST_KEYWORDS: &[&str] = &[
    "Self", "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub",
    "ref", "return", "self", "static", "struct", "super", "trait", "type", "unsafe", "use",
    "where", "while",
];

const PYTHON_KEYWORDS: &[&str] = &[
    "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del", "elif",
    "else", "except", "finally", "for", "from", "global", "if", "import", "in", "is", "lambda",
    "nonlocal", "not", "or", "pass", "raise", "return", "try", "while", "with", "yield",
];

const SHELL_KEYWORDS: &[&str] = &[
    "case", "do", "done", "echo", "elif", "else", "esac", "exit", "export", "fi", "for",
    "function", "if", "in", "local", "return", "set", "then", "unset", "until", "while",
];

const SQL_KEYWORDS: &[&[u8]] = &[
    b"ALL",
    b"ALTER",
    b"AND",
    b"AS",
    b"ASC",
    b"BEGIN",
    b"BETWEEN",
    b"BY",
    b"CASE",
    b"COMMIT",
    b"CREATE",
    b"CROSS",
    b"DELETE",
    b"DESC",
    b"DISTINCT",
    b"DROP",
    b"ELSE",
    b"END",
    b"FOREIGN",
    b"FROM",
    b"FULL",
    b"GROUP",
    b"HAVING",
    b"IN",
    b"INDEX",
    b"INNER",
    b"INSERT",
    b"INTO",
    b"IS",
    b"JOIN",
    b"KEY",
    b"LEFT",
    b"LIKE",
    b"LIMIT",
    b"NOT",
    b"OFFSET",
    b"ON",
    b"OR",
    b"ORDER",
    b"OUTER",
    b"PRIMARY",
    b"REFERENCES",
    b"RIGHT",
    b"ROLLBACK",
    b"SELECT",
    b"SET",
    b"TABLE",
    b"THEN",
    b"UNION",
    b"UPDATE",
    b"VALUES",
    b"VIEW",
    b"WHEN",
    b"WHERE",
    b"WITH",
];

fn is_keyword(dialect: CodeDialect, word: &str) -> bool {
    match dialect {
        CodeDialect::JsTs => JS_TS_KEYWORDS.binary_search(&word).is_ok(),
        CodeDialect::Rust => RUST_KEYWORDS.binary_search(&word).is_ok(),
        CodeDialect::Python => PYTHON_KEYWORDS.binary_search(&word).is_ok(),
        CodeDialect::Shell => SHELL_KEYWORDS.binary_search(&word).is_ok(),
        CodeDialect::Sql => {
            let mut buf = [0u8; 16];
            uppercase_ascii_stack(word, &mut buf)
                .is_some_and(|up| SQL_KEYWORDS.binary_search(&up).is_ok())
        }
    }
}

fn uppercase_ascii_stack<'a>(word: &str, buf: &'a mut [u8; 16]) -> Option<&'a [u8]> {
    let bytes = word.as_bytes();
    if bytes.len() > buf.len() {
        return None;
    }
    for (dst, &src) in buf.iter_mut().zip(bytes) {
        *dst = src.to_ascii_uppercase();
    }
    Some(&buf[..bytes.len()])
}

fn is_constant(dialect: CodeDialect, word: &str) -> bool {
    match dialect {
        CodeDialect::JsTs => matches!(word, "true" | "false" | "null" | "undefined" | "NaN"),
        CodeDialect::Rust => matches!(word, "true" | "false" | "Some" | "None" | "Ok" | "Err"),
        CodeDialect::Python => matches!(word, "True" | "False" | "None"),
        CodeDialect::Shell => matches!(word, "true" | "false"),
        CodeDialect::Sql => {
            word.eq_ignore_ascii_case("TRUE")
                || word.eq_ignore_ascii_case("FALSE")
                || word.eq_ignore_ascii_case("NULL")
        }
    }
}

fn find_toml_header_end(bytes: &[u8], start: usize, line_end: usize) -> usize {
    let double = bytes.get(start + 1) == Some(&b'[');
    let mut i = start + if double { 2 } else { 1 };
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
        if b == b']' {
            if double && bytes.get(i + 1) == Some(&b']') {
                return i + 2;
            }
            return i + 1;
        }
        i += 1;
    }
    line_end
}

fn find_toml_equals(bytes: &[u8], start: usize, line_end: usize) -> Option<usize> {
    let mut i = start;
    while i < line_end {
        let b = bytes[i];
        if b == b'#' {
            return None;
        }
        if b == b'"' {
            i = scan_quoted_ex(bytes, i, b'"', false, false).min(line_end);
            continue;
        }
        if b == b'\'' {
            i = scan_literal_quoted(bytes, i, b'\'', false).min(line_end);
            continue;
        }
        if b == b'=' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn lex_toml(text: &str, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut line_start = 0;
    while line_start < bytes.len() {
        let mut line_end = scan_line_end(bytes, line_start);
        let mut i = line_start;
        while i < line_end && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < line_end {
            if bytes[i] == b'#' {
                push(out, i, line_end, TokenKind::Comment);
            } else if bytes[i] == b'[' {
                let close = find_toml_header_end(bytes, i, line_end);
                push(out, i, close, TokenKind::Tag);
                if let Some(hash) = memchr::memchr(b'#', &bytes[close..line_end]) {
                    push(out, close + hash, line_end, TokenKind::Comment);
                }
            } else if let Some(eq_pos) = find_toml_equals(bytes, i, line_end) {
                let mut key_end = eq_pos;
                while key_end > i && matches!(bytes[key_end - 1], b' ' | b'\t') {
                    key_end -= 1;
                }
                push(out, i, key_end, TokenKind::Property);
                push(out, eq_pos, eq_pos + 1, TokenKind::Punct);
                line_end = lex_kv_value(text, eq_pos + 1, line_end, KvMode::Toml, out);
            } else {
                line_end = lex_kv_value(text, i, line_end, KvMode::Toml, out);
            }
        }
        line_start = (line_end + 1).min(bytes.len());
    }
}

fn count_yaml_indent(bytes: &[u8], start: usize, end: usize) -> (usize, usize) {
    let mut i = start;
    let mut indent = 0usize;
    while i < end {
        match bytes[i] {
            b' ' => {
                indent += 1;
                i += 1;
            }
            b'\t' => {
                indent += 4;
                i += 1;
            }
            _ => break,
        }
    }
    (i, indent)
}

fn is_yaml_doc_marker(bytes: &[u8], start: usize, end: usize) -> bool {
    if end - start < 3 {
        return false;
    }
    let slice = &bytes[start..end];
    if !slice.starts_with(b"---") && !slice.starts_with(b"...") {
        return false;
    }
    start + 3 == end || matches!(bytes[start + 3], b' ' | b'\t' | b'\r')
}

fn lex_yaml(text: &str, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut line_start = 0;
    let mut block_min_indent: Option<usize> = None;
    while line_start < bytes.len() {
        let mut line_end = scan_line_end(bytes, line_start);
        let (mut i, indent) = count_yaml_indent(bytes, line_start, line_end);
        let is_blank = i == line_end || (i + 1 == line_end && bytes[i] == b'\r');

        if let Some(min_indent) = block_min_indent {
            if is_blank {
                line_start = (line_end + 1).min(bytes.len());
                continue;
            }
            if indent >= min_indent {
                push(out, i, line_end, TokenKind::String);
                line_start = (line_end + 1).min(bytes.len());
                continue;
            }
            block_min_indent = None;
        }

        if !is_blank {
            if bytes[i] == b'#' {
                push(out, i, line_end, TokenKind::Comment);
            } else if indent == 0 && is_yaml_doc_marker(bytes, i, line_end) {
                push(out, i, i + 3, TokenKind::Keyword);
            } else {
                let mut key_indent = indent;
                if bytes[i] == b'-'
                    && (i + 1 == line_end || matches!(bytes[i + 1], b' ' | b'\t' | b'\r'))
                {
                    push(out, i, i + 1, TokenKind::Punct);
                    let (next_i, next_indent) = count_yaml_indent(bytes, i + 1, line_end);
                    i = next_i;
                    key_indent = indent + 1 + next_indent;
                }
                if i < line_end && bytes[i] == b'#' {
                    push(out, i, line_end, TokenKind::Comment);
                } else if let Some(colon) = find_yaml_colon(bytes, i, line_end) {
                    push(out, i, colon, TokenKind::Property);
                    push(out, colon, colon + 1, TokenKind::Punct);
                    let (val_start, _) = count_yaml_indent(bytes, colon + 1, line_end);
                    if let Some(explicit) = scan_yaml_block_header(bytes, val_start, line_end) {
                        block_min_indent = Some(if explicit > 0 {
                            key_indent + explicit
                        } else {
                            key_indent + 1
                        });
                        if let Some(hash) = find_yaml_comment(bytes, val_start, line_end) {
                            push(out, val_start, hash, TokenKind::Punct);
                            push(out, hash, line_end, TokenKind::Comment);
                        } else {
                            push(out, val_start, line_end, TokenKind::Punct);
                        }
                    } else {
                        line_end = lex_kv_value(text, colon + 1, line_end, KvMode::Yaml, out);
                    }
                } else {
                    line_end = lex_kv_value(text, i, line_end, KvMode::Yaml, out);
                }
            }
        }
        line_start = (line_end + 1).min(bytes.len());
    }
}

fn find_yaml_comment(bytes: &[u8], start: usize, end: usize) -> Option<usize> {
    let mut i = start;
    while i < end {
        if bytes[i] == b'#' && (i == start || matches!(bytes[i - 1], b' ' | b'\t')) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_yaml_colon(bytes: &[u8], start: usize, end: usize) -> Option<usize> {
    if start >= end {
        return None;
    }
    let mut i = start;
    if bytes[i] == b'"' {
        let q_end = scan_quoted_ex(bytes, i, b'"', false, false).min(end);
        let mut after = q_end;
        while after < end && matches!(bytes[after], b' ' | b'\t') {
            after += 1;
        }
        return (after < end
            && bytes[after] == b':'
            && (after + 1 == end || matches!(bytes[after + 1], b' ' | b'\t' | b'\r')))
        .then_some(after);
    }
    if bytes[i] == b'\'' {
        let q_end = scan_doubled_quoted(bytes, i, b'\'', false).min(end);
        let mut after = q_end;
        while after < end && matches!(bytes[after], b' ' | b'\t') {
            after += 1;
        }
        return (after < end
            && bytes[after] == b':'
            && (after + 1 == end || matches!(bytes[after + 1], b' ' | b'\t' | b'\r')))
        .then_some(after);
    }
    while i < end {
        let b = bytes[i];
        if b == b'#' && (i == start || matches!(bytes[i - 1], b' ' | b'\t')) {
            return None;
        }
        if b == b':' && (i + 1 == end || matches!(bytes[i + 1], b' ' | b'\t' | b'\r')) {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum KvMode {
    Toml,
    Yaml,
}

fn lex_kv_value(
    text: &str,
    start: usize,
    mut end: usize,
    mode: KvMode,
    out: &mut Vec<ByteSpan>,
) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < end {
        let b = bytes[i];
        if b == b'#' {
            let is_comment =
                mode == KvMode::Toml || i == start || matches!(bytes[i - 1], b' ' | b'\t');
            if is_comment {
                push(out, i, end, TokenKind::Comment);
                return end;
            }
            i += 1;
            continue;
        }
        if mode == KvMode::Toml
            && (bytes[i..].starts_with(b"\"\"\"") || bytes[i..].starts_with(b"'''"))
        {
            let q_end = scan_toml_triple_quoted(bytes, i, b);
            push(out, i, q_end, TokenKind::String);
            if q_end > end {
                end = scan_line_end(bytes, q_end);
            }
            i = q_end;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let q_end = match (mode, b) {
                (KvMode::Toml, b'\'') => scan_literal_quoted(bytes, i, b'\'', false).min(end),
                (KvMode::Toml, b'"') => scan_quoted_ex(bytes, i, b'"', false, false).min(end),
                (KvMode::Yaml, b'\'') => scan_doubled_quoted(bytes, i, b'\'', true),
                (KvMode::Yaml, b'"') => scan_quoted_ex(bytes, i, b'"', true, true),
                _ => unreachable!(),
            };
            push(out, i, q_end, TokenKind::String);
            if q_end > end {
                end = scan_line_end(bytes, q_end);
            }
            i = q_end;
            continue;
        }
        if is_number_start(bytes, i) {
            let n_end = scan_number(bytes, i).min(end);
            push(out, i, n_end, TokenKind::Number);
            i = n_end;
            continue;
        }
        if b.is_ascii_alphabetic() {
            let w_start = i;
            i += 1;
            while i < end && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if matches!(
                &text[w_start..i],
                "true" | "false" | "null" | "True" | "False" | "None" | "yes" | "no"
            ) {
                push(out, w_start, i, TokenKind::Number);
            }
            continue;
        }
        i = step_char(text, i);
    }
    end
}

fn lex_markdown(text: &str, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut line_start = 0;
    let mut fence: Option<(u8, usize)> = None;
    while line_start < bytes.len() {
        let line_end = scan_line_end(bytes, line_start);
        let line = &bytes[line_start..line_end];
        let trimmed_offset = line
            .iter()
            .position(|&b| b != b' ' && b != b'\t')
            .unwrap_or(line.len());
        let first = line_start + trimmed_offset;
        if bytes[first..line_end].starts_with(b"```") || bytes[first..line_end].starts_with(b"~~~")
        {
            let fc = bytes[first];
            let fl = bytes[first..line_end]
                .iter()
                .take_while(|&&b| b == fc)
                .count();
            match fence {
                None => fence = Some((fc, fl)),
                Some((open_c, open_len))
                    if fc == open_c
                        && fl >= open_len
                        && bytes[first + fl..line_end]
                            .iter()
                            .all(|&b| matches!(b, b' ' | b'\t' | b'\r')) =>
                {
                    fence = None;
                }
                Some(_) => {}
            }
            push(out, first, line_end, TokenKind::Comment);
        } else if fence.is_some() {
            push(out, line_start, line_end, TokenKind::Property);
        } else if bytes[first..line_end].starts_with(b"#") {
            push(out, first, line_end, TokenKind::Tag);
        } else if bytes[first..line_end].starts_with(b">") {
            push(out, first, line_end, TokenKind::Comment);
        } else {
            // Inline `code`, **bold**, and [links](url)
            let mut i = line_start;
            while i < line_end {
                if bytes[i] == b'`' {
                    if let Some(rel) = memchr::memchr(b'`', &bytes[i + 1..line_end]) {
                        let end = i + 1 + rel + 1;
                        push(out, i, end, TokenKind::Property);
                        i = end;
                        continue;
                    }
                }
                if bytes[i..line_end].starts_with(b"**") {
                    if let Some(rel) = memchr::memmem::find(&bytes[i + 2..line_end], b"**") {
                        let end = i + 2 + rel + 2;
                        push(out, i, end, TokenKind::Keyword);
                        i = end;
                        continue;
                    }
                }
                if bytes[i] == b'[' {
                    if let Some(close) = memchr::memchr(b']', &bytes[i + 1..line_end]) {
                        let bracket_end = i + 1 + close + 1;
                        if bytes.get(bracket_end) == Some(&b'(') {
                            if let Some(paren) =
                                memchr::memchr(b')', &bytes[bracket_end + 1..line_end])
                            {
                                let url_end = bracket_end + 1 + paren + 1;
                                push(out, i, bracket_end, TokenKind::Tag);
                                push(out, bracket_end, url_end, TokenKind::String);
                                i = url_end;
                                continue;
                            }
                        }
                    }
                }
                i = step_char(text, i);
            }
        }
        line_start = (line_end + 1).min(bytes.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLOR_COMMENT: u32 = LIGHT_PALETTE[TokenKind::Comment as usize];
    const COLOR_KEYWORD: u32 = LIGHT_PALETTE[TokenKind::Keyword as usize];
    const COLOR_STRING: u32 = LIGHT_PALETTE[TokenKind::String as usize];
    const COLOR_NUMBER: u32 = LIGHT_PALETTE[TokenKind::Number as usize];
    const COLOR_PROPERTY: u32 = LIGHT_PALETTE[TokenKind::Property as usize];
    const COLOR_TAG: u32 = LIGHT_PALETTE[TokenKind::Tag as usize];

    #[test]
    fn keyword_tables_are_strictly_sorted() {
        for table in [
            JS_TS_KEYWORDS,
            RUST_KEYWORDS,
            PYTHON_KEYWORDS,
            SHELL_KEYWORDS,
        ] {
            assert!(table.windows(2).all(|w| w[0] < w[1]));
        }
        assert!(SQL_KEYWORDS.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn highlights_json_keys_strings_numbers_and_booleans() {
        let doc = "{\"name\": \"Lightpad\", \"count\": 42, \"ok\": true}";
        let spans = tokenize(Language::Json, doc, false);
        assert!(spans.iter().any(|s| s.color == COLOR_PROPERTY));
        assert!(spans.iter().any(|s| s.color == COLOR_STRING));
        assert!(spans.iter().any(|s| s.color == COLOR_NUMBER));
        let dark_spans = tokenize(Language::Json, doc, true);
        assert_eq!(dark_spans.len(), spans.len());
        assert_ne!(dark_spans[0].color, spans[0].color);
        // UTF-16 offsets stay within document length and are strictly ordered.
        let total_u16 = doc.encode_utf16().count() as i32;
        for w in spans.windows(2) {
            assert!(w[0].start_u16 < w[0].end_u16);
            assert!(w[0].end_u16 <= w[1].start_u16);
            assert!(w[1].end_u16 <= total_u16);
        }
    }

    #[test]
    fn bl049_the_end_of_a_long_document_has_spans() {
        let text = "[1, true],\n".repeat(8_000);
        let spans = tokenize(Language::Json, &text, false);
        assert!(spans.len() > 30_000);
        let last = spans.last().unwrap();
        assert_eq!(last.end_u16 as usize, text.len() - 1);
    }

    #[test]
    fn highlights_xml_tags_attributes_values_and_entities() {
        let doc = "<?xml version=\"1.0\"?><rss xmlns:g=\"http://example.com\"><!-- note --><g:title>A &amp; B</g:title></rss>";
        let spans = tokenize(Language::Xml, doc, false);
        assert!(spans.iter().any(|s| s.color == COLOR_TAG));
        assert!(spans.iter().any(|s| s.color == COLOR_PROPERTY));
        assert!(spans.iter().any(|s| s.color == COLOR_STRING));
        assert!(spans.iter().any(|s| s.color == COLOR_COMMENT));
        assert!(spans.iter().any(|s| s.color == COLOR_NUMBER));
    }

    #[test]
    fn highlights_code_and_handles_emojis_accurately() {
        let doc = "// 😀 comment\nfn main() {\n    let x = \"hi\";\n    let n = 123;\n}\n";
        let spans = tokenize(Language::Rust, doc, false);
        assert!(spans.iter().any(|s| s.color == COLOR_COMMENT));
        assert!(spans.iter().any(|s| s.color == COLOR_KEYWORD));
        assert!(spans.iter().any(|s| s.color == COLOR_STRING));
        assert!(spans.iter().any(|s| s.color == COLOR_NUMBER));
        // Verify 'fn' starts at UTF-16 offset 14 ("// 😀 comment\n" = 3 + 2 + 9 = 14 UTF-16 units).
        let fn_span = spans.iter().find(|s| s.color == COLOR_KEYWORD).unwrap();
        assert_eq!(fn_span.start_u16, 14);
        assert_eq!(fn_span.end_u16, 16);
    }

    #[test]
    fn plain_text_and_oversized_buffers_return_empty() {
        assert!(tokenize(Language::Plain, "hello world", false).is_empty());
        let big = "a".repeat(MAX_HIGHLIGHT_BYTES + 1);
        assert!(tokenize(Language::Json, &big, false).is_empty());
    }

    #[test]
    fn audit_regression_rust_chars_shebang_cdata_and_sql() {
        // Escaped quote char literal '\'' and multi-byte char literal 'é'
        let rust_doc = "#!/usr/bin/env rust-script\nlet q = '\\''; let e = 'é'; fn ok() {}\n";
        let spans = tokenize(Language::Rust, rust_doc, false);
        assert!(spans.iter().any(|s| s.color == COLOR_KEYWORD));
        let quote_start = rust_doc.find("'\\''").unwrap();
        let quote_span = spans
            .iter()
            .find(|s| s.start_u16 == quote_start as i32)
            .expect("char literal span");
        assert_eq!(quote_span.end_u16, (quote_start + 4) as i32);
        assert_eq!(quote_span.color, COLOR_STRING);

        // Empty CDATA highlights both opening and closing delimiters.
        let xml_spans = tokenize(Language::Xml, "<![CDATA[]]>", false);
        assert_eq!(xml_spans.len(), 1); // merged contiguous COLOR_KEYWORD spans 0..12
        assert_eq!((xml_spans[0].start_u16, xml_spans[0].end_u16), (0, 12));

        // SQL case-insensitive keywords and constants.
        let sql_spans = tokenize(
            Language::Sql,
            "select true from users where id is null",
            false,
        );
        assert!(sql_spans.iter().any(|s| s.color == COLOR_KEYWORD));
        assert!(sql_spans.iter().any(|s| s.color == COLOR_NUMBER));
    }

    fn span_for(text: &str, spans: &[HighlightSpan], needle: &str) -> HighlightSpan {
        let byte_start = text.find(needle).expect("needle in text");
        let start_u16 = text[..byte_start].encode_utf16().count() as i32;
        let end_u16 = start_u16 + needle.encode_utf16().count() as i32;
        *spans
            .iter()
            .find(|s| s.start_u16 == start_u16 && s.end_u16 == end_u16)
            .unwrap_or_else(|| {
                panic!("missing exact span for {needle:?} ({start_u16}..{end_u16}) in {spans:?}")
            })
    }

    fn assert_valid_u16_spans(text: &str, spans: &[HighlightSpan]) {
        let total = text.encode_utf16().count() as i32;
        let mut bounds = vec![false; total as usize + 1];
        let mut pos = 0usize;
        bounds[0] = true;
        for ch in text.chars() {
            pos += ch.len_utf16();
            bounds[pos] = true;
        }
        let mut prev_end = 0i32;
        for s in spans {
            assert!(s.start_u16 >= prev_end, "overlapping span {s:?}");
            assert!(s.start_u16 < s.end_u16, "empty span {s:?}");
            assert!(s.end_u16 <= total, "out of range span {s:?}");
            assert!(bounds[s.start_u16 as usize], "mid-surrogate start {s:?}");
            assert!(bounds[s.end_u16 as usize], "mid-surrogate end {s:?}");
            prev_end = s.end_u16;
        }
    }

    #[test]
    fn rust_nested_block_comments_raw_strings_and_attributes() {
        let doc = "/* outer /* inner */ still comment */ fn real() {}\n\
                   let a = r#\"hello \"fn fake()\" 😀\nworld\"#;\n\
                   let b = br##\"x\"#y\"##;\n\
                   #[doc = \"a ] b\"] fn after() {}\n";
        let spans = tokenize(Language::Rust, doc, false);
        assert_valid_u16_spans(doc, &spans);
        assert_eq!(
            span_for(doc, &spans, "/* outer /* inner */ still comment */").color,
            COLOR_COMMENT
        );
        assert_eq!(
            span_for(doc, &spans, "r#\"hello \"fn fake()\" 😀\nworld\"#").color,
            COLOR_STRING
        );
        assert_eq!(span_for(doc, &spans, "br##\"x\"#y\"##").color, COLOR_STRING);
        assert_eq!(
            span_for(doc, &spans, "#[doc = \"a ] b\"]").color,
            COLOR_PROPERTY
        );
        assert_eq!(span_for(doc, &spans, "fn").color, COLOR_KEYWORD);
        // "after" keyword `fn` after attribute must still be highlighted.
        let after_pos = doc.find("fn after").unwrap();
        let after_u16 = doc[..after_pos].encode_utf16().count() as i32;
        assert!(
            spans
                .iter()
                .any(|s| s.start_u16 == after_u16 && s.color == COLOR_KEYWORD)
        );
        // Unclosed nested comment and raw string stay bounded and valid.
        let unclosed = "/* /* fn x() {} */ still comment";
        let us = tokenize(Language::Rust, unclosed, false);
        assert_valid_u16_spans(unclosed, &us);
        assert_eq!(us.len(), 1);
        assert_eq!(us[0].color, COLOR_COMMENT);
        let unclosed_raw = "let x = r##\"😀 unclosed \"# ";
        assert_valid_u16_spans(unclosed_raw, &tokenize(Language::Rust, unclosed_raw, false));
    }

    #[test]
    fn js_nested_template_literals_and_python_triple_quotes() {
        let js = "const s = `a ${`b ${/*}*/ \"}\"} c`} d`;\nfunction ok() {}";
        let js_spans = tokenize(Language::JavaScript, js, false);
        assert_valid_u16_spans(js, &js_spans);
        assert_eq!(
            span_for(js, &js_spans, "`a ${`b ${/*}*/ \"}\"} c`} d`").color,
            COLOR_STRING
        );
        assert_eq!(span_for(js, &js_spans, "function").color, COLOR_KEYWORD);

        let py = "x = \"\"\"hello \\\"\"\" 😀\nstill string\"\"\"\ndef real(): pass\n";
        let py_spans = tokenize(Language::Python, py, false);
        assert_valid_u16_spans(py, &py_spans);
        assert_eq!(
            span_for(py, &py_spans, "\"\"\"hello \\\"\"\" 😀\nstill string\"\"\"").color,
            COLOR_STRING
        );
        assert_eq!(span_for(py, &py_spans, "def").color, COLOR_KEYWORD);

        // Unclosed template literal and triple quote.
        let bad_js = "const x = `${`${\"unclosed";
        assert_valid_u16_spans(bad_js, &tokenize(Language::TypeScript, bad_js, false));
    }

    #[test]
    fn sql_doubled_quotes_multiline_and_comments() {
        let sql = "SELECT 'it''s\na ''test''' FROM \"my \"\"tbl\"\"\" -- end\n/* c */ SELECT 'C:\\path\\' WHERE 1=1";
        let spans = tokenize(Language::Sql, sql, false);
        assert_valid_u16_spans(sql, &spans);
        assert_eq!(
            span_for(sql, &spans, "'it''s\na ''test'''").color,
            COLOR_STRING
        );
        assert_eq!(
            span_for(sql, &spans, "\"my \"\"tbl\"\"\"").color,
            COLOR_STRING
        );
        assert_eq!(span_for(sql, &spans, "'C:\\path\\'").color, COLOR_STRING);
        assert_eq!(span_for(sql, &spans, "-- end").color, COLOR_COMMENT);
        assert_eq!(span_for(sql, &spans, "/* c */").color, COLOR_COMMENT);
    }

    #[test]
    fn toml_and_yaml_strings_comments_and_block_scalars() {
        let toml = "[\"a]b#c\"] # real\n\
                    \"x=y\" = 'C:\\dir\\' # trail\n\
                    body = \"\"\"\n\
                    # not comment\n\
                    [not.section]\n\
                    \"\"\" # after\n";
        let ts = tokenize(Language::Toml, toml, false);
        assert_valid_u16_spans(toml, &ts);
        assert_eq!(span_for(toml, &ts, "[\"a]b#c\"]").color, COLOR_TAG);
        assert_eq!(span_for(toml, &ts, "# real").color, COLOR_COMMENT);
        assert_eq!(span_for(toml, &ts, "'C:\\dir\\'").color, COLOR_STRING);
        assert_eq!(span_for(toml, &ts, "# trail").color, COLOR_COMMENT);
        assert_eq!(
            span_for(toml, &ts, "\"\"\"\n# not comment\n[not.section]\n\"\"\"").color,
            COLOR_STRING
        );
        assert_eq!(span_for(toml, &ts, "# after").color, COLOR_COMMENT);

        let yaml = concat!(
            "url: https://example.com/#frag # note\n",
            "msg: 'it''s fine' # ok\n",
            "\"a: b\": 1\n",
            "script: |\n",
            "  # not yaml comment\n",
            "  echo: not key\n",
            "after: true\n",
        );
        let ys = tokenize(Language::Yaml, yaml, false);
        assert_valid_u16_spans(yaml, &ys);
        assert_eq!(span_for(yaml, &ys, "# note").color, COLOR_COMMENT);
        assert_eq!(span_for(yaml, &ys, "'it''s fine'").color, COLOR_STRING);
        assert_eq!(span_for(yaml, &ys, "# ok").color, COLOR_COMMENT);
        assert_eq!(span_for(yaml, &ys, "\"a: b\"").color, COLOR_PROPERTY);
        assert_eq!(
            span_for(yaml, &ys, "# not yaml comment").color,
            COLOR_STRING
        );
        assert_eq!(span_for(yaml, &ys, "echo: not key").color, COLOR_STRING);
        assert_eq!(span_for(yaml, &ys, "after").color, COLOR_PROPERTY);
    }

    #[test]
    fn css_comments_strings_and_jsonc_lookahead_and_utf16_surrogates() {
        let css = "/* 😀 */ .btn { content: \"a\\\"b\\\n c\";\tcolor: #fff; }";
        let cs = tokenize(Language::Css, css, false);
        assert_valid_u16_spans(css, &cs);
        assert_eq!(span_for(css, &cs, "/* 😀 */").color, COLOR_COMMENT);
        assert_eq!(span_for(css, &cs, "\"a\\\"b\\\n c\"").color, COLOR_STRING);
        assert_eq!(span_for(css, &cs, "color").color, COLOR_PROPERTY);

        let jsonc = "{ \"k\" /* c */ : \"v\" }\n\"unclosed\\\n\"next\": 1";
        let js = tokenize(Language::Jsonc, jsonc, false);
        assert_valid_u16_spans(jsonc, &js);
        assert_eq!(span_for(jsonc, &js, "\"k\"").color, COLOR_PROPERTY);
        assert_eq!(span_for(jsonc, &js, "\"next\"").color, COLOR_PROPERTY);

        // Surrogate-pair boundary checks across multiple languages.
        let emoji_md = "```md\n~~~\n😀 **bold**\n```\n## 😀 Head\n";
        let ms = tokenize(Language::Markdown, emoji_md, false);
        assert_valid_u16_spans(emoji_md, &ms);
        assert_eq!(span_for(emoji_md, &ms, "## 😀 Head").color, COLOR_TAG);
    }
}
