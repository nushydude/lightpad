//! Tab mode enums, restore/reload specs, loaded payloads, and bounded closed-tab history.

use std::{
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64},
    },
};

use crate::{
    document::{Encoding, FileFormat, Language, LargeFile, Page, Stamp},
    format::Indent,
    search::SearchOptions,
    session::{self, SavedTab},
};

use super::io_restore::load_with_preferred_encoding;

pub(in crate::window) enum Mode {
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
        match_end: Option<(String, SearchOptions, u64, u64)>,
        search_done: Arc<AtomicU64>,
        search_hits: Arc<AtomicU64>,
        cancelled: Arc<AtomicBool>,
    },
    Unloaded(Box<Unloaded>),
}

/// A tab of the last session that has not been read yet, or could not be, or an idle tab that
/// was hibernated to release its RichEdit HWND. Its editor is null until the first load attempt,
/// then empty and read-only until filled; see `Window::ensure_loaded`.
pub(in crate::window) struct Unloaded {
    pub(in crate::window) saved: SavedTab,
    pub(super) session_dir: PathBuf,
    pub(super) indent: Indent,
    /// Why the last attempt failed.
    pub(in crate::window) error: Option<String>,
    /// A thread is reading it.
    pub(in crate::window) loading: bool,
    /// Top visible line saved when hibernating an idle tab so scroll position is restored.
    pub(in crate::window) scroll_top_line: Option<i32>,
    /// Compact UTF-8 payload retained only for dirty tabs without a flushed Hot Exit draft.
    pub(in crate::window) hibernated_text: Option<String>,
}

/// Returns the in-memory UTF-8 text of a read tab if it is an editable text document or draft.
pub(in crate::window) fn restored_text(restored: &Restored) -> Option<&str> {
    match restored {
        Restored::Draft { text, .. } => Some(text.as_str()),
        Restored::File(Loaded::Text { text, .. }) => Some(text.as_str()),
        Restored::File(Loaded::View { .. }) => None,
    }
}

/// What a restored tab stands for, read from the disk.
pub(in crate::window) enum Restored {
    Draft {
        text: String,
        file: Option<DraftFile>,
    },
    File(Loaded),
}

/// The file that a draft belongs to.
pub(in crate::window) struct DraftFile {
    pub(super) disk: Stamp,
    pub(super) readable: bool,
    pub(super) canonical: Option<PathBuf>,
}

impl DraftFile {
    pub(in crate::window) fn read(path: &Path) -> Self {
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
pub(super) fn read_restored(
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

pub(in crate::window) struct OpenBatch {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::window) id: u64,
    pub(in crate::window) label: String,
    pub(in crate::window) done: Arc<AtomicU64>,
    pub(in crate::window) total: Arc<AtomicU64>,
    pub(in crate::window) cancelled: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::window) struct ReloadSpec {
    pub(in crate::window) tab_id: u64,
    pub(in crate::window) reload_token: u64,
    pub(in crate::window) expected_edit_seq: u64,
    pub(super) forced_encoding: Option<Encoding>,
    pub(super) preferred_encoding: Option<Encoding>,
    pub(in crate::window) restore_pos: Option<(i32, i32, i32)>,
    /// The page to come back to in the paged viewer.
    pub(super) restore_page: Option<u64>,
    /// Use the paged viewer although the file may be small.
    pub(in crate::window) paged: bool,
    /// Follow the end of the file from now on, or no longer.
    pub(in crate::window) follow: Option<bool>,
}

impl ReloadSpec {
    pub(in crate::window) fn new(tab_id: u64, reload_token: u64, expected_edit_seq: u64) -> Self {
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

pub(in crate::window) enum Loaded {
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
    pub(in crate::window) fn canonical(&self) -> Option<&Path> {
        match self {
            Self::Text { canonical, .. } | Self::View { canonical, .. } => canonical.as_deref(),
        }
    }
}

pub(super) const CLOSED_TAB_MAX_ENTRIES: usize = 16;
pub(super) const CLOSED_TAB_MAX_ENTRY_BYTES: usize = 512 * 1024;
pub(super) const CLOSED_TAB_MAX_TOTAL_BYTES: usize = 2 * 1024 * 1024;

pub(in crate::window) struct ClosedTab {
    pub(super) path: Option<PathBuf>,
    pub(super) label: String,
    pub(super) text: Option<String>,
    pub(super) language: Language,
    pub(super) language_locked: bool,
}

pub(super) fn closed_tab_retained_bytes(entry: &ClosedTab) -> usize {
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
