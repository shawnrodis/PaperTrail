//! Parallel pipeline: CPU pools around a single GPU vision queue.
//!
//! ```text
//! render pool (CPU) --[bounded]--> vision queue (1 GPU worker,
//!   Ollama num_gpu=-1, keep_alive) --[bounded]--> cleanup pool
//!   (CPU) --[bounded]--> collector
//! ```
//!
//! Bounded `sync_channel`s give backpressure: at most
//! `workers + queue` full 300 dpi pages exist at once, however long
//! the document is. While Ollama is busy on page N, the CPU pools
//! render/encode page N+1.. and clean up page N-1... — the GPU
//! never waits on PNG encoding and the CPU never waits on vision
//! except through the bounded queues.
//!
//! A stage error aborts the run (workers drain, nobody
//! deadlocks), but every completed page layout is checkpointed
//! to disk as it finishes: re-running the same conversion
//! resumes from the checkpoint and only redoes missing pages,
//! so a GPU/Ollama crash mid-document never loses finished
//! work. No page is ever replaced with a text-only reflow or a
//! placeholder.

use crate::cleanup::{prepare_crops_with, PageTimings, PreparedPage};
use crate::layout::{PageLayout, Preset};
use crate::geometry::{correct_geometry_with, GeometryFix};
use crate::render::{
    encode_png, ink_mask, parallel_render_available, render_page, InkMask, PageSize, RENDER_DPI,
};
use crate::repair::repair_layout_page;
use crate::vision::VisionClient;
use image::RgbImage;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Pages waiting for the GPU. Small on purpose: each queued page is
/// a 300 dpi raster + PNG in RAM.
pub const VISION_QUEUE_CAPACITY: usize = 2;
pub const CLEANUP_QUEUE_CAPACITY: usize = 2;

#[derive(Debug, Clone, Serialize, Default)]
pub struct PipelineStats {
    pub cpu_workers_render: usize,
    pub cpu_workers_cleanup: usize,
    pub vision_queue_capacity: usize,
    pub cleanup_queue_capacity: usize,
    pub vision_queue_max_depth: usize,
    pub cleanup_queue_max_depth: usize,
    pub wall_ms: u64,
    pub render_total_ms: u64,
    pub png_encode_total_ms: u64,
    pub vision_total_ms: u64,
    pub vision_queue_wait_total_ms: u64,
    pub cleanup_total_ms: u64,
    pub rebuild_ms: u64,
    pub verify_total_ms: u64,
    /// Sum of CPU stage busy time / (wall x CPU workers), 0..=1.
    pub cpu_pool_utilization: f32,
    /// Process CPU time where the OS exposes it cheaply (Linux
    /// /proc); null elsewhere rather than a made-up number.
    pub process_cpu_ms: Option<u64>,
    /// From GPU sampling during the run (NVML dlopen first, then
    /// nvidia-smi, AMD sysfs, macOS IOAccelerator); null when no
    /// backend is available — never guessed.
    pub gpu_util_avg_pct: Option<f32>,
    pub gpu_util_max_pct: Option<f32>,
    pub gpu_memory_used_max_mib: Option<u64>,
    pub gpu_samples: usize,
    pub gpu_note: String,
    /// Native Pdfium renders ran in parallel (per-thread library
    /// copies) rather than through the serialized bindings.
    pub parallel_pdfium: bool,
    pub resumed_pages: usize,
    pub deskewed_pages: usize,
    pub autocropped_pages: usize,
    pub sideways_pages: usize,
    pub layout_repairs: usize,
}

struct RenderedPage {
    index: usize,
    width_pt: f32,
    height_pt: f32,
    image: RgbImage,
    png: Vec<u8>,
    source_mask: InkMask,
    timings: PageTimings,
    enqueued_at: Instant,
    geometry: GeometryFix,
}

struct VisionPage {
    rendered: RenderedPage,
    layout: PageLayout,
}

fn cpu_workers() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    (cores / 2).clamp(2, 4)
}

fn record_error(slot: &Mutex<Option<String>>, abort: &AtomicBool, msg: String) {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        *guard = Some(msg);
    }
    abort.store(true, Ordering::SeqCst);
}

/// GPU utilization backend, probed once in preference order:
/// NVML (dlopen-ed driver library, no nvidia-smi process), then
/// nvidia-smi, then AMD sysfs (Linux) / IOAccelerator (macOS).
/// None of them present = reported as not measured, never guessed.
enum GpuBackend {
    Nvml(Nvml),
    NvidiaSmi,
    AmdSysfs(std::path::PathBuf),
    MacIoAccelerator,
    /// Windows PDH GPU Engine counters via typeperf — covers
    /// AMD/Intel GPUs on Windows, where no vendor backend exists.
    WindowsPdh,
}

impl GpuBackend {
    fn probe() -> Option<GpuBackend> {
        if let Some(nvml) = Nvml::load() {
            return Some(GpuBackend::Nvml(nvml));
        }
        if sample_nvidia_smi().is_some() {
            return Some(GpuBackend::NvidiaSmi);
        }
        if let Some(dir) = amd_sysfs_dir() {
            return Some(GpuBackend::AmdSysfs(dir));
        }
        if cfg!(target_os = "macos") && sample_macos_ioreg().is_some() {
            return Some(GpuBackend::MacIoAccelerator);
        }
        if cfg!(windows) && sample_windows_pdh().is_some() {
            return Some(GpuBackend::WindowsPdh);
        }
        None
    }
    fn name(&self) -> &'static str {
        match self {
            GpuBackend::Nvml(_) => "NVML",
            GpuBackend::NvidiaSmi => "nvidia-smi",
            GpuBackend::AmdSysfs(_) => "AMD sysfs gpu_busy_percent",
            GpuBackend::MacIoAccelerator => "macOS IOAccelerator",
            GpuBackend::WindowsPdh => "Windows PDH GPU Engine counters",
        }
    }
    /// (utilization %, memory used MiB if the backend reports it)
    fn sample(&self) -> Option<(f32, Option<u64>)> {
        match self {
            GpuBackend::Nvml(nvml) => nvml.sample(),
            GpuBackend::NvidiaSmi => sample_nvidia_smi(),
            GpuBackend::AmdSysfs(dir) => sample_amd_sysfs(dir),
            GpuBackend::MacIoAccelerator => sample_macos_ioreg().map(|u| (u, None)),
            GpuBackend::WindowsPdh => sample_windows_pdh().map(|u| (u, None)),
        }
    }
}

/// NVML via dlopen: the driver library is loaded at runtime, so
/// machines without NVIDIA hardware simply fail the probe.
struct Nvml {
    _lib: libloading::Library,
    device: *mut std::ffi::c_void,
    get_utilization: unsafe extern "C" fn(*mut std::ffi::c_void, *mut NvmlUtilization) -> i32,
    get_memory: unsafe extern "C" fn(*mut std::ffi::c_void, *mut NvmlMemory) -> i32,
}

// The sampler thread owns the backend; NVML handles are used
// from that one thread only.
unsafe impl Send for Nvml {}

#[repr(C)]
#[derive(Default)]
struct NvmlUtilization {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
#[derive(Default)]
struct NvmlMemory {
    total: u64,
    free: u64,
    used: u64,
}

impl Nvml {
    fn load() -> Option<Nvml> {
        let names: &[&str] = if cfg!(windows) {
            &["nvml.dll"]
        } else if cfg!(target_os = "macos") {
            &[]
        } else {
            &["libnvidia-ml.so.1", "libnvidia-ml.so"]
        };
        for name in names {
            let lib = match unsafe { libloading::Library::new(*name) } {
                Ok(lib) => lib,
                Err(_) => continue,
            };
            type InitFn = unsafe extern "C" fn() -> i32;
            type CountFn = unsafe extern "C" fn(*mut u32) -> i32;
            type HandleFn = unsafe extern "C" fn(u32, *mut *mut std::ffi::c_void) -> i32;
            unsafe {
                let init: libloading::Symbol<InitFn> = match lib
                    .get(b"nvmlInit_v2\0")
                    .or_else(|_| lib.get(b"nvmlInit\0"))
                {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                if init() != 0 {
                    continue;
                }
                let count_fn: libloading::Symbol<CountFn> =
                    match lib.get(b"nvmlDeviceGetCount_v2\0") {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                let mut count = 0u32;
                if count_fn(&mut count) != 0 || count == 0 {
                    continue;
                }
                let handle_fn: libloading::Symbol<HandleFn> =
                    match lib.get(b"nvmlDeviceGetHandleByIndex_v2\0") {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                let mut device: *mut std::ffi::c_void = std::ptr::null_mut();
                if handle_fn(0, &mut device) != 0 || device.is_null() {
                    continue;
                }
                let get_utilization = match lib.get::<
                    unsafe extern "C" fn(*mut std::ffi::c_void, *mut NvmlUtilization) -> i32,
                >(b"nvmlDeviceGetUtilizationRates\0")
                {
                    Ok(s) => *s,
                    Err(_) => continue,
                };
                let get_memory = match lib.get::<
                    unsafe extern "C" fn(*mut std::ffi::c_void, *mut NvmlMemory) -> i32,
                >(b"nvmlDeviceGetMemoryInfo\0")
                {
                    Ok(s) => *s,
                    Err(_) => continue,
                };
                let nvml = Nvml {
                    _lib: lib,
                    device,
                    get_utilization,
                    get_memory,
                };
                if nvml.sample().is_some() {
                    return Some(nvml);
                }
            }
        }
        None
    }

    fn sample(&self) -> Option<(f32, Option<u64>)> {
        let mut util = NvmlUtilization::default();
        let rc = unsafe { (self.get_utilization)(self.device, &mut util) };
        if rc != 0 {
            return None;
        }
        let mut mem = NvmlMemory::default();
        let mem_mib = if unsafe { (self.get_memory)(self.device, &mut mem) } == 0 {
            Some(mem.used / (1024 * 1024))
        } else {
            None
        };
        Some((util.gpu as f32, mem_mib))
    }
    fn sample_full(&self) -> Option<(f32, Option<u64>, Option<u64>)> {
        let mut util = NvmlUtilization::default();
        if unsafe { (self.get_utilization)(self.device, &mut util) } != 0 {
            return None;
        }
        let mut mem = NvmlMemory::default();
        let (used, total) =
            if unsafe { (self.get_memory)(self.device, &mut mem) } == 0 {
                (Some(mem.used / (1024 * 1024)),
                 Some(mem.total / (1024 * 1024)))
            } else { (None, None) };
        Some((util.gpu as f32, used, total))
    }
}

fn sample_nvidia_smi() -> Option<(f32, Option<u64>)> {
    let mut cmd = std::process::Command::new("nvidia-smi");
    cmd.args([
        "--query-gpu=utilization.gpu,memory.used",
        "--format=csv,noheader,nounits",
    ]);
    // No console flash from the GUI app (same as typeperf).
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let child = cmd.spawn().ok()?;
    crate::spawnlog::log_spawn(Some(child.id()), "nvidia-smi",
        &["--query-gpu=utilization.gpu,memory.used",
          "--format=csv,noheader,nounits"],
        "create_no_window", "gpu-probe", true);
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_nvidia_smi(&String::from_utf8_lossy(&out.stdout))
}

fn parse_nvidia_smi(text: &str) -> Option<(f32, Option<u64>)> {
    let line = text.lines().next()?;
    let mut parts = line.split(',').map(|s| s.trim());
    let util: f32 = parts.next()?.parse().ok()?;
    let mem = parts.next().and_then(|m| m.parse::<u64>().ok());
    Some((util, mem))
}

/// First AMD GPU device dir exposing gpu_busy_percent.
fn amd_sysfs_dir() -> Option<std::path::PathBuf> {
    let drm = std::path::Path::new("/sys/class/drm");
    let entries = std::fs::read_dir(drm).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let device = entry.path().join("device");
        if device.join("gpu_busy_percent").exists() {
            return Some(device);
        }
    }
    None
}

fn sample_amd_sysfs(device: &std::path::Path) -> Option<(f32, Option<u64>)> {
    let util: f32 = std::fs::read_to_string(device.join("gpu_busy_percent"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let mem_mib = std::fs::read_to_string(device.join("mem_info_vram_used"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|bytes| bytes / (1024 * 1024));
    Some((util, mem_mib))
}

fn sample_macos_ioreg() -> Option<f32> {
    let child = std::process::Command::new("ioreg")
        .args(["-r", "-c", "IOAccelerator", "-d", "1"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    crate::spawnlog::log_spawn(Some(child.id()), "ioreg",
        &["-r", "-c", "IOAccelerator", "-d", "1"],
        "none", "gpu-probe", true);
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_ioreg_utilization(&String::from_utf8_lossy(&out.stdout))
}

/// `"Device Utilization %"=37` inside PerformanceStatistics.
fn parse_ioreg_utilization(text: &str) -> Option<f32> {
    for line in text.lines() {
        if let Some(pos) = line.find("\"Device Utilization %\"") {
            let rest = &line[pos..];
            let eq = rest.find('=')?;
            let num: String = rest[eq + 1..]
                .chars()
                .skip_while(|c| c.is_whitespace())
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            if let Ok(v) = num.parse::<f32>() {
                return Some(v);
            }
        }
    }
    None
}

/// Windows GPU utilization from PDH "GPU Engine" counters
/// (the same source Task Manager uses), via typeperf one
/// sample. Utilization = busiest engine type, summing the
/// per-process instances of that type, capped at 100.
#[cfg(windows)]
fn sample_windows_pdh() -> Option<f32> {
    use std::os::windows::process::CommandExt;
    let child = std::process::Command::new("typeperf")
        .args(["\\GPU Engine(*)\\Utilization Percentage", "-sc", "1"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    crate::spawnlog::log_spawn(Some(child.id()), "typeperf",
        &["GPU-Engine-Utilization", "-sc", "1"],
        "create_no_window", "gpu-probe", true);
    let out = child.wait_with_output().ok()?;
    if !out.status.success() { return None; }
    parse_typeperf_gpu(&String::from_utf8_lossy(&out.stdout))
}
#[cfg(not(windows))]
fn sample_windows_pdh() -> Option<f32> { None }

/// Parse typeperf CSV: header row of counter paths (instance
/// names carry engtype_<type>), then one data row.
fn parse_typeperf_gpu(text: &str) -> Option<f32> {
    let mut lines = text.lines().filter(|l| l.contains(','));
    let header = lines.next()?;
    let data = lines.next()?;
    let cols: Vec<&str> = header.split(',').collect();
    let vals: Vec<&str> = data.split(',').collect();
    let mut per_type: std::collections::HashMap<String, f32> =
        std::collections::HashMap::new();
    for (i, col) in cols.iter().enumerate().skip(1) {
        let Some(pos) = col.find("engtype_") else { continue };
        let eng: String = col[pos + 8..].chars()
            .take_while(|c| c.is_alphanumeric()).collect();
        let v: f32 = vals.get(i)
            .and_then(|s| s.trim().trim_matches('"').parse().ok())
            .unwrap_or(0.0);
        *per_type.entry(eng).or_default() += v;
    }
    per_type.values().cloned().fold(None, |a: Option<f32>, v| {
        Some(a.map_or(v, |x| x.max(v)))
    }).map(|v| v.min(100.0))
}

/// Live GPU sample for the progress snapshot (util %, VRAM
/// used MiB, VRAM total MiB). Backend probed once, cached;
/// throttled by the caller. NVML reports totals; nvidia-smi
/// fallback queries memory.total too.
pub fn sample_live_gpu() -> Option<(f32, Option<u64>, Option<u64>)> {
    use std::sync::OnceLock;
    // GpuBackend holds an NVML handle; the progress poll is
    // single-threaded UI polling, so sharing it is sound here.
    struct Wrap(Option<GpuBackend>);
    unsafe impl Sync for Wrap {}
    static WRAP: OnceLock<Wrap> = OnceLock::new();
    let backend = WRAP.get_or_init(|| Wrap(GpuBackend::probe())).0.as_ref()?;
    match backend {
        GpuBackend::Nvml(nvml) => nvml.sample_full(),
        GpuBackend::NvidiaSmi => {
            // Timeout-bounded: a wedged driver query must not
            // stall the progress poll / live stats.
            let mut cmd = std::process::Command::new("nvidia-smi");
            cmd.args(["--query-gpu=utilization.gpu,memory.used,memory.total",
                      "--format=csv,noheader,nounits"])
                .stdout(std::process::Stdio::piped());
            // Polled while converting: never flash a console.
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            let mut child = cmd.spawn().ok()?;
            crate::spawnlog::log_spawn(Some(child.id()), "nvidia-smi",
                &["--query-gpu=utilization.gpu,memory.used,memory.total",
                  "--format=csv,noheader,nounits"],
                "create_no_window", "gpu-live-probe", true);
            let t = Instant::now();
            let out = loop {
                match child.try_wait() {
                    Ok(Some(_)) => break child.wait_with_output().ok()?,
                    Ok(None) if t.elapsed() > Duration::from_secs(2) => {
                        let _ = child.kill(); return None;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                    Err(_) => return None,
                }
            };
            if !out.status.success() { return None; }
            let text = String::from_utf8_lossy(&out.stdout);
            let mut parts = text.lines().next()?.split(',').map(|x| x.trim());
            Some((parts.next()?.parse().ok()?,
                  parts.next().and_then(|m| m.parse().ok()),
                  parts.next().and_then(|m| m.parse().ok())))
        }
        other => other.sample().map(|(u, m)| (u, m, None)),
    }
}

/// Optional GPU sampler: polls the probed backend while the
/// pipeline runs.
struct GpuSampler {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<(Vec<f32>, Vec<u64>, Option<&'static str>)>>,
}

impl GpuSampler {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut utils = Vec::new();
            let mut mems = Vec::new();
            let backend = GpuBackend::probe();
            let name = backend.as_ref().map(|b| b.name());
            if let Some(backend) = backend {
                while !flag.load(Ordering::SeqCst) {
                    match backend.sample() {
                        Some((util, mem)) => {
                            utils.push(util);
                            if let Some(mem) = mem {
                                mems.push(mem);
                            }
                        }
                        None => break,
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
            (utils, mems, name)
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    fn finish(mut self, stats: &mut PipelineStats) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            if let Ok((utils, mems, backend)) = handle.join() {
                stats.gpu_samples = utils.len();
                if let (Some(name), false) = (backend, utils.is_empty()) {
                    stats.gpu_util_avg_pct =
                        Some(utils.iter().sum::<f32>() / utils.len() as f32);
                    stats.gpu_util_max_pct =
                        utils.iter().cloned().fold(None, |a: Option<f32>, u| {
                            Some(a.map_or(u, |x| x.max(u)))
                        });
                    stats.gpu_memory_used_max_mib = mems.iter().max().cloned();
                    stats.gpu_note = format!("{name} sampled every 500 ms");
                } else {
                    stats.gpu_note =
                        "no GPU utilization backend (NVML/nvidia-smi/AMD sysfs/IOAccelerator/Windows PDH); \
                         GPU utilization not measured"
                            .to_string();
                }
            }
        }
    }
}

/// Process CPU time (user+system): getrusage on Unix,
/// GetProcessTimes on Windows, /proc on Linux as a fallback.
fn process_cpu_ms() -> Option<u64> {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct FileTime {
            low: u32,
            high: u32,
        }
        extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn GetProcessTimes(
                process: *mut std::ffi::c_void,
                creation: *mut FileTime,
                exit: *mut FileTime,
                kernel: *mut FileTime,
                user: *mut FileTime,
            ) -> i32;
        }
        let (mut c, mut e, mut k, mut u) = (
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
        );
        let ok = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut c,
                &mut e,
                &mut k,
                &mut u,
            )
        };
        if ok != 0 {
            let ticks = |t: &FileTime| ((t.high as u64) << 32) | t.low as u64;
            // FILETIME ticks are 100 ns.
            return Some((ticks(&k) + ticks(&u)) / 10_000);
        }
        return None;
    }
    #[cfg(unix)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct Timeval {
            sec: i64,
            usec: i64,
        }
        #[repr(C)]
        struct Rusage {
            utime: Timeval,
            stime: Timeval,
            rest: [i64; 14],
        }
        extern "C" {
            fn getrusage(who: i32, usage: *mut Rusage) -> i32;
        }
        let mut usage = Rusage {
            utime: Timeval::default(),
            stime: Timeval::default(),
            rest: [0; 14],
        };
        if unsafe { getrusage(0, &mut usage) } == 0 {
            let ms = |t: &Timeval| (t.sec.max(0) as u64) * 1000 + (t.usec.max(0) as u64) / 1000;
            return Some(ms(&usage.utime) + ms(&usage.stime));
        }
    }
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let after_comm = stat.rsplit(')').next()?;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    // fields[0] is state (field 3 overall); utime/stime are fields
    // 14/15 overall, i.e. indices 11/12 here. USER_HZ is 100 on
    // effectively every Linux PaperTrail would run on.
    let utime: u64 = fields.get(11)?.parse().ok()?;
    let stime: u64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) * 10)
}

pub struct PipelineOutput {
    pub pages: Vec<PreparedPage>,
    pub stats: PipelineStats,
}

// ---------------------------------------------------------- checkpoint
//
// Completed page layouts, one JSON per page beside the output
// (`<output>.papertrail-checkpoint/`). The manifest pins the
// checkpoint to this exact input (size + mtime), model, preset
// and page geometry; anything else is discarded, never reused
// blindly. Deleted by the caller after a verified conversion.

#[derive(serde::Serialize, serde::Deserialize)]
struct CheckpointPage {
    width_pt: f32,
    height_pt: f32,
    layout: PageLayout,
}

fn checkpoint_manifest(input: &Path, sizes: &[PageSize], model: &str, preset: Preset)
    -> String {
    let (len, mtime) = std::fs::metadata(input)
        .map(|m| {
            let t = m.modified().ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| format!("{}.{}", d.as_secs(), d.subsec_nanos()))
                .unwrap_or_default();
            (m.len(), t)
        })
        .unwrap_or((0, String::new()));
    let geometry: Vec<String> = sizes.iter()
        .map(|s| format!("{:.1}x{:.1}", s.width_pt, s.height_pt)).collect();
    format!("input_len={len} mtime={mtime} model={model} preset={} pages={} {}",
        preset.as_str(), sizes.len(), geometry.join(","))
}

/// Validate (or reset) the checkpoint dir; returns it when usable.
fn prepare_checkpoint(dir: &Path, manifest: &str) -> Option<PathBuf> {
    let manifest_path = dir.join("manifest.txt");
    if let Ok(existing) = std::fs::read_to_string(&manifest_path) {
        if existing.trim() == manifest {
            return Some(dir.to_path_buf());
        }
        // Different input/model/preset: stale pages must not leak
        // into this conversion.
        let _ = std::fs::remove_dir_all(dir);
    }
    std::fs::create_dir_all(dir).ok()?;
    std::fs::write(&manifest_path, manifest).ok()?;
    Some(dir.to_path_buf())
}

fn checkpoint_load(dir: &Path, index: usize, width_pt: f32, height_pt: f32)
    -> Option<PageLayout> {
    let text = std::fs::read_to_string(dir.join(format!("page-{index:04}.json"))).ok()?;
    let page: CheckpointPage = serde_json::from_str(&text).ok()?;
    if (page.width_pt - width_pt).abs() > 2.0
        || (page.height_pt - height_pt).abs() > 2.0 {
        return None;
    }
    Some(page.layout)
}

fn checkpoint_save(dir: &Path, index: usize, width_pt: f32, height_pt: f32,
    layout: &PageLayout) -> Result<(), String> {
    let page = CheckpointPage { width_pt, height_pt, layout: layout.clone() };
    let text = serde_json::to_string(&page).map_err(|e| e.to_string())?;
    // Write-then-rename so a crash mid-write never leaves a
    // truncated page that resume would trust.
    let tmp = dir.join(format!("page-{index:04}.json.tmp"));
    std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, dir.join(format!("page-{index:04}.json")))
        .map_err(|e| e.to_string())
}

/// Run render -> vision -> cleanup for every page. `sizes` comes
/// from a prior Pdfium pass so workers know each page's geometry.
#[allow(dead_code)] // default-preset wrapper, used by tests
pub fn run_pipeline(
    input: &Path,
    sizes: &[PageSize],
    ollama_url: &str,
    model: &str,
) -> Result<PipelineOutput, String> {
    run_pipeline_preset(input, sizes, ollama_url, model, Preset::Manual, None)
}

pub fn run_pipeline_preset(
    input: &Path,
    sizes: &[PageSize],
    ollama_url: &str,
    model: &str,
    preset: Preset,
    checkpoint_dir: Option<&Path>,
) -> Result<PipelineOutput, String> {
    let wall = Instant::now();
    let cpu_start = process_cpu_ms();
    let workers = cpu_workers();
    let page_count = sizes.len();
    let input_buf: PathBuf = input.to_path_buf();

    let abort = Arc::new(AtomicBool::new(false));
    let error_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let vision_depth = Arc::new(AtomicUsize::new(0));
    let vision_max = Arc::new(AtomicUsize::new(0));
    let cleanup_depth = Arc::new(AtomicUsize::new(0));
    let cleanup_max = Arc::new(AtomicUsize::new(0));

    let (vision_tx, vision_rx) = sync_channel::<RenderedPage>(VISION_QUEUE_CAPACITY);
    let (cleanup_tx, cleanup_rx) = sync_channel::<VisionPage>(CLEANUP_QUEUE_CAPACITY);
    let (done_tx, done_rx) = sync_channel::<PreparedPage>(CLEANUP_QUEUE_CAPACITY + workers);

    let checkpoint = checkpoint_dir.and_then(|dir| {
        prepare_checkpoint(dir, &checkpoint_manifest(input, sizes, model, preset))
    });
    let resumed = Arc::new(AtomicUsize::new(0));
    crate::progress::start(page_count);
    let gpu = GpuSampler::start();

    let pages_result = std::thread::scope(|scope| {
        // ---- CPU render pool -------------------------------------
        let next_page = Arc::new(AtomicUsize::new(0));
        let mut render_handles = Vec::new();
        for _ in 0..workers {
            let vision_tx = vision_tx.clone();
            let next_page = next_page.clone();
            let abort = abort.clone();
            let error_slot = error_slot.clone();
            let vision_depth = vision_depth.clone();
            let vision_max = vision_max.clone();
            let input_buf = input_buf.clone();
            render_handles.push(scope.spawn(move || {
                loop {
                    if abort.load(Ordering::SeqCst) || crate::progress::cancelled() {
                        return;
                    }
                    let index = next_page.fetch_add(1, Ordering::SeqCst);
                    if index >= page_count {
                        return;
                    }
                    let (w_pt, h_pt) = (sizes[index].width_pt, sizes[index].height_pt);
                    let job = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let t = Instant::now();
                        let rendered = render_page(&input_buf, index, w_pt, h_pt, RENDER_DPI)?;
                        let render_ms = t.elapsed().as_millis() as u64;
                        // Deskew / sideways / auto-crop before
                        // vision; corrected size travels with page.
                        let (image, geometry) = correct_geometry_with(&rendered, preset.auto_crop());
                        let width_pt = image.width() as f32 * 72.0 / RENDER_DPI;
                        let height_pt = image.height() as f32 * 72.0 / RENDER_DPI;
                        let t = Instant::now();
                        let png = encode_png(&image)?;
                        let png_encode_ms = t.elapsed().as_millis() as u64;
                        let source_mask = ink_mask(&image);
                        Ok::<_, String>(RenderedPage {
                            index,
                            width_pt,
                            height_pt,
                            image,
                            png,
                            source_mask,
                            timings: PageTimings {
                                render_ms,
                                png_encode_ms,
                                ..Default::default()
                            },
                            enqueued_at: Instant::now(),
                            geometry,
                        })
                    }));
                    match job {
                        Ok(Ok(page)) => {
                            crate::progress::rendered();
                            let depth = vision_depth.fetch_add(1, Ordering::SeqCst) + 1;
                            vision_max.fetch_max(depth, Ordering::SeqCst);
                            if vision_tx.send(page).is_err() {
                                vision_depth.fetch_sub(1, Ordering::SeqCst);
                                return;
                            }
                        }
                        Ok(Err(e)) => {
                            record_error(&error_slot, &abort, e);
                            return;
                        }
                        Err(_) => {
                            record_error(
                                &error_slot,
                                &abort,
                                format!("render worker panicked on page {}", index + 1),
                            );
                            return;
                        }
                    }
                }
            }));
        }
        drop(vision_tx);

        // ---- GPU vision queue (single worker) --------------------
        let vision_handle = {
            let abort = abort.clone();
            let error_slot = error_slot.clone();
            let vision_depth = vision_depth.clone();
            let cleanup_depth = cleanup_depth.clone();
            let cleanup_max = cleanup_max.clone();
            let url = ollama_url.to_string();
            let model = model.to_string();
            let checkpoint = checkpoint.clone();
            let resumed = resumed.clone();
            scope.spawn(move || {
                let client = match VisionClient::new(&url, &model) {
                    Ok(c) => c,
                    Err(e) => {
                        record_error(&error_slot, &abort, e);
                        // Drain so render workers never block forever.
                        while vision_rx.recv().is_ok() {
                            vision_depth.fetch_sub(1, Ordering::SeqCst);
                        }
                        return;
                    }
                };
                while let Ok(mut page) = vision_rx.recv() {
                    vision_depth.fetch_sub(1, Ordering::SeqCst);
                    if abort.load(Ordering::SeqCst) || crate::progress::cancelled() {
                        continue; // drain
                    }
                    crate::progress::vision_start(page.index + 1);
                    page.timings.vision_queue_wait_ms =
                        page.enqueued_at.elapsed().as_millis() as u64;
                    let t = Instant::now();
                    let cached = checkpoint.as_ref().and_then(|dir| {
                        checkpoint_load(dir, page.index, page.width_pt, page.height_pt)
                    });
                    let from_checkpoint = cached.is_some();
                    let layout = match cached {
                        Some(mut layout) => {
                            layout.warnings.push(
                                "resumed from checkpoint (page completed in an                                  earlier run; vision not re-run)".to_string());
                            resumed.fetch_add(1, Ordering::SeqCst);
                            Ok(Ok(layout))
                        }
                        None => std::panic::catch_unwind(
                            std::panic::AssertUnwindSafe(|| {
                                match crate::staged::try_layout(
                                    &page.image,
                                    page.width_pt,
                                    page.height_pt,
                                    crate::progress::quick_tier(),
                                ) {
                                    Ok(layout) => Ok(layout),
                                    Err(e) => {
                                        crate::progress::log_line(format!(
                                            "staged front-end unavailable on page {}: {e}; whole-page vision fallback",
                                            page.index + 1
                                        ));
                                        client.layout_for_page_with_context(
                                            (page.index + 1) as u32,
                                            page_count,
                                            page.width_pt,
                                            page.height_pt,
                                            &page.png,
                                            None,
                                            preset,
                                        )
                                    }
                                }
                            })),
                    };
                    page.timings.vision_ms = t.elapsed().as_millis() as u64;
                    // PNG bytes are dead weight from here on.
                    page.png = Vec::new();
                    let layout = match layout {
                        Ok(Ok(layout)) => Ok(Ok(client.recover_page(
                            (page.index + 1) as u32, layout, &page.image,
                            page.width_pt, page.height_pt))),
                        other => other,
                    };
                    match layout {
                        Ok(Ok(mut layout)) => {
                            if from_checkpoint {
                                crate::progress::vision_done_resumed();
                            } else {
                                crate::progress::vision_done();
                                // Salvaged pages are never
                                // checkpointed: a re-run must
                                // retry vision on them while
                                // resuming every good page.
                                let salvaged = layout.warnings.iter()
                                    .any(|w| w.contains("SALVAGED page"));
                                if let Some(dir) = &checkpoint {
                                    if !salvaged {
                                    if let Err(e) = checkpoint_save(
                                        dir, page.index, page.width_pt,
                                        page.height_pt, &layout) {
                                        layout.warnings.push(format!(
                                            "checkpoint save failed: {e}"));
                                    }
                                    }
                                }
                            }
                            let depth = cleanup_depth.fetch_add(1, Ordering::SeqCst) + 1;
                            cleanup_max.fetch_max(depth, Ordering::SeqCst);
                            if cleanup_tx
                                .send(VisionPage {
                                    rendered: page,
                                    layout,
                                })
                                .is_err()
                            {
                                cleanup_depth.fetch_sub(1, Ordering::SeqCst);
                                return;
                            }
                        }
                        Ok(Err(e)) => record_error(&error_slot, &abort, e),
                        Err(_) => record_error(
                            &error_slot,
                            &abort,
                            format!("vision worker panicked on page {}", page.index + 1),
                        ),
                    }
                }
            })
        };

        // ---- CPU cleanup pool ------------------------------------
        let cleanup_rx = Arc::new(Mutex::new(cleanup_rx));
        let mut cleanup_handles = Vec::new();
        for _ in 0..workers {
            let cleanup_rx = cleanup_rx.clone();
            let done_tx = done_tx.clone();
            let abort = abort.clone();
            let error_slot = error_slot.clone();
            let cleanup_depth = cleanup_depth.clone();
            cleanup_handles.push(scope.spawn(move || loop {
                let job = {
                    let lock_t = Instant::now();
                    let rx = cleanup_rx.lock().unwrap_or_else(|e| e.into_inner());
                    let waited = lock_t.elapsed().as_millis();
                    if waited > 1000 {
                        crate::progress::log_line(format!(
                            "lock wait: cleanup_rx {waited}ms"));
                    }
                    rx.recv()
                };
                let Ok(mut vision_page) = job else { return };
                cleanup_depth.fetch_sub(1, Ordering::SeqCst);
                if abort.load(Ordering::SeqCst) || crate::progress::cancelled() {
                    continue; // drain
                }
                let page = &mut vision_page.rendered;
                let t = Instant::now();
                let layout_ref = &mut vision_page.layout;
                let image_ref = &page.image;
                let (pw_pt, ph_pt) = (page.width_pt, page.height_pt);
                let crops = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut repairs = repair_layout_page(layout_ref, ph_pt);
                    repairs.extend(crate::repair::snap_layout_to_ink(
                        layout_ref, image_ref, pw_pt, ph_pt));
                    repairs.extend(repair_layout_page(layout_ref, ph_pt));
                    let crops = prepare_crops_with(image_ref, layout_ref, preset.grey_wash_min_fraction());
                    (crops, repairs)
                }));
                page.timings.cleanup_ms = t.elapsed().as_millis() as u64;
                match crops {
                    Ok((crops, repairs)) => {
                        let prepared = PreparedPage {
                            index: page.index,
                            width_pt: page.width_pt,
                            height_pt: page.height_pt,
                            layout: std::mem::take(&mut vision_page.layout),
                            crops,
                            source_mask: page.source_mask.clone(),
                            timings: page.timings.clone(),
                            geometry_notes: page.geometry.notes.clone(),
                            repair_notes: repairs,
                        };
                        crate::progress::cleanup_done();
                        if done_tx.send(prepared).is_err() {
                            return;
                        }
                    }
                    Err(_) => record_error(
                        &error_slot,
                        &abort,
                        format!("cleanup worker panicked on page {}", page.index + 1),
                    ),
                }
            }));
        }
        drop(done_tx);

        // ---- Collector (this thread) -----------------------------
        let mut collected: Vec<PreparedPage> = Vec::with_capacity(page_count);
        while let Ok(page) = done_rx.recv() {
            collected.push(page);
        }
        for h in render_handles {
            let _ = h.join();
        }
        let _ = vision_handle.join();
        for h in cleanup_handles {
            let _ = h.join();
        }
        collected
    });

    let mut stats = PipelineStats {
        cpu_workers_render: workers,
        cpu_workers_cleanup: workers,
        vision_queue_capacity: VISION_QUEUE_CAPACITY,
        cleanup_queue_capacity: CLEANUP_QUEUE_CAPACITY,
        vision_queue_max_depth: vision_max.load(Ordering::SeqCst),
        cleanup_queue_max_depth: cleanup_max.load(Ordering::SeqCst),
        wall_ms: wall.elapsed().as_millis() as u64,
        resumed_pages: resumed.load(Ordering::SeqCst),
        ..Default::default()
    };
    gpu.finish(&mut stats);
    if let (Some(a), Some(b)) = (cpu_start, process_cpu_ms()) {
        stats.process_cpu_ms = Some(b.saturating_sub(a));
    }

    if let Some(err) = error_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return Err(err);
    }
    let mut pages = pages_result;
    if pages.len() != page_count {
        return Err(format!(
            "pipeline produced {} of {} pages without an error — internal fault, \
             conversion stopped rather than writing a partial document",
            pages.len(),
            page_count
        ));
    }
    pages.sort_by_key(|p| p.index);
    for p in &pages {
        stats.render_total_ms += p.timings.render_ms;
        stats.png_encode_total_ms += p.timings.png_encode_ms;
        stats.vision_total_ms += p.timings.vision_ms;
        stats.vision_queue_wait_total_ms += p.timings.vision_queue_wait_ms;
        stats.cleanup_total_ms += p.timings.cleanup_ms;
    }
    stats.parallel_pdfium = parallel_render_available();
    // Geometry/repair counts are in per-page notes.
    for p in &pages {
        if p.geometry_notes.iter().any(|n| n.contains("deskewed")) {
            stats.deskewed_pages += 1;
        }
        if p.geometry_notes.iter().any(|n| n.contains("auto-cropped")) {
            stats.autocropped_pages += 1;
        }
        if p.geometry_notes.iter().any(|n| n.contains("sideways")) {
            stats.sideways_pages += 1;
        }
        stats.layout_repairs += p.repair_notes.len();
    }
    let cpu_busy = stats.render_total_ms + stats.png_encode_total_ms + stats.cleanup_total_ms;
    let denom = (stats.wall_ms.max(1) * (workers as u64 * 2)) as f32;
    stats.cpu_pool_utilization = (cpu_busy as f32 / denom).clamp(0.0, 1.0);
    Ok(PipelineOutput { pages, stats })
}

/// Verify-stage CPU pool: render each output page and compare ink.
/// Returns per-page output masks in page order.
pub fn render_output_masks(
    output: &Path,
    pages: &[PreparedPage],
) -> Result<Vec<(InkMask, u64)>, String> {
    let workers = cpu_workers();
    let next = Arc::new(AtomicUsize::new(0));
    let results: Arc<Mutex<Vec<Option<(InkMask, u64)>>>> =
        Arc::new(Mutex::new((0..pages.len()).map(|_| None).collect()));
    let error_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let abort = Arc::new(AtomicBool::new(false));
    let output_buf = output.to_path_buf();

    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..workers.min(pages.len().max(1)) {
            let next = next.clone();
            let results = results.clone();
            let error_slot = error_slot.clone();
            let abort = abort.clone();
            let output_buf = output_buf.clone();
            handles.push(scope.spawn(move || loop {
                if abort.load(Ordering::SeqCst) || crate::progress::cancelled() {
                    return;
                }
                let index = next.fetch_add(1, Ordering::SeqCst);
                if index >= pages.len() {
                    return;
                }
                let t = Instant::now();
                let job = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let img = render_page(
                        &output_buf,
                        index,
                        pages[index].width_pt,
                        pages[index].height_pt,
                        RENDER_DPI,
                    )?;
                    Ok::<_, String>(ink_mask(&img))
                }));
                match job {
                    Ok(Ok(mask)) => {
                        let ms = t.elapsed().as_millis() as u64;
                        results.lock().unwrap_or_else(|e| e.into_inner())[index] =
                            Some((mask, ms));
                    }
                    Ok(Err(e)) => {
                        record_error(
                            &error_slot,
                            &abort,
                            format!("verification render failed: {e}"),
                        );
                        return;
                    }
                    Err(_) => {
                        record_error(
                            &error_slot,
                            &abort,
                            format!("verification worker panicked on page {}", index + 1),
                        );
                        return;
                    }
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
    });

    if let Some(err) = error_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return Err(err);
    }
    let mut out = Vec::with_capacity(pages.len());
    for (i, slot) in results
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter_mut()
        .enumerate()
    {
        match slot.take() {
            Some(v) => out.push(v),
            None => {
                return Err(format!(
                    "verification produced no result for page {}",
                    i + 1
                ))
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_backend_parsers() {
        assert_eq!(parse_nvidia_smi("37, 1234\n"), Some((37.0, Some(1234))));
        assert_eq!(parse_nvidia_smi(""), None);
        let ioreg = "\"PerformanceStatistics\" = {\"Device Utilization %\"=42,\"Renderer Utilization %\"=40}";
        assert_eq!(parse_ioreg_utilization(ioreg), Some(42.0));
        assert_eq!(parse_ioreg_utilization("nothing here"), None);
        // typeperf PDH: busiest engine type, instances summed.
        let tp = "\"(PDH-CSV 4.0) (UTC)(0)\",\"\\\\PC\\GPU Engine(pid_1_luid_0_phys_0_eng_0_engtype_3D)\\Utilization Percentage\",\"\\\\PC\\GPU Engine(pid_2_luid_0_phys_0_eng_0_engtype_3D)\\Utilization Percentage\",\"\\\\PC\\GPU Engine(pid_1_luid_0_phys_0_eng_1_engtype_Copy)\\Utilization Percentage\"\n\"12/23/2026 18:00:00.000\",\"30.5\",\"12.5\",\"7.0\"";
        assert_eq!(parse_typeperf_gpu(tp), Some(43.0));
        assert_eq!(parse_typeperf_gpu("nothing"), None);
    }

    #[test]
    fn checkpoint_roundtrip_and_manifest_reset() {
        let dir = std::env::temp_dir()
            .join(format!("papertrail-ckpt-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let prepared = prepare_checkpoint(&dir, "manifest-a").unwrap();
        let layout = PageLayout::default();
        checkpoint_save(&prepared, 3, 612.0, 792.0, &layout).unwrap();
        assert!(checkpoint_load(&prepared, 3, 612.0, 792.0).is_some());
        assert!(checkpoint_load(&prepared, 3, 100.0, 100.0).is_none());
        assert!(checkpoint_load(&prepared, 4, 612.0, 792.0).is_none());
        // Same manifest keeps pages; a different one resets them.
        assert!(prepare_checkpoint(&dir, "manifest-a").is_some());
        assert!(checkpoint_load(&dir, 3, 612.0, 792.0).is_some());
        assert!(prepare_checkpoint(&dir, "manifest-b").is_some());
        assert!(checkpoint_load(&dir, 3, 612.0, 792.0).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gpu_probe_never_panics_without_gpu() {
        // Whatever this machine has, probing/sampling is safe and
        // a sample, when present, is a sane percentage.
        if let Some(backend) = GpuBackend::probe() {
            if let Some((util, _)) = backend.sample() {
                assert!((0.0..=100.0).contains(&util), "util {util}");
            }
        }
    }
}
