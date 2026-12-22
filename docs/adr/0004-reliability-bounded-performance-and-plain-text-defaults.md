# 0004. Reliability, Bounded Performance, and Plain-Text Defaults

- **Status**: Accepted
- **Date**: 2026-12-13

## Context

As Lightpad expanded with Hot Exit session recovery, background file/search workers, multi-cursor editing, side-by-side Markdown preview, and language diagnostics, an architecture and reliability audit identified four classes of risk:

1. **Data-loss hazards in persistence and close/update flows**: Unconditional session overwriting or premature draft pruning could drop unsaved work when `session.json` was corrupt, unreadable, or temporarily locked; `new_draft_id` could collide within the same millisecond; `CloseWindowFlow` mutated tab flags before all prompts resolved; `format_on_save` could mutate the editor buffer even when `document::save` failed on a disk-stamp mismatch; and update restarts bypassed normal save/recovery flows.
2. **Stale async job results & leaked large-file handles**: Background opens, reloads, and paged searches lacked per-request cancellation tracking, risking out-of-order UI updates, orphaned `LargeFile` handles when cancelled, and Find All jumps landing on shifted offsets after subsequent edits.
3. **Unbounded memory/CPU work on large inputs**: Collecting every search match vector, computing Replace All past `EDIT_LIMIT` (64M UTF-16 code units / 128 MiB), re-scanning wrapped lines on every scroll/paint/caret query, and running regexes or live diagnostics without boundary context or size caps could stall the UI or misalign offsets on large files (`> 8 MiB`).
4. **Plain-text ergonomics & quiet UX**: New untitled files and ordinary prose could be misclassified by eager SQL heuristics, top-bar language/format controls added visual clutter for plain-text editing, live syntax diagnostics ran continuously by default, and users lacked explicit `Windows-1252`, line-ending (`CRLF`/`LF`/`CR`), external-change, Document Info, Word Count, and Insert Date/Time controls.

## Decision

1. **Two-phase Hot Exit persistence, manifest quarantine, and close/update safety (`src/session.rs`, `src/settings.rs`, `src/window.rs`)**:
   - Classify startup session reads via `SessionLoad` (`Missing`, `Loaded`, `Unreadable`, `Malformed`, `UnsupportedVersion`), quarantine non-loadable manifests to `session.recovered-backup.json` (`quarantine_manifest`), and preserve existing draft IDs (`list_draft_ids` + `preserved_draft_ids`) alongside a dismissible/discardable `RecoveryFailed` banner instead of silently overwriting drafts.
   - *Updated 2026-12-22 (BL-042, BL-044, BL-045, BL-051, BL-061, BL-062)*: every draft on disk that no tab reopened counts as preserved, and is offered at each start until opened or discarded. One background writer flushes the drafts, then the manifest, and prunes last; it backs off after a failure and says so. Only the instance that holds the single-instance mutex writes the session. Work is also saved at sign-out and shutdown. Tabs are read when first shown; a tab whose file or draft can't be read writes its saved entry back unchanged, so it survives any number of starts. Loading is synchronous, so an unreachable share blocks the window until Windows gives up (BL-088).
   - Commit `session.json` atomically first in `save_session_preserving` and prune unreferenced/unpreserved drafts only after manifest commit succeeds; include an `AtomicU64` sequence in `new_draft_id` (`d-{ms}-{pid}-{tab_id}-{seq}`) and write `settings.json` atomically via `session::atomic_write`.
   - Track window-close progress non-destructively via `CloseAttempt` (`discarded_tabs`) without mutating tab state; prompt **Retry / Save As… / Discard** (`RecoveryCloseChoice`) if session recovery fails during close or update restart; stage `format_on_save` in memory before `document::save` so disk-stamp mismatches or I/O errors leave the buffer untouched; and coordinate update relaunches through `AfterSave::RestartUpdate`, `RestartAfterSaves`, and `UpdateRecoveryFailed`.

2. **Request-ID cancellation and revision-stamped Find All results (`src/window.rs`)**:
   - Track in-flight open, reload, and paged search workers in `active_requests: HashMap<u64, ActiveRequest>` keyed by monotonically increasing request IDs. Ignore stale completions while still returning `LargeFile` handles back to `Mode::View::file` when a paged search is cancelled.
   - Stamp every `SearchHit` with `doc_revision` (`tab.edit_seq`), mark stale results when edits occur (`mark_search_results_stale`), and refuse offset jumps against outdated revisions.

3. **Streaming O(1) search, cached `LineIndex`, and bounded operations (`src/search.rs`, `src/editor.rs`, `src/document.rs`, `src/markdown_preview.rs`)**:
   - Stream matches via `CompiledQuery::for_each_match`, cap retained Find All hits in `find_all_bounded` (`MAX_SEARCH_ALL_HITS = 2_000`) while reporting exact total counts, and pre-check cumulative UTF-16 output length in `replace_all_bounded` against `editor::EDIT_LIMIT` before allocating past the cap.
   - Cache a generation-bound UTF-16 `LineIndex` in `EditSubclassState`, invalidating it only on text-mutating messages/edits so scroll, paint, zoom, resize, and caret queries stay O(log N) without re-scanning the buffer.
   - *Updated 2026-12-22 (BL-050)*: a typed key updates the index in place. Next to characters that RichEdit joins (emoji, accents) the edit can't be derived safely, so the index is rebuilt.
   - Guard multi-cursor cut/paste (`cut_cursors_with` / `paste_cursors_with`) so clipboard write failures preserve text/selections and notify via `WM_APP_CLIPBOARD_FAILED`.
   - Keep `MAX_PREVIEW_BYTES = 2 MiB`, `MAX_LIVE_VALIDATE_BYTES = 1 MiB`, and `MAX_HIGHLIGHT_BYTES = 512 KiB`; in `LargeFile`, support `Encoding::Windows1252` distinctly from `ISO-8859-1`, align single-byte forward paging, provide cross-chunk lookbehind/lookahead regex context (`scan_regex_chunks`), and compute exact jump coordinates via `map_raw_range_to_utf16`.

4. **Plain-text/`.txt` defaults, opt-in live diagnostics, and explicit document controls (`src/chrome.rs`, `src/document.rs`, `src/window.rs`)**:
   - Default new buffers to `Language::Plain` and `Untitled.txt`, tighten SQL content heuristics, and hide top-bar language/format controls (`show_language`) until a structured file or explicit language is chosen.
   - Default `Settings::live_diagnostics` to `false` (persisted in `settings.json`, toggled via **Format → Live syntax diagnostics**), keeping on-demand **Format** (`Alt+Shift+F`) and **Validate syntax** available.
   - Simplify the status bar to `Ln, Col` (clickable for **File → Document info…**, which separates tab buffer estimate from process `PrivateUsage`), selection/cursor counts, and clickable **Encoding**, **EOL**, and **Zoom** segments.
   - Add **File → Reopen with Encoding**, **File → Save with Encoding** (with `count_unrepresentable_chars` lossy warning), **File → Line Endings**, **Edit → Word count…** (`TextStats`), **Edit → Insert date/time** (`Ctrl+Shift+D`, keeping `F5` mapped to **Reload from disk**), and `WM_ACTIVATE` external file-change detection (**ExternalChanged** Reload/Keep Current for clean tabs; **Conflict** Reload from disk / Save a Copy / Keep Editing for dirty tabs, mirrored in **File**).

## Alternatives Considered

- **Auto-reloading or silently overwriting corrupt Hot Exit manifests**: Rejected because it can destroy unrecovered user drafts or hide disk corruption.
- **Unbounded in-memory Find All vectors and synchronous full-buffer regex replacements**: Rejected because pathological matches on multi-megabyte documents exhaust memory and freeze the Win32 UI thread.
- **Mapping `F5` to Insert Date/Time (Windows Notepad convention)**: Rejected to preserve `F5` as **Reload from disk**, assigning `Ctrl+Shift+D` to **Insert date/time** instead (with **Detach tab** remaining on **Tabs → Detach tab**, tab context menu, and drag-out).

## Consequences

- **Positive**: Zero-loss recovery semantics across crashes/corrupt manifests/failed updates, deterministic async cancellation without leaking `LargeFile` handles, bounded memory/CPU on large files and search/replace, clean plain-text default UX, and full encoding/EOL/conflict control.
- **Trade-offs**: Higher state-machine discipline in `src/window.rs` (`active_requests`, `close_attempt`, `doc_revision`, `preserved_draft_ids`) and explicit user prompts on rare recovery failures or lossy encoding conversions.
