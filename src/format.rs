//! Conservative, in-process document formatting and syntax validation.
//!
//! JSON is validated before its original tokens are laid out, preserving duplicate
//! keys and number spellings. CSS, JavaScript, TypeScript, Markdown and markup
//! use parsers; XML non-whitespace text nodes and `xml:space="preserve"` regions
//! are verified before accepting formatted output.
//! JSON output is capped at 32 MiB while it is being generated.

use crate::document::Language;
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    thread,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Indent {
    #[default]
    Spaces2,
    Spaces4,
    Tabs,
}

impl Indent {
    pub fn width(self) -> u8 {
        match self {
            Self::Spaces2 => 2,
            Self::Spaces4 => 4,
            Self::Tabs => 4,
        }
    }

    pub fn use_tabs(self) -> bool {
        matches!(self, Self::Tabs)
    }

    fn unit(self) -> &'static str {
        match self {
            Self::Spaces2 => "  ",
            Self::Spaces4 => "    ",
            Self::Tabs => "\t",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FormatOptions {
    pub indent: Indent,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub message: String,
}

impl Diagnostic {
    pub fn short_label(&self) -> String {
        match (self.line, self.column) {
            (Some(l), Some(c)) => format!("Error Ln {l}, Col {c}"),
            (Some(l), None) => format!("Error Ln {l}"),
            _ => "Syntax error".into(),
        }
    }

    pub fn detail(&self) -> String {
        match (self.line, self.column) {
            (Some(l), Some(c)) => format!("Line {l}, Col {c}: {}", self.message),
            (Some(l), None) => format!("Line {l}: {}", self.message),
            _ => self.message.clone(),
        }
    }
}

/// The parsers recurse on nested input, and overflowing a stack ends the process. 200 nested
/// arrays in JavaScript can use up the UI thread's 1 MiB. This is only reserved, not committed.
const PARSER_STACK_BYTES: usize = 64 * 1024 * 1024;

/// Text that makes everything guarded against panics panic.
#[cfg(test)]
pub const TEST_PANIC: &str = "lightpad-test-panic";

/// Runs `run` over `input`, giving `None` if it panics.
pub fn catch_panic<T>(input: &str, run: impl FnOnce(&str) -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(|| {
        #[cfg(test)]
        assert!(!input.contains(TEST_PANIC), "injected panic");
        run(input)
    }))
    .ok()
}

/// Runs a third-party parser over `input` so that a panic is an ordinary error and nesting in
/// realistic files cannot overflow the stack. Tens of thousands of levels still can.
fn isolated<T: Send>(input: &str, run: impl FnOnce(&str) -> T + Send) -> Result<T, String> {
    thread::scope(|scope| {
        thread::Builder::new()
            .stack_size(PARSER_STACK_BYTES)
            .spawn_scoped(scope, || catch_panic(input, run))
            .map_err(|e| e.to_string())?
            .join()
            .ok()
            .flatten()
            .ok_or_else(|| "The formatter failed on this document".into())
    })
}

#[cfg(test)]
fn format_document(language: Language, input: &str) -> Result<String, String> {
    format_document_for(language, None, input, FormatOptions::default())
}

pub fn format_document_for(
    language: Language,
    extension: Option<&str>,
    input: &str,
    options: FormatOptions,
) -> Result<String, String> {
    isolated(input, |input| {
        format_with_parser(language, extension, input, options)
    })
    .and_then(|result| result)
}

fn format_with_parser(
    language: Language,
    extension: Option<&str>,
    input: &str,
    options: FormatOptions,
) -> Result<String, String> {
    match language {
        Language::Json => format_json(input, options.indent),
        Language::Css => format_css(input, options.indent),
        Language::JavaScript | Language::TypeScript => {
            format_script(language, extension, input, options.indent)
        }
        Language::Plain => Ok(input.to_owned()),
        Language::Markdown => {
            let config = dprint_plugin_markdown::configuration::ConfigurationBuilder::new()
                .hard_break_kind(dprint_plugin_markdown::configuration::HardBreakKind::DoubleSpace)
                .code_block_skip_format(true)
                .code_block_preserve_indentation(true)
                .code_block_preserve_blank_lines(true)
                .build();
            let pool = dprint_plugin_markdown::ArenaPool::new();
            dprint_plugin_markdown::format_text(input, &config, &pool, |_, _, _| Ok(None))
                .map(|result| result.unwrap_or_else(|| input.to_owned()))
                .map_err(|e| e.to_string())
        }
        Language::Xml | Language::Html => {
            format_parsed_markup(input, language == Language::Xml, options.indent)
        }
        _ => Err("Formatting is not available for this language yet".into()),
    }
}

pub fn validate_document(
    language: Language,
    extension: Option<&str>,
    input: &str,
) -> Result<(), Diagnostic> {
    if input.trim().is_empty() {
        return Ok(());
    }
    isolated(input, |input| {
        validate_with_parser(language, extension, input)
    })
    .unwrap_or_else(|message| {
        Err(Diagnostic {
            line: None,
            column: None,
            message,
        })
    })
}

fn validate_with_parser(
    language: Language,
    extension: Option<&str>,
    input: &str,
) -> Result<(), Diagnostic> {
    match language {
        Language::Json => {
            serde_json::from_str::<serde::de::IgnoredAny>(input).map_err(|e| Diagnostic {
                line: Some(e.line()),
                column: Some(e.column()),
                message: strip_json_location(&e.to_string()),
            })?;
            Ok(())
        }
        Language::Xml => validate_xml(input),
        Language::Css => {
            format_css(input, Indent::Spaces2).map_err(|e| diagnostic_from_error(&e))?;
            Ok(())
        }
        Language::JavaScript | Language::TypeScript => {
            format_script(language, extension, input, Indent::Spaces2)
                .map_err(|e| diagnostic_from_error(&e))?;
            Ok(())
        }
        Language::Html => {
            let opts = markup_options(Indent::Spaces2);
            markup_fmt::format_text(input, markup_fmt::Language::Html, &opts, |code, _| {
                Ok(code.into())
            })
            .map_err(|e| diagnostic_from_error(&e.to_string()))?;
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_xml(input: &str) -> Result<(), Diagnostic> {
    let mut reader = quick_xml::Reader::from_str(input);
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Eof) => return Ok(()),
            Ok(quick_xml::events::Event::Start(e) | quick_xml::events::Event::Empty(e)) => {
                for attr in e.attributes() {
                    if let Err(err) = attr {
                        let pos = reader.error_position() as usize;
                        let (line, col) = byte_to_line_col(input, pos);
                        return Err(Diagnostic {
                            line: Some(line),
                            column: Some(col),
                            message: err.to_string(),
                        });
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                let pos = reader.error_position() as usize;
                let (line, col) = byte_to_line_col(input, pos);
                return Err(Diagnostic {
                    line: Some(line),
                    column: Some(col),
                    message: err.to_string(),
                });
            }
        }
    }
}

fn byte_to_line_col(input: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(input.len());
    let mut line = 1usize;
    let mut line_start = 0usize;
    for (idx, b) in input.as_bytes()[..clamped].iter().enumerate() {
        if *b == b'\n' {
            line += 1;
            line_start = idx + 1;
        }
    }
    let col = input[line_start..clamped].chars().count() + 1;
    (line, col)
}

fn strip_json_location(msg: &str) -> String {
    msg.split(" at line ")
        .next()
        .unwrap_or(msg)
        .trim()
        .to_owned()
}

fn diagnostic_from_error(raw: &str) -> Diagnostic {
    let first_line = raw.lines().next().unwrap_or(raw).trim();
    let (line, column) = extract_line_col(raw);
    Diagnostic {
        line,
        column,
        message: first_line.to_owned(),
    }
}

fn extract_line_col(text: &str) -> (Option<usize>, Option<usize>) {
    // Handles patterns like "Line 3, column 5", "at line 3 column 5", "3:5"
    let lower = text.to_ascii_lowercase();
    if let Some(pos) = lower.find("line ") {
        let rest = &lower[pos + 5..];
        let line: Option<usize> = rest
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .ok();
        let col = rest.find("col").and_then(|cpos| {
            let after = &rest[cpos..];
            after
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .ok()
        });
        if line.is_some() {
            return (line, col);
        }
    }
    // Look for "file.ts:line:col" or "(line:col)"
    for token in text.split_whitespace() {
        let cleaned =
            token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != ':' && c != '.');
        let parts: Vec<_> = cleaned.rsplit(':').collect();
        if parts.len() >= 2 {
            if let (Ok(c), Ok(l)) = (parts[0].parse::<usize>(), parts[1].parse::<usize>()) {
                if l > 0 {
                    return (Some(l), Some(c));
                }
            }
        }
    }
    (None, None)
}

fn format_css(input: &str, indent: Indent) -> Result<String, String> {
    let mut options = malva::config::FormatOptions::default();
    options.layout.indent_width = usize::from(indent.width());
    options.layout.use_tabs = indent.use_tabs();
    malva::format_text(input, malva::Syntax::Css, &options).map_err(|e| e.to_string())
}

fn format_script(
    language: Language,
    extension: Option<&str>,
    input: &str,
    indent: Indent,
) -> Result<String, String> {
    let config = dprint_plugin_typescript::configuration::ConfigurationBuilder::new()
        .indent_width(indent.width())
        .use_tabs(indent.use_tabs())
        .build();
    let ext = extension.map(str::to_ascii_lowercase);
    let path = match (language, ext.as_deref()) {
        (Language::TypeScript, Some("tsx")) => "file.tsx",
        (Language::TypeScript, Some("mts")) => "file.mts",
        (Language::TypeScript, Some("cts")) => "file.cts",
        (Language::TypeScript, _) => "file.ts",
        (Language::JavaScript, Some("jsx")) => "file.jsx",
        (Language::JavaScript, Some("mjs")) => "file.mjs",
        (Language::JavaScript, Some("cjs")) => "file.cjs",
        _ => "file.js",
    };
    let result =
        dprint_plugin_typescript::format_text(dprint_plugin_typescript::FormatTextOptions {
            path: std::path::Path::new(path),
            extension: None,
            text: input.into(),
            config: &config,
            external_formatter: None,
            arena_pool: None,
        })
        .map_err(|e| e.to_string())?;
    Ok(result.unwrap_or_else(|| input.to_owned()))
}

fn markup_options(indent: Indent) -> markup_fmt::config::FormatOptions {
    let mut options = markup_fmt::config::FormatOptions::default();
    options.layout.indent_width = usize::from(indent.width());
    options.layout.use_tabs = indent.use_tabs();
    options
}

fn xml_significant_text(input: &str) -> Result<Vec<String>, String> {
    let mut reader = quick_xml::Reader::from_str(input);
    let mut text = Vec::new();
    let mut preserve_stack: Vec<bool> = Vec::new();
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Eof) => return Ok(text),
            Ok(quick_xml::events::Event::Text(e)) if !preserve_stack.is_empty() => {
                let raw: &str = e.as_ref();
                let preserve = preserve_stack.last().copied().unwrap_or(false);
                if preserve || !raw.bytes().all(|b| b.is_ascii_whitespace()) {
                    text.push(raw.to_owned());
                }
            }
            Ok(quick_xml::events::Event::CData(e)) if !preserve_stack.is_empty() => {
                let raw: &str = e.as_ref();
                text.push(raw.to_owned());
            }
            Ok(quick_xml::events::Event::Start(e)) => {
                let mut preserve = preserve_stack.last().copied().unwrap_or(false);
                for attr in e.attributes() {
                    let attr = attr.map_err(|e| format!("Invalid XML: {e}"))?;
                    if attr.key.as_ref() == "xml:space" {
                        preserve = attr.value.as_ref() == "preserve";
                    }
                }
                preserve_stack.push(preserve);
            }
            Ok(quick_xml::events::Event::Empty(e)) => {
                for attr in e.attributes() {
                    attr.map_err(|e| format!("Invalid XML: {e}"))?;
                }
            }
            Ok(quick_xml::events::Event::End(_)) => {
                preserve_stack.pop();
            }
            Ok(_) => {}
            Err(e) => return Err(format!("Invalid XML: {e}")),
        }
    }
}

fn format_parsed_markup(input: &str, xml: bool, indent: Indent) -> Result<String, String> {
    let original_text = if xml {
        Some(xml_significant_text(input)?)
    } else {
        None
    };
    let language = if xml {
        markup_fmt::Language::Xml
    } else {
        markup_fmt::Language::Html
    };
    let options = markup_options(indent);
    let formatted = markup_fmt::format_text(input, language, &options, |code, _| Ok(code.into()))
        .map_err(|e| e.to_string())?;
    if let Some(original_text) = original_text {
        if xml_significant_text(&formatted)? != original_text {
            // Preserve significant XML text verbatim by falling back to tag-only cleanup.
            return format_xml_tags_only(input);
        }
    }
    Ok(formatted)
}

pub fn minify_json(input: &str) -> Result<String, String> {
    isolated(input, minify_json_tokens).and_then(|result| result)
}

fn minify_json_tokens(input: &str) -> Result<String, String> {
    serde_json::from_str::<serde::de::IgnoredAny>(input)
        .map_err(|e| format!("Invalid JSON: {e}"))?;
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'"' => {
                let start = i;
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => i += 2,
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
                output.push_str(&input[start..i]);
            }
            b'{' | b'}' | b'[' | b']' | b',' | b':' => {
                output.push(bytes[i] as char);
                i += 1;
            }
            _ => {
                let start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !b"{}[],:".contains(&bytes[i])
                {
                    i += 1;
                }
                output.push_str(&input[start..i]);
            }
        }
    }
    Ok(output)
}

fn format_json(input: &str, indent: Indent) -> Result<String, String> {
    // Validate without building a Value DOM; original tokens drive the output.
    serde_json::from_str::<serde::de::IgnoredAny>(input)
        .map_err(|e| format!("Invalid JSON: {e}"))?;
    let unit = indent.unit();
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len().min(JSON_OUTPUT_LIMIT));
    let mut i = 0;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'"' => {
                let start = i;
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => i += 2,
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
                json_append(&mut output, &input[start..i])?;
            }
            b'{' | b'[' => {
                let open = bytes[i];
                json_append(&mut output, if open == b'{' { "{" } else { "[" })?;
                i += 1;
                let next = bytes[i..]
                    .iter()
                    .position(|b| !b.is_ascii_whitespace())
                    .map(|n| bytes[i + n]);
                if next != Some(if open == b'{' { b'}' } else { b']' }) {
                    depth += 1;
                    newline_indent(&mut output, depth, unit)?;
                }
            }
            b'}' | b']' => {
                if !matches!(output.as_bytes().last(), Some(b'{' | b'[')) {
                    depth = depth.saturating_sub(1);
                    newline_indent(&mut output, depth, unit)?;
                }
                json_append(&mut output, if bytes[i] == b'}' { "}" } else { "]" })?;
                i += 1;
            }
            b',' => {
                json_append(&mut output, ",")?;
                i += 1;
                newline_indent(&mut output, depth, unit)?;
            }
            b':' => {
                json_append(&mut output, ": ")?;
                i += 1;
            }
            _ => {
                let start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !b"{}[],:".contains(&bytes[i])
                {
                    i += 1;
                }
                json_append(&mut output, &input[start..i])?;
            }
        }
    }
    Ok(output)
}

const JSON_OUTPUT_LIMIT: usize = 32 * 1024 * 1024;

fn json_append(output: &mut String, value: &str) -> Result<(), String> {
    if value.len() > JSON_OUTPUT_LIMIT.saturating_sub(output.len()) {
        return Err("Formatted JSON exceeds the 32 MiB output limit".into());
    }
    output.push_str(value);
    Ok(())
}

fn newline_indent(output: &mut String, depth: usize, unit: &str) -> Result<(), String> {
    if depth.saturating_mul(unit.len()).saturating_add(1)
        > JSON_OUTPUT_LIMIT.saturating_sub(output.len())
    {
        return Err("Formatted JSON exceeds the 32 MiB output limit".into());
    }
    output.push('\n');
    for _ in 0..depth {
        output.push_str(unit);
    }
    Ok(())
}

fn format_xml_tags_only(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    let mut result = String::with_capacity(input.len());
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<'
            && (input[i..].starts_with("<!--") || input[i..].starts_with("<![CDATA["))
        {
            let terminator = if input[i..].starts_with("<!--") {
                "-->"
            } else {
                "]]>"
            };
            let end = input[i..]
                .find(terminator)
                .ok_or("Unterminated markup declaration; formatting cancelled")?;
            i += end + terminator.len();
            continue;
        }
        if bytes[i] == b'<' && input[i..].starts_with("<!") {
            let end = input[i..]
                .find('>')
                .ok_or("Unterminated markup declaration; formatting cancelled")?;
            if input[i..i + end].contains(['[', '\'', '"']) {
                return Err(
                    "Complex markup declaration requires a full parser; formatting cancelled"
                        .into(),
                );
            }
            i += end + 1;
            continue;
        }
        if bytes[i] != b'<'
            || i + 1 == bytes.len()
            || !(bytes[i + 1].is_ascii_alphabetic()
                || matches!(bytes[i + 1], b'/' | b'?' | b'_' | b':'))
        {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        let mut quote = 0;
        while j < bytes.len() {
            let b = bytes[j];
            if quote != 0 {
                if b == quote {
                    quote = 0;
                }
            } else if b == b'\'' || b == b'"' {
                quote = b;
            } else if b == b'>' {
                break;
            }
            j += 1;
        }
        if j == bytes.len() {
            return Err("Unterminated markup tag; formatting cancelled".into());
        }
        let mut end = j;
        while end > i && matches!(bytes[end - 1], b' ' | b'\t' | b'\r' | b'\n') {
            end -= 1;
        }
        result.push_str(&input[last..end]);
        result.push('>');
        i = j + 1;
        last = i;
    }
    result.push_str(&input[last..]);
    Ok(result)
}

pub fn can_pretty_slice(language: Language) -> bool {
    matches!(
        language,
        Language::Xml | Language::Html | Language::Json | Language::Jsonc
    )
}

/// Tolerant, streaming pretty-printer for arbitrary mid-file slices in the read-only
/// large-file viewer. Never fails on truncated start/end tags or objects.
pub fn pretty_slice(language: Language, input: &str, indent: Indent) -> String {
    catch_panic(input, |input| match language {
        Language::Xml | Language::Html => pretty_markup_slice(input, indent.unit()),
        Language::Json | Language::Jsonc => pretty_json_slice(input, indent.unit()),
        _ => input.to_owned(),
    })
    .unwrap_or_else(|| input.to_owned())
}

fn push_indent(out: &mut String, depth: usize, unit: &str) {
    for _ in 0..depth.min(64) {
        out.push_str(unit);
    }
}

fn pretty_markup_slice(input: &str, unit: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len() + input.len() / 8);
    let mut depth = 0usize;
    let mut i = 0;
    let mut prev_was_open = false;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Find end of tag/comment/CDATA cleanly without failing on truncation
            let end = if input[i..].starts_with("<!--") {
                input[i..]
                    .find("-->")
                    .map(|p| i + p + 3)
                    .unwrap_or(bytes.len())
            } else if input[i..].starts_with("<![CDATA[") {
                input[i..]
                    .find("]]>")
                    .map(|p| i + p + 3)
                    .unwrap_or(bytes.len())
            } else {
                let mut j = i + 1;
                let mut quote = 0u8;
                while j < bytes.len() {
                    let b = bytes[j];
                    if quote != 0 {
                        if b == quote {
                            quote = 0;
                        }
                    } else if b == b'"' || b == b'\'' {
                        quote = b;
                    } else if b == b'>' {
                        j += 1;
                        break;
                    }
                    j += 1;
                }
                j
            };

            let tag = &input[i..end];
            let is_close = tag.starts_with("</");
            let is_decl = tag.starts_with("<?") || tag.starts_with("<!");
            let is_self_close = tag.ends_with("/>") || is_decl;

            if is_close {
                depth = depth.saturating_sub(1);
                if !prev_was_open && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                    push_indent(&mut out, depth, unit);
                }
                out.push_str(tag);
                prev_was_open = false;
            } else {
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                push_indent(&mut out, depth, unit);
                out.push_str(tag);
                if !is_self_close && tag.ends_with('>') {
                    depth += 1;
                    prev_was_open = true;
                } else {
                    prev_was_open = false;
                }
            }
            i = end;
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != b'<' {
                i += 1;
            }
            let text = input[start..i].trim();
            if !text.is_empty() {
                if !prev_was_open && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                    push_indent(&mut out, depth, unit);
                }
                out.push_str(text);
                // Keep `<tag>short text</tag>` inline if a closing tag follows immediately
                prev_was_open = prev_was_open && input[i..].starts_with("</");
            }
        }
    }
    out
}

fn pretty_json_slice(input: &str, unit: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len() + input.len() / 8);
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'"' => {
                let start = i;
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' if i + 1 < bytes.len() => i += 2,
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
                out.push_str(&input[start..i]);
            }
            b'{' | b'[' => {
                let open = bytes[i];
                out.push(open as char);
                i += 1;
                let next = bytes[i..]
                    .iter()
                    .position(|b| !b.is_ascii_whitespace())
                    .map(|n| bytes[i + n]);
                if next != Some(if open == b'{' { b'}' } else { b']' }) {
                    depth += 1;
                    out.push('\n');
                    push_indent(&mut out, depth, unit);
                }
            }
            b'}' | b']' => {
                if !matches!(out.as_bytes().last(), Some(b'{' | b'[')) {
                    depth = depth.saturating_sub(1);
                    out.push('\n');
                    push_indent(&mut out, depth, unit);
                }
                out.push(bytes[i] as char);
                i += 1;
            }
            b',' => {
                out.push(',');
                i += 1;
                out.push('\n');
                push_indent(&mut out, depth, unit);
            }
            b':' => {
                out.push_str(": ");
                i += 1;
            }
            _ => {
                let start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !b"{}[],:\"".contains(&bytes[i])
                {
                    i += 1;
                }
                out.push_str(&input[start..i]);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bl063_deep_nesting_does_not_overflow_the_stack() {
        let script = format!("x = {}1{};", "[".repeat(300), "]".repeat(300));
        assert!(format_document(Language::JavaScript, &script).is_ok());
        assert_eq!(
            validate_document(Language::JavaScript, None, &script),
            Ok(())
        );
        let markup = format!("{}x{}", "<d>".repeat(1000), "</d>".repeat(1000));
        assert!(format_document(Language::Xml, &markup).is_ok());
    }

    #[test]
    fn json_preserves_duplicate_keys_number_spellings_and_strings() {
        let input = r#"{"x":1e+02,"x":-0.00,"text":"a,\\\"b","empty":[]}"#;
        let actual = format_document(Language::Json, input).unwrap();
        assert_eq!(
            actual,
            "{\n  \"x\": 1e+02,\n  \"x\": -0.00,\n  \"text\": \"a,\\\\\\\"b\",\n  \"empty\": []\n}"
        );
        assert_eq!(format_document(Language::Json, &actual).unwrap(), actual);
        assert_eq!(minify_json(&actual).unwrap(), input);
    }

    #[test]
    fn json_honors_indent_options() {
        let input = r#"{"a":[1]}"#;
        let four = format_document_for(
            Language::Json,
            None,
            input,
            FormatOptions {
                indent: Indent::Spaces4,
            },
        )
        .unwrap();
        assert_eq!(four, "{\n    \"a\": [\n        1\n    ]\n}");
        let tabs = format_document_for(
            Language::Json,
            None,
            input,
            FormatOptions {
                indent: Indent::Tabs,
            },
        )
        .unwrap();
        assert_eq!(tabs, "{\n\t\"a\": [\n\t\t1\n\t]\n}");
    }

    #[test]
    fn json_rejects_invalid_input() {
        assert!(format_document(Language::Json, "{\"x\":}").is_err());
    }

    #[test]
    fn json_limits_expansion_before_building_an_unbounded_result() {
        let input = format!(
            "{}{}0{}",
            "[".repeat(30),
            "0,".repeat(550_000),
            "]".repeat(30)
        );
        assert!(
            format_document(Language::Json, &input)
                .unwrap_err()
                .contains("32 MiB")
        );
    }

    #[test]
    fn formats_script_jsx_tsx_and_css_with_parsers() {
        let js = format_document(Language::JavaScript, "const x=/a;b/;let y=1;").unwrap();
        assert!(js.contains("const x = /a;b/;"));
        let ts = format_document(Language::TypeScript, "const x:number=1;").unwrap();
        assert!(ts.contains("x: number = 1"));
        let tsx = format_document_for(
            Language::TypeScript,
            Some("tsx"),
            "export const App=()=><div className=\"a\">hi</div>;",
            FormatOptions::default(),
        )
        .unwrap();
        assert!(tsx.contains("<div className=\"a\">hi</div>"));
        let jsx = format_document_for(
            Language::JavaScript,
            Some("jsx"),
            "export const App=()=><span>hi</span>;",
            FormatOptions::default(),
        )
        .unwrap();
        assert!(jsx.contains("<span>hi</span>"));
        let css = format_document(Language::Css, "a{color:red;background:blue}").unwrap();
        assert!(css.contains("color: red;"));
        assert!(css.contains("background: blue"));
    }

    #[test]
    fn refuses_ambiguous_or_unbalanced_input() {
        assert!(format_document(Language::JavaScript, "const = ;").is_err());
        assert!(format_document(Language::Css, "a { color: red;").is_err());
        assert!(format_document(Language::Jsonc, "// comment\n{}").is_err());
    }

    #[test]
    fn markdown_preserves_fences_and_hard_breaks() {
        let input = "#   Heading\ntext  \nnext\n\n```md\n#   literal\n```\n";
        let output = format_document(Language::Markdown, input).unwrap();
        assert!(output.contains("# Heading"));
        assert!(output.contains("text  \n"));
        assert!(output.contains("#   literal"));
    }

    #[test]
    fn xml_indents_compact_elements_while_protecting_significant_text() {
        let compact = "<root><item a=\"1\">hello</item><item a=\"2\"/></root>";
        let indented = format_document(Language::Xml, compact).unwrap();
        assert!(
            indented.contains('\n'),
            "expected multi-line XML:\n{indented}"
        );
        assert_eq!(
            xml_significant_text(compact).unwrap(),
            xml_significant_text(&indented).unwrap()
        );

        let mixed = "<a x=\"a > b\" >x <b /> y</a>";
        let formatted = format_document(Language::Xml, mixed).unwrap();
        assert_eq!(
            xml_significant_text(mixed).unwrap(),
            xml_significant_text(&formatted).unwrap()
        );

        let preserved = "<pre xml:space=\"preserve\">  keep   spaces  </pre>";
        let formatted_pre = format_document(Language::Xml, preserved).unwrap();
        assert!(formatted_pre.contains("  keep   spaces  "));

        let html = format_document(Language::Html, "<div><span>hello</span></div>").unwrap();
        assert!(html.contains("<span>hello</span>"));
        assert!(format_document(Language::Xml, "<a><b></a>").is_err());
        assert!(
            format_document(Language::Html, "<script>let x = '<a >';</script>")
                .unwrap()
                .contains("let x = '<a >';")
        );
    }

    #[test]
    fn validates_syntax_and_reports_locations() {
        assert!(validate_document(Language::Json, None, r#"{ "hello": "world" }"#).is_ok());
        let err = validate_document(Language::Json, None, "{\n  \"a\": \n}").unwrap_err();
        assert_eq!(err.line, Some(3));

        assert!(validate_document(Language::Xml, None, "<root><a/></root>").is_ok());
        let xml_err =
            validate_document(Language::Xml, None, "<root>\n  <a></b>\n</root>").unwrap_err();
        assert!(xml_err.line.is_some());

        assert!(validate_document(Language::JavaScript, None, "const x = 1;").is_ok());
        assert!(validate_document(Language::JavaScript, None, "const = ;").is_err());

        assert!(validate_document(Language::Css, None, "body { color: red; }").is_ok());
        assert!(validate_document(Language::Css, None, "body { color: red;").is_err());
    }

    #[test]
    fn auto_detects_languages_from_content() {
        assert_eq!(
            Language::detect_content(r#"{ "hello": "world" }"#),
            Some(Language::Json)
        );
        assert_eq!(
            Language::detect_content(r#"{ "broken": }"#),
            Some(Language::Json)
        );
        assert_eq!(
            Language::detect_content("<!DOCTYPE html><html><body>hi</body></html>"),
            Some(Language::Html)
        );
        assert_eq!(
            Language::detect_content("<root><item/></root>"),
            Some(Language::Xml)
        );
        assert_eq!(
            Language::detect_content("body { color: red; }"),
            Some(Language::Css)
        );
        assert_eq!(
            Language::detect_content("export const x: number = 1;"),
            Some(Language::TypeScript)
        );
        assert_eq!(
            Language::detect_content("const x = () => console.log(1);"),
            Some(Language::JavaScript)
        );
        assert_eq!(
            Language::detect_content("SELECT id FROM users WHERE active = 1;"),
            Some(Language::Sql)
        );
        assert_eq!(
            Language::detect_content("# Heading\nSome text"),
            Some(Language::Markdown)
        );
        assert_eq!(Language::detect_content("just a normal sentence"), None);
    }

    #[test]
    fn pretty_slice_handles_truncated_xml_and_json_slices() {
        let xml_slice = "d>foo</item><item><g:id>123</g:id><title>Test</title></item><item><trun";
        let out = pretty_slice(Language::Xml, xml_slice, Indent::Spaces2);
        assert!(out.contains("<g:id>123</g:id>"));
        assert!(out.contains("<title>Test</title>"));
        assert!(out.lines().count() >= 5);

        let json_slice = r#""a":1,"b":{"c":2},"d":[3,4"#;
        let out_json = pretty_slice(Language::Json, json_slice, Indent::Spaces2);
        assert!(out_json.contains("\"a\": 1,"));
        assert!(out_json.contains("\"c\": 2"));
    }
}
