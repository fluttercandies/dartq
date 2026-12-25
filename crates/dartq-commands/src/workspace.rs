//! The workspace/SDK assembly behind every engine-backed face: SDK root
//! resolution, pub workspace resolution, the three pub faces, package
//! tables, and the engine context. The CLI shells and the daemon entry both
//! consume these — the daemon face takes the assembled [`EngineConfig`]
//! into `Session::new` (#328).

#![allow(clippy::semicolon_if_nothing_returned)]
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dartq_diagnostics::{CodeInfo, DARTQ_PACKAGE_CONFIG_MISSING, DARTQ_PACKAGE_CONFIG_OUT_OF_DATE};
use dartq_engine::semdiag;
use dartq_engine::{Engine, EngineConfig};
use dartq_package::PackageTable;
use dartq_pub::{
    DependencySpec, EnvSnapshot, Environment, Freshness, LanguageVersion, LockFile, PackageConfig,
    PackageConfigEntry, PubError, Pubspec, Resolution, ResolutionBaseline, ResolvedPackageGraph,
    StaleReason, WorkspaceLayout, build_graph, find_workspace_root, normalize,
};
use dartq_sdk::SdkSnapshot;
use thiserror::Error;

/// Why a workspace (or its SDK) cannot back an engine context: the CLI's
/// usage tier. The message body is the printed text (the caller prefixes
/// `error: `), byte-identical to the pre-extraction CLI messages.
#[derive(Debug, Error)]
#[error("{0}")]
pub struct WorkspaceError(pub String);

/// The one non-gating stale-config advisory of an assembly: the
/// `dartq/package_config_out_of_date` TOOL diagnostic, carrying every
/// concrete reason the resolution looks stale — the freshness report plus
/// the graph's membership findings. Output faces render it once per
/// invocation; it never gates the analysis (the oracle analyzes the config
/// as written, and so does dartq).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleConfigAdvisory {
    /// The concrete reasons, in report order.
    pub reasons: Vec<StaleReason>,
    /// The `package_config.json` the reasons name — the output faces' row
    /// anchor (canonical, the oracle path convention).
    pub config_path: PathBuf,
}

impl StaleConfigAdvisory {
    /// The diagnostic code, pinned to the reserved registry row
    /// (`dartq_diagnostics::code::DARTQ_PACKAGE_CONFIG_OUT_OF_DATE`).
    pub const CODE: &'static str = "dartq/package_config_out_of_date";

    /// One-line message for the output faces.
    #[must_use]
    pub fn message(&self) -> String {
        let reasons = self
            .reasons
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        format!("package_config.json is out of date; run `dart pub get` ({reasons})")
    }
}

/// The one non-gating workspace advisory of an assembly, riding the #732
/// output channel (one INFO TOOL row per invocation, never part of the
/// per-file set or the exit tier). The stale variant covers a config that
/// exists but looks stale; the missing variant covers degraded mode (#759):
/// no `package_config.json` found, the context opens on the oracle's
/// `BasicWorkspace` floor and every `package:` import stays unresolved — the
/// oracle analyzes, it does not refuse. A config that exists but cannot be
/// used rides NO advisory: the oracle's catch-all (upstream Dart SDK source,
/// pkg/analyzer/lib/src/context/packages.dart `parsePackageConfigJsonFile`)
/// turns any read/parse/validate failure into a silent `Packages.empty` —
/// zero rows for the config face under the (severity, code, file) gate
/// (#2427 probe evidence: truncated JSON, trailing commas, bad tokens,
/// invalid content, duplicate roots — only import-site rows, every time).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceAdvisory {
    /// The config as written looks stale
    /// (`dartq/package_config_out_of_date`).
    Stale(StaleConfigAdvisory),
    /// No config anywhere (`dartq/package_config_missing`); the payload is
    /// the path `dart pub get` would materialize — the row's anchor.
    MissingConfig(PathBuf),
}

impl WorkspaceAdvisory {
    /// The reserved registry row the advisory renders as.
    #[must_use]
    pub fn code(&self) -> CodeInfo {
        match self {
            Self::Stale(_) => DARTQ_PACKAGE_CONFIG_OUT_OF_DATE,
            Self::MissingConfig(_) => DARTQ_PACKAGE_CONFIG_MISSING,
        }
    }

    /// The row's file anchor: the config the advisory names — existing for
    /// the stale variant, prospective for the missing one.
    #[must_use]
    pub fn config_path(&self) -> &Path {
        match self {
            Self::Stale(advisory) => &advisory.config_path,
            Self::MissingConfig(config_path) => config_path,
        }
    }

    /// One-line message for the output faces.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Stale(advisory) => advisory.message(),
            // The row's FILE field already carries the path; the message
            // stays position-free.
            Self::MissingConfig(_) => "package_config.json not found; run `dart pub get` \
                 (analyzing with `package:` imports unresolved)"
                .to_string(),
        }
    }
}

/// The usage-tier workspace assembly shared by the engine-backed faces that
/// print no diagnostics (the query family and `impact`): SDK root
/// resolution, canonicalized package directory (printed paths are
/// symlink-resolved, the oracle convention), the three pub faces, package
/// tables, SDK snapshot, and the engine context. The semantic fold rides
/// the default diagnoser (#2618): the resolved member-access reference
/// rows it publishes fold into the library reference surface these faces
/// answer from, so disarming it would silently shrink `query
/// callers`/`references` and `rename` to the parser-level sites.
///
/// # Errors
///
/// [`WorkspaceError`] when the SDK, the package directory, or the pub
/// faces are unusable.
pub fn open_engine(dir: &Path, sdk: Option<&Path>) -> Result<(Engine, PathBuf), WorkspaceError> {
    let (config, dir, _) = engine_config_with_advisory(dir, sdk)?;
    let engine = Engine::new(config)
        .map_err(|error| WorkspaceError(format!("engine context unusable: {error}")))?;
    Ok((engine, dir))
}

/// [`open_engine`] plus the assembly's one workspace advisory (the #732
/// stale-config row, or its #759 missing-config sibling) — the shape the
/// diagnostics faces (`dartq analyze`) render before their output; the
/// faces that keep the bare [`open_engine`] stay advisory-free.
///
/// # Errors
///
/// [`WorkspaceError`] when the SDK, the package directory, or the pub
/// faces are unusable.
pub fn open_engine_with_advisory(
    dir: &Path,
    sdk: Option<&Path>,
) -> Result<(Engine, PathBuf, Option<WorkspaceAdvisory>), WorkspaceError> {
    open_engine_with_overrides(dir, sdk, &AnalyzeOverrides::default())
}

/// The analyze face's CLI overrides (#938): `--packages` and
/// `--enable-experiment`. Every field defaults to the undiscoverable-flag
/// posture — the plain assembly.
#[derive(Debug, Default, Clone)]
pub struct AnalyzeOverrides {
    /// The package resolution configuration file (`--packages PATH`): the
    /// resolution input in place of the workspace's
    /// `.dart_tool/package_config.json` (the official `packagesFile`), its
    /// directory the `rootUri` resolution base. A missing file is the
    /// usage-tier refusal the oracle ships (`The file doesn't exist: {path}`).
    pub packages: Option<PathBuf>,
    /// The CLI experiment flags (`--enable-experiment`, repeatable,
    /// comma-split): the context-level feature base every package file's
    /// feature set starts from; an options chain declaring its own
    /// `enable-experiment` section replaces it for that subtree (the
    /// official `_applyEnableExperiments` assignment). Unknown names are the
    /// usage error the dartdev CLI ships (`Unknown experiment(s): 'x'`,
    /// `no-` stripped before the known-feature test).
    pub experiments: Vec<String>,
}

/// [`open_engine_with_advisory`] with the analyze face's CLI overrides
/// (#938).
///
/// # Errors
///
/// [`WorkspaceError`] when the SDK, the package directory, the pub faces,
/// or an override value is unusable.
pub fn open_engine_with_overrides(
    dir: &Path,
    sdk: Option<&Path>,
    overrides: &AnalyzeOverrides,
) -> Result<(Engine, PathBuf, Option<WorkspaceAdvisory>), WorkspaceError> {
    let (config, dir, stale_advisory) = engine_config_with_overrides(dir, sdk, overrides)?;
    let engine = Engine::new(config)
        .map_err(|error| WorkspaceError(format!("engine context unusable: {error}")))?;
    Ok((engine, dir, stale_advisory))
}

/// The `no-`-stripped known-feature check the dartdev CLI runs before any
/// analysis (`Unknown experiment(s): 'a', 'b'`).
fn validate_experiments(experiments: &[String]) -> Result<(), WorkspaceError> {
    let unknown: Vec<String> = experiments
        .iter()
        .filter_map(|flag| {
            let name = flag.strip_prefix("no-").unwrap_or(flag);
            dartq_language::Feature::try_from(name)
                .is_err()
                .then(|| name.to_owned())
        })
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let listed = unknown
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(", ");
    Err(WorkspaceError(format!("Unknown experiment(s): {listed}")))
}

/// The assembled [`EngineConfig`] behind [`open_engine`], plus the
/// canonicalized package directory.
///
/// The directory is resolved through pub's workspace discovery first
/// ([`find_workspace_root`]): pointing at a workspace member analyzes the
/// root's artifacts over the full member set, and the root pubspec carries
/// its `pubspec_overrides.yaml`. A standalone package resolves to itself,
/// byte-identical to the pre-workspace assembly.
///
/// # Errors
///
/// [`WorkspaceError`] when the SDK, the package directory, or the pub
/// faces are unusable.
pub fn engine_config(
    dir: &Path,
    sdk: Option<&Path>,
) -> Result<(EngineConfig, PathBuf), WorkspaceError> {
    engine_config_with_advisory(dir, sdk).map(|(config, dir, _)| (config, dir))
}

/// [`engine_config`] plus the assembly's one workspace advisory (see
/// [`open_engine_with_advisory`]) — the daemon shell's assembly shape: the
/// advisory travels into the daemon session as the session diagnostic
/// channel's one startup push.
///
/// # Errors
///
/// [`WorkspaceError`] when the SDK, the package directory, or the pub
/// faces are unusable.
pub fn engine_config_with_advisory(
    dir: &Path,
    sdk: Option<&Path>,
) -> Result<(EngineConfig, PathBuf, Option<WorkspaceAdvisory>), WorkspaceError> {
    engine_config_with_overrides(dir, sdk, &AnalyzeOverrides::default())
}

/// The config-assembly phase clocks the analyze face's `--metrics-json`
/// split reports (`sdk_ms`): monotonic wall-clock of the SDK snapshot
/// loads — the plain `SdkSnapshot::load` plus the embedder-table reload
/// when the resolution carries one, summed. Everything else the assembly
/// does (pub resolution, package-config reads, the embedder locator walk)
/// stays in the caller's assembly window.
#[derive(Debug, Default)]
pub struct AssemblyPhases {
    /// Both `SdkSnapshot::load` calls, summed.
    pub sdk: Duration,
}

/// [`engine_config_with_advisory`] with the analyze face's CLI overrides
/// (#938).
///
/// # Errors
///
/// [`WorkspaceError`] when the SDK, the package directory, the pub faces,
/// or an override value is unusable.
pub fn engine_config_with_overrides(
    dir: &Path,
    sdk: Option<&Path>,
    overrides: &AnalyzeOverrides,
) -> Result<(EngineConfig, PathBuf, Option<WorkspaceAdvisory>), WorkspaceError> {
    engine_config_with_overrides_phased(dir, sdk, overrides)
        .map(|(config, dir, advisory, _phases)| (config, dir, advisory))
}

/// Why the SDK root could not be resolved — the two tiers the callers
/// distinguish: a root the invocation named that is not a usable SDK (the
/// oracle's usage tier, the message names the path), and nothing named
/// anywhere (the navigation text).
#[derive(Debug, Error)]
pub enum ResolveSdkError {
    /// A root the invocation named — the `--sdk` flag, `$DART_SDK`, or the
    /// `dartq.yaml` `sdk:` locator — holds no usable SDK.
    #[error("Invalid Dart SDK path: {}", .0.display())]
    Named(PathBuf),
    /// The `dartq.yaml` step failed: the config exists but cannot be read
    /// or its `sdk:` locator is unusable; the message is the config tier's
    /// own.
    #[error("{0}")]
    Config(String),
    /// Nothing named an SDK and no default resolved.
    #[error(
        "no Dart SDK root (pass --sdk PATH, set DART_SDK, declare `sdk:` in dartq.yaml, or \
         put dart on PATH)"
    )]
    NotFound,
    /// The `dart` on PATH is a version manager's shim whose manager gave
    /// no answer in time: the SDK it runs here is unknown, and no other
    /// SDK stands in for it (`dart analyze` would run the shim's).
    #[error(
        "{0}; the SDK the dart on PATH runs here is unknown, so dartq takes no other (pass --sdk \
         PATH or set DART_SDK to name it)"
    )]
    Unanswered(String),
}

/// Resolves the one SDK root every engine-backed face runs on — the single
/// discovery chain (#4187 folded the former flag-or-`$DART_SDK`-or-error
/// arm and the official face's PATH lookup into one):
///
/// 1. the explicit `--sdk`/`--sdk-path` flag;
/// 2. `$DART_SDK` (an empty value reads as unset);
/// 3. the governing `dartq.yaml`'s top-level `sdk:` locator;
/// 4. the project's `.fvmrc` — the fvm 3.x/4.x JSON `{"flutter": "<v>"}`,
///    or a legacy bare version: each file walking upward from `dir`
///    (nearest first) pins an FVM version, resolving to
///    `<fvm versions>/<v>` then its embedded `bin/cache/dart-sdk` — a file
///    pinning nothing, a flavor declaration, or an uninstalled pin is
///    skipped (one stderr note), never a refusal;
/// 5. the `dart` on `PATH` — the same
///    [`dartq_toolchain::find_dart`] lookup the official face spawns —
///    through either binary layout (`<sdk>/bin/dart`, or Flutter's
///    `<flutter>/bin/dart` whose SDK sits embedded at
///    `<flutter>/bin/cache/dart-sdk`);
/// 6. the fvm default (`~/.fvm/default`, or the pre-3.0 `~/fvm/default`) —
///    a Flutter root, resolved through its embedded SDK.
///
/// A root the first three steps name must hold a usable SDK (`Named` on
/// anything else — a pinned root is honored, never silently swapped); the
/// discovery steps simply miss. Every accepted root is canonicalized
/// through [`dartq_sdk::dart_sdk_root`] — the loader's own probe — so the
/// fvm `default` symlink, its version directory, the Flutter root, and the
/// embedded dart-sdk itself all resolve to one path, and what resolves
/// here is exactly what [`SdkSnapshot::load`] can read.
///
/// # Errors
///
/// [`ResolveSdkError`] — see the variants.
pub fn resolve_sdk_root(dir: &Path, explicit: Option<&Path>) -> Result<PathBuf, ResolveSdkError> {
    let named = explicit.map(Path::to_path_buf).or_else(|| {
        env::var_os("DART_SDK")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    });
    if let Some(named) = named {
        return named_sdk_root(&named);
    }
    if let Some(named) = config_sdk_root(dir, env::home_dir().as_deref())? {
        return named_sdk_root(&named);
    }
    if let Some(root) = fvmrc_sdk_root(dir, env::home_dir().as_deref()) {
        return Ok(root);
    }
    let dart = dartq_toolchain::find_dart(None);
    let behind_dart = dart.as_deref().and_then(dartq_sdk::dart_sdk_root_of_dart);
    let unanswered = dart.as_deref().and_then(dartq_toolchain::shim_unanswered);
    discovered_sdk_root(behind_dart, unanswered, env::home_dir().as_deref())
}

/// The discovery steps 5 and 6 of [`resolve_sdk_root`]: the SDK behind
/// the `dart` on PATH, else the fvm default under `home`. A shim whose
/// manager gave no answer (`unanswered`) ends the chain: the fvm default
/// may be another SDK than the one the shim runs.
fn discovered_sdk_root(
    behind_dart: Option<PathBuf>,
    unanswered: Option<String>,
    home: Option<&Path>,
) -> Result<PathBuf, ResolveSdkError> {
    if let Some(root) = behind_dart {
        return Ok(root);
    }
    if let Some(why) = unanswered {
        return Err(ResolveSdkError::Unanswered(why));
    }
    dartq_toolchain::fvm_default_root(home)
        .and_then(|default| dartq_sdk::dart_sdk_root(&default))
        .ok_or(ResolveSdkError::NotFound)
}

/// The `.fvmrc` step of [`resolve_sdk_root`]: each `.fvmrc` walking upward
/// from `dir` (nearest first) pins an FVM version through the shared
/// [`dartq_toolchain::fvmrc_versions`] reader (the JSON `{"flutter": "<v>"}`
/// shape or a legacy bare version; a file pinning nothing or a flavor
/// declaration is passed over there, the flavor noted on stderr); the
/// version's root resolves through the shared canonicalizer onto its
/// embedded `bin/cache/dart-sdk`. A pin naming no installed version
/// prints one stderr note and the walk continues — an uninstalled fvm pin
/// is a fallback, never a refusal (unlike the named steps above, a
/// discovered pin is not the invocation's own declaration).
fn fvmrc_sdk_root(dir: &Path, home: Option<&Path>) -> Option<PathBuf> {
    for version in dartq_toolchain::fvmrc_versions(dir) {
        let Some(version_root) = dartq_toolchain::fvm_version_dir(home, &version) else {
            eprintln!("dartq: .fvmrc pins {version} but it is not installed — falling back");
            continue;
        };
        // A version dir that holds no usable SDK root (a partial fvm
        // install) is the same miss the PATH step's dart may be — keep
        // walking.
        if let Some(sdk) = dartq_sdk::dart_sdk_root(&version_root) {
            return Some(sdk);
        }
    }
    None
}

/// One named root through the canonicalizer: [`ResolveSdkError::Named`]
/// when it holds no SDK of either layout.
fn named_sdk_root(named: &Path) -> Result<PathBuf, ResolveSdkError> {
    dartq_sdk::dart_sdk_root(named).ok_or_else(|| ResolveSdkError::Named(named.to_path_buf()))
}

/// The `dartq.yaml` step: the governing config's `sdk:` locator, resolved
/// to a candidate root (`None` when no config or no declaration). `home`
/// holds the global tier (`None`: none).
fn config_sdk_root(dir: &Path, home: Option<&Path>) -> Result<Option<PathBuf>, ResolveSdkError> {
    let Some(config) = crate::config::discover_with(dir, home)
        .map_err(|error| ResolveSdkError::Config(format!("dartq.yaml unreadable: {error}")))?
    else {
        return Ok(None);
    };
    match config.sdk {
        Some(locator) => crate::config::sdk_locator_root(&locator, dir)
            .map(Some)
            .map_err(|error| ResolveSdkError::Config(error.to_string())),
        None => Ok(None),
    }
}

/// [`engine_config_with_overrides`] plus the assembly's phase clocks
/// ([`AssemblyPhases`]) — the analyze face's `--metrics-json` attribution;
/// every other caller takes the unphased spelling.
///
/// # Errors
///
/// [`WorkspaceError`] when the SDK, the package directory, the pub faces,
/// or an override value is unusable.
pub fn engine_config_with_overrides_phased(
    dir: &Path,
    sdk: Option<&Path>,
    overrides: &AnalyzeOverrides,
) -> Result<
    (
        EngineConfig,
        PathBuf,
        Option<WorkspaceAdvisory>,
        AssemblyPhases,
    ),
    WorkspaceError,
> {
    validate_experiments(&overrides.experiments)?;
    let sdk_at = Instant::now();
    // The SDK resolves and loads before the assembly: the freshness face
    // observes the snapshot's Dart version against the config's
    // `generatorVersion`. A root that resolves but does not load carries
    // the loader's own reason beside the oracle's usage text for the
    // unusable-SDK tier (upstream Dart SDK source, pkg/dartdev —
    // analyze.dart:208) — the fvm serve failure taught the generic line's
    // cost.
    let sdk_root = resolve_sdk_root(dir, sdk).map_err(|error| WorkspaceError(error.to_string()))?;
    let sdk_snapshot = SdkSnapshot::load(&sdk_root, None).map_err(|error| {
        WorkspaceError(format!(
            "Invalid Dart SDK path: {} ({error})",
            sdk_root.display()
        ))
    })?;
    let mut phases = AssemblyPhases {
        sdk: sdk_at.elapsed(),
    };
    // The stale-config advisory rides `package_assembly`; the engine-backed
    // faces surface it through their output plumbing.
    let (packages, config, config_dir, dir, stale_advisory, context_roots) = package_assembly_with(
        dir,
        overrides.packages.as_deref(),
        Some(&sdk_snapshot.dart.version),
    )?;
    // Flutter's embedder: a `sky_engine` package in the resolution replaces
    // the whole `dart:` library table with its `_embedder.yaml` mapping (the
    // analyzer builds an `EmbedderSdk` over the resolved package). The
    // plain snapshot stays the fallback — an unusable embedder yaml
    // degrades to the plain dart-sdk table, the analyzer's own posture
    // (`locateEmbedderYamlFor` returning null → folder SDK); the analysis
    // never refuses over the embedder.
    let sdk_snapshot = match embedder_lib_dir(&config, &config_dir) {
        Some(lib_dir) => {
            let embedder_at = Instant::now();
            let reloaded = SdkSnapshot::load(&sdk_root, Some(&lib_dir)).unwrap_or(sdk_snapshot);
            phases.sdk += embedder_at.elapsed();
            reloaded
        }
        None => sdk_snapshot,
    };
    Ok((
        EngineConfig {
            // The file-backed CAS store: workspace loads ride read-only
            // memory mappings (zero-copy text, content-deduplicated), the
            // engine's cold-load default.
            store: dartq_engine::mmap_store(),
            sdk: sdk_snapshot,
            packages,
            pub_config: config,
            config_dir,
            context_roots,
            // The semantic families are part of the analyze contract (#236):
            // `undefined_*` / `wrong_number_of_*` ride the default diagnoser.
            semdiag: Some(semdiag::diagnoser()),
            target: dartq_engine::DEFAULT_TARGET.to_owned(),
            declared_variables: rustc_hash::FxHashMap::default(),
            experiments: overrides.experiments.clone(),
        },
        dir,
        stale_advisory,
        phases,
    ))
}

/// The embedder directory of an assembled resolution, if any: the package
/// folder carrying `_embedder.yaml` — a `sky_engine` package's `lib/`, the
/// analyzer's `EmbedderSdk` trigger.
///
/// The locator mirrors the analyzer's `_createSdk`
/// (`pkg/analyzer/lib/src/dart/analysis/context_builder.dart`): resolve
/// `package:sky_engine/_embedder.yaml` through the workspace's package
/// map — the entry named `sky_engine` wins wherever it sits in the config
/// — with the generic embedder rule as fallback: the first package whose
/// source root carries an `_embedder.yaml` (the locator the analyzer's
/// embedder search grew from). A resolution without either is the plain
/// dart-sdk posture; so are the degraded floors, whose empty package map
/// resolves no `package:sky_engine/…` URI at all.
///
/// The candidate folder is the entry's `packageUri` anchor (the same base
/// the `package:` URI resolves through; an entry without one anchors at
/// the package root itself), so `_embedder.yaml` sits exactly where
/// `package:sky_engine/_embedder.yaml` resolves to. The returned directory
/// is canonical — realpath when it exists (it does: the yaml probe found a
/// file in it), lexical normalization as the never-taken fallback — so
/// `rootUri` `..` spellings and host symlinks (macOS `/var` →
/// `/private/var`) never leak into SDK paths; the engine's file table is
/// realpath-normalized and the SDK unit paths must match it byte-for-byte.
///
/// Pub for every snapshot reload that holds an assembled resolution (the
/// compat axes, the impact environments, the daemon context axes): they
/// route their `SdkSnapshot::load` through this locator so a `sky_engine`
/// resolution replaces the `dart:` table on those faces too, not only the
/// default context.
#[must_use]
pub fn embedder_lib_dir(config: &PackageConfig, config_dir: &Path) -> Option<PathBuf> {
    let mut generic = None;
    for entry in &config.packages {
        let Ok(root) = entry.resolve_root(config_dir) else {
            continue;
        };
        let source_root = root.join(entry.package_uri.as_deref().unwrap_or(""));
        if source_root.join("_embedder.yaml").is_file() {
            let canonical = source_root
                .canonicalize()
                .unwrap_or_else(|_| normalize(&source_root));
            if entry.name == "sky_engine" {
                return Some(canonical);
            }
            generic.get_or_insert(canonical);
        }
    }
    generic
}

/// The SDK-free pub assembly behind every package-attributed face: the
/// canonicalized package directory, the three pub faces, and the package
/// table. [`engine_config`] adds the SDK snapshot; the fix face consumes
/// this alone for the per-file language versions ([`crate::lints`]).
///
/// The fifth element is the one [`WorkspaceAdvisory`] for the resolution —
/// [`WorkspaceAdvisory::Stale`] when a config exists and
/// [`Freshness::check`] reports staleness or the graph recorded membership
/// findings; [`WorkspaceAdvisory::MissingConfig`] when there is no config
/// at all and the assembly degrades to the oracle's `BasicWorkspace` floor.
/// A corrupt config floors advisory-lessly (the oracle's catch-all emits
/// zero rows for the config face). Assembly proceeds either way; the
/// advisory is output, not refusal.
///
/// The degraded floor (#759, the official locator's posture): the root
/// walk finds the pubspec (pub's root discovery, the pubspec half of
/// `context_locator.dart`'s `_contextRootLocation` walk), and when the
/// root's `.dart_tool/package_config.json` is absent the context opens as
/// a single package over an empty `package:` map
/// (`context_locator.dart:517-522` — `BasicWorkspace.find` with
/// `Packages.empty`; :266-273 retains the path-local root). A missing
/// pubspec entirely is the same floor, bare. `pubspec.lock` participates
/// nowhere in the floor's assembly.
///
/// # Errors
///
/// [`WorkspaceError`] when the package directory or the pub faces are
/// unusable.
/// One assembled workspace face: the package table, the resolution config,
/// the workspace root, the resolved pubspec path, any non-fatal pub
/// advisory, and the discovered nested context roots (canonical; empty when
/// no nested self-resolved package exists).
pub(crate) type WorkspaceAssembly = (
    PackageTable,
    Arc<PackageConfig>,
    PathBuf,
    PathBuf,
    Option<WorkspaceAdvisory>,
    Vec<PathBuf>,
);

pub(crate) fn package_assembly(dir: &Path) -> Result<WorkspaceAssembly, WorkspaceError> {
    // No SDK snapshot on this path: the generatorVersion comparison stays
    // skipped (an unobservable face never stales).
    package_assembly_with(dir, None, None)
}

/// [`package_assembly`] with the analyze face's `--packages` override
/// (#938): `packages_override` names the resolution config in place of
/// `workspace.root/.dart_tool/package_config.json` (the official
/// `packagesFile`); its directory is the `rootUri` resolution base. A
/// missing file is the usage-tier refusal the dartdev CLI ships
/// (`The file doesn't exist: {path}`); an override without any pubspec on
/// the walk is refused (dartq's package table is workspace-assembled).
/// `dart_version` is the SDK snapshot's observed version, when the caller
/// has one — the freshness face compares it against the config's
/// `generatorVersion` (upstream pub source, entrypoint.dart:1231-1233
/// `isPackageConfigGeneratedBySameDartSdk`); `None` (the SDK-free faces)
/// skips that comparison, an unobservable face never stales.
pub(crate) fn package_assembly_with(
    dir: &Path,
    packages_override: Option<&Path>,
    dart_version: Option<&str>,
) -> Result<WorkspaceAssembly, WorkspaceError> {
    match assemble(dir, packages_override, dart_version)? {
        AssemblyBody::Floor(assembly) => Ok(assembly),
        AssemblyBody::Resolved {
            packages,
            config,
            config_dir,
            dir,
            advisory,
            context_roots,
            ..
        } => Ok((packages, config, config_dir, dir, advisory, context_roots)),
    }
}

/// The strict assembly's payload: the resolution config, the resolved graph
/// (the compat face rebuilds its per-axis identity tables from it — the
/// table is engine-owned, not `Clone`), the config directory, and the one
/// non-gating advisory (the [`WorkspaceAdvisory::Stale`] variant; the
/// Missing variant and the advisory-less corrupt floor are the strict
/// refusals here).
pub(crate) type StrictAssembly = (
    Arc<PackageConfig>,
    ResolvedPackageGraph,
    PathBuf,
    Option<WorkspaceAdvisory>,
);

/// The compat face's assembly: the same machinery as
/// [`package_assembly_with`] (root resolution, member/non-member pubspec
/// seeding, nested-root extension, freshness baseline), with the three
/// degrade floors turned into the config-required refusals the face's
/// strictness contract pins — a package with no resolvable config anywhere
/// up the root chain (or a config unusable at all) is the usage tier, where
/// the analyze path degrades and analyzes. `dart_version` is `None` on this
/// path by shape: the compat face assembles before any axis SDK is loaded
/// and the axes may disagree, so no `generatorVersion` comparison runs.
///
/// # Errors
///
/// [`WorkspaceError`] when the package directory or the pub faces are
/// unusable (the floors, verbatim messages below), with the missing-config
/// message byte-identical to [`load_workspace_faces`]'s.
pub(crate) fn package_assembly_strict(dir: &Path) -> Result<StrictAssembly, WorkspaceError> {
    match assemble(dir, None, None)? {
        AssemblyBody::Floor((_, _, config_dir, _, advisory, _)) => {
            Err(WorkspaceError(match advisory {
                Some(WorkspaceAdvisory::MissingConfig(config_path)) => format!(
                    "no package config at {} (run `dart pub get`)",
                    config_path.display()
                ),
                // The corrupt-config floor rides no advisory row (the
                // oracle's catch-all emits zero rows for the config face);
                // the strict face still refuses, off the floor's config
                // directory.
                None => format!(
                    "package_config.json at {} is unusable",
                    config_dir.join("package_config.json").display()
                ),
                // The floors carry Missing or None by construction; Stale
                // is the success path's shape.
                Some(WorkspaceAdvisory::Stale(_)) => {
                    unreachable!("a degrade floor never carries the stale advisory")
                }
            }))
        }
        AssemblyBody::Resolved {
            config,
            graph,
            config_dir,
            advisory,
            ..
        } => Ok((config, graph, config_dir, advisory)),
    }
}

/// The shared assembly body's outcome: one of the three degrade floors —
/// the analyze path assembles over it, the strict face refuses on it — or
/// the full resolution, which also carries the graph (the table-backed
/// faces don't consume it; the compat face's per-axis identity-table
/// rebuilds do).
#[derive(Debug)]
enum AssemblyBody {
    Floor(Assembly),
    Resolved {
        packages: PackageTable,
        config: Arc<PackageConfig>,
        graph: ResolvedPackageGraph,
        config_dir: PathBuf,
        dir: PathBuf,
        advisory: Option<WorkspaceAdvisory>,
        /// The nested-root walk's discovered context roots (canonical) —
        /// threaded to the URI table, which builds one package universe per
        /// root. Empty when no nested self-resolved package exists.
        context_roots: Vec<PathBuf>,
    },
}

/// The machinery [`package_assembly_with`] and [`package_assembly_strict`]
/// share; the callers diverge exactly at the [`AssemblyBody::Floor`] sites.
fn assemble(
    dir: &Path,
    packages_override: Option<&Path>,
    dart_version: Option<&str>,
) -> Result<AssemblyBody, WorkspaceError> {
    let override_config = packages_override
        .map(|given| {
            let path = std::path::absolute(given)
                .map_err(|error| WorkspaceError(format!("--packages: {error}")))?;
            if !path.is_file() {
                return Err(WorkspaceError(format!(
                    "The file doesn't exist: {}",
                    given.display()
                )));
            }
            let parent = override_parent(&path)?;
            Ok((path, parent))
        })
        .transpose()?;
    // Canonicalize up front so the printed paths are symlink-resolved (the
    // oracle convention) and package roots derived from `config_dir` inherit
    // the canonical form.
    let dir = dir.canonicalize().map_err(|_| {
        WorkspaceError(format!(
            "Directory or file doesn't exist: {}",
            dir.display()
        ))
    })?;
    // pub's root walk. No pubspec anywhere is the BasicWorkspace floor, not
    // a refusal; an orphan `resolution: workspace` member floors at its own
    // pubspec (oracle-verified: `dart analyze` reports the member's rows,
    // rc reflects them); every other discovery finding stays a usage error. The discriminator
    // is the walk's typed no-root variant (`PubError::NoRoot`), the one
    // error that means "no pubspec on the chain". An unparseable pubspec on
    // the chain is the oracle's empty-model floor, not a refusal: the
    // analyzer reads every pubspec through the catching `Pubspec.parse`
    // (upstream Dart SDK source, `pkg/analyzer/lib/src/lint/pub.dart`;
    // the workspace face `pkg/analyzer/lib/src/workspace/pub.dart:487-494`
    // builds through the same constructor), so the run roots at the
    // nearest pubspec with empty facts where pub's validation walk refuses
    // (entrypoint.dart).
    let workspace = match find_workspace_root(&dir) {
        Ok(workspace) => workspace,
        Err(PubError::NoRoot(_)) => return no_root_posture(&dir, override_config.is_some()),
        // An unparseable pubspec, or a `resolution: workspace` member no
        // root includes, both floor at the nearest pubspec: the analyzer
        // builds its context there and analyzes (pub's refusal is pub's
        // own, never the analyzer's).
        Err(PubError::Pubspec(_) | PubError::OrphanMember(_)) => match nearest_pubspec_dir(&dir) {
            // A parse failure implies a pubspec on the chain at discovery
            // time; a file deleted between the two walks (TOCTOU) is the
            // same no-pubspec chain, the posture below — not a panic.
            Some(root) => WorkspaceLayout {
                root,
                members: Vec::new(),
                member_pubspecs: Vec::new(),
            },
            None => return no_root_posture(&dir, override_config.is_some()),
        },
        Err(error) => return Err(WorkspaceError(error.to_string())),
    };
    let packages_overridden = override_config.is_some();
    let (config_path, config_dir) = override_config.unwrap_or_else(|| {
        let config_dir = workspace.root.join(".dart_tool");
        let config_path = config_dir.join("package_config.json");
        (config_path, config_dir)
    });
    // Known divergence: the oracle's PackageConfigWorkspaceFindSession walks
    // ancestors, so a config ABOVE the pubspec root wins there; dartq checks
    // only `workspace.root/.dart_tool` and degrades.
    if !config_path.is_file() {
        // Known divergence (degraded mode only): the oracle's BasicWorkspace
        // roots the self package at the CLOSEST pubspec (the context_locator
        // `_contextRootLocation` walk = the member dir), so for a member with
        // no config anywhere dartq attributes files outside the member to the
        // self package where the oracle attributes nothing — attribution-only.
        return degraded_assembly(&workspace.root, &config_path, &dir).map(AssemblyBody::Floor);
    }
    let (config, lock, mut pubspec, malformed_lock) =
        match load_workspace_faces(&workspace.root, &config_path) {
            Ok(faces) => faces,
            // A config face failure degrades (the oracle's `Packages.empty`
            // catch-all, packages.dart `parsePackageConfigJsonFile`); a
            // malformed lock degrades to the lock-absent posture inside
            // `load_workspace_faces` (the analyzer never reads
            // `pubspec.lock`), and a malformed pubspec degrades to the
            // empty model (the oracle's `Pubspec.parse` catch).
            Err(WorkspaceFacesError::PackageConfig(_)) => {
                return corrupt_config_assembly(&workspace.root, &dir).map(AssemblyBody::Floor);
            }
            Err(error) => return Err(WorkspaceError(error.to_string())),
        };
    // The empty-model floor's root identity borrows the config's self-entry
    // name (`config_self_name`): the table's name grammar has no null, and
    // the attribution is root-based either way.
    if pubspec.name.is_empty()
        && let Some(name) = config_self_name(&config, &config_dir, &workspace.root)
    {
        pubspec.name = name;
    }
    // Nested self-resolved packages: a directory under the analyzed tree
    // carrying its own `pubspec.yaml` AND its own
    // `.dart_tool/package_config.json` (a Flutter plugin repo's `example/`
    // after `pub get`) is a separate context root for the oracle
    // (context_locator.dart `_createContextRoots`: a locally different
    // packages file splits the root). dartq's single context stands in by
    // giving the nested package a config identity, so its files attribute
    // to it at the nested pubspec's sdk lower bound instead of the
    // enclosing package's (or the default). With `--packages` the locator's
    // `_defaultPackageConfigFile` short-circuit keeps one root everywhere,
    // so discovery is skipped exactly there. The freshness face re-reads
    // the on-disk config, so the in-memory extension never moves the
    // advisory.
    let (config, context_roots) = if packages_overridden {
        (config, Vec::new())
    } else {
        extend_config_with_nested_roots(config, &config_dir, &dir)
    };
    let (extra_pubspecs, member_names) = assemble_extra_pubspecs(&workspace, &pubspec);
    // `workspace_members: None` outside a pub workspace — the standalone
    // package table must stay byte-identical to the pre-workspace shape.
    let workspace_members = (!pubspec.workspace.is_empty()).then_some(member_names.as_slice());
    // A graph or table failure is a config-content defect (a rejected
    // `rootUri`/name/`packageUri`, colliding roots) — the same corrupt
    // floor as a parse failure (the dup2 probe: two names over one root
    // floor the oracle's config to `Packages.empty` too, zero rows).
    let graph = match build_graph(
        &config,
        &lock,
        &pubspec,
        &extra_pubspecs,
        workspace_members,
        &config_dir,
    ) {
        Ok(graph) => graph,
        Err(_) => {
            return corrupt_config_assembly(&workspace.root, &dir).map(AssemblyBody::Floor);
        }
    };
    let packages = match PackageTable::build(&config, &graph, &config_dir) {
        Ok(packages) => packages,
        Err(_) => {
            return corrupt_config_assembly(&workspace.root, &dir).map(AssemblyBody::Floor);
        }
    };
    // The one stale-config advisory: freshness reasons plus the graph's
    // membership findings, never a gate. The environment faces other than
    // the SDK version stay skipped (dartq observes no Flutter/pub-cache
    // environment here). The content baseline is captured once per accepted
    // resolution, right here — the config and per-entry pubspec bytes the
    // graph was just built from — so an mtime-chain failure (a VCS checkout
    // or `touch`) is excused when the content is unchanged,
    // pub's own content-check posture; a capture failure (an entry pubspec
    // vanished mid-run) keeps the conservative mtime verdict. The check
    // stats a fixed file set (config, lock, per-entry pubspecs); it adds no
    // directory scan. The lock's absence skips the freshness face entirely
    // (#759): no lock means no freshness comparison, not an advisory. A
    // malformed lock degrades to the same no-lock posture — the mtime chain
    // is meaningless against a lock whose content cannot be trusted — and
    // the parse failure itself is the staleness signal (pub would
    // re-resolve): it surfaces as the `MalformedLockFile` reason.
    // Cross-run seam: the baseline reflects the bytes as analyzed, so a
    // pubspec edited after the real `pub get` but before this run is not
    // caught; catching it needs a baseline persisted at acceptance time.
    let mut reasons = if let Some(error) = malformed_lock {
        vec![StaleReason::MalformedLockFile(error)]
    } else if workspace.root.join("pubspec.lock").is_file() {
        let baseline = ResolutionBaseline::capture(&workspace.root).ok();
        let env = EnvSnapshot {
            dart_version: dart_version.map(str::to_owned),
            ..EnvSnapshot::default()
        };
        Freshness::check(&workspace.root, &env, baseline.as_ref()).stale_reasons
    } else {
        Vec::new()
    };
    reasons.extend(graph.membership_findings.iter().cloned());
    let stale_advisory = (!reasons.is_empty()).then(|| {
        WorkspaceAdvisory::Stale(StaleConfigAdvisory {
            reasons,
            config_path: config_path.clone(),
        })
    });
    Ok(AssemblyBody::Resolved {
        packages,
        config,
        graph,
        config_dir,
        dir,
        advisory: stale_advisory,
        context_roots,
    })
}

/// The `--packages` override's `rootUri` resolution base: the config
/// file's parent directory. Fallible for the no-parent spellings (`/`,
/// the empty path) — the usage-tier error, not a panic; the `is_file`
/// guard refuses those first through the assembly, so the arm is
/// hardening only.
fn override_parent(path: &Path) -> Result<PathBuf, WorkspaceError> {
    let parent = path.parent().ok_or_else(|| {
        WorkspaceError(format!(
            "--packages: path has no parent: {}",
            path.display()
        ))
    })?;
    Ok(parent.to_path_buf())
}

/// The no-pubspec-chain posture, shared by the root walk's typed no-root
/// finding and the unparseable-pubspec arm whose nearest-pubspec walk
/// comes up empty (the pubspec vanished mid-run): the bare floor without
/// `--packages`, the usage refusal with it.
fn no_root_posture(dir: &Path, packages_overridden: bool) -> Result<AssemblyBody, WorkspaceError> {
    if packages_overridden {
        Err(WorkspaceError(format!(
            "--packages requires a package directory (no pubspec above {})",
            dir.display()
        )))
    } else {
        // The bare floor still splits context roots for nested self-resolved
        // packages: the locator gives every folder with a local package
        // config its own workspace even when the analyzed tree has no
        // pubspec on the ancestor chain (the chunked-conformance shape: a
        // directory of independent case roots, each analyzed against its own
        // resolution). The single-context stand-in merges those resolutions
        // into the floor's config, and the floor's attribution table gains
        // the same roots' identities so a case file analyzes at its own
        // `languageVersion` instead of the workspace default.
        bare_assembly(dir).map(|(packages, config, config_dir, analyzed, advisory, _)| {
            let (config, context_roots) = extend_config_with_nested_roots(config, &config_dir, dir);
            let packages = with_context_identities(packages, &context_roots);
            AssemblyBody::Floor((
                packages,
                config,
                config_dir,
                analyzed,
                advisory,
                context_roots,
            ))
        })
    }
}

/// The degraded floor's assembly: a single-package context rooted at the
/// pubspec directory, an empty `package:` map (nested self-resolved roots
/// merge theirs in, same as the bare floor), and the missing-config
/// advisory. The self package's language version is its pubspec's sdk
/// lower bound — what pub would materialize into the config's
/// `languageVersion`. `dir` (the canonicalized target) returns unchanged:
/// the context root is an assembly fact, the analyzed directory is the
/// caller's.
fn degraded_assembly(
    root: &Path,
    config_path: &Path,
    dir: &Path,
) -> Result<Assembly, WorkspaceError> {
    let pubspec = load_pubspec_or_empty(root).map_err(WorkspaceError)?;
    let language_version = LanguageVersion::from_sdk_constraint(pubspec.environment.sdk.as_ref());
    let packages = PackageTable::basic(root, self_package_facts(&pubspec, language_version))
        .map_err(|error| WorkspaceError(error.to_string()))?;
    // The floor's empty `package:` map still gains the nested resolutions
    // and the identity table the same per-context attributions: the
    // locator splits a nested self-resolved root into its own context
    // regardless of the parent's missing config.
    let (config, context_roots) =
        extend_config_with_nested_roots(empty_package_config(), &root.join(".dart_tool"), dir);
    let packages = with_context_identities(packages, &context_roots);
    Ok((
        packages,
        config,
        root.join(".dart_tool"),
        dir.to_path_buf(),
        Some(WorkspaceAdvisory::MissingConfig(config_path.to_path_buf())),
        context_roots,
    ))
}

/// The corrupt-config floor: the oracle's `Packages.empty` catch-all — any
/// read/parse/resolve/validate failure of an existing `package_config.json`
/// becomes an empty configuration and the run keeps analyzing with every
/// `package:` import unresolved, emitting ZERO rows for the config face
/// (upstream Dart SDK source,
/// pkg/analyzer/lib/src/context/packages.dart `parsePackageConfigJsonFile`:
/// the read and `PackageConfig.parseString` sit inside one `catch` mapping
/// every failure to `Packages.empty`; #2427 probes confirm no shape —
/// malformed JSON, invalid content, duplicate roots — produces a
/// config-level row). Same single-package `BasicWorkspace` shape as
/// [`degraded_assembly`] (the pubspec root is retained); the floor carries
/// no advisory, so the analyze faces render nothing for it while the
/// strict face refuses on [`AssemblyBody::Floor`]'s advisory-less shape.
fn corrupt_config_assembly(root: &Path, dir: &Path) -> Result<Assembly, WorkspaceError> {
    let pubspec = load_pubspec_or_empty(root).map_err(WorkspaceError)?;
    let language_version = LanguageVersion::from_sdk_constraint(pubspec.environment.sdk.as_ref());
    let packages = PackageTable::basic(root, self_package_facts(&pubspec, language_version))
        .map_err(|error| WorkspaceError(error.to_string()))?;
    // Same nested-root split as [`degraded_assembly`]: a nested root's own
    // config is a different packages file than the parent's unreadable one,
    // so the locator still gives it its own context.
    let (config, context_roots) =
        extend_config_with_nested_roots(empty_package_config(), &root.join(".dart_tool"), dir);
    let packages = with_context_identities(packages, &context_roots);
    Ok((
        packages,
        config,
        root.join(".dart_tool"),
        dir.to_path_buf(),
        None,
        context_roots,
    ))
}

/// The bare floor: no pubspec anywhere on the walk — the oracle's
/// path-local `BasicWorkspace` with `Packages.empty`
/// (`context_locator.dart:517-522`). No self package (the workspace-default
/// language version applies per file), every `package:` import unresolved.
fn bare_assembly(dir: &Path) -> Result<Assembly, WorkspaceError> {
    let packages =
        PackageTable::basic(dir, None).map_err(|error| WorkspaceError(error.to_string()))?;
    Ok((
        packages,
        empty_package_config(),
        dir.join(".dart_tool"),
        dir.to_path_buf(),
        Some(WorkspaceAdvisory::MissingConfig(
            dir.join(".dart_tool/package_config.json"),
        )),
        Vec::new(),
    ))
}

/// The empty package resolution behind both degraded floors: every
/// `package:` URI is an unknown package, the oracle's `Packages.empty`.
fn empty_package_config() -> Arc<PackageConfig> {
    Arc::new(PackageConfig {
        packages: Vec::new(),
        generator: None,
        generator_version: None,
        additional_properties: BTreeMap::new(),
    })
}

/// Rebuilds a floor's identity table with the discovered context roots'
/// per-context attributions: each root's own `package_config.json` is read
/// and resolved, and every entry whose package root lies inside the context
/// root becomes an identity — the self package plus same-context aux roots
/// (the `package:`-section materialization). The oracle analyzes each such
/// directory as its own `AnalysisContext` over its own parsed config
/// (`context_locator.dart` `_createContextRoots` + `_createWorkspace`), so a
/// file under a context root analyzes at the version that context's config
/// declares — the `//- language:` marker's only channel into the engine —
/// instead of the floor's self package or the workspace default.
///
/// A root whose config does not parse contributes nothing: the oracle's
/// `parsePackageConfigJsonFile` catch-all floors that context's package set
/// to `Packages.empty`, so its files attribute to the floor exactly as the
/// unparseable-context posture there — the merge's pubspec-identity
/// fallback feeds the URI face only, never the version face. No-op when the
/// floor discovered no roots.
fn with_context_identities(packages: PackageTable, roots: &[PathBuf]) -> PackageTable {
    if roots.is_empty() {
        return packages;
    }
    let contexts: Vec<(PathBuf, Vec<dartq_pub::ResolvedPackage>)> = roots
        .iter()
        .map(|root| {
            let config_dir = root.join(".dart_tool");
            let entries = fs::read_to_string(config_dir.join("package_config.json"))
                .ok()
                .and_then(|text| PackageConfig::parse(&text).ok())
                .and_then(|config| config.resolve(&config_dir).ok())
                .map(|resolved| {
                    resolved
                        .into_iter()
                        .filter(|entry| entry.root.starts_with(root))
                        .collect()
                })
                .unwrap_or_default();
            (root.clone(), entries)
        })
        .collect();
    PackageTable::basic_with_contexts(
        packages.workspace_root(),
        packages.root().and_then(|name| {
            packages
                .get(name.as_str())
                .map(|identity| (name.as_str(), identity.language_version))
        }),
        &contexts,
    )
    .unwrap_or(packages)
}

/// The nearest directory at or above `from` carrying a `pubspec.yaml` —
/// the root of the unparseable-pubspec floor (the oracle's `BasicWorkspace`
/// roots at the closest pubspec, `context_locator.dart`
/// `_contextRootLocation`), and the package context a `--scope package`
/// analysis covers (a pub workspace member's own package directory, not the
/// workspace root — the analyzer includes just the member in its
/// workspace-rooted context).
#[must_use]
pub fn nearest_pubspec_dir(from: &Path) -> Option<PathBuf> {
    let mut dir = from.to_path_buf();
    loop {
        if dir.join("pubspec.yaml").is_file() {
            return Some(dir);
        }
        dir = dir.parent()?.to_path_buf();
    }
}

/// The [`package_assembly`] tuple, named for the two floor helpers: the
/// package table, the resolution config, the config directory, the analyzed
/// dir, the advisory, and the discovered nested context roots (canonical;
/// empty on the floors that never run the nested-root extension).
type Assembly = (
    PackageTable,
    Arc<PackageConfig>,
    PathBuf,
    PathBuf,
    Option<WorkspaceAdvisory>,
    Vec<PathBuf>,
);

/// Why [`load_workspace_faces`] failed, split on the face the two callers
/// treat differently: the config face's failure is the analyze path's
/// degrade trigger (the oracle's `Packages.empty` catch-all), while the
/// compat face requires the config and the lock/pubspec faces always
/// refuse. The message text is the printed failure, byte-identical to the
/// pre-typing strings.
#[derive(Debug)]
pub enum WorkspaceFacesError {
    /// `package_config.json` is unreadable or unparseable.
    PackageConfig(String),
    /// `pubspec.yaml` is missing (an unparseable pubspec degrades —
    /// `load_pubspec_or_empty`; a malformed `pubspec.lock` degrades to
    /// the lock-absent posture, never an error here).
    PubFaces(String),
}

impl std::fmt::Display for WorkspaceFacesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PackageConfig(message) | Self::PubFaces(message) => f.write_str(message),
        }
    }
}

/// The three pub faces the engine's context derives from (the same assembly
/// the engine integration fixture pins): `package_config.json`,
/// `pubspec.lock`, `pubspec.yaml` — `dir` already canonicalized and, on the
/// engine path, the resolved workspace root.
///
/// The lock is optional (#759): its absence yields an empty
/// [`LockFile`] — the graph resolves every config entry as a local path
/// source and the freshness face stays silent. A present but malformed
/// lock degrades the same way — the analyzer never reads `pubspec.lock`,
/// so an unparseable (or unreadable) lock behaves exactly like a missing
/// one: the assembly continues on the empty lock and the fourth tuple
/// element carries the failure text for the caller's advisory. A missing
/// or malformed config still fails the assembly: the caller
/// (`dartq compat`) owns the config-required posture; the analyze path
/// matches the [`WorkspaceFacesError::PackageConfig`] variant into its
/// degrade floor. A malformed `pubspec.yaml` degrades to the empty model
/// (`load_pubspec_or_empty`, the oracle's `Pubspec.parse` catch) instead
/// of refusing.
///
/// # Errors
///
/// A [`WorkspaceFacesError`] naming the missing or malformed face.
pub fn load_workspace_faces(
    dir: &Path,
    config_path: &Path,
) -> Result<(Arc<PackageConfig>, LockFile, Pubspec, Option<String>), WorkspaceFacesError> {
    let config_text = fs::read_to_string(config_path).map_err(|_| {
        WorkspaceFacesError::PackageConfig(format!(
            "no package config at {} (run `dart pub get`)",
            config_path.display()
        ))
    })?;
    let config = PackageConfig::parse(&config_text)
        .map_err(|error| WorkspaceFacesError::PackageConfig(error.to_string()))?;
    let lock_path = dir.join("pubspec.lock");
    let mut malformed_lock = None;
    let lock = if lock_path.is_file() {
        match fs::read_to_string(&lock_path)
            .map_err(|error| error.to_string())
            .and_then(|text| LockFile::parse(&text).map_err(|error| error.to_string()))
        {
            Ok(lock) => lock,
            Err(error) => {
                malformed_lock = Some(error);
                LockFile::empty()
            }
        }
    } else {
        LockFile::empty()
    };
    let pubspec = load_pubspec_or_empty(dir).map_err(WorkspaceFacesError::PubFaces)?;
    Ok((Arc::new(config), lock, pubspec, malformed_lock))
}

/// Loads `<dir>/pubspec.yaml` with its optional `pubspec_overrides.yaml`
/// applied — pub walks with `allowOverridesFile: true`
/// (entrypoint.dart:95-101), so every pubspec the engine consumes is
/// overrides-aware (`workspace`/`resolution` precedence, the whole
/// `dependency_overrides` section).
///
/// # Errors
///
/// A human-readable message naming the missing file or the parse error.
fn load_pubspec(dir: &Path) -> Result<Pubspec, String> {
    let (text, overrides) = read_pubspec_sources(dir)?;
    Pubspec::parse_with_overrides(&text, overrides.as_deref()).map_err(|error| error.to_string())
}

/// The assembly faces' pubspec read: a present but unparseable
/// `pubspec.yaml` is the oracle's empty model, never a refusal — the
/// analyzer builds every pubspec through a constructor that catches the
/// YAML failure and yields an empty document (upstream Dart SDK source,
/// `pkg/analyzer/lib/src/lint/pub.dart`, `Pubspec.parse`'s catch; the
/// workspace face `pkg/analyzer/lib/src/workspace/pub.dart` reads through
/// the same constructor, so the run assembles with name/workspace/override
/// facts at their empty floors instead of refusing). A missing pubspec
/// stays an error.
///
/// # Errors
///
/// A human-readable message naming the missing file or the overrides read.
fn load_pubspec_or_empty(dir: &Path) -> Result<Pubspec, String> {
    let (text, overrides) = read_pubspec_sources(dir)?;
    Ok(
        Pubspec::parse_with_overrides(&text, overrides.as_deref()).unwrap_or_else(|_| Pubspec {
            name: String::new(),
            version: None,
            environment: Environment::default(),
            workspace: Vec::new(),
            resolution: Resolution::Unspecified,
            dependencies: BTreeMap::new(),
            dev_dependencies: BTreeMap::new(),
            dependency_overrides: BTreeMap::new(),
        }),
    )
}

/// The empty-model floor's self-package facts for [`PackageTable::basic`]:
/// a nameless pubspec (the unparseable floor) carries no self package —
/// the name grammar has no null, and the bare floor is the closest
/// representable posture.
fn self_package_facts(
    pubspec: &Pubspec,
    language_version: LanguageVersion,
) -> Option<(&str, Option<LanguageVersion>)> {
    if pubspec.name.is_empty() {
        None
    } else {
        Some((&pubspec.name, Some(language_version)))
    }
}

/// The config entry whose root is `root` — the resolution artifacts' name
/// for the self package (the config is the fresher face of the package
/// identity). The empty-model floor's root identity borrows it: the table's
/// name grammar has no null, and attribution is root-based either way.
fn config_self_name(config: &PackageConfig, config_dir: &Path, root: &Path) -> Option<String> {
    let target = normalize(root);
    config
        .packages
        .iter()
        .find(|entry| {
            entry
                .resolve_root(config_dir)
                .is_ok_and(|resolved| normalize(&resolved) == target)
        })
        .map(|entry| entry.name.clone())
}

/// Reads `<dir>/pubspec.yaml` plus its optional `pubspec_overrides.yaml`
/// (`allowOverridesFile: true`, entrypoint.dart:95-101).
///
/// # Errors
///
/// A human-readable message naming the missing file or the overrides read.
fn read_pubspec_sources(dir: &Path) -> Result<(String, Option<String>), String> {
    let text = fs::read_to_string(dir.join("pubspec.yaml"))
        .map_err(|_| format!("no pubspec.yaml under {}", dir.display()))?;
    let overrides_path = dir.join("pubspec_overrides.yaml");
    let overrides = if overrides_path.is_file() {
        Some(
            fs::read_to_string(&overrides_path)
                .map_err(|error| format!("pubspec_overrides.yaml: {error}"))?,
        )
    } else {
        None
    };
    Ok((text, overrides))
}

/// The graph's `extra_pubspecs` and the workspace member names: every member
/// pubspec (member versions and dependency edges; the names are the
/// workspace member set) plus the pubspecs of non-member path dependencies
/// declared by the root or a member, so their own dependency edges reach
/// the graph. Member pubspecs ride the validated [`WorkspaceLayout`] —
/// discovery parsed them already, so no face re-reads the files
/// (audit #708 P3-3).
fn assemble_extra_pubspecs(
    workspace: &WorkspaceLayout,
    root_pubspec: &Pubspec,
) -> (BTreeMap<String, Pubspec>, Vec<String>) {
    let mut extra_pubspecs: BTreeMap<String, Pubspec> = BTreeMap::new();
    let mut member_names: Vec<String> = Vec::with_capacity(workspace.members.len());
    for spec in &workspace.member_pubspecs {
        member_names.push(spec.name.clone());
        extra_pubspecs.insert(spec.name.clone(), spec.clone());
    }
    seed_non_member_path_deps(
        &workspace.root,
        root_pubspec,
        &workspace.members,
        &member_names,
        &mut extra_pubspecs,
    );
    (extra_pubspecs, member_names)
}

/// Loads the pubspecs of non-member path dependencies declared by the root
/// or a member into `extra_pubspecs`. Seeded with members alone, a plain
/// path dep contributed no `graph.edges` — `collect_edges` walks a spec's
/// dependencies only when its pubspec is provided, so every edge below a
/// non-member path dep was dropped (audit #708 P3-4).
///
/// Discovery is path-resolved, not name-only: each declared `path:` is
/// resolved against the declaring package's directory and canonicalized;
/// targets resolving to the root or a member are skipped (the validated
/// workspace load already seeded those). A target whose pubspec cannot be
/// loaded is skipped too — stale artifacts keep the thinner-graph behavior
/// instead of failing the assembly, the same tolerance `collect_edges`
/// applies to pubspecs it was not given.
fn seed_non_member_path_deps(
    root: &Path,
    root_pubspec: &Pubspec,
    members: &[PathBuf],
    member_names: &[String],
    extra_pubspecs: &mut BTreeMap<String, Pubspec>,
) {
    // Directories already covered by the validated workspace load; targets
    // resolving into one are that package, keyed by name in `extra_pubspecs`
    // already.
    let seeded: BTreeSet<PathBuf> = std::iter::once(root)
        .chain(members.iter().map(PathBuf::as_path))
        .map(|dir| dir.canonicalize().unwrap_or_else(|_| normalize(dir)))
        .collect();
    let sources = std::iter::once((root, root_pubspec)).chain(
        members
            .iter()
            .zip(member_names)
            .map(|(dir, name)| (dir.as_path(), &extra_pubspecs[name])),
    );
    let mut targets: BTreeSet<PathBuf> = BTreeSet::new();
    for (dir, spec) in sources {
        let declared = spec
            .dependencies
            .values()
            .chain(spec.dev_dependencies.values())
            .chain(spec.dependency_overrides.values());
        for dep in declared {
            if let DependencySpec::Path { path } = dep {
                let resolved = normalize(&dir.join(path));
                let target = match resolved.canonicalize() {
                    Ok(canonical) => canonical,
                    Err(_) => resolved,
                };
                if !seeded.contains(&target) {
                    targets.insert(target);
                }
            }
        }
    }
    for target in targets {
        if let Ok(spec) = load_pubspec(&target) {
            // A name already present means inconsistent artifacts (two
            // packages resolving to one name); the seeded spec must win.
            let name = spec.name.clone();
            extra_pubspecs.entry(name).or_insert(spec);
        }
    }
}

/// Directories visited before [`extend_config_with_nested_roots`]'s scan
/// stops: the bounded-walk fuse. A tree beyond the budget keeps today's
/// attribution for its undiscovered nested packages instead of growing the
/// startup cost without bound.
const NESTED_ROOT_WALK_BUDGET: usize = 10_000;

/// Extends the context config with the resolutions of nested self-resolved
/// packages: directories under `dir` (the canonicalized analyzed tree)
/// carrying their own `pubspec.yaml` together with their own
/// `.dart_tool/package_config.json` — the oracle's separate-context-root
/// trigger (`context_locator.dart` `_createContextRoots`,
/// `packageConfigFileToUse != containingRoot.packagesFile`). The locator
/// gives each such folder its own workspace parsed from that local config
/// (`_createWorkspace`), so every entry the nested config declares — the
/// self package and anything it references, mock or dependency — resolves
/// inside the nested root. The single-context stand-in merges those entries
/// into the one config: each entry's `rootUri` is resolved against the
/// nested root's `.dart_tool/` and re-spelled against the merged config's
/// directory, with `packageUri` and `languageVersion` carried verbatim (the
/// dartq-pub reader contract, unchanged). The nested pubspec's sdk lower
/// bound backs the identity entry only when the local config cannot be
/// read or parsed — the same inference the degraded floor applies.
///
/// Skips: directories already covered by a config entry root (the root,
/// workspace members, path deps), names already present or added (one
/// identity per name is a table invariant; the outer config wins, matching
/// the containing root's precedence), roots already claimed, and pubspecs
/// that fail to load — a stray malformed pubspec degrades to today's
/// attribution instead of failing the assembly. Hidden directories hold no
/// package source (`.dart_tool`, `.git`) and are not descended; discovered
/// roots are, mirroring the locator's recursion; the walk stops at
/// [`NESTED_ROOT_WALK_BUDGET`] directories.
///
/// The common case — no nested roots — returns `config` unchanged with an
/// empty root list.
///
/// The second tuple element is every discovered context root (canonical,
/// normalized), whether its entries merged or were dropped by the
/// one-identity-per-name dedup: the URI table builds one context universe
/// per root, so a same-named sibling root the merge could not keep still
/// governs its own subtree (the oracle splits each into its own context).
fn extend_config_with_nested_roots(
    config: Arc<PackageConfig>,
    config_dir: &Path,
    dir: &Path,
) -> (Arc<PackageConfig>, Vec<PathBuf>) {
    let taken_names: BTreeSet<&str> = config
        .packages
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    let taken_roots: BTreeSet<PathBuf> = config
        .packages
        .iter()
        .filter_map(|entry| entry.resolve_root(config_dir).ok())
        .map(|root| normalize(&root))
        .collect();

    let mut entries = Vec::new();
    let mut discovered_roots: Vec<PathBuf> = Vec::new();
    let mut added_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut added_names: BTreeSet<String> = BTreeSet::new();
    // The containing context root is never a nested discovery: the
    // locator's trigger is a packages file DIFFERENT from the containing
    // root's own (`packageConfigFileToUse != containingRoot.packagesFile`),
    // so the directory `config_dir` already speaks for is excluded by
    // construction. On the resolved path `taken_roots` covers it through
    // the self entry; the floors carry no entry, and a corrupt root config
    // is still a file — without this guard the floor would rediscover its
    // own root and merge it as a nested one.
    let base = normalize(config_dir.parent().unwrap_or(config_dir));
    let mut visited = 0usize;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        visited += 1;
        if visited > NESTED_ROOT_WALK_BUDGET {
            break;
        }
        let mut children: Vec<PathBuf> = fs::read_dir(&current)
            .map(|listing| {
                listing
                    .filter_map(std::result::Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        children.sort();
        // DFS pre-order in alphabetical order — the locator's recursion
        // (`_createContextRootsIn` iterates sorted children) — so the
        // first-wins owner of a duplicated name is the discovered first.
        for child in children.into_iter().rev() {
            if child
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with('.'))
            {
                continue;
            }
            stack.push(child);
        }
        // The nested-root trigger: own pubspec, own resolution artifacts.
        if !current.join("pubspec.yaml").is_file()
            || !current.join(".dart_tool/package_config.json").is_file()
        {
            continue;
        }
        // One spelling universe with the config's resolved roots; the walk
        // starts canonical, and a symlinked candidate resolves too.
        let Ok(target) = current.canonicalize() else {
            continue;
        };
        let target = normalize(&target);
        if target == base || taken_roots.contains(&target) || !added_roots.insert(target.clone()) {
            continue;
        }
        // The root itself is a context root however its entries fare below:
        // the URI table keys universes by root, not by merged entry.
        discovered_roots.push(target.clone());
        let nested_config_dir = target.join(".dart_tool");
        let nested_config = fs::read_to_string(nested_config_dir.join("package_config.json"))
            .ok()
            .and_then(|text| PackageConfig::parse(&text).ok());
        match nested_config {
            // The local resolution merges in full — the oracle analyzes the
            // nested root against its own parsed config
            // (`parsePackageConfigJsonFile` under `_createWorkspace`).
            Some(nested) => {
                for entry in nested.packages {
                    if taken_names.contains(entry.name.as_str())
                        || !added_names.insert(entry.name.clone())
                    {
                        continue;
                    }
                    // A name outside the reader grammar or an unresolvable
                    // `rootUri` is one broken entry in one nested root, not
                    // an assembly defect: skip the entry, keep the rest.
                    let Ok(root) = entry.resolve_root(&nested_config_dir) else {
                        continue;
                    };
                    let root = normalize(&root);
                    // The root dedup exempts the discovered root itself: the
                    // self entry lives exactly there, and the claim above
                    // already cleared it against outer and sibling roots.
                    if root != target
                        && (taken_roots.contains(&root) || !added_roots.insert(root.clone()))
                    {
                        continue;
                    }
                    let merged = PackageConfigEntry {
                        root_uri: nested_root_uri(&base, &root),
                        package_uri: entry.package_uri,
                        language_version: entry.language_version,
                        ..entry
                    };
                    // The resolution faces reject the whole config on one
                    // invalid entry; the merge must never turn a nested
                    // root's broken entry into an assembly refusal.
                    if entry_resolves(&merged, &base) {
                        entries.push(merged);
                    }
                }
            }
            // The local config is unreadable or floors at parse: fall back
            // to the pubspec-derived identity entry (the name, the root, the
            // sdk bound) so the nested package itself still attributes.
            None => {
                let Ok(spec) = load_pubspec(&target) else {
                    continue;
                };
                if taken_names.contains(spec.name.as_str())
                    || !added_names.insert(spec.name.clone())
                {
                    continue;
                }
                let Ok(relative) = target.strip_prefix(&base) else {
                    continue;
                };
                entries.push(PackageConfigEntry {
                    name: spec.name.clone(),
                    root_uri: relative_root_uri(relative),
                    package_uri: Some("lib/".to_owned()),
                    language_version: Some(LanguageVersion::from_sdk_constraint(
                        spec.environment.sdk.as_ref(),
                    )),
                    additional_properties: BTreeMap::new(),
                });
            }
        }
    }
    if entries.is_empty() {
        return (config, discovered_roots);
    }
    let mut extended = (*config).clone();
    extended.packages.extend(entries);
    (Arc::new(extended), discovered_roots)
}

/// The `rootUri` for a merged nested-config entry: a relative URI path from
/// the merged config's directory (`"../example"`) when the resolved root
/// sits under it, an absolute `file:` URI when it lives outside (mock and
/// cache-style roots). The raw spelling rides `resolve_root`'s
/// percent-decode, so a directory name carrying an encoded `%` would
/// mis-decode — a spelling real package directories never carry.
fn nested_root_uri(base: &Path, root: &Path) -> String {
    match root.strip_prefix(base) {
        Ok(relative) => relative_root_uri(relative),
        Err(_) => absolute_file_root_uri(root),
    }
}

/// Whether a candidate merged entry survives [`PackageConfig::resolve`]'s
/// entry policies — the reader name grammar and the `packageUri` subtree
/// validation — checked on a throwaway one-entry config so a broken nested
/// entry is skipped instead of flooring the whole assembly.
fn entry_resolves(entry: &PackageConfigEntry, config_dir: &Path) -> bool {
    PackageConfig {
        packages: vec![entry.clone()],
        generator: None,
        generator_version: None,
        additional_properties: BTreeMap::new(),
    }
    .resolve(config_dir)
    .is_ok()
}

/// The `rootUri` for a merged nested-config entry: a relative URI path from
/// the config's directory (`"../example"`). The raw spelling rides
/// `resolve_root`'s percent-decode, so a directory name carrying an encoded
/// `%` would mis-decode — a spelling real package directories never carry.
fn relative_root_uri(relative: &Path) -> String {
    let mut uri = String::from("../");
    for (index, component) in relative.components().enumerate() {
        if index > 0 {
            uri.push('/');
        }
        uri.push_str(&component.as_os_str().to_string_lossy());
    }
    uri
}

/// The absolute `file:` spelling of a package root outside the merged
/// config's directory tree, percent-encoded over the spec's unreserved set
/// (`PackageConfigFileBuilder.toContent` shape; `resolve_root` decodes the
/// escapes back into the same path).
fn absolute_file_root_uri(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut uri = String::from("file://");
    for (index, segment) in text.split('/').enumerate() {
        if index > 0 {
            uri.push('/');
        }
        for byte in segment.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                uri.push(byte as char);
            } else {
                uri.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    uri
}

#[cfg(test)]
pub(crate) mod test_fixture {
    //! The throwaway pub workspace + synthetic dart:core-only SDK the
    //! engine-backed command tests analyze — the same assembly the CLI
    //! tests' `analyze_fixture` pins and the dartq-engine integration
    //! fixture (tests/common/mod.rs) shapes.

    use std::fs;
    use std::path::PathBuf;

    /// Writes the workspace faces plus `libraries` (path relative to the
    /// root, content) and returns the root. `tag` namespaces the temp dir.
    pub(crate) fn workspace(tag: &str, libraries: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!("dq_cmd_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let write = |relative: &str, content: &str| {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(path, content).expect("file");
        };
        write(
            "pubspec.yaml",
            "name: fixture\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\n",
        );
        write(
            "pubspec.lock",
            "packages: {}\nsdks:\n  dart: \">=3.5.0 <4.0.0\"\n",
        );
        write(
            ".dart_tool/package_config.json",
            // The pub-writer shape: pub always emits `packageUri: "lib/"`
            // (upstream pub source, lib/src/entrypoint.dart:511) — without
            // it the reader contract anchors the source root at the
            // package root itself (package_config_json.dart:152), and no
            // `package:` URI addresses the `lib/` members.
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.5"}], "generator": "pub", "generatorVersion": "3.13.1"}"#,
        );
        write("sdk/version", "3.13.1\n");
        write(
            "sdk/lib/libraries.json",
            r#"{"vm": {"libraries": {"core": {"uri": "core/core.dart"}}}}"#,
        );
        write(
            "sdk/lib/_internal/allowed_experiments.json",
            r#"{"version": 1, "experimentSets": {"sdkExperiments": []}, "sdk": {"default": {"experimentSet": "sdkExperiments"}}, "packages": {}}"#,
        );
        for (relative, content) in libraries {
            write(relative, content);
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixture::workspace;
    use super::*;
    use dartq_pub::DepKind;
    use filetime::{FileTime, set_file_mtime};

    const MEMBER_PUBSPEC: &str =
        "name: a\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\nresolution: workspace\n";
    // Overrides may not target workspace packages (package.dart:531-555),
    // so the override names a package outside the member set — the payload
    // the pre-workspace assembly silently dropped.
    const ROOT_OVERRIDES: &str = "dependency_overrides:\n  ext:\n    path: ../ext\n";

    /// Pins the mtime chain the freshness face reads: `pubspec.yaml` strictly
    /// older than `pubspec.lock`, and the config no older than the lock.
    /// Files written within one filesystem timestamp tick tie, and a tie
    /// reads as stale. The content baseline excuses that only when every
    /// entry's pubspec is readable, so a config with a missing entry (the
    /// ghost fixtures) depends on these mtimes alone.
    fn pin_mtime_chain(root: &Path) {
        let at = |secs| FileTime::from_unix_time(secs, 0);
        set_file_mtime(root.join("pubspec.yaml"), at(1_000)).expect("pubspec mtime");
        set_file_mtime(root.join("pubspec.lock"), at(2_000)).expect("lock mtime");
        set_file_mtime(root.join(".dart_tool/package_config.json"), at(3_000))
            .expect("config mtime");
    }

    /// Turns the standalone fixture into a pub workspace: root declares
    /// `packages/a`, the member opts in, and the root's overrides file
    /// carries a path override — the faces `engine_config` must honor.
    fn member_fixture(tag: &str) -> PathBuf {
        let root = workspace(tag, &[]);
        fs::write(
            root.join("pubspec.yaml"),
            "name: fixture\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\nworkspace:\n  - packages/a\n",
        )
        .expect("root pubspec");
        fs::write(root.join("pubspec_overrides.yaml"), ROOT_OVERRIDES).expect("overrides");
        fs::create_dir_all(root.join("packages/a")).expect("member dir");
        fs::write(root.join("packages/a/pubspec.yaml"), MEMBER_PUBSPEC).expect("member pubspec");
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "languageVersion": "3.5"}, {"name": "a", "rootUri": "../packages/a", "languageVersion": "3.5"}], "generator": "pub"}"#,
        )
        .expect("config");
        root
    }

    /// Extends the member fixture with the P3-4 shape: the root depends on
    /// member `a`, which path-depends on non-member `b`, which path-depends
    /// back on the root package — the hop whose edges the member-only
    /// seeding dropped.
    fn path_dep_fixture(tag: &str) -> PathBuf {
        let root = member_fixture(tag);
        fs::write(
            root.join("pubspec.yaml"),
            "name: fixture\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\nworkspace:\n  - packages/a\ndependencies:\n  a:\n    path: packages/a\n",
        )
        .expect("root pubspec");
        fs::write(
            root.join("packages/a/pubspec.yaml"),
            "name: a\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\nresolution: workspace\ndependencies:\n  b:\n    path: ../b\n",
        )
        .expect("member pubspec");
        fs::create_dir_all(root.join("packages/b")).expect("path dep dir");
        fs::write(
            root.join("packages/b/pubspec.yaml"),
            "name: b\nversion: 0.1.0\ndependencies:\n  fixture:\n    path: ../../\n",
        )
        .expect("path dep pubspec");
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "languageVersion": "3.5"}, {"name": "a", "rootUri": "../packages/a", "languageVersion": "3.5"}, {"name": "b", "rootUri": "../packages/b", "languageVersion": "3.5"}], "generator": "pub"}"#,
        )
        .expect("config");
        root
    }

    /// Stale resolution: exactly one advisory, carrying the reason — and
    /// the assembly still succeeds (advisory, not refusal). The trigger is
    /// a config entry whose package directory has no pubspec: the only
    /// freshness faces the in-run content baseline cannot excuse
    ///, so an mtime touch no longer stales — see
    /// [`touched_resolution_stays_fresh_with_baseline`].
    #[test]
    fn stale_workspace_reports_exactly_one_advisory() {
        let root = workspace("ws_stale", &[]);
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "languageVersion": "3.5"}, {"name": "ghost", "rootUri": "../ghost", "languageVersion": "3.5"}], "generator": "pub", "generatorVersion": "3.13.1"}"#,
        )
.expect("config");
        pin_mtime_chain(&root);

        let root = root.canonicalize().expect("root");
        let (_, _, _, _, advisory, _) = package_assembly(&root).expect("assembly");
        let advisory = advisory.expect("stale");
        let WorkspaceAdvisory::Stale(stale) = &advisory else {
            panic!("stale advisory, got {advisory:?}")
        };
        assert_eq!(
            stale.reasons,
            vec![StaleReason::PackageDirMissing {
                package: "ghost".into(),
            }]
        );
        assert!(advisory.message().contains("run `dart pub get`"));

        fs::remove_dir_all(&root).ok();
    }

    /// Fresh chain: zero advisories — the assembly is silent.
    #[test]
    fn fresh_workspace_reports_no_advisory() {
        let root = workspace("ws_fresh_adv", &[]);
        set_file_mtime(
            root.join("pubspec.yaml"),
            FileTime::from_unix_time(1_000, 0),
        )
        .expect("set mtime");
        set_file_mtime(
            root.join("pubspec.lock"),
            FileTime::from_unix_time(2_000, 0),
        )
        .expect("set mtime");
        set_file_mtime(
            root.join(".dart_tool/package_config.json"),
            FileTime::from_unix_time(3_000, 0),
        )
        .expect("set mtime");

        let root = root.canonicalize().expect("root");
        let (_, _, _, _, advisory, _) = package_assembly(&root).expect("assembly");
        assert!(advisory.is_none(), "unexpected: {advisory:?}");

        fs::remove_dir_all(&root).ok();
    }

    /// A config predating the workspace (the member has no config entry):
    /// the membership finding rides the same single advisory, and the
    /// member is simply outside the analysis universe.
    #[test]
    fn membership_findings_ride_the_advisory() {
        let root = member_fixture("ws_member_finding");
        // Drop the member entry — a hand-edited config passing the mtime
        // chain is still flagged.
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "languageVersion": "3.5"}], "generator": "pub"}"#,
        )
        .expect("config");
        // Deterministic fresh chain, overrides file included.
        let old = FileTime::from_unix_time(1_000, 0);
        set_file_mtime(root.join("pubspec.yaml"), old).expect("set mtime");
        set_file_mtime(root.join("pubspec_overrides.yaml"), old).expect("set mtime");
        set_file_mtime(
            root.join("pubspec.lock"),
            FileTime::from_unix_time(2_000, 0),
        )
        .expect("set mtime");
        set_file_mtime(
            root.join(".dart_tool/package_config.json"),
            FileTime::from_unix_time(3_000, 0),
        )
        .expect("set mtime");

        let root = root.canonicalize().expect("root");
        let (_, _, _, _, advisory, _) = package_assembly(&root).expect("assembly");
        let advisory = advisory.expect("member finding");
        let WorkspaceAdvisory::Stale(stale) = &advisory else {
            panic!("stale advisory, got {advisory:?}")
        };
        assert_eq!(
            stale.reasons,
            vec![StaleReason::MemberMissingFromConfig { name: "a".into() }]
        );

        fs::remove_dir_all(&root).ok();
    }

    /// The advisory names its config: `config_path` is the workspace's
    /// `package_config.json` (canonical) — the output faces' row anchor.
    #[test]
    fn advisory_names_the_config_path() {
        let root = workspace("ws_adv_path", &[]);
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "languageVersion": "3.5"}, {"name": "ghost", "rootUri": "../ghost", "languageVersion": "3.5"}], "generator": "pub", "generatorVersion": "3.13.1"}"#,
        )
.expect("config");
        pin_mtime_chain(&root);

        let root = root.canonicalize().expect("root");
        let (_, _, _, _, advisory, _) = package_assembly(&root).expect("assembly");
        assert_eq!(
            advisory.expect("stale").config_path(),
            root.join(".dart_tool/package_config.json")
        );

        fs::remove_dir_all(&root).ok();
    }

    /// The `--packages` override seam (#938): a missing file is the
    /// usage-tier refusal the dartdev CLI ships (`The file doesn't exist:
    /// {path}`, analyze.dart's packagesFile check); an override over a
    /// pubspec-less directory is refused (dartq's package table is
    /// workspace-assembled); a real override supplies the resolution input
    /// in place of `.dart_tool/package_config.json`, its directory the
    /// `rootUri` base.
    #[test]
    fn packages_override_pins_usage_and_resolution_faces() {
        let root = workspace("pkgs_override", &[]);

        // Missing file: the usage error, verbatim.
        let missing = root.join("absent.json");
        let error = package_assembly_with(&root, Some(&missing), None).expect_err("missing");
        assert!(
            error
                .to_string()
                .contains(&format!("The file doesn't exist: {}", missing.display())),
            "{error}"
        );

        // An override with no pubspec anywhere: refused, not degraded.
        let bare = std::env::temp_dir().join(format!("dq_cmd_pkgs_bare_{}", std::process::id()));
        fs::create_dir_all(&bare).expect("bare dir");
        let config = bare.join("custom.json");
        fs::write(
            &config,
            r#"{"configVersion": 2, "packages": [], "generator": "pub"}"#,
        )
        .expect("config");
        let error = package_assembly_with(&bare, Some(&config), None).expect_err("no pubspec");
        assert!(error.to_string().contains("no pubspec above"), "{error}");

        // A real override: the config comes from the given path (the
        // workspace's own `.dart_tool` config is not consulted) and the
        // entry roots resolve against the override's directory.
        let other = root.join("other");
        fs::create_dir_all(&other).expect("other dir");
        let config = other.join("custom.json");
        fs::write(
            &config,
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "languageVersion": "3.5"}], "generator": "pub"}"#,
        )
        .expect("config");
        let (packages, _, config_dir, _, advisory, _) =
            package_assembly_with(&root, Some(&config), None).expect("override assembly");
        assert_eq!(config_dir, other, "the override's directory");
        assert!(packages.get("fixture").is_some(), "the override's entries");
        assert!(
            advisory.is_none(),
            "no stale advisory without pubspec.lock staleness: {advisory:?}"
        );

        fs::remove_dir_all(&root).ok();
        fs::remove_dir_all(&bare).ok();
    }

    /// The `--packages` parent hardening: the no-parent spellings (`/`,
    /// the empty path) are the usage-tier error, not a panic. The
    /// assembly's `is_file` guard refuses those first, so the arm is only
    /// reachable at this seam.
    #[test]
    fn packages_override_without_parent_is_the_error_row() {
        let error = override_parent(Path::new("/")).expect_err("no parent");
        assert!(error.to_string().contains("path has no parent"), "{error}");
    }

    /// The TOCTOU degrade: an unparseable-pubspec finding whose
    /// nearest-pubspec walk comes up empty (the file vanished mid-run)
    /// takes the no-root posture — the bare floor's advisory without
    /// `--packages`, the usage refusal with it — never a panic.
    #[test]
    fn pubspec_vanished_midrun_takes_the_no_root_posture() {
        let bare = std::env::temp_dir().join(format!("dq_cmd_ws_noroot_{}", std::process::id()));
        fs::create_dir_all(&bare).expect("bare dir");

        let floor = no_root_posture(&bare, false).expect("bare floor");
        let AssemblyBody::Floor((_, _, _, _, advisory, _)) = floor else {
            panic!("bare floor, got a Resolved body")
        };
        assert!(
            matches!(advisory, Some(WorkspaceAdvisory::MissingConfig(_))),
            "{advisory:?}"
        );

        let Err(error) = no_root_posture(&bare, true) else {
            panic!("expected the usage refusal")
        };
        assert!(error.to_string().contains("no pubspec above"), "{error}");

        fs::remove_dir_all(&bare).ok();
    }

    /// The `--enable-experiment` known-check (#938): `no-` prefixes strip
    /// before the known-feature test, known flags pass through, and unknown
    /// names are the usage error the dartdev CLI ships
    /// (`Unknown experiment(s): 'x', 'y'`).
    #[test]
    fn unknown_experiments_are_usage_errors() {
        let root = workspace("experiments", &[]);
        let overrides = AnalyzeOverrides {
            packages: None,
            experiments: vec!["variance".to_owned(), "no-wildcard-variables".to_owned()],
        };
        // The known flags pass the check and the full config builds over
        // the fixture's synthetic SDK — including the flags in the config
        // (the CLI context base, #936's replace posture consumes them).
        let (config, _, _) =
            engine_config_with_overrides(&root, Some(&root.join("sdk")), &overrides)
                .expect("known flags");
        assert_eq!(config.experiments, overrides.experiments);

        let unknown = AnalyzeOverrides {
            packages: None,
            experiments: vec!["not-a-real-flag".to_owned()],
        };
        let Err(error) = engine_config_with_overrides(&root, None, &unknown) else {
            panic!("unknown flag");
        };
        assert_eq!(
            error.to_string(),
            "Unknown experiment(s): 'not-a-real-flag'"
        );

        let mixed = AnalyzeOverrides {
            packages: None,
            experiments: vec![
                "variance".to_owned(),
                "nope-one".to_owned(),
                "nope-two".to_owned(),
            ],
        };
        let Err(error) = engine_config_with_overrides(&root, None, &mixed) else {
            panic!("mixed flags");
        };
        assert_eq!(
            error.to_string(),
            "Unknown experiment(s): 'nope-one', 'nope-two'"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// The advisory's code is the reserved registry row, TOOL-typed — the
    /// `dartq/*` namespace sits outside the official value set, so emitting
    /// it cannot move the differential Jaccard.
    #[test]
    fn advisory_code_is_the_reserved_registry_row() {
        let info = dartq_diagnostics::CodeRegistry::builtin()
            .get(StaleConfigAdvisory::CODE)
            .expect("reserved code");
        assert_eq!(info, dartq_diagnostics::DARTQ_PACKAGE_CONFIG_OUT_OF_DATE);
        assert_eq!(info.name, "dartq/package_config_out_of_date");
        assert_eq!(info.machine, "DARTQ/PACKAGE_CONFIG_OUT_OF_DATE");
        assert_eq!(info.dtype, dartq_diagnostics::DiagnosticType::Tool);
    }

    /// The workspace-assembly pin: pointing at a MEMBER assembles the
    /// ROOT's artifacts over the resolved member set, with the root's
    /// `pubspec_overrides.yaml` applied — the shapes the pre-workspace
    /// assembly dropped (a misleading `dart pub get` error, an
    /// override-free graph).
    /// An orphan `resolution: workspace` member — no root above includes
    /// it — floors at its own pubspec instead of refusing: the analyzer
    /// roots its context at the nearest pubspec and analyzes (pub's root
    /// walk refusal is pub's, never `dart analyze`'s; oracle-probed: the
    /// member's rows report with the error exit).
    #[test]
    fn orphan_workspace_member_floors_at_its_own_pubspec() {
        let root = workspace("ws_orphan", &[]);
        fs::write(root.join("pubspec.yaml"), MEMBER_PUBSPEC).expect("orphan pubspec");
        let (config, dir) =
            engine_config(&root, Some(&root.join("sdk"))).expect("orphan member assembles");
        let root = root.canonicalize().expect("root");
        assert_eq!(dir, root, "the pointed-at dir");
        assert_eq!(
            config.config_dir,
            root.join(".dart_tool"),
            "its own artifacts"
        );
    }

    #[test]
    fn member_dir_assembles_over_the_root_workspace() {
        let root = member_fixture("ws_member");
        let member = root.join("packages/a");
        let (config, dir) = engine_config(&member, Some(&root.join("sdk"))).expect("assembly");
        let root = root.canonicalize().expect("root");

        assert_eq!(dir, root.join("packages/a"), "the pointed-at dir");
        assert_eq!(
            config.config_dir,
            root.join(".dart_tool"),
            "the root's artifacts"
        );
        assert!(
            config.packages.is_workspace_member("a"),
            "the graph carries the member set"
        );

        let (_, _, pubspec, _) =
            load_workspace_faces(&root, &root.join(".dart_tool/package_config.json"))
                .expect("faces");
        assert!(
            pubspec.dependency_overrides.contains_key("ext"),
            "the root pubspec is overrides-aware"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// The P3-4 pin: a non-member path dep contributes its own dependency
    /// edges once its pubspec is seeded — `b -> fixture` below member `a` —
    /// while the member-only seeding dropped everything below `b`.
    #[test]
    fn non_member_path_dep_edges_reach_the_graph() {
        let root = path_dep_fixture("ws_path_dep");
        let member = root.join("packages/a");
        let workspace = find_workspace_root(&member).expect("layout");
        let config_dir = workspace.root.join(".dart_tool");
        let (config, lock, pubspec, _) =
            load_workspace_faces(&workspace.root, &config_dir.join("package_config.json"))
                .expect("faces");
        let (extra_pubspecs, member_names) = assemble_extra_pubspecs(&workspace, &pubspec);
        let graph = build_graph(
            &config,
            &lock,
            &pubspec,
            &extra_pubspecs,
            Some(&member_names),
            &config_dir,
        )
        .expect("graph");

        let kind = |from: &str, to: &str| {
            graph
                .edges
                .iter()
                .find(|edge| edge.from.0 == from && edge.to.0 == to)
                .map(|edge| edge.kind)
        };
        assert_eq!(kind("fixture", "a"), Some(DepKind::Direct));
        assert_eq!(kind("a", "b"), Some(DepKind::Direct));
        // The new edge: b's own dependency, previously dropped.
        assert_eq!(kind("b", "fixture"), Some(DepKind::Direct));
        assert_eq!(member_names, vec!["a".to_owned()], "b is not a member");

        fs::remove_dir_all(&root).ok();
    }

    /// The degraded floor (#759, oracle parity): no `package_config.json`
    /// anywhere no longer refuses — the context opens as a single package
    /// rooted at the pubspec directory (self name, pubspec sdk lower bound
    /// as the language version) over an EMPTY `package:` map, with the
    /// missing-config advisory anchored at the path `dart pub get` would
    /// materialize. The oracle's no-config run emits `uri_does_not_exist`
    /// for every `package:` import plus the usual cascades; the empty map
    /// is what makes dartq's resolution face produce exactly that.
    #[test]
    fn missing_config_degrades_to_single_package_context() {
        let root = workspace("ws_no_config", &[("lib/main.dart", "var ok = 1;\n")]);
        fs::remove_file(root.join(".dart_tool/package_config.json")).expect("drop config");

        let root = root.canonicalize().expect("root");
        let (config, dir, advisory) =
            engine_config_with_advisory(&root, Some(&root.join("sdk"))).expect(
                "no config degrades, it does not refuse (oracle ContextLocator BasicWorkspace floor)",
            );
        assert_eq!(dir, root, "the pointed-at dir");

        // The resolution face is the empty map: every `package:` URI is an
        // unknown package (the oracle's `Packages.empty`).
        assert!(
            config.pub_config.packages.is_empty(),
            "the package: map must be empty"
        );
        // The self package still attributes, at its pubspec's sdk lower
        // bound — the value pub would write as `languageVersion`.
        let identity = config
            .packages
            .containing(&root.join("lib/main.dart"))
            .expect("self package attribution");
        assert_eq!(identity.name.as_str(), "fixture");
        let version = identity.language_version.expect("pubspec sdk bound");
        assert_eq!((version.major(), version.minor()), (3, 5));

        // The advisory: the missing-config sibling, anchored at the path
        // `dart pub get` would write.
        let advisory = advisory.expect("missing-config advisory");
        assert_eq!(
            advisory,
            WorkspaceAdvisory::MissingConfig(root.join(".dart_tool/package_config.json"))
        );
        assert_eq!(advisory.code().machine, "DARTQ/PACKAGE_CONFIG_MISSING");
        // The lowercase registry row, pinned against drift (#2388) — the
        // machine form above does not catch a `name` rename.
        assert_eq!(advisory.code().name, "dartq/package_config_missing");
        assert_eq!(
            advisory.code().dtype,
            dartq_diagnostics::DiagnosticType::Tool
        );
        assert!(advisory.message().contains("run `dart pub get`"));

        fs::remove_dir_all(&root).ok();
    }

    /// The bare floor: no pubspec anywhere — the oracle's path-local
    /// `BasicWorkspace` (`Packages.empty`). A bare context opens with no
    /// packages at all (per-file language version falls to the workspace
    /// default) and the same missing-config advisory.
    #[test]
    fn bare_directory_opens_a_bare_context() {
        // The fixture's synthetic SDK backs the engine; the pub faces are
        // all dropped, leaving a bare directory.
        let bare = workspace("ws_bare", &[]);
        fs::remove_file(bare.join("pubspec.yaml")).expect("drop pubspec");
        fs::remove_file(bare.join("pubspec.lock")).expect("drop lock");
        fs::remove_file(bare.join(".dart_tool/package_config.json")).expect("drop config");

        let bare = bare.canonicalize().expect("bare");
        let (config, dir, advisory) = engine_config_with_advisory(&bare, Some(&bare.join("sdk")))
            .expect("no pubspec degrades to the bare floor (oracle BasicWorkspace, no refusal)");
        assert_eq!(dir, bare);
        assert_eq!(config.packages.len(), 0, "no self package");
        assert!(config.packages.root().is_none());
        assert_eq!(
            config.pub_config.packages,
            [] as [dartq_pub::PackageConfigEntry; 0]
        );
        assert_eq!(
            advisory.expect("advisory").config_path(),
            bare.join(".dart_tool/package_config.json")
        );

        fs::remove_dir_all(&bare).ok();
    }

    /// The chunked-conformance shape backing the mock-package faces: a bare
    /// analyzed tree (no pubspec on the ancestor chain) holding independent
    /// package roots, each with its own `package_config.json` whose mock
    /// entries live OUTSIDE the tree at absolute `file:` rootUris. The
    /// locator analyzes each root against its own parsed config
    /// (`context_locator.dart` `_createContextRoots` splitting on the local
    /// packages file, `_createWorkspace` parsing it), so `package:ffi`-style
    /// imports resolve there; the bare floor's empty map must not floor them
    /// into `uri_does_not_exist`. Pins the merged resolution: both roots'
    /// entries join the URI face with the absolute roots decoded back to the
    /// mock directories, the alphabetically first root claims the duplicated
    /// self name against its own root (the rebase), and the `MissingConfig`
    /// advisory stays (the analyzed root itself has no config).
    #[test]
    fn bare_floor_merges_nested_case_root_resolutions() {
        let chunk = workspace("ws_chunk_roots", &[]);
        fs::remove_file(chunk.join("pubspec.yaml")).expect("drop pubspec");
        fs::remove_file(chunk.join("pubspec.lock")).expect("drop lock");
        fs::remove_file(chunk.join(".dart_tool/package_config.json")).expect("drop config");
        let chunk = chunk.canonicalize().expect("chunk");
        // The mocks tree sits outside the analyzed tree, like the harness's
        // shared mock packages.
        let mocks = chunk
            .parent()
            .expect("temp parent")
            .join(format!("ws_chunk_mocks_{}", std::process::id()));
        for name in ["ffi", "meta"] {
            fs::create_dir_all(mocks.join(name).join("lib")).expect("mock layout");
            fs::write(
                mocks.join(name).join("lib").join(format!("{name}.dart")),
                "var x = 1;\n",
            )
            .expect("mock source");
        }
        let case_config = |mock: &str| {
            format!(
                r#"[{{"name": "test", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.13"}}, {{"name": "{mock}", "rootUri": "file://{}/{}", "packageUri": "lib/", "languageVersion": "3.13"}}]"#,
                mocks.display(),
                mock
            )
        };
        for (index, mock) in [("0", "ffi"), ("1", "meta")] {
            let root = chunk.join(index);
            fs::create_dir_all(root.join("lib")).expect("case lib");
            fs::create_dir_all(root.join(".dart_tool")).expect("case dart_tool");
            fs::write(root.join("pubspec.yaml"), "name: test\n").expect("case pubspec");
            fs::write(root.join("lib/test.dart"), "var x = 1;\n").expect("case source");
            fs::write(
                root.join(".dart_tool/package_config.json"),
                format!(
                    r#"{{"configVersion": 2, "packages": {}, "generator": "pub"}}"#,
                    case_config(mock)
                ),
            )
            .expect("case config");
        }

        let (config, dir, advisory) = engine_config_with_advisory(&chunk, Some(&chunk.join("sdk")))
            .expect("the bare floor still assembles");
        assert_eq!(dir, chunk);
        assert!(
            matches!(advisory, Some(WorkspaceAdvisory::MissingConfig(_))),
            "the analyzed root itself carries no config: {advisory:?}"
        );

        let resolved = config
            .pub_config
            .resolve(&chunk.join(".dart_tool"))
            .expect("the merged config resolves");
        let by_name: BTreeMap<&str, _> = resolved
            .iter()
            .map(|package| (package.name.as_str(), package))
            .collect();
        assert_eq!(by_name["ffi"].lib_dir, normalize(&mocks.join("ffi/lib")));
        assert_eq!(by_name["meta"].lib_dir, normalize(&mocks.join("meta/lib")));
        // The duplicated self name goes to the alphabetically first root —
        // rebased against that root's own `.dart_tool/`, not the chunk root.
        assert_eq!(by_name["test"].root, normalize(&chunk.join("0")));
        // BOTH discovered roots still reach the engine: the merged config
        // cannot hold two `test` identities, so the URI table's per-context
        // universes key off this root list — a dropped entry must not drop
        // the context (the oracle splits each sibling into its own root).
        assert_eq!(
            config.context_roots,
            vec![normalize(&chunk.join("0")), normalize(&chunk.join("1"))],
            "every same-named sibling root threads through as a context root"
        );
        // The floor's attribution face now mirrors the oracle's per-context
        // split: each case file attributes to its own root's `test`
        // identity at that root's language version.
        let identity = config
            .packages
            .containing(&chunk.join("0/lib/test.dart"))
            .expect("case file attributes to its own context root");
        assert_eq!(identity.name.as_str(), "test");
        assert_eq!(
            identity.language_version.map(|v| (v.major(), v.minor())),
            Some((3, 13))
        );

        fs::remove_dir_all(&chunk).ok();
        fs::remove_dir_all(&mocks).ok();
    }

    /// The version-gate face of the chunked-conformance floor: sibling case
    /// roots sharing the self-package name `test` each carry their own
    /// `languageVersion` (the `//- language:` marker's channel), so a file
    /// under a `2.19` root analyzes at 2.19 — patterns-era code gated off —
    /// while its `3.13` sibling stays modern, and a file outside every case
    /// root keeps the bare floor's ownerless default.
    #[test]
    fn bare_floor_case_files_attribute_at_their_own_language_versions() {
        let chunk = workspace("ws_case_versions", &[]);
        fs::remove_file(chunk.join("pubspec.yaml")).expect("drop pubspec");
        fs::remove_file(chunk.join("pubspec.lock")).expect("drop lock");
        fs::remove_file(chunk.join(".dart_tool/package_config.json")).expect("drop config");
        let chunk = chunk.canonicalize().expect("chunk");
        let case_config = |version: &str| {
            format!(
                r#"{{"configVersion": 2, "packages": [{{"name": "test", "rootUri": "../", "packageUri": "lib/", "languageVersion": "{version}"}}], "generator": "pub"}}"#
            )
        };
        for (index, version) in [("0", "2.19"), ("1", "3.13")] {
            let root = chunk.join(index);
            fs::create_dir_all(root.join("lib")).expect("case lib");
            fs::create_dir_all(root.join(".dart_tool")).expect("case dart_tool");
            fs::write(root.join("pubspec.yaml"), "name: test\n").expect("case pubspec");
            fs::write(root.join("lib/test.dart"), "var x = 1;\n").expect("case source");
            fs::write(
                root.join(".dart_tool/package_config.json"),
                case_config(version),
            )
            .expect("case config");
        }
        fs::write(chunk.join("loose.dart"), "var loose = 1;\n").expect("loose file");

        let (config, _, _) = engine_config_with_advisory(&chunk, Some(&chunk.join("sdk")))
            .expect("the bare floor assembles");
        let version_at = |path: &str| {
            config
                .packages
                .containing(&chunk.join(path))
                .map(|identity| identity.language_version.map(|v| (v.major(), v.minor())))
        };
        assert_eq!(
            version_at("0/lib/test.dart"),
            Some(Some((2, 19))),
            "the 2.19 root's own version"
        );
        assert_eq!(
            version_at("1/lib/test.dart"),
            Some(Some((3, 13))),
            "the same-named sibling's own version"
        );
        assert_eq!(
            version_at("loose.dart"),
            None,
            "outside every context root stays ownerless"
        );

        fs::remove_dir_all(&chunk).ok();
    }

    /// A case root whose own `package_config.json` cannot be parsed keeps
    /// the oracle's floor posture: its files attribute to no context
    /// package (the oracle floors that context's package set to
    /// `Packages.empty`), so the version face falls through to the bare
    /// default — the merge's pubspec-identity fallback feeds the URI face
    /// only, never the version face.
    #[test]
    fn bare_floor_unparseable_case_config_attributes_to_nothing() {
        let chunk = workspace("ws_case_badcfg", &[]);
        fs::remove_file(chunk.join("pubspec.yaml")).expect("drop pubspec");
        fs::remove_file(chunk.join("pubspec.lock")).expect("drop lock");
        fs::remove_file(chunk.join(".dart_tool/package_config.json")).expect("drop config");
        let chunk = chunk.canonicalize().expect("chunk");
        let root = chunk.join("0");
        fs::create_dir_all(root.join("lib")).expect("case lib");
        fs::create_dir_all(root.join(".dart_tool")).expect("case dart_tool");
        fs::write(root.join("pubspec.yaml"), "name: test\n").expect("case pubspec");
        fs::write(root.join("lib/test.dart"), "var x = 1;\n").expect("case source");
        fs::write(root.join(".dart_tool/package_config.json"), "not json")
            .expect("unparseable case config");

        let (config, _, _) = engine_config_with_advisory(&chunk, Some(&chunk.join("sdk")))
            .expect("the bare floor assembles");
        assert!(
            config
                .packages
                .containing(&chunk.join("0/lib/test.dart"))
                .is_none(),
            "no identity under an unparseable context config"
        );

        fs::remove_dir_all(&chunk).ok();
    }

    /// The degraded floor (pubspec present, config absent) splits nested
    /// roots the same way: a self-resolved directory under the analyzed
    /// tree attributes its files at its own `languageVersion`, not the
    /// enclosing pubspec's sdk bound.
    #[test]
    fn degraded_floor_nested_root_keeps_its_own_language_version() {
        let root = workspace("ws_degraded_nested", &[]);
        fs::remove_file(root.join(".dart_tool/package_config.json")).expect("drop config");
        fs::create_dir_all(root.join("case")).expect("nested dir");
        fs::write(
            root.join("case/pubspec.yaml"),
            "name: test\nenvironment:\n  sdk: ^2.19.0\n",
        )
        .expect("nested pubspec");
        fs::create_dir_all(root.join("case/.dart_tool")).expect("nested dart_tool");
        fs::write(
            root.join("case/.dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "test", "rootUri": "../", "packageUri": "lib/", "languageVersion": "2.19"}], "generator": "pub"}"#,
        )
        .expect("nested config");
        fs::create_dir_all(root.join("case/lib")).expect("nested lib");
        fs::write(root.join("case/lib/t.dart"), "var t = 1;\n").expect("nested file");
        fs::create_dir_all(root.join("lib")).expect("own lib");
        fs::write(root.join("lib/main.dart"), "var m = 1;\n").expect("own file");

        let root = root.canonicalize().expect("root");
        let (config, _, _) = engine_config_with_advisory(&root, Some(&root.join("sdk")))
            .expect("the degraded floor assembles");
        let version_at = |path: &Path| {
            config
                .packages
                .containing(path)
                .map(|identity| identity.language_version.map(|v| (v.major(), v.minor())))
        };
        assert_eq!(
            version_at(&root.join("case/lib/t.dart")),
            Some(Some((2, 19))),
            "the nested root's own version"
        );
        assert_eq!(
            version_at(&root.join("lib/main.dart")),
            Some(Some((3, 5))),
            "the enclosing pubspec bound still owns its own tree"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// The lock is optional (#759): config present, lock absent — the
    /// assembly succeeds with no advisory (no lock means no freshness
    /// comparison, not a staleness finding), and the config's entries still
    /// back the table.
    #[test]
    fn missing_lock_analyzes_without_advisory() {
        let root = workspace("ws_no_lock", &[]);
        fs::remove_file(root.join("pubspec.lock")).expect("drop lock");

        let root = root.canonicalize().expect("root");
        let (config, _, advisory) =
            engine_config_with_advisory(&root, Some(&root.join("sdk"))).expect("assembly");
        assert!(
            advisory.is_none(),
            "no lock is not an advisory: {advisory:?}"
        );
        assert_eq!(config.packages.len(), 1, "the config backs the table");

        fs::remove_dir_all(&root).ok();
    }

    /// The nested self-resolved package: `example/` carries its own
    /// pubspec (lower sdk bound) and its own `package_config.json` — its
    /// files attribute to the nested package at the nested pubspec's sdk
    /// lower bound, not the enclosing package's version, and its
    /// `package:` face joins the context universe (the single-context
    /// stand-in for the oracle's separate root, `context_locator.dart`
    /// `_createContextRoots`).
    #[test]
    fn nested_self_resolved_package_gets_its_own_language_version() {
        let root = workspace("ws_nested", &[("lib/main.dart", "var ok = 1;\n")]);
        fs::create_dir_all(root.join("example")).expect("example dir");
        fs::write(
            root.join("example/pubspec.yaml"),
            "name: example\nenvironment:\n  sdk: ^3.2.0\n",
        )
        .expect("example pubspec");
        fs::create_dir_all(root.join("example/.dart_tool")).expect("example dart_tool");
        fs::write(
            root.join("example/.dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "example", "rootUri": "../", "languageVersion": "3.2"}], "generator": "pub"}"#,
        )
.expect("example config");
        fs::create_dir_all(root.join("example/lib")).expect("example lib dir");
        fs::write(root.join("example/lib/main.dart"), "var nested = 1;\n").expect("nested file");

        let root = root.canonicalize().expect("root");
        let (config, _, _) =
            engine_config_with_advisory(&root, Some(&root.join("sdk"))).expect("assembly");

        let nested = config
            .packages
            .containing(&root.join("example/lib/main.dart"))
            .expect("nested attribution");
        assert_eq!(nested.name.as_str(), "example");
        let version = nested.language_version.expect("nested pubspec sdk bound");
        assert_eq!((version.major(), version.minor()), (3, 2));

        // The root's own files stay attributed to the root package at the
        // root config's version.
        let own = config
            .packages
            .containing(&root.join("lib/main.dart"))
            .expect("own attribution");
        assert_eq!(own.name.as_str(), "fixture");
        assert_eq!(
            own.language_version.map(|v| (v.major(), v.minor())),
            Some((3, 5))
        );

        // The nested package's own `package:` face resolves in the context
        // universe.
        assert!(
            config
                .pub_config
                .packages
                .iter()
                .any(|entry| entry.name == "example"),
            "the nested entry joins the resolution face"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// With `--packages` the locator's `_defaultPackageConfigFile`
    /// short-circuit keeps one root everywhere, so nested-root discovery
    /// is skipped: the nested file falls back to the enclosing config
    /// entry instead of gaining its own identity.
    #[test]
    fn packages_override_skips_nested_root_discovery() {
        let root = workspace("ws_nested_override", &[]);
        fs::create_dir_all(root.join("example")).expect("example dir");
        fs::write(
            root.join("example/pubspec.yaml"),
            "name: example\nenvironment:\n  sdk: ^3.2.0\n",
        )
        .expect("example pubspec");
        fs::create_dir_all(root.join("example/.dart_tool")).expect("example dart_tool");
        fs::write(
            root.join("example/.dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "example", "rootUri": "../", "languageVersion": "3.2"}], "generator": "pub"}"#,
        )
.expect("example config");
        fs::create_dir_all(root.join("example/lib")).expect("example lib dir");
        fs::write(root.join("example/lib/main.dart"), "var nested = 1;\n").expect("nested file");
        let other = root.join("other");
        fs::create_dir_all(&other).expect("other dir");
        let override_config = other.join("custom.json");
        fs::write(
            &override_config,
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "languageVersion": "3.5"}], "generator": "pub"}"#,
        )
.expect("override config");

        let root = root.canonicalize().expect("root");
        let (packages, _, _, _, _, _) =
            package_assembly_with(&root, Some(&override_config), None).expect("override assembly");
        let nested = packages
            .containing(&root.join("example/lib/main.dart"))
            .expect("enclosing attribution");
        assert_eq!(nested.name.as_str(), "fixture", "no nested identity added");
        assert_eq!(
            nested.language_version.map(|v| (v.major(), v.minor())),
            Some((3, 5))
        );

        fs::remove_dir_all(&root).ok();
    }

    /// The config-required tier's message source: `load_workspace_faces`'s
    /// missing-config line is the text [`package_assembly_strict`] refuses
    /// with (the `dartq compat` face's posture, through the shared body).
    #[test]
    fn compat_face_still_requires_the_config() {
        let root = workspace("ws_pubget", &[]);
        fs::remove_file(root.join(".dart_tool/package_config.json")).expect("drop config");
        let root = root.canonicalize().expect("root");
        let Err(error) = load_workspace_faces(&root, &root.join(".dart_tool/package_config.json"))
        else {
            panic!("compat's config requirement must hold")
        };
        assert_eq!(
            error.to_string(),
            format!(
                "no package config at {} (run `dart pub get`)",
                root.join(".dart_tool/package_config.json").display()
            )
        );
        fs::remove_dir_all(&root).ok();
    }

    /// A corrupt `package_config.json` — malformed JSON in every shape, or
    /// valid JSON with unusable content — degrades to the oracle's
    /// `Packages.empty` floor SILENTLY (packages.dart
    /// `parsePackageConfigJsonFile`: the read and `PackageConfig.parseString`
    /// sit inside one catch mapping every failure to `Packages.empty`): the
    /// assembly succeeds with the self package only, every `package:` import
    /// stays unresolved at its site, and NO advisory row fires (#2427 — the
    /// old `dartq/package_config_invalid` row was a pure invention under the
    /// (severity, code, file) gate).
    #[test]
    fn corrupt_config_degrades_to_empty_floor() {
        let variants = [
            // Bad token: bare word.
            "not json",
            // Truncated JSON.
            r#"{"configVersion": 2, "packages": [{"name": "x""#,
            // Trailing comma.
            r#"{"configVersion": 2, "packages": [],}"#,
            // Bad token: unquoted key.
            r#"{configVersion: 2, "packages": []}"#,
            // Empty file.
            "",
            // Valid JSON, unusable content.
            r#"{"configVersion": 2, "packages": "nope"}"#,
            r#"{"packages": []}"#,
            r#"{"configVersion": 2, "packages": [{"name": "x"}]}"#,
        ];
        for (index, variant) in variants.iter().enumerate() {
            let root = workspace("ws_corrupt", &[]);
            fs::write(root.join(".dart_tool/package_config.json"), variant)
                .expect("corrupt config");
            let root = root.canonicalize().expect("root");
            let (config, _, advisory) = engine_config_with_advisory(&root, Some(&root.join("sdk")))
                .expect(
                    "a corrupt config degrades, never refuses (the oracle analyzes with \
                     Packages.empty)",
                );
            assert!(
                config.pub_config.packages.is_empty(),
                "variant {index}: the Packages.empty floor"
            );
            assert_eq!(
                config.packages.len(),
                1,
                "variant {index}: the self package stays"
            );
            assert!(config.packages.get("fixture").is_some());
            assert!(
                advisory.is_none(),
                "variant {index}: zero rows for the config face, got {advisory:?}"
            );
            fs::remove_dir_all(&root).ok();
        }
    }

    /// Duplicate package names floor the whole config: the oracle's
    /// package-table builder reports the duplicate through `onError` and
    /// the analyzer's default handler throws, so the loader catch degrades
    /// to a silent `Packages.empty` — valid siblings do NOT survive
    /// (#2434 mixed-entry probe: two entries sharing a name, with distinct
    /// resolvable roots, leave BOTH unresolved). The assembly takes the
    /// advisory-less corrupt floor: self package only, every `package:`
    /// import unresolved, zero rows for the config face.
    #[test]
    fn duplicate_config_names_floor_the_config() {
        let root = workspace("ws_dupes", &[]);
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "languageVersion": "3.5"}, {"name": "fixture", "rootUri": "../elsewhere", "languageVersion": "3.5"}], "generator": "pub", "generatorVersion": "3.13.1"}"#,
        )
.expect("duplicate config");

        let root = root.canonicalize().expect("root");
        let (config, _, advisory) = engine_config_with_advisory(&root, Some(&root.join("sdk")))
            .expect("duplicate names degrade, never refuse (Packages.empty)");
        assert!(
            config.pub_config.packages.is_empty(),
            "the Packages.empty floor"
        );
        assert_eq!(config.packages.len(), 1, "the self package stays");
        assert!(config.packages.get("fixture").is_some());
        assert!(
            advisory.is_none(),
            "zero rows for the config face, got {advisory:?}"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// An entry-level percent-escape oddity is NOT a config defect: the
    /// oracle's `Uri.parse` re-encodes a bare `%` as `%25` and its path
    /// face decodes that back, so `../x%zz` resolves the directory
    /// literally named `x%zz`, and the entry's valid siblings resolve
    /// alongside it (#2434 probes v1/v2: the bare-`%` spelling and the
    /// re-encoded `%25` spelling produce identical output). The assembly
    /// keeps both entries and the table maps the escape package into the
    /// literal directory — exactly where the oracle looks.
    #[test]
    fn invalid_escape_entry_resolves_to_its_literal_directory() {
        let root = workspace("ws_escape", &[]);
        // The literal-`%` sibling the escape decodes to, with a pubspec so
        // the freshness face stays quiet.
        fs::create_dir_all(root.join("weird%zz")).expect("escape target dir");
        fs::write(
            root.join("weird%zz/pubspec.yaml"),
            "name: esc\nversion: 0.1.0\n",
        )
        .expect("escape target pubspec");
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "languageVersion": "3.5"}, {"name": "esc", "rootUri": "../weird%zz", "packageUri": "lib/", "languageVersion": "3.5"}], "generator": "pub", "generatorVersion": "3.13.1"}"#,
        )
        .expect("escape config");
        let old = FileTime::from_unix_time(1_000, 0);
        set_file_mtime(root.join("pubspec.yaml"), old).expect("set mtime");
        set_file_mtime(root.join("pubspec.lock"), old).expect("set mtime");
        set_file_mtime(
            root.join(".dart_tool/package_config.json"),
            FileTime::from_unix_time(3_000, 0),
        )
        .expect("set mtime");

        let root = root.canonicalize().expect("root");
        let (config, _, advisory) = engine_config_with_advisory(&root, Some(&root.join("sdk")))
            .expect("the escape entry survives, siblings resolve");
        assert_eq!(
            config.pub_config.packages.len(),
            2,
            "both entries stay in the table"
        );
        let config_dir = root.join(".dart_tool");
        let escape_root = config
            .pub_config
            .entry("esc")
            .expect("escape entry")
            .resolve_root(&config_dir)
            .expect("escapes resolve");
        assert_eq!(
            normalize(&escape_root),
            root.join("weird%zz"),
            "the literal-`%` directory is the escape's root"
        );
        assert!(
            config.packages.get("fixture").is_some(),
            "the good sibling's attribution survives"
        );
        assert!(
            advisory.is_none(),
            "an escape spelling is not a defect: {advisory:?}"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// A malformed `pubspec.lock` never aborts the assembly: the analyzer
    /// never reads the lock, so an unparseable one degrades to the
    /// lock-absent posture — the run proceeds on the empty lock and the
    /// failure surfaces as the stale advisory's `MalformedLockFile` reason,
    /// never a refusal (daemon/CLI startup parity with the oracle).
    #[test]
    fn malformed_lock_degrades_to_lock_absent() {
        let root = workspace("ws_badlock", &[]);
        // A `source:` key nested inside `description:` — hand-mangled shape.
        fs::write(
            root.join("pubspec.lock"),
            "packages:\n  a:\n    dependency: \"direct main\"\n    description:\n      name: a\n      source: hosted\n      url: \"https://pub.dev\"\n    version: \"1.0.0\"\n",
        )
        .expect("malformed lock");

        let root = root.canonicalize().expect("root");
        let (config, _, advisory) = engine_config_with_advisory(&root, Some(&root.join("sdk")))
            .expect("a malformed lock degrades, never refuses");
        assert_eq!(config.packages.len(), 1, "the self package stays");
        assert!(config.packages.get("fixture").is_some());

        let advisory = advisory.expect("the malformed lock advisory");
        let WorkspaceAdvisory::Stale(stale) = &advisory else {
            panic!("stale advisory, got {advisory:?}")
        };
        assert!(
            stale
                .reasons
                .iter()
                .any(|reason| matches!(reason, StaleReason::MalformedLockFile(_))),
            "the parse failure is named: {:?}",
            stale.reasons
        );

        fs::remove_dir_all(&root).ok();
    }

    /// The content baseline at the assembly: a VCS-style
    /// checkout or `touch` — every mtime equal, bytes unchanged — stays
    /// fresh. Without the baseline this exact chain stales (the pubspec is
    /// not strictly older than the lock); with it, byte-identical inputs
    /// cannot invalidate the resolution the graph was just built from.
    #[test]
    fn touched_resolution_stays_fresh_with_baseline() {
        let root = workspace("ws_touched", &[]);
        let stamp = FileTime::from_unix_time(7_000, 0);
        set_file_mtime(root.join("pubspec.yaml"), stamp).expect("set mtime");
        set_file_mtime(root.join("pubspec.lock"), stamp).expect("set mtime");
        set_file_mtime(root.join(".dart_tool/package_config.json"), stamp).expect("set mtime");

        let root = root.canonicalize().expect("root");
        let (_, _, advisory) =
            engine_config_with_advisory(&root, Some(&root.join("sdk"))).expect("assembly");
        assert!(
            advisory.is_none(),
            "touched-but-unchanged inputs stay fresh: {advisory:?}"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// The observed SDK version joins the freshness judgment: a config
    /// generated by a different Dart major.minor stales (upstream pub
    /// source, entrypoint.dart `isPackageConfigGeneratedBySameDartSdk`),
    /// a patch-only bump does not.
    #[test]
    fn generator_sdk_mismatch_stales() {
        let root = workspace("ws_generator", &[]);
        fs::write(root.join("sdk/version"), "3.14.0\n").expect("sdk version");

        let root = root.canonicalize().expect("root");
        let (_, _, advisory) =
            engine_config_with_advisory(&root, Some(&root.join("sdk"))).expect("assembly");
        let advisory = advisory.expect("generator mismatch stales");
        let WorkspaceAdvisory::Stale(stale) = &advisory else {
            panic!("stale advisory, got {advisory:?}")
        };
        assert_eq!(
            stale.reasons,
            vec![StaleReason::GeneratorSdkMismatch {
                config: "3.13.1".into(),
                current: "3.14.0".into(),
            }]
        );

        fs::remove_dir_all(&root).ok();
    }

    /// A `sky_engine` entry in the resolution turns the engine's SDK into
    /// an embedder-backed snapshot (the analyzer's `EmbedderSdk` over the
    /// resolved package): `dart:ui` resolves inside the package and
    /// `dart:core` onto the embedder's file — full-table replacement, the
    /// plain `libraries.json` table never consulted for `dart:` URIs.
    #[test]
    fn sky_engine_entry_backs_the_embedder_sdk_table() {
        let root = workspace("ws_embedder", &[]);
        write_sky_engine(&root);
        write_package_config_with_sky_engine(&root);

        let root = root.canonicalize().expect("root");
        let (config, _, _) = engine_config_with_advisory(&root, Some(&root.join("sdk")))
            .expect("the embedder assembly loads");
        let ui = config
            .sdk
            .flat_library_to_path("ui", "")
            .expect("dart:ui resolves through the embedder");
        assert_eq!(
            ui,
            root.join("sky_engine")
                .join("lib")
                .join("ui")
                .join("ui.dart")
        );
        // Full replacement: core comes from the embedder file, not the
        // dart-sdk table's sdk/lib/core/core.dart.
        assert_eq!(
            config.sdk.flat_library_to_path("core", ""),
            Some(
                root.join("sky_engine")
                    .join("lib")
                    .join("embedder_core.dart")
            )
        );
        // A name only the plain table lists is gone under replacement.
        assert_eq!(config.sdk.flat_library_to_path("io", ""), None);

        fs::remove_dir_all(&root).ok();
    }

    /// No embedder package in the resolution: the plain dart-sdk posture,
    /// byte-identical to the pre-embedder assembly (`dart:ui` unresolvable,
    /// `dart:core` on the dart-sdk file).
    #[test]
    fn resolution_without_embedder_keeps_the_plain_sdk_table() {
        let root = workspace("ws_plain", &[]);
        // A package named sky_engine WITHOUT the yaml is no embedder (the
        // locator requires the file, not the name).
        fs::create_dir_all(root.join("sky_engine/lib")).expect("package dir");
        fs::write(root.join("sky_engine/pubspec.yaml"), "name: sky_engine\n").expect("pubspec");
        write_package_config_with_sky_engine(&root);

        let root = root.canonicalize().expect("root");
        let (config, _, _) = engine_config_with_advisory(&root, Some(&root.join("sdk")))
            .expect("the plain assembly loads");
        assert_eq!(config.sdk.flat_library_to_path("ui", ""), None);
        assert_eq!(
            config.sdk.flat_library_to_path("core", ""),
            Some(root.join("sdk").join("lib").join("core").join("core.dart"))
        );

        fs::remove_dir_all(&root).ok();
    }

    /// A malformed `_embedder.yaml` degrades to the plain dart-sdk table —
    /// the analyzer's own posture (`locateEmbedderYamlFor` returning null
    /// → folder SDK): the assembly never refuses over the embedder.
    #[test]
    fn malformed_embedder_yaml_degrades_to_the_plain_table() {
        let root = workspace("ws_bad_yaml", &[]);
        write_sky_engine(&root);
        fs::write(
            root.join("sky_engine/lib/_embedder.yaml"),
            "embedded_libs: [unclosed\n",
        )
        .expect("malformed embedder yaml");
        write_package_config_with_sky_engine(&root);

        let root = root.canonicalize().expect("root");
        let (config, _, _) = engine_config_with_advisory(&root, Some(&root.join("sdk")))
            .expect("a malformed embedder degrades, never refuses");
        assert_eq!(
            config.sdk.flat_library_to_path("ui", ""),
            None,
            "the plain table has no dart:ui"
        );
        assert_eq!(
            config.sdk.flat_library_to_path("core", ""),
            Some(root.join("sdk").join("lib").join("core").join("core.dart")),
            "the plain dart-sdk core file backs dart:core"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// The locator honors the config's `packageUri` anchor (absolute
    /// `file://` rootUri spellings — a real Flutter config's `sky_engine`
    /// entry) and prefers the `sky_engine` entry over a generic embedder
    /// wherever it sits in the config.
    #[test]
    fn embedder_locator_prefers_sky_engine_over_generic_embedders() {
        let root = workspace("ws_locator", &[]);
        write_sky_engine(&root);
        // A generic embedder package FIRST in config order: it must lose to
        // the sky_engine entry after it.
        fs::create_dir_all(root.join("other_engine/lib")).expect("generic engine dir");
        fs::write(
            root.join("other_engine/lib/_embedder.yaml"),
            "embedded_libs:\n  \"dart:core\": \"other_core.dart\"\n",
        )
        .expect("generic embedder yaml");
        fs::write(
            root.join(".dart_tool/package_config.json"),
            format!(
                r#"{{"configVersion": 2, "packages": [{{"name": "fixture", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.5"}}, {{"name": "other_engine", "rootUri": "file://{}", "packageUri": "lib/", "languageVersion": "3.5"}}, {{"name": "sky_engine", "rootUri": "file://{}", "packageUri": "lib/", "languageVersion": "3.5"}}], "generator": "pub", "generatorVersion": "3.13.1"}}"#,
                root.join("other_engine").display(),
                root.join("sky_engine").display(),
            ),
        )
        .expect("config");

        let root = root.canonicalize().expect("root");
        let (config, _, _) = engine_config_with_advisory(&root, Some(&root.join("sdk")))
            .expect("the assembly loads");
        assert_eq!(
            config.sdk.flat_library_to_path("core", ""),
            Some(
                root.join("sky_engine")
                    .join("lib")
                    .join("embedder_core.dart")
            ),
            "sky_engine wins wherever it sits in the config"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// Writes the sky_engine-shaped package: `lib/_embedder.yaml` mapping
    /// `dart:core` and `dart:ui` inside the package.
    fn write_sky_engine(root: &Path) {
        fs::create_dir_all(root.join("sky_engine/lib/ui")).expect("package dirs");
        fs::write(
            root.join("sky_engine/lib/_embedder.yaml"),
            "embedded_libs:\n  \"dart:core\": \"embedder_core.dart\"\n  \"dart:ui\": \"ui/ui.dart\"\n",
        )
        .expect("embedder yaml");
        fs::write(
            root.join("sky_engine/lib/embedder_core.dart"),
            "library dart.core;",
        )
        .expect("embedder core");
        fs::write(root.join("sky_engine/lib/ui/ui.dart"), "library dart.ui;").expect("embedder ui");
    }

    /// The fixture config plus one `sky_engine` entry (config-relative
    /// `rootUri`, the pub-writer spelling).
    fn write_package_config_with_sky_engine(root: &Path) {
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "fixture", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.5"}, {"name": "sky_engine", "rootUri": "../sky_engine", "packageUri": "lib/", "languageVersion": "3.5"}], "generator": "pub", "generatorVersion": "3.13.1"}"#,
        )
        .expect("config");
    }

    /// A Flutter-root-shaped SDK tree at `root/<tag>`: the fixture SDK's
    /// three metadata files under `bin/cache/dart-sdk`, plus the `bin/dart`
    /// wrapper — the fvm layout `session serve --sdk <fvm default>` ships.
    fn write_flutter_sdk(root: &Path, tag: &str) -> PathBuf {
        let flutter = root.join(tag);
        let embedded = flutter.join("bin").join("cache").join("dart-sdk");
        fs::create_dir_all(embedded.join("lib/_internal")).expect("embedded dirs");
        fs::write(embedded.join("version"), "3.13.1\n").expect("version");
        fs::write(
            embedded.join("lib/libraries.json"),
            r#"{"vm": {"libraries": {"core": {"uri": "core/core.dart"}}}}"#,
        )
        .expect("libraries");
        fs::write(
            embedded.join("lib/_internal/allowed_experiments.json"),
            r#"{"version": 1, "experimentSets": {"sdkExperiments": []}, "sdk": {"default": {"experimentSet": "sdkExperiments"}}, "packages": {}}"#,
        )
        .expect("experiments");
        fs::write(flutter.join("bin/dart"), "#!/bin/sh\n").expect("dart wrapper");
        flutter
    }

    /// The resolution chain's named arms: a plain SDK root and a Flutter
    /// root both canonicalize onto the concrete dart-sdk path — one path
    /// per SDK however spelled — and a root with no SDK is the usage tier
    /// naming that root.
    #[test]
    fn named_sdk_roots_resolve_canonically_or_refuse() {
        let root = workspace("ws_sdk_named", &[]).canonicalize().expect("root");
        let sdk = root.join("sdk");
        assert_eq!(named_sdk_root(&sdk).expect("the plain root"), sdk);

        let flutter = write_flutter_sdk(&root, "flutter");
        assert_eq!(
            named_sdk_root(&flutter).expect("the Flutter root"),
            flutter.join("bin").join("cache").join("dart-sdk"),
            "a Flutter root resolves onto its embedded dart-sdk"
        );

        let garbage = root.join("no-such-sdk");
        assert!(
            matches!(
                named_sdk_root(&garbage),
                Err(ResolveSdkError::Named(ref named)) if named == &garbage
            ),
            "a named root with no SDK is refused, never swapped"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// The #4187 serve failure's shape, end to end in miniature: the
    /// assembly over a Flutter-root `--sdk` loads the embedded SDK's
    /// metadata — the version the freshness face observes — instead of
    /// dying with "Invalid Dart SDK path".
    #[test]
    fn a_flutter_root_sdk_loads_through_the_assembly() {
        let root = workspace("ws_sdk_flutter", &[])
            .canonicalize()
            .expect("root");
        let flutter = write_flutter_sdk(&root, "flutter");
        let (config, _, _) =
            engine_config_with_advisory(&root, Some(&flutter)).expect("the Flutter root assembles");
        assert_eq!(config.sdk.dart.version, "3.13.1");
        assert_eq!(
            config.sdk.dart_sdk_root(),
            flutter.join("bin").join("cache").join("dart-sdk").as_path()
        );

        fs::remove_dir_all(&root).ok();
    }

    /// The `dartq.yaml` step: the governing config's `sdk:` locator names
    /// the root (project-declared, resolved with no global tier, so the
    /// machine's `~/.dartq/dartq.yaml` cannot interfere), and an unusable
    /// locator is the config tier's own error.
    #[test]
    fn the_config_sdk_step_resolves_the_declared_locator() {
        let root = workspace("ws_sdk_config", &[]);
        fs::write(root.join("dartq.yaml"), "version: 1\nsdk: path:sdk\n").expect("config");
        assert_eq!(
            config_sdk_root(&root, None).expect("the config step"),
            Some(root.join("sdk"))
        );

        fs::write(root.join("dartq.yaml"), "version: 1\nsdk: \"fvm:\"\n").expect("bad locator");
        match config_sdk_root(&root, None) {
            Err(ResolveSdkError::Config(message)) => {
                assert!(message.contains("empty fvm version"), "{message}");
            }
            other => panic!("the bad locator is the config tier, got {other:?}"),
        }

        // The explicit flag short-circuits ahead of every step: the flag's
        // root answers whatever the config declares.
        let explicit = resolve_sdk_root(&root, Some(&root.join("sdk")));
        assert_eq!(
            explicit.expect("the flag arm"),
            root.canonicalize().expect("root").join("sdk"),
            "the flag wins without reading the config"
        );

        fs::remove_dir_all(&root).ok();
    }

    /// A shim on PATH whose manager gave no answer leaves the SDK unknown:
    /// the fvm default, which may be another SDK than the one the shim runs
    /// `dart analyze` on, never stands in. With the shim answered (or no
    /// shim) the default still closes the chain.
    #[test]
    fn an_unanswered_shim_takes_no_other_sdk() {
        let root = workspace("ws_sdk_unanswered", &[])
            .canonicalize()
            .expect("root");
        let home = root.join("home");
        let flutter = write_flutter_sdk(&home, ".fvm/default");
        let default = flutter.join("bin/cache/dart-sdk");
        let why = "`mise which dart` gave no answer within 20 s".to_owned();
        match discovered_sdk_root(None, Some(why), Some(&home)) {
            Err(error @ ResolveSdkError::Unanswered(_)) => {
                let message = error.to_string();
                assert!(
                    message.starts_with("`mise which dart` gave no answer"),
                    "{message}"
                );
                assert!(message.contains("DART_SDK"), "{message}");
            }
            other => panic!("expected the unknown SDK, got {other:?}"),
        }
        assert_eq!(
            discovered_sdk_root(Some(root.join("sdk")), None, Some(&home)).expect("behind dart"),
            root.join("sdk")
        );
        assert_eq!(
            discovered_sdk_root(None, None, Some(&home)).expect("the fvm default"),
            default
        );
        assert!(matches!(
            discovered_sdk_root(None, None, None),
            Err(ResolveSdkError::NotFound)
        ));
        fs::remove_dir_all(&root).ok();
    }

    /// The `.fvmrc` step: each `.fvmrc` walking up from the analyzed dir
    /// pins a version through the shared reader — the fvm 3.x/4.x JSON
    /// `{"flutter": "<v>"}` shape or a legacy bare version — whose fvm
    /// layout resolves onto the embedded `bin/cache/dart-sdk`, ahead of
    /// the PATH `dart`. The pin's own canonicalizer handles both plain SDK
    /// and Flutter-root shapes, and the walk's skips (a file pinning
    /// nothing, a flavor declaration, an uninstalled pin, no `.fvmrc`)
    /// fall through to PATH, never to a refusal.
    #[test]
    fn the_fvmrc_step_resolves_the_pinned_version() {
        let root = workspace("ws_sdk_fvmrc", &[]).canonicalize().expect("root");
        // The home holds one fvm install, laid out like `write_flutter_sdk`:
        // `<home>/.fvm/versions/3.29.3/` is a Flutter root whose
        // `bin/cache/dart-sdk` is the usable SDK.
        let home = root.join("home");
        let flutter = write_flutter_sdk(&home, ".fvm/versions/3.29.3");
        let sdk = flutter.join("bin").join("cache").join("dart-sdk");
        let project = root.join("parent/child");
        fs::create_dir_all(&project).expect("project dirs");
        // The real fvm 3.x/4.x shape: a JSON object naming the version.
        fs::write(
            root.join("parent/.fvmrc"),
            "{\n  \"flutter\": \"3.29.3\"\n}\n",
        )
        .expect("outer fvmrc");

        // An ancestor's pin answers from a bare member dir, canonicalized
        // onto the embedded dart-sdk.
        assert_eq!(
            fvmrc_sdk_root(&project, Some(&home)),
            Some(sdk.clone()),
            "the ancestor JSON .fvmrc pins the embedded SDK"
        );

        // A nearer uninstalled pin, a file pinning nothing, and a flavor
        // declaration each defer to the ancestor's installed pin.
        for deferring in [
            "{\"flutter\": \"9.9.9\"}",
            "{\"flutter\": \"\"}",
            "{\"flutter\": null}",
            "{\"flutter\": \"3.29.3\", \"flavor\": \"prod\"}",
        ] {
            fs::write(project.join(".fvmrc"), deferring).expect("deferring fvmrc");
            assert_eq!(
                fvmrc_sdk_root(&project, Some(&home)),
                Some(sdk.clone()),
                "{deferring:?} defers to the ancestor's installed pin"
            );
        }

        // A legacy bare-string pin still resolves end to end.
        let legacy = root.join("legacy");
        fs::create_dir_all(&legacy).expect("legacy dir");
        fs::write(legacy.join(".fvmrc"), "3.29.3\n").expect("legacy fvmrc");
        assert_eq!(
            fvmrc_sdk_root(&legacy, Some(&home)),
            Some(sdk.clone()),
            "the legacy bare-string pin resolves"
        );

        // A lone uninstalled pin resolves to nothing (the PATH step takes
        // it from here); a lone flavor declaration is the same miss.
        let bare = root.join("bare");
        fs::create_dir_all(&bare).expect("bare dir");
        for missing in [
            "{\"flutter\": \"9.9.9\"}",
            "{\"flutter\": \"3.29.3\", \"flavor\": \"prod\"}",
        ] {
            fs::write(bare.join(".fvmrc"), missing).expect("bare fvmrc");
            assert_eq!(fvmrc_sdk_root(&bare, Some(&home)), None, "{missing:?}");
        }

        // No `.fvmrc` anywhere is the plain miss.
        let plain = root.join("plain");
        fs::create_dir_all(&plain).expect("plain dir");
        assert_eq!(fvmrc_sdk_root(&plain, Some(&home)), None);

        fs::remove_dir_all(&root).ok();
    }
}
