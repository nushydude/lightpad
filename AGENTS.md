# LightPad Agent Contract

This file defines repository hygiene, documentation Definition of Done (DoD), and build-artifact cleanup rules for coding agents working on `lightpad`.

## Definition of Done (DoD) & PR Documentation

Before completing any feature, architectural change, or opening a PR, review and update affected documentation:

- **`README.md`**: Update user-facing features, menus, shortcuts, limits, and build/verify commands whenever behavior changes.
- **README Screenshots (`docs/screenshots/`)**: Whenever user-facing UI, chrome, layout, banners, dialogs, or visual features change, capture or refresh the affected screenshots in `docs/screenshots/` using an isolated temporary `APPDATA` (so personal settings/sessions are untouched), visually inspect every image, and update `README.md` to showcase new features.
- **Architecture & Diagrams (`docs/ARCHITECTURE.md`)**: Update module boundaries, dataflows, OS integrations, and Mermaid architecture diagrams whenever structure, components, or system integrations change.
- **Architecture Decision Records (`docs/adr/`)**: Add a new numbered ADR (or supersede an existing one) for notable architectural, UX, packaging, or OS-integration decisions. See `docs/adr/README.md` for the index and template.
- **PR Summary**: Explicitly note in the PR description/summary which README sections, screenshots, ADRs, and architecture diagrams were updated (or confirm why none were affected).

## Backlog Management

- Record deferred enhancements, audit findings, bug fixes, tech debt, and cleanups in [`BACKLOG.md`](BACKLOG.md) via `node scripts/backlog.js add` rather than creating standalone backlog documents. Historical closed items (`BL-001`–`BL-137`) are archived in [`docs/BACKLOG_ARCHIVE.md`](docs/BACKLOG_ARCHIVE.md) via `node scripts/backlog.js archive`.
- When implementing a `BL-###` item, follow the **Agent Execution Contract** in [`BACKLOG.md`](BACKLOG.md): inspect `Ref / Notes` and `docs/ARCHITECTURE.md`, mark `in-progress` before editing, verify with the relevant checks, close via `node scripts/backlog.js status BL-NNN done --note "..."`, and validate with `node scripts/backlog.js check`.

## Build and Disposable Cache Hygiene

- After a completed build, test, release, or validation task, clean disposable release/staging artifacts (`target/release/`, `dist/`, `.agent/scratch/`) once no `cargo`, build, or test process is using that checkout. Keep `target/debug/` warm between routine tasks to preserve incremental Rust compilation.
- Preview eligible generated caches first:

  ```powershell
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts/cleanup-generated.ps1
  ```

- Once verified and idle, apply cleanup to remove the allowlisted caches:

  ```powershell
  powershell -NoProfile -ExecutionPolicy Bypass -File scripts/cleanup-generated.ps1 -Apply
  ```

- Pass `-Full` only for an explicit full disk reclaim or worktree retirement (removes all of `target/`, including `target/debug/`).
- Use `-AllWorktrees` only when performing a requested repository-wide cleanup and all other worktree builds/tests are stopped.
- Do not delete whole worktrees, commits, `.git`, `.codex`, `.agent/runtime`, source files, application data, `C:\Apps\lightpad.exe`, or unrelated global temp folders as part of cache cleanup.
- Do not commit, push, or modify branches without explicit user authorization.
