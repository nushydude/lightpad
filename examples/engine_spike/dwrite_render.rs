//! Minimal hand-written COM DirectWrite + GDI-interop viewport renderer with native BiDi
//! run inspection (`IDWriteTextLayout::GetClusterMetrics`). Zero extra crates required.

use std::{
    ffi::c_void,
    ptr::null_mut,
    sync::atomic::{AtomicU32, Ordering},
};

use windows_sys::{
    Win32::{
        Foundation::{COLORREF, E_INVALIDARG, E_NOINTERFACE, E_POINTER, RECT, S_OK},
        Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, HDC},
        System::LibraryLoader::{GetProcAddress, LoadLibraryW},
    },
    core::{GUID, HRESULT},
};

type This = *mut *const c_void;

// Exact IIDs verified against Windows SDK 10.0.26100.0 `um\dwrite.h`.
const IID_UNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
const IID_DWRITE_FACTORY: GUID = GUID::from_u128(0xb859ee5a_d838_4b5b_a2e8_1adc7d93db48);
const IID_PIXEL_SNAPPING: GUID = GUID::from_u128(0xeaf3a2da_ecf4_4d24_b644_b34f6842024b);
const IID_TEXT_RENDERER: GUID = GUID::from_u128(0xef8a8135_5cc6_45fe_8825_c5a0724eb819);

const DWRITE_FACTORY_TYPE_SHARED: i32 = 0;
const DWRITE_FONT_WEIGHT_NORMAL: i32 = 400;
const DWRITE_FONT_STYLE_NORMAL: i32 = 0;
const DWRITE_FONT_STRETCH_NORMAL: i32 = 5;
const DWRITE_WORD_WRAPPING_NO_WRAP: i32 = 1;
const DWRITE_MEASURING_MODE_NATURAL: i32 = 0;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DWriteMatrix {
    pub m11: f32,
    pub m12: f32,
    pub m21: f32,
    pub m22: f32,
    pub dx: f32,
    pub dy: f32,
}

impl Default for DWriteMatrix {
    fn default() -> Self {
        Self {
            m11: 1.0,
            m12: 0.0,
            m21: 0.0,
            m22: 1.0,
            dx: 0.0,
            dy: 0.0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DWriteLineMetrics {
    pub length: u32,
    pub trailing_whitespace_length: u32,
    pub newline_length: u32,
    pub height: f32,
    pub baseline: f32,
    pub is_trimmed: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DWriteClusterMetrics {
    pub width: f32,
    pub length: u16,
    /// Bitfield: `canWrapLineAfter:1, isWhitespace:1, isNewline:1, isSoftHyphen:1,
    /// isRightToLeft:1, padding:11`.
    pub flags: u16,
}

impl DWriteClusterMetrics {
    pub fn is_right_to_left(&self) -> bool {
        (self.flags & (1 << 4)) != 0
    }
}

/// Collapsed contiguous BiDi run resolved by DirectWrite (`IDWriteTextLayout`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BidiRun {
    pub utf16_start: usize,
    pub utf16_len: usize,
    pub is_rtl: bool,
}

#[repr(C)]
struct UnknownVtbl {
    query_interface: unsafe extern "system" fn(This, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(This) -> u32,
    release: unsafe extern "system" fn(This) -> u32,
}

#[repr(C)]
struct TextRendererVtbl {
    unknown: UnknownVtbl,
    // IDWritePixelSnapping
    is_pixel_snapping_disabled: unsafe extern "system" fn(This, *mut c_void, *mut i32) -> HRESULT,
    get_current_transform:
        unsafe extern "system" fn(This, *mut c_void, *mut DWriteMatrix) -> HRESULT,
    get_pixels_per_dip: unsafe extern "system" fn(This, *mut c_void, *mut f32) -> HRESULT,
    // IDWriteTextRenderer
    draw_glyph_run: unsafe extern "system" fn(
        This,
        *mut c_void,
        f32,
        f32,
        i32,
        *const c_void,
        *const c_void,
        *mut c_void,
    ) -> HRESULT,
    draw_underline: unsafe extern "system" fn(
        This,
        *mut c_void,
        f32,
        f32,
        *const c_void,
        *mut c_void,
    ) -> HRESULT,
    draw_strikethrough: unsafe extern "system" fn(
        This,
        *mut c_void,
        f32,
        f32,
        *const c_void,
        *mut c_void,
    ) -> HRESULT,
    draw_inline_object: unsafe extern "system" fn(
        This,
        *mut c_void,
        f32,
        f32,
        *mut c_void,
        i32,
        i32,
        *mut c_void,
    ) -> HRESULT,
}

struct DrawContext {
    target: *mut c_void,
    params: *mut c_void,
    text_color: COLORREF,
}

#[repr(C)]
struct GdiTextRenderer {
    vtbl: *const TextRendererVtbl,
    refs: AtomicU32,
}

static TEXT_RENDERER_VTBL: TextRendererVtbl = TextRendererVtbl {
    unknown: UnknownVtbl {
        query_interface: renderer_qi,
        add_ref: renderer_add_ref,
        release: renderer_release,
    },
    is_pixel_snapping_disabled: renderer_pixel_snapping_disabled,
    get_current_transform: renderer_get_transform,
    get_pixels_per_dip: renderer_get_pixels_per_dip,
    draw_glyph_run: renderer_draw_glyph_run,
    draw_underline: renderer_noop_underline,
    draw_strikethrough: renderer_noop_underline,
    draw_inline_object: renderer_noop_inline,
};

fn same_guid(a: &GUID, b: &GUID) -> bool {
    (a.data1, a.data2, a.data3, a.data4) == (b.data1, b.data2, b.data3, b.data4)
}

unsafe extern "system" fn renderer_qi(
    this: This,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    if riid.is_null() {
        unsafe { *out = null_mut() };
        return E_INVALIDARG;
    }
    unsafe {
        let g = &*riid;
        if same_guid(g, &IID_UNKNOWN)
            || same_guid(g, &IID_PIXEL_SNAPPING)
            || same_guid(g, &IID_TEXT_RENDERER)
        {
            renderer_add_ref(this);
            *out = this as *mut c_void;
            S_OK
        } else {
            *out = null_mut();
            E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn renderer_add_ref(this: This) -> u32 {
    unsafe {
        (*(this as *const GdiTextRenderer))
            .refs
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }
}

unsafe extern "system" fn renderer_release(this: This) -> u32 {
    unsafe {
        let left = (*(this as *const GdiTextRenderer))
            .refs
            .fetch_sub(1, Ordering::AcqRel)
            - 1;
        if left == 0 {
            drop(Box::from_raw(this as *mut GdiTextRenderer));
        }
        left
    }
}

unsafe extern "system" fn renderer_pixel_snapping_disabled(
    _: This,
    _: *mut c_void,
    out: *mut i32,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = 0 };
    S_OK
}

unsafe extern "system" fn renderer_get_transform(
    _: This,
    _: *mut c_void,
    out: *mut DWriteMatrix,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = DWriteMatrix::default() };
    S_OK
}

unsafe extern "system" fn renderer_get_pixels_per_dip(
    _: This,
    _: *mut c_void,
    out: *mut f32,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    unsafe { *out = 1.0 };
    S_OK
}

unsafe extern "system" fn renderer_draw_glyph_run(
    _: This,
    ctx: *mut c_void,
    baseline_x: f32,
    baseline_y: f32,
    measuring_mode: i32,
    glyph_run: *const c_void,
    _: *const c_void,
    _: *mut c_void,
) -> HRESULT {
    if ctx.is_null() || glyph_run.is_null() {
        return E_INVALIDARG;
    }
    unsafe {
        let ctx = &*(ctx as *const DrawContext);
        let target = ctx.target as This;
        // IDWriteBitmapRenderTarget::DrawGlyphRun is slot 3 (IUnknown + 0).
        type DrawGlyphRunFn = unsafe extern "system" fn(
            This,
            f32,
            f32,
            i32,
            *const c_void,
            *mut c_void,
            COLORREF,
            *mut RECT,
        ) -> HRESULT;
        let f: DrawGlyphRunFn = std::mem::transmute(vtable_fn(target, 3));
        f(
            target,
            baseline_x,
            baseline_y,
            measuring_mode,
            glyph_run,
            ctx.params,
            ctx.text_color,
            null_mut(),
        )
    }
}

unsafe extern "system" fn renderer_noop_underline(
    _: This,
    _: *mut c_void,
    _: f32,
    _: f32,
    _: *const c_void,
    _: *mut c_void,
) -> HRESULT {
    S_OK
}

unsafe extern "system" fn renderer_noop_inline(
    _: This,
    _: *mut c_void,
    _: f32,
    _: f32,
    _: *mut c_void,
    _: i32,
    _: i32,
    _: *mut c_void,
) -> HRESULT {
    S_OK
}

unsafe fn vtable_fn(obj: This, slot: usize) -> *const c_void {
    unsafe { *((*obj as *const *const c_void).add(slot)) }
}

unsafe fn com_release(ptr: *mut c_void) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        let obj = ptr as This;
        type ReleaseFn = unsafe extern "system" fn(This) -> u32;
        let f: ReleaseFn = std::mem::transmute(vtable_fn(obj, 2));
        f(obj);
    }
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Owned `IDWriteTextLayout` wrapper.
pub struct TextLayout {
    ptr: *mut c_void,
    #[allow(dead_code)]
    utf16_len: usize,
}

impl TextLayout {
    /// Extracts real BiDi runs resolved by DirectWrite via `IDWriteTextLayout::GetClusterMetrics`.
    pub fn bidi_runs(&self) -> Result<Vec<BidiRun>, HRESULT> {
        let obj = self.ptr as This;
        // IDWriteTextFormat has 3 IUnknown + 25 = 28 slots.
        // IDWriteTextLayout::GetClusterMetrics is slot 28 + 34 = 62.
        type GetClusterMetricsFn =
            unsafe extern "system" fn(This, *mut DWriteClusterMetrics, u32, *mut u32) -> HRESULT;
        let f: GetClusterMetricsFn = unsafe { std::mem::transmute(vtable_fn(obj, 62)) };

        let mut count: u32 = 0;
        let hr = unsafe { f(obj, null_mut(), 0, &mut count) };
        // E_NOT_SUFFICIENT_BUFFER (0x8007007A) is expected when querying the count.
        if hr < 0 && hr != 0x8007_007A_u32 as i32 {
            return Err(hr);
        }
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut metrics = vec![DWriteClusterMetrics::default(); count as usize];
        let hr = unsafe { f(obj, metrics.as_mut_ptr(), count, &mut count) };
        if hr < 0 {
            return Err(hr);
        }
        metrics.truncate(count as usize);

        let mut runs: Vec<BidiRun> = Vec::new();
        let mut pos = 0usize;
        for m in metrics {
            let len = m.length as usize;
            let is_rtl = m.is_right_to_left();
            if len == 0 {
                continue;
            }
            if let Some(last) = runs.last_mut()
                && last.is_rtl == is_rtl
                && last.utf16_start + last.utf16_len == pos
            {
                last.utf16_len += len;
            } else {
                runs.push(BidiRun {
                    utf16_start: pos,
                    utf16_len: len,
                    is_rtl,
                });
            }
            pos += len;
        }
        Ok(runs)
    }

    /// Queries line metrics via `IDWriteTextLayout::GetLineMetrics` (slot 28 + 31 = 59).
    #[allow(dead_code)]
    pub fn line_metrics(&self) -> Result<Vec<DWriteLineMetrics>, HRESULT> {
        let obj = self.ptr as This;
        type GetLineMetricsFn =
            unsafe extern "system" fn(This, *mut DWriteLineMetrics, u32, *mut u32) -> HRESULT;
        let f: GetLineMetricsFn = unsafe { std::mem::transmute(vtable_fn(obj, 59)) };

        let mut count: u32 = 0;
        let hr = unsafe { f(obj, null_mut(), 0, &mut count) };
        if hr < 0 && hr != 0x8007_007A_u32 as i32 {
            return Err(hr);
        }
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut metrics = vec![DWriteLineMetrics::default(); count as usize];
        let hr = unsafe { f(obj, metrics.as_mut_ptr(), count, &mut count) };
        if hr < 0 {
            return Err(hr);
        }
        metrics.truncate(count as usize);
        Ok(metrics)
    }
}

impl Drop for TextLayout {
    fn drop(&mut self) {
        unsafe { com_release(self.ptr) };
        self.ptr = null_mut();
    }
}

/// DirectWrite + GDI-interop offscreen viewport renderer.
pub struct DWriteRenderer {
    factory: *mut c_void,
    format: *mut c_void,
    interop: *mut c_void,
    target: *mut c_void,
    params: *mut c_void,
    renderer: *mut GdiTextRenderer,
    width: u32,
    height: u32,
}

impl DWriteRenderer {
    pub fn new(
        font_family: &str,
        font_size_dip: f32,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let module = unsafe { LoadLibraryW(windows_sys::w!("dwrite.dll")) };
        if module.is_null() {
            return Err("LoadLibraryW(dwrite.dll) failed".into());
        }
        let proc = unsafe { GetProcAddress(module, windows_sys::s!("DWriteCreateFactory")) }
            .ok_or_else(|| "GetProcAddress(DWriteCreateFactory) failed".to_string())?;
        type CreateFactoryFn =
            unsafe extern "system" fn(i32, *const GUID, *mut *mut c_void) -> HRESULT;
        let create_factory: CreateFactoryFn = unsafe { std::mem::transmute(proc) };

        let mut factory: *mut c_void = null_mut();
        let hr = unsafe {
            create_factory(
                DWRITE_FACTORY_TYPE_SHARED,
                &IID_DWRITE_FACTORY,
                &mut factory,
            )
        };
        if hr < 0 || factory.is_null() {
            return Err(format!("DWriteCreateFactory failed: 0x{hr:08x}"));
        }

        // IDWriteFactory::CreateRenderingParams = slot 3 + 7 = 10
        let mut params: *mut c_void = null_mut();
        let hr = unsafe {
            type CreateParamsFn = unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT;
            let f: CreateParamsFn = std::mem::transmute(vtable_fn(factory as This, 10));
            f(factory as This, &mut params)
        };
        if hr < 0 || params.is_null() {
            unsafe { com_release(factory) };
            return Err(format!("CreateRenderingParams failed: 0x{hr:08x}"));
        }

        // IDWriteFactory::CreateTextFormat = slot 3 + 12 = 15
        let family_w = wide_null(font_family);
        let locale_w = wide_null("en-us");
        let mut format: *mut c_void = null_mut();
        let hr = unsafe {
            type CreateFormatFn = unsafe extern "system" fn(
                This,
                *const u16,
                *mut c_void,
                i32,
                i32,
                i32,
                f32,
                *const u16,
                *mut *mut c_void,
            ) -> HRESULT;
            let f: CreateFormatFn = std::mem::transmute(vtable_fn(factory as This, 15));
            f(
                factory as This,
                family_w.as_ptr(),
                null_mut(),
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_size_dip,
                locale_w.as_ptr(),
                &mut format,
            )
        };
        if hr < 0 || format.is_null() {
            unsafe {
                com_release(params);
                com_release(factory);
            }
            return Err(format!("CreateTextFormat failed: 0x{hr:08x}"));
        }

        // IDWriteTextFormat::SetWordWrapping = slot 3 + 2 = 5
        unsafe {
            type SetWrapFn = unsafe extern "system" fn(This, i32) -> HRESULT;
            let f: SetWrapFn = std::mem::transmute(vtable_fn(format as This, 5));
            let _ = f(format as This, DWRITE_WORD_WRAPPING_NO_WRAP);
        }

        // IDWriteFactory::GetGdiInterop = slot 3 + 14 = 17
        let mut interop: *mut c_void = null_mut();
        let hr = unsafe {
            type GetInteropFn = unsafe extern "system" fn(This, *mut *mut c_void) -> HRESULT;
            let f: GetInteropFn = std::mem::transmute(vtable_fn(factory as This, 17));
            f(factory as This, &mut interop)
        };
        if hr < 0 || interop.is_null() {
            unsafe {
                com_release(format);
                com_release(params);
                com_release(factory);
            }
            return Err(format!("GetGdiInterop failed: 0x{hr:08x}"));
        }

        // IDWriteGdiInterop::CreateBitmapRenderTarget = slot 3 + 4 = 7
        let w = width.max(1);
        let h = height.max(1);
        let mut target: *mut c_void = null_mut();
        let hr = unsafe {
            type CreateTargetFn =
                unsafe extern "system" fn(This, HDC, u32, u32, *mut *mut c_void) -> HRESULT;
            let f: CreateTargetFn = std::mem::transmute(vtable_fn(interop as This, 7));
            f(interop as This, null_mut(), w, h, &mut target)
        };
        if hr < 0 || target.is_null() {
            unsafe {
                com_release(interop);
                com_release(format);
                com_release(params);
                com_release(factory);
            }
            return Err(format!("CreateBitmapRenderTarget failed: 0x{hr:08x}"));
        }

        let renderer = Box::into_raw(Box::new(GdiTextRenderer {
            vtbl: &raw const TEXT_RENDERER_VTBL,
            refs: AtomicU32::new(1),
        }));

        Ok(Self {
            factory,
            format,
            interop,
            target,
            params,
            renderer,
            width: w,
            height: h,
        })
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), HRESULT> {
        let w = width.max(1);
        let h = height.max(1);
        if w == self.width && h == self.height {
            return Ok(());
        }
        // IDWriteBitmapRenderTarget::Resize = slot 3 + 7 = 10
        let hr = unsafe {
            type ResizeFn = unsafe extern "system" fn(This, u32, u32) -> HRESULT;
            let f: ResizeFn = std::mem::transmute(vtable_fn(self.target as This, 10));
            f(self.target as This, w, h)
        };
        if hr >= 0 {
            self.width = w;
            self.height = h;
            Ok(())
        } else {
            Err(hr)
        }
    }

    /// Creates a DirectWrite `IDWriteTextLayout` for UTF-8 `text` (handles BiDi, shaping, fallback).
    pub fn create_layout(
        &self,
        text: &str,
        max_width: f32,
        max_height: f32,
    ) -> Result<TextLayout, HRESULT> {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        self.create_layout_utf16(&utf16, max_width, max_height)
    }

    /// Creates a DirectWrite `IDWriteTextLayout` from UTF-16 code units.
    pub fn create_layout_utf16(
        &self,
        utf16: &[u16],
        max_width: f32,
        max_height: f32,
    ) -> Result<TextLayout, HRESULT> {
        let utf16_len = u32::try_from(utf16.len()).map_err(|_| E_INVALIDARG)?;
        // IDWriteFactory::CreateTextLayout = slot 3 + 15 = 18
        let mut layout: *mut c_void = null_mut();
        let hr = unsafe {
            type CreateLayoutFn = unsafe extern "system" fn(
                This,
                *const u16,
                u32,
                *mut c_void,
                f32,
                f32,
                *mut *mut c_void,
            ) -> HRESULT;
            let f: CreateLayoutFn = std::mem::transmute(vtable_fn(self.factory as This, 18));
            f(
                self.factory as This,
                utf16.as_ptr(),
                utf16_len,
                self.format,
                max_width,
                max_height,
                &mut layout,
            )
        };
        if hr < 0 || layout.is_null() {
            return Err(hr);
        }
        Ok(TextLayout {
            ptr: layout,
            utf16_len: utf16.len(),
        })
    }

    /// Clears the offscreen DIB and renders `layout` using ClearType DirectWrite glyphs.
    pub fn render_layout(
        &self,
        layout: &TextLayout,
        bg_color: COLORREF,
        text_color: COLORREF,
        origin_x: f32,
        origin_y: f32,
    ) -> Result<(), HRESULT> {
        let hdc = self.memory_dc();
        unsafe {
            let brush = CreateSolidBrush(bg_color);
            let rc = RECT {
                left: 0,
                top: 0,
                right: self.width as i32,
                bottom: self.height as i32,
            };
            FillRect(hdc, &rc, brush);
            DeleteObject(brush);
        }
        let mut ctx = DrawContext {
            target: self.target,
            params: self.params,
            text_color,
        };
        // IDWriteTextLayout::Draw = slot 28 + 30 = 58
        let hr = unsafe {
            type DrawFn =
                unsafe extern "system" fn(This, *mut c_void, *mut c_void, f32, f32) -> HRESULT;
            let f: DrawFn = std::mem::transmute(vtable_fn(layout.ptr as This, 58));
            f(
                layout.ptr as This,
                (&raw mut ctx) as *mut c_void,
                self.renderer as *mut c_void,
                origin_x,
                origin_y,
            )
        };
        if hr < 0 { Err(hr) } else { Ok(()) }
    }

    pub fn memory_dc(&self) -> HDC {
        // IDWriteBitmapRenderTarget::GetMemoryDC = slot 3 + 1 = 4
        unsafe {
            type GetDcFn = unsafe extern "system" fn(This) -> HDC;
            let f: GetDcFn = std::mem::transmute(vtable_fn(self.target as This, 4));
            f(self.target as This)
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    #[allow(dead_code)]
    pub fn measuring_mode_natural() -> i32 {
        DWRITE_MEASURING_MODE_NATURAL
    }
}

impl Drop for DWriteRenderer {
    fn drop(&mut self) {
        unsafe {
            if !self.renderer.is_null() {
                renderer_release(self.renderer as This);
                self.renderer = null_mut();
            }
            com_release(self.target);
            com_release(self.interop);
            com_release(self.format);
            com_release(self.params);
            com_release(self.factory);
        }
    }
}
