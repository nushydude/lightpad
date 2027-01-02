# Lightpad Architecture

## Overview & Design Principles

Lightpad is a native Windows text editor written in Rust that compiles into a single portable executable (`lightpad.exe`) with no installer or external runtime dependencies.

- **Native Win32 + RichEdit**: Uses Win32 windowing, GDI double-buffered custom chrome, and Windows Rich Edit (`Msftedit.dll`) for Unicode editing, IME, clipboard, selection, and undo. A tab preserves its underlying RichEdit HWND when detached or moved between windows, along with its per-tab Find/Replace state (`TabSearchState`).
- **Multi-Cursor & Side-by-Side Markdown Preview**: Layered directly on RichEdit via an in-process UTF-16 multi-cursor model + GDI overlay + TOM `BeginEditCollection` atomic undo (`src/multi_cursor.rs`), and a side-by-side read-only RichEdit Markdown preview (`src/markdown_preview.rs`) powered by `pulldown-cmark` streaming themed RTF (`EM_STREAMIN` + `SF_RTF`) with no embedded browser runtime.
- **Single-Instance Multi-Window UX**: Launching additional files hands command-line paths to the running instance via a single-instance mutex and `WM_COPYDATA`, opening them as tabs in the active window.
- **Bounded Memory & Responsive UI**: Files up to 8 MiB open in RichEdit (64M UTF-16 code units / 128 MiB buffer limit, syntax highlighting up to 512 KiB, optional live parse validation up to 1 MiB, Markdown preview up to 2 MiB); larger files open instantly in a read-only 256 KiB paged viewer with full-file regex boundary context, `LargeFile::find_in_range_with_progress` wrap-around bounds, and zero-reread `page_with_match` jump mapping (storing `Mode::View::raw_text` as `Option<String>` only when needed for Pretty/Follow). Idle background tabs hibernate after 60 s beyond the 5 most recently used live tabs (`HIBERNATE_TIMER`), `split_clone` and `preview` RichEdit HWNDs are created lazily on first use, and `closed_tabs` is capped (16 entries / 512 KiB per entry / 2 MiB per window). Search streams in O(1) extra memory, fast-paths ASCII case-insensitive literals, caches compiled queries per tab, bounds Find All results to 2,000 hits stamped with `doc_revision` (streaming unloaded tabs without hydrating 0-match tabs), pre-bounds Replace All output against `EDIT_LIMIT`, and tracks async work via `active_requests` cancellation IDs.
- **Cached Editor Line Index & Atomic Multi-Cursor Clipboard**: `src/editor.rs` maintains a `LineIndex` that a typed key updates in place and other edits rebuild on demand (reused across zoom/width/scroll/paint/navigation), reads narrow spans via `read_line_slice`, probes only 2 UTF-16 units for `bracket_pair_at`, centers `occurrences_of` around the visible viewport, caches `ViewportKey` (including zoom) in `Ink` to skip redundant `queue_colors`, feeds exact `Change` deltas into `History::record_change` (with prefix/suffix trimming and `align`), supplies the line count (`EM_GETLINECOUNT` would lay out the whole document, seconds in a large one with emoji), and guards multi-cursor cut/paste against clipboard failures without losing text or selection state.
- **Reliable Hot Exit & Recovery**: `src/session.rs` and `src/window/session_flow.rs` back up unsaved work from one background writer (`Checkpoint::write` flushes the drafts, then `session.json`, and only then prunes drafts nothing refers to), restore tabs lazily (`Mode::Unloaded`, `Window::ensure_loaded`), quarantine corrupt/unsupported manifests (`SessionLoad` + `quarantine_manifest`), track non-mutating close attempts (`CloseAttempt`), keep format-on-save atomic, and coordinate update restarts cleanly with `AfterSave::RestartUpdate` / `UpdateRecoveryFailed`.
- **Slow Disks Don't Freeze the Window**: Restored tabs, pages, disk checks, followed-file polls, and format on save run on a bounded `WorkerPool` (up to 4 reusable threads, 30 s idle timeout) in `src/window/worker.rs`. The UI waits 150 ms at most; later results arrive as a `Job` (ADR-0009). Live parse validation runs on a single persistent 64 MiB-stack `ValidationWorker` thread reusing `ParserArenas`.
- **Screen Readers**: `src/accessibility.rs` answers UI Automation from a description of the painted parts, never from the app itself (ADR-0010), and short-circuits when `UiaClientsAreListening() == 0`.
- **Plain-Text Defaults & Zero-Admin OS Integration**: New tabs default to `Plain Text` / `Untitled.txt` with quiet chrome (`show_language` hides top-bar language/format controls for plain buffers) and opt-in `live_diagnostics` (persisted atomically in `settings.json`). Settings, Hot Exit drafts, and Windows file-type associations stay strictly per-user (`%APPDATA%\Lightpad` and `HKEY_CURRENT_USER`).
- **Verified Self-Updates**: Background and on-demand updates fetch `latest.json` over HTTPS via WinHTTP and verify SHA-256 checksums via Windows CNG (`BCrypt`) before swapping the executable.

## Component Architecture

```mermaid
flowchart TB
    subgraph Entry["Entry & Orchestration"]
        Main["src/main.rs (WinMain entry)"]
        Window["src/window.rs (Module root, re-exports, constants, hooks)"]
        WinParts["src/window/: actions, chrome_view, crash, describe, dialogs, dialogs_custom, flows, handoff, input, inspect, jobs, lifecycle, menus, messages, paging, panes, runtime, save, search_results, search_ui, session_flow, state, tabs/ (mode, state, hibernate, io_restore, lifecycle, reorder_close, tests), validation, win32_util, worker"]
    end

    subgraph UI["UI Chrome & Editor"]
        Chrome["src/chrome.rs + src/chrome/ (palette, layout, paint, gdi: double-buffered GDI chrome, banners, gutter, status)"]
        Access["src/accessibility.rs (UI Automation for the painted parts)"]
        Drop["src/ole_drop.rs (Plain text and files only, for drops and pastes)"]
        Commands["src/commands.rs (Command table: labels, shortcuts, scopes)"]
        Editor["src/editor.rs + src/editor/ (tom, line_index, ink, sync, history, cursors, overlays, preview)"]
        EditOps["src/edit_ops.rs (Line tools, indent/auto-indent, natural sort, reverse, comments, triple-click)"]
        MultiCursor["src/multi_cursor.rs (VS Code-style Ctrl+D, vertical cursors & column/box selection)"]
        MdPreview["src/markdown_preview.rs + src/markdown_preview/ (table: pulldown-cmark to themed RTF, tables, links, heading targets, anchors)"]
        Picker["src/picker.rs (Fuzzy matcher, Command Palette, Quick Switch Tab, Markdown/JSON outline)"]
        Diff["src/diff.rs (Bounded Myers line diff with unique-line fallback)"]
    end

    subgraph Pipeline["Document Pipeline"]
        Doc["src/document.rs + src/document/ (codec, io, large: encodings, atomic save, 256 KiB paged LargeFile)"]
        Fmt["src/format.rs (Conservative formatters & async diagnostics)"]
        Hl["src/highlight.rs (Lexer & UTF-16 highlight spans)"]
        Search["src/search.rs (O(1) streaming find, find_all_bounded, replace_all_bounded)"]
    end

    subgraph Persistence["Persistence, OS Integration & Updates"]
        Settings["src/settings.rs (Atomic settings.json, live_diagnostics, recent files, theme)"]
        Session["src/session.rs (Two-phase Hot Exit drafts, SessionLoad, manifest quarantine)"]
        Shell["src/shell_assoc.rs (HKCU ProgIDs, OpenWithProgids, Default Apps, context menu, path healing)"]
        Res["build.rs + assets/icons/ (Embedded app icon #1 & 15 file icons #101..#115)"]
        Update["src/update.rs + src/update/ (changelog, http: WinHTTP GitHub Releases + CNG SHA-256 self-updater)"]
    end

    Main --> Window
    Window --- WinParts
    Window --> Access
    Editor --> Drop
    Window --> Commands
    Window --> Chrome
    Window --> Editor
    Window --> EditOps
    Window --> MultiCursor
    Window --> MdPreview
    Window --> Picker
    Window --> Diff
    Editor --> MultiCursor
    Editor --> MdPreview
    Window --> Doc
    Window --> Fmt
    Window --> Hl
    Window --> Search
    Window --> Settings
    Window --> Session
    Window --> Shell
    Window --> Update
    Res -. "compiled resources" .-> Main
    Shell -. "references resource IDs -1, -101..-115" .-> Res
```

## Windows File Launch & Shell Integration Flow

Per-user registration under `HKEY_CURRENT_USER` links supported extensions to Lightpad's embedded document icons and hands Explorer file opens directly to the running instance:

```mermaid
sequenceDiagram
    participant User as User / Windows Explorer
    participant Reg as HKCU Registry
    participant NewProc as lightpad.exe (new launch)
    participant Running as lightpad.exe (running instance)

    User->>Reg: Inspect icon / open file (.json, .md, .rs, ...)
    Note over Reg: Lightpad.<type>\DefaultIcon -> "lightpad.exe",-<101..115><br/>OpenWithProgids + Software\Lightpad\Capabilities
    Reg-->>User: Display per-type Lightpad icon & Open With entry
    User->>NewProc: Double-click file or "Open with Lightpad"
    NewProc->>NewProc: Acquire single-instance mutex
    alt Existing instance running
        NewProc->>Running: Send file paths via WM_COPYDATA
        NewProc-->>User: Exit helper process
        Running->>Running: Open file, detect Language, render tab badge & syntax highlight
    else First instance
        NewProc->>NewProc: Restore session, heal moved EXE registration (release builds), open tab
    end
```

## Module Reference

| File | Responsibility |
| --- | --- |
| `src/main.rs` | Application entry point; starts `window::run()`. |
| `src/window.rs` | Slim module root re-exporting sibling/submodule interfaces, constants, `pub use runtime::run`, `LOAD_ATTEMPTS`, and `tests`. All `App`/`Window` code lives in focused `src/window/*.rs` and `src/window/tabs/*.rs` submodules: `state.rs` (grouped `ThemeBrushes`, `BannerState`, `SplitDivider`, `PreviewCache`, `ToastState`, `CompareState`, `AutosaveState`, `Window`/`App` structs), `lifecycle.rs` (`App::new`, preferences, theme sync, `text_changed`, `new_window`, cancellation), `runtime.rs` (`APP` TLS, `PENDING_HANDOFFS`, `run()` message loop), `crash.rs` (`DIRTY_TABS`, panic hook + SEH `crash.log`, emergency draft flush), and `win32_util.rs` (Win32 helpers, monitor/placement clamping, child creation, clipboard, lazy-HWND predicates). |
| `src/window/actions.rs` | `App::action`, `App::press_banner_button`, and the menu/keyboard command handlers, one focused method per group. |
| `src/window/chrome_view.rs` | `Window` chrome layout (`layout_find_panel`, `layout_editor_panes`, `layout_results_pane`), double-buffered painting, banners (`BannerKind`), `ParseBadge`, Markdown preview rendering/scroll sync, DPI changes, theming, and hit-testing. |
| `src/window/messages.rs` | `window_proc`, `App::window_message`, timer dispatch (`on_timer`), mouse/button/cursor/command/notify/context-menu/drop handlers. |
| `src/window/jobs.rs` | `Job` enum, `App::finish_jobs`, update polling/install job launchers, and worker-result handlers (`finish_opened`, `finish_searched`, …). |
| `src/window/flows.rs` | `ModalTask`, `AfterSave`, `drain_deferred`, `execute_modal_task`, and modal dialog/menu flows where the app is borrowed only between dialogs. |
| `src/window/save.rs` | `PendingSave`, `StagedSave`, `SaveOutcome`, atomic format-on-save staging/commit, conflict/lossy-encoding policy checks, and encoding/EOL actions. |
| `src/window/validation.rs` | `ValidationWorker` (single persistent 64 MiB-stack thread reusing `ParserArenas`), async parse validation (`ValidationState`), diagnostic jump, document formatting, and syntax highlighting triggers. |
| `src/window/input.rs` | Keyboard shortcut routing (`shortcut`, chords, panel keys, menus, command table), banner keyboard navigation (`F6`), Go To Line/Offset, `NavHistory`, and local date/time insertion. |
| `src/window/inspect.rs` | Word count, document info, command palette entries, outline picker entries, memory/byte-size formatting, and picker payload types. |
| `src/window/worker.rs` | `Worker`: runs slow work on a bounded `WorkerPool` (max 4 threads, 30 s idle timeout) and waits briefly for the result (ADR-0009); `Worker::spawn` handles fire-and-forget tasks like `poll_followed`. |
| `src/window/describe.rs` | Describes the painted parts for `accessibility.rs`, and presses them for screen readers. |
| `src/window/tabs.rs` + `src/window/tabs/` | Slim module root + cohesive submodules (`mode.rs`, `state.rs`, `hibernate.rs`, `io_restore.rs`, `lifecycle.rs`, `reorder_close.rs`, `tests.rs`): `Tab` (grouped `HibernationState`, `FollowState`, `PagingState`) and `Mode` (`raw_text: Option<String>` in `Mode::View`), opening/reloading files, lazy loading (`Mode::Unloaded`, `ensure_loaded`), LRU background tab hibernation (`HIBERNATE_TIMER`, 5 hot live tabs, 60 s idle), byte-capped `closed_tabs` (16 / 512 KiB / 2 MiB), closing/reopening, and moving/detaching tabs. |
| `src/window/paging.rs` | Large-file paging (`open_page`, `finish_page`, `put_page`, `toggle_view_pretty`), external file change polling (`check_active_tab_external_change`), and `DiskCheck` handling. |
| `src/window/panes.rs` | The second pane (`SplitMode`): split editor (`SplitEditor` mirrors one document in a clone, `TwoTabs` shows two; see ADR-0006), tab comparison (`Compare` with tinted lines, inline word/char highlights, ignore-whitespace toggle, instant summary, and aligned `F7`/`Shift+F7` stepping), and following a growing file (`Follow`). |
| `src/window/search_ui.rs` | The find, replace and go-to panel, `Controls`, per-tab search state (`TabSearchState`: in-selection bounds, bounded input histories), live search, find next/previous, and replace (`replace_all`, `replace_next`). |
| `src/window/search_results.rs` | Find-all, cross-tab search (`find_all`, `find_all_tabs`, streaming unloaded tabs from disk without hydrating 0-match tabs), parallel Find in Folder (`find_in_folder`, `finish_folder_searched`), and Line Filter / Grep View (`filter_lines`, `finish_filtered_lines`, `refresh_filter_if_active`), `SearchResults` / `SearchHit` (`doc_revision`-stamped, `MatchTarget::File`, `filter_mode`, `(in selection)` scope clarity, `Ctrl+C` row copy), results drawer UI, stale tracking, `jump_to_result`, and paged match highlighting (`select_match`). |
| `src/window/session_flow.rs` | Session checkpoints and restore, recovery banner, non-mutating close tracking (`CloseAttempt`), session takeover, and update restarts. |
| `src/window/handoff.rs` | Single-instance mutex (`SingleInstanceGuard`), launch-arg parsing, `WM_COPYDATA` IPC handoff, `notify_proc` (including one-shot `STARTUP_UPDATE_TIMER`), and session-end blocking (`end_session_message`). |
| `src/window/menus.rs` | Building and showing the menu bar and context menus (`Popup`, `App::build_menu`), and top-menu hover/keyboard switching (`TopMenuSwitchHook`). |
| `src/window/dialogs.rs` | Message boxes behind the `ModalUi` trait, reusable `ModalDialog` base window/GDI helper, the Win32 file dialog, and the click-through `Lightpad.Toast` copy confirmation. |
| `src/window/dialogs_custom.rs` | Custom modal dialogs built on `ModalDialog`: native Preferences dialog (`show_preferences_dialog`: font family, tab width, indent, theme, visual aids, diagnostics, format on save, Hot Exit), update preview (`show_update_dialog`), recovery-failure choices (`show_recovery_close_dialog`), and fuzzy quick picker (`show_picker_dialog`). |
| `src/window/tests/` | Window-layer integration tests split by domain (`mod.rs` with RAII `TestApp`, `CellGuard`, `HeldKeysGuard`, and unwind-safe cleanup; `chrome_ui.rs`, `editing.rs`, `files_io.rs`, `find_replace.rs`, `hot_exit.rs`, `panes.rs`). |
| `src/test_turn.rs` | Tests only: one test at a time uses windows, across processes, and the clipboard text is put back afterwards. |
| `src/accessibility.rs` | The UI Automation provider: COM tables written by hand, a shared description per window, `UiaClientsAreListening()` short-circuiting, and announcements (ADR-0010). |
| `src/ole_drop.rs` | The `IRichEditOleCallback` of each editor. It accepts plain text only and passes dropped files to the window. Dropped text that needs the exact undo history is inserted by `editor` after the drop (ADR-0011). |
| `src/commands.rs` | The one table of commands: menu and palette labels, shortcuts and where they work. The shortcut text is parsed at compile time, so the key shown is the key matched. `App::build_menu` lays out the menus. |
| `src/chrome.rs` + `src/chrome/` | Double-buffered GDI rendering and hit testing split into `palette.rs` (Light/Dark/High-Contrast palettes with `COLOR_HIGHLIGHT` hover/open-menu colors & tab badges, ADR-0007), `layout.rs` (DPI scaling, responsive top-bar pills, narrow Find bar `find_panel_layout`, tabs, stack-allocated banner buttons, zero-alloc `visit_hits`, targeted `InvalidateRect` rect helpers, status bar), `paint.rs` (`ps.rcPaint`-clipped top bar, `Tab::pinned` stack UTF-16 prefix, banners with `cancellable` progress, gutter with error bar & clipped direct-DC fallback, right-edge overview tick rail for Find/Compare/errors, divider, status bar, toast), `gdi.rs` (`OffscreenDC` RAII & GDI drawing helpers), and `tests.rs`. |
| `src/editor.rs` + `src/editor/` | RichEdit (`Msftedit.dll`) control wrapper and subclassing (`edit_subclass_proc`) split into focused submodules: `tom.rs` (typed COM `TextDocument`, `RedrawEventGuard`, & `TomFreezeGuard`), `line_index.rs` (cached `LineIndex`), `ink.rs` (viewport-scoped TOM syntax coloring, ADR-0008), `sync.rs` (minimal-diff `replace_text`, deferred word-wrap layout, & split-pane `mirror` via direct `load_utf16`), `history.rs` (`Recording`, `WM_IME_STARTCOMPOSITION` capture, `DRAG_SOURCE` cross-pane defer, & exact long-line/emoji undo, ADR-0011), `cursors.rs` (multi-cursor routing & failure-safe clipboard), `overlays.rs` (`AlphaTinter`, brackets, occurrences, viewport Find highlights, diagnostic squiggle underlines + `tooltips_class32` hover tooltips, whitespace, diff bands & inline diffs, multi-cursor carets), `preview.rs` (RTF Markdown preview streaming & scroll sync), and `tests/` (`mod.rs` with RAII `TestHost`/`TestEdit`/`CellGuard`/`HeldKeysGuard` + 8 domain test files). |
| `src/edit_history.rs` | Exact undo history (steps of changed text, typing groups, caret positions) that replaces RichEdit's while a line of over 48,000 UTF-16 units and characters that join are involved, or from the first accent, U+FE0F or similar character that would make RichEdit forget its undo steps (ADR-0011). |
| `src/edit_ops.rs` | Text transformations (duplicate/delete/insert/select/move lines, `Tab`/`Shift+Tab` indent/outdent, auto-indent continuation, alphabetical & natural sort, reverse, remove empty/duplicate lines, case conversion, comment toggling, delimiter triple-click, plus self-contained ANSI strip, Base64/URL encode-decode, JSON↔YAML, and Unix timestamp/JWT peek helpers). |
| `src/multi_cursor.rs` | Pure UTF-16 multi-cursor selection, occurrence matching (`Ctrl+D`, `Ctrl+Shift+L`, `Ctrl+K Ctrl+D`, `Ctrl+U`), vertical cursor placement (`Ctrl+Alt+Up/Down`), rectangular box selection, auto-indented Enter, movement, and multi-line paste model. |
| `src/markdown_preview.rs` + `src/markdown_preview/` | Converts Markdown via `pulldown-cmark` into themed RTF (shaded code/quote cards, rules, task lists, with native RTF table layout/rendering in `table.rs` and unit tests in `tests.rs`) with exact UTF-16 link ranges, `#heading` targets, and scroll anchors (bounded at `MAX_PREVIEW_BYTES` = 2 MiB). |
| `src/picker.rs` | Fuzzy subsequence scoring (`fuzzy_score` / `filter_items`), duplicate-filename tab disambiguation, and single-pass bounded outline extraction (`extract_outline`, `supports_outline`) across Markdown, JSON/JSONC, Rust, JS/TS, Python, TOML, YAML, CSS, and SQL. |
| `src/diff.rs` | Pure in-memory line diff: prefix/suffix trimming, `DiffOptions { ignore_whitespace }`, Myers over line hashes (bounded to 1,000 edits and 4M steps with unique-line fallback), bounded UTF-16 word/char `InlineSpan` diffs for paired changed lines, `DiffSummary::counts_text`, and `DiffSummary::align_line`. |
| `src/document.rs` + `src/document/` | Domain types (`Language`, `Encoding`, `Eol`, `FileFormat`, `TextStats`, `Stamp`, `LargeFile`) split into `codec.rs` (UTF-8/16/Windows-1252/Latin-1 decoding, BOM & XML/HTML/CSS declaration sniffing, `probe_open_failure`, EOL detection), `io.rs` (small/large file open, `follow`, streaming `BufWriter` atomic save with RAII `TempFile` — zero runtime `tempfile` — preserving metadata/hard-links, ADR-0005), `large.rs` (256 KiB paged `LargeFile` reader, bounded `find_in_range_with_progress`, zero-reread `page_with_match`, `map_raw_range_to_utf16`), and `tests/` (`mod.rs`, `codec.rs`, `follow.rs`, `io_save.rs`, `large_file.rs`, `large_search.rs`). |
| `src/format.rs` | Conservative formatters (Markdown, JSON, XML, HTML, CSS, JS/TS) and live parse validation diagnostics, exporting `PARSER_STACK_BYTES` (64 MiB) and reusable `ParserArenas` with unwinding `catch_panic` guards (skipping extra thread spawns for `Json`/`Plain` and `Xml` validation). |
| `src/highlight.rs` | Fast single-pass tokenizer producing merged UTF-16 color spans (documents up to 512 KiB, any number of spans). |
| `src/search.rs` + `src/search_tests.rs` | Streaming O(1)-memory literal/regex/multi-line/Unicode whole-word search (`for_each_match`, ASCII CI literal fast-path), bounded-parallel recursive Find in Folder (`search_folder_with_progress`), Results scope/header/copy formatters, range-bounded in-selection search/replace, 2,000-row capped `find_all_bounded`, zero-clone `count == 0` `replace_all_bounded_opt` checked against `EDIT_LIMIT`, and UTF-16 offset conversion helpers. |
| `src/settings.rs` | Atomic `settings.json` persistence via `session::atomic_write`, curated font family / tab width (`1–16`), persisted visual aids & multi-monitor-clamped window placement, `live_diagnostics` toggle (default `false`), recent files, `lightpad.portable` `data/` resolution (with read-only fallback), and Windows light/dark theme detection. |
| `src/session.rs` | Hot Exit persistence via `StoragePaths::under` (portable or per-user; drafts, then `session.json`, then pruning, each flushed), persisted `disk_encoding`, `pinned` and `canonical` path per tab, monotonic `new_draft_id`, `SessionLoad` status classification, `list_draft_ids`, and `quarantine_manifest` (`session.recovered-backup.json`). |
| `src/shell_assoc.rs` | Zero-admin `HKCU` file-type registration (15 `Lightpad.<type>` ProgIDs), `DefaultIcon` mapping, Explorer context menu toggle, Default Apps launch, Reveal in Explorer (`SHOpenFolderAndSelectItems` on its own thread), and off-UI-thread moved-EXE healing. |
| `src/update.rs` + `src/update/` | Stable/Preview GitHub Releases feed polling (deferred changelog enrichment on dialog open, `STARTUP_UPDATE_TIMER` one-shot timer), strict SemVer 2.0.0 validation, atomic self-replacement with `.old` cleanup retries and post-swap `pending_relaunch_exe` tracking, split with `changelog.rs` (single-pass `releases` JSON parsing & Markdown release-note formatting) and `http.rs` (WinHTTP HTTPS client with manual redirect validation against `UrlPolicy` + streaming Windows CNG `BCrypt` SHA-256). |
| `src/proptests.rs` | Tests only: deterministic `proptest` suites covering `document::codec`, `search`, `diff`, `highlight`, `markdown_preview`, `multi_cursor`, and `edit_history` invariants. |
| `examples/engine_spike.rs` + `examples/engine_spike/` | Standalone prototype spike (ADR-0012, not linked into `lightpad.exe`): RAII memory-mapped piece table (`piece_table.rs`), DirectWrite + GDI-interop BiDi renderer (`dwrite_render.rs`), `imm32.dll` CJK IME wiring, minimal hand-written COM UIA `ITextProvider` / `ITextRangeProvider` (`uia_text.rs`), headless `--benchmark` CLI, and unit tests. |
| `build.rs` | Embeds manifest, version metadata, app icon (`#1`), and 15 document icons (`#101`–`#115`) into `lightpad.exe`. |
| `scripts/generate-file-icons.py` | Deterministic Pillow/NumPy generator for the 15 lossless PNG-compressed multi-resolution `.ico` assets under `assets/icons/`. |
| `scripts/bump-version.mjs` | Synchronizes and checks semantic versions across `Cargo.toml` and `Cargo.lock`. |
| `scripts/generate-release-notes.mjs` | Generates structured Markdown release notes for GitHub Releases. |
| `scripts/cleanup-generated.ps1` | Safely previews and cleans regenerable build caches (`target/`, `dist/`, `.agent/scratch/`, aligned with `.gitignore`). |
| `scripts/capture-screenshots.ps1` | Isolated temporary-`APPDATA` screenshot capture script reproducing all 6 `docs/screenshots/` scenes via `PrintWindow` (refuses to run if a user `lightpad.exe` is running). |
| `BACKLOG.md` | Canonical, git-tracked backlog table (`Active Backlog` and `Completed`) and agent execution contract for `BL-###` items. |
| `docs/BACKLOG_ARCHIVE.md` | Archived completed backlog items (`BL-001`–`BL-137`) rotated out of `BACKLOG.md` via `node scripts/backlog.js archive`. |
| `scripts/backlog.js` | Node CLI (`list`, `add`, `status`, `archive`, `check`) enforcing backlog schema, enums, atomic writes, cross-archive ID uniqueness, and sequential IDs. |
| `test/backlog.test.js` | `node:test` suite verifying `BACKLOG.md` validity and `scripts/backlog.js` lifecycle, filtering, archive, and error checks. |
| `test/release-scripts.test.js` | `node:test` suite verifying `scripts/bump-version.mjs` and `scripts/generate-release-notes.mjs`. |

## Key Build & Test Invariants

- **Do not enable `panic = "abort"` in `[profile.release]`:** `format::catch_panic` (`src/format.rs`) relies on stack unwinding (`std::panic::catch_unwind`) to isolate panics from third-party formatters/parsers.
- **Win32/RichEdit test serialization:** Tests that create windows or touch the clipboard must run through `serialize_richedit_tests()` / `test_turn::Turn` (`src/test_turn.rs`, acquiring `Local\Lightpad.Tests` and restoring clipboard text).
- **Worker wait timeout:** `worker::QUICK` (`src/window/worker.rs`) is `20 s` under `cfg(test)` and `150 ms` in production.
- **Backlog archive:** Historical closed items live in `docs/BACKLOG_ARCHIVE.md` so `BACKLOG.md` stays compact; `scripts/backlog.js add` and `check` automatically validate IDs across both files.
