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
#[derive(Clone, Serialize, Deserialize)]
struct Unit {
    rel: String,
    /// `None` when the error map held no entry for the file.
    rows: Option<Vec<Row>>,
    #[serde(default)]
    served: bool,
}

/// One stored entry: a library's units, or the non-Dart files.
#[derive(Clone, Serialize, Deserialize)]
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
#[derive(Default, Serialize, Deserialize)]
struct Pack {
    v: u32,
    generation: u64,
    entries: rustc_hash::FxHashMap<String, Packed>,
}

#[derive(Serialize, Deserialize)]
struct Packed {
    generation: u64,
    entry: Entry,
}

impl Pack {
    fn path(root: &Path, workspace: &Workspace) -> PathBuf {
        root.join("packs")
            .join(format!("{}.json", hex::encode(workspace.shape)))
    }

    /// The pack of `workspace`'s shape with its rows spelled under its
    /// base; `None` when there is none this binary can read.
    fn read(root: &Path, workspace: &Workspace) -> Option<Self> {
        let text = std::fs::read_to_string(Self::path(root, workspace)).ok()?;
        let base = json_text(&format!("{}/", workspace.base.display()));
        let pack: Self = serde_json::from_str(&text.replace(PLACEHOLDER, &base)).ok()?;
        (pack.v == PACK_VERSION).then_some(pack)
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
    let Some(mut pack) = Pack::read(root, workspace) else {
        return Probe::Miss("no pack".into());
    };
    let by_rel: rustc_hash::FxHashMap<&str, &workspace::File> = workspace
        .files
        .iter()
        .map(|file| (file.rel.as_str(), file))
        .collect();
    let mut take = |key: String| -> Result<Entry, String> {
        let entry = pack
            .entries
            .remove(&key)
            .ok_or_else(|| format!("no entry {key}"))?
            .entry;
        for (rel, hash) in &entry.deps {
            if by_rel
                .get(rel.as_str())
                .map(|file| hex::encode(file.hash))
                .as_deref()
                != Some(hash.as_str())
            {
                return Err(format!("a row points into a changed file ({rel})"));
            }
        }
        Ok(entry)
    };
    let mut files = Vec::new();
    let mut add = |entry: Entry| -> Result<(), String> {
        for unit in entry.units {
            let Some(rows) = unit.rows else { continue };
            let file = by_rel
                .get(unit.rel.as_str())
                .ok_or_else(|| format!("an entry names {} the tree lacks", unit.rel))?;
            files.push(CachedFile {
                path: file.path.display().to_string().into(),
                rows,
                served: unit.served,
            });
        }
        Ok(())
    };
    let found = take(keyed(&workspace.inputs_key, mode, "i")).and_then(&mut add);
    if let Err(miss) = found {
        return Probe::Miss(miss);
    }
    for library in &workspace.libraries {
        let entry = match take(keyed(&library.key, mode, "l")) {
            Ok(entry) => entry,
            Err(miss) => return Probe::Miss(miss),
        };
        let expected = library.units.iter().map(|&unit| &workspace.files[unit].rel);
        if entry.units.len() != library.units.len()
            || !entry.units.iter().map(|unit| &unit.rel).eq(expected)
        {
            return Probe::Miss("an entry for other units".into());
        }
        if let Err(miss) = add(entry) {
            return Probe::Miss(miss);
        }
    }
    Probe::Hit(files)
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
    for library in &workspace.libraries {
        let units = library
            .units
            .iter()
            .map(|&at| unit_of(at, &mut map))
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
        keyed(&workspace.inputs_key, mode, "i"),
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
    let mut pack = Pack::read(root, workspace).unwrap_or_default();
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
    let cap = KEEP_TREES * (workspace.libraries.len() + 1);
    let oldest = if kept.len() > cap {
        let (_, &mut nth, _) = kept.select_nth_unstable_by(cap, |a, b| b.cmp(a));
        nth + 1
    } else {
        generation.saturating_sub(KEEP_GENERATIONS - 1)
    };
    pack.entries.retain(|_, packed| packed.generation >= oldest);
    let mut value = serde_json::to_value(&pack).expect("a pack serializes");
    unbase(&mut value, &workspace.base.display().to_string())?;
    let text = serde_json::to_string(&value).expect("a pack serializes");
    write(&Pack::path(root, workspace), text.as_bytes())
        .map_err(|_| Uncacheable::new("the pack write"))?;
    Ok(written)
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
fn lock(dir: &Path) -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd as _;
    std::fs::create_dir_all(dir)?;
    let file = std::fs::File::open(dir)?;
    // SAFETY: a valid descriptor, open for the call's duration.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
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
/// first root holding `.git` — else the first root itself: the base the
/// keys' paths are relative to.
pub(crate) fn base(roots: &[PathBuf]) -> Option<PathBuf> {
    let first = roots.first()?;
    Some(
        first
            .ancestors()
            .find(|dir| dir.join(".git").exists())
            .unwrap_or(first)
            .to_path_buf(),
    )
}

/// The env switch of the cache.
const ENV: &str = "DARTQ_LIBRARY_CACHE";

/// Resolves the switch, once per daemon start: the env (`0` off, `1`
/// on) over the governing dartq.yaml's
/// `analyzer.official.library_cache` (project over global), default on.
pub(crate) fn enabled(roots: &[PathBuf]) -> bool {
    let env = std::env::var(ENV).ok();
    let global = std::env::home_dir()
        .map(|home| home.join(".dartq").join("dartq.yaml"))
        .and_then(|path| std::fs::read_to_string(path).ok());
    let project = roots.first().and_then(|root| {
        root.ancestors()
            .map(|dir| dir.join("dartq.yaml"))
            .find(|candidate| candidate.is_file())
            .and_then(|path| std::fs::read_to_string(path).ok())
    });
    enabled_with(env.as_deref(), global.as_deref(), project.as_deref())
}

fn enabled_with(env: Option<&str>, global: Option<&str>, project: Option<&str>) -> bool {
    match env.map(str::trim) {
        Some("0") => return false,
        Some("1") => return true,
        _ => {}
    }
    let yaml = |text: Option<&str>| {
        let value: serde_yaml::Value = serde_yaml::from_str(text?).ok()?;
        value
            .get("analyzer")?
            .get("official")?
            .get("library_cache")?
            .as_bool()
    };
    yaml(project).or_else(|| yaml(global)).unwrap_or(true)
}

#[cfg(test)]
mod tests;
