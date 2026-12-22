# Project Backlog

Canonical, git-tracked backlog for deferred enhancements, performance work, bug fixes, tech debt, and cleanups. Record new backlog items here (or via `node scripts/backlog.js add`) instead of creating standalone backlog markdown files.

## Conventions

- **Priority:** `P0` (critical), `P1` (high), `P2` (medium), `P3` (low / structural)
- **Category:** `perf`, `ux`, `cleanup`, `bug`, `feature`, `arch`
- **Area:** Lightpad module or tooling scope:
  - `window`: `src/main.rs`, `src/window.rs`, `src/window/` (entry point, single-instance handoff, window/tab lifecycle, commands, async job dispatch)
  - `chrome`: `src/chrome.rs` (GDI chrome, top bar, tab strip, banners, gutter, split divider, status bar)
  - `editor`: `src/editor.rs`, `src/edit_ops.rs`, `src/multi_cursor.rs` (RichEdit wrapper, line index cache, multi-cursor, edit operations)
  - `preview`: `src/markdown_preview.rs` (side-by-side RTF Markdown preview)
  - `document`: `src/document.rs`, `src/format.rs`, `src/highlight.rs` (encodings, EOL, large-file viewer, formatting, diagnostics, syntax highlighting)
  - `search`: `src/search.rs` (streaming find, bounded Find All, Replace All)
  - `persistence`: `src/settings.rs`, `src/session.rs` (`settings.json`, Hot Exit drafts, manifest quarantine)
  - `shell`: `src/shell_assoc.rs`, `build.rs`, `assets/icons/` (per-user HKCU file associations, Explorer integration, embedded icons)
  - `update`: `src/update.rs` (GitHub Releases polling, SHA-256 verification, self-update)
  - `scripts`: `scripts/` (versioning, cleanup, icon generation, backlog CLI)
  - `release`: `.github/workflows/` (CI and release pipelines)
  - `docs`: `README.md`, `AGENTS.md`, `BACKLOG.md`, `docs/ARCHITECTURE.md`, `docs/adr/`, `docs/screenshots/`
- **Effort:** `S` (< half day), `M` (1-2 days), `L` (multi-day; split before implementing)
- **Status:** `open`, `in-progress`, `blocked`, `done`, `wontfix`

```powershell
node scripts/backlog.js list --priority P1
node scripts/backlog.js add --title "..." --priority P2 --category perf --area editor --effort S --ref "src/editor.rs"
node scripts/backlog.js status BL-001 done --note "Shipped in ..."
node scripts/backlog.js check
```

## Agent Execution Contract

Follow this lifecycle whenever asked to work one or more `BL-###` items:

1. **Select & scope:** Pick the requested `BL-###` ID (or the highest-priority `open` item via `node scripts/backlog.js list --priority P1`). Read the item's `Ref / Notes`, [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), and the relevant [docs/adr/](docs/adr/README.md) and `src/` files.
2. **Claim before editing:** Mark the item in progress (`node scripts/backlog.js status BL-NNN in-progress`). Keep one item (or one tightly coupled small batch) per change. Split `L`-effort items into smaller `S`/`M` items via `node scripts/backlog.js add` before coding.
3. **Hard guardrails:**
   - Preserve unrelated working-tree changes; never run destructive git resets or broad deletes.
   - Keep settings, Hot Exit drafts, and Windows file-type associations strictly per-user (`%APPDATA%\Lightpad` and `HKEY_CURRENT_USER`); isolate UI/screenshot/session tests with a temporary `APPDATA`.
   - Never delete whole worktrees, commits, `.git`, `.codex`, `.agent/runtime`, source files, application data, `C:\Apps\lightpad.exe`, or unrelated global temp folders.
   - Do not commit, push, or modify branches without explicit user authorization.
4. **Implement & verify:** Add or update focused unit/regression tests alongside the change and run Lightpad's verification gates:
   - `node scripts/bump-version.mjs --check`
   - `node scripts/backlog.js check` (and `node --test test/backlog.test.js` if backlog tooling changed)
   - `cargo fmt --all -- --check`
   - `cargo clippy --locked --all-targets -- -D warnings`
   - `cargo test --locked`
   - `cargo build --release --locked` (when release build verification is needed)
5. **Close, DoD docs, & cleanup:**
   - Mark the item closed in `BACKLOG.md` with `node scripts/backlog.js status BL-NNN done --note "<short outcome>"` (or `blocked --note "<reason>"` if blocked on user input).
   - Satisfy the Definition of Done in [AGENTS.md](AGENTS.md) (`README.md`, `docs/screenshots/` if user-facing UI changed, `docs/ARCHITECTURE.md`, and `docs/adr/` if a notable architectural/UX decision was made).
   - Run `node scripts/backlog.js check`.
   - Clean regenerable caches once idle with `powershell -NoProfile -ExecutionPolicy Bypass -File scripts/cleanup-generated.ps1` and `-Apply`.
6. **Log discoveries:** Record any newly discovered out-of-scope bugs, cleanups, or follow-ups via `node scripts/backlog.js add ...` instead of expanding the current scope or creating standalone backlog docs.

## Active Backlog

| ID | Priority | Category | Area | Effort | Status | Title | Ref / Notes |
|---|---|---|---|---|---|---|---|
| BL-081 | P2 | perf | window | M | open | Keep format on save from blocking the window | Format on save runs on the UI thread, and twice for Windows-1252 and Latin-1 files (check_save_encoding, then save_to_path_with_policy in src/window.rs). 1,200 nested JS arrays take 5.3 s. |
| BL-073 | P3 | cleanup | window | S | open | Stop tests racing on the system clipboard | aud001_reopened_untitled_undo_redo_cut_paste_and_periodic_checkpoint failed once when several test runs shared the clipboard; cargo test also overwrites the developer's clipboard. |
| BL-074 | P3 | perf | search | S | open | Avoid rescanning for the missing newline form in paged multi-line search | From code: find_earliest (src/document.rs) searches the chunk again for the absent CRLF or LF form after every match, quadratic within a chunk when matches are dense. Seen: a needle ending in a newline on a 9.6 MB CRLF file ran over 5 minutes in a debug build. |
| BL-075 | P3 | bug | document | S | open | Show unpaired surrogates lossily in paged UTF-16 files | From code: decode_large_slice (src/document.rs) fails the page and aborts regex search on one unpaired surrogate, while invalid UTF-8 is shown lossily. |
| BL-077 | P3 | bug | editor | S | open | Reject rich text and image drops into the editor | From code: RichEdit handles OLE drops itself (editor::create), so dragged rich text or images can still bring formatting or objects in. Needs ES_NOOLEDRAGDROP or an OLE callback. |
| BL-079 | P3 | bug | editor | S | open | Keep all cursors on Ctrl+Shift+V | From code: classify_clipboard_cmd (src/editor.rs) requires no Shift, so Ctrl+Shift+V with several cursors collapses to one. |
| BL-080 | P3 | cleanup | window | S | open | Let a failing window test report its message | A panicking test that still holds an App aborts the whole run with a thread-local storage error, hiding the assertion. |
| BL-082 | P3 | bug | persistence | S | open | Take over the session when the first instance has gone | From code: acquire_or_handoff decides ownership once. If the old instance takes over 500 ms to exit, a quick relaunch runs without restore or backups for its whole life. |
| BL-083 | P3 | perf | window | S | open | Keep external change checks off the UI thread | From code: Tab::check_disk reads file metadata when a window is activated, so an active tab on a dead share can stall. It could also refresh a missing or stale Tab.canonical. |
| BL-084 | P3 | bug | persistence | S | open | Do not report saved work as an unrestored draft | From code: a crash within about 5 s of saving a file or closing an Untitled tab makes the next start say 1 saved draft couldn't be restored, although nothing was lost. |
| BL-085 | P3 | ux | editor | S | open | Group typing in the split clone into fewer undo steps | Each key typed in the right pane of a split document is one undo step in the shared history, which holds 256 steps, so older steps are pushed out sooner. |
| BL-086 | P3 | bug | editor | M | open | Keep undo history at the first accent or emoji | RichEdit limit, also in v0.12.0: the first combining mark, joined emoji, Thai or Hebrew text in a tab drops the undo steps before it. After that, selecting in lines over 64K units fails. editor.rs join_unrecorded keeps only that edit itself exact for Replace All and transforms; paste and typing are not covered. |
| BL-087 | P3 | perf | editor | M | open | Avoid the first-edit stall in large emoji documents | Measured in-process: 3.3 to 3.9 s for the first edit in a 7 MB document full of emoji. Opening a split on 7.5 MB also takes about 1.2 s. |
| BL-088 | P3 | perf | window | M | open | Load restored tabs off the UI thread | Measured: a tab on an unreachable share blocks the window about 21 s the first time it is shown, also at start if it is the active tab. The first Find in All Tabs also reads every unread tab at once. See Window::ensure_loaded. |
| BL-089 | P3 | ux | window | S | open | Offer a way out when a draft can't be read | Reproduced: with a damaged draft and a good file on disk, the tab shows only the error. Answering Yes to the save prompt does nothing; opening the file needs giving up the draft first. Nothing is lost silently. |
| BL-090 | P3 | feature | document | M | open | Follow small log files too | Follow end of file works only in the paged viewer, so not for logs under 8 MiB. |
| BL-091 | P3 | perf | window | M | open | Read pages off the UI thread | From code: page turns, Go To and search jumps read the disk in show_page on the UI thread and can stall on a dead share. |
| BL-092 | P3 | ux | chrome | L | open | Add UI Automation support | Split from BL-068. Tabs, menus and banners are painted, so screen readers see nothing; the F6 focus on banner buttons is painted too. |
| BL-093 | P3 | ux | chrome | S | open | Show notices in distraction-free mode | The status bar is hidden in F11, so notices, including how to leave the mode, are never seen. |
| BL-094 | P3 | bug | window | S | open | Do not save automatic wrap as a setting | From code: opening a file with very long lines turns wrap on for the window and the next save stores that as the user's choice. |
| BL-095 | P3 | ux | window | S | open | Say so when Reveal in Explorer fails | From code: nothing happens and nothing is said if the file was deleted or renamed. shell_assoc.rs reveal_in_explorer. |
| BL-096 | P3 | ux | editor | S | open | Use system colours for editor overlays in high contrast | Compare tints, occurrences, brackets and the current line keep fixed blended colours in high contrast. editor.rs overlay painting; chrome::contrast(). |
| BL-097 | P3 | bug | editor | S | open | Restore the exact caret when undoing a line command from the second pane | From BL-065: after Ctrl+/ in the clone, undo puts the caret at the start of the changed span, not at its old column. |
| BL-098 | P3 | bug | scripts | S | open | Make tests that fake held keys independent of real input | Found: SetKeyboardState is reset by real keyboard or focus activity, so tests such as shift_enter_inserts_an_ordinary_line_break fail now and then, and a failed RichEdit test then ends the process with an access violation. See also BL-073. |
| BL-099 | P3 | perf | window | S | open | Colour undo and redo without recolouring plain documents | From code: Window::restore_default_ink recolours a whole plain-text document on every undo and redo. Not measured on large files. |
| BL-106 | P3 | bug | chrome | S | open | Paint the whole gap between panes | Seen in screenshots, also in v0.11: only 1 px of the 5 px divider is painted, so the rest keeps old pixels after a theme change. chrome.rs draws view.divider; fill preview_divider_rect first. |
| BL-107 | P3 | cleanup | chrome | S | open | Match the declared Rust version to the code | From code: Cargo.toml says rust-version 1.86, but chrome.rs uses a let chain (if info_hovered && let Some(r)), which needs 1.88. Nest the two ifs or raise rust-version. |
| BL-108 | P3 | cleanup | window | L | open | Break up the longest functions in window.rs | Left by BL-071, which moved code only: App::action (1,104 lines), finish_jobs (646), execute_modal_task (579) and window_message (499). This changes code, so split it by function. |
| BL-109 | P3 | bug | editor | L | open | Undo and redo exactly in lines over 48K units with emoji | RichEdit's own undo loses its place there, in v0.12.0 too. The first undo of most Lightpad commands is now right, without the old caret position; joining lines into such a row (Minify JSON), redo, a second undo, undo after turning wrap off, undo of plain typing (from tests) and undo of inserting over 48K units with an emoji (wrap on, or caret at the end) can still give wrong text or do nothing. Wrapping during edit and undo fixed most cases but took 13 s at 300K units. See apply_diff in src/editor.rs. |
| BL-110 | P3 | bug | search | S | open | Count every match of a regex in paged files | Seen, also in v0.12.0: "[^"]*" finds 339,622 of 339,624 strings in a 9 MB file, so a match at a chunk edge is probably paired wrongly. scan_regex_chunks in src/document.rs. |
| BL-111 | P3 | perf | editor | S | open | Make Select all occurrences linear | Measured, debug build, also in v0.12.0: Ctrl+Shift+L on a letter takes 38, 93 and 300 ms at 25, 50 and 100 KB. |

## Completed

| ID | Priority | Category | Area | Effort | Status | Title | Closed / Notes |
|---|---|---|---|---|---|---|---|
| BL-071 | P3 | cleanup | window | L | done | Split window.rs into focused modules | 2026-12-22: Split into src/window/ by BL-100 to BL-105, moving code only; window.rs is 7,376 lines. The long functions left are BL-108. |
| BL-105 | P3 | cleanup | window | M | done | Move tabs, paging and comparison to window/tabs.rs and window/panes.rs | 2026-12-22: Moved code only. src/window/tabs.rs and panes.rs, 2,222 lines. |
| BL-104 | P3 | cleanup | window | M | done | Move session and close flows to window/session_flow.rs | 2026-12-22: Moved code only. src/window/session_flow.rs, 1,345 lines. |
| BL-103 | P3 | cleanup | window | M | done | Move search UI to window/search_ui.rs | 2026-12-22: Moved code only. src/window/search_ui.rs, 1,573 lines. |
| BL-102 | P3 | cleanup | window | S | done | Move menus to window/menus.rs | 2026-12-22: Moved code only. src/window/menus.rs, 887 lines. |
| BL-101 | P3 | cleanup | window | S | done | Move window dialogs to window/dialogs.rs | 2026-12-22: Moved code only. src/window/dialogs.rs, 1,597 lines. |
| BL-100 | P3 | cleanup | window | S | done | Move window tests to window/tests.rs | 2026-12-22: Moved code only. 7,045 lines in src/window/tests.rs. |
| BL-076 | P2 | arch | window | M | done | Drive menus, palette and shortcuts from one command table | 2026-12-22: src/commands.rs is the one table for labels, shortcuts and scopes. |
| BL-050 | P1 | perf | editor | S | done | Stop copying the whole document on every keystroke | 2026-12-22: No whole-document read per key. Live: 1.9 ms per key at 7.5 MB, was about 37 ms. |
| BL-049 | P1 | perf | editor | M | done | Highlight only changed or visible text | 2026-12-22: Only what is on screen is coloured. Live: worst stall after typing in a 100 KB .rs file 3 ms. |
| BL-067 | P2 | feature | document | M | done | Follow a growing log file (tail mode) | 2026-12-22: View > Follow end of file; F5 keeps the page; a log that grows while opening opens. |
| BL-066 | P2 | feature | window | M | done | Colour differences in Compare | 2026-12-22: Changed lines are tinted in both panes; bounded Myers, cached. Rows are not aligned. |
| BL-068 | P2 | ux | chrome | M | done | Close keyboard and high-contrast gaps | 2026-12-22: Tab order, Left/Right between menus, F6 for banner buttons, system colours in high contrast. UI Automation is BL-092. |
| BL-064 | P2 | bug | chrome | S | done | Fix ignored fast clicks and the jumping tab strip | 2026-12-22: Fast second clicks count on tab and paging buttons; the strip moves only to reveal the active tab. |
| BL-065 | P2 | bug | window | S | done | Fix small navigation and settings defects | 2026-12-22: Undo in the clone, per-window settings, F11, Ctrl+/ caret and Reveal through the shell API. |
| BL-051 | P1 | perf | window | M | done | Restore tabs lazily and keep tabs whose file is unavailable | 2026-12-22: Tabs are read when first shown; one whose file or draft can't be read stays with a Reload banner. |
| BL-052 | P1 | perf | editor | M | done | Replace only the changed span in transforms, format and Replace All | 2026-12-22: Only the changed span is replaced, as one undo step with the caret restored. |
| BL-048 | P1 | bug | window | M | done | Route commands to the focused split pane | 2026-12-22: The focused pane's tab is the active tab, so every command follows it. |
| BL-043 | P0 | bug | window | M | done | Stop the split view overwriting the document with stale or blank text | 2026-12-22: The clone is a mirror updated from text_changed; Compare never shows it. |
| BL-069 | P2 | arch | window | M | done | Use one text-changed helper | 2026-12-22: App::text_changed is the one post-edit helper. |
| BL-072 | P2 | bug | persistence | S | done | Restore pinned state of tabs | 2026-12-22: Pinned state is applied on restore |
| BL-062 | P2 | perf | window | M | done | Move path comparison and draft writes off the UI thread | 2026-12-22: Canonical path cached per tab; drafts written by one ordered background writer; unchanged drafts are not rewritten on close |
| BL-061 | P2 | bug | persistence | S | done | Harden autosave failure, flushing and second-instance handling | 2026-12-22: Failures show one banner and back off; drafts and manifest are flushed before pruning; an instance without the mutex never touches the session and says its edits are not backed up |
| BL-078 | P2 | bug | editor | S | done | Do not silently change special characters RichEdit cannot hold | 2026-12-22: First save of a file with such characters (also U+FFFD) asks; RichEdit has no route that keeps them |
| BL-063 | P2 | bug | window | S | done | Isolate formatter and lexer panics | 2026-12-22: Third-party parsers run on a 64 MiB-stack thread and panics become ordinary errors; lexers and preview are guarded too. Tens of thousands of nested levels can still overflow |
| BL-060 | P2 | bug | document | S | done | Warn before normalizing mixed line endings | 2026-12-22: Dominant ending chosen, mixed files shown as such and confirmed before the first save; BOM-less UTF-16 stays BOM-less |
| BL-058 | P2 | bug | document | M | done | Preserve file metadata on save | 2026-12-22: Streams, permissions, attributes and creation time are carried onto the renamed file; hard-linked files are rewritten in place with a flushed backup. ReplaceFileW rejected: it breaks hard links and can leave the name missing. EFS, FAT and network shares not tested |
| BL-057 | P1 | bug | editor | S | done | Treat AltGr as text input, not Ctrl+Alt | 2026-12-22: Right Alt that types a character on the current layout is text input; needs a manual check on a Hungarian or Czech layout |
| BL-056 | P1 | bug | editor | S | done | Load documents as plain text only | 2026-12-22: Loads stream plain Unicode text; paste is always plain; Shift+Enter is an ordinary line break; RichEdit formatting keys are ignored |
| BL-047 | P1 | bug | editor | S | done | Fix two crashes on non-ASCII text | 2026-12-22: Both slices now stop on character boundaries |
| BL-042 | P0 | bug | editor | S | done | Fix unreadable plain text in dark theme | 2026-12-22: Text always loads in the theme's ink; theme toggle, split view and undo recolour too |
| BL-059 | P2 | bug | document | S | done | Stop guessing UTF-16 for ASCII files containing a NUL | 2026-12-21: NUL logs no longer guessed as UTF-16; over 8 MiB they open paged with U+FFFD, smaller ones are still refused because RichEdit would truncate them |
| BL-054 | P1 | perf | search | S | done | Fix quadratic regex and whole-word search in paged CRLF files | 2026-12-21: Linear: 9 MB whole-word search 4.64 s to about 0.03 s; Cancel acts between matches |
| BL-053 | P1 | bug | search | S | done | Fix ignore-case search in paged UTF-16 files | 2026-12-21: Carry between chunks is always whole UTF-16 units |
| BL-046 | P1 | bug | document | S | done | Allow saving after Keep Editing or when the file was deleted | 2026-12-21: Keep adopts the disk state the banner warned about; deleted files are recreated; Save As honours only the confirmed state; kept tabs count as unsaved. Saving through a symlink with a deleted target still errors |
| BL-070 | P2 | bug | release | S | done | Repair the weekly advisory gate | 2026-12-21: rustix 1.1.6 and issues: write on the advisory job; permission only provable by a GitHub Actions run |
| BL-055 | P1 | perf | preview | S | done | Fix quadratic Markdown preview rendering | 2026-12-21: Render is linear: 400 KB 1153 ms to about 20 ms; also fixed heading-slug, blank-cell and loose-task-list scans |
| BL-045 | P0 | bug | window | S | done | Save recovery state on Windows shutdown and sign-out | 2026-12-21: WM_QUERYENDSESSION snapshots, or blocks with a reason when edits cannot be saved; real sign-out not tested |
| BL-044 | P0 | bug | persistence | S | done | Keep preserved recovery drafts across launches | 2026-12-21: Every on-disk draft no tab reopened is preserved across launches; recovery banner gained Open Drafts |
| BL-041 | P2 | ux | window | S | done | Switch open root menu automatically when hovering another menu bar item | 2026-12-20: Implemented thread-scoped WH_MSGFILTER hook (MenuHoverHook) and Chrome::top_menu_rects to automatically switch open top-bar menus on pointer hover without interfering with submenus. |
| BL-036 | P3 | feature | window | L | done | Split the editor into two views | 2026-12-20: Completed via BL-039 and BL-040: single-document split view with shared undo and two-tab side-by-side editing. |
| BL-040 | P3 | feature | editor | M | done | Support same-document split view with shared edits and undo | 2026-12-20: Implemented same-document split clone RichEdit with live sync, independent scroll/selection, and shared undo/redo via active tab buffer (Ctrl+\\). |
| BL-039 | P3 | feature | window | M | done | Implement two-pane split editor layout and second-tab view | 2026-12-20: Implemented SplitMode::SplitEditor two-pane layout and two-tab split view (SplitWithTab/CloseSplit) in src/window.rs. |
| BL-032 | P3 | feature | window | L | done | Compare two open tabs side by side | 2026-12-20: Completed via BL-037 and BL-038: in-memory side-by-side tab comparison with F7/Shift+F7 hunk navigation. |
| BL-038 | P3 | feature | window | M | done | Wire side-by-side tab comparison and next/previous diff navigation | 2026-12-20: Wired side-by-side in-memory tab comparison with live diff recalculation and F7/Shift+F7 hunk navigation in src/window.rs. |
| BL-037 | P3 | feature | document | M | done | Implement in-memory line diff engine and side-by-side diff renderer | 2026-12-20: Implemented pure in-memory line diff engine in src/diff.rs with prefix/suffix trimming, interned LCS DP up to 2,000 lines, linear fallback, and unit tests. |
| BL-035 | P3 | feature | chrome | M | done | Pin tabs | 2026-12-20: Added tab pinning persisted in session.json, left-grouped with pin indicator, and protected from Close Other / Close Right |
| BL-034 | P3 | feature | document | M | done | Jump through a document outline | 2026-12-20: Added bounded Markdown heading and streaming JSON/JSONC outline extraction in picker.rs and Ctrl+Shift+O DocumentOutline picker |
| BL-033 | P3 | feature | window | M | done | Navigate back, forward and to the last edit | 2026-12-20: Added bounded 128-entry NavHistory across tabs with Alt+Left/Right, Ctrl+Shift+Backspace last edit, closed-tab skipping, and offset clamping |
| BL-031 | P3 | feature | chrome | M | done | Toggle distraction-free mode | 2026-12-20: Added F11 distraction-free mode in chrome.rs and window.rs hiding nonessential chrome and restoring prior visibility on exit |
| BL-030 | P3 | feature | editor | M | done | Highlight the current line | 2026-12-20: Added subtle theme-aware current-line GDI highlight band toggled via View -> Highlight current line |
| BL-029 | P3 | feature | editor | M | done | Show whitespace markers on demand | 2026-12-20: Added visible-line space/tab GDI markers toggled via View -> Show whitespace without altering text/clipboard |
| BL-028 | P3 | feature | editor | M | done | Highlight other occurrences of selected text | 2026-12-20: Added debounced SEL_OVERLAY_TIMER and capped find_selection_occurrences overlay without modifying Find state or cursors |
| BL-027 | P3 | feature | editor | M | done | Highlight and navigate matching brackets | 2026-12-20: Added bounded find_matching_bracket, GDI pair highlight overlay, and Ctrl+Shift+\\ jump command |
| BL-022 | P2 | feature | window | M | done | Quick switch between open tabs | 2026-12-20: Added Ctrl+P Quick Switch Tab with fuzzy path/filename filtering and duplicate filename disambiguation |
| BL-021 | P2 | feature | window | M | done | Search and run commands from a command palette | 2026-12-20: Added fuzzy picker.rs, native modal picker dialog, and Ctrl+Shift+P Command Palette respecting availability |
| BL-023 | P2 | feature | search | M | done | Limit Find and Replace to a selection | 2026-12-20: Added range-bounded search/replace in search.rs and per-tab ToggleInSelection (Alt+L) preserving and updating bounds |
| BL-010 | P2 | feature | editor | M | done | Add column (box) selection with mouse and keyboard | 2026-12-20: Added Alt+drag and Alt+Shift+Arrow box_select reusing multi-cursor editing, tabs, short lines, word wrap |
| BL-024 | P2 | feature | editor | M | done | Add a cursor above or below | 2026-12-20: Added Cursors::add_cursor_vertical with preferred_col and Ctrl+Alt+Up/Down |
| BL-026 | P2 | feature | editor | M | done | Continue indentation on new lines | 2026-12-20: Carried leading whitespace through single/multi-cursor Enter and insert_blank_line |
| BL-025 | P2 | feature | editor | M | done | Indent and outdent selected lines | 2026-12-20: Added edit_ops::indent_lines and Tab/Shift+Tab IndentLines/OutdentLines preserving selection |
| BL-020 | P2 | feature | search | M | done | Recall Find and Replace history | 2026-12-20: Added bounded 32-entry session find/replace InputHistory with Up/Down arrow recall preserving multiline navigation |
| BL-014 | P2 | feature | search | M | done | Match whole words in Find and Replace | 2026-12-20: Added per-tab whole_word toggle (\\b), Unicode word boundaries in search.rs and paged LargeFile search/replace |
| BL-019 | P2 | feature | editor | S | done | Reverse line order | 2026-12-20: Added edit_ops::reverse_lines preserving final newline state |
| BL-018 | P2 | feature | editor | S | done | Sort lines in natural order | 2026-12-20: Added zero-alloc edit_ops::cmp_natural and sort_lines_natural (Asc/Desc) |
| BL-017 | P2 | feature | editor | S | done | Remove empty lines | 2026-12-20: Added edit_ops::remove_empty_lines preserving whitespace-only lines |
| BL-016 | P2 | feature | window | S | done | Go to line and column | 2026-12-20: Added 1-based line:column parsing and clamped navigation in go_to preserving plain line numbers and paged offsets |
| BL-015 | P2 | feature | search | S | done | Find next occurrence from selection | 2026-12-20: Added FindNextFromSelection (Ctrl+F3) and FindPrevFromSelection (Ctrl+Shift+F3) without opening Find |
| BL-013 | P2 | feature | editor | S | done | Select and expand by whole lines | 2026-12-20: Added edit_ops::select_expand_line and Ctrl+L repeatable whole-line selection |
| BL-012 | P2 | feature | editor | S | done | Insert a blank line above or below | 2026-12-20: Added edit_ops::insert_blank_line and Ctrl+Enter / Ctrl+Shift+Enter preserving Find panel shortcuts |
| BL-011 | P2 | feature | editor | S | done | Delete current or selected lines | 2026-12-20: Added edit_ops::delete_lines / delete_lines_ranges and Ctrl+Shift+K action |
| BL-009 | P2 | bug | document | M | done | Keep a UTF-8 signature out of editable text when reopening as plain UTF-8 | 2026-12-20: Stripped leading EF BB BF when forcing plain Utf8 in forced_encoding_and_bom while preserving interior U+FEFF |
| BL-008 | P2 | bug | search | M | done | Stop paged literal search matching question marks for unencodable queries | 2026-12-20: Stopped LargeFile::encode_single_pattern substituting '?' for unencodable chars and surfaced encoding notice on 0 matches |
| BL-006 | P2 | bug | document | M | done | Avoid silent misdecoding of Windows-1252 punctuation in paged files | 2026-12-20: Removed silent Latin-1 fallback on paged files, flagged had_invalid_utf8 with U+FFFD replacement and Windows-1252 retry notice |
| BL-005 | P2 | bug | document | M | done | Handle declared legacy encodings consistently across the 8 MiB threshold | 2026-12-20: Unified structural XML/HTML/CSS encoding sniffing above and below 8 MiB with BOM/manual override precedence |
| BL-004 | P2 | bug | document | M | done | Allow first open of BOM-less UTF-16 LE and BE text | 2026-12-20: Added BOM-less UTF-16 LE/BE detection and RetryOpenEncoding while rejecting odd-length, malformed surrogates, and binary files |
| BL-002 | P2 | bug | document | M | done | Offer Windows-1252 retry when opening BOM-less text fails UTF-8 validation | 2026-12-20: Added probe_open_failure and RetryOpenEncoding prompt for BOM-less invalid UTF-8 files (Windows-1252 / ISO-8859-1) |
| BL-007 | P1 | bug | persistence | M | done | Retain explicit file encoding on reload and clean session restore | 2026-12-20: Retained disk_encoding on normal reloads and clean/paged session restore, honored changed BOMs, separated missing vs decode failures |
| BL-003 | P1 | bug | document | M | done | Prevent silent character loss on ordinary saves in legacy encodings | 2026-12-20: Checked final staged text on Save/Save As with UTF-8 / lossy / cancel prompt; divergent lossy saves stay dirty |
| BL-001 | P1 | ux | window | S | done | Add editor right-click context menu and copy confirmation toast | 2026-12-18: Added editor/preview right-click context menus (no AI items) and click-through copy confirmation toast for context menu, Edit menu, and Ctrl+C |
