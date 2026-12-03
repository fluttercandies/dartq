//! The sidecar host's build: a content-addressed directory per plugin
//! set, shared by every worktree and daemon on the machine.
//!
//! `<cache>/dartq/plugin-host/<key>/` holds the generated entrypoint
//! package and its AOT executable. The package is the one upstream's
//! plugin manager generates (`analysis_server_plugin: ^0.3.8` plus each
//! plugin's source) with one `dependency_overrides` entry: a copy of the
//! resolved `analysis_server_plugin` whose `NullByteStore` becomes a file
//! byte store (upstream's own comment says the plugin process should use
//! one). An absent anchor leaves the copy unpatched — the host is then
//! upstream's byte for byte, only hungrier.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::admit::{Plan, Source};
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
/// The byte-store environment variable the patch reads.
pub(crate) const BYTE_STORE_ENV: &str = "DARTQ_PLUGIN_BYTE_STORE";
/// How long one `dart pub get` / `dart compile exe` may run.
const STEP_TIMEOUT: Duration = Duration::from_mins(15);

/// `<cache>/dartq/plugin-host`.
pub(crate) fn hosts_root() -> PathBuf {
    crate::cache_root()
        .parent()
        .expect("the analyzer cache sits under the dartq cache")
        .join("plugin-host")
}

/// The host key: the template and patch, the SDK's version and
/// revision, every plugin's name and source, and each local package's
/// content — the path plugins and the local path dependencies they pull
/// in (pubspec, overrides, `lib/**`). Diagnostics severities are not a
/// leg: the host reads them from the options file at run time.
pub(crate) fn key(plan: &Plan, sdk: &Sdk) -> Result<String, String> {
    let mut hasher = blake3::Hasher::new();
    crate::add(&mut hasher, TEMPLATE.as_bytes());
    crate::add(&mut hasher, PATCH_WITH.as_bytes());
    crate::add(&mut hasher, PATCH_TAIL.as_bytes());
    for leg in ["version", "revision"] {
        let text = std::fs::read(sdk.root.join(leg)).unwrap_or_default();
        crate::add(&mut hasher, &text);
    }
    let mut locals = Vec::new();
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
                local_packages(path, &mut locals)?;
            }
        }
    }
    for package in &locals {
        hash_package(package, &mut hasher)?;
    }
    Ok(hex::encode(&hasher.finalize().as_bytes()[..16]))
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

/// One local package's content leg: its pubspec, its overrides file and
/// every file under `lib/`, in path order.
fn hash_package(package: &Path, hasher: &mut blake3::Hasher) -> Result<(), String> {
    crate::add(hasher, package.as_os_str().as_encoded_bytes());
    let mut files = vec![package.join("pubspec.yaml")];
    let overrides = package.join("pubspec_overrides.yaml");
    if overrides.is_file() {
        files.push(overrides);
    }
    let mut lib = Vec::new();
    list_files(&package.join("lib"), &mut lib);
    lib.sort();
    files.extend(lib);
    for file in files {
        let bytes = std::fs::read(&file).map_err(|error| format!("{}: {error}", file.display()))?;
        crate::add(hasher, file.as_os_str().as_encoded_bytes());
        crate::add(hasher, blake3::hash(&bytes).as_bytes());
    }
    Ok(())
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

/// The built host of `key`: its executable, building it first when no
/// earlier run did. One builder per key machine-wide (a file lock); the
/// build lands by an atomic rename, so a reader never sees a half-built
/// directory. A failed build leaves `<key>.failed` with the reason — the
/// same inputs never pay the build twice.
pub(crate) fn ensure(plan: &Plan, sdk: &Sdk, key: &str) -> Result<PathBuf, String> {
    let root = hosts_root();
    let dir = root.join(key);
    let exe = dir.join("bin").join("host");
    if exe.is_file() {
        return Ok(exe);
    }
    if let Some(reason) = failed(key) {
        return Err(reason);
    }
    std::fs::create_dir_all(&root).map_err(|error| format!("{}: {error}", root.display()))?;
    let lock = std::fs::File::create(root.join(format!("{key}.lock")))
        .and_then(|lock| lock.lock().map(|()| lock))
        .map_err(|error| format!("the host build lock: {error}"))?;
    if exe.is_file() {
        return Ok(exe);
    }
    let tmp = root.join(format!("{key}.tmp.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let built = build(plan, sdk, &tmp);
    let landed = built.and_then(|()| {
        std::fs::rename(&tmp, &dir).map_err(|error| format!("landing the host build: {error}"))
    });
    let _ = std::fs::remove_dir_all(&tmp);
    drop(lock);
    match landed {
        Ok(()) => {
            touch(&dir);
            sweep(&root, key);
            Ok(exe)
        }
        Err(reason) => {
            let _ = std::fs::write(root.join(format!("{key}.failed")), &reason);
            Err(reason)
        }
    }
}

/// Whether `version` is on an SDK line some verified pair covers — the
/// pre-build half of the check (the resolved `analysis_server_plugin` is
/// the post-resolution half).
pub(crate) fn verified_sdk(version: &str) -> bool {
    VERIFIED.iter().any(|(line, _)| version.starts_with(line))
}

/// Marks a host directory used now — the sweep's clock.
pub(crate) fn touch(dir: &Path) {
    let _ = std::fs::write(dir.join(USED), b"");
}

/// The marker file whose mtime is a host directory's last use.
const USED: &str = "used";
/// How long an unused host directory (an old plugin source's build and
/// byte store) survives.
const UNUSED_TTL: Duration = Duration::from_hours(24 * 14);

/// Removes the host directories nobody used within [`UNUSED_TTL`],
/// with their lock and failure markers.
fn sweep(root: &Path, keep: &str) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == keep || name.contains('.') || !path.is_dir() {
            continue;
        }
        let stale = std::fs::metadata(path.join(USED))
            .or_else(|_| std::fs::metadata(&path))
            .and_then(|meta| meta.modified())
            .is_ok_and(|used| used.elapsed().is_ok_and(|age| age > UNUSED_TTL));
        if stale {
            let _ = std::fs::remove_dir_all(&path);
            let _ = std::fs::remove_file(root.join(format!("{name}.lock")));
        }
    }
}

/// The recorded build failure of `key`, if any.
pub(crate) fn failed(key: &str) -> Option<String> {
    std::fs::read_to_string(hosts_root().join(format!("{key}.failed"))).ok()
}

fn build(plan: &Plan, sdk: &Sdk, dir: &Path) -> Result<(), String> {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).map_err(|error| format!("{}: {error}", bin.display()))?;
    let pubspec = pubspec(plan);
    write(&dir.join("pubspec.yaml"), &pubspec)?;
    write(&bin.join("host.dart"), &entrypoint(plan))?;
    pub_get(sdk, dir)?;
    let lock = std::fs::read_to_string(dir.join("pubspec.lock"))
        .map_err(|error| format!("pubspec.lock: {error}"))?;
    let version = locked_version(&lock, "analysis_server_plugin")
        .ok_or("pubspec.lock names no analysis_server_plugin")?;
    let sdk_version = sdk.version.to_string();
    if !VERIFIED
        .iter()
        .any(|(line, asp)| sdk_version.starts_with(line) && version == *asp)
    {
        return Err(format!(
            "analysis_server_plugin {version} on Dart {sdk_version} is not a verified pair"
        ));
    }
    let config = dir.join(".dart_tool").join("package_config.json");
    let (asp, _) = super::package_root(&config, "analysis_server_plugin")
        .ok_or("the package config names no analysis_server_plugin")?;
    let copy = dir.join("asp");
    copy_package(&asp, &copy)?;
    patch(&copy.join("lib").join("src").join("plugin_server.dart"))?;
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
fn copy_package(from: &Path, to: &Path) -> Result<(), String> {
    let mut files = Vec::new();
    list_files(&from.join("lib"), &mut files);
    files.push(from.join("pubspec.yaml"));
    for file in files {
        let target = to.join(file.strip_prefix(from).expect("listed under the package"));
        std::fs::create_dir_all(target.parent().expect("a file has a parent"))
            .and_then(|()| std::fs::copy(&file, &target).map(drop))
            .map_err(|error| format!("copying {}: {error}", file.display()))?;
    }
    Ok(())
}

/// The byte-store patch, or nothing when an anchor moved.
fn patch(file: &Path) -> Result<(), String> {
    let text =
        std::fs::read_to_string(file).map_err(|error| format!("{}: {error}", file.display()))?;
    if let Some(patched) = patched(&text) {
        write(file, &patched)?;
    }
    Ok(())
}

fn patched(text: &str) -> Option<String> {
    if text.matches(PATCH_ANCHOR).count() != 1 || text.matches(PATCH_IMPORT_ANCHOR).count() != 1 {
        return None;
    }
    let text = text.replace(PATCH_ANCHOR, PATCH_WITH).replace(
        PATCH_IMPORT_ANCHOR,
        &format!("{PATCH_IMPORT_ANCHOR}{PATCH_IMPORTS}"),
    );
    Some(format!("{text}{PATCH_TAIL}"))
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    std::fs::write(path, text).map_err(|error| format!("{}: {error}", path.display()))
}

fn dart(sdk: &Sdk) -> Command {
    Command::new(sdk.root.join("bin").join("dart"))
}

/// `dart pub get`, offline first (the pub cache usually holds every
/// package already), online when the offline solve fails.
fn pub_get(sdk: &Sdk, dir: &Path) -> Result<(), String> {
    let mut offline = dart(sdk);
    offline.args(["pub", "get", "--offline"]).current_dir(dir);
    if run(offline, "dart pub get --offline", dir).is_ok() {
        return Ok(());
    }
    let mut online = dart(sdk);
    online.args(["pub", "get"]).current_dir(dir);
    run(online, "dart pub get", dir)
}

/// Runs one build step to completion under [`STEP_TIMEOUT`], its output
/// appended to the build directory's `build.log`; the error carries the
/// step's output tail.
fn run(mut command: Command, what: &str, dir: &Path) -> Result<(), String> {
    let log_path = dir.join("build.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map_err(|error| format!("{what}: {error}"))?;
    let err = log
        .try_clone()
        .map_err(|error| format!("{what}: {error}"))?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(err)
        .spawn()
        .map_err(|error| format!("{what}: {error}"))?;
    let deadline = Instant::now() + STEP_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{what}: timed out"));
            }
            Err(error) => return Err(format!("{what}: {error}")),
        }
    };
    if status.success() {
        return Ok(());
    }
    let text = std::fs::read_to_string(&log_path).unwrap_or_default();
    let tail: String = text.lines().rev().take(8).collect::<Vec<_>>().join(" | ");
    Err(format!("{what} failed ({status}): {tail}"))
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
        let key = |plugins| super::key(&plan(plugins), &sdk).expect("key");
        let base = key(vec![local(), hosted("3.1.4")]);
        assert_eq!(base.len(), 32);
        assert_eq!(base, key(vec![local(), hosted("3.1.4")]), "deterministic");
        let mut other_overlay = plan(vec![local(), hosted("3.1.4")]);
        other_overlay.overlay = "linter: {}".into();
        other_overlay.options = PathBuf::from("/elsewhere/analysis_options.yaml");
        assert_eq!(
            base,
            super::key(&other_overlay, &sdk).expect("key"),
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
        std::fs::write(sdk_root.join("revision"), "def\n").expect("write");
        assert_ne!(
            dep_edited,
            key(vec![local(), hosted("3.1.4")]),
            "the SDK revision"
        );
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
        let out = patched(upstream).expect("anchored");
        assert!(out.contains("    _dartqByteStore(),\n    1024 * 1024 * 256,"));
        assert!(out.contains("import 'dart:io' as dartq_io;"));
        assert!(out.ends_with(PATCH_TAIL));
        assert_eq!(
            patched(&upstream.replace("NullByteStore(),", "Other(),")),
            None
        );
    }
}
