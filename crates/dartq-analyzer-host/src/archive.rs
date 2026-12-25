//! The freshness archive: a daemon-less start's walk without the walk.
//!
//! A [`Snapshot`] is the tree as of the moment its stats were taken. On
//! macOS the file-system event database keeps a history of every change
//! per volume, addressed by monotonically growing event ids, so a
//! snapshot saved together with an event id `E` read *before* it was
//! taken can be brought up to date later by replaying the history since
//! `E` and re-stat'ing only the paths it names: a file no event named
//! since `E` still carries the stat the snapshot holds.
//!
//! The history is only trusted when it provably reaches back to `E`:
//!
//! * **The mark.** Right after reading `E`, a uniquely named canary file
//!   is created and removed in every streamed dir (the sync-cookie dir
//!   under `.dart_tool/dartq/`). A replay must see each stream's canary.
//!   The database is truncated oldest-first, so a seen canary proves
//!   every later event is still there; events between `E` and the canary
//!   predate the snapshot's stats and are already in it. A volume that
//!   logs nothing, a purged database, a stream that misses a dir — each
//!   loses a canary.
//! * **Identity.** The archive pins the dartq binary, the served roots,
//!   the walked set, and per streamed dir its canonical path, device,
//!   inode and the device's event-database UUID (ids of two databases
//!   are not comparable); a local file system is required.
//! * **The flags.** Any `MustScanSubDirs`, `UserDropped`, `KernelDropped`,
//!   `EventIdsWrapped`, `RootChanged`, `Mount` or `Unmount` event, and a
//!   replay that does not finish within [`REPLAY_TIMEOUT`], fall back.
//! * **Reach.** The streams are the live watcher's: the walked dirs and
//!   the targets of the symlinked dirs the walk followed. A tree with an
//!   entry on another device than its streamed dir (a mount point) is
//!   never archived; files with several links (they can change through a
//!   name outside the tree) are re-stat'ed on every restore, as are the
//!   out-of-tree config files no stream covers, and the files the walk
//!   reached through a symbolic link to a file and the links that dangled
//!   (`crate::snapshot::links_moved`) are re-probed: one that moved walks.
//!
//! The replayed paths feed [`Snapshot::take_into`] — the journal merge
//! the live watcher uses, which re-stats files, re-walks named dirs, and
//! falls back to a full take for anything it cannot merge — so the
//! restored snapshot is the one a full walk would take, up to changes
//! no event reports. Every fallback is the full walk, which marks its own
//! result for the next start. Elsewhere than macOS the restore is the
//! walk.

use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::snapshot::{Snapshot, WalkPlan};

/// The archive format; any other is a miss.
const FORMAT: u32 = 2;

/// How long a replay may take before the restore walks instead.
#[cfg(target_os = "macos")]
const REPLAY_TIMEOUT: Duration = Duration::from_secs(2);

/// One streamed dir: its canonical path, the plan's spelling of it, and
/// the identity the history is bound to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stream {
    dir: PathBuf,
    spelling: PathBuf,
    /// A walked root (a symlinked dir's target is not one): only a root's
    /// canary dir may create `.dart_tool`, as the live watcher's cookies.
    root: bool,
    dev: u64,
    ino: u64,
    uuid: [u8; 16],
}

/// A point in the event history every later change of the streamed dirs
/// can be replayed from: the id read before the canary, the canary's
/// name, and the streams it was written to.
#[derive(Clone, Debug)]
pub(crate) struct Mark {
    since: u64,
    canary: String,
    streams: Vec<Stream>,
}

/// An archive as it is written: the tree's shape, the mark and the
/// snapshot, borrowed.
#[derive(Serialize)]
struct Archive<'a> {
    format: u32,
    binary: String,
    roots: &'a [PathBuf],
    packages: Option<&'a Path>,
    sdk_home: &'a Path,
    plan: &'a WalkPlan,
    since: u64,
    canary: &'a str,
    streams: &'a [Stream],
    snapshot: &'a Snapshot,
}

/// [`Archive`] up to its snapshot, as it is read: what a replay starts
/// from, decoded ahead of the snapshot (its fields lead the archive's
/// bytes).
#[cfg(target_os = "macos")]
#[derive(Deserialize)]
struct Head {
    format: u32,
    binary: String,
    roots: Vec<PathBuf>,
    packages: Option<PathBuf>,
    sdk_home: PathBuf,
    plan: WalkPlan,
    since: u64,
    canary: String,
    streams: Vec<Stream>,
}

/// How a restore got its snapshot.
pub(crate) enum How {
    /// The archive plus the paths its history named.
    Replayed { paths: Vec<PathBuf> },
    /// The full walk, and why.
    Walked(String),
}

/// A restored tree: the snapshot a full take would produce, its plan,
/// and the mark it holds from — `None` when the tree cannot be
/// archived.
pub(crate) struct Restored {
    pub(crate) snapshot: Snapshot,
    pub(crate) plan: WalkPlan,
    pub(crate) mark: Option<Mark>,
    pub(crate) how: How,
}

/// Where the archive of the tree `roots` (under `packages`) is kept: in
/// the library cache's directory, so a pooled spec and a worktree's own
/// one share it, and the cache's byte cap bounds it.
pub(crate) fn path(roots: &[PathBuf], packages: Option<&Path>) -> PathBuf {
    let mut hasher = blake3::Hasher::new();
    for root in roots {
        crate::add(&mut hasher, root.as_os_str().as_encoded_bytes());
    }
    crate::add(
        &mut hasher,
        packages.map_or(&b"-"[..], |packages| {
            packages.as_os_str().as_encoded_bytes()
        }),
    );
    crate::libcache::root().join("trees").join(format!(
        "{}.bin",
        hex::encode(&hasher.finalize().as_bytes()[..16])
    ))
}

/// The switch of the history replay: `DARTQ_TREE_HISTORY=0` walks.
const ENV: &str = "DARTQ_TREE_HISTORY";

/// The snapshot of `roots` as a full take would find it: through the
/// archive at `path` when `history` is on and the archive's history
/// holds, else the walk.
pub(crate) fn restore(
    path: &Path,
    roots: &[PathBuf],
    packages: Option<&Path>,
    sdk_home: &Path,
    history: bool,
) -> Restored {
    if !history || std::env::var(ENV).is_ok_and(|value| value.trim() == "0") {
        let (snapshot, plan) = Snapshot::take_with_plan(roots, packages, sdk_home);
        return Restored {
            snapshot,
            plan,
            mark: None,
            how: How::Walked("the event history is off".into()),
        };
    }
    #[cfg(target_os = "macos")]
    let why = match replayed(path, roots, packages, sdk_home) {
        Ok(restored) => return restored,
        Err(why) => why,
    };
    #[cfg(not(target_os = "macos"))]
    let why = {
        let _ = path;
        "no event history on this platform".to_owned()
    };
    walked_fallback(roots, packages, sdk_home, why)
}

/// The fallback: a mark first, then the walk it holds from. A walk that
/// discovers streams the mark did not cover (a symlinked dir's target)
/// walks once more behind a mark that does.
fn walked_fallback(
    roots: &[PathBuf],
    packages: Option<&Path>,
    sdk_home: &Path,
    why: impl Into<String>,
) -> Restored {
    let mut mark = mark(&Snapshot::preplan(roots, packages, sdk_home));
    let (mut snapshot, mut plan) = Snapshot::take_with_plan(roots, packages, sdk_home);
    if mark.is_some() && streams(&plan) != mark.as_ref().map(|mark| mark.streams.clone()) {
        mark = self::mark(&plan);
        (snapshot, plan) = Snapshot::take_with_plan(roots, packages, sdk_home);
    }
    let mark = mark.filter(|mark| archivable(&snapshot, &plan, mark));
    Restored {
        snapshot,
        plan,
        mark,
        how: How::Walked(why.into()),
    }
}

#[cfg(target_os = "macos")]
fn replayed(
    path: &Path,
    roots: &[PathBuf],
    packages: Option<&Path>,
    sdk_home: &Path,
) -> Result<Restored, String> {
    use crate::watch::fsevents;

    let bytes = std::fs::read(path).map_err(|_| "no archive".to_owned())?;
    let config = bincode_next::config::standard();
    let (archive, read): (Head, usize) = bincode_next::serde::decode_from_slice(&bytes, config)
        .map_err(|_| "an unreadable archive".to_owned())?;
    if archive.format != FORMAT || archive.binary != crate::binary_identity() {
        return Err("an archive of another dartq".into());
    }
    if archive.roots != roots
        || archive.packages.as_deref() != packages
        || archive.sdk_home != sdk_home
    {
        return Err("an archive of another shape".into());
    }
    let mut plan = archive.plan;
    let current = streams(&plan).ok_or("the tree has no event history")?;
    if current != archive.streams {
        return Err("a streamed dir changed identity".into());
    }
    if archive.since > fsevents::current_event_id() {
        return Err("the archive is ahead of the event history".into());
    }
    // The snapshot is decoded, and every recorded file a move could hide
    // from the history re-stat'ed, while the replay waits for its
    // canaries.
    let (replayed, decoded) = replay_from(archive.since, &archive.canary, current, || {
        let (snapshot, _): (Snapshot, usize) =
            bincode_next::serde::decode_from_slice(&bytes[read..], config).ok()?;
        let unseen = crate::snapshot::unseen_moves(&snapshot);
        Some((snapshot, unseen))
    });
    let (mut snapshot, unseen) = decoded.ok_or("an unreadable archive")?;
    let (next, paths) = replayed?;
    let mut dirty: Vec<PathBuf> = paths
        .iter()
        .filter(|path| !is_canary(path))
        .map(|path| spelled(&next.streams, path))
        .collect();
    let named = dirty.clone();
    dirty.extend(unseen);
    dirty.sort_unstable();
    dirty.dedup();
    let unwatched = crate::watch::unwatched_of(&plan);
    let (diff, _) = snapshot.take_into(&mut plan, &dirty, &unwatched, true);
    // What a link reaches can change with no event the history holds.
    if crate::snapshot::links_moved(&plan, &snapshot) {
        return Ok(walked_fallback(
            roots,
            packages,
            sdk_home,
            "a symbolic link moved",
        ));
    }
    // A package config that moved can name roots the merge does not walk.
    let mut walked = plan.walked.clone();
    walked.sort();
    walked.dedup();
    if diff.inputs && snapshot.discovered(roots, packages, sdk_home, &plan.links) != walked {
        return Ok(walked_fallback(
            roots,
            packages,
            sdk_home,
            "the walked set moved",
        ));
    }
    if streams(&plan).as_ref() != Some(&next.streams) {
        // A link moved its target: the mark does not cover the new one.
        return Ok(walked_fallback(
            roots,
            packages,
            sdk_home,
            "the streamed set moved",
        ));
    }
    let mark = Some(next).filter(|mark| archivable(&snapshot, &plan, mark));
    Ok(Restored {
        snapshot,
        plan,
        mark,
        how: How::Replayed { paths: named },
    })
}

/// Saves `snapshot` as of `mark`. A tree that cannot be archived (see
/// the module docs) or a failed write leaves no archive.
pub(crate) fn save(
    path: &Path,
    roots: &[PathBuf],
    packages: Option<&Path>,
    sdk_home: &Path,
    snapshot: &Snapshot,
    plan: &WalkPlan,
    mark: &Mark,
) {
    if !archivable(snapshot, plan, mark) {
        let _ = std::fs::remove_file(path);
        return;
    }
    let archive = Archive {
        format: FORMAT,
        binary: crate::binary_identity(),
        roots,
        packages,
        sdk_home,
        plan,
        since: mark.since,
        canary: &mark.canary,
        streams: &mark.streams,
        snapshot,
    };
    let Ok(bytes) = bincode_next::serde::encode_to_vec(&archive, bincode_next::config::standard())
    else {
        return;
    };
    let _ = crate::libcache::write(path, &bytes);
}

/// Whether `snapshot` under `plan` can be replayed from `mark`: no
/// symlinked dir, the streams the plan derives are the mark's, and every
/// entry under a streamed dir lives on that dir's device.
fn archivable(snapshot: &Snapshot, plan: &WalkPlan, mark: &Mark) -> bool {
    if streams(plan).as_ref() != Some(&mark.streams) {
        return false;
    }
    snapshot.entries().all(|(path, stat)| {
        mark.streams
            .iter()
            .all(|stream| stream.dev == stat.dev() || !path.starts_with(&stream.spelling))
    })
}

/// The mark a snapshot taken from now on holds from: the current event
/// id, then a canary in every streamed dir of `plan`. `None` when the
/// tree has no event history or a canary cannot be written.
pub(crate) fn mark(plan: &WalkPlan) -> Option<Mark> {
    mark_streams(streams(plan)?)
}

#[cfg(target_os = "macos")]
fn mark_streams(streams: Vec<Stream>) -> Option<Mark> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let since = crate::watch::fsevents::current_event_id();
    let canary = format!(
        "{CANARY}{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |at| at.as_nanos()),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    for stream in &streams {
        let file = crate::watch::cookie_dir(&stream.dir, stream.root).join(&canary);
        std::fs::write(&file, b"").ok()?;
        std::fs::remove_file(&file).ok()?;
    }
    Some(Mark {
        since,
        canary,
        streams,
    })
}

#[cfg(not(target_os = "macos"))]
fn mark_streams(_streams: Vec<Stream>) -> Option<Mark> {
    None
}

/// Replays the history of `streams` since the mark `since` and `canary`
/// a snapshot holds from, while `during` runs: the next mark, which the
/// replay writes ([`crate::watch::fsevents::replay`]) and saw too, and
/// the paths the history named.
#[cfg(target_os = "macos")]
fn replay_from<T: Send>(
    since: u64,
    canary: &str,
    streams: Vec<Stream>,
    during: impl FnOnce() -> T + Send,
) -> (Result<(Mark, Vec<PathBuf>), String>, T) {
    let dirs: Vec<PathBuf> = streams.iter().map(|stream| stream.dir.clone()).collect();
    let held = dirs
        .iter()
        .map(|dir| (dir.clone(), canary.to_owned()))
        .collect();
    let mark = || {
        let next = mark_streams(streams)?;
        let marks = next
            .streams
            .iter()
            .map(|stream| (stream.dir.clone(), next.canary.clone()))
            .collect();
        Some((next, marks))
    };
    std::thread::scope(|scope| {
        let during = scope.spawn(during);
        let replayed = crate::watch::fsevents::replay(&dirs, since, held, mark, REPLAY_TIMEOUT);
        (replayed, during.join().expect("the work beside the replay"))
    })
}

/// The mark of a sync barrier the live watcher just held: `since` read
/// before cookies named `cookie` were written to its streams.
pub(crate) fn mark_of(plan: &WalkPlan, since: u64, cookie: String) -> Option<Mark> {
    Some(Mark {
        since,
        canary: cookie,
        streams: streams(plan)?,
    })
}

/// Whether nothing that can move `plan`'s snapshot happened since
/// `mark`: the history replayed from it names no such path (see
/// [`crate::snapshot::moves`]), and the out-of-tree configs still carry
/// the stats `snapshot` holds. Returns the mark the snapshot now holds
/// from. Elsewhere than macOS: `None`.
pub(crate) fn quiet_since(mark: &Mark, plan: &WalkPlan, snapshot: &Snapshot) -> Option<Mark> {
    #[cfg(target_os = "macos")]
    {
        let streams = streams(plan).filter(|streams| *streams == mark.streams)?;
        // Any recorded file, through a hard link made before the walk or
        // since, can have moved with no event: every one is re-stat'ed
        // while the replay waits for its canaries.
        let (replayed, linked) = replay_from(mark.since, &mark.canary, streams, || {
            crate::snapshot::unseen_moves(snapshot).is_empty()
        });
        let (next, paths) = replayed.ok()?;
        let moved = paths
            .iter()
            .filter(|path| !is_canary(path))
            .any(|path| crate::snapshot::moves(plan, &spelled(&next.streams, path)));
        // Identities, ctime included: an edit undone keeps the stamp.
        let configs = crate::watch::unwatched_of(plan).iter().all(|config| {
            crate::snapshot::stat(config).map(|stat| stat.identity())
                == snapshot.stat_of(config).map(|stat| stat.identity())
        });
        (!moved && configs && linked).then_some(next)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (mark, plan, snapshot);
        None
    }
}

/// The canary prefix: the sync cookies' own, so the live watcher's
/// journal ignores a canary and its stale-cookie sweep removes a
/// leftover.
const CANARY: &str = ".dartq-fresh-r";

#[cfg(target_os = "macos")]
fn is_canary(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(".dartq-fresh-"))
}

/// An event path in the plan's spelling: the stream's canonical prefix
/// swapped for the walked root's.
#[cfg(target_os = "macos")]
fn spelled(streams: &[Stream], path: &Path) -> PathBuf {
    streams
        .iter()
        .filter(|stream| path.starts_with(&stream.dir))
        .max_by_key(|stream| stream.dir.as_os_str().len())
        .map_or_else(
            || path.to_path_buf(),
            |stream| {
                stream
                    .spelling
                    .join(path.strip_prefix(&stream.dir).expect("prefix checked"))
            },
        )
}

/// The dirs a history replay streams for `plan` — the live watcher's
/// set: its walked dirs and the targets of the symlinked dirs the walk
/// followed, canonical, each covered once, with their identities. `None`
/// when any lacks an event history: a non-local file system, no
/// database.
#[cfg(target_os = "macos")]
fn streams(plan: &WalkPlan) -> Option<Vec<Stream>> {
    use std::os::unix::fs::MetadataExt as _;

    let mut dirs: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    for root in plan.walked.iter().filter(|root| root.is_dir()) {
        dirs.push((std::fs::canonicalize(root).ok()?, root.clone(), true));
    }
    for (canonical, _) in &plan.links {
        if canonical.is_dir() {
            dirs.push((canonical.clone(), canonical.clone(), false));
        }
    }
    dirs.sort();
    let mut out: Vec<Stream> = Vec::new();
    for (dir, spelling, root) in dirs {
        if out.iter().any(|stream| dir.starts_with(&stream.dir)) {
            continue;
        }
        let meta = std::fs::metadata(&dir).ok()?;
        if !local(&dir) {
            return None;
        }
        out.push(Stream {
            uuid: crate::watch::fsevents::volume_uuid(meta.dev())?,
            dev: meta.dev(),
            ino: meta.ino(),
            dir,
            spelling,
            root,
        });
    }
    Some(out)
}

#[cfg(not(target_os = "macos"))]
fn streams(_plan: &WalkPlan) -> Option<Vec<Stream>> {
    None
}

/// Whether `dir` lies on a local file system — the event database
/// records only local changes.
#[cfg(target_os = "macos")]
pub(crate) fn local(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;

    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: a NUL-terminated path and a buffer of the right type.
    if unsafe { libc::statfs(path.as_ptr(), fs.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: `statfs` succeeded, so the buffer is initialized.
    let flags = unsafe { fs.assume_init() }.f_flags;
    flags & u32::try_from(libc::MNT_LOCAL).unwrap_or(0) != 0
}

/// Elsewhere than macOS no file system is known to be local.
#[cfg(not(target_os = "macos"))]
pub(crate) fn local(_dir: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests;
