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

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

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
/// ([`Pinned::take_reusing`]) re-stats them without reading it again —
/// in this process, or in a later one through [`Listings::load`].
#[derive(Debug, Default)]
pub(crate) struct Listings {
    /// The pinned directories the last take walked.
    dirs: Vec<PathBuf>,
    map: FxHashMap<PathBuf, Arc<Listing>>,
    /// Whether the last take walked other directories than the one
    /// before, or kept a listing it did not have, or dropped one: what
    /// [`Listings::save`] would write moved.
    moved: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Listing {
    stamp: [u64; 5],
    /// Entry names.
    entries: Vec<(OsString, Kind)>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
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

/// The listings file format; any other is a miss.
const FORMAT: u32 = 1;

/// The listings file: what one dartq binary listed.
#[derive(Deserialize)]
struct Saved {
    format: u32,
    binary: String,
    roots: Vec<OsString>,
    dirs: Vec<(OsString, Listing)>,
}

/// [`Saved`] as it is written, borrowed.
#[derive(Serialize)]
struct Saving<'a> {
    format: u32,
    binary: String,
    roots: Vec<&'a OsStr>,
    dirs: Vec<(&'a OsStr, &'a Listing)>,
}

impl Listings {
    /// The listings a take saved at `path` ([`Listings::save`]); none
    /// when there is no file, or one of another format or dartq binary
    /// (whose walk may keep other entries).
    pub(crate) fn load(path: &Path) -> Self {
        let saved = std::fs::read(path).ok().and_then(|bytes| {
            bincode_next::serde::decode_from_slice::<Saved, _>(
                &bytes,
                bincode_next::config::standard(),
            )
            .ok()
        });
        let Some((saved, _)) = saved else {
            return Self::default();
        };
        if saved.format != FORMAT || saved.binary != crate::binary_identity() {
            return Self::default();
        }
        Self {
            dirs: saved.roots.into_iter().map(PathBuf::from).collect(),
            map: saved
                .dirs
                .into_iter()
                .map(|(dir, listing)| (PathBuf::from(dir), Arc::new(listing)))
                .collect(),
            moved: false,
        }
    }

    /// The pinned directories the last take walked.
    pub(crate) fn dirs(&self) -> &[PathBuf] {
        &self.dirs
    }

    /// Writes these listings and the directories the last take walked to
    /// `path` for a later process, when the take moved them. Only
    /// listings of directories on a local file system are written: a
    /// remote one's stat can be served from a client cache while its
    /// entries change.
    pub(crate) fn save(&self, path: &Path) {
        if !self.moved {
            return;
        }
        let mut local: FxHashMap<u64, bool> = FxHashMap::default();
        let dirs: Vec<(&OsStr, &Listing)> = self
            .map
            .iter()
            .filter(|(dir, listing)| {
                *local
                    .entry(listing.stamp[3])
                    .or_insert_with(|| crate::archive::local(dir))
            })
            .map(|(dir, listing)| (dir.as_os_str(), listing.as_ref()))
            .collect();
        if dirs.is_empty() && self.dirs.is_empty() {
            let _ = std::fs::remove_file(path);
            return;
        }
        let saving = Saving {
            format: FORMAT,
            binary: crate::binary_identity(),
            roots: self.dirs.iter().map(|dir| dir.as_os_str()).collect(),
            dirs,
        };
        match bincode_next::serde::encode_to_vec(&saving, bincode_next::config::standard()) {
            Ok(bytes) => {
                let _ = crate::libcache::write(path, &bytes);
            }
            Err(_) => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Where the listings of the pinned inputs of the tree `roots` (under
/// `packages`) are kept: beside its freshness archive.
pub(crate) fn listings_path(roots: &[PathBuf], packages: Option<&Path>) -> PathBuf {
    crate::archive::path(roots, packages).with_extension("pinned")
}

/// A take of the directories the listings saved at a path last walked,
/// made before the tree that names the directories is known.
pub(crate) struct Early {
    listings: Listings,
    pinned: Pinned,
}

impl Early {
    /// Runs `during` (the restore of the tree) while the directories the
    /// listings saved at `path` walked are walked again.
    pub(crate) fn beside<T>(path: &Path, during: impl FnOnce() -> T) -> (T, Self) {
        std::thread::scope(|scope| {
            let early = scope.spawn(|| {
                let mut listings = Listings::load(path);
                let dirs = listings.dirs.clone();
                let pinned = Pinned::take_reusing(&dirs, &mut listings);
                Self { listings, pinned }
            });
            (during(), early.join().expect("the pinned walk"))
        })
    }

    /// The pinned inputs of `dirs` (as [`dirs`] lists them for the tree):
    /// the early take when it walked them, else a take of them now; the
    /// listings are saved at `path` for the next restore.
    pub(crate) fn finish(mut self, dirs: &[PathBuf], path: &Path) -> Pinned {
        let pinned = if self.listings.dirs == dirs {
            self.pinned
        } else {
            Pinned::take_reusing(dirs, &mut self.listings)
        };
        self.listings.save(path);
        pinned
    }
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
        let fresh = AtomicBool::new(false);
        let pinned = Self {
            dirs: dirs
                .par_iter()
                .map(|path| {
                    let walk = Walk {
                        visited: Mutex::new(FxHashSet::default()),
                        last: &listings.map,
                        read: &read,
                        fresh: &fresh,
                    };
                    Dir::walk(path, &walk)
                })
                .collect(),
            reads: crate::pubspec_paths::Observed::default(),
        };
        let read = read.into_inner();
        // Every kept listing not read again is one of the last take's.
        listings.moved =
            listings.dirs != dirs || fresh.into_inner() || read.len() != listings.map.len();
        listings.dirs = dirs.to_vec();
        listings.map = read;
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
    /// [`Snapshot::stamp_legs`] spells them.
    pub(crate) fn stamp_legs(&self) -> impl Iterator<Item = (&Path, [u64; 6])> {
        let files = self.entries().map(|(path, stat)| {
            let (size, mtime, dev, ino, access, gid) = stat.stamp();
            (path, [size, mtime, dev, ino, access, gid])
        });
        let seen = self.reads.seen.iter().map(|(path, seen)| {
            let [kind, dev, ino, mtime] = seen.legs();
            (path.as_path(), [kind, mtime, dev, ino, 0, 0])
        });
        let unparsed = self
            .reads
            .unparsed
            .iter()
            .map(|pubspec| (pubspec.as_path(), [u64::MAX, unique(), 0, 0, 0, 0]));
        files.chain(seen).chain(unparsed)
    }

    /// Folds every directory and every file's identity (size, mtime,
    /// ctime, device, inode) into `hasher`: two sets that fold alike saw
    /// no write in between.
    pub(crate) fn fold(&self, hasher: &mut blake3::Hasher) {
        // One update over every leg, hashed on every core.
        let mut legs = Vec::with_capacity(self.len() * 128);
        for dir in &self.dirs {
            crate::put(&mut legs, dir.path.as_os_str().as_encoded_bytes());
            legs.extend_from_slice(&(dir.entries.len() as u64).to_le_bytes());
            for (path, stat) in &dir.entries {
                crate::put(&mut legs, path.as_os_str().as_encoded_bytes());
                for leg in stat.identity() {
                    legs.extend_from_slice(&leg.to_le_bytes());
                }
            }
        }
        hasher.update_rayon(&legs);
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
/// directories it followed, the last take's listings, this take's, and
/// whether this take kept a listing it read.
struct Walk<'a> {
    visited: Mutex<FxHashSet<PathBuf>>,
    last: &'a FxHashMap<PathBuf, Arc<Listing>>,
    read: &'a Mutex<FxHashMap<PathBuf, Arc<Listing>>>,
    fresh: &'a AtomicBool,
}

impl Walk<'_> {
    /// One directory, its subdirectories in parallel; a symlinked
    /// directory is followed once per canonical target.
    fn dir(&self, dir: &Path, out: &mut Vec<(PathBuf, Stat)>) {
        let Some(listing) = self.list(dir) else {
            return;
        };
        let mut dirs = Vec::new();
        for (name, kind) in &listing.entries {
            let path = dir.join(name);
            let metadata = match kind {
                Kind::Dir => {
                    dirs.push(path);
                    continue;
                }
                Kind::File => std::fs::symlink_metadata(&path),
                Kind::Symlink => std::fs::metadata(&path),
            };
            let Ok(metadata) = metadata else {
                continue;
            };
            if metadata.is_dir() {
                if std::fs::canonicalize(&path).is_ok_and(|real| self.visited.lock().insert(real)) {
                    dirs.push(path);
                }
            } else if metadata.is_file() && recorded(&path) {
                out.push((path, Stat::of(&metadata)));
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
            let kind = if kind.is_dir() {
                Kind::Dir
            } else if kind.is_symlink() {
                Kind::Symlink
            } else if kind.is_file() && recorded(&entry.path()) {
                Kind::File
            } else {
                continue;
            };
            entries.push((entry.file_name(), kind));
        }
        let listing = Arc::new(Listing { stamp, entries });
        if settled(stamp, now) {
            self.fresh.store(true, Ordering::Relaxed);
            self.read
                .lock()
                .insert(dir.to_path_buf(), Arc::clone(&listing));
        }
        Some(listing)
    }
}

#[cfg(test)]
mod tests;
