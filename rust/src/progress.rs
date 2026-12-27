//! Conversion progress: global snapshot polled by UI via pt_progress.
//! Weighted per page: render .10, vision .70, cleanup .15,
//! rebuild/verify .05 (document stage). ETA from measured
//! per-page vision durations (rolling mean of the last few
//! pages — vision is the bottleneck). No ETA is shown before
//! the first page completes: a rate guessed from the render
//! burst was wildly optimistic (26 s shown at 10% / 45 s in).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

#[derive(Clone)]
struct State {
    active: bool,
    stage: String,
    page: usize, // 1-based current (vision) page, 0 none
    total: usize,
    rendered: usize,
    vision_done: usize,
    cleanup_done: usize,
    doc_frac: f64, // rebuild/verify 0..1 of final 5%
    started: Option<Instant>,
    vision_started: Option<Instant>,
    vision_durations_ms: Vec<u64>, // recent completed pages
    error: Option<String>,
    stage_since: Option<Instant>,
    last_change: Option<Instant>,
    detail: String,
    heartbeat: Vec<String>,
    // Self-test suite progress (Quick/Deep learn): categories
    // done/total, current category, measured durations for
    // ETA. Survives per-category conversion start() resets.
    st_total: usize,
    st_done: usize,
    st_current: String,
    st_started: Option<Instant>,
    st_category_started: Option<Instant>,
    st_durations_ms: Vec<u64>,
}
impl Default for State {
    fn default() -> Self {
        Self { active:false, stage:"idle".into(), page:0, total:0, rendered:0,
            vision_done:0, cleanup_done:0, doc_frac:0.0, started:None,
            vision_started:None, vision_durations_ms:Vec::new(), error:None, stage_since:None, last_change:None, detail:String::new(), heartbeat:Vec::new(), st_total:0, st_done:0, st_current:String::new(), st_started:None, st_category_started:None, st_durations_ms:Vec::new() }
    }
}
static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(State::default))
}
fn units(s: &State) -> f64 {
    if s.total == 0 { return 0.0; }
    (s.rendered as f64 * 0.10 + s.vision_done as f64 * 0.70
        + s.cleanup_done as f64 * 0.15) / s.total as f64
        + s.doc_frac * 0.05
}
fn tick(s: &mut State) { s.last_change = Some(Instant::now()); }
pub static CANCEL: AtomicBool = AtomicBool::new(false);
pub fn request_cancel() { CANCEL.store(true, Ordering::SeqCst);
    with(|s| { s.detail = "cancel requested".into(); tick(s); }); }
pub fn cancelled() -> bool { CANCEL.load(Ordering::SeqCst) }
pub fn clear_cancel() { CANCEL.store(false, Ordering::SeqCst); }

/// Recovery time budget per page, tier-aware (Shawn:
/// "long runs should be reserved for deep learn"). Quick
/// learn strict, Deep learn thorough, real conversions in
/// between. Set by the self-test runner; reset after.
pub const RECOVERY_BUDGET_DEFAULT_SECS: u64 = 90;
static RECOVERY_BUDGET_SECS: AtomicU64 =
    AtomicU64::new(RECOVERY_BUDGET_DEFAULT_SECS);
pub fn set_recovery_budget_secs(secs: u64) {
    RECOVERY_BUDGET_SECS.store(secs, Ordering::SeqCst);
}
pub fn recovery_budget_secs() -> u64 {
    RECOVERY_BUDGET_SECS.load(Ordering::SeqCst)
}
/// Quick learn recovery budget per page. Seed 58138 took
/// 461s at 45s: whole-page vision + recovery + auto-retry
/// (a second vision + recovery) per category. Quick is a
/// smoke test: 20s recovery, fewer regions, no auto-retry
/// on pages recovery already worked. Deep stays unlimited.
pub const RECOVERY_BUDGET_QUICK_SECS: u64 = 20;
pub fn quick_tier() -> bool {
    let b = recovery_budget_secs();
    b > 0 && b <= RECOVERY_BUDGET_QUICK_SECS
}
static SELFTEST_MODEL: Mutex<String> = Mutex::new(String::new());
pub fn set_selftest_model(m: &str) {
    *SELFTEST_MODEL.lock().unwrap_or_else(|e| e.into_inner()) = m.into();
}
pub fn selftest_model() -> String {
    SELFTEST_MODEL.lock().unwrap_or_else(|e| e.into_inner()).clone()
}
/// Stage entry/exit + heartbeat lines, drained into the report log.
pub fn log_line(line: String) { with(|s| {
    s.heartbeat.push(format!("[{:?}] {line}", std::thread::current().id()));
    if s.heartbeat.len() > 4000 { s.heartbeat.drain(..1000); } }); }
pub fn drain_heartbeat() -> Vec<String> { with(|s| std::mem::take(&mut s.heartbeat)) }
/// Non-draining tail of the core log, for crash reports.
pub fn heartbeat_tail(n: usize) -> Vec<String> {
    with(|s| s.heartbeat[s.heartbeat.len().saturating_sub(n)..].to_vec())
}
/// Pipeline state as counts only (no detail text, no live
/// sampling), safe to read from the panic hook.
pub fn state_counts() -> String {
    with(|s| format!(
        "active={} stage={} page={}/{} rendered={} vision_done={} \
         cleanup_done={} selftest={}/{} current={}",
        s.active, s.stage, s.page, s.total, s.rendered,
        s.vision_done, s.cleanup_done, s.st_done, s.st_total,
        s.st_current))
}
pub fn detail(d: &str) { with(|s| { s.detail = d.into(); tick(s); }); }

pub fn start(total: usize) {
    clear_cancel();
    with(|s| {
        // Keep self-test suite progress across the per-category
        // conversion resets (stats/ETA during Quick/Deep learn).
        let (st_total, st_done, st_current, st_started,
             st_category_started, st_durations_ms) = (
            s.st_total, s.st_done, std::mem::take(&mut s.st_current),
            s.st_started, s.st_category_started,
            std::mem::take(&mut s.st_durations_ms));
        *s = State { active:true, stage:"rendering".into(), total,
            started:Some(Instant::now()), stage_since:Some(Instant::now()),
            st_total, st_done, st_current, st_started,
            st_category_started, st_durations_ms,
            ..Default::default() };
        tick(s);
    });
    log_line(format!("stage enter: rendering ({total} pages)"));
}
pub fn rendered() { with(|s| { s.rendered += 1; tick(s); }); }
pub fn vision_start(page: usize) {
    with(|s| { s.page = page; s.stage = "vision".into();
        s.stage_since = Some(Instant::now());
        s.vision_started = Some(Instant::now()); tick(s); });
    log_line(format!("stage enter: vision page {page}"));
}
pub fn vision_done() {
    with(|s| {
        s.vision_done += 1;
        if let Some(t) = s.vision_started.take() {
            s.vision_durations_ms.push(t.elapsed().as_millis() as u64);
            if s.vision_durations_ms.len() > 5 {
                s.vision_durations_ms.remove(0);
            }
        }
    });
}
/// Page restored from checkpoint: counts as done but contributes
/// no duration sample (it cost no vision time this run).
pub fn vision_done_resumed() { with(|s| { s.vision_done += 1; }); }
pub fn stage(stage: &str) { with(|s| { s.stage = stage.into();
    s.stage_since = Some(Instant::now()); tick(s); });
    log_line(format!("stage enter: {stage}")); }

/// ETA from measured vision page durations. `remaining` counts
/// the in-flight page; `current_elapsed_ms` is how long it has
/// already run. None until at least one page has completed.
fn eta_from_durations(durations: &[u64], remaining: usize,
    current_elapsed_ms: u64, tail_ms: u64) -> Option<u64> {
    if durations.is_empty() || remaining == 0 { return None; }
    let per_page = durations.iter().sum::<u64>() as f64 / durations.len() as f64;
    let vision_eta = per_page * remaining as f64 - current_elapsed_ms as f64;
    // Never claim the in-flight page plus the rest finish sooner
    // than the remaining whole pages after this one.
    let floor = per_page * (remaining - 1) as f64 + 2000.0;
    Some((vision_eta.max(floor) as u64) + tail_ms)
}
pub fn cleanup_done() {
    with(|s| { s.cleanup_done += 1; s.stage = "cleanup".into(); tick(s); });
}
pub fn doc_stage(stage: &str, frac: f64) {
    with(|s| { s.stage = stage.into(); s.doc_frac = frac.clamp(0.0,1.0);
        s.stage_since = Some(Instant::now()); tick(s); });
    log_line(format!("stage enter: {stage}"));
}
pub fn selftest_start(total: usize) {
    with(|s| { s.st_total = total; s.st_done = 0;
        s.st_current = String::new();
        s.st_started = Some(Instant::now());
        s.st_category_started = None;
        s.st_durations_ms.clear(); tick(s); });
}
pub fn selftest_category(name: &str) {
    with(|s| { s.st_current = name.into();
        s.st_category_started = Some(Instant::now()); tick(s); });
}
pub fn selftest_category_done() {
    with(|s| { s.st_done += 1;
        if let Some(t) = s.st_category_started.take() {
            s.st_durations_ms.push(t.elapsed().as_millis() as u64);
        }
        tick(s); });
}
/// Suite ETA from measured per-category pace: mean duration
/// times categories remaining (including the one running),
/// minus time already spent in it. None before the first
/// category finishes — no guessed rate.
fn selftest_eta_ms(durations: &[u64], total: usize, done: usize,
                   current_elapsed_ms: u64) -> Option<u64> {
    if durations.is_empty() || done >= total { return None; }
    let mean = durations.iter().sum::<u64>() as f64
        / durations.len() as f64;
    let remaining = (total - done) as f64;
    Some((mean * remaining - current_elapsed_ms as f64)
        .max(mean * (remaining - 1.0) + 1000.0) as u64)
}
pub fn finish(error: Option<String>) {
    with(|s| { s.active = false;
        s.stage = if error.is_some() { "failed".into() } else { "done".into() };
        if error.is_none() { s.doc_frac = 1.0; s.cleanup_done = s.total;
            s.vision_done = s.total; s.rendered = s.total; }
        s.error = error; tick(s); });
}

// ---------------------------------------------------------- live stats
//
// Live system CPU %, RAM used/total, GPU % and VRAM used/total,
// sampled at most once a second for the UI progress panel.
// Windows via kernel32 (GetSystemTimes / GlobalMemoryStatusEx),
// Linux via /proc, macOS RAM via sysctl (CPU not measured).
// Anything unavailable is null, never guessed.

#[derive(Clone, Copy, Default)]
struct LiveStats {
    cpu_pct: Option<f32>,
    ram_used_mib: Option<u64>,
    ram_total_mib: Option<u64>,
    gpu_pct: Option<f32>,
    gpu_mem_used_mib: Option<u64>,
    gpu_mem_total_mib: Option<u64>,
}

fn live_stats() -> LiveStats {
    use std::sync::Mutex as M;
    static CACHE: M<Option<(Instant, LiveStats, Option<(u64, u64)>)>> = M::new(None);
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, stats, _)) = *guard {
        if at.elapsed() < std::time::Duration::from_millis(900) {
            return stats;
        }
    }
    let prev_cpu = guard.as_ref().and_then(|(_, _, c)| *c);
    let (cpu_pct, cpu_sample) = sample_cpu(prev_cpu);
    let (ram_used_mib, ram_total_mib) = sample_ram();
    let gpu = crate::pipeline::sample_live_gpu();
    let stats = LiveStats {
        cpu_pct, ram_used_mib, ram_total_mib,
        gpu_pct: gpu.map(|g| g.0),
        gpu_mem_used_mib: gpu.and_then(|g| g.1),
        gpu_mem_total_mib: gpu.and_then(|g| g.2),
    };
    *guard = Some((Instant::now(), stats, cpu_sample));
    stats
}

/// (busy, total) cumulative CPU jiffies/100ns units.
fn cpu_times() -> Option<(u64, u64)> {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default, Clone, Copy)]
        struct FileTime { lo: u32, hi: u32 }
        extern "system" {
            fn GetSystemTimes(idle: *mut FileTime, kernel: *mut FileTime,
                              user: *mut FileTime) -> i32;
        }
        let (mut idle, mut kernel, mut user) =
            (FileTime::default(), FileTime::default(), FileTime::default());
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) };
        if ok == 0 { return None; }
        let v = |t: FileTime| ((t.hi as u64) << 32) | t.lo as u64;
        // Kernel time includes idle.
        let total = v(kernel) + v(user);
        Some((total.saturating_sub(v(idle)), total))
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/stat").ok()?;
        let line = text.lines().next()?;
        let nums: Vec<u64> = line.split_whitespace().skip(1)
            .filter_map(|n| n.parse().ok()).collect();
        if nums.len() < 5 { return None; }
        let idle = nums[3] + nums[4];
        let total: u64 = nums.iter().sum();
        Some((total.saturating_sub(idle), total))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    { None }
}

fn sample_cpu(prev: Option<(u64, u64)>) -> (Option<f32>, Option<(u64, u64)>) {
    let now = cpu_times();
    let pct = match (prev, now) {
        (Some((pb, pt)), Some((nb, nt))) if nt > pt => {
            Some(((nb - pb) as f32 / (nt - pt) as f32 * 100.0).clamp(0.0, 100.0))
        }
        _ => None,
    };
    (pct, now)
}

fn sample_ram() -> (Option<u64>, Option<u64>) {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct MemStatus {
            length: u32, load: u32,
            total_phys: u64, avail_phys: u64,
            total_page: u64, avail_page: u64,
            total_virt: u64, avail_virt: u64, avail_ext: u64,
        }
        extern "system" { fn GlobalMemoryStatusEx(s: *mut MemStatus) -> i32; }
        let mut st = MemStatus { length: std::mem::size_of::<MemStatus>() as u32,
                                 ..Default::default() };
        if unsafe { GlobalMemoryStatusEx(&mut st) } == 0 {
            return (None, None);
        }
        let mib = |b: u64| b / (1024 * 1024);
        (Some(mib(st.total_phys.saturating_sub(st.avail_phys))),
         Some(mib(st.total_phys)))
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
            return (None, None);
        };
        let get = |key: &str| text.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|n| n.parse::<u64>().ok())
            .map(|kb| kb / 1024);
        match (get("MemTotal:"), get("MemAvailable:")) {
            (Some(total), Some(avail)) => (Some(total - avail), Some(total)),
            _ => (None, None),
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    { (None, None) }
}

pub fn snapshot_json() -> String {
    // Live stats (NVML/nvidia-smi) sampled OUTSIDE the state lock:
    // a slow driver call must never block progress updates.
    let live = live_stats();
    with(|s| {
        let frac = units(s).clamp(0.0, 1.0);
        let elapsed_ms = s.started.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0);
        let remaining = s.total.saturating_sub(s.vision_done);
        let current_elapsed = s.vision_started
            .map(|t| t.elapsed().as_millis() as u64).unwrap_or(0);
        // Cleanup lag + rebuild/verify tail allowance.
        let tail_ms = (s.vision_done.saturating_sub(s.cleanup_done) as u64) * 1000
            + if s.doc_frac > 0.0 { 0 } else { 3000 + s.total as u64 * 250 };
        let stage_ms = s.stage_since.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0);
        let since_change_ms = s.last_change.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0);
        // Stall: no progress change far beyond the stage's norm.
        let stall_limit_ms = match s.stage.as_str() {
            "vision" | "recovering vision model" => 240_000,
            "rebuild" | "carryover" | "text-layer" | "verify" => 90_000,
            _ => 180_000,
        };
        let stalled = s.active && since_change_ms > stall_limit_ms;
        let eta_ms: Option<u64> = if !s.active || frac >= 1.0 { Some(0) }
            else if stalled { None }
            else if remaining == 0 { Some(tail_ms.max(1000)) }
            else { eta_from_durations(&s.vision_durations_ms, remaining,
                current_elapsed, tail_ms) };
        let pages_per_min = if s.vision_durations_ms.is_empty() { 0.0 } else {
            let per_page = s.vision_durations_ms.iter().sum::<u64>() as f64
                / s.vision_durations_ms.len() as f64;
            if per_page > 0.0 { 60000.0 / per_page } else { 0.0 }
        };
        serde_json::json!({
            "live_cpu_pct": live.cpu_pct,
            "live_ram_used_mib": live.ram_used_mib,
            "live_ram_total_mib": live.ram_total_mib,
            "live_gpu_pct": live.gpu_pct,
            "live_gpu_mem_used_mib": live.gpu_mem_used_mib,
            "live_gpu_mem_total_mib": live.gpu_mem_total_mib,
            "active": s.active, "stage": s.stage, "page": s.page,
            "total": s.total, "rendered": s.rendered,
            "vision_done": s.vision_done, "pages_done": s.cleanup_done,
            "fraction": frac, "elapsed_ms": elapsed_ms,
            "eta_ms": eta_ms, "pages_per_min": pages_per_min,
            "error": s.error, "detail": s.detail,
            "stage_ms": stage_ms, "since_change_ms": since_change_ms,
            "stalled": stalled, "cancel_requested": cancelled(),
            "selftest_total": s.st_total,
            "selftest_done": s.st_done,
            "selftest_current": s.st_current,
            "selftest_elapsed_ms": s.st_started
                .map(|t| t.elapsed().as_millis() as u64),
            "selftest_eta_ms": selftest_eta_ms(
                &s.st_durations_ms, s.st_total, s.st_done,
                s.st_category_started
                    .map(|t| t.elapsed().as_millis() as u64)
                    .unwrap_or(0)),
        }).to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn progress_weights_and_eta() {
        start(10);
        for _ in 0..10 { rendered(); }
        vision_start(1);
        for _ in 0..5 { vision_done(); cleanup_done(); }
        let v: serde_json::Value = serde_json::from_str(&snapshot_json()).unwrap();
        assert_eq!(v["total"], 10);
        assert_eq!(v["pages_done"], 5);
        let f = v["fraction"].as_f64().unwrap();
        assert!(f > 0.5 && f < 0.56, "{f}");
        // ETA: 16 pages, 1 done at ~35 s, 15 remaining must be
        // minutes, not the old render-burst 26 s.
        let eta = eta_from_durations(&[35_000], 15, 5_000, 7_000).unwrap();
        assert!(eta > 7 * 60_000 && eta < 10 * 60_000, "{eta}");
        assert_eq!(eta_from_durations(&[], 15, 0, 0), None);
        // Self-test ETA from measured category pace.
        assert_eq!(selftest_eta_ms(&[], 6, 0, 0), None);
        let eta = selftest_eta_ms(&[60_000, 90_000], 6, 2, 10_000)
            .unwrap();
        assert!(eta > 240_000 && eta < 320_000, "{eta}");
        finish(None);
        let v: serde_json::Value = serde_json::from_str(&snapshot_json()).unwrap();
        assert_eq!(v["fraction"], 1.0);
        assert_eq!(v["stage"], "done");
    }
}
