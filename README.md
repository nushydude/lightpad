# Lightpad

Lightpad is a native Windows text editor written in Rust. It uses Windows Rich Edit for text input, Unicode, clipboard integration, selection, and undo. A tab keeps its editor control when it moves between windows, so its selection and undo history travel with it.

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
| Ctrl+Shift+D | Detach the active tab |
| Ctrl+D / Ctrl+K Ctrl+D | Add next occurrence (multi-cursor) / skip to next occurrence |
| Ctrl+Shift+L / Ctrl+U | Select all occurrences / remove last cursor |
| Shift+Alt+Down | Duplicate line or selection |
| Ctrl+K V | Toggle side-by-side Markdown preview |
| Ctrl+F / Ctrl+Shift+F / Ctrl+H | Find / Find all / Replace (independent per tab; new tabs start hidden) |
| F3 / Shift+F3 | Next / previous match |
| Ctrl+G | Go to line or byte |
| Alt+Shift+F | Format the active document |
| Ctrl++ / Ctrl+- / Ctrl+0 | Zoom in / zoom out / reset |
| F5 | Reload a clean document from disk |
| F10 / Alt+F,E,S,O,V,T,H | Open top menu bar dropdowns |

Drag tabs along the strip to reorder them, click `+` inline to open a new tab, drag a tab out of the strip to detach it, or drop it onto another Lightpad window to attach it there.

### Language Detection, Formatting & Live Diagnostics

- **Auto-detection**: Lightpad detects the language by file extension, and automatically infers the language from content for untitled or plain buffers (JSON, JSONC, XML, HTML, CSS, JavaScript, TypeScript, Markdown, SQL, Rust, Python, TOML, YAML, Shell). Click the top-right language pill (`JSON ▾`) or open **Format → Language** to switch manually or return to **Auto-detect**.
- **Formatting & Options**: Click **Format** in the top bar (or press **Alt+Shift+F**) for Markdown, JSON, XML, HTML, CSS, JavaScript (including JSX), and TypeScript (including TSX). Configure **Indent: 2 spaces / 4 spaces / Tabs**, **Minify JSON**, and **Format on save** under the **Format** menu. Formatting can be undone in one step.
- **Live Parse Diagnostics**: JSON, XML, HTML, CSS, JavaScript, and TypeScript buffers are validated asynchronously as you type. Valid buffers display a green `✓ Valid <Language>` badge; syntax errors display a clickable `✕ Error Ln X, Col Y` badge and status bar message that jumps straight to the error location.
- **Side-by-Side Markdown Preview**: Press **Ctrl+K V** (or choose **View → Markdown preview (side by side)**) to open a live, scroll-synced preview beside Markdown tabs. Headings, emphasis, strikethrough, task lists, accent-bordered blockquotes, fenced code blocks with language headers, native styled tables with column alignment, horizontal rules, emoji/Unicode glyphs, clickable web/relative file links, and in-document `#heading` links render natively without a browser engine (drag the split divider to resize or double-click it to reset; documents over 2 MiB pause live preview).
- **VS Code-Style Multi-Cursor Editing**: Press **Ctrl+D** to select the word under the caret and add each next match as an additional cursor (`Ctrl+Shift+L` selects all occurrences, `Ctrl+K Ctrl+D` skips a match, `Ctrl+U` removes the last cursor, and `Esc` or clicking returns to one cursor). Typing, deletion, line breaks, navigation, copy/cut, and line-matched multi-cursor paste apply across every cursor as a single undoable step.
- **Per-Tab Find & Replace**: Each open tab maintains its own Find/Replace panel visibility, query, replacement text, search flags (`Aa`, `.*`, `Multi`), and Find All results drawer. Switching tabs restores that file's search state, and newly opened files always start with the Find UI hidden.

### File Icons & Windows Integration

- **In-app tab badges & Windows Explorer icons**: Every supported language has its own badge in the tab strip and its own embedded multi-resolution document icon inside `lightpad.exe`.
- **No-admin Windows registration**: Open **File → Windows integration → Register supported file types** to register Lightpad per-user (`HKEY_CURRENT_USER`) across all 15 supported file types (`.txt`, `.log`, `.ini`, `.cfg`, `.conf`, `.env`, `.csv`, `.md`, `.markdown`, `.json`, `.jsonc`, `.xml`, `.svg`, `.html`, `.htm`, `.css`, `.js`, `.jsx`, `.mjs`, `.cjs`, `.ts`, `.tsx`, `.mts`, `.cts`, `.rs`, `.py`, `.toml`, `.yaml`, `.yml`, `.sh`, `.bash`, `.zsh`, `.sql`). Windows Settings → **Default apps** opens directly to Lightpad so you can choose which extensions open in Lightpad by default without touching existing defaults.
- **Explorer right-click & clean removal**: Toggle **File → Windows integration → Add "Open with Lightpad" to right-click menu** to open any file from Explorer, or choose **Remove file type registration** at any time to cleanly remove Lightpad's registry entries. If you move `lightpad.exe` after registering, it automatically updates its registered path on launch.

## Files and Limits

- UTF-8, UTF-8 with BOM, BOM-marked UTF-16, and ISO-8859-1 / Latin-1 large files are supported. Saves preserve encoding and apply the first detected line ending consistently.
- Saves write a temporary file alongside the destination, flush to disk, and replace the destination after a size and modification-time check catches outside edits.
- Files above 8 MiB open instantly in a read-only paged viewer with 256 KiB per page and a dedicated navigation bar (`◀ Prev`, `Next ▶`, `Jump…`, `Pretty`, `Wrap`). Minified large XML/HTML/JSON feeds automatically open in tolerant **Pretty** view with word wrap enabled. Press **Ctrl+G** to jump by byte offset, percentage (e.g. `25%`), or size (e.g. `100MB`).
- File opening and full-file searches show live progress bars and can be cancelled at any time via the **Cancel** button or **Escape**.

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
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## Documentation

- [Architecture & Diagrams](docs/ARCHITECTURE.md)
- [Architecture Decision Records (ADRs)](docs/adr/README.md)

## License

Lightpad is licensed under the MIT License. See [LICENSE](LICENSE).
