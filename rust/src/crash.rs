//! Crash logs for Rust core panics.
//!
//! A panic hook (installed on first core contact, context set
//! by the UI) writes one timestamped file per distinct panic
//! to the real Downloads folder the UI resolved (Windows
//! Known Folder, which may be redirected, e.g. D:\Downloads;
//! ~/Downloads on macOS): PaperTrail-crash-<timestamp>.log.
//! Existing files are never overwritten. Contents: app/core
//! version + build stamp, panic location/message, backtrace
//! when available, pipeline state counts, and the recent
//! core log tail. Counts/metrics only — paths are redacted
//! and no document text is included. Identical panics are
//! written once per process and at most MAX_FILES files are
//! written per process, so a panic loop cannot flood
//! Downloads. A log line names the file so a caught panic
//! still shows up in the conversion/diagnostics log.

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, Once};

const MAX_FILES: usize = 10;
const TAIL_LINES: usize = 200;

#[derive(Clone, Default)]
struct Context {
    downloads: Option<PathBuf>,
    diag_log: Option<PathBuf>,
    app_version: String,
}

static CONTEXT: Mutex<Option<Context>> = Mutex::new(None);
static HOOK: Once = Once::new();
static WRITTEN: AtomicUsize = AtomicUsize::new(0);
static SEEN: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn context() -> Context {
    CONTEXT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

/// UI-supplied context: resolved Downloads folder, the
/// diagnostics log path (its tail joins the self-test zip),
/// and the app version for crash headers.
pub fn set_context(downloads: Option<PathBuf>, diag_log: Option<PathBuf>,
                   app_version: &str) {
    {
        let mut g = CONTEXT.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = g.take().unwrap_or_default();
        if downloads.is_some() { c.downloads = downloads; }
        if diag_log.is_some() { c.diag_log = diag_log; }
        if !app_version.is_empty() { c.app_version = app_version.into(); }
        *g = Some(c);
    }
    install_hook();
}

pub fn diag_log_path() -> Option<PathBuf> { context().diag_log }

/// Redacted tail of the diagnostics log for the self-test
/// zip (startup/update/Ollama lines the core log lacks).
pub fn diag_log_tail(max_bytes: usize) -> Option<Vec<u8>> {
    let path = diag_log_path()?;
    let bytes = std::fs::read(path).ok()?;
    let start = bytes.len().saturating_sub(max_bytes);
    let text = String::from_utf8_lossy(&bytes[start..]);
    // Drop a partial first line when we cut mid-file.
    let text = if start > 0 {
        text.splitn(2, '\n').nth(1).unwrap_or("")
    } else {
        &text
    };
    if text.trim().is_empty() { return None; }
    Some(crate::selftest::redact_log(text).into_bytes())
}

fn fallback_downloads() -> Option<PathBuf> {
    // Only used if the UI never set context (it resolves the
    // real Known Folder); profile Downloads is the best guess.
    for var in ["USERPROFILE", "HOME"] {
        if let Ok(home) = std::env::var(var) {
            if !home.is_empty() {
                return Some(PathBuf::from(home).join("Downloads"));
            }
        }
    }
    None
}

/// UTC timestamp for filenames, e.g. 20261227-013845Z.
/// Hand-rolled civil-date conversion: no date crate for one
/// format string.
pub fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    // Howard Hinnant's civil_from_days (epoch 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}Z",
            tod / 3600, (tod % 3600) / 60, tod % 60)
}

fn now_stamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    utc_stamp(secs)
}

/// Write `content` as a new crash file in `dir`, never
/// overwriting: same-second collisions get -2, -3, ...
/// Returns the file name written.
pub fn write_crash_file(dir: &std::path::Path, stamp: &str, pid: u32,
                        content: &str) -> Option<String> {
    let _ = std::fs::create_dir_all(dir);
    for n in 1..=100 {
        let name = if n == 1 {
            format!("PaperTrail-crash-{stamp}-{pid}.log")
        } else {
            format!("PaperTrail-crash-{stamp}-{pid}-{n}.log")
        };
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(&name))
        {
            Ok(mut f) => {
                let _ = f.write_all(content.as_bytes());
                let _ = f.flush();
                return Some(name);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

pub fn install_hook() {
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Never let crash reporting itself panic or recurse.
            let _ = std::panic::catch_unwind(
                std::panic::AssertUnwindSafe(|| report_panic(info)));
            prev(info);
        }));
    });
}

fn report_panic(info: &std::panic::PanicHookInfo<'_>) {
    let message = if let Some(s) = info.payload().downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "panic with non-string payload".to_string()
    };
    let location = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "unknown location".into());
    // Dedupe + cap: a caught panic in a loop (e.g. text
    // extraction) must not flood Downloads.
    let head: String = message.chars().take(200).collect();
    let key = format!("{location}|{head}");
    {
        let mut g = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let seen = g.get_or_insert_with(HashSet::new);
        if !seen.insert(key) { return; }
    }
    if WRITTEN.fetch_add(1, Ordering::SeqCst) >= MAX_FILES { return; }

    let ctx = context();
    let Some(dir) = ctx.downloads.clone().or_else(fallback_downloads)
    else { return };
    let thread = std::thread::current();
    let backtrace = std::backtrace::Backtrace::force_capture();
    let bt: String = format!("{backtrace}")
        .lines()
        .take(120)
        .collect::<Vec<_>>()
        .join("\n");
    let tail = crate::progress::heartbeat_tail(TAIL_LINES).join("\n");
    let content = crate::selftest::redact_log(&format!(
        "PaperTrail crash log (Rust core panic)\n\
         time_utc: {}\n\
         app_version: {}\n\
         core_build: {}\n\
         os: {} arch: {}\n\
         thread: {} ({:?})\n\
         panic_location: {location}\n\
         panic_message: {message}\n\
         pipeline_state: {}\n\
         \nbacktrace:\n{bt}\n\
         \nrecent core log tail (counts/metrics only):\n{tail}\n",
        now_stamp(),
        if ctx.app_version.is_empty() { "unknown" } else { &ctx.app_version },
        crate::selftest::core_build(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        thread.name().unwrap_or("<unnamed>"),
        thread.id(),
        crate::progress::state_counts(),
    ));
    if let Some(name) =
        write_crash_file(&dir, &now_stamp(), std::process::id(), &content)
    {
        crate::progress::log_line(format!(
            "crash log written to Downloads: {name} (panic at {location})"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_stamp_known_dates() {
        assert_eq!(utc_stamp(0), "19700101-000000Z");
        // 2026-12-27 01:38:45 UTC.
        assert_eq!(utc_stamp(1_798_335_525), "20261227-013845Z");
        // Leap day 2024-02-29 23:59:59 UTC.
        assert_eq!(utc_stamp(1_709_251_199), "20240229-235959Z");
    }

    #[test]
    fn crash_file_never_overwrites() {
        let dir = std::env::temp_dir()
            .join(format!("papertrail-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = write_crash_file(&dir, "20261227-013845Z", 42, "first")
            .unwrap();
        let b = write_crash_file(&dir, "20261227-013845Z", 42, "second")
            .unwrap();
        assert_eq!(a, "PaperTrail-crash-20261227-013845Z-42.log");
        assert_ne!(a, b);
        assert_eq!(std::fs::read_to_string(dir.join(&a)).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(dir.join(&b)).unwrap(), "second");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
