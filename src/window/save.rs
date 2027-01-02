//! File save staging, conflict/encoding policy checks, atomic commits, and encoding/EOL actions.

use super::*;

/// Computes the updated `(language, language_locked)` when saving a tab to `new_path`.
///
/// Saving to the same target keeps the current language state. When saving to a new target:
/// - Known non-plain extensions switch to and lock that language.
/// - Explicit plain-text extensions (`.txt`, `.log`, `.ini`, `.cfg`, `.conf`, `.env`, `.csv`)
///   reset to `Language::Plain` (unlocked) unless manually locked on a file that already had the
///   exact same extension.
/// - Unknown or extensionless targets preserve a manually locked language only for untitled tabs
///   or when the extension did not change; otherwise reset to `Language::Plain` (unlocked).
pub(super) fn language_after_save(
    current_path: Option<&Path>,
    current_language: Language,
    current_locked: bool,
    new_path: &Path,
    same_target: bool,
) -> (Language, bool) {
    if same_target {
        return (current_language, current_locked);
    }
    let by_ext = Language::detect(new_path);
    if by_ext != Language::Plain {
        return (by_ext, true);
    }
    let ext = new_path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    let prev_ext = current_path
        .and_then(Path::extension)
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase);
    let is_explicit_plain = matches!(
        ext.as_deref(),
        Some("txt" | "log" | "ini" | "cfg" | "conf" | "env" | "csv")
    );
    if is_explicit_plain {
        if current_locked && current_path.is_some() && prev_ext == ext {
            (current_language, true)
        } else {
            (Language::Plain, false)
        }
    } else if current_locked && (current_path.is_none() || prev_ext == ext) {
        (current_language, true)
    } else {
        (Language::Plain, false)
    }
}

/// A save whose target is settled.
#[derive(Clone)]
pub(super) struct PendingSave {
    pub(super) window_id: u64,
    pub(super) tab_id: u64,
    pub(super) path: PathBuf,
    /// The state of the file that may be overwritten, if the user was asked.
    pub(super) confirmed: Option<Stamp>,
    pub(super) then: AfterSave,
}

/// The text of a tab on its way to the disk.
pub(super) struct StagedSave {
    pub(super) body: String,
    /// Set if formatting changes the text.
    pub(super) formatted: Option<String>,
    /// Why the text was not formatted although it should be.
    pub(super) skipped: Option<&'static str>,
}

impl StagedSave {
    pub(super) fn plain(body: String) -> Self {
        Self {
            body,
            formatted: None,
            skipped: None,
        }
    }

    pub(super) fn format(
        body: String,
        language: Language,
        extension: Option<&str>,
        options: FormatOptions,
    ) -> Self {
        let mut staged = Self::plain(body);
        match format::format_document_for(language, extension, &staged.body, options) {
            Ok(formatted)
                if formatted != staged.body
                    && formatted.encode_utf16().count() <= editor::EDIT_LIMIT =>
            {
                staged.formatted = Some(formatted);
            }
            Ok(_) => {}
            Err(_) => staged.skipped = Some("format skipped due to syntax error"),
        }
        staged
    }

    pub(super) fn text(&self) -> &str {
        self.formatted.as_deref().unwrap_or(&self.body)
    }
}

pub(super) enum Staging {
    Ready(StagedSave),
    /// `Job::SaveFormatted` goes on with the save.
    Later,
    Impossible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LossySaveChoice {
    SaveAsUtf8,
    SaveLossy,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SaveEncodingPolicy {
    Strict,
    SwitchToUtf8,
    AllowLossy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SaveOutcome {
    pub(super) wrote: bool,
    pub(super) clean: bool,
}

impl SaveOutcome {
    const FAILED: Self = Self {
        wrote: false,
        clean: false,
    };
}

pub(super) enum SavePrep {
    Clean,
    Ready { path: PathBuf },
    Prompt { hwnd: HWND, initial: String },
}

impl App {
    pub(super) fn prepare_save(
        &mut self,
        window_id: u64,
        tab_id: u64,
        save_as: bool,
    ) -> Option<SavePrep> {
        let win_idx = self.index_by_id(window_id)?;
        let window = &self.windows[win_idx];
        let tab = window.tab(tab_id)?;
        if let Some(held) = tab.unloaded() {
            if held.loading || tab.dirty() {
                let text = if held.loading {
                    format!("{} is still being opened.", tab.label)
                } else {
                    format!(
                        "The unsaved draft of {} can't be read, so it can't be saved. It stays on disk.\n\nPress F5 to try again.",
                        tab.label
                    )
                };
                let hwnd = window.hwnd;
                self.push_alert(hwnd, text);
            }
            return None;
        }
        if tab.is_read_only() {
            return None;
        }
        if save_as || tab.path.is_none() {
            let initial = if tab.path.is_none() {
                format!("Untitled.{}", tab.language.default_extension())
            } else {
                tab.label.clone()
            };
            Some(SavePrep::Prompt {
                hwnd: window.hwnd,
                initial,
            })
        } else if !tab.dirty() && !tab.path.as_deref().is_some_and(document::is_deleted) {
            Some(SavePrep::Clean)
        } else {
            Some(SavePrep::Ready {
                path: tab.path.clone()?,
            })
        }
    }

    /// Takes the text of a tab to be saved, and formats it if that is wanted.
    pub(super) fn stage_save(&mut self, save: &PendingSave) -> Staging {
        let worker = self.worker();
        let options = self.format_options;
        let Some((index, pos)) = self.find_tab(save.tab_id) else {
            return Staging::Impossible;
        };
        let window = &mut self.windows[index];
        let tab = &mut window.tabs[pos];
        if tab.is_read_only() {
            return Staging::Impossible;
        }
        if tab.saving {
            window.notice = format!("{} is already being saved", tab.label);
            refresh(window.hwnd);
            return Staging::Impossible;
        }
        let same_target = tab.is_file(&save.path, tab.resolve_target(&save.path).as_deref());
        let (language, _) = language_after_save(
            tab.path.as_deref(),
            tab.language,
            tab.language_locked,
            &save.path,
            same_target,
        );
        let body = editor::text(tab.edit);
        if !self.format_on_save || !language.can_format() {
            return Staging::Ready(StagedSave::plain(body));
        }
        let extension = save
            .path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_owned);
        let save = save.clone();
        let staged = worker.run(
            move || StagedSave::format(body, language, extension.as_deref(), options),
            move |staged| Job::SaveFormatted { save, staged },
        );
        match staged {
            Some(staged) => Staging::Ready(staged),
            None => {
                tab.saving = true;
                window.notice = format!("Formatting {} to save it…", tab.label);
                refresh(window.hwnd);
                Staging::Later
            }
        }
    }

    /// Saves the latest text without formatting if it changed since it was staged.
    pub(super) fn refresh_staged(&self, window_id: u64, tab_id: u64, staged: &mut StagedSave) {
        let tab = self
            .index_by_id(window_id)
            .and_then(|index| self.windows[index].tab(tab_id));
        if let Some(tab) = tab.filter(|tab| !tab.is_read_only()) {
            let body = editor::text(tab.edit);
            if body != staged.body {
                *staged = StagedSave::plain(body);
                staged.skipped = Some("not formatted, as the text changed meanwhile");
            }
        }
    }

    pub(super) fn check_save_encoding(
        &self,
        window_id: u64,
        tab_id: u64,
        staged: &StagedSave,
    ) -> Option<(HWND, String, Encoding, usize)> {
        let index = self.index_by_id(window_id)?;
        let window = &self.windows[index];
        let tab = window.tab(tab_id)?;
        if tab.is_read_only() {
            return None;
        }
        let encoding = tab.format.encoding();
        if !matches!(encoding, Encoding::Windows1252 | Encoding::Latin1) {
            return None;
        }
        let lossy_count = document::count_unrepresentable_chars(staged.text(), encoding);
        (lossy_count > 0).then(|| (window.hwnd, tab.label.clone(), encoding, lossy_count))
    }

    pub(super) fn commit_save_with_policy(
        &mut self,
        window_id: u64,
        tab_id: u64,
        path: PathBuf,
        confirmed: Option<Stamp>,
        staged: StagedSave,
        policy: SaveEncodingPolicy,
    ) -> SaveOutcome {
        let Some(win_idx) = self.index_by_id(window_id) else {
            return SaveOutcome::FAILED;
        };
        let Some(tab_idx) = self.windows[win_idx].tab_pos(tab_id) else {
            return SaveOutcome::FAILED;
        };
        self.save_to_path_with_policy(win_idx, tab_idx, path, confirmed, staged, policy)
    }

    #[cfg(test)]
    pub(super) fn save_to_path(&mut self, win_idx: usize, tab_idx: usize, path: PathBuf) -> bool {
        let save = PendingSave {
            window_id: self.windows[win_idx].id,
            tab_id: self.windows[win_idx].tabs[tab_idx].id,
            path: path.clone(),
            confirmed: None,
            then: AfterSave::None,
        };
        let Staging::Ready(staged) = self.stage_save(&save) else {
            return false;
        };
        let strict = SaveEncodingPolicy::Strict;
        self.save_to_path_with_policy(win_idx, tab_idx, path, None, staged, strict)
            .clean
    }

    pub(super) fn save_to_path_with_policy(
        &mut self,
        win_idx: usize,
        tab_idx: usize,
        path: PathBuf,
        confirmed: Option<Stamp>,
        staged: StagedSave,
        policy: SaveEncodingPolicy,
    ) -> SaveOutcome {
        let window = &self.windows[win_idx];
        let tab = &window.tabs[tab_idx];
        let Mode::Edit { stamp } = &tab.mode else {
            return SaveOutcome::FAILED;
        };
        let target = tab.resolve_target(&path);
        let same_target = tab.is_file(&path, target.as_deref());
        if self
            .windows
            .iter()
            .flat_map(|window| &window.tabs)
            .any(|other| other.id != tab.id && other.is_file(&path, target.as_deref()))
        {
            let hwnd = window.hwnd;
            self.push_alert(hwnd, "That file is already open in another tab.");
            return SaveOutcome::FAILED;
        }
        let expected = confirmed
            .as_ref()
            .or(if same_target { stamp.as_ref() } else { None });
        let to_write = staged.text();
        let effective_format = match policy {
            SaveEncodingPolicy::SwitchToUtf8 => tab.format.with_encoding(Encoding::Utf8),
            SaveEncodingPolicy::Strict | SaveEncodingPolicy::AllowLossy => tab.format,
        };
        let lossy_count =
            document::count_unrepresentable_chars(to_write, effective_format.encoding());
        if lossy_count > 0 && policy == SaveEncodingPolicy::Strict {
            let hwnd = window.hwnd;
            self.push_alert(
                hwnd,
                format!(
                    "{lossy_count} character{} cannot be represented in {}. Save as UTF-8 or confirm lossy save.",
                    if lossy_count == 1 { "" } else { "s" },
                    effective_format.label(),
                ),
            );
            return SaveOutcome::FAILED;
        }
        match document::save(&path, to_write, effective_format, expected) {
            Ok(stamp) => self.finalize_saved_tab(
                win_idx,
                tab_idx,
                path,
                stamp,
                same_target,
                effective_format,
                lossy_count,
                policy,
                staged,
            ),
            Err(error) => {
                let window = &mut self.windows[win_idx];
                let hwnd = window.hwnd;
                if window.tabs[tab_idx].check_disk() {
                    window.layout();
                }
                self.push_alert(
                    hwnd,
                    format!("Couldn't save {}.\n\n{error}", path.display()),
                );
                SaveOutcome::FAILED
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finalize_saved_tab(
        &mut self,
        win_idx: usize,
        tab_idx: usize,
        path: PathBuf,
        stamp: Stamp,
        same_target: bool,
        effective_format: FileFormat,
        lossy_count: usize,
        policy: SaveEncodingPolicy,
        staged: StagedSave,
    ) -> SaveOutcome {
        if let Some(formatted) = staged.formatted {
            let edit = self.windows[win_idx].tabs[tab_idx].edit;
            editor::replace_text(edit, &formatted);
            editor::collapse_selection(edit);
            self.text_changed(win_idx, edit);
        }
        self.settle_autosave();
        let canonical = std::fs::canonicalize(&path).ok();
        let clean = lossy_count == 0;
        let retired_draft = if clean {
            self.windows[win_idx].tabs[tab_idx].draft_id.take()
        } else {
            None
        };
        if let Some(draft_id) = retired_draft {
            self.retire_draft(&draft_id);
        }
        let window = &mut self.windows[win_idx];
        let tab = &mut window.tabs[tab_idx];
        if !same_target {
            let (next_lang, next_locked) = language_after_save(
                tab.path.as_deref(),
                tab.language,
                tab.language_locked,
                &path,
                same_target,
            );
            if next_lang != tab.language || next_locked != tab.language_locked {
                tab.language = next_lang;
                tab.language_locked = next_locked;
                tab.validation = ValidationState::Idle;
                tab.validation_seq += 1;
                tab.needs_validation = true;
            }
        }
        tab.format = effective_format.saved();
        tab.disk_encoding = Some(effective_format.encoding());
        if clean {
            tab.saved_draft_seq = tab.draft_seq;
        } else {
            tab.draft_seq += 1;
        }
        tab.disk_conflict = false;
        tab.external_changed = false;
        let saved_path = path.clone();
        tab.label = file_label(&path);
        tab.path = Some(path);
        tab.canonical = canonical;
        tab.mode = Mode::Edit { stamp: Some(stamp) };
        tab.reload_token += 1;
        message(tab.edit, EM_SETMODIFY, usize::from(!clean), 0);
        sync_dirty_tab(tab);
        window.notice = if !clean {
            format!(
                "Saved {} as {} ({lossy_count} character{} replaced with '?' on disk — buffer still differs)",
                tab.label,
                effective_format.label(),
                if lossy_count == 1 { "" } else { "s" },
            )
        } else if let Some(why) = staged.skipped {
            format!("Saved {} ({why})", tab.label)
        } else if policy == SaveEncodingPolicy::SwitchToUtf8 {
            format!("Saved {} as UTF-8", tab.label)
        } else {
            format!("Saved {}", tab.label)
        };
        window.update_title();
        window.layout();
        let is_active = window.active == tab_idx;
        self.settings.push_recent(&saved_path);
        self.save_settings();
        self.schedule_autosave(win_idx);
        if is_active {
            self.run_validation_for_active(win_idx);
        }
        SaveOutcome { wrote: true, clean }
    }

    #[cfg(test)]
    pub(super) fn save(&mut self, win_idx: usize, tab_idx: usize) -> bool {
        let Some(path) = self.windows[win_idx].tabs[tab_idx].path.clone() else {
            return false;
        };
        self.save_to_path(win_idx, tab_idx, path)
    }

    pub(super) fn reopen_with_encoding(&mut self, win_idx: usize, encoding: Encoding) {
        let Some(window) = self.windows.get(win_idx) else {
            return;
        };
        let window_id = window.id;
        let Some(tab) = window.selected() else {
            return;
        };
        if tab.path.is_none() {
            self.windows[win_idx].notice =
                "Save this file before reopening with an encoding".into();
            refresh(self.windows[win_idx].hwnd);
            return;
        }
        let tab_id = tab.id;
        if tab.dirty() {
            self.deferred.push_back(ModalTask::ConfirmReopenEncoding {
                window_id,
                tab_id,
                encoding,
            });
            return;
        }
        self.schedule_reopen_with_encoding(window_id, tab_id, encoding);
    }

    pub(super) fn save_with_encoding(&mut self, win_idx: usize, encoding: Encoding) {
        let Some(window) = self.windows.get(win_idx) else {
            return;
        };
        let window_id = window.id;
        let Some(tab) = window.selected() else {
            return;
        };
        if tab.is_read_only() {
            return;
        }
        if tab.format.encoding() == encoding {
            self.windows[win_idx].notice = format!("Encoding is already {}", encoding.label());
            refresh(self.windows[win_idx].hwnd);
            return;
        }
        let tab_id = tab.id;
        let text = editor::text(tab.edit);
        let lossy_count = document::count_unrepresentable_chars(&text, encoding);
        if lossy_count > 0 {
            self.deferred.push_back(ModalTask::ConfirmLossyEncoding {
                window_id,
                tab_id,
                encoding,
                lossy_count,
            });
            return;
        }
        self.apply_tab_encoding(window_id, tab_id, encoding);
    }

    pub(super) fn apply_tab_encoding(&mut self, window_id: u64, tab_id: u64, encoding: Encoding) {
        let Some(index) = self.index_by_id(window_id) else {
            return;
        };
        let Some(tab) = self.windows[index].tab_mut(tab_id) else {
            return;
        };
        if tab.is_read_only() || tab.format.encoding() == encoding {
            return;
        }
        tab.format = tab.format.with_encoding(encoding);
        tab.draft_seq += 1;
        message(tab.edit, EM_SETMODIFY, 1, 0);
        sync_dirty_tab(tab);
        self.windows[index].notice = format!("Encoding set to {}", encoding.label());
        self.windows[index].update_title();
        self.schedule_autosave(index);
        refresh(self.windows[index].hwnd);
    }

    pub(super) fn set_tab_eol(&mut self, win_idx: usize, eol: Eol) {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return;
        };
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.is_read_only() {
            return;
        }
        if tab.format.eol() == eol && !tab.format.mixed_eol() {
            window.notice = format!("Line endings already {}", eol.label());
            refresh(window.hwnd);
            return;
        }
        tab.format = tab.format.with_eol(eol);
        tab.draft_seq += 1;
        message(tab.edit, EM_SETMODIFY, 1, 0);
        sync_dirty_tab(tab);
        window.notice = format!("Line endings set to {}", eol.label());
        window.update_title();
        self.schedule_autosave(win_idx);
        refresh(self.windows[win_idx].hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_after_save_resets_on_txt_and_extension_change() {
        let json = Path::new("data.json");
        let txt = Path::new("data.txt");
        let rs = Path::new("main.rs");
        let bak = Path::new("data.bak");
        let no_ext = Path::new("README");

        // Same target preserves manual language override.
        assert_eq!(
            language_after_save(Some(json), Language::Yaml, true, json, true),
            (Language::Yaml, true)
        );
        // Save As .txt from .json resets language and unlocks.
        assert_eq!(
            language_after_save(Some(json), Language::Json, true, txt, false),
            (Language::Plain, false)
        );
        // Save As .TXT (uppercase) also resets.
        assert_eq!(
            language_after_save(
                Some(json),
                Language::Json,
                true,
                Path::new("DATA.TXT"),
                false
            ),
            (Language::Plain, false)
        );
        // Save As .rs switches and locks.
        assert_eq!(
            language_after_save(Some(json), Language::Json, true, rs, false),
            (Language::Rust, true)
        );
        // Save As unknown or extensionless path from .json resets.
        assert_eq!(
            language_after_save(Some(json), Language::Json, true, bak, false),
            (Language::Plain, false)
        );
        assert_eq!(
            language_after_save(Some(json), Language::Json, true, no_ext, false),
            (Language::Plain, false)
        );
        // Untitled tab manually set to JSON saved as .txt resets to Plain.
        assert_eq!(
            language_after_save(None, Language::Json, true, txt, false),
            (Language::Plain, false)
        );
        // Untitled tab manually set to JSON saved to unknown ext keeps manual lock.
        assert_eq!(
            language_after_save(None, Language::Json, true, bak, false),
            (Language::Json, true)
        );
        // Manually locked .txt saved to another .txt preserves manual lock.
        assert_eq!(
            language_after_save(
                Some(txt),
                Language::Json,
                true,
                Path::new("copy.txt"),
                false
            ),
            (Language::Json, true)
        );
    }
}
