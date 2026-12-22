# 0007. System Colours in High Contrast

- **Status**: Accepted
- **Date**: 2026-12-22

## Context

Lightpad paints its own window parts, so Windows contrast themes had no effect on them (BL-068).

## Decision

- While a contrast theme is on, `Palette::for_theme` returns a palette of system colours for both themes, and syntax colours are off.
- It is read at start and whenever Windows reports a colour or theme change. The saved theme setting is never changed.

## Alternatives Considered

- **A third theme in the menu**: users of contrast themes would have to find it, and it would not match the colours they chose in Windows.

## Consequences

- New painting code must take its colours from `Palette`. Some editor overlays still use fixed colours (BL-096).
- Painted controls remain invisible to screen readers until UI Automation is added (BL-092).
