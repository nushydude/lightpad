# 0005. Saving by Copying Metadata and Renaming

- **Status**: Accepted
- **Date**: 2026-12-22

## Context

Saving wrote a new file and renamed it over the old one. That is safe against a crash, but the new file lost the old one's alternate data streams, permissions and attributes, and broke its hard links (BL-058).

## Decision

- Write the text to a temporary file beside the target, copy the target's metadata to it, flush it, check that nobody else changed the target, and rename it over the target once.
- If the target has more than one hard link, write it in place, with a copy of the old content beside it until the write is complete.

## Alternatives Considered

- **`ReplaceFileW`**: keeps most metadata, but breaks hard links and renames twice. In a test that polled the name during saves it was missing about 7% of the time, against about 1% with one rename.
- **Always writing in place**: keeps everything, but a crash halfway leaves a damaged file.

## Consequences

- Owner, audit rules, object ID and compression are not carried over.
- A file whose permissions deny writing can no longer be saved; before, it was replaced and lost those permissions.
- A crash while writing a hard-linked file in place leaves the damaged file with the backup beside it.
- Large alternate data streams are copied on the UI thread.
