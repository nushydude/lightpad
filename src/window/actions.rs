//! The menu and keyboard commands that take more than a few lines.

use super::*;

impl App {
    pub(super) fn run_save(&mut self, index: usize, action: Action) {
        use Action::*;
        if let Some(tab) = self.windows[index].selected() {
            if !tab.viewing() {
                let window_id = self.windows[index].id;
                let tab_id = tab.id;
                self.deferred.push_back(ModalTask::SaveFlow {
                    window_id,
                    tab_id,
                    save_as: matches!(action, SaveAs),
                    then: AfterSave::None,
                });
            }
        }
    }

    pub(super) fn run_copy_path(&mut self, index: usize) {
        let hwnd = self.windows[index].hwnd;
        if let Some(path) = self.windows[index]
            .selected()
            .and_then(|t| t.path.as_ref())
            .map(|p| p.to_string_lossy().into_owned())
        {
            if copy_to_clipboard(hwnd, &path) {
                self.windows[index].notice = "File path copied to clipboard".into();
                self.windows[index].show_toast("✓ Copied file path");
                refresh(hwnd);
            }
        }
    }

    pub(super) fn run_reveal_in_explorer(&mut self, index: usize) {
        if let Some(path) = self.windows[index]
            .selected()
            .and_then(|t| t.path.as_ref())
            .cloned()
        {
            let worker = self.worker();
            let window = self.windows[index].id;
            // A dead share can take minutes.
            thread::spawn(move || {
                if !shell_assoc::reveal_in_explorer(&path) {
                    worker.send(Job::RevealFailed { window, path });
                }
            });
        }
    }

    pub(super) fn run_toggle_restore_session(&mut self, index: usize) {
        self.settings.restore_session = !self.settings.restore_session;
        self.save_settings();
        if self.settings.restore_session {
            let _ = self.snapshot_session();
            self.windows[index].notice = if self.keeps_session() {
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
                for tab in &mut win.tabs {
                    if tab.unloaded().is_some() {
                        continue;
                    }
                    tab.draft_id = None;
                    tab.disk_conflict = false;
                }
            }
            self.autosave_alert = None;
            self.autosave_retry = None;
            self.sync_recovery_banner();
            self.windows[index].notice = "Session & draft restore disabled".into();
        }
        refresh(self.windows[index].hwnd);
    }

    pub(super) fn run_register_file_types(&mut self, index: usize) {
        let hwnd = self.windows[index].hwnd;
        match std::env::current_exe() {
            Ok(exe) => match shell_assoc::register_file_types(&exe) {
                Ok(()) => {
                    let opened = shell_assoc::open_default_apps_settings(hwnd);
                    self.windows[index].notice = if opened {
                        "Registered 15 file types & icons — choose defaults in Windows Settings"
                            .into()
                    } else {
                        "Registered 15 file types & icons in Windows (open Settings → Default apps to set defaults)".into()
                    };
                    refresh(hwnd);
                }
                Err(err) => alert(hwnd, &err),
            },
            Err(err) => alert(hwnd, &format!("Couldn't locate lightpad.exe: {err}")),
        }
    }

    pub(super) fn run_open_default_apps(&mut self, index: usize) {
        let hwnd = self.windows[index].hwnd;
        if let Ok(exe) = std::env::current_exe() {
            if matches!(
                shell_assoc::registration_state(&exe),
                RegistrationState::Unregistered
            ) {
                if let Err(err) = shell_assoc::register_file_types(&exe) {
                    alert(hwnd, &err);
                    return;
                }
            }
        }
        if shell_assoc::open_default_apps_settings(hwnd) {
            self.windows[index].notice = "Opened Windows Default Apps for Lightpad".into();
        } else {
            alert(
                hwnd,
                "Couldn't open Windows Default Apps. Open Settings → Apps → Default apps manually.",
            );
        }
        refresh(hwnd);
    }

    pub(super) fn run_toggle_context_menu(&mut self, index: usize) {
        let hwnd = self.windows[index].hwnd;
        let enable = !shell_assoc::is_context_menu_enabled();
        match std::env::current_exe() {
            Ok(exe) => match shell_assoc::set_context_menu(enable, &exe) {
                Ok(()) => {
                    self.windows[index].notice = if enable {
                        "Added \"Open with Lightpad\" to Explorer right-click menu".into()
                    } else {
                        "Removed \"Open with Lightpad\" from Explorer right-click menu".into()
                    };
                    refresh(hwnd);
                }
                Err(err) => alert(hwnd, &err),
            },
            Err(err) => alert(hwnd, &format!("Couldn't locate lightpad.exe: {err}")),
        }
    }

    pub(super) fn run_unregister_file_types(&mut self, index: usize) {
        let hwnd = self.windows[index].hwnd;
        match shell_assoc::unregister_file_types() {
            Ok(()) => {
                self.windows[index].notice = "Removed Lightpad file type registrations".into();
                refresh(hwnd);
            }
            Err(err) => alert(hwnd, &err),
        }
    }

    pub(super) fn run_add_next_occurrence(&mut self, index: usize, action: Action) {
        use Action::*;
        let window = &mut self.windows[index];
        if window.selected().is_none_or(Tab::viewing) {
            return;
        }
        let edit = window.active_edit();
        let (outcome, count) = match action {
            AddNextOccurrence => editor::add_next_occurrence(edit),
            SkipOccurrence => editor::skip_occurrence(edit),
            SelectAllOccurrences => editor::select_all_occurrences(edit),
            _ => (Outcome::Moved, editor::remove_last_cursor(edit)),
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

    pub(super) fn run_split_editor(&mut self, index: usize) {
        let win = &mut self.windows[index];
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

    pub(super) fn run_compare_with_tab(&mut self, index: usize) {
        let win = &self.windows[index];
        if win.tabs.len() < 2 {
            self.windows[index].notice = "Open at least two tabs to compare".into();
            refresh(self.windows[index].hwnd);
            return;
        }
        if win.tabs.len() == 2 {
            let active_id = win.selected().map(|t| t.id);
            if let Some(other) = win.tabs.iter().find(|t| Some(t.id) != active_id) {
                let right_id = other.id;
                self.start_compare_with_tab(index, right_id);
            }
            return;
        }
        let window_id = win.id;
        self.deferred.push_back(ModalTask::ShowPicker {
            window_id,
            kind: PickerKind::CompareTab,
        });
    }

    pub(super) fn run_toggle_markdown_preview(&mut self, index: usize) {
        let window = &mut self.windows[index];
        window.markdown_preview = !window.markdown_preview;
        let markdown_tab = window
            .selected()
            .is_some_and(|t| !t.viewing() && t.language == Language::Markdown);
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

    pub(super) fn run_toggle_in_selection(&mut self, index: usize) {
        let win = &mut self.windows[index];
        let edit = win.active_edit();
        if let Some(tab) = win.selected_mut() {
            if tab.viewing() {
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
        refresh(self.windows[index].hwnd);
        self.live_search(index);
    }

    pub(super) fn run_toggle_pin_tab(&mut self, index: usize) {
        let win = &mut self.windows[index];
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
        refresh(win.hwnd);
        self.schedule_autosave(index);
    }

    pub(super) fn run_toggle_whole_word(&mut self, index: usize) {
        let win = &mut self.windows[index];
        if let Some(tab) = win.selected_mut() {
            tab.search.whole_word = !tab.search.whole_word;
            let checked = tab.search.whole_word;
            message(
                win.controls.whole_word,
                BM_SETCHECK,
                usize::from(checked),
                0,
            );
        }
        self.live_search(index);
    }

    pub(super) fn run_toggle_regex(&mut self, index: usize) {
        let win = &mut self.windows[index];
        let Some(tab) = win.selected_mut() else {
            return;
        };
        tab.search.use_regex = !tab.search.use_regex;
        let checked = tab.search.use_regex;
        message(win.controls.regex, BM_SETCHECK, usize::from(checked), 0);
        win.update_panel_hint();
        if win.panel() == Panel::Hidden {
            win.show_panel(Panel::Find);
        } else {
            refresh(win.hwnd);
        }
    }

    pub(super) fn run_toggle_multiline(&mut self, index: usize) {
        let win = &mut self.windows[index];
        let Some(tab) = win.selected_mut() else {
            return;
        };
        tab.search.multiline = !tab.search.multiline;
        let checked = tab.search.multiline;
        message(win.controls.multiline, BM_SETCHECK, usize::from(checked), 0);
        win.update_panel_hint();
        if win.panel() == Panel::Hidden {
            win.show_panel(Panel::Find);
        } else {
            win.layout();
        }
    }

    pub(super) fn run_find_all(&mut self, index: usize) {
        let win = &mut self.windows[index];
        if matches!(win.panel(), Panel::Hidden | Panel::GoTo) || win.query_text().is_empty() {
            win.show_panel(Panel::Find);
        }
        if !self.windows[index].query_text().is_empty() {
            self.find_all(index);
        }
    }

    pub(super) fn run_find_all_tabs(&mut self, index: usize) {
        let win = &mut self.windows[index];
        if matches!(win.panel(), Panel::Hidden | Panel::GoTo) || win.query_text().is_empty() {
            win.show_panel(Panel::Find);
        }
        if !self.windows[index].query_text().is_empty() {
            self.find_all_tabs(index);
        }
    }

    pub(super) fn run_add_cursor_above(&mut self, index: usize, action: Action) {
        use Action::*;
        let up = matches!(action, AddCursorAbove);
        let Some(tab) = self.windows[index].selected() else {
            return;
        };
        if tab.viewing() {
            return;
        }
        let count = editor::add_cursor_vertical(self.windows[index].active_edit(), up);
        self.windows[index].notice = if count > 1 {
            format!("{count} cursors active — Esc to exit")
        } else {
            "Already at document boundary".into()
        };
        refresh(self.windows[index].hwnd);
    }

    pub(super) fn run_to_lowercase(&mut self, index: usize, action: Action) {
        use Action::*;
        let window = &self.windows[index];
        let Some((lang, viewing)) = window.selected().map(|t| (t.language, t.viewing())) else {
            return;
        };
        let edit = window.active_edit();
        if viewing {
            return;
        }
        let text = editor::text(edit);
        let sel = editor::selection(edit);
        let s = search::utf16_to_byte(&text, sel.start);
        let e = search::utf16_to_byte(&text, sel.end);
        match action {
            DuplicateLine => {
                let (out, ns, ne) = edit_ops::duplicate_line_or_selection(&text, s, e);
                self.apply_edit_transform(index, None, out, ns, ne);
            }
            DeleteLine => {
                let (out, ns, ne) = edit_ops::delete_lines(&text, s, e);
                self.apply_edit_transform(index, None, out, ns, ne);
            }
            InsertLineBelow | InsertLineAbove => {
                let above = matches!(action, InsertLineAbove);
                let (out, ns, ne) =
                    edit_ops::insert_blank_line(&text, sel_pos_for_insert(s, e, above), above);
                self.apply_edit_transform(index, None, out, ns, ne);
            }
            SelectLine => {
                let (ns, ne) = edit_ops::select_expand_line(&text, s, e);
                let u_start = search::byte_to_utf16(&text, ns);
                let u_end = search::byte_to_utf16(&text, ne);
                editor::clear_cursors(edit);
                editor::select(edit, u_start, u_end, true);
                refresh(self.windows[index].hwnd);
            }
            IndentLines | OutdentLines => {
                let indent_str = match self.format_options.indent {
                    Indent::Spaces2 => "  ",
                    Indent::Spaces4 => "    ",
                    Indent::Tabs => "\t",
                };
                let outdent = matches!(action, OutdentLines);
                if let Some((out, ns, ne)) =
                    edit_ops::indent_lines(&text, s, e, indent_str, outdent)
                {
                    self.apply_edit_transform(index, None, out, ns, ne);
                }
            }
            MoveLineUp | MoveLineDown => {
                if let Some((out, ns, ne)) =
                    edit_ops::move_lines(&text, s, e, matches!(action, MoveLineUp))
                {
                    self.apply_edit_transform(index, None, out, ns, ne);
                }
            }
            ToggleComment => {
                if let Some((out, ns, ne)) = edit_ops::toggle_comment(&text, s, e, lang) {
                    self.apply_edit_transform(index, None, out, ns, ne);
                } else {
                    self.windows[index].notice =
                        format!("Line comments are not defined for {}", lang.label());
                    refresh(self.windows[index].hwnd);
                }
            }
            SortLinesAsc | SortLinesDesc => {
                let desc = matches!(action, SortLinesDesc);
                let (out, ns, ne) = edit_ops::sort_lines(&text, s, e, desc);
                self.apply_edit_transform(
                    index,
                    Some(if desc {
                        "Sorted lines (Z → A)".into()
                    } else {
                        "Sorted lines (A → Z)".into()
                    }),
                    out,
                    ns,
                    ne,
                );
            }
            SortLinesNaturalAsc | SortLinesNaturalDesc => {
                let desc = matches!(action, SortLinesNaturalDesc);
                let (out, ns, ne) = edit_ops::sort_lines_natural(&text, s, e, desc);
                self.apply_edit_transform(
                    index,
                    Some(if desc {
                        "Sorted lines naturally (10 → 1)".into()
                    } else {
                        "Sorted lines naturally (1 → 10)".into()
                    }),
                    out,
                    ns,
                    ne,
                );
            }
            ReverseLines => {
                let (out, ns, ne) = edit_ops::reverse_lines(&text, s, e);
                self.apply_edit_transform(index, Some("Reversed line order".into()), out, ns, ne);
            }
            RemoveEmptyLines => {
                let (out, removed, ns, ne) = edit_ops::remove_empty_lines(&text, s, e);
                if removed == 0 {
                    self.windows[index].notice = "No empty lines found".into();
                    refresh(self.windows[index].hwnd);
                } else {
                    self.apply_edit_transform(
                        index,
                        Some(format!(
                            "Removed {removed} empty line{}",
                            if removed == 1 { "" } else { "s" }
                        )),
                        out,
                        ns,
                        ne,
                    );
                }
            }
            DeduplicateLines => {
                let (out, removed, ns, ne) = edit_ops::deduplicate_lines(&text, s, e);
                if removed == 0 {
                    self.windows[index].notice = "No duplicate lines found".into();
                    refresh(self.windows[index].hwnd);
                } else {
                    self.apply_edit_transform(
                        index,
                        Some(format!(
                            "Removed {removed} duplicate line{}",
                            if removed == 1 { "" } else { "s" }
                        )),
                        out,
                        ns,
                        ne,
                    );
                }
            }
            TrimTrailingWhitespace => {
                let (out, count) = edit_ops::trim_trailing_whitespace(&text);
                if count == 0 {
                    self.windows[index].notice = "No trailing whitespace found".into();
                    refresh(self.windows[index].hwnd);
                } else {
                    let clamped = s.min(out.len());
                    self.apply_edit_transform(
                        index,
                        Some(format!(
                            "Trimmed trailing whitespace on {count} line{}",
                            if count == 1 { "" } else { "s" }
                        )),
                        out,
                        clamped,
                        clamped,
                    );
                }
            }
            ToUppercase | ToLowercase => {
                let upper = matches!(action, ToUppercase);
                let (out, ns, ne) = edit_ops::transform_case(&text, s, e, upper);
                self.apply_edit_transform(index, None, out, ns, ne);
            }
            _ => {}
        }
    }

    pub(super) fn run_reload(&mut self, index: usize) {
        let hwnd = self.windows[index].hwnd;
        let window_id = self.windows[index].id;
        let (has_path, is_conflict, is_dirty, is_searching, tab_id) =
            match self.windows[index].selected() {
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
            self.force_reload_active_tab(index);
        } else if is_dirty {
            self.push_alert(hwnd, "Save your changes before reloading this tab.");
        } else if !is_searching {
            self.schedule_reload_preserving_pos(window_id, tab_id);
        }
    }

    pub(super) fn run_external_reload(&mut self, index: usize) {
        let window_id = self.windows[index].id;
        let Some(tab) = self.windows[index].selected() else {
            return;
        };
        if tab.path.is_none() || tab.viewing() {
            return;
        }
        if tab.dirty() {
            self.force_reload_active_tab(index);
        } else {
            self.schedule_reload_preserving_pos(window_id, tab.id);
        }
    }

    pub(super) fn run_external_keep(&mut self, index: usize) {
        if self.windows[index]
            .selected()
            .is_some_and(|tab| tab.unloaded().is_some())
        {
            self.open_file_without_draft(index);
            return;
        }
        if let Some(tab) = self.windows[index].selected_mut() {
            tab.keep_buffer();
        }
        self.windows[index].notice = "Keeping current buffer".into();
        self.windows[index].update_title();
        self.windows[index].layout();
        self.schedule_autosave(index);
    }

    pub(super) fn run_conflict_save_copy(&mut self, index: usize) {
        if let Some(tab) = self.windows[index].selected() {
            if !tab.viewing() {
                let window_id = self.windows[index].id;
                let tab_id = tab.id;
                self.deferred.push_back(ModalTask::SaveFlow {
                    window_id,
                    tab_id,
                    save_as: true,
                    then: AfterSave::None,
                });
            }
        }
    }

    pub(super) fn run_toggle_live_diagnostics(&mut self, index: usize) {
        self.settings.live_diagnostics = !self.settings.live_diagnostics;
        let enabled = self.settings.live_diagnostics;
        self.save_settings();
        if enabled {
            self.windows[index].notice = "Live syntax diagnostics enabled".into();
            self.run_validation_for_active(index);
        } else {
            self.validation_worker.cancel_current();
            for win in &mut self.windows {
                for tab in &mut win.tabs {
                    tab.validation = ValidationState::Idle;
                }
            }
            self.windows[index].notice = "Live syntax diagnostics disabled".into();
            refresh(self.windows[index].hwnd);
        }
    }

    pub(super) fn run_document_info(&mut self, index: usize) {
        let hwnd = self.windows[index].hwnd;
        if let Some(text) = self.document_info_text(index) {
            self.deferred.push_back(ModalTask::Info {
                hwnd,
                title: "Document Info".into(),
                text,
            });
        }
    }

    pub(super) fn run_word_count(&mut self, index: usize) {
        let hwnd = self.windows[index].hwnd;
        if let Some(text) = self.word_count_text(index) {
            self.deferred.push_back(ModalTask::Info {
                hwnd,
                title: "Word Count".into(),
                text,
            });
        }
    }

    pub(super) fn run_format_on_save(&mut self, index: usize) {
        self.format_on_save = !self.format_on_save;
        self.windows[index].notice = if self.format_on_save {
            "Format on save enabled".into()
        } else {
            "Format on save disabled".into()
        };
        self.save_settings();
        refresh(self.windows[index].hwnd);
    }

    pub(super) fn run_install_update(&mut self, index: usize) {
        if let Some(info) = self.available_update.clone() {
            let window_id = self.windows[index].id;
            let hwnd = self.windows[index].hwnd;
            self.deferred.push_back(ModalTask::ConfirmUpdate {
                window_id,
                hwnd,
                info,
            });
        }
    }

    pub(super) fn run_channel_stable(&mut self, index: usize, action: Action) {
        use Action::*;
        let channel = if matches!(action, ChannelPreview) {
            UpdateChannel::Preview
        } else {
            UpdateChannel::Stable
        };
        if self.update_channel != channel {
            self.update_channel = channel;
            self.available_update = None;
            let id = self.windows[index].id;
            self.windows[index].notice = format!("Switched to {} update channel", channel.label());
            self.refresh_all();
            self.check_updates(id, false);
        }
    }

    pub(super) fn run_about(&mut self, index: usize) {
        let hwnd = self.windows[index].hwnd;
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

    pub(super) fn clipboard_command(&mut self, index: usize, action: Action) {
        use Action::*;
        let window = &mut self.windows[index];
        let Some(tab) = window.selected() else { return };
        let tab_edit = tab.edit;
        let edit = window.active_edit();
        let viewing = tab.viewing();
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
                    let change = self.on_editor_changed(index, tab_edit);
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
            Copy => {
                let (selected_chars, cursor_count) = editor::selection_copy_stats(edit);
                if selected_chars > 0 {
                    let seq_before = unsafe { GetClipboardSequenceNumber() };
                    message(edit, WM_COPY, 0, 0);
                    let seq_after = unsafe { GetClipboardSequenceNumber() };
                    if seq_after != seq_before {
                        self.windows[index]
                            .show_toast(format_copy_toast(selected_chars, cursor_count));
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
            PreviewCopy => {
                let (selected_chars, _) = editor::selection_copy_stats(preview);
                if selected_chars > 0 {
                    let seq_before = unsafe { GetClipboardSequenceNumber() };
                    message(preview, WM_COPY, 0, 0);
                    let seq_after = unsafe { GetClipboardSequenceNumber() };
                    if seq_after != seq_before {
                        self.windows[index].show_toast(format_copy_toast(selected_chars, 1));
                    }
                }
            }
            PreviewSelectAll => editor::select(preview, 0, -1, false),
            _ => {}
        }
        if edited {
            self.on_editor_changed(index, edit);
        } else if let Some(win) = self.windows.get(index) {
            win.update_title();
        }
    }

    pub(super) fn next_page_command(&mut self, index: usize, action: Action) {
        use Action::*;
        let window = &mut self.windows[index];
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
            self.open_page(index, active, next, PageThen::Turn(direction));
        }
    }

    pub(super) fn edit_action(&mut self, index: usize, action: Action) {
        use Action::*;
        let window = &mut self.windows[index];
        let Some(tab) = window.selected() else { return };
        let viewing = tab.viewing();
        match action {
            Undo | Redo | Cut | Copy | Paste | Delete | SelectAll | PreviewCopy
            | PreviewSelectAll => {
                self.clipboard_command(index, action);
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
                editor::set_view(window.preview, true, window.zoom);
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
                let win = &mut self.windows[index];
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
            }
            ToggleHighlightCurrentLine => {
                let win = &mut self.windows[index];
                win.visual_aids.highlight_current_line = !win.visual_aids.highlight_current_line;
                let aids = win.visual_aids;
                for edit in win.editors() {
                    editor::set_visual_aids(edit, aids);
                }
                refresh(win.hwnd);
            }
            ToggleDistractionFree => {
                let win = &mut self.windows[index];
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
                if !editor::jump_matching_bracket(self.windows[index].active_edit()) {
                    self.windows[index].notice = "No matching bracket at cursor".into();
                    refresh(self.windows[index].hwnd);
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
                self.next_page_command(index, action);
            }
            _ => {}
        }
    }
}
