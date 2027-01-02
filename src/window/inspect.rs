//! Word count, document info, command palette entries, outline picker entries, and formatting helpers.

use super::*;

pub(super) enum PickerPayload {
    Commands(Vec<Action>),
    Tabs(Vec<(u64, u64)>),
    Outline(u64, Vec<i32>),
    CompareTab(Vec<u64>),
    SplitTab(Vec<u64>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]

pub(super) enum PickerKind {
    Commands,
    Tabs,
    Outline,
    CompareTab,
    SplitTab,
}

pub(super) fn byte_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

pub(super) fn process_memory_bytes() -> Option<u64> {
    let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { zeroed() };
    counters.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            counters.cb,
        )
    };
    (ok != 0).then_some(counters.PrivateUsage as u64)
}

pub(super) fn format_filetime_100ns(filetime_100ns: u64) -> String {
    let total_secs = filetime_100ns / 10_000_000;
    let days_since_1601 = (total_secs / 86_400) as i64;
    let secs_of_day = (total_secs % 86_400) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let z = days_since_1601 - 134_774 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
}

fn palette_action_label(
    action: Action,
    default_label: &'static str,
    is_paged: bool,
    is_pinned: bool,
) -> &'static str {
    match action {
        Action::GoTo if is_paged => "Search: Jump to Offset / %…",
        Action::TogglePinTab if is_pinned => "Tabs: Unpin Tab",
        Action::TogglePinTab => "Tabs: Pin Tab",
        _ => default_label,
    }
}

impl App {
    pub(super) fn word_count_text(&self, win_idx: usize) -> Option<String> {
        let window = self.windows.get(win_idx)?;
        let (tab, edit) = (window.selected()?, window.active_edit());
        let sel = editor::selection(edit);
        let has_sel = sel.end > sel.start;
        let format_block = |heading: String, stats: document::TextStats, page_suffix: &str| {
            format!(
                "{heading}\n\nWords{page_suffix}: {}\nCharacters{page_suffix}: {}\nCharacters (excluding whitespace): {}\nUTF-16 units{page_suffix}: {}\nLines{page_suffix}: {}",
                stats.words,
                stats.chars,
                stats.non_whitespace_chars,
                stats.utf16_units,
                stats.lines,
            )
        };
        match &tab.mode {
            Mode::Edit { .. } => {
                let (heading, text) = if has_sel {
                    (
                        format!("Selection in {}", tab.label),
                        editor::selected_text(edit),
                    )
                } else {
                    (format!("Document: {}", tab.label), editor::text(edit))
                };
                Some(format_block(heading, document::count_text_stats(&text), ""))
            }
            Mode::Unloaded(_) => None,
            Mode::View {
                start,
                end,
                total,
                raw_text,
                ..
            } => {
                if has_sel {
                    let selected = editor::selected_text(edit);
                    Some(format_block(
                        format!(
                            "Selection on current page ({}–{} of {} whole-file size)",
                            byte_size(*start),
                            byte_size(*end),
                            byte_size(*total),
                        ),
                        document::count_text_stats(&selected),
                        "",
                    ))
                } else {
                    let raw_owned;
                    let raw = match raw_text.as_deref() {
                        Some(s) => s,
                        None => {
                            raw_owned = editor::text(edit);
                            raw_owned.as_str()
                        }
                    };
                    let mut out = format_block(
                        format!(
                            "Current page of {} ({}–{})",
                            tab.label,
                            byte_size(*start),
                            byte_size(*end),
                        ),
                        document::count_text_stats(raw),
                        " (current page)",
                    );
                    out.push_str(&format!(
                        "\n\nWhole-file size: {} (paged viewer counts the current page only)",
                        byte_size(*total),
                    ));
                    Some(out)
                }
            }
        }
    }

    pub(super) fn document_info_text(&self, win_idx: usize) -> Option<String> {
        let window = self.windows.get(win_idx)?;
        let (tab, edit) = (window.selected()?, window.active_edit());
        let sel = editor::selection(edit);
        let has_sel = sel.end > sel.start;
        let path_line = tab.path.as_ref().map_or_else(
            || "Untitled (unsaved)".to_owned(),
            |p| p.display().to_string(),
        );
        let tab_mem = byte_size(tab.memory_bytes());
        let proc_mem = process_memory_bytes().map_or_else(|| "Unavailable".to_owned(), byte_size);
        let format_inline = |s: document::TextStats, with_u16: bool| {
            if with_u16 {
                format!(
                    "{} words · {} characters ({} UTF-16) · {} lines",
                    s.words, s.chars, s.utf16_units, s.lines
                )
            } else {
                format!(
                    "{} words · {} characters · {} lines",
                    s.words, s.chars, s.lines
                )
            }
        };
        let stats_section = match &tab.mode {
            Mode::Edit { .. } => {
                let doc_stats = document::count_text_stats(&editor::text(edit));
                let mut s = format!("Document: {}", format_inline(doc_stats, true));
                if has_sel {
                    let sel_stats = document::count_text_stats(&editor::selected_text(edit));
                    s.push_str(&format!("\nSelection: {}", format_inline(sel_stats, true)));
                }
                s
            }
            Mode::Unloaded(_) => "Not loaded".into(),
            Mode::View {
                start,
                end,
                total,
                raw_text,
                ..
            } => {
                let raw_owned;
                let raw = match raw_text.as_deref() {
                    Some(s) => s,
                    None => {
                        raw_owned = editor::text(edit);
                        raw_owned.as_str()
                    }
                };
                let page_stats = document::count_text_stats(raw);
                let mut s = format!(
                    "Current page ({}–{}): {}\nWhole-file size: {}",
                    byte_size(*start),
                    byte_size(*end),
                    format_inline(page_stats, false),
                    byte_size(*total),
                );
                if has_sel {
                    let sel_stats = document::count_text_stats(&editor::selected_text(edit));
                    s.push_str(&format!(
                        "\nSelection (current page): {}",
                        format_inline(sel_stats, false)
                    ));
                }
                s
            }
        };
        Some(format!(
            "File: {}\nPath: {}\n\nLanguage: {}\nEncoding: {}\nLine endings: {}\n\n{}\n\nTab text size (buffer estimate): {}\nProcess private memory (PrivateUsage): {}",
            tab.label,
            path_line,
            tab.language.label(),
            tab.format.label(),
            tab.format.eol_label(),
            stats_section,
            tab_mem,
            proc_mem,
        ))
    }

    pub(super) fn command_palette_entries(&self, win_idx: usize) -> (Vec<PickerItem>, Vec<Action>) {
        use Action::*;
        let Some(window) = self.windows.get(win_idx) else {
            return (Vec::new(), Vec::new());
        };
        let Some(tab) = window.selected() else {
            return (Vec::new(), Vec::new());
        };
        let editable = !tab.is_read_only();
        let available = |action| match action {
            Save
            | SaveAs
            | Cut
            | Paste
            | DuplicateLine
            | DeleteLine
            | InsertLineBelow
            | InsertLineAbove
            | SelectLine
            | IndentLines
            | OutdentLines
            | MoveLineUp
            | MoveLineDown
            | ToggleComment
            | SortLinesAsc
            | SortLinesDesc
            | SortLinesNaturalAsc
            | SortLinesNaturalDesc
            | ReverseLines
            | RemoveEmptyLines
            | DeduplicateLines
            | TrimTrailingWhitespace
            | ToUppercase
            | ToLowercase
            | StripAnsi
            | Base64Encode
            | Base64Decode
            | UrlEncode
            | UrlDecode
            | JsonToYaml
            | YamlToJson
            | AddNextOccurrence
            | AddCursorAbove
            | AddCursorBelow
            | SelectAllOccurrences
            | InsertDateTime
            | Replace
            | ToggleInSelection
            | NavigateBack
            | NavigateForward => editable,
            Reload | CopyPath | RevealInExplorer => tab.path.is_some(),
            CloseOtherTabs => menus::can_close_other_tabs(&window.tabs, tab.id),
            CloseTabsRight => menus::can_close_tabs_right(&window.tabs, window.active),
            ReopenClosedTab => !window.closed_tabs.is_empty(),
            Undo => editable && editor::can_undo(tab.edit),
            Redo => editable && editor::can_redo(tab.edit),
            RemoveLastCursor => editable && editor::cursor_count(window.active_edit()) > 1,
            DocumentOutline => editable && picker::supports_outline(tab.language),
            Format => editable && tab.language.can_format(),
            MinifyJson => editable && tab.language == Language::Json,
            ValidateDocument => editable && tab.language.can_validate(),
            ToggleMarkdownPreview => true,
            SplitWithTab | CompareWithTab => window.tabs.len() > 1,
            NextDiff | PrevDiff | ToggleCompareIgnoreWhitespace => {
                matches!(window.split_mode, SplitMode::Compare { .. })
            }
            CloseSplit => window.split_pane_active(),
            FollowFile => tab.path.is_some() && tab.unloaded().is_none(),
            CheckUpdates => !self.checking_update && !self.installing_update,
            InstallUpdate => {
                (self.available_update.is_some() || self.pending_relaunch_exe.is_some())
                    && !self.installing_update
            }
            _ => true,
        };
        let is_paged = tab.is_paged();
        let is_pinned = tab.pinned;
        COMMANDS
            .iter()
            .filter(|command| !command.palette.is_empty() && available(command.action))
            .enumerate()
            .map(|(id, command)| {
                let item = PickerItem {
                    id,
                    title: palette_action_label(
                        command.action,
                        command.palette,
                        is_paged,
                        is_pinned,
                    )
                    .to_owned(),
                    detail: String::new(),
                    shortcut: command.shortcut.to_owned(),
                };
                (item, command.action)
            })
            .unzip()
    }

    pub(super) fn outline_picker_entries(
        &self,
        win_idx: usize,
    ) -> (u64, Vec<PickerItem>, Vec<i32>) {
        let Some(tab) = self.windows.get(win_idx).and_then(|w| w.selected()) else {
            return (0, Vec::new(), Vec::new());
        };
        if tab.is_read_only() {
            return (tab.id, Vec::new(), Vec::new());
        }
        let text = editor::text(tab.edit);
        let (entries, _truncated) = picker::extract_outline(tab.language, &text);
        let mut items = Vec::with_capacity(entries.len());
        let mut offsets = Vec::with_capacity(entries.len());
        let mut cursor = search::Utf16Cursor::new(&text);
        for (i, entry) in entries.into_iter().enumerate() {
            let u16_off = cursor.advance_to(entry.byte_offset);
            items.push(PickerItem {
                id: i,
                title: entry.label,
                detail: format!("Ln {}", entry.line_1based),
                shortcut: String::new(),
            });
            offsets.push(u16_off);
        }
        (tab.id, items, offsets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_action_label_matches_dynamic_menu_labels() {
        assert_eq!(
            palette_action_label(Action::GoTo, "Search: Go to Line / Column…", false, false),
            "Search: Go to Line / Column…"
        );
        assert_eq!(
            palette_action_label(Action::GoTo, "Search: Go to Line / Column…", true, false),
            "Search: Jump to Offset / %…"
        );
        assert_eq!(
            palette_action_label(Action::TogglePinTab, "Tabs: Pin / Unpin Tab", false, false),
            "Tabs: Pin Tab"
        );
        assert_eq!(
            palette_action_label(Action::TogglePinTab, "Tabs: Pin / Unpin Tab", false, true),
            "Tabs: Unpin Tab"
        );
    }
}
