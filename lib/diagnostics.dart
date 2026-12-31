// Diagnostics log for PaperTrail.
//
// One rotating plain-text log in the app-support folder (the same
// folder as the settings file), capped at ~1 MB: when a write
// would push it past the cap, the oldest lines are dropped and
// roughly the newest half is kept. Settings has an on/off toggle
// (default on) plus Copy log / Open log / Send log buttons.
//
// What gets logged: startup (version, OS, environment), update
// check/install results, conversion results and errors (file
// basenames only), Ollama check success/failure and the model
// name, lifecycle/display changes, and crash-log notices.
// Absolute paths are redacted to <path> on the way in. Never
// file contents, never document text or prompts, never keys
// or credentials.
//
// Crashes (Flutter errors and Rust core panics) also write a
// timestamped PaperTrail-crash-<timestamp>.log to the real
// Downloads folder — see CrashLogWriter below and crash.rs in
// the core. Same rules: counts/metrics only, paths redacted.
//
// Logging must never break conversion (or anything else): every
// operation here swallows its own errors, lines are buffered in
// memory and appended in batches (no per-file disk flush), and a
// failed log write is simply dropped.

import 'dart:convert';
import 'dart:io';

/// Hard cap for the log file (~1 MB).
const int diagnosticsMaxBytes = 1024 * 1024;

/// Keep only the newest whole lines of [content] that fit in
/// [maxBytes] (UTF-8). A single line longer than the cap is
/// truncated from the front. Pure, so rotation is unit-testable.
String trimLogToCap(String content, int maxBytes) {
  if (utf8.encode(content).length <= maxBytes) return content;
  final lines = content.split('\n');
  final kept = <String>[];
  var used = 0;
  for (var i = lines.length - 1; i >= 0; i--) {
    final lineBytes = utf8.encode(lines[i]).length + 1; // + newline
    if (used + lineBytes > maxBytes) break;
    kept.add(lines[i]);
    used += lineBytes;
  }
  if (kept.isEmpty) {
    // One enormous line: keep its tail.
    var tail = content;
    while (utf8.encode(tail).length > maxBytes && tail.isNotEmpty) {
      tail = tail.substring(tail.length ~/ 4 + 1);
    }
    return tail;
  }
  return kept.reversed.join('\n');
}

/// One log line: timestamp + message, flattened to a single line
/// so a stray newline in an error message cannot forge entries.
String formatLogLine(DateTime when, String message) {
  final flat = message.replaceAll(RegExp(r'\s*\n\s*'), ' ').trim();
  return '${when.toIso8601String()} $flat';
}

/// Redact absolute local paths from a log line: Windows drive
/// and UNC paths, unix home/system paths become <path> (the
/// file basename is kept when the last segment looks like a
/// file name). URLs are untouched. Pure, unit-testable.
String redactLogPaths(String message) {
  String keepBase(String path) {
    final seg = path.split(RegExp(r'[\\/]')).last;
    final clean = seg.replaceAll(RegExp(r'[^A-Za-z0-9._-]'), '');
    return clean.contains('.') && clean.length > 1
        ? '<path>/$clean'
        : '<path>';
  }

  var out = message.replaceAllMapped(
    RegExp(r'''(^|[\s"'(=])([A-Za-z]:[\\/][^\s"']*)'''),
    (m) => '${m.group(1)}${keepBase(m.group(2)!)}',
  );
  out = out.replaceAllMapped(
    RegExp(r'''(^|[\s"'(=])(\\\\[^\s"']+)'''),
    (m) => '${m.group(1)}${keepBase(m.group(2)!)}',
  );
  out = out.replaceAllMapped(
    RegExp(
        r'''(^|[\s"'(=])(/(?:home|Users|var/folders|tmp|opt/homebrew)/[^\s"']*)'''),
    (m) => '${m.group(1)}${keepBase(m.group(2)!)}',
  );
  return out;
}


/// Sanitize one spawn argument for the log: paths keep only
/// their basename, URLs and scripts collapse to a marker,
/// secret-shaped values are redacted, long values truncate.
/// Pure, unit-testable.
String sanitizeSpawnArg(String arg) {
  var a = arg.trim();
  if (a.isEmpty) return "''";
  final lower = a.toLowerCase();
  if (lower.startsWith('http://') || lower.startsWith('https://')) {
    return '<url>';
  }
  if (RegExp(r'(password|passwd|token|secret|api[_-]?key|authorization)',
          caseSensitive: false)
      .hasMatch(a)) {
    return '<redacted>';
  }
  // key=value / key:path forms: sanitize the value half.
  final eq = a.indexOf('=');
  if (eq > 0 && !a.substring(0, eq).contains(RegExp(r'[\\\s]'))) {
    return '${a.substring(0, eq + 1)}${sanitizeSpawnArg(a.substring(eq + 1))}';
  }
  if (a.contains('\n') || a.length > 120) {
    return '<script len=${a.length}>';
  }
  if (a.contains('\\') || a.contains('/')) {
    final base = a.split(RegExp(r'[\\/]')).last;
    final clean = base.replaceAll(RegExp(r'[^A-Za-z0-9._+@-]'), '');
    return clean.isEmpty ? '<path>' : '<path>/$clean';
  }
  return a.replaceAll(RegExp(r'\s+'), '_');
}

/// One spawn log line naming app, child pid, parent pid, exe
/// basename, sanitized args, creation flags/mode, and the
/// trigger (parent context) — enough to pin a stray console
/// window to the exact spawn that made it. The diagnostics
/// timestamp prefixes it when logged. Pure, unit-testable.
String spawnLogLine({
  required String app,
  required int? childPid,
  required int parentPid,
  required String exe,
  required List<String> args,
  required String flags,
  required String trigger,
}) {
  final base = exe.split(RegExp(r'[\\/]')).last;
  final cleanBase =
      base.replaceAll(RegExp(r'[^A-Za-z0-9._+@-]'), '');
  final shownArgs = args.map(sanitizeSpawnArg).join(' ');
  return 'spawn app=$app pid=${childPid ?? 'unknown'} '
      'parent_pid=$parentPid exe=${cleanBase.isEmpty ? '<exe>' : cleanBase} '
      'args=[$shownArgs] flags=$flags trigger=$trigger';
}

/// Last [maxLines] lines of [text], capped at [maxBytes]
/// characters from the end. Pure, unit-testable.
String logTail(String text, {int maxLines = 200, int maxBytes = 32768}) {
  var t = text;
  if (t.length > maxBytes) {
    t = t.substring(t.length - maxBytes);
    final nl = t.indexOf('\n');
    if (nl >= 0) t = t.substring(nl + 1);
  }
  final lines = t.split('\n');
  if (lines.length > maxLines) {
    return lines.sublist(lines.length - maxLines).join('\n');
  }
  return t;
}

/// Local timestamp for crash filenames: 20261227-013845.
String crashStamp(DateTime when) {
  String two(int v) => v.toString().padLeft(2, '0');
  return '${when.year}${two(when.month)}${two(when.day)}-'
      '${two(when.hour)}${two(when.minute)}${two(when.second)}';
}

/// Writes crash logs to Downloads: one file per distinct
/// crash, never overwriting an existing file, capped per
/// process so an error loop cannot flood the folder.
class CrashLogWriter {
  CrashLogWriter(this.dir);

  /// Prune old crash logs now (startup), keeping the newest
  /// [maxFiles]. Returns how many were removed.
  int prune() => pruneCrashLogs(dir, 'PaperTrail-crash-', keep: maxFiles);
  final Directory dir;
  static const int maxFiles = 10;
  final Set<String> _seen = {};
  int _written = 0;

  /// Write [content] unless this crash (by [key]) was already
  /// written or the cap is hit. Returns the file basename.
  /// Never throws.
  String? write(String key, String content, {DateTime? when}) {
    try {
      if (_written >= maxFiles || !_seen.add(key)) return null;
      dir.createSync(recursive: true);
      final stamp = crashStamp(when ?? DateTime.now());
      for (var n = 1; n <= 100; n++) {
        final name = n == 1
            ? 'PaperTrail-crash-$stamp-$pid.log'
            : 'PaperTrail-crash-$stamp-$pid-$n.log';
        final file = File('${dir.path}${Platform.pathSeparator}$name');
        if (file.existsSync()) continue;
        file.writeAsStringSync(content, flush: true);
        _written++;
        // Cross-launch cap: newest ~10 crash logs in Downloads,
        // including ones earlier runs / the Rust core wrote.
        pruneCrashLogs(dir, 'PaperTrail-crash-', keep: maxFiles);
        return name;
      }
      return null;
    } catch (_) {
      return null;
    }
  }
}

class DiagnosticsLog {
  bool enabled = true;
  File? _file;

  /// Real Downloads known folder, set by the app: quarantine-
  /// suspected / blocked / update-failure lines drop a
  /// timestamped PaperTrail-diagnostic-*.log copy there for
  /// upload (deduped per reason per session, newest 10 kept).
  Directory? downloadsDir;

  /// Supplies the one-line health summary for copied/shared
  /// logs (set by the UI, which owns version/uptime/update
  /// status). Null in tests: a generic line is used.
  String Function()? healthLineProvider;

  String healthSummary() {
    try {
      final line = healthLineProvider?.call().trim() ?? '';
      if (line.isNotEmpty) return line;
    } catch (_) {}
    return healthLine(
      app: 'PaperTrail',
      version: 'unknown',
      build: 'unknown',
      os: Platform.operatingSystem,
      uptimeSecs: 0,
      updateStatus: '',
    );
  }
  final Set<String> _downloadsDiagSeen = {};
  final List<String> _buffer = [];
  int _bufferedBytes = 0;
  // Repeat throttle: the identical line again within 60s is
  // suppressed and counted; the next different line (or a
  // flush) first emits one summary, so a repeating error or
  // heartbeat cannot flood the log or rotate real history out.
  String? _lastMessage;
  DateTime? _lastMessageAt;
  int _suppressedRepeats = 0;

  // Flush once the buffer is worth a disk write; callers also
  // flush explicitly at batch ends and before quitting for an
  // update install.
  static const int _flushLineThreshold = 32;
  static const int _flushByteThreshold = 16 * 1024;

  String get path => _file?.path ?? '';

  /// Point the log at [file] and set the on/off state. Safe to
  /// call again. Never throws.
  void init(File file, {required bool loggingEnabled}) {
    try {
      _file = file;
      enabled = loggingEnabled;
      if (!enabled) {
        _buffer.clear();
        _bufferedBytes = 0;
      } else {
        // Lines logged before init (early startup errors)
        // were buffered; land them now.
        flush();
      }
    } catch (_) {}
  }

  void setEnabled(bool value) {
    try {
      if (!value && enabled) {
        // Leave a marker so a copied log explains the gap, then stop.
        log('diagnostics logging turned off');
        flush();
      }
      enabled = value;
      if (!enabled) {
        _buffer.clear();
        _bufferedBytes = 0;
      } else {
        log('diagnostics logging turned on');
        flush();
      }
    } catch (_) {}
  }

  void _bufferLine(String line) {
    if (_file == null) {
      if (_buffer.length < 64) _buffer.add(line);
      return;
    }
    _buffer.add(line);
    _bufferedBytes += line.length + 1;
  }

  void _emitSuppressedSummary(DateTime at) {
    if (_suppressedRepeats == 0) return;
    final n = _suppressedRepeats;
    _suppressedRepeats = 0;
    _bufferLine(formatLogLine(at,
        '(previous line repeated $n more time(s) within 60s, suppressed)'));
  }

  /// Buffer one line. Never throws, never touches disk unless the
  /// buffer crosses the batch threshold. Identical repeats
  /// inside 60s are throttled (see fields above). [now] is
  /// injectable for tests.
  void log(String message, {DateTime? now}) {
    try {
      if (!enabled) return;
      final at = now ?? DateTime.now();
      final clean = redactLogPaths(message);
      if (clean == _lastMessage &&
          _lastMessageAt != null &&
          at.difference(_lastMessageAt!) <
              const Duration(seconds: 60)) {
        _suppressedRepeats++;
        return;
      }
      _emitSuppressedSummary(at);
      _lastMessage = clean;
      _lastMessageAt = at;
      _bufferLine(formatLogLine(at, clean));
      if (_file != null &&
          (_buffer.length >= _flushLineThreshold ||
              _bufferedBytes >= _flushByteThreshold)) {
        flush();
      }
      // Downloads bundle triggers (one per reason per
      // session, newest 10 kept): quarantine/blocked spawns,
      // update/install failure, a suspected update loop
      // (same fingerprint failing to land repeatedly), and a
      // missing exe/helper/core at startup. Delta fallback
      // alone is NOT a trigger — it is a normal, logged path
      // to the full download.
      final reason = clean.contains('update-loop suspected')
          ? 'update-loop'
          : clean.contains('exe_missing=true')
              ? 'exe-missing'
              : clean.contains('quarantine_suspected=true')
                  ? 'quarantine-suspected'
                  : clean.contains('blocked_suspected=true')
                      ? 'blocked-spawn'
                      : (clean.contains('update failed') ||
                              clean.contains('install failed'))
                          ? 'update-failure'
                          : null;
      if (reason != null) writeDownloadsDiagnostic(reason, clean);
    } catch (_) {}
  }

  /// Append buffered lines to the file, rotating first if the
  /// write would pass the cap. Synchronous on purpose: callers
  /// flush right before exit(0) for a silent update install, where
  /// an async write might never land. Never throws.
  void flush() {
    try {
      _emitSuppressedSummary(DateTime.now());
      final file = _file;
      if (file == null || _buffer.isEmpty) return;
      final chunk = '${_buffer.join('\n')}\n';
      _buffer.clear();
      _bufferedBytes = 0;
      file.parent.createSync(recursive: true);
      var existing = '';
      if (file.existsSync()) {
        final size = file.lengthSync();
        if (size + utf8.encode(chunk).length > diagnosticsMaxBytes) {
          // Rotate: keep roughly the newest half, then append.
          existing = trimLogToCap(
              file.readAsStringSync(), diagnosticsMaxBytes ~/ 2);
          if (existing.isNotEmpty && !existing.endsWith('\n')) {
            existing = '$existing\n';
          }
          file.writeAsStringSync(
              trimLogToCap('$existing$chunk', diagnosticsMaxBytes));
          return;
        }
      }
      file.writeAsStringSync(chunk, mode: FileMode.append);
    } catch (_) {
      // A log that cannot be written must never break the app.
      _buffer.clear();
      _bufferedBytes = 0;
    }
  }

  /// Timestamped diagnostic copy in Downloads (sanitized
  /// tail). One per reason per session unless [manual];
  /// newest 10 kept. Returns the basename. Never throws.
  String? writeDownloadsDiagnostic(String reason, String trigger,
      {bool manual = false}) {
    try {
      final dir = downloadsDir;
      if (dir == null) return null;
      if (!manual && !_downloadsDiagSeen.add(reason)) return null;
      flush();
      dir.createSync(recursive: true);
      final stamp = crashStamp(DateTime.now());
      final name = 'PaperTrail-diagnostic-$reason-$stamp.log';
      final file =
          File('${dir.path}${Platform.pathSeparator}$name');
      file.writeAsStringSync(
          '${healthSummary()}\n'
          'PaperTrail diagnostic ($reason)\n'
          'trigger: ${redactLogPaths(trigger)}\n\n'
          '${copyText(includeHealth: false)}\n',
          flush: true);
      pruneCrashLogs(dir, 'PaperTrail-diagnostic-', keep: 10);
      return name;
    } catch (_) {
      return null;
    }
  }

  /// Recent log tail for crash reports. Never throws.
  String tail({int maxLines = 200}) => logTail(readAll(), maxLines: maxLines);

  /// Newest ~24k chars for Copy log, whole lines, with a
  /// copied-at header. Copying the whole log put the newest
  /// lines at the tail, where paste targets truncate — every
  /// paste showed the oldest head (same bug Companion had).
  String copyText({bool includeHealth = true}) {
    final health = includeHealth ? healthSummary() : '';
    final all = readAll();
    if (all.isEmpty) {
      return '${health.isEmpty ? '' : '$health\n'}'
          'PaperTrail diagnostics (copied '
          '${DateTime.now().toIso8601String()}, newest 0 of 0 '
          'lines)\n(log was empty — diagnostics logging may '
          'be off)';
    }
    final lines = all.split('\n');
    // Reserve room for the health line + header inside the
    // 24k budget (widest counts), so the paste cap holds.
    final reserve = health.length +
        'PaperTrail diagnostics (copied '
                '${DateTime.now().toIso8601String()}, newest '
                '${lines.length} of ${lines.length} lines)'
            .length +
        2;
    final budget = 24000 - reserve;
    var start = lines.length;
    var chars = 0;
    while (start > 0 && chars + lines[start - 1].length + 1 <= budget) {
      start--;
      chars += lines[start].length + 1;
    }
    final kept = lines.length - start;
    return '${health.isEmpty ? '' : '$health\n'}'
        'PaperTrail diagnostics (copied '
        '${DateTime.now().toIso8601String()}, newest $kept of '
        '${lines.length} lines)\n${lines.sublist(start).join('\n')}';
  }

  /// Whole current log (buffer flushed first).
  /// Returns '' when there is nothing yet. Never throws.
  String readAll() {
    try {
      flush();
      final file = _file;
      if (file == null || !file.existsSync()) return '';
      return file.readAsStringSync();
    } catch (_) {
      return '';
    }
  }
}


/// Architecture from [Platform.version] (for example
/// "... on windows_x64"): x64, arm64, ia32, or unknown. Pure.
String archFromDartVersion(String version) {
  final m = RegExp(r'on\s+[a-z]+_([a-z0-9]+)').firstMatch(version);
  return m == null ? 'unknown' : m.group(1)!;
}

/// Short age for log lines: 45s, 12m, 3.5h, or unknown when
/// there is no timestamp yet (never a fake zero). Pure.
String ageLabel(DateTime? then, DateTime now) {
  if (then == null) return 'unknown';
  final s = now.difference(then).inSeconds;
  if (s < 0) return '0s';
  if (s < 120) return '${s}s';
  if (s < 7200) return '${s ~/ 60}m';
  return '${(s / 3600).toStringAsFixed(1)}h';
}

/// Keep only the newest [keep] crash logs (by modified time)
/// in [dir] whose names start with [prefix]; older ones are
/// deleted. Cross-launch pruning: crash files from earlier
/// runs (Dart or Rust core, same prefix) count too, so
/// Downloads cannot accumulate them forever. Returns how
/// many were removed. Never throws.
int pruneCrashLogs(Directory dir, String prefix, {int keep = 10}) {
  try {
    if (!dir.existsSync()) return 0;
    final files = dir
        .listSync()
        .whereType<File>()
        .where((f) {
          final name = f.path.split(Platform.pathSeparator).last;
          return name.startsWith(prefix) && name.endsWith('.log');
        })
        .toList();
    files.sort((a, b) =>
        b.statSync().modified.compareTo(a.statSync().modified));
    var removed = 0;
    for (final f in files.skip(keep)) {
      try {
        f.deleteSync();
        removed++;
      } catch (_) {}
    }
    return removed;
  } catch (_) {
    return 0;
  }
}

/// Sanitize a navigation/action name for the log: lowercase
/// slug, no paths, URLs, or free text. Pure.
String sanitizeActionName(String name) {
  final slug = name
      .toLowerCase()
      .replaceAll(RegExp(r'[^a-z0-9]+'), '-')
      .replaceAll(RegExp(r'^-+|-+$'), '');
  return slug.isEmpty ? 'unknown' : slug;
}

/// Throttle for navigation/action lines: the same action
/// again inside [window] is suppressed (a held button or a
/// tab swipe must not flood the log); a different action or
/// a later repeat logs. Pure, clock injectable.
class ActionLogThrottle {
  ActionLogThrottle({this.window = const Duration(seconds: 2)});
  final Duration window;
  String? _last;
  DateTime? _lastAt;
  int suppressed = 0;

  bool allow(String action, DateTime now) {
    if (action == _last &&
        _lastAt != null &&
        now.difference(_lastAt!) < window) {
      suppressed++;
      return false;
    }
    _last = action;
    _lastAt = now;
    return true;
  }
}

// ---- Instrumentation helpers ----

/// Short form of an update asset fingerprint
/// (`name|size|updated|sha256:digest`) for log lines: enough
/// to tell two patched builds apart without the full digest.
String shortFingerprint(String fingerprint) {
  if (fingerprint.isEmpty) return 'fp=none';
  final parts = fingerprint.split('|');
  var digest = parts.last;
  if (digest.startsWith('sha256:')) digest = digest.substring(7);
  final size = parts.length > 1 ? parts[1] : '?';
  final short = digest.length > 12 ? digest.substring(0, 12) : digest;
  return 'fp=$short size=$size';
}

/// Structured error code for log lines: runtime type plus the
/// OS/HTTP code when the error carries one, so failures can
/// be told apart without parsing message text.
String errorCodeOf(Object e) {
  final type = e.runtimeType.toString();
  try {
    if (e is FileSystemException && e.osError != null) {
      return '$type os_error=${e.osError!.errorCode}';
    }
    if (e is SocketException && e.osError != null) {
      return '$type os_error=${e.osError!.errorCode}';
    }
    if (e is HttpException) return '$type http';
    // PlatformException and friends expose a `code` getter;
    // diagnostics.dart stays Flutter-free, so read it loosely.
    final code = (e as dynamic).code;
    if (code != null) return '$type code=$code';
  } catch (_) {}
  return type;
}


// ---- Health summary / update preflight / stall watchdog ----

/// One-line health summary: first line of every copied or
/// shared log (Copy log, Send log, Downloads diagnostic,
/// crash log), so a paste that loses its tail still
/// identifies the app, build, OS, uptime, and updater state.
/// Pure.
String healthLine({
  required String app,
  required String version,
  required String build,
  required String os,
  required int uptimeSecs,
  required String updateStatus,
}) {
  final cleanApp = app.replaceAll(RegExp(r'\s+'), '');
  var update = updateStatus.trim().replaceAll(RegExp(r'\s+'), ' ');
  if (update.isEmpty) update = 'not checked';
  if (update.length > 140) update = update.substring(0, 140);
  final cleanOs = os.replaceAll(RegExp(r'\s+'), ' ').trim();
  return 'health: app=$cleanApp version=v$version build=$build '
      'os=$cleanOs uptime=${uptimeSecs}s update=$update';
}

/// Clock skew in seconds (local minus GitHub) from an HTTP
/// Date header, or null when unparseable. Logging only: a
/// skewed clock never blocks an update. Pure given [nowUtc].
int? clockSkewSeconds(String? dateHeader, DateTime nowUtc) {
  if (dateHeader == null || dateHeader.trim().isEmpty) return null;
  try {
    final server = HttpDate.parse(dateHeader.trim());
    return nowUtc.difference(server).inSeconds;
  } catch (_) {
    return null;
  }
}

/// Bytes an update wants free before it starts: the download
/// plus the installed copy, with headroom. Pure.
int updateNeededBytes(int assetSize) {
  final doubled = assetSize * 2;
  final padded = assetSize + 64 * 1024 * 1024;
  return doubled > padded ? doubled : padded;
}

/// Preflight log line (pure): free disk on the update volume
/// and clock skew vs GitHub, warning on either problem.
/// Warnings only — nothing here blocks the update.
String updatePreflightLine({
  required int? freeBytes,
  required int neededBytes,
  required int? skewSecs,
}) {
  final String disk;
  if (freeBytes == null) {
    disk = 'free_disk_bytes=unknown needed_bytes=$neededBytes '
        'disk=unknown';
  } else if (freeBytes >= neededBytes) {
    disk = 'free_disk_bytes=$freeBytes '
        'needed_bytes=$neededBytes disk=ok';
  } else {
    disk = 'free_disk_bytes=$freeBytes '
        'needed_bytes=$neededBytes WARNING: insufficient free '
        'disk space for update';
  }
  final String clock;
  if (skewSecs == null) {
    clock = 'clock_skew_s=unknown clock=unknown';
  } else if (skewSecs.abs() > 300) {
    clock = 'clock_skew_s=${skewSecs >= 0 ? '+' : ''}$skewSecs '
        'WARNING: clock skew vs GitHub exceeds 5min '
        '(logging only, update continues)';
  } else {
    clock = 'clock_skew_s=${skewSecs >= 0 ? '+' : ''}$skewSecs '
        'clock=ok';
  }
  return 'update preflight: $disk $clock';
}

/// UI freeze watchdog: a heartbeat gap over 2s logs once;
/// further stalls inside 60s are counted, not repeated, and
/// the count rides the next logged stall. Pure decision —
/// the caller owns the timer and the logging.
class StallWatchdog {
  DateTime? _lastLoggedAt;
  int _suppressed = 0;

  String? observe(Duration gap, DateTime now) {
    if (gap <= const Duration(seconds: 2)) return null;
    final last = _lastLoggedAt;
    if (last != null &&
        now.difference(last) < const Duration(seconds: 60)) {
      _suppressed++;
      return null;
    }
    _lastLoggedAt = now;
    final suppressed = _suppressed;
    _suppressed = 0;
    final secs = (gap.inMilliseconds / 1000).toStringAsFixed(1);
    return 'WARNING: ui stall: heartbeat gap ${secs}s (>2s'
        '${suppressed > 0 ? '; $suppressed more stall(s) in the last minute suppressed' : ''}'
        '; sleep/wake or a frozen UI)';
  }
}

// ---- Send log (prefilled GitHub issue) ----
//
// "Send log" opens this app's own GitHub repo issue form in
// the browser, prefilled with the recent log tail. Nothing is
// sent by the app: no token, no API call — the user reads the
// prefilled text, edits it, and submits (or closes the tab).
// The tail is redacted again here and truncated so the whole
// URL stays well under browser/GitHub limits.

/// Hard cap for the prefilled issue URL.
const int sendLogUrlMax = 7000;
const int _sendLogMaxLines = 120;

/// Extra redaction for a public issue, on top of the log's
/// own write-time redaction: absolute paths collapse to
/// <path> (basename kept), emails, non-localhost IPs, and
/// token-shaped strings are removed, backticks (which would
/// break the issue body's code fence) become quotes.
String redactForIssue(String text) {
  String keepBase(String path) {
    final seg = path.split(RegExp(r'[\\/]')).last;
    final clean = seg.replaceAll(RegExp(r'[^A-Za-z0-9._-]'), '');
    return clean.contains('.') && clean.length > 1
        ? '<path>/$clean'
        : '<path>';
  }

  var out = text;
  out = out.replaceAllMapped(
    RegExp(r'''(^|[\s"'(=])([A-Za-z]:[\\/][^\s"']*)'''),
    (m) => '${m.group(1)}${keepBase(m.group(2)!)}',
  );
  out = out.replaceAllMapped(
    RegExp(r'''(^|[\s"'(=])(\\\\[^\s"']+)'''),
    (m) => '${m.group(1)}${keepBase(m.group(2)!)}',
  );
  out = out.replaceAllMapped(
    RegExp(
        r'''(^|[\s"'(=])(/(?:home|Users|var/folders|tmp|opt/homebrew)/[^\s"']*)'''),
    (m) => '${m.group(1)}${keepBase(m.group(2)!)}',
  );
  out = out.replaceAll(
      RegExp(r'[\w.+-]+@[\w-]+\.[\w.-]+'), '<email>');
  out = out.replaceAllMapped(
    RegExp(r'\b(?:\d{1,3}\.){3}\d{1,3}\b'),
    (m) => m.group(0) == '127.0.0.1' ? m.group(0)! : '<ip>',
  );
  out = out.replaceAll(
      RegExp(r'\b(?:ghp_|gho_|ghu_|ghs_|ghr_|github_pat_|sk-|xoxb-|xoxp-)[\w.-]+'),
      '<redacted>');
  return out.replaceAll('`', "'");
}

/// Prefilled new-issue URL for [repo] ("owner/name") carrying
/// the redacted, truncated tail of [logText]. Pure.
String buildSendLogIssueUrl({
  required String repo,
  required String appName,
  required String version,
  required String os,
  required String logText,
  String health = '',
}) {
  final redacted = redactForIssue(logText);
  final lines = redacted.split('\n');
  final start =
      lines.length > _sendLogMaxLines ? lines.length - _sendLogMaxLines : 0;
  var tail = lines.sublist(start).join('\n');
  if (tail.trim().isEmpty) {
    tail = '(log was empty — diagnostics logging may be off)';
  }
  final note = start > 0
      ? ' (last ${lines.length - start} of ${lines.length} lines)'
      : '';
  final title = 'Bug report ($appName v$version)';
  while (true) {
    final body = '${health.isEmpty ? '' : '$health\n'}'
        'Describe what happened:\n\n\n---\n'
        'App: $appName v$version ($os)\n'
        'Diagnostics log$note, redacted and truncated to fit '
        'this form. Please review it before submitting and '
        'delete anything you do not want to share.\n\n'
        '```\n$tail\n```\n';
    final url = 'https://github.com/$repo/issues/new'
        '?title=${Uri.encodeQueryComponent(title)}'
        '&body=${Uri.encodeQueryComponent(body)}';
    if (url.length <= sendLogUrlMax) return url;
    final nl = tail.indexOf('\n', tail.length ~/ 2);
    tail = nl >= 0
        ? '(truncated)\n${tail.substring(nl + 1)}'
        : '(log truncated to fit)';
  }
}
