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

/// The inputs file's format, written by the host (`_DartqInputs._write`).
/// 2: a failed stat other than absence fingerprints as `e`, no longer `n`.
const VERSION: u64 = 2;

#[derive(Deserialize)]
struct Recorded {
    version: u64,
    inputs: BTreeMap<PathBuf, String>,
}

/// The inputs `dir`'s hosts recorded, with their fingerprints: empty
/// when there is no file (nothing recorded yet), `None` when the file
/// does not parse or is of another format — its fingerprints do not
/// compare with this one's, so nothing it pins holds.
fn recorded(dir: &Path) -> Option<Vec<(PathBuf, String)>> {
    let bytes = match std::fs::read(dir.join(FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    serde_json::from_slice::<Recorded>(&bytes)
        .ok()
        .filter(|recorded| recorded.version == VERSION)
        .map(|recorded| recorded.inputs.into_iter().collect())
}

/// What a reader can observe at `path` — the host's `_fingerprint`, the
/// same function: 16 hex digits of FNV-1a 64 over a tag and a payload,
/// `f` + the content, `d` + the wrapping sum of each entry's hash (its
/// name, a zero byte, `f`/`d`/`l`), `n` for nothing there, `e` for a
/// stat that failed otherwise (a folder on the way closed, a link loop,
/// a file on the way: a reader's error differs from absence's), `u` for
/// unreadable, `o` for anything else.
pub(crate) fn fingerprint(path: &Path) -> String {
    let hash = match std::fs::metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => fnv(b"n", FNV_BASIS),
        Err(_) => fnv(b"e", FNV_BASIS),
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
/// The two agree exactly while no input moved; a file that does not parse or is of another format digests apart
/// for the two, so no answer pinned to it ever holds.
pub(crate) fn digest(dir: &Path, now: bool) -> String {
    let Some(inputs) = recorded(dir) else {
        return if now { "unread" } else { "unrecorded" }.to_owned();
    };
    let mut hasher = blake3::Hasher::new();
    for (path, recorded) in inputs {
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
    inputs: Option<Vec<(PathBuf, String)>>,
}

impl Watch {
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            stat: None,
            inputs: Some(Vec::new()),
        }
    }

    /// Whether an input no longer reads as the host recorded it; always
    /// so over a file that does not parse or is of another format.
    pub(crate) fn moved(&mut self) -> bool {
        let stat = crate::snapshot::stat(&self.dir.join(FILE));
        if stat != self.stat {
            self.inputs = recorded(&self.dir);
            self.stat = stat;
        }
        self.inputs.as_ref().is_none_or(|inputs| {
            inputs
                .iter()
                .any(|(path, recorded)| fingerprint(path) != *recorded)
        })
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

    /// Paths whose stat fails, each way a reader can tell apart: absent,
    /// behind a closed folder, behind a file, a link loop, a dangling
    /// link — with an absent file, a file and a directory. `None` for a
    /// privileged user, who stats through any mode.
    #[cfg(unix)]
    fn failing(root: &Path) -> Option<Vec<PathBuf>> {
        use std::os::unix::fs::PermissionsExt;

        let closed = root.join("closed");
        std::fs::create_dir_all(closed.join("icons")).expect("mkdir");
        std::fs::write(closed.join("icons/a.png"), "a").expect("write");
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        if std::fs::metadata(closed.join("icons/a.png")).is_ok() {
            std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
            return None;
        }
        std::fs::write(root.join("plain"), "p").expect("write");
        std::os::unix::fs::symlink(root.join("loop"), root.join("loop")).expect("link");
        std::os::unix::fs::symlink(root.join("gone"), root.join("dangling")).expect("link");
        std::fs::create_dir(root.join("dir")).expect("mkdir");
        Some(
            [
                "absent",
                "closed/icons/a.png",
                "plain/x",
                "loop",
                "dangling",
                "plain",
                "dir",
            ]
            .iter()
            .map(|name| root.join(name))
            .collect(),
        )
    }

    #[cfg(unix)]
    fn reopen(root: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root.join("closed"), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
    }

    /// Absence and any other failed stat fingerprint apart: a plugin
    /// reading behind a closed folder gets another error than one reading
    /// an absent file, so one recorded input must not pin both.
    #[cfg(unix)]
    #[test]
    fn a_failed_stat_fingerprints_apart_from_absence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let Some(paths) = failing(root) else { return };
        let absent = format!("{:016x}", fnv(b"n", FNV_BASIS));
        let failed = format!("{:016x}", fnv(b"e", FNV_BASIS));
        let prints: Vec<String> = paths[..5].iter().map(|path| fingerprint(path)).collect();
        reopen(root);
        assert_eq!(
            prints,
            [&absent, &failed, &failed, &failed, &absent].map(String::as_str)
        );
    }

    /// The host's `_fingerprint` is this one, path by path — the host's
    /// own recorder source, run by the Dart VM. Skipped without a `dart`.
    #[cfg(unix)]
    #[test]
    fn the_hosts_fingerprint_is_this_one() {
        let Some(dart) = dartq_toolchain::find_dart(None) else {
            eprintln!("skipped: no dart");
            return;
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("tree");
        std::fs::create_dir(&root).expect("mkdir");
        let Some(paths) = failing(&root) else { return };
        // The recorder runs over package:analyzer's path context; the
        // probe stands in for it with the two members the fingerprint
        // uses.
        let recorder = super::super::build::inputs_tail().replace(
            "dartq_physical.PhysicalResourceProvider.INSTANCE.pathContext",
            "_Paths()",
        );
        let script = dir.path().join("probe.dart");
        let text = format!(
            "import 'dart:convert' as dartq_convert;\n\
             import 'dart:io' as dartq_io;\n\
             import 'dart:math' as dartq_math;\n\
             class _Paths {{\n\
               String basename(String path) => path.substring(path.lastIndexOf('/') + 1);\n\
               String normalize(String path) => path;\n\
               String absolute(String path) => path;\n\
               bool isWithin(String parent, String child) => child.startsWith('$parent/');\n\
               String join(String a, String b) => '$a/$b';\n\
               String dirname(String path) => path.substring(0, path.lastIndexOf('/'));\n\
             }}\n\
             void main(List<String> paths) {{\n\
               var inputs = _DartqInputs();\n\
               for (var path in paths) print(inputs._fingerprint(path));\n\
             }}\n\
             {recorder}"
        );
        std::fs::write(&script, text).expect("write");
        let out = std::process::Command::new(&dart)
            .arg("run")
            .arg(&script)
            .args(&paths)
            .output()
            .expect("dart");
        let mine: Vec<String> = paths.iter().map(|path| fingerprint(path)).collect();
        reopen(&root);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let hosts: Vec<String> = String::from_utf8(out.stdout)
            .expect("utf-8")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(hosts, mine);
    }

    /// An inputs file of another format pins nothing: the live check
    /// reads it as moved and the two digests never agree.
    #[test]
    fn another_format_pins_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let json = serde_json::json!({"version": 1, "generation": "g", "inputs": {}});
        std::fs::write(root.join(FILE), json.to_string()).expect("write");
        assert!(Watch::new(root).moved());
        assert_ne!(digest(root, true), digest(root, false));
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
            let json = serde_json::json!({"version": VERSION, "generation": "g", "inputs": inputs});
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
