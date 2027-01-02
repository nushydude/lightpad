//! Tasks that show a dialog or a menu. The app is only borrowed in between, never while one is up.

use super::*;

fn set_notice(app_access: &mut impl AppAccess, window_id: u64, text: &str) {
    app_access.access(|app| {
        if let Some(idx) = app.index_by_id(window_id) {
            app.windows[idx].set_notice(text);
        }
    });
}

pub(super) fn show_menu(
    window_id: u64,
    hwnd: HWND,
    mut point: POINT,
    mut menu: Popup,
    mut top_menu: Option<TopMenu>,
    app_access: &mut impl AppAccess,
) {
    let result = loop {
        let (result, next_top) = if let Some(active_top) = top_menu {
            let rects = app_access
                .access(|app| {
                    let idx = app.index_by_id(window_id)?;
                    app.windows[idx].chrome.top_menu_rects()
                })
                .flatten();
            let _hook =
                rects.map(|rects| TopMenuSwitchHook::install(hwnd, &menu, active_top, rects));
            let chosen = menu.show(hwnd, point);
            drop(_hook);
            (chosen, take_next_top_menu())
        } else {
            (menu.show(hwnd, point), None)
        };
        drop(menu);
        if result == 0 {
            if let Some(next_top) = next_top {
                let next_state = app_access
                    .access(|app| {
                        let index = app.index_by_id(window_id)?;
                        let next_menu = app.build_menu(index, MenuKind::Top(next_top))?;
                        let next_point = app.windows[index].chrome.menu_anchor(next_top);
                        app.windows[index].open_menu = Some(next_top);
                        app.windows[index].hover = Hit::Menu(next_top);
                        refresh(app.windows[index].hwnd);
                        unsafe { UpdateWindow(app.windows[index].hwnd) };
                        Some((next_menu, next_point))
                    })
                    .flatten();
                if let Some((next_menu, next_point)) = next_state {
                    menu = next_menu;
                    point = next_point;
                    top_menu = Some(next_top);
                    continue;
                }
            }
        }
        break result;
    };
    app_access.access(|app| {
        if let Some(index) = app.index_by_id(window_id) {
            app.windows[index].open_menu = None;
            if matches!(app.windows[index].hover, Hit::Menu(_)) {
                app.windows[index].hover = Hit::None;
            }
            refresh(app.windows[index].hwnd);
            if result != 0 {
                app.apply_menu_result(index, result);
            }
        }
    });
}

pub(super) fn save_flow(
    window_id: u64,
    tab_id: u64,
    save_as: bool,
    then: AfterSave,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let prep = app_access
        .access(|app| app.prepare_save(window_id, tab_id, save_as))
        .flatten();
    let is_clean = matches!(prep, Some(SavePrep::Clean));
    let target = match prep {
        Some(SavePrep::Ready { path }) => Some((path, None)),
        Some(SavePrep::Prompt { hwnd, initial }) => {
            ui.save_dialog(hwnd, &initial).map(|path| {
                // The dialog asked before overwriting, so its answer covers this state.
                let confirmed = Stamp::observed(&path);
                (path, Some(confirmed))
            })
        }
        Some(SavePrep::Clean) | None => None,
    };
    let target = target.filter(|_| {
        let info = app_access
            .access(|app| {
                let window = &app.windows[app.index_by_id(window_id)?];
                let tab = window.tab(tab_id)?;
                (!tab.is_read_only()).then(|| (window.hwnd, tab.label.clone(), tab.format))
            })
            .flatten();
        let Some((hwnd, label, format)) = info else {
            return true;
        };
        let cancelled = if format.mixed_eol() && !ui.confirm_mixed_eol(hwnd, &label, format.eol()) {
            "Save cancelled — line endings are mixed"
        } else if format.altered_on_load() && !ui.confirm_altered_text(hwnd, &label) {
            "Save cancelled — special characters would be replaced"
        } else {
            return true;
        };
        set_notice(app_access, window_id, cancelled);
        false
    });
    let Some((path, confirmed)) = target else {
        after_save(app_access, then, is_clean);
        return;
    };
    let save = PendingSave {
        window_id,
        tab_id,
        path,
        confirmed,
        then,
    };
    match app_access.access(|app| app.stage_save(&save)) {
        Some(Staging::Ready(staged)) => finish_save(save, staged, app_access, ui),
        Some(Staging::Later) => {}
        Some(Staging::Impossible) | None => after_save(app_access, save.then, false),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum CloseBatchAction {
    CloseNow { tab_id: u64, remaining: Vec<u64> },
    Prompt { tab_id: u64, remaining: Vec<u64> },
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClosePromptOutcome {
    SaveThenContinue,
    DiscardAndContinue,
    AbortBatch,
}

pub(super) fn next_close_batch_action(
    mut tab_ids: VecDeque<u64>,
    mut tab_dirty: impl FnMut(u64) -> Option<bool>,
) -> CloseBatchAction {
    while let Some(tab_id) = tab_ids.pop_front() {
        match tab_dirty(tab_id) {
            None => continue,
            Some(false) => {
                return CloseBatchAction::CloseNow {
                    tab_id,
                    remaining: tab_ids.into_iter().collect(),
                };
            }
            Some(true) => {
                return CloseBatchAction::Prompt {
                    tab_id,
                    remaining: tab_ids.into_iter().collect(),
                };
            }
        }
    }
    CloseBatchAction::Done
}

pub(super) fn classify_close_prompt(answer: i32) -> ClosePromptOutcome {
    match answer {
        IDYES => ClosePromptOutcome::SaveThenContinue,
        IDNO => ClosePromptOutcome::DiscardAndContinue,
        _ => ClosePromptOutcome::AbortBatch,
    }
}

pub(super) fn after_save_continue_close(saved: bool, remaining: Vec<u64>) -> Option<Vec<u64>> {
    saved.then_some(remaining).filter(|r| !r.is_empty())
}

impl App {
    /// Synchronously closes leading clean tabs in `tab_ids`, then queues at most one
    /// `ModalTask::CloseTabFlow` for the first dirty tab so Cancel aborts the rest cleanly.
    pub(super) fn queue_close_tabs(&mut self, win_idx: usize, tab_ids: Vec<u64>) {
        if let Some(window_id) = self.windows.get(win_idx).map(|w| w.id) {
            self.queue_close_tabs_by_id(window_id, tab_ids, false);
        }
    }

    fn queue_close_tabs_by_id(&mut self, window_id: u64, mut tab_ids: Vec<u64>, front: bool) {
        loop {
            let action = {
                let Some(win_idx) = self.index_by_id(window_id) else {
                    return;
                };
                let window = &self.windows[win_idx];
                next_close_batch_action(tab_ids.into(), |id| window.tab(id).map(Tab::dirty))
            };
            match action {
                CloseBatchAction::CloseNow { tab_id, remaining } => {
                    self.remove_tab_by_id(window_id, tab_id);
                    tab_ids = remaining;
                }
                CloseBatchAction::Prompt { tab_id, remaining } => {
                    let task = if remaining.is_empty() {
                        ModalTask::CloseTabFlow { window_id, tab_id }
                    } else {
                        ModalTask::CloseTabBatch {
                            window_id,
                            tab_id,
                            remaining,
                        }
                    };
                    if front {
                        self.deferred.push_front(task);
                    } else {
                        self.deferred.push_back(task);
                    }
                    return;
                }
                CloseBatchAction::Done => return,
            }
        }
    }
}

pub(super) fn close_tab_flow(
    window_id: u64,
    tab_id: u64,
    remaining: Vec<u64>,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let prompt = app_access
        .access(|app| {
            let win_idx = app.index_by_id(window_id)?;
            let Some(tab_idx) = app.windows[win_idx].tab_pos(tab_id) else {
                if !remaining.is_empty() {
                    app.queue_close_tabs_by_id(window_id, remaining.clone(), true);
                }
                return None;
            };
            if !app.windows[win_idx].tabs[tab_idx].dirty() {
                app.remove_tab_by_id(window_id, tab_id);
                if !remaining.is_empty() {
                    app.queue_close_tabs_by_id(window_id, remaining.clone(), true);
                }
                return None;
            }
            app.windows[win_idx].activate(tab_idx);
            Some((
                app.windows[win_idx].hwnd,
                app.windows[win_idx].tabs[tab_idx].label.clone(),
            ))
        })
        .flatten();
    let Some((hwnd, label)) = prompt else { return };
    match classify_close_prompt(ui.confirm_save(hwnd, &label)) {
        ClosePromptOutcome::SaveThenContinue => {
            app_access.access(|app| {
                let then = if remaining.is_empty() {
                    AfterSave::CloseTab { window_id, tab_id }
                } else {
                    AfterSave::CloseTabBatch {
                        window_id,
                        tab_id,
                        remaining,
                    }
                };
                app.deferred.push_front(ModalTask::SaveFlow {
                    window_id,
                    tab_id,
                    save_as: false,
                    then,
                });
            });
        }
        ClosePromptOutcome::DiscardAndContinue => {
            app_access.access(|app| {
                app.remove_tab_by_id(window_id, tab_id);
                if !remaining.is_empty() {
                    app.queue_close_tabs_by_id(window_id, remaining, true);
                }
            });
        }
        ClosePromptOutcome::AbortBatch => {}
    }
}

pub(super) fn close_window_flow(
    window_id: u64,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let next_dirty = app_access
        .access(|app| app.next_close_window_dirty(window_id))
        .flatten();
    let Some((hwnd, tab_id, label)) = next_dirty else {
        return;
    };
    match ui.confirm_save(hwnd, &label) {
        IDYES => {
            app_access.access(|app| {
                app.deferred.push_front(ModalTask::SaveFlow {
                    window_id,
                    tab_id,
                    save_as: false,
                    then: AfterSave::CloseWindow { window_id },
                });
            });
        }
        IDNO => {
            app_access.access(|app| {
                app.record_close_window_discard(window_id, tab_id);
            });
        }
        _ => {
            app_access.access(|app| {
                app.close_attempt = None;
            });
        }
    }
}

fn prompt_recovery_choice(
    window_id: u64,
    reason: &str,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) -> Option<(u64, Option<RecoveryCloseChoice>)> {
    let (target_id, hwnd, dark) = app_access
        .access(|app| {
            let idx = app
                .index_by_id(window_id)
                .or_else(|| (!app.windows.is_empty()).then_some(0))?;
            let w = &app.windows[idx];
            Some((w.id, w.hwnd, w.dark))
        })
        .flatten()?;
    Some((target_id, ui.recovery_close_choice(hwnd, reason, dark)))
}

fn confirm_tab_action(
    window_id: u64,
    tab_id: u64,
    only_when_dirty: bool,
    cancel_notice: &str,
    app_access: &mut impl AppAccess,
    prompt: impl FnOnce(HWND, &str) -> bool,
    on_confirm: impl Fn(&mut App),
) {
    let target = app_access
        .access(|app| {
            let win_idx = app.index_by_id(window_id)?;
            let tab = app.windows[win_idx].tab(tab_id)?;
            if only_when_dirty && !tab.dirty() {
                on_confirm(app);
                return None;
            }
            Some((app.windows[win_idx].hwnd, tab.label.clone()))
        })
        .flatten();
    let Some((hwnd, label)) = target else {
        return;
    };
    if prompt(hwnd, &label) {
        app_access.access(on_confirm);
    } else {
        set_notice(app_access, window_id, cancel_notice);
    }
}

pub(super) fn close_recovery_failed(
    window_id: u64,
    reason: String,
    for_exit: bool,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let Some((target_id, choice)) = prompt_recovery_choice(window_id, &reason, app_access, ui)
    else {
        return;
    };
    app_access.access(|app| {
        app.handle_close_recovery_choice(target_id, for_exit, choice);
    });
}

pub(super) fn confirm_conflict_reload(
    window_id: u64,
    tab_id: u64,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    confirm_tab_action(
        window_id,
        tab_id,
        true,
        "Reload cancelled — keeping draft",
        app_access,
        |hwnd, label| ui.confirm_conflict_reload(hwnd, label),
        |app| app.schedule_conflict_reload(window_id, tab_id),
    );
}

pub(super) fn confirm_reopen_encoding(
    window_id: u64,
    tab_id: u64,
    encoding: Encoding,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    confirm_tab_action(
        window_id,
        tab_id,
        true,
        "Reopen cancelled — keeping current buffer",
        app_access,
        |hwnd, label| ui.confirm_reopen_encoding(hwnd, label, encoding),
        |app| app.schedule_reopen_with_encoding(window_id, tab_id, encoding),
    );
}

pub(super) fn confirm_lossy_encoding(
    window_id: u64,
    tab_id: u64,
    encoding: Encoding,
    lossy_count: usize,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    confirm_tab_action(
        window_id,
        tab_id,
        false,
        "Encoding unchanged",
        app_access,
        |hwnd, label| ui.confirm_lossy_encoding(hwnd, label, encoding, lossy_count),
        |app| app.apply_tab_encoding(window_id, tab_id, encoding),
    );
}

pub(super) fn show_picker(
    window_id: u64,
    kind: PickerKind,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let prep = app_access
        .access(|app| {
            let index = app.index_by_id(window_id)?;
            let hwnd = app.windows[index].hwnd;
            let dark = app.windows[index].dark;
            match kind {
                PickerKind::Commands => {
                    let (items, actions) = app.command_palette_entries(index);
                    Some((
                        hwnd,
                        dark,
                        "Command Palette",
                        items,
                        PickerPayload::Commands(actions),
                    ))
                }
                PickerKind::Tabs => {
                    let (items, targets) = app.tab_picker_entries(index);
                    Some((
                        hwnd,
                        dark,
                        "Switch Tab",
                        items,
                        PickerPayload::Tabs(targets),
                    ))
                }
                PickerKind::Outline => {
                    let (tab_id, items, offsets) = app.outline_picker_entries(index);
                    if items.is_empty() {
                        app.windows[index].notice =
                            "No outline symbols found (supported for Markdown, JSON, Rust, JS/TS, Python, TOML, YAML, CSS, and SQL)".into();
                        refresh(hwnd);
                        None
                    } else {
                        Some((
                            hwnd,
                            dark,
                            "Document Outline",
                            items,
                            PickerPayload::Outline(tab_id, offsets),
                        ))
                    }
                }
                PickerKind::CompareTab | PickerKind::SplitTab => {
                    let is_compare = matches!(kind, PickerKind::CompareTab);
                    let (items, ids) = app.other_tab_picker_entries(index);
                    if items.is_empty() {
                        app.windows[index].notice = "Open another tab first".into();
                        refresh(hwnd);
                        None
                    } else {
                        let title = if is_compare {
                            "Compare Active Tab With…"
                        } else {
                            "Split Right Pane With Tab…"
                        };
                        let payload = if is_compare {
                            PickerPayload::CompareTab(ids)
                        } else {
                            PickerPayload::SplitTab(ids)
                        };
                        Some((hwnd, dark, title, items, payload))
                    }
                }
            }
        })
        .flatten();
    let Some((hwnd, dark, title, items, payload)) = prep else {
        return;
    };
    if let Some(chosen_id) = ui.show_picker(hwnd, title, &items, dark) {
        app_access.access(|app| {
            let Some(index) = app.index_by_id(window_id) else {
                return;
            };
            match payload {
                PickerPayload::Commands(actions) => {
                    if let Some(&act) = actions.get(chosen_id) {
                        app.action(index, act);
                    }
                }
                PickerPayload::Tabs(targets) => {
                    if let Some(&(target_win_id, target_tab_id)) = targets.get(chosen_id) {
                        app.record_nav_jump(index);
                        if let Some(w_idx) = app.index_by_id(target_win_id) {
                            if let Some(t_idx) = app.windows[w_idx].tab_pos(target_tab_id) {
                                let target_hwnd = app.windows[w_idx].hwnd;
                                app.windows[w_idx].activate(t_idx);
                                unsafe { SetForegroundWindow(target_hwnd) };
                            }
                        }
                    }
                }
                PickerPayload::Outline(tab_id, offsets) => {
                    if app.windows[index].selected().map(|t| t.id) == Some(tab_id) {
                        if let Some(&u16_off) = offsets.get(chosen_id) {
                            app.record_nav_jump(index);
                            let edit = app.windows[index].active_edit();
                            let clamped = u16_off.clamp(0, editor::length(edit));
                            editor::select(edit, clamped, clamped, true);
                            unsafe { SetFocus(edit) };
                        }
                    }
                }
                PickerPayload::CompareTab(ids) => {
                    if let Some(&right_id) = ids.get(chosen_id) {
                        app.start_compare_with_tab(index, right_id);
                    }
                }
                PickerPayload::SplitTab(ids) => {
                    if let Some(&right_id) = ids.get(chosen_id) {
                        app.windows[index].set_split(SplitMode::TwoTabs {
                            right_tab_id: right_id,
                        });
                    }
                }
            }
        });
    }
}

pub(super) fn confirm_update(
    window_id: u64,
    hwnd: HWND,
    info: UpdateInfo,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    enum Prep {
        Proceed(bool),
        Relaunch(PathBuf),
    }
    let Some(prep) = app_access
        .access(|app| {
            if app.installing_update {
                return None;
            }
            if let Some(exe) = app.pending_relaunch_exe.clone() {
                return Some(Prep::Relaunch(exe));
            }
            app.index_by_id(window_id)
                .map(|i| Prep::Proceed(app.windows[i].dark))
        })
        .flatten()
    else {
        return;
    };
    match prep {
        Prep::Relaunch(exe) => {
            app_access.access(|app| {
                app.begin_update_restart(window_id, exe);
            });
        }
        Prep::Proceed(dark) => {
            if cfg!(test) {
                if ui.confirm_update(hwnd, &info, dark) {
                    app_access.access(|app| {
                        app.start_update_install(window_id, info);
                    });
                }
            } else {
                app_access.access(|app| {
                    app.start_changelog_enrichment(window_id, info);
                });
            }
        }
    }
}

pub(super) fn show_update_dialog(
    window_id: u64,
    hwnd: HWND,
    info: UpdateInfo,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    enum Prep {
        Proceed(bool),
        Relaunch(PathBuf),
    }
    let Some(prep) = app_access
        .access(|app| {
            if app.installing_update {
                return None;
            }
            if let Some(exe) = app.pending_relaunch_exe.clone() {
                return Some(Prep::Relaunch(exe));
            }
            app.index_by_id(window_id)
                .map(|i| Prep::Proceed(app.windows[i].dark))
        })
        .flatten()
    else {
        return;
    };
    match prep {
        Prep::Relaunch(exe) => {
            app_access.access(|app| {
                app.begin_update_restart(window_id, exe);
            });
        }
        Prep::Proceed(dark) => {
            if ui.confirm_update(hwnd, &info, dark) {
                app_access.access(|app| {
                    app.start_update_install(window_id, info);
                });
            }
        }
    }
}

pub(super) fn restart_after_saves(
    window_id: u64,
    exe: PathBuf,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let next_dirty = app_access
        .access(|app| app.next_update_restart_dirty(&exe))
        .flatten();
    let Some((dirty_win_id, hwnd, tab_id, label)) = next_dirty else {
        return;
    };
    match ui.confirm_save(hwnd, &label) {
        IDYES => {
            app_access.access(|app| {
                app.deferred.push_front(ModalTask::SaveFlow {
                    window_id: dirty_win_id,
                    tab_id,
                    save_as: false,
                    then: AfterSave::RestartUpdate { window_id, exe },
                });
            });
        }
        IDNO => {
            app_access.access(|app| {
                app.update_discarded_tabs.insert(tab_id);
                app.deferred
                    .push_front(ModalTask::RestartAfterSaves { window_id, exe });
            });
        }
        _ => {
            app_access.access(|app| {
                app.update_discarded_tabs.clear();
                if app.pending_relaunch_exe.is_some() {
                    if let Some(idx) = app.index_by_id(window_id) {
                        app.windows[idx].set_notice("Update installed — click Update to restart");
                    }
                }
            });
        }
    }
}

pub(super) fn update_recovery_failed(
    window_id: u64,
    exe: PathBuf,
    reason: String,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let Some((target_id, choice)) = prompt_recovery_choice(window_id, &reason, app_access, ui)
    else {
        return;
    };
    app_access.access(|app| {
        app.handle_update_recovery_choice(target_id, exe, choice);
    });
}

/// Writes the staged text, after asking if the encoding would lose characters.
pub(super) fn finish_save(
    save: PendingSave,
    mut staged: StagedSave,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let (window_id, tab_id) = (save.window_id, save.tab_id);
    let lossy_info = app_access
        .access(|app| {
            app.refresh_staged(window_id, tab_id, &mut staged);
            app.check_save_encoding(window_id, tab_id, &staged)
        })
        .flatten();
    let policy = match lossy_info {
        Some((hwnd, label, encoding, lossy_count)) => {
            match ui.confirm_lossy_save(hwnd, &label, encoding, lossy_count) {
                LossySaveChoice::SaveAsUtf8 => Some(SaveEncodingPolicy::SwitchToUtf8),
                LossySaveChoice::SaveLossy => Some(SaveEncodingPolicy::AllowLossy),
                LossySaveChoice::Cancel => {
                    set_notice(
                        app_access,
                        window_id,
                        "Save cancelled — encoding would lose characters",
                    );
                    None
                }
            }
        }
        None => Some(SaveEncodingPolicy::Strict),
    };
    let saved = policy.is_some_and(|policy| {
        app_access
            .access(|app| {
                app.commit_save_with_policy(
                    window_id,
                    tab_id,
                    save.path,
                    save.confirmed,
                    staged,
                    policy,
                )
            })
            .is_some_and(|outcome| outcome.clean)
    });
    after_save(app_access, save.then, saved);
}

/// Goes on with what a save was for, or gives it up.
pub(super) fn after_save(app_access: &mut impl AppAccess, then: AfterSave, saved: bool) {
    app_access.access(|app| match then {
        AfterSave::None => {}
        AfterSave::CloseTab { window_id, tab_id } if saved => {
            app.remove_tab_by_id(window_id, tab_id);
        }
        AfterSave::CloseTabBatch {
            window_id,
            tab_id,
            remaining,
        } if saved => {
            app.remove_tab_by_id(window_id, tab_id);
            if let Some(rest) = after_save_continue_close(saved, remaining) {
                app.queue_close_tabs_by_id(window_id, rest, true);
            }
        }
        AfterSave::CloseWindow { window_id } if saved => {
            app.deferred
                .push_front(ModalTask::CloseWindowFlow { window_id });
        }
        AfterSave::CloseWindow { .. } => app.close_attempt = None,
        AfterSave::CloseRecoveryRetry {
            window_id,
            for_exit,
        } if saved => app.finish_recovery_close_save(window_id, for_exit),
        AfterSave::RestartUpdate { window_id, exe } if saved => {
            app.deferred
                .push_front(ModalTask::RestartAfterSaves { window_id, exe });
        }
        AfterSave::RestartUpdate { window_id, .. } => {
            app.update_discarded_tabs.clear();
            if app.pending_relaunch_exe.is_some() {
                if let Some(idx) = app.index_by_id(window_id) {
                    app.windows[idx].set_notice("Update installed — click Update to restart");
                }
            }
        }
        AfterSave::RestartUpdateRecoveryRetry { window_id, exe } if saved => {
            app.begin_update_restart(window_id, exe);
        }
        AfterSave::CloseTab { .. }
        | AfterSave::CloseTabBatch { .. }
        | AfterSave::CloseRecoveryRetry { .. }
        | AfterSave::RestartUpdateRecoveryRetry { .. } => {}
    });
}

pub(super) enum ModalTask {
    Alert {
        hwnd: HWND,
        text: String,
    },
    Info {
        hwnd: HWND,
        title: String,
        text: String,
    },
    OpenDialog {
        window_id: u64,
        hwnd: HWND,
    },
    SaveFlow {
        window_id: u64,
        tab_id: u64,
        save_as: bool,
        then: AfterSave,
    },
    /// The rest of a save once its text is formatted.
    FinishSave {
        save: PendingSave,
        staged: StagedSave,
    },
    CloseTabFlow {
        window_id: u64,
        tab_id: u64,
    },
    CloseTabBatch {
        window_id: u64,
        tab_id: u64,
        remaining: Vec<u64>,
    },
    CloseWindowFlow {
        window_id: u64,
    },
    CloseRecoveryFailed {
        window_id: u64,
        reason: String,
        for_exit: bool,
    },
    ConfirmConflictReload {
        window_id: u64,
        tab_id: u64,
    },
    ConfirmReopenEncoding {
        window_id: u64,
        tab_id: u64,
        encoding: Encoding,
    },
    ConfirmLossyEncoding {
        window_id: u64,
        tab_id: u64,
        encoding: Encoding,
        lossy_count: usize,
    },
    ShowPicker {
        window_id: u64,
        kind: PickerKind,
    },
    ShowPreferences {
        window_id: u64,
    },
    ShowMenu {
        window_id: u64,
        hwnd: HWND,
        point: POINT,
        menu: Popup,
        top_menu: Option<TopMenu>,
    },
    ConfirmUpdate {
        window_id: u64,
        hwnd: HWND,
        info: UpdateInfo,
    },
    ShowUpdateDialog {
        window_id: u64,
        hwnd: HWND,
        info: UpdateInfo,
    },
    RestartAfterSaves {
        window_id: u64,
        exe: PathBuf,
    },
    UpdateRecoveryFailed {
        window_id: u64,
        exe: PathBuf,
        reason: String,
    },
    FindInFolder {
        window_id: u64,
        hwnd: HWND,
        initial: Option<PathBuf>,
    },
}

#[derive(Clone)]
pub(super) enum AfterSave {
    None,
    CloseTab {
        window_id: u64,
        tab_id: u64,
    },
    CloseTabBatch {
        window_id: u64,
        tab_id: u64,
        remaining: Vec<u64>,
    },
    CloseWindow {
        window_id: u64,
    },
    CloseRecoveryRetry {
        window_id: u64,
        for_exit: bool,
    },
    RestartUpdate {
        window_id: u64,
        exe: PathBuf,
    },
    RestartUpdateRecoveryRetry {
        window_id: u64,
        exe: PathBuf,
    },
}

pub(super) fn drain_deferred() {
    while let Some(task) = with_app(|app| app.deferred.pop_front()).flatten() {
        run_modal_task(task);
        with_app(App::finish_jobs);
        if with_app(|app| app.windows.is_empty()).unwrap_or(true) {
            break;
        }
    }
}

pub(super) trait AppAccess {
    fn access<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> Option<R>;
}

pub(super) struct TlsAppAccess;

impl AppAccess for TlsAppAccess {
    fn access<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> Option<R> {
        with_app(f)
    }
}

#[cfg(test)]
pub(super) struct DirectAppAccess<'a>(&'a mut App);

#[cfg(test)]
impl AppAccess for DirectAppAccess<'_> {
    fn access<R>(&mut self, f: impl FnOnce(&mut App) -> R) -> Option<R> {
        Some(f(self.0))
    }
}

pub(super) fn run_modal_task(task: ModalTask) {
    let mut access = TlsAppAccess;
    let mut ui = Win32ModalUi;
    execute_modal_task(task, &mut access, &mut ui);
}

pub(super) fn execute_modal_task(
    task: ModalTask,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    match task {
        ModalTask::Alert { hwnd, text } => ui.alert(hwnd, &text),
        ModalTask::Info { hwnd, title, text } => ui.info(hwnd, &title, &text),
        ModalTask::OpenDialog { window_id, hwnd } => {
            if !app_access
                .access(|app| app.index_by_id(window_id).is_some())
                .unwrap_or(false)
            {
                return;
            }
            let paths = ui.open_dialog(hwnd);
            app_access.access(|app| {
                if let Some(index) = app.index_by_id(window_id) {
                    app.open_paths(index, paths);
                }
            });
        }
        ModalTask::FindInFolder {
            window_id,
            hwnd,
            initial,
        } => {
            if !app_access
                .access(|app| app.index_by_id(window_id).is_some())
                .unwrap_or(false)
            {
                return;
            }
            let Some(folder) = search_results::pick_folder_dialog(hwnd, initial.as_deref()) else {
                return;
            };
            app_access.access(|app| {
                if let Some(index) = app.index_by_id(window_id) {
                    app.find_in_folder(index, folder);
                }
            });
        }
        ModalTask::ShowMenu {
            window_id,
            hwnd,
            point,
            menu,
            top_menu,
        } => show_menu(window_id, hwnd, point, menu, top_menu, app_access),
        ModalTask::SaveFlow {
            window_id,
            tab_id,
            save_as,
            then,
        } => save_flow(window_id, tab_id, save_as, then, app_access, ui),
        ModalTask::FinishSave { save, staged } => finish_save(save, staged, app_access, ui),
        ModalTask::CloseTabFlow { window_id, tab_id } => {
            close_tab_flow(window_id, tab_id, Vec::new(), app_access, ui)
        }
        ModalTask::CloseTabBatch {
            window_id,
            tab_id,
            remaining,
        } => close_tab_flow(window_id, tab_id, remaining, app_access, ui),
        ModalTask::CloseWindowFlow { window_id } => close_window_flow(window_id, app_access, ui),
        ModalTask::CloseRecoveryFailed {
            window_id,
            reason,
            for_exit,
        } => close_recovery_failed(window_id, reason, for_exit, app_access, ui),
        ModalTask::ConfirmConflictReload { window_id, tab_id } => {
            confirm_conflict_reload(window_id, tab_id, app_access, ui)
        }
        ModalTask::ConfirmReopenEncoding {
            window_id,
            tab_id,
            encoding,
        } => confirm_reopen_encoding(window_id, tab_id, encoding, app_access, ui),
        ModalTask::ConfirmLossyEncoding {
            window_id,
            tab_id,
            encoding,
            lossy_count,
        } => confirm_lossy_encoding(window_id, tab_id, encoding, lossy_count, app_access, ui),
        ModalTask::ShowPicker { window_id, kind } => show_picker(window_id, kind, app_access, ui),
        ModalTask::ShowPreferences { window_id } => {
            let prep = app_access
                .access(|app| {
                    let idx = app.index_by_id(window_id)?;
                    let win = &app.windows[idx];
                    let draft = dialogs_custom::PreferencesDraft::from_settings(&app.settings);
                    Some((win.hwnd, draft, crate::settings::is_portable(), win.dark))
                })
                .flatten();
            if let Some((hwnd, initial, portable, dark)) = prep {
                if let Some(updated) =
                    dialogs_custom::show_preferences_dialog(hwnd, &initial, portable, dark)
                {
                    app_access.access(|app| app.apply_preferences(window_id, updated));
                }
            }
        }
        ModalTask::ConfirmUpdate {
            window_id,
            hwnd,
            info,
        } => confirm_update(window_id, hwnd, info, app_access, ui),
        ModalTask::ShowUpdateDialog {
            window_id,
            hwnd,
            info,
        } => show_update_dialog(window_id, hwnd, info, app_access, ui),
        ModalTask::RestartAfterSaves { window_id, exe } => {
            restart_after_saves(window_id, exe, app_access, ui)
        }
        ModalTask::UpdateRecoveryFailed {
            window_id,
            exe,
            reason,
        } => update_recovery_failed(window_id, exe, reason, app_access, ui),
    }
}

#[cfg(test)]
impl App {
    pub(super) fn drain_deferred_for_test(&mut self) {
        let mut hooks = std::mem::take(&mut self.test_hooks);
        while let Some(task) = self.deferred.pop_front() {
            let mut ui = TestModalUi { hooks: &mut hooks };
            let mut access = DirectAppAccess(self);
            execute_modal_task(task, &mut access, &mut ui);
            self.finish_jobs();
            if self.windows.is_empty() {
                break;
            }
        }
        let trailing = std::mem::take(&mut self.test_hooks);
        hooks.alerts.extend(trailing.alerts);
        self.test_hooks = hooks;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_batch_helpers_abort_remaining_on_cancel_or_failed_save() {
        assert_eq!(
            classify_close_prompt(IDYES),
            ClosePromptOutcome::SaveThenContinue
        );
        assert_eq!(
            classify_close_prompt(IDNO),
            ClosePromptOutcome::DiscardAndContinue
        );
        assert_eq!(
            classify_close_prompt(IDCANCEL),
            ClosePromptOutcome::AbortBatch
        );
        assert_eq!(classify_close_prompt(0), ClosePromptOutcome::AbortBatch);

        assert_eq!(after_save_continue_close(false, vec![2, 3]), None);
        assert_eq!(after_save_continue_close(true, vec![]), None);
        assert_eq!(
            after_save_continue_close(true, vec![2, 3]),
            Some(vec![2, 3])
        );

        let action = next_close_batch_action(VecDeque::from([99, 10, 20]), |id| match id {
            10 => Some(false),
            20 => Some(true),
            _ => None,
        });
        assert_eq!(
            action,
            CloseBatchAction::CloseNow {
                tab_id: 10,
                remaining: vec![20],
            }
        );

        let prompt = next_close_batch_action(VecDeque::from([20, 30]), |id| match id {
            20 => Some(true),
            30 => Some(false),
            _ => None,
        });
        assert_eq!(
            prompt,
            CloseBatchAction::Prompt {
                tab_id: 20,
                remaining: vec![30],
            }
        );

        let done = next_close_batch_action(VecDeque::from([99]), |_| None);
        assert_eq!(done, CloseBatchAction::Done);
    }
}
