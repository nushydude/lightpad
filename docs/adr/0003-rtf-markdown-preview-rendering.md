# 0003. RTF Streaming for Native Side-by-Side Markdown Preview

- **Status**: Accepted
- **Date**: 2026-12-13

## Context

The initial side-by-side Markdown preview introduced in [ADR-0002](0002-multi-cursor-markdown-preview-and-per-tab-search.md) populated a read-only `RICHEDIT50W` control using plain text (`EM_SETTEXTEX`) followed by `EM_SETCHARFORMAT` (`SCF_ALL` and `SCF_SELECTION` with `CFM_FACE` set to `"Segoe UI"` / `"Consolas"` and `bCharSet = 0`) and `EM_SETPARAFORMAT`.

In practice on Windows `Msftedit.dll` (`RICHEDIT50W`), this produced several visual defects:

1. **Missing-glyph tofu rectangles (`▯`)**: Applying `CFM_FACE` after inserting text overrides RichEdit's automatic font fallback (`IMF_AUTOFONT`), breaking emojis (e.g. `🔄`, `🏦`, `🏠`, `💳`), checkboxes, and box-drawing glyphs.
2. **ASCII-art tables & rules**: Rendering tables with monospace `┌─┬─┐` characters and horizontal rules with `"─".repeat(48)` stripped inline Markdown formatting inside cells, broke wrapping in narrow splits, and looked unpolished.
3. **Static 50/50 split and unsupported `#heading` links**: Users could not resize the preview pane or click in-document `#heading` anchor links.

## Decision

1. **Stream themed RTF via `EM_STREAMIN` (`SF_RTF`) (`src/markdown_preview.rs`, `src/editor.rs`)**:
   - Emit RTF directly from `pulldown-cmark` events with Light and Dark color tables harmonized with `src/chrome.rs` (`Palette::LIGHT` / `Palette::DARK`) and `\fcharset1` (`DEFAULT_CHARSET`) so `RICHEDIT50W` preserves automatic Unicode/emoji font binding.
   - Replace `EM_SETCHARFORMAT(CFM_FACE)` loops with a single `CFM_LINK`-only pass over recorded link ranges, preserving automatic font fallback across all runs.
   - Use `#[repr(C, packed(4))]` on `EditStream` (`EDITSTREAM` in `Richedit.h` uses 4-byte packing: 20 bytes on 64-bit Windows).
2. **RichEdit RTF layout invariants**:
   - Render tables as genuine RTF tables (`\trowd` / `\cell` / `\row`) with proportional column widths computed from `content_twips`, inline cell formatting, column alignment (`\ql`/`\qc`/`\qr`), header shading, and subtle zebra striping.
   - Render H1 bottom dividers, horizontal rules (`---`), blockquotes (left accent border + tinted background), and fenced code blocks (bordered shaded card with optional language header) as 1-cell RTF tables with unwanted edges explicitly set to zero-width background-matched borders (`\brdrs\brdrw0\brdrcf<bg>`) because `RICHEDIT50W` ignores standalone paragraph `\brdrb` and draws default borders otherwise.
   - Keep `\sb0` on paragraphs containing inline code (`\highlightN`) and place vertical spacing on preceding paragraphs or 1-pt spacer paragraphs so inline code pills never bleed upward into `\sb`.
   - Maintain an exact UTF-16 `cp` cursor in `markdown_preview::Writer` (`+2` on `\trowd`, `+1` on `\cell`, `+2` on `\row`, `+1` per `\par`/`\tab`/`\line`/UTF-16 unit) so `EN_LINK`, scroll sync anchors, and `#heading` scroll targets match RichEdit's internal offsets without post-hoc text scanning.
3. **Interactive Split & In-Document Anchors (`src/chrome.rs`, `src/window.rs`)**:
   - Make the divider between editor and preview draggable (`0.2..=0.8` ratio, `IDC_SIZEWE` hover cursor, double-click to reset to 50/50) and re-render width-dependent tables/cards when pane width, DPI, or zoom changes.
   - Resolve `#heading` links via GitHub-style deduplicated slugs (`HeadingTarget`) and `editor::scroll_preview_to`.

## Alternatives Considered

- **Embedding WebView2 / HTML rendering**: Still rejected because it introduces external WebView2 runtime dependency or binary bloat, breaking Lightpad's single portable `.exe` design.
- **Continuing with `EM_SETTEXTEX` + `EM_SETCHARFORMAT` with per-glyph font detection**: Rejected because it still cannot produce native bordered tables, shaded cards, or crisp horizontal rules in `RICHEDIT50W`.

## Consequences

- **Positive**: Crisp native tables with inline formatting, zero tofu boxes on emojis/symbols, clean light/dark code and blockquote cards, exact clickable links inside tables, `#heading` navigation, and resizable side-by-side split without adding any external dependencies.
- **Trade-offs**: RTF emitter must track `RICHEDIT50W`'s exact delimiter `cp` offsets (`+2` row start, `+1` cell, `+2` row end) and avoid nesting `\trowd` inside `\intbl` (handled by closing an open blockquote card before emitting a nested table/code block/rule).
