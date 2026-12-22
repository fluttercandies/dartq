//! `ide-upstream` — checks the upstream facts the IDE route (`dartq ide
//! proxy`) rests on against one Dart SDK tag and the pub packages its
//! plugin isolate resolves.
//!
//! `tools/ide-upstream/facts.yaml` lists each fact: what the route relies
//! on, which routes rely on it, where dartq relies on it, and its anchors
//! — a declaration (`symbol: Class/member`) in a file of the SDK tree,
//! of a pub package (`in: pub:<name>`), or of a DEPS-pinned repository
//! (`in: dep:<name>`); a `needle` (token text that must occur inside the
//! declaration) or a `text` (raw text that must occur in the file) turns
//! an anchor into a presence check. A declaration's value is the hash of
//! its tokens (comments and layout do not count); `seen.tsv` records,
//! per fact and anchor, every value met and its verdict:
//!
//! * `verified` — read for the proof the route's code documents;
//! * `same` — differs from a verified value, read, semantics unchanged;
//! * `changed` — semantics differ (the note says how); the routes the
//!   fact backs are blocked on the versions carrying it;
//! * `pending` — recorded, not yet read.
//!
//! Usage (from the workspace root):
//!
//! ```text
//! cargo run -p ide-upstream -- check  --sdk <tag> [--pub <name>=<version>]... [--dart <dart>] [--json] [--no-diff]
//! cargo run -p ide-upstream -- record --sdk <tag> [--pub ...] [--verdict pending|verified|same]
//! cargo run -p ide-upstream -- resolve --sdk <tag>
//! cargo run -p ide-upstream -- show   --sdk <tag> [--pub ...] <fact-id>
//! ```
//!
//! `check` exits 1 when a fact's value has no `verified`/`same`/`changed`
//! verdict (it prints the diff against the verified value) or its anchor
//! is gone without one; adjudicated changes only block routes. Unpinned
//! pub packages resolve as the SDK's plugin isolate resolves them: by
//! `dart pub get` of the generated package when `--dart` names the SDK's
//! `dart`, else by [`pub_resolve`]'s reading of pub.dev's listings. Trees are cached under `$XDG_CACHE_HOME/dartq/
//! ide-upstream` (`~/.cache` without it): the SDK as a shallow sparse
//! clone of the tag, pub packages from `$PUB_CACHE` or pub.dev's
//! archive. `DARTQ_SDK_SRC=<dir>` reuses checkouts named
//! `<dir>/dart-sdk-<tag>` or `<dir>/<tag>`.

#![allow(clippy::too_many_lines)]

mod extract;
mod pub_resolve;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use serde::Deserialize;

use pub_resolve::Version;

const FACTS: &str = "tools/ide-upstream/facts.yaml";
const SEEN: &str = "tools/ide-upstream/seen.tsv";
const SDK_REPO: &str = "https://github.com/dart-lang/sdk.git";
const ROUTES: &[&str] = &["core-lsp", "core-legacy", "offload-lsp", "offload-legacy"];

#[derive(Deserialize)]
struct Facts {
    deps: BTreeMap<String, Dep>,
    facts: Vec<Fact>,
}

/// A repository the SDK pins in `DEPS` by a revision variable.
#[derive(Deserialize)]
struct Dep {
    var: String,
    repo: String,
    dir: String,
}

#[derive(Deserialize)]
struct Fact {
    id: String,
    summary: String,
    routes: Vec<String>,
    dartq: Vec<String>,
    /// The SDK versions the fact applies to: `>= since`, `< until`.
    since: Option<String>,
    until: Option<String>,
    anchors: Vec<Anchor>,
}

#[derive(Deserialize)]
struct Anchor {
    #[serde(rename = "in", default = "sdk")]
    source: String,
    path: String,
    symbol: Option<String>,
    needle: Option<String>,
    text: Option<String>,
    /// Where the declaration moved on other versions, tried in order when
    /// the anchor itself is absent (`path` defaults to the anchor's).
    #[serde(default)]
    alt: Vec<Alt>,
}

#[derive(Deserialize, Clone)]
struct Alt {
    path: Option<String>,
    symbol: Option<String>,
}

fn sdk() -> String {
    "sdk".to_owned()
}

impl Anchor {
    fn key(&self) -> String {
        let mut key = format!("{}:{}", self.source, self.path);
        if let Some(symbol) = &self.symbol {
            let _ = write!(key, "#{symbol}");
        }
        for probe in [&self.needle, &self.text].into_iter().flatten() {
            let _ = write!(key, "?{}", &blake3::hash(probe.as_bytes()).to_hex()[..8]);
        }
        key
    }
}

/// One `seen.tsv` row.
struct Seen {
    fact: String,
    anchor: String,
    value: String,
    verdict: String,
    versions: BTreeSet<String>,
    note: String,
}

fn load_seen() -> Vec<Seen> {
    let text = std::fs::read_to_string(SEEN).unwrap_or_default();
    text.lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .map(|line| {
            let mut cols = line.splitn(6, '\t');
            let mut col = || cols.next().unwrap_or("").to_owned();
            Seen {
                fact: col(),
                anchor: col(),
                value: col(),
                verdict: col(),
                versions: col()
                    .split(',')
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
                    .collect(),
                note: col(),
            }
        })
        .collect()
}

fn save_seen(rows: &mut [Seen]) {
    rows.sort_by(|a, b| (&a.fact, &a.anchor, &a.value).cmp(&(&b.fact, &b.anchor, &b.value)));
    let mut out = String::from(
        "# fact\tanchor\tvalue\tverdict\tversions\tnote — maintained by `ide-upstream record`;\n\
         # verdicts: verified | same | changed | pending (see tools/ide-upstream/src/main.rs)\n",
    );
    for row in rows.iter() {
        let versions: Vec<_> = row.versions.iter().map(String::as_str).collect();
        let _ = writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}",
            row.fact,
            row.anchor,
            row.value,
            row.verdict,
            versions.join(","),
            row.note
        );
    }
    std::fs::write(SEEN, out).unwrap_or_else(|error| fail(&format!("writing {SEEN}: {error}")));
}

fn fail(message: &str) -> ! {
    eprintln!("ide-upstream: {message}");
    std::process::exit(2)
}

fn cache_root() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".cache"),
        PathBuf::from,
    );
    base.join("dartq").join("ide-upstream")
}

fn run(command: &mut Command) -> String {
    let output = command
        .output()
        .unwrap_or_else(|error| fail(&format!("{command:?}: {error}")));
    if !output.status.success() {
        fail(&format!(
            "{command:?} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn git(dir: &Path) -> Command {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir);
    command
}

/// The source trees one check reads.
struct Trees {
    sdk_tag: String,
    sdk: PathBuf,
    /// Our sparse clone (directories are added on demand), or a reused checkout.
    sparse: bool,
    pubs: BTreeMap<String, String>,
    deps: BTreeMap<String, (PathBuf, String)>,
}

impl Trees {
    fn open(
        tag: &str,
        facts: &Facts,
        pins: &BTreeMap<String, String>,
        dart: Option<&Path>,
    ) -> Self {
        let (sdk, sparse) = sdk_tree(tag, facts);
        let mut trees = Self {
            sdk_tag: tag.to_owned(),
            sdk,
            sparse,
            pubs: pins.clone(),
            deps: BTreeMap::new(),
        };
        let wanted: BTreeSet<_> = facts
            .facts
            .iter()
            .flat_map(|fact| &fact.anchors)
            .filter_map(|anchor| anchor.source.strip_prefix("pub:"))
            .collect();
        if wanted.iter().any(|name| !trees.pubs.contains_key(*name)) {
            let resolution = resolve(&trees, dart);
            for (name, version) in [
                ("analysis_server_plugin", resolution.plugin),
                ("analyzer", resolution.analyzer),
                ("analyzer_plugin", resolution.analyzer_plugin),
            ] {
                trees
                    .pubs
                    .entry(name.to_owned())
                    .or_insert_with(|| version.to_string());
            }
        }
        for (name, dep) in &facts.deps {
            trees.deps.insert(name.clone(), dep_tree(&trees, name, dep));
        }
        trees
    }

    /// The file an anchor names and the version of the tree it is in.
    fn file(&self, anchor: &Anchor) -> (PathBuf, String) {
        if anchor.source == "sdk" {
            let path = self.sdk.join(&anchor.path);
            if !path.exists()
                && self.sparse
                && let Some(dir) = Path::new(&anchor.path).parent()
            {
                run(git(&self.sdk).args(["sparse-checkout", "add"]).arg(dir));
            }
            return (path, self.sdk_tag.clone());
        }
        if let Some(name) = anchor.source.strip_prefix("pub:") {
            let version = self
                .pubs
                .get(name)
                .unwrap_or_else(|| fail(&format!("no version for pub package {name}")));
            return (pub_tree(name, version).join(&anchor.path), version.clone());
        }
        if let Some(name) = anchor.source.strip_prefix("dep:") {
            let (dir, version) = self
                .deps
                .get(name)
                .unwrap_or_else(|| fail(&format!("facts name no dep {name}")));
            return (dir.join(&anchor.path), version.clone());
        }
        fail(&format!("unknown anchor source {}", anchor.source))
    }
}

fn sdk_tree(tag: &str, facts: &Facts) -> (PathBuf, bool) {
    if let Some(src) = std::env::var_os("DARTQ_SDK_SRC") {
        let src = PathBuf::from(src);
        for dir in [src.join(format!("dart-sdk-{tag}")), src.join(tag)] {
            // A reused checkout may itself be sparse: it serves only when it
            // holds every file the facts name (it is never modified).
            let complete = facts
                .facts
                .iter()
                .flat_map(|fact| &fact.anchors)
                .filter(|anchor| anchor.source == "sdk")
                .all(|anchor| {
                    std::iter::once(&anchor.path)
                        .chain(anchor.alt.iter().filter_map(|alt| alt.path.as_ref()))
                        .any(|path| dir.join(path).is_file())
                });
            if dir.join("pkg").is_dir() && complete {
                return (dir, false);
            }
        }
    }
    let dir = cache_root().join("sdk").join(tag);
    if dir.join("DEPS").is_file() {
        return (dir, true);
    }
    let dirs: BTreeSet<String> = facts
        .facts
        .iter()
        .flat_map(|fact| &fact.anchors)
        .filter(|anchor| anchor.source == "sdk")
        .filter_map(|anchor| {
            Some(
                Path::new(&anchor.path)
                    .parent()?
                    .to_string_lossy()
                    .into_owned(),
            )
        })
        .collect();
    let tmp = dir.with_extension("tmp");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(dir.parent().expect("parent")).expect("cache dir");
    eprintln!("ide-upstream: cloning {SDK_REPO} {tag} (sparse)");
    run(Command::new("git")
        .args([
            "-c",
            "advice.detachedHead=false",
            "clone",
            "--quiet",
            "--depth",
            "1",
            "--filter=blob:none",
            "--sparse",
            "--branch",
            tag,
            SDK_REPO,
        ])
        .arg(&tmp));
    run(git(&tmp).args(["sparse-checkout", "set"]).args(&dirs));
    std::fs::rename(&tmp, &dir)
        .unwrap_or_else(|error| fail(&format!("landing the clone: {error}")));
    (dir, true)
}

fn pub_tree(name: &str, version: &str) -> PathBuf {
    let pub_cache = std::env::var_os("PUB_CACHE").map_or_else(
        || PathBuf::from(std::env::var_os("HOME").expect("HOME")).join(".pub-cache"),
        PathBuf::from,
    );
    let hosted = pub_cache
        .join("hosted")
        .join("pub.dev")
        .join(format!("{name}-{version}"));
    if hosted.join("pubspec.yaml").is_file() {
        return hosted;
    }
    let dir = cache_root().join("pub").join(format!("{name}-{version}"));
    if dir.join("pubspec.yaml").is_file() {
        return dir;
    }
    let tmp = dir.with_extension("tmp");
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).expect("pub dir");
    let archive = tmp.join("archive.tar.gz");
    run(Command::new("curl")
        .args(["-fsSL", "--retry", "5", "--retry-all-errors", "-o"])
        .arg(&archive)
        .arg(format!(
            "https://pub.dev/api/archives/{name}-{version}.tar.gz"
        )));
    run(Command::new("tar")
        .arg("xzf")
        .arg(&archive)
        .arg("-C")
        .arg(&tmp));
    let _ = std::fs::remove_file(&archive);
    std::fs::rename(&tmp, &dir).unwrap_or_else(|error| fail(&format!("landing {name}: {error}")));
    dir
}

fn dep_tree(trees: &Trees, name: &str, dep: &Dep) -> (PathBuf, String) {
    let deps = std::fs::read_to_string(trees.sdk.join("DEPS")).unwrap_or_default();
    let needle = format!("\"{}\": \"", dep.var);
    let rev = deps
        .split_once(&needle)
        .and_then(|(_, rest)| rest.split_once('"'))
        .map_or_else(
            || fail(&format!("DEPS of {} names no {}", trees.sdk_tag, dep.var)),
            |(rev, _)| rev.to_owned(),
        );
    let dir = cache_root()
        .join("dep")
        .join(format!("{name}-{}", &rev[..12.min(rev.len())]));
    if !dir.join(&dep.dir).is_dir() {
        let tmp = dir.with_extension("tmp");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("dep dir");
        run(git(&tmp).args(["init", "--quiet"]));
        run(git(&tmp).args(["remote", "add", "origin", &dep.repo]));
        run(git(&tmp).args(["sparse-checkout", "set", &dep.dir]));
        run(git(&tmp).args([
            "fetch",
            "--quiet",
            "--depth",
            "1",
            "--filter=blob:none",
            "origin",
            &rev,
        ]));
        run(git(&tmp).args([
            "-c",
            "advice.detachedHead=false",
            "checkout",
            "--quiet",
            "FETCH_HEAD",
        ]));
        std::fs::rename(&tmp, &dir)
            .unwrap_or_else(|error| fail(&format!("landing {name}: {error}")));
    }
    let root = dir.join(&dep.dir);
    let pubspec = std::fs::read_to_string(root.join("pubspec.yaml")).unwrap_or_default();
    let version = pubspec
        .lines()
        .find_map(|line| line.strip_prefix("version:"))
        .map_or("?", str::trim)
        .to_owned();
    (root, format!("{version}@{}", &rev[..8.min(rev.len())]))
}

fn listing(name: &str) -> pub_resolve::Listing {
    let body = run(Command::new("curl")
        .args(["-fsSL", "--retry", "5", "--retry-all-errors"])
        .arg(format!("https://pub.dev/api/packages/{name}")));
    let json = serde_json::from_str(&body)
        .unwrap_or_else(|error| fail(&format!("pub.dev {name}: {error}")));
    pub_resolve::Listing::from_json(&json)
}

/// The server's generated plugin package (`plugin2/generator.dart`) and
/// pub's answer on it.
fn resolve(trees: &Trees, dart: Option<&Path>) -> pub_resolve::Resolution {
    let read = |path: &str| {
        let anchor = Anchor {
            source: sdk(),
            path: path.to_owned(),
            symbol: None,
            needle: None,
            text: None,
            alt: Vec::new(),
        };
        std::fs::read_to_string(trees.file(&anchor).0).unwrap_or_default()
    };
    let generator = read("pkg/analysis_server/lib/src/plugin2/generator.dart");
    if generator.is_empty() {
        fail(&format!("{} has no plugin2/generator.dart", trees.sdk_tag));
    }
    let quoted = |text: &str, key: &str| {
        let (_, rest) = text.split_once(key)?;
        let rest = rest.trim_start_matches([' ', '=', ':']).trim_start();
        let rest = rest.strip_prefix('\'').unwrap_or(rest);
        Some(rest.split(['\'', '\n', ' ', ';']).next()?.to_owned())
    };
    // 3.10 on: a constraint (a pre-release lower bound, `^0.3.21-dev`,
    // admits the releases above it).
    let plugin = quoted(&generator, "analysis_server_plugin: ").map_or_else(
        || "any".to_owned(),
        |c| c.split('-').next().unwrap_or(&c).to_owned(),
    );
    // 3.9: exact analyzer pins, generated into analyzer_version.g.dart.
    let pins = read("pkg/analysis_server/lib/src/plugin2/analyzer_version.g.dart");
    let (analyzer, analyzer_plugin) = if generator.contains("$analyzerVersion") {
        (
            quoted(&pins, "analyzerVersion"),
            quoted(&pins, "analyzerPluginVersion"),
        )
    } else {
        (None, None)
    };
    let generated = pub_resolve::Generated {
        plugin: &plugin,
        analyzer: analyzer.as_deref(),
        analyzer_plugin: analyzer_plugin.as_deref(),
    };
    let sdk = Version::parse(&trees.sdk_tag)
        .unwrap_or_else(|| fail(&format!("not a version: {}", trees.sdk_tag)));
    if let Some(dart) = dart {
        return pub_get(dart, &generated);
    }
    pub_resolve::resolve(
        &generated,
        &sdk,
        &listing("analysis_server_plugin"),
        &listing("analyzer"),
        &listing("analyzer_plugin"),
        &listing("_fe_analyzer_shared"),
    )
    .unwrap_or_else(|| {
        fail(&format!(
            "no analysis_server_plugin {plugin} resolves on {}",
            trees.sdk_tag
        ))
    })
}

/// pub's own answer: the generated package (with a plugin depending on
/// `analysis_server_plugin`, as every plugin does) resolved by `dart pub
/// get` of the SDK under check.
fn pub_get(dart: &Path, generated: &pub_resolve::Generated<'_>) -> pub_resolve::Resolution {
    let dir = std::env::temp_dir().join(format!("ide-upstream-pub-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("tmp");
    let mut pubspec = format!(
        "name: plugin_entrypoint\nversion: 0.0.1\nenvironment:\n  sdk: ^3.6.0\ndependencies:\n  analysis_server_plugin: {}\n",
        generated.plugin
    );
    for (name, pin) in [
        ("analyzer", generated.analyzer),
        ("analyzer_plugin", generated.analyzer_plugin),
    ] {
        if let Some(pin) = pin {
            let _ = writeln!(pubspec, "  {name}: '{pin}'");
        }
    }
    std::fs::write(dir.join("pubspec.yaml"), pubspec).expect("tmp");
    run(Command::new(dart).args(["pub", "get"]).current_dir(&dir));
    let lock = std::fs::read_to_string(dir.join("pubspec.lock")).unwrap_or_default();
    let _ = std::fs::remove_dir_all(&dir);
    let locked = |name: &str| {
        let (_, rest) = lock.split_once(&format!("\n  {name}:\n"))?;
        let (_, rest) = rest.split_once("    version: \"")?;
        Version::parse(rest.split('"').next()?)
    };
    let get = |name: &str| locked(name).unwrap_or_else(|| fail(&format!("pub resolved no {name}")));
    pub_resolve::Resolution {
        plugin: get("analysis_server_plugin"),
        analyzer: get("analyzer"),
        analyzer_plugin: get("analyzer_plugin"),
    }
}

/// An anchor's value in a tree, and the raw source behind it: the anchor
/// itself, else the first of its `alt` places that is present.
fn evaluate(trees: &Trees, anchor: &Anchor) -> (String, String, String) {
    let first = evaluate_at(trees, anchor);
    if first.0 != "absent" {
        return first;
    }
    for alt in &anchor.alt {
        let moved = Anchor {
            source: anchor.source.clone(),
            path: alt.path.clone().unwrap_or_else(|| anchor.path.clone()),
            symbol: alt.symbol.clone().or_else(|| anchor.symbol.clone()),
            needle: anchor.needle.clone(),
            text: anchor.text.clone(),
            alt: Vec::new(),
        };
        let found = evaluate_at(trees, &moved);
        if found.0 != "absent" {
            return found;
        }
    }
    first
}

fn evaluate_at(trees: &Trees, anchor: &Anchor) -> (String, String, String) {
    let (path, version) = trees.file(anchor);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return ("absent".to_owned(), String::new(), version);
    };
    if let Some(raw) = &anchor.text {
        let value = if text.contains(raw.as_str()) {
            "present"
        } else {
            "absent"
        };
        return (value.to_owned(), String::new(), version);
    }
    let scanned = extract::Scanned::new(&text);
    let found = match &anchor.symbol {
        Some(symbol) => scanned.symbol(symbol),
        None => Some((text.clone(), scanned.all())),
    };
    let Some((raw, normal)) = found else {
        return ("absent".to_owned(), String::new(), version);
    };
    if let Some(needle) = &anchor.needle {
        let needle = extract::Scanned::new(needle).all();
        let value = if format!(" {normal} ").contains(&format!(" {needle} ")) {
            "present"
        } else {
            "absent"
        };
        return (value.to_owned(), raw, version);
    }
    (
        blake3::hash(normal.as_bytes()).to_hex()[..16].to_owned(),
        raw,
        version,
    )
}

fn applies(fact: &Fact, tag: &str) -> bool {
    let sdk = Version::parse(tag).unwrap_or_else(|| fail(&format!("not a version: {tag}")));
    let bound = |text: &Option<String>| {
        text.as_deref()
            .map(|t| Version::parse(t).unwrap_or_else(|| fail(t)))
    };
    bound(&fact.since).is_none_or(|since| sdk >= since)
        && bound(&fact.until).is_none_or(|until| sdk < until)
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Status {
    Ok,
    Changed,
    Unreviewed,
}

struct Options {
    command: String,
    sdk: String,
    pins: BTreeMap<String, String>,
    json: bool,
    diff: bool,
    verdict: String,
    dart: Option<PathBuf>,
    rest: Vec<String>,
}

fn options() -> Options {
    let mut args = std::env::args().skip(1);
    let command = args
        .next()
        .unwrap_or_else(|| fail("usage: ide-upstream check|record|resolve|show --sdk <tag> ..."));
    let mut options = Options {
        command,
        sdk: String::new(),
        pins: BTreeMap::new(),
        json: false,
        diff: true,
        verdict: "pending".to_owned(),
        dart: None,
        rest: Vec::new(),
    };
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .unwrap_or_else(|| fail(&format!("{arg} wants a value")))
        };
        match arg.as_str() {
            "--sdk" => options.sdk = value(),
            "--pub" => {
                let pin = value();
                let (name, version) = pin
                    .split_once('=')
                    .unwrap_or_else(|| fail("--pub <name>=<version>"));
                options.pins.insert(name.to_owned(), version.to_owned());
            }
            "--verdict" => options.verdict = value(),
            "--dart" => options.dart = Some(PathBuf::from(value())),
            "--json" => options.json = true,
            "--no-diff" => options.diff = false,
            _ => options.rest.push(arg),
        }
    }
    if options.sdk.is_empty() {
        fail("--sdk <tag> is required");
    }
    if !["pending", "verified", "same"].contains(&options.verdict.as_str()) {
        fail("--verdict is pending, verified or same (changed takes a note: edit seen.tsv)");
    }
    options
}

fn main() -> ExitCode {
    let options = options();
    let facts: Facts =
        serde_yaml::from_str(&std::fs::read_to_string(FACTS).unwrap_or_else(|error| {
            fail(&format!("{FACTS}: {error} (run from the workspace root)"))
        }))
        .unwrap_or_else(|error| fail(&format!("{FACTS}: {error}")));
    for fact in &facts.facts {
        if let Some(route) = fact
            .routes
            .iter()
            .find(|route| !ROUTES.contains(&route.as_str()))
        {
            fail(&format!("{}: unknown route {route}", fact.id));
        }
    }
    let trees = Trees::open(&options.sdk, &facts, &options.pins, options.dart.as_deref());
    match options.command.as_str() {
        "resolve" => {
            for (name, version) in &trees.pubs {
                println!("{name} {version}");
            }
            for (name, (_, version)) in &trees.deps {
                println!("{name} {version}");
            }
            ExitCode::SUCCESS
        }
        "show" => {
            for fact in facts
                .facts
                .iter()
                .filter(|fact| options.rest.contains(&fact.id))
            {
                println!(
                    "# {} [{}]\n# {}",
                    fact.id,
                    fact.routes.join(", "),
                    fact.summary
                );
                for place in &fact.dartq {
                    println!("# dartq: {place}");
                }
                for anchor in &fact.anchors {
                    let (value, raw, version) = evaluate(&trees, anchor);
                    println!(
                        "== {} {} [{version}] {value}\n{raw}\n",
                        fact.id,
                        anchor.key()
                    );
                }
            }
            ExitCode::SUCCESS
        }
        "record" => {
            let mut seen = load_seen();
            for fact in facts
                .facts
                .iter()
                .filter(|fact| applies(fact, &options.sdk))
            {
                for anchor in &fact.anchors {
                    let (value, _, version) = evaluate(&trees, anchor);
                    if value == "present" {
                        continue;
                    }
                    let key = anchor.key();
                    match seen
                        .iter_mut()
                        .find(|row| row.fact == fact.id && row.anchor == key && row.value == value)
                    {
                        Some(row) => {
                            row.versions.insert(version);
                        }
                        None => seen.push(Seen {
                            fact: fact.id.clone(),
                            anchor: key,
                            value,
                            verdict: options.verdict.clone(),
                            versions: BTreeSet::from([version]),
                            note: String::new(),
                        }),
                    }
                }
            }
            save_seen(&mut seen);
            ExitCode::SUCCESS
        }
        "check" => check(&options, &facts, &trees),
        other => fail(&format!("unknown command {other}")),
    }
}

fn check(options: &Options, facts: &Facts, trees: &Trees) -> ExitCode {
    let seen = load_seen();
    let mut header = format!("sdk {}", trees.sdk_tag);
    for (name, version) in &trees.pubs {
        let _ = write!(header, ", {name} {version}");
    }
    for (name, (_, version)) in &trees.deps {
        let _ = write!(header, ", {name} {version}");
    }
    if !options.json {
        println!("ide-upstream check: {header}");
    }
    let mut by_route: BTreeMap<&str, (Vec<&str>, Vec<&str>)> = BTreeMap::new();
    let mut worst = Status::Ok;
    for fact in &facts.facts {
        if !applies(fact, &trees.sdk_tag) {
            if options.json {
                println!("{}", serde_json::json!({"fact": fact.id, "status": "n/a"}));
            }
            continue;
        }
        let mut fact_status = Status::Ok;
        for anchor in &fact.anchors {
            let key = anchor.key();
            let (value, raw, version) = evaluate(trees, anchor);
            let row = seen
                .iter()
                .find(|row| row.fact == fact.id && row.anchor == key && row.value == value);
            let status = match (value.as_str(), row.map(|row| row.verdict.as_str())) {
                ("present", _) | (_, Some("verified" | "same")) => Status::Ok,
                (_, Some("changed")) => Status::Changed,
                _ => Status::Unreviewed,
            };
            fact_status = fact_status.max(status);
            let note = row.map_or("", |row| row.note.as_str());
            if options.json {
                println!(
                    "{}",
                    serde_json::json!({"fact": fact.id, "anchor": key, "version": version,
                        "value": value, "status": format!("{status:?}").to_lowercase(), "note": note})
                );
                continue;
            }
            let label = match status {
                Status::Ok => "ok",
                Status::Changed => "changed",
                Status::Unreviewed if value == "absent" => "MISSING",
                Status::Unreviewed => "UNREVIEWED",
            };
            println!("{label:<10} {:<40} {key} [{version}] {value}", fact.id);
            if !note.is_empty() && status != Status::Ok {
                println!("           note: {note}");
            }
            if status == Status::Unreviewed && options.diff {
                print_diff(trees, fact, anchor, &key, &raw, &seen);
            }
        }
        worst = worst.max(fact_status);
        for route in &fact.routes {
            let entry = by_route.entry(route.as_str()).or_default();
            match fact_status {
                Status::Ok => {}
                Status::Changed => entry.0.push(&fact.id),
                Status::Unreviewed => entry.1.push(&fact.id),
            }
        }
    }
    if !options.json {
        println!("\nroutes on {}:", trees.sdk_tag);
        for route in ROUTES {
            let (changed, unreviewed) = by_route.remove(route).unwrap_or_default();
            let verdict = match (changed.is_empty(), unreviewed.is_empty()) {
                (true, true) => "facts hold".to_owned(),
                _ => format!(
                    "blocked — changed: [{}] unreviewed: [{}]",
                    changed.join(", "),
                    unreviewed.join(", ")
                ),
            };
            println!("  {route:<15} {verdict}");
        }
        println!("{} facts checked", facts.facts.len());
    }
    if worst == Status::Unreviewed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The diff from the anchor's verified source to this one.
fn print_diff(trees: &Trees, fact: &Fact, anchor: &Anchor, key: &str, raw: &str, seen: &[Seen]) {
    let Some(reference) = seen
        .iter()
        .filter(|row| row.fact == fact.id && row.anchor == key && row.verdict == "verified")
        .find_map(|row| row.versions.iter().next())
    else {
        println!("           (no verified value to diff against)");
        return;
    };
    let mut pins = trees.pubs.clone();
    if let Some(name) = anchor.source.strip_prefix("pub:") {
        pins.insert(name.to_owned(), reference.clone());
    }
    let old = if anchor.source == "sdk" {
        let facts = Facts {
            deps: BTreeMap::new(),
            facts: Vec::new(),
        };
        let other = Trees::open(reference, &facts, &pins, None);
        evaluate(&other, anchor).1
    } else if anchor.source.starts_with("pub:") {
        let other = Trees {
            pubs: pins,
            ..trees.shallow()
        };
        evaluate(&other, anchor).1
    } else {
        println!("           (diff against {reference}: fetch that revision by hand)");
        return;
    };
    let dir = std::env::temp_dir().join(format!("ide-upstream-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("tmp");
    let (a, b) = (dir.join(reference), dir.join(&trees.sdk_tag));
    std::fs::write(&a, old).expect("tmp");
    std::fs::write(&b, raw).expect("tmp");
    let output = Command::new("diff").arg("-u").arg(&a).arg(&b).output();
    if let Ok(output) = output {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            println!("           {line}");
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

impl Trees {
    fn shallow(&self) -> Self {
        Self {
            sdk_tag: self.sdk_tag.clone(),
            sdk: self.sdk.clone(),
            sparse: self.sparse,
            pubs: self.pubs.clone(),
            deps: BTreeMap::new(),
        }
    }
}
