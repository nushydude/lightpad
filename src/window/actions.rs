//! The menu and keyboard commands that take more than a few lines.

use super::*;

fn format_local_epoch(secs: i64, subsec_ns: u32) -> Option<String> {
    // FILETIME epoch is 1601-01-01 (11_644_473_600 seconds before 1970-01-01).
    const WIN_EPOCH_DELTA: i64 = 11_644_473_600;
    let ft_secs = secs.checked_add(WIN_EPOCH_DELTA)?;
    if ft_secs < 0 {
        return None;
    }
    let utc_100ns = (ft_secs as u64)
        .checked_mul(10_000_000)?
        .checked_add(u64::from(subsec_ns / 100))?;
    let utc_ft = FILETIME {
        dwLowDateTime: utc_100ns as u32,
        dwHighDateTime: (utc_100ns >> 32) as u32,
    };
    let mut local_ft: FILETIME = unsafe { zeroed() };
    if unsafe { FileTimeToLocalFileTime(&utc_ft, &mut local_ft) } == 0 {
        return None;
    }
    let local_100ns = ((local_ft.dwHighDateTime as u64) << 32) | (local_ft.dwLowDateTime as u64);
    let local_secs = (local_100ns / 10_000_000) as i64 - WIN_EPOCH_DELTA;
    let offset_secs = local_secs - secs;
    Some(edit_ops::format_local_with_offset(
        local_secs,
        subsec_ns,
        offset_secs,
    ))
}

impl App {
    pub(super) fn run_save(&mut self, win_idx: usize, action: Action) {
        use Action::*;
        if let Some(tab) = self.windows[win_idx].selected() {
            if !tab.is_read_only() {
                let window_id = self.windows[win_idx].id;
                let tab_id = tab.id;
                self.deferred.push_back(ModalTask::SaveFlow {
                    window_id,
                    tab_id,
                    save_as: matches!(action, SaveAs | ConflictSaveCopy),
                    then: AfterSave::None,
                });
            }
        }
    }

    pub(super) fn run_copy_path(&mut self, win_idx: usize) {
        let hwnd = self.windows[win_idx].hwnd;
        if let Some(path) = self.windows[win_idx]
            .selected()
            .and_then(|t| t.path.as_ref())
            .map(|p| p.to_string_lossy().into_owned())
        {
            if copy_to_clipboard(hwnd, &path) {
                self.windows[win_idx].notice = "File path copied to clipboard".into();
                self.windows[win_idx].show_toast("✓ Copied file path");
                refresh(hwnd);
            }
        }
    }

    pub(super) fn run_reveal_in_explorer(&mut self, win_idx: usize) {
        if let Some(path) = self.windows[win_idx]
            .selected()
            .and_then(|t| t.path.as_ref())
            .cloned()
        {
            let worker = self.worker();
            let window = self.windows[win_idx].id;
            // A dead share can take minutes.
            thread::spawn(move || {
                if !shell_assoc::reveal_in_explorer(&path) {
                    worker.send(Job::RevealFailed { window, path });
                }
            });
        }
    }

    pub(super) fn run_toggle_restore_session(&mut self, win_idx: usize) {
        let enabled = !self.settings.restore_session;
        self.set_restore_session(win_idx, enabled);
    }

    pub(super) fn set_restore_session(&mut self, win_idx: usize, enabled: bool) {
        self.settings.restore_session = enabled;
        self.save_settings();
        if enabled {
            let _ = self.snapshot_session();
            self.windows[win_idx].notice = if self.keeps_session() {
                "Session & draft restore enabled".into()
            } else {
                "Session & draft restore enabled for the next start".into()
            };
        } else {
            self.settle_autosave();
            // Drafts not read so far would go with the session.
            let mut keep = self.preserved_draft_ids.clone();
            for win in &mut self.windows {
                for pos in 0..win.tabs.len() {
                    let Some(id) = win.tabs[pos].draft_id.clone() else {
                        continue;
                    };
                    if !win.ensure_loaded(pos) {
                        keep.insert(id);
                    }
                }
            }
            if let Some(dir) = &self.session_dir {
                session::clear_session(dir, &keep);
            }
            for win in &mut self.windows {
                let mut had_conflict = false;
                for tab in &mut win.tabs {
                    if tab.unloaded().is_some() {
                        continue;
                    }
                    tab.draft_id = None;
                    sync_dirty_tab(tab);
                    had_conflict |= std::mem::take(&mut tab.disk_conflict);
                }
                if had_conflict {
                    win.layout();
                }
            }
            self.autosave.alert = None;
            self.autosave.retry = None;
            self.sync_recovery_banner();
            self.windows[win_idx].notice = "Session & draft restore disabled".into();
        }
        refresh(self.windows[win_idx].hwnd);
    }

    pub(super) fn run_register_file_types(&mut self, win_idx: usize) {
        let hwnd = self.windows[win_idx].hwnd;
        match std::env::current_exe() {
            Ok(exe) => match shell_assoc::register_file_types(&exe) {
                Ok(()) => {
                    let opened = shell_assoc::open_default_apps_settings(hwnd);
                    self.windows[win_idx].notice = if opened {
                        "Registered 15 file types & icons — choose defaults in Windows Settings"
                            .into()
                    } else {
                        "Registered 15 file types & icons in Windows (open Settings → Default apps to set defaults)".into()
                    };
                    refresh(hwnd);
                }
                Err(err) => self.push_alert(hwnd, err),
            },
            Err(err) => self.push_alert(hwnd, format!("Couldn't locate lightpad.exe: {err}")),
        }
    }

    pub(super) fn run_open_default_apps(&mut self, win_idx: usize) {
        let hwnd = self.windows[win_idx].hwnd;
        if let Ok(exe) = std::env::current_exe() {
            if matches!(
                shell_assoc::registration_state(&exe),
                RegistrationState::Unregistered
            ) {
                if let Err(err) = shell_assoc::register_file_types(&exe) {
                    self.push_alert(hwnd, err);
                    return;
                }
            }
        }
        if shell_assoc::open_default_apps_settings(hwnd) {
            self.windows[win_idx].notice = "Opened Windows Default Apps for Lightpad".into();
        } else {
            self.push_alert(
                hwnd,
                "Couldn't open Windows Default Apps. Open Settings → Apps → Default apps manually.",
            );
        }
        refresh(hwnd);
    }

    pub(super) fn run_toggle_context_menu(&mut self, win_idx: usize) {
        let hwnd = self.windows[win_idx].hwnd;
        let enable = !shell_assoc::is_context_menu_enabled();
        match std::env::current_exe() {
            Ok(exe) => match shell_assoc::set_context_menu(enable, &exe) {
                Ok(()) => {
                    self.windows[win_idx].notice = if enable {
                        "Added \"Open with Lightpad\" to Explorer right-click menu".into()
                    } else {
                        "Removed \"Open with Lightpad\" from Explorer right-click menu".into()
                    };
                    refresh(hwnd);
                }
                Err(err) => self.push_alert(hwnd, err),
            },
            Err(err) => self.push_alert(hwnd, format!("Couldn't locate lightpad.exe: {err}")),
        }
    }

    pub(super) fn run_unregister_file_types(&mut self, win_idx: usize) {
        let hwnd = self.windows[win_idx].hwnd;
        match shell_assoc::unregister_file_types() {
            Ok(()) => {
                self.windows[win_idx].notice = "Removed Lightpad file type registrations".into();
                refresh(hwnd);
            }
            Err(err) => self.push_alert(hwnd, err),
        }
    }

    pub(super) fn run_occurrence_cursor(&mut self, win_idx: usize, action: Action) {
        use Action::*;
        let window = &mut self.windows[win_idx];
        if window.selected().is_none_or(Tab::is_read_only) {
            return;
        }
        let edit = window.active_edit();
        let (outcome, count) = match action {
            AddNextOccurrence => editor::add_next_occurrence(edit),
            SkipOccurrence => editor::skip_occurrence(edit),
            SelectAllOccurrences => editor::select_all_occurrences(edit),
            RemoveLastCursor => (Outcome::Moved, editor::remove_last_cursor(edit)),
            _ => return,
        };
        window.notice = match outcome {
            Outcome::NoMatch if count > 1 => {
                format!("No more occurrences · {count} cursors")
            }
            Outcome::NoMatch => "No other occurrences".into(),
            Outcome::NoWord => "Put the caret on a word to select its occurrences".into(),
            _ => String::new(),
        };
        refresh(window.hwnd);
    }

    pub(super) fn run_split_editor(&mut self, win_idx: usize) {
        let win = &mut self.windows[win_idx];
        let Some(active_id) = win.selected().map(|t| t.id) else {
            return;
        };
        if matches!(win.split_mode, SplitMode::SplitEditor { right_tab_id } if right_tab_id == active_id)
        {
            win.set_split(SplitMode::None);
            win.notice = "Split view closed".into();
        } else {
            if win.set_split(SplitMode::SplitEditor {
                right_tab_id: active_id,
            }) {
                win.notice = "Split view enabled (shared buffer & undo)".into();
            }
        }
        refresh(win.hwnd);
    }

    pub(super) fn run_compare_with_tab(&mut self, win_idx: usize) {
        let win = &self.windows[win_idx];
        if win.tabs.len() < 2 {
            self.windows[win_idx].set_notice("Open at least two tabs to compare");
            return;
        }
        if win.tabs.len() == 2 {
            let active_id = win.selected().map(|t| t.id);
            if let Some(other) = win.tabs.iter().find(|t| Some(t.id) != active_id) {
                let right_id = other.id;
                self.start_compare_with_tab(win_idx, right_id);
            }
            return;
        }
        self.queue_picker(win_idx, PickerKind::CompareTab);
    }

    pub(super) fn run_toggle_markdown_preview(&mut self, win_idx: usize) {
        let window = &mut self.windows[win_idx];
        window.markdown_preview = !window.markdown_preview;
        let markdown_tab = window
            .selected()
            .is_some_and(|t| !t.is_read_only() && t.language == Language::Markdown);
        window.notice = match (window.markdown_preview, markdown_tab) {
            (true, true) => "Markdown preview on".into(),
            (true, false) => "Markdown preview on — it opens beside Markdown tabs".into(),
            (false, _) => "Markdown preview off".into(),
        };
        window.update_preview(true);
        let hwnd = window.hwnd;
        self.save_settings();
        refresh(hwnd);
    }

    pub(super) fn run_toggle_in_selection(&mut self, win_idx: usize) {
        let win = &mut self.windows[win_idx];
        let edit = win.active_edit();
        if let Some(tab) = win.selected_mut() {
            if tab.is_read_only() {
                return;
            }
            if tab.search.in_selection.is_some() {
                tab.search.in_selection = None;
                win.notice = "Searching full document".into();
            } else {
                let sel = editor::selection(edit);
                if sel.end > sel.start {
                    tab.search.in_selection = Some((sel.start, sel.end));
                    win.notice = "Find/Replace limited to selection".into();
                } else {
                    win.notice = "Select text to limit Find/Replace to selection".into();
                    refresh(win.hwnd);
                    return;
                }
            }
        }
        refresh(self.windows[win_idx].hwnd);
        self.live_search(win_idx);
    }

    pub(super) fn run_toggle_pin_tab(&mut self, win_idx: usize) {
        let win = &mut self.windows[win_idx];
        let active_idx = win.active;
        if active_idx >= win.tabs.len() {
            return;
        }
        let next_pinned = !win.tabs[active_idx].pinned;
        win.tabs[active_idx].pinned = next_pinned;
        let tab = win.tabs.remove(active_idx);
        let pinned_count = win.tabs.iter().filter(|t| t.pinned).count();
        let insert_at = pinned_count;
        win.tabs.insert(insert_at, tab);
        win.active = insert_at;
        win.notice = if next_pinned {
            "Tab pinned".into()
        } else {
            "Tab unpinned".into()
        };
        win.update_title();
        win.layout();
        self.schedule_autosave(win_idx);
    }

    pub(super) fn toggle_search_option(
        &mut self,
        win_idx: usize,
        kind: SearchOptionKind,
        open_panel: bool,
    ) {
        let Some(tab) = self.windows[win_idx].selected() else {
            return;
        };
        let next = match kind {
            SearchOptionKind::MatchCase => !tab.search.match_case,
            SearchOptionKind::WholeWord => !tab.search.whole_word,
            SearchOptionKind::Regex => !tab.search.use_regex,
            SearchOptionKind::Multiline => !tab.search.multiline,
        };
        self.set_search_option(win_idx, kind, next, open_panel);
    }

    pub(super) fn set_search_option(
        &mut self,
        win_idx: usize,
        kind: SearchOptionKind,
        value: bool,
        open_panel: bool,
    ) {
        let win = &mut self.windows[win_idx];
        let Some(tab) = win.selected_mut() else {
            return;
        };
        let ctrl = match kind {
            SearchOptionKind::MatchCase => {
                tab.search.match_case = value;
                win.controls.match_case
            }
            SearchOptionKind::WholeWord => {
                tab.search.whole_word = value;
                win.controls.whole_word
            }
            SearchOptionKind::Regex => {
                tab.search.use_regex = value;
                win.controls.regex
            }
            SearchOptionKind::Multiline => {
                tab.search.multiline = value;
                win.controls.multiline
            }
        };
        message(ctrl, BM_SETCHECK, usize::from(value), 0);
        if matches!(kind, SearchOptionKind::Regex | SearchOptionKind::Multiline) {
            win.update_panel_hint();
        }
        if open_panel && win.panel() == Panel::Hidden {
            win.show_panel(Panel::Find);
            return;
        }
        if matches!(kind, SearchOptionKind::Multiline) {
            win.layout();
        } else if matches!(kind, SearchOptionKind::Regex) {
            refresh(win.hwnd);
        }
        self.live_search(win_idx);
    }

    pub(super) fn run_find_all(&mut self, win_idx: usize, all_tabs: bool) {
        let win = &mut self.windows[win_idx];
        if matches!(win.panel(), Panel::Hidden | Panel::GoTo) || win.query_text().is_empty() {
            win.show_panel(Panel::Find);
        }
        if !self.windows[win_idx].query_text().is_empty() {
            if all_tabs {
                self.find_all_tabs(win_idx);
            } else {
                self.find_all(win_idx);
            }
        }
    }

    pub(super) fn run_add_cursor_vertical(&mut self, win_idx: usize, action: Action) {
        use Action::*;
        let up = matches!(action, AddCursorAbove);
        let Some(tab) = self.windows[win_idx].selected() else {
            return;
        };
        if tab.is_read_only() {
            return;
        }
        let count = editor::add_cursor_vertical(self.windows[win_idx].active_edit(), up);
        self.windows[win_idx].notice = if count > 1 {
            format!("{count} cursors active — Esc to exit")
        } else {
            "Already at document boundary".into()
        };
        refresh(self.windows[win_idx].hwnd);
    }

    pub(super) fn run_text_transform(&mut self, win_idx: usize, action: Action) {
        use Action::*;
        enum Transform {
            Apply(Option<String>, String, usize, usize),
            Notice(String),
            None,
        }
        let window = &self.windows[win_idx];
        let Some((lang, viewing)) = window.selected().map(|t| (t.language, t.is_read_only()))
        else {
            return;
        };
        if viewing {
            return;
        }
        let edit = window.active_edit();
        let text = editor::text(edit);
        let sel = editor::selection(edit);
        let s = search::utf16_to_byte(&text, sel.start);
        let e = search::utf16_to_byte(&text, sel.end);
        let outcome = match action {
            DuplicateLine => {
                let (out, ns, ne) = edit_ops::duplicate_line_or_selection(&text, s, e);
                Transform::Apply(None, out, ns, ne)
            }
            DeleteLine => {
                let (out, ns, ne) = edit_ops::delete_lines(&text, s, e);
                Transform::Apply(None, out, ns, ne)
            }
            InsertLineBelow | InsertLineAbove => {
                let above = matches!(action, InsertLineAbove);
                let (out, ns, ne) =
                    edit_ops::insert_blank_line(&text, if above { s } else { e }, above);
                Transform::Apply(None, out, ns, ne)
            }
            SelectLine => {
                let (ns, ne) = edit_ops::select_expand_line(&text, s, e);
                let u_start = search::byte_to_utf16(&text, ns);
                let u_end = search::byte_to_utf16(&text, ne);
                editor::clear_cursors(edit);
                editor::select(edit, u_start, u_end, true);
                refresh(self.windows[win_idx].hwnd);
                Transform::None
            }
            IndentLines | OutdentLines => {
                let indent_str = match self.format_options.indent {
                    Indent::Spaces2 => "  ",
                    Indent::Spaces4 => "    ",
                    Indent::Tabs => "\t",
                };
                match edit_ops::indent_lines(
                    &text,
                    s,
                    e,
                    indent_str,
                    matches!(action, OutdentLines),
                ) {
                    Some((out, ns, ne)) => Transform::Apply(None, out, ns, ne),
                    None => Transform::None,
                }
            }
            MoveLineUp | MoveLineDown => {
                match edit_ops::move_lines(&text, s, e, matches!(action, MoveLineUp)) {
                    Some((out, ns, ne)) => Transform::Apply(None, out, ns, ne),
                    None => Transform::None,
                }
            }
            ToggleComment => match edit_ops::toggle_comment(&text, s, e, lang) {
                Some((out, ns, ne)) => Transform::Apply(None, out, ns, ne),
                None => Transform::Notice(format!(
                    "Line comments are not defined for {}",
                    lang.label()
                )),
            },
            SortLinesAsc | SortLinesDesc => {
                let desc = matches!(action, SortLinesDesc);
                let (out, ns, ne) = edit_ops::sort_lines(&text, s, e, desc);
                let notice = if desc {
                    "Sorted lines (Z → A)"
                } else {
                    "Sorted lines (A → Z)"
                };
                Transform::Apply(Some(notice.into()), out, ns, ne)
            }
            SortLinesNaturalAsc | SortLinesNaturalDesc => {
                let desc = matches!(action, SortLinesNaturalDesc);
                let (out, ns, ne) = edit_ops::sort_lines_natural(&text, s, e, desc);
                let notice = if desc {
                    "Sorted lines naturally (10 → 1)"
                } else {
                    "Sorted lines naturally (1 → 10)"
                };
                Transform::Apply(Some(notice.into()), out, ns, ne)
            }
            ReverseLines => {
                let (out, ns, ne) = edit_ops::reverse_lines(&text, s, e);
                Transform::Apply(Some("Reversed line order".into()), out, ns, ne)
            }
            RemoveEmptyLines => {
                let (out, removed, ns, ne) = edit_ops::remove_empty_lines(&text, s, e);
                if removed == 0 {
                    Transform::Notice("No empty lines found".into())
                } else {
                    let sfx = if removed == 1 { "" } else { "s" };
                    Transform::Apply(
                        Some(format!("Removed {removed} empty line{sfx}")),
                        out,
                        ns,
                        ne,
                    )
                }
            }
            DeduplicateLines => {
                let (out, removed, ns, ne) = edit_ops::deduplicate_lines(&text, s, e);
                if removed == 0 {
                    Transform::Notice("No duplicate lines found".into())
                } else {
                    let sfx = if removed == 1 { "" } else { "s" };
                    Transform::Apply(
                        Some(format!("Removed {removed} duplicate line{sfx}")),
                        out,
                        ns,
                        ne,
                    )
                }
            }
            TrimTrailingWhitespace => {
                let (out, count) = edit_ops::trim_trailing_whitespace(&text);
                if count == 0 {
                    Transform::Notice("No trailing whitespace found".into())
                } else {
                    let clamped = s.min(out.len());
                    let sfx = if count == 1 { "" } else { "s" };
                    Transform::Apply(
                        Some(format!("Trimmed trailing whitespace on {count} line{sfx}")),
                        out,
                        clamped,
                        clamped,
                    )
                }
            }
            ToUppercase | ToLowercase => {
                let (out, ns, ne) =
                    edit_ops::transform_case(&text, s, e, matches!(action, ToUppercase));
                Transform::Apply(None, out, ns, ne)
            }
            StripAnsi => {
                let (ts, te) = edit_ops::transform_target_range(&text, s, e);
                let (cleaned, removed) = edit_ops::strip_ansi(&text[ts..te]);
                if removed == 0 {
                    Transform::Notice("No ANSI escape codes found".into())
                } else {
                    let sfx = if removed == 1 { "" } else { "s" };
                    let mut out = String::with_capacity(text.len() - (te - ts) + cleaned.len());
                    out.push_str(&text[..ts]);
                    out.push_str(&cleaned);
                    out.push_str(&text[te..]);
                    let ne = ts + cleaned.len();
                    Transform::Apply(
                        Some(format!("Stripped {removed} ANSI escape sequence{sfx}")),
                        out,
                        ts,
                        ne,
                    )
                }
            }
            Base64Encode => {
                if text.is_empty() || (s < e && text[s..e].is_empty()) {
                    Transform::Notice("Nothing to encode".into())
                } else {
                    let (ts, te) = edit_ops::transform_target_range(&text, s, e);
                    let encoded = edit_ops::base64_encode_text(&text[ts..te]);
                    let mut out = String::with_capacity(text.len() - (te - ts) + encoded.len());
                    out.push_str(&text[..ts]);
                    out.push_str(&encoded);
                    out.push_str(&text[te..]);
                    let ne = ts + encoded.len();
                    Transform::Apply(Some("Encoded as Base64".into()), out, ts, ne)
                }
            }
            Base64Decode => {
                match edit_ops::transform_selection_or_all(
                    &text,
                    s,
                    e,
                    edit_ops::base64_decode_text,
                ) {
                    Ok((out, ns, ne)) => {
                        Transform::Apply(Some("Decoded Base64".into()), out, ns, ne)
                    }
                    Err(msg) => Transform::Notice(msg),
                }
            }
            UrlEncode => {
                if text.is_empty() {
                    Transform::Notice("Nothing to encode".into())
                } else {
                    let (ts, te) = edit_ops::transform_target_range(&text, s, e);
                    let encoded = edit_ops::url_encode(&text[ts..te]);
                    let mut out = String::with_capacity(text.len() - (te - ts) + encoded.len());
                    out.push_str(&text[..ts]);
                    out.push_str(&encoded);
                    out.push_str(&text[te..]);
                    let ne = ts + encoded.len();
                    Transform::Apply(Some("URL-encoded (RFC 3986)".into()), out, ts, ne)
                }
            }
            UrlDecode => {
                match edit_ops::transform_selection_or_all(&text, s, e, edit_ops::url_decode) {
                    Ok((out, ns, ne)) => Transform::Apply(Some("URL-decoded".into()), out, ns, ne),
                    Err(msg) => Transform::Notice(msg),
                }
            }
            JsonToYaml => {
                match edit_ops::transform_selection_or_all(&text, s, e, edit_ops::json_to_yaml) {
                    Ok((out, ns, ne)) => {
                        Transform::Apply(Some("Converted JSON to YAML".into()), out, ns, ne)
                    }
                    Err(msg) => Transform::Notice(msg),
                }
            }
            YamlToJson => {
                match edit_ops::transform_selection_or_all(&text, s, e, edit_ops::yaml_to_json) {
                    Ok((out, ns, ne)) => {
                        Transform::Apply(Some("Converted YAML to JSON".into()), out, ns, ne)
                    }
                    Err(msg) => Transform::Notice(msg),
                }
            }
            _ => Transform::None,
        };
        match outcome {
            Transform::Apply(notice, out, ns, ne) => {
                self.apply_edit_transform(win_idx, notice, out, ns, ne);
            }
            Transform::Notice(msg) => self.windows[win_idx].set_notice(msg),
            Transform::None => {}
        }
    }

    pub(super) fn run_reload(&mut self, win_idx: usize) {
        let hwnd = self.windows[win_idx].hwnd;
        let window_id = self.windows[win_idx].id;
        let (has_path, is_conflict, is_dirty, is_searching, tab_id) =
            match self.windows[win_idx].selected() {
                Some(tab) => (
                    tab.path.is_some(),
                    tab.disk_conflict,
                    tab.dirty(),
                    matches!(tab.mode, Mode::View { file: None, .. }),
                    tab.id,
                ),
                None => return,
            };
        if !has_path {
            return;
        }
        if is_conflict {
            self.force_reload_active_tab(win_idx);
        } else if is_dirty {
            self.push_alert(hwnd, "Save your changes before reloading this tab.");
        } else if !is_searching {
            self.schedule_reload_preserving_pos(window_id, tab_id);
        }
    }

    pub(super) fn run_external_reload(&mut self, win_idx: usize) {
        let window_id = self.windows[win_idx].id;
        let Some(tab) = self.windows[win_idx].selected() else {
            return;
        };
        if tab.path.is_none() || tab.is_read_only() {
            return;
        }
        if tab.dirty() {
            self.force_reload_active_tab(win_idx);
        } else {
            self.schedule_reload_preserving_pos(window_id, tab.id);
        }
    }

    pub(super) fn run_external_keep(&mut self, win_idx: usize) {
        if self.windows[win_idx]
            .selected()
            .is_some_and(|tab| tab.unloaded().is_some())
        {
            self.open_file_without_draft(win_idx);
            return;
        }
        if let Some(tab) = self.windows[win_idx].selected_mut() {
            tab.keep_buffer();
        }
        self.windows[win_idx].notice = "Keeping current buffer".into();
        self.windows[win_idx].update_title();
        self.windows[win_idx].layout();
        self.schedule_autosave(win_idx);
    }

    pub(super) fn run_toggle_live_diagnostics(&mut self, win_idx: usize) {
        let enabled = !self.settings.live_diagnostics;
        self.set_live_diagnostics(win_idx, enabled);
    }

    pub(super) fn set_live_diagnostics(&mut self, win_idx: usize, enabled: bool) {
        self.settings.live_diagnostics = enabled;
        self.save_settings();
        if enabled {
            if let Some(win) = self.windows.get_mut(win_idx) {
                win.notice = "Live syntax diagnostics enabled".into();
            }
            if win_idx < self.windows.len() {
                self.run_validation_for_active(win_idx);
            }
        } else {
            self.validation_worker.cancel_current();
            for win in &mut self.windows {
                let prev_rail = win.chrome.edge_rail_width(win.hwnd);
                for tab in &mut win.tabs {
                    tab.validation = ValidationState::Idle;
                }
                win.sync_diagnostic_and_diff_overlays();
                if win.chrome.edge_rail_width(win.hwnd) != prev_rail {
                    win.layout();
                } else {
                    refresh(win.hwnd);
                }
            }
            self.schedule_all_stale_panes();
            if let Some(win) = self.windows.get_mut(win_idx) {
                win.notice = "Live syntax diagnostics disabled".into();
                refresh(win.hwnd);
            }
        }
    }

    pub(super) fn run_peek_modal(&mut self, win_idx: usize, action: Action) {
        let window = &self.windows[win_idx];
        let Some(tab) = window.selected() else {
            return;
        };
        if tab.unloaded().is_some() {
            return;
        }
        let hwnd = window.hwnd;
        let edit = window.active_edit();
        let text = editor::text(edit);
        let sel = editor::selection(edit);
        let s = search::utf16_to_byte(&text, sel.start);
        let e = search::utf16_to_byte(&text, sel.end);
        let target = edit_ops::peek_target(&text, s, e);

        let (title, result) = match action {
            Action::PeekTimestamp => (
                "Timestamp Peek",
                edit_ops::peek_timestamp_with_local(target, format_local_epoch),
            ),
            Action::PeekJwt => {
                let now_secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                (
                    "JWT Peek (Signature NOT Verified)",
                    edit_ops::peek_jwt_with_local(target, now_secs, |secs| {
                        format_local_epoch(secs, 0)
                    }),
                )
            }
            _ => return,
        };
        match result {
            Ok(body) => {
                self.deferred.push_back(ModalTask::Info {
                    hwnd,
                    title: title.into(),
                    text: body,
                });
            }
            Err(msg) => self.windows[win_idx].set_notice(msg),
        }
    }

    pub(super) fn run_info_modal(
        &mut self,
        win_idx: usize,
        title: &str,
        build: fn(&Self, usize) -> Option<String>,
    ) {
        let hwnd = self.windows[win_idx].hwnd;
        if let Some(text) = build(self, win_idx) {
            self.deferred.push_back(ModalTask::Info {
                hwnd,
                title: title.into(),
                text,
            });
        }
    }

    pub(super) fn run_format_on_save(&mut self, win_idx: usize) {
        self.format_on_save = !self.format_on_save;
        self.windows[win_idx].notice = if self.format_on_save {
            "Format on save enabled".into()
        } else {
            "Format on save disabled".into()
        };
        self.save_settings();
        refresh(self.windows[win_idx].hwnd);
    }

    pub(super) fn run_install_update(&mut self, win_idx: usize) {
        if self.installing_update {
            return;
        }
        if let Some(exe) = self.pending_relaunch_exe.clone() {
            let window_id = self.windows[win_idx].id;
            self.begin_update_restart(window_id, exe);
            return;
        }
        if let Some(info) = self.available_update.clone() {
            let window_id = self.windows[win_idx].id;
            let hwnd = self.windows[win_idx].hwnd;
            self.deferred.push_back(ModalTask::ConfirmUpdate {
                window_id,
                hwnd,
                info,
            });
        }
    }

    pub(super) fn set_update_channel(&mut self, win_idx: usize, action: Action) {
        use Action::*;
        let channel = if matches!(action, ChannelPreview) {
            UpdateChannel::Preview
        } else {
            UpdateChannel::Stable
        };
        if self.update_channel != channel {
            self.update_channel = channel;
            if !self.installing_update && self.pending_relaunch_exe.is_none() {
                self.available_update = None;
            }
            let id = self.windows[win_idx].id;
            self.windows[win_idx].notice =
                format!("Switched to {} update channel", channel.label());
            self.save_settings();
            self.refresh_all();
            self.start_update_check(id, false);
        }
    }

    pub(super) fn run_about(&mut self, win_idx: usize) {
        let hwnd = self.windows[win_idx].hwnd;
        self.deferred.push_back(ModalTask::Info {
            hwnd,
            title: "About Lightpad".into(),
            text: format!(
                "Lightpad v{}\nA native Windows text editor built with Rust.\n\nFiles above 8 MiB open in the read-only paged viewer.\nUpdates channel: {}",
                update::CURRENT_VERSION,
                self.update_channel.label()
            ),
        });
    }

    pub(super) fn clipboard_command(&mut self, win_idx: usize, action: Action) {
        use Action::*;
        let window = &mut self.windows[win_idx];
        let Some(tab) = window.selected() else { return };
        let tab_edit = tab.edit;
        let edit = window.active_edit();
        let viewing = tab.is_read_only();
        let preview = window.preview;
        let mut edited = false;
        match action {
            Undo | Redo if !viewing => {
                let command = if matches!(action, Undo) {
                    EM_UNDO
                } else {
                    editor::REDO
                };
                let view = editor::view_state(tab_edit);
                let (ret, seen) = probe_en_change(tab_edit, || message(tab_edit, command, 0, 0));
                if ret != 0 || seen {
                    window.restore_default_ink();
                    let change = self.on_editor_changed(win_idx, tab_edit);
                    if edit != tab_edit {
                        // The caret goes to the undone edit in the focused pane.
                        let caret = editor::selection(tab_edit);
                        editor::select(edit, caret.start, caret.end, true);
                        editor::restore_view(tab_edit, &view, change);
                    }
                    return;
                }
            }
            Cut if !viewing => {
                let (_, seen) = probe_en_change(edit, || message(edit, WM_CUT, 0, 0));
                edited = seen;
            }
            Copy | PreviewCopy => {
                let target = if matches!(action, PreviewCopy) {
                    if preview.is_null() {
                        return;
                    }
                    preview
                } else {
                    edit
                };
                let (selected_chars, cursor_count) = editor::selection_copy_stats(target);
                if selected_chars > 0 {
                    let seq_before = unsafe { GetClipboardSequenceNumber() };
                    message(target, WM_COPY, 0, 0);
                    let seq_after = unsafe { GetClipboardSequenceNumber() };
                    if seq_after != seq_before {
                        let cursors = if matches!(action, PreviewCopy) {
                            1
                        } else {
                            cursor_count
                        };
                        self.windows[win_idx]
                            .show_toast(format_copy_toast(selected_chars, cursors));
                    }
                }
            }
            Paste if !viewing => {
                let (_, seen) = probe_en_change(edit, || editor::paste_plain_text(edit));
                edited = seen;
            }
            Delete if !viewing => {
                let (_, seen) = probe_en_change(edit, || message(edit, WM_CLEAR, 0, 0));
                edited = seen;
            }
            SelectAll => editor::select(edit, 0, -1, false),
            PreviewSelectAll if !preview.is_null() => editor::select(preview, 0, -1, false),
            _ => {}
        }
        if edited {
            self.on_editor_changed(win_idx, edit);
        } else if let Some(win) = self.windows.get(win_idx) {
            win.update_title();
        }
    }

    pub(super) fn turn_page(&mut self, win_idx: usize, action: Action) {
        use Action::*;
        let window = &mut self.windows[win_idx];
        let active = window.active;
        let Some(Tab {
            mode:
                Mode::View {
                    bom,
                    start,
                    end,
                    total,
                    back,
                    ..
                },
            ..
        }) = window.selected()
        else {
            return;
        };
        let (next, direction) = if matches!(action, NextPage) {
            ((*end < *total).then_some(*end), PageMove::Next)
        } else {
            let before = back
                .back()
                .copied()
                .or_else(|| (*start > *bom).then_some(start.saturating_sub(PAGE_BYTES)));
            (before, PageMove::Previous)
        };
        if let Some(next) = next {
            self.open_page(win_idx, active, next, PageThen::Turn(direction));
        }
    }

    pub(super) fn edit_action(&mut self, win_idx: usize, action: Action) {
        use Action::*;
        let window = &mut self.windows[win_idx];
        let Some(tab) = window.selected() else { return };
        let viewing = tab.is_read_only();
        match action {
            Undo | Redo | Cut | Copy | Paste | Delete | SelectAll | PreviewCopy
            | PreviewSelectAll => {
                self.clipboard_command(win_idx, action);
            }
            Find => window.show_panel(Panel::Find),
            Replace if !viewing => window.show_panel(Panel::Replace),
            GoTo => window.show_panel(Panel::GoTo),
            Wrap | ZoomIn | ZoomOut | ZoomReset => {
                let followed = window.follows_end();
                match action {
                    Wrap => {
                        window.wrap = !window.wrap;
                        window.auto_wrap = false;
                    }
                    ZoomIn => window.zoom = (window.zoom + 10).min(250),
                    ZoomOut => window.zoom = (window.zoom.saturating_sub(10)).max(50),
                    ZoomReset => window.zoom = 100,
                    _ => {}
                }
                for edit in window.editors() {
                    editor::set_view(edit, window.wrap, window.zoom);
                }
                window.keep_following(followed);
                if !window.preview.is_null() {
                    editor::set_view(window.preview, true, window.zoom);
                }
                window.update_preview(false);
                let hwnd = window.hwnd;
                self.save_settings();
                refresh(hwnd);
            }
            ToggleLineNumbers => {
                window.line_numbers = !window.line_numbers;
                if let Some(setting) = &mut window.distraction_free_backup {
                    *setting = window.line_numbers;
                }
                window.notice = if window.line_numbers {
                    "Line numbers enabled".into()
                } else {
                    "Line numbers hidden".into()
                };
                window.layout();
                self.save_settings();
            }
            ToggleWhitespace => {
                let win = &mut self.windows[win_idx];
                win.visual_aids.show_whitespace = !win.visual_aids.show_whitespace;
                let aids = win.visual_aids;
                for edit in win.editors() {
                    editor::set_visual_aids(edit, aids);
                }
                win.notice = if aids.show_whitespace {
                    "Whitespace markers shown".into()
                } else {
                    "Whitespace markers hidden".into()
                };
                refresh(win.hwnd);
                self.save_settings();
            }
            ToggleHighlightCurrentLine => {
                let win = &mut self.windows[win_idx];
                win.visual_aids.highlight_current_line = !win.visual_aids.highlight_current_line;
                let aids = win.visual_aids;
                for edit in win.editors() {
                    editor::set_visual_aids(edit, aids);
                }
                refresh(win.hwnd);
                self.save_settings();
            }
            ToggleDistractionFree => {
                let win = &mut self.windows[win_idx];
                let entering = !win.chrome.is_distraction_free();
                if entering {
                    win.distraction_free_backup = Some(win.line_numbers);
                    win.line_numbers = false;
                    win.show_panel(Panel::Hidden);
                    win.chrome.set_distraction_free(true);
                    win.notice = "Distraction-free mode (press F11 to exit)".into();
                } else {
                    if let Some(prev_lines) = win.distraction_free_backup.take() {
                        win.line_numbers = prev_lines;
                    }
                    win.chrome.set_distraction_free(false);
                    win.notice.clear();
                }
                win.layout();
                refresh(win.hwnd);
            }
            JumpMatchingBracket => {
                if !editor::jump_matching_bracket(self.windows[win_idx].active_edit()) {
                    self.windows[win_idx].notice = "No matching bracket at cursor".into();
                    refresh(self.windows[win_idx].hwnd);
                }
            }
            ToggleAlwaysOnTop => {
                window.always_on_top = !window.always_on_top;
                window.apply_always_on_top();
                window.notice = if window.always_on_top {
                    "Always on top enabled".into()
                } else {
                    "Always on top disabled".into()
                };
                let hwnd = window.hwnd;
                self.save_settings();
                refresh(hwnd);
            }
            ToggleSyntax => {
                let followed = window.follows_end();
                window.syntax_highlight = !window.syntax_highlight;
                let enabled = window.syntax_highlight;
                let dark = window.dark;
                for tab in window.tabs.iter_mut().filter(|tab| !tab.edit.is_null()) {
                    highlight_tab_now(tab, enabled, dark);
                }
                window.highlight_clone();
                window.keep_following(followed);
                window.notice = if enabled {
                    "Syntax highlighting enabled".into()
                } else {
                    "Syntax highlighting disabled".into()
                };
                let hwnd = window.hwnd;
                self.save_settings();
                refresh(hwnd);
            }
            NextPage | PrevPage => {
                self.turn_page(win_idx, action);
            }
            _ => {}
        }
    }
}

impl App {
    pub(super) fn action(&mut self, win_idx: usize, action: Action) {
        #[cfg(test)]
        if let Some(actions) = &mut self.test_hooks.actions {
            actions.push(action);
            return;
        }
        use Action::*;
        let active = self.windows[win_idx].active;
        match action {
            New => {
                self.new_tab(win_idx, None);
            }
            NewWindow => {
                self.new_window(true, None);
            }
            Open => {
                let window_id = self.windows[win_idx].id;
                let hwnd = self.windows[win_idx].hwnd;
                self.deferred
                    .push_back(ModalTask::OpenDialog { window_id, hwnd });
            }
            Save | SaveAs | ConflictSaveCopy => self.run_save(win_idx, action),
            CloseTab => self.queue_close_tab(win_idx, active),
            CloseOtherTabs => self.close_other_tabs(win_idx),
            CloseTabsRight => self.close_tabs_right(win_idx),
            ReopenClosedTab => self.reopen_closed_tab(win_idx),
            CopyPath => self.run_copy_path(win_idx),
            RevealInExplorer => self.run_reveal_in_explorer(win_idx),
            Exit => {
                if self.keeps_session() {
                    self.exit_app();
                } else {
                    self.queue_close_window(win_idx);
                }
            }
            ToggleRestoreSession => self.run_toggle_restore_session(win_idx),
            RegisterFileTypes => self.run_register_file_types(win_idx),
            OpenDefaultApps => self.run_open_default_apps(win_idx),
            ToggleContextMenu => self.run_toggle_context_menu(win_idx),
            UnregisterFileTypes => self.run_unregister_file_types(win_idx),
            Detach => {
                if self.windows[win_idx].selected().is_some() {
                    self.detach(win_idx, active, None);
                }
            }
            NextMatch | PrevMatch => self.find(win_idx, matches!(action, NextMatch)),
            AddNextOccurrence | SkipOccurrence | SelectAllOccurrences | RemoveLastCursor => {
                self.run_occurrence_cursor(win_idx, action)
            }
            SplitEditor => self.run_split_editor(win_idx),
            SplitWithTab => self.queue_picker(win_idx, PickerKind::SplitTab),
            CompareWithTab => self.run_compare_with_tab(win_idx),
            FollowFile => self.toggle_follow(win_idx),
            NextDiff => self.step_diff(win_idx, DiffStep::Next),
            PrevDiff => self.step_diff(win_idx, DiffStep::Previous),
            ToggleCompareIgnoreWhitespace => self.toggle_compare_ignore_whitespace(win_idx),
            CloseSplit => {
                let win = &mut self.windows[win_idx];
                win.set_split(SplitMode::None);
                win.set_notice("Split view closed");
            }
            ToggleMarkdownPreview => self.run_toggle_markdown_preview(win_idx),
            ToggleInSelection => self.run_toggle_in_selection(win_idx),
            DocumentOutline => self.queue_picker(win_idx, PickerKind::Outline),
            NavigateBack => self.navigate_history(win_idx, false),
            NavigateForward => self.navigate_history(win_idx, true),
            GoToLastEdit => self.go_to_last_edit(win_idx),
            TogglePinTab => self.run_toggle_pin_tab(win_idx),
            CommandPalette => self.queue_picker(win_idx, PickerKind::Commands),
            QuickSwitchTab => self.queue_picker(win_idx, PickerKind::Tabs),
            ToggleWholeWord => {
                self.toggle_search_option(win_idx, SearchOptionKind::WholeWord, false)
            }
            ToggleRegex => self.toggle_search_option(win_idx, SearchOptionKind::Regex, true),
            ToggleMultiline => {
                self.toggle_search_option(win_idx, SearchOptionKind::Multiline, true)
            }
            FindAll => self.run_find_all(win_idx, false),
            FindAllTabs => self.run_find_all(win_idx, true),
            FindInFolder => self.run_find_in_folder(win_idx),
            FilterLines => self.run_filter_lines(win_idx, false),
            FilterLinesInvert => self.run_filter_lines(win_idx, true),
            AddCursorAbove | AddCursorBelow => self.run_add_cursor_vertical(win_idx, action),
            DuplicateLine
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
            | YamlToJson => self.run_text_transform(win_idx, action),
            PeekTimestamp | PeekJwt => self.run_peek_modal(win_idx, action),
            FindNextFromSelection | FindPrevFromSelection => {
                let forward = matches!(action, FindNextFromSelection);
                self.find_from_selection(win_idx, forward);
            }
            Reload | ExternalReload
                if self.windows[win_idx]
                    .selected()
                    .is_some_and(|tab| tab.unloaded().is_some()) =>
            {
                let window = &mut self.windows[win_idx];
                window.ensure_loaded(window.active);
                window.show_tab(window.active, window.split_left);
            }
            Reload => self.run_reload(win_idx),
            ExternalReload => self.run_external_reload(win_idx),
            ExternalKeep => self.run_external_keep(win_idx),
            ConflictReload => self.force_reload_active_tab(win_idx),
            ConflictKeep => {
                if let Some(tab) = self.windows[win_idx].selected_mut() {
                    tab.keep_buffer();
                }
                self.windows[win_idx].notice = "Keeping draft".into();
                self.windows[win_idx].update_title();
                self.windows[win_idx].layout();
                self.schedule_autosave(win_idx);
            }
            Format => self.format(win_idx, false),
            MinifyJson => self.format(win_idx, true),
            ValidateDocument => self.validate_active_document_explicit(win_idx),
            ToggleLiveDiagnostics => self.run_toggle_live_diagnostics(win_idx),
            DocumentInfo => self.run_info_modal(win_idx, "Document Info", Self::document_info_text),
            WordCount => self.run_info_modal(win_idx, "Word Count", Self::word_count_text),
            InsertDateTime => {
                self.insert_date_time(win_idx);
            }
            IndentSpaces2 | IndentSpaces4 | IndentTabs => {
                let (indent, notice) = match action {
                    IndentSpaces2 => (Indent::Spaces2, "Indent set to 2 spaces"),
                    IndentSpaces4 => (Indent::Spaces4, "Indent set to 4 spaces"),
                    _ => (Indent::Tabs, "Indent set to tabs"),
                };
                self.format_options.indent = indent;
                self.save_settings();
                self.windows[win_idx].set_notice(notice);
            }
            FormatOnSave => self.run_format_on_save(win_idx),
            ThemeSystem | ThemeLight | ThemeDark => {
                let (mode, notice) = match action {
                    ThemeSystem => (ThemeMode::System, "Theme set to Follow Windows"),
                    ThemeLight => (ThemeMode::Light, "Theme set to Light (Warm Paper)"),
                    _ => (ThemeMode::Dark, "Theme set to Dark (Charcoal)"),
                };
                self.set_theme_mode(mode);
                self.windows[win_idx].set_notice(notice);
            }
            CheckUpdates => {
                let id = self.windows[win_idx].id;
                self.check_updates(id);
            }
            InstallUpdate => self.run_install_update(win_idx),
            ChannelStable | ChannelPreview => self.set_update_channel(win_idx, action),
            About => self.run_about(win_idx),
            Preferences => {
                let window_id = self.windows[win_idx].id;
                self.deferred
                    .push_back(ModalTask::ShowPreferences { window_id });
            }
            _ => self.edit_action(win_idx, action),
        }
    }

    pub(super) fn press_banner_button(&mut self, win_idx: usize, hit: Hit) -> bool {
        match hit {
            Hit::CancelOp => self.cancel_active_operation(win_idx),
            Hit::ViewPrev => self.action(win_idx, Action::PrevPage),
            Hit::ViewNext => self.action(win_idx, Action::NextPage),
            Hit::ViewJump => self.action(win_idx, Action::GoTo),
            Hit::ViewPretty => self.toggle_view_pretty(win_idx),
            Hit::ViewWrap => self.action(win_idx, Action::Wrap),
            Hit::ConflictReload => self.action(win_idx, Action::ConflictReload),
            Hit::ConflictSaveCopy => self.action(win_idx, Action::ConflictSaveCopy),
            Hit::ConflictKeep => self.action(win_idx, Action::ConflictKeep),
            Hit::ExternalReload => self.action(win_idx, Action::ExternalReload),
            Hit::ExternalKeep => self.action(win_idx, Action::ExternalKeep),
            Hit::RecoveryDiscard => self.discard_preserved_recovery(win_idx),
            Hit::RecoveryOpen => self.open_preserved_drafts(win_idx),
            Hit::RecoveryDismiss => self.dismiss_recovery_banner(win_idx),
            _ => return false,
        }
        true
    }
}
