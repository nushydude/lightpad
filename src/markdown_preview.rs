//! Markdown → styled plain text for the side-by-side preview.
//!
//! The preview is a read-only RichEdit control, so instead of HTML this module produces the
//! visible text (paragraphs separated by `\r`, exactly like RichEdit stores them) plus character
//! runs, paragraph layout, clickable links and scroll anchors, all in UTF-16 offsets. `editor.rs`
//! turns those into CHARFORMAT2/PARAFORMAT2 calls; keeping this part pure makes it testable.

use pulldown_cmark::{Alignment, Event, Options, Parser, Tag, TagEnd};

/// Larger documents show a notice instead of re-rendering on every keystroke.
pub const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    /// Inline code or code block: monospace on a tinted background.
    pub code: bool,
    /// Monospace without a background (tables).
    pub mono: bool,
    pub link: bool,
    pub muted: bool,
    /// Heading level 1–6, or 0 for body text.
    pub heading: u8,
}

/// A run of characters sharing one style; offsets are UTF-16 units into `Rendered::text`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub end: u32,
    pub style: Style,
}

/// Paragraph layout in twips (1/1440 inch).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    /// Indent of the first line.
    pub indent: i32,
    /// Indent of wrapped lines relative to the first line (hanging indent for bullets).
    pub offset: i32,
    pub space_before: i32,
    pub space_after: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub start: u32,
    pub end: u32,
    pub layout: Layout,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub start: u32,
    pub end: u32,
    pub url: String,
}

/// Maps a source offset to the preview offset where the block rendered from it starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub source: u32,
    pub preview: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rendered {
    pub text: String,
    pub spans: Vec<Span>,
    pub blocks: Vec<Block>,
    pub links: Vec<Link>,
    pub anchors: Vec<Anchor>,
}

impl Rendered {
    pub fn link_at(&self, offset: u32) -> Option<&str> {
        self.links
            .iter()
            .find(|link| link.start <= offset && offset < link.end)
            .map(|link| link.url.as_str())
    }

    /// A single muted line, used for empty or oversized documents.
    pub fn notice(message: &str) -> Self {
        let mut writer = Writer::default();
        writer.begin_block(Layout::default(), 0);
        writer.push(
            message,
            Style {
                italic: true,
                muted: true,
                ..Style::default()
            },
        );
        writer.finish(0)
    }
}

const LIST_INDENT: i32 = 400;
const QUOTE_INDENT: i32 = 360;
const BULLET_GAP: i32 = 300;
const CR: char = '\r';
const LINE_BREAK: char = '\u{000B}';

struct Utf16Index<'a> {
    source: &'a str,
    byte: usize,
    unit: u32,
}

impl Utf16Index<'_> {
    fn at(&mut self, byte: usize) -> u32 {
        let mut byte = byte.min(self.source.len());
        while !self.source.is_char_boundary(byte) {
            byte -= 1;
        }
        if byte < self.byte {
            self.byte = 0;
            self.unit = 0;
        }
        self.unit += self.source[self.byte..byte].encode_utf16().count() as u32;
        self.byte = byte;
        self.unit
    }
}

#[derive(Default)]
struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<String>>,
    header_rows: usize,
    row: Vec<String>,
    cell: String,
    source: u32,
}

#[derive(Default)]
struct CodeBlock {
    text: String,
    source: Option<u32>,
    start: u32,
}

#[derive(Default)]
struct Writer {
    text: String,
    pos: u32,
    spans: Vec<Span>,
    blocks: Vec<Block>,
    links: Vec<Link>,
    anchors: Vec<Anchor>,
    open: Option<(u32, Layout)>,
    bold: u32,
    italic: u32,
    strike: u32,
    link_stack: Vec<(u32, String)>,
    heading: u8,
    quote_depth: i32,
    lists: Vec<Option<u64>>,
    item_fresh: bool,
    code: Option<CodeBlock>,
    table: Option<Table>,
}

impl Writer {
    fn style(&self) -> Style {
        Style {
            bold: self.bold > 0 || self.heading > 0,
            italic: self.italic > 0,
            strike: self.strike > 0,
            link: !self.link_stack.is_empty(),
            heading: self.heading,
            muted: self.quote_depth > 0 && self.link_stack.is_empty(),
            ..Style::default()
        }
    }

    fn push(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            return;
        }
        let start = self.pos;
        self.text.push_str(text);
        self.pos += text.encode_utf16().count() as u32;
        match self.spans.last_mut() {
            Some(last) if last.end == start && last.style == style => last.end = self.pos,
            _ => self.spans.push(Span {
                start,
                end: self.pos,
                style,
            }),
        }
    }

    fn anchor(&mut self, source: u32) {
        let preview = self.pos;
        let monotonic = self
            .anchors
            .last()
            .is_none_or(|last| source > last.source && preview >= last.preview);
        if monotonic {
            self.anchors.push(Anchor { source, preview });
        }
    }

    fn end_block(&mut self) {
        if let Some((start, layout)) = self.open.take() {
            self.blocks.push(Block {
                start,
                end: self.pos,
                layout,
            });
        }
    }

    fn begin_block(&mut self, layout: Layout, source: u32) {
        self.end_block();
        if !self.text.is_empty() {
            self.text.push(CR);
            self.pos += 1;
        }
        self.anchor(source);
        self.open = Some((self.pos, layout));
        if self.quote_depth > 0 {
            let bars = "┃ ".repeat(self.quote_depth as usize);
            self.push(
                &bars,
                Style {
                    muted: true,
                    ..Style::default()
                },
            );
        }
    }

    fn base_indent(&self) -> i32 {
        self.quote_depth * QUOTE_INDENT + self.lists.len() as i32 * LIST_INDENT
    }

    fn paragraph_layout(&self) -> Layout {
        let in_list = !self.lists.is_empty();
        Layout {
            indent: if in_list {
                self.base_indent() - LIST_INDENT + 160 + BULLET_GAP
            } else {
                self.base_indent()
            },
            offset: 0,
            space_before: 0,
            space_after: if in_list { 60 } else { 140 },
        }
    }

    fn start_tag(&mut self, tag: Tag<'_>, source: u32) {
        if let Some(table) = self.table.as_mut() {
            match tag {
                Tag::TableHead | Tag::TableRow => table.row.clear(),
                Tag::TableCell => table.cell.clear(),
                _ => {}
            }
            return;
        }
        match tag {
            Tag::Paragraph => {
                if std::mem::take(&mut self.item_fresh) {
                    return;
                }
                let layout = self.paragraph_layout();
                self.begin_block(layout, source);
            }
            Tag::Heading { level, .. } => {
                self.item_fresh = false;
                let level = level as u8;
                self.heading = level;
                let layout = Layout {
                    indent: self.base_indent(),
                    space_before: if self.text.is_empty() {
                        0
                    } else if level <= 2 {
                        320
                    } else {
                        240
                    },
                    space_after: 120,
                    ..Layout::default()
                };
                self.begin_block(layout, source);
            }
            Tag::BlockQuote(_) => {
                self.item_fresh = false;
                self.quote_depth += 1;
            }
            Tag::CodeBlock(_) => {
                self.item_fresh = false;
                self.code = Some(CodeBlock {
                    start: source,
                    ..CodeBlock::default()
                });
            }
            Tag::MetadataBlock(_) => {
                self.code = Some(CodeBlock {
                    start: source,
                    ..CodeBlock::default()
                });
            }
            Tag::HtmlBlock => {
                self.item_fresh = false;
                let layout = self.paragraph_layout();
                self.begin_block(layout, source);
            }
            Tag::List(first) => {
                self.item_fresh = false;
                self.lists.push(first);
            }
            Tag::Item => {
                let depth = self.lists.len().max(1);
                let layout = Layout {
                    indent: self.base_indent() - LIST_INDENT + 160,
                    offset: BULLET_GAP,
                    space_before: 0,
                    space_after: 60,
                };
                self.begin_block(layout, source);
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        let marker = format!("{number}.\t");
                        *number += 1;
                        marker
                    }
                    _ => format!("{}\t", ["•", "◦", "▪"][(depth - 1) % 3]),
                };
                let style = Style {
                    muted: true,
                    ..self.style()
                };
                self.push(&marker, style);
                self.item_fresh = true;
            }
            Tag::Table(aligns) => {
                self.item_fresh = false;
                self.table = Some(Table {
                    aligns,
                    source,
                    ..Table::default()
                });
            }
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } => self.link_stack.push((self.pos, dest_url.into_string())),
            Tag::Image { dest_url, .. } => {
                self.link_stack.push((self.pos, dest_url.into_string()));
                let style = self.style();
                self.push("🖼 ", style);
            }
            _ => {}
        }
    }

    fn end_tag(&mut self, tag: TagEnd) {
        if self.table.is_some() {
            self.end_table_tag(tag);
            return;
        }
        match tag {
            TagEnd::Paragraph | TagEnd::HtmlBlock => self.end_block(),
            TagEnd::Heading(_) => {
                self.end_block();
                self.heading = 0;
            }
            TagEnd::BlockQuote(_) => {
                self.end_block();
                self.quote_depth = (self.quote_depth - 1).max(0);
            }
            TagEnd::CodeBlock | TagEnd::MetadataBlock(_) => self.flush_code(),
            TagEnd::List(_) => {
                self.end_block();
                self.lists.pop();
                if self.lists.is_empty() {
                    if let Some(last) = self.blocks.last_mut() {
                        last.layout.space_after = last.layout.space_after.max(140);
                    }
                }
            }
            TagEnd::Item => {
                self.end_block();
                self.item_fresh = false;
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link | TagEnd::Image => {
                if let Some((start, url)) = self.link_stack.pop() {
                    if self.pos > start && !url.is_empty() {
                        self.links.push(Link {
                            start,
                            end: self.pos,
                            url,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    fn end_table_tag(&mut self, tag: TagEnd) {
        let Some(table) = self.table.as_mut() else {
            return;
        };
        match tag {
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut table.cell);
                table.row.push(cell.trim().to_owned());
            }
            TagEnd::TableHead => {
                let row = std::mem::take(&mut table.row);
                table.rows.push(row);
                table.header_rows = table.rows.len();
            }
            TagEnd::TableRow => {
                let row = std::mem::take(&mut table.row);
                table.rows.push(row);
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.flush_table(table);
                }
            }
            _ => {}
        }
    }

    fn text(&mut self, text: &str, source: u32) {
        if let Some(table) = self.table.as_mut() {
            table.cell.push_str(text);
            return;
        }
        if let Some(code) = self.code.as_mut() {
            code.source.get_or_insert(source);
            code.text.push_str(text);
            return;
        }
        self.item_fresh = false;
        if self.open.is_none() {
            let layout = self.paragraph_layout();
            self.begin_block(layout, source);
        }
        let style = self.style();
        self.push(&text.replace(['\r', '\n'], " "), style);
    }

    fn inline_code(&mut self, code: &str, source: u32) {
        if let Some(table) = self.table.as_mut() {
            table.cell.push_str(code);
            return;
        }
        self.item_fresh = false;
        if self.open.is_none() {
            let layout = self.paragraph_layout();
            self.begin_block(layout, source);
        }
        let style = Style {
            code: true,
            ..self.style()
        };
        self.push(&format!("\u{00A0}{code}\u{00A0}"), style);
    }

    fn line_break(&mut self) {
        if self.table.is_none() && self.code.is_none() {
            let style = self.style();
            self.push(&LINE_BREAK.to_string(), style);
        }
    }

    fn html(&mut self, html: &str, inline: bool, source: u32) {
        if inline {
            let tag = html.trim().to_ascii_lowercase();
            if tag.starts_with("<br") {
                self.line_break();
            }
            return;
        }
        if self.open.is_none() {
            let layout = self.paragraph_layout();
            self.begin_block(layout, source);
        }
        let body = html
            .trim_end_matches(['\r', '\n'])
            .replace('\n', &LINE_BREAK.to_string());
        if !body.is_empty() {
            if self.pos > self.open.map_or(0, |(start, _)| start) {
                self.push(&LINE_BREAK.to_string(), Style::default());
            }
            self.push(
                &body,
                Style {
                    mono: true,
                    muted: true,
                    ..Style::default()
                },
            );
        }
    }

    fn flush_code(&mut self) {
        let Some(code) = self.code.take() else {
            return;
        };
        let body = code.text.replace('\t', "    ");
        let body = body.trim_end_matches(['\r', '\n']);
        let lines: Vec<&str> = body.split('\n').collect();
        let width = lines
            .iter()
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0)
            .clamp(24, 160);
        let indent = self.base_indent() + 120;
        let content_source = code.source.unwrap_or(code.start);
        let mut line_offset = 0u32;
        let count = lines.len();
        for (index, line) in lines.iter().enumerate() {
            let layout = Layout {
                indent,
                offset: 0,
                space_before: if index == 0 { 60 } else { 0 },
                space_after: if index + 1 == count { 160 } else { 0 },
            };
            let source = if index == 0 {
                code.start
            } else {
                content_source + line_offset
            };
            self.begin_block(layout, source);
            let pad = width.saturating_sub(line.chars().count());
            let padded = format!(" {line}{} ", " ".repeat(pad));
            self.push(
                &padded,
                Style {
                    code: true,
                    ..Style::default()
                },
            );
            line_offset += line.encode_utf16().count() as u32 + 1;
        }
        self.end_block();
    }

    fn flush_table(&mut self, table: Table) {
        let columns = table.rows.iter().map(Vec::len).max().unwrap_or(0);
        if columns == 0 {
            return;
        }
        let mut widths = vec![1usize; columns];
        for row in &table.rows {
            for (index, cell) in row.iter().enumerate() {
                widths[index] = widths[index].max(cell.chars().count());
            }
        }
        let rule = |left: &str, mid: &str, right: &str| {
            let inner: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
            format!("{left}{}{right}", inner.join(mid))
        };
        let border = Style {
            mono: true,
            muted: true,
            ..Style::default()
        };
        let indent = self.base_indent();
        let row_layout = |last: bool| Layout {
            indent,
            offset: 0,
            space_before: 0,
            space_after: if last { 160 } else { 0 },
        };
        self.begin_block(row_layout(false), table.source);
        self.push(&rule("┌", "┬", "┐"), border);
        for (row_index, row) in table.rows.iter().enumerate() {
            self.begin_block(row_layout(false), table.source);
            let header = row_index < table.header_rows;
            for (index, width) in widths.iter().enumerate() {
                self.push(if index == 0 { "│ " } else { " │ " }, border);
                let cell = row.get(index).map_or("", String::as_str);
                let pad = width.saturating_sub(cell.chars().count());
                let (left, right) = match table.aligns.get(index) {
                    Some(Alignment::Right) => (pad, 0),
                    Some(Alignment::Center) => (pad / 2, pad - pad / 2),
                    _ => (0, pad),
                };
                let content = format!("{}{cell}{}", " ".repeat(left), " ".repeat(right));
                self.push(
                    &content,
                    Style {
                        mono: true,
                        bold: header,
                        ..Style::default()
                    },
                );
            }
            self.push(" │", border);
            if header && row_index + 1 == table.header_rows {
                self.begin_block(row_layout(false), table.source);
                self.push(&rule("├", "┼", "┤"), border);
            }
        }
        self.begin_block(row_layout(true), table.source);
        self.push(&rule("└", "┴", "┘"), border);
        self.end_block();
    }

    fn finish(mut self, source_len: u32) -> Rendered {
        self.flush_code();
        if let Some(table) = self.table.take() {
            self.flush_table(table);
        }
        self.end_block();
        let preview_len = self.pos;
        if self
            .anchors
            .last()
            .is_none_or(|last| source_len > last.source && preview_len >= last.preview)
        {
            self.anchors.push(Anchor {
                source: source_len,
                preview: preview_len,
            });
        }
        Rendered {
            text: self.text,
            spans: self.spans,
            blocks: self.blocks,
            links: self.links,
            anchors: self.anchors,
        }
    }
}

/// Renders `source` (line breaks as `\n`, one UTF-16 unit each, like RichEdit's buffer).
pub fn render(source: &str) -> Rendered {
    if source.trim().is_empty() {
        return Rendered::notice("Nothing to preview yet — start typing Markdown on the left.");
    }
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut index = Utf16Index {
        source,
        byte: 0,
        unit: 0,
    };
    let mut writer = Writer::default();
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        let at = index.at(range.start);
        match event {
            Event::Start(tag) => writer.start_tag(tag, at),
            Event::End(tag) => writer.end_tag(tag),
            Event::Text(text) => writer.text(&text, at),
            Event::Code(code) => writer.inline_code(&code, at),
            Event::InlineMath(math) | Event::DisplayMath(math) => writer.inline_code(&math, at),
            Event::Html(html) => writer.html(&html, false, at),
            Event::InlineHtml(html) => writer.html(&html, true, at),
            Event::SoftBreak => {
                if let Some(table) = writer.table.as_mut() {
                    table.cell.push(' ');
                } else if writer.code.is_none() {
                    let style = writer.style();
                    writer.push(" ", style);
                }
            }
            Event::HardBreak => writer.line_break(),
            Event::Rule => {
                let layout = Layout {
                    indent: writer.base_indent(),
                    space_before: 60,
                    space_after: 160,
                    ..Layout::default()
                };
                writer.begin_block(layout, at);
                writer.push(
                    &"─".repeat(48),
                    Style {
                        muted: true,
                        ..Style::default()
                    },
                );
                writer.end_block();
            }
            Event::TaskListMarker(checked) => {
                writer.item_fresh = false;
                let style = writer.style();
                writer.push(if checked { "☑ " } else { "☐ " }, style);
            }
            Event::FootnoteReference(name) => {
                let style = writer.style();
                writer.push(&format!("[^{name}]"), style);
            }
        }
    }
    let source_len = index.at(source.len());
    writer.finish(source_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice(rendered: &Rendered, span: &Span) -> String {
        let units: Vec<u16> = rendered.text.encode_utf16().collect();
        String::from_utf16_lossy(&units[span.start as usize..span.end as usize])
    }

    fn styled(rendered: &Rendered, pick: impl Fn(&Style) -> bool) -> Vec<String> {
        rendered
            .spans
            .iter()
            .filter(|span| pick(&span.style))
            .map(|span| slice(rendered, span))
            .collect()
    }

    #[test]
    fn renders_headings_emphasis_and_paragraphs() {
        let out = render("# Title\n\nSome **bold** and *it* ~~gone~~ text\nwrapped.\n");
        assert_eq!(out.text, "Title\rSome bold and it gone text wrapped.");
        assert_eq!(styled(&out, |s| s.heading == 1), vec!["Title"]);
        assert!(styled(&out, |s| s.bold && s.heading == 0).contains(&"bold".to_owned()));
        assert_eq!(styled(&out, |s| s.italic), vec!["it"]);
        assert_eq!(styled(&out, |s| s.strike), vec!["gone"]);
        assert_eq!(out.blocks.len(), 2);
    }

    #[test]
    fn renders_lists_tasks_and_nesting() {
        let out = render("- one\n- [x] done\n  1. inner\n  2. next\n");
        assert_eq!(out.text, "•\tone\r•\t☑ done\r1.\tinner\r2.\tnext");
        let inner = out
            .blocks
            .iter()
            .find(|b| b.start == 15)
            .expect("nested item");
        assert!(inner.layout.indent > out.blocks[0].layout.indent);
        assert_eq!(out.blocks[0].layout.offset, BULLET_GAP);
    }

    #[test]
    fn records_links_inline_code_and_images() {
        let out = render("See [docs](https://example.com) and `x+1` ![logo](img.png)\n");
        assert_eq!(out.text, "See docs and \u{a0}x+1\u{a0} 🖼 logo");
        assert_eq!(out.link_at(5), Some("https://example.com"));
        assert_eq!(out.link_at(1), None);
        assert_eq!(styled(&out, |s| s.code), vec!["\u{a0}x+1\u{a0}"]);
        assert_eq!(out.links.last().map(|l| l.url.as_str()), Some("img.png"));
    }

    #[test]
    fn pads_code_blocks_into_a_box_and_maps_line_anchors() {
        let source = "Intro\n\n```rust\nfn a() {}\nlet longer_line = 1;\n```\n";
        let out = render(source);
        assert_eq!(styled(&out, |s| s.code).len(), 2);
        let lines: Vec<&str> = out.text.split('\r').skip(1).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].chars().count(), lines[1].chars().count());
        assert!(lines[0].starts_with(" fn a() {}"));
        let second_line_source = source.find("let longer").unwrap() as u32;
        assert!(out.anchors.iter().any(|a| a.source == second_line_source));
    }

    #[test]
    fn renders_tables_as_aligned_grids() {
        let out = render("| a | bb |\n|---|---:|\n| ccc | d |\n");
        let rows: Vec<&str> = out.text.split('\r').collect();
        assert_eq!(rows[0], "┌─────┬────┐");
        assert_eq!(rows[1], "│ a   │ bb │");
        assert_eq!(rows[2], "├─────┼────┤");
        assert_eq!(rows[3], "│ ccc │  d │");
        assert_eq!(rows[4], "└─────┴────┘");
        assert!(styled(&out, |s| s.bold).iter().any(|t| t.contains('a')));
    }

    #[test]
    fn quotes_rules_and_breaks() {
        let out = render("> quoted  \n> line\n\n---\n\nend\n");
        assert!(out.text.starts_with("┃ quoted\u{b}line\r"));
        assert!(out.text.contains(&"─".repeat(48)));
        assert!(out.text.ends_with("end"));
        assert!(
            styled(&out, |s| s.muted)
                .iter()
                .any(|t| t.contains("quoted"))
        );
    }

    #[test]
    fn anchors_are_monotonic_and_cover_the_document() {
        let source = "# A\n\npara\n\n## B\n\n- x\n- y\n";
        let out = render(source);
        assert_eq!(
            out.anchors.first(),
            Some(&Anchor {
                source: 0,
                preview: 0
            })
        );
        assert_eq!(
            out.anchors.last().map(|a| a.source),
            Some(source.encode_utf16().count() as u32)
        );
        assert!(
            out.anchors
                .windows(2)
                .all(|w| w[0].source < w[1].source && w[0].preview <= w[1].preview)
        );
    }

    #[test]
    fn empty_documents_show_a_notice() {
        let out = render("  \n");
        assert!(out.text.starts_with("Nothing to preview"));
        assert!(out.spans[0].style.italic);
    }
}
