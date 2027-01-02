//! Window chrome layout, painting, Markdown preview, theming, banners, and DPI scaling.

use super::*;

pub(super) fn observed_zoom_change(current: usize, observed: Option<usize>) -> Option<usize> {
    let actual = observed?;
    ((25..=500).contains(&actual) && actual != current).then_some(actual)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PreviewCacheKey {
    pub(super) tab_id: u64,
    pub(super) edit_seq: u64,
    pub(super) dark: bool,
    pub(super) width_bucket: i32,
}

pub(super) struct WindowFonts {
    pub(super) edit: HFONT,
    pub(super) ui: HFONT,
    pub(super) list: HFONT,
    pub(super) preview: HFONT,
}

impl WindowFonts {
    pub(super) fn with_font_family(chrome: &Chrome, font_family: &str) -> Self {
        let valid = crate::settings::validate_font_family(font_family);
        let edit_face = wide(&valid);
        Self {
            edit: font(chrome, edit_face.as_ptr(), 16),
            ui: font(chrome, w!("Segoe UI"), 14),
            list: font(chrome, w!("Consolas"), 13),
            preview: font(chrome, w!("Segoe UI"), 15),
        }
    }
}

impl Drop for WindowFonts {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.edit);
            DeleteObject(self.ui);
            DeleteObject(self.list);
            DeleteObject(self.preview);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum BannerKind {
    None,
    Progress(Option<f64>),
    Conflict,
    ExternalChanged {
        can_keep: bool,
        opens_file: bool,
    },
    RecoveryFailed {
        can_open: bool,
    },
    LargeFile {
        can_prev: bool,
        can_next: bool,
        can_pretty: bool,
        pretty: bool,
        wrap: bool,
    },
}

impl BannerKind {
    fn banner(self, label: Option<&str>, cancellable: bool) -> Banner<'_> {
        let Some(label) = label else {
            return Banner::None;
        };
        match self {
            Self::None => Banner::None,
            Self::Progress(fraction) => Banner::Progress {
                label,
                fraction,
                cancellable,
            },
            Self::Conflict => Banner::Conflict { label },
            Self::ExternalChanged {
                can_keep,
                opens_file,
            } => Banner::ExternalChanged {
                message: label,
                can_keep,
                opens_file,
            },
            Self::RecoveryFailed { can_open } => Banner::RecoveryFailed {
                message: label,
                can_open,
            },
            Self::LargeFile {
                can_prev,
                can_next,
                can_pretty,
                pretty,
                wrap,
            } => Banner::LargeFile {
                label,
                can_prev,
                can_next,
                can_pretty,
                pretty,
                wrap,
            },
        }
    }
}

pub(super) enum ParseBadge {
    None,
    Valid(String),
    Error(String),
}

impl ParseBadge {
    pub(super) fn is_some(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub(super) fn text(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Valid(s) | Self::Error(s) => Some(s.as_str()),
        }
    }

    pub(super) fn as_chrome(&self) -> ParseState<'_> {
        match self {
            Self::None => ParseState::None,
            Self::Valid(s) => ParseState::Valid(s.as_str()),
            Self::Error(s) => ParseState::Error(s.as_str()),
        }
    }
}

pub(super) struct WindowChromeSnapshot {
    pub(super) status: String,
    pub(super) status_is_error: bool,
    pub(super) language_label: &'static str,
    pub(super) can_format: bool,
    pub(super) show_language: bool,
    pub(super) parse_badge: ParseBadge,
    pub(super) zoom_str: String,
    pub(super) banner_label: Option<String>,
    pub(super) banner_kind: BannerKind,
    pub(super) progress_cancellable: bool,
}

fn place_child(hwnd: HWND, x: i32, y: i32, width: i32, height: i32, visible: bool) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        if visible {
            MoveWindow(hwnd, x, y, width, height, 1);
        }
        ShowWindow(hwnd, if visible { SW_SHOWNA } else { SW_HIDE });
    }
}

pub(super) fn theme_title_bar(hwnd: HWND, dark: bool) {
    let (dark, caption) = match chrome::contrast() {
        Some(_) => (0, DWMWA_COLOR_DEFAULT),
        None => (u32::from(dark), Palette::for_theme(dark).bar),
    };
    for (attribute, value) in [
        (DWMWA_USE_IMMERSIVE_DARK_MODE, dark),
        (DWMWA_CAPTION_COLOR, caption),
    ] {
        unsafe {
            DwmSetWindowAttribute(
                hwnd,
                attribute,
                &value as *const u32 as _,
                size_of::<u32>() as u32,
            )
        };
    }
}

impl Window {
    pub(super) fn progress_is_cancellable(&self) -> bool {
        self.pending > 0
            || self.open_batch.is_some()
            || self.selected().is_some_and(Tab::is_paged_searching)
    }

    pub(super) fn banner_data(&self) -> (Option<String>, BannerKind) {
        if self.pending > 0 {
            let (label, frac) = if let Some(batch) = &self.open_batch {
                let done = batch.done.load(Ordering::Relaxed);
                let total = batch.total.load(Ordering::Relaxed);
                let frac = (total > 0).then(|| (done as f64 / total as f64).clamp(0.0, 1.0));
                let pct = frac.map_or(String::new(), |f| format!(" ({:.0}%)", f * 100.0));
                let extra = if self.pending > 1 {
                    format!(" +{} more", self.pending - 1)
                } else {
                    String::new()
                };
                (format!("Opening {}{extra}…{pct}", batch.label), frac)
            } else {
                (
                    format!(
                        "Opening {} file{}…",
                        self.pending,
                        if self.pending == 1 { "" } else { "s" }
                    ),
                    None,
                )
            };
            return (Some(label), BannerKind::Progress(frac));
        }
        if let Some(tab) = self.selected() {
            if tab.disk_conflict {
                let label = format!("{} changed on disk since your draft was saved", tab.label);
                return (Some(label), BannerKind::Conflict);
            }
            if tab.external_changed {
                let label = format!("{} changed on disk", tab.label);
                return (
                    Some(label),
                    BannerKind::ExternalChanged {
                        can_keep: true,
                        opens_file: false,
                    },
                );
            }
            if tab.unloaded().is_some_and(|held| held.loading) {
                let label = format!("Opening {}…", tab.label);
                return (Some(label), BannerKind::Progress(None));
            }
            if let Some(error) = tab.unloaded().and_then(|held| held.error.as_ref()) {
                let what = if tab.draft_id.is_some() {
                    "The unsaved draft of "
                } else {
                    ""
                };
                let label = format!("{what}{} can't be read; tab kept · {error}", tab.label);
                let opens_file = tab.draft_id.is_some() && tab.path.is_some();
                return (
                    Some(label),
                    BannerKind::ExternalChanged {
                        can_keep: opens_file,
                        opens_file,
                    },
                );
            }
            if let Mode::View {
                file,
                bom,
                start,
                end,
                total,
                pretty,
                search_done,
                search_hits,
                ..
            } = &tab.mode
            {
                if tab.paging.loading {
                    let label = format!("Reading {}…", tab.label);
                    return (Some(label), BannerKind::Progress(None));
                }
                if file.is_none() {
                    let pos = search_done.load(Ordering::Relaxed);
                    let hits = search_hits.load(Ordering::Relaxed);
                    let frac = (*total > 0).then(|| (pos as f64 / *total as f64).clamp(0.0, 1.0));
                    let pct = frac.map_or(0.0, |f| f * 100.0);
                    let hit_str = if hits > 0 {
                        format!(" · {hits} match{}", if hits == 1 { "" } else { "es" })
                    } else {
                        String::new()
                    };
                    let label = format!(
                        "Searching {}… {pct:.1}% ({} / {}){hit_str}",
                        tab.label,
                        byte_size(pos),
                        byte_size(*total),
                    );
                    return (Some(label), BannerKind::Progress(frac));
                }
                let pct = if *total > 0 {
                    (*start as f64 / *total as f64) * 100.0
                } else {
                    0.0
                };
                let what = if tab.paging.small_view {
                    "Following, read-only"
                } else {
                    "Large file"
                };
                let label = format!(
                    "{what} · {}  ·  {}–{} ({pct:.1}%)",
                    byte_size(*total),
                    byte_size(*start),
                    byte_size(*end),
                );
                return (
                    Some(label),
                    BannerKind::LargeFile {
                        can_prev: *start > *bom,
                        can_next: *end < *total,
                        can_pretty: format::can_pretty_slice(tab.language),
                        pretty: *pretty,
                        wrap: self.wrap,
                    },
                );
            }
        }
        if let Some((message, can_open)) = &self.recovery_banner {
            return (
                Some(message.clone()),
                BannerKind::RecoveryFailed {
                    can_open: *can_open,
                },
            );
        }
        (None, BannerKind::None)
    }

    pub(super) fn apply_theme(&mut self, dark: bool) {
        self.dark = dark;
        let p = Palette::for_theme(dark);
        let new_paper = unsafe { CreateSolidBrush(p.paper) };
        let new_input = unsafe { CreateSolidBrush(p.input_bg) };
        unsafe {
            DeleteObject(std::mem::replace(&mut self.brushes.paper, new_paper));
            DeleteObject(std::mem::replace(&mut self.brushes.input, new_input));
            theme_title_bar(self.hwnd, dark);
        }
        for control in self.controls.ui_handles() {
            editor::set_control_dark_theme(control, dark);
        }
        for control in self.controls.mono_handles() {
            editor::set_control_dark_theme(control, dark);
        }
        let followed = self.follows_end();
        for tab in self.tabs.iter_mut().filter(|tab| !tab.edit.is_null()) {
            tab.validation_seq += 1;
            editor::set_background(tab.edit, p.paper, dark);
            highlight_tab_now(tab, self.syntax_highlight, dark);
        }
        if !self.split_clone.is_null() {
            editor::set_background(self.split_clone, p.paper, dark);
            self.highlight_clone();
        }
        self.keep_following(followed);
        if !self.preview.is_null() {
            editor::set_background(self.preview, p.paper, dark);
        }
        self.update_preview(true);
        if self.toast.text.is_some() && !self.toast.hwnd.is_null() {
            unsafe { InvalidateRect(self.toast.hwnd, null(), 0) };
        }
        refresh(self.hwnd);
    }

    pub(super) fn apply_always_on_top(&self) {
        unsafe {
            let insert_after = if self.always_on_top {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            SetWindowPos(
                self.hwnd,
                insert_after,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    pub(super) fn layout(&mut self) {
        self.settle_split();
        let followed = self.follows_end();
        let client = client(self.hwnd);
        // A minimised window has no width, and must not lose its place.
        if client.right > 0 {
            self.first_tab =
                self.chrome
                    .first_tab(client.right, self.tabs.len(), self.active, self.first_tab);
        }
        self.layout_find_panel(client);
        let (editor_top, editor_h, results_h) = self.editor_vertical_bounds();
        let show_clone = self.layout_editor_panes(client, editor_top, editor_h);
        if client.right > 0 {
            let pending = self.tabs.get_mut(self.active).and_then(|tab| {
                tab.hibernate
                    .pending_scroll_top
                    .take()
                    .map(|top| (tab.edit, top))
            });
            if let Some((edit, top)) = pending {
                if !edit.is_null() {
                    crate::window::tabs::restore_scroll_top(edit, Some(top));
                }
            }
        }
        self.layout_results_pane(client, editor_top + editor_h, results_h);
        if show_clone {
            self.sync_clone();
        } else {
            self.clear_split_clone();
            self.sync_comparison();
        }
        self.sync_follow_timer();
        self.keep_following(followed);
        self.layout_toast();
        refresh(self.hwnd);
    }

    fn layout_find_panel(&self, client: RECT) {
        let s = |value| self.chrome.scale(value);
        let panel_kind = self.panel();
        let panel = panel_kind != Panel::Hidden;
        let replace = panel_kind == Panel::Replace;
        let show_find_opts = matches!(panel_kind, Panel::Find | Panel::Replace);
        let multiline = self.is_multiline_panel();
        let bar = self.chrome.top() + self.banner_height();
        let layout =
            self.chrome
                .find_panel_layout(client.right, bar, show_find_opts, replace, multiline);
        let set_edit_chrome = |hwnd: HWND, visible: bool| unsafe {
            if !visible {
                return;
            }
            ShowScrollBar(hwnd, SB_VERT, i32::from(multiline));
            let mut rc: RECT = zeroed();
            GetClientRect(hwnd, &mut rc);
            rc.left = (rc.left + s(6)).min(rc.right);
            rc.top = (rc.top + s(4)).min(rc.bottom);
            rc.right = (rc.right - s(6)).max(rc.left);
            rc.bottom = (rc.bottom - s(2)).max(rc.top);
            message(hwnd, EM_SETRECT, 0, &rc as *const RECT as isize);
        };
        let place = |hwnd: HWND, r: RECT, visible: bool| {
            place_child(
                hwnd,
                r.left,
                r.top,
                (r.right - r.left).max(1),
                (r.bottom - r.top).max(1),
                visible,
            );
        };
        let c = &self.controls;
        place(c.query_label, layout.query_label, panel);
        place(c.replacement_label, layout.replacement_label, replace);
        place(c.query, layout.query, panel);
        set_edit_chrome(c.query, panel);
        place(c.clear_query, layout.clear_query, show_find_opts);
        place(c.match_case, layout.match_case, show_find_opts);
        place(c.whole_word, layout.whole_word, show_find_opts);
        place(c.regex, layout.regex, show_find_opts);
        place(c.multiline, layout.multiline, show_find_opts);
        place(c.find, layout.find, panel);
        place(c.find_all, layout.find_all, show_find_opts);
        place(c.hide, layout.hide, panel);
        place(c.panel_hint, layout.panel_hint, multiline);
        place(c.replacement, layout.replacement, replace);
        set_edit_chrome(c.replacement, replace);
        place(c.replace, layout.replace, replace);
        place(c.all, layout.all, replace);
    }

    fn layout_editor_panes(&mut self, client: RECT, editor_top: i32, editor_h: i32) -> bool {
        let s = |value| self.chrome.scale(value);
        let gutter_w = self.active_gutter_width();
        self.gutter_width = gutter_w;
        self.sync_diagnostic_and_diff_overlays();
        let rail_w = self.chrome.edge_rail_width(self.hwnd);
        let split_right_id = self.right_tab_id();
        let preview_on = split_right_id.is_none() && self.preview_visible();
        let right_pane_on = split_right_id.is_some() || preview_on;
        self.right_pane_shown = right_pane_on;
        let content_w = (client.right - gutter_w - rail_w).max(1);
        let divider_w = s(5);
        let edit_w = if right_pane_on {
            let usable_w = (content_w - divider_w).max(2);
            let min_pane = s(120).min(usable_w / 2);
            ((usable_w as f32 * self.split_divider.ratio).round() as i32)
                .clamp(min_pane, usable_w - min_pane)
        } else {
            content_w
        };
        if right_pane_on {
            self.split_divider.rect = RECT {
                left: gutter_w + edit_w,
                top: editor_top,
                right: gutter_w + edit_w + divider_w,
                bottom: editor_top + editor_h,
            };
            self.split_divider.x = gutter_w + edit_w + (divider_w - s(1)) / 2;
        } else {
            self.split_divider.rect = RECT::default();
            self.split_divider.x = gutter_w + edit_w;
        }
        let left_id = self.left_tab().map(|t| t.id);
        let pad_h = if gutter_w > 0 { s(12) } else { s(18) };
        let preview_x = gutter_w + edit_w + divider_w;
        let right_w = (client.right - preview_x - rail_w).max(1);
        let show_clone = self.clone_tab().is_some();
        for tab in &self.tabs {
            let is_left = Some(tab.id) == left_id;
            let is_right_tab = split_right_id == Some(tab.id) && !is_left;
            if is_left {
                place_child(tab.edit, gutter_w, editor_top, edit_w, editor_h, true);
                editor::set_padding(tab.edit, pad_h, s(14), s(10));
            } else if is_right_tab {
                place_child(tab.edit, preview_x, editor_top, right_w, editor_h, true);
                editor::set_padding(tab.edit, s(14), s(14), s(10));
            } else {
                unsafe { ShowWindow(tab.edit, SW_HIDE) };
            }
        }
        let clone_pad = (s(14), s(14), s(10));
        let preview_pad = (s(26), s(18), s(16));
        if show_clone {
            let split_clone = self.ensure_split_clone();
            if !split_clone.is_null() {
                place_child(split_clone, preview_x, editor_top, right_w, editor_h, true);
                editor::set_padding(split_clone, clone_pad.0, clone_pad.1, clone_pad.2);
            }
        } else if !self.split_clone.is_null() {
            place_child(
                self.split_clone,
                preview_x,
                editor_top,
                right_w,
                editor_h,
                false,
            );
        }
        if preview_on {
            let preview = self.ensure_preview();
            if !preview.is_null() {
                place_child(preview, preview_x, editor_top, right_w, editor_h, true);
                editor::set_padding(preview, preview_pad.0, preview_pad.1, preview_pad.2);
            }
        } else if !self.preview.is_null() {
            place_child(
                self.preview,
                preview_x,
                editor_top,
                right_w,
                editor_h,
                false,
            );
        }
        show_clone
    }

    fn layout_results_pane(&self, client: RECT, res_top: i32, results_h: i32) {
        let s = |value| self.chrome.scale(value);
        let show_results = results_h > 0;
        let hdr_h = s(28);
        let c = &self.controls;
        place_child(
            c.results_header,
            s(14),
            res_top,
            (client.right - s(126)).max(1),
            hdr_h,
            show_results,
        );
        place_child(
            c.results_refresh,
            (client.right - s(106)).max(0),
            res_top + s(2),
            s(64),
            s(24),
            show_results,
        );
        place_child(
            c.results_close,
            (client.right - s(36)).max(0),
            res_top + s(2),
            s(26),
            s(24),
            show_results,
        );
        place_child(
            c.results_list,
            0,
            res_top + hdr_h,
            client.right,
            (results_h - hdr_h).max(0),
            show_results,
        );
    }

    /// The banner buttons the keyboard can reach.
    pub(super) fn banner_hits(&self) -> Vec<Hit> {
        let (label, kind) = self.banner_data();
        let cancellable = self.progress_is_cancellable();
        self.chrome
            .banner_buttons(
                client(self.hwnd).right,
                &kind.banner(label.as_deref(), cancellable),
            )
            .into_iter()
            .map(|(hit, _)| hit)
            .collect()
    }

    pub(super) fn focus_editor(&self) {
        if self.selected().is_some() {
            unsafe { SetFocus(self.active_edit()) };
        }
    }

    /// Undo and redo bring text back in the colours it had, possibly from the other theme.
    /// Highlighted tabs are recoloured by the validation pass that follows every edit.
    pub(super) fn restore_default_ink(&self) {
        if let Some(tab) = self.selected().filter(|tab| !tab.has_highlights) {
            editor::restore_default_ink(tab.edit, highlight::default_color(self.dark));
        }
    }

    /// Colours a tab's editor, and the clone while it shows that tab.
    pub(super) fn apply_highlights(&mut self, tab_id: u64, spans: &[highlight::HighlightSpan]) {
        let ink = highlight::default_color(self.dark);
        if !self.split_clone.is_null() && self.clone_tab().is_some_and(|tab| tab.id == tab_id) {
            editor::apply_highlights(self.split_clone, spans, ink);
        }
        if let Some(tab) = self.tab_mut(tab_id) {
            editor::apply_highlights(tab.edit, spans, ink);
            tab.has_highlights = !spans.is_empty();
        }
    }

    pub(super) fn preview_visible(&self) -> bool {
        self.markdown_preview
            && !self.split_pane_active()
            && self
                .selected()
                .is_some_and(|tab| !tab.is_read_only() && tab.language == Language::Markdown)
    }

    pub(super) fn preview_content_twips(&self) -> i32 {
        if self.preview.is_null() {
            return 7200;
        }
        let rc = client(self.preview);
        let pad_px = self.chrome.scale(26) * 2 + self.chrome.scale(18);
        let inner_px = (rc.right - rc.left - pad_px).max(160) as i64;
        let dpi = self.chrome.dpi().max(72) as i64;
        let zoom = (self.zoom as i64).clamp(50, 250);
        ((inner_px * 1440 / dpi) * 100 / zoom).clamp(3600, 14400) as i32
    }

    pub(super) fn schedule_preview_update(&self) {
        if self.preview_visible() {
            unsafe { SetTimer(self.hwnd, PREVIEW_TIMER, PREVIEW_DEBOUNCE_MS, None) };
        }
    }

    pub(super) fn cancel_preview_update(&self) {
        unsafe { KillTimer(self.hwnd, PREVIEW_TIMER) };
    }

    pub(super) fn clear_preview_cache(&mut self) {
        self.preview_cache.key = None;
        self.preview_cache.rendered = Rendered::default();
        if self.preview_cache.has_content && !self.preview.is_null() {
            editor::load(self.preview, "", true);
            self.preview_cache.has_content = false;
        }
    }

    /// Shows or hides the Markdown preview and re-renders it when the revision or width changed.
    pub(super) fn update_preview(&mut self, force: bool) {
        let visible = self.preview_visible();
        if visible != (self.right_pane_shown && !self.split_pane_active()) {
            self.layout();
        }
        if !visible {
            self.cancel_preview_update();
            self.clear_preview_cache();
            return;
        }
        let Some((edit, id, edit_seq)) =
            self.selected().map(|tab| (tab.edit, tab.id, tab.edit_seq))
        else {
            return;
        };
        let content_twips = self.preview_content_twips();
        let width_bucket = content_twips / 180;
        let key = PreviewCacheKey {
            tab_id: id,
            edit_seq,
            dark: self.dark,
            width_bucket,
        };
        if !force && self.preview_cache.key == Some(key) {
            return;
        }
        let opts = RenderOptions {
            dark: self.dark,
            content_twips,
            base_half_pts: 22,
        };
        let u16_len = editor::length(edit).max(0) as usize;
        let mut rendered = if u16_len > markdown_preview::MAX_PREVIEW_BYTES {
            self.notice = markdown_preview::MAX_PREVIEW_NOTICE.into();
            markdown_preview::oversized_notice(opts)
        } else {
            let text = editor::text(edit);
            if text.len() > markdown_preview::MAX_PREVIEW_BYTES {
                self.notice = markdown_preview::MAX_PREVIEW_NOTICE.into();
            }
            markdown_preview::render(&text, opts)
        };
        let preview = self.ensure_preview();
        if preview.is_null() {
            return;
        }
        editor::render_preview(preview, &rendered);
        rendered.rtf = String::new();
        self.preview_cache.key = Some(key);
        self.preview_cache.has_content = true;
        self.preview_cache.rendered = rendered;
        self.sync_preview_scroll();
        let c = client(self.hwnd);
        self.chrome.invalidate_status(self.hwnd, c.right, c.bottom);
    }

    pub(super) fn sync_preview_scroll(&self) {
        if !self.preview_cache.has_content || !self.right_pane_shown || self.preview.is_null() {
            return;
        }
        if let Some(tab) = self.selected() {
            editor::sync_preview_scroll(
                tab.edit,
                self.preview,
                &self.preview_cache.rendered.anchors,
            );
        }
    }

    pub(super) fn update_title(&self) {
        let ver = update::CURRENT_VERSION;
        let title = self.selected().map_or_else(
            || format!("Lightpad v{ver}"),
            |tab| {
                format!(
                    "{}{} — Lightpad v{ver}",
                    if tab.dirty() { "● " } else { "" },
                    tab.label
                )
            },
        );
        {
            let mut last = self.last_title.borrow_mut();
            if *last != title {
                *last = title.clone();
                unsafe { SetWindowTextW(self.hwnd, wide(&title).as_ptr()) };
            }
        }
        let c = client(self.hwnd);
        self.chrome.invalidate_chrome(
            self.hwnd,
            c.right,
            self.banner_height(),
            self.panel_height(),
        );
        self.chrome.invalidate_status(self.hwnd, c.right, c.bottom);
    }

    pub(super) fn current_parse_badge(&self) -> ParseBadge {
        let Some(tab) = self.selected() else {
            return ParseBadge::None;
        };
        if tab.is_read_only() || tab.language == Language::Plain {
            return ParseBadge::None;
        }
        match &tab.validation {
            ValidationState::Idle => ParseBadge::None,
            ValidationState::Valid => {
                ParseBadge::Valid(format!("✓ Valid {}", tab.language.label()))
            }
            ValidationState::Error(diag) => ParseBadge::Error(format!("✕ {}", diag.short_label())),
        }
    }

    pub(super) fn chrome_snapshot(&self, updating: bool) -> WindowChromeSnapshot {
        let mut status = self.notice.clone();
        let mut status_is_error = false;
        let mut language_label = "Plain Text";
        let mut can_format = false;
        let mut show_language = false;
        let parse_badge = self.current_parse_badge();

        if let Some(tab) = self.selected() {
            language_label = tab.language.label();
            can_format = !tab.is_read_only() && tab.language.can_format();
            show_language = tab.language != Language::Plain || tab.language_locked;
            if updating {
                status = "Downloading and verifying update…".into();
            } else if self.pending > 0 {
                status = format!(
                    "Opening {} file{}…",
                    self.pending,
                    if self.pending == 1 { "" } else { "s" }
                );
            } else if tab.formatting {
                status = "Formatting…".into();
            } else if status.is_empty() {
                status = match &tab.mode {
                    Mode::Edit { .. } => {
                        let (line, column) = editor::caret(self.active_edit(), self.wrap);
                        let range = editor::selection(self.active_edit());
                        let base = if range.end > range.start {
                            format!(
                                "Ln {line}, Col {column}  ·  {} selected",
                                range.end - range.start
                            )
                        } else {
                            format!("Ln {line}, Col {column}")
                        };
                        let cursors = editor::cursor_count(self.active_edit());
                        let base = if cursors > 1 {
                            format!("{base}  ·  {cursors} cursors (Esc for one)")
                        } else {
                            base
                        };
                        if let ValidationState::Error(diag) = &tab.validation {
                            status_is_error = true;
                            format!("{base}  ·  ⚠ {}", diag.detail())
                        } else {
                            base
                        }
                    }
                    Mode::Unloaded(held) if held.loading => "Opening…".into(),
                    Mode::Unloaded(_) => "Not available · F5 to try again".into(),
                    Mode::View { .. } if tab.paging.loading => "Reading page…".into(),
                    Mode::View { file: None, .. } => "Searching file…".into(),
                    Mode::View {
                        start, end, total, ..
                    } if tab.follow.active.is_some() => {
                        let problem = tab.follow.active.as_ref().and_then(|follow| follow.problem);
                        let state = if let Some(problem) = problem {
                            format!("Following  ·  {problem}")
                        } else if self.follows_end() {
                            "Following".into()
                        } else {
                            "Following paused, scroll to the end to resume".into()
                        };
                        format!(
                            "{state}  ·  {}–{} / {}",
                            byte_size(*start),
                            byte_size(*end),
                            byte_size(*total),
                        )
                    }
                    Mode::View {
                        start, end, total, ..
                    } => format!(
                        "Read-only  ·  {}–{} / {}  ·  Alt+← / → to page",
                        byte_size(*start),
                        byte_size(*end),
                        byte_size(*total),
                    ),
                };
            }
        }
        let (banner_label, banner_kind) = self.banner_data();
        WindowChromeSnapshot {
            status,
            status_is_error,
            language_label,
            can_format,
            show_language,
            parse_badge,
            zoom_str: format!("{}%", self.zoom),
            banner_label,
            banner_kind,
            progress_cancellable: self.progress_is_cancellable(),
        }
    }

    pub(super) fn paint(
        &mut self,
        update_label: Option<&str>,
        updating: bool,
    ) -> WindowChromeSnapshot {
        self.toast_notice();
        self.sync_diagnostic_and_diff_overlays();
        let active_edit = self.active_edit();
        let zoom_changed =
            if let Some(actual_zoom) = observed_zoom_change(self.zoom, editor::zoom(active_edit)) {
                self.zoom = actual_zoom;
                for edit in self.editors() {
                    if edit != active_edit {
                        editor::set_view(edit, self.wrap, actual_zoom);
                    }
                }
                if !self.preview.is_null() {
                    editor::set_view(self.preview, true, actual_zoom);
                    self.schedule_preview_update();
                }
                true
            } else {
                false
            };
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .map(|tab| crate::chrome::Tab {
                label: tab.label.as_str(),
                dirty: tab.dirty(),
                pinned: tab.pinned,
                language: tab.language,
            })
            .collect();
        let snap = self.chrome_snapshot(updating);
        let banner = snap
            .banner_kind
            .banner(snap.banner_label.as_deref(), snap.progress_cancellable);
        let parse_state = snap.parse_badge.as_chrome();
        let (editor_top, editor_h, results_h) = self.editor_vertical_bounds();
        let gutter_lines: Vec<editor::GutterLine>;
        let gutter = if self.gutter_width > 0 && editor_h > 0 {
            if let Some(tab) = self.left_tab().filter(|t| !t.is_read_only()) {
                let (lines, _) = editor::visible_lines(tab.edit, self.wrap, editor_h);
                gutter_lines = lines;
                let line_height = self.chrome.scale((19 * self.zoom as i32 + 50) / 100);
                Some(Gutter {
                    width: self.gutter_width,
                    top: editor_top,
                    height: editor_h,
                    lines: &gutter_lines,
                    line_height,
                })
            } else {
                None
            }
        } else {
            None
        };
        let status_segments = self.selected().map(|tab| StatusSegments {
            encoding: tab.format.label(),
            eol: tab.format.eol_label(),
            zoom: &snap.zoom_str,
        });
        self.chrome.paint(
            self.hwnd,
            &crate::chrome::View {
                tabs: &tabs,
                active: self.active,
                first_tab: self.first_tab,
                hover: self.hover,
                focus: self.banner.focus,
                open_menu: self.open_menu,
                status: &snap.status,
                status_is_error: snap.status_is_error,
                show_language: snap.show_language,
                status_segments,
                language_label: snap.language_label,
                can_format: snap.can_format,
                parse_state,
                update_label,
                banner,
                panel_height: self.panel_height(),
                results_height: results_h,
                dark: self.dark,
                gutter,
                divider: self
                    .right_pane_shown
                    .then_some((self.split_divider.rect, self.split_divider.x)),
            },
        );
        if zoom_changed {
            let c = client(self.hwnd);
            self.chrome.invalidate_status(self.hwnd, c.right, c.bottom);
            if self.gutter_width > 0 {
                self.chrome
                    .invalidate_gutter(self.hwnd, self.gutter_width, editor_top, editor_h);
            }
        }
        snap
    }

    pub(super) fn editor_vertical_bounds(&self) -> (i32, i32, i32) {
        let client = client(self.hwnd);
        let editor_top = self.chrome.top() + self.banner_height() + self.panel_height();
        let status_top = (client.bottom - self.chrome.bottom()).max(editor_top);
        let avail_h = (status_top - editor_top).max(0);
        let results_h = if self.active_results().is_some() && avail_h > self.chrome.scale(120) {
            self.chrome.scale(190).min(avail_h / 2)
        } else {
            0
        };
        (editor_top, (avail_h - results_h).max(0), results_h)
    }
}

impl App {
    /// Opens a link clicked in the Markdown preview: web and mail links go to the default
    /// handler, relative links to existing files open as Lightpad tabs. Nothing is executed.
    pub(super) fn open_preview_link(&mut self, win_idx: usize, url: &str) {
        let hwnd = self.windows[win_idx].hwnd;
        let lower = url.trim().to_ascii_lowercase();
        if ["http://", "https://", "mailto:"]
            .iter()
            .any(|scheme| lower.starts_with(scheme))
        {
            unsafe {
                ShellExecuteW(
                    hwnd,
                    w!("open"),
                    wide(url.trim()).as_ptr(),
                    null(),
                    null(),
                    SW_SHOWNORMAL,
                )
            };
            return;
        }
        let target = percent_decode(url.split(['#', '?']).next().unwrap_or(""));
        let base = self.windows[win_idx]
            .selected()
            .and_then(|tab| tab.path.as_deref())
            .and_then(Path::parent)
            .map(Path::to_path_buf);
        let has_scheme = lower.split_once(':').is_some_and(|(scheme, _)| {
            scheme.len() > 1 && scheme.chars().all(|c| c.is_ascii_alphabetic())
        });
        if let (Some(dir), false, false) = (base, target.is_empty(), has_scheme) {
            let path = dir.join(target.trim_start_matches(['/', '\\']));
            if path.is_file() {
                self.open_paths(win_idx, vec![path]);
                return;
            }
        }
        if url.starts_with('#') {
            if !self.windows[win_idx].preview.is_null() {
                if let Some(cp) = self.windows[win_idx]
                    .preview_cache
                    .rendered
                    .heading_offset(url)
                {
                    editor::scroll_preview_to(self.windows[win_idx].preview, cp);
                    self.windows[win_idx].notice.clear();
                } else {
                    self.windows[win_idx].notice = format!("Heading not found: {url}");
                }
            }
            refresh(hwnd);
            return;
        }
        self.windows[win_idx].notice = format!("Couldn't open link: {url}");
        let c = client(hwnd);
        self.windows[win_idx]
            .chrome
            .invalidate_status(hwnd, c.right, c.bottom);
    }

    pub(super) fn hit_window(&self, win_idx: usize, x: i32, y: i32) -> Hit {
        let window = &self.windows[win_idx];
        if window.right_pane_shown {
            let r = window.split_divider.rect;
            if x >= r.left && x < r.right && y >= r.top && y < r.bottom {
                return Hit::PreviewDivider;
            }
        }
        let client_rect = client(window.hwnd);
        let top_limit = window.chrome.top() + window.banner_height();
        let bottom_start = (client_rect.bottom - window.chrome.bottom()).max(top_limit);
        if y >= top_limit && y < bottom_start {
            return Hit::None;
        }
        let snap = window.chrome_snapshot(self.installing_update);
        self.with_hit_input(win_idx, &snap, |chrome, input| {
            chrome.hit_test(&HitInput { x, y, ..input })
        })
    }

    /// Everything that is painted and can be clicked.
    pub(super) fn hit_areas(
        &self,
        win_idx: usize,
        snap: &WindowChromeSnapshot,
    ) -> Vec<(Hit, RECT)> {
        self.with_hit_input(win_idx, snap, |chrome, input| chrome.hit_areas(&input))
    }

    pub(super) fn with_hit_input<T>(
        &self,
        win_idx: usize,
        snap: &WindowChromeSnapshot,
        ask: impl FnOnce(&Chrome, HitInput<'_>) -> T,
    ) -> T {
        let window = &self.windows[win_idx];
        let client_rect = client(window.hwnd);
        let banner = snap
            .banner_kind
            .banner(snap.banner_label.as_deref(), snap.progress_cancellable);
        let status_segments = window.selected().map(|tab| StatusSegments {
            encoding: tab.format.label(),
            eol: tab.format.eol_label(),
            zoom: &snap.zoom_str,
        });
        let input = HitInput {
            width: client_rect.right,
            height: client_rect.bottom,
            x: 0,
            y: 0,
            tab_count: window.tabs.len(),
            active: window.active,
            first_tab: window.first_tab,
            can_format: snap.can_format,
            has_parse: snap.parse_badge.is_some(),
            has_update: self.available_update.is_some() || self.pending_relaunch_exe.is_some(),
            show_language: snap.show_language,
            banner: &banner,
            status: &snap.status,
            status_is_error: snap.status_is_error,
            status_segments,
        };
        ask(&window.chrome, input)
    }

    pub(super) fn change_dpi(&mut self, win_idx: usize, dpi: u32, bounds: &RECT) {
        let font_family = self.settings.font_family.clone();
        let tab_width = self.settings.tab_width;
        let window = &mut self.windows[win_idx];
        let df = window.chrome.is_distraction_free();
        window.chrome = Chrome::new(dpi);
        window.chrome.set_distraction_free(df);
        let fonts = WindowFonts::with_font_family(&window.chrome, &font_family);
        if !window.preview.is_null() {
            editor::set_font(window.preview, fonts.preview);
        }
        for edit in window.editors() {
            editor::set_font(edit, fonts.edit);
            apply_tab_width(edit, tab_width);
        }
        for control in window.controls.ui_handles() {
            message(control, WM_SETFONT, fonts.ui as usize, 1);
        }
        for control in window.controls.mono_handles() {
            message(control, WM_SETFONT, fonts.list as usize, 1);
        }
        // Drop old GDI font handles only after every control has switched to `fonts`.
        window.fonts = fonts;
        unsafe {
            SetWindowPos(
                window.hwnd,
                null_mut(),
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        window.layout();
        window.update_preview(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_zoom_change_syncs_only_in_range_changes() {
        assert_eq!(observed_zoom_change(100, None), None);
        assert_eq!(observed_zoom_change(100, Some(100)), None);
        assert_eq!(observed_zoom_change(100, Some(24)), None);
        assert_eq!(observed_zoom_change(100, Some(501)), None);
        assert_eq!(observed_zoom_change(100, Some(25)), Some(25));
        assert_eq!(observed_zoom_change(100, Some(125)), Some(125));
        assert_eq!(observed_zoom_change(100, Some(500)), Some(500));
    }
}
