//! The sidecar host's build: a content-addressed directory per plugin
//! set and resolution, shared by every worktree and daemon on the
//! machine.
//!
//! `<cache>/dartq/plugin-host/<key>-<lock>/` holds the generated
//! entrypoint package and its AOT executable. `<key>` hashes the build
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
//! around the rules and `_analyzeLibrary`. An absent byte-store anchor
//! leaves the copy unpatched — the host is then upstream's byte for byte,
//! only hungrier; an absent hook anchor leaves the cache out. The build
//! records in `result-cache` whether the host may serve it: not when
//! plugin code names an input the host cannot record ([`UNOBSERVABLE`]).
//!
//! Locks: `<key>.lock` (exclusive) serializes a key's builders
//! machine-wide; `<id>.lock` is held shared by every running host of an
//! artifact and taken exclusively by [`gc`] before it deletes one.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::admit::{Plan, Source};
use crate::snapshot::Stat;
use crate::support::Sdk;

/// The entrypoint template; its bytes are a key leg, so an edit rebuilds.
const TEMPLATE: &str = include_str!("host.dart");
/// The `analysis_server_plugin` versions whose `PluginServer` the
/// sidecar was proven against, per SDK minor line.
const VERIFIED: &[(&str, &str)] = &[("3.12.", "0.3.14")];
/// The patch: the anchor and its replacement in
/// `lib/src/plugin_server.dart`, plus the import the replacement needs.
const PATCH_ANCHOR: &str = "    NullByteStore(),\n    1024 * 1024 * 256,";
const PATCH_WITH: &str = "    _dartqByteStore(),\n    1024 * 1024 * 256,";
const PATCH_IMPORT_ANCHOR: &str = "import 'package:analyzer/src/dart/analysis/byte_store.dart';\n";
const PATCH_TAIL: &str = "
// dartq: the plugin process's byte store, a file store when the host
// names one (DARTQ_PLUGIN_BYTE_STORE), upstream's null store otherwise.
ByteStore _dartqByteStore() {
  var path = dartq_io.Platform.environment['DARTQ_PLUGIN_BYTE_STORE'];
  if (path == null) return NullByteStore();
  return EvictingFileByteStore(path, 1024 * 1024 * 1024);
}
";
const PATCH_IMPORTS: &str = "import 'dart:io' as dartq_io;\nimport 'package:analyzer/src/dart/analysis/file_byte_store.dart';\n";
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
];
/// The artifact file saying whether its host serves the result cache:
/// `on`, or `off: <reason>`.
const RESULT_CACHE: &str = "result-cache";
/// The byte-store environment variable the patch reads.
pub(crate) const BYTE_STORE_ENV: &str = "DARTQ_PLUGIN_BYTE_STORE";
/// The environment variable turning the patched host's result cache on.
pub(crate) const RESULT_CACHE_ENV: &str = "DARTQ_PLUGIN_RESULT_CACHE";
/// How long one `dart pub get` / `dart compile exe` may run. Builds run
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
#[derive(Clone, Debug, PartialEq, Eq)]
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
/// local path dependencies they pull in (pubspec, overrides, `lib/**`).
/// Diagnostics severities are not a leg: the host reads them from the
/// options file at run time. The stamp is taken before the content is
/// read, so an edit racing the hash moves the stamp too.
pub(crate) fn key(plan: &Plan, sdk: &Sdk) -> Result<(String, Inputs), String> {
    let mut hasher = blake3::Hasher::new();
    crate::add(&mut hasher, TEMPLATE.as_bytes());
    crate::add(&mut hasher, PATCH_WITH.as_bytes());
    crate::add(&mut hasher, PATCH_TAIL.as_bytes());
    for (anchor, count, with) in CACHE_HOOKS {
        crate::add(&mut hasher, anchor.as_bytes());
        crate::add(&mut hasher, &count.to_le_bytes());
        crate::add(&mut hasher, with.as_bytes());
    }
    crate::add(&mut hasher, CACHE_TAIL.as_bytes());
    crate::add(&mut hasher, CACHE_IMPORTS.as_bytes());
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
            Source::Path(path) => {
                crate::add(&mut hasher, b"path");
                crate::add(&mut hasher, path.as_os_str().as_encoded_bytes());
                local_packages(path, &mut packages)?;
            }
        }
    }
    let stamp = stamp(&packages);
    for (file, stat) in &stamp {
        crate::add(&mut hasher, file.as_os_str().as_encoded_bytes());
        match stat.and_then(|_| std::fs::read(file).ok()) {
            Some(bytes) => crate::add(&mut hasher, blake3::hash(&bytes).as_bytes()),
            None => crate::add(&mut hasher, b"absent"),
        }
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
    let mut out = Vec::new();
    for package in packages {
        let mut lib = Vec::new();
        list_files(&package.join("lib"), &mut lib);
        lib.sort();
        let files = [
            package.join("pubspec.yaml"),
            package.join("pubspec_overrides.yaml"),
        ];
        for file in files.into_iter().chain(lib) {
            let stat = crate::snapshot::stat(&file);
            out.push((file, stat));
        }
    }
    out
}

fn list_files(dir: &Path, out: &mut Vec<PathBuf>) {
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
            exe: dir.join("bin").join("host"),
            dir,
        }
    }

    /// Whether the artifact's host serves the per-library result cache:
    /// its build hooked it in and found no plugin input it cannot record.
    pub(crate) fn result_cache(&self) -> bool {
        std::fs::read_to_string(self.dir.join(RESULT_CACHE)).is_ok_and(|text| text.trim() == "on")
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
        .and_then(|lock| lock.lock().map(|()| lock))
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
    if !VERIFIED
        .iter()
        .any(|(line, asp)| sdk_version.starts_with(line) && version == *asp)
    {
        return Err(Failure::Fixed(format!(
            "analysis_server_plugin {version} on Dart {sdk_version} is not a verified pair"
        )));
    }
    let config = dir.join(".dart_tool").join("package_config.json");
    let (asp, _) = super::package_root(&config, "analysis_server_plugin")
        .ok_or_else(|| transient("the package config names no analysis_server_plugin"))?;
    let copy = dir.join("asp");
    copy_package(&asp, &copy)?;
    let cache = patch(&copy.join("lib").join("src").join("plugin_server.dart"))?;
    let verdict = match (cache, unobservable(plan, &config)) {
        (false, _) => "off: the result cache's anchors moved".to_owned(),
        (true, Some(reason)) => format!("off: {reason}"),
        (true, None) => "on".to_owned(),
    };
    write(&dir.join(RESULT_CACHE), &format!("{verdict}\n"))?;
    write(
        &dir.join("pubspec.yaml"),
        &format!("{pubspec}\ndependency_overrides:\n  analysis_server_plugin:\n    path: asp\n"),
    )?;
    pub_get(sdk, dir)?;
    let mut compile = dart(sdk);
    compile
        .args(["compile", "exe", "bin/host.dart", "-o", "bin/host"])
        .current_dir(dir);
    run(compile, "dart compile exe", dir)
}

/// Whether `version` is on an SDK line some verified pair covers — the
/// pre-build half of the check (the resolved `analysis_server_plugin` is
/// the post-resolution half).
pub(crate) fn verified_sdk(version: &str) -> bool {
    VERIFIED.iter().any(|(line, _)| version.starts_with(line))
}

/// Takes `artifact`'s in-use lock (shared) for a host's life and marks
/// it used: [`gc`] never deletes an artifact a host holds. `Err` when a
/// collection took the artifact first.
pub(crate) fn hold(root: &Path, artifact: &Artifact) -> Result<File, Failure> {
    let lock = File::create(root.join(format!("{}.lock", artifact.id)))
        .and_then(|lock| lock.lock_shared().map(|()| lock))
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
    let mut total = tree_bytes(root).saturating_sub(report.bytes_freed);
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
fn try_lock(path: &Path) -> Option<File> {
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()?;
    lock.try_lock().ok().map(|()| lock)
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

/// The byte-store patch, or nothing when an anchor moved; `Ok(true)`
/// when the result cache's hooks went in with it.
fn patch(file: &Path) -> Result<bool, Failure> {
    let text = std::fs::read_to_string(file)
        .map_err(|error| transient(format!("{}: {error}", file.display())))?;
    let Some((patched, cache)) = patched(&text) else {
        return Ok(false);
    };
    write(file, &patched)?;
    Ok(cache)
}

/// The byte-store patch, plus the result cache when every hook's anchor
/// occurs exactly as often as expected (else the byte-store patch alone,
/// the host as before). `None` when a byte-store anchor moved.
fn patched(text: &str) -> Option<(String, bool)> {
    if text.matches(PATCH_ANCHOR).count() != 1 || text.matches(PATCH_IMPORT_ANCHOR).count() != 1 {
        return None;
    }
    let mut text = text.replace(PATCH_ANCHOR, PATCH_WITH);
    let cache = CACHE_HOOKS
        .iter()
        .all(|(anchor, count, _)| text.matches(anchor).count() == *count);
    let mut imports = String::from(PATCH_IMPORTS);
    let mut tail = String::from(PATCH_TAIL);
    if cache {
        for (anchor, _, with) in CACHE_HOOKS {
            text = text.replace(anchor, with);
        }
        imports.push_str(CACHE_IMPORTS);
        tail.push_str(CACHE_TAIL);
    }
    let text = text.replace(
        PATCH_IMPORT_ANCHOR,
        &format!("{PATCH_IMPORT_ANCHOR}{imports}"),
    );
    Some((format!("{text}{tail}"), cache))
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

fn dart(sdk: &Sdk) -> Command {
    Command::new(sdk.root.join("bin").join("dart"))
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

    /// The patch swaps exactly the null store and adds its helper; a
    /// moved anchor leaves upstream's text untouched.
    #[test]
    fn the_byte_store_patch_needs_its_anchors() {
        let upstream = "import 'package:analyzer/src/dart/analysis/byte_store.dart';\nclass P {\n  late final ByteStore _byteStore = MemoryCachingByteStore(\n    NullByteStore(),\n    1024 * 1024 * 256,\n  );\n}\n";
        let (out, cache) = patched(upstream).expect("anchored");
        assert!(!cache, "no hook anchors: the byte store alone");
        assert!(out.contains("    _dartqByteStore(),\n    1024 * 1024 * 256,"));
        assert!(out.contains("import 'dart:io' as dartq_io;"));
        assert!(!out.contains("dartq_fine"));
        assert!(out.ends_with(PATCH_TAIL));
        assert_eq!(
            patched(&upstream.replace("NullByteStore(),", "Other(),")),
            None
        );
    }

    /// The result cache goes in only when every hook's anchor occurs as
    /// often as expected; otherwise the host is the byte-store patch's.
    #[test]
    fn the_result_cache_needs_every_hook_anchor() {
        let mut upstream = String::from(
            "import 'package:analyzer/src/dart/analysis/byte_store.dart';\nclass P {\n  late final ByteStore _byteStore = MemoryCachingByteStore(\n    NullByteStore(),\n    1024 * 1024 * 256,\n  );\n",
        );
        for (anchor, count, _) in CACHE_HOOKS {
            for _ in 0..*count {
                upstream.push_str(anchor);
            }
        }
        upstream.push_str("}\n");
        let (out, cache) = patched(&upstream).expect("anchored");
        assert!(cache);
        for (anchor, _, with) in CACHE_HOOKS {
            assert!(out.contains(with), "{with}");
            assert!(!out.contains(anchor) || with.contains(anchor), "{anchor}");
        }
        assert!(
            out.contains("import 'package:analyzer/src/fine/requirements.dart' as dartq_fine;")
        );
        assert!(out.ends_with(CACHE_TAIL));
        for (anchor, _, _) in CACHE_HOOKS {
            let moved = upstream.replacen(anchor, "", 1);
            let (out, cache) = patched(&moved).expect("the byte store still anchors");
            assert!(!cache, "{anchor}");
            assert!(out.ends_with(PATCH_TAIL) && !out.contains("_dartqRulesBegin"));
        }
        let doubled = format!("{upstream}{}", CACHE_HOOKS[0].0);
        assert!(!patched(&doubled).expect("anchored").1, "an anchor twice");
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
        assert_eq!(
            unobservable(&plan, &config),
            None,
            "file reads are recorded"
        );
        std::fs::write(
            lints.join("lib/src/clock.dart"),
            "var t = DateTime.now();\n",
        )
        .expect("write");
        let reason = unobservable(&plan, &config).expect("the clock");
        assert!(reason.ends_with("clock.dart uses DateTime.now"), "{reason}");
    }
}
