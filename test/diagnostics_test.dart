import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:papertrail_flutter/diagnostics.dart';

void main() {
  group('redactLogPaths', () {
    test('windows drive path keeps file basename only', () {
      final out = redactLogPaths(
          r'convert failed: D:\Users\someone\Downloads\scan.pdf (error)');
      expect(out, isNot(contains('someone')));
      expect(out, contains('<path>/scan.pdf'));
    });

    test('unc and unix paths are redacted', () {
      expect(redactLogPaths(r'open \\server\share\doc.pdf now'),
          isNot(contains('server')));
      expect(redactLogPaths('open /home/someone/doc.pdf now'),
          'open <path>/doc.pdf now');
      expect(redactLogPaths('open /Users/someone/Downloads now'),
          isNot(contains('someone')));
    });

    test('urls and plain text are untouched', () {
      const line = 'ollama at http://localhost:11434 model qwen2.5vl';
      expect(redactLogPaths(line), line);
    });
  });

  group('logTail', () {
    test('keeps last lines', () {
      final text = List.generate(300, (i) => 'line $i').join('\n');
      final tail = logTail(text, maxLines: 5);
      expect(tail.split('\n'), hasLength(5));
      expect(tail, contains('line 299'));
      expect(tail, isNot(contains('line 100')));
    });
  });

  group('DiagnosticsLog', () {
    test('pre-init lines land after init; paths redacted', () async {
      final dir = await Directory.systemTemp.createTemp('pt-diag-');
      addTearDown(() => dir.delete(recursive: true));
      final log = DiagnosticsLog();
      log.log(r'early error in C:\Users\someone\file.pdf');
      log.init(File('${dir.path}/diag.log'), loggingEnabled: true);
      log.flush();
      final text = log.readAll();
      expect(text, contains('early error'));
      expect(text, isNot(contains('someone')));
    });

    test('disabled at init drops buffered lines', () async {
      final dir = await Directory.systemTemp.createTemp('pt-diag-');
      addTearDown(() => dir.delete(recursive: true));
      final log = DiagnosticsLog();
      log.log('early line');
      log.init(File('${dir.path}/diag.log'), loggingEnabled: false);
      log.log('later line');
      expect(log.readAll(), isNot(contains('early line')));
      expect(log.readAll(), isNot(contains('later line')));
    });
  });

  group('CrashLogWriter', () {
    test('never overwrites, dedupes identical crashes', () async {
      final dir = await Directory.systemTemp.createTemp('pt-crash-');
      addTearDown(() => dir.delete(recursive: true));
      final writer = CrashLogWriter(dir);
      final when = DateTime(2026, 12, 27, 1, 38, 45);
      final a = writer.write('flutter|boom', 'first', when: when);
      final b = writer.write('flutter|boom', 'dupe', when: when);
      final c = writer.write('zone|bang', 'second', when: when);
      expect(a, startsWith('PaperTrail-crash-20261227-013845-'));
      expect(b, isNull);
      expect(c, isNotNull);
      expect(c, isNot(a));
      expect(File('${dir.path}/$a').readAsStringSync(), 'first');
      expect(File('${dir.path}/$c').readAsStringSync(), 'second');
    });
  });

  test('crashStamp formats local timestamp', () {
    expect(crashStamp(DateTime(2026, 1, 2, 3, 4, 5)), '20260102-030405');
  });

  group('buildSendLogIssueUrl', () {
    test('redacts paths, emails, ips and tokens', () {
      final url = buildSendLogIssueUrl(
        repo: 'shawnrodis/Example',
        appName: 'Example',
        version: '1.2.3',
        os: 'windows',
        logText: r'open C:\Users\someone\doc.pdf failed' '\n'
            r'unc \\fileserver\share\x.pdf /Users/someone/y.pdf' '\n'
            'mail person@example.com from 192.168.1.20 '
            'token ghp_abc123XYZ ollama 127.0.0.1:11434',
      );
      expect(url, startsWith(
          'https://github.com/shawnrodis/Example/issues/new?title='));
      for (final leaked in [
        'someone', 'fileserver', 'person@example.com',
        '192.168.1.20', 'ghp_abc123XYZ',
      ]) {
        expect(url, isNot(contains(leaked)), reason: leaked);
      }
      expect(url.length, lessThanOrEqualTo(sendLogUrlMax));
    });

    test('huge log is truncated, newest lines kept', () {
      final big = List.generate(
          5000, (i) => 'line $i some diagnostics text here').join('\n');
      final url = buildSendLogIssueUrl(
        repo: 'shawnrodis/Example',
        appName: 'Example',
        version: '1.2.3',
        os: 'macos',
        logText: big,
      );
      expect(url.length, lessThanOrEqualTo(sendLogUrlMax));
      expect(Uri.decodeQueryComponent(url), contains('line 4999'));
      expect(Uri.decodeQueryComponent(url), isNot(contains('line 0 ')));
    });

    test('empty log still opens a usable form', () {
      final url = buildSendLogIssueUrl(
        repo: 'shawnrodis/Example',
        appName: 'Example',
        version: '1.2.3',
        os: 'windows',
        logText: '',
      );
      expect(Uri.decodeQueryComponent(url), contains('log was empty'));
    });
  });

  group('spawn logging', () {
    test('sanitizeSpawnArg hides paths, urls, secrets, scripts', () {
      expect(sanitizeSpawnArg(r'C:\Users\someone\ollama.exe'),
          '<path>/ollama.exe');
      expect(sanitizeSpawnArg('https://example.com/x?token=1'), '<url>');
      expect(sanitizeSpawnArg('token=abc'), '<redacted>');
      expect(sanitizeSpawnArg('/D=C:\\Users\\someone\\PaperTrail'),
          '/D=<path>/PaperTrail');
      expect(sanitizeSpawnArg('x' * 200), '<script len=200>');
      expect(sanitizeSpawnArg('serve'), 'serve');
    });

    test('spawnLogLine names app pid exe args flags trigger', () {
      final line = spawnLogLine(
        app: 'PaperTrail',
        childPid: 42,
        parentPid: 7,
        exe: r'C:\Users\someone\ollama.exe',
        args: ['serve'],
        flags: 'create_no_window|detached',
        trigger: 'ollama-serve',
      );
      expect(line, contains('spawn app=PaperTrail pid=42 parent_pid=7'));
      expect(line, contains('exe=ollama.exe args=[serve]'));
      expect(line, contains('flags=create_no_window|detached'));
      expect(line, contains('trigger=ollama-serve'));
      expect(line, isNot(contains('someone')));
    });
  });

  group('health, preflight, stall watchdog', () {
    test('healthLine is one line with every field', () {
      final h = healthLine(
        app: 'PaperTrail',
        version: '0.3.0',
        build: 'abc123',
        os: 'windows 10.0.26100',
        uptimeSecs: 95,
        updateStatus: "You're up to date.",
      );
      expect(h, startsWith(
          'health: app=PaperTrail version=v0.3.0 build=abc123'));
      expect(h, contains('uptime=95s'));
      expect(h, endsWith("update=You're up to date."));
      expect(h, isNot(contains('\n')));
    });

    test('copyText starts with the health line', () async {
      final dir = await Directory.systemTemp.createTemp('pt-health-');
      addTearDown(() => dir.delete(recursive: true));
      final log = DiagnosticsLog()
        ..init(File('${dir.path}/diag.log'), loggingEnabled: true)
        ..healthLineProvider = () => 'health: app=PaperTrail test';
      log.log('hello');
      final text = log.copyText();
      expect(text.split('\n').first, 'health: app=PaperTrail test');
      expect(text, contains('hello'));
    });

    test('clock skew and preflight warnings', () {
      final now = DateTime.utc(2026, 12, 30, 16, 49, 15);
      expect(
          clockSkewSeconds('Wed, 30 Dec 2026 16:49:15 GMT', now), 0);
      expect(
          clockSkewSeconds('Wed, 30 Dec 2026 16:34:15 GMT', now),
          900);
      expect(clockSkewSeconds('nope', now), isNull);
      final ok = updatePreflightLine(
          freeBytes: 10000000000,
          neededBytes: updateNeededBytes(81000000),
          skewSecs: 42);
      expect(ok, contains('disk=ok'));
      expect(ok, contains('clock_skew_s=+42 clock=ok'));
      final bad = updatePreflightLine(
          freeBytes: 1000,
          neededBytes: updateNeededBytes(81000000),
          skewSecs: -900);
      expect(bad, contains('WARNING: insufficient free disk'));
      expect(bad, contains('WARNING: clock skew'));
    });

    test('stall watchdog logs once, dedupes for a minute', () {
      final w = StallWatchdog();
      final t0 = DateTime(2026, 12, 30, 12);
      expect(w.observe(const Duration(seconds: 1), t0), isNull);
      expect(
          w.observe(const Duration(seconds: 3),
              t0.add(const Duration(seconds: 3))),
          contains('ui stall'));
      expect(
          w.observe(const Duration(seconds: 4),
              t0.add(const Duration(seconds: 7))),
          isNull);
      expect(
          w.observe(const Duration(seconds: 3),
              t0.add(const Duration(seconds: 70))),
          contains('1 more stall(s)'));
    });
  });

  group('instrumentation helpers', () {
    test('shortFingerprint trims the digest', () {
      expect(
          shortFingerprint(
              'App-Setup-1.0.exe|12345|2026-12-27T00:00:00Z|sha256:abcdef0123456789'),
          'fp=abcdef012345 size=12345');
      expect(shortFingerprint(''), 'fp=none');
    });

    test('errorCodeOf carries type and OS code', () {
      final e = FileSystemException(
          'nope', 'x', const OSError('denied', 5));
      expect(errorCodeOf(e), contains('os_error=5'));
      expect(errorCodeOf(StateError('x')), contains('StateError'));
    });
  });

  group('repeat throttle and helpers', () {
    test('identical repeats within 60s are suppressed with a summary',
        () async {
      final dir = await Directory.systemTemp.createTemp('diag-throttle-');
      addTearDown(() => dir.delete(recursive: true));
      final log = DiagnosticsLog()
        ..init(File('${dir.path}/diag.log'), loggingEnabled: true);
      final t0 = DateTime(2026, 12, 28, 12);
      log.log('same error', now: t0);
      log.log('same error', now: t0.add(const Duration(seconds: 5)));
      log.log('same error', now: t0.add(const Duration(seconds: 9)));
      log.log('different', now: t0.add(const Duration(seconds: 10)));
      log.flush();
      final text = log.readAll();
      expect('same error'.allMatches(text), hasLength(1));
      expect(text, contains('repeated 2 more time(s)'));
      expect(text, contains('different'));
    });

    test('arch and age labels', () {
      expect(archFromDartVersion('3.5.0 on windows_x64'), 'x64');
      expect(archFromDartVersion('3.5.0 on macos_arm64'), 'arm64');
      expect(archFromDartVersion('nope'), 'unknown');
      final now = DateTime(2026, 12, 28, 12);
      expect(ageLabel(null, now), 'unknown');
      expect(ageLabel(now.subtract(const Duration(seconds: 45)), now), '45s');
      expect(ageLabel(now.subtract(const Duration(minutes: 12)), now), '12m');
    });

    test('pruneCrashLogs keeps newest 10, leaves other files', () async {
      final dir = await Directory.systemTemp.createTemp('diag-prune-');
      addTearDown(() => dir.delete(recursive: true));
      for (var i = 0; i < 13; i++) {
        final f = File('${dir.path}/App-crash-20261228-1200${i.toString().padLeft(2, '0')}.log');
        f.writeAsStringSync('x');
        f.setLastModifiedSync(DateTime(2026, 12, 28, 12, i));
      }
      File('${dir.path}/keep-me.txt').writeAsStringSync('x');
      expect(pruneCrashLogs(dir, 'App-crash-'), 3);
      final left = dir.listSync().whereType<File>().toList();
      expect(left.where((f) => f.path.contains('App-crash-')), hasLength(10));
      expect(File('${dir.path}/keep-me.txt').existsSync(), isTrue);
      expect(
          File('${dir.path}/App-crash-20261228-120012.log').existsSync(),
          isTrue);
      expect(
          File('${dir.path}/App-crash-20261228-120000.log').existsSync(),
          isFalse);
    });
  });

  test('action names sanitize to slugs', () {
    expect(sanitizeActionName('Check for updates!'),
        'check-for-updates');
    expect(sanitizeActionName(r'C:\Users\x\file.pdf'),
        'c-users-x-file-pdf');
    expect(sanitizeActionName(''), 'unknown');
    expect(sanitizeActionName('---'), 'unknown');
  });

  test('action throttle suppresses rapid repeats only', () {
    final t = ActionLogThrottle();
    final now = DateTime(2026, 12, 28, 17);
    expect(t.allow('nav:settings', now), isTrue);
    expect(
        t.allow('nav:settings',
            now.add(const Duration(milliseconds: 500))),
        isFalse);
    expect(t.suppressed, 1);
    expect(
        t.allow('nav:about',
            now.add(const Duration(milliseconds: 600))),
        isTrue);
    expect(
        t.allow('nav:about', now.add(const Duration(seconds: 5))),
        isTrue);
  });

  test('update-loop and exe-missing drop Downloads diagnostics',
      () async {
    final dir = await Directory.systemTemp.createTemp('diag-bundle-');
    addTearDown(() => dir.delete(recursive: true));
    final log = DiagnosticsLog()
      ..init(File('${dir.path}/diag.log'), loggingEnabled: true)
      ..downloadsDir = dir;
    log.log('update-loop suspected: failed_count=2 fp=abc size=1');
    log.log('startup files: core_exists=false exe_missing=true');
    // Delta fallback is a normal path: no bundle.
    log.log('update delta fallback: reason=no-manifest');
    log.flush();
    final names = dir
        .listSync()
        .whereType<File>()
        .map((f) => f.path.split(Platform.pathSeparator).last)
        .toList();
    expect(
        names.where((n) => n.contains('diagnostic-update-loop-')),
        hasLength(1));
    expect(names.where((n) => n.contains('diagnostic-exe-missing-')),
        hasLength(1));
    expect(names.where((n) => n.contains('diagnostic-')), hasLength(2));
  });
}
