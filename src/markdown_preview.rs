//! Markdown → RTF document for the side-by-side RichEdit preview.
//!
//! Generating RTF directly (streamed via `EM_STREAMIN` with `SF_RTF`) lets `RICHEDIT50W` render
//! native tables, shaded code/quote cards, horizontal borders, and automatic Unicode/emoji font
//! fallback without overriding `IMF_AUTOFONT` via post-insertion `CFM_FACE` calls. Every emitted
//! construct advances an exact UTF-16 character position (`cp`) matching RichEdit's internal buffer
//! so `EN_LINK` ranges, scroll anchors, and `#heading` targets stay exact.

use std::{collections::HashMap, fmt::Write};

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

use crate::format::catch_panic;

mod table;
#[cfg(test)]
mod tests;

use table::Table;

/// Larger documents show a notice instead of re-rendering on every keystroke.
pub const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_PREVIEW_NOTICE: &str = "Markdown preview is paused for documents over 2 MiB.";

pub fn oversized_notice(opts: RenderOptions) -> Rendered {
    Rendered::notice(MAX_PREVIEW_NOTICE, opts)
}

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
        let raw = fragment.trim();
        let raw = raw.strip_prefix('#').unwrap_or(raw);
        let decoded = percent_decode(raw).to_lowercase();
        if decoded.is_empty() {
            return None;
        }
        let hyphenated = decoded.contains(' ').then(|| decoded.replace(' ', "-"));
        self.headings
            .iter()
            .find(|heading| {
                heading.slug == decoded || hyphenated.as_deref() == Some(heading.slug.as_str())
            })
            .map(|heading| heading.preview)
    }

    /// A single muted line, used for empty or oversized documents.
    fn notice(message: &str, opts: RenderOptions) -> Self {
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
            let _ = write!(out, "\\red{}\\green{}\\blue{};", c.0, c.1, c.2);
        }
        out.push('}');
    }
}

#[cfg(test)]
thread_local! {
    static SCANNED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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
    boxed: bool,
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
                        let _ = write!(self.rtf, "\\u{}?", *unit as i16);
                        self.cp += 1;
                    }
                }
            }
        }
    }

    fn write_rtf_run(&mut self, text: &str, fs: i32, style: InlineStyle) {
        self.rtf.push('{');
        let font = if style.code { 1 } else { 0 };
        let _ = write!(self.rtf, "\\f{font}\\fs{fs}");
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

    fn push_styled(&mut self, text: &str, style: InlineStyle) {
        if text.is_empty() {
            return;
        }
        if let Some(heading) = self.heading.as_mut() {
            heading.raw_text.push_str(text);
        }
        let fs = if style.code {
            if style.heading > 0 {
                (self.fs_for_heading(style.heading) * 86 / 100).max(16)
            } else {
                self.fs_code()
            }
        } else if style.heading > 0 {
            self.fs_for_heading(style.heading)
        } else {
            self.base_fs()
        };
        self.write_rtf_run(text, fs, style);
    }

    fn push_link(&mut self, start: u32, url: String) {
        if self.cp > start && !url.is_empty() {
            self.links.push(Link {
                start,
                end: self.cp,
                url,
            });
        }
    }

    fn card_right(&self, left: i32) -> i32 {
        left + (self.opts.content_twips - left).max(2400)
    }

    fn close_row_cell(&mut self, gap: i32) {
        self.rtf.push_str("\\cell\\row");
        self.cp += CELL_END_CP + ROW_END_CP;
        self.has_content = true;
        self.pending_gap = self.pending_gap.max(gap);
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
        self.in_quote_card = false;
        self.quote_card_has_para = false;
        self.close_row_cell(120);
    }

    fn ensure_quote_card(&mut self, source: u32) {
        if self.in_quote_card {
            return;
        }
        self.flush_pending_gap();
        self.close_open_para();
        self.anchor(source);
        let left = (self.quote_depth - 1).max(0) * 280 + self.list_indent();
        let right = self.card_right(left);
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
        let in_quote = self.quote_depth > 0;
        if in_quote {
            self.ensure_quote_card(source.unwrap_or(0));
            if self.quote_card_has_para {
                self.rtf.push_str("\\par");
                self.cp += CR_CP;
            }
        } else {
            self.flush_pending_gap();
            self.close_open_para();
        }
        if let Some(src) = source {
            self.anchor(src);
        }
        let intbl = if in_quote { "\\intbl" } else { "" };
        let _ = write!(
            self.rtf,
            "\\pard{intbl}\\li{left}\\fi{first_offset}\\sb0\\sa{space_after}\\sl276\\slmult1"
        );
        if first_offset < 0 {
            let _ = write!(self.rtf, "\\tx{left}");
        }
        if in_quote {
            self.quote_card_has_para = true;
            self.open_para = false;
        } else {
            self.has_content = true;
            self.open_para = true;
        }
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
        if self.table.is_some() {
            self.start_table_tag(tag);
            return;
        }
        match tag {
            Tag::Paragraph => self.start_paragraph(source),
            Tag::Heading { level, .. } => self.start_heading(level as u8, source),
            Tag::BlockQuote(_) => {
                self.item_fresh = false;
                self.flush_pending_marker();
                self.quote_depth += 1;
            }
            Tag::CodeBlock(kind) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_owned()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.start_code_block(lang, source);
            }
            Tag::MetadataBlock(_) => self.start_code_block("yaml".to_owned(), source),
            Tag::HtmlBlock => {
                self.item_fresh = false;
                self.flush_pending_marker();
            }
            Tag::List(first) => {
                self.item_fresh = false;
                self.flush_pending_marker();
                self.lists.push(first);
            }
            Tag::Item => self.start_list_item(source),
            Tag::Table(aligns) => {
                self.item_fresh = false;
                self.flush_pending_marker();
                self.close_quote_card();
                self.table = Some(Table::new(aligns, source));
            }
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } => {
                self.flush_pending_marker();
                self.link_stack.push((self.cp, dest_url.into_string()));
            }
            Tag::Image { dest_url, .. } => self.start_image(dest_url.into_string()),
            _ => {}
        }
    }

    fn start_paragraph(&mut self, source: u32) {
        if std::mem::take(&mut self.item_fresh) {
            return;
        }
        let indent = self.list_indent();
        let sa = if self.lists.is_empty() { 140 } else { 80 };
        self.open_paragraph(indent, 0, sa, Some(source));
    }

    fn start_heading(&mut self, level: u8, source: u32) {
        self.item_fresh = false;
        self.flush_pending_marker();
        let boxed = level == 1 && self.quote_depth == 0;
        let start_cp = if boxed {
            self.close_quote_card();
            if self.has_content {
                self.pending_gap = self.pending_gap.max(160);
            }
            self.flush_pending_gap();
            self.close_open_para();
            self.anchor(source);
            let start_cp = self.cp + ROW_START_CP;
            let left = self.list_indent();
            let right = self.card_right(left);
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
            start_cp
        } else {
            if self.has_content && !self.in_quote_card {
                let extra = if level <= 2 { 140 } else { 100 };
                self.pending_gap = self.pending_gap.max(extra);
            }
            let indent = self.list_indent();
            self.open_paragraph(indent, 0, 110, Some(source));
            self.cp
        };
        self.heading = Some(HeadingBuffer {
            level,
            boxed,
            start_cp,
            raw_text: String::new(),
        });
    }

    fn start_code_block(&mut self, lang: String, source: u32) {
        self.item_fresh = false;
        self.flush_pending_marker();
        self.close_quote_card();
        self.code = Some(CodeBlock {
            lang,
            start: source,
            ..CodeBlock::default()
        });
    }

    fn start_list_item(&mut self, source: u32) {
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

    fn start_image(&mut self, dest_url: String) {
        self.flush_pending_marker();
        let url = if self.link_stack.is_empty() {
            dest_url
        } else {
            String::new()
        };
        let start = self.cp;
        self.link_stack.push((start, url));
        let style = self.inline_style();
        self.push_styled("🖼 ", style);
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
                    let boxed = buf.boxed;
                    self.record_heading(buf);
                    if boxed {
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
                    self.push_link(start, url);
                }
            }
            _ => {}
        }
    }

    fn ensure_inline_para(&mut self, source: u32) {
        self.item_fresh = false;
        self.flush_pending_marker();
        if self.heading.is_some() {
            return;
        }
        if self.quote_depth > 0 {
            if !self.in_quote_card || !self.quote_card_has_para {
                let indent = self.list_indent();
                self.open_paragraph(indent, 0, 90, Some(source));
            }
        } else if !self.open_para {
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
        let clean = sanitize_inline_code(code);
        if let Some(table) = self.table.as_mut() {
            table.push_inline_code(&clean);
            return;
        }
        self.ensure_inline_para(source);
        let style = InlineStyle {
            code: true,
            ..self.inline_style()
        };
        self.push_styled(&format!("\u{00A0}{clean}\u{00A0}"), style);
    }

    fn line_break(&mut self) {
        if let Some(table) = self.table.as_mut() {
            table.push_line_break();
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
        let right = self.card_right(left);
        let _ = write!(
            self.rtf,
            "\\trowd\\trgaph0\\trleft{left}\\trrh40\
             \\clbrdrt\\brdrs\\brdrw0\\brdrcf{CF_PAPER}\
             \\clbrdrl\\brdrs\\brdrw0\\brdrcf{CF_PAPER}\
             \\clbrdrr\\brdrs\\brdrw0\\brdrcf{CF_PAPER}\
             \\clbrdrb\\brdrs\\brdrw15\\brdrcf{CF_BORDER}\\cellx{right}\
             \\pard\\intbl\\sb0\\sa0\\fs2"
        );
        self.cp += ROW_START_CP;
        self.close_row_cell(140);
    }

    fn flush_code(&mut self) {
        let Some(code) = self.code.take() else {
            return;
        };
        self.flush_pending_gap();
        self.close_open_para();
        self.anchor(code.start);

        let raw_body = code.text.trim_end_matches(['\r', '\n']);
        let lines: Vec<&str> = raw_body.split('\n').collect();

        let left = self.card_indent();
        let right = self.card_right(left);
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
        for (index, raw_line) in lines.iter().enumerate() {
            let raw_line = raw_line.trim_end_matches('\r');
            if index > 0 {
                self.push_line_break();
            }
            let src = if index == 0 {
                code.start
            } else {
                content_source + line_offset
            };
            self.anchor(src);
            if raw_line.contains('\t') {
                let expanded = raw_line.replace('\t', "    ");
                self.push_escaped(&expanded);
            } else {
                self.push_escaped(raw_line);
            }
            line_offset += raw_line.encode_utf16().count() as u32 + 1;
        }
        self.close_row_cell(140);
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
        self.anchor(source_len);
        Rendered {
            rtf: self.rtf,
            links: self.links,
            anchors: self.anchors,
            headings: self.headings,
        }
    }
}

fn sanitize_inline_code(code: &str) -> std::borrow::Cow<'_, str> {
    if !code.chars().any(char::is_control) {
        return std::borrow::Cow::Borrowed(code);
    }
    let mut out = String::with_capacity(code.len());
    let mut chars = code.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' | '\t' => out.push(' '),
            c if c.is_control() => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
    std::borrow::Cow::Owned(out)
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((high << 4) | low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
    if source.len() > MAX_PREVIEW_BYTES {
        return oversized_notice(opts);
    }
    catch_panic(source, |source| render_events(source, opts))
        .unwrap_or_else(|| Rendered::notice("This document can't be previewed.", opts))
}

fn render_events(source: &str, opts: RenderOptions) -> Rendered {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut index = crate::search::Utf16Cursor::new(source);
    let mut writer = Writer::new(opts);
    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        // These can point back before the previous event; resolving them would rescan the document.
        let at = match event {
            Event::End(_) | Event::TaskListMarker(_) => 0,
            _ => index.advance_to(range.start) as u32,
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
    let source_len = index.advance_to(source.len()) as u32;
    #[cfg(test)]
    SCANNED_BYTES.with(|n| n.set(n.get() + index.scanned_bytes()));
    writer.finish(source_len)
}
