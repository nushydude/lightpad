//! Conservative, in-process document formatting.
//!
//! JSON is validated before its original tokens are laid out, preserving duplicate
//! keys and number spellings. CSS, JavaScript, TypeScript, Markdown and markup
//! use parsers; XML text nodes are checked before accepting formatted output.
//! JSON output is capped at 32 MiB while it is being generated.
//! unsupported languages return an error instead of changing significant text.

use crate::document::Language;

pub fn format_document(language: Language, input: &str) -> Result<String, String> {
    match language {
        Language::Json => format_json(input),
        Language::Css => malva::format_text(input, malva::Syntax::Css, &Default::default())
            .map_err(|e| e.to_string()),
        Language::JavaScript | Language::TypeScript => format_script(language, input),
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
        Language::Xml | Language::Html => format_parsed_markup(input, language == Language::Xml),
        _ => Err("Formatting is not available for this language yet".into()),
    }
}

fn format_script(language: Language, input: &str) -> Result<String, String> {
    let config = dprint_plugin_typescript::configuration::ConfigurationBuilder::new().build();
    let path = if language == Language::TypeScript {
        "file.ts"
    } else {
        "file.js"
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

fn xml_text(input: &str) -> Result<Vec<String>, String> {
    let mut reader = quick_xml::Reader::from_str(input);
    let mut text = Vec::new();
    let mut depth = 0usize;
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Eof) => return Ok(text),
            Ok(quick_xml::events::Event::Text(e)) if depth > 0 => text.push(e.as_ref().to_owned()),
            Ok(quick_xml::events::Event::CData(e)) if depth > 0 => text.push(e.as_ref().to_owned()),
            Ok(quick_xml::events::Event::Start(e)) => {
                for attr in e.attributes() {
                    attr.map_err(|e| format!("Invalid XML: {e}"))?;
                }
                depth += 1;
            }
            Ok(quick_xml::events::Event::Empty(e)) => {
                for attr in e.attributes() {
                    attr.map_err(|e| format!("Invalid XML: {e}"))?;
                }
            }
            Ok(quick_xml::events::Event::End(_)) => depth = depth.saturating_sub(1),
            Ok(_) => {}
            Err(e) => return Err(format!("Invalid XML: {e}")),
        }
    }
}

fn format_parsed_markup(input: &str, xml: bool) -> Result<String, String> {
    let original_text = if xml { Some(xml_text(input)?) } else { None };
    let language = if xml {
        markup_fmt::Language::Xml
    } else {
        markup_fmt::Language::Html
    };
    let formatted = markup_fmt::format_text(input, language, &Default::default(), |code, _| {
        Ok(code.into())
    })
    .map_err(|e| e.to_string())?;
    if let Some(original_text) = original_text {
        if xml_text(&formatted)? != original_text {
            // XML whitespace is data. The fallback only changes tag spacing.
            return format_markup(input, true);
        }
    }
    Ok(formatted)
}

fn format_json(input: &str) -> Result<String, String> {
    // Value is used solely for validation, never as the source of output.
    serde_json::from_str::<serde_json::Value>(input).map_err(|e| format!("Invalid JSON: {e}"))?;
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
                    newline_indent(&mut output, depth)?;
                }
            }
            b'}' | b']' => {
                if !matches!(output.as_bytes().last(), Some(b'{' | b'[')) {
                    depth = depth.saturating_sub(1);
                    newline_indent(&mut output, depth)?;
                }
                json_append(&mut output, if bytes[i] == b'}' { "}" } else { "]" })?;
                i += 1;
            }
            b',' => {
                json_append(&mut output, ",")?;
                i += 1;
                newline_indent(&mut output, depth)?;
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

fn newline_indent(output: &mut String, depth: usize) -> Result<(), String> {
    if depth.saturating_mul(2).saturating_add(1) > JSON_OUTPUT_LIMIT.saturating_sub(output.len()) {
        return Err("Formatted JSON exceeds the 32 MiB output limit".into());
    }
    output.push('\n');
    for _ in 0..depth {
        output.push_str("  ");
    }
    Ok(())
}

fn format_markup(input: &str, xml: bool) -> Result<String, String> {
    if xml {
        let mut reader = quick_xml::Reader::from_str(input);
        loop {
            match reader.read_event() {
                Ok(quick_xml::events::Event::Eof) => break,
                Ok(quick_xml::events::Event::Start(e) | quick_xml::events::Event::Empty(e)) => {
                    for attribute in e.attributes() {
                        attribute.map_err(|e| format!("Invalid XML: {e}"))?;
                    }
                }
                Ok(_) => {}
                Err(e) => return Err(format!("Invalid XML: {e}")),
            }
        }
    } else {
        let lower = input.to_ascii_lowercase();
        if [
            "<script",
            "<style",
            "<textarea",
            "<title",
            "<xmp",
            "<iframe",
            "<noembed",
            "<noframes",
            "<plaintext",
        ]
        .iter()
        .any(|tag| lower.contains(tag))
        {
            return Err(
                "HTML raw-text elements require a full parser; formatting cancelled".into(),
            );
        }
    }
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
            || !(bytes[i + 1].is_ascii_alphabetic() || matches!(bytes[i + 1], b'/' | b'?'))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_preserves_duplicate_keys_number_spellings_and_strings() {
        let input = r#"{"x":1e+02,"x":-0.00,"text":"a,\\\"b","empty":[]}"#;
        let actual = format_document(Language::Json, input).unwrap();
        assert_eq!(
            actual,
            "{\n  \"x\": 1e+02,\n  \"x\": -0.00,\n  \"text\": \"a,\\\\\\\"b\",\n  \"empty\": []\n}"
        );
        assert_eq!(format_document(Language::Json, &actual).unwrap(), actual);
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
    fn formats_script_and_css_with_parsers() {
        let js = format_document(Language::JavaScript, "const x=/a;b/;let y=1;").unwrap();
        assert!(js.contains("const x = /a;b/;"));
        let ts = format_document(Language::TypeScript, "const x:number=1;").unwrap();
        assert!(ts.contains("x: number = 1"));
        let css = format_document(Language::Css, "a{color:red;background:blue}").unwrap();
        assert!(css.contains("color: red;"));
        assert!(css.contains("background: blue"));
    }

    #[test]
    fn refuses_ambiguous_or_unbalanced_input() {
        assert!(format_document(Language::JavaScript, "const = ;").is_err());
        assert!(format_document(Language::Css, "a { color: red;").is_err());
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
    fn markup_only_changes_tag_spacing() {
        let compact = "<root a = \"1\"></root>";
        let readable = format_document(Language::Xml, compact).unwrap();
        assert_ne!(readable, compact);
        let xml = "<a x=\"a > b\" >x <b /> y</a>";
        let formatted = format_document(Language::Xml, xml).unwrap();
        assert_eq!(xml_text(xml).unwrap(), xml_text(&formatted).unwrap());
        let html = format_document(Language::Html, "<div><span>hello</span></div>").unwrap();
        assert!(html.contains("<span>hello</span>"));
        assert!(format_document(Language::Xml, "<a><b></a>").is_err());
        assert!(
            format_document(Language::Html, "<script>let x = '<a >';</script>")
                .unwrap()
                .contains("let x = '<a >';")
        );
    }
}
