#!/usr/bin/env python3
"""Publish a delta update for one platform asset.

Used by both CI workflows after the full asset is built:

  delta_producer.py --platform windows|macos \
      --asset <path-to-full-asset> --version <X.Y.Z> \
      --tag <vX.Y.Z> --repo <owner/name> --pt-delta <path>

What it does, in order:
  1. Finds the previous release asset for this platform: the
     same-named asset already on the target release (the
     same-version patch case), else the newest older
     release's platform asset.
  2. Diffs previous -> new with pt-delta (BSDIFF40), then
     reconstructs previous+patch and verifies the SHA-256
     equals the new asset's. A delta that does not verify,
     or is not smaller than the full asset, is dropped with
     a loud warning and the release ships full-only for this
     platform (consumers fall back by design).
  3. Merges this platform's entry into delta-manifest.json
     (schema 1, shared fleet format), preserving the other
     platform's entry when it was published for the same
     version. The two platform workflows must therefore run
     sequentially, not in parallel.
  4. Uploads delta first, then the full asset, then the
     manifest last, so a client checking mid-publish either
     sees the old consistent set or falls back to full —
     never a manifest pointing at a missing asset.

Requires the gh CLI authenticated (GH_TOKEN in CI).
"""

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile

MANIFEST_NAME = "delta-manifest.json"
PLATFORM_PATTERNS = {
    "windows": re.compile(r"^PaperTrail-Setup-v\d+\.\d+\.\d+\.exe$"),
    "macos": re.compile(r"^PaperTrail-v\d+\.\d+\.\d+\.dmg$"),
}


def log(msg):
    print(f"delta-producer: {msg}", flush=True)


def warn(msg):
    print(f"::warning::delta-producer: {msg}", flush=True)


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def run(cmd, **kw):
    log("+ " + " ".join(cmd))
    return subprocess.run(cmd, check=True, text=True,
                          capture_output=True, **kw)


def gh_json(args):
    out = run(["gh"] + args).stdout
    return json.loads(out) if out.strip() else None


def select_previous(releases, tag, platform, asset_name):
    """(release_tag, asset_name) of the delta base, or None.

    Same release + same asset name wins (same-version patch:
    the asset about to be replaced is exactly what installed
    copies may have cached). Otherwise the newest other
    release carrying a platform asset. Drafts/prereleases
    are never a base. Pure; unit-tested.
    """
    pattern = PLATFORM_PATTERNS[platform]
    usable = [r for r in releases
              if not r.get("draft") and not r.get("prerelease")]
    for r in usable:
        if r.get("tag_name") == tag:
            for a in r.get("assets", []):
                if a.get("name") == asset_name:
                    return (tag, asset_name)
    others = [r for r in usable if r.get("tag_name") != tag]
    others.sort(key=lambda r: r.get("published_at") or "",
                reverse=True)
    for r in others:
        for a in r.get("assets", []):
            name = a.get("name", "")
            if pattern.match(name):
                return (r["tag_name"], name)
    return None


def merge_manifest(existing, version, platform_entry):
    """Merge one platform entry into the manifest dict.

    An existing manifest for a different version is stale
    (the other platform has not published for this version
    yet) and is replaced, not carried. Pure; unit-tested.
    """
    assets = []
    if (isinstance(existing, dict)
            and existing.get("schema") == 1
            and existing.get("app") == "papertrail"
            and existing.get("version") == version
            and isinstance(existing.get("assets"), list)):
        assets = [a for a in existing["assets"]
                  if isinstance(a, dict)
                  and a.get("platform") != platform_entry["platform"]]
    assets.append(platform_entry)
    assets.sort(key=lambda a: a.get("platform", ""))
    return {"schema": 1, "app": "papertrail",
            "version": version, "assets": assets}


def download_asset(repo, tag, name, dest_dir, optional=False):
    try:
        run(["gh", "release", "download", tag, "--repo", repo,
             "-p", name, "-D", dest_dir, "--clobber"])
    except subprocess.CalledProcessError:
        # gh exits nonzero when the pattern matches nothing;
        # for the manifest that just means "not published yet".
        if optional:
            log(f"no {name} on {tag} yet")
            return None
        raise
    path = os.path.join(dest_dir, name)
    return path if os.path.isfile(path) else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--platform", required=True,
                    choices=["windows", "macos"])
    ap.add_argument("--asset", required=True)
    ap.add_argument("--version", required=True)
    ap.add_argument("--tag", required=True)
    ap.add_argument("--repo", required=True)
    ap.add_argument("--pt-delta", required=True)
    ap.add_argument("--extra-asset", action="append", default=[],
                    help="extra full asset to upload with the "
                         "main one (e.g. the Windows zip)")
    args = ap.parse_args()

    asset_name = os.path.basename(args.asset)
    full_size = os.path.getsize(args.asset)
    full_sha = sha256_file(args.asset)
    log(f"full asset {asset_name} size={full_size} sha256={full_sha}")

    deltas = []
    delta_path = None
    with tempfile.TemporaryDirectory() as tmp:
        releases = gh_json(
            ["api", f"repos/{args.repo}/releases?per_page=20"]) or []
        prev = select_previous(releases, args.tag, args.platform,
                               asset_name)
        if prev is None:
            warn("no previous release asset; shipping full-only")
        else:
            prev_tag, prev_name = prev
            log(f"previous asset {prev_name} on {prev_tag}")
            prev_path = download_asset(args.repo, prev_tag,
                                       prev_name, tmp)
            if prev_path is None:
                warn("previous asset download failed; full-only")
            else:
                prev_sha = sha256_file(prev_path)
                prev_size = os.path.getsize(prev_path)
                log(f"previous size={prev_size} sha256={prev_sha}")
                if prev_sha == full_sha:
                    log("previous asset identical; no delta needed")
                else:
                    delta_name = asset_name + ".delta"
                    candidate = os.path.join(tmp, delta_name)
                    try:
                        out = run([args.pt_delta, "diff", prev_path,
                                   args.asset, candidate]).stdout
                        log("pt-delta diff: " + out.strip())
                        # Reconstruct + verify before publishing
                        # anything: the patch must rebuild the
                        # exact new asset from the exact base.
                        rebuilt = os.path.join(tmp, "rebuilt.bin")
                        out = run([args.pt_delta, "apply", prev_path,
                                   candidate, rebuilt]).stdout
                        log("pt-delta apply: " + out.strip())
                        rebuilt_sha = sha256_file(rebuilt)
                        if rebuilt_sha != full_sha:
                            warn("reconstruction hash mismatch "
                                 f"{rebuilt_sha} != {full_sha}; "
                                 "dropping delta, full-only")
                        elif os.path.getsize(candidate) >= full_size:
                            warn("delta not smaller than full "
                                 f"({os.path.getsize(candidate)} >= "
                                 f"{full_size}); full-only")
                        else:
                            # Keep the verified patch past the
                            # temp dir for the upload step.
                            keep = os.path.join(
                                os.getcwd(), delta_name)
                            with open(candidate, "rb") as src, \
                                    open(keep, "wb") as dst:
                                dst.write(src.read())
                            delta_path = keep
                            deltas.append({
                                "from_sha256": prev_sha,
                                "from_size": prev_size,
                                "delta_asset": delta_name,
                                "delta_sha256": sha256_file(keep),
                                "delta_size": os.path.getsize(keep),
                                "algorithm": "bsdiff",
                            })
                            log(f"delta {delta_name} "
                                f"size={deltas[0]['delta_size']} "
                                f"vs full {full_size} "
                                f"({100.0 * deltas[0]['delta_size'] / full_size:.1f}%)")
                    except subprocess.CalledProcessError as e:
                        warn(f"pt-delta failed ({e}); full-only. "
                             f"stderr: {(e.stderr or '').strip()[:500]}")

        # Merge with the other platform's entry, if it already
        # published a manifest for this version.
        existing = None
        manifest_path = download_asset(args.repo, args.tag,
                                       MANIFEST_NAME, tmp,
                                       optional=True)
        if manifest_path:
            try:
                with open(manifest_path) as f:
                    existing = json.load(f)
            except (OSError, ValueError) as e:
                warn(f"existing manifest unreadable ({e}); replacing")
        entry = {
            "platform": args.platform,
            "asset_name": asset_name,
            "full_sha256": full_sha,
            "full_size": full_size,
            "deltas": deltas,
        }
        manifest = merge_manifest(existing, args.version, entry)
        out_manifest = os.path.join(os.getcwd(), MANIFEST_NAME)
        with open(out_manifest, "w") as f:
            json.dump(manifest, f, indent=2)
            f.write("\n")
        log("manifest: " + json.dumps(manifest))

    # Upload order: delta, full (+extras), manifest last.
    if delta_path:
        run(["gh", "release", "upload", args.tag, delta_path,
             "--repo", args.repo, "--clobber"])
    run(["gh", "release", "upload", args.tag, args.asset]
        + args.extra_asset
        + ["--repo", args.repo, "--clobber"])
    run(["gh", "release", "upload", args.tag,
         os.path.join(os.getcwd(), MANIFEST_NAME),
         "--repo", args.repo, "--clobber"])
    log("published: "
        + (f"delta {os.path.basename(delta_path)}, " if delta_path
           else "no delta, ")
        + f"full {asset_name}, {MANIFEST_NAME}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
