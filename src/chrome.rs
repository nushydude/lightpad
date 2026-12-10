use std::{mem::zeroed, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::{
        BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
        CreateSolidBrush, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
        DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, HDC, HFONT, PAINTSTRUCT, SRCCOPY,
        SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    },
    UI::WindowsAndMessaging::GetClientRect,
};

pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
}

const PAPER: u32 = rgb(250, 249, 245);
const BAR: u32 = rgb(245, 244, 239);
const INK: u32 = rgb(49, 55, 50);
const MUTED: u32 = rgb(113, 119, 110);
const LINE: u32 = rgb(224, 225, 217);
const GREEN: u32 = rgb(77, 111, 90);
const PALE_GREEN: u32 = rgb(231, 237, 229);

pub struct View<'a> {
    pub tabs: &'a [Tab<'a>],
    pub active: usize,
    pub status: &'a str,
    pub detail: &'a str,
    pub panel_height: i32,
}

pub struct Tab<'a> {
    pub label: &'a str,
    pub dirty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    None,
    New,
    Open,
    Menu,
    Tab(usize),
    Close(usize),
}

pub struct Chrome {
    dpi: u32,
    regular: HFONT,
    semibold: HFONT,
    small: HFONT,
}

impl Chrome {
    pub fn new(dpi: u32) -> Self {
        let dpi = dpi.max(1);
        let font = |size: i32, weight: i32| {
            let height = -((size as i64 * dpi as i64 + 48) / 96) as i32;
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
                    1,
                    0,
                    0,
                    5,
                    0,
                    face.as_ptr(),
                )
            }
        };
        Self {
            dpi,
            regular: font(13, 400),
            semibold: font(14, 600),
            small: font(12, 400),
        }
    }
    pub fn scale(&self, value: i32) -> i32 {
        ((value as i64 * self.dpi as i64 + 48) / 96) as i32
    }
    pub fn top(&self) -> i32 {
        self.scale(100)
    }
    pub fn bottom(&self) -> i32 {
        self.scale(30)
    }

    fn rect(&self, l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT {
            left: self.scale(l),
            top: self.scale(t),
            right: self.scale(r),
            bottom: self.scale(b),
        }
    }

    fn controls(&self, width: i32) -> (RECT, RECT, RECT) {
        let s = |v| self.scale(v);
        let menu = RECT {
            left: (width - s(46)).max(0),
            top: s(14),
            right: (width - s(14)).max(0),
            bottom: s(46),
        };
        let open = RECT {
            left: (width - s(117)).max(0),
            top: s(14),
            right: (width - s(50)).max(0),
            bottom: s(46),
        };
        let new = RECT {
            left: (width - s(187)).max(0),
            top: s(14),
            right: (width - s(121)).max(0),
            bottom: s(46),
        };
        (new, open, menu)
    }

    // Keep a contiguous window of tabs visible, moving it as the active tab moves.
    fn visible_tabs(&self, width: i32, count: usize, active: usize) -> (usize, usize, i32) {
        let available = (width - self.scale(32)).max(0);
        let minimum = self.scale(118).max(1);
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
            (available / shown as i32).min(self.scale(210))
        };
        (start, shown, tab_width)
    }

    fn tab_rect(&self, index: usize, start: usize, tab_width: i32) -> RECT {
        let x = self.scale(16) + (index - start) as i32 * tab_width;
        RECT {
            left: x,
            top: self.scale(60),
            right: x + tab_width,
            bottom: self.top(),
        }
    }

    pub fn hit(&self, width: i32, x: i32, y: i32, tab_count: usize, active: usize) -> Hit {
        fn contains(r: &RECT, x: i32, y: i32) -> bool {
            x >= r.left && x < r.right && y >= r.top && y < r.bottom
        }
        let (new, open, menu) = self.controls(width);
        if contains(&menu, x, y) {
            return Hit::Menu;
        }
        if contains(&open, x, y) {
            return Hit::Open;
        }
        if contains(&new, x, y) {
            return Hit::New;
        }
        let (start, shown, tab_width) = self.visible_tabs(width, tab_count, active);
        for i in start..start + shown {
            let r = self.tab_rect(i, start, tab_width);
            if contains(&r, x, y) {
                if x >= r.right - self.scale(34) {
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
                let mem = CreateCompatibleDC(dc);
                let bitmap = CreateCompatibleBitmap(dc, width, upper + bottom);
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
            fill(
                dc,
                RECT {
                    left: 0,
                    top: self.top().min(upper),
                    right: width,
                    bottom: upper,
                },
                PAPER,
            );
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

            // The mark is built from simple strokes so it stays crisp at any DPI.
            fill(dc, self.rect(20, 19, 43, 42), GREEN);
            fill(dc, self.rect(25, 24, 38, 26), rgb(245, 248, 242));
            fill(dc, self.rect(25, 29, 36, 31), rgb(245, 248, 242));
            fill(dc, self.rect(25, 34, 34, 36), rgb(245, 248, 242));
            let old = if !self.regular.is_null() {
                SelectObject(dc, self.regular as _)
            } else {
                null_mut()
            };
            SetBkMode(dc, TRANSPARENT as i32);
            if !self.semibold.is_null() {
                SelectObject(dc, self.semibold as _);
            }
            text(dc, "Lightpad", self.rect(53, 15, 150, 45), INK);
            if !self.regular.is_null() {
                SelectObject(dc, self.regular as _);
            }
            let (new, open, menu) = self.controls(width);
            fill(dc, new, PALE_GREEN);
            text(dc, "+  New", inset(new, s(10)), GREEN);
            text(dc, "Open", inset(open, s(12)), INK);
            text(dc, "···", inset(menu, s(7)), INK);

            let (start, shown, tab_width) = self.visible_tabs(width, view.tabs.len(), view.active);
            for (i, tab) in view.tabs.iter().enumerate().skip(start).take(shown) {
                let r = self.tab_rect(i, start, tab_width);
                if i == view.active {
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
                }
                let label = RECT {
                    left: r.left + s(14),
                    top: r.top,
                    right: (r.right - s(37)).max(r.left + s(14)),
                    bottom: r.bottom,
                };
                text(
                    dc,
                    tab.label,
                    label,
                    if i == view.active { INK } else { MUTED },
                );
                let close = RECT {
                    left: r.right - s(25),
                    top: r.top,
                    right: r.right - s(5),
                    bottom: r.bottom,
                };
                text(dc, if tab.dirty { "•" } else { "×" }, close, MUTED);
                if i != view.active {
                    fill(
                        dc,
                        RECT {
                            left: r.right - s(1),
                            top: r.top + s(10),
                            right: r.right,
                            bottom: r.bottom - s(10),
                        },
                        LINE,
                    );
                }
            }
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
            if !self.small.is_null() {
                SelectObject(dc, self.small as _);
            }
            text(
                dc,
                view.status,
                RECT {
                    left: s(20),
                    top: status_top,
                    right: (width - s(330).min(width / 2)).max(s(20)),
                    bottom: height,
                },
                MUTED,
            );
            let detail_width = s(330).min(width / 2);
            text(
                dc,
                view.detail,
                RECT {
                    left: width - detail_width,
                    top: status_top,
                    right: width - s(12),
                    bottom: height,
                },
                MUTED,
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
            for font in [self.regular, self.semibold, self.small] {
                if !font.is_null() {
                    DeleteObject(font as _);
                }
            }
        }
    }
}

fn inset(mut r: RECT, x: i32) -> RECT {
    r.left += x;
    r.right = r.right.max(r.left);
    r
}
unsafe fn fill(dc: HDC, rect: RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(color);
        if !brush.is_null() {
            FillRect(dc, &rect, brush);
            DeleteObject(brush as _);
        }
    }
}
unsafe fn text(dc: HDC, value: &str, mut rect: RECT, color: u32) {
    let wide: Vec<u16> = value.encode_utf16().collect();
    unsafe {
        SetTextColor(dc, color);
        DrawTextW(
            dc,
            wide.as_ptr(),
            wide.len() as i32,
            &mut rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hit_testing_tracks_visible_tab_window_and_close_targets() {
        let chrome = Chrome::new(96);
        // Three 118px tabs fit; selecting tab 7 moves the visible window to 5..8.
        assert_eq!(chrome.hit(400, 30, 75, 10, 7), Hit::Tab(5));
        assert_eq!(chrome.hit(400, 130, 75, 10, 7), Hit::Close(5));
        assert_eq!(chrome.hit(400, 275, 75, 10, 7), Hit::Tab(7));
        assert_eq!(chrome.hit(400, 30, 101, 10, 7), Hit::None);
    }

    #[test]
    fn controls_and_tab_hits_scale_with_dpi() {
        let chrome = Chrome::new(192);
        assert_eq!(chrome.top(), 200);
        assert_eq!(chrome.hit(800, 450, 50, 2, 0), Hit::New);
        assert_eq!(chrome.hit(800, 650, 50, 2, 0), Hit::Open);
        assert_eq!(chrome.hit(800, 750, 50, 2, 0), Hit::Menu);
        assert_eq!(chrome.hit(800, 70, 150, 2, 0), Hit::Tab(0));
    }
}
