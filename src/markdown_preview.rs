//! Markdown → RTF document for the side-by-side RichEdit preview.
//!
//! Generating RTF directly (streamed via `EM_STREAMIN` with `SF_RTF`) lets `RICHEDIT50W` render
//! native tables, shaded code/quote cards, horizontal borders, and automatic Unicode/emoji font
//! fallback without overriding `IMF_AUTOFONT` via post-insertion `CFM_FACE` calls. Every emitted
//! construct advances an exact UTF-16 character position (`cp`) matching RichEdit's internal buffer
//! so `EN_LINK` ranges, scroll anchors, and `#heading` targets stay exact.

use std::collections::HashMap;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use crate::format::catch_panic;

/// Larger documents show a notice instead of re-rendering on every keystroke.
pub const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

const CR_CP: u32 = 1;
const ROW_START_CP: u32 = 2;
const CELL_END_CP: u32 = 1;
const ROW_END_CP: u32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderOptions {
    pub dark: bool,
    /// Available content width in twips (1/1440 inch) for tables, rules, and cards.
    pub content_twips: i32,
    /// Base body font size in half-points (RTF `\fsN`; default `22` = 11 pt).
    pub base_half_pts: i32,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            dark: false,
            content_twips: 8600,
            base_half_pts: 22,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub start: u32,
    pub end: u32,
    pub url: String,
}

/// Maps a UTF-16 source offset to the UTF-16 preview offset where its rendered block starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub source: u32,
    pub preview: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadingTarget {
    pub slug: String,
    pub preview: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rendered {
    pub rtf: String,
    pub links: Vec<Link>,
    pub anchors: Vec<Anchor>,
    pub headings: Vec<HeadingTarget>,
}

impl Rendered {
    pub fn link_at(&self, offset: u32) -> Option<&str> {
        self.links
            .iter()
            .find(|link| link.start <= offset && offset < link.end)
            .map(|link| link.url.as_str())
    }

    pub fn heading_offset(&self, fragment: &str) -> Option<u32> {
        let target = fragment
            .trim()
            .strip_prefix('#')
            .unwrap_or(fragment.trim())
            .to_ascii_lowercase();
        if target.is_empty() {
            return None;
        }
        self.headings
            .iter()
            .find(|heading| heading.slug == target)
            .map(|heading| heading.preview)
    }

    /// A single muted line, used for empty or oversized documents.
    pub fn notice(message: &str, opts: RenderOptions) -> Self {
        let mut writer = Writer::new(opts);
        writer.open_paragraph(0, 0, 140, None);
        writer.push_styled(
            message,
            InlineStyle {
                italic: true,
                muted: true,
                ..InlineStyle::default()
            },
        );
        writer.finish(0)
    }
}

// Color table indices (1-based in RTF `\colortbl`).
const CF_INK: u8 = 1;
const CF_MUTED: u8 = 2;
const CF_LINK: u8 = 3;
const CF_BORDER: u8 = 4;
const CF_HEADER_BORDER: u8 = 5;
const CF_TABLE_HEADER_BG: u8 = 6;
const CF_TABLE_STRIPE_BG: u8 = 7;
const CF_CODE_BG: u8 = 8;
const CF_INLINE_CODE_BG: u8 = 9;
const CF_CODE_INK: u8 = 10;
const CF_QUOTE_BG: u8 = 11;
const CF_ACCENT: u8 = 12;
const CF_PAPER: u8 = 13;

struct Rgb(u8, u8, u8);

struct PreviewPalette {
    ink: Rgb,
    muted: Rgb,
    link: Rgb,
    border: Rgb,
    header_border: Rgb,
    table_header_bg: Rgb,
    table_stripe_bg: Rgb,
    code_bg: Rgb,
    inline_code_bg: Rgb,
    code_ink: Rgb,
    quote_bg: Rgb,
    accent: Rgb,
    paper: Rgb,
}

impl PreviewPalette {
    const LIGHT: Self = Self {
        ink: Rgb(43, 49, 44),
        muted: Rgb(107, 114, 105),
        link: Rgb(28, 98, 186),
        border: Rgb(216, 217, 207),
        header_border: Rgb(188, 191, 180),
        table_header_bg: Rgb(240, 239, 232),
        table_stripe_bg: Rgb(246, 245, 240),
        code_bg: Rgb(241, 240, 233),
        inline_code_bg: Rgb(234, 232, 223),
        code_ink: Rgb(48, 54, 49),
        quote_bg: Rgb(245, 244, 238),
        accent: Rgb(58, 97, 74),
        paper: Rgb(250, 249, 245),
    };

    const DARK: Self = Self {
        ink: Rgb(228, 232, 226),
        muted: Rgb(146, 155, 147),
        link: Rgb(116, 178, 248),
        border: Rgb(54, 60, 55),
        header_border: Rgb(76, 84, 78),
        table_header_bg: Rgb(36, 41, 38),
        table_stripe_bg: Rgb(31, 35, 32),
        code_bg: Rgb(34, 39, 36),
        inline_code_bg: Rgb(45, 51, 47),
        code_ink: Rgb(222, 226, 218),
        quote_bg: Rgb(32, 36, 33),
        accent: Rgb(118, 192, 144),
        paper: Rgb(26, 29, 27),
    };

    fn for_theme(dark: bool) -> Self {
        let Some(p) = crate::chrome::contrast() else {
            return if dark { Self::DARK } else { Self::LIGHT };
        };
        let rgb = |color: u32| {
            let [r, g, b, _] = color.to_le_bytes();
            Rgb(r, g, b)
        };
        Self {
            ink: rgb(p.ink),
            muted: rgb(p.muted),
            link: rgb(p.green),
            border: rgb(p.line),
            header_border: rgb(p.line),
            table_header_bg: rgb(p.paper),
            table_stripe_bg: rgb(p.paper),
            code_bg: rgb(p.paper),
            inline_code_bg: rgb(p.paper),
            code_ink: rgb(p.ink),
            quote_bg: rgb(p.paper),
            accent: rgb(p.green),
            paper: rgb(p.paper),
        }
    }

    fn write_colortbl(&self, out: &mut String) {
        out.push_str("{\\colortbl;");
        for c in [
            &self.ink,
            &self.muted,
            &self.link,
            &self.border,
            &self.header_border,
            &self.table_header_bg,
            &self.table_stripe_bg,
            &self.code_bg,
            &self.inline_code_bg,
            &self.code_ink,
            &self.quote_bg,
            &self.accent,
            &self.paper,
        ] {
            use std::fmt::Write;
            let _ = write!(out, "\\red{}\\green{}\\blue{};", c.0, c.1, c.2);
        }
        out.push('}');
    }
}

#[cfg(test)]
thread_local! {
    static SCANNED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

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
        #[cfg(test)]
        SCANNED_BYTES.with(|n| n.set(n.get() + byte - self.byte));
        self.unit += self.source[self.byte..byte].encode_utf16().count() as u32;
        self.byte = byte;
        self.unit
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct InlineStyle {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: bool,
    muted: bool,
    accent: bool,
    heading: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CellStyle {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: Option<String>,
}

#[derive(Clone, Debug)]
enum CellAtom {
    Text { text: String, style: CellStyle },
    LineBreak,
}

#[derive(Default)]
struct TableRow {
    is_header: bool,
    cells: Vec<Vec<CellAtom>>,
}

#[derive(Default)]
struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<TableRow>,
    row: Vec<Vec<CellAtom>>,
    cell: Vec<CellAtom>,
    in_header: bool,
    bold: u32,
    italic: u32,
    strike: u32,
    link_stack: Vec<String>,
    source: u32,
}

#[derive(Default)]
struct CodeBlock {
    lang: String,
    text: String,
    source: Option<u32>,
    start: u32,
}

#[derive(Clone, Copy)]
enum ListMarker {
    Ordered(u64),
    Bullet(usize),
}

struct HeadingBuffer {
    level: u8,
    start_cp: u32,
    raw_text: String,
}

struct Writer {
    opts: RenderOptions,
    rtf: String,
    cp: u32,
    links: Vec<Link>,
    anchors: Vec<Anchor>,
    headings: Vec<HeadingTarget>,
    slug_counts: HashMap<String, usize>,
    /// True once at least one paragraph/row has been written to the RTF stream.
    has_content: bool,
    /// Pending paragraph break (`\par`) deferred until another block starts.
    open_para: bool,
    /// Pending spacer gap (in twips) after a table/card/H1/HR or before a heading.
    pending_gap: i32,
    /// Active 1-cell blockquote card (`\trowd...\pard\intbl`).
    in_quote_card: bool,
    quote_card_has_para: bool,
    bold: u32,
    italic: u32,
    strike: u32,
    link_stack: Vec<(u32, String)>,
    heading: Option<HeadingBuffer>,
    quote_depth: i32,
    lists: Vec<Option<u64>>,
    item_fresh: bool,
    pending_marker: Option<ListMarker>,
    code: Option<CodeBlock>,
    table: Option<Table>,
}

impl Writer {
    fn new(opts: RenderOptions) -> Self {
        let opts = RenderOptions {
            dark: opts.dark,
            content_twips: opts.content_twips.clamp(2400, 16000),
            base_half_pts: opts.base_half_pts.clamp(12, 48),
        };
        let mut rtf = String::with_capacity(2048);
        rtf.push_str("{\\rtf1\\ansi\\ansicpg1252\\deff0\\uc1");
        rtf.push_str(
            "{\\fonttbl{\\f0\\fnil\\fcharset1 Segoe UI;}{\\f1\\fmodern\\fcharset1 Consolas;}}",
        );
        PreviewPalette::for_theme(opts.dark).write_colortbl(&mut rtf);
        Self {
            opts,
            rtf,
            cp: 0,
            links: Vec::new(),
            anchors: Vec::new(),
            headings: Vec::new(),
            slug_counts: HashMap::new(),
            has_content: false,
            open_para: false,
            pending_gap: 0,
            in_quote_card: false,
            quote_card_has_para: false,
            bold: 0,
            italic: 0,
            strike: 0,
            link_stack: Vec::new(),
            heading: None,
            quote_depth: 0,
            lists: Vec::new(),
            item_fresh: false,
            pending_marker: None,
            code: None,
            table: None,
        }
    }

    fn base_fs(&self) -> i32 {
        self.opts.base_half_pts
    }

    fn fs_for_heading(&self, level: u8) -> i32 {
        let base = self.base_fs();
        match level {
            1 => (base * 185 / 100).max(base + 12),
            2 => (base * 145 / 100).max(base + 8),
            3 => (base * 122 / 100).max(base + 4),
            4 => (base * 108 / 100).max(base + 2),
            5 => base,
            _ => (base * 95 / 100).max(16),
        }
    }

    fn fs_code(&self) -> i32 {
        (self.base_fs() * 88 / 100).max(16)
    }

    fn fs_table(&self) -> i32 {
        (self.base_fs() * 91 / 100).max(16)
    }

    fn inline_style(&self) -> InlineStyle {
        let heading = self.heading.as_ref().map_or(0, |h| h.level);
        InlineStyle {
            bold: self.bold > 0 || heading > 0,
            italic: self.italic > 0 || self.quote_depth > 0,
            strike: self.strike > 0,
            code: false,
            link: !self.link_stack.is_empty(),
            muted: (self.quote_depth > 0 || heading == 6) && self.link_stack.is_empty(),
            accent: false,
            heading,
        }
    }

    fn anchor(&mut self, source: u32) {
        let preview = self.cp;
        let monotonic = self
            .anchors
            .last()
            .is_none_or(|last| source > last.source && preview >= last.preview);
        if monotonic {
            self.anchors.push(Anchor { source, preview });
        }
    }

    fn push_escaped(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        for ch in text.chars() {
            match ch {
                '\\' | '{' | '}' => {
                    self.rtf.push('\\');
                    self.rtf.push(ch);
                    self.cp += 1;
                }
                ' '..='~' => {
                    self.rtf.push(ch);
                    self.cp += 1;
                }
                '\u{00A0}' => {
                    self.rtf.push_str("\\~");
                    self.cp += 1;
                }
                _ => {
                    let mut buf = [0u16; 2];
                    for unit in ch.encode_utf16(&mut buf) {
                        use std::fmt::Write;
                        let _ = write!(self.rtf, "\\u{}?", *unit as i16);
                        self.cp += 1;
                    }
                }
            }
        }
    }

    fn push_styled(&mut self, text: &str, style: InlineStyle) {
        if text.is_empty() {
            return;
        }
        if let Some(heading) = self.heading.as_mut() {
            heading.raw_text.push_str(text);
        }
        use std::fmt::Write;
        self.rtf.push('{');
        if style.code {
            let fs = if style.heading > 0 {
                (self.fs_for_heading(style.heading) * 86 / 100).max(16)
            } else {
                self.fs_code()
            };
            let _ = write!(self.rtf, "\\f1\\fs{fs}");
        } else if style.heading > 0 {
            let _ = write!(self.rtf, "\\f0\\fs{}", self.fs_for_heading(style.heading));
        } else {
            let _ = write!(self.rtf, "\\f0\\fs{}", self.base_fs());
        }
        if style.bold {
            self.rtf.push_str("\\b");
        }
        if style.italic {
            self.rtf.push_str("\\i");
        }
        if style.strike {
            self.rtf.push_str("\\strike");
        }
        if style.link {
            self.rtf.push_str("\\ul");
        }
        let color = if style.link {
            CF_LINK
        } else if style.accent {
            CF_ACCENT
        } else if style.code {
            CF_CODE_INK
        } else if style.muted {
            CF_MUTED
        } else {
            CF_INK
        };
        let _ = write!(self.rtf, "\\cf{color}");
        if style.code {
            let _ = write!(self.rtf, "\\highlight{CF_INLINE_CODE_BG}");
        }
        self.rtf.push(' ');
        self.push_escaped(text);
        self.rtf.push('}');
    }

    fn push_line_break(&mut self) {
        self.rtf.push_str("\\line ");
        self.cp += 1;
    }

    fn push_tab(&mut self) {
        self.rtf.push_str("\\tab ");
        self.cp += 1;
    }

    fn close_open_para(&mut self) {
        if self.open_para {
            self.rtf.push_str("\\par");
            self.cp += CR_CP;
            self.open_para = false;
        }
    }

    fn flush_pending_gap(&mut self) {
        let gap = std::mem::take(&mut self.pending_gap);
        if gap > 0 && self.has_content && !self.in_quote_card {
            self.close_open_para();
            use std::fmt::Write;
            let _ = write!(self.rtf, "\\pard\\sb0\\sa{gap}\\sl-20\\slmult0\\fs2\\par");
            self.cp += CR_CP;
        }
    }

    fn list_indent(&self) -> i32 {
        if self.lists.is_empty() {
            0
        } else {
            (self.lists.len() as i32 - 1) * 360 + 420
        }
    }

    fn card_indent(&self) -> i32 {
        self.quote_depth.max(0) * 280 + self.list_indent()
    }

    fn close_quote_card(&mut self) {
        if !self.in_quote_card {
            return;
        }
        self.open_para = false;
        self.rtf.push_str("\\cell\\row");
        self.cp += CELL_END_CP + ROW_END_CP;
        self.in_quote_card = false;
        self.quote_card_has_para = false;
        self.pending_gap = self.pending_gap.max(120);
    }

    fn ensure_quote_card(&mut self, source: u32) {
        if self.in_quote_card {
            return;
        }
        self.flush_pending_gap();
        self.close_open_para();
        self.anchor(source);
        let left = (self.quote_depth - 1).max(0) * 280 + self.list_indent();
        let right = (left + (self.opts.content_twips - left).max(2400)).max(left + 2400);
        use std::fmt::Write;
        let _ = write!(
            self.rtf,
            "\\trowd\\trgaph160\\trleft{left}\
             \\clbrdrt\\brdrs\\brdrw0\\brdrcf{CF_QUOTE_BG}\
             \\clbrdrb\\brdrs\\brdrw0\\brdrcf{CF_QUOTE_BG}\
             \\clbrdrr\\brdrs\\brdrw0\\brdrcf{CF_QUOTE_BG}\
             \\clbrdrl\\brdrs\\brdrw45\\brdrcf{CF_ACCENT}\
             \\clcbpat{CF_QUOTE_BG}\\cellx{right}"
        );
        self.cp += ROW_START_CP;
        // Top padding inside the quote cell via a 1-pt spacer paragraph so inline code at the
        // start of a blockquote has zero upward highlight bleed.
        let _ = write!(
            self.rtf,
            "\\pard\\intbl\\sb0\\sa80\\sl-20\\slmult0\\fs2\\par"
        );
        self.cp += CR_CP;
        self.in_quote_card = true;
        self.quote_card_has_para = false;
        self.has_content = true;
    }

    fn open_paragraph(
        &mut self,
        left: i32,
        first_offset: i32,
        space_after: i32,
        source: Option<u32>,
    ) {
        if self.quote_depth > 0 {
            self.ensure_quote_card(source.unwrap_or(0));
            if self.quote_card_has_para {
                self.rtf.push_str("\\par");
                self.cp += CR_CP;
            }
            if let Some(src) = source {
                self.anchor(src);
            }
            use std::fmt::Write;
            let _ = write!(
                self.rtf,
                "\\pard\\intbl\\li{left}\\fi{first_offset}\\sb0\\sa{space_after}\\sl276\\slmult1"
            );
            if first_offset < 0 {
                let _ = write!(self.rtf, "\\tx{left}");
            }
            self.quote_card_has_para = true;
            self.open_para = false;
            return;
        }
        self.flush_pending_gap();
        self.close_open_para();
        if let Some(src) = source {
            self.anchor(src);
        }
        use std::fmt::Write;
        let _ = write!(
            self.rtf,
            "\\pard\\li{left}\\fi{first_offset}\\sb0\\sa{space_after}\\sl276\\slmult1"
        );
        if first_offset < 0 {
            let _ = write!(self.rtf, "\\tx{left}");
        }
        self.has_content = true;
        self.open_para = true;
    }

    fn flush_pending_marker(&mut self) {
        let Some(marker) = self.pending_marker.take() else {
            return;
        };
        let label = match marker {
            ListMarker::Ordered(n) => format!("{n}."),
            ListMarker::Bullet(depth) => ["•", "◦", "▪"][(depth.saturating_sub(1)) % 3].to_owned(),
        };
        let mut style = self.inline_style();
        style.muted = true;
        self.push_styled(&label, style);
        self.push_tab();
    }

    fn record_heading(&mut self, buf: HeadingBuffer) {
        let base_slug = github_slug(&buf.raw_text);
        if base_slug.is_empty() {
            return;
        }
        let slug = match self.slug_counts.get_mut(&base_slug) {
            Some(count) => {
                *count += 1;
                format!("{base_slug}-{}", *count)
            }
            None => {
                self.slug_counts.insert(base_slug.clone(), 0);
                base_slug
            }
        };
        self.headings.push(HeadingTarget {
            slug,
            preview: buf.start_cp,
        });
    }

    fn start_tag(&mut self, tag: Tag<'_>, source: u32) {
        if let Some(table) = self.table.as_mut() {
            match tag {
                Tag::TableHead => {
                    table.row.clear();
                    table.in_header = true;
                }
                Tag::TableRow => {
                    table.row.clear();
                    table.in_header = false;
                }
                Tag::TableCell => table.cell.clear(),
                Tag::Strong => table.bold += 1,
                Tag::Emphasis => table.italic += 1,
                Tag::Strikethrough => table.strike += 1,
                Tag::Link { dest_url, .. } => table.link_stack.push(dest_url.into_string()),
                Tag::Image { dest_url, .. } => {
                    let url = dest_url.into_string();
                    table.link_stack.push(url.clone());
                    table.push_text("🖼 ", Some(url));
                }
                _ => {}
            }
            return;
        }

        match tag {
            Tag::Paragraph => {
                if std::mem::take(&mut self.item_fresh) {
                    return;
                }
                let indent = self.list_indent();
                let sa = if self.lists.is_empty() { 140 } else { 80 };
                self.open_paragraph(indent, 0, sa, Some(source));
            }
            Tag::Heading { level, .. } => {
                self.item_fresh = false;
                let level = level as u8;
                if level == 1 {
                    self.close_quote_card();
                    if self.has_content {
                        self.pending_gap = self.pending_gap.max(160);
                    }
                    self.flush_pending_gap();
                    self.close_open_para();
                    self.anchor(source);
                    let start_cp = self.cp + ROW_START_CP;
                    let left = self.list_indent();
                    let right =
                        (left + (self.opts.content_twips - left).max(2400)).max(left + 2400);
                    use std::fmt::Write;
                    let _ = write!(
                        self.rtf,
                        "\\trowd\\trgaph0\\trleft{left}\
                         \\clbrdrt\\brdrs\\brdrw0\\brdrcf{CF_PAPER}\
                         \\clbrdrl\\brdrs\\brdrw0\\brdrcf{CF_PAPER}\
                         \\clbrdrr\\brdrs\\brdrw0\\brdrcf{CF_PAPER}\
                         \\clbrdrb\\brdrs\\brdrw15\\brdrcf{CF_BORDER}\\cellx{right}\
                         \\pard\\intbl\\sb0\\sa110\\sl260\\slmult1"
                    );
                    self.cp += ROW_START_CP;
                    self.has_content = true;
                    self.heading = Some(HeadingBuffer {
                        level,
                        start_cp,
                        raw_text: String::new(),
                    });
                } else {
                    if self.has_content && !self.in_quote_card {
                        let extra = if level <= 2 { 140 } else { 100 };
                        self.pending_gap = self.pending_gap.max(extra);
                    }
                    let indent = self.list_indent();
                    self.open_paragraph(indent, 0, 110, Some(source));
                    let start_cp = self.cp;
                    self.heading = Some(HeadingBuffer {
                        level,
                        start_cp,
                        raw_text: String::new(),
                    });
                }
            }
            Tag::BlockQuote(_) => {
                self.item_fresh = false;
                self.flush_pending_marker();
                self.quote_depth += 1;
            }
            Tag::CodeBlock(kind) => {
                self.item_fresh = false;
                self.flush_pending_marker();
                self.close_quote_card();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some(CodeBlock {
                    lang,
                    start: source,
                    ..CodeBlock::default()
                });
            }
            Tag::MetadataBlock(_) => {
                self.item_fresh = false;
                self.flush_pending_marker();
                self.close_quote_card();
                self.code = Some(CodeBlock {
                    lang: "yaml".to_owned(),
                    start: source,
                    ..CodeBlock::default()
                });
            }
            Tag::HtmlBlock => {
                self.item_fresh = false;
                let indent = self.list_indent();
                self.open_paragraph(indent, 0, 120, Some(source));
            }
            Tag::List(first) => {
                self.item_fresh = false;
                self.flush_pending_marker();
                self.lists.push(first);
            }
            Tag::Item => {
                let depth = self.lists.len().max(1);
                let li = self.list_indent();
                self.open_paragraph(li, -320, 70, Some(source));
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        let m = ListMarker::Ordered(*number);
                        *number += 1;
                        m
                    }
                    _ => ListMarker::Bullet(depth),
                };
                self.pending_marker = Some(marker);
                self.item_fresh = true;
            }
            Tag::Table(aligns) => {
                self.item_fresh = false;
                self.flush_pending_marker();
                self.close_quote_card();
                self.table = Some(Table {
                    aligns,
                    source,
                    ..Table::default()
                });
            }
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } => {
                self.flush_pending_marker();
                self.link_stack.push((self.cp, dest_url.into_string()));
            }
            Tag::Image { dest_url, .. } => {
                self.flush_pending_marker();
                let url = dest_url.into_string();
                let start = self.cp;
                self.link_stack.push((start, url));
                let style = self.inline_style();
                self.push_styled("🖼 ", style);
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
            TagEnd::Paragraph | TagEnd::HtmlBlock => {}
            TagEnd::Heading(_) => {
                if let Some(buf) = self.heading.take() {
                    let is_h1 = buf.level == 1;
                    self.record_heading(buf);
                    if is_h1 {
                        self.rtf.push_str("\\cell\\row");
                        self.cp += CELL_END_CP + ROW_END_CP;
                        self.open_para = false;
                        self.pending_gap = 140;
                    }
                }
            }
            TagEnd::BlockQuote(_) => {
                self.quote_depth = (self.quote_depth - 1).max(0);
                if self.quote_depth == 0 {
                    self.close_quote_card();
                }
            }
            TagEnd::CodeBlock | TagEnd::MetadataBlock(_) => self.flush_code(),
            TagEnd::List(_) => {
                self.flush_pending_marker();
                self.lists.pop();
                if self.lists.is_empty() && !self.in_quote_card {
                    self.pending_gap = self.pending_gap.max(80);
                }
            }
            TagEnd::Item => {
                self.flush_pending_marker();
                self.item_fresh = false;
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link | TagEnd::Image => {
                if let Some((start, url)) = self.link_stack.pop() {
                    if self.cp > start && !url.is_empty() {
                        self.links.push(Link {
                            start,
                            end: self.cp,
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
                let mut cell = std::mem::take(&mut table.cell);
                trim_cell_atoms(&mut cell);
                table.row.push(cell);
            }
            TagEnd::TableHead => {
                let cells = std::mem::take(&mut table.row);
                table.rows.push(TableRow {
                    is_header: true,
                    cells,
                });
                table.in_header = false;
            }
            TagEnd::TableRow => {
                let cells = std::mem::take(&mut table.row);
                table.rows.push(TableRow {
                    is_header: false,
                    cells,
                });
            }
            TagEnd::Table => {
                if let Some(table) = self.table.take() {
                    self.flush_table(table);
                }
            }
            TagEnd::Strong => table.bold = table.bold.saturating_sub(1),
            TagEnd::Emphasis => table.italic = table.italic.saturating_sub(1),
            TagEnd::Strikethrough => table.strike = table.strike.saturating_sub(1),
            TagEnd::Link | TagEnd::Image => {
                table.link_stack.pop();
            }
            _ => {}
        }
    }

    fn ensure_inline_para(&mut self, source: u32) {
        self.item_fresh = false;
        self.flush_pending_marker();
        if self.quote_depth > 0 {
            if !self.in_quote_card || !self.quote_card_has_para {
                let indent = self.list_indent();
                self.open_paragraph(indent, 0, 90, Some(source));
            }
        } else if !self.open_para && self.heading.is_none() {
            let indent = self.list_indent();
            let sa = if self.lists.is_empty() { 140 } else { 80 };
            self.open_paragraph(indent, 0, sa, Some(source));
        }
    }

    fn text(&mut self, text: &str, source: u32) {
        if let Some(table) = self.table.as_mut() {
            let clean = text.replace(['\r', '\n'], " ");
            table.push_text(&clean, None);
            return;
        }
        if let Some(code) = self.code.as_mut() {
            code.source.get_or_insert(source);
            code.text.push_str(text);
            return;
        }
        self.ensure_inline_para(source);
        let style = self.inline_style();
        self.push_styled(&text.replace(['\r', '\n'], " "), style);
    }

    fn inline_code(&mut self, code: &str, source: u32) {
        if let Some(table) = self.table.as_mut() {
            table.push_inline_code(code);
            return;
        }
        self.ensure_inline_para(source);
        let style = InlineStyle {
            code: true,
            ..self.inline_style()
        };
        self.push_styled(&format!("\u{00A0}{code}\u{00A0}"), style);
    }

    fn line_break(&mut self) {
        if let Some(table) = self.table.as_mut() {
            table.cell.push(CellAtom::LineBreak);
            return;
        }
        if self.code.is_none() {
            self.ensure_inline_para(0);
            self.push_line_break();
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
        if let Some(table) = self.table.as_mut() {
            let clean = html.trim().replace(['\r', '\n'], " ");
            if !clean.is_empty() {
                table.push_text(&clean, None);
            }
            return;
        }
        let body = html.trim_end_matches(['\r', '\n']);
        if body.is_empty() {
            return;
        }
        let indent = self.list_indent();
        self.open_paragraph(indent, 0, 120, Some(source));
        let mut lines = body.split('\n').peekable();
        while let Some(line) = lines.next() {
            self.push_styled(
                line.trim_end_matches('\r'),
                InlineStyle {
                    code: true,
                    muted: true,
                    ..InlineStyle::default()
                },
            );
            if lines.peek().is_some() {
                self.push_line_break();
            }
        }
    }

    fn rule(&mut self, source: u32) {
        self.item_fresh = false;
        self.flush_pending_marker();
        self.close_quote_card();
        self.flush_pending_gap();
        self.close_open_para();
        self.anchor(source);
        let left = self.card_indent();
        let right = (left + (self.opts.content_twips - left).max(2400)).max(left + 2400);
        use std::fmt::Write;
        let _ = write!(
            self.rtf,
            "\\trowd\\trgaph0\\trleft{left}\\trrh40\
             \\clbrdrt\\brdrs\\brdrw0\\brdrcf{CF_PAPER}\
             \\clbrdrl\\brdrs\\brdrw0\\brdrcf{CF_PAPER}\
             \\clbrdrr\\brdrs\\brdrw0\\brdrcf{CF_PAPER}\
             \\clbrdrb\\brdrs\\brdrw15\\brdrcf{CF_BORDER}\\cellx{right}\
             \\pard\\intbl\\sb0\\sa0\\fs2\\cell\\row"
        );
        self.cp += ROW_START_CP + CELL_END_CP + ROW_END_CP;
        self.has_content = true;
        self.pending_gap = 140;
    }

    fn flush_code(&mut self) {
        let Some(code) = self.code.take() else {
            return;
        };
        self.flush_pending_gap();
        self.close_open_para();
        self.anchor(code.start);

        let body = code.text.replace('\t', "    ");
        let body = body.trim_end_matches(['\r', '\n']);
        let lines: Vec<&str> = body.split('\n').collect();

        let left = self.card_indent();
        let right = (left + (self.opts.content_twips - left).max(2400)).max(left + 2400);
        use std::fmt::Write;
        let _ = write!(
            self.rtf,
            "\\trowd\\trgaph160\\trleft{left}\
             \\clbrdrt\\brdrs\\brdrw10\\brdrcf{CF_BORDER}\
             \\clbrdrb\\brdrs\\brdrw10\\brdrcf{CF_BORDER}\
             \\clbrdrl\\brdrs\\brdrw10\\brdrcf{CF_BORDER}\
             \\clbrdrr\\brdrs\\brdrw10\\brdrcf{CF_BORDER}\
             \\clcbpat{CF_CODE_BG}\\cellx{right}"
        );
        self.cp += ROW_START_CP;

        if !code.lang.is_empty() {
            let _ = write!(
                self.rtf,
                "\\pard\\intbl\\sb70\\sa50\\f0\\fs16\\cf{CF_MUTED} "
            );
            self.push_escaped(&code.lang);
            self.rtf.push_str("\\par");
            self.cp += CR_CP;
        }

        let sb = if code.lang.is_empty() { 80 } else { 0 };
        let _ = write!(
            self.rtf,
            "\\pard\\intbl\\sb{sb}\\sa90\\sl250\\slmult1\\f1\\fs{}\\cf{CF_CODE_INK} ",
            self.fs_code()
        );
        let content_source = code.source.unwrap_or(code.start);
        let mut line_offset = 0u32;
        for (index, line) in lines.iter().enumerate() {
            let line = line.trim_end_matches('\r');
            if index > 0 {
                self.push_line_break();
            }
            let src = if index == 0 {
                code.start
            } else {
                content_source + line_offset
            };
            self.anchor(src);
            self.push_escaped(line);
            line_offset += line.encode_utf16().count() as u32 + 1;
        }
        self.rtf.push_str("\\cell\\row");
        self.cp += CELL_END_CP + ROW_END_CP;
        self.has_content = true;
        self.pending_gap = 140;
    }

    fn flush_table(&mut self, table: Table) {
        let columns = table.rows.iter().map(|r| r.cells.len()).max().unwrap_or(0);
        if columns == 0 {
            return;
        }
        self.flush_pending_gap();
        self.close_open_para();
        self.anchor(table.source);

        let left = self.card_indent();
        let avail = (self.opts.content_twips - left).max(2400);
        let col_rights = compute_column_rights(&table.rows, columns, left, avail);
        let table_fs = self.fs_table();

        let mut body_index = 0usize;
        for row in &table.rows {
            use std::fmt::Write;
            let _ = write!(self.rtf, "\\trowd\\trgaph120\\trleft{left}");
            let is_header = row.is_header;
            let striped = !is_header && body_index % 2 == 1;
            if !is_header {
                body_index += 1;
            }
            for &cell_right in &col_rights {
                let bottom_w = if is_header { 18 } else { 10 };
                let bottom_cf = if is_header {
                    CF_HEADER_BORDER
                } else {
                    CF_BORDER
                };
                let _ = write!(
                    self.rtf,
                    "\\clbrdrt\\brdrs\\brdrw10\\brdrcf{CF_BORDER}\
                     \\clbrdrb\\brdrs\\brdrw{bottom_w}\\brdrcf{bottom_cf}\
                     \\clbrdrl\\brdrs\\brdrw10\\brdrcf{CF_BORDER}\
                     \\clbrdrr\\brdrs\\brdrw10\\brdrcf{CF_BORDER}"
                );
                if is_header {
                    let _ = write!(self.rtf, "\\clcbpat{CF_TABLE_HEADER_BG}");
                } else if striped {
                    let _ = write!(self.rtf, "\\clcbpat{CF_TABLE_STRIPE_BG}");
                }
                let _ = write!(self.rtf, "\\cellx{cell_right}");
            }
            self.cp += ROW_START_CP;

            for col in 0..columns {
                let align_cmd = match table.aligns.get(col) {
                    Some(Alignment::Right) => "\\qr",
                    Some(Alignment::Center) => "\\qc",
                    _ => "\\ql",
                };
                let _ = write!(
                    self.rtf,
                    "\\pard\\intbl{align_cmd}\\sb70\\sa70\\sl250\\slmult1"
                );
                if let Some(cell) = row.cells.get(col) {
                    self.emit_cell(cell, is_header, table_fs);
                }
                self.rtf.push_str("\\cell");
                self.cp += CELL_END_CP;
            }
            self.rtf.push_str("\\row");
            self.cp += ROW_END_CP;
        }

        self.has_content = true;
        self.pending_gap = 140;
    }

    fn emit_cell(&mut self, atoms: &[CellAtom], is_header: bool, table_fs: i32) {
        let mut active_link: Option<(u32, String)> = None;
        for atom in atoms {
            match atom {
                CellAtom::LineBreak => {
                    self.push_line_break();
                }
                CellAtom::Text { text, style } => {
                    if active_link.as_ref().map(|(_, u)| u) != style.link.as_ref() {
                        if let Some((start, url)) = active_link.take() {
                            if self.cp > start && !url.is_empty() {
                                self.links.push(Link {
                                    start,
                                    end: self.cp,
                                    url,
                                });
                            }
                        }
                        if let Some(url) = &style.link {
                            active_link = Some((self.cp, url.clone()));
                        }
                    }
                    use std::fmt::Write;
                    self.rtf.push('{');
                    if style.code {
                        let _ = write!(self.rtf, "\\f1\\fs{}", (table_fs - 1).max(15));
                    } else {
                        let _ = write!(self.rtf, "\\f0\\fs{table_fs}");
                    }
                    if is_header || style.bold {
                        self.rtf.push_str("\\b");
                    }
                    if style.italic {
                        self.rtf.push_str("\\i");
                    }
                    if style.strike {
                        self.rtf.push_str("\\strike");
                    }
                    let is_link = style.link.is_some();
                    if is_link {
                        self.rtf.push_str("\\ul");
                    }
                    let color = if is_link {
                        CF_LINK
                    } else if style.code {
                        CF_CODE_INK
                    } else {
                        CF_INK
                    };
                    let _ = write!(self.rtf, "\\cf{color}");
                    if style.code {
                        let _ = write!(self.rtf, "\\highlight{CF_INLINE_CODE_BG}");
                    }
                    self.rtf.push(' ');
                    self.push_escaped(text);
                    self.rtf.push('}');
                }
            }
        }
        if let Some((start, url)) = active_link {
            if self.cp > start && !url.is_empty() {
                self.links.push(Link {
                    start,
                    end: self.cp,
                    url,
                });
            }
        }
    }

    fn finish(mut self, source_len: u32) -> Rendered {
        self.flush_pending_marker();
        self.flush_code();
        if let Some(table) = self.table.take() {
            self.flush_table(table);
        }
        self.close_quote_card();
        self.close_open_para();
        self.rtf.push('}');
        let preview_len = self.cp;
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
            rtf: self.rtf,
            links: self.links,
            anchors: self.anchors,
            headings: self.headings,
        }
    }
}

impl Table {
    fn style(&self, link_override: Option<String>) -> CellStyle {
        CellStyle {
            bold: self.bold > 0,
            italic: self.italic > 0,
            strike: self.strike > 0,
            code: false,
            link: link_override.or_else(|| self.link_stack.last().cloned()),
        }
    }

    fn push_text(&mut self, text: &str, link_override: Option<String>) {
        if text.is_empty() {
            return;
        }
        let style = self.style(link_override);
        if let Some(CellAtom::Text {
            text: prev,
            style: prev_style,
        }) = self.cell.last_mut()
        {
            if *prev_style == style {
                prev.push_str(text);
                return;
            }
        }
        self.cell.push(CellAtom::Text {
            text: text.to_owned(),
            style,
        });
    }

    fn push_inline_code(&mut self, code: &str) {
        let style = CellStyle {
            code: true,
            ..self.style(None)
        };
        self.cell.push(CellAtom::Text {
            text: format!("\u{00A0}{code}\u{00A0}"),
            style,
        });
    }
}

fn trim_cell_atoms(cell: &mut Vec<CellAtom>) {
    let blank = cell
        .iter()
        .take_while(|atom| matches!(atom, CellAtom::Text { text, .. } if text.trim().is_empty()))
        .count();
    cell.drain(..blank);
    if let Some(CellAtom::Text { text, .. }) = cell.first_mut() {
        let trimmed = text.trim_start();
        if trimmed.len() != text.len() {
            *text = trimmed.to_owned();
        }
    }
    while let Some(CellAtom::Text { text, .. }) = cell.last_mut() {
        let trimmed = text.trim_end();
        if trimmed.is_empty() {
            cell.pop();
        } else {
            if trimmed.len() != text.len() {
                *text = trimmed.to_owned();
            }
            break;
        }
    }
}

fn compute_column_rights(rows: &[TableRow], columns: usize, left: i32, avail: i32) -> Vec<i32> {
    let mut weights = vec![5usize; columns];
    for row in rows {
        for (col, cell) in row.cells.iter().enumerate() {
            let mut line_len = 0usize;
            let mut max_line = 0usize;
            for atom in cell {
                match atom {
                    CellAtom::Text { text, .. } => line_len += text.chars().count(),
                    CellAtom::LineBreak => {
                        max_line = max_line.max(line_len);
                        line_len = 0;
                    }
                }
            }
            max_line = max_line.max(line_len);
            let weighted = if row.is_header {
                max_line + 2
            } else {
                max_line
            };
            weights[col] = weights[col].max(weighted.clamp(5, 42));
        }
    }

    let total_weight: usize = weights.iter().sum::<usize>().max(1);
    let min_col = (avail / columns as i32).clamp(360, 900);
    let mut widths: Vec<i32> = weights
        .iter()
        .map(|&w| ((avail as i64 * w as i64) / total_weight as i64) as i32)
        .collect();
    for width in &mut widths {
        if *width < min_col {
            *width = min_col;
        }
    }
    let sum: i32 = widths.iter().sum();
    if sum != avail {
        // Proportionally rescale back into `avail` while keeping positive widths.
        let mut acc = 0i32;
        for (i, width) in widths.iter_mut().enumerate() {
            if i + 1 == columns {
                *width = (avail - acc).max(240);
            } else {
                *width = ((*width as i64 * avail as i64) / sum.max(1) as i64).max(240) as i32;
                acc += *width;
            }
        }
    }
    let mut rights = Vec::with_capacity(columns);
    let mut x = left;
    for width in widths {
        x += width;
        rights.push(x);
    }
    if let Some(last) = rights.last_mut() {
        *last = left + avail;
    }
    rights
}

fn github_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == ' ' || ch == '-' {
            out.push('-');
        } else if ch == '_' {
            out.push('_');
        } else if !ch.is_ascii() && ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out.trim_matches('-').to_owned()
}

/// Renders `source` (line breaks as `\n`, one UTF-16 unit each, like RichEdit's buffer).
pub fn render(source: &str, opts: RenderOptions) -> Rendered {
    if source.trim().is_empty() {
        return Rendered::notice(
            "Nothing to preview yet — start typing Markdown on the left.",
            opts,
        );
    }
    catch_panic(source, |source| render_events(source, opts))
        .unwrap_or_else(|| Rendered::notice("This document can't be previewed.", opts))
}

fn render_events(source: &str, opts: RenderOptions) -> Rendered {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut index = Utf16Index {
        source,
        byte: 0,
        unit: 0,
    };
    let mut writer = Writer::new(opts);
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        // These can point back before the previous event; resolving them would rescan the document.
        let at = match event {
            Event::End(_) | Event::TaskListMarker(_) => 0,
            _ => index.at(range.start),
        };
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
                    table.push_text(" ", None);
                } else if writer.code.is_none() {
                    let style = writer.inline_style();
                    writer.push_styled(" ", style);
                }
            }
            Event::HardBreak => writer.line_break(),
            Event::Rule => writer.rule(at),
            Event::TaskListMarker(checked) => {
                writer.item_fresh = false;
                writer.pending_marker = None;
                let style = InlineStyle {
                    accent: checked,
                    muted: !checked,
                    ..writer.inline_style()
                };
                writer.push_styled(if checked { "☑" } else { "☐" }, style);
                writer.push_tab();
            }
            Event::FootnoteReference(name) => {
                writer.ensure_inline_para(at);
                let mut style = writer.inline_style();
                style.muted = true;
                writer.push_styled(&format!("[^{name}]"), style);
            }
        }
    }
    let source_len = index.at(source.len());
    writer.finish(source_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Mixed blocks whose End events point far behind the current position.
    fn varied_source(blocks: usize) -> String {
        let mut source = String::new();
        for n in 0..blocks {
            source.push_str(&format!(
                "## Část {n} 🔄\n\nZażółć **gęślą** [odkaz][r] and `kód` 日本.\n\n\
                 1. první\n   - vnořený 🚀 *x*\n     - třetí\n2. druhý\n\n\
                 > citát\n>\n> > hlouběji [a](https://é.example/{n})\n\n\
                 | Ž | 🖼 |\n|---|:-:|\n| ř | [q][r] |\n\n\
                 - [ ] úkol\n\n- [x] hotovo\n\n\
                 ```rs\nlet ž = \"😀\";\nend\n```\n\n---\n\n"
            ));
        }
        source.push_str("[r]: https://example.com/ř\n");
        source
    }

    #[test]
    fn source_offsets_are_scanned_once() {
        let source = varied_source(200);
        SCANNED_BYTES.with(|n| n.set(0));
        render(&source, RenderOptions::default());
        let scanned = SCANNED_BYTES.with(|n| n.get());
        assert!(
            scanned <= source.len() * 2,
            "scanned {scanned} bytes of a {}-byte document",
            source.len()
        );
    }

    #[test]
    fn anchors_stay_exact_after_nested_non_ascii_blocks() {
        let source = varied_source(3);
        let out = render(&source, RenderOptions::default());
        for marker in [
            "## Část",
            "Zażółć",
            "1. první",
            "- vnořený",
            "- třetí",
            "2. druhý",
            "| Ž",
            "```rs",
            "end\n",
            "---\n\n",
        ] {
            let mut count = 0;
            for (byte, _) in source.match_indices(marker) {
                let unit = source[..byte].encode_utf16().count() as u32;
                assert!(
                    out.anchors.iter().any(|a| a.source == unit),
                    "no anchor at {marker:?} (UTF-16 offset {unit})"
                );
                count += 1;
            }
            assert_eq!(count, 3, "{marker:?}");
        }
    }

    #[test]
    fn emits_valid_rtf_header_and_theme_colors() {
        let light = render("Hello", RenderOptions::default());
        let dark = render(
            "Hello",
            RenderOptions {
                dark: true,
                ..RenderOptions::default()
            },
        );
        assert!(
            light
                .rtf
                .starts_with("{\\rtf1\\ansi\\ansicpg1252\\deff0\\uc1")
        );
        assert!(light.rtf.ends_with('}'));
        assert!(light.rtf.contains("\\fcharset1 Segoe UI;"));
        assert!(light.rtf.contains("\\fcharset1 Consolas;"));
        assert!(light.rtf.contains("\\red250\\green249\\blue245;"));
        assert!(dark.rtf.contains("\\red26\\green29\\blue27;"));
    }

    #[test]
    fn escapes_rtf_specials_and_encodes_surrogate_pair_emojis() {
        let out = render("## 🔄 Income \\ {a}\n", RenderOptions::default());
        assert!(out.rtf.contains("\\u-10179?\\u-8956?"));
        assert!(out.rtf.contains("\\\\ \\{a\\}"));
        assert_eq!(out.heading_offset("#income--a"), Some(0));
    }

    #[test]
    fn records_heading_slugs_and_deduplicates_repeats() {
        let out = render(
            "# Overview\n\n## Section\n\n### Section\n",
            RenderOptions::default(),
        );
        assert_eq!(out.headings.len(), 3);
        assert_eq!(out.headings[0].slug, "overview");
        assert_eq!(out.headings[1].slug, "section");
        assert_eq!(out.headings[2].slug, "section-1");
        assert_eq!(
            out.heading_offset("#OVERVIEW"),
            Some(out.headings[0].preview)
        );
        assert_eq!(
            out.heading_offset("#section-1"),
            Some(out.headings[2].preview)
        );
        assert_eq!(out.heading_offset("#missing"), None);
    }

    #[test]
    fn task_lists_replace_bullet_instead_of_doubling() {
        let out = render(
            "- normal\n- [x] done\n- [ ] todo\n",
            RenderOptions::default(),
        );
        assert!(out.rtf.contains("\\u8226?}\\tab "));
        assert!(out.rtf.contains("\\u9745?}\\tab "));
        assert!(out.rtf.contains("\\u9744?}\\tab "));
        // Only the first item has a bullet; task items do not emit `•` before `☑` or `☐`.
        assert_eq!(out.rtf.matches("\\u8226?").count(), 1);
    }

    #[test]
    fn renders_native_tables_with_inline_formatting_and_no_ascii_boxes() {
        let out = render(
            "| Source | Amount | Link |\n|---|---:|:---:|\n| Salary | **$8,600** | [NAB](https://nab.com.au) |\n| Extra | `~900` |  |\n",
            RenderOptions {
                content_twips: 7200,
                ..RenderOptions::default()
            },
        );
        assert!(!out.rtf.contains('┌'));
        assert!(!out.rtf.contains('─'));
        assert!(out.rtf.contains("\\trowd\\trgaph120"));
        assert!(out.rtf.contains("\\clcbpat6"));
        assert!(out.rtf.contains("\\clcbpat7"));
        assert!(out.rtf.contains("\\qr"));
        assert!(out.rtf.contains("\\qc"));
        assert!(out.rtf.contains("\\cellx7200"));
        assert_eq!(out.links.len(), 1);
        assert_eq!(out.links[0].url, "https://nab.com.au");
    }

    #[test]
    fn horizontal_rules_and_blockquotes_avoid_box_drawing_glyphs() {
        let out = render(
            "> quote line 1\n>\n> quote line 2\n\n---\n\n```rust\nfn a() {}\n```\n",
            RenderOptions::default(),
        );
        assert!(!out.rtf.contains('─'));
        assert!(!out.rtf.contains('┃'));
        assert!(out.rtf.contains("\\clbrdrl\\brdrs\\brdrw45\\brdrcf12"));
        assert!(out.rtf.contains("rust\\par"));
        assert!(out.rtf.contains("\\f1\\fs"));
    }

    #[test]
    fn nested_table_inside_blockquote_closes_quote_card_first() {
        let out = render(
            "> intro\n>\n> | A | B |\n> |---|---|\n> | 1 | 2 |\n",
            RenderOptions::default(),
        );
        let first_close = out.rtf.find("\\cell\\row").expect("quote closed");
        let second_trowd = out.rtf[first_close..].find("\\trowd").expect("table row");
        assert!(second_trowd > 0);
    }

    #[test]
    fn anchors_are_monotonic_and_cover_the_document() {
        let source = "# A\n\npara\n\n## B\n\n- x\n- y\n";
        let out = render(source, RenderOptions::default());
        assert_eq!(out.anchors.first().map(|a| a.source), Some(0));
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
        let out = render("  \n", RenderOptions::default());
        assert!(out.rtf.contains("Nothing to preview"));
        assert!(out.rtf.contains("\\i"));
    }
}
