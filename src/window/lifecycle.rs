use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    mem::zeroed,
    sync::mpsc,
};

use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    Graphics::Gdi::CreateSolidBrush,
    UI::{
        HiDpi::GetDpiForWindow,
        WindowsAndMessaging::{
            BM_SETCHECK, GetWindowRect, IsIconic, IsZoomed, SW_SHOWMAXIMIZED, SW_SHOWNOACTIVATE,
            SW_SHOWNORMAL, ShowWindow, WM_SETFONT,
        },
    },
};

use crate::settings::{Settings, ThemeMode};

#[cfg(test)]
use super::state::TestHooks;
use super::{
    AUTOSAVE_MAX_WAIT,
    chrome::{self, Hit, Palette},
    chrome_view::WindowFonts,
    crash::sync_dirty_tab,
    dialogs_custom,
    editor::{self, message},
    flows::ModalTask,
    format::FormatOptions,
    input::{NavHistory, NavLocation},
    inspect::PickerKind,
    panes::SplitMode,
    search,
    search_ui::{InputHistory, Panel},
    session,
    state::{
        App, AutosaveState, BannerState, CompareState, PreviewCache, SplitDivider, ThemeBrushes,
        ToastState, ViewPrefs, Window,
    },
    tabs::Tab,
    validation::{ValidationState, ValidationWorker},
    win32_util::{
        apply_tab_width, create_main_hwnd, create_window_children, init_win32_classes, refresh,
        ui_text,
    },
};

impl App {
    pub(super) fn new() -> Result<Self, &'static str> {
        #[cfg(test)]
        editor::serialize_richedit_tests();
        #[cfg(test)]
        let settings = Settings::default();
        #[cfg(not(test))]
        let settings = Settings::load();
        let (instance, main_thread, notify_hwnd) = init_win32_classes()?;
        let (send, receive) = mpsc::channel();
        let format_options = FormatOptions {
            indent: settings.indent,
        };
        let format_on_save = settings.format_on_save;
        let update_channel = settings.update_channel;
        #[cfg(test)]
        let session_dir = None;
        #[cfg(not(test))]
        let session_dir = crate::settings::data_dir();
        #[cfg(not(test))]
        chrome::set_contrast(chrome::system_contrast());
        Ok(Self {
            instance,
            notify_hwnd,
            keyboard_used: false,
            instance_guard: None,
            last_active_window: None,
            windows: Vec::new(),
            next_id: 1,
            main_thread,
            send,
            receive,
            validation_worker: ValidationWorker::new(),
            format_options,
            format_on_save,
            update_channel,
            settings,
            session_dir,
            unowned_session: None,
            preserved_draft_ids: HashSet::new(),
            manifest_backup_failed: false,
            recovery_alert: None,
            autosave: AutosaveState {
                alert: None,
                retry: None,
                saving: None,
                dirty_since: None,
                max_interval: AUTOSAVE_MAX_WAIT,
            },
            close_attempt: None,
            update_discarded_tabs: HashSet::new(),
            shutting_down_for_update: false,
            session_saved_for_shutdown: false,
            available_update: None,
            pending_relaunch_exe: None,
            update_check_id: 0,
            checking_update: false,
            installing_update: false,
            deferred: VecDeque::new(),
            find_history: InputHistory::default(),
            replace_history: InputHistory::default(),
            nav_history: NavHistory::default(),
            #[cfg(test)]
            test_hooks: TestHooks::default(),
        })
    }

    /// Takes over what changed in one window since the last time. The next save writes it.
    pub(super) fn take_view_prefs(&mut self, win_idx: usize) {
        let win = &mut self.windows[win_idx];
        let new = win.view_prefs();
        let old = std::mem::replace(&mut win.saved_prefs, new);
        old.merge_changes(new, &mut self.settings);
    }

    pub(super) fn save_settings(&mut self) {
        self.settings.indent = self.format_options.indent;
        self.settings.format_on_save = self.format_on_save;
        self.settings.update_channel = self.update_channel;
        for index in 0..self.windows.len() {
            self.take_view_prefs(index);
        }
        if let Some(win) = self.windows.first() {
            let mut rc: RECT = unsafe { zeroed() };
            if unsafe { IsIconic(win.hwnd) == 0 && GetWindowRect(win.hwnd, &mut rc) != 0 } {
                let maximized = unsafe { IsZoomed(win.hwnd) != 0 };
                self.settings.window_maximized = maximized;
                if !maximized {
                    let dpi = unsafe { GetDpiForWindow(win.hwnd) }.max(96);
                    let unscale =
                        |px: i32| ((px as i64 * 96 + (dpi as i64 / 2)) / dpi as i64) as i32;
                    self.settings.window_x = Some(rc.left);
                    self.settings.window_y = Some(rc.top);
                    self.settings.window_width = unscale(rc.right - rc.left).clamp(600, 3840);
                    self.settings.window_height = unscale(rc.bottom - rc.top).clamp(360, 2160);
                }
            }
        }
        self.settings.sanitize();
        #[cfg(not(test))]
        self.settings.save();
    }

    pub(super) fn apply_preferences(
        &mut self,
        window_id: u64,
        draft: dialogs_custom::PreferencesDraft,
    ) {
        let prev_theme = self.settings.theme;
        let prev_font = self.settings.font_family.clone();
        let prev_tab_width = self.settings.tab_width;
        let prev_live_diag = self.settings.live_diagnostics;
        let prev_restore = self.settings.restore_session;
        draft.apply_to(&mut self.settings);
        self.settings.sanitize();
        let next_live_diag = self.settings.live_diagnostics;
        let next_restore = self.settings.restore_session;
        self.format_options.indent = self.settings.indent;
        self.format_on_save = self.settings.format_on_save;
        let aids = self.settings.visual_aids();
        let font_family = self.settings.font_family.clone();
        let tab_width = self.settings.tab_width;
        let font_changed = !prev_font.eq_ignore_ascii_case(&font_family);
        let tab_changed = prev_tab_width != tab_width;

        for win in &mut self.windows {
            win.visual_aids = aids;
            win.tab_width = tab_width;
            win.saved_prefs.visual_aids = aids;
            let new_fonts =
                font_changed.then(|| WindowFonts::with_font_family(&win.chrome, &font_family));
            for edit in win.editors() {
                editor::set_visual_aids(edit, aids);
                if let Some(fonts) = &new_fonts {
                    editor::set_font(edit, fonts.edit);
                }
                if tab_changed || font_changed {
                    apply_tab_width(edit, tab_width);
                }
            }
            if let Some(fonts) = new_fonts {
                if !win.preview.is_null() {
                    editor::set_font(win.preview, fonts.preview);
                }
                for control in win.controls.ui_handles() {
                    message(control, WM_SETFONT, fonts.ui as usize, 1);
                }
                for control in win.controls.mono_handles() {
                    message(control, WM_SETFONT, fonts.list as usize, 1);
                }
                win.fonts = fonts;
            }
            refresh(win.hwnd);
        }
        if prev_theme != self.settings.theme {
            self.apply_theme_to_windows(false);
        }
        let target_idx = self.index_by_id(window_id).unwrap_or(0);
        if prev_live_diag != next_live_diag {
            self.set_live_diagnostics(target_idx, next_live_diag);
        }
        if prev_restore != next_restore {
            self.set_restore_session(target_idx, next_restore);
        }
        self.save_settings();
        if let Some(win) = self
            .index_by_id(window_id)
            .and_then(|idx| self.windows.get_mut(idx))
        {
            win.set_notice("Preferences saved");
        }
    }

    /// The user's theme, or in high contrast whether Windows' own colours are dark.
    pub(super) fn is_dark(&self) -> bool {
        chrome::contrast().map_or_else(|| self.settings.theme.is_dark(), |p| p.is_dark())
    }

    /// Reads the high-contrast setting. Tests inject it instead.
    pub(super) fn system_contrast(&self) -> Option<Palette> {
        #[cfg(test)]
        return self.test_hooks.contrast;
        #[cfg(not(test))]
        chrome::system_contrast()
    }

    pub(super) fn apply_theme_to_windows(&mut self, force: bool) {
        let dark = self.is_dark();
        let mut any = false;
        for win in &mut self.windows {
            if force || win.dark != dark {
                win.apply_theme(dark);
                any = true;
            }
        }
        if any {
            self.validation_worker.cancel_current();
            self.schedule_all_stale_panes();
        }
    }

    pub(super) fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.settings.theme = mode;
        self.apply_theme_to_windows(false);
        self.save_settings();
    }

    pub(super) fn refresh_system_theme(&mut self) {
        let changed = chrome::set_contrast(self.system_contrast());
        if !changed && self.settings.theme != ThemeMode::System {
            return;
        }
        self.apply_theme_to_windows(changed);
    }

    pub(super) fn retire_draft(&self, draft_id: &str) {
        if !self.preserved_draft_ids.contains(draft_id) {
            if let Some(dir) = &self.session_dir {
                session::retire_draft(dir, draft_id);
            }
        }
    }

    pub(super) fn queue_picker(&mut self, win_idx: usize, kind: PickerKind) {
        let window_id = self.windows[win_idx].id;
        self.deferred
            .push_back(ModalTask::ShowPicker { window_id, kind });
    }

    /// Syncs a search or replace edit box's text back into the active tab's search state,
    /// enabling multiline mode if line breaks were entered, and scheduling live search for queries.
    pub(super) fn sync_search_input_change(
        &mut self,
        win_idx: usize,
        control: HWND,
        is_query: bool,
    ) {
        let window = &mut self.windows[win_idx];
        let panel = window.panel();
        let raw = ui_text(control);
        let normalized = search::normalize_newlines(&raw);
        if let Some(tab) = window.selected_mut() {
            if is_query && panel != Panel::GoTo {
                tab.search.query = normalized;
                self.find_history.reset_cursor();
            } else if !is_query {
                tab.search.replacement = normalized;
                self.replace_history.reset_cursor();
            }
        }
        if matches!(panel, Panel::Find | Panel::Replace)
            && !window.multiline_search()
            && (raw.contains('\n') || raw.contains('\r'))
        {
            if let Some(tab) = window.selected_mut() {
                tab.search.multiline = true;
            }
            message(window.controls.multiline, BM_SETCHECK, 1, 0);
            window.update_panel_hint();
            window.layout();
        }
        if is_query && matches!(panel, Panel::Find | Panel::Replace) {
            window.schedule_live_search();
        }
    }

    pub(super) fn schedule_all_stale_panes(&self) {
        for window in &self.windows {
            window.schedule_stale_pane();
        }
    }

    /// Brings everything that depends on a tab's text up to date after `edit` changed.
    /// Every edit to an open document goes through here, whoever made it.
    /// Returns what changed in the split clone, if it shows that tab.
    pub(super) fn text_changed(&mut self, win_idx: usize, edit: HWND) -> Option<editor::Change> {
        self.session_saved_for_shutdown = false;
        let live_diagnostics = self.settings.live_diagnostics;
        let window = self.windows.get_mut(win_idx)?;
        editor::text_edited(edit);
        let pane = edit;
        let edit = if !window.split_clone.is_null() && edit == window.split_clone {
            window.take_clone_edit()?
        } else {
            edit
        };
        let pos = window.tabs.iter().position(|tab| tab.edit == edit)?;
        let tab = &mut window.tabs[pos];
        tab.edit_seq += 1;
        tab.draft_seq += 1;
        tab.validation_seq += 1;
        tab.needs_validation = true;
        if !live_diagnostics {
            tab.validation = ValidationState::Idle;
        }
        tab.refresh_untitled_label();
        sync_dirty_tab(tab);
        let tab_id = tab.id;
        let change = window.sync_clone();
        let offset = editor::selection(pane).start;
        if window.active_gutter_width() != window.gutter_width {
            window.layout();
        }
        window.update_title();
        window.schedule_stale_pane();
        self.nav_history.record_edit(NavLocation { tab_id, offset });
        self.mark_search_results_stale(tab_id);
        self.schedule_autosave(win_idx);
        change
    }

    pub(super) fn on_editor_changed(
        &mut self,
        win_idx: usize,
        edit: HWND,
    ) -> Option<editor::Change> {
        let window = self.windows.get_mut(win_idx)?;
        if edit == window.active_edit() || window.selected().is_some_and(|tab| tab.edit == edit) {
            window.notice.clear();
        }
        self.text_changed(win_idx, edit)
    }

    pub(super) fn id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub(super) fn index(&self, hwnd: HWND) -> Option<usize> {
        self.windows.iter().position(|window| window.hwnd == hwnd)
    }

    pub(super) fn index_by_id(&self, id: u64) -> Option<usize> {
        self.windows.iter().position(|window| window.id == id)
    }

    pub(super) fn refresh_all(&self) {
        for window in &self.windows {
            refresh(window.hwnd);
        }
    }

    pub(super) fn update_label(&self) -> Option<String> {
        self.available_update
            .as_ref()
            .map(|info| format!("↑ v{}", info.version))
            .or_else(|| {
                self.pending_relaunch_exe
                    .as_ref()
                    .map(|_| "↑ Restart".to_string())
            })
    }

    pub(super) fn push_alert(&mut self, hwnd: HWND, text: impl Into<String>) {
        self.deferred.push_back(ModalTask::Alert {
            hwnd,
            text: text.into(),
        });
    }

    pub(super) fn new_window(&mut self, blank: bool, at: Option<POINT>) -> Option<usize> {
        let saved_pos = if self.windows.is_empty() && at.is_none() {
            self.settings.window_x.zip(self.settings.window_y)
        } else {
            None
        };
        let (hwnd, chrome) = create_main_hwnd(
            self.instance,
            self.settings.window_width,
            self.settings.window_height,
            at,
            saved_pos,
        )?;
        let dark = self.is_dark();
        let palette = Palette::for_theme(dark);
        let fonts = WindowFonts::with_font_family(&chrome, &self.settings.font_family);
        let visual_aids = self.settings.visual_aids();
        let brushes = ThemeBrushes {
            paper: unsafe { CreateSolidBrush(palette.paper) },
            input: unsafe { CreateSolidBrush(palette.input_bg) },
        };
        let (controls, preview, split_clone, toast_hwnd) =
            create_window_children(hwnd, self.instance, &fonts, dark);
        let id = self.id();
        let index = self.windows.len();
        self.windows.push(Window {
            id,
            hwnd,
            chrome,
            fonts,
            brushes,
            dark,
            tabs: Vec::new(),
            active: 0,
            first_tab: 0,
            closed_tabs: Vec::new(),
            controls,
            cross_tab_results: None,
            loaded_search_tab: None,
            syncing_search_ui: false,
            notice: String::new(),
            worker: self.worker(),
            pending: 0,
            open_batch: None,
            active_requests: HashMap::new(),
            recovery_banner: self.recovery_banner(),
            wrap: self.settings.wrap,
            auto_wrap: false,
            line_numbers: self.settings.line_numbers,
            syntax_highlight: self.settings.syntax_highlight,
            always_on_top: self.settings.always_on_top,
            gutter_width: 0,
            zoom: self.settings.zoom,
            hover: Hit::None,
            banner: BannerState::default(),
            open_menu: None,
            tracking_mouse: false,
            drag: None,
            preview,
            split_clone,
            split_mode: SplitMode::None,
            split_left: None,
            clone_focused: false,
            clone_tab: 0,
            clone_rev: None,
            markdown_preview: self.settings.markdown_preview,
            right_pane_shown: false,
            split_divider: SplitDivider::default(),
            preview_cache: PreviewCache::default(),
            chord_pending: false,
            toast: ToastState {
                hwnd: toast_hwnd,
                text: None,
                last_notice: String::new(),
            },
            visual_aids,
            tab_width: self.settings.tab_width,
            distraction_free_backup: None,
            compare: CompareState::default(),
            follow_timer: false,
            saved_prefs: ViewPrefs {
                wrap: self.settings.wrap,
                zoom: self.settings.zoom,
                line_numbers: self.settings.line_numbers,
                syntax_highlight: self.settings.syntax_highlight,
                always_on_top: self.settings.always_on_top,
                markdown_preview: self.settings.markdown_preview,
                visual_aids,
            },
            last_title: RefCell::new(String::new()),
        });
        if self.settings.always_on_top {
            self.windows[index].apply_always_on_top();
        }
        if blank {
            self.new_tab(index, None);
        }
        unsafe {
            ShowWindow(
                hwnd,
                if cfg!(test) {
                    SW_SHOWNOACTIVATE
                } else if self.windows.len() == 1 && self.settings.window_maximized {
                    SW_SHOWMAXIMIZED
                } else {
                    SW_SHOWNORMAL
                },
            )
        };
        self.windows[index].layout();
        self.windows[index].focus_editor();
        Some(index)
    }

    pub(super) fn cancel_active_operation(&mut self, win_idx: usize) {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return;
        };
        let mut cancelled_any = false;
        let had_open = window.pending > 0 || window.open_batch.is_some();
        let active_tab_id = window.selected().map(|t| t.id);
        let active_tab_searching = window.selected().is_some_and(Tab::is_paged_searching);
        if had_open && window.cancel_open_and_reload_requests() {
            window.notice = "Open cancelled".into();
            cancelled_any = true;
        }
        if active_tab_searching {
            if let Some(tab_id) = active_tab_id {
                window.cancel_tab_requests(tab_id);
                window.notice = "Cancelling search…".into();
                cancelled_any = true;
            }
        }
        if cancelled_any {
            window.stop_progress_timer_if_idle();
            window.layout();
        }
    }

    #[cfg(test)]
    pub(super) fn cancel_pending(&mut self, win_idx: usize) -> bool {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return false;
        };
        let cancelled_any = window.cancel_pending();
        if cancelled_any {
            window.stop_progress_timer_if_idle();
            window.layout();
        }
        cancelled_any
    }
}
