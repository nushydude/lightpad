//! Core `Tab` struct, grouped state sub-structs, and tab query/disk/display methods.

use std::{
    mem::size_of,
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::atomic::Ordering,
    time::Instant,
};

use windows_sys::Win32::{Foundation::HWND, UI::Controls::EM_SETMODIFY};

use crate::{
    document::{Encoding, FileFormat, Language, Stamp},
    editor::{self, message},
    format::Indent,
    session::SavedTab,
    window::{
        Follow, TabSearchState, TextRev, ValidationState, format_view_slice, sync_dirty_tab,
        unregister_dirty_tab,
    },
};

use super::{
    mode::{Mode, Unloaded},
    reorder_close::untitled_tab_label,
};

/// Monotonic recency and pending scroll restoration state for LRU tab hibernation.
pub(in crate::window) struct HibernationState {
    /// Monotonic timestamp of when the tab was last shown/activated (for LRU hibernation).
    pub(in crate::window) last_active_at: Instant,
    /// Scroll top line restored after `layout()` sizes a freshly rehydrated editor HWND.
    pub(in crate::window) pending_scroll_top: Option<i32>,
}

impl Default for HibernationState {
    fn default() -> Self {
        Self {
            last_active_at: Instant::now(),
            pending_scroll_top: None,
        }
    }
}

/// Live file-tailing state for a paged view tab.
#[derive(Default)]
pub(in crate::window) struct FollowState {
    pub(in crate::window) active: Option<Follow>,
    /// A thread is looking for new text in the file. It can hang if the file is out of reach.
    pub(in crate::window) polling: bool,
}

/// Paged-view mode and in-flight page-read state.
#[derive(Default)]
pub(in crate::window) struct PagingState {
    /// A file that could be edited is in the paged viewer, to follow its end.
    pub(in crate::window) small_view: bool,
    /// A thread is reading a page and has the file.
    pub(in crate::window) loading: bool,
    pub(in crate::window) token: u64,
}

pub(in crate::window) struct Tab {
    pub(in crate::window) id: u64,
    /// Null only while `Mode::Unloaded` has not been tried.
    pub(in crate::window) edit: HWND,
    pub(in crate::window) path: Option<PathBuf>,
    /// `path` as resolved when it was last read or written, to compare without the disk.
    pub(in crate::window) canonical: Option<PathBuf>,
    pub(in crate::window) label: String,
    pub(in crate::window) format: FileFormat,
    pub(in crate::window) disk_encoding: Option<Encoding>,
    pub(in crate::window) language: Language,
    pub(in crate::window) language_locked: bool,
    pub(in crate::window) mode: Mode,
    pub(in crate::window) edit_seq: u64,
    pub(in crate::window) reload_token: u64,
    pub(in crate::window) formatting: bool,
    pub(in crate::window) validation_seq: u64,
    pub(in crate::window) validation: ValidationState,
    /// Edited since the last validation and highlight pass started.
    pub(in crate::window) needs_validation: bool,
    pub(in crate::window) has_highlights: bool,
    pub(in crate::window) draft_id: Option<String>,
    pub(in crate::window) draft_seq: u64,
    pub(in crate::window) saved_draft_seq: u64,
    pub(in crate::window) disk_conflict: bool,
    pub(in crate::window) external_changed: bool,
    pub(super) warned_stamp: Option<Stamp>,
    pub(in crate::window) pinned: bool,
    pub(in crate::window) follow: FollowState,
    pub(in crate::window) paging: PagingState,
    /// A thread is looking whether the file changed.
    pub(in crate::window) checking: bool,
    /// A thread is formatting the text to be saved.
    pub(in crate::window) saving: bool,
    pub(in crate::window) hibernate: HibernationState,
    pub(in crate::window) search: TabSearchState,
}

impl Tab {
    pub(in crate::window) fn new(id: u64, edit: HWND) -> Self {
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
            follow: FollowState::default(),
            paging: PagingState::default(),
            checking: false,
            saving: false,
            hibernate: HibernationState::default(),
            search: TabSearchState::default(),
        }
    }

    /// A tab that stands for a saved one without reading it.
    pub(in crate::window) fn unread(
        id: u64,
        saved: SavedTab,
        session_dir: PathBuf,
        indent: Indent,
    ) -> Self {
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

    pub(in crate::window) fn text_rev(&self) -> TextRev {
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
    pub(in crate::window) fn is_file(&self, path: &Path, canonical: Option<&Path>) -> bool {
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
    pub(in crate::window) fn resolve_target(&self, path: &Path) -> Option<PathBuf> {
        if self.path.as_deref() == Some(path) {
            self.canonical.clone()
        } else {
            std::fs::canonicalize(path).ok()
        }
    }

    /// The file to compare with the tab and the state it had, unless a banner is up already.
    pub(in crate::window) fn disk_to_check(&self) -> Option<(&Path, &Stamp)> {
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
    pub(in crate::window) fn check_disk(&mut self) -> bool {
        let disk = self
            .disk_to_check()
            .and_then(|(path, _)| Stamp::read(path).ok());
        disk.is_some_and(|disk| self.note_disk(disk))
    }

    /// Raises the banner if `disk` is not the state the tab came from, and records what it warns
    /// about.
    pub(in crate::window) fn note_disk(&mut self, disk: Stamp) -> bool {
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
    pub(in crate::window) fn keep_buffer(&mut self) {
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
    pub(in crate::window) fn is_read_only(&self) -> bool {
        !matches!(self.mode, Mode::Edit { .. })
    }

    /// Whether the tab holds a paged large-file view (as opposed to an unloaded session stub).
    pub(in crate::window) fn is_paged(&self) -> bool {
        matches!(self.mode, Mode::View { .. })
    }

    /// Whether a search has the large file.
    pub(in crate::window) fn is_paged_searching(&self) -> bool {
        matches!(self.mode, Mode::View { file: None, .. }) && !self.paging.loading
    }

    pub(in crate::window) fn unloaded(&self) -> Option<&Unloaded> {
        match &self.mode {
            Mode::Unloaded(unloaded) => Some(unloaded),
            _ => None,
        }
    }

    pub(in crate::window) fn unloaded_mut(&mut self) -> Option<&mut Unloaded> {
        match &mut self.mode {
            Mode::Unloaded(unloaded) => Some(unloaded),
            _ => None,
        }
    }

    pub(in crate::window) fn dirty(&self) -> bool {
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
    pub(in crate::window) fn needs_recovery(&self) -> bool {
        !self.is_read_only()
            && (self.dirty() || (self.path.is_none() && editor::length(self.edit) > 0))
    }

    /// Whether the tab is an empty, untouched untitled buffer.
    pub(in crate::window) fn is_blank_untitled(&self) -> bool {
        !self.is_read_only()
            && self.path.is_none()
            && !self.dirty()
            && editor::length(self.edit) == 0
    }

    /// Reloads the paged view's editor from `raw_text` (or the live editor when raw) using its current `pretty` flag.
    pub(in crate::window) fn reload_view_display(&mut self, indent: Indent) {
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

    pub(in crate::window) fn extension(&self) -> Option<String> {
        self.path
            .as_deref()
            .and_then(Path::extension)
            .and_then(|ext| ext.to_str())
            .map(str::to_owned)
    }

    pub(in crate::window) fn memory_bytes(&self) -> u64 {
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

    pub(in crate::window) fn refresh_untitled_label(&mut self) {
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
