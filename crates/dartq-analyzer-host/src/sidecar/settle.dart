
// dartq: the completion barrier and the persistent per-library result
// cache of a driver-based PluginServer (analysis_server_plugin 0.3.26 and
// 0.3.27), appended to upstream's plugin_server.dart by
// dartq-analyzer-host (sidecar/build.rs) together with its hooks: the
// scheduler's event listener answers [_DartqMarker]s and tracks
// `_handleResolvedUnit`, `_createContextCollection` and
// `_handleContentChanged` report to [_DartqSettle], the rules run under
// [_dartqInputs] with their element requirements recorded, each pushed
// result is recorded (and stored), and `_getResponse` answers
// `dartq.settle`. The result cache adds four optional hooks:
// `_handleErrorsResult` asks [_DartqSettle._dartqServe] before it
// resolves, `edit.getFixes` / `edit.getAssists` fall back to
// [_DartqSettle._dartqRecentState], and `_zoneOnErrorHandler` notes a
// fault. Without them the barrier works alone and nothing is served.
//
// # The barrier
//
// Upstream's requests only hand the driver its work (`addFile`,
// `changeFile`) and answer; the diagnostics follow from the scheduler's
// event stream, asynchronously. `dartq.settle` answers once
//
//  1. upstream is quiet ([_DartqSettle._dartqQuiet]): the scheduler is
//     idle, every event it added before going idle reached the listener,
//     every `_handleResolvedUnit` that started has finished, and nothing
//     reached the listener between two markers sent while idle, so no
//     work is scheduled that a request did not cause; and
//  2. every library of every context holds the plugin result a fresh
//     process would compute ([_DartqSettle._dartqRevalidate]): a library's
//     last pushed result stands when its files read as they did when the
//     rules ran and the element model it read is unchanged — no file's
//     API signature moved since, or the driver's resolution requirements
//     and the rules' own both hold, the analyzer's own check for reusing
//     its diagnostics (`AnalysisDriver._getLibraryDiagnosticsBundle`).
//     Any other library is served from the result cache or analyzed
//     again through upstream's own code (`_LibraryDiagnosticsContext`,
//     `_analyzeAndSendDiagnostics`), which pushes its `analysis.errors`
//     before the response.
//
// Both repeat until no change request arrived meanwhile. Step 2 is what
// upstream itself does not do: it re-runs the rules only on a library
// the driver re-emits, and the driver skips one whose own diagnostics
// are unchanged (`_lastProducedDiagnosticIds`), even when a dependency
// the rules read moved.
//
// # The result cache
//
// Every result upstream's code pushes is stored in the host's byte store
// (`DARTQ_PLUGIN_BYTE_STORE`, a file store in the host artifact's
// directory, shared by every process of the artifact; read and written
// past upstream's 256 MiB memory layer, which entries read once would
// only crowd) under a key of
// everything it was computed from but other libraries' elements, with
// the two requirement manifests that cover those
// ([_DartqSettle._dartqStore]). When the driver reports a library's
// errors (`_handleErrorsResult`, the event a fresh process gets for
// every analyzed file) and the stored entry under the library's current
// key validates, its result is pushed without resolving the library or
// running a rule ([_DartqSettle._dartqServe]); otherwise upstream's path
// runs unchanged. When the driver had to resolve the library itself
// (`_handleResolvedUnit`: its own bundle did not stand, or a priority
// file) the cache is asked before upstream resolves it again. This is the path the driver itself takes to reuse its
// own diagnostics without resolving (`AnalysisDriver._produceErrors` →
// `libraryContext.loadForResolution` → `_getLibraryDiagnosticsBundle`:
// the bundle under a key of the library's files and options, used when
// `bundle.requirements.isSatisfied(elementFactory: ...)`; analyzer
// 14.7.0 and 14.8.0, `lib/src/dart/analysis/driver.dart`). The check
// here runs right after the driver's own on the same element factory.
//
// A served result is the one upstream's code computes for the library
// as it is now, leg by leg:
//
//  * The files. The key folds, for every file of the library (the
//    defining unit and every part, `LibraryFileKind.files`): its path and
//    URI, whether it exists, its content hash (`FileState.contentHash`),
//    feature set and package language version, whether the context root
//    analyzes it, and the resolution of its import, export and doc-import
//    directives — the legs of the driver's own bundle key
//    (`_getLibraryDiagnosticsKey`, `addDirectivesSignature`). A stored
//    result's units read as those files did when the rules ran: an entry
//    is written only when each unit's content equals its file's
//    `FileState.content`.
//  * The options and plugin configuration. The key folds the analyzer's
//    own options signature (`AnalysisOptionsImpl.signature`: features,
//    strict modes, error processors, lints, every plugin configuration
//    with each diagnostic's severity, `disable` included) but where a
//    path plugin lives (the artifact fixes its code, below), the options
//    file's text, the plugin
//    configurations upstream applies to the library (the
//    `analysis.setConfigurations` ones first, `_getConfigurationsForFile`)
//    in their order, and whether the rules run over parsed or resolved
//    units (`_canUseParsedResult`). Ignore comments are file content.
//  * Other libraries. A resolved result stands only when the requirements
//    the driver recorded for the library's resolution (its
//    `LibraryDiagnosticsBundle` for this key, whose resolution the rules
//    ran over: `getResolvedLibrary` resolves through `_analyzeFileImpl`,
//    which writes that bundle) and the ones recorded while the rules ran
//    (`globalResultRequirements`, as `LibraryAnalyzer` records lints)
//    both hold, checked with `RequirementsManifest.isSatisfied` against
//    the element factory as the driver just loaded it. A requirement on
//    a library the factory does not hold fails (`LibraryMissing`); an
//    opaque API use fails always. Rules over parsed units read no
//    element.
//  * The plugin code, SDK and analyzer. Entries live in the byte store
//    of one host artifact, `<key>-<lock>`: the key hashes every plugin's
//    source (each local package's `lib/` and pubspec), the SDK's version
//    and revision and the host's own patch, the lock the resolved
//    analyzer and every other package version. The key folds the SDK
//    path too.
//  * External inputs. Plugin code that reads files through dart:io keeps
//    what it read in statics, so those files are inputs of the process
//    ([_DartqInputs]): each is fingerprinted beside the byte store, and
//    any change starts a new generation, which the key folds. A process
//    whose own reads predate a change it saw is stale and neither serves
//    nor stores. Inputs dartq cannot record (the environment, processes,
//    sockets, the clock, randomness) keep the cache off at build time.
//  * The package. The key folds the package root and its pubspec.
//  * Faults. A process whose rules threw (`_zoneOnErrorHandler`) stores
//    nothing from then on: an entry is only ever a complete result.
//
// Paths. A key spells the context root as a placeholder, so two
// worktrees of one repository share entries (the host key is place-free
// too: `build::key`). A stored result is portable — its paths respelled
// and served with the reader's root — only when its requirements name no
// `file:` library (a library outside any package, whose URI is its
// path), no part of it names the root otherwise (the root itself, or
// inside a longer name), and the writing process had read no external
// input yet ([_DartqInputs.none]): an input's path may derive from the
// root, which the generation cannot see. A portable result is served
// only to a process that has read none either — the same, input-free
// state. Any other entry is stored under the key with the absolute root
// folded in, so it serves that root only, where the generation covers
// its inputs.
//
// Another root's result cannot be checked by requirements: the element
// ids they compare are minted when a library cycle is linked, and linked
// bundles are keyed by path (`LibraryCycle.manifestSignature`), so each
// root links its own. It stands instead when the library's closure
// ([_dartqClosure]: the URI, content, language version and feature set
// of every file of every library it reaches, transitively, file URIs
// under the root spelled relative to it) is the one it was computed
// over — the same bytes everywhere resolution and the rules can read,
// the coarse form of the driver's own pre-fine-grained reuse key
// (`_getResolvedUnitSignature`: the library cycle's transitive API
// signature), only stricter. Each portable resolved result is stored a
// second time under its key and closure, so worktrees on different
// dependency states keep theirs side by side. What remains assumed, as
// for the daemon's library cache: a plugin computes the same result for
// a workspace moved elsewhere, path text aside.
//
// A served library is recorded like a computed one ([_DartqResult], with
// its files, units and both manifests), so the barrier's step 2 holds or
// re-analyzes it as it would a computed one; after a change the cache is
// asked again under the new key and requirements. Fixes and assists need
// upstream's per-file state (`_recentState`), which a served library has
// none of: the first request on one analyzes it with upstream's code
// first.
//
// Entries are versioned ([_dartqCacheVersion] in the key and the entry),
// written through the file store's temp-and-rename, checked by its
// checksum, carry their own key and an FNV-1a digest of their body: any
// decode or check failure is a miss. The store evicts itself at 1 GiB;
// the artifact (store included) counts toward the plugin-host cache's
// cap and collection.

/// The entry format; part of every key and entry.
const _dartqCacheVersion = 1;

/// The spelling of a context root's `<root>/` in portable keys and
/// entries.
const _dartqBase = '\u0000dartq-base\u0000/';

/// The process's external inputs, recorded while plugins register, start
/// and run their rules.
final _dartqInputs = _DartqInputs();

/// Whether [_dartqInputs] opened its file beside the byte store.
bool _dartqInputsOpen = false;

/// Whether this process reads and writes the result cache: dartq asked
/// for it (`DARTQ_PLUGIN_RESULT_CACHE=1`, the build found every hook and
/// no input it cannot record) beside a file byte store.
bool _dartqCaching = false;

/// Whether a plugin's code threw in this process (`_zoneOnErrorHandler`).
bool _dartqFaulted = false;

bool get _dartqCacheOn =>
    _dartqCaching && !_dartqInputs.stale && !_dartqFaulted;

/// The options leg of the key, per options object and context root.
final _dartqOptionsLegs = Expando<Map<String, String>>();

/// The `_handleResolvedUnit` runs in flight.
final _dartqPending = <Future<void>>{};

/// Events the listener dispatched, markers aside.
int _dartqDispatched = 0;

/// The stores of the results computed since the last drain, put off
/// until the analysis is done: a settle drains them past its answer
/// ([_DartqSettle._dartqDrainLater]), a change request or a new context
/// collection before it applies ([_DartqSettle._dartqDrain]). A store
/// reads the files, the key legs and the closure as they are when it
/// runs, so one whose result predates a change request or another input
/// generation is dropped — the drains before a change keep that from
/// happening but for a fault. On a cold 23,000-library workspace the
/// stores took 8 of the host's 125 s before the answer.
final _dartqDeferred = dartq_collection.Queue<void Function()>();

/// Whether a [_DartqSettle._dartqDrainLater] batch is scheduled.
bool _dartqDraining = false;

/// Change requests (and context collections) seen so far, and the count
/// the last settle covered.
int _dartqChanges = 0;
int _dartqSettled = -1;

/// The revalidation rounds completed, and the last one that saw a file's
/// API signature move (or a file appear or vanish).
int _dartqRound = 0;
int _dartqApiRound = -1;

/// Per driver, the API signature of each file changed since the last
/// round as it read before the change (`null`: no such file yet).
final _dartqApi = <Object, Map<String, List<int>?>>{};

/// Whether a file appeared or vanished since the last round.
bool _dartqMoved = false;

/// Each library's last pushed result, by its defining path.
final _dartqResults = <String, _DartqResult>{};

/// The library whose result last covered each unit.
final _dartqOwner = <String, String>{};

/// Units a library's newer result no longer covers.
final _dartqLoose = <String>{};

/// The libraries whose last result the cache served: the key it served
/// under and the change count then (no change since: still standing).
final _dartqServed = <String, ({String key, int changes})>{};

/// The digest of each entry this process stored, by its key.
final _dartqStored = <String, String>{};

/// Per context root, whether it analyzes each path asked about: a context
/// root's `isAnalyzed` reads its included and excluded paths and its
/// exclude globs, which a root keeps for its life, and the path's spelling
/// alone — no file — so its answer for a path never changes. A new context
/// collection brings new roots, with nothing remembered.
final _dartqAnalyzedBy = Expando<Map<String, bool>>();

/// Whether [context]'s root analyzes [path], remembered
/// ([_dartqAnalyzedBy]).
bool _dartqIsAnalyzed(DriverBasedAnalysisContext context, String path) {
  var root = context.contextRoot;
  return (_dartqAnalyzedBy[root] ??= {})[path] ??= root.isAnalyzed(path);
}

/// A marker sent through the scheduler's events: completed when every
/// event added before it reached the listener.
final class _DartqMarker {
  final reached = Completer<void>();

  void reach() {
    _dartqMarkers.remove(this);
    if (!reached.isCompleted) reached.complete();
  }
}

/// The markers sent and not yet reached.
final _dartqMarkers = <_DartqMarker>{};

/// One library's last result: the content of each file it was computed
/// from, the units it pushed (none when upstream's path pushes nothing
/// for the library), and the element requirements of its resolution and
/// of its rules (`null` for rules over parsed units, which read no
/// element).
final class _DartqResult {
  final Map<String, String> files;
  final Set<String> pushed;
  final bool resolved;
  final dartq_fine.RequirementsManifest? rules;
  final dartq_typed.Uint8List? resolution;

  /// For a result served from another root's entry, the closure it was
  /// computed over ([_dartqClosure]) in place of the manifests, whose
  /// element ids are that root's.
  final String? closure;

  /// The round as of which the result is known to stand.
  int round;

  _DartqResult(
    this.files,
    this.pushed, {
    required this.resolved,
    required this.rules,
    required this.resolution,
    required this.round,
    this.closure,
  });

  _DartqResult.none(this.files, {required this.round})
    : pushed = const {},
      resolved = false,
      rules = null,
      resolution = null,
      closure = null;
}

/// A stored result as read back: its units' errors (paths the reader's),
/// and the manifests of a resolved one.
final class _DartqEntry {
  final Map<String, List<protocol.AnalysisError>> errors;
  final dartq_typed.Uint8List? resolution;
  final dartq_fine.RequirementsManifest? rules;

  /// The context root the entry was computed under, and the closure of
  /// its library then.
  final String root;
  final String? closure;

  _DartqEntry(
    this.errors,
    this.resolution,
    this.rules,
    this.root,
    this.closure,
  );
}

final class _DartqSettleResult implements ResponseResult {
  @override
  Map<String, Object> toJson() => const {};

  @override
  Response toResponse(String id, int requestTime) =>
      Response(id, requestTime, result: const {});
}

/// Opens the inputs file beside the byte store and decides
/// [_dartqCaching], once.
void _dartqOpenInputs() {
  if (_dartqInputsOpen) return;
  _dartqInputsOpen = true;
  var environment = dartq_io.Platform.environment;
  var store = environment['DARTQ_PLUGIN_BYTE_STORE'];
  if (store != null) _dartqInputs.open(store);
  _dartqCaching =
      store != null && environment['DARTQ_PLUGIN_RESULT_CACHE'] == '1';
}

/// Starts recording the element requirements of the rules about to run
/// over a resolved library; its own elements are no requirement (its
/// content is compared instead).
dartq_fine.RequirementsManifest? _dartqRulesBegin(RuleContext context) {
  _dartqOpenInputs();
  if (context is! RuleContextWithResolvedResults) return null;
  var requirements = dartq_fine.RequirementsManifest()
    ..addExcludedLibraries([context.libraryElement.uri]);
  dartq_fine.globalResultRequirements = requirements;
  return requirements;
}

/// Stops the recording [_dartqRulesBegin] started, and records the
/// inputs the rules touched — before any entry that may depend on them
/// is stored.
void _dartqRulesEnd(
  RuleContext context,
  dartq_fine.RequirementsManifest? requirements,
) {
  _dartqInputs.persist();
  if (requirements == null) return;
  dartq_fine.globalResultRequirements = null;
  requirements
    ..stopRecording()
    ..removeReqForLibs({
      (context as RuleContextWithResolvedResults).libraryElement.uri,
    });
}

extension _DartqSettle on PluginServer {
  /// Tracks one `_handleResolvedUnit`: its errors stay unhandled, as
  /// upstream leaves them, for the zone to report.
  void _dartqResolvedUnit(ResolvedUnitResult event) {
    var done = Completer<void>();
    _dartqPending.add(done.future);
    () async {
      try {
        await _handleResolvedUnit(event);
      } finally {
        _dartqPending.remove(done.future);
        done.complete();
      }
    }();
  }

  /// A new context collection: every result is the new contexts' to
  /// compute.
  void _dartqReset() {
    _dartqDrain();
    for (var marker in [..._dartqMarkers]) {
      marker.reach();
    }
    _dartqChanges++;
    _dartqResults.clear();
    _dartqOwner.clear();
    _dartqLoose.clear();
    _dartqServed.clear();
    _dartqApi.clear();
    _dartqMoved = false;
    _dartqApiRound = _dartqRound;
  }

  /// A change request, before the drivers hear of it: each modified
  /// file's API signature as it reads now.
  void _dartqChanged(
    AnalysisContextCollectionImpl collection,
    List<String> added,
    List<String> modified,
    List<String> removed,
  ) {
    _dartqDrain();
    _dartqChanges++;
    if (added.isNotEmpty || removed.isNotEmpty) _dartqMoved = true;
    for (var context in collection.contexts) {
      var driver = context.driver;
      var before = _dartqApi.putIfAbsent(driver, () => {});
      for (var path in modified) {
        if (before.containsKey(path)) continue;
        var file = driver.fsState.getExistingFromPath(path);
        before[path] = file == null ? null : [...file.apiSignature];
      }
    }
  }

  /// Records the result [_analyzeAndSendDiagnostics] just pushed, and
  /// stores it once the analysis is done ([_dartqDeferred]).
  void _dartqRecord(
    AnalysisContext analysisContext,
    AnalysisOptionsImpl analysisOptions,
    _LibraryDiagnosticsContext diagnosticsContext,
    dartq_fine.RequirementsManifest? rules,
    Map<String, List<protocol.AnalysisError>> errors,
  ) {
    var context = diagnosticsContext.ruleContext;
    var library = context.definingUnit.file.path;
    var units = {
      for (var unit in diagnosticsContext.allUnits)
        unit.file.path: unit.content,
    };
    dartq_typed.Uint8List? resolution;
    var resolved = context is RuleContextWithResolvedResults;
    if (resolved && analysisContext is DriverBasedAnalysisContext) {
      var kind = analysisContext.driver.fsState.getFileForPath(library).kind;
      var key = kind is LibraryFileKind ? kind.diagnosticsBundleKey : null;
      var bytes = key == null ? null : _byteStore.get(key);
      if (bytes != null) {
        resolution = dartq_diagnostics.LibraryDiagnosticsBundle.fromBytes(
          bytes,
        ).requirementsBytes;
      }
    }
    _dartqCover(
      library,
      _DartqResult(
        units,
        units.keys.toSet(),
        resolved: resolved,
        rules: rules,
        resolution: resolution,
        round: _dartqRound,
      ),
    );
    _dartqServed.remove(library);
    if (_dartqCacheOn && analysisContext is DriverBasedAnalysisContext) {
      _dartqReport(served: false);
      var changes = _dartqChanges;
      var generation = _dartqInputs.generation;
      var inputFree = _dartqInputs.none;
      _dartqDeferred.add(() {
        if (changes != _dartqChanges ||
            generation != _dartqInputs.generation ||
            !_dartqCacheOn) {
          return;
        }
        _dartqStore(
          analysisContext,
          analysisOptions,
          library,
          units,
          resolved: resolved,
          rules: rules,
          resolution: resolution,
          errors: errors,
          inputFree: inputFree,
        );
      });
    }
  }

  /// Runs the stores [_dartqRecord] put off, [count] of them (all when
  /// `null`), oldest first.
  void _dartqDrain([int? count]) {
    for (var n = count ?? _dartqDeferred.length; n > 0; n--) {
      if (_dartqDeferred.isEmpty) return;
      _dartqDeferred.removeFirst()();
    }
  }

  /// Runs the put-off stores a batch per event-loop turn, so requests and
  /// their responses interleave with them.
  void _dartqDrainLater() {
    if (_dartqDraining || _dartqDeferred.isEmpty) return;
    _dartqDraining = true;
    Timer.run(() {
      _dartqDraining = false;
      _dartqDrain(64);
      _dartqDrainLater();
    });
  }

  /// [result] becomes [library]'s; the units its older one covered and
  /// this one does not are loose.
  void _dartqCover(String library, _DartqResult result) {
    var old = _dartqResults[library];
    if (old != null) {
      for (var unit in old.pushed) {
        if (!result.pushed.contains(unit) && _dartqOwner[unit] == library) {
          _dartqOwner.remove(unit);
          _dartqLoose.add(unit);
        }
      }
    }
    _dartqResults[library] = result;
    for (var unit in result.pushed) {
      _dartqOwner[unit] = library;
      _dartqLoose.remove(unit);
    }
  }

  /// Tells dartq whether a library was served or analyzed (its `--stats`
  /// and `dartq ide status` counts).
  void _dartqReport({required bool served}) {
    _channel.sendNotification(Notification('dartq.result', {'served': served}));
  }

  /// Pushes the stored result of the library of [path] when its entry
  /// validates (see the top of this file); `false` leaves the event to
  /// upstream's path. [pathOptions] are the options upstream reads for
  /// [path].
  bool _dartqServe(
    DriverBasedAnalysisContext context,
    String path,
    AnalysisOptionsImpl pathOptions, {
    bool? resolved,
  }) {
    _dartqOpenInputs();
    if (!_dartqCacheOn) return false;
    var driver = context.driver;
    // An orphan part is upstream's to analyze as a library, or not.
    var library = driver.fsState.getFileForPath(path).kind.library;
    if (library == null) return false;
    var libraryPath = library.file.path;
    if (!context.contextRoot.isAnalyzed(libraryPath)) return false;
    // The mode and options as upstream picks them for this event:
    // `_handleErrorsResult` runs parsed rules with [path]'s options when
    // `_canUseParsedResult`, `_handleResolvedUnit` resolved ones with the
    // library's always.
    resolved ??= !_canUseParsedResult(pathOptions, path);
    var options = resolved
        ? context.getAnalysisOptionsForFile(
                _resourceProvider.getFile(libraryPath),
              )
              as AnalysisOptionsImpl
        : pathOptions;
    var key = _dartqKey(context, library, options, resolved: resolved);
    // Served under this key with no change since: it still stands.
    if (_dartqServed[libraryPath] case (
      key: var served,
      :var changes,
    ) when served == key && changes == _dartqChanges) {
      return true;
    }
    var root = context.contextRoot.root.path;
    var files = {for (var file in library.files) file.path: file.content};
    var found = _dartqFind(context, library, key, root, resolved: resolved);
    if (found == null) return false;
    var (entry, closure) = found;
    if (!entry.errors.keys.every(files.containsKey)) return false;
    var rules = entry.rules;
    var resolution = entry.resolution;
    for (var MapEntry(key: unit, value: errors) in entry.errors.entries) {
      // Fix and assist state is upstream's analysis's: none for a served
      // unit until a request computes it.
      _recentState.remove(unit);
      _channel.sendNotification(
        protocol.AnalysisErrorsParams(unit, errors).toNotification(),
      );
    }
    _dartqCover(
      libraryPath,
      _DartqResult(
        files,
        entry.errors.keys.toSet(),
        resolved: resolved,
        rules: closure == null ? rules : null,
        resolution: closure == null ? resolution : null,
        closure: closure,
        round: _dartqRound,
      ),
    );
    _dartqServed[libraryPath] = (key: key, changes: _dartqChanges);
    _dartqReport(served: true);
    return true;
  }

  /// The stored result of [library] under [key] that stands now, with
  /// the closure it stands by when that is the check (`null`: the
  /// requirements). In order: the portable entry, when its requirements
  /// hold (written under this root) or its closure is [library]'s now
  /// (another root's); the portable entry of this exact closure; this
  /// root's own entry, when its requirements hold. Portable entries only
  /// for a process that has read no input ([_DartqInputs.none]).
  (_DartqEntry, String?)? _dartqFind(
    DriverBasedAnalysisContext context,
    LibraryFileKind library,
    String key,
    String root, {
    required bool resolved,
  }) {
    String? closure;
    String closureNow() => closure ??= _dartqClosure(library, root);
    if (_dartqInputs.none) {
      var entry = _dartqLoad('$key.p.dartq-plugin', root, portable: true);
      if (entry != null) {
        if (!resolved) return (entry, null);
        if (entry.root == root) {
          if (_dartqSatisfied(
            context,
            library,
            entry.rules,
            entry.resolution,
          )) {
            return (entry, null);
          }
        } else if (entry.closure == closureNow()) {
          return (entry, closure);
        }
      }
      if (resolved) {
        var exact = _dartqLoad(
          _dartqClosureKey(key, closureNow()),
          root,
          portable: true,
        );
        if (exact != null && exact.closure == closure) return (exact, closure);
      }
    }
    var entry = _dartqLoad(_dartqRooted(key, root), root, portable: false);
    if (entry == null) return null;
    if (resolved &&
        !_dartqSatisfied(context, library, entry.rules, entry.resolution)) {
      return null;
    }
    return (entry, null);
  }

  /// Whether both requirement manifests — the driver's for [library]'s
  /// resolution, and the rules' — hold against the element model as the
  /// driver loads it for that resolution.
  bool _dartqSatisfied(
    DriverBasedAnalysisContext context,
    LibraryFileKind library,
    dartq_fine.RequirementsManifest? rules,
    dartq_typed.Uint8List? resolution,
  ) {
    if (rules == null || resolution == null) return false;
    var driver = context.driver;
    try {
      var libraryContext = driver.libraryContext;
      var performance = dartq_performance.OperationPerformanceImpl('<root>');
      libraryContext.loadForResolution(
        targetLibrary: library,
        performance: performance,
      );
      for (var manifest in [
        dartq_fine.RequirementsManifest.fromBytes(resolution),
        rules,
      ]) {
        var failure = manifest.isSatisfied(
          elementFactory: libraryContext.elementFactory,
          performance: performance,
        );
        if (failure != null) return false;
      }
      return true;
    } on Object {
      // A check that could not run: upstream's path, the driver loading
      // afresh.
      driver.clearLibraryContext();
      return false;
    }
  }

  /// [_dartqServe] for `_handleResolvedUnit`'s library [path]: the driver
  /// resolved it (its own bundle did not stand, or [path] is a priority
  /// file), upstream would resolve the library again and run the rules.
  bool _dartqServeResolved(AnalysisContext context, String path) =>
      context is DriverBasedAnalysisContext &&
      _dartqServe(
        context,
        path,
        context.getAnalysisOptionsForFile(_resourceProvider.getFile(path))
            as AnalysisOptionsImpl,
        resolved: true,
      );

  /// The fix and assist state of [path] when its library's result was
  /// served: upstream's own analysis of the library records it (and
  /// pushes the same result again). `null` where upstream has none.
  Future<_PluginState?> _dartqRecentState(String path) async {
    var collection = _contextCollection;
    if (collection == null) return null;
    DriverBasedAnalysisContext context;
    try {
      context = collection.contextFor(path);
    } on StateError {
      return null;
    }
    var library = context.driver.fsState.getFileForPath(path).kind.library;
    if (library == null) return null;
    if (!_dartqServed.containsKey(library.file.path)) return null;
    await _dartqAnalyze(context, library.file.path, serve: false);
    return _recentState[path];
  }

  /// The key of [library]'s result under [options], the context root
  /// spelled as [_dartqBase]: every leg but other libraries' elements
  /// (see the top of this file).
  String _dartqKey(
    DriverBasedAnalysisContext context,
    LibraryFileKind library,
    AnalysisOptionsImpl options, {
    required bool resolved,
  }) {
    var contextRoot = context.contextRoot;
    var root = contextRoot.root.path;
    var rootUri = Uri.directory(root).toString();
    String path(String path) => path == root
        ? _dartqBase
        : path.startsWith('$root/')
        ? '$_dartqBase${path.substring(root.length + 1)}'
        : path;
    String uri(String uri) => uri.startsWith(rootUri)
        ? '$_dartqBase${uri.substring(rootUri.length)}'
        : uri;
    var signature = dartq_signature.ApiSignature()
      ..addInt(_dartqCacheVersion)
      ..addString(_dartqInputs.generation)
      ..addString(_sdkPath ?? '')
      ..addBool(resolved)
      ..addString(_dartqOptionsLeg(options, root));
    var libraryPath = library.file.path;
    var protocolConfigs = _getConfigurationsForFile(libraryPath);
    var configurations = [
      if (protocolConfigs != null)
        for (var entry in protocolConfigs.entries)
          _toAnalyzerConfiguration(entry.key, entry.value)
      else
        ...options.pluginConfigurations,
    ];
    signature.addInt(configurations.length);
    for (var configuration in configurations) {
      _dartqAddConfiguration(signature, configuration);
    }
    var package = contextRoot.workspace.findPackageFor(libraryPath);
    signature
      ..addString(package == null ? '' : path(package.root.path))
      ..addBool(package is dartq_pub.PubPackage)
      ..addString(
        package is dartq_pub.PubPackage ? package.pubspecContent ?? '' : '',
      );
    var files = [...library.files]..sort((a, b) => a.path.compareTo(b.path));
    signature.addInt(files.length);
    for (var file in files) {
      signature
        ..addString(path(file.path))
        ..addString(uri(file.uriStr))
        ..addBool(file.exists)
        ..addString(file.contentHash)
        ..addFeatureSet(file.featureSet)
        ..addLanguageVersion(file.packageLanguageVersion)
        ..addBool(contextRoot.isAnalyzed(file.path));
      var kind = file.kind;
      void directive(DirectiveUri selected) {
        switch (selected) {
          case DirectiveUriWithFile(:var file):
            signature
              ..addInt(0)
              ..addBool(file.exists)
              ..addBool(file.kind is PartFileKind)
              ..addString(uri(file.uriStr));
          case DirectiveUriWithInSummarySource(:var source):
            signature
              ..addInt(1)
              ..addString(uri(source.uri.toString()));
          case DirectiveUriWithUri(:var relativeUri):
            signature
              ..addInt(2)
              ..addString(uri(relativeUri.toString()));
          case DirectiveUriWithString(:var relativeUriStr):
            signature
              ..addInt(3)
              ..addString(relativeUriStr);
          default:
            signature.addInt(4);
        }
      }

      for (var directives in [
        kind.libraryExports.map((d) => d.selectedUri),
        kind.libraryImports.map((d) => d.selectedUri),
        kind.docLibraryImports.map((d) => d.selectedUri),
      ]) {
        var list = directives.toList();
        signature.addInt(list.length);
        list.forEach(directive);
      }
    }
    return signature.toHex();
  }

  /// The options leg: `AnalysisOptionsImpl.signature`'s legs but a path
  /// plugin's place, and the options file's path and text with [root]
  /// spelled as [_dartqBase].
  String _dartqOptionsLeg(AnalysisOptionsImpl options, String root) {
    var legs = _dartqOptionsLegs[options] ??= {};
    return legs[root] ??= () {
      String respell(String text) => text.contains('\u0000')
          ? '\u0001$text'
          : text.replaceAll('$root/', _dartqBase);
      var signature = dartq_signature.ApiSignature()
        ..addBool(options.propagateLinterExceptions)
        ..addBool(options.strictCasts)
        ..addBool(options.strictInference)
        ..addBool(options.strictRawTypes)
        ..addUint32List(options.signatureForElements);
      var processors = [
        for (var processor in options.errorProcessors) processor.description,
      ]..sort();
      signature.addInt(processors.length);
      processors.forEach(signature.addString);
      var lints = [for (var rule in options.lintRules) rule.name]..sort();
      signature.addInt(lints.length);
      lints.forEach(signature.addString);
      var legacy = [...options.enabledLegacyPluginNames]..sort();
      signature.addInt(legacy.length);
      legacy.forEach(signature.addString);
      var plugins = [...options.pluginConfigurations]
        ..sort((a, b) => a.name.compareTo(b.name));
      signature.addInt(plugins.length);
      for (var plugin in plugins) {
        _dartqAddConfiguration(signature, plugin);
        switch (plugin.source) {
          // Where a path plugin lives is no leg: the host artifact the
          // store belongs to fixes the plugin's code by content.
          case PathPluginSource():
            signature.addString('path');
          case GitPluginSource source:
            signature
              ..addString(source.url)
              ..addString(source.path ?? '')
              ..addString(source.ref ?? '')
              ..addString(source.tagPattern ?? '');
          case VersionedPluginSource source:
            signature
              ..addString(source.constraint)
              ..addString(source.hostedUrl ?? '');
        }
      }
      var overrides = options.pluginsOptions.dependencyOverrides?.entries
          .toList();
      signature.addInt(overrides?.length ?? -1);
      for (var MapEntry(:key, :value) in overrides ?? const []) {
        signature.addString(key);
        switch (value) {
          case PathPluginSource():
            signature.addString('path');
          case GitPluginSource source:
            signature
              ..addString(source.url)
              ..addString(source.path ?? '')
              ..addString(source.ref ?? '')
              ..addString(source.tagPattern ?? '');
          case VersionedPluginSource source:
            signature.addString(source.constraint);
        }
      }
      var file = options.file;
      String text;
      try {
        text = file == null
            ? ''
            : _resourceProvider.getFile(file.path).readAsStringSync();
      } on Object {
        text = '\u0001unreadable';
      }
      signature
        ..addString(file == null ? '' : respell(file.path))
        ..addString(respell(text));
      return signature.toHex();
    }();
  }

  /// One plugin configuration as upstream applies it: its name, whether
  /// it is on, and each diagnostic's configuration in order.
  void _dartqAddConfiguration(
    dartq_signature.ApiSignature signature,
    PluginConfiguration configuration,
  ) {
    signature
      ..addString(configuration.name)
      ..addBool(configuration.isEnabled)
      ..addInt(configuration.diagnosticConfigs.length);
    for (var MapEntry(:key, :value)
        in configuration.diagnosticConfigs.entries) {
      signature
        ..addString(key)
        ..addString(value.group ?? '')
        ..addString(value.name)
        ..addInt(value.severity.index);
    }
  }

  /// Stores the result computed for [library] from [units] (see the top
  /// of this file), while this process had read no input when
  /// [inputFree]; nothing when a leg cannot be stated.
  void _dartqStore(
    DriverBasedAnalysisContext context,
    AnalysisOptionsImpl options,
    String library,
    Map<String, String> units, {
    required bool resolved,
    required dartq_fine.RequirementsManifest? rules,
    required dartq_typed.Uint8List? resolution,
    required Map<String, List<protocol.AnalysisError>> errors,
    required bool inputFree,
  }) {
    var kind = context.driver.fsState.getFileForPath(library).kind;
    if (kind is! LibraryFileKind) return;
    if (!context.contextRoot.isAnalyzed(library)) return;
    // The units the rules ran over are the files as the key reads them.
    var files = {for (var file in kind.files) file.path: file};
    for (var MapEntry(key: path, value: content) in units.entries) {
      var file = files[path];
      if (file == null) return;
      if (!identical(file.content, content) && file.content != content) {
        return;
      }
    }
    if (!errors.keys.every(units.containsKey)) return;
    if (resolved && (rules == null || resolution == null)) return;
    // A context message in another library carries that file's line
    // info, which no key leg covers.
    for (var error in errors.values.expand((errors) => errors)) {
      for (var message in error.contextMessages ?? const []) {
        if (!units.containsKey(message.location.file)) return;
      }
    }
    var key = _dartqKey(context, kind, options, resolved: resolved);
    var root = context.contextRoot.root.path;
    var rulesBytes = rules?.toBytes();
    Object? stored = {
      for (var MapEntry(key: path, value: errors) in errors.entries)
        path: [for (var error in errors) error.toJson()],
    };
    var portable =
        inputFree &&
        _dartqPortableRoot(root) &&
        !_dartqNamesFile(resolution) &&
        !_dartqNamesFile(rulesBytes);
    if (portable) {
      var respelled = _dartqUnroot(stored, root);
      if (respelled == null) {
        portable = false;
      } else {
        stored = respelled;
      }
    }
    var closure = resolved && portable ? _dartqClosure(kind, root) : null;
    var body = dartq_convert.jsonEncode({
      'root': root,
      'closure': closure,
      'resolution': resolution == null
          ? null
          : dartq_convert.base64Encode(resolution),
      'rules': rulesBytes == null
          ? null
          : dartq_convert.base64Encode(rulesBytes),
      'errors': stored,
    });
    _dartqPut(portable ? '$key.p.dartq-plugin' : _dartqRooted(key, root), body);
    if (closure != null) {
      // The same result by its exact closure, so worktrees on different
      // dependency states keep theirs side by side.
      _dartqPut(
        _dartqClosureKey(key, closure),
        dartq_convert.jsonEncode({
          'root': root,
          'closure': closure,
          'errors': stored,
        }),
      );
    }
  }

  /// Writes the entry of [body] under [key] — unless this process wrote
  /// the same one already: the file store writes one key's temp file
  /// under one name, and the same entry twice in flight could tear it.
  void _dartqPut(String key, String body) {
    var entry = dartq_convert.jsonEncode({
      'version': _dartqCacheVersion,
      'key': key,
      'digest': _DartqInputs._hex(
        _DartqInputs._fnv(dartq_convert.utf8.encode(body)),
      ),
      'body': body,
    });
    var bytes = dartq_convert.utf8.encode(entry);
    var digest = _DartqInputs._hex(_DartqInputs._fnv(bytes));
    if (_dartqStored[key] == digest) return;
    _dartqStored[key] = digest;
    _dartqFileStore?.putGet(key, bytes);
  }

  /// The entry under [key], decoded, its paths [root]'s when [portable];
  /// `null` for a miss — absent, foreign, torn or tampered.
  _DartqEntry? _dartqLoad(String key, String root, {required bool portable}) {
    var bytes = _dartqFileStore?.get(key);
    if (bytes == null) return null;
    try {
      var entry =
          dartq_convert.jsonDecode(dartq_convert.utf8.decode(bytes))
              as Map<String, Object?>;
      if (entry['version'] != _dartqCacheVersion || entry['key'] != key) {
        return null;
      }
      var body = entry['body'] as String;
      var digest = _DartqInputs._hex(
        _DartqInputs._fnv(dartq_convert.utf8.encode(body)),
      );
      if (entry['digest'] != digest) return null;
      var json = dartq_convert.jsonDecode(body) as Map<String, Object?>;
      Object? errors = json['errors'];
      if (portable) errors = _dartqReroot(errors, root);
      var decoder = ResponseDecoder(null);
      var resolution = json['resolution'] as String?;
      var rules = json['rules'] as String?;
      var writer = json['root'] as String;
      if (!portable && writer != root) return null;
      return _DartqEntry(
        {
          for (var MapEntry(key: path, value: errors)
              in (errors as Map<String, Object?>).entries)
            path: [
              for (var error in errors as List<Object?>)
                protocol.AnalysisError.fromJson(decoder, 'errors', error),
            ],
        },
        resolution == null ? null : dartq_convert.base64Decode(resolution),
        rules == null
            ? null
            : dartq_fine.RequirementsManifest.fromBytes(
                dartq_convert.base64Decode(rules),
              ),
        writer,
        json['closure'] as String?,
      );
    } on Object {
      return null;
    }
  }

  /// Waits until upstream's event-driven analysis has nothing left.
  Future<void> _dartqQuiet() async {
    while (true) {
      var collection = _contextCollection;
      if (collection == null) return;
      var scheduler = collection.scheduler;
      await scheduler.waitForIdle();
      await _dartqFlush(scheduler);
      if (_dartqPending.isNotEmpty) {
        await Future.wait([..._dartqPending]);
        continue;
      }
      if (scheduler.isWorking) continue;
      // Idle, with every earlier event dispatched and every handler done:
      // if nothing reaches the listener before a second marker, no work
      // was scheduled meanwhile, and none will be without a request.
      var dispatched = _dartqDispatched;
      await _dartqFlush(scheduler);
      if (dispatched == _dartqDispatched &&
          _dartqPending.isEmpty &&
          identical(collection, _contextCollection)) {
        return;
      }
    }
  }

  /// Answers once every plugin result is the one a fresh process would
  /// push for the files as they are (see the top of this file).
  Future<void> _dartqSettle() async {
    while (true) {
      var changes = _dartqChanges;
      await _dartqQuiet();
      if (changes == _dartqSettled) break;
      await _dartqRevalidate();
      await _dartqQuiet();
      if (changes == _dartqChanges) {
        _dartqSettled = changes;
        break;
      }
    }
    _dartqDrainLater();
  }

  /// Sends a marker through [scheduler]'s events and waits for it (or
  /// for the collection to be replaced, whose listener is gone).
  Future<void> _dartqFlush(dartq_driver.AnalysisDriverScheduler scheduler) {
    var marker = _DartqMarker();
    _dartqMarkers.add(marker);
    scheduler.eventsController.add(marker);
    return marker.reached.future;
  }

  /// Analyzes again every library whose pushed result may not stand, and
  /// clears the units no library covers anymore.
  Future<void> _dartqRevalidate() async {
    var collection = _contextCollection;
    if (collection == null) return;
    var api = _dartqMoved;
    for (var context in collection.contexts) {
      var driver = context.driver;
      var before = _dartqApi[driver] ?? const {};
      for (var MapEntry(key: path, value: signature) in before.entries) {
        var now = driver.fsState.getExistingFromPath(path)?.apiSignature;
        if (signature == null) continue;
        if (now == null || !_dartqSame(signature, now)) api = true;
      }
    }
    _dartqApi.clear();
    _dartqMoved = false;
    if (api) _dartqApiRound = _dartqRound;
    var libraries = <String>{};
    for (var context in collection.contexts) {
      var driver = context.driver;
      var mine = <String>{};
      for (var path in driver.addedFiles.toList()) {
        if (!file_paths.isDart(_resourceProvider.pathContext, path)) continue;
        if (!_dartqIsAnalyzed(context, path)) continue;
        var kind = driver.fsState.getFileForPath(path).kind;
        mine.add(switch (kind) {
          PartFileKind(:var library?) => library.file.path,
          _ => path,
        });
      }
      libraries.addAll(mine);
      for (var library in mine) {
        if (!identical(collection, _contextCollection)) return;
        var result = _dartqResults[library];
        if (result != null && _dartqHolds(context, library, result)) {
          result.round = _dartqRound + 1;
          continue;
        }
        await _dartqAnalyze(context, library);
      }
    }
    for (var library in _dartqResults.keys.toList()) {
      if (libraries.contains(library)) continue;
      _dartqCover(library, _DartqResult.none(const {}, round: _dartqRound));
      _dartqResults.remove(library);
      _dartqServed.remove(library);
    }
    for (var unit in _dartqLoose) {
      if (_dartqOwner.containsKey(unit)) continue;
      _channel.sendNotification(
        protocol.AnalysisErrorsParams(unit, []).toNotification(),
      );
    }
    _dartqLoose.clear();
    _dartqRound++;
  }

  /// Whether [library]'s last [result] is the one it would get now.
  bool _dartqHolds(
    DriverBasedAnalysisContext context,
    String library,
    _DartqResult result,
  ) {
    var driver = context.driver;
    var kind = driver.fsState.getFileForPath(library).kind;
    var files = (kind.library ?? kind.asLibrary).files;
    if (files.length != result.files.length) return false;
    for (var file in files) {
      var content = result.files[file.path];
      if (content == null) return false;
      if (!identical(content, file.content) && content != file.content) {
        return false;
      }
    }
    // Nothing pushed, or rules over parsed units: the files decide.
    if (result.pushed.isEmpty || !result.resolved) return true;
    if (result.round > _dartqApiRound) return true;
    if (result.closure case var closure?) {
      return kind is LibraryFileKind &&
          closure == _dartqClosure(kind, context.contextRoot.root.path);
    }
    return kind is LibraryFileKind &&
        _dartqSatisfied(context, kind, result.rules, result.resolution);
  }

  /// [library]'s plugin result served from the cache (unless [serve] is
  /// off), or computed and pushed as upstream computes it for the
  /// library's `ErrorsResult` (`_handleErrorsResult`) and its defining
  /// unit's `ResolvedUnitResult` (`_handleResolvedUnit`), minus the
  /// detour through the unit result, or recorded as none.
  Future<void> _dartqAnalyze(
    DriverBasedAnalysisContext context,
    String library, {
    bool serve = true,
  }) async {
    var file = _resourceProvider.getFile(library);
    var analysisOptions =
        context.getAnalysisOptionsForFile(file) as AnalysisOptionsImpl;
    if (serve && _dartqServe(context, library, analysisOptions)) return;
    var pushed = _dartqResults[library];
    if (_canUseParsedResult(analysisOptions, library)) {
      var diagnosticsContext = _LibraryDiagnosticsContext.forParsedLibrary(
        context,
        library,
        _resourceProvider,
      );
      if (diagnosticsContext != null) {
        await _analyzeAndSendDiagnostics(
          analysisContext: context,
          analysisOptions: analysisOptions,
          diagnosticsContext: diagnosticsContext,
        );
      }
    } else if (context.contextRoot.isAnalyzed(library)) {
      var session = context.currentSession;
      _filesBeingAnalyzed[library] = session;
      try {
        var libraryResult = await session.getResolvedLibrary(library);
        if (libraryResult is ResolvedLibraryResult) {
          var diagnosticsContext =
              _LibraryDiagnosticsContext.forResolvedLibrary(
                context,
                libraryResult,
              );
          if (diagnosticsContext != null) {
            await _analyzeAndSendDiagnostics(
              analysisContext: context,
              analysisOptions: analysisOptions,
              diagnosticsContext: diagnosticsContext,
            );
          }
        }
      } on InconsistentAnalysisException {
        // A change arrived meanwhile: the settle's next round revisits.
        return;
      }
    }
    if (!identical(_dartqResults[library], pushed)) return;
    // Nothing pushed: what decided that is the files' content.
    var kind = context.driver.fsState.getFileForPath(library).kind;
    var files = {
      for (var file in (kind.library ?? kind.asLibrary).files)
        file.path: file.content,
    };
    _dartqCover(library, _DartqResult.none(files, round: _dartqRound));
    _dartqServed.remove(library);
  }
}

bool _dartqSame(List<int> a, List<int> b) {
  if (a.length != b.length) return false;
  for (var i = 0; i < a.length; i++) {
    if (a[i] != b[i]) return false;
  }
  return true;
}

/// The key of a result stored for [root] alone.
String _dartqRooted(String key, String root) {
  var signature = dartq_signature.ApiSignature()
    ..addString(key)
    ..addString(root);
  return '${signature.toHex()}.r.dartq-plugin';
}

/// The key of a portable result stored by its library's closure.
String _dartqClosureKey(String key, String closure) {
  var signature = dartq_signature.ApiSignature()
    ..addString(key)
    ..addString(closure);
  return '${signature.toHex()}.c.dartq-plugin';
}

/// Whether [root] spells the same in a path and in a `file:` URI, so a
/// respelled URI reads back as the reader's.
bool _dartqPortableRoot(String root) =>
    root.startsWith('/') &&
    !root.contains('\u0000') &&
    Uri.directory(root).toString() == 'file://$root/';

/// Whether a requirements manifest names a `file:` URI (its strings are
/// UTF-8 in the manifest's string table).
bool _dartqNamesFile(dartq_typed.Uint8List? bytes) {
  if (bytes == null) return false;
  const file = [0x66, 0x69, 0x6c, 0x65, 0x3a]; // "file:"
  outer:
  for (var i = 0; i + file.length <= bytes.length; i++) {
    for (var j = 0; j < file.length; j++) {
      if (bytes[i + j] != file[j]) continue outer;
    }
    return true;
  }
  return false;
}

/// [value] with every `<root>/` that starts a path in its strings
/// respelled as [_dartqBase]; `null` when a string names the root
/// otherwise or already holds the placeholder.
Object? _dartqUnroot(Object? value, String root) {
  switch (value) {
    case String text:
      return _dartqUnrootText(text, root);
    case List<Object?> items:
      var out = <Object?>[];
      for (var item in items) {
        var respelled = _dartqUnroot(item, root);
        if (respelled == null && item != null) return null;
        out.add(respelled);
      }
      return out;
    case Map<String, Object?> map:
      var out = <String, Object?>{};
      for (var MapEntry(:key, :value) in map.entries) {
        var name = _dartqUnrootText(key, root);
        var respelled = _dartqUnroot(value, root);
        if (name == null || (respelled == null && value != null)) return null;
        out[name] = respelled;
      }
      return out;
    default:
      return value;
  }
}

/// [_dartqUnroot] of one string: a `<root>` not preceded by a character
/// that continues a path segment (as `/private` before `/tmp/...`) is
/// the root; followed by `/` it is respelled, followed by another name
/// character (`<root>-old`, `<root>.bak`) it is another name, else it is
/// the root itself and the string is not portable.
String? _dartqUnrootText(String text, String root) {
  if (text.contains('\u0000dartq-base\u0000')) return null;
  bool segment(int c) =>
      (c >= 0x30 && c <= 0x39) ||
      (c >= 0x41 && c <= 0x5a) ||
      (c >= 0x61 && c <= 0x7a) ||
      c > 0x7f ||
      '._-~+@%'.codeUnits.contains(c);
  var out = StringBuffer();
  var start = 0;
  var from = 0;
  while (true) {
    var at = text.indexOf(root, from);
    if (at < 0) break;
    var end = at + root.length;
    var startsPath = at == 0 || !segment(text.codeUnitAt(at - 1));
    if (startsPath) {
      var next = end < text.length ? text.codeUnitAt(end) : null;
      var after = end + 1 < text.length ? text.codeUnitAt(end + 1) : null;
      if (next == 0x2f) {
        out
          ..write(text.substring(start, at))
          ..write(_dartqBase);
        start = from = end + 1;
        continue;
      }
      var longer =
          next != null &&
          (next == 0x2e ? after != null && segment(after) : segment(next));
      if (!longer) return null;
    }
    from = at + 1;
  }
  out.write(text.substring(start));
  return out.toString();
}

/// [value] with [_dartqBase] spelled as [root]'s `<root>/` again.
Object? _dartqReroot(Object? value, String root) => switch (value) {
  String text => text.replaceAll(_dartqBase, '$root/'),
  List<Object?> items => [for (var item in items) _dartqReroot(item, root)],
  Map<String, Object?> map => {
    for (var MapEntry(:key, :value) in map.entries)
      key.replaceAll(_dartqBase, '$root/'): _dartqReroot(value, root),
  },
  _ => value,
};

/// Each library cycle's closure signature, once computed.
final _dartqClosures = Expando<String>();

/// The closure of [library]: every file of every library it reaches
/// through imports and exports, transitively, and of the libraries its
/// own doc comments import (`_getResolvedUnitSignature` adds those too)
/// — each by URI, existence, content, language version and feature set
/// — with the shape of the cycle graph over them, a `file:` URI under
/// [root] spelled relative to it. No path is a leg where every other
/// file has a `package:` or `dart:` URI. Equal closures and
/// keys are equal inputs to resolution and the rules (the element model
/// of every library they can reach is linked from those files), wherever
/// the workspace lives. A dependency's own doc imports are no leg: no
/// element exposes what they resolve to.
String _dartqClosure(LibraryFileKind library, String root) {
  var signature = dartq_signature.ApiSignature()
    ..addString(_dartqCycleClosure(library.libraryCycle, root));
  var docs = [
    for (var imported in library.docImportedLibraries)
      _dartqCycleClosure(imported.libraryCycle, root),
  ]..sort();
  signature.addInt(docs.length);
  docs.forEach(signature.addString);
  return signature.toHex();
}

/// [_dartqClosure] of one library cycle, children first, without
/// recursion (import chains run deep).
String _dartqCycleClosure(dartq_graph.LibraryCycle cycle, String root) {
  var rootUri = Uri.directory(root).toString();
  String uri(String uri) => uri.startsWith(rootUri)
      ? '$_dartqBase${uri.substring(rootUri.length)}'
      : uri;
  var stack = [cycle];
  while (stack.isNotEmpty) {
    var top = stack.last;
    if (_dartqClosures[top] != null) {
      stack.removeLast();
      continue;
    }
    var dependencies = top.directDependencies;
    var pending = [
      for (var dependency in dependencies)
        if (_dartqClosures[dependency] == null) dependency,
    ];
    if (pending.isNotEmpty) {
      stack.addAll(pending);
      continue;
    }
    var files = [
      for (var library in top.libraries)
        for (var file in library.files) (uri(file.uriStr), file),
    ]..sort((a, b) => a.$1.compareTo(b.$1));
    var signature = dartq_signature.ApiSignature()
      ..addInt(_dartqCacheVersion)
      ..addInt(files.length);
    for (var (uri, file) in files) {
      signature
        ..addString(uri)
        ..addBool(file.exists)
        ..addString(file.contentHash)
        ..addLanguageVersion(file.packageLanguageVersion)
        ..addFeatureSet(file.featureSet);
    }
    var children = {
      for (var dependency in dependencies) _dartqClosures[dependency]!,
    }.toList()..sort();
    signature.addInt(children.length);
    children.forEach(signature.addString);
    _dartqClosures[top] = signature.toHex();
    stack.removeLast();
  }
  return _dartqClosures[cycle]!;
}
