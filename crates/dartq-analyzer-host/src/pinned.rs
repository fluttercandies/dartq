//! The pinned inputs: the `package:` directories of every package a
//! package config names outside the freshness walk — hosted and git
//! dependencies in the pub cache, the packages of the SDK installation —
//! and the SDK's own `lib/`.
//!
//! The walk leaves them out and no watcher reports them, but the analyzer
//! reads them by content like any other file: an in-place edit of a
//! pub-cache package changes what `dart analyze` reports. So every answer
//! served without a server — the answered-turn record and the library
//! cache — is held to them, and a live daemon re-stats them on every ask
//! and restarts its server when they moved. [`Pinned`] is
//! their stat set: one stat per recorded file (the walk's own
//! [`crate::snapshot::recorded`] rule, dot entries included), taken in
//! parallel per directory, symlinked directories followed once per
//! target.
//!
//! The paths pubspec validation asks about ([`crate::pubspec_paths`])
//! are pinned the same way, at the granularity the validators read them:
//! no watcher reports an asset folder that vanishes as an input. Reads
//! that are unknown (a pubspec that does not parse) pin nothing that
//! could ever match: every fold and every stamp set differs from the
//! last.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::snapshot::{Snapshot, Stat, recorded};

/// The stat set of the pinned directories, sorted by directory.
#[derive(Debug, Default)]
pub(crate) struct Pinned {
    dirs: Vec<Dir>,
    reads: crate::pubspec_paths::Observed,
}

/// One pinned directory as its walk found it.
#[derive(Debug)]
struct Dir {
    /// The spelling the package config gives.
    path: PathBuf,
    /// Every recorded file with its stat, in path order.
    entries: Vec<(PathBuf, Stat)>,
}

/// The pinned directories of the tree `snapshot` holds: the `package:`
/// directory of each package the walked package configs (and the
/// `packages` override) name outside the walk, and the SDK's `lib/`;
/// sorted, a directory inside another left out.
pub(crate) fn dirs(
    snapshot: &Snapshot,
    packages: Option<&Path>,
    sdk_root: &Path,
    sdk_home: &Path,
) -> Vec<PathBuf> {
    let local = crate::snapshot::local_filter(sdk_home);
    let configs = snapshot
        .entries()
        .map(|(path, _)| path)
        .filter(|path| path.ends_with(".dart_tool/package_config.json"))
        .chain(packages);
    let dirs: Vec<PathBuf> = configs
        .flat_map(crate::snapshot::packages)
        .filter(|(root, _)| !local(root))
        .map(|(_, lib)| lib)
        .chain(std::iter::once(sdk_root.join("lib")))
        .collect();
    outermost(dirs)
}

/// `dirs` sorted and deduplicated, a directory inside another left out.
fn outermost(mut dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dirs.sort();
    dirs.dedup();
    // Sorted by components, the dirs inside a kept one follow it before
    // any other kept dir: only the last kept can hold the next.
    let mut kept: Vec<PathBuf> = Vec::with_capacity(dirs.len());
    for dir in dirs {
        if kept.last().is_none_or(|outer| !dir.starts_with(outer)) {
            kept.push(dir);
        }
    }
    kept
}

/// What a walk read of each directory: the directory's stamp, taken
/// before the read, and the entries the walk acts on. Adding, removing or
/// renaming an entry moves its directory's mtime and ctime, so a directory
/// whose stamp still holds lists the same entries: a later walk
/// ([`Pinned::take_reusing`]) re-stats them without reading it again.
#[derive(Debug, Default)]
pub(crate) struct Listings(FxHashMap<PathBuf, Arc<Listing>>);

#[derive(Debug)]
struct Listing {
    stamp: [u64; 5],
    entries: Vec<(PathBuf, Kind)>,
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Dir,
    /// A recorded file.
    File,
    Symlink,
}

/// How recent a directory's change may be for its listing to be kept: a
/// file system that stamps in whole seconds (two on FAT) gives a change
/// made in the same tick as the read the stamp the read saw.
const RACY_NS: u64 = 3_000_000_000;

/// Whether a directory stamped `stamp` (a [`Stat::identity`]: size,
/// mtime, ctime, dev, ino) changed long enough before `now` (ns since
/// the epoch) that any later change moves its stamp.
fn settled(stamp: [u64; 5], now: u64) -> bool {
    stamp[1].max(stamp[2]).saturating_add(RACY_NS) < now
}

impl Pinned {
    /// Walks `dirs` (as [`dirs`] lists them).
    pub(crate) fn take(dirs: &[PathBuf]) -> Self {
        Self::take_reusing(dirs, &mut Listings::default())
    }

    /// [`Pinned::take`], reading again only the directories whose stamp
    /// moved since `listings` was taken; `listings` becomes this walk's.
    pub(crate) fn take_reusing(dirs: &[PathBuf], listings: &mut Listings) -> Self {
        let read = Mutex::new(FxHashMap::default());
        let pinned = Self {
            dirs: dirs
                .par_iter()
                .map(|path| {
                    let walk = Walk {
                        visited: Mutex::new(FxHashSet::default()),
                        last: &listings.0,
                        read: &read,
                    };
                    Dir::walk(path, &walk)
                })
                .collect(),
            reads: crate::pubspec_paths::Observed::default(),
        };
        listings.0 = read.into_inner();
        pinned
    }

    /// This set with what pubspec validation's `reads` show now.
    pub(crate) fn reading(mut self, reads: &crate::pubspec_paths::Reads) -> Self {
        self.reads = reads.observe();
        self
    }

    /// Every recorded file with its stat, in path order.
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&Path, &Stat)> {
        self.dirs
            .iter()
            .flat_map(|dir| &dir.entries)
            .map(|(path, stat)| (path.as_path(), stat))
    }

    pub(crate) fn len(&self) -> usize {
        self.dirs.iter().map(|dir| dir.entries.len()).sum()
    }

    /// The stamps an answered-turn record pins, as
    /// [`Snapshot::stamps`] spells them.
    pub(crate) fn stamps(&self) -> Vec<(PathBuf, u64, u64, u64, u64, u64, u64)> {
        let mut stamps: Vec<_> = self
            .entries()
            .map(|(path, stat)| {
                let (size, mtime, dev, ino, access, gid) = stat.stamp();
                (path.to_path_buf(), size, mtime, dev, ino, access, gid)
            })
            .collect();
        for (path, seen) in &self.reads.seen {
            let [kind, dev, ino, mtime] = seen.legs();
            stamps.push((path.clone(), kind, mtime, dev, ino, 0, 0));
        }
        if let Some(pubspec) = &self.reads.unparsed {
            stamps.push((pubspec.clone(), u64::MAX, unique(), 0, 0, 0, 0));
        }
        stamps
    }

    /// Folds every directory and every file's identity (size, mtime,
    /// ctime, device, inode) into `hasher`: two sets that fold alike saw
    /// no write in between.
    pub(crate) fn fold(&self, hasher: &mut blake3::Hasher) {
        for dir in &self.dirs {
            crate::add(hasher, dir.path.as_os_str().as_encoded_bytes());
            hasher.update(&(dir.entries.len() as u64).to_le_bytes());
            for (path, stat) in &dir.entries {
                crate::add(hasher, path.as_os_str().as_encoded_bytes());
                for leg in stat.identity() {
                    hasher.update(&leg.to_le_bytes());
                }
            }
        }
        self.fold_reads(hasher);
    }

    /// Folds what pubspec validation's reads showed into `hasher`; reads
    /// that are unknown fold a word no other fold does.
    pub(crate) fn fold_reads(&self, hasher: &mut blake3::Hasher) {
        hasher.update(&(self.reads.seen.len() as u64).to_le_bytes());
        for (path, seen) in &self.reads.seen {
            crate::add(hasher, path.as_os_str().as_encoded_bytes());
            for leg in seen.legs() {
                hasher.update(&leg.to_le_bytes());
            }
        }
        if self.reads.unparsed.is_some() {
            hasher.update(&unique().to_le_bytes());
        }
    }

    /// The pubspec whose validation's reads are unknown, if any.
    pub(crate) fn unparsed(&self) -> Option<&Path> {
        self.reads.unparsed.as_deref()
    }

    /// Whether `path` lies in a pinned directory.
    pub(crate) fn covers(&self, path: &Path) -> bool {
        let at = self.dirs.partition_point(|dir| dir.path.as_path() <= path);
        at > 0 && path.starts_with(&self.dirs[at - 1].path)
    }
}

/// A word no earlier call returned: what an unknown read pins.
fn unique() -> u64 {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
        });
    nanos
        ^ SEQ
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .rotate_left(48)
        ^ u64::from(std::process::id()).rotate_left(32)
}

impl Dir {
    fn walk(path: &Path, walk: &Walk<'_>) -> Self {
        let mut entries = Vec::new();
        walk.dir(path, &mut entries);
        entries.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Self {
            path: path.to_path_buf(),
            entries,
        }
    }
}

/// One pinned directory's walk: the canonical targets of the symlinked
/// directories it followed, the last take's listings, and this take's.
struct Walk<'a> {
    visited: Mutex<FxHashSet<PathBuf>>,
    last: &'a FxHashMap<PathBuf, Arc<Listing>>,
    read: &'a Mutex<FxHashMap<PathBuf, Arc<Listing>>>,
}

impl Walk<'_> {
    /// One directory, its subdirectories in parallel; a symlinked
    /// directory is followed once per canonical target.
    fn dir(&self, dir: &Path, out: &mut Vec<(PathBuf, Stat)>) {
        let Some(listing) = self.list(dir) else {
            return;
        };
        let mut dirs = Vec::new();
        for (path, kind) in &listing.entries {
            let metadata = match kind {
                Kind::Dir => {
                    dirs.push(path.clone());
                    continue;
                }
                Kind::File => std::fs::symlink_metadata(path),
                Kind::Symlink => std::fs::metadata(path),
            };
            let Ok(metadata) = metadata else {
                continue;
            };
            if metadata.is_dir() {
                if std::fs::canonicalize(path).is_ok_and(|real| self.visited.lock().insert(real)) {
                    dirs.push(path.clone());
                }
            } else if metadata.is_file() && recorded(path) {
                out.push((path.clone(), Stat::of(&metadata)));
            }
        }
        let nested: Vec<Vec<(PathBuf, Stat)>> = dirs
            .par_iter()
            .map(|dir| {
                let mut nested = Vec::new();
                self.dir(dir, &mut nested);
                nested
            })
            .collect();
        out.extend(nested.into_iter().flatten());
    }

    /// The entries of `dir` the walk acts on: the last take's listing
    /// while the directory's stamp holds, else a fresh read. A listing
    /// whose stamp is too recent to tell a later change apart is not kept.
    fn list(&self, dir: &Path) -> Option<Arc<Listing>> {
        let stamp = Stat::of(&std::fs::metadata(dir).ok()?).identity();
        if let Some(last) = self.last.get(dir).filter(|last| last.stamp == stamp) {
            self.read.lock().insert(dir.to_path_buf(), Arc::clone(last));
            return Some(Arc::clone(last));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_nanos()).unwrap_or(u64::MAX)
            });
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            let kind = if kind.is_dir() {
                Kind::Dir
            } else if kind.is_symlink() {
                Kind::Symlink
            } else if kind.is_file() && recorded(&path) {
                Kind::File
            } else {
                continue;
            };
            entries.push((path, kind));
        }
        let listing = Arc::new(Listing { stamp, entries });
        if settled(stamp, now) {
            self.read
                .lock()
                .insert(dir.to_path_buf(), Arc::clone(&listing));
        }
        Some(listing)
    }
}

#[cfg(test)]
mod tests;
