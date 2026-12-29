//! The sidecar host's build: a content-addressed directory per plugin
//! set and resolution, shared by every worktree and daemon on the
//! machine.
//!
//! `<cache>/dartq/plugin-host/<key>-<lock>/` holds the generated
//! entrypoint package and its AOT snapshot (run under the SDK's
//! `dartaotruntime`, [`HOST_FORM`]). `<key>` hashes the build
//! inputs dartq reads ([`key`]); `<lock>` hashes the `pubspec.lock` the
//! first `pub get` resolved them to — the hosted versions no input names
//! exactly — so two resolutions never share an executable.
//! `<key>.resolved` remembers the last resolution of a key with the pub
//! cache it saw: while that cache is unchanged a start skips the
//! resolving `pub get`.
//!
//! The package is the one upstream's plugin manager generates
//! (`analysis_server_plugin: ^0.3.8` plus each plugin's source) with one
//! `dependency_overrides` entry: a copy of the resolved
//! `analysis_server_plugin` whose `NullByteStore` becomes a file byte
//! store (upstream's own comment says the plugin process should use
//! one), with the per-library result cache (`result_cache.dart`) hooked
//! around the rules and `_analyzeLibrary` (0.3.14), or the settle barrier
//! with its result cache (`settle.dart`, 0.3.26 and 0.3.27). A 0.3.14
//! copy any of whose anchors moved builds no host: without its hooks a
//! long-lived host records no file its plugins read and keeps a dropped
//! part's rows. An absent settle cache anchor leaves the cache out. The
//! build records in `result-cache` whether the host may serve it: not
//! when plugin code names an input the host cannot record
//! ([`UNOBSERVABLE`]).
//!
//! Locks: `<key>.lock` (exclusive) serializes a key's builders
//! machine-wide; `<id>.lock` is held shared by every running host of an
//! artifact and taken exclusively by [`gc`] before it deletes one.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dartq_toolchain::flock::Flock;
use rayon::prelude::*;

use super::admit::{Plan, Source};
use crate::snapshot::Stat;
use crate::support::Sdk;

/// The entrypoint template; its bytes are a key leg, so an edit rebuilds.
const TEMPLATE: &str = include_str!("host.dart");
/// How the host runs, a key leg: an AOT snapshot under the SDK's own
/// `dartaotruntime` ([`runtime`]) — the process the stock plugin isolate
/// lives in, the analysis server's (`dart analyze` and `dart
/// language-server` run its AOT snapshot from Dart 3.9 on), so
/// `Platform.resolvedExecutable` is `<sdk>/bin/dartaotruntime` for plugin
/// code too, and what it derives from it (analyzer's `getSdkPath`, read
/// by plugins that build analysis contexts of their own) is the SDK's.
/// A self-contained `compile exe` binary would put the artifact there.
const HOST_FORM: &str = "dartaotruntime bin/host.aot";
/// The `analysis_server_plugin` versions whose `PluginServer` the
/// sidecar was proven against, per SDK minor line, with the hooks each
/// is built with:
///
/// * 0.3.14 (Dart 3.12): a request's response follows every push it
///   caused — `_handleAnalysisSetContextRoots` and `_handleContentChanged`
///   await `_analyzeLibraries` / `_handleAffectedFiles`, which analyze
///   every affected library (`applyPendingFileChanges`) and send its
///   `analysis.errors` before returning. The result cache hooks in, all
///   of them required.
/// * 0.3.26 (Dart 3.13): requests only hand the driver its work
///   (`driver.addFile` / `changeFile`) and the pushes follow from the
///   scheduler's events (`_handleErrorsResult`, `_handleResolvedUnit`),
///   so no response is a barrier; the settle hooks (`settle.dart`) add
///   one, `dartq.settle`. Without every settle anchor there is no host.
///   The result cache hooks in beside them (`SETTLE_CACHE_HOOKS`):
///   `_handleErrorsResult` serves a stored library before it resolves;
///   without one of its anchors the host settles with the cache off.
/// * 0.3.27 (Dart 3.13, pinning analyzer 14.8.0): 0.3.26 plus a second
///   rule visitor (`RuleVisitorRegistryImpl2`, `AnalysisRuleVisitor2`)
///   run inside `_computeDiagnosticsFromPlugin`, so its element reads
///   land in the same recorded requirements. The request handlers, the
///   scheduler listener and `_handleResolvedUnit` are unchanged; in
///   analyzer 14.8.0 `FileState.apiSignature`/`content`,
///   `RequirementsManifest.fromBytes`/`isSatisfied` and
///   `LibraryDiagnosticsBundle` keep their 14.7.0 contracts (the driver
///   itself reuses diagnostics through the same `isSatisfied`).
const VERIFIED: &[(&str, &str, Hooks)] = &[
    ("3.12.", "0.3.14", Hooks::Cache),
    ("3.13.", "0.3.26", Hooks::Settle),
    ("3.13.", "0.3.27", Hooks::Settle),
];

/// Which hooks a verified `PluginServer` is built with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hooks {
    /// The byte store, and the result cache when its anchors hold.
    Cache,
    /// The byte store and the `dartq.settle` barrier, all required.
    Settle,
}
/// The patch: the anchor and its replacement in
/// `lib/src/plugin_server.dart`, plus the import the replacement needs.
const PATCH_ANCHOR: &str = "    NullByteStore(),\n    1024 * 1024 * 256,";
const PATCH_WITH: &str = "    _dartqByteStore(),\n    1024 * 1024 * 256,";
const PATCH_IMPORT_ANCHOR: &str = "import 'package:analyzer/src/dart/analysis/byte_store.dart';\n";
const PATCH_TAIL: &str = r#"
// dartq: the plugin process's byte store, a file store when the host
// names one (DARTQ_PLUGIN_BYTE_STORE), upstream's null store otherwise.
ByteStore _dartqByteStore() {
  var path = dartq_io.Platform.environment['DARTQ_PLUGIN_BYTE_STORE'];
  if (path == null) return NullByteStore();
  return _dartqFileStore = _DartqFileStore(path, 1024 * 1024 * 1024);
}

/// The file store, whose writes land asynchronously: a shutdown waits
/// for them.
_DartqFileStore? _dartqFileStore;

/// A file byte store in upstream's `FileByteStore` layout and format (a
/// file per key in a shard named by its first two characters, the data
/// followed by a version and a checksum), shared with every process of
/// the artifact. The writes and the eviction run on an isolate of their
/// own, handed over in batches: upstream's store wraps and checksums each
/// entry and queues its file operations on the analyzing isolate, which
/// on a cold 23,000-library workspace (180,000 entries) cost the
/// host 94 of its 213 CPU seconds and made it 30 s slower than `dart
/// analyze`. A key on its way to disk reads from memory, and a missing
/// file is a miss without an exception.
class _DartqFileStore implements ByteStore {
  final String _path;
  final _validator = FileByteStoreValidator();
  final _replies = dartq_store_isolate.RawReceivePort();

  /// Each key on its way to disk, under the number of its latest write.
  final _pending = <String, (int, dartq_store_typed.Uint8List)>{};

  /// The writes not handed to the writer yet, and their bytes.
  var _batch = <(int, String, dartq_store_typed.Uint8List)>[];
  int _batchBytes = 0;
  dartq_store_isolate.SendPort? _writer;
  int _writes = 0;
  bool _sendScheduled = false;
  Completer<void>? _flushed;

  _DartqFileStore(this._path, int cap) {
    _replies.handler = _reply;
    dartq_store_isolate.Isolate.spawn(_dartqStoreWriter, <Object>[
      _replies.sendPort,
      _path,
      cap,
    ]);
  }

  @override
  dartq_store_typed.Uint8List? get(String key) {
    if (!_dartqShardable(key)) return null;
    var pending = _pending[key];
    if (pending != null) return pending.$2;
    var file = dartq_io.File(_dartqStorePath(_path, key));
    if (!file.existsSync()) return null;
    try {
      return _validator.getData(file.readAsBytesSync());
    } on dartq_io.FileSystemException {
      return null;
    }
  }

  @override
  dartq_store_typed.Uint8List putGet(
    String key,
    dartq_store_typed.Uint8List bytes,
  ) {
    if (!_dartqShardable(key)) return bytes;
    var write = ++_writes;
    _pending[key] = (write, bytes);
    _batch.add((write, key, bytes));
    _batchBytes += bytes.length;
    if (_batch.length >= 512 || _batchBytes >= 8 << 20) {
      _send();
    } else if (!_sendScheduled) {
      _sendScheduled = true;
      Timer.run(_send);
    }
    return bytes;
  }

  @override
  void release(Iterable<String> keys) {}

  /// Completes once every write made so far is on disk.
  Future<void> flush() {
    if (_pending.isEmpty) return Future.value();
    return (_flushed ??= Completer<void>()).future;
  }

  /// Hands the batch to the writer once its port arrived.
  void _send() {
    _sendScheduled = false;
    var writer = _writer;
    if (writer == null || _batch.isEmpty) return;
    var batch = _batch;
    _batch = [];
    _batchBytes = 0;
    writer.send(<Object>[
      [for (var (write, _, _) in batch) write],
      [for (var (_, key, _) in batch) key],
      [for (var (_, _, bytes) in batch) bytes.length],
      dartq_store_isolate.TransferableTypedData.fromList([
        for (var (_, _, bytes) in batch) bytes,
      ]),
    ]);
  }

  void _reply(Object? message) {
    if (message is dartq_store_isolate.SendPort) {
      _writer = message;
      _send();
      return;
    }
    var [writes as List<Object?>, keys as List<Object?>] =
        message as List<Object?>;
    for (var i = 0; i < keys.length; i++) {
      var key = keys[i] as String;
      if (_pending[key]?.$1 == writes[i]) _pending.remove(key);
    }
    if (_pending.isEmpty) {
      _flushed?.complete();
      _flushed = null;
    }
  }
}

bool _dartqShardable(String key) =>
    key.length > 2 && !key.startsWith('.') && key[1] != '.';

String _dartqStorePath(String store, String key) {
  var separator = dartq_io.Platform.pathSeparator;
  return '$store$separator${key.substring(0, 2)}$separator$key';
}

/// The writer isolate of a [_DartqFileStore]: each batch's entries
/// written to temp files renamed into place, answered with the batch's
/// write numbers and keys. `EvictingFileByteStore`'s eviction — the files
/// least recently accessed deleted until the rest is under the cap,
/// scanned after every eighth of the cap written — but no scan while the
/// last one's size plus what was written since stays under the cap.
void _dartqStoreWriter(List<Object> arguments) {
  var replies = arguments[0] as dartq_store_isolate.SendPort;
  var store = arguments[1] as String;
  var cap = arguments[2] as int;
  var validator = FileByteStoreValidator();
  var separator = dartq_io.Platform.pathSeparator;
  var temp = '-temp-${dartq_io.pid}-dartq';
  var shards = <String>{};
  var size = _dartqEvict(store, cap);
  var sinceScan = 0;
  var requests = dartq_store_isolate.RawReceivePort();
  requests.handler = (Object? message) {
    var [writes, keys as List<Object?>, lengths as List<Object?>, data] =
        message as List<Object?>;
    var bytes = (data as dartq_store_isolate.TransferableTypedData)
        .materialize()
        .asUint8List();
    var at = 0;
    for (var i = 0; i < keys.length; i++) {
      var key = keys[i] as String;
      var length = lengths[i] as int;
      var entry = dartq_store_typed.Uint8List.sublistView(
        bytes,
        at,
        at + length,
      );
      at += length;
      try {
        var shard = '$store$separator${key.substring(0, 2)}';
        if (shards.add(shard)) {
          dartq_io.Directory(shard).createSync(recursive: true);
        }
        var file = dartq_io.File('$store$separator$key$temp')
          ..writeAsBytesSync(validator.wrapData(entry));
        file.renameSync('$shard$separator$key');
        sinceScan += length + 4;
      } on dartq_io.FileSystemException {
        // Upstream's store ignores a failed write too: the entry is a miss.
      }
    }
    replies.send([writes, keys]);
    if (sinceScan > cap ~/ 8 && size + sinceScan > cap) {
      size = _dartqEvict(store, cap);
      sinceScan = 0;
    }
  };
  replies.send(requests.sendPort);
}

/// Deletes the files under [store] least recently accessed first until
/// the rest is under [cap]; returns the size left.
int _dartqEvict(String store, int cap) {
  List<dartq_io.FileSystemEntity> entries;
  try {
    entries = dartq_io.Directory(store).listSync(recursive: true);
  } on dartq_io.FileSystemException {
    return 0;
  }
  var files = <(dartq_io.File, dartq_io.FileStat)>[];
  var size = 0;
  for (var entry in entries) {
    if (entry is! dartq_io.File) continue;
    var stat = entry.statSync();
    if (stat.type != dartq_io.FileSystemEntityType.file) continue;
    files.add((entry, stat));
    size += stat.size;
  }
  if (size < cap) return size;
  files.sort((a, b) => a.$2.accessed.compareTo(b.$2.accessed));
  for (var (file, stat) in files) {
    if (size < cap) break;
    try {
      file.deleteSync();
      size -= stat.size;
    } on dartq_io.FileSystemException {
      // Another process deleted it first.
    }
  }
  return size;
}
"#;
const PATCH_IMPORTS: &str = "import 'dart:io' as dartq_io;\nimport 'dart:isolate' as dartq_store_isolate;\nimport 'dart:typed_data' as dartq_store_typed;\nimport 'package:analyzer/src/dart/analysis/file_byte_store.dart';\n";
/// The result cache's hooks in the byte-store-patched text: each anchor,
/// the times it occurs, and its replacement. The rules run under the
/// input recorder with their requirements recorded (the begin and end
/// pair), plugins register and start under the recorder, and
/// `_analyzeLibrary` asks the cache.
const CACHE_HOOKS: &[(&str, usize, &str)] = &[
    (
        "    for (var configuration in analysisOptions.pluginConfigurations) {\n      runZonedGuarded(\n",
        1,
        "    var dartqRules = _dartqRulesBegin(libraryResult);\n    for (var configuration in analysisOptions.pluginConfigurations) {\n      dartq_io.IOOverrides.runWithIOOverrides(() => runZonedGuarded(\n",
    ),
    (
        "          print: (_, _, _, line) => _print(configuration.name, line),\n        ),\n      );\n    }\n",
        1,
        "          print: (_, _, _, line) => _print(configuration.name, line),\n        ),\n      ), _dartqInputs);\n    }\n    _dartqRulesEnd(libraryPath, libraryResult, dartqRules);\n",
    ),
    (
        "      plugin.register(registry);\n",
        2,
        "      dartq_io.IOOverrides.runWithIOOverrides(\n        () => plugin.register(registry),\n        _dartqInputs,\n      );\n",
    ),
    (
        "_plugins.map((p) => p.start())",
        1,
        "_plugins.map((p) => dartq_io.IOOverrides.runWithIOOverrides(p.start, _dartqInputs))",
    ),
    (
        "    var analysisErrorsByPath = await _computeAnalysisErrors(\n",
        1,
        "    var analysisErrorsByPath = await _dartqAnalysisErrors(\n",
    ),
    // A library the cache served has no fix or assist state
    // (`_recentState`): `edit.getFixes` / `edit.getAssists` record it
    // with upstream's own analysis first.
    (
        "    var recentState = _recentState[path];\n",
        2,
        "    var recentState = _recentState[path] ?? await _dartqRecentState(path);\n",
    ),
];
/// The code the hooks call, appended after the byte-store tail.
const CACHE_TAIL: &str = include_str!("result_cache.dart");
const CACHE_IMPORTS: &str = "import 'dart:convert' as dartq_convert;
import 'dart:math' as dartq_math;
import 'package:analyzer/file_system/physical_file_system.dart' as dartq_physical;
import 'package:analyzer/src/dart/analysis/driver.dart' as dartq_driver;
import 'package:analyzer/src/dart/analysis/driver_based_analysis_context.dart' as dartq_context;
import 'package:analyzer/src/dart/analysis/file_state.dart' as dartq_files;
import 'package:analyzer/src/dart/analysis/library_diagnostics.dart' as dartq_diagnostics;
import 'package:analyzer/src/fine/requirements.dart' as dartq_fine;
import 'package:analyzer/src/summary/api_signature.dart' as dartq_signature;
import 'package:analyzer/src/util/performance/operation_performance.dart' as dartq_performance;
import 'package:analyzer/src/workspace/pub.dart' as dartq_pub;
";
/// The settle hooks (0.3.26) in the byte-store-patched text, each
/// required exactly as often as listed: the scheduler's listener answers
/// markers, counts what it dispatches and tracks `_handleResolvedUnit`;
/// a new context collection and every change request report to the
/// settle; the rules run under the input recorder with their element
/// requirements recorded and each pushed result is recorded; plugins
/// register and start under the recorder; `_getResponse` answers
/// `dartq.settle`.
const SETTLE_HOOKS: &[(&str, usize, &str)] = &[
    (
        "    _eventsSubscription = contextCollection.scheduler.events.listen((event) {\n      if (event is ResolvedUnitResult) {\n        _handleResolvedUnit(event);\n",
        1,
        "    _eventsSubscription = contextCollection.scheduler.events.listen((event) {\n      if (event is _DartqMarker) {\n        event.reach();\n        return;\n      }\n      _dartqDispatched++;\n      if (event is ResolvedUnitResult) {\n        _dartqResolvedUnit(event);\n",
    ),
    (
        "  Future<void> _createContextCollection(List<String> includedPaths) async {\n",
        1,
        "  Future<void> _createContextCollection(List<String> includedPaths) async {\n    _dartqReset();\n",
    ),
    (
        "    if (_contextCollection case var contextCollection?) {\n      _filesBeingAnalyzed.clear();\n      _filesBeingResolved.clear();\n",
        1,
        "    if (_contextCollection case var contextCollection?) {\n      _dartqChanged(contextCollection, addedPaths, modifiedPaths, removedPaths);\n      _filesBeingAnalyzed.clear();\n      _filesBeingResolved.clear();\n",
    ),
    // The rule loop's head and its guarded call are two anchors: 0.3.27
    // declares a second visitor registry between them.
    (
        "    for (var configuration in configurations) {\n      // TODO(srawlins): Enable timing similar to what the linter package's\n      // `benchmark.dart` script does.\n",
        1,
        "    var dartqRules = _dartqRulesBegin(context);\n    for (var configuration in configurations) {\n      // TODO(srawlins): Enable timing similar to what the linter package's\n      // `benchmark.dart` script does.\n",
    ),
    (
        "      runZonedGuarded(\n        () => _computeDiagnosticsFromPlugin(\n",
        1,
        "      dartq_io.IOOverrides.runWithIOOverrides(() => runZonedGuarded(\n        () => _computeDiagnosticsFromPlugin(\n",
    ),
    (
        "          print: (_, _, _, line) => _print(configuration.name, line),\n        ),\n      );\n    }\n",
        1,
        "          print: (_, _, _, line) => _print(configuration.name, line),\n        ),\n      ), _dartqInputs);\n    }\n    _dartqRulesEnd(context, dartqRules);\n",
    ),
    (
        "        protocol.AnalysisErrorsParams(path, analysisErrors).toNotification(),\n      );\n    }\n  }\n",
        1,
        "        protocol.AnalysisErrorsParams(path, analysisErrors).toNotification(),\n      );\n    }\n    _dartqRecord(\n      analysisContext,\n      analysisOptions,\n      diagnosticsContext,\n      dartqRules,\n      analysisErrorsByPath,\n    );\n  }\n",
    ),
    (
        "      plugin.register(registry);\n",
        2,
        "      dartq_io.IOOverrides.runWithIOOverrides(\n        () => plugin.register(registry),\n        _dartqInputs,\n      );\n",
    ),
    (
        "_plugins.map((p) => p.start())",
        1,
        "_plugins.map((p) => dartq_io.IOOverrides.runWithIOOverrides(p.start, _dartqInputs))",
    ),
    (
        "      default:\n        // Anything else is unsupported.\n        result = null;\n",
        1,
        "      case 'dartq.settle':\n        await _dartqSettle();\n        result = _DartqSettleResult();\n\n      default:\n        // Anything else is unsupported.\n        result = null;\n",
    ),
];
/// The code the settle hooks call, appended after the byte-store tail,
/// followed by the input recorder the result cache's tail ends with.
const SETTLE_TAIL: &str = include_str!("settle.dart");
const SETTLE_IMPORTS: &str = "import 'dart:collection' as dartq_collection;
import 'dart:convert' as dartq_convert;
import 'dart:math' as dartq_math;
import 'dart:typed_data' as dartq_typed;
import 'package:analyzer/file_system/physical_file_system.dart' as dartq_physical;
import 'package:analyzer/src/dart/analysis/driver.dart' as dartq_driver;
import 'package:analyzer/src/dart/analysis/library_diagnostics.dart' as dartq_diagnostics;
import 'package:analyzer/src/dart/analysis/library_graph.dart' as dartq_graph;
import 'package:analyzer/src/fine/requirements.dart' as dartq_fine;
import 'package:analyzer/src/summary/api_signature.dart' as dartq_signature;
import 'package:analyzer/src/util/performance/operation_performance.dart' as dartq_performance;
import 'package:analyzer/src/workspace/pub.dart' as dartq_pub;
";
/// The result cache's hooks on a driver-based server, in the
/// settle-patched text, each required exactly as often as listed — all
/// of them, or the cache stays off while the barrier works alone:
/// `_handleErrorsResult` asks the cache before it resolves (the event a
/// fresh process gets for every analyzed file) and `_handleResolvedUnit`
/// before it resolves again (the driver resolved), a library the cache
/// served computes its fix and assist state on the first request that
/// needs it, a plugin fault stops the process storing, and a shutdown
/// waits for the store's writes.
const SETTLE_CACHE_HOOKS: &[(&str, usize, &str)] = &[
    (
        "        analysisContext.getAnalysisOptionsForFile(file) as AnalysisOptionsImpl;\n    if (_canUseParsedResult(analysisOptions, path)) {\n",
        1,
        "        analysisContext.getAnalysisOptionsForFile(file) as AnalysisOptionsImpl;\n    if (_dartqServe(analysisContext, path, analysisOptions)) return;\n    if (_canUseParsedResult(analysisOptions, path)) {\n",
    ),
    // The driver resolved the library itself (its bundle did not stand,
    // or a priority file): the cache asks before upstream resolves again.
    (
        "    _filesBeingAnalyzed[unitResult.path] = session;\n    try {\n",
        1,
        "    _filesBeingAnalyzed[unitResult.path] = session;\n    try {\n      if (_dartqServeResolved(analysisContext, unitResult.path)) return;\n",
    ),
    (
        "    var recentState = _recentState[path];\n",
        2,
        "    var recentState = _recentState[path] ?? await _dartqRecentState(path);\n",
    ),
    (
        "  void _zoneOnErrorHandler(Object error, StackTrace stackTrace) {\n",
        1,
        "  void _zoneOnErrorHandler(Object error, StackTrace stackTrace) {\n    _dartqFaulted = true;\n",
    ),
    // The stores run past the analysis and the file store writes in the
    // background: a shutdown lands every entry before it answers (the
    // process exits right after).
    (
        "          _plugins.map((p) => p.shutDown()).whereType<Future<Object?>>(),\n        );\n",
        1,
        "          _plugins.map((p) => p.shutDown()).whereType<Future<Object?>>(),\n        );\n        _dartqDrain();\n        await _dartqFileStore?.flush();\n",
    ),
];
/// Where the input recorder starts in the result cache's tail.
const INPUTS_MARK: &str = "/// The paths plugin code reached through dart:io";

/// The input recorder (`_DartqInputs`), shared by both tails.
pub(super) fn inputs_tail() -> &'static str {
    &CACHE_TAIL[CACHE_TAIL
        .find(INPUTS_MARK)
        .expect("the recorder is in the tail")..]
}

/// Identifiers whose use in plugin code is an input the host cannot
/// record — the environment, other processes, the network, the clock,
/// randomness — with whether a longer identifier ending in one counts
/// too (`RawSocket`, `ServerSocket`).
const UNOBSERVABLE: &[(&str, bool)] = &[
    ("Platform.environment", false),
    ("Process", false),
    ("Socket", true),
    ("DateTime.now", false),
    ("Random", false),
    ("Directory.current", false),
    ("stdin", false),
    ("Isolate.spawnUri", false),
    ("dart:ffi", false),
];
/// The artifact file saying whether its host serves the result cache:
/// `on`, or `off: <reason>`.
const RESULT_CACHE: &str = "result-cache";
/// The artifact file naming its completion barrier: `settle` for a host
/// that answers `dartq.settle`; absent for one whose responses are.
const BARRIER: &str = "barrier";
/// The byte-store environment variable the patch reads.
pub(crate) const BYTE_STORE_ENV: &str = "DARTQ_PLUGIN_BYTE_STORE";
/// The environment variable turning the patched host's result cache on.
pub(crate) const RESULT_CACHE_ENV: &str = "DARTQ_PLUGIN_RESULT_CACHE";
/// How long one `dart pub get` / `dart compile aot-snapshot` may run. Builds run
/// off the daemon's request path, so this bounds a hung step, not a wait.
const STEP_TIMEOUT: Duration = Duration::from_mins(5);
/// The file in an artifact naming the resolution it was built from.
const RESOLUTION: &str = "resolution";
/// The marker file whose mtime is an artifact's last use.
const USED: &str = "used";
/// How long an unused artifact (an old plugin source's build and byte
/// store) survives regardless of the cap.
const UNUSED_TTL: Duration = Duration::from_hours(24 * 14);
/// The plugin-host cache's default cap: a few artifacts with their byte
/// stores (each store evicts itself at 1 GiB).
pub const DEFAULT_CAP: u64 = 4 << 30;

/// `<cache>/dartq/plugin-host`.
pub(crate) fn hosts_root() -> PathBuf {
    crate::cache_root()
        .parent()
        .expect("the analyzer cache sits under the dartq cache")
        .join("plugin-host")
}

/// A build or host failure, by whether a retry can change it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The same inputs fail the same way: a compile error, an unverified
    /// pair, a plugin's own error.
    Fixed(String),
    /// A retry may pass: the network, a timeout, a killed or crashed
    /// process, the file system.
    Transient(String),
    /// The build outlived the start's wait; it lands in the background.
    Building,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fixed(reason) | Self::Transient(reason) => f.write_str(reason),
            Self::Building => f.write_str("the plugin host is still building"),
        }
    }
}

fn transient(error: impl std::fmt::Display) -> Failure {
    Failure::Transient(error.to_string())
}

/// The local packages a host is built from, with the stat stamp of
/// every file their key leg reads — the per-request check that a host
/// still matches its sources.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Inputs {
    packages: Vec<PathBuf>,
    stamp: Vec<(PathBuf, Option<Stat>)>,
}

impl Inputs {
    /// Whether an input file changed, appeared or vanished since the
    /// stamp: one stat per file plus the `lib/` listings.
    pub(crate) fn moved(&self) -> bool {
        stamp(&self.packages) != self.stamp
    }
}

/// The host key and the inputs it was computed from: the template and
/// patch, the SDK's version and revision, every plugin's name and
/// source, and each local package's content — the path plugins and the
/// local path dependencies they pull in (pubspec, overrides, `lib/**`),
/// each file by its path within its package: where the packages live is
/// no leg, so a copy of the same sources (another worktree) shares the
/// host. Diagnostics severities are not a leg: the host reads them from
/// the options file at run time. The stamp is taken before the content
/// is read, so an edit racing the hash moves the stamp too.
pub(crate) fn key(plan: &Plan, sdk: &Sdk) -> Result<(String, Inputs), String> {
    let mut hasher = blake3::Hasher::new();
    crate::add(&mut hasher, TEMPLATE.as_bytes());
    crate::add(&mut hasher, HOST_FORM.as_bytes());
    crate::add(&mut hasher, PATCH_WITH.as_bytes());
    crate::add(&mut hasher, PATCH_TAIL.as_bytes());
    for (anchor, count, with) in CACHE_HOOKS {
        crate::add(&mut hasher, anchor.as_bytes());
        crate::add(&mut hasher, &count.to_le_bytes());
        crate::add(&mut hasher, with.as_bytes());
    }
    crate::add(&mut hasher, CACHE_TAIL.as_bytes());
    crate::add(&mut hasher, CACHE_IMPORTS.as_bytes());
    for (anchor, count, with) in SETTLE_HOOKS {
        crate::add(&mut hasher, anchor.as_bytes());
        crate::add(&mut hasher, &count.to_le_bytes());
        crate::add(&mut hasher, with.as_bytes());
    }
    for (anchor, count, with) in SETTLE_CACHE_HOOKS {
        crate::add(&mut hasher, anchor.as_bytes());
        crate::add(&mut hasher, &count.to_le_bytes());
        crate::add(&mut hasher, with.as_bytes());
    }
    crate::add(&mut hasher, SETTLE_TAIL.as_bytes());
    crate::add(&mut hasher, SETTLE_IMPORTS.as_bytes());
    for (word, suffix) in UNOBSERVABLE {
        crate::add(&mut hasher, word.as_bytes());
        crate::add(&mut hasher, &[u8::from(*suffix)]);
    }
    for leg in ["version", "revision"] {
        let text = std::fs::read(sdk.root.join(leg)).unwrap_or_default();
        crate::add(&mut hasher, &text);
    }
    let mut packages = Vec::new();
    for plugin in &plan.plugins {
        crate::add(&mut hasher, plugin.name.as_bytes());
        match &plugin.source {
            Source::Version(constraint) => {
                crate::add(&mut hasher, b"version");
                crate::add(&mut hasher, constraint.as_bytes());
            }
            // The package's place is no leg: its content and the relative
            // layout its pubspecs name are, so worktrees of one repository
            // share a host, its byte store and its result cache.
            Source::Path(path) => {
                crate::add(&mut hasher, b"path");
                crate::add(&mut hasher, &(packages.len() as u64).to_le_bytes());
                local_packages(path, &mut packages)?;
            }
        }
    }
    let mut stamp = Vec::new();
    for (index, package) in packages.iter().enumerate() {
        let files = package_stamp(package);
        crate::add(&mut hasher, &(index as u64).to_le_bytes());
        crate::add(&mut hasher, &(files.len() as u64).to_le_bytes());
        // The files are read and hashed all at once, then folded in path
        // order.
        let hashes: Vec<Option<blake3::Hash>> = files
            .par_iter()
            .map(|(file, stat)| {
                stat.as_ref()
                    .and_then(|_| std::fs::read(file).ok())
                    .map(|bytes| blake3::hash(&bytes))
            })
            .collect();
        for ((file, _), hash) in files.iter().zip(&hashes) {
            let relative = file
                .strip_prefix(package)
                .expect("stamped under its package");
            crate::add(&mut hasher, relative.as_os_str().as_encoded_bytes());
            match hash {
                Some(hash) => crate::add(&mut hasher, hash.as_bytes()),
                None => crate::add(&mut hasher, b"absent"),
            }
        }
        stamp.extend(files);
    }
    let key = hex::encode(&hasher.finalize().as_bytes()[..16]);
    Ok((key, Inputs { packages, stamp }))
}

/// `package` and every local package its pubspec reaches through `path:`
/// dependencies or overrides, depth first, each once.
fn local_packages(package: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if out.iter().any(|seen| seen == package) {
        return Ok(());
    }
    out.push(package.to_path_buf());
    let pubspec = package.join("pubspec.yaml");
    let text = std::fs::read_to_string(&pubspec)
        .map_err(|error| format!("{}: {error}", pubspec.display()))?;
    let yaml: serde_yaml::Value =
        serde_yaml::from_str(&text).map_err(|error| format!("{}: {error}", pubspec.display()))?;
    for section in ["dependencies", "dependency_overrides"] {
        let Some(deps) = yaml.get(section).and_then(serde_yaml::Value::as_mapping) else {
            continue;
        };
        for dep in deps.values() {
            if let Some(path) = dep.get("path").and_then(serde_yaml::Value::as_str) {
                local_packages(&super::admit::normalize(&package.join(path)), out)?;
            }
        }
    }
    Ok(())
}

/// Every key file of `packages` with its stat (`None`: absent): each
/// package's pubspec, its overrides file and every file under `lib/`,
/// in path order.
fn stamp(packages: &[PathBuf]) -> Vec<(PathBuf, Option<Stat>)> {
    packages
        .iter()
        .flat_map(|package| package_stamp(package))
        .collect()
}

/// [`stamp`] of one package.
fn package_stamp(package: &Path) -> Vec<(PathBuf, Option<Stat>)> {
    let mut lib = Vec::new();
    list_files(&package.join("lib"), &mut lib);
    lib.sort();
    let files = [
        package.join("pubspec.yaml"),
        package.join("pubspec_overrides.yaml"),
    ];
    files
        .into_iter()
        .chain(lib)
        .map(|file| {
            let stat = crate::snapshot::stat(&file);
            (file, stat)
        })
        .collect()
}

pub(crate) fn list_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => list_files(&path, out),
            Ok(_) => out.push(path),
            Err(_) => {}
        }
    }
}

/// A built host: its directory under the cache root and its executable.
pub(crate) struct Artifact {
    /// `<key>-<lock>`.
    pub id: String,
    pub dir: PathBuf,
    pub exe: PathBuf,
}

impl Artifact {
    fn at(root: &Path, id: &str) -> Self {
        let dir = root.join(id);
        Self {
            id: id.to_owned(),
            exe: dir.join("bin").join("host.aot"),
            dir,
        }
    }

    /// Whether the artifact's host serves the per-library result cache:
    /// its build hooked it in and found no plugin input it cannot record.
    pub(crate) fn result_cache(&self) -> bool {
        self.verdict() == "on"
    }

    /// The build's `result-cache` verdict: `on`, or `off: <reason>`.
    pub(crate) fn verdict(&self) -> String {
        std::fs::read_to_string(self.dir.join(RESULT_CACHE)).map_or_else(
            |_| "off: the build recorded no verdict".to_owned(),
            |text| text.trim().to_owned(),
        )
    }

    /// Whether the artifact's host answers `dartq.settle` — the barrier
    /// its responses alone are not.
    pub(crate) fn settles(&self) -> bool {
        std::fs::read_to_string(self.dir.join(BARRIER)).is_ok_and(|text| text.trim() == "settle")
    }

    /// Whether the artifact landed and names the resolution its id does
    /// — a directory is only ever served for the lock it was built from.
    fn landed(&self) -> bool {
        let lock = self.id.rsplit_once('-').map(|(_, lock)| lock);
        self.exe.is_file()
            && std::fs::read_to_string(self.dir.join(RESOLUTION))
                .is_ok_and(|text| Some(text.trim()) == lock)
    }
}

/// The result cache verdict of artifact `id` once it landed; `None`
/// before (or after a collection).
pub(crate) fn landed_verdict(root: &Path, id: &str) -> Option<String> {
    let artifact = Artifact::at(root, id);
    artifact.landed().then(|| artifact.verdict())
}

/// The artifact id of `key` under the pub cache as it is now: `None`
/// when no resolution of `key` saw this pub cache.
pub(crate) fn resolved(root: &Path, key: &str) -> Option<String> {
    let text = std::fs::read_to_string(root.join(format!("{key}.resolved"))).ok()?;
    let (lock, cache) = text.split_once('\n')?;
    (cache.trim_end() == pub_cache_stamp()).then(|| format!("{key}-{lock}"))
}

/// Whether `key`'s host is built for the pub cache as it is now.
pub(crate) fn ready(root: &Path, key: &str) -> bool {
    resolved(root, key).is_some_and(|id| Artifact::at(root, &id).landed())
}

/// The pub cache's change stamp: the mtimes of its hosted-source and git
/// directories — every version `pub` fetches lands in one of them.
pub(crate) fn pub_cache_stamp() -> String {
    let Some(cache) = crate::snapshot::pub_cache() else {
        return String::new();
    };
    let hosted = cache.join("hosted");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&hosted)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    dirs.sort();
    dirs.push(hosted);
    dirs.push(cache.join("git"));
    let mut hasher = blake3::Hasher::new();
    for dir in dirs {
        let mtime = std::fs::metadata(&dir)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_nanos());
        crate::add(&mut hasher, dir.as_os_str().as_encoded_bytes());
        crate::add(&mut hasher, &mtime.to_le_bytes());
    }
    hex::encode(&hasher.finalize().as_bytes()[..8])
}

/// The built host of `key`, building it first when no earlier run did.
/// One builder per key machine-wide (`<key>.lock`); the build lands by an
/// atomic rename, so a reader never sees a half-built directory. A
/// [`Failure::Fixed`] build leaves `<id>.failed` with the reason — the
/// same resolution never pays the build twice; transient failures leave
/// nothing behind.
pub(crate) fn ensure(root: &Path, plan: &Plan, sdk: &Sdk, key: &str) -> Result<Artifact, Failure> {
    if let Some(found) = known(root, key)? {
        return Ok(found);
    }
    std::fs::create_dir_all(root)
        .map_err(|error| transient(format!("{}: {error}", root.display())))?;
    let lock = File::create(root.join(format!("{key}.lock")))
        .and_then(Flock::lock)
        .map_err(|error| transient(format!("the host build lock: {error}")))?;
    if let Some(found) = known(root, key)? {
        return Ok(found);
    }
    let tmp = root.join(format!("{key}.tmp.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let built = build(root, plan, sdk, key, &tmp);
    let _ = std::fs::remove_dir_all(&tmp);
    drop(lock);
    let artifact = built?;
    touch(&artifact.dir);
    gc(root, DEFAULT_CAP, Some(&artifact.id));
    Ok(artifact)
}

/// The landed artifact of `key`'s current resolution, or its recorded
/// fixed failure; `Ok(None)` when it must be built (or resolved).
fn known(root: &Path, key: &str) -> Result<Option<Artifact>, Failure> {
    let Some(id) = resolved(root, key) else {
        return Ok(None);
    };
    let artifact = Artifact::at(root, &id);
    if artifact.landed() {
        return Ok(Some(artifact));
    }
    match failed_id(root, &id) {
        Some(reason) => Err(Failure::Fixed(reason)),
        None => Ok(None),
    }
}

/// Resolves, then builds into `tmp` and lands as `<key>-<lock>` — unless
/// that resolution is already built (or failed for good).
fn build(root: &Path, plan: &Plan, sdk: &Sdk, key: &str, tmp: &Path) -> Result<Artifact, Failure> {
    let bin = tmp.join("bin");
    std::fs::create_dir_all(&bin)
        .map_err(|error| transient(format!("{}: {error}", bin.display())))?;
    let pubspec = pubspec(plan);
    write(&tmp.join("pubspec.yaml"), &pubspec)?;
    write(&bin.join("host.dart"), &entrypoint(plan))?;
    // The pub cache as the resolution saw it: read first, so a fetch
    // racing the solve leaves a stale stamp, never a wrong one.
    let cache = pub_cache_stamp();
    pub_get(sdk, tmp)?;
    let lock_text = std::fs::read_to_string(tmp.join("pubspec.lock"))
        .map_err(|error| transient(format!("pubspec.lock: {error}")))?;
    let lock = hex::encode(&blake3::hash(lock_text.as_bytes()).as_bytes()[..8]);
    write(
        &root.join(format!("{key}.resolved")),
        &format!("{lock}\n{cache}\n"),
    )?;
    let id = format!("{key}-{lock}");
    let artifact = Artifact::at(root, &id);
    if artifact.landed() {
        return Ok(artifact);
    }
    if let Some(reason) = failed_id(root, &id) {
        return Err(Failure::Fixed(reason));
    }
    match compile(plan, sdk, tmp, &pubspec, &lock_text) {
        Ok(()) => {}
        Err(Failure::Fixed(reason)) => {
            let _ = std::fs::write(root.join(format!("{id}.failed")), &reason);
            return Err(Failure::Fixed(reason));
        }
        Err(failure) => return Err(failure),
    }
    write(&tmp.join(RESOLUTION), &lock)?;
    std::fs::rename(tmp, &artifact.dir)
        .map_err(|error| transient(format!("landing the host build: {error}")))?;
    Ok(artifact)
}

/// The resolved package's verification, the patched override, the
/// result cache's verdict and the AOT compile.
fn compile(plan: &Plan, sdk: &Sdk, dir: &Path, pubspec: &str, lock: &str) -> Result<(), Failure> {
    let version = locked_version(lock, "analysis_server_plugin")
        .ok_or_else(|| Failure::Fixed("pubspec.lock names no analysis_server_plugin".into()))?;
    let sdk_version = sdk.version.to_string();
    let Some(&(_, _, hooks)) = VERIFIED
        .iter()
        .find(|(line, asp, _)| sdk_version.starts_with(line) && version == *asp)
    else {
        return Err(Failure::Fixed(format!(
            "analysis_server_plugin {version} on Dart {sdk_version} is not a verified pair"
        )));
    };
    let config = dir.join(".dart_tool").join("package_config.json");
    let (asp, _) = super::package_root(&config, "analysis_server_plugin")
        .ok_or_else(|| transient("the package config names no analysis_server_plugin"))?;
    let copy = dir.join("asp");
    copy_package(&asp, &copy)?;
    let server = copy.join("lib").join("src").join("plugin_server.dart");
    let verdict = match hooks {
        Hooks::Cache => {
            patch(&server)?;
            verdict(true, || unobservable(plan, &config))
        }
        Hooks::Settle => {
            let cache = patch_settle(&server)?;
            write(&dir.join(BARRIER), "settle\n")?;
            verdict(cache, || unobservable(plan, &config))
        }
    };
    write(&dir.join(RESULT_CACHE), &format!("{verdict}\n"))?;
    write(
        &dir.join("pubspec.yaml"),
        &format!("{pubspec}\ndependency_overrides:\n  analysis_server_plugin:\n    path: asp\n"),
    )?;
    pub_get(sdk, dir)?;
    let mut compile = dart(sdk);
    compile
        .args([
            "compile",
            "aot-snapshot",
            "bin/host.dart",
            "-o",
            "bin/host.aot",
        ])
        .current_dir(dir);
    run(compile, "dart compile aot-snapshot", dir)
}

/// The `result-cache` verdict: `on`, or `off: <reason>` — its hooks'
/// anchors moved, or plugin code names an input the host cannot record.
fn verdict(hooked: bool, unobservable: impl FnOnce() -> Option<String>) -> String {
    if !hooked {
        return "off: the result cache's anchors moved".to_owned();
    }
    match unobservable() {
        Some(reason) => format!("off: {reason}"),
        None => "on".to_owned(),
    }
}

/// Whether `version` is on an SDK line some verified pair covers — the
/// pre-build half of the check (the resolved `analysis_server_plugin` is
/// the post-resolution half).
pub(crate) fn verified_sdk(version: &str) -> bool {
    VERIFIED
        .iter()
        .any(|(line, _, _)| version.starts_with(line))
}

/// Whether the plugin isolate `dart analyze` runs on `version`'s line
/// builds its collection over the context roots, not the targets (0.3.14:
/// [`crate::sidecar::admit::rooted_rows_unproven`]).
pub(crate) fn rooted_collection(version: &str) -> bool {
    VERIFIED
        .iter()
        .any(|(line, _, hooks)| version.starts_with(line) && *hooks == Hooks::Cache)
}

/// Takes `artifact`'s in-use lock (shared) for a host's life and marks
/// it used: [`gc`] never deletes an artifact a host holds. `Err` when a
/// collection took the artifact first.
pub(crate) fn hold(root: &Path, artifact: &Artifact) -> Result<Flock, Failure> {
    let lock = File::create(root.join(format!("{}.lock", artifact.id)))
        .and_then(Flock::lock_shared)
        .map_err(|error| transient(format!("the host use lock: {error}")))?;
    if !artifact.exe.is_file() {
        return Err(transient("the host build was collected"));
    }
    touch(&artifact.dir);
    Ok(lock)
}

/// Marks an artifact used now — the collection's clock.
fn touch(dir: &Path) {
    let _ = std::fs::write(dir.join(USED), b"");
}

/// The recorded fixed failure of `key`'s current resolution, if any.
pub(crate) fn failed(root: &Path, key: &str) -> Option<String> {
    failed_id(root, &resolved(root, key)?)
}

fn failed_id(root: &Path, id: &str) -> Option<String> {
    std::fs::read_to_string(root.join(format!("{id}.failed"))).ok()
}

/// One collection's figures.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Artifacts on disk before the pass.
    pub entries_before: u64,
    /// Artifacts the pass deleted.
    pub entries_evicted: u64,
    /// Bytes the pass reclaimed: artifacts, their byte stores and dead
    /// build directories.
    pub bytes_freed: u64,
}

/// The artifacts under `root` and the bytes the directory holds — build
/// directories, byte stores and markers. Read-only.
pub fn usage(root: &Path) -> (u64, u64) {
    let entries = artifacts(root).len() as u64;
    (entries, tree_bytes(root))
}

/// One collection over `root`: dead build directories (their key's build
/// lock free) go, then artifacts unused for [`UNUSED_TTL`], then the
/// least recently used until the directory fits `cap`. An artifact a
/// host holds ([`hold`]) or `keep` names is never deleted; markers of
/// long-gone artifacts go with the TTL.
pub fn gc(root: &Path, cap: u64, keep: Option<&str>) -> GcReport {
    let mut report = GcReport::default();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some((key, _)) = name.to_str().and_then(|name| name.split_once(".tmp.")) else {
            continue;
        };
        if let Some(_lock) = try_lock(&root.join(format!("{key}.lock"))) {
            let bytes = tree_bytes(&entry.path());
            if std::fs::remove_dir_all(entry.path()).is_ok() {
                report.bytes_freed += bytes;
            }
        }
    }
    let mut artifacts: Vec<(SystemTime, u64, String)> = artifacts(root)
        .into_iter()
        .map(|id| {
            let dir = root.join(&id);
            let used = std::fs::metadata(dir.join(USED))
                .or_else(|_| std::fs::metadata(&dir))
                .and_then(|meta| meta.modified())
                .unwrap_or(UNIX_EPOCH);
            (used, tree_bytes(&dir), id)
        })
        .collect();
    report.entries_before = artifacts.len() as u64;
    artifacts.sort();
    // The artifacts' figures and the rest of the directory: each byte
    // store is walked once (180,000 files on a 23,000-library workspace).
    let rest: u64 = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let artifact = entry.file_type().is_ok_and(|kind| kind.is_dir())
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| !name.contains('.'));
            !artifact
        })
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => tree_bytes(&entry.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum();
    let mut total = rest + artifacts.iter().map(|(_, bytes, _)| bytes).sum::<u64>();
    for (used, bytes, id) in artifacts {
        let expired = used.elapsed().is_ok_and(|age| age > UNUSED_TTL);
        if !expired && total <= cap {
            break;
        }
        if keep == Some(id.as_str()) {
            continue;
        }
        let Some(_lock) = try_lock(&root.join(format!("{id}.lock"))) else {
            continue;
        };
        if std::fs::remove_dir_all(root.join(&id)).is_ok() {
            total = total.saturating_sub(bytes);
            report.entries_evicted += 1;
            report.bytes_freed += bytes;
        }
    }
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        let stem = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        let marker = matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("failed" | "resolved" | "lock")
        );
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age > UNUSED_TTL));
        if marker && old && !root.join(stem).exists() && try_lock(&path).is_some() {
            let _ = std::fs::remove_file(&path);
        }
    }
    report
}

/// The artifact directory names under `root`: no dot in them.
fn artifacts(root: &Path) -> Vec<String> {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.contains('.'))
        .collect()
}

/// The lock at `path`, taken exclusively without waiting.
fn try_lock(path: &Path) -> Option<Flock> {
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    Flock::try_lock(lock).ok()?
}

/// The bytes of the files under `dir`; symlinks are not followed.
fn tree_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => tree_bytes(&entry.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}

/// The entrypoint package's pubspec — upstream plugin manager's shape.
fn pubspec(plan: &Plan) -> String {
    let mut out = String::from(
        "name: plugin_entrypoint\nversion: 0.0.1\nenvironment:\n  sdk: ^3.6.0\ndependencies:\n  analysis_server_plugin: ^0.3.8\n",
    );
    for plugin in &plan.plugins {
        match &plugin.source {
            Source::Version(constraint) => {
                out.push_str(&format!("  {}: {}\n", plugin.name, yaml_scalar(constraint)));
            }
            Source::Path(path) => out.push_str(&format!(
                "  {}:\n    path: {}\n",
                plugin.name,
                yaml_scalar(&path.display().to_string())
            )),
        }
    }
    out
}

/// A double-quoted YAML scalar: JSON's string escaping is valid YAML.
fn yaml_scalar(text: &str) -> String {
    serde_json::to_string(text).expect("a string serializes")
}

/// `host.dart` with the plugins' imports and map entries filled in.
fn entrypoint(plan: &Plan) -> String {
    let mut imports = String::new();
    let mut entries = String::new();
    for (index, plugin) in plan.plugins.iter().enumerate() {
        imports.push_str(&format!(
            "import 'package:{}/main.dart' as p{index};\n",
            plugin.name
        ));
        entries.push_str(&format!(
            "          {}: p{index}.plugin,\n",
            serde_json::to_string(&plugin.name).expect("a string serializes")
        ));
    }
    TEMPLATE
        .replace("// @imports\n", &imports)
        .replace("          // @plugins\n", &entries)
}

/// The resolved version of `package` in a `pubspec.lock`.
fn locked_version(lock: &str, package: &str) -> Option<String> {
    let lock: serde_yaml::Value = serde_yaml::from_str(lock).ok()?;
    Some(
        lock.get("packages")?
            .get(package)?
            .get("version")?
            .as_str()?
            .to_owned(),
    )
}

/// Copies the package's `pubspec.yaml` and `lib/` — all a path override
/// reads.
fn copy_package(from: &Path, to: &Path) -> Result<(), Failure> {
    let mut files = Vec::new();
    list_files(&from.join("lib"), &mut files);
    files.push(from.join("pubspec.yaml"));
    for file in files {
        let target = to.join(file.strip_prefix(from).expect("listed under the package"));
        std::fs::create_dir_all(target.parent().expect("a file has a parent"))
            .and_then(|()| std::fs::copy(&file, &target).map(drop))
            .map_err(|error| transient(format!("copying {}: {error}", file.display())))?;
    }
    Ok(())
}

/// The byte-store patch and every result-cache hook, or a fixed failure:
/// a long-lived 0.3.14 host needs the hooks to record the files its
/// plugins read and to clear a part no library includes anymore, which
/// upstream's server (built for a process per analysis) does neither of.
fn patch(file: &Path) -> Result<(), Failure> {
    let text = std::fs::read_to_string(file)
        .map_err(|error| transient(format!("{}: {error}", file.display())))?;
    let patched =
        patched(&text).ok_or_else(|| Failure::Fixed("the result cache's anchors moved".into()))?;
    write(file, &patched)
}

/// [`patch`]'s text: `None` unless every anchor occurs exactly as often
/// as listed.
fn patched(text: &str) -> Option<String> {
    let anchored = text.matches(PATCH_ANCHOR).count() == 1
        && text.matches(PATCH_IMPORT_ANCHOR).count() == 1
        && CACHE_HOOKS
            .iter()
            .all(|(anchor, count, _)| text.matches(anchor).count() == *count);
    if !anchored {
        return None;
    }
    let mut text = text.replace(PATCH_ANCHOR, PATCH_WITH);
    for (anchor, _, with) in CACHE_HOOKS {
        text = text.replace(anchor, with);
    }
    let text = text.replace(
        PATCH_IMPORT_ANCHOR,
        &format!("{PATCH_IMPORT_ANCHOR}{PATCH_IMPORTS}{CACHE_IMPORTS}"),
    );
    Some(format!("{text}{PATCH_TAIL}{CACHE_TAIL}"))
}

/// The byte-store patch and every settle hook, or a fixed failure: a
/// driver-based host without its barrier cannot answer. `Ok(true)` when
/// the result cache's hooks went in too.
fn patch_settle(file: &Path) -> Result<bool, Failure> {
    let text = std::fs::read_to_string(file)
        .map_err(|error| transient(format!("{}: {error}", file.display())))?;
    let (patched, cache) = patched_settle(&text)
        .ok_or_else(|| Failure::Fixed("the settle hooks' anchors moved".into()))?;
    write(file, &patched)?;
    Ok(cache)
}

/// [`patch_settle`]'s text, with whether the result cache's hooks went
/// in: `None` when a settle anchor does not occur exactly as often as
/// listed; the cache's go in only when all of theirs do (the barrier
/// never depends on them).
fn patched_settle(text: &str) -> Option<(String, bool)> {
    let holds = |hooks: &[(&str, usize, &str)], text: &str| {
        hooks
            .iter()
            .all(|(anchor, count, _)| text.matches(anchor).count() == *count)
    };
    let anchored = text.matches(PATCH_ANCHOR).count() == 1
        && text.matches(PATCH_IMPORT_ANCHOR).count() == 1
        && holds(SETTLE_HOOKS, text);
    if !anchored {
        return None;
    }
    let mut text = text.replace(PATCH_ANCHOR, PATCH_WITH);
    for (anchor, _, with) in SETTLE_HOOKS {
        text = text.replace(anchor, with);
    }
    let cache = holds(SETTLE_CACHE_HOOKS, &text);
    if cache {
        for (anchor, _, with) in SETTLE_CACHE_HOOKS {
            text = text.replace(anchor, with);
        }
    }
    let text = text.replace(
        PATCH_IMPORT_ANCHOR,
        &format!("{PATCH_IMPORT_ANCHOR}{PATCH_IMPORTS}{SETTLE_IMPORTS}"),
    );
    Some((
        format!("{text}{PATCH_TAIL}{SETTLE_TAIL}\n{}", inputs_tail()),
        cache,
    ))
}

/// Why the result cache stays off for `plan`'s plugins: the first
/// [`UNOBSERVABLE`] identifier their code names — each plugin package
/// as `config` resolved it and every local package a path plugin pulls
/// in, `lib/` only. Comments and strings count: a false alarm only
/// costs the cache.
fn unobservable(plan: &Plan, config: &Path) -> Option<String> {
    let mut packages = Vec::new();
    for plugin in &plan.plugins {
        match &plugin.source {
            Source::Path(path) => {
                if let Err(reason) = local_packages(path, &mut packages) {
                    return Some(reason);
                }
            }
            Source::Version(_) => match super::package_root(config, &plugin.name) {
                Some((root, _)) => packages.push(root),
                None => return Some(format!("{} has no resolved root", plugin.name)),
            },
        }
    }
    // Every other package the plugins pull in runs inside their rules
    // too — but the analyzer's own: what `analysis_server_plugin`
    // depends on is the analysis itself, pinned by the lock and keyed by
    // the host, whose inputs the analyzer's own caches already assume
    // deterministic.
    match helper_packages(config) {
        Ok(helpers) => {
            for name in helpers {
                if plan.plugins.iter().any(|plugin| plugin.name == name) {
                    continue;
                }
                match super::package_root(config, &name) {
                    Some((root, _)) if !packages.contains(&root) => packages.push(root),
                    Some(_) => {}
                    None => return Some(format!("{name} has no resolved root")),
                }
            }
        }
        Err(reason) => return Some(reason),
    }
    for package in packages {
        let mut files = Vec::new();
        list_files(&package.join("lib"), &mut files);
        files.sort();
        for file in files
            .iter()
            .filter(|file| file.extension().is_some_and(|ext| ext == "dart"))
        {
            let text = std::fs::read_to_string(file).unwrap_or_default();
            if let Some(word) = UNOBSERVABLE
                .iter()
                .find(|(word, suffix)| names(&text, word, *suffix))
            {
                return Some(format!("{} uses {}", file.display(), word.0));
            }
        }
    }
    None
}

/// The resolved packages outside `analysis_server_plugin`'s own
/// dependency closure and the entrypoint, from pub's package graph beside
/// `config` (`.dart_tool/package_graph.json`). No graph: no way to tell,
/// so the cache stays off.
fn helper_packages(config: &Path) -> Result<Vec<String>, String> {
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Graph {
        roots: Vec<String>,
        packages: Vec<Node>,
    }
    #[derive(Deserialize)]
    struct Node {
        name: String,
        #[serde(default)]
        dependencies: Vec<String>,
    }
    let path = config.with_file_name("package_graph.json");
    let graph: Graph = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| format!("no readable package graph at {}", path.display()))?;
    let edges: rustc_hash::FxHashMap<&str, &[String]> = graph
        .packages
        .iter()
        .map(|node| (node.name.as_str(), node.dependencies.as_slice()))
        .collect();
    let mut analyzer = rustc_hash::FxHashSet::default();
    let mut pending = vec!["analysis_server_plugin"];
    while let Some(name) = pending.pop() {
        if analyzer.insert(name) {
            pending.extend(
                edges
                    .get(name)
                    .into_iter()
                    .flat_map(|deps| deps.iter().map(String::as_str)),
            );
        }
    }
    Ok(graph
        .packages
        .iter()
        .map(|node| node.name.as_str())
        .filter(|name| !analyzer.contains(name) && !graph.roots.iter().any(|root| root == name))
        .map(str::to_owned)
        .collect())
}

/// Whether `text` names `word` as an identifier (or, with `suffix`, as
/// the end of one).
fn names(text: &str, word: &str, suffix: bool) -> bool {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    text.match_indices(word).any(|(at, _)| {
        let before = text[..at].chars().next_back().is_none_or(|c| !ident(c));
        let after = text[at + word.len()..]
            .chars()
            .next()
            .is_none_or(|c| !ident(c));
        after && (suffix || before)
    })
}

fn write(path: &Path, text: &str) -> Result<(), Failure> {
    std::fs::write(path, text).map_err(|error| transient(format!("{}: {error}", path.display())))
}

/// The runtime a host runs under: the SDK's `dartaotruntime`.
pub(crate) fn runtime(sdk: &Sdk) -> PathBuf {
    sdk.root.join("bin").join("dartaotruntime")
}

/// A build step's `dart`, at the lowest CPU priority: a build runs
/// beside the analyses of the asks that arrive while it does, and gives
/// way to them.
fn dart(sdk: &Sdk) -> Command {
    let mut command = Command::new(sdk.root.join("bin").join("dart"));
    // SAFETY: setpriority(2) is a plain syscall, safe between fork and exec.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(&mut command, || {
            libc::setpriority(libc::PRIO_PROCESS, 0, 19);
            Ok(())
        });
    }
    command
}

/// `dart pub get`, offline first (the pub cache usually holds every
/// package already), online when the offline solve fails. A failure is
/// transient whatever pub says: an unreachable network and an
/// unsatisfiable solve look alike from here.
fn pub_get(sdk: &Sdk, dir: &Path) -> Result<(), Failure> {
    let mut offline = dart(sdk);
    offline.args(["pub", "get", "--offline"]).current_dir(dir);
    if run(offline, "dart pub get --offline", dir).is_ok() {
        return Ok(());
    }
    let mut online = dart(sdk);
    online.args(["pub", "get"]).current_dir(dir);
    run(online, "dart pub get", dir).map_err(transient)
}

/// Runs one build step to completion under [`STEP_TIMEOUT`], its output
/// appended to the build directory's `build.log`. A step that exits
/// non-zero is a [`Failure::Fixed`] carrying its output tail; one that
/// cannot start, times out or dies by a signal is transient.
fn run(mut command: Command, what: &str, dir: &Path) -> Result<(), Failure> {
    let log_path = dir.join("build.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| transient(format!("{what}: {error}")))?;
    let err = log
        .try_clone()
        .map_err(|error| transient(format!("{what}: {error}")))?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(err)
        .spawn()
        .map_err(|error| transient(format!("{what}: {error}")))?;
    let deadline = Instant::now() + STEP_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                dartq_toolchain::proc::kill_tree(child.id());
                let _ = child.wait();
                return Err(transient(format!("{what}: timed out")));
            }
            Err(error) => return Err(transient(format!("{what}: {error}"))),
        }
    };
    if status.success() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let tail: String = text.lines().rev().take(8).collect::<Vec<_>>().join(" | ");
    let reason = format!("{what} failed ({status}): {tail}");
    if status.code().is_some() {
        Err(Failure::Fixed(reason))
    } else {
        Err(Failure::Transient(reason))
    }
}

#[cfg(test)]
mod tests {
    use super::super::admit::Plugin;
    use super::*;

    fn plan(plugins: Vec<Plugin>) -> Plan {
        Plan {
            options: PathBuf::from("/w/analysis_options.yaml"),
            context: PathBuf::from("/w/analysis_options.yaml"),
            overlay: String::new(),
            plugins,
        }
    }

    fn sdk(root: &Path) -> Sdk {
        Sdk {
            root: root.to_path_buf(),
            version: crate::support::Version::parse("3.12.2").expect("version"),
        }
    }

    /// The key folds every build input and nothing else: the SDK's
    /// version and revision, each plugin's name and source, and a path
    /// plugin's content (its local path dependency's too) — while the
    /// options file's own text (severities live there) is no leg.
    #[test]
    fn the_host_key_folds_the_build_inputs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical");
        let sdk_root = root.join("sdk");
        std::fs::create_dir_all(&sdk_root).expect("mkdir");
        std::fs::write(sdk_root.join("version"), "3.12.2\n").expect("write");
        std::fs::write(sdk_root.join("revision"), "abc\n").expect("write");
        let lints = root.join("lints");
        let util = root.join("util");
        for (package, pubspec) in [
            (
                &lints,
                "name: lints\ndependencies:\n  util:\n    path: ../util\n",
            ),
            (&util, "name: util\n"),
        ] {
            std::fs::create_dir_all(package.join("lib/src")).expect("mkdir");
            std::fs::write(package.join("pubspec.yaml"), pubspec).expect("write");
            std::fs::write(package.join("lib/src/a.dart"), "var a;").expect("write");
        }
        let local = || Plugin {
            name: "lints".into(),
            source: Source::Path(lints.clone()),
        };
        let hosted = |constraint: &str| Plugin {
            name: "other_lint".into(),
            source: Source::Version(constraint.into()),
        };
        let sdk = sdk(&sdk_root);
        let key = |plugins| super::key(&plan(plugins), &sdk).expect("key").0;
        let base = key(vec![local(), hosted("3.1.4")]);
        assert_eq!(base.len(), 32);
        assert_eq!(base, key(vec![local(), hosted("3.1.4")]), "deterministic");
        let mut other_overlay = plan(vec![local(), hosted("3.1.4")]);
        other_overlay.overlay = "linter: {}".into();
        other_overlay.options = PathBuf::from("/elsewhere/analysis_options.yaml");
        assert_eq!(
            base,
            super::key(&other_overlay, &sdk).expect("key").0,
            "options text is no leg"
        );
        assert_ne!(base, key(vec![local(), hosted("3.1.5")]), "a constraint");
        assert_ne!(base, key(vec![local()]), "the plugin set");
        std::fs::write(lints.join("lib/src/a.dart"), "var b;").expect("write");
        let edited = key(vec![local(), hosted("3.1.4")]);
        assert_ne!(base, edited, "the plugin's own source");
        std::fs::write(util.join("lib/src/b.dart"), "var c;").expect("write");
        let dep_edited = key(vec![local(), hosted("3.1.4")]);
        assert_ne!(edited, dep_edited, "a local path dependency's source");
        std::fs::write(util.join("pubspec_overrides.yaml"), "x: 1\n").expect("write");
        let overridden = key(vec![local(), hosted("3.1.4")]);
        assert_ne!(dep_edited, overridden, "an overrides file appearing");
        // The same sources elsewhere — another worktree — are the same host.
        let copy = root.join("copy");
        for (from, to) in [(&lints, copy.join("lints")), (&util, copy.join("util"))] {
            let mut files = Vec::new();
            list_files(from, &mut files);
            for file in files {
                let target = to.join(file.strip_prefix(from).expect("under"));
                std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
                std::fs::copy(&file, &target).expect("copy");
            }
        }
        let moved = Plugin {
            name: "lints".into(),
            source: Source::Path(copy.join("lints")),
        };
        assert_eq!(
            overridden,
            key(vec![moved.clone(), hosted("3.1.4")]),
            "the packages' place"
        );
        std::fs::write(copy.join("util/lib/src/b.dart"), "var d;").expect("write");
        assert_ne!(
            overridden,
            key(vec![moved, hosted("3.1.4")]),
            "a copy's own content"
        );
        std::fs::write(sdk_root.join("revision"), "def\n").expect("write");
        assert_ne!(
            overridden,
            key(vec![local(), hosted("3.1.4")]),
            "the SDK revision"
        );
    }

    /// The stamp moves with every input file — an edit, a new file
    /// under `lib/`, a deletion, a path dependency's change — and stays
    /// for files outside the key legs.
    #[test]
    fn the_inputs_stamp_moves_with_every_key_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical");
        let lints = root.join("lints");
        let util = root.join("util");
        std::fs::create_dir_all(lints.join("lib")).expect("mkdir");
        std::fs::create_dir_all(util.join("lib")).expect("mkdir");
        std::fs::write(
            lints.join("pubspec.yaml"),
            "name: lints\ndependencies:\n  util:\n    path: ../util\n",
        )
        .expect("write");
        std::fs::write(lints.join("lib/main.dart"), "var a;").expect("write");
        std::fs::write(util.join("pubspec.yaml"), "name: util\n").expect("write");
        let sdk = sdk(&root);
        let plan = plan(vec![Plugin {
            name: "lints".into(),
            source: Source::Path(lints.clone()),
        }]);
        let inputs = || super::key(&plan, &sdk).expect("key").1;
        let stamp = inputs();
        assert!(!stamp.moved(), "nothing moved");
        std::fs::write(lints.join("README.md"), "x").expect("write");
        std::fs::create_dir_all(lints.join("test")).expect("mkdir");
        std::fs::write(lints.join("test/a_test.dart"), "x").expect("write");
        assert!(!stamp.moved(), "files outside the key legs");
        std::fs::write(lints.join("lib/main.dart"), "var ab;").expect("write");
        assert!(stamp.moved(), "an edit");
        let stamp = inputs();
        std::fs::write(util.join("lib/new.dart"), "x").expect("write");
        assert!(stamp.moved(), "a new file in a path dependency");
        let stamp = inputs();
        std::fs::remove_file(util.join("lib/new.dart")).expect("rm");
        assert!(stamp.moved(), "a deletion");
    }

    /// An artifact serves only the resolution its id names, and the
    /// recorded resolution of a key only stands for the pub cache it saw.
    #[test]
    fn artifacts_are_keyed_by_their_resolution() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let artifact = Artifact::at(root, "k-aaaa");
        std::fs::create_dir_all(artifact.exe.parent().expect("bin")).expect("mkdir");
        std::fs::write(&artifact.exe, b"").expect("write");
        assert!(!artifact.landed(), "no resolution recorded");
        std::fs::write(artifact.dir.join(RESOLUTION), "bbbb").expect("write");
        assert!(!artifact.landed(), "another resolution's build");
        std::fs::write(artifact.dir.join(RESOLUTION), "aaaa").expect("write");
        assert!(artifact.landed());

        assert_eq!(resolved(root, "k"), None);
        std::fs::write(
            root.join("k.resolved"),
            format!("aaaa\n{}\n", pub_cache_stamp()),
        )
        .expect("write");
        assert_eq!(resolved(root, "k").as_deref(), Some("k-aaaa"));
        assert!(ready(root, "k"));
        std::fs::write(root.join("k.resolved"), "aaaa\nother-cache\n").expect("write");
        assert_eq!(resolved(root, "k"), None, "the pub cache moved");
        assert!(!ready(root, "k"));
    }

    /// A step that exits non-zero fails for good; one that dies by a
    /// signal or cannot start may pass on a retry.
    #[test]
    fn build_steps_classify_their_failures() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut exits = Command::new("sh");
        exits.args(["-c", "echo boom; exit 3"]);
        let Err(Failure::Fixed(reason)) = run(exits, "step", dir.path()) else {
            panic!("a non-zero exit is fixed");
        };
        assert!(reason.contains("boom"), "{reason}");
        let mut killed = Command::new("sh");
        killed.args(["-c", "kill -9 $$"]);
        assert!(matches!(
            run(killed, "step", dir.path()),
            Err(Failure::Transient(_))
        ));
        let missing = Command::new(dir.path().join("no-such-tool"));
        assert!(matches!(
            run(missing, "step", dir.path()),
            Err(Failure::Transient(_))
        ));
    }

    fn artifact(root: &Path, id: &str, bytes: usize, age: Duration) {
        let dir = root.join(id);
        std::fs::create_dir_all(dir.join("byte-store")).expect("mkdir");
        std::fs::write(dir.join("byte-store/blob"), vec![0u8; bytes]).expect("write");
        std::fs::write(dir.join(USED), b"").expect("write");
        let at = SystemTime::now() - age;
        File::options()
            .write(true)
            .open(dir.join(USED))
            .and_then(|file| file.set_modified(at))
            .expect("age");
    }

    /// The collection: least recently used first down to the cap, byte
    /// stores counted, an artifact in use or kept never deleted, expired
    /// ones gone under the cap too, dead build directories swept.
    #[test]
    fn gc_evicts_least_recently_used_down_to_the_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let hour = Duration::from_hours(1);
        artifact(root, "a-1", 1000, hour * 5);
        artifact(root, "b-1", 1000, hour * 4);
        artifact(root, "c-1", 1000, hour * 3);
        artifact(root, "d-1", 1000, hour * 2);
        std::fs::create_dir_all(root.join("e.tmp.1")).expect("mkdir");
        std::fs::write(root.join("e.tmp.1/x"), vec![0u8; 100]).expect("write");
        let (entries, bytes) = usage(root);
        assert_eq!(entries, 4);
        assert_eq!(bytes, 4100);
        let held = Artifact::at(root, "a-1");
        std::fs::create_dir_all(held.exe.parent().expect("bin")).expect("mkdir");
        std::fs::write(&held.exe, b"").expect("write");
        let in_use = hold(root, &held).expect("hold");
        let report = gc(root, 2100, Some("b-1"));
        drop(in_use);
        assert_eq!(
            report,
            GcReport {
                entries_before: 4,
                entries_evicted: 2,
                bytes_freed: 2100,
            }
        );
        assert!(root.join("a-1").is_dir(), "in use");
        assert!(root.join("b-1").is_dir(), "kept");
        assert!(!root.join("c-1").exists() && !root.join("d-1").exists());
        assert!(!root.join("e.tmp.1").exists(), "a dead build directory");

        artifact(root, "f-1", 10, UNUSED_TTL + hour);
        let report = gc(root, u64::MAX, None);
        assert_eq!(report.entries_evicted, 1, "expired under the cap too");
        assert!(!root.join("f-1").exists());
    }

    #[test]
    fn the_generated_package_is_upstreams_shape() {
        let plan = plan(vec![
            Plugin {
                name: "demo_lints".into(),
                source: Source::Path(PathBuf::from("/w/tools/demo_lints")),
            },
            Plugin {
                name: "other_lint".into(),
                source: Source::Version("3.1.4".into()),
            },
        ]);
        assert_eq!(
            pubspec(&plan),
            "name: plugin_entrypoint\nversion: 0.0.1\nenvironment:\n  sdk: ^3.6.0\ndependencies:\n  analysis_server_plugin: ^0.3.8\n  demo_lints:\n    path: \"/w/tools/demo_lints\"\n  other_lint: \"3.1.4\"\n"
        );
        let main = entrypoint(&plan);
        assert!(main.contains("import 'package:demo_lints/main.dart' as p0;\n"));
        assert!(main.contains("import 'package:other_lint/main.dart' as p1;\n"));
        assert!(main.contains(
            "          \"demo_lints\": p0.plugin,\n          \"other_lint\": p1.plugin,\n"
        ));
        assert!(!main.contains("@plugins") && !main.contains("@imports"));
    }

    /// The 0.3.14 patch needs the byte store's anchors and every result
    /// cache hook's, each exactly as often as listed: one missing or
    /// doubled builds no host.
    #[test]
    fn the_cache_patch_needs_every_anchor() {
        let mut upstream = String::from(
            "import 'package:analyzer/src/dart/analysis/byte_store.dart';\nclass P {\n  late final ByteStore _byteStore = MemoryCachingByteStore(\n    NullByteStore(),\n    1024 * 1024 * 256,\n  );\n",
        );
        for (anchor, count, _) in CACHE_HOOKS {
            for _ in 0..*count {
                upstream.push_str(anchor);
            }
        }
        upstream.push_str("}\n");
        let out = patched(&upstream).expect("anchored");
        assert!(out.contains("    _dartqByteStore(),\n    1024 * 1024 * 256,"));
        assert!(out.contains("import 'dart:io' as dartq_io;"));
        for (anchor, _, with) in CACHE_HOOKS {
            assert!(out.contains(with), "{with}");
            assert!(!out.contains(anchor) || with.contains(anchor), "{anchor}");
        }
        assert!(
            out.contains("import 'package:analyzer/src/fine/requirements.dart' as dartq_fine;")
        );
        assert!(out.ends_with(&format!("{PATCH_TAIL}{CACHE_TAIL}")));
        assert_eq!(
            patched(&upstream.replace("NullByteStore(),", "Other(),")),
            None
        );
        for (anchor, _, _) in CACHE_HOOKS {
            assert_eq!(patched(&upstream.replacen(anchor, "", 1)), None, "{anchor}");
        }
        let doubled = format!("{upstream}{}", CACHE_HOOKS[0].0);
        assert_eq!(patched(&doubled), None, "an anchor twice");
    }

    /// Against the pub cache's `plugin_server.dart` of every verified
    /// 0.3.14-style version, when present: every anchor holds, and the
    /// rules run between the recorder's begin and end.
    #[test]
    fn the_cache_anchors_hold_on_every_verified_version() {
        let Some(cache) = crate::snapshot::pub_cache() else {
            return;
        };
        for (_, version, hooks) in VERIFIED {
            if *hooks != Hooks::Cache {
                continue;
            }
            let path = format!("analysis_server_plugin-{version}/lib/src/plugin_server.dart");
            let text = ["hosted/pub.dev", "hosted/pub.flutter-io.cn"]
                .iter()
                .find_map(|host| std::fs::read_to_string(cache.join(host).join(&path)).ok());
            let Some(text) = text else {
                eprintln!("skipped: no analysis_server_plugin {version} in the pub cache");
                continue;
            };
            let out = patched(&text).unwrap_or_else(|| panic!("every anchor holds on {version}"));
            let begin = out
                .find("var dartqRules = _dartqRulesBegin(libraryResult);")
                .expect("begin");
            let end = out
                .find("_dartqRulesEnd(libraryPath, libraryResult, dartqRules);")
                .expect("end");
            assert!(begin < end, "{version}");
            assert!(out[begin..end].contains("runZonedGuarded("), "{version}");
            assert!(
                out.contains("var analysisErrorsByPath = await _dartqAnalysisErrors("),
                "{version}"
            );
            assert!(
                patched_settle(&text).is_none(),
                "no settle barrier on {version}"
            );
        }
    }

    /// The settle patch needs every anchor exactly as often as listed —
    /// one missing or doubled leaves no host — and appends the barrier
    /// and the input recorder.
    #[test]
    fn the_settle_patch_needs_every_anchor() {
        let mut upstream = format!("{PATCH_IMPORT_ANCHOR}class P {{\n{PATCH_ANCHOR}\n");
        for (anchor, count, _) in SETTLE_HOOKS {
            for _ in 0..*count {
                upstream.push_str(anchor);
            }
        }
        let barrier_only = format!("{upstream}}}\n");
        for (anchor, count, _) in SETTLE_CACHE_HOOKS {
            for _ in 0..*count {
                upstream.push_str(anchor);
            }
        }
        upstream.push_str("}\n");
        let (out, cache) = patched_settle(&upstream).expect("anchored");
        assert!(cache, "every cache anchor holds");
        for (_, _, with) in SETTLE_HOOKS.iter().chain(SETTLE_CACHE_HOOKS) {
            assert!(out.contains(with), "{with}");
        }
        assert!(
            out.contains("import 'package:analyzer/src/fine/requirements.dart' as dartq_fine;")
        );
        assert!(out.contains("Future<void> _dartqSettle() async"));
        assert!(out.ends_with(inputs_tail()));
        assert!(inputs_tail().starts_with(INPUTS_MARK));
        for (anchor, _, _) in SETTLE_HOOKS {
            assert_eq!(
                patched_settle(&upstream.replacen(anchor, "", 1)),
                None,
                "{anchor}"
            );
        }
        assert_eq!(
            patched_settle(&format!("{upstream}{}", SETTLE_HOOKS[1].0)),
            None,
            "an anchor twice"
        );
        // A cache anchor missing or doubled: the barrier alone.
        let (out, cache) = patched_settle(&barrier_only).expect("the barrier anchors");
        assert!(!cache);
        assert!(!out.contains("_dartqServe(analysisContext"));
        assert!(out.ends_with(inputs_tail()));
        for (anchor, _, _) in SETTLE_CACHE_HOOKS {
            let (out, cache) =
                patched_settle(&upstream.replacen(anchor, "", 1)).expect("the barrier anchors");
            assert!(!cache, "{anchor}");
            for (_, _, with) in SETTLE_HOOKS {
                assert!(out.contains(with), "{with}");
            }
            for (_, _, with) in SETTLE_CACHE_HOOKS {
                assert!(!out.contains(with), "{with}");
            }
        }
        let doubled = format!("{upstream}{}", SETTLE_CACHE_HOOKS[0].0);
        assert!(
            !patched_settle(&doubled).expect("anchored").1,
            "a cache anchor twice"
        );
        assert_eq!(
            verdict(false, || None),
            "off: the result cache's anchors moved"
        );
        assert_eq!(
            verdict(true, || Some("x uses Random".into())),
            "off: x uses Random"
        );
        assert_eq!(verdict(true, || None), "on");
    }

    /// Against the pub cache's `plugin_server.dart` of every verified
    /// driver-based version, when present: every settle anchor and every
    /// result-cache anchor holds, the cache asks before upstream resolves,
    /// the patched text keeps every rule visitor inside the recorded span,
    /// and no 0.3.14 cache hook does (they have no place in the
    /// driver-based server).
    #[test]
    fn the_settle_anchors_hold_on_every_verified_driver_based_version() {
        let Some(cache) = crate::snapshot::pub_cache() else {
            return;
        };
        for (_, version, hooks) in VERIFIED {
            if *hooks != Hooks::Settle {
                continue;
            }
            let path = format!("analysis_server_plugin-{version}/lib/src/plugin_server.dart");
            let text = ["hosted/pub.dev", "hosted/pub.flutter-io.cn"]
                .iter()
                .find_map(|host| std::fs::read_to_string(cache.join(host).join(&path)).ok());
            let Some(text) = text else {
                eprintln!("skipped: no analysis_server_plugin {version} in the pub cache");
                continue;
            };
            let (out, cache) = patched_settle(&text)
                .unwrap_or_else(|| panic!("every settle anchor holds on {version}"));
            assert!(cache, "every result cache anchor holds on {version}");
            // The cache asks before upstream resolves: inside
            // `_handleErrorsResult`, ahead of `getResolvedUnit`.
            let errors = out
                .find("  void _handleErrorsResult(ErrorsResult event) {")
                .expect("_handleErrorsResult");
            let serve = out
                .find("    if (_dartqServe(analysisContext, path, analysisOptions)) return;")
                .expect("serve");
            let resolve = out[errors..]
                .find("analysisContext.driver.getResolvedUnit(path);")
                .expect("resolve")
                + errors;
            assert!(errors < serve && serve < resolve, "{version}");
            assert_eq!(
                out.matches("_recentState[path] ?? await _dartqRecentState(path);")
                    .count(),
                2,
                "{version}"
            );
            // The record sees what upstream pushed.
            assert!(
                out.contains("      analysisErrorsByPath,\n    );\n  }\n"),
                "{version}"
            );
            if let Ok(dump) = std::env::var("DARTQ_DUMP_SETTLE_PATCH") {
                std::fs::write(format!("{dump}.{version}"), &out).expect("dump");
            }
            // The rules run between the recorder's begin and end: every
            // visitor upstream runs is inside that span.
            let begin = out
                .find("var dartqRules = _dartqRulesBegin(context);")
                .expect("begin");
            let end = out
                .find("_dartqRulesEnd(context, dartqRules);")
                .expect("end");
            assert!(begin < end, "{version}");
            let rules = &out[begin..end];
            assert!(
                rules.contains("_computeDiagnosticsFromPlugin("),
                "{version}"
            );
            assert!(patched(&text).is_none(), "no 0.3.14 host on {version}");
        }
    }

    /// The scan finds an unobservable identifier as a whole word (or the
    /// end of one for sockets), not inside a longer name.
    #[test]
    fn the_scan_finds_unobservable_identifiers() {
        assert!(names(
            "final env = Platform.environment;",
            "Platform.environment",
            false
        ));
        assert!(names("Process.runSync('git', []);", "Process", false));
        assert!(!names("ProcessingInstruction x;", "Process", false));
        assert!(!names("void reProcess() {}", "Process", false));
        assert!(names("RawSocket.connect(h, 1);", "Socket", true));
        assert!(!names("Sockets", "Socket", true));
        assert!(names("var t = DateTime.now();", "DateTime.now", false));
        assert!(!names("RandomAccessFile f;", "Random", false));
        assert!(!names("'HttpClient.request' in a message", "Socket", true));

        let dir = tempfile::tempdir().expect("tempdir");
        let lints = dir.path().join("lints");
        std::fs::create_dir_all(lints.join("lib/src")).expect("mkdir");
        std::fs::write(lints.join("pubspec.yaml"), "name: lints\n").expect("write");
        std::fs::write(
            lints.join("lib/main.dart"),
            "import 'dart:io';\nvar f = File('x');\n",
        )
        .expect("write");
        let plan = plan(vec![Plugin {
            name: "lints".into(),
            source: Source::Path(lints.clone()),
        }]);
        let config = dir.path().join("package_config.json");
        assert!(
            unobservable(&plan, &config).is_some_and(|reason| reason.contains("package graph")),
            "no graph, no verdict"
        );
        // The analyzer's own dependency (`util`) may read the clock; a
        // helper only the plugin pulls in (`helper`) may not.
        let package = |name: &str, text: &str| {
            let root = dir.path().join(name);
            std::fs::create_dir_all(root.join("lib")).expect("mkdir");
            std::fs::write(root.join("lib/x.dart"), text).expect("write");
            root
        };
        let util = package("util", "var t = DateTime.now();\n");
        let helper = package("helper", "var n = 1;\n");
        std::fs::write(
            &config,
            serde_json::json!({"packages": [
                {"name": "util", "rootUri": format!("file://{}", util.display())},
                {"name": "helper", "rootUri": format!("file://{}", helper.display())},
            ]})
            .to_string(),
        )
        .expect("write");
        std::fs::write(
            dir.path().join("package_graph.json"),
            r#"{"roots": ["plugin_entrypoint"], "packages": [
                {"name": "plugin_entrypoint", "dependencies": ["analysis_server_plugin", "lints"]},
                {"name": "analysis_server_plugin", "dependencies": ["util"]},
                {"name": "util", "dependencies": []},
                {"name": "lints", "dependencies": ["helper"]},
                {"name": "helper", "dependencies": []}]}"#,
        )
        .expect("write");
        assert_eq!(
            unobservable(&plan, &config),
            None,
            "file reads are recorded; the analyzer's own packages are not the plugin's"
        );
        std::fs::write(helper.join("lib/x.dart"), "var r = Random();\n").expect("write");
        let reason = unobservable(&plan, &config).expect("a helper's randomness");
        assert!(reason.ends_with("x.dart uses Random"), "{reason}");
        std::fs::write(helper.join("lib/x.dart"), "var n = 1;\n").expect("write");
        std::fs::write(
            lints.join("lib/src/clock.dart"),
            "var t = DateTime.now();\n",
        )
        .expect("write");
        let reason = unobservable(&plan, &config).expect("the clock");
        assert!(reason.ends_with("clock.dart uses DateTime.now"), "{reason}");
    }
}
