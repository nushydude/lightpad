//! Split panes: the second editor, side-by-side comparison and following a growing file.

use super::*;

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
pub(super) type TextRev = (u64, u64, u64, bool);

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
        if self.clone_focused && self.clone_tab().is_some() {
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
            .and_then(|id| self.tabs.iter().find(|tab| tab.id == id))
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
            let right = self.tabs.iter().position(|tab| tab.id == right);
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
        let on = self.selected().is_some_and(|tab| tab.follow.is_some());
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
        ) = (&tab.follow, &tab.mode)
        else {
            return false;
        };
        let edit = self.active_edit();
        let rested = || {
            follow
                .rested
                .is_some_and(|(pane, (old_width, old_height, old_top))| {
                    let (width, height, top) = editor::view_place(edit);
                    pane == edit
                        && (width, height) == (old_width, old_height)
                        && top >= old_top
                        && !editor::has_selection(edit)
                })
        };
        let waits = || {
            follow
                .jump_from
                .is_none_or(|(page, pane, (old_width, old_height, old_top))| {
                    let (width, height, top) = editor::view_place(edit);
                    page == *start
                        && (pane != edit
                            || (width, height) != (old_width, old_height)
                            || top == old_top)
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
        if let Some(follow) = self.selected_mut().and_then(|tab| tab.follow.as_mut()) {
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
        let clone = self.clone_tab().map(|_| self.split_clone);
        let clone_rev = self.clone_rev;
        let clone_tab = self.clone_tab;
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        let clone_is_current = clone_tab == tab.id && clone_rev == Some(tab.text_rev());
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
        let panes: Vec<_> = [Some(tab.edit), clone]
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
            let added = page
                .text
                .strip_prefix(raw_text.as_str())
                .filter(|_| same_page && !*pretty)
                .map(str::to_owned);
            if let (Some(added), Mode::View { end, raw_text, .. }) = (added, &mut tab.mode) {
                *end = page.end;
                *raw_text = page.text;
                editor::append(tab.edit, &added);
                if let Some(clone) = clone.filter(|_| clone_is_current) {
                    editor::append(clone, &added);
                    self.clone_rev = Some(tab.text_rev());
                }
            } else {
                let view = editor::view_state(tab.edit);
                put_page(tab, page, indent, syntax_highlight, dark);
                if same_page {
                    editor::restore_view(tab.edit, &view, None);
                } else {
                    editor::collapse_to_end(tab.edit);
                }
            }
        }
        if let (Some(follow), Mode::View { start, .. }) = (&mut tab.follow, &tab.mode) {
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
        let right = self.tabs.iter().find(|tab| tab.id == right_tab_id)?;
        let sides = [self.left_tab()?, right];
        Some((
            sides.map(|tab| (tab.id, tab.text_rev())),
            sides.map(|tab| tab.edit),
        ))
    }

    /// Drops the colours of a comparison that has ended, and has a changed one done again: at once
    /// if it is small, else after a pause.
    pub(super) fn sync_comparison(&mut self) {
        let shown = self.compared_text();
        // Another page has nothing to do with the old colours, but an edit moves few of them.
        let page = |(tab, rev): (u64, TextRev)| (tab, rev.1, rev.3);
        let ended = |old: &Comparison| {
            shown.is_none_or(|(text, edits)| {
                edits != old.edits || text.map(page) != old.text.map(page)
            })
        };
        if let Some(old) = self.comparison.take_if(|old| ended(old)) {
            for edit in old.edits {
                editor::set_diff_bands(edit, Vec::new());
            }
        }
        let Some((text, edits)) = shown else {
            self.pending_step = None;
            return;
        };
        // The user has gone on to edit, so the caret must stay.
        if self.pending_step.take_if(|(_, of)| *of != text).is_some() {
            self.notice.clear();
        }
        if self.comparison.as_ref().is_some_and(|c| c.text == text) {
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
        self.show_comparison(text, edits, diff::diff_units(&left, &right));
    }

    pub(super) fn show_comparison(
        &mut self,
        text: ComparedText,
        edits: [HWND; 2],
        summary: DiffSummary,
    ) {
        for (edit, bands) in edits.into_iter().zip(summary.bands()) {
            editor::set_diff_bands(edit, bands);
        }
        self.comparison = Some(Comparison {
            text,
            edits,
            summary,
        });
    }

    /// Makes the clone show the text of its tab's editor and returns what changed, if known.
    /// A comparison of that text is brought up to date too.
    pub(super) fn sync_clone(&mut self) -> Option<editor::Change> {
        self.sync_comparison();
        let tab = self.clone_tab()?;
        let (id, edit, viewing, rev) = (tab.id, tab.edit, tab.viewing(), tab.text_rev());
        if self.clone_tab == id && self.clone_rev == Some(rev) {
            return None;
        }
        // A clone that is read-only still shows a page of a large file.
        let mirrored = self
            .clone_rev
            .filter(|_| self.clone_tab == id && !viewing && !editor::is_read_only(self.split_clone))
            .map(|old| editor::mirror(edit, self.split_clone, rev.0 == old.0 + 1));
        let mut agree = true;
        let change = if let Some(editor::Mirrored::Changed(change)) = mirrored {
            Some(change)
        } else if let Some(editor::Mirrored::Same) = mirrored {
            None
        } else {
            let view = (self.clone_tab == id).then(|| editor::view_state(self.split_clone));
            editor::load(self.split_clone, &editor::text(edit), viewing);
            // Text with half a surrogate pair does not survive the conversion to a string.
            agree = viewing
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
        if tab.viewing() || self.clone_tab != id || self.clone_rev != Some(rev) {
            // The clone was not showing this text, so its content must not replace the document.
            self.clone_rev = None;
            self.sync_clone();
            return None;
        }
        self.clone_rev = match editor::mirror(self.split_clone, edit, true) {
            editor::Mirrored::Same => return None,
            // Both now hold the revision `text_changed` is about to record.
            editor::Mirrored::Changed(_) => Some((rev.0 + 1, rev.1, rev.2, rev.3)),
            editor::Mirrored::Differs => None,
        };
        Some(edit)
    }

    /// Recolours the clone for the current language and theme.
    pub(super) fn highlight_clone(&self) {
        let coloured = self.clone_tab().filter(|tab| tab.follow.is_none());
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

    pub(super) fn other_tab_picker_entries(&self, index: usize) -> (Vec<PickerItem>, Vec<u64>) {
        let Some(win) = self.windows.get(index) else {
            return (Vec::new(), Vec::new());
        };
        let active_id = win.selected().map(|t| t.id);
        let mut owned: Vec<(String, Option<PathBuf>, bool, bool, u64)> = Vec::new();
        for tab in &win.tabs {
            if Some(tab.id) != active_id {
                owned.push((
                    tab.label.clone(),
                    tab.path.clone(),
                    tab.dirty(),
                    tab.pinned,
                    tab.id,
                ));
            }
        }
        let open_entries: Vec<OpenTabEntry<'_>> = owned
            .iter()
            .map(|(label, path, dirty, pinned, _)| OpenTabEntry {
                label: label.as_str(),
                path: path.as_deref(),
                dirty: *dirty,
                pinned: *pinned,
                window_label: None,
            })
            .collect();
        let items = picker::build_tab_picker_items(&open_entries);
        let ids: Vec<u64> = owned.into_iter().map(|(_, _, _, _, id)| id).collect();
        (items, ids)
    }

    pub(super) fn start_compare_with_tab(&mut self, index: usize, right_tab_id: u64) {
        let mode = SplitMode::Compare {
            right_tab_id,
            hunk_index: 0,
        };
        if self.windows[index].set_split(mode) {
            self.step_diff(index, DiffStep::First);
        }
    }

    /// Starts following the file in the active tab, resumes at its end, or stops if it is there.
    pub(super) fn toggle_follow(&mut self, index: usize) {
        let window = &mut self.windows[index];
        let following = window.follows_end();
        let window_id = window.id;
        let Some(tab) = window.selected_mut().filter(|tab| tab.unloaded().is_none()) else {
            return;
        };
        if !tab.viewing() || (tab.small_view && following) {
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
        tab.follow = (!following).then(Follow::from_end);
        window.notice.clear();
        window.sync_follow_timer();
        refresh(window.hwnd);
        // Followed text has no syntax colours: colouring the page for every new line is too slow.
        self.run_validation_for_active(index);
        if following {
            editor::scroll_to_end(self.windows[index].active_edit());
        }
        self.poll_followed(index);
    }

    /// Looks for new text in the active tab's file on another thread, one look at a time.
    pub(super) fn poll_followed(&mut self, index: usize) {
        let window = &mut self.windows[index];
        let to_end = window.follows_end();
        let edit = window.active_edit();
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if let (Some(follow), Mode::View { start, .. }) = (&mut tab.follow, &tab.mode) {
            follow.jump &= to_end;
            // Taken anew each time, as the pane and its size may have changed.
            follow.jump_from = follow
                .jump
                .then(|| (*start, edit, editor::view_place(edit)));
        }
        let (Some(_), false, Some(path)) = (&tab.follow, tab.polling, &tab.path) else {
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
        tab.polling = true;
        let send = self.send.clone();
        let notify = self.notify_hwnd as usize;
        let ui = self.main_thread;
        thread::spawn(move || {
            let job = Job::Followed {
                tab: id,
                rev,
                to_end,
                result: document::follow(&path, &from),
            };
            if send.send(job).is_ok() {
                wake_ui(notify as HWND, ui);
            }
        });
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
        window.tabs[pos].polling = false;
        // If anything changed since, the next look starts from there.
        let current = pos == window.active && window.follows_end() == to_end;
        let tab = &mut window.tabs[pos];
        let searching = matches!(tab.mode, Mode::View { file: None, .. });
        if !current || searching || tab.text_rev() != rev {
            return;
        }
        let Some(follow) = &mut tab.follow else {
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
    pub(super) fn update_comparison(&mut self, index: usize) -> bool {
        let window = &mut self.windows[index];
        unsafe { KillTimer(window.hwnd, COMPARE_TIMER) };
        let Some((text, edits)) = window.compared_text() else {
            return false;
        };
        if window.comparison.as_ref().is_some_and(|c| c.text == text) {
            return true;
        }
        if compared_units(edits) <= COMPARE_UI_UNITS {
            window.compare_now(text, edits);
            return true;
        }
        if !window.comparing {
            window.comparing = true;
            let id = window.id;
            let [left, right] = edits.map(editor::raw_utf16);
            let send = self.send.clone();
            let notify = self.notify_hwnd as usize;
            let ui = self.main_thread;
            thread::spawn(move || {
                let summary = diff::diff_units(&left, &right);
                let job = Job::Compared {
                    window: id,
                    text,
                    summary,
                };
                if send.send(job).is_ok() {
                    wake_ui(notify as HWND, ui);
                }
            });
        }
        false
    }

    pub(super) fn step_diff(&mut self, index: usize, step: DiffStep) {
        let Some(win) = self.windows.get_mut(index) else {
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
        let ready = self.update_comparison(index);
        let win = &mut self.windows[index];
        win.pending_step = (!ready).then_some((step, text));
        let (
            SplitMode::Compare {
                right_tab_id,
                hunk_index,
            },
            Some(comparison),
            true,
        ) = (win.split_mode, &win.comparison, ready)
        else {
            win.notice = "Comparing…".into();
            refresh(win.hwnd);
            return;
        };
        let summary = &comparison.summary;
        if summary.is_identical() {
            win.notice = "Buffers are identical (0 differences)".into();
            refresh(win.hwnd);
            return;
        }
        let total = summary.hunks.len();
        let next_idx = match step {
            DiffStep::First => 0,
            DiffStep::Next => (hunk_index + 1) % total,
            DiffStep::Previous => (hunk_index + total - 1) % total,
        };
        win.split_mode = SplitMode::Compare {
            right_tab_id,
            hunk_index: next_idx,
        };
        let hunk = &summary.hunks[next_idx];
        let wrap = win.wrap;
        for (edit, line) in comparison
            .edits
            .into_iter()
            .zip([hunk.left_line, hunk.right_line])
        {
            if let Some(off) = editor::line_offset(edit, wrap, line as i32) {
                editor::select(edit, off, off, true);
            }
        }
        win.notice = format!(
            "Diff {} of {} · Ln {} ↔ Ln {} (+{} -{} ~{})",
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
