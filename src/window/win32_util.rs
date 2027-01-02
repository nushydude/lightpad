use std::{
    mem::{size_of, zeroed},
    ptr::{null, null_mut},
};

use windows_sys::Win32::{
    Foundation::{
        ERROR_CLASS_ALREADY_EXISTS, GetLastError, GlobalFree, HINSTANCE, HWND, LPARAM, POINT, RECT,
    },
    Graphics::Gdi::{
        CLEARTYPE_QUALITY, CreateFontW, DEFAULT_CHARSET, EnumDisplayMonitors, FW_NORMAL, GetDC,
        GetDeviceCaps, GetMonitorInfoW, HDC, HFONT, HMONITOR, InvalidateRect, LOGPIXELSX,
        MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromRect, ReleaseDC,
    },
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        LibraryLoader::{GetModuleHandleW, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        Threading::GetCurrentThreadId,
    },
    UI::{
        HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
            SetProcessDpiAwarenessContext,
        },
        Shell::DragAcceptFiles,
        WindowsAndMessaging::{
            CS_DBLCLKS, CW_USEDEFAULT, CreateWindowExW, GetClientRect, GetSystemMetrics,
            GetWindowRect, GetWindowTextLengthW, GetWindowTextW, HICON, HWND_MESSAGE, IMAGE_ICON,
            LR_DEFAULTSIZE, LR_SHARED, LoadCursorW, LoadIconW, LoadImageW, RegisterClassExW,
            SM_CXSMICON, SM_CYSMICON, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetWindowPos,
            WM_SETFONT, WNDCLASSEXW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
            WS_OVERLAPPEDWINDOW,
        },
    },
};
use windows_sys::w;

use super::{
    APP_ICON_ID, CF_UNICODETEXT_CLIP, NOTIFY_CLASS_NAME, TOAST_CLASS_NAME,
    chrome::{self, Chrome},
    chrome_view::{WindowFonts, theme_title_bar},
    dialogs::toast_proc,
    editor::{self, message, wide},
    handoff::notify_proc,
    messages::window_proc,
    search_ui::Controls,
    update,
};

const EM_SETTABSTOPS_MSG: u32 = 0x00CB;
const MONITORINFOF_PRIMARY_FLAG: u32 = 1;

pub(super) fn client(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    unsafe { GetClientRect(hwnd, &mut rect) };
    rect
}

pub(super) fn ui_text(hwnd: HWND) -> String {
    let mut buffer = vec![0; unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize + 1];
    let len = unsafe { GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    String::from_utf16_lossy(&buffer[..len.max(0) as usize])
}

pub(super) fn refresh(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, null(), 0) };
}

pub(super) fn font(chrome: &Chrome, face: *const u16, size: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -chrome.scale(size),
            0,
            0,
            0,
            FW_NORMAL as i32,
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
    }
}

/// Decodes `%XX` escapes in a relative Markdown link (e.g. `my%20notes.md`).
pub(super) fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(high << 4 | low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) unsafe fn register_window_class(
    class: &WNDCLASSEXW,
    err: &'static str,
) -> Result<(), &'static str> {
    if unsafe { RegisterClassExW(class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS } {
        return Err(err);
    }
    Ok(())
}

/// Converts a clamped tab width (1..=16 characters) into Win32 `EM_SETTABSTOPS` dialog units.
pub(crate) fn tab_stop_dialog_units(tab_width: u8) -> u32 {
    u32::from(crate::settings::clamp_tab_width(tab_width)) * 4
}

pub(super) fn apply_tab_width(edit: HWND, tab_width: u8) {
    let units = tab_stop_dialog_units(tab_width);
    message(edit, EM_SETTABSTOPS_MSG, 1, &units as *const u32 as isize);
}

fn rect_intersection_area(a: RECT, b: RECT) -> i64 {
    let x = (a.right.min(b.right) - a.left.max(b.left)).max(0) as i64;
    let y = (a.bottom.min(b.bottom) - a.top.max(b.top)).max(0) as i64;
    x * y
}

/// Pure multi-monitor clamping helper for saved window placement.
///
/// Ensures saved virtual-screen coordinates stay visible on a currently attached monitor work
/// area (`rcWork`), falling back to `primary_work` when a previously used monitor has been
/// disconnected or resized so the window never opens off-screen.
pub(crate) fn clamp_placement_to_work_areas(
    saved_x: Option<i32>,
    saved_y: Option<i32>,
    width: i32,
    height: i32,
    work_areas: &[RECT],
    primary_work: Option<RECT>,
) -> (Option<i32>, Option<i32>, i32, i32) {
    let fallback = primary_work.or_else(|| work_areas.first().copied());
    let (Some(x), Some(y)) = (saved_x, saved_y) else {
        if let Some(work) = fallback {
            let work_w = (work.right - work.left).max(1);
            let work_h = (work.bottom - work.top).max(1);
            return (
                None,
                None,
                width.min(work_w).max(1),
                height.min(work_h).max(1),
            );
        }
        return (None, None, width.max(1), height.max(1));
    };

    if work_areas.is_empty() && fallback.is_none() {
        return (Some(x), Some(y), width.max(1), height.max(1));
    }

    let saved_rect = RECT {
        left: x,
        top: y,
        right: x.saturating_add(width.max(1)),
        bottom: y.saturating_add(height.max(1)),
    };
    let min_vis_w = width.clamp(1, 120);
    let min_vis_h = height.clamp(1, 80);

    let best = work_areas
        .iter()
        .copied()
        .filter(|work| {
            let overlap_w =
                (saved_rect.right.min(work.right) - saved_rect.left.max(work.left)).max(0);
            let overlap_h =
                (saved_rect.bottom.min(work.bottom) - saved_rect.top.max(work.top)).max(0);
            let title_reachable = y >= work.top - 8 && y < work.bottom - min_vis_h.min(32);
            overlap_w >= min_vis_w && overlap_h >= min_vis_h && title_reachable
        })
        .max_by_key(|&work| rect_intersection_area(saved_rect, work))
        .or(fallback);

    let Some(target) = best else {
        return (Some(x), Some(y), width.max(1), height.max(1));
    };
    let work_w = (target.right - target.left).max(1);
    let work_h = (target.bottom - target.top).max(1);
    let clamped_w = width.min(work_w).max(1);
    let clamped_h = height.min(work_h).max(1);
    let max_x = (target.right - clamped_w).max(target.left);
    let max_y = (target.bottom - clamped_h).max(target.top);
    (
        Some(x.clamp(target.left, max_x)),
        Some(y.clamp(target.top, max_y)),
        clamped_w,
        clamped_h,
    )
}

unsafe extern "system" fn collect_monitor_work_area(
    monitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    data: LPARAM,
) -> i32 {
    let out = unsafe { &mut *(data as *mut (Vec<RECT>, Option<RECT>)) };
    let mut info: MONITORINFO = unsafe { zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
        out.0.push(info.rcWork);
        if info.dwFlags & MONITORINFOF_PRIMARY_FLAG != 0 {
            out.1 = Some(info.rcWork);
        }
    }
    1
}

fn enum_monitor_work_areas() -> (Vec<RECT>, Option<RECT>) {
    let mut out: (Vec<RECT>, Option<RECT>) = (Vec::new(), None);
    unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect_monitor_work_area),
            &mut out as *mut (Vec<RECT>, Option<RECT>) as LPARAM,
        );
    }
    out
}

fn monitor_work_area_for_rect(rect: RECT) -> Option<RECT> {
    let monitor = unsafe { MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_null() {
        return None;
    }
    let mut info: MONITORINFO = unsafe { zeroed() };
    info.cbSize = size_of::<MONITORINFO>() as u32;
    (unsafe { GetMonitorInfoW(monitor, &mut info) } != 0).then_some(info.rcWork)
}

pub(super) fn clamp_window_pos(point: POINT, width: i32, height: i32, dpi: u32) -> (i32, i32) {
    let mut x = point.x - chrome::scale_dpi(140, dpi);
    let mut y = point.y - chrome::scale_dpi(22, dpi);
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    if !monitor.is_null() {
        let mut info: MONITORINFO = unsafe { zeroed() };
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            let work = info.rcWork;
            let max_x = (work.right - width).max(work.left);
            let max_y = (work.bottom - height).max(work.top);
            x = x.clamp(work.left, max_x);
            y = y.clamp(work.top, max_y);
        }
    }
    (x, y)
}

pub(super) fn copy_to_clipboard(hwnd: HWND, text: &str) -> bool {
    let utf16 = wide(text);
    let bytes = utf16.len() * size_of::<u16>();
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        EmptyClipboard();
        let mem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if mem.is_null() {
            CloseClipboard();
            return false;
        }
        let ptr = GlobalLock(mem) as *mut u16;
        if ptr.is_null() {
            GlobalFree(mem);
            CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
        GlobalUnlock(mem);
        let ok = !SetClipboardData(CF_UNICODETEXT_CLIP, mem).is_null();
        if !ok {
            GlobalFree(mem);
        }
        CloseClipboard();
        ok
    }
}

pub(super) fn init_win32_classes() -> Result<(HINSTANCE, u32, HWND), &'static str> {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if LoadLibraryExW(w!("Msftedit.dll"), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32).is_null() {
            return Err("Lightpad couldn't load Windows Rich Edit.");
        }
        let instance = GetModuleHandleW(null());
        let mut icon = LoadImageW(
            instance,
            APP_ICON_ID as *const u16,
            IMAGE_ICON,
            0,
            0,
            LR_DEFAULTSIZE | LR_SHARED,
        ) as HICON;
        if icon.is_null() {
            icon = LoadIconW(
                null_mut(),
                windows_sys::Win32::UI::WindowsAndMessaging::IDI_APPLICATION,
            );
        }
        let mut icon_sm = LoadImageW(
            instance,
            APP_ICON_ID as *const u16,
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
            LR_SHARED,
        ) as HICON;
        if icon_sm.is_null() {
            icon_sm = icon;
        }
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            hCursor: LoadCursorW(
                null_mut(),
                windows_sys::Win32::UI::WindowsAndMessaging::IDC_ARROW,
            ),
            hIcon: icon,
            hIconSm: icon_sm,
            lpszClassName: w!("Lightpad.Main"),
            ..zeroed()
        };
        register_window_class(&class, "Lightpad couldn't register its window.")?;
        let notify_class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(notify_proc),
            hInstance: instance,
            lpszClassName: NOTIFY_CLASS_NAME,
            ..zeroed()
        };
        register_window_class(
            &notify_class,
            "Lightpad couldn't register its notification window.",
        )?;
        let toast_class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(toast_proc),
            hInstance: instance,
            lpszClassName: TOAST_CLASS_NAME,
            ..zeroed()
        };
        register_window_class(
            &toast_class,
            "Lightpad couldn't register its toast overlay.",
        )?;
        let notify_hwnd = CreateWindowExW(
            0,
            NOTIFY_CLASS_NAME,
            w!(""),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            instance,
            null(),
        );
        Ok((instance, GetCurrentThreadId(), notify_hwnd))
    }
}

pub(super) fn create_main_hwnd(
    instance: HINSTANCE,
    window_width: i32,
    window_height: i32,
    at: Option<POINT>,
    saved_pos: Option<(i32, i32)>,
) -> Option<(HWND, Chrome)> {
    let initial_dpi = unsafe {
        let dc = GetDC(null_mut());
        if !dc.is_null() {
            let d = GetDeviceCaps(dc, LOGPIXELSX as i32).max(96) as u32;
            ReleaseDC(null_mut(), dc);
            d
        } else {
            96
        }
    };
    let raw_w = chrome::scale_dpi(window_width, initial_dpi);
    let raw_h = chrome::scale_dpi(window_height, initial_dpi);
    let (x, y, init_w, init_h) = if let Some(point) = at {
        let (cx, cy) = clamp_window_pos(point, raw_w, raw_h, initial_dpi);
        (cx, cy, raw_w, raw_h)
    } else if let Some((sx, sy)) = saved_pos {
        let (work_areas, primary_work) = enum_monitor_work_areas();
        let (cx, cy, cw, ch) = clamp_placement_to_work_areas(
            Some(sx),
            Some(sy),
            raw_w,
            raw_h,
            &work_areas,
            primary_work,
        );
        (
            cx.unwrap_or(CW_USEDEFAULT),
            cy.unwrap_or(CW_USEDEFAULT),
            cw,
            ch,
        )
    } else {
        (CW_USEDEFAULT, CW_USEDEFAULT, raw_w, raw_h)
    };
    let initial_title = format!("Lightpad v{}", update::CURRENT_VERSION);
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            w!("Lightpad.Main"),
            wide(&initial_title).as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
            x,
            y,
            init_w,
            init_h,
            null_mut(),
            null_mut(),
            instance,
            null(),
        )
    };
    if hwnd.is_null() {
        return None;
    }
    let actual_dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let chrome = Chrome::new(actual_dpi);
    if actual_dpi != initial_dpi {
        let mut rc = RECT::default();
        let target_w = chrome.scale(window_width);
        let target_h = chrome.scale(window_height);
        if unsafe { GetWindowRect(hwnd, &mut rc) } != 0 {
            let work = monitor_work_area_for_rect(RECT {
                left: rc.left,
                top: rc.top,
                right: rc.left + target_w,
                bottom: rc.top + target_h,
            });
            let areas: Vec<RECT> = work.into_iter().collect();
            let (cx, cy, cw, ch) = clamp_placement_to_work_areas(
                Some(rc.left),
                Some(rc.top),
                target_w,
                target_h,
                &areas,
                work,
            );
            unsafe {
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    cx.unwrap_or(rc.left),
                    cy.unwrap_or(rc.top),
                    cw,
                    ch,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        } else {
            unsafe {
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    0,
                    0,
                    target_w,
                    target_h,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    Some((hwnd, chrome))
}

pub(super) fn create_window_children(
    hwnd: HWND,
    instance: HINSTANCE,
    fonts: &WindowFonts,
    dark: bool,
) -> (Controls, HWND, HWND, HWND) {
    let controls = Controls::new(hwnd, instance);
    let toast = unsafe {
        CreateWindowExW(
            0,
            TOAST_CLASS_NAME,
            w!(""),
            WS_CHILD | WS_CLIPSIBLINGS,
            0,
            0,
            0,
            0,
            hwnd,
            null_mut(),
            instance,
            null(),
        )
    };
    unsafe {
        DragAcceptFiles(hwnd, 1);
        theme_title_bar(hwnd, dark);
    }
    for control in controls.ui_handles() {
        message(control, WM_SETFONT, fonts.ui as usize, 1);
        editor::set_control_dark_theme(control, dark);
    }
    for control in controls.mono_handles() {
        message(control, WM_SETFONT, fonts.list as usize, 1);
        editor::set_control_dark_theme(control, dark);
    }
    // `preview` and `split_clone` are created lazily on first use.
    (controls, null_mut(), null_mut(), toast)
}

pub(super) fn should_clear_split_clone(
    is_non_null: bool,
    has_clone_rev: bool,
    text_len: i32,
) -> bool {
    is_non_null && (has_clone_rev || text_len > 0)
}

#[cfg(test)]
pub(super) fn needs_lazy_hwnd(is_null: bool, requested: bool) -> bool {
    is_null && requested
}

#[cfg(test)]
mod placement_tests {
    use windows_sys::Win32::Foundation::RECT;

    use super::{clamp_placement_to_work_areas, tab_stop_dialog_units};

    #[test]
    fn clamp_placement_keeps_visible_window_on_secondary_monitor() {
        let primary = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let secondary = RECT {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1040,
        };
        let res = clamp_placement_to_work_areas(
            Some(2100),
            Some(120),
            1000,
            700,
            &[primary, secondary],
            Some(primary),
        );
        assert_eq!(res, (Some(2100), Some(120), 1000, 700));
    }

    #[test]
    fn clamp_placement_recovers_disconnected_monitor_to_primary() {
        let primary = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        // Window used to live on a secondary monitor at x=2500 that is now unplugged.
        let (x, y, w, h) = clamp_placement_to_work_areas(
            Some(2500),
            Some(150),
            1000,
            700,
            &[primary],
            Some(primary),
        );
        assert_eq!(x, Some(920));
        assert_eq!(y, Some(150));
        assert_eq!((w, h), (1000, 700));

        // Window larger than a smaller laptop screen clamps both size and origin.
        let small = RECT {
            left: 0,
            top: 0,
            right: 1280,
            bottom: 720,
        };
        let (sx, sy, sw, sh) = clamp_placement_to_work_areas(
            Some(-1600),
            Some(-400),
            1600,
            900,
            &[small],
            Some(small),
        );
        assert_eq!((sx, sy, sw, sh), (Some(0), Some(0), 1280, 720));

        // Missing saved coordinates keep CW_USEDEFAULT intent while clamping oversized dimensions.
        let (nx, ny, nw, nh) =
            clamp_placement_to_work_areas(None, None, 1600, 900, &[small], Some(small));
        assert_eq!((nx, ny, nw, nh), (None, None, 1280, 720));
    }

    #[test]
    fn tab_stop_dialog_units_clamps_safely() {
        assert_eq!(tab_stop_dialog_units(0), 4);
        assert_eq!(tab_stop_dialog_units(2), 8);
        assert_eq!(tab_stop_dialog_units(4), 16);
        assert_eq!(tab_stop_dialog_units(8), 32);
        assert_eq!(tab_stop_dialog_units(99), 64);
    }
}
