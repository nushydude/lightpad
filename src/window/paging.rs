//! Large-file paging, page formatting, external change polling, and disk-check handling.

use super::*;

pub(super) fn format_view_slice<'a>(
    language: Language,
    raw: &'a str,
    pretty: bool,
    indent: Indent,
) -> std::borrow::Cow<'a, str> {
    if pretty && format::can_pretty_slice(language) {
        std::borrow::Cow::Owned(format::pretty_slice(language, raw, indent))
    } else {
        std::borrow::Cow::Borrowed(raw)
    }
}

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

/// Clears pending follow-to-end jump state when the user manually turns or jumps pages.
pub(super) fn cancel_follow_for_manual_turn(follow: Option<&mut Follow>) -> bool {
    let Some(follow) = follow else {
        return false;
    };
    let cleared = follow.jump || follow.jump_from.is_some();
    follow.jump = false;
    follow.jump_from = None;
    cleared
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
    cancel_follow_for_manual_turn(tab.follow.active.as_mut());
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
    let edit = tab.edit;
    let follow_none = tab.follow.active.is_none();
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
    let spans = if *pretty && format::can_pretty_slice(language) {
        let display = format::pretty_slice(language, &page.text, indent);
        editor::load(edit, &display, true);
        let spans = if syntax_highlight && language != Language::Plain && follow_none {
            highlight::tokenize(language, &display, dark)
        } else {
            Vec::new()
        };
        *raw_text = Some(page.text);
        spans
    } else {
        editor::load(edit, &page.text, true);
        let spans = if syntax_highlight && language != Language::Plain && follow_none {
            highlight::tokenize(language, &page.text, dark)
        } else {
            Vec::new()
        };
        *raw_text = (!follow_none).then_some(page.text);
        spans
    };
    editor::apply_highlights(edit, &spans, highlight::default_color(dark));
}

impl Window {
    pub(super) fn check_active_tab_external_change(&mut self) -> Option<DiskCheck> {
        if self.pending > 0 {
            return None;
        }
        let tab_id = self.selected()?.id;
        if self.active_requests.values().any(|r| {
            matches!(r.kind, RequestKind::Reload { tab_id: id } if id == tab_id)
                && !r.cancelled.load(Ordering::Relaxed)
        }) {
            return None;
        }
        let worker = self.worker.clone();
        let tab = self.selected_mut().filter(|tab| !tab.checking)?;
        let (path, saved) = tab.disk_to_check()?;
        let (path, saved) = (path.to_path_buf(), saved.clone());
        tab.checking = true;
        worker.run(
            move || DiskCheck {
                tab: tab_id,
                disk: Stamp::read(&path).ok(),
                canonical: std::fs::canonicalize(&path).ok(),
                path,
                saved,
            },
            Job::DiskChecked,
        )
    }

    pub(super) fn check_active_tab_external_change_and_apply(&mut self) {
        if let Some(check) = self.check_active_tab_external_change() {
            self.apply_disk_check(check);
        }
    }

    pub(super) fn apply_disk_check(&mut self, check: DiskCheck) {
        let Some(pos) = self.tab_pos(check.tab) else {
            return;
        };
        let tab = &mut self.tabs[pos];
        tab.checking = false;
        // The tab may have been saved or reloaded since.
        if tab.disk_to_check() != Some((&check.path, &check.saved)) {
            return;
        }
        if check.canonical.is_some() {
            tab.canonical = check.canonical;
        }
        if check.disk.is_some_and(|disk| tab.note_disk(disk)) {
            self.layout();
        }
    }
}

impl App {
    pub(super) fn check_active_tab_external_change(&mut self, win_idx: usize) {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return;
        };
        window.check_active_tab_external_change_and_apply();
    }

    pub(super) fn finish_disk_check(&mut self, check: DiskCheck) {
        let Some((index, _)) = self.find_tab(check.tab) else {
            return;
        };
        self.windows[index].apply_disk_check(check);
    }

    pub(super) fn open_page(
        &mut self,
        win_idx: usize,
        tab_idx: usize,
        offset: u64,
        then: PageThen,
    ) {
        let window = &mut self.windows[win_idx];
        let (hwnd, worker) = (window.hwnd, window.worker.clone());
        let tab = &mut window.tabs[tab_idx];
        if tab.paging.loading {
            return;
        }
        tab.paging.token += 1;
        let token = tab.paging.token;
        let Mode::View { file, total, .. } = &mut tab.mode else {
            return;
        };
        let offset = offset.min(total.saturating_sub(1));
        let Some(mut source) = file.take() else {
            self.push_alert(hwnd, "Wait for the large-file search to finish.");
            return;
        };
        cancel_follow_for_manual_turn(tab.follow.active.as_mut());
        let id = tab.id;
        tab.paging.loading = true;
        let read = worker.run(
            move || {
                let result = match &then {
                    PageThen::Match(found) => source.page_with_match(
                        offset,
                        found.offset,
                        found.matched_bytes.unwrap_or(0),
                    ),
                    PageThen::Turn(_) | PageThen::GoTo => {
                        source.page(offset).map(|page| (page, None))
                    }
                };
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
            None => self.windows[win_idx].layout(),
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
        if tab.paging.token != read.token {
            return;
        }
        // A reload in the meantime has its own file.
        let Mode::View { file: slot, .. } = &mut tab.mode else {
            return;
        };
        if slot.is_some() || !std::mem::take(&mut tab.paging.loading) {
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
        let is_active = pos == window.active;
        turn_page(tab, page, direction, indent, syntax_highlight, dark);
        if let PageThen::Match(found) = read.then {
            let note = select_match(tab, mapped, &found, syntax_highlight, dark, is_active);
            let offset = found.offset;
            if let (Mode::View { match_end, .. }, Some(bytes)) =
                (&mut tab.mode, found.matched_bytes)
            {
                *match_end = Some((
                    found.query,
                    found.options,
                    offset,
                    offset + bytes.max(1) as u64,
                ));
            }
            if is_active {
                window.notice = note.unwrap_or_else(|| format!("Match at byte {offset}"));
            }
        } else if is_active {
            window.notice.clear();
            if invalid {
                window.notice = "Invalid UTF-8 bytes on this page — use File → Reopen with Encoding → Windows-1252".into();
            }
            if matches!(read.then, PageThen::GoTo) {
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

    pub(super) fn toggle_view_pretty(&mut self, win_idx: usize) {
        let indent = self.format_options.indent;
        let Some(window) = self.windows.get_mut(win_idx) else {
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
        let edit = tab.edit;
        if let Mode::View {
            pretty, raw_text, ..
        } = &mut tab.mode
        {
            let is_pretty = !*pretty;
            *pretty = is_pretty;
            if is_pretty {
                let raw = raw_text.get_or_insert_with(|| editor::text(edit));
                let display = format_view_slice(language, raw, true, indent);
                editor::load(edit, &display, true);
            } else {
                let raw = raw_text.take().unwrap_or_else(|| editor::text(edit));
                editor::load(edit, &raw, true);
            }
            highlight_tab_now(tab, syntax_highlight, dark);
            window.sync_clone();
            window.set_notice(if is_pretty {
                "Pretty view enabled for current page"
            } else {
                "Raw view enabled for current page"
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_follow_for_manual_turn_clears_pending_jump() {
        assert!(!cancel_follow_for_manual_turn(None));

        let mut follow = Follow::from_end();
        follow.jump_from = Some((
            1024,
            null_mut(),
            editor::ViewPlace {
                top: 10,
                width: 400,
                height: 300,
            },
        ));
        assert!(cancel_follow_for_manual_turn(Some(&mut follow)));
        assert!(!follow.jump);
        assert!(follow.jump_from.is_none());

        assert!(!cancel_follow_for_manual_turn(Some(&mut follow)));
    }
}
