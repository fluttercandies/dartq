//! The freshness check of the resident server: one parallel stat walk over
//! every file an analysis can read, diffed against the previous walk.
//!
//! The server watches its roots itself, but a watcher gives no guarantee
//! at request time: an edit saved a millisecond before `dartq analyze`
//! may not have reached it. The walk is the request-time truth. It covers
//!
//! * the analysis roots, minus dot-entries (the analyzer's own
//!   exclusion, `ContextRoot._isExcluded`) — of a dot-entry only the
//!   `<dir>/.dart_tool/package_config.json` a resolution can depend
//!   on is read;
//! * every package root of the governing `package_config.json` that lives
//!   outside the pub cache and the SDK (path dependencies, workspace
//!   siblings) — an import reaches them, so their edits change results;
//! * the `package_config.json`, `analysis_options.yaml` and `pubspec.yaml`
//!   of every ancestor directory of a root, which decide the contexts.
//!
//! A snapshot is a sorted `(path, size, mtime)` vector: the diff is one
//! linear merge, and the vector costs no hash buckets.
//!
//! The companion `WalkPlan` precomputes the walked root set and the
//! config files the walk re-stats, so the watch substrate's journal
//! update path (`watch::Freshness`) reuses the exact surface a full take
//! covers — never a second derivation to drift apart.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::cmp::Ordering;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::UNIX_EPOCH;

use parking_lot::Mutex;
use rayon::prelude::*;
use rustc_hash::FxHashSet;

/// The freshness check's total stat calls since process start — shared
/// with the watch substrate's journal path and read by the examples'
/// measurement table.
pub(crate) static STAT_CALLS: AtomicU64 = AtomicU64::new(0);

/// The state a freshness diff needs — (size, mtime) vs absent, plus the
/// file's (dev, ino) identity for the answer record's tree pin (#4278):
/// a path removed and recreated between two walks names a new inode, so
/// the record's set-equality sees the swap even when size and mtime
/// collide. A non-regular file or an unreadable path is `None`,
/// identical to absent in `take` and to the walk's filtering.
///
/// Who may read the file (its permission bits, owner and group) takes
/// part too: a chmod or chown moves only the ctime, yet it decides
/// whether the analysis reads the file at all. The ctime rides along
/// without taking part in equality: another metadata-only change (a new
/// hard link, an extended attribute) re-analyzes nothing, but the
/// library cache's identity proof and the re-stat of every recorded file
/// ([`unseen_moves`]) need the ctime a content write moves.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Stat {
    size: u64,
    mtime_ns: u64,
    dev: u64,
    ino: u64,
    /// The permission bits and owner (`mode | uid << 16`, gid apart):
    /// who may read the file decides what an analysis reads of it, and a
    /// chmod or chown moves only the ctime.
    access: u64,
    gid: u64,
    ctime_ns: u64,
    /// The hard link count (0 off unix), outside equality like the
    /// ctime: which files [`unseen_moves`] re-stats on macOS.
    links: u64,
}

impl PartialEq for Stat {
    fn eq(&self, other: &Self) -> bool {
        self.stamp() == other.stamp()
    }
}

impl Eq for Stat {}

/// One `fs::metadata` stat as the walk sees it. Errors and non-regular
/// targets are `None` — identical to absent in `take` and to the walk's
/// filtering.
#[must_use]
pub(crate) fn stat(path: &Path) -> Option<Stat> {
    STAT_CALLS.fetch_add(1, AtomicOrdering::Relaxed);
    let metadata = fs::metadata(path).ok().filter(std::fs::Metadata::is_file)?;
    Some(Stat::of(&metadata))
}

impl Stat {
    pub(crate) fn of(metadata: &fs::Metadata) -> Self {
        let mtime_ns = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| {
                u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
            });
        // The identity legs ride the same `fs::Metadata` call the size
        // and mtime legs already read — no second stat, no extra syscall
        // (#4278's nil-overhead posture). A host without the extensions
        // records zeros on both sides of every comparison, so equality
        // there decides on (size, mtime) alone.
        #[cfg(unix)]
        let (dev, ino, access, gid, ctime_ns, links) = {
            use std::os::unix::fs::MetadataExt as _;
            let ctime_ns = u64::try_from(metadata.ctime())
                .unwrap_or(0)
                .saturating_mul(1_000_000_000)
                .saturating_add(u64::try_from(metadata.ctime_nsec()).unwrap_or(0));
            (
                metadata.dev(),
                metadata.ino(),
                u64::from(metadata.mode() & 0o7777) | u64::from(metadata.uid()) << 16,
                u64::from(metadata.gid()),
                ctime_ns,
                metadata.nlink(),
            )
        };
        #[cfg(not(unix))]
        let (dev, ino, access, gid, ctime_ns, links) =
            (0, 0, u64::from(metadata.permissions().readonly()), 0, 0, 0);
        Self {
            size: metadata.len(),
            mtime_ns,
            dev,
            ino,
            access,
            gid,
            ctime_ns,
            links,
        }
    }

    /// The stamp fields as [`Snapshot::stamps`] spells them: size,
    /// mtime, dev, ino, and the access legs (permissions and owner, group).
    pub(crate) fn stamp(&self) -> (u64, u64, u64, u64, u64, u64) {
        (
            self.size,
            self.mtime_ns,
            self.dev,
            self.ino,
            self.access,
            self.gid,
        )
    }

    /// The library cache's identity: size, mtime, ctime, dev, ino.
    pub(crate) fn identity(&self) -> [u64; 5] {
        [self.size, self.mtime_ns, self.ctime_ns, self.dev, self.ino]
    }

    pub(crate) fn dev(&self) -> u64 {
        self.dev
    }

    /// The file's size — the ledger's sizing figure.
    fn size(&self) -> u64 {
        self.size
    }
}

/// One file's stat facts.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Entry {
    path: Box<Path>,
    stat: Stat,
}

/// One walk's result, sorted by path.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Snapshot(Vec<Entry>);

/// What changed between two walks.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Diff {
    /// Dart files whose size or mtime changed.
    pub changed: Vec<PathBuf>,
    /// Whether the change set needs the contexts rebuilt: a file appeared
    /// or vanished, or a non-Dart input the analyzer reads changed.
    pub rebuild: bool,
    /// The Dart files that appeared or vanished — the `rebuild` share the
    /// plugin sidecar's host absorbs as watch events instead of a restart.
    pub moved: Vec<PathBuf>,
    /// Whether a non-Dart analyzer input appeared, vanished or changed —
    /// the `rebuild` share no watch event can carry.
    pub inputs: bool,
    /// Those inputs, by path.
    pub input_paths: Vec<PathBuf>,
    /// Dart files whose stamp held while their status changed (ctime): an
    /// extended attribute or a link count, or a file deleted and created
    /// again under a reused inode with its size, mtime and access — a
    /// change no stamp sees.
    pub touched: Vec<PathBuf>,
}

impl Diff {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && !self.rebuild
    }

    /// Folds in `earlier`, a diff that ran up to where this one starts:
    /// the union of both, each path once — whoever reads the files reads
    /// them as they stand now.
    pub(crate) fn absorb(&mut self, earlier: Diff) {
        fn union(into: &mut Vec<PathBuf>, from: Vec<PathBuf>) {
            into.extend(from);
            into.sort();
            into.dedup();
        }
        union(&mut self.changed, earlier.changed);
        union(&mut self.moved, earlier.moved);
        union(&mut self.input_paths, earlier.input_paths);
        union(&mut self.touched, earlier.touched);
        self.rebuild |= earlier.rebuild;
        self.inputs |= earlier.inputs;
    }

    /// Keeps the paths `keep` admits. A flag a dropped path raised falls
    /// with it; one no path raised stands.
    pub(crate) fn retain(&mut self, keep: impl Fn(&Path) -> bool) {
        let raised = !self.moved.is_empty() || !self.input_paths.is_empty();
        let inputs_raised = !self.input_paths.is_empty();
        for paths in [
            &mut self.changed,
            &mut self.moved,
            &mut self.input_paths,
            &mut self.touched,
        ] {
            paths.retain(|path| keep(path));
        }
        if inputs_raised && self.input_paths.is_empty() {
            self.inputs = false;
        }
        if raised && self.moved.is_empty() && !self.inputs {
            self.rebuild = false;
        }
    }

    /// Records a file whose stat went from `old` to `new`: a `.dart` file
    /// whose stamp moved is a `changed` row (a `touched` one when only
    /// its ctime did), a non-Dart analyzer input whose stamp moved an
    /// input change.
    fn changed(&mut self, path: &Path, old: &Stat, new: &Stat) {
        if old == new {
            if old.ctime_ns != new.ctime_ns && is_dart(path) {
                self.touched.push(path.to_path_buf());
            }
        } else if is_dart(path) {
            self.changed.push(path.to_path_buf());
        } else if analyzer_input(path) {
            self.input(path);
        }
    }

    /// Records a Dart file that appeared or vanished.
    fn moved(&mut self, path: &Path) {
        self.rebuild = true;
        self.moved.push(path.to_path_buf());
    }

    /// Records a non-Dart analyzer input that moved.
    fn input(&mut self, path: &Path) {
        self.rebuild = true;
        self.inputs = true;
        self.input_paths.push(path.to_path_buf());
    }

    /// The appear/vanish arm shared by every diff site: a `.dart` file is
    /// a move, an analyzer input an input change, anything else nothing.
    fn appeared_or_vanished(&mut self, path: &Path) {
        if is_dart(path) {
            self.moved(path);
        } else if analyzer_input(path) {
            self.input(path);
        }
    }
}

/// Whether a changed non-Dart file can change analysis results: every
/// `.yaml`/`.yml` (options include chains, pubspec, data-driven fix
/// files), the `package_config.json` a resolution depends on, the files
/// named `AndroidManifest.xml` the manifest checks read, the Blaze
/// `BUILD` files whose change rebuilds the analysis server's contexts
/// (`ContextManagerImpl._handleWatchEvent`), and the `BUILD.gn` files
/// that root contexts of their own (`ContextLocator._createContextRoots`).
/// Other `.json`/`.xml` —
/// build output, assets, IDE state — are not inputs.
fn analyzer_input(path: &Path) -> bool {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("yaml" | "yml") => true,
        Some("xml") => path
            .file_name()
            .is_some_and(|name| name == "AndroidManifest.xml"),
        Some("json") => path
            .file_name()
            .is_some_and(|name| name == "package_config.json"),
        Some("gn") => path.file_name().is_some_and(|name| name == "BUILD.gn"),
        Some(_) => false,
        None => path.file_name().is_some_and(|name| name == "BUILD"),
    }
}

fn is_dart(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "dart")
}

/// Whether the walk records `path` at all — a Dart source or a non-Dart
/// analyzer input. One rule for both sides of the diff: a file the walk
/// would never emit can never enter the snapshot through a dirty stat.
pub(crate) fn recorded(path: &Path) -> bool {
    is_dart(path) || analyzer_input(path)
}

/// The snapshot entry a dirty path maps to: the path itself when its
/// spelling relative to its root — or to the followed link's target it
/// lies below, whose files the walk spells there — holds no dot segment;
/// the `<dir>/.dart_tool/package_config.json` the walk reads under a dot
/// prefix when the path names the config (or the `.dart_tool` dir
/// itself — a created, removed or renamed tree moves as one event);
/// `None` for every other dot path and for a path outside the walked
/// set and the link targets — the walk never reaches either.
pub(crate) fn merge_target(plan: &WalkPlan, path: &Path) -> Option<PathBuf> {
    // Below a followed link's target the walk spells what it reached
    // through the link, dot segments of the target's own path included:
    // the dot rule runs from the innermost such target, else the root.
    let base = plan
        .links
        .iter()
        .map(|(canonical, _)| canonical)
        .filter(|canonical| path.starts_with(canonical))
        .max_by_key(|canonical| canonical.as_os_str().len())
        .or_else(|| {
            // The innermost walked root: a package root inside a dot
            // folder of another (a synthetic package under `.dart_tool`)
            // is walked on its own.
            plan.walked
                .iter()
                .filter(|root| path.starts_with(root))
                .max_by_key(|root| root.as_os_str().len())
        })?;
    let rel = path.strip_prefix(base).expect("prefix checked");
    let mut rest = rel.components();
    while let Some(component) = rest.next() {
        let name = component.as_os_str();
        if name.as_encoded_bytes().first() != Some(&b'.') {
            continue;
        }
        // The first dot segment decides: only `.dart_tool` reaches the
        // snapshot, and of it only `package_config.json`.
        if name != ".dart_tool" {
            return None;
        }
        return match (rest.next(), rest.next()) {
            (None, _) => Some(path.join("package_config.json")),
            (Some(file), None) if file.as_os_str() == "package_config.json" => {
                Some(path.to_path_buf())
            }
            _ => None,
        };
    }
    Some(path.to_path_buf())
}

/// Whether an event naming `path` can move the snapshot — the merge's
/// own rule: a dot path the walk ignores (the session heartbeat inside
/// `.dart_tool/dartq/`, `.git` writes) and a non-input file never change
/// entries, while a dir or a vanished path may hold recorded entries.
pub(crate) fn moves(plan: &WalkPlan, path: &Path) -> bool {
    merge_target(plan, path).is_some_and(|target| {
        !fs::symlink_metadata(&target).is_ok_and(|meta| meta.is_file())
            || recorded(&target)
            || plan.configs.contains(&target)
    })
}

/// Whether a symbolic link moved where no event under the watched trees
/// reports it: a link that dangled resolves, or a file reached through a
/// link no longer has the stat `snapshot` holds for it (its target was
/// edited, replaced or removed). Only those are probed. The caller walks:
/// the take decides what the link reaches now.
pub(crate) fn links_moved(plan: &WalkPlan, snapshot: &Snapshot) -> bool {
    plan.dangling.iter().any(|link| fs::metadata(link).is_ok())
        || plan
            .linked_files
            .iter()
            .any(|file| stat(file) != snapshot.stat_of(file))
}

/// The recorded files with other hard links whose stat moved (ctime
/// included): the files the caller's take must re-read on top of what the
/// events name. Such a file changes through a name outside the watched
/// trees with no event under them, so each one is re-stat'ed (in
/// parallel; no folder is listed). On macOS a link made after the walk
/// raises an event of its own — xnu's `linkat` posts a status change of
/// the file's folder — and the merge it brings records the new count, so
/// a file of one name is left out until then. Elsewhere such a link
/// reaches no folder's watch (Linux notifies the file's own inode only),
/// so every recorded file is asked.
pub(crate) fn unseen_moves(snapshot: &Snapshot) -> Vec<PathBuf> {
    snapshot
        .0
        .par_iter()
        .filter(|entry| entry.stat.links != 1 || !cfg!(target_os = "macos"))
        .filter(|entry| stat(&entry.path).map(|now| now.identity()) != Some(entry.stat.identity()))
        .map(|entry| entry.path.to_path_buf())
        .collect()
}

/// Whether `diff` — the change from a snapshot whose walk followed the
/// directory links `before` to the one `after` plans — reaches through a
/// followed link to a directory: the followed links differ, or a changed,
/// moved or touched file lies below a link's target. The walk spells such
/// a file under the target, where the analyzer spells it under the link
/// (and under the target too, when the target is analyzed itself), so a
/// server can be handed no change for it by path: it needs a fresh read
/// of the tree.
pub(crate) fn reached_through_links(
    before: &[(PathBuf, PathBuf)],
    after: &WalkPlan,
    diff: &Diff,
) -> bool {
    let sorted = |links: &[(PathBuf, PathBuf)]| {
        let mut links = links.to_vec();
        links.sort();
        links.dedup();
        links
    };
    sorted(before) != sorted(&after.links)
        || diff
            .changed
            .iter()
            .chain(&diff.moved)
            .chain(&diff.touched)
            .any(|path| {
                before
                    .iter()
                    .chain(&after.links)
                    .any(|(target, _)| path.starts_with(target))
            })
}

/// Everything a freshness pass needs precomputed — the walked root set
/// (analysis roots plus the local package roots the reachable configs
/// name) and the individually stat'ed config files. Computed once per
/// snapshot; the journal-maintained path reuses the same plan so both
/// paths always cover the identical surface.
///
/// The plan's own inputs are kept beside it so a config move can re-run
/// the discovery `take` runs — the same code path, never a second
/// implementation to drift.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct WalkPlan {
    /// The directory (and single-file) set `walk_all` covers, outermost
    /// first — the analysis roots plus their local package roots.
    pub(crate) walked: Vec<PathBuf>,
    /// The config files stat'ed individually at every take — the
    /// `packages` override plus each ancestor directory's
    /// `analysis_options.yaml` / `pubspec.yaml` /
    /// `.dart_tool/package_config.json` candidates.
    pub(crate) configs: Vec<PathBuf>,
    /// Which of `configs` sit under a watched tree. The journal path
    /// leaves those to the watcher (their moves arrive as dirty paths)
    /// and re-stats only the rest — the out-of-root ancestors — per
    /// request. `watched[i]` is `false` when the corresponding `configs`
    /// path lies outside `walked`.
    pub(crate) watched: Vec<bool>,
    /// The symlinked directories the last walk followed — `(canonical
    /// target, lexical path)` pairs, refreshed by every full take. The
    /// watch substrate arms an extra recursive watch on each target (the
    /// OS does not report events through a symlink) and maps the reported
    /// canonical paths back to the walk's lexical spelling.
    pub(crate) links: Vec<(PathBuf, PathBuf)>,
    /// The recorded files the last walk reached through a symbolic link
    /// to a file, as it spelled them. An edit of the target names the
    /// target alone (or nothing, outside the watched trees), so every
    /// check re-stats them ([`links_moved`]).
    #[serde(default)]
    pub(crate) linked_files: Vec<PathBuf>,
    /// The symbolic links the last walk met that resolve to nothing, as
    /// it spelled them: their target appearing is no event under the
    /// walked trees, so every check re-probes them ([`links_moved`]).
    #[serde(default)]
    pub(crate) dangling: Vec<PathBuf>,
    roots: Vec<PathBuf>,
    packages: Option<PathBuf>,
    sdk_home: PathBuf,
}

impl WalkPlan {
    /// Re-runs this plan's discovery over the current snapshot: the
    /// ancestor config scan and `package_config.json` parses re-derive
    /// `walked` and `configs` — the same code path a `take` runs, so a
    /// config edit can never desynchronize the plan from the walk.
    fn refresh(&mut self, snapshot: &Snapshot) {
        let next = plan_of(
            &self.roots,
            self.packages.as_deref(),
            &self.sdk_home,
            Some(snapshot),
        );
        self.walked = next.walked;
        self.configs = next.configs;
        self.watched = next.watched;
    }

    /// The analysis roots this plan was computed for.
    pub(crate) fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The `packages` override the spec carries, if any.
    pub(crate) fn packages(&self) -> Option<&Path> {
        self.packages.as_deref()
    }

    /// The installation the SDK lives in.
    pub(crate) fn sdk_home(&self) -> &Path {
        &self.sdk_home
    }
}

/// The plan `take` would compute over `roots` — the analysis roots plus
/// their local package roots, and the ancestor config files re-stat'ed
/// per pass. `snapshot` seeds the nested-package scan (its package
/// configs under `.dart_tool` are parsed for out-of-tree roots); `None`
/// runs the nested discovery pass inline as `take` always did.
fn plan_of(
    roots: &[PathBuf],
    packages: Option<&Path>,
    sdk_home: &Path,
    snapshot: Option<&Snapshot>,
) -> WalkPlan {
    let mut files = Vec::new();
    let mut walked: Vec<PathBuf> = roots.to_vec();
    let mut configs: Vec<PathBuf> = packages.map(Path::to_path_buf).into_iter().collect();
    for root in roots {
        let mut nearest = packages.is_some();
        for dir in root.ancestors() {
            for name in ["analysis_options.yaml", "pubspec.yaml"] {
                files.push(dir.join(name));
            }
            let config = dir.join(".dart_tool").join("package_config.json");
            files.push(config.clone());
            // The analyzer resolves each file through its nearest
            // package config; only that one names reachable roots.
            if !nearest && config.is_file() {
                nearest = true;
                if !configs.contains(&config) {
                    configs.push(config);
                }
            }
        }
    }
    let local = local_filter(sdk_home);
    for config in &configs {
        walked.extend(package_roots(config).into_iter().filter(|p| local(p)));
    }
    // Nested packages (a monorepo under one root) resolve through their
    // own configs: their local roots outside the walked set join it. The
    // plan's nested scan reads the snapshot's own `.dart_tool` entries —
    // the same set `take` discovered on its own pass.
    let nested_source: Vec<PathBuf> = match snapshot {
        Some(snapshot) => snapshot
            .0
            .iter()
            .filter(|e| e.path.ends_with(".dart_tool/package_config.json"))
            .map(|e| e.path.to_path_buf())
            .collect(),
        None => Vec::new(),
    };
    let nested: Vec<PathBuf> = nested_source
        .iter()
        .flat_map(|e| package_roots(e))
        .filter(|p| local(p) && !walked.iter().any(|outer| reaches(outer, p)))
        .collect();
    walked.extend(nested);
    let watched: Vec<bool> = files
        .iter()
        .map(|file| walked.iter().any(|root| file.starts_with(root)))
        .collect();
    WalkPlan {
        walked,
        configs: files,
        watched,
        links: Vec::new(),
        linked_files: Vec::new(),
        dangling: Vec::new(),
        roots: roots.to_vec(),
        packages: packages.map(Path::to_path_buf),
        sdk_home: sdk_home.to_path_buf(),
    }
}

/// The pub-cache/SDK-locality predicate of `take` — a package root
/// outside the SDK and the pub cache is a local path dependency whose
/// edits reach the analysis.
pub(crate) fn local_filter(sdk_home: &Path) -> impl Fn(&Path) -> bool {
    let pub_cache = pub_cache();
    let sdk_home = sdk_home.to_path_buf();
    move |package: &Path| {
        !(package.starts_with(&sdk_home)
            || pub_cache
                .as_deref()
                .is_some_and(|cache| package.starts_with(cache))
            || package
                .components()
                .any(|c| c == Component::Normal(".pub-cache".as_ref())))
    }
}

impl Snapshot {
    /// Walks `roots` (canonical files or directories) plus the package
    /// roots and ancestor configuration files described in the module
    /// docs. `sdk_home` is the installation the SDK lives in (a Flutter
    /// checkout or the Dart SDK root); its files never change under one
    /// key and are not walked.
    #[must_use]
    pub fn take(roots: &[PathBuf], packages: Option<&Path>, sdk_home: &Path) -> Self {
        let mut snapshot = Self::default();
        let mut plan = plan_of(roots, packages, sdk_home, None);
        take_parts(&mut snapshot, &mut plan);
        snapshot
    }

    /// A [`take`] that also returns the [`WalkPlan`] it ran — the
    /// snapshot and its companion stay in lockstep for the
    /// journal-maintained path (`watch::Freshness`).
    pub(crate) fn take_with_plan(
        roots: &[PathBuf],
        packages: Option<&Path>,
        sdk_home: &Path,
    ) -> (Self, WalkPlan) {
        let mut snapshot = Self::default();
        let mut plan = plan_of(roots, packages, sdk_home, None);
        take_parts(&mut snapshot, &mut plan);
        (snapshot, plan)
    }

    /// The plan `take` opens with, computed without walking: the
    /// analysis roots, the ancestor config candidates, and the local
    /// package roots the root-level configs name. The freshness oracle
    /// arms its watcher over this surface before the first take runs,
    /// so the take happens entirely behind live coverage (the surface
    /// the take discovers beyond this joins the watch when the take
    /// installs, its unread window re-covered through the dirty set).
    pub(crate) fn preplan(roots: &[PathBuf], packages: Option<&Path>, sdk_home: &Path) -> WalkPlan {
        plan_of(roots, packages, sdk_home, None)
    }

    /// The walked set a take over `roots` would discover in this
    /// snapshot, sorted: the plan's own roots plus the local package
    /// roots the package configs under them (or under the symlinked dirs
    /// `links` they reach) name — `take_parts`' discovery, read from the
    /// recorded configs instead of a walk.
    pub(crate) fn discovered(
        &self,
        roots: &[PathBuf],
        packages: Option<&Path>,
        sdk_home: &Path,
        links: &[(PathBuf, PathBuf)],
    ) -> Vec<PathBuf> {
        let plan = plan_of(roots, packages, sdk_home, None);
        let local = local_filter(sdk_home);
        let mut walked = plan.walked.clone();
        walked.extend(
            self.0
                .iter()
                .filter(|e| e.path.ends_with(".dart_tool/package_config.json"))
                .filter(|e| {
                    plan.walked.iter().any(|root| e.path.starts_with(root))
                        || links.iter().any(|(target, _)| e.path.starts_with(target))
                })
                .flat_map(|e| package_roots(&e.path))
                .filter(|p| local(p) && !plan.walked.iter().any(|outer| reaches(outer, p))),
        );
        walked.sort();
        walked.dedup();
        walked
    }

    /// The journal-maintained freshness pass: `plan` is this snapshot's
    /// companion (refreshed in place when the config files moved),
    /// `dirty` the paths the watcher observed since the last pass, and
    /// `unwatched` the out-of-root config files re-stat'ed every
    /// request. `watcher_armed` reports whether the watcher covers
    /// `plan.walked`. Returns the [`Diff`] this pass applied — the same
    /// diff `self`'s previous state would report against a fresh `take`.
    ///
    /// Byte-identical to `take` over the same tree: a dirty path under a
    /// walked tree is a stat (present or absent) or a subtree walk when
    /// it names a directory (created, deleted, or renamed trees move as
    /// one event), a dirty path outside the walked set or touching a
    /// link falls back to a full take so the walk's own reachability
    /// decides, a dot-path merges through the walk's own `.dart_tool`
    /// rule ([`merge_target`]), and a config move re-plans through the
    /// same code `take` runs. Returns the applied [`Diff`] plus the
    /// directories the merge subtree-walked — the caller keeps those
    /// dirty one extra request, the window a new dir's own watch may
    /// not yet cover.
    pub(crate) fn take_into(
        &mut self,
        plan: &mut WalkPlan,
        dirty: &[PathBuf],
        unwatched: &[PathBuf],
        watcher_armed: bool,
    ) -> (Diff, Vec<PathBuf>) {
        // Any dirty path outside a watched tree (a watcher that never
        // armed or an out-of-tree event) cannot be trusted to a
        // per-path re-stat — the walk decides. A path spelled through
        // a link's lexical alias or naming a symlink falls back too: the
        // walk emits link trees under the canonical spelling and a linked
        // file under its own, where the merge would canonicalize it to
        // its target, so the take is the truth for anything whose
        // reachability runs through a link. Dot-paths stay: their merge
        // mirrors the walk's own `.dart_tool` rule.
        let safe = watcher_armed
            && dirty.iter().all(|path| {
                plan.walked.iter().any(|root| path.starts_with(root))
                    && !plan
                        .links
                        .iter()
                        .any(|(_, lexical)| path.starts_with(lexical))
                    && !Self::is_link(path)
            });
        if !safe {
            return (self.retake(plan), Vec::new());
        }
        // Config files that moved since the last pass can rename the
        // walked set: refresh the plan when any config (in-tree from the
        // dirty set, out-of-tree from `unwatched`) has a different stat.
        let mut moved = false;
        for (index, file) in plan.configs.iter().enumerate() {
            let in_dirty = plan.watched.get(index).copied().unwrap_or(false)
                && dirty
                    .iter()
                    .any(|path| path == file || file.starts_with(path));
            let out_of_tree = !plan.watched.get(index).copied().unwrap_or(false);
            if !in_dirty && !out_of_tree {
                continue;
            }
            if stat(file) != self.stat_of(file) {
                moved = true;
                break;
            }
        }
        if moved {
            let walked = std::mem::take(&mut plan.walked);
            let configs = std::mem::take(&mut plan.configs);
            plan.refresh(self);
            // The plan's surface renamed — new walked roots carry files
            // no dirty path names, and dropped roots leave entries the
            // walk would never emit. The full take decides both.
            if plan.walked != walked || plan.configs != configs {
                plan.walked = walked;
                plan.configs = configs;
                return (self.retake(plan), Vec::new());
            }
        }
        self.merge_dirty(plan, dirty, unwatched)
    }

    /// Whether `path` is a symlink — a dirty path whose merge would
    /// spell it differently from the full take: a linked directory walked
    /// under its lexical spelling where the take may dedup it under
    /// another, a linked file canonicalized to its target where the take
    /// emits the link's own path. Falls back to the take.
    fn is_link(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|kind| kind.file_type().is_symlink())
    }

    /// The entries anywhere below `dir`.
    pub(crate) fn under<'a>(&'a self, dir: &'a Path) -> impl Iterator<Item = &'a Path> {
        let start = self.0.partition_point(|entry| entry.path.as_ref() < dir);
        self.0[start..]
            .iter()
            .map(|entry| entry.path.as_ref())
            .take_while(move |path| path.starts_with(dir))
    }

    /// The entries directly inside `dir`.
    pub(crate) fn children<'a>(&'a self, dir: &'a Path) -> impl Iterator<Item = &'a Path> {
        let start = self.0.partition_point(|entry| entry.path.as_ref() < dir);
        self.0[start..]
            .iter()
            .map(|entry| entry.path.as_ref())
            .take_while(move |path| path.starts_with(dir))
            .filter(move |path| path.parent() == Some(dir))
    }

    /// `path` resolved to the snapshot's canonical spelling: canonicalize
    /// the nearest existing ancestor and re-join the tail, so a deleted
    /// path (or one inside a just-deleted tree) still lands on the entry
    /// the walk emitted. Falls back to the raw path when nothing
    /// canonicalizes.
    fn canonicalish(path: &Path) -> PathBuf {
        let mut dir = path.to_path_buf();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if let Ok(canonical) = fs::canonicalize(&dir) {
                let mut out = canonical;
                for part in tail.iter().rev() {
                    out.push(part);
                }
                return out;
            }
            match dir.file_name() {
                Some(name) => {
                    tail.push(name.to_os_string());
                    dir.pop();
                }
                None => return path.to_path_buf(),
            }
        }
    }

    /// The fallback pass: re-plan over the current snapshot, re-walk the
    /// whole surface through the same code `take` runs, and diff old
    /// against new — the answer a fresh `take` would give, byte for
    /// byte. The caller's `plan` leaves holding the take's own
    /// discovery (walked set, configs, symlinked dirs).
    fn retake(&mut self, plan: &mut WalkPlan) -> Diff {
        plan.refresh(self);
        let mut fresh = Self::default();
        take_parts(&mut fresh, plan);
        let diff = self.diff(&fresh);
        *self = fresh;
        diff
    }

    /// The entry `path` holds in the snapshot — `None` for a missing or
    /// non-regular file, the same absent the walk reports.
    pub(crate) fn stat_of(&self, path: &Path) -> Option<Stat> {
        self.0
            .binary_search_by(|entry| entry.path.as_ref().cmp(path))
            .ok()
            .map(|index| self.0[index].stat)
    }

    /// Applies the dirty set in place and returns the [`Diff`] it made
    /// plus the dirs it subtree-walked: each touched path's current
    /// stat replaces (or drops) the entry, and a new file inserts at
    /// its sorted slot. A touched path that names a directory moves as
    /// a subtree — the watcher reports created, deleted and renamed
    /// trees by their root alone — so the entries under its prefix are
    /// replaced by exactly what a subtree walk finds; symlinked dirs
    /// the subtree walk discovers join `plan.links` so the watcher can
    /// cover their real trees. `dirty` is guaranteed under
    /// `plan.walked` (the caller checked); dot-paths map through
    /// [`merge_target`] to the one `.dart_tool` file the walk reads;
    /// `unwatched` carries the out-of-root configs' own re-stat.
    fn merge_dirty(
        &mut self,
        plan: &mut WalkPlan,
        dirty: &[PathBuf],
        unwatched: &[PathBuf],
    ) -> (Diff, Vec<PathBuf>) {
        let mut diff = Diff::default();
        // Dirty events can name a file through a symlinked directory's
        // lexical alias while the snapshot stores the walk's canonical
        // spelling — resolve each touched path to its canonical form so
        // every merge hits the entry the walk emitted. `unwatched`
        // paths are plan-computed spellings, already canonical. The
        // spelling side stays: the caller carries plan-spelled dirs,
        // not canonical ones, into the next request's dirty set.
        let mut touched: Vec<(PathBuf, PathBuf)> = dirty
            .iter()
            .filter_map(|path| {
                merge_target(plan, path).map(|target| (Self::canonicalish(&target), target))
            })
            .collect();
        touched.extend(unwatched.iter().map(|path| (path.clone(), path.clone())));
        touched.sort_unstable();
        touched.dedup();
        // A subtree merge rewrites every entry under its prefix; a
        // touched path inside a merged subtree is already covered by
        // it, so its own stat is skipped.
        let mut subtrees: Vec<PathBuf> = Vec::new();
        let mut merged_dirs: Vec<PathBuf> = Vec::new();
        for (path, spelling) in touched {
            if subtrees.iter().any(|dir| path.starts_with(dir)) {
                continue;
            }
            STAT_CALLS.fetch_add(1, AtomicOrdering::Relaxed);
            match fs::metadata(&path) {
                Ok(meta) if meta.is_dir() => {
                    self.merge_subtree(&path, plan, &mut diff);
                    subtrees.push(path);
                    merged_dirs.push(spelling);
                }
                Ok(meta) => {
                    if !recorded(&path) && !plan.configs.contains(&path) {
                        // Not an analyzer input — the walk never emits
                        // it, so the merge never records it either.
                        continue;
                    }
                    let stat = Stat::of(&meta);
                    match self.index(&path) {
                        Ok(index) => {
                            diff.changed(&path, &self.0[index].stat, &stat);
                            // The ctime and link legs refresh even when
                            // the stamp holds.
                            self.0[index].stat = stat;
                        }
                        Err(index) => {
                            // A file the snapshot never held is the
                            // walk's add arm — `rebuild`, not `changed`.
                            Self::classify_gone(&mut diff, &path);
                            self.0.insert(
                                index,
                                Entry {
                                    path: path.into_boxed_path(),
                                    stat,
                                },
                            );
                        }
                    }
                }
                Err(_) => self.drop_path(&path, &mut diff),
            }
        }
        (diff, merged_dirs)
    }

    /// The diff classification of a vanished path: the walk's add/remove
    /// arms mark `rebuild` for a `.dart` or an analyzer input.
    fn classify_gone(diff: &mut Diff, path: &Path) {
        diff.appeared_or_vanished(path);
    }

    /// `binary_search` on the sorted entry vector.
    fn index(&self, path: &Path) -> Result<usize, usize> {
        self.0
            .binary_search_by(|entry| entry.path.as_ref().cmp(path))
    }

    /// Drops the entry at `path` plus every entry under it (a deleted
    /// directory's files leave no metadata — both shapes are covered),
    /// classifying each removal into `diff`.
    fn drop_path(&mut self, path: &Path, diff: &mut Diff) {
        let index = match self.index(path) {
            Ok(index) => {
                let gone = self.0.remove(index);
                Self::classify_gone(diff, &gone.path);
                index
            }
            Err(index) => index,
        };
        while index < self.0.len() && self.0[index].path.starts_with(path) {
            let gone = self.0.remove(index);
            Self::classify_gone(diff, &gone.path);
        }
    }

    /// Replaces what a walk of `dir`'s subtree emits — the same
    /// discovery `take` runs (dot-rules, `.dart_tool` configs,
    /// symlinks). `dir` itself is never an entry: the walk emits files
    /// alone. Because link trees emit under the canonical spelling, the
    /// emitted set can land outside `dir`'s own prefix: each emitted
    /// entry upserts at its sorted slot, every stale entry under `dir`
    /// drops, and the whole swap diffs like the whole-snapshot merge
    /// does. A canonical dir that is ONLY reachable through this
    /// subtree (an out-of-plan link target) and is no longer emitted —
    /// a retargeted or vanished link — has its stale span dropped too;
    /// a canonical that is itself walked is another walk's business.
    /// Newly discovered links join `plan.links`.
    fn merge_subtree(&mut self, dir: &Path, plan: &mut WalkPlan, diff: &mut Diff) {
        // The canonical prefixes this subtree alone could have
        // emitted: every recorded link whose lexical alias sits under
        // `dir` — retargeting or removing the link makes them stale.
        let old_canonicals: Vec<PathBuf> = plan
            .links
            .iter()
            .filter(|(_, lexical)| lexical.starts_with(dir))
            .map(|(canonical, _)| canonical.clone())
            .collect();
        let mut entries = Vec::new();
        let visited = Mutex::new(FxHashSet::default());
        let found = Mutex::new(Links::default());
        walk(dir, dir, false, &visited, &found, &mut entries);
        entries.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        entries.dedup_by(|a, b| a.path == b.path);
        let found = found.into_inner();
        for link in found.dirs {
            if !plan.links.contains(&link) {
                plan.links.push(link);
            }
        }
        // The subtree's file and dangling links are what this walk met;
        // one left outside it by a link it no longer reaches is a stale
        // probe at worst — a stat that matches, or one more walk.
        let replace = |held: &mut Vec<PathBuf>, met: Vec<PathBuf>| {
            held.retain(|path| !path.starts_with(dir));
            held.extend(met);
            held.sort();
            held.dedup();
        };
        replace(&mut plan.linked_files, found.files);
        replace(&mut plan.dangling, found.dangling);
        // The emitted set is the subtree's truth. Anything under `dir`
        // it no longer spells is gone; anything it spells under a
        // link's canonical upserts wherever it lands — the same inode
        // can only be emitted once per take, so an existing row at that
        // path is this file's earlier form.
        let mut index = self.index(dir).unwrap_or_else(|index| index);
        while index < self.0.len() && self.0[index].path.starts_with(dir) {
            if entries.iter().any(|entry| entry.path == self.0[index].path) {
                index += 1;
            } else {
                let gone = self.0.remove(index);
                Self::classify_gone(diff, &gone.path);
            }
        }
        for canonical in old_canonicals {
            // Only an out-of-walk canonical's span is this subtree's to
            // drop; a walked root's own coverage re-emits it.
            if plan.walked.iter().any(|root| canonical.starts_with(root)) {
                continue;
            }
            let mut index = self.index(&canonical).unwrap_or_else(|index| index);
            while index < self.0.len() && self.0[index].path.starts_with(&canonical) {
                if entries.iter().any(|entry| entry.path == self.0[index].path) {
                    index += 1;
                } else {
                    let gone = self.0.remove(index);
                    Self::classify_gone(diff, &gone.path);
                }
            }
        }
        for entry in entries {
            match self.index(&entry.path) {
                Ok(index) => {
                    diff.changed(&entry.path, &self.0[index].stat, &entry.stat);
                    self.0[index].stat = entry.stat;
                }
                Err(index) => {
                    Self::classify_gone(diff, &entry.path);
                    self.0.insert(index, entry);
                }
            }
        }
    }

    /// The change set from `self` (older) to `newer`.
    #[must_use]
    pub fn diff(&self, newer: &Self) -> Diff {
        self.diff_where(newer, |_| true)
    }

    /// [`Snapshot::diff`] over the paths `keep` admits.
    #[must_use]
    pub fn diff_where(&self, newer: &Self, keep: impl Fn(&Path) -> bool) -> Diff {
        let mut diff = Diff::default();
        let (mut old, mut new) = (self.0.iter().peekable(), newer.0.iter().peekable());
        loop {
            let order = match (old.peek(), new.peek()) {
                (None, None) => break,
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(a), Some(b)) => a.path.cmp(&b.path),
            };
            match order {
                Ordering::Equal => {
                    let (a, b) = (old.next().expect("peeked"), new.next().expect("peeked"));
                    if keep(&b.path) {
                        diff.changed(&b.path, &a.stat, &b.stat);
                    }
                }
                Ordering::Less => {
                    let gone = old.next().expect("peeked");
                    if keep(&gone.path) {
                        diff.appeared_or_vanished(&gone.path);
                    }
                }
                Ordering::Greater => {
                    let added = new.next().expect("peeked");
                    if keep(&added.path) {
                        diff.appeared_or_vanished(&added.path);
                    }
                }
            }
        }
        diff
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The total size of the `.dart` files the snapshot records — the
    /// ledger's source-size figure off the walk the oracle already paid,
    /// never a second one.
    #[must_use]
    pub fn dart_bytes(&self) -> u64 {
        self.0
            .iter()
            .filter(|entry| is_dart(&entry.path))
            .map(|entry| entry.stat.size())
            .sum()
    }

    /// The walk's stamp set — every recorded path with its `(size,
    /// mtime_ns, dev, ino, access, gid)` facts, in the snapshot's path order: the
    /// exact set an answered-turn record pins and its probe re-derives
    /// (#4278). Both sides come from this one derivation, so the
    /// set-equality comparison never spells the facts two ways.
    #[must_use]
    pub fn stamps(&self) -> Vec<(PathBuf, u64, u64, u64, u64, u64, u64)> {
        self.0
            .iter()
            .map(|entry| {
                let (size, mtime, dev, ino, access, gid) = entry.stat.stamp();
                (entry.path.to_path_buf(), size, mtime, dev, ino, access, gid)
            })
            .collect()
    }

    /// [`Snapshot::stamps`] without the copies: each recorded path with
    /// its stamp legs.
    pub(crate) fn stamp_legs(&self) -> impl Iterator<Item = (&Path, [u64; 6])> {
        self.0.iter().map(|entry| {
            let (size, mtime, dev, ino, access, gid) = entry.stat.stamp();
            (&*entry.path, [size, mtime, dev, ino, access, gid])
        })
    }

    /// Each recorded path's library-cache identity ([`Stat::identity`]),
    /// in [`Snapshot::stamps`]' order.
    pub(crate) fn identities(&self) -> Vec<[u64; 5]> {
        self.0.iter().map(|entry| entry.stat.identity()).collect()
    }

    /// Every recorded path with its stat, in path order.
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&Path, &Stat)> {
        self.0.iter().map(|entry| (&*entry.path, &entry.stat))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Every `.dart` file the walk would record under `roots` (canonical
/// directories), with its stat — the same dot-entry and symlink rules as
/// [`Snapshot::take`], without the package roots and configs around them.
pub(crate) fn dart_files(roots: &[PathBuf]) -> Vec<(PathBuf, Stat)> {
    let visited = Mutex::new(FxHashSet::default());
    let links = Mutex::new(Links::default());
    let mut entries = Vec::new();
    for root in roots {
        walk(root, root, false, &visited, &links, &mut entries);
    }
    entries
        .into_iter()
        .filter(|entry| is_dart(&entry.path))
        .map(|entry| (entry.path.into_path_buf(), entry.stat))
        .collect()
}

/// The stat digest of every regular file under `roots` — dot directories
/// and `build` output directories aside, symlinked directories not
/// followed. An analyzer plugin running inside the server may read any of
/// them (a rule config, a name list), and the freshness walk records only
/// Dart sources and analyzer inputs: this digest stands in for the reads
/// no walk observes.
pub(crate) fn tree_digest(roots: &[PathBuf]) -> u64 {
    fn files(dir: &Path, out: &mut Vec<(PathBuf, Stat)>) {
        let Ok(read) = fs::read_dir(dir) else {
            return;
        };
        let mut dirs = Vec::new();
        for entry in read.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            if kind.is_dir() {
                if name.as_encoded_bytes().first() != Some(&b'.') && name != "build" {
                    dirs.push(entry.path());
                }
            } else if let Some(stat) = stat(&entry.path()) {
                out.push((entry.path(), stat));
            }
        }
        let nested: Vec<Vec<(PathBuf, Stat)>> = dirs
            .par_iter()
            .map(|dir| {
                let mut nested = Vec::new();
                files(dir, &mut nested);
                nested
            })
            .collect();
        out.extend(nested.into_iter().flatten());
    }
    let mut entries: Vec<(PathBuf, Stat)> = roots
        .par_iter()
        .flat_map_iter(|root| {
            let mut out = Vec::new();
            files(root, &mut out);
            out
        })
        .collect();
    entries.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
    entries.dedup_by(|a, b| a.0 == b.0);
    let mut hasher = blake3::Hasher::new();
    for (path, stat) in &entries {
        hasher.update(path.as_os_str().as_encoded_bytes());
        for leg in [stat.size, stat.mtime_ns, stat.dev, stat.ino] {
            hasher.update(&leg.to_le_bytes());
        }
    }
    u64::from_le_bytes(
        hasher.finalize().as_bytes()[..8]
            .try_into()
            .expect("8 bytes"),
    )
}

/// The walk `take` runs over a plan: `walk_all` over `plan.walked` (the
/// roots plus their package roots), the nested-package scan for roots
/// the snapshot's `.dart_tool` entries name, and the per-file stat of
/// `plan.configs`. `plan` refreshes in place when the nested pass adds
/// walked roots and collects the symlinked directories the walk
/// followed into `plan.links`, so the caller's plan matches the
/// snapshot produced.
fn take_parts(snapshot: &mut Snapshot, plan: &mut WalkPlan) {
    let local = local_filter(&plan.sdk_home);
    let visited = Mutex::new(FxHashSet::default());
    let links = Mutex::new(Links::default());
    let mut entries = walk_all(plan.walked.clone(), &visited, &links);
    // Nested packages (a monorepo under one root) resolve through their
    // own configs: their local roots outside the walked set join it.
    let nested: Vec<PathBuf> = entries
        .iter()
        .filter(|e| e.path.ends_with(".dart_tool/package_config.json"))
        .flat_map(|e| package_roots(&e.path))
        .filter(|p| local(p) && !plan.walked.iter().any(|outer| reaches(outer, p)))
        .collect();
    if !nested.is_empty() {
        plan.walked.extend(nested.iter().cloned());
        entries.extend(walk_all(nested, &visited, &links));
    }
    for file in &plan.configs {
        if let Some(stat) = stat(file) {
            entries.push(Entry {
                path: file.clone().into_boxed_path(),
                stat,
            });
        }
    }
    entries.par_sort_unstable_by(|a, b| a.path.cmp(&b.path));
    entries.dedup_by(|a, b| a.path == b.path);
    *snapshot = Snapshot(entries);
    drop(local);
    links.into_inner().install(plan);
}

/// Whether a walk of `outer` reaches `path`: it lies below `outer` with
/// no dot folder on the way.
fn reaches(outer: &Path, path: &Path) -> bool {
    path.strip_prefix(outer).is_ok_and(|rest| {
        !rest
            .components()
            .any(|part| part.as_os_str().as_encoded_bytes().first() == Some(&b'.'))
    })
}

/// What a walk met through symbolic links: the directories it followed
/// — `(canonical target, lexical path)` — the recorded files it reached
/// through a link to a file, and the links that resolve to nothing, both
/// as it spelled them.
#[derive(Default)]
struct Links {
    dirs: Vec<(PathBuf, PathBuf)>,
    files: Vec<PathBuf>,
    dangling: Vec<PathBuf>,
}

impl Links {
    /// Moves what was met into `plan`, replacing what it held.
    fn install(self, plan: &mut WalkPlan) {
        plan.links = self.dirs;
        plan.linked_files = self.files;
        plan.dangling = self.dangling;
        plan.linked_files.sort();
        plan.dangling.sort();
    }
}

/// Walks `paths` (directories or files) in parallel, outermost first so a
/// nested path is never walked twice — unless the outer walk never reaches
/// it, below a dot folder (a synthetic package under `.dart_tool`, whose
/// files the analyzer reads as a dependency). `links` collects what the
/// walk met through symbolic links.
fn walk_all(
    mut paths: Vec<PathBuf>,
    visited: &Mutex<FxHashSet<PathBuf>>,
    links: &Mutex<Links>,
) -> Vec<Entry> {
    paths.sort();
    paths.dedup();
    let mut kept: Vec<PathBuf> = Vec::with_capacity(paths.len());
    for path in paths {
        if !kept.iter().any(|outer| reaches(outer, &path)) {
            kept.push(path);
        }
    }
    kept.par_iter()
        .flat_map_iter(|path| {
            let mut out = Vec::new();
            if path.is_dir() {
                walk(path, path, false, visited, links, &mut out);
            } else {
                stat_into(path, path, &mut out);
            }
            out
        })
        .collect()
}

/// One directory, its subdirectories in parallel. Dot-entries are skipped;
/// symlinked directories are followed once per canonical target — and
/// emitted under the CANONICAL spelling: two spellings of one directory
/// race to fill `visited`, so letting the canonical path win makes the
/// winner's output identical to the loser's, and the whole take
/// deterministic whichever branch walks the tree. `emit` is the spelling
/// every entry under this subtree takes; a dir whose canonical differs
/// from `emit` is a link — recorded — and its subtree re-roots at the
/// canonical path.
///
/// Two syscalls are skipped where the answer is already known: a real
/// subdirectory of a canonical directory is canonical under the parent's
/// spelling (`known`), so only entry points and symlinked dirs pay a
/// `realpath`; and a regular file the walk does not record is never
/// stat'ed — `d_type` already told it apart from a directory.
fn walk(
    dir: &Path,
    emit: &Path,
    known: bool,
    visited: &Mutex<FxHashSet<PathBuf>>,
    links: &Mutex<Links>,
    out: &mut Vec<Entry>,
) {
    let mut emit = emit.to_path_buf();
    let canonical = if known {
        Some(emit.clone())
    } else {
        fs::canonicalize(dir).ok()
    };
    if let Some(canonical) = canonical {
        if canonical != emit {
            links
                .lock()
                .dirs
                .push((canonical.clone(), dir.to_path_buf()));
            emit = canonical.clone();
        }
        if !visited.lock().insert(canonical) {
            return;
        }
    }
    let Ok(read) = fs::read_dir(dir) else {
        return;
    };
    let mut dirs = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name();
        if name.as_encoded_bytes().first() == Some(&b'.') {
            // A nested package's resolution lives under its dot-directory.
            if name == ".dart_tool" {
                stat_into(
                    &entry.path().join("package_config.json"),
                    &emit.join(".dart_tool").join("package_config.json"),
                    out,
                );
            }
            continue;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            dirs.push((path, emit.join(&name), true));
            continue;
        }
        if kind.is_file() && !recorded(&path) {
            continue;
        }
        let metadata = if kind.is_symlink() {
            fs::metadata(&path)
        } else {
            entry.metadata()
        };
        let Ok(metadata) = metadata else {
            if kind.is_symlink() {
                links.lock().dangling.push(emit.join(&name));
            }
            continue;
        };
        if metadata.is_dir() {
            dirs.push((path, emit.join(&name), false));
        } else if recorded(&path) {
            // Only analyzer inputs are recorded — the same predicate
            // the journal merge's insert arm applies.
            if kind.is_symlink() {
                links.lock().files.push(emit.join(&name));
            }
            out.push(entry_of(emit.join(&name), &metadata));
        }
    }
    let nested: Vec<Vec<Entry>> = dirs
        .par_iter()
        .map(|(dir, emit, known)| {
            let mut nested = Vec::new();
            walk(dir, emit, *known, visited, links, &mut nested);
            nested
        })
        .collect();
    out.extend(nested.into_iter().flatten());
}

/// Stats `path` and emits the entry under `spelling` — the walk's
/// canonical-spelling rule keeps link-reached configs consistent with
/// their root tree's own emission.
fn stat_into(path: &Path, spelling: &Path, out: &mut Vec<Entry>) {
    if let Some(stat) = stat(path) {
        out.push(Entry {
            path: spelling.into(),
            stat,
        });
    }
}

fn entry_of(path: PathBuf, metadata: &fs::Metadata) -> Entry {
    Entry {
        path: path.into_boxed_path(),
        stat: Stat::of(metadata),
    }
}

/// The pub cache root: `$PUB_CACHE`, else `~/.pub-cache` (unix) or
/// `%LOCALAPPDATA%\Pub\Cache` (Windows).
pub(crate) fn pub_cache() -> Option<PathBuf> {
    if let Some(cache) = std::env::var_os("PUB_CACHE").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(cache));
    }
    if cfg!(windows) {
        return std::env::var_os("LOCALAPPDATA")
            .map(|dir| PathBuf::from(dir).join("Pub").join("Cache"));
    }
    std::env::home_dir().map(|home| home.join(".pub-cache"))
}

/// The package roots a `package_config.json` names, resolved against the
/// file's directory. An unreadable file names none.
fn package_roots(config: &Path) -> Vec<PathBuf> {
    packages(config).into_iter().map(|(root, _)| root).collect()
}

/// Each package of a `package_config.json` as `(root, package: dir)`,
/// resolved against the file's directory. An unreadable file names none,
/// a package whose URIs carry another scheme is left out.
pub(crate) fn packages(config: &Path) -> Vec<(PathBuf, PathBuf)> {
    #[derive(serde::Deserialize)]
    struct Config {
        packages: Vec<Package>,
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Package {
        root_uri: String,
        package_uri: Option<String>,
    }
    let Some(base) = config.parent() else {
        return Vec::new();
    };
    let Ok(config) = fs::read(config)
        .map_err(|_| ())
        .and_then(|bytes| serde_json::from_slice::<Config>(&bytes).map_err(|_| ()))
    else {
        return Vec::new();
    };
    config
        .packages
        .into_iter()
        .filter_map(|package| {
            let uri = package.root_uri;
            let path = match uri.strip_prefix("file://") {
                Some(absolute) => PathBuf::from(percent_decode(absolute)),
                None if uri.contains(':') => return None,
                None => base.join(percent_decode(&uri)),
            };
            let root = lexical(&path);
            let lib = package.package_uri.as_deref().unwrap_or("lib/");
            if lib.contains(':') {
                return None;
            }
            let lib = lexical(&root.join(percent_decode(lib)));
            Some((root, lib))
        })
        .collect()
}

pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = text
                .get(i + 1..i + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `..` and `.` folded without touching the file system.
pub(crate) fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A package root below a dot folder of the walked root — a synthetic
    /// package under `.dart_tool`, which the analyzer reads as a
    /// dependency — is walked on its own, and an event there merges; the
    /// rest of the dot folder stays out.
    #[test]
    fn a_package_under_a_dot_folder_is_walked() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonical");
        let write = |file: &str, text: &str| {
            let path = root.join(file);
            fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            fs::write(path, text).expect("write");
        };
        write("pubspec.yaml", "name: w\n");
        write("lib/a.dart", "var a;");
        write(
            ".dart_tool/package_config.json",
            r#"{"configVersion":2,"packages":[{"name":"w","rootUri":"../"},{"name":"flutter_gen","rootUri":"flutter_gen"}]}"#,
        );
        write(".dart_tool/flutter_gen/gen_l10n/l.dart", "var l;");
        write(".dart_tool/build/generated/w/lib/g.dart", "var g;");
        let (snapshot, plan) =
            Snapshot::take_with_plan(std::slice::from_ref(&root), None, Path::new("/sdk"));
        let l = root.join(".dart_tool/flutter_gen/gen_l10n/l.dart");
        assert!(
            snapshot.stat_of(&l).is_some(),
            "the synthetic package is walked"
        );
        assert!(
            snapshot
                .stat_of(&root.join(".dart_tool/build/generated/w/lib/g.dart"))
                .is_none(),
            "the rest of .dart_tool is not"
        );
        assert_eq!(merge_target(&plan, &l), Some(l));
        assert_eq!(
            merge_target(&plan, &root.join(".dart_tool/build/generated/w/lib/g.dart")),
            None
        );
    }

    /// A recorded file with another hard link outside the walked tree —
    /// one there at the walk or made since — written in place through
    /// that name, is a move the re-stat of the files with other links
    /// finds; a link made since counts once its folder's event merged.
    #[cfg(unix)]
    #[test]
    fn a_hard_link_written_elsewhere_moves_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = fs::canonicalize(dir.path()).expect("canonical");
        let root = base.join("app");
        fs::create_dir_all(root.join("lib")).expect("dirs");
        fs::write(root.join("pubspec.yaml"), "name: w\n").expect("pubspec");
        fs::write(root.join("lib/a.dart"), "var a = 1;").expect("a");
        fs::write(root.join("lib/b.dart"), "var b = 1;").expect("b");
        let elsewhere = base.join("a.dart");
        fs::hard_link(root.join("lib/a.dart"), &elsewhere).expect("hard link");
        let (snapshot, plan) =
            Snapshot::take_with_plan(std::slice::from_ref(&root), None, Path::new("/sdk"));
        assert!(plan.linked_files.is_empty(), "no symbolic link");
        assert!(!links_moved(&plan, &snapshot), "no symbolic link moves");
        assert!(unseen_moves(&snapshot).is_empty(), "quiet");

        fs::write(&elsewhere, "var a = 'edited';").expect("write in place");
        assert_eq!(
            unseen_moves(&snapshot),
            vec![root.join("lib/a.dart")],
            "the other name's write"
        );
        let mut snapshot =
            Snapshot::take_with_plan(std::slice::from_ref(&root), None, Path::new("/sdk")).0;
        assert!(unseen_moves(&snapshot).is_empty(), "the walk records it");

        // A link made after the walk, to a file that had one name: on
        // macOS a file of one name is not re-stat'ed (elsewhere the link's
        // ctime is found), the link's event (its folder's status change
        // there) merges the folder, which records the new count, and a
        // write through the new name moves the file again.
        let b = root.join("lib/b.dart");
        let later = base.join("b.dart.later");
        fs::hard_link(&b, &later).expect("a later hard link");
        assert_eq!(
            unseen_moves(&snapshot).is_empty(),
            cfg!(target_os = "macos"),
            "one name at the walk"
        );
        let mut plan = plan_of(std::slice::from_ref(&root), None, Path::new("/sdk"), None);
        let (diff, _) = snapshot.take_into(&mut plan, &[root.join("lib")], &[], true);
        assert_eq!(diff.touched, vec![b.clone()], "a status change, no edit");
        assert!(unseen_moves(&snapshot).is_empty(), "the merge recorded it");
        fs::write(&later, "var b = 'edited';").expect("write through the later name");
        assert_eq!(
            unseen_moves(&snapshot),
            vec![b.clone()],
            "the later name's write"
        );
        let (diff, _) = snapshot.take_into(&mut plan, std::slice::from_ref(&b), &[], true);
        assert_eq!(diff.changed, vec![b], "an edit");
    }

    /// A change below a followed directory link's target, or a change of
    /// the followed links themselves, reaches through links; a plain edit
    /// or one of a linked file (spelled under its own name) does not.
    #[test]
    fn changes_through_directory_links_are_told_apart() {
        let mut plan = plan_of(&[PathBuf::from("/w")], None, Path::new("/sdk"), None);
        let links = vec![(PathBuf::from("/out"), PathBuf::from("/w/lib/odir"))];
        plan.links.clone_from(&links);
        let diff = |path: &str| Diff {
            changed: vec![PathBuf::from(path)],
            ..Diff::default()
        };
        assert!(!reached_through_links(
            &links,
            &plan,
            &diff("/w/lib/a.dart")
        ));
        assert!(!reached_through_links(
            &links,
            &plan,
            &diff("/w/lib/olink.dart")
        ));
        assert!(reached_through_links(&links, &plan, &diff("/out/o.dart")));
        let moved = Diff {
            moved: vec![PathBuf::from("/out/new.dart")],
            ..Diff::default()
        };
        assert!(reached_through_links(&links, &plan, &moved));
        assert!(
            reached_through_links(&[], &plan, &Diff::default()),
            "a link appeared"
        );
        plan.links.clear();
        assert!(
            reached_through_links(&links, &plan, &Diff::default()),
            "a link went"
        );
        assert!(
            reached_through_links(&links, &plan, &diff("/out/o.dart")),
            "below the old one"
        );
    }

    #[test]
    fn dart_files_lists_the_walks_dart_files_with_their_stats() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonical");
        for (file, text) in [
            ("lib/a.dart", "var a;"),
            ("lib/src/b.dart", "var b;"),
            ("lib/notes.txt", "-"),
            ("pubspec.yaml", "name: p"),
            (".dart_tool/x.dart", "var x;"),
            ("lib/.hidden/h.dart", "var h;"),
        ] {
            let path = root.join(file);
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(&path, text).expect("write");
        }
        let mut files = dart_files(std::slice::from_ref(&root));
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let paths: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
        assert_eq!(
            paths,
            vec![root.join("lib/a.dart"), root.join("lib/src/b.dart")]
        );
        for (path, read) in &files {
            assert_eq!(Some(*read), stat(path), "the stat the walk read");
        }
    }

    /// The plugin-read stand-in: any file under the roots moves the
    /// digest — a plugin's name list included — while dot directories
    /// and build outputs do not.
    #[test]
    fn tree_digest_moves_with_any_file_but_dot_dirs_and_build_outputs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = fs::canonicalize(dir.path()).expect("canonical");
        let write = |file: &str, text: &str| {
            let path = root.join(file);
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(&path, text).expect("write");
        };
        write("lib/a.dart", "var a;");
        write("listed.txt", "a\n");
        let roots = std::slice::from_ref(&root);
        let first = tree_digest(roots);
        assert_eq!(tree_digest(roots), first, "an unchanged tree");
        write(".dart_tool/cache.bin", "x");
        write("build/out.txt", "x");
        assert_eq!(tree_digest(roots), first, "dot dirs and build outputs");
        // A size change: a coarse-mtime file system may stamp both writes alike.
        write("listed.txt", "a\nb\n");
        let edited = tree_digest(roots);
        assert_ne!(edited, first, "a non-Dart file a plugin reads");
        write("config/rules.json", "{}");
        assert_ne!(tree_digest(roots), edited, "an added file");
    }

    /// The diff over edits, additions, deletions, configuration changes,
    /// dot-directories and a path dependency outside the root.
    #[test]
    fn the_walk_diff_classifies_edits_additions_and_configuration() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().canonicalize().expect("canonical");
        let app = base.join("app");
        let dep = base.join("dep");
        for path in [
            app.join("lib"),
            app.join(".dart_tool"),
            app.join(".git"),
            dep.join("lib"),
        ] {
            fs::create_dir_all(path).expect("mkdir");
        }
        fs::write(app.join("lib/a.dart"), "var a;").expect("write");
        fs::write(app.join("pubspec.yaml"), "name: app").expect("write");
        fs::write(app.join("README.md"), "x").expect("write");
        fs::write(dep.join("lib/d.dart"), "var d;").expect("write");
        fs::write(
            app.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[{"name":"app","rootUri":"../"},{"name":"dep","rootUri":"../../dep"}]}"#,
        )
        .expect("write");
        let sdk = base.join("sdk");
        let take = || Snapshot::take(std::slice::from_ref(&app), None, &sdk);
        let first = take();
        assert!(
            first.0.iter().any(|e| *e.path == dep.join("lib/d.dart")),
            "path dependency walked"
        );
        assert!(
            first.diff(&take()).is_empty(),
            "an unchanged tree diffs empty"
        );

        fs::write(app.join(".git/HEAD"), "ref").expect("write");
        fs::write(app.join("README.md"), "longer").expect("write");
        assert!(
            first.diff(&take()).is_empty(),
            "dot-dirs and non-inputs are ignored"
        );

        fs::write(dep.join("lib/d.dart"), "var dd;").expect("write");
        let edited = take();
        assert_eq!(
            first.diff(&edited),
            Diff {
                changed: vec![dep.join("lib/d.dart")],
                ..Diff::default()
            }
        );
        // Who may read the file is in the stamp: a chmod, which moves only
        // the ctime, is a change — of a Dart file, and of an input.
        let file = dep.join("lib/d.dart");
        let mut mode = fs::metadata(&file).expect("meta").permissions();
        mode.set_readonly(true);
        fs::set_permissions(&file, mode.clone()).expect("chmod");
        let again = take();
        assert_eq!(
            edited.diff(&again),
            Diff {
                changed: vec![file.clone()],
                ..Diff::default()
            }
        );
        #[allow(clippy::permissions_set_readonly_false)]
        mode.set_readonly(false);
        fs::set_permissions(&file, mode).expect("chmod back");
        let edited = take();
        let pubspec = app.join("pubspec.yaml");
        let mut mode = fs::metadata(&pubspec).expect("meta").permissions();
        mode.set_readonly(true);
        fs::set_permissions(&pubspec, mode.clone()).expect("chmod");
        let diff = edited.diff(&take());
        assert_eq!(diff.input_paths, vec![pubspec.clone()], "a chmod'ed input");
        #[allow(clippy::permissions_set_readonly_false)]
        mode.set_readonly(false);
        fs::set_permissions(&pubspec, mode).expect("chmod back");
        let edited = take();
        // A status change the stamp does not see (a new hard link, outside
        // the walk) is a touch.
        let link = base.join("d.dart.link");
        fs::hard_link(&file, &link).expect("link");
        let linked = take();
        assert_eq!(
            edited.diff(&linked),
            Diff {
                touched: vec![file.clone()],
                ..Diff::default()
            }
        );
        fs::remove_file(&link).expect("unlink");
        let edited = take();

        // A BUILD file is an input: the server rebuilds on its change.
        fs::write(app.join("BUILD"), "").expect("write");
        let built = take();
        assert_eq!(edited.diff(&built).input_paths, vec![app.join("BUILD")]);
        fs::remove_file(app.join("BUILD")).expect("rm");
        let edited = take();

        fs::write(app.join("lib/b.dart"), "var b;").expect("write");
        let added = take();
        let diff = edited.diff(&added);
        assert!(diff.rebuild, "a new Dart file rebuilds");
        assert_eq!(diff.moved, vec![app.join("lib/b.dart")], "as a move");
        assert!(!diff.inputs);
        fs::remove_file(app.join("lib/b.dart")).expect("rm");
        let diff = added.diff(&take());
        assert!(diff.rebuild, "a deleted Dart file rebuilds");
        assert_eq!(diff.moved, vec![app.join("lib/b.dart")], "as a move");

        let before = take();
        fs::write(app.join("pubspec.yaml"), "name: app2").expect("write");
        let diff = before.diff(&take());
        assert!(diff.rebuild, "a pubspec change rebuilds");
        assert!(diff.inputs && diff.moved.is_empty(), "as an input change");
        assert_eq!(diff.input_paths, vec![app.join("pubspec.yaml")]);

        // A nested options file appearing or changing is an input change
        // too: the restart re-decides the plugin posture over it.
        let before = take();
        fs::write(app.join("lib/analysis_options.yaml"), "linter: {}\n").expect("write");
        let added = take();
        let diff = before.diff(&added);
        assert!(
            diff.inputs && diff.moved.is_empty(),
            "a new nested options file"
        );
        fs::write(
            app.join("lib/analysis_options.yaml"),
            "plugins:\n  p: '1'\n",
        )
        .expect("write");
        assert!(added.diff(&take()).inputs, "an edited nested options file");
    }

    /// The stamp set (#4278): the walk's recorded paths in path order
    /// with their full four-leg facts, and the identity legs ride the
    /// same metadata call — a file removed and recreated keeps its size
    /// and mtime (when both are restored) yet names a new inode, the
    /// exact swap the fourth and fifth legs exist to catch.
    #[test]
    fn stamps_pin_paths_and_identity_and_see_inode_swaps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().canonicalize().expect("canonical");
        let app = base.join("app");
        fs::create_dir_all(app.join("lib").join("deep")).expect("mkdir");
        fs::write(app.join("lib/a.dart"), "var a;").expect("write");
        fs::write(app.join("lib/deep/b.dart"), "var b;").expect("write");
        fs::write(app.join("pubspec.yaml"), "name: app").expect("write");
        let sdk = base.join("sdk");
        let stamps = || Snapshot::take(std::slice::from_ref(&app), None, &sdk).stamps();

        let first = stamps();
        let mut paths: Vec<&Path> = first.iter().map(|(path, ..)| path.as_path()).collect();
        paths.sort_unstable();
        let recorded: Vec<PathBuf> = first.iter().map(|(path, ..)| path.clone()).collect();
        assert_eq!(recorded, {
            let mut sorted = recorded.clone();
            sorted.sort_unstable();
            sorted
        });
        assert!(paths.contains(&app.join("lib/deep/b.dart").as_path()));
        assert!(paths.contains(&app.join("pubspec.yaml").as_path()));
        for (path, size, mtime, dev, ino, ..) in &first {
            assert!(*size > 0, "{}", path.display());
            assert!(*mtime > 0);
            #[cfg(unix)]
            assert!(*dev > 0 && *ino > 0, "identity legs on {}", path.display());
            let _ = (dev, ino);
        }
        assert_eq!(stamps(), first, "an unchanged tree stamps identically");

        // The identity swap: same bytes written back after a remove, the
        // mtime restored — size and mtime legs equal, the inode leg not.
        let a = app.join("lib/a.dart");
        let (size, mtime) = first
            .iter()
            .find(|(path, ..)| path == &a)
            .map(|(_, size, mtime, ..)| (*size, *mtime))
            .expect("a.dart stamped");
        // A hard link outside the scanned tree keeps the old inode alive,
        // so the recreate cannot reuse its number (Linux reuses freed inode
        // numbers at once; macOS did so by luck).
        let pin = base.join("a.dart.pin");
        fs::hard_link(&a, &pin).expect("pin old inode");
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::remove_file(&a).expect("rm");
        fs::write(&a, "var a;").expect("recreate");
        std::fs::File::options()
            .write(true)
            .open(&a)
            .and_then(|file| {
                file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(mtime))
            })
            .expect("restore mtime");
        let swapped = stamps();
        let entry = swapped
            .iter()
            .find(|(path, ..)| path == &a)
            .map(|(_, size, mtime, dev, ino, ..)| (*size, *mtime, *dev, *ino))
            .expect("a.dart re-stamped");
        assert_eq!((entry.0, entry.1), (size, mtime), "the stat legs hold");
        #[cfg(unix)]
        assert_ne!(
            (entry.2, entry.3),
            first
                .iter()
                .find(|(path, ..)| path == &a)
                .map(|(_, _, _, dev, ino, ..)| (*dev, *ino))
                .expect("a.dart stamped"),
            "a recreated file names a new inode"
        );
    }
}
