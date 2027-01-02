use std::{mem::zeroed, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{
        BeginPaint, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
        DT_VCENTER, DrawTextW, EndPaint, HDC, IntersectClipRect, PAINTSTRUCT, RestoreDC, SaveDC,
        SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    },
    UI::WindowsAndMessaging::GetClientRect,
};

use super::{
    Banner, Chrome, Gutter, Hit, Palette, ParseState, View,
    gdi::{OffscreenDC, fill, format_i32_utf16, frame, inset_h, round_rect, text},
    layout::{BannerBtnStyle, rects_intersect},
    palette::tab_badge,
};

/// UTF-16 encoding of `"📌 "` prepended to pinned tab labels without heap allocation.
const PIN_PREFIX_U16: [u16; 3] = [0xD83D, 0xDCCC, 0x0020];

pub(super) fn encode_pinned_label(label: &str, out: &mut Vec<u16>) {
    out.clear();
    out.reserve(PIN_PREFIX_U16.len() + label.len());
    out.extend_from_slice(&PIN_PREFIX_U16);
    out.extend(label.encode_utf16());
}

unsafe fn draw_pinned_tab_label(dc: HDC, label: &str, mut rect: RECT, color: u32) {
    let mut stack = [0u16; 128];
    let flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
    unsafe { SetTextColor(dc, color) };
    // UTF-8 byte length is always >= UTF-16 code unit count.
    if PIN_PREFIX_U16.len() + label.len() <= stack.len() {
        stack[..PIN_PREFIX_U16.len()].copy_from_slice(&PIN_PREFIX_U16);
        let mut len = PIN_PREFIX_U16.len();
        for unit in label.encode_utf16() {
            stack[len] = unit;
            len += 1;
        }
        unsafe { DrawTextW(dc, stack.as_ptr(), len as i32, &mut rect, flags) };
    } else {
        let mut wide = Vec::new();
        encode_pinned_label(label, &mut wide);
        unsafe { DrawTextW(dc, wide.as_ptr(), wide.len() as i32, &mut rect, flags) };
    }
}

impl Chrome {
    pub fn paint(&self, hwnd: HWND, view: &View<'_>) {
        unsafe {
            let mut ps: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(hwnd, &mut ps);
            if dc.is_null() {
                return;
            }
            let mut client: RECT = zeroed();
            GetClientRect(hwnd, &mut client);
            let width = client.right.max(0);
            let height = client.bottom.max(0);
            if width > 0 && height > 0 {
                self.paint_client(dc, width, height, ps.rcPaint, view);
            }
            EndPaint(hwnd, &ps);
        }
    }

    unsafe fn paint_client(
        &self,
        dc: HDC,
        width: i32,
        height: i32,
        rc_paint: RECT,
        view: &View<'_>,
    ) {
        let full = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let dirty = if rc_paint.right > rc_paint.left && rc_paint.bottom > rc_paint.top {
            rc_paint
        } else {
            full
        };
        let p = Palette::for_theme(view.dark);
        let bottom = self.bottom().min(height);
        let banner_h = self.banner_h(&view.banner);
        let upper = self
            .top()
            .saturating_add(banner_h)
            .saturating_add(view.panel_height.max(0))
            .min(height - bottom);

        unsafe {
            if self.distraction_free {
                fill(dc, dirty, p.paper);
            }
            let body = RECT {
                left: 0,
                top: upper,
                right: width,
                bottom: height - bottom,
            };
            if view.tabs.is_empty() && upper < height - bottom && rects_intersect(dirty, body) {
                fill(dc, body, p.paper);
            }
            if view.results_height > 0 {
                let res_top = (height - bottom - view.results_height).max(upper);
                let hdr_rect = RECT {
                    left: 0,
                    top: res_top,
                    right: width,
                    bottom: (res_top + self.scale(28)).min(height - bottom),
                };
                if rects_intersect(dirty, hdr_rect) {
                    self.paint_results_header(
                        dc,
                        width,
                        height,
                        upper,
                        bottom,
                        view.results_height,
                        &p,
                    );
                }
            }
            if let Some(gutter) = &view.gutter {
                if gutter.width > 0 && gutter.height > 0 {
                    let g_rect = self.gutter_rect(gutter.width, gutter.top, gutter.height);
                    if rects_intersect(dirty, g_rect) {
                        if let Some(buf) = OffscreenDC::new(dc, gutter.width, gutter.height) {
                            self.draw_gutter_at(buf.dc(), 0, gutter, &p);
                            buf.blit_to(dc, 0, gutter.top, gutter.width, gutter.height, 0);
                        } else {
                            let saved = SaveDC(dc);
                            if saved != 0 {
                                IntersectClipRect(
                                    dc,
                                    0,
                                    gutter.top,
                                    gutter.width,
                                    gutter.top + gutter.height,
                                );
                            }
                            self.draw_gutter_at(dc, gutter.top, gutter, &p);
                            if saved != 0 {
                                RestoreDC(dc, saved);
                            }
                        }
                    }
                }
            }
            if let Some((gap, x)) = view.divider {
                if rects_intersect(dirty, gap) {
                    self.paint_divider(dc, gap, x, view.hover == Hit::PreviewDivider, &p);
                }
            }
            let need_top = upper > 0
                && rects_intersect(
                    dirty,
                    RECT {
                        left: 0,
                        top: 0,
                        right: width,
                        bottom: upper,
                    },
                );
            let need_bottom = bottom > 0 && rects_intersect(dirty, self.status_rect(width, height));
            if need_top && need_bottom {
                if let Some(buf) = OffscreenDC::new(dc, width, (upper + bottom).max(1)) {
                    self.draw(buf.dc(), width, upper, upper, view, &p);
                    buf.blit_to(dc, 0, 0, width, upper, 0);
                    buf.blit_to(dc, 0, height - bottom, width, bottom, upper);
                } else {
                    self.draw(dc, width, upper, height - bottom, view, &p);
                }
            } else if need_top {
                if let Some(buf) = OffscreenDC::new(dc, width, upper) {
                    self.draw_top(buf.dc(), width, upper, view, &p);
                    buf.blit_to(dc, 0, 0, width, upper, 0);
                } else {
                    self.draw_top(dc, width, upper, view, &p);
                }
            } else if need_bottom {
                if let Some(buf) = OffscreenDC::new(dc, width, bottom) {
                    self.draw_bottom(buf.dc(), width, 0, view, &p);
                    buf.blit_to(dc, 0, height - bottom, width, bottom, 0);
                } else {
                    self.draw_bottom(dc, width, height - bottom, view, &p);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn paint_results_header(
        &self,
        dc: HDC,
        width: i32,
        height: i32,
        upper: i32,
        bottom: i32,
        results_height: i32,
        p: &Palette,
    ) {
        let res_top = (height - bottom - results_height).max(upper);
        let hdr_h = self.scale(28);
        unsafe {
            fill(
                dc,
                RECT {
                    left: 0,
                    top: res_top,
                    right: width,
                    bottom: (res_top + hdr_h).min(height - bottom),
                },
                p.paper,
            );
            fill(
                dc,
                RECT {
                    left: 0,
                    top: res_top,
                    right: width,
                    bottom: (res_top + self.scale(1)).min(height - bottom),
                },
                p.line,
            );
        }
    }

    unsafe fn paint_divider(&self, dc: HDC, gap: RECT, x: i32, hovered: bool, p: &Palette) {
        let w = if hovered {
            self.scale(2)
        } else {
            self.scale(1)
        };
        let color = if hovered { p.green_border } else { p.line };
        unsafe {
            fill(dc, gap, p.paper);
            fill(
                dc,
                RECT {
                    left: x,
                    right: x + w,
                    ..gap
                },
                color,
            );
        }
    }

    unsafe fn draw_gutter_at(&self, dc: HDC, origin_y: i32, gutter: &Gutter<'_>, p: &Palette) {
        let s = |v| self.scale(v);
        unsafe {
            fill(
                dc,
                RECT {
                    left: 0,
                    top: origin_y,
                    right: gutter.width,
                    bottom: origin_y + gutter.height,
                },
                p.gutter_bg,
            );
            fill(
                dc,
                RECT {
                    left: (gutter.width - s(1)).max(0),
                    top: origin_y,
                    right: gutter.width,
                    bottom: origin_y + gutter.height,
                },
                p.line,
            );
            let old = if !self.mono.is_null() {
                SelectObject(dc, self.mono as _)
            } else {
                null_mut()
            };
            SetBkMode(dc, TRANSPARENT as i32);
            let row_h = gutter.line_height.max(s(16));
            let pad_r = s(10);
            for item in gutter.lines {
                if item.y + row_h < 0 || item.y >= gutter.height {
                    continue;
                }
                let mut digits = [0u16; 16];
                let wide = format_i32_utf16(item.line, &mut digits);
                let mut r = RECT {
                    left: s(4),
                    top: origin_y + item.y,
                    right: (gutter.width - pad_r).max(s(4)),
                    bottom: origin_y + item.y + row_h,
                };
                SetTextColor(dc, if item.active { p.ink } else { p.muted });
                DrawTextW(
                    dc,
                    wide.as_ptr(),
                    wide.len() as i32,
                    &mut r,
                    DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }
            if !old.is_null() {
                SelectObject(dc, old);
            }
        }
    }

    pub(super) unsafe fn draw_top(
        &self,
        dc: HDC,
        width: i32,
        upper: i32,
        view: &View<'_>,
        p: &Palette,
    ) {
        unsafe {
            let banner_bottom = self.draw_top_surfaces(dc, width, upper, &view.banner, p);
            let initial_font = [self.regular, self.small, self.semibold, self.badge]
                .into_iter()
                .find(|f| !f.is_null());
            let old = match initial_font {
                Some(font) => SelectObject(dc, font as _),
                None => null_mut(),
            };
            SetBkMode(dc, TRANSPARENT as i32);
            if self.distraction_free {
                self.draw_banner(dc, width, banner_bottom, view, p);
            } else {
                self.draw_menu_bar(dc, view, p);
                self.draw_right_controls(dc, width, view, p);
                self.draw_tab_strip(dc, width, upper, view, p);
                self.draw_banner(dc, width, banner_bottom, view, p);
            }
            if !old.is_null() {
                SelectObject(dc, old);
            }
        }
    }

    unsafe fn draw_bottom(
        &self,
        dc: HDC,
        width: i32,
        status_top: i32,
        view: &View<'_>,
        p: &Palette,
    ) {
        if self.distraction_free {
            return;
        }
        unsafe {
            self.draw_status_surface(dc, width, status_top, p);
            let old = if !self.small.is_null() {
                SelectObject(dc, self.small as _)
            } else {
                null_mut()
            };
            SetBkMode(dc, TRANSPARENT as i32);
            self.draw_status(dc, width, status_top, view, p);
            if !old.is_null() {
                SelectObject(dc, old);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) unsafe fn draw(
        &self,
        dc: HDC,
        width: i32,
        upper: i32,
        status_top: i32,
        view: &View<'_>,
        p: &Palette,
    ) {
        unsafe {
            self.draw_top(dc, width, upper, view, p);
            self.draw_bottom(dc, width, status_top, view, p);
        }
    }

    unsafe fn draw_top_surfaces(
        &self,
        dc: HDC,
        width: i32,
        upper: i32,
        banner: &Banner<'_>,
        p: &Palette,
    ) -> i32 {
        let s = |v| self.scale(v);
        let banner_h = self.banner_h(banner);
        let banner_bottom = (self.top() + banner_h).min(upper);
        unsafe {
            fill(
                dc,
                RECT {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: upper,
                },
                p.bar,
            );
            fill(
                dc,
                RECT {
                    left: 0,
                    top: self.menu_bar_height() - s(1),
                    right: width,
                    bottom: self.menu_bar_height().min(upper),
                },
                p.line,
            );
            if banner_h > 0 {
                fill(
                    dc,
                    RECT {
                        left: 0,
                        top: self.top(),
                        right: width,
                        bottom: banner_bottom,
                    },
                    p.banner_bg,
                );
                fill(
                    dc,
                    RECT {
                        left: 0,
                        top: (banner_bottom - s(1)).max(self.top()),
                        right: width,
                        bottom: banner_bottom,
                    },
                    p.line,
                );
            }
            if upper > banner_bottom {
                fill(
                    dc,
                    RECT {
                        left: 0,
                        top: banner_bottom,
                        right: width,
                        bottom: upper,
                    },
                    p.paper,
                );
                fill(
                    dc,
                    RECT {
                        left: 0,
                        top: (upper - s(1)).max(banner_bottom),
                        right: width,
                        bottom: upper,
                    },
                    p.line,
                );
            }
        }
        banner_bottom
    }

    unsafe fn draw_status_surface(&self, dc: HDC, width: i32, status_top: i32, p: &Palette) {
        let s = |v| self.scale(v);
        let height = status_top + self.bottom();
        unsafe {
            fill(
                dc,
                RECT {
                    left: 0,
                    top: status_top,
                    right: width,
                    bottom: height,
                },
                p.paper,
            );
            fill(
                dc,
                RECT {
                    left: 0,
                    top: status_top,
                    right: width,
                    bottom: (status_top + s(1)).min(height),
                },
                p.line,
            );
        }
    }

    unsafe fn draw_menu_bar(&self, dc: HDC, view: &View<'_>, p: &Palette) {
        let s = |v| self.scale(v);
        unsafe {
            for (menu, rect) in self.menu_rects() {
                let active = view.open_menu == Some(menu) || view.hover == Hit::Menu(menu);
                if active {
                    round_rect(dc, rect, s(5), p.menu_hover, p.hover_border(None));
                }
                text(
                    dc,
                    menu.label(),
                    rect,
                    if active { p.hover_text(p.ink) } else { p.ink },
                    DT_CENTER,
                );
            }
        }
    }

    unsafe fn draw_right_controls(&self, dc: HDC, width: i32, view: &View<'_>, p: &Palette) {
        let s = |v| self.scale(v);
        let has_parse = !matches!(view.parse_state, ParseState::None);
        let (upd, parse, fmt, lang) = self.right_controls(
            width,
            view.can_format,
            has_parse,
            view.update_label.is_some(),
            view.show_language,
        );
        unsafe {
            if !self.small.is_null() {
                SelectObject(dc, self.small as _);
            }
            if let (Some(rect), Some(label)) = (upd, view.update_label) {
                let hovered = view.hover == Hit::Update;
                let bg = if hovered { p.update_hover } else { p.update_bg };
                round_rect(dc, rect, s(5), bg, Some(p.update_border));
                text(
                    dc,
                    label,
                    inset_h(rect, s(4)),
                    if hovered {
                        p.hover_text(p.green)
                    } else {
                        p.green
                    },
                    DT_CENTER,
                );
            }
            if let Some(rect) = parse {
                match view.parse_state {
                    ParseState::Valid(msg) => {
                        round_rect(dc, rect, s(5), p.ok_bg, Some(p.ok_border));
                        text(dc, msg, inset_h(rect, s(6)), p.ok_ink, DT_CENTER);
                    }
                    ParseState::Error(msg) => {
                        let hovered = view.hover == Hit::ParseBadge;
                        let bg = if hovered { p.err_hover } else { p.err_bg };
                        round_rect(dc, rect, s(5), bg, Some(p.err_border));
                        if !self.semibold.is_null() {
                            SelectObject(dc, self.semibold as _);
                        }
                        text(
                            dc,
                            msg,
                            inset_h(rect, s(6)),
                            if hovered {
                                p.hover_text(p.err_ink)
                            } else {
                                p.err_ink
                            },
                            DT_CENTER,
                        );
                        if !self.small.is_null() {
                            SelectObject(dc, self.small as _);
                        }
                    }
                    ParseState::None => {}
                }
            }
            if let Some(rect) = fmt {
                let hovered = view.hover == Hit::FormatBtn;
                let bg = if hovered { p.format_hover } else { p.format_bg };
                round_rect(dc, rect, s(5), bg, Some(p.green_border));
                if !self.semibold.is_null() {
                    SelectObject(dc, self.semibold as _);
                }
                text(
                    dc,
                    "Format",
                    inset_h(rect, s(4)),
                    if hovered {
                        p.hover_text(p.green)
                    } else {
                        p.green
                    },
                    DT_CENTER,
                );
                if !self.small.is_null() {
                    SelectObject(dc, self.small as _);
                }
            }
            if let Some(rect) = lang {
                let hovered = view.hover == Hit::LanguageBtn;
                let bg = if hovered { p.pill_hover } else { p.pill_bg };
                round_rect(dc, rect, s(5), bg, Some(p.line));
                let label = format!("{} ▾", view.language_label);
                text(
                    dc,
                    &label,
                    inset_h(rect, s(4)),
                    if hovered { p.hover_text(p.ink) } else { p.ink },
                    DT_CENTER,
                );
            }
        }
    }

    unsafe fn draw_tab_strip(&self, dc: HDC, width: i32, upper: i32, view: &View<'_>, p: &Palette) {
        let s = |v| self.scale(v);
        unsafe {
            if !self.regular.is_null() {
                SelectObject(dc, self.regular as _);
            }
            fill(
                dc,
                RECT {
                    left: 0,
                    top: self.top() - s(1),
                    right: width,
                    bottom: self.top().min(upper),
                },
                p.line,
            );

            let (start, shown, tab_width, overflow) =
                self.visible_tabs(width, view.tabs.len(), view.active, view.first_tab);
            for (i, tab) in view.tabs.iter().enumerate().skip(start).take(shown) {
                let r = self.tab_rect(i, start, tab_width);
                self.draw_tab(dc, i, tab, r, view, p);
            }

            let plus = self.new_tab_rect(shown, tab_width);
            let plus_hovered = view.hover == Hit::New;
            if plus_hovered {
                round_rect(dc, plus, s(5), p.menu_hover, p.hover_border(None));
            }
            text(
                dc,
                "+",
                plus,
                if plus_hovered {
                    p.hover_text(p.ink)
                } else {
                    p.muted
                },
                DT_CENTER,
            );

            if overflow {
                let ov = self.overflow_rect(width);
                let ov_hovered = view.hover == Hit::TabsOverflow;
                let bg = if ov_hovered { p.pill_hover } else { p.pill_bg };
                round_rect(dc, ov, s(5), bg, Some(p.line));
                if !self.small.is_null() {
                    SelectObject(dc, self.small as _);
                }
                let hidden = view.tabs.len().saturating_sub(shown);
                let badge = format!("+{hidden}");
                text(
                    dc,
                    &badge,
                    ov,
                    if ov_hovered {
                        p.hover_text(p.muted)
                    } else {
                        p.muted
                    },
                    DT_CENTER,
                );
            }
        }
    }

    unsafe fn draw_tab(
        &self,
        dc: HDC,
        i: usize,
        tab: &super::Tab<'_>,
        r: RECT,
        view: &View<'_>,
        p: &Palette,
    ) {
        let s = |v| self.scale(v);
        let is_active = i == view.active;
        let is_tab_hover = view.hover == Hit::Tab(i) || view.hover == Hit::Close(i);
        unsafe {
            if is_active {
                fill(dc, r, p.paper);
                fill(
                    dc,
                    RECT {
                        left: r.left,
                        top: r.top,
                        right: r.right,
                        bottom: r.top + s(2),
                    },
                    p.green,
                );
                fill(
                    dc,
                    RECT {
                        left: r.left,
                        top: r.top,
                        right: r.left + s(1),
                        bottom: r.bottom,
                    },
                    p.line,
                );
                fill(
                    dc,
                    RECT {
                        left: r.right - s(1),
                        top: r.top,
                        right: r.right,
                        bottom: r.bottom,
                    },
                    p.line,
                );
            } else if is_tab_hover {
                let hover_rect = RECT {
                    left: r.left + s(2),
                    top: r.top + s(3),
                    right: r.right - s(2),
                    bottom: r.bottom - s(2),
                };
                fill(dc, hover_rect, p.tab_hover);
                if p.highlight_ink.is_some() {
                    frame(dc, hover_rect, s(1), p.line);
                }
            }
            let badge_h = s(15);
            let badge_w = s(20);
            let badge_y = r.top + ((r.bottom - r.top) - badge_h) / 2 + s(1);
            let badge_rect = RECT {
                left: r.left + s(8),
                top: badge_y,
                right: r.left + s(8) + badge_w,
                bottom: badge_y + badge_h,
            };
            if badge_rect.right < r.right - s(30) {
                let (glyph, badge_bg, badge_border, badge_ink) =
                    tab_badge(tab.language, view.dark, is_active);
                round_rect(dc, badge_rect, s(4), badge_bg, Some(badge_border));
                if !self.badge.is_null() {
                    SelectObject(dc, self.badge as _);
                }
                text(dc, glyph, badge_rect, badge_ink, DT_CENTER);
                if !self.regular.is_null() {
                    SelectObject(dc, self.regular as _);
                }
            }
            let label = RECT {
                left: r.left + s(33),
                top: r.top + s(1),
                right: (r.right - s(30)).max(r.left + s(33)),
                bottom: r.bottom,
            };
            let label_ink = if is_active {
                p.ink
            } else if is_tab_hover {
                p.hover_text(p.muted)
            } else {
                p.muted
            };
            if tab.pinned {
                draw_pinned_tab_label(dc, tab.label, label, label_ink);
            } else {
                text(dc, tab.label, label, label_ink, DT_LEFT);
            }
            let close = RECT {
                left: r.right - s(24),
                top: r.top + s(7),
                right: r.right - s(5),
                bottom: r.bottom - s(7),
            };
            let close_hovered = view.hover == Hit::Close(i);
            if close_hovered {
                round_rect(dc, close, s(4), p.close_hover, p.hover_border(None));
            }
            let (glyph, color) = if tab.dirty && !close_hovered {
                (
                    "●",
                    if !is_active && is_tab_hover {
                        p.hover_text(p.green)
                    } else {
                        p.green
                    },
                )
            } else {
                (
                    "×",
                    if close_hovered {
                        p.hover_text(p.ink)
                    } else if !is_active && is_tab_hover {
                        p.hover_text(p.muted)
                    } else {
                        p.muted
                    },
                )
            };
            text(dc, glyph, close, color, DT_CENTER);

            if !is_active && i + 1 != view.active && !is_tab_hover {
                fill(
                    dc,
                    RECT {
                        left: r.right - s(1),
                        top: r.top + s(8),
                        right: r.right,
                        bottom: r.bottom - s(8),
                    },
                    p.line,
                );
            }
        }
    }

    unsafe fn draw_banner(
        &self,
        dc: HDC,
        width: i32,
        banner_bottom: i32,
        view: &View<'_>,
        p: &Palette,
    ) {
        if self.banner_h(&view.banner) == 0 {
            return;
        }
        let s = |v| self.scale(v);
        unsafe {
            if !self.small.is_null() {
                SelectObject(dc, self.small as _);
            }
            let (btns, len) = self.layout_banner_buttons(width, &view.banner);
            let leftmost = btns
                .first()
                .filter(|_| len > 0)
                .map_or(width - s(12), |b| b.rect.left);
            let (label, label_ink, progress_fraction) = match view.banner {
                Banner::Progress {
                    label, fraction, ..
                } => (label, p.ink, Some(fraction)),
                Banner::LargeFile { label, .. } => (label, p.muted, None),
                Banner::Conflict { label } => (label, p.err_ink, None),
                Banner::ExternalChanged { message, .. } => (message, p.ink, None),
                Banner::RecoveryFailed { message, .. } => (message, p.err_ink, None),
                Banner::None => return,
            };
            let text_right = match progress_fraction {
                Some(fraction) => self.draw_progress_bar(dc, leftmost, fraction, p),
                None => (leftmost - s(10)).max(s(14)),
            };
            text(
                dc,
                label,
                RECT {
                    left: s(14),
                    top: self.top(),
                    right: text_right,
                    bottom: banner_bottom - s(1),
                },
                label_ink,
                DT_LEFT,
            );
            for btn in &btns[..len] {
                self.draw_banner_button(
                    dc,
                    btn.rect,
                    btn.label,
                    view.hover == btn.hit,
                    btn.style,
                    p,
                );
                if btn.enabled && btn.rect.right > btn.rect.left && view.focus == Some(btn.hit) {
                    frame(dc, btn.rect, s(2), p.ink);
                }
            }
        }
    }

    unsafe fn draw_progress_bar(
        &self,
        dc: HDC,
        leftmost: i32,
        fraction: Option<f64>,
        p: &Palette,
    ) -> i32 {
        let s = |v| self.scale(v);
        let bar_right = (leftmost - s(12)).max(s(14));
        let bar_left = (bar_right - s(150)).max(s(14));
        if bar_right > bar_left + s(20) {
            let track = RECT {
                left: bar_left,
                top: self.top() + s(13),
                right: bar_right,
                bottom: self.top() + s(21),
            };
            unsafe {
                round_rect(dc, track, s(4), p.progress_track, None);
                let pct = fraction.unwrap_or(0.35).clamp(0.05, 1.0);
                let fill_w = ((track.right - track.left) as f64 * pct).round() as i32;
                if fill_w > 2 {
                    round_rect(
                        dc,
                        RECT {
                            right: (track.left + fill_w).min(track.right),
                            ..track
                        },
                        s(4),
                        p.progress_fill,
                        None,
                    );
                }
            }
        }
        (bar_left - s(12)).max(s(14))
    }

    unsafe fn draw_status(
        &self,
        dc: HDC,
        width: i32,
        status_top: i32,
        view: &View<'_>,
        p: &Palette,
    ) {
        let s = |v| self.scale(v);
        let height = status_top + self.bottom();
        unsafe {
            if !self.small.is_null() {
                SelectObject(dc, self.small as _);
            }
            if let Some(seg) = view.status_segments {
                let layout = self.status_layout(
                    Some(dc),
                    width,
                    status_top,
                    height,
                    view.status,
                    view.status_is_error,
                    Some(seg),
                );
                let info_hovered = !view.status_is_error && view.hover == Hit::StatusInfo;
                if let Some(r) = layout.info.filter(|_| info_hovered) {
                    round_rect(dc, r, s(4), p.menu_hover, p.hover_border(None));
                }
                text(
                    dc,
                    view.status,
                    RECT {
                        left: s(14),
                        top: status_top + s(1),
                        right: layout.left_text_right,
                        bottom: height,
                    },
                    if view.status_is_error {
                        p.err_ink
                    } else if info_hovered {
                        p.hover_text(p.ink)
                    } else {
                        p.muted
                    },
                    DT_LEFT,
                );
                for (opt_rect, label, hit_kind) in [
                    (layout.encoding, seg.encoding, Hit::StatusEncoding),
                    (layout.eol, seg.eol, Hit::StatusEol),
                    (layout.zoom, seg.zoom, Hit::StatusZoom),
                ] {
                    if let Some(r) = opt_rect {
                        let hovered = view.hover == hit_kind;
                        if hovered {
                            round_rect(dc, r, s(4), p.menu_hover, p.hover_border(None));
                        }
                        text(
                            dc,
                            label,
                            r,
                            if hovered {
                                p.hover_text(p.ink)
                            } else {
                                p.muted
                            },
                            DT_CENTER,
                        );
                    }
                }
            } else {
                text(
                    dc,
                    view.status,
                    RECT {
                        left: s(14),
                        top: status_top + s(1),
                        right: (width - s(14)).max(s(14)),
                        bottom: height,
                    },
                    if view.status_is_error {
                        p.err_ink
                    } else {
                        p.muted
                    },
                    DT_LEFT,
                );
            }
        }
    }

    unsafe fn draw_banner_button(
        &self,
        dc: HDC,
        rect: RECT,
        label: &str,
        hovered: bool,
        style: BannerBtnStyle,
        p: &Palette,
    ) {
        if rect.right <= rect.left {
            return;
        }
        let (bg, border, ink, bold) = match style {
            BannerBtnStyle::Neutral => (
                if hovered { p.pill_hover } else { p.pill_bg },
                p.line,
                if hovered { p.hover_text(p.ink) } else { p.ink },
                false,
            ),
            BannerBtnStyle::Active => (
                if hovered { p.format_hover } else { p.format_bg },
                p.green_border,
                if hovered {
                    p.hover_text(p.green)
                } else {
                    p.green
                },
                false,
            ),
            BannerBtnStyle::Disabled => (p.banner_bg, p.line, p.disabled_ink, false),
            BannerBtnStyle::Primary => (
                if hovered { p.format_hover } else { p.format_bg },
                p.green_border,
                if hovered {
                    p.hover_text(p.green)
                } else {
                    p.green
                },
                true,
            ),
            BannerBtnStyle::Danger => (
                if hovered { p.err_hover } else { p.err_bg },
                p.err_border,
                if hovered {
                    p.hover_text(p.err_ink)
                } else {
                    p.err_ink
                },
                true,
            ),
        };
        unsafe {
            round_rect(dc, rect, self.scale(5), bg, Some(border));
            if bold && !self.semibold.is_null() {
                SelectObject(dc, self.semibold as _);
            }
            text(dc, label, rect, ink, DT_CENTER);
            if bold && !self.small.is_null() {
                SelectObject(dc, self.small as _);
            }
        }
    }

    pub fn paint_toast(&self, hwnd: HWND, label: &str, dark: bool) {
        unsafe {
            let mut ps: PAINTSTRUCT = zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            if hdc.is_null() {
                return;
            }
            let mut rect = RECT::default();
            GetClientRect(hwnd, &mut rect);
            let width = (rect.right - rect.left).max(1);
            let height = (rect.bottom - rect.top).max(1);

            let offscreen = OffscreenDC::new(hdc, width, height);
            let target_dc = offscreen.as_ref().map_or(hdc, OffscreenDC::dc);

            let p = Palette::for_theme(dark);
            let pill = RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            };
            fill(target_dc, pill, p.ok_bg);
            round_rect(target_dc, pill, self.scale(14), p.ok_bg, Some(p.ok_border));
            SetBkMode(target_dc, TRANSPARENT as i32);
            let old_font = if !self.small.is_null() {
                SelectObject(target_dc, self.small as _)
            } else {
                null_mut()
            };
            text(target_dc, label, pill, p.ok_ink, DT_CENTER);
            if !old_font.is_null() {
                SelectObject(target_dc, old_font);
            }

            if let Some(buf) = offscreen {
                buf.blit_to(hdc, 0, 0, width, height, 0);
            }
            EndPaint(hwnd, &ps);
        }
    }
}
