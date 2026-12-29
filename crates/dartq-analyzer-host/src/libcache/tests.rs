use std::path::{Path, PathBuf};

use rustc_hash::FxHashMap;

use super::workspace::{Inputs, Table, Workspace};
use super::{Hash, Probe};
use crate::pinned::Pinned;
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

    fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(rel)).expect("read")
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.dir.path().join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(path, text).expect("write");
    }

    fn snapshot(&self) -> crate::snapshot::Snapshot {
        let base = self.base();
        crate::snapshot::Snapshot::take(&[base.join("pkg")], None, &base.join("no-sdk"))
    }

    fn load(&mut self) -> Result<Workspace, super::Uncacheable> {
        let mut table = std::mem::take(&mut self.table);
        let loaded =
            self.with_inputs(|inputs, snapshot| Workspace::load(inputs, snapshot, &mut table));
        self.table = table;
        loaded
    }

    /// `then` over the tree as it stands.
    fn with_inputs<T>(&self, then: impl FnOnce(&Inputs<'_>, &crate::snapshot::Snapshot) -> T) -> T {
        let base = self.base();
        let roots = vec![base.join("pkg")];
        let sdk = base.join("no-sdk");
        let (snapshot, _) = crate::snapshot::Snapshot::take_with_plan(&roots, None, &sdk);
        let pinned = Pinned::take(&crate::pinned::dirs(&snapshot, None, &sdk, &sdk));
        let inputs = Inputs {
            base: &base,
            roots: &roots,
            packages: None,
            sdk_root: &sdk,
            sdk_version: "3.5.0",
            sdk_home: &sdk,
            pinned: &pinned,
        };
        then(&inputs, &snapshot)
    }

    fn keys(&mut self) -> FxHashMap<String, Hash> {
        let workspace = self.load().expect("cacheable");
        workspace
            .libraries()
            .iter()
            .map(|library| {
                let rel = &workspace.files[library.units[0] as usize].rel;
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
        .libraries()
        .iter()
        .map(|library| {
            library
                .units
                .iter()
                .map(|&at| workspace.files[at as usize].rel.as_str())
                .collect()
        })
        .collect();
    assert!(units.contains(&vec!["pkg/lib/d.dart", "pkg/lib/d_part.dart"]));
    // `c` does not include it: the analyzer analyzes it as a library.
    assert!(units.contains(&vec!["pkg/lib/orphan.dart"]));
    assert_eq!(workspace.libraries().len(), 5);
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
    assert_eq!(written, workspace.libraries().len() + 1);
    let Probe::Hit(hit) = super::probe(store.path(), &workspace, b"mode") else {
        panic!("a full hit");
    };
    assert_eq!(sorted(hit.clone()), sorted(map.clone()));
    // The pack a probe reads before the load is the one it files.
    let roots = vec![workspace.base.join("pkg")];
    assert_eq!(super::base(&roots).as_ref(), Some(&workspace.base));
    let shape = super::workspace::shape(&workspace.base, &roots, None);
    assert_eq!(shape, workspace.shape);
    let early = super::Pack::read_shape(store.path(), &workspace.base, &shape);
    let Probe::Hit(early) = super::probe_pack(early, &workspace, b"mode") else {
        panic!("a full hit from the pack read before the load");
    };
    assert_eq!(sorted(early), sorted(hit.clone()));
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
    // A persist with nothing new leaves the pack as it is; one by another
    // writer replaces the file, and the pack kept for it answers no more.
    let before = std::fs::read(pack.path()).expect("pack");
    assert_eq!(
        super::persist(store.path(), &workspace, b"mode", map.clone()).expect("persist"),
        0
    );
    assert_eq!(
        std::fs::read(pack.path()).expect("pack"),
        before,
        "not rewritten"
    );
    let foreign = super::Pack {
        v: super::PACK_VERSION,
        generation: 7,
        ..super::Pack::default()
    };
    super::write(
        &pack.path(),
        serde_json::to_string(&foreign).expect("a pack").as_bytes(),
    )
    .expect("write");
    let reread = super::Pack::read_shape(store.path(), &workspace.base, &shape).expect("a pack");
    assert_eq!((reread.generation, reread.entries.len()), (7, 0));
    assert!(matches!(
        super::probe(store.path(), &workspace, b"mode"),
        Probe::Miss(_)
    ));
    assert_eq!(
        super::persist(store.path(), &workspace, b"mode", map.clone()).expect("persist"),
        workspace.libraries().len() + 1
    );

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
    let mut table = Table::default();
    for round in 0..3 {
        let started = std::time::Instant::now();
        let (snapshot, _) = crate::snapshot::Snapshot::take_with_plan(&roots, None, &sdk_home);
        let pinned = Pinned::take(&crate::pinned::dirs(&snapshot, None, &sdk_root, &sdk_home));
        let walked = started.elapsed();
        let inputs = Inputs {
            base: &base,
            roots: &roots,
            packages: None,
            sdk_root: &sdk_root,
            sdk_version: "x",
            sdk_home: &sdk_home,
            pinned: &pinned,
        };
        let loaded = Workspace::load(&inputs, &snapshot, &mut table);
        let total = started.elapsed();
        match loaded {
            Ok(workspace) => eprintln!(
                "round {round}: walk {walked:?} total {total:?}: {} files, {} libraries",
                workspace.files.len(),
                workspace.libraries().len()
            ),
            Err(why) => eprintln!("round {round}: uncacheable ({}) after {total:?}", why.0),
        }
    }
}

/// A load that a file moving under its read fails keeps the facts of
/// every read that held: the next load reads only what moved.
#[test]
fn a_failed_load_keeps_what_it_read() {
    let fixture = Fixture::new();
    let base = fixture.base();
    let moved = base.join("pkg/lib/c.dart");
    let mut table = Table::default();
    let failed = fixture.with_inputs(|inputs, snapshot| {
        std::fs::write(&moved, "int c() { return 10; }\n").expect("rewrite");
        Workspace::load(inputs, snapshot, &mut table).map(|_| ())
    });
    let why = failed.expect_err("c.dart moved under the read");
    assert!(why.0.contains("moved under the read"), "{}", why.0);
    assert!(!table.knows(&moved), "the moved file stays unknown");
    assert!(
        table.knows(&base.join("pkg/lib/a.dart")),
        "a read that held stays"
    );
    assert!(table.dirty);
}

/// A tree learned ahead of its load loads after an edit moved one of its
/// files: the load keys the tree as learned, reading nothing it knows.
#[test]
fn a_learned_tree_loads_past_an_edit() {
    let fixture = Fixture::new();
    let cache = tempfile::tempdir().expect("cache");
    let mut kept = super::workspace::Kept::default();
    let loaded = fixture.with_inputs(|inputs, snapshot| {
        kept.learn(cache.path(), inputs, snapshot);
        fixture.write("pkg/lib/c.dart", "int c() { return 10; }\n");
        kept.load(cache.path(), inputs, snapshot, &|bug| panic!("{bug}"))
            .map(|_| ())
    });
    assert!(loaded.is_ok(), "{:?}", loaded.err().map(|why| why.0));
}

/// Every folder of a pub workspace outside a repository shares one facts
/// table; a repository root keeps its own.
#[test]
fn the_folders_of_a_workspace_share_a_facts_table() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(dir.path()).expect("canonical");
    let ws = base.join("ws");
    std::fs::create_dir_all(ws.join(".dart_tool")).expect("dart_tool");
    std::fs::write(ws.join(".dart_tool/package_config.json"), "{}").expect("config");
    std::fs::create_dir_all(ws.join("packages/a/lib")).expect("a");
    std::fs::create_dir_all(base.join("repo/.git")).expect("repo");
    assert_eq!(super::workspace::table_home(&ws.join("packages/a/lib")), ws);
    assert_eq!(super::workspace::table_home(&ws), ws);
    assert_eq!(
        super::workspace::table_home(&base.join("repo")),
        base.join("repo")
    );
    assert_eq!(
        super::workspace::table_home(&base.join("loose")),
        base.join("loose")
    );
}

/// A load derived from the last one is the full load, field for field,
/// through every kind of edit: a body, an API, imports and exports
/// added and removed, a cycle made and broken, a BOM, a language
/// version comment, two files at once, an edit undone, a missing target.
/// Edits a derivation does not take — a part directive, a non-Dart
/// file, a file added or deleted, a link, a missing target appearing —
/// fall to a full load, and the next edit derives again.
#[test]
fn a_derived_load_is_the_full_load() {
    let fixture = Fixture::new();
    fixture.write("pkg/lib/e.dart", "import 'gone.dart';\nint e = 1;\n");
    let full = |fixture: &Fixture| {
        fixture.with_inputs(|inputs, snapshot| {
            Workspace::load(inputs, snapshot, &mut Table::default())
        })
    };
    let mut last = full(&fixture).expect("cacheable");
    // (path, content — `None` deletes —, whether the load derives)
    let steps: &[(&str, Option<&str>, bool)] = &[
        ("pkg/lib/c.dart", Some("int c() { return 2; }\n"), true),
        (
            "pkg/lib/c.dart",
            Some("int c() => 2;\nint c2() => 3;\n"),
            true,
        ),
        (
            "pkg/lib/a.dart",
            Some("import 'b.dart';\nimport 'c.dart';\nint a() => b();\n"),
            true,
        ),
        ("pkg/lib/b.dart", Some("int b() { return 1; }\n"), true),
        (
            "pkg/lib/c.dart",
            Some("export 'b.dart';\nint c() => 2;\n"),
            true,
        ),
        (
            "pkg/lib/b.dart",
            Some("import 'a.dart';\nint b() { return 1; }\n"),
            true,
        ),
        (
            "pkg/lib/b.dart",
            Some("import 'a.dart';\nint b() { return 2; }\n"),
            true,
        ),
        (
            "pkg/lib/a.dart",
            Some("import 'b.dart';\nint a() => b();\nint a2 = 1;\n"),
            true,
        ),
        ("pkg/lib/b.dart", Some("int b() { return 2; }\n"), true),
        // A BOM: the signature does not take it, a full load refuses the
        // tree, and so does the derivation.
        (
            "pkg/lib/c.dart",
            Some("\u{feff}int c() { return 1; }\n"),
            true,
        ),
        ("pkg/lib/c.dart", Some("int c() { return 1; }\n"), true),
        (
            "pkg/lib/a.dart",
            Some("// @dart=2.19\nimport 'b.dart';\nint a() => b();\n"),
            true,
        ),
        (
            "pkg/lib/e.dart",
            Some("import 'gone.dart';\nimport 'also_gone.dart';\nint e = 1;\n"),
            true,
        ),
        ("pkg/lib/e.dart", Some("int e = 1;\n"), true),
        ("pkg/lib/d.dart", Some("library d;\n"), false),
        (
            "pkg/lib/d.dart",
            Some("library d;\npart 'd_part.dart';\n"),
            false,
        ),
        (
            "pkg/lib/d.dart",
            Some("library d;\npart 'd_part.dart';\nint d2 = 2;\n"),
            true,
        ),
        (
            "pkg/lib/c.dart",
            Some("part 'orphan.dart';\nint c() { return 1; }\n"),
            false,
        ),
        (
            "pkg/lib/c.dart",
            Some("part 'orphan.dart';\nint c() { return 5; }\n"),
            true,
        ),
        (
            "pkg/analysis_options.yaml",
            Some("linter:\n  rules: [avoid_print]\n"),
            false,
        ),
        (
            "pkg/pubspec.yaml",
            Some("name: app\nenvironment:\n  sdk: ^3.6.0\n"),
            false,
        ),
        (
            "pkg/lib/f.dart",
            Some("import 'a.dart';\nint f = 1;\n"),
            false,
        ),
        (
            "pkg/lib/f.dart",
            Some("import 'c.dart';\nint f = 1;\n"),
            true,
        ),
        ("pkg/lib/f.dart", None, false),
        (
            "pkg/lib/a.dart",
            Some("import 'missing.dart';\nint a() => 1;\n"),
            true,
        ),
        ("pkg/lib/missing.dart", Some("int m = 1;\n"), false),
    ];
    for (round, &(rel, text, derives)) in steps.iter().enumerate() {
        match text {
            Some(text) => fixture.write(rel, text),
            None => std::fs::remove_file(fixture.dir.path().join(rel)).expect("delete"),
        }
        let derived = fixture.with_inputs(|inputs, snapshot| last.derive_again(inputs, snapshot));
        let Ok(loaded) = full(&fixture) else {
            assert!(
                derived.is_none(),
                "round {round}: {rel} keyed where a full load refuses"
            );
            continue;
        };
        assert_eq!(derived.is_some(), derives, "round {round}: {rel}");
        if let Some(derived) = derived {
            assert_eq!(
                derived.same(&loaded),
                Vec::<&str>::new(),
                "round {round}: {rel}"
            );
            assert_eq!(derived.derived, Some(1), "round {round}: {rel}");
        }
        last = loaded;
    }
    // Two files at once, then both undone in place (their ctimes move).
    let (b, c) = (
        fixture.read("pkg/lib/b.dart"),
        fixture.read("pkg/lib/c.dart"),
    );
    fixture.write("pkg/lib/b.dart", "int b() => 9;\nint b2 = 1;\n");
    fixture.write("pkg/lib/c.dart", "part 'orphan.dart';\nint c() => 9;\n");
    for (round, read) in [(0, 2), (1, 2)] {
        let derived = fixture
            .with_inputs(|inputs, snapshot| last.derive_again(inputs, snapshot))
            .expect("derives");
        let loaded = full(&fixture).expect("cacheable");
        assert_eq!(
            derived.same(&loaded),
            Vec::<&str>::new(),
            "two files, round {round}"
        );
        assert_eq!(derived.derived, Some(read));
        fixture.write("pkg/lib/b.dart", &b);
        fixture.write("pkg/lib/c.dart", &c);
        if round == 1 {
            assert_eq!(
                derived.libraries(),
                last.libraries(),
                "undone, the keys are back"
            );
        }
    }
    // A missing target appearing outside the walk: a full load refuses
    // the tree, so no derivation may key it.
    fixture.write(
        "pkg/lib/e.dart",
        "import '../../outside/x.dart';\nint e = 1;\n",
    );
    let last = full(&fixture).expect("cacheable");
    fixture.write("outside/x.dart", "int x = 1;\n");
    assert!(full(&fixture).is_err());
    assert!(
        fixture
            .with_inputs(|inputs, snapshot| last.derive_again(inputs, snapshot))
            .is_none()
    );
}

/// The kept memo reaches the cache after a full load, and after a
/// derivation only once it read more files than a later process would
/// rather read again than wait for the write.
#[test]
fn the_memo_is_written_once_it_drifted() {
    let fixture = Fixture::new();
    let store = tempfile::tempdir().expect("store");
    let base = fixture.base();
    let memo = || {
        std::fs::read_dir(store.path().join("facts"))
            .into_iter()
            .flatten()
            .flatten()
            .find(|entry| entry.path().extension().is_some_and(|ext| ext == "memo"))
            .map(|entry| std::fs::read(entry.path()).expect("memo"))
    };
    let mut kept = super::workspace::Kept::default();
    let load = |kept: &mut super::workspace::Kept| {
        fixture.with_inputs(|inputs, snapshot| {
            let loaded = kept
                .load(store.path(), inputs, snapshot, &|bug| panic!("{bug}"))
                .expect("cacheable");
            kept.save(store.path(), &base);
            loaded.derived
        })
    };
    assert_eq!(load(&mut kept), None, "a full load");
    let written = memo().expect("written after a full load");
    for round in 0..64 {
        fixture.write(
            "pkg/lib/c.dart",
            &format!("int c() {{ return {round}; }}\n"),
        );
        assert_eq!(load(&mut kept), Some(1));
        assert_eq!(memo().as_ref(), Some(&written), "round {round}: not yet");
    }
    fixture.write("pkg/lib/c.dart", "int c() { return -1; }\n");
    assert_eq!(load(&mut kept), Some(1));
    assert_ne!(memo(), Some(written), "written past the drift");
    // A later process derives from the cache's memo.
    fixture.write("pkg/lib/a.dart", "import 'b.dart';\nint a() => b() + 1;\n");
    assert_eq!(load(&mut super::workspace::Kept::default()), Some(1));
}

/// A remembered load is the load while the tree's paths and non-Dart
/// files, the environment and the missing import targets hold — and
/// nothing once any moves.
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
    let pinned = Pinned::default();
    let inputs = Inputs {
        base: &base,
        roots: &roots,
        packages: None,
        sdk_root: &sdk,
        sdk_version: "3.5.0",
        sdk_home: &sdk,
        pinned: &pinned,
    };
    let snapshot = || crate::snapshot::Snapshot::take(&roots, None, &sdk);
    let keys = |workspace: &Workspace| -> Vec<Hash> {
        let mut keys: Vec<Hash> = workspace.libraries().iter().map(|l| l.key).collect();
        keys.push(workspace.inputs_key());
        keys.push(workspace.env());
        keys
    };
    let taken = snapshot();
    assert!(
        Workspace::remembered(store.path(), &inputs, &taken).is_none(),
        "no memo yet"
    );
    let loaded = Workspace::load(&inputs, &taken, &mut Table::default()).expect("cacheable");
    loaded.remember(store.path());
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
    // An edit moves an identity: the edited file alone is read again.
    fixture.write("pkg/lib/c.dart", "int c() { return 3; }\n");
    let taken = snapshot();
    let derived = Workspace::remembered(store.path(), &inputs, &taken).expect("derived");
    assert_eq!(derived.derived, Some(1));
    let full = Workspace::load(&inputs, &taken, &mut Table::default()).expect("cacheable");
    assert_eq!(derived.same(&full), Vec::<&str>::new());
    // A pubspec's named path appearing moves the environment.
    let taken = snapshot();
    let loaded = Workspace::load(&inputs, &taken, &mut Table::default()).expect("cacheable");
    loaded.remember(store.path());
    fixture.write(
        "pkg/pubspec.yaml",
        "name: app\nflutter:\n  assets:\n    - assets/\n",
    );
    let taken = snapshot();
    let loaded = Workspace::load(&inputs, &taken, &mut Table::default()).expect("cacheable");
    loaded.remember(store.path());
    fixture.write("pkg/assets/logo.png", "png");
    assert!(
        Workspace::remembered(store.path(), &inputs, &taken).is_none(),
        "the asset directory's listing is a leg"
    );
    // A missing import target appearing outside the walk.
    let taken = snapshot();
    let loaded = Workspace::load(&inputs, &taken, &mut Table::default()).expect("cacheable");
    loaded.remember(store.path());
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
    let snapshot = crate::snapshot::Snapshot::take(&roots, None, &sdk_home);
    let pinned = Pinned::take(&crate::pinned::dirs(&snapshot, None, &sdk_root, &sdk_home));
    let inputs = Inputs {
        base: &base,
        roots: &roots,
        packages: None,
        sdk_root: &sdk_root,
        sdk_version: "x",
        sdk_home: &sdk_home,
        pinned: &pinned,
    };
    let workspace = Workspace::load(&inputs, &snapshot, &mut Table::default()).expect("loads");
    let store = tempfile::tempdir().expect("store");
    workspace.remember(store.path());
    let remembered = Workspace::remembered(store.path(), &inputs, &snapshot).expect("remembered");
    assert_eq!(remembered.env(), workspace.env());
    assert_eq!(remembered.inputs_key(), workspace.inputs_key());
    assert!(
        remembered
            .libraries()
            .iter()
            .map(|l| l.key)
            .eq(workspace.libraries().iter().map(|l| l.key))
    );
    let again = crate::snapshot::Snapshot::take(&roots, None, &sdk_home);
    assert_eq!(again, snapshot, "a second walk");
    let reloaded = Workspace::load(&inputs, &again, &mut Table::default()).expect("loads");
    assert_eq!(
        reloaded.env(),
        workspace.env(),
        "a second load's environment"
    );
    let mut out = String::new();
    out.push_str(&format!(
        "env {}\ninputs {}\n",
        hex::encode(workspace.env()),
        hex::encode(workspace.inputs_key())
    ));
    for library in workspace.libraries() {
        out.push_str(&format!(
            "{} {}\n",
            workspace.files[library.units[0] as usize].rel,
            hex::encode(library.key)
        ));
    }
    std::fs::write(std::env::var("DARTQ_LIBCACHE_KEYS_OUT").expect("out"), out).expect("write");
}

/// The fixture's package config naming `extra` packages beside `app`:
/// `(name, absolute root)`.
fn configure(fixture: &Fixture, extra: &[(&str, &Path)]) {
    let mut packages = vec![
        r#"{"name":"app","rootUri":"../","packageUri":"lib/","languageVersion":"3.5"}"#.to_owned(),
    ];
    for (name, root) in extra {
        packages.push(format!(
            r#"{{"name":"{name}","rootUri":"file://{}","packageUri":"lib/","languageVersion":"3.5"}}"#,
            root.display()
        ));
    }
    fixture.write(
        "pkg/.dart_tool/package_config.json",
        &format!(
            r#"{{"configVersion":2,"packages":[{}]}}"#,
            packages.join(",")
        ),
    );
}

/// An in-place edit of anything the analyzer reads outside the walk — a
/// hosted or a git package in the pub cache, the SDK's libraries — moves
/// every key, and a remembered load no longer holds; a path dependency
/// outside the repository is walked, so its API edit moves its
/// importers.
#[test]
fn pinned_and_outside_inputs_move_the_keys() {
    let mut fixture = Fixture::new();
    let base = fixture.base();
    let outside = tempfile::tempdir().expect("outside");
    let outside = std::fs::canonicalize(outside.path()).expect("canonical");
    let hosted = base.join(".pub-cache/hosted/pub.dev/foo-1.0.0");
    let git = base.join(".pub-cache/git/bar-0123abcd");
    fixture.write(
        ".pub-cache/hosted/pub.dev/foo-1.0.0/lib/foo.dart",
        "int f() => 1;\n",
    );
    fixture.write(
        ".pub-cache/git/bar-0123abcd/lib/bar.dart",
        "int g() => 1;\n",
    );
    fixture.write("no-sdk/lib/core/core.dart", "class Object {}\n");
    std::fs::create_dir_all(outside.join("lib")).expect("dir");
    std::fs::write(outside.join("lib/out.dart"), "int o() => 1;\n").expect("write");
    configure(
        &fixture,
        &[("foo", &hosted), ("bar", &git), ("out", &outside)],
    );
    fixture.write(
        "pkg/lib/uses.dart",
        "import 'package:foo/foo.dart';\nimport 'package:bar/bar.dart';\nimport 'package:out/out.dart';\nint s = f() + g() + o();\n",
    );
    let every = |before: &FxHashMap<String, Hash>, after: &FxHashMap<String, Hash>| {
        moved(before, after).len() == before.len()
    };
    let start = fixture.keys();
    assert_eq!(start, fixture.keys(), "a reload keys the same");

    fixture.write(
        ".pub-cache/hosted/pub.dev/foo-1.0.0/lib/foo.dart",
        "String f() => 'x';\n",
    );
    let hosted_edit = fixture.keys();
    assert!(
        every(&start, &hosted_edit),
        "a hosted package edited in place"
    );

    fixture.write(
        ".pub-cache/git/bar-0123abcd/lib/bar.dart",
        "int g() => 2;\n",
    );
    let git_edit = fixture.keys();
    assert!(
        every(&hosted_edit, &git_edit),
        "a git package edited in place"
    );

    fixture.write(
        ".pub-cache/hosted/pub.dev/foo-1.0.0/lib/src/new.dart",
        "int n = 1;\n",
    );
    let added = fixture.keys();
    assert!(every(&git_edit, &added), "a file added to a pinned package");

    fixture.write(
        "no-sdk/lib/core/core.dart",
        "class Object { int get x => 1; }\n",
    );
    let sdk_edit = fixture.keys();
    assert!(every(&added, &sdk_edit), "the SDK edited in place");

    std::fs::write(outside.join("lib/out.dart"), "num o() => 1;\n").expect("write");
    let out_edit = fixture.keys();
    let out_moved = moved(&sdk_edit, &out_edit);
    assert_eq!(out_moved.len(), 2, "a path dependency: {out_moved:?}");
    assert!(out_moved[0].ends_with("/lib/out.dart") && out_moved[1] == "uses.dart");

    // A content-equal rewrite keeps the keys: the content is the leg.
    fixture.write(
        ".pub-cache/git/bar-0123abcd/lib/bar.dart",
        "int g() => 2;\n",
    );
    assert_eq!(fixture.keys(), out_edit, "the same bytes rewritten");

    // A remembered load holds only while the pinned identities do.
    let store = tempfile::tempdir().expect("store");
    let roots = vec![base.join("pkg")];
    let sdk = base.join("no-sdk");
    let snapshot = crate::snapshot::Snapshot::take(&roots, None, &sdk);
    let pinned = || Pinned::take(&crate::pinned::dirs(&snapshot, None, &sdk, &sdk));
    let taken = pinned();
    let inputs = |pinned| Inputs {
        base: &base,
        roots: &roots,
        packages: None,
        sdk_root: &sdk,
        sdk_version: "3.5.0",
        sdk_home: &sdk,
        pinned,
    };
    let loaded = Workspace::load(&inputs(&taken), &snapshot, &mut Table::default()).expect("loads");
    loaded.remember(store.path());
    assert!(Workspace::remembered(store.path(), &inputs(&taken), &snapshot).is_some());
    fixture.write(
        ".pub-cache/hosted/pub.dev/foo-1.0.0/lib/foo.dart",
        "String f() => 'y';\n",
    );
    let edited = pinned();
    assert!(Workspace::remembered(store.path(), &inputs(&edited), &snapshot).is_none());
    let reloaded =
        Workspace::load(&inputs(&edited), &snapshot, &mut Table::default()).expect("loads");
    assert_ne!(reloaded.env(), loaded.env());
    assert_ne!(reloaded.pinned, loaded.pinned);
}

/// A pub-cache target the pinned directories do not cover (outside a
/// package's `lib/`) makes the tree uncacheable.
#[test]
fn a_pinned_target_outside_the_pinned_dirs_is_uncacheable() {
    let mut fixture = Fixture::new();
    let hosted = fixture.base().join(".pub-cache/hosted/pub.dev/foo-1.0.0");
    fixture.write(
        ".pub-cache/hosted/pub.dev/foo-1.0.0/lib/foo.dart",
        "int f() => 1;\n",
    );
    fixture.write(
        ".pub-cache/hosted/pub.dev/foo-1.0.0/tool/t.dart",
        "int t = 1;\n",
    );
    configure(&fixture, &[("foo", &hosted)]);
    fixture.write(
        "pkg/lib/uses.dart",
        "import 'package:foo/foo.dart';\nint s = f();\n",
    );
    assert!(fixture.load().is_ok());
    fixture.write(
        "pkg/lib/uses.dart",
        &format!(
            "import '{}';\nint s = t;\n",
            hosted.join("tool/t.dart").display()
        ),
    );
    assert!(fixture.load().is_err());
}

/// An edit undone during an analysis — the bytes, the size and the
/// mtime put back — leaves every stamp and key as it was, but not the
/// proof the writes are held to: the ctime moved.
#[test]
fn an_edit_undone_moves_the_proof() {
    let mut fixture = Fixture::new();
    let before = fixture.load().expect("cacheable");
    let stamps = fixture.snapshot().stamps();
    let path = fixture.base().join("pkg/lib/c.dart");
    let mtime = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .expect("mtime");
    std::thread::sleep(std::time::Duration::from_millis(20));
    let original = std::fs::read(&path).expect("read");
    std::fs::write(&path, "int c() { return 2; }\n").expect("edit");
    std::fs::write(&path, &original).expect("undo");
    std::fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|file| file.set_modified(mtime))
        .expect("mtime back");
    let after = fixture.load().expect("cacheable");
    assert_eq!(fixture.snapshot().stamps(), stamps, "the stamps hold");
    assert_eq!(after.env(), before.env());
    assert!(
        after
            .libraries()
            .iter()
            .map(|library| library.key)
            .eq(before.libraries().iter().map(|library| library.key)),
        "the keys hold"
    );
    assert_ne!(after.proof, before.proof, "the proof does not");
}

#[test]
fn the_base_of_a_file_root_outside_a_repository_is_its_folder() {
    let dir = tempfile::tempdir().expect("tmp");
    let root = dir.path().canonicalize().expect("canonical");
    std::fs::write(root.join("a.dart"), "").expect("write");
    assert_eq!(super::base(&[root.join("a.dart")]), Some(root.clone()));
    assert_eq!(super::base(std::slice::from_ref(&root)), Some(root.clone()));
    std::fs::create_dir(root.join(".git")).expect("git");
    std::fs::create_dir(root.join("lib")).expect("lib");
    std::fs::write(root.join("lib/b.dart"), "").expect("write");
    assert_eq!(super::base(&[root.join("lib/b.dart")]), Some(root));
}

#[test]
fn the_base_is_respelled_only_where_a_path_starts() {
    let base = "/tmp/pb";
    let rebased = |text: &str| super::rebased(text, base);
    let placeholder = super::PLACEHOLDER_TEXT;
    assert_eq!(
        rebased("/tmp/pb/lib/a.dart"),
        Some(format!("{placeholder}lib/a.dart"))
    );
    assert_eq!(
        rebased("see /tmp/pb/a.dart and file:///tmp/pb/b.dart\n/tmp/pb/c"),
        Some(format!(
            "see {placeholder}a.dart and file://{placeholder}b.dart\n{placeholder}c"
        ))
    );
    // Another directory whose spelling holds the base's.
    assert_eq!(
        rebased("/private/tmp/pb/a.dart"),
        Some("/private/tmp/pb/a.dart".into())
    );
    assert_eq!(rebased("/tmp/pb2/a.dart"), Some("/tmp/pb2/a.dart".into()));
    assert_eq!(rebased("/tmp/pb.bak/a"), Some("/tmp/pb.bak/a".into()));
    assert_eq!(
        rebased("/private/tmp/pb/a /tmp/pb/b"),
        Some(format!("/private/tmp/pb/a {placeholder}b"))
    );
    // The base itself cannot be respelled.
    assert_eq!(rebased("in /tmp/pb."), None);
    assert_eq!(rebased("'/tmp/pb'"), None);
    assert_eq!(rebased("/tmp/pb"), None);
}

/// A row naming a directory whose spelling holds the base's is stored
/// and served as it was written.
#[test]
fn a_path_holding_the_bases_spelling_round_trips() {
    let mut fixture = Fixture::new();
    let store = tempfile::tempdir().expect("store");
    let workspace = fixture.load().expect("cacheable");
    let lib = workspace.base.join("pkg/lib");
    let other = format!("/private{}/elsewhere.dart", workspace.base.display());
    let map = vec![CachedFile {
        path: lib.join("a.dart").display().to_string().into(),
        rows: vec![row(&lib.join("a.dart"), &format!("see {other}"), None)],
        served: true,
    }];
    super::persist(store.path(), &workspace, b"mode", map.clone()).expect("persist");
    let Probe::Hit(hit) = super::probe(store.path(), &workspace, b"mode") else {
        panic!("a full hit");
    };
    let served: Vec<CachedFile> = hit
        .into_iter()
        .filter(|file| !file.rows.is_empty())
        .collect();
    assert_eq!(served, map);
}

/// Persists racing on one pack keep every entry.
#[test]
fn concurrent_persists_lose_no_entry() {
    let store = tempfile::tempdir().expect("store");
    // Four trees' entries fit the pack's cap.
    let workspaces: Vec<(Fixture, Workspace)> = (0..4)
        .map(|at| {
            let mut fixture = Fixture::new();
            fixture.write("pkg/lib/c.dart", &format!("int c() {{ return {at}; }}\n"));
            let workspace = fixture.load().expect("cacheable");
            (fixture, workspace)
        })
        .collect();
    std::thread::scope(|scope| {
        for (_, workspace) in &workspaces {
            scope.spawn(|| {
                super::persist(store.path(), workspace, b"mode", Vec::new()).expect("persist")
            });
        }
    });
    for (_, workspace) in &workspaces {
        assert!(
            matches!(
                super::probe(store.path(), workspace, b"mode"),
                Probe::Hit(_)
            ),
            "every tree's entries"
        );
    }
}

/// An entry found to contradict the server is dropped with the rest of
/// its tree's under that mode: the next probe misses (an inconsistent
/// entry, injected here, never answers again), other modes' entries
/// stay, and a later persist writes the tree afresh.
#[test]
fn a_forgotten_tree_misses_until_written_again() {
    let mut fixture = Fixture::new();
    let store = tempfile::tempdir().expect("store");
    let workspace = fixture.load().expect("cacheable");
    let a = workspace.base.join("pkg/lib/a.dart");
    let map = |message: &str| {
        vec![CachedFile {
            path: a.display().to_string().into(),
            rows: vec![row(&a, message, None)],
            served: true,
        }]
    };
    super::persist(store.path(), &workspace, b"mode", map("injected")).expect("persist");
    super::persist(store.path(), &workspace, b"other", map("right")).expect("persist");
    assert!(matches!(
        super::probe(store.path(), &workspace, b"mode"),
        Probe::Hit(_)
    ));
    let dropped = super::forget(store.path(), &workspace, b"mode").expect("forget");
    assert_eq!(dropped, workspace.libraries().len() + 1);
    assert!(matches!(
        super::probe(store.path(), &workspace, b"mode"),
        Probe::Miss(_)
    ));
    assert!(matches!(
        super::probe(store.path(), &workspace, b"other"),
        Probe::Hit(_)
    ));
    assert_eq!(
        super::forget(store.path(), &workspace, b"mode").expect("forget"),
        0
    );
    super::persist(store.path(), &workspace, b"mode", map("right")).expect("persist");
    let Probe::Hit(hit) = super::probe(store.path(), &workspace, b"mode") else {
        panic!("written afresh");
    };
    assert_eq!(sorted(hit), sorted(map("right")));
}

/// The kept packs stay a small LRU: past [`super::KEPT_PACKS`] the least
/// recently used goes, a hit moves its pack to the back, and a pack
/// answers only under the identity its file had.
#[test]
fn the_kept_packs_are_a_bounded_lru() {
    use std::sync::Arc;

    let mut kept = super::Kept(Vec::new());
    let key = |n: usize| {
        (
            PathBuf::from(format!("/c/packs/{n}.json")),
            PathBuf::from("/w"),
        )
    };
    for n in 0..super::KEPT_PACKS {
        kept.insert(key(n), [n as u64; 5], Arc::new(super::Pack::default()));
    }
    // Pack 0 is used again: pack 1 is now the least recently used.
    assert!(kept.get(&key(0).0, &key(0).1, [0; 5]).is_some());
    assert!(
        kept.get(&key(0).0, &key(0).1, [9; 5]).is_none(),
        "another identity"
    );
    kept.insert(key(99), [99; 5], Arc::new(super::Pack::default()));
    assert_eq!(kept.0.len(), super::KEPT_PACKS);
    assert!(
        kept.get(&key(1).0, &key(1).1, [1; 5]).is_none(),
        "the LRU pack went"
    );
    assert!(kept.get(&key(0).0, &key(0).1, [0; 5]).is_some());
    assert!(kept.get(&key(99).0, &key(99).1, [99; 5]).is_some());
}
