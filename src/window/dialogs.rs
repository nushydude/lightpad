//! Message boxes, the `ModalUi` / `ModalDialog` abstractions, the file dialog and the copy toast.

use super::*;
use crate::window::dialogs_custom::{
    show_picker_dialog, show_recovery_close_dialog, show_update_dialog,
};

impl Window {
    pub(super) fn show_toast(&mut self, text: impl Into<String>) {
        self.toast.text = Some(text.into());
        self.layout_toast();
        unsafe { SetTimer(self.hwnd, TOAST_TIMER, TOAST_DURATION_MS, None) };
    }

    /// Without a status bar, a new notice appears as a toast.
    pub(super) fn toast_notice(&mut self) {
        if !self.chrome.is_distraction_free() {
            self.toast.last_notice.clear();
        } else if self.toast.last_notice != self.notice {
            self.toast.last_notice.clone_from(&self.notice);
            if !self.notice.is_empty() {
                self.show_toast(self.notice.clone());
            }
        }
    }

    pub(super) fn hide_toast(&mut self) {
        unsafe { KillTimer(self.hwnd, TOAST_TIMER) };
        self.toast.text = None;
        if !self.toast.hwnd.is_null() {
            unsafe { ShowWindow(self.toast.hwnd, SW_HIDE) };
        }
    }

    pub(super) fn layout_toast(&self) {
        if self.toast.hwnd.is_null() {
            return;
        }
        let Some(label) = self.toast.text.as_deref() else {
            unsafe { ShowWindow(self.toast.hwnd, SW_HIDE) };
            return;
        };
        let rc = client(self.hwnd);
        let (editor_top, editor_h, _) = self.editor_vertical_bounds();
        let bottom_limit = editor_top + editor_h;
        let text_w = self.chrome.measure_toast_text(label);
        let rect = self
            .chrome
            .toast_rect(rc.right, bottom_limit, editor_top, text_w);
        let w = (rect.right - rect.left).max(1);
        let h = (rect.bottom - rect.top).max(1);
        let radius = self.chrome.scale(14);
        unsafe {
            let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, radius, radius);
            if !rgn.is_null() && SetWindowRgn(self.toast.hwnd, rgn, 0) == 0 {
                DeleteObject(rgn);
            }
            SetWindowPos(
                self.toast.hwnd,
                HWND_TOP,
                rect.left,
                rect.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            InvalidateRect(self.toast.hwnd, null(), 0);
        }
    }
}

pub(super) trait ModalUi {
    fn alert(&mut self, hwnd: HWND, text: &str);
    fn info(&mut self, hwnd: HWND, title: &str, text: &str);
    fn open_dialog(&mut self, hwnd: HWND) -> Vec<PathBuf>;
    fn save_dialog(&mut self, hwnd: HWND, initial: &str) -> Option<PathBuf>;
    fn confirm_save(&mut self, hwnd: HWND, label: &str) -> i32;
    fn confirm_conflict_reload(&mut self, hwnd: HWND, label: &str) -> bool;
    fn confirm_reopen_encoding(&mut self, hwnd: HWND, label: &str, encoding: Encoding) -> bool;
    fn confirm_mixed_eol(&mut self, hwnd: HWND, label: &str, eol: Eol) -> bool;
    fn confirm_altered_text(&mut self, hwnd: HWND, label: &str) -> bool;
    fn confirm_lossy_encoding(
        &mut self,
        hwnd: HWND,
        label: &str,
        encoding: Encoding,
        lossy_count: usize,
    ) -> bool;
    fn confirm_lossy_save(
        &mut self,
        hwnd: HWND,
        label: &str,
        encoding: Encoding,
        lossy_count: usize,
    ) -> LossySaveChoice;
    fn show_picker(
        &mut self,
        hwnd: HWND,
        title: &str,
        items: &[PickerItem],
        dark: bool,
    ) -> Option<usize>;
    fn recovery_close_choice(
        &mut self,
        hwnd: HWND,
        reason: &str,
        dark: bool,
    ) -> Option<RecoveryCloseChoice>;
    fn confirm_update(&mut self, hwnd: HWND, info: &UpdateInfo, dark: bool) -> bool;
}

pub(super) struct Win32ModalUi;

impl ModalUi for Win32ModalUi {
    fn alert(&mut self, hwnd: HWND, text: &str) {
        alert(hwnd, text);
    }

    fn info(&mut self, hwnd: HWND, title: &str, text: &str) {
        centered_message_box(hwnd, text, title, MB_OK | MB_ICONINFORMATION);
    }

    fn open_dialog(&mut self, hwnd: HWND) -> Vec<PathBuf> {
        file_dialog(hwnd, false, None)
    }

    fn save_dialog(&mut self, hwnd: HWND, initial: &str) -> Option<PathBuf> {
        file_dialog(hwnd, true, Some(initial)).into_iter().next()
    }

    fn confirm_save(&mut self, hwnd: HWND, label: &str) -> i32 {
        centered_message_box(
            hwnd,
            &format!("Save changes to {label}?"),
            "Lightpad",
            MB_YESNOCANCEL | MB_ICONQUESTION,
        )
    }

    fn confirm_conflict_reload(&mut self, hwnd: HWND, label: &str) -> bool {
        centered_message_box(
            hwnd,
            &format!("Reload {label} from disk?\n\nYour unsaved changes will be lost."),
            "Lightpad",
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDYES
    }

    fn confirm_mixed_eol(&mut self, hwnd: HWND, label: &str, eol: Eol) -> bool {
        centered_message_box(
            hwnd,
            &format!(
                "{label} has mixed line endings. Saving changes all of them to {}.\n\n\
                 To use a different ending, cancel and choose it in File > Line Endings.",
                eol.label()
            ),
            "Lightpad",
            MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDOK
    }

    fn confirm_altered_text(&mut self, hwnd: HWND, label: &str) -> bool {
        centered_message_box(
            hwnd,
            &format!(
                "{label} contains special characters that Lightpad can't keep, such as U+2028 or \
                 U+FFFD. The saved file will have spaces or line breaks in their place.\n\n\
                 Save anyway?"
            ),
            "Lightpad",
            MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDOK
    }

    fn confirm_reopen_encoding(&mut self, hwnd: HWND, label: &str, encoding: Encoding) -> bool {
        centered_message_box(
            hwnd,
            &format!(
                "Reopen {label} as {}?\n\nYour unsaved changes will be lost.",
                encoding.label()
            ),
            "Lightpad",
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDYES
    }

    fn confirm_lossy_encoding(
        &mut self,
        hwnd: HWND,
        label: &str,
        encoding: Encoding,
        lossy_count: usize,
    ) -> bool {
        centered_message_box(
            hwnd,
            &format!(
                "{lossy_count} character{} in {label} cannot be represented in {} and will be replaced with '?' when saved.\n\nSwitch encoding anyway?",
                if lossy_count == 1 { "" } else { "s" },
                encoding.label()
            ),
            "Lightpad",
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
        ) == IDYES
    }

    fn confirm_lossy_save(
        &mut self,
        hwnd: HWND,
        label: &str,
        encoding: Encoding,
        lossy_count: usize,
    ) -> LossySaveChoice {
        let choice = centered_message_box(
            hwnd,
            &format!(
                "{lossy_count} character{} in {label} cannot be represented in {}.\n\n\
                 • Yes — Save as UTF-8 (recommended, preserves all characters)\n\
                 • No — Save as {} anyway (replaces unsupported characters with '?')\n\
                 • Cancel — Do not save",
                if lossy_count == 1 { "" } else { "s" },
                encoding.label(),
                encoding.label(),
            ),
            "Lightpad",
            MB_YESNOCANCEL | MB_ICONWARNING | MB_DEFBUTTON1,
        );
        match choice {
            IDYES => LossySaveChoice::SaveAsUtf8,
            IDNO => LossySaveChoice::SaveLossy,
            _ => LossySaveChoice::Cancel,
        }
    }

    fn recovery_close_choice(
        &mut self,
        hwnd: HWND,
        reason: &str,
        dark: bool,
    ) -> Option<RecoveryCloseChoice> {
        show_recovery_close_dialog(hwnd, reason, dark)
    }

    fn confirm_update(&mut self, hwnd: HWND, info: &UpdateInfo, dark: bool) -> bool {
        show_update_dialog(hwnd, info, dark)
    }

    fn show_picker(
        &mut self,
        hwnd: HWND,
        title: &str,
        items: &[PickerItem],
        dark: bool,
    ) -> Option<usize> {
        show_picker_dialog(hwnd, title, items, dark)
    }
}

#[cfg(test)]
pub(super) struct TestModalUi<'a> {
    pub(super) hooks: &'a mut TestHooks,
}

#[cfg(test)]
impl ModalUi for TestModalUi<'_> {
    fn alert(&mut self, _hwnd: HWND, text: &str) {
        self.hooks.alerts.push(text.to_owned());
    }

    fn info(&mut self, _hwnd: HWND, title: &str, text: &str) {
        self.hooks.infos.push((title.to_owned(), text.to_owned()));
    }

    fn open_dialog(&mut self, _hwnd: HWND) -> Vec<PathBuf> {
        Vec::new()
    }

    fn save_dialog(&mut self, _hwnd: HWND, _initial: &str) -> Option<PathBuf> {
        self.hooks.save_paths.pop_front().flatten()
    }

    fn confirm_save(&mut self, _hwnd: HWND, _label: &str) -> i32 {
        self.hooks.save_prompts.pop_front().unwrap_or(IDCANCEL)
    }

    fn confirm_conflict_reload(&mut self, _hwnd: HWND, _label: &str) -> bool {
        self.hooks
            .conflict_reload_confirms
            .pop_front()
            .unwrap_or(false)
    }

    fn confirm_mixed_eol(&mut self, _hwnd: HWND, _label: &str, _eol: Eol) -> bool {
        self.hooks.mixed_eol_confirms.pop_front().unwrap_or(false)
    }

    fn confirm_altered_text(&mut self, _hwnd: HWND, _label: &str) -> bool {
        self.hooks
            .altered_text_confirms
            .pop_front()
            .unwrap_or(false)
    }

    fn confirm_reopen_encoding(&mut self, _hwnd: HWND, _label: &str, _encoding: Encoding) -> bool {
        self.hooks
            .reopen_encoding_confirms
            .pop_front()
            .unwrap_or(false)
    }

    fn confirm_lossy_encoding(
        &mut self,
        _hwnd: HWND,
        _label: &str,
        _encoding: Encoding,
        _lossy_count: usize,
    ) -> bool {
        self.hooks
            .lossy_encoding_confirms
            .pop_front()
            .unwrap_or(false)
    }

    fn confirm_lossy_save(
        &mut self,
        _hwnd: HWND,
        _label: &str,
        _encoding: Encoding,
        _lossy_count: usize,
    ) -> LossySaveChoice {
        self.hooks
            .lossy_save_choices
            .pop_front()
            .unwrap_or(LossySaveChoice::Cancel)
    }

    fn recovery_close_choice(
        &mut self,
        _hwnd: HWND,
        _reason: &str,
        _dark: bool,
    ) -> Option<RecoveryCloseChoice> {
        self.hooks.recovery_choices.pop_front().flatten()
    }

    fn confirm_update(&mut self, _hwnd: HWND, _info: &UpdateInfo, _dark: bool) -> bool {
        true
    }

    fn show_picker(
        &mut self,
        _hwnd: HWND,
        _title: &str,
        _items: &[PickerItem],
        _dark: bool,
    ) -> Option<usize> {
        self.hooks.picker_choices.pop_front().flatten()
    }
}

thread_local! {
    static CENTER_DIALOG_HOOK: Cell<Option<(HHOOK, HWND)>> = const { Cell::new(None) };
}

fn monitor_work_area(owner: HWND) -> Option<RECT> {
    unsafe {
        let monitor = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() {
            return None;
        }
        let mut info: MONITORINFO = zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        (GetMonitorInfoW(monitor, &mut info) != 0).then_some(info.rcWork)
    }
}

pub(super) fn erase_dialog_bkgnd(hwnd: HWND, hdc: HDC, brush: HBRUSH) -> LRESULT {
    let mut rc = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut rc);
        FillRect(hdc, &rc, brush);
    }
    1
}

pub(super) fn paint_ctl_color(hdc: HDC, fg: u32, bg: u32, brush: HBRUSH) -> LRESULT {
    unsafe {
        SetTextColor(hdc, fg);
        SetBkColor(hdc, bg);
    }
    brush as LRESULT
}

pub(super) fn centered_origin(owner: RECT, dialog: RECT, work: Option<RECT>) -> (i32, i32) {
    let owner_w = owner.right - owner.left;
    let owner_h = owner.bottom - owner.top;
    let dlg_w = (dialog.right - dialog.left).max(0);
    let dlg_h = (dialog.bottom - dialog.top).max(0);
    let mut x = owner.left + (owner_w - dlg_w) / 2;
    let mut y = owner.top + (owner_h - dlg_h) / 2;
    if let Some(work) = work {
        let max_x = (work.right - dlg_w).max(work.left);
        let max_y = (work.bottom - dlg_h).max(work.top);
        x = x.clamp(work.left, max_x);
        y = y.clamp(work.top, max_y);
    }
    (x, y)
}

/// Computes DPI-scaled `(x, y, width, height)` for a modal dialog, clamping size to the monitor
/// work area and centering on the work area when the owner is missing or minimized (`IsIconic`).
pub(super) fn modal_dialog_bounds(
    base_w: i32,
    base_h: i32,
    dpi: u32,
    owner_rect: Option<RECT>,
    owner_minimized: bool,
    work: Option<RECT>,
) -> (i32, i32, i32, i32) {
    let eff_dpi = if dpi == 0 { 96 } else { dpi };
    let scale = |v: i32| ((v as i64 * eff_dpi as i64 + 48) / 96).max(1) as i32;
    let mut win_w = scale(base_w);
    let mut win_h = scale(base_h);
    if let Some(w) = work {
        let work_w = (w.right - w.left).max(1);
        let work_h = (w.bottom - w.top).max(1);
        let margin = scale(16);
        let max_w = if work_w > margin * 2 + scale(120) {
            work_w - margin * 2
        } else {
            work_w
        };
        let max_h = if work_h > margin * 2 + scale(120) {
            work_h - margin * 2
        } else {
            work_h
        };
        win_w = win_w.min(max_w).max(1);
        win_h = win_h.min(max_h).max(1);
    }
    let dlg_rect = RECT {
        left: 0,
        top: 0,
        right: win_w,
        bottom: win_h,
    };
    let anchor = if owner_minimized {
        work
    } else {
        owner_rect.or(work)
    };
    let (x, y) = match anchor {
        Some(rect) => centered_origin(rect, dlg_rect, work),
        None => (CW_USEDEFAULT, CW_USEDEFAULT),
    };
    (x, y, win_w, win_h)
}

unsafe extern "system" fn center_dialog_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HCBT_ACTIVATE as i32 {
        if let Some((hook, owner)) = CENTER_DIALOG_HOOK.with(Cell::take) {
            unsafe { UnhookWindowsHookEx(hook) };
            let dlg = wparam as HWND;
            let mut owner_rect: RECT = unsafe { zeroed() };
            let mut dlg_rect: RECT = unsafe { zeroed() };
            if !dlg.is_null()
                && unsafe { GetWindowRect(owner, &mut owner_rect) } != 0
                && unsafe { GetWindowRect(dlg, &mut dlg_rect) } != 0
            {
                let work = monitor_work_area(owner);
                let (x, y) = centered_origin(owner_rect, dlg_rect, work);
                unsafe {
                    SetWindowPos(
                        dlg,
                        null_mut(),
                        x,
                        y,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

fn centered_message_box(hwnd: HWND, text: &str, title: &str, flags: u32) -> i32 {
    let can_center = !hwnd.is_null() && unsafe { IsWindow(hwnd) != 0 && IsIconic(hwnd) == 0 };
    if can_center {
        let hook = unsafe {
            SetWindowsHookExW(
                WH_CBT,
                Some(center_dialog_hook),
                null_mut(),
                GetCurrentThreadId(),
            )
        };
        if !hook.is_null() {
            if let Some((prev, _)) =
                CENTER_DIALOG_HOOK.with(|cell| cell.replace(Some((hook, hwnd))))
            {
                unsafe { UnhookWindowsHookEx(prev) };
            }
        }
    }
    let result = unsafe { MessageBoxW(hwnd, wide(text).as_ptr(), wide(title).as_ptr(), flags) };
    if let Some((hook, _)) = CENTER_DIALOG_HOOK.with(Cell::take) {
        unsafe { UnhookWindowsHookEx(hook) };
    }
    result
}

pub(super) fn alert(hwnd: HWND, text: &str) {
    centered_message_box(hwnd, text, "Lightpad", MB_OK | MB_ICONWARNING);
}

const SS_NOPREFIX_STYLE: u32 = 0x0080;

pub(super) struct ModalDialog {
    hwnd: HWND,
    owner: HWND,
    instance: HINSTANCE,
    dpi: u32,
    pub(super) client_w: i32,
    pub(super) client_h: i32,
    pub(super) palette: Palette,
    pub(super) paper_brush: HBRUSH,
    dark: bool,
    owned_gdi: Vec<HGDIOBJ>,
    destroyed: bool,
}

impl ModalDialog {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn open(
        owner: HWND,
        once: &std::sync::Once,
        class_name: *const u16,
        wnd_proc: WNDPROC,
        title: *const u16,
        base_w: i32,
        base_h: i32,
        dark: bool,
    ) -> Option<Self> {
        let instance = unsafe { GetModuleHandleW(null()) };
        once.call_once(|| {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: wnd_proc,
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: null_mut(),
                hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: class_name,
                hIconSm: null_mut(),
            };
            unsafe { RegisterClassExW(&wc) };
        });

        let dpi = if !owner.is_null() && unsafe { IsWindow(owner) != 0 } {
            let d = unsafe { GetDpiForWindow(owner) };
            if d > 0 { d } else { 96 }
        } else {
            let d = unsafe { GetDpiForSystem() };
            if d > 0 { d } else { 96 }
        };
        let (owner_rect, owner_minimized, work) =
            if !owner.is_null() && unsafe { IsWindow(owner) != 0 } {
                let minimized = unsafe { IsIconic(owner) != 0 };
                let rect = if minimized {
                    None
                } else {
                    let mut rc: RECT = unsafe { zeroed() };
                    (unsafe { GetWindowRect(owner, &mut rc) } != 0).then_some(rc)
                };
                (rect, minimized, monitor_work_area(owner))
            } else {
                (None, false, None)
            };
        let (x, y, win_w, win_h) =
            modal_dialog_bounds(base_w, base_h, dpi, owner_rect, owner_minimized, work);

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_DLGMODALFRAME,
                class_name,
                title,
                WS_POPUP | WS_CAPTION | WS_SYSMENU,
                x,
                y,
                win_w,
                win_h,
                owner,
                null_mut(),
                instance,
                null(),
            )
        };
        if hwnd.is_null() {
            return None;
        }
        let actual_dpi = unsafe { GetDpiForWindow(hwnd) };
        let dpi = if actual_dpi > 0 && actual_dpi != dpi {
            let (x2, y2, w2, h2) = modal_dialog_bounds(
                base_w,
                base_h,
                actual_dpi,
                owner_rect,
                owner_minimized,
                monitor_work_area(hwnd),
            );
            unsafe {
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    x2,
                    y2,
                    w2,
                    h2,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            actual_dpi
        } else if actual_dpi > 0 {
            actual_dpi
        } else {
            dpi
        };

        theme_title_bar(hwnd, dark);
        let mut client = RECT::default();
        unsafe { GetClientRect(hwnd, &mut client) };
        let palette = Palette::for_theme(dark);
        let paper_brush = unsafe { CreateSolidBrush(palette.paper) };

        Some(Self {
            hwnd,
            owner,
            instance,
            dpi,
            client_w: client.right - client.left,
            client_h: client.bottom - client.top,
            palette,
            paper_brush,
            dark,
            owned_gdi: Vec::new(),
            destroyed: false,
        })
    }

    pub(super) fn scale(&self, v: i32) -> i32 {
        let dpi = if self.dpi == 0 { 96 } else { self.dpi };
        ((v as i64 * dpi as i64 + 48) / 96).max(1) as i32
    }

    pub(super) fn font(&mut self, height_px: i32, weight: i32) -> HFONT {
        let hfont = unsafe {
            CreateFontW(
                -self.scale(height_px),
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
                w!("Segoe UI"),
            )
        };
        self.owned_gdi.push(hfont as HGDIOBJ);
        hfont
    }

    pub(super) fn brush(&mut self, color: u32) -> HBRUSH {
        let hbrush = unsafe { CreateSolidBrush(color) };
        self.owned_gdi.push(hbrush as HGDIOBJ);
        hbrush
    }

    pub(super) fn label(
        &self,
        text: *const u16,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: usize,
    ) -> HWND {
        self.child(0, w!("STATIC"), text, SS_NOPREFIX_STYLE, x, y, w, h, id)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn button(
        &self,
        text: *const u16,
        default: bool,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: usize,
    ) -> HWND {
        let style = WS_TABSTOP
            | if default {
                BS_DEFPUSHBUTTON
            } else {
                BS_PUSHBUTTON
            } as u32;
        self.child(0, w!("BUTTON"), text, style, x, y, w, h, id)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn child(
        &self,
        ex_style: u32,
        class: *const u16,
        text: *const u16,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        id: usize,
    ) -> HWND {
        unsafe {
            CreateWindowExW(
                ex_style,
                class,
                text,
                WS_CHILD | WS_VISIBLE | style,
                x,
                y,
                w,
                h,
                self.hwnd,
                id as HMENU,
                self.instance,
                null(),
            )
        }
    }

    pub(super) fn style_controls(&self, controls: &[HWND], font: HFONT) {
        for &ctrl in controls {
            message(ctrl, WM_SETFONT, font as usize, 0);
            editor::set_control_dark_theme(ctrl, self.dark);
        }
    }

    pub(super) fn run<S>(
        &mut self,
        state: &S,
        done: impl Fn(&S) -> bool,
        focus: HWND,
        mut handle_msg: impl FnMut(HWND, &MSG) -> bool,
    ) {
        unsafe { SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, state as *const S as isize) };
        let was_enabled = !self.owner.is_null() && unsafe { IsWindowEnabled(self.owner) != 0 };
        if !self.owner.is_null() {
            unsafe { EnableWindow(self.owner, 0) };
        }
        unsafe {
            ShowWindow(self.hwnd, SW_SHOWNORMAL);
            SetForegroundWindow(self.hwnd);
        }
        if !focus.is_null() {
            unsafe { SetFocus(focus) };
        }

        let mut msg: MSG = unsafe { zeroed() };
        while !done(state) {
            let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
            if ret <= 0 {
                if ret == 0 {
                    unsafe { PostQuitMessage(msg.wParam as i32) };
                }
                break;
            }
            if !handle_msg(self.hwnd, &msg) {
                unsafe {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }

        if was_enabled {
            unsafe { EnableWindow(self.owner, 1) };
        }
        if !self.owner.is_null()
            && unsafe { IsWindow(self.owner) != 0 && IsIconic(self.owner) == 0 }
        {
            unsafe { SetActiveWindow(self.owner) };
        }
        unsafe {
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            DestroyWindow(self.hwnd);
        }
        self.destroyed = true;
    }
}

impl Drop for ModalDialog {
    fn drop(&mut self) {
        if !self.destroyed && !self.hwnd.is_null() {
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                DestroyWindow(self.hwnd);
            }
        }
        unsafe { DeleteObject(self.paper_brush as HGDIOBJ) };
        for obj in self.owned_gdi.drain(..) {
            if !obj.is_null() {
                unsafe { DeleteObject(obj) };
            }
        }
    }
}

fn file_dialog(hwnd: HWND, save: bool, initial: Option<&str>) -> Vec<PathBuf> {
    let mut buffer = vec![0u16; 32_768];
    if let Some(initial) = initial {
        let path = wide(initial);
        if path.len() < buffer.len() {
            buffer[..path.len()].copy_from_slice(&path);
        }
    }
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: w!(
            "All files (*.*)\0*.*\0Supported files\0*.txt;*.log;*.ini;*.cfg;*.conf;*.env;*.csv;*.md;*.markdown;*.json;*.jsonc;*.xml;*.svg;*.html;*.htm;*.css;*.js;*.jsx;*.mjs;*.cjs;*.ts;*.tsx;*.mts;*.cts;*.rs;*.py;*.toml;*.yaml;*.yml;*.sh;*.bash;*.zsh;*.sql\0Text & Markdown (*.txt, *.md, *.log)\0*.txt;*.log;*.md;*.markdown\0Data & Config (*.json, *.toml, *.yaml, *.xml, *.ini)\0*.json;*.jsonc;*.toml;*.yaml;*.yml;*.xml;*.ini;*.cfg;*.conf;*.env;*.csv\0Web & Code (*.html, *.css, *.js, *.ts, *.rs, *.py, *.sh, *.sql)\0*.html;*.htm;*.css;*.js;*.jsx;*.mjs;*.cjs;*.ts;*.tsx;*.mts;*.cts;*.rs;*.py;*.sh;*.bash;*.zsh;*.sql;*.svg\0\0"
        ),
        nFilterIndex: 1,
        lpstrFile: buffer.as_mut_ptr(),
        nMaxFile: buffer.len() as u32,
        Flags: OFN_EXPLORER
            | OFN_NOCHANGEDIR
            | OFN_PATHMUSTEXIST
            | OFN_HIDEREADONLY
            | if save {
                OFN_OVERWRITEPROMPT
            } else {
                OFN_FILEMUSTEXIST | OFN_ALLOWMULTISELECT
            },
        ..unsafe { zeroed() }
    };
    let accepted = unsafe {
        if save {
            GetSaveFileNameW(&mut dialog)
        } else {
            GetOpenFileNameW(&mut dialog)
        }
    };
    if accepted == 0 {
        let error = unsafe { CommDlgExtendedError() };
        if error != 0 {
            alert(
                hwnd,
                &format!("Windows couldn't open the file picker (error {error:#x})."),
            );
        }
        return Vec::new();
    }
    let mut paths = buffer
        .split(|&unit| unit == 0)
        .take_while(|part| !part.is_empty())
        .map(|part| PathBuf::from(OsString::from_wide(part)));
    let Some(first) = paths.next() else {
        return Vec::new();
    };
    let children: Vec<_> = paths.map(|name| first.join(name)).collect();
    if children.is_empty() {
        vec![first]
    } else {
        children
    }
}

fn format_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        if idx > 0 && (s.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub(super) fn format_copy_toast(char_count: usize, cursor_count: usize) -> String {
    if char_count == 0 && cursor_count <= 1 {
        return "✓ Copied to clipboard".into();
    }
    let unit = if char_count == 1 { "char" } else { "chars" };
    let count = format_thousands(char_count);
    if cursor_count > 1 {
        format!("✓ Copied {count} {unit} ({cursor_count} cursors)")
    } else {
        format!("✓ Copied {count} {unit}")
    }
}

pub(super) unsafe extern "system" fn toast_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let parent = unsafe { GetParent(hwnd) };
            let painted = with_app(|app| {
                let idx = app.index(parent)?;
                let win = &app.windows[idx];
                let text = win.toast.text.as_deref().unwrap_or("");
                win.chrome.paint_toast(hwnd, text, win.dark);
                Some(())
            })
            .flatten()
            .is_some();
            if painted {
                return 0;
            }
            unsafe {
                let mut ps: PAINTSTRUCT = zeroed();
                BeginPaint(hwnd, &mut ps);
                EndPaint(hwnd, &ps);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modal_dialog_bounds_scales_and_clamps_to_work_area() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1024,
            bottom: 720,
        };
        // Normal 96 DPI centered on owner.
        let owner = RECT {
            left: 100,
            top: 80,
            right: 900,
            bottom: 680,
        };
        let (x, y, w, h) = modal_dialog_bounds(540, 440, 96, Some(owner), false, Some(work));
        assert_eq!((w, h), (540, 440));
        assert_eq!(x, 100 + (800 - 540) / 2);
        assert_eq!(y, 80 + (600 - 440) / 2);

        // 200% DPI on a compact monitor clamps cleanly inside work area with margin.
        let (x2, y2, w2, h2) = modal_dialog_bounds(560, 440, 192, Some(owner), false, Some(work));
        assert!(w2 <= 1024 && h2 <= 720);
        assert!(x2 >= work.left && x2 + w2 <= work.right);
        assert!(y2 >= work.top && y2 + h2 <= work.bottom);

        // Zero DPI falls back to 96 DPI instead of collapsing to 1x1.
        let (_, _, w0, h0) = modal_dialog_bounds(500, 220, 0, Some(owner), false, Some(work));
        assert_eq!((w0, h0), (500, 220));
    }

    #[test]
    fn modal_dialog_bounds_centers_on_work_area_when_owner_is_minimized() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let iconic_rect = RECT {
            left: -32000,
            top: -32000,
            right: -31840,
            bottom: -31972,
        };
        let (x, y, w, h) = modal_dialog_bounds(540, 440, 96, Some(iconic_rect), true, Some(work));
        assert_eq!((w, h), (540, 440));
        assert_eq!(x, (1920 - 540) / 2);
        assert_eq!(y, (1040 - 440) / 2);

        // No owner and no work area falls back to CW_USEDEFAULT.
        let (ux, uy, uw, uh) = modal_dialog_bounds(500, 220, 96, None, false, None);
        assert_eq!((ux, uy, uw, uh), (CW_USEDEFAULT, CW_USEDEFAULT, 500, 220));
    }
}
