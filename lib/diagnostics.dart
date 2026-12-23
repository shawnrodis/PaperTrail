// Diagnostics log for PaperTrail.
//
// One rotating plain-text log in the app-support folder (the same
// folder as the settings file), capped at ~1 MB: when a write
// would push it past the cap, the oldest lines are dropped and
// roughly the newest half is kept. Settings has an on/off toggle
// (default on) plus Copy log / Open log buttons.
//
// What gets logged: startup (version, OS), update check/install
// results, conversion results and errors (file basenames only),
// and Ollama check success/failure and the model name. Never file
// contents, never document text or prompts, never keys or
// credentials.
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

class DiagnosticsLog {
  bool enabled = true;
  File? _file;
  final List<String> _buffer = [];
  int _bufferedBytes = 0;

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

  /// Buffer one line. Never throws, never touches disk unless the
  /// buffer crosses the batch threshold.
  void log(String message) {
    try {
      if (!enabled || _file == null) return;
      final line = formatLogLine(DateTime.now(), message);
      _buffer.add(line);
      _bufferedBytes += line.length + 1;
      if (_buffer.length >= _flushLineThreshold ||
          _bufferedBytes >= _flushByteThreshold) {
        flush();
      }
    } catch (_) {}
  }

  /// Append buffered lines to the file, rotating first if the
  /// write would pass the cap. Synchronous on purpose: callers
  /// flush right before exit(0) for a silent update install, where
  /// an async write might never land. Never throws.
  void flush() {
    try {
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

  /// Whole current log (buffer flushed first), for Copy log.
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
