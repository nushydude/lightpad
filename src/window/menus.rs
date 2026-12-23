//! The menu bar and context menus: building them, showing them and acting on the choice.

use super::*;

struct MenuHoverState {
    hwnd: HWND,
    menu: HMENU,
    active: TopMenu,
    rects: [(TopMenu, RECT); 7],
    last_screen_pt: Option<(i32, i32)>,
    next_menu: Option<TopMenu>,
}

thread_local! {
    static MENU_HOVER_STATE: RefCell<Option<MenuHoverState>> = const { RefCell::new(None) };
    static MENU_HOVER_NEXT: Cell<Option<TopMenu>> = const { Cell::new(None) };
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
            let switched = MENU_HOVER_STATE.with(|slot| {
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
            let switch_to = MENU_HOVER_STATE.with(|slot| {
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

pub(super) struct MenuHoverHook(HHOOK);

impl MenuHoverHook {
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
        MENU_HOVER_NEXT.with(|next| next.set(None));
        MENU_HOVER_STATE.with(|slot| {
            *slot.borrow_mut() = Some(MenuHoverState {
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

impl Drop for MenuHoverHook {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { UnhookWindowsHookEx(self.0) };
        }
        let next = MENU_HOVER_STATE.with(|slot| slot.borrow_mut().take().and_then(|s| s.next_menu));
        MENU_HOVER_NEXT.with(|cell| cell.set(next));
    }
}

pub(super) fn take_hovered_next_menu() -> Option<TopMenu> {
    MENU_HOVER_NEXT.with(|cell| cell.replace(None))
}

pub(super) struct Popup(pub(super) HMENU);

fn checked(on: bool) -> u32 {
    if on { MF_CHECKED } else { 0 }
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
        languages.item(
            LANGUAGE_AUTO,
            "Auto-detect",
            if !tab.language_locked { MF_CHECKED } else { 0 },
        );
        languages.separator();
        for (idx, language) in LANGUAGES.iter().enumerate() {
            let checked = tab.language_locked && *language == tab.language;
            languages.item(
                LANGUAGE_FIRST + idx as u32,
                language.label(),
                if checked { MF_CHECKED } else { 0 },
            );
        }
        languages
    }

    fn build_reopen_encoding_submenu(&self, tab: &Tab) -> Popup {
        let enc_menu = Popup::new();
        let disabled = if tab.path.is_none() { MF_GRAYED } else { 0 };
        for (idx, enc) in Encoding::ALL.iter().enumerate() {
            let checked = if *enc == tab.format.encoding() {
                MF_CHECKED
            } else {
                0
            };
            enc_menu.item(
                REOPEN_ENC_FIRST + idx as u32,
                enc.label(),
                checked | disabled,
            );
        }
        enc_menu
    }

    fn build_save_encoding_submenu(&self, tab: &Tab) -> Popup {
        let enc_menu = Popup::new();
        let disabled = if tab.viewing() { MF_GRAYED } else { 0 };
        for (idx, enc) in Encoding::ALL.iter().enumerate() {
            let checked = if *enc == tab.format.encoding() {
                MF_CHECKED
            } else {
                0
            };
            enc_menu.item(SAVE_ENC_FIRST + idx as u32, enc.label(), checked | disabled);
        }
        enc_menu
    }

    fn build_eol_submenu(&self, tab: &Tab) -> Popup {
        let eol_menu = Popup::new();
        let disabled = if tab.viewing() { MF_GRAYED } else { 0 };
        for (idx, eol) in Eol::ALL.iter().enumerate() {
            let label = match eol {
                Eol::CrLf => "CRLF (Windows)",
                Eol::Lf => "LF (Unix)",
                Eol::Cr => "CR (Classic Mac)",
            };
            let checked = if *eol == tab.format.eol() {
                MF_CHECKED
            } else {
                0
            };
            eol_menu.item(EOL_FIRST + idx as u32, label, checked | disabled);
        }
        eol_menu
    }

    pub(super) fn build_menu(&self, index: usize, kind: MenuKind) -> Option<Popup> {
        use Action::*;
        let window = &self.windows[index];
        let tab = window.selected()?;
        let editable = if tab.viewing() { MF_GRAYED } else { 0 };
        let menu = Popup::new();

        match kind {
            MenuKind::Language => return Some(self.build_language_submenu(tab)),
            MenuKind::Encoding => {
                let enc_menu = self.build_save_encoding_submenu(tab);
                if tab.path.is_some() {
                    enc_menu.separator();
                    enc_menu.submenu(
                        "Reopen with Encoding",
                        self.build_reopen_encoding_submenu(tab),
                    );
                }
                return Some(enc_menu);
            }
            MenuKind::Eol => return Some(self.build_eol_submenu(tab)),
            MenuKind::Zoom => {
                menu.action(ZoomIn, 0);
                menu.action(ZoomOut, 0);
                menu.labelled(ZoomReset, "Reset zoom (100%)", 0);
                return Some(menu);
            }
            MenuKind::TabsOverflow => {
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
                return Some(menu);
            }
            MenuKind::TabContext => {
                let has_path = if tab.path.is_some() { 0 } else { MF_GRAYED };
                menu.action(CopyPath, has_path);
                menu.action(RevealInExplorer, has_path);
                menu.separator();
                menu.labelled(
                    TogglePinTab,
                    if tab.pinned {
                        "Unpin tab"
                    } else {
                        TogglePinTab.command().menu
                    },
                    0,
                );
                menu.action(Detach, 0);
                if self.windows.len() > 1 {
                    let move_to = Popup::new();
                    for (target, window) in self.windows.iter().enumerate() {
                        if target != index && target < (TAB_FIRST - MOVE_FIRST) as usize {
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
                menu.separator();
                menu.action(CloseTab, 0);
                menu.action(
                    CloseOtherTabs,
                    if window.tabs.len() > 1 { 0 } else { MF_GRAYED },
                );
                menu.action(
                    CloseTabsRight,
                    if window.active + 1 < window.tabs.len() {
                        0
                    } else {
                        MF_GRAYED
                    },
                );
                menu.action(
                    ReopenClosedTab,
                    if window.closed_tabs.is_empty() {
                        MF_GRAYED
                    } else {
                        0
                    },
                );
                return Some(menu);
            }
            MenuKind::EditorContext => {
                let has_sel = editor::has_selection(window.active_edit());
                let has_text = editor::length(tab.edit) > 0;
                let undo_flags = if !tab.viewing() && editor::can_undo(tab.edit) {
                    0
                } else {
                    MF_GRAYED
                };
                let redo_flags = if !tab.viewing() && editor::can_redo(tab.edit) {
                    0
                } else {
                    MF_GRAYED
                };
                let cut_del_flags = if !tab.viewing() && has_sel {
                    0
                } else {
                    MF_GRAYED
                };
                let copy_flags = if has_sel { 0 } else { MF_GRAYED };
                let paste_flags = if !tab.viewing() && editor::clipboard_has_text() {
                    0
                } else {
                    MF_GRAYED
                };
                let select_all_flags = if has_text { 0 } else { MF_GRAYED };
                menu.action(Undo, undo_flags);
                menu.action(Redo, redo_flags);
                menu.separator();
                menu.action(Cut, cut_del_flags);
                menu.action(Copy, copy_flags);
                menu.action(Paste, paste_flags);
                menu.action(Delete, cut_del_flags);
                menu.separator();
                menu.action(SelectAll, select_all_flags);
                menu.separator();
                menu.action(Find, 0);
                menu.action(Replace, editable);
                menu.action(Wrap, checked(window.wrap));
                return Some(menu);
            }
            MenuKind::PreviewContext => {
                let copy_flags = if editor::has_selection(window.preview) {
                    0
                } else {
                    MF_GRAYED
                };
                let select_all_flags = if editor::length(window.preview) > 0 {
                    0
                } else {
                    MF_GRAYED
                };
                menu.action(PreviewCopy, copy_flags);
                menu.action(PreviewSelectAll, select_all_flags);
                return Some(menu);
            }
            MenuKind::Top(TopMenu::File) => {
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
                menu.action(
                    ReopenClosedTab,
                    if window.closed_tabs.is_empty() {
                        MF_GRAYED
                    } else {
                        0
                    },
                );
                menu.action(ToggleRestoreSession, checked(self.settings.restore_session));
                menu.separator();
                menu.action(Save, editable);
                menu.action(SaveAs, editable);
                menu.action(Reload, if tab.path.is_none() { MF_GRAYED } else { 0 });
                menu.submenu(
                    "Reopen with Encoding",
                    self.build_reopen_encoding_submenu(tab),
                );
                menu.submenu("Save with Encoding", self.build_save_encoding_submenu(tab));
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
                    if matches!(reg_state, RegistrationState::Unregistered) {
                        MF_GRAYED
                    } else {
                        0
                    },
                );
                menu.submenu("Windows integration", win_int);
                menu.separator();
                menu.action(CloseTab, 0);
                menu.action(Exit, 0);
            }
            MenuKind::Top(TopMenu::Edit) => {
                menu.action(Undo, editable);
                menu.action(Redo, editable);
                menu.separator();
                menu.action(Cut, editable);
                menu.action(Copy, 0);
                menu.action(Paste, editable);
                menu.action(Delete, editable);
                menu.separator();
                let lines = Popup::new();
                lines.action(DuplicateLine, editable);
                lines.action(DeleteLine, editable);
                lines.action(InsertLineBelow, editable);
                lines.action(InsertLineAbove, editable);
                lines.action(SelectLine, editable);
                lines.action(IndentLines, editable);
                lines.action(OutdentLines, editable);
                lines.action(MoveLineUp, editable);
                lines.action(MoveLineDown, editable);
                lines.action(ToggleComment, editable);
                lines.separator();
                lines.action(SortLinesAsc, editable);
                lines.action(SortLinesDesc, editable);
                lines.action(SortLinesNaturalAsc, editable);
                lines.action(SortLinesNaturalDesc, editable);
                lines.action(ReverseLines, editable);
                lines.action(RemoveEmptyLines, editable);
                lines.action(DeduplicateLines, editable);
                lines.action(TrimTrailingWhitespace, editable);
                lines.separator();
                lines.action(ToUppercase, editable);
                lines.action(ToLowercase, editable);
                menu.submenu("Lines & Text", lines);
                let cursors = Popup::new();
                cursors.action(AddNextOccurrence, editable);
                cursors.action(AddCursorAbove, editable);
                cursors.action(AddCursorBelow, editable);
                cursors.action(SelectAllOccurrences, editable);
                cursors.action(SkipOccurrence, editable);
                cursors.action(
                    RemoveLastCursor,
                    if !tab.viewing() && editor::cursor_count(window.active_edit()) > 1 {
                        0
                    } else {
                        MF_GRAYED
                    },
                );
                menu.submenu("Multiple cursors", cursors);
                menu.separator();
                menu.action(InsertDateTime, editable);
                menu.action(WordCount, 0);
                menu.separator();
                menu.action(SelectAll, 0);
            }
            MenuKind::Top(TopMenu::Search) => {
                menu.action(Find, 0);
                menu.action(FindAll, 0);
                menu.action(FindAllTabs, 0);
                menu.action(Replace, editable);
                menu.separator();
                menu.action(NextMatch, 0);
                menu.action(PrevMatch, editable);
                menu.action(FindNextFromSelection, 0);
                menu.action(FindPrevFromSelection, editable);
                menu.separator();
                menu.action(ToggleWholeWord, checked(window.whole_word()));
                menu.action(
                    ToggleInSelection,
                    if tab.search.in_selection.is_some() {
                        MF_CHECKED
                    } else {
                        editable
                    },
                );
                menu.action(ToggleRegex, checked(window.use_regex()));
                menu.action(ToggleMultiline, checked(window.multiline_search()));
                menu.separator();
                menu.labelled(
                    GoTo,
                    if tab.viewing() {
                        "Jump to offset / %…"
                    } else {
                        GoTo.command().menu
                    },
                    0,
                );
            }
            MenuKind::Top(TopMenu::Format) => {
                let format_flags = if tab.viewing() || !tab.language.can_format() {
                    MF_GRAYED
                } else {
                    0
                };
                let minify_flags = if tab.viewing() || tab.language != Language::Json {
                    MF_GRAYED
                } else {
                    0
                };
                let validate_flags = if tab.viewing() || !tab.language.can_validate() {
                    MF_GRAYED
                } else {
                    0
                };
                menu.action(Format, format_flags);
                menu.action(MinifyJson, minify_flags);
                menu.action(ValidateDocument, validate_flags);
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
            MenuKind::Top(TopMenu::View) => {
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
                menu.action(
                    SplitWithTab,
                    if window.tabs.len() > 1 { 0 } else { MF_GRAYED },
                );
                menu.action(
                    CompareWithTab,
                    if window.tabs.len() > 1 { 0 } else { MF_GRAYED },
                );
                if matches!(window.split_mode, SplitMode::Compare { .. }) {
                    menu.action(NextDiff, 0);
                    menu.action(PrevDiff, 0);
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
                if tab.viewing() {
                    menu.separator();
                    menu.action(PrevPage, 0);
                    menu.action(NextPage, 0);
                } else {
                    menu.separator();
                }
                let available = tab.path.is_some() && tab.unloaded().is_none();
                menu.action(
                    FollowFile,
                    checked(window.follows_end()) | if available { 0 } else { MF_GRAYED },
                );
            }
            MenuKind::Top(TopMenu::Tabs) => {
                menu.action(QuickSwitchTab, 0);
                menu.action(CommandPalette, 0);
                menu.labelled(
                    TogglePinTab,
                    if tab.pinned {
                        "Unpin tab"
                    } else {
                        TogglePinTab.command().menu
                    },
                    0,
                );
                menu.separator();
                menu.action(Detach, 0);
                if self.windows.len() > 1 {
                    let move_to = Popup::new();
                    for (target, window) in self.windows.iter().enumerate() {
                        if target != index && target < (TAB_FIRST - MOVE_FIRST) as usize {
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
                menu.separator();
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
                menu.separator();
                menu.action(CloseTab, 0);
            }
            MenuKind::Top(TopMenu::Help) => {
                if let Some(info) = &self.available_update {
                    menu.labelled(
                        InstallUpdate,
                        &format!("Install update v{}…", info.version),
                        if self.installing_update { MF_GRAYED } else { 0 },
                    );
                    menu.separator();
                }
                menu.action(
                    CheckUpdates,
                    if self.checking_update || self.installing_update {
                        MF_GRAYED
                    } else {
                        0
                    },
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
        }
        Some(menu)
    }

    pub(super) fn queue_menu(&mut self, index: usize, point: POINT, kind: MenuKind) {
        let open_top = match kind {
            MenuKind::Top(top) => Some(top),
            _ => None,
        };
        let Some(menu) = self.build_menu(index, kind) else {
            return;
        };
        let window_id = self.windows[index].id;
        let hwnd = self.windows[index].hwnd;
        self.windows[index].open_menu = open_top;
        refresh(hwnd);
        self.deferred.push_back(ModalTask::ShowMenu {
            window_id,
            hwnd,
            point,
            menu,
            top_menu: open_top,
        });
    }

    pub(super) fn apply_menu_result(&mut self, index: usize, result: u32) {
        if let Some(action) = Action::from_id(result) {
            self.action(index, action);
        } else if (MOVE_FIRST..TAB_FIRST).contains(&result) {
            let to = (result - MOVE_FIRST) as usize;
            if to < self.windows.len() {
                self.move_tab(index, self.windows[index].active, to, None);
            }
        } else if (TAB_FIRST..LANGUAGE_AUTO).contains(&result) {
            self.windows[index].activate((result - TAB_FIRST) as usize);
        } else if result == LANGUAGE_AUTO {
            let window = &mut self.windows[index];
            if let Some(tab) = window.selected_mut() {
                tab.language_locked = false;
                tab.language = tab
                    .path
                    .as_deref()
                    .map_or(Language::Plain, Language::detect);
                tab.validation = ValidationState::Idle;
                tab.validation_seq += 1;
            }
            self.run_validation_for_active(index);
        } else if let Some(language) = result
            .checked_sub(LANGUAGE_FIRST)
            .and_then(|id| LANGUAGES.get(id as usize))
        {
            let window = &mut self.windows[index];
            if let Some(tab) = window.selected_mut() {
                tab.language = *language;
                tab.language_locked = true;
                tab.validation = ValidationState::Idle;
                tab.validation_seq += 1;
            }
            self.run_validation_for_active(index);
        } else if let Some(encoding) = result
            .checked_sub(REOPEN_ENC_FIRST)
            .and_then(|id| Encoding::ALL.get(id as usize))
            .copied()
        {
            self.reopen_with_encoding(index, encoding);
        } else if let Some(encoding) = result
            .checked_sub(SAVE_ENC_FIRST)
            .and_then(|id| Encoding::ALL.get(id as usize))
            .copied()
        {
            self.save_with_encoding(index, encoding);
        } else if let Some(eol) = result
            .checked_sub(EOL_FIRST)
            .and_then(|id| Eol::ALL.get(id as usize))
            .copied()
        {
            self.set_tab_eol(index, eol);
        } else if result == RECENT_CLEAR {
            self.settings.clear_recent();
            self.save_settings();
            self.windows[index].notice = "Recent files cleared".into();
            refresh(self.windows[index].hwnd);
        } else if let Some(path_str) = result
            .checked_sub(RECENT_FIRST)
            .and_then(|idx| self.settings.recent_files.get(idx as usize))
            .cloned()
        {
            self.open_paths(index, vec![PathBuf::from(path_str)]);
        }
    }
}
