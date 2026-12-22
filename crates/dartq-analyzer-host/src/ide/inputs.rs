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
//! * Every file of an options file's include chain, under any name: the
//!   server read the chain when it built its contexts and is not told
//!   when an included file changes.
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
pub(super) enum Inputs {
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
    /// options file it records. `Err` names an included file outside
    /// what the walk watches and outside the pub cache and the SDK —
    /// whose change no one would see.
    pub(super) fn of(freshness: &Freshness) -> Result<Self, String> {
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
                let watched = plan.configs.contains(&file)
                    || (crate::snapshot::recorded(&file)
                        && plan.walked.iter().any(|root| file.starts_with(root)));
                if !watched && fixed(&file) {
                    return Err(format!(
                        "the options include {} lies outside the workspace dartq watches",
                        file.display()
                    ));
                }
                manifests |= map.is_some_and(|map| mentions(&serde_yaml::Value::Mapping(map)));
                chains.insert(file);
            }
        }
        Ok(Self::Known { chains, manifests })
    }

    /// Whether a change of the recorded non-Dart file `path` changes what
    /// the server or `dart analyze` reads.
    pub(super) fn contains(&self, path: &Path) -> bool {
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
            known,
            Inputs::Known {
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
        assert!(matches!(unknown, Inputs::Unknown));
        assert!(unknown.contains(&root.join("build/app/out.yaml")));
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
