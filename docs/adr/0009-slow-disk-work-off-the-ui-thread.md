# 0009. Slow Disk Work off the UI Thread

- **Status**: Accepted
- **Date**: 2026-12-23

## Context

Restored tabs, pages of large files, the check for outside changes and format on save ran on the UI thread (BL-081, BL-083, BL-088, BL-091). They usually take a few milliseconds, but on a share that is out of reach each can freeze every window for many seconds. Making all of them asynchronous would show an empty tab or an old page for a moment each time, and would turn every caller into two halves.

## Decision

- `Worker::run` does the work on a thread and waits up to 150 ms for it. A quick result is returned as if the caller had done the work itself. A late one arrives as a `Job`, and both take the same path from there.
- What is under way is marked on the tab (`Unloaded::loading`, `Tab::paging`, `Tab::saving`), shown in the banner or the status bar, and not started twice.
- Late results are checked against the tab before they are used: a page has a token, a disk check compares the state it started from, and text that changed while it was being formatted is saved unformatted.
- Tests wait long enough for every result to be quick. `ALWAYS_LATE` makes them all late instead.

## Alternatives Considered

- **Always asynchronous**: flickers on every tab switch and page turn.
- **A timeout on the file calls**: Windows has none for opening a file.

## Consequences

- The longest wait on the UI thread for this work is 150 ms, or 750 ms when all restored tabs are searched at once.
- Writing the file itself still happens on the UI thread, so that nothing can change between the last check and the write.
- A thread that waits for a dead share lives until Windows gives up.
