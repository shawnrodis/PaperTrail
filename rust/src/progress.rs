//! Conversion progress: global snapshot polled by UI via pt_progress.
//! Weighted per page: render .10, vision .70, cleanup .15,
//! rebuild/verify .05 (document stage). ETA from rolling rate of
//! weighted units (exponentially smoothed), fallback elapsed/frac.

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
    last_units: f64,
    last_at: Option<Instant>,
    rate_per_sec: f64, // weighted units/sec, smoothed
    error: Option<String>,
}
impl Default for State {
    fn default() -> Self {
        Self { active:false, stage:"idle".into(), page:0, total:0, rendered:0,
            vision_done:0, cleanup_done:0, doc_frac:0.0, started:None,
            last_units:0.0, last_at:None, rate_per_sec:0.0, error:None }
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
fn tick(s: &mut State) {
    let now = Instant::now();
    let u = units(s);
    if let Some(last) = s.last_at {
        let dt = now.duration_since(last).as_secs_f64();
        if dt >= 0.5 && u > s.last_units {
            let inst = (u - s.last_units) / dt;
            s.rate_per_sec = if s.rate_per_sec <= 0.0 { inst }
                else { s.rate_per_sec * 0.6 + inst * 0.4 };
            s.last_units = u; s.last_at = Some(now);
        }
    } else { s.last_units = u; s.last_at = Some(now); }
}

pub fn start(total: usize) {
    with(|s| { *s = State { active:true, stage:"rendering".into(), total,
        started:Some(Instant::now()), ..Default::default() }; tick(s); });
}
pub fn rendered() { with(|s| { s.rendered += 1; tick(s); }); }
pub fn vision_start(page: usize) {
    with(|s| { s.page = page; s.stage = "vision".into(); tick(s); });
}
pub fn vision_done() { with(|s| { s.vision_done += 1; tick(s); }); }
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
        // Rolling rate; before it stabilises use elapsed/frac.
        let eta_ms: Option<u64> = if !s.active || frac >= 1.0 { Some(0) }
            else if s.rate_per_sec > 0.0 {
                Some(((1.0 - frac) / s.rate_per_sec * 1000.0) as u64)
            } else if frac > 0.02 {
                Some((elapsed_ms as f64 * (1.0 - frac) / frac) as u64)
            } else { None };
        // Pages/min from vision completions (the bottleneck).
        let pages_per_min = if elapsed_ms > 3000 && s.vision_done > 0 {
            s.vision_done as f64 / (elapsed_ms as f64 / 60000.0)
        } else { 0.0 };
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
        finish(None);
        let v: serde_json::Value = serde_json::from_str(&snapshot_json()).unwrap();
        assert_eq!(v["fraction"], 1.0);
        assert_eq!(v["stage"], "done");
    }
}
