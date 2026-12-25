# Lightpad Architecture

## Overview & Design Principles

Lightpad is a native Windows text editor written in Rust that compiles into a single portable executable (`lightpad.exe`) with no installer or external runtime dependencies.

- **Native Win32 + RichEdit**: Uses Win32 windowing, GDI double-buffered custom chrome, and Windows Rich Edit (`Msftedit.dll`) for Unicode editing, IME, clipboard, selection, and undo. A tab preserves its underlying RichEdit HWND when detached or moved between windows, along with its per-tab Find/Replace state (`TabSearchState`).
- **Multi-Cursor & Side-by-Side Markdown Preview**: Layered directly on RichEdit via an in-process UTF-16 multi-cursor model + GDI overlay + TOM `BeginEditCollection` atomic undo (`src/multi_cursor.rs`), and a side-by-side read-only RichEdit Markdown preview (`src/markdown_preview.rs`) powered by `pulldown-cmark` streaming themed RTF (`EM_STREAMIN` + `SF_RTF`) with no embedded browser runtime.
- **Single-Instance Multi-Window UX**: Launching additional files hands command-line paths to the running instance via a single-instance mutex and `WM_COPYDATA`, opening them as tabs in the active window.
- **Bounded Memory & Responsive UI**: Files up to 8 MiB open in RichEdit (64M UTF-16 code units / 128 MiB buffer limit, syntax highlighting up to 512 KiB, optional live parse validation up to 1 MiB, Markdown preview up to 2 MiB); larger files open instantly in a read-only 256 KiB paged viewer with full-file regex boundary context and exact `map_raw_range_to_utf16` jump mapping. Search streams in O(1) extra memory, bounds Find All results to 2,000 hits stamped with `doc_revision`, pre-bounds Replace All output against `EDIT_LIMIT`, and tracks async work via `active_requests` cancellation IDs.
- **Cached Editor Line Index & Atomic Multi-Cursor Clipboard**: `src/editor.rs` maintains a `LineIndex` that a typed key updates in place and other edits rebuild on demand (reused across zoom/width/scroll/paint/navigation), so an ordinary key never reads the whole document, colours only the text on screen (ADR-0008), supplies the line count (`EM_GETLINECOUNT` would lay out the whole document, seconds in a large one with emoji), and guards multi-cursor cut/paste against clipboard failures without losing text or selection state.
- **Reliable Hot Exit & Recovery**: `src/session.rs` and `src/window/session_flow.rs` back up unsaved work from one background writer (`Checkpoint::write` flushes the drafts, then `session.json`, and only then prunes drafts nothing refers to), restore tabs lazily (`Mode::Unloaded`, `Window::ensure_loaded`), quarantine corrupt/unsupported manifests (`SessionLoad` + `quarantine_manifest`), track non-mutating close attempts (`CloseAttempt`), keep format-on-save atomic, and coordinate update restarts cleanly with `AfterSave::RestartUpdate` / `UpdateRecoveryFailed`.
- **Slow Disks Don't Freeze the Window**: Restored tabs, pages, disk checks and format on save run on threads (`Worker::run` in `src/window/worker.rs`). The UI waits 150 ms at most; later results arrive as a `Job` (ADR-0009).
- **Screen Readers**: `src/accessibility.rs` answers UI Automation from a description of the painted parts, never from the app itself (ADR-0010).
- **Plain-Text Defaults & Zero-Admin OS Integration**: New tabs default to `Plain Text` / `Untitled.txt` with quiet chrome (`show_language` hides top-bar language/format controls for plain buffers) and opt-in `live_diagnostics` (persisted atomically in `settings.json`). Settings, Hot Exit drafts, and Windows file-type associations stay strictly per-user (`%APPDATA%\Lightpad` and `HKEY_CURRENT_USER`).
- **Verified Self-Updates**: Background and on-demand updates fetch `latest.json` over HTTPS via WinHTTP and verify SHA-256 checksums via Windows CNG (`BCrypt`) before swapping the executable.

## Component Architecture

```mermaid
flowchart TB
    subgraph Entry["Entry & Orchestration"]
        Main["src/main.rs (WinMain entry, old-binary cleanup)"]
        Window["src/window.rs (App and Window state, messages, layout, actions, request-ID jobs, saving)"]
        WinParts["src/window/: tabs, panes, menus, dialogs, search_ui, session_flow (methods of App and Window by feature)"]
    end

    subgraph UI["UI Chrome & Editor"]
        Chrome["src/chrome.rs (GDI chrome, quiet top bar, distraction-free, banners, gutter, status segments)"]
        Access["src/accessibility.rs (UI Automation for the painted parts)"]
        Drop["src/ole_drop.rs (Plain text and files only, for drops and pastes)"]
        Commands["src/commands.rs (Command table: labels, shortcuts, scopes)"]
        Editor["src/editor.rs (RichEdit wrapper, cached LineIndex, multi-cursor/box overlay, visual aids, RTF preview)"]
        EditOps["src/edit_ops.rs (Line tools, indent/auto-indent, natural sort, reverse, comments, triple-click)"]
        MultiCursor["src/multi_cursor.rs (VS Code-style Ctrl+D, vertical cursors & column/box selection)"]
        MdPreview["src/markdown_preview.rs (pulldown-cmark to themed RTF, links, heading targets, anchors)"]
        Picker["src/picker.rs (Fuzzy matcher, Command Palette, Quick Switch Tab, Markdown/JSON outline)"]
        Diff["src/diff.rs (Bounded Myers line diff with unique-line fallback)"]
    end

    subgraph Pipeline["Document Pipeline"]
        Doc["src/document.rs (Encodings incl. Windows-1252, EOL, TextStats, 256 KiB paged LargeFile & regex scan)"]
        Fmt["src/format.rs (Conservative formatters & async diagnostics)"]
        Hl["src/highlight.rs (Lexer & UTF-16 highlight spans)"]
        Search["src/search.rs (O(1) streaming find, find_all_bounded, replace_all_bounded)"]
    end

    subgraph Persistence["Persistence, OS Integration & Updates"]
        Settings["src/settings.rs (Atomic settings.json, live_diagnostics, recent files, theme)"]
        Session["src/session.rs (Two-phase Hot Exit drafts, SessionLoad, manifest quarantine)"]
        Shell["src/shell_assoc.rs (HKCU ProgIDs, OpenWithProgids, Default Apps, context menu, path healing)"]
        Res["build.rs + assets/icons/ (Embedded app icon #1 & 15 file icons #101..#115)"]
        Update["src/update.rs (WinHTTP GitHub Releases + CNG SHA-256 self-updater)"]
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
| `src/main.rs` | Application entry point; cleans up `.old` update artifacts and starts `window::run()`. |
| `src/window.rs` | The core of the window layer: the `App`, `Window`, `Job` and `ModalTask` types, the message loop and `window_message`, layout and painting, `App::action` (which hands longer commands to `actions.rs`) and shortcuts, one helper after every edit (`App::text_changed`), starting background jobs with request-ID cancellation (`active_requests`), saving with atomic format-on-save, live validation, the Markdown preview, external file change checks on `WM_ACTIVATE`, cross-tab navigation history (`NavHistory`), and keyboard focus for banner buttons (`F6`). The files in `src/window/` hold the rest of the same `App` and `Window` methods, grouped by feature. |
| `src/window/actions.rs` | The menu and keyboard commands that take more than a few lines, one method each. |
| `src/window/messages.rs` | The larger window messages: mouse buttons, `WM_COMMAND`, cursor, context menu and dropped files. |
| `src/window/jobs.rs` | What the UI thread does with the results of other threads (`finish_opened`, `finish_searched`, …). |
| `src/window/flows.rs` | Tasks that show a dialog or a menu (`ModalTask`): saving, closing, updates. The app is borrowed only in between. |
| `src/window/worker.rs` | `Worker`: runs slow work on a thread and waits briefly for the result (ADR-0009). |
| `src/window/describe.rs` | Describes the painted parts for `accessibility.rs`, and presses them for screen readers. |
| `src/window/tabs.rs` | `Tab` and its `Mode`: opening and reloading files, lazy loading (`Mode::Unloaded`, `ensure_loaded`), the paged viewer's pages, closing and reopening, and moving or detaching tabs. |
| `src/window/panes.rs` | The second pane (`SplitMode`): the split editor (`SplitEditor` mirrors one document in a clone, `TwoTabs` shows two; the focused pane's tab is the active tab, see ADR-0006), tab comparison (`Compare`, with tinted lines and `F7`/`Shift+F7`; the result is cached by tab, `edit_seq` and page, and large texts are compared on a worker), and following a growing file (`Follow`; a small file is reloaded into the paged viewer for it, `Tab::small_view`). |
| `src/window/search_ui.rs` | The find, replace and go-to panel, per-tab search state (`TabSearchState`: `doc_revision`-stamped hits, in-selection bounds, bounded input histories), live search, find in all tabs, and the results list. |
| `src/window/session_flow.rs` | Single-instance handoff, taking over the session when the instance that kept it is gone, session checkpoints and restore, the recovery banner, non-mutating close tracking (`CloseAttempt`), session backup at sign-out (`end_session_message`), and update restarts. |
| `src/window/menus.rs` | Building and showing the menu bar and context menus (`Popup`, `App::build_menu`), and moving between open menus by hovering. |
| `src/window/dialogs.rs` | Message boxes behind the `ModalUi` trait, the update, recovery and picker dialogs, the file dialog, and the click-through `Lightpad.Toast` copy confirmation. |
| `src/window/tests.rs` | Tests of the window layer. They create real windows and RichEdit controls. |
| `src/test_turn.rs` | Tests only: one test at a time uses windows, across processes, and the clipboard text is put back afterwards. |
| `src/accessibility.rs` | The UI Automation provider: COM tables written by hand, a shared description per window, and announcements (ADR-0010). |
| `src/ole_drop.rs` | The `IRichEditOleCallback` of each editor. It accepts plain text only and passes dropped files to the window. Dropped text that needs the exact undo history is inserted by `editor.rs` after the drop (ADR-0011). |
| `src/commands.rs` | The one table of commands: menu and palette labels, shortcuts and where they work. The shortcut text is parsed at compile time, so the key shown is the key matched. `App::build_menu` lays out the menus. |
| `src/chrome.rs` | Double-buffered GDI rendering and hit testing for menu bar, quiet top bar (`show_language`), distraction-free mode (`F11`), tab strip with per-language chips & pin indicators, Conflict / ExternalChanged / RecoveryFailed / LargeView banners (also drawn in distraction-free mode; `banner_buttons` is the one list for painting, clicks and keys), a tab strip that scrolls only to reveal the active tab, the high-contrast palette (`contrast`, ADR-0007), line-number gutter, draggable split divider, clickable status bar segments (`StatusInfo`, `StatusEncoding`, `StatusEol`, `StatusZoom`), and copy-toast pill layout/painting. |
| `src/editor.rs` | RichEdit (`Msftedit.dll`) control management, `WM_CONTEXTMENU` forwarding, undo/redo/selection/clipboard capability queries, plain-text loading (`EM_STREAMIN` with `SF_TEXT`), replacement of only the changed span as one undo step (`replace_text`) and its mirror into the split clone (`mirror`), Compare line tints painted as an overlay, `LineIndex` cache (updated in place for typed keys, dropped for other edits; without wrap RichEdit counts the lines), syntax colouring of the visible text through TOM (`colour_visible`, queued from `WM_PAINT`), multi-cursor & column/box selection (`Alt+drag` / `Alt+Shift+Arrow`) overlay painting, visual aids (matching brackets + `Ctrl+Shift+\`, debounced selection occurrences, visible whitespace markers, current-line highlight band), bounded/failure-safe multi-cursor clipboard cut/paste (`WM_APP_CLIPBOARD_FAILED`) and `WM_CLEAR`, TOM edit-collection dispatch, RTF Markdown preview streaming & heading scroll, UTF-16 helpers, DPI-aware font sizing, zoom, and theme application. |
| `src/edit_history.rs` | Exact undo history (steps of changed text, typing groups, caret positions) that replaces RichEdit's while a line of over 48,000 UTF-16 units and characters that join are involved, or from the first accent, U+FE0F or similar character that would make RichEdit forget its undo steps. `Recording` in `src/editor.rs` records every edit, and `handle_history` answers the undo messages (ADR-0011). |
| `src/edit_ops.rs` | Text transformations (duplicate/delete/insert/select/move lines, `Tab`/`Shift+Tab` indent/outdent, auto-indent continuation, alphabetical & natural sort, reverse, remove empty/duplicate lines, case conversion, comment toggling, delimiter triple-click). |
| `src/multi_cursor.rs` | Pure UTF-16 multi-cursor selection, occurrence matching (`Ctrl+D`, `Ctrl+Shift+L`, `Ctrl+K Ctrl+D`, `Ctrl+U`), vertical cursor placement (`Ctrl+Alt+Up/Down`), rectangular box selection, auto-indented Enter, movement, and multi-line paste model. |
| `src/markdown_preview.rs` | Converts Markdown via `pulldown-cmark` into themed RTF (native tables, shaded code/quote cards, rules, task lists) with exact UTF-16 link ranges, `#heading` targets, and scroll anchors (bounded at `MAX_PREVIEW_BYTES` = 2 MiB). |
| `src/picker.rs` | Fuzzy subsequence scoring (`fuzzy_score` / `filter_items`), duplicate-filename tab disambiguation, and Markdown heading + streaming JSON/JSONC structure outline extraction (`extract_outline`). |
| `src/diff.rs` | Pure in-memory line diff: prefix/suffix trimming, then Myers over line hashes, bounded to 1,000 edits and 4M steps. Past that it aligns on lines that occur once on each side, and what is still too different becomes one changed block. Gives the line bands to tint and the hunks to step through; rows are not aligned. |
| `src/document.rs` | Encoding (`UTF-8`, `UTF-8 BOM`, `UTF-16 LE/BE`, `Windows-1252` with `WIN1252_HIGH` & lossy counting, `ISO-8859-1`), structural XML/HTML/CSS declaration sniffing across the 8 MiB threshold, `probe_open_failure` (legacy single-byte & BOM-less UTF-16 hints), `open_with_preferred_encoding` (BOM-safe reload/restore retention), EOL (`CRLF`, `LF`, `CR`) detection/preservation, conservative `Language` detection, zero-allocation `TextStats`, and paged 256 KiB `LargeFile` reader (> 8 MiB) with honest `U+FFFD` / `had_invalid_utf8` flagging, exact unencodable query rejection, single-byte forward paging, full-file regex boundary context (`scan_regex_chunks`), exact `map_raw_range_to_utf16` jump mapping, and `follow` for growing files. Saving copies the target's metadata to a flushed temporary file and renames it over the target, or writes hard-linked files in place (ADR-0005). `Stamp` detects outside changes; `FileFormat` remembers mixed line endings, a missing BOM and text altered by loading. |
| `src/format.rs` | Conservative formatters (Markdown, JSON, XML, HTML, CSS, JS/TS) and live parse validation diagnostics, run on a thread with a 64 MiB stack so deep nesting or a parser panic can't take the app down (`isolated`). |
| `src/highlight.rs` | Fast single-pass tokenizer producing merged UTF-16 color spans (documents up to 512 KiB, any number of spans). |
| `src/search.rs` | Streaming O(1)-memory literal/regex/multi-line/Unicode whole-word search (`for_each_match`), range-bounded in-selection search/replace, 2,000-row capped `find_all_bounded`, pre-bounded `replace_all_bounded` checked against `EDIT_LIMIT`, and UTF-16 offset conversion helpers. |
| `src/settings.rs` | Atomic `settings.json` persistence via `session::atomic_write`, `live_diagnostics` toggle (default `false`), recent files (each window merges only the settings it changed), and Windows light/dark theme detection. |
| `src/session.rs` | Hot Exit persistence (drafts, then `session.json`, then pruning, each flushed), persisted `disk_encoding`, `pinned` and `canonical` path per tab, monotonic `new_draft_id`, `SessionLoad` status classification, `list_draft_ids`, and `quarantine_manifest` (`session.recovered-backup.json`). |
| `src/shell_assoc.rs` | Zero-admin `HKCU` file-type registration (15 `Lightpad.<type>` ProgIDs), `DefaultIcon` mapping, Explorer context menu toggle, Default Apps launch, Reveal in Explorer (`SHOpenFolderAndSelectItems` on its own thread), and moved-EXE healing. |
| `src/update.rs` | Stable/Preview GitHub Releases feed polling via WinHTTP, SemVer comparison, SHA-256 verification via Windows CNG, and atomic self-replacement. |
| `build.rs` | Embeds manifest, version metadata, app icon (`#1`), and 15 document icons (`#101`–`#115`) into `lightpad.exe`. |
| `scripts/generate-file-icons.py` | Deterministic Pillow/NumPy generator for the 15 multi-resolution `.ico` assets under `assets/icons/`. |
| `scripts/bump-version.mjs` | Synchronizes and checks semantic versions across `Cargo.toml` and `Cargo.lock`. |
| `scripts/generate-release-notes.mjs` | Generates structured Markdown release notes for GitHub Releases. |
| `scripts/cleanup-generated.ps1` | Safely previews and cleans regenerable build caches (`target/`, `dist/`, `.agent/scratch/`, aligned with `.gitignore`). |
| `BACKLOG.md` | Canonical, git-tracked backlog table (`Active Backlog` and `Completed`) and agent execution contract for `BL-###` items. |
| `scripts/backlog.js` | Node CLI (`list`, `add`, `status`, `check`) enforcing backlog schema, enums, atomic writes, and sequential IDs. |
| `test/backlog.test.js` | `node:test` suite verifying `BACKLOG.md` validity and `scripts/backlog.js` lifecycle, filtering, and error checks. |
