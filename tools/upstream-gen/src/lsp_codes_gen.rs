//! `lsp-codes-gen` — regenerates the IDE route's code seeds
//! (`crates/dartq-analyzer-host/src/ide/codes/*.tsv`) from upstream Dart
//! SDK trees, one tree per released version.
//!
//! A language server's diagnostic drops the classic row's `type` and joins
//! the correction onto the message; the IDE route rebuilds both per code
//! from a table. Each seed table is that table read off the registries
//! the server builds every diagnostic from — the analyzer's, the
//! linter's and the server's own `diagnostic.g.dart` — for the versions
//! whose registries yield it byte for byte.
//!
//! Usage (from the workspace root):
//!
//! ```text
//! cargo run -p upstream-gen --bin lsp-codes-gen -- [--check] --out <dir> <version>=<dart-sdk-tree>...
//! ```
//!
//! Each tree needs only the three registry files at their SDK paths.
//! Versions whose tables agree share one file, named for the first of
//! them and listing all; `--check` diffs instead of writing.

#![allow(clippy::too_many_lines)]

// The table reader is shared with `analyzer-codes-gen`, whose folding and
// rendering this table does not use.
#[allow(dead_code)]
mod registry;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const REGISTRIES: [&str; 3] = [
    "pkg/analyzer/lib/src/diagnostic/diagnostic.g.dart",
    "pkg/linter/lib/src/diagnostic.g.dart",
    "pkg/analysis_server/lib/src/diagnostic.g.dart",
];

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("lsp-codes-gen: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut check = false;
    let mut out = None;
    let mut trees: Vec<(Version, PathBuf)> = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--check" => check = true,
            "--out" => out = Some(PathBuf::from(args.next().ok_or("--out needs a dir")?)),
            pair => {
                let (version, tree) = pair
                    .split_once('=')
                    .ok_or_else(|| format!("{pair}: expected <version>=<dart-sdk-tree>"))?;
                trees.push((Version::parse(version)?, PathBuf::from(tree)));
            }
        }
    }
    let out = out.ok_or("usage: lsp-codes-gen [--check] --out <dir> <version>=<tree>...")?;
    if trees.is_empty() {
        return Err("no trees".into());
    }
    trees.sort();
    let mut groups: Vec<(Vec<Version>, String)> = Vec::new();
    for (version, tree) in &trees {
        let rows = table(tree)?;
        match groups.iter_mut().find(|(_, other)| *other == rows) {
            Some((versions, _)) => versions.push(*version),
            None => groups.push((vec![*version], rows)),
        }
    }
    let mut drift = Vec::new();
    for (versions, rows) in &groups {
        let path = out.join(format!("{}.tsv", versions[0]));
        let document = render(versions, rows);
        if check {
            if fs::read_to_string(&path).ok().as_deref() != Some(document.as_str()) {
                drift.push(path.display().to_string());
            }
        } else {
            fs::create_dir_all(&out).map_err(|error| format!("{}: {error}", out.display()))?;
            fs::write(&path, document).map_err(|error| format!("{}: {error}", path.display()))?;
            println!(
                "lsp-codes-gen: {} rows for {}",
                rows.lines().count(),
                join(versions)
            );
        }
    }
    if drift.is_empty() {
        Ok(())
    } else {
        Err(format!("stale: {}", drift.join(", ")))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Version(u32, u32, u32);

impl Version {
    fn parse(text: &str) -> Result<Self, String> {
        let parts: Vec<u32> = text
            .split('.')
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| format!("{text}: not a released version"))?;
        match parts.as_slice() {
            [major, minor, patch] => Ok(Self(*major, *minor, *patch)),
            _ => Err(format!("{text}: not a released version")),
        }
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

fn join(versions: &[Version]) -> String {
    versions
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ")
}

/// What every registry entry of one code name agrees on, or `None` when
/// the entries disagree: the type, and whether a correction comes with
/// every diagnostic of the code.
type Facts = Option<(String, bool)>;

/// The table rows of one tree: `code TAB type TAB +|-`, sorted by code.
///
/// A diagnostic's correction is its code's template formatted with the
/// diagnostic's arguments (`Diagnostic.tmp`), so it is there exactly when
/// the template is — except that a result read back from the byte store
/// turns an empty correction into none (`AnalysisDriver`'s decode): a
/// template of placeholders alone could format empty, and its code is
/// left out. So is a name whose entries (a `sharedName` family, or an
/// analyzer code and a lint of one name) disagree on either fact.
fn table(tree: &Path) -> Result<String, String> {
    let mut facts: BTreeMap<String, Facts> = BTreeMap::new();
    for file in REGISTRIES {
        let path = tree.join(file);
        let src =
            fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        let entries = registry::parse_registry(&src)
            .map_err(|error| format!("{}:{error}", path.display()))?;
        for entry in entries {
            let correction = match &entry.correction {
                Some(template) if placeholders_only(template) => {
                    facts.insert(entry.name.clone(), None);
                    continue;
                }
                correction => correction.is_some(),
            };
            let these = Some((entry.dtype.clone(), correction));
            facts
                .entry(entry.name.clone())
                .and_modify(|known| {
                    if *known != these {
                        *known = None;
                    }
                })
                .or_insert(these);
        }
    }
    let mut rows = String::new();
    for (name, facts) in facts {
        if let Some((dtype, correction)) = facts {
            let mark = if correction { '+' } else { '-' };
            writeln!(rows, "{name}\t{dtype}\t{mark}").expect("a String takes writes");
        }
    }
    Ok(rows)
}

/// Whether `template` is nothing but `{n}` placeholders.
fn placeholders_only(template: &str) -> bool {
    let mut rest = template;
    while let Some(after) = rest.strip_prefix('{') {
        let Some(end) = after.find('}') else {
            return false;
        };
        if after[..end].is_empty() || !after[..end].bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        rest = &after[end + 1..];
    }
    rest.is_empty()
}

fn render(versions: &[Version], rows: &str) -> String {
    let mut out = String::new();
    out.push_str(
        "# dartq IDE route code seeds — generated, DO NOT EDIT. Regenerate with\n\
         #   cargo run -p upstream-gen --bin lsp-codes-gen -- --out crates/dartq-analyzer-host/src/ide/codes <version>=<dart-sdk-tree>...\n\
         # Source: pkg/analyzer/lib/src/diagnostic/diagnostic.g.dart,\n\
         #   pkg/linter/lib/src/diagnostic.g.dart and\n\
         #   pkg/analysis_server/lib/src/diagnostic.g.dart of each version's tag.\n\
         # Columns: <code> TAB <type> TAB <+: every diagnostic of the code has a\n\
         #   correction, -: none does>. A code whose registry entries disagree, or\n\
         #   whose correction template is placeholders alone, is left out.\n",
    );
    let _ = writeln!(out, "# versions: {}", join(versions));
    out.push_str(rows);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_templates_are_told_apart() {
        assert!(placeholders_only("{0}"));
        assert!(placeholders_only("{0}{1}"));
        assert!(!placeholders_only("Try {0}."));
        assert!(!placeholders_only("{}"));
        assert!(placeholders_only(""), "an empty template formats empty");
    }
}
