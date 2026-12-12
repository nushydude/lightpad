# Architecture Decision Records (ADRs)

This directory records notable architectural, packaging, UX, and Windows OS-integration decisions for Lightpad.

## Index

| ADR | Title | Status | Date |
| --- | --- | --- | --- |
| [ADR-0001](0001-per-user-file-associations-and-embedded-icons.md) | Per-User File Associations and Embedded File-Type Icons | Accepted | 2026-12-12 |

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
