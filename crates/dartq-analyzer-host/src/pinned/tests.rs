use std::path::{Path, PathBuf};

use super::{Pinned, dirs};
use crate::snapshot::Snapshot;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
    std::fs::write(path, text).expect("write");
}

fn digest(pinned: &Pinned) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    pinned.fold(&mut hasher);
    *hasher.finalize().as_bytes()
}

/// A package whose config names a pub-cache package, a path dependency
/// outside the walk and itself, beside an SDK.
fn tree(base: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let app = base.join("app");
    let cache = base.join(".pub-cache/hosted/foo-1.0.0");
    let sdk = base.join("sdk");
    write(&app.join("lib/a.dart"), "int a = 1;\n");
    write(&cache.join("lib/foo.dart"), "int f() => 1;\n");
    write(&cache.join("lib/src/notes.txt"), "-");
    write(&cache.join("test/foo_test.dart"), "void main() {}\n");
    write(&sdk.join("lib/core/core.dart"), "class Object {}\n");
    write(&base.join("dep/lib/dep.dart"), "int d = 1;\n");
    write(
        &app.join(".dart_tool/package_config.json"),
        &format!(
            r#"{{"configVersion":2,"packages":[{{"name":"app","rootUri":"../"}},{{"name":"foo","rootUri":"file://{}","packageUri":"lib/"}},{{"name":"dep","rootUri":"../../dep"}}]}}"#,
            cache.display()
        ),
    );
    (app, cache, sdk)
}

#[test]
fn the_pinned_dirs_are_the_pub_cache_packages_and_the_sdk_lib() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(dir.path()).expect("canonical");
    let (app, cache, sdk) = tree(&base);
    let snapshot = Snapshot::take(std::slice::from_ref(&app), None, &sdk);
    let found = dirs(&snapshot, None, &sdk, &sdk);
    assert_eq!(found, vec![cache.join("lib"), sdk.join("lib")]);
    let pinned = Pinned::take(&found);
    let files: Vec<&Path> = pinned.entries().map(|(path, _)| path).collect();
    assert_eq!(
        files,
        vec![
            cache.join("lib/foo.dart").as_path(),
            sdk.join("lib/core/core.dart").as_path()
        ]
    );
    assert!(pinned.covers(&cache.join("lib/src/x.dart")));
    assert!(!pinned.covers(&cache.join("test/foo_test.dart")));
    assert!(!pinned.covers(&base.join("dep/lib/dep.dart")));
}

#[test]
fn an_in_place_edit_or_a_new_file_moves_the_proof() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(dir.path()).expect("canonical");
    let (app, cache, sdk) = tree(&base);
    let snapshot = Snapshot::take(std::slice::from_ref(&app), None, &sdk);
    let found = dirs(&snapshot, None, &sdk, &sdk);
    let first = Pinned::take(&found);
    assert_eq!(digest(&Pinned::take(&found)), digest(&first), "unchanged");
    write(&cache.join("lib/foo.dart"), "String f() => 'x';\n");
    let edited = Pinned::take(&found);
    assert_ne!(digest(&edited), digest(&first), "an in-place edit");
    write(&sdk.join("lib/core/extra.dart"), "int e = 1;\n");
    assert_ne!(digest(&Pinned::take(&found)), digest(&edited), "a new file");
}

/// An asset only a resolution variant holds: a file added beside it
/// leaves the proof — the resident server's — as it was; the variant
/// vanishing or another appearing moves it.
#[test]
fn only_a_variant_asset_moves_the_proof() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(dir.path()).expect("canonical");
    let (app, _, sdk) = tree(&base);
    write(
        &app.join("pubspec.yaml"),
        "name: app\nflutter:\n  assets:\n    - img/b.png\n",
    );
    write(&app.join("img/2.0x/b.png"), "png");
    let snapshot = Snapshot::take(std::slice::from_ref(&app), None, &sdk);
    let found = dirs(&snapshot, None, &sdk, &sdk);
    let proof =
        || digest(&Pinned::take(&found).reading(&crate::pubspec_paths::Reads::of(&snapshot)));
    let first = proof();
    write(&app.join("img/c.png"), "png");
    write(&app.join("img/2.0x/c.png"), "png");
    write(&app.join("notes.txt"), "-");
    assert_eq!(proof(), first, "files beside the asset");
    std::fs::remove_file(app.join("img/2.0x/b.png")).expect("rm");
    let gone = proof();
    assert_ne!(gone, first, "the variant gone");
    write(&app.join("img/3.0x/b.png"), "png");
    assert_ne!(proof(), gone, "another variant");
}

#[cfg(unix)]
#[test]
fn a_symlinked_dir_is_followed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(dir.path()).expect("canonical");
    write(&base.join("real/x.dart"), "int x = 1;\n");
    std::fs::create_dir_all(base.join("pkg/lib")).expect("dir");
    std::os::unix::fs::symlink(base.join("real"), base.join("pkg/lib/linked")).expect("link");
    let pinned = Pinned::take(&[base.join("pkg/lib")]);
    let files: Vec<&Path> = pinned.entries().map(|(path, _)| path).collect();
    assert_eq!(files, vec![base.join("pkg/lib/linked/x.dart").as_path()]);
}

/// The walk's cost over a real tree: `DARTQ_PINNED_BENCH=<package dir>`.
#[test]
#[ignore]
fn bench_pinned_walk() {
    let Some(root) = std::env::var_os("DARTQ_PINNED_BENCH").map(PathBuf::from) else {
        return;
    };
    let sdk = PathBuf::from(std::env::var_os("DARTQ_PINNED_SDK").expect("DARTQ_PINNED_SDK"));
    let home = sdk.ancestors().nth(3).expect("an SDK home").to_path_buf();
    let snapshot = Snapshot::take(std::slice::from_ref(&root), None, &home);
    let found = dirs(&snapshot, None, &sdk, &home);
    for round in 0..5 {
        let at = std::time::Instant::now();
        let pinned = Pinned::take(&found);
        println!(
            "round {round}: {} dirs, {} files, {:?}",
            found.len(),
            pinned.len(),
            at.elapsed()
        );
    }
}
