use std::ops::ControlFlow;
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{HDC, InvalidateRect},
};

use super::{Banner, Chrome, Hit, HitInput, StatusSegments, TopMenu, gdi::measure_text_width};

#[derive(Clone, Copy)]
pub(super) struct BannerBtn {
    pub(super) hit: Hit,
    pub(super) label: &'static str,
    pub(super) rect: RECT,
    pub(super) enabled: bool,
    pub(super) style: BannerBtnStyle,
}

impl BannerBtn {
    const EMPTY: Self = Self {
        hit: Hit::None,
        label: "",
        rect: RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        },
        enabled: false,
        style: BannerBtnStyle::Neutral,
    };
}

pub(super) struct StatusLayout {
    pub(super) info: Option<RECT>,
    pub(super) encoding: Option<RECT>,
    pub(super) eol: Option<RECT>,
    pub(super) zoom: Option<RECT>,
    pub(super) left_text_right: i32,
}

#[derive(Clone, Copy)]
pub(super) enum BannerBtnStyle {
    Neutral,
    Active,
    Disabled,
    Primary,
    Danger,
}

pub(super) const fn rects_intersect(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

pub fn invalidate_rect(hwnd: HWND, rect: RECT) {
    if rect.right > rect.left && rect.bottom > rect.top {
        unsafe { InvalidateRect(hwnd, &rect, 0) };
    }
}

impl Chrome {
    pub fn gutter_width(&self, total_lines: i32) -> i32 {
        let digits = (total_lines.max(1).ilog10() as i32 + 1).max(3);
        self.scale(18 + digits * 9)
    }

    /// Top chrome band covering the menu bar, tab strip, optional banner, and optional panel.
    pub fn chrome_rect(&self, width: i32, banner_h: i32, panel_h: i32) -> RECT {
        let bottom = self
            .top()
            .saturating_add(banner_h.max(0))
            .saturating_add(panel_h.max(0));
        RECT {
            left: 0,
            top: 0,
            right: width.max(0),
            bottom: bottom.max(0),
        }
    }

    /// Bottom status bar band.
    pub fn status_rect(&self, width: i32, height: i32) -> RECT {
        let h = height.max(0);
        let bottom_h = self.bottom().min(h);
        RECT {
            left: 0,
            top: h - bottom_h,
            right: width.max(0),
            bottom: h,
        }
    }

    /// Left line-number gutter strip.
    pub fn gutter_rect(&self, gutter_width: i32, editor_top: i32, editor_h: i32) -> RECT {
        let top = editor_top.max(0);
        let bottom = top.saturating_add(editor_h.max(0));
        RECT {
            left: 0,
            top,
            right: gutter_width.max(0),
            bottom,
        }
    }

    pub fn invalidate_chrome(&self, hwnd: HWND, width: i32, banner_h: i32, panel_h: i32) {
        invalidate_rect(hwnd, self.chrome_rect(width, banner_h, panel_h));
    }

    pub fn invalidate_status(&self, hwnd: HWND, width: i32, height: i32) {
        invalidate_rect(hwnd, self.status_rect(width, height));
    }

    pub fn invalidate_gutter(&self, hwnd: HWND, gutter_width: i32, editor_top: i32, editor_h: i32) {
        invalidate_rect(hwnd, self.gutter_rect(gutter_width, editor_top, editor_h));
    }

    pub fn menu_bar_height(&self) -> i32 {
        self.scale(32)
    }

    pub fn top(&self) -> i32 {
        if self.distraction_free {
            0
        } else {
            self.scale(66)
        }
    }

    pub fn banner_height(&self) -> i32 {
        self.scale(34)
    }

    pub fn bottom(&self) -> i32 {
        if self.distraction_free {
            0
        } else {
            self.scale(26)
        }
    }

    pub fn top_menu_rects(&self) -> Option<[(TopMenu, RECT); 7]> {
        if self.distraction_free {
            return None;
        }
        Some(self.menu_rects())
    }

    pub(super) fn menu_rects(&self) -> [(TopMenu, RECT); 7] {
        let mut x = self.scale(8);
        let top = self.scale(4);
        let bottom = self.scale(28);
        let mut out = [(TopMenu::File, RECT::default()); 7];
        for (slot, &menu) in out.iter_mut().zip(TopMenu::ALL.iter()) {
            let w = self.scale(menu.width());
            *slot = (
                menu,
                RECT {
                    left: x,
                    top,
                    right: x + w,
                    bottom,
                },
            );
            x += w + self.scale(2);
        }
        out
    }

    fn menu_right_edge(&self) -> i32 {
        self.menu_rects()[6].1.right + self.scale(10)
    }

    pub fn menu_anchor(&self, menu: TopMenu) -> POINT {
        for (m, r) in self.menu_rects() {
            if m == menu {
                return POINT {
                    x: r.left,
                    y: self.menu_bar_height(),
                };
            }
        }
        POINT {
            x: self.scale(8),
            y: self.menu_bar_height(),
        }
    }

    pub(super) fn banner_h(&self, banner: &Banner<'_>) -> i32 {
        match banner {
            Banner::None => 0,
            Banner::Progress { .. }
            | Banner::LargeFile { .. }
            | Banner::Conflict { .. }
            | Banner::ExternalChanged { .. }
            | Banner::RecoveryFailed { .. } => self.banner_height(),
        }
    }

    pub(super) fn right_controls(
        &self,
        width: i32,
        can_format: bool,
        has_parse: bool,
        has_update: bool,
        show_language: bool,
    ) -> (Option<RECT>, Option<RECT>, Option<RECT>, Option<RECT>) {
        let s = |v| self.scale(v);
        let min_left = self.menu_right_edge();
        let (top, bottom) = (s(4), s(28));
        let mut right = width - s(10);
        let mut place = |show: bool, w: i32| -> Option<RECT> {
            (show && right - w >= min_left).then(|| {
                let r = RECT {
                    left: right - w,
                    top,
                    right,
                    bottom,
                };
                right = r.left - s(6);
                r
            })
        };
        let lang = place(show_language, s(96));
        let fmt = place(can_format, s(64));
        let parse = place(has_parse, s(134));
        let upd = place(has_update, s(98));
        (upd, parse, fmt, lang)
    }

    pub fn language_anchor(&self, width: i32) -> POINT {
        let (_, _, _, lang) = self.right_controls(width, false, false, false, true);
        if let Some(r) = lang {
            POINT {
                x: r.left,
                y: self.menu_bar_height(),
            }
        } else {
            POINT {
                x: (width - self.scale(110)).max(0),
                y: self.menu_bar_height(),
            }
        }
    }

    /// The first tab to show when `first` was, scrolled only as far as the active tab needs.
    pub fn first_tab(&self, width: i32, count: usize, active: usize, first: usize) -> usize {
        self.visible_tabs(width, count, active, first).0
    }

    // Keep a contiguous window of tabs visible, leaving room for the inline `+` button.
    pub(super) fn visible_tabs(
        &self,
        width: i32,
        count: usize,
        active: usize,
        first: usize,
    ) -> (usize, usize, i32, bool) {
        let left_margin = self.scale(8);
        let plus_reserve = self.scale(38);
        let right_margin = self.scale(10);
        let base_available = (width - left_margin - plus_reserve - right_margin).max(0);
        let minimum = self.scale(116).max(1);
        let raw_capacity = (base_available / minimum).max(1) as usize;
        let overflow = count > raw_capacity;
        let overflow_reserve = if overflow { self.scale(44) } else { 0 };
        let available = (base_available - overflow_reserve).max(0);
        let capacity = (available / minimum).max(1) as usize;
        let shown = count.min(capacity);
        let active = active.min(count.saturating_sub(1));
        let start = first
            .clamp((active + 1).saturating_sub(shown.max(1)), active)
            .min(count.saturating_sub(shown));
        let tab_width = if shown == 0 {
            0
        } else {
            (available / shown as i32).min(self.scale(206))
        };
        (start, shown, tab_width, overflow)
    }

    pub(super) fn tab_rect(&self, index: usize, start: usize, tab_width: i32) -> RECT {
        let x = self.scale(8) + (index - start) as i32 * tab_width;
        RECT {
            left: x,
            top: self.menu_bar_height(),
            right: x + tab_width,
            bottom: self.top(),
        }
    }

    pub(super) fn new_tab_rect(&self, shown: usize, tab_width: i32) -> RECT {
        let x = self.scale(8) + shown as i32 * tab_width + self.scale(5);
        RECT {
            left: x,
            top: self.menu_bar_height() + self.scale(5),
            right: x + self.scale(26),
            bottom: self.top() - self.scale(5),
        }
    }

    pub(super) fn overflow_rect(&self, width: i32) -> RECT {
        RECT {
            left: (width - self.scale(48)).max(0),
            top: self.menu_bar_height() + self.scale(5),
            right: (width - self.scale(10)).max(0),
            bottom: self.top() - self.scale(5),
        }
    }

    /// Lays out all banner buttons on the stack in left-to-right order (including disabled
    /// buttons that still reserve space when painted).
    pub(super) fn layout_banner_buttons(
        &self,
        width: i32,
        banner: &Banner<'_>,
    ) -> ([BannerBtn; 5], usize) {
        let mut out = [BannerBtn::EMPTY; 5];
        let mut len = 0usize;
        let s = |v| self.scale(v);
        let top = self.top() + s(5);
        let bottom = self.top() + self.banner_height() - s(5);
        let mut right = (width - s(12)).max(0);
        let mut push_right =
            |hit: Hit, label: &'static str, btn_w: i32, enabled: bool, style: BannerBtnStyle| {
                let r = right.max(0);
                let l = (r - btn_w).max(0);
                right = (l - s(6)).max(0);
                out[len] = BannerBtn {
                    hit,
                    label,
                    rect: RECT {
                        left: l,
                        top,
                        right: r,
                        bottom,
                    },
                    enabled,
                    style,
                };
                len += 1;
            };

        match *banner {
            Banner::None => {}
            Banner::Progress { .. } => {
                out[0] = BannerBtn {
                    hit: Hit::CancelOp,
                    label: "Cancel",
                    rect: RECT {
                        left: (width - s(82)).max(s(12)),
                        top,
                        right: (width - s(12)).max(s(12)),
                        bottom,
                    },
                    enabled: true,
                    style: BannerBtnStyle::Danger,
                };
                len = 1;
            }
            Banner::LargeFile {
                can_prev,
                can_next,
                can_pretty,
                pretty,
                wrap,
                ..
            } => {
                let toggle = |active: bool| {
                    if active {
                        BannerBtnStyle::Active
                    } else {
                        BannerBtnStyle::Neutral
                    }
                };
                let nav = |enabled: bool| {
                    if enabled {
                        BannerBtnStyle::Neutral
                    } else {
                        BannerBtnStyle::Disabled
                    }
                };
                push_right(Hit::ViewWrap, "Wrap", s(54), true, toggle(wrap));
                if can_pretty {
                    push_right(Hit::ViewPretty, "Pretty", s(60), true, toggle(pretty));
                }
                push_right(Hit::ViewJump, "Jump…", s(64), true, BannerBtnStyle::Neutral);
                push_right(Hit::ViewNext, "Next ▶", s(64), can_next, nav(can_next));
                push_right(Hit::ViewPrev, "◀ Prev", s(64), can_prev, nav(can_prev));
            }
            Banner::Conflict { .. } => {
                push_right(
                    Hit::ConflictKeep,
                    "Keep Editing",
                    s(92),
                    true,
                    BannerBtnStyle::Neutral,
                );
                push_right(
                    Hit::ConflictSaveCopy,
                    "Save a Copy",
                    s(92),
                    true,
                    BannerBtnStyle::Neutral,
                );
                push_right(
                    Hit::ConflictReload,
                    "Reload from disk",
                    s(116),
                    true,
                    BannerBtnStyle::Danger,
                );
            }
            Banner::ExternalChanged {
                can_keep,
                opens_file,
                ..
            } => {
                if can_keep {
                    push_right(
                        Hit::ExternalKeep,
                        if opens_file {
                            "Open File"
                        } else {
                            "Keep Current"
                        },
                        s(96),
                        true,
                        BannerBtnStyle::Neutral,
                    );
                }
                push_right(
                    Hit::ExternalReload,
                    "Reload",
                    s(72),
                    true,
                    BannerBtnStyle::Primary,
                );
            }
            Banner::RecoveryFailed { can_open, .. } => {
                push_right(
                    Hit::RecoveryDismiss,
                    "Dismiss",
                    s(76),
                    true,
                    BannerBtnStyle::Neutral,
                );
                if can_open {
                    push_right(
                        Hit::RecoveryDiscard,
                        "Discard Old",
                        s(92),
                        true,
                        BannerBtnStyle::Danger,
                    );
                    push_right(
                        Hit::RecoveryOpen,
                        "Open Drafts",
                        s(92),
                        true,
                        BannerBtnStyle::Primary,
                    );
                }
            }
        }
        out[..len].reverse();
        (out, len)
    }

    /// The buttons of a banner that can be pressed, from left to right.
    pub fn banner_buttons(&self, width: i32, banner: &Banner<'_>) -> Vec<(Hit, RECT)> {
        let (btns, len) = self.layout_banner_buttons(width, banner);
        btns[..len]
            .iter()
            .filter(|b| b.enabled && b.rect.right > b.rect.left)
            .map(|b| (b.hit, b.rect))
            .collect()
    }

    fn measure_small_width(&self, dc: Option<HDC>, value: &str) -> i32 {
        if value.is_empty() {
            return 0;
        }
        if let Some(hdc) = dc {
            let w = measure_text_width(hdc, value);
            if w > 0 {
                return w;
            }
        }
        if !self.measure_dc.is_null() {
            let w = measure_text_width(self.measure_dc, value);
            if w > 0 {
                return w;
            }
        }
        value.chars().count() as i32 * self.scale(7)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn status_layout(
        &self,
        dc: Option<HDC>,
        width: i32,
        status_top: i32,
        height: i32,
        status: &str,
        status_is_error: bool,
        segments: Option<StatusSegments<'_>>,
    ) -> StatusLayout {
        let s = |v| self.scale(v);
        let Some(seg) = segments else {
            return StatusLayout {
                info: None,
                encoding: None,
                eol: None,
                zoom: None,
                left_text_right: (width - s(14)).max(s(14)),
            };
        };

        let pill_top = (status_top + s(3)).min(height);
        let pill_bottom = (height - s(2)).max(pill_top);
        let pad = s(6);
        let gap = s(4);
        let min_w = s(32);
        let min_left = if width < s(220) { s(14) } else { s(80) };
        let mut right = width - s(10);

        let mut place_seg = |label: &str| -> Option<RECT> {
            if label.is_empty() || pill_bottom <= pill_top {
                return None;
            }
            let w = (self.measure_small_width(dc, label) + pad * 2).max(min_w);
            if right - w < min_left {
                return None;
            }
            let r = RECT {
                left: right - w,
                top: pill_top,
                right,
                bottom: pill_bottom,
            };
            right = r.left - gap;
            Some(r)
        };

        let zoom = place_seg(seg.zoom);
        let eol = if zoom.is_some() {
            place_seg(seg.eol)
        } else {
            None
        };
        let encoding = if eol.is_some() {
            place_seg(seg.encoding)
        } else {
            None
        };

        let rightmost_left = encoding.or(eol).or(zoom).map_or(width - s(10), |r| r.left);
        let left_text_right = (rightmost_left - s(8)).max(s(14));
        let info = if !status_is_error
            && !status.is_empty()
            && left_text_right > s(14)
            && pill_bottom > pill_top
        {
            let text_w = self.measure_small_width(dc, status);
            let info_right = (s(14) + text_w + s(6)).min(left_text_right);
            (info_right > s(14)).then_some(RECT {
                left: s(8),
                top: pill_top,
                right: info_right,
                bottom: pill_bottom,
            })
        } else {
            None
        };

        StatusLayout {
            info,
            encoding,
            eol,
            zoom,
            left_text_right,
        }
    }

    fn visit_hits(
        &self,
        input: &HitInput<'_>,
        filter_y: Option<i32>,
        mut visit: impl FnMut(Hit, RECT) -> ControlFlow<Hit>,
    ) -> ControlFlow<Hit> {
        let in_band = |top: i32, bottom: i32| filter_y.is_none_or(|y| y >= top && y < bottom);
        let top = self.top();
        let menu_h = self.menu_bar_height();
        let banner_h = self.banner_h(input.banner);

        if !self.distraction_free {
            if in_band(0, menu_h) {
                for (menu, rect) in self.menu_rects() {
                    visit(Hit::Menu(menu), rect)?;
                }
                let (update, parse, format, language) = self.right_controls(
                    input.width,
                    input.can_format,
                    input.has_parse,
                    input.has_update,
                    input.show_language,
                );
                for (hit, rect) in [
                    (Hit::LanguageBtn, language),
                    (Hit::FormatBtn, format),
                    (Hit::ParseBadge, parse),
                    (Hit::Update, update),
                ] {
                    if let Some(r) = rect {
                        visit(hit, r)?;
                    }
                }
                if filter_y.is_some() {
                    return ControlFlow::Continue(());
                }
            }
            if in_band(menu_h, top) {
                let (start, shown, tab_width, overflow) =
                    self.visible_tabs(input.width, input.tab_count, input.active, input.first_tab);
                if overflow {
                    visit(Hit::TabsOverflow, self.overflow_rect(input.width))?;
                }
                visit(Hit::New, self.new_tab_rect(shown, tab_width))?;
                for i in start..start + shown {
                    let mut tab = self.tab_rect(i, start, tab_width);
                    let edge = (tab.right - self.scale(30)).max(tab.left);
                    let close = RECT { left: edge, ..tab };
                    tab.right = edge;
                    visit(Hit::Tab(i), tab)?;
                    visit(Hit::Close(i), close)?;
                }
                if filter_y.is_some() {
                    return ControlFlow::Continue(());
                }
            }
        }

        if banner_h > 0 && in_band(top, top + banner_h) {
            let (btns, len) = self.layout_banner_buttons(input.width, input.banner);
            for btn in &btns[..len] {
                if btn.enabled && btn.rect.right > btn.rect.left {
                    visit(btn.hit, btn.rect)?;
                }
            }
            if filter_y.is_some() {
                return ControlFlow::Continue(());
            }
        }

        if input.status_segments.is_some() && input.height > 0 {
            let status_top = (input.height - self.bottom()).max(top + banner_h);
            if in_band(status_top, input.height) {
                let layout = self.status_layout(
                    None,
                    input.width,
                    status_top,
                    input.height,
                    input.status,
                    input.status_is_error,
                    input.status_segments,
                );
                for (hit, rect) in [
                    (Hit::StatusZoom, layout.zoom),
                    (Hit::StatusEol, layout.eol),
                    (Hit::StatusEncoding, layout.encoding),
                    (Hit::StatusInfo, layout.info),
                ] {
                    if let Some(r) = rect {
                        visit(hit, r)?;
                    }
                }
            }
        }

        ControlFlow::Continue(())
    }

    pub fn hit_test(&self, input: &HitInput<'_>) -> Hit {
        match self.visit_hits(input, Some(input.y), |hit, r| {
            if input.x >= r.left && input.x < r.right && input.y >= r.top && input.y < r.bottom {
                ControlFlow::Break(hit)
            } else {
                ControlFlow::Continue(())
            }
        }) {
            ControlFlow::Break(hit) => hit,
            ControlFlow::Continue(()) => Hit::None,
        }
    }

    /// Everything that can be clicked. Where two overlap, the first one counts.
    pub fn hit_areas(&self, input: &HitInput<'_>) -> Vec<(Hit, RECT)> {
        let mut areas = Vec::new();
        let _ = self.visit_hits(input, None, |hit, rect| {
            areas.push((hit, rect));
            ControlFlow::Continue(())
        });
        areas
    }

    pub fn toast_rect(
        &self,
        client_width: i32,
        bottom_limit: i32,
        top_limit: i32,
        text_width: i32,
    ) -> RECT {
        let s = |v| self.scale(v);
        let max_w = (client_width - s(24)).max(s(80));
        let w = (text_width + s(24)).clamp(s(110).min(max_w), max_w);
        let h = s(30);
        let right = (client_width - s(24)).max(w + s(12));
        let left = (right - w).max(s(12));
        let bottom = (bottom_limit - s(12)).max(top_limit + h + s(8));
        RECT {
            left,
            top: bottom - h,
            right,
            bottom,
        }
    }

    pub fn measure_toast_text(&self, label: &str) -> i32 {
        self.measure_small_width(None, label)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn hit(
        &self,
        width: i32,
        x: i32,
        y: i32,
        tab_count: usize,
        active: usize,
        can_format: bool,
        has_parse: bool,
        has_update: bool,
        banner: &Banner<'_>,
    ) -> Hit {
        self.hit_test(&HitInput {
            width,
            height: 0,
            x,
            y,
            tab_count,
            active,
            first_tab: 0,
            can_format,
            has_parse,
            has_update,
            show_language: true,
            banner,
            status: "",
            status_is_error: false,
            status_segments: None,
        })
    }
}
