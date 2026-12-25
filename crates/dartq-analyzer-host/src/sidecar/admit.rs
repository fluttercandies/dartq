//! Admission: whether a workspace's plugins run in the sidecar, and the
//! options overlay that takes them away from the main server.
//!
//! Only one shape is admitted — the one whose analyzer semantics were
//! read in analyzer 12.1 and proven by differential runs:
//!
//! * a top-level `plugins:` map in the context root's options file (the
//!   nearest `analysis_options.yaml` above every analysis root), each
//!   value a version string or a map of `path`/`version`/`diagnostics`
//!   with exactly one source, `diagnostics` a map of legal severities —
//!   the forms `_PluginsOptionsValidator` (3.13: `_ParsedPluginsData`)
//!   accepts silently, so blanking the section changes no diagnostic of
//!   the options file itself;
//! * no `plugins:` anywhere on that file's `include:` chain, no legacy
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
//! Roots none of whose contexts enables plugins ([`reaches`]: a folder
//! inside a package, under options that configure them, is a context of
//! its own whose root does not hold that options file) admit nothing:
//! `dart analyze` runs no plugin over them, and neither does the
//! sidecar.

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
    /// The context root's options file, the one whose `plugins:` moves.
    pub options: PathBuf,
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

/// [`admit`] with the nested options files given (`None`: walked for).
pub(crate) fn admit_with(
    roots: &[PathBuf],
    nested: Option<Vec<PathBuf>>,
) -> Result<Option<Plan>, String> {
    // No context of these roots enables plugins (`reaches`): the server
    // runs none, and neither may the sidecar — unless a nested options
    // file configures some, whose context is not modeled.
    if !reaches(roots) {
        let nested = nested.unwrap_or_else(|| nested_options(roots));
        return if nested.iter().all(clean) {
            Ok(None)
        } else {
            Err("a nested options file configures plugins under roots that run none".into())
        };
    }
    let found = roots
        .iter()
        .map(|root| nearest_options(root))
        .collect::<Result<Vec<_>, _>>()?;
    let first = found.first().cloned().flatten();
    if found.iter().any(|other| *other != first) {
        return Err("the analysis roots sit under different options files".into());
    }
    let Some(options) = first else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&options)
        .map_err(|error| format!("{}: {error}", options.display()))?;
    let map = parse(&text, &options)?;
    let Some(plugins) = map.get("plugins") else {
        return Ok(None);
    };
    let plugins = plugins_of(plugins, options.parent().expect("a file has a parent"))?;
    if legacy_plugins(&map) {
        return Err(format!(
            "{} also configures legacy analyzer plugins",
            options.display()
        ));
    }
    let mut seen = vec![options.clone()];
    let config = package_config(&options);
    for include in includes(&map, &options, config.as_deref())? {
        chain_clean(&include, &mut seen, 1, config.as_deref(), false)?;
    }
    // Each nested file's chain on its own, all at once; the first
    // failure in path order is the reason.
    let nested = nested.unwrap_or_else(|| nested_options(roots));
    let checked: Vec<Result<(), String>> = nested
        .par_iter()
        .filter(|nested| **nested != options)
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
        overlay,
        plugins,
    }))
}

/// Whether the server runs no plugins over `roots`: no options file the
/// analysis reads configures plugins of either kind — the nearest one
/// above each root and every nested one under them, include chains
/// followed — or none of the contexts enables the ones configured
/// ([`reaches`]) and no nested file configures any. A file that cannot
/// be read or parsed, or a candidate path that is no file, counts as
/// configuring them.
pub(crate) fn plugin_free(roots: &[PathBuf]) -> bool {
    if !reaches(roots) {
        return nested_options(roots).iter().all(clean);
    }
    let Ok(nearest) = roots
        .iter()
        .map(|root| nearest_options(root))
        .collect::<Result<Vec<_>, _>>()
    else {
        return false;
    };
    nearest.iter().flatten().all(clean) && nested_options(roots).iter().all(clean)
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

/// Every options file under `roots`, through the directories the
/// analyzer's walk enters (dot-prefixed names skipped) and symlinked
/// directories followed once — in path order. Real directories are walked
/// first, in parallel (a real subdirectory of a canonical directory is
/// canonical under the parent's spelling, so only links pay a
/// `realpath`, and `d_type` spares a stat per entry); the symlinked
/// directories they hold follow in path order, each once per canonical
/// target, until none is new.
fn nested_options(roots: &[PathBuf]) -> Vec<PathBuf> {
    let visited = parking_lot::Mutex::new(FxHashSet::default());
    let mut found = Vec::new();
    let mut links: Vec<PathBuf> = roots.iter().filter(|root| root.is_dir()).cloned().collect();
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
        let (files, more): (Vec<Vec<PathBuf>>, Vec<Vec<PathBuf>>) = walked
            .par_iter()
            .map(|(dir, canonical)| {
                let (mut files, mut links) = (Vec::new(), Vec::new());
                walk(dir, canonical, &visited, &mut files, &mut links);
                (files, links)
            })
            .unzip();
        found.extend(files.into_iter().flatten());
        links = more.into_iter().flatten().collect();
    }
    found.sort();
    found
}

/// The options files [`nested_options`] finds under `roots`, read off a
/// freshness snapshot that covers them (its walk enters the same
/// directories and records every `.yaml` file). `None` when the snapshot
/// cannot tell: an options file under a symlinked directory's target
/// outside the roots (the walk records it under the target's spelling),
/// or a directory under that name.
pub(crate) fn nested_in(
    snapshot: &crate::snapshot::Snapshot,
    roots: &[PathBuf],
    links: &[(PathBuf, PathBuf)],
) -> Option<Vec<PathBuf>> {
    let mut found = Vec::new();
    for (path, _) in snapshot.entries() {
        let mut components = path.components().rev();
        let last = components.next();
        if components.any(|part| part.as_os_str() == OPTIONS) {
            return None;
        }
        if last.is_none_or(|last| last.as_os_str() != OPTIONS) {
            continue;
        }
        if roots.iter().any(|root| path.starts_with(root)) {
            found.push(path.to_path_buf());
        } else if links.iter().any(|(target, _)| path.starts_with(target)) {
            return None;
        }
    }
    Some(found)
}

/// One real directory (`canonical` its canonical spelling, already
/// visited): its options files into `found`, its real subdirectories in
/// parallel, its symlinked ones into `links` for the next round.
fn walk(
    dir: &Path,
    canonical: &Path,
    visited: &parking_lot::Mutex<FxHashSet<PathBuf>>,
    found: &mut Vec<PathBuf>,
    links: &mut Vec<PathBuf>,
) {
    use rayon::prelude::*;

    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dirs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.as_encoded_bytes().first() == Some(&b'.') {
            continue;
        }
        let path = entry.path();
        if name == OPTIONS {
            found.push(path);
            continue;
        }
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => {
                let real = canonical.join(&name);
                if visited.lock().insert(real.clone()) {
                    dirs.push((path, real));
                }
            }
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
    let nested: Vec<(Vec<PathBuf>, Vec<PathBuf>)> = dirs
        .par_iter()
        .map(|(dir, real)| {
            let (mut files, mut links) = (Vec::new(), Vec::new());
            walk(dir, real, visited, &mut files, &mut links);
            (files, links)
        })
        .collect();
    for (files, more) in nested {
        found.extend(files);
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

/// Whether the official server, handed `paths` (canonical directories
/// and files) as its `included` set, runs analyzer plugins: whether a
/// context root its locator builds for them enables any. `true` whenever
/// the answer is not proven, which keeps the plugins where they ran.
///
/// The server starts a context's plugin isolate from the context root's
/// options file read through the context's own options map
/// (`AnalysisDriver.pluginsOptions`: `getAnalysisOptionsForFile` of that
/// file), and the map only holds folders under the context root, so the
/// `plugins:` of an options file outside the root are not that
/// context's. Which root a path gets is `ContextLocator._locateRoots`':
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
/// Once one context enables plugins, the isolate analyzes every
/// `included` path (`PluginIsolate._updatePluginRoots`), so the rows a
/// run reports are the union's. Legacy `analyzer: plugins:` are read off
/// the options file directly, under any root: they are unproven.
/// Nested contexts (another package config below a root) are not
/// modeled: the admission refuses every nested options file that
/// configures plugins, and the main server then runs them as
/// `dart analyze` does.
pub(crate) fn reaches(paths: &[PathBuf]) -> bool {
    plugin_contexts(paths).is_none_or(|enabling| !enabling.is_empty())
}

/// Whether the official server runs the same plugins over `a` as over
/// `b` ([`plugin_contexts`]); unproven counts as the same.
pub(crate) fn same_plugins(a: &[PathBuf], b: &[PathBuf]) -> bool {
    a == b
        || match (plugin_contexts(a), plugin_contexts(b)) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
}

/// The options files whose plugins the official server runs over `paths`
/// ([`reaches`]): one per context that enables them, sorted — the plugin
/// isolates it starts. `None` when unproven (legacy plugins among them).
pub(crate) fn plugin_contexts(paths: &[PathBuf]) -> Option<Vec<PathBuf>> {
    let mut enabling: Vec<PathBuf> = contexts_of(paths)?
        .into_iter()
        .filter(|context| context.enabled)
        .filter_map(|context| context.options)
        .collect();
    enabling.sort();
    enabling.dedup();
    Some(enabling)
}

/// One context root the model built: its folder, how its location reads
/// (options file, package config) and whether it enables plugins.
struct Context {
    root: PathBuf,
    options: Option<PathBuf>,
    config: Option<PathBuf>,
    enabled: bool,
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
/// enables plugins; `None` when its include chain cannot be read or
/// configures legacy plugins, which every context runs.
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

/// The context roots `ContextLocator` builds for `paths` ([`reaches`]),
/// `None` when unproven.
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
        let enabled = enables(&root, options.as_deref())?;
        contexts.push(Context {
            root,
            options,
            config,
            enabled,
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
        let enabled = enables(dir, options.as_deref())?;
        contexts.push(Context {
            root: dir.clone(),
            options,
            config,
            enabled,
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
        let enabled = enables(&root, options.as_deref())?;
        contexts.push(Context {
            root,
            options,
            config,
            enabled,
        });
    }
    Some(contexts)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            ("pkg/analysis_options.yaml", "not: [yaml"),
        ] {
            let original = std::fs::read_to_string(root.join(file)).expect("read");
            std::fs::write(root.join(file), text).expect("write");
            assert!(!plugin_free(std::slice::from_ref(&root)), "{file}: {text}");
            std::fs::write(root.join(file), original).expect("restore");
        }
    }

    /// The official runs `reaches` models, over a pub workspace whose
    /// root options configure a plugin: a member package, the workspace
    /// root and a file run it; a folder inside a package (the root's
    /// own `lib` too) runs none, unless another target in the run builds
    /// a context that does — a file elsewhere, the member itself — or
    /// the folder holds its own options file.
    #[test]
    fn reaches_follows_the_context_roots_dart_analyze_builds() {
        let (_dir, root) = tree(&[
            ("pubspec.yaml", "name: ws\nworkspace:\n  - packages/m\n"),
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
        for (paths, runs) in [
            (&["."][..], true),
            (&["packages/m"], true),
            (&["packages/m/lib/a.dart"], true),
            (&["lib/r.dart"], true),
            (&["packages/m/lib"], false),
            (&["packages/m/lib/sub"], false),
            (&["lib"], false),
            (&["packages/m/lib", "packages/m/lib/sub"], false),
            // A file under a folder target shares the folder's context.
            (&["packages/m/lib", "packages/m/lib/a.dart"], false),
            (&["packages/m/lib/sub", "packages/m/lib/a.dart"], true),
            (&["lib", "packages/m/lib/a.dart"], true),
            (&["packages/m/lib", "packages/m"], true),
            (&["lib/r.dart", "packages/m/lib"], true),
            // A member with options of its own including the root's: the
            // member folder's context is the workspace root's, a file's
            // the member's own, which holds the file; a folder inside it
            // holds neither.
            (&["packages/n"], true),
            (&["packages/n/lib/c.dart"], true),
            (&["packages/n/lib"], false),
            // A folder holding its own options file.
            (&["tool"], true),
        ] {
            assert_eq!(reaches(&at(paths)), runs, "{paths:?}");
        }
        // Which plugins: the contexts' own options files.
        assert_eq!(
            plugin_contexts(&at(&["tool", "packages/m"])),
            Some(vec![
                root.join("analysis_options.yaml"),
                root.join("tool/analysis_options.yaml")
            ])
        );
        assert!(same_plugins(
            &at(&["packages/m/lib/a.dart"]),
            &at(&["packages/m"])
        ));
        assert!(!same_plugins(
            &at(&["packages/m/lib"]),
            &at(&["packages/m"])
        ));
        assert!(!same_plugins(&at(&["tool/t.dart"]), &at(&["."])));
        // Legacy plugins are unproven: they run under any root.
        std::fs::write(
            root.join("analysis_options.yaml"),
            "analyzer:\n  plugins: [x]\n",
        )
        .expect("write");
        assert!(reaches(&at(&["packages/m/lib"])));
        assert_eq!(plugin_contexts(&at(&["packages/m/lib"])), None);
        // No plugins: nothing runs anywhere.
        std::fs::write(root.join("analysis_options.yaml"), "linter: {}\n").expect("write");
        assert!(!reaches(&at(&["."])));
        assert!(plugin_free(&at(&["packages/m/lib"])));
    }

    /// Roots whose contexts run no plugins admit nothing and are plugin
    /// free, though the options above them configure some; a nested
    /// options file that configures plugins under them refuses.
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
        assert!(!plugin_free(&lib));
    }
}
