// PaperTrail — Flutter UI, Rust core (RustDesk-style).
//
// Rebuilds scanned manuals into native-looking PDFs: real
// selectable text, clean vector rules/boxes, and cleaned line-art
// crops for diagrams, instead of a blurry page scan with a hidden
// OCR layer. The conversion pipeline itself (Pdfium 300 dpi
// render, Ollama vision layout, cleanup, rebuild, verify) lives
// in the Rust core and is
// called through lib/rust_bridge.dart (pt_version / pt_convert /
// pt_ollama_check); Dart code in this file is UI only and must not
// reimplement conversion.
//
// Fleet rules implemented here:
//  - Dark blue/black theme, tabs: Convert / Settings / About.
//  - Update check on every opening, no throttle, with a banner
//    (same-version patch detection via the release asset
//    fingerprint, per-asset dismiss, SHA-256-verified download,
//    silent NSIS install + relaunch on Windows, bundle swap with
//    rollback on macOS). Settings has Check for updates next to
//    Reinstall / patch. That check is the app's only network call
//    besides local Ollama; no files or document contents are
//    uploaded. Release assets: PaperTrail-Setup-vX.Y.Z.exe
//    (Windows), PaperTrail-vX.Y.Z.dmg (macOS).
//  - Diagnostics: rotating log in the app-support folder
//    (Settings > Diagnostics, on by default, Copy log / Open log)
//    covering startup, updates, conversions, and Ollama checks —
//    basenames only, never file contents.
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

import 'dart:convert';
import 'dart:io';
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
const String appVersion = '0.1.0';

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
  // problem can be diagnosed after the fact; Copy log / Open log
  // live next to the toggle. See lib/diagnostics.dart.
  bool diagnosticsLogging;

  Settings({
    this.ollamaUrl = 'http://localhost:11434',
    this.model = 'qwen2.5vl',
    this.diagnosticsLogging = true,
  });

  Map<String, dynamic> toJson() => {
        'ollamaUrl': ollamaUrl,
        'model': model,
        'diagnosticsLogging': diagnosticsLogging,
      };

  static Settings fromJson(Map<String, dynamic> j) => Settings(
        ollamaUrl: j['ollamaUrl'] as String? ?? 'http://localhost:11434',
        model: j['model'] as String? ?? 'qwen2.5vl',
        diagnosticsLogging: j['diagnosticsLogging'] as bool? ?? true,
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
  } catch (_) {
    // A missing or corrupt settings file means defaults, no crash.
  }
  return Settings();
}

Future<void> saveSettings(Settings s) async {
  try {
    final f = await _settingsFile();
    await f.writeAsString(jsonEncode(s.toJson()));
  } catch (_) {}
}

// -------------------------------------------------------- diagnostics
//
// One rotating log (lib/diagnostics.dart) in the app-support
// folder next to the settings file, falling back to the temp
// folder if app support is unavailable. Logging never throws and
// never blocks conversion.

final DiagnosticsLog diag = DiagnosticsLog();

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
  } catch (_) {}
}

// ------------------------------------------------------- update state
//
// Auto-update bookkeeping, kept apart from Settings so Reset to
// defaults cannot wipe it (mirrors Homestead's cfg.update):
//  - installedFingerprint: fingerprint (name|size|updated_at|
//    digest) of the release asset this install came from. Same
//    version + different latest fingerprint = patched build.
//  - dismissedFingerprint: the exact asset the user dismissed;
//    that asset stays quiet, a re-uploaded one is offered again.
// The pending/installed marker files bridge the quit-and-relaunch
// gap: before installing, the new fingerprint is written to the
// pending marker; the Windows .bat / macOS helper promotes it to
// the installed marker only after a successful install, and
// deletes it on failure/rollback — so the next launch records
// exactly what actually landed, and a rolled-back update is
// offered again instead of being silently swallowed.

class UpdateState {
  String installedFingerprint;
  String dismissedFingerprint;
  UpdateState({this.installedFingerprint = '', this.dismissedFingerprint = ''});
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

Future<UpdateState> loadUpdateState() async {
  final state = UpdateState();
  try {
    final f = await _updateStateFile();
    if (await f.exists()) {
      final j = jsonDecode(await f.readAsString()) as Map<String, dynamic>;
      state.installedFingerprint =
          (j['installedFingerprint'] as String?) ?? '';
      state.dismissedFingerprint =
          (j['dismissedFingerprint'] as String?) ?? '';
    }
  } catch (_) {}
  try {
    final marker = await _installedMarkerFile();
    final pending = await _pendingMarkerFile();
    if (await marker.exists()) {
      // A self-update landed since last launch: record its asset
      // fingerprint as installed and clear any dismiss of it.
      final fp = (await marker.readAsString()).trim();
      if (fp.isNotEmpty) {
        state.installedFingerprint = fp;
        if (state.dismissedFingerprint == fp) {
          state.dismissedFingerprint = '';
        }
      }
      await marker.delete();
      if (await pending.exists()) await pending.delete();
      await saveUpdateState(state);
    } else if (await pending.exists()) {
      // A pending marker with no promotion means the install
      // failed or rolled back (or never ran): drop it so the
      // update is offered again on this launch's check.
      await pending.delete();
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
    }));
  } catch (_) {}
}

// ---------------------------------------------------------------------- UI

void main() {
  WidgetsFlutterBinding.ensureInitialized();
  runApp(const PaperTrailApp());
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
    with SingleTickerProviderStateMixin {
  Settings settings = Settings();
  bool _settingsLoaded = false;
  int _settingsVersion = 0;

  // Convert tab.
  String? inputPath;
  final TextEditingController _outputController = TextEditingController();
  bool converting = false;
  final List<String> statusLog = [];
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
  UpdateState _updateState = UpdateState();

  late final TabController _tabs;
  // One RepaintBoundary per tab, wrapping that tab's full scrolling
  // content (not the viewport), so Capture all saves one tall PNG
  // per tab. See _captureAllTabs.
  final List<GlobalKey> _tabShotKeys = [GlobalKey(), GlobalKey(), GlobalKey()];
  final List<ScrollController> _tabScrolls = [
    ScrollController(),
    ScrollController(),
    ScrollController(),
  ];
  bool _capturing = false;
  String _shotStatus = '';
  String _diagStatus = '';

  // The banner is silenced only for the exact asset the user
  // dismissed (persisted per fingerprint); Settings still offers
  // Update now for it, and a patched/re-uploaded asset re-offers.
  bool get _updateBannerDismissed =>
      updateFingerprint.isNotEmpty &&
      updateFingerprint == _updateState.dismissedFingerprint;

  bool get _updateBannerVisible =>
      updateTag != null &&
      (!_updateBannerDismissed ||
          updateDownloading ||
          updateStage != null ||
          updateManualPath != null);

  @override
  void initState() {
    super.initState();
    _tabs = TabController(length: 3, vsync: this);
    coreVersion = RustBridge.tryVersion();
    loadSettings().then((s) async {
      await _initDiagnostics(s);
      diag.log('startup v$appVersion on ${Platform.operatingSystem} '
          '${Platform.operatingSystemVersion}, '
          'rust core ${coreVersion ?? 'not loaded'}');
      diag.flush();
      if (!mounted) return;
      setState(() {
        settings = s;
        _settingsLoaded = true;
      });
      // On-opening update check (every app checks upon opening, no
      // throttle), after the persisted update state loads so the
      // patch baseline and per-asset dismiss are known before
      // deciding.
      _updateState = await loadUpdateState();
      _checkUpdates();
      // Ollama status on opening too, so Convert/Settings show
      // ready / not-ready without a manual check first.
      _checkOllama();
    });
  }

  @override
  void dispose() {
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

  void _appendLog(String line) {
    if (!mounted) return;
    setState(() => statusLog.add(line));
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
      _outputController.text = p.join(
        p.dirname(path),
        '${p.basenameWithoutExtension(path)}-PaperTrail.pdf',
      );
    });
    _appendLog('Input: ${p.basename(path)}');
  }

  Future<void> _pickPdf() async {
    final result = await FilePicker.platform.pickFiles(
      type: FileType.custom,
      allowedExtensions: ['pdf'],
    );
    final path = result?.files.single.path;
    if (path != null) _setInput(path);
  }

  Future<void> _pickOutput() async {
    final current = _outputController.text.trim();
    final path = await FilePicker.platform.saveFile(
      dialogTitle: 'Save rebuilt PDF as',
      fileName: current.isEmpty ? 'output-PaperTrail.pdf' : p.basename(current),
      type: FileType.custom,
      allowedExtensions: ['pdf'],
    );
    if (path != null) {
      setState(() => _outputController.text = path);
    }
  }

  Future<void> _convert() async {
    final input = inputPath;
    final output = _outputController.text.trim();
    if (input == null || converting) return;
    if (output.isEmpty) {
      _appendLog('Choose an output path first.');
      return;
    }
    if (p.equals(input, output)) {
      _appendLog('Output must differ from the input file.');
      return;
    }
    setState(() => converting = true);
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
        '${p.basename(output)}, model ${settings.model}');
    diag.flush();
    try {
      final result = await RustBridge.convert(
        input: input,
        output: output,
        ollamaUrl: settings.ollamaUrl,
        model: settings.model,
      );
      final coreLog = result['log'];
      if (coreLog is List) {
        for (final line in coreLog) {
          _appendLog(line.toString());
        }
      }
      if (result['ok'] == true) {
        final pages = result['pages'];
        _appendLog('Done: ${p.basename(output)}'
            '${pages is num ? ' ($pages page(s))' : ''}');
        diag.log('convert ok: ${p.basename(output)}'
            '${pages is num ? ', $pages page(s)' : ''}');
      } else {
        final error = (result['error'] as String?) ?? 'unknown error';
        _appendLog('Conversion failed: $error');
        diag.log('convert failed: ${p.basename(input)} ($error)');
      }
    } catch (e) {
      _appendLog('Conversion failed: $e');
      diag.log('convert failed: ${p.basename(input)} ($e)');
    }
    diag.flush();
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
    try {
      final r = await Process.run(
          Platform.isWindows ? 'where' : 'which', ['ollama']);
      if (r.exitCode == 0) {
        final first = (r.stdout as String).trim().split('\n').first.trim();
        if (first.isNotEmpty) return first;
      }
    } catch (_) {}
    return null;
  }

  Future<void> _checkOllama() async {
    if (mounted) {
      setState(() {
        ollamaBusy = true;
        ollamaStatus = 'Checking…';
      });
    }
    final models = await _fetchOllamaModels();
    final installed = await _detectOllamaInstalled();
    diag.log('ollama check: running=${models != null}, '
        'installed=${installed ?? 'not found'}, '
        'models=${models?.length ?? 0}, '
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
        await Process.start('open', ['-a', 'Ollama']);
      } else if (Platform.isWindows &&
          installed != null &&
          installed.toLowerCase().endsWith('ollama app.exe')) {
        await Process.start(installed, [],
            mode: ProcessStartMode.detached);
      } else {
        // `ollama serve` on PATH (or the detected binary directly).
        await Process.start(
          (installed != null && installed.endsWith('ollama.exe')) ||
                  (installed != null && p.basename(installed) == 'ollama')
              ? installed
              : 'ollama',
          ['serve'],
          mode: ProcessStartMode.detached,
        );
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
      final dest = File(p.join(Directory.systemTemp.path, 'OllamaSetup.exe'));
      await dest.writeAsBytes(chunks);
      _ollamaLog('Launching the Ollama installer — complete its '
          'steps, then come back here and press Check again.');
      await Process.start(dest.path, [], mode: ProcessStartMode.detached);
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
      final r = await Process.run(program, args);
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
        hasBrew = (await Process.run('which', ['brew'])).exitCode == 0;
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
  // same-version patched builds by asset fingerprint, dismiss per
  // asset, verify the download (exact name/size + SHA-256 when
  // GitHub reports a digest), then install automatically — silent
  // NSIS + relaunch on Windows, bundle swap + quarantine strip +
  // rollback on macOS — with manual reinstall as the fallback.
  // This check is the app's only network call besides local
  // Ollama; no files or document contents are uploaded.

  /// Fetch the latest release and this platform's exact asset.
  /// Throws a StateError with a user-readable message on failure.
  Future<({String tag, Map<String, dynamic> asset, String expected})>
      _fetchLatestRelease() async {
    final resp = await http.get(
      Uri.parse(
          'https://api.github.com/repos/shawnrodis/PaperTrail/releases/latest'),
      headers: {
        'User-Agent': 'PaperTrail',
        'Accept': 'application/vnd.github+json'
      },
    ).timeout(const Duration(seconds: 15));
    if (resp.statusCode != 200) {
      throw StateError('HTTP ${resp.statusCode}');
    }
    final body = jsonDecode(resp.body) as Map<String, dynamic>;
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
      throw StateError('update file $expected not found on the releases page');
    }
    return (tag: tag, asset: asset, expected: expected);
  }

  void _recordLatestAsset(
      String tag, Map<String, dynamic> asset, String expected) {
    updateTag = tag;
    updateAssetUrl = (asset['browser_download_url'] as String?) ?? '';
    updateAssetName = expected;
    updateAssetSize = (asset['size'] as int?) ?? 0;
    updateAssetDigest = (asset['digest'] as String?) ?? '';
    updateFingerprint = fingerprintFromAsset(asset);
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
  }

  Future<void> _checkUpdates() async {
    if (!mounted) return;
    setState(() {
      updateChecking = true;
      updateStatus = 'Checking…';
      _clearLatestAsset();
    });
    try {
      final latest = await _fetchLatestRelease();
      final tag = latest.tag;
      final fingerprint = fingerprintFromAsset(latest.asset);
      // First check with patch detection on this version: the
      // current release asset is the baseline, so only a later
      // same-version re-upload counts as a patched build.
      if (updateVersionSame(tag, appVersion) &&
          (_updateState.installedFingerprint.isEmpty ||
              !_updateState.installedFingerprint.startsWith(
                  '${expectedUpdateAssetName(appVersion, Platform.isMacOS)}|'))) {
        _updateState.installedFingerprint = fingerprint;
        await saveUpdateState(_updateState);
      }
      final newer = updateVersionNewer(tag, appVersion);
      final patched = patchAvailable(
        latestVersion: tag,
        currentVersion: appVersion,
        installedFingerprint: _updateState.installedFingerprint,
        dismissedFingerprint: _updateState.dismissedFingerprint,
        latestFingerprint: fingerprint,
      );
      // A dismissed patch still records the asset so Settings can
      // offer Update now; only the banner stays quiet.
      final dismissedPatch = updateVersionSame(tag, appVersion) &&
          _updateState.installedFingerprint.isNotEmpty &&
          fingerprint != _updateState.installedFingerprint &&
          fingerprint == _updateState.dismissedFingerprint;
      diag.log('update check: latest v$tag, running v$appVersion, '
          '${newer ? 'newer version available' : patched ? 'patched build available' : dismissedPatch ? 'patched build available (dismissed)' : 'up to date'}');
      diag.flush();
      if (!mounted) return;
      setState(() {
        if (newer || patched || dismissedPatch) {
          _recordLatestAsset(tag, latest.asset, latest.expected);
          updateIsPatch = patched || dismissedPatch;
          updateStatus = updateIsPatch
              ? 'Patched build available — v$tag was rebuilt since you installed it.'
              : 'Update available: v$tag (you have v$appVersion).';
        } else {
          updateStatus = 'Up to date (v$appVersion).';
        }
      });
    } catch (e) {
      final msg = e is StateError ? e.message : '$e';
      diag.log('update check failed: $msg');
      diag.flush();
      if (mounted) {
        setState(() => updateStatus = 'Could not check for updates ($msg).');
      }
    }
    if (mounted) setState(() => updateChecking = false);
  }

  Future<void> _dismissUpdate() async {
    if (updateFingerprint.isEmpty) return;
    diag.log('update dismissed: v$updateTag build $updateFingerprint');
    diag.flush();
    _updateState.dismissedFingerprint = updateFingerprint;
    await saveUpdateState(_updateState);
    if (!mounted) return;
    setState(() => updateStatus =
        'Dismissed — this exact build will not be offered again. '
        'Update now in Settings still works, and a newer or patched build will be offered.');
  }

  // Reinstall / patch: download the latest release and install it
  // over this copy, even when it is the same version — the repair
  // path for a broken install, and the manual fallback when an
  // automatic update fails. A newer release simply updates; an
  // older one is refused so a reinstall can never downgrade.
  Future<void> _reinstallPatch() async {
    setState(() {
      updateChecking = true;
      updateStatus = 'Preparing reinstall…';
      _clearLatestAsset();
    });
    try {
      final latest = await _fetchLatestRelease();
      final tag = latest.tag;
      if (updateVersionNewer(appVersion, tag)) {
        diag.log('reinstall skipped: latest v$tag is older than '
            'running v$appVersion');
        diag.flush();
        if (mounted) {
          setState(() => updateStatus =
              'Latest release is v$tag, older than your v$appVersion — reinstall skipped so it cannot downgrade you.');
        }
      } else {
        if (!mounted) return;
        setState(() {
          _recordLatestAsset(tag, latest.asset, latest.expected);
          updateIsPatch = updateVersionSame(tag, appVersion);
          updateStatus = updateVersionNewer(tag, appVersion)
              ? 'Installing v$tag (you have v$appVersion) — downloading…'
              : 'Reinstalling v$tag over this copy — downloading…';
        });
        setState(() => updateChecking = false);
        await _downloadAndInstallUpdate();
        return;
      }
    } catch (e) {
      final msg = e is StateError ? e.message : '$e';
      diag.log('reinstall prepare failed: $msg');
      diag.flush();
      if (mounted) {
        setState(() => updateStatus = 'Could not prepare reinstall ($msg).');
      }
    }
    if (mounted) setState(() => updateChecking = false);
  }

  Future<void> _downloadAndInstallUpdate() async {
    if (updateAssetUrl.isEmpty || updateAssetName.isEmpty) return;
    setState(() {
      updateDownloading = true;
      updateProgress = 0;
      updateStage = null;
      updateManualPath = null;
    });
    try {
      final req = await http.Client()
          .send(http.Request('GET', Uri.parse(updateAssetUrl)));
      if (req.statusCode != 200) throw StateError('HTTP ${req.statusCode}');
      final total = req.contentLength ?? updateAssetSize;
      final chunks = <int>[];
      var got = 0;
      await for (final chunk in req.stream) {
        chunks.addAll(chunk);
        got += chunk.length;
        if (total > 0 && mounted) {
          setState(() => updateProgress = got / total);
        }
      }
      // Verify before anything runs: exact size, Windows MZ header,
      // and SHA-256 against the digest GitHub reported (when it
      // reported one). A redirect/error page or truncated file
      // must never be installed, and must never exit the app.
      if (chunks.isEmpty) throw StateError('download was empty');
      if (updateAssetSize <= 0) {
        throw StateError('release reported no size — download it manually');
      }
      if (got != updateAssetSize) {
        throw StateError(
            'downloaded size $got does not match release size $updateAssetSize');
      }
      if (total > 0 && got != total) {
        throw StateError('download truncated ($got of $total bytes)');
      }
      if (!Platform.isMacOS &&
          !(chunks.length >= 2 && chunks[0] == 0x4D && chunks[1] == 0x5A)) {
        throw StateError('downloaded installer failed verification');
      }
      final actualSha = crypto.sha256.convert(chunks).toString();
      if (!sha256Matches(updateAssetDigest, actualSha)) {
        throw StateError('downloaded file failed SHA-256 verification');
      }
      final dest = File(p.join(Directory.systemTemp.path, updateAssetName));
      await dest.writeAsBytes(chunks);
      diag.log('update download verified: $updateAssetName '
          '($got bytes, SHA-256 ok), installing v$updateTag');
      diag.flush();
      // Record what is about to be installed; the installer helper
      // promotes this pending marker only on success (see the
      // update-state comment above loadUpdateState).
      try {
        final pending = await _pendingMarkerFile();
        final marker = await _installedMarkerFile();
        if (await marker.exists()) await marker.delete();
        await pending.writeAsString(updateFingerprint);
      } catch (_) {}
      if (Platform.isMacOS) {
        await _installMacUpdate(dest);
      } else {
        await _installWindowsUpdate(dest);
      }
    } catch (e) {
      final msg = e is StateError ? e.message : '$e';
      diag.log('update download/install failed: $msg');
      diag.flush();
      if (!mounted) return;
      setState(() {
        updateDownloading = false;
        updateStage = null;
        updateStatus =
            'Update failed ($msg) — check your connection and try Update now again, or use Reinstall / patch.';
      });
    }
  }

  /// Windows: silent NSIS install into the current install folder
  /// + relaunch, via a .bat that waits for this process to exit
  /// (the installer cannot replace the running exe). Falls back to
  /// launching the installer GUI when a path cannot be embedded
  /// safely in a batch file, or the .bat cannot be spawned — the
  /// manual path, never a silent dead end.
  Future<void> _installWindowsUpdate(File installer) async {
    final exePath = Platform.resolvedExecutable;
    final installDir = p.dirname(exePath);
    final pending = await _pendingMarkerFile();
    final marker = await _installedMarkerFile();
    final paths = [
      installer.path,
      installDir,
      exePath,
      pending.path,
      marker.path
    ];
    if (paths.every(windowsPathSafeForBat)) {
      try {
        final bat =
            File(p.join(Directory.systemTemp.path, 'PaperTrail-update.bat'));
        await bat.writeAsString(windowsUpdateBatScript(
          pid: pid,
          installerPath: installer.path,
          installDir: installDir,
          exePath: exePath,
          pendingMarker: pending.path,
          installedMarker: marker.path,
        ));
        if (!mounted) return;
        setState(() {
          updateDownloading = false;
          updateStage =
              'Installing — PaperTrail will quit, update silently, and relaunch…';
          updateStatus = updateStage!;
        });
        diag.log('update install: silent Windows installer handed '
            'off, quitting to install and relaunch');
        diag.flush();
        await Process.start('cmd', ['/C', bat.path],
            mode: ProcessStartMode.detached);
        exit(0);
      } catch (_) {
        // Fall through to the manual installer below.
      }
    }
    if (!mounted) return;
    setState(() {
      updateDownloading = false;
      updateStage = null;
      updateManualPath = installer.path;
      updateStatus =
          'Downloaded $updateAssetName — launching the installer manually; complete its steps to update.';
    });
    diag.log('update install: falling back to manual installer');
    diag.flush();
    try {
      await Process.start(installer.path, [],
          mode: ProcessStartMode.detached);
      exit(0);
    } catch (_) {
      if (mounted) {
        setState(() => updateStatus =
            'Downloaded $updateAssetName to ${installer.path} — run it manually to update, or use Reinstall / patch.');
      }
    }
  }

  Future<void> _runChecked(String program, List<String> args) async {
    final result = await Process.run(program, args);
    if (result.exitCode != 0) {
      final err = (result.stderr as String).trim();
      throw StateError(
          '$program failed${err.isEmpty ? '' : ': $err'}');
    }
  }

  Future<String> _plistValue(File plist, String key) async {
    try {
      final result = await Process.run(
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
          await Process.run('hdiutil', ['detach', mount.path]);
        } catch (_) {}
      }
      // Downloaded in-app, so normally no quarantine flag; strip
      // defensively (the helper strips again after the swap).
      try {
        await Process.run(
            'xattr', ['-dr', 'com.apple.quarantine', stagedApp.path]);
      } catch (_) {}
      final backup =
          p.join(p.dirname(bundle), '.PaperTrail.app.update-backup');
      final helper = File(p.join(staging.path, 'papertrail-update-helper.sh'));
      await helper.writeAsString(macUpdateHelperScript);
      try {
        await Process.run('chmod', ['755', helper.path]);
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
          'quitting to install and relaunch');
      diag.flush();
      await Process.start(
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
      // Manual fallback: keep the downloaded .dmg, drop the
      // pending marker so the update is offered again if the
      // manual install does not happen, and keep running.
      try {
        final pending = await _pendingMarkerFile();
        if (await pending.exists()) await pending.delete();
      } catch (_) {}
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
        await Process.start(cmd[0], cmd.sublist(1));
        if (mounted) {
          setState(() => updateStatus =
              'Disk image opened — drag PaperTrail into Applications to update, then relaunch it.');
        }
      } else {
        await Process.start(path, [], mode: ProcessStartMode.detached);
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
        await Process.start('cmd', ['/c', 'start', '', url]);
      } else if (Platform.isMacOS) {
        await Process.start('open', [url]);
      } else {
        await Process.start('xdg-open', [url]);
      }
    } catch (_) {}
  }

  Future<void> _openReleasesPage() =>
      _openUrl('https://github.com/shawnrodis/PaperTrail/releases/latest');

  // ------------------------------------------------------- diagnostics UI

  Future<void> _copyDiagnosticsLog() async {
    try {
      final text = diag.readAll();
      if (text.isEmpty) {
        setState(() => _diagStatus = 'Log is empty — nothing to copy yet.');
        return;
      }
      await Clipboard.setData(ClipboardData(text: text));
      if (!mounted) return;
      setState(() => _diagStatus =
          'Log copied (${text.length} characters). Paste it wherever it was asked for.');
    } catch (e) {
      if (mounted) {
        setState(() => _diagStatus = 'Could not copy log: $e');
      }
    }
  }

  Future<void> _openDiagnosticsLog() async {
    try {
      diag.flush();
      final file = File(diag.path);
      if (!await file.exists()) {
        await file.parent.create(recursive: true);
        await file.writeAsString('');
      }
      if (Platform.isWindows) {
        await Process.start('cmd', ['/c', 'start', '', diag.path]);
      } else if (Platform.isMacOS) {
        await Process.start('open', [diag.path]);
      } else {
        await Process.start('xdg-open', [diag.path]);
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

  Directory _screenshotDir() {
    if (Platform.isWindows) {
      // Resolve the real Downloads known folder: it is often
      // redirected (OneDrive, another drive), so USERPROFILE\Downloads
      // can be the wrong place entirely. The shell records the
      // actual path under User Shell Folders by its folder GUID.
      try {
        final r = Process.runSync('reg', [
          'query',
          r'HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders',
          '/v',
          '{374DE290-123F-4565-9164-39C4925E467B}',
        ]);
        if (r.exitCode == 0) {
          final m = RegExp(r'REG_(?:EXPAND_)?SZ\s+(.+)$', multiLine: true)
              .firstMatch(r.stdout.toString());
          var path = m?.group(1)?.trim() ?? '';
          // Expand %VAR% references (REG_EXPAND_SZ values).
          path = path.replaceAllMapped(RegExp(r'%([^%]+)%'), (mm) {
            return Platform.environment[mm.group(1)] ?? mm.group(0)!;
          });
          if (path.isNotEmpty) return Directory(path);
        }
      } catch (_) {
        // Fall through to the profile default below.
      }
    }
    final home =
        Platform.environment[Platform.isWindows ? 'USERPROFILE' : 'HOME'];
    if (home != null && home.isNotEmpty) {
      return Directory(p.join(home, 'Downloads'));
    }
    return Directory(
        p.join(Directory.systemTemp.path, 'PaperTrail-screenshots'));
  }

  Future<void> _openScreenshotFolder() async {
    final dir = _screenshotDir();
    try {
      await dir.create(recursive: true);
      await Process.start(
          Platform.isWindows ? 'explorer.exe' : 'open', [dir.path]);
    } catch (e) {
      if (mounted) {
        setState(() => _shotStatus = 'Could not open folder: $e');
      }
    }
  }

  Future<void> _captureAllTabs() async {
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
        final image = await boundary.toImage(pixelRatio: 2.0);
        final data = await image.toByteData(format: ui.ImageByteFormat.png);
        if (data == null) continue;
        await File(p.join(dir.path, names[i]))
            .writeAsBytes(data.buffer.asUint8List());
        saved++;
      }
      diag.log('capture all: saved $saved tab screenshot(s) to ${dir.path}');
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
      appBar: AppBar(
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
      body: Column(children: [
        // The opening update check reports here, above every tab —
        // otherwise nobody sees it (every app checks for updates
        // upon opening).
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
                    if (!updateDownloading && updateStage == null) ...[
                      ElevatedButton(
                          onPressed: _downloadAndInstallUpdate,
                          child: const Text('Update now')),
                      const SizedBox(width: 8),
                      TextButton(
                          onPressed: _dismissUpdate,
                          child: const Text('Dismiss')),
                    ],
                  ]),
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

  Widget _buildConvertTab() {
    return _tabPage(0, [
      _ollamaStatusStrip(),
      const SizedBox(height: 10),
      DropTarget(
        onDragDone: (detail) {
          final paths = detail.files.map((f) => f.path).toList();
          if (paths.isNotEmpty) _setInput(paths.first);
          if (paths.length > 1) {
            _appendLog('One PDF at a time for now — using the first, '
                'ignored ${paths.length - 1} other file(s).');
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
          child: const Text('Save as…'),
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
        const SizedBox(width: 12),
        Expanded(
          child: Text(
            'Model ${settings.model} at ${settings.ollamaUrl} '
            '(change in Settings). Nothing leaves this machine.',
            style: const TextStyle(color: navyMuted),
          ),
        ),
      ]),
      if (converting) ...[
        const SizedBox(height: 10),
        const LinearProgressIndicator(),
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

  Widget _buildSettingsTab() {
    return _tabPage(1, [
      _ollamaSetupCard(),
      _sectionCard('Check for updates', Icons.sync, [
        Text(updateStatus),
        Row(children: [
          Expanded(
            child: ElevatedButton(
              onPressed: (updateChecking || updateDownloading)
                  ? null
                  : _checkUpdates,
              child: const Text('Check for updates'),
            ),
          ),
          const SizedBox(width: 8),
          Expanded(
            child: ElevatedButton(
              onPressed: (updateChecking || updateDownloading)
                  ? null
                  : _reinstallPatch,
              child: const Text('Reinstall / patch'),
            ),
          ),
        ]),
        Text(
            "You're running v$appVersion. The app checks GitHub for "
            'updates each time it opens — that check is its only '
            'network call besides local Ollama; no files or document '
            'contents are uploaded. '
            '${Platform.isMacOS ? 'Update now downloads the disk image in-app (verified by name, size and SHA-256), swaps the app bundle in place, and relaunches. If anything fails, the old version is restored and the downloaded disk image is offered for manual install.' : 'Update now downloads the installer in-app (verified by name, size and SHA-256), installs silently over this copy, and relaunches.'}'),
        const Text(
            'Reinstall / patch downloads the latest release and '
            'installs it over this copy — use it to repair a broken '
            'install, or as the manual fallback if an automatic '
            'update fails.'),
        if (updateTag != null)
          Row(children: [
            Expanded(
              child: ElevatedButton(
                onPressed: (updateDownloading || updateStage != null)
                    ? null
                    : _downloadAndInstallUpdate,
                child: const Text('Update now'),
              ),
            ),
            const SizedBox(width: 8),
            Expanded(
              child: TextButton(
                onPressed: (updateDownloading || updateStage != null)
                    ? null
                    : _dismissUpdate,
                child: const Text('Dismiss this build'),
              ),
            ),
          ]),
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
      _sectionCard('Diagnostics', Icons.description_outlined, [
        SwitchListTile(
          title: const Text('Enable diagnostics logging'),
          subtitle: const Text(
              'Keeps a small rotating log (startup, updates, '
              'conversions, Ollama setup — file names only, never '
              'file contents) so problems can be diagnosed after '
              'the fact.'),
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
        ]),
        if (_diagStatus.isNotEmpty) Text(_diagStatus),
      ]),
      _sectionCard('Screenshots', Icons.photo_camera_outlined, [
        const Text(
            'Capture all saves the full scrolling content of each '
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
            'Rebuilds scanned manuals into native-looking PDFs: '
            'real selectable text, clean vector rules and boxes, '
            'and cleaned line-art crops for diagrams — instead of '
            'a blurry page scan with a hidden OCR layer.'),
        const Text('How it works:\n'
            '1. Render each scanned page at 300 dpi.\n'
            '2. Clean up: grayscale, deskew, threshold, despeckle; '
            'extract diagrams as clean black-on-white line art.\n'
            '3. Read the text: embedded text layer first, then the '
            'local Ollama vision model, then Tesseract.\n'
            '4. Rebuild with native fonts, vector boxes/rules, and '
            'the cleaned crops.\n'
            '5. Verify the output page by page.'),
        const Text(
            'Everything runs on this machine. The only network '
            'calls are to your local Ollama and the GitHub update '
            'check on opening; no files or document contents are '
            'uploaded.'),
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
