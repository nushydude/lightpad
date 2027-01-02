//! Background document validation worker, diagnostics navigation, formatting, and syntax highlighting.

use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum ValidationState {
    #[default]
    Idle,
    Valid,
    Error(Diagnostic),
}

/// Converts a tab's `ValidationState` into inline editor diagnostic underlines & tooltip spans.
pub(super) fn diagnostic_spans_from_state(state: &ValidationState) -> Vec<editor::DiagnosticSpan> {
    match state {
        ValidationState::Error(diag) => vec![editor::DiagnosticSpan {
            line: diag.line,
            column: diag.column,
            message: diag.detail(),
        }],
        ValidationState::Idle | ValidationState::Valid => Vec::new(),
    }
}

/// Converts a tab's `ValidationState` into normalized scrollbar/rail error tick marks.
pub(super) fn diagnostic_ticks_from_state(
    state: &ValidationState,
    total_lines: usize,
) -> Vec<(f32, Option<usize>)> {
    match state {
        ValidationState::Error(diag) => {
            let line = diag.line.unwrap_or(1).max(1);
            let denom = total_lines.max(1) as f32;
            let pos = (line.saturating_sub(1) as f32 / denom).clamp(0.0, 1.0);
            vec![(pos, Some(line))]
        }
        ValidationState::Idle | ValidationState::Valid => Vec::new(),
    }
}

impl Window {
    /// Syncs inline diagnostic underlines and right-edge diagnostic/diff tick marks for the active pane.
    /// Returns `true` if the right-edge overview rail visibility changed (requiring relayout).
    pub(super) fn sync_diagnostic_and_diff_overlays(&self) -> bool {
        let Some(tab) = self.selected() else {
            let c1 = self.chrome.set_diagnostic_ticks(self.hwnd, Vec::new());
            let c2 = self.chrome.set_diff_ticks(self.hwnd, Vec::new());
            return c1 || c2;
        };
        let edit = self.active_edit();
        if tab.is_read_only() || edit.is_null() {
            if !edit.is_null() {
                editor::set_diagnostic_spans(edit, Vec::new());
            }
            let c1 = self.chrome.set_diagnostic_ticks(self.hwnd, Vec::new());
            let c2 = self
                .chrome
                .set_diff_ticks(self.hwnd, editor::diff_tick_positions(edit, 200));
            return c1 || c2;
        }
        let spans = diagnostic_spans_from_state(&tab.validation);
        let total_lines = editor::line_count(edit).max(1) as usize;
        let diag_ticks = diagnostic_ticks_from_state(&tab.validation, total_lines);
        let diff_ticks = editor::diff_tick_positions(edit, 200);
        editor::set_diagnostic_spans(edit, spans);
        let c1 = self.chrome.set_diagnostic_ticks(self.hwnd, diag_ticks);
        let c2 = self.chrome.set_diff_ticks(self.hwnd, diff_ticks);
        c1 || c2
    }
}

pub(super) struct ValidationRequest {
    pub(super) tab_id: u64,
    pub(super) seq: u64,
    pub(super) language: Language,
    pub(super) extension: Option<String>,
    pub(super) text: String,
    pub(super) should_validate: bool,
    pub(super) should_highlight: bool,
    pub(super) dark: bool,
    pub(super) explicit: bool,
    pub(super) cancel: Arc<AtomicBool>,
}

pub(super) struct ValidationWorkerState {
    pub(super) latest: Mutex<Option<ValidationRequest>>,
    pub(super) wake: Condvar,
    pub(super) shutdown: AtomicBool,
}

pub(super) struct ValidationWorker {
    pub(super) state: Arc<ValidationWorkerState>,
    pub(super) active_cancel: Option<Arc<AtomicBool>>,
    pub(super) handle: Option<thread::JoinHandle<()>>,
}

impl ValidationWorker {
    pub(super) fn new() -> Self {
        Self {
            state: Arc::new(ValidationWorkerState {
                latest: Mutex::new(None),
                wake: Condvar::new(),
                shutdown: AtomicBool::new(false),
            }),
            active_cancel: None,
            handle: None,
        }
    }

    pub(super) fn cancel_current(&mut self) {
        if let Some(flag) = self.active_cancel.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn submit(&mut self, req: ValidationRequest, worker: Worker) {
        self.cancel_current();
        self.active_cancel = Some(Arc::clone(&req.cancel));
        if self.handle.is_none() {
            let state = Arc::clone(&self.state);
            let spawned = thread::Builder::new()
                .name("lightpad-validate".into())
                .stack_size(format::PARSER_STACK_BYTES)
                .spawn(move || {
                    let arenas = format::ParserArenas::new();
                    loop {
                        let req = {
                            let mut guard = state
                                .latest
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            loop {
                                if state.shutdown.load(Ordering::Acquire) {
                                    return;
                                }
                                if let Some(req) = guard.take() {
                                    break req;
                                }
                                guard = state
                                    .wake
                                    .wait(guard)
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                            }
                        };
                        if req.cancel.load(Ordering::Relaxed) {
                            continue;
                        }
                        let result = if req.should_validate && !req.cancel.load(Ordering::Relaxed) {
                            Some(format::validate_document_on_stack(
                                req.language,
                                req.extension.as_deref(),
                                &req.text,
                                &arenas,
                            ))
                        } else {
                            None
                        };
                        if req.cancel.load(Ordering::Relaxed) {
                            continue;
                        }
                        let spans = if req.should_highlight {
                            highlight::tokenize(req.language, &req.text, req.dark)
                        } else {
                            Vec::new()
                        };
                        if req.cancel.load(Ordering::Relaxed) {
                            continue;
                        }
                        worker.send(Job::Validated {
                            tab: req.tab_id,
                            seq: req.seq,
                            language: req.language,
                            dark: req.dark,
                            result,
                            spans,
                            explicit: req.explicit,
                        });
                    }
                });
            match spawned {
                Ok(handle) => self.handle = Some(handle),
                Err(_) => return,
            }
        }
        let mut guard = self
            .state
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(req);
        drop(guard);
        self.state.wake.notify_one();
    }
}

impl Drop for ValidationWorker {
    fn drop(&mut self) {
        self.cancel_current();
        {
            let mut guard = self
                .state
                .latest
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = None;
            self.state.shutdown.store(true, Ordering::Release);
        }
        self.state.wake.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(super) fn highlight_tab_now(tab: &mut Tab, enabled: bool, dark: bool) {
    let enabled = enabled && tab.follow.active.is_none();
    tab.has_highlights = highlight_edit_now(tab.edit, tab.language, enabled, dark);
}

/// Recolours the whole control for the theme and returns whether it has syntax colours.
pub(super) fn highlight_edit_now(
    edit: HWND,
    language: Language,
    enabled: bool,
    dark: bool,
) -> bool {
    let spans = if enabled
        && language != Language::Plain
        && (editor::length(edit).max(0) as usize) <= highlight::MAX_HIGHLIGHT_BYTES
    {
        highlight::tokenize(language, &editor::text(edit), dark)
    } else {
        Vec::new()
    };
    editor::apply_highlights(edit, &spans, highlight::default_color(dark));
    !spans.is_empty()
}

impl App {
    pub(super) fn run_validation_for_active(&mut self, win_idx: usize) {
        if let Some(window) = self.windows.get(win_idx) {
            self.run_validation(win_idx, window.active);
        }
    }

    /// Validates and colours one tab, then sees to another pane that still needs it.
    pub(super) fn run_validation(&mut self, win_idx: usize, tab_idx: usize) {
        if !self.submit_validation(win_idx, tab_idx) {
            self.schedule_all_stale_panes();
        }
    }

    /// Returns whether the worker got the job. Until its result arrives the tab stays marked,
    /// because a newer job replaces an unfinished one.
    pub(super) fn submit_validation(&mut self, win_idx: usize, tab_idx: usize) -> bool {
        let live_diagnostics = self.settings.live_diagnostics;
        let Some(window) = self.windows.get_mut(win_idx) else {
            return false;
        };
        let syntax_highlight = window.syntax_highlight;
        let dark = window.dark;
        let hwnd = window.hwnd;
        unsafe { KillTimer(hwnd, VALIDATE_TIMER) };
        let Some(tab) = window.tabs.get_mut(tab_idx) else {
            return false;
        };
        tab.needs_validation = false;
        if tab.is_read_only() {
            tab.validation = ValidationState::Idle;
            highlight_tab_now(tab, syntax_highlight, dark);
            if tab_idx == window.active {
                window.highlight_clone();
                window.update_preview(false);
            }
            refresh(hwnd);
            return false;
        }
        if tab_idx == window.active {
            window.update_preview(false);
        }
        let Some(tab) = window.tabs.get_mut(tab_idx) else {
            return false;
        };
        let u16_len = editor::length(tab.edit).max(0) as usize;
        let is_plain = tab.language == Language::Plain;
        let mut should_validate = !is_plain
            && live_diagnostics
            && tab.language.can_validate()
            && u16_len > 0
            && u16_len <= MAX_LIVE_VALIDATE_BYTES;
        let mut should_highlight = !is_plain
            && syntax_highlight
            && u16_len > 0
            && u16_len <= highlight::MAX_HIGHLIGHT_BYTES;

        let text = if should_validate || should_highlight {
            let text = editor::text(tab.edit);
            should_validate = should_validate && !text.trim().is_empty();
            should_highlight = should_highlight && text.len() <= highlight::MAX_HIGHLIGHT_BYTES;
            Some(text)
        } else {
            None
        };

        if !should_validate && !should_highlight {
            self.validation_worker.cancel_current();
            if is_plain || live_diagnostics || !tab.language.can_validate() || u16_len == 0 {
                tab.validation = ValidationState::Idle;
            }
            let (id, coloured) = (tab.id, tab.has_highlights);
            if coloured {
                window.apply_highlights(id, &[]);
            }
            refresh(hwnd);
            return false;
        }

        tab.needs_validation = true;
        tab.validation_seq += 1;
        let req = ValidationRequest {
            tab_id: tab.id,
            seq: tab.validation_seq,
            language: tab.language,
            extension: tab.extension(),
            text: text.unwrap_or_default(),
            should_validate,
            should_highlight,
            dark,
            explicit: false,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        refresh(hwnd);
        let worker = self.worker();
        self.validation_worker.submit(req, worker);
        true
    }

    pub(super) fn validate_active_document_explicit(&mut self, win_idx: usize) {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return;
        };
        let dark = window.dark;
        let hwnd = window.hwnd;
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.is_read_only() || !tab.language.can_validate() {
            let label = tab.language.label();
            window.notice = format!("Validation is not available for {label}");
            refresh(hwnd);
            return;
        }
        let text = editor::text(tab.edit);
        if text.trim().is_empty() {
            tab.validation = ValidationState::Valid;
            window.notice = format!("✓ Valid {}", tab.language.label());
            refresh(hwnd);
            return;
        }
        tab.validation_seq += 1;
        let req = ValidationRequest {
            tab_id: tab.id,
            seq: tab.validation_seq,
            language: tab.language,
            extension: tab.extension(),
            text,
            should_validate: true,
            should_highlight: false,
            dark,
            explicit: true,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        window.notice = format!("Validating {}…", tab.language.label());
        refresh(hwnd);
        let worker = self.worker();
        self.validation_worker.submit(req, worker);
    }

    pub(super) fn jump_to_diagnostic(&mut self, win_idx: usize) {
        let Some(window) = self.windows.get_mut(win_idx) else {
            return;
        };
        let wrap = window.wrap;
        let Some(tab) = window.selected() else { return };
        let edit = window.active_edit();
        let detail = match &tab.validation {
            ValidationState::Error(diag) => {
                if let Some(line) = diag.line.and_then(|l| i32::try_from(l).ok()) {
                    if let Some(line_start) = editor::line_offset(edit, wrap, line) {
                        let col_delta = diag
                            .column
                            .and_then(|c| i32::try_from(c.saturating_sub(1)).ok())
                            .unwrap_or(0);
                        let pos = (line_start + col_delta).min(editor::length(edit));
                        editor::select(edit, pos, pos, true);
                        unsafe { SetFocus(edit) };
                    }
                }
                format!("⚠ {}", diag.detail())
            }
            ValidationState::Valid => format!("✓ Valid {}", tab.language.label()),
            ValidationState::Idle => return,
        };
        window.notice = detail;
        refresh(window.hwnd);
    }

    pub(super) fn format(&mut self, win_idx: usize, minify_json: bool) {
        let options = self.format_options;
        let window = &mut self.windows[win_idx];
        let Some(tab) = window.selected_mut() else {
            return;
        };
        if tab.is_read_only() || tab.formatting {
            return;
        }
        if minify_json && tab.language != Language::Json {
            window.notice = "Minify is available for JSON documents".into();
            refresh(window.hwnd);
            return;
        }
        if !tab.language.can_format() {
            window.notice = format!("Formatting is not available for {}", tab.language.label());
            refresh(window.hwnd);
            return;
        }
        tab.formatting = true;
        let id = tab.id;
        let language = tab.language;
        let extension = tab.extension();
        let before = editor::text(tab.edit);
        let label = if minify_json {
            "JSON minified"
        } else {
            "Document formatted"
        };
        refresh(window.hwnd);
        let worker = self.worker();
        let spawned = thread::Builder::new()
            .name("lightpad-format".into())
            .stack_size(format::PARSER_STACK_BYTES)
            .spawn(move || {
                let formatted = if minify_json {
                    format::minify_json_on_stack(&before)
                } else {
                    let arenas = format::ParserArenas::new();
                    format::format_document_on_stack(
                        language,
                        extension.as_deref(),
                        &before,
                        options,
                        &arenas,
                    )
                };
                let result = formatted.and_then(|result| {
                    if result.encode_utf16().count() > editor::EDIT_LIMIT {
                        Err("Formatting would exceed Lightpad's editable buffer limit.".into())
                    } else {
                        Ok(result)
                    }
                });
                worker.send(Job::Formatted {
                    tab: id,
                    language,
                    before,
                    label,
                    result,
                });
            });
        if spawned.is_err() {
            if let Some(tab) = self.windows[win_idx].selected_mut() {
                tab.formatting = false;
            }
            self.windows[win_idx].notice = "Could not start formatter thread".into();
            refresh(self.windows[win_idx].hwnd);
        }
    }

    pub(super) fn apply_edit_transform(
        &mut self,
        win_idx: usize,
        notice: Option<String>,
        new_text: String,
        new_sel_start_byte: usize,
        new_sel_end_byte: usize,
    ) {
        let hwnd = self.windows[win_idx].hwnd;
        let Some(tab) = self.windows[win_idx].selected() else {
            return;
        };
        if tab.is_read_only() {
            return;
        }
        if new_text.encode_utf16().count() > editor::EDIT_LIMIT {
            self.push_alert(
                hwnd,
                "That edit would exceed Lightpad's editable buffer limit.",
            );
            return;
        }
        let edit = self.windows[win_idx].active_edit();
        let start_u16 = search::byte_to_utf16(&new_text, new_sel_start_byte);
        let end_u16 = search::byte_to_utf16(&new_text, new_sel_end_byte);
        let changed = editor::replace_text(edit, &new_text);
        editor::select(edit, start_u16, end_u16, true);
        if let Some(msg) = notice {
            self.windows[win_idx].notice = msg;
        }
        if changed {
            self.text_changed(win_idx, edit);
        } else {
            refresh(hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_joins_worker_cleanly_under_repeated_submit_and_drop() {
        for _ in 0..32 {
            let (send, _recv) = mpsc::channel();
            let worker = Worker::for_test(send);
            let mut validation = ValidationWorker::new();
            let req = ValidationRequest {
                tab_id: 1,
                seq: 1,
                language: Language::Json,
                extension: Some("json".into()),
                text: r#"{"ok":true}"#.into(),
                should_validate: true,
                should_highlight: false,
                dark: false,
                explicit: false,
                cancel: Arc::new(AtomicBool::new(false)),
            };
            validation.submit(req, worker);
            drop(validation);
        }
    }

    #[test]
    fn drop_handles_poisoned_mutex_without_panicking() {
        let validation = ValidationWorker::new();
        let state = Arc::clone(&validation.state);
        let _ = thread::spawn(move || {
            let _guard = state.latest.lock().unwrap();
            panic!("poison mutex");
        })
        .join();
        drop(validation);
    }

    #[test]
    fn persistent_thread_is_reused_and_handles_deep_js_nesting() {
        let (send, recv) = mpsc::channel();
        let worker = Worker::for_test(send);
        let mut validation = ValidationWorker::new();
        let deep_js = format!("x = {}1{};", "[".repeat(300), "]".repeat(300));

        let req1 = ValidationRequest {
            tab_id: 1,
            seq: 1,
            language: Language::JavaScript,
            extension: Some("js".into()),
            text: deep_js,
            should_validate: true,
            should_highlight: false,
            dark: false,
            explicit: false,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        validation.submit(req1, worker.clone());
        let first_id = validation.handle.as_ref().unwrap().thread().id();
        let job1 = recv.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(
            job1,
            Job::Validated {
                seq: 1,
                result: Some(Ok(())),
                ..
            }
        ));

        let req2 = ValidationRequest {
            tab_id: 1,
            seq: 2,
            language: Language::Json,
            extension: Some("json".into()),
            text: r#"{"ok":true}"#.into(),
            should_validate: true,
            should_highlight: false,
            dark: false,
            explicit: false,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        validation.submit(req2, worker);
        let second_id = validation.handle.as_ref().unwrap().thread().id();
        assert_eq!(first_id, second_id);
        let job2 = recv.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(matches!(
            job2,
            Job::Validated {
                seq: 2,
                result: Some(Ok(())),
                ..
            }
        ));
    }

    #[test]
    fn bl155_diagnostic_spans_and_ticks_from_validation_state() {
        assert!(diagnostic_spans_from_state(&ValidationState::Idle).is_empty());
        assert!(diagnostic_spans_from_state(&ValidationState::Valid).is_empty());
        assert!(diagnostic_ticks_from_state(&ValidationState::Valid, 50).is_empty());

        let err = ValidationState::Error(Diagnostic {
            line: Some(26),
            column: Some(5),
            message: "expected '}'".into(),
        });
        let spans = diagnostic_spans_from_state(&err);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].line, Some(26));
        assert_eq!(spans[0].column, Some(5));
        assert!(spans[0].message.contains("expected '}'"));

        let ticks = diagnostic_ticks_from_state(&err, 100);
        assert_eq!(ticks.len(), 1);
        assert!((ticks[0].0 - 0.25).abs() < 1e-6);
        assert_eq!(ticks[0].1, Some(26));

        // Line beyond total clamps to 1.0.
        let clamped = diagnostic_ticks_from_state(&err, 5);
        assert_eq!(clamped[0].0, 1.0);
        assert_eq!(clamped[0].1, Some(26));
    }
}
