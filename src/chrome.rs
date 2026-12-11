use std::{mem::zeroed, ptr::null_mut};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{
        BeginPaint, BitBlt, CLEARTYPE_QUALITY, CreateCompatibleBitmap, CreateCompatibleDC,
        CreateFontW, DC_BRUSH, DC_PEN, DEFAULT_CHARSET, DT_CALCRECT, DT_CENTER, DT_END_ELLIPSIS,
        DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject,
        DrawTextW, EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, GetStockObject, HDC, HFONT,
        NULL_PEN, PAINTSTRUCT, RoundRect, SRCCOPY, SelectObject, SetBkMode, SetDCBrushColor,
        SetDCPenColor, SetTextColor, TRANSPARENT,
    },
    UI::WindowsAndMessaging::GetClientRect,
};

pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
}

pub const PAPER: u32 = rgb(250, 249, 245);
pub const BAR: u32 = rgb(242, 241, 235);
pub const INK: u32 = rgb(43, 49, 44);
pub const MUTED: u32 = rgb(107, 114, 105);
const LINE: u32 = rgb(220, 221, 212);
const GREEN: u32 = rgb(58, 97, 74);
const GREEN_BORDER: u32 = rgb(186, 207, 189);
const FORMAT_BG: u32 = rgb(228, 238, 226);
const FORMAT_HOVER: u32 = rgb(213, 229, 211);
const PILL_BG: u32 = rgb(233, 232, 225);
const PILL_HOVER: u32 = rgb(222, 221, 213);
const MENU_HOVER: u32 = rgb(228, 227, 219);
const TAB_HOVER: u32 = rgb(234, 233, 226);
const CLOSE_HOVER: u32 = rgb(221, 220, 212);
const OK_BG: u32 = rgb(228, 240, 230);
const OK_BORDER: u32 = rgb(183, 212, 189);
const OK_INK: u32 = rgb(44, 102, 65);
const ERR_BG: u32 = rgb(252, 232, 230);
const ERR_HOVER: u32 = rgb(248, 217, 214);
const ERR_BORDER: u32 = rgb(232, 174, 168);
const ERR_INK: u32 = rgb(168, 46, 39);
const UPDATE_BG: u32 = rgb(221, 236, 224);
const UPDATE_HOVER: u32 = rgb(206, 226, 210);
const UPDATE_BORDER: u32 = rgb(174, 202, 181);
const BANNER_BG: u32 = rgb(246, 245, 239);
const PROGRESS_TRACK: u32 = rgb(228, 228, 220);
const PROGRESS_FILL: u32 = rgb(86, 134, 103);

pub const fn scale_dpi(value: i32, dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi };
    ((value as i64 * dpi as i64 + 48) / 96) as i32
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopMenu {
    File,
    Edit,
    Search,
    Format,
    View,
    Tabs,
    Help,
}

impl TopMenu {
    pub const ALL: &[Self] = &[
        Self::File,
        Self::Edit,
        Self::Search,
        Self::Format,
        Self::View,
        Self::Tabs,
        Self::Help,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::Edit => "Edit",
            Self::Search => "Search",
            Self::Format => "Format",
            Self::View => "View",
            Self::Tabs => "Tabs",
            Self::Help => "Help",
        }
    }

    const fn width(self) -> i32 {
        match self {
            Self::File => 40,
            Self::Edit => 40,
            Self::Search => 56,
            Self::Format => 56,
            Self::View => 44,
            Self::Tabs => 44,
            Self::Help => 44,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseState<'a> {
    None,
    Valid(&'a str),
    Error(&'a str),
}

#[derive(Debug, Clone, PartialEq)]
pub enum Banner<'a> {
    None,
    Progress {
        label: &'a str,
        fraction: Option<f64>,
    },
    LargeFile {
        label: &'a str,
        can_prev: bool,
        can_next: bool,
        can_pretty: bool,
        pretty: bool,
        wrap: bool,
    },
}

pub struct View<'a> {
    pub tabs: &'a [Tab<'a>],
    pub active: usize,
    pub hover: Hit,
    pub open_menu: Option<TopMenu>,
    pub status: &'a str,
    pub status_is_error: bool,
    pub detail: &'a str,
    pub language_label: &'a str,
    pub can_format: bool,
    pub parse_state: ParseState<'a>,
    pub update_label: Option<&'a str>,
    pub banner: Banner<'a>,
    pub panel_height: i32,
    pub results_height: i32,
}

pub struct Tab<'a> {
    pub label: &'a str,
    pub dirty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Hit {
    #[default]
    None,
    Menu(TopMenu),
    ParseBadge,
    FormatBtn,
    LanguageBtn,
    Update,
    New,
    Tab(usize),
    Close(usize),
    TabsOverflow,
    CancelOp,
    ViewPrev,
    ViewNext,
    ViewJump,
    ViewPretty,
    ViewWrap,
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
            semibold: font(12, FW_SEMIBOLD as i32),
            small: font(12, FW_NORMAL as i32),
        }
    }

    pub fn scale(&self, value: i32) -> i32 {
        scale_dpi(value, self.dpi)
    }

    pub fn menu_bar_height(&self) -> i32 {
        self.scale(32)
    }

    pub fn top(&self) -> i32 {
        self.scale(66)
    }

    pub fn banner_height(&self) -> i32 {
        self.scale(34)
    }

    pub fn bottom(&self) -> i32 {
        self.scale(26)
    }

    fn menu_rects(&self) -> [(TopMenu, RECT); 7] {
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

    fn right_controls(
        &self,
        width: i32,
        can_format: bool,
        has_parse: bool,
        has_update: bool,
    ) -> (Option<RECT>, Option<RECT>, Option<RECT>, Option<RECT>) {
        let s = |v| self.scale(v);
        let min_left = self.menu_right_edge();
        let top = s(4);
        let bottom = s(28);
        let mut right = width - s(10);

        let lang_w = s(96);
        let lang = if right - lang_w >= min_left {
            let r = RECT {
                left: right - lang_w,
                top,
                right,
                bottom,
            };
            right = r.left - s(6);
            Some(r)
        } else {
            None
        };

        let fmt_w = s(64);
        let fmt = if can_format && right - fmt_w >= min_left {
            let r = RECT {
                left: right - fmt_w,
                top,
                right,
                bottom,
            };
            right = r.left - s(6);
            Some(r)
        } else {
            None
        };

        let parse_w = s(134);
        let parse = if has_parse && right - parse_w >= min_left {
            let r = RECT {
                left: right - parse_w,
                top,
                right,
                bottom,
            };
            right = r.left - s(6);
            Some(r)
        } else {
            None
        };

        let upd_w = s(98);
        let upd = if has_update && right - upd_w >= min_left {
            let r = RECT {
                left: right - upd_w,
                top,
                right,
                bottom,
            };
            Some(r)
        } else {
            None
        };

        (upd, parse, fmt, lang)
    }

    pub fn language_anchor(&self, width: i32) -> POINT {
        let (_, _, _, lang) = self.right_controls(width, false, false, false);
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

    // Keep a contiguous window of tabs visible, leaving room for the inline `+` button.
    fn visible_tabs(&self, width: i32, count: usize, active: usize) -> (usize, usize, i32, bool) {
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
        let start = active
            .min(count.saturating_sub(1))
            .saturating_add(1)
            .saturating_sub(shown)
            .min(count.saturating_sub(shown));
        let tab_width = if shown == 0 {
            0
        } else {
            (available / shown as i32).min(self.scale(206))
        };
        (start, shown, tab_width, overflow)
    }

    fn tab_rect(&self, index: usize, start: usize, tab_width: i32) -> RECT {
        let x = self.scale(8) + (index - start) as i32 * tab_width;
        RECT {
            left: x,
            top: self.menu_bar_height(),
            right: x + tab_width,
            bottom: self.top(),
        }
    }

    fn new_tab_rect(&self, shown: usize, tab_width: i32) -> RECT {
        let x = self.scale(8) + shown as i32 * tab_width + self.scale(5);
        RECT {
            left: x,
            top: self.menu_bar_height() + self.scale(5),
            right: x + self.scale(26),
            bottom: self.top() - self.scale(5),
        }
    }

    fn overflow_rect(&self, width: i32) -> RECT {
        RECT {
            left: (width - self.scale(48)).max(0),
            top: self.menu_bar_height() + self.scale(5),
            right: (width - self.scale(10)).max(0),
            bottom: self.top() - self.scale(5),
        }
    }

    fn banner_cancel_rect(&self, width: i32) -> RECT {
        let s = |v| self.scale(v);
        RECT {
            left: (width - s(82)).max(s(12)),
            top: self.top() + s(5),
            right: (width - s(12)).max(s(12)),
            bottom: self.top() + self.banner_height() - s(5),
        }
    }

    fn large_file_buttons(
        &self,
        width: i32,
        can_pretty: bool,
    ) -> (RECT, RECT, RECT, Option<RECT>, RECT) {
        let s = |v| self.scale(v);
        let top = self.top() + s(5);
        let bottom = self.top() + self.banner_height() - s(5);
        let mut right = width - s(12);

        let wrap = RECT {
            left: (right - s(54)).max(0),
            top,
            right,
            bottom,
        };
        right = wrap.left - s(6);

        let pretty = if can_pretty {
            let r = RECT {
                left: (right - s(60)).max(0),
                top,
                right,
                bottom,
            };
            right = r.left - s(6);
            Some(r)
        } else {
            None
        };

        let jump = RECT {
            left: (right - s(64)).max(0),
            top,
            right,
            bottom,
        };
        right = jump.left - s(6);

        let next = RECT {
            left: (right - s(64)).max(0),
            top,
            right,
            bottom,
        };
        right = next.left - s(6);

        let prev = RECT {
            left: (right - s(64)).max(0),
            top,
            right,
            bottom,
        };
        (prev, next, jump, pretty, wrap)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn hit(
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
        fn contains(r: &RECT, x: i32, y: i32) -> bool {
            x >= r.left && x < r.right && y >= r.top && y < r.bottom
        }
        if y < self.menu_bar_height() {
            for (menu, rect) in self.menu_rects() {
                if contains(&rect, x, y) {
                    return Hit::Menu(menu);
                }
            }
            let (upd, parse, fmt, lang) =
                self.right_controls(width, can_format, has_parse, has_update);
            if lang.is_some_and(|r| contains(&r, x, y)) {
                return Hit::LanguageBtn;
            }
            if fmt.is_some_and(|r| contains(&r, x, y)) {
                return Hit::FormatBtn;
            }
            if parse.is_some_and(|r| contains(&r, x, y)) {
                return Hit::ParseBadge;
            }
            if upd.is_some_and(|r| contains(&r, x, y)) {
                return Hit::Update;
            }
            return Hit::None;
        }
        if y < self.top() {
            let (start, shown, tab_width, overflow) = self.visible_tabs(width, tab_count, active);
            if overflow && contains(&self.overflow_rect(width), x, y) {
                return Hit::TabsOverflow;
            }
            if contains(&self.new_tab_rect(shown, tab_width), x, y) {
                return Hit::New;
            }
            for i in start..start + shown {
                let r = self.tab_rect(i, start, tab_width);
                if contains(&r, x, y) {
                    if x >= r.right - self.scale(30) {
                        return Hit::Close(i);
                    }
                    return Hit::Tab(i);
                }
            }
            return Hit::None;
        }
        let banner_h = match banner {
            Banner::None => 0,
            Banner::Progress { .. } | Banner::LargeFile { .. } => self.banner_height(),
        };
        if banner_h > 0 && y < self.top() + banner_h {
            match banner {
                Banner::Progress { .. } => {
                    if contains(&self.banner_cancel_rect(width), x, y) {
                        return Hit::CancelOp;
                    }
                }
                Banner::LargeFile {
                    can_prev,
                    can_next,
                    can_pretty,
                    ..
                } => {
                    let (prev, next, jump, pretty, wrap) =
                        self.large_file_buttons(width, *can_pretty);
                    if *can_prev && contains(&prev, x, y) {
                        return Hit::ViewPrev;
                    }
                    if *can_next && contains(&next, x, y) {
                        return Hit::ViewNext;
                    }
                    if contains(&jump, x, y) {
                        return Hit::ViewJump;
                    }
                    if pretty.is_some_and(|r| contains(&r, x, y)) {
                        return Hit::ViewPretty;
                    }
                    if contains(&wrap, x, y) {
                        return Hit::ViewWrap;
                    }
                }
                Banner::None => {}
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
                let banner_h = match view.banner {
                    Banner::None => 0,
                    Banner::Progress { .. } | Banner::LargeFile { .. } => self.banner_height(),
                };
                let upper = self
                    .top()
                    .saturating_add(banner_h)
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
                if view.results_height > 0 {
                    let res_top = (height - bottom - view.results_height).max(upper);
                    let hdr_h = self.scale(28);
                    fill(
                        dc,
                        RECT {
                            left: 0,
                            top: res_top,
                            right: width,
                            bottom: (res_top + hdr_h).min(height - bottom),
                        },
                        PAPER,
                    );
                    fill(
                        dc,
                        RECT {
                            left: 0,
                            top: res_top,
                            right: width,
                            bottom: (res_top + self.scale(1)).min(height - bottom),
                        },
                        LINE,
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
            // Top bar + tab strip surface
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
            // Subtle divider between top menu bar and tab strip
            fill(
                dc,
                RECT {
                    left: 0,
                    top: self.menu_bar_height() - s(1),
                    right: width,
                    bottom: self.menu_bar_height().min(upper),
                },
                LINE,
            );
            // Banner / Panel background below tab strip
            let banner_h = match view.banner {
                Banner::None => 0,
                Banner::Progress { .. } | Banner::LargeFile { .. } => self.banner_height(),
            };
            let banner_bottom = (self.top() + banner_h).min(upper);
            if banner_h > 0 {
                fill(
                    dc,
                    RECT {
                        left: 0,
                        top: self.top(),
                        right: width,
                        bottom: banner_bottom,
                    },
                    BANNER_BG,
                );
                fill(
                    dc,
                    RECT {
                        left: 0,
                        top: (banner_bottom - s(1)).max(self.top()),
                        right: width,
                        bottom: banner_bottom,
                    },
                    LINE,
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
                    PAPER,
                );
                fill(
                    dc,
                    RECT {
                        left: 0,
                        top: (upper - s(1)).max(banner_bottom),
                        right: width,
                        bottom: upper,
                    },
                    LINE,
                );
            }
            // Banner content (Progress + Cancel, or Large-File Viewer bar)
            if banner_h > 0 {
                if !self.small.is_null() {
                    SelectObject(dc, self.small as _);
                }
                match view.banner {
                    Banner::Progress { label, fraction } => {
                        let cancel = self.banner_cancel_rect(width);
                        let bar_w = s(150);
                        let bar_right = (cancel.left - s(12)).max(s(14));
                        let bar_left = (bar_right - bar_w).max(s(14));
                        let text_right = (bar_left - s(12)).max(s(14));
                        text(
                            dc,
                            label,
                            RECT {
                                left: s(14),
                                top: self.top(),
                                right: text_right,
                                bottom: banner_bottom - s(1),
                            },
                            INK,
                            DT_LEFT,
                        );
                        if bar_right > bar_left + s(20) {
                            let track = RECT {
                                left: bar_left,
                                top: self.top() + s(13),
                                right: bar_right,
                                bottom: self.top() + s(21),
                            };
                            round_rect(dc, track, s(4), PROGRESS_TRACK, None);
                            let pct = fraction.unwrap_or(0.35).clamp(0.05, 1.0);
                            let fill_w = ((track.right - track.left) as f64 * pct).round() as i32;
                            if fill_w > 2 {
                                round_rect(
                                    dc,
                                    RECT {
                                        left: track.left,
                                        top: track.top,
                                        right: (track.left + fill_w).min(track.right),
                                        bottom: track.bottom,
                                    },
                                    s(4),
                                    PROGRESS_FILL,
                                    None,
                                );
                            }
                        }
                        let bg = if view.hover == Hit::CancelOp {
                            ERR_HOVER
                        } else {
                            ERR_BG
                        };
                        round_rect(dc, cancel, s(5), bg, Some(ERR_BORDER));
                        if !self.semibold.is_null() {
                            SelectObject(dc, self.semibold as _);
                        }
                        text(dc, "Cancel", cancel, ERR_INK, DT_CENTER);
                    }
                    Banner::LargeFile {
                        label,
                        can_prev,
                        can_next,
                        can_pretty,
                        pretty,
                        wrap,
                    } => {
                        let (prev_r, next_r, jump_r, pretty_r, wrap_r) =
                            self.large_file_buttons(width, can_pretty);
                        text(
                            dc,
                            label,
                            RECT {
                                left: s(14),
                                top: self.top(),
                                right: (prev_r.left - s(10)).max(s(14)),
                                bottom: banner_bottom - s(1),
                            },
                            MUTED,
                            DT_LEFT,
                        );
                        let draw_btn =
                            |r: RECT, lbl: &str, enabled: bool, active: bool, hovered: bool| {
                                let (bg, border, ink) = if active {
                                    (
                                        if hovered { FORMAT_HOVER } else { FORMAT_BG },
                                        Some(GREEN_BORDER),
                                        GREEN,
                                    )
                                } else if !enabled {
                                    (BANNER_BG, Some(LINE), rgb(172, 176, 169))
                                } else {
                                    (if hovered { PILL_HOVER } else { PILL_BG }, Some(LINE), INK)
                                };
                                round_rect(dc, r, s(5), bg, border);
                                text(dc, lbl, r, ink, DT_CENTER);
                            };
                        draw_btn(
                            prev_r,
                            "◀ Prev",
                            can_prev,
                            false,
                            view.hover == Hit::ViewPrev,
                        );
                        draw_btn(
                            next_r,
                            "Next ▶",
                            can_next,
                            false,
                            view.hover == Hit::ViewNext,
                        );
                        draw_btn(jump_r, "Jump…", true, false, view.hover == Hit::ViewJump);
                        if let Some(r) = pretty_r {
                            draw_btn(r, "Pretty", true, pretty, view.hover == Hit::ViewPretty);
                        }
                        draw_btn(wrap_r, "Wrap", true, wrap, view.hover == Hit::ViewWrap);
                    }
                    Banner::None => {}
                }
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

            let old = if !self.regular.is_null() {
                SelectObject(dc, self.regular as _)
            } else {
                null_mut()
            };
            SetBkMode(dc, TRANSPARENT as i32);

            // Row 1 (left): Top Menu Bar
            for (menu, rect) in self.menu_rects() {
                let active = view.open_menu == Some(menu) || view.hover == Hit::Menu(menu);
                if active {
                    round_rect(dc, rect, s(5), MENU_HOVER, None);
                }
                text(dc, menu.label(), rect, INK, DT_CENTER);
            }

            // Row 1 (right): Update, Parse Status, Format button, Language selector
            let has_parse = !matches!(view.parse_state, ParseState::None);
            let (upd, parse, fmt, lang) = self.right_controls(
                width,
                view.can_format,
                has_parse,
                view.update_label.is_some(),
            );
            if !self.small.is_null() {
                SelectObject(dc, self.small as _);
            }
            if let (Some(rect), Some(label)) = (upd, view.update_label) {
                let bg = if view.hover == Hit::Update {
                    UPDATE_HOVER
                } else {
                    UPDATE_BG
                };
                round_rect(dc, rect, s(5), bg, Some(UPDATE_BORDER));
                text(dc, label, rect, GREEN, DT_CENTER);
            }
            if let Some(rect) = parse {
                match view.parse_state {
                    ParseState::Valid(msg) => {
                        round_rect(dc, rect, s(5), OK_BG, Some(OK_BORDER));
                        text(dc, msg, inset_h(rect, s(6)), OK_INK, DT_CENTER);
                    }
                    ParseState::Error(msg) => {
                        let bg = if view.hover == Hit::ParseBadge {
                            ERR_HOVER
                        } else {
                            ERR_BG
                        };
                        round_rect(dc, rect, s(5), bg, Some(ERR_BORDER));
                        if !self.semibold.is_null() {
                            SelectObject(dc, self.semibold as _);
                        }
                        text(dc, msg, inset_h(rect, s(6)), ERR_INK, DT_CENTER);
                        if !self.small.is_null() {
                            SelectObject(dc, self.small as _);
                        }
                    }
                    ParseState::None => {}
                }
            }
            if let Some(rect) = fmt {
                let bg = if view.hover == Hit::FormatBtn {
                    FORMAT_HOVER
                } else {
                    FORMAT_BG
                };
                round_rect(dc, rect, s(5), bg, Some(GREEN_BORDER));
                if !self.semibold.is_null() {
                    SelectObject(dc, self.semibold as _);
                }
                text(dc, "Format", rect, GREEN, DT_CENTER);
                if !self.small.is_null() {
                    SelectObject(dc, self.small as _);
                }
            }
            if let Some(rect) = lang {
                let bg = if view.hover == Hit::LanguageBtn {
                    PILL_HOVER
                } else {
                    PILL_BG
                };
                round_rect(dc, rect, s(5), bg, Some(LINE));
                let label = format!("{} ▾", view.language_label);
                text(dc, &label, inset_h(rect, s(6)), INK, DT_CENTER);
            }

            // Row 2: Tab Strip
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
                    left: r.left + s(11),
                    top: r.top + s(1),
                    right: (r.right - s(30)).max(r.left + s(11)),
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
                    left: r.right - s(24),
                    top: r.top + s(7),
                    right: r.right - s(5),
                    bottom: r.bottom - s(7),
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
                            top: r.top + s(8),
                            right: r.right,
                            bottom: r.bottom - s(8),
                        },
                        LINE,
                    );
                }
            }

            // Inline `+` new-tab button right after the last visible tab
            let plus = self.new_tab_rect(shown, tab_width);
            if view.hover == Hit::New {
                round_rect(dc, plus, s(5), MENU_HOVER, None);
            }
            text(
                dc,
                "+",
                plus,
                if view.hover == Hit::New { INK } else { MUTED },
                DT_CENTER,
            );

            if overflow {
                let ov = self.overflow_rect(width);
                let bg = if view.hover == Hit::TabsOverflow {
                    PILL_HOVER
                } else {
                    PILL_BG
                };
                round_rect(dc, ov, s(5), bg, Some(LINE));
                if !self.small.is_null() {
                    SelectObject(dc, self.small as _);
                }
                let hidden = view.tabs.len().saturating_sub(shown);
                let badge = format!("+{hidden}");
                text(dc, &badge, ov, MUTED, DT_CENTER);
            }

            // Banner content (Progress + Cancel, or Large-File Viewer bar)
            if banner_h > 0 {
                if !self.small.is_null() {
                    SelectObject(dc, self.small as _);
                }
                match view.banner {
                    Banner::Progress { label, fraction } => {
                        let cancel = self.banner_cancel_rect(width);
                        let bar_w = s(150);
                        let bar_right = (cancel.left - s(12)).max(s(14));
                        let bar_left = (bar_right - bar_w).max(s(14));
                        let text_right = (bar_left - s(12)).max(s(14));
                        text(
                            dc,
                            label,
                            RECT {
                                left: s(14),
                                top: self.top(),
                                right: text_right,
                                bottom: banner_bottom - s(1),
                            },
                            INK,
                            DT_LEFT,
                        );
                        if bar_right > bar_left + s(20) {
                            let track = RECT {
                                left: bar_left,
                                top: self.top() + s(13),
                                right: bar_right,
                                bottom: self.top() + s(21),
                            };
                            round_rect(dc, track, s(4), PROGRESS_TRACK, None);
                            let pct = fraction.unwrap_or(0.35).clamp(0.05, 1.0);
                            let fill_w = ((track.right - track.left) as f64 * pct).round() as i32;
                            if fill_w > 2 {
                                round_rect(
                                    dc,
                                    RECT {
                                        left: track.left,
                                        top: track.top,
                                        right: (track.left + fill_w).min(track.right),
                                        bottom: track.bottom,
                                    },
                                    s(4),
                                    PROGRESS_FILL,
                                    None,
                                );
                            }
                        }
                        let bg = if view.hover == Hit::CancelOp {
                            ERR_HOVER
                        } else {
                            ERR_BG
                        };
                        round_rect(dc, cancel, s(5), bg, Some(ERR_BORDER));
                        if !self.semibold.is_null() {
                            SelectObject(dc, self.semibold as _);
                        }
                        text(dc, "Cancel", cancel, ERR_INK, DT_CENTER);
                    }
                    Banner::LargeFile {
                        label,
                        can_prev,
                        can_next,
                        can_pretty,
                        pretty,
                        wrap,
                    } => {
                        let (prev_r, next_r, jump_r, pretty_r, wrap_r) =
                            self.large_file_buttons(width, can_pretty);
                        text(
                            dc,
                            label,
                            RECT {
                                left: s(14),
                                top: self.top(),
                                right: (prev_r.left - s(10)).max(s(14)),
                                bottom: banner_bottom - s(1),
                            },
                            MUTED,
                            DT_LEFT,
                        );
                        let draw_btn =
                            |r: RECT, lbl: &str, enabled: bool, active: bool, hovered: bool| {
                                let (bg, border, ink) = if active {
                                    (
                                        if hovered { FORMAT_HOVER } else { FORMAT_BG },
                                        Some(GREEN_BORDER),
                                        GREEN,
                                    )
                                } else if !enabled {
                                    (BANNER_BG, Some(LINE), rgb(172, 176, 169))
                                } else {
                                    (if hovered { PILL_HOVER } else { PILL_BG }, Some(LINE), INK)
                                };
                                round_rect(dc, r, s(5), bg, border);
                                text(dc, lbl, r, ink, DT_CENTER);
                            };
                        draw_btn(
                            prev_r,
                            "◀ Prev",
                            can_prev,
                            false,
                            view.hover == Hit::ViewPrev,
                        );
                        draw_btn(
                            next_r,
                            "Next ▶",
                            can_next,
                            false,
                            view.hover == Hit::ViewNext,
                        );
                        draw_btn(jump_r, "Jump…", true, false, view.hover == Hit::ViewJump);
                        if let Some(r) = pretty_r {
                            draw_btn(r, "Pretty", true, pretty, view.hover == Hit::ViewPretty);
                        }
                        draw_btn(wrap_r, "Wrap", true, wrap, view.hover == Hit::ViewWrap);
                    }
                    Banner::None => {}
                }
            }

            // Status bar
            if !self.small.is_null() {
                SelectObject(dc, self.small as _);
            }
            let detail_measured = measure_text_width(dc, view.detail) + s(20);
            let detail_width = detail_measured.min((width * 62) / 100).max(s(160));
            text(
                dc,
                view.status,
                RECT {
                    left: s(14),
                    top: status_top + s(1),
                    right: (width - detail_width - s(12)).max(s(14)),
                    bottom: height,
                },
                if view.status_is_error { ERR_INK } else { MUTED },
                DT_LEFT,
            );
            text(
                dc,
                view.detail,
                RECT {
                    left: (width - detail_width).max(s(14)),
                    top: status_top + s(1),
                    right: (width - s(14)).max(s(14)),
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
            for font in [self.regular, self.semibold, self.small] {
                if !font.is_null() {
                    DeleteObject(font as _);
                }
            }
        }
    }
}

fn inset_h(mut r: RECT, x: i32) -> RECT {
    r.left += x;
    r.right = (r.right - x).max(r.left);
    r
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

fn measure_text_width(dc: HDC, value: &str) -> i32 {
    if value.is_empty() {
        return 0;
    }
    let wide: Vec<u16> = value.encode_utf16().collect();
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        DrawTextW(
            dc,
            wide.as_ptr(),
            wide.len() as i32,
            &mut rect,
            DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX,
        );
    }
    rect.right - rect.left
}

fn text(dc: HDC, value: &str, mut rect: RECT, color: u32, align: u32) {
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
    fn hit_testing_covers_top_menu_controls_and_tabs() {
        let chrome = Chrome::new(96);
        assert_eq!(
            chrome.hit(900, 20, 16, 2, 0, true, true, false, &Banner::None),
            Hit::Menu(TopMenu::File)
        );
        assert_eq!(
            chrome.hit(900, 850, 16, 2, 0, true, true, false, &Banner::None),
            Hit::LanguageBtn
        );
        assert_eq!(
            chrome.hit(900, 760, 16, 2, 0, true, true, false, &Banner::None),
            Hit::FormatBtn
        );
        assert_eq!(
            chrome.hit(900, 660, 16, 2, 0, true, true, false, &Banner::None),
            Hit::ParseBadge
        );
        assert_eq!(
            chrome.hit(900, 40, 48, 2, 0, true, true, false, &Banner::None),
            Hit::Tab(0)
        );
        assert_eq!(
            chrome.hit(900, 430, 48, 2, 0, true, true, false, &Banner::None),
            Hit::New
        );
    }

    #[test]
    fn hit_testing_tracks_visible_tab_window_and_overflow() {
        let chrome = Chrome::new(96);
        assert_eq!(
            chrome.hit(400, 30, 48, 10, 7, false, false, false, &Banner::None),
            Hit::Tab(6)
        );
        assert_eq!(
            chrome.hit(400, 370, 48, 10, 7, false, false, false, &Banner::None),
            Hit::TabsOverflow
        );
        assert_eq!(
            chrome.hit(400, 30, 67, 10, 7, false, false, false, &Banner::None),
            Hit::None
        );
    }

    #[test]
    fn controls_and_tab_hits_scale_with_dpi() {
        let chrome = Chrome::new(192);
        assert_eq!(chrome.top(), 132);
        assert_eq!(
            chrome.hit(1200, 40, 32, 2, 0, true, false, false, &Banner::None),
            Hit::Menu(TopMenu::File)
        );
        assert_eq!(
            chrome.hit(1200, 1080, 32, 2, 0, true, false, false, &Banner::None),
            Hit::LanguageBtn
        );
    }

    #[test]
    fn banner_cancel_and_large_file_controls_are_hit_tested() {
        let chrome = Chrome::new(96);
        let prog = Banner::Progress {
            label: "Opening...",
            fraction: Some(0.5),
        };
        assert_eq!(
            chrome.hit(900, 860, 82, 1, 0, false, false, false, &prog),
            Hit::CancelOp
        );
        let lf = Banner::LargeFile {
            label: "Large file",
            can_prev: true,
            can_next: true,
            can_pretty: true,
            pretty: true,
            wrap: true,
        };
        assert_eq!(
            chrome.hit(900, 865, 82, 1, 0, false, false, false, &lf),
            Hit::ViewWrap
        );
        assert_eq!(
            chrome.hit(900, 800, 82, 1, 0, false, false, false, &lf),
            Hit::ViewPretty
        );
        assert_eq!(
            chrome.hit(900, 735, 82, 1, 0, false, false, false, &lf),
            Hit::ViewJump
        );
        assert_eq!(
            chrome.hit(900, 665, 82, 1, 0, false, false, false, &lf),
            Hit::ViewNext
        );
        assert_eq!(
            chrome.hit(900, 595, 82, 1, 0, false, false, false, &lf),
            Hit::ViewPrev
        );
    }
}
