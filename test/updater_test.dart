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

    test('windows bat waits, backs up, installs silent, proves, rolls back',
        () {
      final bat = windowsUpdateBatScript(
        pid: 42,
        installerPath: r'C:\Temp\PaperTrail-Setup-v0.2.0.exe',
        installDir: r'C:\Users\x\AppData\Local\PaperTrail',
        exePath: r'C:\Users\x\AppData\Local\PaperTrail\papertrail_flutter.exe',
        pendingMarker: r'C:\p.txt',
        installedMarker: r'C:\i.txt',
        backupDir: r'C:\Temp\PaperTrail-rollback',
        expectedVersion: '0.2.0',
      );
      expect(bat, contains('start /wait'));
      expect(bat, contains('/S /D='));
      expect(bat, contains('Wait-Process'));
      // Backup before install, marker proof, rollback on failure.
      expect(bat, contains('robocopy "%PT_INSTDIR%" "%PT_BACKUP%"'));
      expect(bat, contains('version.txt'));
      expect(bat, contains('if not "%PT_NEWVER%"=="%PT_VERSION%" goto failed'));
      expect(bat, contains(':failed'));
      expect(bat, contains('robocopy "%PT_BACKUP%" "%PT_INSTDIR%" /MIR'));
      expect(windowsPathSafeForBat(r'C:\ok\path'), isTrue);
      expect(windowsPathSafeForBat(r'C:\bad%PATH%\x'), isFalse);
      expect(windowsPathSafeForBat(''), isFalse);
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

  group('quiet work hours (Tue-Sat 12:30-21:00 ET)', () {
    test('EST and EDT, boundaries, days off', () {
      // Thu 2026-12-24 18:00 UTC = 13:00 EST: quiet.
      expect(inQuietWorkHours(DateTime.utc(2026, 12, 24, 18)), isTrue);
      // Thu 17:29 UTC = 12:29 EST: not yet.
      expect(inQuietWorkHours(DateTime.utc(2026, 12, 24, 17, 29)), isFalse);
      // Thu 2027-01-01 02:00 UTC = Dec 31 21:00 EST: over.
      expect(inQuietWorkHours(DateTime.utc(2027, 1, 1, 2)), isFalse);
      // Sun 2026-12-27 18:00 UTC: day off.
      expect(inQuietWorkHours(DateTime.utc(2026, 12, 27, 18)), isFalse);
      // Mon 2026-12-28 18:00 UTC: day off.
      expect(inQuietWorkHours(DateTime.utc(2026, 12, 28, 18)), isFalse);
      // Tue 2026-07-07 17:00 UTC = 13:00 EDT: quiet.
      expect(inQuietWorkHours(DateTime.utc(2026, 7, 7, 17)), isTrue);
      expect(easternOffsetHours(DateTime.utc(2026, 7, 7)), -4);
      expect(easternOffsetHours(DateTime.utc(2026, 12, 24)), -5);
    });
  });

  group('auto decision (no staged-rollout delay)', () {
    // Sunday 2026-12-27 18:00 UTC: outside quiet hours.
    final now = DateTime.utc(2026, 12, 27, 18);

    test('safe moment installs with no press, as soon as found', () {
      final d = autoUpdateDecision(
          manual: false,
          busy: false,
          fullscreen: false,
          nowUtc: now);
      expect(d.action, 'install');
    });

    test('only busy, fullscreen, quiet defer the restart', () {
      String action({bool busy = false, bool fs = false, DateTime? at}) =>
          autoUpdateDecision(
                  manual: false,
                  busy: busy,
                  fullscreen: fs,
                  nowUtc: at ?? now)
              .action;
      expect(action(busy: true), 'defer');
      expect(action(fs: true), 'defer');
      // Thu work hours.
      expect(action(at: DateTime.utc(2026, 12, 24, 18)), 'defer');
      expect(action(), 'install');
    });

    test('manual bypasses fullscreen and quiet', () {
      final d = autoUpdateDecision(
          manual: true,
          busy: false,
          fullscreen: true,
          nowUtc: DateTime.utc(2026, 12, 24, 18));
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
}
