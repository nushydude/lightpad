//! Tabs: their state, opening and reloading files, paging, moving and closing.

use super::*;

pub(super) enum Mode {
    Edit {
        stamp: Option<Stamp>,
    },
    View {
        file: Option<LargeFile>,
        bom: u64,
        start: u64,
        end: u64,
        total: u64,
        raw_text: String,
        pretty: bool,
        back: VecDeque<u64>,
        match_end: Option<(String, SearchOptions, u64)>,
        search_done: Arc<AtomicU64>,
        search_hits: Arc<AtomicU64>,
        cancelled: Arc<AtomicBool>,
    },
    Unloaded(Box<Unloaded>),
}

/// A tab of the last session that has not been read yet, or could not be. Its editor is null until
/// the first attempt, then empty and read-only; see `Window::ensure_loaded`.
pub(super) struct Unloaded {
    pub(super) saved: SavedTab,
    session_dir: PathBuf,
    indent: Indent,
    /// Why the last attempt failed.
    pub(super) error: Option<String>,
    /// A thread is reading it.
    pub(super) loading: bool,
}

/// What a restored tab stands for, read from the disk.
pub(super) enum Restored {
    Draft {
        text: String,
        file: Option<DraftFile>,
    },
    File(Loaded),
}

/// The file that a draft belongs to.
pub(super) struct DraftFile {
    disk: Stamp,
    readable: bool,
    canonical: Option<PathBuf>,
}

impl DraftFile {
    pub(super) fn read(path: &Path) -> Self {
        let disk = Stamp::observed(path);
        // An unreachable file is compared by name; resolving it could stall a second time.
        let found = disk.to_parts().1.is_some();
        Self {
            readable: Stamp::read_path(path).is_ok(),
            canonical: found.then(|| std::fs::canonicalize(path).ok()).flatten(),
            disk,
        }
    }
}

/// Reads what a saved tab stands for. Blocks on the disk.
fn read_restored(
    saved: &SavedTab,
    path: Option<PathBuf>,
    session_dir: &Path,
) -> io::Result<Restored> {
    if let Some(id) = &saved.draft_id {
        return Ok(Restored::Draft {
            text: session::read_draft(session_dir, id)?,
            file: path.as_deref().map(DraftFile::read),
        });
    }
    let path = path.ok_or(io::ErrorKind::NotFound)?;
    let preferred = saved.disk_encoding.or(Some(saved.format.encoding()));
    let mut loaded = load_with_preferred_encoding(&path, preferred)?;
    if let (Loaded::View { file, page, .. }, Some(offset)) = (&mut loaded, saved.large_offset) {
        if let Ok(there) = file.page(offset.min(file.len().saturating_sub(1))) {
            *page = there;
        }
    }
    Ok(Restored::File(loaded))
}

pub(super) struct OpenBatch {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) id: u64,
    pub(super) label: String,
    pub(super) done: Arc<AtomicU64>,
    pub(super) total: Arc<AtomicU64>,
    pub(super) cancelled: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ReloadSpec {
    pub(super) tab_id: u64,
    pub(super) reload_token: u64,
    pub(super) expected_edit_seq: u64,
    forced_encoding: Option<Encoding>,
    preferred_encoding: Option<Encoding>,
    pub(super) restore_pos: Option<(i32, i32, i32)>,
    /// The page to come back to in the paged viewer.
    restore_page: Option<u64>,
    /// Use the paged viewer although the file may be small.
    pub(super) paged: bool,
    /// Follow the end of the file from now on, or no longer.
    pub(super) follow: Option<bool>,
}

impl ReloadSpec {
    pub(super) fn new(tab_id: u64, reload_token: u64, expected_edit_seq: u64) -> Self {
        Self {
            tab_id,
            reload_token,
            expected_edit_seq,
            forced_encoding: None,
            preferred_encoding: None,
            restore_pos: None,
            restore_page: None,
            paged: false,
            follow: None,
        }
    }
}

pub(super) struct Tab {
    pub(super) id: u64,
    /// Null only while `Mode::Unloaded` has not been tried.
    pub(super) edit: HWND,
    pub(super) path: Option<PathBuf>,
    /// `path` as resolved when it was last read or written, to compare without the disk.
    pub(super) canonical: Option<PathBuf>,
    pub(super) label: String,
    pub(super) format: FileFormat,
    pub(super) disk_encoding: Option<Encoding>,
    pub(super) language: Language,
    pub(super) language_locked: bool,
    pub(super) mode: Mode,
    pub(super) edit_seq: u64,
    pub(super) reload_token: u64,
    pub(super) formatting: bool,
    pub(super) validation_seq: u64,
    pub(super) validation: ValidationState,
    /// Edited since the last validation and highlight pass started.
    pub(super) needs_validation: bool,
    pub(super) has_highlights: bool,
    pub(super) draft_id: Option<String>,
    pub(super) draft_seq: u64,
    pub(super) saved_draft_seq: u64,
    pub(super) disk_conflict: bool,
    pub(super) external_changed: bool,
    warned_stamp: Option<Stamp>,
    pub(super) pinned: bool,
    pub(super) follow: Option<Follow>,
    /// A thread is looking for new text in the file. It can hang if the file is out of reach.
    pub(super) polling: bool,
    /// A file that could be edited is in the paged viewer, to follow its end.
    pub(super) small_view: bool,
    /// A thread is reading a page and has the file.
    pub(super) paging: bool,
    page_token: u64,
    /// A thread is looking whether the file changed.
    checking: bool,
    /// A thread is formatting the text to be saved.
    pub(super) saving: bool,
    pub(super) search: TabSearchState,
}

impl Tab {
    pub(super) fn new(id: u64, edit: HWND) -> Self {
        Self {
            id,
            edit,
            path: None,
            canonical: None,
            label: "Untitled".into(),
            format: FileFormat::default(),
            disk_encoding: None,
            language: Language::Plain,
            language_locked: false,
            mode: Mode::Edit { stamp: None },
            edit_seq: 0,
            reload_token: 0,
            formatting: false,
            validation_seq: 0,
            validation: ValidationState::Idle,
            needs_validation: false,
            has_highlights: false,
            draft_id: None,
            draft_seq: 0,
            saved_draft_seq: 0,
            disk_conflict: false,
            external_changed: false,
            warned_stamp: None,
            pinned: false,
            follow: None,
            polling: false,
            small_view: false,
            paging: false,
            page_token: 0,
            checking: false,
            saving: false,
            search: TabSearchState::default(),
        }
    }

    /// A tab that stands for a saved one without reading it.
    pub(super) fn unread(id: u64, saved: SavedTab, session_dir: PathBuf, indent: Indent) -> Self {
        let mut tab = Self::new(id, null_mut());
        tab.path = saved.path.as_ref().map(PathBuf::from);
        tab.canonical = saved.canonical.as_ref().map(PathBuf::from);
        tab.label = saved.label.clone();
        tab.format = saved.format;
        tab.disk_encoding = saved.disk_encoding;
        tab.language = saved.language;
        tab.language_locked = saved.language_locked;
        tab.draft_id = saved.draft_id.clone();
        tab.pinned = saved.pinned;
        tab.mode = Mode::Unloaded(Box::new(Unloaded {
            saved,
            session_dir,
            indent,
            error: None,
            loading: false,
        }));
        tab
    }

    pub(super) fn text_rev(&self) -> TextRev {
        match self.mode {
            Mode::View {
                start, end, pretty, ..
            } => (self.edit_seq, start, end, pretty),
            Mode::Edit { .. } | Mode::Unloaded(_) => (self.edit_seq, 0, 0, false),
        }
    }

    /// Whether the tab shows the file at `path`, which resolves to `canonical` if known.
    pub(super) fn is_file(&self, path: &Path, canonical: Option<&Path>) -> bool {
        let Some(own) = &self.path else {
            return false;
        };
        own == path
            || match (&self.canonical, canonical) {
                (Some(own), Some(other)) => own == other,
                _ => own
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&path.to_string_lossy()),
            }
    }

    /// The canonical form of a path this tab is about to be saved to.
    pub(super) fn resolve_target(&self, path: &Path) -> Option<PathBuf> {
        if self.path.as_deref() == Some(path) {
            self.canonical.clone()
        } else {
            std::fs::canonicalize(path).ok()
        }
    }

    /// The file to compare with the tab and the state it had, unless a banner is up already.
    fn disk_to_check(&self) -> Option<(&Path, &Stamp)> {
        match (&self.path, &self.mode) {
            (Some(path), Mode::Edit { stamp: Some(saved) })
                if !self.disk_conflict && !self.external_changed =>
            {
                Some((path, saved))
            }
            _ => None,
        }
    }

    /// Raises the banner if the file no longer matches the tab.
    pub(super) fn check_disk(&mut self) -> bool {
        let disk = self
            .disk_to_check()
            .and_then(|(path, _)| Stamp::read_path(path).ok());
        disk.is_some_and(|disk| self.note_disk(disk))
    }

    /// Raises the banner if `disk` is not the state the tab came from, and records what it warns
    /// about.
    fn note_disk(&mut self, disk: Stamp) -> bool {
        if self.disk_to_check().is_none_or(|(_, saved)| *saved == disk) {
            return false;
        }
        self.warned_stamp = Some(disk);
        self.disk_conflict = self.dirty();
        self.external_changed = !self.disk_conflict;
        true
    }

    /// Keeps the buffer over the disk state the banner warned about, so a save may replace
    /// that state but no later one. The buffer counts as unsaved until written.
    pub(super) fn keep_buffer(&mut self) {
        // The user chose the buffer, so a reload still in flight must not replace it.
        self.reload_token += 1;
        let warned = self.warned_stamp.take();
        if !(self.disk_conflict || self.external_changed) {
            return;
        }
        self.disk_conflict = false;
        self.external_changed = false;
        if let Mode::Edit { stamp } = &mut self.mode {
            if warned.is_some() && *stamp != warned {
                *stamp = warned;
                self.draft_seq += 1;
                message(self.edit, EM_SETMODIFY, 1, 0);
            }
        }
        // Whatever was written since the warning needs a warning of its own.
        self.check_disk();
    }

    /// Whether the editor holds no editable document: a page of a large file, or nothing yet.
    pub(super) fn viewing(&self) -> bool {
        !matches!(self.mode, Mode::Edit { .. })
    }

    /// Whether a search has the large file.
    pub(super) fn searching(&self) -> bool {
        matches!(self.mode, Mode::View { file: None, .. }) && !self.paging
    }

    /// The language the text has once it is saved to `path`.
    pub(super) fn save_language(&self, path: &Path, same_target: bool) -> Language {
        match Language::detect(path) {
            detected if !same_target && detected != Language::Plain => detected,
            _ => self.language,
        }
    }

    pub(super) fn unloaded(&self) -> Option<&Unloaded> {
        match &self.mode {
            Mode::Unloaded(unloaded) => Some(unloaded),
            _ => None,
        }
    }

    /// Fills an unloaded tab. An error leaves the tab as it was. Returns whether the text needs
    /// word wrap.
    fn load(
        &mut self,
        read: io::Result<Restored>,
        syntax_highlight: bool,
        dark: bool,
    ) -> io::Result<bool> {
        let Mode::Unloaded(unloaded) = &self.mode else {
            return Ok(false);
        };
        let indent = unloaded.indent;
        let mut saved = unloaded.saved.clone();
        saved.language = self.language;
        saved.language_locked = self.language_locked;
        let loaded = match read? {
            Restored::Draft { text, file } => {
                fill_draft_tab(self, saved, file, &text, syntax_highlight, dark);
                return Ok(false);
            }
            Restored::File(loaded) => loaded,
        };
        let path = self.path.clone().ok_or(io::ErrorKind::NotFound)?;
        let page = match (&loaded, saved.large_offset) {
            (Loaded::View { page, .. }, Some(_)) => Some(page.clone()),
            _ => None,
        };
        let auto_wrap = fill_tab(self, path, loaded, indent);
        if saved.language_locked {
            self.language = saved.language;
            self.language_locked = true;
        }
        if let (Mode::View { pretty, .. }, Some(page)) = (&mut self.mode, page) {
            *pretty = saved.large_pretty;
            put_page(self, page, indent, syntax_highlight, dark);
        } else if !self.viewing() {
            restore_caret(self.edit, &saved);
        }
        Ok(auto_wrap)
    }

    pub(super) fn dirty(&self) -> bool {
        if self.unloaded().is_some() {
            return self.draft_id.is_some();
        }
        if self.viewing() {
            return false;
        }
        if self.path.is_none() && editor::length(self.edit) == 0 {
            return false;
        }
        editor::dirty(self.edit)
    }

    /// Whether the editor holds text that only a draft would bring back. The draft of an unloaded
    /// tab is already on the disk.
    pub(super) fn needs_recovery(&self) -> bool {
        !self.viewing() && (self.dirty() || (self.path.is_none() && editor::length(self.edit) > 0))
    }

    pub(super) fn extension(&self) -> Option<String> {
        self.path
            .as_deref()
            .and_then(Path::extension)
            .and_then(|ext| ext.to_str())
            .map(str::to_owned)
    }

    pub(super) fn memory_bytes(&self) -> u64 {
        // RichEdit stores text internally as UTF-16 (2 bytes per code unit).
        let edit_utf16_bytes = (editor::length(self.edit).max(0) as u64) * 2;
        let mode_bytes = match &self.mode {
            Mode::Edit { .. } | Mode::Unloaded(_) => 0,
            Mode::View { raw_text, back, .. } => {
                raw_text.capacity() as u64 + (back.capacity() * size_of::<u64>()) as u64
            }
        };
        edit_utf16_bytes + mode_bytes
    }

    pub(super) fn refresh_untitled_label(&mut self) {
        if self.path.is_some() || self.viewing() {
            return;
        }
        let preview = editor::text_prefix(self.edit, 256);
        self.label = untitled_tab_label(&preview);
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        if let Mode::View { cancelled, .. } = &self.mode {
            cancelled.store(true, Ordering::Relaxed);
        }
    }
}

pub(super) enum Loaded {
    Text {
        text: String,
        format: FileFormat,
        stamp: Stamp,
        canonical: Option<PathBuf>,
    },
    View {
        file: LargeFile,
        page: Page,
        canonical: Option<PathBuf>,
    },
}

impl Loaded {
    pub(super) fn canonical(&self) -> Option<&Path> {
        match self {
            Self::Text { canonical, .. } | Self::View { canonical, .. } => canonical.as_deref(),
        }
    }
}

pub(super) struct ClosedTab {
    path: Option<PathBuf>,
    label: String,
    text: Option<String>,
    language: Language,
    language_locked: bool,
}

impl Window {
    pub(super) fn create_editor(&self, instance: HINSTANCE) -> HWND {
        let edit = editor::create(self.hwnd, instance, self.edit_font);
        if !edit.is_null() {
            let palette = Palette::for_theme(self.dark);
            editor::set_background(edit, palette.paper, self.dark);
            editor::set_visual_aids(edit, self.visual_aids);
            editor::apply_highlights(edit, &[], highlight::default_color(self.dark));
            editor::set_view(edit, self.wrap, self.zoom);
        }
        edit
    }

    /// Opens a tab: in the left pane, or in the right one if it is already there.
    pub(super) fn activate(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        let old = self.selected().map(|tab| tab.id);
        let new = Some(self.tabs[index].id);
        let left = if old == new {
            self.split_left
        } else {
            // Only a same-document split brings its tab back to the left, beside the clone.
            let same_document = matches!(self.split_mode, SplitMode::SplitEditor { .. });
            old.filter(|_| self.right_tab_id() == new && !same_document)
        };
        self.show_tab(index, left);
        self.focus_editor();
    }

    /// Keeps the active tab after the one at `removed` is gone. If that was the active tab, the
    /// other split pane or a neighbour takes over.
    fn activate_after_removal(&mut self, removed: usize) {
        let other_pane = self
            .split_left
            .filter(|_| removed == self.active)
            .and_then(|id| self.tabs.iter().position(|tab| tab.id == id));
        self.active = other_pane.unwrap_or_else(|| {
            let shift = usize::from(removed < self.active);
            (self.active - shift).min(self.tabs.len() - 1)
        });
        self.activate(self.active);
    }

    /// Makes the editor of a restored tab that has none yet.
    fn ensure_editor(&mut self, index: usize) -> bool {
        if self.tabs[index].edit.is_null() {
            let edit = self.create_editor(unsafe { GetModuleHandleW(null()) });
            if edit.is_null() {
                return false;
            }
            message(edit, EM_SETREADONLY, 1, 0);
            self.tabs[index].edit = edit;
        }
        true
    }

    /// Reads a restored tab if that has not happened yet, or failed before. Anything that needs the
    /// text of a tab the user may not have looked at calls this first; false means there is none.
    /// A file that takes long to read is not there yet either: `Job::TabRead` follows.
    pub(super) fn ensure_loaded(&mut self, index: usize) -> bool {
        self.ensure_loaded_by(&[index], Instant::now() + QUICK);
        self.tabs
            .get(index)
            .is_some_and(|tab| tab.unloaded().is_none())
    }

    /// `ensure_loaded` for several tabs at once, waiting until `until` for all of them.
    pub(super) fn ensure_loaded_by(&mut self, indices: &[usize], until: Instant) {
        let started: Vec<_> = indices
            .iter()
            .filter_map(|&index| Some((index, self.start_load(index)?)))
            .collect();
        for (index, pending) in started {
            if let Some(read) = pending.wait(until) {
                self.finish_load(index, read);
            }
        }
    }

    /// Starts to read a restored tab, unless it has been read or that is already going on.
    fn start_load(&mut self, index: usize) -> Option<Pending<io::Result<Restored>>> {
        if self.tabs.get(index)?.unloaded()?.loading || !self.ensure_editor(index) {
            return None;
        }
        #[cfg(test)]
        LOAD_ATTEMPTS.with(|count| count.set(count.get() + 1));
        let tab = &mut self.tabs[index];
        let (id, path) = (tab.id, tab.path.clone());
        let Mode::Unloaded(unloaded) = &mut tab.mode else {
            return None;
        };
        unloaded.loading = true;
        let (saved, dir) = (unloaded.saved.clone(), unloaded.session_dir.clone());
        Some(self.worker.start(
            move || read_restored(&saved, path, &dir),
            move |read| Job::TabRead { tab: id, read },
        ))
    }

    /// Fills a tab with what `start_load` read. Returns whether it holds its text now.
    pub(super) fn finish_load(&mut self, index: usize, read: io::Result<Restored>) -> bool {
        let (syntax_highlight, dark) = (self.syntax_highlight, self.dark);
        let tab = &mut self.tabs[index];
        let loaded = tab.load(read, syntax_highlight, dark);
        if let Mode::Unloaded(unloaded) = &mut tab.mode {
            unloaded.loading = false;
        }
        match (loaded, &mut tab.mode) {
            (Ok(auto_wrap), _) => {
                tab.needs_validation = true;
                self.wrap_for(auto_wrap);
                true
            }
            (Err(error), Mode::Unloaded(unloaded)) => {
                unloaded.error = Some(error.to_string());
                false
            }
            (Err(_), _) => false,
        }
    }

    /// Shows the tab of a file the user opened again, which also retries one that can't be read.
    pub(super) fn reopen_tab(&mut self, index: usize) {
        if index == self.active {
            self.ensure_loaded(index);
        }
        self.activate(index);
    }

    pub(super) fn show_tab(&mut self, index: usize, left: Option<u64>) {
        // A failure is not repeated while the tab just stays active: a dead share takes seconds.
        let tried = self.tabs[index]
            .unloaded()
            .is_some_and(|held| held.error.is_some());
        if index != self.active || !tried {
            self.ensure_loaded(index);
        }
        self.cancel_live_search();
        self.save_active_search_ui();
        self.clone_focused &= self.active == index;
        self.split_left = left;
        self.active = index;
        self.notice.clear();
        self.sync_panel_for_mode();
        self.load_active_search_ui();
        self.layout();
        self.update_preview(false);
        self.update_title();
        self.schedule_stale_pane();
    }
}

#[cfg(test)]
pub(super) fn load(path: &Path) -> io::Result<Loaded> {
    load_with_encoding_progress(path, None, || false, |_, _| {})
}

pub(super) fn load_with_preferred_encoding(
    path: &Path,
    preferred_encoding: Option<Encoding>,
) -> io::Result<Loaded> {
    load_with_preferred_encoding_progress(path, preferred_encoding, || false, |_, _| {})
}

fn load_with_encoding_progress(
    path: &Path,
    forced_encoding: Option<Encoding>,
    cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(u64, u64),
) -> io::Result<Loaded> {
    finish_opened(
        path,
        document::open_with_encoding(path, forced_encoding, &cancelled, on_progress)?,
        cancelled,
    )
}

fn load_with_preferred_encoding_progress(
    path: &Path,
    preferred_encoding: Option<Encoding>,
    cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(u64, u64),
) -> io::Result<Loaded> {
    finish_opened(
        path,
        document::open_with_preferred_encoding(path, preferred_encoding, &cancelled, on_progress)?,
        cancelled,
    )
}

fn finish_opened(path: &Path, opened: Opened, cancelled: impl Fn() -> bool) -> io::Result<Loaded> {
    let canonical = std::fs::canonicalize(path).ok();
    match opened {
        Opened::Text {
            text,
            format,
            stamp,
        } => Ok(Loaded::Text {
            text,
            format,
            stamp,
            canonical,
        }),
        Opened::Large(mut file) => {
            if cancelled() {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Open cancelled"));
            }
            let page = file.page(0)?;
            Ok(Loaded::View {
                file,
                page,
                canonical,
            })
        }
    }
}

fn has_very_long_line(text: &str) -> bool {
    text.lines().any(|line| line.len() > 2_000)
}

impl App {
    pub(super) fn force_reload_active_tab(&mut self, index: usize) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let window_id = window.id;
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.path.is_none() {
            tab.disk_conflict = false;
            window.layout();
            return;
        }
        let tab_id = tab.id;
        if tab.dirty() {
            self.deferred
                .push_back(ModalTask::ConfirmConflictReload { window_id, tab_id });
            return;
        }
        self.schedule_conflict_reload(window_id, tab_id);
    }

    pub(super) fn schedule_conflict_reload(&mut self, window_id: u64, tab_id: u64) {
        self.schedule_reload_internal(window_id, tab_id, None, false, None);
    }

    /// Brings a file that could be edited into the paged viewer to follow its end, or back.
    pub(super) fn schedule_follow(&mut self, window_id: u64, tab_id: u64, follow: bool) {
        self.schedule_reload_internal(window_id, tab_id, None, false, Some(follow));
    }

    pub(super) fn schedule_reopen_with_encoding(
        &mut self,
        window_id: u64,
        tab_id: u64,
        encoding: Encoding,
    ) {
        self.schedule_reload_internal(window_id, tab_id, Some(encoding), true, None);
    }

    pub(super) fn schedule_reload_preserving_pos(&mut self, window_id: u64, tab_id: u64) {
        self.schedule_reload_internal(window_id, tab_id, None, true, None);
    }

    fn schedule_reload_internal(
        &mut self,
        window_id: u64,
        tab_id: u64,
        forced_encoding: Option<Encoding>,
        preserve_pos: bool,
        follow: Option<bool>,
    ) {
        let Some(index) = self.index_by_id(window_id) else {
            return;
        };
        let target = {
            let Some(tab) = self.windows[index].tabs.iter_mut().find(|t| t.id == tab_id) else {
                return;
            };
            let Some(path) = tab.path.clone() else {
                tab.disk_conflict = false;
                tab.external_changed = false;
                self.windows[index].layout();
                return;
            };
            tab.reload_token += 1;
            let restore_page = match tab.mode {
                Mode::View { start, .. } if preserve_pos => Some(start),
                _ => None,
            };
            let restore_pos = if preserve_pos {
                let caret = editor::selection(tab.edit);
                let first_vis = message(tab.edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
                Some((caret.start, caret.end, first_vis))
            } else {
                None
            };
            let preferred_encoding = if forced_encoding.is_none() {
                tab.disk_encoding
            } else {
                None
            };
            (
                path,
                ReloadSpec {
                    forced_encoding,
                    preferred_encoding,
                    restore_pos,
                    restore_page,
                    paged: follow.unwrap_or(tab.small_view),
                    follow,
                    ..ReloadSpec::new(tab.id, tab.reload_token, tab.edit_seq)
                },
            )
        };
        self.open_into(index, vec![target.0], Some(target.1));
    }

    pub(super) fn check_active_tab_external_change(&mut self, index: usize) {
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        if window.pending > 0 {
            return;
        }
        let Some(tab_id) = window.selected().map(|t| t.id) else {
            return;
        };
        if window.active_requests.values().any(|r| {
            matches!(r.kind, RequestKind::Reload { tab_id: id } if id == tab_id)
                && !r.cancelled.load(Ordering::Relaxed)
        }) {
            return;
        }
        let worker = window.worker.clone();
        let Some(tab) = window.selected_mut().filter(|tab| !tab.checking) else {
            return;
        };
        let Some((path, saved)) = tab.disk_to_check() else {
            return;
        };
        let (path, saved) = (path.to_path_buf(), saved.clone());
        tab.checking = true;
        let check = worker.run(
            move || DiskCheck {
                tab: tab_id,
                disk: Stamp::read_path(&path).ok(),
                canonical: std::fs::canonicalize(&path).ok(),
                path,
                saved,
            },
            Job::DiskChecked,
        );
        if let Some(check) = check {
            self.finish_disk_check(check);
        }
    }

    pub(super) fn finish_disk_check(&mut self, check: DiskCheck) {
        let Some((index, pos)) = self.find_tab(check.tab) else {
            return;
        };
        let window = &mut self.windows[index];
        let tab = &mut window.tabs[pos];
        tab.checking = false;
        // The tab may have been saved or reloaded since.
        if tab.disk_to_check() != Some((&check.path, &check.saved)) {
            return;
        }
        if check.canonical.is_some() {
            tab.canonical = check.canonical;
        }
        if check.disk.is_some_and(|disk| tab.note_disk(disk)) {
            window.layout();
        }
    }

    /// The window and position of a tab.
    pub(super) fn find_tab(&self, id: u64) -> Option<(usize, usize)> {
        self.windows.iter().enumerate().find_map(|(index, window)| {
            let pos = window.tabs.iter().position(|tab| tab.id == id)?;
            Some((index, pos))
        })
    }

    /// Takes over a restored tab that took long to read.
    pub(super) fn finish_tab_read(&mut self, id: u64, read: io::Result<Restored>) {
        let Some((index, pos)) = self.find_tab(id) else {
            return;
        };
        let window = &mut self.windows[index];
        window.finish_load(pos, read);
        if pos == window.active {
            window.show_tab(pos, window.split_left);
            self.run_validation_for_active(index);
        } else {
            window.layout();
        }
    }

    /// Opens the file of a tab whose draft can't be read. The draft stays on the disk, and is
    /// offered again at the next start.
    pub(super) fn open_file_without_draft(&mut self, index: usize) {
        let window = &mut self.windows[index];
        let active = window.active;
        let Some(tab) = window.selected_mut().filter(|tab| tab.path.is_some()) else {
            return;
        };
        let Mode::Unloaded(unloaded) = &mut tab.mode else {
            return;
        };
        let Some(id) = unloaded.saved.draft_id.take() else {
            return;
        };
        unloaded.saved.dirty = false;
        tab.draft_id = None;
        self.preserved_draft_ids.insert(id);
        if let Some(dir) = &self.session_dir {
            // The next snapshot no longer says which file the draft belongs to.
            let _ = session::backup_manifest(dir);
        }
        window.ensure_loaded(active);
        window.show_tab(active, window.split_left);
        window.notice = "Opened the saved file; the unreadable draft is kept on disk".into();
        self.schedule_autosave(index);
        self.run_validation_for_active(index);
    }

    /// Reads a page of the paged viewer and does with it what `then` says.
    pub(super) fn open_page(&mut self, index: usize, pos: usize, offset: u64, then: PageThen) {
        let window = &mut self.windows[index];
        let (hwnd, worker) = (window.hwnd, window.worker.clone());
        let tab = &mut window.tabs[pos];
        if tab.paging {
            return;
        }
        tab.page_token += 1;
        let token = tab.page_token;
        let Mode::View { file, total, .. } = &mut tab.mode else {
            return;
        };
        let offset = offset.min(total.saturating_sub(1));
        let Some(mut source) = file.take() else {
            self.push_alert(hwnd, "Wait for the large-file search to finish.");
            return;
        };
        let id = tab.id;
        tab.paging = true;
        let read = worker.run(
            move || {
                let result = source.page(offset).and_then(|page| {
                    let mapped = match &then {
                        PageThen::Match(found) => source.map_raw_range_to_utf16(
                            &page,
                            found.offset,
                            found.matched_bytes.unwrap_or(0),
                        )?,
                        PageThen::Turn(_) | PageThen::GoTo => None,
                    };
                    Ok((page, mapped))
                });
                PageRead {
                    tab: id,
                    token,
                    file: source,
                    result,
                    then,
                }
            },
            |read| Job::PageRead(Box::new(read)),
        );
        match read {
            Some(read) => self.finish_page(read),
            None => self.windows[index].layout(),
        }
    }

    pub(super) fn finish_page(&mut self, read: PageRead) {
        let indent = self.format_options.indent;
        let Some((index, pos)) = self.find_tab(read.tab) else {
            return;
        };
        let window = &mut self.windows[index];
        let (hwnd, syntax_highlight, dark) = (window.hwnd, window.syntax_highlight, window.dark);
        let tab = &mut window.tabs[pos];
        if tab.page_token != read.token {
            return;
        }
        // A reload in the meantime has its own file.
        let Mode::View { file: slot, .. } = &mut tab.mode else {
            return;
        };
        if slot.is_some() || !std::mem::take(&mut tab.paging) {
            return;
        }
        *slot = Some(read.file);
        let (page, mapped) = match read.result {
            Ok(page) => page,
            Err(error) => {
                window.layout();
                self.push_alert(hwnd, error.to_string());
                return;
            }
        };
        let invalid = page.had_invalid_utf8;
        let direction = match &read.then {
            PageThen::Turn(direction) => *direction,
            PageThen::GoTo | PageThen::Match(_) => PageMove::Jump,
        };
        turn_page(tab, page, direction, indent, syntax_highlight, dark);
        if let PageThen::Match(found) = read.then {
            let note = select_match(tab, mapped, &found, syntax_highlight, dark);
            let offset = found.offset;
            if let (Mode::View { match_end, .. }, Some(bytes)) =
                (&mut tab.mode, found.matched_bytes)
            {
                *match_end = Some((found.query, found.options, offset + bytes.max(1) as u64));
            }
            window.notice = note.unwrap_or_else(|| format!("Match at byte {offset}"));
        } else {
            window.notice.clear();
            if invalid {
                window.notice = "Invalid UTF-8 bytes on this page — use File → Reopen with Encoding → Windows-1252".into();
            }
            if matches!(read.then, PageThen::GoTo) && pos == window.active {
                let notice = std::mem::take(&mut window.notice);
                window.show_panel(Panel::Hidden);
                window.notice = notice;
            }
        }
        window.stop_progress_timer_if_idle();
        window.sync_clone();
        window.layout();
        self.schedule_autosave(index);
    }

    /// Finds the tab showing `path`. Never touches the disk; see `Tab::is_file`.
    pub(super) fn find_open_path(
        &self,
        path: &Path,
        canonical: Option<&Path>,
    ) -> Option<(usize, usize)> {
        for (win_idx, window) in self.windows.iter().enumerate() {
            if let Some(tab_idx) = window
                .tabs
                .iter()
                .position(|tab| tab.is_file(path, canonical))
            {
                return Some((win_idx, tab_idx));
            }
        }
        None
    }

    pub(super) fn new_tab(&mut self, index: usize, loaded: Option<(PathBuf, Loaded)>) -> bool {
        let id = self.id();
        let window = &mut self.windows[index];
        let edit = window.create_editor(self.instance);
        if edit.is_null() {
            let hwnd = window.hwnd;
            self.push_alert(hwnd, "Lightpad couldn't create a text buffer.");
            return false;
        }
        let mut tab = Tab::new(id, edit);
        let opened_path = loaded.as_ref().map(|(p, _)| p.clone());
        let has_loaded = loaded.is_some();
        let mut auto_wrap = false;
        let indent = self.format_options.indent;
        if let Some((path, loaded)) = loaded {
            auto_wrap = fill_tab(&mut tab, path, loaded, indent);
        }
        window.tabs.push(tab);
        window.wrap_for(auto_wrap);
        window.activate(window.tabs.len() - 1);
        if let Some(path) = opened_path {
            self.settings.push_recent(&path);
            self.save_settings();
        }
        self.schedule_autosave(index);
        if has_loaded {
            self.run_validation_for_active(index);
        }
        true
    }

    pub(super) fn toggle_view_pretty(&mut self, index: usize) {
        let indent = self.format_options.indent;
        let Some(window) = self.windows.get_mut(index) else {
            return;
        };
        let syntax_highlight = window.syntax_highlight;
        let dark = window.dark;
        let Some(tab) = window.selected_mut() else {
            return;
        };
        let language = tab.language;
        if !format::can_pretty_slice(language) {
            return;
        }
        if let Mode::View {
            raw_text, pretty, ..
        } = &mut tab.mode
        {
            *pretty = !*pretty;
            let display = if *pretty {
                format::pretty_slice(language, raw_text, indent)
            } else {
                raw_text.clone()
            };
            editor::load(tab.edit, &display, true);
            let is_pretty = *pretty;
            highlight_tab_now(tab, syntax_highlight, dark);
            window.sync_clone();
            window.notice = if is_pretty {
                "Pretty view enabled for current page".into()
            } else {
                "Raw view enabled for current page".into()
            };
            refresh(window.hwnd);
        }
    }

    pub(super) fn open_paths(&mut self, index: usize, paths: Vec<PathBuf>) {
        self.open_into(index, paths, None);
    }

    fn open_into(&mut self, index: usize, paths: Vec<PathBuf>, replace: Option<ReloadSpec>) {
        if paths.is_empty() {
            return;
        }
        let mut to_open = Vec::with_capacity(paths.len());
        if replace.is_none() {
            for path in paths {
                // Other spellings of an open file are found once the worker has resolved the path.
                let open = self
                    .find_open_path(&path, None)
                    .filter(|&(win, tab)| self.windows[win].tabs[tab].path.as_ref() == Some(&path));
                if let Some((win_idx, tab_idx)) = open {
                    let hwnd = self.windows[win_idx].hwnd;
                    self.windows[win_idx].reopen_tab(tab_idx);
                    unsafe { SetForegroundWindow(hwnd) };
                } else {
                    to_open.push(path);
                }
            }
        } else {
            to_open = paths;
        }
        if to_open.is_empty() {
            return;
        }
        let batch_id = self.id();
        let mut queued = Vec::with_capacity(to_open.len());
        for path in &to_open {
            let req_id = self.id();
            let item_cancelled = Arc::new(AtomicBool::new(false));
            let kind = match replace {
                Some(spec) => RequestKind::Reload {
                    tab_id: spec.tab_id,
                },
                None => RequestKind::Open { batch_id },
            };
            self.windows[index].active_requests.insert(
                req_id,
                ActiveRequest {
                    kind,
                    cancelled: Arc::clone(&item_cancelled),
                },
            );
            queued.push((path.clone(), req_id, item_cancelled));
        }
        let window = &mut self.windows[index];
        let id = window.id;
        let first_label = file_label(&to_open[0]);
        let done = Arc::new(AtomicU64::new(0));
        let total = Arc::new(AtomicU64::new(0));
        let batch_cancelled = Arc::new(AtomicBool::new(false));
        window.sync_pending_ui();
        window.open_batch = Some(OpenBatch {
            id: batch_id,
            label: first_label,
            done: Arc::clone(&done),
            total: Arc::clone(&total),
            cancelled: Arc::clone(&batch_cancelled),
        });
        window.start_progress_timer();
        window.layout();
        let send = self.send.clone();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        let forced_encoding = replace.and_then(|spec| spec.forced_encoding);
        let preferred_encoding = replace.and_then(|spec| spec.preferred_encoding);
        thread::spawn(move || {
            for (path, request_id, item_cancelled) in queued {
                if batch_cancelled.load(Ordering::Relaxed) {
                    break;
                }
                done.store(0, Ordering::Relaxed);
                total.store(0, Ordering::Relaxed);
                let is_cancelled = || {
                    item_cancelled.load(Ordering::Relaxed)
                        || batch_cancelled.load(Ordering::Relaxed)
                };
                let on_progress = |d, t| {
                    done.store(d, Ordering::Relaxed);
                    total.store(t, Ordering::Relaxed);
                };
                let data = if replace.is_some_and(|spec| spec.paged) {
                    let encoding = forced_encoding.or(preferred_encoding);
                    document::open_paged(&path, encoding, is_cancelled, on_progress)
                        .and_then(|opened| finish_opened(&path, opened, is_cancelled))
                } else if forced_encoding.is_some() {
                    load_with_encoding_progress(&path, forced_encoding, is_cancelled, on_progress)
                } else {
                    load_with_preferred_encoding_progress(
                        &path,
                        preferred_encoding,
                        is_cancelled,
                        on_progress,
                    )
                };
                // Retry here: probing can read megabytes, which must not happen on the UI thread.
                let data = match data {
                    Err(error)
                        if error.kind() == io::ErrorKind::InvalidData && replace.is_none() =>
                    {
                        let fallback = document::probe_open_failure(&path).map(|hint| match hint {
                            OpenEncodingHint::LegacySingleByte => Encoding::Windows1252,
                            OpenEncodingHint::BomlessUtf16 { suggested } => suggested,
                        });
                        match fallback {
                            Some(_) => load_with_encoding_progress(
                                &path,
                                fallback,
                                is_cancelled,
                                on_progress,
                            ),
                            None => Err(error),
                        }
                    }
                    data => data,
                };
                let data = data.and_then(|mut loaded| {
                    if let (Loaded::View { file, page, .. }, Some(at)) =
                        (&mut loaded, replace.and_then(|spec| spec.restore_page))
                    {
                        // The file may have become shorter.
                        let last = file.len().saturating_sub(PAGE_BYTES);
                        *page = file.page(if at < file.len() { at } else { last })?;
                    }
                    Ok(loaded)
                });
                if send
                    .send(Job::Opened {
                        window: id,
                        request_id,
                        path,
                        data,
                        replace,
                    })
                    .is_err()
                {
                    return;
                }
                wake_ui(notify as HWND, ui);
                if batch_cancelled.load(Ordering::Relaxed) {
                    break;
                }
            }
        });
    }

    pub(super) fn take_open_request(
        &mut self,
        origin_window_id: u64,
        request_id: u64,
    ) -> Option<(usize, bool)> {
        if let Some(win_idx) = self.index_by_id(origin_window_id) {
            if let Some(req) = self.windows[win_idx].active_requests.remove(&request_id) {
                let cancelled = req.cancelled.load(Ordering::Relaxed);
                self.windows[win_idx].sync_pending_ui();
                self.windows[win_idx].stop_progress_timer_if_idle();
                self.windows[win_idx].layout();
                return Some((win_idx, cancelled));
            }
        }
        for (win_idx, win) in self.windows.iter_mut().enumerate() {
            if let Some(req) = win.active_requests.remove(&request_id) {
                let cancelled = req.cancelled.load(Ordering::Relaxed);
                win.sync_pending_ui();
                win.stop_progress_timer_if_idle();
                win.layout();
                return Some((win_idx, cancelled));
            }
        }
        None
    }

    pub(super) fn remove_tab_by_id(&mut self, window_id: u64, tab_id: u64) {
        let Some(index) = self.index_by_id(window_id) else {
            return;
        };
        let Some(tab_index) = self.windows[index].tabs.iter().position(|t| t.id == tab_id) else {
            return;
        };
        self.settle_autosave();
        self.windows[index].cancel_tab_requests(tab_id);
        let window = &mut self.windows[index];
        let removed = window.tabs.remove(tab_index);
        if let Some(draft_id) = &removed.draft_id {
            if !self.preserved_draft_ids.contains(draft_id) {
                if let Some(dir) = &self.session_dir {
                    session::retire_draft(dir, draft_id);
                }
            }
        }
        let should_remember =
            removed.path.is_some() || (!removed.viewing() && editor::length(removed.edit) > 0);
        if should_remember {
            let text = if removed.path.is_none() && !removed.viewing() {
                Some(editor::text(removed.edit))
            } else {
                None
            };
            window.closed_tabs.push(ClosedTab {
                path: removed.path.clone(),
                label: removed.label.clone(),
                text,
                language: removed.language,
                language_locked: removed.language_locked,
            });
            if window.closed_tabs.len() > 16 {
                window.closed_tabs.remove(0);
            }
        }
        unsafe { DestroyWindow(removed.edit) };
        if self.windows[index].tabs.is_empty() {
            self.windows[index].cancel_pending();
            if self.windows.len() == 1 && !self.shutting_down_for_update {
                if let Some(dir) = &self.session_dir {
                    session::clear_session(dir, &self.preserved_draft_ids);
                }
            }
            self.destroy_window(index);
        } else {
            self.windows[index].activate_after_removal(tab_index);
            self.schedule_autosave(index);
        }
    }

    pub(super) fn reopen_closed_tab(&mut self, index: usize) {
        let Some(closed) = self.windows[index].closed_tabs.pop() else {
            self.windows[index].notice = "No recently closed tabs".into();
            refresh(self.windows[index].hwnd);
            return;
        };
        if let Some(path) = closed.path {
            self.open_paths(index, vec![path]);
        } else if let Some(body) = closed.text {
            if self.new_tab(index, None) {
                let win = &mut self.windows[index];
                if let Some(tab) = win.selected_mut() {
                    tab.label = closed.label;
                    tab.language = closed.language;
                    tab.language_locked = closed.language_locked;
                    editor::load(tab.edit, &body, false);
                    tab.refresh_untitled_label();
                    message(tab.edit, EM_SETMODIFY, 1, 0);
                    tab.draft_seq = 1;
                    tab.saved_draft_seq = 0;
                    tab.edit_seq += 1;
                }
                win.update_title();
                self.schedule_autosave(index);
                self.run_validation_for_active(index);
            }
        }
    }

    pub(super) fn close_other_tabs(&mut self, index: usize) {
        let active_id = match self.windows[index].selected() {
            Some(tab) => tab.id,
            None => return,
        };
        let to_close: Vec<usize> = self.windows[index]
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| t.id != active_id && !t.pinned)
            .map(|(i, _)| i)
            .rev()
            .collect();
        for tab_idx in to_close {
            self.queue_close_tab(index, tab_idx);
        }
    }

    pub(super) fn close_tabs_right(&mut self, index: usize) {
        let active = self.windows[index].active;
        let len = self.windows[index].tabs.len();
        for tab_idx in (active + 1..len).rev() {
            if !self.windows[index].tabs[tab_idx].pinned {
                self.queue_close_tab(index, tab_idx);
            }
        }
    }

    pub(super) fn queue_close_tab(&mut self, index: usize, tab_index: usize) {
        if tab_index >= self.windows[index].tabs.len() {
            return;
        }
        let window_id = self.windows[index].id;
        let tab_id = self.windows[index].tabs[tab_index].id;
        if !self.windows[index].tabs[tab_index].dirty() {
            self.remove_tab_by_id(window_id, tab_id);
        } else {
            self.deferred
                .push_back(ModalTask::CloseTabFlow { window_id, tab_id });
        }
    }

    pub(super) fn move_tab(
        &mut self,
        from: usize,
        tab_index: usize,
        to: usize,
        insert: Option<usize>,
    ) {
        if tab_index >= self.windows[from].tabs.len() {
            return;
        }
        if from == to {
            let window = &mut self.windows[from];
            let target = insert.unwrap_or_else(|| window.tabs.len().saturating_sub(1));
            if target != tab_index {
                window.save_active_search_ui();
                let tab = window.tabs.remove(tab_index);
                let target = target.min(window.tabs.len());
                window.tabs.insert(target, tab);
                window.active = target;
                window.activate(target);
            }
            return;
        }
        self.windows[from].save_active_search_ui();
        self.windows[to].save_active_search_ui();
        // A tab that was not read yet is read once it is shown in the other window.
        if !self.windows[from].ensure_editor(tab_index) {
            return;
        }
        let edit = self.windows[from].tabs[tab_index].edit;
        unsafe { ShowWindow(edit, SW_HIDE) };
        if unsafe { SetParent(edit, self.windows[to].hwnd) }.is_null() {
            self.windows[from].layout();
            let hwnd = self.windows[from].hwnd;
            self.push_alert(hwnd, "Lightpad couldn't move the tab to that window.");
            return;
        }
        let tab = self.windows[from].tabs.remove(tab_index);
        let moved_tab_id = tab.id;
        let moved_req_ids: Vec<u64> = self.windows[from]
            .active_requests
            .iter()
            .filter_map(|(&req_id, req)| {
                let belongs = matches!(
                    req.kind,
                    RequestKind::Reload { tab_id }
                        | RequestKind::PagedFind { tab_id }
                        | RequestKind::PagedFindAll { tab_id }
                        if tab_id == moved_tab_id
                );
                belongs.then_some(req_id)
            })
            .collect();
        let mut moved_reqs = Vec::with_capacity(moved_req_ids.len());
        for req_id in moved_req_ids {
            if let Some(req) = self.windows[from].active_requests.remove(&req_id) {
                moved_reqs.push((req_id, req));
            }
        }
        self.windows[from].sync_pending_ui();
        let target = &mut self.windows[to];
        for (req_id, req) in moved_reqs {
            target.active_requests.insert(req_id, req);
        }
        target.sync_pending_ui();
        let new_index = insert.unwrap_or(target.tabs.len()).min(target.tabs.len());
        if target.active >= new_index && !target.tabs.is_empty() {
            target.active += 1;
        }
        editor::set_font(edit, target.edit_font);
        editor::set_view(edit, target.wrap, target.zoom);
        target.tabs.insert(new_index, tab);
        target.activate(new_index);
        let target_handle = target.hwnd;

        let source = &mut self.windows[from];
        if source.tabs.is_empty() && source.pending == 0 {
            self.destroy_window(from);
        } else if source.tabs.is_empty() {
            self.new_tab(from, None);
        } else {
            source.activate_after_removal(tab_index);
        }
        unsafe { SetForegroundWindow(target_handle) };
        if let Some(target) = self.index(target_handle) {
            self.windows[target].focus_editor();
        }
    }

    pub(super) fn detach(&mut self, index: usize, tab: usize, at: Option<POINT>) {
        if let Some(to) = self.new_window(false, at) {
            let new_id = self.windows[to].id;
            self.move_tab(index, tab, to, None);
            if let Some(new_idx) = self.index_by_id(new_id) {
                if self.windows[new_idx].tabs.is_empty() {
                    self.destroy_window(new_idx);
                }
            }
        }
    }

    pub(super) fn drop_tab(&mut self, index: usize, x: i32, y: i32) {
        let window = &mut self.windows[index];
        let Some((tab, start)) = window.drag.take() else {
            return;
        };
        unsafe { ReleaseCapture() };
        let margin = window.chrome.scale(7);
        if (x - start.x).abs() < margin && (y - start.y).abs() < margin {
            return;
        }
        let mut point = POINT { x, y };
        unsafe { ClientToScreen(window.hwnd, &mut point) };
        let hovered = unsafe { GetAncestor(WindowFromPoint(point), GA_ROOT) };
        // Another program's window over this strip does not turn the drop into a detach.
        let own = &self.windows[index];
        let over_bar =
            (0..client(own.hwnd).right).contains(&x) && (0..own.chrome.top()).contains(&y);
        if let Some(target) = self.index(hovered).or(over_bar.then_some(index)) {
            let mut local = point;
            unsafe { ScreenToClient(self.windows[target].hwnd, &mut local) };
            // Above the strip, the drop still goes to the tab below the pointer.
            let hit_y = local.y.max(self.windows[target].chrome.menu_bar_height());
            let hit = self.hit_window(target, local.x, hit_y);
            let before = match hit {
                Hit::Tab(tab) | Hit::Close(tab) => Some(tab),
                _ => None,
            };
            let target_top = self.windows[target].chrome.top();
            let detach_y = target_top + self.windows[target].chrome.scale(32);
            if target != index || local.y < target_top {
                self.move_tab(index, tab, target, before);
            } else if local.y > detach_y {
                self.detach(index, tab, Some(point));
            }
        } else {
            self.detach(index, tab, Some(point));
        }
    }

    pub(super) fn tab_picker_entries(&self, index: usize) -> (Vec<PickerItem>, Vec<(u64, u64)>) {
        struct OwnedTabEntry {
            label: String,
            path: Option<PathBuf>,
            dirty: bool,
            pinned: bool,
            win_label: Option<String>,
            win_id: u64,
            tab_id: u64,
        }
        let multi_win = self.windows.len() > 1;
        let mut entries_owned: Vec<OwnedTabEntry> = Vec::new();
        let win_order: Vec<usize> = std::iter::once(index)
            .chain((0..self.windows.len()).filter(|&i| i != index))
            .collect();
        for w_idx in win_order {
            let win = &self.windows[w_idx];
            let win_label = multi_win.then(|| format!("Window {}", w_idx + 1));
            for tab in &win.tabs {
                entries_owned.push(OwnedTabEntry {
                    label: tab.label.clone(),
                    path: tab.path.clone(),
                    dirty: tab.dirty(),
                    pinned: tab.pinned,
                    win_label: win_label.clone(),
                    win_id: win.id,
                    tab_id: tab.id,
                });
            }
        }
        let open_entries: Vec<OpenTabEntry<'_>> = entries_owned
            .iter()
            .map(|e| OpenTabEntry {
                label: e.label.as_str(),
                path: e.path.as_deref(),
                dirty: e.dirty,
                pinned: e.pinned,
                window_label: e.win_label.as_deref(),
            })
            .collect();
        let items = picker::build_tab_picker_items(&open_entries);
        let targets: Vec<(u64, u64)> = entries_owned
            .into_iter()
            .map(|e| (e.win_id, e.tab_id))
            .collect();
        (items, targets)
    }
}

pub(super) fn untitled_tab_label(text: &str) -> String {
    let mut non_empty = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let Some(first) = non_empty.next() else {
        return "Untitled".into();
    };
    let mut combined = String::from(first);
    if first.chars().count() <= 3 {
        if let Some(second) = non_empty.next() {
            combined.push(' ');
            combined.push_str(second);
        }
    }
    let normalized = combined.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return "Untitled".into();
    }
    const MAX_PREVIEW_CHARS: usize = 30;
    let mut preview = String::new();
    let mut chars = normalized.chars().peekable();
    let mut count = 0usize;
    while let Some(ch) = chars.next() {
        if count + 1 == MAX_PREVIEW_CHARS && chars.peek().is_some() {
            preview.push('…');
            break;
        }
        preview.push(ch);
        count += 1;
    }
    preview
}

pub(super) fn file_label(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub(super) fn fill_tab(tab: &mut Tab, path: PathBuf, loaded: Loaded, indent: Indent) -> bool {
    if let Mode::View { cancelled, .. } = &tab.mode {
        cancelled.store(true, Ordering::Relaxed);
    }
    tab.paging = false;
    tab.label = file_label(&path);
    let detected = Language::detect(&path);
    tab.language = detected;
    tab.language_locked = detected != Language::Plain;
    tab.path = Some(path);
    tab.canonical = loaded.canonical().map(Path::to_path_buf);
    tab.validation = ValidationState::Idle;
    tab.validation_seq += 1;
    tab.disk_conflict = false;
    tab.external_changed = false;
    tab.draft_id = None;
    tab.draft_seq += 1;
    tab.edit_seq += 1;
    match loaded {
        Loaded::Text {
            text,
            format,
            stamp,
            ..
        } => {
            tab.format = format;
            tab.disk_encoding = Some(format.encoding());
            tab.follow = None;
            tab.mode = Mode::Edit { stamp: Some(stamp) };
            editor::load(tab.edit, &text, false);
            false
        }
        Loaded::View { file, page, .. } => {
            tab.format = file.format();
            tab.disk_encoding = Some(tab.format.encoding());
            let total = file.len();
            let bom = file.bom();
            let very_long = has_very_long_line(&page.text);
            // Reloading keeps the choice made for this file.
            let pretty = match tab.mode {
                Mode::View { pretty, .. } => pretty,
                Mode::Edit { .. } | Mode::Unloaded(_) => very_long,
            } && format::can_pretty_slice(tab.language);
            let display = if pretty {
                format::pretty_slice(tab.language, &page.text, indent)
            } else {
                page.text.clone()
            };
            tab.mode = Mode::View {
                file: Some(file),
                bom,
                start: page.start,
                end: page.end,
                total,
                raw_text: page.text,
                pretty,
                back: VecDeque::new(),
                match_end: None,
                search_done: Arc::new(AtomicU64::new(0)),
                search_hits: Arc::new(AtomicU64::new(0)),
                cancelled: Arc::new(AtomicBool::new(false)),
            };
            editor::load(tab.edit, &display, true);
            very_long
        }
    }
}

fn restore_caret(edit: HWND, saved: &SavedTab) {
    let max = editor::length(edit);
    editor::select(
        edit,
        saved.caret_start.clamp(0, max),
        saved.caret_end.clamp(0, max),
        true,
    );
}

/// Puts a draft and what the session says about it into `tab`.
pub(super) fn fill_draft_tab(
    tab: &mut Tab,
    saved: SavedTab,
    file: Option<DraftFile>,
    text: &str,
    syntax_highlight: bool,
    dark: bool,
) {
    tab.label = saved.label.clone();
    tab.language = saved.language;
    tab.language_locked = saved.language_locked;
    tab.format = saved.format;
    tab.draft_id = saved.draft_id.clone();
    tab.draft_seq = 1;
    tab.saved_draft_seq = 1;
    tab.edit_seq = 1;
    editor::load(tab.edit, text, false);
    if let (Some(path), Some(file)) = (saved.path.as_ref().map(PathBuf::from), file) {
        let stamp = saved.stamp.as_ref().map(SavedStamp::to_stamp);
        tab.disk_conflict = match &stamp {
            Some(saved) => *saved != file.disk,
            None => !file.readable,
        };
        tab.warned_stamp = tab.disk_conflict.then_some(file.disk);
        tab.canonical = file
            .canonical
            .or_else(|| saved.canonical.as_ref().map(PathBuf::from));
        tab.path = Some(path);
        tab.disk_encoding = saved.disk_encoding.or(Some(saved.format.encoding()));
        tab.mode = Mode::Edit { stamp };
    } else {
        tab.mode = Mode::Edit { stamp: None };
        tab.refresh_untitled_label();
    }
    if tab.path.is_some() || saved.dirty || !text.is_empty() {
        message(tab.edit, EM_SETMODIFY, 1, 0);
    }
    highlight_tab_now(tab, syntax_highlight, dark);
    restore_caret(tab.edit, &saved);
}

/// What was found on the disk for a tab whose file may have changed.
pub(super) struct DiskCheck {
    tab: u64,
    path: PathBuf,
    saved: Stamp,
    disk: Option<Stamp>,
    canonical: Option<PathBuf>,
}

/// A page that was read, and the file it came from.
pub(super) struct PageRead {
    tab: u64,
    /// The tab's `page_token` at the time.
    token: u64,
    file: LargeFile,
    result: io::Result<(Page, Option<(i32, i32)>)>,
    then: PageThen,
}

pub(super) enum PageThen {
    Turn(PageMove),
    GoTo,
    Match(PageMatch),
}

/// A match in the whole file, to be selected on its page.
pub(super) struct PageMatch {
    pub(super) offset: u64,
    pub(super) matched_bytes: Option<usize>,
    pub(super) query: String,
    pub(super) options: SearchOptions,
}

#[derive(Clone, Copy)]
pub(super) enum PageMove {
    Next,
    Previous,
    Jump,
}

#[cfg(test)]
pub(super) fn show_page(
    tab: &mut Tab,
    offset: u64,
    direction: PageMove,
    indent: Indent,
    syntax_highlight: bool,
    dark: bool,
) -> io::Result<bool> {
    let Mode::View {
        file: Some(file), ..
    } = &mut tab.mode
    else {
        return Err(io::ErrorKind::ResourceBusy.into());
    };
    let page = file.page(offset)?;
    let had_invalid_utf8 = page.had_invalid_utf8;
    turn_page(tab, page, direction, indent, syntax_highlight, dark);
    Ok(had_invalid_utf8)
}

/// Shows another page and keeps the way back.
fn turn_page(
    tab: &mut Tab,
    page: Page,
    direction: PageMove,
    indent: Indent,
    syntax_highlight: bool,
    dark: bool,
) {
    let Mode::View {
        start,
        back,
        match_end,
        ..
    } = &mut tab.mode
    else {
        return;
    };
    match direction {
        PageMove::Next if page.start != *start => {
            if back.len() == 256 {
                back.pop_front();
            }
            back.push_back(*start);
        }
        PageMove::Previous => {
            back.pop_back();
        }
        PageMove::Jump => back.clear(),
        PageMove::Next => {}
    }
    *match_end = None;
    put_page(tab, page, indent, syntax_highlight, dark);
}

/// Shows a page that has been read.
pub(super) fn put_page(
    tab: &mut Tab,
    page: Page,
    indent: Indent,
    syntax_highlight: bool,
    dark: bool,
) {
    let language = tab.language;
    let Mode::View {
        start,
        end,
        raw_text,
        pretty,
        ..
    } = &mut tab.mode
    else {
        return;
    };
    *start = page.start;
    *end = page.end;
    let display = if *pretty && format::can_pretty_slice(language) {
        format::pretty_slice(language, &page.text, indent)
    } else {
        page.text.clone()
    };
    *raw_text = page.text;
    editor::load(tab.edit, &display, true);
    let default_ink = highlight::default_color(dark);
    if syntax_highlight && language != Language::Plain && tab.follow.is_none() {
        let spans = highlight::tokenize(language, &display, dark);
        editor::apply_highlights(tab.edit, &spans, default_ink);
    } else {
        editor::apply_highlights(tab.edit, &[], default_ink);
    }
}
