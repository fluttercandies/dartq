//! The paths pubspec validation reads: files and folders the analyzer
//! checks for existence when it validates a `pubspec.yaml`, though it
//! reads no content of theirs and watches none of them.
//!
//! `validatePubspec` (`pkg/analyzer/lib/src/pubspec/pubspec_validator.
//! dart`, the same validators on 3.11.6, 3.12.2 and 3.13.7) runs when a
//! context is built and again only when the pubspec itself changes. Its
//! validators ask the resource provider about these paths, resolved
//! against the pubspec's folder:
//!
//! * `flutter.assets` — each entry, a string or a map's `path`, unless it
//!   starts with `packages/` (`flutter_validator.dart`,
//!   `_assetExistsAtPath`): the path as a folder, then as a file; when
//!   neither exists, every folder inside the file's parent is asked for a
//!   file of that name (resolution-variant folders such as `2.0x/`).
//! * `dependencies` and `dev_dependencies` — each `path` without a
//!   backslash, normalized (`dependency_validator.dart`): the folder,
//!   then its `pubspec.yaml`. `dependency_overrides` is not validated.
//! * `screenshots` — each entry's `path` (`screenshot_validator.dart`):
//!   the file.
//! * `workspace` — each entry (`workspace_validator.dart`): the folder;
//!   3.12 and 3.13 ask only for the folder before the first glob segment
//!   of an entry that is a glob, 3.11 for the entry as written. Both are
//!   asked here.
//!
//! No other validator and no pubspec lint touches the file system.
//!
//! So these paths are analyzer inputs: a server that validated the
//! pubspec keeps its answer while one of them appears or vanishes, where
//! a fresh `dart analyze` asks again. What each shows is kept at the
//! granularity the validators read it — whether it exists as a file or a
//! folder, and which one (device and inode, so a path removed and created
//! again reads as moved), or that it does not exist. Every observation
//! asks each path again, following links (one that dangles reads as
//! absent until its target appears), and lists an absent asset's parent
//! again for the variant folders holding its name, so nothing about the
//! folders on the way is kept (a folder appearing there empty moves
//! nothing): a write into an existing asset or asset folder, or a file
//! added beside an absent one, moves nothing. A path whose stat fails for
//! another reason than its absence (a folder on the way that may not be
//! searched, which a chmod makes so moving only its ctime) is kept with
//! the error: the validator's check throws there, and the pubspec loses
//! every diagnostic.

use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde_yaml::Value;

use crate::snapshot::{Snapshot, Stat};

/// One path a validator asks about.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Read {
    /// Whether the path exists, and as what.
    Exists(PathBuf),
    /// A file asset: the path, and — when it is neither a file nor a
    /// folder — each folder of its parent, holding its name.
    Asset(PathBuf),
}

/// The reads of a workspace's pubspecs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Reads {
    reads: Vec<Read>,
    /// A pubspec that may name such a path but does not parse: what its
    /// validation reads is unknown.
    unparsed: Option<PathBuf>,
}

/// What one path shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Seen {
    File([u64; 2]),
    Folder([u64; 2]),
    Other([u64; 2]),
    Absent,
    /// A path whose stat fails otherwise (the OS error code): a folder on
    /// the way that may not be searched. The validator's existence check
    /// throws there, and `_analyzePubspecYaml` drops every pubspec
    /// diagnostic with it — not what an absent path does.
    Failed(u64),
}

/// What a workspace's reads show: path by path, or that they are unknown.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Observed {
    pub(crate) seen: Vec<(PathBuf, Seen)>,
    pub(crate) unparsed: Option<PathBuf>,
}

/// The words a pubspec names a read path under. A pubspec holding none
/// of them, and no backslash (an escape could spell one), names none.
const KEYS: [&str; 4] = ["assets", "path", "screenshots", "workspace"];

impl Reads {
    /// The reads of every pubspec `snapshot` records.
    ///
    /// A pubspec is parsed once per stat the snapshot holds for it: a live
    /// daemon asks on every request.
    pub(crate) fn of(snapshot: &Snapshot) -> Self {
        static PARSED: Mutex<Option<FxHashMap<PathBuf, (Stat, Reads)>>> = Mutex::new(None);
        let mut reads = Self::default();
        let mut parsed = PARSED.lock();
        let parsed = parsed.get_or_insert_with(FxHashMap::default);
        let pubspecs: Vec<(&Path, &Stat)> = snapshot
            .entries()
            .filter(|(path, _)| path.file_name().is_some_and(|name| name == "pubspec.yaml"))
            .collect();
        // The pubspecs not parsed at their stat yet, all at once.
        let fresh: Vec<(PathBuf, Stat, Self)> = pubspecs
            .par_iter()
            .filter(|(pubspec, stat)| parsed.get(*pubspec).is_none_or(|(seen, _)| seen != *stat))
            .map(|(pubspec, stat)| (pubspec.to_path_buf(), **stat, Self::of_one(pubspec)))
            .collect();
        for (pubspec, stat, own) in fresh {
            parsed.insert(pubspec, (stat, own));
        }
        for (pubspec, _) in pubspecs {
            let own = &parsed[pubspec].1;
            reads.reads.extend(own.reads.iter().cloned());
            if reads.unparsed.is_none() {
                reads.unparsed.clone_from(&own.unparsed);
            }
        }
        reads
    }

    /// The reads of one pubspec as it reads now.
    fn of_one(pubspec: &Path) -> Self {
        let mut reads = Self::default();
        // A pubspec that cannot be read now is a moved input: the
        // snapshot's next check says so.
        let Ok(text) = std::fs::read_to_string(pubspec) else {
            return reads;
        };
        if !text.contains('\\') && !KEYS.iter().any(|key| text.contains(key)) {
            return reads;
        }
        match serde_yaml::from_str::<Value>(&text) {
            Ok(value) if reads.add(pubspec, &value).is_ok() => {}
            _ => {
                reads.reads.clear();
                reads.unparsed = Some(pubspec.to_path_buf());
            }
        }
        reads
    }

    /// The reads one pubspec's validation makes; `Err` when a value it
    /// would read a path from is spelled as something else ([`text`]).
    fn add(&mut self, pubspec: &Path, value: &Value) -> Result<(), Unknown> {
        let root = pubspec.parent().expect("a file has a folder");
        let Some(map) = plain(value).as_mapping() else {
            return Ok(());
        };
        let field = |name: &str| map.get(name).map(plain);
        // The entries of a list: plain strings, or a map's `key` string.
        let strings = |node: Option<&Value>, key: Option<&str>| -> Result<Vec<String>, Unknown> {
            let mut found = Vec::new();
            for item in node.and_then(Value::as_sequence).into_iter().flatten() {
                let item = match (plain(item), key) {
                    (Value::Mapping(map), Some(key)) => map.get(key).map(plain),
                    (item, _) => Some(item),
                };
                if let Some(text) = item.map(text).transpose()?.flatten() {
                    found.push(text.to_owned());
                }
            }
            Ok(found)
        };
        let assets = field("flutter")
            .and_then(|flutter| flutter.get("assets"))
            .map(plain);
        for asset in strings(assets, Some("path"))? {
            if !asset.starts_with("packages/") {
                self.reads.push(Read::Asset(joined(root, &asset)));
            }
        }
        for section in ["dependencies", "dev_dependencies"] {
            let deps = field(section).and_then(Value::as_mapping);
            for spec in deps.into_iter().flat_map(serde_yaml::Mapping::values) {
                let path = plain(spec).get("path").map(plain).map(text).transpose()?;
                let Some(path) = path.flatten() else {
                    continue;
                };
                if path.contains('\\') {
                    continue;
                }
                let folder = crate::snapshot::lexical(&joined(root, path));
                self.reads.push(Read::Exists(folder.join("pubspec.yaml")));
                self.reads.push(Read::Exists(folder));
            }
        }
        for shot in strings(field("screenshots"), Some("path"))? {
            self.reads.push(Read::Exists(joined(root, &shot)));
        }
        for entry in strings(field("workspace"), None)? {
            self.reads.push(Read::Exists(joined(root, &entry)));
            let base: Vec<&str> = entry.split('/').take_while(|part| !glob(part)).collect();
            if base.len() < entry.split('/').count() && !base.is_empty() {
                self.reads.push(Read::Exists(joined(root, &base.join("/"))));
            }
        }
        Ok(())
    }

    /// What the reads show now.
    pub(crate) fn observe(&self) -> Observed {
        let mut seen = Vec::new();
        for read in &self.reads {
            match read {
                Read::Exists(path) => seen.push((path.clone(), Seen::of(path))),
                Read::Asset(path) => {
                    let now = Seen::of(path);
                    seen.push((path.clone(), now));
                    if matches!(now, Seen::File(_) | Seen::Folder(_)) {
                        continue;
                    }
                    let (Some(name), Some(parent)) = (path.file_name(), path.parent()) else {
                        continue;
                    };
                    // A folder the server's provider cannot list holds
                    // no children to it (`OverlayResourceProvider`
                    // swallows the listing's failure). A child is a
                    // folder by its entry's type, a link by its target's
                    // (`listSync(followLinks: true)`), no stat of its own.
                    let Ok(listing) = std::fs::read_dir(parent) else {
                        continue;
                    };
                    let mut variants: Vec<PathBuf> = listing
                        .flatten()
                        .filter(|entry| match entry.file_type() {
                            Ok(kind) if kind.is_symlink() => entry.path().is_dir(),
                            Ok(kind) => kind.is_dir(),
                            Err(_) => false,
                        })
                        .map(|entry| entry.path().join(name))
                        .collect();
                    // Only a folder holding something of that name can
                    // turn the answer: an empty one (or one holding other
                    // names) is the validator's miss, as no folder is.
                    variants.sort();
                    seen.extend(variants.into_iter().filter_map(|path| {
                        let now = Seen::of(&path);
                        (now != Seen::Absent).then_some((path, now))
                    }));
                }
            }
        }
        Observed {
            seen,
            unparsed: self.unparsed.clone(),
        }
    }
}

impl Seen {
    fn of(path: &Path) -> Self {
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_dir() => Self::Folder(identity(&meta)),
            Ok(meta) if meta.is_file() => Self::File(identity(&meta)),
            Ok(meta) => Self::Other(identity(&meta)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Absent,
            Err(error) => Self::Failed(
                error
                    .raw_os_error()
                    .map_or(u64::MAX, |code| u64::try_from(code).unwrap_or(u64::MAX)),
            ),
        }
    }

    /// The four words a stamp or a digest folds.
    pub(crate) fn legs(self) -> [u64; 4] {
        match self {
            Self::File([dev, ino]) => [1, dev, ino, 0],
            Self::Folder([dev, ino]) => [2, dev, ino, 0],
            Self::Other([dev, ino]) => [3, dev, ino, 0],
            Self::Absent => [4, 0, 0, 0],
            Self::Failed(code) => [5, code, 0, 0],
        }
    }
}

/// `entry` against the pubspec's folder, as the validators join it:
/// split on `/`, an absolute entry standing alone.
fn joined(root: &Path, entry: &str) -> PathBuf {
    let mut path = if entry.starts_with('/') {
        PathBuf::from("/")
    } else {
        root.to_path_buf()
    };
    for part in entry.split('/').filter(|part| !part.is_empty()) {
        path.push(part);
    }
    path
}

/// Whether one segment is a glob: `Glob.quote` would change it.
fn glob(segment: &str) -> bool {
    segment.contains(['*', '{', '[', '?', '\\', '}', ']', ',', '-', '(', ')'])
}

/// A value under its tags.
fn plain(value: &Value) -> &Value {
    match value {
        Value::Tagged(tagged) => plain(&tagged.value),
        other => other,
    }
}

/// A value whose path the validators' reading is not known.
struct Unknown;

/// A value a validator reads a path from: its text, or `None` for one it
/// skips (null, a list, a map). A number or a boolean is [`Unknown`]: the
/// two YAML readers' scalar rules differ at the edges (`0b1` is a number
/// here, a string to Dart's), and its spelling is gone.
fn text(value: &Value) -> Result<Option<&str>, Unknown> {
    match plain(value) {
        Value::String(text) => Ok(Some(text)),
        Value::Number(_) | Value::Bool(_) => Err(Unknown),
        _ => Ok(None),
    }
}

fn identity(meta: &std::fs::Metadata) -> [u64; 2] {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        [meta.dev(), meta.ino()]
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        [0, 0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        std::fs::write(path, text).expect("write");
    }

    fn observe(root: &Path) -> Observed {
        let snapshot = Snapshot::take(&[root.to_path_buf()], None, Path::new("/nonexistent-sdk"));
        Reads::of(&snapshot).observe()
    }

    const PUBSPEC: &str = "name: w\nflutter:\n  assets:\n    - assets/a.png\n    - path: assets/dir/\n    - img/b.png\n    - packages/x/y.png\nscreenshots:\n  - description: s\n    path: shots/s.png\nworkspace:\n  - pkgs/one\n  - tools/*\ndependencies:\n  dep:\n    path: ../dep\ndependency_overrides:\n  other:\n    path: ../other\n";

    /// Each read the validators make moves what the workspace shows when
    /// its path appears or vanishes; a write into an asset, a new file in
    /// an asset folder and the paths nobody reads move nothing.
    #[test]
    fn appearing_and_vanishing_reads_move() {
        let tmp = tempfile::tempdir().expect("tmp");
        let base = std::fs::canonicalize(tmp.path()).expect("real");
        let root = base.join("w");
        write(&root.join("pubspec.yaml"), PUBSPEC);
        write(&root.join("assets/a.png"), "png");
        write(&root.join("assets/dir/x.png"), "png");
        write(&root.join("img/2.0x/b.png"), "png");
        write(&root.join("shots/s.png"), "png");
        write(&root.join("pkgs/one/pubspec.yaml"), "name: one\n");
        write(&base.join("dep/pubspec.yaml"), "name: dep\n");
        let first = observe(&root);
        assert!(first.unparsed.is_none());
        let paths: Vec<&Path> = first.seen.iter().map(|(path, _)| path.as_path()).collect();
        for read in [
            "w/assets/a.png",
            "w/assets/dir",
            "w/img/b.png",
            "w/img/2.0x/b.png",
            "w/shots/s.png",
            "w/pkgs/one",
            "w/tools",
            "dep",
            "dep/pubspec.yaml",
        ] {
            assert!(
                paths.contains(&base.join(read).as_path()),
                "{read}: {paths:?}"
            );
        }
        assert!(
            !paths.iter().any(|path| path.ends_with("other")),
            "{paths:?}"
        );
        assert!(
            !paths.iter().any(|path| path.ends_with("y.png")),
            "{paths:?}"
        );

        // Writes into what exists move nothing, nor do new files beside
        // an absent read: in an absent asset's parent (`img/b.png`), in
        // its variant folder, or in the package root (`tools` is absent).
        write(&root.join("assets/a.png"), "a bigger png");
        write(&root.join("assets/dir/new.png"), "png");
        write(&root.join("shots/unread.png"), "png");
        write(&root.join("img/c.png"), "png");
        write(&root.join("img/2.0x/c.png"), "png");
        write(&root.join("README.md"), "w");
        std::fs::remove_file(root.join("README.md")).expect("rm");
        assert_eq!(observe(&root), first, "no read moved");

        let moves: [(&str, Box<dyn Fn()>); 8] = [
            (
                "file asset",
                Box::new(|| std::fs::remove_file(root.join("assets/a.png")).expect("rm")),
            ),
            (
                "folder asset",
                Box::new(|| std::fs::remove_dir_all(root.join("assets/dir")).expect("rm")),
            ),
            (
                "variant file",
                Box::new(|| std::fs::remove_file(root.join("img/2.0x/b.png")).expect("rm")),
            ),
            (
                "variant back",
                Box::new(|| write(&root.join("img/2.0x/b.png"), "png")),
            ),
            (
                "variant folder",
                Box::new(|| std::fs::remove_dir_all(root.join("img/2.0x")).expect("rm")),
            ),
            (
                "screenshot",
                Box::new(|| std::fs::remove_file(root.join("shots/s.png")).expect("rm")),
            ),
            (
                "dependency pubspec",
                Box::new(|| std::fs::remove_file(base.join("dep/pubspec.yaml")).expect("rm")),
            ),
            (
                "workspace member",
                Box::new(|| std::fs::remove_dir_all(root.join("pkgs/one")).expect("rm")),
            ),
        ];
        let mut last = first;
        for (what, change) in moves {
            change();
            let now = observe(&root);
            assert_ne!(now, last, "{what}");
            last = now;
        }
        // A folder appearing beside the missing asset without its name
        // moves nothing (the validator still finds none); a variant
        // appearing for it moves.
        std::fs::create_dir_all(root.join("img/3.0x")).expect("empty folder");
        write(&root.join("img/4.0x/other.png"), "png");
        assert_eq!(observe(&root), last, "folders without the name");
        write(&root.join("img/3.0x/b.png"), "png");
        assert_ne!(observe(&root), last, "a new variant");
    }

    /// Taking a folder's search permission fails the stats below it, which
    /// the validator throws on, unlike an absent path's: the two read
    /// apart. Its read permission alone moves what the listing shows.
    #[cfg(unix)]
    #[test]
    fn a_folder_s_permissions_move_what_its_paths_show() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        write(
            &root.join("pubspec.yaml"),
            "name: w\nflutter:\n  assets:\n    - img/b.png\n",
        );
        write(&root.join("img/2.0x/b.png"), "png");
        let mode = |bits| {
            std::fs::set_permissions(root.join("img"), std::fs::Permissions::from_mode(bits))
                .expect("chmod");
        };
        let open = observe(&root);
        mode(0o000);
        let closed = observe(&root);
        mode(0o100);
        let searchable = observe(&root);
        mode(0o600);
        let listable = observe(&root);
        mode(0o755);
        if std::fs::read_dir(root.join("img/2.0x")).is_ok() && closed == open {
            eprintln!("skipped: permissions do not bind this process");
            return;
        }
        let b = root.join("img/b.png");
        assert!(
            matches!(closed.seen[0], (ref path, Seen::Failed(_)) if *path == b),
            "{closed:?}"
        );
        assert_eq!(
            searchable.seen,
            vec![(b.clone(), Seen::Absent)],
            "nothing listed"
        );
        assert_ne!(closed, searchable, "a failed stat is not an absent path");
        assert!(
            matches!(listable.seen.as_slice(), [(_, Seen::Failed(_)), (variant, Seen::Failed(_))]
                if *variant == root.join("img/2.0x/b.png")),
            "listed by its entry, failed by its stat: {listable:?}"
        );
        assert_eq!(observe(&root), open, "the permissions back");
    }

    /// A missing path behind a link that dangles moves once it exists
    /// through the link, as a file or a variant; the link's target
    /// appearing without it moves nothing, as the validator still finds
    /// nothing.
    #[cfg(unix)]
    #[test]
    fn an_absent_path_behind_a_dangling_link_moves() {
        let tmp = tempfile::tempdir().expect("tmp");
        let base = std::fs::canonicalize(tmp.path()).expect("real");
        let root = base.join("w");
        write(
            &root.join("pubspec.yaml"),
            "name: w\nflutter:\n  assets:\n    - assets/a.png\n",
        );
        std::os::unix::fs::symlink(base.join("store"), root.join("assets")).expect("link");
        let first = observe(&root);
        std::fs::create_dir_all(base.join("store")).expect("store");
        write(&base.join("store/b.png"), "png");
        assert_eq!(observe(&root), first, "the target holds no a.png");
        write(&base.join("store/2.0x/a.png"), "png");
        let variant = observe(&root);
        assert_ne!(variant, first, "a variant through the link");
        std::fs::remove_dir_all(base.join("store/2.0x")).expect("rm");
        assert_eq!(observe(&root), first, "the variant gone");
        write(&base.join("store/a.png"), "png");
        assert_ne!(observe(&root), first, "the file through the link");
    }

    /// A pubspec that may name a read but does not parse leaves the reads
    /// unknown; one that names none is not parsed at all.
    #[test]
    fn an_unparsed_pubspec_is_unknown() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        write(&root.join("pubspec.yaml"), "name: w\nflutter: {assets: [\n");
        assert_eq!(observe(&root).unparsed, Some(root.join("pubspec.yaml")));
        write(&root.join("pubspec.yaml"), "name: w\nversion: [\n");
        assert_eq!(observe(&root), Observed::default());
        // A number where a path is read is spelled as Dart's reader may
        // not: unknown too.
        write(
            &root.join("pubspec.yaml"),
            "name: w\ndependencies:\n  d:\n    path: 0b1\n",
        );
        assert_eq!(observe(&root).unparsed, Some(root.join("pubspec.yaml")));
    }
}
