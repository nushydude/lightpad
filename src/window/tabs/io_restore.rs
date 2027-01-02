//! File loading, worker reading, lazy tab restore, and filling tabs from loaded files or drafts.

use std::{
    collections::VecDeque,
    io,
    path::{Path, PathBuf},
    ptr::null,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use windows_sys::Win32::{
    Foundation::HWND,
    System::LibraryLoader::GetModuleHandleW,
    UI::Controls::{EM_GETFIRSTVISIBLELINE, EM_LINESCROLL, EM_SETMODIFY, EM_SETREADONLY},
};

#[cfg(test)]
use crate::window::LOAD_ATTEMPTS;
use crate::{
    document::{self, Encoding, Language, OpenEncodingHint, Opened, PAGE_BYTES},
    editor::{self, message},
    format::{self, Indent},
    session::{SavedStamp, SavedTab},
    window::{
        Job, Pending, QUICK, ValidationState, Window, format_view_slice, highlight_tab_now,
        sync_dirty_tab,
    },
};

use super::{
    mode::{DraftFile, Loaded, Mode, ReloadSpec, Restored, read_restored},
    state::Tab,
};

#[derive(Clone, Copy)]
enum LoadEncoding {
    Auto,
    Forced(Encoding),
    Preferred(Encoding),
}

#[cfg(test)]
pub(in crate::window) fn load(path: &Path) -> io::Result<Loaded> {
    load_with_progress(path, LoadEncoding::Auto, || false, |_, _| {})
}

pub(in crate::window) fn load_with_preferred_encoding(
    path: &Path,
    preferred_encoding: Option<Encoding>,
) -> io::Result<Loaded> {
    let hint = preferred_encoding.map_or(LoadEncoding::Auto, LoadEncoding::Preferred);
    load_with_progress(path, hint, || false, |_, _| {})
}

pub(super) fn open_file_in_worker(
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

impl Window {
    /// Makes the editor of a restored tab that has none yet.
    pub(in crate::window) fn ensure_editor(&mut self, tab_idx: usize) -> bool {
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
    pub(in crate::window) fn ensure_loaded(&mut self, tab_idx: usize) -> bool {
        self.ensure_loaded_by(&[tab_idx], Instant::now() + QUICK);
        self.tabs
            .get(tab_idx)
            .is_some_and(|tab| tab.unloaded().is_none())
    }

    /// `ensure_loaded` for several tabs at once, waiting until `until` for all of them.
    pub(in crate::window) fn ensure_loaded_by(&mut self, indices: &[usize], until: Instant) {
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
    pub(in crate::window) fn start_unloaded_read(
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
    pub(in crate::window) fn finish_load(
        &mut self,
        tab_idx: usize,
        read: io::Result<Restored>,
    ) -> bool {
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
}

pub(in crate::window) fn file_label(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub(in crate::window) fn fill_tab(
    tab: &mut Tab,
    path: PathBuf,
    loaded: Loaded,
    indent: Indent,
) -> bool {
    if let Mode::View { cancelled, .. } = &tab.mode {
        cancelled.store(true, Ordering::Relaxed);
    }
    tab.paging.loading = false;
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
            tab.follow.active = None;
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

pub(super) fn restore_caret(edit: HWND, saved: &SavedTab) {
    let max = editor::length(edit);
    editor::select(
        edit,
        saved.caret_start.clamp(0, max),
        saved.caret_end.clamp(0, max),
        true,
    );
}

pub(in crate::window) fn restore_scroll_top(edit: HWND, scroll_top_line: Option<i32>) {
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
pub(in crate::window) fn fill_draft_tab(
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
