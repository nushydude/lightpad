# 0002. Multi-Cursor Editing, Side-by-Side Markdown Preview, and Per-Tab Search State

- **Status**: Accepted
- **Date**: 2026-12-13

## Context

Three editor-ergonomics improvements were requested on top of Lightpad's single-executable Win32 + RichEdit (`Msftedit.dll`) architecture:

1. **VS Code-style `Ctrl+D` multi-cursor editing** instead of line duplication on `Ctrl+D`.
2. **Side-by-side live Markdown preview** without bundling a heavy browser engine or breaking Lightpad's portable single-EXE design.
3. **Per-tab Find/Replace state** so each open document keeps independent Find/Replace UI visibility, query, replacement, search options, and single-tab Find All results, while newly opened files always start with the Find UI hidden.

## Decision

1. **Multi-Cursor Overlay & TOM `BeginEditCollection` (`src/multi_cursor.rs`, `src/editor.rs`)**:
   - Keep a pure UTF-16 multi-cursor model (`Cursors`, `Sel`, `Op`) in `src/multi_cursor.rs` covering `Ctrl+D` (word select + whole-word/case-sensitive next match, or case-insensitive when starting from a selection), `Ctrl+K Ctrl+D` (skip), `Ctrl+Shift+L` (select all occurrences), `Ctrl+U` (undo last cursor), `Esc`/click collapse, horizontal/Home/End movement, and line-count-matched multi-cursor paste.
   - Mirror the primary selection in RichEdit's native selection while painting secondary selections and carets via `AlphaBlend`/`FillRect` in `WM_PAINT` on the editor subclass.
   - Apply multi-cursor edits inside `ITextDocument::BeginEditCollection` / `EndEditCollection` so a single `Ctrl+Z` reverts all cursor edits together.
   - Rebind **Duplicate line / selection** to `Shift+Alt+Down` while freeing `Ctrl+D` for `AddNextOccurrence`.

2. **Side-by-Side Read-Only RichEdit Markdown Preview (`src/markdown_preview.rs`, `src/editor.rs`, `src/window.rs`)**:
   - Toggle via `Ctrl+K V` or **View → Markdown preview (side by side)** (persisted in `settings.json`, displayed only when the active tab is an editable Markdown document).
   - Parse Markdown with `pulldown-cmark` (`--no-default-features`, tables, strikethrough, task lists, YAML metadata blocks) into RichEdit plain text plus `CHARFORMAT2W` spans, `PARAFORMAT2` indents/spacing, clickable `EN_LINK` ranges (handling `http(s):`, `mailto:`, and relative file paths), and monotonic source-to-preview `Anchor` points for scroll sync.
   - Pause live preview above `MAX_PREVIEW_BYTES` (2 MiB) to keep typing responsive.

3. **Per-Tab Search State Backed by Shared Window Controls (`src/window.rs`)**:
   - Store `TabSearchState` (`panel`, `query`, `replacement`, `match_case`, `use_regex`, `multiline`, `anchor`, `results`) directly on each `Tab`, and track `cross_tab_results` separately on `Window` for `Find in all open tabs…`.
   - Continue using one set of shared Win32 `Controls` per `Window` rather than allocating child HWNDs per tab, synchronizing via `save_active_search_ui()` and `load_active_search_ui()` keyed by `loaded_search_tab: Option<u64>` and guarded against re-entrant `EN_CHANGE` notifications with `syncing_search_ui: bool`.
   - Leave `Panel::GoTo` sharing `controls.query` visually without overwriting the tab's saved `TabSearchState::query`, and reset `TabSearchState` when reusing the initial blank tab to open a file.

## Alternatives Considered

- **Single-selection jump for `Ctrl+D`**: Rejected because it does not support simultaneous multi-cursor typing, deletion, and paste.
- **WebView2 / embedded HTML engine for Markdown preview**: Rejected because it requires external runtime availability or large dependencies and breaks Lightpad's lightweight native GDI/RichEdit footprint.
- **Per-tab Win32 Find/Replace child HWNDs**: Rejected because multiplying child controls across dozens of tabs adds HWND overhead and complicates tab detach/move across windows; `TabSearchState` travels cleanly with `Tab` across `move_tab` and `detach`.

## Consequences

- **Positive**: Preserves Lightpad's single portable `.exe`, keeps multi-cursor undo atomic, keeps tab detachment/reattachment lossless for both editor text and Find/Replace state, and isolates `multi_cursor` and `markdown_preview` as pure testable Rust modules.
- **Trade-offs**: RichEdit preview supports formatted text, boxes/tables, and links rather than arbitrary HTML/CSS or inline raster images; `Ctrl+K` introduces a lightweight two-key chord prefix (`chord_pending`) for `Ctrl+K Ctrl+D` and `Ctrl+K V`.
