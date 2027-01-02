//! Custom modal dialogs built on `ModalDialog`: update preview, recovery failure, quick picker,
//! and native Preferences.

use super::*;
use crate::settings::{self, FONT_FAMILIES, MAX_TAB_WIDTH, MIN_TAB_WIDTH};
use crate::window::dialogs::{ModalDialog, erase_dialog_bkgnd, paint_ctl_color};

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
        WM_ERASEBKGND => erase_dialog_bkgnd(hwnd, w as HDC, state.paper_brush),
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let hdc = w as HDC;
            let ctrl = l as HWND;
            if ctrl == state.notes_edit {
                paint_ctl_color(
                    hdc,
                    state.palette.ink,
                    state.palette.input_bg,
                    state.input_brush,
                )
            } else {
                let color = if unsafe { GetDlgCtrlID(ctrl) } == UPDATE_DLG_SUBTITLE_ID {
                    state.palette.muted
                } else {
                    state.palette.ink
                };
                paint_ctl_color(hdc, color, state.palette.paper, state.paper_brush)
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
        WM_DESTROY => {
            state.done.set(true);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

fn build_update_dialog_controls(dlg: &mut ModalDialog, info: &UpdateInfo) -> (HWND, HWND) {
    let title_font = dlg.font(18, FW_SEMIBOLD as i32);
    let body_font = dlg.font(13, FW_NORMAL as i32);
    let margin = dlg.scale(18);
    let inner_w = (dlg.client_w - margin * 2).max(1);

    let title_text = format!("Lightpad v{} is available", info.version);
    let subtitle_text = format!(
        "You are running v{} · {} channel · SHA-256 verified",
        update::CURRENT_VERSION,
        info.channel.label()
    );
    let title_lbl = dlg.label(
        wide(&title_text).as_ptr(),
        margin,
        dlg.scale(14),
        inner_w,
        dlg.scale(24),
        901,
    );
    let subtitle_lbl = dlg.label(
        wide(&subtitle_text).as_ptr(),
        margin,
        dlg.scale(40),
        inner_w,
        dlg.scale(20),
        UPDATE_DLG_SUBTITLE_ID as usize,
    );
    let notes_top = dlg.scale(68);
    let btn_h = dlg.scale(28);
    let btn_y = (dlg.client_h - dlg.scale(42)).max(notes_top + dlg.scale(10));
    let notes_h = (btn_y - notes_top - dlg.scale(14)).max(dlg.scale(24));
    let body_crlf = crate::search::to_crlf(&info.changelog);
    let notes_edit = dlg.child(
        0,
        w!("EDIT"),
        wide(&body_crlf).as_ptr(),
        WS_VSCROLL
            | WS_TABSTOP
            | WS_BORDER
            | ES_MULTILINE as u32
            | ES_AUTOVSCROLL as u32
            | ES_READONLY as u32,
        margin,
        notes_top,
        inner_w,
        notes_h,
        904,
    );
    let gap = dlg.scale(8);
    let mut github_w = dlg.scale(126);
    let mut later_w = dlg.scale(86);
    let mut update_w = dlg.scale(152);
    let min_buttons_w = github_w + later_w + update_w + gap * 2;
    if inner_w < min_buttons_w {
        let excess = min_buttons_w - inner_w;
        let cut_gh = excess.min((github_w - dlg.scale(88)).max(0));
        github_w -= cut_gh;
        let rem = excess - cut_gh;
        let cut_upd = rem.min((update_w - dlg.scale(108)).max(0));
        update_w -= cut_upd;
        let rem = rem - cut_upd;
        later_w -= rem.min((later_w - dlg.scale(60)).max(0));
    }
    let update_x = (dlg.client_w - margin - update_w).max(margin);
    let later_x = (update_x - gap - later_w).max(margin);

    let github_btn = dlg.button(
        w!("View on GitHub"),
        false,
        margin,
        btn_y,
        github_w,
        btn_h,
        UPDATE_DLG_GITHUB_ID as usize,
    );
    let later_btn = dlg.button(
        w!("Later"),
        false,
        later_x,
        btn_y,
        later_w,
        btn_h,
        IDCANCEL as usize,
    );
    let accept_btn = dlg.button(
        w!("Update && Relaunch"),
        true,
        update_x,
        btn_y,
        update_w,
        btn_h,
        IDOK as usize,
    );

    dlg.style_controls(&[title_lbl], title_font);
    dlg.style_controls(
        &[subtitle_lbl, notes_edit, github_btn, later_btn, accept_btn],
        body_font,
    );
    let h_pad = dlg.scale(8) & 0xFFFF;
    message(
        notes_edit,
        EM_SETMARGINS,
        (EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize,
        ((h_pad << 16) | h_pad) as isize,
    );
    message(notes_edit, EM_SETSEL, 0, 0);
    (notes_edit, accept_btn)
}

pub(super) fn show_update_dialog(owner: HWND, info: &UpdateInfo, dark: bool) -> bool {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    let Some(mut dlg) = ModalDialog::open(
        owner,
        &REGISTER,
        w!("LightpadUpdateDialog"),
        Some(update_dialog_proc),
        w!("Update Lightpad"),
        540,
        440,
        dark,
    ) else {
        return false;
    };

    let input_brush = dlg.brush(dlg.palette.input_bg);
    let (notes_edit, accept_btn) = build_update_dialog_controls(&mut dlg, info);
    let state = UpdateDialogState {
        palette: dlg.palette,
        paper_brush: dlg.paper_brush,
        input_brush,
        notes_edit,
        compare_url: info.compare_url.clone(),
        done: Cell::new(false),
        accepted: Cell::new(false),
    };
    dlg.run(
        &state,
        |s| s.done.get(),
        accept_btn,
        |hwnd, msg| unsafe { IsDialogMessageW(hwnd, msg) != 0 },
    );
    state.accepted.get()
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
        WM_ERASEBKGND => erase_dialog_bkgnd(hwnd, w as HDC, state.paper_brush),
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => paint_ctl_color(
            w as HDC,
            state.palette.ink,
            state.palette.paper,
            state.paper_brush,
        ),
        WM_COMMAND => {
            let id = w as u16;
            match id {
                RECOVERY_DLG_RETRY_ID => {
                    state.choice.set(Some(RecoveryCloseChoice::Retry));
                    state.done.set(true);
                    return 0;
                }
                id if id == IDOK as u16 => {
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
        WM_DESTROY => {
            state.done.set(true);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

pub(super) fn show_recovery_close_dialog(
    owner: HWND,
    reason: &str,
    dark: bool,
) -> Option<RecoveryCloseChoice> {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    let mut dlg = ModalDialog::open(
        owner,
        &REGISTER,
        w!("LightpadRecoveryCloseDialog"),
        Some(recovery_dialog_proc),
        w!("Unsaved Recovery Failed"),
        500,
        220,
        dark,
    )?;

    let title_font = dlg.font(16, FW_SEMIBOLD as i32);
    let body_font = dlg.font(13, FW_NORMAL as i32);

    let margin = dlg.scale(18);
    let inner_w = (dlg.client_w - margin * 2).max(1);

    let heading_lbl = dlg.label(
        w!("Lightpad couldn't save your session recovery data"),
        margin,
        dlg.scale(16),
        inner_w,
        dlg.scale(22),
        954,
    );
    let msg_text = format!(
        "{reason}\n\nRetry saving recovery data, Save As to a file, or Discard unsaved changes."
    );
    let btn_h = dlg.scale(28);
    let btn_y = (dlg.client_h - dlg.scale(44)).max(dlg.scale(84));
    let body_top = dlg.scale(46);
    let body_lbl = dlg.label(
        wide(&msg_text).as_ptr(),
        margin,
        body_top,
        inner_w,
        (btn_y - body_top - dlg.scale(12)).max(dlg.scale(24)),
        955,
    );

    let gap = dlg.scale(8);
    let mut cancel_w = dlg.scale(80);
    let mut discard_w = dlg.scale(84);
    let mut save_w = dlg.scale(92);
    let mut retry_w = dlg.scale(84);
    let needed = cancel_w + discard_w + save_w + retry_w + gap * 3;
    if inner_w < needed {
        let excess = needed - inner_w;
        let shrink = |w: &mut i32, rem: &mut i32, min_w: i32| {
            let cut = (*rem).min((*w - min_w).max(0));
            *w -= cut;
            *rem -= cut;
        };
        let mut rem = excess;
        shrink(&mut save_w, &mut rem, dlg.scale(68));
        shrink(&mut discard_w, &mut rem, dlg.scale(64));
        shrink(&mut retry_w, &mut rem, dlg.scale(60));
        shrink(&mut cancel_w, &mut rem, dlg.scale(60));
    }
    let cancel_x = (dlg.client_w - margin - cancel_w).max(margin);
    let discard_x = (cancel_x - gap - discard_w).max(margin);
    let save_x = (discard_x - gap - save_w).max(margin);
    let retry_x = (save_x - gap - retry_w).max(margin);

    let retry_btn = dlg.button(
        w!("Retry"),
        true,
        retry_x,
        btn_y,
        retry_w,
        btn_h,
        RECOVERY_DLG_RETRY_ID as usize,
    );
    let save_btn = dlg.button(
        w!("Save As…"),
        false,
        save_x,
        btn_y,
        save_w,
        btn_h,
        RECOVERY_DLG_SAVE_AS_ID as usize,
    );
    let discard_btn = dlg.button(
        w!("Discard"),
        false,
        discard_x,
        btn_y,
        discard_w,
        btn_h,
        RECOVERY_DLG_DISCARD_ID as usize,
    );
    let cancel_btn = dlg.button(
        w!("Cancel"),
        false,
        cancel_x,
        btn_y,
        cancel_w,
        btn_h,
        IDCANCEL as usize,
    );

    dlg.style_controls(&[heading_lbl], title_font);
    dlg.style_controls(
        &[body_lbl, retry_btn, save_btn, discard_btn, cancel_btn],
        body_font,
    );

    let state = RecoveryDialogState {
        palette: dlg.palette,
        paper_brush: dlg.paper_brush,
        done: Cell::new(false),
        choice: Cell::new(None),
    };
    dlg.run(
        &state,
        |s| s.done.get(),
        retry_btn,
        |hwnd, msg| unsafe { IsDialogMessageW(hwnd, msg) != 0 },
    );
    state.choice.get()
}

struct PickerDialogState<'a> {
    items: &'a [PickerItem],
    filtered: RefCell<Vec<usize>>,
    edit: HWND,
    list: HWND,
    chosen: Cell<Option<usize>>,
    done: Cell<bool>,
    bg_brush: HBRUSH,
    bg_color: u32,
    fg_color: u32,
}

impl PickerDialogState<'_> {
    fn select_current(&self) -> bool {
        let sel = message(self.list, LB_GETCURSEL, 0, 0);
        if sel < 0 {
            return false;
        }
        let Some(&idx) = self.filtered.borrow().get(sel as usize) else {
            return false;
        };
        self.chosen.set(Some(self.items[idx].id));
        true
    }
}

const PICKER_EDIT_ID: u32 = 9101;
const PICKER_LIST_ID: u32 = 9102;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerNav {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

fn picker_nav_target(
    current: isize,
    count: usize,
    nav: PickerNav,
    page_size: usize,
) -> Option<usize> {
    if count == 0 {
        return None;
    }
    let last = count - 1;
    let cur = current.clamp(0, last as isize) as usize;
    let step = page_size.max(1);
    let next = match nav {
        PickerNav::Up => {
            if cur == 0 {
                last
            } else {
                cur - 1
            }
        }
        PickerNav::Down => {
            if cur == last {
                0
            } else {
                cur + 1
            }
        }
        PickerNav::PageUp => cur.saturating_sub(step),
        PickerNav::PageDown => (cur + step).min(last),
        PickerNav::Home => 0,
        PickerNav::End => last,
    };
    Some(next)
}

fn picker_page_size(list: HWND) -> usize {
    let mut rc = RECT::default();
    if unsafe { GetClientRect(list, &mut rc) } == 0 {
        return 8;
    }
    let item_h = message(list, LB_GETITEMHEIGHT, 0, 0) as i32;
    if item_h > 0 {
        ((rc.bottom - rc.top) / item_h).max(1) as usize
    } else {
        8
    }
}

fn populate_picker_list(list: HWND, items: &[PickerItem], filtered: &[usize]) {
    message(list, WM_SETREDRAW, 0, 0);
    message(list, LB_RESETCONTENT, 0, 0);
    if !filtered.is_empty() {
        message(
            list,
            LB_INITSTORAGE,
            filtered.len(),
            (filtered.len() * 96) as isize,
        );
        for &idx in filtered {
            let row = items[idx].display_row();
            message(list, LB_ADDSTRING, 0, wide(&row).as_ptr() as isize);
        }
        message(list, LB_SETCURSEL, 0, 0);
    }
    message(list, WM_SETREDRAW, 1, 0);
    unsafe { InvalidateRect(list, null(), 1) };
}

unsafe extern "system" fn picker_dialog_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let state_ptr =
        unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const PickerDialogState<'_>;
    if state_ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }
    let state = unsafe { &*state_ptr };
    match msg {
        WM_ERASEBKGND => return erase_dialog_bkgnd(hwnd, w as HDC, state.bg_brush),
        WM_COMMAND => {
            let id = (w & 0xffff) as u32;
            let code = ((w >> 16) & 0xffff) as u32;
            if id == PICKER_EDIT_ID && code == EN_CHANGE {
                let query = ui_text(state.edit);
                let filtered = picker::filter_picker_items(state.items, &query);
                *state.filtered.borrow_mut() = filtered.clone();
                populate_picker_list(state.list, state.items, &filtered);
                return 0;
            }
            if id == PICKER_LIST_ID && code == LBN_DBLCLK {
                if state.select_current() {
                    state.done.set(true);
                    unsafe { PostMessageW(hwnd, WM_NULL, 0, 0) };
                }
                return 0;
            }
            if id == IDOK as u32 {
                state.select_current();
                state.done.set(true);
                unsafe { PostMessageW(hwnd, WM_NULL, 0, 0) };
                return 0;
            }
            if id == IDCANCEL as u32 {
                state.done.set(true);
                unsafe { PostMessageW(hwnd, WM_NULL, 0, 0) };
                return 0;
            }
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX | WM_CTLCOLORSTATIC => {
            return paint_ctl_color(w as HDC, state.fg_color, state.bg_color, state.bg_brush);
        }
        WM_CLOSE | WM_DESTROY => {
            state.done.set(true);
            unsafe { PostMessageW(hwnd, WM_NULL, 0, 0) };
            return 0;
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, w, l) }
}

pub(super) fn show_picker_dialog(
    owner: HWND,
    title: &str,
    items: &[PickerItem],
    dark: bool,
) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    static REGISTER: std::sync::Once = std::sync::Once::new();
    let title_w = wide(title);
    let mut dlg = ModalDialog::open(
        owner,
        &REGISTER,
        w!("Lightpad.PickerDialog"),
        Some(picker_dialog_proc),
        title_w.as_ptr(),
        560,
        380,
        dark,
    )?;

    let pad = dlg.scale(10);
    let edit_h = dlg.scale(28);
    let inner_w = (dlg.client_w - pad * 2).max(1);
    let edit = dlg.child(
        WS_EX_CLIENTEDGE,
        w!("EDIT"),
        w!(""),
        WS_TABSTOP | ES_AUTOHSCROLL as u32,
        pad,
        pad,
        inner_w,
        edit_h,
        PICKER_EDIT_ID as usize,
    );
    let list_top = pad + edit_h + dlg.scale(8);
    let list = dlg.child(
        WS_EX_CLIENTEDGE,
        w!("LISTBOX"),
        w!(""),
        WS_TABSTOP | WS_VSCROLL | LBS_NOTIFY as u32 | LBS_NOINTEGRALHEIGHT as u32,
        pad,
        list_top,
        inner_w,
        (dlg.client_h - list_top - pad).max(1),
        PICKER_LIST_ID as usize,
    );
    let font = dlg.font(13, FW_NORMAL as i32);
    dlg.style_controls(&[edit, list], font);

    let initial: Vec<usize> = (0..items.len()).collect();
    populate_picker_list(list, items, &initial);
    let state = PickerDialogState {
        items,
        filtered: RefCell::new(initial),
        edit,
        list,
        chosen: Cell::new(None),
        done: Cell::new(false),
        bg_brush: dlg.paper_brush,
        bg_color: dlg.palette.paper,
        fg_color: dlg.palette.ink,
    };

    dlg.run(
        &state,
        |s| s.done.get(),
        edit,
        |_, msg| {
            if msg.message != WM_KEYDOWN {
                return false;
            }
            let key = msg.wParam as u16;
            if key == VK_ESCAPE {
                state.done.set(true);
                return true;
            }
            if key == VK_RETURN {
                state.select_current();
                state.done.set(true);
                return true;
            }
            if key == VK_TAB {
                let target = if unsafe { GetFocus() } == edit {
                    list
                } else {
                    edit
                };
                unsafe { SetFocus(target) };
                return true;
            }
            let nav = match key {
                VK_UP => Some(PickerNav::Up),
                VK_DOWN => Some(PickerNav::Down),
                VK_PRIOR => Some(PickerNav::PageUp),
                VK_NEXT => Some(PickerNav::PageDown),
                VK_HOME => {
                    let ctrl = unsafe { GetKeyState(VK_CONTROL as i32) } < 0;
                    (ctrl || unsafe { GetFocus() } == list).then_some(PickerNav::Home)
                }
                VK_END => {
                    let ctrl = unsafe { GetKeyState(VK_CONTROL as i32) } < 0;
                    (ctrl || unsafe { GetFocus() } == list).then_some(PickerNav::End)
                }
                _ => None,
            };
            if let Some(nav) = nav {
                let count = state.filtered.borrow().len();
                let cur = message(list, LB_GETCURSEL, 0, 0);
                let page_size = if matches!(nav, PickerNav::PageUp | PickerNav::PageDown) {
                    picker_page_size(list)
                } else {
                    1
                };
                if let Some(next) = picker_nav_target(cur, count, nav, page_size) {
                    message(list, LB_SETCURSEL, next, 0);
                }
                return true;
            }
            false
        },
    );
    state.chosen.get()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PreferencesDraft {
    pub(super) font_family: String,
    pub(super) tab_width: u8,
    pub(super) theme: ThemeMode,
    pub(super) indent: Indent,
    pub(super) format_on_save: bool,
    pub(super) live_diagnostics: bool,
    pub(super) show_whitespace: bool,
    pub(super) highlight_current_line: bool,
    pub(super) highlight_brackets: bool,
    pub(super) highlight_occurrences: bool,
    pub(super) restore_session: bool,
}

impl PreferencesDraft {
    pub(super) fn from_settings(settings: &Settings) -> Self {
        Self {
            font_family: settings::validate_font_family(&settings.font_family),
            tab_width: settings::clamp_tab_width(settings.tab_width),
            theme: settings.theme,
            indent: settings.indent,
            format_on_save: settings.format_on_save,
            live_diagnostics: settings.live_diagnostics,
            show_whitespace: settings.show_whitespace,
            highlight_current_line: settings.highlight_current_line,
            highlight_brackets: settings.highlight_brackets,
            highlight_occurrences: settings.highlight_occurrences,
            restore_session: settings.restore_session,
        }
    }

    pub(super) fn apply_to(&self, settings: &mut Settings) {
        settings.font_family = settings::validate_font_family(&self.font_family);
        settings.tab_width = settings::clamp_tab_width(self.tab_width);
        settings.theme = self.theme;
        settings.indent = self.indent;
        settings.format_on_save = self.format_on_save;
        settings.live_diagnostics = self.live_diagnostics;
        settings.show_whitespace = self.show_whitespace;
        settings.highlight_current_line = self.highlight_current_line;
        settings.highlight_brackets = self.highlight_brackets;
        settings.highlight_occurrences = self.highlight_occurrences;
        settings.restore_session = self.restore_session;
    }
}

const PREFS_SUBTITLE_ID: i32 = 9602;
const PREFS_FONT_COMBO_ID: usize = 9610;
const PREFS_TAB_WIDTH_EDIT_ID: usize = 9611;
const PREFS_INDENT_COMBO_ID: usize = 9612;
const PREFS_THEME_COMBO_ID: usize = 9613;
const PREFS_WHITESPACE_CHK_ID: usize = 9620;
const PREFS_CURLINE_CHK_ID: usize = 9621;
const PREFS_BRACKETS_CHK_ID: usize = 9622;
const PREFS_OCCURRENCES_CHK_ID: usize = 9623;
const PREFS_LIVE_DIAG_CHK_ID: usize = 9630;
const PREFS_FORMAT_SAVE_CHK_ID: usize = 9631;
const PREFS_RESTORE_SESSION_CHK_ID: usize = 9632;

const PREFS_CBS_DROPDOWNLIST: u32 = 0x0003;
const PREFS_CB_ADDSTRING: u32 = 0x0143;
const PREFS_CB_GETCURSEL: u32 = 0x0147;
const PREFS_CB_SETCURSEL: u32 = 0x014E;
const PREFS_BS_AUTOCHECKBOX: u32 = 0x0003;
const PREFS_BM_GETCHECK: u32 = 0x00F0;
const PREFS_BM_SETCHECK: u32 = 0x00F1;
const PREFS_BST_CHECKED: usize = 1;
const PREFS_ES_NUMBER: u32 = 0x2000;

fn font_index(family: &str) -> usize {
    let valid = settings::validate_font_family(family);
    FONT_FAMILIES
        .iter()
        .position(|&candidate| candidate.eq_ignore_ascii_case(&valid))
        .unwrap_or(0)
}

fn font_from_index(idx: isize) -> String {
    usize::try_from(idx)
        .ok()
        .and_then(|i| FONT_FAMILIES.get(i).copied())
        .unwrap_or(settings::DEFAULT_FONT_FAMILY)
        .to_string()
}

fn indent_index(indent: Indent) -> usize {
    match indent {
        Indent::Spaces2 => 0,
        Indent::Spaces4 => 1,
        Indent::Tabs => 2,
    }
}

fn indent_from_index(idx: isize) -> Indent {
    match idx {
        1 => Indent::Spaces4,
        2 => Indent::Tabs,
        _ => Indent::Spaces2,
    }
}

fn theme_index(theme: ThemeMode) -> usize {
    match theme {
        ThemeMode::System => 0,
        ThemeMode::Light => 1,
        ThemeMode::Dark => 2,
    }
}

fn theme_from_index(idx: isize) -> ThemeMode {
    match idx {
        1 => ThemeMode::Light,
        2 => ThemeMode::Dark,
        _ => ThemeMode::System,
    }
}

fn parse_tab_width_input(raw: &str, fallback: u8) -> u8 {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return settings::clamp_tab_width(fallback);
    }
    let val = trimmed.parse::<u128>().unwrap_or(u128::from(MAX_TAB_WIDTH));
    val.clamp(u128::from(MIN_TAB_WIDTH), u128::from(MAX_TAB_WIDTH)) as u8
}

struct PreferencesDialogState {
    palette: Palette,
    paper_brush: HBRUSH,
    input_brush: HBRUSH,
    font_combo: HWND,
    tab_width_edit: HWND,
    indent_combo: HWND,
    theme_combo: HWND,
    whitespace_chk: HWND,
    curline_chk: HWND,
    brackets_chk: HWND,
    occurrences_chk: HWND,
    live_diag_chk: HWND,
    format_save_chk: HWND,
    restore_session_chk: HWND,
    initial_tab_width: u8,
    done: Cell<bool>,
    result: RefCell<Option<PreferencesDraft>>,
}

impl PreferencesDialogState {
    fn read_draft(&self) -> PreferencesDraft {
        let checked =
            |hwnd: HWND| message(hwnd, PREFS_BM_GETCHECK, 0, 0) as usize == PREFS_BST_CHECKED;
        PreferencesDraft {
            font_family: font_from_index(message(self.font_combo, PREFS_CB_GETCURSEL, 0, 0)),
            tab_width: parse_tab_width_input(&ui_text(self.tab_width_edit), self.initial_tab_width),
            theme: theme_from_index(message(self.theme_combo, PREFS_CB_GETCURSEL, 0, 0)),
            indent: indent_from_index(message(self.indent_combo, PREFS_CB_GETCURSEL, 0, 0)),
            format_on_save: checked(self.format_save_chk),
            live_diagnostics: checked(self.live_diag_chk),
            show_whitespace: checked(self.whitespace_chk),
            highlight_current_line: checked(self.curline_chk),
            highlight_brackets: checked(self.brackets_chk),
            highlight_occurrences: checked(self.occurrences_chk),
            restore_session: checked(self.restore_session_chk),
        }
    }
}

unsafe extern "system" fn preferences_dialog_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const PreferencesDialogState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, w, l) };
    }
    let state = unsafe { &*ptr };
    match msg {
        WM_ERASEBKGND => erase_dialog_bkgnd(hwnd, w as HDC, state.paper_brush),
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => paint_ctl_color(
            w as HDC,
            state.palette.ink,
            state.palette.input_bg,
            state.input_brush,
        ),
        WM_CTLCOLORSTATIC => {
            let color = if unsafe { GetDlgCtrlID(l as HWND) } == PREFS_SUBTITLE_ID {
                state.palette.muted
            } else {
                state.palette.ink
            };
            paint_ctl_color(w as HDC, color, state.palette.paper, state.paper_brush)
        }
        WM_CTLCOLORBTN => paint_ctl_color(
            w as HDC,
            state.palette.ink,
            state.palette.paper,
            state.paper_brush,
        ),
        WM_COMMAND => {
            let id = w as u16;
            if id == IDOK as u16 {
                *state.result.borrow_mut() = Some(state.read_draft());
                state.done.set(true);
                return 0;
            }
            if id == IDCANCEL as u16 {
                *state.result.borrow_mut() = None;
                state.done.set(true);
                return 0;
            }
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_CLOSE => {
            *state.result.borrow_mut() = None;
            state.done.set(true);
            0
        }
        WM_DESTROY => {
            state.done.set(true);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, w, l) },
    }
}

pub(super) fn show_preferences_dialog(
    owner: HWND,
    initial: &PreferencesDraft,
    portable: bool,
    dark: bool,
) -> Option<PreferencesDraft> {
    static REGISTER: std::sync::Once = std::sync::Once::new();
    let mut dlg = ModalDialog::open(
        owner,
        &REGISTER,
        w!("LightpadPreferencesDialog"),
        Some(preferences_dialog_proc),
        w!("Preferences"),
        460,
        560,
        dark,
    )?;

    let title_font = dlg.font(18, FW_SEMIBOLD as i32);
    let section_font = dlg.font(13, FW_SEMIBOLD as i32);
    let body_font = dlg.font(13, FW_NORMAL as i32);
    let input_brush = dlg.brush(dlg.palette.input_bg);

    let margin = dlg.scale(18);
    let inner_w = (dlg.client_w - margin * 2).max(1);
    let label_w = dlg.scale(116).min(inner_w / 2);
    let field_x = margin + label_w;
    let field_w = (inner_w - label_w).max(dlg.scale(100));
    let row_h = dlg.scale(26);
    let row_step = dlg.scale(32);

    let title_lbl = dlg.label(
        w!("Preferences"),
        margin,
        dlg.scale(14),
        inner_w,
        dlg.scale(24),
        9601,
    );
    let subtitle_text = if portable {
        "Portable mode · settings stored in data\\ beside lightpad.exe"
    } else {
        "Per-user settings · stored in %APPDATA%\\Lightpad"
    };
    let subtitle_lbl = dlg.label(
        wide(subtitle_text).as_ptr(),
        margin,
        dlg.scale(40),
        inner_w,
        dlg.scale(18),
        PREFS_SUBTITLE_ID as usize,
    );

    let mut y = dlg.scale(68);
    let editor_hdr = dlg.label(w!("Editor"), margin, y, inner_w, dlg.scale(18), 9603);
    y += dlg.scale(22);

    let font_lbl = dlg.label(
        w!("Font family:"),
        margin,
        y + dlg.scale(4),
        label_w,
        row_h,
        9604,
    );
    let font_combo = dlg.child(
        0,
        w!("COMBOBOX"),
        w!(""),
        PREFS_CBS_DROPDOWNLIST | WS_VSCROLL | WS_TABSTOP,
        field_x,
        y,
        field_w,
        dlg.scale(160),
        PREFS_FONT_COMBO_ID,
    );
    for family in FONT_FAMILIES {
        message(
            font_combo,
            PREFS_CB_ADDSTRING,
            0,
            wide(family).as_ptr() as isize,
        );
    }
    message(
        font_combo,
        PREFS_CB_SETCURSEL,
        font_index(&initial.font_family),
        0,
    );
    y += row_step;

    let tab_lbl = dlg.label(
        w!("Tab width:"),
        margin,
        y + dlg.scale(4),
        label_w,
        row_h,
        9605,
    );
    let tab_edit_w = dlg.scale(72).min(field_w);
    let tab_width_text = settings::clamp_tab_width(initial.tab_width).to_string();
    let tab_width_edit = dlg.child(
        0,
        w!("EDIT"),
        wide(&tab_width_text).as_ptr(),
        WS_BORDER | WS_TABSTOP | PREFS_ES_NUMBER | ES_AUTOHSCROLL as u32,
        field_x,
        y,
        tab_edit_w,
        row_h - dlg.scale(2),
        PREFS_TAB_WIDTH_EDIT_ID,
    );
    let tab_hint = dlg.label(
        w!("1–16 spaces (e.g. 2, 4, 8)"),
        field_x + tab_edit_w + dlg.scale(10),
        y + dlg.scale(4),
        (inner_w - label_w - tab_edit_w - dlg.scale(10)).max(1),
        row_h,
        PREFS_SUBTITLE_ID as usize,
    );
    y += row_step;

    let indent_lbl = dlg.label(
        w!("Indent style:"),
        margin,
        y + dlg.scale(4),
        label_w,
        row_h,
        9606,
    );
    let indent_combo = dlg.child(
        0,
        w!("COMBOBOX"),
        w!(""),
        PREFS_CBS_DROPDOWNLIST | WS_VSCROLL | WS_TABSTOP,
        field_x,
        y,
        field_w,
        dlg.scale(120),
        PREFS_INDENT_COMBO_ID,
    );
    for label in ["2 spaces", "4 spaces", "Tabs"] {
        message(
            indent_combo,
            PREFS_CB_ADDSTRING,
            0,
            wide(label).as_ptr() as isize,
        );
    }
    message(
        indent_combo,
        PREFS_CB_SETCURSEL,
        indent_index(initial.indent),
        0,
    );
    y += row_step;

    let theme_lbl = dlg.label(w!("Theme:"), margin, y + dlg.scale(4), label_w, row_h, 9607);
    let theme_combo = dlg.child(
        0,
        w!("COMBOBOX"),
        w!(""),
        PREFS_CBS_DROPDOWNLIST | WS_VSCROLL | WS_TABSTOP,
        field_x,
        y,
        field_w,
        dlg.scale(120),
        PREFS_THEME_COMBO_ID,
    );
    for label in ["Follow Windows", "Light (Warm Paper)", "Dark (Charcoal)"] {
        message(
            theme_combo,
            PREFS_CB_ADDSTRING,
            0,
            wide(label).as_ptr() as isize,
        );
    }
    message(
        theme_combo,
        PREFS_CB_SETCURSEL,
        theme_index(initial.theme),
        0,
    );
    y += row_step + dlg.scale(6);

    let checkbox = |text: *const u16, checked: bool, cy: i32, id: usize| -> HWND {
        let ctrl = dlg.child(
            0,
            w!("BUTTON"),
            text,
            PREFS_BS_AUTOCHECKBOX | WS_TABSTOP,
            margin,
            cy,
            inner_w,
            dlg.scale(22),
            id,
        );
        message(
            ctrl,
            PREFS_BM_SETCHECK,
            usize::from(checked) * PREFS_BST_CHECKED,
            0,
        );
        ctrl
    };

    let visual_hdr = dlg.label(w!("Visual Aids"), margin, y, inner_w, dlg.scale(18), 9608);
    y += dlg.scale(22);
    let chk_step = dlg.scale(24);
    let whitespace_chk = checkbox(
        w!("Show whitespace markers"),
        initial.show_whitespace,
        y,
        PREFS_WHITESPACE_CHK_ID,
    );
    y += chk_step;
    let curline_chk = checkbox(
        w!("Highlight current line"),
        initial.highlight_current_line,
        y,
        PREFS_CURLINE_CHK_ID,
    );
    y += chk_step;
    let brackets_chk = checkbox(
        w!("Highlight matching brackets"),
        initial.highlight_brackets,
        y,
        PREFS_BRACKETS_CHK_ID,
    );
    y += chk_step;
    let occurrences_chk = checkbox(
        w!("Highlight occurrences of selection"),
        initial.highlight_occurrences,
        y,
        PREFS_OCCURRENCES_CHK_ID,
    );
    y += chk_step + dlg.scale(10);

    let behav_hdr = dlg.label(w!("Behaviour"), margin, y, inner_w, dlg.scale(18), 9609);
    y += dlg.scale(22);
    let live_diag_chk = checkbox(
        w!("Live syntax diagnostics"),
        initial.live_diagnostics,
        y,
        PREFS_LIVE_DIAG_CHK_ID,
    );
    y += chk_step;
    let format_save_chk = checkbox(
        w!("Format document on save"),
        initial.format_on_save,
        y,
        PREFS_FORMAT_SAVE_CHK_ID,
    );
    y += chk_step;
    let restore_session_chk = checkbox(
        w!("Remember session && drafts (Hot Exit)"),
        initial.restore_session,
        y,
        PREFS_RESTORE_SESSION_CHK_ID,
    );

    let btn_h = dlg.scale(28);
    let btn_y = (dlg.client_h - dlg.scale(42)).max(y + dlg.scale(30));
    let gap = dlg.scale(8);
    let cancel_w = dlg.scale(86);
    let ok_w = dlg.scale(86);
    let cancel_x = (dlg.client_w - margin - cancel_w).max(margin);
    let ok_x = (cancel_x - gap - ok_w).max(margin);
    let ok_btn = dlg.button(w!("OK"), true, ok_x, btn_y, ok_w, btn_h, IDOK as usize);
    let cancel_btn = dlg.button(
        w!("Cancel"),
        false,
        cancel_x,
        btn_y,
        cancel_w,
        btn_h,
        IDCANCEL as usize,
    );

    dlg.style_controls(&[title_lbl], title_font);
    dlg.style_controls(&[editor_hdr, visual_hdr, behav_hdr], section_font);
    dlg.style_controls(
        &[
            subtitle_lbl,
            font_lbl,
            font_combo,
            tab_lbl,
            tab_width_edit,
            tab_hint,
            indent_lbl,
            indent_combo,
            theme_lbl,
            theme_combo,
            whitespace_chk,
            curline_chk,
            brackets_chk,
            occurrences_chk,
            live_diag_chk,
            format_save_chk,
            restore_session_chk,
            ok_btn,
            cancel_btn,
        ],
        body_font,
    );
    let h_pad = dlg.scale(6) & 0xFFFF;
    message(
        tab_width_edit,
        EM_SETMARGINS,
        (EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize,
        ((h_pad << 16) | h_pad) as isize,
    );

    let state = PreferencesDialogState {
        palette: dlg.palette,
        paper_brush: dlg.paper_brush,
        input_brush,
        font_combo,
        tab_width_edit,
        indent_combo,
        theme_combo,
        whitespace_chk,
        curline_chk,
        brackets_chk,
        occurrences_chk,
        live_diag_chk,
        format_save_chk,
        restore_session_chk,
        initial_tab_width: settings::clamp_tab_width(initial.tab_width),
        done: Cell::new(false),
        result: RefCell::new(None),
    };
    dlg.run(
        &state,
        |s| s.done.get(),
        font_combo,
        |hwnd, msg| unsafe { IsDialogMessageW(hwnd, msg) != 0 },
    );
    state.result.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_helpers_validate_and_round_trip() {
        assert_eq!(parse_tab_width_input("", 4), 4);
        assert_eq!(parse_tab_width_input("abc", 8), 8);
        assert_eq!(parse_tab_width_input("0", 4), 1);
        assert_eq!(parse_tab_width_input("2", 4), 2);
        assert_eq!(parse_tab_width_input(" 8 ", 4), 8);
        assert_eq!(parse_tab_width_input("99", 4), 16);
        assert_eq!(parse_tab_width_input("999999", 4), 16);

        assert_eq!(
            font_from_index(font_index("cascadia mono") as isize),
            "Cascadia Mono"
        );
        assert_eq!(font_from_index(-1), settings::DEFAULT_FONT_FAMILY);
        assert_eq!(font_from_index(999), settings::DEFAULT_FONT_FAMILY);

        for indent in [Indent::Spaces2, Indent::Spaces4, Indent::Tabs] {
            assert_eq!(indent_from_index(indent_index(indent) as isize), indent);
        }
        for theme in [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark] {
            assert_eq!(theme_from_index(theme_index(theme) as isize), theme);
        }

        let mut settings = Settings::default();
        let draft = PreferencesDraft {
            font_family: "  courier new ".into(),
            tab_width: 0,
            theme: ThemeMode::Dark,
            indent: Indent::Spaces4,
            format_on_save: true,
            live_diagnostics: true,
            show_whitespace: true,
            highlight_current_line: false,
            highlight_brackets: false,
            highlight_occurrences: true,
            restore_session: false,
        };
        draft.apply_to(&mut settings);
        assert_eq!(settings.font_family, "Courier New");
        assert_eq!(settings.tab_width, 1);
        assert_eq!(settings.theme, ThemeMode::Dark);
        assert_eq!(settings.indent, Indent::Spaces4);
        assert!(settings.format_on_save);
        assert!(settings.live_diagnostics);
        assert!(settings.show_whitespace);
        assert!(!settings.highlight_current_line);
        assert!(!settings.highlight_brackets);
        assert!(settings.highlight_occurrences);
        assert!(!settings.restore_session);
    }

    #[test]
    fn preferences_vertical_layout_fits_outer_height_with_margin() {
        // Outer height 560 minus ~42px max non-client frame/caption at 96 DPI leaves >= 518px client height.
        for dpi in [96u32, 120, 144, 192] {
            let s = |v: i32| crate::chrome::scale_dpi(v, dpi);
            let outer_h = s(560);
            let non_client = s(42);
            let client_h = outer_h - non_client;
            let mut y = s(68);
            y += s(22); // Editor hdr
            y += s(32) * 4 + s(6); // font, tab width, indent, theme
            y += s(22); // Visual Aids hdr
            y += s(24) * 4 + s(10); // 4 checkboxes
            y += s(22); // Behaviour hdr
            y += s(24) * 2; // live diag + format on save -> restore_session top
            let restore_bottom = y + s(22);
            let btn_h = s(28);
            let btn_y = (client_h - s(42)).max(y + s(30));
            assert!(
                restore_bottom < btn_y,
                "dpi={dpi}: restore_session overlaps buttons"
            );
            assert!(
                btn_y + btn_h <= client_h - s(10),
                "dpi={dpi}: OK/Cancel clipped"
            );
        }
    }

    #[test]
    fn picker_nav_target_wraps_pages_and_handles_empty() {
        assert_eq!(picker_nav_target(0, 0, PickerNav::Down, 5), None);
        assert_eq!(picker_nav_target(0, 5, PickerNav::Up, 5), Some(4));
        assert_eq!(picker_nav_target(4, 5, PickerNav::Down, 5), Some(0));
        assert_eq!(picker_nav_target(2, 5, PickerNav::Down, 5), Some(3));
        assert_eq!(picker_nav_target(-1, 5, PickerNav::Down, 5), Some(1));
        assert_eq!(picker_nav_target(2, 10, PickerNav::PageDown, 4), Some(6));
        assert_eq!(picker_nav_target(8, 10, PickerNav::PageDown, 4), Some(9));
        assert_eq!(picker_nav_target(2, 10, PickerNav::PageUp, 4), Some(0));
        assert_eq!(picker_nav_target(7, 10, PickerNav::PageUp, 4), Some(3));
        assert_eq!(picker_nav_target(5, 10, PickerNav::Home, 4), Some(0));
        assert_eq!(picker_nav_target(5, 10, PickerNav::End, 4), Some(9));
        assert_eq!(picker_nav_target(0, 1, PickerNav::Up, 4), Some(0));
        assert_eq!(picker_nav_target(0, 1, PickerNav::Down, 4), Some(0));
    }
}
