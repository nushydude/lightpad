# 0006. Split Editor as a Mirror, and the Focused Pane as Active Tab

- **Status**: Accepted
- **Date**: 2026-12-22

## Context

RichEdit cannot show one document in two controls. The split view used a second control that copied its whole text in both directions, which could overwrite the document with stale or blank text (BL-043). Commands always acted on the left document, whichever pane had the focus (BL-048).

## Decision

- The second pane is a mirror: it keeps no undo history, and only the changed span is copied, from the pane that was edited to the other one.
- `App::text_changed` runs after every edit, whoever made it, and is the only place that updates the mirror.
- The tab in the focused pane is the active tab, so every command follows the focus without knowing about splits.
- Edits replace only the changed span, as one undo step with the caret restored. RichEdit moves the ends of a range out of joined characters, so the span grows until both ends are safe, and the result is checked.

## Alternatives Considered

- **A read-only second pane**: safe, but takes away the point of the split.
- **A second document model shared by both controls**: would replace RichEdit's undo and selection, far beyond this problem.

## Consequences

- Undo is shared, and each key typed in the mirror is its own undo step (BL-085).
- RichEdit forgets its undo steps at the first accent or emoji that joins its neighbour. ADR-0011 describes how they are kept (BL-086).
