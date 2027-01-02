# 0012. DirectWrite and Memory-Mapped Piece-Table Engine Spike

- **Status**: Proposed
- **Date**: 2027-01-02

## Context

Lightpad currently uses Windows RichEdit (`Msftedit.dll`) for editing (see `docs/ARCHITECTURE.md`), which caps editable files at 8 MiB and requires significant workarounds for long lines with emoji and joining characters (ADR-0011, `BL-112`, `BL-116`, `BL-117`), viewport-scoped TOM syntax coloring (ADR-0008), and separate read-only paging for larger files.

Before committing to replacing RichEdit, `BL-163` requested a standalone prototype spike under `examples/engine_spike.rs` (zero new external crates, zero changes to `Cargo.toml`/`Cargo.lock`, zero impact on `lightpad.exe` binary size) to measure whether a custom **memory-mapped Piece Table + DirectWrite + CJK IME + hand-written UIA `ITextProvider`** engine is viable on Windows.

## Decision (Spike Evaluation — Proposed)

Keep this decision **Proposed** and retain RichEdit + ADR-0011 in production until a dedicated multi-phase engineering plan justifies replacing RichEdit's mature editing surface. The standalone spike lives in:

- `examples/engine_spike.rs` — CLI entry point (`--benchmark` headless runner vs interactive window), `imm32.dll` CJK IME wiring, and unit tests.
- `examples/engine_spike/piece_table.rs` — RAII `MappedFile` (`CreateFileMappingW` / `MapViewOfFile`, read-only), append-only add buffer, piece descriptors with add-tail coalescing, O(1) undo/redo delta entries, lazy `memchr`-based `LineIndex`, and UTF-8 ↔ UTF-16 conversion helpers.
- `examples/engine_spike/dwrite_render.rs` — hand-written COM bindings for `IDWriteFactory`, `IDWriteTextFormat`, `IDWriteTextLayout`, `IDWriteGdiInterop`, `IDWriteBitmapRenderTarget`, and `IDWriteTextRenderer`, rendering ClearType glyphs into an offscreen DIB (`BitBlt`-ready) and extracting native BiDi runs via `IDWriteTextLayout::GetClusterMetrics`.
- `examples/engine_spike/uia_text.rs` — minimal hand-written COM `IRawElementProviderSimple` + `ITextProvider` + `ITextRangeProvider` provider (matching `src/accessibility.rs` style and verified against Windows SDK 10.0.26100.0 `UIAutomationCore.h`) with a pure unit-testable `TextRange` model.

### Measured Benchmark Results

Command: `cargo run --release --locked --example engine_spike -- --benchmark` (Windows, release profile with thin LTO):

```text
=== Lightpad Wave 4A Engine Spike Benchmark (BL-163) ===
Generating 100 MiB temporary test file...
  generated 104857600 bytes in 32.24 ms

[Piece Table — 100 MiB Memory-Mapped File]
  open (mmap, lazy index) :    6.464 ms
  extract first 42 lines  :    0.034 ms (1816 bytes)
  insert @ start (0 B)    :    0.005 ms
  insert @ mid (50 MiB)   :    0.001 ms
  insert @ end (100 MiB)  :    0.001 ms
  delete @ mid (50 MiB)   :    0.001 ms
  undo                    :    0.000 ms
  redo                    :    0.000 ms
  full newline scan (opt) :   66.643 ms (2481840 lines)

[DirectWrite + GDI-Interop Renderer — 1280x720, 42 lines, 200 frames]
  BiDi mixed sample runs  : 5 total (3 LTR, 2 RTL)
  layout + render (cold)  : avg  2.041 ms | p95  2.360 ms |   489.9 FPS
  cached layout redraw    : avg  0.866 ms | p95  0.937 ms |  1155.3 FPS
```

### Verification

- `cargo fmt --all -- --check`: passed.
- `cargo clippy --locked --all-targets -- -D warnings`: passed.
- `cargo test --example engine_spike --locked`: **7/7 passed** in `0.05 s`, covering piece-table insert/delete/undo/redo invariants, UTF-16 offset round-trips across CJK/RTL/surrogate pairs/ZWJ emoji, lazy line-index invalidation, 100 MiB mmap open + edit < 10 ms, real DirectWrite BiDi run resolution (LTR, RTL Arabic, mixed LTR + Hebrew/Arabic), IME single-undo-step commit state machine, and headless COM vtable calls into `ITextProvider` / `ITextRangeProvider`.

## What Worked vs. Caveats & Gaps

### What Worked

1. **Performance easily clears targets**: 100 MiB mmap open (`6.464 ms`) and mid-file edits (`<= 0.005 ms`) stay well below 10 ms, and cold DirectWrite layout + ClearType rendering (`2.041 ms`, `489.9 FPS`) beats 120 FPS (`8.33 ms`) by ~4× with zero D2D/D3D11 device setup. Cached redraws reach `0.866 ms` (`1155.3 FPS`).
2. **Native BiDi & script fallback**: `IDWriteTextLayout` natively shapes mixed LTR + Arabic + Hebrew + CJK + emoji and exposes exact `isRightToLeft` cluster metrics without custom BiDi algorithm code.
3. **Zero dependency bloat**: DirectWrite, IMM32, memory mapping, and UIA `ITextProvider` / `ITextRangeProvider` all work with hand-written COM vtables and existing `windows-sys` features, leaving `Cargo.toml`, `Cargo.lock`, and `lightpad.exe` untouched.

### Caveats & Production Gaps

1. **Full-file line counting is not O(1)**: Scanning all 100 MiB for `2,481,840` lines takes `66.643 ms` via `memchr`. A production piece table should use a balanced piece tree (e.g., red-black / B-tree with cached subtree byte + newline + UTF-16 counts) populated incrementally on a background thread so scrollbar height, status-bar line numbers, and `Go to Line` never stall the UI or degrade at high edit counts (`Vec::splice` is O(pieces)).
2. **External file mutation safety**: Read-only `MapViewOfFile` shares Windows page-cache backing with other processes. If another process truncates or overwrites a mapped file while Lightpad holds it open, reads can raise `EXCEPTION_IN_PAGE_ERROR` (Windows SEH fault) unless handled via SEH, snapshot copy, or exclusive/copy-on-save semantics.
3. **IME completeness**: The spike wires `WM_IME_STARTCOMPOSITION`, `WM_IME_COMPOSITION` (`GCS_COMPSTR` / `GCS_RESULTSTR`), `WM_IME_ENDCOMPOSITION`, and `ImmSetCompositionWindow`, avoiding premature undo-stack commits (`BL-116`). Production editing additionally needs TSF (`ITfTextStoreACP`) or full `GCS_COMPATTR` / `GCS_COMPCLAUSE` / `GCS_CURSORPOS` rendering, inline candidate positioning from DirectWrite hit-testing, reconversion (`IMR_RECONVERTSTRING`), and dead-key / surrogate-pair deletion handling.
4. **UI Automation completeness**: The spike's `ITextProvider` / `ITextRangeProvider` covers core range traversal, expansion (`Character`/`Word`/`Line`/`Paragraph`/`Document`), endpoint comparison, case-insensitive `FindText`, and single-range selection. Production screen-reader parity (Narrator/NVDA/JAWS) still requires real `GetBoundingRectangles` glyph boxes, `RangeFromPoint` hit-testing, Unicode-aware word boundaries (`Word`), `TextAttribute` reporting (font/color/spelling/RTL), live `UiaRaiseTextEditTextChangedEvent` / selection-changed notifications, and bounded piece-table slicing so snapshots never copy a 100 MiB file into `Vec<u16>`.
5. **Editor feature parity**: Replacing RichEdit also means building word wrap, syntax coloring via `IDWriteTextLayout::SetDrawingEffect`, selection & caret painting across BiDi visual jumps, multi-cursor, drag-and-drop / OLE clipboard formats, horizontal/vertical smooth scrolling, printing, and undo coalescing/memory bounds from scratch.

## Alternatives Considered

- **Keep RichEdit + ADR-0011 (Recommended for now)**: Lowest risk and smallest codebase; preserves mature TSF/IME, BiDi caret movement, UIA, printing, and OS-maintained accessibility while continuing targeted optimizations (`BL-112`, `BL-116`, `BL-117`) and keeping large read-only files in the existing 256 KiB paged viewer (`src/document/large.rs`).
- **Embed a browser / WebView2 / Scintilla / external crate**: Adds runtime or large dependency footprint incompatible with Lightpad's single-binary portable design.
- **Full immediate rewrite onto DirectWrite + Piece Table**: Proven feasible on core latency/rendering metrics, but estimated as a multi-week effort due to IME/TSF, BiDi caret/selection semantics, UIA parity, and full editing feature surface.

## Consequences

- `examples/engine_spike.rs` remains a standalone benchmark/reference artifact without affecting `lightpad.exe` or adding dependencies.
- If RichEdit performance or size limits later block core user workflows, this ADR provides verified Windows SDK COM layouts, benchmark baselines, and a concrete gap list to split into incremental production milestones:
  1. Balanced piece-tree buffer with UTF-16/line subtree metrics and SEH-safe mmap handling.
  2. DirectWrite viewport renderer with `SetDrawingEffect` syntax coloring, caret/selection hit-testing, and BiDi visual navigation.
  3. Full `GCS_*` + TSF IME integration and full UIA `ITextProvider` / `ITextRangeProvider` notifications.
