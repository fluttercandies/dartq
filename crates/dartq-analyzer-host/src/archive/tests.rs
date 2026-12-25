#![cfg(target_os = "macos")]

use std::collections::BTreeSet;
use std::fs;

use super::*;

/// A package tree: an app root with sources, a nested directory and the
/// config files the walk reads.
struct Tree {
    _dir: tempfile::TempDir,
    app: PathBuf,
    sdk: PathBuf,
    archive: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = fs::canonicalize(dir.path()).expect("canonical");
        let app = base.join("app");
        let tree = Self {
            _dir: dir,
            app: app.clone(),
            sdk: base.join("sdk"),
            archive: base.join("cache").join("tree.bin"),
        };
        tree.write("pubspec.yaml", "name: app\n");
        tree.write(
            ".dart_tool/package_config.json",
            r#"{"configVersion":2,"packages":[{"name":"app","rootUri":"../"}]}"#,
        );
        for at in 0..40 {
            tree.write(
                &format!("lib/src/f{at}.dart"),
                &format!("var f{at} = {at};\n"),
            );
        }
        tree.write("lib/app.dart", "export 'src/f0.dart';\n");
        tree.write("test/a_test.dart", "void main() {}\n");
        tree.write("assets/logo.png", "png");
        tree
    }

    fn write(&self, rel: &str, text: &str) {
        let path = self.app.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("write");
    }

    fn roots(&self) -> Vec<PathBuf> {
        vec![self.app.clone()]
    }

    fn restore(&self) -> Restored {
        restore(&self.archive, &self.roots(), None, &self.sdk, true)
    }

    fn save(&self, restored: &Restored) {
        save(
            &self.archive,
            &self.roots(),
            None,
            &self.sdk,
            &restored.snapshot,
            &restored.plan,
            restored.mark.as_ref().expect("an archivable tree"),
        );
    }

    fn take(&self) -> Snapshot {
        Snapshot::take(&self.roots(), None, &self.sdk)
    }
}

/// The paths whose entries differ between two snapshots.
fn differing(old: &Snapshot, new: &Snapshot) -> BTreeSet<PathBuf> {
    let old: BTreeSet<(PathBuf, [u64; 5])> = old
        .entries()
        .map(|(path, stat)| (path.to_path_buf(), stat.identity()))
        .collect();
    let new: BTreeSet<(PathBuf, [u64; 5])> = new
        .entries()
        .map(|(path, stat)| (path.to_path_buf(), stat.identity()))
        .collect();
    old.symmetric_difference(&new)
        .map(|(path, _)| path.clone())
        .collect()
}

/// One round: restore through the archive after `ops`, and prove the
/// replayed paths cover every change a full walk sees and the restored
/// snapshot is the walk's.
fn round(tree: &Tree, ops: impl FnOnce(&Tree)) {
    let (before, plan) = Snapshot::take_with_plan(&tree.roots(), None, &tree.sdk);
    ops(tree);
    let restored = tree.restore();
    let How::Replayed { paths } = &restored.how else {
        let How::Walked(why) = &restored.how else {
            unreachable!()
        };
        panic!("walked: {why}");
    };
    let fresh = tree.take();
    // A named symlinked dir names what it reaches, before and after.
    let mut named = paths.clone();
    for (target, lexical) in plan.links.iter().chain(&restored.plan.links) {
        if paths.iter().any(|path| path == lexical) {
            named.push(target.clone());
        }
    }
    for changed in differing(&before, &fresh) {
        assert!(
            named.iter().any(|path| changed.starts_with(path)),
            "{} changed but no event named it (named: {paths:?})",
            changed.display()
        );
    }
    assert_eq!(restored.snapshot, fresh, "the walk's snapshot");
    assert_eq!(
        restored.snapshot.identities(),
        fresh.identities(),
        "the walk's identities"
    );
    tree.save(&restored);
}

#[test]
fn a_replayed_restore_sees_every_change_the_walk_sees() {
    let tree = Tree::new();
    let first = tree.restore();
    assert!(matches!(first.how, How::Walked(_)), "no archive yet");
    tree.save(&first);
    // An unchanged tree.
    round(&tree, |_| {});
    // Edits, the same file several times.
    round(&tree, |tree| {
        for text in ["var f1 = 10;\n", "var f1 = 100;\n", "var f1 = 1000;\n"] {
            tree.write("lib/src/f1.dart", text);
        }
        tree.write("pubspec.yaml", "name: app\ndescription: d\n");
    });
    // Adds and deletes.
    round(&tree, |tree| {
        tree.write("lib/src/new.dart", "var n;\n");
        fs::remove_file(tree.app.join("lib/src/f2.dart")).expect("rm");
        tree.write("lib/deep/er/x.dart", "var x;\n");
    });
    // A file rename, a directory rename, a touch without a content change.
    round(&tree, |tree| {
        fs::rename(
            tree.app.join("lib/src/f3.dart"),
            tree.app.join("lib/src/f3b.dart"),
        )
        .expect("rename");
        fs::rename(tree.app.join("lib/deep"), tree.app.join("lib/deeper")).expect("rename dir");
        let file = fs::File::options()
            .write(true)
            .open(tree.app.join("lib/src/f4.dart"))
            .expect("open");
        file.set_modified(std::time::SystemTime::now())
            .expect("touch");
    });
    // A checkout-sized rewrite: every source replaced, a directory removed.
    round(&tree, |tree| {
        for at in 5..40 {
            let path = tree.app.join(format!("lib/src/f{at}.dart"));
            let _ = fs::remove_file(&path);
            fs::write(&path, format!("var f{at} = -{at};\n")).expect("write");
        }
        fs::remove_dir_all(tree.app.join("test")).expect("rm dir");
    });
    // A nested package resolves a path dependency outside the walk: its
    // config names a root no stream covers yet.
    let dep = tree.archive.with_file_name("dep");
    fs::create_dir_all(dep.join("lib")).expect("mkdir");
    fs::write(dep.join("lib/d.dart"), "var d;").expect("write");
    tree.write("tool/gen/pubspec.yaml", "name: gen\n");
    tree.write(
        "tool/gen/.dart_tool/package_config.json",
        &format!(
            r#"{{"configVersion":2,"packages":[{{"name":"gen","rootUri":"../"}},{{"name":"dep","rootUri":"file://{}"}}]}}"#,
            dep.display()
        ),
    );
    let nested = tree.restore();
    assert!(
        matches!(&nested.how, How::Walked(why) if why == "the walked set moved"),
        "a new nested root walks"
    );
    assert_eq!(nested.snapshot, tree.take());
    tree.save(&nested);
    round(&tree, |_| {
        fs::write(dep.join("lib/d.dart"), "var d = 1;").expect("write")
    });
    // A file with a second name outside the tree changes through it.
    let outside = tree.archive.with_file_name("linked.dart");
    fs::create_dir_all(outside.parent().expect("parent")).expect("mkdir");
    fs::hard_link(tree.app.join("lib/src/f0.dart"), &outside).expect("link");
    round(&tree, |_| {});
    round(&tree, |_| {
        fs::write(&outside, "var f0 = 'through the other name';\n").expect("write");
    });
}

/// An archive as it is read whole, to be edited.
#[derive(serde::Serialize, serde::Deserialize)]
struct Stored {
    format: u32,
    binary: String,
    roots: Vec<PathBuf>,
    packages: Option<PathBuf>,
    sdk_home: PathBuf,
    plan: WalkPlan,
    since: u64,
    canary: String,
    streams: Vec<Stream>,
    snapshot: Snapshot,
}

#[test]
fn a_history_that_cannot_be_proven_walks() {
    let tree = Tree::new();
    let first = tree.restore();
    tree.save(&first);
    let bytes = fs::read(&tree.archive).expect("archive");
    let (archive, _): (Stored, usize) =
        bincode_next::serde::decode_from_slice(&bytes, bincode_next::config::standard())
            .expect("decodes");
    let tamper = |edit: &dyn Fn(&mut Stored)| {
        let (mut archive, _): (Stored, usize) =
            bincode_next::serde::decode_from_slice(&bytes, bincode_next::config::standard())
                .expect("decodes");
        edit(&mut archive);
        fs::write(
            &tree.archive,
            bincode_next::serde::encode_to_vec(&archive, bincode_next::config::standard())
                .expect("encodes"),
        )
        .expect("write");
        let restored = tree.restore();
        match restored.how {
            How::Walked(why) => why,
            How::Replayed { .. } => panic!("replayed a tampered archive"),
        }
    };
    // A canary the history never saw: the database does not reach back.
    assert_eq!(
        tamper(&|archive| archive.canary = format!("{CANARY}never")),
        "the replay timed out"
    );
    // Another event database.
    assert_eq!(
        tamper(&|archive| archive.streams[0].uuid = [0; 16]),
        "a streamed dir changed identity"
    );
    assert_eq!(
        tamper(&|archive| archive.binary.push('x')),
        "an archive of another dartq"
    );
    fs::write(&tree.archive, b"garbage").expect("write");
    assert!(matches!(tree.restore().how, How::Walked(why) if why == "an unreadable archive"));
    // The root recreated: a new inode.
    fs::write(&tree.archive, &bytes).expect("write");
    let moved = tree.app.with_file_name("moved");
    fs::rename(&tree.app, &moved).expect("rename");
    fs::create_dir_all(&tree.app).expect("mkdir");
    for entry in fs::read_dir(&moved).expect("read") {
        let entry = entry.expect("entry");
        fs::rename(entry.path(), tree.app.join(entry.file_name())).expect("move back");
    }
    assert!(
        matches!(tree.restore().how, How::Walked(why) if why == "a streamed dir changed identity")
    );
    let _ = archive;
}

/// A symlinked dir's target is a stream of its own: edits behind the
/// link are replayed, and a retargeted link re-walks.
#[test]
fn a_symlinked_dirs_target_is_replayed_too() {
    let tree = Tree::new();
    let target = tree.archive.with_file_name("shared");
    fs::create_dir_all(&target).expect("mkdir");
    fs::write(target.join("s.dart"), "var s;").expect("write");
    std::os::unix::fs::symlink(&target, tree.app.join("lib/shared")).expect("link");
    let first = tree.restore();
    assert!(!first.plan.links.is_empty(), "the walk followed the link");
    tree.save(&first);
    round(&tree, |_| {});
    round(&tree, |_| {
        fs::write(target.join("s.dart"), "var s = 1;").expect("write")
    });
    let other = tree.archive.with_file_name("other");
    fs::create_dir_all(&other).expect("mkdir");
    fs::write(other.join("o.dart"), "var o;").expect("write");
    fs::remove_file(tree.app.join("lib/shared")).expect("unlink");
    std::os::unix::fs::symlink(&other, tree.app.join("lib/shared")).expect("relink");
    let relinked = tree.restore();
    assert!(
        matches!(&relinked.how, How::Walked(why) if why == "the streamed set moved"),
        "a retargeted link walks behind a mark of the new target"
    );
    assert_eq!(relinked.snapshot, tree.take());
    tree.save(&relinked);
    round(&tree, |_| {
        fs::write(other.join("o.dart"), "var o = 1;").expect("write")
    });
}

#[test]
fn quiet_since_holds_until_an_input_moves() {
    let tree = Tree::new();
    // The tree's own writes may take event ids past a mark read right
    // after them — an over-report, which reads as not quiet.
    std::thread::sleep(std::time::Duration::from_secs(1));
    let restored = tree.restore();
    let mark = restored.mark.clone().expect("a mark");
    let next = quiet_since(&mark, &restored.plan, &restored.snapshot).expect("quiet");
    // Writes the walk ignores keep it quiet.
    tree.write(".git/HEAD", "ref");
    tree.write("assets/logo.png", "png2");
    let next = quiet_since(&next, &restored.plan, &restored.snapshot).expect("still quiet");
    tree.write("lib/src/f1.dart", "var f1 = 'moved';\n");
    assert!(quiet_since(&next, &restored.plan, &restored.snapshot).is_none());
}

/// An edit undone after the mark — the bytes, the size and the mtime
/// put back — is still an event: the tree is not quiet.
#[test]
fn an_edit_undone_is_not_quiet() {
    let tree = Tree::new();
    std::thread::sleep(std::time::Duration::from_secs(1));
    let restored = tree.restore();
    let mark = restored.mark.clone().expect("a mark");
    let path = tree.app.join("lib/src/f1.dart");
    let mtime = fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .expect("mtime");
    let original = fs::read(&path).expect("read");
    fs::write(&path, "var f1 = 'edited';\n").expect("edit");
    fs::write(&path, &original).expect("undo");
    fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|file| file.set_modified(mtime))
        .expect("mtime back");
    assert_eq!(
        Some(restored.snapshot.stat_of(&path)),
        Some(crate::snapshot::stat(&path))
    );
    assert!(quiet_since(&mark, &restored.plan, &restored.snapshot).is_none());
}

/// Probe a real tree: `DARTQ_ARCHIVE_PROBE=<root> cargo test -- --ignored probe`.
#[test]
#[ignore = "a measurement over a tree named by the environment"]
fn probe_a_real_tree() {
    let root = PathBuf::from(std::env::var("DARTQ_ARCHIVE_PROBE").expect("a root"));
    let roots = vec![fs::canonicalize(&root).expect("root")];
    let sdk = PathBuf::from("/nonexistent-sdk");
    let pre = Snapshot::preplan(&roots, None, &sdk);
    eprintln!("preplan walked {:?}", pre.walked.len());
    let (snapshot, plan) = Snapshot::take_with_plan(&roots, None, &sdk);
    eprintln!("walked {} links {:?}", plan.walked.len(), plan.links);
    let a = streams(&pre);
    let b = streams(&plan);
    eprintln!(
        "streams pre {:?} post {:?} equal {}",
        a.as_ref().map(Vec::len),
        b.as_ref().map(Vec::len),
        a == b
    );
    if let Some(mark) = mark(&plan) {
        eprintln!("archivable {}", archivable(&snapshot, &plan, &mark));
    }
}
