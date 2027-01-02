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

## Completed

| ID | Priority | Category | Area | Effort | Status | Title | Closed / Notes |
|---|---|---|---|---|---|---|---|
| BL-162 | P3 | arch | window | M | done | Split oversized test/prod files (editor/tests, document/tests, window/tabs, window.rs), group Window/Tab god-struct fields, replace use super::*, and add RAII TestHost + panic-safe test helpers | 2027-01-02: Split editor/tests.rs (9 files), document/tests.rs (6 files), window/tabs.rs (21 lines + 7 files), window.rs (239 lines + 5 files); grouped Tab (3) & Window/App (7) sub-structs; zero use super::*; wildcards; RAII TestHost/TestEdit/CellGuard/HeldKeysGuard + unwind-safe cleanup; 516/516 + 8/8 parity |
| BL-163 | P3 | arch | editor | M | done | Standalone DirectWrite + Memory-Mapped Piece-Table prototype spike proving 100 MB <10 ms open/edit, 120+ FPS render, CJK IME + BiDi, and UIA ITextProvider | 2027-01-02: Standalone DirectWrite + mmap Piece-Table + CJK IME + UIA ITextProvider spike (examples/engine_spike.rs) and ADR-0012 (Proposed); 100 MiB open 6.46-8.25 ms, edits <=0.005 ms, cold render 302-490 FPS |
| BL-117 | P3 | perf | editor | M | done | Load wrapped text with a long stretch without spaces quickly | 2027-01-02: Deferred SET_TARGET word wrap until client_width > 0 with TomFreezeGuard + default ink before stream + editor::load_utf16 |
| BL-116 | P3 | bug | editor | S | done | Keep undo history when an input method or a drag between panes brings the first accent | 2027-01-02: Intercept WM_IME_STARTCOMPOSITION to keep exact undo from first accent and replace IN_MOUSE with DRAG_SOURCE HWND so cross-pane drags defer via INSERT_DROPPED |
| BL-112 | P3 | perf | editor | M | done | Shorten loading and splitting large emoji documents | 2027-01-02: TomFreezeGuard + RedrawEventGuard, default ink before EM_STREAMIN, deferred wrap layout, and direct editor::load_utf16 for sync_clone |

Archived completed items (`BL-001`–`BL-137`) live in [docs/BACKLOG_ARCHIVE.md](docs/BACKLOG_ARCHIVE.md). Use `node scripts/backlog.js archive` to rotate closed items out of `BACKLOG.md`.
