use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

use super::workspace::{Inputs, Table, Workspace};
use super::{Hash, Probe};
use crate::report::Row;
use crate::server::CachedFile;

/// A repository with one package: `a` imports `b` imports `c`, `d` has a
/// part, `orphan` names `c` as its library without `c` including it.
struct Fixture {
    dir: tempfile::TempDir,
    table: Table,
}

const FILES: &[(&str, &str)] = &[
    (
        "pkg/pubspec.yaml",
        "name: app\nenvironment:\n  sdk: ^3.5.0\n",
    ),
    ("pkg/analysis_options.yaml", "linter:\n  rules: []\n"),
    (
        "pkg/.dart_tool/package_config.json",
        r#"{"configVersion":2,"packages":[{"name":"app","rootUri":"../","packageUri":"lib/","languageVersion":"3.5"}]}"#,
    ),
    ("pkg/lib/a.dart", "import 'b.dart';\nint a() => b();\n"),
    (
        "pkg/lib/b.dart",
        "import 'package:app/c.dart';\nint b() { return c(); }\n",
    ),
    ("pkg/lib/c.dart", "int c() { return 1; }\n"),
    ("pkg/lib/d.dart", "library d;\npart 'd_part.dart';\n"),
    ("pkg/lib/d_part.dart", "part of 'd.dart';\nint d = 1;\n"),
    ("pkg/lib/orphan.dart", "part of 'c.dart';\nint o = 1;\n"),
];

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(".git")).expect("git dir");
        let fixture = Self {
            dir,
            table: Table::default(),
        };
        for (rel, text) in FILES {
            fixture.write(rel, text);
        }
        fixture
    }

    fn base(&self) -> PathBuf {
        std::fs::canonicalize(self.dir.path()).expect("canonical")
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.dir.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, text).expect("write");
    }

    fn load(&mut self) -> Result<Workspace, super::Uncacheable> {
        let base = self.base();
        let roots = vec![base.join("pkg")];
        let sdk = base.join("no-sdk");
        let (snapshot, _) = crate::snapshot::Snapshot::take_with_plan(&roots, None, &sdk);
        let inputs = Inputs {
            base: &base,
            roots: &roots,
            packages: None,
            sdk_root: &sdk,
            sdk_version: "3.5.0",
            sdk_home: &sdk,
        };
        Workspace::load(&inputs, &snapshot, &mut self.table)
    }

    fn keys(&mut self) -> FxHashMap<String, Hash> {
        let workspace = self.load().expect("cacheable");
        workspace
            .libraries
            .iter()
            .map(|library| {
                let rel = &workspace.files[library.units[0]].rel;
                (rel.trim_start_matches("pkg/lib/").to_owned(), library.key)
            })
            .collect()
    }
}

/// Which library keys an edit moves.
fn moved(before: &FxHashMap<String, Hash>, after: &FxHashMap<String, Hash>) -> Vec<String> {
    let mut out: Vec<String> = before
        .iter()
        .filter(|(rel, key)| after.get(*rel) != Some(key))
        .map(|(rel, _)| rel.clone())
        .collect();
    out.sort();
    out
}

#[test]
fn parts_belong_to_the_library_that_includes_and_names_them() {
    let mut fixture = Fixture::new();
    let workspace = fixture.load().expect("cacheable");
    let units: Vec<Vec<&str>> = workspace
        .libraries
        .iter()
        .map(|library| {
            library
                .units
                .iter()
                .map(|&at| workspace.files[at].rel.as_str())
                .collect()
        })
        .collect();
    assert!(units.contains(&vec!["pkg/lib/d.dart", "pkg/lib/d_part.dart"]));
    // `c` does not include it: the analyzer analyzes it as a library.
    assert!(units.contains(&vec!["pkg/lib/orphan.dart"]));
    assert_eq!(workspace.libraries.len(), 5);
}

/// A body edit moves only its own library's key; an API edit moves the
/// library and every library that reaches it; an options edit moves all.
#[test]
fn keys_follow_the_api_closure() {
    let mut fixture = Fixture::new();
    let base = fixture.keys();
    assert_eq!(base, fixture.keys(), "a reload keys the same");

    fixture.write("pkg/lib/c.dart", "int c() { return 2 + 0; }\n");
    let body = fixture.keys();
    assert_eq!(moved(&base, &body), ["c.dart"]);

    fixture.write("pkg/lib/c.dart", "num c() { return 2; }\n");
    let api = fixture.keys();
    assert_eq!(
        moved(&body, &api),
        ["a.dart", "b.dart", "c.dart", "orphan.dart"]
    );

    fixture.write(
        "pkg/lib/d_part.dart",
        "part of 'd.dart';\nint d = 1; // note\n",
    );
    assert_eq!(
        moved(&api, &fixture.keys()),
        ["d.dart"],
        "a part's content is its library's"
    );

    let before = fixture.keys();
    fixture.write(
        "pkg/analysis_options.yaml",
        "linter:\n  rules: [avoid_print]\n",
    );
    assert_eq!(
        moved(&before, &fixture.keys()).len(),
        before.len(),
        "options"
    );

    let before = fixture.keys();
    fixture.write(
        "pkg/pubspec.yaml",
        "name: app\nenvironment:\n  sdk: ^3.6.0\n",
    );
    assert_eq!(
        moved(&before, &fixture.keys()).len(),
        before.len(),
        "pubspec"
    );

    // A missing import target becoming present moves its importer.
    let before = fixture.keys();
    fixture.write(
        "pkg/lib/c.dart",
        "import 'gone.dart';\nnum c() { return 2; }\n",
    );
    let missing = fixture.keys();
    fixture.write("pkg/lib/gone.dart", "int g = 1;\n");
    let present = fixture.keys();
    assert!(moved(&before, &missing).contains(&"c.dart".to_owned()));
    assert!(moved(&missing, &present).contains(&"c.dart".to_owned()));
}

#[test]
fn unparsable_files_make_the_tree_uncacheable() {
    let mut fixture = Fixture::new();
    fixture.write("pkg/lib/c.dart", "int c( {\n");
    assert!(fixture.load().is_err());
}

fn row(file: &Path, message: &str, context: Option<&Path>) -> Row {
    let context: Vec<serde_json::Value> = context
        .into_iter()
        .map(|path| {
            serde_json::json!({
                "message": "declared here",
                "location": {"file": path.display().to_string(), "offset": 4, "length": 1},
            })
        })
        .collect();
    serde_json::from_value(serde_json::json!({
        "severity": "WARNING",
        "type": "STATIC_WARNING",
        "location": {"file": file.display().to_string(), "offset": 0, "length": 3,
                     "startLine": 1, "startColumn": 1, "endLine": 1, "endColumn": 4},
        "message": message,
        "code": "some_code",
        "contextMessages": context,
    }))
    .expect("a row")
}

fn sorted(mut files: Vec<CachedFile>) -> Vec<CachedFile> {
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
}

/// Entries round-trip into the error map they were written from — paths
/// respelled under the base, the plugin mode a leg of every key — and a
/// row pointing into another file pins that file's content.
#[test]
fn entries_round_trip_and_pin_what_their_rows_point_at() {
    let mut fixture = Fixture::new();
    let store = tempfile::tempdir().expect("store");
    let workspace = fixture.load().expect("cacheable");
    let lib = workspace.base.join("pkg/lib");
    let map = vec![
        CachedFile {
            path: lib.join("a.dart").display().to_string().into(),
            rows: vec![row(
                &lib.join("a.dart"),
                &format!("see {}", lib.join("b.dart").display()),
                Some(&lib.join("b.dart")),
            )],
            served: true,
        },
        CachedFile {
            path: lib.join("c.dart").display().to_string().into(),
            rows: Vec::new(),
            served: true,
        },
        CachedFile {
            path: lib.join("d_part.dart").display().to_string().into(),
            rows: vec![row(&lib.join("d_part.dart"), "plugin row", None)],
            served: false,
        },
        CachedFile {
            path: workspace
                .base
                .join("pkg/pubspec.yaml")
                .display()
                .to_string()
                .into(),
            rows: vec![row(&workspace.base.join("pkg/pubspec.yaml"), "yaml", None)],
            served: true,
        },
    ];
    let written = super::persist(store.path(), &workspace, b"mode", map.clone()).expect("persist");
    assert_eq!(written, workspace.libraries.len() + 1);
    let Probe::Hit(hit) = super::probe(store.path(), &workspace, b"mode") else {
        panic!("a full hit");
    };
    assert_eq!(sorted(hit.clone()), sorted(map.clone()));
    let render = |files: Vec<CachedFile>| crate::server::render_cached(files, &[], None, dummy);
    assert_eq!(render(hit), render(map.clone()), "the same report bytes");
    assert!(matches!(
        super::probe(store.path(), &workspace, b"other"),
        Probe::Miss(_)
    ));
    // The pack stores no absolute spelling of the base.
    let pack = std::fs::read_dir(store.path().join("packs"))
        .expect("packs")
        .flatten()
        .next()
        .expect("a pack");
    let text = std::fs::read_to_string(pack.path()).expect("pack");
    assert!(!text.contains(&workspace.base.display().to_string()));

    // `b` keeps every key but `a`'s row points into it.
    fixture.write(
        "pkg/lib/b.dart",
        "import 'package:app/c.dart';\nint b() { return c() + 0; }\n",
    );
    let edited = fixture.load().expect("cacheable");
    assert!(matches!(
        super::probe(store.path(), &edited, b"mode"),
        Probe::Miss(why) if why.contains("b.dart")
    ));

    // A map naming a file the load did not read writes nothing.
    let mut stray = map;
    stray.push(CachedFile {
        path: "/elsewhere/x.dart".into(),
        rows: Vec::new(),
        served: true,
    });
    assert!(super::persist(store.path(), &workspace, b"mode", stray).is_err());
}

fn dummy(_: &[&Row], _: &crate::face::Face) -> crate::face::FaceRender {
    unreachable!("the report face renders without the writer")
}

#[test]
fn the_switch_resolves_env_over_project_over_global() {
    assert!(super::enabled_with(None, None, None), "on by default");
    assert!(!super::enabled_with(Some("0"), None, None));
    assert!(super::enabled_with(Some("1"), None, None));
    let on = "analyzer:\n  official:\n    library_cache: true\n";
    let off = "analyzer:\n  official:\n    library_cache: false\n";
    assert!(super::enabled_with(None, Some(on), None));
    assert!(!super::enabled_with(None, Some(on), Some(off)));
    assert!(!super::enabled_with(Some("0"), Some(on), Some(on)));
}

/// Times a load of the tree under `DARTQ_LIBCACHE_BENCH` (a root; the
/// base is its repository): the walk, the read and the keys, cold and
/// with the facts table warm.
#[test]
#[ignore = "a measurement over an external tree"]
fn bench_load() {
    let Some(root) = std::env::var_os("DARTQ_LIBCACHE_BENCH").map(PathBuf::from) else {
        return;
    };
    let sdk_root = PathBuf::from(std::env::var("DART_SDK").expect("DART_SDK"));
    let roots = vec![root];
    let base = super::base(&roots).expect("a base");
    let sdk_home = sdk_root.ancestors().nth(3).expect("flutter").to_path_buf();
    let inputs = Inputs {
        base: &base,
        roots: &roots,
        packages: None,
        sdk_root: &sdk_root,
        sdk_version: "x",
        sdk_home: &sdk_home,
    };
    let mut table = Table::default();
    for round in 0..3 {
        let started = std::time::Instant::now();
        let (snapshot, _) = crate::snapshot::Snapshot::take_with_plan(&roots, None, &sdk_home);
        let walked = started.elapsed();
        let loaded = Workspace::load(&inputs, &snapshot, &mut table);
        let total = started.elapsed();
        match loaded {
            Ok(workspace) => eprintln!(
                "round {round}: walk {walked:?} total {total:?}: {} files, {} libraries",
                workspace.files.len(),
                workspace.libraries.len()
            ),
            Err(why) => eprintln!("round {round}: uncacheable ({}) after {total:?}", why.0),
        }
    }
}

/// A remembered load is the load while the tree, the environment and the
/// missing import targets hold — and nothing once any moves.
#[test]
fn a_remembered_load_holds_only_while_its_inputs_do() {
    let fixture = Fixture::new();
    fixture.write(
        "pkg/lib/e.dart",
        "import '../../outside/x.dart';\nint e = 1;\n",
    );
    let store = tempfile::tempdir().expect("store");
    let base = fixture.base();
    let roots = vec![base.join("pkg")];
    let sdk = base.join("no-sdk");
    let inputs = Inputs {
        base: &base,
        roots: &roots,
        packages: None,
        sdk_root: &sdk,
        sdk_version: "3.5.0",
        sdk_home: &sdk,
    };
    let snapshot = || crate::snapshot::Snapshot::take(&roots, None, &sdk);
    let keys = |workspace: &Workspace| -> Vec<Hash> {
        let mut keys: Vec<Hash> = workspace.libraries.iter().map(|l| l.key).collect();
        keys.push(workspace.inputs_key);
        keys.push(workspace.env);
        keys
    };
    let taken = snapshot();
    assert!(
        Workspace::remembered(store.path(), &inputs, &taken).is_none(),
        "no memo yet"
    );
    let loaded = Workspace::load(&inputs, &taken, &mut Table::default()).expect("cacheable");
    loaded.remember(store.path(), &inputs, &taken);
    let remembered = Workspace::remembered(store.path(), &inputs, &taken).expect("remembered");
    assert_eq!(keys(&remembered), keys(&loaded));
    assert_eq!(
        remembered
            .files
            .iter()
            .map(|f| (&f.rel, f.hash))
            .collect::<Vec<_>>(),
        loaded
            .files
            .iter()
            .map(|f| (&f.rel, f.hash))
            .collect::<Vec<_>>()
    );
    // An edit moves an identity.
    fixture.write("pkg/lib/c.dart", "int c() { return 3; }\n");
    assert!(Workspace::remembered(store.path(), &inputs, &snapshot()).is_none());
    // A pubspec's named path appearing moves the environment.
    let taken = snapshot();
    let loaded = Workspace::load(&inputs, &taken, &mut Table::default()).expect("cacheable");
    loaded.remember(store.path(), &inputs, &taken);
    fixture.write(
        "pkg/pubspec.yaml",
        "name: app\nflutter:\n  assets:\n    - assets/\n",
    );
    let taken = snapshot();
    let loaded = Workspace::load(&inputs, &taken, &mut Table::default()).expect("cacheable");
    loaded.remember(store.path(), &inputs, &taken);
    fixture.write("pkg/assets/logo.png", "png");
    assert!(
        Workspace::remembered(store.path(), &inputs, &taken).is_none(),
        "the asset directory's listing is a leg"
    );
    // A missing import target appearing outside the walk.
    let taken = snapshot();
    let loaded = Workspace::load(&inputs, &taken, &mut Table::default()).expect("cacheable");
    loaded.remember(store.path(), &inputs, &taken);
    assert!(Workspace::remembered(store.path(), &inputs, &taken).is_some());
    fixture.write("outside/x.dart", "int x = 1;\n");
    assert!(Workspace::remembered(store.path(), &inputs, &taken).is_none());
    assert!(Workspace::load(&inputs, &taken, &mut Table::default()).is_err());
}

/// Prints the library keys of the tree under `DARTQ_LIBCACHE_KEYS` (a
/// root) to the file `DARTQ_LIBCACHE_KEYS_OUT`, one `rel key` line each.
#[test]
#[ignore = "a measurement over an external tree"]
fn dump_keys() {
    let Some(root) = std::env::var_os("DARTQ_LIBCACHE_KEYS").map(PathBuf::from) else {
        return;
    };
    let sdk_root = PathBuf::from(std::env::var("DART_SDK").expect("DART_SDK"));
    let roots = vec![root];
    let base = super::base(&roots).expect("a base");
    let sdk_home = sdk_root.ancestors().nth(3).expect("flutter").to_path_buf();
    let inputs = Inputs {
        base: &base,
        roots: &roots,
        packages: None,
        sdk_root: &sdk_root,
        sdk_version: "x",
        sdk_home: &sdk_home,
    };
    let snapshot = crate::snapshot::Snapshot::take(&roots, None, &sdk_home);
    let workspace = Workspace::load(&inputs, &snapshot, &mut Table::default()).expect("loads");
    let store = tempfile::tempdir().expect("store");
    workspace.remember(store.path(), &inputs, &snapshot);
    let remembered = Workspace::remembered(store.path(), &inputs, &snapshot).expect("remembered");
    assert_eq!(remembered.env, workspace.env);
    assert_eq!(remembered.inputs_key, workspace.inputs_key);
    assert!(
        remembered
            .libraries
            .iter()
            .map(|l| l.key)
            .eq(workspace.libraries.iter().map(|l| l.key))
    );
    let again = crate::snapshot::Snapshot::take(&roots, None, &sdk_home);
    assert_eq!(again, snapshot, "a second walk");
    let reloaded = Workspace::load(&inputs, &again, &mut Table::default()).expect("loads");
    assert_eq!(reloaded.env, workspace.env, "a second load's environment");
    let mut out = String::new();
    out.push_str(&format!(
        "env {}\ninputs {}\n",
        hex::encode(workspace.env),
        hex::encode(workspace.inputs_key)
    ));
    for library in &workspace.libraries {
        out.push_str(&format!(
            "{} {}\n",
            workspace.files[library.units[0]].rel,
            hex::encode(library.key)
        ));
    }
    std::fs::write(std::env::var("DARTQ_LIBCACHE_KEYS_OUT").expect("out"), out).expect("write");
}
