// PaperTrail — Flutter UI, Rust core (RustDesk-style).
//
// Rebuilds scanned documents — manuals, forms, letters, reports,
// books, anything scanned — into native-looking PDFs: real
// selectable text, clean vector rules/boxes, and cleaned crops
// for diagrams and photos, instead of a blurry page scan with a
// hidden OCR layer. The conversion pipeline itself (Pdfium 300 dpi
// render, Ollama vision layout, cleanup, rebuild, verify) lives
// in the Rust core and is
// called through lib/rust_bridge.dart (pt_version / pt_convert /
// pt_ollama_check); Dart code in this file is UI only and must not
// reimplement conversion.
//
// Fleet rules implemented here:
//  - Dark blue/black theme, tabs: Convert / Settings / About.
//  - Updates check on opening and periodically while open, then
//    download / verify / install / restart automatically with no
//    press (same-version patch detection via the release asset
//    fingerprint, SHA-256-verified streaming
//    download, silent NSIS install + relaunch on Windows, bundle
//    swap with rollback on macOS; no dismissal blocks an update,
//    only the changelog note is dismissible). The restart waits for a safe
//    moment: not while converting/batch/self-test/model setup is
//    running and not over a fullscreen app. No staged-rollout
//    delay:
//    the download/verify runs silently in the background as soon
//    as an update is found (paced low-I/O, no window raise or
//    prompt over a fullscreen game); only the restart waits,
//    swapping the staged installer in at the safe moment.
//    Check / Update now / Reinstall in Settings bypass every
//    deferral except busy work. A dismissible changelog
//    note shows after an update lands. That check is the app's
//    only network call
//    besides local Ollama; no files or document contents are
//    uploaded. Release assets: PaperTrail-Setup-vX.Y.Z.exe
//    (Windows), PaperTrail-vX.Y.Z.dmg (macOS).
//  - Diagnostics: rotating log in the app-support folder
//    (Settings > Diagnostics, on by default, Copy log / Open log)
//    covering startup, updates, conversions, Ollama checks,
//    lifecycle/display changes — basenames only, paths redacted,
//    never file contents. Crashes (Flutter errors, Rust core
//    panics) write PaperTrail-crash-<timestamp>.log to the real
//    Downloads folder, never overwriting.
//  - Capture all (Settings > Screenshots): the full scrolling
//    content of each tab as one tall PNG per tab, saved straight
//    to Downloads, no share sheet.
//  - Ollama setup guide + auto installer in Settings (detect
//    installed/running, official installer download on Windows,
//    winget/Homebrew where available, Start button, streamed
//    model pull, manual-steps fallback), status mirrored on
//    Convert. Setup is Dart http to the local Ollama URL.
//  - About carries the version and the Donations section
//    (Venmo @Shawn-Rodis / Cash App $ShawnRodis).

import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:isolate';
import 'dart:math';
import 'dart:typed_data';
import 'dart:ui' as ui;

import 'package:crypto/crypto.dart' as crypto;
import 'package:desktop_drop/desktop_drop.dart';
import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:http/http.dart' as http;
import 'package:path/path.dart' as p;
import 'package:path_provider/path_provider.dart';

import 'diagnostics.dart';
import 'rust_bridge.dart';
import 'updater.dart';

// ---------------------------------------------------------------- settings

// KEEP IN SYNC WITH pubspec.yaml's version. This constant is the
// version the updater compares against, and it is NOT derived from
// pubspec at build time.
const String appVersion = '0.3.0';

// Dark blue/black card theme, matching the rest of the fleet:
// deep navy surfaces, cyan accent, purple secondary (subtle only),
// grouped cards, pill switches.
const Color accentCyan = Color(0xFF22B8E6);
const Color accentPurple = Color(0xFF7C6BD9); // subtle only
const Color navyBg = Color(0xFF05070B); // OLED near-black
const Color navySidebar = Color(0xFF090D14);
const Color navyCard = Color(0xFF121A2A); // charcoal-navy, one step lighter
const Color navyCardBorder = Color(0xFF22314D);
const Color navyText = Color(0xFFE8EEF7);
const Color navyMuted = Color(0xFF9FB0C3);

class Settings {
  String ollamaUrl;
  String model;
  // Diagnostics log (Settings > Diagnostics): on by default so a
  // problem can be diagnosed after the fact; Copy log / Open log / Send log
  // live next to the toggle. See lib/diagnostics.dart.
  bool diagnosticsLogging;
  // Document preset: manual | receipt | form | book.
  String preset;

  Settings({
    this.ollamaUrl = 'http://localhost:11434',
    this.model = 'qwen2.5vl',
    this.diagnosticsLogging = true,
    this.preset = 'manual',
  });

  Map<String, dynamic> toJson() => {
        'ollamaUrl': ollamaUrl,
        'model': model,
        'diagnosticsLogging': diagnosticsLogging,
        'preset': preset,
      };

  static Settings fromJson(Map<String, dynamic> j) => Settings(
        ollamaUrl: j['ollamaUrl'] as String? ?? 'http://localhost:11434',
        model: j['model'] as String? ?? 'qwen2.5vl',
        diagnosticsLogging: j['diagnosticsLogging'] as bool? ?? true,
        preset: j['preset'] as String? ?? 'manual',
      );
}

Future<File> _settingsFile() async {
  final dir = await getApplicationSupportDirectory();
  await dir.create(recursive: true);
  return File(p.join(dir.path, 'papertrail_flutter_settings.json'));
}

Future<Settings> loadSettings() async {
  try {
    final f = await _settingsFile();
    if (await f.exists()) {
      final j = jsonDecode(await f.readAsString()) as Map<String, dynamic>;
      return Settings.fromJson(j);
    }
  } catch (e) {
    // A missing or corrupt settings file means defaults, no crash.
    diag.log('settings load failed, using defaults: $e');
  }
  return Settings();
}

Future<void> saveSettings(Settings s) async {
  try {
    final f = await _settingsFile();
    await f.writeAsString(jsonEncode(s.toJson()));
  } catch (e) {
    diag.log('settings save failed: $e');
    diag.flush();
  }
}

// -------------------------------------------------------- diagnostics
//
// One rotating log (lib/diagnostics.dart) in the app-support
// folder next to the settings file, falling back to the temp
// folder if app support is unavailable. Logging never throws and
// never blocks conversion.

final DiagnosticsLog diag = DiagnosticsLog();

/// Spawn logging: every process this app starts gets one
/// diagnostics line (app, child pid, parent pid, exe basename,
/// sanitized args, creation flags/mode, trigger) so a stray
/// empty console window can be pinned to its spawn. Logged
/// before exit paths too (flush), never throws.
void _logSpawn(String trigger, String exe, List<String> args,
    String flags, int? childPid) {
  try {
    diag.log(spawnLogLine(
      app: 'PaperTrail',
      childPid: childPid,
      parentPid: pid,
      exe: exe,
      args: args,
      flags: flags,
      trigger: trigger,
    ));
    diag.flush();
  } catch (_) {}
}

String _modeName(ProcessStartMode mode) =>
    mode.toString().split('.').last;

Future<Process> _spawnLogged(String trigger, String exe,
    List<String> args,
    {ProcessStartMode mode = ProcessStartMode.normal}) async {
  try {
    final proc = await Process.start(exe, args, mode: mode);
    _logSpawn(trigger, exe, args, 'dart-start:${_modeName(mode)}', proc.pid);
    return proc;
  } catch (e) {
    _logSpawn(trigger, exe, args,
        'dart-start:${_modeName(mode)} FAILED ${errorCodeOf(e)}', null);
    rethrow;
  }
}

/// Process.run equivalent that knows the child pid (start +
/// collect), so the spawn line carries it; exit also logged.
Future<ProcessResult> _runLogged(
    String trigger, String exe, List<String> args) async {
  final proc = await _spawnLogged(trigger, exe, args);
  final outF = proc.stdout.transform(utf8.decoder).join();
  final errF = proc.stderr.transform(utf8.decoder).join();
  final code = await proc.exitCode;
  final out = await outF;
  final err = await errF;
  _logSpawn('$trigger:exit', exe, args, 'exit_code=$code', proc.pid);
  return ProcessResult(proc.pid, code, out, err);
}

/// Hidden console tool via the Rust core (CREATE_NO_WINDOW);
/// the core returns the child pid for the spawn line.
(int, String, String) _runHiddenLogged(
    String trigger, String program, List<String> args) {
  try {
    final r = RustBridge.runHiddenSync(program, args);
    _logSpawn(trigger, program, args,
        'create_no_window exit_code=${r.$1}', r.$4);
    return (r.$1, r.$2, r.$3);
  } catch (e) {
    _logSpawn(trigger, program, args,
        'create_no_window FAILED ${errorCodeOf(e)}', null);
    rethrow;
  }
}

/// Async hidden run for long console tools (winget): the FFI
/// call blocks, so it runs in an isolate; spawn line logs on
/// completion with the child pid the core captured.
Future<(int, String, String)> _runHiddenLoggedAsync(
    String trigger, String program, List<String> args) async {
  try {
    final r = await Isolate.run(
        () => RustBridge.runHiddenSync(program, args));
    _logSpawn(trigger, program, args,
        'create_no_window exit_code=${r.$1}', r.$4);
    return (r.$1, r.$2, r.$3);
  } catch (e) {
    _logSpawn(trigger, program, args,
        'create_no_window FAILED ${errorCodeOf(e)}', null);
    rethrow;
  }
}

int _spawnHiddenExeLogged(
    String trigger, String program, String arg) {
  try {
    final childPid = RustBridge.spawnHiddenExe(program, arg);
    _logSpawn(trigger, program, [arg],
        'create_no_window', childPid);
    return childPid;
  } catch (e) {
    _logSpawn(trigger, program, [arg],
        'create_no_window FAILED ${errorCodeOf(e)}', null);
    rethrow;
  }
}

Future<File> _diagnosticsFile() async {
  try {
    final dir = await getApplicationSupportDirectory();
    await dir.create(recursive: true);
    return File(p.join(dir.path, 'papertrail_diagnostics.log'));
  } catch (_) {
    return File(
        p.join(Directory.systemTemp.path, 'papertrail_diagnostics.log'));
  }
}

Future<void> _initDiagnostics(Settings s) async {
  try {
    diag.init(await _diagnosticsFile(),
        loggingEnabled: s.diagnosticsLogging);
    diag.downloadsDir = downloadsDir();
    // Core panic hook + crash-log destination + self-test zip
    // diagnostics tail. Downloads is the resolved Known
    // Folder (may be redirected, e.g. D:\Downloads).
    RustBridge.setDiagContext(downloadsDir().path, diag.path, appVersion);
    final pruned = CrashLogWriter(downloadsDir()).prune();
    if (pruned > 0) {
      diag.log('crash logs pruned at startup: $pruned old file(s) '
          'removed, newest 10 kept');
      diag.flush();
    }
  } catch (_) {}
}

/// The real Downloads folder. On Windows it is often
/// redirected (OneDrive, another drive), so USERPROFILE\Downloads
/// can be the wrong place entirely; the core resolves it via
/// SHGetKnownFolderPath (never a reg.exe child reading User
/// Shell Folders). macOS: ~/Downloads.
Directory downloadsDir() {
  if (Platform.isWindows) {
    final known = RustBridge.downloadsDir();
    if (known != null && known.isNotEmpty) return Directory(known);
  }
  final home =
      Platform.environment[Platform.isWindows ? 'USERPROFILE' : 'HOME'];
  if (home != null && home.isNotEmpty) {
    return Directory(p.join(home, 'Downloads'));
  }
  return Directory(p.join(Directory.systemTemp.path, 'PaperTrail-downloads'));
}

/// Update cache. Windows: %LOCALAPPDATA%\PaperTrail\update-cache.
/// macOS: ~/Library/Caches/PaperTrail/update-cache (temp is
/// purged, and the retained delta base must survive between
/// updates). The verified installer (real asset name), the
/// helper copy (PaperTrailUpdateHelper.exe), its job/log,
/// the rollback backup, and the delta base (last verified
/// installer/DMG bytes + sidecar metadata) live here — never
/// Temp, never Documents: a downloaded exe executed from
/// Temp is a Defender trigger shape. Falls back to temp only
/// when the profile env is unset (broken profile).
Directory updateCacheDir() {
  if (Platform.isWindows) {
    final local = Platform.environment['LOCALAPPDATA'];
    if (local != null && local.isNotEmpty) {
      return Directory(p.join(local, 'PaperTrail', 'update-cache'));
    }
  }
  if (Platform.isMacOS) {
    final home = Platform.environment['HOME'];
    if (home != null && home.isNotEmpty) {
      return Directory(
          p.join(home, 'Library', 'Caches', 'PaperTrail', 'update-cache'));
    }
  }
  return Directory(p.join(Directory.systemTemp.path, 'PaperTrail-update'));
}

// ------------------------------------------------------------ crash logs
//
// Flutter-side crashes write the same kind of file the Rust
// panic hook writes: PaperTrail-crash-<timestamp>.log in the
// real Downloads folder, never overwriting, one per distinct
// crash (capped). Contents: version/core stamp, error, stack,
// pipeline state counts, recent diagnostics tail. Paths
// redacted, no document content.

CrashLogWriter? _crashWriter;

void _writeCrashLog(String source, Object error, StackTrace? stack) {
  try {
    _crashWriter ??= CrashLogWriter(downloadsDir());
    final prog = RustBridge.progress();
    String count(String k) => '${prog?[k] ?? '-'}';
    final stackText = (stack?.toString() ?? '')
        .split('\n')
        .take(80)
        .join('\n');
    final content = redactLogPaths('''${diag.healthSummary()}
PaperTrail crash log (Flutter $source error)
time: ${DateTime.now().toIso8601String()}
app_version: $appVersion
core_build: ${RustBridge.tryVersion() ?? 'not loaded'}
os: ${Platform.operatingSystem} ${Platform.operatingSystemVersion}
error: $error
pipeline_state: active=${count('active')} stage=${count('stage')} page=${count('page')}/${count('total')} rendered=${count('rendered')} vision_done=${count('vision_done')} pages_done=${count('pages_done')} selftest=${count('selftest_done')}/${count('selftest_total')}

stack:
$stackText

recent diagnostics log tail (counts/metrics only):
${diag.tail()}
''');
    final name = _crashWriter!.write(
        '$source|$error', content);
    if (name != null) {
      diag.log('crash log written to Downloads: $name ($source error)');
      diag.flush();
    }
  } catch (_) {
    // Crash reporting must never crash the app itself.
  }
}

// ------------------------------------------------------- update state
//
// Auto-update bookkeeping, kept apart from Settings so Reset to
// defaults cannot wipe it (mirrors Homestead's cfg.update):
//  - installedFingerprint: fingerprint (name|size|updated_at|
//    digest) of the release asset this install came from. Same
//    version + different latest fingerprint = patched build.
//  - dismissedFingerprint: legacy (pre-patch per-asset dismiss).
//    Parsed so old state files load, then cleared — it no longer
//    blocks an automatic update.
//  - etag: last GitHub release ETag, for 304 periodic checks.
//  - failedFingerprint/failedCount: builds that failed to land
//    or crashed on first launch, auto-blocked after two
//    failures (manual Check/Reinstall still works).
// The pending record + marker files bridge the quit-and-relaunch
// gap: before installing, the pending update (fingerprint,
// version, backup path, first-launch attempts) is written; the
// Windows helper / macOS helper promotes the pending marker only
// after a proven install and deletes it on failure/rollback,
// keeping the backup of the old build either way. On the next
// start the app reconciles: landed + first start = proof once
// the window is up (changelog armed, backup deleted); landed +
// second start with no proof = the new build crashed on first
// launch, so roll back to the kept backup and block that
// build; not landed = count the failure and offer again
// (auto-blocked after two).

class UpdateState {
  String installedFingerprint;
  String dismissedFingerprint;
  String etag;
  String failedFingerprint;
  int failedCount;
  int failedAtMs;
  // Last successful update check / last fresh catalog fetch
  // (epoch ms, 0 = never / unknown) and the tag it saw, so a
  // stale catalog is visible in the log instead of silent.
  int lastSuccessfulCheckMs;
  int lastCatalogFetchMs;
  String lastCatalogTag;
  // Version whose post-update changelog note is pending, and
  // whether it was dismissed. Set when a self-update lands.
  String changelogVersion;
  bool changelogDismissed;
  UpdateState({
    this.installedFingerprint = '',
    this.dismissedFingerprint = '',
    this.etag = '',
    this.failedFingerprint = '',
    this.failedCount = 0,
    this.failedAtMs = 0,
    this.lastSuccessfulCheckMs = 0,
    this.lastCatalogFetchMs = 0,
    this.lastCatalogTag = '',
    this.changelogVersion = '',
    this.changelogDismissed = false,
  });
}

class PendingUpdate {
  String fingerprint;
  String version;
  int attempts;
  String backupPath;
  PendingUpdate({
    this.fingerprint = '',
    this.version = '',
    this.attempts = 0,
    this.backupPath = '',
  });
  Map<String, dynamic> toJson() => {
        'fingerprint': fingerprint,
        'version': version,
        'attempts': attempts,
        'backupPath': backupPath,
      };
  static PendingUpdate fromJson(Map<String, dynamic> j) => PendingUpdate(
        fingerprint: (j['fingerprint'] as String?) ?? '',
        version: (j['version'] as String?) ?? '',
        attempts: (j['attempts'] as int?) ?? 0,
        backupPath: (j['backupPath'] as String?) ?? '',
      );
}

Future<Directory> _updateStateDir() async {
  final dir = await getApplicationSupportDirectory();
  await dir.create(recursive: true);
  return dir;
}

Future<File> _updateStateFile() async =>
    File(p.join((await _updateStateDir()).path, 'papertrail_update_state.json'));

Future<File> _pendingMarkerFile() async => File(
    p.join((await _updateStateDir()).path, 'papertrail_update_pending.txt'));

Future<File> _installedMarkerFile() async => File(
    p.join((await _updateStateDir()).path, 'papertrail_update_installed.txt'));

Future<File> _pendingUpdateFile() async => File(
    p.join((await _updateStateDir()).path, 'papertrail_update_pending.json'));

Future<PendingUpdate?> loadPendingUpdate() async {
  try {
    final f = await _pendingUpdateFile();
    if (await f.exists()) {
      return PendingUpdate.fromJson(
          jsonDecode(await f.readAsString()) as Map<String, dynamic>);
    }
  } catch (_) {}
  return null;
}

Future<void> savePendingUpdate(PendingUpdate pending) async {
  try {
    final f = await _pendingUpdateFile();
    await f.writeAsString(jsonEncode(pending.toJson()));
  } catch (_) {}
}

Future<void> clearPendingUpdate() async {
  try {
    final f = await _pendingUpdateFile();
    if (await f.exists()) await f.delete();
  } catch (_) {}
  try {
    final marker = await _pendingMarkerFile();
    if (await marker.exists()) await marker.delete();
  } catch (_) {}
}

/// Persisted state only. The pending/installed markers are
/// reconciled by _reconcilePendingUpdate, which needs to see
/// them before anything consumes them.
Future<UpdateState> loadUpdateState() async {
  final state = UpdateState();
  try {
    final f = await _updateStateFile();
    if (await f.exists()) {
      final j = jsonDecode(await f.readAsString()) as Map<String, dynamic>;
      state.installedFingerprint =
          (j['installedFingerprint'] as String?) ?? '';
      // Legacy dismissal is cleared, never honored: updates
      // install themselves now.
      state.dismissedFingerprint = '';
      state.etag = (j['etag'] as String?) ?? '';
      state.failedFingerprint =
          (j['failedFingerprint'] as String?) ?? '';
      state.failedCount = (j['failedCount'] as int?) ?? 0;
      state.failedAtMs = (j['failedAtMs'] as int?) ?? 0;
      state.lastSuccessfulCheckMs =
          (j['lastSuccessfulCheckMs'] as int?) ?? 0;
      state.lastCatalogFetchMs = (j['lastCatalogFetchMs'] as int?) ?? 0;
      state.lastCatalogTag = (j['lastCatalogTag'] as String?) ?? '';
      state.changelogVersion = (j['changelogVersion'] as String?) ?? '';
      state.changelogDismissed = j['changelogDismissed'] as bool? ?? false;
    }
  } catch (_) {}
  return state;
}

Future<void> saveUpdateState(UpdateState state) async {
  try {
    final f = await _updateStateFile();
    await f.writeAsString(jsonEncode({
      'installedFingerprint': state.installedFingerprint,
      'dismissedFingerprint': state.dismissedFingerprint,
      'etag': state.etag,
      'failedFingerprint': state.failedFingerprint,
      'failedCount': state.failedCount,
      'failedAtMs': state.failedAtMs,
      'lastSuccessfulCheckMs': state.lastSuccessfulCheckMs,
      'lastCatalogFetchMs': state.lastCatalogFetchMs,
      'lastCatalogTag': state.lastCatalogTag,
      'changelogVersion': state.changelogVersion,
      'changelogDismissed': state.changelogDismissed,
    }));
  } catch (_) {}
}

// ---------------------------------------------------------------------- UI

void main() {
  runZonedGuarded(() {
    WidgetsFlutterBinding.ensureInitialized();
    FlutterError.onError = (details) {
      _writeCrashLog('flutter', details.exception, details.stack);
      FlutterError.presentError(details);
    };
    ui.PlatformDispatcher.instance.onError = (error, stack) {
      _writeCrashLog('platform', error, stack);
      return true; // handled: crash log written, app stays up
    };
    runApp(const PaperTrailApp());
  }, (error, stack) => _writeCrashLog('zone', error, stack));
}

ThemeData _blueCardTheme() {
  final scheme = ColorScheme.fromSeed(
    seedColor: accentCyan,
    brightness: Brightness.dark,
  ).copyWith(
    primary: accentCyan,
    secondary: accentPurple,
    surface: navyCard,
    onSurface: navyText,
    surfaceContainerLowest: navyBg,
    surfaceContainerLow: navySidebar,
    surfaceContainer: navyCard,
    surfaceContainerHigh: const Color(0xFF182238),
    outline: navyCardBorder,
    outlineVariant: navyCardBorder,
  );
  final inputBorder = OutlineInputBorder(
    borderRadius: BorderRadius.circular(10),
    borderSide: const BorderSide(color: navyCardBorder),
  );
  return ThemeData(
    colorScheme: scheme,
    useMaterial3: true,
    scaffoldBackgroundColor: navyBg,
    canvasColor: navyBg,
    visualDensity: VisualDensity.compact,
    appBarTheme: const AppBarTheme(
      toolbarHeight: 44,
      titleTextStyle:
          TextStyle(color: navyText, fontSize: 16, fontWeight: FontWeight.w600),
      backgroundColor: navySidebar,
      foregroundColor: navyText,
      elevation: 0,
      surfaceTintColor: Colors.transparent,
    ),
    tabBarTheme: TabBarThemeData(
      labelColor: Colors.white,
      unselectedLabelColor: navyMuted,
      indicator: BoxDecoration(
        color: const Color(0xFF4F63D2), // blue with a hint of purple
        borderRadius: BorderRadius.circular(999),
      ),
      indicatorSize: TabBarIndicatorSize.tab,
      labelStyle: const TextStyle(fontSize: 13, fontWeight: FontWeight.w600),
      unselectedLabelStyle: const TextStyle(fontSize: 13),
      dividerColor: Colors.transparent,
    ),
    cardTheme: CardThemeData(
      color: navyCard,
      elevation: 0,
      margin: EdgeInsets.zero,
      shape: RoundedRectangleBorder(
        borderRadius: BorderRadius.circular(12),
        side: const BorderSide(color: navyCardBorder),
      ),
    ),
    switchTheme: SwitchThemeData(
      thumbColor: WidgetStateProperty.all(Colors.white),
      trackColor: WidgetStateProperty.resolveWith((states) =>
          states.contains(WidgetState.selected)
              ? accentCyan
              : const Color(0xFF2A3A55)),
      trackOutlineColor: WidgetStateProperty.resolveWith((states) =>
          states.contains(WidgetState.selected)
              ? accentCyan
              : navyCardBorder),
    ),
    elevatedButtonTheme: ElevatedButtonThemeData(
      style: ElevatedButton.styleFrom(
        backgroundColor: const Color(0xFF1D6FE0),
        foregroundColor: Colors.white,
        disabledBackgroundColor: const Color(0xFF0E1522),
        disabledForegroundColor: navyMuted,
        elevation: 0,
        padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 9),
        textStyle: const TextStyle(fontSize: 13, fontWeight: FontWeight.w600),
        minimumSize: const Size(0, 36),
        tapTargetSize: MaterialTapTargetSize.shrinkWrap,
        shape: RoundedRectangleBorder(
          borderRadius: BorderRadius.circular(999),
          side: const BorderSide(color: navyCardBorder),
        ),
      ),
    ),
    textButtonTheme: TextButtonThemeData(
      style: TextButton.styleFrom(
          foregroundColor: accentCyan,
          padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 8),
          textStyle:
              const TextStyle(fontSize: 13, fontWeight: FontWeight.w600),
          minimumSize: const Size(0, 36),
          tapTargetSize: MaterialTapTargetSize.shrinkWrap),
    ),
    dividerTheme: const DividerThemeData(color: navyCardBorder),
    inputDecorationTheme: InputDecorationTheme(
      filled: true,
      fillColor: navySidebar,
      isDense: true,
      contentPadding:
          const EdgeInsets.symmetric(horizontal: 12, vertical: 11),
      labelStyle: const TextStyle(color: navyMuted, fontSize: 13),
      floatingLabelStyle: const TextStyle(color: navyMuted, fontSize: 12),
      hintStyle: const TextStyle(color: navyMuted, fontSize: 13),
      border: inputBorder,
      enabledBorder: inputBorder,
      focusedBorder: OutlineInputBorder(
        borderRadius: BorderRadius.circular(10),
        borderSide: const BorderSide(color: accentPurple),
      ),
    ),
    dialogTheme: DialogThemeData(
      backgroundColor: navyCard,
      shape:
          RoundedRectangleBorder(borderRadius: BorderRadius.circular(14)),
    ),
    progressIndicatorTheme:
        const ProgressIndicatorThemeData(color: accentCyan),
    textTheme: const TextTheme(
      bodyMedium: TextStyle(color: navyText, fontSize: 13.5, height: 1.4),
      bodySmall: TextStyle(color: navyMuted, fontSize: 12.5, height: 1.35),
      titleMedium:
          TextStyle(color: navyText, fontSize: 14, fontWeight: FontWeight.w600),
      titleSmall:
          TextStyle(color: navyText, fontSize: 13, fontWeight: FontWeight.w600),
    ),
  );
}

class PaperTrailApp extends StatelessWidget {
  const PaperTrailApp({super.key});

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      title: 'PaperTrail',
      theme: _blueCardTheme(),
      darkTheme: _blueCardTheme(),
      themeMode: ThemeMode.dark,
      home: const HomePage(),
    );
  }
}

class HomePage extends StatefulWidget {
  const HomePage({super.key});

  @override
  State<HomePage> createState() => _HomePageState();
}

class _HomePageState extends State<HomePage>
    with SingleTickerProviderStateMixin, WidgetsBindingObserver {
  Settings settings = Settings();
  bool _settingsLoaded = false;
  int _settingsVersion = 0;

  // Convert tab.
  String? inputPath;
  final TextEditingController _outputController = TextEditingController();
  bool converting = false;
  Map<String, dynamic>? convertProgress;
  Timer? _progressTimer;

  DateTime? _lastHeartbeatLog;
  DateTime? _lastPollAt;
  String? _lastStageLogged;
  String? _lastProgressSignature;
  void _startProgressPolling() {
    _lastPollAt = null;
    _progressTimer?.cancel();
    _progressTimer = Timer.periodic(const Duration(milliseconds: 500), (_) {
      final pollNow = DateTime.now();
      if (_lastPollAt != null &&
          pollNow.difference(_lastPollAt!).inSeconds >= 20) {
        // The 500ms poll stopped for a while: system sleep,
        // hibernate, or a wedged UI thread. Name it so a
        // stalled-looking conversion explains itself.
        diag.log('poll gap ${pollNow.difference(_lastPollAt!).inSeconds}s '
            '(possible sleep/wake or UI stall)');
        diag.flush();
      }
      _lastPollAt = pollNow;
      final prog = RustBridge.progress();
      if (mounted && prog != null) {
        // Skip the whole-window rebuild when nothing the panel
        // shows changed (stalled/idle polls); elapsed is shown
        // in whole seconds, live bars in whole percent.
        final sig = '${prog['stage']}|${prog['page']}|${prog['done']}|'
            '${prog['pages_done']}|${((prog['fraction'] as num?) ?? 0).toStringAsFixed(3)}|'
            '${((prog['elapsed_ms'] as num?) ?? 0) ~/ 1000}|'
            '${((prog['live_cpu_pct'] as num?) ?? 0).round()}|'
            '${((prog['live_gpu_pct'] as num?) ?? 0).round()}|${prog['stalled']}';
        if (sig != _lastProgressSignature) {
          _lastProgressSignature = sig;
          setState(() => convertProgress = prog);
        }
      }
      if (prog != null && prog['active'] == true) {
        final stage = prog['stage']?.toString();
        final now = DateTime.now();
        if (stage != _lastStageLogged ||
            _lastHeartbeatLog == null ||
            now.difference(_lastHeartbeatLog!).inSeconds >= 5) {
          _lastStageLogged = stage;
          _lastHeartbeatLog = now;
          String live(String k) =>
              (prog[k] as num?)?.round().toString() ?? '-';
          diag.log('heartbeat stage=$stage page=${prog['page']}/${prog['total']} '
              'frac=${prog['fraction']} elapsed_ms=${prog['elapsed_ms']} '
              'stage_ms=${prog['stage_ms']} since_change_ms=${prog['since_change_ms']} '
              'stalled=${prog['stalled']} cpu=${live('live_cpu_pct')}% '
              'gpu=${live('live_gpu_pct')}% '
              'ram=${live('live_ram_used_mib')}/${live('live_ram_total_mib')}MiB '
              'vram=${live('live_gpu_mem_used_mib')}/${live('live_gpu_mem_total_mib')}MiB '
              'detail=${prog['detail']}'
              '${(prog['selftest_total'] as num? ?? 0) > 0 ? ' selftest=${prog['selftest_done']}/${prog['selftest_total']} current=${prog['selftest_current']} selftest_elapsed_ms=${prog['selftest_elapsed_ms']} selftest_eta_ms=${prog['selftest_eta_ms']}' : ''}');
          diag.flush();
        }
      }
    });
  }

  void _stopProgressPolling() {
    _progressTimer?.cancel();
    _progressTimer = null;
    final prog = RustBridge.progress();
    if (mounted && prog != null) setState(() => convertProgress = prog);
  }

  static String _fmtDuration(num? ms) {
    if (ms == null) return 'estimating…';
    final sec = (ms / 1000).round();
    if (sec < 60) return '${sec}s';
    if (sec < 3600) return '${sec ~/ 60}m ${sec % 60}s';
    return '${sec ~/ 3600}h ${(sec % 3600) ~/ 60}m';
  }

  Widget _progressPanel() {
    final prog = convertProgress;
    final fraction = (prog?['fraction'] as num?)?.toDouble();
    final stage = (prog?['stage'] as String?) ?? 'starting';
    final page = prog?['page'];
    final total = prog?['total'];
    final done = prog?['pages_done'];
    final rate = (prog?['pages_per_min'] as num?)?.toDouble() ?? 0;
    final label = StringBuffer()
      ..write(switch (stage) {
        'vision' => 'Reading layout (vision)',
        'rendering' => 'Rendering pages',
        'cleanup' => 'Cleaning diagrams',
        'rebuild' => 'Rebuilding PDF',
        'verify' => 'Verifying output',
        'carryover' => 'Carrying over metadata/bookmarks',
        'text-layer' => 'Adding selectable text',
        'done' => 'Done',
        'failed' => 'Failed',
        _ => stage,
      });
    if (total is num && total > 0) {
      label.write(' · page ${page is num && page > 0 ? page : done}/$total'
          ' · $done done');
    }
    if (fraction != null) {
      label.write(' · ${(fraction * 100).toStringAsFixed(0)}%');
    }
    label.write(' · elapsed ${_fmtDuration(prog?['elapsed_ms'] as num?)}');
    if (prog?['stalled'] == true) {
      label.write(' · STALLED — no progress; Cancel is safe, '
          'completed pages are checkpointed');
    }
    if (converting || batchRunning || _selfTestRunning) {
      label.write(' · ETA ${_fmtDuration(prog?['eta_ms'] as num?)}');
      if (rate > 0) label.write(' · ${rate.toStringAsFixed(1)} pages/min');
    }
    double? liveNum(String k) => (prog?[k] as num?)?.toDouble();
    String gib(double? mib) =>
        mib == null ? '—' : '${(mib / 1024).toStringAsFixed(1)} GiB';
    final cpu = liveNum('live_cpu_pct');
    final gpu = liveNum('live_gpu_pct');
    final ramUsed = liveNum('live_ram_used_mib');
    final ramTotal = liveNum('live_ram_total_mib');
    final vramUsed = liveNum('live_gpu_mem_used_mib');
    final vramTotal = liveNum('live_gpu_mem_total_mib');
    return Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
      LinearProgressIndicator(value: fraction?.clamp(0.0, 1.0)),
      const SizedBox(height: 6),
      Text(label.toString(),
          style: const TextStyle(color: navyMuted, fontSize: 12.5)),
      if (converting || batchRunning || _selfTestRunning) ...[
        const SizedBox(height: 4),
        _utilBar('CPU (live)', cpu == null ? null : cpu / 100,
            cpu == null ? 'not measured' : '${cpu.round()}%'),
        _utilBar('GPU (live)', gpu == null ? null : gpu / 100,
            gpu == null ? 'not measured' : '${gpu.round()}%'),
        _utilBar(
            'RAM (live)',
            (ramUsed == null || ramTotal == null || ramTotal == 0)
                ? null
                : ramUsed / ramTotal,
            ramUsed == null
                ? 'not measured'
                : '${gib(ramUsed)} / ${gib(ramTotal)}'),
        _utilBar(
            'GPU memory',
            (vramUsed == null || vramTotal == null || vramTotal == 0)
                ? null
                : vramUsed / vramTotal,
            vramUsed == null
                ? 'not measured'
                : '${gib(vramUsed)} / ${gib(vramTotal)}'),
      ],
    ]);
  }
  final List<String> statusLog = [];
  // Last conversion's pipeline stats (CPU/GPU utilization etc.)
  // from the core JSON report; null until a conversion finishes.
  Map<String, dynamic>? lastPipeline;
  // Review / training state.
  Map<String, dynamic>? lastResult;
  int reviewPage = 0;
  Uint8List? reviewSourcePng;
  Uint8List? reviewOutputPng;
  bool reviewLoading = false;
  bool showHeatmap = false;
  bool sliderMode = false;
  double sliderValue = 0.5;
  final List<Map<String, dynamic>> flags = [];
  Map<String, dynamic>? benchmarkResult;
  // Batch queue: [{input, output, status}] persisted for resume.
  final List<Map<String, dynamic>> batchQueue = [];
  bool batchRunning = false;
  final ScrollController _logScroll = ScrollController();

  // Ollama setup (Settings card + Convert status strip).
  String ollamaStatus = 'Not checked';
  bool ollamaBusy = false;
  List<String> ollamaModels = [];
  bool? ollamaRunning; // null = not checked yet
  String? ollamaInstalledPath;
  String ollamaSetupLog = '';
  double? ollamaProgress; // installer download or model pull, 0..1

  // Rust core version for About; null = core library not loaded.
  String? coreVersion;

  // Updates.
  String updateStatus = 'Not checked';
  bool updateChecking = false;
  String? updateTag;
  String updateAssetUrl = '';
  String updateAssetName = '';
  int updateAssetSize = 0;
  String updateAssetDigest = '';
  String updateFingerprint = '';
  bool updateIsPatch = false;
  bool updateDownloading = false;
  double updateProgress = 0;
  String? updateStage;
  String? updateManualPath;
  String updateReleaseBody = '';
  String updateReleaseBodyTag = '';
  // Delta update: manifest URL + delta asset name->URL from
  // the same release listing, and a human delta/full status
  // fragment for the banner/Settings line.
  String updateManifestUrl = '';
  Map<String, String> updateDeltaAssetUrls = {};
  String _updateDeltaStatus = '';
  // Verified download waiting for a safe moment to install.
  String? _pendingInstallPath;
  String _updateDeferReason = '';
  // One-line updater summary for Settings > Diagnostics.
  String _updateDiagLine = 'Updater: not checked yet.';
  Timer? _updateCheckTimer;
  Timer? _updateDeferTimer;
  int _updateFailures = 0;
  bool _manualInstallPending = false;
  Duration? _rateLimitWait;
  final Random _updateRandom = Random();
  UpdateState _updateState = UpdateState();
  // Pending update awaiting first-launch proof (see
  // _reconcilePendingUpdate / _proveFirstLaunch).
  PendingUpdate? _pendingProof;

  /// Work an automatic restart must never interrupt.
  bool get _updateBusy =>
      converting ||
      batchRunning ||
      _selfTestRunning ||
      ollamaBusy ||
      _capturing ||
      reviewLoading;

  bool get _changelogNoteVisible =>
      _updateState.changelogVersion == appVersion &&
      !_updateState.changelogDismissed &&
      !updateDownloading &&
      updateStage == null;

  late final TabController _tabs;
  // One RepaintBoundary per tab, wrapping that tab's full scrolling
  // content (not the viewport), so Capture all saves one tall PNG
  // per tab. See _captureAllTabs.
  final List<GlobalKey> _tabShotKeys = [GlobalKey(), GlobalKey(), GlobalKey()];
  // The app header (title + tab pills) lives in the AppBar, outside
  // every tab's boundary, so Capture all renders it separately and
  // composites it on top of each tall tab image — otherwise the
  // screenshots have no header/tabs at all.
  final GlobalKey _headerShotKey = GlobalKey();
  final List<ScrollController> _tabScrolls = [
    ScrollController(),
    ScrollController(),
    ScrollController(),
  ];
  bool _capturing = false;
  String _shotStatus = '';
  String _diagStatus = '';
  final DateTime _sessionStart = DateTime.now();
  bool _sessionEndLogged = false;

  /// One session-end line with reason + duration, whichever
  /// exit path fires first (dispose, detached, update exit).
  void _logSessionEnd(String reason) {
    if (_sessionEndLogged) return;
    _sessionEndLogged = true;
    diag.log('session end: reason=$reason '
        'duration=${DateTime.now().difference(_sessionStart).inSeconds}s');
    diag.flush();
  }
  bool _selfTestRunning = false;
  bool _selfTestStopRequested = false;
  Map<String, dynamic>? _selfTestCard;
  String _selfTestStatus = '';

  // No Dismiss on the update banner: a found update installs
  // itself; only the post-update changelog note is dismissible.
  bool get _updateBannerVisible => updateTag != null;

  bool _modelUnloaded = false;

  /// Free the vision model's VRAM when the app closes —
  /// Ollama otherwise keeps it resident (llama-server held
  /// ~7 GB after close). Idle unload is keep_alive in core.
  void _unloadModel() {
    if (_modelUnloaded) return;
    _modelUnloaded = true;
    final outcome =
        RustBridge.unloadModel(settings.ollamaUrl, settings.model);
    diag.log('model unload on close (${settings.model}): '
        '${outcome ?? 'core not callable'}');
    final staged = RustBridge.unloadStaged();
    diag.log('staged unload on close: ${staged ?? 'core not callable'}');
    diag.flush();
  }

  DateTime? _lifecycleAwaySince;
  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    // Wake/sleep and focus changes show up here; log them so
    // a conversion spanning a sleep explains its timeline.
    if (state == AppLifecycleState.resumed &&
        _lifecycleAwaySince != null) {
      diag.log('lifecycle resumed after '
          '${DateTime.now().difference(_lifecycleAwaySince!).inSeconds}s away');
      _lifecycleAwaySince = null;
    } else {
      diag.log('lifecycle ${state.name}');
      if (state != AppLifecycleState.resumed) {
        _lifecycleAwaySince ??= DateTime.now();
      }
    }
    diag.flush();
    if (state == AppLifecycleState.resumed) {
      // A hidden/asleep gap is not a UI freeze.
      _lastStallTick = DateTime.now();
      // Timers can stall while hidden/asleep: if the last
      // check attempt is old, check now instead of waiting
      // out a hidden interval.
      final last = _lastCheckAttemptAt;
      if (last != null &&
          DateTime.now().difference(last) >
              const Duration(minutes: 15)) {
        diag.log('update check: resumed with stale check '
            '(last attempt ${ageLabel(last, DateTime.now())} ago), checking now');
        diag.flush();
        _checkUpdates(trigger: 'resumed');
      }
    }
    if (state == AppLifecycleState.detached) {
      _logSessionEnd('lifecycle-detached');
      _unloadModel();
    }
  }

  String? _lastMetricsLogged;
  Timer? _metricsTimer;
  @override
  void didChangeMetrics() {
    // Display size / DPI changes (monitor move, scaling),
    // debounced so a window drag logs one line, not fifty.
    _metricsTimer?.cancel();
    _metricsTimer = Timer(const Duration(seconds: 1), () {
      try {
        final view =
            WidgetsBinding.instance.platformDispatcher.views.first;
        final sig = '${view.physicalSize.width.round()}x'
            '${view.physicalSize.height.round()} '
            'dpr=${view.devicePixelRatio.toStringAsFixed(2)}';
        if (sig != _lastMetricsLogged) {
          _lastMetricsLogged = sig;
          diag.log('display metrics $sig');
          diag.flush();
        }
      } catch (_) {}
    });
  }

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    _tabs = TabController(length: 3, vsync: this);
    _tabs.addListener(
        () => _onTabChanged(const ['Convert', 'Settings', 'About']));
    coreVersion = RustBridge.tryVersion();
    diag.healthLineProvider = _healthLine;
    _startStallWatchdog();
    loadSettings().then((s) async {
      await _initDiagnostics(s);
      diag.log('startup v$appVersion on ${Platform.operatingSystem} '
          '${Platform.operatingSystemVersion}, '
          'rust core ${coreVersion ?? 'not loaded'}, '
          'processors=${Platform.numberOfProcessors}, '
          'locale=${Platform.localeName}, '
          'tz=${DateTime.now().timeZoneName} '
          'utc_offset_min=${DateTime.now().timeZoneOffset.inMinutes}, '
          'model=${s.model}, preset=${s.preset}, '
          'ollama=${Uri.tryParse(s.ollamaUrl)?.authority ?? 'custom'}, '
          'diagnostics=${s.diagnosticsLogging ? 'on' : 'off'}, '
          'build=${coreVersion ?? 'unknown'}, '
          'arch=${archFromDartVersion(Platform.version)}, '
          'pid=$pid, elevated=unknown, hidden=false, '
          'exe=${p.basename(Platform.resolvedExecutable)}, '
          'gpu=not-exposed-by-flutter');
      diag.flush();
      _lastTabLogged = 0;
      _logNav('Convert');
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (mounted) didChangeMetrics();
      });
      if (!mounted) return;
      setState(() {
        settings = s;
        _settingsLoaded = true;
      });
      // On-opening update check (every app checks upon opening, no
      // throttle), after the persisted update state loads so the
      // patch baseline is known before deciding.
      await _loadBatchQueue();
      _updateState = await loadUpdateState();
      // Defender/instrumentation state: recorded fingerprint
      // (latest-patch baseline), own exe + helper presence,
      // update cache. A missing helper/exe is what a
      // quarantine looks like from inside the app.
      try {
        final exeFile = File(Platform.resolvedExecutable);
        final helperFile = File(p.join(
            p.dirname(Platform.resolvedExecutable),
            'PaperTrailUpdateHelper.exe'));
        diag.log('startup state: '
            'installed_fingerprint=${shortFingerprint(_updateState.installedFingerprint)} '
            'exe_exists=${await exeFile.exists()} '
            'exe_size=${await exeFile.exists() ? await exeFile.length() : 0} '
            'helper_exists=${Platform.isWindows ? await helperFile.exists() : 'n/a'} '
            'update_cache=${p.basename(updateCacheDir().path)} '
            'autostart=none (no Run key, no Startup shortcut)');
        if (Platform.isWindows && !await helperFile.exists()) {
          diag.log('defender-check: PaperTrailUpdateHelper.exe '
              'missing at startup quarantine_suspected=true '
              'exe_missing=true');
        }
        // Core library presence: a missing core is the other
        // quarantine-shaped hole (app opens, conversion and
        // delta apply cannot run).
        final coreFile = Platform.isMacOS
            ? File(p.join(
                p.dirname(p.dirname(Platform.resolvedExecutable)),
                'Frameworks',
                'libpapertrail_core.dylib'))
            : File(p.join(p.dirname(Platform.resolvedExecutable),
                'papertrail_core.dll'));
        final coreExists = await coreFile.exists();
        diag.log('startup files: exe_exists=${await exeFile.exists()} '
            'core_exists=$coreExists '
            'core=${p.basename(coreFile.path)}'
            '${coreExists ? '' : ' exe_missing=true quarantine_suspected=true'}');
        diag.flush();
      } catch (_) {}
      await _logDeltaCacheState('startup');
      if (updateLoopSuspected(
        fingerprint: _updateState.failedFingerprint,
        failedFingerprint: _updateState.failedFingerprint,
        failedCount: _updateState.failedCount,
      )) {
        diag.log('update-loop suspected at startup: '
            'failed_count=${_updateState.failedCount} '
            '${shortFingerprint(_updateState.failedFingerprint)} '
            'auto-retry backoff applies, manual Reinstall bypasses');
        diag.flush();
      }
      // Reconcile any pending update first (landed / crashed /
      // failed — may roll back and exit), then the on-opening
      // check; periodic checks follow while open.
      await _reconcilePendingUpdate();
      if (!mounted) return;
      // Opening check now, then periodic checks while open
      // (backoff + jitter on failure, see _scheduleNextCheck).
      _checkUpdates(fresh: true, trigger: 'opening');
      _startHeartbeat();
      _scheduleNextCheck();
      // First-launch proof: the window is up and settings
      // loaded, so this build works. Arm the changelog note,
      // drop the rollback backup, clear the pending record.
      WidgetsBinding.instance.addPostFrameCallback((_) {
        _proveFirstLaunch();
      });
      // Ollama status on opening too, so Convert/Settings show
      // ready / not-ready without a manual check first.
      _checkOllama();
      RustBridge.selfTestLast(_screenshotDir().path).then((card) {
        if (mounted && (card['categories'] as List?)?.isNotEmpty == true) {
          setState(() => _selfTestCard = card);
        }
      }).catchError((_) {});
    });
  }

  @override
  void dispose() {
    _logSessionEnd('dispose');
    _updateCheckTimer?.cancel();
    _updateDeferTimer?.cancel();
    _heartbeatTimer?.cancel();
    _stallTimer?.cancel();
    _unloadModel();
    WidgetsBinding.instance.removeObserver(this);
    _tabs.dispose();
    _outputController.dispose();
    _logScroll.dispose();
    for (final c in _tabScrolls) {
      c.dispose();
    }
    super.dispose();
  }

  Future<void> _save() => saveSettings(settings);

  Future<void> _resetSettings() async {
    _logAction('reset-settings', 'hit');
    setState(() {
      settings = Settings();
      _settingsVersion++;
    });
    diag.setEnabled(settings.diagnosticsLogging);
    diag.log('settings reset to defaults');
    diag.flush();
    await _save();
    _appendLog('Settings reset to defaults.');
  }

  // ---------------------------------------------------------- convert

  static int _fileSize(String path) {
    try {
      return File(path).lengthSync();
    } catch (_) {
      return -1;
    }
  }

  void _appendLog(String line) => _appendLogLines([line]);

  /// Append many lines with one rebuild (the core can return
  /// hundreds of log lines at once) and cap the list so an
  /// overnight batch cannot grow it without bound.
  void _appendLogLines(List<String> lines) {
    if (!mounted || lines.isEmpty) return;
    setState(() {
      statusLog.addAll(lines);
      if (statusLog.length > 500) {
        statusLog.removeRange(0, statusLog.length - 500);
      }
    });
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (_logScroll.hasClients) {
        _logScroll.jumpTo(_logScroll.position.maxScrollExtent);
      }
    });
  }

  void _setInput(String path) {
    if (p.extension(path).toLowerCase() != '.pdf') {
      _appendLog('Not a PDF, ignored: ${p.basename(path)}');
      return;
    }
    setState(() {
      inputPath = path;
      // Output keeps the original filename exactly; converting
      // in place prompts (overwrite vs choose a folder).
      _outputController.text = p.join(p.dirname(path), p.basename(path));
    });
    _appendLog('Input: ${p.basename(path)}');
  }

  Future<void> _pickPdf() async {
    _logAction('pick-pdf', 'hit');
    final result = await FilePicker.platform.pickFiles(
      type: FileType.custom,
      allowedExtensions: ['pdf'],
    );
    final path = result?.files.single.path;
    _logAction('pick-pdf', path == null ? 'cancelled' : 'ok');
    if (path != null) _setInput(path);
  }

  /// Output filename always matches the input exactly; the
  /// only choice is which folder it lands in.
  Future<void> _pickOutput() async {
    _logAction('pick-output', 'hit');
    final input = inputPath;
    if (input == null) return;
    final dir = await FilePicker.platform.getDirectoryPath(
      dialogTitle: 'Choose output folder (filename stays '
          '${p.basename(input)})',
    );
    _logAction('pick-output', dir == null ? 'cancelled' : 'ok');
    if (dir != null) {
      setState(() =>
          _outputController.text = p.join(dir, p.basename(input)));
    }
  }

  /// When the output file already exists (always true for
  /// in-place), ask: overwrite, choose another folder, cancel.
  /// Returns the output path to use, or null to cancel.
  Future<String?> _confirmOutput(String input, String output) async {
    if (!await File(output).exists()) return output;
    if (!mounted) return null;
    final inPlace = p.equals(input, output);
    final choice = await showDialog<String>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: Text(inPlace ? 'Overwrite the original?' : 'File exists'),
        content: Text(
            '${p.basename(output)} already exists in '
            '${p.dirname(output)}. The rebuilt PDF keeps the '
            'original filename. Overwrite it, or choose a '
            'different folder?'),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(ctx, 'cancel'),
              child: const Text('Cancel')),
          TextButton(
              onPressed: () => Navigator.pop(ctx, 'folder'),
              child: const Text('Choose folder…')),
          ElevatedButton(
              onPressed: () => Navigator.pop(ctx, 'overwrite'),
              child: const Text('Overwrite')),
        ],
      ),
    );
    if (choice == 'overwrite') return output;
    if (choice == 'folder') {
      final dir = await FilePicker.platform.getDirectoryPath(
        dialogTitle: 'Choose output folder (filename stays '
            '${p.basename(input)})',
      );
      if (dir == null) return null;
      final next = p.join(dir, p.basename(input));
      if (p.equals(next, output)) return null;
      return _confirmOutput(input, next);
    }
    return null;
  }

  Future<void> _convert() async {
    _logAction('convert', 'hit');
    final input = inputPath;
    var output = _outputController.text.trim();
    if (input == null || converting) return;
    if (output.isEmpty) {
      _appendLog('Choose an output path first.');
      return;
    }
    // Filename is always the original's, whatever folder.
    output = p.join(p.dirname(output), p.basename(input));
    final confirmed = await _confirmOutput(input, output);
    if (confirmed == null) {
      _appendLog('Conversion cancelled.');
      return;
    }
    output = confirmed;
    setState(() => _outputController.text = output);
    setState(() => converting = true);
    _startProgressPolling();
    if (ollamaRunning != true || !_modelReady) {
      // Hard requirement: without the vision model the core
      // stops with a named error. There is no text-only fallback
      // (it would silently lose layout, diagrams, and scans).
      _appendLog('Note: Ollama / ${settings.model} is not ready '
          '($ollamaStatus) — conversion will stop until it is. '
          'Set it up in Settings.');
    }
    _appendLog('Converting ${p.basename(input)} '
        '(model ${settings.model} at ${settings.ollamaUrl})…');
    diag.log('convert start: ${p.basename(input)} -> '
        '${p.basename(output)}, model ${settings.model}, '
        'preset ${settings.preset}, '
        'input_bytes=${_fileSize(input)}');
    diag.flush();
    final convertSw = Stopwatch()..start();
    try {
      final result = await RustBridge.convert(
        input: input,
        output: output,
        ollamaUrl: settings.ollamaUrl,
        model: settings.model,
        preset: settings.preset,
      );
      if (mounted) {
        setState(() {
          lastResult = result;
          reviewPage = 0;
        });
      }
      final pipeline = result['pipeline'];
      if (pipeline is Map<String, dynamic>) {
        setState(() => lastPipeline = pipeline);
      }
      final coreLog = result['log'];
      if (coreLog is List) {
        _appendLogLines([for (final line in coreLog) line.toString()]);
        for (final line in coreLog) {
          diag.log('core: $line');
        }
      }
      if (result['ok'] == true) {
        final pages = result['pages'];
        _appendLog('Done: ${p.basename(output)}'
            '${pages is num ? ' ($pages page(s))' : ''}');
        diag.log('convert ok: ${p.basename(output)}'
            '${pages is num ? ', $pages page(s)' : ''}, '
            'output_bytes=${_fileSize(output)}, '
            'elapsed_ms=${convertSw.elapsedMilliseconds}');
        await _loadReviewPage();
      } else {
        final error = (result['error'] as String?) ?? 'unknown error';
        _appendLog('Conversion failed: $error');
        diag.log('convert failed: ${p.basename(input)} ($error), '
            'elapsed_ms=${convertSw.elapsedMilliseconds}');
      }
    } catch (e) {
      _appendLog('Conversion failed: $e');
      diag.log('convert failed: ${p.basename(input)} ($e) '
          '[${errorCodeOf(e)}], '
          'elapsed_ms=${convertSw.elapsedMilliseconds}');
    }
    diag.flush();
    _stopProgressPolling();
    if (mounted) setState(() => converting = false);
  }

  // ------------------------------------------------------- Ollama setup
  //
  // Setup is pure Dart (http to the configured Ollama URL, default
  // http://localhost:11434) so it works even before/without the
  // Rust core: detect installed + running, install Ollama, start
  // it, and pull the vision model with streamed progress. The
  // Rust core still does the actual conversion (pt_convert) and
  // exposes pt_ollama_check for its own preflight.
  //
  // Flow mirrors File Namer AI (check /api/tags, download the
  // Windows OllamaSetup.exe and launch it, pull models in-app, no
  // terminal needed), extended with: installed-binary detection,
  // winget (Windows) / Homebrew cask (macOS) install where those
  // tools exist, a Start button when Ollama is installed but not
  // running, streamed /api/pull progress, and a manual-steps
  // fallback guide in Settings for when automation cannot run.
  // Linux never auto-runs a curl|sh installer; it gets the guide.

  String get _ollamaBase => settings.ollamaUrl.trim().replaceAll(RegExp(r'/+$'), '');

  bool get _modelReady => ollamaModels
      .any((n) => n == settings.model || n.startsWith('${settings.model}:'));

  /// Models installed on the running server, or null when Ollama
  /// is not reachable (not running / not installed / wrong URL).
  Future<List<String>?> _fetchOllamaModels() async {
    try {
      final resp = await http
          .get(Uri.parse('$_ollamaBase/api/tags'))
          .timeout(const Duration(seconds: 5));
      if (resp.statusCode != 200) return null;
      final body = jsonDecode(resp.body) as Map<String, dynamic>;
      return ((body['models'] as List?) ?? [])
          .map((m) => (m as Map<String, dynamic>)['name']?.toString() ?? '')
          .where((n) => n.isNotEmpty)
          .toList();
    } catch (_) {
      return null;
    }
  }

  /// Path of an installed Ollama binary/app, or null. Checked
  /// independently of whether the server is running, so Settings
  /// can tell "installed but not running" (offer Start) apart from
  /// "not installed" (offer Install).
  Future<String?> _detectOllamaInstalled() async {
    final candidates = <String>[];
    if (Platform.isWindows) {
      final local = Platform.environment['LOCALAPPDATA'];
      if (local != null && local.isNotEmpty) {
        candidates.add(p.join(local, 'Programs', 'Ollama', 'ollama.exe'));
        candidates.add(p.join(local, 'Programs', 'Ollama', 'ollama app.exe'));
      }
    } else if (Platform.isMacOS) {
      candidates.addAll([
        '/Applications/Ollama.app',
        '/opt/homebrew/bin/ollama',
        '/usr/local/bin/ollama',
      ]);
    } else {
      candidates.addAll(['/usr/local/bin/ollama', '/usr/bin/ollama']);
    }
    for (final c in candidates) {
      if (File(c).existsSync() || Directory(c).existsSync()) return c;
    }
    // PATH search in-process, never a `where`/`which` child.
    final pathEnv = Platform.environment['PATH'] ?? '';
    final names = Platform.isWindows
        ? const ['ollama.exe']
        : const ['ollama'];
    for (final dir in pathEnv.split(Platform.isWindows ? ';' : ':')) {
      if (dir.isEmpty) continue;
      for (final name in names) {
        final candidate = p.join(dir, name);
        if (File(candidate).existsSync()) return candidate;
      }
    }
    return null;
  }

  Future<void> _checkOllama() async {
    _logAction('check-ollama', 'hit');
    if (mounted) {
      setState(() {
        ollamaBusy = true;
        ollamaStatus = 'Checking…';
      });
    }
    final checkSw = Stopwatch()..start();
    final models = await _fetchOllamaModels();
    final installed = await _detectOllamaInstalled();
    String? ollamaVersion;
    if (models != null) {
      try {
        final resp = await http
            .get(Uri.parse('$_ollamaBase/api/version'))
            .timeout(const Duration(seconds: 3));
        if (resp.statusCode == 200) {
          ollamaVersion =
              (jsonDecode(resp.body) as Map<String, dynamic>)['version']
                  ?.toString();
        }
      } catch (_) {}
    }
    diag.log('ollama check: running=${models != null}, '
        'version=${ollamaVersion ?? '-'}, '
        'installed=${installed == null ? 'not found' : p.basename(installed)}, '
        'models=${models?.length ?? 0}, '
        'elapsed_ms=${checkSw.elapsedMilliseconds}, '
        'configured model ${settings.model} '
        '${models != null && models.any((n) => n == settings.model || n.startsWith('${settings.model}:')) ? 'present' : 'missing'}');
    diag.flush();
    if (!mounted) return;
    setState(() {
      ollamaModels = models ?? [];
      ollamaRunning = models != null;
      ollamaInstalledPath = installed;
      ollamaBusy = false;
      if (models != null) {
        ollamaStatus = _modelReady
            ? 'Ollama running — ${settings.model} is ready '
                '(${models.length} model(s) installed)'
            : 'Ollama running, but ${settings.model} is not '
                'downloaded yet (${models.length} model(s) installed)';
      } else if (installed != null) {
        ollamaStatus = 'Ollama is installed but not running — '
            'press Start Ollama.';
      } else {
        ollamaStatus = 'Ollama not found — install it below, '
            'then download the ${settings.model} model.';
      }
    });
  }

  void _ollamaLog(String line) {
    diag.log('ollama setup: $line');
    diag.flush();
    if (mounted) setState(() => ollamaSetupLog = line);
  }

  /// Start an installed-but-not-running Ollama, then poll
  /// /api/tags until it answers (up to ~15 s).
  Future<void> _startOllama() async {
    setState(() => ollamaBusy = true);
    _ollamaLog('Starting Ollama…');
    try {
      final installed = ollamaInstalledPath ?? await _detectOllamaInstalled();
      if (Platform.isMacOS &&
          installed != null &&
          installed.endsWith('.app')) {
        await _spawnLogged('ollama-start', 'open', ['-a', 'Ollama']);
      } else if (Platform.isWindows &&
          installed != null &&
          installed.toLowerCase().endsWith('ollama app.exe')) {
        await _spawnLogged('ollama-start', installed, [],
            mode: ProcessStartMode.detached);
      } else {
        // `ollama serve` on PATH (or the detected binary directly).
        // Windows: ollama.exe is a console app, and a Dart detached
        // spawn hands it a fresh visible console (empty CMD window
        // for as long as it serves) — spawn it hidden instead.
        final serveExe =
            (installed != null && installed.endsWith('ollama.exe')) ||
                    (installed != null && p.basename(installed) == 'ollama')
                ? installed
                : 'ollama';
        if (Platform.isWindows) {
          _spawnHiddenExeLogged('ollama-serve', serveExe, 'serve');
        } else {
          await _spawnLogged('ollama-serve', serveExe, ['serve'],
              mode: ProcessStartMode.detached);
        }
      }
    } catch (e) {
      _ollamaLog('Could not start Ollama automatically ($e). '
          'Open the Ollama app yourself, or run: ollama serve');
      if (mounted) setState(() => ollamaBusy = false);
      return;
    }
    for (var i = 0; i < 30; i++) {
      await Future.delayed(const Duration(milliseconds: 500));
      if (await _fetchOllamaModels() != null) break;
    }
    if (mounted) setState(() => ollamaBusy = false);
    await _checkOllama();
    if (ollamaRunning == true) {
      _ollamaLog('Ollama is running.');
    } else {
      _ollamaLog('Ollama still is not answering at $_ollamaBase. '
          'Open the Ollama app yourself, or run: ollama serve');
    }
  }

  Future<void> _openOllamaDownloadPage() =>
      _openUrl('https://ollama.com/download');

  /// Windows auto-install, File Namer AI style: download the
  /// official OllamaSetup.exe (streamed, with progress), verify it
  /// looks like a Windows executable, and launch it. The user
  /// completes the installer's own steps; nothing is installed
  /// silently behind their back.
  Future<void> _installOllamaWindows() async {
    setState(() {
      ollamaBusy = true;
      ollamaProgress = null;
    });
    _ollamaLog('Downloading Ollama installer from ollama.com…');
    final client = http.Client();
    try {
      final req = http.Request(
          'GET', Uri.parse('https://ollama.com/download/OllamaSetup.exe'));
      req.headers['User-Agent'] = 'PaperTrail-ollama-download';
      final resp = await client.send(req);
      if (resp.statusCode != 200) {
        throw StateError('download failed (HTTP ${resp.statusCode})');
      }
      final total = resp.contentLength ?? 0;
      final chunks = <int>[];
      var got = 0;
      await for (final chunk in resp.stream) {
        chunks.addAll(chunk);
        got += chunk.length;
        if (total > 0 && mounted) {
          setState(() => ollamaProgress = got / total);
        }
      }
      if (chunks.length < 2 || chunks[0] != 0x4D || chunks[1] != 0x5A) {
        throw StateError('downloaded file is not a Windows installer');
      }
      final cacheDir = updateCacheDir();
      await cacheDir.create(recursive: true);
      final dest = File(p.join(cacheDir.path, 'OllamaSetup.exe'));
      diag.log('ollama installer downloaded to '
          '${p.basename(dest.path)} in update cache '
          '(${chunks.length} bytes, MZ header ok)');
      diag.flush();
      await dest.writeAsBytes(chunks);
      _ollamaLog('Launching the Ollama installer — complete its '
          'steps, then come back here and press Check again.');
      await _spawnLogged('ollama-installer', dest.path, [],
          mode: ProcessStartMode.detached);
    } catch (e) {
      _ollamaLog('Automatic download failed ($e). Use the '
          'winget button or the manual steps below.');
    } finally {
      client.close();
      if (mounted) {
        setState(() {
          ollamaBusy = false;
          ollamaProgress = null;
        });
      }
    }
  }

  /// Package-manager install where available: winget on Windows,
  /// Homebrew cask on macOS. Output tail is shown in the setup log
  /// so a failure is diagnosable, never a silent dead end.
  Future<void> _installOllamaPackageManager() async {
    final isWindows = Platform.isWindows;
    final program = isWindows ? 'winget' : 'brew';
    final args = isWindows
        ? [
            'install',
            '-e',
            '--id',
            'Ollama.Ollama',
            '--accept-package-agreements',
            '--accept-source-agreements',
          ]
        : ['install', '--cask', 'ollama'];
    setState(() {
      ollamaBusy = true;
      ollamaProgress = null;
    });
    _ollamaLog('Running: $program ${args.join(' ')} '
        '(this can take a few minutes)…');
    try {
      // winget is a console app: Dart Process.run flashes its
      // console on Windows, so run it hidden via the core.
      final r = isWindows
          ? await _runHiddenLoggedAsync(
                  'ollama-package-install', program, args)
              .then((h) => ProcessResult(0, h.$1, h.$2, h.$3))
          : await _runLogged('ollama-package-install', program, args);
      final out = '${r.stdout}\n${r.stderr}'.trim();
      final tail =
          out.length > 1500 ? out.substring(out.length - 1500) : out;
      if (r.exitCode == 0) {
        _ollamaLog('$program install finished. Checking Ollama…');
        if (mounted) setState(() => ollamaBusy = false);
        await _checkOllama();
        if (ollamaRunning != true) await _startOllama();
      } else {
        _ollamaLog('$program install failed (exit ${r.exitCode}). '
            'Last output:\n$tail\n'
            'Use the download button or the manual steps below.');
      }
    } catch (e) {
      _ollamaLog('$program is not available ($e). Use the '
          'download button or the manual steps below.');
    }
    if (mounted) setState(() => ollamaBusy = false);
  }

  /// The Install Ollama button: best automatic route per platform,
  /// always with the manual guide visible underneath as fallback.
  Future<void> _installOllama() async {
    if (Platform.isWindows) {
      await _installOllamaWindows();
    } else if (Platform.isMacOS) {
      // Homebrew cask when brew exists, else the official download.
      var hasBrew = false;
      try {
        hasBrew = (await _runLogged('ollama-install-brew-check', 'which', ['brew']))
            .exitCode ==
        0;
      } catch (_) {}
      if (hasBrew) {
        await _installOllamaPackageManager();
      } else {
        _ollamaLog('Opening the Ollama download page — install '
            'the Mac app, open it once, then press Check again.');
        await _openOllamaDownloadPage();
      }
    } else {
      _ollamaLog('Opening the Ollama download page — follow the '
          'Linux steps there (or the manual steps below), then '
          'press Check again.');
      await _openOllamaDownloadPage();
    }
  }

  /// Pull the configured vision model via POST /api/pull with
  /// streamed NDJSON progress (status + completed/total bytes).
  Future<void> _pullModel() async {
    final model = settings.model.trim();
    if (model.isEmpty) {
      _ollamaLog('Set a model name first (default qwen2.5vl).');
      return;
    }
    setState(() {
      ollamaBusy = true;
      ollamaProgress = null;
    });
    _ollamaLog('Downloading model $model — this is a multi-GB '
        'download and can take a while…');
    final client = http.Client();
    try {
      final req = http.Request('POST', Uri.parse('$_ollamaBase/api/pull'));
      req.headers['Content-Type'] = 'application/json';
      // "model" is the current API field; "name" is the legacy
      // alias File Namer AI's core sends. Both, for compatibility.
      req.body = jsonEncode({'model': model, 'name': model, 'stream': true});
      final resp = await client.send(req);
      if (resp.statusCode != 200) {
        final body = await resp.stream.bytesToString();
        throw StateError('Ollama returned HTTP ${resp.statusCode}: $body');
      }
      var buffer = '';
      var succeeded = false;
      void handleLine(String line) {
        if (line.trim().isEmpty) return;
        Map<String, dynamic> v;
        try {
          v = jsonDecode(line) as Map<String, dynamic>;
        } catch (_) {
          return;
        }
        final error = v['error'] as String?;
        if (error != null && error.isNotEmpty) {
          throw StateError(error);
        }
        final status = (v['status'] as String?) ?? '';
        if (status == 'success') succeeded = true;
        final total = (v['total'] as num?)?.toDouble() ?? 0;
        final completed = (v['completed'] as num?)?.toDouble() ?? 0;
        if (!mounted) return;
        setState(() {
          if (total > 0) {
            ollamaProgress = (completed / total).clamp(0.0, 1.0);
            ollamaSetupLog = 'Downloading $model: '
                '${(ollamaProgress! * 100).toStringAsFixed(0)}% '
                '(${(completed / 1073741824).toStringAsFixed(2)} / '
                '${(total / 1073741824).toStringAsFixed(2)} GB)'
                '${status.isEmpty ? '' : ' — $status'}';
          } else if (status.isNotEmpty) {
            ollamaSetupLog = 'Downloading $model: $status';
          }
        });
      }

      await for (final text in resp.stream.transform(utf8.decoder)) {
        buffer += text;
        var idx = buffer.indexOf('\n');
        while (idx >= 0) {
          handleLine(buffer.substring(0, idx));
          buffer = buffer.substring(idx + 1);
          idx = buffer.indexOf('\n');
        }
      }
      if (buffer.trim().isNotEmpty) handleLine(buffer);
      if (!succeeded) {
        // Some servers close the stream after the final layer
        // without an explicit success line; verify by listing.
        final models = await _fetchOllamaModels();
        succeeded = models != null &&
            models.any((n) => n == model || n.startsWith('$model:'));
      }
      if (succeeded) {
        _ollamaLog('Model $model downloaded and ready.');
      } else {
        _ollamaLog('Pull finished but $model does not show as '
            'installed — press Check again, or run: ollama pull $model');
      }
    } catch (e) {
      _ollamaLog('Model download failed ($e). Make sure Ollama is '
          'running, then try again — or run: ollama pull $model');
    } finally {
      client.close();
      if (mounted) {
        setState(() {
          ollamaBusy = false;
          ollamaProgress = null;
        });
      }
    }
    await _checkOllama();
  }


  // ---------------------------------------------------------- updates
  //
  // Modeled on Homestead's updater: check GitHub's latest release
  // on opening (no throttle), compare versions numerically, detect
  // same-version patched builds by asset fingerprint, verify the
  // download (exact name/size + SHA-256, fail-closed), then
  // install automatically — silent NSIS + relaunch on Windows,
  // bundle swap + quarantine strip + rollback on macOS, rollback
  // backup + version-marker proof on Windows — with manual
  // reinstall as the fallback. No dismissal blocks an update.
  // This check is the app's only network call besides local
  // Ollama; no files or document contents are uploaded.

  /// Fetch the latest release and this platform's exact asset.
  /// Returns null on 304 (ETag unchanged, periodic checks only).
  /// Throws a StateError with a user-readable message on failure;
  /// rate limits carry their wait in _rateLimitWait.
  Future<
      ({
        String tag,
        Map<String, dynamic> asset,
        String expected,
        String body,
        String manifestUrl,
        Map<String, String> deltaAssetUrls
      })?> _fetchLatestRelease({bool manual = false}) async {
    final headers = {
      'User-Agent': 'PaperTrail',
      'Accept': 'application/vnd.github+json'
    };
    // Manual checks always fetch fresh; periodic checks reuse
    // the ETag so an unchanged release costs a 304.
    if (!manual && _updateState.etag.isNotEmpty) {
      headers['If-None-Match'] = _updateState.etag;
    }
    final resp = await http
        .get(
          Uri.parse(
              'https://api.github.com/repos/shawnrodis/PaperTrail/releases/latest'),
          headers: headers,
        )
        .timeout(const Duration(seconds: 15));
    _lastClockSkewSecs = clockSkewSeconds(
            resp.headers['date'], DateTime.now().toUtc()) ??
        _lastClockSkewSecs;
    if (resp.statusCode == 304) return null;
    if (isRateLimitResponse(
      statusCode: resp.statusCode,
      remaining: resp.headers['x-ratelimit-remaining'],
      retryAfter: resp.headers['retry-after'],
    )) {
      _rateLimitWait = rateLimitDelay(
        retryAfterSeconds: resp.headers['retry-after'],
        resetEpochSeconds: resp.headers['x-ratelimit-reset'],
        nowUtc: DateTime.now().toUtc(),
      );
      diag.log('update check: GitHub rate limit '
          '(HTTP ${resp.statusCode}, '
          'remaining=${resp.headers['x-ratelimit-remaining'] ?? 'unknown'}, '
          'catalog stale since '
          '${_updateState.lastCatalogFetchMs > 0 ? DateTime.fromMillisecondsSinceEpoch(_updateState.lastCatalogFetchMs).toIso8601String() : 'unknown'}, '
          'last successful check '
          '${_updateState.lastSuccessfulCheckMs > 0 ? DateTime.fromMillisecondsSinceEpoch(_updateState.lastSuccessfulCheckMs).toIso8601String() : 'unknown'})');
      diag.flush();
      throw StateError('GitHub rate limit (HTTP ${resp.statusCode})');
    }
    if (resp.statusCode != 200) {
      throw StateError('HTTP ${resp.statusCode}');
    }
    final body = jsonDecode(resp.body) as Map<String, dynamic>;
    if (!releaseIsUsable(
      draft: body['draft'] == true,
      prerelease: body['prerelease'] == true,
    )) {
      // Never install a draft/prerelease; drop the ETag so
      // the next periodic check fetches fresh instead of
      // 304-hiding a later stable release behind this one.
      _updateState.etag = '';
      await saveUpdateState(_updateState);
      throw StateError('latest release is a draft/prerelease, skipped');
    }
    final tag =
        ((body['tag_name'] as String?) ?? '').replaceAll(RegExp(r'^v'), '');
    if (tag.isEmpty) throw StateError('no releases found');
    // Exact asset name, per platform — never a zip or a stray file.
    // Windows: PaperTrail-Setup-vX.Y.Z.exe. macOS: PaperTrail-vX.Y.Z.dmg.
    final expected = expectedUpdateAssetName(tag, Platform.isMacOS);
    final asset = selectUpdateAsset((body['assets'] as List?) ?? [], expected);
    final assetUrl =
        asset == null ? '' : (asset['browser_download_url'] as String?) ?? '';
    if (asset == null || assetUrl.isEmpty) {
      // The ETag must not be kept here: a 304 on the next
      // periodic check would hide this asset appearing later
      // (for example the Mac DMG still uploading). Clear it
      // so the next check fetches fresh.
      _updateState.etag = '';
      await saveUpdateState(_updateState);
      diag.log('update check: asset $expected missing on '
          'v$tag; ETag cleared so the next check refetches');
      diag.flush();
      throw StateError('update file $expected not found on the releases page');
    }
    // ETag is stored only after tag + exact asset validated.
    final etag = resp.headers['etag'] ?? '';
    if (etag.isNotEmpty && etag != _updateState.etag) {
      _updateState.etag = etag;
    }
    _updateState.lastCatalogFetchMs =
        DateTime.now().millisecondsSinceEpoch;
    _updateState.lastCatalogTag = tag;
    await saveUpdateState(_updateState);
    // Delta manifest + delta assets ride the same listing;
    // absent is normal (older release, producer skipped) and
    // simply means the full download.
    var manifestUrl = '';
    final deltaAssetUrls = <String, String>{};
    for (final a in (body['assets'] as List?) ?? []) {
      if (a is! Map<String, dynamic>) continue;
      final name = (a['name'] as String?) ?? '';
      final url = (a['browser_download_url'] as String?) ?? '';
      if (url.isEmpty) continue;
      if (name == deltaManifestAssetName) {
        manifestUrl = url;
      } else if (name.endsWith('.delta') && isSafeDeltaAssetName(name)) {
        deltaAssetUrls[name] = url;
      }
    }
    return (
      tag: tag,
      asset: asset,
      expected: expected,
      body: (body['body'] as String?) ?? '',
      manifestUrl: manifestUrl,
      deltaAssetUrls: deltaAssetUrls
    );
  }

  void _recordLatestAsset(
      String tag,
      Map<String, dynamic> asset,
      String expected, {
      String manifestUrl = '',
      Map<String, String> deltaAssetUrls = const {},
    }) {
    updateTag = tag;
    updateAssetUrl = (asset['browser_download_url'] as String?) ?? '';
    updateAssetName = expected;
    updateAssetSize = (asset['size'] as int?) ?? 0;
    updateAssetDigest = (asset['digest'] as String?) ?? '';
    updateFingerprint = fingerprintFromAsset(asset);
    updateManifestUrl = manifestUrl;
    updateDeltaAssetUrls = deltaAssetUrls;
    _updateDeltaStatus = '';
  }

  void _clearLatestAsset() {
    updateTag = null;
    updateAssetUrl = '';
    updateAssetName = '';
    updateAssetSize = 0;
    updateAssetDigest = '';
    updateFingerprint = '';
    updateIsPatch = false;
    updateManualPath = null;
    updateStage = null;
    _updateDeferReason = '';
    updateManifestUrl = '';
    updateDeltaAssetUrls = {};
    _updateDeltaStatus = '';
  }

  void _setUpdateDiag(String line) {
    _updateDiagLine =
        'Updater: v$appVersion · ${machineRole(Platform.localHostname)} · $line';
    diag.log('updater: $line');
    diag.flush();
  }

  /// Periodic checks while open: ~10 min after success,
  /// exponential backoff after failure, jitter either way
  /// (policy in lib/updater.dart, unit-tested).
  void _scheduleNextCheck([Duration? override]) {
    _updateCheckTimer?.cancel();
    final delay = override ??
        updateCheckDelay(_updateFailures, _updateRandom.nextDouble());
    _updateCheckTimer = Timer(delay, () {
      if (mounted) _checkUpdates();
    });
  }

  void _scheduleDeferRecheck() {
    _updateDeferTimer?.cancel();
    _updateDeferTimer =
        Timer(const Duration(minutes: deferRecheckMinutes), () {
      if (mounted) _maybeAutoInstall();
    });
  }

  /// Best-effort fullscreen probe: an automatic restart must
  /// not pop over a fullscreen game/video. Any probe failure
  /// reads as not-fullscreen, so updates are never wedged by it.
  Future<bool> _isFullscreen() async {
    try {
      if (Platform.isWindows) {
        // user32 probe in the core — never a hidden
        // PowerShell Add-Type P/Invoke child.
        return RustBridge.isFullscreen();
      }
      if (Platform.isMacOS) {
        const script = 'tell application "System Events" to set frontApp '
            'to first application process whose frontmost is true\n'
            'if name of frontApp is "PaperTrail" then return "false"\n'
            'tell application "Finder" to set db to bounds of window of desktop\n'
            'tell application "System Events" to set wb to '
            '(position of window 1 of frontApp) & (size of window 1 of frontApp)\n'
            'if (item 3 of wb) >= (item 3 of db) and '
            '(item 4 of wb) >= (item 4 of db) then return "true"\n'
            'return "false"';
        final r = await _runLogged('fullscreen-probe', 'osascript', ['-e', script])
            .timeout(const Duration(seconds: 10));
        return r.stdout.toString().trim() == 'true';
      }
    } catch (_) {}
    return false;
  }

  /// Automatic update, no press. Busy work holds everything;
  /// otherwise the download/verify runs
  /// right away in the background -- including over a
  /// fullscreen game, paced low-I/O with
  /// no window raise or prompt -- and only the restart waits
  /// for a safe moment, swapping the staged verified installer
  /// in then. A deferred restart re-evaluates every few minutes
  /// against the cached asset (no network, no re-download);
  /// the periodic check keeps the asset itself fresh.
  Future<void> _maybeAutoInstall() async {
    if (!mounted ||
        updateTag == null ||
        updateDownloading ||
        updateStage != null ||
        updateManualPath != null) {
      return;
    }
    // A manual install deferred by busy work keeps its bypass:
    // once work finishes it installs immediately, the fullscreen
    // gate notwithstanding. A periodic check must not lose it.
    if (_manualInstallPending) {
      if (_updateBusy) {
        _scheduleDeferRecheck();
        return;
      }
      _manualInstallPending = false;
      await _downloadAndInstallUpdate(manual: true);
      return;
    }
    final decision = autoUpdateDecision(
      manual: false,
      busy: _updateBusy,
      fullscreen: await _isFullscreen(),
    );
    if (!mounted || updateTag == null) return;
    final pendingPath = _pendingInstallPath;
    final hasPending =
        pendingPath != null && await File(pendingPath).exists();
    if (!mounted || updateTag == null) return;
    if (decision.action == 'install') {
      _setUpdateDiag('v$updateTag auto-installing (${decision.reason})');
      if (hasPending && await _verifyStagedFile(File(pendingPath!))) {
        _pendingInstallPath = null;
        setState(() {
          _updateDeferReason = '';
          updateDownloading = true;
          updateProgress = 1;
        });
        try {
          await _installDownloaded(File(pendingPath));
        } catch (e) {
          _setUpdateDiag('pending install failed: $e');
          _unlockUpdater('pending install failed');
          if (mounted) {
            setState(() {
              updateDownloading = false;
              updateStatus = 'Update failed ($e) — try Update now again.';
            });
          }
        }
        return;
      }
      if (hasPending) {
        // Staged file no longer verifies (tampered/truncated in
        // temp): never install it; download fresh below.
        _setUpdateDiag('staged installer failed re-verification; '
            'downloading fresh');
        _pendingInstallPath = null;
        try {
          await File(pendingPath!).delete();
        } catch (_) {}
      }
      setState(() {
        _updateDeferReason = '';
        updateStatus =
            'Update v$updateTag found — downloading and installing automatically…';
      });
      await _downloadAndInstallUpdate(manual: false);
      return;
    }
    // Deferred restart. Busy work also holds the download; a
    // fullscreen app does not -- download/verify
    // silently in the background now (the post-download check
    // in _downloadAndInstallUpdate stages the verified file and
    // defers the restart), unless it is already staged.
    if (!_updateBusy && !hasPending) {
      setState(() {
        _updateDeferReason = decision.reason;
        updateStatus = 'Update v$updateTag found — downloading in '
            'the background; restart ${decision.reason}. '
            'Update now in Settings installs immediately.';
      });
      await _downloadAndInstallUpdate(manual: false);
      return;
    }
    if (_updateDeferReason != decision.reason) {
      _setUpdateDiag('v$updateTag deferred: ${decision.reason}');
    }
    setState(() {
      _updateDeferReason = decision.reason;
      updateStatus = 'Update v$updateTag ready — ${decision.reason}. '
          'Update now in Settings installs immediately.';
    });
    _scheduleDeferRecheck();
  }

  /// Reconcile a pending update against the build actually
  /// running. Landed = helper promoted the marker, or (manual
  /// installer) the pending version is the running version.
  /// Landed + no prior attempt: count the attempt and proof in
  /// _proveFirstLaunch. Landed + attempt already counted: the
  /// new build crashed before proof — roll back to the kept
  /// backup, block that build from auto-reinstalling, exit.
  /// Not landed: count the failure (auto-blocked after two).
  Future<void> _reconcilePendingUpdate() async {
    try {
      final helperLog = File(p.join(updateCacheDir().path,
          'papertrail-update-helper.log'));
      // Legacy temp helper log from before the cache move.
      final legacyHelperLog = File(p.join(Directory.systemTemp.path,
          'papertrail-update-helper.log'));
      if (await helperLog.exists()) {
        final lines = (await helperLog.readAsString())
            .trim().split('\n');
        for (final line in lines.length > 40
            ? lines.sublist(lines.length - 40) : lines) {
          diag.log('update $line');
        }
        await helperLog.delete();
      } else if (await legacyHelperLog.exists()) {
        final lines = (await legacyHelperLog.readAsString())
            .trim().split('\n');
        for (final line in lines.length > 40
            ? lines.sublist(lines.length - 40) : lines) {
          diag.log('update $line');
        }
        await legacyHelperLog.delete();
      }
    } catch (_) {}
    final pending = await loadPendingUpdate();
    if (pending == null || pending.fingerprint.isEmpty) {
      // No pending record: an installed marker left by a build
      // from before the guard existed still records what
      // landed, exactly as loadUpdateState used to.
      try {
        final marker = await _installedMarkerFile();
        if (await marker.exists()) {
          final fp = (await marker.readAsString()).trim();
          if (fp.isNotEmpty) {
            _updateState.installedFingerprint = fp;
            _updateState.changelogVersion = appVersion;
            _updateState.changelogDismissed = false;
            await saveUpdateState(_updateState);
          }
          await marker.delete();
        }
        final pendingMarker = await _pendingMarkerFile();
        if (await pendingMarker.exists()) await pendingMarker.delete();
      } catch (_) {}
      return;
    }
    var markerFp = '';
    try {
      final marker = await _installedMarkerFile();
      if (await marker.exists()) {
        markerFp = (await marker.readAsString()).trim();
      }
    } catch (_) {}
    final landed = markerFp == pending.fingerprint ||
        (markerFp.isEmpty &&
            updateVersionSame(pending.version, appVersion) &&
            pending.fingerprint.startsWith(
                '${expectedUpdateAssetName(appVersion, Platform.isMacOS)}|') &&
            _updateState.installedFingerprint != pending.fingerprint &&
            pending.attempts > 0);
    // A manual-installer landing has attempts == 0 and no
    // marker; version equality alone cannot tell it from a
    // same-version patch that never landed, so only the
    // marker (or a counted attempt) proves a patch. A newer
    // version running proves itself.
    final landedNewer = markerFp.isEmpty &&
        pending.attempts == 0 &&
        updateVersionSame(pending.version, appVersion) &&
        _updateState.installedFingerprint.isNotEmpty &&
        !_updateState.installedFingerprint.startsWith(
            '${expectedUpdateAssetName(appVersion, Platform.isMacOS)}|');
    if (landed || landedNewer) {
      if (firstLaunchDecision(pending.attempts) ==
          FirstLaunchDecision.rollback) {
        diag.log('update: v${pending.version} crashed on first '
            'launch; rolling back');
        diag.flush();
        _updateState.failedFingerprint = pending.fingerprint;
        _updateState.failedCount = 2;
        _updateState.failedAtMs =
            DateTime.now().millisecondsSinceEpoch;
        await saveUpdateState(_updateState);
        await clearPendingUpdate();
        try {
          final marker = await _installedMarkerFile();
          if (await marker.exists()) await marker.delete();
        } catch (_) {}
        await _rollbackPending(pending);
        return; // _rollbackPending exits on success
      }
      pending.attempts++;
      await savePendingUpdate(pending);
      _pendingProof = pending;
      diag.log('landed-proof: landed=true '
          'marker=${markerFp.isEmpty ? 'absent' : 'present'} '
          'attempts=${pending.attempts} '
          '${shortFingerprint(pending.fingerprint)}');
      diag.log('update: first launch of v${pending.version} '
          'after update; proof pending');
      diag.flush();
      return;
    }
    // Not landed: install failed / rolled back / never ran.
    diag.log('landed-proof: landed=false '
        'marker=${markerFp.isEmpty ? 'absent' : 'present'} '
        'attempts=${pending.attempts} '
        '${shortFingerprint(pending.fingerprint)}');
    diag.log('update: v${pending.version} did not land; '
        'counting the failure');
    diag.flush();
    final quarantineExpired = _updateState.failedAtMs > 0 &&
        DateTime.now().millisecondsSinceEpoch - _updateState.failedAtMs >
            const Duration(hours: 24).inMilliseconds;
    if (_updateState.failedFingerprint == pending.fingerprint &&
        !quarantineExpired) {
      _updateState.failedCount++;
    } else {
      _updateState.failedFingerprint = pending.fingerprint;
      _updateState.failedCount = 1;
    }
    _updateState.failedAtMs = DateTime.now().millisecondsSinceEpoch;
    await saveUpdateState(_updateState);
    if (updateLoopSuspected(
      fingerprint: pending.fingerprint,
      failedFingerprint: _updateState.failedFingerprint,
      failedCount: _updateState.failedCount,
    )) {
      diag.log('update-loop suspected: '
          'failed_count=${_updateState.failedCount} '
          '${shortFingerprint(pending.fingerprint)} '
          'auto-retry backoff applies, manual Reinstall bypasses');
      diag.flush();
    }
    await clearPendingUpdate();
    try {
      final marker = await _installedMarkerFile();
      if (await marker.exists()) await marker.delete();
    } catch (_) {}
  }

  Future<void> _proveFirstLaunch() async {
    final pending = _pendingProof;
    if (pending == null) return;
    _pendingProof = null;
    _updateState.installedFingerprint = pending.fingerprint;
    if (_updateState.failedFingerprint == pending.fingerprint) {
      _updateState.failedFingerprint = '';
      _updateState.failedCount = 0;
      _updateState.failedAtMs = 0;
    }
    _updateState.changelogVersion = appVersion;
    _updateState.changelogDismissed = false;
    await saveUpdateState(_updateState);
    await clearPendingUpdate();
    try {
      final marker = await _installedMarkerFile();
      if (await marker.exists()) await marker.delete();
    } catch (_) {}
    // Proven: the rollback backup has done its job.
    try {
      if (pending.backupPath.isNotEmpty) {
        final backup = Directory(pending.backupPath);
        if (await backup.exists()) await backup.delete(recursive: true);
      }
    } catch (_) {}
    diag.log('landed-proof: proven=true '
        '${shortFingerprint(pending.fingerprint)}');
    diag.log('update: v${pending.version} proven on first launch');
    diag.flush();
    if (mounted) setState(() {});
  }

  /// Spawn the GUI update helper (no console at all) from a
  /// copy in the LocalAppData update cache, so the
  /// installer can overwrite the install folder. Returns
  /// pid, or null when the helper exe is not present —
  /// that absence is logged as quarantine-suspected and
  /// the caller falls back to the manual installer GUI
  /// (never a .bat).
  Future<int?> _spawnUpdateHelper(Map<String, dynamic> job) async {
    final helperSrc = File(p.join(p.dirname(Platform.resolvedExecutable),
        'PaperTrailUpdateHelper.exe'));
    if (!await helperSrc.exists()) {
      diag.log('defender-check: PaperTrailUpdateHelper.exe '
          'missing beside the app exe '
          'quarantine_suspected=true exe_missing=true; '
          'manual installer fallback');
      diag.flush();
      return null;
    }
    final cacheDir = updateCacheDir();
    await cacheDir.create(recursive: true);
    final helperCopy =
        File(p.join(cacheDir.path, 'PaperTrailUpdateHelper.exe'));
    await helperSrc.copy(helperCopy.path);
    final jobFile =
        File(p.join(cacheDir.path, 'papertrail-update-job.json'));
    job['log'] = p.join(cacheDir.path, 'papertrail-update-helper.log');
    await jobFile.writeAsString(jsonEncode(job));
    diag.log('update helper staged: PaperTrailUpdateHelper.exe '
        'in update cache, mode=${job['mode']}');
    diag.flush();
    return _spawnHiddenExeLogged(
        'update-helper-${job['mode']}', helperCopy.path, jobFile.path);
  }

  Future<void> _rollbackPending(PendingUpdate pending) async {
    try {
      if (Platform.isMacOS) {
        final bundle = macBundleFromExe(Platform.resolvedExecutable);
        if (bundle == null || pending.backupPath.isEmpty) return;
        final helper = File(p.join(Directory.systemTemp.path,
            'papertrail-rollback-helper.sh'));
        await helper.writeAsString(macRollbackHelperScript);
        try {
          await _runLogged('update-rollback-mac-chmod', 'chmod', ['755', helper.path]);
        } catch (_) {}
        await _spawnLogged(
          'update-rollback-mac-helper',
          '/bin/sh',
          [
            helper.path,
            '$pid',
            bundle,
            pending.backupPath,
            p.join(Directory.systemTemp.path, 'papertrail-rollback.log'),
          ],
          mode: ProcessStartMode.detached,
        );
        exit(0);
      } else {
        final exePath = Platform.resolvedExecutable;
        final installDir = p.dirname(exePath);
        final helperPid = await _spawnUpdateHelper({
          'mode': 'rollback',
          'pid': pid,
          'install_dir': installDir,
          'exe': exePath,
          'backup_dir': pending.backupPath,
        });
        if (helperPid != null) {
          diag.log('update rollback: helper spawned pid=$helperPid '
              'mode=create_no_window exe=PaperTrailUpdateHelper.exe');
          diag.flush();
          exit(0);
        }
        diag.log('update rollback: helper unavailable '
            '(quarantine_suspected=true); keeping the new '
            'build running instead of stranding the user');
        diag.flush();
      }
    } catch (e) {
      diag.log('update rollback failed to spawn: $e [${errorCodeOf(e)}]');
      diag.flush();
    }
  }

  DateTime? _lastCheckAttemptAt;
  Timer? _heartbeatTimer;
  Timer? _stallTimer;
  DateTime? _lastStallTick;
  final StallWatchdog _stallWatchdog = StallWatchdog();
  int? _lastClockSkewSecs;

  String _healthLine() => healthLine(
        app: 'PaperTrail',
        version: appVersion,
        build: coreVersion ?? 'unknown',
        os: '${Platform.operatingSystem} '
            '${Platform.operatingSystemVersion}',
        uptimeSecs:
            DateTime.now().difference(_sessionStart).inSeconds,
        updateStatus: updateStatus,
      );

  /// UI freeze watchdog: a 250ms heartbeat on the UI isolate;
  /// if it fires over 2s late the isolate was blocked (or
  /// the machine slept). Deduped inside the watchdog.
  void _startStallWatchdog() {
    _stallTimer?.cancel();
    _lastStallTick = DateTime.now();
    _stallTimer =
        Timer.periodic(const Duration(milliseconds: 250), (_) {
      final now = DateTime.now();
      final last = _lastStallTick;
      _lastStallTick = now;
      if (last == null) return;
      final line = _stallWatchdog.observe(
          now.difference(last), now);
      if (line != null) {
        diag.log(line);
        diag.flush();
      }
    });
  }

  /// Before an update download/install: free disk on the
  /// update-cache volume + clock skew vs GitHub's Date
  /// header (last seen on a check when no header is in
  /// hand). Warnings only; never blocks the update.
  void _logUpdatePreflight({String? dateHeader}) {
    final skew = clockSkewSeconds(
            dateHeader, DateTime.now().toUtc()) ??
        _lastClockSkewSecs;
    if (skew != null) _lastClockSkewSecs = skew;
    diag.log(updatePreflightLine(
      freeBytes: RustBridge.freeDiskBytes(updateCacheDir().path),
      neededBytes: updateNeededBytes(updateAssetSize),
      skewSecs: skew,
    ));
    diag.flush();
  }

  final ActionLogThrottle _actionThrottle = ActionLogThrottle();
  int _lastTabLogged = -1;

  /// Screen-enter line (tab mismatch diagnosis): which
  /// screen the user is actually on, throttled/sanitized.
  void _logNav(String screen) {
    final name = sanitizeActionName(screen);
    if (!_actionThrottle.allow('nav:$name', DateTime.now())) return;
    diag.log('nav enter: screen=$name');
    diag.flush();
  }

  /// Button hit + outcome. [result] is a short outcome slug
  /// (started/ok/failed/skipped), never user content.
  void _logAction(String action, String result) {
    final name = sanitizeActionName(action);
    if (!_actionThrottle.allow('action:$name:$result', DateTime.now())) {
      return;
    }
    diag.log('action: $name result=${sanitizeActionName(result)}');
    diag.flush();
  }

  void _onTabChanged(List<String> names) {
    if (_tabs.indexIsChanging) return;
    final i = _tabs.index;
    if (i == _lastTabLogged || i < 0 || i >= names.length) return;
    _lastTabLogged = i;
    _logNav(names[i]);
  }


  // Button lock: set synchronously on press / update start,
  // before any await, so a double-click in the same frame
  // cannot retrigger. Cleared only at a terminal state,
  // with the reason logged.
  bool _updatePressed = false;
  bool get _updaterLocked => updateActionLocked(
        pressed: _updatePressed,
        checking: updateChecking,
        downloading: updateDownloading,
        installing: updateStage != null,
      );
  void _lockUpdater(String reason) {
    if (_updatePressed) return;
    _updatePressed = true;
    diag.log('updater buttons locked: $reason');
    diag.flush();
    if (mounted) setState(() {});
  }

  void _unlockUpdater(String reason) {
    if (!_updatePressed) return;
    _updatePressed = false;
    diag.log('updater buttons unlocked: $reason');
    diag.flush();
    if (mounted) setState(() {});
  }

  Widget _updaterButtonChild(String label) {
    if (!_updaterLocked) return Text(label);
    return Row(mainAxisSize: MainAxisSize.min, children: [
      const SizedBox(
        width: 14,
        height: 14,
        child: CircularProgressIndicator(strokeWidth: 2),
      ),
      const SizedBox(width: 8),
      Text(updateLockedLabel(
        checking: updateChecking,
        downloading: updateDownloading,
        installing: updateStage != null,
        progress: updateProgress,
      )),
    ]);
  }


  /// Idle heartbeat every 10 min: proves the hidden/tray app
  /// is alive and carries update-catalog freshness, so a log
  /// gap means sleep/hang, not quiet success.
  void _startHeartbeat() {
    _heartbeatTimer?.cancel();
    _heartbeatTimer = Timer.periodic(const Duration(minutes: 10), (_) {
      if (!mounted) return;
      diag.log('heartbeat uptime='
          '${DateTime.now().difference(_sessionStart).inMinutes}m '
          'busy=$_updateBusy checking=$updateChecking '
          'downloading=$updateDownloading '
          'last_successful_check_age='
          '${ageLabel(_updateState.lastSuccessfulCheckMs > 0 ? DateTime.fromMillisecondsSinceEpoch(_updateState.lastSuccessfulCheckMs) : null, DateTime.now())} '
          'catalog_age='
          '${ageLabel(_updateState.lastCatalogFetchMs > 0 ? DateTime.fromMillisecondsSinceEpoch(_updateState.lastCatalogFetchMs) : null, DateTime.now())} '
          'catalog_tag=${_updateState.lastCatalogTag.isEmpty ? 'unknown' : 'v${_updateState.lastCatalogTag}'}');
      diag.flush();
    });
  }

  Future<void> _checkUpdates(
      {bool manual = false,
      bool fresh = false,
      String trigger = 'periodic'}) async {
    if (!mounted) return;
    if (updateChecking || updateDownloading) {
      diag.log('update check skipped (${manual ? 'manual' : trigger}): '
          '${updateDownloading ? 'download in progress' : 'check already running'} (deduped)');
      diag.flush();
      _scheduleNextCheck();
      return;
    }
    if (manual) _lockUpdater('check pressed');
    _lastCheckAttemptAt = DateTime.now();
    diag.log('update check started: trigger=${manual ? 'manual' : trigger} '
        'fresh=${manual || fresh} '
        'catalog_age=${ageLabel(_updateState.lastCatalogFetchMs > 0 ? DateTime.fromMillisecondsSinceEpoch(_updateState.lastCatalogFetchMs) : null, DateTime.now())} '
        'last_successful_check=${_updateState.lastSuccessfulCheckMs > 0 ? DateTime.fromMillisecondsSinceEpoch(_updateState.lastSuccessfulCheckMs).toIso8601String() : 'unknown'}');
    diag.flush();
    setState(() {
      updateChecking = true;
      updateStatus = 'Checking…';
    });
    var available = false;
    var blocked = false;
    try {
      // Opening check fetches fresh: a 304 there would strand an
      // update found (and deferred) in a previous session.
      final latest = await _fetchLatestRelease(manual: manual || fresh);
      if (latest == null) {
        // 304: release unchanged since the last check. A deferred
        // install keeps its defer timer; nothing to redo.
        _updateFailures = 0;
        _updateState.lastSuccessfulCheckMs =
            DateTime.now().millisecondsSinceEpoch;
        await saveUpdateState(_updateState);
        _setUpdateDiag('checked, release unchanged (ETag), '
            'catalog_age=${ageLabel(_updateState.lastCatalogFetchMs > 0 ? DateTime.fromMillisecondsSinceEpoch(_updateState.lastCatalogFetchMs) : null, DateTime.now())} '
            'catalog_tag=${_updateState.lastCatalogTag.isEmpty ? 'unknown' : 'v${_updateState.lastCatalogTag}'}');
        if (mounted) {
          setState(() {
            updateChecking = false;
            if (updateTag == null) {
              updateStatus = 'Up to date (v$appVersion).';
            }
          });
        }
        _scheduleNextCheck();
        _unlockUpdater('up to date (ETag unchanged)');
        return;
      }
      final tag = latest.tag;
      final fingerprint = fingerprintFromAsset(latest.asset);
      // Baseline: first sighting on this version, or this copy
      // was installed after the asset was uploaded (manual
      // install of the patched build) — re-baseline instead of
      // reinstalling itself. version.txt beside the exe is
      // written at install time; the exe time is the fallback.
      DateTime? installMarkerTime;
      try {
        final marker =
            File(p.join(p.dirname(Platform.resolvedExecutable), 'version.txt'));
        installMarkerTime = marker.existsSync()
            ? marker.statSync().modified
            : File(Platform.resolvedExecutable).statSync().modified;
      } catch (_) {}
      if (shouldRebaselineInstalled(
        sameVersion: updateVersionSame(tag, appVersion),
        installedFingerprint: _updateState.installedFingerprint,
        expectedAssetName:
            expectedUpdateAssetName(appVersion, Platform.isMacOS),
        installMarkerTime: installMarkerTime,
        assetUpdatedAt:
            DateTime.tryParse((latest.asset['updated_at'] as String?) ?? ''),
      )) {
        if (_updateState.installedFingerprint != fingerprint) {
          diag.log('update check: installed baseline set to '
              '${shortFingerprint(fingerprint)} '
              '(first sighting or installed after upload)');
        }
        _updateState.installedFingerprint = fingerprint;
        await saveUpdateState(_updateState);
      }
      final newer = updateVersionNewer(tag, appVersion);
      final patched = patchAvailable(
        latestVersion: tag,
        currentVersion: appVersion,
        installedFingerprint: _updateState.installedFingerprint,
        latestFingerprint: fingerprint,
      );
      // A build that failed to land / crashed on first launch
      // is not auto-retried; manual Check/Reinstall still
      // installs it.
      // Quarantine is per-fingerprint and expires after 24h:
      // a same-version patch that failed to land must not
      // block auto-retry forever, and a new fingerprint is
      // never blocked by an old one's failures.
      blocked = autoRetryBlocked(
        manual: manual,
        fingerprint: fingerprint,
        failedFingerprint: _updateState.failedFingerprint,
        failedCount: _updateState.failedCount,
        failedAtMs: _updateState.failedAtMs,
        nowMs: DateTime.now().millisecondsSinceEpoch,
      );
      _updateFailures = 0;
      _updateState.lastSuccessfulCheckMs =
          DateTime.now().millisecondsSinceEpoch;
      await saveUpdateState(_updateState);
      _setUpdateDiag('checked ${DateTime.now().toIso8601String()}, '
          'latest v$tag, running v$appVersion, '
          'latest ${shortFingerprint(fingerprint)}, '
          'installed ${shortFingerprint(_updateState.installedFingerprint)}, '
          '${newer ? 'newer version available' : patched ? 'patched build available' : 'up to date'}'
          '${blocked ? ' (auto blocked after failures)' : ''}');
      if (!mounted) return;
      setState(() {
        // Keep the release notes for the changelog note/banner.
        updateReleaseBody = latest.body;
        updateReleaseBodyTag = tag;
        if (newer || patched) {
          _recordLatestAsset(tag, latest.asset, latest.expected,
              manifestUrl: latest.manifestUrl,
              deltaAssetUrls: latest.deltaAssetUrls);
          updateIsPatch = patched;
          updateStatus = blocked
              ? 'Update v$tag failed before; auto-retry pauses for a day. Use Reinstall / patch to try now.'
              : updateIsPatch
                  ? 'Patched build available — v$tag was rebuilt since you installed it.'
                  : 'Update available: v$tag (you have v$appVersion).';
          available = true;
        } else {
          _clearLatestAsset();
          updateStatus = 'Up to date (v$appVersion).';
        }
      });
    } catch (e) {
      final msg = e is StateError ? e.message : '$e';
      _updateFailures++;
      _setUpdateDiag(
          'check failed ($msg) [${errorCodeOf(e)}], failure #$_updateFailures, backing off, '
          'catalog stale since ${_updateState.lastCatalogFetchMs > 0 ? DateTime.fromMillisecondsSinceEpoch(_updateState.lastCatalogFetchMs).toIso8601String() : 'unknown'}');
      if (mounted) {
        setState(() => updateStatus = 'Could not check for updates ($msg).');
      }
      if (mounted) setState(() => updateChecking = false);
      _unlockUpdater('check failed');
      _scheduleNextCheck(_rateLimitWait);
      _rateLimitWait = null;
      return;
    }
    if (mounted) setState(() => updateChecking = false);
    _scheduleNextCheck();
    if (!available || blocked) {
      _unlockUpdater(blocked ? 'update blocked after failures' : 'up to date');
      return;
    }
    // Manual Check installs right away (busy work still defers,
    // keeping the bypass); automatic installs at a safe moment.
    if (manual) {
      await _downloadAndInstallUpdate(manual: true);
    } else {
      await _maybeAutoInstall();
    }
  }

  Future<void> _dismissChangelog() async {
    _logAction('dismiss-changelog', 'hit');
    _updateState.changelogDismissed = true;
    await saveUpdateState(_updateState);
    if (mounted) setState(() {});
  }

  // Reinstall / patch: download the latest release and install it
  // over this copy, even when it is the same version — the repair
  // path for a broken install, and the manual fallback when an
  // automatic update fails. A newer release simply updates; an
  // older one is refused so a reinstall can never downgrade.
  Future<void> _reinstallPatch() async {
    if (updateChecking || updateDownloading) {
      diag.log('reinstall skipped: '
          '${updateDownloading ? 'download in progress' : 'check already running'} (deduped)');
      diag.flush();
      return;
    }
    _lockUpdater('reinstall pressed');
    diag.log('reinstall started: trigger=manual');
    diag.flush();
    setState(() {
      updateChecking = true;
      updateStatus = 'Preparing reinstall…';
      _clearLatestAsset();
    });
    try {
      final latest = await _fetchLatestRelease(manual: true);
      if (latest == null) throw StateError('no release data');
      final tag = latest.tag;
      if (updateVersionNewer(appVersion, tag)) {
        diag.log('reinstall skipped: latest v$tag is older than '
            'running v$appVersion');
        diag.flush();
        if (mounted) {
          setState(() => updateStatus =
              'Latest release is v$tag, older than your v$appVersion — reinstall skipped so it cannot downgrade you.');
        }
        _unlockUpdater('reinstall skipped, latest is older');
      } else {
        if (!mounted) return;
        setState(() {
          updateReleaseBody = latest.body;
          updateReleaseBodyTag = tag;
          _recordLatestAsset(tag, latest.asset, latest.expected,
              manifestUrl: latest.manifestUrl,
              deltaAssetUrls: latest.deltaAssetUrls);
          updateIsPatch = updateVersionSame(tag, appVersion);
          updateStatus = updateVersionNewer(tag, appVersion)
              ? 'Installing v$tag (you have v$appVersion) — downloading…'
              : 'Reinstalling v$tag over this copy — downloading…';
        });
        setState(() => updateChecking = false);
        await _downloadAndInstallUpdate(manual: true);
        return;
      }
    } catch (e) {
      final msg = e is StateError ? e.message : '$e';
      diag.log('reinstall prepare failed: $msg');
      diag.flush();
      if (mounted) {
        setState(() => updateStatus = 'Could not prepare reinstall ($msg).');
      }
      _unlockUpdater('reinstall prepare failed');
    }
    if (mounted) setState(() => updateChecking = false);
  }

  /// Re-verify a staged download from disk (exact size + SHA-256,
  /// fail-closed) before it is installed at the safe moment: the
  /// temp file sat unverified since download, so it must prove
  /// itself again.
  Future<bool> _verifyStagedFile(File f) async {
    try {
      if (updateAssetSize <= 0 || await f.length() != updateAssetSize) {
        return false;
      }
      crypto.Digest? digest;
      final hashSink = crypto.sha256.startChunkedConversion(
          ChunkedConversionSink<crypto.Digest>.withCallback(
              (digests) => digest = digests.single));
      await for (final chunk in f.openRead()) {
        hashSink.add(chunk);
      }
      hashSink.close();
      return sha256Matches(updateAssetDigest, digest?.toString() ?? '');
    } catch (_) {
      return false;
    }
  }

  // ---------------------------------------------------- delta updates
  //
  // The last verified installer/DMG is retained in the update
  // cache as the delta base (bytes + sidecar metadata). A new
  // release's delta-manifest.json may carry a bsdiff patch
  // from that exact base; the patch is downloaded, hash-
  // verified, applied in the Rust core, and the reconstruction
  // is hash-verified against the full asset digest before it
  // is renamed to the real asset name. Every failure path
  // logs a reason slug and falls back to the full download —
  // a partial or unverified file is never installed, and the
  // landed-proof / clear-mark / backoff machinery downstream
  // is untouched (it sees the same verified dest either way).

  String get _deltaPlatform => Platform.isMacOS ? 'macos' : 'windows';

  File _deltaBaseFile() => File(
      p.join(updateCacheDir().path, 'delta-base-$_deltaPlatform.bin'));

  File _deltaBaseMetaFile() => File(
      p.join(updateCacheDir().path, 'delta-base-$_deltaPlatform.json'));

  /// Streaming SHA-256 hex of [f] (the base/reconstruction is
  /// ~100 MB; never load it whole in Dart).
  Future<String> _hashFileHex(File f) async {
    crypto.Digest? digest;
    final hashSink = crypto.sha256.startChunkedConversion(
        ChunkedConversionSink<crypto.Digest>.withCallback(
            (digests) => digest = digests.single));
    await for (final chunk in f.openRead()) {
      hashSink.add(chunk);
    }
    hashSink.close();
    return digest?.toString() ?? '';
  }

  /// Startup/cache instrumentation: is a delta base retained,
  /// and does its metadata agree with the bytes on disk?
  /// (Size only here; the full hash is checked before use.)
  Future<void> _logDeltaCacheState(String when) async {
    try {
      final base = _deltaBaseFile();
      final metaFile = _deltaBaseMetaFile();
      final meta = await metaFile.exists()
          ? parseDeltaBaseMeta(
              jsonDecode(await metaFile.readAsString()))
          : null;
      final baseExists = await base.exists();
      final baseSize = baseExists ? await base.length() : 0;
      diag.log('delta cache ($when): '
          'base_exists=$baseExists base_size=$baseSize '
          'meta=${meta == null ? 'missing' : 'sha=${meta.sha256.substring(0, 12)} size=${meta.size}'} '
          'consistent=${baseExists && meta != null && meta.size == baseSize}');
      diag.flush();
    } catch (e) {
      diag.log('delta cache ($when): state check failed '
          '[${errorCodeOf(e)}]');
      diag.flush();
    }
  }

  /// Retain the just-verified [dest] as the delta base for
  /// the next update, replacing any older base (exactly one
  /// base is kept, ~one installer of disk). Best-effort: a
  /// retention failure only costs the next delta, never this
  /// install. The helper deletes [dest] after landing, which
  /// is why the copy is made now, before handoff.
  Future<void> _retainDeltaBase(File dest) async {
    try {
      final sha = expectedSha256(updateAssetDigest);
      if (sha == null || updateAssetSize <= 0) {
        diag.log('delta cache: base not retained '
            '(no verified digest/size)');
        return;
      }
      final cacheDir = updateCacheDir();
      await cacheDir.create(recursive: true);
      final tmp = File(p.join(cacheDir.path, 'delta-base.download'));
      await dest.copy(tmp.path);
      final base = _deltaBaseFile();
      if (await base.exists()) await base.delete();
      await tmp.rename(base.path);
      await _deltaBaseMetaFile().writeAsString(jsonEncode(deltaBaseMeta(
        assetName: updateAssetName,
        sha256: sha,
        size: updateAssetSize,
        version: updateTag ?? '',
      )));
      // Prune stale delta patches/partials from earlier
      // attempts; the base + metadata are the only delta
      // state kept between updates.
      var pruned = 0;
      await for (final e in cacheDir.list()) {
        final name = p.basename(e.path);
        if (e is File &&
            (name.endsWith('.delta') || name == 'delta.download')) {
          try {
            await e.delete();
            pruned++;
          } catch (_) {}
        }
      }
      diag.log('delta cache: base retained asset=$updateAssetName '
          'size=$updateAssetSize sha=${sha.substring(0, 12)} '
          'pruned=$pruned');
      diag.flush();
    } catch (e) {
      diag.log('delta cache: base retention failed '
          '[${errorCodeOf(e)}]; next update downloads full');
      diag.flush();
    }
  }

  /// Stream [url] to [partFile] with incremental SHA-256,
  /// exact size + hash verification, automatic-download
  /// pacing, and progress. Throws StateError on any mismatch;
  /// the part file is left for the caller to delete/rename.
  Future<({int got, List<int> firstBytes})> _downloadVerifiedToPart({
    required String url,
    required int expectedSize,
    required String expectedShaHex,
    required File partFile,
    required bool manual,
  }) async {
    if (expectedSize <= 0) {
      throw StateError('release reported no size — download it manually');
    }
    final client = http.Client();
    try {
      final req =
          await client.send(http.Request('GET', Uri.parse(url)));
      if (req.statusCode != 200) {
        throw StateError('HTTP ${req.statusCode}');
      }
      final total = req.contentLength ?? expectedSize;
      final sink = partFile.openWrite();
      crypto.Digest? digest;
      final hashSink = crypto.sha256.startChunkedConversion(
          ChunkedConversionSink<crypto.Digest>.withCallback(
              (digests) => digest = digests.single));
      var got = 0;
      var firstBytes = <int>[];
      final pacing = Stopwatch()..start();
      try {
        await for (final chunk in req.stream) {
          if (firstBytes.length < 2) {
            firstBytes = [...firstBytes, ...chunk.take(2 - firstBytes.length)];
          }
          sink.add(chunk);
          hashSink.add(chunk);
          got += chunk.length;
          if (got > expectedSize) {
            throw StateError(
                'download larger than release size $expectedSize');
          }
          if (mounted) {
            final fraction = got / expectedSize;
            if (progressShouldReport(updateProgress, fraction)) {
              setState(() => updateProgress = fraction);
            }
          }
          if (!manual) {
            final wait = backgroundPacingDelay(
                bytesSoFar: got, elapsed: pacing.elapsed);
            if (wait > Duration.zero) await Future.delayed(wait);
          }
        }
      } finally {
        hashSink.close();
        await sink.close();
      }
      if (got == 0) throw StateError('download was empty');
      if (got != expectedSize) {
        throw StateError(
            'downloaded size $got does not match release size $expectedSize');
      }
      if (total > 0 && got != total) {
        throw StateError('download truncated ($got of $total bytes)');
      }
      if (expectedShaHex.isEmpty ||
          digest?.toString() != expectedShaHex) {
        throw StateError('downloaded file failed SHA-256 verification');
      }
      return (got: got, firstBytes: firstBytes);
    } finally {
      client.close();
    }
  }

  /// Try the delta path. Returns null on success ([dest] is
  /// the verified full asset, ready to install exactly as a
  /// full download would be), or a fallback reason slug.
  /// Never throws and never leaves a partial [dest].
  Future<String?> _tryDeltaDownload({
    required File dest,
    required File partFile,
    required bool manual,
  }) async {
    final started = Stopwatch()..start();
    final deltaPart =
        File(p.join(updateCacheDir().path, 'delta.download'));
    Future<String> fail(String reason, [String detail = '']) async {
      diag.log('update delta: not used reason=$reason'
          '${detail.isEmpty ? '' : ' $detail'} '
          'elapsed_ms=${started.elapsedMilliseconds}');
      diag.flush();
      for (final f in [deltaPart, partFile]) {
        try {
          if (await f.exists()) await f.delete();
        } catch (_) {}
      }
      return reason;
    }

    try {
      if (updateManifestUrl.isEmpty) return await fail('no-manifest');
      final base = _deltaBaseFile();
      final metaFile = _deltaBaseMetaFile();
      if (!await base.exists() || !await metaFile.exists()) {
        return await fail('no-cached-base');
      }
      final meta =
          parseDeltaBaseMeta(jsonDecode(await metaFile.readAsString()));
      if (meta == null) return await fail('base-meta-invalid');
      // Re-hash the retained base before trusting it: bytes
      // that no longer match their metadata are deleted so
      // the next update re-seeds from its full download.
      final baseSha = await _hashFileHex(base);
      if (baseSha != meta.sha256 || await base.length() != meta.size) {
        try {
          await base.delete();
          await metaFile.delete();
        } catch (_) {}
        return await fail('base-hash-mismatch',
            'meta_sha=${meta.sha256.substring(0, 12)} '
            'actual_sha=${baseSha.length >= 12 ? baseSha.substring(0, 12) : baseSha}');
      }
      // Fetch the manifest (small, capped).
      final client = http.Client();
      Object? manifest;
      try {
        final req = await client
            .send(http.Request('GET', Uri.parse(updateManifestUrl)))
            .timeout(const Duration(seconds: 15));
        if (req.statusCode != 200) {
          return await fail('manifest-http-${req.statusCode}');
        }
        final bytes = <int>[];
        await for (final chunk in req.stream) {
          bytes.addAll(chunk);
          if (bytes.length > deltaManifestMaxBytes) {
            return await fail('manifest-too-large');
          }
        }
        manifest = jsonDecode(utf8.decode(bytes));
      } finally {
        client.close();
      }
      final fullSha = expectedSha256(updateAssetDigest) ?? '';
      final selected = selectDelta(
        manifest: manifest,
        platform: _deltaPlatform,
        version: updateTag ?? '',
        assetName: updateAssetName,
        fullSha256: fullSha,
        fullSize: updateAssetSize,
        baseSha256: baseSha,
        baseSize: meta.size,
      );
      final entry = selected.entry;
      if (entry == null) return await fail(selected.reason);
      final deltaUrl = updateDeltaAssetUrls[entry.deltaAsset] ?? '';
      if (deltaUrl.isEmpty) return await fail('delta-asset-missing');
      diag.log('update delta: selected asset=${entry.deltaAsset} '
          'delta_size=${entry.deltaSize} full_size=$updateAssetSize '
          'from_sha=${entry.fromSha256.substring(0, 12)} '
          'full_sha=${fullSha.substring(0, 12)}');
      diag.flush();
      if (mounted) {
        setState(() {
          _updateDeltaStatus =
              'delta download (${(entry.deltaSize / 1048576).toStringAsFixed(1)} MB '
              'instead of ${(updateAssetSize / 1048576).toStringAsFixed(1)} MB)';
          updateStatus =
              'Downloading update v$updateTag — $_updateDeltaStatus…';
          updateProgress = 0;
        });
      }
      // Download + verify the patch itself.
      await _downloadVerifiedToPart(
        url: deltaUrl,
        expectedSize: entry.deltaSize,
        expectedShaHex: entry.deltaSha256,
        partFile: deltaPart,
        manual: manual,
      );
      // Reconstruct in the Rust core into the part file; the
      // real asset name appears only after verification.
      final applied = await RustBridge.applyDelta(
        oldPath: base.path,
        patchPath: deltaPart.path,
        outPath: partFile.path,
      );
      if (applied['ok'] != true) {
        return await fail(
            'apply-failed', 'error=${applied['error'] ?? 'unknown'}');
      }
      if (!await partFile.exists()) {
        diag.log('defender-check: reconstructed $updateAssetName '
            'vanished quarantine_suspected=true exe_missing=true');
        diag.flush();
        return await fail('reconstruction-vanished');
      }
      final rebuiltSize = await partFile.length();
      if (rebuiltSize != updateAssetSize) {
        return await fail('reconstructed-size-mismatch',
            'got=$rebuiltSize want=$updateAssetSize');
      }
      final rebuiltSha = await _hashFileHex(partFile);
      if (rebuiltSha != fullSha) {
        return await fail('reconstructed-hash-mismatch',
            'got=${rebuiltSha.substring(0, 12)} '
            'want=${fullSha.substring(0, 12)}');
      }
      if (!Platform.isMacOS) {
        final head = await partFile.openRead(0, 2).first;
        if (!(head.length >= 2 && head[0] == 0x4D && head[1] == 0x5A)) {
          return await fail('reconstructed-not-installer');
        }
      }
      if (await dest.exists()) await dest.delete();
      await partFile.rename(dest.path);
      try {
        if (await deltaPart.exists()) await deltaPart.delete();
      } catch (_) {}
      final saved = updateAssetSize - entry.deltaSize;
      _updateDeltaStatus =
          'delta update (${(entry.deltaSize / 1048576).toStringAsFixed(1)} MB '
          'instead of ${(updateAssetSize / 1048576).toStringAsFixed(1)} MB)';
      diag.log('update delta: reconstructed and verified '
          'delta_size=${entry.deltaSize} full_size=$updateAssetSize '
          'saved_bytes=$saved elapsed_ms=${started.elapsedMilliseconds}');
      diag.flush();
      return null;
    } catch (e) {
      return await fail('delta-error', '[${errorCodeOf(e)}] $e');
    }
  }

  /// Download, verify, and install the recorded asset. Manual
  /// calls (Check / Update now / Reinstall) bypass the
  /// fullscreen deferral; busy work defers even manual
  /// installs (keeping the bypass) so a conversion is never
  /// quit mid-run. The automatic path reaches here only at a
  /// safe moment or to stage the download in the background.
  ///
  /// The download streams to disk with an incremental SHA-256:
  /// the installer is ~100 MB, and accumulating it in a
  /// List<int> (the old flow) held the whole file in memory
  /// several times over before writing it out.
  Future<void> _downloadAndInstallUpdate({bool manual = false}) async {
    if (updateDownloading) {
      diag.log('update download skipped: already downloading (deduped)');
      return;
    }
    _lockUpdater(manual ? 'update now pressed' : 'automatic update');
    if (_updateBusy) {
      // Busy always defers, manual included; the manual bypass
      // is remembered and honored when work finishes.
      if (manual) _manualInstallPending = true;
      if (mounted) {
        setState(() {
          _updateDeferReason = 'waiting until work finishes';
          updateStatus = 'Update v$updateTag ready — waiting until '
              'work finishes, then it installs automatically.';
        });
      }
      _scheduleDeferRecheck();
      return;
    }
    if (manual && _pendingInstallPath != null) {
      final pendingPath = _pendingInstallPath!;
      if (await _verifyStagedFile(File(pendingPath))) {
        _pendingInstallPath = null;
        _updateDeferTimer?.cancel();
        setState(() {
          updateDownloading = true;
          updateProgress = 1;
          _updateDeferReason = '';
        });
        try {
          await _installDownloaded(File(pendingPath));
        } catch (e) {
          _setUpdateDiag('pending install failed: $e');
          _unlockUpdater('pending install failed');
          if (mounted) {
            setState(() {
              updateDownloading = false;
              updateStatus = 'Update failed ($e) — try Update now again.';
            });
          }
        }
        return;
      }
      // Staged file no longer verifies: never install it.
      _setUpdateDiag('staged installer failed re-verification; '
          'downloading fresh');
      _pendingInstallPath = null;
      try {
        await File(pendingPath).delete();
      } catch (_) {}
    }
    if (updateAssetUrl.isEmpty || updateAssetName.isEmpty) return;
    _updateDeferTimer?.cancel();
    setState(() {
      updateDownloading = true;
      updateProgress = 0;
      updateStage = null;
      updateManualPath = null;
      _updateDeferReason = '';
    });
    final cacheDir = updateCacheDir();
    await cacheDir.create(recursive: true);
    final dest = File(p.join(cacheDir.path, updateAssetName));
    // Partial download: stem.download, no exe suffix (an
    // .exe.part in Temp was Defender-blocked as a trojan).
    // Real name appears only after size+SHA-256 verify.
    final partFile = File(p.join(cacheDir.path,
        '${p.basenameWithoutExtension(updateAssetName)}.download'));
    diag.log('update download: $updateAssetName to update '
        'cache (stem.download until verified)');
    diag.flush();
    try {
      // Before the body downloads: free disk + clock skew.
      _logUpdatePreflight();
      // Delta first when the release carries a manifest and
      // the cached base matches; any miss logs its reason
      // and falls back to the full download below. Either
      // way [dest] is the same size+SHA-256-verified asset.
      final fallbackReason = await _tryDeltaDownload(
          dest: dest, partFile: partFile, manual: manual);
      final viaDelta = fallbackReason == null;
      if (!viaDelta) {
        _updateDeltaStatus =
            'full download (delta fallback: $fallbackReason)';
        diag.log('update delta fallback: reason=$fallbackReason '
            'full_size=$updateAssetSize downloading full asset');
        diag.flush();
        if (mounted) {
          setState(() {
            updateProgress = 0;
            updateStatus =
                'Downloading update v$updateTag — $_updateDeltaStatus…';
          });
        }
        final full = await _downloadVerifiedToPart(
          url: updateAssetUrl,
          expectedSize: updateAssetSize,
          expectedShaHex: expectedSha256(updateAssetDigest) ?? '',
          partFile: partFile,
          manual: manual,
        );
        // Verify before anything runs: Windows MZ header on
        // top of the exact size + SHA-256 already checked.
        // A redirect/error page or truncated file must never
        // be installed, and must never exit the app. Missing
        // digest fails closed (empty expected hash above).
        if (!Platform.isMacOS &&
            !(full.firstBytes.length >= 2 &&
                full.firstBytes[0] == 0x4D &&
                full.firstBytes[1] == 0x5A)) {
          throw StateError('downloaded installer failed verification');
        }
        if (!await partFile.exists()) {
          diag.log('defender-check: download $updateAssetName '
              'vanished after download quarantine_suspected=true '
              'exe_missing=true');
          diag.flush();
          throw StateError('download vanished (quarantine suspected)');
        }
        if (await dest.exists()) await dest.delete();
        await partFile.rename(dest.path);
      }
      _setUpdateDiag('download verified via '
          '${viaDelta ? 'delta' : 'full'}: $updateAssetName '
          '($updateAssetSize bytes, SHA-256 ok), installing v$updateTag'
          '${manual ? ' (manual)' : ' (automatic)'}'
          '${_updateDeltaStatus.isEmpty ? '' : ' — $_updateDeltaStatus'}');
      // Retain this verified asset as the next delta base
      // before handoff (the helper deletes [dest] after a
      // landed install; the Mac helper deletes the DMG).
      await _retainDeltaBase(dest);
      // Record what is about to be installed; the installer helper
      // promotes this pending marker only on success (see the
      // update-state comment above loadUpdateState).
      if (!manual) {
        // Work may have started during the download: re-check
        // the safe moment before quitting to install. The
        // verified file is kept, so the deferred install does
        // not download again.
        final decision = autoUpdateDecision(
          manual: false,
          busy: _updateBusy,
          fullscreen: await _isFullscreen(),
        );
        if (decision.action != 'install') {
          _pendingInstallPath = dest.path;
          _setUpdateDiag(
              'v$updateTag downloaded, install deferred: ${decision.reason}');
          if (mounted) {
            setState(() {
              updateDownloading = false;
              _updateDeferReason = decision.reason;
              updateStatus = 'Update v$updateTag downloaded — '
                  '${decision.reason}. Update now in Settings '
                  'installs immediately.';
            });
          }
          _scheduleDeferRecheck();
          _unlockUpdater('restart deferred: ${decision.reason}');
          return;
        }
      }
      await _installDownloaded(dest, preflightLogged: true);
    } catch (e) {
      final msg = e is StateError ? e.message : '$e';
      _setUpdateDiag('download/install failed: $msg');
      // Never leave a partial/unverified installer behind
      // (but keep a file the manual fallback is pointing at,
      // and keep the retained delta base — it is a verified
      // previous asset, not a partial).
      if (updateManualPath == null) {
        try {
          if (await dest.exists()) await dest.delete();
        } catch (_) {}
      }
      try {
        if (await partFile.exists()) await partFile.delete();
      } catch (_) {}
      if (!manual) {
        // Automatic path retries on the backoff schedule; the
        // manual buttons stay available immediately.
        _updateFailures++;
        _scheduleNextCheck();
      }
      _unlockUpdater('download/install failed');
      if (!mounted) return;
      setState(() {
        updateDownloading = false;
        updateStage = null;
        updateStatus =
            'Update failed ($msg) — check your connection and try Update now again, or use Reinstall / patch.';
      });
    }
  }

  /// Record the pending update (fingerprint, version, backup
  /// path, attempts) plus the pending marker the helper
  /// promotes on a proven install. The backup path must match
  /// where the platform helper keeps the old build.
  Future<void> _recordPendingUpdate() async {
    final pending = PendingUpdate(
      fingerprint: updateFingerprint,
      version: updateTag ?? '',
      attempts: 0,
      backupPath: Platform.isMacOS
          ? p.join(
              p.dirname(
                  macBundleFromExe(Platform.resolvedExecutable) ?? ''),
              '.PaperTrail.app.update-backup')
          : p.join(updateCacheDir().path, 'PaperTrail-rollback'),
    );
    await savePendingUpdate(pending);
    try {
      final markerFile = await _pendingMarkerFile();
      final installed = await _installedMarkerFile();
      if (await installed.exists()) await installed.delete();
      await markerFile.writeAsString(updateFingerprint);
    } catch (_) {}
  }

  /// Hand a verified download to the platform installer,
  /// recording the pending update first (see
  /// _reconcilePendingUpdate).
  Future<void> _installDownloaded(File dest,
      {bool preflightLogged = false}) async {
    // Staged installs had no download to preflight; the
    // just-downloaded path already logged it.
    if (!preflightLogged) _logUpdatePreflight();
    await _recordPendingUpdate();
    if (Platform.isMacOS) {
      await _installMacUpdate(dest);
    } else {
      await _installWindowsUpdate(dest);
    }
  }

  /// Windows: silent NSIS install into the current install
  /// folder + relaunch, via PaperTrailUpdateHelper (GUI exe
  /// in the update cache) which waits for this process to
  /// exit, backs up the install, proves the new build
  /// landed via its version marker, and rolls back on
  /// failure. If the helper is missing (quarantined), the
  /// installer GUI is launched manually — never a .bat.
  Future<void> _installWindowsUpdate(File installer) async {
    final exePath = Platform.resolvedExecutable;
    final installDir = p.dirname(exePath);
    final pending = await _pendingMarkerFile();
    final marker = await _installedMarkerFile();
    final backupDir =
        p.join(updateCacheDir().path, 'PaperTrail-rollback');
    try {
      final helperPid = await _spawnUpdateHelper({
        'mode': 'update',
        'pid': pid,
        'installer': installer.path,
        'install_dir': installDir,
        'exe': exePath,
        'pending_marker': pending.path,
        'installed_marker': marker.path,
        'backup_dir': backupDir,
        'expected_version': updateTag ?? '',
      });
      if (helperPid != null) {
        if (!mounted) return;
        setState(() {
          updateDownloading = false;
          updateStage =
              'Installing — PaperTrail will quit, update silently, and relaunch…';
          updateStatus = updateStage!;
        });
        diag.log('update install: silent Windows installer handed '
            'off, quitting to install and relaunch, '
            '${shortFingerprint(updateFingerprint)}');
        _logSessionEnd('update-install');
        _unloadModel();
        diag.log('update install: helper spawned pid=$helperPid '
            'mode=create_no_window exe=PaperTrailUpdateHelper.exe '
            'installer=${p.basename(installer.path)}');
        diag.flush();
        exit(0);
      }
    } catch (e) {
      diag.log('update install: helper spawn failed: $e '
          '[${errorCodeOf(e)}] blocked_suspected=true');
      diag.flush();
    }
    if (!mounted) return;
    setState(() {
      updateDownloading = false;
      updateStage = null;
      updateManualPath = installer.path;
      updateStatus =
          'Downloaded $updateAssetName — launching the installer manually; complete its steps to update.';
    });
    diag.log('update install: falling back to manual installer '
        '(helper unavailable, quarantine_suspected=true)');
    diag.flush();
    _unlockUpdater('manual installer fallback');
    try {
      await _spawnLogged('update-manual-installer', installer.path, [],
          mode: ProcessStartMode.detached);
      exit(0);
    } catch (e) {
      diag.log('update install: manual installer spawn failed: $e '
          '[${errorCodeOf(e)}] blocked_suspected=true');
      diag.flush();
      if (mounted) {
        setState(() => updateStatus =
            'Downloaded $updateAssetName to ${installer.path} — run it manually to update, or use Reinstall / patch.');
      }
    }
  }

  Future<void> _runChecked(String program, List<String> args) async {
    final result = await _runLogged('update-mac-stage', program, args);
    if (result.exitCode != 0) {
      final err = (result.stderr as String).trim();
      throw StateError(
          '$program failed${err.isEmpty ? '' : ': $err'}');
    }
  }

  Future<String> _plistValue(File plist, String key) async {
    try {
      final result = await _runLogged('update-mac-plist',
          '/usr/libexec/PlistBuddy', ['-c', 'Print :$key', plist.path]);
      if (result.exitCode != 0) return '';
      return (result.stdout as String).trim();
    } catch (_) {
      return '';
    }
  }

  /// macOS: stage the new bundle from the downloaded .dmg
  /// (mount read-only, ditto the .app out, verify it is the same
  /// app, strip quarantine), then hand the swap to the helper
  /// script and quit — the helper moves the old bundle aside,
  /// moves the new one in, strips quarantine again, relaunches,
  /// and rolls back on any failure (Homestead's flow). If staging
  /// fails for any reason, the downloaded .dmg is offered for
  /// manual install and the app keeps running.
  Future<void> _installMacUpdate(File dmg) async {
    setState(() {
      updateDownloading = false;
      updateStage = 'Preparing update…';
      updateStatus = 'Preparing update…';
    });
    try {
      final bundle = macBundleFromExe(Platform.resolvedExecutable);
      if (bundle == null) {
        throw StateError('not running from an .app bundle');
      }
      final staging =
          Directory(p.join(Directory.systemTemp.path, 'papertrail-update-$pid'));
      if (await staging.exists()) await staging.delete(recursive: true);
      await staging.create(recursive: true);
      final mount = Directory(p.join(staging.path, 'mnt'));
      await mount.create();
      final stagedApp = Directory(p.join(staging.path, 'PaperTrail.app'));
      var exeName = 'papertrail_flutter';
      await _runChecked('hdiutil', [
        'attach',
        '-nobrowse',
        '-readonly',
        '-mountpoint',
        mount.path,
        dmg.path,
      ]);
      try {
        var src = Directory(p.join(mount.path, 'PaperTrail.app'));
        if (!await src.exists()) {
          // Accept any single .app in the image, not just the
          // expected name, before giving up to manual install.
          final apps = await mount
              .list()
              .where((e) => e is Directory && e.path.endsWith('.app'))
              .cast<Directory>()
              .toList();
          if (apps.length != 1) {
            throw StateError('disk image does not contain PaperTrail.app');
          }
          src = apps.single;
        }
        final srcPlist = File(p.join(src.path, 'Contents', 'Info.plist'));
        final plistExe = await _plistValue(srcPlist, 'CFBundleExecutable');
        if (plistExe.isNotEmpty) exeName = plistExe;
        if (!await File(p.join(src.path, 'Contents', 'MacOS', exeName))
            .exists()) {
          throw StateError('disk image app is missing its executable');
        }
        // Same app? Compare bundle identifiers when both read
        // cleanly, without hardcoding the generated identifier.
        final srcId = await _plistValue(srcPlist, 'CFBundleIdentifier');
        final targetId = await _plistValue(
            File(p.join(bundle, 'Contents', 'Info.plist')),
            'CFBundleIdentifier');
        if (srcId.isNotEmpty && targetId.isNotEmpty && srcId != targetId) {
          throw StateError('unexpected bundle identifier $srcId');
        }
        await _runChecked('ditto', [src.path, stagedApp.path]);
      } finally {
        try {
          await _runLogged('update-mac-detach', 'hdiutil', ['detach', mount.path]);
        } catch (_) {}
      }
      // Downloaded in-app, so normally no quarantine flag; strip
      // defensively (the helper strips again after the swap).
      try {
        await _runLogged('update-mac-quarantine-strip', 'xattr',
            ['-dr', 'com.apple.quarantine', stagedApp.path]);
      } catch (_) {}
      final backup =
          p.join(p.dirname(bundle), '.PaperTrail.app.update-backup');
      final helper = File(p.join(staging.path, 'papertrail-update-helper.sh'));
      await helper.writeAsString(macUpdateHelperScript);
      try {
        await _runLogged('update-mac-chmod', 'chmod', ['755', helper.path]);
      } catch (_) {}
      final pending = await _pendingMarkerFile();
      final marker = await _installedMarkerFile();
      if (!mounted) return;
      setState(() {
        updateStage =
            'Installing — PaperTrail will quit, update, and relaunch…';
        updateStatus = updateStage!;
      });
      diag.log('update install: macOS bundle swap handed off, '
          'quitting to install and relaunch, '
          '${shortFingerprint(updateFingerprint)}');
      _logSessionEnd('update-install');
      _unloadModel();
      diag.flush();
      await _spawnLogged(
        'update-mac-helper',
        '/bin/sh',
        [
          helper.path,
          '$pid',
          bundle,
          stagedApp.path,
          backup,
          p.join(staging.path, 'update.log'),
          dmg.path,
          exeName,
          pending.path,
          marker.path,
        ],
        mode: ProcessStartMode.detached,
      );
      exit(0);
    } catch (e) {
      final msg = e is StateError ? e.message : '$e';
      diag.log('update install failed (macOS staging): $msg');
      diag.flush();
      _unlockUpdater('macOS staging failed, manual fallback');
      // Manual fallback: keep the downloaded .dmg, drop the
      // pending record so the update is offered again if the
      // manual install does not happen, and keep running.
      await clearPendingUpdate();
      if (!mounted) return;
      setState(() {
        updateDownloading = false;
        updateStage = null;
        updateManualPath = dmg.path;
        updateStatus =
            'Automatic update failed ($msg). Open the downloaded disk image and drag PaperTrail into Applications to install manually.';
      });
    }
  }

  Future<void> _openManualUpdate() async {
    final path = updateManualPath;
    if (path == null) return;
    try {
      if (Platform.isMacOS) {
        final cmd = macOpenCommand(path);
        await _spawnLogged('update-open-manual', cmd[0], cmd.sublist(1));
        if (mounted) {
          setState(() => updateStatus =
              'Disk image opened — drag PaperTrail into Applications to update, then relaunch it.');
        }
      } else {
        await _spawnLogged('update-open-manual', path, [],
            mode: ProcessStartMode.detached);
        exit(0);
      }
    } catch (_) {
      if (mounted) {
        setState(() =>
            updateStatus = 'Could not open $path — install it manually.');
      }
    }
  }

  Future<void> _openUrl(String url) async {
    try {
      if (Platform.isWindows) {
        // ShellExecuteW in the core: one argument, query
        // ampersands intact, no rundll32/cmd child.
        final ok = RustBridge.openUrl(url);
        _logSpawn('open-url', 'ShellExecuteW', [url],
            ok ? 'shell-open ok' : 'shell-open FAILED', null);
        if (!ok) {
          diag.log('defender-check: open-url ShellExecuteW '
              'failed blocked_suspected=true');
          diag.flush();
        }
      } else if (Platform.isMacOS) {
        await _spawnLogged('open-url', 'open', [url]);
      } else {
        await _spawnLogged('open-url', 'xdg-open', [url]);
      }
    } catch (_) {}
  }

  Future<void> _openReleasesPage() =>
      _openUrl('https://github.com/shawnrodis/PaperTrail/releases/latest');

  // ------------------------------------------------------- diagnostics UI

  Future<void> _copyDiagnosticsLog() async {
    _logAction('copy-log', 'hit');
    try {
      final text = diag.copyText();
      if (text.isEmpty) {
        setState(() => _diagStatus = 'Log is empty — nothing to copy yet.');
        return;
      }
      await Clipboard.setData(ClipboardData(text: text));
      final back = await Clipboard.getData(Clipboard.kTextPlain);
      final ok = back?.text == text;
      diag.log('diagnostics copy: chars=${text.length} '
          'readback=${back?.text?.length ?? 0} ok=$ok');
      if (!mounted) return;
      setState(() => _diagStatus = ok
          ? 'Log copied (${text.length} characters, newest lines). '
              'Paste it wherever it was asked for.'
          : 'Copy may not have landed — clipboard readback differed.');
    } catch (e) {
      if (mounted) {
        setState(() => _diagStatus = 'Could not copy log: $e');
      }
    }
  }

  /// Open a prefilled GitHub issue with the recent log tail.
  /// Nothing is sent by the app (no token, no API call): the
  /// user reviews/edits the form in the browser and submits.
  Future<void> _sendDiagnosticsLog() async {
    _logAction('send-log', 'hit');
    try {
      final url = buildSendLogIssueUrl(
        repo: 'shawnrodis/PaperTrail',
        appName: 'PaperTrail',
        version: appVersion,
        os: Platform.operatingSystem,
        logText: redactLogPaths(diag.readAll()),
        health: _healthLine(),
      );
      await _openUrl(url);
      diag.log('send log: opened prefilled GitHub issue');
      if (mounted) {
        setState(() => _diagStatus =
            'Opened a prefilled GitHub issue — review the log '
            'there, then submit.');
      }
    } catch (e) {
      if (mounted) {
        setState(() => _diagStatus = 'Could not open GitHub issue: $e');
      }
    }
  }

  Future<void> _openDiagnosticsLog() async {
    _logAction('open-log', 'hit');
    try {
      diag.flush();
      final file = File(diag.path);
      if (!await file.exists()) {
        await file.parent.create(recursive: true);
        await file.writeAsString('');
      }
      if (Platform.isWindows) {
        await _spawnLogged(
            'open-diagnostics-log', 'explorer.exe', ['/select,${diag.path}']);
      } else if (Platform.isMacOS) {
        await _spawnLogged('open-diagnostics-log', 'open', [diag.path]);
      } else {
        await _spawnLogged('open-diagnostics-log', 'xdg-open', [diag.path]);
      }
      if (mounted) setState(() => _diagStatus = 'Opened ${diag.path}');
    } catch (e) {
      if (mounted) {
        setState(() => _diagStatus = 'Could not open log: $e');
      }
    }
  }

  // ---------------------------------------------------------- screenshots
  // Settings > Screenshots: Capture all saves the full scrolling
  // content of each tab (Convert / Settings / About) as one tall
  // PNG per tab, straight to Downloads — only that set, no share
  // sheet, no viewport extras. Stable filenames, overwritten each
  // run.

  Directory _screenshotDir() => downloadsDir();

  Future<void> _openScreenshotFolder() async {
    _logAction('open-screenshot-folder', 'hit');
    final dir = _screenshotDir();
    try {
      await dir.create(recursive: true);
      await _spawnLogged('open-screenshot-folder',
          Platform.isWindows ? 'explorer.exe' : 'open', [dir.path]);
    } catch (e) {
      if (mounted) {
        setState(() => _shotStatus = 'Could not open folder: $e');
      }
    }
  }

  Future<void> _captureAllTabs() async {
    _logAction('capture-all', 'hit');
    if (_capturing) return;
    setState(() {
      _capturing = true;
      _shotStatus = '';
    });
    final dir = _screenshotDir();
    const names = [
      'papertrail-convert.png',
      'papertrail-settings.png',
      'papertrail-about.png',
    ];
    var saved = 0;
    final originalTab = _tabs.index;
    final savedOffsets = [
      for (final c in _tabScrolls) c.hasClients ? c.offset : 0.0,
    ];
    try {
      await dir.create(recursive: true);
      Future<void> settle() async {
        await WidgetsBinding.instance.endOfFrame;
        await Future.delayed(const Duration(milliseconds: 120));
        await WidgetsBinding.instance.endOfFrame;
      }

      // Tab switches animate the page swipe even with a zero
      // duration, so wait for the animation to finish (plus a
      // minimum beat) before capturing, or the shot catches both
      // tabs mid-swipe.
      Future<void> waitTab() async {
        final sw = Stopwatch()..start();
        while (_tabs.indexIsChanging &&
            sw.elapsed < const Duration(seconds: 2)) {
          await Future.delayed(const Duration(milliseconds: 30));
        }
        final remaining = const Duration(milliseconds: 600) - sw.elapsed;
        if (remaining > Duration.zero) {
          await Future.delayed(remaining);
        }
        await settle();
      }

      for (var i = 0; i < names.length; i++) {
        if (!mounted) return;
        _tabs.animateTo(i, duration: Duration.zero);
        await waitTab();
        // The boundary wraps the tab's whole scrolling column, so
        // toImage renders the full content height as one tall
        // image, not just the visible viewport.
        final boundary = _tabShotKeys[i].currentContext?.findRenderObject()
            as RenderRepaintBoundary?;
        if (boundary == null) continue;
        final tabImage = await boundary.toImage(pixelRatio: 2.0);
        // Composite the real header (title + tab pills, with this
        // tab selected) above the full scrolling tab content.
        var image = tabImage;
        final headerBoundary = _headerShotKey.currentContext
            ?.findRenderObject() as RenderRepaintBoundary?;
        if (headerBoundary != null) {
          final headerImage = await headerBoundary.toImage(pixelRatio: 2.0);
          final width = tabImage.width > headerImage.width
              ? tabImage.width
              : headerImage.width;
          final recorder = ui.PictureRecorder();
          final canvas = ui.Canvas(recorder);
          canvas.drawRect(
              ui.Rect.fromLTWH(0, 0, width.toDouble(),
                  (headerImage.height + tabImage.height).toDouble()),
              ui.Paint()..color = navyBg);
          canvas.drawImage(headerImage, ui.Offset.zero, ui.Paint());
          canvas.drawImage(tabImage,
              ui.Offset(0, headerImage.height.toDouble()), ui.Paint());
          image = await recorder
              .endRecording()
              .toImage(width, headerImage.height + tabImage.height);
          headerImage.dispose();
          tabImage.dispose();
        }
        diag.log('capture all: ${names[i]} ${image.width}x${image.height} '
            '(header included)');
        final data = await image.toByteData(format: ui.ImageByteFormat.png);
        if (data == null) continue;
        await File(p.join(dir.path, names[i]))
            .writeAsBytes(data.buffer.asUint8List());
        saved++;
      }
      diag.log('capture all: saved $saved tab screenshot(s) to Downloads');
      diag.flush();
      if (mounted) {
        setState(
            () => _shotStatus = 'Saved $saved screenshot(s) to ${dir.path}');
      }
    } catch (e) {
      diag.log('capture all failed: $e');
      diag.flush();
      if (mounted) setState(() => _shotStatus = 'Screenshot failed: $e');
    } finally {
      // Put the window back the way it was found.
      if (mounted) {
        _tabs.animateTo(originalTab, duration: Duration.zero);
        await WidgetsBinding.instance.endOfFrame;
        for (var i = 0; i < _tabScrolls.length; i++) {
          final c = _tabScrolls[i];
          if (c.hasClients) {
            final max = c.position.maxScrollExtent;
            c.jumpTo(savedOffsets[i].clamp(0.0, max));
          }
        }
        if (mounted) setState(() => _capturing = false);
      }
    }
  }

  // ------------------------------------------------------------ build

  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: PreferredSize(
        // toolbarHeight (44) + tab strip (40); wrapped in a
        // RepaintBoundary so Capture all can composite the real
        // header on top of each tall tab screenshot.
        preferredSize: const Size.fromHeight(84),
        child: RepaintBoundary(
          key: _headerShotKey,
          child: AppBar(
            title: const Text('PaperTrail'),
            bottom: PreferredSize(
              preferredSize: const Size.fromHeight(40),
              child: Center(
                child: SizedBox(
                  width: 360,
                  child: TabBar(
                    controller: _tabs,
                    indicatorPadding:
                        const EdgeInsets.symmetric(vertical: 5, horizontal: 5),
                    tabs: const [
                      Tab(text: 'Convert'),
                      Tab(text: 'Settings'),
                      Tab(text: 'About'),
                    ],
                  ),
                ),
              ),
            ),
          ),
        ),
      ),
      body: Column(children: [
        // The opening update check reports here, above every tab —
        // otherwise nobody sees it (every app checks for updates
        // upon opening).
        if (_changelogNoteVisible) _buildChangelogNote(),
        if (_updateBannerVisible) _buildUpdateBanner(),
        Expanded(
          child: TabBarView(controller: _tabs, children: [
            _buildConvertTab(),
            _buildSettingsTab(),
            _buildAboutTab(),
          ]),
        ),
      ]),
    );
  }

  /// Dismissible note after a self-update lands, with the
  /// release-notes excerpt fetched by the opening check.
  Widget _buildChangelogNote() {
    final excerpt = updateReleaseBodyTag == appVersion
        ? changelogExcerpt(updateReleaseBody)
        : '';
    return Center(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 860),
        child: Padding(
          padding: const EdgeInsets.fromLTRB(12, 12, 12, 0),
          child: Card(
            child: Padding(
              padding: const EdgeInsets.all(12),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(children: [
                    Expanded(
                      child: Text('Updated to v$appVersion',
                          style: const TextStyle(
                              fontWeight: FontWeight.bold)),
                    ),
                    TextButton(
                        onPressed: _dismissChangelog,
                        child: const Text('Dismiss')),
                  ]),
                  if (excerpt.isNotEmpty) ...[
                    const SizedBox(height: 6),
                    Text(excerpt),
                  ],
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }

  Widget _buildUpdateBanner() {
    return Center(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 860),
        child: Padding(
          padding: const EdgeInsets.fromLTRB(12, 12, 12, 0),
          child: Card(
            child: Padding(
              padding: const EdgeInsets.all(12),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Row(children: [
                    Expanded(
                      child: Text(
                        updateDownloading
                            ? 'Downloading v$updateTag… '
                                '${(updateProgress * 100).toStringAsFixed(0)}%'
                            : updateStage ??
                                (updateIsPatch
                                    ? 'Patched build available — v$updateTag was rebuilt since you installed it'
                                    : 'Update available: v$updateTag (you have v$appVersion)'),
                        style: const TextStyle(fontWeight: FontWeight.bold),
                      ),
                    ),
                    ElevatedButton(
                        onPressed: _updaterLocked
                            ? null
                            : () => _downloadAndInstallUpdate(manual: true),
                        child: _updaterButtonChild('Update now')),
                  ]),
                  if (_updateDeferReason.isNotEmpty &&
                      !updateDownloading) ...[
                    const SizedBox(height: 6),
                    Text('Will install automatically — '
                        '$_updateDeferReason. Update now installs '
                        'immediately.'),
                  ],
                  if (updateReleaseBody.isNotEmpty &&
                      !updateDownloading) ...[
                    const SizedBox(height: 6),
                    Text(changelogExcerpt(updateReleaseBody,
                        maxChars: 300)),
                  ],
                  if (updateDownloading) ...[
                    const SizedBox(height: 8),
                    LinearProgressIndicator(value: updateProgress),
                  ],
                  if (updateManualPath != null) ...[
                    const SizedBox(height: 8),
                    Text(updateStatus),
                    const SizedBox(height: 8),
                    Wrap(spacing: 8, children: [
                      ElevatedButton(
                          onPressed: _openManualUpdate,
                          child: Text(Platform.isMacOS
                              ? 'Open downloaded disk image'
                              : 'Run downloaded installer')),
                      TextButton(
                          onPressed: _openReleasesPage,
                          child: const Text('Open releases page')),
                    ]),
                  ],
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }

  /// One tab page: a scrolling column whose full content (not
  /// just the viewport) sits inside a RepaintBoundary, so Capture
  /// all renders one tall PNG per tab. The background is painted
  /// inside the boundary so the tall image is never transparent.
  Widget _tabPage(int index, List<Widget> children) {
    return SingleChildScrollView(
      controller: _tabScrolls[index],
      child: RepaintBoundary(
        key: _tabShotKeys[index],
        child: Container(
          color: navyBg,
          width: double.infinity,
          padding: const EdgeInsets.fromLTRB(16, 12, 16, 16),
          child: Align(
            alignment: Alignment.topCenter,
            child: ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: 860),
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: children,
              ),
            ),
          ),
        ),
      ),
    );
  }

  Widget _sectionCard(String title, IconData icon, List<Widget> children) {
    return Padding(
      padding: const EdgeInsets.only(bottom: 10),
      child: Card(
        child: Padding(
          padding: const EdgeInsets.fromLTRB(16, 14, 16, 14),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(children: [
                // Muted purple accent: section icons only.
                Icon(icon, color: accentPurple, size: 18),
                const SizedBox(width: 8),
                Text(title,
                    style: const TextStyle(
                        color: navyText,
                        fontSize: 15,
                        fontWeight: FontWeight.w600)),
              ]),
              const SizedBox(height: 8),
              for (var i = 0; i < children.length; i++) ...[
                if (i > 0) const SizedBox(height: 8),
                children[i],
              ],
            ],
          ),
        ),
      ),
    );
  }

  // ------------------------------------------------------- Convert tab

  Widget _ollamaStatusStrip() {
    final ready = ollamaRunning == true && _modelReady;
    return Card(
      child: Padding(
        padding: const EdgeInsets.fromLTRB(12, 8, 12, 8),
        child: Row(children: [
          Icon(
            ready ? Icons.check_circle_outline : Icons.info_outline,
            color: ready ? accentCyan : navyMuted,
            size: 18,
          ),
          const SizedBox(width: 8),
          Expanded(child: Text('Local AI: $ollamaStatus')),
          if (ollamaBusy)
            const SizedBox(
                width: 18,
                height: 18,
                child: CircularProgressIndicator(strokeWidth: 2))
          else if (ollamaRunning == true && !_modelReady)
            ElevatedButton(
              onPressed: _pullModel,
              child: Text('Download ${settings.model}'),
            )
          else if (!ready)
            ElevatedButton(
              onPressed: () => _tabs.animateTo(1),
              child: const Text('Set up in Settings'),
            ),
        ]),
      ),
    );
  }

  Widget _utilBar(String label, double? fraction, String value) {
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 3),
      child: Row(children: [
        SizedBox(width: 92, child: Text(label)),
        Expanded(
          child: LinearProgressIndicator(
            value: fraction?.clamp(0.0, 1.0),
            minHeight: 8,
            borderRadius: BorderRadius.circular(4),
          ),
        ),
        const SizedBox(width: 10),
        SizedBox(
          width: 150,
          child: Text(value, style: const TextStyle(color: navyMuted)),
        ),
      ]),
    );
  }

  /// CPU/GPU utilization + stage timings from the core's JSON
  /// pipeline stats, shown after a conversion.
  Widget _utilizationPanel() {
    final p = lastPipeline;
    if (p == null) return const SizedBox.shrink();
    double? num_(String key) => (p[key] as num?)?.toDouble();
    String ms(String key) {
      final v = num_(key);
      if (v == null) return '—';
      return v >= 1000 ? '${(v / 1000).toStringAsFixed(1)} s' : '${v.round()} ms';
    }

    final cpuUtil = num_('cpu_pool_utilization');
    final gpuAvg = num_('gpu_util_avg_pct');
    final gpuMax = num_('gpu_util_max_pct');
    final gpuMem = num_('gpu_memory_used_max_mib');
    final processCpu = num_('process_cpu_ms');
    return Card(
      child: Padding(
        padding: const EdgeInsets.fromLTRB(12, 10, 12, 10),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            const Text('Last conversion — CPU / GPU (averages during conversion, not live)',
                style: TextStyle(fontSize: 15, fontWeight: FontWeight.w600)),
            const SizedBox(height: 6),
            _utilBar(
              'CPU pools (avg)',
              cpuUtil,
              cpuUtil == null
                  ? 'not measured'
                  : '${(cpuUtil * 100).round()}% '
                      '(${p['cpu_workers_render']}+${p['cpu_workers_cleanup']} workers'
                      '${p['parallel_pdfium'] == true ? ', parallel Pdfium' : ''})',
            ),
            _utilBar(
              'GPU vision (avg)',
              gpuAvg == null ? null : gpuAvg / 100,
              gpuAvg == null
                  ? (p['gpu_note']?.toString() ?? 'not measured')
                  : 'avg ${gpuAvg.round()}% during conversion, peak ${gpuMax?.round() ?? '—'}%'
                      '${gpuMem == null ? '' : ', ${gpuMem.round()} MiB'}',
            ),
            const SizedBox(height: 4),
            Text(
              'Wall ${ms('wall_ms')} · render ${ms('render_total_ms')} · '
              'vision ${ms('vision_total_ms')} · cleanup ${ms('cleanup_total_ms')} · '
              'rebuild ${ms('rebuild_ms')} · verify ${ms('verify_total_ms')}'
              '${processCpu == null ? '' : ' · process CPU ${ms('process_cpu_ms')}'}',
              style: const TextStyle(color: navyMuted),
            ),
            if ((p['deskewed_pages'] as num? ?? 0) > 0 ||
                (p['autocropped_pages'] as num? ?? 0) > 0 ||
                (p['sideways_pages'] as num? ?? 0) > 0 ||
                (p['layout_repairs'] as num? ?? 0) > 0)
              Text(
                'Geometry/repair: ${p['deskewed_pages'] ?? 0} deskewed, '
                '${p['sideways_pages'] ?? 0} sideways uprighted, '
                '${p['autocropped_pages'] ?? 0} auto-cropped, '
                '${p['layout_repairs'] ?? 0} layout repair(s)',
                style: const TextStyle(color: navyMuted),
              ),
          ],
        ),
      ),
    );
  }

  // ------------------------------------------------- review / training

  int get _reviewPageCount {
    final out = (lastResult?['pages'] as num?)?.toInt() ??
        (lastResult?['output_pages'] as num?)?.toInt() ??
        0;
    if (out > 0) return out;
    // Failed/salvaged run: still review the source pages.
    return (lastResult?['input_pages'] as num?)?.toInt() ?? 0;
  }

  Future<void> _loadReviewPage() async {
    final input = inputPath;
    final output = _outputController.text.trim();
    if (input == null || _reviewPageCount == 0) return;
    setState(() => reviewLoading = true);
    try {
      final src = await RustBridge.renderPagePng(path: input, page: reviewPage);
      final out = output.isEmpty
          ? const <String, dynamic>{'ok': false, 'error': 'no output yet'}
          : await RustBridge.renderPagePng(path: output, page: reviewPage);
      if (!mounted) return;
      setState(() {
        reviewSourcePng = src['ok'] == true
            ? base64Decode(src['png_base64'] as String)
            : null;
        reviewOutputPng = out['ok'] == true
            ? base64Decode(out['png_base64'] as String)
            : null;
      });
      if (src['ok'] != true) {
        _appendLog('Review render (source): ${src['error']}');
        diag.log('review render source failed page=${reviewPage + 1}: '
            '${src['error']}');
      }
      if (out['ok'] != true && output.isNotEmpty) {
        _appendLog('Review render (output): ${out['error']}');
        diag.log('review render output failed page=${reviewPage + 1}: '
            '${out['error']}');
      }
    } catch (e) {
      _appendLog('Review render failed: $e');
      diag.log('review render failed page=${reviewPage + 1}: $e');
    }
    diag.flush();
    if (mounted) setState(() => reviewLoading = false);
  }

  static const _flagCategories = [
    'missing-text',
    'wrong-text',
    'layout-shift',
    'miscrop',
    'diagram-damage',
    'colour',
    'link',
    'other',
  ];

  Future<void> _flagAt(double x, double y) async {
    var category = _flagCategories.first;
    final noteController = TextEditingController();
    final saved = await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: Text('Flag flaw — page ${reviewPage + 1}'),
        content: Column(mainAxisSize: MainAxisSize.min, children: [
          DropdownButtonFormField<String>(
            value: category,
            decoration: const InputDecoration(labelText: 'Category'),
            items: _flagCategories
                .map((c) => DropdownMenuItem(value: c, child: Text(c)))
                .toList(),
            onChanged: (v) => category = v ?? category,
          ),
          TextField(
            controller: noteController,
            decoration: const InputDecoration(
                labelText: 'Note (what is wrong here?)'),
            maxLines: 3,
          ),
        ]),
        actions: [
          TextButton(
              onPressed: () => Navigator.pop(context, false),
              child: const Text('Cancel')),
          ElevatedButton(
              onPressed: () => Navigator.pop(context, true),
              child: const Text('Flag it')),
        ],
      ),
    );
    if (saved == true && mounted) {
      setState(() => flags.add({
            'page': reviewPage + 1,
            'x': double.parse(x.toStringAsFixed(3)),
            'y': double.parse(y.toStringAsFixed(3)),
            'category': category,
            'note': noteController.text.trim(),
          }));
      _appendLog('Flagged page ${reviewPage + 1} ($category) at '
          '${(x * 100).round()}%, ${(y * 100).round()}%');
    }
  }

  String _flagContextForPage(int page) {
    final pageFlags = flags.where((f) => f['page'] == page + 1).toList();
    if (pageFlags.isEmpty) return '';
    return pageFlags
        .map((f) => '- [${f['category']}] at x=${f['x']}, y=${f['y']} '
            '(0-1 page coords): ${f['note']}')
        .join('\n');
  }

  Future<void> _retryCurrentPage() async {
    _logAction('retry-page', 'hit');
    final input = inputPath;
    final output = _outputController.text.trim();
    if (input == null || output.isEmpty || converting) return;
    setState(() => converting = true);
    _startProgressPolling();
    try {
      final result = await RustBridge.retryPage(
        input: input,
        output: output,
        page: reviewPage,
        ollamaUrl: settings.ollamaUrl,
        model: settings.model,
        flagContext: _flagContextForPage(reviewPage),
        preset: settings.preset,
      );
      final log = result['log'];
      if (log is List) {
        _appendLogLines([for (final line in log) line.toString()]);
        for (final line in log) {
          diag.log('core retry: $line');
        }
      }
      diag.log('retry page ${reviewPage + 1}: ok=${result['ok']}'
          '${result['ok'] == true ? '' : ' error=${result['error']}'}');
      diag.flush();
      if (result['ok'] == true) {
        _appendLog('Page ${reviewPage + 1} re-run done'
            '${result['version_path'] != null ? ' (prior version kept for undo)' : ''}.');
        await _loadReviewPage();
      } else {
        _appendLog('Retry failed: ${result['error']}');
      }
    } catch (e) {
      _appendLog('Retry failed: $e');
      diag.log('retry page ${reviewPage + 1} failed: $e');
      diag.flush();
    }
    _stopProgressPolling();
    if (mounted) setState(() => converting = false);
  }

  Future<void> _undoCurrentPage() async {
    _logAction('undo-page', 'hit');
    final output = _outputController.text.trim();
    if (output.isEmpty) return;
    try {
      final result =
          await RustBridge.undoPage(output: output, page: reviewPage);
      if (result['ok'] == true) {
        _appendLog('Page ${reviewPage + 1} restored from '
            '${p.basename(result['version_path'].toString())} '
            '(versions are kept; re-run to redo).');
        await _loadReviewPage();
      } else {
        _appendLog('Undo: ${result['error']}');
        diag.log('undo page ${reviewPage + 1} failed: ${result['error']}');
      }
    } catch (e) {
      _appendLog('Undo failed: $e');
      diag.log('undo page ${reviewPage + 1} failed: $e');
    }
    diag.flush();
  }

  Future<void> _exportBundle() async {
    _logAction('export-bundle', 'hit');
    final input = inputPath;
    final output = _outputController.text.trim();
    if (input == null || output.isEmpty) return;
    final zipPath = await FilePicker.platform.saveFile(
      dialogTitle: 'Save training bundle',
      fileName: 'papertrail-training-bundle.zip',
      type: FileType.custom,
      allowedExtensions: ['zip'],
    );
    if (zipPath == null) return;
    try {
      final spec = jsonEncode({
        'source': input,
        'output': output,
        'flags': flags,
        'report': lastResult ?? {},
        'log': statusLog,
      });
      final result = await RustBridge.exportTrainingBundle(
          specJson: spec, zipPath: zipPath);
      if (result['ok'] == true) {
        _appendLog('Training bundle saved: ${p.basename(zipPath)} '
            '(${result['flags']} flag(s), paths redacted).');
        diag.log('training bundle exported: ${p.basename(zipPath)} '
            'flags=${result['flags']} bytes=${_fileSize(zipPath)}');
      } else {
        _appendLog('Bundle export failed: ${result['error']}');
        diag.log('training bundle export failed: ${result['error']}');
      }
    } catch (e) {
      _appendLog('Bundle export failed: $e');
      diag.log('training bundle export failed: $e');
    }
    diag.flush();
  }

  Future<void> _runBenchmark() async {
    _logAction('benchmark', 'hit');
    final picked = await FilePicker.platform.pickFiles(
      dialogTitle: 'Pick benchmark manifest JSON',
      type: FileType.custom,
      allowedExtensions: ['json'],
    );
    final manifest = picked?.files.single.path;
    if (manifest == null) return;
    _appendLog('Running benchmark ${p.basename(manifest)}…');
    try {
      final result = await RustBridge.benchmark(
        manifestPath: manifest,
        ollamaUrl: settings.ollamaUrl,
        model: settings.model,
      );
      if (mounted) setState(() => benchmarkResult = result);
      final pairs = result['pairs'];
      if (pairs is List) {
        for (final pair in pairs) {
          if (pair is Map) {
            _appendLog('benchmark ${pair['name']}: '
                'ink ratio ${(pair['mean_ink_ratio'] as num?)?.toStringAsFixed(2)}, '
                'grid MAE ${(pair['mean_ink_grid_mae'] as num?)?.toStringAsFixed(3)}, '
                'text ${pair['output_text_chars']} chars'
                '${pair['error'] != null ? ' — ${pair['error']}' : ''}');
          }
        }
      }
      diag.log('benchmark ${p.basename(manifest)}: '
          'pairs=${pairs is List ? pairs.length : 0} '
          'error=${result['error']}');
      diag.flush();
      if (result['error'] != null) {
        _appendLog('Benchmark: ${result['error']}');
      } else {
        _appendLog('Benchmark done'
            '${result['report_path'] != null ? ' (report: ${p.basename(result['report_path'].toString())})' : ''}.');
      }
    } catch (e) {
      _appendLog('Benchmark failed: $e');
      diag.log('benchmark failed: $e');
      diag.flush();
    }
  }

  // ---------------------------------------------------------- batch queue

  Future<File> _batchQueueFile() async {
    final dir = await getApplicationSupportDirectory();
    await dir.create(recursive: true);
    return File(p.join(dir.path, 'papertrail_batch_queue.json'));
  }

  Future<void> _persistBatchQueue() async {
    try {
      final f = await _batchQueueFile();
      await f.writeAsString(jsonEncode(batchQueue));
    } catch (_) {}
  }

  Future<void> _loadBatchQueue() async {
    try {
      final f = await _batchQueueFile();
      if (!await f.exists()) return;
      final decoded = jsonDecode(await f.readAsString());
      if (decoded is List && mounted) {
        setState(() {
          batchQueue
            ..clear()
            ..addAll(decoded
                .whereType<Map>()
                .map((e) => e.map((k, v) => MapEntry(k.toString(), v))));
          // Anything mid-flight when the app closed is resumable.
          for (final item in batchQueue) {
            if (item['status'] == 'running') item['status'] = 'pending';
          }
        });
      }
    } catch (_) {}
  }

  void _addToBatch(List<String> paths) {
    setState(() {
      for (final path in paths) {
        if (p.extension(path).toLowerCase() != '.pdf') continue;
        if (batchQueue.any((q) => q['input'] == path)) continue;
        batchQueue.add({
          'input': path,
          'output': p.join(p.dirname(path), p.basename(path)),
          'status': 'pending',
        });
      }
    });
    _persistBatchQueue();
  }

  /// Sequential batch: one conversion at a time (the GPU vision
  /// queue is the bottleneck), state persisted after each item so
  /// an overnight run can resume where it stopped.
  Future<void> _runBatch() async {
    _logAction('batch-convert', 'hit');
    if (batchRunning) return;
    // Outputs keep original filenames: ask once whether the
    // batch overwrites originals or lands in a chosen folder.
    final pendingItems =
        batchQueue.where((q) => q['status'] != 'done').toList();
    if (pendingItems.any(
        (q) => p.equals(q['input'].toString(), q['output'].toString()))) {
      if (!mounted) return;
      final choice = await showDialog<String>(
        context: context,
        builder: (ctx) => AlertDialog(
          title: const Text('Overwrite the originals?'),
          content: const Text(
              'Batch outputs keep the original filenames. '
              'Overwrite each original in place, or choose one '
              'output folder for the whole batch?'),
          actions: [
            TextButton(
                onPressed: () => Navigator.pop(ctx, 'cancel'),
                child: const Text('Cancel')),
            TextButton(
                onPressed: () => Navigator.pop(ctx, 'folder'),
                child: const Text('Choose folder…')),
            ElevatedButton(
                onPressed: () => Navigator.pop(ctx, 'overwrite'),
                child: const Text('Overwrite originals')),
          ],
        ),
      );
      if (choice == 'folder') {
        final dir = await FilePicker.platform.getDirectoryPath(
          dialogTitle: 'Choose batch output folder',
        );
        if (dir == null) return;
        for (final item in pendingItems) {
          item['output'] =
              p.join(dir, p.basename(item['input'].toString()));
        }
        await _persistBatchQueue();
      } else if (choice != 'overwrite') {
        return;
      }
    }
    setState(() => batchRunning = true);
    _startProgressPolling();
    var done = 0;
    var failed = 0;
    for (final item in batchQueue) {
      if (item['status'] == 'done') continue;
      if (!mounted) break;
      setState(() => item['status'] = 'running');
      await _persistBatchQueue();
      _appendLog('Batch: converting ${p.basename(item['input'].toString())}…');
      try {
        final result = await RustBridge.convert(
          input: item['input'].toString(),
          output: item['output'].toString(),
          ollamaUrl: settings.ollamaUrl,
          model: settings.model,
          preset: settings.preset,
        );
        final ok = result['ok'] == true;
        if (mounted) {
          setState(() {
            item['status'] = ok ? 'done' : 'failed';
            item['error'] = ok ? null : result['error']?.toString();
            item['pages'] = result['pages'];
          });
        }
        diag.log('batch item ${p.basename(item['input'].toString())}: '
            'ok=$ok pages=${result['pages']}'
            '${ok ? '' : ' error=${result['error']}'}');
        diag.flush();
        if (ok) {
          done++;
        } else {
          failed++;
          _appendLog('Batch failed: ${p.basename(item['input'].toString())} '
              '— ${result['error']}');
        }
      } catch (e) {
        failed++;
        diag.log('batch item ${p.basename(item['input'].toString())} '
            'failed: $e');
        diag.flush();
        if (mounted) {
          setState(() {
            item['status'] = 'failed';
            item['error'] = e.toString();
          });
        }
      }
      await _persistBatchQueue();
    }
    _appendLog('Batch finished: $done done, $failed failed, '
        '${batchQueue.where((q) => q['status'] == 'done').length}/'
        '${batchQueue.length} total done.');
    diag.log('batch finished: $done done, $failed failed');
    diag.flush();
    _stopProgressPolling();
    if (mounted) setState(() => batchRunning = false);
  }

  Widget _batchPanel() {
    if (batchQueue.isEmpty) return const SizedBox.shrink();
    final pending =
        batchQueue.where((q) => q['status'] != 'done').length;
    return Card(
      child: Padding(
        padding: const EdgeInsets.fromLTRB(12, 10, 12, 10),
        child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
          Row(children: [
            const Expanded(
              child: Text('Batch queue',
                  style:
                      TextStyle(fontSize: 15, fontWeight: FontWeight.w600)),
            ),
            ElevatedButton.icon(
              onPressed: batchRunning || pending == 0 ? null : _runBatch,
              icon: const Icon(Icons.play_arrow),
              label: Text(batchRunning
                  ? 'Running…'
                  : 'Run / resume ($pending pending)'),
            ),
            const SizedBox(width: 8),
            TextButton(
              onPressed: batchRunning
                  ? null
                  : () {
                      setState(() => batchQueue
                          .removeWhere((q) => q['status'] == 'done'));
                      _persistBatchQueue();
                    },
              child: const Text('Clear done'),
            ),
          ]),
          const SizedBox(height: 6),
          for (final item in batchQueue)
            Padding(
              padding: const EdgeInsets.symmetric(vertical: 2),
              child: Row(children: [
                Icon(
                  item['status'] == 'done'
                      ? Icons.check_circle_outline
                      : item['status'] == 'running'
                          ? Icons.hourglass_top
                          : item['status'] == 'failed'
                              ? Icons.error_outline
                              : Icons.schedule,
                  size: 16,
                  color: navyMuted,
                ),
                const SizedBox(width: 8),
                Expanded(
                  child: Text(
                    '${p.basename(item['input'].toString())} — ${item['status']}'
                    '${item['error'] != null ? ': ${item['error']}' : ''}',
                    overflow: TextOverflow.ellipsis,
                  ),
                ),
              ]),
            ),
        ]),
      ),
    );
  }

  // ---------------------------------------------------------- review UI

  List<dynamic> get _currentBlockBoxes {
    final reports = lastResult?['page_reports'];
    if (reports is List && reviewPage < reports.length) {
      final boxes = (reports[reviewPage] as Map?)?['block_boxes'];
      if (boxes is List) return boxes;
    }
    return const [];
  }

  Widget _pageImage(Uint8List? png, String label, {bool flaggable = false}) {
    return Column(children: [
      Text(label, style: const TextStyle(color: navyMuted)),
      const SizedBox(height: 4),
      Container(
        height: 420,
        decoration: BoxDecoration(
          color: Colors.white,
          borderRadius: BorderRadius.circular(8),
          border: Border.all(color: navyCardBorder),
        ),
        child: png == null
            ? const Center(
                child: Text('not rendered',
                    style: TextStyle(color: navyMuted)))
            : LayoutBuilder(builder: (context, constraints) {
                final image = Image.memory(png, fit: BoxFit.contain);
                final stack = Stack(fit: StackFit.expand, children: [
                  image,
                  if (flaggable && showHeatmap)
                    CustomPaint(
                        painter: _HeatmapPainter(_currentBlockBoxes)),
                  if (flaggable)
                    CustomPaint(
                        painter: _FlagPainter(flags
                            .where((f) => f['page'] == reviewPage + 1)
                            .toList())),
                ]);
                if (!flaggable) return stack;
                return GestureDetector(
                  onTapDown: (details) {
                    final x = (details.localPosition.dx /
                            constraints.maxWidth)
                        .clamp(0.0, 1.0);
                    final y = (details.localPosition.dy / 420)
                        .clamp(0.0, 1.0);
                    _flagAt(x, y);
                  },
                  child: stack,
                );
              }),
      ),
    ]);
  }

  Widget _reviewPanel() {
    if (lastResult == null || _reviewPageCount == 0) {
      return const SizedBox.shrink();
    }
    final reports = lastResult?['page_reports'];
    Map? pageReport;
    if (reports is List && reviewPage < reports.length) {
      pageReport = reports[reviewPage] as Map?;
    }
    final verification = pageReport?['verification'] as Map?;
    return Card(
      child: Padding(
        padding: const EdgeInsets.fromLTRB(12, 10, 12, 10),
        child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
          Row(children: [
            const Expanded(
              child: Text('Review — click the output to flag a flaw',
                  style:
                      TextStyle(fontSize: 15, fontWeight: FontWeight.w600)),
            ),
            IconButton(
              onPressed: reviewPage > 0
                  ? () {
                      setState(() => reviewPage--);
                      _loadReviewPage();
                    }
                  : null,
              icon: const Icon(Icons.chevron_left),
            ),
            Text('Page ${reviewPage + 1} / $_reviewPageCount'),
            IconButton(
              onPressed: reviewPage + 1 < _reviewPageCount
                  ? () {
                      setState(() => reviewPage++);
                      _loadReviewPage();
                    }
                  : null,
              icon: const Icon(Icons.chevron_right),
            ),
          ]),
          Wrap(spacing: 8, runSpacing: 4, children: [
            FilterChip(
              label: const Text('Confidence heatmap'),
              selected: showHeatmap,
              onSelected: (v) => setState(() => showHeatmap = v),
            ),
            FilterChip(
              label: const Text('Before/after slider'),
              selected: sliderMode,
              onSelected: (v) => setState(() => sliderMode = v),
            ),
            ElevatedButton.icon(
              onPressed: converting ? null : _retryCurrentPage,
              icon: const Icon(Icons.replay),
              label: const Text('Re-run page with flags'),
            ),
            OutlinedButton.icon(
              onPressed: _undoCurrentPage,
              icon: const Icon(Icons.undo),
              label: const Text('Undo page'),
            ),
            OutlinedButton.icon(
              onPressed: _exportBundle,
              icon: const Icon(Icons.archive_outlined),
              label: Text('Export training bundle (${flags.length} flags)'),
            ),
            OutlinedButton.icon(
              onPressed: _runBenchmark,
              icon: const Icon(Icons.speed),
              label: const Text('Benchmark…'),
            ),
          ]),
          const SizedBox(height: 8),
          if (reviewLoading) const LinearProgressIndicator(),
          if (sliderMode) ...[
            SizedBox(
              height: 460,
              child: Stack(fit: StackFit.expand, children: [
                _pageImage(reviewSourcePng, 'Source'),
                ClipRect(
                  child: Align(
                    alignment: Alignment.centerLeft,
                    widthFactor: sliderValue,
                    child: SizedBox(
                      width: MediaQuery.of(context).size.width,
                      child: _pageImage(reviewOutputPng, 'Output',
                          flaggable: true),
                    ),
                  ),
                ),
              ]),
            ),
            Slider(
              value: sliderValue,
              onChanged: (v) => setState(() => sliderValue = v),
            ),
          ] else
            Row(crossAxisAlignment: CrossAxisAlignment.start, children: [
              Expanded(child: _pageImage(reviewSourcePng, 'Source')),
              const SizedBox(width: 10),
              Expanded(
                  child: _pageImage(reviewOutputPng, 'Output (click to flag)',
                      flaggable: true)),
            ]),
          if (verification != null) ...[
            const SizedBox(height: 8),
            Text(
              'Verification page ${reviewPage + 1}: '
              'ink ratio ${(verification['ink_ratio'] as num?)?.toStringAsFixed(2)}, '
              'grid MAE ${(verification['ink_grid_mae'] as num?)?.toStringAsFixed(3)}, '
              'text recall ${(((verification['text_token_recall'] as num?) ?? 0) * 100).round()}%, '
              '${(verification['overlaps'] as List?)?.length ?? 0} overlap(s), '
              '${(verification['miscrops'] as List?)?.length ?? 0} miscrop(s), '
              '${pageReport?['obscured_blocks'] ?? 0} obscured',
              style: const TextStyle(color: navyMuted),
            ),
            for (final w in (pageReport?['warnings'] as List? ?? const []))
              Text('• $w', style: const TextStyle(color: navyMuted)),
          ],
          if (flags.isNotEmpty) ...[
            const SizedBox(height: 8),
            const Text('Flags',
                style: TextStyle(fontWeight: FontWeight.w600)),
            for (var i = 0; i < flags.length; i++)
              Row(children: [
                Expanded(
                  child: Text('Page ${flags[i]['page']} '
                      '[${flags[i]['category']}] '
                      '${flags[i]['note']}'),
                ),
                IconButton(
                  icon: const Icon(Icons.close, size: 16),
                  onPressed: () => setState(() => flags.removeAt(i)),
                ),
              ]),
          ],
          if (benchmarkResult != null) ...[
            const SizedBox(height: 8),
            Text(
              'Benchmark: mean ink ratio '
              '${(benchmarkResult!['mean_ink_ratio'] as num?)?.toStringAsFixed(2)}, '
              'mean grid MAE '
              '${(benchmarkResult!['mean_ink_grid_mae'] as num?)?.toStringAsFixed(3)} '
              'over ${(benchmarkResult!['pairs'] as List?)?.length ?? 0} pair(s)',
              style: const TextStyle(color: navyMuted),
            ),
          ],
        ]),
      ),
    );
  }

  Widget _buildConvertTab() {
    return _tabPage(0, [
      _ollamaStatusStrip(),
      const SizedBox(height: 10),
      DropTarget(
        onDragDone: (detail) {
          final paths = detail.files.map((f) => f.path).toList();
          if (paths.length == 1) {
            _setInput(paths.first);
          } else if (paths.length > 1) {
            _setInput(paths.first);
            _addToBatch(paths);
            _appendLog('${paths.length} PDFs queued in the batch '
                'queue below (runs sequentially, resumable).');
          }
        },
        child: GestureDetector(
          onTap: converting ? null : _pickPdf,
          child: CustomPaint(
            painter: _DashedBorderPainter(),
            child: Container(
              height: 138,
              width: double.infinity,
              decoration: BoxDecoration(
                color: navySidebar,
                borderRadius: BorderRadius.circular(14),
              ),
              child: Center(
                child: Column(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    const Icon(Icons.picture_as_pdf_outlined,
                        size: 34, color: accentCyan),
                    const SizedBox(height: 10),
                    Text(
                      inputPath == null
                          ? 'Drop a scanned PDF here'
                          : p.basename(inputPath!),
                      textAlign: TextAlign.center,
                      style: const TextStyle(
                          fontSize: 15, fontWeight: FontWeight.w600),
                    ),
                    const SizedBox(height: 4),
                    Text(
                      inputPath == null
                          ? 'or click to pick one — it is rebuilt into a '
                              'native-looking PDF on this machine'
                          : inputPath!,
                      textAlign: TextAlign.center,
                      style: const TextStyle(color: navyMuted),
                    ),
                  ],
                ),
              ),
            ),
          ),
        ),
      ),
      const SizedBox(height: 10),
      Row(children: [
        ElevatedButton.icon(
          onPressed: converting ? null : _pickPdf,
          icon: const Icon(Icons.folder_open),
          label: const Text('Pick PDF'),
        ),
        const SizedBox(width: 8),
        if (inputPath != null)
          TextButton(
            onPressed: converting
                ? null
                : () => setState(() {
                      inputPath = null;
                      _outputController.clear();
                    }),
            child: const Text('Clear'),
          ),
        const SizedBox(width: 16),
        const Text('Preset:'),
        const SizedBox(width: 6),
        DropdownButton<String>(
          value: settings.preset,
          items: const [
            DropdownMenuItem(value: 'manual', child: Text('Manual')),
            DropdownMenuItem(value: 'receipt', child: Text('Receipt')),
            DropdownMenuItem(value: 'form', child: Text('Form')),
            DropdownMenuItem(value: 'book', child: Text('Book')),
          ],
          onChanged: (v) {
            if (v == null) return;
            setState(() => settings.preset = v);
            _save();
          },
        ),
        const SizedBox(width: 16),
        OutlinedButton.icon(
          onPressed: () async {
            final picked = await FilePicker.platform.pickFiles(
              dialogTitle: 'Add PDFs to batch queue',
              type: FileType.custom,
              allowedExtensions: ['pdf'],
              allowMultiple: true,
            );
            final paths = picked?.files
                .map((f) => f.path)
                .whereType<String>()
                .toList();
            if (paths != null && paths.isNotEmpty) {
              _addToBatch(paths);
              _appendLog('${paths.length} PDF(s) added to the batch queue.');
            }
          },
          icon: const Icon(Icons.queue_outlined),
          label: const Text('Add to batch'),
        ),
      ]),
      const SizedBox(height: 10),
      Row(children: [
        Expanded(
          child: TextField(
            controller: _outputController,
            decoration: const InputDecoration(
              labelText: 'Output PDF',
              hintText: 'Pick an input PDF first',
            ),
          ),
        ),
        const SizedBox(width: 8),
        ElevatedButton(
          onPressed: converting ? null : _pickOutput,
          child: const Text('Choose folder…'),
        ),
      ]),
      const SizedBox(height: 10),
      Row(children: [
        ElevatedButton.icon(
          onPressed:
              (converting || inputPath == null) ? null : _convert,
          icon: const Icon(Icons.auto_fix_high_outlined),
          label: Text(converting ? 'Converting…' : 'Convert'),
        ),
        if (converting) ...[
          const SizedBox(width: 8),
          OutlinedButton.icon(
            onPressed: () {
              diag.log('cancel requested by user');
              diag.flush();
              RustBridge.cancel();
              _appendLog('Cancelling… completed pages are checkpointed.');
            },
            icon: const Icon(Icons.stop_circle_outlined),
            label: const Text('Cancel'),
          ),
        ],
        const SizedBox(width: 12),
        Expanded(
          child: Text(
            'Model ${settings.model} at ${settings.ollamaUrl} '
            '(change in Settings). Nothing leaves this machine.',
            style: const TextStyle(color: navyMuted),
          ),
        ),
      ]),
      if (converting || batchRunning || convertProgress != null) ...[
        const SizedBox(height: 10),
        _progressPanel(),
      ],
      if (lastPipeline != null) ...[
        const SizedBox(height: 10),
        _utilizationPanel(),
      ],
      if (batchQueue.isNotEmpty) ...[
        const SizedBox(height: 10),
        _batchPanel(),
      ],
      if (lastResult != null) ...[
        const SizedBox(height: 10),
        _reviewPanel(),
      ],
      const SizedBox(height: 12),
      const Text('Progress',
          style: TextStyle(fontSize: 15, fontWeight: FontWeight.w600)),
      const SizedBox(height: 6),
      Container(
        height: 240,
        width: double.infinity,
        padding: const EdgeInsets.all(12),
        decoration: BoxDecoration(
          color: navySidebar,
          borderRadius: BorderRadius.circular(12),
          border: Border.all(color: navyCardBorder),
        ),
        child: statusLog.isEmpty
            ? const Text(
                'Drop a scanned PDF, check the output name, then Convert.',
                style: TextStyle(color: navyMuted),
              )
            : ListView.builder(
                controller: _logScroll,
                itemCount: statusLog.length,
                itemBuilder: (context, i) => Text(
                  statusLog[i],
                  style: const TextStyle(
                      fontFamily: 'monospace', fontSize: 12.5, height: 1.45),
                ),
              ),
      ),
    ]);
  }

  // ------------------------------------------------------ Settings tab

  Widget _setupStep(bool done, String label) {
    return Row(children: [
      Icon(
        done ? Icons.check_circle_outline : Icons.radio_button_unchecked,
        color: done ? accentCyan : navyMuted,
        size: 18,
      ),
      const SizedBox(width: 8),
      Expanded(child: Text(label)),
    ]);
  }

  Future<void> _copyText(String text, String what) async {
    await Clipboard.setData(ClipboardData(text: text));
    _ollamaLog('$what copied: $text');
  }

  String get _manualInstallCommand {
    if (Platform.isWindows) {
      return 'winget install -e --id Ollama.Ollama';
    }
    if (Platform.isMacOS) return 'brew install --cask ollama';
    return 'curl -fsSL https://ollama.com/install.sh | sh';
  }

  Widget _ollamaSetupCard() {
    final installed = ollamaInstalledPath != null || ollamaRunning == true;
    final running = ollamaRunning == true;
    return _sectionCard('Local AI (Ollama) setup', Icons.psychology_outlined, [
      const Text(
          'Scanned pages are read by a vision model running locally '
          'in Ollama — on this machine only, nothing is uploaded. '
          'Set it up once here; no terminal needed.'),
      _setupStep(installed,
          installed ? 'Ollama installed' : '1. Install Ollama'),
      _setupStep(running,
          running ? 'Ollama running at $_ollamaBase' : '2. Start Ollama'),
      _setupStep(
          _modelReady,
          _modelReady
              ? 'Vision model ${settings.model} downloaded'
              : '3. Download the vision model (${settings.model})'),
      Text('Status: $ollamaStatus'),
      if (ollamaSetupLog.isNotEmpty) Text(ollamaSetupLog),
      if (ollamaProgress != null)
        LinearProgressIndicator(value: ollamaProgress)
      else if (ollamaBusy)
        const LinearProgressIndicator(),
      TextFormField(
        key: ValueKey('ollamaUrl_$_settingsVersion'),
        initialValue: settings.ollamaUrl,
        decoration: const InputDecoration(labelText: 'Ollama URL'),
        onChanged: (v) {
          settings.ollamaUrl = v;
          _save();
        },
        onFieldSubmitted: (_) => _checkOllama(),
      ),
      TextFormField(
        key: ValueKey('model_$_settingsVersion'),
        initialValue: settings.model,
        decoration:
            const InputDecoration(labelText: 'Vision model'),
        onChanged: (v) {
          settings.model = v;
          _save();
        },
        onFieldSubmitted: (_) => _checkOllama(),
      ),
      Wrap(spacing: 8, runSpacing: 8, children: [
        ElevatedButton(
          onPressed: ollamaBusy ? null : _checkOllama,
          child: const Text('Check again'),
        ),
        if (!installed)
          ElevatedButton.icon(
            onPressed: ollamaBusy ? null : _installOllama,
            icon: const Icon(Icons.download_outlined),
            label: Text(Platform.isWindows
                ? 'Download & install Ollama'
                : Platform.isMacOS
                    ? 'Install Ollama'
                    : 'Get Ollama'),
          ),
        if (!installed && (Platform.isWindows || Platform.isMacOS))
          ElevatedButton(
            onPressed: ollamaBusy ? null : _installOllamaPackageManager,
            child: Text(Platform.isWindows
                ? 'Install via winget'
                : 'Install via Homebrew'),
          ),
        if (installed && !running)
          ElevatedButton.icon(
            onPressed: ollamaBusy ? null : _startOllama,
            icon: const Icon(Icons.play_arrow_outlined),
            label: const Text('Start Ollama'),
          ),
        if (running && !_modelReady)
          ElevatedButton.icon(
            onPressed: ollamaBusy ? null : _pullModel,
            icon: const Icon(Icons.download_outlined),
            label: Text('Download model ${settings.model}'),
          ),
        if (running && _modelReady)
          TextButton(
            onPressed: ollamaBusy ? null : _pullModel,
            child: Text('Re-download ${settings.model}'),
          ),
        TextButton(
          onPressed: _openOllamaDownloadPage,
          child: const Text('ollama.com/download'),
        ),
      ]),
      if (ollamaModels.isNotEmpty)
        Text('Installed models: ${ollamaModels.join(', ')}',
            style: const TextStyle(color: navyMuted)),
      const Divider(),
      const Text('Manual setup (if the buttons above cannot run)',
          style: TextStyle(fontWeight: FontWeight.w600)),
      Text('1. Install Ollama: $_manualInstallCommand\n'
          '   …or download it from ollama.com/download and run the installer.\n'
          '2. Start it: open the Ollama app, or run: ollama serve\n'
          '3. Download the vision model: ollama pull ${settings.model}\n'
          '4. Verify: ollama list — then press Check again above. '
          'Ollama should answer at ${settings.ollamaUrl}.'),
      Wrap(spacing: 8, children: [
        TextButton.icon(
          onPressed: () =>
              _copyText(_manualInstallCommand, 'Install command'),
          icon: const Icon(Icons.content_copy, size: 16),
          label: const Text('Copy install command'),
        ),
        TextButton.icon(
          onPressed: () =>
              _copyText('ollama pull ${settings.model}', 'Pull command'),
          icon: const Icon(Icons.content_copy, size: 16),
          label: const Text('Copy pull command'),
        ),
      ]),
      TextButton.icon(
        onPressed: _resetSettings,
        icon: const Icon(Icons.restore, size: 16),
        label: const Text('Reset settings to defaults'),
      ),
      if (!_settingsLoaded) const Text('Loading saved settings…'),
    ]);
  }


  Future<void> _runSelfTest(String mode) async {
    if (_selfTestRunning || converting) return;
    final seed = DateTime.now().millisecondsSinceEpoch % 100000;
    diag.log('self-test suite start: mode=$mode seed=$seed');
    diag.flush();
    setState(() {
      _selfTestRunning = true;
      _selfTestStopRequested = false;
      _selfTestStatus = mode == 'deep'
          ? 'Deep learn running (20 synthetic documents, takes '
              'as long as it needs). Stop any time — '
              'completed categories are kept.'
          : 'Quick learn running (6 synthetic documents, roughly '
              'about 5 minutes on a fast GPU). Stop any time — '
              'completed categories are kept.';
    });
    _startProgressPolling();
    try {
      final card = await RustBridge.selfTest(
        mode: mode,
        ollamaUrl: settings.ollamaUrl,
        model: settings.model,
        outDir: _screenshotDir().path,
        seed: seed,
      );
      final cats = (card['categories'] as List?) ?? const [];
      for (final c in cats) {
        diag.log('self-test category ${c['name']}: ${c['status']} '
            'coverage=${(((c['word_coverage'] as num?) ?? 0) * 100).round()}% '
            'elapsed_ms=${c['elapsed_ms']}');
      }
      diag.log('self-test suite end: mode=$mode seed=$seed '
          'partial=${card['partial']} '
          'stop_requested=$_selfTestStopRequested '
          'elapsed_ms=${card['elapsed_ms']} error=${card['error']} '
          'core=${card['core_build']} model=${card['model']} '
          'export_zip=Downloads/papertrail-selftest.zip '
          'export_bytes=${card['export_bytes']} '
          'export_omitted=${(card['export_omitted'] as List?)?.length ?? 0}');
      diag.flush();
      if (mounted) {
        setState(() {
          _selfTestCard = card;
          // Buttons re-enable in finally when the core
          // returns; say plainly whether that return was a
          // user stop, a true completion, or an early end.
          _selfTestStatus = card['partial'] == true
              ? (_selfTestStopRequested
                  ? 'Stopped — partial results kept below. '
                      'Self-test zip is ready to send.'
                  : 'Ended early — partial results kept below. '
                      'Self-test zip with log is ready to send.')
              : 'Done. Self-test zip is ready to send.';
        });
      }
    } catch (e) {
      diag.log('self-test suite error: mode=$mode seed=$seed $e');
      diag.flush();
      if (mounted) setState(() => _selfTestStatus = 'Self-test failed: $e');
    } finally {
      _stopProgressPolling();
      if (mounted) setState(() => _selfTestRunning = false);
    }
  }

  Widget _selfTestProgressLine() {
    final prog = convertProgress;
    final total = (prog?['selftest_total'] as num?)?.toInt() ?? 0;
    final done = (prog?['selftest_done'] as num?)?.toInt() ?? 0;
    final current = prog?['selftest_current']?.toString() ?? '';
    if (total == 0) return const SizedBox.shrink();
    final eta = prog?['selftest_eta_ms'] as num?;
    return Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
      LinearProgressIndicator(
          value: total == 0 ? null : (done / total).clamp(0.0, 1.0)),
      const SizedBox(height: 6),
      Text('Category ${done + (done < total ? 1 : 0)}/$total'
          '${current.isEmpty ? '' : ' · $current'}'
          ' · $done done'
          ' · elapsed ${_fmtDuration(prog?['selftest_elapsed_ms'] as num?)}'
          ' · ETA ${eta == null ? 'estimating…' : _fmtDuration(eta)}',
          style: const TextStyle(color: navyMuted, fontSize: 12.5)),
      const SizedBox(height: 6),
    ]);
  }

  Widget _selfTestCardWidget() {
    final card = _selfTestCard;
    final cats = (card?['categories'] as List?) ?? const [];
    return _sectionCard('Self-test', Icons.school_outlined, [
      const Text(
          'Generates synthetic scanned documents with known text '
          '(bills, receipts, manuals, warranty columns, forms, '
          'rotated pages and more) and converts them. Nothing to '
          'feed in; one single zip (measurements, log, and '
          'documents, capped at 8 MB) lands in '
          'Downloads/papertrail-selftest.zip, ready to send for review.'),
      Row(children: [
        Expanded(
          child: ElevatedButton(
            onPressed: (_selfTestRunning || converting)
                ? null
                : () => _runSelfTest('quick'),
            child: const Text('Quick learn'),
          ),
        ),
        const SizedBox(width: 8),
        Expanded(
          child: ElevatedButton(
            onPressed: (_selfTestRunning || converting)
                ? null
                : () => _runSelfTest('deep'),
            child: const Text('Deep learn'),
          ),
        ),
        if (_selfTestRunning) ...[
          const SizedBox(width: 8),
          ElevatedButton(
            onPressed: () {
              _selfTestStopRequested = true;
              diag.log('self-test stop requested by user');
              diag.flush();
              RustBridge.cancel();
            },
            child: const Text('Stop'),
          ),
        ],
      ]),
      if (_selfTestStatus.isNotEmpty) Text(_selfTestStatus),
      if (_selfTestRunning) ...[
        _selfTestProgressLine(),
        _progressPanel(),
      ],
      if (card != null) ...[
        Text('${card['mode'] == 'deep' ? 'Deep' : 'Quick'} learn'
            '${card['partial'] == true ? ' (partial)' : ''} — '
            '${cats.where((c) => c['status'] == 'done').length} done, '
            '${cats.where((c) => c['status'] == 'not-run').length} not run, '
            '${((card['elapsed_ms'] as num? ?? 0) / 1000).round()}s'),
        for (final c in cats)
          Text('${c['status'] == 'not-run' ? '----' : c['status'] == 'error' ? 'error' : 'done'}  '
              '${c['name']}  '
              '${c['status'] == 'not-run' ? '' : '${(((c['word_coverage'] as num?) ?? 0) * 100).round()}% words · ${(((c['elapsed_ms'] as num?) ?? 0) / 1000).round()}s'}'),
        if (card['export_path'] != null)
          Text('Self-test zip: ${card['export_path']} '
              '(${(((card['export_bytes'] as num?) ?? 0) / 1024).round()} KB)'),
        if ((card['export_omitted'] as List?)?.isNotEmpty == true)
          Text('Omitted from export to stay under the cap: '
              '${(card['export_omitted'] as List).join(', ')}'),
      ],
    ]);
  }

  Widget _buildSettingsTab() {
    return _tabPage(1, [
      _ollamaSetupCard(),
      _sectionCard('Check for updates', Icons.sync, [
        Text(updateStatus),
        Row(children: [
          Expanded(
            child: ElevatedButton(
              onPressed: _updaterLocked
                  ? null
                  : () => _checkUpdates(manual: true),
              child: _updaterButtonChild('Check for updates'),
            ),
          ),
          const SizedBox(width: 8),
          Expanded(
            child: ElevatedButton(
              onPressed: _updaterLocked ? null : _reinstallPatch,
              child: _updaterButtonChild('Reinstall / patch'),
            ),
          ),
        ]),
        Text(
            "You're running v$appVersion. The app checks GitHub for "
            'updates when it opens and periodically while open, then '
            'downloads, verifies, installs, and relaunches '
            'automatically. The download runs silently in the '
            'background at a reduced rate, even over a fullscreen '
            'game — no prompts, no focus steal; only the restart '
            'waits for a safe moment (not while converting and not '
            'over a fullscreen app). Update now and Reinstall / '
            'patch bypass the wait. That check is its only network '
            'call besides local Ollama; no files or document '
            'contents are uploaded. '
            '${Platform.isMacOS ? 'Update now downloads the disk image in-app (verified by name, size and SHA-256), swaps the app bundle in place, and relaunches. If anything fails, the old version is restored and the downloaded disk image is offered for manual install.' : 'Update now downloads the installer in-app (verified by name, size and SHA-256), installs silently over this copy, and relaunches.'}'),
        const Text(
            'Reinstall / patch downloads the latest release and '
            'installs it over this copy — use it to repair a broken '
            'install, or as the manual fallback if an automatic '
            'update fails.'),
        if (updateTag != null)
          ElevatedButton(
            onPressed: _updaterLocked
                ? null
                : () => _downloadAndInstallUpdate(manual: true),
            child: _updaterButtonChild('Update now'),
          ),
        if (updateManualPath != null)
          Wrap(spacing: 8, children: [
            ElevatedButton(
                onPressed: _openManualUpdate,
                child: Text(Platform.isMacOS
                    ? 'Open downloaded disk image'
                    : 'Run downloaded installer')),
            TextButton(
                onPressed: _openReleasesPage,
                child: const Text('Open releases page')),
          ]),
        if (updateDownloading) ...[
          Text('Downloading… ${(updateProgress * 100).toStringAsFixed(0)}%'),
          LinearProgressIndicator(value: updateProgress),
        ],
        if (updateStage != null && !updateDownloading) Text(updateStage!),
      ]),
      _selfTestCardWidget(),
      _sectionCard('Diagnostics', Icons.description_outlined, [
        SwitchListTile(
          title: const Text('Enable diagnostics logging'),
          subtitle: const Text(
              'Keeps a small rotating log (startup, updates, '
              'conversions, Ollama setup — file names only, never '
              'file contents) so problems can be diagnosed after '
              'the fact. Crashes write a PaperTrail-crash log to '
              'your Downloads folder.'),
          value: settings.diagnosticsLogging,
          onChanged: (v) {
            setState(() => settings.diagnosticsLogging = v);
            diag.setEnabled(v);
            _save();
          },
        ),
        if (diag.path.isNotEmpty) Text('Log file: ${diag.path}'),
        Wrap(spacing: 8, children: [
          ElevatedButton.icon(
            onPressed: _copyDiagnosticsLog,
            icon: const Icon(Icons.content_copy),
            label: const Text('Copy log'),
          ),
          ElevatedButton.icon(
            onPressed: _openDiagnosticsLog,
            icon: const Icon(Icons.description),
            label: const Text('Open log'),
          ),
          ElevatedButton.icon(
            onPressed: _sendDiagnosticsLog,
            icon: const Icon(Icons.send),
            label: const Text('Send log'),
          ),
          ElevatedButton.icon(
            onPressed: () {
              _logAction('export-log-downloads', 'hit');
              final name = diag.writeDownloadsDiagnostic(
                  'manual', 'manual export', manual: true);
              diag.log('diagnostic copy written to Downloads: $name');
              diag.flush();
              setState(() => _diagStatus = name == null
                  ? 'Export to Downloads failed.'
                  : 'Saved $name to Downloads.');
            },
            icon: const Icon(Icons.download),
            label: const Text('Export to Downloads'),
          ),
        ]),
        Text(_updateDiagLine),
        if (_diagStatus.isNotEmpty) Text(_diagStatus),
      ]),
      _sectionCard('Screenshots', Icons.photo_camera_outlined, [
        const Text(
            'Capture all saves the header plus the full scrolling content of each '
            'tab (Convert, Settings, About) as one tall PNG per '
            'tab in your Downloads folder, overwriting previous '
            'captures.'),
        Wrap(spacing: 8, children: [
          ElevatedButton.icon(
            onPressed: _capturing ? null : _captureAllTabs,
            icon: const Icon(Icons.photo_camera),
            label: const Text('Capture all'),
          ),
          TextButton(
            onPressed: _openScreenshotFolder,
            child: const Text('Open folder'),
          ),
        ]),
        if (_shotStatus.isNotEmpty) Text(_shotStatus),
      ]),
    ]);
  }

  // --------------------------------------------------------- About tab

  Widget _buildAboutTab() {
    return _tabPage(2, [
      _sectionCard('PaperTrail', Icons.picture_as_pdf_outlined, [
        Text('Version $appVersion'),
        Text(coreVersion == null
            ? 'Rust core: not loaded (conversion unavailable until '
                'the core library is present)'
            : 'Rust core: $coreVersion'),
        const Text(
            'Rebuilds scanned documents — manuals, forms, letters, '
            'reports, books, anything scanned — into native-looking '
            'PDFs: real selectable text, clean vector rules and '
            'boxes, and cleaned crops for diagrams and photos — '
            'instead of a blurry page scan with a hidden OCR layer.'),
        const Text('How it works:\n'
            '1. Render each page at 300 dpi; deskew, upright '
            'sideways pages, and auto-crop blank margins.\n'
            '2. A local Ollama vision model reads the layout: '
            'text, tables, diagrams, photos, QR codes, links.\n'
            '3. Clean the crops onto pure white (line art, grey '
            'washes, and colour photos each handled properly); '
            'QR codes stay untouched and scannable.\n'
            '4. Rebuild with embedded Unicode fonts (serif/sans/'
            'mono/condensed typefaces plus CJK, Indic, Thai, '
            'Arabic and other script fonts), vector shapes and '
            'multi-stop/radial gradients, clickable links, and '
            'the document\'s bookmarks, form fields (signature '
            'fields included), annotations, and metadata '
            'carried over.\n'
            '5. Verify the output page by page against the '
            'source, and report CPU/GPU use.'),
        const Text(
            'Everything runs on this machine. The only network '
            'calls are to your local Ollama and the GitHub update '
            'check (on opening and periodically while open); no '
            'files or document contents are uploaded.'),
      ]),
      _sectionCard('Donations', Icons.favorite_border, [
        const Text(
            'Free and open source, and staying that way. Donations '
            'are optional, any amount, none expected.'),
        Wrap(spacing: 8, runSpacing: 8, children: [
          ElevatedButton(
            onPressed: () => _openUrl('https://venmo.com/u/Shawn-Rodis'),
            child: const Text('Venmo @Shawn-Rodis'),
          ),
          ElevatedButton(
            onPressed: () => _openUrl(r'https://cash.app/$ShawnRodis'),
            child: const Text(r'Cash App $ShawnRodis'),
          ),
        ]),
      ]),
    ]);
  }
}

class _DashedBorderPainter extends CustomPainter {
  @override
  void paint(Canvas canvas, Size size) {
    final paint = Paint()
      ..color = accentCyan
      ..style = PaintingStyle.stroke
      ..strokeWidth = 1.6;
    final rrect = RRect.fromRectAndRadius(
        Offset.zero & size, const Radius.circular(14));
    final path = Path()..addRRect(rrect);
    for (final metric in path.computeMetrics()) {
      var distance = 0.0;
      while (distance < metric.length) {
        final next = distance + 7;
        canvas.drawPath(
            metric.extractPath(distance, next.clamp(0, metric.length)),
            paint);
        distance = next + 5;
      }
    }
  }

  @override
  bool shouldRepaint(covariant CustomPainter oldDelegate) => false;
}


/// Confidence heatmap: per-block boxes coloured red (low) to
/// green (high) by effective confidence from the core report.
class _HeatmapPainter extends CustomPainter {
  final List<dynamic> boxes;
  _HeatmapPainter(this.boxes);

  @override
  void paint(Canvas canvas, Size size) {
    for (final entry in boxes) {
      if (entry is! Map) continue;
      final bbox = entry['bbox'];
      if (bbox is! List || bbox.length != 4) continue;
      final conf = (entry['confidence'] as num?)?.toDouble() ?? 0.5;
      final color = Color.lerp(
          const Color(0xFFFF3B30), const Color(0xFF34C759), conf.clamp(0, 1))!;
      final rect = Rect.fromLTRB(
        (bbox[0] as num).toDouble() * size.width,
        (bbox[1] as num).toDouble() * size.height,
        (bbox[2] as num).toDouble() * size.width,
        (bbox[3] as num).toDouble() * size.height,
      );
      canvas.drawRect(
          rect, Paint()..color = color.withOpacity(0.28));
      canvas.drawRect(
          rect,
          Paint()
            ..color = color.withOpacity(0.9)
            ..style = PaintingStyle.stroke
            ..strokeWidth = 1.2);
    }
  }

  @override
  bool shouldRepaint(covariant _HeatmapPainter oldDelegate) =>
      oldDelegate.boxes != boxes;
}

/// Reviewer flag markers on the output page.
class _FlagPainter extends CustomPainter {
  final List<Map<String, dynamic>> pageFlags;
  _FlagPainter(this.pageFlags);

  @override
  void paint(Canvas canvas, Size size) {
    final paint = Paint()..color = const Color(0xFFFF9500);
    final ring = Paint()
      ..color = const Color(0xFFFF9500)
      ..style = PaintingStyle.stroke
      ..strokeWidth = 2;
    for (final flag in pageFlags) {
      final center = Offset(
        ((flag['x'] as num?)?.toDouble() ?? 0) * size.width,
        ((flag['y'] as num?)?.toDouble() ?? 0) * size.height,
      );
      canvas.drawCircle(center, 7, ring);
      canvas.drawCircle(center, 2.5, paint);
    }
  }

  @override
  bool shouldRepaint(covariant _FlagPainter oldDelegate) =>
      oldDelegate.pageFlags != pageFlags;
}
