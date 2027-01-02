//! Custom modal dialogs built on `ModalDialog`: update preview, recovery failure, and quick picker.

use super::*;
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

#[cfg(test)]
mod tests {
    use super::*;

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
