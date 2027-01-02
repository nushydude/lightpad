use std::mem::{size_of, zeroed};

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    VK_CONTROL, VK_DOWN, VK_INSERT, VK_LEFT, VK_RETURN, VK_SHIFT, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::WM_CHAR;

use super::super::cursors::{ClipboardAction, ClipboardCmd, classify_clipboard_cmd};
use super::super::preview::{CFM_BOLD, CFM_LINK, EditStream, GET_CHAR_FORMAT};
use super::super::{
    CharFormatW, EnLink, GetText, SCF_SELECTION, can_undo, ctrl_alt_types_text, is_altgr_text,
    is_format_shortcut, is_read_only, is_rich_paste, is_typed_text, load, message, render_preview,
    select, text, text_prefix,
};
use super::{TestHost, press};

#[test]
fn char_format_struct_matches_win32_layout() {
    assert_eq!(size_of::<CharFormatW>(), 92);
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(size_of::<EditStream>(), 20);
        assert_eq!(size_of::<GetText>(), 28);
        assert_eq!(size_of::<EnLink>(), 52);
        assert_eq!(std::mem::offset_of!(EnLink, range), 44);
    }
    #[cfg(target_pointer_width = "32")]
    {
        assert_eq!(size_of::<EditStream>(), 12);
        assert_eq!(size_of::<GetText>(), 20);
        assert_eq!(size_of::<EnLink>(), 32);
        assert_eq!(std::mem::offset_of!(EnLink, range), 24);
    }
}

#[test]
fn preview_renders_markdown_with_formatting_and_links() {
    let host = TestHost::new();
    let preview = host.preview();
    let preview = preview.hwnd();
    let md = "# 🔄 Title\n\n---\n\n| Col1 | Col2 |\n|---|---|\n| | [cell](https://cell.example) |\n\n> Quoted\n\n```rust\nlet x = 1;\n```\n\nSee [site](https://example.com)!\n";
    let rendered = crate::markdown_preview::render(md, Default::default());
    render_preview(preview, &rendered);

    let body = text(preview);
    assert!(body.contains("Title"));
    assert!(body.contains("cell"));
    assert!(body.contains("Quoted"));
    assert!(body.contains("let x = 1;"));
    assert!(body.contains("See site!"));

    let mut cf: CharFormatW = unsafe { zeroed() };
    cf.cb_size = size_of::<CharFormatW>() as u32;
    // H1 starts at cp 2 (after `\trowd`).
    select(preview, 2, 10, false);
    message(
        preview,
        GET_CHAR_FORMAT,
        SCF_SELECTION,
        &mut cf as *mut _ as isize,
    );
    assert_ne!(cf.dw_effects & CFM_BOLD, 0);

    // Verify every recorded link has CFM_LINK on its exact character range and NOT before/after.
    assert_eq!(rendered.links.len(), 2);
    for link in &rendered.links {
        let mut range_cf: CharFormatW = unsafe { zeroed() };
        range_cf.cb_size = size_of::<CharFormatW>() as u32;
        select(preview, link.start as i32, link.end as i32, false);
        message(
            preview,
            GET_CHAR_FORMAT,
            SCF_SELECTION,
            &mut range_cf as *mut _ as isize,
        );
        assert_ne!(
            range_cf.dw_effects & CFM_LINK,
            0,
            "missing link on {}",
            link.url
        );

        let mut after_cf: CharFormatW = unsafe { zeroed() };
        after_cf.cb_size = size_of::<CharFormatW>() as u32;
        select(preview, link.end as i32, link.end as i32 + 1, false);
        message(
            preview,
            GET_CHAR_FORMAT,
            SCF_SELECTION,
            &mut after_cf as *mut _ as isize,
        );
        assert_eq!(
            after_cf.dw_effects & CFM_LINK,
            0,
            "link leaked past {}",
            link.url
        );
    }
    assert!(is_read_only(preview));
}

#[test]
fn altgr_is_text_only_when_the_right_alt_key_types_something() {
    assert!(is_altgr_text(true, true, true, true));
    assert!(!is_altgr_text(true, true, false, true), "left Ctrl+Alt");
    assert!(!is_altgr_text(true, true, true, false), "no character");
    assert!(!is_altgr_text(true, false, false, true), "Ctrl only");
    assert!(!is_altgr_text(false, true, true, true), "Alt only");

    assert!(is_typed_text(1, b'[' as u16));
    assert!(is_typed_text(-1, 0), "dead key");
    assert!(!is_typed_text(0, 0), "no mapping");
    assert!(!is_typed_text(1, 0x06), "control code");
    // Arrow keys type nothing on any layout, so Ctrl+Alt+Up/Down keep working.
    assert!(!ctrl_alt_types_text(VK_UP) && !ctrl_alt_types_text(VK_DOWN));
}

#[test]
fn paste_and_format_keys_are_classified() {
    // Ctrl+Shift+V pastes at every caret too (BL-079).
    for shift in [false, true] {
        assert_eq!(
            classify_clipboard_cmd(
                windows_sys::Win32::UI::WindowsAndMessaging::WM_KEYDOWN,
                b'V' as usize,
                true,
                shift,
                false
            ),
            Some(ClipboardCmd {
                action: ClipboardAction::Paste,
                swallow_char: true,
            })
        );
    }
    let v = b'V' as u16;
    assert!(is_rich_paste(VK_INSERT, false, true, false));
    assert!(is_rich_paste(v, true, false, false) && is_rich_paste(v, true, true, false));
    assert!(!is_rich_paste(VK_INSERT, true, false, false), "copy");
    assert!(!is_rich_paste(v, true, false, true), "Ctrl+Alt");
    assert!(!is_rich_paste(v, false, true, false), "typing");
    for key in "ACVXYZ".bytes() {
        assert!(!is_format_shortcut(key as u16, true, false, false));
    }
    assert!(
        is_format_shortcut(b'A' as u16, true, true, false),
        "all caps"
    );
    assert!(is_format_shortcut(b'E' as u16, true, false, false));
    assert!(!is_format_shortcut(b'E' as u16, true, false, true), "AltGr");
    assert!(!is_format_shortcut(b'E' as u16, false, false, false));
    assert!(!is_format_shortcut(VK_LEFT, true, false, false));
}

#[test]
fn shift_enter_inserts_an_ordinary_line_break() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    load(edit, "ab\n  cd", false);
    select(edit, 1, 1, false);
    press(edit, &[VK_SHIFT], VK_RETURN);
    assert_eq!(text(edit), "a\nb\n  cd");
    message(edit, super::super::EM_UNDO, 0, 0);
    assert_eq!(text(edit), "ab\n  cd");
    select(edit, 6, 6, false);
    press(edit, &[VK_SHIFT], VK_RETURN);
    assert_eq!(text(edit), "ab\n  c\n  d");
    load(edit, "ab", true);
    press(edit, &[VK_SHIFT], VK_RETURN);
    assert_eq!(text(edit), "ab");
}

#[test]
fn formatting_shortcuts_change_nothing() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    for shift in [false, true] {
        for key in "BDEFGHIJKLMNOPQRSTUVW125\u{BB}".chars() {
            if key == 'V' || (shift && key.is_ascii_digit()) {
                continue;
            }
            load(edit, "one two\nthree", false);
            select(edit, 1, 5, false);
            let mods: &[u16] = if shift {
                &[VK_CONTROL, VK_SHIFT]
            } else {
                &[VK_CONTROL]
            };
            press(edit, mods, key as u16);
            assert_eq!(text(edit), "one two\nthree", "{key:?} shift={shift}");
            assert!(!can_undo(edit), "{key:?} shift={shift}");
            message(edit, WM_CHAR, 'z' as usize, 1);
            assert_eq!(text(edit), "ozwo\nthree", "{key:?} shift={shift}");
        }
    }
}

#[test]
fn text_prefix_reads_bounded_utf16_range() {
    let host = TestHost::new();
    let edit = host.edit();
    let edit = edit.hwnd();
    load(edit, "hello 😀\nworld", false);
    assert_eq!(text_prefix(edit, 5), "hello");
    assert_eq!(text_prefix(edit, 64), "hello 😀\nworld");
}
