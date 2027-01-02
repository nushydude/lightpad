//! The menu bar and context menus: building them, showing them and acting on the choice.

use super::*;

struct TopMenuSwitchState {
    hwnd: HWND,
    menu: HMENU,
    active: TopMenu,
    rects: [(TopMenu, RECT); 7],
    last_screen_pt: Option<(i32, i32)>,
    next_menu: Option<TopMenu>,
}

thread_local! {
    static TOP_MENU_SWITCH_STATE: RefCell<Option<TopMenuSwitchState>> = const { RefCell::new(None) };
    static TOP_MENU_SWITCH_NEXT: Cell<Option<TopMenu>> = const { Cell::new(None) };
}

pub(super) fn hovered_other_top_menu(
    rects: &[(TopMenu, RECT); 7],
    active: TopMenu,
    x: i32,
    y: i32,
) -> Option<TopMenu> {
    for &(menu, rect) in rects {
        if x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom {
            return (menu != active).then_some(menu);
        }
    }
    None
}

/// The menu beside the open one that Left or Right leads to, unless the key is needed to open or
/// close a submenu.
pub(super) fn top_menu_beside(menu: HMENU, active: TopMenu, key: u16) -> Option<TopMenu> {
    let highlighted = |menu| {
        (0..unsafe { GetMenuItemCount(menu) })
            .find(|&at| unsafe { GetMenuState(menu, at as u32, MF_BYPOSITION) } & MF_HILITE != 0)
    };
    let mut open = menu;
    while let Some(at) = highlighted(open) {
        let submenu = unsafe { GetSubMenu(open, at) };
        if submenu.is_null() {
            break;
        }
        if highlighted(submenu).is_none() {
            if key == VK_RIGHT {
                return None;
            }
            break;
        }
        open = submenu;
    }
    let count = TopMenu::ALL.len();
    let at = TopMenu::ALL.iter().position(|&top| top == active)?;
    match key {
        VK_RIGHT => Some(TopMenu::ALL[(at + 1) % count]),
        VK_LEFT if open == menu => Some(TopMenu::ALL[(at + count - 1) % count]),
        _ => None,
    }
}

pub(super) unsafe extern "system" fn menu_msg_filter_proc(
    code: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if code == MSGF_MENU as i32 && lparam != 0 {
        let msg = unsafe { &*(lparam as *const MSG) };
        if msg.message == WM_KEYDOWN {
            let switched = TOP_MENU_SWITCH_STATE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let state = guard.as_mut()?;
                let target = top_menu_beside(state.menu, state.active, msg.wParam as u16)?;
                state.next_menu = Some(target);
                Some(target)
            });
            if switched.is_some() {
                unsafe { EndMenu() };
                return 1;
            }
        }
        if msg.message == WM_MOUSEMOVE {
            let switch_to = TOP_MENU_SWITCH_STATE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let state = guard.as_mut()?;
                let screen_pt = (msg.pt.x, msg.pt.y);
                if state.last_screen_pt == Some(screen_pt) {
                    return None;
                }
                state.last_screen_pt = Some(screen_pt);
                let mut client_pt = msg.pt;
                unsafe { ScreenToClient(state.hwnd, &mut client_pt) };
                let target =
                    hovered_other_top_menu(&state.rects, state.active, client_pt.x, client_pt.y)?;
                state.next_menu = Some(target);
                Some(target)
            });
            if switch_to.is_some() {
                unsafe { EndMenu() };
            }
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

pub(super) struct TopMenuSwitchHook(HHOOK);

impl TopMenuSwitchHook {
    pub(super) fn install(
        hwnd: HWND,
        menu: &Popup,
        active: TopMenu,
        rects: [(TopMenu, RECT); 7],
    ) -> Self {
        let mut cursor = POINT::default();
        let initial_pt = if unsafe { GetCursorPos(&mut cursor) } != 0 {
            Some((cursor.x, cursor.y))
        } else {
            None
        };
        TOP_MENU_SWITCH_NEXT.with(|next| next.set(None));
        TOP_MENU_SWITCH_STATE.with(|slot| {
            *slot.borrow_mut() = Some(TopMenuSwitchState {
                hwnd,
                menu: menu.0,
                active,
                rects,
                last_screen_pt: initial_pt,
                next_menu: None,
            });
        });
        let hook = unsafe {
            SetWindowsHookExW(
                WH_MSGFILTER,
                Some(menu_msg_filter_proc),
                null_mut(),
                GetCurrentThreadId(),
            )
        };
        Self(hook)
    }
}

impl Drop for TopMenuSwitchHook {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { UnhookWindowsHookEx(self.0) };
        }
        let next =
            TOP_MENU_SWITCH_STATE.with(|slot| slot.borrow_mut().take().and_then(|s| s.next_menu));
        TOP_MENU_SWITCH_NEXT.with(|cell| cell.set(next));
    }
}

pub(super) fn take_next_top_menu() -> Option<TopMenu> {
    TOP_MENU_SWITCH_NEXT.with(|cell| cell.replace(None))
}

pub(super) struct Popup(pub(super) HMENU);

fn checked(on: bool) -> u32 {
    if on { MF_CHECKED } else { 0 }
}

fn grayed(off: bool) -> u32 {
    if off { MF_GRAYED } else { 0 }
}

impl Popup {
    pub(super) fn new() -> Self {
        Self(unsafe { CreatePopupMenu() })
    }

    pub(super) fn item(&self, id: u32, label: &str, flags: u32) {
        unsafe { AppendMenuW(self.0, MF_STRING | flags, id as usize, wide(label).as_ptr()) };
    }

    fn action(&self, action: Action, flags: u32) {
        self.labelled(action, action.command().menu, flags);
    }

    /// For a command whose label depends on the state.
    fn labelled(&self, action: Action, label: &str, flags: u32) {
        let text = action.command().menu_text(label);
        self.item(action as u32, &text, flags);
    }

    fn separator(&self) {
        unsafe { AppendMenuW(self.0, MF_SEPARATOR, 0, null()) };
    }

    pub(super) fn submenu(&self, label: &str, menu: Self) {
        if unsafe { AppendMenuW(self.0, MF_POPUP, menu.0 as usize, wide(label).as_ptr()) } != 0 {
            std::mem::forget(menu); // DestroyMenu recursively owns attached submenus.
        }
    }

    pub(super) fn show(&self, hwnd: HWND, mut point: POINT) -> u32 {
        unsafe {
            ClientToScreen(hwnd, &mut point);
            TrackPopupMenu(
                self.0,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                0,
                hwnd,
                null(),
            ) as u32
        }
    }
}

impl Drop for Popup {
    fn drop(&mut self) {
        unsafe { DestroyMenu(self.0) };
    }
}

fn pin_tab_label(pinned: bool) -> &'static str {
    if pinned {
        "Unpin tab"
    } else {
        Action::TogglePinTab.command().menu
    }
}

fn slice_has_other_closable(tabs: impl IntoIterator<Item = (u64, bool)>, active_id: u64) -> bool {
    tabs.into_iter()
        .any(|(id, pinned)| id != active_id && !pinned)
}

fn slice_has_right_closable(pinned_flags: impl IntoIterator<Item = bool>, active: usize) -> bool {
    pinned_flags
        .into_iter()
        .skip(active + 1)
        .any(|pinned| !pinned)
}

pub(super) fn can_close_other_tabs(tabs: &[Tab], active_id: u64) -> bool {
    slice_has_other_closable(tabs.iter().map(|t| (t.id, t.pinned)), active_id)
}

pub(super) fn can_close_tabs_right(tabs: &[Tab], active: usize) -> bool {
    slice_has_right_closable(tabs.iter().map(|t| t.pinned), active)
}

fn menu_slice_item<T: Copy>(result: u32, base: u32, items: &[T]) -> Option<T> {
    result
        .checked_sub(base)
        .and_then(|idx| items.get(idx as usize).copied())
}

pub(super) enum MenuKind {
    Top(TopMenu),
    Language,
    TabContext,
    EditorContext,
    PreviewContext,
    TabsOverflow,
    Encoding,
    Eol,
    Zoom,
}

impl App {
    fn build_language_submenu(&self, tab: &Tab) -> Popup {
        let languages = Popup::new();
        languages.item(LANGUAGE_AUTO, "Auto-detect", checked(!tab.language_locked));
        languages.separator();
        for (idx, language) in LANGUAGES.iter().enumerate() {
            languages.item(
                LANGUAGE_FIRST + idx as u32,
                language.label(),
                checked(tab.language_locked && *language == tab.language),
            );
        }
        languages
    }

    fn build_encoding_submenu(&self, tab: &Tab, base_id: u32, disabled: bool) -> Popup {
        let enc_menu = Popup::new();
        let disabled = grayed(disabled);
        for (idx, enc) in Encoding::ALL.iter().enumerate() {
            enc_menu.item(
                base_id + idx as u32,
                enc.label(),
                checked(*enc == tab.format.encoding()) | disabled,
            );
        }
        enc_menu
    }

    fn build_eol_submenu(&self, tab: &Tab) -> Popup {
        let eol_menu = Popup::new();
        let disabled = grayed(tab.is_read_only());
        for (idx, eol) in Eol::ALL.iter().enumerate() {
            let label = match eol {
                Eol::CrLf => "CRLF (Windows)",
                Eol::Lf => "LF (Unix)",
                Eol::Cr => "CR (Classic Mac)",
            };
            eol_menu.item(
                EOL_FIRST + idx as u32,
                label,
                checked(*eol == tab.format.eol()) | disabled,
            );
        }
        eol_menu
    }

    fn append_move_to_window_submenu(&self, win_idx: usize, menu: &Popup) {
        if self.windows.len() <= 1 {
            return;
        }
        let move_to = Popup::new();
        for (target, window) in self.windows.iter().enumerate() {
            if target != win_idx && target < (TAB_FIRST - MOVE_FIRST) as usize {
                let title = window
                    .selected()
                    .map_or("Lightpad", |tab| tab.label.as_str())
                    .replace('&', "&&");
                move_to.item(
                    MOVE_FIRST + target as u32,
                    &format!("Window {} · {title}", target + 1),
                    0,
                );
            }
        }
        menu.submenu("Move tab to window", move_to);
    }

    fn append_open_tabs_items(&self, window: &Window, menu: &Popup) {
        for (i, tab) in window
            .tabs
            .iter()
            .enumerate()
            .take((LANGUAGE_AUTO - TAB_FIRST) as usize)
        {
            menu.item(
                TAB_FIRST + i as u32,
                &format!(
                    "{}\t{}",
                    tab.label.replace('&', "&&"),
                    byte_size(tab.memory_bytes())
                ),
                checked(window.active == i),
            );
        }
    }

    fn set_tab_language(&mut self, win_idx: usize, language: Option<Language>) {
        let indent = self.format_options.indent;
        let window = &mut self.windows[win_idx];
        if let Some(tab) = window.selected_mut() {
            match language {
                Some(lang) => {
                    tab.language = lang;
                    tab.language_locked = true;
                }
                None => {
                    tab.language_locked = false;
                    tab.language = tab
                        .path
                        .as_deref()
                        .map_or(Language::Plain, Language::detect);
                }
            }
            tab.validation = ValidationState::Idle;
            tab.validation_seq += 1;
            if let Mode::View { pretty, .. } = &mut tab.mode {
                if *pretty {
                    *pretty = format::can_pretty_slice(tab.language);
                    tab.reload_view_display(indent);
                    window.sync_clone();
                }
            }
        }
        self.schedule_autosave(win_idx);
        self.run_validation_for_active(win_idx);
    }

    pub(super) fn build_menu(&self, win_idx: usize, kind: MenuKind) -> Option<Popup> {
        use Action::*;
        let window = &self.windows[win_idx];
        let tab = window.selected()?;
        let editable = grayed(tab.is_read_only());
        let menu = Popup::new();

        match kind {
            MenuKind::Language => return Some(self.build_language_submenu(tab)),
            MenuKind::Encoding => {
                let enc_menu = self.build_encoding_submenu(tab, SAVE_ENC_FIRST, tab.is_read_only());
                if tab.path.is_some() {
                    enc_menu.separator();
                    enc_menu.submenu(
                        "Reopen with Encoding",
                        self.build_encoding_submenu(tab, REOPEN_ENC_FIRST, false),
                    );
                }
                return Some(enc_menu);
            }
            MenuKind::Eol => return Some(self.build_eol_submenu(tab)),
            MenuKind::Zoom => {
                menu.action(ZoomIn, 0);
                menu.action(ZoomOut, 0);
                menu.labelled(ZoomReset, "Reset zoom (100%)", 0);
            }
            MenuKind::TabsOverflow => self.append_open_tabs_items(window, &menu),
            MenuKind::TabContext => self.build_tab_context_menu(win_idx, window, tab, &menu),
            MenuKind::EditorContext => {
                Self::build_editor_context_menu(window, tab, editable, &menu)
            }
            MenuKind::PreviewContext => {
                let has_preview = !window.preview.is_null();
                menu.action(
                    PreviewCopy,
                    grayed(!has_preview || !editor::has_selection(window.preview)),
                );
                menu.action(
                    PreviewSelectAll,
                    grayed(!has_preview || editor::length(window.preview) == 0),
                );
            }
            MenuKind::Top(TopMenu::File) => self.build_file_menu(window, tab, editable, &menu),
            MenuKind::Top(TopMenu::Edit) => Self::build_edit_menu(window, tab, editable, &menu),
            MenuKind::Top(TopMenu::Search) => Self::build_search_menu(window, tab, editable, &menu),
            MenuKind::Top(TopMenu::Format) => self.build_format_menu(tab, &menu),
            MenuKind::Top(TopMenu::View) => self.build_view_menu(window, tab, &menu),
            MenuKind::Top(TopMenu::Tabs) => self.build_tabs_menu(win_idx, window, tab, &menu),
            MenuKind::Top(TopMenu::Help) => self.build_help_menu(&menu),
        }
        Some(menu)
    }

    fn build_tab_context_menu(&self, win_idx: usize, window: &Window, tab: &Tab, menu: &Popup) {
        use Action::*;
        let has_path = grayed(tab.path.is_none());
        menu.action(CopyPath, has_path);
        menu.action(RevealInExplorer, has_path);
        menu.separator();
        menu.labelled(TogglePinTab, pin_tab_label(tab.pinned), 0);
        menu.action(Detach, 0);
        self.append_move_to_window_submenu(win_idx, menu);
        menu.separator();
        menu.action(CloseTab, 0);
        menu.action(
            CloseOtherTabs,
            grayed(!can_close_other_tabs(&window.tabs, tab.id)),
        );
        menu.action(
            CloseTabsRight,
            grayed(!can_close_tabs_right(&window.tabs, window.active)),
        );
        menu.action(ReopenClosedTab, grayed(window.closed_tabs.is_empty()));
    }

    fn build_editor_context_menu(window: &Window, tab: &Tab, editable: u32, menu: &Popup) {
        use Action::*;
        let has_sel = editor::has_selection(window.active_edit());
        let has_text = editor::length(tab.edit) > 0;
        let cut_del_flags = grayed(tab.is_read_only() || !has_sel);
        menu.action(
            Undo,
            grayed(tab.is_read_only() || !editor::can_undo(tab.edit)),
        );
        menu.action(
            Redo,
            grayed(tab.is_read_only() || !editor::can_redo(tab.edit)),
        );
        menu.separator();
        menu.action(Cut, cut_del_flags);
        menu.action(Copy, grayed(!has_sel));
        menu.action(
            Paste,
            grayed(tab.is_read_only() || !editor::clipboard_has_text()),
        );
        menu.action(Delete, cut_del_flags);
        menu.separator();
        menu.action(SelectAll, grayed(!has_text));
        menu.separator();
        menu.action(Find, 0);
        menu.action(Replace, editable);
        menu.action(Wrap, checked(window.wrap));
    }

    fn build_file_menu(&self, window: &Window, tab: &Tab, editable: u32, menu: &Popup) {
        use Action::*;
        menu.action(New, 0);
        menu.action(NewWindow, 0);
        menu.action(Open, 0);
        if !self.settings.recent_files.is_empty() {
            let recent = Popup::new();
            for (idx, path) in self.settings.recent_files.iter().enumerate() {
                recent.item(RECENT_FIRST + idx as u32, &path.replace('&', "&&"), 0);
            }
            recent.separator();
            recent.item(RECENT_CLEAR, "Clear recent files", 0);
            menu.submenu("Open recent", recent);
        }
        menu.action(ReopenClosedTab, grayed(window.closed_tabs.is_empty()));
        menu.action(ToggleRestoreSession, checked(self.settings.restore_session));
        menu.separator();
        menu.action(Save, editable);
        menu.action(SaveAs, editable);
        menu.action(Reload, grayed(tab.path.is_none()));
        menu.submenu(
            "Reopen with Encoding",
            self.build_encoding_submenu(tab, REOPEN_ENC_FIRST, tab.path.is_none()),
        );
        menu.submenu(
            "Save with Encoding",
            self.build_encoding_submenu(tab, SAVE_ENC_FIRST, tab.is_read_only()),
        );
        menu.submenu("Line Endings", self.build_eol_submenu(tab));
        menu.action(DocumentInfo, 0);
        if tab.disk_conflict {
            menu.separator();
            menu.action(ConflictReload, 0);
            menu.action(ConflictSaveCopy, 0);
            menu.action(ConflictKeep, 0);
        } else if tab.external_changed {
            menu.separator();
            menu.action(ExternalReload, 0);
            menu.action(ExternalKeep, 0);
        }
        menu.separator();
        let win_int = Popup::new();
        let reg_state = std::env::current_exe()
            .ok()
            .map(|exe| shell_assoc::registration_state(&exe))
            .unwrap_or(RegistrationState::Unregistered);
        let reg_label = match reg_state {
            RegistrationState::RegisteredElsewhere(_) => "Update file type registration",
            _ => RegisterFileTypes.command().menu,
        };
        win_int.labelled(
            RegisterFileTypes,
            reg_label,
            checked(matches!(reg_state, RegistrationState::RegisteredCurrent)),
        );
        win_int.action(OpenDefaultApps, 0);
        win_int.action(
            ToggleContextMenu,
            checked(shell_assoc::is_context_menu_enabled()),
        );
        win_int.separator();
        win_int.action(
            UnregisterFileTypes,
            grayed(matches!(reg_state, RegistrationState::Unregistered)),
        );
        menu.submenu("Windows integration", win_int);
        menu.action(Preferences, 0);
        menu.separator();
        menu.action(CloseTab, 0);
        menu.action(Exit, 0);
    }

    fn build_edit_menu(window: &Window, tab: &Tab, editable: u32, menu: &Popup) {
        use Action::*;
        let has_sel = editor::has_selection(window.active_edit());
        let has_text = editor::length(tab.edit) > 0;
        let cut_del_flags = grayed(tab.is_read_only() || !has_sel);
        menu.action(
            Undo,
            grayed(tab.is_read_only() || !editor::can_undo(tab.edit)),
        );
        menu.action(
            Redo,
            grayed(tab.is_read_only() || !editor::can_redo(tab.edit)),
        );
        menu.separator();
        menu.action(Cut, cut_del_flags);
        menu.action(Copy, grayed(!has_sel));
        menu.action(
            Paste,
            grayed(tab.is_read_only() || !editor::clipboard_has_text()),
        );
        menu.action(Delete, cut_del_flags);
        menu.separator();
        let lines = Popup::new();
        for act in [
            DuplicateLine,
            DeleteLine,
            InsertLineBelow,
            InsertLineAbove,
            SelectLine,
            IndentLines,
            OutdentLines,
            MoveLineUp,
            MoveLineDown,
            ToggleComment,
        ] {
            lines.action(act, editable);
        }
        lines.separator();
        for act in [
            SortLinesAsc,
            SortLinesDesc,
            SortLinesNaturalAsc,
            SortLinesNaturalDesc,
            ReverseLines,
            RemoveEmptyLines,
            DeduplicateLines,
            TrimTrailingWhitespace,
        ] {
            lines.action(act, editable);
        }
        lines.separator();
        lines.action(ToUppercase, editable);
        lines.action(ToLowercase, editable);
        menu.submenu("Lines && Text", lines);
        let cursors = Popup::new();
        for act in [
            AddNextOccurrence,
            AddCursorAbove,
            AddCursorBelow,
            SelectAllOccurrences,
            SkipOccurrence,
        ] {
            cursors.action(act, editable);
        }
        cursors.action(
            RemoveLastCursor,
            grayed(tab.is_read_only() || editor::cursor_count(window.active_edit()) <= 1),
        );
        menu.submenu("Multiple cursors", cursors);
        menu.separator();
        menu.action(InsertDateTime, editable);
        menu.action(WordCount, 0);
        menu.separator();
        menu.action(SelectAll, grayed(!has_text));
    }

    fn build_search_menu(window: &Window, tab: &Tab, editable: u32, menu: &Popup) {
        use Action::*;
        menu.action(Find, 0);
        menu.action(FindAll, 0);
        menu.action(FindAllTabs, 0);
        menu.action(FindInFolder, 0);
        menu.action(FilterLines, 0);
        menu.action(FilterLinesInvert, 0);
        menu.action(Replace, editable);
        menu.separator();
        menu.action(NextMatch, 0);
        menu.action(PrevMatch, 0);
        menu.action(FindNextFromSelection, 0);
        menu.action(FindPrevFromSelection, editable);
        menu.separator();
        menu.action(ToggleWholeWord, checked(window.whole_word()));
        menu.action(
            ToggleInSelection,
            checked(tab.search.in_selection.is_some()) | editable,
        );
        menu.action(ToggleRegex, checked(window.use_regex()));
        menu.action(ToggleMultiline, checked(window.multiline_search()));
        menu.separator();
        menu.labelled(
            GoTo,
            if tab.is_paged() {
                "Jump to offset / %…"
            } else {
                GoTo.command().menu
            },
            0,
        );
        let has_outline = !tab.is_read_only() && picker::supports_outline(tab.language);
        menu.action(DocumentOutline, grayed(!has_outline));
        menu.action(JumpMatchingBracket, 0);
        menu.separator();
        menu.action(NavigateBack, editable);
        menu.action(NavigateForward, editable);
        menu.action(GoToLastEdit, 0);
    }

    fn build_format_menu(&self, tab: &Tab, menu: &Popup) {
        use Action::*;
        menu.action(
            Format,
            grayed(tab.is_read_only() || !tab.language.can_format()),
        );
        menu.action(
            MinifyJson,
            grayed(tab.is_read_only() || tab.language != Language::Json),
        );
        menu.action(
            ValidateDocument,
            grayed(tab.is_read_only() || !tab.language.can_validate()),
        );
        menu.action(
            ToggleLiveDiagnostics,
            checked(self.settings.live_diagnostics),
        );
        menu.separator();
        menu.action(
            IndentSpaces2,
            checked(self.format_options.indent == Indent::Spaces2),
        );
        menu.action(
            IndentSpaces4,
            checked(self.format_options.indent == Indent::Spaces4),
        );
        menu.action(
            IndentTabs,
            checked(self.format_options.indent == Indent::Tabs),
        );
        menu.separator();
        menu.action(FormatOnSave, checked(self.format_on_save));
        menu.separator();
        menu.submenu("Language", self.build_language_submenu(tab));
    }

    fn build_view_menu(&self, window: &Window, tab: &Tab, menu: &Popup) {
        use Action::*;
        menu.action(Wrap, checked(window.wrap));
        menu.action(ToggleLineNumbers, checked(window.line_numbers));
        menu.action(ToggleSyntax, checked(window.syntax_highlight));
        menu.action(
            ToggleWhitespace,
            checked(window.visual_aids.show_whitespace),
        );
        menu.action(
            ToggleHighlightCurrentLine,
            checked(window.visual_aids.highlight_current_line),
        );
        menu.action(
            ToggleDistractionFree,
            checked(window.chrome.is_distraction_free()),
        );
        menu.action(ToggleAlwaysOnTop, checked(window.always_on_top));
        menu.action(ToggleMarkdownPreview, checked(window.markdown_preview));
        menu.action(
            SplitEditor,
            checked(matches!(window.split_mode, SplitMode::SplitEditor { .. })),
        );
        menu.action(SplitWithTab, grayed(window.tabs.len() <= 1));
        menu.action(CompareWithTab, grayed(window.tabs.len() <= 1));
        if matches!(window.split_mode, SplitMode::Compare { .. }) {
            menu.action(NextDiff, 0);
            menu.action(PrevDiff, 0);
            menu.action(
                ToggleCompareIgnoreWhitespace,
                checked(window.compare_options().ignore_whitespace),
            );
        }
        if window.split_pane_active() {
            menu.action(CloseSplit, 0);
        }
        let theme_menu = Popup::new();
        theme_menu.action(
            ThemeSystem,
            checked(self.settings.theme == ThemeMode::System),
        );
        theme_menu.action(ThemeLight, checked(self.settings.theme == ThemeMode::Light));
        theme_menu.action(ThemeDark, checked(self.settings.theme == ThemeMode::Dark));
        menu.submenu("Theme", theme_menu);
        menu.separator();
        menu.action(ZoomIn, 0);
        menu.action(ZoomOut, 0);
        menu.action(ZoomReset, 0);
        menu.separator();
        if tab.is_paged() {
            menu.action(PrevPage, 0);
            menu.action(NextPage, 0);
        }
        let available = tab.path.is_some() && tab.unloaded().is_none();
        menu.action(
            FollowFile,
            checked(window.follows_end()) | grayed(!available),
        );
    }

    fn build_tabs_menu(&self, win_idx: usize, window: &Window, tab: &Tab, menu: &Popup) {
        use Action::*;
        menu.action(QuickSwitchTab, 0);
        menu.action(CommandPalette, 0);
        menu.labelled(TogglePinTab, pin_tab_label(tab.pinned), 0);
        menu.separator();
        menu.action(Detach, 0);
        self.append_move_to_window_submenu(win_idx, menu);
        menu.separator();
        self.append_open_tabs_items(window, menu);
        menu.separator();
        menu.action(CloseTab, 0);
        menu.action(
            CloseOtherTabs,
            grayed(!can_close_other_tabs(&window.tabs, tab.id)),
        );
        menu.action(
            CloseTabsRight,
            grayed(!can_close_tabs_right(&window.tabs, window.active)),
        );
    }

    fn build_help_menu(&self, menu: &Popup) {
        use Action::*;
        if let Some(info) = &self.available_update {
            let label = if self.pending_relaunch_exe.is_some() {
                format!("Restart to finish update v{}…", info.version)
            } else {
                format!("Install update v{}…", info.version)
            };
            menu.labelled(InstallUpdate, &label, grayed(self.installing_update));
            menu.separator();
        } else if self.pending_relaunch_exe.is_some() {
            menu.labelled(
                InstallUpdate,
                "Restart to finish update…",
                grayed(self.installing_update),
            );
            menu.separator();
        }
        menu.action(
            CheckUpdates,
            grayed(self.checking_update || self.installing_update),
        );
        menu.separator();
        menu.action(
            ChannelStable,
            checked(self.update_channel == UpdateChannel::Stable),
        );
        menu.action(
            ChannelPreview,
            checked(self.update_channel == UpdateChannel::Preview),
        );
        menu.separator();
        menu.action(About, 0);
    }

    pub(super) fn queue_menu(&mut self, win_idx: usize, point: POINT, kind: MenuKind) {
        let open_top = match kind {
            MenuKind::Top(top) => Some(top),
            _ => None,
        };
        let Some(menu) = self.build_menu(win_idx, kind) else {
            return;
        };
        let window_id = self.windows[win_idx].id;
        let hwnd = self.windows[win_idx].hwnd;
        self.windows[win_idx].open_menu = open_top;
        refresh(hwnd);
        self.deferred.push_back(ModalTask::ShowMenu {
            window_id,
            hwnd,
            point,
            menu,
            top_menu: open_top,
        });
    }

    pub(super) fn apply_menu_result(&mut self, win_idx: usize, result: u32) {
        if let Some(action) = Action::from_id(result) {
            self.action(win_idx, action);
        } else if (MOVE_FIRST..TAB_FIRST).contains(&result) {
            let to = (result - MOVE_FIRST) as usize;
            if to < self.windows.len() {
                self.move_tab(win_idx, self.windows[win_idx].active, to, None);
            }
        } else if (TAB_FIRST..LANGUAGE_AUTO).contains(&result) {
            self.windows[win_idx].activate((result - TAB_FIRST) as usize);
        } else if result == LANGUAGE_AUTO {
            self.set_tab_language(win_idx, None);
        } else if let Some(language) = menu_slice_item(result, LANGUAGE_FIRST, LANGUAGES) {
            self.set_tab_language(win_idx, Some(language));
        } else if let Some(encoding) = menu_slice_item(result, REOPEN_ENC_FIRST, &Encoding::ALL) {
            self.reopen_with_encoding(win_idx, encoding);
        } else if let Some(encoding) = menu_slice_item(result, SAVE_ENC_FIRST, &Encoding::ALL) {
            self.save_with_encoding(win_idx, encoding);
        } else if let Some(eol) = menu_slice_item(result, EOL_FIRST, &Eol::ALL) {
            self.set_tab_eol(win_idx, eol);
        } else if result == RECENT_CLEAR {
            self.settings.clear_recent();
            self.save_settings();
            self.windows[win_idx].set_notice("Recent files cleared");
        } else if let Some(path_str) = result
            .checked_sub(RECENT_FIRST)
            .and_then(|idx| self.settings.recent_files.get(idx as usize))
            .cloned()
        {
            self.open_paths(win_idx, vec![PathBuf::from(path_str)]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_menu_enablement_respects_pinned_tabs() {
        // Only other tab is pinned -> Close Other disabled.
        assert!(!slice_has_other_closable([(1, true), (2, false)], 2));
        // Another unpinned tab exists -> Close Other enabled.
        assert!(slice_has_other_closable(
            [(1, true), (2, false), (3, false)],
            2
        ));
        // Right tabs all pinned -> Close Right disabled.
        assert!(!slice_has_right_closable([false, true, true], 0));
        // Right has at least one unpinned tab -> Close Right enabled.
        assert!(slice_has_right_closable([false, true, false], 0));
        // Active is last tab -> Close Right disabled.
        assert!(!slice_has_right_closable([false, false], 1));
    }
}
