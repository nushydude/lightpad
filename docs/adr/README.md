# Architecture Decision Records (ADRs)

This directory records notable architectural, packaging, UX, and Windows OS-integration decisions for Lightpad.

## Index

| ADR | Title | Status | Date |
| --- | --- | --- | --- |
| [ADR-0001](0001-per-user-file-associations-and-embedded-icons.md) | Per-User File Associations and Embedded File-Type Icons | Accepted | 2026-12-12 |
| [ADR-0002](0002-multi-cursor-markdown-preview-and-per-tab-search.md) | Multi-Cursor Editing, Side-by-Side Markdown Preview, and Per-Tab Search State | Accepted | 2026-12-13 |
| [ADR-0003](0003-rtf-markdown-preview-rendering.md) | RTF Streaming for Native Side-by-Side Markdown Preview | Accepted | 2026-12-13 |
| [ADR-0004](0004-reliability-bounded-performance-and-plain-text-defaults.md) | Reliability, Bounded Performance, and Plain-Text Defaults | Accepted | 2026-12-13 |
| [ADR-0005](0005-saving-by-copying-metadata-and-renaming.md) | Saving by Copying Metadata and Renaming | Accepted | 2026-12-22 |
| [ADR-0006](0006-split-editor-as-a-mirror.md) | Split Editor as a Mirror, and the Focused Pane as Active Tab | Accepted | 2026-12-22 |
| [ADR-0007](0007-system-colours-in-high-contrast.md) | System Colours in High Contrast | Accepted | 2026-12-22 |
| [ADR-0008](0008-colour-only-what-is-on-screen.md) | Colour Only What Is on Screen | Accepted | 2026-12-22 |
| [ADR-0009](0009-slow-disk-work-off-the-ui-thread.md) | Slow Disk Work off the UI Thread | Accepted | 2026-12-23 |
| [ADR-0010](0010-ui-automation-from-a-description.md) | UI Automation from a Description of the Window | Accepted | 2026-12-23 |
| [ADR-0011](0011-own-undo-history-for-very-long-lines.md) | Own Undo History for Very Long Lines with Emoji | Accepted | 2026-12-23 |
| [ADR-0012](0012-directwrite-piece-table-engine-spike.md) | DirectWrite and Memory-Mapped Piece-Table Engine Spike | Proposed | 2027-01-02 |

## Creating a New ADR

1. Copy the template below to `docs/adr/NNNN-short-kebab-title.md` using the next 4-digit number.
2. Add a row to the Index table above.
3. Reference the ADR in your PR summary.

### Template

```markdown
# NNNN. Short Descriptive Title

- **Status**: Proposed | Accepted | Superseded by ADR-XXXX
- **Date**: YYYY-MM-DD

## Context

What problem, constraint, or user need motivates this decision?

## Decision

What approach was chosen, and what key invariants or interfaces define it?

## Alternatives Considered

What other options were evaluated, and why were they rejected?

## Consequences

What are the benefits, trade-offs, and maintenance implications?
```
