use std::{
    mem::{size_of, zeroed},
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{HINSTANCE, HWND, LPARAM, POINT, RECT, WPARAM},
    Graphics::Gdi::HFONT,
    UI::{Controls::*, WindowsAndMessaging::*},
};

#[cfg(test)]
use super::serialize_richedit_tests;
use super::{
    CharFormatW, EDIT_LIMIT, EX_LIMIT_TEXT, SCF_SELECTION, SET_CHAR_FORMAT, SET_EVENT_MASK,
    SET_TARGET, SET_TEXT_MODE, SET_UNDO_LIMIT, SET_ZOOM, Selection, TM_RICHTEXT, message,
    overlays::char_pos,
    scroll_pos, select, set_font, set_scroll_pos,
    tom::{InvalidateOnDrop, RedrawEventGuard, TomFreezeUndoGuard},
    zoom,
};

/// Feeds `units` to RichEdit as text only; `EM_SETTEXTEX` and `EM_REPLACESEL` would render a
/// string that starts with `{\rtf1` instead of keeping its source.
pub(super) fn stream_plain(control: HWND, units: &[u16], flags: usize) {
    let mut cursor = StreamCursor {
        bytes: unsafe { std::slice::from_raw_parts(units.as_ptr().cast(), size_of_val(units)) },
        pos: 0,
    };
    let mut stream = EditStream {
        cookie: &mut cursor as *mut StreamCursor<'_> as usize,
        error: 0,
        callback: stream_in_callback,
    };
    message(
        control,
        STREAM_IN,
        SF_TEXT | SF_UNICODE | flags,
        &mut stream as *mut EditStream as isize,
    );
}

// Markdown preview: a read-only RichEdit fed RTF by `markdown_preview::render`.

#[cfg(test)]
pub(super) const GET_CHAR_FORMAT: u32 = WM_USER + 58;
pub(super) const STREAM_IN: u32 = WM_USER + 73;
pub(super) const SF_TEXT: usize = 0x0001;
pub(super) const SF_RTF: usize = 0x0002;
pub(super) const SF_UNICODE: usize = 0x0010;
pub(super) const SFF_SELECTION: usize = 0x8000;
#[cfg(test)]
pub(super) const CFM_BOLD: u32 = 0x0001;
pub(super) const CFM_LINK: u32 = 0x0020;
pub(super) const ENM_LINK: isize = 0x0400_0000;
pub const EN_LINK: u32 = 0x070B;

#[repr(C, packed(4))]
pub(super) struct EditStream {
    cookie: usize,
    error: u32,
    callback: unsafe extern "system" fn(usize, *mut u8, i32, *mut i32) -> u32,
}

pub(super) struct StreamCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

unsafe extern "system" fn stream_in_callback(
    cookie: usize,
    buff: *mut u8,
    cb: i32,
    pcb: *mut i32,
) -> u32 {
    if cookie == 0 || buff.is_null() || pcb.is_null() || cb <= 0 {
        if !pcb.is_null() {
            unsafe { *pcb = 0 };
        }
        return 0;
    }
    let cursor = unsafe { &mut *(cookie as *mut StreamCursor<'_>) };
    let remaining = cursor.bytes.len().saturating_sub(cursor.pos);
    // An even count keeps UTF-16 units whole.
    let count = remaining.min(cb as usize & !1);
    if count > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(cursor.bytes.as_ptr().add(cursor.pos), buff, count);
        }
        cursor.pos += count;
    }
    unsafe { *pcb = count as i32 };
    0
}

/// `EN_LINK` notification payload.
#[repr(C, packed(4))]
pub struct EnLink {
    pub header: NMHDR,
    pub msg: u32,
    pub w: WPARAM,
    pub l: LPARAM,
    pub range: Selection,
}

pub fn create_preview(parent: HWND, instance: HINSTANCE, font: HFONT) -> HWND {
    #[cfg(test)]
    serialize_richedit_tests();
    let control = unsafe {
        CreateWindowExW(
            0,
            windows_sys::w!("RICHEDIT50W"),
            windows_sys::w!(""),
            WS_CHILD
                | WS_CLIPSIBLINGS
                | WS_VSCROLL
                | ES_MULTILINE as u32
                | ES_AUTOVSCROLL as u32
                | ES_READONLY as u32,
            0,
            0,
            0,
            0,
            parent,
            null_mut(),
            instance,
            null_mut(),
        )
    };
    if !control.is_null() {
        message(control, SET_TEXT_MODE, TM_RICHTEXT, 0);
        message(control, EX_LIMIT_TEXT, 0, EDIT_LIMIT as isize);
        message(control, SET_UNDO_LIMIT, 0, 0);
        message(control, SET_TARGET, 0, 0);
        message(control, SET_EVENT_MASK, 0, ENM_LINK);
        set_font(control, font);
    }
    control
}

/// Replaces the preview's contents with `rendered` (RTF), keeping scroll and zoom.
pub fn render_preview(control: HWND, rendered: &crate::markdown_preview::Rendered) {
    let scroll = scroll_pos(control);
    let current_zoom = zoom(control);
    let _guard = RedrawEventGuard::suppress_with_restore_mask(
        control,
        ENM_LINK,
        InvalidateOnDrop::Always(1),
    );
    message(control, EM_SETREADONLY, 0, 0);

    let mut cursor = StreamCursor {
        bytes: rendered.rtf.as_bytes(),
        pos: 0,
    };
    let mut stream = EditStream {
        cookie: &mut cursor as *mut StreamCursor<'_> as usize,
        error: 0,
        callback: stream_in_callback,
    };
    message(
        control,
        STREAM_IN,
        SF_RTF,
        &mut stream as *mut EditStream as isize,
    );

    if !rendered.links.is_empty() {
        let _tom = TomFreezeUndoGuard::acquire(control);
        // Apply only CFM_LINK so we never override RichEdit's automatic Unicode/emoji font
        // binding (`IMF_AUTOFONT`) or the RTF colors/sizes.
        let mut cf: CharFormatW = unsafe { zeroed() };
        cf.cb_size = size_of::<CharFormatW>() as u32;
        cf.dw_mask = CFM_LINK;
        cf.dw_effects = CFM_LINK;
        for link in &rendered.links {
            select(control, link.start as i32, link.end as i32, false);
            message(
                control,
                SET_CHAR_FORMAT,
                SCF_SELECTION,
                &cf as *const CharFormatW as isize,
            );
        }
        select(control, 0, 0, false);
    }

    if let Some(z) = current_zoom {
        if z != 100 {
            message(control, SET_ZOOM, z, 100);
        }
    }
    set_scroll_pos(control, scroll);
    message(control, EM_SETREADONLY, 1, 0);
}

/// Scrolls the preview so the UTF-16 offset `cp` sits near the top of the viewport.
pub fn scroll_preview_to(preview: HWND, cp: u32) {
    let scroll = scroll_pos(preview);
    let mut rect = RECT::default();
    message(preview, EM_GETRECT, 0, &mut rect as *mut RECT as isize);
    let y = (char_pos(preview, cp as usize).y - rect.top + scroll.y).max(0);
    set_scroll_pos(preview, POINT { x: 0, y });
}

/// Scrolls the preview so the block rendered from the editor's top visible line is at its top,
/// interpolating between block anchors.
pub fn sync_preview_scroll(edit: HWND, preview: HWND, anchors: &[crate::markdown_preview::Anchor]) {
    if anchors.is_empty() {
        return;
    }
    let first_visible = message(edit, EM_GETFIRSTVISIBLELINE, 0, 0).max(0) as usize;
    if first_visible == 0 {
        set_scroll_pos(preview, POINT { x: 0, y: 0 });
        return;
    }
    let top = message(edit, EM_LINEINDEX, first_visible, 0).max(0) as u32;
    let index = anchors
        .iter()
        .rposition(|anchor| anchor.source <= top)
        .unwrap_or(0);
    let scroll = scroll_pos(preview);
    let mut rect = RECT::default();
    message(preview, EM_GETRECT, 0, &mut rect as *mut RECT as isize);
    let doc_y = |cp: u32| char_pos(preview, cp as usize).y - rect.top + scroll.y;
    let here = anchors[index];
    let mut target = doc_y(here.preview) as f64;
    if let Some(next) = anchors.get(index + 1) {
        let span = next.source.saturating_sub(here.source).max(1) as f64;
        let fraction = (top.saturating_sub(here.source) as f64 / span).clamp(0.0, 1.0);
        target += (doc_y(next.preview) as f64 - target) * fraction;
    }
    set_scroll_pos(
        preview,
        POINT {
            x: 0,
            y: target.max(0.0).round() as i32,
        },
    );
}
