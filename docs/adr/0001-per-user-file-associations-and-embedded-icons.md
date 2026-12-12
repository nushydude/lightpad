# 0001. Per-User File Associations and Embedded File-Type Icons

- **Status**: Accepted
- **Date**: 2026-12-12

## Context

Lightpad ships as a single portable Windows executable (`lightpad.exe`) with no installer and natively supports 15 `Language` variants across 33 file extensions (`.txt`, `.log`, `.ini`, `.cfg`, `.conf`, `.env`, `.csv`, `.md`, `.markdown`, `.json`, `.jsonc`, `.xml`, `.svg`, `.html`, `.htm`, `.css`, `.js`, `.jsx`, `.mjs`, `.cjs`, `.ts`, `.tsx`, `.mts`, `.cts`, `.rs`, `.py`, `.toml`, `.yaml`, `.yml`, `.sh`, `.bash`, `.zsh`, `.sql`).

Users need:
1. Distinct visual file-type icons in both Windows Explorer and Lightpad's in-app tab strip.
2. Native Windows file association and **Open with** integration without requiring administrator privileges, an installer, or sidecar files.
3. Non-destructive behavior that respects existing default apps (e.g., browsers for `.html`/`.svg`) and cleanly survives moving `lightpad.exe` or self-updating.

## Decision

1. **Embed 15 Multi-Resolution Document Icons Inside `lightpad.exe`**:
   - Generate 15 deterministic Warm Paper + Sage Green `.ico` assets (`assets/icons/file_*.ico`) via `scripts/generate-file-icons.py`, each containing `16`, `20`, `24`, `32` px 32-bit BMP DIB frames and `48`, `64`, `256` px PNG frames.
   - Embed them in `build.rs` with numeric resource IDs `101..=115`, keeping the application icon `assets/lightpad.ico` first at ID `1` so Windows always selects it as the executable icon.
2. **Per-User `HKEY_CURRENT_USER` Registration (`src/shell_assoc.rs`)**:
   - Register 15 separate ProgIDs (`Lightpad.txt` through `Lightpad.sql`), each pointing `DefaultIcon` to `"<exe>",-<icon_id>` and `shell\open\command` to `"<exe>" "%1"`.
   - Register extensions under `OpenWithProgids`, `Applications\lightpad.exe\SupportedTypes`, and `Software\Lightpad\Capabilities` + `Software\RegisteredApplications` (never mutating `UserChoice` directly).
   - Flush shell caches with `SHChangeNotify(SHCNE_ASSOCCHANGED, ...)` and deep-link to Windows Settings (`ms-settings:defaultapps?registeredAppUser=Lightpad`, falling back to `ms-settings:defaultapps`) so the user chooses defaults explicitly.
   - Provide an independent toggle for Explorer's right-click **Open with Lightpad** entry (`HKCU\Software\Classes\*\shell\OpenWithLightpad`) and an idempotent **Remove file type registration** action.
3. **Release-Only Portable EXE Path Healing**:
   - On startup in release builds (`#[cfg(all(not(test), not(debug_assertions)))]`), if Lightpad is already registered to a different path and that old `.exe` no longer exists on disk, silently update the registered path to `current_exe()`.
   - Gating to release builds + missing old binary prevents dev/test runs from overwriting an installed daily-driver `lightpad.exe`.
4. **Theme-Aware GDI Tab Badges (`src/chrome.rs`)**:
   - Render DPI-scaled `20x15` rounded language chips on the left of each tab using Lightpad's light/dark `Palette` rather than decoding `.ico` bitmaps at runtime, preserving existing tab hit-test geometry (`minimum = 116`).

## Alternatives Considered

- **MSI / MSIX installer**: Rejected because Lightpad's core value proposition and auto-updater (`src/update.rs`) are built around a zero-install single `.exe`.
- **Loose `.ico` files or external icon DLL**: Rejected because moving or self-updating `lightpad.exe` could break icon paths or leave stale files behind.
- **Directly writing `UserChoice` hash in the registry**: Rejected because Windows 10/11 protects `UserChoice` with a per-user hash and treats unauthorized writes as tampering/resets defaults.
- **Unconditional startup path re-registration**: Rejected because running a debug build or temporary copy would hijack the user's installed `lightpad.exe` registration.

## Consequences

- **Positive**: Zero-admin registration, zero extra runtime files, automatic icon sync on self-update, per-type Explorer icons, crisp theme-matched tab badges, and isolated Win32 registry unit tests (`Software\Lightpad_UnitTest_*`) that leave user settings untouched.
- **Trade-offs**:
  - Embedding 15 multi-resolution `.ico` resources adds ~400 KiB to `lightpad.exe`.
  - Users must confirm default file ownership in Windows Settings (**Default apps**) once after registering, per Windows 10/11 policy.
  - Adding a new `Language` variant in `src/document.rs` requires updating the 15-entry icon generator (`scripts/generate-file-icons.py`), `build.rs`, `src/shell_assoc.rs`, and `tab_badge` in `src/chrome.rs` (enforced by unit tests).
