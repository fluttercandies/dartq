//! The plugin host's external inputs: the files and directories plugin
//! code reached through `dart:io`, which the patched host records in
//! `<artifact>/plugin-inputs.json` with a fingerprint each (as it first
//! saw them, before reading). Plugins keep what they read in statics, so
//! a moved input outdates the whole host process, not one library: the
//! sidecar restarts a live host whose inputs moved, and the answered-turn
//! record of a sidecar answer is pinned to its inputs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::snapshot::Stat;

/// The inputs file in an artifact directory.
const FILE: &str = "plugin-inputs.json";

#[derive(Deserialize)]
struct Recorded {
    inputs: BTreeMap<PathBuf, String>,
}

/// The inputs `dir`'s hosts recorded, with their fingerprints; empty
/// when there is no readable file (nothing recorded yet).
fn recorded(dir: &Path) -> Vec<(PathBuf, String)> {
    std::fs::read(dir.join(FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Recorded>(&bytes).ok())
        .map(|recorded| recorded.inputs.into_iter().collect())
        .unwrap_or_default()
}

/// What a reader can observe at `path` — the host's `_fingerprint`, the
/// same function: 16 hex digits of FNV-1a 64 over a tag and a payload,
/// `f` + the content, `d` + the wrapping sum of each entry's hash (its
/// name, a zero byte, `f`/`d`/`l`), `n` for nothing there, `u` for
/// unreadable, `o` for anything else.
pub(crate) fn fingerprint(path: &Path) -> String {
    let hash = match std::fs::metadata(path) {
        Err(_) => fnv(b"n", FNV_BASIS),
        Ok(meta) if meta.is_file() => match std::fs::read(path) {
            Ok(content) => fnv(&content, fnv(b"f", FNV_BASIS)),
            Err(_) => fnv(b"u", FNV_BASIS),
        },
        Ok(meta) if meta.is_dir() => match std::fs::read_dir(path) {
            Ok(entries) => {
                let sum = entries.flatten().fold(0u64, |sum, entry| {
                    let kind = match entry.file_type() {
                        Ok(kind) if kind.is_symlink() => b'l',
                        Ok(kind) if kind.is_dir() => b'd',
                        _ => b'f',
                    };
                    let mut bytes = entry
                        .file_name()
                        .to_string_lossy()
                        .into_owned()
                        .into_bytes();
                    bytes.extend([0, kind]);
                    sum.wrapping_add(fnv(&bytes, FNV_BASIS))
                });
                fnv(&sum.to_le_bytes(), fnv(b"d", FNV_BASIS))
            }
            Err(_) => fnv(b"u", FNV_BASIS),
        },
        Ok(_) => fnv(b"o", FNV_BASIS),
    };
    format!("{hash:016x}")
}

const FNV_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv(bytes: &[u8], basis: u64) -> u64 {
    bytes.iter().fold(basis, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The record-tag leg of `dir`'s inputs: a digest of each recorded path
/// with its fingerprint — as recorded (`now: false`, what a served answer
/// used) or as the tree reads now (`now: true`, what a probe would get).
/// The two agree exactly while no input moved.
pub(crate) fn digest(dir: &Path, now: bool) -> String {
    let mut hasher = blake3::Hasher::new();
    for (path, recorded) in recorded(dir) {
        let fingerprint = if now { fingerprint(&path) } else { recorded };
        crate::add(&mut hasher, path.as_os_str().as_encoded_bytes());
        crate::add(&mut hasher, fingerprint.as_bytes());
    }
    hex::encode(&hasher.finalize().as_bytes()[..8])
}

/// A live host's inputs, checked per request: the inputs file is re-read
/// when its stat moved (the host recorded more), then every input is
/// fingerprinted against its record.
pub(crate) struct Watch {
    dir: PathBuf,
    stat: Option<Stat>,
    inputs: Vec<(PathBuf, String)>,
}

impl Watch {
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            stat: None,
            inputs: Vec::new(),
        }
    }

    /// Whether an input no longer reads as the host recorded it.
    pub(crate) fn moved(&mut self) -> bool {
        let stat = crate::snapshot::stat(&self.dir.join(FILE));
        if stat != self.stat {
            self.inputs = recorded(&self.dir);
            self.stat = stat;
        }
        self.inputs
            .iter()
            .any(|(path, recorded)| fingerprint(path) != *recorded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fingerprint sees content, entries and their kinds, and absence
    /// — and nothing a reader cannot observe through the path (mtimes).
    #[test]
    fn fingerprints_follow_what_a_reader_sees() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let file = root.join("allowlist.yaml");
        assert_eq!(fingerprint(&file), format!("{:016x}", fnv(b"n", FNV_BASIS)));
        std::fs::write(&file, "a").expect("write");
        let a = fingerprint(&file);
        assert_eq!(a, format!("{:016x}", fnv(b"a", fnv(b"f", FNV_BASIS))));
        std::fs::write(&file, "a").expect("write");
        assert_eq!(a, fingerprint(&file), "a rewrite with the same bytes");
        std::fs::write(&file, "b").expect("write");
        assert_ne!(a, fingerprint(&file));

        let features = root.join("groups");
        std::fs::create_dir_all(features.join("inner")).expect("mkdir");
        let one = fingerprint(&features);
        std::fs::write(features.join("inner/x.dart"), "x").expect("write");
        assert_eq!(one, fingerprint(&features), "a grandchild is no entry");
        std::fs::create_dir_all(features.join("spot")).expect("mkdir");
        let two = fingerprint(&features);
        assert_ne!(one, two, "an entry appeared");
        std::fs::remove_dir(features.join("spot")).expect("rm");
        std::fs::write(features.join("spot"), "").expect("write");
        assert_ne!(two, fingerprint(&features), "the entry's kind");
    }

    /// The live check and the record digest: quiet while the inputs read
    /// as recorded, moved once one changes, and new records picked up.
    #[test]
    fn a_moved_input_shows_in_the_watch_and_the_digest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let input = root.join("allowlist.yaml");
        std::fs::write(&input, "a").expect("write");
        let mut watch = Watch::new(root);
        assert!(!watch.moved(), "nothing recorded");
        assert_eq!(digest(root, true), digest(root, false));
        let record = |paths: &[&Path]| {
            let inputs: BTreeMap<String, String> = paths
                .iter()
                .map(|path| (path.display().to_string(), fingerprint(path)))
                .collect();
            let json = serde_json::json!({"version": 1, "generation": "g", "inputs": inputs});
            std::fs::write(root.join(FILE), json.to_string()).expect("write");
        };
        record(&[&input]);
        assert!(!watch.moved());
        assert_eq!(digest(root, true), digest(root, false));
        std::fs::write(&input, "b").expect("write");
        assert!(watch.moved(), "the input changed");
        assert_ne!(digest(root, true), digest(root, false));
        record(&[&input]);
        assert!(!watch.moved(), "recorded again as it is");
        let other = root.join("third_party.dart");
        record(&[&input, &other]);
        std::fs::write(&other, "export 'package:x/x.dart';").expect("write");
        assert!(watch.moved(), "a newly recorded input that moved");
    }
}
