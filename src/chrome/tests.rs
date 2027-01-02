use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::RECT,
    Graphics::Gdi::{
        CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetPixel,
        ReleaseDC, SelectObject,
    },
};

use super::{
    Banner, Chrome, Hit, HitInput, Palette, ParseState, StatusSegments, TopMenu, View,
    palette::tab_badge,
};
use crate::document::Language;

fn center_x(r: RECT) -> i32 {
    (r.left + r.right) / 2
}

fn center_y(r: RECT) -> i32 {
    (r.top + r.bottom) / 2
}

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
        cancellable: true,
    };
    assert_eq!(
        chrome.hit(900, 860, 82, 1, 0, false, false, false, &prog),
        Hit::CancelOp
    );
    let non_cancel = Banner::Progress {
        label: "Reading page…",
        fraction: None,
        cancellable: false,
    };
    assert!(chrome.banner_buttons(900, &non_cancel).is_empty());
    assert_eq!(
        chrome.hit(900, 860, 82, 1, 0, false, false, false, &non_cancel),
        Hit::None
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
    for (dpi, width) in [(96, 900), (144, 900), (96, 380), (144, 520)] {
        let chrome = Chrome::new(dpi);

        let conflict = Banner::Conflict {
            label: "notes.txt conflict",
        };
        let btns = chrome.banner_buttons(width, &conflict);
        assert_eq!(btns.len(), 3);
        let (reload, save_copy, keep) = (btns[0].1, btns[1].1, btns[2].1);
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
            opens_file: false,
        };
        let ext_btns = chrome.banner_buttons(width, &ext);
        assert_eq!(ext_btns.len(), 2);
        let (ext_reload, ext_keep) = (ext_btns[0].1, ext_btns[1].1);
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
        let rec_btns = chrome.banner_buttons(width, &rec);
        assert_eq!(rec_btns.len(), 3);
        let (rec_open, rec_discard, rec_dismiss) = (rec_btns[0].1, rec_btns[1].1, rec_btns[2].1);
        let rec_no_open = Banner::RecoveryFailed {
            message: "Previous recovery unreadable",
            can_open: false,
        };
        let no_open_btns = chrome.banner_buttons(width, &rec_no_open);
        assert_eq!(no_open_btns.len(), 1);
        assert_eq!(no_open_btns[0].0, Hit::RecoveryDismiss);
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
            show_language: true,
            status_segments: None,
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
        chrome.draw(dc, width, upper, upper, &view, &p);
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

#[test]
fn pinned_tab_label_encodes_pin_prefix_without_string_clone() {
    let expected: Vec<u16> = "📌 notes.rs".encode_utf16().collect();
    let mut encoded = Vec::new();
    super::paint::encode_pinned_label("notes.rs", &mut encoded);
    assert_eq!(encoded, expected);

    // Ensure chrome::Tab accepts borrowed &str plus pinned flag.
    let raw = String::from("notes.rs");
    let tab = super::Tab {
        label: raw.as_str(),
        dirty: false,
        pinned: true,
        language: Language::Rust,
    };
    assert!(tab.pinned);
    assert_eq!(tab.label, "notes.rs");

    // Verify pinned tab renders differently from unpinned tab onto a GDI DC.
    let chrome = Chrome::new(96);
    let (width, upper) = (600, chrome.top());
    let sample_pixels = |pinned| unsafe {
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, width, upper);
        let old = SelectObject(dc, bitmap as _);
        let tabs = [super::Tab {
            label: "notes.rs",
            dirty: false,
            pinned,
            language: Language::Rust,
        }];
        let view = View {
            tabs: &tabs,
            active: 0,
            first_tab: 0,
            hover: Hit::None,
            focus: None,
            open_menu: None,
            status: "",
            status_is_error: false,
            show_language: false,
            status_segments: None,
            language_label: "",
            can_format: false,
            parse_state: ParseState::None,
            update_label: None,
            banner: Banner::None,
            panel_height: 0,
            results_height: 0,
            dark: false,
            gutter: None,
            divider: None,
        };
        let p = Palette::LIGHT;
        chrome.draw_top(dc, width, upper, &view, &p);
        let tab_r = chrome.tab_rect(0, 0, chrome.scale(206));
        let mut pixels = Vec::new();
        for y in (tab_r.top + 4)..(tab_r.bottom - 4) {
            for x in (tab_r.left + 32)..(tab_r.right - 30) {
                pixels.push(GetPixel(dc, x, y));
            }
        }
        SelectObject(dc, old);
        DeleteObject(bitmap as _);
        DeleteDC(dc);
        ReleaseDC(null_mut(), screen);
        pixels
    };
    assert_ne!(sample_pixels(false), sample_pixels(true));
}

#[test]
fn targeted_rect_helpers_and_intersection_check() {
    let chrome = Chrome::new(96);
    let top_r = chrome.chrome_rect(800, 34, 40);
    assert_eq!(top_r.left, 0);
    assert_eq!(top_r.top, 0);
    assert_eq!(top_r.right, 800);
    assert_eq!(top_r.bottom, chrome.top() + 34 + 40);

    let status_r = chrome.status_rect(800, 600);
    assert_eq!(status_r.left, 0);
    assert_eq!(status_r.top, 600 - chrome.bottom());
    assert_eq!(status_r.right, 800);
    assert_eq!(status_r.bottom, 600);

    let gutter_r = chrome.gutter_rect(48, top_r.bottom, 600 - chrome.bottom() - top_r.bottom);
    assert_eq!(gutter_r.left, 0);
    assert_eq!(gutter_r.top, top_r.bottom);
    assert_eq!(gutter_r.right, 48);
    assert_eq!(gutter_r.bottom, status_r.top);

    // Non-overlapping bands must not intersect.
    assert!(!super::layout::rects_intersect(top_r, status_r));
    assert!(!super::layout::rects_intersect(top_r, gutter_r));
    assert!(!super::layout::rects_intersect(gutter_r, status_r));
    assert!(super::layout::rects_intersect(
        status_r,
        RECT {
            left: 10,
            top: status_r.top + 2,
            right: 20,
            bottom: status_r.bottom,
        }
    ));

    // Zero/negative bounds clamp cleanly.
    let zero_status = chrome.status_rect(-10, -5);
    assert_eq!(
        (
            zero_status.left,
            zero_status.top,
            zero_status.right,
            zero_status.bottom
        ),
        (0, 0, 0, 0)
    );
}

#[test]
fn high_contrast_hover_and_open_menu_use_distinct_highlight_colors() {
    use windows_sys::Win32::Graphics::Gdi::{
        COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_HOTLIGHT, COLOR_WINDOW,
        COLOR_WINDOWTEXT,
    };
    let bg = super::rgb(0, 0, 0);
    let fg = super::rgb(255, 255, 255);
    let hl = super::rgb(26, 235, 255);
    let hl_fg = super::rgb(0, 0, 0);
    let accent = super::rgb(255, 255, 0);
    let gray = super::rgb(63, 242, 63);
    let p = Palette::high_contrast(|index| match index {
        COLOR_WINDOW => bg,
        COLOR_WINDOWTEXT => fg,
        COLOR_HIGHLIGHT => hl,
        COLOR_HIGHLIGHTTEXT => hl_fg,
        COLOR_HOTLIGHT => accent,
        COLOR_GRAYTEXT => gray,
        _ => bg,
    });
    assert_eq!(p.menu_hover, hl);
    assert_eq!(p.tab_hover, hl);
    assert_eq!(p.close_hover, hl);
    assert_eq!(p.pill_hover, hl);
    assert_eq!(p.format_hover, hl);
    assert_eq!(p.err_hover, hl);
    assert_eq!(p.update_hover, hl);
    assert_ne!(p.menu_hover, p.bar);
    assert_ne!(p.pill_hover, p.pill_bg);
    assert_ne!(p.format_hover, p.format_bg);
    assert_eq!(p.hover_text(p.ink), hl_fg);
    assert_eq!(p.hover_border(None), Some(p.line));

    // Non-HC themes keep their original hover text colors and optional borders.
    assert_eq!(
        Palette::LIGHT.hover_text(Palette::LIGHT.green),
        Palette::LIGHT.green
    );
    assert_eq!(Palette::LIGHT.hover_border(None), None);
    assert_eq!(
        Palette::DARK.hover_text(Palette::DARK.err_ink),
        Palette::DARK.err_ink
    );
    assert_eq!(Palette::DARK.hover_border(None), None);

    // Paint with an open menu in HC mode and verify the active menu slot is highlighted.
    let prev = super::set_contrast(Some(p));
    let _ = prev;
    let chrome = Chrome::new(96);
    let (width, upper) = (600, chrome.top());
    unsafe {
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, width, upper);
        let old = SelectObject(dc, bitmap as _);
        let view = View {
            tabs: &[],
            active: 0,
            first_tab: 0,
            hover: Hit::None,
            focus: None,
            open_menu: Some(TopMenu::File),
            status: "",
            status_is_error: false,
            show_language: false,
            status_segments: None,
            language_label: "",
            can_format: false,
            parse_state: ParseState::None,
            update_label: None,
            banner: Banner::None,
            panel_height: 0,
            results_height: 0,
            dark: true,
            gutter: None,
            divider: None,
        };
        chrome.draw_top(dc, width, upper, &view, &p);
        let file_r = chrome.menu_rects()[0].1;
        let sample = GetPixel(dc, file_r.left + 4, file_r.top + 4);
        SelectObject(dc, old);
        DeleteObject(bitmap as _);
        DeleteDC(dc);
        ReleaseDC(null_mut(), screen);
        super::set_contrast(None);
        assert_eq!(sample, hl);
    }
}

#[test]
fn responsive_right_controls_shrink_before_dropping_and_never_overlap_menus() {
    let chrome = Chrome::new(96);
    let menu_edge = chrome.menu_rects()[6].1.right;

    // Wide window preserves full ideal widths.
    let (upd, parse, fmt, lang) = chrome.right_controls(900, true, true, true, true);
    let (upd, parse, fmt, lang) = (upd.unwrap(), parse.unwrap(), fmt.unwrap(), lang.unwrap());
    assert_eq!(lang.right - lang.left, 96);
    assert_eq!(fmt.right - fmt.left, 64);
    assert_eq!(parse.right - parse.left, 134);
    assert_eq!(upd.right - upd.left, 98);
    assert!(
        upd.left > menu_edge
            && upd.right < parse.left
            && parse.right < fmt.left
            && fmt.right < lang.left
    );

    // Medium-narrow width (620px) keeps all three pills visible by shrinking parse instead of dropping it.
    let (_, parse_m, fmt_m, lang_m) = chrome.right_controls(620, true, true, false, true);
    let (parse_m, fmt_m, lang_m) = (parse_m.unwrap(), fmt_m.unwrap(), lang_m.unwrap());
    assert!(parse_m.right - parse_m.left < 134 && parse_m.right - parse_m.left >= 68);
    assert!(parse_m.left > menu_edge && parse_m.right < fmt_m.left && fmt_m.right < lang_m.left);

    // Very narrow width never overlaps the menu bar.
    for width in [200, 350, 420, 480] {
        let (u, p, f, l) = chrome.right_controls(width, true, true, true, true);
        for rect in [u, p, f, l].into_iter().flatten() {
            assert!(
                rect.left >= menu_edge,
                "overlap at width {width}: left={} menu_edge={menu_edge}",
                rect.left
            );
            assert!(rect.right <= width);
        }
    }
}

#[test]
fn find_panel_layout_wraps_cleanly_at_narrow_widths_and_high_dpi() {
    for dpi in [96, 144] {
        let chrome = Chrome::new(dpi);
        let wide_w = chrome.scale(900);
        let wide = chrome.find_panel_layout(wide_w, 66, true, true, false);
        assert_eq!(wide.query.top, wide.match_case.top);
        assert!(wide.query.right <= wide.clear_query.left);
        assert!(wide.find_all.right <= wide.hide.left);
        assert_eq!(wide.height, chrome.scale(78));

        for raw_w in [260, 380, 480] {
            let w = chrome.scale(raw_w);
            let compact = chrome.find_panel_layout(w, 66, true, true, false);
            assert!(compact.query.right - compact.query.left >= chrome.scale(100));
            assert!(compact.query.right <= compact.hide.left);
            assert!(compact.match_case.top > compact.query.top);
            assert!(compact.find.right <= compact.find_all.left);
            assert!(compact.find_all.right <= w);
            assert!(compact.replace.right <= compact.all.left);
            assert!(compact.all.right <= w);
            assert!(compact.height >= compact.all.bottom - 66);
        }
    }
}
