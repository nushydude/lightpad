use std::{mem::zeroed, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{
        BeginPaint, BitBlt, CLEARTYPE_QUALITY, CreateCompatibleBitmap, CreateCompatibleDC,
        CreateFontW, DC_BRUSH, DC_PEN, DEFAULT_CHARSET, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT,
        DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW,
        EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, GetStockObject, HDC, HFONT, NULL_PEN,
        PAINTSTRUCT, RoundRect, SRCCOPY, SelectObject, SetBkMode, SetDCBrushColor, SetDCPenColor,
        SetTextColor, TRANSPARENT,
    },
    UI::WindowsAndMessaging::GetClientRect,
};

pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
}

pub const PAPER: u32 = rgb(250, 249, 245);
pub const BAR: u32 = rgb(242, 241, 235);
pub const INK: u32 = rgb(43, 49, 44);
const MUTED: u32 = rgb(107, 114, 105);
const LINE: u32 = rgb(220, 221, 212);
const GREEN: u32 = rgb(69, 105, 83);
const GREEN_BORDER: u32 = rgb(194, 212, 194);
const NEW_BG: u32 = rgb(230, 238, 228);
const NEW_HOVER: u32 = rgb(216, 229, 214);
const BTN_HOVER: u32 = rgb(231, 230, 223);
const TAB_HOVER: u32 = rgb(234, 233, 226);
const CLOSE_HOVER: u32 = rgb(222, 221, 214);
const VERSION_BG: u32 = rgb(233, 232, 224);
const UPDATE_BG: u32 = rgb(221, 236, 224);
const UPDATE_HOVER: u32 = rgb(206, 226, 210);
const UPDATE_BORDER: u32 = rgb(174, 202, 181);
const MARK_INK: u32 = rgb(247, 249, 244);
const MARK_DOT: u32 = rgb(196, 222, 203);

pub const fn scale_dpi(value: i32, dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi };
    ((value as i64 * dpi as i64 + 48) / 96) as i32
}

pub struct View<'a> {
    pub tabs: &'a [Tab<'a>],
    pub active: usize,
    pub hover: Hit,
    pub status: &'a str,
    pub detail: &'a str,
    pub version: &'a str,
    pub update_label: Option<&'a str>,
    pub panel_height: i32,
}

pub struct Tab<'a> {
    pub label: &'a str,
    pub dirty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Hit {
    #[default]
    None,
    Update,
    New,
    Open,
    Menu,
    Tab(usize),
    Close(usize),
    TabsOverflow,
}

pub struct Chrome {
    dpi: u32,
    regular: HFONT,
    semibold: HFONT,
    small: HFONT,
    micro: HFONT,
}

impl Chrome {
    pub fn new(dpi: u32) -> Self {
        let dpi = dpi.max(1);
        let font = |size: i32, weight: i32| {
            let height = -scale_dpi(size, dpi);
            let face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
            unsafe {
                CreateFontW(
                    height,
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET as u32,
                    0,
                    0,
                    CLEARTYPE_QUALITY as u32,
                    0,
                    face.as_ptr(),
                )
            }
        };
        Self {
            dpi,
            regular: font(13, FW_NORMAL as i32),
            semibold: font(14, FW_SEMIBOLD as i32),
            small: font(12, FW_NORMAL as i32),
            micro: font(11, FW_SEMIBOLD as i32),
        }
    }

    pub fn scale(&self, value: i32) -> i32 {
        scale_dpi(value, self.dpi)
    }

    pub fn header_height(&self) -> i32 {
        self.scale(48)
    }

    pub fn top(&self) -> i32 {
        self.scale(84)
    }

    pub fn bottom(&self) -> i32 {
        self.scale(28)
    }

    fn rect(&self, l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT {
            left: self.scale(l),
            top: self.scale(t),
            right: self.scale(r),
            bottom: self.scale(b),
        }
    }

    fn controls(&self, width: i32, has_update: bool) -> (Option<RECT>, RECT, RECT, RECT) {
        let s = |v| self.scale(v);
        let top = s(10);
        let bottom = s(38);
        let menu = RECT {
            left: (width - s(44)).max(0),
            top,
            right: (width - s(12)).max(0),
            bottom,
        };
        let open = RECT {
            left: (menu.left - s(64)).max(0),
            top,
            right: (menu.left - s(6)).max(0),
            bottom,
        };
        let new = RECT {
            left: (open.left - s(76)).max(0),
            top,
            right: (open.left - s(6)).max(0),
            bottom,
        };
        let update = if has_update && new.left > s(290) {
            Some(RECT {
                left: (new.left - s(126)).max(0),
                top,
                right: (new.left - s(8)).max(0),
                bottom,
            })
        } else {
            None
        };
        (update, new, open, menu)
    }

    // Keep a contiguous window of tabs visible, moving it as the active tab moves.
    fn visible_tabs(&self, width: i32, count: usize, active: usize) -> (usize, usize, i32, bool) {
        let margin = self.scale(14);
        let full_available = (width - margin * 2).max(0);
        let minimum = self.scale(120).max(1);
        let raw_capacity = (full_available / minimum).max(1) as usize;
        let overflow = count > raw_capacity;
        let reserve = if overflow { self.scale(44) } else { 0 };
        let available = (full_available - reserve).max(0);
        let capacity = (available / minimum).max(1) as usize;
        let shown = count.min(capacity);
        let start = active
            .min(count.saturating_sub(1))
            .saturating_add(1)
            .saturating_sub(shown)
            .min(count.saturating_sub(shown));
        let tab_width = if shown == 0 {
            0
        } else {
            (available / shown as i32).min(self.scale(216))
        };
        (start, shown, tab_width, overflow)
    }

    fn tab_rect(&self, index: usize, start: usize, tab_width: i32) -> RECT {
        let x = self.scale(14) + (index - start) as i32 * tab_width;
        RECT {
            left: x,
            top: self.header_height(),
            right: x + tab_width,
            bottom: self.top(),
        }
    }

    fn overflow_rect(&self, width: i32) -> RECT {
        RECT {
            left: (width - self.scale(50)).max(0),
            top: self.header_height() + self.scale(5),
            right: (width - self.scale(12)).max(0),
            bottom: self.top() - self.scale(5),
        }
    }

    pub fn hit(
        &self,
        width: i32,
        x: i32,
        y: i32,
        tab_count: usize,
        active: usize,
        has_update: bool,
    ) -> Hit {
        fn contains(r: &RECT, x: i32, y: i32) -> bool {
            x >= r.left && x < r.right && y >= r.top && y < r.bottom
        }
        let (update, new, open, menu) = self.controls(width, has_update);
        if contains(&menu, x, y) {
            return Hit::Menu;
        }
        if contains(&open, x, y) {
            return Hit::Open;
        }
        if contains(&new, x, y) {
            return Hit::New;
        }
        if let Some(update) = update {
            if contains(&update, x, y) {
                return Hit::Update;
            }
        }
        let (start, shown, tab_width, overflow) = self.visible_tabs(width, tab_count, active);
        if overflow && contains(&self.overflow_rect(width), x, y) {
            return Hit::TabsOverflow;
        }
        for i in start..start + shown {
            let r = self.tab_rect(i, start, tab_width);
            if contains(&r, x, y) {
                if x >= r.right - self.scale(32) {
                    return Hit::Close(i);
                }
                return Hit::Tab(i);
            }
        }
        Hit::None
    }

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
                let bottom = self.bottom().min(height);
                let upper = self
                    .top()
                    .saturating_add(view.panel_height.max(0))
                    .min(height - bottom);
                if view.tabs.is_empty() && upper < height - bottom {
                    fill(
                        dc,
                        RECT {
                            left: 0,
                            top: upper,
                            right: width,
                            bottom: height - bottom,
                        },
                        PAPER,
                    );
                }
                let mem = CreateCompatibleDC(dc);
                let bitmap = CreateCompatibleBitmap(dc, width, (upper + bottom).max(1));
                if !mem.is_null() && !bitmap.is_null() {
                    let old = SelectObject(mem, bitmap as _);
                    self.draw(mem, width, upper, upper, view);
                    if upper > 0 {
                        BitBlt(dc, 0, 0, width, upper, mem, 0, 0, SRCCOPY);
                    }
                    if bottom > 0 {
                        BitBlt(
                            dc,
                            0,
                            height - bottom,
                            width,
                            bottom,
                            mem,
                            0,
                            upper,
                            SRCCOPY,
                        );
                    }
                    SelectObject(mem, old);
                } else {
                    self.draw(dc, width, upper, height - bottom, view);
                }
                if !bitmap.is_null() {
                    DeleteObject(bitmap as _);
                }
                if !mem.is_null() {
                    DeleteDC(mem);
                }
            }
            EndPaint(hwnd, &ps);
        }
    }

    unsafe fn draw(&self, dc: HDC, width: i32, upper: i32, status_top: i32, view: &View<'_>) {
        let s = |v| self.scale(v);
        unsafe {
            // Top bar + tab strip background
            fill(
                dc,
                RECT {
                    left: 0,
                    top: 0,
                    right: width,
                    bottom: upper,
                },
                BAR,
            );
            // Panel background below tab strip
            if upper > self.top() {
                fill(
                    dc,
                    RECT {
                        left: 0,
                        top: self.top(),
                        right: width,
                        bottom: upper,
                    },
                    PAPER,
                );
                fill(
                    dc,
                    RECT {
                        left: 0,
                        top: (upper - s(1)).max(self.top()),
                        right: width,
                        bottom: upper,
                    },
                    LINE,
                );
            }
            // Status bar surface + hairline
            let height = status_top + self.bottom();
            fill(
                dc,
                RECT {
                    left: 0,
                    top: status_top,
                    right: width,
                    bottom: height,
                },
                PAPER,
            );
            fill(
                dc,
                RECT {
                    left: 0,
                    top: status_top,
                    right: width,
                    bottom: (status_top + s(1)).min(height),
                },
                LINE,
            );

            // Brand mark matching assets/lightpad.ico
            round_rect(dc, self.rect(16, 12, 40, 36), s(6), GREEN, None);
            fill(dc, self.rect(21, 18, 35, 20), MARK_INK);
            fill(dc, self.rect(21, 23, 33, 25), MARK_INK);
            fill(dc, self.rect(21, 28, 29, 30), MARK_INK);
            fill(dc, self.rect(31, 28, 34, 30), MARK_DOT);

            let old = if !self.regular.is_null() {
                SelectObject(dc, self.regular as _)
            } else {
                null_mut()
            };
            SetBkMode(dc, TRANSPARENT as i32);

            if !self.semibold.is_null() {
                SelectObject(dc, self.semibold as _);
            }
            text(dc, "Lightpad", self.rect(48, 10, 122, 38), INK, DT_LEFT);

            if !view.version.is_empty() {
                let badge = self.rect(118, 15, 168, 33);
                round_rect(dc, badge, s(9), VERSION_BG, Some(LINE));
                if !self.micro.is_null() {
                    SelectObject(dc, self.micro as _);
                }
                text(dc, view.version, badge, MUTED, DT_CENTER);
            }

            if !self.regular.is_null() {
                SelectObject(dc, self.regular as _);
            }
            let (update, new, open, menu) = self.controls(width, view.update_label.is_some());
            if let (Some(rect), Some(label)) = (update, view.update_label) {
                let bg = if view.hover == Hit::Update {
                    UPDATE_HOVER
                } else {
                    UPDATE_BG
                };
                round_rect(dc, rect, s(6), bg, Some(UPDATE_BORDER));
                if !self.small.is_null() {
                    SelectObject(dc, self.small as _);
                }
                text(dc, label, rect, GREEN, DT_CENTER);
                if !self.regular.is_null() {
                    SelectObject(dc, self.regular as _);
                }
            }
            let new_bg = if view.hover == Hit::New {
                NEW_HOVER
            } else {
                NEW_BG
            };
            round_rect(dc, new, s(6), new_bg, Some(GREEN_BORDER));
            text(dc, "+ New", new, GREEN, DT_CENTER);

            if view.hover == Hit::Open {
                round_rect(dc, open, s(6), BTN_HOVER, None);
            }
            text(dc, "Open", open, INK, DT_CENTER);

            if view.hover == Hit::Menu {
                round_rect(dc, menu, s(6), BTN_HOVER, None);
            }
            text(dc, "···", menu, INK, DT_CENTER);

            // Bottom hairline of the tab bar (drawn before active tab so active tab merges cleanly)
            fill(
                dc,
                RECT {
                    left: 0,
                    top: self.top() - s(1),
                    right: width,
                    bottom: self.top().min(upper),
                },
                LINE,
            );

            let (start, shown, tab_width, overflow) =
                self.visible_tabs(width, view.tabs.len(), view.active);
            for (i, tab) in view.tabs.iter().enumerate().skip(start).take(shown) {
                let r = self.tab_rect(i, start, tab_width);
                let is_active = i == view.active;
                let is_tab_hover = view.hover == Hit::Tab(i) || view.hover == Hit::Close(i);
                if is_active {
                    fill(dc, r, PAPER);
                    fill(
                        dc,
                        RECT {
                            left: r.left,
                            top: r.top,
                            right: r.right,
                            bottom: r.top + s(2),
                        },
                        GREEN,
                    );
                    fill(
                        dc,
                        RECT {
                            left: r.left,
                            top: r.top,
                            right: r.left + s(1),
                            bottom: r.bottom,
                        },
                        LINE,
                    );
                    fill(
                        dc,
                        RECT {
                            left: r.right - s(1),
                            top: r.top,
                            right: r.right,
                            bottom: r.bottom,
                        },
                        LINE,
                    );
                } else if is_tab_hover {
                    fill(
                        dc,
                        RECT {
                            left: r.left + s(2),
                            top: r.top + s(3),
                            right: r.right - s(2),
                            bottom: r.bottom - s(2),
                        },
                        TAB_HOVER,
                    );
                }
                let label = RECT {
                    left: r.left + s(12),
                    top: r.top + s(1),
                    right: (r.right - s(32)).max(r.left + s(12)),
                    bottom: r.bottom,
                };
                text(
                    dc,
                    tab.label,
                    label,
                    if is_active { INK } else { MUTED },
                    DT_LEFT,
                );
                let close = RECT {
                    left: r.right - s(26),
                    top: r.top + s(8),
                    right: r.right - s(6),
                    bottom: r.bottom - s(8),
                };
                let close_hovered = view.hover == Hit::Close(i);
                if close_hovered {
                    round_rect(dc, close, s(4), CLOSE_HOVER, None);
                }
                let (glyph, color) = if tab.dirty && !close_hovered {
                    ("●", GREEN)
                } else {
                    ("×", if close_hovered { INK } else { MUTED })
                };
                text(dc, glyph, close, color, DT_CENTER);

                if !is_active && i + 1 != view.active && !is_tab_hover {
                    fill(
                        dc,
                        RECT {
                            left: r.right - s(1),
                            top: r.top + s(9),
                            right: r.right,
                            bottom: r.bottom - s(9),
                        },
                        LINE,
                    );
                }
            }

            if overflow {
                let ov = self.overflow_rect(width);
                let bg = if view.hover == Hit::TabsOverflow {
                    BTN_HOVER
                } else {
                    VERSION_BG
                };
                round_rect(dc, ov, s(5), bg, Some(LINE));
                if !self.small.is_null() {
                    SelectObject(dc, self.small as _);
                }
                let hidden = view.tabs.len().saturating_sub(shown);
                let badge = format!("+{hidden}");
                text(dc, &badge, ov, MUTED, DT_CENTER);
            }

            // Status bar
            if !self.small.is_null() {
                SelectObject(dc, self.small as _);
            }
            let detail_width = s(360).min(width / 2);
            text(
                dc,
                view.status,
                RECT {
                    left: s(16),
                    top: status_top + s(1),
                    right: (width - detail_width - s(12)).max(s(16)),
                    bottom: height,
                },
                MUTED,
                DT_LEFT,
            );
            text(
                dc,
                view.detail,
                RECT {
                    left: (width - detail_width).max(s(16)),
                    top: status_top + s(1),
                    right: (width - s(16)).max(s(16)),
                    bottom: height,
                },
                MUTED,
                DT_RIGHT,
            );
            if !old.is_null() {
                SelectObject(dc, old);
            }
        }
    }
}

impl Drop for Chrome {
    fn drop(&mut self) {
        unsafe {
            for font in [self.regular, self.semibold, self.small, self.micro] {
                if !font.is_null() {
                    DeleteObject(font as _);
                }
            }
        }
    }
}

unsafe fn fill(dc: HDC, rect: RECT, color: u32) {
    unsafe {
        let brush = GetStockObject(DC_BRUSH);
        SetDCBrushColor(dc, color);
        FillRect(dc, &rect, brush);
    }
}

unsafe fn round_rect(dc: HDC, rect: RECT, radius: i32, fill_color: u32, border: Option<u32>) {
    unsafe {
        let old_brush = SelectObject(dc, GetStockObject(DC_BRUSH));
        SetDCBrushColor(dc, fill_color);
        let old_pen = match border {
            Some(color) => {
                let prev = SelectObject(dc, GetStockObject(DC_PEN));
                SetDCPenColor(dc, color);
                prev
            }
            None => SelectObject(dc, GetStockObject(NULL_PEN)),
        };
        RoundRect(
            dc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        );
        SelectObject(dc, old_pen);
        SelectObject(dc, old_brush);
    }
}

unsafe fn text(dc: HDC, value: &str, mut rect: RECT, color: u32, align: u32) {
    let wide: Vec<u16> = value.encode_utf16().collect();
    unsafe {
        SetTextColor(dc, color);
        DrawTextW(
            dc,
            wide.as_ptr(),
            wide.len() as i32,
            &mut rect,
            align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_testing_tracks_visible_tab_window_and_close_targets() {
        let chrome = Chrome::new(96);
        // With overflow reserve (44px) and 120px min tabs, 2 tabs fit in 400px -> window 6..8.
        assert_eq!(chrome.hit(400, 30, 65, 10, 7, false), Hit::Tab(6));
        assert_eq!(chrome.hit(400, 165, 65, 10, 7, false), Hit::Close(6));
        assert_eq!(chrome.hit(400, 220, 65, 10, 7, false), Hit::Tab(7));
        assert_eq!(chrome.hit(400, 370, 65, 10, 7, false), Hit::TabsOverflow);
        assert_eq!(chrome.hit(400, 30, 85, 10, 7, false), Hit::None);
    }

    #[test]
    fn controls_and_tab_hits_scale_with_dpi() {
        let chrome = Chrome::new(192);
        assert_eq!(chrome.top(), 168);
        assert_eq!(chrome.hit(800, 740, 48, 2, 0, false), Hit::Menu);
        assert_eq!(chrome.hit(800, 640, 48, 2, 0, false), Hit::Open);
        assert_eq!(chrome.hit(800, 500, 48, 2, 0, false), Hit::New);
        assert_eq!(chrome.hit(800, 70, 130, 2, 0, false), Hit::Tab(0));
    }

    #[test]
    fn update_pill_is_hit_tested_when_present() {
        let chrome = Chrome::new(96);
        assert_eq!(chrome.hit(700, 420, 24, 1, 0, true), Hit::Update);
        assert_eq!(chrome.hit(700, 420, 24, 1, 0, false), Hit::None);
    }
}
