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
| BL-112 | P3 | perf | editor | M | open | Shorten loading and splitting large emoji documents | Measured, release build without LTO, text dense in joined emoji: 2 MB loads in 4.9 s and splits in 7.0 s; 7 MB loads in 20.6 s and splits in 24.3 s. The time is RichEdit streaming the text in (EM_STREAMIN) on the UI thread. Left by BL-087. |
| BL-116 | P3 | bug | editor | S | open | Keep undo history when an input method or a drag between panes brings the first accent | Left by BL-086: WM_IME_COMPOSITION does not say what it brings, and taking over the steps during a composition or a drag is not safe. record_message and take_drop in src/editor.rs. |
| BL-117 | P3 | perf | editor | M | open | Load wrapped text with a long stretch without spaces quickly | Found in BL-115: with word wrap, 'abcd ef❤️gh', 10,000 units of 'a,' and then 100K units of prose in one line take 15 s to load and about 5 s per Backspace (release build without LTO); stretches of 2,000 or 50,000 units load in 0.1 s. The time is spent in RichEdit. load and set_view in src/editor.rs. |

## Completed

| ID | Priority | Category | Area | Effort | Status | Title | Closed / Notes |
|---|---|---|---|---|---|---|---|
| BL-137 | P3 | cleanup | window | S | done | Standardize win_idx, tab_idx, and msg parameter naming across src/window | 2027-01-01: Standardized win_idx, tab_idx, and msg: u32 parameter naming across 151 functions in src/window.rs and src/window/*.rs with 0 clippy warnings. |
| BL-136 | P3 | arch | window | S | done | Split search_ui.rs, dialogs.rs, and markdown_preview.rs into focused submodules | 2027-01-01: Split search_ui.rs into search_ui.rs + search_results.rs, dialogs.rs into dialogs.rs + dialogs_custom.rs, and markdown_preview.rs into core + table.rs + tests.rs; decomposed replace_query and show_update_dialog. |
| BL-135 | P3 | arch | window | S | done | Decompose remaining 130-362L functions across window and chrome | 2027-01-01: Decomposed menus::build_menu, window::App::new, window::new_window, session_flow::restore_session, tabs::open_into, save::save_to_path_with_policy, and chrome/paint::draw_tab_strip into focused helpers. |
| BL-134 | P3 | cleanup | window | S | done | Finish RAII TestApp and search-input helper cleanup across window/tests | 2027-01-01: Converted remaining raw App::new/cleanup_app tests to RAII TestApp and replaced raw SetWindowTextW search edits with set_query/set_replacement helpers across src/window/tests/*.rs. |
| BL-133 | P3 | arch | window | M | done | Split window.rs and window/tests.rs with RAII TestApp and update ARCHITECTURE.md | 2027-01-01: Moved split-brain dispatchers into actions/messages/jobs/flows, carved window/{chrome_view,save,validation,input,inspect,paging,handoff}.rs, decomposed shortcut/layout/window_message, split window/tests.rs into 6 domain files with RAII TestApp, and updated docs/ARCHITECTURE.md; verified with cargo fmt, clippy -D warnings, 339/339 tests, and bump-version check. |
| BL-132 | P3 | arch | editor | M | done | Split editor.rs into focused submodules and decompose long editor functions | 2027-01-01: Split src/editor.rs into 10 cohesive submodules (editor/{tom,line_index,ink,sync,history,cursors,overlays,preview,tests}.rs) and decomposed edit_subclass_proc, draw_visual_overlays, handle_multi_cursor, edit_ops::triple_click_range, and edit_ops::toggle_comment; verified with cargo fmt, clippy -D warnings, and 61 editor/edit_ops tests. |
| BL-131 | P3 | arch | document | S | done | Split document.rs into submodules, extract search tests, and decompose long fns | 2027-01-01: Split src/document.rs into document/{codec,io,large,tests}.rs (splitting open_as into open_large_file and open_small_file), extracted src/search_tests.rs from src/search.rs, and decomposed markdown_preview::Writer::start_tag; verified with cargo fmt, clippy -D warnings, and 69 document/search/markdown_preview tests. |
| BL-130 | P3 | arch | chrome | S | done | Split chrome.rs and update.rs into focused submodules | 2027-01-01: Split src/chrome.rs into chrome/{palette,layout,paint,gdi,tests}.rs with decomposed paint/draw/draw_banner helpers, and split src/update.rs into update/{changelog,http}.rs with UrlPolicy and decomposed WinHTTP request helpers; verified with cargo fmt, clippy -D warnings, and chrome/update unit tests. |
| BL-129 | P3 | cleanup | window | S | done | Standardize misleading names, tuples, and EditSubclassState grouping | 2027-01-01: Completed Wave 2 naming and clarity overhaul across editor, edit_history, ole_drop, multi_cursor, and window modules (grouped EditSubclassState into 6 sub-structs, named TextRev/ViewPlace structs, standardized American color spelling, clarified split pane & tab predicate names); verified with cargo fmt, clippy -D warnings, and 339/339 tests. |
| BL-128 | P3 | cleanup | window | M | done | Deduplicate window core and subsystem boilerplate | 2027-01-01: Deduplicated window core & subsystems with Window::tab*/set_notice, WindowFonts, ParseBadge, SaveOutcome::FAILED, Language::default_extension, App::find_tab in jobs/search_ui, zero-clone load_active_search_ui & Cow format_view_slice, ModalDialog helpers, and unified recovery/transform flows; verified fmt/clippy/339 tests |
| BL-127 | P3 | cleanup | editor | M | done | Deduplicate editor Win32/COM/GDI helpers, edit_ops, multi_cursor, and ole_drop | 2027-01-01: Added typed ComPtr/TextDocument, RAII RedrawEventGuard, shared AlphaTinter, Win32 range/scroll/row helpers, zero-alloc safe_boundary, ClipboardCmd, edit_ops splice_range/map_line_block, multi_cursor Sel::move_to/delete_step, and ole_drop StgMediumGuard; verified fmt/clippy/339 tests |
| BL-126 | P3 | cleanup | document | M | done | Deduplicate highlight, format, markdown_preview, document, search, picker, and diff | 2027-01-01: Replaced highlight keyword match with sorted binary-search tables + TokenKind palette + single-pass merge + SIMD scans; unified JSON/XML/HTML formatters, markdown_preview RTF/Utf16Cursor, document Encoding helpers & EncodingHint, search/picker/diff cleanups; verified fmt/clippy/339 tests |
| BL-125 | P3 | cleanup | persistence | S | done | Simplify settings mirror enums, shell_assoc HKCU helpers, accessibility, session, and commands | 2027-01-01: Deleted IndentSetting/ChannelSetting mirror enums, tightened HKCU shell_assoc helpers & file_type! table, added accessibility check_out!/VT_* constants, session helpers, and unsized COMMANDS slice; verified fmt/clippy/339 tests |
| BL-124 | P3 | cleanup | chrome | S | done | Unify chrome banner layout/paint, visit_hits, OffscreenDC, and font helpers | 2027-01-01: Unified chrome banner layout/painting/hit-testing via stack BannerBtn + zero-alloc visit_hits + RAII OffscreenDC + static w!() fonts; verified fmt/clippy/339 tests |
| BL-123 | P3 | cleanup | chrome | S | done | Fold ChromeOptions into View and drop unused View::detail | 2026-12-31: Folded ChromeOptions into View, renamed paint_with to paint, and removed unused View::detail. |
| BL-122 | P3 | cleanup | document | S | done | Share LargeFile literal chunk scanner and remove unused detect_content | 2026-12-31: Unified LargeFile literal search onto scan_literal_chunks + regex_fallback and removed unused cfg(test) Language::detect_content. |
| BL-121 | P3 | cleanup | window | S | done | Deduplicate search completion, selection clamping, and Worker dispatch | 2026-12-31: Shared large-file search completion helpers, clamped_selection_bytes, SearchResults::mark_stale, and routed remaining background wakes through Worker. |
| BL-120 | P3 | cleanup | window | S | done | Deduplicate confirmation flows, tab-picker builders, and editor layout bounds | 2026-12-31: Unified recovery/dirty confirmation flows, zero-clone build_tab_picker, and Window::editor_vertical_bounds(). |
| BL-119 | P3 | cleanup | window | S | done | Deduplicate menu builders and flag helpers | 2026-12-31: Merged encoding submenus, Move tab to window, open-tabs list, language pretty-view reload, and added grayed() in src/window/menus.rs. |
| BL-118 | P3 | cleanup | window | S | done | Unify custom modal dialog scaffolding | 2026-12-31: Unified update, picker, and recovery modal dialogs onto ModalDialog and child-control helpers in src/window/dialogs.rs. |
| BL-115 | P3 | perf | editor | S | done | Speed up Backspace and Delete right next to emoji in very long lines | 2026-12-27: Next to emoji, the key is tried in a hidden control and what went there is removed. RichEdit turned out to be slow only in stretches of 300K units and more without spaces, so it deletes by itself everywhere else, up to ten times faster than since BL-113. Left: BL-117 (slow load). |
| BL-086 | P3 | bug | editor | M | done | Keep undo history at the first accent or emoji | 2026-12-24: Before the first character that changes RichEdit for good, its undo steps move to the exact history (ADR-0011); typing, paste, drops, commands and cursors. Left: BL-116 (input method compositions, drags between panes). |
| BL-114 | P3 | bug | editor | S | done | Undo a mouse drop that makes a very long line with emoji exactly | 2026-12-24: Dropped text that needs the exact history is inserted by the editor after the drop; drags inside the text start the history at mouse-down. Also repairs BL-077, whose drop filter was never installed. Left: drags between split panes. |
| BL-113 | P3 | perf | editor | S | done | Speed up Backspace and Delete in very long lines with emoji | 2026-12-24: Backspace, Delete, Cut and their Ctrl forms in lines over 48K units with emoji go through delete_quickly in src/editor.rs, in both panes. Left: BL-115 (caret right next to an emoji). |
| BL-109 | P3 | bug | editor | L | done | Undo and redo exactly in lines over 48K units with emoji | 2026-12-23: Lines over 48K units with joined characters use an exact history of our own (src/edit_history.rs, ADR-0011): undo and redo restore text and caret for typing, commands, joins, pastes, wrap changes and both panes. Left: BL-113 (slow Backspace), BL-114 (mouse drops). |
| BL-111 | P3 | perf | editor | S | done | Make Select all occurrences linear | 2026-12-23: Select all occurrences is linear. |
| BL-110 | P3 | bug | search | S | done | Count every match of a regex in paged files | 2026-12-23: Regex matches at page edges are all counted in paged files. |
| BL-108 | P3 | cleanup | window | L | done | Break up the longest functions in window.rs | 2026-12-23: Split by function into actions, jobs, flows and messages; window.rs went from about 7,500 to 5,200 lines. |
| BL-107 | P3 | cleanup | chrome | S | done | Match the declared Rust version to the code | 2026-12-23: Declared Rust version and code agree. |
| BL-106 | P3 | bug | chrome | S | done | Paint the whole gap between panes | 2026-12-23: The whole gap between panes is painted. |
| BL-099 | P3 | perf | window | S | done | Colour undo and redo without recolouring plain documents | 2026-12-23: Undo and redo in plain documents skip the recolouring. |
| BL-098 | P3 | bug | scripts | S | done | Make tests that fake held keys independent of real input | 2026-12-23: Key state goes through editor::key_down, which tests can set. |
| BL-097 | P3 | bug | editor | S | done | Restore the exact caret when undoing a line command from the second pane | 2026-12-23: Undo from the second pane restores that pane's caret. |
| BL-096 | P3 | ux | editor | S | done | Use system colours for editor overlays in high contrast | 2026-12-23: Overlays use system colours in high contrast. |
| BL-095 | P3 | ux | window | S | done | Say so when Reveal in Explorer fails | 2026-12-23: A failed Reveal in Explorer shows a notice. |
| BL-094 | P3 | bug | window | S | done | Do not save automatic wrap as a setting | 2026-12-23: Automatic wrap for long lines is no longer saved as the setting. |
| BL-093 | P3 | ux | chrome | S | done | Show notices in distraction-free mode | 2026-12-23: Notices show in distraction-free mode. |
| BL-092 | P3 | ux | chrome | L | done | Add UI Automation support | 2026-12-23: UI Automation provider for tabs, menus, banners and status bar, checked with a real client. ADR-0010. |
| BL-091 | P3 | perf | window | M | done | Read pages off the UI thread | 2026-12-23: Pages are read on a worker. ADR-0009. |
| BL-090 | P3 | feature | document | M | done | Follow small log files too | 2026-12-23: Follow works on files of any size. |
| BL-089 | P3 | ux | window | S | done | Offer a way out when a draft can't be read | 2026-12-23: The banner for an unreadable draft offers Open File. |
| BL-088 | P3 | perf | window | M | done | Load restored tabs off the UI thread | 2026-12-23: Restored tabs load on a worker. ADR-0009. |
| BL-087 | P3 | perf | editor | M | done | Avoid the first-edit stall in large emoji documents | 2026-12-23: The gutter takes its line count from the line index instead of EM_GETLINECOUNT: first edit about 7 ms, was 3.4 s at 2 MB. Load and split time is BL-112. |
| BL-085 | P3 | ux | editor | S | done | Group typing in the split clone into fewer undo steps | 2026-12-23: Consecutive typing in the split clone merges into one undo step. |
| BL-084 | P3 | bug | persistence | S | done | Do not report saved work as an unrestored draft | 2026-12-23: A draft that matches the saved file is no longer reported as unrestored. |
| BL-083 | P3 | perf | window | S | done | Keep external change checks off the UI thread | 2026-12-23: Disk checks run on a worker, waited on for at most 150 ms. ADR-0009. |
| BL-082 | P3 | bug | persistence | S | done | Take over the session when the first instance has gone | 2026-12-23: A running instance takes the session over when its owner has gone. |
| BL-081 | P2 | perf | window | M | done | Keep format on save from blocking the window | 2026-12-23: Formatting and staging a save run on a worker; the UI thread only finishes it. ADR-0009. |
| BL-080 | P3 | cleanup | window | S | done | Let a failing window test report its message | 2026-12-23: A failing window test reports its message; cleanup destroys only Lightpad windows. |
| BL-079 | P3 | bug | editor | S | done | Keep all cursors on Ctrl+Shift+V | 2026-12-23: Ctrl+Shift+V is classified as paste and keeps all cursors. |
| BL-077 | P3 | bug | editor | S | done | Reject rich text and image drops into the editor | 2026-12-23: Editors take only text and file drops (src/ole_drop.rs). |
| BL-075 | P3 | bug | document | S | done | Show unpaired surrogates lossily in paged UTF-16 files | 2026-12-23: Unpaired surrogates show as U+FFFD in paged UTF-16 files, also in the first 64 KB. |
| BL-074 | P3 | perf | search | S | done | Avoid rescanning for the missing newline form in paged multi-line search | 2026-12-23: Paged multi-line search remembers that a newline form is missing and no longer rescans for it. |
| BL-073 | P3 | cleanup | window | S | done | Stop tests racing on the system clipboard | 2026-12-23: Tests that show windows take turns through a named mutex and put the clipboard text back. |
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
