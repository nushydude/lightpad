//! Tasks that show a dialog or a menu. The app is only borrowed in between, never while one is up.

use super::*;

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
            let _hook = rects.map(|rects| MenuHoverHook::install(hwnd, &menu, active_top, rects));
            let chosen = menu.show(hwnd, point);
            drop(_hook);
            (chosen, take_hovered_next_menu())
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
                let tab = window.tabs.iter().find(|t| t.id == tab_id)?;
                (!tab.viewing()).then(|| (window.hwnd, tab.label.clone(), tab.format))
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
        app_access.access(|app| {
            if let Some(idx) = app.index_by_id(window_id) {
                app.windows[idx].notice = cancelled.into();
                refresh(app.windows[idx].hwnd);
            }
        });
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

pub(super) fn close_tab_flow(
    window_id: u64,
    tab_id: u64,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let prompt = app_access
        .access(|app| {
            let win_idx = app.index_by_id(window_id)?;
            let tab_idx = app.windows[win_idx]
                .tabs
                .iter()
                .position(|t| t.id == tab_id)?;
            if !app.windows[win_idx].tabs[tab_idx].dirty() {
                app.remove_tab_by_id(window_id, tab_id);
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
    match ui.confirm_save(hwnd, &label) {
        IDYES => {
            app_access.access(|app| {
                app.deferred.push_front(ModalTask::SaveFlow {
                    window_id,
                    tab_id,
                    save_as: false,
                    then: AfterSave::CloseTab { window_id, tab_id },
                });
            });
        }
        IDNO => {
            app_access.access(|app| app.remove_tab_by_id(window_id, tab_id));
        }
        _ => {}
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

pub(super) fn close_recovery_failed(
    window_id: u64,
    reason: String,
    for_exit: bool,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let info = app_access
        .access(|app| {
            let idx = app
                .index_by_id(window_id)
                .or_else(|| (!app.windows.is_empty()).then_some(0))?;
            let w = &app.windows[idx];
            Some((w.id, w.hwnd, w.dark))
        })
        .flatten();
    let Some((target_id, hwnd, dark)) = info else {
        return;
    };
    let choice = ui.recovery_close_choice(hwnd, &reason, dark);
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
    let prompt = app_access
        .access(|app| {
            let win_idx = app.index_by_id(window_id)?;
            let tab = app.windows[win_idx].tabs.iter().find(|t| t.id == tab_id)?;
            if !tab.dirty() {
                app.schedule_conflict_reload(window_id, tab_id);
                return None;
            }
            Some((app.windows[win_idx].hwnd, tab.label.clone()))
        })
        .flatten();
    let Some((hwnd, label)) = prompt else { return };
    if ui.confirm_conflict_reload(hwnd, &label) {
        app_access.access(|app| {
            app.schedule_conflict_reload(window_id, tab_id);
        });
    } else {
        app_access.access(|app| {
            if let Some(win_idx) = app.index_by_id(window_id) {
                app.windows[win_idx].notice = "Reload cancelled — keeping draft".into();
                refresh(app.windows[win_idx].hwnd);
            }
        });
    }
}

pub(super) fn confirm_reopen_encoding(
    window_id: u64,
    tab_id: u64,
    encoding: Encoding,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let prompt = app_access
        .access(|app| {
            let win_idx = app.index_by_id(window_id)?;
            let tab = app.windows[win_idx].tabs.iter().find(|t| t.id == tab_id)?;
            if !tab.dirty() {
                app.schedule_reopen_with_encoding(window_id, tab_id, encoding);
                return None;
            }
            Some((app.windows[win_idx].hwnd, tab.label.clone()))
        })
        .flatten();
    let Some((hwnd, label)) = prompt else { return };
    if ui.confirm_reopen_encoding(hwnd, &label, encoding) {
        app_access.access(|app| {
            app.schedule_reopen_with_encoding(window_id, tab_id, encoding);
        });
    } else {
        app_access.access(|app| {
            if let Some(win_idx) = app.index_by_id(window_id) {
                app.windows[win_idx].notice = "Reopen cancelled — keeping current buffer".into();
                refresh(app.windows[win_idx].hwnd);
            }
        });
    }
}

pub(super) fn confirm_lossy_encoding(
    window_id: u64,
    tab_id: u64,
    encoding: Encoding,
    lossy_count: usize,
    app_access: &mut impl AppAccess,
    ui: &mut impl ModalUi,
) {
    let prompt = app_access
        .access(|app| {
            let win_idx = app.index_by_id(window_id)?;
            let tab = app.windows[win_idx].tabs.iter().find(|t| t.id == tab_id)?;
            Some((app.windows[win_idx].hwnd, tab.label.clone()))
        })
        .flatten();
    let Some((hwnd, label)) = prompt else { return };
    if ui.confirm_lossy_encoding(hwnd, &label, encoding, lossy_count) {
        app_access.access(|app| {
            app.apply_tab_encoding(window_id, tab_id, encoding);
        });
    } else {
        app_access.access(|app| {
            if let Some(win_idx) = app.index_by_id(window_id) {
                app.windows[win_idx].notice = "Encoding unchanged".into();
                refresh(app.windows[win_idx].hwnd);
            }
        });
    }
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
                    let (items, offsets) = app.outline_picker_entries(index);
                    if items.is_empty() {
                        app.windows[index].notice =
                            "No outline symbols found (supported for Markdown and JSON)".into();
                        refresh(hwnd);
                        None
                    } else {
                        Some((
                            hwnd,
                            dark,
                            "Document Outline",
                            items,
                            PickerPayload::Outline(offsets),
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
                            if let Some(t_idx) = app.windows[w_idx]
                                .tabs
                                .iter()
                                .position(|t| t.id == target_tab_id)
                            {
                                let target_hwnd = app.windows[w_idx].hwnd;
                                app.windows[w_idx].activate(t_idx);
                                unsafe { SetForegroundWindow(target_hwnd) };
                            }
                        }
                    }
                }
                PickerPayload::Outline(offsets) => {
                    if let Some(&u16_off) = offsets.get(chosen_id) {
                        app.record_nav_jump(index);
                        let edit = app.windows[index].active_edit();
                        let clamped = u16_off.clamp(0, editor::length(edit));
                        editor::select(edit, clamped, clamped, true);
                        unsafe { SetFocus(edit) };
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
    let dark = app_access
        .access(|app| {
            app.index_by_id(window_id)
                .is_some_and(|i| app.windows[i].dark)
        })
        .unwrap_or(false);
    if ui.confirm_update(hwnd, &info, dark) {
        app_access.access(|app| {
            app.start_update_install(window_id, info);
        });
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
    let info = app_access
        .access(|app| {
            let idx = app
                .index_by_id(window_id)
                .or_else(|| (!app.windows.is_empty()).then_some(0))?;
            let w = &app.windows[idx];
            Some((w.id, w.hwnd, w.dark))
        })
        .flatten();
    let Some((target_id, hwnd, dark)) = info else {
        return;
    };
    let choice = ui.recovery_close_choice(hwnd, &reason, dark);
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
                    app_access.access(|app| {
                        if let Some(idx) = app.index_by_id(window_id) {
                            app.windows[idx].notice =
                                "Save cancelled — encoding would lose characters".into();
                            refresh(app.windows[idx].hwnd);
                        }
                    });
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
        AfterSave::RestartUpdate { .. } => app.update_discarded_tabs.clear(),
        AfterSave::RestartUpdateRecoveryRetry { window_id, exe } if saved => {
            app.begin_update_restart(window_id, exe);
        }
        AfterSave::CloseTab { .. }
        | AfterSave::CloseRecoveryRetry { .. }
        | AfterSave::RestartUpdateRecoveryRetry { .. } => {}
    });
}
