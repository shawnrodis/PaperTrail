//! PaperTrail Windows update/rollback helper. Replaces the
//! .bat: a GUI-subsystem exe has no console at all, so no
//! empty CMD window can appear (the bat's cmd showed one on
//! Windows 11 despite CREATE_NO_WINDOW, and its `start` calls
//! made it worse). Spawned from a temp copy so the installer
//! can overwrite the install folder. Job JSON path is argv[1];
//! every step appends to the job's log file.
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
        let _ = writeln!(f, "helper: {msg}");
    }
}

fn wait_pid(pid: u32) {
    // Poll existence via tasklist-free approach: OpenProcess
    // would need windows-sys; use `tasklist` hidden instead.
    for _ in 0..600 {
        let mut cmd = std::process::Command::new("tasklist");
        cmd.args(["/FI", &format!("PID eq {pid}"), "/NH"]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        match cmd.output() {
            Ok(out) => {
                let text = String::from_utf8_lossy(&out.stdout);
                if !text.contains(&pid.to_string()) { return; }
            }
            Err(_) => return,
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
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

fn relaunch(job: &Job) {
    let mut cmd = std::process::Command::new(&job.exe);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000 | 0x0000_0008);
    }
    match cmd.spawn() {
        Ok(c) => log(job, &format!("relaunched pid={}", c.id())),
        Err(e) => log(job, &format!("relaunch failed: {e}")),
    }
}

fn main() {
    let Some(job_path) = std::env::args().nth(1) else { return };
    let Ok(text) = std::fs::read_to_string(&job_path) else { return };
    let Ok(job) = serde_json::from_str::<Job>(&text) else { return };
    log(&job, &format!("start mode={} pid={} flags=create_no_window|detached",
        job.mode, job.pid));
    wait_pid(job.pid);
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
    let installer = job.installer.clone().unwrap_or_default();
    let mut cmd = std::process::Command::new(&installer);
    cmd.arg("/S").arg(format!("/D={}", job.install_dir));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let status = cmd.output();
    let mut landed = false;
    match &status {
        Ok(out) => {
            log(&job, &format!("installer exit={:?} code={:?}",
                out.status, out.status.code()));
            let new_mark = std::fs::read_to_string(
                install_dir.join("version.txt")).unwrap_or_default();
            let new_ver = new_mark.split_whitespace().next()
                .unwrap_or("").to_string();
            log(&job, &format!(
                "proof old_mark={old_mark:?} new_mark={new_mark:?}"));
            landed = out.status.success()
                && Path::new(&job.exe).exists()
                && Some(&new_ver) == job.expected_version.as_ref()
                && (old_mark.trim().is_empty()
                    || new_mark.trim() != old_mark.trim());
        }
        Err(e) => log(&job, &format!("installer spawn failed: {e}")),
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
    let _ = std::fs::remove_file(&job_path);
}
