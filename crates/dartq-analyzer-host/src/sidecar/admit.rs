//! Admission: whether a workspace's plugins run in the sidecar, and the
//! options overlay that takes them away from the main server.
//!
//! Only one shape is admitted — the one whose analyzer semantics were
//! read in analyzer 12.1 and proven by differential runs:
//!
//! * a top-level `plugins:` map in the context root's options file (the
//!   nearest `analysis_options.yaml` above every analysis root) or, when
//!   that file holds none, in the one file of its `include:` chain that
//!   does (a member package's options including the workspace root's), each
//!   value a version string or a map of `path`/`version`/`diagnostics`
//!   with exactly one source, `diagnostics` a map of legal severities —
//!   the forms `_PluginsOptionsValidator` (3.13: `_ParsedPluginsData`)
//!   accepts silently, so blanking the section changes no diagnostic of
//!   the options file itself;
//! * no other `plugins:` anywhere on that file's `include:` chain, no legacy
//!   `analyzer: plugins:`, and no other options file under the roots
//!   whose own text or include chain carries either — except that a
//!   nested options file of the root's own context (every package in
//!   between a pub workspace member) may include the root options file
//!   and so inherit its plugins.
//!
//! The inheritance is the analyzer's own per-file plugin configuration:
//! the server composes the plugin isolate from the context root's options
//! file alone (`AnalysisDriver.pluginsOptions`), and `PluginServer` runs,
//! for each library, the `pluginConfigurations` of that file's own
//! options — an include merges the root's `plugins:` in, its relative
//! `path:` rewritten against the root's directory. The sidecar host reads
//! the files as they are on disk, so a nested file inherits there exactly
//! what it inherits under `dart analyze`; the main server reads the
//! included root through its overlay, so it inherits nothing there. The
//! nested file's own diagnostics stay put: `plugins_in_inner_options`
//! looks at a primary source's own map only, and the included root is
//! validated as a non-primary source whose admitted `plugins:` forms
//! report nothing.
//!
//! Anything else refuses with the reason, and the main server keeps
//! running the plugins as `dart analyze` does.
//!
//! Roots over which no plugin isolate starts ([`plugins`]: a folder
//! inside a package, under options that configure them, is a context of
//! its own whose root does not hold that options file) admit nothing:
//! `dart analyze` runs no plugin over them, and neither does the
//! sidecar. Roots whose run builds more than one context are unproven
//! and refuse: which isolate's rows `dart analyze` reports there depends
//! on timing.

use std::path::{Component, Path, PathBuf};

use rayon::prelude::*;
use rustc_hash::FxHashSet;
use serde_yaml::{Mapping, Value};

/// The options file name the analyzer discovers per directory.
const OPTIONS: &str = "analysis_options.yaml";

/// How deep an `include:` chain is followed before the shape counts as
/// unproven.
const INCLUDE_DEPTH: usize = 16;

/// An admitted workspace: where its plugins come from and the main
/// server's view of the options file without them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The options file whose `plugins:` moves: the context root's own,
    /// or the one file its include chain takes them from ([`defining`]).
    pub options: PathBuf,
    /// The context root's options file — `options`, or the file that
    /// includes it.
    pub context: PathBuf,
    /// `options` with the `plugins:` section blanked — the main server's
    /// overlay.
    pub overlay: String,
    /// The configured plugins in options order.
    pub plugins: Vec<Plugin>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Plugin {
    pub name: String,
    pub source: Source,
}

/// A plugin's package source, as the analyzer's `_getSource` reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// A hosted version constraint.
    Version(String),
    /// A local package, absolute (a relative `path:` resolves against the
    /// options file's directory, lexically normalized).
    Path(PathBuf),
}

/// The admission decision over `roots` (canonical analysis roots):
/// `Ok(None)` when the context root's options configure no plugins (the
/// sidecar has nothing to do), `Ok(Some)` when the shape is admitted,
/// `Err(reason)` when plugins exist in a shape the sidecar does not
/// serve.
pub(crate) fn admit(roots: &[PathBuf]) -> Result<Option<Plan>, String> {
    admit_with(roots, None)
}

/// [`admit`] with what the walk under the roots finds given (`None`:
/// walked for).
pub(crate) fn admit_with(
    roots: &[PathBuf],
    nested: Option<Nested>,
) -> Result<Option<Plan>, String> {
    let nested = nested.unwrap_or_else(|| nested_options(roots));
    let enabling = match plugins(roots, &nested) {
        // No plugin isolate starts: neither may the sidecar's — and a
        // nested options file that configures plugins is not taken off
        // the main server, where they run as under `dart analyze`.
        Plugins::None => {
            return if nested.options.iter().all(clean) {
                Ok(None)
            } else {
                Err("a nested options file configures plugins under roots that run none".into())
            };
        }
        Plugins::Unproven(reason) => return Err(reason),
        Plugins::One(options) => options,
    };
    let found = roots
        .iter()
        .map(|root| nearest_options(root))
        .collect::<Result<Vec<_>, _>>()?;
    if found.iter().any(|other| other.as_ref() != Some(&enabling)) {
        return Err("the analysis roots sit under different options files".into());
    }
    let context = enabling;
    let config = package_config(&context);
    let (options, map) = defining(&context)?;
    let text = std::fs::read_to_string(&options)
        .map_err(|error| format!("{}: {error}", options.display()))?;
    let plugins = map.get("plugins").expect("the defining file holds them");
    let plugins = plugins_of(plugins, options.parent().expect("a file has a parent"))?;
    if legacy_plugins(&map) {
        return Err(format!(
            "{} also configures legacy analyzer plugins",
            options.display()
        ));
    }
    let mut seen = vec![options.clone()];
    for include in includes(&map, &options, config.as_deref())? {
        chain_clean(&include, &mut seen, 1, config.as_deref(), false)?;
    }
    // The context's own file, when it inherits: the rest of its chain
    // configures none, and it reaches the defining file as an
    // inheritance.
    if context != options {
        chain_clean(&context, &mut seen, 0, config.as_deref(), true)?;
    }
    // Each nested file's chain on its own, all at once; the first
    // failure in path order is the reason.
    let checked: Vec<Result<(), String>> = nested
        .options
        .par_iter()
        .filter(|nested| **nested != options && **nested != context)
        .map(|nested| {
            let config = package_config(nested);
            let inherits = same_context(nested, &options);
            chain_clean(nested, &mut seen.clone(), 0, config.as_deref(), inherits)
        })
        .collect();
    checked.into_iter().collect::<Result<(), String>>()?;
    let overlay = blank(&text, "plugins")
        .ok_or_else(|| format!("{}: the plugins section is not a block", options.display()))?;
    // The overlay is the original minus exactly the `plugins` key, or it
    // is not used: whatever the text scan missed (quoted keys, anchors
    // the section defines, flow styles) shows up here.
    let mut expected = map;
    expected.remove("plugins");
    let blanked = match serde_yaml::from_str::<Value>(&overlay) {
        Ok(Value::Mapping(map)) => map,
        Ok(Value::Null) => Mapping::new(),
        _ => Mapping::from_iter([(Value::Null, Value::Null)]),
    };
    if blanked != expected {
        return Err(format!(
            "{}: blanking the plugins section changes other options",
            options.display()
        ));
    }
    Ok(Some(Plan {
        options,
        context,
        overlay,
        plugins,
    }))
}

/// The file of `context`'s include chain whose `plugins:` the context
/// runs, with its map: `context` itself when it holds the section, else
/// the one file of its chain that does — the analyzer applies each file's
/// plugins over those it includes (`AnalysisOptionsParser._applyPlugins`;
/// analyzer 12.1 merges the included map in), a relative `path:` read
/// against the folder of the file that spells it, so a context whose own
/// file holds no section runs exactly the plugins of the one included
/// file that does. More than one such file is not admitted: which
/// entries win is the merge's.
fn defining(context: &Path) -> Result<(PathBuf, Mapping), String> {
    let text = std::fs::read_to_string(context)
        .map_err(|error| format!("{}: {error}", context.display()))?;
    let map = parse(&text, context)?;
    if map.contains_key("plugins") {
        return Ok((context.to_path_buf(), map));
    }
    let mut defining = include_chain(context)?
        .into_iter()
        .filter_map(|(file, map)| {
            map.filter(|map| map.contains_key("plugins"))
                .map(|map| (file, map))
        });
    match (defining.next(), defining.next()) {
        (Some(found), None) => Ok(found),
        (None, _) => Err(format!(
            "{} enables plugins its include chain does not show",
            context.display()
        )),
        (Some(_), Some(_)) => Err(format!(
            "{} includes plugins from more than one file",
            context.display()
        )),
    }
}

/// Whether the server runs no plugins over `roots` ([`Plugins::None`]):
/// no options file the analysis reads configures plugins of either kind
/// — the nearest one above each root and every nested one under them,
/// include chains followed — or the run's one context enables none of
/// those configured. A file that cannot be read or parsed, or a
/// candidate path that is no file, counts as configuring them.
pub(crate) fn plugin_free(roots: &[PathBuf]) -> bool {
    plugin_free_with(roots, None)
}

/// [`plugin_free`] with what the walk under the roots finds given
/// (`None`: walked for).
pub(crate) fn plugin_free_with(roots: &[PathBuf], nested: Option<Nested>) -> bool {
    let nested = nested.unwrap_or_else(|| nested_options(roots));
    plugins(roots, &nested) == Plugins::None
}

/// Whether a server over `a` reports the plugin rows a server over `b`
/// does: the same roots, or roots over which no plugin runs at all. Any
/// other pair is not proven: which contexts enable plugins, and which of
/// their isolates `dart analyze` waits for, move with the `included` set
/// ([`plugins`]).
pub(crate) fn same_plugins(a: &[PathBuf], b: &[PathBuf]) -> bool {
    a == b || (plugin_free(a) && plugin_free(b))
}

/// How the official server runs analyzer plugins over `paths` (canonical
/// directories and files), handed as its `included` set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Plugins {
    /// No plugin isolate starts.
    None,
    /// The run builds one context, and it enables the plugins this
    /// options file configures: one isolate, whose rows the run reports.
    One(PathBuf),
    /// Anything else, with why: several contexts, each of which may start
    /// an isolate of its own, legacy plugins, or an options file that
    /// cannot be read.
    Unproven(String),
}

/// [`Plugins`] over `paths`, `nested` what the walk under them finds.
///
/// The server starts one plugin isolate per context whose root options
/// file enables plugins (`PluginWatcher._addPlugins`, its state folder
/// keyed by the context root), and `dart analyze` stops at the first
/// `server.status` that reports neither the server nor the plugins
/// analyzing (`AnalysisServer.analysisFinished`). The plugin status is
/// one flag the latest isolate notification sets
/// (`AbstractNotificationManager._setPluginStatus`), so with two
/// isolates the first one to finish ends the run, the other's rows
/// missing; which one that is depends on timing. Which contexts enable
/// plugins is not the root options file's own reading either: the
/// options map is shared by every context of the collection
/// (`ContextBuilderImpl._optionsMap`), so a context whose root does not
/// hold its options file reads the plugins another context's root
/// registered (`AnalysisDriver.pluginsOptions`). Only a run that builds
/// one context is proven: [`contexts_of`] locates it, and no folder
/// under the roots roots another (a package config or a `BUILD.gn` of
/// its own — `ContextLocator._createContextRoots` — or a nested options
/// file with legacy plugins, which the locator compares). Its own
/// registrations are its root and folders below it, so the isolate
/// starts exactly when the root holds the options file and its chain
/// configures plugins ([`enables`]).
pub(crate) fn plugins(paths: &[PathBuf], nested: &Nested) -> Plugins {
    let contexts = contexts_of(paths);
    let single = contexts.as_ref().is_some_and(|contexts| {
        contexts.len() <= 1
            && nested
                .contexts
                .iter()
                .all(|dir| contexts.iter().any(|context| context.root == *dir))
    });
    if !single {
        // No options file the analysis reads configures plugins: however
        // many contexts, none starts an isolate.
        let clean_all = paths
            .iter()
            .map(|path| nearest_options(path))
            .collect::<Result<Vec<_>, _>>()
            .is_ok_and(|nearest| nearest.iter().flatten().all(clean))
            && nested.options.iter().all(clean);
        return match (clean_all, contexts) {
            (true, _) => Plugins::None,
            (false, None) => Plugins::Unproven(
                "a Blaze or GN workspace, an options path that is no file, or workspace members the model does not read"
                    .into(),
            ),
            (false, Some(_)) => Plugins::Unproven(
                "the targets span several analysis contexts, each of which may run its own plugin isolate"
                    .into(),
            ),
        };
    }
    // A file whose text never names plugins configures none.
    let legacy = nested.options.iter().any(|file| {
        std::fs::read_to_string(file).ok().is_none_or(|text| {
            text.contains("plugins")
                && parse(&text, file)
                    .ok()
                    .is_none_or(|map| legacy_plugins(&map))
        })
    });
    if legacy {
        return Plugins::Unproven(
            "a nested options file configures legacy analyzer plugins".into(),
        );
    }
    match contexts.as_deref() {
        Some([context]) => match enables(&context.root, context.options.as_deref()) {
            Some(true) => Plugins::One(
                context
                    .options
                    .clone()
                    .expect("an enabling context has an options file"),
            ),
            Some(false) => Plugins::None,
            None => Plugins::Unproven(
                "legacy analyzer plugins, or an options file that cannot be read".into(),
            ),
        },
        _ => Plugins::None,
    }
}

/// [`plugins`] over `paths`, walked for what lies below them.
pub(crate) fn plugins_walked(paths: &[PathBuf]) -> Plugins {
    plugins(paths, &nested_options(paths))
}

/// Whether the locator builds at most one context for `paths` itself
/// ([`contexts_of`]) — what [`plugins`] needs beyond the walk below them,
/// for a few stats and no options chain.
pub(crate) fn one_context(paths: &[PathBuf]) -> bool {
    contexts_of(paths).is_some_and(|contexts| contexts.len() <= 1)
}

/// The context root `paths` share when they are `.dart` library files
/// the locator puts into one context.
///
/// Such a set is one context whatever its size: `ContextLocator._locateRoots`
/// joins a file to a root of the same location (options file, package
/// config, workspace), adds it to the root's `included` list and walks
/// nothing, so the options map is `{options file: root}` and the excludes
/// are the options file's, whichever files of that location are
/// included. With 3.13's plugins, the effective included paths
/// (`PluginServer._computeEffectiveIncludedPaths`) are the files
/// themselves, so the plugin's collection is located the same way. A
/// library's rows — the server's and the plugin's, each reported only for
/// analyzed files (`isAnalyzed`, `AbstractNotificationManager._isIncluded`)
/// — depend on the library, its parts and what it imports, not on which
/// other files are included: every file is named, so analyzed whatever
/// the excludes say, and a library's analysis reads its parts through its
/// own `part` directives. A part is no such file: the plugin isolate runs
/// a part's rules through its library only once its driver knows that
/// library (`PluginServer._handleErrorsResult`, `PartFileKind.library`),
/// which a pooled ask over the library makes it — so the part's plugin
/// rows would follow which libraries other asks pooled — and a
/// `part of <name>` part finds its library among the files the driver
/// already knows (`PartOfNameFileKind.library`). So a server over a
/// superset answers a subset with exactly the rows `dart analyze
/// <subset>` prints. A file
/// this module cannot parse is refused, and so, when `rooted`
/// ([`crate::sidecar::build::rooted_collection`]), is a set where the
/// plugin host's rows may differ from the isolate's
/// ([`rooted_rows_unproven`]): over such a file the main server runs the
/// plugins itself and would restart on every new set. Libraries that
/// pass on their own pass together (each reason is a single target's).
pub(crate) fn file_context(paths: &[PathBuf], rooted: bool) -> Option<PathBuf> {
    let dart = |path: &PathBuf| path.extension().is_some_and(|ext| ext == "dart") && path.is_file();
    if paths.is_empty() || !paths.iter().all(dart) {
        return None;
    }
    let [context] = contexts_of(paths)?.try_into().ok()?;
    let libraries = paths.iter().all(|path| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| crate::libcache::signature::facts(&text, None))
            .is_some_and(|facts| !facts.part)
    });
    // On a line whose plugin isolate collects over the context root, a
    // file that root's walk does not analyze has the server run the
    // plugins itself, restarted on every new set: it stays out.
    let walked = !rooted
        || context
            .options
            .as_deref()
            .is_none_or(|options| rooted_rows_unproven(paths, options).is_none());
    (libraries && walked).then_some(context.root)
}

/// Whether `path`, at or below the folder `dir`, lies where no exclusion
/// of `dir`'s context applies: no folder between the context root and
/// `path`, nor `path` itself, is dot-named or matched by an exclude glob
/// in force there (`ContextRootImpl._isExcluded`). A file below `dir`
/// that passes is analyzed by `dir`'s walk, so naming it beside `dir`
/// changes nothing (`ContextLocator._locateRoots` adds a named file to a
/// context only where no included folder analyzes it); a folder that
/// passes is one no glob the walk of a folder below it ignores applies
/// to. Read as a superset: the walk starts at the shallowest of the
/// options file's folder and the package config's workspace root, and
/// takes every options file on the way down with its include chain (an
/// unproven pattern matches everything). `false` when anything is not
/// proven — a Blaze or GN workspace, an unreadable options file.
pub(crate) fn walk_analyzes(dir: &Path, path: &Path) -> bool {
    matches!(walk_to(dir, path), Walk::Analyzed)
}

/// The Dart files among `files`, each under one of the analysis roots
/// `roots`, that the server analyzes once an overlay or a watcher event
/// names one although its walk skips it: the walk drops a folder an
/// exclude glob matches with everything below it
/// (`ContextRootImpl._includedFilesInFolder`), while the `isAnalyzed`
/// check that `LegacyAnalysisServer.updateContent` and the watcher's
/// `addFile` go by reads the globs against the file's own path alone
/// (`_isExcluded`). So `exclude: [lib/gen]` leaves `lib/gen/a.dart` out
/// of `dart analyze`, and an overlay of it reports its rows. Read as a
/// superset: a file below a folder the walk is not proven to take
/// counts unless a glob in force proves to match the file itself and
/// not the root (a glob that matches the included folder applies to
/// nothing below it); a dot-named folder holds nothing, as `isAnalyzed`
/// checks every folder's name. A root that is the file itself (a
/// single-file target) is not one the file lies below: the server
/// analyzes a named file, so an edit of it is no shadowed overlay.
pub(crate) fn shadowed(roots: &[PathBuf], files: &[&Path]) -> FxHashSet<PathBuf> {
    let root_of = |file: &Path| {
        roots
            .iter()
            .filter(|root| file.starts_with(root) && file != root.as_path())
            .max_by_key(|root| root.components().count())
    };
    let mut dirs: Vec<(&PathBuf, &Path)> = files
        .iter()
        .filter_map(|file| Some((root_of(file)?, file.parent()?)))
        .collect();
    dirs.sort_unstable();
    dirs.dedup();
    let walks: rustc_hash::FxHashMap<&Path, Walk> = dirs
        .into_par_iter()
        .map(|(root, dir)| (dir, walk_to(root, dir)))
        .collect();
    files
        .iter()
        .filter(|file| {
            let (Some(root), Some(dir)) = (root_of(file), file.parent()) else {
                return false;
            };
            match &walks[dir] {
                Walk::Analyzed | Walk::Dotted => false,
                Walk::Unproven => true,
                Walk::Globbed(globs) => !globs.proves(root, file),
            }
        })
        .map(|file| file.to_path_buf())
        .collect()
}

/// How a context's walk from the folder `dir` reaches a path below it
/// ([`walk_analyzes`]).
enum Walk {
    Analyzed,
    /// A dot-named folder, or the path itself, lies on the way.
    Dotted,
    /// An exclude glob of these in force matches a folder on the way, or
    /// the path itself.
    Globbed(Superset),
    Unproven,
}

fn walk_to(dir: &Path, path: &Path) -> Walk {
    let Ok(below) = path.strip_prefix(dir) else {
        return Walk::Unproven;
    };
    let Some((options, config)) = location(dir) else {
        return Walk::Unproven;
    };
    let Some(root) = [
        options.as_deref().and_then(Path::parent),
        config.as_deref().map(workspace_root),
    ]
    .into_iter()
    .flatten()
    .filter(|root| dir.starts_with(root))
    .min_by_key(|root| root.components().count()) else {
        // No options file and no package config: the context is the
        // folder's own, with no globs.
        return if below.components().any(dotted) {
            Walk::Dotted
        } else {
            Walk::Analyzed
        };
    };
    let Ok(rel) = path.strip_prefix(root) else {
        return Walk::Unproven;
    };
    let mut globs = Superset(Vec::new());
    let options_at = |folder: &Path, globs: &mut Superset| {
        let candidate = folder.join(OPTIONS);
        !candidate.is_file() || globs.add(&candidate, folder).is_ok()
    };
    let mut at = root.to_path_buf();
    if !options_at(&at, &mut globs) {
        return Walk::Unproven;
    }
    for component in rel.components() {
        at.push(component);
        if dotted(component) {
            return Walk::Dotted;
        }
        if globs.matches(&at) {
            return Walk::Globbed(globs);
        }
        if at.is_dir() && !options_at(&at, &mut globs) {
            return Walk::Unproven;
        }
    }
    Walk::Analyzed
}

fn dotted(component: Component<'_>) -> bool {
    component.as_os_str().as_encoded_bytes().first() == Some(&b'.')
}

/// Why a plugin host over `roots` may report other plugin rows than the
/// isolate `dart analyze` runs where that isolate's collection is the
/// context root's: `analysis_server_plugin` 0.3.14 (Dart 3.12) builds it
/// over the context roots it is handed (`_handleAnalysisSetContextRoots`)
/// and the server reports its rows under the targets only
/// (`AbstractNotificationManager._isIncluded`), where the host's
/// collection is the targets' own. `options` is the admitted options file,
/// held by the run's one context root. The two agree unless
///
/// * a target lies where the root's walk analyzes nothing: below a
///   dot-named folder, or matched — itself, or a folder above it — by an
///   exclude glob in force there (`ContextRootImpl._isExcluded`; a target
///   is analyzed whatever its own path's globs say, the root's walk is
///   not). The globs read here are a superset of the locator's: every
///   file of each include chain, and a pattern the matcher does not
///   prove matches;
/// * a folder target is a member package below more than one options
///   file under the root: the target's own walk reads only the nearest
///   (`_createContextRoots`), the root's walk every one on the way;
/// * a part under the targets belongs to a library outside them: 0.3.14
///   analyzes libraries only (`_computeAnalysisErrors`), so the host
///   never reaches the part, where the root's collection reaches it
///   through its library. A part whose library a target holds is reached
///   by both; a `part of <name>` part, or one whose `part of` URI is not
///   relative, is not proven.
pub(crate) fn rooted_rows_unproven(roots: &[PathBuf], options: &Path) -> Option<String> {
    let root = options.parent()?;
    // With the root a target, the host's collection is the root's.
    let rooted = roots.iter().any(|target| target == root);
    let mut parts = Vec::new();
    for target in roots.iter().filter(|target| *target != root) {
        let Ok(rel) = target.strip_prefix(root) else {
            return Some(format!(
                "{} lies outside its context root",
                target.display()
            ));
        };
        let mut globs = match Superset::of(options, root) {
            Ok(globs) => globs,
            Err(why) => return Some(why),
        };
        let mut folder = root.to_path_buf();
        let mut options_on_way = 0;
        for component in rel.components() {
            folder.push(component);
            let dotted = component.as_os_str().as_encoded_bytes().first() == Some(&b'.');
            if dotted || globs.matches(&folder) {
                return Some(format!(
                    "{} lies where the context root's walk analyzes nothing",
                    target.display()
                ));
            }
            if folder.is_dir() && folder.join(OPTIONS).is_file() {
                options_on_way += 1;
                let nested = folder.join(OPTIONS);
                if let Err(why) = globs.add(&nested, &folder) {
                    return Some(why);
                }
            }
        }
        if target.is_dir() {
            let workspace = location(target)
                .and_then(|(_, config)| config)
                .map(|config| workspace_root(&config).to_path_buf());
            if options_on_way > 1 && workspace.is_some_and(|ws| member(target, &ws) == Some(true)) {
                return Some(format!(
                    "{} is a member package below more than one options file",
                    target.display()
                ));
            }
            if !rooted && let Err(why) = dart_parts(target, &mut parts) {
                return Some(why);
            }
        } else if !rooted && let Err(why) = part_of(target, &mut parts) {
            return Some(why);
        }
    }
    let held = |library: &Path| {
        roots
            .iter()
            .any(|target| library == target || (target.is_dir() && library.starts_with(target)))
    };
    parts
        .into_iter()
        .find(|(_, library)| library.as_deref().is_none_or(|library| !held(library)))
        .map(|(part, _)| {
            format!(
                "the part {} belongs to a library outside the targets",
                part.display()
            )
        })
}

/// The exclude globs a context's walk may hold over a folder, as a
/// superset ([`rooted_rows_unproven`]): `None` for a pattern the matcher
/// does not prove, which matches everything.
struct Superset(Vec<(PathBuf, Option<crate::ide::glob::Glob>)>);

impl Superset {
    fn of(options: &Path, base: &Path) -> Result<Self, String> {
        let mut globs = Self(Vec::new());
        globs.add(options, base)?;
        Ok(globs)
    }

    /// The `exclude:` entries of `options` and of every file its include
    /// chain names, located at `base` (the folder of the options file the
    /// context reads: includes merge into it).
    fn add(&mut self, options: &Path, base: &Path) -> Result<(), String> {
        for (_, map) in include_chain(options)? {
            let Some(map) = map else { continue };
            let Some(exclude) = map
                .get("analyzer")
                .and_then(|analyzer| analyzer.get("exclude"))
            else {
                continue;
            };
            let Some(entries) = exclude.as_sequence() else {
                self.0.push((base.to_path_buf(), None));
                continue;
            };
            for entry in entries {
                match entry.as_str() {
                    Some(entry) => self.0.extend(
                        crate::ide::glob::excluded_globs(entry)
                            .into_iter()
                            .map(|glob| (base.to_path_buf(), glob)),
                    ),
                    None => self.0.push((base.to_path_buf(), None)),
                }
            }
        }
        Ok(())
    }

    fn matches(&self, path: &Path) -> bool {
        self.0.iter().any(|(base, glob)| {
            path.strip_prefix(base)
                .ok()
                .and_then(Path::to_str)
                .is_some_and(|rel| {
                    !rel.is_empty() && glob.as_ref().is_none_or(|glob| glob.matches(rel))
                })
        })
    }

    /// Whether a parsed glob matches `file` but not the included folder
    /// `root` (`_isExcluded` skips a glob that matches the included path).
    fn proves(&self, root: &Path, file: &Path) -> bool {
        let rel = |base: &Path, path: &Path| {
            path.strip_prefix(base)
                .ok()
                .and_then(Path::to_str)
                .filter(|rel| !rel.is_empty())
                .map(str::to_owned)
        };
        self.0.iter().any(|(base, glob)| {
            glob.as_ref().is_some_and(|glob| {
                rel(base, file).is_some_and(|rel| glob.matches(&rel))
                    && !rel(base, root).is_some_and(|rel| glob.matches(&rel))
            })
        })
    }
}

/// The parts among the Dart files under `dir` (dot-named entries
/// skipped, links not followed — a linked folder is not proven), each
/// with its library ([`part_of`]).
fn dart_parts(dir: &Path, parts: &mut Vec<(PathBuf, Option<PathBuf>)>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.as_encoded_bytes().first() == Some(&b'.') {
            continue;
        }
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => dart_parts(&path, parts)?,
            Ok(kind) if kind.is_symlink() => {
                if std::fs::metadata(&path).is_ok_and(|meta| meta.is_dir()) {
                    return Err(format!("{} is a linked folder", path.display()));
                }
                if path.extension().is_some_and(|ext| ext == "dart") {
                    part_of(&path, parts)?;
                }
            }
            Ok(_) if path.extension().is_some_and(|ext| ext == "dart") => part_of(&path, parts)?,
            Ok(_) => {}
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    Ok(())
}

/// `file` with its library when it is a part (a `part of` URI relative to
/// the file; `None` for any other form), into `parts`. A file without the
/// words `part of` is no part; one this module cannot parse is unproven.
fn part_of(file: &Path, parts: &mut Vec<(PathBuf, Option<PathBuf>)>) -> Result<(), String> {
    let bytes = std::fs::read(file).map_err(|error| format!("{}: {error}", file.display()))?;
    if !bytes.windows(4).any(|window| window == b"part") {
        return Ok(());
    }
    let text = String::from_utf8(bytes).map_err(|_| format!("{} is not UTF-8", file.display()))?;
    let facts = crate::libcache::signature::facts(&text, None)
        .ok_or_else(|| format!("{} does not parse", file.display()))?;
    if !facts.part {
        return Ok(());
    }
    let library = facts
        .uris
        .iter()
        .find(|(edge, _)| *edge == crate::libcache::signature::Edge::PartOf)
        .map(|(_, uri)| uri)
        .filter(|uri| !uri.contains(':'))
        .and_then(|uri| file.parent().map(|dir| normalize(&dir.join(uri))));
    parts.push((file.to_path_buf(), library));
    Ok(())
}

/// Whether the options file `file` and its include chain configure no
/// plugins of either kind.
fn clean(file: &PathBuf) -> bool {
    let config = package_config(file);
    chain_clean(file, &mut Vec::new(), 0, config.as_deref(), false).is_ok()
}

/// The nearest options file at or above `root` — the context root's
/// options file the analyzer's locator finds. A candidate that exists as
/// something other than a file, or whose stat fails for another reason
/// than its absence, is an `Err`: what the analyzer makes of it is not
/// proven.
fn nearest_options(root: &Path) -> Result<Option<PathBuf>, String> {
    let Some(start) = (if root.is_dir() {
        Some(root)
    } else {
        root.parent()
    }) else {
        return Ok(None);
    };
    for candidate in start.ancestors().map(|dir| dir.join(OPTIONS)) {
        match std::fs::metadata(&candidate) {
            Ok(meta) if meta.is_file() => return Ok(Some(candidate)),
            Ok(_) => return Err(format!("{} is not a file", candidate.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", candidate.display())),
        }
    }
    Ok(None)
}

fn parse(text: &str, path: &Path) -> Result<Mapping, String> {
    match serde_yaml::from_str::<Value>(text) {
        Ok(Value::Mapping(map)) => Ok(map),
        Ok(Value::Null) => Ok(Mapping::new()),
        Ok(_) => Err(format!("{}: not a map", path.display())),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// The admitted `plugins:` forms, in options order.
fn plugins_of(plugins: &Value, base: &Path) -> Result<Vec<Plugin>, String> {
    let Value::Mapping(plugins) = plugins else {
        return Err("plugins is not a map".into());
    };
    if plugins.is_empty() {
        return Err("plugins is empty".into());
    }
    plugins
        .iter()
        .map(|(name, value)| {
            let Value::String(name) = name else {
                return Err("a plugin name is not a string".into());
            };
            if name == "dependency_overrides" {
                return Err("plugins declares dependency_overrides".into());
            }
            let source = match value {
                Value::String(constraint) => Source::Version(constraint.clone()),
                Value::Mapping(map) => source_of(name, map, base)?,
                _ => return Err(format!("plugin {name}: unsupported value")),
            };
            Ok(Plugin {
                name: name.clone(),
                source,
            })
        })
        .collect()
}

fn source_of(name: &str, map: &Mapping, base: &Path) -> Result<Source, String> {
    let mut source = None;
    for (key, value) in map {
        let key = key.as_str().unwrap_or_default();
        let next = match (key, value) {
            ("diagnostics", diagnostics) if silent(diagnostics) => continue,
            ("diagnostics", _) => {
                return Err(format!(
                    "plugin {name}: diagnostics the options validator reports on"
                ));
            }
            ("version", Value::String(constraint)) => Source::Version(constraint.clone()),
            ("path", Value::String(path)) => Source::Path(normalize(&base.join(path))),
            _ => return Err(format!("plugin {name}: unsupported key {key:?}")),
        };
        if source.replace(next).is_some() {
            return Err(format!("plugin {name}: more than one source"));
        }
    }
    source.ok_or_else(|| format!("plugin {name}: no source"))
}

/// Whether a plugin's `diagnostics` value is one no validator reports on:
/// a map whose every value is a scalar naming a legal severity, case
/// aside — `ignore`, `false`, `true`, `error`, `info`, `warning`. Up to
/// 3.12 the value is not validated; 3.13's `_ParsedPluginsData.
/// _validateDiagnostics` reports anything else
/// (`errorProcessorLegalValues`).
fn silent(diagnostics: &Value) -> bool {
    const LEGAL: [&str; 6] = ["ignore", "false", "true", "error", "info", "warning"];
    let Value::Mapping(map) = diagnostics else {
        return false;
    };
    map.values().all(|value| {
        let value = match value {
            Value::Tagged(tagged) => &tagged.value,
            other => other,
        };
        let text = match value {
            Value::String(text) => text.to_lowercase(),
            Value::Bool(flag) => flag.to_string(),
            _ => return false,
        };
        LEGAL.contains(&text.as_str())
    })
}

/// `path.normalize`: `.` dropped, `..` folded, no symlink resolution —
/// the absolute spelling the analyzer writes into the plugin's pubspec.
pub(super) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn legacy_plugins(map: &Mapping) -> bool {
    map.get("analyzer")
        .and_then(Value::as_mapping)
        .is_some_and(|analyzer| analyzer.contains_key("plugins"))
}

/// Whether `file` and its include chain configure no plugins of either
/// kind. `seen` breaks include cycles; `depth` bounds the chain;
/// `config` resolves the chain's `package:` includes. `inherits` lets
/// the chain reach the root options file: a nested options file of the
/// root's own context that includes it inherits exactly its plugins.
///
/// An included file that does not exist is clean: the analyzer reports
/// `include_file_not_found` on the include and merges nothing — the same
/// under the overlay, which never touches that file.
fn chain_clean(
    file: &Path,
    seen: &mut Vec<PathBuf>,
    depth: usize,
    config: Option<&Path>,
    inherits: bool,
) -> Result<(), String> {
    if seen.iter().any(|done| done == file) {
        // The root options file reached again is the plugins section
        // re-entering through an include — clean only as an inheritance.
        return if seen.first().is_some_and(|root| root == file) && depth > 0 && !inherits {
            Err(format!(
                "{} is included by another options file",
                file.display()
            ))
        } else {
            Ok(())
        };
    }
    if depth > INCLUDE_DEPTH {
        return Err(format!("{}: include chain too deep", file.display()));
    }
    seen.push(file.to_path_buf());
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if depth > 0 && error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(error) => return Err(format!("{}: {error}", file.display())),
    };
    let map = parse(&text, file)?;
    if map.contains_key("plugins") || legacy_plugins(&map) {
        return Err(format!("{} configures plugins", file.display()));
    }
    for include in includes(&map, file, config)? {
        chain_clean(&include, seen, depth + 1, config, inherits)?;
    }
    Ok(())
}

/// Whether `nested` belongs to the analysis context of the root options
/// file `options` — one pub workspace, one context, whose plugins the
/// analyzer composes from the root options file alone
/// (`AnalysisDriver.pluginsOptions`). The root's directory holds the
/// workspace root (a pubspec with a `workspace:` list and no
/// `resolution:`), and every `pubspec.yaml` from `nested`'s directory up
/// to (not including) the root's belongs to a member that list names and
/// declares `resolution: workspace`; a directory with no pubspec in
/// between belongs to the root package. Anything else — another package
/// in between, a member the list does not name, a list entry that is a
/// glob — is not proven one context; its inheritance is not admitted.
fn same_context(nested: &Path, options: &Path) -> bool {
    let root = options.parent().expect("a file has a parent");
    let Some(members) = workspace_members(root) else {
        return false;
    };
    let Some(dir) = nested.parent() else {
        return false;
    };
    dir.starts_with(root)
        && dir
            .ancestors()
            .take_while(|ancestor| *ancestor != root)
            .all(|ancestor| {
                let pubspec = ancestor.join("pubspec.yaml");
                match std::fs::metadata(&pubspec) {
                    Err(error) => error.kind() == std::io::ErrorKind::NotFound,
                    Ok(_) => {
                        members.contains(ancestor)
                            && pubspec_map(&pubspec).is_some_and(|map| {
                                map.get("resolution").and_then(Value::as_str) == Some("workspace")
                            })
                    }
                }
            })
}

/// The member directories the workspace root pubspec in `root` lists,
/// normalized; `None` when `root` holds no workspace root (no pubspec, no
/// `workspace:` list, a `resolution:` of its own) or a list entry is not
/// a plain relative path.
fn workspace_members(root: &Path) -> Option<FxHashSet<PathBuf>> {
    let map = pubspec_map(&root.join("pubspec.yaml"))?;
    if map.contains_key("resolution") {
        return None;
    }
    map.get("workspace")?
        .as_sequence()?
        .iter()
        .map(|entry| {
            let entry = entry.as_str()?;
            let plain = !entry.is_empty()
                && !entry.contains(['*', '?', '[', '{'])
                && Path::new(entry).is_relative();
            plain.then(|| normalize(&root.join(entry)))
        })
        .collect()
}

fn pubspec_map(pubspec: &Path) -> Option<Mapping> {
    let text = std::fs::read_to_string(pubspec).ok()?;
    match serde_yaml::from_str::<Value>(&text).ok()? {
        Value::Mapping(map) => Some(map),
        _ => None,
    }
}

/// The files `map`'s `include:` names (a string or a list), resolved
/// against `file`: relative paths against its directory, `package:` URIs
/// through `config` — the package config of the options file that
/// opened the chain, the one its analysis context resolves with (an
/// included file in the pub cache has none of its own).
fn includes(map: &Mapping, file: &Path, config: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    let names: Vec<&str> = match map.get("include") {
        None => return Ok(Vec::new()),
        Some(Value::String(name)) => vec![name],
        Some(Value::Sequence(list)) => list
            .iter()
            .map(|item| item.as_str().ok_or("an include is not a string"))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(format!("{}: unsupported include", file.display())),
    };
    let dir = file.parent().expect("a file has a parent");
    names
        .into_iter()
        .map(|name| match name.strip_prefix("package:") {
            Some(uri) => config
                .and_then(|config| package_file(config, uri))
                .ok_or_else(|| format!("{}: cannot resolve include {name}", file.display())),
            None => Ok(normalize(&dir.join(name))),
        })
        .collect()
}

/// The include chain of the options file `options`: the file itself, then
/// every file its includes name ([`includes`]), each with its map — `None`
/// for a file that does not exist (the analyzer merges nothing from it
/// until it appears). An unreadable or unparsable file, an unresolvable
/// `package:` include or a chain deeper than [`INCLUDE_DEPTH`] is an
/// error.
pub(crate) fn include_chain(options: &Path) -> Result<Vec<(PathBuf, Option<Mapping>)>, String> {
    let config = package_config(options);
    let mut chain: Vec<(PathBuf, Option<Mapping>)> = Vec::new();
    let mut pending = vec![(options.to_path_buf(), 0)];
    while let Some((file, depth)) = pending.pop() {
        if chain.iter().any(|(done, _)| *done == file) {
            continue;
        }
        if depth > INCLUDE_DEPTH {
            return Err(format!("{}: include chain too deep", file.display()));
        }
        let map = match std::fs::read_to_string(&file) {
            Ok(text) => Some(parse(&text, &file)?),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("{}: {error}", file.display())),
        };
        if let Some(map) = &map {
            for include in includes(map, &file, config.as_deref())? {
                pending.push((include, depth + 1));
            }
        }
        chain.push((file, map));
    }
    Ok(chain)
}

/// The nearest `.dart_tool/package_config.json` above an options file.
fn package_config(options: &Path) -> Option<PathBuf> {
    options
        .parent()?
        .ancestors()
        .map(|dir| dir.join(".dart_tool").join("package_config.json"))
        .find(|candidate| candidate.is_file())
}

/// `package:<name>/<path>` through `config`.
fn package_file(config: &Path, uri: &str) -> Option<PathBuf> {
    let (name, rest) = uri.split_once('/')?;
    let (root, lib) = crate::sidecar::package_root(config, name)?;
    Some(root.join(lib).join(rest))
}

/// What the context locator reads below a run's roots, as a walk finds
/// it ([`nested_options`], [`nested_in`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Nested {
    /// Every options file under the roots, in path order.
    pub options: Vec<PathBuf>,
    /// The folders under the roots (a root itself included) holding a
    /// `.dart_tool/package_config.json` or a `BUILD.gn`: each the root of
    /// a context of its own, unless the locator rooted one there already.
    pub contexts: Vec<PathBuf>,
}

/// Whether the context root holding the options file `context` holds
/// more than `cap` Dart files: the files the main server's plugin isolate
/// collects when it runs the plugins itself, read as a superset (dot-named
/// folders skipped, as the analyzer skips them; exclude globs not read).
/// Stops counting past `cap`; an unreadable folder counts nothing.
/// Whether `dart analyze` over `roots` would start its analyzer plugins
/// from an AOT snapshot it already compiled, so the main server's own
/// plugin run costs no compile: every context root the run builds
/// ([`contexts_of`]) that has a plugin state folder under the analysis
/// server's state location holds a snapshot the server reuses, and at
/// least one does. Mirrors upstream `PluginWatcher._addPlugins` (the
/// folder is `pluginStateFolder(contextRoot.root.path)`, the md5 of the
/// path's code units under `<state>/.plugin_manager`) and
/// `PluginManager._existingAotSnapshot` (`bin/plugin.aot` no older, in
/// milliseconds, than `bin/plugin.dart`, `pubspec.yaml` and every path
/// `bin/depfile.txt` names, all present), under the server's state
/// location `state` ([`state_location`]). `false` whenever any of it cannot be
/// read, or a root's path is not ASCII (its code units would not be its
/// UTF-8 bytes): a start then waits for its own host, which is never
/// slower than a compile the main server would have to do.
pub(crate) fn stock_plugins_compiled(state: &Path, roots: &[PathBuf]) -> bool {
    let manager = state.join(".plugin_manager");
    let Some(contexts) = contexts_of(roots) else {
        return false;
    };
    let mut found = false;
    for context in &contexts {
        let Some(path) = context.root.to_str().filter(|path| path.is_ascii()) else {
            return false;
        };
        let folder = manager.join(md5_hex(path.as_bytes()));
        if !folder.exists() {
            continue;
        }
        if !aot_reusable(&folder) {
            return false;
        }
        found = true;
    }
    found
}

/// The analysis server's state location: `$ANALYZER_STATE_LOCATION_OVERRIDE`,
/// else `$HOME/.dartServer` (upstream `physical_file_system.dart`; dartq
/// passes no `--cache`, as dartdev does not).
pub(crate) fn state_location() -> Option<PathBuf> {
    std::env::var_os("ANALYZER_STATE_LOCATION_OVERRIDE")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".dartServer")))
}

/// The lowercase hex md5 of `bytes` (`hex.encode(md5.convert(...))`).
pub(crate) fn md5_hex(bytes: &[u8]) -> String {
    use md5::{Digest, Md5};
    use std::fmt::Write as _;
    Md5::digest(bytes)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// `PluginManager._existingAotSnapshot` over a plugin state `folder`.
fn aot_reusable(folder: &Path) -> bool {
    let millis = |path: &Path| -> Option<u128> {
        let modified = std::fs::metadata(path).ok()?.modified().ok()?;
        Some(
            modified
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_millis(),
        )
    };
    let bin = folder.join("bin");
    let Some(snapshot) = millis(&bin.join("plugin.aot")) else {
        return false;
    };
    let fresh = |path: &Path| millis(path).is_some_and(|stamp| stamp <= snapshot);
    if !fresh(&bin.join("plugin.dart")) || !fresh(&folder.join("pubspec.yaml")) {
        return false;
    }
    let Ok(depfile) = std::fs::read_to_string(bin.join("depfile.txt")) else {
        return false;
    };
    parse_depfile(&depfile).is_some_and(|paths| paths.iter().all(|path| fresh(Path::new(path))))
}

#[cfg(test)]
/// A state location where `dart analyze` over `roots` holds a plugin
/// snapshot it would reuse ([`admit::stock_plugins_compiled`]).
pub(crate) fn seed_stock_snapshot(base: &Path, roots: &[PathBuf]) -> PathBuf {
    let state = base.join("stock-state");
    for root in roots {
        let canonical = std::fs::canonicalize(root).expect("canonical");
        let folder = state
            .join(".plugin_manager")
            .join(md5_hex(canonical.to_str().expect("utf-8").as_bytes()));
        let bin = folder.join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        std::fs::write(folder.join("pubspec.yaml"), "name: p\n").expect("pubspec");
        std::fs::write(bin.join("plugin.dart"), "void main() {}\n").expect("entry");
        std::fs::write(bin.join("depfile.txt"), "plugin.aot: \n").expect("depfile");
        std::thread::sleep(std::time::Duration::from_millis(3));
        std::fs::write(bin.join("plugin.aot"), "aot").expect("aot");
    }
    state
}

/// Upstream `PluginManager.parseDepfile`: the space-separated paths past
/// the first `": "`, newlines dropped, `\` escaping the next character;
/// `None` without the separator.
fn parse_depfile(content: &str) -> Option<Vec<String>> {
    let colon = content.find(": ")?;
    let rest: String = content[colon + 1..]
        .trim_start()
        .chars()
        .filter(|c| *c != '\r' && *c != '\n')
        .collect();
    let chars: Vec<char> = rest.chars().collect();
    let mut paths = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut index = start;
        while index < chars.len() {
            match chars[index] {
                ' ' => break,
                '\\' => index += 1,
                _ => {}
            }
            index += 1;
        }
        let raw: String = chars[start..index.min(chars.len())].iter().collect();
        paths.push(raw.replace("\\\\", "\\").replace("\\ ", " "));
        start = index + 1;
    }
    Some(paths.into_iter().filter(|path| !path.is_empty()).collect())
}

pub(crate) fn context_exceeds(context: &Path, cap: usize) -> bool {
    let Some(root) = context.parent() else {
        return false;
    };
    let mut dirs = vec![root.to_path_buf()];
    let mut files = 0;
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            if kind.is_dir() {
                if !name.to_string_lossy().starts_with('.') {
                    dirs.push(entry.path());
                }
            } else if Path::new(&name)
                .extension()
                .is_some_and(|ext| ext == "dart")
            {
                files += 1;
                if files > cap {
                    return true;
                }
            }
        }
    }
    false
}

/// [`Nested`] under `roots`, through the directories the analyzer's walk
/// enters (dot-prefixed names skipped, but a folder's `.dart_tool`
/// looked into for its package config) and symlinked directories
/// followed once — in path order. Real directories are walked first, in
/// parallel (a real subdirectory of a canonical directory is canonical
/// under the parent's spelling, so only links pay a `realpath`, and
/// `d_type` spares a stat per entry); the symlinked directories they
/// hold follow in path order, each once per canonical target, until none
/// is new.
///
/// A folder an `analyzer: exclude:` glob in force at its parent matches is
/// skipped, as `ContextLocator._createContextRootsIn` skips it
/// ([`Excludes`]). Only a subset of the globs the locator holds is read,
/// so the walk never skips a folder the locator enters; with a symlinked
/// directory in the tree — whose spelling decides the globs that match
/// below it — nothing is skipped.
pub(crate) fn nested_options(roots: &[PathBuf]) -> Nested {
    let excluding = walk_roots(roots, true);
    if excluding.1 {
        return walk_roots(roots, false).0;
    }
    excluding.0
}

/// [`nested_options`]' walk, skipping excluded folders when `exclude`;
/// with whether it met a symlinked directory.
fn walk_roots(roots: &[PathBuf], exclude: bool) -> (Nested, bool) {
    let visited = parking_lot::Mutex::new(FxHashSet::default());
    let mut found = Nested::default();
    let mut links: Vec<PathBuf> = roots.iter().filter(|root| root.is_dir()).cloned().collect();
    let mut linked = false;
    while !links.is_empty() {
        links.sort();
        let next: Vec<(PathBuf, PathBuf)> = links
            .iter()
            .filter_map(|link| Some((link.clone(), std::fs::canonicalize(link).ok()?)))
            .collect();
        let mut walked = Vec::new();
        for (dir, canonical) in next {
            if visited.lock().insert(canonical.clone()) {
                walked.push((dir, canonical));
            }
        }
        let (found_now, more): (Vec<Nested>, Vec<Vec<PathBuf>>) = walked
            .par_iter()
            .map(|(dir, canonical)| {
                let (mut found, mut links) = (Nested::default(), Vec::new());
                // Only the first round walks excluding: a link ends it.
                let excludes = if exclude {
                    Excludes::of_root(dir)
                } else {
                    Excludes::default()
                };
                walk(
                    dir, canonical, &excludes, true, &visited, &mut found, &mut links,
                );
                (found, links)
            })
            .unzip();
        for nested in found_now {
            found.options.extend(nested.options);
            found.contexts.extend(nested.contexts);
        }
        links = more.into_iter().flatten().collect();
        linked |= !links.is_empty();
        if exclude && linked {
            break;
        }
    }
    found.options.sort();
    found.contexts.sort();
    (found, linked)
}

/// The `analyzer: exclude:` globs in force over a folder of the locator's
/// walk, each with the folder its options file sits in: those of the
/// context root's options file, then of every options file the walk met on
/// the way down (`_createContextRoots` adds a new options file's globs to
/// the containing root), anew below a folder that roots a context of its
/// own. Each options file contributes its own `exclude:` list only — the
/// list an include may only add to — and a pattern the matcher does not
/// prove (`ide::glob`) none: a subset of the locator's globs, so a folder
/// these match is one the locator skips.
#[derive(Clone, Default)]
struct Excludes(Vec<(PathBuf, crate::ide::glob::Glob)>);

impl Excludes {
    /// The globs over a walk root: its nearest options file's.
    fn of_root(root: &Path) -> Self {
        let mut excludes = Self::default();
        if let Ok(Some(options)) = nearest_options(root) {
            excludes.add(&options);
        }
        excludes
    }

    /// `options`' own globs added.
    fn add(&mut self, options: &Path) {
        let Some(base) = options.parent() else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(options) else {
            return;
        };
        let Ok(map) = parse(&text, options) else {
            return;
        };
        let Some(entries) = map
            .get("analyzer")
            .and_then(|analyzer| analyzer.get("exclude"))
            .and_then(Value::as_sequence)
        else {
            return;
        };
        for glob in entries
            .iter()
            .filter_map(Value::as_str)
            .flat_map(crate::ide::glob::excluded_globs)
            .flatten()
        {
            self.0.push((base.to_path_buf(), glob));
        }
    }

    /// Whether a glob matches `folder` (`LocatedGlob.matches`: its path
    /// below the glob's folder).
    fn matches(&self, folder: &Path) -> bool {
        self.0.iter().any(|(base, glob)| {
            folder
                .strip_prefix(base)
                .ok()
                .and_then(Path::to_str)
                .is_some_and(|rel| !rel.is_empty() && glob.matches(rel))
        })
    }

    /// The globs in force below `folder`, which the walk enters: anew at a
    /// context of its own (`context`), then its own options file's added.
    fn below(&self, folder: &Path, options: bool, context: bool) -> Self {
        let mut below = if context {
            Self::default()
        } else {
            self.clone()
        };
        if options {
            below.add(&folder.join(OPTIONS));
        }
        below
    }
}

/// Whether the locator's walk from `root` enters `dir` under [`Excludes`]:
/// no folder on the way below `root` is matched by the globs in force at
/// its parent. `options_at`/`context_at` say which folders hold an
/// options file and root a context of their own.
fn entered(
    root: &Path,
    dir: &Path,
    options_at: &impl Fn(&Path) -> bool,
    context_at: &impl Fn(&Path) -> bool,
) -> bool {
    let Ok(rel) = dir.strip_prefix(root) else {
        return true;
    };
    let mut excludes = Excludes::of_root(root);
    let mut folder = root.to_path_buf();
    for component in rel.components() {
        folder.push(component);
        if excludes.matches(&folder) {
            return false;
        }
        excludes = excludes.below(&folder, options_at(&folder), context_at(&folder));
    }
    true
}

/// [`Nested`] under `roots`, read off a freshness snapshot that covers
/// them: its walk enters the same directories and records every `.yaml`
/// file, every `BUILD.gn` and every folder's
/// `.dart_tool/package_config.json`. `None` when the snapshot cannot
/// tell: a file under a symlinked directory's target outside the roots
/// (the walk records it under the target's spelling), or a directory
/// under an options file's name.
pub(crate) fn nested_in(
    snapshot: &crate::snapshot::Snapshot,
    roots: &[PathBuf],
    links: &[(PathBuf, PathBuf)],
) -> Option<Nested> {
    let mut found = Nested::default();
    let under = |path: &Path| roots.iter().any(|root| path.starts_with(root));
    for (path, _) in snapshot.entries() {
        let mut components = path.components().rev();
        let last = components.next().map(|last| last.as_os_str());
        if components.any(|part| part.as_os_str() == OPTIONS) {
            return None;
        }
        let context = match last {
            Some(name) if name == OPTIONS => None,
            Some(name) if name == "BUILD.gn" => path.parent(),
            Some(name) if name == "package_config.json" => {
                match path
                    .parent()
                    .filter(|dir| dir.file_name().is_some_and(|name| name == ".dart_tool"))
                    .and_then(Path::parent)
                {
                    Some(dir) => Some(dir),
                    None => continue,
                }
            }
            _ => continue,
        };
        let marked = context.unwrap_or(path);
        if !under(marked) {
            if links.iter().any(|(target, _)| path.starts_with(target)) {
                return None;
            }
            continue;
        }
        match context {
            Some(dir) => found.contexts.push(dir.to_path_buf()),
            None => found.options.push(path.to_path_buf()),
        }
    }
    found.contexts.sort();
    found.contexts.dedup();
    // The excluded folders the walk skips ([`nested_options`]), the
    // options and contexts found standing for the folders that hold them;
    // with a followed link in the tree, none.
    if links.is_empty() {
        let options: FxHashSet<PathBuf> = found
            .options
            .iter()
            .filter_map(|file| file.parent().map(Path::to_path_buf))
            .collect();
        let contexts: FxHashSet<PathBuf> = found.contexts.iter().cloned().collect();
        let options_at = |dir: &Path| options.contains(dir);
        let context_at = |dir: &Path| contexts.contains(dir);
        let reached = |dir: &Path| {
            roots
                .iter()
                .filter(|root| dir.starts_with(root))
                .any(|root| entered(root, dir, &options_at, &context_at))
        };
        found
            .options
            .retain(|file| file.parent().is_some_and(reached));
        found.contexts.retain(|dir| reached(dir));
    }
    Some(found)
}

/// One real directory (`canonical` its canonical spelling, already
/// visited): what it holds into `found`, its real subdirectories in
/// parallel, its symlinked ones into `links` for the next round.
fn walk(
    dir: &Path,
    canonical: &Path,
    excludes: &Excludes,
    top: bool,
    visited: &parking_lot::Mutex<FxHashSet<PathBuf>>,
    found: &mut Nested,
    links: &mut Vec<PathBuf>,
) {
    use rayon::prelude::*;

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs = Vec::new();
    let mut context = false;
    let mut options = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == ".dart_tool" {
            context |= entry.path().join("package_config.json").is_file();
            continue;
        }
        if name.as_encoded_bytes().first() == Some(&b'.') {
            continue;
        }
        let path = entry.path();
        if name == OPTIONS {
            found.options.push(path);
            options = true;
            continue;
        }
        if name == "BUILD.gn" {
            context = true;
            continue;
        }
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => dirs.push((path, canonical.join(&name))),
            Ok(kind) if kind.is_symlink() => {
                if std::fs::metadata(&path).is_ok_and(|meta| meta.is_dir()) {
                    links.push(path);
                }
            }
            Ok(_) => {}
            Err(_) => {
                if std::fs::metadata(&path).is_ok_and(|meta| meta.is_dir()) {
                    links.push(path);
                }
            }
        }
    }
    if context {
        found.contexts.push(dir.to_path_buf());
    }
    // A walk root's globs are its context's, its own options file the
    // nearest one ([`Excludes::of_root`]).
    let excludes = if top {
        excludes.clone()
    } else {
        excludes.below(dir, options, context)
    };
    dirs.retain(|(path, real)| !excludes.matches(path) && visited.lock().insert(real.clone()));
    let nested: Vec<(Nested, Vec<PathBuf>)> = dirs
        .par_iter()
        .map(|(dir, real)| {
            let (mut found, mut links) = (Nested::default(), Vec::new());
            walk(dir, real, &excludes, false, visited, &mut found, &mut links);
            (found, links)
        })
        .collect();
    for (nested, more) in nested {
        found.options.extend(nested.options);
        found.contexts.extend(nested.contexts);
        links.extend(more);
    }
}

/// `text` with the top-level `key:` block blanked: the key line and every
/// following line until the next top-level content line, each character
/// replaced by as many spaces as it has UTF-16 code units — every line,
/// column and offset the analyzer computes (UTF-16, as Dart strings
/// count) stays where it was. Line breaks are kept. `None` when the key
/// is not a plain top-level key exactly once.
pub(crate) fn blank(text: &str, key: &str) -> Option<String> {
    let mut lines = Vec::new();
    let mut start = 0;
    for line in text.split_inclusive('\n') {
        lines.push((start, line));
        start += line.len();
    }
    let opens = |line: &str| {
        line.strip_prefix(key)
            .and_then(|rest| rest.strip_prefix(':'))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', '\t', '\r', '\n', '#']))
    };
    let mut heads = lines
        .iter()
        .enumerate()
        .filter(|(_, (_, line))| opens(line));
    let (head, _) = heads.next()?;
    if heads.next().is_some() {
        return None;
    }
    let end = lines[head + 1..]
        .iter()
        .find(|(_, line)| !line.starts_with([' ', '\t', '\r', '\n', '#']))
        .map_or(text.len(), |(offset, _)| *offset);
    let from = lines[head].0;
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..from]);
    for c in text[from..end].chars() {
        if c == '\n' || c == '\r' {
            out.push(c);
        } else {
            out.extend(std::iter::repeat_n(' ', c.len_utf16()));
        }
    }
    out.push_str(&text[end..]);
    Some(out)
}

/// One context root the model built: its folder and how its location
/// reads (options file, package config).
struct Context {
    root: PathBuf,
    options: Option<PathBuf>,
    config: Option<PathBuf>,
}

/// What `ContextLocator._contextRootLocation` reads for `dir`: the
/// nearest options file and the nearest package config at or above it.
/// `None` when a workspace kind the model does not read (Blaze, GN)
/// could claim the folder.
fn location(dir: &Path) -> Option<(Option<PathBuf>, Option<PathBuf>)> {
    if dir.ancestors().any(|dir| {
        ["BUILD.gn", "WORKSPACE", "WORKSPACE.bazel", "MODULE.bazel"]
            .iter()
            .any(|marker| dir.join(marker).exists())
    }) {
        return None;
    }
    let options = nearest_options(dir).ok()?;
    let config = dir
        .ancestors()
        .map(|dir| dir.join(".dart_tool").join("package_config.json"))
        .find(|config| config.is_file());
    Some((options, config))
}

/// The folder holding `config`'s `.dart_tool`: the package-config
/// workspace's root.
fn workspace_root(config: &Path) -> &Path {
    config
        .parent()
        .and_then(Path::parent)
        .expect("a package config sits in .dart_tool")
}

/// Whether a context rooted at `root` whose options file is `options`
/// enables plugins when it is the run's only context: the options map
/// then holds its root and folders below it only, so the options file
/// reads its own plugins exactly when the root holds it. `None` when
/// its include chain cannot be read or configures legacy plugins, which
/// every context runs.
fn enables(root: &Path, options: Option<&Path>) -> Option<bool> {
    let Some(options) = options else {
        return Some(false);
    };
    let contained = options.parent() == Some(root);
    // The file's own sections decide the common shapes without the
    // include chain, whose `package:` includes parse a package config.
    let own = parse(&std::fs::read_to_string(options).ok()?, options).ok()?;
    if legacy_plugins(&own) {
        return None;
    }
    if contained && own.contains_key("plugins") {
        return Some(true);
    }
    let chain = include_chain(options).ok()?;
    let mut plugins = false;
    for map in chain.iter().filter_map(|(_, map)| map.as_ref()) {
        if legacy_plugins(map) {
            return None;
        }
        plugins |= map.contains_key("plugins");
    }
    Some(plugins && contained)
}

/// Whether `dir` is a pub workspace member of the workspace rooted at
/// `root`; `None` when the workspace's member list is not plain paths.
fn member(dir: &Path, root: &Path) -> Option<bool> {
    if dir == root {
        return Some(false);
    }
    let declared = pubspec_map(&dir.join("pubspec.yaml"))
        .is_some_and(|map| map.get("resolution").and_then(Value::as_str) == Some("workspace"));
    if !declared {
        return Some(false);
    }
    Some(workspace_members(root)?.contains(dir))
}

/// The context roots `ContextLocator._locateRoots` builds for `paths`
/// (canonical directories and files) — not the ones its walk below them
/// adds ([`Nested::contexts`]) — `None` when unproven:
///
/// * the paths are taken shortest first (`_uniqueSortedPaths`), the
///   folders before the files;
/// * a folder that is a pub workspace member (its pubspec declares
///   `resolution: workspace` and the workspace root lists it) gets the
///   workspace root's context, those first;
/// * any other folder — the workspace root itself among them — gets a
///   context rooted at itself, unless a root built before it contains it
///   under the same options file, package config and workspace root;
/// * a file gets such a containing root too, else one at the deepest of
///   its options file's folder and its workspace root.
///
/// Legacy `analyzer: plugins:` in a context's options chain are
/// unproven.
fn contexts_of(paths: &[PathBuf]) -> Option<Vec<Context>> {
    let mut paths: Vec<&PathBuf> = paths.iter().collect();
    paths.sort();
    paths.dedup();
    paths.sort_by_key(|path| path.as_os_str().len());
    let (dirs, files): (Vec<&PathBuf>, Vec<&PathBuf>) =
        paths.into_iter().partition(|path| path.is_dir());
    let mut contexts: Vec<Context> = Vec::new();
    let mut located = Vec::with_capacity(dirs.len());
    for dir in dirs {
        let (options, config) = location(dir)?;
        let workspace = config.as_deref().map(workspace_root);
        let member = match workspace {
            Some(root) => member(dir, root)?,
            None => false,
        };
        located.push((dir, options, config, member));
    }
    // The workspace roots of member folders, ahead of every other folder.
    for (_, _, config, _) in located.iter().filter(|(_, _, _, member)| *member) {
        let config = config.as_ref().expect("a member has a package config");
        let root = workspace_root(config).to_path_buf();
        if contexts.iter().any(|context| context.root == root) {
            continue;
        }
        let (options, config) = location(&root)?;
        contexts.push(Context {
            root,
            options,
            config,
        });
    }
    // A root built earlier that contains `path` under the same location
    // (`ContextLocator._matchRootWithLocation`).
    let covers =
        |contexts: &[Context], path: &Path, options: &Option<PathBuf>, config: &Option<PathBuf>| {
            contexts.iter().any(|context| {
                path.starts_with(&context.root)
                    && context.options == *options
                    && context.config == *config
            })
        };
    for (dir, options, config, member) in located {
        if member || covers(&contexts, dir, &options, &config) {
            continue;
        }
        contexts.push(Context {
            root: dir.clone(),
            options,
            config,
        });
    }
    for file in files {
        let (options, config) = location(file.parent()?)?;
        if covers(&contexts, file, &options, &config) {
            continue;
        }
        // The deepest of the options file's folder and the workspace
        // root; with neither, the file system root, under which no
        // options file holds.
        let root = [
            options.as_deref().and_then(Path::parent),
            config.as_deref().map(workspace_root),
        ]
        .into_iter()
        .flatten()
        .max_by_key(|dir| dir.components().count())
        .map_or_else(|| PathBuf::from("/"), Path::to_path_buf);
        contexts.push(Context {
            root,
            options,
            config,
        });
    }
    Some(contexts)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The context count reads the Dart files below the options file's
    /// folder, dot-named folders skipped, and stops past the cap.
    #[test]
    fn a_context_counts_its_dart_files_below_the_options_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for file in ["lib/a.dart", "lib/src/b.dart", "test/c.dart", "lib/d.txt"] {
            std::fs::create_dir_all(root.join(file).parent().expect("parent")).expect("mkdir");
            std::fs::write(root.join(file), "").expect("write");
        }
        std::fs::create_dir_all(root.join(".dart_tool")).expect("mkdir");
        std::fs::write(root.join(".dart_tool/e.dart"), "").expect("write");
        let options = root.join("analysis_options.yaml");
        assert!(!context_exceeds(&options, 3), "three Dart files");
        assert!(context_exceeds(&options, 2));
        assert!(!context_exceeds(&root.join("lib/analysis_options.yaml"), 2));
    }

    #[test]
    fn a_depfile_reads_as_upstream_parses_it() {
        assert_eq!(parse_depfile("no separator"), None);
        assert_eq!(
            parse_depfile("out.aot: /a/b.dart /c\\ d/e.dart\n /f.dart\n").unwrap(),
            ["/a/b.dart", "/c d/e.dart", "/f.dart"]
        );
        // `hex.encode(md5.convert('abc'.codeUnits).bytes)`.
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn a_stock_snapshot_counts_only_while_upstream_would_reuse_it() {
        let dir = tempfile::tempdir().expect("dir");
        let base = std::fs::canonicalize(dir.path()).expect("canonical");
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join("lib")).expect("lib");
        std::fs::write(ws.join("pubspec.yaml"), "name: ws\n").expect("pubspec");
        std::fs::write(ws.join("lib/a.dart"), "int a = 0;\n").expect("a");
        let state = base.join("state");
        let folder = state
            .join(".plugin_manager")
            .join(md5_hex(ws.to_str().expect("utf-8").as_bytes()));
        let roots = [ws.clone()];
        assert!(
            !stock_plugins_compiled(&state, &roots),
            "no state folder: a compile is due"
        );

        let bin = folder.join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        let dep = base.join("dep.dart");
        for path in [
            folder.join("pubspec.yaml"),
            bin.join("plugin.dart"),
            dep.clone(),
        ] {
            std::fs::write(&path, "x").expect("input");
        }
        std::fs::write(bin.join("depfile.txt"), format!("out: {}\n", dep.display())).expect("dep");
        assert!(!stock_plugins_compiled(&state, &roots), "no snapshot yet");
        std::thread::sleep(std::time::Duration::from_millis(5));
        std::fs::write(bin.join("plugin.aot"), "aot").expect("aot");
        assert!(
            stock_plugins_compiled(&state, &roots),
            "a snapshot newer than its inputs"
        );

        std::thread::sleep(std::time::Duration::from_millis(5));
        std::fs::write(&dep, "y").expect("touch");
        assert!(
            !stock_plugins_compiled(&state, &roots),
            "a dependency moved past the snapshot"
        );
        std::fs::write(bin.join("plugin.aot"), "aot").expect("aot");
        std::fs::remove_file(&dep).expect("rm");
        assert!(
            !stock_plugins_compiled(&state, &roots),
            "a dependency is gone"
        );
    }

    fn utf16_lines(text: &str) -> Vec<usize> {
        text.split('\n')
            .map(|line| line.encode_utf16().count())
            .collect()
    }

    /// The overlay moves nothing: the same line count, every line the
    /// same UTF-16 length, the text after the section byte-identical —
    /// so every line/column/offset the analyzer reports on the options
    /// file is the one it reports on the original.
    #[test]
    fn blanking_keeps_lines_columns_and_offsets() {
        let text = "include: package:flutter_lints/flutter.yaml\n\nplugins:\n  demo_lints:\n    path: tools/demo_lints\n    # 示例说明 😀 comment\n    diagnostics:\n      a_rule: error\n# trailing comment\n  other_lint: 3.1.4\n\nanalyzer:\n  exclude:\n    - build/**\n";
        let out = blank(text, "plugins").expect("a plain section");
        assert_eq!(utf16_lines(&out), utf16_lines(text));
        assert_eq!(out.encode_utf16().count(), text.encode_utf16().count());
        let tail = text.find("\nanalyzer:").expect("tail");
        assert_eq!(out[out.len() - (text.len() - tail)..], text[tail..]);
        assert!(out.starts_with("include: package:flutter_lints/flutter.yaml\n\n"));
        assert!(!out.contains("plugins") && !out.contains("riverpod"));
        let parsed: Value = serde_yaml::from_str(&out).expect("still yaml");
        assert!(parsed.get("plugins").is_none());
        assert!(parsed.get("analyzer").is_some());
    }

    #[test]
    fn blanking_refuses_what_it_cannot_prove() {
        assert_eq!(blank("analyzer:\n  plugins:\n    - x\n", "plugins"), None);
        assert_eq!(blank("plugins_x: 1\n", "plugins"), None);
        assert_eq!(blank("plugins: {}\nplugins: {}\n", "plugins"), None);
        assert_eq!(
            blank("plugins: {a: '1'}\nlinter: {}", "plugins").as_deref(),
            Some("                 \nlinter: {}")
        );
        // A section at the end of a file without a trailing newline.
        assert_eq!(
            blank("plugins:\n  a: '1'", "plugins").as_deref(),
            Some("        \n        ")
        );
    }

    fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical");
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, text).expect("write");
        }
        (dir, root)
    }

    const PLUGINS: &str = "plugins:\n  local:\n    path: tools/lints\n    diagnostics:\n      r: error\n  hosted: ^1.0.0\n  pinned:\n    version: 2.0.0\n";
    const WORKSPACE_A: &str = "name: ws\nworkspace:\n  - packages/a\n";
    const MEMBER: &str = "name: m\nresolution: workspace\n";
    const INCLUDE_ROOT_1: &str = "include: ../analysis_options.yaml\n";
    const INCLUDE_ROOT_2: &str = "include: ../../analysis_options.yaml\n";

    /// The admitted shape: every accepted value form, a relative path
    /// resolved against the options file, the overlay equal to the
    /// original minus `plugins`.
    #[test]
    fn the_admitted_shape_plans_every_source_form() {
        let (_dir, root) = tree(&[
            (
                "analysis_options.yaml",
                &format!("{PLUGINS}linter:\n  rules: [a]\n"),
            ),
            ("pkg/lib/a.dart", ""),
        ]);
        let plan = admit(std::slice::from_ref(&root))
            .expect("admitted")
            .expect("plugins");
        assert_eq!(plan.options, root.join("analysis_options.yaml"));
        assert_eq!(
            plan.plugins,
            vec![
                Plugin {
                    name: "local".into(),
                    source: Source::Path(root.join("tools/lints"))
                },
                Plugin {
                    name: "hosted".into(),
                    source: Source::Version("^1.0.0".into())
                },
                Plugin {
                    name: "pinned".into(),
                    source: Source::Version("2.0.0".into())
                },
            ]
        );
        assert!(plan.overlay.ends_with("linter:\n  rules: [a]\n"));
    }

    /// No `plugins:` is nothing to do — not a refusal.
    #[test]
    fn no_plugins_is_no_plan() {
        let (_dir, root) = tree(&[("analysis_options.yaml", "linter:\n  rules: [a]\n")]);
        assert_eq!(admit(std::slice::from_ref(&root)), Ok(None));
        let (_dir, bare) = tree(&[("lib/a.dart", "")]);
        assert_eq!(admit(std::slice::from_ref(&bare)), Ok(None));
    }

    /// The refusal matrix: every shape outside the proven one names its
    /// reason instead of planning.
    #[test]
    fn every_unproven_shape_refuses() {
        let decide = |files: &[(&str, &str)], roots: &[&str]| {
            let (_dir, root) = tree(files);
            let roots: Vec<PathBuf> = roots.iter().map(|r| root.join(r)).collect();
            admit(&roots)
        };
        let cases: Vec<(&str, Vec<(&str, String)>, Vec<&str>)> = vec![
            (
                "plugins list",
                vec![("analysis_options.yaml", "plugins:\n  - a\n".into())],
                vec![""],
            ),
            (
                "empty",
                vec![("analysis_options.yaml", "plugins: {}\n".into())],
                vec![""],
            ),
            (
                "git key",
                vec![(
                    "analysis_options.yaml",
                    "plugins:\n  a:\n    git: x\n".into(),
                )],
                vec![""],
            ),
            (
                "hosted key",
                vec![(
                    "analysis_options.yaml",
                    "plugins:\n  a:\n    version: '1'\n    hosted: h\n".into(),
                )],
                vec![""],
            ),
            (
                "two sources",
                vec![(
                    "analysis_options.yaml",
                    "plugins:\n  a:\n    version: '1'\n    path: p\n".into(),
                )],
                vec![""],
            ),
            (
                "no source",
                vec![(
                    "analysis_options.yaml",
                    "plugins:\n  a:\n    diagnostics: {}\n".into(),
                )],
                vec![""],
            ),
            (
                "diagnostics not a map",
                vec![(
                    "analysis_options.yaml",
                    "plugins:\n  a:\n    path: p\n    diagnostics:\n".into(),
                )],
                vec![""],
            ),
            (
                "an illegal severity",
                vec![(
                    "analysis_options.yaml",
                    "plugins:\n  a:\n    path: p\n    diagnostics:\n      r: loud\n".into(),
                )],
                vec![""],
            ),
            (
                "a severity that is not a scalar",
                vec![(
                    "analysis_options.yaml",
                    "plugins:\n  a:\n    path: p\n    diagnostics:\n      r: [error]\n".into(),
                )],
                vec![""],
            ),
            (
                "overrides",
                vec![(
                    "analysis_options.yaml",
                    "plugins:\n  dependency_overrides: {}\n".into(),
                )],
                vec![""],
            ),
            (
                "legacy",
                vec![(
                    "analysis_options.yaml",
                    format!("{PLUGINS}analyzer:\n  plugins: [x]\n"),
                )],
                vec![""],
            ),
            (
                "include has plugins",
                vec![
                    (
                        "analysis_options.yaml",
                        format!("include: base.yaml\n{PLUGINS}"),
                    ),
                    ("base.yaml", "plugins:\n  b: '1'\n".into()),
                ],
                vec![""],
            ),
            (
                "include unresolvable",
                vec![(
                    "analysis_options.yaml",
                    format!("include: package:missing/x.yaml\n{PLUGINS}"),
                )],
                vec![""],
            ),
            (
                "nested plugins",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    ("pkg/analysis_options.yaml", "plugins:\n  b: '1'\n".into()),
                ],
                vec![""],
            ),
            (
                "nested package includes root",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    ("pkg/sub/pubspec.yaml", "name: sub\n".into()),
                    (
                        "pkg/sub/analysis_options.yaml",
                        "include: ../../analysis_options.yaml\n".into(),
                    ),
                ],
                vec!["pkg"],
            ),
            (
                "root includes itself back",
                vec![
                    (
                        "analysis_options.yaml",
                        format!("include: base.yaml\n{PLUGINS}"),
                    ),
                    ("base.yaml", "include: analysis_options.yaml\n".into()),
                ],
                vec![""],
            ),
            (
                "nested inherits and adds plugins",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    ("pubspec.yaml", "name: ws\nworkspace:\n  - pkg\n".into()),
                    ("pkg/pubspec.yaml", MEMBER.into()),
                    (
                        "pkg/analysis_options.yaml",
                        "include: ../analysis_options.yaml\nplugins:\n  b: '1'\n".into(),
                    ),
                ],
                vec![""],
            ),
            (
                "nearest options is a directory",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    ("pkg/analysis_options.yaml/x", String::new()),
                    ("pkg/lib/a.dart", String::new()),
                ],
                vec!["pkg"],
            ),
            (
                "nested legacy",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    (
                        "pkg/sub/analysis_options.yaml",
                        "analyzer:\n  plugins: [x]\n".into(),
                    ),
                ],
                vec!["pkg"],
            ),
            (
                "first root without options",
                vec![
                    ("a/lib/x.dart", String::new()),
                    ("b/analysis_options.yaml", PLUGINS.into()),
                ],
                vec!["a", "b"],
            ),
            (
                "split roots",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    ("b/analysis_options.yaml", "linter: {}\n".into()),
                    ("a/x.dart", String::new()),
                ],
                vec!["", "b"],
            ),
            (
                "unlisted member includes root",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    ("pubspec.yaml", WORKSPACE_A.into()),
                    ("packages/b/pubspec.yaml", MEMBER.into()),
                    ("packages/b/analysis_options.yaml", INCLUDE_ROOT_2.into()),
                ],
                vec![""],
            ),
            (
                "listed package that is no member includes root",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    ("pubspec.yaml", WORKSPACE_A.into()),
                    ("packages/a/pubspec.yaml", "name: a\n".into()),
                    ("packages/a/analysis_options.yaml", INCLUDE_ROOT_2.into()),
                ],
                vec![""],
            ),
            (
                "unlisted package inside a member includes root",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    ("pubspec.yaml", WORKSPACE_A.into()),
                    ("packages/a/pubspec.yaml", MEMBER.into()),
                    ("packages/a/example/pubspec.yaml", MEMBER.into()),
                    (
                        "packages/a/example/analysis_options.yaml",
                        "include: ../../../analysis_options.yaml\n".into(),
                    ),
                ],
                vec![""],
            ),
            (
                "root is no workspace",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    ("pubspec.yaml", "name: ws\n".into()),
                    ("tool/analysis_options.yaml", INCLUDE_ROOT_1.into()),
                ],
                vec![""],
            ),
            (
                "root without a pubspec",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    ("tool/analysis_options.yaml", INCLUDE_ROOT_1.into()),
                ],
                vec![""],
            ),
            (
                "root is itself a member",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    (
                        "pubspec.yaml",
                        format!("resolution: workspace\n{WORKSPACE_A}"),
                    ),
                    ("packages/a/pubspec.yaml", MEMBER.into()),
                    ("packages/a/analysis_options.yaml", INCLUDE_ROOT_2.into()),
                ],
                vec![""],
            ),
            (
                "glob workspace entry",
                vec![
                    ("analysis_options.yaml", PLUGINS.into()),
                    (
                        "pubspec.yaml",
                        "name: ws\nworkspace:\n  - packages/*\n".into(),
                    ),
                    ("packages/a/pubspec.yaml", MEMBER.into()),
                    ("packages/a/analysis_options.yaml", INCLUDE_ROOT_2.into()),
                ],
                vec![""],
            ),
            (
                "anchor",
                vec![(
                    "analysis_options.yaml",
                    "plugins: &p\n  a: '1'\nother: *p\n".into(),
                )],
                vec![""],
            ),
        ];
        for (name, files, roots) in cases {
            let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
            let decided = decide(&files, &roots);
            assert!(decided.is_err(), "{name}: {decided:?}");
        }
    }

    /// Clean includes and clean nested options pass: a relative include,
    /// a `package:` include whose own `package:` include resolves through
    /// the workspace's package config (a pub-cache file has none of its
    /// own), and a nested options file without plugins.
    #[test]
    fn clean_includes_and_nested_options_admit() {
        let config = r#"{"configVersion":2,"packages":[
            {"name":"lints","rootUri":"../../cache/lints","packageUri":"lib/"},
            {"name":"core","rootUri":"../../cache/core","packageUri":"lib/"}]}"#;
        let (_dir, root) = tree(&[
            (
                "ws/analysis_options.yaml",
                &format!("include:\n  - base.yaml\n  - package:lints/recommended.yaml\n{PLUGINS}"),
            ),
            ("ws/base.yaml", "linter:\n  rules: [a]\n"),
            (
                "cache/lints/lib/recommended.yaml",
                "include: package:core/core.yaml\nlinter:\n  rules: [b]\n",
            ),
            ("cache/core/lib/core.yaml", "linter:\n  rules: [c]\n"),
            ("ws/.dart_tool/package_config.json", config),
            ("ws/pkg/analysis_options.yaml", "include: ../base.yaml\n"),
        ]);
        let plan = admit(&[root.join("ws")]).expect("admitted");
        assert!(plan.is_some());
        // The same chain with a plugins section at its far end refuses.
        std::fs::write(
            root.join("cache/core/lib/core.yaml"),
            "plugins:\n  x: '1'\n",
        )
        .expect("write");
        assert!(admit(&[root.join("ws")]).is_err());
    }

    /// The pub-workspace shape: member packages the root pubspec lists
    /// (spelled with `./` or a trailing slash, or nested in another
    /// member), whose options include the root options file directly or
    /// through a clean file, inherit its plugins and admit — the plan is
    /// the root's alone. So does a pubspec-less directory of the root
    /// package, and a nested file whose relative include names nothing is
    /// clean too.
    #[test]
    fn workspace_members_inheriting_the_root_admit() {
        let (_dir, root) = tree(&[
            (
                "analysis_options.yaml",
                &format!("{PLUGINS}linter:\n  rules: [a]\n"),
            ),
            (
                "pubspec.yaml",
                "name: ws\nworkspace:\n  - ./packages/a/\n  - packages/a/example\n",
            ),
            ("packages/a/pubspec.yaml", MEMBER),
            ("packages/a/analysis_options.yaml", INCLUDE_ROOT_2),
            ("packages/a/lib/a.dart", ""),
            ("packages/a/example/pubspec.yaml", MEMBER),
            (
                "packages/a/example/analysis_options.yaml",
                "include: ../../../analysis_options.yaml\n",
            ),
            (
                "tool/analysis_options.yaml",
                "include: [mid.yaml, missing.yaml]\n",
            ),
            ("tool/mid.yaml", "include: ../analysis_options.yaml\n"),
        ]);
        let plan = admit(std::slice::from_ref(&root))
            .expect("admitted")
            .expect("plugins");
        assert_eq!(plan.options, root.join("analysis_options.yaml"));
        assert_eq!(plan.plugins.len(), 3);
        // The member left the workspace: its inheritance is another
        // context's and refuses.
        std::fs::write(root.join("packages/a/pubspec.yaml"), "name: a\n").expect("write");
        assert!(admit(std::slice::from_ref(&root)).is_err());
    }

    /// A member's own context whose options take the plugins from the
    /// root's through an include: the plan moves the root file's section
    /// (paths read against its folder), the context stays the member's;
    /// a second file of the chain with plugins refuses.
    #[test]
    fn a_context_inheriting_plugins_through_an_include_admits() {
        let (_dir, root) = tree(&[
            ("analysis_options.yaml", PLUGINS),
            ("pubspec.yaml", "name: ws\nworkspace:\n  - packages/a\n"),
            (".dart_tool/package_config.json", "{}"),
            ("packages/a/pubspec.yaml", MEMBER),
            (
                "packages/a/analysis_options.yaml",
                "include: [../../analysis_options.yaml, local.yaml]\n",
            ),
            ("packages/a/local.yaml", "linter:\n  rules: [a]\n"),
            ("packages/a/lib/a.dart", ""),
        ]);
        let file = [root.join("packages/a/lib/a.dart")];
        let plan = admit(&file).expect("admitted").expect("plugins");
        assert_eq!(plan.options, root.join("analysis_options.yaml"));
        assert_eq!(plan.context, root.join("packages/a/analysis_options.yaml"));
        let whole = admit(std::slice::from_ref(&root))
            .expect("admitted")
            .expect("plugins");
        assert_eq!(plan.plugins, whole.plugins);
        assert_eq!(plan.overlay, whole.overlay);
        std::fs::write(root.join("packages/a/local.yaml"), PLUGINS).expect("write");
        assert!(admit(&file).is_err());
    }

    /// The nearest options candidate that exists as no file is unproven:
    /// the admission refuses and the tree is not plugin-free.
    #[test]
    fn an_options_path_that_is_no_file_is_unproven() {
        let (_dir, root) = tree(&[("analysis_options.yaml/keep", ""), ("lib/a.dart", "")]);
        assert!(admit(std::slice::from_ref(&root)).is_err());
        assert!(!plugin_free(std::slice::from_ref(&root)));
        assert!(!plugin_free(&[root.join("lib")]));
    }

    /// Plugins anywhere the analysis reads options — the nearest file
    /// above a root, a nested one, any include chain, legacy or new —
    /// make the tree not plugin-free; an unreadable file counts too.
    #[test]
    fn plugin_free_looks_at_every_options_file_and_chain() {
        let (_dir, root) = tree(&[
            ("analysis_options.yaml", "include: base.yaml\n"),
            ("base.yaml", "linter:\n  rules: [a]\n"),
            ("pkg/analysis_options.yaml", "linter: {}\n"),
            ("pkg/lib/a.dart", ""),
        ]);
        assert!(plugin_free(std::slice::from_ref(&root)));
        assert!(plugin_free(&[root.join("pkg")]));
        let (_bare_dir, bare) = tree(&[("lib/a.dart", "")]);
        assert!(plugin_free(std::slice::from_ref(&bare)));
        for (file, text) in [
            ("base.yaml", "plugins:\n  p: '1'\n"),
            ("pkg/analysis_options.yaml", "analyzer:\n  plugins: [x]\n"),
            ("pkg/analysis_options.yaml", "plugins: [yaml"),
        ] {
            let original = std::fs::read_to_string(root.join(file)).expect("read");
            std::fs::write(root.join(file), text).expect("write");
            assert!(!plugin_free(std::slice::from_ref(&root)), "{file}: {text}");
            std::fs::write(root.join(file), original).expect("restore");
        }
    }

    /// How `plugins` reads the official runs over a pub workspace whose
    /// root options configure a plugin: one context that holds the
    /// options file runs it (a member package, the workspace root, a
    /// file); a folder inside a package (the root's own `lib` too) is a
    /// context of its own that runs none, unless it holds its own
    /// options file; two contexts are unproven — each may start an
    /// isolate, through the options map they share — and so is a folder
    /// under the roots with its own package config.
    #[test]
    fn plugins_follow_the_context_roots_dart_analyze_builds() {
        let (_dir, root) = tree(&[
            (
                "pubspec.yaml",
                "name: ws\nworkspace:\n  - packages/m\n  - packages/n\n",
            ),
            (
                "analysis_options.yaml",
                "plugins:\n  p:\n    path: tools/p\n",
            ),
            (".dart_tool/package_config.json", "{}"),
            ("packages/m/pubspec.yaml", MEMBER),
            ("packages/m/lib/a.dart", ""),
            ("packages/m/lib/sub/b.dart", ""),
            ("packages/n/pubspec.yaml", MEMBER),
            ("packages/n/analysis_options.yaml", INCLUDE_ROOT_2),
            ("packages/n/lib/c.dart", ""),
            ("lib/r.dart", ""),
            (
                "tool/analysis_options.yaml",
                "plugins:\n  p:\n    path: ../tools/p\n",
            ),
            ("tool/t.dart", ""),
        ]);
        let at = |paths: &[&str]| paths.iter().map(|path| root.join(path)).collect::<Vec<_>>();
        let of = |paths: &[&str]| {
            let paths = at(paths);
            plugins(&paths, &nested_options(&paths))
        };
        let one = |file: &str| Plugins::One(root.join(file));
        let several = || {
            Plugins::Unproven(
                "the targets span several analysis contexts, each of which may run its own plugin isolate"
                    .into(),
            )
        };
        for (paths, expected) in [
            (&["."][..], one("analysis_options.yaml")),
            (&["packages/m"], one("analysis_options.yaml")),
            (&["packages/m/lib/a.dart"], one("analysis_options.yaml")),
            (&["lib/r.dart"], one("analysis_options.yaml")),
            (&["packages/m/lib"], Plugins::None),
            (&["packages/m/lib/sub"], Plugins::None),
            (&["lib"], Plugins::None),
            (&["packages/m/lib", "packages/m/lib/sub"], Plugins::None),
            // A file under a folder target shares the folder's context.
            (&["packages/m/lib", "packages/m/lib/a.dart"], Plugins::None),
            (
                &["packages/m/lib", "packages/m"],
                one("analysis_options.yaml"),
            ),
            // Two contexts: the folder's reads the root's plugins through
            // the options map the file's context registered.
            (&["packages/m/lib/sub", "packages/m/lib/a.dart"], several()),
            (&["lib", "packages/m/lib/a.dart"], several()),
            (&["lib/r.dart", "packages/m/lib"], several()),
            (&["tool", "packages/m"], several()),
            // A member with options of its own including the root's: the
            // member folder's context is the workspace root's, a file's
            // the member's own, which holds the file; a folder inside it
            // holds neither.
            (&["packages/n"], one("analysis_options.yaml")),
            (
                &["packages/n/lib/c.dart"],
                one("packages/n/analysis_options.yaml"),
            ),
            (&["packages/n/lib"], Plugins::None),
            // A folder holding its own options file.
            (&["tool"], one("tool/analysis_options.yaml")),
        ] {
            assert_eq!(of(paths), expected, "{paths:?}");
        }
        assert!(same_plugins(&at(&["packages/m"]), &at(&["packages/m"])));
        assert!(same_plugins(&at(&["packages/m/lib"]), &at(&["lib"])));
        assert!(!same_plugins(
            &at(&["packages/m/lib/a.dart"]),
            &at(&["packages/m"])
        ));
        assert!(!same_plugins(
            &at(&["packages/m/lib"]),
            &at(&["packages/m"])
        ));
        // A folder below the roots with its own package config roots a
        // context of its own (a package outside the workspace, or a
        // member's stale resolution).
        std::fs::create_dir_all(root.join("ext/.dart_tool")).expect("mkdir");
        std::fs::write(root.join("ext/.dart_tool/package_config.json"), "{}").expect("write");
        assert_eq!(of(&["."]), several());
        assert_eq!(of(&["packages/m"]), one("analysis_options.yaml"));
        assert_eq!(of(&["ext"]), Plugins::None);
        std::fs::create_dir_all(root.join("packages/m/.dart_tool")).expect("mkdir");
        std::fs::write(root.join("packages/m/.dart_tool/package_config.json"), "{}")
            .expect("write");
        std::fs::remove_dir_all(root.join("ext")).expect("rm");
        assert_eq!(of(&["."]), several());
        // Its own package config makes the member a workspace of its own,
        // rooted at itself, away from the options file.
        assert_eq!(of(&["packages/m"]), Plugins::None);
        std::fs::remove_dir_all(root.join("packages/m/.dart_tool")).expect("rm");
        // So does a `BUILD.gn`.
        std::fs::write(root.join("packages/m/lib/BUILD.gn"), "").expect("write");
        assert_eq!(of(&["packages/m"]), several());
        std::fs::remove_file(root.join("packages/m/lib/BUILD.gn")).expect("rm");
        // Legacy plugins are unproven: they run under any root.
        std::fs::write(
            root.join("analysis_options.yaml"),
            "analyzer:\n  plugins: [x]\n",
        )
        .expect("write");
        assert!(matches!(of(&["packages/m/lib"]), Plugins::Unproven(_)));
        // No plugins: nothing runs anywhere, whatever the contexts.
        std::fs::write(root.join("analysis_options.yaml"), "linter: {}\n").expect("write");
        std::fs::write(root.join("tool/analysis_options.yaml"), "linter: {}\n").expect("write");
        assert_eq!(of(&["."]), Plugins::None);
        assert_eq!(of(&["tool", "packages/m"]), Plugins::None);
        assert!(plugin_free(&at(&["packages/m/lib"])));
    }

    /// The snapshot's reading of what lies below the roots is the walk's:
    /// the options files, and the folders holding a package config or a
    /// `BUILD.gn`.
    #[test]
    fn the_snapshot_finds_what_the_walk_finds() {
        let (_dir, root) = tree(&[
            ("pubspec.yaml", "name: ws\n"),
            ("analysis_options.yaml", "linter: {}\n"),
            (".dart_tool/package_config.json", "{}"),
            ("lib/a.dart", ""),
            ("ext/pubspec.yaml", "name: ext\n"),
            ("ext/.dart_tool/package_config.json", "{}"),
            ("ext/lib/analysis_options.yaml", "linter: {}\n"),
            ("gn/BUILD.gn", ""),
            ("gn/x.dart", ""),
            // A package config outside `.dart_tool` roots nothing.
            ("data/package_config.json", "{}"),
        ]);
        let roots = vec![root.clone()];
        let walked = nested_options(&roots);
        assert_eq!(
            walked.contexts,
            vec![root.clone(), root.join("ext"), root.join("gn")]
        );
        assert_eq!(
            walked.options,
            vec![
                root.join("analysis_options.yaml"),
                root.join("ext/lib/analysis_options.yaml")
            ]
        );
        let snapshot = crate::snapshot::Snapshot::take(&roots, None, &root.join("sdk"));
        assert_eq!(nested_in(&snapshot, &roots, &[]), Some(walked));
    }

    /// Roots over which no isolate starts admit nothing and are plugin
    /// free, though the options above them configure some — and though a
    /// nested options file configures some too: the context's options
    /// map never reads it for the root options file. That nested file's
    /// plugins are left to the main server.
    #[test]
    fn roots_that_run_no_plugins_admit_nothing() {
        let (_dir, root) = tree(&[
            ("pubspec.yaml", "name: ws\nworkspace:\n  - packages/m\n"),
            (
                "analysis_options.yaml",
                "plugins:\n  p:\n    path: tools/p\n",
            ),
            (".dart_tool/package_config.json", "{}"),
            ("packages/m/pubspec.yaml", MEMBER),
            ("packages/m/lib/a.dart", ""),
        ]);
        let lib = vec![root.join("packages/m/lib")];
        assert_eq!(admit(&lib), Ok(None));
        assert!(plugin_free(&lib));
        assert!(admit(&[root.join("packages/m")]).is_ok_and(|plan| plan.is_some()));
        std::fs::create_dir_all(root.join("packages/m/lib/sub")).expect("mkdir");
        std::fs::write(
            root.join("packages/m/lib/sub/analysis_options.yaml"),
            "plugins:\n  q: ^1.0.0\n",
        )
        .expect("write");
        assert!(admit(&lib).is_err());
        assert!(plugin_free(&lib));
    }

    /// The walk skips the folders an `analyzer: exclude:` glob matches, as
    /// the locator's does: a package config or an options file inside one
    /// roots no context and is read by no context — the root options'
    /// globs, a member's own, and a glob that names a folder without the
    /// trailing `/**`. With a symlinked directory in the tree nothing is
    /// skipped. The snapshot reads the same.
    #[test]
    fn excluded_folders_root_no_context() {
        let (_dir, root) = tree(&[
            (
                "pubspec.yaml",
                "name: ws\nworkspace:\n  - packages/m\n  - packages/n\n",
            ),
            (
                "analysis_options.yaml",
                "analyzer:\n  exclude:\n    - tool/vendored/**\n    - \"**/gen/**\"\n    - third_party\nplugins:\n  p:\n    path: tools/p\n",
            ),
            (".dart_tool/package_config.json", "{}"),
            ("packages/m/pubspec.yaml", MEMBER),
            ("packages/m/lib/a.dart", ""),
            ("packages/m/lib/gen/y/.dart_tool/package_config.json", "{}"),
            ("packages/n/pubspec.yaml", MEMBER),
            (
                "packages/n/analysis_options.yaml",
                "include: ../../analysis_options.yaml\nanalyzer:\n  exclude:\n    - lib/skip/**\n",
            ),
            ("packages/n/lib/skip/.dart_tool/package_config.json", "{}"),
            ("tool/vendored/x/.dart_tool/package_config.json", "{}"),
            (
                "tool/vendored/x/analysis_options.yaml",
                "analyzer:\n  plugins: [legacy]\n",
            ),
            ("third_party/z/BUILD.gn", ""),
        ]);
        let roots = vec![root.clone()];
        let walked = nested_options(&roots);
        assert_eq!(walked.contexts, vec![root.clone()]);
        assert_eq!(
            walked.options,
            vec![
                root.join("analysis_options.yaml"),
                root.join("packages/n/analysis_options.yaml")
            ]
        );
        let snapshot = crate::snapshot::Snapshot::take(&roots, None, &root.join("sdk"));
        assert_eq!(nested_in(&snapshot, &roots, &[]), Some(walked.clone()));
        assert_eq!(
            plugins(&roots, &walked),
            Plugins::One(root.join("analysis_options.yaml"))
        );
        // A member target reads its own options' globs.
        let n = vec![root.join("packages/n")];
        assert_eq!(nested_options(&n).contexts, Vec::<PathBuf>::new());
        // A package config the globs do not reach roots a context.
        std::fs::create_dir_all(root.join("packages/m/lib/kept/.dart_tool")).expect("mkdir");
        std::fs::write(
            root.join("packages/m/lib/kept/.dart_tool/package_config.json"),
            "{}",
        )
        .expect("write");
        assert!(matches!(plugins_walked(&roots), Plugins::Unproven(_)));
        std::fs::remove_dir_all(root.join("packages/m/lib/kept")).expect("rm");
        // Below a symlinked directory the globs that match depend on the
        // spelling the locator meets first: nothing is skipped.
        std::os::unix::fs::symlink(root.join("packages"), root.join("linked")).expect("link");
        assert!(
            nested_options(&roots)
                .contexts
                .contains(&root.join("tool/vendored/x"))
        );
        assert!(matches!(plugins_walked(&roots), Plugins::Unproven(_)));
    }

    /// `.dart` library files the locator puts into one context share its
    /// root; files of two contexts, a folder, a part (of a URI or of a
    /// name, alone or beside its library), or a file that does not parse
    /// do not.
    #[test]
    fn files_of_one_location_share_a_context() {
        let (_dir, root) = tree(&[
            (
                "pubspec.yaml",
                "name: ws\nworkspace:\n  - packages/m\n  - packages/n\n",
            ),
            (
                "analysis_options.yaml",
                "analyzer:\n  exclude:\n    - packages/m/lib/gen/**\nplugins:\n  p:\n    path: tools/p\n",
            ),
            (".dart_tool/package_config.json", "{}"),
            ("packages/m/pubspec.yaml", MEMBER),
            ("packages/m/lib/a.dart", "var a = 1;\n"),
            ("packages/m/lib/gen/g.dart", "var g = 1;\n"),
            ("packages/m/lib/sub/b.dart", "part of '../a.dart';\n"),
            ("packages/m/lib/named.dart", "part of m.named;\n"),
            ("packages/m/lib/broken.dart", "var = ;\n"),
            ("packages/n/pubspec.yaml", MEMBER),
            ("packages/n/analysis_options.yaml", INCLUDE_ROOT_2),
            ("packages/n/lib/c.dart", "var c = 1;\n"),
            ("lib/r.dart", "library r;\n"),
        ]);
        let at = |paths: &[&str]| paths.iter().map(|path| root.join(path)).collect::<Vec<_>>();
        let shared = Some(root.clone());
        assert_eq!(file_context(&at(&["packages/m/lib/a.dart"]), false), shared);
        assert_eq!(
            file_context(&at(&["packages/m/lib/a.dart", "lib/r.dart"]), true),
            shared
        );
        assert_eq!(
            file_context(&at(&["packages/n/lib/c.dart"]), true),
            Some(root.join("packages/n"))
        );
        // An excluded file pools where the plugin isolate collects over
        // the files (3.13), not where it collects over the context root.
        let excluded = at(&["packages/m/lib/a.dart", "packages/m/lib/gen/g.dart"]);
        assert_eq!(file_context(&excluded, false), shared);
        assert_eq!(file_context(&excluded, true), None);
        for paths in [
            &["packages/m/lib/a.dart", "packages/n/lib/c.dart"][..],
            &["packages/m/lib"],
            &["packages/m/lib/a.dart", "packages/m/lib"],
            &["packages/m/lib/named.dart"],
            &["packages/m/lib/sub/b.dart"],
            &["packages/m/lib/a.dart", "packages/m/lib/sub/b.dart"],
            &["packages/m/lib/broken.dart"],
            &["packages/m/lib/missing.dart"],
            &["pubspec.yaml"],
        ] {
            assert_eq!(file_context(&at(paths), false), None, "{paths:?}");
        }
    }

    /// A folder's walk analyzes a file below it unless a dot-named folder
    /// or an exclude glob — of the folder's options, an included file's,
    /// or a nested options file's on the way — lies between them; a
    /// folder passes unless such an exclusion holds it.
    #[test]
    fn a_folder_walk_analyzes_what_no_exclusion_holds() {
        let (_dir, root) = tree(&[
            ("pubspec.yaml", "name: ws\nworkspace:\n  - mem\n"),
            (".dart_tool/package_config.json", "{}"),
            (
                "analysis_options.yaml",
                "include: shared.yaml\nanalyzer:\n  exclude:\n    - lib/gen/**\n",
            ),
            ("shared.yaml", "analyzer:\n  exclude:\n    - tool/**\n"),
            ("lib/a.dart", ""),
            ("lib/gen/g.dart", ""),
            ("lib/.hidden/h.dart", ""),
            ("tool/t.dart", ""),
            ("mem/pubspec.yaml", MEMBER),
            (
                "mem/analysis_options.yaml",
                "analyzer:\n  exclude:\n    - lib/skip.dart\n",
            ),
            ("mem/lib/m.dart", ""),
            ("mem/lib/skip.dart", ""),
        ]);
        let walks = |dir: &str, path: &str| walk_analyzes(&root.join(dir), &root.join(path));
        assert!(walks("", "lib/a.dart"));
        assert!(walks("lib", "lib/a.dart"));
        assert!(walks("mem", "mem/lib/m.dart"));
        assert!(walks("", "mem/lib/m.dart"));
        assert!(walks("lib", "lib"));
        for (dir, path) in [
            ("", "lib/gen/g.dart"),
            ("lib", "lib/gen/g.dart"),
            ("lib/gen", "lib/gen/g.dart"),
            ("lib", "lib/.hidden/h.dart"),
            ("", "tool/t.dart"),
            ("mem", "mem/lib/skip.dart"),
            ("", "mem/lib/skip.dart"),
            ("lib/gen", "lib/gen"),
            ("mem", "lib/a.dart"),
        ] {
            assert!(!walks(dir, path), "{dir} {path}");
        }
    }

    /// A file the walk drops for a glob over a folder above it, which no
    /// glob names itself, is shadowed: an overlay would have the server
    /// analyze it. A file a glob names, one below a dot-named folder, and
    /// one the walk takes are not.
    #[test]
    fn a_file_below_a_globbed_folder_no_glob_names_is_shadowed() {
        let (_dir, root) = tree(&[
            ("pubspec.yaml", "name: x\n"),
            (".dart_tool/package_config.json", "{}"),
            (
                "analysis_options.yaml",
                "analyzer:\n  exclude:\n    - lib/g2*\n    - lib/gen/**\n    - lib/both\n    - lib/both/b.dart\n",
            ),
            ("lib/a.dart", ""),
            ("lib/g2/x/h.dart", ""),
            ("lib/gen/x/g.dart", ""),
            ("lib/both/b.dart", ""),
            ("lib/both/c.dart", ""),
            ("lib/.dot/d.dart", ""),
        ]);
        let files: Vec<PathBuf> = [
            "lib/a.dart",
            "lib/g2/x/h.dart",
            "lib/gen/x/g.dart",
            "lib/both/b.dart",
            "lib/both/c.dart",
            "lib/.dot/d.dart",
        ]
        .iter()
        .map(|rel| root.join(rel))
        .collect();
        let paths: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
        let mut found: Vec<PathBuf> = shadowed(std::slice::from_ref(&root), &paths)
            .into_iter()
            .collect();
        found.sort();
        assert_eq!(
            found,
            [root.join("lib/both/c.dart"), root.join("lib/g2/x/h.dart")]
        );
    }

    /// A single-file target is not below itself: its edits are not
    /// shadowed, whether it is the only root or sits beside the folder
    /// root, while a file below the folder that a glob over a folder
    /// above it drops still is.
    #[test]
    fn a_file_target_is_not_shadowed_by_itself() {
        let (_dir, root) = tree(&[
            ("pubspec.yaml", "name: x\n"),
            (".dart_tool/package_config.json", "{}"),
            (
                "analysis_options.yaml",
                "analyzer:\n  exclude:\n    - lib/both\n",
            ),
            ("lib/a.dart", ""),
            ("lib/both/c.dart", ""),
        ]);
        let (a, c) = (root.join("lib/a.dart"), root.join("lib/both/c.dart"));
        assert!(shadowed(std::slice::from_ref(&a), &[a.as_path()]).is_empty());
        assert!(shadowed(std::slice::from_ref(&c), &[c.as_path()]).is_empty());
        let found = shadowed(&[root.clone(), a.clone()], &[a.as_path(), c.as_path()]);
        assert_eq!(found, std::iter::once(c).collect());
    }

    /// Where the context root's collection (0.3.14) and the targets' own
    /// report other plugin rows: a target the root's walk excludes, a
    /// part whose library lies outside the targets, a member below two
    /// options files. Anything else is proven.
    #[test]
    fn rooted_rows_follow_the_root_walk_and_the_parts() {
        let (_dir, root) = tree(&[
            (
                "pubspec.yaml",
                "name: ws\nworkspace:\n  - packages/m\n  - packages/deep/n\n",
            ),
            (
                "analysis_options.yaml",
                "analyzer:\n  exclude:\n    - packages/m/lib/gen/**\nplugins:\n  p:\n    path: tools/p\n",
            ),
            (".dart_tool/package_config.json", "{}"),
            ("packages/m/pubspec.yaml", MEMBER),
            ("packages/m/lib/a.dart", "part 'sub/p.dart';\nvar a = 1;\n"),
            (
                "packages/m/lib/sub/p.dart",
                "part of '../a.dart';\nvar p = 1;\n",
            ),
            ("packages/m/lib/sub/q.dart", "var q = 1;\n"),
            (
                "packages/m/legacy/named.dart",
                "library m.named;\npart 'np.dart';\n",
            ),
            ("packages/m/legacy/np.dart", "part of m.named;\n"),
            ("packages/m/lib/gen/g.dart", "var g = 1;\n"),
            ("packages/m/lib/.hidden/h.dart", "var h = 1;\n"),
            (
                "packages/deep/analysis_options.yaml",
                "include: ../analysis_options.yaml\n",
            ),
            ("packages/deep/n/pubspec.yaml", MEMBER),
            ("packages/deep/n/analysis_options.yaml", INCLUDE_ROOT_2),
            ("packages/deep/n/lib/c.dart", "var c = 1;\n"),
        ]);
        let options = root.join("analysis_options.yaml");
        let of = |paths: &[&str]| {
            let paths: Vec<PathBuf> = paths
                .iter()
                .map(|path| {
                    if *path == "." {
                        root.clone()
                    } else {
                        root.join(path)
                    }
                })
                .collect();
            rooted_rows_unproven(&paths, &options)
        };
        for proven in [
            &["."][..],
            &["packages/m/lib"],
            &["packages/m/lib/a.dart"],
            &["packages/m/lib/sub/q.dart"],
            &["packages/m/lib/sub", "packages/m/lib/a.dart"],
            &[".", "packages/m/legacy/np.dart"],
        ] {
            assert_eq!(of(proven), None, "{proven:?}");
        }
        for unproven in [
            &["packages/m/lib/gen/g.dart"][..],
            &["packages/m/lib/gen"],
            &["packages/m/lib/.hidden/h.dart"],
            &["packages/m/lib/sub/p.dart"],
            &["packages/m/lib/sub"],
            &["packages/m/legacy/np.dart"],
            // A `part of <name>` part's library is not proven.
            &["packages/m"],
            &["packages/deep/n"],
            &[".", "packages/m/lib/gen/g.dart"],
        ] {
            assert!(of(unproven).is_some(), "{unproven:?}");
        }
    }
}
