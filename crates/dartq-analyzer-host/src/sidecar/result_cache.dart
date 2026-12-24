
// dartq: the per-library plugin result cache, appended to upstream's
// plugin_server.dart by dartq-analyzer-host (sidecar/build.rs) together
// with three hooks: the rules run under [_dartqInputs] with their element
// requirements recorded, and `_analyzeLibrary` asks
// [_DartqResultCache._dartqAnalysisErrors] instead of
// `_computeAnalysisErrors`.
//
// A library's errors are served from the byte store when its key — the
// library's and its parts' content, the options and plugin
// configurations, the package, the SDK and the input generation —
// matches and two requirement manifests hold against the element model
// as it is now: the driver's own for the resolution, and the one recorded
// while the rules ran. That is the analyzer's fine-grained check for
// reusing its own diagnostics (`AnalysisDriver._getErrors`), with lints
// recorded the way `LibraryAnalyzer` records them.
//
// The files and directories plugin code touches through dart:io are
// inputs of the whole process, not of one library: plugins keep what they
// read in statics. [_DartqInputs] fingerprints each one when first seen
// and keeps them beside the byte store (`plugin-inputs.json`); any change
// starts a new generation, which no earlier entry's key matches. dartq
// re-fingerprints the same files to restart a host whose inputs moved.

/// The entry format; part of every key.
const _dartqCacheVersion = 1;

/// The process's external inputs, recorded while plugins register, start
/// and run their rules.
final _dartqInputs = _DartqInputs();

/// Whether this process reads and writes the cache: dartq asked for it
/// (`DARTQ_PLUGIN_RESULT_CACHE=1` — its scan of the plugin sources found
/// no input it cannot observe) beside a file byte store. `null` until
/// the first library.
bool? _dartqCaching;

/// The rules' requirements per library path, from [_dartqRulesEnd] to
/// [_DartqResultCache._dartqAnalysisErrors].
final _dartqRules = <String, dartq_fine.RequirementsManifest>{};

bool get _dartqCacheOn => _dartqCaching == true && !_dartqInputs.stale;

/// Starts recording the element requirements of the rules about to run
/// over [library]; its own elements are no requirement (its content is in
/// the key).
dartq_fine.RequirementsManifest? _dartqRulesBegin(
  ResolvedLibraryResult library,
) {
  if (!_dartqCacheOn) return null;
  var requirements = dartq_fine.RequirementsManifest()
    ..addExcludedLibraries([library.element.uri]);
  dartq_fine.globalResultRequirements = requirements;
  return requirements;
}

/// Stops the recording [_dartqRulesBegin] started and records the inputs
/// the rules touched before any entry that may depend on them is written.
void _dartqRulesEnd(
  String libraryPath,
  ResolvedLibraryResult library,
  dartq_fine.RequirementsManifest? requirements,
) {
  _dartqInputs.persist();
  if (requirements == null) return;
  dartq_fine.globalResultRequirements = null;
  requirements
    ..stopRecording()
    ..removeReqForLibs({library.element.uri});
  _dartqRules[libraryPath] = requirements;
}

/// The units each library's last analysis sent errors for.
final _dartqUnits = <String, Set<String>>{};

extension _DartqResultCache on PluginServer {
  /// The fix and assist state of [path] when its library's errors were
  /// served from the cache, which keeps no diagnostics: upstream's own
  /// `_computeAnalysisErrors` over the library records it, as the
  /// library's analysis would have. `null` where upstream has none either.
  Future<_PluginState?> _dartqRecentState(String path) async {
    var collection = _contextCollection;
    if (collection == null) return null;
    AnalysisContext analysisContext;
    try {
      analysisContext = collection.contextFor(path);
    } on StateError {
      return null;
    }
    if (!analysisContext.contextRoot.isAnalyzed(path)) return null;
    var library = await analysisContext.currentSession
        .getResolvedLibraryContaining(path);
    if (library is! ResolvedLibraryResult) return null;
    var libraryPath = library.element.firstFragment.source.fullName;
    var analysisOptions = analysisContext.getAnalysisOptionsForFile(
      _resourceProvider.getFile(libraryPath),
    );
    await _computeAnalysisErrors(
      analysisContext,
      libraryPath,
      analysisOptions: analysisOptions as AnalysisOptionsImpl,
    );
    return _recentState[path];
  }

  /// The library's errors, plus an empty list for each part its last
  /// analysis covered that no library includes anymore. Upstream sends
  /// nothing for such a part, which leaves the old list standing where a
  /// fresh process would have none.
  Future<Map<String, List<protocol.AnalysisError>>> _dartqAnalysisErrors(
    AnalysisContext analysisContext,
    String libraryPath, {
    required AnalysisOptionsImpl analysisOptions,
  }) async {
    var errors = await _dartqLibraryErrors(
      analysisContext,
      libraryPath,
      analysisOptions: analysisOptions,
    );
    var units = errors.keys.toSet();
    var dropped = _dartqUnits[libraryPath]?.difference(units) ?? const {};
    if (units.isEmpty) {
      _dartqUnits.remove(libraryPath);
    } else {
      _dartqUnits[libraryPath] = units;
    }
    var fsState =
        (analysisContext as dartq_context.DriverBasedAnalysisContext)
            .driver
            .fsState;
    var orphans = [
      for (var path in dropped)
        if (fsState.getFileForPath(path).kind
            case dartq_files.PartFileKind(library: null))
          path,
    ];
    if (orphans.isEmpty) return errors;
    return {
      ...errors,
      for (var path in orphans) path: <protocol.AnalysisError>[],
    };
  }

  Future<Map<String, List<protocol.AnalysisError>>> _dartqLibraryErrors(
    AnalysisContext analysisContext,
    String libraryPath, {
    required AnalysisOptionsImpl analysisOptions,
  }) async {
    Future<Map<String, List<protocol.AnalysisError>>> compute() =>
        _computeAnalysisErrors(
          analysisContext,
          libraryPath,
          analysisOptions: analysisOptions,
        );
    var driver =
        (analysisContext as dartq_context.DriverBasedAnalysisContext).driver;
    var kind = driver.fsState.getFileForPath(libraryPath).kind;
    // A part no library includes has no diagnostics, and upstream sends
    // nothing for it: an edit that orphans the part itself would leave its
    // old list standing.
    if (kind is dartq_files.PartFileKind && kind.library == null) {
      return {libraryPath: <protocol.AnalysisError>[]};
    }
    _dartqStart();
    if (!_dartqCacheOn) return compute();
    if (kind is! dartq_files.LibraryFileKind) return compute();
    var key = _dartqKey(analysisContext, kind, analysisOptions);
    if (_dartqRead(driver, kind, key) case var errors?) {
      // The fixes of a served library would need its diagnostics.
      errors.keys.forEach(_recentState.remove);
      _dartqReport(served: true);
      return errors;
    }
    var errors = await compute();
    _dartqReport(served: false);
    var requirements = _dartqRules.remove(libraryPath);
    var now = driver.fsState.getFileForPath(libraryPath).kind;
    if (requirements != null &&
        _dartqCacheOn &&
        now is dartq_files.LibraryFileKind &&
        _dartqKey(analysisContext, now, analysisOptions) == key) {
      _dartqWrite(now, key, requirements, errors);
    }
    return errors;
  }

  /// Tells dartq whether a library was served or analyzed (its `--stats`
  /// counts).
  void _dartqReport({required bool served}) {
    _channel.sendNotification(Notification('dartq.result', {'served': served}));
  }

  /// Opens the inputs beside the byte store and decides [_dartqCaching],
  /// once.
  void _dartqStart() {
    if (_dartqCaching != null) return;
    var environment = dartq_io.Platform.environment;
    var store = environment['DARTQ_PLUGIN_BYTE_STORE'];
    if (store != null) _dartqInputs.open(store);
    _dartqCaching =
        store != null && environment['DARTQ_PLUGIN_RESULT_CACHE'] == '1';
  }

  /// Everything the library's errors depend on besides other libraries'
  /// elements and the process's inputs.
  String _dartqKey(
    AnalysisContext analysisContext,
    dartq_files.LibraryFileKind kind,
    AnalysisOptionsImpl analysisOptions,
  ) {
    var signature = dartq_signature.ApiSignature()
      ..addInt(_dartqCacheVersion)
      ..addString(_dartqInputs.generation)
      ..addString(_sdkPath ?? '')
      ..addUint32List(analysisOptions.signature);
    // In configuration order: the first plugin claiming a code wins it.
    for (var configuration in analysisOptions.pluginConfigurations) {
      signature
        ..addString(configuration.name)
        ..addBool(configuration.isEnabled)
        ..addInt(configuration.diagnosticConfigs.length);
      for (var MapEntry(key: name, value: config)
          in configuration.diagnosticConfigs.entries) {
        signature
          ..addString(name)
          ..addString(config.severity.name);
      }
    }
    var contextRoot = analysisContext.contextRoot;
    var package = contextRoot.workspace.findPackageFor(kind.file.path);
    signature
      ..addString(package?.root.path ?? '')
      ..addString(
        package is dartq_pub.PubPackage ? package.pubspecContent ?? '' : '',
      );
    var files = [...kind.files]..sort((a, b) => a.path.compareTo(b.path));
    for (var file in files) {
      signature
        ..addString(file.path)
        ..addString(file.uriStr)
        ..addString(file.contentHash)
        ..addFeatureSet(file.featureSet)
        ..addLanguageVersion(file.packageLanguageVersion)
        ..addBool(contextRoot.isAnalyzed(file.path));
    }
    return '${signature.toHex()}.dartq-plugin';
  }

  /// The entry under [key] when both its manifests hold; `null` is a miss,
  /// an entry that does not decode included. The libraries the check
  /// reads are loaded as `AnalysisDriver._getErrors` loads them.
  Map<String, List<protocol.AnalysisError>>? _dartqRead(
    dartq_driver.AnalysisDriver driver,
    dartq_files.LibraryFileKind kind,
    String key,
  ) {
    var bytes = _byteStore.get(key);
    if (bytes == null) return null;
    try {
      var entry =
          dartq_convert.jsonDecode(dartq_convert.utf8.decode(bytes))
              as Map<String, Object?>;
      var libraryContext = driver.libraryContext;
      var performance = dartq_performance.OperationPerformanceImpl('<root>');
      libraryContext.load(targetLibrary: kind, performance: performance);
      for (var import in kind.docLibraryImports) {
        if (import is dartq_files.LibraryImportWithFile) {
          if (import.importedLibrary case var library?) {
            libraryContext.load(
              targetLibrary: library,
              performance: performance,
            );
          }
        }
      }
      for (var leg in ['resolution', 'rules']) {
        var requirements = dartq_fine.RequirementsManifest.fromBytes(
          dartq_convert.base64Decode(entry[leg] as String),
        );
        var failure = requirements.isSatisfied(
          elementFactory: libraryContext.elementFactory,
          performance: performance,
        );
        if (failure != null) return null;
      }
      var decoder = ResponseDecoder(null);
      return {
        for (var MapEntry(key: path, value: errors)
            in (entry['errors'] as Map<String, Object?>).entries)
          path: [
            for (var error in errors as List<Object?>)
              protocol.AnalysisError.fromJson(decoder, 'errors', error),
          ],
      };
    } on Object {
      // A torn or foreign entry, or a check that could not run: the
      // library is analyzed as upstream does — the driver loads afresh.
      driver.clearLibraryContext();
      return null;
    }
  }

  /// Stores the errors just computed with the driver's resolution
  /// requirements (the bundle `_analyzeFileImpl` wrote for this content)
  /// and the rules' own. A context message located in another library
  /// carries that file's line info, so such a library is not stored.
  void _dartqWrite(
    dartq_files.LibraryFileKind kind,
    String key,
    dartq_fine.RequirementsManifest rules,
    Map<String, List<protocol.AnalysisError>> errors,
  ) {
    var bundleKey = kind.diagnosticsBundleKey;
    var bundle = bundleKey == null ? null : _byteStore.get(bundleKey);
    if (bundle == null) return;
    for (var error in errors.values.expand((errors) => errors)) {
      for (var message in error.contextMessages ?? const []) {
        if (!errors.containsKey(message.location.file)) return;
      }
    }
    var resolution = dartq_diagnostics.LibraryDiagnosticsBundle.fromBytes(
      bundle,
    ).requirementsBytes;
    var entry = {
      'resolution': dartq_convert.base64Encode(resolution),
      'rules': dartq_convert.base64Encode(rules.toBytes()),
      'errors': {
        for (var MapEntry(key: path, value: errors) in errors.entries)
          path: [for (var error in errors) error.toJson()],
      },
    };
    _byteStore.putGet(
      key,
      dartq_convert.utf8.encode(dartq_convert.jsonEncode(entry)),
    );
  }
}

/// The paths plugin code reached through dart:io, each with the
/// fingerprint it had when this process first touched it — before the
/// read, so an edit racing it shows as a change.
final class _DartqInputs extends dartq_io.IOOverrides {
  static final _paths =
      dartq_physical.PhysicalResourceProvider.INSTANCE.pathContext;

  /// The inputs file's format (`sidecar::inputs::VERSION`). 2: a failed
  /// stat other than absence fingerprints as `e`, no longer `n`.
  static const _version = 2;

  final _seen = <String, String>{};

  /// Seen paths not yet in the inputs file.
  final _fresh = <String>{};

  /// `plugin-inputs.json` beside the byte store, once opened.
  String? _file;

  /// The byte store: the analyzer's own cache, never an input.
  String? _store;

  String generation = '';

  /// Whether this process's plugin state may predate an input change: an
  /// input moved under it, or another host moved the generation.
  bool stale = false;

  /// Whether this process's plugin code has read nothing through
  /// dart:io yet: no result it computed (or would) depends on an input.
  bool get none => _seen.isEmpty;

  /// Set while fingerprinting: the SDK's own `File` calls are no inputs.
  bool _busy = false;

  @override
  dartq_io.File createFile(String path) {
    _note(path);
    return super.createFile(path);
  }

  @override
  dartq_io.Directory createDirectory(String path) {
    _note(path);
    return super.createDirectory(path);
  }

  @override
  dartq_io.Link createLink(String path) {
    _note(path);
    return super.createLink(path);
  }

  @override
  Future<dartq_io.FileStat> stat(String path) {
    _note(path);
    return super.stat(path);
  }

  @override
  dartq_io.FileStat statSync(String path) {
    _note(path);
    return super.statSync(path);
  }

  @override
  Future<dartq_io.FileSystemEntityType> fseGetType(
    String path,
    bool followLinks,
  ) {
    _note(path);
    return super.fseGetType(path, followLinks);
  }

  @override
  dartq_io.FileSystemEntityType fseGetTypeSync(String path, bool followLinks) {
    _note(path);
    return super.fseGetTypeSync(path, followLinks);
  }

  @override
  Future<bool> fseIdentical(String path1, String path2) {
    _note(path1);
    _note(path2);
    return super.fseIdentical(path1, path2);
  }

  @override
  bool fseIdenticalSync(String path1, String path2) {
    _note(path1);
    _note(path2);
    return super.fseIdenticalSync(path1, path2);
  }

  void _note(String path) {
    if (_busy) return;
    _busy = true;
    try {
      var absolute = _paths.normalize(_paths.absolute(path));
      var store = _store;
      if (store != null && _paths.isWithin(store, absolute)) return;
      if (_seen.containsKey(absolute)) return;
      _seen[absolute] = _fingerprint(absolute);
      _fresh.add(absolute);
    } finally {
      _busy = false;
    }
  }

  /// What a reader can observe at [path], as 16 hex digits of FNV-1a 64
  /// over a tag and a payload: `f` + the content, `d` + the wrapping sum
  /// of each entry's hash (its name, a zero byte, `f`/`d`/`l`), `n` for
  /// nothing there, `e` for a stat that failed otherwise (a folder on the
  /// way closed, a link loop, a file on the way: a reader's error differs
  /// from absence's), `u` for unreadable, `o` for anything else. dartq's
  /// `sidecar::inputs::fingerprint` is the same function.
  String _fingerprint(String path) {
    switch (super.fseGetTypeSync(path, true)) {
      case dartq_io.FileSystemEntityType.file:
        try {
          var content = super.createFile(path).readAsBytesSync();
          return _hex(_fnv(content, _fnv('f'.codeUnits)));
        } on dartq_io.FileSystemException {
          return _hex(_fnv('u'.codeUnits));
        }
      case dartq_io.FileSystemEntityType.directory:
        List<dartq_io.FileSystemEntity> entries;
        try {
          entries = super.createDirectory(path).listSync(followLinks: false);
        } on dartq_io.FileSystemException {
          return _hex(_fnv('u'.codeUnits));
        }
        var sum = 0;
        for (var entry in entries) {
          var kind = switch (entry) {
            dartq_io.Link() => 'l',
            dartq_io.Directory() => 'd',
            _ => 'f',
          };
          sum += _fnv([
            ...dartq_convert.utf8.encode(_paths.basename(entry.path)),
            0,
            ...kind.codeUnits,
          ]);
        }
        var sumBytes = [for (var i = 0; i < 8; i++) (sum >> (8 * i)) & 0xff];
        return _hex(_fnv(sumBytes, _fnv('d'.codeUnits)));
      case dartq_io.FileSystemEntityType.notFound:
        // The type reads any failed stat as absence; the path's
        // resolution names the failure (ENOENT is absence).
        try {
          super.createFile(path).resolveSymbolicLinksSync();
        } on dartq_io.FileSystemException catch (error) {
          var absent = error.osError?.errorCode == 2;
          return _hex(_fnv((absent ? 'n' : 'e').codeUnits));
        }
        // Appeared meanwhile: an input that moved.
        return _hex(_fnv('o'.codeUnits));
      default:
        return _hex(_fnv('o'.codeUnits));
    }
  }

  static int _fnv(List<int> bytes, [int hash = 0xcbf29ce484222325]) {
    for (var byte in bytes) {
      hash = (hash ^ byte) * 0x100000001b3;
    }
    return hash;
  }

  static String _hex(int value) => [
    for (var i = 7; i >= 0; i--)
      ((value >> (8 * i)) & 0xff).toRadixString(16).padLeft(2, '0'),
  ].join();

  /// Opens the inputs file beside the byte store [store]. The generation
  /// stands while every recorded input still reads as recorded; otherwise
  /// a new one starts. The file then holds each recorded input as it is
  /// now and this process's own, as it saw them — an input that moved
  /// since keeps the old fingerprint, so dartq restarts this host.
  void open(String store) {
    _store = store;
    _file = _paths.join(_paths.dirname(store), 'plugin-inputs.json');
    _locked(() {
      var recorded = _read();
      var inputs = <String, String>{};
      var holds = recorded != null;
      for (var MapEntry(key: path, value: fingerprint)
          in (recorded?.inputs ?? const <String, String>{}).entries) {
        var now = _fingerprint(path);
        inputs[path] = now;
        if (now != fingerprint) holds = false;
      }
      for (var MapEntry(key: path, value: fingerprint) in _seen.entries) {
        if ((inputs[path] ??= _fingerprint(path)) != fingerprint) {
          inputs[path] = fingerprint;
          stale = true;
        }
      }
      generation = holds ? recorded!.generation : _newGeneration();
      _write(generation, inputs);
      _fresh.clear();
    });
  }

  /// Adds the inputs seen since the last call to the file. One another
  /// host recorded differently moves the generation; a generation moved
  /// by another host leaves this one stale.
  void persist() {
    if (_fresh.isEmpty || _file == null) return;
    _locked(() {
      var recorded = _read();
      var inputs = {...?recorded?.inputs};
      var current = recorded?.generation ?? generation;
      for (var path in _fresh) {
        var mine = _seen[path]!;
        if (inputs.putIfAbsent(path, () => mine) != mine) {
          current = _newGeneration();
        }
      }
      if (current != generation) stale = true;
      _write(current, inputs);
      _fresh.clear();
    });
  }

  ({String generation, Map<String, String> inputs})? _read() {
    try {
      var json =
          dartq_convert.jsonDecode(dartq_io.File(_file!).readAsStringSync())
              as Map<String, Object?>;
      // Another format's fingerprints do not compare with these.
      if (json['version'] != _version) return null;
      return (
        generation: json['generation'] as String,
        inputs: Map<String, String>.from(json['inputs'] as Map),
      );
    } on Object {
      // Absent or torn: no generation to keep.
      return null;
    }
  }

  void _write(String generation, Map<String, String> inputs) {
    var temp = dartq_io.File('$_file.${dartq_io.pid}.tmp');
    temp.writeAsStringSync(
      dartq_convert.jsonEncode({
        'version': _version,
        'generation': generation,
        'inputs': inputs,
      }),
      flush: true,
    );
    temp.renameSync(_file!);
  }

  /// Runs [body] under the machine-wide lock of the inputs file.
  void _locked(void Function() body) {
    var lock = dartq_io.File(
      '$_file.lock',
    ).openSync(mode: dartq_io.FileMode.append);
    try {
      lock.lockSync(dartq_io.FileLock.blockingExclusive);
      body();
    } finally {
      lock.closeSync();
    }
  }

  static String _newGeneration() {
    var random = dartq_math.Random.secure();
    return [
      for (var i = 0; i < 4; i++)
        random.nextInt(1 << 16).toRadixString(16).padLeft(4, '0'),
    ].join();
  }
}
