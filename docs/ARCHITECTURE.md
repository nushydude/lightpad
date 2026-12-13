# Lightpad Architecture

## Overview & Design Principles

Lightpad is a native Windows text editor written in Rust that compiles into a single portable executable (`lightpad.exe`) with no installer or external runtime dependencies.

- **Native Win32 + RichEdit**: Uses Win32 windowing, GDI double-buffered custom chrome, and Windows Rich Edit (`Msftedit.dll`) for Unicode editing, IME, clipboard, selection, and undo. A tab preserves its underlying RichEdit HWND when detached or moved between windows, along with its per-tab Find/Replace state (`TabSearchState`).
- **Multi-Cursor & Side-by-Side Markdown Preview**: Layered directly on RichEdit via an in-process UTF-16 multi-cursor model + GDI overlay + TOM `BeginEditCollection` atomic undo (`src/multi_cursor.rs`), and a side-by-side read-only RichEdit Markdown preview (`src/markdown_preview.rs`) powered by `pulldown-cmark` streaming themed RTF (`EM_STREAMIN` + `SF_RTF`) with no embedded browser runtime.
- **Single-Instance Multi-Window UX**: Launching additional files hands command-line paths to the running instance via a single-instance mutex and `WM_COPYDATA`, opening them as tabs in the active window.
- **Bounded Memory & Responsive UI**: Files up to 8 MiB open in RichEdit with syntax highlighting (up to 512 KiB) and asynchronous formatting/parse diagnostics; larger files open instantly in a read-only 256 KiB paged viewer.
- **Zero-Admin OS Integration**: Settings, Hot Exit session drafts, and Windows file-type associations stay strictly per-user (`%APPDATA%\Lightpad` and `HKEY_CURRENT_USER`).
- **Verified Self-Updates**: Background and on-demand updates fetch `latest.json` over HTTPS via WinHTTP and verify SHA-256 checksums via Windows CNG (`BCrypt`) before swapping the executable.

## Component Architecture

```mermaid
flowchart TB
    subgraph Entry["Entry & Orchestration"]
        Main["src/main.rs (WinMain entry, old-binary cleanup)"]
        Window["src/window.rs (App state, single-instance mutex, WM_COPYDATA, menus, worker jobs)"]
    end

    subgraph UI["UI Chrome & Editor"]
        Chrome["src/chrome.rs (GDI double-buffered top bar, tab strip + language badges, gutter, split divider, status bar, Palette)"]
        Editor["src/editor.rs (RichEdit HWND wrapper, multi-cursor overlay, RTF preview RichEdit, DPI scaling)"]
        EditOps["src/edit_ops.rs (Line tools, comment toggling, delimiter triple-click)"]
        MultiCursor["src/multi_cursor.rs (VS Code-style Ctrl+D selection & edit model)"]
        MdPreview["src/markdown_preview.rs (pulldown-cmark to themed RTF, links, heading targets, anchors)"]
    end

    subgraph Pipeline["Document Pipeline"]
        Doc["src/document.rs (Encoding/EOL, Language detection, 8 MiB threshold, 256 KiB paged LargeFile)"]
        Fmt["src/format.rs (Conservative formatters & async diagnostics)"]
        Hl["src/highlight.rs (Lexer & UTF-16 highlight spans)"]
        Search["src/search.rs (Literal, regex, multi-line & cross-tab search)"]
    end

    subgraph Persistence["Persistence, OS Integration & Updates"]
        Settings["src/settings.rs (%APPDATA% Lightpad settings.json & system theme)"]
        Session["src/session.rs (Hot Exit session & unsaved drafts)"]
        Shell["src/shell_assoc.rs (HKCU ProgIDs, OpenWithProgids, Default Apps, context menu, path healing)"]
        Res["build.rs + assets/icons/ (Embedded app icon #1 & 15 file icons #101..#115)"]
        Update["src/update.rs (WinHTTP GitHub Releases + CNG SHA-256 self-updater)"]
    end

    Main --> Window
    Window --> Chrome
    Window --> Editor
    Window --> EditOps
    Window --> MultiCursor
    Window --> MdPreview
    Editor --> MultiCursor
    Editor --> MdPreview
    Window --> Doc
    Window --> Fmt
    Window --> Hl
    Window --> Search
    Window --> Settings
    Window --> Session
    Window --> Shell
    Window --> Update
    Res -. "compiled resources" .-> Main
    Shell -. "references resource IDs -1, -101..-115" .-> Res
```

## Windows File Launch & Shell Integration Flow

Per-user registration under `HKEY_CURRENT_USER` links supported extensions to Lightpad's embedded document icons and hands Explorer file opens directly to the running instance:

```mermaid
sequenceDiagram
    participant User as User / Windows Explorer
    participant Reg as HKCU Registry
    participant NewProc as lightpad.exe (new launch)
    participant Running as lightpad.exe (running instance)

    User->>Reg: Inspect icon / open file (.json, .md, .rs, ...)
    Note over Reg: Lightpad.<type>\DefaultIcon -> "lightpad.exe",-<101..115><br/>OpenWithProgids + Software\Lightpad\Capabilities
    Reg-->>User: Display per-type Lightpad icon & Open With entry
    User->>NewProc: Double-click file or "Open with Lightpad"
    NewProc->>NewProc: Acquire single-instance mutex
    alt Existing instance running
        NewProc->>Running: Send file paths via WM_COPYDATA
        NewProc-->>User: Exit helper process
        Running->>Running: Open file, detect Language, render tab badge & syntax highlight
    else First instance
        NewProc->>NewProc: Restore session, heal moved EXE registration (release builds), open tab
    end
```

## Module Reference

| File | Responsibility |
| --- | --- |
| `src/main.rs` | Application entry point; cleans up `.old` update artifacts and starts `window::run()`. |
| `src/window.rs` | Win32 message loop, single-instance handoff, multi-window/tab lifecycle, per-tab Find/Replace state sync, menus, dialogs, and background job dispatch. |
| `src/chrome.rs` | Double-buffered GDI rendering and hit testing for menu bar, tab strip with per-language chips, banners, line-number gutter, draggable split divider, and status bar. |
| `src/editor.rs` | RichEdit (`Msftedit.dll`) control management, multi-cursor overlay painting & TOM edit-collection dispatch, RTF Markdown preview streaming & heading scroll, UTF-16 helpers, DPI-aware font sizing, zoom, and theme application. |
| `src/edit_ops.rs` | Text transformations (duplicate/move lines, sort/deduplicate, case conversion, comment toggling, delimiter triple-click). |
| `src/multi_cursor.rs` | Pure UTF-16 multi-cursor selection, occurrence matching (`Ctrl+D`, `Ctrl+Shift+L`, `Ctrl+K Ctrl+D`, `Ctrl+U`), movement, and multi-line paste model. |
| `src/markdown_preview.rs` | Converts Markdown via `pulldown-cmark` into themed RTF (native tables, shaded code/quote cards, rules, task lists) with exact UTF-16 link ranges, `#heading` targets, and scroll anchors. |
| `src/document.rs` | Encoding/EOL detection and preservation, `Language` detection (extension + content), and paged 256 KiB `LargeFile` reader for files > 8 MiB. |
| `src/format.rs` | Conservative formatters (Markdown, JSON, XML, HTML, CSS, JS/TS) and live parse validation diagnostics. |
| `src/highlight.rs` | Fast single-pass tokenizer producing merged UTF-16 color spans (up to 512 KiB). |
| `src/search.rs` | Literal, case-insensitive, regex, multi-line, and cross-tab search compilation and scanning. |
| `src/settings.rs` | Persistent user preferences (`settings.json`), recent files, and Windows light/dark theme detection. |
| `src/session.rs` | Hot Exit window/tab session persistence and unsaved draft storage. |
| `src/shell_assoc.rs` | Zero-admin `HKCU` file-type registration (15 `Lightpad.<type>` ProgIDs), `DefaultIcon` mapping, Explorer context menu toggle, Default Apps launch, and moved-EXE healing. |
| `src/update.rs` | Stable/Preview GitHub Releases feed polling via WinHTTP, SemVer comparison, SHA-256 verification via Windows CNG, and atomic self-replacement. |
| `build.rs` | Embeds manifest, version metadata, app icon (`#1`), and 15 document icons (`#101`–`#115`) into `lightpad.exe`. |
| `scripts/generate-file-icons.py` | Deterministic Pillow/NumPy generator for the 15 multi-resolution `.ico` assets under `assets/icons/`. |
| `scripts/bump-version.mjs` | Synchronizes and checks semantic versions across `Cargo.toml` and `Cargo.lock`. |
| `scripts/generate-release-notes.mjs` | Generates structured Markdown release notes for GitHub Releases. |
| `scripts/cleanup-generated.ps1` | Safely previews and cleans regenerable build caches (`target/`, `dist/`, `.agent/scratch/`). |
