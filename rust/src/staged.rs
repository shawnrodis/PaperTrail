//! Staged layout front-end.
//!
//! Geometry correction has already happened before this module is
//! called.  This stage detects layout regions, OCR text lines and
//! table cells once, then hands ordinary `PageLayout` blocks to the
//! existing repair/rebuild pipeline.  The vision model is therefore
//! only needed for the existing per-region recovery pass, or as a
//! whole-page fallback when this stage cannot produce a usable
//! layout.
//!
//! Model weights are downloaded on first use, pinned by size and
//! SHA-256, and cached outside the application bundle.  ONNX Runtime
//! itself is bundled beside the executable (Windows) or in the Mac
//! app's Frameworks directory, mirroring Pdfium.

use crate::fonts::Typeface;
use crate::layout::{Align, BBox, Block, BlockKind, GradientKind, PageLayout};
use image::{imageops, imageops::FilterType, RgbImage};
use ort::session::Session;
use ort::value::Tensor;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// File name only, for log/error lines: diagnostics carry
/// basenames, never local paths (fleet log rule).
fn base_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "<file>".into())
}

const MODEL_BASE: &str =
    "https://github.com/docling-project/docling.rs/releases/download/models-v1";
const LABELS: [&str; 17] = [
    "caption",
    "footnote",
    "formula",
    "list_item",
    "page_footer",
    "page_header",
    "picture",
    "section_header",
    "table",
    "text",
    "title",
    "document_index",
    "code",
    "checkbox_selected",
    "checkbox_unselected",
    "form",
    "key_value_region",
];

#[derive(Clone, Copy)]
struct ModelFile {
    name: &'static str,
    size: u64,
    sha256: &'static str,
}

const MODELS: &[ModelFile] = &[
    ModelFile { name: "layout_heron_int8.onnx", size: 68_695_321, sha256: "387be1f67bd58ec7fc575c53966492890d91af0810866bb383af45a18cc66161" },
    ModelFile { name: "ocr_det.onnx", size: 9_929_594, sha256: "090f04abcd9d9a7498bc4ebf677e4cb9bdce1fe4197ddb7e529f1ef44e1ff94f" },
    ModelFile { name: "ocr_rec_v6.onnx", size: 21_234_383, sha256: "6f327246b50388f3c176ae304bd95767ea6dc0c9ae92153ef8cbe210b3c14884" },
    ModelFile { name: "ocr_rec_v6_dict.txt", size: 74_947, sha256: "b5f2bfe2bdd9448429e3e82b51c789775d9b42f2403d082b00662eb77e401c5d" },
    ModelFile { name: "encoder_fp16.onnx", size: 54_040_666, sha256: "3fb23e039b635ad34ac8a8984d9521e6bb596bd8bac2be1ce16b02deb4fb52d8" },
    ModelFile { name: "decoder_int8.onnx", size: 49_877_279, sha256: "833a5d156d9ab7ab30230e2d827d5030a51092f59015d0a337b222bb47a6b267" },
    ModelFile { name: "bbox.onnx", size: 52_234, sha256: "a3cd88ae198bd8ae3338fbb89cf2f054474c964ae5001611727db7240eaf1125" },
    ModelFile { name: "bbox.onnx.data", size: 39_618_560, sha256: "e936773730de30a2d10528f69e064fd9fd222259aa65078c421f3186b5b7e36a" },
];

#[derive(Debug, Clone)]
struct Region {
    label: &'static str,
    score: f32,
    bbox: BBox,
}

#[derive(Debug, Clone)]
struct OcrLine {
    bbox: BBox,
    text: String,
    confidence: f32,
}

#[derive(Debug, Clone)]
struct TableCell {
    row: usize,
    col: usize,
    colspan: usize,
    rowspan: usize,
    bbox: BBox, // normalized to the page
    class: i64,
}

struct Engine {
    layout: Session,
    ocr_det: Session,
    ocr_rec: Session,
    dict: Vec<String>,
    tf_encoder: Session,
    tf_decoder: Session,
    tf_bbox: Session,
}

static ENGINE: Mutex<Option<Result<Box<Engine>, String>>> = Mutex::new(None);

/// Pages served by the already-loaded sessions in this process
/// (first page loads; every later page/document is a reuse hit).
static REUSE_HITS: AtomicU64 = AtomicU64::new(0);

/// Drop the loaded ONNX sessions so their RAM/VRAM frees now
/// instead of at process exit. Called on app close (and by the
/// Mac helper when its parent goes away). Idempotent; if a page
/// is mid-inference the lock is busy and process exit frees it,
/// so close never hangs on a page. Returns a log summary.
pub fn unload() -> String {
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        return unload_helper();
    }
    #[allow(unreachable_code)]
    {
        match ENGINE.try_lock() {
            Ok(mut guard) => {
                let was = guard.take();
                let hits = REUSE_HITS.swap(0, Ordering::SeqCst);
                match was {
                    Some(Ok(_)) => format!(
                        "staged ONNX sessions unloaded (reuse_hits={hits})"),
                    Some(Err(_)) => "staged ONNX load had failed; cleared".into(),
                    None => "staged ONNX sessions not loaded".into(),
                }
            }
            Err(_) => "staged ONNX unload deferred (page in flight; exit frees it)".into(),
        }
    }
}

pub fn try_layout(
    image: &RgbImage,
    page_w_pt: f32,
    page_h_pt: f32,
    quick: bool,
) -> Result<PageLayout, String> {
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        // The Mac app is x86_64 (Rosetta on Apple Silicon) and
        // ONNX Runtime 1.24 ships no Intel-Mac library.  A bundled
        // arm64 helper runs the staged stage natively on Apple
        // Silicon; on an Intel Mac it cannot exec and the caller
        // falls back to whole-page vision, logged.
        return try_layout_via_helper(image, page_w_pt, page_h_pt, quick);
    }
    #[allow(unreachable_code)]
    {
    // ONNX Runtime session creation/inference needs far more stack
    // than a default spawned thread gets; run the whole stage on a
    // dedicated large-stack scoped thread.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("papertrail-staged".into())
            .stack_size(64 * 1024 * 1024)
            .spawn_scoped(scope, move || {
                let mut guard = ENGINE.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_none() {
                    *guard = Some(Engine::load());
                } else {
                    // Sessions stay loaded across pages and
                    // documents for the whole app session;
                    // unload() on close frees them.
                    let hits = REUSE_HITS.fetch_add(1, Ordering::SeqCst) + 1;
                    crate::progress::log_line(format!(
                        "staged: reusing loaded ONNX sessions (reuse_hits={hits})"));
                }
                let engine = match guard.as_mut().unwrap() {
                    Ok(e) => e,
                    Err(e) => return Err(e.clone()),
                };
                engine.layout_page(image, page_w_pt, page_h_pt, quick)
            })
            .map_err(|e| format!("staged: spawn worker: {e}"))?
            .join()
            .map_err(|_| "staged: worker panicked".to_string())?
    })
    }
}


/// One helper request, tab-separated so a temp path containing
/// spaces survives: raw-rgb-path, width, height, page-w-pt,
/// page-h-pt, quick (0/1).
fn format_helper_request(
    raw: &Path, w: u32, h: u32, page_w_pt: f32, page_h_pt: f32, quick: bool,
) -> String {
    format!("{}\t{w}\t{h}\t{page_w_pt}\t{page_h_pt}\t{}",
        raw.display(), if quick { 1 } else { 0 })
}

fn parse_helper_request(
    line: &str,
) -> Result<(PathBuf, u32, u32, f32, f32, bool), String> {
    let f: Vec<&str> = line.trim_end().split('\t').collect();
    if f.len() != 6 {
        return Err("bad helper request".into());
    }
    Ok((
        PathBuf::from(f[0]),
        f[1].parse().map_err(|_| "bad width")?,
        f[2].parse().map_err(|_| "bad height")?,
        f[3].parse().map_err(|_| "bad page width")?,
        f[4].parse().map_err(|_| "bad page height")?,
        f[5] == "1",
    ))
}

/// Helper reply: one JSON line, a PageLayout or {"error": ...}.
fn parse_helper_response(line: &str) -> Result<PageLayout, String> {
    let value: serde_json::Value = serde_json::from_str(line.trim())
        .map_err(|e| format!("staged helper: bad layout JSON: {e}"))?;
    if let Some(err) = value.get("error").and_then(|v| v.as_str()) {
        return Err(err.to_string());
    }
    serde_json::from_value(value)
        .map_err(|e| format!("staged helper: bad layout JSON: {e}"))
}

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
struct HelperProc {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    stdout: BufReader<std::process::ChildStdout>,
    served: u64,
}

/// The Mac helper stays alive for the whole app session so its
/// ONNX sessions load once, not once per page. It exits on its
/// own when stdin closes (parent exit), freeing its memory;
/// unload_helper() ends it explicitly on app close.
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
static HELPER: Mutex<Option<HelperProc>> = Mutex::new(None);

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
fn spawn_helper() -> Result<HelperProc, String> {
    let exe = std::env::current_exe().map_err(|e| format!("staged helper: {e}"))?;
    let dir = exe.parent().ok_or("staged helper: no exe dir")?;
    let helper = [
        dir.join("../Frameworks/papertrail-staged-helper"),
        dir.join("papertrail-staged-helper"),
    ]
    .into_iter()
    .find(|p| p.exists())
    .ok_or("staged helper not bundled")?;
    let mut child = std::process::Command::new(&helper)
        .arg("--serve")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("staged helper: exec: {e}"))?;
    let stdin = child.stdin.take().ok_or("staged helper: no stdin")?;
    let stdout = BufReader::new(
        child.stdout.take().ok_or("staged helper: no stdout")?);
    crate::spawnlog::log_spawn(Some(child.id()),
        &helper.to_string_lossy(), &["--serve"], "none",
        "staged-helper-start", false);
    crate::progress::log_line(
        "staged: helper started (ONNX sessions load once, reused per page)".into());
    Ok(HelperProc { child, stdin, stdout, served: 0 })
}

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
/// Outer Err = transport failure (helper died); inner Err =
/// the staged stage itself failed and the helper is healthy.
fn helper_round_trip(
    proc_: &mut HelperProc, request: &str,
) -> Result<Result<PageLayout, String>, String> {
    writeln!(proc_.stdin, "{request}")
        .and_then(|_| proc_.stdin.flush())
        .map_err(|e| format!("staged helper: write: {e}"))?;
    let mut line = String::new();
    let n = proc_.stdout.read_line(&mut line)
        .map_err(|e| format!("staged helper: read: {e}"))?;
    if n == 0 {
        return Err("staged helper: exited".into());
    }
    Ok(parse_helper_response(&line))
}

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
fn try_layout_via_helper(
    image: &RgbImage,
    page_w_pt: f32,
    page_h_pt: f32,
    quick: bool,
) -> Result<PageLayout, String> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let raw = std::env::temp_dir().join(format!(
        "papertrail-staged-{}-{}.rgb",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::write(&raw, image.as_raw())
        .map_err(|e| format!("staged helper: write page: {e}"))?;
    let request = format_helper_request(
        &raw, image.width(), image.height(), page_w_pt, page_h_pt, quick);
    let result = {
        let mut guard = HELPER.lock().unwrap_or_else(|e| e.into_inner());
        // One respawn+retry if a previously-working helper died
        // (crash/killed); a fresh helper that fails is reported
        // as-is so the caller falls back to whole-page vision.
        let mut attempt = 0;
        loop {
            attempt += 1;
            if guard.is_none() {
                match spawn_helper() {
                    Ok(p) => *guard = Some(p),
                    Err(e) => break Err(e),
                }
            }
            let proc_ = guard.as_mut().unwrap();
            let reused = proc_.served > 0;
            match helper_round_trip(proc_, &request) {
                Ok(result) => {
                    proc_.served += 1;
                    if reused {
                        crate::progress::log_line(format!(
                            "staged: reusing loaded ONNX sessions in helper (pages_served={})",
                            proc_.served));
                    }
                    break result;
                }
                Err(e) => {
                    let was_reused = proc_.served > 0;
                    if let Some(mut dead) = guard.take() {
                        let _ = dead.child.kill();
                        let _ = dead.child.wait();
                    }
                    if was_reused && attempt == 1 {
                        crate::progress::log_line(format!(
                            "staged: helper died ({e}); respawning once"));
                        continue;
                    }
                    break Err(e);
                }
            }
        }
    };
    let _ = std::fs::remove_file(&raw);
    result
}

#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
fn unload_helper() -> String {
    match HELPER.try_lock() {
        Ok(mut guard) => match guard.take() {
            Some(mut proc_) => {
                let served = proc_.served;
                // Closing stdin is the helper's quit signal: it
                // drops its ONNX sessions and exits. Kill only
                // if it does not go promptly.
                drop(proc_.stdin);
                for _ in 0..50 {
                    match proc_.child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) => std::thread::sleep(
                            std::time::Duration::from_millis(20)),
                        Err(_) => break,
                    }
                }
                let helper_pid = proc_.child.id();
                let _ = proc_.child.kill();
                let status = proc_.child.wait().ok();
                crate::spawnlog::log_spawn(Some(helper_pid),
                    "papertrail-staged-helper", &["--serve"],
                    &format!("exit_status={:?}",
                        status.and_then(|s| s.code())),
                    "staged-helper-exit", false);
                format!("staged helper unloaded (pages_served={served})")
            }
            None => "staged helper not running".into(),
        },
        Err(_) => "staged helper unload deferred (page in flight; exit frees it)".into(),
    }
}

/// Entry point for the bundled arm64 helper (see above).
/// `--serve`: loop over tab-separated request lines on stdin,
/// one JSON reply line each, until EOF/quit — ONNX sessions
/// load on the first page and are reused for every later page
/// and document. With positional args (raw w h page_w page_h
/// quick) it still runs a single page, as before.
pub fn helper_main() -> i32 {
    // Same crash-to-Downloads hook as the core (fallback
    // ~/Downloads; the UI never sets context in this process),
    // so a helper panic still leaves a PaperTrail-crash log.
    // Stdout stays JSON-only for the parent.
    crate::crash::install_hook();
    let args: Vec<String> = std::env::args().collect();
    if args.len() == 2 && args[1] == "--serve" {
        let stdin = std::io::stdin();
        let mut out = std::io::stdout().lock();
        for line in stdin.lock().lines() {
            let line = match line {
                Ok(l) => l,
                Err(_) => break,
            };
            if line.trim() == "quit" {
                break;
            }
            if line.trim().is_empty() {
                continue;
            }
            let reply = match parse_helper_request(&line).and_then(
                |(path, w, h, page_w, page_h, quick)| {
                    let raw = std::fs::read(&path)
                        .map_err(|e| format!("read page: {e}"))?;
                    let image = RgbImage::from_raw(w, h, raw)
                        .ok_or("page size mismatch")?;
                    try_layout(&image, page_w, page_h, quick)
                },
            ) {
                Ok(layout) => serde_json::to_string(&layout).unwrap_or_default(),
                Err(e) => serde_json::json!({ "error": e }).to_string(),
            };
            if writeln!(out, "{reply}").and_then(|_| out.flush()).is_err() {
                break;
            }
        }
        // Parent closed stdin (app close/exit): drop the
        // sessions explicitly before exiting.
        let _ = unload();
        return 0;
    }
    let run = || -> Result<PageLayout, String> {
        if args.len() != 7 {
            return Err("usage: papertrail-staged-helper raw w h page_w page_h quick".into());
        }
        let w: u32 = args[2].parse().map_err(|_| "bad width")?;
        let h: u32 = args[3].parse().map_err(|_| "bad height")?;
        let page_w: f32 = args[4].parse().map_err(|_| "bad page width")?;
        let page_h: f32 = args[5].parse().map_err(|_| "bad page height")?;
        let quick = args[6] == "1";
        let raw = std::fs::read(&args[1]).map_err(|e| format!("read page: {e}"))?;
        let image = RgbImage::from_raw(w, h, raw).ok_or("page size mismatch")?;
        try_layout(&image, page_w, page_h, quick)
    };
    match run() {
        Ok(layout) => {
            println!("{}", serde_json::to_string(&layout).unwrap_or_default());
            0
        }
        Err(e) => {
            println!("{}", serde_json::json!({ "error": e }));
            1
        }
    }
}

impl Engine {
    fn load() -> Result<Box<Self>, String> {
        let load_t = Instant::now();
        let dir = ensure_models()?;
        init_ort()?;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 8);
        let open = |name: &str| -> Result<Session, String> {
            Session::builder()
                .map_err(|e| format!("staged: ONNX Runtime builder: {e}"))?
                .with_intra_threads(threads)
                .map_err(|e| format!("staged: ONNX Runtime threads: {e}"))?
                .with_inter_threads(1)
                .map_err(|e| format!("staged: ONNX Runtime threads: {e}"))?
                .commit_from_file(dir.join(name))
                .map_err(|e| format!("staged: load {name}: {e}"))
        };
        let dict_text = std::fs::read_to_string(dir.join("ocr_rec_v6_dict.txt"))
            .map_err(|e| format!("staged: read OCR dictionary: {e}"))?;
        let mut dict = vec![String::new()];
        dict.extend(dict_text.lines().map(|s| s.to_string()));
        dict.push(" ".to_string());
        let engine = Self {
            layout: open("layout_heron_int8.onnx")?,
            ocr_det: open("ocr_det.onnx")?,
            ocr_rec: open("ocr_rec_v6.onnx")?,
            dict,
            tf_encoder: open("encoder_fp16.onnx")?,
            tf_decoder: open("decoder_int8.onnx")?,
            tf_bbox: open("bbox.onnx")?,
        };
        crate::progress::log_line(format!(
            "staged front-end ready ({} model files, {} MB, load_ms={})",
            MODELS.len(),
            MODELS.iter().map(|m| m.size).sum::<u64>() / 1_000_000,
            load_t.elapsed().as_millis()
        ));
        Ok(Box::new(engine))
    }

    fn layout_page(
        &mut self,
        image: &RgbImage,
        page_w_pt: f32,
        page_h_pt: f32,
        quick: bool,
    ) -> Result<PageLayout, String> {
        let page_t = Instant::now();
        crate::progress::detail("Detecting layout regions");
        let detect_t = Instant::now();
        let regions = self.detect_regions(image)?;
        let detect_ms = detect_t.elapsed().as_millis();
        crate::progress::detail("Reading text lines");
        let ocr_t = Instant::now();
        let lines = self.ocr_lines(image, quick)?;
        let ocr_ms = ocr_t.elapsed().as_millis();
        let (n_regions, n_lines) = (regions.len(), lines.len());
        let table_regions = regions.iter().filter(|r| r.label == "table").count();
        let mut tables: HashMap<usize, Vec<TableCell>> = HashMap::new();
        let (mut tables_empty, mut tables_failed) = (0usize, 0usize);
        let table_t = Instant::now();
        let max_tables = if quick { 6 } else { 24 };
        for (idx, region) in regions.iter().enumerate() {
            if region.label != "table" || tables.len() >= max_tables {
                continue;
            }
            crate::progress::detail("Reading table structure");
            match self.table_cells(image, region.bbox, quick) {
                Ok(cells) if !cells.is_empty() => {
                    tables.insert(idx, cells);
                }
                Ok(_) => {
                    tables_empty += 1;
                    crate::progress::log_line(
                        "staged: table structure empty; using OCR line grid".into(),
                    );
                }
                Err(e) => {
                    tables_failed += 1;
                    crate::progress::log_line(format!(
                        "staged: table structure failed ({e}); using OCR line grid"
                    ));
                }
            }
        }
        let mut layout = assemble(
            regions,
            lines,
            &tables,
            image,
            page_w_pt,
            page_h_pt,
        );
        let table_ms = table_t.elapsed().as_millis();
        check_sufficient(&layout, image)?;
        // Per-page staged counts/timings, like the vision path's
        // layout line: counts and ms only, never document text.
        crate::progress::log_line(format!(
            "staged: regions={n_regions} ocr_lines={n_lines} \
             table_regions={table_regions} tables_ok={} \
             tables_empty={tables_empty} tables_failed={tables_failed} \
             blocks={} quick={quick} detect_ms={detect_ms} \
             ocr_ms={ocr_ms} table_ms={table_ms} total_ms={}",
            tables.len(),
            layout.blocks.len(),
            page_t.elapsed().as_millis()
        ));
        layout.warnings.push(format!(
            "staged front-end: {} blocks; vision reserved for per-region recovery",
            layout.blocks.len()
        ));
        Ok(layout)
    }

    fn detect_regions(&mut self, image: &RgbImage) -> Result<Vec<Region>, String> {
        let resized = imageops::resize(image, 640, 640, FilterType::Triangle);
        let n = 640usize * 640;
        let mut data = vec![0f32; 3 * n];
        for (i, px) in resized.pixels().enumerate() {
            data[i] = px[0] as f32 / 255.0;
            data[n + i] = px[1] as f32 / 255.0;
            data[2 * n + i] = px[2] as f32 / 255.0;
        }
        let input = Tensor::from_array(([1usize, 3, 640, 640], data))
            .map_err(|e| format!("staged: layout input: {e}"))?;
        let outputs = self
            .layout
            .run(ort::inputs!["pixel_values" => input])
            .map_err(|e| format!("staged: layout inference: {e}"))?;
        let (shape, logits) = outputs["logits"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("staged: layout logits: {e}"))?;
        let (_, boxes) = outputs["pred_boxes"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("staged: layout boxes: {e}"))?;
        if shape.len() != 3 {
            return Err(format!("staged: unexpected layout output shape {shape:?}"));
        }
        Ok(decode_heron(
            logits,
            boxes,
            shape[1] as usize,
            shape[2] as usize,
        ))
    }

    fn ocr_lines(&mut self, image: &RgbImage, quick: bool) -> Result<Vec<OcrLine>, String> {
        let boxes = self.detect_text_boxes(image, quick)?;
        let boxes: Vec<BBox> = boxes
            .into_iter()
            .flat_map(|b| split_text_box(image, b))
            .collect();
        let mut lines = Vec::new();
        for bbox in boxes {
            let (x, y, w, h) = bbox.to_pixels(image.width(), image.height());
            let x = x.saturating_sub(3);
            let y = y.saturating_sub(3);
            let w = (w + 6).min(image.width() - x);
            let h = (h + 6).min(image.height() - y);
            if w < 4 || h < 4 {
                continue;
            }
            let crop = imageops::crop_imm(image, x, y, w, h).to_image();
            let (text, confidence) = self.recognize(&crop)?;
            let text = text.trim().to_string();
            if !text.is_empty() && confidence >= 0.35 {
                lines.push(OcrLine { bbox, text, confidence });
            }
        }
        lines.sort_by(|a, b| {
            a.bbox
                .y0
                .total_cmp(&b.bbox.y0)
                .then(a.bbox.x0.total_cmp(&b.bbox.x0))
        });
        Ok(lines)
    }

    fn detect_text_boxes(
        &mut self,
        image: &RgbImage,
        quick: bool,
    ) -> Result<Vec<BBox>, String> {
        let (iw, ih) = (image.width(), image.height());
        let max_side = if quick { 1600.0 } else { 2000.0 };
        let mut ratio = if iw.min(ih) < 736 {
            736.0 / iw.min(ih) as f32
        } else {
            1.0
        };
        if iw.max(ih) as f32 * ratio > max_side {
            ratio = max_side / iw.max(ih) as f32;
        }
        let round32 = |v: f32| (((v / 32.0).round() as u32).max(1) * 32).max(32);
        let (dw, dh) = (
            round32(iw as f32 * ratio),
            round32(ih as f32 * ratio),
        );
        let resized = imageops::resize(image, dw, dh, FilterType::Triangle);
        let n = (dw * dh) as usize;
        let mut data = vec![0f32; 3 * n];
        for (i, px) in resized.pixels().enumerate() {
            // PP-OCR detector was trained on BGR input.
            data[i] = px[2] as f32 / 127.5 - 1.0;
            data[n + i] = px[1] as f32 / 127.5 - 1.0;
            data[2 * n + i] = px[0] as f32 / 127.5 - 1.0;
        }
        let input_name = self
            .ocr_det
            .inputs()
            .first()
            .map(|i| i.name().to_string())
            .unwrap_or_else(|| "x".to_string());
        let input = Tensor::from_array(([1usize, 3, dh as usize, dw as usize], data))
            .map_err(|e| format!("staged: OCR detector input: {e}"))?;
        let outputs = self
            .ocr_det
            .run(ort::inputs![input_name.as_str() => input])
            .map_err(|e| format!("staged: OCR detector inference: {e}"))?;
        let (shape, probs) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("staged: OCR detector output: {e}"))?;
        if shape.len() < 2 {
            return Err(format!("staged: unexpected OCR detector shape {shape:?}"));
        }
        let (oh, ow) = (
            shape[shape.len() - 2] as usize,
            shape[shape.len() - 1] as usize,
        );
        if probs.len() < ow * oh {
            return Err("staged: OCR detector output too small".into());
        }
        let mut boxes = components_to_boxes(&probs[..ow * oh], ow, oh);
        // Detector coordinates -> page-normalized coordinates, with a
        // bounded DB unclip expansion.  Vertical expansion is capped
        // so adjacent receipt/form lines do not swallow each other.
        for b in &mut boxes {
            let w = b.width();
            let h = b.height();
            let d = (w * h * 1.6 / (2.0 * (w + h)).max(1.0)).min(0.02);
            let dy = d.min(h * 0.28 + 0.002);
            b.x0 = (b.x0 - d).clamp(0.0, 1.0);
            b.x1 = (b.x1 + d).clamp(0.0, 1.0);
            b.y0 = (b.y0 - dy).clamp(0.0, 1.0);
            b.y1 = (b.y1 + dy).clamp(0.0, 1.0);
        }
        boxes.retain(|b| b.width() > 0.004 && b.height() > 0.003);
        boxes.sort_by(|a, b| {
            b.area()
                .total_cmp(&a.area())
        });
        let mut kept: Vec<BBox> = Vec::new();
        for b in boxes {
            let duplicate = kept.iter().any(|k| {
                let inter = b.intersection_area(k);
                inter / b.area().min(k.area()).max(1e-9) > 0.72
            });
            if !duplicate {
                kept.push(b);
            }
        }
        kept.sort_by(|a, b| a.y0.total_cmp(&b.y0).then(a.x0.total_cmp(&b.x0)));
        kept.truncate(if quick { 240 } else { 1200 });
        Ok(kept)
    }

    fn recognize(&mut self, crop: &RgbImage) -> Result<(String, f32), String> {
        let width = ((crop.width() as f32 * 48.0 / crop.height().max(1) as f32).round() as u32)
            .clamp(8, 2400);
        let resized = imageops::resize(crop, width, 48, FilterType::Triangle);
        let n = (48 * width) as usize;
        let mut data = vec![0f32; 3 * n];
        for (i, px) in resized.pixels().enumerate() {
            data[i] = px[0] as f32 / 127.5 - 1.0;
            data[n + i] = px[1] as f32 / 127.5 - 1.0;
            data[2 * n + i] = px[2] as f32 / 127.5 - 1.0;
        }
        let input = Tensor::from_array(([1usize, 3, 48, width as usize], data))
            .map_err(|e| format!("staged: OCR recognizer input: {e}"))?;
        let outputs = self
            .ocr_rec
            .run(ort::inputs!["x" => input])
            .map_err(|e| format!("staged: OCR recognizer inference: {e}"))?;
        let (shape, probs) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("staged: OCR recognizer output: {e}"))?;
        if shape.len() != 3 {
            return Err(format!("staged: unexpected OCR recognizer shape {shape:?}"));
        }
        Ok(decode_ctc(&self.dict, probs, shape[2] as usize))
    }

    fn table_cells(
        &mut self,
        image: &RgbImage,
        region: BBox,
        quick: bool,
    ) -> Result<Vec<TableCell>, String> {
        let (x, y, w, h) = region.to_pixels(image.width(), image.height());
        if w < 24 || h < 24 {
            return Ok(Vec::new());
        }
        let crop = imageops::crop_imm(image, x, y, w, h).to_image();
        let input = Tensor::from_array(([1usize, 3, 448, 448], tableformer_input(&crop)))
            .map_err(|e| format!("staged: table encoder input: {e}"))?;
        let mut enc = self
            .tf_encoder
            .run(ort::inputs!["image" => input])
            .map_err(|e| format!("staged: table encoder inference: {e}"))?;
        let cross_k = enc
            .remove("cross_k")
            .ok_or("staged: table encoder cross_k missing")?;
        let cross_v = enc
            .remove("cross_v")
            .ok_or("staged: table encoder cross_v missing")?;
        let enc_out = enc
            .remove("enc_out")
            .ok_or("staged: table encoder enc_out missing")?;

        let mut book = BboxBook::new();
        let mut cache: Option<ort::value::DynValue> = None;
        let max_steps = if quick { 384 } else { 1024 };
        while book.otsl.len() < max_steps {
            let tags = Tensor::from_array(([book.tags.len(), 1usize], book.tags.clone()))
                .map_err(|e| format!("staged: table decoder tags: {e}"))?;
            let mut dout = match cache.as_ref() {
                Some(c) => self.tf_decoder.run(ort::inputs![
                    "tags" => tags, "cross_k" => &cross_k,
                    "cross_v" => &cross_v, "cache" => c
                ]),
                None => {
                    let empty = Tensor::<f32>::new(
                        self.tf_decoder.allocator(),
                        [6usize, 0, 1, 512],
                    )
                    .map_err(|e| format!("staged: table decoder cache: {e}"))?;
                    self.tf_decoder.run(ort::inputs![
                        "tags" => tags, "cross_k" => &cross_k,
                        "cross_v" => &cross_v, "cache" => &empty
                    ])
                }
            }
            .map_err(|e| format!("staged: table decoder inference: {e}"))?;
            let (_, logits) = dout["logits"]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("staged: table decoder logits: {e}"))?;
            let raw = argmax(logits) as i64;
            let (_, hidden) = dout["hidden"]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("staged: table decoder hidden: {e}"))?;
            let hidden = hidden.to_vec();
            cache = Some(
                dout.remove("out_cache")
                    .ok_or("staged: table decoder out_cache missing")?,
            );
            if !book.step(raw, &hidden) {
                break;
            }
        }
        if book.n == 0 || book.degenerate(max_steps) {
            return Ok(Vec::new());
        }
        let mut boxes = Vec::new();
        let mut classes = Vec::new();
        for rows in book.hiddens.chunks(256 * 512) {
            let tag_h = Tensor::from_array(([rows.len() / 512, 512], rows.to_vec()))
                .map_err(|e| format!("staged: table bbox input: {e}"))?;
            let bout = self
                .tf_bbox
                .run(ort::inputs!["enc_out" => &enc_out, "tag_h" => tag_h])
                .map_err(|e| format!("staged: table bbox inference: {e}"))?;
            let (_, raw) = bout["boxes"]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("staged: table bbox boxes: {e}"))?;
            boxes.extend(raw.chunks_exact(4).map(|c| [c[0], c[1], c[2], c[3]]));
            let (_, craw) = bout["classes"]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("staged: table bbox classes: {e}"))?;
            classes.extend(craw.chunks_exact(3).map(|c| argmax(c) as i64));
        }
        let (merged, merged_classes) = merge_spans(&boxes, &classes, &book.merge);
        Ok(build_cells(&book.otsl, &merged, &merged_classes)
            .into_iter()
            .map(|mut c| {
                c.bbox = BBox {
                    x0: region.x0 + c.bbox.x0 * region.width(),
                    y0: region.y0 + c.bbox.y0 * region.height(),
                    x1: region.x0 + c.bbox.x1 * region.width(),
                    y1: region.y0 + c.bbox.y1 * region.height(),
                };
                c
            })
            .collect())
    }
}

fn init_ort() -> Result<(), String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(p) = std::env::var("ORT_DYLIB_PATH") {
        if !p.trim().is_empty() {
            candidates.push(PathBuf::from(p));
        }
    }
    let names: &[&str] = if cfg!(windows) {
        &["onnxruntime.dll"]
    } else if cfg!(target_os = "macos") {
        &["libonnxruntime.dylib"]
    } else {
        &["libonnxruntime.so"]
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for name in names {
                candidates.push(dir.join(name));
                candidates.push(dir.join("../Frameworks").join(name));
                candidates.push(dir.join("../lib").join(name));
            }
        }
    }
    for name in names {
        candidates.push(PathBuf::from(name));
    }
    let path = candidates
        .into_iter()
        .find(|p| p.exists())
        .ok_or_else(|| {
            "staged: ONNX Runtime library not found beside the app; \
             whole-page vision fallback"
                .to_string()
        })?;
    ort::init_from(&path)
        .map_err(|e| format!("staged: load ONNX Runtime {}: {e}", base_name(&path)))?
        .commit();
    Ok(())
}

fn model_dir() -> PathBuf {
    if let Ok(p) = std::env::var("PAPERTRAIL_MODELS") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(p).join("PaperTrail").join("models-v1");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Ok(p) = std::env::var("HOME") {
            return PathBuf::from(p)
                .join("Library/Application Support/PaperTrail/models-v1");
        }
    }
    if let Ok(p) = std::env::var("XDG_CACHE_HOME") {
        if !p.trim().is_empty() {
            return PathBuf::from(p).join("papertrail/models-v1");
        }
    }
    if let Ok(p) = std::env::var("HOME") {
        return PathBuf::from(p).join(".cache/papertrail/models-v1");
    }
    PathBuf::from(".papertrail-models-v1")
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = std::fs::File::open(path)
        .map_err(|e| format!("staged: open {}: {e}", base_name(path)))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 1024 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("staged: read {}: {e}", base_name(path)))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn ensure_models() -> Result<PathBuf, String> {
    let dir = model_dir();
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("staged: create model cache: {e}"))?;
    let total: u64 = MODELS.iter().map(|m| m.size).sum();
    let missing: Vec<&ModelFile> = MODELS
        .iter()
        .filter(|m| {
            let p = dir.join(m.name);
            std::fs::metadata(&p).map(|md| md.len()).unwrap_or(0) != m.size
                || sha256_file(&p).map(|h| h != m.sha256).unwrap_or(true)
        })
        .collect();
    if missing.is_empty() {
        return Ok(dir);
    }
    let download_bytes: u64 = missing.iter().map(|m| m.size).sum();
    crate::progress::detail(&format!(
        "Downloading layout models ({} MB, first run only)",
        download_bytes / 1_000_000
    ));
    crate::progress::log_line(format!(
        "staged: downloading {} of {} model files ({} MB of {} MB cache)",
        missing.len(),
        MODELS.len(),
        download_bytes / 1_000_000,
        total / 1_000_000
    ));
    let download_t = Instant::now();
    let client = reqwest::blocking::Client::builder()
        .build()
        .map_err(|e| format!("staged: model download client: {e}"))?;
    let mut done = 0u64;
    for (i, model) in missing.iter().enumerate() {
        let url = format!("{MODEL_BASE}/{}", model.name);
        let mut response = client
            .get(&url)
            .send()
            .map_err(|e| format!("staged: download {}: {e}", model.name))?
            .error_for_status()
            .map_err(|e| format!("staged: download {}: {e}", model.name))?;
        let tmp = dir.join(format!("{}.part", model.name));
        let mut file = std::fs::File::create(&tmp)
            .map_err(|e| format!("staged: create {}: {e}", base_name(&tmp)))?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; 1024 * 1024];
        let mut file_done = 0u64;
        loop {
            if crate::progress::cancelled() {
                let _ = std::fs::remove_file(&tmp);
                return Err("staged: model download cancelled".into());
            }
            let n = response
                .read(&mut buf)
                .map_err(|e| format!("staged: download {}: {e}", model.name))?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .map_err(|e| format!("staged: write {}: {e}", base_name(&tmp)))?;
            hasher.update(&buf[..n]);
            file_done += n as u64;
            let pct = ((done + file_done) * 100 / download_bytes.max(1)).min(100);
            crate::progress::detail(&format!(
                "Downloading layout models — file {}/{} ({}%)",
                i + 1,
                missing.len(),
                pct
            ));
        }
        file.flush()
            .map_err(|e| format!("staged: write {}: {e}", base_name(&tmp)))?;
        drop(file);
        let hash = format!("{:x}", hasher.finalize());
        if file_done != model.size || hash != model.sha256 {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "staged: {} failed size/SHA-256 verification; not using it",
                model.name
            ));
        }
        let dest = dir.join(model.name);
        let _ = std::fs::remove_file(&dest);
        std::fs::rename(&tmp, &dest)
            .map_err(|e| format!("staged: install {}: {e}", model.name))?;
        done += file_done;
    }
    crate::progress::log_line(format!(
        "staged: model download done files={} bytes={download_bytes} \
         verified=sha256 elapsed_ms={}",
        missing.len(),
        download_t.elapsed().as_millis()
    ));
    crate::progress::detail("Layout models ready");
    Ok(dir)
}

fn label_threshold(label: &str) -> f32 {
    match label {
        "section_header" | "title" | "code" | "checkbox_selected"
        | "checkbox_unselected" | "form" | "key_value_region"
        | "document_index" => 0.45,
        _ => 0.5,
    }
}

fn decode_heron(logits: &[f32], boxes: &[f32], queries: usize, classes: usize) -> Vec<Region> {
    let mut scored: Vec<(f32, usize)> = logits
        .iter()
        .take(queries * classes)
        .enumerate()
        .map(|(idx, v)| (1.0 / (1.0 + (-v).exp()), idx))
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.truncate(queries);
    let mut regions: Vec<Region> = Vec::new();
    for (score, idx) in scored {
        if score <= 0.3 || classes == 0 {
            continue;
        }
        let label = LABELS.get(idx % classes).copied().unwrap_or("text");
        if score < label_threshold(label) {
            continue;
        }
        let q = idx / classes;
        if q * 4 + 3 >= boxes.len() {
            continue;
        }
        let (cx, cy, w, h) = (
            boxes[q * 4],
            boxes[q * 4 + 1],
            boxes[q * 4 + 2],
            boxes[q * 4 + 3],
        );
        let bbox = BBox {
            x0: (cx - w / 2.0).clamp(0.0, 1.0),
            y0: (cy - h / 2.0).clamp(0.0, 1.0),
            x1: (cx + w / 2.0).clamp(0.0, 1.0),
            y1: (cy + h / 2.0).clamp(0.0, 1.0),
        };
        if bbox.width() < 0.003 || bbox.height() < 0.003 {
            continue;
        }
        let duplicate = regions.iter().any(|r: &Region| {
            r.label == label
                && bbox.intersection_area(&r.bbox)
                    / bbox.area().min(r.bbox.area()).max(1e-9)
                    > 0.72
        });
        if !duplicate {
            regions.push(Region { label, score, bbox });
        }
    }
    regions
}

fn components_to_boxes(probs: &[f32], width: usize, height: usize) -> Vec<BBox> {
    let mut seen = vec![false; width * height];
    let mut boxes = Vec::new();
    for start in 0..width * height {
        if seen[start] || probs[start] <= 0.3 {
            continue;
        }
        let mut stack = vec![start];
        seen[start] = true;
        let (mut x0, mut y0, mut x1, mut y1) = (width, height, 0usize, 0usize);
        let mut count = 0usize;
        let mut score = 0f32;
        while let Some(idx) = stack.pop() {
            let (x, y) = (idx % width, idx / width);
            x0 = x0.min(x);
            y0 = y0.min(y);
            x1 = x1.max(x + 1);
            y1 = y1.max(y + 1);
            count += 1;
            score += probs[idx];
            for (nx, ny) in [
                (x.wrapping_sub(1), y),
                (x + 1, y),
                (x, y.wrapping_sub(1)),
                (x, y + 1),
            ] {
                if nx >= width || ny >= height {
                    continue;
                }
                let nidx = ny * width + nx;
                if !seen[nidx] && probs[nidx] > 0.3 {
                    seen[nidx] = true;
                    stack.push(nidx);
                }
            }
        }
        if count < 12 || x1 - x0 < 3 || y1 - y0 < 3 {
            continue;
        }
        if score / count as f32 <= 0.5 {
            continue;
        }
        boxes.push(BBox {
            x0: x0 as f32 / width as f32,
            y0: y0 as f32 / height as f32,
            x1: x1 as f32 / width as f32,
            y1: y1 as f32 / height as f32,
        });
    }
    boxes
}


fn split_text_box(image: &RgbImage, bbox: BBox) -> Vec<BBox> {
    let (x, y, w, h) = bbox.to_pixels(image.width(), image.height());
    if h < 42 || w < 8 {
        return vec![bbox];
    }
    let mut rows = vec![0u32; h as usize];
    for py in 0..h {
        let mut count = 0;
        for px in 0..w {
            let p = image.get_pixel(x + px, y + py).0;
            if (p[0] as u32 + p[1] as u32 + p[2] as u32) < 540 {
                count += 1;
            }
        }
        rows[py as usize] = count;
    }
    let min_ink = ((w as f32 * 0.002) as u32).max(2);
    let mut runs: Vec<(u32, u32)> = Vec::new();
    let mut start: Option<u32> = None;
    let mut blank = 0u32;
    for (i, &count) in rows.iter().enumerate() {
        if count >= min_ink {
            if start.is_none() {
                start = Some(i as u32);
            }
            blank = 0;
        } else if let Some(s) = start {
            blank += 1;
            if blank >= 3 {
                runs.push((s, i as u32 + 1 - blank));
                start = None;
                blank = 0;
            }
        }
    }
    if let Some(s) = start {
        runs.push((s, h));
    }
    let runs: Vec<(u32, u32)> = runs
        .into_iter()
        .filter(|(a, b)| b.saturating_sub(*a) >= 5)
        .collect();
    if runs.len() <= 1 {
        return vec![bbox];
    }
    // Only split when the pieces look like text lines, not a tall
    // graphic whose ink projection happens to have gaps.
    let median_h = {
        let mut hs: Vec<u32> = runs.iter().map(|(a, b)| b - a).collect();
        hs.sort_unstable();
        hs[hs.len() / 2]
    };
    if median_h > h / 2 {
        return vec![bbox];
    }
    runs.into_iter()
        .map(|(a, b)| {
            let (mut x0, mut x1) = (w, 0u32);
            for py in a..b {
                for px in 0..w {
                    let p = image.get_pixel(x + px, y + py).0;
                    if (p[0] as u32 + p[1] as u32 + p[2] as u32) < 540 {
                        x0 = x0.min(px);
                        x1 = x1.max(px + 1);
                    }
                }
            }
            if x0 >= x1 {
                x0 = 0;
                x1 = w;
            }
            BBox {
                x0: (x + x0) as f32 / image.width() as f32,
                y0: (y + a) as f32 / image.height() as f32,
                x1: (x + x1) as f32 / image.width() as f32,
                y1: (y + b) as f32 / image.height() as f32,
            }
        })
        .collect()
}

fn decode_ctc(dict: &[String], probs: &[f32], classes: usize) -> (String, f32) {
    if classes == 0 {
        return (String::new(), 0.0);
    }
    let mut out = String::new();
    let mut prev = 0usize;
    let mut conf_sum = 0f32;
    let mut conf_n = 0usize;
    for row in probs.chunks_exact(classes) {
        let best = argmax(row);
        if best != prev && best != 0 {
            if let Some(s) = dict.get(best) {
                out.push_str(s);
                conf_sum += row[best];
                conf_n += 1;
            }
        }
        prev = best;
    }
    (
        out,
        if conf_n == 0 { 0.0 } else { conf_sum / conf_n as f32 },
    )
}

fn argmax(values: &[f32]) -> usize {
    values
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|(i, _)| i)
        .unwrap_or(0)
}

fn tableformer_input(img: &RgbImage) -> Vec<f32> {
    const SIDE: usize = 448;
    const MEAN: [f32; 3] = [0.94247851, 0.94254675, 0.94292611];
    const STD: [f32; 3] = [0.17910956, 0.17940403, 0.17931663];
    let (sw, sh) = (img.width() as i32, img.height() as i32);
    let sxr = sw as f32 / SIDE as f32;
    let syr = sh as f32 / SIDE as f32;
    let n = SIDE * SIDE;
    let mut data = vec![0f32; 3 * n];
    for h in 0..SIDE {
        let fy = (h as f32 + 0.5) * syr - 0.5;
        let wy = fy - fy.floor();
        let y0 = (fy.floor() as i32).clamp(0, sh - 1) as u32;
        let y1 = (fy.floor() as i32 + 1).clamp(0, sh - 1) as u32;
        for w in 0..SIDE {
            let fx = (w as f32 + 0.5) * sxr - 0.5;
            let wx = fx - fx.floor();
            let x0 = (fx.floor() as i32).clamp(0, sw - 1) as u32;
            let x1 = (fx.floor() as i32 + 1).clamp(0, sw - 1) as u32;
            let p00 = img.get_pixel(x0, y0);
            let p01 = img.get_pixel(x1, y0);
            let p10 = img.get_pixel(x0, y1);
            let p11 = img.get_pixel(x1, y1);
            let idx = w * SIDE + h; // (C, W, H), as exported
            for c in 0..3 {
                let top = p00[c] as f32 * (1.0 - wx) + p01[c] as f32 * wx;
                let bot = p10[c] as f32 * (1.0 - wx) + p11[c] as f32 * wx;
                let v = top * (1.0 - wy) + bot * wy;
                data[c * n + idx] = (v / 255.0 - MEAN[c]) / STD[c];
            }
        }
    }
    data
}

const TF_START: i64 = 2;
const TF_END: i64 = 3;
const TF_ECEL: i64 = 4;
const TF_FCEL: i64 = 5;
const TF_LCEL: i64 = 6;
const TF_UCEL: i64 = 7;
const TF_XCEL: i64 = 8;
const TF_NL: i64 = 9;
const TF_CHED: i64 = 10;
const TF_RHED: i64 = 11;
const TF_SROW: i64 = 12;

#[derive(Default)]
struct BboxBook {
    tags: Vec<i64>,
    otsl: Vec<i64>,
    hiddens: Vec<f32>,
    n: usize,
    merge: HashMap<usize, i64>,
    prev_ucel: bool,
    skip: bool,
    first_lcel: bool,
    bbox_ind: usize,
    cur_bbox_ind: usize,
    row_len: usize,
}

impl BboxBook {
    fn new() -> Self {
        Self {
            tags: vec![TF_START],
            skip: true,
            first_lcel: true,
            ..Default::default()
        }
    }

    fn step(&mut self, raw: i64, hidden: &[f32]) -> bool {
        let mut tag = raw;
        if tag == TF_XCEL {
            tag = TF_LCEL;
        }
        if self.prev_ucel && tag == TF_LCEL {
            tag = TF_FCEL;
        }
        if tag == TF_END {
            return false;
        }
        if !self.skip
            && matches!(tag, TF_FCEL | TF_ECEL | TF_CHED | TF_RHED | TF_SROW | TF_NL | TF_UCEL)
        {
            self.hiddens.extend_from_slice(hidden);
            self.n += 1;
            if !self.first_lcel {
                self.merge.insert(self.cur_bbox_ind, self.bbox_ind as i64);
            }
            self.bbox_ind += 1;
        }
        if tag != TF_LCEL {
            self.first_lcel = true;
        } else if self.first_lcel {
            self.hiddens.extend_from_slice(hidden);
            self.n += 1;
            self.first_lcel = false;
            self.cur_bbox_ind = self.bbox_ind;
            self.merge.insert(self.cur_bbox_ind, -1);
            self.bbox_ind += 1;
        }
        self.skip = matches!(tag, TF_NL | TF_UCEL | TF_XCEL);
        self.prev_ucel = tag == TF_UCEL;
        self.otsl.push(tag);
        self.tags.push(tag);
        self.row_len = if tag == TF_NL { 0 } else { self.row_len + 1 };
        self.row_len < 256
    }

    fn degenerate(&self, max_steps: usize) -> bool {
        self.row_len >= 256
            || (!self.otsl.is_empty() && !self.otsl.contains(&TF_NL))
            || (self.otsl.len() + 2 >= max_steps && self.otsl.last() != Some(&TF_NL))
    }
}

fn merge_spans(
    boxes: &[[f32; 4]],
    classes: &[i64],
    merge: &HashMap<usize, i64>,
) -> (Vec<[f32; 4]>, Vec<i64>) {
    if boxes.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let skip: HashSet<usize> = merge
        .values()
        .filter(|&&v| v >= 0)
        .map(|&v| v as usize)
        .collect();
    let mut out = Vec::new();
    let mut out_classes = Vec::new();
    for (i, &b) in boxes.iter().enumerate() {
        let class = classes.get(i).copied().unwrap_or(2);
        if let Some(&j) = merge.get(&i) {
            let partner = if j < 0 {
                boxes.len() - 1
            } else {
                (j as usize).min(boxes.len() - 1)
            };
            let p = boxes[partner];
            let x0 = (b[0] - b[2] / 2.0).min(p[0] - p[2] / 2.0);
            let y0 = (b[1] - b[3] / 2.0).min(p[1] - p[3] / 2.0);
            let x1 = (b[0] + b[2] / 2.0).max(p[0] + p[2] / 2.0);
            let y1 = (b[1] + b[3] / 2.0).max(p[1] + p[3] / 2.0);
            out.push([
                (x0 + x1) / 2.0,
                (y0 + y1) / 2.0,
                (x1 - x0).max(0.0),
                (y1 - y0).max(0.0),
            ]);
            out_classes.push(class);
        } else if !skip.contains(&i) {
            out.push(b);
            out_classes.push(class);
        }
    }
    (out, out_classes)
}

fn build_cells(otsl: &[i64], boxes: &[[f32; 4]], classes: &[i64]) -> Vec<TableCell> {
    let mut grid: Vec<Vec<i64>> = vec![Vec::new()];
    for &tag in otsl {
        if tag == TF_NL {
            grid.push(Vec::new());
        } else {
            grid.last_mut().unwrap().push(tag);
        }
    }
    let mut cells = Vec::new();
    let mut cell_id = 0usize;
    for (row, tags) in grid.iter().enumerate() {
        for (col, &tag) in tags.iter().enumerate() {
            if !matches!(tag, TF_FCEL | TF_ECEL | TF_XCEL | TF_CHED | TF_RHED | TF_SROW) {
                continue;
            }
            let mut colspan = 1;
            while col + colspan < tags.len()
                && matches!(tags[col + colspan], TF_LCEL | TF_XCEL)
            {
                colspan += 1;
            }
            let mut rowspan = 1;
            while row + rowspan < grid.len()
                && grid[row + rowspan]
                    .get(col)
                    .is_some_and(|&t| matches!(t, TF_UCEL | TF_XCEL))
            {
                rowspan += 1;
            }
            let b = boxes.get(cell_id).copied().unwrap_or([0.0; 4]);
            cells.push(TableCell {
                row,
                col,
                colspan,
                rowspan,
                bbox: BBox {
                    x0: (b[0] - b[2] / 2.0).clamp(0.0, 1.0),
                    y0: (b[1] - b[3] / 2.0).clamp(0.0, 1.0),
                    x1: (b[0] + b[2] / 2.0).clamp(0.0, 1.0),
                    y1: (b[1] + b[3] / 2.0).clamp(0.0, 1.0),
                },
                class: classes.get(cell_id).copied().unwrap_or(2),
            });
            cell_id += 1;
        }
    }
    cells
}

fn contains(outer: BBox, inner: BBox) -> bool {
    let cx = (inner.x0 + inner.x1) / 2.0;
    let cy = (inner.y0 + inner.y1) / 2.0;
    cx >= outer.x0 && cx <= outer.x1 && cy >= outer.y0 && cy <= outer.y1
}

fn reading_order(mut idxs: Vec<usize>, regions: &[Region]) -> Vec<usize> {
    if idxs.len() <= 1 {
        return idxs;
    }
    // Recursive XY-cut: split on the widest clean whitespace gutter.
    // This keeps each warranty/manual column together instead of
    // interleaving lines across columns.
    let mut best: Option<(bool, f32, f32)> = None; // vertical?, gap, cut
    for vertical in [true, false] {
        let mut edges: Vec<f32> = idxs
            .iter()
            .flat_map(|&i| {
                let b = regions[i].bbox;
                if vertical { [b.x0, b.x1] } else { [b.y0, b.y1] }
            })
            .collect();
        edges.sort_by(|a, b| a.total_cmp(b));
        for pair in edges.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            if b - a < 0.008 {
                continue;
            }
            let cut = (a + b) / 2.0;
            let crosses = idxs.iter().any(|&i| {
                let r = regions[i].bbox;
                if vertical {
                    r.x0 < cut && r.x1 > cut
                } else {
                    r.y0 < cut && r.y1 > cut
                }
            });
            let has_before = idxs.iter().any(|&i| {
                let r = regions[i].bbox;
                if vertical { r.x1 <= cut } else { r.y1 <= cut }
            });
            let has_after = idxs.iter().any(|&i| {
                let r = regions[i].bbox;
                if vertical { r.x0 >= cut } else { r.y0 >= cut }
            });
            if !crosses && has_before && has_after {
                let gap = b - a;
                if best.map(|(_, g, _)| gap > g).unwrap_or(true) {
                    best = Some((vertical, gap, cut));
                }
            }
        }
    }
    if let Some((vertical, _, cut)) = best {
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for &i in &idxs {
            let r = regions[i].bbox;
            let is_before = if vertical { r.x1 <= cut } else { r.y1 <= cut };
            if is_before {
                before.push(i);
            } else {
                after.push(i);
            }
        }
        if !before.is_empty() && !after.is_empty() {
            let mut out = reading_order(before, regions);
            out.extend(reading_order(after, regions));
            return out;
        }
    }
    idxs.sort_by(|&a, &b| {
        regions[a]
            .bbox
            .y0
            .total_cmp(&regions[b].bbox.y0)
            .then(regions[a].bbox.x0.total_cmp(&regions[b].bbox.x0))
    });
    idxs
}

fn blank_block(kind: BlockKind, bbox: BBox) -> Block {
    Block {
        kind,
        bbox,
        text: String::new(),
        font_size_pt: None,
        bold: false,
        italic: false,
        underline: false,
        align: Align::Left,
        color: None,
        fill: None,
        stroke: None,
        line_width_pt: None,
        rows: Vec::new(),
        grid: false,
        col_x: Vec::new(),
        row_y: Vec::new(),
        obscured: false,
        confidence: None,
        link_url: None,
        fill2: None,
        gradient_angle_deg: 0.0,
        corner_radius_pt: None,
        shape: None,
        typeface: Typeface::Sans,
        gradient_stops: Vec::new(),
        gradient_kind: GradientKind::Axial,
        gradient_center: None,
        rotation_deg: 0.0,
        letter_spacing_pt: None,
        strikethrough: false,
        align_explicit: false,
        from_panel_table: false,
        from_coverage: false,
    }
}

fn join_lines(lines: &[&OcrLine]) -> String {
    let mut sorted: Vec<&OcrLine> = lines.to_vec();
    sorted.sort_by(|a, b| {
        a.bbox
            .y0
            .total_cmp(&b.bbox.y0)
            .then(a.bbox.x0.total_cmp(&b.bbox.x0))
    });
    let mut rows: Vec<Vec<&OcrLine>> = Vec::new();
    for line in sorted {
        if let Some(row) = rows.last_mut() {
            let first: &OcrLine = row[0];
            let overlap = (first.bbox.y1.min(line.bbox.y1)
                - first.bbox.y0.max(line.bbox.y0))
                .max(0.0);
            if overlap > 0.45 * first.bbox.height().min(line.bbox.height()) {
                row.push(line);
                continue;
            }
        }
        rows.push(vec![line]);
    }
    rows.into_iter()
        .map(|mut row| {
            row.sort_by(|a, b| a.bbox.x0.total_cmp(&b.bbox.x0));
            row.iter()
                .map(|l| l.text.trim())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn union_box(boxes: impl Iterator<Item = BBox>) -> Option<BBox> {
    let mut out: Option<BBox> = None;
    for b in boxes {
        out = Some(match out {
            None => b,
            Some(o) => BBox {
                x0: o.x0.min(b.x0),
                y0: o.y0.min(b.y0),
                x1: o.x1.max(b.x1),
                y1: o.y1.max(b.y1),
            },
        });
    }
    out
}

fn sample_style(
    image: &RgbImage,
    bbox: BBox,
    lines: &[&OcrLine],
    page_h_pt: f32,
) -> (Option<f32>, Option<(f32, f32, f32)>, bool) {
    let font = if lines.is_empty() {
        None
    } else {
        let mut heights: Vec<f32> = lines.iter().map(|l| l.bbox.height()).collect();
        heights.sort_by(|a, b| a.total_cmp(b));
        Some((heights[heights.len() / 2] * page_h_pt * 0.82).clamp(5.0, 72.0))
    };
    let (x, y, w, h) = bbox.to_pixels(image.width(), image.height());
    let step_x = (w / 160).max(1);
    let step_y = (h / 160).max(1);
    let mut dark: Vec<(u32, [u8; 3])> = Vec::new();
    let mut total = 0usize;
    let mut ink = 0usize;
    for py in (y..y + h).step_by(step_y as usize) {
        for px in (x..x + w).step_by(step_x as usize) {
            let p = image.get_pixel(px, py).0;
            let luma = p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114;
            total += 1;
            if luma < 180_000 {
                ink += 1;
                dark.push((luma, p));
            }
        }
    }
    if dark.is_empty() {
        return (font, None, false);
    }
    dark.sort_by_key(|(luma, _)| *luma);
    let take = (dark.len() / 4).max(1);
    let mut sum = [0f32; 3];
    for (_, p) in dark.iter().take(take) {
        for c in 0..3 {
            sum[c] += p[c] as f32 / 255.0;
        }
    }
    let color = Some((sum[0] / take as f32, sum[1] / take as f32, sum[2] / take as f32));
    let bold = total > 0 && ink as f32 / total as f32 > 0.22;
    (font, color, bold)
}


fn dark_background(image: &RgbImage, bbox: BBox) -> Option<(f32, f32, f32)> {
    let (x, y, w, h) = bbox.to_pixels(image.width(), image.height());
    let step_x = (w / 120).max(1);
    let step_y = (h / 60).max(1);
    let mut total = 0usize;
    let mut dark = 0usize;
    let mut sum = [0f32; 3];
    for py in (y..y + h).step_by(step_y as usize) {
        for px in (x..x + w).step_by(step_x as usize) {
            let p = image.get_pixel(px, py).0;
            total += 1;
            if (p[0] as u32 + p[1] as u32 + p[2] as u32) < 420 {
                dark += 1;
                for c in 0..3 { sum[c] += p[c] as f32 / 255.0; }
            }
        }
    }
    if total > 0 && dark as f32 / total as f32 > 0.45 {
        Some((sum[0] / dark as f32, sum[1] / dark as f32, sum[2] / dark as f32))
    } else { None }
}

fn perimeter_ink(image: &RgbImage, bbox: BBox) -> f32 {
    let (x, y, w, h) = bbox.to_pixels(image.width(), image.height());
    if w < 12 || h < 12 { return 0.0; }
    let mut total = 0usize;
    let mut ink = 0usize;
    let mut sample = |px: u32, py: u32| {
        let p = image.get_pixel(px.min(image.width()-1), py.min(image.height()-1)).0;
        total += 1;
        if (p[0] as u32 + p[1] as u32 + p[2] as u32) < 540 { ink += 1; }
    };
    for px in (x..x + w).step_by(3) { sample(px, y + 1); sample(px, y + h - 2); }
    for py in (y..y + h).step_by(3) { sample(x + 1, py); sample(x + w - 2, py); }
    if total == 0 { 0.0 } else { ink as f32 / total as f32 }
}

fn assemble(
    regions: Vec<Region>,
    lines: Vec<OcrLine>,
    tables: &HashMap<usize, Vec<TableCell>>,
    image: &RgbImage,
    page_w_pt: f32,
    page_h_pt: f32,
) -> PageLayout {
    // Every OCR line is owned exactly once: by the smallest region
    // containing its centre.  That single-owner rule is what kills
    // ghost/duplicate text when layout boxes overlap.
    let mut owned: Vec<Vec<usize>> = vec![Vec::new(); regions.len()];
    let mut orphans: Vec<usize> = Vec::new();
    for (li, line) in lines.iter().enumerate() {
        let owner = regions
            .iter()
            .enumerate()
            .filter(|(_, r)| contains(r.bbox, line.bbox))
            .min_by(|(_, a), (_, b)| a.bbox.area().total_cmp(&b.bbox.area()))
            .map(|(i, _)| i);
        match owner {
            Some(i) => owned[i].push(li),
            None => orphans.push(li),
        }
    }

    let order = reading_order((0..regions.len()).collect(), &regions);
    let mut blocks = Vec::new();
    for idx in order {
        let region = &regions[idx];
        let region_lines: Vec<&OcrLine> =
            owned[idx].iter().map(|&i| &lines[i]).collect();
        match region.label {
            "picture" => {
                let mut bbox = region.bbox;
                // A caption/barcode-digit line at the crop's bottom
                // edge becomes native text; the crop stops above it
                // so the digits are not carried twice.
                let caption: Vec<&OcrLine> = region_lines
                    .iter()
                    .copied()
                    .filter(|l| l.bbox.y0 > region.bbox.y0 + region.bbox.height() * 0.72)
                    .collect();
                if let Some(first) = caption.first() {
                    bbox.y1 = first.bbox.y0.max(bbox.y0 + 0.01);
                }
                let mut block = blank_block(BlockKind::Diagram, bbox);
                block.confidence = Some(region.score);
                blocks.push(block);
                if !caption.is_empty() {
                    let cb = union_box(caption.iter().map(|l| l.bbox)).unwrap();
                    let mut text_block = blank_block(BlockKind::Text, cb);
                    text_block.text = join_lines(&caption);
                    let (font, color, _) = sample_style(image, cb, &caption, page_h_pt);
                    text_block.font_size_pt = font;
                    text_block.color = color;
                    text_block.align = Align::Center;
                    text_block.align_explicit = true;
                    blocks.push(text_block);
                }
            }
            "checkbox_selected" | "checkbox_unselected" => {
                // Heron often boxes checkbox + label together.  The
                // symbol gets a square box at the left; any OCR
                // label owned by the region is emitted once as text.
                let side = region.bbox.height() * page_h_pt / page_w_pt.max(1.0);
                let symbol_box = BBox {
                    x1: (region.bbox.x0 + side).min(region.bbox.x1),
                    ..region.bbox
                };
                let mut block = blank_block(BlockKind::Text, symbol_box);
                block.text = if region.label == "checkbox_selected" {
                    "☑".into()
                } else {
                    "☐".into()
                };
                block.font_size_pt =
                    Some((region.bbox.height() * page_h_pt).clamp(6.0, 36.0));
                block.confidence = Some(region.score);
                blocks.push(block);
                let label_lines: Vec<&OcrLine> = region_lines
                    .iter()
                    .copied()
                    .filter(|l| !matches!(l.text.trim(), "☐" | "☑" | "□" | "■"))
                    .collect();
                if !label_lines.is_empty() {
                    let mut lb = union_box(label_lines.iter().map(|l| l.bbox)).unwrap();
                    lb.x0 = lb.x0.max(symbol_box.x1 + 0.004);
                    let mut label = blank_block(BlockKind::Text, lb);
                    label.text = join_lines(&label_lines)
                        .trim_start_matches(|c| matches!(c, '[' | ']' | '☐' | '☑' | '□' | '■' | ' '))
                        .to_string();
                    let (font, color, _) = sample_style(image, lb, &label_lines, page_h_pt);
                    label.font_size_pt = font;
                    label.color = color;
                    blocks.push(label);
                }
            }
            "table" => {
                if let Some(block) = table_block(
                    region,
                    &region_lines,
                    tables.get(&idx).map(|v| v.as_slice()).unwrap_or(&[]),
                    image,
                    page_h_pt,
                ) {
                    blocks.push(block);
                }
            }
            "formula" | "code" if region_lines.is_empty() => {
                let mut block = blank_block(BlockKind::Diagram, region.bbox);
                block.confidence = Some(region.score);
                blocks.push(block);
            }
            "form" | "key_value_region" if region_lines.is_empty() => {
                if perimeter_ink(image, region.bbox) > 0.22 {
                    let mut block = blank_block(BlockKind::Box, region.bbox);
                    block.stroke = Some((0.1, 0.1, 0.1));
                    block.line_width_pt = Some(0.75);
                    block.confidence = Some(region.score);
                    blocks.push(block);
                }
            }
            _ => {
                if region_lines.is_empty() {
                    continue;
                }
                let text = join_lines(&region_lines);
                if text.trim().is_empty() {
                    continue;
                }
                let bbox = union_box(region_lines.iter().map(|l| l.bbox))
                    .unwrap_or(region.bbox);
                // Keep the detected column width for multi-line
                // regions; tighten only vertically to real lines.
                let bbox = if region_lines.len() > 1 {
                    BBox {
                        x0: region.bbox.x0.max(bbox.x0 - 0.01),
                        x1: region.bbox.x1.min(bbox.x1 + 0.01).max(bbox.x1),
                        ..bbox
                    }
                } else {
                    bbox
                };
                let mut block = blank_block(BlockKind::Text, bbox);
                block.text = text;
                block.bold = matches!(region.label, "title" | "section_header");
                block.typeface = if region.label == "code" {
                    Typeface::Mono
                } else {
                    Typeface::Sans
                };
                if matches!(region.label, "title" | "section_header")
                    && (bbox.x0 + bbox.x1) / 2.0 > 0.38
                    && (bbox.x0 + bbox.x1) / 2.0 < 0.62
                    && bbox.width() < 0.85
                {
                    block.align = Align::Center;
                    block.align_explicit = true;
                }
                let (font, color, dense) =
                    sample_style(image, bbox, &region_lines, page_h_pt);
                block.font_size_pt = font;
                block.color = color;
                if matches!(region.label, "title" | "section_header" | "page_header") {
                    if let Some(fill) = dark_background(image, region.bbox) {
                        block.kind = BlockKind::SectionBar;
                        block.bbox = region.bbox;
                        block.fill = Some(fill);
                        block.color = Some((1.0, 1.0, 1.0));
                    }
                }
                block.bold = block.bold || dense;
                block.confidence = Some(
                    region_lines.iter().map(|l| l.confidence).sum::<f32>()
                        / region_lines.len() as f32,
                );
                blocks.push(block);
            }
        }
    }

    // Orphan OCR lines (layout missed the region) become native text
    // once, grouped only with nearby lines in the same column.
    let mut orphan_lines: Vec<&OcrLine> = orphans.iter().map(|&i| &lines[i]).collect();
    orphan_lines.sort_by(|a, b| {
        a.bbox
            .y0
            .total_cmp(&b.bbox.y0)
            .then(a.bbox.x0.total_cmp(&b.bbox.x0))
    });
    let mut groups: Vec<Vec<&OcrLine>> = Vec::new();
    for line in orphan_lines {
        let mut placed = false;
        for group in groups.iter_mut().rev().take(4) {
            let last = group[group.len() - 1];
            let x_overlap = (last.bbox.x1.min(line.bbox.x1)
                - last.bbox.x0.max(line.bbox.x0))
                .max(0.0);
            let gap = line.bbox.y0 - last.bbox.y1;
            if x_overlap > 0.25 * last.bbox.width().min(line.bbox.width())
                && gap > -0.01
                && gap < 2.2 * last.bbox.height().max(line.bbox.height())
            {
                group.push(line);
                placed = true;
                break;
            }
        }
        if !placed {
            groups.push(vec![line]);
        }
    }
    for group in groups {
        let text = join_lines(&group);
        if text.trim().is_empty() {
            continue;
        }
        let bbox = union_box(group.iter().map(|l| l.bbox)).unwrap();
        let mut block = blank_block(BlockKind::Text, bbox);
        block.text = text;
        let (font, color, dense) = sample_style(image, bbox, &group, page_h_pt);
        block.font_size_pt = font;
        block.color = color;
        block.bold = dense;
        block.confidence =
            Some(group.iter().map(|l| l.confidence).sum::<f32>() / group.len() as f32);
        blocks.push(block);
    }

    blocks.sort_by(|a, b| {
        a.bbox
            .y0
            .total_cmp(&b.bbox.y0)
            .then(a.bbox.x0.total_cmp(&b.bbox.x0))
    });
    PageLayout {
        blocks,
        warnings: Vec::new(),
    }
}

fn table_block(
    region: &Region,
    lines: &[&OcrLine],
    cells: &[TableCell],
    image: &RgbImage,
    page_h_pt: f32,
) -> Option<Block> {
    if lines.is_empty() && cells.is_empty() {
        return None;
    }
    let mut block = blank_block(BlockKind::Table, region.bbox);
    block.confidence = Some(region.score);
    let (font, color, _) = sample_style(image, region.bbox, lines, page_h_pt);
    block.font_size_pt = font;
    block.color = color;
    block.stroke = color;

    if !cells.is_empty() {
        let rows_n = cells.iter().map(|c| c.row + c.rowspan).max().unwrap_or(0);
        let cols_n = cells.iter().map(|c| c.col + c.colspan).max().unwrap_or(0);
        if rows_n == 0 || cols_n == 0 || rows_n > 300 || cols_n > 64 {
            return geometric_table(block, lines, region.bbox);
        }
        let mut cell_lines: Vec<Vec<&OcrLine>> = vec![Vec::new(); cells.len()];
        for line in lines {
            let best = cells
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| {
                    line.bbox
                        .intersection_area(&a.bbox)
                        .total_cmp(&line.bbox.intersection_area(&b.bbox))
                })
                .map(|(i, _)| i);
            if let Some(i) = best {
                // Empty predicted cells stay empty unless a line's
                // centre really falls inside them.
                if cells[i].class <= 1 && !contains(cells[i].bbox, line.bbox) {
                    continue;
                }
                cell_lines[i].push(line);
            }
        }
        let mut rows = vec![vec![String::new(); cols_n]; rows_n];
        for (cell, cell_text_lines) in cells.iter().zip(cell_lines.iter()) {
            if cell.row < rows_n && cell.col < cols_n {
                rows[cell.row][cell.col] = join_lines(cell_text_lines);
            }
        }
        block.rows = rows;
        block.grid = true;
        block.col_x = boundaries(
            cells,
            cols_n,
            region.bbox,
            |c| (c.col, c.colspan, c.bbox.x0, c.bbox.x1),
            true,
        );
        block.row_y = boundaries(
            cells,
            rows_n,
            region.bbox,
            |c| (c.row, c.rowspan, c.bbox.y0, c.bbox.y1),
            false,
        );
        return Some(block);
    }
    geometric_table(block, lines, region.bbox)
}

fn boundaries(
    cells: &[TableCell],
    count: usize,
    region: BBox,
    get: impl Fn(&TableCell) -> (usize, usize, f32, f32),
    horizontal: bool,
) -> Vec<f32> {
    let (origin, span) = if horizontal {
        (region.x0, region.width())
    } else {
        (region.y0, region.height())
    };
    if count == 0 || span <= 0.0 {
        return Vec::new();
    }
    let mut starts = vec![f32::INFINITY; count];
    let mut ends = vec![f32::NEG_INFINITY; count];
    for cell in cells {
        let (index, cell_span, start, end) = get(cell);
        for i in index..(index + cell_span).min(count) {
            starts[i] = starts[i].min(start);
            ends[i] = ends[i].max(end);
        }
    }
    let mut out = vec![0.0];
    for i in 0..count - 1 {
        let boundary = if ends[i].is_finite() && starts[i + 1].is_finite() {
            (ends[i] + starts[i + 1]) / 2.0
        } else {
            origin + span * (i + 1) as f32 / count as f32
        };
        out.push(((boundary - origin) / span).clamp(0.0, 1.0));
    }
    out.push(1.0);
    for i in 1..out.len() {
        if out[i] <= out[i - 1] {
            out[i] = (out[i - 1] + 0.001).min(1.0);
        }
    }
    out
}

fn geometric_table(mut block: Block, lines: &[&OcrLine], region: BBox) -> Option<Block> {
    if lines.is_empty() {
        return None;
    }
    let mut sorted: Vec<&OcrLine> = lines.to_vec();
    sorted.sort_by(|a, b| {
        a.bbox
            .y0
            .total_cmp(&b.bbox.y0)
            .then(a.bbox.x0.total_cmp(&b.bbox.x0))
    });
    let mut row_lines: Vec<Vec<&OcrLine>> = Vec::new();
    for line in sorted {
        if let Some(row) = row_lines.last_mut() {
            let first: &OcrLine = row[0];
            let overlap = (first.bbox.y1.min(line.bbox.y1)
                - first.bbox.y0.max(line.bbox.y0))
                .max(0.0);
            if overlap > 0.45 * first.bbox.height().min(line.bbox.height()) {
                row.push(line);
                continue;
            }
        }
        row_lines.push(vec![line]);
    }
    // Column starts clustered across rows.
    let mut starts: Vec<f32> = Vec::new();
    for line in lines {
        if !starts.iter().any(|s| (s - line.bbox.x0).abs() < 0.035) {
            starts.push(line.bbox.x0);
        }
    }
    starts.sort_by(|a, b| a.total_cmp(b));
    if starts.is_empty() {
        starts.push(region.x0);
    }
    let cols = starts.len().min(16);
    let mut rows = Vec::new();
    let mut row_y = vec![0.0];
    for row in &row_lines {
        let mut cells = vec![String::new(); cols];
        for line in row {
            let col = starts
                .iter()
                .take(cols)
                .enumerate()
                .min_by(|(_, a), (_, b)| {
                    (line.bbox.x0 - **a)
                        .abs()
                        .total_cmp(&(line.bbox.x0 - **b).abs())
                })
                .map(|(i, _)| i)
                .unwrap_or(0);
            if !cells[col].is_empty() {
                cells[col].push(' ');
            }
            cells[col].push_str(line.text.trim());
        }
        rows.push(cells);
        if let Some(b) = union_box(row.iter().map(|l| l.bbox)) {
            row_y.push(((b.y1 - region.y0) / region.height().max(1e-6)).clamp(0.0, 1.0));
        }
    }
    if let Some(last) = row_y.last_mut() {
        *last = 1.0;
    }
    let mut col_x = vec![0.0];
    for pair in starts.windows(2).take(cols - 1) {
        col_x.push((((pair[0] + pair[1]) / 2.0 - region.x0) / region.width().max(1e-6)).clamp(0.0, 1.0));
    }
    col_x.push(1.0);
    block.rows = rows;
    block.col_x = col_x;
    block.row_y = row_y;
    block.grid = false;
    Some(block)
}

fn check_sufficient(layout: &PageLayout, image: &RgbImage) -> Result<(), String> {
    if layout.blocks.is_empty() {
        return Err("staged: no layout blocks detected".into());
    }
    let text_chars: usize = layout
        .blocks
        .iter()
        .map(|b| {
            b.text.chars().count()
                + b.rows
                    .iter()
                    .flat_map(|r| r.iter())
                    .map(|c| c.chars().count())
                    .sum::<usize>()
        })
        .sum();
    let mut sampled = 0usize;
    let mut ink = 0usize;
    for y in (0..image.height()).step_by(4) {
        for x in (0..image.width()).step_by(4) {
            let p = image.get_pixel(x, y).0;
            sampled += 1;
            if (p[0] as u32 + p[1] as u32 + p[2] as u32) < 540 {
                ink += 1;
            }
        }
    }
    let ink_fraction = if sampled == 0 {
        0.0
    } else {
        ink as f32 / sampled as f32
    };
    let has_crop_or_table = layout
        .blocks
        .iter()
        .any(|b| b.kind.is_crop() || b.kind == BlockKind::Table);
    if text_chars < 12 && ink_fraction > 0.004 && !has_crop_or_table {
        return Err(format!(
            "staged: only {text_chars} OCR characters on an inked page"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region(label: &'static str, bbox: [f32; 4]) -> Region {
        Region {
            label,
            score: 0.9,
            bbox: BBox { x0: bbox[0], y0: bbox[1], x1: bbox[2], y1: bbox[3] },
        }
    }
    fn line(text: &str, bbox: [f32; 4]) -> OcrLine {
        OcrLine {
            text: text.into(),
            confidence: 0.95,
            bbox: BBox { x0: bbox[0], y0: bbox[1], x1: bbox[2], y1: bbox[3] },
        }
    }
    fn blank() -> RgbImage {
        RgbImage::from_pixel(800, 1000, image::Rgb([255, 255, 255]))
    }
    fn all_text(layout: &PageLayout) -> String {
        layout.expected_text()
    }

    #[test]
    #[ignore = "manual staged-model probe; set PAPERTRAIL_PROBE_IMAGE"]
    fn staged_probe_image() {
        let path = std::env::var("PAPERTRAIL_PROBE_IMAGE").expect("probe image");
        let image = image::open(&path).expect("open probe").to_rgb8();
        let layout = try_layout(&image, 612.0, 792.0, true).expect("staged layout");
        println!("{}", serde_json::to_string_pretty(&layout).unwrap());
    }

    #[test]
    fn manifest_is_pinned_and_in_size_budget() {
        let total: u64 = MODELS.iter().map(|m| m.size).sum();
        assert!((220_000_000..=320_000_000).contains(&total), "{total}");
        for m in MODELS {
            assert_eq!(m.sha256.len(), 64);
            assert!(m.sha256.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn heron_decode_applies_label_thresholds_and_nms() {
        let mut logits = vec![-8.0; 300 * 17];
        let mut boxes = vec![0.0; 300 * 4];
        // title at query 0, duplicate title at query 1, weak text at 2.
        logits[10] = 4.0;
        logits[17 + 10] = 3.5;
        logits[2 * 17 + 9] = -0.1; // below the 0.5 text threshold
        boxes[0..4].copy_from_slice(&[0.5, 0.1, 0.6, 0.08]);
        boxes[4..8].copy_from_slice(&[0.5, 0.1, 0.6, 0.08]);
        boxes[8..12].copy_from_slice(&[0.5, 0.5, 0.6, 0.1]);
        let regions = decode_heron(&logits, &boxes, 300, 17);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].label, "title");
    }

    #[test]
    fn ctc_decode_collapses_repeats_and_blank() {
        let dict = vec!["".into(), "A".into(), "B".into(), " ".into()];
        let probs = vec![
            0.1, 0.9, 0.0, 0.0,
            0.1, 0.8, 0.1, 0.0,
            0.9, 0.0, 0.1, 0.0,
            0.0, 0.0, 0.0, 0.9,
            0.0, 0.1, 0.9, 0.0,
        ];
        assert_eq!(decode_ctc(&dict, &probs, 4).0, "A B");
    }

    #[test]
    fn otsl_grid_preserves_empty_cell_and_spans() {
        let otsl = vec![TF_CHED, TF_CHED, TF_CHED, TF_NL, TF_FCEL, TF_ECEL, TF_FCEL, TF_NL];
        let boxes = vec![[0.16, 0.25, 0.3, 0.4]; 6];
        let cells = build_cells(&otsl, &boxes, &[2; 6]);
        assert_eq!(cells.len(), 6);
        assert_eq!((cells[4].row, cells[4].col), (1, 1));
    }

    #[test]
    fn reading_order_keeps_warranty_columns_paired() {
        let regions = vec![
            region("section_header", [0.05, 0.1, 0.3, 0.16]),
            region("text", [0.05, 0.18, 0.3, 0.7]),
            region("section_header", [0.37, 0.1, 0.62, 0.16]),
            region("text", [0.37, 0.18, 0.62, 0.7]),
            region("section_header", [0.69, 0.1, 0.95, 0.16]),
            region("text", [0.69, 0.18, 0.95, 0.7]),
        ];
        assert_eq!(reading_order((0..6).collect(), &regions), vec![0, 1, 2, 3, 4, 5]);
    }

    #[test]
    fn utility_table_and_amount_box_do_not_duplicate() {
        let regions = vec![
            region("title", [0.08, 0.05, 0.6, 0.11]),
            region("table", [0.08, 0.25, 0.92, 0.55]),
            region("text", [0.62, 0.62, 0.92, 0.72]),
        ];
        let lines = vec![
            line("Utility Bill", [0.1, 0.06, 0.4, 0.1]),
            line("Electric", [0.1, 0.3, 0.3, 0.34]),
            line("Taxes and fees", [0.1, 0.4, 0.35, 0.44]),
            line("$12.00", [0.75, 0.4, 0.85, 0.44]),
            line("Amount due $123.45", [0.65, 0.65, 0.9, 0.7]),
        ];
        let cells = vec![
            TableCell { row: 0, col: 0, colspan: 1, rowspan: 1, bbox: BBox { x0: 0.08, y0: 0.25, x1: 0.5, y1: 0.37 }, class: 2 },
            TableCell { row: 0, col: 1, colspan: 1, rowspan: 1, bbox: BBox { x0: 0.5, y0: 0.25, x1: 0.7, y1: 0.37 }, class: 1 },
            TableCell { row: 0, col: 2, colspan: 1, rowspan: 1, bbox: BBox { x0: 0.7, y0: 0.25, x1: 0.92, y1: 0.37 }, class: 2 },
            TableCell { row: 1, col: 0, colspan: 1, rowspan: 1, bbox: BBox { x0: 0.08, y0: 0.37, x1: 0.5, y1: 0.55 }, class: 2 },
            TableCell { row: 1, col: 1, colspan: 1, rowspan: 1, bbox: BBox { x0: 0.5, y0: 0.37, x1: 0.7, y1: 0.55 }, class: 1 },
            TableCell { row: 1, col: 2, colspan: 1, rowspan: 1, bbox: BBox { x0: 0.7, y0: 0.37, x1: 0.92, y1: 0.55 }, class: 2 },
        ];
        let mut tables = HashMap::new();
        tables.insert(1, cells);
        let layout = assemble(regions, lines, &tables, &blank(), 612.0, 792.0);
        let text = all_text(&layout);
        assert_eq!(text.matches("Amount due").count(), 1);
        let table = layout.blocks.iter().find(|b| b.kind == BlockKind::Table).unwrap();
        assert_eq!(table.rows[1][1], "");
        assert_eq!(table.rows[1][2], "$12.00");
    }

    #[test]
    fn receipt_lines_stay_separate_and_barcode_once() {
        let regions = vec![region("text", [0.2, 0.05, 0.8, 0.9])];
        let lines = vec![
            line("Eggs 4.99", [0.25, 0.2, 0.75, 0.24]),
            line("Milk 3.49", [0.25, 0.27, 0.75, 0.31]),
            line("TOTAL 8.48", [0.25, 0.4, 0.75, 0.44]),
            line("8 901234 567890", [0.3, 0.7, 0.7, 0.74]),
        ];
        let layout = assemble(regions, lines, &HashMap::new(), &blank(), 612.0, 792.0);
        let text = all_text(&layout);
        assert!(text.contains("Eggs 4.99\nMilk 3.49"));
        assert_eq!(text.matches("901234").count(), 1);
    }

    #[test]
    fn manual_parts_table_survives_without_invented_boxes() {
        let regions = vec![
            region("table", [0.08, 0.15, 0.92, 0.45]),
            region("text", [0.08, 0.55, 0.92, 0.8]),
        ];
        let lines = vec![
            line("A", [0.1, 0.2, 0.15, 0.24]),
            line("Bracket", [0.3, 0.2, 0.55, 0.24]),
            line("B", [0.1, 0.3, 0.15, 0.34]),
            line("Screw", [0.3, 0.3, 0.5, 0.34]),
            line("1. Attach bracket.", [0.1, 0.6, 0.7, 0.65]),
        ];
        let layout = assemble(regions, lines, &HashMap::new(), &blank(), 612.0, 792.0);
        assert_eq!(layout.count(BlockKind::Box), 0);
        assert_eq!(layout.count(BlockKind::Table), 1);
        assert!(all_text(&layout).contains("Attach bracket"));
    }

    #[test]
    fn warranty_columns_are_not_flattened() {
        let regions = vec![
            region("text", [0.05, 0.1, 0.3, 0.8]),
            region("text", [0.37, 0.1, 0.62, 0.8]),
            region("text", [0.69, 0.1, 0.95, 0.8]),
        ];
        let lines = vec![
            line("English warranty", [0.06, 0.12, 0.29, 0.16]),
            line("Garantie francaise", [0.7, 0.12, 0.94, 0.16]),
            line("Garantia espanola", [0.38, 0.12, 0.61, 0.16]),
        ];
        let layout = assemble(regions, lines, &HashMap::new(), &blank(), 612.0, 792.0);
        assert_eq!(layout.blocks.len(), 3);
        for block in &layout.blocks {
            assert_eq!(block.text.lines().count(), 1);
        }
    }

    #[test]
    fn form_labels_and_checkboxes_appear_once() {
        let regions = vec![
            region("form", [0.08, 0.1, 0.92, 0.9]),
            region("text", [0.12, 0.15, 0.5, 0.2]),
            region("checkbox_unselected", [0.12, 0.3, 0.16, 0.34]),
            region("text", [0.18, 0.3, 0.5, 0.34]),
            region("checkbox_selected", [0.12, 0.4, 0.16, 0.44]),
            region("text", [0.18, 0.4, 0.5, 0.44]),
        ];
        let lines = vec![
            line("Name", [0.13, 0.16, 0.3, 0.19]),
            line("Yes", [0.19, 0.31, 0.3, 0.33]),
            line("No", [0.19, 0.41, 0.3, 0.43]),
        ];
        let layout = assemble(regions, lines, &HashMap::new(), &blank(), 612.0, 792.0);
        let text = all_text(&layout);
        assert_eq!(text.matches("Name").count(), 1);
        assert_eq!(text.matches('☐').count(), 1);
        assert_eq!(text.matches('☑').count(), 1);
    }

    #[test]
    fn base_name_never_leaks_a_path() {
        assert_eq!(base_name(Path::new("/home/someone/models/ocr_det.onnx")), "ocr_det.onnx");
        assert_eq!(base_name(Path::new("ocr_det.onnx")), "ocr_det.onnx");
    }

    #[test]
    fn helper_request_round_trips_with_spaces_in_path() {
        let req = format_helper_request(
            Path::new("/tmp/some user/page 1.rgb"), 100, 200, 612.0, 792.0, true);
        let (path, w, h, pw, ph, quick) = parse_helper_request(&req).unwrap();
        assert_eq!(path, Path::new("/tmp/some user/page 1.rgb"));
        assert_eq!((w, h, pw, ph, quick), (100, 200, 612.0, 792.0, true));
        assert!(parse_helper_request("nonsense").is_err());
    }

    #[test]
    fn helper_error_reply_is_not_a_layout() {
        let err = parse_helper_response(r#"{"error":"staged: load ocr_det.onnx: x"}"#)
            .unwrap_err();
        assert!(err.contains("ocr_det.onnx"));
        assert!(parse_helper_response("not json").is_err());
    }

    #[test]
    fn unload_without_load_is_idempotent() {
        // Nothing loaded in the test process; close-time unload
        // must be a harmless no-op, twice.
        assert!(unload().contains("not"));
        assert!(unload().contains("not"));
    }

    #[test]
    fn sideways_corrected_page_assembles_upright_text() {
        // Geometry correction rotates before staged detection; the
        // assembly contract is ordinary upright regions/lines.
        let regions = vec![region("title", [0.1, 0.1, 0.9, 0.2])];
        let lines = vec![line("SIDEWAYS", [0.2, 0.12, 0.8, 0.18])];
        let layout = assemble(regions, lines, &HashMap::new(), &blank(), 792.0, 612.0);
        assert_eq!(all_text(&layout).trim(), "SIDEWAYS");
    }
}
