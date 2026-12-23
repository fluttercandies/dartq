//! The non-Dart files whose change parts the IDE's analysis server from
//! `dart analyze`.
//!
//! The walk records every file that may be an analyzer input (`crate::
//! snapshot`'s `recorded`), which a build directory fills with YAML and
//! `AndroidManifest.xml` copies nobody reads. A change of one counts here
//! when it changes what the server or `dart analyze` reads — the server's
//! own watcher reacts to it (`ContextManagerImpl._handleWatchEvent`), or
//! a fresh `dart analyze` would read it where the running server keeps
//! what it read:
//!
//! * `analysis_options.yaml`, `pubspec.yaml`, `.dart_tool/package_config.
//!   json` and Blaze's `BUILD` anywhere: the server rebuilds its contexts
//!   (`isAnalysisOptionsYaml`, `isPubspecYaml`, `isPackageConfigJson`,
//!   `isBlazeBuild`).
//! * Data-driven fix files (`isFixDataYaml`: named `fix_data.yaml`, or a
//!   `.yaml` below a `fix_data` folder): the server re-analyzes them.
//! * Every file of an options file's include chain, under any name and
//!   under both spellings — the one the chain gives and the one its
//!   symbolic links resolve to, which the walk records and the watcher
//!   reports below a followed link: the server read the chain when it
//!   built its contexts and is not told when an included file changes.
//!   A file whose resolved spelling lies outside the walked folders, the
//!   pub cache and the SDK is one no one would see change.
//! * The paths pubspec validation asks about ([`crate::pubspec_paths`]):
//!   assets, path dependencies, screenshots, workspace members. The
//!   server validated the pubspec when it built its contexts and does so
//!   again only when the pubspec changes; whether those paths exist is
//!   probed on every check and compared with the baseline.
//! * `AndroidManifest.xml`, when an options chain mentions
//!   `chrome-os-manifest-checks`: only then does `ManifestValidator.
//!   validate` report anything.
//! * `pubspec_overrides.yaml` and `_embedder.yaml`: no 3.11–3.13 server
//!   reads the first for analysis, nor the second outside the SDK's own
//!   packages; both count anyway, being cheap to keep.
//!
//! A chain that cannot be followed (a file that does not parse, a
//! `package:` include the package config does not resolve) leaves the
//! narrowing unproven: every recorded non-Dart file counts.

use std::path::{Path, PathBuf};

use rustc_hash::FxHashSet as HashSet;

use crate::watch::Freshness;

#[derive(Default)]
pub(super) struct Inputs {
    files: Files,
    /// The paths pubspec validation reads, and what they showed at the
    /// baseline.
    reads: crate::pubspec_paths::Reads,
    seen: crate::pubspec_paths::Observed,
}

/// The non-Dart files that count.
#[derive(Default)]
pub(super) enum Files {
    /// The include chains' files, and whether a chain enables the
    /// manifest checks.
    Known {
        chains: HashSet<PathBuf>,
        manifests: bool,
    },
    /// The chains could not be followed: every recorded file counts.
    #[default]
    Unknown,
}

const OPTIONS: &str = "analysis_options.yaml";
const MANIFEST_CHECKS: &str = "chrome-os-manifest-checks";

impl Inputs {
    /// The inputs of the workspace `freshness` walked: the chains of every
    /// options file it records, and the reads of its pubspecs. `Err`
    /// names an included file outside what the walk watches and outside
    /// the pub cache and the SDK — whose change no one would see — or a
    /// pubspec whose validation's reads are unknown.
    pub(super) fn of(freshness: &Freshness) -> Result<Self, String> {
        let reads = crate::pubspec_paths::Reads::of(freshness.snapshot());
        let seen = reads.observe();
        if let Some(pubspec) = &seen.unparsed {
            return Err(format!(
                "{} does not parse: the paths its validation reads are unknown",
                pubspec.display()
            ));
        }
        Ok(Self {
            files: Files::of(freshness)?,
            reads,
            seen,
        })
    }

    /// Whether a change of the recorded non-Dart file `path` changes what
    /// the server or `dart analyze` reads.
    pub(super) fn contains(&self, path: &Path) -> bool {
        self.files.contains(path)
    }

    /// The first path pubspec validation reads that shows other than it
    /// did at the baseline.
    pub(super) fn read_moved(&self) -> Option<PathBuf> {
        let now = self.reads.observe();
        if now == self.seen {
            return None;
        }
        let (now, then) = (&now.seen, &self.seen.seen);
        let moved = now
            .iter()
            .zip(then)
            .find(|(now, then)| now != then)
            .map(|(now, _)| now)
            .or_else(|| now.get(then.len()).or_else(|| then.get(now.len())))
            .expect("two different lists differ at an index one of them holds");
        Some(moved.0.clone())
    }

    /// Inputs of the given chains and no pubspec reads.
    #[cfg(test)]
    pub(super) fn known(chains: HashSet<PathBuf>, manifests: bool) -> Self {
        Self {
            files: Files::Known { chains, manifests },
            ..Self::default()
        }
    }
}

impl Files {
    fn of(freshness: &Freshness) -> Result<Self, String> {
        let plan = freshness.plan();
        let fixed = crate::snapshot::local_filter(plan.sdk_home());
        let mut options: Vec<&Path> = freshness
            .snapshot()
            .entries()
            .map(|(path, _)| path)
            .chain(plan.configs.iter().map(PathBuf::as_path))
            .filter(|path| path.file_name().is_some_and(|name| name == OPTIONS))
            .collect();
        options.sort();
        options.dedup();
        let mut chains = HashSet::default();
        let mut manifests = false;
        for file in options {
            let Ok(chain) = crate::sidecar::admit::include_chain(file) else {
                return Ok(Self::Unknown);
            };
            for (file, map) in chain {
                // The walk spells a file reached through a link under its
                // target, and the watcher reports it there.
                let real = resolved(&file);
                let watched = plan.configs.contains(&file)
                    || (crate::snapshot::recorded(&file)
                        && plan.walked.iter().any(|root| real.starts_with(root)));
                if !watched && fixed(&file) && fixed(&real) {
                    return Err(format!(
                        "the options include {} lies outside the workspace dartq watches",
                        file.display()
                    ));
                }
                manifests |= map.is_some_and(|map| mentions(&serde_yaml::Value::Mapping(map)));
                chains.insert(real);
                chains.insert(file);
            }
        }
        Ok(Self::Known { chains, manifests })
    }

    fn contains(&self, path: &Path) -> bool {
        let Self::Known { chains, manifests } = self else {
            return true;
        };
        let name = path.file_name().and_then(|name| name.to_str());
        let yaml = path.extension().is_some_and(|ext| ext == "yaml");
        matches!(
            name,
            Some(
                OPTIONS
                    | "pubspec.yaml"
                    | "BUILD"
                    | "fix_data.yaml"
                    | "pubspec_overrides.yaml"
                    | "_embedder.yaml"
            )
        ) || (name == Some("package_config.json")
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|dir| dir == ".dart_tool"))
            || (yaml && path.components().any(|part| part.as_os_str() == "fix_data"))
            || chains.contains(path)
            || (*manifests && name == Some("AndroidManifest.xml"))
    }
}

/// `path` with its symbolic links resolved: the nearest existing
/// ancestor canonicalized, the rest joined on.
fn resolved(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut dir = path;
    loop {
        if let Ok(real) = std::fs::canonicalize(dir) {
            return rest.iter().rev().fold(real, |real, part| real.join(part));
        }
        match (dir.file_name(), dir.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                dir = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Whether `value` holds the manifest checks' key or value anywhere.
fn mentions(value: &serde_yaml::Value) -> bool {
    use serde_yaml::Value;
    match value {
        Value::String(text) => text == MANIFEST_CHECKS,
        Value::Sequence(items) => items.iter().any(mentions),
        Value::Mapping(map) => map
            .iter()
            .any(|(key, value)| mentions(key) || mentions(value)),
        Value::Tagged(tagged) => mentions(&tagged.value),
        Value::Null | Value::Bool(_) | Value::Number(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(root: &Path) -> Result<Inputs, String> {
        let roots = [root.to_path_buf()];
        let mut freshness = Freshness::new(&roots, None, Path::new("/nonexistent-sdk"));
        let _ = freshness.check(&roots);
        Inputs::of(&freshness)
    }

    /// Build output's YAML and manifests are no inputs; the files the
    /// server reacts to, the include chain and — once a chain enables the
    /// manifest checks — manifests are.
    #[test]
    fn only_what_the_server_reads_counts() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        };
        write("pubspec.yaml", "name: w\n");
        write("analysis_options.yaml", "include: lints/house.yaml\n");
        write("lints/house.yaml", "linter:\n  rules: [avoid_print]\n");
        write("build/app/intermediates/AndroidManifest.xml", "<manifest/>");
        write("build/app/out.yaml", "a: 1\n");
        let known = inputs(&root).expect("watched");
        assert!(matches!(
            known.files,
            Files::Known {
                manifests: false,
                ..
            }
        ));
        for input in [
            "pubspec.yaml",
            "analysis_options.yaml",
            "lints/house.yaml",
            "sub/analysis_options.yaml",
            "sub/.dart_tool/package_config.json",
            "BUILD",
            "lib/fix_data.yaml",
            "lib/fix_data/rename.yaml",
        ] {
            assert!(known.contains(&root.join(input)), "{input}");
        }
        for inert in [
            "build/app/out.yaml",
            "build/app/intermediates/AndroidManifest.xml",
            "android/app/src/main/AndroidManifest.xml",
            "build/package_config.json",
            "lib/fix_data/notes.yml",
            "l10n.yaml",
        ] {
            assert!(!known.contains(&root.join(inert)), "{inert}");
        }

        // A chain that enables the manifest checks makes manifests count.
        write(
            "lints/house.yaml",
            "analyzer:\n  optional-checks:\n    chrome-os-manifest-checks: true\n",
        );
        let checked = inputs(&root).expect("watched");
        assert!(checked.contains(&root.join("android/app/src/main/AndroidManifest.xml")));
        assert!(!checked.contains(&root.join("build/app/out.yaml")));

        // A missing include is in the chain: its appearance counts.
        write("analysis_options.yaml", "include: lints/later.yaml\n");
        assert!(
            inputs(&root)
                .expect("watched")
                .contains(&root.join("lints/later.yaml"))
        );

        // A chain that does not parse proves nothing narrower.
        write("analysis_options.yaml", "include: [\n");
        let unknown = inputs(&root).expect("unknown");
        assert!(matches!(unknown.files, Files::Unknown));
        assert!(unknown.contains(&root.join("build/app/out.yaml")));
    }

    /// An include reached through a link to a folder counts under the
    /// spelling its link resolves to — the one the walk records and the
    /// watcher reports — beside the chain's own; one whose target lies
    /// outside the walked folders is a change no one would see.
    #[cfg(unix)]
    #[test]
    fn a_linked_include_counts_where_it_resolves() {
        let tmp = tempfile::tempdir().expect("tmp");
        let base = std::fs::canonicalize(tmp.path()).expect("real");
        let root = base.join("w");
        let write = |path: &Path, text: &str| {
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        };
        write(&root.join("pubspec.yaml"), "name: w\n");
        write(&root.join("cfg_real/lints.yaml"), "linter: {}\n");
        std::os::unix::fs::symlink("cfg_real", root.join("shared")).expect("link");
        write(
            &root.join("analysis_options.yaml"),
            "include: shared/lints.yaml\n",
        );
        let known = inputs(&root).expect("watched");
        assert!(known.contains(&root.join("cfg_real/lints.yaml")));
        assert!(known.contains(&root.join("shared/lints.yaml")));

        write(&base.join("outside_cfg/lints.yaml"), "linter: {}\n");
        std::fs::remove_file(root.join("shared")).expect("unlink");
        std::os::unix::fs::symlink(base.join("outside_cfg"), root.join("shared")).expect("link");
        let error = inputs(&root).err().expect("refused");
        assert!(
            error.contains("outside the workspace dartq watches"),
            "{error}"
        );
    }

    /// A path pubspec validation reads that appears or vanishes moves the
    /// inputs, naming it; a pubspec whose reads are unknown refuses.
    #[test]
    fn a_pubspec_read_that_moves_is_named() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        std::fs::write(
            root.join("pubspec.yaml"),
            "name: w\nflutter:\n  assets:\n    - assets/a.png\n",
        )
        .expect("pubspec");
        std::fs::create_dir_all(root.join("assets")).expect("dir");
        std::fs::write(root.join("assets/a.png"), "png").expect("asset");
        let known = inputs(&root).expect("known");
        assert_eq!(known.read_moved(), None);
        std::fs::write(root.join("assets/a.png"), "a new png").expect("rewrite");
        assert_eq!(known.read_moved(), None, "a write moves no read");
        std::fs::remove_file(root.join("assets/a.png")).expect("rm");
        assert_eq!(known.read_moved(), Some(root.join("assets/a.png")));

        std::fs::write(root.join("pubspec.yaml"), "name: w\nflutter: {assets: [\n")
            .expect("broken");
        let error = inputs(&root).err().expect("refused");
        assert!(error.contains("does not parse"), "{error}");
    }

    /// An asset only a resolution variant holds: files added beside it
    /// keep the session; the variant vanishing moves the inputs.
    #[test]
    fn only_a_variant_asset_moves_the_inputs() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        std::fs::write(
            root.join("pubspec.yaml"),
            "name: w\nflutter:\n  assets:\n    - img/b.png\n",
        )
        .expect("pubspec");
        std::fs::create_dir_all(root.join("img/2.0x")).expect("dir");
        std::fs::write(root.join("img/2.0x/b.png"), "png").expect("variant");
        let known = inputs(&root).expect("known");
        assert_eq!(known.read_moved(), None);
        std::fs::write(root.join("img/c.png"), "png").expect("beside");
        std::fs::write(root.join("img/2.0x/c.png"), "png").expect("beside the variant");
        std::fs::write(root.join("notes.txt"), "-").expect("in the root");
        assert_eq!(known.read_moved(), None, "files beside the asset");
        std::fs::remove_file(root.join("img/2.0x/b.png")).expect("rm");
        assert_eq!(known.read_moved(), Some(root.join("img/2.0x/b.png")));
    }

    /// An include outside the walked folders, the pub cache and the SDK
    /// is a change no one would see.
    #[test]
    fn an_unwatched_include_refuses() {
        let tmp = tempfile::tempdir().expect("tmp");
        let base = std::fs::canonicalize(tmp.path()).expect("real");
        let root = base.join("w");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(root.join("pubspec.yaml"), "name: w\n").expect("pubspec");
        std::fs::write(base.join("shared.yaml"), "linter: {}\n").expect("shared");
        std::fs::write(
            root.join("analysis_options.yaml"),
            "include: ../shared.yaml\n",
        )
        .expect("options");
        let error = inputs(&root).err().expect("refused");
        assert!(error.contains("shared.yaml"), "{error}");
    }
}
