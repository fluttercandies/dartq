//! The library cache's view of one served tree: every walked file read
//! once, the library graph over the Dart files, and one key per library.
//!
//! A library's key is
//!
//! * the environment key ([`Workspace::env`]): the format version, the
//!   SDK (root, version and the release files of the installation it
//!   lives in), the served roots and the package-config
//!   override, the content of every non-Dart analyzer input the walk
//!   records (every options file and pubspec, every package config,
//!   every `AndroidManifest.xml`), the options include chains outside
//!   the walk, what the pubspecs' path-like strings name on disk, and
//!   the content of every pinned input ([`crate::pinned`]: the files of
//!   the pub-cache and SDK packages the package configs name, and the
//!   SDK's own libraries);
//! * the library's path and the full content of each of its units;
//! * the plugin mode tag of the answer (folded in last, by the store:
//!   [`super::keyed`]), which pins a plugin host's build and the inputs
//!   its plugin code read;
//! * the signature of its library-graph cycle: the cycle members' API
//!   signatures ([`super::signature`]) and resolved directive targets,
//!   plus the signatures of the cycles they reach, transitively.
//!
//! That is the analyzer's resolved-unit key
//! (`AnalysisDriver._getResolvedUnitSignature`) with every leg widened:
//! it hashes one unit's content where this hashes all of them, the
//! cycle's API signatures where this hashes stricter ones, one context's
//! options and pubspec where this hashes all of them, and every pinned
//! file's content where the analyzer hashes the API signatures of the
//! ones a library reaches (an in-place edit of a pub-cache package moves
//! every key; such edits are rare, and parsing the pinned packages costs
//! more than they would save). An import target in the pub cache or the
//! SDK installation outside the pinned directories, or a pub-cache
//! package that depends on a walked package (a dependency override),
//! makes the tree uncacheable.
//!
//! Paths in keys are relative to the base directory (the repository
//! root), so two worktrees of one repository share entries.
//!
//! A load keeps what its keys were computed from ([`Memo`]: per walked
//! file the identity, the content hash, the API and directive legs, the
//! graph and its components), in memory and in the cache. The next load
//! of the same tree derives its keys from it ([`Workspace::derive`]):
//! only the Dart files whose identity moved are read and parsed, the
//! cycle signatures are signed again only up the components that reach
//! a moved own leg, and only the libraries whose units' content or cycle
//! moved are keyed again. What lies beyond the walk is read again in
//! full (the environment, the package configs, every missing target).
//! Anything a derivation does not take — a non-Dart file, a file added
//! or deleted, a part directive edited — is a full load. A derived memo
//! is the full load's, field for field; `DARTQ_LIBRARY_CACHE_VERIFY=1`
//! holds every derived load to a full one.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use super::signature::{Edge, Facts};
use super::{Hash, Uncacheable, hash_of};
use crate::pinned::Pinned;
use crate::snapshot::{Snapshot, lexical};

/// The cache format; part of every key.
pub(crate) const FORMAT: &[u8] = b"dartq-library-cache-4";

/// What a workspace load reads beyond the walk.
pub(crate) struct Inputs<'a> {
    pub base: &'a Path,
    pub roots: &'a [PathBuf],
    pub packages: Option<&'a Path>,
    pub sdk_root: &'a Path,
    pub sdk_version: &'a str,
    pub sdk_home: &'a Path,
    /// The pinned inputs as the walk beside the snapshot found them.
    pub pinned: &'a Pinned,
}

/// One walked file.
pub(crate) struct File {
    pub path: PathBuf,
    /// The path relative to the base, `/`-separated.
    pub rel: String,
    pub hash: Hash,
    pub dart: bool,
}

/// One library: its key and its units (the library file first, then its
/// parts), as indices into [`Workspace::files`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Library {
    pub key: Hash,
    pub units: Vec<u32>,
}

/// A loaded tree.
pub(crate) struct Workspace {
    pub base: PathBuf,
    /// The served shape — the roots and the package override relative to
    /// the base: the pack the entries live in.
    pub shape: Hash,
    pub files: Vec<File>,
    /// Every walked and pinned file's path and identity (ctime included),
    /// and the load's inputs: two loads with one proof read a tree no
    /// write touched in between.
    pub proof: Hash,
    /// The pinned inputs' identities alone.
    pub pinned: Hash,
    /// How many walked files a load derived from the last one
    /// ([`Workspace::derive`]) read: those whose identity moved. `None`
    /// for a full load.
    pub derived: Option<usize>,
    external: External,
    /// What the keys were computed from, and the keys.
    memo: Arc<Memo>,
}

/// One Dart file's legs beyond its content hash.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Legs {
    /// The API signature and the resolved directive targets.
    own: Hash,
    /// The path and the directive URIs: the inputs key's leg.
    uris: Hash,
    /// What part attribution reads of the file: whether it is a part,
    /// its name, and the walked files its part directives name.
    parts: Hash,
    /// The signature of its library-graph cycle.
    cycle: Hash,
}

/// The library graph over the walked files: each file's walked Dart
/// targets, sorted, as one adjacency array.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Graph {
    /// Where each file's targets start in `to`; one more for the end.
    at: Vec<u32>,
    to: Vec<u32>,
}

impl Graph {
    /// The graph of each file's targets, in file order.
    fn of<T: IntoIterator<Item = u32>>(lists: impl IntoIterator<Item = T>) -> Self {
        let mut graph = Self {
            at: vec![0],
            to: Vec::new(),
        };
        for list in lists {
            graph.to.extend(list);
            graph
                .at
                .push(u32::try_from(graph.to.len()).expect("under 4G edges"));
        }
        graph
    }

    fn edges(&self, file: usize) -> &[u32] {
        &self.to[self.at[file] as usize..self.at[file + 1] as usize]
    }

    fn len(&self) -> usize {
        self.at.len() - 1
    }
}

/// A load's inputs and results: what the keys were computed from — per
/// walked file (in snapshot order) the identity, the content hash and
/// the legs — and the keys. The next load of the same tree derives its
/// own from it ([`Workspace::derive`]); a full load computes the same
/// memo from scratch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Memo {
    /// [`head`]: this dartq, the load's inputs and the pinned identities.
    head: Hash,
    /// The served shape ([`shape`]).
    shape: Hash,
    /// Every walked path, in snapshot order.
    paths: Hash,
    /// The environment key every library key folds.
    env: Hash,
    /// The pinned inputs' content key.
    pinned: Hash,
    /// The key of the non-Dart files' entry: the environment plus every
    /// Dart file's directive URIs (the pubspec validators read which
    /// packages the sources import).
    inputs_key: Hash,
    /// Per walked file: its identity, content hash, and whether it is a
    /// Dart file.
    files: Vec<([u64; 5], Hash, bool)>,
    /// Per walked file, its legs (zero for a non-Dart file).
    legs: Vec<Legs>,
    graph: Graph,
    /// Per walked file, its graph component in emission order — a
    /// component's targets come before it — `u32::MAX` for a non-Dart
    /// file.
    components: Vec<u32>,
    /// The import targets the load found missing, each with the file
    /// that names it, sorted: beyond the walk, so the next load re-checks
    /// each.
    missing: Vec<(u32, PathBuf)>,
    libraries: Vec<Library>,
}

impl Memo {
    fn path(root: &Path, base: &Path, shape: &Hash) -> PathBuf {
        let name = hex::encode(super::hash_of(base.as_os_str().as_encoded_bytes()));
        root.join("facts")
            .join(format!("{name}-{}.memo", hex::encode(shape)))
    }

    /// Keeps the memo under the cache at `root`, for the next process's
    /// load of the tree to derive from.
    fn write(&self, root: &Path, base: &Path) {
        let mut bytes = table_header();
        if bincode_next::serde::encode_into_std_write(
            self,
            &mut bytes,
            bincode_next::config::standard(),
        )
        .is_ok()
        {
            let _ = super::write(&Self::path(root, base, &self.shape), &bytes);
        }
    }

    /// The fields `other` holds otherwise.
    fn differences(&self, other: &Self) -> Vec<&'static str> {
        let mut out = Vec::new();
        let mut differ = |what, differs| {
            if differs {
                out.push(what);
            }
        };
        differ("head", self.head != other.head);
        differ("paths", self.paths != other.paths);
        differ("environment", self.env != other.env);
        differ("pinned key", self.pinned != other.pinned);
        differ("inputs key", self.inputs_key != other.inputs_key);
        differ("files", self.files != other.files);
        differ("legs", self.legs != other.legs);
        differ("graph", self.graph != other.graph);
        differ("components", self.components != other.components);
        differ("missing targets", self.missing != other.missing);
        differ("libraries", self.libraries != other.libraries);
        out
    }

    /// The memo the cache at `root` keeps for the tree `inputs` serve,
    /// if this dartq can read it.
    pub(crate) fn read(root: &Path, inputs: &Inputs<'_>) -> Option<Self> {
        let path = Self::path(root, inputs.base, &shape_of(inputs, inputs.base));
        let bytes = std::fs::read(path).ok()?;
        let body = bytes.strip_prefix(table_header().as_slice())?;
        bincode_next::serde::decode_from_slice(body, bincode_next::config::standard())
            .ok()
            .map(|(memo, _)| memo)
    }
}

/// What the loads of one base keep between them: the facts table a full
/// load reads through (opened by the first) and the last load's memo,
/// which the next load derives from ([`Workspace::derive`]).
#[derive(Default)]
pub(crate) struct Kept {
    table: Option<Table>,
    memo: Option<Arc<Memo>>,
    /// How many walked files `memo` read beyond the memo the cache holds:
    /// `None` when the cache's memo is not one it derives from.
    drift: Option<usize>,
}

/// How many walked files a kept memo may have read beyond the cache's
/// before it is written: a later process derives from the cache's,
/// reading each of them again, where writing the memo (4 MB over 23k
/// libraries) would cost every answer more than that.
const MEMO_DRIFT: usize = 64;

/// The env switch that holds every derived load to a full one.
const VERIFY_ENV: &str = "DARTQ_LIBRARY_CACHE_VERIFY";

impl Kept {
    /// Loads the tree `snapshot` holds: derived from the last load's memo
    /// — kept here, else the one the cache at `root` holds — when it
    /// applies, else in full. Under `DARTQ_LIBRARY_CACHE_VERIFY=1` a
    /// derived load is also loaded in full: `bug` hears what differed,
    /// and a derived load that differed answers with the full one.
    pub(crate) fn load(
        &mut self,
        root: &Path,
        inputs: &Inputs<'_>,
        snapshot: &Snapshot,
        bug: &dyn Fn(&str),
    ) -> Result<Workspace, Uncacheable> {
        let memo = self.memo.take().or_else(|| {
            let read = Memo::read(root, inputs).map(Arc::new);
            self.drift = read.is_some().then_some(0);
            read
        });
        let derived = memo
            .as_deref()
            .and_then(|memo| Workspace::derive(memo, inputs, snapshot));
        let workspace = match derived {
            Some(derived) if std::env::var(VERIFY_ENV).is_ok_and(|on| on.trim() == "1") => {
                let table = self
                    .table
                    .get_or_insert_with(|| Table::open(root, inputs.base));
                match Workspace::load(inputs, snapshot, table) {
                    Ok(full) if full.memo == derived.memo => derived,
                    Ok(full) => {
                        bug(&format!(
                            "dartq analyze: BUG: a derived load differed from a full one ({})",
                            full.memo.differences(&derived.memo).join(", ")
                        ));
                        full
                    }
                    Err(why) => {
                        bug(&format!(
                            "dartq analyze: BUG: a derived load keyed a tree a full one does not ({})",
                            why.0
                        ));
                        return Err(why);
                    }
                }
            }
            Some(derived) => derived,
            None => {
                let table = self
                    .table
                    .get_or_insert_with(|| Table::open(root, inputs.base));
                Workspace::load(inputs, snapshot, table)?
            }
        };
        self.drift = workspace
            .derived
            .and_then(|read| self.drift.map(|drift| drift.saturating_add(read)));
        self.memo = Some(Arc::clone(&workspace.memo));
        Ok(workspace)
    }

    /// Reads the facts of the Dart files of `snapshot` the table does not
    /// know under the identity the snapshot recorded, ahead of a load of
    /// the same tree: that load reads only the files that moved since.
    /// A daemon's cold start learns its tree beside the analysis and loads
    /// it past the reply, where an edit made at once would have moved a
    /// file under the load's read and failed it. A tree the table mostly
    /// does not know (past [`LEARN_CAP`] files) is left to the load: read
    /// beside the analysis, its 26,000 files took 3.8 s of CPU and a
    /// 4 s analysis 2 s longer.
    pub(crate) fn learn(&mut self, root: &Path, inputs: &Inputs<'_>, snapshot: &Snapshot) {
        let table = self
            .table
            .get_or_insert_with(|| Table::open(root, inputs.base));
        if let Ok(configs) = Configs::read(snapshot, inputs.packages) {
            table.learn(snapshot, &configs);
        }
    }

    /// Whether the cache at `root` holds what a load of the tree at
    /// `base` reads its facts through: the table a full load saved, or
    /// the memo of the `shape` a derived load saved — which, deriving,
    /// never opens the table again.
    pub(crate) fn exists(root: &Path, base: &Path, shape: &Hash) -> bool {
        Table::path(root, base).is_file() || Memo::path(root, base, shape).is_file()
    }

    /// Persists the facts table when a load changed it, and the memo
    /// when the cache holds none it derives from, or one it read more
    /// than [`MEMO_DRIFT`] files beyond.
    pub(crate) fn save(&mut self, root: &Path, base: &Path) {
        if let Some(table) = self.table.as_mut() {
            table.save(root, base);
        }
        if let Some(memo) = self.memo.as_deref()
            && self.drift.is_none_or(|drift| drift > MEMO_DRIFT)
        {
            memo.write(root, base);
            self.drift = Some(0);
        }
    }
}

/// What a memo is valid for: this dartq, the load's inputs, the pinned
/// locations, and the pinned identities (`pinned`, [`pinned_digest`]).
fn head(inputs: &Inputs<'_>, pinned: &Hash) -> Hash {
    let mut hasher = blake3::Hasher::new();
    add(&mut hasher, FORMAT);
    add(&mut hasher, crate::binary_identity().as_bytes());
    for path in [inputs.base, inputs.sdk_root, inputs.sdk_home] {
        add(&mut hasher, path.as_os_str().as_encoded_bytes());
    }
    add(&mut hasher, inputs.sdk_version.as_bytes());
    for root in inputs.roots {
        add(&mut hasher, root.as_os_str().as_encoded_bytes());
    }
    add(
        &mut hasher,
        inputs.packages.map_or(&b"-"[..], |packages| {
            packages.as_os_str().as_encoded_bytes()
        }),
    );
    add(
        &mut hasher,
        crate::snapshot::pub_cache()
            .as_deref()
            .map_or(&b"-"[..], |cache| cache.as_os_str().as_encoded_bytes()),
    );
    add(&mut hasher, pinned);
    finish(&hasher)
}

/// The digest of every walked path, and the digest of every walked
/// file's identity.
fn walked(snapshot: &Snapshot) -> (Hash, Hash) {
    let mut paths = Vec::with_capacity(snapshot.len() * 96);
    let mut legs = Vec::with_capacity(snapshot.len() * 40);
    for (path, stat) in snapshot.entries() {
        crate::put(&mut paths, path.as_os_str().as_encoded_bytes());
        for leg in stat.identity() {
            legs.extend_from_slice(&leg.to_le_bytes());
        }
    }
    let digest = |bytes: &[u8]| {
        let mut hasher = blake3::Hasher::new();
        hasher.update_rayon(bytes);
        finish(&hasher)
    };
    (digest(&paths), digest(&legs))
}

/// The walked paths' digest, and the proof: the head, every walked path
/// and every walked file's identity.
fn proven(head: &Hash, (paths, identities): (Hash, Hash)) -> (Hash, Hash) {
    let mut proof = blake3::Hasher::new();
    add(&mut proof, head);
    add(&mut proof, &paths);
    add(&mut proof, &identities);
    (paths, finish(&proof))
}

/// The identity digest of a pinned set.
pub(crate) fn pinned_digest(pinned: &Pinned) -> Hash {
    let mut hasher = blake3::Hasher::new();
    pinned.fold(&mut hasher);
    finish(&hasher)
}

/// The served shape: the roots and the package override relative to the
/// base — the pack the entries live in.
fn shape_of(inputs: &Inputs<'_>, base: &Path) -> Hash {
    shape(base, inputs.roots, inputs.packages)
}

/// The served shape of `roots` under `packages` over `base`, before any
/// load: [`Workspace::shape`] of a load of them.
pub(crate) fn shape(base: &Path, roots: &[PathBuf], packages: Option<&Path>) -> Hash {
    let mut shape = blake3::Hasher::new();
    add(&mut shape, FORMAT);
    let mut roots: Vec<String> = roots.iter().map(|root| relative(base, root)).collect();
    roots.sort();
    for root in &roots {
        add(&mut shape, root.as_bytes());
    }
    add(
        &mut shape,
        packages
            .map(|packages| relative(base, packages))
            .unwrap_or_default()
            .as_bytes(),
    );
    finish(&shape)
}

/// What a load last learned of each file, by path: the identity it was
/// read under (size, mtime, ctime, dev, ino — a write moves the ctime,
/// which no tool can set back), the content hash, and the facts under a
/// language version. A file whose identity holds is not read again: its
/// stat is the proof its bytes are the hashed ones, the stamp the answer
/// records and the freshness walk trust too.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Table {
    entries: FxHashMap<PathBuf, Known>,
    /// The binary that wrote [`Self::verified`]: the verdicts are this
    /// binary's code's, unlike the facts ([`FACTS_VERSION`]).
    binary: String,
    /// The package-config sets [`Configs::check_overrides`] passed.
    #[serde(default)]
    verified: Vec<Hash>,
    /// Each pinned file's identity and content hash.
    #[serde(default)]
    pinned: FxHashMap<PathBuf, ([u64; 5], Hash)>,
    #[serde(skip)]
    pub dirty: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Known {
    identity: [u64; 5],
    hash: Hash,
    /// The language version the facts were computed under (`None`: the
    /// latest), and the facts.
    facts: Option<(Option<(u32, u32)>, Option<Facts>)>,
}

impl Table {
    /// Whether the table holds `path`'s facts.
    #[cfg(test)]
    pub(crate) fn knows(&self, path: &Path) -> bool {
        self.entries.contains_key(path)
    }

    /// [`Kept::learn`]'s read: each Dart file the table does not know
    /// under its identity in `snapshot`, kept when the read held — none
    /// when more than [`LEARN_CAP`] are unknown.
    fn learn(&mut self, snapshot: &Snapshot, configs: &Configs) {
        let identities = snapshot.identities();
        let unknown: Vec<(&Path, [u64; 5], Option<(u32, u32)>)> = snapshot
            .entries()
            .zip(&identities)
            .filter(|((path, _), _)| path.extension().is_some_and(|ext| ext == "dart"))
            .map(|((path, _), &before)| (path, before, configs.version(path)))
            .filter(|&(path, before, version)| {
                self.entries.get(path).is_none_or(|known| {
                    known.identity != before
                        || known.facts.as_ref().is_none_or(|(at, _)| *at != version)
                })
            })
            .collect();
        if unknown.len() > LEARN_CAP {
            return;
        }
        let learned: Vec<(PathBuf, Known)> = unknown
            .into_par_iter()
            .filter_map(|(path, before, version)| {
                let (hash, facts, _) = read_file(path, before, Some(version)).ok()?;
                let known = Known {
                    identity: before,
                    hash,
                    facts,
                };
                Some((path.to_path_buf(), known))
            })
            .collect();
        for (path, known) in learned {
            self.entries.insert(path, known);
            self.dirty = true;
        }
    }

    /// The table the cache at `root` keeps for `base`, empty when there
    /// is none or another dartq wrote it ([`table_header`]).
    pub(crate) fn open(root: &Path, base: &Path) -> Self {
        Self::open_under(root, base, &table_header())
    }

    fn open_under(root: &Path, base: &Path, header: &[u8]) -> Self {
        let mut table: Self = std::fs::read(Self::path(root, base))
            .ok()
            .and_then(|bytes| {
                let body = bytes.strip_prefix(header)?;
                bincode_next::serde::decode_from_slice(body, bincode_next::config::standard()).ok()
            })
            .map(|(table, _)| table)
            .unwrap_or_default();
        // Another binary's verdicts are not this one's: only they go.
        let binary = crate::binary_identity();
        if table.binary != binary {
            table.dirty |= !table.verified.is_empty();
            table.verified.clear();
            table.binary = binary;
        }
        table
    }

    /// Persists the table when a load changed it.
    pub(crate) fn save(&mut self, root: &Path, base: &Path) {
        self.save_under(root, base, &table_header());
    }

    fn save_under(&mut self, root: &Path, base: &Path, header: &[u8]) {
        if !self.dirty {
            return;
        }
        let mut bytes = header.to_vec();
        bincode_next::serde::encode_into_std_write(
            &*self,
            &mut bytes,
            bincode_next::config::standard(),
        )
        .expect("the table serializes");
        if super::write(&Self::path(root, base), &bytes).is_ok() {
            self.dirty = false;
        }
    }

    /// The table of `base` lives under its [`table_home`].
    fn path(root: &Path, base: &Path) -> PathBuf {
        let home = table_home(base);
        let name = hex::encode(super::hash_of(home.as_os_str().as_encoded_bytes()));
        root.join("facts").join(format!("{name}.bin"))
    }

    /// The content key of `pinned`: every file's path and content hash.
    /// A file is read only when the table does not know it under the
    /// identity the walk recorded; a read file must still carry that
    /// identity after the read. The hash of every read that held goes
    /// into the table, even when another file moved: the next key reads
    /// only what moved.
    fn pinned_key(&mut self, pinned: &Pinned) -> Result<Hash, Uncacheable> {
        if let Some(pubspec) = pinned.unparsed() {
            return Err(Uncacheable::new(format!(
                "{} does not parse: what its validation reads is unknown",
                pubspec.display()
            )));
        }
        let entries: Vec<(&Path, [u64; 5])> = pinned
            .entries()
            .map(|(path, stat)| (path, stat.identity()))
            .collect();
        let hashes: Vec<Result<Hash, Uncacheable>> = entries
            .par_iter()
            .map(|&(path, before)| {
                if let Some((known, hash)) = self.pinned.get(path)
                    && *known == before
                {
                    return Ok(*hash);
                }
                let bytes = std::fs::read(path)
                    .map_err(|_| Uncacheable::new("an unreadable pinned file"))?;
                if identity(path) != Some(before) {
                    return Err(Uncacheable::new(format!(
                        "{} moved under the read",
                        path.display()
                    )));
                }
                Ok(hash_of(&bytes))
            })
            .collect();
        for (&(path, identity), hash) in entries.iter().zip(&hashes) {
            if let Ok(hash) = hash
                && self.pinned.get(path) != Some(&(identity, *hash))
            {
                self.pinned.insert(path.to_path_buf(), (identity, *hash));
                self.dirty = true;
            }
        }
        let hashes: Vec<Hash> = hashes.into_iter().collect::<Result<_, _>>()?;
        let mut hasher = blake3::Hasher::new();
        pinned.fold_reads(&mut hasher);
        for (&(path, _), hash) in entries.iter().zip(&hashes) {
            add(&mut hasher, path.as_os_str().as_encoded_bytes());
            add(&mut hasher, hash);
        }
        // Versions the configs moved away from leave the table.
        if self.pinned.len() > 2 * entries.len() + 1024 {
            let current: rustc_hash::FxHashSet<&Path> =
                entries.iter().map(|&(path, _)| path).collect();
            self.pinned
                .retain(|path, _| current.contains(path.as_path()));
            self.dirty = true;
        }
        Ok(finish(&hasher))
    }
}

/// The folder whose facts table a load under `base` shares: `base` when
/// it is a repository root, else the nearest folder holding a package
/// config — the pub workspace or package the roots resolve through. A
/// file's facts are its own whatever base keys its libraries, and a
/// folder outside a repository is its own base: each folder of a pub
/// workspace kept a table of all 26,000 files of the workspace, and
/// read and parsed them all on its first ask.
pub(super) fn table_home(base: &Path) -> &Path {
    if base.join(".git").exists() {
        return base;
    }
    base.ancestors()
        .find(|dir| dir.join(".dart_tool/package_config.json").is_file())
        .unwrap_or(base)
}

/// The most Dart files [`Kept::learn`] reads: 0.15 s of CPU.
const LEARN_CAP: usize = 1_000;

/// The version of what computes a file's facts: the scanner, the parser,
/// the language feature table and [`super::signature::facts`] (the
/// sources [`FACTS_SOURCES`] pins). A table written under another
/// version is not read, so an upgrade that leaves that code as it was
/// keeps the table — and one that changes it must bump this version.
pub(crate) const FACTS_VERSION: u32 = 1;

/// Each [`FACTS_VERSION`] with the digest of the sources it was cut
/// from, the current version last. The `facts_sources_are_pinned` test
/// re-derives the digest: a change to those sources fails it until the
/// version is bumped and the new digest appended.
#[cfg_attr(not(test), allow(dead_code))]
const FACTS_SOURCES: &[(u32, &str)] = &[(1, "8607208161693568a9cf455a514847ca")];

/// The facts table's first bytes: the cache format and the facts
/// version — another scanner or parser may read a file's directives
/// otherwise, so a table written under another one is not read (and is
/// replaced at the next save).
fn table_header() -> Vec<u8> {
    format!(
        "{}\nfacts-{FACTS_VERSION}\n",
        String::from_utf8_lossy(FORMAT)
    )
    .into_bytes()
}

/// A file's identity: size, mtime, ctime (ns), dev, ino.
pub(crate) fn identity(path: &Path) -> Option<[u64; 5]> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)?;
    let ns = |secs: i64, nsec: i64| {
        u64::try_from(secs)
            .unwrap_or(0)
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::try_from(nsec).unwrap_or(0))
    };
    Some([
        meta.size(),
        ns(meta.mtime(), meta.mtime_nsec()),
        ns(meta.ctime(), meta.ctime_nsec()),
        meta.dev(),
        meta.ino(),
    ])
}

impl Workspace {
    /// Keys every library of the tree `snapshot` holds. A file is read
    /// only when `table` does not know it under the identity the
    /// snapshot recorded (its stat is the proof its bytes are the hashed
    /// ones); a read file must still carry that identity after the read.
    pub(crate) fn load(
        inputs: &Inputs<'_>,
        snapshot: &Snapshot,
        table: &mut Table,
    ) -> Result<Self, Uncacheable> {
        let base = inputs.base.to_path_buf();
        let identities = snapshot.identities();
        let configs = Configs::read(snapshot, inputs.packages)?;
        // Every file is read, even past one that moved under its read:
        // the facts of each read that held go into the table, so the next
        // load reads only what moved. A load an edit made fail kept
        // nothing, and the next one read every file again: 1.8 s for the
        // 13,000 pinned files under one package of a 26,000-file workspace.
        let seen: Vec<Result<(Known, Option<Vec<u8>>), Uncacheable>> = snapshot
            .entries()
            .collect::<Vec<_>>()
            .par_iter()
            .zip(&identities)
            .map(|(&(path, _), &before)| {
                let dart = path.extension().is_some_and(|ext| ext == "dart");
                let version = dart.then(|| configs.version(path)).flatten();
                if dart
                    && let Some(known) = table.entries.get(path)
                    && known.identity == before
                    && known.facts.as_ref().is_some_and(|(at, _)| *at == version)
                {
                    return Ok((known.clone(), None));
                }
                let (hash, facts, bytes) = read_file(path, before, dart.then_some(version))?;
                let known = Known {
                    identity: before,
                    hash,
                    facts,
                };
                Ok((known, (!dart).then_some(bytes)))
            })
            .collect();
        for ((path, _), seen) in snapshot.entries().zip(&seen) {
            if let Ok((known, _)) = seen
                && known.facts.is_some()
                && table
                    .entries
                    .get(path)
                    .is_none_or(|old| old.identity != known.identity || old.facts != known.facts)
            {
                table.entries.insert(path.to_path_buf(), known.clone());
                table.dirty = true;
            }
        }
        // The pinned files are hashed whatever the walk's reads found, for
        // the same reason.
        let pinned_key = table.pinned_key(inputs.pinned);
        let seen: Vec<(Known, Option<Vec<u8>>)> = seen.into_iter().collect::<Result<_, _>>()?;
        let files = files_of(
            &base,
            snapshot,
            seen.iter()
                .map(|(known, _)| (known.hash, known.facts.is_some())),
        );
        let mut facts: Vec<Option<&Facts>> = Vec::with_capacity(files.len());
        for (file, (known, _)) in files.iter().zip(&seen) {
            match &known.facts {
                None => facts.push(None),
                Some((_, Some(found))) => facts.push(Some(found)),
                Some((_, None)) => return Err(Uncacheable::new(format!("unparsed {}", file.rel))),
            }
        }
        let read: Vec<&[u8]> = seen
            .iter()
            .map(|(_, bytes)| bytes.as_deref().unwrap_or_default())
            .collect();
        let index: FxHashMap<&Path, usize> = files
            .iter()
            .enumerate()
            .map(|(at, file)| (file.path.as_path(), at))
            .collect();
        let external = External::new(inputs.sdk_home);
        let pinned_key = pinned_key?;
        // The verdict is a function of the configs and the pinned
        // packages they name: kept in the table under the configs' bytes.
        let mut verdict = blake3::Hasher::new();
        add(&mut verdict, inputs.sdk_home.as_os_str().as_encoded_bytes());
        for config in configs.configs.iter().chain(&configs.over) {
            add(&mut verdict, &config.hash);
        }
        let verdict = finish(&verdict);
        if !table.verified.contains(&verdict) {
            configs.check_overrides(&external)?;
            table.verified.push(verdict);
            table.dirty = true;
        }
        let resolver = Resolver {
            base: &base,
            index: Some(&index),
            files: &files,
            configs: &configs,
            external: &external,
            pinned: inputs.pinned,
        };
        let env = environment(inputs, &files, &read, &configs, &resolver, &pinned_key)?;
        let resolved: Vec<Resolved> = files
            .par_iter()
            .zip(&facts)
            .map(|(file, facts)| match facts {
                Some(facts) => resolver.resolve_file(file, facts),
                None => Ok(Resolved::default()),
            })
            .collect::<Result<_, _>>()?;
        let mut legs: Vec<Legs> = resolved.iter().map(|resolved| resolved.legs).collect();
        let graph = Graph::of(resolved.iter().map(|resolved| {
            resolved
                .graph
                .iter()
                .map(|&target| u32::try_from(target).expect("under 4G files"))
        }));
        let dart: Vec<bool> = files.iter().map(|file| file.dart).collect();
        let components = cycle_signatures(&graph, &dart, &files, &mut legs);
        let units = library_units(&files, &facts, &resolved);
        let libraries = units
            .into_iter()
            .map(|units| Library {
                key: library_key(&env, &files, &legs, &units),
                units,
            })
            .collect();
        let missing = resolved
            .into_iter()
            .enumerate()
            .flat_map(|(at, resolved)| {
                let at = u32::try_from(at).expect("under 4G files");
                resolved.missing.into_iter().map(move |path| (at, path))
            })
            .collect();
        let pinned = pinned_digest(inputs.pinned);
        let head = head(inputs, &pinned);
        let (paths, proof) = proven(&head, walked(snapshot));
        let memo = Memo {
            head,
            shape: shape_of(inputs, inputs.base),
            paths,
            env,
            pinned: pinned_key,
            inputs_key: inputs_key(&env, &legs, &dart),
            files: identities
                .iter()
                .zip(&files)
                .map(|(&identity, file)| (identity, file.hash, file.dart))
                .collect(),
            legs,
            graph,
            components,
            missing,
            libraries,
        };
        drop(index);
        Ok(Self::assemble(
            inputs, files, proof, pinned, None, external, memo,
        ))
    }

    /// The load of `snapshot` derived from `memo`, an earlier load of the
    /// same served shape: only the Dart files whose identity moved since
    /// are read, and only what reads them recomputed — their own legs,
    /// the cycle signatures that reach them, the keys of the libraries
    /// whose units' content or cycle moved. Reads beyond the walk are
    /// taken again in full: the environment (every non-Dart file read
    /// and held to its hash), the package configs, every missing target.
    ///
    /// The result is the memo a full load computes; `None` hands the
    /// load to [`Workspace::load`]: another dartq or other inputs or
    /// pinned identities, another set of paths, a non-Dart file whose
    /// identity moved, another environment, a missing target that
    /// appeared, a moved file a full load would not key (an unreadable
    /// or unparsable file, a target it cannot spell), or one whose part
    /// structure moved (the units the libraries hold).
    pub(crate) fn derive(memo: &Memo, inputs: &Inputs<'_>, snapshot: &Snapshot) -> Option<Self> {
        let (pinned, walked) = rayon::join(|| pinned_digest(inputs.pinned), || walked(snapshot));
        let head = head(inputs, &pinned);
        let (paths, proof) = proven(&head, walked);
        if head != memo.head || paths != memo.paths || memo.files.len() != snapshot.len() {
            return None;
        }
        let identities = snapshot.identities();
        let moved: Vec<usize> = (0..identities.len())
            .filter(|&at| identities[at] != memo.files[at].0)
            .collect();
        if moved.iter().any(|&at| !memo.files[at].2) {
            return None;
        }
        let configs = Configs::read(snapshot, inputs.packages).ok()?;
        let entries: Vec<(&Path, &crate::snapshot::Stat)> = snapshot.entries().collect();
        let reread: Vec<(Hash, Facts)> = moved
            .par_iter()
            .map(|&at| {
                let path = entries[at].0;
                let (hash, facts, _) =
                    read_file(path, identities[at], Some(configs.version(path))).ok()?;
                Some((hash, facts?.1?))
            })
            .collect::<Option<_>>()?;
        let mut memo = memo.clone();
        for (&at, (hash, _)) in moved.iter().zip(&reread) {
            memo.files[at] = (identities[at], *hash, true);
        }
        let base = inputs.base.to_path_buf();
        let files = files_of(
            &base,
            snapshot,
            memo.files.iter().map(|&(_, hash, dart)| (hash, dart)),
        );
        let read: Vec<Vec<u8>> = files
            .par_iter()
            .map(|file| {
                // Only what the environment parses is read: the identity
                // of every other file is the proof of its hash.
                if file.dart || !parsed_input(&file.path) {
                    return Some(Vec::new());
                }
                let bytes = std::fs::read(&file.path).ok()?;
                (hash_of(&bytes) == file.hash).then_some(bytes)
            })
            .collect::<Option<_>>()?;
        let read: Vec<&[u8]> = read.iter().map(Vec::as_slice).collect();
        let external = External::new(inputs.sdk_home);
        let resolver = Resolver {
            base: &base,
            index: None,
            files: &files,
            configs: &configs,
            external: &external,
            pinned: inputs.pinned,
        };
        let env = environment(inputs, &files, &read, &configs, &resolver, &memo.pinned).ok()?;
        if env != memo.env {
            return None;
        }
        let still_missing = memo
            .missing
            .par_iter()
            .filter(|(at, _)| moved.binary_search(&(*at as usize)).is_err())
            .all(|(_, path)| std::fs::symlink_metadata(path).is_err());
        if !still_missing {
            return None;
        }
        let resolved: Vec<Resolved> = moved
            .par_iter()
            .zip(&reread)
            .map(|(&at, (_, facts))| resolver.resolve_file(&files[at], facts).ok())
            .collect::<Option<_>>()?;
        let mut owns = vec![false; files.len()];
        let mut uris = false;
        let mut regraph = false;
        for (&at, resolved) in moved.iter().zip(&resolved) {
            let old = memo.legs[at];
            if resolved.legs.parts != old.parts {
                return None;
            }
            owns[at] = resolved.legs.own != old.own;
            uris |= resolved.legs.uris != old.uris;
            regraph |= resolved.graph.iter().map(|&target| target as u32).ne(memo
                .graph
                .edges(at)
                .iter()
                .copied());
            memo.legs[at] = Legs {
                cycle: old.cycle,
                ..resolved.legs
            };
        }
        let cycles: Vec<Hash> = memo.legs.iter().map(|legs| legs.cycle).collect();
        let dart: Vec<bool> = files.iter().map(|file| file.dart).collect();
        if regraph {
            let mut lists: Vec<&[u32]> = (0..files.len()).map(|at| memo.graph.edges(at)).collect();
            let moved_graphs: Vec<Vec<u32>> = resolved
                .iter()
                .map(|resolved| resolved.graph.iter().map(|&target| target as u32).collect())
                .collect();
            for (&at, graph) in moved.iter().zip(&moved_graphs) {
                lists[at] = graph;
            }
            let graph = Graph::of(lists.into_iter().map(|list| list.iter().copied()));
            memo.components = cycle_signatures(&graph, &dart, &files, &mut memo.legs);
            memo.graph = graph;
        } else if owns.contains(&true) {
            resign(&memo.graph, &memo.components, &files, &mut memo.legs, &owns);
        }
        let mut stale = vec![false; files.len()];
        for &at in &moved {
            stale[at] = true;
        }
        for (at, legs) in memo.legs.iter().enumerate() {
            stale[at] |= legs.cycle != cycles[at];
        }
        let keys: Vec<Option<Hash>> = memo
            .libraries
            .par_iter()
            .map(|library| {
                library
                    .units
                    .iter()
                    .any(|&unit| stale[unit as usize])
                    .then(|| library_key(&env, &files, &memo.legs, &library.units))
            })
            .collect();
        for (library, key) in memo.libraries.iter_mut().zip(keys) {
            if let Some(key) = key {
                library.key = key;
            }
        }
        if uris {
            memo.inputs_key = inputs_key(&env, &memo.legs, &dart);
        }
        memo.missing
            .retain(|(at, _)| moved.binary_search(&(*at as usize)).is_err());
        for (&at, resolved) in moved.iter().zip(resolved) {
            let at = u32::try_from(at).expect("under 4G files");
            memo.missing
                .extend(resolved.missing.into_iter().map(|path| (at, path)));
        }
        memo.missing.sort();
        let derived = Some(moved.len());
        Some(Self::assemble(
            inputs, files, proof, pinned, derived, external, memo,
        ))
    }

    fn assemble(
        inputs: &Inputs<'_>,
        files: Vec<File>,
        proof: Hash,
        pinned: Hash,
        derived: Option<usize>,
        external: External,
        memo: Memo,
    ) -> Self {
        Self {
            base: inputs.base.to_path_buf(),
            shape: memo.shape,
            files,
            proof,
            pinned,
            derived,
            external,
            memo: Arc::new(memo),
        }
    }

    /// The environment key every library key folds.
    pub(crate) fn env(&self) -> Hash {
        self.memo.env
    }

    /// The key of the non-Dart files' entry: the environment plus every
    /// Dart file's directive URIs (the pubspec validators read which
    /// packages the sources import).
    pub(crate) fn inputs_key(&self) -> Hash {
        self.memo.inputs_key
    }

    pub(crate) fn libraries(&self) -> &[Library] {
        &self.memo.libraries
    }

    /// Keeps this load's memo under the cache at `root`.
    #[cfg(test)]
    pub(crate) fn remember(&self, root: &Path) {
        self.memo.write(root, &self.base);
    }

    /// The load of `snapshot` derived from the memo the cache at `root`
    /// keeps for the tree.
    #[cfg(test)]
    pub(crate) fn remembered(
        root: &Path,
        inputs: &Inputs<'_>,
        snapshot: &Snapshot,
    ) -> Option<Self> {
        Self::derive(&Memo::read(root, inputs)?, inputs, snapshot)
    }

    /// The load of `snapshot` derived from this one ([`Workspace::derive`]).
    pub(crate) fn derive_again(&self, inputs: &Inputs<'_>, snapshot: &Snapshot) -> Option<Self> {
        Self::derive(&self.memo, inputs, snapshot)
    }

    /// Whether two loads computed the same memo.
    #[cfg(test)]
    pub(crate) fn same(&self, other: &Self) -> Vec<&'static str> {
        self.memo.differences(&other.memo)
    }

    /// Whether `path` lies in the pub cache or the SDK installation —
    /// pinned by the environment key.
    pub(crate) fn pinned(&self, path: &Path) -> bool {
        self.external.pinned(path)
    }

    /// The file at `path`, if the load read it.
    pub(crate) fn file(&self, path: &Path) -> Option<&File> {
        self.files
            .binary_search_by(|file| file.path.as_path().cmp(path))
            .ok()
            .map(|at| &self.files[at])
    }
}

/// Reads the walked file at `path`, held to the identity `before` it
/// was walked under: its content hash, its facts under `version` when
/// it is a Dart file (`version` the language version, `None` the
/// latest), and its bytes.
#[allow(clippy::type_complexity)]
fn read_file(
    path: &Path,
    before: [u64; 5],
    version: Option<Option<(u32, u32)>>,
) -> Result<(Hash, Option<(Option<(u32, u32)>, Option<Facts>)>, Vec<u8>), Uncacheable> {
    let bytes = std::fs::read(path).map_err(|_| Uncacheable::new("an unreadable file"))?;
    if identity(path) != Some(before) {
        return Err(Uncacheable::new(format!(
            "{} moved under the read",
            path.display()
        )));
    }
    let facts = version.map(|version| {
        let parsed = std::str::from_utf8(&bytes).ok().and_then(|source| {
            super::signature::facts(
                source,
                version.map(|(major, minor)| dartq_language::LanguageVersion::new(major, minor)),
            )
        });
        (version, parsed)
    });
    Ok((hash_of(&bytes), facts, bytes))
}

/// The walked files of `snapshot` under `base`, with each one's content
/// hash and whether it is a Dart file.
fn files_of(
    base: &Path,
    snapshot: &Snapshot,
    known: impl Iterator<Item = (Hash, bool)>,
) -> Vec<File> {
    let entries: Vec<(&Path, (Hash, bool))> = snapshot
        .entries()
        .map(|(path, _)| path)
        .zip(known)
        .collect();
    entries
        .into_par_iter()
        .map(|(path, (hash, dart))| File {
            path: path.to_path_buf(),
            rel: relative(base, path),
            hash,
            dart,
        })
        .collect()
}

/// One Dart file resolved: its directive targets, its legs (the cycle
/// leg left zero), its walked Dart targets (sorted), and the targets it
/// found missing (sorted).
#[derive(Default)]
struct Resolved {
    edges: Vec<(Edge, Vec<Target>)>,
    legs: Legs,
    graph: Vec<usize>,
    missing: Vec<PathBuf>,
}

/// The inputs key: the environment and each Dart file's URI leg.
fn inputs_key(env: &Hash, legs: &[Legs], dart: &[bool]) -> Hash {
    let mut hasher = blake3::Hasher::new();
    add(&mut hasher, FORMAT);
    add(&mut hasher, env);
    for (legs, _) in legs.iter().zip(dart).filter(|(_, dart)| **dart) {
        add(&mut hasher, &legs.uris);
    }
    finish(&hasher)
}

/// A library's key: the environment, its path, and each unit's path,
/// content and cycle — a part's imports join the library's
/// dependencies through it.
fn library_key(env: &Hash, files: &[File], legs: &[Legs], units: &[u32]) -> Hash {
    let mut hasher = blake3::Hasher::new();
    add(&mut hasher, FORMAT);
    add(&mut hasher, env);
    add(&mut hasher, files[units[0] as usize].rel.as_bytes());
    for &unit in units {
        let unit = unit as usize;
        add(&mut hasher, files[unit].rel.as_bytes());
        add(&mut hasher, &files[unit].hash);
        add(&mut hasher, &legs[unit].cycle);
    }
    finish(&hasher)
}

/// `path` relative to `base`, `/`-separated; a path sharing no prefix
/// with the base keeps its absolute spelling.
pub(crate) fn relative(base: &Path, path: &Path) -> String {
    if let Ok(rest) = path.strip_prefix(base) {
        return rest.to_string_lossy().replace('\\', "/");
    }
    let mut up = 0;
    let mut ancestor = base;
    while let Some(parent) = ancestor.parent() {
        up += 1;
        if parent.parent().is_none() {
            break;
        }
        if let Ok(rest) = path.strip_prefix(parent) {
            let mut out = "../".repeat(up);
            out.push_str(&rest.to_string_lossy());
            return out;
        }
        ancestor = parent;
    }
    path.to_string_lossy().into_owned()
}

fn add(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    crate::add(hasher, bytes);
}

fn finish(hasher: &blake3::Hasher) -> Hash {
    let mut out = [0u8; 16];
    out.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    out
}

/// A resolved directive target.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    /// A walked Dart file.
    File(usize),
    /// A target the key spells instead of hashing: a `dart:` library, a
    /// pub-cache or SDK file, a missing file, an unknown package.
    Leaf(String),
}

/// The package configs of the tree. A file resolves through the
/// `--packages` override when there is one, else through the nearest
/// `.dart_tool/package_config.json` above it — the analyzer's own
/// choice; the walk records every candidate.
struct Configs {
    /// Deepest first.
    configs: Vec<Config>,
    over: Option<Config>,
}

struct Config {
    /// The directory holding `.dart_tool/`.
    dir: PathBuf,
    /// The config's content hash.
    hash: Hash,
    /// Each package's `package:` directory.
    packages: FxHashMap<String, PathBuf>,
    /// Each package root with its language version, deepest first.
    versions: Vec<(PathBuf, (u32, u32))>,
}

impl Config {
    fn read(path: &Path) -> Result<Self, Uncacheable> {
        #[derive(serde::Deserialize)]
        struct File {
            packages: Vec<Package>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Package {
            name: String,
            root_uri: String,
            package_uri: Option<String>,
            language_version: Option<String>,
        }
        let bytes = std::fs::read(path).map_err(|_| Uncacheable::new("package config"))?;
        let file: File = serde_json::from_slice(&bytes)
            .map_err(|_| Uncacheable::new("unparsable package config"))?;
        // Relative roots resolve against the config's own directory.
        let tool = path.parent().expect("a config file's directory");
        let mut out = Self {
            dir: tool.parent().unwrap_or(tool).to_path_buf(),
            hash: hash_of(&bytes),
            packages: FxHashMap::default(),
            versions: Vec::new(),
        };
        for package in file.packages {
            let root = match package.root_uri.strip_prefix("file://") {
                Some(absolute) => PathBuf::from(crate::snapshot::percent_decode(absolute)),
                None if package.root_uri.contains(':') => {
                    return Err(Uncacheable::new("package root scheme"));
                }
                None => tool.join(crate::snapshot::percent_decode(&package.root_uri)),
            };
            let root = lexical(&root);
            let lib = package.package_uri.as_deref().unwrap_or("lib/");
            if lib.contains(':') {
                return Err(Uncacheable::new("package uri scheme"));
            }
            if let Some(version) = package.language_version.as_deref() {
                let parsed = version
                    .split_once('.')
                    .and_then(|(major, minor)| Some((major.parse().ok()?, minor.parse().ok()?)))
                    .ok_or_else(|| Uncacheable::new("a package language version"))?;
                out.versions.push((root.clone(), parsed));
            }
            let lib = lexical(&root.join(crate::snapshot::percent_decode(lib)));
            out.packages.insert(package.name, lib);
        }
        out.versions
            .sort_by_key(|(root, _)| std::cmp::Reverse(root.components().count()));
        Ok(out)
    }
}

impl Configs {
    fn read(snapshot: &Snapshot, packages: Option<&Path>) -> Result<Self, Uncacheable> {
        let mut configs = snapshot
            .entries()
            .filter(|(path, _)| path.ends_with(".dart_tool/package_config.json"))
            .map(|(path, _)| Config::read(path))
            .collect::<Result<Vec<_>, _>>()?;
        configs.sort_by_key(|config| std::cmp::Reverse(config.dir.components().count()));
        Ok(Self {
            configs,
            over: packages.map(Config::read).transpose()?,
        })
    }

    /// The config `path` resolves through.
    fn governing(&self, path: &Path) -> Option<&Config> {
        self.over.as_ref().or_else(|| {
            self.configs
                .iter()
                .find(|config| path.starts_with(&config.dir))
        })
    }

    /// The `package:` directory of `name` as `path` resolves it.
    fn lib(&self, path: &Path, name: &str) -> Option<&Path> {
        self.governing(path)?
            .packages
            .get(name)
            .map(PathBuf::as_path)
    }

    /// The language version of the package `path` belongs to: the
    /// deepest package root of its config holding it.
    fn version(&self, path: &Path) -> Option<(u32, u32)> {
        self.governing(path)?
            .versions
            .iter()
            .find(|(root, _)| path.starts_with(root))
            .map(|(_, version)| *version)
    }

    /// Fails when a package outside the walk (the pub cache, the SDK)
    /// declares a dependency on a package inside it: an override that
    /// makes pinned code import walked code.
    fn check_overrides(&self, external: &External) -> Result<(), Uncacheable> {
        for config in self.configs.iter().chain(&self.over) {
            let local: BTreeSet<&str> = config
                .packages
                .iter()
                .filter(|(_, lib)| !external.pinned(lib))
                .map(|(name, _)| name.as_str())
                .collect();
            for lib in config.packages.values().filter(|lib| external.pinned(lib)) {
                let Some(pubspec) = lib
                    .parent()
                    .map(|package| package.join("pubspec.yaml"))
                    .and_then(|path| std::fs::read_to_string(path).ok())
                else {
                    continue;
                };
                if !local.iter().any(|name| pubspec.contains(name)) {
                    continue;
                }
                let parsed: serde_yaml::Value = serde_yaml::from_str(&pubspec)
                    .map_err(|_| Uncacheable::new("unparsable pinned pubspec"))?;
                for section in ["dependencies", "dev_dependencies", "dependency_overrides"] {
                    let Some(deps) = parsed.get(section).and_then(|deps| deps.as_mapping()) else {
                        continue;
                    };
                    if deps
                        .keys()
                        .filter_map(serde_yaml::Value::as_str)
                        .any(|name| local.contains(name))
                    {
                        return Err(Uncacheable::new("a pinned package depends on a walked one"));
                    }
                }
            }
        }
        Ok(())
    }
}

/// The pinned locations: the pub cache and the SDK installation.
struct External {
    pub_cache: Option<PathBuf>,
    sdk_home: PathBuf,
}

impl External {
    fn new(sdk_home: &Path) -> Self {
        Self {
            pub_cache: crate::snapshot::pub_cache(),
            sdk_home: sdk_home.to_path_buf(),
        }
    }

    fn pinned(&self, path: &Path) -> bool {
        path.starts_with(&self.sdk_home)
            || self
                .pub_cache
                .as_deref()
                .is_some_and(|cache| path.starts_with(cache))
            || path
                .components()
                .any(|c| c == std::path::Component::Normal(".pub-cache".as_ref()))
    }
}

struct Resolver<'a> {
    base: &'a Path,
    /// The walked files by path; `None` finds them by binary search.
    index: Option<&'a FxHashMap<&'a Path, usize>>,
    files: &'a [File],
    configs: &'a Configs,
    external: &'a External,
    pinned: &'a Pinned,
}

impl Resolver<'_> {
    /// The walked file at `path`.
    fn find(&self, path: &Path) -> Option<usize> {
        match self.index {
            Some(index) => index.get(path).copied(),
            None => self
                .files
                .binary_search_by(|file| file.path.as_path().cmp(path))
                .ok(),
        }
    }

    /// `file`'s directives resolved, with its legs.
    fn resolve_file(&self, file: &File, facts: &Facts) -> Result<Resolved, Uncacheable> {
        let mut missing = Vec::new();
        let mut own = blake3::Hasher::new();
        add(&mut own, &facts.api);
        let mut uris = blake3::Hasher::new();
        add(&mut uris, file.rel.as_bytes());
        let mut parts = blake3::Hasher::new();
        match &facts.name {
            Some(name) => {
                add(&mut parts, &[u8::from(facts.part), 1]);
                add(&mut parts, name.as_bytes());
            }
            None => add(&mut parts, &[u8::from(facts.part), 0]),
        }
        let mut edges = Vec::with_capacity(facts.uris.len());
        let mut graph = Vec::new();
        for (edge, uri) in &facts.uris {
            let targets = self
                .resolve(&file.path, uri, &mut missing)
                .map_err(|why| Uncacheable::new(format!("{} ({uri} from {})", why.0, file.rel)))?;
            add(&mut own, &[*edge as u8]);
            add(&mut own, uri.as_bytes());
            add(&mut uris, uri.as_bytes());
            for target in &targets {
                add(&mut own, self.spell(target).as_bytes());
                if let Target::File(at) = target {
                    graph.push(*at);
                    if matches!(edge, Edge::Part | Edge::PartOf) {
                        add(&mut parts, &[*edge as u8]);
                        add(&mut parts, &(*at as u64).to_le_bytes());
                    }
                }
            }
            edges.push((*edge, targets));
        }
        graph.sort_unstable();
        graph.dedup();
        missing.sort();
        missing.dedup();
        Ok(Resolved {
            edges,
            legs: Legs {
                own: finish(&own),
                uris: finish(&uris),
                parts: finish(&parts),
                cycle: [0; 16],
            },
            graph,
            missing,
        })
    }

    /// Every target `uri` may name from `from`; a target found missing
    /// joins `missing`.
    fn resolve(
        &self,
        from: &Path,
        uri: &str,
        missing: &mut Vec<PathBuf>,
    ) -> Result<Vec<Target>, Uncacheable> {
        if let Some(library) = uri.strip_prefix("dart:") {
            return Ok(vec![Target::Leaf(format!("dart:{library}"))]);
        }
        if uri.contains(['%', '\\', '?', '#']) {
            return Err(Uncacheable::new("an escaped uri"));
        }
        if let Some(rest) = uri.strip_prefix("package:") {
            let Some((name, path)) = rest.split_once('/') else {
                return Ok(vec![Target::Leaf(format!("bad:{uri}"))]);
            };
            let Some(lib) = self.configs.lib(from, name) else {
                return Ok(vec![Target::Leaf(format!("unknown:{uri}"))]);
            };
            return Ok(vec![self.classify(&lexical(&lib.join(path)), missing)?]);
        }
        if uri.split('/').next().is_some_and(|head| head.contains(':')) {
            return Err(Uncacheable::new("a uri scheme"));
        }
        let dir = from.parent().expect("a file's directory");
        Ok(vec![self.classify(&lexical(&dir.join(uri)), missing)?])
    }

    fn classify(&self, path: &Path, missing: &mut Vec<PathBuf>) -> Result<Target, Uncacheable> {
        if let Some(at) = self.find(path) {
            return Ok(if self.files[at].dart {
                Target::File(at)
            } else {
                Target::Leaf(format!("input:{}", self.files[at].rel))
            });
        }
        if self.external.pinned(path) {
            // Its content is the environment's pinned leg.
            if !self.pinned.covers(path) {
                return Err(Uncacheable::new(format!(
                    "a pinned target outside the pinned directories: {}",
                    path.display()
                )));
            }
            return Ok(Target::Leaf(format!("pinned:{}", path.display())));
        }
        if std::fs::symlink_metadata(path).is_ok() {
            return Err(Uncacheable::new(format!(
                "a target outside the walk: {}",
                path.display()
            )));
        }
        missing.push(path.to_path_buf());
        Ok(Target::Leaf(format!(
            "missing:{}",
            relative(self.base, path)
        )))
    }

    fn spell(&self, target: &Target) -> String {
        match target {
            Target::File(at) => format!("file:{}", self.files[*at].rel),
            Target::Leaf(leaf) => leaf.clone(),
        }
    }
}

/// The environment key; see the module docs.
fn environment(
    inputs: &Inputs<'_>,
    files: &[File],
    read: &[&[u8]],
    configs: &Configs,
    resolver: &Resolver<'_>,
    pinned: &Hash,
) -> Result<Hash, Uncacheable> {
    let mut hasher = blake3::Hasher::new();
    add(&mut hasher, FORMAT);
    add(&mut hasher, pinned);
    add(&mut hasher, inputs.sdk_root.as_os_str().as_encoded_bytes());
    add(&mut hasher, inputs.sdk_version.as_bytes());
    add(&mut hasher, inputs.sdk_home.as_os_str().as_encoded_bytes());
    for release in [
        inputs.sdk_root.join("version"),
        inputs.sdk_root.join("revision"),
        inputs.sdk_home.join("version"),
        inputs.sdk_home.join("bin/cache/flutter.version.json"),
    ] {
        add(&mut hasher, &fingerprint(&release));
    }
    let mut roots: Vec<String> = inputs
        .roots
        .iter()
        .map(|root| relative(inputs.base, root))
        .collect();
    roots.sort();
    for root in &roots {
        add(&mut hasher, root.as_bytes());
    }
    match inputs.packages {
        Some(packages) => {
            add(&mut hasher, relative(inputs.base, packages).as_bytes());
            add(&mut hasher, &fingerprint(packages));
        }
        None => add(&mut hasher, b"-"),
    }
    // Each file's legs are gathered in parallel and hashed in file order:
    // the digest of their concatenation is the serial one.
    let legs: Vec<Result<Vec<u8>, Uncacheable>> = files
        .par_iter()
        .zip(read)
        .filter(|(file, _)| !file.dart)
        .map(|(file, bytes)| {
            let mut legs = Vec::new();
            crate::put(&mut legs, file.rel.as_bytes());
            crate::put(&mut legs, &file.hash);
            let name = file.path.file_name().and_then(|name| name.to_str());
            if name.is_some_and(|name| name.starts_with("analysis_options")) {
                includes(&mut legs, &file.path, bytes, configs, resolver, 0)?;
            }
            if name == Some("pubspec.yaml") {
                pubspec_paths(&mut legs, &file.path, bytes)?;
            }
            Ok(legs)
        })
        .collect();
    for legs in legs {
        hasher.update(&legs?);
    }
    Ok(finish(&hasher))
}

/// Whether the environment parses the walked file at `path` (an
/// options file or a pubspec) beyond hashing it.
fn parsed_input(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("analysis_options") || name == "pubspec.yaml")
}

/// What `path` holds: absent, unreadable, a file's content hash, or a
/// directory's entry names and kinds.
fn fingerprint(path: &Path) -> Vec<u8> {
    match std::fs::metadata(path) {
        Err(error) => failed(&error).to_vec(),
        Ok(meta) if meta.is_file() => match std::fs::read(path) {
            Ok(bytes) => [b"f".as_slice(), &hash_of(&bytes)].concat(),
            Err(_) => b"u".to_vec(),
        },
        Ok(meta) if meta.is_dir() => listing(path),
        Ok(_) => b"o".to_vec(),
    }
}

/// A failed stat's leg: absence (`n`) apart from any other failure
/// (`u`) — a folder on the way closed by a chmod makes the pubspec
/// validators throw, where an absent path draws their diagnostic.
fn failed(error: &std::io::Error) -> &'static [u8] {
    if error.kind() == std::io::ErrorKind::NotFound {
        b"n"
    } else {
        b"u"
    }
}

/// A directory's sorted entry names, each with its kind.
fn listing(dir: &Path) -> Vec<u8> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return b"u".to_vec();
    };
    let mut names: Vec<(Vec<u8>, u8)> = entries
        .flatten()
        .map(|entry| {
            let kind = match entry.file_type() {
                Ok(kind) if kind.is_symlink() => b'l',
                Ok(kind) if kind.is_dir() => b'd',
                _ => b'f',
            };
            (entry.file_name().as_encoded_bytes().to_vec(), kind)
        })
        .collect();
    names.sort();
    let mut out = b"d".to_vec();
    for (name, kind) in names {
        out.extend_from_slice(&(name.len() as u32).to_le_bytes());
        out.extend_from_slice(&name);
        out.push(kind);
    }
    out
}

/// The options include chain of `path` outside the walk: each included
/// file's content (or absence), recursively.
fn includes(
    out: &mut Vec<u8>,
    path: &Path,
    bytes: &[u8],
    configs: &Configs,
    resolver: &Resolver<'_>,
    depth: u32,
) -> Result<(), Uncacheable> {
    if depth > 16 {
        return Err(Uncacheable::new("an include chain too deep"));
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(());
    };
    let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(text) else {
        return Ok(());
    };
    let uris: Vec<String> = match yaml.get("include") {
        None => return Ok(()),
        Some(serde_yaml::Value::String(uri)) => vec![uri.clone()],
        Some(serde_yaml::Value::Sequence(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or_else(|| Uncacheable::new("an include that is not a uri"))?,
        Some(_) => return Err(Uncacheable::new("an include that is not a uri")),
    };
    for uri in uris {
        crate::put(out, uri.as_bytes());
        let targets: Vec<PathBuf> = if let Some(rest) = uri.strip_prefix("package:") {
            let Some((name, rest)) = rest.split_once('/') else {
                continue;
            };
            configs
                .lib(path, name)
                .map(|lib| lexical(&lib.join(rest)))
                .into_iter()
                .collect()
        } else if uri.split('/').next().is_some_and(|head| head.contains(':')) {
            return Err(Uncacheable::new("an include scheme"));
        } else {
            vec![lexical(&path.parent().expect("a directory").join(&uri))]
        };
        for target in targets {
            if resolver.find(&target).is_some() {
                // Walked: its content is already a leg, and its own
                // includes join from its own entry.
                continue;
            }
            crate::put(out, target.as_os_str().as_encoded_bytes());
            let print = fingerprint(&target);
            crate::put(out, &print);
            if print.first() == Some(&b'f')
                && let Ok(bytes) = std::fs::read(&target)
            {
                includes(out, &target, &bytes, configs, resolver, depth + 1)?;
            }
        }
    }
    Ok(())
}

/// What a pubspec's strings name on disk, as the pubspec validators read
/// it: every string value is taken as a path relative to the pubspec
/// (assets, fonts, screenshots, path dependencies, workspace members);
/// an absent one also fingerprints its directory and that directory's
/// subdirectories' same-named entries (the asset variant lookup), and a
/// wildcard pattern its literal prefix.
fn pubspec_paths(out: &mut Vec<u8>, path: &Path, bytes: &[u8]) -> Result<(), Uncacheable> {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Ok(());
    };
    let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(text) else {
        return Ok(());
    };
    let mut strings = Vec::new();
    collect_strings(&yaml, &mut strings);
    let mut assets = Vec::new();
    if let Some(flutter) = yaml.get("flutter") {
        collect_strings(flutter, &mut assets);
    }
    if strings.len() > 10_000 {
        return Err(Uncacheable::new("a pubspec too large"));
    }
    strings.sort();
    strings.dedup();
    let dir = path.parent().expect("a pubspec's directory");
    // Every string's legs at once, hashed in string order; a directory
    // two strings name is listed once, both legs the first listing.
    let listings: parking_lot::Mutex<FxHashMap<PathBuf, std::sync::Arc<Vec<u8>>>> =
        parking_lot::Mutex::default();
    let list = |dir: &Path| {
        if let Some(listed) = listings.lock().get(dir) {
            return std::sync::Arc::clone(listed);
        }
        let listed = std::sync::Arc::new(listing(dir));
        std::sync::Arc::clone(listings.lock().entry(dir.to_path_buf()).or_insert(listed))
    };
    let legs: Vec<Vec<u8>> = strings
        .par_iter()
        .map(|string| {
            let mut out = Vec::new();
            if string.is_empty() || string.len() > 4096 || string.contains(['\n', '\0']) {
                return out;
            }
            let literal = match string.find('*') {
                Some(star) => string[..star].rsplit_once('/').map_or("", |(head, _)| head),
                None => string.as_str(),
            };
            let target = lexical(&dir.join(literal));
            crate::put(&mut out, string.as_bytes());
            match std::fs::metadata(&target) {
                Ok(meta) if meta.is_dir() => crate::put(&mut out, &list(&target)),
                Ok(_) => crate::put(&mut out, b"f"),
                Err(error) => {
                    crate::put(&mut out, failed(&error));
                    if error.kind() != std::io::ErrorKind::NotFound {
                        return out;
                    }
                    // Only an asset is looked up among its directory's
                    // resolution variants.
                    if !assets.contains(string) {
                        return out;
                    }
                    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
                        return out;
                    };
                    if !parent.is_dir() {
                        return out;
                    }
                    crate::put(&mut out, &list(parent));
                    for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
                        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                            let variant = entry.path().join(name);
                            let held: &[u8] = match std::fs::metadata(&variant) {
                                Ok(_) => b"f",
                                Err(error) => failed(&error),
                            };
                            crate::put(&mut out, held);
                        }
                    }
                }
            }
            out
        })
        .collect();
    for leg in legs {
        out.extend_from_slice(&leg);
    }
    Ok(())
}

fn collect_strings(value: &serde_yaml::Value, out: &mut Vec<String>) {
    match value {
        serde_yaml::Value::String(text) => out.push(text.clone()),
        serde_yaml::Value::Sequence(items) => {
            for item in items {
                collect_strings(item, out);
            }
        }
        serde_yaml::Value::Mapping(map) => {
            for item in map.values() {
                collect_strings(item, out);
            }
        }
        serde_yaml::Value::Tagged(tagged) => collect_strings(&tagged.value, out),
        _ => {}
    }
}

/// Each Dart file's cycle signature, into its legs: Tarjan's strongly
/// connected components over the graph (iteratively — a deep import
/// chain must not overflow the stack), each component's signature
/// folding its members' own legs and the signatures of the components
/// it reaches. Tarjan emits a component after every component it
/// reaches, so one pass in emission order computes them all. Returns
/// each file's component, numbered in emission order.
fn cycle_signatures(graph: &Graph, dart: &[bool], files: &[File], legs: &mut [Legs]) -> Vec<u32> {
    const UNSEEN: u32 = u32::MAX;
    let n = graph.len();
    let mut index = vec![usize::MAX; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut component = vec![UNSEEN; n];
    let mut signatures: Vec<Hash> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut next = 0;
    for start in (0..n).filter(|&at| dart[at]) {
        if index[start] != usize::MAX {
            continue;
        }
        let mut frames: Vec<(usize, usize)> = vec![(start, 0)];
        index[start] = next;
        low[start] = next;
        next += 1;
        stack.push(start);
        on_stack[start] = true;
        while let Some(&mut (node, ref mut edge)) = frames.last_mut() {
            if let Some(&target) = graph.edges(node).get(*edge) {
                let target = target as usize;
                *edge += 1;
                if index[target] == usize::MAX {
                    index[target] = next;
                    low[target] = next;
                    next += 1;
                    stack.push(target);
                    on_stack[target] = true;
                    frames.push((target, 0));
                } else if on_stack[target] {
                    low[node] = low[node].min(index[target]);
                }
                continue;
            }
            frames.pop();
            if let Some(&(parent, _)) = frames.last() {
                low[parent] = low[parent].min(low[node]);
            }
            if low[node] != index[node] {
                continue;
            }
            let mut members = Vec::new();
            loop {
                let member = stack.pop().expect("the component's members");
                on_stack[member] = false;
                members.push(member);
                if member == node {
                    break;
                }
            }
            let id = u32::try_from(signatures.len()).expect("under 4G components");
            for &member in &members {
                component[member] = id;
            }
            signatures.push(component_signature(
                graph,
                &component,
                &signatures,
                files,
                legs,
                members,
            ));
        }
    }
    for (at, legs) in legs.iter_mut().enumerate() {
        legs.cycle = match component[at] {
            UNSEEN => [0; 16],
            id => signatures[id as usize],
        };
    }
    component
}

/// The signature of the component `members` form (numbered
/// `component[members[0]]`), every component it reaches signed in
/// `signatures`.
fn component_signature(
    graph: &Graph,
    component: &[u32],
    signatures: &[Hash],
    files: &[File],
    legs: &[Legs],
    mut members: Vec<usize>,
) -> Hash {
    let id = component[members[0]];
    let mut reached: Vec<Hash> = members
        .iter()
        .flat_map(|&member| graph.edges(member))
        .filter(|&&target| component[target as usize] != id)
        .map(|&target| signatures[component[target as usize] as usize])
        .collect();
    reached.sort_unstable();
    reached.dedup();
    members.sort_by(|&a, &b| files[a].rel.cmp(&files[b].rel));
    let mut hasher = blake3::Hasher::new();
    add(&mut hasher, b"cycle");
    for &member in &members {
        add(&mut hasher, files[member].rel.as_bytes());
        add(&mut hasher, &legs[member].own);
    }
    for signature in &reached {
        add(&mut hasher, signature);
    }
    finish(&hasher)
}

/// [`cycle_signatures`] over an unchanged graph and components after
/// the files `owned` marks changed their own legs: in emission order,
/// a component is signed again when a member is marked or a component
/// it reaches signed otherwise than before; the rest keep their
/// signatures — what a full pass computes for them from the same legs.
fn resign(graph: &Graph, component: &[u32], files: &[File], legs: &mut [Legs], owned: &[bool]) {
    let count = component
        .iter()
        .filter(|&&id| id != u32::MAX)
        .map(|&id| id as usize + 1)
        .max()
        .unwrap_or(0);
    let mut members: Vec<Vec<usize>> = vec![Vec::new(); count];
    for (at, &id) in component.iter().enumerate() {
        if id != u32::MAX {
            members[id as usize].push(at);
        }
    }
    let mut signatures: Vec<Hash> = members.iter().map(|of| legs[of[0]].cycle).collect();
    let mut moved = vec![false; count];
    for (id, of) in members.into_iter().enumerate() {
        let due = of.iter().any(|&member| owned[member])
            || of
                .iter()
                .flat_map(|&member| graph.edges(member))
                .any(|&target| {
                    let reached = component[target as usize] as usize;
                    reached != id && moved[reached]
                });
        if !due {
            continue;
        }
        let signature = component_signature(graph, component, &signatures, files, legs, of.clone());
        if signature != signatures[id] {
            signatures[id] = signature;
            moved[id] = true;
            for &member in &of {
                legs[member].cycle = signature;
            }
        }
    }
}

/// Each library's units, attributed as the analyzer attributes parts
/// (`PartFileKind.library`): a `part of 'uri'` file belongs to the
/// library its URI names when that file includes it (through a chain of
/// including parts), a `part of name` file to the first library by path
/// of that name that includes it; any other part is analyzed as a
/// library of its own (`kind.asLibrary`). A library's units are the
/// library file and the parts that belong to it, by path.
fn library_units(files: &[File], facts: &[Option<&Facts>], resolved: &[Resolved]) -> Vec<Vec<u32>> {
    let includes = |container: usize, part: usize| {
        resolved[container]
            .edges
            .iter()
            .any(|(edge, targets)| *edge == Edge::Part && targets.contains(&Target::File(part)))
    };
    let is_part = |at: usize| facts[at].is_some_and(|facts| facts.part);
    let mut owner: Vec<Option<usize>> = vec![None; files.len()];
    for part in (0..files.len()).filter(|&at| is_part(at)) {
        let facts_of = facts[part].expect("a part has facts");
        owner[part] = if facts_of.name.is_some() {
            (0..files.len())
                .filter(|&library| {
                    facts[library].is_some_and(|facts| !facts.part && facts.name == facts_of.name)
                        && includes(library, part)
                })
                .min_by(|&a, &b| files[a].path.as_os_str().cmp(files[b].path.as_os_str()))
        } else {
            // Walk the including containers up to a library.
            let mut current = part;
            let mut seen = vec![part];
            loop {
                let up: Vec<usize> = resolved[current]
                    .edges
                    .iter()
                    .filter(|(edge, _)| *edge == Edge::PartOf)
                    .flat_map(|(_, targets)| targets)
                    .filter_map(|target| match target {
                        Target::File(at) => Some(*at),
                        Target::Leaf(_) => None,
                    })
                    .collect();
                let [container] = up[..] else { break None };
                if !includes(container, current) || seen.contains(&container) {
                    break None;
                }
                if !is_part(container) {
                    break Some(container);
                }
                seen.push(container);
                current = container;
            }
        };
    }
    let mut parts: FxHashMap<usize, Vec<usize>> = FxHashMap::default();
    for (part, owner) in owner.iter().enumerate() {
        if let Some(library) = owner {
            parts.entry(*library).or_default().push(part);
        }
    }
    let unit = |at: usize| u32::try_from(at).expect("under 4G files");
    let mut out = Vec::new();
    for at in 0..files.len() {
        if facts[at].is_none() || owner[at].is_some() {
            continue;
        }
        let mut units = vec![unit(at)];
        let mut own = parts.remove(&at).unwrap_or_default();
        own.sort_by(|&a, &b| files[a].rel.cmp(&files[b].rel));
        units.extend(own.into_iter().map(unit));
        out.push(units);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sources a file's facts are computed by, under the workspace's
    /// `crates/`: the scanner, the parser and the language feature table
    /// (their test code aside), the source ranges and file table they
    /// compute with, and the signature. (The diagnostics crate is not
    /// one: the scanner reports every diagnostic it raises, and any
    /// diagnostic at all leaves a file without facts.)
    fn facts_sources() -> Vec<(String, Vec<u8>)> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("a source folder") {
                let path = entry.expect("an entry").path();
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("");
                if path.is_dir() {
                    if name != "tests" {
                        walk(&path, out);
                    }
                } else if !Path::new(name)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|stem| stem.ends_with("tests"))
                {
                    out.push(path);
                }
            }
        }
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let mut files = Vec::new();
        for dir in [
            "dartq-scanner/src",
            "dartq-parser/src",
            "dartq-language/src",
            "dartq-language/data",
        ] {
            walk(&crates.join(dir), &mut files);
        }
        for file in [
            "dartq-scanner/Cargo.toml",
            "dartq-parser/Cargo.toml",
            "dartq-language/Cargo.toml",
            "dartq-language/build.rs",
            "dartq-source/src/source_range.rs",
            "dartq-source/src/file_table.rs",
            "dartq-analyzer-host/src/libcache/signature.rs",
        ] {
            files.push(crates.join(file));
        }
        let mut sources: Vec<(String, Vec<u8>)> = files
            .iter()
            .map(|path| {
                let rel = path
                    .strip_prefix(&crates)
                    .expect("under crates/")
                    .to_string_lossy()
                    .replace('\\', "/");
                let bytes = std::fs::read(path).expect("a source file");
                // A checkout's line endings are not the code.
                let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
                (rel, text.into_bytes())
            })
            .collect();
        sources.sort();
        sources
    }

    /// The facts guard: the sources a file's facts are computed by hash to
    /// the digest pinned for the current [`FACTS_VERSION`]. A change to
    /// them must bump the version, so a table written by the old code is
    /// never read by the new one.
    #[test]
    fn facts_sources_are_pinned() {
        let mut hasher = blake3::Hasher::new();
        for (rel, bytes) in facts_sources() {
            add(&mut hasher, rel.as_bytes());
            add(&mut hasher, &bytes);
        }
        let digest = hex::encode(finish(&hasher));
        let versions: Vec<u32> = FACTS_SOURCES.iter().map(|&(version, _)| version).collect();
        assert!(
            versions.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "FACTS_SOURCES versions count up by one: {versions:?}"
        );
        assert_eq!(
            FACTS_SOURCES.last(),
            Some(&(FACTS_VERSION, digest.as_str())),
            "the code that computes a file's facts (the scanner, the parser, \
             the language feature table, libcache/signature.rs) changed under \
             FACTS_VERSION {FACTS_VERSION}: a facts table the old code wrote \
             must not be read by the new one. Bump FACTS_VERSION and append \
             ({next}, \"{digest}\") to FACTS_SOURCES.",
            next = FACTS_VERSION + 1,
        );
    }

    /// The facts table's encoding, pinned: a change to the layout of a
    /// known file (its identity, hash or facts) or to the content hash
    /// must bump [`FACTS_VERSION`] too, as a table the old layout wrote
    /// would decode into the new one otherwise.
    #[test]
    fn facts_table_encoding_is_pinned() {
        let mut table = Table::default();
        table.entries.insert(
            PathBuf::from("/w/lib/a.dart"),
            Known {
                identity: [1, 2, 3, 4, 5],
                hash: hash_of(b"library a;\n"),
                facts: Some((
                    Some((3, 5)),
                    super::super::signature::facts("import 'b.dart';\n", None),
                )),
            },
        );
        table.pinned.insert(
            PathBuf::from("/p/pubspec.yaml"),
            ([6; 5], hash_of(b"name: p\n")),
        );
        let bytes = bincode_next::serde::encode_to_vec(&table, bincode_next::config::standard())
            .expect("the table serializes");
        assert_eq!(
            hex::encode(bytes),
            "010d2f772f6c69622f612e6461727401020304055a245b8b9f861eea83047555fad8a5f50101030501a35716d8b5ebbb58f743e66f6e6fd810010006622e6461727400000000010f2f702f707562737065632e79616d6c0606060606fae229763a952b6da2b5285f578e833d",
            "the facts table's encoding changed: bump FACTS_VERSION (and append \
             its digest to FACTS_SOURCES), then re-pin this encoding"
        );
    }

    /// Another binary of the same facts version keeps the table's facts
    /// and drops only the package-config verdicts, which are its own.
    #[test]
    fn another_binary_keeps_the_facts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (root, base) = (dir.path().join("cache"), dir.path().join("base"));
        let mut table = Table::default();
        table.entries.insert(
            PathBuf::from("/w/a.dart"),
            Known {
                identity: [1; 5],
                hash: [2; 16],
                facts: None,
            },
        );
        table.verified.push([7; 16]);
        table.binary = "another dartq".to_owned();
        table.dirty = true;
        table.save(&root, &base);
        let opened = Table::open(&root, &base);
        assert_eq!(opened.entries.len(), 1, "the facts are kept");
        assert!(opened.verified.is_empty(), "the verdicts are not");
        assert_eq!(opened.binary, crate::binary_identity());
        assert!(opened.dirty, "saved again without them");
    }

    /// A facts table is read only under its own header — another format
    /// or facts version opens it empty, as does a table written before
    /// tables carried a header.
    #[test]
    fn a_facts_table_opens_under_its_own_header_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (root, base) = (dir.path().join("cache"), dir.path().join("base"));
        let mut table = Table {
            binary: crate::binary_identity(),
            ..Table::default()
        };
        table.verified.push([7; 16]);
        table.dirty = true;
        table.save_under(&root, &base, b"one\n");
        assert!(!table.dirty, "saved");
        assert_eq!(
            Table::open_under(&root, &base, b"one\n").verified,
            vec![[7; 16]]
        );
        assert!(
            Table::open_under(&root, &base, b"two\n")
                .verified
                .is_empty()
        );
        let bare = bincode_next::serde::encode_to_vec(&table, bincode_next::config::standard())
            .expect("the table serializes");
        std::fs::write(Table::path(&root, &base), bare).expect("a headerless table");
        assert!(Table::open(&root, &base).verified.is_empty());
        assert!(table_header().starts_with(FORMAT));
    }

    /// A pubspec path whose stat fails for another reason than its
    /// absence keys apart from an absent one: the validators throw there
    /// (the pubspec loses every diagnostic) where an absent asset draws
    /// `asset_does_not_exist`, so one entry must never answer for both.
    /// The asset sits two folders below a folder that is first absent,
    /// then present and closed: both fail the asset's stat and its
    /// folder's, and only the failure's kind tells them apart.
    #[cfg(unix)]
    #[test]
    fn a_closed_folder_on_a_pubspec_path_keys_apart_from_an_absent_path() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let pubspec = dir.path().join("pubspec.yaml");
        let text = b"name: p\nflutter:\n  assets:\n    - closed/icons/a.png\n";
        std::fs::write(&pubspec, text).expect("pubspec");
        let legs = || {
            let mut out = Vec::new();
            pubspec_paths(&mut out, &pubspec, text).expect("legs");
            out
        };
        let absent = legs();

        let closed = dir.path().join("closed");
        std::fs::create_dir_all(closed.join("icons")).expect("folders");
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        let shut = std::fs::metadata(closed.join("icons/a.png"))
            .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
            .then(legs);
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        // A privileged user stats through any mode: nothing to compare.
        let Some(shut) = shut else { return };
        assert_ne!(absent, shut);
        std::fs::remove_dir_all(&closed).expect("remove");
        assert_eq!(legs(), absent, "gone again, the path keys as absent");
    }
}
