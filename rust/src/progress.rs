//! Conversion progress: global snapshot polled by UI via pt_progress.
//! Weighted per page: render .10, vision .70, cleanup .15,
//! rebuild/verify .05 (document stage). ETA from measured
//! per-page vision durations (rolling mean of the last few
//! pages — vision is the bottleneck). No ETA is shown before
//! the first page completes: a rate guessed from the render
//! burst was wildly optimistic (26 s shown at 10% / 45 s in).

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
}
impl Default for State {
    fn default() -> Self {
        Self { active:false, stage:"idle".into(), page:0, total:0, rendered:0,
            vision_done:0, cleanup_done:0, doc_frac:0.0, started:None,
            vision_started:None, vision_durations_ms:Vec::new(), error:None }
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
fn tick(_s: &mut State) {}

pub fn start(total: usize) {
    with(|s| { *s = State { active:true, stage:"rendering".into(), total,
        started:Some(Instant::now()), ..Default::default() }; tick(s); });
}
pub fn rendered() { with(|s| { s.rendered += 1; tick(s); }); }
pub fn vision_start(page: usize) {
    with(|s| { s.page = page; s.stage = "vision".into();
        s.vision_started = Some(Instant::now()); });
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
pub fn stage(stage: &str) { with(|s| { s.stage = stage.into(); }); }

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
    with(|s| { s.stage = stage.into(); s.doc_frac = frac.clamp(0.0,1.0); tick(s); });
}
pub fn finish(error: Option<String>) {
    with(|s| { s.active = false;
        s.stage = if error.is_some() { "failed".into() } else { "done".into() };
        if error.is_none() { s.doc_frac = 1.0; s.cleanup_done = s.total;
            s.vision_done = s.total; s.rendered = s.total; }
        s.error = error; tick(s); });
}

pub fn snapshot_json() -> String {
    with(|s| {
        tick(s);
        let frac = units(s).clamp(0.0, 1.0);
        let elapsed_ms = s.started.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0);
        let remaining = s.total.saturating_sub(s.vision_done);
        let current_elapsed = s.vision_started
            .map(|t| t.elapsed().as_millis() as u64).unwrap_or(0);
        // Cleanup lag + rebuild/verify tail allowance.
        let tail_ms = (s.vision_done.saturating_sub(s.cleanup_done) as u64) * 1000
            + if s.doc_frac > 0.0 { 0 } else { 3000 + s.total as u64 * 250 };
        let eta_ms: Option<u64> = if !s.active || frac >= 1.0 { Some(0) }
            else if remaining == 0 { Some(tail_ms) }
            else { eta_from_durations(&s.vision_durations_ms, remaining,
                current_elapsed, tail_ms) };
        let pages_per_min = if s.vision_durations_ms.is_empty() { 0.0 } else {
            let per_page = s.vision_durations_ms.iter().sum::<u64>() as f64
                / s.vision_durations_ms.len() as f64;
            if per_page > 0.0 { 60000.0 / per_page } else { 0.0 }
        };
        serde_json::json!({
            "active": s.active, "stage": s.stage, "page": s.page,
            "total": s.total, "rendered": s.rendered,
            "vision_done": s.vision_done, "pages_done": s.cleanup_done,
            "fraction": frac, "elapsed_ms": elapsed_ms,
            "eta_ms": eta_ms, "pages_per_min": pages_per_min,
            "error": s.error,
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
        finish(None);
        let v: serde_json::Value = serde_json::from_str(&snapshot_json()).unwrap();
        assert_eq!(v["fraction"], 1.0);
        assert_eq!(v["stage"], "done");
    }
}
