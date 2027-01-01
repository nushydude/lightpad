use windows_sys::Win32::{
    Foundation::RECT,
    Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DC_BRUSH, DC_PEN, DT_CALCRECT,
        DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW,
        FillRect, GetStockObject, HBITMAP, HDC, HGDIOBJ, NULL_PEN, RoundRect, SRCCOPY,
        SelectObject, SetDCBrushColor, SetDCPenColor, SetTextColor,
    },
};

pub(super) struct OffscreenDC {
    mem: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
}

impl OffscreenDC {
    pub(super) unsafe fn new(dc: HDC, width: i32, height: i32) -> Option<Self> {
        let mem = unsafe { CreateCompatibleDC(dc) };
        if mem.is_null() {
            return None;
        }
        let bmp = unsafe { CreateCompatibleBitmap(dc, width, height) };
        if bmp.is_null() {
            unsafe { DeleteDC(mem) };
            return None;
        }
        let old = unsafe { SelectObject(mem, bmp as HGDIOBJ) };
        Some(Self { mem, bmp, old })
    }

    pub(super) fn dc(&self) -> HDC {
        self.mem
    }

    pub(super) unsafe fn blit_to(
        &self,
        dst: HDC,
        dst_x: i32,
        dst_y: i32,
        w: i32,
        h: i32,
        src_y: i32,
    ) {
        unsafe { BitBlt(dst, dst_x, dst_y, w, h, self.mem, 0, src_y, SRCCOPY) };
    }
}

impl Drop for OffscreenDC {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem, self.old);
            DeleteObject(self.bmp as HGDIOBJ);
            DeleteDC(self.mem);
        }
    }
}

pub(super) fn inset_h(mut r: RECT, x: i32) -> RECT {
    r.left += x;
    r.right = (r.right - x).max(r.left);
    r
}

pub(super) unsafe fn fill(dc: HDC, rect: RECT, color: u32) {
    unsafe {
        let brush = GetStockObject(DC_BRUSH);
        SetDCBrushColor(dc, color);
        FillRect(dc, &rect, brush);
    }
}

pub(super) unsafe fn frame(dc: HDC, r: RECT, t: i32, color: u32) {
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

pub(super) unsafe fn round_rect(
    dc: HDC,
    rect: RECT,
    radius: i32,
    fill_color: u32,
    border: Option<u32>,
) {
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

pub(super) fn with_utf16<R>(value: &str, f: impl FnOnce(&[u16]) -> R) -> R {
    let mut stack = [0u16; 128];
    if value.len() <= stack.len() {
        let mut len = 0;
        for unit in value.encode_utf16() {
            stack[len] = unit;
            len += 1;
        }
        f(&stack[..len])
    } else {
        let wide: Vec<u16> = value.encode_utf16().collect();
        f(&wide)
    }
}

pub(super) fn format_i32_utf16(value: i32, buf: &mut [u16; 16]) -> &[u16] {
    let neg = value < 0;
    let mut n = value.unsigned_abs();
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' as u16 + (n % 10) as u16;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if neg {
        pos -= 1;
        buf[pos] = b'-' as u16;
    }
    &buf[pos..]
}

pub(super) fn measure_text_width(dc: HDC, value: &str) -> i32 {
    if value.is_empty() {
        return 0;
    }
    with_utf16(value, |wide| {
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
    })
}

pub(super) fn text(dc: HDC, value: &str, mut rect: RECT, color: u32, align: u32) {
    // An empty slice's pointer is not one DrawTextW may read.
    if value.is_empty() {
        return;
    }
    with_utf16(value, |wide| unsafe {
        SetTextColor(dc, color);
        DrawTextW(
            dc,
            wide.as_ptr(),
            wide.len() as i32,
            &mut rect,
            align | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
        );
    });
}
