// Rust core bridge (RustDesk-style: Rust logic, Flutter UI).
//
// The facsimile pipeline (Pdfium 300 dpi render, Ollama vision
// layout, crop cleanup, rebuild, verify) lives in the Rust core
// and is exposed as a
// plain C ABI:
//
//   const char* pt_version(void);
//   const char* pt_convert(const char* input, const char* output,
//                          const char* ollama_url, const char* model);
//   const char* pt_ollama_check(const char* ollama_url,
//                               const char* model);
//   void        pt_free_string(const char* s);
//
// pt_convert and pt_ollama_check return a JSON string:
//   pt_convert:      {"ok": true,  "output": "<path>", "pages": n,
//                     "log": ["...", ...]}
//                    {"ok": false, "error": "<message>",
//                     "log": ["...", ...]}
//   pt_ollama_check: {"ok": true,  "models": ["...", ...]}
//                    {"ok": false, "error": "<message>"}
// "log" / "pages" / "models" may be absent; the UI treats them as
// optional. Every returned string is freed with pt_free_string.
//
// This file deliberately uses hand-written C-ABI FFI, not
// flutter_rust_bridge codegen (same choice as File Namer AI):
// codegen output is version-sensitive to the Flutter/Dart
// toolchain, whereas a C ABI cdylib needs only `cargo build` on
// the Actions runner. The Rust library is papertrail_core.dll
// (Windows) / libpapertrail_core.dylib (macOS) /
// libpapertrail_core.so (Linux), copied next to the Flutter exe
// (or into Contents/Frameworks on macOS) by the release workflow.
//
// If the library is missing, these calls throw — they do NOT fall
// back to Dart logic, so a missing Rust build can never silently
// become a pure-Dart app. The one exception is [tryVersion], which
// returns null so the About tab can still render and say so.
//
// Conversion and the Ollama check can block for minutes (local
// vision model), so both run in a background isolate and the UI
// thread is never blocked. There is no progress callback in this
// version: the UI shows an indeterminate progress state and then
// the log lines the core returns.
//
// Ollama *setup* (detect/install/start/pull with progress) is
// deliberately NOT here: the UI does it in Dart over http to the
// local Ollama URL (see _checkOllama/_pullModel in main.dart), so
// setup works even when this core library is missing.
// pt_ollama_check remains the core's own preflight for convert.

import 'dart:convert';
import 'dart:ffi' as ffi;
import 'dart:io';
import 'dart:isolate';

import 'package:ffi/ffi.dart';

typedef _PtVersionNative = ffi.Pointer<Utf8> Function();
typedef _PtVersionDart = ffi.Pointer<Utf8> Function();
typedef _PtConvertNative = ffi.Pointer<Utf8> Function(
    ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>);
typedef _PtConvertDart = ffi.Pointer<Utf8> Function(
    ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>);
typedef _PtOllamaCheckNative = ffi.Pointer<Utf8> Function(
    ffi.Pointer<Utf8>, ffi.Pointer<Utf8>);
typedef _PtOllamaCheckDart = ffi.Pointer<Utf8> Function(
    ffi.Pointer<Utf8>, ffi.Pointer<Utf8>);
typedef _PtFreeNative = ffi.Void Function(ffi.Pointer<Utf8>);
typedef _PtFreeDart = void Function(ffi.Pointer<Utf8>);

class RustBridge {
  static ffi.DynamicLibrary _open() {
    if (Platform.isWindows) {
      return ffi.DynamicLibrary.open('papertrail_core.dll');
    }
    if (Platform.isMacOS) {
      // A bare dlopen name is not reliably resolved from inside a
      // macOS .app bundle, so try the bundle's Frameworks folder
      // first (…/Contents/Frameworks/libpapertrail_core.dylib, next
      // to …/Contents/MacOS/<exe>) and fall back to the bare name.
      try {
        final exe = Platform.resolvedExecutable;
        const marker = '/Contents/MacOS/';
        final idx = exe.indexOf(marker);
        if (idx >= 0) {
          final fw =
              '${exe.substring(0, idx)}/Contents/Frameworks/libpapertrail_core.dylib';
          if (File(fw).existsSync()) {
            return ffi.DynamicLibrary.open(fw);
          }
        }
      } catch (_) {}
      return ffi.DynamicLibrary.open('libpapertrail_core.dylib');
    }
    return ffi.DynamicLibrary.open('libpapertrail_core.so');
  }

  static String _readAndFree(ffi.DynamicLibrary lib, ffi.Pointer<Utf8> ptr) {
    if (ptr == ffi.nullptr) {
      throw StateError('Rust core returned a null string');
    }
    final result = ptr.toDartString();
    final free =
        lib.lookupFunction<_PtFreeNative, _PtFreeDart>('pt_free_string');
    free(ptr);
    return result;
  }

  static Map<String, dynamic> _decode(String s) {
    final decoded = jsonDecode(s);
    if (decoded is Map<String, dynamic>) return decoded;
    throw StateError('Rust core returned unexpected JSON: $s');
  }

  /// Rust core version string (pt_version). Throws when the core
  /// library is missing or does not export the symbol.
  static String version() {
    final lib = _open();
    final fn =
        lib.lookupFunction<_PtVersionNative, _PtVersionDart>('pt_version');
    return _readAndFree(lib, fn());
  }

  /// [version], or null when the core cannot be loaded — for the
  /// About tab, which must render either way and say which.
  static String? tryVersion() {
    try {
      return version();
    } catch (_) {
      return null;
    }
  }

  /// Convert one scanned PDF to a rebuilt native-looking PDF via
  /// the Rust core (pt_convert). Returns the decoded JSON result;
  /// a conversion failure reported by the core comes back as
  /// {"ok": false, "error": ...} rather than throwing, so the UI
  /// can still show the core's log lines. Throws only when the
  /// core cannot be loaded/called or returns invalid JSON.
  static Future<Map<String, dynamic>> convert({
    required String input,
    required String output,
    required String ollamaUrl,
    required String model,
  }) async {
    final json =
        await Isolate.run(() => _convertIsolate((input, output, ollamaUrl, model)));
    return _decode(json);
  }

  /// Check the local Ollama server and whether [model] is usable
  /// (pt_ollama_check). Returns the decoded JSON result, same
  /// ok/error convention as [convert].
  static Future<Map<String, dynamic>> ollamaCheck({
    required String ollamaUrl,
    required String model,
  }) async {
    final json =
        await Isolate.run(() => _ollamaCheckIsolate((ollamaUrl, model)));
    return _decode(json);
  }
}

// Top-level isolate entry points (must not be closures: isolate
// arguments and results must be sendable, so these take plain
// string records and return the Rust JSON string).

String _convertIsolate((String, String, String, String) args) {
  final (input, output, ollamaUrl, model) = args;
  final lib = RustBridge._open();
  final fn =
      lib.lookupFunction<_PtConvertNative, _PtConvertDart>('pt_convert');
  final inputPtr = input.toNativeUtf8();
  final outputPtr = output.toNativeUtf8();
  final urlPtr = ollamaUrl.toNativeUtf8();
  final modelPtr = model.toNativeUtf8();
  try {
    return RustBridge._readAndFree(
        lib, fn(inputPtr, outputPtr, urlPtr, modelPtr));
  } finally {
    malloc.free(inputPtr);
    malloc.free(outputPtr);
    malloc.free(urlPtr);
    malloc.free(modelPtr);
  }
}

String _ollamaCheckIsolate((String, String) args) {
  final (ollamaUrl, model) = args;
  final lib = RustBridge._open();
  final fn = lib.lookupFunction<_PtOllamaCheckNative, _PtOllamaCheckDart>(
      'pt_ollama_check');
  final urlPtr = ollamaUrl.toNativeUtf8();
  final modelPtr = model.toNativeUtf8();
  try {
    return RustBridge._readAndFree(lib, fn(urlPtr, modelPtr));
  } finally {
    malloc.free(urlPtr);
    malloc.free(modelPtr);
  }
}
