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

Archived completed items (`BL-001`–`BL-137`) live in [docs/BACKLOG_ARCHIVE.md](docs/BACKLOG_ARCHIVE.md). Use `node scripts/backlog.js archive` to rotate closed items out of `BACKLOG.md`.
