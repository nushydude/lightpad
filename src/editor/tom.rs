use std::ptr::{null, null_mut};
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Gdi::InvalidateRect,
    UI::WindowsAndMessaging::{GWL_STYLE, GetWindowLongW, WM_SETREDRAW, WS_VISIBLE},
};

use crate::highlight::HighlightSpan;

use super::{GET_EVENT_MASK, GET_OLE_INTERFACE, SET_EVENT_MASK, message, with_state};
pub(super) const TOM_SUSPEND: i32 = -9_999_995;
pub(super) const TOM_RESUME: i32 = -9_999_994;
pub(super) const ENM_CHANGE: isize = 0x0000_0001;
pub(super) const ENM_SCROLL: isize = 0x0000_0004;
pub(super) const ENM_SELCHANGE: isize = 0x0008_0000;
pub(super) const BASE_EVENT_MASK: isize = ENM_CHANGE | ENM_SCROLL | ENM_SELCHANGE;

#[repr(C)]
pub(super) struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

// IID_ITextDocument = {8CC497C0-A1DF-11CE-8098-00AA0047BE5D}
pub(super) const IID_ITEXTDOCUMENT: Guid = Guid {
    data1: 0x8CC4_97C0,
    data2: 0xA1DF,
    data3: 0x11CE,
    data4: [0x80, 0x98, 0x00, 0xAA, 0x00, 0x47, 0xBE, 0x5D],
};

/// Owned COM interface pointer that releases itself on drop.
pub(super) struct ComPtr(*mut *const usize);

impl ComPtr {
    /// Reads a vtable entry as a typed function pointer.
    unsafe fn vtbl<F>(&self, slot: usize) -> F {
        const { assert!(size_of::<F>() == size_of::<usize>()) };
        unsafe { std::mem::transmute_copy(&*(*self.0).add(slot)) }
    }
}

impl Drop for ComPtr {
    fn drop(&mut self) {
        unsafe {
            let release: unsafe extern "system" fn(*mut *const usize) -> u32 = self.vtbl(2);
            release(self.0);
        }
    }
}

pub(super) struct TextDocument(ComPtr);
pub(super) struct TextRangeCom(ComPtr);
pub(super) struct TextFontCom(ComPtr);

impl TextDocument {
    pub(super) fn acquire(control: HWND) -> Option<Self> {
        let mut raw_ole: *mut *const usize = null_mut();
        if message(
            control,
            GET_OLE_INTERFACE,
            0,
            &mut raw_ole as *mut _ as isize,
        ) == 0
            || raw_ole.is_null()
        {
            return None;
        }
        let ole = ComPtr(raw_ole);
        unsafe {
            let qi: unsafe extern "system" fn(
                *mut *const usize,
                *const Guid,
                *mut *mut *const usize,
            ) -> i32 = ole.vtbl(0);
            let mut doc: *mut *const usize = null_mut();
            let hr = qi(ole.0, &IID_ITEXTDOCUMENT, &mut doc);
            (hr >= 0 && !doc.is_null()).then(|| Self(ComPtr(doc)))
        }
    }

    pub(super) fn freeze(&self) {
        unsafe {
            let f: unsafe extern "system" fn(*mut *const usize, *mut i32) -> i32 = self.0.vtbl(18);
            let mut count = 0;
            let _ = f(self.0.0, &mut count);
        }
    }

    pub(super) fn unfreeze(&self) {
        unsafe {
            let f: unsafe extern "system" fn(*mut *const usize, *mut i32) -> i32 = self.0.vtbl(19);
            let mut count = 0;
            let _ = f(self.0.0, &mut count);
        }
    }

    pub(super) fn begin_edit_collection(&self) {
        unsafe {
            let f: unsafe extern "system" fn(*mut *const usize) -> i32 = self.0.vtbl(20);
            let _ = f(self.0.0);
        }
    }

    pub(super) fn end_edit_collection(&self) {
        unsafe {
            let f: unsafe extern "system" fn(*mut *const usize) -> i32 = self.0.vtbl(21);
            let _ = f(self.0.0);
        }
    }

    pub(super) fn undo(&self, count: i32) -> i32 {
        unsafe {
            let f: unsafe extern "system" fn(*mut *const usize, i32, *mut i32) -> i32 =
                self.0.vtbl(22);
            let mut prop = 0;
            f(self.0.0, count, &mut prop)
        }
    }

    pub(super) fn range(&self, start: i32, end: i32) -> Option<TextRangeCom> {
        unsafe {
            let f: unsafe extern "system" fn(
                *mut *const usize,
                i32,
                i32,
                *mut *mut *const usize,
            ) -> i32 = self.0.vtbl(24);
            let mut range: *mut *const usize = null_mut();
            (f(self.0.0, start, end, &mut range) >= 0 && !range.is_null())
                .then(|| TextRangeCom(ComPtr(range)))
        }
    }
}

impl TextRangeCom {
    pub(super) fn font(&self) -> Option<TextFontCom> {
        unsafe {
            let f: unsafe extern "system" fn(*mut *const usize, *mut *mut *const usize) -> i32 =
                self.0.vtbl(18);
            let mut font: *mut *const usize = null_mut();
            (f(self.0.0, &mut font) >= 0 && !font.is_null()).then(|| TextFontCom(ComPtr(font)))
        }
    }

    fn set_range(&self, start: i32, end: i32) -> bool {
        unsafe {
            let f: unsafe extern "system" fn(*mut *const usize, i32, i32) -> i32 = self.0.vtbl(28);
            f(self.0.0, start, end) >= 0
        }
    }
}

impl TextFontCom {
    pub(super) fn set_fore_color(&self, color: u32) {
        unsafe {
            let f: unsafe extern "system" fn(*mut *const usize, i32) -> i32 = self.0.vtbl(25);
            let _ = f(self.0.0, color as i32);
        }
    }

    #[cfg(test)]
    pub(super) fn fore_color(&self) -> u32 {
        unsafe {
            let f: unsafe extern "system" fn(*mut *const usize, *mut i32) -> i32 = self.0.vtbl(24);
            let mut color = 0;
            let _ = f(self.0.0, &mut color);
            color as u32
        }
    }
}

/// Groups several replacements into one undo step via `ITextDocument::BeginEditCollection`.
pub(super) struct EditCollection(TextDocument);

impl EditCollection {
    pub(super) fn begin(control: HWND) -> Option<Self> {
        let doc = TextDocument::acquire(control)?;
        doc.begin_edit_collection();
        Some(Self(doc))
    }
}

impl Drop for EditCollection {
    fn drop(&mut self) {
        self.0.end_edit_collection();
    }
}

pub(super) struct TomFreezeGuard(TextDocument);

impl TomFreezeGuard {
    pub(super) fn acquire(control: HWND) -> Option<Self> {
        let doc = TextDocument::acquire(control)?;
        doc.freeze();
        Some(Self(doc))
    }
}

impl Drop for TomFreezeGuard {
    fn drop(&mut self) {
        self.0.unfreeze();
    }
}

pub(super) struct TomFreezeUndoGuard(TextDocument);

impl TomFreezeUndoGuard {
    pub(super) fn acquire(control: HWND) -> Option<Self> {
        let doc = TextDocument::acquire(control)?;
        doc.freeze();
        let _ = doc.undo(TOM_SUSPEND);
        Some(Self(doc))
    }

    /// Colors through one `ITextRange`, which leaves the selection alone and is much faster than
    /// selecting each span.
    pub(super) fn color(&self, spans: &[HighlightSpan]) {
        let Some(range) = self.0.range(0, 0) else {
            return;
        };
        // The font follows the range when that moves.
        let Some(font) = range.font() else {
            return;
        };
        for span in spans {
            // A failed move would color the previous span; an empty range, the caret.
            if span.end_u16 > span.start_u16 && range.set_range(span.start_u16, span.end_u16) {
                font.set_fore_color(span.color);
            }
        }
    }
}

impl Drop for TomFreezeUndoGuard {
    fn drop(&mut self) {
        let _ = self.0.undo(TOM_RESUME);
        self.0.unfreeze();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum InvalidateOnDrop {
    #[default]
    None,
    Always(i32),
    IfShown,
}

impl InvalidateOnDrop {
    fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Always(a), Self::Always(b)) => Self::Always(a.max(b)),
            (Self::Always(a), _) | (_, Self::Always(a)) => Self::Always(a),
            (Self::IfShown, _) | (_, Self::IfShown) => Self::IfShown,
            (Self::None, Self::None) => Self::None,
        }
    }
}

/// Per-control reference-counted redraw/event suppression state so nested `RedrawEventGuard`s
/// never prematurely re-enable redraw or overwrite the outer guard's saved event mask.
#[derive(Default)]
pub(super) struct SuppressState {
    pub(super) event_depth: u32,
    pub(super) saved_event_mask: isize,
    pub(super) redraw_depth: u32,
    pub(super) redraw_was_shown: bool,
    pub(super) pending_invalidate: InvalidateOnDrop,
}

impl SuppressState {
    /// Records entering an event-suppression scope. Returns `true` when transitioning `0 -> 1`.
    fn acquire_events(&mut self, restore_mask: isize) -> bool {
        let first = self.event_depth == 0;
        if first {
            self.saved_event_mask = restore_mask;
        }
        self.event_depth = self.event_depth.saturating_add(1);
        first
    }

    /// Records leaving an event-suppression scope. Returns the mask to restore when hitting `0`.
    fn release_events(&mut self) -> Option<isize> {
        if self.event_depth == 0 {
            return None;
        }
        self.event_depth -= 1;
        (self.event_depth == 0).then_some(self.saved_event_mask)
    }

    /// Records entering a redraw-suppression scope. Returns `true` when redraw should be disabled.
    fn acquire_redraw(&mut self, shown: bool) -> bool {
        let first = self.redraw_depth == 0;
        if first {
            self.redraw_was_shown = shown;
            self.pending_invalidate = InvalidateOnDrop::None;
        }
        self.redraw_depth = self.redraw_depth.saturating_add(1);
        first && shown
    }

    /// Records leaving a redraw-suppression scope. Returns `(was_shown, invalidate)` when hitting `0`.
    fn release_redraw(&mut self, invalidate: InvalidateOnDrop) -> Option<(bool, InvalidateOnDrop)> {
        self.pending_invalidate = self.pending_invalidate.merge(invalidate);
        if self.redraw_depth == 0 {
            return None;
        }
        self.redraw_depth -= 1;
        if self.redraw_depth == 0 {
            let was_shown = std::mem::take(&mut self.redraw_was_shown);
            let inv = std::mem::replace(&mut self.pending_invalidate, InvalidateOnDrop::None);
            Some((was_shown, inv))
        } else {
            None
        }
    }
}

/// Suppresses RichEdit redraw and event notifications until dropped (or `restore_events` is called).
/// Leaves hidden controls untouched so resuming redraw never makes a background tab visible.
/// Refcounted in `EditSubclassState::suppress` so nested guards only restore when the outermost
/// guard releases.
pub(super) struct RedrawEventGuard {
    control: HWND,
    has_state: bool,
    fallback_mask: isize,
    events_suppressed: bool,
    shown: bool,
    invalidate: InvalidateOnDrop,
}

impl RedrawEventGuard {
    pub(super) fn suppress(control: HWND, invalidate: InvalidateOnDrop) -> Self {
        let mask = message(control, GET_EVENT_MASK, 0, 0);
        Self::suppress_with_restore_mask(control, mask, invalidate)
    }

    pub(super) fn suppress_with_restore_mask(
        control: HWND,
        restore_mask: isize,
        invalidate: InvalidateOnDrop,
    ) -> Self {
        let shown = unsafe { GetWindowLongW(control, GWL_STYLE) } as u32 & WS_VISIBLE != 0;
        let state_res = with_state(control, |state| {
            let disable_redraw = state.suppress.acquire_redraw(shown);
            let disable_events = state.suppress.acquire_events(restore_mask);
            (disable_redraw, disable_events)
        });
        let (has_state, disable_redraw, disable_events) = match state_res {
            Some((disable_redraw, disable_events)) => (true, disable_redraw, disable_events),
            None => (false, shown, true),
        };
        if disable_redraw {
            message(control, WM_SETREDRAW, 0, 0);
        }
        if disable_events {
            message(control, SET_EVENT_MASK, 0, 0);
        }
        Self {
            control,
            has_state,
            fallback_mask: restore_mask,
            events_suppressed: true,
            shown,
            invalidate,
        }
    }

    pub(super) fn restore_events(&mut self) {
        if !self.events_suppressed {
            return;
        }
        self.events_suppressed = false;
        let restore_mask = if self.has_state {
            with_state(self.control, |state| state.suppress.release_events()).flatten()
        } else {
            Some(self.fallback_mask)
        };
        if let Some(mask) = restore_mask {
            message(self.control, SET_EVENT_MASK, 0, mask);
        }
    }
}

impl Drop for RedrawEventGuard {
    fn drop(&mut self) {
        self.restore_events();
        let finish = if self.has_state {
            with_state(self.control, |state| {
                state.suppress.release_redraw(self.invalidate)
            })
            .flatten()
        } else {
            Some((self.shown, self.invalidate))
        };
        let Some((was_shown, invalidate)) = finish else {
            return;
        };
        if was_shown {
            message(self.control, WM_SETREDRAW, 1, 0);
        }
        match invalidate {
            InvalidateOnDrop::None => {}
            InvalidateOnDrop::Always(erase) => unsafe {
                InvalidateRect(self.control, null(), erase);
            },
            InvalidateOnDrop::IfShown if was_shown => unsafe {
                InvalidateRect(self.control, null(), 0);
            },
            InvalidateOnDrop::IfShown => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bl141_suppress_state_refcounts_nested_guards_and_early_event_restore() {
        let mut s = SuppressState::default();

        // Outer guard suppresses both redraw (shown) and events (mask 0x80005).
        assert!(s.acquire_redraw(true));
        assert!(s.acquire_events(0x80005));

        // Inner guard sees mask 0 and hidden=false, must keep outer's saved values.
        assert!(!s.acquire_redraw(false));
        assert!(!s.acquire_events(0));

        // Dropping inner guard must NOT re-enable redraw or events.
        assert_eq!(s.release_events(), None);
        assert_eq!(s.release_redraw(InvalidateOnDrop::Always(0)), None);

        // Dropping outer guard restores original mask, was_shown=true, and merged invalidate.
        assert_eq!(s.release_events(), Some(0x80005));
        assert_eq!(
            s.release_redraw(InvalidateOnDrop::IfShown),
            Some((true, InvalidateOnDrop::Always(0)))
        );

        // Early restore_events pattern (as in sync.rs): events re-enter while redraw stays off.
        assert!(s.acquire_redraw(true));
        assert!(s.acquire_events(0x111));
        assert_eq!(s.release_events(), Some(0x111));
        // Nested guard inside early-restored region toggles events without ending redraw.
        assert!(!s.acquire_redraw(true));
        assert!(s.acquire_events(0x222));
        assert_eq!(s.release_events(), Some(0x222));
        assert_eq!(s.release_redraw(InvalidateOnDrop::None), None);
        assert_eq!(
            s.release_redraw(InvalidateOnDrop::IfShown),
            Some((true, InvalidateOnDrop::IfShown))
        );

        // Extra release calls never underflow.
        assert_eq!(s.release_events(), None);
        assert_eq!(s.release_redraw(InvalidateOnDrop::None), None);
    }
}
