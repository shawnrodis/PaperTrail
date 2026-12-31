//! bsdiff (BSDIFF40) delta updates for the release installer /
//! DMG. The producer (CI, via the pt-delta bin) diffs the
//! previous release asset against the new one and publishes
//! the patch plus delta-manifest.json; the app (pt_apply_delta
//! over the FFI bridge) reconstructs the new asset from its
//! cached previous installer and the downloaded patch. The
//! caller hash-verifies the reconstruction against the
//! manifest / GitHub digest before anything installs, and any
//! mismatch falls back to the full download — this module
//! only has to be exact or fail, never approximate.
//!
//! qbsdiff produces/consumes the standard BSDIFF40 format, so
//! patches stay readable by any bsdiff tool, not just this app.

use sha2::{Digest, Sha256};
use std::io::Cursor;

/// Bounds so a corrupt/hostile manifest or patch cannot make
/// the app allocate without limit. The real assets are
/// ~81 MB (Windows) and ~107 MB (Mac); 512 MB leaves room to
/// grow while still failing closed.
pub const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_PATCH_BYTES: u64 = 512 * 1024 * 1024;

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

fn check_len(what: &str, len: usize, max: u64) -> Result<(), String> {
    if len as u64 > max {
        return Err(format!("{what} too large: {len} bytes (cap {max})"));
    }
    Ok(())
}

/// Diff `old` -> `new`, returning the BSDIFF40 patch bytes.
pub fn make_delta(old: &[u8], new: &[u8]) -> Result<Vec<u8>, String> {
    check_len("old asset", old.len(), MAX_ASSET_BYTES)?;
    check_len("new asset", new.len(), MAX_ASSET_BYTES)?;
    let mut patch = Vec::new();
    qbsdiff::Bsdiff::new(old, new)
        .compare(Cursor::new(&mut patch))
        .map_err(|e| format!("bsdiff failed: {e}"))?;
    check_len("patch", patch.len(), MAX_PATCH_BYTES)?;
    Ok(patch)
}

/// Apply a BSDIFF40 `patch` to `old`, returning the
/// reconstructed bytes. Fails (no partial output) on a
/// corrupt patch, a patch for a different base that does not
/// reconstruct cleanly, or an over-cap target size. The
/// caller still hash-verifies the result: a patch that
/// applies cleanly to the wrong base produces wrong bytes,
/// and only the hash catches that.
pub fn apply_delta(old: &[u8], patch: &[u8]) -> Result<Vec<u8>, String> {
    check_len("old asset", old.len(), MAX_ASSET_BYTES)?;
    check_len("patch", patch.len(), MAX_PATCH_BYTES)?;
    let patcher =
        qbsdiff::Bspatch::new(patch).map_err(|e| format!("bad bsdiff patch: {e}"))?;
    let hint = patcher.hint_target_size();
    if hint > MAX_ASSET_BYTES {
        return Err(format!(
            "patch target too large: {hint} bytes (cap {MAX_ASSET_BYTES})"
        ));
    }
    let mut out = Vec::with_capacity(hint as usize);
    patcher
        .apply(old, Cursor::new(&mut out))
        .map_err(|e| format!("bsdiff apply failed: {e}"))?;
    check_len("reconstructed asset", out.len(), MAX_ASSET_BYTES)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(seed: u8, len: usize) -> Vec<u8> {
        // Deterministic pseudo-random-ish bytes with runs, so
        // the diff has something to match and something new.
        (0..len)
            .map(|i| {
                let x = (i as u32).wrapping_mul(2654435761) >> 13;
                (x as u8) ^ seed ^ ((i / 4096) as u8)
            })
            .collect()
    }

    #[test]
    fn roundtrip_reconstructs_exactly() {
        let old = sample(1, 300_000);
        let mut new = old.clone();
        new[10_000..10_500].copy_from_slice(&sample(9, 500));
        new.extend_from_slice(&sample(3, 20_000));
        let patch = make_delta(&old, &new).unwrap();
        assert!(patch.len() < new.len(), "patch {} not smaller", patch.len());
        let out = apply_delta(&old, &patch).unwrap();
        assert_eq!(out, new);
        assert_eq!(sha256_hex(&out), sha256_hex(&new));
    }

    #[test]
    fn identical_assets_roundtrip() {
        let old = sample(2, 50_000);
        let patch = make_delta(&old, &old).unwrap();
        assert_eq!(apply_delta(&old, &patch).unwrap(), old);
    }

    #[test]
    fn corrupt_patch_fails_closed() {
        let old = sample(1, 100_000);
        let new = sample(2, 100_000);
        let mut patch = make_delta(&old, &new).unwrap();
        // Truncation and garbage both fail, never partial bytes.
        assert!(apply_delta(&old, &patch[..patch.len() / 2]).is_err());
        assert!(apply_delta(&old, b"not a bsdiff patch at all").is_err());
        assert!(apply_delta(&old, &[]).is_err());
        let mid = patch.len() / 2;
        patch[mid] ^= 0xff;
        // A flipped byte either errors or reconstructs wrong
        // bytes — the caller's hash check is what rejects the
        // latter, so assert it never silently equals `new`.
        if let Ok(out) = apply_delta(&old, &patch) {
            assert_ne!(sha256_hex(&out), sha256_hex(&new));
        }
    }

    #[test]
    fn wrong_base_never_hash_matches() {
        let old = sample(1, 100_000);
        let other = sample(7, 100_000);
        let mut new = old.clone();
        new[0] ^= 0xff;
        let patch = make_delta(&old, &new).unwrap();
        if let Ok(out) = apply_delta(&other, &patch) {
            assert_ne!(sha256_hex(&out), sha256_hex(&new));
        }
    }
}
