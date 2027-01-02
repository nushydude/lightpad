//! Split panes: the second editor, side-by-side comparison and following a growing file.

use std::cell::RefCell;
use std::collections::HashMap;

use super::*;
use crate::diff::{DiffKind, DiffOptions};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ComparePrefs {
    options: DiffOptions,
    in_flight: Option<DiffOptions>,
}

thread_local! {
    /// Per-window compare options (kept out of `Window` to avoid modifying `src/window.rs`).
    static COMPARE_PREFS: RefCell<HashMap<u64, ComparePrefs>> = RefCell::new(HashMap::new());
}

fn format_compare_notice(summary: &DiffSummary, options: DiffOptions) -> String {
    let ws_tag = if options.ignore_whitespace {
        " · ignore ws"
    } else {
        ""
    };
    format!("Compared: {}{ws_tag}", summary.counts_text())
}

/// A paged file whose end is being followed.
#[derive(Default)]
pub(super) struct Follow {
    /// Go to the end, wherever the view is.
    pub(super) jump: bool,
    /// The page, pane and view at the last look, while the jump waits. It is dropped if the user moves on.
    pub(super) jump_from: Option<(u64, HWND, editor::ViewPlace)>,
    /// The page last shown because it was the end of the file, which may have grown since.
    tail_page: Option<u64>,
    /// The pane that was last scrolled to the end, and its view then. A pane that has become too
    /// short to show the end still follows it until the user scrolls up.
    rested: Option<(HWND, editor::ViewPlace)>,
    /// Why nothing new appears.
    pub(super) problem: Option<&'static str>,
}

impl Follow {
    /// Starts at the end of the file.
    pub(super) fn from_end() -> Self {
        Self {
            jump: true,
            ..Self::default()
        }
    }
}

/// Identifies the text a tab's editor holds: the edit revision and, in the paged viewer, the page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TextRev {
    pub(super) edit_seq: u64,
    pub(super) page_start: u64,
    pub(super) page_end: u64,
    pub(super) pretty: bool,
}

/// The texts in the two panes of a comparison.
pub(super) type ComparedText = [(u64, TextRev); 2];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SplitMode {
    #[default]
    None,
    Compare {
        right_tab_id: u64,
        hunk_index: usize,
    },
    /// Two different tabs side by side.
    TwoTabs { right_tab_id: u64 },
    /// A second view of a tab, which stays on the right when another tab is opened on the left.
    SplitEditor { right_tab_id: u64 },
}

/// The comparison on screen.
pub(super) struct Comparison {
    text: ComparedText,
    edits: [HWND; 2],
    pub(super) options: DiffOptions,
    pub(super) summary: DiffSummary,
}

/// A step to the next or previous difference, or to the first one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiffStep {
    First,
    Next,
    Previous,
}

impl Window {
    /// The focused pane is the one commands act on: its tab is the active tab.
    pub(super) fn focus_pane(&mut self, edit: HWND) {
        if edit.is_null() {
            return;
        }
        let left = self.left_tab().map(|tab| tab.id);
        let on_clone = edit == self.split_clone && self.clone_tab().is_some();
        let index = if on_clone {
            Some(self.active)
        } else {
            self.tabs.iter().position(|tab| tab.edit == edit)
        };
        let Some(index) = index else {
            return;
        };
        if index == self.active {
            if self.clone_focused != on_clone {
                self.clone_focused = on_clone;
                refresh(self.hwnd);
            }
        } else if Some(self.tabs[index].id) == left {
            self.show_tab(index, None);
        } else if Some(self.tabs[index].id) == self.right_tab_id() {
            self.show_tab(index, left);
        }
    }

    /// The editor whose caret and selection commands use.
    pub(super) fn active_edit(&self) -> HWND {
        if self.clone_focused && self.clone_tab().is_some() && !self.split_clone.is_null() {
            return self.split_clone;
        }
        self.selected().map_or(null_mut(), |tab| tab.edit)
    }

    pub(super) fn right_tab_id(&self) -> Option<u64> {
        match self.split_mode {
            SplitMode::None => None,
            SplitMode::Compare { right_tab_id, .. }
            | SplitMode::TwoTabs { right_tab_id }
            | SplitMode::SplitEditor { right_tab_id } => Some(right_tab_id),
        }
    }

    /// The tab in the left (or only) pane; the active tab may be the one on the right.
    pub(super) fn left_tab(&self) -> Option<&Tab> {
        self.split_left
            .and_then(|id| self.tab(id))
            .or_else(|| self.selected())
    }

    /// The tab shown a second time by the clone.
    pub(super) fn clone_tab(&self) -> Option<&Tab> {
        self.selected().filter(|tab| {
            self.split_left.is_none()
                && self.split_mode
                    == SplitMode::SplitEditor {
                        right_tab_id: tab.id,
                    }
        })
    }

    /// Returns false, changing nothing, if one of the two tabs can't be read.
    pub(super) fn set_split(&mut self, mode: SplitMode) -> bool {
        let before = std::mem::replace(&mut self.split_mode, mode);
        if let Some(right) = self.right_tab_id() {
            let right = self.tab_pos(right);
            for index in [Some(self.active), right].into_iter().flatten() {
                if !self.ensure_loaded(index) {
                    self.split_mode = before;
                    let tab = &self.tabs[index];
                    let loading = tab.unloaded().is_some_and(|held| held.loading);
                    self.notice = if loading {
                        format!("{} is still being opened", tab.label)
                    } else {
                        format!("{} can't be read", tab.label)
                    };
                    self.layout();
                    return false;
                }
            }
        }
        self.split_left = None;
        self.clone_focused = false;
        self.layout();
        self.update_preview(false);
        self.schedule_stale_pane();
        self.focus_editor();
        true
    }

    /// Ends a split whose tabs are gone, or that would show one tab twice without being a
    /// same-document split.
    pub(super) fn settle_split(&mut self) {
        let active = self.selected().map(|tab| tab.id);
        let open = |id: u64| self.tabs.iter().any(|tab| tab.id == id);
        let right = self.right_tab_id().filter(|&id| open(id));
        let left = self
            .split_left
            .filter(|&id| right == active && Some(id) != right && open(id));
        self.split_left = left;
        let same_document = matches!(self.split_mode, SplitMode::SplitEditor { .. });
        if right.is_none() || (right == active && left.is_none() && !same_document) {
            self.split_mode = SplitMode::None;
        }
    }

    pub(super) fn split_pane_active(&self) -> bool {
        self.right_tab_id()
            .is_some_and(|id| self.tabs.iter().any(|tab| tab.id == id))
    }

    /// Runs the timer only while the active tab follows its file.
    pub(super) fn sync_follow_timer(&mut self) {
        let on = self
            .selected()
            .is_some_and(|tab| tab.follow.active.is_some());
        if on != self.follow_timer {
            self.follow_timer = on;
            unsafe {
                if on {
                    SetTimer(self.hwnd, FOLLOW_TIMER, FOLLOW_POLL_MS, None);
                } else {
                    KillTimer(self.hwnd, FOLLOW_TIMER);
                }
            }
        }
    }

    /// Whether new text in a followed file scrolls into view: the user is at its end.
    pub(super) fn follows_end(&self) -> bool {
        let Some(tab) = self.selected() else {
            return false;
        };
        let (
            Some(follow),
            Mode::View {
                start, end, total, ..
            },
        ) = (&tab.follow.active, &tab.mode)
        else {
            return false;
        };
        let edit = self.active_edit();
        let rested = || {
            follow.rested.is_some_and(|(pane, old)| {
                let place = editor::view_place(edit);
                pane == edit
                    && (place.width, place.height) == (old.width, old.height)
                    && place.top >= old.top
                    && !editor::has_selection(edit)
            })
        };
        let waits = || {
            follow.jump_from.is_none_or(|(page, pane, old)| {
                let place = editor::view_place(edit);
                page == *start
                    && (pane != edit
                        || (place.width, place.height) != (old.width, old.height)
                        || place.top == old.top)
            })
        };
        (follow.jump && waits())
            || ((end == total || follow.tail_page == Some(*start))
                && (editor::rests_at_end(edit) || rested()))
    }

    /// Goes back to the end after something other than the user moved the view. `followed` tells
    /// whether it was at the end before.
    pub(super) fn keep_following(&mut self, followed: bool) {
        let edit = self.active_edit();
        if let Some(follow) = self
            .selected_mut()
            .and_then(|tab| tab.follow.active.as_mut())
        {
            if followed {
                follow.jump_from = None;
            }
            let followed = followed && !follow.jump;
            if followed {
                editor::scroll_to_end(edit);
            }
            follow.rested = followed.then(|| (edit, editor::view_place(edit)));
        }
    }

    /// Shows what `document::follow` found in the active tab's file.
    fn show_followed(
        &mut self,
        grown: LargeFile,
        page: Option<Page>,
        restarted: bool,
        to_end: bool,
        indent: Indent,
    ) {
        let (syntax_highlight, dark) = (self.syntax_highlight, self.dark);
        let active = self.active_edit();
        let clone = self
            .clone_tab()
            .map(|_| self.split_clone)
            .filter(|edit| !edit.is_null());
        let clone_rev = self.clone_rev;
        let clone_tab_id = self.clone_tab;
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let tab_edit = tab.edit;
        let clone_is_current = clone_tab_id == tab.id && clone_rev == Some(tab.text_rev());
        let Mode::View {
            file,
            bom,
            start,
            total,
            raw_text,
            pretty,
            back,
            match_end,
            ..
        } = &mut tab.mode
        else {
            return;
        };
        if restarted {
            tab.format = grown.format();
            tab.disk_encoding = Some(tab.format.encoding());
            tab.edit_seq += 1;
        }
        *bom = grown.bom();
        *total = grown.len();
        *file = Some(grown);
        let panes: Vec<_> = [Some(tab_edit), clone]
            .into_iter()
            .flatten()
            .map(|edit| {
                let at_end = if edit == active {
                    to_end
                } else {
                    editor::rests_at_end(edit)
                };
                (edit, at_end)
            })
            .collect();
        if let Some(page) = page {
            let same_page = !restarted && page.start == *start;
            if !same_page {
                back.clear();
                *match_end = None;
            }
            let added = if same_page && !*pretty {
                let current_raw = raw_text
                    .as_deref()
                    .map(std::borrow::Cow::Borrowed)
                    .unwrap_or_else(|| std::borrow::Cow::Owned(editor::text(tab_edit)));
                page.text
                    .strip_prefix(current_raw.as_ref())
                    .map(str::to_owned)
            } else {
                None
            };
            if let (Some(added), Mode::View { end, raw_text, .. }) = (added, &mut tab.mode) {
                *end = page.end;
                if let Some(raw) = raw_text.as_mut() {
                    raw.push_str(&added);
                } else {
                    *raw_text = Some(page.text);
                }
                editor::append(tab_edit, &added);
                if let Some(clone) = clone.filter(|_| clone_is_current) {
                    editor::append(clone, &added);
                    self.clone_rev = Some(tab.text_rev());
                }
            } else {
                let view = editor::view_state(tab_edit);
                put_page(tab, page, indent, syntax_highlight, dark);
                if same_page {
                    editor::restore_view(tab_edit, &view, None);
                } else {
                    editor::collapse_to_end(tab_edit);
                }
            }
        }
        if let (Some(follow), Mode::View { start, .. }) = (&mut tab.follow.active, &tab.mode) {
            follow.problem = None;
            if to_end {
                follow.tail_page = Some(*start);
                if std::mem::take(&mut follow.jump) {
                    editor::collapse_to_end(active);
                }
            }
        }
        self.sync_clone();
        for (edit, _) in panes.into_iter().filter(|&(_, at_end)| at_end) {
            editor::scroll_to_end(edit);
        }
        self.keep_following(to_end);
    }

    /// What the panes of a comparison show, or `None` when nothing is being compared.
    pub(super) fn compared_text(&self) -> Option<(ComparedText, [HWND; 2])> {
        let SplitMode::Compare { right_tab_id, .. } = self.split_mode else {
            return None;
        };
        let right = self.tab(right_tab_id)?;
        let sides = [self.left_tab()?, right];
        Some((
            sides.map(|tab| (tab.id, tab.text_rev())),
            sides.map(|tab| tab.edit),
        ))
    }

    pub(super) fn compare_options(&self) -> DiffOptions {
        COMPARE_PREFS.with(|prefs| {
            prefs
                .borrow()
                .get(&self.id)
                .map_or_else(DiffOptions::default, |p| p.options)
        })
    }

    fn set_compare_options(&self, options: DiffOptions) {
        COMPARE_PREFS.with(|prefs| {
            let mut map = prefs.borrow_mut();
            let entry = map.entry(self.id).or_default();
            entry.options = options;
            if entry.options == DiffOptions::default() && entry.in_flight.is_none() {
                map.remove(&self.id);
            }
        });
    }

    fn set_compare_in_flight(&self, options: Option<DiffOptions>) {
        COMPARE_PREFS.with(|prefs| {
            let mut map = prefs.borrow_mut();
            if let Some(opt) = options {
                map.entry(self.id).or_default().in_flight = Some(opt);
            } else if let Some(entry) = map.get_mut(&self.id) {
                entry.in_flight = None;
                if entry.options == DiffOptions::default() {
                    map.remove(&self.id);
                }
            }
        });
    }

    fn take_compare_in_flight(&self) -> Option<DiffOptions> {
        COMPARE_PREFS.with(|prefs| {
            let mut map = prefs.borrow_mut();
            let entry = map.get_mut(&self.id)?;
            let used = entry.in_flight.take();
            if entry.options == DiffOptions::default() && entry.in_flight.is_none() {
                map.remove(&self.id);
            }
            used
        })
    }

    pub(super) fn clear_compare_prefs(&self) {
        COMPARE_PREFS.with(|prefs| {
            prefs.borrow_mut().remove(&self.id);
        });
    }

    /// Drops the colours of a comparison that has ended, and has a changed one done again: at once
    /// if it is small, else after a pause.
    pub(super) fn sync_comparison(&mut self) {
        let shown = self.compared_text();
        // Another page has nothing to do with the old colours, but an edit moves few of them.
        let page = |(tab, rev): (u64, TextRev)| (tab, rev.page_start, rev.pretty);
        let ended = |old: &Comparison| {
            shown.is_none_or(|(text, edits)| {
                edits != old.edits || text.map(page) != old.text.map(page)
            })
        };
        if let Some(old) = self.compare.comparison.take_if(|old| ended(old)) {
            for edit in old.edits {
                editor::set_diff_bands(edit, Vec::new());
            }
        }
        let Some((text, edits)) = shown else {
            self.compare.pending_step = None;
            self.clear_compare_prefs();
            return;
        };
        // The user has gone on to edit, so the caret must stay.
        if self
            .compare
            .pending_step
            .take_if(|(_, of)| *of != text)
            .is_some()
        {
            self.notice.clear();
        }
        let options = self.compare_options();
        if self
            .compare
            .comparison
            .as_ref()
            .is_some_and(|c| c.text == text && c.options == options)
        {
            return;
        }
        if compared_units(edits) <= COMPARE_LIVE_UNITS {
            self.compare_now(text, edits);
        } else {
            unsafe { SetTimer(self.hwnd, COMPARE_TIMER, COMPARE_DEBOUNCE_MS, None) };
        }
    }

    fn compare_now(&mut self, text: ComparedText, edits: [HWND; 2]) {
        let [left, right] = edits.map(editor::raw_utf16);
        let options = self.compare_options();
        self.set_compare_in_flight(None);
        self.show_comparison(
            text,
            edits,
            diff::diff_units_with_options(&left, &right, options),
        );
    }

    pub(super) fn show_comparison(
        &mut self,
        text: ComparedText,
        edits: [HWND; 2],
        summary: DiffSummary,
    ) {
        let options = self.compare_options();
        if let Some(used) = self.take_compare_in_flight() {
            if used != options {
                self.sync_comparison();
                return;
            }
        }
        let [left_spans, right_spans] = summary.inline_spans();
        let bands = summary.bands();
        for ((edit, side_bands), (kind, spans)) in edits.into_iter().zip(bands).zip([
            (DiffKind::Removed, left_spans),
            (DiffKind::Added, right_spans),
        ]) {
            editor::set_diff_bands(edit, side_bands);
            editor::set_diff_inline(edit, kind, spans.to_vec());
        }
        if self.compare.pending_step.is_none() {
            self.notice = format_compare_notice(&summary, options);
        }
        self.compare.comparison = Some(Comparison {
            text,
            edits,
            options,
            summary,
        });
    }

    /// Makes the clone show the text of its tab's editor and returns what changed, if known.
    /// A comparison of that text is brought up to date too.
    pub(super) fn sync_clone(&mut self) -> Option<editor::Change> {
        self.sync_comparison();
        let tab = self.clone_tab()?;
        let (id, edit, read_only, rev) = (tab.id, tab.edit, tab.is_read_only(), tab.text_rev());
        if self.ensure_split_clone().is_null() {
            return None;
        }
        if self.clone_tab == id && self.clone_rev == Some(rev) {
            return None;
        }
        // A clone that is read-only still shows a page of a large file.
        let mirrored = self
            .clone_rev
            .filter(|_| {
                self.clone_tab == id && !read_only && !editor::is_read_only(self.split_clone)
            })
            .map(|old| editor::mirror(edit, self.split_clone, rev.edit_seq == old.edit_seq + 1));
        let mut agree = true;
        let change = if let Some(editor::Mirrored::Changed(change)) = mirrored {
            Some(change)
        } else if let Some(editor::Mirrored::Same) = mirrored {
            None
        } else {
            let view = (self.clone_tab == id).then(|| editor::view_state(self.split_clone));
            let units = editor::raw_utf16(edit);
            editor::load_utf16(self.split_clone, &units, read_only);
            // Direct UTF-16 streaming avoids the UTF-16 -> UTF-8 -> UTF-16 round-trip and
            // preserves exact code units (including unpaired surrogates).
            agree = read_only
                || !matches!(
                    editor::mirror(edit, self.split_clone, false),
                    editor::Mirrored::Differs
                );
            self.highlight_clone();
            if let Some(view) = view {
                editor::restore_view(self.split_clone, &view, None);
            }
            None
        };
        self.clone_tab = id;
        self.clone_rev = agree.then_some(rev);
        change
    }

    /// Repeats an edit made in the clone in its tab's editor, whose undo history it joins.
    /// Returns that editor if its text changed.
    pub(super) fn take_clone_edit(&mut self) -> Option<HWND> {
        let tab = self.clone_tab()?;
        let (id, edit, rev) = (tab.id, tab.edit, tab.text_rev());
        if tab.is_read_only() || self.clone_tab != id || self.clone_rev != Some(rev) {
            // The clone was not showing this text, so its content must not replace the document.
            self.clone_rev = None;
            self.sync_clone();
            return None;
        }
        self.clone_rev = match editor::mirror(self.split_clone, edit, true) {
            editor::Mirrored::Same => return None,
            // Both now hold the revision `text_changed` is about to record.
            editor::Mirrored::Changed(_) => Some(TextRev {
                edit_seq: rev.edit_seq + 1,
                ..rev
            }),
            editor::Mirrored::Differs => None,
        };
        Some(edit)
    }

    /// Recolours the clone for the current language and theme.
    pub(super) fn highlight_clone(&self) {
        if self.split_clone.is_null() {
            return;
        }
        let coloured = self.clone_tab().filter(|tab| tab.follow.active.is_none());
        let language = coloured.map_or(Language::Plain, |tab| tab.language);
        highlight_edit_now(self.split_clone, language, self.syntax_highlight, self.dark);
    }
}

fn compared_units(edits: [HWND; 2]) -> i32 {
    let [left, right] = edits.map(editor::length);
    left.saturating_add(right)
}

impl App {
    /// Follows the keyboard focus from one split pane to the other. Waits for the mouse button,
    /// because the panes can move when the active tab changes.
    pub(super) fn sync_pane_focus(&mut self) {
        let focus = unsafe { GetFocus() };
        if focus.is_null() || editor::key_down(VK_LBUTTON) {
            return;
        }
        if let Some(index) = self.index(unsafe { GetAncestor(focus, GA_ROOT) }) {
            self.windows[index].focus_pane(focus);
        }
    }

    pub(super) fn other_tab_picker_entries(&self, win_idx: usize) -> (Vec<PickerItem>, Vec<u64>) {
        let Some(win) = self.windows.get(win_idx) else {
            return (Vec::new(), Vec::new());
        };
        let active_id = win.selected().map(|t| t.id);
        tabs::build_tab_picker(
            win.tabs
                .iter()
                .filter(|tab| Some(tab.id) != active_id)
                .map(|tab| (tab, None, tab.id)),
        )
    }

    pub(super) fn start_compare_with_tab(&mut self, win_idx: usize, right_tab_id: u64) {
        let mode = SplitMode::Compare {
            right_tab_id,
            hunk_index: 0,
        };
        if self.windows[win_idx].set_split(mode) {
            self.step_diff(win_idx, DiffStep::First);
        }
    }

    /// Starts following the file in the active tab, resumes at its end, or stops if it is there.
    pub(super) fn toggle_follow(&mut self, win_idx: usize) {
        let window = &mut self.windows[win_idx];
        let following = window.follows_end();
        let window_id = window.id;
        let Some(tab) = window.selected_mut().filter(|tab| tab.unloaded().is_none()) else {
            return;
        };
        if !tab.is_read_only() || (tab.paging.small_view && following) {
            // A small file goes to the paged viewer and comes back when that is over.
            let (tab_id, dirty) = (tab.id, tab.dirty());
            if tab.path.is_none() || dirty {
                window.notice = "Save this file before following it".into();
                refresh(window.hwnd);
            } else {
                self.schedule_follow(window_id, tab_id, !following);
            }
            return;
        }
        tab.follow.active = (!following).then(Follow::from_end);
        window.notice.clear();
        window.sync_follow_timer();
        refresh(window.hwnd);
        // Followed text has no syntax colours: colouring the page for every new line is too slow.
        self.run_validation_for_active(win_idx);
        if following {
            editor::scroll_to_end(self.windows[win_idx].active_edit());
        }
        self.poll_followed(win_idx);
    }

    /// Looks for new text in the active tab's file on another thread, one look at a time.
    pub(super) fn poll_followed(&mut self, win_idx: usize) {
        let window = &mut self.windows[win_idx];
        let to_end = window.follows_end();
        let edit = window.active_edit();
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if let (Some(follow), Mode::View { start, .. }) = (&mut tab.follow.active, &tab.mode) {
            follow.jump &= to_end;
            // Taken anew each time, as the pane and its size may have changed.
            follow.jump_from = follow
                .jump
                .then(|| (*start, edit, editor::view_place(edit)));
        }
        let (Some(_), false, Some(path)) = (&tab.follow.active, tab.follow.polling, &tab.path)
        else {
            return;
        };
        let Mode::View {
            file: Some(file),
            start,
            end,
            ..
        } = &tab.mode
        else {
            return;
        };
        let from = file.follow_from(*start, *end, to_end);
        let path = path.clone();
        let (id, rev) = (tab.id, tab.text_rev());
        tab.follow.polling = true;
        let worker = self.worker();
        let reply = worker.clone();
        if !worker.spawn(move || {
            reply.send(Job::Followed {
                tab: id,
                rev,
                to_end,
                result: document::follow(&path, &from),
            });
        }) {
            if let Some(tab) = self.windows[win_idx].selected_mut() {
                tab.follow.polling = false;
            }
        }
    }

    pub(super) fn finish_poll(
        &mut self,
        id: u64,
        rev: TextRev,
        to_end: bool,
        result: io::Result<Followed>,
    ) {
        let indent = self.format_options.indent;
        let Some((index, pos)) = self.find_tab(id) else {
            return;
        };
        let window = &mut self.windows[index];
        window.tabs[pos].follow.polling = false;
        // If anything changed since, the next look starts from there.
        let current = pos == window.active && window.follows_end() == to_end;
        let tab = &mut window.tabs[pos];
        let searching = matches!(tab.mode, Mode::View { file: None, .. });
        if !current || searching || tab.text_rev() != rev {
            return;
        }
        let Some(follow) = &mut tab.follow.active else {
            return;
        };
        // The view may reach the end of this page after the file has outgrown it.
        if let Mode::View {
            start, end, total, ..
        } = &tab.mode
        {
            if end == total {
                follow.tail_page = Some(*start);
            }
        }
        let mut restarted_file = false;
        match result {
            Err(_) => follow.problem = Some("the file can't be read right now"),
            Ok(Followed::Restarted) => {
                follow.problem = Some("the file was replaced, scroll to the end to see it");
            }
            Ok(Followed::Unchanged) => {
                follow.problem = None;
                if std::mem::take(&mut follow.jump) {
                    editor::collapse_to_end(window.active_edit());
                    window.keep_following(true);
                }
            }
            Ok(Followed::Grown {
                file,
                page,
                restarted,
            }) => {
                restarted_file = restarted;
                window.show_followed(file, page, restarted, to_end, indent);
                if restarted {
                    window.notice = "The file was replaced or cut short".into();
                } else if to_end {
                    window.notice.clear();
                }
            }
        }
        refresh(window.hwnd);
        if restarted_file {
            self.mark_search_results_stale(id);
        }
    }

    /// Compares what the panes show unless that is done already. Returns false if the result
    /// has to come from another thread.
    pub(super) fn update_comparison(&mut self, win_idx: usize) -> bool {
        let window = &mut self.windows[win_idx];
        unsafe { KillTimer(window.hwnd, COMPARE_TIMER) };
        let Some((text, edits)) = window.compared_text() else {
            return false;
        };
        let options = window.compare_options();
        if window
            .compare
            .comparison
            .as_ref()
            .is_some_and(|c| c.text == text && c.options == options)
        {
            return true;
        }
        if compared_units(edits) <= COMPARE_UI_UNITS {
            window.compare_now(text, edits);
            return true;
        }
        if !window.compare.comparing {
            window.compare.comparing = true;
            window.set_compare_in_flight(Some(options));
            let id = window.id;
            let [left, right] = edits.map(editor::raw_utf16);
            let worker = self.worker();
            thread::spawn(move || {
                let summary = diff::diff_units_with_options(&left, &right, options);
                worker.send(Job::Compared {
                    window: id,
                    text,
                    summary,
                });
            });
        }
        false
    }

    /// Toggles ignore-whitespace comparison and immediately refreshes the active comparison.
    pub(super) fn toggle_compare_ignore_whitespace(&mut self, win_idx: usize) {
        let Some(win) = self.windows.get_mut(win_idx) else {
            return;
        };
        if !matches!(win.split_mode, SplitMode::Compare { .. }) {
            win.notice = "Start a side-by-side comparison first".into();
            refresh(win.hwnd);
            return;
        }
        let mut options = win.compare_options();
        options.ignore_whitespace = !options.ignore_whitespace;
        win.set_compare_options(options);
        if let Some(old) = win.compare.comparison.take() {
            for edit in old.edits {
                editor::set_diff_bands(edit, Vec::new());
            }
        }
        let ready = self.update_comparison(win_idx);
        let win = &mut self.windows[win_idx];
        if ready {
            if let Some(comparison) = &win.compare.comparison {
                let active_edit = win.active_edit();
                let from_left = active_edit == comparison.edits[0];
                let (cur_line, _) = editor::caret(active_edit, win.wrap);
                let aligned = comparison
                    .summary
                    .align_line(from_left, cur_line.max(1) as usize);
                let (left_line, right_line) = if from_left {
                    (cur_line.max(1) as usize, aligned)
                } else {
                    (aligned, cur_line.max(1) as usize)
                };
                if let (Some(lo), Some(ro)) = (
                    editor::line_offset(comparison.edits[0], win.wrap, left_line as i32),
                    editor::line_offset(comparison.edits[1], win.wrap, right_line as i32),
                ) {
                    editor::align_diff_pair(comparison.edits[0], lo, comparison.edits[1], ro);
                }
                win.notice = format_compare_notice(&comparison.summary, options);
            }
        } else {
            win.notice = "Comparing…".into();
        }
        refresh(win.hwnd);
    }

    pub(super) fn step_diff(&mut self, win_idx: usize, step: DiffStep) {
        let Some(win) = self.windows.get_mut(win_idx) else {
            return;
        };
        if !matches!(win.split_mode, SplitMode::Compare { .. }) {
            win.notice = "Start a side-by-side comparison first".into();
            refresh(win.hwnd);
            return;
        }
        let Some((text, _)) = win.compared_text() else {
            win.split_mode = SplitMode::None;
            win.layout();
            return;
        };
        let ready = self.update_comparison(win_idx);
        let win = &mut self.windows[win_idx];
        win.compare.pending_step = (!ready).then_some((step, text));
        let (
            SplitMode::Compare {
                right_tab_id,
                hunk_index,
            },
            Some(comparison),
            true,
        ) = (win.split_mode, &win.compare.comparison, ready)
        else {
            win.notice = "Comparing…".into();
            refresh(win.hwnd);
            return;
        };
        let options = comparison.options;
        let ws_tag = if options.ignore_whitespace {
            " · ignore ws"
        } else {
            ""
        };
        let summary = &comparison.summary;
        if summary.is_identical() {
            win.notice = format!("Buffers are identical (0 differences){ws_tag}");
            refresh(win.hwnd);
            return;
        }
        let total = summary.hunks.len();
        let current = hunk_index.min(total - 1);
        let next_idx = match step {
            DiffStep::First => 0,
            DiffStep::Next => (current + 1) % total,
            DiffStep::Previous => (current + total - 1) % total,
        };
        win.split_mode = SplitMode::Compare {
            right_tab_id,
            hunk_index: next_idx,
        };
        let hunk = &summary.hunks[next_idx];
        let wrap = win.wrap;
        let left_off = editor::line_offset(comparison.edits[0], wrap, hunk.left_line as i32);
        let right_off = editor::line_offset(comparison.edits[1], wrap, hunk.right_line as i32);
        for (edit, off) in comparison.edits.into_iter().zip([left_off, right_off]) {
            if let Some(off) = off {
                editor::select(edit, off, off, left_off.is_none() || right_off.is_none());
            }
        }
        if let (Some(lo), Some(ro)) = (left_off, right_off) {
            editor::align_diff_pair(comparison.edits[0], lo, comparison.edits[1], ro);
        }
        win.notice = format!(
            "Diff {} of {} · Ln {} ↔ Ln {} (+{} -{} ~{}){ws_tag}",
            next_idx + 1,
            total,
            hunk.left_line,
            hunk.right_line,
            summary.added_lines,
            summary.removed_lines,
            summary.changed_lines,
        );
        refresh(win.hwnd);
    }
}
