use crate::document::Language;
use std::{
    cell::Cell,
    mem::{size_of, zeroed},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::{
        BeginPaint, BitBlt, CLEARTYPE_QUALITY, COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HOTLIGHT,
        COLOR_WINDOW, COLOR_WINDOWTEXT, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
        DC_BRUSH, DC_PEN, DEFAULT_CHARSET, DT_CALCRECT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT,
        DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW,
        EndPaint, FW_NORMAL, FW_SEMIBOLD, FillRect, GetDC, GetStockObject, GetSysColor, HDC, HFONT,
        NULL_PEN, PAINTSTRUCT, ReleaseDC, RoundRect, SRCCOPY, SelectObject, SetBkMode,
        SetDCBrushColor, SetDCPenColor, SetTextColor, TRANSPARENT,
    },
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        WindowsAndMessaging::{GetClientRect, SPI_GETHIGHCONTRAST, SystemParametersInfoW},
    },
};

pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
}

pub const PAPER: u32 = rgb(250, 249, 245);
pub const BAR: u32 = rgb(242, 241, 235);
pub const INK: u32 = rgb(43, 49, 44);
pub const MUTED: u32 = rgb(107, 114, 105);

thread_local! {
    /// The palette that replaces both themes while Windows is in high contrast.
    static CONTRAST: Cell<Option<Palette>> = const { Cell::new(None) };
}

pub fn contrast() -> Option<Palette> {
    CONTRAST.get()
}

/// Returns whether the colours changed.
pub fn set_contrast(palette: Option<Palette>) -> bool {
    CONTRAST.replace(palette) != palette
}

/// What Windows asks for now: its own colours in high contrast, nothing otherwise.
#[cfg_attr(test, allow(dead_code))]
pub fn system_contrast() -> Option<Palette> {
    let mut info: HIGHCONTRASTW = unsafe { zeroed() };
    info.cbSize = size_of::<HIGHCONTRASTW>() as u32;
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            info.cbSize,
            &mut info as *mut _ as _,
            0,
        )
    };
    (read != 0 && info.dwFlags & HCF_HIGHCONTRASTON != 0)
        .then(|| Palette::high_contrast(|index| unsafe { GetSysColor(index) }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub paper: u32,
    pub bar: u32,
    pub gutter_bg: u32,
    pub ink: u32,
    pub muted: u32,
    pub disabled_ink: u32,
    pub line: u32,
    pub green: u32,
    pub green_border: u32,
    pub format_bg: u32,
    pub format_hover: u32,
    pub pill_bg: u32,
    pub pill_hover: u32,
    pub menu_hover: u32,
    pub tab_hover: u32,
    pub close_hover: u32,
    pub ok_bg: u32,
    pub ok_border: u32,
    pub ok_ink: u32,
    pub err_bg: u32,
    pub err_hover: u32,
    pub err_border: u32,
    pub err_ink: u32,
    pub update_bg: u32,
    pub update_hover: u32,
    pub update_border: u32,
    pub banner_bg: u32,
    pub progress_track: u32,
    pub progress_fill: u32,
    pub input_bg: u32,
}

impl Palette {
    pub const LIGHT: Self = Self {
        paper: PAPER,
        bar: BAR,
        gutter_bg: rgb(245, 244, 239),
        ink: INK,
        muted: MUTED,
        disabled_ink: rgb(172, 176, 169),
        line: rgb(220, 221, 212),
        green: rgb(58, 97, 74),
        green_border: rgb(186, 207, 189),
        format_bg: rgb(228, 238, 226),
        format_hover: rgb(213, 229, 211),
        pill_bg: rgb(233, 232, 225),
        pill_hover: rgb(222, 221, 213),
        menu_hover: rgb(228, 227, 219),
        tab_hover: rgb(234, 233, 226),
        close_hover: rgb(221, 220, 212),
        ok_bg: rgb(228, 240, 230),
        ok_border: rgb(183, 212, 189),
        ok_ink: rgb(44, 102, 65),
        err_bg: rgb(252, 232, 230),
        err_hover: rgb(248, 217, 214),
        err_border: rgb(232, 174, 168),
        err_ink: rgb(168, 46, 39),
        update_bg: rgb(221, 236, 224),
        update_hover: rgb(206, 226, 210),
        update_border: rgb(174, 202, 181),
        banner_bg: rgb(246, 245, 239),
        progress_track: rgb(228, 228, 220),
        progress_fill: rgb(86, 134, 103),
        input_bg: rgb(255, 255, 253),
    };

    pub const DARK: Self = Self {
        paper: rgb(26, 29, 27),
        bar: rgb(34, 38, 35),
        gutter_bg: rgb(30, 34, 31),
        ink: rgb(228, 232, 226),
        muted: rgb(146, 155, 147),
        disabled_ink: rgb(92, 98, 93),
        line: rgb(52, 58, 53),
        green: rgb(118, 192, 144),
        green_border: rgb(62, 106, 77),
        format_bg: rgb(38, 60, 46),
        format_hover: rgb(48, 76, 58),
        pill_bg: rgb(44, 49, 45),
        pill_hover: rgb(56, 62, 57),
        menu_hover: rgb(48, 54, 49),
        tab_hover: rgb(42, 47, 43),
        close_hover: rgb(60, 66, 61),
        ok_bg: rgb(36, 58, 43),
        ok_border: rgb(60, 102, 74),
        ok_ink: rgb(124, 204, 150),
        err_bg: rgb(68, 36, 35),
        err_hover: rgb(84, 44, 43),
        err_border: rgb(128, 66, 64),
        err_ink: rgb(244, 148, 142),
        update_bg: rgb(36, 60, 45),
        update_hover: rgb(46, 74, 56),
        update_border: rgb(64, 108, 78),
        banner_bg: rgb(31, 35, 32),
        progress_track: rgb(48, 54, 50),
        progress_fill: rgb(108, 178, 132),
        input_bg: rgb(36, 40, 37),
    };

    pub fn for_theme(dark: bool) -> Self {
        contrast().unwrap_or(if dark { Self::DARK } else { Self::LIGHT })
    }

    /// Text and lines in the window text colour on the plain window colour, the one pairing that
    /// every contrast theme keeps readable.
    pub fn high_contrast(system: impl Fn(i32) -> u32) -> Self {
        let paper = system(COLOR_WINDOW);
        let ink = system(COLOR_WINDOWTEXT);
        let accent = system(COLOR_HOTLIGHT);
        let gray = system(COLOR_GRAYTEXT);
        Self {
            paper,
            bar: paper,
            gutter_bg: paper,
            ink,
            muted: ink,
            disabled_ink: gray,
            line: ink,
            green: accent,
            green_border: accent,
            format_bg: paper,
            format_hover: paper,
            pill_bg: paper,
            pill_hover: paper,
            menu_hover: paper,
            tab_hover: paper,
            close_hover: paper,
            ok_bg: paper,
            ok_border: ink,
            ok_ink: ink,
            err_bg: paper,
            err_hover: paper,
            err_border: ink,
            err_ink: ink,
            update_bg: paper,
            update_hover: paper,
            update_border: ink,
            banner_bg: paper,
            progress_track: gray,
            progress_fill: system(COLOR_HIGHLIGHT),
            input_bg: paper,
        }
    }

    /// Whether light text belongs on this palette's background.
    pub fn is_dark(&self) -> bool {
        let [r, g, b, _] = self.paper.to_le_bytes().map(u32::from);
        r * 299 + g * 587 + b * 114 < 128_000
    }
}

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
    Conflict {
        label: &'a str,
    },
    #[allow(dead_code)]
    ExternalChanged {
        message: &'a str,
        can_keep: bool,
    },
    #[allow(dead_code)]
    RecoveryFailed {
        message: &'a str,
        can_open: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusSegments<'a> {
    pub encoding: &'a str,
    pub eol: &'a str,
    pub zoom: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChromeOptions<'a> {
    pub show_language: bool,
    pub status_segments: Option<StatusSegments<'a>>,
}

impl Default for ChromeOptions<'_> {
    fn default() -> Self {
        Self {
            show_language: true,
            status_segments: None,
        }
    }
}

pub struct HitInput<'a> {
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
    pub tab_count: usize,
    pub active: usize,
    pub first_tab: usize,
    pub can_format: bool,
    pub has_parse: bool,
    pub has_update: bool,
    pub show_language: bool,
    pub banner: &'a Banner<'a>,
    pub status: &'a str,
    pub status_is_error: bool,
    pub status_segments: Option<StatusSegments<'a>>,
}

pub struct Gutter<'a> {
    pub width: i32,
    pub top: i32,
    pub height: i32,
    pub lines: &'a [crate::editor::GutterLine],
    pub line_height: i32,
}

pub struct View<'a> {
    pub tabs: &'a [Tab<'a>],
    pub active: usize,
    pub first_tab: usize,
    pub hover: Hit,
    /// The banner button that has the keyboard.
    pub focus: Option<Hit>,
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
    pub dark: bool,
    pub gutter: Option<Gutter<'a>>,
    /// Divider between the editor and the Markdown preview: (x, top, height).
    pub divider: Option<(i32, i32, i32)>,
}

pub struct Tab<'a> {
    pub label: &'a str,
    pub dirty: bool,
    pub language: Language,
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
    ConflictReload,
    ConflictSaveCopy,
    ConflictKeep,
    ExternalReload,
    ExternalKeep,
    RecoveryDismiss,
    RecoveryDiscard,
    RecoveryOpen,
    StatusInfo,
    StatusEncoding,
    StatusEol,
    StatusZoom,
    PreviewDivider,
}

pub struct Chrome {
    dpi: u32,
    regular: HFONT,
    semibold: HFONT,
    small: HFONT,
    badge: HFONT,
    mono: HFONT,
    distraction_free: bool,
}

impl Chrome {
    pub fn new(dpi: u32) -> Self {
        let dpi = dpi.max(1);
        let font = |face_name: &str, size: i32, weight: i32| {
            let height = -scale_dpi(size, dpi);
            let face: Vec<u16> = face_name.encode_utf16().chain(Some(0)).collect();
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
            regular: font("Segoe UI", 13, FW_NORMAL as i32),
            semibold: font("Segoe UI", 12, FW_SEMIBOLD as i32),
            small: font("Segoe UI", 12, FW_NORMAL as i32),
            badge: font("Segoe UI", 9, FW_SEMIBOLD as i32),
            mono: font("Consolas", 13, FW_NORMAL as i32),
            distraction_free: false,
        }
    }

    pub fn set_distraction_free(&mut self, enabled: bool) {
        self.distraction_free = enabled;
    }

    pub fn is_distraction_free(&self) -> bool {
        self.distraction_free
    }

    pub fn gutter_width(&self, total_lines: i32) -> i32 {
        let digits = total_lines.max(1).to_string().len().max(3) as i32;
        self.scale(18 + digits * 9)
    }

    pub const fn dpi(&self) -> u32 {
        self.dpi
    }

    pub fn scale(&self, value: i32) -> i32 {
        scale_dpi(value, self.dpi)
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

    fn banner_h(&self, banner: &Banner<'_>) -> i32 {
        match banner {
            Banner::None => 0,
            Banner::Progress { .. }
            | Banner::LargeFile { .. }
            | Banner::Conflict { .. }
            | Banner::ExternalChanged { .. }
            | Banner::RecoveryFailed { .. } => self.banner_height(),
        }
    }

    fn right_controls(
        &self,
        width: i32,
        can_format: bool,
        has_parse: bool,
        has_update: bool,
        show_language: bool,
    ) -> (Option<RECT>, Option<RECT>, Option<RECT>, Option<RECT>) {
        let s = |v| self.scale(v);
        let min_left = self.menu_right_edge();
        let top = s(4);
        let bottom = s(28);
        let mut right = width - s(10);

        let lang_w = s(96);
        let lang = if show_language && right - lang_w >= min_left {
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
    fn visible_tabs(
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

    fn banner_button_right(&self, right: &mut i32, width: i32, top: i32, bottom: i32) -> RECT {
        let r = (*right).max(0);
        let l = (r - width).max(0);
        *right = (l - self.scale(6)).max(0);
        RECT {
            left: l,
            top,
            right: r,
            bottom,
        }
    }

    fn conflict_buttons(&self, width: i32) -> (RECT, RECT, RECT) {
        let s = |v| self.scale(v);
        let top = self.top() + s(5);
        let bottom = self.top() + self.banner_height() - s(5);
        let mut right = (width - s(12)).max(0);

        let keep = self.banner_button_right(&mut right, s(92), top, bottom);
        let save_copy = self.banner_button_right(&mut right, s(92), top, bottom);
        let reload = self.banner_button_right(&mut right, s(116), top, bottom);
        (reload, save_copy, keep)
    }

    /// There is nothing to keep while the tab has no text.
    fn external_changed_buttons(&self, width: i32, can_keep: bool) -> (RECT, Option<RECT>) {
        let s = |v| self.scale(v);
        let top = self.top() + s(5);
        let bottom = self.top() + self.banner_height() - s(5);
        let mut right = (width - s(12)).max(0);

        let keep = can_keep.then(|| self.banner_button_right(&mut right, s(96), top, bottom));
        let reload = self.banner_button_right(&mut right, s(72), top, bottom);
        (reload, keep)
    }

    /// Open and Discard act on old drafts, so they are left out when there are none.
    fn recovery_failed_buttons(
        &self,
        width: i32,
        has_drafts: bool,
    ) -> (Option<RECT>, Option<RECT>, RECT) {
        let s = |v| self.scale(v);
        let top = self.top() + s(5);
        let bottom = self.top() + self.banner_height() - s(5);
        let mut right = (width - s(12)).max(0);

        let dismiss = self.banner_button_right(&mut right, s(76), top, bottom);
        let discard = has_drafts.then(|| self.banner_button_right(&mut right, s(92), top, bottom));
        let open = has_drafts.then(|| self.banner_button_right(&mut right, s(92), top, bottom));
        (open, discard, dismiss)
    }

    /// The buttons of a banner that can be pressed, from left to right.
    pub fn banner_buttons(&self, width: i32, banner: &Banner<'_>) -> Vec<(Hit, RECT)> {
        let buttons = match *banner {
            Banner::None => Vec::new(),
            Banner::Progress { .. } => {
                vec![(Hit::CancelOp, Some(self.banner_cancel_rect(width)))]
            }
            Banner::LargeFile {
                can_prev,
                can_next,
                can_pretty,
                ..
            } => {
                let (prev, next, jump, pretty, wrap) = self.large_file_buttons(width, can_pretty);
                vec![
                    (Hit::ViewPrev, can_prev.then_some(prev)),
                    (Hit::ViewNext, can_next.then_some(next)),
                    (Hit::ViewJump, Some(jump)),
                    (Hit::ViewPretty, pretty),
                    (Hit::ViewWrap, Some(wrap)),
                ]
            }
            Banner::Conflict { .. } => {
                let (reload, save_copy, keep) = self.conflict_buttons(width);
                vec![
                    (Hit::ConflictReload, Some(reload)),
                    (Hit::ConflictSaveCopy, Some(save_copy)),
                    (Hit::ConflictKeep, Some(keep)),
                ]
            }
            Banner::ExternalChanged { can_keep, .. } => {
                let (reload, keep) = self.external_changed_buttons(width, can_keep);
                vec![
                    (Hit::ExternalReload, Some(reload)),
                    (Hit::ExternalKeep, keep),
                ]
            }
            Banner::RecoveryFailed { can_open, .. } => {
                let (open, discard, dismiss) = self.recovery_failed_buttons(width, can_open);
                vec![
                    (Hit::RecoveryOpen, open),
                    (Hit::RecoveryDiscard, discard),
                    (Hit::RecoveryDismiss, Some(dismiss)),
                ]
            }
        };
        buttons
            .into_iter()
            .filter_map(|(hit, rect)| Some((hit, rect.filter(|r| r.right > r.left)?)))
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
        if !self.small.is_null() {
            unsafe {
                let mem = CreateCompatibleDC(null_mut());
                if !mem.is_null() {
                    let old = SelectObject(mem, self.small as _);
                    let w = measure_text_width(mem, value);
                    SelectObject(mem, old);
                    DeleteDC(mem);
                    if w > 0 {
                        return w;
                    }
                }
            }
        }
        value.chars().count() as i32 * self.scale(7)
    }

    #[allow(clippy::too_many_arguments)]
    fn status_layout(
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

    pub fn hit_test(&self, input: &HitInput<'_>) -> Hit {
        fn contains(r: &RECT, x: i32, y: i32) -> bool {
            x >= r.left && x < r.right && y >= r.top && y < r.bottom
        }
        if !self.distraction_free && input.y < self.menu_bar_height() {
            for (menu, rect) in self.menu_rects() {
                if contains(&rect, input.x, input.y) {
                    return Hit::Menu(menu);
                }
            }
            let (upd, parse, fmt, lang) = self.right_controls(
                input.width,
                input.can_format,
                input.has_parse,
                input.has_update,
                input.show_language,
            );
            if lang.is_some_and(|r| contains(&r, input.x, input.y)) {
                return Hit::LanguageBtn;
            }
            if fmt.is_some_and(|r| contains(&r, input.x, input.y)) {
                return Hit::FormatBtn;
            }
            if parse.is_some_and(|r| contains(&r, input.x, input.y)) {
                return Hit::ParseBadge;
            }
            if upd.is_some_and(|r| contains(&r, input.x, input.y)) {
                return Hit::Update;
            }
            return Hit::None;
        }
        if input.y < self.top() {
            let (start, shown, tab_width, overflow) =
                self.visible_tabs(input.width, input.tab_count, input.active, input.first_tab);
            if overflow && contains(&self.overflow_rect(input.width), input.x, input.y) {
                return Hit::TabsOverflow;
            }
            if contains(&self.new_tab_rect(shown, tab_width), input.x, input.y) {
                return Hit::New;
            }
            for i in start..start + shown {
                let r = self.tab_rect(i, start, tab_width);
                if contains(&r, input.x, input.y) {
                    if input.x >= r.right - self.scale(30) {
                        return Hit::Close(i);
                    }
                    return Hit::Tab(i);
                }
            }
            return Hit::None;
        }
        let banner_h = self.banner_h(input.banner);
        if banner_h > 0 && input.y < self.top() + banner_h {
            return self
                .banner_buttons(input.width, input.banner)
                .into_iter()
                .find(|(_, r)| contains(r, input.x, input.y))
                .map_or(Hit::None, |(hit, _)| hit);
        }
        if input.status_segments.is_some() && input.height > 0 {
            let status_top = (input.height - self.bottom()).max(self.top() + banner_h);
            if input.y >= status_top && input.y < input.height {
                let layout = self.status_layout(
                    None,
                    input.width,
                    status_top,
                    input.height,
                    input.status,
                    input.status_is_error,
                    input.status_segments,
                );
                if layout.zoom.is_some_and(|r| contains(&r, input.x, input.y)) {
                    return Hit::StatusZoom;
                }
                if layout.eol.is_some_and(|r| contains(&r, input.x, input.y)) {
                    return Hit::StatusEol;
                }
                if layout
                    .encoding
                    .is_some_and(|r| contains(&r, input.x, input.y))
                {
                    return Hit::StatusEncoding;
                }
                if layout.info.is_some_and(|r| contains(&r, input.x, input.y)) {
                    return Hit::StatusInfo;
                }
            }
        }
        Hit::None
    }

    #[cfg(test)]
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

    pub fn paint_with(&self, hwnd: HWND, view: &View<'_>, options: &ChromeOptions<'_>) {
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
                let p = Palette::for_theme(view.dark);
                if self.distraction_free {
                    fill(
                        dc,
                        RECT {
                            left: 0,
                            top: 0,
                            right: width,
                            bottom: height,
                        },
                        p.paper,
                    );
                }
                let bottom = self.bottom().min(height);
                let banner_h = self.banner_h(&view.banner);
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
                        p.paper,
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
                if let Some(gutter) = &view.gutter {
                    if gutter.width > 0 && gutter.height > 0 {
                        let gmem = CreateCompatibleDC(dc);
                        let gbmp = CreateCompatibleBitmap(dc, gutter.width, gutter.height);
                        if !gmem.is_null() && !gbmp.is_null() {
                            let old = SelectObject(gmem, gbmp as _);
                            self.draw_gutter(gmem, gutter, &p);
                            BitBlt(
                                dc,
                                0,
                                gutter.top,
                                gutter.width,
                                gutter.height,
                                gmem,
                                0,
                                0,
                                SRCCOPY,
                            );
                            SelectObject(gmem, old);
                        }
                        if !gbmp.is_null() {
                            DeleteObject(gbmp as _);
                        }
                        if !gmem.is_null() {
                            DeleteDC(gmem);
                        }
                    }
                }
                if let Some((x, top, divider_h)) = view.divider {
                    let hovered = view.hover == Hit::PreviewDivider;
                    let w = if hovered {
                        self.scale(2)
                    } else {
                        self.scale(1)
                    };
                    let color = if hovered { p.green_border } else { p.line };
                    fill(
                        dc,
                        RECT {
                            left: x,
                            top,
                            right: x + w,
                            bottom: top + divider_h,
                        },
                        color,
                    );
                }
                let mem = CreateCompatibleDC(dc);
                let bitmap = CreateCompatibleBitmap(dc, width, (upper + bottom).max(1));
                if !mem.is_null() && !bitmap.is_null() {
                    let old = SelectObject(mem, bitmap as _);
                    self.draw(mem, width, upper, upper, view, options, &p);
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
                    self.draw(dc, width, upper, height - bottom, view, options, &p);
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

    unsafe fn draw_gutter(&self, dc: HDC, gutter: &Gutter<'_>, p: &Palette) {
        let s = |v| self.scale(v);
        unsafe {
            fill(
                dc,
                RECT {
                    left: 0,
                    top: 0,
                    right: gutter.width,
                    bottom: gutter.height,
                },
                p.gutter_bg,
            );
            fill(
                dc,
                RECT {
                    left: (gutter.width - s(1)).max(0),
                    top: 0,
                    right: gutter.width,
                    bottom: gutter.height,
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
                let label = item.line.to_string();
                let r = RECT {
                    left: s(4),
                    top: item.y,
                    right: (gutter.width - pad_r).max(s(4)),
                    bottom: item.y + row_h,
                };
                text(
                    dc,
                    &label,
                    r,
                    if item.active { p.ink } else { p.muted },
                    DT_RIGHT,
                );
            }
            if !old.is_null() {
                SelectObject(dc, old);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw(
        &self,
        dc: HDC,
        width: i32,
        upper: i32,
        status_top: i32,
        view: &View<'_>,
        options: &ChromeOptions<'_>,
        p: &Palette,
    ) {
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
                p.bar,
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
                p.line,
            );
            // Banner / Panel background below tab strip
            let banner_h = self.banner_h(&view.banner);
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

            let old = if !self.regular.is_null() {
                SelectObject(dc, self.regular as _)
            } else {
                null_mut()
            };
            SetBkMode(dc, TRANSPARENT as i32);
            if self.distraction_free {
                self.draw_banner(dc, width, banner_bottom, view, p);
                if !old.is_null() {
                    SelectObject(dc, old);
                }
                return;
            }

            // Row 1 (left): Top Menu Bar
            for (menu, rect) in self.menu_rects() {
                let active = view.open_menu == Some(menu) || view.hover == Hit::Menu(menu);
                if active {
                    round_rect(dc, rect, s(5), p.menu_hover, None);
                }
                text(dc, menu.label(), rect, p.ink, DT_CENTER);
            }

            // Row 1 (right): Update, Parse Status, Format button, Language selector
            let has_parse = !matches!(view.parse_state, ParseState::None);
            let (upd, parse, fmt, lang) = self.right_controls(
                width,
                view.can_format,
                has_parse,
                view.update_label.is_some(),
                options.show_language,
            );
            if !self.small.is_null() {
                SelectObject(dc, self.small as _);
            }
            if let (Some(rect), Some(label)) = (upd, view.update_label) {
                let bg = if view.hover == Hit::Update {
                    p.update_hover
                } else {
                    p.update_bg
                };
                round_rect(dc, rect, s(5), bg, Some(p.update_border));
                text(dc, label, rect, p.green, DT_CENTER);
            }
            if let Some(rect) = parse {
                match view.parse_state {
                    ParseState::Valid(msg) => {
                        round_rect(dc, rect, s(5), p.ok_bg, Some(p.ok_border));
                        text(dc, msg, inset_h(rect, s(6)), p.ok_ink, DT_CENTER);
                    }
                    ParseState::Error(msg) => {
                        let bg = if view.hover == Hit::ParseBadge {
                            p.err_hover
                        } else {
                            p.err_bg
                        };
                        round_rect(dc, rect, s(5), bg, Some(p.err_border));
                        if !self.semibold.is_null() {
                            SelectObject(dc, self.semibold as _);
                        }
                        text(dc, msg, inset_h(rect, s(6)), p.err_ink, DT_CENTER);
                        if !self.small.is_null() {
                            SelectObject(dc, self.small as _);
                        }
                    }
                    ParseState::None => {}
                }
            }
            if let Some(rect) = fmt {
                let bg = if view.hover == Hit::FormatBtn {
                    p.format_hover
                } else {
                    p.format_bg
                };
                round_rect(dc, rect, s(5), bg, Some(p.green_border));
                if !self.semibold.is_null() {
                    SelectObject(dc, self.semibold as _);
                }
                text(dc, "Format", rect, p.green, DT_CENTER);
                if !self.small.is_null() {
                    SelectObject(dc, self.small as _);
                }
            }
            if let Some(rect) = lang {
                let bg = if view.hover == Hit::LanguageBtn {
                    p.pill_hover
                } else {
                    p.pill_bg
                };
                round_rect(dc, rect, s(5), bg, Some(p.line));
                let label = format!("{} ▾", view.language_label);
                text(dc, &label, inset_h(rect, s(6)), p.ink, DT_CENTER);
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
                p.line,
            );

            let (start, shown, tab_width, overflow) =
                self.visible_tabs(width, view.tabs.len(), view.active, view.first_tab);
            for (i, tab) in view.tabs.iter().enumerate().skip(start).take(shown) {
                let r = self.tab_rect(i, start, tab_width);
                let is_active = i == view.active;
                let is_tab_hover = view.hover == Hit::Tab(i) || view.hover == Hit::Close(i);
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
                    fill(
                        dc,
                        RECT {
                            left: r.left + s(2),
                            top: r.top + s(3),
                            right: r.right - s(2),
                            bottom: r.bottom - s(2),
                        },
                        p.tab_hover,
                    );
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
                text(
                    dc,
                    tab.label,
                    label,
                    if is_active { p.ink } else { p.muted },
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
                    round_rect(dc, close, s(4), p.close_hover, None);
                }
                let (glyph, color) = if tab.dirty && !close_hovered {
                    ("●", p.green)
                } else {
                    ("×", if close_hovered { p.ink } else { p.muted })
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

            // Inline `+` new-tab button right after the last visible tab
            let plus = self.new_tab_rect(shown, tab_width);
            if view.hover == Hit::New {
                round_rect(dc, plus, s(5), p.menu_hover, None);
            }
            text(
                dc,
                "+",
                plus,
                if view.hover == Hit::New {
                    p.ink
                } else {
                    p.muted
                },
                DT_CENTER,
            );

            if overflow {
                let ov = self.overflow_rect(width);
                let bg = if view.hover == Hit::TabsOverflow {
                    p.pill_hover
                } else {
                    p.pill_bg
                };
                round_rect(dc, ov, s(5), bg, Some(p.line));
                if !self.small.is_null() {
                    SelectObject(dc, self.small as _);
                }
                let hidden = view.tabs.len().saturating_sub(shown);
                let badge = format!("+{hidden}");
                text(dc, &badge, ov, p.muted, DT_CENTER);
            }

            self.draw_banner(dc, width, banner_bottom, view, p);
            self.draw_status(dc, width, status_top, view, options, p);
            if !old.is_null() {
                SelectObject(dc, old);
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
        let s = |v| self.scale(v);
        unsafe {
            if self.banner_h(&view.banner) > 0 {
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
                            p.ink,
                            DT_LEFT,
                        );
                        if bar_right > bar_left + s(20) {
                            let track = RECT {
                                left: bar_left,
                                top: self.top() + s(13),
                                right: bar_right,
                                bottom: self.top() + s(21),
                            };
                            round_rect(dc, track, s(4), p.progress_track, None);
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
                                    p.progress_fill,
                                    None,
                                );
                            }
                        }
                        let bg = if view.hover == Hit::CancelOp {
                            p.err_hover
                        } else {
                            p.err_bg
                        };
                        round_rect(dc, cancel, s(5), bg, Some(p.err_border));
                        if !self.semibold.is_null() {
                            SelectObject(dc, self.semibold as _);
                        }
                        text(dc, "Cancel", cancel, p.err_ink, DT_CENTER);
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
                            p.muted,
                            DT_LEFT,
                        );
                        let draw_btn =
                            |r: RECT, lbl: &str, enabled: bool, active: bool, hovered: bool| {
                                let (bg, border, ink) = if active {
                                    (
                                        if hovered { p.format_hover } else { p.format_bg },
                                        Some(p.green_border),
                                        p.green,
                                    )
                                } else if !enabled {
                                    (p.banner_bg, Some(p.line), p.disabled_ink)
                                } else {
                                    (
                                        if hovered { p.pill_hover } else { p.pill_bg },
                                        Some(p.line),
                                        p.ink,
                                    )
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
                    Banner::Conflict { label } => {
                        let (reload_r, save_r, keep_r) = self.conflict_buttons(width);
                        text(
                            dc,
                            label,
                            RECT {
                                left: s(14),
                                top: self.top(),
                                right: (reload_r.left - s(10)).max(s(14)),
                                bottom: banner_bottom - s(1),
                            },
                            p.err_ink,
                            DT_LEFT,
                        );
                        self.draw_banner_button(
                            dc,
                            reload_r,
                            "Reload from disk",
                            view.hover == Hit::ConflictReload,
                            BannerBtnStyle::Danger,
                            p,
                        );
                        self.draw_banner_button(
                            dc,
                            save_r,
                            "Save a Copy",
                            view.hover == Hit::ConflictSaveCopy,
                            BannerBtnStyle::Neutral,
                            p,
                        );
                        self.draw_banner_button(
                            dc,
                            keep_r,
                            "Keep Editing",
                            view.hover == Hit::ConflictKeep,
                            BannerBtnStyle::Neutral,
                            p,
                        );
                    }
                    Banner::ExternalChanged { message, can_keep } => {
                        let (reload_r, keep_r) = self.external_changed_buttons(width, can_keep);
                        text(
                            dc,
                            message,
                            RECT {
                                left: s(14),
                                top: self.top(),
                                right: (reload_r.left - s(10)).max(s(14)),
                                bottom: banner_bottom - s(1),
                            },
                            p.ink,
                            DT_LEFT,
                        );
                        self.draw_banner_button(
                            dc,
                            reload_r,
                            "Reload",
                            view.hover == Hit::ExternalReload,
                            BannerBtnStyle::Primary,
                            p,
                        );
                        if let Some(keep_r) = keep_r {
                            self.draw_banner_button(
                                dc,
                                keep_r,
                                "Keep Current",
                                view.hover == Hit::ExternalKeep,
                                BannerBtnStyle::Neutral,
                                p,
                            );
                        }
                    }
                    Banner::RecoveryFailed { message, can_open } => {
                        let (open_r, discard_r, dismiss_r) =
                            self.recovery_failed_buttons(width, can_open);
                        text(
                            dc,
                            message,
                            RECT {
                                left: s(14),
                                top: self.top(),
                                right: (open_r.unwrap_or(dismiss_r).left - s(10)).max(s(14)),
                                bottom: banner_bottom - s(1),
                            },
                            p.err_ink,
                            DT_LEFT,
                        );
                        if let Some(open_r) = open_r {
                            self.draw_banner_button(
                                dc,
                                open_r,
                                "Open Drafts",
                                view.hover == Hit::RecoveryOpen,
                                BannerBtnStyle::Primary,
                                p,
                            );
                        }
                        if let Some(discard_r) = discard_r {
                            self.draw_banner_button(
                                dc,
                                discard_r,
                                "Discard Old",
                                view.hover == Hit::RecoveryDiscard,
                                BannerBtnStyle::Danger,
                                p,
                            );
                        }
                        self.draw_banner_button(
                            dc,
                            dismiss_r,
                            "Dismiss",
                            view.hover == Hit::RecoveryDismiss,
                            BannerBtnStyle::Neutral,
                            p,
                        );
                    }
                    Banner::None => {}
                }
                let focused = self
                    .banner_buttons(width, &view.banner)
                    .into_iter()
                    .find(|&(hit, _)| view.focus == Some(hit));
                if let Some((_, r)) = focused {
                    frame(dc, r, s(2), p.ink);
                }
            }
        }
    }

    unsafe fn draw_status(
        &self,
        dc: HDC,
        width: i32,
        status_top: i32,
        view: &View<'_>,
        options: &ChromeOptions<'_>,
        p: &Palette,
    ) {
        let s = |v| self.scale(v);
        let height = status_top + self.bottom();
        unsafe {
            if !self.small.is_null() {
                SelectObject(dc, self.small as _);
            }
            if let Some(seg) = options.status_segments {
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
                if info_hovered && let Some(r) = layout.info {
                    round_rect(dc, r, s(4), p.menu_hover, None);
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
                        p.ink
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
                            round_rect(dc, r, s(4), p.menu_hover, None);
                        }
                        text(
                            dc,
                            label,
                            r,
                            if hovered { p.ink } else { p.muted },
                            DT_CENTER,
                        );
                    }
                }
            } else {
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
                    if view.status_is_error {
                        p.err_ink
                    } else {
                        p.muted
                    },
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
                    p.muted,
                    DT_RIGHT,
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
                p.ink,
                false,
            ),
            BannerBtnStyle::Primary => (
                if hovered { p.format_hover } else { p.format_bg },
                p.green_border,
                p.green,
                true,
            ),
            BannerBtnStyle::Danger => (
                if hovered { p.err_hover } else { p.err_bg },
                p.err_border,
                p.err_ink,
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
        unsafe {
            let dc = GetDC(null_mut());
            if dc.is_null() {
                return 0;
            }
            let old = if !self.small.is_null() {
                SelectObject(dc, self.small as _)
            } else {
                null_mut()
            };
            let width = measure_text_width(dc, label);
            if !old.is_null() {
                SelectObject(dc, old);
            }
            ReleaseDC(null_mut(), dc);
            width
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

            let mem_dc = CreateCompatibleDC(hdc);
            let bmp = CreateCompatibleBitmap(hdc, width, height);
            let (target_dc, old_bmp) = if !mem_dc.is_null() && !bmp.is_null() {
                (mem_dc, SelectObject(mem_dc, bmp as _))
            } else {
                (hdc, null_mut())
            };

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

            if !mem_dc.is_null() && !bmp.is_null() {
                BitBlt(hdc, 0, 0, width, height, mem_dc, 0, 0, SRCCOPY);
                SelectObject(mem_dc, old_bmp);
                DeleteObject(bmp as _);
                DeleteDC(mem_dc);
            } else {
                if !bmp.is_null() {
                    DeleteObject(bmp as _);
                }
                if !mem_dc.is_null() {
                    DeleteDC(mem_dc);
                }
            }
            EndPaint(hwnd, &ps);
        }
    }
}

struct StatusLayout {
    info: Option<RECT>,
    encoding: Option<RECT>,
    eol: Option<RECT>,
    zoom: Option<RECT>,
    left_text_right: i32,
}

#[derive(Clone, Copy)]
enum BannerBtnStyle {
    Neutral,
    Primary,
    Danger,
}

impl Drop for Chrome {
    fn drop(&mut self) {
        unsafe {
            for font in [
                self.regular,
                self.semibold,
                self.small,
                self.badge,
                self.mono,
            ] {
                if !font.is_null() {
                    DeleteObject(font as _);
                }
            }
        }
    }
}

fn tab_badge(language: Language, dark: bool, active: bool) -> (&'static str, u32, u32, u32) {
    let glyph = match language {
        Language::Plain => "TX",
        Language::Markdown => "MD",
        Language::Json => "{}",
        Language::Jsonc => "JC",
        Language::Xml => "<>",
        Language::Html => "HT",
        Language::Css => "CS",
        Language::JavaScript => "JS",
        Language::TypeScript => "TS",
        Language::Rust => "RS",
        Language::Python => "PY",
        Language::Toml => "TM",
        Language::Yaml => "YM",
        Language::Shell => "$_",
        Language::Sql => "SQ",
    };
    if let Some(p) = contrast() {
        return (glyph, p.paper, p.line, p.ink);
    }

    if dark {
        let (bg, border, ink) = match language {
            Language::Plain => (rgb(44, 52, 46), rgb(64, 77, 68), rgb(164, 184, 169)),
            Language::Markdown => (rgb(36, 52, 68), rgb(58, 86, 114), rgb(138, 186, 232)),
            Language::Json => (rgb(62, 48, 28), rgb(104, 78, 42), rgb(232, 182, 108)),
            Language::Jsonc => (rgb(56, 46, 32), rgb(92, 74, 48), rgb(214, 174, 120)),
            Language::Xml => (rgb(30, 56, 54), rgb(48, 92, 88), rgb(120, 208, 196)),
            Language::Html => (rgb(64, 39, 32), rgb(108, 62, 50), rgb(238, 152, 130)),
            Language::Css => (rgb(34, 50, 72), rgb(54, 82, 118), rgb(134, 182, 240)),
            Language::JavaScript => (rgb(60, 50, 24), rgb(102, 84, 36), rgb(232, 198, 102)),
            Language::TypeScript => (rgb(33, 52, 72), rgb(52, 84, 118), rgb(130, 186, 238)),
            Language::Rust => (rgb(62, 39, 30), rgb(104, 62, 46), rgb(234, 154, 124)),
            Language::Python => (rgb(35, 53, 66), rgb(56, 86, 108), rgb(138, 190, 224)),
            Language::Toml => (rgb(52, 40, 52), rgb(86, 64, 86), rgb(206, 162, 202)),
            Language::Yaml => (rgb(60, 37, 46), rgb(98, 58, 74), rgb(230, 148, 178)),
            Language::Shell => (rgb(34, 56, 42), rgb(54, 92, 68), rgb(130, 204, 154)),
            Language::Sql => (rgb(48, 42, 68), rgb(78, 68, 112), rgb(186, 170, 238)),
        };
        if active {
            (glyph, bg, border, ink)
        } else {
            (glyph, rgb(36, 40, 37), rgb(52, 58, 53), ink)
        }
    } else {
        let (bg, border, ink) = match language {
            Language::Plain => (rgb(232, 236, 231), rgb(196, 205, 196), rgb(76, 94, 82)),
            Language::Markdown => (rgb(225, 235, 244), rgb(180, 204, 226), rgb(44, 82, 118)),
            Language::Json => (rgb(248, 236, 214), rgb(224, 192, 142), rgb(146, 88, 16)),
            Language::Jsonc => (rgb(244, 234, 219), rgb(214, 188, 152), rgb(124, 82, 34)),
            Language::Xml => (rgb(222, 240, 237), rgb(172, 212, 206), rgb(26, 102, 94)),
            Language::Html => (rgb(249, 228, 222), rgb(228, 182, 170), rgb(164, 58, 34)),
            Language::Css => (rgb(224, 234, 248), rgb(176, 198, 230), rgb(38, 84, 148)),
            Language::JavaScript => (rgb(248, 238, 208), rgb(222, 198, 128), rgb(136, 94, 10)),
            Language::TypeScript => (rgb(223, 235, 246), rgb(174, 202, 228), rgb(34, 88, 138)),
            Language::Rust => (rgb(248, 229, 221), rgb(224, 182, 164), rgb(148, 56, 28)),
            Language::Python => (rgb(225, 236, 243), rgb(178, 204, 220), rgb(42, 88, 120)),
            Language::Toml => (rgb(240, 230, 239), rgb(208, 184, 206), rgb(104, 64, 96)),
            Language::Yaml => (rgb(247, 227, 233), rgb(222, 178, 192), rgb(138, 48, 72)),
            Language::Shell => (rgb(224, 239, 229), rgb(176, 210, 188), rgb(44, 98, 62)),
            Language::Sql => (rgb(234, 229, 246), rgb(194, 184, 224), rgb(82, 64, 138)),
        };
        if active {
            (glyph, bg, border, ink)
        } else {
            (glyph, rgb(235, 234, 227), rgb(214, 213, 204), ink)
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

unsafe fn frame(dc: HDC, r: RECT, t: i32, color: u32) {
    let sides = [
        RECT {
            bottom: r.top + t,
            ..r
        },
        RECT {
            top: r.bottom - t,
            ..r
        },
        RECT {
            right: r.left + t,
            ..r
        },
        RECT {
            left: r.right - t,
            ..r
        },
    ];
    for side in sides {
        unsafe { fill(dc, side, color) };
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
    // An empty vector's pointer is not one DrawTextW may read.
    if value.is_empty() {
        return;
    }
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
    use windows_sys::Win32::Graphics::Gdi::GetPixel;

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

        let conflict = Banner::Conflict {
            label: "sample.json changed on disk",
        };
        assert_eq!(
            chrome.hit(900, 845, 82, 1, 0, false, false, false, &conflict),
            Hit::ConflictKeep
        );
        assert_eq!(
            chrome.hit(900, 740, 82, 1, 0, false, false, false, &conflict),
            Hit::ConflictSaveCopy
        );
        assert_eq!(
            chrome.hit(900, 630, 82, 1, 0, false, false, false, &conflict),
            Hit::ConflictReload
        );
    }

    #[test]
    fn new_banner_variants_hit_test_at_100_and_150_dpi_and_narrow_widths() {
        fn center_x(r: RECT) -> i32 {
            (r.left + r.right) / 2
        }
        fn center_y(r: RECT) -> i32 {
            (r.top + r.bottom) / 2
        }

        for (dpi, width) in [(96, 900), (144, 900), (96, 380), (144, 520)] {
            let chrome = Chrome::new(dpi);

            let conflict = Banner::Conflict {
                label: "notes.txt conflict",
            };
            let (reload, save_copy, keep) = chrome.conflict_buttons(width);
            assert!(reload.right < save_copy.left && save_copy.right < keep.left);
            assert_eq!(
                chrome.hit(
                    width,
                    center_x(reload),
                    center_y(reload),
                    1,
                    0,
                    false,
                    false,
                    false,
                    &conflict
                ),
                Hit::ConflictReload
            );
            assert_eq!(
                chrome.hit(
                    width,
                    center_x(save_copy),
                    center_y(save_copy),
                    1,
                    0,
                    false,
                    false,
                    false,
                    &conflict
                ),
                Hit::ConflictSaveCopy
            );
            assert_eq!(
                chrome.hit(
                    width,
                    center_x(keep),
                    center_y(keep),
                    1,
                    0,
                    false,
                    false,
                    false,
                    &conflict
                ),
                Hit::ConflictKeep
            );

            let ext = Banner::ExternalChanged {
                message: "File changed on disk",
                can_keep: true,
            };
            let (ext_reload, ext_keep) = chrome.external_changed_buttons(width, true);
            let ext_keep = ext_keep.unwrap();
            assert!(ext_reload.right < ext_keep.left);
            assert_eq!(
                chrome.hit(
                    width,
                    center_x(ext_reload),
                    center_y(ext_reload),
                    1,
                    0,
                    false,
                    false,
                    false,
                    &ext
                ),
                Hit::ExternalReload
            );
            assert_eq!(
                chrome.hit(
                    width,
                    center_x(ext_keep),
                    center_y(ext_keep),
                    1,
                    0,
                    false,
                    false,
                    false,
                    &ext
                ),
                Hit::ExternalKeep
            );

            let rec = Banner::RecoveryFailed {
                message: "Previous recovery unreadable",
                can_open: true,
            };
            let (rec_open, rec_discard, rec_dismiss) = chrome.recovery_failed_buttons(width, true);
            let (rec_open, rec_discard) = (rec_open.unwrap(), rec_discard.unwrap());
            let (no_open, no_discard, _) = chrome.recovery_failed_buttons(width, false);
            assert!(no_open.is_none() && no_discard.is_none());
            assert!(rec_open.right < rec_discard.left);
            assert_eq!(
                chrome.hit(
                    width,
                    center_x(rec_open),
                    center_y(rec_open),
                    1,
                    0,
                    false,
                    false,
                    false,
                    &rec
                ),
                Hit::RecoveryOpen
            );
            assert!(rec_discard.right < rec_dismiss.left);
            assert_eq!(
                chrome.hit(
                    width,
                    center_x(rec_discard),
                    center_y(rec_discard),
                    1,
                    0,
                    false,
                    false,
                    false,
                    &rec
                ),
                Hit::RecoveryDiscard
            );
            assert_eq!(
                chrome.hit(
                    width,
                    center_x(rec_dismiss),
                    center_y(rec_dismiss),
                    1,
                    0,
                    false,
                    false,
                    false,
                    &rec
                ),
                Hit::RecoveryDismiss
            );
        }
    }

    #[test]
    fn hidden_language_control_frees_right_top_bar_space() {
        let chrome = Chrome::new(96);
        let input = HitInput {
            width: 900,
            height: 600,
            x: 860,
            y: 16,
            tab_count: 1,
            active: 0,
            first_tab: 0,
            can_format: false,
            has_parse: false,
            has_update: false,
            show_language: false,
            banner: &Banner::None,
            status: "",
            status_is_error: false,
            status_segments: None,
        };
        assert_eq!(chrome.hit_test(&input), Hit::None);

        let update_input = HitInput {
            has_update: true,
            ..input
        };
        assert_eq!(chrome.hit_test(&update_input), Hit::Update);
    }

    #[test]
    fn status_bar_segments_and_info_hit_test_across_dpi_and_narrow_widths() {
        fn center_x(r: RECT) -> i32 {
            (r.left + r.right) / 2
        }
        fn center_y(r: RECT) -> i32 {
            (r.top + r.bottom) / 2
        }

        let segs = StatusSegments {
            encoding: "UTF-8",
            eol: "CRLF",
            zoom: "100%",
        };

        for (dpi, width, height) in [
            (96, 900, 600),
            (144, 900, 700),
            (96, 360, 420),
            (144, 420, 480),
        ] {
            let chrome = Chrome::new(dpi);
            let status_top = height - chrome.bottom();
            let layout = chrome.status_layout(
                None,
                width,
                status_top,
                height,
                "Ln 12, Col 8",
                false,
                Some(segs),
            );
            let info = layout.info.expect("info rect");
            let enc = layout.encoding.expect("encoding rect");
            let eol = layout.eol.expect("eol rect");
            let zoom = layout.zoom.expect("zoom rect");

            assert!(info.right <= enc.left);
            assert!(enc.right < eol.left);
            assert!(eol.right < zoom.left);

            let base = HitInput {
                width,
                height,
                x: 0,
                y: 0,
                tab_count: 1,
                active: 0,
                first_tab: 0,
                can_format: false,
                has_parse: false,
                has_update: false,
                show_language: false,
                banner: &Banner::None,
                status: "Ln 12, Col 8",
                status_is_error: false,
                status_segments: Some(segs),
            };

            assert_eq!(
                chrome.hit_test(&HitInput {
                    x: center_x(info),
                    y: center_y(info),
                    ..base
                }),
                Hit::StatusInfo
            );
            assert_eq!(
                chrome.hit_test(&HitInput {
                    x: center_x(enc),
                    y: center_y(enc),
                    ..base
                }),
                Hit::StatusEncoding
            );
            assert_eq!(
                chrome.hit_test(&HitInput {
                    x: center_x(eol),
                    y: center_y(eol),
                    ..base
                }),
                Hit::StatusEol
            );
            assert_eq!(
                chrome.hit_test(&HitInput {
                    x: center_x(zoom),
                    y: center_y(zoom),
                    ..base
                }),
                Hit::StatusZoom
            );

            // Empty gap between info and encoding should not trigger StatusInfo.
            if info.right + 4 < enc.left {
                assert_eq!(
                    chrome.hit_test(&HitInput {
                        x: (info.right + enc.left) / 2,
                        y: center_y(info),
                        ..base
                    }),
                    Hit::None
                );
            }

            // Error status suppresses StatusInfo clickability while keeping right segments clickable.
            assert_eq!(
                chrome.hit_test(&HitInput {
                    x: center_x(info),
                    y: center_y(info),
                    status_is_error: true,
                    ..base
                }),
                Hit::None
            );
            assert_eq!(
                chrome.hit_test(&HitInput {
                    x: center_x(zoom),
                    y: center_y(zoom),
                    status_is_error: true,
                    ..base
                }),
                Hit::StatusZoom
            );
        }
    }

    #[test]
    fn tab_badges_cover_every_language_in_light_and_dark_themes() {
        let all = [
            Language::Plain,
            Language::Markdown,
            Language::Json,
            Language::Jsonc,
            Language::Xml,
            Language::Html,
            Language::Css,
            Language::JavaScript,
            Language::TypeScript,
            Language::Rust,
            Language::Python,
            Language::Toml,
            Language::Yaml,
            Language::Shell,
            Language::Sql,
        ];
        for lang in all {
            for dark in [false, true] {
                for active in [false, true] {
                    let (glyph, _, _, _) = tab_badge(lang, dark, active);
                    assert!(!glyph.is_empty() && glyph.len() <= 2);
                }
            }
        }
    }

    #[test]
    fn toast_rect_stays_in_bounds_across_dpi_and_narrow_widths() {
        for dpi in [96, 144, 192] {
            let chrome = Chrome::new(dpi);
            for client_w in [260, 480, 1280] {
                let top_limit = chrome.top();
                let bottom_limit = top_limit + chrome.scale(320);
                let rect = chrome.toast_rect(client_w, bottom_limit, top_limit, chrome.scale(140));
                assert!(rect.left >= chrome.scale(12));
                assert!(rect.right <= client_w.max(rect.left + 1));
                assert!(rect.top > top_limit);
                assert!(rect.bottom < bottom_limit);
                assert_eq!(rect.bottom - rect.top, chrome.scale(30));
            }
            // Very narrow window still clamps cleanly without inverting coordinates.
            let narrow = chrome.toast_rect(120, 400, 100, 300);
            assert!(narrow.left >= 0);
            assert!(narrow.right > narrow.left);
            assert!(narrow.bottom > narrow.top);
        }
    }

    #[test]
    fn bl068_the_focused_banner_button_is_marked() {
        let chrome = Chrome::new(96);
        let (width, upper) = (900, 100);
        let banner = Banner::Conflict { label: "Changed" };
        let paint = |focus| unsafe {
            let screen = GetDC(null_mut());
            let dc = CreateCompatibleDC(screen);
            let bitmap = CreateCompatibleBitmap(screen, width, upper + chrome.bottom());
            let old = SelectObject(dc, bitmap as _);
            let view = View {
                tabs: &[],
                active: 0,
                first_tab: 0,
                hover: Hit::None,
                focus,
                open_menu: None,
                status: "",
                status_is_error: false,
                detail: "",
                language_label: "",
                can_format: false,
                parse_state: ParseState::None,
                update_label: None,
                banner: banner.clone(),
                panel_height: 0,
                results_height: 0,
                dark: false,
                gutter: None,
                divider: None,
            };
            let p = Palette::LIGHT;
            chrome.draw(dc, width, upper, upper, &view, &Default::default(), &p);
            let edges: Vec<bool> = chrome
                .banner_buttons(width, &banner)
                .iter()
                .map(|(_, r)| {
                    let y = (r.top + r.bottom) / 2;
                    let marks = [(r.left, y), (r.right - 1, y), (r.left + 20, r.top)];
                    marks.map(|(x, y)| GetPixel(dc, x, y)) == [p.ink; 3]
                })
                .collect();
            SelectObject(dc, old);
            DeleteObject(bitmap as _);
            DeleteDC(dc);
            ReleaseDC(null_mut(), screen);
            edges
        };
        assert_eq!(paint(None), [false; 3]);
        assert_eq!(paint(Some(Hit::ConflictSaveCopy)), [false, true, false]);
    }
}
