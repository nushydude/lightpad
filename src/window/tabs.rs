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
        raw_text: Option<String>,
        pretty: bool,
        back: VecDeque<u64>,
        match_end: Option<(String, SearchOptions, u64)>,
        search_done: Arc<AtomicU64>,
        search_hits: Arc<AtomicU64>,
        cancelled: Arc<AtomicBool>,
    },
    Unloaded(Box<Unloaded>),
}

/// A tab of the last session that has not been read yet, or could not be, or an idle tab that
/// was hibernated to release its RichEdit HWND. Its editor is null until the first load attempt,
/// then empty and read-only until filled; see `Window::ensure_loaded`.
pub(super) struct Unloaded {
    pub(super) saved: SavedTab,
    session_dir: PathBuf,
    indent: Indent,
    /// Why the last attempt failed.
    pub(super) error: Option<String>,
    /// A thread is reading it.
    pub(super) loading: bool,
    /// Top visible line saved when hibernating an idle tab so scroll position is restored.
    pub(super) scroll_top_line: Option<i32>,
    /// Compact UTF-8 payload retained only for dirty tabs without a flushed Hot Exit draft.
    pub(super) hibernated_text: Option<String>,
}

/// Returns the in-memory UTF-8 text of a read tab if it is an editable text document or draft.
pub(super) fn restored_text(restored: &Restored) -> Option<&str> {
    match restored {
        Restored::Draft { text, .. } => Some(text.as_str()),
        Restored::File(Loaded::Text { text, .. }) => Some(text.as_str()),
        Restored::File(Loaded::View { .. }) => None,
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct HibernateCandidate {
    pub(super) index: usize,
    pub(super) last_active_at: Instant,
    pub(super) eligible: bool,
    pub(super) hydrated: bool,
}

/// Selects indices of hydrated, eligible tabs to hibernate so at most `hot_limit`
/// most recently used hydrated tabs stay live, and only tabs idle for at least
/// `idle_after` are evicted.
pub(super) fn select_tabs_to_hibernate(
    candidates: &[HibernateCandidate],
    now: Instant,
    hot_limit: usize,
    idle_after: Duration,
) -> Vec<usize> {
    let mut hydrated: Vec<&HibernateCandidate> = candidates.iter().filter(|c| c.hydrated).collect();
    if hydrated.len() <= hot_limit {
        return Vec::new();
    }
    hydrated.sort_by(|a, b| {
        b.last_active_at
            .cmp(&a.last_active_at)
            .then(b.index.cmp(&a.index))
    });
    hydrated[hot_limit..]
        .iter()
        .filter(|c| c.eligible && now.saturating_duration_since(c.last_active_at) >= idle_after)
        .map(|c| c.index)
        .collect()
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
            readable: Stamp::read(path).is_ok(),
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
    pub(super) page_token: u64,
    /// A thread is looking whether the file changed.
    pub(super) checking: bool,
    /// A thread is formatting the text to be saved.
    pub(super) saving: bool,
    /// Monotonic timestamp of when the tab was last shown/activated (for LRU hibernation).
    pub(super) last_active_at: Instant,
    /// Scroll top line restored after `layout()` sizes a freshly rehydrated editor HWND.
    pub(super) pending_scroll_top: Option<i32>,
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
            last_active_at: Instant::now(),
            pending_scroll_top: None,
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
            scroll_top_line: None,
            hibernated_text: None,
        }));
        tab
    }

    pub(super) fn text_rev(&self) -> TextRev {
        match self.mode {
            Mode::View {
                start, end, pretty, ..
            } => TextRev {
                edit_seq: self.edit_seq,
                page_start: start,
                page_end: end,
                pretty,
            },
            Mode::Edit { .. } | Mode::Unloaded(_) => TextRev {
                edit_seq: self.edit_seq,
                page_start: 0,
                page_end: 0,
                pretty: false,
            },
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
    pub(super) fn disk_to_check(&self) -> Option<(&Path, &Stamp)> {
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
            .and_then(|(path, _)| Stamp::read(path).ok());
        disk.is_some_and(|disk| self.note_disk(disk))
    }

    /// Raises the banner if `disk` is not the state the tab came from, and records what it warns
    /// about.
    pub(super) fn note_disk(&mut self, disk: Stamp) -> bool {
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
                sync_dirty_tab(self);
            }
        }
        // Whatever was written since the warning needs a warning of its own.
        self.check_disk();
    }

    /// Whether the editor holds no editable document: a page of a large file, or nothing yet.
    pub(super) fn is_read_only(&self) -> bool {
        !matches!(self.mode, Mode::Edit { .. })
    }

    /// Whether the tab holds a paged large-file view (as opposed to an unloaded session stub).
    pub(super) fn is_paged(&self) -> bool {
        matches!(self.mode, Mode::View { .. })
    }

    /// Whether a search has the large file.
    pub(super) fn is_paged_searching(&self) -> bool {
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

    pub(super) fn unloaded_mut(&mut self) -> Option<&mut Unloaded> {
        match &mut self.mode {
            Mode::Unloaded(unloaded) => Some(unloaded),
            _ => None,
        }
    }

    /// Whether this tab is eligible to be hibernated right now (excluding LRU/idle checks).
    fn can_hibernate(&self) -> bool {
        if self.edit.is_null()
            || self.unloaded().is_some()
            || self.formatting
            || self.polling
            || self.paging
            || self.checking
            || self.saving
            || self.follow.is_some()
            || self.disk_conflict
            || self.external_changed
            || self.is_paged_searching()
        {
            return false;
        }
        match &self.mode {
            Mode::Edit { .. } => self.path.is_some() || self.dirty(),
            Mode::View { .. } => self.path.is_some() && !self.small_view,
            Mode::Unloaded(_) => false,
        }
    }

    /// Drops this tab's RichEdit HWND/LineIndex/highlights and moves it into `Mode::Unloaded`.
    /// Returns `true` if hibernated, or `false` if skipped (e.g. dirty without flushed draft).
    fn hibernate(
        &mut self,
        session_dir: Option<&Path>,
        indent: Indent,
        allow_in_memory_dirty: bool,
    ) -> bool {
        if !self.can_hibernate() {
            return false;
        }
        let path_str = self.path.as_ref().map(|p| p.to_string_lossy().into_owned());
        let canonical = self
            .canonical
            .as_ref()
            .and_then(|p| p.to_str())
            .map(str::to_owned);
        let (saved, scroll_top_line, hibernated_text) = match &self.mode {
            Mode::Edit { stamp } => {
                let dirty = self.dirty();
                let sel = editor::selection(self.edit);
                let top_line = message(self.edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
                let (draft_id, in_mem_text) = if dirty {
                    let flushed = self.draft_id.as_deref().is_some_and(|id| {
                        self.saved_draft_seq == self.draft_seq
                            && session_dir.is_some_and(|dir| session::draft_exists(dir, id))
                    });
                    if flushed {
                        (self.draft_id.clone(), None)
                    } else if allow_in_memory_dirty {
                        (None, Some(editor::text(self.edit)))
                    } else {
                        return false;
                    }
                } else {
                    (None, None)
                };
                let saved = SavedTab {
                    draft_id,
                    path: path_str,
                    canonical,
                    label: self.label.clone(),
                    language: self.language,
                    language_locked: self.language_locked,
                    format: self.format,
                    disk_encoding: self.disk_encoding.or(Some(self.format.encoding())),
                    dirty,
                    caret_start: sel.start,
                    caret_end: sel.end,
                    stamp: stamp.as_ref().map(SavedStamp::from),
                    large_offset: None,
                    large_pretty: false,
                    pinned: self.pinned,
                };
                (saved, Some(top_line), in_mem_text)
            }
            Mode::View {
                start,
                pretty,
                cancelled,
                ..
            } => {
                cancelled.store(true, Ordering::Relaxed);
                let saved = SavedTab {
                    draft_id: None,
                    path: path_str,
                    canonical,
                    label: self.label.clone(),
                    language: self.language,
                    language_locked: self.language_locked,
                    format: self.format,
                    disk_encoding: self.disk_encoding.or(Some(self.format.encoding())),
                    dirty: false,
                    caret_start: 0,
                    caret_end: 0,
                    stamp: None,
                    large_offset: Some(*start),
                    large_pretty: *pretty,
                    pinned: self.pinned,
                };
                (saved, None, None)
            }
            Mode::Unloaded(_) => return false,
        };
        unregister_dirty_tab(self.id);
        let old_edit = std::mem::replace(&mut self.edit, null_mut());
        if !old_edit.is_null() {
            unsafe { DestroyWindow(old_edit) };
        }
        self.has_highlights = false;
        self.validation = ValidationState::Idle;
        self.validation_seq += 1;
        self.needs_validation = false;
        self.draft_id = saved.draft_id.clone();
        self.mode = Mode::Unloaded(Box::new(Unloaded {
            saved,
            session_dir: session_dir.map(Path::to_path_buf).unwrap_or_default(),
            indent,
            error: None,
            loading: false,
            scroll_top_line,
            hibernated_text,
        }));
        true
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
        let scroll_top_line = unloaded.scroll_top_line;
        let mut saved = unloaded.saved.clone();
        saved.language = self.language;
        saved.language_locked = self.language_locked;
        let loaded = match read? {
            Restored::Draft { text, file } => {
                fill_draft_tab(self, saved, file, &text, syntax_highlight, dark);
                self.pending_scroll_top = scroll_top_line;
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
        } else if !self.is_read_only() {
            restore_caret(self.edit, &saved);
            self.pending_scroll_top = scroll_top_line;
        }
        Ok(auto_wrap)
    }

    pub(super) fn dirty(&self) -> bool {
        if let Some(unloaded) = self.unloaded() {
            return self.draft_id.is_some()
                || unloaded.hibernated_text.is_some()
                || unloaded.saved.dirty;
        }
        if self.is_read_only() {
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
        !self.is_read_only()
            && (self.dirty() || (self.path.is_none() && editor::length(self.edit) > 0))
    }

    /// Whether the tab is an empty, untouched untitled buffer.
    pub(super) fn is_blank_untitled(&self) -> bool {
        !self.is_read_only()
            && self.path.is_none()
            && !self.dirty()
            && editor::length(self.edit) == 0
    }

    /// Reloads the paged view's editor from `raw_text` (or the live editor when raw) using its current `pretty` flag.
    pub(super) fn reload_view_display(&mut self, indent: Indent) {
        if let Mode::View {
            raw_text, pretty, ..
        } = &self.mode
        {
            if let Some(raw) = raw_text.as_deref() {
                let display = format_view_slice(self.language, raw, *pretty, indent);
                editor::load(self.edit, &display, true);
            } else if *pretty {
                let current = editor::text(self.edit);
                let display = format_view_slice(self.language, &current, true, indent);
                editor::load(self.edit, &display, true);
            }
        }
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
        let edit_utf16_bytes = if self.edit.is_null() {
            0
        } else {
            (editor::length(self.edit).max(0) as u64) * 2
        };
        let mode_bytes = match &self.mode {
            Mode::Edit { .. } => 0,
            Mode::Unloaded(unloaded) => unloaded
                .hibernated_text
                .as_ref()
                .map_or(0, |text| text.len() as u64),
            Mode::View { raw_text, back, .. } => {
                raw_text.as_ref().map_or(0, |s| s.capacity() as u64)
                    + (back.capacity() * size_of::<u64>()) as u64
            }
        };
        edit_utf16_bytes + mode_bytes
    }

    pub(super) fn refresh_untitled_label(&mut self) {
        if self.path.is_some() || self.is_read_only() {
            return;
        }
        let preview = editor::text_prefix(self.edit, 256);
        self.label = untitled_tab_label(&preview);
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        unregister_dirty_tab(self.id);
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

pub(super) const CLOSED_TAB_MAX_ENTRIES: usize = 16;
pub(super) const CLOSED_TAB_MAX_ENTRY_BYTES: usize = 512 * 1024;
pub(super) const CLOSED_TAB_MAX_TOTAL_BYTES: usize = 2 * 1024 * 1024;

pub(super) struct ClosedTab {
    path: Option<PathBuf>,
    label: String,
    text: Option<String>,
    language: Language,
    language_locked: bool,
}

fn closed_tab_retained_bytes(entry: &ClosedTab) -> usize {
    entry.text.as_ref().map_or(0, String::len)
        + entry.label.len()
        + entry
            .path
            .as_ref()
            .map_or(0, |p| p.as_os_str().as_encoded_bytes().len())
}

/// Pushes a closed tab entry while enforcing per-entry and per-window total byte caps.
pub(super) fn push_closed_tab(closed: &mut Vec<ClosedTab>, entry: ClosedTab) -> bool {
    if entry.path.is_none() && entry.text.is_none() {
        return false;
    }
    if entry
        .text
        .as_ref()
        .is_some_and(|t| t.len() > CLOSED_TAB_MAX_ENTRY_BYTES)
    {
        return false;
    }
    closed.push(entry);
    while closed.len() > CLOSED_TAB_MAX_ENTRIES
        || closed.iter().map(closed_tab_retained_bytes).sum::<usize>() > CLOSED_TAB_MAX_TOTAL_BYTES
    {
        closed.remove(0);
    }
    true
}

impl Window {
    pub(super) fn create_editor(&self, instance: HINSTANCE) -> HWND {
        let edit = editor::create(self.hwnd, instance, self.fonts.edit);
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
    pub(super) fn activate(&mut self, tab_idx: usize) {
        if tab_idx >= self.tabs.len() {
            return;
        }
        let old = self.selected().map(|tab| tab.id);
        let new = Some(self.tabs[tab_idx].id);
        let left = if old == new {
            self.split_left
        } else {
            // Only a same-document split brings its tab back to the left, beside the clone.
            let same_document = matches!(self.split_mode, SplitMode::SplitEditor { .. });
            old.filter(|_| self.right_tab_id() == new && !same_document)
        };
        self.show_tab(tab_idx, left);
        self.focus_editor();
    }

    /// Keeps the active tab after the one at `removed` is gone. If that was the active tab, the
    /// other split pane or a neighbour takes over.
    fn activate_after_removal(&mut self, removed: usize) {
        let other_pane = self
            .split_left
            .filter(|_| removed == self.active)
            .and_then(|id| self.tabs.iter().position(|tab| tab.id == id));
        let next = other_pane.unwrap_or_else(|| {
            let shift = usize::from(removed < self.active);
            (self.active - shift).min(self.tabs.len() - 1)
        });
        if removed == self.active {
            self.active = usize::MAX;
        } else {
            self.active = next;
        }
        self.activate(next);
    }

    /// Makes the editor of a restored tab that has none yet.
    pub(super) fn ensure_editor(&mut self, tab_idx: usize) -> bool {
        if self.tabs[tab_idx].edit.is_null() {
            let edit = self.create_editor(unsafe { GetModuleHandleW(null()) });
            if edit.is_null() {
                return false;
            }
            message(edit, EM_SETREADONLY, 1, 0);
            self.tabs[tab_idx].edit = edit;
        }
        true
    }

    /// Reads a restored tab if that has not happened yet, or failed before. Anything that needs the
    /// text of a tab the user may not have looked at calls this first; false means there is none.
    /// A file that takes long to read is not there yet either: `Job::TabRead` follows.
    pub(super) fn ensure_loaded(&mut self, tab_idx: usize) -> bool {
        self.ensure_loaded_by(&[tab_idx], Instant::now() + QUICK);
        self.tabs
            .get(tab_idx)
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

    /// Starts reading a disk/draft-backed unloaded tab without allocating a RichEdit HWND yet.
    /// Used by `find_all_tabs` so 0-match tabs never allocate a control.
    /// Tabs holding an in-memory `hibernated_text` are searched directly by borrow instead.
    pub(super) fn start_unloaded_read(
        &mut self,
        tab_idx: usize,
    ) -> Option<Pending<io::Result<Restored>>> {
        let unloaded = self.tabs.get(tab_idx)?.unloaded()?;
        if unloaded.loading || unloaded.hibernated_text.is_some() {
            return None;
        }
        let tab = &mut self.tabs[tab_idx];
        let (id, path) = (tab.id, tab.path.clone());
        let Mode::Unloaded(unloaded) = &mut tab.mode else {
            return None;
        };
        #[cfg(test)]
        LOAD_ATTEMPTS.with(|count| count.set(count.get() + 1));
        unloaded.loading = true;
        let (saved, dir) = (unloaded.saved.clone(), unloaded.session_dir.clone());
        Some(self.worker.start(
            move || read_restored(&saved, path, &dir),
            move |read| Job::TabRead { tab: id, read },
        ))
    }

    /// Starts to read a restored tab, unless it has been read or that is already going on.
    fn start_load(&mut self, tab_idx: usize) -> Option<Pending<io::Result<Restored>>> {
        if self.tabs.get(tab_idx)?.unloaded()?.loading || !self.ensure_editor(tab_idx) {
            return None;
        }
        // In-memory hibernated dirty untitled drafts rehydrate instantaneously without disk I/O.
        if self.tabs[tab_idx].path.is_none() {
            if let Some(text) = self.tabs[tab_idx]
                .unloaded_mut()
                .and_then(|u| u.hibernated_text.take())
            {
                self.finish_load(tab_idx, Ok(Restored::Draft { text, file: None }));
                return None;
            }
        }
        let tab = &mut self.tabs[tab_idx];
        let (id, path) = (tab.id, tab.path.clone());
        let Mode::Unloaded(unloaded) = &mut tab.mode else {
            return None;
        };
        if let Some(text) = unloaded.hibernated_text.take() {
            unloaded.loading = true;
            return Some(self.worker.start(
                move || {
                    Ok(Restored::Draft {
                        text,
                        file: path.as_deref().map(DraftFile::read),
                    })
                },
                move |read| Job::TabRead { tab: id, read },
            ));
        }
        #[cfg(test)]
        LOAD_ATTEMPTS.with(|count| count.set(count.get() + 1));
        unloaded.loading = true;
        let (saved, dir) = (unloaded.saved.clone(), unloaded.session_dir.clone());
        Some(self.worker.start(
            move || read_restored(&saved, path, &dir),
            move |read| Job::TabRead { tab: id, read },
        ))
    }

    /// Fills a tab with what `start_load` read. Returns whether it holds its text now.
    pub(super) fn finish_load(&mut self, tab_idx: usize, read: io::Result<Restored>) -> bool {
        if read.is_ok() && !self.ensure_editor(tab_idx) {
            if let Some(unloaded) = self.tabs[tab_idx].unloaded_mut() {
                unloaded.loading = false;
                unloaded.error = Some("Lightpad couldn't create a text buffer.".into());
            }
            return false;
        }
        let (syntax_highlight, dark) = (self.syntax_highlight, self.dark);
        let tab = &mut self.tabs[tab_idx];
        let loaded = tab.load(read, syntax_highlight, dark);
        if let Mode::Unloaded(unloaded) = &mut tab.mode {
            unloaded.loading = false;
        }
        match (loaded, &mut tab.mode) {
            (Ok(auto_wrap), _) => {
                tab.needs_validation = true;
                self.wrap_for(auto_wrap);
                self.sync_hibernate_timer();
                true
            }
            (Err(error), Mode::Unloaded(unloaded)) => {
                unloaded.error = Some(error.to_string());
                false
            }
            (Err(_), _) => false,
        }
    }

    /// Arms or disarms `HIBERNATE_TIMER` based on whether more than `HOT_HYDRATED_TABS` are live.
    pub(super) fn sync_hibernate_timer(&self) {
        let hydrated = self.tabs.iter().filter(|t| t.unloaded().is_none()).count();
        unsafe {
            if hydrated > HOT_HYDRATED_TABS {
                SetTimer(self.hwnd, HIBERNATE_TIMER, HIBERNATE_TIMER_MS, None);
            } else {
                KillTimer(self.hwnd, HIBERNATE_TIMER);
            }
        }
    }

    /// Shows the tab of a file the user opened again, which also retries one that can't be read.
    pub(super) fn focus_or_retry_tab(&mut self, tab_idx: usize) {
        if tab_idx == self.active {
            self.ensure_loaded(tab_idx);
        }
        self.activate(tab_idx);
    }

    pub(super) fn show_tab(&mut self, tab_idx: usize, left: Option<u64>) {
        // Keep the previously active tab hot for instant Ctrl+Tab ping-ponging.
        let now = Instant::now();
        if let Some(prev) = self.tabs.get_mut(self.active) {
            prev.last_active_at = now;
        }
        if let Some(next) = self.tabs.get_mut(tab_idx) {
            next.last_active_at = now;
        }
        // A failure is not repeated while the tab just stays active: a dead share takes seconds.
        let tried = self.tabs[tab_idx]
            .unloaded()
            .is_some_and(|held| held.error.is_some());
        if tab_idx != self.active || !tried {
            self.ensure_loaded(tab_idx);
        }
        self.cancel_live_search();
        self.save_active_search_ui();
        self.clone_focused &= self.active == tab_idx;
        self.split_left = left;
        self.active = tab_idx;
        self.notice.clear();
        self.sync_panel_for_mode();
        self.load_active_search_ui();
        self.layout();
        self.update_preview(false);
        self.update_title();
        self.schedule_stale_pane();
        self.sync_hibernate_timer();
    }
}

#[derive(Clone, Copy)]
enum LoadEncoding {
    Auto,
    Forced(Encoding),
    Preferred(Encoding),
}

#[cfg(test)]
pub(super) fn load(path: &Path) -> io::Result<Loaded> {
    load_with_progress(path, LoadEncoding::Auto, || false, |_, _| {})
}

pub(super) fn load_with_preferred_encoding(
    path: &Path,
    preferred_encoding: Option<Encoding>,
) -> io::Result<Loaded> {
    let hint = preferred_encoding.map_or(LoadEncoding::Auto, LoadEncoding::Preferred);
    load_with_progress(path, hint, || false, |_, _| {})
}

fn open_file_in_worker(
    path: &Path,
    replace: Option<ReloadSpec>,
    is_cancelled: impl Fn() -> bool,
    mut on_progress: impl FnMut(u64, u64),
) -> io::Result<Loaded> {
    let forced_encoding = replace.and_then(|spec| spec.forced_encoding);
    let preferred_encoding = replace.and_then(|spec| spec.preferred_encoding);
    let data = if replace.is_some_and(|spec| spec.paged) {
        let encoding = forced_encoding.or(preferred_encoding);
        document::open_paged(path, encoding, &is_cancelled, &mut on_progress)
            .and_then(|opened| finish_opened(path, opened, &is_cancelled))
    } else {
        let hint = match (forced_encoding, preferred_encoding) {
            (Some(enc), _) => LoadEncoding::Forced(enc),
            (None, Some(enc)) => LoadEncoding::Preferred(enc),
            (None, None) => LoadEncoding::Auto,
        };
        load_with_progress(path, hint, &is_cancelled, &mut on_progress)
    };
    // Retry here: probing can read megabytes, which must not happen on the UI thread.
    let data = match data {
        Err(error) if error.kind() == io::ErrorKind::InvalidData && replace.is_none() => {
            let fallback = document::probe_open_failure(path).map(|hint| match hint {
                OpenEncodingHint::LegacySingleByte => Encoding::Windows1252,
                OpenEncodingHint::BomlessUtf16 { suggested } => suggested,
            });
            match fallback {
                Some(enc) => {
                    load_with_progress(path, LoadEncoding::Forced(enc), &is_cancelled, on_progress)
                }
                None => Err(error),
            }
        }
        data => data,
    };
    data.and_then(|mut loaded| {
        if let (Loaded::View { file, page, .. }, Some(at)) =
            (&mut loaded, replace.and_then(|spec| spec.restore_page))
        {
            // The file may have become shorter.
            let last = file.len().saturating_sub(PAGE_BYTES);
            *page = file.page(if at < file.len() { at } else { last })?;
        }
        Ok(loaded)
    })
}

fn load_with_progress(
    path: &Path,
    encoding: LoadEncoding,
    cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(u64, u64),
) -> io::Result<Loaded> {
    let opened = match encoding {
        LoadEncoding::Auto => document::open_with_encoding(path, None, &cancelled, on_progress)?,
        LoadEncoding::Forced(enc) => {
            document::open_with_encoding(path, Some(enc), &cancelled, on_progress)?
        }
        LoadEncoding::Preferred(enc) => {
            document::open_with_preferred_encoding(path, Some(enc), &cancelled, on_progress)?
        }
    };
    finish_opened(path, opened, cancelled)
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
    /// Hibernates idle background tabs beyond `HOT_HYDRATED_TABS` when `HIBERNATE_TIMER` fires.
    pub(super) fn hibernate_idle_tabs(&mut self, win_idx: usize) {
        self.hibernate_idle_tabs_at(
            win_idx,
            Instant::now(),
            HOT_HYDRATED_TABS,
            HIBERNATE_IDLE_DURATION,
        );
    }

    pub(super) fn hibernate_idle_tabs_at(
        &mut self,
        win_idx: usize,
        now: Instant,
        hot_limit: usize,
        idle_after: Duration,
    ) -> usize {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return 0;
        };
        let active = window.active;
        let left_id = window.left_tab().map(|t| t.id);
        let right_id = window.right_tab_id();
        let candidates: Vec<HibernateCandidate> = window
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let shown = index == active || Some(tab.id) == left_id || Some(tab.id) == right_id;
                HibernateCandidate {
                    index,
                    last_active_at: tab.last_active_at,
                    eligible: !shown && tab.can_hibernate(),
                    hydrated: tab.unloaded().is_none(),
                }
            })
            .collect();
        let evict = select_tabs_to_hibernate(&candidates, now, hot_limit, idle_after);
        if evict.is_empty() {
            window.sync_hibernate_timer();
            return 0;
        }
        let session_dir = self.session_dir.clone();
        let allow_in_memory_dirty = session_dir.is_none();
        let indent = self.format_options.indent;
        let mut hibernated = 0usize;
        let mut needs_autosave = false;
        for idx in evict {
            let tab = &mut window.tabs[idx];
            if tab.hibernate(session_dir.as_deref(), indent, allow_in_memory_dirty) {
                hibernated += 1;
            } else if tab.dirty() && session_dir.is_some() {
                needs_autosave = true;
            }
        }
        window.sync_hibernate_timer();
        if needs_autosave {
            self.schedule_autosave(win_idx);
        }
        hibernated
    }

    pub(super) fn force_reload_active_tab(&mut self, win_idx: usize) {
        let Some(window) = self.windows.get_mut(win_idx) else {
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
            let Some(tab) = self.windows[index].tab_mut(tab_id) else {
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
    pub(super) fn open_file_without_draft(&mut self, win_idx: usize) {
        let window = &mut self.windows[win_idx];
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
        sync_dirty_tab(tab);
        self.preserved_draft_ids.insert(id);
        if let Some(dir) = &self.session_dir {
            // The next snapshot no longer says which file the draft belongs to.
            if session::backup_manifest(dir).is_err() {
                self.manifest_backup_failed = true;
            }
        }
        window.ensure_loaded(active);
        window.show_tab(active, window.split_left);
        window.notice = "Opened the saved file; the unreadable draft is kept on disk".into();
        self.schedule_autosave(win_idx);
        self.run_validation_for_active(win_idx);
    }

    /// Reads a page of the paged viewer and does with it what `then` says.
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

    pub(super) fn new_tab(&mut self, win_idx: usize, loaded: Option<(PathBuf, Loaded)>) -> bool {
        let id = self.id();
        let window = &mut self.windows[win_idx];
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
        self.schedule_autosave(win_idx);
        if has_loaded {
            self.run_validation_for_active(win_idx);
        }
        true
    }

    pub(super) fn open_paths(&mut self, win_idx: usize, paths: Vec<PathBuf>) {
        self.open_into(win_idx, paths, None);
    }

    fn open_into(&mut self, win_idx: usize, paths: Vec<PathBuf>, replace: Option<ReloadSpec>) {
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
                if let Some((open_win, open_tab)) = open {
                    let hwnd = self.windows[open_win].hwnd;
                    self.windows[open_win].focus_or_retry_tab(open_tab);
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
            self.windows[win_idx].active_requests.insert(
                req_id,
                ActiveRequest {
                    kind,
                    cancelled: Arc::clone(&item_cancelled),
                },
            );
            queued.push((path.clone(), req_id, item_cancelled));
        }
        let window = &mut self.windows[win_idx];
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
        let worker = self.worker();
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
                let data = open_file_in_worker(&path, replace, is_cancelled, on_progress);
                if !worker.try_send(Job::Opened {
                    window: id,
                    request_id,
                    path,
                    data,
                    replace,
                }) {
                    return;
                }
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
        let win_idx = self
            .index_by_id(origin_window_id)
            .filter(|&i| self.windows[i].active_requests.contains_key(&request_id))
            .or_else(|| {
                self.windows
                    .iter()
                    .position(|w| w.active_requests.contains_key(&request_id))
            })?;
        let win = &mut self.windows[win_idx];
        let req = win.active_requests.remove(&request_id)?;
        let cancelled = req.cancelled.load(Ordering::Relaxed);
        win.sync_pending_ui();
        win.stop_progress_timer_if_idle();
        win.layout();
        Some((win_idx, cancelled))
    }

    pub(super) fn remove_tab_by_id(&mut self, window_id: u64, tab_id: u64) {
        let Some(win_idx) = self.index_by_id(window_id) else {
            return;
        };
        let Some(tab_idx) = self.windows[win_idx].tab_pos(tab_id) else {
            return;
        };
        self.settle_autosave();
        self.windows[win_idx].cancel_tab_requests(tab_id);
        let removed = self.windows[win_idx].tabs.remove(tab_idx);
        if let Some(draft_id) = &removed.draft_id {
            self.retire_draft(draft_id);
        }
        let window = &mut self.windows[win_idx];
        let text = if removed.path.is_none() {
            if !removed.is_read_only()
                && !removed.edit.is_null()
                && editor::length(removed.edit) > 0
            {
                Some(editor::text(removed.edit))
            } else {
                removed
                    .unloaded()
                    .and_then(|u| u.hibernated_text.clone())
                    .filter(|t| !t.is_empty())
            }
        } else {
            None
        };
        if removed.path.is_some() || text.is_some() {
            push_closed_tab(
                &mut window.closed_tabs,
                ClosedTab {
                    path: removed.path.clone(),
                    label: removed.label.clone(),
                    text,
                    language: removed.language,
                    language_locked: removed.language_locked,
                },
            );
        }
        unregister_dirty_tab(removed.id);
        if !removed.edit.is_null() {
            unsafe { DestroyWindow(removed.edit) };
        }
        if self.windows[win_idx].tabs.is_empty() {
            self.windows[win_idx].cancel_pending();
            if self.windows.len() == 1 && !self.shutting_down_for_update {
                if let Some(dir) = &self.session_dir {
                    session::clear_session(dir, &self.preserved_draft_ids);
                }
            }
            self.destroy_window(win_idx);
        } else {
            self.windows[win_idx].activate_after_removal(tab_idx);
            self.windows[win_idx].sync_hibernate_timer();
            self.schedule_autosave(win_idx);
        }
    }

    pub(super) fn reopen_closed_tab(&mut self, win_idx: usize) {
        let Some(closed) = self.windows[win_idx].closed_tabs.pop() else {
            self.windows[win_idx].set_notice("No recently closed tabs");
            return;
        };
        if let Some(path) = closed.path {
            self.open_paths(win_idx, vec![path]);
        } else if let Some(body) = closed.text {
            if self.new_tab(win_idx, None) {
                let win = &mut self.windows[win_idx];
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
                    sync_dirty_tab(tab);
                }
                win.update_title();
                win.layout();
                self.schedule_autosave(win_idx);
                self.run_validation_for_active(win_idx);
            }
        }
    }

    pub(super) fn close_other_tabs(&mut self, win_idx: usize) {
        let active_id = match self.windows[win_idx].selected() {
            Some(tab) => tab.id,
            None => return,
        };
        let to_close: Vec<usize> = self.windows[win_idx]
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| t.id != active_id && !t.pinned)
            .map(|(i, _)| i)
            .rev()
            .collect();
        for tab_idx in to_close {
            self.queue_close_tab(win_idx, tab_idx);
        }
    }

    pub(super) fn close_tabs_right(&mut self, win_idx: usize) {
        let active = self.windows[win_idx].active;
        let len = self.windows[win_idx].tabs.len();
        for tab_idx in (active + 1..len).rev() {
            if !self.windows[win_idx].tabs[tab_idx].pinned {
                self.queue_close_tab(win_idx, tab_idx);
            }
        }
    }

    pub(super) fn queue_close_tab(&mut self, win_idx: usize, tab_idx: usize) {
        if tab_idx >= self.windows[win_idx].tabs.len() {
            return;
        }
        let window_id = self.windows[win_idx].id;
        let tab_id = self.windows[win_idx].tabs[tab_idx].id;
        if !self.windows[win_idx].tabs[tab_idx].dirty() {
            self.remove_tab_by_id(window_id, tab_id);
        } else {
            self.deferred
                .push_back(ModalTask::CloseTabFlow { window_id, tab_id });
        }
    }

    pub(super) fn move_tab(
        &mut self,
        from: usize,
        tab_idx: usize,
        to: usize,
        insert: Option<usize>,
    ) {
        if tab_idx >= self.windows[from].tabs.len() {
            return;
        }
        if from == to {
            let window = &mut self.windows[from];
            let moving_pinned = window.tabs[tab_idx].pinned;
            let pinned_remaining = window
                .tabs
                .iter()
                .enumerate()
                .filter(|&(i, t)| i != tab_idx && t.pinned)
                .count();
            let raw_target = insert.unwrap_or_else(|| window.tabs.len().saturating_sub(1));
            let target = clamp_tab_insert(
                moving_pinned,
                pinned_remaining,
                window.tabs.len().saturating_sub(1),
                raw_target,
            );
            if target != tab_idx {
                let active_id = window.selected().map(|t| t.id);
                let split_left = window.split_left;
                window.save_active_search_ui();
                let tab = window.tabs.remove(tab_idx);
                window.tabs.insert(target, tab);
                // Reordering never changes which tab is active or which tabs sit in Split/Compare panes.
                window.active = active_id
                    .and_then(|id| window.tab_pos(id))
                    .unwrap_or(target);
                window.split_left = split_left;
                window.settle_split();
                window.layout();
                window.update_title();
                self.schedule_autosave(from);
            }
            return;
        }
        self.windows[from].save_active_search_ui();
        self.windows[to].save_active_search_ui();
        // A tab that was not read yet is read once it is shown in the other window.
        if !self.windows[from].ensure_editor(tab_idx) {
            return;
        }
        let edit = self.windows[from].tabs[tab_idx].edit;
        unsafe { ShowWindow(edit, SW_HIDE) };
        if unsafe { SetParent(edit, self.windows[to].hwnd) }.is_null() {
            self.windows[from].layout();
            let hwnd = self.windows[from].hwnd;
            self.push_alert(hwnd, "Lightpad couldn't move the tab to that window.");
            return;
        }
        let tab = self.windows[from].tabs.remove(tab_idx);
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
        let has_moved_reqs = !moved_reqs.is_empty() || tab.is_paged_searching();
        let target = &mut self.windows[to];
        for (req_id, req) in moved_reqs {
            target.active_requests.insert(req_id, req);
        }
        target.sync_pending_ui();
        if has_moved_reqs {
            target.start_progress_timer();
        }
        let pinned_count = target.tabs.iter().filter(|t| t.pinned).count();
        let raw_insert = insert.unwrap_or(target.tabs.len());
        let new_index = clamp_tab_insert(tab.pinned, pinned_count, target.tabs.len(), raw_insert);
        if target.active >= new_index && !target.tabs.is_empty() {
            target.active += 1;
        }
        editor::set_font(edit, target.fonts.edit);
        editor::set_view(edit, target.wrap, target.zoom);
        editor::set_visual_aids(edit, target.visual_aids);
        target.tabs.insert(new_index, tab);
        target.activate(new_index);
        let target_handle = target.hwnd;

        let source = &mut self.windows[from];
        if source.tabs.is_empty() && source.pending == 0 {
            self.destroy_window(from);
        } else if source.tabs.is_empty() {
            self.new_tab(from, None);
        } else {
            source.activate_after_removal(tab_idx);
        }
        unsafe { SetForegroundWindow(target_handle) };
        if let Some(target) = self.index(target_handle) {
            self.windows[target].focus_editor();
            self.schedule_autosave(target);
        }
    }

    pub(super) fn detach(&mut self, win_idx: usize, tab_idx: usize, at: Option<POINT>) {
        if let Some(to) = self.new_window(false, at) {
            let new_id = self.windows[to].id;
            self.move_tab(win_idx, tab_idx, to, None);
            if let Some(new_idx) = self.index_by_id(new_id) {
                if self.windows[new_idx].tabs.is_empty() {
                    self.destroy_window(new_idx);
                }
            }
        }
    }

    pub(super) fn drop_tab(&mut self, win_idx: usize, x: i32, y: i32) {
        let window = &mut self.windows[win_idx];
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
        let own = &self.windows[win_idx];
        let over_bar =
            (0..client(own.hwnd).right).contains(&x) && (0..own.chrome.top()).contains(&y);
        if let Some(target) = self.index(hovered).or(over_bar.then_some(win_idx)) {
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
            if target != win_idx || local.y < target_top {
                self.move_tab(win_idx, tab, target, before);
            } else if local.y > detach_y {
                self.detach(win_idx, tab, Some(point));
            }
        } else {
            self.detach(win_idx, tab, Some(point));
        }
    }

    pub(super) fn tab_picker_entries(&self, win_idx: usize) -> (Vec<PickerItem>, Vec<(u64, u64)>) {
        let multi_win = self.windows.len() > 1;
        build_tab_picker(
            std::iter::once(win_idx)
                .chain((0..self.windows.len()).filter(|&i| i != win_idx))
                .flat_map(|w_idx| {
                    let win = &self.windows[w_idx];
                    let win_label = multi_win.then(|| format!("Window {}", w_idx + 1));
                    win.tabs
                        .iter()
                        .map(move |tab| (tab, win_label.clone(), (win.id, tab.id)))
                }),
        )
    }
}

/// Clamps a destination index so pinned tabs stay grouped in `0..pinned_count`.
fn clamp_tab_insert(
    is_pinned: bool,
    pinned_count: usize,
    total_without_tab: usize,
    raw: usize,
) -> usize {
    if is_pinned {
        raw.min(pinned_count).min(total_without_tab)
    } else {
        raw.clamp(pinned_count, total_without_tab)
    }
}

pub(super) fn build_tab_picker<'a, T>(
    rows: impl IntoIterator<Item = (&'a Tab, Option<String>, T)>,
) -> (Vec<PickerItem>, Vec<T>) {
    let rows: Vec<_> = rows.into_iter().collect();
    let entries: Vec<OpenTabEntry<'_>> = rows
        .iter()
        .map(|(tab, win_label, _)| OpenTabEntry {
            label: tab.label.as_str(),
            path: tab.path.as_deref(),
            dirty: tab.dirty(),
            pinned: tab.pinned,
            window_label: win_label.as_deref(),
        })
        .collect();
    let items = picker::build_tab_picker_items(&entries);
    let targets = rows.into_iter().map(|(_, _, id)| id).collect();
    (items, targets)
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
    tab.needs_validation = true;
    tab.has_highlights = false;
    tab.search.in_selection = None;
    tab.search.anchor = None;
    tab.disk_conflict = false;
    tab.external_changed = false;
    tab.draft_id = None;
    tab.draft_seq += 1;
    tab.edit_seq += 1;
    let auto_wrap = match loaded {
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
            let display = format_view_slice(tab.language, &page.text, pretty, indent);
            editor::load(tab.edit, &display, true);
            tab.mode = Mode::View {
                file: Some(file),
                bom,
                start: page.start,
                end: page.end,
                total,
                raw_text: pretty.then_some(page.text),
                pretty,
                back: VecDeque::new(),
                match_end: None,
                search_done: Arc::new(AtomicU64::new(0)),
                search_hits: Arc::new(AtomicU64::new(0)),
                cancelled: Arc::new(AtomicBool::new(false)),
            };
            very_long
        }
    };
    sync_dirty_tab(tab);
    auto_wrap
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

pub(super) fn restore_scroll_top(edit: HWND, scroll_top_line: Option<i32>) {
    let Some(target_top) = scroll_top_line.filter(|&line| line > 0) else {
        return;
    };
    let current_top = message(edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as i32;
    let delta = target_top - current_top;
    if delta != 0 {
        message(edit, EM_LINESCROLL, 0, delta as isize);
    }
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
    sync_dirty_tab(tab);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_tab_insert_respects_pinned_boundary() {
        // Same window [P0, P1, U2, U3]: removing P0 leaves pinned_count=1, total_without=3.
        assert_eq!(clamp_tab_insert(true, 1, 3, 0), 0);
        assert_eq!(clamp_tab_insert(true, 1, 3, 3), 1);

        // Same window [P0, P1, U2, U3]: removing U3 leaves pinned_count=2, total_without=3.
        assert_eq!(clamp_tab_insert(false, 2, 3, 0), 2);
        assert_eq!(clamp_tab_insert(false, 2, 3, 1), 2);
        assert_eq!(clamp_tab_insert(false, 2, 3, 3), 3);

        // Cross-window into [P0, U1]: pinned_count=1, total=2.
        assert_eq!(clamp_tab_insert(true, 1, 2, 2), 1);
        assert_eq!(clamp_tab_insert(false, 1, 2, 0), 1);
        assert_eq!(clamp_tab_insert(false, 1, 2, 2), 2);

        // No pinned tabs: full range.
        assert_eq!(clamp_tab_insert(false, 0, 3, 0), 0);
        assert_eq!(clamp_tab_insert(false, 0, 3, 9), 3);
    }

    #[test]
    fn select_tabs_to_hibernate_keeps_hot_lru_and_respects_idle_and_eligibility() {
        let now = Instant::now();
        let old = now - Duration::from_secs(120);
        let fresh = now - Duration::from_secs(10);
        let idle = Duration::from_secs(60);

        let candidates = vec![
            HibernateCandidate {
                index: 0,
                last_active_at: old,
                eligible: true,
                hydrated: true,
            },
            HibernateCandidate {
                index: 1,
                last_active_at: old + Duration::from_secs(5),
                eligible: false, // e.g., unflushed dirty tab or split pane
                hydrated: true,
            },
            HibernateCandidate {
                index: 2,
                last_active_at: old + Duration::from_secs(10),
                eligible: true,
                hydrated: false, // already hibernated
            },
            HibernateCandidate {
                index: 3,
                last_active_at: fresh,
                eligible: true,
                hydrated: true,
            },
            HibernateCandidate {
                index: 4,
                last_active_at: now - Duration::from_secs(5),
                eligible: true,
                hydrated: true,
            },
            HibernateCandidate {
                index: 5,
                last_active_at: now - Duration::from_secs(1),
                eligible: true,
                hydrated: true,
            },
            HibernateCandidate {
                index: 6,
                last_active_at: now,
                eligible: true,
                hydrated: true,
            },
        ];

        // Hot limit 4 with 6 hydrated tabs (0, 1, 3, 4, 5, 6):
        // Hot 4 are 6, 5, 4, 3. Cold 2 are 1 (ineligible) and 0 (eligible & idle).
        assert_eq!(select_tabs_to_hibernate(&candidates, now, 4, idle), vec![0]);

        // If hot limit >= hydrated count (6), nothing is evicted even if old.
        assert!(select_tabs_to_hibernate(&candidates, now, 6, idle).is_empty());

        // If idle threshold is higher than age, nothing is evicted.
        assert!(select_tabs_to_hibernate(&candidates, now, 4, Duration::from_secs(300)).is_empty());
    }

    #[test]
    fn closed_tabs_enforces_per_entry_total_bytes_and_count_caps() {
        let mut closed = Vec::new();
        let make_untitled = |size: usize, label: &str| ClosedTab {
            path: None,
            label: label.into(),
            text: Some("x".repeat(size)),
            language: Language::Plain,
            language_locked: false,
        };
        let make_file = |name: &str| ClosedTab {
            path: Some(PathBuf::from(name)),
            label: name.into(),
            text: None,
            language: Language::Plain,
            language_locked: false,
        };

        // Per-entry cap rejects untitled buffers > 512 KiB.
        assert!(!push_closed_tab(
            &mut closed,
            make_untitled(CLOSED_TAB_MAX_ENTRY_BYTES + 1, "huge")
        ));
        assert!(closed.is_empty());

        // Total byte cap (2 MiB) evicts oldest entries.
        for i in 0..5 {
            assert!(push_closed_tab(
                &mut closed,
                make_untitled(500 * 1024, &format!("u{i}"))
            ));
        }
        let total: usize = closed.iter().map(closed_tab_retained_bytes).sum();
        assert!(total <= CLOSED_TAB_MAX_TOTAL_BYTES);
        assert_eq!(closed.len(), 4);
        assert_eq!(closed[0].label, "u1");
        assert_eq!(closed[3].label, "u4");

        // Disk tabs have no retained text body and are capped only by count (16).
        closed.clear();
        for i in 0..20 {
            assert!(push_closed_tab(
                &mut closed,
                make_file(&format!("f{i}.txt"))
            ));
        }
        assert_eq!(closed.len(), CLOSED_TAB_MAX_ENTRIES);
        assert_eq!(closed[0].label, "f4.txt");
        assert_eq!(closed[15].label, "f19.txt");
    }

    #[test]
    fn split_clone_lazy_and_clear_guards() {
        assert!(!should_clear_split_clone(false, true, 100));
        assert!(!should_clear_split_clone(true, false, 0));
        assert!(should_clear_split_clone(true, true, 0));
        assert!(should_clear_split_clone(true, false, 42));

        assert!(!needs_lazy_hwnd(false, true));
        assert!(!needs_lazy_hwnd(true, false));
        assert!(needs_lazy_hwnd(true, true));
    }
}
