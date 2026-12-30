//! The sidecar against a real driver-based `PluginServer` on Dart 3.13:
//! a workspace with the path plugin `testdata/settle_lints`, once per
//! verified `analysis_server_plugin` (0.3.26 through `settle_lints`'s
//! pubspec, 0.3.27 through `settle_lints_0327`'s; one plugin source),
//! driven through the host as the daemon and the IDE face drive it.
//! After every settle the host's rows must be the ones a fresh host
//! computes over the same files — the barrier's claim (`settle.dart`) —
//! and the cold rows those of `dart analyze`; a host whose result cache
//! served a library must push what a host without it computes.
//!
//! Run with a Dart 3.13 `dart` first on `PATH` (or `DARTQ_TEST_DART`),
//! `XDG_CACHE_HOME` set to a scratch directory (the hosts build there,
//! once per plugin source), the plugins' dependencies in the pub cache,
//! and `--test-threads=1`. `DARTQ_SETTLE_FIXTURE=0.3.26` (or `0.3.27`)
//! runs one fixture only.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::host::Host;
use super::{Control, Limits, Live, admit, build, launch};
use crate::support::Sdk;

const PLUGIN_MAIN: &str = include_str!("testdata/settle_lints/lib/main.dart");
const SETTLE: Duration = Duration::from_mins(2);
/// The plugin codes the fixture reports.
const CODES: &[&str] = &[
    "no_bools",
    "no_tens",
    "no_banned_imports",
    "no_listed_names",
];

/// One verified `analysis_server_plugin`'s fixture: the version and the
/// plugin pubspec pinning it.
#[derive(Clone, Copy)]
struct Fixture {
    version: &'static str,
    pubspec: &'static str,
}

const FIXTURES: &[Fixture] = &[
    Fixture {
        version: "0.3.26",
        pubspec: include_str!("testdata/settle_lints/pubspec.yaml"),
    },
    Fixture {
        version: "0.3.27",
        pubspec: include_str!("testdata/settle_lints_0327/pubspec.yaml"),
    },
];

/// The fixtures to run: all, or the one `DARTQ_SETTLE_FIXTURE` names.
fn fixtures() -> impl Iterator<Item = Fixture> {
    let only = std::env::var("DARTQ_SETTLE_FIXTURE").ok();
    FIXTURES.iter().copied().filter(move |fixture| {
        let run = only.as_deref().is_none_or(|only| only == fixture.version);
        if run {
            eprintln!("fixture: analysis_server_plugin {}", fixture.version);
        }
        run
    })
}

/// A Dart 3.13 SDK, or `None` (skipped).
fn sdk() -> Option<Sdk> {
    let dart = std::env::var_os("DARTQ_TEST_DART")
        .map(PathBuf::from)
        .or_else(|| dartq_toolchain::find_dart(None))?;
    let Some(sdk) = Sdk::of_dart(&dart) else {
        match Sdk::root_of_dart(&dart) {
            Some(_) => eprintln!("skipped: Dart behind {} is not 3.13", dart.display()),
            None => eprintln!("skipped: no SDK behind {}", dart.display()),
        }
        return None;
    };
    if (sdk.version.0, sdk.version.1) != (3, 13) {
        eprintln!("skipped: Dart {} is not 3.13", sdk.version);
        return None;
    }
    assert!(
        std::env::var_os("XDG_CACHE_HOME").is_some(),
        "run with XDG_CACHE_HOME set to a scratch directory"
    );
    Some(sdk)
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(path, text).expect("write");
}

/// The fixture's plugin at `dir`, written when it differs.
fn plugin_at(dir: &Path, fixture: Fixture) {
    for (file, text) in [
        ("pubspec.yaml", fixture.pubspec),
        ("lib/main.dart", PLUGIN_MAIN),
    ] {
        let path = dir.join(file);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
            write(&path, text);
        }
    }
}

/// The plugin at a fixed place under the scratch cache, so every test
/// (and run) shares one host build per fixture.
fn plugin(fixture: Fixture) -> PathBuf {
    let dir = PathBuf::from(std::env::var_os("XDG_CACHE_HOME").expect("checked"))
        .join("dartq-settle-fixture")
        .join(fixture.version)
        .join("settle_lints");
    plugin_at(&dir, fixture);
    std::fs::canonicalize(dir).expect("real")
}

/// The options configuring `plugin` (an absolute path, or one relative
/// to the workspace root) with `diagnostics`.
fn options(plugin: &str, diagnostics: &str) -> String {
    format!("plugins:\n  settle_lints:\n    path: {plugin}\n    diagnostics:\n{diagnostics}")
}

const DIAGNOSTICS: &str = "      no_bools: true\n";

/// A fresh workspace under a directory of its own, holding `files`.
fn workspace_with(options: &str, files: &[(&str, &str)]) -> PathBuf {
    let base = std::fs::canonicalize(tempfile::tempdir().expect("tmp").keep()).expect("real");
    let root = base.join("ws");
    write(
        &root.join("pubspec.yaml"),
        "name: ws\nenvironment:\n  sdk: ^3.9.0\n",
    );
    write(
        &root.join(".dart_tool/package_config.json"),
        r#"{"configVersion":2,"packages":[{"name":"ws","rootUri":"../","packageUri":"lib/","languageVersion":"3.9"}]}"#,
    );
    write(&root.join("analysis_options.yaml"), options);
    for (file, text) in files {
        write(&root.join(file), text);
    }
    root
}

/// A fresh workspace configured with the fixture's plugin.
fn workspace(fixture: Fixture, files: &[(&str, &str)]) -> PathBuf {
    let plugin = plugin(fixture);
    workspace_with(&options(&plugin.display().to_string(), DIAGNOSTICS), files)
}

/// The admitted plan of `root` and its built host.
fn artifact(root: &Path, sdk: &Sdk) -> (admit::Plan, String, build::Artifact) {
    let roots = vec![root.to_path_buf()];
    let plan = admit::admit_with(&roots, None)
        .expect("admitted")
        .expect("plugins");
    let (key, _) = build::key(&plan, sdk).expect("key");
    let artifact = build::ensure(&build::hosts_root(), &plan, sdk, &key).expect("built");
    (plan, key, artifact)
}

/// A host over `root`, as the daemon starts one; with the time its
/// first analysis took.
fn start(root: &Path, sdk: &Sdk) -> (Live, Duration) {
    let roots = vec![root.to_path_buf()];
    // The build first, so the timing is the analysis's.
    let (plan, key, _) = artifact(root, sdk);
    let begun = Instant::now();
    let live = launch(
        &build::hosts_root(),
        &plan,
        &key,
        sdk,
        crate::server::analysis_included(&roots),
        Limits::DEFAULT,
        None,
        &Control::default(),
    )
    .expect("host");
    assert!(live.host.settles(), "a driver-based host settles");
    (live, begun.elapsed())
}

/// A host over `root` with its byte store (and inputs file, beside it)
/// at `store` and the result cache on or off: the daemon's host over a
/// store of the test's own.
fn start_at(root: &Path, sdk: &Sdk, store: &Path, cache: bool) -> (Host, Duration) {
    let (plan, _, artifact) = artifact(root, sdk);
    assert!(artifact.settles(), "a driver-based host settles");
    assert_eq!(
        artifact.verdict(),
        "on",
        "the fixture's build serves the cache"
    );
    let runtime = build::runtime(sdk);
    let roots = crate::server::analysis_included(&[root.to_path_buf()]);
    let begun = Instant::now();
    let host = Host::spawn(
        &[runtime.as_path(), artifact.exe.as_path()],
        store,
        cache,
        true,
        Limits::DEFAULT,
        None,
        |_| {},
    )
    .expect("spawn");
    host.handshake(store, &sdk.root, &roots, &plan.options)
        .expect("first analysis");
    (host, begun.elapsed())
}

/// A scratch byte store (its inputs file lands beside it).
fn store() -> PathBuf {
    std::fs::canonicalize(tempfile::tempdir().expect("tmp").keep())
        .expect("real")
        .join("byte-store")
}

/// Every file's plugin rows, empty lists dropped.
fn rows(host: &Host) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for (file, rows) in host.all() {
        if rows.is_empty() {
            continue;
        }
        let mut rows: Vec<String> = rows
            .iter()
            .map(|row| {
                format!(
                    "{} {} {}+{} {}",
                    row.severity, row.code, row.location.offset, row.location.length, row.message
                )
            })
            .collect();
        rows.sort();
        out.insert(file.to_string(), rows);
    }
    out
}

/// The rows a fresh host without a result cache computes over `root` as
/// it is on disk — the oracle the cache answers to.
fn fresh(root: &Path, sdk: &Sdk) -> BTreeMap<String, Vec<String>> {
    let (host, _) = start_at(root, sdk, &store(), false);
    let rows = rows(&host);
    host.shutdown();
    rows
}

/// `dart analyze`'s plugin rows over `root`, file by file.
fn dart_analyze(root: &Path, sdk: &Sdk) -> BTreeMap<String, Vec<String>> {
    let cache = tempfile::tempdir().expect("tmp");
    let output = std::process::Command::new(sdk.root.join("bin/dart"))
        .args(["analyze", "--format=json"])
        .arg(format!("--cache={}", cache.path().display()))
        .arg(root)
        .output()
        .expect("dart analyze");
    let text = String::from_utf8_lossy(&output.stdout);
    let json = text
        .lines()
        .find(|line| line.starts_with('{'))
        .expect("json");
    let report: Value = serde_json::from_str(json).expect("report");
    let mut theirs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for diagnostic in report["diagnostics"].as_array().expect("diagnostics") {
        let code = diagnostic["code"].as_str().expect("code");
        if !CODES.contains(&code) {
            continue;
        }
        let location = &diagnostic["location"];
        let range = &location["range"];
        let offset = range["start"]["offset"].as_u64().expect("offset");
        let end = range["end"]["offset"].as_u64().expect("end");
        theirs
            .entry(location["file"].as_str().expect("file").to_owned())
            .or_default()
            .push(format!(
                "{} {code} {offset}+{} {}",
                diagnostic["severity"].as_str().expect("severity"),
                end - offset,
                diagnostic["problemMessage"].as_str().expect("message"),
            ));
    }
    for rows in theirs.values_mut() {
        rows.sort();
    }
    theirs
}

fn codes(rows: &BTreeMap<String, Vec<String>>, file: &Path) -> Vec<String> {
    rows.get(file.to_str().expect("utf-8"))
        .into_iter()
        .flatten()
        .map(|row| row.split(' ').nth(1).expect("code").to_owned())
        .collect()
}

/// `rows` with `from`'s spelling of its files moved to `to`.
fn moved(
    rows: &BTreeMap<String, Vec<String>>,
    from: &Path,
    to: &Path,
) -> BTreeMap<String, Vec<String>> {
    let (from, to) = (from.display().to_string(), to.display().to_string());
    rows.iter()
        .map(|(file, rows)| (file.replacen(&from, &to, 1), rows.clone()))
        .collect()
}

/// Overlays `files` on the host (and writes them, for the fresh host),
/// then settles; returns how long the settle took.
fn edit(host: &Host, root: &Path, files: &[(&str, &str)]) -> Duration {
    let overlays: Vec<(PathBuf, Option<String>)> = files
        .iter()
        .map(|(file, text)| {
            write(&root.join(file), text);
            (root.join(file), Some((*text).to_owned()))
        })
        .collect();
    host.update(&overlays).expect("update");
    let begun = Instant::now();
    host.settle(SETTLE).expect("settle");
    begun.elapsed()
}

fn rss(host: &Host) -> String {
    format!(
        "{} MiB (peak {} MiB)",
        super::tree_rss(host.pid()) >> 20,
        host.peak() >> 20
    )
}

const A: &str = "bool flag = true;\nint ten = 10;\n";
const B: &str = "import 'a.dart';\n\nbool other() => flag;\n";
const C: &str = "part 'p.dart';\n\nint c = 10;\n";
const P: &str = "part of 'c.dart';\n\nbool inPart = false;\n";
const T: &str = "import 'package:ws/b.dart';\n\nvoid main() => other();\nvar t = true;\n";

/// The cache fixture's files: four libraries, one with a part, one
/// outside `lib/`.
const FILES: &[(&str, &str)] = &[
    ("lib/a.dart", A),
    ("lib/b.dart", B),
    ("lib/c.dart", C),
    ("lib/p.dart", P),
    ("test/t_test.dart", T),
];
const LIBRARIES: u64 = 4;

/// A measurement over the workspace `DARTQ_SETTLE_BENCH` names (its
/// root `analysis_options.yaml` configures the plugins): the cold
/// analysis, a body-only edit, an API edit and its revert of one file
/// (`DARTQ_SETTLE_BENCH_FILE`, default the first `lib/` Dart file), and
/// the host's RSS — then the result cache: a cold first round over a
/// scratch store, a warm one over the same store (every library the
/// cold one stored is served), and one over that store with the cache
/// off (the driver's own byte store warm, every library resolved and
/// linted). The file is restored on disk at the end.
#[test]
#[ignore = "a measurement over a workspace named by the environment"]
fn bench_workspace() {
    let Some(sdk) = sdk() else { return };
    let Some(root) = std::env::var_os("DARTQ_SETTLE_BENCH").map(PathBuf::from) else {
        eprintln!("skipped: no DARTQ_SETTLE_BENCH");
        return;
    };
    let root = std::fs::canonicalize(root).expect("real");
    let scratch = store();
    let first = |label: &str, cache: bool| {
        let (host, took) = start_at(&root, &sdk, &scratch, cache);
        let rows: usize = host.all().iter().map(|(_, rows)| rows.len()).sum();
        let (served, analyzed) = host.results();
        eprintln!(
            "{label}: first round {took:?}, {rows} plugin rows, {served} served, {analyzed} analyzed, {}",
            rss(&host)
        );
        let all = self::rows(&host);
        host.shutdown();
        all
    };
    let cold = first("cache cold", true);
    let warm = first("cache warm", true);
    assert_eq!(cold, warm, "the warm round serves the cold one's rows");
    let off = first("cache off, byte store warm", false);
    assert_eq!(cold, off);
    if std::env::var_os("DARTQ_SETTLE_BENCH_CACHE_ONLY").is_some() {
        return;
    }
    let file = std::env::var_os("DARTQ_SETTLE_BENCH_FILE").map_or_else(
        || {
            let mut files = Vec::new();
            build::list_files(&root.join("lib"), &mut files);
            files.sort();
            files
                .into_iter()
                .find(|file| file.extension().is_some_and(|ext| ext == "dart"))
                .expect("a lib/ Dart file")
        },
        PathBuf::from,
    );
    let original = std::fs::read_to_string(&file).expect("read");
    let (live, cold) = start(&root, &sdk);
    let rows: usize = live.host.all().iter().map(|(_, rows)| rows.len()).sum();
    eprintln!(
        "daemon host: {cold:?}, {rows} plugin rows, {}",
        rss(&live.host)
    );
    let step = |label: &str, text: String| {
        std::fs::write(&file, &text).expect("write");
        let begun = Instant::now();
        live.host
            .update(&[(file.clone(), Some(text))])
            .expect("update");
        live.host.settle(SETTLE * 5).expect("settle");
        eprintln!("{label}: {:?}, {}", begun.elapsed(), rss(&live.host));
    };
    step("body edit", format!("{original}\n// dartq bench\n"));
    step("API edit", format!("{original}\nvoid dartqBench() {{}}\n"));
    step("API revert", original.clone());
    std::fs::write(&file, &original).expect("restore");
    live.host.shutdown();
}

/// The cold rows are `dart analyze`'s plugin rows, file by file.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn cold_rows_are_dart_analyzes() {
    let Some(sdk) = sdk() else { return };
    for fixture in fixtures() {
        let root = workspace(fixture, &[("lib/a.dart", A), ("lib/b.dart", B)]);
        let (live, cold) = start(&root, &sdk);
        eprintln!("cold: {cold:?}, {}", rss(&live.host));
        let ours = rows(&live.host);
        assert_eq!(
            codes(&ours, &root.join("lib/a.dart")),
            ["no_bools", "no_tens"]
        );
        assert_eq!(ours, dart_analyze(&root, &sdk));
        live.host.shutdown();
    }
}

/// A host a start found unbuilt builds and analyzes beside the main
/// server's own plugin run (`Sidecar::begin`): a change a start hands
/// over during the build and one after the host is up both reach it when
/// a start takes it over, and its rows are then a fresh host's over the
/// files as they are.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn a_host_built_beside_the_plugin_run_takes_every_change_since() {
    let Some(sdk) = sdk() else { return };
    for fixture in fixtures() {
        let root = workspace(fixture, &[("lib/a.dart", A), ("lib/b.dart", B)]);
        let roots = vec![root.clone()];
        // A cache of its own: the host is not built.
        let hosts = std::fs::canonicalize(tempfile::tempdir().expect("tmp").keep())
            .expect("real")
            .join("plugin-host");
        let mut sidecar = super::Sidecar::with(Ok(()), hosts, Limits::DEFAULT);
        // `dart analyze` holds a snapshot of the plugins, so the start
        // runs beside the build.
        sidecar.stock_state = Some(super::admit::seed_stock_snapshot(
            &tempfile::tempdir().expect("tmp").keep(),
            &roots,
        ));
        let changed = |path: &str| crate::snapshot::Diff {
            changed: vec![root.join(path)],
            ..crate::snapshot::Diff::default()
        };
        assert!(
            sidecar
                .begin(&roots, &sdk, &crate::snapshot::Diff::default())
                .is_none()
        );
        write(
            &root.join("lib/a.dart"),
            "bool flag = true;\nint ten = 10;\nbool more = false;\n",
        );
        sidecar.reset();
        assert!(
            sidecar
                .begin(&roots, &sdk, &changed("lib/a.dart"))
                .is_none(),
            "still building"
        );
        let deadline = Instant::now() + Duration::from_mins(5);
        let took = loop {
            if let Some(took) = sidecar.landed() {
                break took;
            }
            assert!(Instant::now() < deadline, "the host lands");
            std::thread::sleep(Duration::from_millis(100));
        };
        eprintln!("built and analyzed beside: {took:?}");
        write(
            &root.join("lib/b.dart"),
            "import 'a.dart';\n\nint other() => 10;\n",
        );
        sidecar.reset();
        assert!(
            sidecar
                .begin(&roots, &sdk, &changed("lib/b.dart"))
                .is_some(),
            "taken over"
        );
        let live = sidecar
            .job
            .take()
            .expect("the host's hand-off")
            .wait()
            .expect("settled");
        let ours = rows(&live.host);
        assert_eq!(codes(&ours, &root.join("lib/b.dart")), ["no_tens"]);
        assert_eq!(ours, fresh(&root, &sdk));
        live.host.shutdown();
    }
}

/// Edits landing back to back, with one settle after them all: the
/// rows are the last content's.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn rapid_edits_settle_on_the_last_content() {
    let Some(sdk) = sdk() else { return };
    for fixture in fixtures() {
        let root = workspace(fixture, &[("lib/a.dart", A), ("lib/b.dart", B)]);
        let (live, _) = start(&root, &sdk);
        for round in 0..10 {
            let text = format!("bool flag = {};\nint ten = {round};\n", round % 2 == 0);
            let path = root.join("lib/a.dart");
            write(&path, &text);
            live.host.update(&[(path, Some(text))]).expect("update");
        }
        let begun = Instant::now();
        live.host.settle(SETTLE).expect("settle");
        eprintln!(
            "ten edits settled in {:?}, {}",
            begun.elapsed(),
            rss(&live.host)
        );
        let ours = rows(&live.host);
        assert_eq!(
            codes(&ours, &root.join("lib/a.dart")),
            ["no_bools"],
            "the last content's `false`, and no ten: {ours:?}"
        );
        live.host.shutdown();
        assert_eq!(ours, fresh(&root, &sdk));
    }
}

/// A dependency's API change moves the importing library's result while
/// that library's own diagnostics stay: the driver re-emits nothing for
/// it, the settle analyzes it again.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn a_dependency_api_change_reaches_the_importer() {
    let Some(sdk) = sdk() else { return };
    for fixture in fixtures() {
        let root = workspace(fixture, &[("lib/a.dart", A), ("lib/b.dart", B)]);
        let (live, _) = start(&root, &sdk);
        let host = &live.host;
        let b = root.join("lib/b.dart");
        assert!(codes(&rows(host), &b).is_empty());
        let banned = format!("{A}void banned() {{}}\n");
        let took = edit(host, &root, &[("lib/a.dart", &banned)]);
        eprintln!("API change settled in {took:?}, {}", rss(host));
        let ours = rows(host);
        assert_eq!(codes(&ours, &b), ["no_banned_imports"], "{ours:?}");
        assert_eq!(ours, fresh(&root, &sdk));
        let took = edit(host, &root, &[("lib/a.dart", A)]);
        eprintln!("API revert settled in {took:?}");
        let ours = rows(host);
        assert!(codes(&ours, &b).is_empty(), "{ours:?}");
        // A body-only edit: no API moved, only the edited library runs again.
        let body = A.replace("true", "!false");
        let took = edit(host, &root, &[("lib/a.dart", &body)]);
        eprintln!("body edit settled in {took:?}, {}", rss(host));
        let ours = rows(host);
        host.shutdown();
        assert_eq!(ours, fresh(&root, &sdk));
    }
}

/// Files appearing and vanishing, a part orphaned by its library: every
/// file's rows are a fresh host's.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn added_removed_and_orphaned_files_settle() {
    let Some(sdk) = sdk() else { return };
    for fixture in fixtures() {
        let a = "part 'p.dart';\n\nbool flag = true;\n";
        let p = "part of 'a.dart';\n\nbool inPart = true;\n";
        let root = workspace(
            fixture,
            &[("lib/a.dart", a), ("lib/p.dart", p), ("lib/b.dart", B)],
        );
        let (live, _) = start(&root, &sdk);
        let host = &live.host;
        let (pa, pb, pc, pp) = (
            root.join("lib/a.dart"),
            root.join("lib/b.dart"),
            root.join("lib/c.dart"),
            root.join("lib/p.dart"),
        );
        assert_eq!(codes(&rows(host), &pp), ["no_bools"]);
        write(&pc, "bool c = true;\n");
        host.moved(std::slice::from_ref(&pc)).expect("moved");
        host.settle(SETTLE).expect("settle");
        assert_eq!(codes(&rows(host), &pc), ["no_bools"]);
        std::fs::remove_file(&pb).expect("rm");
        host.moved(std::slice::from_ref(&pb)).expect("moved");
        host.settle(SETTLE).expect("settle");
        assert!(codes(&rows(host), &pb).is_empty());
        // The library drops its part: an orphan part pushes nothing upstream
        // (`getResolvedLibrary` answers `NotLibraryButPart`), so its rows go.
        edit(host, &root, &[("lib/a.dart", "bool flag = true;\n")]);
        let ours = rows(host);
        assert_eq!(codes(&ours, &pa), ["no_bools"]);
        host.shutdown();
        assert_eq!(ours, fresh(&root, &sdk));
    }
}

/// Ignore comments: the plugin-qualified one silences, the bare one
/// does not (`IgnoreInfo` matches the plugin name), as a fresh host has it.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn ignore_comments_settle() {
    let Some(sdk) = sdk() else { return };
    for fixture in fixtures() {
        let root = workspace(fixture, &[("lib/a.dart", A)]);
        let (live, _) = start(&root, &sdk);
        let host = &live.host;
        let a = root.join("lib/a.dart");
        edit(
            host,
            &root,
            &[(
                "lib/a.dart",
                "// ignore: settle_lints/no_bools\nbool flag = true;\n// ignore: no_tens\nint ten = 10;\n",
            )],
        );
        let ours = rows(host);
        assert_eq!(codes(&ours, &a), ["no_tens"], "{ours:?}");
        edit(
            host,
            &root,
            &[(
                "lib/a.dart",
                "// ignore_for_file: type=lint\nbool flag = true;\nint ten = 10;\n",
            )],
        );
        let ours = rows(host);
        host.shutdown();
        assert_eq!(ours, fresh(&root, &sdk));
    }
}

/// A host over `root` and `store` with the cache on, settled: its rows,
/// its `(served, analyzed)` counts, and the first round's time.
fn round(root: &Path, sdk: &Sdk, store: &Path) -> (BTreeMap<String, Vec<String>>, (u64, u64)) {
    let (host, took) = start_at(root, sdk, store, true);
    let results = host.results();
    eprintln!(
        "first round {took:?}: {} served, {} analyzed, {}",
        results.0,
        results.1,
        rss(&host)
    );
    let rows = rows(&host);
    host.shutdown();
    (rows, results)
}

/// Cold, then warm: a second host over the first's store serves every
/// library without analyzing one, and pushes `dart analyze`'s rows. A
/// library's own edit, an imported library's API, a plugin severity and
/// a corrupt store each take back exactly what they move.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn a_warm_host_serves_what_a_cold_one_stored() {
    let Some(sdk) = sdk() else { return };
    for fixture in fixtures() {
        let root = workspace(fixture, FILES);
        let store = store();
        let (cold, (served, analyzed)) = round(&root, &sdk, &store);
        assert_eq!(served, 0, "nothing stored yet");
        assert!(analyzed >= LIBRARIES, "{analyzed}");
        assert_eq!(cold, dart_analyze(&root, &sdk));
        assert_eq!(codes(&cold, &root.join("lib/p.dart")), ["no_bools"]);
        let (warm, results) = round(&root, &sdk, &store);
        assert_eq!(results, (LIBRARIES, 0), "every library served");
        assert_eq!(warm, cold);

        // A body edit: that library alone is analyzed again.
        write(
            &root.join("lib/c.dart"),
            "part 'p.dart';\n\nint c = 10 + 10;\n",
        );
        let (ours, results) = round(&root, &sdk, &store);
        assert_eq!(results, (LIBRARIES - 1, 1), "only c.dart");
        assert_eq!(ours, fresh(&root, &sdk));
        assert_eq!(
            codes(&ours, &root.join("lib/c.dart")),
            ["no_tens", "no_tens"]
        );

        // An imported library's API: b.dart's stored result reads it and
        // does not stand; t_test.dart's does (it reads b only).
        let banned = format!("{A}void banned() {{}}\n");
        write(&root.join("lib/a.dart"), &banned);
        let (ours, (served, analyzed)) = round(&root, &sdk, &store);
        assert_eq!(analyzed, 2, "a.dart and b.dart");
        assert_eq!(served, LIBRARIES - 2);
        assert_eq!(
            codes(&ours, &root.join("lib/b.dart")),
            ["no_banned_imports"]
        );
        assert_eq!(ours, fresh(&root, &sdk));
        assert_eq!(ours, dart_analyze(&root, &sdk));
        let (_, results) = round(&root, &sdk, &store);
        assert_eq!(results, (LIBRARIES, 0), "the new state stored");

        // A plugin severity in the options: no entry stands.
        let plugin = plugin(fixture);
        write(
            &root.join("analysis_options.yaml"),
            &options(
                &plugin.display().to_string(),
                "      no_bools: true\n      no_tens: error\n",
            ),
        );
        let (ours, (served, _)) = round(&root, &sdk, &store);
        assert_eq!(served, 0, "a severity is in every key");
        assert!(
            ours.values()
                .flatten()
                .any(|row| row.starts_with("ERROR no_tens"))
        );
        assert_eq!(ours, fresh(&root, &sdk));
        assert_eq!(ours, dart_analyze(&root, &sdk));

        // A corrupt store: torn entries and a re-wrapped tampered one are
        // misses; the rows are computed again.
        let entries = corrupt(&store);
        assert!(entries >= LIBRARIES as usize, "{entries}");
        let (again, (served, _)) = round(&root, &sdk, &store);
        assert_eq!(served, 0, "no corrupt entry served");
        assert_eq!(again, ours);
    }
}

/// A served library under the barrier: an imported library's API change
/// in the same process reaches it as it reaches a computed one — the
/// settle checks its stored requirements and analyzes it again.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn a_served_library_is_revalidated_after_an_api_change() {
    let Some(sdk) = sdk() else { return };
    for fixture in fixtures() {
        let root = workspace(fixture, FILES);
        let store = store();
        round(&root, &sdk, &store);
        let (host, _) = start_at(&root, &sdk, &store, true);
        assert_eq!(host.results(), (LIBRARIES, 0), "every library served");
        let b = root.join("lib/b.dart");
        let banned = format!("{A}void banned() {{}}\n");
        edit(&host, &root, &[("lib/a.dart", &banned)]);
        let ours = rows(&host);
        assert_eq!(codes(&ours, &b), ["no_banned_imports"], "{ours:?}");
        let (served, analyzed) = host.results();
        assert!(
            analyzed >= 2,
            "a.dart and b.dart: {served} served, {analyzed} analyzed"
        );
        edit(&host, &root, &[("lib/a.dart", A)]);
        let reverted = rows(&host);
        assert!(codes(&reverted, &b).is_empty(), "{reverted:?}");
        host.shutdown();
        assert_eq!(reverted, fresh(&root, &sdk));
    }
}

/// Corrupts every result entry under `store`: each other one torn in
/// half (the file store's checksum rejects it), the rest re-wrapped
/// with a valid checksum around a tampered body (the entry's own digest
/// rejects it). Returns how many there were.
fn corrupt(store: &Path) -> usize {
    let mut files = Vec::new();
    build::list_files(store, &mut files);
    files.retain(|file| {
        file.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".dartq-plugin"))
    });
    files.sort();
    for (index, file) in files.iter().enumerate() {
        let bytes = std::fs::read(file).expect("read");
        if index % 2 == 0 {
            std::fs::write(file, &bytes[..bytes.len() / 2]).expect("tear");
            continue;
        }
        // Still JSON, the body still decodes: only the digest tells.
        let data = &bytes[..bytes.len() - 4];
        let text = String::from_utf8(data.to_vec()).expect("utf-8");
        let tampered = text
            .replacen(r#""body":"{"#, r#""body":"{ "#, 1)
            .into_bytes();
        assert_ne!(tampered, data, "an entry has a body");
        std::fs::write(file, wrap(&tampered)).expect("write");
    }
    files.len()
}

/// The file byte store's framing: the data, its version `[1, 0]`, and
/// its Fletcher-16 checksum (analyzer's `FileByteStoreValidator`).
fn wrap(data: &[u8]) -> Vec<u8> {
    let (mut c0, mut c1) = (0u32, 0u32);
    for byte in data {
        c0 = (c0 + u32::from(*byte)) % 255;
        c1 = (c1 + c0) % 255;
    }
    let checksum = (c1 << 8) | c0;
    let mut out = data.to_vec();
    out.extend([1, 0, (checksum & 0xff) as u8, (checksum >> 8) as u8]);
    out
}

/// A plugin's external input: the stored results of a host whose rules
/// read a file stand while it reads the same, and none stands once it
/// changes.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn an_external_input_change_takes_every_entry_back() {
    let Some(sdk) = sdk() else { return };
    for fixture in fixtures() {
        let listed = "// settle: listed names\nint alpha = 1;\nint beta = 2;\n";
        let mut files = FILES.to_vec();
        files.push(("lib/listed.dart", listed));
        files.push(("settle_listed.txt", "alpha\n"));
        let root = workspace(fixture, &files);
        let store = store();
        let (cold, _) = round(&root, &sdk, &store);
        let file = root.join("lib/listed.dart");
        assert_eq!(codes(&cold, &file), ["no_listed_names"]);
        assert_eq!(cold, dart_analyze(&root, &sdk));
        let (warm, results) = round(&root, &sdk, &store);
        assert_eq!(results, (LIBRARIES + 1, 0), "the input reads the same");
        assert_eq!(warm, cold);
        write(&root.join("settle_listed.txt"), "alpha\nbeta\n");
        let (ours, (served, _)) = round(&root, &sdk, &store);
        assert_eq!(served, 0, "a new input generation");
        assert_eq!(codes(&ours, &file), ["no_listed_names", "no_listed_names"]);
        assert_eq!(ours, fresh(&root, &sdk));
        assert_eq!(ours, dart_analyze(&root, &sdk));
    }
}

/// A second worktree: the same workspace, plugin included, at another
/// path is the same host build, and its first host serves every library
/// the first worktree's stored, with its own paths.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn a_second_worktree_shares_the_results() {
    let Some(sdk) = sdk() else { return };
    for fixture in fixtures() {
        // A repository holding the package and its plugin side by side.
        let first = workspace_with(&options("../tools/settle_lints", DIAGNOSTICS), FILES);
        let repo = first.parent().expect("the repository").to_path_buf();
        plugin_at(&repo.join("tools/settle_lints"), fixture);
        let other = std::fs::canonicalize(tempfile::tempdir().expect("tmp").keep()).expect("real");
        let mut files = Vec::new();
        build::list_files(&repo, &mut files);
        for file in files {
            let target = other.join(file.strip_prefix(&repo).expect("under"));
            std::fs::create_dir_all(target.parent().expect("parent")).expect("mkdir");
            std::fs::copy(&file, &target).expect("copy");
        }
        let second = other.join("ws");
        let (_, one, _) = artifact(&first, &sdk);
        let (_, two, _) = artifact(&second, &sdk);
        assert_eq!(one, two, "one host build for both worktrees");
        let store = store();
        let (cold, _) = round(&first, &sdk, &store);
        assert_eq!(cold, dart_analyze(&first, &sdk));
        let (warm, results) = round(&second, &sdk, &store);
        assert_eq!(results, (LIBRARIES, 0), "every library served");
        assert_eq!(warm, moved(&cold, &first, &second));
        assert_eq!(warm, dart_analyze(&second, &sdk));
        // Its edits stay its own: the first worktree still serves its rows.
        // A library no other reaches: only it is analyzed again.
        write(
            &second.join("lib/c.dart"),
            "part 'p.dart';\n\nint c = 11;\n",
        );
        let (ours, (served, analyzed)) = round(&second, &sdk, &store);
        assert_eq!((served, analyzed), (LIBRARIES - 1, 1));
        assert_eq!(ours, fresh(&second, &sdk));
        // A library others reach: another root's results stand only over
        // the same closure, so its importers are analyzed again too.
        write(
            &second.join("lib/a.dart"),
            "bool flag = false;\nint ten = 10;\n",
        );
        let (ours, (served, analyzed)) = round(&second, &sdk, &store);
        assert_eq!((served, analyzed), (1, 3), "a.dart, b.dart, t_test.dart");
        assert_eq!(ours, fresh(&second, &sdk));
        assert_eq!(ours, dart_analyze(&second, &sdk));
        let (again, results) = round(&first, &sdk, &store);
        assert_eq!(results, (LIBRARIES, 0));
        assert_eq!(again, cold);
    }
}

/// Fixes and assists on a library the cache served: the host computes
/// its state with upstream's code first, and answers as a host without
/// the cache does.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn fixes_and_assists_on_a_served_library_are_upstreams() {
    let Some(sdk) = sdk() else { return };
    for fixture in fixtures() {
        let root = workspace(fixture, FILES);
        let store = store();
        round(&root, &sdk, &store);
        let a = root.join("lib/a.dart");
        let at = u32::try_from(A.find("true").expect("a literal")).expect("small");
        let ten = u32::try_from(A.find("10").expect("a literal")).expect("small");
        let file = a.display().to_string();
        let asks = [
            ("edit.getFixes", json!({"file": file, "offset": at})),
            ("edit.getFixes", json!({"file": file, "offset": ten})),
            (
                "edit.getAssists",
                json!({"file": file, "offset": at, "length": 4}),
            ),
        ];
        let answers = |host: &Host| -> Vec<Value> {
            asks.iter()
                .map(|(method, params)| {
                    host.request(method, params.clone(), SETTLE)
                        .expect("answer")
                })
                .collect()
        };
        let (warm, _) = start_at(&root, &sdk, &store, true);
        assert_eq!(warm.results(), (LIBRARIES, 0), "every library served");
        let served = answers(&warm);
        let rows_after = rows(&warm);
        warm.shutdown();
        let (stock, _) = start_at(&root, &sdk, &self::store(), false);
        let theirs = answers(&stock);
        let rows_stock = rows(&stock);
        stock.shutdown();
        assert_eq!(served, theirs);
        assert!(
            served[0]["fixes"]
                .as_array()
                .is_some_and(|fixes| !fixes.is_empty()),
            "{served:?}"
        );
        assert!(
            served[2]["assists"]
                .as_array()
                .is_some_and(|assists| !assists.is_empty()),
            "{served:?}"
        );
        assert_eq!(
            rows_after, rows_stock,
            "the recomputed push is the served one"
        );
    }
}

/// A measurement on a generated workspace (`DARTQ_SETTLE_LIBRARIES`
/// libraries, default 400, each importing its two predecessors, with
/// `DARTQ_SETTLE_FUNCTIONS` function bodies each, default 30): the first
/// round cold, warm over the cold one's store, and with the cache off
/// over that store; each with its host's RSS. The rows agree.
#[test]
#[ignore = "drives a Dart 3.13 plugin host; see the module docs"]
fn cold_and_warm_first_rounds_measure() {
    let Some(sdk) = sdk() else { return };
    let count: usize = std::env::var("DARTQ_SETTLE_LIBRARIES")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(400);
    let functions: usize = std::env::var("DARTQ_SETTLE_FUNCTIONS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(30);
    for fixture in fixtures() {
        let texts: Vec<(String, String)> = (0..count)
            .map(|index| {
                let mut text = String::new();
                for dep in index.saturating_sub(2)..index {
                    text.push_str(&format!("import 'l{dep}.dart';\n"));
                }
                text.push_str(&format!(
                    "\nclass C{index} {{\n  bool get on => true;\n  int get ten => 10;\n  int sum(int x) => x + {index};\n}}\n\nint f{index}() => {};\n",
                    if index == 0 {
                        "0".to_owned()
                    } else {
                        format!("f{}() + C{}().sum(1)", index - 1, index - 1)
                    }
                ));
                for function in 0..functions {
                    let other = if index == 0 { index } else { index - 1 };
                    text.push_str(&format!(
                        "\nList<int> g{index}_{function}(List<int> xs) {{\n  var out = <int>[];\n  for (var x in xs) {{\n    if (x.isEven && C{other}().on) {{\n      out.add(x * {function} + C{other}().sum(x));\n    }} else {{\n      out.addAll([x, x + 1].map((y) => y - {function}));\n    }}\n  }}\n  return out..sort((a, b) => b.compareTo(a));\n}}\n"
                    ));
                }
                (format!("lib/l{index}.dart"), text)
            })
            .collect();
        let files: Vec<(&str, &str)> = texts
            .iter()
            .map(|(file, text)| (file.as_str(), text.as_str()))
            .collect();
        let root = workspace(fixture, &files);
        let store = store();
        let measure = |label: &str, cache: bool| {
            let (host, took) = start_at(&root, &sdk, &store, cache);
            let (served, analyzed) = host.results();
            eprintln!(
                "{count} libraries, {label}: first round {took:?}, {served} served, {analyzed} analyzed, {}",
                rss(&host)
            );
            let rows = rows(&host);
            host.shutdown();
            (rows, served)
        };
        let (cold, _) = measure("cache cold", true);
        let (warm, served) = measure("cache warm", true);
        assert_eq!(served, count as u64);
        assert_eq!(warm, cold);
        let (off, _) = measure("cache off, byte store warm", false);
        assert_eq!(off, cold);
    }
}
