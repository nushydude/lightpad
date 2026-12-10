# Lightpad

Lightpad is a native Windows text editor written in Rust. It uses Windows Rich Edit for text input, Unicode, clipboard integration, selection, and undo. A tab keeps its editor control when it moves between windows, so its selection and undo history travel with it.

## Run

Open `target\release\lightpad.exe`, or build it from this repository with Rust and the Windows MSVC build tools.

```powershell
cargo build --release --locked
.\target\release\lightpad.exe .\notes.md .\config.json
```

Open files through the file picker, by dragging them from Explorer onto a Lightpad window, or by passing paths on the command line. No installer is required.

## Editing

| Shortcut | Action |
| --- | --- |
| Ctrl+N / Ctrl+Shift+N | New tab / new window |
| Ctrl+O | Open files |
| Ctrl+S / Ctrl+Shift+S | Save / Save As |
| Ctrl+W | Close tab |
| Ctrl+Tab / Ctrl+Shift+Tab | Next / previous tab |
| Ctrl+1 through Ctrl+8 / Ctrl+9 | Select a numbered tab / select the last tab |
| Ctrl+Shift+D | Detach the active tab |
| Ctrl+F / Ctrl+H | Find / replace |
| F3 / Shift+F3 | Next / previous match |
| Ctrl+G | Go to line or byte |
| Alt+Shift+F | Format the active document |
| Ctrl++ / Ctrl+- / Ctrl+0 | Zoom in / zoom out / reset |
| F5 | Reload a clean document from disk |
| F10 | Open the application menu |

Drag tabs along the strip to reorder them. Drag a tab out of the strip to detach it, or drop it onto another Lightpad window to attach it there. The tab's right-click menu provides the same window commands.

Formatting runs locally for Markdown, JSON, XML, HTML, CSS, JavaScript, and TypeScript. Lightpad detects the language by file extension. For untitled documents, select it from **Menu → Edit → Language**. Formatting can be undone in one step. JSON preserves key order, duplicate keys, and number spellings. XML formatting preserves text nodes and can fall back to changes inside tags when indentation would change text.

## Files and limits

- UTF-8, UTF-8 with BOM, and BOM-marked UTF-16 are supported. A save preserves the encoding and applies the first detected line ending consistently. Mixed line endings are normalized on save.
- Saves write a temporary file alongside the destination and replace the destination after the write finishes. A size and modification-time check catches typical outside edits before replacement.
- Files above 8 MiB open in a read-only viewer, with up to 64 KiB of source data per page. Press **Alt+Left / Alt+Right** to page, **Ctrl+G** to jump to a zero-based byte offset, or **Ctrl+F** to search across the full file. Search is case-sensitive. The large-file viewer searches forward.
- Syntax highlighting and crash recovery are outside this release. Format Document changes the text layout.

## Verify

```powershell
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

The native integration test exercises Rich Edit, cross-window tab movement, selection, undo and redo, search, line jumps, and saving a Unicode document with CRLF line endings. Run it in a Windows desktop session.
