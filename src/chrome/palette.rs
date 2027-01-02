use crate::document::Language;
use std::{
    cell::Cell,
    mem::{size_of, zeroed},
};
use windows_sys::Win32::{
    Graphics::Gdi::{
        COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_HOTLIGHT, COLOR_WINDOW,
        COLOR_WINDOWTEXT, GetSysColor,
    },
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        WindowsAndMessaging::{SPI_GETHIGHCONTRAST, SystemParametersInfoW},
    },
};

pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
}

pub const PAPER: u32 = rgb(250, 249, 245);
pub const INK: u32 = rgb(43, 49, 44);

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
    /// Foreground color used over hover/open-menu fills in High Contrast mode.
    pub highlight_ink: Option<u32>,
}

impl Palette {
    pub const LIGHT: Self = Self {
        paper: PAPER,
        bar: rgb(242, 241, 235),
        gutter_bg: rgb(245, 244, 239),
        ink: INK,
        muted: rgb(107, 114, 105),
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
        highlight_ink: None,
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
        highlight_ink: None,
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
        let highlight = system(COLOR_HIGHLIGHT);
        let highlight_ink = system(COLOR_HIGHLIGHTTEXT);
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
            format_hover: highlight,
            pill_bg: paper,
            pill_hover: highlight,
            menu_hover: highlight,
            tab_hover: highlight,
            close_hover: highlight,
            ok_bg: paper,
            ok_border: ink,
            ok_ink: ink,
            err_bg: paper,
            err_hover: highlight,
            err_border: ink,
            err_ink: ink,
            update_bg: paper,
            update_hover: highlight,
            update_border: ink,
            banner_bg: paper,
            progress_track: gray,
            progress_fill: highlight,
            input_bg: paper,
            highlight_ink: Some(highlight_ink),
        }
    }

    /// Foreground color to paint on top of a hovered or active fill.
    pub const fn hover_text(&self, normal: u32) -> u32 {
        match self.highlight_ink {
            Some(ink) => ink,
            None => normal,
        }
    }

    /// Optional outline color for hover/active pills when High Contrast is enabled.
    pub const fn hover_border(&self, normal: Option<u32>) -> Option<u32> {
        match self.highlight_ink {
            Some(_) => Some(self.line),
            None => normal,
        }
    }

    /// Whether light text belongs on this palette's background.
    pub fn is_dark(&self) -> bool {
        let [r, g, b, _] = self.paper.to_le_bytes().map(u32::from);
        r * 299 + g * 587 + b * 114 < 128_000
    }
}

pub(super) fn tab_badge(
    language: Language,
    dark: bool,
    active: bool,
) -> (&'static str, u32, u32, u32) {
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
