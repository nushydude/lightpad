//! Standalone Wave 4A (`BL-163`) prototype spike:
//! - Read-only memory-mapped Piece Table (`CreateFileMappingW` / `MapViewOfFile`)
//! - DirectWrite + GDI-interop viewport renderer with native BiDi (`IDWriteTextLayout`)
//! - CJK IME composition wiring (`WM_IME_STARTCOMPOSITION`, `WM_IME_COMPOSITION`, `imm32.dll`)
//! - Minimal hand-written UI Automation `ITextProvider` / `ITextRangeProvider` COM provider
//!
//! Run headless benchmarks:
//!   `cargo run --release --locked --example engine_spike -- --benchmark`
//! Run headless unit tests:
//!   `cargo test --example engine_spike --locked`
//! Run interactive preview window:
//!   `cargo run --example engine_spike --locked`

#[path = "engine_spike/dwrite_render.rs"]
mod dwrite_render;
#[path = "engine_spike/piece_table.rs"]
mod piece_table;
#[path = "engine_spike/uia_text.rs"]
mod uia_text;

use std::{
    fs::File,
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use dwrite_render::DWriteRenderer;
use piece_table::PieceTable;
use uia_text::TextSnapshot;
use windows_sys::Win32::{
    Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{BeginPaint, BitBlt, EndPaint, InvalidateRect, PAINTSTRUCT, SRCCOPY},
    System::LibraryLoader::GetModuleHandleW,
    UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL},
    UI::WindowsAndMessaging::{
        CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DispatchMessageW, GWLP_USERDATA,
        GetClientRect, GetMessageW, GetWindowLongPtrW, IDC_IBEAM, LoadCursorW, MSG,
        PostQuitMessage, RegisterClassW, SW_SHOW, SetWindowLongPtrW, ShowWindow, TranslateMessage,
        WM_CHAR, WM_DESTROY, WM_GETOBJECT, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION,
        WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_PAINT, WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
    },
};

// Minimal `imm32.dll` declarations so Cargo.toml / Cargo.lock remain completely untouched.
type Himc = *mut core::ffi::c_void;
const GCS_COMPSTR: u32 = 0x0008;
const GCS_RESULTSTR: u32 = 0x0800;
const CFS_POINT: u32 = 0x0002;
const VK_BACK: u16 = 0x08;
const VK_RETURN: u16 = 0x0D;
const VK_Z: u16 = 0x5A;

#[repr(C)]
#[derive(Default)]
struct CompositionForm {
    dw_style: u32,
    pt_current_pos: POINT,
    rc_area: RECT,
}

#[link(name = "imm32")]
unsafe extern "system" {
    fn ImmGetContext(hwnd: HWND) -> Himc;
    fn ImmReleaseContext(hwnd: HWND, himc: Himc) -> i32;
    fn ImmGetCompositionStringW(
        himc: Himc,
        index: u32,
        buf: *mut core::ffi::c_void,
        buf_len: u32,
    ) -> i32;
    fn ImmSetCompositionWindow(himc: Himc, form: *const CompositionForm) -> i32;
}

const BENCH_FILE_BYTES: usize = 100 * 1024 * 1024;
const VIEWPORT_WIDTH: u32 = 1280;
const VIEWPORT_HEIGHT: u32 = 720;
const VIEWPORT_LINES: usize = 42;
const RENDER_WARMUP_FRAMES: usize = 20;
const RENDER_BENCH_FRAMES: usize = 200;

struct TempBenchFile {
    path: PathBuf,
}

impl TempBenchFile {
    fn create_100mb() -> io::Result<Self> {
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("lightpad_engine_spike_{pid}.txt"));
        let file = File::create(&path)?;
        let mut writer = BufWriter::with_capacity(1024 * 1024, file);
        let pattern = concat!(
            "00001 | fn render_line(ctx: &Ctx) { // LTR + العربية + 日本語 + 😀\n",
            "00002 |     let msg = \"Hello שלום 世界\";\n",
            "00003 |     ctx.draw_utf16(msg);\n",
            "00004 | }\n",
        );
        let chunk = pattern.repeat(4096);
        let mut written = 0usize;
        while written < BENCH_FILE_BYTES {
            let remaining = BENCH_FILE_BYTES - written;
            let take = remaining.min(chunk.len());
            writer.write_all(&chunk.as_bytes()[..take])?;
            written += take;
        }
        writer.flush()?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempBenchFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn duration_ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn percentile_ms(samples: &mut [Duration], pct: f64) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_unstable();
    let idx = (((samples.len() - 1) as f64) * pct).round() as usize;
    duration_ms(samples[idx.min(samples.len() - 1)])
}

fn run_benchmark() -> Result<(), String> {
    println!("=== Lightpad Wave 4A Engine Spike Benchmark (BL-163) ===");
    println!("Generating 100 MiB temporary test file...");
    let t_gen = Instant::now();
    let temp = TempBenchFile::create_100mb().map_err(|e| format!("create temp file: {e}"))?;
    println!(
        "  generated {} bytes in {:.2} ms",
        BENCH_FILE_BYTES,
        duration_ms(t_gen.elapsed())
    );

    // 1. Memory-mapped open (zero full-file scan).
    let t_open = Instant::now();
    let mut pt = PieceTable::open_file(temp.path()).map_err(|e| format!("open mmap: {e}"))?;
    let open_dur = t_open.elapsed();

    // 2. First viewport extraction (lines 0..42).
    let t_vp = Instant::now();
    let viewport = pt.viewport_text(0, VIEWPORT_LINES);
    let vp_dur = t_vp.elapsed();

    // 3. Edit latencies (insert start/mid/end, delete, undo, redo).
    let t_ins_start = Instant::now();
    pt.insert(0, "// inserted header at offset 0\n");
    let ins_start_dur = t_ins_start.elapsed();

    let mid = pt.len_bytes() / 2;
    let t_ins_mid = Instant::now();
    let mid_end = pt.insert(mid, "/* mid-file edit at 50 MiB */");
    let ins_mid_dur = t_ins_mid.elapsed();

    let end = pt.len_bytes();
    let t_ins_end = Instant::now();
    pt.insert(end, "\n// appended tail at 100 MiB\n");
    let ins_end_dur = t_ins_end.elapsed();

    let t_del = Instant::now();
    pt.delete(mid, mid_end);
    let del_dur = t_del.elapsed();

    let t_undo = Instant::now();
    let undone = pt.undo();
    let undo_dur = t_undo.elapsed();
    assert!(undone);

    let t_redo = Instant::now();
    let redone = pt.redo();
    let redo_dur = t_redo.elapsed();
    assert!(redone);

    // 4. Separate honest measurement: full 100 MiB newline scan (only if total line count needed).
    let t_scan = Instant::now();
    let total_lines = pt.index_all_lines();
    let scan_dur = t_scan.elapsed();

    println!("\n[Piece Table — 100 MiB Memory-Mapped File]");
    println!(
        "  open (mmap, lazy index) : {:>8.3} ms",
        duration_ms(open_dur)
    );
    println!(
        "  extract first {} lines  : {:>8.3} ms ({} bytes)",
        VIEWPORT_LINES,
        duration_ms(vp_dur),
        viewport.len()
    );
    println!(
        "  insert @ start (0 B)    : {:>8.3} ms",
        duration_ms(ins_start_dur)
    );
    println!(
        "  insert @ mid (50 MiB)   : {:>8.3} ms",
        duration_ms(ins_mid_dur)
    );
    println!(
        "  insert @ end (100 MiB)  : {:>8.3} ms",
        duration_ms(ins_end_dur)
    );
    println!(
        "  delete @ mid (50 MiB)   : {:>8.3} ms",
        duration_ms(del_dur)
    );
    println!(
        "  undo                    : {:>8.3} ms",
        duration_ms(undo_dur)
    );
    println!(
        "  redo                    : {:>8.3} ms",
        duration_ms(redo_dur)
    );
    println!(
        "  full newline scan (opt) : {:>8.3} ms ({} lines)",
        duration_ms(scan_dur),
        total_lines
    );

    // 5. BiDi sanity via real IDWriteTextLayout.
    let renderer = DWriteRenderer::new("Consolas", 13.5, VIEWPORT_WIDTH, VIEWPORT_HEIGHT)?;
    let bidi_sample = "func اسم() { return \"שלום + 日本語 + 😀\"; }";
    let bidi_layout = renderer
        .create_layout(bidi_sample, VIEWPORT_WIDTH as f32, 64.0)
        .map_err(|hr| format!("bidi layout hr=0x{hr:08x}"))?;
    let runs = bidi_layout
        .bidi_runs()
        .map_err(|hr| format!("bidi_runs hr=0x{hr:08x}"))?;
    let rtl_runs = runs.iter().filter(|r| r.is_rtl).count();
    let ltr_runs = runs.iter().filter(|r| !r.is_rtl).count();

    // 6. DirectWrite viewport render throughput (headless DIB target, 1280x720, 42 lines).
    let bg: COLORREF = 0x001E_1E1E; // RGB(30, 30, 30)
    let fg: COLORREF = 0x00D4_D4D4; // RGB(212, 212, 212)
    let utf16_vp: Vec<u16> = viewport.encode_utf16().collect();

    // Warmup
    for _ in 0..RENDER_WARMUP_FRAMES {
        let layout = renderer
            .create_layout_utf16(&utf16_vp, VIEWPORT_WIDTH as f32, VIEWPORT_HEIGHT as f32)
            .map_err(|hr| format!("warmup layout hr=0x{hr:08x}"))?;
        renderer
            .render_layout(&layout, bg, fg, 8.0, 4.0)
            .map_err(|hr| format!("warmup render hr=0x{hr:08x}"))?;
    }

    // 6a. Uncached (layout + ClearType draw per frame)
    let mut uncached_samples = Vec::with_capacity(RENDER_BENCH_FRAMES);
    for _ in 0..RENDER_BENCH_FRAMES {
        let t0 = Instant::now();
        let layout = renderer
            .create_layout_utf16(&utf16_vp, VIEWPORT_WIDTH as f32, VIEWPORT_HEIGHT as f32)
            .map_err(|hr| format!("bench layout hr=0x{hr:08x}"))?;
        renderer
            .render_layout(&layout, bg, fg, 8.0, 4.0)
            .map_err(|hr| format!("bench render hr=0x{hr:08x}"))?;
        uncached_samples.push(t0.elapsed());
    }
    let uncached_total: Duration = uncached_samples.iter().copied().sum();
    let uncached_avg = duration_ms(uncached_total) / RENDER_BENCH_FRAMES as f64;
    let uncached_p95 = percentile_ms(&mut uncached_samples, 0.95);
    let uncached_fps = 1000.0 / uncached_avg;

    // 6b. Cached layout (steady-state ClearType repaint / caret blink)
    let cached_layout = renderer
        .create_layout_utf16(&utf16_vp, VIEWPORT_WIDTH as f32, VIEWPORT_HEIGHT as f32)
        .map_err(|hr| format!("cached layout hr=0x{hr:08x}"))?;
    let mut cached_samples = Vec::with_capacity(RENDER_BENCH_FRAMES);
    for _ in 0..RENDER_BENCH_FRAMES {
        let t0 = Instant::now();
        renderer
            .render_layout(&cached_layout, bg, fg, 8.0, 4.0)
            .map_err(|hr| format!("cached render hr=0x{hr:08x}"))?;
        cached_samples.push(t0.elapsed());
    }
    let cached_total: Duration = cached_samples.iter().copied().sum();
    let cached_avg = duration_ms(cached_total) / RENDER_BENCH_FRAMES as f64;
    let cached_p95 = percentile_ms(&mut cached_samples, 0.95);
    let cached_fps = 1000.0 / cached_avg;

    println!(
        "\n[DirectWrite + GDI-Interop Renderer — {VIEWPORT_WIDTH}x{VIEWPORT_HEIGHT}, {VIEWPORT_LINES} lines, {RENDER_BENCH_FRAMES} frames]"
    );
    println!(
        "  BiDi mixed sample runs  : {} total ({} LTR, {} RTL)",
        runs.len(),
        ltr_runs,
        rtl_runs
    );
    println!(
        "  layout + render (cold)  : avg {:>6.3} ms | p95 {:>6.3} ms | {:>7.1} FPS",
        uncached_avg, uncached_p95, uncached_fps
    );
    println!(
        "  cached layout redraw    : avg {:>6.3} ms | p95 {:>6.3} ms | {:>7.1} FPS",
        cached_avg, cached_p95, cached_fps
    );

    Ok(())
}

/// IME pre-edit composition state kept separate from the piece table undo stack (`BL-116`).
#[derive(Default, Debug, PartialEq, Eq)]
struct ImeState {
    composing: bool,
    preedit: String,
    anchor_byte: usize,
}

impl ImeState {
    fn start(&mut self, caret_byte: usize) {
        self.composing = true;
        self.preedit.clear();
        self.anchor_byte = caret_byte;
    }

    fn update_preedit(&mut self, preedit: String) {
        self.composing = true;
        self.preedit = preedit;
    }

    fn commit(&mut self, committed: &str, pt: &mut PieceTable) -> usize {
        let next = pt.insert(self.anchor_byte, committed);
        self.preedit.clear();
        self.anchor_byte = next;
        next
    }

    fn end(&mut self) {
        self.composing = false;
        self.preedit.clear();
    }
}

fn decode_ime_utf16(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_ne_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

unsafe fn read_imm_string(himc: Himc, index: u32) -> Option<String> {
    let byte_len = unsafe { ImmGetCompositionStringW(himc, index, null_mut(), 0) };
    if byte_len < 0 {
        return None;
    }
    if byte_len == 0 {
        return Some(String::new());
    }
    let mut buf = vec![0u8; byte_len as usize];
    let got = unsafe {
        ImmGetCompositionStringW(
            himc,
            index,
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            byte_len as u32,
        )
    };
    if got <= 0 {
        return None;
    }
    buf.truncate(got as usize);
    Some(decode_ime_utf16(&buf))
}

struct SpikeWindow {
    pt: PieceTable,
    renderer: DWriteRenderer,
    snapshot: Arc<Mutex<TextSnapshot>>,
    caret_byte: usize,
    ime: ImeState,
}

impl SpikeWindow {
    fn new(width: u32, height: u32) -> Result<Self, String> {
        let initial = concat!(
            "Lightpad Wave 4A Engine Spike (DirectWrite + Piece Table + IME + UIA)\n",
            "Mixed BiDi: func اسم() { return \"שלום + 日本語 + 😀\"; }\n",
            "Type directly, try CJK IME composition, or press Ctrl+Z to undo.\n",
        );
        let pt = PieceTable::from_string(initial);
        let caret_byte = pt.len_bytes();
        let renderer = DWriteRenderer::new("Consolas", 14.0, width, height)?;
        let snapshot = Arc::new(Mutex::new(TextSnapshot::from_str(initial)));
        Ok(Self {
            pt,
            renderer,
            snapshot,
            caret_byte,
            ime: ImeState::default(),
        })
    }

    fn display_text(&mut self) -> String {
        let mut vp = self.pt.viewport_text(0, 60);
        if self.ime.composing && !self.ime.preedit.is_empty() {
            vp.push_str(&format!("\n[IME: {}]", self.ime.preedit));
        }
        vp
    }

    fn sync_uia_snapshot(&mut self) {
        let vp = self.pt.viewport_text(0, 60);
        let utf16: Vec<u16> = vp.encode_utf16().collect();
        let len = utf16.len();
        let mut snap = self.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snap.utf16 = utf16;
        snap.visible_start = 0;
        snap.visible_end = len;
        let sel = self.pt.byte_to_utf16(self.caret_byte).min(len);
        snap.sel_start = sel;
        snap.sel_end = sel;
    }

    fn update_ime_window(&self, hwnd: HWND) {
        let himc = unsafe { ImmGetContext(hwnd) };
        if himc.is_null() {
            return;
        }
        let form = CompositionForm {
            dw_style: CFS_POINT,
            pt_current_pos: POINT { x: 16, y: 80 },
            rc_area: RECT::default(),
        };
        unsafe {
            ImmSetCompositionWindow(himc, &form);
            ImmReleaseContext(hwnd, himc);
        }
    }
}

unsafe extern "system" fn spike_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut SpikeWindow;
    if msg == WM_GETOBJECT && !ptr.is_null() {
        let state = unsafe { &*ptr };
        if let Some(res) =
            uia_text::answer_wm_getobject(hwnd, wparam, lparam, Arc::clone(&state.snapshot))
        {
            return res;
        }
    }

    match msg {
        WM_SIZE if !ptr.is_null() => {
            let state = unsafe { &mut *ptr };
            let w = (lparam & 0xFFFF) as u32;
            let h = ((lparam >> 16) & 0xFFFF) as u32;
            let _ = state.renderer.resize(w, h);
            unsafe { InvalidateRect(hwnd, null_mut(), 0) };
            0
        }
        WM_IME_STARTCOMPOSITION if !ptr.is_null() => {
            let state = unsafe { &mut *ptr };
            state.ime.start(state.caret_byte);
            state.update_ime_window(hwnd);
            0
        }
        WM_IME_COMPOSITION if !ptr.is_null() => {
            let state = unsafe { &mut *ptr };
            let flags = lparam as u32;
            let himc = unsafe { ImmGetContext(hwnd) };
            if !himc.is_null() {
                if flags & GCS_COMPSTR != 0
                    && let Some(pre) = unsafe { read_imm_string(himc, GCS_COMPSTR) }
                {
                    state.ime.update_preedit(pre);
                }
                if flags & GCS_RESULTSTR != 0
                    && let Some(committed) = unsafe { read_imm_string(himc, GCS_RESULTSTR) }
                {
                    state.caret_byte = state.ime.commit(&committed, &mut state.pt);
                    state.sync_uia_snapshot();
                }
                unsafe { ImmReleaseContext(hwnd, himc) };
            }
            unsafe { InvalidateRect(hwnd, null_mut(), 0) };
            // Do not forward GCS_RESULTSTR to DefWindowProcW, or Windows translates it
            // into WM_IME_CHAR -> WM_CHAR and double-inserts committed CJK text.
            let pass_flags = flags & !GCS_RESULTSTR;
            if pass_flags == 0 {
                0
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, pass_flags as LPARAM) }
            }
        }
        WM_IME_ENDCOMPOSITION if !ptr.is_null() => {
            let state = unsafe { &mut *ptr };
            state.ime.end();
            unsafe { InvalidateRect(hwnd, null_mut(), 0) };
            0
        }
        WM_CHAR if !ptr.is_null() => {
            let state = unsafe { &mut *ptr };
            if let Some(ch) = char::from_u32(wparam as u32)
                && !ch.is_control()
            {
                let mut buf = [0u8; 4];
                let s = ch.encode_utf8(&mut buf);
                state.caret_byte = state.pt.insert(state.caret_byte, s);
                state.sync_uia_snapshot();
                unsafe { InvalidateRect(hwnd, null_mut(), 0) };
            }
            0
        }
        WM_KEYDOWN if !ptr.is_null() => {
            let state = unsafe { &mut *ptr };
            let vk = wparam as u16;
            if vk == VK_BACK && state.caret_byte > 0 {
                // Step back to the start of the previous UTF-8 code point.
                let probe_start = state.caret_byte.saturating_sub(4);
                let mut raw = Vec::with_capacity(4);
                state
                    .pt
                    .copy_bytes_range(probe_start, state.caret_byte, &mut raw);
                let mut back = 1usize;
                while back < raw.len() && (raw[raw.len() - back] & 0b1100_0000) == 0b1000_0000 {
                    back += 1;
                }
                let start = state.caret_byte.saturating_sub(back);
                state.pt.delete(start, state.caret_byte);
                state.caret_byte = start;
                state.sync_uia_snapshot();
                unsafe { InvalidateRect(hwnd, null_mut(), 0) };
            } else if vk == VK_RETURN {
                state.caret_byte = state.pt.insert(state.caret_byte, "\n");
                state.sync_uia_snapshot();
                unsafe { InvalidateRect(hwnd, null_mut(), 0) };
            } else if vk == VK_Z && (unsafe { GetKeyState(VK_CONTROL as i32) } < 0) {
                state.pt.undo();
                state.caret_byte = state.caret_byte.min(state.pt.len_bytes());
                state.sync_uia_snapshot();
                unsafe { InvalidateRect(hwnd, null_mut(), 0) };
            }
            0
        }
        WM_PAINT if !ptr.is_null() => {
            let state = unsafe { &mut *ptr };
            let mut ps = PAINTSTRUCT::default();
            let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
            let (w, h) = state.renderer.size();
            let text = state.display_text();
            if let Ok(layout) = state.renderer.create_layout(&text, w as f32, h as f32) {
                let _ = state
                    .renderer
                    .render_layout(&layout, 0x001E_1E1E, 0x00D4_D4D4, 12.0, 12.0);
                unsafe {
                    BitBlt(
                        hdc,
                        0,
                        0,
                        w as i32,
                        h as i32,
                        state.renderer.memory_dc(),
                        0,
                        0,
                        SRCCOPY,
                    );
                }
            }
            unsafe { EndPaint(hwnd, &ps) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn run_window() -> Result<(), String> {
    let class_name: Vec<u16> = "LightpadEngineSpike"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let title: Vec<u16> = "Lightpad Engine Spike (BL-163)"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let hinst = GetModuleHandleW(null_mut());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(spike_wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(null_mut(), IDC_IBEAM),
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            960,
            600,
            null_mut(),
            null_mut(),
            hinst,
            null_mut(),
        );
        if hwnd.is_null() {
            return Err("CreateWindowExW failed".into());
        }
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc);
        let state = Box::new(SpikeWindow::new(
            (rc.right - rc.left).max(1) as u32,
            (rc.bottom - rc.top).max(1) as u32,
        )?);
        let raw = Box::into_raw(state);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);
        ShowWindow(hwnd, SW_SHOW);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(raw));
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let res = if args.iter().any(|a| a == "--benchmark") {
        run_benchmark()
    } else {
        run_window()
    };
    if let Err(err) = res {
        eprintln!("engine_spike error: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use piece_table::{byte_to_utf16_str, utf16_to_byte_str};
    use uia_text::{DocumentProvider, TextRange};
    use windows_sys::Win32::UI::Accessibility::{
        TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start, TextUnit_Character,
        TextUnit_Line, TextUnit_Word,
    };

    #[test]
    fn piece_table_insert_delete_undo_redo_invariants() {
        let mut pt = PieceTable::from_string("Hello, World!");
        let mut model = String::from("Hello, World!");

        // Insert in middle (splits original piece).
        pt.insert(7, "🦀 Rust ");
        model.insert_str(7, "🦀 Rust ");
        assert_eq!(pt.to_string_lossy(), model);

        // Insert at start.
        pt.insert(0, ">>> ");
        model.insert_str(0, ">>> ");
        assert_eq!(pt.to_string_lossy(), model);

        // Coalescing append at end of add buffer.
        let end = pt.len_bytes();
        pt.insert(end, " A");
        let end = pt.len_bytes();
        pt.insert(end, "B");
        model.push_str(" AB");
        assert_eq!(pt.to_string_lossy(), model);

        // Delete across piece boundaries (Add ">>> ", Original "Hello, ", and Add "🦀").
        let del_end = model.find(" Rust").expect("find Rust marker");
        pt.delete(2, del_end);
        model.drain(2..del_end);
        assert_eq!(pt.to_string_lossy(), model);

        // Multi-step undo and redo.
        let snap_after_del = model.clone();
        assert!(pt.undo());
        assert!(pt.undo());
        assert!(pt.undo());
        assert!(pt.redo());
        assert!(pt.redo());
        assert!(pt.redo());
        assert_eq!(pt.to_string_lossy(), snap_after_del);

        // Full unwind back to original.
        while pt.undo() {}
        assert_eq!(pt.to_string_lossy(), "Hello, World!");
        assert!(!pt.can_undo());

        // New edit clears redo stack.
        assert!(pt.can_redo());
        pt.insert(0, "!");
        assert!(!pt.can_redo());
        assert_eq!(pt.to_string_lossy(), "!Hello, World!");
    }

    #[test]
    fn piece_table_utf16_offset_mapping_roundtrip() {
        let sample = "A漢😀שلو\u{0301}👩‍💻Z";
        let pt = PieceTable::from_string(sample);
        let mut u16_acc = 0usize;
        for (byte_idx, ch) in sample.char_indices() {
            assert_eq!(pt.byte_to_utf16(byte_idx), u16_acc);
            assert_eq!(pt.utf16_to_byte(u16_acc), byte_idx);
            assert_eq!(byte_to_utf16_str(sample, byte_idx), u16_acc);
            assert_eq!(utf16_to_byte_str(sample, u16_acc), byte_idx);
            u16_acc += ch.len_utf16();
        }
        assert_eq!(pt.byte_to_utf16(sample.len()), u16_acc);
        assert_eq!(pt.utf16_to_byte(u16_acc), sample.len());
    }

    #[test]
    fn piece_table_line_lookup_and_invalidation() {
        let mut pt = PieceTable::from_string("line0\nline1\r\nline2\nline3");
        assert_eq!(pt.line_start_byte(0), Some(0));
        assert_eq!(pt.line_start_byte(1), Some(6));
        assert_eq!(pt.line_start_byte(2), Some(13));
        assert_eq!(pt.line_start_byte(3), Some(19));
        assert_eq!(pt.line_start_byte(4), None);

        assert_eq!(pt.line_text(1).as_deref(), Some("line1"));
        assert_eq!(pt.line_at_byte(14), 2);

        // Insert a newline inside line1; lazy index must invalidate and re-scan cleanly.
        pt.insert(8, "\nSPLIT\n");
        assert_eq!(pt.line_text(1).as_deref(), Some("li"));
        assert_eq!(pt.line_text(2).as_deref(), Some("SPLIT"));
        assert_eq!(pt.line_text(3).as_deref(), Some("ne1"));
        assert_eq!(pt.line_text(4).as_deref(), Some("line2"));
    }

    #[test]
    fn mmap_100mb_open_and_edit_under_10ms() {
        let temp = TempBenchFile::create_100mb().expect("create 100 MiB temp file");

        let t_open = Instant::now();
        let mut pt = PieceTable::open_file(temp.path()).expect("mmap open");
        let open_elapsed = t_open.elapsed();
        assert_eq!(pt.len_bytes(), BENCH_FILE_BYTES);
        assert!(
            open_elapsed < Duration::from_millis(10),
            "100 MiB mmap open took {:.2} ms (limit 10 ms)",
            duration_ms(open_elapsed)
        );

        let t_edit = Instant::now();
        let inserted = "/* spike edit */";
        pt.insert(50 * 1024 * 1024, inserted);
        pt.delete(0, 10);
        assert!(pt.undo());
        let edit_elapsed = t_edit.elapsed();
        assert!(
            edit_elapsed < Duration::from_millis(10),
            "100 MiB insert+delete+undo took {:.2} ms (limit 10 ms)",
            duration_ms(edit_elapsed)
        );

        let mid_slice = pt.slice_string(50 * 1024 * 1024, 50 * 1024 * 1024 + inserted.len());
        assert_eq!(mid_slice, inserted);
    }

    #[test]
    fn directwrite_bidi_run_sanity() {
        let renderer = DWriteRenderer::new("Consolas", 14.0, 640, 128).expect("init DirectWrite");

        let ltr = renderer
            .create_layout("Hello, DirectWrite!", 640.0, 64.0)
            .expect("LTR layout")
            .bidi_runs()
            .expect("LTR bidi_runs");
        assert!(!ltr.is_empty());
        assert!(ltr.iter().all(|r| !r.is_rtl), "expected LTR only: {ltr:?}");

        let rtl = renderer
            .create_layout("مرحبا بالعالم", 640.0, 64.0)
            .expect("RTL layout")
            .bidi_runs()
            .expect("RTL bidi_runs");
        assert!(rtl.iter().any(|r| r.is_rtl), "expected RTL run: {rtl:?}");

        let mixed = renderer
            .create_layout("func اسم() { return \"שלום\"; }", 640.0, 64.0)
            .expect("mixed layout")
            .bidi_runs()
            .expect("mixed bidi_runs");
        assert!(
            mixed.iter().any(|r| !r.is_rtl),
            "expected LTR run: {mixed:?}"
        );
        assert!(
            mixed.iter().any(|r| r.is_rtl),
            "expected RTL run: {mixed:?}"
        );
    }

    #[test]
    fn ime_composition_commits_single_undo_step() {
        let mut pt = PieceTable::from_string("ab");
        let mut ime = ImeState::default();
        ime.start(1);
        ime.update_preedit("に".into());
        ime.update_preedit("にほ".into());
        // Pre-edit must not mutate the piece table or undo stack.
        assert_eq!(pt.to_string_lossy(), "ab");
        assert!(!pt.can_undo());

        let utf16_bytes: Vec<u8> = "日本".encode_utf16().flat_map(u16::to_ne_bytes).collect();
        let decoded = decode_ime_utf16(&utf16_bytes);
        assert_eq!(decoded, "日本");

        let caret = ime.commit(&decoded, &mut pt);
        ime.end();
        assert_eq!(pt.to_string_lossy(), "a日本b");
        assert_eq!(caret, 1 + "日本".len());

        // Single undo reverts the whole committed IME phrase.
        assert!(pt.undo());
        assert_eq!(pt.to_string_lossy(), "ab");
        assert!(!pt.can_undo());
    }

    #[test]
    fn uia_text_range_and_com_provider_headless() {
        let text = "hello 😀 world\nsecond line";
        let snap = Arc::new(Mutex::new(TextSnapshot::from_str(text)));

        // Pure range tests.
        let utf16 = snap.lock().unwrap().utf16.clone();
        let mut r = TextRange::new(6, 6, utf16.len());
        r.expand_to_enclosing_unit(TextUnit_Character, &utf16);
        assert_eq!(String::from_utf16_lossy(&r.text(&utf16, -1)), "😀");
        // Truncating to 1 UTF-16 code unit must not split the surrogate pair.
        assert_eq!(r.text(&utf16, 1).len(), 0);

        // Actual hand-written COM vtable calls (no HWND required).
        let doc = DocumentProvider::create(null_mut(), Arc::clone(&snap));
        let tp = uia_text::query_text_pattern(doc);
        let full = uia_text::call_get_document_range(tp);
        assert_eq!(uia_text::call_range_get_text(full, -1), text);

        let word = uia_text::call_range_clone(full);
        assert_eq!(
            uia_text::call_range_move_endpoint(
                word,
                TextPatternRangeEndpoint_End,
                TextUnit_Word,
                -2,
            ),
            -2
        );
        let hit = uia_text::call_range_find_text(full, "WORLD", false, true);
        assert!(!hit.is_null());
        assert_eq!(uia_text::call_range_get_text(hit, -1), "world");

        let line = uia_text::call_range_clone(hit);
        uia_text::call_range_expand(line, TextUnit_Line);
        assert_eq!(uia_text::call_range_get_text(line, -1), "hello 😀 world\n");

        assert!(
            uia_text::call_range_compare_endpoints(
                full,
                TextPatternRangeEndpoint_Start,
                hit,
                TextPatternRangeEndpoint_Start,
            ) < 0
        );

        uia_text::release_range(line);
        uia_text::release_range(hit);
        uia_text::release_range(word);
        uia_text::release_range(full);
        uia_text::doc_release_text(tp);
        uia_text::release_doc(doc);
    }

    #[test]
    fn viewport_text_preserves_leading_blank_lines_and_crlf() {
        let mut pt = PieceTable::from_string("\n\nhello");
        assert_eq!(pt.viewport_text(0, 3), "\n\nhello");
        assert_eq!(pt.viewport_text(0, 2), "\n");
        assert_eq!(pt.viewport_text(0, 1), "");

        let mut pt_crlf = PieceTable::from_string("\r\n\r\nhello\r\nworld\r\n");
        assert_eq!(pt_crlf.viewport_text(0, 4), "\n\nhello\nworld");
        assert_eq!(pt_crlf.viewport_text(0, 3), "\n\nhello");
        assert_eq!(pt_crlf.viewport_text(2, 2), "hello\nworld");

        let mut pt_single_nl = PieceTable::from_string("\n");
        assert_eq!(pt_single_nl.viewport_text(0, 1), "");
        assert_eq!(pt_single_nl.viewport_text(0, 2), "\n");
    }
}
