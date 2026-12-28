//! The per-library result cache: a daemon start that finds no live
//! server — or a client that finds no daemon — answers from the
//! diagnostics the official server pushed for each library under the
//! same key, and starts no server (no daemon) when every library of the
//! tree hits.
//!
//! * `signature` computes a Dart file's conservative API signature and
//!   directive URIs;
//! * `workspace` reads the walked tree and keys every library (see its
//!   docs for the key and why it is at least as strict as the analyzer's
//!   own reuse key);
//! * this module stores and replays the entries.
//!
//! An entry is written only from a settled server's error map, keyed by
//! a load taken before the analysis and held to a second load after it:
//! every file still carries the stat it was keyed under (the event
//! history since the probe's mark, a sync barrier of the live watcher,
//! or a fresh walk says so) and every key, the environment's included,
//! is the same — the bytes the server analyzed are the bytes the key
//! hashed. A daemon's cold arm writes the entries of its first analysis,
//! a live daemon those of every settle after its reply. A library entry
//! holds the rows of each of its units (main
//! server rows and plugin rows, as the error map holds them) and the
//! content hashes of the files its rows' locations point into; the
//! non-Dart files' rows form one more entry under
//! `Workspace::inputs_key`. Rows are stored with the base
//! directory's spelling replaced by a placeholder, so worktrees of one
//! repository share them. Any doubt — an unparsable file, a decode
//! failure, a foreign format — is a miss.

pub(crate) mod signature;
pub(crate) mod workspace;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::report::Row;
use crate::server::CachedFile;
use workspace::Workspace;

/// A 128-bit content or key hash.
pub(crate) type Hash = [u8; 16];

pub(crate) fn hash_of(bytes: &[u8]) -> Hash {
    let mut out = [0u8; 16];
    out.copy_from_slice(&blake3::hash(bytes).as_bytes()[..16]);
    out
}

/// Why a tree cannot be served from (or written to) the cache.
#[derive(Debug)]
pub(crate) struct Uncacheable(pub String);

impl Uncacheable {
    pub(crate) fn new(reason: impl Into<String>) -> Self {
        Self(reason.into())
    }
}

/// The cache directory, shared by every worktree and daemon.
#[must_use]
pub fn root() -> PathBuf {
    crate::cache_root().join("libraries")
}

/// The byte cap of the cache directory.
pub const CAP: u64 = 1 << 30;

/// How long a temp file must age before a sweep removes it.
const TMP_GRACE: Duration = Duration::from_secs(3600);

/// The spelling the base directory's `<base>/` takes in stored rows.
const PLACEHOLDER: &str = "\\u0000dartq-base\\u0000/";

/// One file's stored rows.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Unit {
    rel: String,
    /// `None` when the error map held no entry for the file.
    rows: Option<Vec<Row>>,
    #[serde(default)]
    served: bool,
}

/// One stored entry: a library's units, or the non-Dart files.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Entry {
    units: Vec<Unit>,
    /// The files the rows point into beside the units, with the content
    /// hash they had (hex).
    deps: Vec<(String, String)>,
}

/// The pack format.
const PACK_VERSION: u32 = 1;

/// How many persists an entry outlives without being referenced again:
/// a live daemon persists after every settle, so a branch switched away
/// from and back after a few dozen edits still hits.
const KEEP_GENERATIONS: u64 = 32;

/// The most entries a pack keeps, as a multiple of one persist's: the
/// least recently referenced go first past it, so the one read a probe
/// pays stays a few trees' worth.
const KEEP_TREES: usize = 4;

/// The entries of one served shape (roots and package override, relative
/// to the base — every worktree of a repository shares it), each with
/// the generation that last referenced it: one file, so a probe pays one
/// read however many libraries the tree holds.
#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Pack {
    v: u32,
    generation: u64,
    entries: rustc_hash::FxHashMap<String, Packed>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Packed {
    generation: u64,
    entry: Entry,
}

impl Pack {
    fn path(root: &Path, shape: &Hash) -> PathBuf {
        root.join("packs")
            .join(format!("{}.json", hex::encode(shape)))
    }

    /// The pack of `workspace`'s shape with its rows spelled under its
    /// base; `None` when there is none this binary can read.
    fn read(root: &Path, workspace: &Workspace) -> Option<Arc<Self>> {
        Self::read_shape(root, &workspace.base, &workspace.shape)
    }

    /// Whether a pack of the served shape `shape` is on disk: without one
    /// every lookup of that shape misses ([`probe_pack`]).
    pub(crate) fn exists(root: &Path, shape: &Hash) -> bool {
        Self::path(root, shape).exists()
    }

    /// The pack of the served shape `shape` ([`workspace::shape`]) with
    /// its rows spelled under `base`: what [`Pack::read`] reads for a
    /// load of that shape, read before the load. A pack this process read
    /// or wrote is kept ([`Kept`]) and answers again while its file
    /// carries the identity it was read from or written to.
    pub(crate) fn read_shape(root: &Path, base: &Path, shape: &Hash) -> Option<Arc<Self>> {
        let path = Self::path(root, shape);
        let identity = workspace::identity(&path)?;
        if let Some(kept) = KEPT.lock().get(&path, base, identity) {
            return Some(kept);
        }
        let text = std::fs::read_to_string(&path).ok()?;
        let spelled = json_text(&format!("{}/", base.display()));
        let pack: Self = serde_json::from_str(&text.replace(PLACEHOLDER, &spelled)).ok()?;
        if pack.v != PACK_VERSION {
            return None;
        }
        let pack = Arc::new(pack);
        // Kept only while the file still carries the identity it was read
        // under: a write between the stat and the read is never kept.
        if workspace::identity(&path) == Some(identity) {
            KEPT.lock()
                .insert((path, base.to_path_buf()), identity, Arc::clone(&pack));
        }
        Some(pack)
    }
}

/// The packs this process read or wrote last ([`Kept`]).
static KEPT: parking_lot::Mutex<Kept> = parking_lot::Mutex::new(Kept(Vec::new()));

/// How many packs [`KEPT`] holds: a daemon serves one shape at a time (a
/// pool's join or eviction moves it), so a few cover the shapes it moves
/// between. Each pack is bounded by [`KEEP_TREES`] trees' entries.
const KEPT_PACKS: usize = 4;

/// The packs this process read or wrote, by file and base, each with
/// the identity its file had then — every write renames a new file into
/// place, so a file that still carries the identity holds that pack —
/// the most recently used last, at most [`KEPT_PACKS`].
struct Kept(Vec<((PathBuf, PathBuf), [u64; 5], Arc<Pack>)>);

impl Kept {
    /// The pack kept for `path` under `base` while its file carries
    /// `identity`, now the most recently used.
    fn get(&mut self, path: &Path, base: &Path, identity: [u64; 5]) -> Option<Arc<Pack>> {
        let at = self
            .0
            .iter()
            .position(|((kept, at), id, _)| kept == path && at == base && *id == identity)?;
        let entry = self.0.remove(at);
        let pack = Arc::clone(&entry.2);
        self.0.push(entry);
        Some(pack)
    }

    /// Keeps `pack` for `key` under `identity`, dropping the least
    /// recently used past [`KEPT_PACKS`].
    fn insert(&mut self, key: (PathBuf, PathBuf), identity: [u64; 5], pack: Arc<Pack>) {
        self.remove(&key);
        if self.0.len() == KEPT_PACKS {
            self.0.remove(0);
        }
        self.0.push((key, identity, pack));
    }

    fn remove(&mut self, key: &(PathBuf, PathBuf)) {
        self.0.retain(|(kept, _, _)| kept != key);
    }
}

/// A workspace key under the plugin mode tag of the answer, spelled as a
/// pack key with its entry kind.
pub(crate) fn keyed(key: &Hash, mode: &[u8], kind: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    crate::add(&mut hasher, key);
    crate::add(&mut hasher, mode);
    format!("{kind}{}", hex::encode(&hasher.finalize().as_bytes()[..16]))
}

/// The JSON spelling of a string's content, quotes stripped.
fn json_text(text: &str) -> String {
    let quoted = serde_json::to_string(text).expect("a string serializes");
    quoted[1..quoted.len() - 1].to_owned()
}

/// What a probe found.
pub(crate) enum Probe {
    /// Every entry hit: the error map to render.
    Hit(Vec<CachedFile>),
    /// Some entry missed.
    Miss(String),
}

/// Looks every library of `workspace` up in the cache at `root`, plus
/// the non-Dart entry.
pub(crate) fn probe(root: &Path, workspace: &Workspace, mode: &[u8]) -> Probe {
    probe_pack(Pack::read(root, workspace), workspace, mode)
}

/// [`probe`] in `pack`, the pack of `workspace`'s shape as
/// [`Pack::read_shape`] read it.
pub(crate) fn probe_pack(pack: Option<Arc<Pack>>, workspace: &Workspace, mode: &[u8]) -> Probe {
    use rayon::prelude::*;

    let Some(pack) = pack else {
        return Probe::Miss("no pack".into());
    };
    // A library's units are its own files; the non-Dart entry's are the
    // non-Dart files, and only the rare row pointing into another file
    // needs every file by path.
    let inputs: rustc_hash::FxHashMap<&str, &workspace::File> = workspace
        .files
        .iter()
        .filter(|file| !file.dart)
        .map(|file| (file.rel.as_str(), file))
        .collect();
    let every = std::sync::OnceLock::new();
    let by_rel = |rel: &str| -> Option<&workspace::File> {
        every
            .get_or_init(|| {
                workspace
                    .files
                    .iter()
                    .map(|file| (file.rel.as_str(), file))
                    .collect::<rustc_hash::FxHashMap<&str, &workspace::File>>()
            })
            .get(rel)
            .copied()
    };
    // The non-Dart entry, then one per library, each looked up in turn up
    // to the first key the pack lacks; the entries found are checked all
    // at once, and the first miss in that order is the one a check one
    // entry after another meets.
    let keys: Vec<String> = std::iter::once(keyed(&workspace.inputs_key(), mode, "i"))
        .chain(
            workspace
                .libraries()
                .par_iter()
                .map(|library| keyed(&library.key, mode, "l"))
                .collect::<Vec<_>>(),
        )
        .collect();
    let mut entries = Vec::with_capacity(keys.len());
    let mut lacked = None;
    for key in &keys {
        match pack.entries.get(key) {
            Some(packed) => entries.push(&packed.entry),
            None => {
                lacked = Some(format!("no entry {key}"));
                break;
            }
        }
    }
    let check = |at: usize, entry: &Entry| -> Result<Vec<CachedFile>, String> {
        for (rel, hash) in &entry.deps {
            let mut hex = [0u8; 32];
            let moved = by_rel(rel).is_none_or(|file| {
                hex::encode_to_slice(file.hash, &mut hex).is_err() || hex != hash.as_bytes()
            });
            if moved {
                return Err(format!("a row points into a changed file ({rel})"));
            }
        }
        // `at` 0 is the non-Dart entry; library `at - 1` follows.
        let library = at.checked_sub(1).map(|at| &workspace.libraries()[at]);
        if let Some(library) = library {
            let expected = library
                .units
                .iter()
                .map(|&unit| &workspace.files[unit as usize].rel);
            if entry.units.len() != library.units.len()
                || !entry.units.iter().map(|unit| &unit.rel).eq(expected)
            {
                return Err("an entry for other units".into());
            }
        }
        let mut files = Vec::with_capacity(entry.units.len());
        for (index, unit) in entry.units.iter().enumerate() {
            let Some(rows) = &unit.rows else { continue };
            let file = match library {
                Some(library) => &workspace.files[library.units[index] as usize],
                None => inputs
                    .get(unit.rel.as_str())
                    .ok_or_else(|| format!("an entry names {} the tree lacks", unit.rel))?,
            };
            files.push(CachedFile {
                path: file.path.display().to_string().into(),
                rows: rows.clone(),
                served: unit.served,
            });
        }
        Ok(files)
    };
    let checked: Vec<Result<Vec<CachedFile>, String>> = entries
        .into_par_iter()
        .enumerate()
        .map(|(at, entry)| check(at, entry))
        .collect();
    let mut files = Vec::new();
    for checked in checked {
        match checked {
            Ok(found) => files.extend(found),
            Err(miss) => return Probe::Miss(miss),
        }
    }
    match lacked {
        Some(miss) => Probe::Miss(miss),
        None => Probe::Hit(files),
    }
}

/// Writes the entries of `workspace` from a settled server's error map
/// `files` into its pack; returns how many entries were new. Nothing is
/// written when the map holds a file the load did not read, or a row
/// points outside the tree and the pinned locations.
pub(crate) fn persist(
    root: &Path,
    workspace: &Workspace,
    mode: &[u8],
    files: Vec<CachedFile>,
) -> Result<usize, Uncacheable> {
    let mut map: rustc_hash::FxHashMap<&str, (Vec<Row>, bool)> = files
        .iter()
        .map(|file| (&*file.path, (file.rows.clone(), file.served)))
        .collect();
    let base = format!("{}/", workspace.base.display());
    let unit_of = |at: usize, map: &mut rustc_hash::FxHashMap<&str, (Vec<Row>, bool)>| {
        let file = &workspace.files[at];
        let taken = map.remove(file.path.to_string_lossy().as_ref());
        Unit {
            rel: file.rel.clone(),
            served: taken.as_ref().is_some_and(|(_, served)| *served),
            rows: taken.map(|(rows, _)| rows),
        }
    };
    let mut entries: Vec<(String, Entry)> = Vec::new();
    for library in workspace.libraries() {
        let units = library
            .units
            .iter()
            .map(|&at| unit_of(at as usize, &mut map))
            .collect();
        entries.push((
            keyed(&library.key, mode, "l"),
            Entry {
                units,
                deps: Vec::new(),
            },
        ));
    }
    let reported: Vec<usize> = (0..workspace.files.len())
        .filter(|&at| !workspace.files[at].dart)
        .filter(|&at| map.contains_key(workspace.files[at].path.to_string_lossy().as_ref()))
        .collect();
    let inputs: Vec<Unit> = reported
        .into_iter()
        .map(|at| unit_of(at, &mut map))
        .collect();
    if let Some(stray) = map.keys().next() {
        return Err(Uncacheable::new(format!("the server reported {stray}")));
    }
    entries.push((
        keyed(&workspace.inputs_key(), mode, "i"),
        Entry {
            units: inputs,
            deps: Vec::new(),
        },
    ));
    for (_, entry) in &mut entries {
        let own: Vec<String> = entry
            .units
            .iter()
            .map(|unit| format!("{base}{}", unit.rel))
            .collect();
        let mut deps = std::collections::BTreeMap::new();
        for unit in &entry.units {
            for row in unit.rows.iter().flatten() {
                let pointed = std::iter::once(&*row.location.file).chain(
                    row.context_messages
                        .iter()
                        .map(|context| &*context.location.file),
                );
                for path in pointed {
                    if own.iter().any(|own| own == path) {
                        continue;
                    }
                    match workspace.file(Path::new(path)) {
                        Some(file) => {
                            deps.insert(file.rel.clone(), hex::encode(file.hash));
                        }
                        None if workspace.pinned(Path::new(path)) => {}
                        None => {
                            return Err(Uncacheable::new(format!("a row points at {path}")));
                        }
                    }
                }
            }
        }
        entry.deps = deps.into_iter().collect();
    }
    // Concurrent persists (two daemons, worktrees of one repository)
    // merge into the pack one at a time.
    let _lock = lock(&root.join("packs")).map_err(|_| Uncacheable::new("the pack lock"))?;
    let read = Pack::read(root, workspace);
    // Nothing to write: every entry is the pack's already, each
    // referenced within the newer half of the generations a pack keeps —
    // so none ages out before a later write refreshes it.
    if let Some(pack) = &read
        && entries.iter().all(|(key, entry)| {
            pack.entries.get(key).is_some_and(|packed| {
                packed.entry == *entry && packed.generation + KEEP_GENERATIONS / 2 > pack.generation
            })
        })
    {
        return Ok(0);
    }
    let mut pack = read.map_or_else(Pack::default, Arc::unwrap_or_clone);
    pack.v = PACK_VERSION;
    pack.generation += 1;
    let generation = pack.generation;
    let mut written = 0;
    for (key, entry) in entries {
        if pack
            .entries
            .insert(key, Packed { generation, entry })
            .is_none()
        {
            written += 1;
        }
    }
    let mut kept: Vec<u64> = pack
        .entries
        .values()
        .map(|packed| packed.generation)
        .filter(|&at| at + KEEP_GENERATIONS > generation)
        .collect();
    let cap = KEEP_TREES * (workspace.libraries().len() + 1);
    let oldest = if kept.len() > cap {
        let (_, &mut nth, _) = kept.select_nth_unstable_by(cap, |a, b| b.cmp(a));
        nth + 1
    } else {
        generation.saturating_sub(KEEP_GENERATIONS - 1)
    };
    pack.entries.retain(|_, packed| packed.generation >= oldest);
    keep_writing(root, workspace, pack)?;
    Ok(written)
}

/// Writes `pack` as the pack of `workspace`'s shape, and keeps it for
/// [`Pack::read_shape`] under the identity of the file written.
fn keep_writing(root: &Path, workspace: &Workspace, pack: Pack) -> Result<(), Uncacheable> {
    let mut value = serde_json::to_value(&pack).expect("a pack serializes");
    unbase(&mut value, &workspace.base.display().to_string())?;
    let text = serde_json::to_string(&value).expect("a pack serializes");
    let path = Pack::path(root, &workspace.shape);
    let key = (path.clone(), workspace.base.clone());
    // Dropped first: a failed write must not leave the old pack answering
    // for a file that may have moved.
    KEPT.lock().remove(&key);
    write(&path, text.as_bytes()).map_err(|_| Uncacheable::new("the pack write"))?;
    if let Some(identity) = workspace::identity(&path) {
        KEPT.lock().insert(key, identity, Arc::new(pack));
    }
    Ok(())
}

/// Drops the entries `workspace` is looked up by under `mode` from its
/// pack: entries an answer was found to contradict the server with must
/// not answer again. Returns how many there were.
pub(crate) fn forget(
    root: &Path,
    workspace: &Workspace,
    mode: &[u8],
) -> Result<usize, Uncacheable> {
    let _lock = lock(&root.join("packs")).map_err(|_| Uncacheable::new("the pack lock"))?;
    let Some(pack) = Pack::read(root, workspace) else {
        return Ok(0);
    };
    let mut pack = Arc::unwrap_or_clone(pack);
    let dropped = std::iter::once(keyed(&workspace.inputs_key(), mode, "i"))
        .chain(
            workspace
                .libraries()
                .iter()
                .map(|library| keyed(&library.key, mode, "l")),
        )
        .filter(|key| pack.entries.remove(key).is_some())
        .count();
    if dropped > 0 {
        keep_writing(root, workspace, pack)?;
    }
    Ok(dropped)
}

/// The placeholder as a decoded string.
const PLACEHOLDER_TEXT: &str = "\u{0}dartq-base\u{0}/";

/// Respells every reference to the base directory in the strings of
/// `value` — `base/` where it starts a path — as the placeholder. Fails
/// when a string already holds the placeholder, or names the base
/// itself.
fn unbase(value: &mut serde_json::Value, base: &str) -> Result<(), Uncacheable> {
    match value {
        serde_json::Value::String(text) => {
            if text.contains(&PLACEHOLDER_TEXT[..PLACEHOLDER_TEXT.len() - 1]) {
                return Err(Uncacheable::new("a row spells the placeholder"));
            }
            if text.contains(base) {
                *text = rebased(text, base)
                    .ok_or_else(|| Uncacheable::new("a row spells the base directory"))?;
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                unbase(item, base)?;
            }
        }
        serde_json::Value::Object(map) => {
            for item in map.values_mut() {
                unbase(item, base)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// `text` with each `base/` that starts a path — not preceded by a
/// character that continues a path segment, as `/private` before
/// `/tmp/...` does — replaced by the placeholder; `None` when the base
/// itself is named there (followed by no `/` and no character of a
/// longer name).
fn rebased(text: &str, base: &str) -> Option<String> {
    let segment = |c: char| c.is_alphanumeric() || "._-~+@%".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(base) {
        let before = rest[..at].chars().next_back().or(out.chars().next_back());
        let mut after = rest[at + base.len()..].chars();
        if before.is_none_or(|c| !segment(c)) {
            match (after.next(), after.next()) {
                (Some('/'), _) => {
                    out.push_str(&rest[..at]);
                    out.push_str(PLACEHOLDER_TEXT);
                    rest = &rest[at + base.len() + 1..];
                    continue;
                }
                // Another name (`base.bak`), not a sentence's end.
                (Some('.'), Some(c)) if segment(c) => {}
                (Some(c), _) if c != '.' && segment(c) => {}
                _ => return None,
            }
        }
        let step = at + base.chars().next().map_or(1, char::len_utf8);
        out.push_str(&rest[..step]);
        rest = &rest[step..];
    }
    out.push_str(rest);
    Some(out)
}

/// An exclusive lock on the directory `dir`, held until the file drops.
fn lock(dir: &Path) -> std::io::Result<dartq_toolchain::flock::Flock> {
    std::fs::create_dir_all(dir)?;
    dartq_toolchain::flock::Flock::lock(std::fs::File::open(dir)?)
}

/// An atomic write: a unique sibling temp renamed over the destination.
pub(crate) fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    std::fs::create_dir_all(path.parent().expect("a shard directory"))?;
    let tmp = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let written = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// The cache's size: `(files, bytes)` — the packs, the facts tables and
/// the freshness archives.
#[must_use]
pub fn stats(root: &Path) -> (u64, u64) {
    let files = files(root);
    (
        files.len() as u64,
        files.iter().map(|(_, size, _)| size).sum(),
    )
}

/// Removes aged temp files, then the least recently written packs and
/// tables until the directory fits `cap`. Returns `(files removed,
/// bytes freed)`.
pub fn gc(root: &Path, cap: u64) -> (u64, u64) {
    let (mut removed, mut freed) = (0, 0);
    let mut live = Vec::new();
    for (path, size, mtime) in files(root) {
        let tmp = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.starts_with("tmp-"));
        if !tmp {
            live.push((mtime, size, path));
        } else if mtime.elapsed().is_ok_and(|age| age >= TMP_GRACE)
            && std::fs::remove_file(&path).is_ok()
        {
            removed += 1;
            freed += size;
        }
    }
    let mut total: u64 = live.iter().map(|(_, size, _)| size).sum();
    live.sort();
    for (_, size, path) in live {
        if total <= cap {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total -= size;
            removed += 1;
            freed += size;
        }
    }
    (removed, freed)
}

/// Every file of the cache's subdirectories: path, size, mtime.
fn files(root: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut out = Vec::new();
    for dir in ["packs", "facts", "trees"] {
        for file in std::fs::read_dir(root.join(dir))
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Ok(meta) = file.metadata()
                && meta.is_file()
            {
                out.push((
                    file.path(),
                    meta.len(),
                    meta.modified().unwrap_or(std::time::UNIX_EPOCH),
                ));
            }
        }
    }
    out
}

/// The repository root `roots` live in — the nearest ancestor of the
/// first root holding `.git` — else the first root's folder (the root
/// itself, or a file root's parent): the base the keys' paths are
/// relative to. A base is a folder: a file as the base would make every
/// row in that file name the base itself, which no key can spell
/// ([`unbase`]).
pub(crate) fn base(roots: &[PathBuf]) -> Option<PathBuf> {
    let first = roots.first()?;
    let repository = first.ancestors().find(|dir| dir.join(".git").exists());
    let folder = || {
        if first.is_file() {
            first.parent().unwrap_or(first)
        } else {
            first
        }
    };
    Some(repository.unwrap_or_else(folder).to_path_buf())
}

/// The env switch of the cache.
const ENV: &str = "DARTQ_LIBRARY_CACHE";

/// Resolves the switch, once per daemon start: the env (`0` off, `1`
/// on) over the governing dartq.yaml's
/// `analyzer.official.library_cache` (project over global), default on.
pub(crate) fn enabled(roots: &[PathBuf]) -> bool {
    let env = std::env::var(ENV).ok();
    let (global, project) = crate::official_yaml::tier_texts(roots);
    enabled_with(env.as_deref(), global.as_deref(), project.as_deref())
}

fn enabled_with(env: Option<&str>, global: Option<&str>, project: Option<&str>) -> bool {
    match env.map(str::trim) {
        Some("0") => return false,
        Some("1") => return true,
        _ => {}
    }
    crate::official_yaml::official_bool(global, project, crate::official_yaml::LIBRARY_CACHE)
        .unwrap_or(true)
}

#[cfg(test)]
mod tests;
