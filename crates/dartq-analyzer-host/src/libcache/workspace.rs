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

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use super::signature::{Edge, Facts};
use super::{Hash, Uncacheable, hash_of};
use crate::pinned::Pinned;
use crate::snapshot::{Snapshot, lexical};

/// The cache format; part of every key.
pub(crate) const FORMAT: &[u8] = b"dartq-library-cache-3";

/// One walked stamp: path, size, mtime, dev, ino.
pub(crate) type Stamps = Vec<(PathBuf, u64, u64, u64, u64, u64, u64)>;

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
pub(crate) struct Library {
    pub key: Hash,
    pub units: Vec<usize>,
}

/// A loaded tree.
pub(crate) struct Workspace {
    pub base: PathBuf,
    /// The served shape — the roots and the package override relative to
    /// the base: the pack the entries live in.
    pub shape: Hash,
    pub files: Vec<File>,
    /// The environment key every library key folds.
    pub env: Hash,
    /// The key of the non-Dart files' entry: the environment plus every
    /// Dart file's directive URIs (the pubspec validators read which
    /// packages the sources import).
    pub inputs_key: Hash,
    pub libraries: Vec<Library>,
    /// The walk the load read under.
    pub stamps: Stamps,
    /// Every walked and pinned file's path and identity (ctime
    /// included), and the load's inputs: two loads with one proof read
    /// a tree no write touched in between.
    pub proof: Hash,
    /// The pinned inputs' identities alone.
    pub pinned: Hash,
    /// The pinned inputs' content key.
    pinned_key: Hash,
    external: External,
    /// The import targets the load found missing.
    missing: Vec<PathBuf>,
    /// Whether the load was [`Workspace::remembered`].
    pub remembered: bool,
}

/// A load's result, kept for the next load of the same tree
/// ([`Workspace::remembered`]): per file (in snapshot order) the content
/// hash and whether it is a Dart file, and the keys.
#[derive(Serialize, Deserialize)]
struct Memo {
    /// [`digest`] of the inputs and the snapshot.
    digest: Hash,
    env: Hash,
    /// The pinned inputs' content key, valid while the digest holds.
    pinned: Hash,
    missing: Vec<PathBuf>,
    files: Vec<(Hash, bool)>,
    inputs_key: Hash,
    libraries: Vec<(Hash, Vec<u32>)>,
}

impl Memo {
    fn path(root: &Path, base: &Path, shape: &Hash) -> PathBuf {
        let name = hex::encode(super::hash_of(base.as_os_str().as_encoded_bytes()));
        root.join("facts")
            .join(format!("{name}-{}.memo", hex::encode(shape)))
    }
}

/// What a memo is valid for: this dartq, the load's inputs, the pinned
/// locations, and every walked and pinned file's path and identity.
fn digest(inputs: &Inputs<'_>, snapshot: &Snapshot) -> Hash {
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
    // One update over every entry's legs, hashed on every core.
    let mut legs = Vec::with_capacity(snapshot.len() * 128);
    for (path, stat) in snapshot.entries() {
        crate::put(&mut legs, path.as_os_str().as_encoded_bytes());
        for leg in stat.identity() {
            legs.extend_from_slice(&leg.to_le_bytes());
        }
    }
    hasher.update_rayon(&legs);
    inputs.pinned.fold(&mut hasher);
    finish(&hasher)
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
    /// The table the cache at `root` keeps for `base`, empty when there
    /// is none or another dartq wrote it ([`table_header`]).
    pub(crate) fn open(root: &Path, base: &Path) -> Self {
        Self::open_under(root, base, &table_header())
    }

    fn open_under(root: &Path, base: &Path, header: &[u8]) -> Self {
        std::fs::read(Self::path(root, base))
            .ok()
            .and_then(|bytes| {
                let body = bytes.strip_prefix(header)?;
                bincode_next::serde::decode_from_slice(body, bincode_next::config::standard()).ok()
            })
            .map(|(table, _)| table)
            .unwrap_or_default()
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

    fn path(root: &Path, base: &Path) -> PathBuf {
        let name = hex::encode(super::hash_of(base.as_os_str().as_encoded_bytes()));
        root.join("facts").join(format!("{name}.bin"))
    }

    /// The content key of `pinned`: every file's path and content hash.
    /// A file is read only when the table does not know it under the
    /// identity the walk recorded; a read file must still carry that
    /// identity after the read.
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
        let hashes: Vec<Hash> = entries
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
            .collect::<Result<_, _>>()?;
        let mut hasher = blake3::Hasher::new();
        pinned.fold_reads(&mut hasher);
        for (&(path, identity), hash) in entries.iter().zip(&hashes) {
            add(&mut hasher, path.as_os_str().as_encoded_bytes());
            add(&mut hasher, hash);
            if self.pinned.get(path) != Some(&(identity, *hash)) {
                self.pinned.insert(path.to_path_buf(), (identity, *hash));
                self.dirty = true;
            }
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

/// The facts table's first bytes: the cache format, the version and the
/// binary of the dartq that computed its facts — another scanner or
/// parser may read a file's directives otherwise, so a table any other
/// dartq wrote is not read (and is replaced at the next save).
fn table_header() -> Vec<u8> {
    format!(
        "{}\n{}\n{}\n",
        String::from_utf8_lossy(FORMAT),
        env!("CARGO_PKG_VERSION"),
        crate::binary_identity()
    )
    .into_bytes()
}

/// A file's identity: size, mtime, ctime (ns), dev, ino.
fn identity(path: &Path) -> Option<[u64; 5]> {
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
        let stamps = snapshot.stamps();
        let identities = snapshot.identities();
        let configs = Configs::read(&stamps, inputs.packages)?;
        let seen: Vec<(Known, Option<Vec<u8>>)> = stamps
            .par_iter()
            .zip(&identities)
            .map(|((path, ..), &before)| {
                let dart = path.extension().is_some_and(|ext| ext == "dart");
                let version = dart.then(|| configs.version(path)).flatten();
                if dart
                    && let Some(known) = table.entries.get(path)
                    && known.identity == before
                    && known.facts.as_ref().is_some_and(|(at, _)| *at == version)
                {
                    return Ok((known.clone(), None));
                }
                let bytes =
                    std::fs::read(path).map_err(|_| Uncacheable::new("an unreadable file"))?;
                if identity(path) != Some(before) {
                    return Err(Uncacheable::new(format!(
                        "{} moved under the read",
                        path.display()
                    )));
                }
                let facts = dart.then(|| {
                    let parsed = std::str::from_utf8(&bytes).ok().and_then(|source| {
                        super::signature::facts(
                            source,
                            version.map(|(major, minor)| {
                                dartq_language::LanguageVersion::new(major, minor)
                            }),
                        )
                    });
                    (version, parsed)
                });
                let known = Known {
                    identity: before,
                    hash: hash_of(&bytes),
                    facts,
                };
                Ok((known, (!dart).then_some(bytes)))
            })
            .collect::<Result<_, _>>()?;
        for ((path, ..), (known, _)) in stamps.iter().zip(&seen) {
            if known.facts.is_some()
                && table
                    .entries
                    .get(path)
                    .is_none_or(|old| old.identity != known.identity || old.facts != known.facts)
            {
                table.entries.insert(path.clone(), known.clone());
                table.dirty = true;
            }
        }
        let files: Vec<File> = stamps
            .iter()
            .zip(&seen)
            .map(|((path, ..), (known, _))| File {
                path: path.clone(),
                rel: relative(&base, path),
                hash: known.hash,
                dart: known.facts.is_some(),
            })
            .collect();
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
        let pinned = table.pinned_key(inputs.pinned)?;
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
            index: &index,
            files: &files,
            configs: &configs,
            external: &external,
            pinned: inputs.pinned,
            missing: parking_lot::Mutex::new(Vec::new()),
        };
        let env = environment(inputs, &files, &read, &configs, &resolver, &pinned)?;
        // Each Dart file's resolved edges.
        let edges: Vec<Vec<(Edge, String, Vec<Target>)>> = files
            .par_iter()
            .zip(&facts)
            .map(|(file, facts)| {
                facts
                    .iter()
                    .flat_map(|facts| &facts.uris)
                    .map(|(edge, uri)| {
                        let targets = resolver.resolve(&file.path, uri).map_err(|why| {
                            Uncacheable::new(format!("{} ({uri} from {})", why.0, file.rel))
                        })?;
                        Ok((*edge, uri.clone(), targets))
                    })
                    .collect::<Result<Vec<_>, Uncacheable>>()
            })
            .collect::<Result<_, _>>()?;
        // Each Dart file's own leg: its API signature beside its edges.
        let own: Vec<Hash> = files
            .par_iter()
            .enumerate()
            .map(|(at, _)| {
                let Some(facts) = facts[at] else {
                    return [0; 16];
                };
                let mut hasher = blake3::Hasher::new();
                add(&mut hasher, &facts.api);
                for (edge, uri, targets) in &edges[at] {
                    add(&mut hasher, &[*edge as u8]);
                    add(&mut hasher, uri.as_bytes());
                    for target in targets {
                        add(&mut hasher, resolver.spell(target).as_bytes());
                    }
                }
                finish(&hasher)
            })
            .collect();
        let mut inputs_hasher = blake3::Hasher::new();
        add(&mut inputs_hasher, FORMAT);
        add(&mut inputs_hasher, &env);
        for (at, file) in files.iter().enumerate() {
            if facts[at].is_none() {
                continue;
            }
            add(&mut inputs_hasher, file.rel.as_bytes());
            for (_, uri, _) in &edges[at] {
                add(&mut inputs_hasher, uri.as_bytes());
            }
        }
        let inputs_key = finish(&inputs_hasher);
        let graph: Vec<Vec<usize>> = edges
            .iter()
            .map(|edges| {
                let mut out: Vec<usize> = edges
                    .iter()
                    .flat_map(|(_, _, targets)| targets)
                    .filter_map(|target| match target {
                        Target::File(at) => Some(*at),
                        Target::Leaf(_) => None,
                    })
                    .collect();
                out.sort_unstable();
                out.dedup();
                out
            })
            .collect();
        let dart: Vec<bool> = files.iter().map(|file| file.dart).collect();
        let cycle = cycle_signatures(&graph, &dart, &files, &own);
        let libraries = libraries(&files, &facts, &edges, &env, &cycle)?;
        let mut missing = resolver.missing.into_inner();
        missing.sort();
        missing.dedup();
        let shape = shape_of(inputs, &base);
        Ok(Self {
            base,
            shape,
            files,
            env,
            inputs_key,
            libraries,
            stamps,
            proof: digest(inputs, snapshot),
            pinned: pinned_digest(inputs.pinned),
            pinned_key: pinned,
            external,
            missing,
            remembered: false,
        })
    }

    /// The load [`Workspace::remember`] kept under the cache at `root`
    /// for this tree, while it holds: the same dartq, inputs and every
    /// walked file's identity (so the same content), the same
    /// environment key (recomputed — it reads beyond the walk), and every
    /// import target the load found missing still missing. Anything
    /// else is `None`, and the caller loads.
    pub(crate) fn remembered(
        root: &Path,
        inputs: &Inputs<'_>,
        snapshot: &Snapshot,
    ) -> Option<Self> {
        let base = inputs.base.to_path_buf();
        let shape = shape_of(inputs, &base);
        let bytes = std::fs::read(Memo::path(root, &base, &shape)).ok()?;
        let (memo, _): (Memo, usize) =
            bincode_next::serde::decode_from_slice(&bytes, bincode_next::config::standard())
                .ok()?;
        let proof = digest(inputs, snapshot);
        if memo.digest != proof || memo.files.len() != snapshot.len() {
            return None;
        }
        let stamps = snapshot.stamps();
        let files: Vec<File> = stamps
            .par_iter()
            .zip(&memo.files)
            .map(|((path, ..), &(hash, dart))| File {
                path: path.clone(),
                rel: relative(&base, path),
                hash,
                dart,
            })
            .collect();
        let configs = Configs::read(&stamps, inputs.packages).ok()?;
        let read: Vec<Vec<u8>> = files
            .par_iter()
            .map(|file| {
                if file.dart {
                    return Some(Vec::new());
                }
                let bytes = std::fs::read(&file.path).ok()?;
                (hash_of(&bytes) == file.hash).then_some(bytes)
            })
            .collect::<Option<_>>()?;
        let read: Vec<&[u8]> = read.iter().map(Vec::as_slice).collect();
        let index: FxHashMap<&Path, usize> = files
            .iter()
            .enumerate()
            .map(|(at, file)| (file.path.as_path(), at))
            .collect();
        let external = External::new(inputs.sdk_home);
        let resolver = Resolver {
            base: &base,
            index: &index,
            files: &files,
            configs: &configs,
            external: &external,
            pinned: inputs.pinned,
            missing: parking_lot::Mutex::new(Vec::new()),
        };
        let env = environment(inputs, &files, &read, &configs, &resolver, &memo.pinned).ok()?;
        if env != memo.env
            || memo
                .missing
                .iter()
                .any(|path| std::fs::symlink_metadata(path).is_ok())
        {
            return None;
        }
        let libraries = memo
            .libraries
            .into_iter()
            .map(|(key, units)| Library {
                key,
                units: units.into_iter().map(|unit| unit as usize).collect(),
            })
            .collect();
        drop(index);
        Some(Self {
            base,
            shape,
            files,
            env,
            inputs_key: memo.inputs_key,
            libraries,
            stamps,
            proof,
            pinned: pinned_digest(inputs.pinned),
            pinned_key: memo.pinned,
            external,
            missing: memo.missing,
            remembered: true,
        })
    }

    /// Keeps this load for [`Workspace::remembered`].
    pub(crate) fn remember(&self, root: &Path) {
        let memo = Memo {
            digest: self.proof,
            env: self.env,
            pinned: self.pinned_key,
            missing: self.missing.clone(),
            files: self
                .files
                .iter()
                .map(|file| (file.hash, file.dart))
                .collect(),
            inputs_key: self.inputs_key,
            libraries: self
                .libraries
                .iter()
                .map(|library| {
                    (
                        library.key,
                        library
                            .units
                            .iter()
                            .map(|&unit| u32::try_from(unit).expect("under 4G files"))
                            .collect(),
                    )
                })
                .collect(),
        };
        if let Ok(bytes) =
            bincode_next::serde::encode_to_vec(&memo, bincode_next::config::standard())
        {
            let _ = super::write(&Memo::path(root, &self.base, &self.shape), &bytes);
        }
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
    fn read(stamps: &Stamps, packages: Option<&Path>) -> Result<Self, Uncacheable> {
        let mut configs = stamps
            .iter()
            .filter(|(path, ..)| path.ends_with(".dart_tool/package_config.json"))
            .map(|(path, ..)| Config::read(path))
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
    index: &'a FxHashMap<&'a Path, usize>,
    files: &'a [File],
    configs: &'a Configs,
    external: &'a External,
    pinned: &'a Pinned,
    /// The targets found missing — beyond the walk, so a memo of the
    /// load re-checks each.
    missing: parking_lot::Mutex<Vec<PathBuf>>,
}

impl Resolver<'_> {
    /// Every target `uri` may name from `from`.
    fn resolve(&self, from: &Path, uri: &str) -> Result<Vec<Target>, Uncacheable> {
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
            return Ok(vec![self.classify(&lexical(&lib.join(path)))?]);
        }
        if uri.split('/').next().is_some_and(|head| head.contains(':')) {
            return Err(Uncacheable::new("a uri scheme"));
        }
        let dir = from.parent().expect("a file's directory");
        Ok(vec![self.classify(&lexical(&dir.join(uri)))?])
    }

    fn classify(&self, path: &Path) -> Result<Target, Uncacheable> {
        if let Some(&at) = self.index.get(path) {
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
        self.missing.lock().push(path.to_path_buf());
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
            if resolver.index.contains_key(target.as_path()) {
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

/// Each Dart file's cycle signature: Tarjan's strongly connected
/// components over the graph (iteratively — a deep import chain must not
/// overflow the stack), each component's signature folding its members'
/// own legs and the signatures of the components it reaches. Tarjan
/// emits a component after every component it reaches, so one pass in
/// emission order computes them all.
fn cycle_signatures(
    graph: &[Vec<usize>],
    dart: &[bool],
    files: &[File],
    own: &[Hash],
) -> Vec<Hash> {
    const UNSEEN: usize = usize::MAX;
    let n = graph.len();
    let mut index = vec![UNSEEN; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut component = vec![UNSEEN; n];
    let mut signatures: Vec<Hash> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut next = 0;
    for start in (0..n).filter(|&at| dart[at]) {
        if index[start] != UNSEEN {
            continue;
        }
        let mut frames: Vec<(usize, usize)> = vec![(start, 0)];
        index[start] = next;
        low[start] = next;
        next += 1;
        stack.push(start);
        on_stack[start] = true;
        while let Some(&mut (node, ref mut edge)) = frames.last_mut() {
            if let Some(&target) = graph[node].get(*edge) {
                *edge += 1;
                if index[target] == UNSEEN {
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
            let id = signatures.len();
            for &member in &members {
                component[member] = id;
            }
            let mut reached: Vec<Hash> = members
                .iter()
                .flat_map(|&member| &graph[member])
                .filter(|&&target| component[target] != id)
                .map(|&target| signatures[component[target]])
                .collect();
            reached.sort_unstable();
            reached.dedup();
            members.sort_by(|&a, &b| files[a].rel.cmp(&files[b].rel));
            let mut hasher = blake3::Hasher::new();
            add(&mut hasher, b"cycle");
            for &member in &members {
                add(&mut hasher, files[member].rel.as_bytes());
                add(&mut hasher, &own[member]);
            }
            for signature in &reached {
                add(&mut hasher, signature);
            }
            signatures.push(finish(&hasher));
        }
    }
    (0..n)
        .map(|at| {
            if component[at] == UNSEEN {
                [0; 16]
            } else {
                signatures[component[at]]
            }
        })
        .collect()
}

/// The libraries and their keys, attributed as the analyzer attributes
/// parts (`PartFileKind.library`): a `part of 'uri'` file belongs to the
/// library its URI names when that file includes it (through a chain of
/// including parts), a `part of name` file to the first library by path
/// of that name that includes it; any other part is analyzed as a
/// library of its own (`kind.asLibrary`). A library's units are the
/// library file and the parts that belong to it.
fn libraries(
    files: &[File],
    facts: &[Option<&Facts>],
    edges: &[Vec<(Edge, String, Vec<Target>)>],
    env: &Hash,
    cycle: &[Hash],
) -> Result<Vec<Library>, Uncacheable> {
    let includes = |container: usize, part: usize| {
        edges[container]
            .iter()
            .any(|(edge, _, targets)| *edge == Edge::Part && targets.contains(&Target::File(part)))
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
                let up: Vec<usize> = edges[current]
                    .iter()
                    .filter(|(edge, ..)| *edge == Edge::PartOf)
                    .flat_map(|(_, _, targets)| targets)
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
    let mut out = Vec::new();
    for (at, file) in files.iter().enumerate() {
        if facts[at].is_none() || owner[at].is_some() {
            continue;
        }
        let mut units = vec![at];
        let mut own = parts.remove(&at).unwrap_or_default();
        own.sort_by(|&a, &b| files[a].rel.cmp(&files[b].rel));
        units.extend(own);
        let mut hasher = blake3::Hasher::new();
        add(&mut hasher, FORMAT);
        add(&mut hasher, env);
        add(&mut hasher, file.rel.as_bytes());
        for &unit in &units {
            add(&mut hasher, files[unit].rel.as_bytes());
            add(&mut hasher, &files[unit].hash);
            // A unit's own cycle: a part's imports join the library's
            // dependencies through it.
            add(&mut hasher, &cycle[unit]);
        }
        out.push(Library {
            key: finish(&hasher),
            units,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A facts table is read only by the dartq that wrote it: under
    /// another header — another format, version or binary — it opens
    /// empty, as does one written before tables carried a header.
    #[test]
    fn a_facts_table_opens_under_its_own_header_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (root, base) = (dir.path().join("cache"), dir.path().join("base"));
        let mut table = Table::default();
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
