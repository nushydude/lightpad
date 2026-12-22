use crate::{chrome::rgb, document::Language, format::catch_panic};

/// Skip highlighting documents larger than 512 KiB to keep UI rendering instant.
/// Large-file viewer pages (~256 KiB, ~350 KiB when pretty-printed) still fit comfortably.
pub const MAX_HIGHLIGHT_BYTES: usize = 512 * 1024;

pub const COLOR_DEFAULT: u32 = crate::chrome::INK;
pub const COLOR_DEFAULT_DARK: u32 = rgb(228, 232, 226);
pub const COLOR_COMMENT: u32 = rgb(115, 126, 117);
pub const COLOR_KEYWORD: u32 = rgb(142, 46, 112);
pub const COLOR_STRING: u32 = rgb(42, 118, 68);
pub const COLOR_NUMBER: u32 = rgb(176, 86, 18);
pub const COLOR_PROPERTY: u32 = rgb(30, 92, 148);
pub const COLOR_TAG: u32 = rgb(23, 112, 102);
pub const COLOR_PUNCT: u32 = rgb(112, 118, 112);

pub fn default_color(dark: bool) -> u32 {
    if dark {
        COLOR_DEFAULT_DARK
    } else {
        COLOR_DEFAULT
    }
}

fn themed_color(color: u32, dark: bool) -> u32 {
    if !dark {
        return color;
    }
    match color {
        COLOR_COMMENT => rgb(122, 138, 126),
        COLOR_KEYWORD => rgb(214, 148, 206),
        COLOR_STRING => rgb(138, 206, 152),
        COLOR_NUMBER => rgb(236, 178, 108),
        COLOR_PROPERTY => rgb(126, 186, 238),
        COLOR_TAG => rgb(104, 204, 190),
        COLOR_PUNCT => rgb(154, 164, 156),
        _ => COLOR_DEFAULT_DARK,
    }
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
    color: u32,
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
    let mut raw = Vec::new();
    match language {
        Language::Plain => return Vec::new(),
        Language::Json => lex_json(text, false, &mut raw),
        Language::Jsonc => lex_json(text, true, &mut raw),
        Language::Xml | Language::Html => lex_markup(text, &mut raw),
        Language::Css => lex_css(text, &mut raw),
        Language::JavaScript | Language::TypeScript => lex_code(text, CodeDialect::JsTs, &mut raw),
        Language::Rust => lex_code(text, CodeDialect::Rust, &mut raw),
        Language::Python => lex_code(text, CodeDialect::Python, &mut raw),
        Language::Shell => lex_code(text, CodeDialect::Shell, &mut raw),
        Language::Sql => lex_code(text, CodeDialect::Sql, &mut raw),
        Language::Toml => lex_toml(text, &mut raw),
        Language::Yaml => lex_yaml(text, &mut raw),
        Language::Markdown => lex_markdown(text, &mut raw),
    }
    if raw.is_empty() {
        return Vec::new();
    }

    // Merge contiguous spans with the same color and convert byte ranges to UTF-16 in one O(N) pass.
    let mut merged: Vec<ByteSpan> = Vec::with_capacity(raw.len());
    for span in raw {
        if span.start >= span.end || span.color == COLOR_DEFAULT {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if last.color == span.color && last.end == span.start {
                last.end = span.end;
                continue;
            }
        }
        merged.push(span);
    }

    let mut out = Vec::with_capacity(merged.len());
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
    for span in merged {
        if !text.is_char_boundary(span.start) || !text.is_char_boundary(span.end) {
            continue;
        }
        let start_u16 = advance(span.start, &mut byte_cursor, &mut u16_cursor);
        let end_u16 = advance(span.end, &mut byte_cursor, &mut u16_cursor);
        if end_u16 > start_u16 {
            out.push(HighlightSpan {
                start_u16,
                end_u16,
                color: themed_color(span.color, dark),
            });
        }
    }
    out
}

fn push(out: &mut Vec<ByteSpan>, start: usize, end: usize, color: u32) {
    if end > start {
        out.push(ByteSpan { start, end, color });
    }
}

fn scan_quoted(bytes: &[u8], start: usize, quote: u8, allow_newlines: bool) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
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

fn scan_line_end(bytes: &[u8], start: usize) -> usize {
    memchr::memchr(b'\n', &bytes[start..]).map_or(bytes.len(), |rel| start + rel)
}

fn scan_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    while i + 1 < bytes.len() {
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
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
                push(out, i, end, COLOR_COMMENT);
                i = end;
                continue;
            }
            if bytes[i + 1] == b'*' {
                let end = scan_block_comment(bytes, i);
                push(out, i, end, COLOR_COMMENT);
                i = end;
                continue;
            }
        }
        if b == b'"' {
            let end = scan_quoted(bytes, i, b'"', false);
            // Look ahead past whitespace (and comments in JSONC) for ':' to distinguish object keys.
            let mut look = end;
            while look < bytes.len() && bytes[look].is_ascii_whitespace() {
                look += 1;
            }
            let color = if look < bytes.len() && bytes[look] == b':' {
                COLOR_PROPERTY
            } else {
                COLOR_STRING
            };
            push(out, i, end, color);
            i = end;
            continue;
        }
        if b.is_ascii_digit() || (b == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let end = scan_number(bytes, i);
            push(out, i, end, COLOR_NUMBER);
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
                push(out, start, i, COLOR_NUMBER);
            }
            continue;
        }
        if matches!(b, b'{' | b'}' | b'[' | b']' | b':' | b',') {
            push(out, i, i + 1, COLOR_PUNCT);
            i += 1;
            continue;
        }
        i += text[i..].chars().next().map_or(1, char::len_utf8);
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
                push(out, i, end, COLOR_COMMENT);
                i = end;
                continue;
            }
            // CDATA <![CDATA[ ... ]]>
            if bytes[i..].starts_with(b"<![CDATA[") {
                let end = memchr::memmem::find(&bytes[i + 9..], b"]]>")
                    .map_or(bytes.len(), |rel| i + 9 + rel + 3);
                push(out, i, i + 9, COLOR_KEYWORD);
                if end > i + 9 + 3 && bytes[end - 3..end] == *b"]]>" {
                    push(out, end - 3, end, COLOR_KEYWORD);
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
                push(out, i, end, COLOR_KEYWORD);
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
                push(out, i, j + 1, COLOR_NUMBER);
                i = j + 1;
                continue;
            }
        }
        i += text[i..].chars().next().map_or(1, char::len_utf8);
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
    push(out, i, open_end, COLOR_PUNCT);
    i = open_end;

    // Tag name (allows namespace prefixes like g:price, xml-stylesheet)
    let name_start = i;
    while i < end
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b':' | b'-' | b'_' | b'.'))
    {
        i += 1;
    }
    if i > name_start {
        push(out, name_start, i, COLOR_TAG);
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
            push(out, p_start, i, COLOR_PUNCT);
            continue;
        }
        if b == b'"' || b == b'\'' {
            let val_end = scan_quoted_no_escape(bytes, i, end, b);
            push(out, i, val_end, COLOR_STRING);
            i = val_end;
            continue;
        }
        if b == b'=' {
            push(out, i, i + 1, COLOR_PUNCT);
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
            push(out, attr_start, i, COLOR_PROPERTY);
            continue;
        }
        i += text[i..end].chars().next().map_or(1, char::len_utf8);
    }
}

fn scan_quoted_no_escape(bytes: &[u8], start: usize, limit: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < limit {
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    limit
}

fn lex_css(text: &str, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut brace_depth = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let end = scan_block_comment(bytes, i);
            push(out, i, end, COLOR_COMMENT);
            i = end;
            continue;
        }
        if b == b'"' || b == b'\'' {
            let end = scan_quoted(bytes, i, b, false);
            push(out, i, end, COLOR_STRING);
            i = end;
            continue;
        }
        if b == b'{' {
            brace_depth += 1;
            push(out, i, i + 1, COLOR_PUNCT);
            i += 1;
            continue;
        }
        if b == b'}' {
            brace_depth = brace_depth.saturating_sub(1);
            push(out, i, i + 1, COLOR_PUNCT);
            i += 1;
            continue;
        }
        if b == b'@' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
                i += 1;
            }
            push(out, start, i, COLOR_KEYWORD);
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
                    COLOR_NUMBER
                } else {
                    COLOR_TAG
                },
            );
            continue;
        }
        if b.is_ascii_digit() || (b == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let mut end = scan_number(bytes, i);
            while end < bytes.len() && (bytes[end].is_ascii_alphabetic() || bytes[end] == b'%') {
                end += 1;
            }
            push(out, i, end, COLOR_NUMBER);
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
            while look < bytes.len() && bytes[look] == b' ' {
                look += 1;
            }
            if brace_depth > 0 && bytes.get(look) == Some(&b':') {
                push(out, start, i, COLOR_PROPERTY);
            } else if brace_depth == 0 {
                push(out, start, i, COLOR_TAG);
            }
            continue;
        }
        i += text[i..].chars().next().map_or(1, char::len_utf8);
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
        match dialect {
            CodeDialect::JsTs | CodeDialect::Rust => {
                if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    let end = scan_line_end(bytes, i);
                    push(out, i, end, COLOR_COMMENT);
                    i = end;
                    continue;
                }
                if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    let end = scan_block_comment(bytes, i);
                    push(out, i, end, COLOR_COMMENT);
                    i = end;
                    continue;
                }
            }
            CodeDialect::Python | CodeDialect::Shell => {
                if b == b'#' {
                    let end = scan_line_end(bytes, i);
                    push(out, i, end, COLOR_COMMENT);
                    i = end;
                    continue;
                }
            }
            CodeDialect::Sql => {
                if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
                    let end = scan_line_end(bytes, i);
                    push(out, i, end, COLOR_COMMENT);
                    i = end;
                    continue;
                }
                if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    let end = scan_block_comment(bytes, i);
                    push(out, i, end, COLOR_COMMENT);
                    i = end;
                    continue;
                }
            }
        }

        // Python triple-quoted strings
        if dialect == CodeDialect::Python
            && (bytes[i..].starts_with(b"\"\"\"") || bytes[i..].starts_with(b"'''"))
        {
            let delim = &bytes[i..i + 3];
            let end = memchr::memmem::find(&bytes[i + 3..], delim)
                .map_or(bytes.len(), |rel| i + 3 + rel + 3);
            push(out, i, end, COLOR_STRING);
            i = end;
            continue;
        }

        // Rust attributes #[...]
        if dialect == CodeDialect::Rust
            && b == b'#'
            && matches!(bytes.get(i + 1), Some(b'[' | b'!'))
        {
            let end = memchr::memchr(b']', &bytes[i..]).map_or(bytes.len(), |rel| i + rel + 1);
            push(out, i, end, COLOR_PROPERTY);
            i = end;
            continue;
        }

        // Strings
        if b == b'"'
            || (b == b'`' && matches!(dialect, CodeDialect::JsTs | CodeDialect::Shell))
            || (b == b'\'' && dialect != CodeDialect::Rust)
        {
            let multiline = b == b'`';
            let end = scan_quoted(bytes, i, b, multiline);
            push(out, i, end, COLOR_STRING);
            i = end;
            continue;
        }
        // Rust char literal vs lifetime
        if dialect == CodeDialect::Rust && b == b'\'' {
            if let Some(end) = scan_rust_char_or_lifetime(bytes, i) {
                let is_char = end >= i + 2 && bytes[end - 1] == b'\'';
                push(
                    out,
                    i,
                    end,
                    if is_char {
                        COLOR_STRING
                    } else {
                        COLOR_PROPERTY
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
                push(out, start, i, COLOR_PROPERTY);
            }
            continue;
        }

        // Numbers
        if b.is_ascii_digit() {
            let end = scan_number(bytes, i);
            push(out, i, end, COLOR_NUMBER);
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
                push(out, start, i, COLOR_KEYWORD);
            } else if is_constant(dialect, word) {
                push(out, start, i, COLOR_NUMBER);
            } else if matches!(
                dialect,
                CodeDialect::Rust | CodeDialect::JsTs | CodeDialect::Python
            ) && word.as_bytes()[0].is_ascii_uppercase()
                && word.bytes().any(|c| c.is_ascii_lowercase())
            {
                push(out, start, i, COLOR_TAG);
            } else if bytes.get(i) == Some(&b'(')
                || (dialect == CodeDialect::Rust && bytes.get(i) == Some(&b'!'))
            {
                push(out, start, i, COLOR_PROPERTY);
            }
            continue;
        }

        i += text[i..].chars().next().map_or(1, char::len_utf8);
    }
}

fn scan_rust_char_or_lifetime(bytes: &[u8], start: usize) -> Option<usize> {
    if start + 1 >= bytes.len() {
        return None;
    }
    // Escaped char literal like '\n' or '\x7f'
    if bytes[start + 1] == b'\\' {
        let mut i = start + 2;
        while i < bytes.len() && i - start <= 10 && bytes[i] != b'\n' {
            if bytes[i] == b'\'' {
                return Some(i + 1);
            }
            i += 1;
        }
        return None;
    }
    // Single-byte char literal like 'a'
    if start + 2 < bytes.len() && bytes[start + 2] == b'\'' {
        return Some(start + 3);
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

fn is_keyword(dialect: CodeDialect, word: &str) -> bool {
    match dialect {
        CodeDialect::JsTs => matches!(
            word,
            "async"
                | "await"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "default"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "export"
                | "extends"
                | "finally"
                | "for"
                | "from"
                | "function"
                | "if"
                | "implements"
                | "import"
                | "in"
                | "instanceof"
                | "interface"
                | "let"
                | "new"
                | "of"
                | "private"
                | "protected"
                | "public"
                | "readonly"
                | "return"
                | "static"
                | "super"
                | "switch"
                | "this"
                | "throw"
                | "try"
                | "type"
                | "typeof"
                | "var"
                | "void"
                | "while"
                | "yield"
                | "as"
        ),
        CodeDialect::Rust => matches!(
            word,
            "as" | "async"
                | "await"
                | "break"
                | "const"
                | "continue"
                | "crate"
                | "dyn"
                | "else"
                | "enum"
                | "extern"
                | "fn"
                | "for"
                | "if"
                | "impl"
                | "in"
                | "let"
                | "loop"
                | "match"
                | "mod"
                | "move"
                | "mut"
                | "pub"
                | "ref"
                | "return"
                | "self"
                | "Self"
                | "static"
                | "struct"
                | "super"
                | "trait"
                | "type"
                | "unsafe"
                | "use"
                | "where"
                | "while"
        ),
        CodeDialect::Python => matches!(
            word,
            "and"
                | "as"
                | "assert"
                | "async"
                | "await"
                | "break"
                | "class"
                | "continue"
                | "def"
                | "del"
                | "elif"
                | "else"
                | "except"
                | "finally"
                | "for"
                | "from"
                | "global"
                | "if"
                | "import"
                | "in"
                | "is"
                | "lambda"
                | "nonlocal"
                | "not"
                | "or"
                | "pass"
                | "raise"
                | "return"
                | "try"
                | "while"
                | "with"
                | "yield"
        ),
        CodeDialect::Shell => matches!(
            word,
            "if" | "then"
                | "else"
                | "elif"
                | "fi"
                | "for"
                | "in"
                | "do"
                | "done"
                | "while"
                | "until"
                | "case"
                | "esac"
                | "function"
                | "local"
                | "export"
                | "return"
                | "exit"
                | "echo"
                | "set"
                | "unset"
        ),
        CodeDialect::Sql => {
            let up = word.to_ascii_uppercase();
            matches!(
                up.as_str(),
                "SELECT"
                    | "FROM"
                    | "WHERE"
                    | "JOIN"
                    | "INNER"
                    | "LEFT"
                    | "RIGHT"
                    | "OUTER"
                    | "FULL"
                    | "CROSS"
                    | "ON"
                    | "AS"
                    | "AND"
                    | "OR"
                    | "NOT"
                    | "IN"
                    | "IS"
                    | "LIKE"
                    | "BETWEEN"
                    | "ORDER"
                    | "GROUP"
                    | "BY"
                    | "HAVING"
                    | "LIMIT"
                    | "OFFSET"
                    | "DISTINCT"
                    | "INSERT"
                    | "INTO"
                    | "VALUES"
                    | "UPDATE"
                    | "SET"
                    | "DELETE"
                    | "CREATE"
                    | "ALTER"
                    | "DROP"
                    | "TABLE"
                    | "INDEX"
                    | "VIEW"
                    | "UNION"
                    | "ALL"
                    | "CASE"
                    | "WHEN"
                    | "THEN"
                    | "ELSE"
                    | "END"
                    | "ASC"
                    | "DESC"
                    | "WITH"
                    | "PRIMARY"
                    | "KEY"
                    | "FOREIGN"
                    | "REFERENCES"
                    | "BEGIN"
                    | "COMMIT"
                    | "ROLLBACK"
            )
        }
    }
}

fn is_constant(dialect: CodeDialect, word: &str) -> bool {
    match dialect {
        CodeDialect::JsTs => matches!(word, "true" | "false" | "null" | "undefined" | "NaN"),
        CodeDialect::Rust => matches!(word, "true" | "false" | "Some" | "None" | "Ok" | "Err"),
        CodeDialect::Python => matches!(word, "True" | "False" | "None"),
        CodeDialect::Shell => matches!(word, "true" | "false"),
        CodeDialect::Sql => {
            let up = word.to_ascii_uppercase();
            matches!(up.as_str(), "TRUE" | "FALSE" | "NULL")
        }
    }
}

fn lex_toml(text: &str, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut line_start = 0;
    while line_start < bytes.len() {
        let line_end = scan_line_end(bytes, line_start);
        let mut i = line_start;
        while i < line_end && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < line_end {
            if bytes[i] == b'#' {
                push(out, i, line_end, COLOR_COMMENT);
            } else if bytes[i] == b'[' {
                let close = memchr::memchr(b']', &bytes[i..line_end]).map_or(line_end, |rel| {
                    let mut c = i + rel + 1;
                    if bytes.get(c) == Some(&b']') {
                        c += 1;
                    }
                    c
                });
                push(out, i, close, COLOR_TAG);
                if let Some(hash) = memchr::memchr(b'#', &bytes[close..line_end]) {
                    push(out, close + hash, line_end, COLOR_COMMENT);
                }
            } else if let Some(eq) = memchr::memchr(b'=', &bytes[i..line_end]) {
                let eq_pos = i + eq;
                let mut key_end = eq_pos;
                while key_end > i && matches!(bytes[key_end - 1], b' ' | b'\t') {
                    key_end -= 1;
                }
                push(out, i, key_end, COLOR_PROPERTY);
                push(out, eq_pos, eq_pos + 1, COLOR_PUNCT);
                lex_kv_value(text, eq_pos + 1, line_end, out);
            }
        }
        line_start = (line_end + 1).min(bytes.len());
    }
}

fn lex_yaml(text: &str, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut line_start = 0;
    while line_start < bytes.len() {
        let line_end = scan_line_end(bytes, line_start);
        let mut i = line_start;
        while i < line_end && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i < line_end {
            if bytes[i] == b'#' {
                push(out, i, line_end, COLOR_COMMENT);
            } else if bytes[i..line_end].starts_with(b"---")
                || bytes[i..line_end].starts_with(b"...")
            {
                push(out, i, i + 3, COLOR_KEYWORD);
            } else {
                if bytes[i] == b'-' && bytes.get(i + 1).is_some_and(|&c| c == b' ' || c == b'\t') {
                    push(out, i, i + 1, COLOR_PUNCT);
                    i += 1;
                    while i < line_end && matches!(bytes[i], b' ' | b'\t') {
                        i += 1;
                    }
                }
                // Key: value
                if let Some(colon) = find_yaml_colon(&bytes[i..line_end]) {
                    let colon_pos = i + colon;
                    push(out, i, colon_pos, COLOR_PROPERTY);
                    push(out, colon_pos, colon_pos + 1, COLOR_PUNCT);
                    lex_kv_value(text, colon_pos + 1, line_end, out);
                } else {
                    lex_kv_value(text, i, line_end, out);
                }
            }
        }
        line_start = (line_end + 1).min(bytes.len());
    }
}

fn find_yaml_colon(line: &[u8]) -> Option<usize> {
    if line.is_empty() || line[0] == b'"' || line[0] == b'\'' {
        return None;
    }
    for (idx, &b) in line.iter().enumerate() {
        if b == b'#' {
            return None;
        }
        if b == b':' && (idx + 1 == line.len() || matches!(line[idx + 1], b' ' | b'\t')) {
            return Some(idx);
        }
    }
    None
}

fn lex_kv_value(text: &str, start: usize, end: usize, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut i = start;
    while i < end {
        let b = bytes[i];
        if b == b'#' {
            push(out, i, end, COLOR_COMMENT);
            return;
        }
        if b == b'"' || b == b'\'' {
            let q_end = scan_quoted(bytes, i, b, false).min(end);
            push(out, i, q_end, COLOR_STRING);
            i = q_end;
            continue;
        }
        if b.is_ascii_digit() || (b == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let n_end = scan_number(bytes, i).min(end);
            push(out, i, n_end, COLOR_NUMBER);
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
                push(out, w_start, i, COLOR_NUMBER);
            }
            continue;
        }
        i += text[i..end].chars().next().map_or(1, char::len_utf8);
    }
}

fn lex_markdown(text: &str, out: &mut Vec<ByteSpan>) {
    let bytes = text.as_bytes();
    let mut line_start = 0;
    let mut in_fence = false;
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
            in_fence = !in_fence;
            push(out, first, line_end, COLOR_COMMENT);
        } else if in_fence {
            push(out, line_start, line_end, COLOR_PROPERTY);
        } else if bytes[first..line_end].starts_with(b"#") {
            push(out, first, line_end, COLOR_TAG);
        } else if bytes[first..line_end].starts_with(b">") {
            push(out, first, line_end, COLOR_COMMENT);
        } else {
            // Inline `code`, **bold**, and [links](url)
            let mut i = line_start;
            while i < line_end {
                if bytes[i] == b'`' {
                    if let Some(rel) = memchr::memchr(b'`', &bytes[i + 1..line_end]) {
                        let end = i + 1 + rel + 1;
                        push(out, i, end, COLOR_PROPERTY);
                        i = end;
                        continue;
                    }
                }
                if bytes[i..line_end].starts_with(b"**") {
                    if let Some(rel) = memchr::memmem::find(&bytes[i + 2..line_end], b"**") {
                        let end = i + 2 + rel + 2;
                        push(out, i, end, COLOR_KEYWORD);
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
                                push(out, i, bracket_end, COLOR_TAG);
                                push(out, bracket_end, url_end, COLOR_STRING);
                                i = url_end;
                                continue;
                            }
                        }
                    }
                }
                i += text[i..line_end].chars().next().map_or(1, char::len_utf8);
            }
        }
        line_start = (line_end + 1).min(bytes.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
