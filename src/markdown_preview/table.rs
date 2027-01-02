//! Native RTF table building, column layout, and cell rendering for Markdown preview.

use std::fmt::Write;

use pulldown_cmark::{Alignment, Tag, TagEnd};

use super::{
    CELL_END_CP, CF_BORDER, CF_HEADER_BORDER, CF_TABLE_HEADER_BG, CF_TABLE_STRIPE_BG, InlineStyle,
    ROW_END_CP, ROW_START_CP, Writer,
};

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
pub(super) struct Table {
    aligns: Vec<Alignment>,
    rows: Vec<TableRow>,
    row: Vec<Vec<CellAtom>>,
    cell: Vec<CellAtom>,
    bold: u32,
    italic: u32,
    strike: u32,
    link_stack: Vec<String>,
    source: u32,
}

impl Table {
    pub(super) fn new(aligns: Vec<Alignment>, source: u32) -> Self {
        Self {
            aligns,
            source,
            ..Self::default()
        }
    }

    pub(super) fn push_line_break(&mut self) {
        self.cell.push(CellAtom::LineBreak);
    }
    fn style(&self, link_override: Option<String>) -> CellStyle {
        CellStyle {
            bold: self.bold > 0,
            italic: self.italic > 0,
            strike: self.strike > 0,
            code: false,
            link: link_override.or_else(|| self.link_stack.last().cloned()),
        }
    }

    pub(super) fn push_text(&mut self, text: &str, link_override: Option<String>) {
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

    pub(super) fn push_inline_code(&mut self, code: &str) {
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

impl Writer {
    pub(super) fn start_table_tag(&mut self, tag: Tag<'_>) {
        let Some(table) = self.table.as_mut() else {
            return;
        };
        match tag {
            Tag::TableHead | Tag::TableRow => table.row.clear(),
            Tag::TableCell => table.cell.clear(),
            Tag::Strong => table.bold += 1,
            Tag::Emphasis => table.italic += 1,
            Tag::Strikethrough => table.strike += 1,
            Tag::Link { dest_url, .. } => table.link_stack.push(dest_url.into_string()),
            Tag::Image { dest_url, .. } => {
                let url = table
                    .link_stack
                    .last()
                    .cloned()
                    .unwrap_or_else(|| dest_url.into_string());
                table.link_stack.push(url.clone());
                table.push_text("🖼 ", Some(url));
            }
            _ => {}
        }
    }

    pub(super) fn end_table_tag(&mut self, tag: TagEnd) {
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

    pub(super) fn flush_table(&mut self, table: Table) {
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
                CellAtom::LineBreak => self.push_line_break(),
                CellAtom::Text { text, style } => {
                    if active_link.as_ref().map(|(_, u)| u) != style.link.as_ref() {
                        if let Some((start, url)) = active_link.take() {
                            self.push_link(start, url);
                        }
                        if let Some(url) = &style.link {
                            active_link = Some((self.cp, url.clone()));
                        }
                    }
                    let fs = if style.code {
                        (table_fs - 1).max(15)
                    } else {
                        table_fs
                    };
                    self.write_rtf_run(
                        text,
                        fs,
                        InlineStyle {
                            bold: is_header || style.bold,
                            italic: style.italic,
                            strike: style.strike,
                            code: style.code,
                            link: style.link.is_some(),
                            ..InlineStyle::default()
                        },
                    );
                }
            }
        }
        if let Some((start, url)) = active_link {
            self.push_link(start, url);
        }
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
        let min_w = (avail / columns as i32).clamp(1, 240);
        let mut acc = 0i32;
        for (i, width) in widths.iter_mut().enumerate() {
            if i + 1 == columns {
                *width = (avail - acc).max(min_w);
            } else {
                *width =
                    ((*width as i64 * avail as i64) / sum.max(1) as i64).max(min_w as i64) as i32;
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
    let min_last = if rights.len() >= 2 {
        rights[rights.len() - 2] + 1
    } else {
        left + 1
    };
    if let Some(last) = rights.last_mut() {
        *last = (left + avail).max(min_last);
    }
    rights
}
