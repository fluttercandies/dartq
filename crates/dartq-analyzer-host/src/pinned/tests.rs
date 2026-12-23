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

#[test]
fn a_dir_inside_another_is_left_out() {
    let dirs = [
        "/c/b-c", "/c/b/x/y", "/a", "/c/b", "/a/z", "/c/b/x", "/c/bb", "/c/b",
    ]
    .map(PathBuf::from)
    .to_vec();
    assert_eq!(
        super::outermost(dirs),
        ["/a", "/c/b", "/c/b-c", "/c/bb"]
            .map(PathBuf::from)
            .to_vec()
    );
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

/// A directory changed within the last few seconds keeps no listing: a
/// change in the same timestamp tick would not move its stamp.
#[test]
fn a_recent_directory_change_is_read_again() {
    let second = 1_000_000_000;
    let now = 100 * second;
    let at = |ns: u64| [0, ns, ns, 1, 1];
    assert!(!super::settled(at(now), now));
    assert!(!super::settled(at(now - 2 * second), now));
    assert!(super::settled(at(now - 4 * second), now));
    // A ctime newer than the mtime (a chmod, a link) decides.
    assert!(!super::settled(
        [0, now - 9 * second, now - second, 1, 1],
        now
    ));
}

/// A take reusing the last one's listings finds what a fresh walk finds
/// — a file added, removed or edited, a symbolic link retargeted — and
/// reads again only the directories that changed.
#[cfg(unix)]
#[test]
fn a_reusing_take_matches_a_fresh_walk() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(dir.path()).expect("canonical");
    let lib = base.join("foo/lib");
    write(&lib.join("a.dart"), "int a = 1;\n");
    write(&lib.join("src/b.dart"), "int b = 1;\n");
    write(&lib.join("src/c.dart"), "int c = 1;\n");
    write(&lib.join("quiet/q.dart"), "int q = 1;\n");
    write(&lib.join("edited/e.dart"), "int e = 1;\n");
    write(&base.join("one/x.dart"), "int x = 1;\n");
    write(&base.join("two/y.dart"), "int y = 1;\n");
    std::os::unix::fs::symlink(base.join("one"), lib.join("linked")).expect("link");
    let dirs = vec![lib.clone()];
    let paths = |pinned: &Pinned| -> Vec<PathBuf> {
        pinned
            .entries()
            .map(|(path, _)| path.to_path_buf())
            .collect()
    };
    // Past the racy window, so the first take keeps its listings.
    std::thread::sleep(std::time::Duration::from_millis(3_200));
    let mut listings = super::Listings::default();
    let first = Pinned::take_reusing(&dirs, &mut listings);
    assert_eq!(digest(&first), digest(&Pinned::take(&dirs)), "a first take");
    let quiet = std::sync::Arc::clone(&listings.map[&lib.join("quiet")]);
    let edited = std::sync::Arc::clone(&listings.map[&lib.join("edited")]);

    write(&lib.join("src/d.dart"), "int d = 1;\n");
    std::fs::remove_file(lib.join("src/c.dart")).expect("remove");
    write(&lib.join("a.dart"), "String a = 'x';\n");
    // In place: its folder does not move, its stat does.
    write(&lib.join("edited/e.dart"), "String e = 'x';\n");
    std::fs::remove_file(lib.join("linked")).expect("unlink");
    std::os::unix::fs::symlink(base.join("two"), lib.join("linked")).expect("relink");
    let second = Pinned::take_reusing(&dirs, &mut listings);
    let fresh = Pinned::take(&dirs);
    assert_eq!(paths(&second), paths(&fresh));
    assert_eq!(digest(&second), digest(&fresh), "the same stats");
    assert!(paths(&second).contains(&lib.join("src/d.dart")));
    assert!(!paths(&second).contains(&lib.join("src/c.dart")));
    assert!(paths(&second).contains(&lib.join("linked/y.dart")));
    assert_ne!(digest(&second), digest(&first));
    assert!(
        std::sync::Arc::ptr_eq(&quiet, &listings.map[&lib.join("quiet")]),
        "an unchanged directory is not read again"
    );
    assert!(std::sync::Arc::ptr_eq(
        &edited,
        &listings.map[&lib.join("edited")]
    ));
    let stat_of = |pinned: &Pinned| {
        pinned
            .entries()
            .find(|(path, _)| path.ends_with("edited/e.dart"))
            .map(|(_, stat)| stat.identity())
    };
    assert_ne!(
        stat_of(&second),
        stat_of(&first),
        "the in-place edit is seen"
    );
    assert!(
        !listings.map.contains_key(&lib.join("src")),
        "a directory changed just now keeps no listing"
    );
}

/// Listings saved by one take and loaded by a later process find what a
/// fresh walk finds: a file added to or removed from a pub-cache package,
/// an in-place edit of a package file, a new SDK library. A folder
/// changed just before the save is not saved; one changed since its save
/// is read again.
#[cfg(target_os = "macos")]
#[test]
fn saved_listings_match_a_fresh_walk_in_a_later_process() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(dir.path()).expect("canonical");
    let (app, cache, sdk) = tree(&base);
    write(&cache.join("lib/src/b.dart"), "int b = 1;\n");
    write(&cache.join("lib/src/c.dart"), "int c = 1;\n");
    let snapshot = Snapshot::take(std::slice::from_ref(&app), None, &sdk);
    let found = dirs(&snapshot, None, &sdk, &sdk);
    let file = base.join("listings.pinned");
    let paths = |pinned: &Pinned| -> Vec<PathBuf> {
        pinned
            .entries()
            .map(|(path, _)| path.to_path_buf())
            .collect()
    };
    let take = || {
        let mut listings = super::Listings::load(&file);
        let pinned = Pinned::take_reusing(&found, &mut listings);
        listings.save(&file);
        pinned
    };
    // Past the racy window, so the first take saves its listings.
    std::thread::sleep(std::time::Duration::from_millis(3_200));
    write(&sdk.join("lib/io/io.dart"), "class File {}\n");
    let first = take();
    assert_eq!(digest(&first), digest(&Pinned::take(&found)));
    let saved = super::Listings::load(&file);
    assert!(saved.map.contains_key(&cache.join("lib/src")));
    assert!(
        !saved.map.contains_key(&sdk.join("lib/io")),
        "a folder changed just now is not saved"
    );
    assert!(
        !saved.map.contains_key(&sdk.join("lib")),
        "nor its parent, which moved too"
    );

    write(&cache.join("lib/src/d.dart"), "int d = 1;\n");
    std::fs::remove_file(cache.join("lib/src/c.dart")).expect("remove");
    write(&cache.join("lib/foo.dart"), "String f() => 'x';\n");
    write(&sdk.join("lib/core/extra.dart"), "int e = 1;\n");
    write(&sdk.join("lib/io/io.dart"), "class Directory {}\n");
    let second = take();
    let fresh = Pinned::take(&found);
    assert_eq!(paths(&second), paths(&fresh));
    assert_eq!(digest(&second), digest(&fresh), "the same stats");
    assert!(paths(&second).contains(&cache.join("lib/src/d.dart")));
    assert!(!paths(&second).contains(&cache.join("lib/src/c.dart")));
    assert!(paths(&second).contains(&sdk.join("lib/core/extra.dart")));
    assert_ne!(digest(&second), digest(&first));

    // Within the same second as the take before: a folder changed in
    // that tick was not saved, so it is read again.
    write(&cache.join("lib/src/e.dart"), "int e = 1;\n");
    std::fs::remove_file(sdk.join("lib/io/io.dart")).expect("remove");
    let third = take();
    assert_eq!(paths(&third), paths(&Pinned::take(&found)));
    assert!(paths(&third).contains(&cache.join("lib/src/e.dart")));
    assert!(!paths(&third).contains(&sdk.join("lib/io/io.dart")));
}

/// A listings file of another format or another dartq binary, or one
/// that does not decode, lists nothing: every folder is read again.
#[test]
fn a_foreign_listings_file_is_a_miss() {
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("listings.pinned");
    let listing = super::Listing {
        stamp: [0; 5],
        entries: Vec::new(),
    };
    let saved = |format: u32, binary: String| {
        let saved = super::Saving {
            format,
            binary,
            roots: vec![dir.path().as_os_str()],
            dirs: vec![(dir.path().as_os_str(), &listing)],
        };
        let bytes = bincode_next::serde::encode_to_vec(&saved, bincode_next::config::standard())
            .expect("encode");
        std::fs::write(&file, bytes).expect("write");
    };
    saved(super::FORMAT, crate::binary_identity());
    assert_eq!(super::Listings::load(&file).map.len(), 1, "this binary's");
    saved(super::FORMAT + 1, crate::binary_identity());
    assert!(
        super::Listings::load(&file).map.is_empty(),
        "another format"
    );
    saved(super::FORMAT, "another dartq".into());
    assert!(
        super::Listings::load(&file).map.is_empty(),
        "another binary"
    );
    std::fs::write(&file, b"\x01\x02").expect("write");
    assert!(super::Listings::load(&file).map.is_empty(), "torn bytes");
}

/// The walk beside a restore takes the folders the last restore walked;
/// a tree whose package configs name others since takes those instead —
/// either way what a fresh walk finds.
#[test]
fn the_early_take_holds_only_for_the_folders_it_walked() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(dir.path()).expect("canonical");
    let (app, cache, sdk) = tree(&base);
    let file = base.join("listings.pinned");
    let found = |app: &Path| {
        let snapshot = Snapshot::take(&[app.to_path_buf()], None, &sdk);
        dirs(&snapshot, None, &sdk, &sdk)
    };
    let restore = |dirs: &[PathBuf]| {
        let ((), early) = super::Early::beside(&file, || ());
        early.finish(dirs, &file)
    };
    let first = found(&app);
    let pinned = restore(&first);
    assert_eq!(
        digest(&pinned),
        digest(&Pinned::take(&first)),
        "no listings yet"
    );
    assert_eq!(super::Listings::load(&file).dirs(), first.as_slice());
    write(&cache.join("lib/more.dart"), "int m = 1;\n");
    let pinned = restore(&first);
    assert_eq!(
        digest(&pinned),
        digest(&Pinned::take(&first)),
        "the early take"
    );

    let other = base.join(".pub-cache/hosted/bar-2.0.0");
    write(&other.join("lib/bar.dart"), "int b = 1;\n");
    write(
        &app.join(".dart_tool/package_config.json"),
        &format!(
            r#"{{"configVersion":2,"packages":[{{"name":"app","rootUri":"../"}},{{"name":"bar","rootUri":"file://{}","packageUri":"lib/"}}]}}"#,
            other.display()
        ),
    );
    let second = found(&app);
    assert_eq!(second, vec![other.join("lib"), sdk.join("lib")]);
    let pinned = restore(&second);
    let files: Vec<&Path> = pinned.entries().map(|(path, _)| path).collect();
    assert!(files.contains(&other.join("lib/bar.dart").as_path()));
    assert!(!files.contains(&cache.join("lib/foo.dart").as_path()));
    assert_eq!(digest(&pinned), digest(&Pinned::take(&second)), "a retake");
    assert_eq!(super::Listings::load(&file).dirs(), second.as_slice());
}

/// The fold hashes one buffer of every leg: the digest of the legs
/// hashed one by one.
#[test]
fn the_fold_is_the_digest_of_each_leg_in_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let base = std::fs::canonicalize(dir.path()).expect("canonical");
    let (app, _, sdk) = tree(&base);
    let snapshot = Snapshot::take(std::slice::from_ref(&app), None, &sdk);
    let pinned = Pinned::take(&dirs(&snapshot, None, &sdk, &sdk));
    let mut serial = blake3::Hasher::new();
    for dir in &pinned.dirs {
        crate::add(&mut serial, dir.path.as_os_str().as_encoded_bytes());
        serial.update(&(dir.entries.len() as u64).to_le_bytes());
        for (path, stat) in &dir.entries {
            crate::add(&mut serial, path.as_os_str().as_encoded_bytes());
            for leg in stat.identity() {
                serial.update(&leg.to_le_bytes());
            }
        }
    }
    pinned.fold_reads(&mut serial);
    assert_eq!(digest(&pinned), *serial.finalize().as_bytes());
}
