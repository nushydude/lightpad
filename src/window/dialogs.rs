//! Message boxes, the update, recovery and picker dialogs, the file dialog and the copy toast.

use super::*;

impl Window {
    pub(super) fn show_toast(&mut self, text: impl Into<String>) {
        self.toast_text = Some(text.into());
        self.layout_toast();
        unsafe { SetTimer(self.hwnd, TOAST_TIMER, TOAST_DURATION_MS, None) };
    }

    /// Without a status bar, a new notice appears as a toast.
    pub(super) fn toast_notice(&mut self) {
        if !self.chrome.is_distraction_free() {
            self.toasted.clear();
        } else if self.toasted != self.notice {
            self.toasted.clone_from(&self.notice);
            if !self.notice.is_empty() {
                self.show_toast(self.notice.clone());
            }
        }
    }

    pub(super) fn hide_toast(&mut self) {
        unsafe { KillTimer(self.hwnd, TOAST_TIMER) };
        self.toast_text = None;
        if !self.toast.is_null() {
            unsafe { ShowWindow(self.toast, SW_HIDE) };
        }
    }

    pub(super) fn layout_toast(&self) {
        if self.toast.is_null() {
            return;
        }
        let Some(label) = self.toast_text.as_deref() else {
            unsafe { ShowWindow(self.toast, SW_HIDE) };
            return;
        };
        let rc = client(self.hwnd);
        let editor_top = self.chrome.top() + self.banner_height() + self.panel_height();
        let status_top = (rc.bottom - self.chrome.bottom()).max(editor_top);
        let bottom_limit = (status_top - self.results_height()).max(editor_top);
        let text_w = self.chrome.measure_toast_text(label);
        let rect = self
            .chrome
            .toast_rect(rc.right, bottom_limit, editor_top, text_w);
        let w = (rect.right - rect.left).max(1);
        let h = (rect.bottom - rect.top).max(1);
        let radius = self.chrome.scale(14);
        unsafe {
            let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, radius, radius);
            if !rgn.is_null() && SetWindowRgn(self.toast, rgn, 1) == 0 {
                DeleteObject(rgn);
            }
            SetWindowPos(
                self.toast,
                HWND_TOP,
                rect.left,
                rect.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            InvalidateRect(self.toast, null(), 0);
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
        confirm_save_prompt(hwnd, label)
    }

    fn confirm_conflict_reload(&mut self, hwnd: HWND, label: &str) -> bool {
        confirm_conflict_reload_prompt(hwnd, label)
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

fn confirm_save_prompt(hwnd: HWND, label: &str) -> i32 {
    centered_message_box(
        hwnd,
        &format!("Save changes to {label}?"),
        "Lightpad",
        MB_YESNOCANCEL | MB_ICONQUESTION,
    )
}

fn confirm_conflict_reload_prompt(hwnd: HWND, label: &str) -> bool {
    centered_message_box(
        hwnd,
        &format!("Reload {label} from disk?\n\nYour unsaved changes will be lost."),
        "Lightpad",
        MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2,
    ) == IDYES
}

thread_local! {
    static CENTER_DIALOG_HOOK: Cell<Option<(HHOOK, HWND)>> = const { Cell::new(None) };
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
                let work = unsafe {
                    let monitor = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
                    if monitor.is_null() {
                        None
                    } else {
                        let mut info: MONITORINFO = zeroed();
                        info.cbSize = size_of::<MONITORINFO>() as u32;
                        (GetMonitorInfoW(monitor, &mut info) != 0).then_some(info.rcWork)
                    }
                };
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

const UPDATE_DLG_SUBTITLE_ID: i32 = 902;

const UPDATE_DLG_GITHUB_ID: u16 = 903;

struct UpdateDialogState {
    palette: Palette,
    paper_brush: HBRUSH,
    input_brush: HBRUSH,
    notes_edit: HWND,
    compare_url: String,
    done: Cell<bool>,
    accepted: Cell<bool>,
}

unsafe extern "system" fn update_dialog_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const UpdateDialogState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }
    let state = unsafe { &*ptr };
    match msg {
        WM_ERASEBKGND => {
            let mut rc = RECT::default();
            unsafe {
                GetClientRect(hwnd, &mut rc);
                FillRect(w as HDC, &rc, state.paper_brush);
            }
            1
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let hdc = w as HDC;
            let ctrl = l as HWND;
            if ctrl == state.notes_edit {
                unsafe {
                    SetTextColor(hdc, state.palette.ink);
                    SetBkColor(hdc, state.palette.input_bg);
                }
                state.input_brush as LRESULT
            } else {
                let id = unsafe { GetDlgCtrlID(ctrl) };
                let color = if id == UPDATE_DLG_SUBTITLE_ID {
                    state.palette.muted
                } else {
                    state.palette.ink
                };
                unsafe {
                    SetTextColor(hdc, color);
                    SetBkColor(hdc, state.palette.paper);
                }
                state.paper_brush as LRESULT
            }
        }
        WM_CTLCOLORBTN => {
            unsafe { SetBkColor(w as HDC, state.palette.paper) };
            state.paper_brush as LRESULT
        }
        WM_COMMAND => {
            let id = w as u16;
            if id == IDOK as u16 {
                state.accepted.set(true);
                state.done.set(true);
                return 0;
            } else if id == IDCANCEL as u16 {
                state.accepted.set(false);
                state.done.set(true);
                return 0;
            } else if id == UPDATE_DLG_GITHUB_ID && !state.compare_url.is_empty() {
                unsafe {
                    ShellExecuteW(
                        hwnd,
                        w!("open"),
                        wide(&state.compare_url).as_ptr(),
                        null(),
                        null(),
                        SW_SHOWNORMAL,
                    );
                }
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_CLOSE => {
            state.accepted.set(false);
            state.done.set(true);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

fn create_dialog_font(face: *const u16, height: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            -height,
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
            face,
        )
    }
}

fn show_update_dialog(owner: HWND, info: &UpdateInfo, dark: bool) -> bool {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    let instance = unsafe { GetModuleHandleW(null()) };
    REGISTER.call_once(|| {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(update_dialog_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: null_mut(),
            hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: w!("LightpadUpdateDialog"),
            hIconSm: null_mut(),
        };
        unsafe { RegisterClassExW(&wc) };
    });

    let dpi = if !owner.is_null() {
        let d = unsafe { GetDpiForWindow(owner) };
        if d > 0 { d } else { 96 }
    } else {
        96
    };
    let s = |v: i32| ((v * dpi as i32 + 48) / 96).max(1);
    let win_w = s(540);
    let win_h = s(440);

    let (x, y) = if !owner.is_null() && unsafe { IsWindow(owner) != 0 } {
        let mut owner_rect: RECT = unsafe { zeroed() };
        if unsafe { GetWindowRect(owner, &mut owner_rect) } != 0 {
            let work = unsafe {
                let monitor = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
                if monitor.is_null() {
                    None
                } else {
                    let mut mi: MONITORINFO = zeroed();
                    mi.cbSize = size_of::<MONITORINFO>() as u32;
                    (GetMonitorInfoW(monitor, &mut mi) != 0).then_some(mi.rcWork)
                }
            };
            centered_origin(
                owner_rect,
                RECT {
                    left: 0,
                    top: 0,
                    right: win_w,
                    bottom: win_h,
                },
                work,
            )
        } else {
            (CW_USEDEFAULT, CW_USEDEFAULT)
        }
    } else {
        (CW_USEDEFAULT, CW_USEDEFAULT)
    };

    let dlg = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            w!("LightpadUpdateDialog"),
            w!("Update Lightpad"),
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
    if dlg.is_null() {
        return false;
    }

    let palette = Palette::for_theme(dark);
    let paper_brush = unsafe { CreateSolidBrush(palette.paper) };
    let input_brush = unsafe { CreateSolidBrush(palette.input_bg) };
    let title_font = create_dialog_font(w!("Segoe UI"), s(18), FW_SEMIBOLD as i32);
    let body_font = create_dialog_font(w!("Segoe UI"), s(13), FW_NORMAL as i32);

    theme_title_bar(dlg, dark);

    let mut client = RECT::default();
    unsafe { GetClientRect(dlg, &mut client) };
    let cw = client.right - client.left;
    let ch = client.bottom - client.top;
    let margin = s(18);
    let inner_w = (cw - margin * 2).max(1);

    let title_text = format!("Lightpad v{} is available", info.version);
    let subtitle_text = format!(
        "You are running v{} · {} channel · SHA-256 verified",
        update::CURRENT_VERSION,
        info.channel.label()
    );
    const SS_NOPREFIX_STYLE: u32 = 0x0080;
    let title_lbl = unsafe {
        CreateWindowExW(
            0,
            w!("STATIC"),
            wide(&title_text).as_ptr(),
            WS_CHILD | WS_VISIBLE | SS_NOPREFIX_STYLE,
            margin,
            s(14),
            inner_w,
            s(24),
            dlg,
            901 as HMENU,
            instance,
            null(),
        )
    };
    let subtitle_lbl = unsafe {
        CreateWindowExW(
            0,
            w!("STATIC"),
            wide(&subtitle_text).as_ptr(),
            WS_CHILD | WS_VISIBLE | SS_NOPREFIX_STYLE,
            margin,
            s(40),
            inner_w,
            s(20),
            dlg,
            UPDATE_DLG_SUBTITLE_ID as HMENU,
            instance,
            null(),
        )
    };
    let notes_top = s(68);
    let notes_h = (ch - notes_top - s(56)).max(s(80));
    let body_crlf = crate::search::to_crlf(&info.changelog);
    let notes_edit = unsafe {
        CreateWindowExW(
            0,
            w!("EDIT"),
            wide(&body_crlf).as_ptr(),
            WS_CHILD
                | WS_VISIBLE
                | WS_VSCROLL
                | WS_TABSTOP
                | WS_BORDER
                | ES_MULTILINE as u32
                | ES_AUTOVSCROLL as u32
                | ES_READONLY as u32,
            margin,
            notes_top,
            inner_w,
            notes_h,
            dlg,
            904 as HMENU,
            instance,
            null(),
        )
    };
    let btn_y = ch - s(42);
    let btn_h = s(28);
    let github_w = s(126);
    let later_w = s(86);
    let update_w = s(152);
    let gap = s(8);
    let update_x = cw - margin - update_w;
    let later_x = update_x - gap - later_w;

    let github_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("View on GitHub"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            margin,
            btn_y,
            github_w,
            btn_h,
            dlg,
            UPDATE_DLG_GITHUB_ID as usize as HMENU,
            instance,
            null(),
        )
    };
    let later_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Later"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            later_x,
            btn_y,
            later_w,
            btn_h,
            dlg,
            IDCANCEL as usize as HMENU,
            instance,
            null(),
        )
    };
    let accept_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Update && Relaunch"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            update_x,
            btn_y,
            update_w,
            btn_h,
            dlg,
            IDOK as usize as HMENU,
            instance,
            null(),
        )
    };

    message(title_lbl, WM_SETFONT, title_font as usize, 0);
    for ctrl in [subtitle_lbl, notes_edit, github_btn, later_btn, accept_btn] {
        message(ctrl, WM_SETFONT, body_font as usize, 0);
        editor::set_control_dark_theme(ctrl, dark);
    }
    let h_pad = s(8) & 0xFFFF;
    message(
        notes_edit,
        EM_SETMARGINS,
        (EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize,
        ((h_pad << 16) | h_pad) as isize,
    );

    let state = Box::new(UpdateDialogState {
        palette,
        paper_brush,
        input_brush,
        notes_edit,
        compare_url: info.compare_url.clone(),
        done: Cell::new(false),
        accepted: Cell::new(false),
    });
    unsafe {
        SetWindowLongPtrW(
            dlg,
            GWLP_USERDATA,
            &*state as *const UpdateDialogState as isize,
        )
    };

    let was_enabled = !owner.is_null() && unsafe { IsWindowEnabled(owner) != 0 };
    if !owner.is_null() {
        unsafe { EnableWindow(owner, 0) };
    }
    unsafe {
        ShowWindow(dlg, SW_SHOWNORMAL);
        SetForegroundWindow(dlg);
    }
    message(notes_edit, EM_SETSEL, 0, 0);
    if !accept_btn.is_null() {
        unsafe { SetFocus(accept_btn) };
    }

    let mut msg: MSG = unsafe { zeroed() };
    while !state.done.get() {
        let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ret <= 0 {
            if ret == 0 {
                unsafe { PostQuitMessage(msg.wParam as i32) };
            }
            break;
        }
        if unsafe { IsDialogMessageW(dlg, &msg) } == 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    let accepted = state.accepted.get();
    if was_enabled {
        unsafe { EnableWindow(owner, 1) };
    }
    if !owner.is_null() && unsafe { IsWindow(owner) != 0 } {
        unsafe { SetActiveWindow(owner) };
    }
    unsafe {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        DestroyWindow(dlg);
        DeleteObject(paper_brush);
        DeleteObject(input_brush);
        DeleteObject(title_font);
        DeleteObject(body_font);
    }
    accepted
}

const RECOVERY_DLG_RETRY_ID: u16 = 951;

const RECOVERY_DLG_SAVE_AS_ID: u16 = 952;

const RECOVERY_DLG_DISCARD_ID: u16 = 953;

struct RecoveryDialogState {
    palette: Palette,
    paper_brush: HBRUSH,
    done: Cell<bool>,
    choice: Cell<Option<RecoveryCloseChoice>>,
}

unsafe extern "system" fn recovery_dialog_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RecoveryDialogState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }
    let state = unsafe { &*ptr };
    match msg {
        WM_ERASEBKGND => {
            let mut rc = RECT::default();
            unsafe {
                GetClientRect(hwnd, &mut rc);
                FillRect(w as HDC, &rc, state.paper_brush);
            }
            1
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = w as HDC;
            unsafe {
                SetTextColor(hdc, state.palette.ink);
                SetBkColor(hdc, state.palette.paper);
            }
            state.paper_brush as LRESULT
        }
        WM_COMMAND => {
            let id = w as u16;
            match id {
                RECOVERY_DLG_RETRY_ID => {
                    state.choice.set(Some(RecoveryCloseChoice::Retry));
                    state.done.set(true);
                    return 0;
                }
                RECOVERY_DLG_SAVE_AS_ID => {
                    state.choice.set(Some(RecoveryCloseChoice::SaveAs));
                    state.done.set(true);
                    return 0;
                }
                RECOVERY_DLG_DISCARD_ID => {
                    state.choice.set(Some(RecoveryCloseChoice::Discard));
                    state.done.set(true);
                    return 0;
                }
                _ if id == IDCANCEL as u16 => {
                    state.choice.set(None);
                    state.done.set(true);
                    return 0;
                }
                _ => {}
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_CLOSE => {
            state.choice.set(None);
            state.done.set(true);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

struct PickerDialogState<'a> {
    items: &'a [PickerItem],
    filtered: Vec<usize>,
    edit: HWND,
    list: HWND,
    chosen: Option<usize>,
    done: bool,
    bg_brush: HBRUSH,
    bg_color: u32,
    fg_color: u32,
}

const PICKER_EDIT_ID: u32 = 9101;

const PICKER_LIST_ID: u32 = 9102;

unsafe extern "system" fn picker_dialog_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PickerDialogState<'_>;
    match msg {
        WM_COMMAND if !state_ptr.is_null() => {
            let state = unsafe { &mut *state_ptr };
            let id = (w & 0xffff) as u32;
            let code = ((w >> 16) & 0xffff) as u32;
            if id == PICKER_EDIT_ID && code == EN_CHANGE {
                let query = ui_text(state.edit);
                state.filtered = picker::filter_picker_items(state.items, &query);
                message(state.list, LB_RESETCONTENT, 0, 0);
                for &idx in &state.filtered {
                    let row = state.items[idx].display_row();
                    message(state.list, LB_ADDSTRING, 0, wide(&row).as_ptr() as isize);
                }
                if !state.filtered.is_empty() {
                    message(state.list, LB_SETCURSEL, 0, 0);
                }
                return 0;
            }
            if id == PICKER_LIST_ID && code == LBN_DBLCLK {
                let sel = message(state.list, LB_GETCURSEL, 0, 0);
                if sel >= 0 {
                    if let Some(&idx) = state.filtered.get(sel as usize) {
                        state.chosen = Some(state.items[idx].id);
                        state.done = true;
                        unsafe { PostMessageW(hwnd, WM_NULL, 0, 0) };
                    }
                }
                return 0;
            }
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORSTATIC if !state_ptr.is_null() => {
            let state = unsafe { &*state_ptr };
            let hdc = w as HDC;
            unsafe {
                SetTextColor(hdc, state.fg_color);
                SetBkColor(hdc, state.bg_color);
            }
            return state.bg_brush as LRESULT;
        }
        WM_CLOSE if !state_ptr.is_null() => {
            let state = unsafe { &mut *state_ptr };
            state.done = true;
            unsafe { PostMessageW(hwnd, WM_NULL, 0, 0) };
            return 0;
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

fn show_picker_dialog(owner: HWND, title: &str, items: &[PickerItem], dark: bool) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    let instance = unsafe { GetModuleHandleW(null()) };
    let class_name = w!("Lightpad.PickerDialog");
    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(picker_dialog_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: null_mut(),
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_name,
    };
    unsafe { RegisterClassW(&wc) };

    let dpi = if !owner.is_null() {
        let d = unsafe { GetDpiForWindow(owner) };
        if d > 0 { d } else { 96 }
    } else {
        96
    };
    let sc = |v: i32| ((v * dpi as i32) + 48) / 96;
    let width = sc(560);
    let height = sc(380);
    let mut owner_rc: RECT = unsafe { zeroed() };
    unsafe { GetWindowRect(owner, &mut owner_rc) };
    let (x, y) = centered_origin(
        owner_rc,
        RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        },
        None,
    );

    let pal = Palette::for_theme(dark);
    let bg_brush = unsafe { CreateSolidBrush(pal.paper) };

    let dlg = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            class_name,
            wide(title).as_ptr(),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x,
            y,
            width,
            height,
            owner,
            null_mut(),
            instance,
            null(),
        )
    };
    if dlg.is_null() {
        unsafe { DeleteObject(bg_brush as _) };
        return None;
    }
    theme_title_bar(dlg, dark);

    let mut rc: RECT = unsafe { zeroed() };
    unsafe { GetClientRect(dlg, &mut rc) };
    let pad = sc(10);
    let edit_h = sc(28);
    let edit = unsafe {
        CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("EDIT"),
            w!(""),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            pad,
            pad,
            (rc.right - pad * 2).max(1),
            edit_h,
            dlg,
            PICKER_EDIT_ID as usize as _,
            instance,
            null(),
        )
    };
    let list_top = pad + edit_h + sc(8);
    let list = unsafe {
        CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("LISTBOX"),
            w!(""),
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | WS_VSCROLL
                | LBS_NOTIFY as u32
                | LBS_NOINTEGRALHEIGHT as u32,
            pad,
            list_top,
            (rc.right - pad * 2).max(1),
            (rc.bottom - list_top - pad).max(1),
            dlg,
            PICKER_LIST_ID as usize as _,
            instance,
            null(),
        )
    };
    let font = create_dialog_font(w!("Segoe UI"), sc(13), FW_NORMAL as i32);
    message(edit, WM_SETFONT, font as usize, 1);
    message(list, WM_SETFONT, font as usize, 1);

    let mut state = PickerDialogState {
        items,
        filtered: (0..items.len()).collect(),
        edit,
        list,
        chosen: None,
        done: false,
        bg_brush,
        bg_color: pal.paper,
        fg_color: pal.ink,
    };
    for item in items {
        let row = item.display_row();
        message(list, LB_ADDSTRING, 0, wide(&row).as_ptr() as isize);
    }
    message(list, LB_SETCURSEL, 0, 0);

    unsafe {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, &mut state as *mut _ as isize);
        EnableWindow(owner, 0);
        SetFocus(edit);
    }

    let mut msg: MSG = unsafe { zeroed() };
    while !state.done {
        let ok = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ok <= 0 {
            break;
        }
        if msg.message == WM_KEYDOWN {
            let key = msg.wParam as u16;
            if key == VK_ESCAPE {
                state.done = true;
                break;
            }
            if key == VK_RETURN {
                let sel = message(list, LB_GETCURSEL, 0, 0);
                if sel >= 0 {
                    if let Some(&idx) = state.filtered.get(sel as usize) {
                        state.chosen = Some(state.items[idx].id);
                    }
                }
                state.done = true;
                break;
            }
            if key == VK_UP || key == VK_DOWN {
                let count = state.filtered.len() as isize;
                if count > 0 {
                    let cur = message(list, LB_GETCURSEL, 0, 0).max(0);
                    let next = if key == VK_DOWN {
                        (cur + 1).min(count - 1)
                    } else {
                        (cur - 1).max(0)
                    };
                    message(list, LB_SETCURSEL, next as usize, 0);
                }
                continue;
            }
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    let chosen = state.chosen;
    unsafe {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        EnableWindow(owner, 1);
        DestroyWindow(dlg);
        DeleteObject(font as _);
        DeleteObject(bg_brush as _);
        SetForegroundWindow(owner);
    }
    chosen
}

fn show_recovery_close_dialog(
    owner: HWND,
    reason: &str,
    dark: bool,
) -> Option<RecoveryCloseChoice> {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    let instance = unsafe { GetModuleHandleW(null()) };
    REGISTER.call_once(|| {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(recovery_dialog_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: null_mut(),
            hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: w!("LightpadRecoveryCloseDialog"),
            hIconSm: null_mut(),
        };
        unsafe { RegisterClassExW(&wc) };
    });

    let dpi = if !owner.is_null() {
        let d = unsafe { GetDpiForWindow(owner) };
        if d > 0 { d } else { 96 }
    } else {
        96
    };
    let s = |v: i32| ((v * dpi as i32 + 48) / 96).max(1);
    let win_w = s(500);
    let win_h = s(220);

    let (x, y) = if !owner.is_null() && unsafe { IsWindow(owner) != 0 } {
        let mut owner_rect: RECT = unsafe { zeroed() };
        if unsafe { GetWindowRect(owner, &mut owner_rect) } != 0 {
            let work = unsafe {
                let monitor = MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST);
                if monitor.is_null() {
                    None
                } else {
                    let mut mi: MONITORINFO = zeroed();
                    mi.cbSize = size_of::<MONITORINFO>() as u32;
                    (GetMonitorInfoW(monitor, &mut mi) != 0).then_some(mi.rcWork)
                }
            };
            centered_origin(
                owner_rect,
                RECT {
                    left: 0,
                    top: 0,
                    right: win_w,
                    bottom: win_h,
                },
                work,
            )
        } else {
            (CW_USEDEFAULT, CW_USEDEFAULT)
        }
    } else {
        (CW_USEDEFAULT, CW_USEDEFAULT)
    };

    let dlg = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            w!("LightpadRecoveryCloseDialog"),
            w!("Unsaved Recovery Failed"),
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
    if dlg.is_null() {
        return None;
    }

    let palette = Palette::for_theme(dark);
    let paper_brush = unsafe { CreateSolidBrush(palette.paper) };
    let title_font = create_dialog_font(w!("Segoe UI"), s(16), FW_SEMIBOLD as i32);
    let body_font = create_dialog_font(w!("Segoe UI"), s(13), FW_NORMAL as i32);

    theme_title_bar(dlg, dark);

    let mut client = RECT::default();
    unsafe { GetClientRect(dlg, &mut client) };
    let cw = client.right - client.left;
    let ch = client.bottom - client.top;
    let margin = s(18);
    let inner_w = (cw - margin * 2).max(1);
    const SS_NOPREFIX_STYLE: u32 = 0x0080;

    let heading_lbl = unsafe {
        CreateWindowExW(
            0,
            w!("STATIC"),
            w!("Lightpad couldn't save your session recovery data"),
            WS_CHILD | WS_VISIBLE | SS_NOPREFIX_STYLE,
            margin,
            s(16),
            inner_w,
            s(22),
            dlg,
            954 as HMENU,
            instance,
            null(),
        )
    };
    let msg_text = format!(
        "{reason}\n\nRetry saving recovery data, Save As to a file, or Discard unsaved changes."
    );
    let body_lbl = unsafe {
        CreateWindowExW(
            0,
            w!("STATIC"),
            wide(&msg_text).as_ptr(),
            WS_CHILD | WS_VISIBLE | SS_NOPREFIX_STYLE,
            margin,
            s(46),
            inner_w,
            (ch - s(106)).max(s(48)),
            dlg,
            955 as HMENU,
            instance,
            null(),
        )
    };

    let btn_y = ch - s(44);
    let btn_h = s(28);
    let gap = s(8);
    let cancel_w = s(80);
    let discard_w = s(84);
    let save_w = s(92);
    let retry_w = s(84);
    let cancel_x = cw - margin - cancel_w;
    let discard_x = cancel_x - gap - discard_w;
    let save_x = discard_x - gap - save_w;
    let retry_x = save_x - gap - retry_w;

    let retry_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Retry"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_DEFPUSHBUTTON as u32,
            retry_x,
            btn_y,
            retry_w,
            btn_h,
            dlg,
            RECOVERY_DLG_RETRY_ID as usize as HMENU,
            instance,
            null(),
        )
    };
    let save_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Save As…"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            save_x,
            btn_y,
            save_w,
            btn_h,
            dlg,
            RECOVERY_DLG_SAVE_AS_ID as usize as HMENU,
            instance,
            null(),
        )
    };
    let discard_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Discard"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            discard_x,
            btn_y,
            discard_w,
            btn_h,
            dlg,
            RECOVERY_DLG_DISCARD_ID as usize as HMENU,
            instance,
            null(),
        )
    };
    let cancel_btn = unsafe {
        CreateWindowExW(
            0,
            w!("BUTTON"),
            w!("Cancel"),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | BS_PUSHBUTTON as u32,
            cancel_x,
            btn_y,
            cancel_w,
            btn_h,
            dlg,
            IDCANCEL as usize as HMENU,
            instance,
            null(),
        )
    };

    message(heading_lbl, WM_SETFONT, title_font as usize, 0);
    for ctrl in [body_lbl, retry_btn, save_btn, discard_btn, cancel_btn] {
        message(ctrl, WM_SETFONT, body_font as usize, 0);
        editor::set_control_dark_theme(ctrl, dark);
    }

    let state = Box::new(RecoveryDialogState {
        palette,
        paper_brush,
        done: Cell::new(false),
        choice: Cell::new(None),
    });
    unsafe {
        SetWindowLongPtrW(
            dlg,
            GWLP_USERDATA,
            &*state as *const RecoveryDialogState as isize,
        )
    };

    let was_enabled = !owner.is_null() && unsafe { IsWindowEnabled(owner) != 0 };
    if !owner.is_null() {
        unsafe { EnableWindow(owner, 0) };
    }
    unsafe {
        ShowWindow(dlg, SW_SHOWNORMAL);
        SetForegroundWindow(dlg);
    }
    if !retry_btn.is_null() {
        unsafe { SetFocus(retry_btn) };
    }

    let mut msg: MSG = unsafe { zeroed() };
    while !state.done.get() {
        let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ret <= 0 {
            if ret == 0 {
                unsafe { PostQuitMessage(msg.wParam as i32) };
            }
            break;
        }
        if unsafe { IsDialogMessageW(dlg, &msg) } == 0 {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    let choice = state.choice.get();
    if was_enabled {
        unsafe { EnableWindow(owner, 1) };
    }
    if !owner.is_null() && unsafe { IsWindow(owner) != 0 } {
        unsafe { SetActiveWindow(owner) };
    }
    unsafe {
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        DestroyWindow(dlg);
        DeleteObject(paper_brush);
        DeleteObject(title_font);
        DeleteObject(body_font);
    }
    choice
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
    if cursor_count > 1 {
        let unit = if char_count == 1 { "char" } else { "chars" };
        format!(
            "✓ Copied {} {unit} ({cursor_count} cursors)",
            format_thousands(char_count)
        )
    } else if char_count > 0 {
        let unit = if char_count == 1 { "char" } else { "chars" };
        format!("✓ Copied {} {unit}", format_thousands(char_count))
    } else {
        "✓ Copied to clipboard".into()
    }
}

pub(super) unsafe extern "system" fn toast_proc(
    hwnd: HWND,
    id: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    match id {
        WM_NCHITTEST => HTTRANSPARENT as LRESULT,
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let parent = unsafe { GetParent(hwnd) };
            let paint_data = with_app(|app| {
                app.index(parent).map(|idx| {
                    let win = &app.windows[idx];
                    (win.dark, win.toast_text.clone().unwrap_or_default())
                })
            })
            .flatten();
            if let Some((dark, text)) = paint_data {
                with_app(|app| {
                    if let Some(idx) = app.index(parent) {
                        app.windows[idx].chrome.paint_toast(hwnd, &text, dark);
                    }
                });
                return 0;
            }
            unsafe {
                let mut ps: PAINTSTRUCT = zeroed();
                BeginPaint(hwnd, &mut ps);
                EndPaint(hwnd, &ps);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, id, w, l) },
    }
}
