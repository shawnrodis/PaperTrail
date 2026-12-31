//! PaperTrail — Rust core (Rust logic, Flutter UI over a plain C ABI,
//! same pattern as File Namer AI: no codegen, just a cdylib the Dart
//! `ffi` package calls).
//!
//! Facsimile pipeline:
//!   1. Preflight: bundled Pdfium must load and local Ollama must
//!      have the vision model (qwen2.5vl by default). Either missing
//!      is a clear error and conversion stops — there is NO silent
//!      text-only reflow fallback and no placeholder pages.
//!   2. CPU render pool renders every page at 300 dpi with Pdfium
//!      and PNG-encodes it, feeding a bounded queue.
//!   3. One GPU vision worker sends pages to Ollama
//!      (`num_gpu: -1`, `keep_alive`) and gets layout JSON back:
//!      text/diagram/image/rule/box/table/badge/QR/section_bar
//!      blocks with bboxes. Obscured content is flagged, never
//!      guessed (see `layout`).
//!   4. CPU cleanup pool crops diagrams/images onto pure white and
//!      QR codes untouched, at their original bboxes.
//!   5. Rebuild at the original page sizes/positions: native
//!      selectable text, vector bars/boxes/rules/tables/badges,
//!      embedded crops. Written to a temp file first.
//!   6. Verification renders the output and compares ink, text,
//!      overlap, and miscrop against the source; only then is the
//!      temp file moved into place. Stage timings and CPU/GPU
//!      utilization land in the JSON report (`pipeline`, per-page
//!      `timings`; GPU via NVML/nvidia-smi/AMD sysfs/IOAccelerator when available).
//!
//! C ABI (all returned strings are heap-allocated; free each with
//! `pt_free_string`):
//!   char* pt_version()
//!   void  pt_free_string(char*)
//!   char* pt_ollama_check(const char* url, const char* model)  -> JSON
//!   char* pt_convert(const char* input, const char* output,
//!                    const char* url, const char* model)       -> JSON
//!   char* pt_convert_ex(..., const char* preset)  manual|receipt|form|book
//!   char* pt_render_page_png(path, page, dpi)     review rendering
//!   char* pt_retry_page(in, out, page, url, model, flags, preset)
//!   char* pt_undo_page(output, page) / pt_list_versions(output)
//!   char* pt_export_training_bundle(spec_json, zip_path)
//!   char* pt_benchmark(manifest_path, url, model)
//! NULL/empty url or model means the defaults below. Nothing here
//! panics across the FFI boundary; failures come back as JSON with
//! `"ok": false` and an `"error"` message, and no output file is
//! written or left behind.

mod carryover;
mod crash;
pub mod delta;
mod fonts;
mod cleanup;
mod geometry;
mod layout;
mod pipeline;
mod progress;
mod rebuild;
mod repair;
mod selftest;
mod spawnlog;
mod staged;
pub use staged::helper_main as staged_helper_main;
mod training;
mod render;
mod verify;
mod vision;

use serde::Serialize;
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_OLLAMA_URL: &str = "http://localhost:11434";
const DEFAULT_MODEL: &str = "qwen2.5vl";

// ---------------------------------------------------------------- helpers

fn cstr_to_string(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let s = unsafe { CStr::from_ptr(p) }.to_string_lossy().trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

fn to_c_string(s: String) -> *mut c_char {
    // JSON/version strings never contain NUL; strip defensively anyway.
    let clean: String = s.chars().filter(|c| *c != '\0').collect();
    CString::new(clean)
        .unwrap_or_else(|_| CString::new("{\"ok\":false,\"error\":\"encoding\"}").unwrap())
        .into_raw()
}

fn json_string<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v)
        .unwrap_or_else(|e| format!("{{\"ok\":false,\"error\":\"json: {e}\"}}"))
}

/// Real Downloads folder via SHGetKnownFolderPath
/// (FOLDERID_Downloads), so a redirected Downloads matches
/// Explorer. Never a reg.exe child reading User Shell
/// Folders — that spawn shape is a Defender trigger.
fn downloads_dir() -> Option<String> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        use windows_sys::Win32::UI::Shell::{
            SHGetKnownFolderPath, FOLDERID_Downloads,
        };
        unsafe {
            let mut path: windows_sys::core::PWSTR =
                std::ptr::null_mut();
            let hr = SHGetKnownFolderPath(
                &FOLDERID_Downloads, 0, std::ptr::null_mut(),
                &mut path);
            if hr < 0 || path.is_null() { return None; }
            let mut len = 0usize;
            while *path.add(len) != 0 { len += 1; }
            let s = String::from_utf16_lossy(
                std::slice::from_raw_parts(path, len));
            CoTaskMemFree(path as *const core::ffi::c_void);
            (!s.is_empty()).then_some(s)
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Open a URL in the default browser via ShellExecuteW:
/// one argument, query ampersands intact, no rundll32/cmd
/// child. Err carries the ShellExecute result code.
fn open_url(url: &str) -> Result<(), String> {
    if url.trim().is_empty() {
        return Err("empty url".into());
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
        let wide = |s: &str| -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        };
        let verb = wide("open");
        let target = wide(url);
        let rc = unsafe {
            ShellExecuteW(std::ptr::null_mut(), verb.as_ptr(),
                          target.as_ptr(), std::ptr::null(),
                          std::ptr::null(), SW_SHOWNORMAL)
        };
        if rc as isize > 32 { Ok(()) }
        else { Err(format!("ShellExecuteW result {}", rc as isize)) }
    }
    #[cfg(not(windows))]
    {
        Err("open_url is Windows-only".into())
    }
}

/// Foreground window covers its monitor (fullscreen game /
/// video), via user32 directly. Replaces a PowerShell
/// Add-Type P/Invoke probe — compiling C# in a hidden
/// PowerShell child is a textbook Defender trigger.
fn is_fullscreen() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromWindow, MONITORINFO,
            MONITOR_DEFAULTTONEAREST,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetClassNameW, GetForegroundWindow, GetWindowRect,
        };
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_null() { return false; }
            let mut class = vec![0u16; 64];
            let n = GetClassNameW(hwnd, class.as_mut_ptr(),
                                  class.len() as i32);
            if n > 0 {
                let name = String::from_utf16_lossy(
                    &class[..n as usize]);
                if name == "Progman" || name == "WorkerW" {
                    return false;
                }
            }
            let mut rect: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd, &mut rect) == 0 {
                return false;
            }
            let monitor = MonitorFromWindow(
                hwnd, MONITOR_DEFAULTTONEAREST);
            if monitor.is_null() { return false; }
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize =
                std::mem::size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(monitor, &mut info) == 0 {
                return false;
            }
            let m = info.rcMonitor;
            rect.left <= m.left && rect.top <= m.top
                && rect.right >= m.right && rect.bottom >= m.bottom
        }
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Spawn a GUI exe (the update helper cache copy, or
/// `ollama serve`) with no console: CREATE_NO_WINDOW only.
/// No detached flag — a GUI/console child with a hidden
/// console survives the parent exiting without it, and
/// detached+hidden is a Defender trigger shape.
fn spawn_hidden_exe(program: &str, arg: &str) -> Result<u32, String> {
    if program.trim().is_empty() {
        return Err("empty program path".into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let child = std::process::Command::new(program)
            .arg(arg)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .spawn()
            .map_err(|e| format!("could not spawn helper: {e}"))?;
        Ok(child.id())
    }
    #[cfg(not(windows))]
    {
        let _ = arg;
        Err("hidden exe spawn is Windows-only".into())
    }
}

/// Run a console tool (winget) capturing output,
/// CREATE_NO_WINDOW so Dart's Process.run console flash never
/// happens. Returns (code, stdout, stderr, pid).
fn run_hidden(program: &str, args: &[String])
    -> Result<(i32, String, String, u32), String> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let child = cmd.spawn()
        .map_err(|e| format!("could not run {program}: {e}"))?;
    let pid = child.id();
    let out = child.wait_with_output()
        .map_err(|e| format!("could not run {program}: {e}"))?;
    Ok((out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(), pid))
}

fn norm_url(url: Option<String>) -> String {
    url.unwrap_or_else(|| DEFAULT_OLLAMA_URL.to_string())
        .trim_end_matches('/')
        .to_string()
}

fn norm_model(model: Option<String>) -> String {
    model.unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

// ----------------------------------------------------------------- Ollama

#[derive(Serialize)]
struct OllamaCheck {
    ok: bool,
    reachable: bool,
    url: String,
    model: String,
    model_present: bool,
    models: Vec<String>,
    error: Option<String>,
}

/// Probe `{url}/api/tags`. Never errors out: unreachable is a result.
fn ollama_check(url: &str, model: &str) -> OllamaCheck {
    let mut out = OllamaCheck {
        ok: false,
        reachable: false,
        url: url.to_string(),
        model: model.to_string(),
        model_present: false,
        models: Vec::new(),
        error: None,
    };
    let client = match reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            out.error = Some(format!("http client: {e}"));
            return out;
        }
    };
    match client.get(format!("{url}/api/tags")).send() {
        Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>() {
            Ok(v) => {
                out.reachable = true;
                if let Some(arr) = v.get("models").and_then(|m| m.as_array()) {
                    out.models = arr
                        .iter()
                        .filter_map(|m| m.get("name").and_then(|n| n.as_str()))
                        .map(|s| s.to_string())
                        .collect();
                }
                // "qwen2.5vl" should match an installed "qwen2.5vl:latest".
                out.model_present = out.models.iter().any(|m| {
                    m == model
                        || m.split(':').next() == Some(model)
                        || model.split(':').next() == Some(m.as_str())
                });
                out.ok = out.model_present;
                if !out.model_present {
                    out.error = Some(format!(
                        "Ollama is reachable but model '{model}' is not installed \
                         (try: ollama pull {model})"
                    ));
                }
            }
            Err(e) => out.error = Some(format!("bad /api/tags reply: {e}")),
        },
        Ok(resp) => out.error = Some(format!("Ollama replied HTTP {}", resp.status())),
        Err(e) => out.error = Some(format!("Ollama unreachable at {url}: {e}")),
    }
    out
}

/// One-line aggregate of per-page stage timings for the log:
/// per-page detail already exists, this is the scan-friendly
/// total (slowest page named, retry-needed counted).
fn convert_summary_line(report: &ConvertReport) -> String {
    let n = report.page_reports.len().max(1) as u64;
    let (mut render, mut vision, mut cleanup, mut verify) =
        (0u64, 0u64, 0u64, 0u64);
    let mut slowest: Option<(u32, u64)> = None;
    for pr in &report.page_reports {
        render += pr.timings.render_ms;
        vision += pr.timings.vision_ms;
        cleanup += pr.timings.cleanup_ms;
        verify += pr.timings.verify_ms;
        let total = pr.timings.render_ms + pr.timings.vision_ms
            + pr.timings.cleanup_ms + pr.timings.verify_ms;
        if slowest.map(|(_, t)| total > t).unwrap_or(true) {
            slowest = Some((pr.page, total));
        }
    }
    let retry_needed = report.page_reports.iter()
        .filter(|pr| pr.verification.as_ref()
            .and_then(|v| v.needs_retry()).is_some()).count();
    let (slow_page, slow_ms) = slowest.unwrap_or((0, 0));
    format!(
        "convert summary: {} page(s), avg render {}ms vision {}ms cleanup {}ms verify {}ms, slowest page {} ({}ms), sparse={}, empty={}, retry_needed={}",
        report.page_reports.len(),
        render / n, vision / n, cleanup / n, verify / n,
        slow_page, slow_ms,
        report.sparse_pages.len(), report.empty_pages.len(),
        retry_needed)
}

// ---------------------------------------------------------------- convert

#[derive(Serialize, Default)]
struct PageTimingsJson {
    render_ms: u64,
    png_encode_ms: u64,
    vision_queue_wait_ms: u64,
    vision_ms: u64,
    cleanup_ms: u64,
    verify_ms: u64,
}

#[derive(Serialize)]
struct PageReport {
    page: u32,
    width_pt: f32,
    height_pt: f32,
    /// Block counts by kind, e.g. {"text": 12, "diagram": 2, ...}
    blocks: BTreeMap<String, usize>,
    /// Crop cleanup mode per crop block index, e.g. {"2":"bilevel","5":"qr-untouched"}
    crop_modes: BTreeMap<String, String>,
    obscured_blocks: usize,
    min_block_confidence: Option<f32>,
    layout_text_chars: usize,
    output_text_chars: usize,
    sparse: bool,
    empty: bool,
    /// Always "vision-layout": there is no other source.
    source: String,
    timings: PageTimingsJson,
    verification: Option<verify::PageVerification>,
    warnings: Vec<String>,
    geometry_notes: Vec<String>,
    repair_notes: Vec<String>,
    /// Per-block boxes + effective confidence for the heatmap overlay.
    block_boxes: Vec<BlockBoxJson>,
    detail_log: Vec<String>,
}

#[derive(Serialize)]
struct BlockBoxJson {
    kind: String,
    bbox: [f32; 4],
    /// Vision confidence when reported.
    vision_confidence: Option<f32>,
    /// Effective confidence: vision value, else a heuristic
    /// penalized for obscured/miscrop/overlap signals.
    confidence: f32,
    obscured: bool,
}

#[derive(Serialize)]
struct ConvertReport {
    ok: bool,
    version: String,
    /// Always "facsimile".
    mode: String,
    input: String,
    output: String,
    input_pages: usize,
    output_pages: usize,
    /// Output page count (the UI reads `pages` as a number).
    pages: usize,
    render_dpi: f32,
    pdfium_build: String,
    layout_text_chars: usize,
    /// Selectable chars found by re-opening the output (verification).
    output_text_chars: usize,
    empty_pages: Vec<u32>,
    sparse_pages: Vec<u32>,
    obscured_blocks: usize,
    ollama_reachable: bool,
    ollama_model: String,
    ollama_model_present: bool,
    /// Pages laid out by the vision model (= input pages on success).
    vision_pages: usize,
    /// Back-compat alias for vision_pages.
    ollama_pages_cleaned: usize,
    page_reports: Vec<PageReport>,
    pipeline: Option<pipeline::PipelineStats>,
    /// Clickable link annotations recreated from vision/URL text.
    link_annotations: usize,
    preset: String,
    /// Metadata/bookmarks/form fields/source links carried over.
    carryover: Option<carryover::CarryOver>,
    /// Human-readable lines for the UI log pane.
    log: Vec<String>,
    warnings: Vec<String>,
    renderer_note: String,
    error: Option<String>,
}

impl ConvertReport {
    fn new(input: &str, output: &str, model: &str) -> Self {
        Self {
            ok: false,
            version: VERSION.to_string(),
            mode: "facsimile".to_string(),
            input: input.to_string(),
            output: output.to_string(),
            input_pages: 0,
            output_pages: 0,
            pages: 0,
            render_dpi: render::RENDER_DPI,
            pdfium_build: render::PDFIUM_BUILD.to_string(),
            layout_text_chars: 0,
            output_text_chars: 0,
            empty_pages: Vec::new(),
            sparse_pages: Vec::new(),
            obscured_blocks: 0,
            ollama_reachable: false,
            ollama_model: model.to_string(),
            ollama_model_present: false,
            vision_pages: 0,
            ollama_pages_cleaned: 0,
            page_reports: Vec::new(),
            pipeline: None,
            link_annotations: 0,
            preset: "manual".to_string(),
            carryover: None,
            log: Vec::new(),
            warnings: Vec::new(),
            renderer_note: format!(
                "Pdfium {} bundled beside the app; pages rendered at {} dpi",
                render::PDFIUM_BUILD,
                render::RENDER_DPI as u32
            ),
            error: None,
        }
    }
}

fn convert(input: &str, output: &str, url: &str, model: &str) -> ConvertReport {
    convert_preset(input, output, url, model, layout::Preset::Manual)
}

fn convert_preset(
    input: &str,
    output: &str,
    url: &str,
    model: &str,
    preset: layout::Preset,
) -> ConvertReport {
    // Heartbeat: stage entry/exit is logged by progress; this
    // thread adds a 5s alive line naming the current stage, so
    // a hang shows exactly where it stopped. Drained into log.
    let hb_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hb = {
        let stop = hb_stop.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(5));
                if stop.load(std::sync::atomic::Ordering::SeqCst) { break; }
                let snap: serde_json::Value = serde_json::from_str(
                    &progress::snapshot_json()).unwrap_or_default();
                let num = |k: &str| snap[k].as_f64()
                    .map(|v| format!("{v:.0}"))
                    .unwrap_or_else(|| "-".into());
                progress::log_line(format!(
                    "heartbeat t={}s stage={} page={}/{} frac={:.2} stage_ms={} since_change_ms={} stalled={} cpu={}% gpu={}% ram={}/{}MiB vram={}/{}MiB detail={}",
                    t0.elapsed().as_secs(),
                    snap["stage"].as_str().unwrap_or("?"),
                    snap["page"], snap["total"],
                    snap["fraction"].as_f64().unwrap_or(0.0),
                    snap["stage_ms"], snap["since_change_ms"],
                    snap["stalled"],
                    num("live_cpu_pct"), num("live_gpu_pct"),
                    num("live_ram_used_mib"), num("live_ram_total_mib"),
                    num("live_gpu_mem_used_mib"),
                    num("live_gpu_mem_total_mib"),
                    snap["detail"].as_str().unwrap_or("")));
            }
        })
    };
    let mut report = convert_inner(input, output, url, model, preset);
    hb_stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = hb.join();
    progress::finish(report.error.clone());
    report.preset = preset.as_str().to_string();
    report.pages = report.output_pages;
    let mut log = progress::drain_heartbeat();
    if report.ok {
        log.push(format!(
            "{} page(s) in, {} page(s) out (facsimile, {} dpi), {} selectable chars verified",
            report.input_pages,
            report.output_pages,
            report.render_dpi as u32,
            report.output_text_chars
        ));
        if let Ok(m) = std::fs::metadata(output) {
            log.push(format!("export: output {} bytes", m.len()));
        }
        if let Some(p) = &report.pipeline {
            log.push(format!(
                "pipeline: wall {} ms | render {} ms | png {} ms | vision {} ms \
                 (queue wait {} ms) | cleanup {} ms | rebuild {} ms | verify {} ms",
                p.wall_ms,
                p.render_total_ms,
                p.png_encode_total_ms,
                p.vision_total_ms,
                p.vision_queue_wait_total_ms,
                p.cleanup_total_ms,
                p.rebuild_ms,
                p.verify_total_ms
            ));
            log.push(format!(
                "cpu pools: {}+{} workers, utilization {:.0}%{} | gpu: {}",
                p.cpu_workers_render,
                p.cpu_workers_cleanup,
                p.cpu_pool_utilization * 100.0,
                p.process_cpu_ms
                    .map(|ms| format!(", process cpu {ms} ms"))
                    .unwrap_or_default(),
                match (p.gpu_util_avg_pct, p.gpu_util_max_pct) {
                    (Some(avg), Some(max)) => format!(
                        "avg {avg:.0}%, max {max:.0}% ({} samples)",
                        p.gpu_samples
                    ),
                    _ => p.gpu_note.clone(),
                }
            ));
        }
        if let Some(p) = &report.pipeline {
            if p.resumed_pages > 0 {
                log.push(format!(
                    "{} page(s) resumed from checkpoint (vision not re-run)",
                    p.resumed_pages));
            }
        }
        if report.link_annotations > 0 {
            log.push(format!(
                "{} clickable link annotation(s) recreated",
                report.link_annotations
            ));
        }
        if let Some(c) = &report.carryover {
            if c.bookmarks
                + c.form_fields
                + c.source_links
                + c.metadata_fields
                + c.annotations
                + c.embedded_files
                > 0
            {
                log.push(format!(
                    "carried over: {} metadata field(s){}, {} bookmark(s), {} form field(s), {} source link(s), {} annotation(s), {} embedded file(s)",
                    c.metadata_fields,
                    if c.xmp_metadata { " + XMP" } else { "" },
                    c.bookmarks,
                    c.form_fields,
                    c.source_links,
                    c.annotations,
                    c.embedded_files
                ));
            }
            if c.signatures_not_carried > 0 {
                log.push(format!(
                    "{} signed signature field(s) recreated unsigned and signable — a cryptographic signature cannot survive a rebuild",
                    c.signatures_not_carried
                ));
            }
        }
        if report.obscured_blocks > 0 {
            log.push(format!(
                "{} obscured block(s) left blank and flagged — not guessed",
                report.obscured_blocks
            ));
        }
    }
    for pr in &report.page_reports {
        for w in &pr.warnings {
            log.push(format!("page {}: {w}", pr.page));
        }
        for d in &pr.detail_log {
            log.push(format!("page {}: {d}", pr.page));
        }
    }
    log.extend(report.warnings.iter().cloned());
    if let Some(e) = &report.error {
        log.push(format!("error: {e}"));
    }
    report.log = log;
    report
}

fn convert_inner(input: &str, output: &str, url: &str, model: &str, preset: layout::Preset) -> ConvertReport {
    let mut report = ConvertReport::new(input, output, model);
    let in_path = Path::new(input);
    let out_path = Path::new(output);
    if !in_path.is_file() {
        report.error = Some(format!("input file not found: {input}"));
        return report;
    }
    // In-place overwrite (output keeps the original filename in
    // the same folder): work from a temp copy of the source so
    // auto-retry/carry-over never read the rebuilt file as the
    // source. The temp copy is removed at the end.
    let same_file = match (std::fs::canonicalize(in_path),
                           std::fs::canonicalize(out_path)) {
        (Ok(a), Ok(b)) => a == b,
        _ => out_path == in_path,
    };
    let source_copy: Option<PathBuf> = if same_file {
        let tmp = std::env::temp_dir().join(format!(
            "papertrail-source-{}-{}.pdf", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos()).unwrap_or(0)));
        match std::fs::copy(in_path, &tmp) {
            Ok(_) => Some(tmp),
            Err(e) => {
                report.error = Some(format!(
                    "could not stage in-place overwrite: {e}"));
                return report;
            }
        }
    } else { None };
    let in_path_owned;
    let in_path = if let Some(tmp) = &source_copy {
        in_path_owned = tmp.clone();
        &in_path_owned
    } else { in_path };

    // Preflight 1: Pdfium + readable source geometry.
    let sizes = match render::page_sizes(in_path) {
        Ok(s) => s,
        Err(e) => {
            report.error = Some(e);
            return report;
        }
    };
    report.input_pages = sizes.len();
    progress::log_line(format!(
        "convert start: {} page(s), preset={}, model={model}, \
         core={}, pdfium={}, render_dpi={}",
        sizes.len(), preset.as_str(), crate::selftest::core_build(),
        render::PDFIUM_BUILD, render::RENDER_DPI as u32));

    // Preflight 2: Ollama + vision model. No model, no conversion —
    // a text-only reflow would silently lose the layout, diagrams,
    // and every scanned page, so it is not offered as a fallback.
    let check_t = Instant::now();
    let check = ollama_check(url, model);
    progress::log_line(format!(
        "ollama preflight: reachable={} model_present={} \
         models={} elapsed_ms={}",
        check.reachable, check.model_present, check.models.len(),
        check_t.elapsed().as_millis()));
    report.ollama_reachable = check.reachable;
    report.ollama_model_present = check.model_present;
    if !check.reachable || !check.model_present {
        report.error = Some(format!(
            "{} Conversion stopped: PaperTrail needs the local vision model \
             '{model}' to read page layout, and will not fall back to a \
             text-only reflow. Start Ollama and run: ollama pull {model}",
            check.error.as_deref().unwrap_or("Ollama unavailable.")
        ));
        return report;
    }

    // Render -> vision -> cleanup, in parallel (see pipeline).
    // Completed pages checkpoint beside the output; a failed run
    // keeps them and the next run resumes instead of redoing
    // finished pages. Removed only after verified success below.
    let checkpoint_dir: PathBuf = {
        let mut s = out_path.as_os_str().to_os_string();
        s.push(".papertrail-checkpoint");
        PathBuf::from(s)
    };
    let pipeline_out = match pipeline::run_pipeline_preset(
        in_path, &sizes, url, model, preset, Some(&checkpoint_dir)) {
        Ok(o) => o,
        Err(e) => {
            report.error = Some(format!(
                "{e} Completed pages are checkpointed beside the output —                  run the same conversion again to resume where it stopped."));
            return report;
        }
    };
    let mut pages = pipeline_out.pages;
    let mut stats = pipeline_out.stats;
    report.vision_pages = pages.len();
    report.ollama_pages_cleaned = pages.len();

    // Rebuild to a temp file beside the output; only a verified
    // document is moved into place, so a failure never leaves a
    // partial or placeholder PDF at the output path.
    // Temp rebuild lives in the OS temp dir, never beside the
    // output (a .papertrail-tmp.pdf was left in Downloads).
    let tmp_path: PathBuf = std::env::temp_dir().join(format!(
        "papertrail-{}-{}.pdf", std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos()).unwrap_or(0)));
    let title = Path::new(input)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "PaperTrail".to_string());
    if progress::cancelled() {
        report.error = Some("cancelled by user".into()); return report;
    }
    progress::doc_stage("rebuild", 0.3);
    let t = Instant::now();
    // Watchdog: rebuild runs on a thread; a wedged rebuild
    // (e.g. font-fit oscillation) errors out instead of hanging
    // at 97% forever. Output is untouched (temp file only).
    let rebuild_result = {
        let pages_arc = std::sync::Arc::new(std::mem::take(&mut pages));
        let (tx, rx) = std::sync::mpsc::channel();
        {
            let pages_arc = pages_arc.clone();
            let tmp = tmp_path.clone(); let title = title.clone();
            std::thread::spawn(move || {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                    || rebuild::rebuild_pdf(&pages_arc, &tmp, &title)))
                    .unwrap_or_else(|_| Err("rebuild panicked".to_string()));
                let _ = tx.send(r);
            });
        }
        let budget = Duration::from_secs(60 + 30 * pages_arc.len() as u64);
        let r = loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(r) => break r,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if progress::cancelled() {
                        break Err("cancelled by user".to_string());
                    }
                    if t.elapsed() > budget {
                        progress::log_line(format!(
                            "watchdog: rebuild exceeded {:?}, abandoning", budget));
                        break Err(format!(
                            "rebuild watchdog: no completion in {}s — conversion stopped, output untouched. Export a training bundle / send logs.",
                            budget.as_secs()));
                    }
                }
                Err(e) => break Err(format!("rebuild thread lost: {e}")),
            }
        };
        // Ok => thread finished, unwrap succeeds. Err/watchdog
        // => wedged thread may still hold it; pages unused then.
        pages = std::sync::Arc::try_unwrap(pages_arc).unwrap_or_default();
        r
    };
    progress::log_line(format!("stage exit: rebuild {}ms", t.elapsed().as_millis()));
    stats.rebuild_ms = t.elapsed().as_millis() as u64;
    match rebuild_result {
        Ok(n) => report.output_pages = n,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            report.pipeline = Some(stats);
            report.error = Some(e);
            return report;
        }
    }
    if report.output_pages != report.input_pages {
        let _ = std::fs::remove_file(&tmp_path);
        report.pipeline = Some(stats);
        report.error = Some(format!(
            "internal fault: rebuilt {} pages for {} source pages; output not written",
            report.output_pages, report.input_pages
        ));
        return report;
    }

    report.link_annotations = rebuild::count_links(&pages);
    // Carry over metadata/bookmarks/form fields/source links.
    // Failure here is reported as a warning, not fatal: the
    // facsimile itself is intact.
    progress::doc_stage("carryover", 0.45);
    match carryover::apply_carryover(in_path, &tmp_path) {
        Ok(c) => report.carryover = Some(c),
        Err(e) => report
            .warnings
            .push(format!("metadata/bookmark/form carry-over failed: {e}")),
    }

    progress::doc_stage("text-layer", 0.55);
    // Selectable-text safety net before verification counts it.
    match rebuild::ensure_selectable_text(&tmp_path, &pages) {
        Ok(n) if n > 0 => report.warnings.push(format!(
            "visible text did not extract cleanly; added an invisible              selectable-text layer ({n} chars) so the output stays searchable")),
        Ok(_) => {}
        Err(e) => report.warnings.push(format!("selectable-text pass failed: {e}")),
    }
    progress::doc_stage("verify", 0.7);
    // Verification: output ink masks (CPU pool) + selectable text.
    let verify_start = Instant::now();
    let masks = match pipeline::render_output_masks(&tmp_path, &pages) {
        Ok(m) => m,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            report.pipeline = Some(stats);
            report.error = Some(e);
            return report;
        }
    };
    let output_texts: Vec<String> = match lopdf::Document::load(&tmp_path) {
        Ok(doc) => (1..=pages.len() as u32)
            .map(|n| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    doc.extract_text(&[n]).unwrap_or_default()
                }))
                .unwrap_or_default()
            })
            .collect(),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_path);
            report.pipeline = Some(stats);
            report.error = Some(format!("verification could not re-open the rebuilt PDF: {e}"));
            return report;
        }
    };

    // Source embedded text (when the scan has a text layer) is
    // ground truth for the zero-added / 100%-retained audit.
    let source_texts: Vec<String> = lopdf::Document::load(in_path)
        .map(|doc| (1..=pages.len() as u32)
            .map(|n| std::panic::catch_unwind(std::panic::AssertUnwindSafe(||
                doc.extract_text(&[n]).unwrap_or_default())).unwrap_or_default())
            .collect())
        .unwrap_or_default();

    for (i, page) in pages.iter_mut().enumerate() {
        let (mask, verify_ms) = &masks[i];
        page.timings.verify_ms = *verify_ms;
        let mut verification = verify::verify_page(page, mask, &output_texts[i]);
        if let Some(src) = source_texts.get(i).filter(|t| t.trim().len() > 40) {
            let (retained, _, dropped, added, _) =
                verify::text_diff(src, &page.layout.expected_text());
            if retained < 0.98 {
                // Counts only: log lines never carry document
                // words (the bundle is meant to be sendable).
                verification.warnings.push(format!(
                    "retained {:.0}% of source text layer; {} dropped token(s)",
                    retained * 100.0, dropped.len()));
            }
            // Added-vs-source is noisy (diagram-internal text etc.),
            // so only flag annotation-style additions.
            let suspicious: Vec<&String> = added.iter().filter(|t|
                ["footnote","tip","note","illegible","obscured"].contains(&t.as_str()))
                .collect();
            if !suspicious.is_empty() {
                verification.warnings.push(format!(
                    "possible added annotation not in source: {} token(s)",
                    suspicious.len()));
            }
        }
        let layout_text = page.layout.expected_text();
        let layout_chars = layout_text.chars().count();
        let output_chars = output_texts[i].chars().count();
        report.layout_text_chars += layout_chars;
        report.output_text_chars += output_chars;
        report.obscured_blocks += page.layout.obscured_count();
        let empty = page.layout.blocks.is_empty();
        let sparse = layout_chars < 20;
        if empty {
            report.empty_pages.push((i + 1) as u32);
        }
        if sparse {
            report.sparse_pages.push((i + 1) as u32);
        }
        let mut blocks: BTreeMap<String, usize> = BTreeMap::new();
        for kind in [
            layout::BlockKind::Text,
            layout::BlockKind::Diagram,
            layout::BlockKind::Image,
            layout::BlockKind::Rule,
            layout::BlockKind::Box,
            layout::BlockKind::Table,
            layout::BlockKind::Badge,
            layout::BlockKind::Qr,
            layout::BlockKind::SectionBar,
        ] {
            let n = page.layout.count(kind);
            if n > 0 {
                blocks.insert(kind.as_str().to_string(), n);
            }
        }
        let crop_modes: BTreeMap<String, String> = page
            .crops
            .iter()
            .enumerate()
            .filter_map(|(bi, c)| c.as_ref().map(|c| (bi.to_string(), c.mode.to_string())))
            .collect();
        let mut warnings = page.layout.warnings.clone();
        warnings.extend(page.geometry_notes.iter().cloned());
        warnings.extend(page.repair_notes.iter().cloned());
        warnings.extend(verification.warnings.iter().cloned());
        if empty {
            warnings.push(
                "vision model reported no blocks on this page; page rebuilt blank".to_string(),
            );
        }
        let mut detail_log = vec![format!(
            "verify: mae {:.3} ink_ratio {:.2} recall {:.0}% precision {:.0}% \
             missing_cells {} extra_cells {} overlaps {} miscrops {} \
             timings render {}ms vision {}ms cleanup {}ms verify {}ms",
            verification.ink_grid_mae, verification.ink_ratio,
            verification.text_token_recall * 100.0,
            verification.text_precision * 100.0,
            verification.missing_ink_cells, verification.extra_ink_cells,
            verification.overlaps.len(), verification.miscrops.len(),
            page.timings.render_ms, page.timings.vision_ms,
            page.timings.cleanup_ms, page.timings.verify_ms)];
        {
            // Layout decisions as counts: blocks by kind,
            // table shape, crops claimed. No text.
            let kinds: Vec<String> = blocks.iter()
                .map(|(k, n)| format!("{k}={n}")).collect();
            let (mut tables, mut rows, mut cols) = (0usize, 0usize, 0usize);
            for b in &page.layout.blocks {
                if !b.rows.is_empty() {
                    tables += 1;
                    rows += b.rows.len();
                    cols = cols.max(b.rows.iter().map(|r| r.len())
                        .max().unwrap_or(0));
                }
            }
            let crops = page.crops.iter().filter(|c| c.is_some()).count();
            detail_log.push(format!(
                "layout: {} obscured={} layout_chars={} output_chars={} \
                 tables={tables} table_rows={rows} table_max_cols={cols} \
                 crops={crops} page_pt={:.0}x{:.0}",
                kinds.join(" "), page.layout.obscured_count(),
                layout_chars, output_chars,
                page.width_pt, page.height_pt));
        }
        if let Some(why) = verification.needs_retry() {
            detail_log.push(format!("retry decision: auto-retry ({why})"));
        } else {
            detail_log.push("retry decision: accept".to_string());
        }
        for (bi, b) in page.layout.blocks.iter().enumerate() {
            let slot_pt = b.bbox.height() * page.height_pt
                / b.text.lines().count().max(1) as f32;
            detail_log.push(format!(
                "block {bi} {} bbox [{:.3},{:.3},{:.3},{:.3}] chars {} \
                 font_pt {:?} slot_pt {:.1} conf {:?}{}",
                b.kind.as_str(), b.bbox.x0, b.bbox.y0, b.bbox.x1, b.bbox.y1,
                b.text.chars().count(), b.font_size_pt, slot_pt,
                b.confidence, if b.obscured { " obscured" } else { "" }));
        }
        report.page_reports.push(PageReport {
            page: (i + 1) as u32,
            width_pt: page.width_pt,
            height_pt: page.height_pt,
            blocks,
            crop_modes,
            obscured_blocks: page.layout.obscured_count(),
            min_block_confidence: page
                .layout
                .blocks
                .iter()
                .filter_map(|b| b.confidence)
                .fold(None, |a: Option<f32>, c| Some(a.map_or(c, |x| x.min(c)))),
            layout_text_chars: layout_chars,
            output_text_chars: output_chars,
            sparse,
            empty,
            source: "vision-layout".to_string(),
            timings: PageTimingsJson {
                render_ms: page.timings.render_ms,
                png_encode_ms: page.timings.png_encode_ms,
                vision_queue_wait_ms: page.timings.vision_queue_wait_ms,
                vision_ms: page.timings.vision_ms,
                cleanup_ms: page.timings.cleanup_ms,
                verify_ms: page.timings.verify_ms,
            },
            verification: Some(verification.clone()),
            warnings,
            geometry_notes: page.geometry_notes.clone(),
            repair_notes: page.repair_notes.clone(),
            detail_log,
            block_boxes: page
                .layout
                .blocks
                .iter()
                .enumerate()
                .map(|(bi, b)| {
                    let mut confidence = b.confidence.unwrap_or(0.85);
                    if b.obscured {
                        confidence = confidence.min(0.1);
                    }
                    if let Some(crop) = &page.crops[bi] {
                        if crop.edge_ink_fraction > 0.12 {
                            confidence = confidence.min(0.45);
                        }
                    }
                    if verification
                        .overlaps
                        .iter()
                        .any(|o| o.contains(&format!(" {bi}")) || o.contains(&format!("({bi}/")))
                    {
                        confidence = confidence.min(0.5);
                    }
                    BlockBoxJson {
                        kind: b.kind.as_str().to_string(),
                        bbox: [b.bbox.x0, b.bbox.y0, b.bbox.x1, b.bbox.y1],
                        vision_confidence: b.confidence,
                        confidence,
                        obscured: b.obscured,
                    }
                })
                .collect(),
        });
    }
    stats.verify_total_ms = verify_start.elapsed().as_millis() as u64;
    report.pipeline = Some(stats);

    // Salvage, never discard: a rebuilt document with a text
    // fault is still written (with a loud warning) so the user
    // can review/retry the page instead of losing the conversion.
    if report.layout_text_chars > 0 && report.output_text_chars == 0 {
        report.warnings.push(
            "verification: rebuilt PDF text did not extract although the layout              contained text — output written anyway for review; retry the page              or export a training bundle".to_string());
    }

    // Keep the prior output as a version before overwriting.
    if let Err(e) = training::snapshot_version(out_path) {
        report
            .warnings
            .push(format!("could not snapshot prior output version: {e}"));
    }
    if let Err(e) = std::fs::rename(&tmp_path, out_path) {
        // Cross-device or locked destination: copy then remove.
        if let Err(e2) = std::fs::copy(&tmp_path, out_path) {
            let _ = std::fs::remove_file(&tmp_path);
            report.error = Some(format!(
                "could not move rebuilt PDF into place ({e}; copy: {e2})"
            ));
            return report;
        }
        let _ = std::fs::remove_file(&tmp_path);
    }
    // Garbage-page gate: auto-retry each badly-verified page
    // once with its verification warnings as flag context,
    // instead of shipping garbage. Best-effort: a failed retry
    // keeps the first attempt and is reported.
    let bad_pages: Vec<(usize, String, String, verify::PageVerification)> =
        report.page_reports.iter()
        .enumerate()
        .filter_map(|(i, pr)| pr.verification.as_ref()
            .and_then(|v| v.needs_retry().map(|why| (why, v.clone())))
            .map(|(why, v)| (i, why, pr.warnings.join("; "), v)))
        .collect();
    for (i, why, flags, old_verification) in bad_pages {
        // Quick learn is a smoke test: a page recovery
        // already re-asked does not also pay a second
        // whole-page vision + recovery via auto-retry
        // (seed 58138 receipt 140s that way). Deep and
        // real conversions keep the retry.
        if progress::quick_tier() && flags.contains("recovery re-ask") {
            progress::log_line(format!(
                "retry/splice: page {} auto-retry skipped in quick tier (recovery already ran; {why})",
                i + 1));
            report.warnings.push(format!(
                "page {} verification poor ({why}); auto-retry skipped in quick tier, recovery already ran",
                i + 1));
            continue;
        }
        if progress::cancelled() {
            report.warnings.push("auto-retry skipped: cancelled by user".into());
            break;
        }
        progress::doc_stage(&format!("auto-retry page {}", i + 1), 0.9);
        progress::log_line(format!("retry/splice: page {} start ({why})", i + 1));
        let retry_t0 = Instant::now();
        report.warnings.push(format!(
            "page {} verification poor ({why}); auto-retrying page with flag context", i + 1));
        let r = retry_page(
            &in_path.display().to_string(), &out_path.display().to_string(),
            i, url, model,
            &format!("Verification failed: {why}. {flags}. Re-read carefully: \
                tight bboxes, seals/icons are diagram artwork not badges, \
                font sizes must fit their bbox."),
            preset, Some(old_verification));
        progress::log_line(format!(
            "retry/splice: page {} done ok={} in {}ms",
            i + 1, r.ok, retry_t0.elapsed().as_millis()));
        if r.ok {
            report.warnings.push(format!("page {} auto-retry rebuilt and spliced", i + 1));
        } else {
            report.warnings.push(format!(
                "page {} auto-retry failed ({}); first attempt kept",
                i + 1, r.error.unwrap_or_default()));
        }
    }
    // Clean any legacy temp file beside the output.
    {
        let mut s = out_path.as_os_str().to_os_string();
        s.push(".papertrail-tmp.pdf");
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
    let _ = std::fs::remove_file(&tmp_path);
    // Verified and in place: the checkpoint has served its purpose.
    let _ = std::fs::remove_dir_all(&checkpoint_dir);
    if let Some(tmp) = &source_copy { let _ = std::fs::remove_file(tmp); }
    progress::log_line(convert_summary_line(&report));
    report.ok = true;
    // Detach from source/output files before returning: no
    // Pdfium document may stay open in this process (Windows
    // locked the output PDF after conversion otherwise).
    render::release_cached_documents();
    report
}

// ------------------------------------------------------------------- FFI

/// Version string, e.g. "0.1.0". Free with `pt_free_string`.
#[no_mangle]
pub extern "C" fn pt_version() -> *mut c_char {
    crash::install_hook();
    to_c_string(format!("{VERSION}+{}", option_env!("PT_BUILD").unwrap_or("dev")))
}

/// Diagnostics context from the UI: resolved Downloads
/// folder (crash logs land there), diagnostics log path
/// (tail joins the self-test zip), app version. Installs
/// the panic hook. NULL/empty leaves a field unchanged.
#[no_mangle]
pub extern "C" fn pt_set_diag_context(
    downloads: *const c_char,
    diag_log: *const c_char,
    app_version: *const c_char,
) {
    let _ = std::panic::catch_unwind(|| {
        crash::set_context(
            cstr_to_string(downloads).map(PathBuf::from),
            cstr_to_string(diag_log).map(PathBuf::from),
            &cstr_to_string(app_version).unwrap_or_default(),
        );
    });
}

/// Free any string returned by this library. NULL is a no-op.
#[no_mangle]
pub extern "C" fn pt_free_string(p: *mut c_char) {
    if !p.is_null() {
        unsafe {
            drop(CString::from_raw(p));
        }
    }
}

/// JSON: {ok, reachable, url, model, model_present, models[], error}
#[no_mangle]
pub extern "C" fn pt_ollama_check(url: *const c_char, model: *const c_char) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let url = norm_url(cstr_to_string(url));
        let model = norm_model(cstr_to_string(model));
        json_string(&ollama_check(&url, &model))
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_ollama_check\"}".to_string()
    }))
}

/// Real Downloads folder (SHGetKnownFolderPath on Windows).
/// {"ok":true,"path":...} or {"ok":false,...}.
#[no_mangle]
pub extern "C" fn pt_downloads_dir() -> *mut c_char {
    let out = match std::panic::catch_unwind(downloads_dir) {
        Ok(Some(path)) => serde_json::json!({"ok": true, "path": path}),
        _ => serde_json::json!({"ok": false,
            "error": "known-folder lookup unavailable"}),
    };
    to_c_string(out.to_string())
}

/// Free bytes on the volume holding `path` (update
/// preflight). {"ok":true,"free_bytes":n} or {"ok":false,...}.
/// The folder is created first so a fresh update cache
/// still resolves to its volume.
#[no_mangle]
pub extern "C" fn pt_free_disk_bytes(path: *const c_char) -> *mut c_char {
    let out = match cstr_to_string(path) {
        Some(p) => {
            let dir = PathBuf::from(&p);
            let _ = std::fs::create_dir_all(&dir);
            match std::panic::catch_unwind(|| fs2::available_space(&dir)) {
                Ok(Ok(free)) => serde_json::json!(
                    {"ok": true, "free_bytes": free}),
                Ok(Err(e)) => serde_json::json!(
                    {"ok": false, "error": e.to_string()}),
                Err(_) => serde_json::json!({"ok": false,
                    "error": "internal panic in pt_free_disk_bytes"}),
            }
        }
        None => serde_json::json!({"ok": false, "error": "empty path"}),
    };
    to_c_string(out.to_string())
}

/// Open a URL via ShellExecuteW (Windows). {"ok":bool,...}
#[no_mangle]
pub extern "C" fn pt_open_url(url: *const c_char) -> *mut c_char {
    let out = match cstr_to_string(url) {
        Some(u) => match std::panic::catch_unwind(|| open_url(&u)) {
            Ok(Ok(())) => serde_json::json!({"ok": true}),
            Ok(Err(e)) => serde_json::json!({"ok": false, "error": e}),
            Err(_) => serde_json::json!({"ok": false,
                "error": "internal panic in pt_open_url"}),
        },
        None => serde_json::json!({"ok": false, "error": "empty url"}),
    };
    to_c_string(out.to_string())
}

/// Foreground-fullscreen probe (Windows user32).
/// {"ok":true,"fullscreen":bool}
#[no_mangle]
pub extern "C" fn pt_is_fullscreen() -> *mut c_char {
    let fs = std::panic::catch_unwind(is_fullscreen)
        .unwrap_or(false);
    to_c_string(serde_json::json!(
        {"ok": true, "fullscreen": fs}).to_string())
}

/// Delta update: reconstruct the new release asset from the
/// cached previous asset + a BSDIFF40 patch, writing it to
/// `out_path` (the caller's stem.download part file — the
/// real asset name appears only after the caller verifies
/// size + SHA-256 against the manifest/GitHub digest).
/// JSON: {"ok":true,"size":n,"sha256":"<hex>"} or
/// {"ok":false,"error":"..."}. On any failure the output
/// file is removed, so a partial reconstruction can never
/// be installed; the caller falls back to the full download.
#[no_mangle]
pub extern "C" fn pt_apply_delta(
    old_path: *const c_char,
    patch_path: *const c_char,
    out_path: *const c_char,
) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let (Some(old), Some(patch), Some(out)) = (
            cstr_to_string(old_path),
            cstr_to_string(patch_path),
            cstr_to_string(out_path),
        ) else {
            return serde_json::json!({"ok": false, "error": "empty path"});
        };
        let run = || -> Result<serde_json::Value, String> {
            let old_bytes = std::fs::read(&old)
                .map_err(|e| format!("read cached base: {e}"))?;
            let patch_bytes = std::fs::read(&patch)
                .map_err(|e| format!("read delta patch: {e}"))?;
            let rebuilt = delta::apply_delta(&old_bytes, &patch_bytes)?;
            let sha = delta::sha256_hex(&rebuilt);
            std::fs::write(&out, &rebuilt)
                .map_err(|e| format!("write reconstruction: {e}"))?;
            Ok(serde_json::json!({
                "ok": true, "size": rebuilt.len(), "sha256": sha,
            }))
        };
        match run() {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&out);
                serde_json::json!({"ok": false, "error": e})
            }
        }
    });
    to_c_string(
        result
            .unwrap_or_else(|_| {
                serde_json::json!({"ok": false,
                    "error": "internal panic in pt_apply_delta"})
            })
            .to_string(),
    )
}

#[no_mangle]
pub extern "C" fn pt_spawn_hidden_exe(program: *const c_char,
                                      arg: *const c_char) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let program = cstr_to_string(program).unwrap_or_default();
        let arg = cstr_to_string(arg).unwrap_or_default();
        match spawn_hidden_exe(&program, &arg) {
            Ok(pid) => json_string(&serde_json::json!(
                {"ok": true, "pid": pid,
                 "mode": "create_no_window"})),
            Err(e) => json_string(&serde_json::json!(
                {"ok": false, "error": e})),
        }
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_spawn_hidden_exe\"}"
            .to_string()
    }))
}

/// args_json: JSON array of strings.
#[no_mangle]
pub extern "C" fn pt_run_hidden(program: *const c_char,
                                args_json: *const c_char) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let program = cstr_to_string(program).unwrap_or_default();
        let args: Vec<String> = cstr_to_string(args_json)
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        match run_hidden(&program, &args) {
            Ok((code, stdout, stderr, pid)) => json_string(
                &serde_json::json!({"ok": true, "code": code, "pid": pid,
                    "stdout": stdout, "stderr": stderr,
                    "mode": "create_no_window"})),
            Err(e) => json_string(&serde_json::json!(
                {"ok": false, "error": e})),
        }
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_run_hidden\"}"
            .to_string()
    }))
}

/// Request cancellation of the running conversion/retry.
#[no_mangle]
pub extern "C" fn pt_cancel() { progress::request_cancel(); }

/// Unload the vision model from Ollama (keep_alive 0) so
/// its VRAM frees when the app closes instead of sitting
/// resident. Best-effort, short timeout, never panics.
#[no_mangle]
pub extern "C" fn pt_unload_model(url: *const c_char, model: *const c_char)
    -> *mut c_char {
    // Outcome string ("ok http=200 elapsed_ms=N" / failure)
    // so app close logs whether the unload landed. Free
    // with pt_free_string.
    let result = std::panic::catch_unwind(|| {
        let url = norm_url(cstr_to_string(url));
        let model = norm_model(cstr_to_string(model));
        vision::unload_model_at(&url, &model, false)
    });
    to_c_string(result.unwrap_or_else(|_| {
        "failed: internal panic in pt_unload_model".to_string()
    }))
}

/// Unload the staged ONNX sessions (or end the Mac helper
/// holding them) so their RAM/VRAM frees on app close. They
/// otherwise stay loaded across pages and documents for the
/// whole session. Best-effort, never panics.
#[no_mangle]
pub extern "C" fn pt_unload_staged() -> *mut c_char {
    let result = std::panic::catch_unwind(staged::unload);
    to_c_string(result.unwrap_or_else(|_| {
        "failed: internal panic in pt_unload_staged".to_string()
    }))
}

/// Live conversion progress JSON (stage/page/fraction/elapsed/
/// eta/pages_per_min), polled by the UI while pt_convert runs
/// on its background isolate.
#[no_mangle]
pub extern "C" fn pt_progress() -> *mut c_char {
    to_c_string(std::panic::catch_unwind(progress::snapshot_json)
        .unwrap_or_else(|_| "{\"active\":false}".to_string()))
}

/// JSON conversion report (see ConvertReport). `url`/`model` may be
/// NULL/empty for the defaults. Without Pdfium or the vision model
/// this returns ok:false with a named error and writes nothing.
#[no_mangle]
pub extern "C" fn pt_convert(
    input: *const c_char,
    output: *const c_char,
    url: *const c_char,
    model: *const c_char,
) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let (Some(input), Some(output)) = (cstr_to_string(input), cstr_to_string(output))
        else {
            return "{\"ok\":false,\"error\":\"input and output paths are required\"}"
                .to_string();
        };
        let url = norm_url(cstr_to_string(url));
        let model = norm_model(cstr_to_string(model));
        json_string(&convert(&input, &output, &url, &model))
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_convert\"}".to_string()
    }))
}

// ------------------------------------------------- review / training FFI

#[derive(Serialize)]
struct RenderPageReport {
    ok: bool,
    page: usize,
    width: u32,
    height: u32,
    png_base64: String,
    error: Option<String>,
}

/// Render one page (0-based) to PNG for the side-by-side review UI.
fn render_page_png(path: &str, page: usize, dpi: f32) -> RenderPageReport {
    let fail = |e: String| RenderPageReport {
        ok: false,
        page,
        width: 0,
        height: 0,
        png_base64: String::new(),
        error: Some(e),
    };
    let sizes = match render::page_sizes(Path::new(path)) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let Some(size) = sizes.get(page) else {
        return fail(format!(
            "page {} out of range ({} pages)",
            page + 1,
            sizes.len()
        ));
    };
    let dpi = dpi.clamp(36.0, 300.0);
    let rendered = render::render_page(Path::new(path), page, size.width_pt, size.height_pt, dpi);
    // Review renders run on a long-lived thread; detach from
    // the PDF so Explorer can move/delete it right away.
    render::release_cached_documents();
    match rendered
        .and_then(|img| {
            let (w, h) = (img.width(), img.height());
            render::encode_png(&img).map(|png| (w, h, png))
        }) {
        Ok((width, height, png)) => {
            use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
            RenderPageReport {
                ok: true,
                page,
                width,
                height,
                png_base64: BASE64.encode(png),
                error: None,
            }
        }
        Err(e) => fail(e),
    }
}

/// JSON: {ok, page, width, height, png_base64, error}
#[no_mangle]
pub extern "C" fn pt_render_page_png(
    path: *const c_char,
    page: i32,
    dpi: i32,
) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let Some(path) = cstr_to_string(path) else {
            return "{\"ok\":false,\"error\":\"path required\"}".to_string();
        };
        json_string(&render_page_png(
            &path,
            page.max(0) as usize,
            if dpi > 0 { dpi as f32 } else { 150.0 },
        ))
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_render_page_png\"}".to_string()
    }))
}

#[derive(Serialize)]
struct RetryReport {
    ok: bool,
    page: usize,
    blocks: usize,
    repair_notes: Vec<String>,
    geometry_notes: Vec<String>,
    /// Prior output version kept for undo, when one existed.
    version_path: Option<String>,
    log: Vec<String>,
    error: Option<String>,
}

/// Auto-retry one page: re-run vision on that source page with the
/// reviewer's flag context in the prompt, rebuild it, and splice
/// it into the output PDF in place.
fn retry_page(
    input: &str,
    output: &str,
    page: usize,
    url: &str,
    model: &str,
    flag_context: &str,
    preset: layout::Preset,
    old_verification: Option<verify::PageVerification>,
) -> RetryReport {
    let fail = |e: String| RetryReport {
        ok: false,
        page,
        blocks: 0,
        repair_notes: Vec::new(),
        geometry_notes: Vec::new(),
        version_path: None,
        log: vec![format!("retry failed: {e}")],
        error: Some(e),
    };
    let in_path = Path::new(input);
    let out_path = Path::new(output);
    let sizes = match render::page_sizes(in_path) {
        Ok(s) => s,
        Err(e) => return fail(e),
    };
    let Some(size) = sizes.get(page) else {
        return fail(format!("page {} out of range", page + 1));
    };
    let check = ollama_check(url, model);
    if !check.reachable || !check.model_present {
        return fail(format!(
            "{} Retry stopped: the vision model is required.",
            check.error.as_deref().unwrap_or("Ollama unavailable.")
        ));
    }
    let rendered = match render::render_page(
        in_path,
        page,
        size.width_pt,
        size.height_pt,
        render::RENDER_DPI,
    ) {
        Ok(img) => img,
        Err(e) => return fail(e),
    };
    let (image, geometry) = geometry::correct_geometry_with(&rendered, preset.auto_crop());
    let width_pt = image.width() as f32 * 72.0 / render::RENDER_DPI;
    let height_pt = image.height() as f32 * 72.0 / render::RENDER_DPI;
    let png = match render::encode_png(&image) {
        Ok(p) => p,
        Err(e) => return fail(e),
    };
    let client = match vision::VisionClient::new(url, model) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let layout = match client.layout_for_page_with_context(
        (page + 1) as u32,
        sizes.len(),
        width_pt,
        height_pt,
        &png,
        Some(flag_context),
        preset,
    ) {
        Ok(l) => l,
        Err(e) => return fail(e),
    };
    let mut layout = client.recover_page(
        (page + 1) as u32, layout, &image, width_pt, height_pt);
    let mut repair_notes = repair::repair_layout_page(&mut layout, height_pt);
    repair_notes.extend(repair::snap_layout_to_ink(&mut layout, &image, width_pt, height_pt));
    repair_notes.extend(repair::repair_layout_page(&mut layout, height_pt));
    let crops = cleanup::prepare_crops_with(&image, &mut layout, preset.grey_wash_min_fraction());
    let blocks = layout.blocks.len();
    let prepared = cleanup::PreparedPage {
        index: page,
        width_pt,
        height_pt,
        layout,
        crops,
        source_mask: render::ink_mask(&image),
        timings: cleanup::PageTimings::default(),
        geometry_notes: geometry.notes.clone(),
        repair_notes: repair_notes.clone(),
    };
    let tmp_path: PathBuf = std::env::temp_dir().join(format!(
        "papertrail-retry-{}-page{}.pdf", std::process::id(), page + 1));
    if let Err(e) = rebuild::rebuild_pdf(std::slice::from_ref(&prepared), &tmp_path, "PaperTrail retry") {
        let _ = std::fs::remove_file(&tmp_path);
        return fail(e);
    }
    // Selectable-text safety net on the retry page itself:
    // splicing replaces the page wholesale, so a layer added to
    // the original output does not survive the splice.
    let _ = rebuild::ensure_selectable_text(
        &tmp_path, std::slice::from_ref(&prepared));
    // Re-verify the retry and keep whichever attempt is better;
    // splicing an unverified retry shipped worse pages silently.
    {
        let score_of = |path: &Path, idx: usize| -> Option<f32> {
            let img = render::render_page(path, idx, prepared.width_pt, prepared.height_pt, render::RENDER_DPI).ok()?;
            let mask = render::ink_mask(&img);
            let text = lopdf::Document::load(path).ok()
                .and_then(|d| std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| d.extract_text(&[(idx+1) as u32]).unwrap_or_default())).ok())
                .unwrap_or_default();
            // Ink-only score: both pages judged against the
            // source ink, never against the retry's own layout
            // text (a truncated retry layout made the fuller
            // first attempt score worse and got spliced over).
            Some(verify::verify_page(&prepared, &mask, &text).ink_score())
        };
        if let (Some(new_score), Some(old_score)) = (score_of(&tmp_path, 0), score_of(out_path, page)) {
            // verify_page judged BOTH masks against the retry
            // layout, so image-only/duplicate penalties inside
            // ink_score are the retry's on both sides. Strip
            // them and add each attempt's own defect score:
            // ink placement alone spliced a scrambled retry
            // (overlaps 16, image-only 23%) over a better
            // first attempt (7, 13%) on the Marshalls receipt
            // bundle e25ddd84 because coverage crops place
            // ink exactly where the source had it.
            let retry_image_only: f32 = prepared.layout.blocks.iter()
                .filter(|b| b.from_coverage)
                .map(|b| b.bbox.area()).sum::<f32>().min(1.0);
            let retry_dup = repair::duplicate_char_frac(&prepared.layout);
            let shared = retry_image_only * 60.0 + retry_dup * 40.0;
            let new_defects = repair::assess_page(
                &prepared.layout, &image, width_pt, height_pt);
            let new_total = new_score - shared + new_defects.score();
            let (old_total, old_defect) = match &old_verification {
                Some(v) => {
                    let d = v.image_only_area * 60.0
                        + v.duplicate_text_frac * 40.0
                        + v.overlaps.len() as f32 * 2.0;
                    (old_score - shared + d, d)
                }
                // Manual re-run: user asked for this page;
                // keep the ink-only comparison.
                None => (old_score, 0.0),
            };
            progress::log_line(format!(
                "retry/splice: page {} ink score new {new_score:.1} vs old {old_score:.1}; \
                 defect new {:.1} (image-only {:.0}%, overlaps {}) vs old {old_defect:.1}; \
                 total new {new_total:.1} vs old {old_total:.1}",
                page + 1, new_defects.score(),
                new_defects.coverage_area * 100.0,
                new_defects.overlap_pairs));
            if new_total > old_total {
                let _ = std::fs::remove_file(&tmp_path);
                return fail(format!("retry verification worse (total {new_total:.1} vs {old_total:.1}, ink {new_score:.1} vs {old_score:.1}); first attempt kept"));
            }
        }
    }
    // Keep the pre-retry output as a version (undo source).
    let version = training::snapshot_version(out_path)
        .ok()
        .flatten()
        .map(|p| p.display().to_string());
    progress::log_line(format!("retry/splice: splicing page {} into output", page + 1));
    let result = training::splice_page(out_path, &tmp_path, page);
    progress::log_line(format!("retry/splice: splice result ok={}", result.is_ok()));
    let _ = std::fs::remove_file(&tmp_path);
    match result {
        Ok(()) => RetryReport {
            ok: true,
            page,
            blocks,
            repair_notes,
            geometry_notes: geometry.notes,
            version_path: version,
            log: vec![format!(
                "page {} rebuilt with flag context ({blocks} blocks) and spliced into the output",
                page + 1
            )],
            error: None,
        },
        Err(e) => fail(e),
    }
}

/// JSON RetryReport. `flag_context` is the reviewer's flags for
/// this page as plain text (category + note + position lines).
#[no_mangle]
pub extern "C" fn pt_retry_page(
    input: *const c_char,
    output: *const c_char,
    page: i32,
    url: *const c_char,
    model: *const c_char,
    flag_context: *const c_char,
    preset: *const c_char,
) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let (Some(input), Some(output)) = (cstr_to_string(input), cstr_to_string(output))
        else {
            return "{\"ok\":false,\"error\":\"input and output paths are required\"}"
                .to_string();
        };
        json_string(&retry_page(
            &input,
            &output,
            page.max(0) as usize,
            &norm_url(cstr_to_string(url)),
            &norm_model(cstr_to_string(model)),
            &cstr_to_string(flag_context).unwrap_or_default(),
            layout::Preset::parse(&cstr_to_string(preset).unwrap_or_default()),
            None,
        ))
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_retry_page\"}".to_string()
    }))
}

/// JSON BundleReport. Spec JSON: {source, output, flags, report, log}.
#[no_mangle]
pub extern "C" fn pt_export_training_bundle(
    spec_json: *const c_char,
    zip_path: *const c_char,
) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let (Some(spec), Some(zip)) = (cstr_to_string(spec_json), cstr_to_string(zip_path))
        else {
            return "{\"ok\":false,\"error\":\"spec JSON and zip path are required\"}"
                .to_string();
        };
        json_string(&training::export_training_bundle(&spec, Path::new(&zip)))
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_export_training_bundle\"}".to_string()
    }))
}

/// JSON BenchmarkReport for a manifest of local pairs.
#[no_mangle]
pub extern "C" fn pt_benchmark(
    manifest_path: *const c_char,
    url: *const c_char,
    model: *const c_char,
) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let Some(manifest) = cstr_to_string(manifest_path) else {
            return "{\"ok\":false,\"error\":\"manifest path required\"}".to_string();
        };
        let url = norm_url(cstr_to_string(url));
        let model = norm_model(cstr_to_string(model));
        let report = training::run_benchmark(Path::new(&manifest), |source, output| {
            let r = convert(
                &source.to_string_lossy(),
                &output.to_string_lossy(),
                &url,
                &model,
            );
            if r.ok {
                Ok(())
            } else {
                Err(r.error.unwrap_or_else(|| "conversion failed".to_string()))
            }
        });
        json_string(&report)
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_benchmark\"}".to_string()
    }))
}


/// pt_convert with a document preset (manual|receipt|form|book).
#[no_mangle]
pub extern "C" fn pt_convert_ex(
    input: *const c_char,
    output: *const c_char,
    url: *const c_char,
    model: *const c_char,
    preset: *const c_char,
) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let (Some(input), Some(output)) = (cstr_to_string(input), cstr_to_string(output))
        else {
            return "{\"ok\":false,\"error\":\"input and output paths are required\"}"
                .to_string();
        };
        json_string(&convert_preset(
            &input,
            &output,
            &norm_url(cstr_to_string(url)),
            &norm_model(cstr_to_string(model)),
            layout::Preset::parse(&cstr_to_string(preset).unwrap_or_default()),
        ))
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_convert_ex\"}".to_string()
    }))
}

/// JSON: {ok, versions:[paths], error}
#[no_mangle]
pub extern "C" fn pt_list_versions(output: *const c_char) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let Some(output) = cstr_to_string(output) else {
            return "{\"ok\":false,\"error\":\"output path required\"}".to_string();
        };
        let versions: Vec<String> = training::list_versions(Path::new(&output))
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        json_string(&serde_json::json!({"ok": true, "versions": versions}))
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_list_versions\"}".to_string()
    }))
}

/// Undo a per-page re-run from the latest prior version.
/// JSON: {ok, page, version_path, error}
#[no_mangle]
pub extern "C" fn pt_undo_page(output: *const c_char, page: i32) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let Some(output) = cstr_to_string(output) else {
            return "{\"ok\":false,\"error\":\"output path required\"}".to_string();
        };
        let page = page.max(0) as usize;
        match training::undo_page(Path::new(&output), page) {
            Ok(version) => json_string(&serde_json::json!({
                "ok": true, "page": page,
                "version_path": version.display().to_string(),
            })),
            Err(e) => json_string(&serde_json::json!({
                "ok": false, "page": page, "error": e,
            })),
        }
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_undo_page\"}".to_string()
    }))
}


/// In-app synthetic self-test (Quick learn / Deep learn):
/// generates known-ground-truth scanned documents locally,
/// converts them through the real pipeline, scores word
/// coverage, persists scorecard + capped failure export
/// under <out_dir>/papertrail-selftest/. Stoppable via
/// pt_cancel; partial scorecard is kept and marked partial.
#[no_mangle]
pub extern "C" fn pt_self_test(
    mode: *const c_char,
    url: *const c_char,
    model: *const c_char,
    out_dir: *const c_char,
    seed: i64,
) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let mode = cstr_to_string(mode).unwrap_or_else(|| "quick".into());
        let out_dir = cstr_to_string(out_dir)
            .unwrap_or_else(|| ".".into());
        let url = norm_url(cstr_to_string(url));
        let model = norm_model(cstr_to_string(model));
        progress::clear_cancel();
        progress::set_selftest_model(&model);
        let card = selftest::run(
            if mode == "deep" { "deep" } else { "quick" },
            if seed > 0 { seed as u64 } else { 1 },
            Path::new(&out_dir),
            |input, output| {
                let r = convert_preset(input, output, &url, &model,
                    layout::Preset::Manual);
                // Pipeline evidence for the self-test log:
                // coverage/recovery/retry/verify lines only,
                // capped (full report log has heartbeats).
                let lines: Vec<String> = r.log.iter()
                    .chain(r.warnings.iter())
                    .filter(|l| {
                        let l = l.to_lowercase();
                        l.contains("selectable coverage")
                            || l.contains("recovery")
                            || l.contains("retry")
                            || l.contains("verification")
                            || l.contains("image-only")
                    })
                    .take(60).cloned().collect();
                (r.ok, r.error, lines)
            });
        json_string(&card)
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"ok\":false,\"error\":\"internal panic in pt_self_test\"}".to_string()
    }))
}

/// Last persisted self-test scorecard (survives stop/restart).
#[no_mangle]
pub extern "C" fn pt_self_test_last(out_dir: *const c_char) -> *mut c_char {
    let result = std::panic::catch_unwind(|| {
        let out_dir = cstr_to_string(out_dir).unwrap_or_else(|| ".".into());
        // Single zip directly in Downloads; measurements
        // live inside it (legacy subfolder layout fallback).
        let base = Path::new(&out_dir);
        for zip in [base.join("papertrail-selftest.zip"),
                    base.join("papertrail-selftest")
                        .join("papertrail-selftest.zip")] {
            for entry in ["measurements.json", "scorecard.json"] {
                if let Some(bytes) =
                    training::read_zip_entry(&zip, entry) {
                    if let Ok(json) = String::from_utf8(bytes) {
                        return json;
                    }
                }
            }
        }
        match std::fs::read_to_string(
            base.join("papertrail-selftest").join("scorecard.json")) {
            Ok(json) => json,
            Err(_) => "{\"categories\":[]}".to_string(),
        }
    });
    to_c_string(result.unwrap_or_else(|_| {
        "{\"categories\":[]}".to_string()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_url_rejects_empty() {
        assert!(open_url("").is_err());
        assert!(open_url("   ").is_err());
    }

    #[test]
    fn missing_input_is_json_error_not_panic() {
        let r = convert("/nonexistent/nope.pdf", "/tmp/out.pdf", DEFAULT_OLLAMA_URL, DEFAULT_MODEL);
        assert!(!r.ok);
        assert!(r.error.unwrap().contains("not found"));
    }

    #[test]
    fn no_ollama_is_clear_error_and_writes_nothing() {
        // A real (tiny) source PDF, Ollama pointed at a dead port:
        // conversion must fail loudly, not reflow the embedded text.
        let dir = std::env::temp_dir().join("papertrail-no-ollama-test");
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.pdf");
        let dst = dir.join("dst.pdf");
        let _ = std::fs::remove_file(&dst);
        // Minimal one-page PDF with embedded text.
        let pdf = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n\
            2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n\
            3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]\
            /Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>endobj\n\
            4 0 obj<</Length 44>>stream\nBT /F1 12 Tf 72 720 Td (Hello) Tj ET\nendstream endobj\n\
            5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj\n\
            trailer<</Root 1 0 R>>\n%%EOF\n";
        std::fs::write(&src, pdf).unwrap();
        // Without Pdfium in the test environment this fails at the
        // renderer preflight instead; either way: named error, no
        // output file, no silent fallback.
        let r = convert(
            src.to_str().unwrap(),
            dst.to_str().unwrap(),
            "http://127.0.0.1:9",
            DEFAULT_MODEL,
        );
        assert!(!r.ok, "must not succeed without vision: {:?}", r.error);
        let err = r.error.unwrap();
        assert!(
            err.contains("vision") || err.contains("Pdfium") || err.contains("Ollama"),
            "error should name the missing piece: {err}"
        );
        assert!(!dst.exists(), "no output may be written on failure");
    }
}
