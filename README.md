<div align="center">

# ✨ Lightpad

### The fast, native Windows text editor that gets out of your way.

Built in Rust. No Electron. No web runtime. No bloat. Just a single `.exe` that opens instantly and handles everything from a quick note to a 100 MB log file.

[![Latest release](https://img.shields.io/github/v/release/nushydude/lightpad?style=for-the-badge&color=2ea043)](https://github.com/nushydude/lightpad/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue?style=for-the-badge)](LICENSE)
![Platform: Windows](https://img.shields.io/badge/platform-Windows-0078D6?style=for-the-badge&logo=windows)
![Built with Rust](https://img.shields.io/badge/built%20with-Rust-dea584?style=for-the-badge&logo=rust)

**[⬇️ Download for Windows](https://github.com/nushydude/lightpad/releases/latest)** · No installer · No admin rights · Free & open source

![Lightpad dark-mode side-by-side Markdown preview](docs/screenshots/markdown-preview-dark.png)

</div>

## 🚀 Why Lightpad?

| | |
| --- | --- |
| ⚡ **Instant & native** | Powered by Windows Rich Edit: real Unicode, clipboard, selection and undo, with zero web-engine overhead. |
| 📝 **Live Markdown preview** | Scroll-synced side-by-side preview (`Ctrl+K V`) with tables, task lists, code blocks and links, rendered natively. |
| 🖱️ **Multi-cursor editing** | VS Code-style `Ctrl+D` multi-cursor, in a tiny native app. |
| 🐘 **Huge files, no sweat** | Files over 8 MiB open instantly in a paged viewer. Jump by byte, percentage or size. |
| 🛡️ **Never lose your work** | Atomic saves, Hot Exit session recovery, and conflict-aware external change detection. |
| 🪟 **Windows-friendly** | Tab detach and re-attach across windows, per-user file associations, "Open with Lightpad" right-click menu. |
| 🔄 **Self-updating** | Checksum-verified updates from GitHub Releases, with stable and preview channels. |

## 🖼️ Visual Tour

### 🌙 Beautiful Markdown, Side by Side

Write on the left, see it live on the right. Headings, task lists, blockquotes, tables and fenced code blocks render in a native pane (**Ctrl+K V**), with no browser engine involved.

![Lightpad dark-mode Markdown preview](docs/screenshots/markdown-preview-dark.png)

### 🧘 Quiet by Default

New untitled buffers and `.txt` files start calm in **Plain Text**, with no clutter. The status bar shows `Ln, Col`, selection counts, and clickable **Encoding**, **EOL** and **Zoom** segments. Word counts and memory details live in **File → Document info…**.

![Lightpad plain-text default in light theme](docs/screenshots/plain-text-light.png)

### 🧩 Smart Tools for Code

Syntax highlighting, per-tab language badges, one-click **Format**, and opt-in **live syntax diagnostics** (`✓ Valid <Language>` or a clickable `✕ Error` that jumps to the problem) for JSON, Rust, TypeScript, HTML, CSS, XML and more.

![Lightpad structured JSON and Rust tabs with live diagnostics](docs/screenshots/structured-code-diagnostics.png)

### 🔔 Never Overwrite Outside Changes

Lightpad checks the file when you return to the window, with no background polling. Clean files offer a one-click **Reload**. Edited files show a **Conflict** banner with **Reload from disk**, **Save a Copy** and **Keep Editing**.

![Lightpad external file change detection banner](docs/screenshots/external-change-banner.png)

## Download & Updates

Download the latest Windows executable from the [Releases page](https://github.com/nushydude/lightpad/releases). No installer is required.

Lightpad checks GitHub Releases automatically in the background (8 seconds after launch) and on demand from **Help → Check for updates…**.

- **Stable channel** reads `https://github.com/nushydude/lightpad/releases/latest/download/latest.json`.
- **Preview channel** (opt-in from **Help → Update channel: Preview**) checks both the stable feed and `app-preview-channel/latest.json`, selecting the highest semantic version.
- Downloads are verified against the published SHA-256 checksum via Windows CNG (`BCrypt`) before swapping the executable and relaunching.

## Build & Run

Build from source with Rust and the Windows MSVC build tools:

```powershell
cargo build --release --locked
.\target\release\lightpad.exe .\notes.md .\config.json
```

Open files through **File → Open…**, by dragging them from Explorer onto a Lightpad window, or by passing paths on the command line.


## Editing & Formatting

| Shortcut | Action |
| --- | --- |
| Ctrl+N / Ctrl+Shift+N | New tab / new window |
| Ctrl+O | Open files |
| Ctrl+S / Ctrl+Shift+S | Save / Save As |
| Ctrl+W | Close tab |
| Ctrl+Tab / Ctrl+Shift+Tab | Next / previous tab |
| Ctrl+1 through Ctrl+8 / Ctrl+9 | Select a numbered tab / select the last tab |
| Ctrl+Shift+D | Insert date/time (`YYYY-MM-DD HH:MM`) |
| Ctrl+D / Ctrl+K Ctrl+D | Add next occurrence (multi-cursor) / skip to next occurrence |
| Ctrl+Shift+L / Ctrl+U | Select all occurrences / remove last cursor |
| Shift+Alt+Down | Duplicate line or selection |
| Ctrl+K V | Toggle side-by-side Markdown preview |
| Ctrl+F / Ctrl+Shift+F / Ctrl+H | Find / Find all / Replace (independent per tab; new tabs start hidden) |
| F3 / Shift+F3 | Next / previous match |
| Ctrl+G | Go to line or offset |
| Alt+Shift+F | Format the active document |
| Ctrl++ / Ctrl+- / Ctrl+0 | Zoom in / zoom out / reset |
| F5 | Reload document from disk |
| F10 / Alt+F,E,S,O,V,T,H | Open top menu bar dropdowns |

Drag tabs along the strip to reorder them, click `+` inline to open a new tab, drag a tab out of the strip (or use **Tabs → Detach tab** / the tab context menu) to detach it, or drop it onto another Lightpad window to attach it there.

### Plain-Text Defaults, Language Detection & Live Diagnostics

- **Plain-text & `.txt` defaults**: New untitled tabs default to **Plain Text** and suggest `Untitled.txt` when saving. Language is detected from file extension (`Language::detect`) on open/save or chosen explicitly via **Format → Language** (`Auto-detect` uses `Plain Text` for untitled buffers, and `detect_content` is test-only).
- **Quiet default chrome & clickable status bar**: Plain-text buffers keep the top bar uncluttered by hiding the language/format pills until a structured file or explicit language is chosen (click the language pill or **Format → Language** to switch manually or return to **Auto-detect**). The status bar shows `Ln, Col`, selection/multi-cursor counts, and clickable **Encoding**, **EOL**, and **Zoom** segments; clicking `Ln, Col` (or choosing **File → Document info…**) opens a dialog with language, encoding, EOL, word/character/line stats, tab buffer estimate, and process private memory (`PrivateUsage`).
- **Formatting & Optional Live Diagnostics**: Click **Format** in the top bar (or press **Alt+Shift+F**) for Markdown, JSON, XML, HTML, CSS, JavaScript (including JSX), and TypeScript (including TSX). Configure **Indent: 2 spaces / 4 spaces / Tabs**, **Minify JSON**, and **Format on save** under **Format** (atomic on save so formatting is staged in memory before writing to disk and only applied to the editor buffer after saving succeeds—leaving text, selection, and undo intact if saving fails). **Format → Live syntax diagnostics** is off by default (persisted in `settings.json`); when enabled—or when triggered on demand via **Format → Validate syntax**—valid buffers show a green `✓ Valid <Language>` badge and syntax errors show a clickable `✕ Error Ln X, Col Y` badge that jumps to the error.
- **Word Count & Insert Date/Time**: **Edit → Word count…** reports words, characters, non-whitespace characters, UTF-16 units, and lines for the active selection or full document (and current page vs whole-file size in large-file mode). **Edit → Insert date/time** (`Ctrl+Shift+D`) inserts the local timestamp as a single undoable edit while leaving `F5` mapped to **Reload from disk**.
- **Side-by-Side Markdown Preview**: Press **Ctrl+K V** (or choose **View → Markdown preview (side by side)**) to open a live, scroll-synced preview beside Markdown tabs. Headings, emphasis, strikethrough, task lists, accent-bordered blockquotes, fenced code blocks with language headers, native styled tables with column alignment, horizontal rules, emoji/Unicode glyphs, clickable web/relative file links, and in-document `#heading` links render natively without a browser engine (drag the split divider to resize or double-click it to reset; documents over 2 MiB pause live preview).
- **VS Code-Style Multi-Cursor Editing**: Press **Ctrl+D** to select the word under the caret and add each next match as an additional cursor (`Ctrl+Shift+L` selects all occurrences, `Ctrl+K Ctrl+D` skips a match, `Ctrl+U` removes the last cursor, and `Esc` or clicking returns to one cursor). Typing, deletion, line breaks, navigation, copy/cut (preserving text if the clipboard is busy), and line-matched multi-cursor paste apply across every cursor as a single undoable step.
- **Per-Tab Find & Replace**: Each open tab maintains its own Find/Replace panel visibility, query, replacement text, search flags (`Aa`, `.*`, `Multi`), and Find All results drawer (bounded to 2,000 displayed hits with exact total match count, and revision-checked on jump). Switching tabs restores that file's search state, and newly opened files always start with the Find UI hidden.

### File Icons & Windows Integration

- **In-app tab badges & Windows Explorer icons**: Every supported language has its own badge in the tab strip and its own embedded multi-resolution document icon inside `lightpad.exe`.
- **No-admin Windows registration**: Open **File → Windows integration → Register supported file types** to register Lightpad per-user (`HKEY_CURRENT_USER`) across all 15 supported file types (`.txt`, `.log`, `.ini`, `.cfg`, `.conf`, `.env`, `.csv`, `.md`, `.markdown`, `.json`, `.jsonc`, `.xml`, `.svg`, `.html`, `.htm`, `.css`, `.js`, `.jsx`, `.mjs`, `.cjs`, `.ts`, `.tsx`, `.mts`, `.cts`, `.rs`, `.py`, `.toml`, `.yaml`, `.yml`, `.sh`, `.bash`, `.zsh`, `.sql`). Windows Settings → **Default apps** opens directly to Lightpad so you can choose which extensions open in Lightpad by default without touching existing defaults.
- **Explorer right-click & clean removal**: Toggle **File → Windows integration → Add "Open with Lightpad" to right-click menu** to open any file from Explorer, or choose **Remove file type registration** at any time to cleanly remove Lightpad's registry entries. If you move `lightpad.exe` after registering, it automatically updates its registered path on launch.

## Files and Limits

- **Encoding & Line Endings**: Supports `UTF-8`, `UTF-8 BOM`, `UTF-16 LE`, `UTF-16 BE`, `Windows-1252`, and `ISO-8859-1` across both editable buffers and paged large files. Use **File → Reopen with Encoding**, **File → Save with Encoding** (warns if characters cannot be represented losslessly), or **File → Line Endings** (`CRLF`, `LF`, `CR`)—or click the status bar **Encoding** / **EOL** pills.
- **External Change Detection**: Activating a window checks the active tab against its on-disk size and timestamp. Clean files show a non-destructive banner to **Reload** (preserving caret/scroll position) or **Keep Current**; dirty files show a **Conflict** banner with **Reload from disk**, **Save a Copy**, and **Keep Editing** (all also available under **File** for keyboard access).
- **Atomic Saves & Reliable Hot Exit**: Saves write a temporary file alongside the destination, flush to disk, and replace the destination after a size and modification-time check catches outside edits. Hot Exit commits drafts before updating `session.json` atomically, quarantines malformed/unsupported manifests to `session.recovered-backup.json` without deleting drafts, and offers **Retry**, **Save As…**, or **Discard** if recovery persistence fails during close or update restart.
- **Large-File Paged Viewer & Limits**: Editable buffers support up to 64M UTF-16 code units (128 MiB; syntax highlighting up to 512 KiB, live parse validation up to 1 MiB, Markdown preview up to 2 MiB, Replace All output pre-checked against the 64M UTF-16 code-unit limit). Files above 8 MiB open instantly in a read-only paged viewer with 256 KiB per page (`◀ Prev`, `Next ▶`, `Jump…`, `Pretty`, `Wrap`), full-file regex boundary context, exact byte-to-UTF-16 jump mapping, and single-byte forward paging. Press **Ctrl+G** to jump by byte offset, percentage (e.g. `25%`), or size (e.g. `100MB`).
- **Cancellable Progress**: File opening and full-file searches show live progress bars and can be cancelled at any time via **Cancel** or **Escape** (tracked by request ID so stale/cancelled jobs cannot overwrite newer tabs or lose paged file handles).

## Releasing

The release workflow mirrors the LightFrame release pipeline:

1. Bump the version in `Cargo.toml` and `Cargo.lock`:
   ```powershell
   node scripts/bump-version.mjs patch
   ```
2. Commit and push to `main`.
3. `.github/workflows/release.yml` automatically detects the new unreleased version, verifies formatting/clippy/tests, builds `lightpad-windows-x64.exe` and `lightpad-windows-x64.zip`, generates `latest.json` with SHA-256 checksums, publishes the `v<version>` GitHub Release, and syncs `app-preview-channel` for prerelease versions (e.g. `0.3.0-beta.1`).

## Verify

```powershell
node scripts/bump-version.mjs --check
node scripts/backlog.js check
node --test test/backlog.test.js
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## Documentation

- [Project Backlog](BACKLOG.md)
- [Architecture & Diagrams](docs/ARCHITECTURE.md)
- [Architecture Decision Records (ADRs)](docs/adr/README.md)

## License

Lightpad is licensed under the MIT License. See [LICENSE](LICENSE).

