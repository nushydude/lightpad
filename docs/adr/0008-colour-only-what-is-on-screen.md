# 0008. Colour Only What Is on Screen

- **Status**: Accepted
- **Date**: 2026-12-22

## Context

After each typing pause the whole document was coloured again. Finding the colours takes 1-3 ms for 100 KB of Rust, but applying them froze the window for 0.25 to 1 second (BL-049). RichEdit's cost per coloured run grows with the number of runs it already holds, so a faster way to apply them to the whole document did not help.

## Decision

- Each editor keeps its colour spans, and applies only those on screen plus up to one screen on each side, through one TOM text range. The selection, scroll position, undo history and modified flag are not touched.
- `WM_PAINT` checks whether what it shows is coloured and starts a short timer if not. That covers scrolling, jumps, resizing, zoom and wrap.
- Typed keys shift the stored spans. After any other edit, colouring waits for new spans.
- A hidden editor stays hidden: painting is only paused and resumed on a visible control.

## Alternatives Considered

- **Colouring only what changed**: the first pass and theme changes would still colour everything.
- **Colouring the whole document in slices**: total work grows faster than the document, and each slice gets slower.

## Consequences

- The worst pause after typing in a 100 KB Rust file went from about 250 ms or more to a few milliseconds, and the limit of 12,000 spans is gone.
- A jump far away can show plain text for a frame or two.
- Very dense text, such as minified JSON on a large screen, takes 35 to 105 ms to colour.
