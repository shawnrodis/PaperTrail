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
}
