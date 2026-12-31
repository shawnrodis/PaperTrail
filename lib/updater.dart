// Update helpers for PaperTrail — pure Dart, no imports.
//
// These mirror Homestead's working updater behavior (numeric version
// comparison, exact versioned-asset matching, same-version patch
// detection via an asset fingerprint, macOS bundle-swap self-update
// with rollback, silent Windows installer + relaunch) in this app's
// own stack. They live here, not in main.dart, so they are
// unit-testable without pulling in Flutter, dart:io, or the Rust
// FFI bridge. Both CI workflows copy the whole lib/ directory into
// the generated runner, so this file ships with the app on Windows
// and macOS.
//
// Privacy: the update check is the app's only network call besides
// local Ollama — it asks GitHub for the latest release of this repo
// and downloads that release's installer/disk image. No files, file
// names, or document contents are ever sent anywhere ("no cloud, no
// uploads" still holds for conversion).
//
// History note: an earlier Mac install flow wrote a shell script
// whose $VARIABLE references were escaped as \$ in Dart strings, so
// bash received literal $DMG/$MNT text instead of expansions —
// hdiutil attach failed, the script exited before rm/cp/open ever
// ran, the app had already quit, and the user was left on the old
// version with no error. The helper below is therefore a RAW string
// (r'''...''') with paths passed as argv, never interpolated, and
// the tests assert it contains no backslash-dollar escapes.

/// Parse "vX.Y.Z" (or "X.Y.Z", tolerating a build suffix like "+1")
/// into numeric components, mirroring Homestead's parse_version:
/// trim, strip a leading 'v', split on '.', take the leading digits
/// of each part (or 0 when a part has none).
List<int> parseUpdateVersion(String s) {
  final clean = s.trim().replaceAll(RegExp(r'^v'), '');
  return clean.split('.').map((part) {
    final digits = RegExp(r'^\d+').firstMatch(part)?.group(0) ?? '';
    return digits.isEmpty ? 0 : int.parse(digits);
  }).toList();
}

/// True when [latest] is a strictly newer X.Y.Z than [current]
/// (numeric: 1.10.0 > 1.9.0), mirroring Homestead's version_newer.
/// Equal versions and older versions both return false, so a
/// rollback or a re-offer of the installed version is never
/// presented as an update.
bool updateVersionNewer(String latest, String current) {
  final a = parseUpdateVersion(latest);
  final b = parseUpdateVersion(current);
  final len = a.length > b.length ? a.length : b.length;
  for (var i = 0; i < len; i++) {
    final x = i < a.length ? a[i] : 0;
    final y = i < b.length ? b[i] : 0;
    if (x != y) return x > y;
  }
  return false;
}

/// True when two version strings are numerically the same X.Y.Z.
bool updateVersionSame(String a, String b) =>
    !updateVersionNewer(a, b) && !updateVersionNewer(b, a);

/// The release asset THIS platform installs from — exact name,
/// never a zip or a stray file. macOS: the versioned .dmg.
/// Windows: the NSIS installer. [tag] is the version WITHOUT a
/// leading 'v' (the check strips it from tag_name first).
String expectedUpdateAssetName(String tag, bool isMacOS) {
  return isMacOS ? 'PaperTrail-v$tag.dmg' : 'PaperTrail-Setup-v$tag.exe';
}

/// Pick this platform's asset out of a release's asset list — an
/// exact name match, the same strictness Homestead applies.
/// Returns the asset map, or null when the expected file is absent.
Map<String, dynamic>? selectUpdateAsset(
    List<dynamic> assets, String expected) {
  for (final a in assets) {
    if (a is Map<String, dynamic> && a['name'] == expected) return a;
  }
  return null;
}

/// Fingerprint of one release asset: name|size|updated_at|digest,
/// exactly Homestead's format. A same-version patch replaces the
/// asset, which changes size/updated_at/digest, so the fingerprint
/// changes even though the version number does not.
String assetFingerprint(
        String name, int size, String updatedAt, String digest) =>
    '$name|$size|$updatedAt|$digest';

/// Fingerprint straight from a GitHub release-asset JSON map.
/// Missing fields degrade to empty/0 rather than throwing, so a
/// partial API response still produces a stable fingerprint.
String fingerprintFromAsset(Map<String, dynamic> asset) => assetFingerprint(
      (asset['name'] as String?) ?? '',
      (asset['size'] as int?) ?? 0,
      (asset['updated_at'] as String?) ?? '',
      (asset['digest'] as String?) ?? '',
    );

/// Same-version patched build available? Mirrors Homestead's
/// patch_available: the latest release is the SAME version as the
/// installed app, a baseline fingerprint was recorded for the
/// installed build, and the latest asset's fingerprint differs
/// from that baseline. There is no dismissal: a found update
/// installs itself, and only the post-update changelog note is
/// dismissible. An empty baseline (first run with patch
/// detection) is never a patch — the caller records the current
/// asset as the baseline.
bool patchAvailable({
  required String latestVersion,
  required String currentVersion,
  required String installedFingerprint,
  required String latestFingerprint,
}) {
  return updateVersionSame(latestVersion, currentVersion) &&
      installedFingerprint.isNotEmpty &&
      latestFingerprint != installedFingerprint;
}

/// Should this asset be installed? A newer version, or a
/// same-version patch. No dismissal blocks it.
bool shouldOfferUpdate({
  required String latestVersion,
  required String currentVersion,
  required String installedFingerprint,
  required String latestFingerprint,
}) {
  return updateVersionNewer(latestVersion, currentVersion) ||
      patchAvailable(
        latestVersion: latestVersion,
        currentVersion: currentVersion,
        installedFingerprint: installedFingerprint,
        latestFingerprint: latestFingerprint,
      );
}

/// The SHA-256 hex GitHub reports for an asset ("sha256:<hex>"),
/// lowercased, or null when the digest is absent/not SHA-256.
/// Downloads are verified against this before anything runs.
String? expectedSha256(String digest) {
  final d = digest.trim().toLowerCase();
  if (!d.startsWith('sha256:')) return null;
  final hex = d.substring('sha256:'.length);
  if (!RegExp(r'^[0-9a-f]{64}$').hasMatch(hex)) return null;
  return hex;
}

/// True when a downloaded file's SHA-256 hex matches the digest
/// GitHub reported. Missing/invalid digest fails closed: an
/// unverifiable download is never auto-installed.
bool sha256Matches(String digest, String actualHex) {
  final want = expectedSha256(digest);
  if (want == null) return false;
  return want == actualHex.trim().toLowerCase();
}

/// The manual macOS fallback command: open the downloaded .dmg and
/// let the user drag the app into Applications. Used only when the
/// automatic bundle swap cannot be staged.
List<String> macOpenCommand(String dmgPath) => ['open', dmgPath];

/// Derive the .app bundle from an executable path inside it
/// (…/PaperTrail.app/Contents/MacOS/papertrail_flutter).
/// Returns null for a bare dev binary — self-update then falls
/// back to the manual .dmg. POSIX paths only (macOS).
String? macBundleFromExe(String exePath) {
  final parts = exePath.split('/');
  // Need at least: <app>.app / Contents / MacOS / <exe>
  if (parts.length < 4) return null;
  final macos = parts[parts.length - 2];
  final contents = parts[parts.length - 3];
  final app = parts[parts.length - 4];
  if (macos != 'MacOS' || contents != 'Contents') return null;
  if (!app.endsWith('.app')) return null;
  return parts.sublist(0, parts.length - 3).join('/');
}

/// Helper script run after the app quits (macOS), modeled on
/// Homestead's: wait for the pid, move the old bundle aside, move
/// the staged bundle in, strip quarantine, verify the executable,
/// relaunch. Any failure rolls the old bundle back and relaunches
/// it. On success it promotes the pending-update marker (so the
/// next launch records the new asset fingerprint as installed);
/// on rollback it deletes the marker, so the update is offered
/// again instead of being silently swallowed.
///
/// Paths arrive as argv — never interpolated into the script:
///   argv: pid target_app staged_app backup_app log_file dmg_path
///         exe_name pending_marker installed_marker
/// RAW string on purpose: every $ below must reach sh literally.
const String macUpdateHelperScript = r'''#!/bin/sh
# PaperTrail macOS self-update helper.
# argv: pid target staged backup log dmg exe_name pending marker
PID="$1"; TARGET="$2"; STAGED="$3"; BACKUP="$4"; LOG="$5"; DMG="$6"
EXE_NAME="$7"; PENDING="$8"; MARKER="$9"
exec >>"$LOG" 2>&1
echo "helper: start app=PaperTrail pid=$$ parent_pid=$PID exe=sh args=[<path>/papertrail-update-helper.sh] flags=detached trigger=update-mac-helper"
echo "helper: waiting for pid $PID"
i=0
while kill -0 "$PID" 2>/dev/null; do
  i=$((i+1))
  if [ "$i" -gt 600 ]; then echo "helper: app did not quit in 60s, aborting"; rm -f "$PENDING"; exit 1; fi
  sleep 0.1
done
rollback() {
  echo "helper: rolling back"
  rm -rf "$TARGET"
  if [ -e "$BACKUP" ]; then mv "$BACKUP" "$TARGET"; fi
  xattr -dr com.apple.quarantine "$TARGET" 2>/dev/null
  rm -f "$PENDING" "$MARKER"
  open "$TARGET"
}
rm -rf "$BACKUP"
if ! mv "$TARGET" "$BACKUP"; then
  echo "helper: could not move old bundle aside"
  rm -f "$PENDING"
  open "$TARGET"
  exit 1
fi
if ! mv "$STAGED" "$TARGET"; then
  echo "helper: could not move new bundle in"
  rollback
  exit 1
fi
xattr -dr com.apple.quarantine "$TARGET" 2>/dev/null
if [ ! -x "$TARGET/Contents/MacOS/$EXE_NAME" ]; then
  echo "helper: new bundle missing executable"
  rollback
  exit 1
fi
# Promote the marker BEFORE relaunching, so the new build's
# opening check already sees the new fingerprint as installed.
# Rollback deletes it again, so a failed relaunch cannot leave a
# false "installed" record behind.
mv -f "$PENDING" "$MARKER" 2>/dev/null
if ! open "$TARGET"; then
  echo "helper: relaunch failed"
  rollback
  exit 1
fi
echo "spawn app=PaperTrail pid=unknown parent_pid=$$ exe=open args=[<path>/PaperTrail.app] flags=none trigger=helper-relaunch"
echo "helper: update installed and relaunched"
echo "helper: exit app=PaperTrail pid=$$ mode=update"
# Backup bundle is kept until the new build proves its first
# launch (crash-on-first-launch guard in the app deletes it).
rm -f "$DMG"
exit 0
''';

// The Windows update/rollback .bat fallback is gone: a
// batch file spawning PowerShell/robocopy/timeout hidden is
// a Defender false-positive shape. PaperTrailUpdateHelper
// (GUI exe with version info, in the LocalAppData update
// cache) is the only Windows helper; if it is missing
// (quarantined), the manual installer GUI is the fallback
// and the log names quarantine_suspected.

/// Crash-on-first-launch rollback (macOS): swap the kept backup
/// bundle back in and relaunch it. RAW string, argv paths only:
///   argv: pid target_app backup_app log_file
const String macRollbackHelperScript = r'''#!/bin/sh
# PaperTrail macOS crash-on-first-launch rollback.
# argv: pid target backup log
PID="$1"; TARGET="$2"; BACKUP="$3"; LOG="$4"
exec >>"$LOG" 2>&1
echo "helper: start app=PaperTrail pid=$$ parent_pid=$PID exe=sh args=[<path>/papertrail-rollback-helper.sh] flags=detached trigger=update-rollback-mac-helper"
echo "rollback: waiting for pid $PID"
i=0
while kill -0 "$PID" 2>/dev/null; do
  i=$((i+1))
  if [ "$i" -gt 600 ]; then echo "rollback: app did not quit in 60s, aborting"; exit 1; fi
  sleep 0.1
done
if [ ! -e "$BACKUP" ]; then echo "rollback: no backup bundle"; open "$TARGET"; exit 1; fi
rm -rf "$TARGET"
mv "$BACKUP" "$TARGET"
xattr -dr com.apple.quarantine "$TARGET" 2>/dev/null
echo "spawn app=PaperTrail pid=unknown parent_pid=$$ exe=open args=[<path>/PaperTrail.app] flags=none trigger=helper-relaunch"
open "$TARGET"
echo "rollback: old build restored and relaunched"
echo "helper: exit app=PaperTrail pid=$$ mode=rollback"
exit 0
''';

/// First-launch guard decision for a pending update that has
/// landed (marker promoted / version proven): attempts counts
/// starts of the new build that never reached proof. The first
/// start proceeds (and proofs itself once the window is up); a
/// second start with no proof means the first crashed, so roll
/// back instead of running the bad build again.
enum FirstLaunchDecision { proceed, rollback }

FirstLaunchDecision firstLaunchDecision(int attempts) =>
    attempts >= 1 ? FirstLaunchDecision.rollback : FirstLaunchDecision.proceed;

// -------------------------------------------------- auto-update policy
//
// Fleet standard: check on opening and periodically while open,
// then download / verify / install / restart with no press.
// The restart is deferred to a safe moment: not while the app is
// busy (converting, batch, self-test, model setup) and not over
// a fullscreen app. There is no staged-rollout
// delay: an update downloads and verifies in the background as
// soon as it is found -- including while a fullscreen app is in
// front, paced to a low rate (see [backgroundPacingDelay]) so a
// game is not disturbed, with no window raise or prompt -- and
// only the restart (quit, swap the staged installer in,
// relaunch) waits for the safe moment. The manual Update now /
// Reinstall buttons bypass every deferral (and a per-asset
// dismiss); dismissing an asset stops
// only its automatic install. All of this is pure so the policy
// is unit-tested without Flutter or the network.

/// Re-check a deferred restart this often (busy/fullscreen).
const int deferRecheckMinutes = 5;

/// Next periodic check: ~10 min after success (fleet cadence),
/// exponential backoff 10/20/40/60 min after failures, ±20%
/// jitter either way so a fleet of installs never checks in
/// lockstep. Periodic checks reuse the release ETag, so an
/// unchanged release costs a 304.
Duration updateCheckDelay(int failures, double jitter01) {
  final baseMin = failures <= 0 ? 10 : (10 << (failures - 1)).clamp(10, 60);
  final factor = 0.8 + 0.4 * jitter01.clamp(0.0, 1.0);
  return Duration(seconds: (baseMin * 60 * factor).round());
}

/// How long to wait before the next check when GitHub rate
/// limits us: Retry-After wins, else wait for the rate-limit
/// reset, capped at 2h so a bogus header cannot park updates
/// forever. Null when neither header is usable.
Duration? rateLimitDelay({
  String? retryAfterSeconds,
  String? resetEpochSeconds,
  required DateTime nowUtc,
}) {
  const cap = Duration(hours: 2);
  final retry = int.tryParse((retryAfterSeconds ?? '').trim());
  if (retry != null && retry > 0) {
    final d = Duration(seconds: retry);
    return d > cap ? cap : d;
  }
  final reset = int.tryParse((resetEpochSeconds ?? '').trim());
  if (reset != null && reset > 0) {
    final at = DateTime.fromMillisecondsSinceEpoch(reset * 1000, isUtc: true);
    final d = at.difference(nowUtc.toUtc()) + const Duration(seconds: 5);
    if (d <= Duration.zero) return const Duration(minutes: 1);
    return d > cap ? cap : d;
  }
  return null;
}

/// True only for a real GitHub rate limit: HTTP 429, or 403
/// with x-ratelimit-remaining 0 / a Retry-After header. A
/// plain 403 (abuse detection, bad request, blocked) is not
/// a rate limit and must not be logged or backed off as one.
/// Pure.
bool isRateLimitResponse({
  required int statusCode,
  String? remaining,
  String? retryAfter,
}) {
  if (statusCode == 429) return true;
  if (statusCode != 403) return false;
  return (remaining ?? '').trim() == '0' ||
      (retryAfter ?? '').trim().isNotEmpty;
}

/// A release the updater may install from: never a draft,
/// never a prerelease. /releases/latest already excludes
/// both, but the flags are checked anyway so a changed API
/// response can never push a prerelease as an update. Pure.
bool releaseIsUsable({required bool draft, required bool prerelease}) =>
    !draft && !prerelease;

/// Should the current release asset become the installed
/// baseline instead of counting as a same-version patch?
/// Yes on first sighting (no baseline, or the baseline names
/// another version/platform asset), and yes when this copy
/// was installed after the asset was uploaded
/// ([installMarkerTime] is version.txt beside the exe,
/// written at install time, or the exe time as a fallback):
/// a manual install of the patched build must re-baseline,
/// not reinstall itself once. A copy installed before the
/// asset upload keeps its baseline, so the patch is offered.
/// Pure.
bool shouldRebaselineInstalled({
  required bool sameVersion,
  required String installedFingerprint,
  required String expectedAssetName,
  required DateTime? installMarkerTime,
  required DateTime? assetUpdatedAt,
}) {
  if (!sameVersion) return false;
  if (installedFingerprint.isEmpty ||
      !installedFingerprint.startsWith('$expectedAssetName|')) {
    return true;
  }
  if (installMarkerTime != null &&
      assetUpdatedAt != null &&
      installMarkerTime.isAfter(assetUpdatedAt)) {
    return true;
  }
  return false;
}

/// Persisted per-fingerprint auto-retry backoff: after one
/// failed landing, automatic retry waits 1h; after two or
/// more, 24h. Manual Check/Reinstall always retries. A new
/// fingerprint is never blocked by an old one's failures,
/// and a legacy failure with no timestamp retries. Pure.
bool autoRetryBlocked({
  required bool manual,
  required String fingerprint,
  required String failedFingerprint,
  required int failedCount,
  required int failedAtMs,
  required int nowMs,
}) {
  if (manual || fingerprint != failedFingerprint) return false;
  if (failedCount <= 0 || failedAtMs <= 0) return false;
  final windowMs = failedCount >= 2
      ? const Duration(hours: 24).inMilliseconds
      : const Duration(hours: 1).inMilliseconds;
  return nowMs - failedAtMs < windowMs;
}

/// Updater buttons lock once pressed or once an update is
/// in flight, until a terminal state (up to date, failed,
/// deferred, manual fallback, or install handoff/exit).
/// Double-clicks must never retrigger a check/download.
/// Pure.
bool updateActionLocked({
  required bool pressed,
  required bool checking,
  required bool downloading,
  required bool installing,
}) =>
    pressed || checking || downloading || installing;

/// Label for a locked updater button, with progress.
String updateLockedLabel({
  required bool checking,
  required bool downloading,
  required bool installing,
  required double progress,
}) {
  if (downloading) {
    return 'Downloading ${(progress * 100).toStringAsFixed(0)}%';
  }
  if (installing) return 'Installing…';
  if (checking) return 'Checking…';
  return 'Working…';
}

/// Machine role for the diagnostics line: a hostname
/// containing SERVER is the server copy.
String machineRole(String hostname) =>
    hostname.toUpperCase().contains('SERVER') ? 'server' : 'client';

/// Decide whether an available update may auto-install now.
/// Returns (action, reason): action is 'install' or 'defer';
/// reason is a short human string for the status line and
/// diagnostics log. Manual installs bypass fullscreen
/// (the caller still defers manual installs while busy).
({String action, String reason}) autoUpdateDecision({
  required bool manual,
  required bool busy,
  required bool fullscreen,
}) {
  if (manual) return (action: 'install', reason: 'manual');
  if (busy) return (action: 'defer', reason: 'waiting until work finishes');
  if (fullscreen) {
    return (action: 'defer', reason: 'waiting until fullscreen ends');
  }
  return (action: 'install', reason: 'safe moment');
}

/// Automatic downloads are paced to this rate so background
/// download/verify stays low-I/O and never disturbs a
/// fullscreen game; manual Update now / Reinstall downloads
/// are not paced.
const int autoDownloadBytesPerSecond = 4 * 1024 * 1024;

/// How long to pause after receiving [bytesSoFar] in [elapsed]
/// to hold the automatic download at
/// [autoDownloadBytesPerSecond]. Zero when already at or below
/// the rate (a slow network paces itself).
Duration backgroundPacingDelay({
  required int bytesSoFar,
  required Duration elapsed,
}) {
  if (bytesSoFar <= 0) return Duration.zero;
  final targetMs = bytesSoFar * 1000 ~/ autoDownloadBytesPerSecond;
  final waitMs = targetMs - elapsed.inMilliseconds;
  return waitMs > 0 ? Duration(milliseconds: waitMs) : Duration.zero;
}

/// Short plain-text excerpt of a release body for the changelog
/// note: markdown headings/links flattened, blank runs
/// collapsed, cut at a line boundary near [maxChars].
String changelogExcerpt(String body, {int maxChars = 500}) {
  var text = body.replaceAll('\r\n', '\n');
  text = text.replaceAllMapped(
      RegExp(r'\[([^\]]+)\]\([^)]*\)'), (m) => m.group(1) ?? '');
  final lines = <String>[];
  for (final raw in text.split('\n')) {
    final line = raw.replaceAll(RegExp(r'^#{1,6}\s*'), '').trim();
    if (line.isEmpty) {
      if (lines.isNotEmpty && lines.last.isNotEmpty) lines.add('');
    } else {
      lines.add(line);
    }
  }
  while (lines.isNotEmpty && lines.last.isEmpty) {
    lines.removeLast();
  }
  var out = lines.join('\n');
  if (out.length > maxChars) {
    final cut = out.lastIndexOf('\n', maxChars);
    out = '${out.substring(0, cut > 0 ? cut : maxChars).trim()}…';
  }
  return out;
}

/// Download progress only needs a repaint when the whole
/// percent changes (or it completes) — a 100 MB installer
/// otherwise rebuilds the window per network chunk.
bool progressShouldReport(double oldFraction, double newFraction) {
  if (newFraction >= 1.0) return oldFraction < 1.0;
  return (oldFraction * 100).floor() != (newFraction * 100).floor();
}

// -------------------------------------------------- delta updates
//
// Each release may carry delta-manifest.json (schema 1):
//   {"schema":1,"app":"papertrail","version":"<ver>",
//    "assets":[{"platform":"windows|macos",
//               "asset_name":"<full asset>",
//               "full_sha256":"<hex>","full_size":<bytes>,
//               "deltas":[{"from_sha256":"<hex>",
//                          "from_size":<bytes>,
//                          "delta_asset":"<filename>",
//                          "delta_sha256":"<hex>",
//                          "delta_size":<bytes>,
//                          "algorithm":"bsdiff"}]}]}
// The app keeps its last verified installer/DMG in the
// update cache as the delta base. When the cached base's
// SHA-256 matches a delta's from_sha256, it downloads only
// the patch, verifies the patch hash, reconstructs the full
// asset with bsdiff (Rust core), and verifies the
// reconstruction's SHA-256 against full_sha256 (cross-checked
// against the digest GitHub reports for the full asset).
// Any mismatch, missing piece, or non-smaller delta falls
// back to the full download — never a partial install. All
// selection/validation here is pure and unit-tested; the
// download/apply/verify plumbing lives in main.dart.

/// The manifest asset name on every release that has one.
const String deltaManifestAssetName = 'delta-manifest.json';

/// Hard cap on the manifest download: it is a few hundred
/// bytes; anything bigger is not our manifest.
const int deltaManifestMaxBytes = 256 * 1024;

/// One usable delta from the manifest.
class DeltaEntry {
  final String fromSha256;
  final int fromSize;
  final String deltaAsset;
  final String deltaSha256;
  final int deltaSize;
  const DeltaEntry({
    required this.fromSha256,
    required this.fromSize,
    required this.deltaAsset,
    required this.deltaSha256,
    required this.deltaSize,
  });
}

bool _isSha256Hex(Object? v) =>
    v is String && RegExp(r'^[0-9a-f]{64}$').hasMatch(v);

/// A delta asset name must be a plain filename (no path
/// separators, no traversal): it is joined onto the update
/// cache dir and matched against the release asset list.
bool isSafeDeltaAssetName(String name) =>
    name.isNotEmpty &&
    name.length <= 128 &&
    !name.contains('/') &&
    !name.contains('\\') &&
    !name.contains('..') &&
    RegExp(r'^[A-Za-z0-9._-]+$').hasMatch(name);

/// Pick the delta for this platform/asset/base out of a
/// decoded manifest, validating everything the install will
/// rely on. Returns the entry, or a short fallback reason
/// slug for the log/status (`entry` null). [fullSha256] is
/// the hex GitHub reported for the full asset ('' when
/// unknown — then the manifest alone cannot be trusted and
/// the reason is `full-hash-unknown`, because the existing
/// full path already fails closed without a digest).
({DeltaEntry? entry, String reason}) selectDelta({
  required Object? manifest,
  required String platform, // 'windows' | 'macos'
  required String version, // release version, no leading v
  required String assetName,
  required String fullSha256,
  required int fullSize,
  required String baseSha256,
  required int baseSize,
}) {
  ({DeltaEntry? entry, String reason}) no(String r) =>
      (entry: null, reason: r);
  if (manifest is! Map<String, dynamic>) return no('manifest-not-json');
  if (manifest['schema'] != 1) return no('manifest-schema');
  if (manifest['app'] != 'papertrail') return no('manifest-app');
  if (manifest['version'] != version) return no('manifest-version');
  if (!_isSha256Hex(fullSha256)) return no('full-hash-unknown');
  if (!_isSha256Hex(baseSha256) || baseSize <= 0) {
    return no('no-cached-base');
  }
  final assets = manifest['assets'];
  if (assets is! List) return no('manifest-assets');
  Map<String, dynamic>? asset;
  for (final a in assets) {
    if (a is Map<String, dynamic> &&
        a['platform'] == platform &&
        a['asset_name'] == assetName) {
      asset = a;
      break;
    }
  }
  if (asset == null) return no('manifest-asset-missing');
  if (asset['full_sha256'] != fullSha256) {
    return no('manifest-full-hash-mismatch');
  }
  if (asset['full_size'] != fullSize) {
    return no('manifest-full-size-mismatch');
  }
  final deltas = asset['deltas'];
  if (deltas is! List || deltas.isEmpty) return no('no-delta-published');
  for (final d in deltas) {
    if (d is! Map<String, dynamic>) continue;
    if (d['from_sha256'] != baseSha256 || d['from_size'] != baseSize) {
      continue;
    }
    // This delta claims our exact base: validate it fully.
    // A malformed claim falls back instead of trying the
    // next entry, so a broken manifest is visible in the log
    // as its own reason, not as "no delta".
    if (d['algorithm'] != 'bsdiff') return no('delta-algorithm');
    final name = d['delta_asset'];
    if (name is! String || !isSafeDeltaAssetName(name)) {
      return no('delta-asset-name');
    }
    if (!_isSha256Hex(d['delta_sha256'])) return no('delta-hash');
    final size = d['delta_size'];
    if (size is! int || size <= 0) return no('delta-size');
    if (size >= fullSize) return no('delta-not-smaller');
    return (
      entry: DeltaEntry(
        fromSha256: baseSha256,
        fromSize: baseSize,
        deltaAsset: name,
        deltaSha256: d['delta_sha256'] as String,
        deltaSize: size,
      ),
      reason: 'delta-selected',
    );
  }
  return no('no-delta-for-base');
}

/// Cached delta-base metadata (sidecar JSON next to the
/// retained installer/DMG bytes). Pure encode/validate; the
/// bytes themselves are re-hashed before every delta use, so
/// stale metadata can only cause a full fallback.
Map<String, dynamic> deltaBaseMeta({
  required String assetName,
  required String sha256,
  required int size,
  required String version,
}) =>
    {
      'asset_name': assetName,
      'sha256': sha256,
      'size': size,
      'version': version,
    };

/// Validated (sha256, size) from decoded base metadata, or
/// null when it is missing/malformed.
({String sha256, int size})? parseDeltaBaseMeta(Object? meta) {
  if (meta is! Map<String, dynamic>) return null;
  final sha = meta['sha256'];
  final size = meta['size'];
  if (!_isSha256Hex(sha) || size is! int || size <= 0) return null;
  return (sha256: sha as String, size: size);
}

/// Update-loop detection for the log: the same fingerprint
/// failing to land repeatedly is the loop signature (the
/// Dec 28 identical-build reinstall loop). One failure is a
/// failure; two or more of the same fingerprint is a loop
/// suspect worth a Downloads diagnostic. Pure.
bool updateLoopSuspected({
  required String fingerprint,
  required String failedFingerprint,
  required int failedCount,
}) =>
    fingerprint.isNotEmpty &&
    fingerprint == failedFingerprint &&
    failedCount >= 2;
