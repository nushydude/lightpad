//! Minimal UI Automation `ITextProvider` / `ITextRangeProvider` COM provider independent of
//! RichEdit, following the hand-written vtable style of `src/accessibility.rs`.

#![allow(non_upper_case_globals)]

use std::{
    ffi::c_void,
    ptr::null_mut,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

use windows_sys::{
    Win32::{
        Foundation::{
            E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, HWND, LPARAM,
            LRESULT, S_OK, SysAllocStringLen, WPARAM,
        },
        UI::Accessibility::*,
    },
    core::{BSTR, GUID, HRESULT},
};

#[link(name = "oleaut32")]
unsafe extern "system" {
    fn SafeArrayCreateVector(kind: u16, first: i32, count: u32) -> *mut c_void;
    fn SafeArrayDestroy(array: *mut c_void) -> HRESULT;
    fn SafeArrayPutElement(array: *mut c_void, index: *const i32, value: *const c_void) -> HRESULT;
    fn SysStringLen(bstr: BSTR) -> u32;
}

const VT_EMPTY: u16 = 0;
const VT_I4: u16 = 3;
const VT_R8: u16 = 5;
const VT_BSTR: u16 = 8;
const VT_BOOL: u16 = 11;
const VT_UNKNOWN: u16 = 13;
const VARIANT_TRUE: usize = 0xFFFF;

#[repr(C)]
pub struct Variant {
    pub kind: u16,
    pub reserved: [u16; 3],
    pub value: usize,
    pub rest: usize,
}

impl Variant {
    const EMPTY: Self = Self::new(VT_EMPTY, 0);

    const fn new(kind: u16, value: usize) -> Self {
        Self {
            kind,
            reserved: [0; 3],
            value,
            rest: 0,
        }
    }

    fn number(v: i32) -> Self {
        Self::new(VT_I4, v as u32 as usize)
    }

    fn text(v: &str) -> Self {
        Self::new(VT_BSTR, alloc_bstr(v) as usize)
    }

    fn bool(v: bool) -> Self {
        Self::new(VT_BOOL, if v { VARIANT_TRUE } else { 0 })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UiaPoint {
    pub x: f64,
    pub y: f64,
}

/// Shared text snapshot queried by UIA providers (works off-thread and in headless tests).
#[derive(Clone, Debug, Default)]
pub struct TextSnapshot {
    pub utf16: Vec<u16>,
    pub sel_start: usize,
    pub sel_end: usize,
    pub visible_start: usize,
    pub visible_end: usize,
    pub name: String,
}

impl TextSnapshot {
    pub fn from_str(text: &str) -> Self {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        let len = utf16.len();
        Self {
            utf16,
            sel_start: 0,
            sel_end: 0,
            visible_start: 0,
            visible_end: len,
            name: "Lightpad Engine Spike Document".into(),
        }
    }
}

/// Pure UTF-16 text-range model backing `ITextRangeProvider` (fully unit-testable).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextRange {
    pub start: usize,
    pub end: usize,
}

impl TextRange {
    pub fn new(start: usize, end: usize, doc_len: usize) -> Self {
        let s = start.min(doc_len);
        let e = end.min(doc_len);
        if s <= e {
            Self { start: s, end: e }
        } else {
            Self { start: e, end: s }
        }
    }

    pub fn text(&self, utf16: &[u16], max_len: i32) -> Vec<u16> {
        let s = self.start.min(utf16.len());
        let e = self.end.min(utf16.len());
        let slice = &utf16[s..e];
        if max_len < 0 || (max_len as usize) >= slice.len() {
            slice.to_vec()
        } else {
            let mut take = max_len as usize;
            // Avoid splitting a UTF-16 surrogate pair at the truncation boundary.
            if take > 0 && is_high_surrogate(slice[take - 1]) {
                take -= 1;
            }
            slice[..take].to_vec()
        }
    }

    pub fn compare_endpoints(
        &self,
        endpoint: TextPatternRangeEndpoint,
        other: &Self,
        other_endpoint: TextPatternRangeEndpoint,
    ) -> i32 {
        let a = if endpoint == TextPatternRangeEndpoint_Start {
            self.start
        } else {
            self.end
        };
        let b = if other_endpoint == TextPatternRangeEndpoint_Start {
            other.start
        } else {
            other.end
        };
        a.cmp(&b) as i32
    }

    pub fn expand_to_enclosing_unit(&mut self, unit: TextUnit, utf16: &[u16]) {
        let len = utf16.len();
        self.start = self.start.min(len);
        self.end = self.end.min(len);
        match unit {
            TextUnit_Character => {
                if self.start < len {
                    let s = align_char_start(utf16, self.start);
                    let e = step_char_forward(utf16, s);
                    self.start = s;
                    self.end = e;
                }
            }
            TextUnit_Word => {
                let s = word_start(utf16, self.start);
                let anchor = if self.end > self.start {
                    self.end - 1
                } else {
                    self.start
                };
                let e = word_end(utf16, anchor);
                self.start = s;
                self.end = e.max(s);
            }
            TextUnit_Line | TextUnit_Paragraph => {
                self.start = line_start(utf16, self.start);
                self.end = line_end_inclusive(utf16, self.end);
            }
            TextUnit_Document | TextUnit_Page | TextUnit_Format => {
                self.start = 0;
                self.end = len;
            }
            _ => {}
        }
    }

    pub fn move_endpoint_by_unit(
        &mut self,
        endpoint: TextPatternRangeEndpoint,
        unit: TextUnit,
        count: i32,
        utf16: &[u16],
    ) -> i32 {
        let current = if endpoint == TextPatternRangeEndpoint_Start {
            self.start
        } else {
            self.end
        };
        let (next, moved) = move_pos_by_unit(utf16, current, unit, count);
        if endpoint == TextPatternRangeEndpoint_Start {
            self.start = next;
            if self.end < self.start {
                self.end = self.start;
            }
        } else {
            self.end = next;
            if self.start > self.end {
                self.start = self.end;
            }
        }
        moved
    }

    pub fn move_range(&mut self, unit: TextUnit, count: i32, utf16: &[u16]) -> i32 {
        if count == 0 {
            return 0;
        }
        let (next, moved) = move_pos_by_unit(utf16, self.start, unit, count);
        self.start = next;
        self.end = next;
        moved
    }

    pub fn find_text(
        &self,
        utf16: &[u16],
        needle: &[u16],
        backward: bool,
        ignore_case: bool,
    ) -> Option<Self> {
        if needle.is_empty() {
            return None;
        }
        let s = self.start.min(utf16.len());
        let e = self.end.min(utf16.len());
        if e - s < needle.len() {
            return None;
        }
        let eq = |a: u16, b: u16| {
            if ignore_case {
                ascii_lower_u16(a) == ascii_lower_u16(b)
            } else {
                a == b
            }
        };
        let matches_at = |idx: usize| {
            needle
                .iter()
                .enumerate()
                .all(|(k, &n)| eq(utf16[idx + k], n))
        };
        let last_start = e - needle.len();
        if backward {
            (s..=last_start)
                .rev()
                .find(|&idx| matches_at(idx))
                .map(|idx| Self {
                    start: idx,
                    end: idx + needle.len(),
                })
        } else {
            (s..=last_start)
                .find(|&idx| matches_at(idx))
                .map(|idx| Self {
                    start: idx,
                    end: idx + needle.len(),
                })
        }
    }
}

fn ascii_lower_u16(u: u16) -> u16 {
    if (b'A' as u16..=b'Z' as u16).contains(&u) {
        u + 32
    } else {
        u
    }
}

fn is_high_surrogate(u: u16) -> bool {
    (0xD800..=0xDBFF).contains(&u)
}

fn is_low_surrogate(u: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&u)
}

fn align_char_start(utf16: &[u16], pos: usize) -> usize {
    let p = pos.min(utf16.len());
    if p > 0 && p < utf16.len() && is_low_surrogate(utf16[p]) && is_high_surrogate(utf16[p - 1]) {
        p - 1
    } else {
        p
    }
}

fn step_char_forward(utf16: &[u16], pos: usize) -> usize {
    if pos >= utf16.len() {
        return utf16.len();
    }
    if is_high_surrogate(utf16[pos]) && pos + 1 < utf16.len() && is_low_surrogate(utf16[pos + 1]) {
        pos + 2
    } else {
        pos + 1
    }
}

fn step_char_backward(utf16: &[u16], pos: usize) -> usize {
    if pos == 0 {
        return 0;
    }
    let p = pos.min(utf16.len());
    if p >= 2 && is_low_surrogate(utf16[p - 1]) && is_high_surrogate(utf16[p - 2]) {
        p - 2
    } else {
        p - 1
    }
}

fn is_word_unit(u: u16) -> bool {
    if u < 128 {
        let b = u as u8;
        b.is_ascii_alphanumeric() || b == b'_'
    } else {
        true
    }
}

fn word_start(utf16: &[u16], pos: usize) -> usize {
    let mut i = pos.min(utf16.len());
    if i >= utf16.len() {
        return utf16.len();
    }
    let target = is_word_unit(utf16[i]);
    while i > 0 && is_word_unit(utf16[i - 1]) == target {
        i -= 1;
    }
    i
}

fn word_end(utf16: &[u16], pos: usize) -> usize {
    let mut i = pos.min(utf16.len());
    if i >= utf16.len() {
        return utf16.len();
    }
    let target = is_word_unit(utf16[i]);
    while i < utf16.len() && is_word_unit(utf16[i]) == target {
        i += 1;
    }
    i
}

fn line_start(utf16: &[u16], pos: usize) -> usize {
    let mut i = pos.min(utf16.len());
    while i > 0 && utf16[i - 1] != b'\n' as u16 {
        i -= 1;
    }
    i
}

fn line_end_inclusive(utf16: &[u16], pos: usize) -> usize {
    let mut i = pos.min(utf16.len());
    while i < utf16.len() {
        let ch = utf16[i];
        i += 1;
        if ch == b'\n' as u16 {
            break;
        }
    }
    i
}

fn move_pos_by_unit(utf16: &[u16], pos: usize, unit: TextUnit, count: i32) -> (usize, i32) {
    let mut cur = pos.min(utf16.len());
    let mut moved = 0i32;
    let forward = count > 0;
    let steps = count.unsigned_abs();
    match unit {
        TextUnit_Character => {
            for _ in 0..steps {
                let next = if forward {
                    step_char_forward(utf16, cur)
                } else {
                    step_char_backward(utf16, cur)
                };
                if next == cur {
                    break;
                }
                cur = next;
                moved += if forward { 1 } else { -1 };
            }
        }
        TextUnit_Word => {
            for _ in 0..steps {
                let next = if forward {
                    let mut i = word_end(utf16, cur);
                    while i < utf16.len() && utf16[i] == b' ' as u16 {
                        i += 1;
                    }
                    i
                } else if cur == 0 {
                    0
                } else {
                    let mut i = cur;
                    while i > 0 && utf16[i - 1] == b' ' as u16 {
                        i -= 1;
                    }
                    if i == 0 { 0 } else { word_start(utf16, i - 1) }
                };
                if next == cur {
                    break;
                }
                cur = next;
                moved += if forward { 1 } else { -1 };
            }
        }
        TextUnit_Line | TextUnit_Paragraph => {
            for _ in 0..steps {
                let next = if forward {
                    line_end_inclusive(utf16, cur)
                } else {
                    let start = line_start(utf16, cur);
                    if start < cur {
                        start
                    } else if start == 0 {
                        0
                    } else {
                        line_start(utf16, start - 1)
                    }
                };
                if next == cur {
                    break;
                }
                cur = next;
                moved += if forward { 1 } else { -1 };
            }
        }
        TextUnit_Document | TextUnit_Page => {
            let next = if forward { utf16.len() } else { 0 };
            if next != cur {
                cur = next;
                moved = if forward { 1 } else { -1 };
            }
        }
        _ => {}
    }
    (cur, moved)
}

fn alloc_bstr(s: &str) -> BSTR {
    let units: Vec<u16> = s.encode_utf16().collect();
    unsafe { SysAllocStringLen(units.as_ptr(), units.len() as u32) }
}

fn alloc_bstr_utf16(units: &[u16]) -> BSTR {
    unsafe { SysAllocStringLen(units.as_ptr(), units.len() as u32) }
}

macro_rules! check_out {
    ($out:expr) => {
        if $out.is_null() {
            return E_POINTER;
        }
    };
}

type This = *mut *const c_void;

const IID_UNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IID_RAW_SIMPLE: GUID = GUID::from_u128(0xd6dd68d1_86fd_4332_8666_9abedea2d24c);
const IID_TEXT_PROVIDER: GUID = GUID::from_u128(0x3589c92c_63f3_4367_99bb_ada653b77cf2);
const IID_TEXT_RANGE_PROVIDER: GUID = GUID::from_u128(0x5347ad7b_c355_46f8_aff5_909033582f63);

const DOC_SIMPLE: usize = 0;
const DOC_TEXT: usize = 1;

fn same_guid(a: &GUID, b: &GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

#[repr(C)]
struct UnknownVtbl {
    query_interface: unsafe extern "system" fn(This, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(This) -> u32,
    release: unsafe extern "system" fn(This) -> u32,
}

#[repr(C)]
struct SimpleVtbl {
    unknown: UnknownVtbl,
    options: unsafe extern "system" fn(This, *mut ProviderOptions) -> HRESULT,
    pattern: unsafe extern "system" fn(This, UIA_PATTERN_ID, *mut *mut c_void) -> HRESULT,
    property: unsafe extern "system" fn(This, UIA_PROPERTY_ID, *mut Variant) -> HRESULT,
    host: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
}

/// Verified slot-for-slot against Windows SDK 10.0.26100.0 `UIAutomationCore.h`.
#[repr(C)]
struct TextProviderVtbl {
    unknown: UnknownVtbl,
    get_selection: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
    get_visible_ranges: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
    range_from_child: unsafe extern "system" fn(This, *mut c_void, *mut *mut c_void) -> HRESULT,
    range_from_point: unsafe extern "system" fn(This, UiaPoint, *mut *mut c_void) -> HRESULT,
    get_document_range: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
    get_supported_text_selection:
        unsafe extern "system" fn(This, *mut SupportedTextSelection) -> HRESULT,
}

/// Verified slot-for-slot against Windows SDK 10.0.26100.0 `UIAutomationCore.h`.
#[repr(C)]
struct TextRangeProviderVtbl {
    unknown: UnknownVtbl,
    clone: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
    compare: unsafe extern "system" fn(This, *mut c_void, *mut i32) -> HRESULT,
    compare_endpoints: unsafe extern "system" fn(
        This,
        TextPatternRangeEndpoint,
        *mut c_void,
        TextPatternRangeEndpoint,
        *mut i32,
    ) -> HRESULT,
    expand_to_enclosing_unit: unsafe extern "system" fn(This, TextUnit) -> HRESULT,
    find_attribute: unsafe extern "system" fn(This, i32, Variant, i32, *mut *mut c_void) -> HRESULT,
    find_text: unsafe extern "system" fn(This, BSTR, i32, i32, *mut *mut c_void) -> HRESULT,
    get_attribute_value: unsafe extern "system" fn(This, i32, *mut Variant) -> HRESULT,
    get_bounding_rectangles: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
    get_enclosing_element: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
    get_text: unsafe extern "system" fn(This, i32, *mut BSTR) -> HRESULT,
    move_range: unsafe extern "system" fn(This, TextUnit, i32, *mut i32) -> HRESULT,
    move_endpoint_by_unit: unsafe extern "system" fn(
        This,
        TextPatternRangeEndpoint,
        TextUnit,
        i32,
        *mut i32,
    ) -> HRESULT,
    move_endpoint_by_range: unsafe extern "system" fn(
        This,
        TextPatternRangeEndpoint,
        *mut c_void,
        TextPatternRangeEndpoint,
    ) -> HRESULT,
    select: unsafe extern "system" fn(This) -> HRESULT,
    add_to_selection: unsafe extern "system" fn(This) -> HRESULT,
    remove_from_selection: unsafe extern "system" fn(This) -> HRESULT,
    scroll_into_view: unsafe extern "system" fn(This, i32) -> HRESULT,
    get_children: unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT,
}

#[repr(C)]
pub struct DocumentProvider {
    tables: [*const c_void; 2],
    refs: AtomicU32,
    hwnd: usize,
    snapshot: Arc<Mutex<TextSnapshot>>,
}

#[repr(C)]
pub struct TextRangeProvider {
    vtbl: *const TextRangeProviderVtbl,
    refs: AtomicU32,
    hwnd: usize,
    snapshot: Arc<Mutex<TextSnapshot>>,
    range: Mutex<TextRange>,
}

const fn doc_unknown<const N: usize>() -> UnknownVtbl {
    UnknownVtbl {
        query_interface: doc_qi::<N>,
        add_ref: doc_add_ref::<N>,
        release: doc_release::<N>,
    }
}

static SIMPLE_VTBL: SimpleVtbl = SimpleVtbl {
    unknown: doc_unknown::<DOC_SIMPLE>(),
    options: doc_options,
    pattern: doc_pattern,
    property: doc_property,
    host: doc_host,
};

static TEXT_VTBL: TextProviderVtbl = TextProviderVtbl {
    unknown: doc_unknown::<DOC_TEXT>(),
    get_selection: text_get_selection,
    get_visible_ranges: text_get_visible_ranges,
    range_from_child: text_range_from_child,
    range_from_point: text_range_from_point,
    get_document_range: text_get_document_range,
    get_supported_text_selection: text_get_supported_selection,
};

static RANGE_VTBL: TextRangeProviderVtbl = TextRangeProviderVtbl {
    unknown: UnknownVtbl {
        query_interface: range_qi,
        add_ref: range_add_ref,
        release: range_release,
    },
    clone: range_clone,
    compare: range_compare,
    compare_endpoints: range_compare_endpoints,
    expand_to_enclosing_unit: range_expand,
    find_attribute: range_find_attribute,
    find_text: range_find_text,
    get_attribute_value: range_get_attribute_value,
    get_bounding_rectangles: range_get_bounding_rectangles,
    get_enclosing_element: range_get_enclosing_element,
    get_text: range_get_text,
    move_range: range_move,
    move_endpoint_by_unit: range_move_endpoint_by_unit,
    move_endpoint_by_range: range_move_endpoint_by_range,
    select: range_select,
    add_to_selection: range_not_impl,
    remove_from_selection: range_not_impl,
    scroll_into_view: range_scroll_into_view,
    get_children: range_get_children,
};

impl DocumentProvider {
    pub fn create(hwnd: HWND, snapshot: Arc<Mutex<TextSnapshot>>) -> *mut c_void {
        Box::into_raw(Box::new(Self {
            tables: [&raw const SIMPLE_VTBL as _, &raw const TEXT_VTBL as _],
            refs: AtomicU32::new(1),
            hwnd: hwnd as usize,
            snapshot,
        })) as *mut c_void
    }

    unsafe fn of<'a, const N: usize>(this: This) -> &'a Self {
        unsafe { &*(this.sub(N) as *const Self) }
    }
}

impl TextRangeProvider {
    fn create(hwnd: usize, snapshot: Arc<Mutex<TextSnapshot>>, range: TextRange) -> *mut c_void {
        Box::into_raw(Box::new(Self {
            vtbl: &raw const RANGE_VTBL,
            refs: AtomicU32::new(1),
            hwnd,
            snapshot,
            range: Mutex::new(range),
        })) as *mut c_void
    }

    unsafe fn of<'a>(this: This) -> &'a Self {
        unsafe { &*(this as *const Self) }
    }

    unsafe fn checked_of<'a>(other: *mut c_void) -> Option<&'a Self> {
        if other.is_null() {
            return None;
        }
        let vtbl = unsafe { *(other as This) };
        if vtbl == (&raw const RANGE_VTBL as *const c_void) {
            Some(unsafe { &*(other as *const Self) })
        } else {
            None
        }
    }
}

/// Answers `WM_GETOBJECT` for `UiaRootObjectId` independently of RichEdit.
pub fn answer_wm_getobject(
    hwnd: HWND,
    wparam: WPARAM,
    lparam: LPARAM,
    snapshot: Arc<Mutex<TextSnapshot>>,
) -> Option<LRESULT> {
    if lparam as i32 != UiaRootObjectId {
        return None;
    }
    let provider = DocumentProvider::create(hwnd, snapshot);
    let result = unsafe { UiaReturnRawElementProvider(hwnd, wparam, lparam, provider) };
    unsafe { doc_release::<DOC_SIMPLE>(provider as This) };
    Some(result)
}

unsafe fn single_range_safearray(range_ptr: *mut c_void) -> Result<*mut c_void, HRESULT> {
    let arr = unsafe { SafeArrayCreateVector(VT_UNKNOWN, 0, 1) };
    if arr.is_null() {
        return Err(E_OUTOFMEMORY);
    }
    let idx = 0i32;
    let hr = unsafe { SafeArrayPutElement(arr, &idx, range_ptr) };
    if hr < 0 {
        unsafe { SafeArrayDestroy(arr) };
        return Err(hr);
    }
    Ok(arr)
}

unsafe extern "system" fn doc_qi<const N: usize>(
    this: This,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    check_out!(out);
    if riid.is_null() {
        unsafe { *out = null_mut() };
        return E_INVALIDARG;
    }
    unsafe {
        let g = &*riid;
        let slot = if same_guid(g, &IID_UNKNOWN) || same_guid(g, &IID_RAW_SIMPLE) {
            Some(DOC_SIMPLE)
        } else if same_guid(g, &IID_TEXT_PROVIDER) {
            Some(DOC_TEXT)
        } else {
            None
        };
        match slot {
            Some(s) => {
                DocumentProvider::of::<N>(this)
                    .refs
                    .fetch_add(1, Ordering::Relaxed);
                *out = this.sub(N).add(s) as *mut c_void;
                S_OK
            }
            None => {
                *out = null_mut();
                E_NOINTERFACE
            }
        }
    }
}

unsafe extern "system" fn doc_add_ref<const N: usize>(this: This) -> u32 {
    unsafe { DocumentProvider::of::<N>(this) }
        .refs
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn doc_release<const N: usize>(this: This) -> u32 {
    unsafe {
        let left = DocumentProvider::of::<N>(this)
            .refs
            .fetch_sub(1, Ordering::AcqRel)
            - 1;
        if left == 0 {
            drop(Box::from_raw(this.sub(N) as *mut DocumentProvider));
        }
        left
    }
}

unsafe extern "system" fn doc_options(_: This, out: *mut ProviderOptions) -> HRESULT {
    check_out!(out);
    unsafe { *out = ProviderOptions_ServerSideProvider };
    S_OK
}

unsafe extern "system" fn doc_pattern(
    this: This,
    id: UIA_PATTERN_ID,
    out: *mut *mut c_void,
) -> HRESULT {
    check_out!(out);
    unsafe {
        if id == UIA_TextPatternId {
            doc_add_ref::<DOC_SIMPLE>(this);
            *out = this.add(DOC_TEXT) as *mut c_void;
        } else {
            *out = null_mut();
        }
    }
    S_OK
}

unsafe extern "system" fn doc_property(
    this: This,
    id: UIA_PROPERTY_ID,
    out: *mut Variant,
) -> HRESULT {
    check_out!(out);
    unsafe {
        let doc = DocumentProvider::of::<DOC_SIMPLE>(this);
        let name = doc
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .name
            .clone();
        *out = match id {
            UIA_ControlTypePropertyId => Variant::number(UIA_DocumentControlTypeId),
            UIA_NamePropertyId => Variant::text(&name),
            UIA_IsEnabledPropertyId
            | UIA_IsControlElementPropertyId
            | UIA_IsContentElementPropertyId => Variant::bool(true),
            UIA_IsKeyboardFocusablePropertyId => Variant::bool(true),
            UIA_FrameworkIdPropertyId => Variant::text("LightpadSpike"),
            _ => Variant::EMPTY,
        };
    }
    S_OK
}

unsafe extern "system" fn doc_host(this: This, out: *mut *mut c_void) -> HRESULT {
    check_out!(out);
    unsafe {
        let hwnd = DocumentProvider::of::<DOC_SIMPLE>(this).hwnd as HWND;
        if hwnd.is_null() {
            *out = null_mut();
            S_OK
        } else {
            UiaHostProviderFromHwnd(hwnd, out)
        }
    }
}

unsafe extern "system" fn text_get_selection(this: This, out: *mut *mut c_void) -> HRESULT {
    check_out!(out);
    unsafe {
        let doc = DocumentProvider::of::<DOC_TEXT>(this);
        let (s, e, len) = {
            let snap = doc.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            (snap.sel_start, snap.sel_end, snap.utf16.len())
        };
        let range = TextRangeProvider::create(
            doc.hwnd,
            Arc::clone(&doc.snapshot),
            TextRange::new(s, e, len),
        );
        let res = single_range_safearray(range);
        range_release(range as This);
        match res {
            Ok(arr) => {
                *out = arr;
                S_OK
            }
            Err(hr) => {
                *out = null_mut();
                hr
            }
        }
    }
}

unsafe extern "system" fn text_get_visible_ranges(this: This, out: *mut *mut c_void) -> HRESULT {
    check_out!(out);
    unsafe {
        let doc = DocumentProvider::of::<DOC_TEXT>(this);
        let (s, e, len) = {
            let snap = doc.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            (snap.visible_start, snap.visible_end, snap.utf16.len())
        };
        let range = TextRangeProvider::create(
            doc.hwnd,
            Arc::clone(&doc.snapshot),
            TextRange::new(s, e, len),
        );
        let res = single_range_safearray(range);
        range_release(range as This);
        match res {
            Ok(arr) => {
                *out = arr;
                S_OK
            }
            Err(hr) => {
                *out = null_mut();
                hr
            }
        }
    }
}

unsafe extern "system" fn text_range_from_child(
    _: This,
    _: *mut c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    check_out!(out);
    unsafe { *out = null_mut() };
    S_OK
}

unsafe extern "system" fn text_range_from_point(
    this: This,
    _point: UiaPoint,
    out: *mut *mut c_void,
) -> HRESULT {
    // Spike stub: maps any point to the start of the visible range.
    check_out!(out);
    unsafe {
        let doc = DocumentProvider::of::<DOC_TEXT>(this);
        let (s, len) = {
            let snap = doc.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            (snap.visible_start, snap.utf16.len())
        };
        *out = TextRangeProvider::create(
            doc.hwnd,
            Arc::clone(&doc.snapshot),
            TextRange::new(s, s, len),
        );
    }
    S_OK
}

unsafe extern "system" fn text_get_document_range(this: This, out: *mut *mut c_void) -> HRESULT {
    check_out!(out);
    unsafe {
        let doc = DocumentProvider::of::<DOC_TEXT>(this);
        let len = doc
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .utf16
            .len();
        *out = TextRangeProvider::create(
            doc.hwnd,
            Arc::clone(&doc.snapshot),
            TextRange::new(0, len, len),
        );
    }
    S_OK
}

unsafe extern "system" fn text_get_supported_selection(
    _: This,
    out: *mut SupportedTextSelection,
) -> HRESULT {
    check_out!(out);
    unsafe { *out = SupportedTextSelection_Single };
    S_OK
}

unsafe extern "system" fn range_qi(
    this: This,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    check_out!(out);
    if riid.is_null() {
        unsafe { *out = null_mut() };
        return E_INVALIDARG;
    }
    unsafe {
        let g = &*riid;
        if same_guid(g, &IID_UNKNOWN) || same_guid(g, &IID_TEXT_RANGE_PROVIDER) {
            range_add_ref(this);
            *out = this as *mut c_void;
            S_OK
        } else {
            *out = null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn range_add_ref(this: This) -> u32 {
    unsafe { TextRangeProvider::of(this) }
        .refs
        .fetch_add(1, Ordering::Relaxed)
        + 1
}

unsafe extern "system" fn range_release(this: This) -> u32 {
    unsafe {
        let left = TextRangeProvider::of(this)
            .refs
            .fetch_sub(1, Ordering::AcqRel)
            - 1;
        if left == 0 {
            drop(Box::from_raw(this as *mut TextRangeProvider));
        }
        left
    }
}

unsafe extern "system" fn range_clone(this: This, out: *mut *mut c_void) -> HRESULT {
    check_out!(out);
    unsafe {
        let rp = TextRangeProvider::of(this);
        let cloned = rp.range.lock().unwrap_or_else(|e| e.into_inner()).clone();
        *out = TextRangeProvider::create(rp.hwnd, Arc::clone(&rp.snapshot), cloned);
    }
    S_OK
}

unsafe extern "system" fn range_compare(this: This, other: *mut c_void, out: *mut i32) -> HRESULT {
    check_out!(out);
    if other.is_null() {
        return E_INVALIDARG;
    }
    unsafe {
        let Some(other_rp) = TextRangeProvider::checked_of(other) else {
            *out = 0;
            return S_OK;
        };
        let a = TextRangeProvider::of(this)
            .range
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let b = other_rp
            .range
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        *out = i32::from(a == b);
    }
    S_OK
}

unsafe extern "system" fn range_compare_endpoints(
    this: This,
    ep: TextPatternRangeEndpoint,
    other: *mut c_void,
    other_ep: TextPatternRangeEndpoint,
    out: *mut i32,
) -> HRESULT {
    check_out!(out);
    let Some(other_rp) = (unsafe { TextRangeProvider::checked_of(other) }) else {
        return E_INVALIDARG;
    };
    unsafe {
        let a = TextRangeProvider::of(this)
            .range
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let b = other_rp
            .range
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        *out = a.compare_endpoints(ep, &b, other_ep);
    }
    S_OK
}

unsafe extern "system" fn range_expand(this: This, unit: TextUnit) -> HRESULT {
    unsafe {
        let rp = TextRangeProvider::of(this);
        let snap = rp.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let mut range = rp.range.lock().unwrap_or_else(|e| e.into_inner());
        range.expand_to_enclosing_unit(unit, &snap.utf16);
    }
    S_OK
}

unsafe extern "system" fn range_find_attribute(
    _: This,
    _: i32,
    _: Variant,
    _: i32,
    out: *mut *mut c_void,
) -> HRESULT {
    check_out!(out);
    unsafe { *out = null_mut() };
    S_OK
}

unsafe extern "system" fn range_find_text(
    this: This,
    needle_bstr: BSTR,
    backward: i32,
    ignore_case: i32,
    out: *mut *mut c_void,
) -> HRESULT {
    check_out!(out);
    unsafe { *out = null_mut() };
    if needle_bstr.is_null() {
        return E_INVALIDARG;
    }
    unsafe {
        let len = SysStringLen(needle_bstr) as usize;
        let needle = std::slice::from_raw_parts(needle_bstr, len);
        let rp = TextRangeProvider::of(this);
        let found = {
            let snap = rp.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            let range = rp.range.lock().unwrap_or_else(|e| e.into_inner());
            range.find_text(&snap.utf16, needle, backward != 0, ignore_case != 0)
        };
        if let Some(hit) = found {
            *out = TextRangeProvider::create(rp.hwnd, Arc::clone(&rp.snapshot), hit);
        }
    }
    S_OK
}

unsafe extern "system" fn range_get_attribute_value(_: This, _: i32, out: *mut Variant) -> HRESULT {
    check_out!(out);
    unsafe { *out = Variant::EMPTY };
    S_OK
}

unsafe extern "system" fn range_get_bounding_rectangles(_: This, out: *mut *mut c_void) -> HRESULT {
    check_out!(out);
    // Spike returns an empty SAFEARRAY(VT_R8) placeholder; full glyph hit-testing is noted in ADR-0012.
    let arr = unsafe { SafeArrayCreateVector(VT_R8, 0, 0) };
    if arr.is_null() {
        unsafe { *out = null_mut() };
        return E_OUTOFMEMORY;
    }
    unsafe { *out = arr };
    S_OK
}

unsafe extern "system" fn range_get_enclosing_element(
    this: This,
    out: *mut *mut c_void,
) -> HRESULT {
    check_out!(out);
    unsafe {
        let rp = TextRangeProvider::of(this);
        *out = DocumentProvider::create(rp.hwnd as HWND, Arc::clone(&rp.snapshot));
    }
    S_OK
}

unsafe extern "system" fn range_get_text(this: This, max_len: i32, out: *mut BSTR) -> HRESULT {
    check_out!(out);
    unsafe {
        let rp = TextRangeProvider::of(this);
        let units = {
            let snap = rp.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            let range = rp.range.lock().unwrap_or_else(|e| e.into_inner());
            range.text(&snap.utf16, max_len)
        };
        let bstr = alloc_bstr_utf16(&units);
        if bstr.is_null() {
            *out = null_mut();
            return E_OUTOFMEMORY;
        }
        *out = bstr;
    }
    S_OK
}

unsafe extern "system" fn range_move(
    this: This,
    unit: TextUnit,
    count: i32,
    out: *mut i32,
) -> HRESULT {
    check_out!(out);
    unsafe {
        let rp = TextRangeProvider::of(this);
        let moved = {
            let snap = rp.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            let mut range = rp.range.lock().unwrap_or_else(|e| e.into_inner());
            range.move_range(unit, count, &snap.utf16)
        };
        *out = moved;
    }
    S_OK
}

unsafe extern "system" fn range_move_endpoint_by_unit(
    this: This,
    ep: TextPatternRangeEndpoint,
    unit: TextUnit,
    count: i32,
    out: *mut i32,
) -> HRESULT {
    check_out!(out);
    unsafe {
        let rp = TextRangeProvider::of(this);
        let moved = {
            let snap = rp.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            let mut range = rp.range.lock().unwrap_or_else(|e| e.into_inner());
            range.move_endpoint_by_unit(ep, unit, count, &snap.utf16)
        };
        *out = moved;
    }
    S_OK
}

unsafe extern "system" fn range_move_endpoint_by_range(
    this: This,
    ep: TextPatternRangeEndpoint,
    other: *mut c_void,
    other_ep: TextPatternRangeEndpoint,
) -> HRESULT {
    let Some(other_rp) = (unsafe { TextRangeProvider::checked_of(other) }) else {
        return E_INVALIDARG;
    };
    unsafe {
        let target_pos = {
            let other_r = other_rp.range.lock().unwrap_or_else(|e| e.into_inner());
            if other_ep == TextPatternRangeEndpoint_Start {
                other_r.start
            } else {
                other_r.end
            }
        };
        let mut r = TextRangeProvider::of(this)
            .range
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if ep == TextPatternRangeEndpoint_Start {
            r.start = target_pos;
            if r.end < r.start {
                r.end = r.start;
            }
        } else {
            r.end = target_pos;
            if r.start > r.end {
                r.start = r.end;
            }
        }
    }
    S_OK
}

unsafe extern "system" fn range_select(this: This) -> HRESULT {
    unsafe {
        let rp = TextRangeProvider::of(this);
        let r = rp.range.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut snap = rp.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snap.sel_start = r.start.min(snap.utf16.len());
        snap.sel_end = r.end.min(snap.utf16.len());
    }
    S_OK
}

unsafe extern "system" fn range_not_impl(_: This) -> HRESULT {
    E_NOTIMPL
}

unsafe extern "system" fn range_scroll_into_view(_: This, _: i32) -> HRESULT {
    S_OK
}

unsafe extern "system" fn range_get_children(_: This, out: *mut *mut c_void) -> HRESULT {
    check_out!(out);
    unsafe { *out = null_mut() };
    S_OK
}

#[cfg(test)]
pub(crate) fn free_bstr(b: BSTR) {
    if !b.is_null() {
        unsafe { windows_sys::Win32::Foundation::SysFreeString(b) };
    }
}

#[cfg(test)]
pub(crate) fn release_doc(p: *mut c_void) {
    unsafe { doc_release::<DOC_SIMPLE>(p as This) };
}

#[cfg(test)]
pub(crate) fn release_range(p: *mut c_void) {
    unsafe { range_release(p as This) };
}

#[cfg(test)]
pub(crate) fn query_text_pattern(doc: *mut c_void) -> *mut c_void {
    let mut out = null_mut();
    let hr = unsafe { doc_pattern(doc as This, UIA_TextPatternId, &mut out) };
    assert_eq!(hr, S_OK);
    assert!(!out.is_null());
    out
}

#[cfg(test)]
pub(crate) fn doc_release_text(p: *mut c_void) {
    unsafe { doc_release::<DOC_TEXT>(p as This) };
}

#[cfg(test)]
pub(crate) fn call_get_document_range(tp: *mut c_void) -> *mut c_void {
    let mut out = null_mut();
    let hr = unsafe { text_get_document_range(tp as This, &mut out) };
    assert_eq!(hr, S_OK);
    assert!(!out.is_null());
    out
}

#[cfg(test)]
pub(crate) fn call_range_get_text(rp: *mut c_void, max_len: i32) -> String {
    let mut b: BSTR = null_mut();
    let hr = unsafe { range_get_text(rp as This, max_len, &mut b) };
    assert_eq!(hr, S_OK);
    let byte_len = unsafe { *(b as *const u32).sub(1) as usize };
    let units = unsafe { std::slice::from_raw_parts(b, byte_len / 2) };
    let s = String::from_utf16_lossy(units);
    free_bstr(b);
    s
}

#[cfg(test)]
pub(crate) fn call_range_expand(rp: *mut c_void, unit: TextUnit) {
    assert_eq!(unsafe { range_expand(rp as This, unit) }, S_OK);
}

#[cfg(test)]
pub(crate) fn call_range_move_endpoint(
    rp: *mut c_void,
    ep: TextPatternRangeEndpoint,
    unit: TextUnit,
    count: i32,
) -> i32 {
    let mut moved = 0;
    assert_eq!(
        unsafe { range_move_endpoint_by_unit(rp as This, ep, unit, count, &mut moved) },
        S_OK
    );
    moved
}

#[cfg(test)]
pub(crate) fn call_range_clone(rp: *mut c_void) -> *mut c_void {
    let mut out = null_mut();
    assert_eq!(unsafe { range_clone(rp as This, &mut out) }, S_OK);
    out
}

#[cfg(test)]
pub(crate) fn call_range_compare_endpoints(
    a: *mut c_void,
    ep_a: TextPatternRangeEndpoint,
    b: *mut c_void,
    ep_b: TextPatternRangeEndpoint,
) -> i32 {
    let mut out = 0;
    assert_eq!(
        unsafe { range_compare_endpoints(a as This, ep_a, b, ep_b, &mut out) },
        S_OK
    );
    out
}

#[cfg(test)]
pub(crate) fn call_range_find_text(
    rp: *mut c_void,
    needle: &str,
    backward: bool,
    ignore_case: bool,
) -> *mut c_void {
    let b = alloc_bstr(needle);
    let mut out = null_mut();
    let hr = unsafe {
        range_find_text(
            rp as This,
            b,
            i32::from(backward),
            i32::from(ignore_case),
            &mut out,
        )
    };
    free_bstr(b);
    assert_eq!(hr, S_OK);
    out
}
