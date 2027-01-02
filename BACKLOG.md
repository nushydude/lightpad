# Project Backlog

Canonical, git-tracked backlog for deferred enhancements, performance work, bug fixes, tech debt, and cleanups. Record new backlog items here (or via `node scripts/backlog.js add`) instead of creating standalone backlog markdown files.

## Conventions

- **Priority:** `P0` (critical), `P1` (high), `P2` (medium), `P3` (low / structural)
- **Category:** `perf`, `ux`, `cleanup`, `bug`, `feature`, `arch`
- **Area:** Lightpad module or tooling scope:
  - `window`: `src/main.rs`, `src/window.rs`, `src/window/` (entry point, single-instance handoff, window/tab lifecycle, commands, async job dispatch)
  - `chrome`: `src/chrome.rs` + `src/chrome/` (GDI chrome, top bar, tab strip, banners, gutter, split divider, status bar)
  - `editor`: `src/editor.rs` + `src/editor/`, `src/edit_history.rs`, `src/edit_ops.rs`, `src/multi_cursor.rs`, `src/ole_drop.rs` (RichEdit wrapper, line index cache, exact history, multi-cursor, edit operations, OLE drops)
  - `preview`: `src/markdown_preview.rs` + `src/markdown_preview/` (side-by-side RTF Markdown preview)
  - `document`: `src/document.rs` + `src/document/`, `src/format.rs`, `src/highlight.rs`, `src/diff.rs`, `src/picker.rs` (encodings, EOL, large-file viewer, formatting, diagnostics, syntax highlighting, diff, outline)
  - `search`: `src/search.rs` (streaming find, bounded Find All, Replace All)
  - `persistence`: `src/settings.rs`, `src/session.rs` (`settings.json`, Hot Exit drafts, manifest quarantine)
  - `shell`: `src/shell_assoc.rs`, `build.rs`, `assets/icons/` (per-user HKCU file associations, Explorer integration, embedded icons)
  - `update`: `src/update.rs` + `src/update/` (GitHub Releases polling, SHA-256 verification, self-update)
  - `scripts`: `scripts/` (versioning, cleanup, icon generation, backlog CLI)
  - `release`: `.github/workflows/` (CI and release pipelines)
  - `docs`: `README.md`, `AGENTS.md`, `BACKLOG.md`, `docs/BACKLOG_ARCHIVE.md`, `docs/ARCHITECTURE.md`, `docs/adr/`, `docs/screenshots/`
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
   - Clean regenerable caches once idle with `powershell -NoProfile -ExecutionPolicy Bypass -File scripts/cleanup-generated.ps1` and `-Apply` (keeps `target/debug` warm; pass `-Full` for full `target/` reclaim).
6. **Log discoveries:** Record any newly discovered out-of-scope bugs, cleanups, or follow-ups via `node scripts/backlog.js add ...` instead of expanding the current scope or creating standalone backlog docs.

## Active Backlog

| ID | Priority | Category | Area | Effort | Status | Title | Ref / Notes |
|---|---|---|---|---|---|---|---|
| BL-112 | P3 | perf | editor | M | open | Shorten loading and splitting large emoji documents | Measured, release build without LTO, text dense in joined emoji: 2 MB loads in 4.9 s and splits in 7.0 s; 7 MB loads in 20.6 s and splits in 24.3 s. The time is RichEdit streaming the text in (EM_STREAMIN) on the UI thread. Left by BL-087. |
| BL-116 | P3 | bug | editor | S | open | Keep undo history when an input method or a drag between panes brings the first accent | Left by BL-086: WM_IME_COMPOSITION does not say what it brings, and taking over the steps during a composition or a drag is not safe. record_message and take_drop in src/editor/history.rs. Audit angle: intercept WM_IME_STARTCOMPOSITION before composition begins, and replace IN_MOUSE with DRAG_SOURCE HWND so cross-pane drags defer through INSERT_DROPPED. |
| BL-117 | P3 | perf | editor | M | open | Load wrapped text with a long stretch without spaces quickly | Found in BL-115: with word wrap, 'abcd ef❤️gh', 10,000 units of 'a,' and then 100K units of prose in one line take 15 s to load and about 5 s per Backspace (release build without LTO); stretches of 2,000 or 50,000 units load in 0.1 s. The time is spent in RichEdit. load in src/editor.rs and set_view in src/editor/sync.rs. Audit angle: wrap load in RedrawEventGuard + TOM Freeze, apply default ink before streaming, defer wrap until layout width is set, and add editor::load_utf16 for sync_clone. |
| BL-162 | P3 | arch | window | M | open | Split oversized test/prod files (editor/tests, document/tests, window/tabs, window.rs), group Window/Tab god-struct fields, replace use super::*, and add RAII TestHost + panic-safe test helpers | [Wave 4] src/editor/tests.rs, src/document/tests.rs, src/window/tabs.rs, src/window.rs, src/window/tests/mod.rs |
| BL-163 | P3 | arch | editor | M | open | Standalone DirectWrite + Memory-Mapped Piece-Table prototype spike proving 100 MB <10 ms open/edit, 120+ FPS render, CJK IME + BiDi, and UIA ITextProvider | [Wave 4] examples/engine_spike.rs, docs/adr/ |

## Completed

| ID | Priority | Category | Area | Effort | Status | Title | Closed / Notes |
|---|---|---|---|---|---|---|---|
| BL-161 | P2 | feature | persistence | M | done | Add native Preferences dialog (font family, tab width), persist visual aids and multi-monitor window position, and support lightpad.portable mode | 2027-01-02: Native ModalDialog Preferences (Ctrl+, font family, tab width, visual aids, theme, diagnostics), persisted visual aids & multi-monitor window placement, lightpad.portable data/ mode |
| BL-160 | P2 | feature | editor | S | done | Add zero-chrome Command-Palette transforms (strip ANSI codes, Base64/URL encode-decode, JSON/YAML, timestamp/JWT peek) | 2027-01-02: Added 9 zero-chrome Command-Palette transforms (Strip ANSI, Base64/URL encode-decode, JSON<->YAML, Timestamp/JWT peek with unverified-signature notice), zero new crates |
| BL-158 | P2 | feature | document | M | done | Expand Document Outline (Ctrl+Shift+O) to Rust, JS/TS, Python, TOML, YAML, CSS, and SQL and fix lexer edge cases | 2027-01-02: Expanded Document Outline (Ctrl+Shift+O) to Rust, JS/TS, Python, TOML, YAML, CSS, and SQL using shared single-pass highlight scanners; fixed multi-language lexer edge cases |
| BL-156 | P2 | feature | search | M | done | Add Live Log / Line Filter (Grep View) with click-to-jump back and backward search in large paged files | 2027-01-02: Streaming Line Filter / Grep View (Ctrl+Shift+G & exclude-matching) into Results drawer with click-to-jump back, plus chunked LargeFile::find_prev_with_progress backward search |
| BL-155 | P2 | feature | editor | M | done | Add viewport Find-match highlights, scrollbar match/diff/error tick marks, and inline diagnostic error underlines with hover tooltips | 2027-01-02: Viewport Find-match highlights (bounded & HC outlines), DPI-scaled right-edge tick rail (Find/Compare/errors), inline diagnostic squiggle underlines + native hover tooltips |
| BL-159 | P2 | feature | search | M | done | Add lightweight parallel Find in Folder into Results drawer plus Ctrl+C copy and (in selection) header clarity | 2027-01-02: Bounded-parallel recursive Find in Folder (Ctrl+Shift+H) streamed into Results drawer, Ctrl+C copy of selected Results rows, and (in selection) header clarity |
| BL-157 | P2 | feature | window | M | done | Upgrade Compare mode with word/char-level inline diff highlights, ignore-whitespace toggle, instant summary, and hunk alignment | 2027-01-02: Bounded word/char inline diff highlights (HC underline), DiffOptions ignore-whitespace toggle, instant DiffSummary counts, and hunk alignment on F7/Shift+F7 |
| BL-154 | P2 | ux | window | M | done | Fix Ctrl+Wheel zoom sync, external-change check on tab switch, Save As .txt language reset, Close Other/Right Cancel abort, Follow manual-turn cancel, exe-derived Applications key, and command/menu/palette consistency | 2027-01-02: Ctrl+Wheel zoom sync across panes/preview/chrome, tab-switch external-change check, Save As .txt/ext language reset, CloseTabBatch cancel abort, Follow manual-turn cancel, exe-derived Applications key, command/menu/palette consistency |
| BL-153 | P2 | ux | chrome | M | done | Fix High Contrast hover/open-menu visibility, responsive top-bar pills, narrow Find bar layout, Lines && Text label, dead paging/restore Cancel buttons, ModalDialog DPI/minimized sizing, UIA gaps, and picker/dialog keyboard nav | 2027-01-02: HC hover/open-menu highlight colors, responsive top-bar pills, narrow Find bar layout, Lines && Text escaping, cancellable Progress banners, ModalDialog DPI/minimized sizing, UIA properties, picker keyboard nav |
| BL-152 | P2 | perf | document | M | done | Move tempfile to dev-dependencies, align dprint crates with per-dep opt-level=s, compress embedded .ico assets, and stream document::io::save | 2027-01-02: RAII TempFile + moved tempfile to dev-dependencies (runtime crates 266->260, no rustix), BufWriter streaming save, release dep opt-level=s (exe 11.22->8.67 MiB, .text 8.35->6.12 MiB), lossless PNG .ico compression (.rsrc 464->321 KiB) |
| BL-151 | P2 | perf | chrome | S | done | Use targeted status/gutter/chrome InvalidateRect, short-circuit UIA rebuild when no clients listen, move heal_registration_if_moved off startup UI thread, defer changelog fetch, and replace 8s update sleep thread with a timer | 2027-01-02: Targeted InvalidateRect helpers + rcPaint clipping + direct-DC gutter fallback, chrome::Tab::pinned stack prefix, UIA UiaClientsAreListening short-circuit, off-UI-thread heal_registration_if_moved, deferred single-pass changelog enrichment, STARTUP_UPDATE_TIMER |
| BL-150 | P1 | perf | document | M | done | Persistent 64 MiB-stack ValidationWorker with reused ArenaPool, ASCII CI fast-path/cached CompiledQuery, fix 2x large-file wrap scan and page re-read, drop duplicate View raw_text, and bound Worker/poll_followed threads | 2027-01-02: Persistent 64 MiB-stack ValidationWorker reusing ParserArenas, ASCII CI literal fast-path + cached CompiledQuery, zero-clone replace_all, bounded LargeFile wrap scan + page_with_match, Option raw_text (kept in Follow mode), bounded WorkerPool (4 threads) |
| BL-149 | P1 | perf | window | M | done | Implement LRU background tab hibernation (4-6 hot live tabs), clear split_clone when hidden, lazily create split_clone/preview, cap closed_tabs bytes, and stream unloaded tabs in Find in All Tabs | 2027-01-02: LRU background tab hibernation (5 hot tabs, 60s idle, HIBERNATE_TIMER), lazy split_clone/preview HWNDs with clear_split_clone, closed_tabs caps (16 / 512 KiB / 2 MiB), streaming unloaded find_all_tabs |
| BL-148 | P1 | perf | editor | M | done | Fix bracket_pair_at 262 KB read per caret move, viewport-center occurrences_of, eliminate O(N^2) unit_at and per-pixel Alt+drag copies, feed Change deltas to History, and reduce WM_PAINT churn | 2027-01-02: 2-unit bracket_pair_at probe, viewport-centered occurrences_of, read_line_slice + LineIndex box drag, exact Change delta History feeding (with trim+align) + prepend trim, HC brush hoist + Ink ViewportKey zoom cache; fixed test-only HELD_KEYS TLS teardown |
| BL-145 | P1 | bug | search | M | done | Preserve LargeMatch length and clamp page-spanning matches, guard replace_next against EDIT_LIMIT, clear stale in_selection, fix regex end-of-selection match, and preserve diff prefix/suffix on Myers fallback | 2027-01-02: Preserved LargeMatch byte/utf16 lengths (incl. MatchTarget::Large byte_len jump wiring) with page-spanning clamp, guarded replace_next against EDIT_LIMIT, cleared stale in_selection, fixed regex end-anchor at selection end, and trimmed common prefix/suffix on Myers fallback |
| BL-141 | P1 | bug | editor | M | done | Fix IME exact-History sealing, WM_CAPTURECHANGED box-drag release, nested RedrawEventGuard, safe with_state wrapper, move_lines bounds, and ole_drop COM refcounting | 2027-01-02: Sealed exact History on IME/mousedown/killfocus, added WM_CAPTURECHANGED handling, refcounted RedrawEventGuard, completed full with_state migration (removed subclass_state), clamped move_lines/cursor ops, and AtomicU32 COM refcounting in ole_drop |
| BL-147 | P2 | arch | scripts | M | done | Add automated isolated-APPDATA README screenshot capture script for all 6 docs/screenshots scenes | 2027-01-02: Added isolated-APPDATA scripts/capture-screenshots.ps1 for all 6 docs/screenshots scenes; AST/ListScenes/DryRun verified (GUI capture skipped while user Lightpad.exe PID 2116 is running) |
| BL-146 | P1 | arch | document | M | done | Add proptest property/fuzz suite for codecs, search, diff, highlight, markdown preview cp invariant, multi-cursor, and edit history | 2027-01-02: Added pinned proptest 1.11.0 (MSRV 1.86) and 18 deterministic property tests across codec, search, diff, highlight, markdown_preview, multi_cursor, and edit_history |
| BL-144 | P1 | bug | preview | S | done | Fix blockquote H1 RTF table corruption, linked images in tables, non-ASCII/percent-encoded heading links, inline code control chars, and >2 MiB preview notice | 2027-01-02: Fixed blockquote H1 RTF table corruption, linked images in tables, non-ASCII/percent-encoded heading links, inline code control sanitization, and >2 MiB preview paused notice |
| BL-143 | P1 | bug | document | M | done | Fix BOM underflow and open_large_file short read, write_in_place bare paths, with_encoding no_bom leak, Win1252 NUL rejection, validate_xml root check, and HTML void-tag pretty slice | 2027-01-02: Fixed BOM underflow and open_large_file short read, bare-path parent_dir in write_in_place, with_encoding no_bom leak, Win1252/NUL checks, validate_xml single-root check, and HTML5 void-tag pretty slice |
| BL-142 | P1 | bug | window | M | done | Fix Scope::OutsideInputs editing from Preview/Results, unowned instance handoff hijack, tab-reorder Split/Compare & pin bugs, Restore-session conflict wipe, and takeover duplicate paths | 2027-01-02: Fixed Scope::OutsideInputs from Preview/Results, delayed notify_hwnd title claim until owned, clamped pinned tab reorder preserving split_left, preserved unbacked-up manifests, and deduped takeover paths |
| BL-140 | P1 | bug | update | M | done | Fix updater relaunch .old cleanup race, post-swap restart state, SemVer URL validation, and manual redirect validation with streaming download | 2027-01-02: Moved cleanup_old_binary behind owned mutex with retry, added pending_relaunch_exe post-swap flow, strict SemVer 2.0.0 validation, manual redirect policy checks, and streaming SHA-256 download |
| BL-139 | P1 | bug | window | M | done | Harden worker panic guards, settings.json sync_all and AV rename retries, and add panic/SEH crash logger with emergency flush | 2027-01-02: Added Worker CompletionGuard/Panicked/Late, atomic_write sync_all + AV rename retries + corrupt settings backup, and panic/SEH crash logger with emergency draft flush |
| BL-138 | P0 | bug | window | S | done | Fix ValidationWorker shutdown deadlock, Window GDI drop-before-DestroyWindow UAF, and WM_ENDSESSION skipping save_settings | 2027-01-02: Fixed ValidationWorker drop lost-wakeup, Window GDI drop-after-DestroyWindow UAF (WM_NCDESTROY), and unconditional WM_ENDSESSION save_settings |

Archived completed items (`BL-001`–`BL-137`) live in [docs/BACKLOG_ARCHIVE.md](docs/BACKLOG_ARCHIVE.md). Use `node scripts/backlog.js archive` to rotate closed items out of `BACKLOG.md`.
