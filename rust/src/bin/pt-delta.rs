//! CI delta producer tool (not shipped in the app):
//!   pt-delta diff  <old> <new> <patch-out>
//!   pt-delta apply <old> <patch> <out>
//!   pt-delta sha256 <file>
//! Prints one JSON line: sizes + SHA-256 of every file it
//! touched, so the producer script can build
//! delta-manifest.json from verified numbers, and `apply`
//! doubles as the producer's reconstruct-and-verify step.
//! Exit code is nonzero on any failure; no partial output
//! file is left behind.

use papertrail_core::delta;
use std::process::ExitCode;

fn read(path: &str) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("read {path}: {e}"))
}

fn write(path: &str, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|e| {
        let _ = std::fs::remove_file(path);
        format!("write {path}: {e}")
    })
}

fn run(args: &[String]) -> Result<String, String> {
    match args {
        [cmd, old, new, out] if cmd == "diff" => {
            let old_b = read(old)?;
            let new_b = read(new)?;
            let patch = delta::make_delta(&old_b, &new_b)?;
            write(out, &patch)?;
            Ok(serde_json::json!({
                "ok": true, "op": "diff",
                "from_size": old_b.len(),
                "from_sha256": delta::sha256_hex(&old_b),
                "full_size": new_b.len(),
                "full_sha256": delta::sha256_hex(&new_b),
                "delta_size": patch.len(),
                "delta_sha256": delta::sha256_hex(&patch),
            })
            .to_string())
        }
        [cmd, old, patch, out] if cmd == "apply" => {
            let old_b = read(old)?;
            let patch_b = read(patch)?;
            let rebuilt = delta::apply_delta(&old_b, &patch_b)?;
            write(out, &rebuilt)?;
            Ok(serde_json::json!({
                "ok": true, "op": "apply",
                "from_size": old_b.len(),
                "from_sha256": delta::sha256_hex(&old_b),
                "delta_size": patch_b.len(),
                "delta_sha256": delta::sha256_hex(&patch_b),
                "full_size": rebuilt.len(),
                "full_sha256": delta::sha256_hex(&rebuilt),
            })
            .to_string())
        }
        [cmd, file] if cmd == "sha256" => {
            let b = read(file)?;
            Ok(serde_json::json!({
                "ok": true, "op": "sha256",
                "size": b.len(), "sha256": delta::sha256_hex(&b),
            })
            .to_string())
        }
        _ => Err(
            "usage: pt-delta diff <old> <new> <patch-out> | \
             pt-delta apply <old> <patch> <out> | pt-delta sha256 <file>"
                .to_string(),
        ),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("pt-delta: {e}");
            ExitCode::FAILURE
        }
    }
}
