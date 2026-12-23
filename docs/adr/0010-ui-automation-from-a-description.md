# 0010. UI Automation from a Description of the Window

- **Status**: Accepted
- **Date**: 2026-12-23

## Context

Lightpad paints its menus, tabs, buttons, banners and status bar, so screen readers saw nothing but the editors (BL-092). UI Automation asks its questions through COM, on threads of its own, and at any time, including while the app is in the middle of something.

## Decision

- The window leaves a description of its painted parts (`accessibility::Tree`) in a shared place each time it paints. `src/accessibility.rs` answers from that alone and never touches the app.
- The description comes from `Chrome::hit_areas`, which also decides what a click hits, so the two can't disagree.
- Pressing an element posts a message, and the app then does what a click there does.
- Nothing is described until something asks about the window (`WM_GETOBJECT`).
- Tab changes, banner focus and new banners and notices are announced after the app has finished its message, because announcing can bring new questions and messages.
- The COM tables are written by hand, as `windows-sys` has none.

## Alternatives Considered

- **Real child controls for tabs and buttons**: UI Automation for free, but a rewrite of the chrome and its look.
- **`IAccessible` (MSAA)**: less code, but it can't announce notices, and its calls have to be answered on the UI thread.
- **The `windows` crate**: has these interfaces, but adds a large dependency for one file.

## Consequences

- New painted controls are described as soon as they are in `hit_areas`; they need a name in `src/window/describe.rs`.
- Editors and search fields keep the support that Windows gives them.
