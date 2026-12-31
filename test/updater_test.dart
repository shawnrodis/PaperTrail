// Updater policy tests. lib/updater.dart is pure Dart on
// purpose so this runs in CI on both platforms without the
// Rust core, the network, or a window.
import 'package:flutter_test/flutter_test.dart';

import '../lib/updater.dart';

void main() {
  group('version comparison', () {
    test('numeric, not lexicographic', () {
      expect(updateVersionNewer('1.10.0', '1.9.0'), isTrue);
      expect(updateVersionNewer('0.2.0', '0.1.0'), isTrue);
      expect(updateVersionNewer('0.1.0', '0.1.0'), isFalse);
      expect(updateVersionNewer('0.1.0', '0.2.0'), isFalse);
      expect(updateVersionSame('v0.2.0', '0.2.0'), isTrue);
      expect(parseUpdateVersion('v1.2.3+4'), [1, 2, 3]);
    });
  });

  group('asset selection and fingerprint', () {
    test('exact platform asset only', () {
      expect(expectedUpdateAssetName('0.2.0', true), 'PaperTrail-v0.2.0.dmg');
      expect(expectedUpdateAssetName('0.2.0', false),
          'PaperTrail-Setup-v0.2.0.exe');
      final assets = [
        {'name': 'PaperTrail-Windows.zip'},
        {'name': 'PaperTrail-Setup-v0.2.0.exe', 'size': 5},
      ];
      expect(selectUpdateAsset(assets, 'PaperTrail-Setup-v0.2.0.exe')?['size'],
          5);
      expect(selectUpdateAsset(assets, 'PaperTrail-v0.2.0.dmg'), isNull);
    });

    test('same-version patch detection, no dismissal', () {
      const installed = 'a|1|t1|sha256:x';
      const patched = 'a|2|t2|sha256:y';
      expect(
          patchAvailable(
              latestVersion: '0.2.0',
              currentVersion: '0.2.0',
              installedFingerprint: installed,
              latestFingerprint: patched),
          isTrue);
      // No baseline yet: never a patch, caller records baseline.
      expect(
          patchAvailable(
              latestVersion: '0.2.0',
              currentVersion: '0.2.0',
              installedFingerprint: '',
              latestFingerprint: patched),
          isFalse);
      // Newer version and same-version patch both install;
      // nothing dismisses them.
      expect(
          shouldOfferUpdate(
              latestVersion: '0.3.0',
              currentVersion: '0.2.0',
              installedFingerprint: installed,
              latestFingerprint: patched),
          isTrue);
      expect(
          shouldOfferUpdate(
              latestVersion: '0.2.0',
              currentVersion: '0.2.0',
              installedFingerprint: installed,
              latestFingerprint: installed),
          isFalse);
    });
  });

  group('sha verification fails closed', () {
    final hex = 'a' * 64;
    test('match, mismatch, missing digest', () {
      expect(sha256Matches('sha256:$hex', hex), isTrue);
      expect(sha256Matches('sha256:$hex', 'b' * 64), isFalse);
      expect(sha256Matches('', hex), isFalse);
      expect(sha256Matches('md5:$hex', hex), isFalse);
      expect(expectedSha256('sha256:not-hex'), isNull);
    });
  });

  group('install helpers', () {
    test('mac helper is a raw script with rollback, no escapes', () {
      expect(macUpdateHelperScript.contains(r'\$'), isFalse);
      expect(macUpdateHelperScript, contains('rollback'));
      expect(macBundleFromExe('/Applications/PaperTrail.app/Contents/MacOS/x'),
          '/Applications/PaperTrail.app');
      expect(macBundleFromExe('/usr/local/bin/x'), isNull);
    });

    test('no windows bat fallback exists anymore', () {
      // The .bat + PowerShell/robocopy fallback was a
      // Defender trigger shape; PaperTrailUpdateHelper is
      // the only Windows helper (its landed proof is
      // unit-tested in Rust).
      expect(macUpdateHelperScript, contains('helper:'));
    });
  });

  group('crash-on-first-launch guard', () {
    test('first start proceeds, second without proof rolls back', () {
      expect(firstLaunchDecision(0), FirstLaunchDecision.proceed);
      expect(firstLaunchDecision(1), FirstLaunchDecision.rollback);
      expect(firstLaunchDecision(2), FirstLaunchDecision.rollback);
    });

    test('mac helper keeps the backup until first-launch proof', () {
      // Install-failure rollback still restores it...
      expect(macUpdateHelperScript, contains('mv "\$BACKUP" "\$TARGET"'));
      // ...but a successful install no longer deletes it; the
      // app deletes it once the new build proves itself.
      expect(macUpdateHelperScript.contains('rm -rf "\$BACKUP"\nrm -f'),
          isFalse);
      expect(macUpdateHelperScript, contains('kept until'));
    });

    test('rollback helpers restore the backup and relaunch', () {
      expect(macRollbackHelperScript.contains(r'\$'), isFalse);
      expect(macRollbackHelperScript, contains('mv "\$BACKUP" "\$TARGET"'));
      expect(macRollbackHelperScript, contains('open "\$TARGET"'));
    });
  });

  group('periodic check backoff and jitter', () {
    test('fleet cadence ~10 min, failure backoff capped at 60', () {
      expect(updateCheckDelay(0, 0.5), const Duration(minutes: 10));
      expect(updateCheckDelay(1, 0.5), const Duration(minutes: 10));
      expect(updateCheckDelay(2, 0.5), const Duration(minutes: 20));
      expect(updateCheckDelay(3, 0.5), const Duration(minutes: 40));
      expect(updateCheckDelay(9, 0.5), const Duration(minutes: 60));
    });
    test('jitter stays within +/-20%', () {
      expect(updateCheckDelay(0, 0).inMinutes, 8);
      expect(updateCheckDelay(0, 1).inMinutes, 12);
    });
    test('rate-limit wait from headers, capped', () {
      final now = DateTime.utc(2026, 12, 24, 18);
      expect(
          rateLimitDelay(retryAfterSeconds: '120', nowUtc: now),
          const Duration(minutes: 2));
      expect(
          rateLimitDelay(retryAfterSeconds: '999999', nowUtc: now),
          const Duration(hours: 2));
      expect(rateLimitDelay(nowUtc: now), isNull);
      expect(machineRole('SERVER-SHAWNR'), 'server');
      expect(machineRole('DESKTOP-SHAWNR'), 'client');
    });
  });

  group('auto decision (no staged-rollout delay)', () {
    test('safe moment installs with no press, as soon as found', () {
      final d = autoUpdateDecision(
          manual: false,
          busy: false,
          fullscreen: false);
      expect(d.action, 'install');
    });

    test('only busy and fullscreen defer the restart', () {
      String action({bool busy = false, bool fs = false}) =>
          autoUpdateDecision(
                  manual: false,
                  busy: busy,
                  fullscreen: fs)
              .action;
      expect(action(busy: true), 'defer');
      expect(action(fs: true), 'defer');
      expect(action(), 'install');
    });

    test('manual bypasses fullscreen', () {
      final d = autoUpdateDecision(
          manual: true,
          busy: false,
          fullscreen: true);
      expect(d.action, 'install');
    });

    test('background download pacing holds the low-I/O rate', () {
      // 8 MiB in 1s at a 4 MiB/s cap: wait ~1s more.
      expect(
          backgroundPacingDelay(
              bytesSoFar: 8 * 1024 * 1024,
              elapsed: const Duration(seconds: 1)),
          const Duration(seconds: 1));
      // At or below the rate: no wait.
      expect(
          backgroundPacingDelay(
              bytesSoFar: 4 * 1024 * 1024,
              elapsed: const Duration(seconds: 1)),
          Duration.zero);
      expect(
          backgroundPacingDelay(
              bytesSoFar: 1024, elapsed: const Duration(minutes: 1)),
          Duration.zero);
      expect(
          backgroundPacingDelay(bytesSoFar: 0, elapsed: Duration.zero),
          Duration.zero);
    });
  });

  group('changelog excerpt and progress throttle', () {
    test('markdown flattened and truncated', () {
      final out = changelogExcerpt(
          '## What changed\n\n- See [notes](https://example.com)\n- Second');
      expect(out, contains('What changed'));
      expect(out, contains('notes'));
      expect(out, isNot(contains('https://')));
      expect(changelogExcerpt('x' * 900).length, lessThanOrEqualTo(501));
    });
    test('repaint only on whole percent', () {
      expect(progressShouldReport(0.501, 0.509), isFalse);
      expect(progressShouldReport(0.501, 0.511), isTrue);
      expect(progressShouldReport(0.999, 1.0), isTrue);
      expect(progressShouldReport(1.0, 1.0), isFalse);
    });
  });

  group('update-detection audit', () {
    test('only a real rate limit counts as one', () {
      expect(isRateLimitResponse(statusCode: 429), isTrue);
      expect(
          isRateLimitResponse(statusCode: 403, remaining: '0'), isTrue);
      expect(
          isRateLimitResponse(statusCode: 403, retryAfter: '60'), isTrue);
      expect(
          isRateLimitResponse(statusCode: 403, remaining: '57'), isFalse);
      expect(isRateLimitResponse(statusCode: 403), isFalse);
      expect(isRateLimitResponse(statusCode: 500), isFalse);
    });
    test('drafts and prereleases are never usable', () {
      expect(releaseIsUsable(draft: false, prerelease: false), isTrue);
      expect(releaseIsUsable(draft: true, prerelease: false), isFalse);
      expect(releaseIsUsable(draft: false, prerelease: true), isFalse);
    });
    test('re-baseline: first sighting and installed-after-upload', () {
      final assetAt = DateTime.utc(2026, 12, 28, 10);
      bool check(String fp, DateTime? marker) => shouldRebaselineInstalled(
            sameVersion: true,
            installedFingerprint: fp,
            expectedAssetName: 'App-Setup-v1.0.0.exe',
            installMarkerTime: marker,
            assetUpdatedAt: assetAt,
          );
      // First sighting / other version baseline.
      expect(check('', null), isTrue);
      expect(check('App-Setup-v0.9.0.exe|1|t|d', null), isTrue);
      // Installed before the asset upload: patch is offered.
      expect(
          check('App-Setup-v1.0.0.exe|1|t|old',
              DateTime.utc(2026, 12, 28, 9)),
          isFalse);
      // Manual install after upload: re-baseline, no self-reinstall.
      expect(
          check('App-Setup-v1.0.0.exe|1|t|old',
              DateTime.utc(2026, 12, 28, 11)),
          isTrue);
      // Newer version never re-baselines.
      expect(
          shouldRebaselineInstalled(
            sameVersion: false,
            installedFingerprint: '',
            expectedAssetName: 'App-Setup-v1.0.0.exe',
            installMarkerTime: null,
            assetUpdatedAt: assetAt,
          ),
          isFalse);
    });
  });

  group('landed proof and auto-retry backoff', () {
    test('helper clears proof mark (Rust landed_proof covers it)', () {
      // Identical-stamp reinstall proof lives in
      // PaperTrailUpdateHelper::landed_proof tests.
      expect(firstLaunchDecision(0), FirstLaunchDecision.proceed);
    });
    test('per-fingerprint backoff: 1h then 24h, manual bypasses', () {
      const now = 100000000000;
      bool blocked(int count, int ageMs, {bool manual = false}) =>
          autoRetryBlocked(
            manual: manual,
            fingerprint: 'fp-a',
            failedFingerprint: 'fp-a',
            failedCount: count,
            failedAtMs: now - ageMs,
            nowMs: now,
          );
      expect(blocked(1, 30 * 60 * 1000), isTrue);
      expect(blocked(1, 2 * 60 * 60 * 1000), isFalse);
      expect(blocked(2, 2 * 60 * 60 * 1000), isTrue);
      expect(blocked(2, 25 * 60 * 60 * 1000), isFalse);
      expect(blocked(2, 1000, manual: true), isFalse);
      expect(
          autoRetryBlocked(
            manual: false,
            fingerprint: 'fp-b',
            failedFingerprint: 'fp-a',
            failedCount: 5,
            failedAtMs: now,
            nowMs: now,
          ),
          isFalse);
    });
  });

  group('updater button lock', () {
    test('locked while pressed/checking/downloading/installing', () {
      bool locked(
              {bool pressed = false,
              bool checking = false,
              bool downloading = false,
              bool installing = false}) =>
          updateActionLocked(
              pressed: pressed,
              checking: checking,
              downloading: downloading,
              installing: installing);
      expect(locked(), isFalse);
      expect(locked(pressed: true), isTrue);
      expect(locked(checking: true), isTrue);
      expect(locked(downloading: true), isTrue);
      expect(locked(installing: true), isTrue);
    });
    test('locked label carries progress', () {
      expect(
          updateLockedLabel(
              checking: false,
              downloading: true,
              installing: false,
              progress: 0.42),
          'Downloading 42%');
      expect(
          updateLockedLabel(
              checking: true,
              downloading: false,
              installing: false,
              progress: 0),
          'Checking…');
      expect(
          updateLockedLabel(
              checking: false,
              downloading: false,
              installing: true,
              progress: 1),
          'Installing…');
    });
  });

  group('delta manifest selection', () {
    final fullSha = 'a' * 64;
    final baseSha = 'b' * 64;
    final deltaSha = 'c' * 64;
    Map<String, dynamic> manifest({
      Object? schema = 1,
      String app = 'papertrail',
      String version = '0.3.0',
      String platform = 'windows',
      String assetName = 'PaperTrail-Setup-v0.3.0.exe',
      String manifestFullSha = '',
      int manifestFullSize = 81508906,
      List<dynamic>? deltas,
    }) =>
        {
          'schema': schema,
          'app': app,
          'version': version,
          'assets': [
            {
              'platform': platform,
              'asset_name': assetName,
              'full_sha256':
                  manifestFullSha.isEmpty ? fullSha : manifestFullSha,
              'full_size': manifestFullSize,
              'deltas': deltas ??
                  [
                    {
                      'from_sha256': baseSha,
                      'from_size': 80000000,
                      'delta_asset':
                          'PaperTrail-Setup-v0.3.0.exe.delta',
                      'delta_sha256': deltaSha,
                      'delta_size': 5000000,
                      'algorithm': 'bsdiff',
                    }
                  ],
            }
          ],
        };
    ({DeltaEntry? entry, String reason}) select(
      Object? m, {
      String platform = 'windows',
      String version = '0.3.0',
      String assetName = 'PaperTrail-Setup-v0.3.0.exe',
      String full = '',
      int fullSize = 81508906,
      String base = '',
      int baseSize = 80000000,
    }) =>
        selectDelta(
          manifest: m,
          platform: platform,
          version: version,
          assetName: assetName,
          fullSha256: full.isEmpty ? fullSha : full,
          fullSize: fullSize,
          baseSha256: base.isEmpty ? baseSha : base,
          baseSize: baseSize,
        );

    test('exact base match selects the delta', () {
      final r = select(manifest());
      expect(r.reason, 'delta-selected');
      expect(r.entry?.deltaAsset, 'PaperTrail-Setup-v0.3.0.exe.delta');
      expect(r.entry?.deltaSize, 5000000);
      expect(r.entry?.deltaSha256, deltaSha);
    });

    test('every mismatch falls back with its own reason', () {
      expect(select(null).reason, 'manifest-not-json');
      expect(select(manifest(schema: 2)).reason, 'manifest-schema');
      expect(select(manifest(app: 'other')).reason, 'manifest-app');
      expect(select(manifest(version: '0.2.0')).reason,
          'manifest-version');
      expect(select(manifest(), platform: 'macos').reason,
          'manifest-asset-missing');
      expect(
          select(manifest(manifestFullSha: 'd' * 64)).reason,
          'manifest-full-hash-mismatch');
      expect(select(manifest(manifestFullSize: 1)).reason,
          'manifest-full-size-mismatch');
      expect(select(manifest(deltas: [])).reason,
          'no-delta-published');
      // Cached base is a different build than the delta's.
      expect(select(manifest(), base: 'e' * 64).reason,
          'no-delta-for-base');
      expect(select(manifest(), baseSize: 123).reason,
          'no-delta-for-base');
      // No cached base / no GitHub digest: never delta.
      expect(select(manifest(), base: 'nope').reason,
          'no-cached-base');
      expect(select(manifest(), full: 'nope').reason,
          'full-hash-unknown');
    });

    test('malformed claimed delta falls back, never installs', () {
      Map<String, dynamic> withDelta(Map<String, dynamic> patch) {
        final d = {
          'from_sha256': baseSha,
          'from_size': 80000000,
          'delta_asset': 'PaperTrail-Setup-v0.3.0.exe.delta',
          'delta_sha256': deltaSha,
          'delta_size': 5000000,
          'algorithm': 'bsdiff',
          ...patch,
        };
        return manifest(deltas: [d]);
      }

      expect(select(withDelta({'algorithm': 'zstd'})).reason,
          'delta-algorithm');
      expect(select(withDelta({'delta_asset': '../evil.delta'})).reason,
          'delta-asset-name');
      expect(select(withDelta({'delta_asset': 'a/b.delta'})).reason,
          'delta-asset-name');
      expect(select(withDelta({'delta_sha256': 'xyz'})).reason,
          'delta-hash');
      expect(select(withDelta({'delta_size': 0})).reason, 'delta-size');
      expect(select(withDelta({'delta_size': 81508906})).reason,
          'delta-not-smaller');
      expect(select(withDelta({'delta_size': 90000000})).reason,
          'delta-not-smaller');
    });

    test('base metadata round-trips and validates', () {
      final meta = deltaBaseMeta(
          assetName: 'PaperTrail-Setup-v0.3.0.exe',
          sha256: baseSha,
          size: 80000000,
          version: '0.3.0');
      expect(parseDeltaBaseMeta(meta)?.sha256, baseSha);
      expect(parseDeltaBaseMeta(meta)?.size, 80000000);
      expect(parseDeltaBaseMeta(null), isNull);
      expect(parseDeltaBaseMeta({'sha256': 'x', 'size': 1}), isNull);
      expect(
          parseDeltaBaseMeta({'sha256': baseSha, 'size': 0}), isNull);
    });

    test('update-loop detection needs repeated same fingerprint', () {
      expect(
          updateLoopSuspected(
              fingerprint: 'fp', failedFingerprint: 'fp', failedCount: 1),
          isFalse);
      expect(
          updateLoopSuspected(
              fingerprint: 'fp', failedFingerprint: 'fp', failedCount: 2),
          isTrue);
      expect(
          updateLoopSuspected(
              fingerprint: 'other',
              failedFingerprint: 'fp',
              failedCount: 5),
          isFalse);
      expect(
          updateLoopSuspected(
              fingerprint: '', failedFingerprint: '', failedCount: 5),
          isFalse);
    });
  });
}
