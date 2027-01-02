mod gdi;
mod layout;
mod paint;
mod palette;
#[cfg(test)]
mod tests;

use crate::document::Language;
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::RECT,
    Graphics::Gdi::{
        CLEARTYPE_QUALITY, CreateCompatibleDC, CreateFontW, DEFAULT_CHARSET, DeleteDC,
        DeleteObject, FW_NORMAL, FW_SEMIBOLD, HDC, HFONT, SelectObject,
    },
};
use windows_sys::w;

#[cfg(test)]
pub use palette::INK;
#[cfg(not(test))]
pub use palette::system_contrast;
pub use palette::{PAPER, Palette, contrast, rgb, set_contrast};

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

    pub(super) const fn width(self) -> i32 {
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
        cancellable: bool,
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
    ExternalChanged {
        message: &'a str,
        can_keep: bool,
        /// The second button opens the file instead of keeping the text.
        opens_file: bool,
    },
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
    pub show_language: bool,
    pub status_segments: Option<StatusSegments<'a>>,
    pub language_label: &'a str,
    pub can_format: bool,
    pub parse_state: ParseState<'a>,
    pub update_label: Option<&'a str>,
    pub banner: Banner<'a>,
    pub panel_height: i32,
    pub results_height: i32,
    pub dark: bool,
    pub gutter: Option<Gutter<'a>>,
    /// The gap between the panes, and where in it the line is drawn.
    pub divider: Option<(RECT, i32)>,
}

pub struct Tab<'a> {
    pub label: &'a str,
    pub dirty: bool,
    pub pinned: bool,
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
    measure_dc: HDC,
    measure_old_font: *mut std::ffi::c_void,
    distraction_free: bool,
}

impl Chrome {
    pub fn new(dpi: u32) -> Self {
        let dpi = dpi.max(1);
        let font = |face: *const u16, size: i32, weight: i32| unsafe {
            CreateFontW(
                -scale_dpi(size, dpi),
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
                face,
            )
        };
        let regular = font(w!("Segoe UI"), 13, FW_NORMAL as i32);
        let semibold = font(w!("Segoe UI"), 12, FW_SEMIBOLD as i32);
        let small = font(w!("Segoe UI"), 12, FW_NORMAL as i32);
        let badge = font(w!("Segoe UI"), 9, FW_SEMIBOLD as i32);
        let mono = font(w!("Consolas"), 13, FW_NORMAL as i32);
        let (measure_dc, measure_old_font) = if !small.is_null() {
            unsafe {
                let mem = CreateCompatibleDC(null_mut());
                if !mem.is_null() {
                    let old = SelectObject(mem, small as _);
                    (mem, old)
                } else {
                    (null_mut(), null_mut())
                }
            }
        } else {
            (null_mut(), null_mut())
        };
        Self {
            dpi,
            regular,
            semibold,
            small,
            badge,
            mono,
            measure_dc,
            measure_old_font,
            distraction_free: false,
        }
    }

    pub fn set_distraction_free(&mut self, enabled: bool) {
        self.distraction_free = enabled;
    }

    pub fn is_distraction_free(&self) -> bool {
        self.distraction_free
    }

    pub const fn dpi(&self) -> u32 {
        self.dpi
    }

    pub fn scale(&self, value: i32) -> i32 {
        scale_dpi(value, self.dpi)
    }
}

impl Drop for Chrome {
    fn drop(&mut self) {
        unsafe {
            if !self.measure_dc.is_null() {
                if !self.measure_old_font.is_null() {
                    SelectObject(self.measure_dc, self.measure_old_font);
                }
                DeleteDC(self.measure_dc);
            }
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
