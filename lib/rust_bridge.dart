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
// thread is never blocked. Progress is polled via pt_progress
// (stage/page/fraction/elapsed/ETA) while conversion runs.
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
typedef _PtRenderPageNative = ffi.Pointer<Utf8> Function(
    ffi.Pointer<Utf8>, ffi.Int32, ffi.Int32);
typedef _PtRenderPageDart = ffi.Pointer<Utf8> Function(
    ffi.Pointer<Utf8>, int, int);
typedef _PtRetryNative = ffi.Pointer<Utf8> Function(
    ffi.Pointer<Utf8>,
    ffi.Pointer<Utf8>,
    ffi.Int32,
    ffi.Pointer<Utf8>,
    ffi.Pointer<Utf8>,
    ffi.Pointer<Utf8>,
    ffi.Pointer<Utf8>);
typedef _PtRetryDart = ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>,
    ffi.Pointer<Utf8>, int, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>,
    ffi.Pointer<Utf8>, ffi.Pointer<Utf8>);
typedef _PtFiveNative = ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>,
    ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>);
typedef _PtFiveDart = ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>,
    ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>);
typedef _PtThreeNative = ffi.Pointer<Utf8> Function(
    ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>);
typedef _PtThreeDart = ffi.Pointer<Utf8> Function(
    ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>);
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

  /// Live progress snapshot (pt_progress), cheap synchronous FFI
  /// call polled by the UI while convert runs in its isolate —
  /// same process, same loaded library, shared Rust state.
  static Map<String, dynamic>? progress() {
    try {
      final lib = _open();
      final fn =
          lib.lookupFunction<_PtVersionNative, _PtVersionDart>('pt_progress');
      return _decode(_readAndFree(lib, fn()));
    } catch (_) {
      return null;
    }
  }

  /// Real Downloads folder via the core's
  /// SHGetKnownFolderPath (Windows). Null when unavailable
  /// (non-Windows / core missing) — caller falls back.
  static String? downloadsDir() {
    try {
      final lib = _open();
      final fn = lib.lookupFunction<
          ffi.Pointer<Utf8> Function(),
          ffi.Pointer<Utf8> Function()>('pt_downloads_dir');
      final result = _decode(_readAndFree(lib, fn()));
      if (result['ok'] == true) {
        final path = result['path'] as String?;
        if (path != null && path.isNotEmpty) return path;
      }
    } catch (_) {}
    return null;
  }

  /// Free bytes on the volume holding [path], via the core
  /// (update preflight). Null when unavailable.
  static int? freeDiskBytes(String path) {
    try {
      final lib = _open();
      final fn = lib.lookupFunction<
          ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>),
          ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>)>(
          'pt_free_disk_bytes');
      final ptr = path.toNativeUtf8();
      try {
        final result = _decode(_readAndFree(lib, fn(ptr)));
        if (result['ok'] == true) {
          return (result['free_bytes'] as num?)?.toInt();
        }
      } finally {
        calloc.free(ptr);
      }
    } catch (_) {}
    return null;
  }

  /// Open a URL via ShellExecuteW in the core (Windows):
  /// no rundll32/cmd child. True when the shell accepted it.
  static bool openUrl(String url) {
    try {
      final lib = _open();
      final fn = lib.lookupFunction<
          ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>),
          ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>)>(
          'pt_open_url');
      final ptr = url.toNativeUtf8();
      try {
        final result = _decode(_readAndFree(lib, fn(ptr)));
        return result['ok'] == true;
      } finally {
        calloc.free(ptr);
      }
    } catch (_) {
      return false;
    }
  }

  /// Foreground-fullscreen probe via user32 in the core
  /// (Windows). False on any failure.
  static bool isFullscreen() {
    try {
      final lib = _open();
      final fn = lib.lookupFunction<
          ffi.Pointer<Utf8> Function(),
          ffi.Pointer<Utf8> Function()>('pt_is_fullscreen');
      final result = _decode(_readAndFree(lib, fn()));
      return result['ok'] == true && result['fullscreen'] == true;
    } catch (_) {
      return false;
    }
  }

  /// Spawn the update helper exe copy with no console
  /// (CREATE_NO_WINDOW). Returns helper pid.
  static int spawnHiddenExe(String program, String arg) {
    final lib = _open();
    final fn = lib.lookupFunction<
        ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>, ffi.Pointer<Utf8>),
        ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>, ffi.Pointer<Utf8>)>(
        'pt_spawn_hidden_exe');
    final p1 = program.toNativeUtf8();
    final p2 = arg.toNativeUtf8();
    try {
      final result = _decode(_readAndFree(lib, fn(p1, p2)));
      if (result['ok'] != true) {
        throw StateError(
            (result['error'] as String?) ?? 'helper spawn failed');
      }
      return (result['pid'] as num?)?.toInt() ?? 0;
    } finally {
      calloc.free(p1);
      calloc.free(p2);
    }
  }

  /// Run a console tool hidden, capturing output. Windows
  /// Dart Process.run flashes a console; this never does.
  /// Returns (exitCode, stdout, stderr, childPid) — the pid
  /// lands in the caller's spawn log line; throws on spawn fail.
  static (int, String, String, int) runHiddenSync(
      String program, List<String> args) {
    final lib = _open();
    final fn = lib.lookupFunction<
        ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>, ffi.Pointer<Utf8>),
        ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>, ffi.Pointer<Utf8>)>(
        'pt_run_hidden');
    final p1 = program.toNativeUtf8();
    final p2 = jsonEncode(args).toNativeUtf8();
    try {
      final result = _decode(_readAndFree(lib, fn(p1, p2)));
      if (result['ok'] != true) {
        throw StateError(
            (result['error'] as String?) ?? 'run hidden failed');
      }
      return ((result['code'] as num?)?.toInt() ?? -1,
          (result['stdout'] as String?) ?? '',
          (result['stderr'] as String?) ?? '',
          (result['pid'] as num?)?.toInt() ?? 0);
    } finally {
      calloc.free(p1);
      calloc.free(p2);
    }
  }

  /// Request cancellation (pt_cancel).
  static void cancel() {
    try {
      final lib = _open();
      lib.lookupFunction<ffi.Void Function(), void Function()>('pt_cancel')();
    } catch (_) {}
  }

  /// Diagnostics context for the core: resolved Downloads
  /// folder (Rust panic crash logs land there), diagnostics
  /// log path (tail joins the self-test zip), app version.
  /// Also installs the core panic hook. Best-effort.
  static void setDiagContext(
      String downloadsDir, String diagLogPath, String appVersion) {
    try {
      final lib = _open();
      final fn = lib.lookupFunction<
          ffi.Void Function(
              ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>),
          void Function(
              ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>)>(
          'pt_set_diag_context');
      final a = downloadsDir.toNativeUtf8();
      final b = diagLogPath.toNativeUtf8();
      final c = appVersion.toNativeUtf8();
      try {
        fn(a, b, c);
      } finally {
        calloc.free(a);
        calloc.free(b);
        calloc.free(c);
      }
    } catch (_) {}
  }

  /// Unload the vision model from Ollama so its VRAM frees
  /// on app close instead of staying resident. Returns the
  /// core's outcome line ("ok http=200 elapsed_ms=N" or the
  /// failure), or null when the core cannot be called.
  static String? unloadModel(String ollamaUrl, String model) {
    try {
      final lib = _open();
      final fn = lib.lookupFunction<
          ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>, ffi.Pointer<Utf8>),
          ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>, ffi.Pointer<Utf8>)>(
          'pt_unload_model');
      final urlPtr = ollamaUrl.toNativeUtf8();
      final modelPtr = model.toNativeUtf8();
      try {
        return _readAndFree(lib, fn(urlPtr, modelPtr));
      } finally {
        calloc.free(urlPtr);
        calloc.free(modelPtr);
      }
    } catch (_) {
      return null;
    }
  }

  /// Unload the staged ONNX sessions so their RAM/VRAM
  /// frees on app close (they stay loaded across pages and
  /// documents while the app runs). Outcome line or null.
  static String? unloadStaged() {
    try {
      final lib = _open();
      final fn = lib.lookupFunction<ffi.Pointer<Utf8> Function(),
          ffi.Pointer<Utf8> Function()>('pt_unload_staged');
      return _readAndFree(lib, fn());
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
    String preset = 'manual',
  }) async {
    final json = await Isolate.run(
        () => _convertIsolate((input, output, ollamaUrl, model, preset)));
    return _decode(json);
  }

  /// Check the local Ollama server and whether [model] is usable
  /// (pt_ollama_check). Returns the decoded JSON result, same
  /// ok/error convention as [convert].
  /// Render one PDF page to PNG (base64 in JSON) for review.
  static Future<Map<String, dynamic>> renderPagePng({
    required String path,
    required int page,
    int dpi = 150,
  }) async {
    final json =
        await Isolate.run(() => _renderPageIsolate((path, page, dpi)));
    return _decode(json);
  }

  /// Auto-retry one page with reviewer flag context; splices the
  /// rebuilt page into [output] in place.
  static Future<Map<String, dynamic>> retryPage({
    required String input,
    required String output,
    required int page,
    required String ollamaUrl,
    required String model,
    required String flagContext,
    String preset = 'manual',
  }) async {
    final json = await Isolate.run(() => _retryIsolate(
        (input, output, page, ollamaUrl, model, flagContext, preset)));
    return _decode(json);
  }

  /// Prior output versions kept for undo.
  static Future<Map<String, dynamic>> listVersions(String output) async {
    final json = await Isolate.run(() => _versionsIsolate(output));
    return _decode(json);
  }

  /// Undo a per-page re-run from the latest prior version.
  static Future<Map<String, dynamic>> undoPage({
    required String output,
    required int page,
  }) async {
    final json = await Isolate.run(() => _undoIsolate((output, page)));
    return _decode(json);
  }

  /// Export a redacted training bundle zip. [specJson] carries
  /// source/output paths, flags, report, and log.
  static Future<Map<String, dynamic>> exportTrainingBundle({
    required String specJson,
    required String zipPath,
  }) async {
    final json =
        await Isolate.run(() => _bundleIsolate((specJson, zipPath)));
    return _decode(json);
  }

  /// Run a regression benchmark manifest of local pairs.
  static Future<Map<String, dynamic>> benchmark({
    required String manifestPath,
    required String ollamaUrl,
    required String model,
  }) async {
    final json = await Isolate.run(
        () => _benchmarkIsolate((manifestPath, ollamaUrl, model)));
    return _decode(json);
  }

  /// In-app synthetic self-test (Quick/Deep learn).
  static Future<Map<String, dynamic>> selfTest({
    required String mode,
    required String ollamaUrl,
    required String model,
    required String outDir,
    int seed = 1,
  }) async {
    final json = await Isolate.run(
        () => _selfTestIsolate((mode, ollamaUrl, model, outDir, seed)));
    return _decode(json);
  }

  /// Last persisted self-test scorecard (partial runs included).
  static Future<Map<String, dynamic>> selfTestLast(String outDir) async {
    final json = await Isolate.run(() => _selfTestLastIsolate(outDir));
    return _decode(json);
  }

  static Future<Map<String, dynamic>> ollamaCheck({
    required String ollamaUrl,
    required String model,
  }) async {
    final json =
        await Isolate.run(() => _ollamaCheckIsolate((ollamaUrl, model)));
    return _decode(json);
  }

  /// Delta update (pt_apply_delta): reconstruct the new
  /// release asset at [outPath] from the cached previous
  /// asset [oldPath] + BSDIFF40 patch [patchPath]. Runs in
  /// an isolate (an ~100 MB reconstruction must not block
  /// the UI). Returns {ok, size, sha256} or {ok:false,
  /// error}; on failure the core removes [outPath], and the
  /// caller verifies size + SHA-256 itself before anything
  /// installs, falling back to the full download.
  static Future<Map<String, dynamic>> applyDelta({
    required String oldPath,
    required String patchPath,
    required String outPath,
  }) async {
    final json = await Isolate.run(
        () => _applyDeltaIsolate((oldPath, patchPath, outPath)));
    return _decode(json);
  }
}

// Top-level isolate entry points (must not be closures: isolate
// arguments and results must be sendable, so these take plain
// string records and return the Rust JSON string).

String _convertIsolate((String, String, String, String, String) args) {
  final (input, output, ollamaUrl, model, preset) = args;
  final lib = RustBridge._open();
  final fn =
      lib.lookupFunction<_PtFiveNative, _PtFiveDart>('pt_convert_ex');
  final ptrs = [input, output, ollamaUrl, model, preset]
      .map((s) => s.toNativeUtf8())
      .toList();
  try {
    return RustBridge._readAndFree(
        lib, fn(ptrs[0], ptrs[1], ptrs[2], ptrs[3], ptrs[4]));
  } finally {
    for (final ptr in ptrs) {
      malloc.free(ptr);
    }
  }
}

String _applyDeltaIsolate((String, String, String) args) {
  final (oldPath, patchPath, outPath) = args;
  final lib = RustBridge._open();
  final fn =
      lib.lookupFunction<_PtThreeNative, _PtThreeDart>('pt_apply_delta');
  final ptrs =
      [oldPath, patchPath, outPath].map((s) => s.toNativeUtf8()).toList();
  try {
    return RustBridge._readAndFree(lib, fn(ptrs[0], ptrs[1], ptrs[2]));
  } finally {
    for (final ptr in ptrs) {
      malloc.free(ptr);
    }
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


String _renderPageIsolate((String, int, int) args) {
  final (path, page, dpi) = args;
  final lib = RustBridge._open();
  final fn = lib.lookupFunction<_PtRenderPageNative, _PtRenderPageDart>(
      'pt_render_page_png');
  final pathPtr = path.toNativeUtf8();
  try {
    return RustBridge._readAndFree(lib, fn(pathPtr, page, dpi));
  } finally {
    malloc.free(pathPtr);
  }
}

String _retryIsolate(
    (String, String, int, String, String, String, String) args) {
  final (input, output, page, url, model, context, preset) = args;
  final lib = RustBridge._open();
  final fn =
      lib.lookupFunction<_PtRetryNative, _PtRetryDart>('pt_retry_page');
  final ptrs = [input, output, url, model, context, preset]
      .map((s) => s.toNativeUtf8())
      .toList();
  try {
    return RustBridge._readAndFree(lib,
        fn(ptrs[0], ptrs[1], page, ptrs[2], ptrs[3], ptrs[4], ptrs[5]));
  } finally {
    for (final ptr in ptrs) {
      malloc.free(ptr);
    }
  }
}

String _bundleIsolate((String, String) args) {
  final (specJson, zipPath) = args;
  final lib = RustBridge._open();
  final fn = lib.lookupFunction<_PtOllamaCheckNative, _PtOllamaCheckDart>(
      'pt_export_training_bundle');
  final specPtr = specJson.toNativeUtf8();
  final zipPtr = zipPath.toNativeUtf8();
  try {
    return RustBridge._readAndFree(lib, fn(specPtr, zipPtr));
  } finally {
    malloc.free(specPtr);
    malloc.free(zipPtr);
  }
}

String _benchmarkIsolate((String, String, String) args) {
  final (manifestPath, url, model) = args;
  final lib = RustBridge._open();
  final fn = lib.lookupFunction<
      ffi.Pointer<Utf8> Function(
          ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>),
      ffi.Pointer<Utf8> Function(
          ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Pointer<Utf8>)>(
      'pt_benchmark');
  final manifestPtr = manifestPath.toNativeUtf8();
  final urlPtr = url.toNativeUtf8();
  final modelPtr = model.toNativeUtf8();
  try {
    return RustBridge._readAndFree(lib, fn(manifestPtr, urlPtr, modelPtr));
  } finally {
    malloc.free(manifestPtr);
    malloc.free(urlPtr);
    malloc.free(modelPtr);
  }
}


String _versionsIsolate(String output) {
  final lib = RustBridge._open();
  final fn = lib.lookupFunction<
      ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>),
      ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>)>('pt_list_versions');
  final ptr = output.toNativeUtf8();
  try {
    return RustBridge._readAndFree(lib, fn(ptr));
  } finally {
    malloc.free(ptr);
  }
}

String _undoIsolate((String, int) args) {
  final (output, page) = args;
  final lib = RustBridge._open();
  final fn2 = lib.lookupFunction<
      ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>, ffi.Int32),
      ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>, int)>('pt_undo_page');
  final ptr = output.toNativeUtf8();
  try {
    return RustBridge._readAndFree(lib, fn2(ptr, page));
  } finally {
    malloc.free(ptr);
  }
}

String _selfTestIsolate((String, String, String, String, int) args) {
  final (mode, url, model, outDir, seed) = args;
  final lib = RustBridge._open();
  final fn = lib.lookupFunction<
      ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>, ffi.Pointer<Utf8>,
          ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, ffi.Int64),
      ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>, ffi.Pointer<Utf8>,
          ffi.Pointer<Utf8>, ffi.Pointer<Utf8>, int)>('pt_self_test');
  final ptrs = [mode, url, model, outDir].map((s) => s.toNativeUtf8()).toList();
  try {
    return RustBridge._readAndFree(
        lib, fn(ptrs[0], ptrs[1], ptrs[2], ptrs[3], seed));
  } finally {
    for (final ptr in ptrs) {
      malloc.free(ptr);
    }
  }
}

String _selfTestLastIsolate(String outDir) {
  final lib = RustBridge._open();
  final fn = lib.lookupFunction<
      ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>),
      ffi.Pointer<Utf8> Function(ffi.Pointer<Utf8>)>('pt_self_test_last');
  final ptr = outDir.toNativeUtf8();
  try {
    return RustBridge._readAndFree(lib, fn(ptr));
  } finally {
    malloc.free(ptr);
  }
}
