//! PaperTrail Windows update/rollback helper: a
//! GUI-subsystem exe with version info, spawned from a copy
//! in the LocalAppData update cache so the installer can
//! overwrite the install folder. No batch file, no cmd, no
//! PowerShell, no tasklist — waiting is OpenProcess +
//! WaitForSingleObject. Job JSON path is argv[1]; every
//! step appends to the job's log file.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(serde::Deserialize)]
struct Job {
    mode: String, // "update" | "rollback"
    pid: u32,
    installer: Option<String>,
    install_dir: String,
    exe: String,
    pending_marker: Option<String>,
    installed_marker: Option<String>,
    backup_dir: String,
    expected_version: Option<String>,
    log: String,
}

fn log(job: &Job, msg: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true).append(true).open(&job.log) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs()).unwrap_or(0);
        let _ = writeln!(f, "epoch={secs} helper: {msg}");
    }
}

fn base(path: &str) -> String {
    let b = path.rsplit(['\\', '/']).next().unwrap_or(path);
    b.chars().filter(|c| c.is_ascii_alphanumeric()
        || matches!(c, '.' | '_' | '+' | '@' | '-')).collect()
}

fn wait_pid(job: &Job, pid: u32) {
    log(job, &format!(
        "waiting for app pid={pid} to exit (OpenProcess wait, \
         no child process)"));
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };
        unsafe {
            let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                // Already gone (or inaccessible): settle below.
                log(job, &format!(
                    "app pid={pid} not openable, treating as exited"));
                return;
            }
            // 60s cap, same as the old poller.
            let waited = WaitForSingleObject(handle, 60_000);
            CloseHandle(handle);
            log(job, &format!(
                "app pid={pid} wait finished result={waited}"));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (job, pid);
    }
}

fn copy_tree(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else {
            let _ = std::fs::copy(entry.path(), &to);
        }
    }
    Ok(())
}

/// Landed proof. The old proof required version.txt content
/// to change, but reinstalling the identical build (same
/// installer, baseline fingerprint recorded against an
/// earlier upload) rewrites the identical compile stamp, so
/// proof could never pass and the update looped forever:
/// install exit 0, not landed, backup restored, repeat.
/// The helper now clears version.txt after backing up and
/// before running the installer, so a recreated mark with
/// the expected version proves the installer actually wrote
/// into this install dir, identical stamp or not. If the
/// mark could not be cleared (locked), fall back to
/// requiring a content change. Pure, unit-tested.
fn landed_proof(
    installer_ok: bool,
    exe_exists: bool,
    mark_cleared: bool,
    old_mark: &str,
    new_mark: &str,
    expected_version: Option<&str>,
) -> bool {
    let new_ver = new_mark.split_whitespace().next().unwrap_or("");
    installer_ok
        && exe_exists
        && Some(new_ver) == expected_version
        && (mark_cleared
            || old_mark.trim().is_empty()
            || new_mark.trim() != old_mark.trim())
}

fn relaunch(job: &Job) {
    let mut cmd = std::process::Command::new(&job.exe);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW, no detached
    }
    match cmd.spawn() {
        Ok(c) => log(job, &format!(
            "spawn app=PaperTrail pid={} parent_pid={} exe={} args=[] \
             flags=create_no_window trigger=helper-relaunch",
            c.id(), std::process::id(), base(&job.exe))),
        Err(e) => log(job, &format!(
            "relaunch failed: {e} os_error={:?} exe_exists={} \
             quarantine_suspected={}",
            e.raw_os_error(), Path::new(&job.exe).exists(),
            !Path::new(&job.exe).exists())),
    }
}

fn main() {
    let Some(job_path) = std::env::args().nth(1) else { return };
    let Ok(text) = std::fs::read_to_string(&job_path) else { return };
    let Ok(job) = serde_json::from_str::<Job>(&text) else { return };
    log(&job, &format!(
        "start app=PaperTrail pid={} parent_pid={} exe=PaperTrailUpdateHelper.exe \
         mode={} flags=create_no_window trigger=update-helper-{}",
        std::process::id(), job.pid, job.mode, job.mode));
    wait_pid(&job, job.pid);
    std::thread::sleep(std::time::Duration::from_secs(1));
    let install_dir = PathBuf::from(&job.install_dir);
    let backup = PathBuf::from(&job.backup_dir);
    if job.mode == "rollback" {
        if backup.join("papertrail_flutter.exe").exists() {
            match copy_tree(&backup, &install_dir) {
                Ok(()) => log(&job, "rollback restored backup"),
                Err(e) => log(&job, &format!("rollback copy failed: {e}")),
            }
        } else {
            log(&job, "rollback: no backup exe, nothing restored");
        }
        relaunch(&job);
        log(&job, &format!("exit app=PaperTrail pid={} mode=rollback",
            std::process::id()));
        return;
    }
    // update
    let old_mark = std::fs::read_to_string(
        install_dir.join("version.txt")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&backup);
    match copy_tree(&install_dir, &backup) {
        Ok(()) => log(&job, "backup copied"),
        Err(e) => log(&job, &format!("backup copy failed: {e}")),
    }
    // Clear the proof mark (backup already holds a copy):
    // a recreated version.txt after the installer runs is
    // the landed proof, even when its content is identical
    // (reinstalling the same build). See landed_proof.
    let mark_path = install_dir.join("version.txt");
    let mark_cleared = !mark_path.exists()
        || std::fs::remove_file(&mark_path).is_ok();
    log(&job, &format!(
        "proof mark cleared={mark_cleared} old_mark={old_mark:?}"));
    let installer = job.installer.clone().unwrap_or_default();
    if !installer.is_empty() && !Path::new(&installer).exists() {
        log(&job, &format!(
            "defender-check: installer missing before run: {} \
             quarantine_suspected=true", base(&installer)));
    }
    let mut cmd = std::process::Command::new(&installer);
    cmd.arg("/S").arg(format!("/D={}", job.install_dir));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let status = match cmd.spawn() {
        Ok(mut child) => {
            log(&job, &format!(
                "spawn app=PaperTrail pid={} parent_pid={} exe={} \
                 args=[/S /D=<path>] flags=create_no_window \
                 trigger=helper-installer",
                child.id(), std::process::id(), base(&installer)));
            // Heartbeat while the installer runs: a hang shows
            // as heartbeats with no exit line, naming the pid.
            let started = std::time::Instant::now();
            let mut last_beat = started;
            loop {
                match child.try_wait() {
                    Ok(Some(st)) => break Ok(st),
                    Ok(None) => {
                        if last_beat.elapsed().as_secs() >= 15 {
                            last_beat = std::time::Instant::now();
                            log(&job, &format!(
                                "heartbeat installer pid={} elapsed_s={}",
                                child.id(), started.elapsed().as_secs()));
                        }
                        std::thread::sleep(
                            std::time::Duration::from_millis(200));
                    }
                    Err(e) => break Err(e),
                }
            }
        }
        Err(e) => Err(e),
    };
    let mut landed = false;
    match &status {
        Ok(st) => {
            log(&job, &format!("installer exit={st:?} code={:?}",
                st.code()));
            let new_mark = std::fs::read_to_string(
                install_dir.join("version.txt")).unwrap_or_default();
            log(&job, &format!(
                "proof old_mark={old_mark:?} new_mark={new_mark:?} \
                 mark_cleared={mark_cleared}"));
            landed = landed_proof(
                st.success(),
                Path::new(&job.exe).exists(),
                mark_cleared,
                &old_mark,
                &new_mark,
                job.expected_version.as_deref(),
            );
        }
        Err(e) => log(&job, &format!(
            "installer spawn failed: {e} os_error={:?} \
             blocked_suspected={}",
            e.raw_os_error(),
            matches!(e.raw_os_error(),
                     Some(5) | Some(193) | Some(216) | Some(2)))),
    }
    if landed {
        if let (Some(p), Some(m)) =
            (&job.pending_marker, &job.installed_marker) {
            let _ = std::fs::rename(p, m);
        }
        let _ = std::fs::remove_file(&installer);
        log(&job, "landed, marker promoted");
    } else {
        if let Some(p) = &job.pending_marker {
            let _ = std::fs::remove_file(p);
        }
        if backup.join("papertrail_flutter.exe").exists() {
            match copy_tree(&backup, &install_dir) {
                Ok(()) => log(&job, "not landed, backup restored"),
                Err(e) => log(&job,
                    &format!("restore copy failed: {e}")),
            }
        }
    }
    relaunch(&job);
    log(&job, &format!(
        "landed proof: landed={landed} exe_exists={}",
        Path::new(&job.exe).exists()));
    log(&job, &format!("exit app=PaperTrail pid={} mode=update landed={landed}",
        std::process::id()));
    let _ = std::fs::remove_file(&job_path);
}

#[cfg(test)]
mod tests {
    use super::landed_proof;

    #[test]
    fn identical_mark_recreated_after_clear_is_landed() {
        // The field loop: same build reinstalled, identical
        // compile stamp, installer exit 0. Must land.
        let mark = "0.3.0 12/28/2026 5:02:35 PM";
        assert!(landed_proof(true, true, true, mark, mark, Some("0.3.0")));
    }

    #[test]
    fn identical_mark_not_cleared_is_not_landed() {
        // Mark could not be cleared and did not change:
        // cannot prove the installer wrote here.
        let mark = "0.3.0 12/28/2026 5:02:35 PM";
        assert!(!landed_proof(true, true, false, mark, mark, Some("0.3.0")));
    }

    #[test]
    fn missing_or_wrong_mark_is_not_landed() {
        // Installer wrote to the wrong dir: cleared mark
        // never recreated.
        assert!(!landed_proof(true, true, true, "0.3.0 x", "", Some("0.3.0")));
        assert!(!landed_proof(
            true, true, true, "0.2.0 x", "0.2.0 y", Some("0.3.0")));
        assert!(!landed_proof(
            false, true, true, "0.3.0 x", "0.3.0 x", Some("0.3.0")));
        assert!(!landed_proof(
            true, false, true, "0.3.0 x", "0.3.0 x", Some("0.3.0")));
    }

    #[test]
    fn changed_mark_is_landed() {
        assert!(landed_proof(
            true, true, false, "0.3.0 old", "0.3.0 new", Some("0.3.0")));
    }
}
