//! `dartq test` — `dart test`, faster.
//!
//! The command takes `dart test`'s own arguments and prints what `dart test`
//! prints: the same reporters (`compact`, `expanded`, `failures-only`,
//! `github`, `json`, `silent`), the same `--file-reporter`, the same exit
//! codes (0, 1, 64, 65, 79), the same suite selection (positional files and
//! directories, `dart_test.yaml` `paths:`/`filename:`, the `test/` default,
//! `?name=`/`?line=` selectors). Every other runner option (`-n`, `-N`, `-t`,
//! `-x`, `-p`, `-c`, `-P`, `--timeout`, sharding, …) reaches the runner
//! unchanged. Tests run under `package:test` itself; dartq decides where:
//!
//! - **Result cache.** A suite whose import closure, run-time inputs,
//!   resolution, toolchain, runner arguments and environment hash to the
//!   key of an earlier green run replays that run's reporter events instead
//!   of running (see `dartq_test::cache`). The store is per user, so every
//!   worktree of the same content shares it. Failures are never stored.
//! - **Grouped execution.** Every suite is compiled into one program and
//!   started as an isolate of that program's group (see
//!   `dartq_test::group`), in a few memory-leased processes. A suite whose
//!   outcome there is not provably green, or that observes how it was
//!   launched, runs under the stock runner, which then reports it.
//! - **Admission.** Every run leases its memory from one host-wide pool
//!   shared by all dartq processes of the user (see `dartq_test::host`).
//! - **Job gate.** Before anything runs, the invocation takes one job
//!   slot of the machine-wide gate every heavy dartq face shares (see
//!   `dartq_toolchain::ledger`): first come first served, at most
//!   `memory.max_concurrent` jobs at once (unlimited by default).
//!
//! Anything this command cannot reproduce exactly runs as plain
//! `dart test` with the same arguments and the terminal attached: `--help`,
//! `--version`, malformed arguments (whose error text and usage are the
//! runner's own), `--debug`, `--pause-after-load`, coverage, `--fail-fast`,
//! a randomized test order, `--configuration`, non-VM platforms, and a
//! `dart_test.yaml` that names a reporter. `--flutter` takes `flutter
//! test`'s arguments instead (see `flutter`), and so does a plain `dartq
//! test` in a package whose pubspec declares `flutter_test` among its dev
//! dependencies — those suites cannot run under `dart test` at all, so the
//! run routes itself and says so on stderr.
//!
//! dartq's own options: `--no-cache` (run everything, store nothing),
//! `--impacted[=REF]` (run only the suites the changes since REF can reach;
//! default `HEAD` — a delegated run gets those suites as its selection),
//! `--stats` (one line on stderr saying where suites ran), `--no-queue`
//! (run outside the machine-wide job gate).

#![allow(clippy::semicolon_if_nothing_returned)]
use std::borrow::Cow;
use std::ffi::OsString;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use clap::Args;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::exit;
use dartq_test::event::Json;
use dartq_test::report::{self, Kind, TestCore};
use dartq_test::{ExecConfig, Settled, SuiteBlock};

mod explain;
mod flutter;

/// `package:test`'s exit codes (`exit_codes.dart`).
const NO_TESTS: u8 = 79;

/// Longest a runner may go without writing a line before it is killed,
/// unless `DARTQ_TEST_IDLE_TIMEOUT` (seconds) says otherwise. A runner that
/// keeps reporting is never cut short: each test's own timeout is the
/// runner's to enforce.
const IDLE_TIMEOUT: Duration = Duration::from_mins(30);

#[derive(Args)]
#[command(disable_help_flag = true)]
pub(crate) struct TestArgs {
    /// `dart test` arguments, plus `--no-cache`, `--impacted[=REF]`,
    /// `--stats`, `--no-queue` and `--explain-cache[=json]`.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
    pub(crate) args: Vec<String>,
}

// ---------------------------------------------------------------------------
// Grammar
// ---------------------------------------------------------------------------

/// How an option of the runner's grammar takes values.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// A flag; `true` when `--no-<name>` negates it.
    Flag(bool),
    Single,
    Multi,
}

/// What dartq does with an option.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Passed to every runner unchanged.
    Pass,
    /// Only plain `dart test` reproduces it.
    Delegate,
    Reporter,
    FileReporter,
    Concurrency,
    Color,
    Name,
    PlainName,
    Include,
    Exclude,
    Platform,
    ChainStackTraces,
    /// Delegated when set (`--fail-fast`), passed when negated.
    DelegateWhenOn,
    ImpactedExtra,
    NoCacheExtra,
    NoQueueExtra,
    StatsExtra,
    FlutterExtra,
    /// Passed, and the run is never stored nor replayed (it writes files
    /// or reads inputs the key does not cover).
    PassUncached,
    /// `flutter test --[no-]pub`: dartq resolves once, children never do.
    Pub,
    /// `flutter test --machine`: the JSON reporter plus the tool's own
    /// device events.
    Machine,
    /// `flutter test --platform`: `tester` runs here, anything else stock.
    FlutterPlatform,
    /// `flutter test -j`: `int.tryParse`, an unparseable value is ignored.
    FlutterConcurrency,
}

/// `package:test`'s argument grammar (`runner/configuration/args.dart`),
/// plus dartq's own options.
const OPTIONS: &[(&str, Option<char>, Shape, Role)] = &[
    ("help", Some('h'), Shape::Flag(false), Role::Delegate),
    ("version", None, Shape::Flag(false), Role::Delegate),
    ("name", Some('n'), Shape::Multi, Role::Name),
    ("plain-name", Some('N'), Shape::Multi, Role::PlainName),
    ("tags", Some('t'), Shape::Multi, Role::Include),
    ("tag", None, Shape::Multi, Role::Include),
    ("exclude-tags", Some('x'), Shape::Multi, Role::Exclude),
    ("exclude-tag", None, Shape::Multi, Role::Exclude),
    ("run-skipped", None, Shape::Flag(true), Role::Pass),
    ("platform", Some('p'), Shape::Multi, Role::Platform),
    ("compiler", Some('c'), Shape::Multi, Role::Pass),
    ("preset", Some('P'), Shape::Multi, Role::Pass),
    ("concurrency", Some('j'), Shape::Single, Role::Concurrency),
    ("total-shards", None, Shape::Single, Role::Pass),
    ("shard-index", None, Shape::Single, Role::Pass),
    ("pub-serve", None, Shape::Single, Role::Delegate),
    ("timeout", None, Shape::Single, Role::Pass),
    ("suite-load-timeout", None, Shape::Single, Role::Pass),
    ("ignore-timeouts", None, Shape::Flag(false), Role::Pass),
    ("pause-after-load", None, Shape::Flag(false), Role::Delegate),
    ("debug", None, Shape::Flag(false), Role::Delegate),
    ("coverage", None, Shape::Single, Role::Delegate),
    ("coverage-path", None, Shape::Single, Role::Delegate),
    ("branch-coverage", None, Shape::Flag(false), Role::Delegate),
    ("coverage-package", None, Shape::Multi, Role::Delegate),
    (
        "chain-stack-traces",
        None,
        Shape::Flag(true),
        Role::ChainStackTraces,
    ),
    ("no-retry", None, Shape::Flag(false), Role::Pass),
    (
        "use-data-isolate-strategy",
        None,
        Shape::Flag(false),
        Role::Pass,
    ),
    (
        "test-randomize-ordering-seed",
        None,
        Shape::Single,
        Role::Delegate,
    ),
    ("fail-fast", None, Shape::Flag(true), Role::DelegateWhenOn),
    ("reporter", Some('r'), Shape::Single, Role::Reporter),
    ("file-reporter", None, Shape::Single, Role::FileReporter),
    ("verbose-trace", None, Shape::Flag(false), Role::Pass),
    ("js-trace", None, Shape::Flag(false), Role::Pass),
    ("color", None, Shape::Flag(true), Role::Color),
    ("configuration", None, Shape::Single, Role::Delegate),
    ("dart2js-args", None, Shape::Multi, Role::Pass),
    ("precompiled", None, Shape::Single, Role::Delegate),
    // dartq's own.
    ("impacted", None, Shape::Flag(false), Role::ImpactedExtra),
    ("no-cache", None, Shape::Flag(false), Role::NoCacheExtra),
    ("no-queue", None, Shape::Flag(false), Role::NoQueueExtra),
    ("stats", None, Shape::Flag(false), Role::StatsExtra),
    ("flutter", None, Shape::Flag(false), Role::FlutterExtra),
];

/// `flutter test`'s argument grammar (`commands/test.dart` plus the
/// command-runner globals it accepts), plus dartq's own options. Options
/// whose effect only the tool reproduces (debugging, coverage, devices,
/// web, integration tests, verbose logging) delegate.
const FLUTTER_OPTIONS: &[(&str, Option<char>, Shape, Role)] = &[
    ("help", Some('h'), Shape::Flag(false), Role::Delegate),
    ("verbose", Some('v'), Shape::Flag(false), Role::Delegate),
    ("version", None, Shape::Flag(false), Role::Delegate),
    ("name", None, Shape::Multi, Role::Name),
    ("plain-name", None, Shape::Multi, Role::PlainName),
    ("tags", Some('t'), Shape::Single, Role::Include),
    ("exclude-tags", Some('x'), Shape::Single, Role::Exclude),
    ("start-paused", None, Shape::Flag(false), Role::Delegate),
    ("fail-fast", None, Shape::Flag(true), Role::DelegateWhenOn),
    ("run-skipped", None, Shape::Flag(true), Role::Pass),
    (
        "disable-service-auth-codes",
        None,
        Shape::Flag(false),
        Role::Delegate,
    ),
    (
        "disable-service-origin-check",
        None,
        Shape::Flag(false),
        Role::Delegate,
    ),
    ("coverage", None, Shape::Flag(false), Role::Delegate),
    ("merge-coverage", None, Shape::Flag(false), Role::Delegate),
    ("branch-coverage", None, Shape::Flag(false), Role::Delegate),
    ("ipv6", None, Shape::Flag(false), Role::Delegate),
    ("coverage-path", None, Shape::Single, Role::Delegate),
    ("coverage-package", None, Shape::Multi, Role::Delegate),
    (
        "update-goldens",
        None,
        Shape::Flag(false),
        Role::PassUncached,
    ),
    (
        "concurrency",
        Some('j'),
        Shape::Single,
        Role::FlutterConcurrency,
    ),
    ("test-assets", None, Shape::Flag(true), Role::Pass),
    ("platform", None, Shape::Single, Role::FlutterPlatform),
    (
        "test-randomize-ordering-seed",
        None,
        Shape::Single,
        Role::Delegate,
    ),
    ("total-shards", None, Shape::Single, Role::Pass),
    ("shard-index", None, Shape::Single, Role::Pass),
    ("enable-vmservice", None, Shape::Flag(true), Role::Delegate),
    ("reporter", Some('r'), Shape::Single, Role::Reporter),
    ("file-reporter", None, Shape::Single, Role::FileReporter),
    ("timeout", None, Shape::Single, Role::Pass),
    ("ignore-timeouts", None, Shape::Flag(false), Role::Pass),
    ("wasm", None, Shape::Flag(false), Role::Delegate),
    (
        "cross-origin-isolation",
        None,
        Shape::Flag(true),
        Role::Delegate,
    ),
    ("uninstall", None, Shape::Flag(true), Role::Delegate),
    (
        "experimental-faster-testing",
        None,
        Shape::Flag(false),
        Role::Delegate,
    ),
    ("machine", None, Shape::Flag(false), Role::Machine),
    ("pub", None, Shape::Flag(true), Role::Pub),
    (
        "frontend-server-starter-path",
        None,
        Shape::Single,
        Role::Delegate,
    ),
    ("track-widget-creation", None, Shape::Flag(true), Role::Pass),
    ("enable-experiment", None, Shape::Multi, Role::Pass),
    ("dart-define", Some('D'), Shape::Multi, Role::Pass),
    (
        "dart-define-from-file",
        None,
        Shape::Multi,
        Role::PassUncached,
    ),
    ("device-user", None, Shape::Single, Role::Delegate),
    ("flavor", None, Shape::Single, Role::Pass),
    ("enable-impeller", None, Shape::Flag(true), Role::Pass),
    ("enable-flutter-gpu", None, Shape::Flag(true), Role::Pass),
    ("enable-hcpp", None, Shape::Flag(true), Role::Pass),
    ("dds-port", None, Shape::Single, Role::Delegate),
    ("dds", None, Shape::Flag(true), Role::Delegate),
    ("disable-dds", None, Shape::Flag(true), Role::Delegate),
    ("fatal-warnings", None, Shape::Flag(true), Role::Delegate),
    // Command-runner globals.
    ("color", None, Shape::Flag(true), Role::Color),
    ("suppress-analytics", None, Shape::Flag(false), Role::Pass),
    ("version-check", None, Shape::Flag(true), Role::Pass),
    ("device-id", Some('d'), Shape::Single, Role::Delegate),
    ("packages", None, Shape::Single, Role::Delegate),
    // dartq's own.
    ("impacted", None, Shape::Flag(false), Role::ImpactedExtra),
    ("no-cache", None, Shape::Flag(false), Role::NoCacheExtra),
    ("no-queue", None, Shape::Flag(false), Role::NoQueueExtra),
    ("stats", None, Shape::Flag(false), Role::StatsExtra),
    ("flutter", None, Shape::Flag(false), Role::FlutterExtra),
];

/// Whether `args` asks for `flutter test` (`--flutter` before any `--`).
fn wants_flutter(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--flutter")
}

/// Whether `root`'s pubspec declares `flutter_test` among its
/// `dev_dependencies`: the tight signal that the package's suites are
/// `flutter_test` suites, which `dart test` cannot even load
/// (`flutter_test` depends on `test_api`, never on `test`). A bare
/// `dependencies.flutter` is not the signal — a package can depend on
/// Flutter and still run pure `dart test` suites — and a missing,
/// unreadable or unparseable pubspec routes nothing.
fn flutter_test_package(root: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join("pubspec.yaml")) else {
        return false;
    };
    let Ok(pubspec) = serde_yaml::from_str::<serde_yaml::Value>(&text) else {
        return false;
    };
    pubspec
        .get("dev_dependencies")
        .is_some_and(|deps| deps.get("flutter_test").is_some())
}

/// Why a run takes the `flutter test` grammar, when it does.
#[derive(Debug, PartialEq, Eq)]
enum FlutterRoute {
    /// `--flutter` on the line.
    Flag,
    /// The project's pubspec routed the run there — the one route that
    /// announces itself with [`FLUTTER_ROUTE_LINE`].
    Pubspec,
}

/// The grammar a command line runs, chosen before anything is parsed: the
/// line's own `--flutter`, or the pubspec of the project in `root` (the
/// runner's own directory — no option moves it, so the current directory
/// is the project). A `flutter_test` dev dependency routes the run to the
/// tool that can run its suites; `--flutter` spells the same route by
/// hand.
fn flutter_route(args: &[String], root: &Path) -> Option<FlutterRoute> {
    if wants_flutter(args) {
        Some(FlutterRoute::Flag)
    } else if flutter_test_package(root) {
        Some(FlutterRoute::Pubspec)
    } else {
        None
    }
}

/// The one line a pubspec-routed run prints on stderr: the run took the
/// `flutter test` grammar by itself, and the explicit spelling is right
/// there to be learned.
const FLUTTER_ROUTE_LINE: &str =
    "dartq test: flutter_test is a dev dependency — running as `dartq test --flutter`";

/// A parsed command line.
#[derive(Debug, Default, PartialEq)]
struct Invocation {
    /// Something only plain `dart test` reproduces was asked for.
    delegate: bool,
    /// The run is the flutter one: `--flutter` asked for it, or the
    /// project's pubspec routed it there.
    flutter: bool,
    /// Positional selections, as typed.
    paths: Vec<String>,
    /// Where `paths` sit on the command line: each positional's index, and
    /// a `--` ending the options with everything after it. Ascending.
    path_tokens: Vec<usize>,
    /// Options every runner gets, in `--name=value` form, in order.
    pass: Vec<String>,
    reporter: Option<Kind>,
    /// `--file-reporter <reporter>:<path>`.
    file_reporter: Option<(Kind, PathBuf)>,
    concurrency: Option<usize>,
    color: Option<bool>,
    names: Vec<String>,
    plain_names: Vec<String>,
    include_tags: Vec<String>,
    exclude_tags: Vec<String>,
    chain_stack_traces: bool,
    /// `--impacted[=REF]`.
    impacted: Option<String>,
    no_cache: bool,
    /// `--no-queue`: run outside the machine-wide job gate.
    no_queue: bool,
    stats: bool,
    /// `--stats=verbose`: the per-suite verdict lines and trigger summary
    /// after the usual `--stats` line.
    stats_verbose: bool,
    /// `flutter test --machine`.
    machine: bool,
    /// `flutter test --no-pub`.
    no_pub: bool,
}

/// Parse `args` the way `package:args` parses the runner's grammar
/// (options anywhere, `--` ends them, `--name=value` or `--name value`,
/// `-x value`/`-xvalue`, `--no-` negation). `flutter` names whose grammar
/// the line is parsed with — and whose run it is ([`flutter_route`]
/// decided). `Err` when the line is not one the runner would accept: the
/// caller hands it to `dart test` (or `flutter test`), which reports the
/// error in its own words.
fn parse(args: &[String], flutter: bool) -> Result<Invocation, ()> {
    let table = if flutter { FLUTTER_OPTIONS } else { OPTIONS };
    let mut inv = Invocation {
        flutter,
        ..Invocation::default()
    };
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        if arg == "--" {
            inv.path_tokens.extend(index - 1..args.len());
            inv.paths.extend(args[index..].iter().cloned());
            break;
        }
        let (spec, value) = if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (long, None),
            };
            if name == "impacted" {
                inv.impacted = Some(inline.unwrap_or_else(|| "HEAD".to_owned()));
                continue;
            }
            // `--stats[=verbose]` is dartq's own; `run` rejects any other
            // value before parsing, so only these two shapes arrive here.
            if name == "stats" {
                match inline.as_deref() {
                    None => inv.stats = true,
                    Some("verbose") => {
                        inv.stats = true;
                        inv.stats_verbose = true;
                    }
                    Some(_) => return Err(()),
                }
                continue;
            }
            if let Some(option) = table.iter().find(|option| option.0 == name) {
                (option, inline)
            } else {
                let negated = name.strip_prefix("no-").and_then(|base| {
                    table
                        .iter()
                        .find(|option| option.0 == base && option.2 == Shape::Flag(true))
                });
                let Some(option) = negated else {
                    return Err(());
                };
                if inline.is_some() {
                    return Err(());
                }
                apply(&mut inv, option, None, false)?;
                continue;
            }
        } else if let Some(short) = arg.strip_prefix('-').filter(|rest| !rest.is_empty()) {
            let mut chars = short.chars();
            let first = chars.next().expect("non-empty");
            let option = table
                .iter()
                .find(|option| option.1 == Some(first))
                .ok_or(())?;
            let rest: String = chars.collect();
            match option.2 {
                Shape::Flag(_) => {
                    // `-hv`-style flag clusters: every letter a flag.
                    apply(&mut inv, option, None, true)?;
                    for c in rest.chars() {
                        let flag = table.iter().find(|option| option.1 == Some(c)).ok_or(())?;
                        if !matches!(flag.2, Shape::Flag(_)) {
                            return Err(());
                        }
                        apply(&mut inv, flag, None, true)?;
                    }
                    continue;
                }
                _ => (option, (!rest.is_empty()).then_some(rest)),
            }
        } else {
            inv.path_tokens.push(index - 1);
            inv.paths.push(arg.clone());
            continue;
        };
        match spec.2 {
            Shape::Flag(_) => {
                if value.is_some() {
                    return Err(());
                }
                apply(&mut inv, spec, None, true)?;
            }
            Shape::Single | Shape::Multi => {
                let value = if let Some(value) = value {
                    value
                } else {
                    let next = args.get(index).ok_or(())?.clone();
                    index += 1;
                    next
                };
                apply(&mut inv, spec, Some(value), true)?;
            }
        }
    }
    Ok(inv)
}

/// Record one parsed option.
fn apply(
    inv: &mut Invocation,
    option: &(&str, Option<char>, Shape, Role),
    value: Option<String>,
    on: bool,
) -> Result<(), ()> {
    let (name, _, shape, role) = *option;
    let token = match (&value, shape) {
        (Some(value), _) => format!("--{name}={value}"),
        (None, _) if on => format!("--{name}"),
        (None, _) => format!("--no-{name}"),
    };
    match role {
        Role::Pass => inv.pass.push(token),
        Role::Delegate => inv.delegate = true,
        Role::DelegateWhenOn => {
            if on {
                inv.delegate = true;
            } else {
                inv.pass.push(token);
            }
        }
        Role::Reporter => inv.reporter = Some(Kind::parse(value.as_deref().ok_or(())?).ok_or(())?),
        Role::FileReporter => {
            let value = value.ok_or(())?;
            let (kind, path) = value.split_once(':').ok_or(())?;
            inv.file_reporter = Some((Kind::parse(kind).ok_or(())?, PathBuf::from(path)));
        }
        Role::Concurrency => {
            // `int.parse`: an optional sign and decimal digits. Anything
            // below one is the runner's own error to report.
            let value: i64 = value.ok_or(())?.parse().map_err(|_| ())?;
            match usize::try_from(value) {
                Ok(value) if value >= 1 => inv.concurrency = Some(value),
                _ => inv.delegate = true,
            }
        }
        Role::Color => inv.color = Some(on),
        Role::Name => {
            let value = value.ok_or(())?;
            inv.names.push(value);
            inv.pass.push(token);
        }
        Role::PlainName => {
            let value = value.ok_or(())?;
            inv.plain_names.push(value);
            inv.pass.push(token);
        }
        Role::Include => {
            inv.include_tags.push(value.ok_or(())?);
            inv.pass.push(token);
        }
        Role::Exclude => {
            inv.exclude_tags.push(value.ok_or(())?);
            inv.pass.push(token);
        }
        Role::Platform => {
            let value = value.ok_or(())?;
            if value.split(',').any(|platform| platform.trim() != "vm") {
                inv.delegate = true;
            }
            inv.pass.push(token);
        }
        Role::ChainStackTraces => {
            inv.chain_stack_traces = on;
            inv.pass.push(token);
        }
        Role::ImpactedExtra => inv.impacted = Some("HEAD".to_owned()),
        Role::NoCacheExtra => inv.no_cache = true,
        Role::NoQueueExtra => inv.no_queue = true,
        Role::StatsExtra => inv.stats = true,
        Role::FlutterExtra => inv.flutter = true,
        Role::PassUncached => {
            inv.no_cache = true;
            inv.pass.push(token);
        }
        Role::Pub => inv.no_pub = !on,
        Role::Machine => inv.machine = true,
        Role::FlutterPlatform => {
            if value.as_deref() != Some("tester") {
                inv.delegate = true;
            }
        }
        Role::FlutterConcurrency => match value.ok_or(())?.parse::<i64>() {
            Ok(jobs) if jobs >= 1 => inv.concurrency = usize::try_from(jobs).ok(),
            // The tool's own error.
            Ok(_) => inv.delegate = true,
            // `int.tryParse` failing leaves the default.
            Err(_) => {}
        },
    }
    Ok(())
}

/// The value of a `--stats=<value>` option dartq does not know (`verbose`
/// is the only value it takes), when the line carries one before `--`.
/// Options after `--` belong to the runner.
fn stats_value_error(args: &[String]) -> Option<&str> {
    args.iter()
        .take_while(|arg| *arg != "--")
        .filter_map(|arg| arg.strip_prefix("--stats="))
        .find(|value| *value != "verbose")
}

/// The command line without dartq's own options, for plain `dart test`.
fn runner_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut positional = false;
    for arg in args {
        if !positional {
            if arg == "--" {
                positional = true;
            } else if matches!(
                arg.as_str(),
                "--no-cache" | "--no-queue" | "--stats" | "--flutter" | "--impacted"
            ) || arg.starts_with("--impacted=")
                || arg.starts_with("--stats=")
            {
                continue;
            }
        }
        out.push(arg.clone());
    }
    out
}

/// `args` with its positional selections replaced by `suites`: what a
/// delegation runs once `--impacted` has bounded the run, so the stock
/// runner runs the suites the changes reach rather than every suite the
/// typed selection names.
fn with_selection(
    args: &[String],
    inv: &Invocation,
    suites: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let mut line: Vec<String> = args
        .iter()
        .enumerate()
        .filter(|(index, _)| inv.path_tokens.binary_search(index).is_err())
        .map(|(_, arg)| arg.clone())
        .collect();
    line.push("--".to_owned());
    line.extend(suites);
    line
}

// ---------------------------------------------------------------------------
// Delegation
// ---------------------------------------------------------------------------

/// The one line a delegation prints: where the run went, and why.
fn delegation_line(flutter: bool, reason: &str) -> String {
    format!(
        "dartq: delegating to {} — {reason}",
        if flutter { "flutter test" } else { "dart test" }
    )
}

/// `delegate`, after naming the reason on stderr: the line a delegation
/// the repository's state forced always prints, so a quiet hand-off is
/// never a mystery.
fn delegate_with(args: &[String], flutter: bool, reason: &str) -> u8 {
    eprintln!("{}", delegation_line(flutter, reason));
    delegate(args, flutter)
}

/// A delegation the invocation itself asked for (`--help`, coverage, a
/// platform only the runner hosts): the line prints only when `--stats`
/// asked where suites ran, or when a forwarding face entered the engine —
/// a `flutter test` line the engine hands back says why.
fn delegate_requested(args: &[String], flutter: bool, stats: bool, reason: &str) -> u8 {
    if stats || FACE.get().is_some() {
        eprintln!("{}", delegation_line(flutter, reason));
    }
    delegate(args, flutter)
}

/// Why the repository's state sends the run to the stock runner, when it
/// does: preconditions only a resolved environment gives back, named in
/// the gate's own order. `global_config` is `global_config_exists()`,
/// passed in so the mapping stays pure.
fn state_reason(root: &Path, global_config: bool) -> Option<Cow<'static, str>> {
    if !root.join("pubspec.yaml").is_file() {
        return Some("no pubspec.yaml here".into());
    }
    let config = dartq_test::cache::package_config_path(root);
    if !config.is_file() {
        return Some(format!("no resolved {} — run dart pub get", config.display()).into());
    }
    global_config.then(|| "global dart_test config present".into())
}

/// The `build_cache.flutter` pin for this run's toolchain lookups, read
/// once per process. The key names the flutter binary for every dartq
/// face — the shim, `dartq flutter`, and `dartq test --flutter` alike —
/// so it is honored regardless of `build_cache.enabled`: it selects a
/// toolchain, it is not a cache feature. A malformed config warns once,
/// in bcache's own fail-open posture, and the run continues on the
/// environment and `PATH` steps; it never blocks the run.
fn flutter_pin() -> Option<PathBuf> {
    static PIN: OnceLock<Option<PathBuf>> = OnceLock::new();
    PIN.get_or_init(|| {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        match dartq_commands::bcache::discover_store_config(&cwd) {
            Ok(config) => config.flutter_bin,
            Err(err) => {
                eprintln!("dartq-bcache: {err} (running tests with the PATH flutter)");
                None
            }
        }
    })
    .clone()
}

/// A forwarding face's `test` line entering the engine: the toolchain the
/// face itself resolved, so the run uses the SDK the face would have run,
/// and the face's own route for a `flutter test` line the engine hands
/// back. The faces are `dartq flutter test`, `dartq fvm flutter|dart
/// test` and the `flutter`/`dart` PATH shims.
pub(crate) struct Face {
    /// The flutter binary; `None` keeps the engine's own lookup.
    pub(crate) flutter: Option<PathBuf>,
    /// The dart binary; `None` keeps the engine's own lookup.
    pub(crate) dart: Option<PathBuf>,
    /// Runs a delegated `flutter test` line (argv after the program name)
    /// the way the face runs it, returning its exit code; `None` spawns
    /// [`Face::flutter`] directly.
    pub(crate) flutter_fallback: Option<fn(&[OsString]) -> i32>,
}

/// The face this process entered through, set once before the run.
static FACE: OnceLock<Face> = OnceLock::new();

/// `dartq test` for a forwarding face: `args` is the line as `dartq test`
/// takes it (`--flutter` first for a flutter face).
pub(crate) fn run_face(args: Vec<String>, face: Face) -> u8 {
    let _ = FACE.set(face);
    run_entry(&TestArgs { args })
}

/// The flutter binary this run spawns: the face's, else the
/// `build_cache.flutter` pin and the shared chain.
fn flutter_bin() -> Option<PathBuf> {
    match FACE.get().and_then(|face| face.flutter.clone()) {
        Some(flutter) => Some(flutter),
        None => dartq_test::host::find_flutter(flutter_pin().as_deref()),
    }
}

/// The dart binary this run spawns: the face's, else the shared chain.
fn dart_bin() -> Option<PathBuf> {
    match FACE.get().and_then(|face| face.dart.clone()) {
        Some(dart) => Some(dart),
        None => dartq_test::host::find_dart(None),
    }
}

/// Run plain `dart test` (or `flutter test`) with `args` and the terminal
/// attached, returning its exit status. A face's flutter fallback takes a
/// flutter line instead.
fn delegate(args: &[String], flutter: bool) -> u8 {
    if flutter && let Some(fallback) = FACE.get().and_then(|face| face.flutter_fallback) {
        let line: Vec<OsString> = std::iter::once("test".to_owned())
            .chain(runner_args(args))
            .map(OsString::from)
            .collect();
        return u8::try_from(fallback(&line)).unwrap_or(1);
    }
    let bin = if flutter {
        flutter_bin().unwrap_or_else(|| PathBuf::from("flutter"))
    } else {
        dart_bin().unwrap_or_else(|| PathBuf::from("dart"))
    };
    let mut command = std::process::Command::new(&bin);
    command.arg("test").args(runner_args(args));
    // The runner's rerun hints spell its `argv[0]`: `dart`, as when the
    // user runs `dart test`, for the VM `PATH` finds.
    #[cfg(unix)]
    if !flutter
        && vm_spelling(&bin, dartq_toolchain::find_on_path("dart").as_deref()) == Path::new("dart")
    {
        std::os::unix::process::CommandExt::arg0(&mut command, "dart");
    }
    #[cfg(unix)]
    dartq_toolchain::ledger::inherit(&mut command);
    match command.status() {
        Ok(status) => status
            .code()
            .map_or(exit::INTERNAL_ERROR, |code| u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("dartq: cannot run {}: {error}", bin.display());
            exit::INTERNAL_ERROR
        }
    }
}

// ---------------------------------------------------------------------------
// Job gate
// ---------------------------------------------------------------------------

/// This invocation's job slot of the machine-wide gate
/// (`memory.max_concurrent`), whatever its shard count: the shards lease
/// memory only, under this slot. A run nested in another dartq job's slot
/// joins it; `--no-queue` runs ungated. After admission, the orphans of a
/// holder that died without returning its lease are swept. `Err` is the
/// exit code of a wait that timed out (the reason already on stderr).
fn run_guard(dir: &Path, inv: &Invocation) -> Result<Option<crate::JobSlot>, u8> {
    if inv.no_queue {
        crate::gate_bypass();
    }
    let key = format!("test:{}", dir.display());
    // One discovery feeds both the gate's cap and its memory share.
    let yaml = dartq_commands::config::discover(dir).ok().flatten();
    match crate::job_slot(
        crate::Job::Test,
        &key,
        dir,
        crate::memory_max_percent(yaml.as_ref()),
        crate::job_cap(yaml.as_ref()),
    ) {
        Ok(slot) => {
            #[cfg(unix)]
            if let Some(created) = dartq_toolchain::ledger::take_dead() {
                sweep_orphans(created);
            }
            Ok(slot)
        }
        Err(reason) => {
            eprintln!("dartq test: {reason}");
            Err(crate::gate_code(&reason, exit::INTERNAL_ERROR))
        }
    }
}

/// A dead holder is a run that exited without returning its lease — a
/// SIGKILL, an OOM kill — and the toolchain processes it spawned outlive
/// it, reparented to pid 1 and still holding their memory. Before this
/// run starts beside them, the build cache's reaper sweeps the orphaned
/// `frontend_server`s younger than the dead holder (`created`). Gated out
/// under the test harness like the reaper's post-run call: a sweep fired
/// from a unit test would reap another test's fixture.
#[cfg(unix)]
fn sweep_orphans(created: std::time::SystemTime) {
    #[cfg(not(test))]
    dartq_bcache::reaper::reap_orphaned_frontend_servers(created);
    #[cfg(test)]
    let _ = created;
}

// ---------------------------------------------------------------------------
// Selection
// ---------------------------------------------------------------------------

/// One suite: the path the runner reports it under, and the file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Suite {
    spelling: String,
    abs: PathBuf,
}

/// What `dart_test.yaml` contributes to selection and scheduling.
#[derive(Debug, Default)]
pub(super) struct FileConfig {
    pub(super) paths: Option<Vec<String>>,
    pub(super) filename: Option<String>,
    pub(super) concurrency: Option<usize>,
    /// The file names suite selection of its own (tag selectors, platform
    /// selectors, per-tag configuration): only the runner knows which
    /// suites it loads.
    pub(super) selects: bool,
}

/// Keys of `dart_test.yaml` that take part in suite selection.
const SELECTION_KEYS: &[&str] = &[
    "include_tags",
    "exclude_tags",
    "add_tags",
    "test_on",
    "on_os",
    "on_platform",
];

/// Keys of `dart_test.yaml` whose effect only the runner reproduces (a
/// reporter, presets, platform definitions, includes): their presence
/// delegates the run.
const RUNNER_ONLY_KEYS: &[&str] = &[
    "reporter",
    "file_reporters",
    "include",
    "presets",
    "add_presets",
    "define_platforms",
    "override_platforms",
    "platforms",
    "pause_after_load",
];

/// Read `dart_test.yaml`; `Err` when it holds something only the runner
/// reproduces (or that it would reject).
pub(super) fn file_config(root: &Path) -> Result<FileConfig, ()> {
    let Ok(text) = std::fs::read_to_string(root.join("dart_test.yaml")) else {
        return Ok(FileConfig::default());
    };
    if text.trim().is_empty() {
        return Ok(FileConfig::default());
    }
    let value: serde_yaml::Value = serde_yaml::from_str(&text).map_err(|_| ())?;
    let Some(map) = value.as_mapping() else {
        return if value.is_null() {
            Ok(FileConfig::default())
        } else {
            Err(())
        };
    };
    let key = |name: &str| map.get(serde_yaml::Value::String(name.to_owned()));
    if RUNNER_ONLY_KEYS.iter().any(|name| key(name).is_some()) || spells_retry(&value) {
        return Err(());
    }
    let paths = match key("paths") {
        None => None,
        Some(serde_yaml::Value::Sequence(items)) => Some(
            items
                .iter()
                .map(|item| item.as_str().map(str::to_owned).ok_or(()))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err(()),
    };
    let filename = match key("filename") {
        None => None,
        Some(value) => Some(value.as_str().ok_or(())?.to_owned()),
    };
    let concurrency = match key("concurrency") {
        None => None,
        Some(value) => Some(
            usize::try_from(value.as_i64().ok_or(())?)
                .ok()
                .filter(|&n| n >= 1)
                .ok_or(())?,
        ),
    };
    // A `tags:` map only declares tags unless some tag carries settings.
    let tag_settings = match key("tags") {
        None => false,
        Some(serde_yaml::Value::Mapping(tags)) => tags.values().any(|value| !value.is_null()),
        Some(_) => true,
    };
    let selects = tag_settings || SELECTION_KEYS.iter().any(|name| key(name).is_some());
    Ok(FileConfig {
        paths,
        filename,
        concurrency,
        selects,
    })
}

/// Whether a `retry` key sits anywhere in `value` — at the top level or
/// in a tag's or a platform's settings: a retried test's report needs
/// its attempt count, which no runner event carries. A tag merely named
/// `retry` costs a stock run, never a wrong report.
fn spells_retry(value: &serde_yaml::Value) -> bool {
    match value {
        serde_yaml::Value::Mapping(map) => map
            .iter()
            .any(|(key, value)| key.as_str() == Some("retry") || spells_retry(value)),
        serde_yaml::Value::Sequence(items) => items.iter().any(spells_retry),
        serde_yaml::Value::Tagged(tagged) => spells_retry(&tagged.value),
        _ => false,
    }
}

/// The user configuration file `package:test` merges under every run
/// (`DART_TEST_CONFIG`, else `~/.dart_test.yaml`).
fn global_config_exists() -> bool {
    let path = std::env::var_os("DART_TEST_CONFIG")
        .map(PathBuf::from)
        .or_else(|| {
            if cfg!(windows) {
                std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("DartTest.yaml"))
            } else {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".dart_test.yaml"))
            }
        });
    path.is_some_and(|path| path.exists())
}

/// A selection's path as the runner keys it: the path of the selection
/// read as a URI reference, dot segments removed (`./test` → `test`,
/// `test/a/../b` → `test/b`; a leading `..` stays). `None` for a spelling
/// that carries URI syntax the runner would interpret (a query, a fragment,
/// a percent escape): the caller delegates those.
fn spell(selection: &str) -> Option<String> {
    if selection.contains(['?', '#', '%']) {
        return None;
    }
    let absolute = selection.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    let segments: Vec<&str> = selection.split('/').collect();
    let mut trailing = false;
    for (index, segment) in segments.iter().enumerate() {
        let last = index + 1 == segments.len();
        match *segment {
            "." => trailing = last,
            ".." => {
                if out.last().is_some_and(|prev| *prev != "..") && !(absolute && out.len() == 1) {
                    out.pop();
                } else if !absolute {
                    out.push("..");
                }
                trailing = last;
            }
            "" if index == 0 && absolute => out.push(""),
            segment => {
                out.push(segment);
                trailing = false;
            }
        }
    }
    let mut spelled = out.join("/");
    if trailing && !spelled.is_empty() {
        spelled.push('/');
    }
    (!spelled.is_empty()).then_some(spelled)
}

/// Every suite the selections reach, the runner's way and in its order:
/// each selection is a file or a directory; a directory contributes every
/// file beneath it (hidden and `build` directories included, links
/// followed) whose name matches `filename`, in the directory listing's own
/// order, entries before the subdirectories they appear among, exactly as
/// `listSync(recursive: true)` yields them. `None` when the runner would report something this
/// command does not reproduce (a missing selection, a selection reached
/// twice, a selector query): the caller delegates.
fn discover(root: &Path, selections: &[String], filename: Option<&str>) -> Option<Vec<Suite>> {
    let glob = match filename {
        Some(pattern) => Some(dartq_pub::glob::Glob::new(pattern).ok()?),
        None => None,
    };
    let matches = |name: &str| {
        glob.as_ref().map_or_else(
            || name.ends_with("_test.dart"),
            |glob| glob.matches_path(name),
        )
    };
    let mut suites: Vec<Suite> = Vec::new();
    let mut keys: FxHashSet<String> = FxHashSet::default();
    for selection in selections {
        let spelled = spell(selection)?;
        if !keys.insert(spelled.clone()) {
            continue;
        }
        let full = if Path::new(&spelled).is_absolute() {
            PathBuf::from(&spelled)
        } else {
            root.join(&spelled)
        };
        let meta = std::fs::metadata(&full).ok()?;
        if meta.is_dir() {
            let base = spelled.trim_end_matches('/');
            let mut found = Vec::new();
            let mut seen = FxHashSet::default();
            walk(&full, "", &mut found, &mut seen).ok()?;
            for rel in found {
                let name = rel.rsplit('/').next().unwrap_or(&rel);
                if matches(name) {
                    let spelling = if base.is_empty() {
                        rel.clone()
                    } else {
                        format!("{base}/{rel}")
                    };
                    suites.push(Suite {
                        abs: full.join(&rel).canonicalize().ok()?,
                        spelling,
                    });
                }
            }
        } else {
            suites.push(Suite {
                abs: full.canonicalize().ok()?,
                spelling: spelled,
            });
        }
    }
    let mut files: FxHashSet<&Path> = FxHashSet::default();
    if !suites.iter().all(|suite| files.insert(&suite.abs)) {
        // The runner loads a file once per selection reaching it.
        return None;
    }
    Some(suites)
}

/// Files beneath `dir` as `/`-joined paths relative to it. Directory
/// links are followed once per canonical target, so a cycle cannot loop.
fn walk(
    dir: &Path,
    prefix: &str,
    out: &mut Vec<String>,
    seen: &mut FxHashSet<PathBuf>,
) -> io::Result<()> {
    if !seen.insert(dir.canonicalize()?) {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            continue; // a dangling link
        };
        if meta.is_dir() {
            walk(&entry.path(), &rel, out, seen)?;
        } else if meta.is_file() {
            out.push(rel);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Verdicts
// ---------------------------------------------------------------------------

/// What one suite's events prove.
#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    passed: usize,
    skipped: usize,
    failed: usize,
    /// No error and no non-success outcome anywhere, the hidden load test
    /// included.
    green: bool,
    /// A test started and never finished (a suite that called `exit()`
    /// mid-test): its outcome is unknown, so the run cannot be green.
    incomplete: bool,
}

/// Tally a suite's events the way the runner counts its engine: hidden
/// tests (suite loads, `setUpAll`, `tearDownAll`) count only through their
/// errors, which make the run fail.
fn tally(events: &[Json]) -> Tally {
    let mut tally = Tally {
        green: true,
        ..Tally::default()
    };
    // An error after a test finished still fails it (the runner moves it
    // from passed to failed), so errors are gathered first.
    let errored: FxHashSet<u64> = events
        .iter()
        .filter(|event| event.kind() == "error")
        .filter_map(|event| event.u64_at(&["testID"]))
        .collect();
    let mut open: FxHashSet<u64> = FxHashSet::default();
    for event in events {
        match event.kind() {
            "error" => tally.green = false,
            "testStart" => {
                if let Some(id) = event.u64_at(&["test", "id"]) {
                    open.insert(id);
                }
            }
            "testDone" => {
                if let Some(id) = event.u64_at(&["testID"]) {
                    open.remove(&id);
                }
                let hidden = event.get("hidden").and_then(Json::as_bool).unwrap_or(false);
                let skipped = event
                    .get("skipped")
                    .and_then(Json::as_bool)
                    .unwrap_or(false);
                let success = event.str_at(&["result"]) == Some("success");
                let failed = !success
                    || event
                        .u64_at(&["testID"])
                        .is_some_and(|id| errored.contains(&id));
                if !success {
                    tally.green = false;
                }
                if hidden {
                    if failed {
                        tally.failed += 1;
                    }
                } else if skipped && !failed {
                    tally.skipped += 1;
                } else if failed {
                    tally.failed += 1;
                } else {
                    tally.passed += 1;
                }
            }
            _ => {}
        }
    }
    tally.incomplete = !open.is_empty();
    tally
}

/// A suite block is a complete record of its suite: it was closed, and
/// every test it started also finished.
fn complete(block: &SuiteBlock) -> bool {
    if !block.closed {
        return false;
    }
    let mut open: FxHashSet<u64> = FxHashSet::default();
    for event in &block.events {
        match event.kind() {
            "testStart" => {
                if let Some(id) = event.u64_at(&["test", "id"]) {
                    open.insert(id);
                }
            }
            "testDone" => {
                if let Some(id) = event.u64_at(&["testID"]) {
                    open.remove(&id);
                }
            }
            _ => {}
        }
    }
    open.is_empty()
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// Every reporter the run writes to: the main one on stdout, plus the
/// `--file-reporter` one.
struct Outputs {
    main: Sink,
    file: Option<Sink>,
}

enum Sink {
    Human(report::Renderer, Box<dyn Write>),
    Compact(report::Compact, Box<dyn Write>),
    Github(report::Github, Box<dyn Write>),
    Json(report::JsonMerge, Box<dyn Write>),
    /// `silent` on stdout: test output still prints.
    SilentPrints(Box<dyn Write>),
    /// `silent` as a file reporter: nothing at all.
    Silent,
}

impl Sink {
    fn new(
        kind: Kind,
        opts: &report::Options,
        mut out: Box<dyn Write>,
        version: Option<&str>,
        started: Instant,
        total: usize,
    ) -> io::Result<Self> {
        Ok(match kind {
            Kind::Json => Self::Json(
                report::JsonMerge::start(out.as_mut(), version, opts.core, started, total as u64)?,
                out,
            ),
            Kind::Github => {
                let mut github = report::Github::new(opts.print_path, opts.core);
                github.start(out.as_mut())?;
                Self::Github(github, out)
            }
            Kind::Silent => Self::SilentPrints(out),
            Kind::Compact => Self::Compact(report::Compact::new(opts.clone()), out),
            kind => Self::Human(report::Renderer::new(kind, opts.clone()), out),
        })
    }

    /// A file reporter: only the reporter writes to it (test output goes to
    /// stdout through the main reporter).
    fn file(
        kind: Kind,
        opts: &report::Options,
        out: Box<dyn Write>,
        version: Option<&str>,
        started: Instant,
        total: usize,
    ) -> io::Result<Self> {
        if kind == Kind::Silent {
            return Ok(Self::Silent);
        }
        Self::new(kind, opts, out, version, started, total)
    }

    fn block(&mut self, events: &[Json]) -> io::Result<()> {
        match self {
            // No reporter listens for test output, so the runner prints
            // every message as it arrives.
            Self::SilentPrints(out) => {
                for event in events.iter().filter(|event| {
                    event.kind() == "print" || event.kind() == dartq_test::event::SHELL
                }) {
                    writeln!(out, "{}", event.str_at(&["message"]).unwrap_or(""))?;
                }
                out.flush()
            }
            Self::Human(renderer, out) => {
                renderer.block(events, out.as_mut())?;
                out.flush()
            }
            Self::Compact(compact, out) => {
                compact.block(events, out.as_mut())?;
                out.flush()
            }
            Self::Github(github, out) => {
                github.block(events, out.as_mut())?;
                out.flush()
            }
            Self::Json(merge, out) => {
                merge.block(events, out.as_mut())?;
                out.flush()
            }
            Self::Silent => Ok(()),
        }
    }

    /// `flutter test --machine`: the tool's device event after each
    /// suite's load starts.
    fn machine(&mut self) {
        if let Self::Json(merge, _) = self {
            merge.machine = true;
        }
    }

    fn loose(&mut self, event: &Json) -> io::Result<()> {
        match self {
            Self::Json(merge, out) => merge.loose(event, out.as_mut()),
            _ => Ok(()),
        }
    }

    fn done(&mut self, success: bool) -> io::Result<()> {
        match self {
            Self::Human(renderer, out) => {
                renderer.done(out.as_mut())?;
                out.flush()
            }
            Self::Compact(compact, out) => {
                compact.done(out.as_mut())?;
                out.flush()
            }
            Self::Github(github, out) => {
                github.done(out.as_mut())?;
                out.flush()
            }
            Self::Json(merge, out) => {
                merge.done(success, out.as_mut())?;
                out.flush()
            }
            Self::SilentPrints(out) => out.flush(),
            Self::Silent => Ok(()),
        }
    }
}

impl Outputs {
    fn each(&mut self, mut f: impl FnMut(&mut Sink) -> io::Result<()>) -> io::Result<()> {
        f(&mut self.main)?;
        if let Some(file) = self.file.as_mut() {
            f(file)?;
        }
        Ok(())
    }

    /// One suite's events: the main reporter renders them as-is; a file
    /// reporter without the runner's own raw lines (the tool wrote those to
    /// standard output only, no reporter ever saw them).
    fn block(&mut self, events: &[Json]) -> io::Result<()> {
        self.main.block(events)?;
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        if events
            .iter()
            .any(|event| event.kind() == dartq_test::event::SHELL)
        {
            let stripped: Vec<Json> = events
                .iter()
                .filter(|event| event.kind() != dartq_test::event::SHELL)
                .cloned()
                .collect();
            file.block(&stripped)
        } else {
            file.block(events)
        }
    }
}

/// The `test` package version the runner reports in its `start` event
/// (`pubspec.lock`'s `test` entry).
fn runner_version(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join("pubspec.lock")).ok()?;
    let lock = dartq_pub::LockFile::parse(&text).ok()?;
    Some(lock.package("test")?.version.to_string())
}

/// The `test_core` version the package resolves: the entry of the lock
/// beside its package configuration (a workspace's, for a member).
pub(super) fn resolved_test_core(root: &Path) -> Option<String> {
    let config = dartq_test::cache::package_config_path(root);
    let lock = config.parent()?.parent()?.join("pubspec.lock");
    let lock = dartq_pub::LockFile::parse(&std::fs::read_to_string(lock).ok()?).ok()?;
    Some(lock.package("test_core")?.version.to_string())
}

/// The verified release behind `version`, or the reason the stock runner
/// takes the run.
pub(super) fn verified_core(version: Option<&str>) -> Result<TestCore, String> {
    let Some(version) = version else {
        return Err("no test_core resolved".to_owned());
    };
    TestCore::verified(version).ok_or_else(|| {
        format!(
            "test_core {version} is not verified (0.6.{}–0.6.{} are)",
            TestCore::VERIFIED.start(),
            TestCore::VERIFIED.end()
        )
    })
}

/// The reporter `DART_TEST_REPORTER` names, when the release reads it and
/// no `--reporter` was given; `Err` when it names none (the runner's
/// error to report).
pub(super) fn env_reporter(core: TestCore, given: Option<Kind>) -> Result<Option<Kind>, ()> {
    if given.is_some() || !core.env_reporter() {
        return Ok(given);
    }
    match std::env::var_os("DART_TEST_REPORTER") {
        None => Ok(None),
        Some(name) => name.to_str().and_then(Kind::parse).map(Some).ok_or(()),
    }
}

/// The first suite whose test code spells a retry, as the delegation
/// reason: the cache's closure walk when it ran, else each suite's own
/// file (see [`dartq_test::Cache::retries`]).
pub(super) fn retry_reason(
    cache: Option<&dartq_test::Cache>,
    root: &Path,
    suites: &[PathBuf],
) -> Option<String> {
    let retries = cache.map(dartq_test::Cache::retries).unwrap_or_default();
    let site = if retries.len() == suites.len() {
        retries.iter().flatten().next().cloned()
    } else {
        suites
            .iter()
            .find(|suite| {
                std::fs::read(suite).is_ok_and(|bytes| dartq_test::deps::facts(&bytes).retry)
            })
            .cloned()
    }?;
    Some(format!(
        "{} configures test retries",
        display_path(root, &site)
    ))
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

pub(crate) fn run_entry(args: &TestArgs) -> u8 {
    let outcome = crate::crash_tier(|| run(&args.args));
    outcome.unwrap_or_else(|_| {
        eprintln!("dartq: internal error: the test face panicked");
        exit::INTERNAL_ERROR
    })
}

/// Everything one run needs, resolved up front.
struct Plan {
    root: PathBuf,
    dart: PathBuf,
    /// What `Platform.executable` spells under `dart test` ([`vm_spelling`]).
    executable: PathBuf,
    inv: Invocation,
    /// Every suite to report, in the order its result is emitted.
    suites: Vec<Suite>,
    workers: usize,
    print_path: bool,
    core: TestCore,
}

impl Plan {
    /// The `argv[0]` the runner starts under: `dart` when `dart test` from a
    /// shell would run this VM as `dart`, else the binary's own path.
    fn arg0(&self) -> Option<&'static str> {
        (self.executable == Path::new("dart")).then_some("dart")
    }
}

/// Records the ignored resolution inputs for the next `--impacted` run —
/// best-effort: a failure costs only the next run its bounds (it runs
/// everything), so it is reported and never fatal.
fn record_impacted_inputs(root: &Path) {
    if let Err(error) = dartq_commands::impact::record_resolution_stamp(root) {
        eprintln!("dartq test: cannot record the impacted inputs ({error})");
    }
}

fn run(args: &[String]) -> u8 {
    // `--explain-cache` reports the cache's refusals and runs nothing.
    if let Some(code) = explain::run(args) {
        return code;
    }
    // The grammar is chosen before anything is parsed, off the line and
    // the project: `--flutter`, or the pubspec of the runner's own
    // directory — a `flutter_test` dev dependency cannot run under
    // `dart test` at all, so the run routes itself to the tool that can
    // run its suites, saying so once on stderr.
    let dir = std::env::current_dir().unwrap_or_default();
    let route = flutter_route(args, &dir);
    if route == Some(FlutterRoute::Pubspec) {
        eprintln!("{FLUTTER_ROUTE_LINE}");
    }
    let flutter = route.is_some();
    if let Some(value) = stats_value_error(args) {
        eprintln!("dartq test: --stats takes no value or 'verbose' (got '{value}')");
        return exit::USAGE;
    }
    let Ok(inv) = parse(args, flutter) else {
        // No `Invocation`, so `--stats` is read off the line itself.
        let stats = args
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "--stats");
        return delegate_requested(args, flutter, stats, "unrecognized arguments");
    };
    // The job slot: one per invocation, taken before every branch that
    // runs anything (the flutter route, each delegation, the executor) and
    // held until `run` returns. Children inherit it, so a dartq they start
    // joins it instead of waiting behind it. Only a line the runner rejects
    // (above) runs ungated: the runner prints its usage and exits.
    let _slot = match run_guard(&dir, &inv) {
        Ok(slot) => slot,
        Err(code) => return code,
    };
    if inv.flutter {
        return flutter::run(args, inv);
    }
    if inv.delegate {
        return delegate_requested(args, false, inv.stats, "tool-only options requested");
    }
    let root = match std::env::current_dir().and_then(|dir| dir.canonicalize()) {
        Ok(root) => root,
        Err(error) => {
            eprintln!("dartq: cannot resolve the current directory: {error}");
            return exit::INTERNAL_ERROR;
        }
    };
    // The runner's own preconditions and configuration errors are its to
    // report.
    if let Some(reason) = state_reason(&root, global_config_exists()) {
        return delegate_with(args, false, &reason);
    }
    let Ok(config) = file_config(&root) else {
        return delegate_with(args, false, "dart_test.yaml present");
    };
    // The reporters reproduced are those of the resolved `test_core`; an
    // unverified one sends the run to the runner once nothing more
    // specific does.
    let core = verified_core(resolved_test_core(&root).as_deref());
    let mut inv = inv;
    if let Ok(core) = core {
        match env_reporter(core, inv.reporter) {
            Ok(reporter) => inv.reporter = reporter,
            Err(()) => {
                return delegate_with(args, false, "unknown reporter in DART_TEST_REPORTER");
            }
        }
    }
    let explicit = !inv.paths.is_empty();
    let selections: Vec<String> = if explicit {
        inv.paths.clone()
    } else {
        config
            .paths
            .clone()
            .unwrap_or_else(|| vec!["test".to_owned()])
    };
    if !explicit && config.paths.is_none() && !root.join("test").is_dir() {
        return delegate_with(args, false, "no test/ directory here");
    }
    let Some(mut suites) = discover(&root, &selections, config.filename.as_deref()) else {
        return delegate_with(args, false, "no test suites discovered");
    };
    let print_path = selections.len() > 1
        || root
            .join(spell(&selections[0]).unwrap_or_default())
            .is_dir();
    let dart = dart_bin();
    // Once `--impacted` bounds the run, a delegation hands the runner the
    // suites the changes reach, not the typed selection.
    let mut line = Cow::Borrowed(args);
    if let Some(base) = &inv.impacted {
        let vm = dart.as_deref().map(vm_executable);
        let sdk = impact_sdk(std::env::var_os("DART_SDK"), vm.as_deref());
        match dartq_commands::impact::impacted_tests(&root, sdk.as_deref(), base) {
            Ok(reached) => {
                let reached: FxHashSet<&str> = reached.iter().map(String::as_str).collect();
                suites.retain(|suite| {
                    suite.abs.strip_prefix(&root).is_ok_and(|rel| {
                        reached.contains(rel.to_string_lossy().replace('\\', "/").as_str())
                    })
                });
                if suites.is_empty() {
                    eprintln!("dartq test: no suite is reachable from the changes since {base}");
                    // The selection was bounded on the current inputs —
                    // the next run may bound itself against them too.
                    record_impacted_inputs(&root);
                    return exit::CLEAN;
                }
                line = Cow::Owned(with_selection(
                    args,
                    &inv,
                    suites.iter().map(|suite| suite.spelling.clone()),
                ));
            }
            // The conservative fallback — the shared selection cannot bound
            // the change, so everything runs.
            Err(reason) => eprintln!("dartq test: {reason} — running everything"),
        }
    }
    // Suite-level selection: drop what the runner would never load, so
    // the run reports (and counts) exactly the suites the runner loads.
    // When a suite's selection is uncertain the runner still filters it
    // (a finished run that never reports a suite filtered it out), but the
    // JSON reporter's suite count is announced before that is known, so a
    // JSON run then belongs to the runner.
    let json =
        inv.reporter == Some(Kind::Json) || matches!(inv.file_reporter, Some((Kind::Json, _)));
    if config.selects {
        if json {
            return delegate_requested(
                &line,
                false,
                inv.stats,
                "json reporter with an uncertain selection",
            );
        }
    } else {
        let Some(filter) = dartq_test::select::TagFilter::new(&inv.include_tags, &inv.exclude_tags)
        else {
            return delegate_requested(&line, false, inv.stats, "invalid tag selector");
        };
        let files: Vec<PathBuf> = suites.iter().map(|suite| suite.abs.clone()).collect();
        let selections = dartq_test::select::select_all(&files, &filter);
        if json && selections.contains(&dartq_test::select::Selection::Unknown) {
            return delegate_requested(
                &line,
                false,
                inv.stats,
                "json reporter with an uncertain selection",
            );
        }
        let mut selections = selections.into_iter();
        suites.retain(|_| selections.next() != Some(dartq_test::select::Selection::Dropped));
    }
    let core = match core {
        Ok(core) => core,
        Err(reason) => return delegate_with(&line, false, &reason),
    };
    let Some(dart) = dart else {
        return delegate_with(&line, false, "no dart on PATH");
    };
    let workers = inv.concurrency.or(config.concurrency).unwrap_or_else(|| {
        // The runner's default: half the cores, at least one.
        std::thread::available_parallelism().map_or(1, |cores| (cores.get() / 2).max(1))
    });
    let plan = Plan {
        root,
        executable: vm_spelling(&dart, dartq_toolchain::find_on_path("dart").as_deref()),
        dart,
        inv,
        suites,
        workers,
        print_path,
        core,
    };
    let started = Instant::now();
    let (cache, keys) = open_cache(&plan);
    // A retried test's report needs its configured attempt count, which no
    // protocol event carries: only the runner can report it.
    let abs: Vec<PathBuf> = plan.suites.iter().map(|suite| suite.abs.clone()).collect();
    if let Some(reason) = retry_reason(cache.as_ref(), &plan.root, &abs) {
        return delegate_with(&line, false, &reason);
    }
    let cache = if plan.inv.no_cache { None } else { cache };
    match execute(&plan, started, cache, keys) {
        Ok(code) => {
            // An executed run is the one moment the ignored resolution
            // inputs are known-good for the suites that ran — any exit
            // code: a failing suite still ran. Plain runs record too: the
            // record is what lets the first `--impacted` bound itself, and
            // a bounded selection already recorded above on its early
            // returns. Returns before this point (usage errors, a missing
            // runner) executed nothing and record nothing.
            record_impacted_inputs(&plan.root);
            code
        }
        Err(error) => {
            eprintln!("dartq: internal error: {error}");
            exit::INTERNAL_ERROR
        }
    }
}

/// How each suite was answered, for `--stats`.
#[derive(Default)]
struct Stats {
    replayed: usize,
    grouped: usize,
    stock: usize,
}

/// The `--stats` refusal histogram: each [`dartq_test::Refusal`] label
/// with its suite count, most frequent first (label order breaking ties),
/// so the same run always prints the same string. Empty when no suite was
/// refused — the caller prints no parenthesis then.
fn refusal_summary(refusals: &[Option<dartq_test::Refusal>]) -> String {
    let mut counts: FxHashMap<&'static str, usize> = FxHashMap::default();
    for refusal in refusals.iter().flatten() {
        *counts.entry(refusal.label()).or_default() += 1;
    }
    let mut reasons: Vec<(&'static str, usize)> = counts.into_iter().collect();
    reasons.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    reasons
        .iter()
        .map(|(label, count)| format!("{count} {label}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Where one suite's reported events came from, for `--stats=verbose`.
/// A suite the cache refused keeps its run verdict too, but the verbose
/// line names the refusal: that is the actionable half.
#[derive(Clone, Copy)]
enum SuiteVerdict {
    /// Replayed from the result cache.
    Cached,
    /// Proven by the grouped runner.
    Grouped,
    /// Run under the stock runner (or its shards).
    Stock,
}

/// `path` relative to `root` when it lives inside it, else absolute.
fn display_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).map_or_else(
        |_| path.display().to_string(),
        |rel| rel.display().to_string(),
    )
}

/// The `--stats=verbose` block: one line per suite — where its events
/// came from, and for a suite the cache refused, the closure file and
/// reads that decided it — then the triggers that refused the most
/// suites, most frequent first. `suites` pairs each suite's display path
/// with its absolute path (the refusal's deciding file is suppressed
/// when it is the suite itself).
fn stats_verbose_text(
    suites: &[(String, PathBuf)],
    verdicts: &[Option<SuiteVerdict>],
    details: &[Option<dartq_test::RefusalDetail>],
    root: &Path,
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let mut trigger_counts: FxHashMap<String, usize> = FxHashMap::default();
    for (index, (display, abs)) in suites.iter().enumerate() {
        let line = if let Some(detail) = details.get(index).and_then(Option::as_ref) {
            let mut evidence: Vec<String> = Vec::new();
            if let Some(file) = &detail.file
                && file != abs
            {
                evidence.push(display_path(root, file));
            }
            evidence.extend(detail.triggers.iter().cloned());
            if detail.triggers.is_empty() {
                *trigger_counts
                    .entry(detail.refusal.label().to_owned())
                    .or_default() += 1;
            } else {
                for trigger in &detail.triggers {
                    *trigger_counts.entry(trigger.clone()).or_default() += 1;
                }
            }
            let evidence = evidence.join("; ");
            if evidence.is_empty() {
                format!("{display} → uncertain: {}", detail.refusal.label())
            } else {
                format!(
                    "{display} → uncertain: {} — {evidence}",
                    detail.refusal.label()
                )
            }
        } else {
            let verdict = match verdicts.get(index).copied().flatten() {
                Some(SuiteVerdict::Cached) => "cached",
                Some(SuiteVerdict::Grouped) => "grouped",
                Some(SuiteVerdict::Stock) => "stock",
                None => "ran",
            };
            format!("{display} → {verdict}")
        };
        let _ = writeln!(out, "{line}");
    }
    if !trigger_counts.is_empty() {
        let mut ranked: Vec<(String, usize)> = trigger_counts.into_iter().collect();
        ranked.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let _ = writeln!(out, "top triggers:");
        for (trigger, count) in ranked.iter().take(10) {
            let _ = writeln!(out, "  {count} {trigger}");
        }
        if ranked.len() > 10 {
            let _ = writeln!(out, "  … and {} more", ranked.len() - 10);
        }
    }
    out
}

/// Run the plan: replay what the cache proves, run the rest grouped, rerun
/// whatever a grouped run did not prove green under the stock runner, and
/// emit every suite's events in selection order as soon as every suite
/// before it is settled.
/// The run's result cache and every suite's key in plan order (`None`
/// where the suite refused or the cache is unavailable). The closure walk
/// runs under `--no-cache` too — it finds the suites that retry — and the
/// caller then drops the cache and its keys.
fn open_cache(plan: &Plan) -> (Option<dartq_test::Cache>, Vec<Option<String>>) {
    let none = || vec![None; plan.suites.len()];
    let mut cache = dartq_test::Cache::open(&plan.root);
    let abs: Vec<PathBuf> = plan.suites.iter().map(|suite| suite.abs.clone()).collect();
    let runner = dartq_test::Runner {
        bin: &plan.dart,
        arg0: plan.arg0(),
        args: &plan.inv.pass,
        flutter: false,
    };
    match cache.keys(&abs, runner) {
        Ok(_) if plan.inv.no_cache => (Some(cache), none()),
        Ok(keys) => (Some(cache), keys),
        Err(error) => {
            if !plan.inv.no_cache {
                eprintln!("dartq test: result cache unavailable ({error}) — running every suite");
            }
            (None, none())
        }
    }
}

/// Run the plan: replay what the cache proves, run the rest grouped or
/// under the stock runner, and emit every suite's events in plan order.
/// `cache` and `keys` are [`open_cache`]'s; `started` is when the run
/// began (before the cache keyed it).
fn execute(
    plan: &Plan,
    started: Instant,
    mut cache: Option<dartq_test::Cache>,
    keys: Vec<Option<String>>,
) -> io::Result<u8> {
    let root = &plan.root;
    let runner_args: Vec<String> = plan.inv.pass.clone();
    let runner = dartq_test::Runner {
        bin: &plan.dart,
        arg0: plan.arg0(),
        args: &runner_args,
        flutter: false,
    };
    let refusals: Vec<Option<dartq_test::Refusal>> = cache
        .as_ref()
        .map(|cache| cache.refusals().to_vec())
        .unwrap_or_default();
    let refusal_details: Vec<Option<dartq_test::RefusalDetail>> = cache
        .as_ref()
        .map(|cache| cache.refusal_details().to_vec())
        .unwrap_or_default();

    // The output side.
    let color = plan.inv.color.unwrap_or_else(report::color_default);
    let opts = report::Options {
        color,
        print_path: plan.print_path,
        line_length: terminal_width(),
        executable: plan.executable.display().to_string(),
        chain_stack_traces: plan.inv.chain_stack_traces,
        core: plan.core,
    };
    let version = runner_version(root);
    let kind = plan
        .inv
        .reporter
        .unwrap_or_else(|| Kind::default_for(color, plan.core));
    let stdout: Box<dyn Write> = Box::new(BufWriter::new(io::stdout()));
    let mut outputs = Outputs {
        main: Sink::new(
            kind,
            &opts,
            stdout,
            version.as_deref(),
            started,
            plan.suites.len(),
        )?,
        file: match &plan.inv.file_reporter {
            Some((kind, path)) => {
                if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
                    std::fs::create_dir_all(dir)?;
                }
                let file: Box<dyn Write> = Box::new(BufWriter::new(std::fs::File::create(path)?));
                let file_opts = report::Options {
                    color: false,
                    ..opts.clone()
                };
                Some(Sink::file(
                    *kind,
                    &file_opts,
                    file,
                    version.as_deref(),
                    started,
                    plan.suites.len(),
                )?)
            }
            None => None,
        },
    };

    // Emission state: each suite's final block, emitted in order.
    let mut slots: Vec<Option<Vec<Json>>> = vec![None; plan.suites.len()];
    let mut emitted = 0;
    let mut next_id = 0u64;
    let mut stock_stderr = false;
    let mut clock = 0u64;
    let mut totals = Tally::default();
    let mut stats = Stats::default();
    let mut verdicts: Vec<Option<SuiteVerdict>> = vec![None; plan.suites.len()];
    let mut rerun: Vec<usize> = Vec::new();
    let mut to_run: Vec<usize> = Vec::new();
    // A warm run parses every replayed entry's events: thousands of files,
    // each parsed on its own core.
    let replayed: Vec<Option<Vec<Json>>> = keys
        .par_iter()
        .map(|key| {
            key.as_deref()
                .and_then(|key| cache.as_ref().and_then(|cache| cache.lookup(key)))
        })
        .collect();
    for (index, events) in replayed.into_iter().enumerate() {
        match events {
            Some(events) => {
                slots[index] = Some(events);
                stats.replayed += 1;
                verdicts[index] = Some(SuiteVerdict::Cached);
            }
            None => to_run.push(index),
        }
    }
    let index_of: FxHashMap<&Path, usize> = plan
        .suites
        .iter()
        .enumerate()
        .map(|(index, suite)| (suite.abs.as_path(), index))
        .collect();
    let mut emit = |slots: &mut Vec<Option<Vec<Json>>>,
                    outputs: &mut Outputs,
                    totals: &mut Tally|
     -> io::Result<()> {
        while emitted < slots.len() {
            let Some(mut events) = slots[emitted].take() else {
                break;
            };
            if events.is_empty() {
                // The runner filtered this suite out: it reports nothing.
                emitted += 1;
                continue;
            }
            // Replayed and rerun blocks keep their own spacing on this
            // run's clock.
            // The merged clock never runs backwards: a block starts no
            // earlier than the last stamp written.
            let first = events
                .iter()
                .find_map(|event| event.u64_at(&["time"]))
                .unwrap_or(0);
            let now = u64::try_from(started.elapsed().as_millis())
                .unwrap_or(u64::MAX)
                .max(clock);
            report::rebase(&mut events, &mut next_id, now.saturating_sub(first));
            clock = events
                .iter()
                .filter_map(|event| event.u64_at(&["time"]))
                .max()
                .unwrap_or(clock)
                .max(clock);
            let tally = tally(&events);
            totals.passed += tally.passed;
            totals.skipped += tally.skipped;
            totals.failed += tally.failed;
            totals.incomplete |= tally.incomplete;
            outputs.block(&events)?;
            emitted += 1;
        }
        Ok(())
    };
    emit(&mut slots, &mut outputs, &mut totals)?;

    // The suites to run, grouped where the shared program can host them.
    // The facts pass that keyed the run already read every suite: its
    // verdict decides grouping, and only a run without a cache reads again.
    let (grouped, mut stock): (Vec<usize>, Vec<usize>) = to_run.iter().partition(|&&index| {
        let file = &plan.suites[index].abs;
        match cache.as_ref().and_then(|cache| cache.facts(file)) {
            Some(facts) => !facts.launch,
            None => groupable(file),
        }
    });
    let mut staged_keys: FxHashMap<usize, String> = FxHashMap::default();
    let mut settle = |index: usize,
                      block: SuiteBlock,
                      verdict_ok: bool,
                      slots: &mut Vec<Option<Vec<Json>>>,
                      cache: &mut Option<dartq_test::Cache>|
     -> io::Result<()> {
        if verdict_ok && let (Some(cache), Some(key)) = (cache.as_mut(), keys[index].as_deref()) {
            cache.stage(key, &block.events, false)?;
            staged_keys.insert(index, key.to_owned());
        }
        slots[index] = Some(block.events);
        Ok(())
    };

    // The group compile is a fixed kernel build (seconds cold, near-nothing
    // warm) that only pays once it serves enough suites; below that floor
    // every suite takes the stock path refused and launch-observing suites
    // already take. The skip is observable on stderr only when it diverts a
    // compile the suite count alone would have run (two or more served).
    let skip_group = !dartq_test::group::compile_pays(grouped.len());
    if skip_group && grouped.len() > 1 {
        eprintln!(
            "dartq test: {} of {} suites served by the group — skipping group compile",
            grouped.len(),
            plan.suites.len()
        );
    }
    if skip_group {
        stock.extend(&grouped);
    } else {
        let out_dir = root.join(".dart_tool").join("dartq").join("group");
        let files: Vec<PathBuf> = grouped
            .iter()
            .map(|&index| plan.suites[index].abs.clone())
            .collect();
        // The degradation ladder's write leg: a read-only checkout (or
        // any unwritable `.dart_tool`) fails the staging writes here —
        // every suite falls back to the stock runner, with the reason
        // on stderr so the slowdown is never a mystery.
        let compiled = match dartq_test::group::compile(
            &plan.dart,
            root,
            &files,
            &out_dir,
            idle_timeout(),
        ) {
            Ok(compiled) => compiled,
            Err(error) => {
                eprintln!(
                    "warning: grouped compile unavailable ({error}); running every suite with the stock runner — this is slower"
                );
                dartq_test::group::Compiled {
                    runner: None,
                    excluded: Vec::new(),
                }
            }
        };
        match compiled.runner {
            None => stock.extend(&grouped),
            Some(program) => {
                let excluded: FxHashSet<&Path> =
                    compiled.excluded.iter().map(PathBuf::as_path).collect();
                let mut hosted: Vec<usize> = Vec::with_capacity(grouped.len());
                for &index in &grouped {
                    if excluded.contains(plan.suites[index].abs.as_path()) {
                        stock.push(index);
                    } else {
                        hosted.push(index);
                    }
                }
                let leftover =
                    run_grouped(plan, &program, &hosted, &index_of, &mut |index, block| {
                        let proven = complete(&block) && tally(&block.events).green;
                        if proven {
                            stats.grouped += 1;
                            verdicts[index] = Some(SuiteVerdict::Grouped);
                            settle(index, block, true, &mut slots, &mut cache)?;
                            emit(&mut slots, &mut outputs, &mut totals)
                        } else {
                            rerun.push(index);
                            Ok(())
                        }
                    })?;
                let (leftover, filtered) = leftover;
                rerun.extend(leftover);
                for index in filtered {
                    stats.grouped += 1;
                    verdicts[index] = Some(SuiteVerdict::Grouped);
                    let block = SuiteBlock {
                        path: plan.suites[index].spelling.clone(),
                        events: Vec::new(),
                        closed: true,
                        clean: false,
                        proven: false,
                        narrow: false,
                    };
                    settle(index, block, true, &mut slots, &mut cache)?;
                }
                emit(&mut slots, &mut outputs, &mut totals)?;
            }
        }
    }

    // Everything not proven grouped runs stock, which reports it.
    stock.append(&mut rerun);
    stock.sort_unstable();
    stock.dedup();
    if !stock.is_empty() {
        let leftover = run_stock(plan, &stock, &index_of, &mut |index, block| {
            stats.stock += 1;
            verdicts[index] = Some(SuiteVerdict::Stock);
            let proven = complete(&block) && tally(&block.events).green;
            settle(index, block, proven, &mut slots, &mut cache)?;
            emit(&mut slots, &mut outputs, &mut totals)
        })?;
        let (lost, loose, spoke) = leftover;
        stock_stderr = spoke;
        for (index, events) in lost {
            stats.stock += 1;
            verdicts[index] = Some(SuiteVerdict::Stock);
            if events.is_empty() {
                let block = SuiteBlock {
                    path: plan.suites[index].spelling.clone(),
                    events,
                    closed: true,
                    clean: false,
                    proven: false,
                    narrow: false,
                };
                settle(index, block, true, &mut slots, &mut cache)?;
            } else {
                slots[index] = Some(events);
            }
        }
        emit(&mut slots, &mut outputs, &mut totals)?;
        for event in &loose {
            if event.kind() == "error" {
                totals.failed += 1;
            }
            outputs.each(|sink| sink.loose(event))?;
        }
    }

    // Publish what ran green with unchanged inputs; discard the rest.
    if let Some(cache) = cache.as_mut() {
        let staged: Vec<usize> = staged_keys.keys().copied().collect();
        let files: Vec<PathBuf> = staged
            .iter()
            .map(|&index| plan.suites[index].abs.clone())
            .collect();
        let mut verified: FxHashSet<String> = FxHashSet::default();
        match cache.rekey(&files, runner) {
            Ok(after) => {
                for (index, after) in staged.iter().zip(after) {
                    if after.as_deref() == Some(staged_keys[index].as_str()) {
                        verified.insert(staged_keys[index].clone());
                    }
                }
            }
            Err(error) => eprintln!("dartq test: result cache not updated ({error})"),
        }
        if let Err(error) = cache.commit(&verified).and_then(|()| cache.save()) {
            eprintln!("dartq test: result cache not saved ({error})");
        }
    }

    // The engine's verdict: every test it ran passed (vacuously so when
    // none ran, which the exit code reports separately). A test that never
    // finished fails the run without joining the count.
    let success = totals.failed == 0 && !totals.incomplete;
    let stock_spoke = stock_stderr;
    outputs.each(|sink| sink.done(success))?;
    if plan.inv.stats {
        let refusals = refusal_summary(&refusals);
        let refusals = if refusals.is_empty() {
            String::new()
        } else {
            format!(" ({refusals})")
        };
        eprintln!(
            "dartq test: {} suites — {} replayed, {} grouped, {} stock{} ({:.1}s)",
            plan.suites.len(),
            stats.replayed,
            stats.grouped,
            stats.stock,
            refusals,
            started.elapsed().as_secs_f64()
        );
    }
    if plan.inv.stats_verbose {
        let suites: Vec<(String, PathBuf)> = plan
            .suites
            .iter()
            .map(|suite| (suite.spelling.clone(), suite.abs.clone()))
            .collect();
        eprint!(
            "{}",
            stats_verbose_text(&suites, &verdicts, &refusal_details, &plan.root)
        );
    }
    if totals.passed + totals.skipped + totals.failed == 0 && !totals.incomplete {
        if !stock_spoke {
            eprintln!("{}", no_tests_message(&plan.inv));
        }
        return Ok(NO_TESTS);
    }
    Ok(if success { exit::CLEAN } else { 1 })
}

/// The runner's `NoTestsFoundException` message (`runner.dart`): the name
/// patterns when any were given, else the tag selectors when any were
/// given, else none.
fn no_tests_message(inv: &Invocation) -> String {
    let patterns: Vec<String> = inv
        .names
        .iter()
        .map(|name| format!("regular expression \"{name}\""))
        .chain(inv.plain_names.iter().map(|name| format!("\"{name}\"")))
        .collect();
    if !patterns.is_empty() {
        let sentence = match patterns.len() {
            1 => patterns[0].clone(),
            2 => format!("{} and {}", patterns[0], patterns[1]),
            n => format!("{}, and {}", patterns[..n - 1].join(", "), patterns[n - 1]),
        };
        return format!("No tests match {sentence}.");
    }
    if !inv.include_tags.is_empty() || !inv.exclude_tags.is_empty() {
        return format!(
            "No tests match the requested tag selectors:\n  include: \"{}\"\n  exclude: \"{}\"",
            tag_selector(&inv.include_tags, "<all>", " && "),
            tag_selector(&inv.exclude_tags, "<none>", " || ")
        );
    }
    "No tests were found.".to_owned()
}

/// A tag selector as `BooleanSelector.toString` writes it: the folded
/// intersection (include) or union (exclude) of every value, each
/// comma-separated list a union of its own.
fn tag_selector(values: &[String], empty: &str, join: &str) -> String {
    let parts: Vec<String> = values
        .iter()
        .flat_map(|value| value.split(','))
        .map(|tag| tag.trim().to_owned())
        .filter(|tag| !tag.is_empty())
        .collect();
    if parts.is_empty() {
        return empty.to_owned();
    }
    parts.join(join)
}

/// The VM binary `dart` on the path launches (what the runner's
/// `Platform.executable` names): the Flutter SDK's `bin/dart` script runs
/// `bin/cache/dart-sdk/bin/dart`; a Dart SDK's `bin/dart` is the VM itself.
fn vm_executable(dart: &Path) -> PathBuf {
    let resolved = dart.canonicalize().unwrap_or_else(|_| dart.to_path_buf());
    let bundled = resolved
        .parent()
        .map(|bin| bin.join("cache").join("dart-sdk").join("bin").join("dart"));
    match bundled {
        Some(vm) if vm.is_file() => vm,
        _ => resolved,
    }
}

/// What the runner's `Platform.executable` (its `argv[0]`) spells when
/// `dart test` runs `dart`: the name itself when `dart` is the VM that
/// `on_path` (the `PATH` lookup of `dart`) finds, else the VM's path — a
/// Flutter SDK's `bin/dart` script runs its bundled VM by path, as does a
/// VM named by its path.
fn vm_spelling(dart: &Path, on_path: Option<&Path>) -> PathBuf {
    let vm = vm_executable(dart);
    if on_path.and_then(|found| found.canonicalize().ok()).as_ref() == Some(&vm) {
        PathBuf::from("dart")
    } else {
        vm
    }
}

/// The SDK root `--impacted` assembles the workspace's semantic graph
/// against: `env` (`$DART_SDK`, every engine face's SDK root), else the SDK
/// of `vm` (`<sdk>/bin/dart`), the Dart VM of the toolchain this run
/// executes — so the selection bounds a change with no SDK configured. An
/// SDK that does not load fails the selection, and everything runs.
fn impact_sdk(env: Option<OsString>, vm: Option<&Path>) -> Option<PathBuf> {
    env.map(PathBuf::from).or_else(|| {
        vm.and_then(|vm| vm.parent()?.parent())
            .map(Path::to_path_buf)
    })
}

fn idle_timeout() -> Duration {
    std::env::var("DARTQ_TEST_IDLE_TIMEOUT")
        .ok()
        .and_then(|secs| secs.parse().ok())
        .map_or(IDLE_TIMEOUT, Duration::from_secs)
}

/// The terminal width (the compact reporter's line), else the runner's
/// default of 200.
fn terminal_width() -> usize {
    #[cfg(unix)]
    {
        // SAFETY: `TIOCGWINSZ` fills the `winsize` this function owns.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0
            && size.ws_col > 0
        {
            return usize::from(size.ws_col);
        }
    }
    200
}

/// A suite the grouped runner hosts exactly: its own file makes no launch
/// observation (`Platform.script`, `Platform.executableArguments`).
fn groupable(file: &Path) -> bool {
    std::fs::read(file).is_ok_and(|bytes| !dartq_test::deps::facts(&bytes).launch)
}

// ---------------------------------------------------------------------------
// Executors
// ---------------------------------------------------------------------------

/// Concurrent suites per grouped process. Every process carries the whole
/// program, so on a memory-tight host one process with all the
/// concurrency is cheapest; with memory to spare, several processes keep
/// each one's garbage-collection pauses (which stop the whole isolate
/// group) from serializing the run. Measured on a 171-suite package,
/// 10-core host: 7 suites in 1 process 61 s, in 3×3 44 s, in 4×2 45 s.
const SUITES_PER_SHARD: usize = 3;

/// A block's suite, by the path the reporter announced.
fn suite_index(
    block: &SuiteBlock,
    root: &Path,
    index_of: &FxHashMap<&Path, usize>,
) -> Option<usize> {
    let path = Path::new(&block.path);
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let full = full.canonicalize().ok()?;
    index_of.get(full.as_path()).copied()
}

/// Run `indices` through the grouped program, in memory-leased shards.
/// Each suite's block reaches `on_block` as the suite settles. Returns the
/// suites no block settled for: those of a shard that died, which run
/// stock, and those a finished shard filtered out, which report nothing.
fn run_grouped(
    plan: &Plan,
    program: &dartq_test::GroupRunner,
    indices: &[usize],
    index_of: &FxHashMap<&Path, usize>,
    on_block: &mut dyn FnMut(usize, SuiteBlock) -> io::Result<()>,
) -> io::Result<(Vec<usize>, Vec<usize>)> {
    let root = &plan.root;
    let profile = dartq_test::Profile::GROUPED.calibrated("grouped");
    let target = plan.workers.min(indices.len()).max(1);
    let wanted = target.div_ceil(SUITES_PER_SHARD);
    let deadline = Instant::now() + idle_timeout();
    let (lease, workers) = dartq_test::lease_processes(
        profile,
        target,
        wanted,
        crate::memory_max_percent(
            dartq_commands::config::discover(root)
                .ok()
                .flatten()
                .as_ref(),
        ),
        deadline,
    )?;
    let (shards, workers) = match &lease {
        Some(lease) => dartq_test::split(profile, lease.units(), target, wanted),
        None => (wanted.min(workers).max(1), workers),
    };
    let per_shard = workers.div_ceil(shards).max(1);
    let durations = dartq_test::group::Durations::load(root);
    let files: Vec<PathBuf> = indices
        .iter()
        .map(|&index| plan.suites[index].abs.clone())
        .collect();
    let parts = dartq_test::group::shard(&files, shards, |suite| durations.get(root, suite));
    let shard_of: FxHashMap<&Path, usize> = parts
        .iter()
        .enumerate()
        .flat_map(|(shard, part)| part.iter().map(move |abs| (abs.as_path(), shard)))
        .collect();
    let mut finished = vec![false; parts.len()];
    let spelled = |part: &[PathBuf]| -> Vec<PathBuf> {
        part.iter()
            .map(|abs| PathBuf::from(&plan.suites[index_of[abs.as_path()]].spelling))
            .collect()
    };

    let (sender, receiver) = std::sync::mpsc::channel::<dartq_test::Streamed>();
    let mut settled: FxHashSet<usize> = FxHashSet::default();
    let mut recorded: Vec<(PathBuf, u64)> = Vec::new();
    let mut peak = 0u64;
    let mut tester_peak = 0u64;
    let mut failure: Option<io::Error> = None;
    std::thread::scope(|scope| {
        let handles: Vec<_> = parts
            .iter()
            .map(|part| {
                let cfg = ExecConfig {
                    dart_bin: plan.dart.clone(),
                    arg0: plan.arg0(),
                    cwd: root.clone(),
                    extra_args: std::iter::once(format!("--concurrency={per_shard}"))
                        .chain(plan.inv.pass.iter().cloned())
                        .collect(),
                    timeout: Some(idle_timeout()),
                    sink: Some(sender.clone()),
                    ready: None,
                };
                let paths = spelled(part);
                scope.spawn(move || dartq_test::execute_grouped(program, &paths, &cfg))
            })
            .collect();
        drop(sender);
        for streamed in receiver {
            // A raw line of no suite in flight prints where the runner
            // wrote it; every other item is a settled suite's block.
            let dartq_test::Streamed::Settled(Settled { block, .. }) = streamed else {
                if let dartq_test::Streamed::Line(line) = streamed {
                    println!("{line}");
                }
                continue;
            };
            if failure.is_some() {
                continue;
            }
            let Some(index) = suite_index(&block, root, index_of) else {
                continue;
            };
            if let Some(ms) = block_duration(&block.events) {
                recorded.push((
                    plan.suites[index]
                        .abs
                        .strip_prefix(root)
                        .unwrap_or(&plan.suites[index].abs)
                        .to_path_buf(),
                    ms,
                ));
            }
            settled.insert(index);
            if let Err(error) = on_block(index, block) {
                failure = Some(error);
            }
        }
        for (shard, handle) in handles.into_iter().enumerate() {
            if let Ok(Ok(execution)) = handle.join() {
                peak += execution.peak_rss;
                tester_peak = tester_peak.max(execution.peak_tester_rss);
                finished[shard] = execution.complete;
            }
        }
    });
    drop(lease);
    profile.observe("grouped", peak, tester_peak, workers, parts.len());
    durations.record(root, &recorded);
    if let Some(error) = failure {
        return Err(error);
    }
    // As under the stock runner: a finished shard filtered out every suite
    // it did not report; a dead shard's unreported suites rerun stock.
    let mut filtered = Vec::new();
    let mut leftover = Vec::new();
    for &index in indices.iter().filter(|index| !settled.contains(index)) {
        if finished[shard_of[plan.suites[index].abs.as_path()]] {
            filtered.push(index);
        } else {
            leftover.push(index);
        }
    }
    Ok((leftover, filtered))
}

/// The span between a block's first and last `time` stamp.
fn block_duration(events: &[Json]) -> Option<u64> {
    let first = events.iter().find_map(|event| event.u64_at(&["time"]))?;
    let last = events
        .iter()
        .rev()
        .find_map(|event| event.u64_at(&["time"]))?;
    Some(last.saturating_sub(first))
}

/// Run `indices` under the stock runner (one leased invocation, the
/// runner's own concurrency). Blocks reach `on_block` as their suites
/// settle; returns, for each suite the runner never reported, its final
/// events: none when the run finished (the runner filtered the suite
/// out), else the load-failure block the stock runner prints for a
/// crashed suite.
fn run_stock(
    plan: &Plan,
    indices: &[usize],
    index_of: &FxHashMap<&Path, usize>,
    on_block: &mut dyn FnMut(usize, SuiteBlock) -> io::Result<()>,
) -> io::Result<(Vec<(usize, Vec<Json>)>, Vec<Json>, bool)> {
    let root = &plan.root;
    let deadline = Instant::now() + idle_timeout();
    let (lease, workers) = dartq_test::lease_run(
        plan.workers.min(indices.len()).max(1),
        crate::memory_max_percent(
            dartq_commands::config::discover(root)
                .ok()
                .flatten()
                .as_ref(),
        ),
        deadline,
    )?;
    let (sender, receiver) = std::sync::mpsc::channel::<dartq_test::Streamed>();
    let cfg = ExecConfig {
        dart_bin: plan.dart.clone(),
        arg0: plan.arg0(),
        cwd: root.clone(),
        extra_args: std::iter::once(format!("--concurrency={workers}"))
            .chain(plan.inv.pass.iter().cloned())
            .collect(),
        timeout: Some(idle_timeout()),
        sink: Some(sender),
        ready: None,
    };
    let paths: Vec<PathBuf> = indices
        .iter()
        .map(|&index| PathBuf::from(&plan.suites[index].spelling))
        .collect();
    let mut settled: FxHashSet<usize> = FxHashSet::default();
    let mut failure: Option<io::Error> = None;
    let mut ran: Option<Result<dartq_test::Execution, dartq_test::ExecError>> = None;
    std::thread::scope(|scope| {
        // `cfg` moves into the runner thread: its sender must drop with the
        // run, or the receive loop below would wait forever.
        let paths = &paths;
        let handle = scope.spawn(move || dartq_test::execute(paths, &cfg));
        for streamed in &receiver {
            // A raw line of no suite in flight prints where the runner
            // wrote it; every other item is a settled suite's block.
            let dartq_test::Streamed::Settled(Settled { block, .. }) = streamed else {
                if let dartq_test::Streamed::Line(line) = streamed {
                    println!("{line}");
                }
                continue;
            };
            if failure.is_some() {
                continue;
            }
            let Some(index) = suite_index(&block, root, index_of) else {
                continue;
            };
            settled.insert(index);
            if let Err(error) = on_block(index, block) {
                failure = Some(error);
            }
        }
        ran = handle.join().ok();
    });
    drop(lease);
    if let Some(error) = failure {
        return Err(error);
    }
    let mut events = Vec::new();
    let mut spoke = false;
    let finished = matches!(&ran, Some(Ok(execution)) if execution.complete);
    match ran {
        Some(Ok(execution)) => {
            // Runner-level output goes where the runner wrote it: events
            // into the report, raw lines to stdout, stderr to stderr.
            for loose in execution.loose {
                match loose {
                    dartq_test::Loose::Event(event) => events.push(event),
                    dartq_test::Loose::Line(line) => println!("{line}"),
                }
            }
            eprint!("{}", execution.stderr);
            spoke = !execution.stderr.is_empty();
        }
        Some(Err(error)) => eprintln!("dartq test: the test runner failed: {error}"),
        None => eprintln!("dartq test: the test runner thread panicked"),
    }
    // A run that reached `done` reported every suite it loaded: a suite it
    // never reported was filtered out by the runner (suite-level tags, a
    // `@TestOn` that excludes this platform) and reports nothing. A run
    // that died before `done` lost its unreported suites.
    let lost = indices
        .iter()
        .copied()
        .filter(|index| !settled.contains(index))
        .map(|index| {
            (
                index,
                if finished {
                    Vec::new()
                } else {
                    lost_suite(&plan.suites[index].spelling)
                },
            )
        })
        .collect();
    Ok((lost, events, spoke))
}

/// The block for a suite whose runner died before reporting it: a failed
/// load, which is what `dart test` reports for a suite it could not run.
fn lost_suite(spelling: &str) -> Vec<Json> {
    let line = |text: String| dartq_test::event::parse(&text).expect("a well-formed event");
    let path = serde_json::to_string(spelling).expect("a string serializes");
    let name = serde_json::to_string(&format!("loading {spelling}")).expect("a string serializes");
    let error = serde_json::to_string(&format!(
        "Failed to load \"{spelling}\": the test runner exited before the suite reported"
    ))
    .expect("a string serializes");
    vec![
        line(format!(r#"{{"suite":{{"id":0,"platform":"vm","path":{path}}},"type":"suite","time":0}}"#)),
        line(format!(
            r#"{{"test":{{"id":1,"name":{name},"suiteID":0,"groupIDs":[],"metadata":{{"skip":false,"skipReason":null}},"line":null,"column":null,"url":null}},"type":"testStart","time":0}}"#
        )),
        line(format!(r#"{{"testID":1,"error":{error},"stackTrace":"","isFailure":false,"type":"error","time":0}}"#)),
        line(r#"{"testID":1,"result":"error","skipped":false,"hidden":false,"type":"testDone","time":0}"#.to_owned()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn args(line: &[&str]) -> Vec<String> {
        line.iter().map(|arg| (*arg).to_owned()).collect()
    }

    /// The runner's grammar: options anywhere, `=` or separate values,
    /// short options, `--no-` negation, `--` ending options; dartq's own
    /// options are recognized and kept from the runner.
    #[test]
    fn grammar_matches_the_runner() {
        let inv = parse(
            &args(&[
                "test/a_test.dart",
                "-r",
                "expanded",
                "-j4",
                "--name=foo",
                "-N",
                "bar baz",
                "--no-color",
                "--chain-stack-traces",
                "--",
                "-weird_test.dart",
            ]),
            false,
        )
        .expect("parse");
        assert_eq!(inv.paths, ["test/a_test.dart", "-weird_test.dart"]);
        assert_eq!(inv.reporter, Some(Kind::Expanded));
        assert_eq!(inv.concurrency, Some(4));
        assert_eq!(inv.names, ["foo"]);
        assert_eq!(inv.plain_names, ["bar baz"]);
        assert_eq!(inv.color, Some(false));
        assert!(inv.chain_stack_traces);
        assert_eq!(
            inv.pass,
            ["--name=foo", "--plain-name=bar baz", "--chain-stack-traces"]
        );
        assert!(!inv.delegate);

        let inv = parse(
            &args(&[
                "-t",
                "slow",
                "--exclude-tags=flaky",
                "--timeout",
                "2x",
                "--total-shards=3",
                "--shard-index=1",
                "--file-reporter",
                "json:out/r.json",
            ]),
            false,
        )
        .expect("parse");
        assert_eq!(
            inv.pass,
            [
                "--tags=slow",
                "--exclude-tags=flaky",
                "--timeout=2x",
                "--total-shards=3",
                "--shard-index=1"
            ]
        );
        assert_eq!(
            inv.file_reporter,
            Some((Kind::Json, PathBuf::from("out/r.json")))
        );

        let inv = parse(&args(&["--impacted", "--no-cache", "--stats"]), false).expect("parse");
        assert_eq!(inv.impacted.as_deref(), Some("HEAD"));
        assert!(inv.no_cache && inv.stats);
        assert_eq!(
            parse(&args(&["--impacted=main"]), false)
                .expect("parse")
                .impacted
                .as_deref(),
            Some("main")
        );
        assert_eq!(
            runner_args(&args(&[
                "-r",
                "json",
                "--no-cache",
                "--impacted=main",
                "--",
                "--stats"
            ])),
            ["-r", "json", "--", "--stats"]
        );

        // Only the runner reproduces these: delegated.
        for line in [
            &["--help"][..],
            &["-h"],
            &["--version"],
            &["--debug"],
            &["--coverage=cov"],
            &["--fail-fast"],
            &["-p", "chrome"],
            &["--test-randomize-ordering-seed=1"],
            &["-j", "0"],
            &["--pause-after-load"],
        ] {
            assert!(
                parse(&args(line), false).expect("parse").delegate,
                "{line:?}"
            );
        }
        assert!(
            !parse(&args(&["--no-fail-fast", "-p", "vm"]), false)
                .expect("parse")
                .delegate
        );
        // Lines the runner rejects are its to report.
        for line in [
            &["--bogus"][..],
            &["-r", "nope"],
            &["-r"],
            &["--color=yes"],
            &["-j", "x"],
            &["--file-reporter", "json"],
            &["--no-name"],
        ] {
            assert!(parse(&args(line), false).is_err(), "{line:?}");
        }
    }

    /// `--no-queue` is off by default — a plain run takes a job slot —
    /// is set by the flag in both grammars, and never reaches the runner.
    #[test]
    fn no_queue_flag_skips_the_queue_and_defaults_off() {
        assert!(
            !parse(&args(&["test/a_test.dart"]), false)
                .expect("parse")
                .no_queue,
            "the default run joins the queue"
        );
        assert!(
            parse(&args(&["--no-queue", "test/a_test.dart"]), false)
                .expect("parse")
                .no_queue
        );
        assert!(
            parse(&args(&["--flutter", "--no-queue"]), true)
                .expect("parse")
                .no_queue,
            "the flutter grammar knows the flag too"
        );
        assert_eq!(
            runner_args(&args(&["--no-queue", "-r", "json", "--", "--no-queue"])),
            ["-r", "json", "--", "--no-queue"],
            "dropped as an option, kept as a positional"
        );
    }

    /// A delegation after `--impacted` bounded the run hands the runner the
    /// bounded suites in place of the typed selection: positionals and a
    /// `--` with what follows it give way, options keep their values (one
    /// spelled like a positional), and dartq's own options stay dartq's.
    #[test]
    fn bounded_delegation_hands_over_the_selected_suites() {
        let line = args(&[
            "test",
            "--impacted",
            "-N",
            "test",
            "-r",
            "json",
            "--",
            "-weird_test.dart",
        ]);
        let inv = parse(&line, false).expect("parse");
        assert_eq!(inv.paths, ["test", "-weird_test.dart"]);
        let bounded = with_selection(&line, &inv, ["test/a_test.dart".to_owned()]);
        assert_eq!(
            runner_args(&bounded),
            ["-N", "test", "-r", "json", "--", "test/a_test.dart"]
        );

        let line = args(&["--flutter", "--impacted=main", "test", "--no-pub"]);
        let inv = parse(&line, true).expect("parse");
        let suites = ["/p/test/a_test.dart", "/p/test/b_test.dart"].map(str::to_owned);
        assert_eq!(
            runner_args(&with_selection(&line, &inv, suites)),
            [
                "--no-pub",
                "--",
                "/p/test/a_test.dart",
                "/p/test/b_test.dart"
            ]
        );
    }

    /// `--impacted` assembles against `$DART_SDK` when it is set, else the
    /// SDK of the toolchain the run executes: a Flutter SDK's bundled Dart
    /// SDK behind its `bin/dart` script, a Dart SDK's own root behind its VM.
    #[test]
    fn impact_sdk_falls_back_to_the_toolchain() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().canonicalize().expect("canonical");
        let flutter = root.join("flutter");
        fs::create_dir_all(flutter.join("bin/cache/dart-sdk/bin")).expect("flutter sdk");
        fs::write(flutter.join("bin/dart"), "").expect("dart script");
        fs::write(flutter.join("bin/cache/dart-sdk/bin/dart"), "").expect("bundled vm");
        let dart_sdk = root.join("dart-sdk");
        fs::create_dir_all(dart_sdk.join("bin")).expect("dart sdk");
        fs::write(dart_sdk.join("bin/dart"), "").expect("vm");
        let sdk_of = |dart: &Path| impact_sdk(None, Some(vm_executable(dart).as_path()));
        assert_eq!(
            sdk_of(&flutter.join("bin/dart")),
            Some(flutter.join("bin/cache/dart-sdk"))
        );
        assert_eq!(sdk_of(&dart_sdk.join("bin/dart")), Some(dart_sdk.clone()));
        assert_eq!(
            impact_sdk(
                Some(OsString::from("/env/sdk")),
                Some(dart_sdk.join("bin/dart").as_path()),
            ),
            Some(PathBuf::from("/env/sdk"))
        );
        assert_eq!(impact_sdk(None, None), None);
    }

    /// Selections are keyed as URI paths: dot segments removed, a
    /// leading `..` kept, URI syntax refused.
    #[test]
    fn spellings_match_the_runner() {
        assert_eq!(spell("test").as_deref(), Some("test"));
        assert_eq!(spell("./test").as_deref(), Some("test"));
        assert_eq!(spell("test/./sub").as_deref(), Some("test/sub"));
        assert_eq!(
            spell("test/sub/../sub/b_test.dart").as_deref(),
            Some("test/sub/b_test.dart")
        );
        assert_eq!(spell("test/").as_deref(), Some("test/"));
        assert_eq!(spell("../other/test").as_deref(), Some("../other/test"));
        assert_eq!(
            spell("/abs/./x_test.dart").as_deref(),
            Some("/abs/x_test.dart")
        );
        assert_eq!(spell("test//sub").as_deref(), Some("test//sub"));
        assert_eq!(spell("a_test.dart?name=x"), None);
        assert_eq!(spell("a%20b_test.dart"), None);
    }

    /// The `--stats` refusal histogram: `count label` entries, most
    /// frequent first (ties alphabetical), empty when nothing refused —
    /// the line wraps it in parentheses only when non-empty.
    #[test]
    fn refusal_summary_is_stable() {
        use dartq_test::Refusal;
        assert_eq!(refusal_summary(&[]), "");
        assert_eq!(refusal_summary(&[None, None]), "");
        let refusals = [
            Some(Refusal::Nondeterministic),
            Some(Refusal::AbsoluteDirectory),
            Some(Refusal::Nondeterministic),
            None,
            Some(Refusal::AbsoluteDirectory),
            Some(Refusal::Nondeterministic),
            Some(Refusal::EnvOpaque),
        ];
        assert_eq!(
            refusal_summary(&refusals),
            "3 nondeterministic, 2 absolute-directory, 1 environment"
        );
        // Equal counts sort by label; keyed and refused suites mix freely.
        let tied = [Some(Refusal::Untrusted), Some(Refusal::NoCache)];
        assert_eq!(refusal_summary(&tied), "1 no-cache, 1 untrusted");
    }

    /// `--stats=verbose` is the only valued form `--stats` takes; any
    /// other value is a usage error `run` reports itself, and a `--stats=`
    /// after `--` belongs to the runner.
    #[test]
    fn stats_verbose_is_the_only_valued_form() {
        let plain = parse(&args(&["--stats"]), false).expect("parse");
        assert!(plain.stats && !plain.stats_verbose);
        let verbose = parse(&args(&["--stats=verbose"]), false).expect("parse");
        assert!(verbose.stats && verbose.stats_verbose);
        let flutter_verbose = parse(&args(&["--flutter", "--stats=verbose"]), true).expect("parse");
        assert!(flutter_verbose.stats && flutter_verbose.stats_verbose);
        assert!(parse(&args(&["--stats=bogus"]), false).is_err());
        assert!(parse(&args(&["--stats="]), false).is_err());
        assert_eq!(stats_value_error(&args(&["--stats=bogus"])), Some("bogus"));
        assert_eq!(stats_value_error(&args(&["--stats=verbose"])), None);
        assert_eq!(stats_value_error(&args(&["--stats"])), None);
        // After `--` the option is the runner's own argument.
        assert_eq!(stats_value_error(&args(&["--", "--stats=x"])), None);
        // A delegated run never hands `--stats=<value>` to the runner.
        assert_eq!(
            runner_args(&args(&["-r", "json", "--stats=verbose", "--", "--stats=x"])),
            ["-r", "json", "--", "--stats=x"]
        );
    }

    /// The verbose block names every suite's verdict and, for a refused
    /// suite, the closure file and reads that decided it; the trigger
    /// summary ranks what refused the most suites.
    #[test]
    fn stats_verbose_names_the_trigger() {
        use dartq_test::{Refusal, RefusalDetail};
        let root = Path::new("/pkg");
        let suites = [
            (
                "test/a_test.dart".to_owned(),
                PathBuf::from("/pkg/test/a_test.dart"),
            ),
            (
                "test/b_test.dart".to_owned(),
                PathBuf::from("/pkg/test/b_test.dart"),
            ),
            (
                "test/c_test.dart".to_owned(),
                PathBuf::from("/pkg/test/c_test.dart"),
            ),
            (
                "test/d_test.dart".to_owned(),
                PathBuf::from("/pkg/test/d_test.dart"),
            ),
        ];
        let verdicts = [
            Some(SuiteVerdict::Cached),
            Some(SuiteVerdict::Grouped),
            Some(SuiteVerdict::Stock),
            Some(SuiteVerdict::Stock),
        ];
        let details = [
            None,
            // The deciding file is a dependency's: it prints, relative
            // when inside the root.
            Some(RefusalDetail {
                refusal: Refusal::Nondeterministic,
                file: Some(PathBuf::from("/pkg/lib/client.dart")),
                triggers: vec![
                    "Process.run".to_owned(),
                    "import package:http/http.dart".to_owned(),
                ],
                line: None,
                chain: Vec::new(),
            }),
            // The deciding file is the suite itself: it is not repeated.
            Some(RefusalDetail {
                refusal: Refusal::Nondeterministic,
                file: Some(PathBuf::from("/pkg/test/c_test.dart")),
                triggers: vec!["DateTime.now".to_owned()],
                line: None,
                chain: Vec::new(),
            }),
            None,
        ];
        let text = stats_verbose_text(&suites, &verdicts, &details, root);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "test/a_test.dart → cached");
        // A refusal names its kind, the deciding file and the reads.
        assert_eq!(
            lines[1],
            "test/b_test.dart → uncertain: nondeterministic — lib/client.dart; Process.run; import package:http/http.dart"
        );
        // The suite's own file is not repeated as evidence.
        assert_eq!(
            lines[2],
            "test/c_test.dart → uncertain: nondeterministic — DateTime.now"
        );
        assert_eq!(lines[3], "test/d_test.dart → stock");
        // The trigger summary counts every trigger a refused suite
        // carries, most frequent first.
        assert_eq!(lines[4], "top triggers:");
        assert_eq!(lines[5], "  1 DateTime.now");
        assert_eq!(lines[6], "  1 Process.run");
        assert_eq!(lines[7], "  1 import package:http/http.dart");
    }

    /// `flutter test`'s own grammar: the tool's shaping options pass,
    /// dartq's `--no-pub`/`--machine` are recognized, `-j` follows the
    /// tool's lenient `int.tryParse`, and only the tester platform runs
    /// here.
    #[test]
    fn flutter_grammar_matches_the_tool() {
        let inv = parse(
            &args(&[
                "--flutter",
                "--no-pub",
                "--machine",
                "-j",
                "4",
                "--dart-define=A=1",
                "--update-goldens",
                "test/widget_test.dart",
            ]),
            true,
        )
        .expect("parse");
        assert!(inv.flutter && inv.no_pub && inv.machine && !inv.delegate);
        assert_eq!(inv.concurrency, Some(4));
        assert_eq!(inv.pass, ["--dart-define=A=1", "--update-goldens"]);
        assert!(inv.no_cache, "a run that writes goldens never caches");
        assert_eq!(inv.paths, ["test/widget_test.dart"]);

        // The tester platform runs here (the tool's default, so it is not
        // re-passed); anything else is the tool's.
        let tester = parse(&args(&["--flutter", "--platform", "tester"]), true).expect("parse");
        assert!(!tester.delegate && tester.pass.is_empty());
        assert!(
            parse(&args(&["--flutter", "--platform", "chrome"]), true)
                .expect("parse")
                .delegate
        );

        // The tool's own lenient parse: junk leaves the default and the
        // run stays dartq's.
        let junk = parse(&args(&["--flutter", "-j", "x"]), true).expect("parse");
        assert!(!junk.delegate && junk.concurrency.is_none());

        // Tag options accumulate; debugging, verbose logging and coverage
        // delegate.
        let tags = parse(
            &args(&["--flutter", "-t", "slow", "--exclude-tags=flaky"]),
            true,
        )
        .expect("parse");
        assert_eq!(tags.include_tags, ["slow"]);
        assert_eq!(tags.exclude_tags, ["flaky"]);
        for line in [
            &["--flutter", "--verbose"][..],
            &["--flutter", "-v"],
            &["--flutter", "--start-paused"],
            &["--flutter", "--coverage"],
        ] {
            assert!(
                parse(&args(line), true).expect("parse").delegate,
                "{line:?}"
            );
        }
        // After `--` the options ended: `--flutter` is a selection.
        let after = parse(&args(&["--", "--flutter"]), false).expect("parse");
        assert!(!after.flutter && after.paths == ["--flutter"]);
    }

    /// A `flutter_test` dev dependency routes a plain line to the flutter
    /// grammar and announces the route with exactly one stderr line.
    #[test]
    fn routes_a_flutter_test_package_to_the_flutter_grammar() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        fs::write(
            root.join("pubspec.yaml"),
            "name: p\nenvironment:\n  sdk: ^3.5.0\ndev_dependencies:\n  flutter_test:\n    sdk: flutter\n",
        )
        .expect("write");
        assert!(flutter_test_package(root));
        assert_eq!(flutter_route(&args(&[]), root), Some(FlutterRoute::Pubspec));
        // The grammar the route chooses: an option only the tool's table
        // knows parses, and the invocation is the flutter one.
        let inv = parse(&args(&["--machine"]), true).expect("parse");
        assert!(inv.flutter && inv.machine);
        assert_eq!(
            FLUTTER_ROUTE_LINE,
            "dartq test: flutter_test is a dev dependency — running as `dartq test --flutter`"
        );
    }

    /// A bare `dependencies.flutter` is not the signal: such a package can
    /// still run pure `dart test` suites, so the dart grammar stays.
    #[test]
    fn a_flutter_dependency_alone_keeps_the_dart_grammar() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        fs::write(
            root.join("pubspec.yaml"),
            "name: p\ndependencies:\n  flutter:\n    sdk: flutter\ndev_dependencies:\n  test: ^1.0.0\n",
        )
        .expect("write");
        assert!(!flutter_test_package(root));
        assert_eq!(flutter_route(&args(&[]), root), None);
        // The dart grammar: `--machine` is not a `dart test` option.
        assert!(parse(&args(&["--machine"]), false).is_err());
    }

    /// `--flutter` on a `flutter_test` package is the flag's own route: the
    /// flutter grammar, and no advisory line (the pubspec never routed it).
    #[test]
    fn explicit_flutter_flag_prints_no_advisory() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        fs::write(
            root.join("pubspec.yaml"),
            "name: p\ndev_dependencies:\n  flutter_test:\n    sdk: flutter\n",
        )
        .expect("write");
        assert_eq!(
            flutter_route(&args(&["--flutter"]), root),
            Some(FlutterRoute::Flag)
        );
        let inv = parse(&args(&["--flutter"]), true).expect("parse");
        assert!(inv.flutter);
    }

    /// The runner's `NoTestsFoundException` message: name patterns first,
    /// then the tag selectors, else the plain sentence.
    #[test]
    fn no_tests_message_matches_the_runner() {
        let own = |values: &[&str]| {
            values
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>()
        };
        let inv = Invocation {
            names: own(&["a"]),
            ..Invocation::default()
        };
        assert_eq!(
            no_tests_message(&inv),
            "No tests match regular expression \"a\"."
        );
        let inv = Invocation {
            names: own(&["a", "b"]),
            ..Invocation::default()
        };
        assert_eq!(
            no_tests_message(&inv),
            "No tests match regular expression \"a\" and regular expression \"b\"."
        );
        let inv = Invocation {
            names: own(&["a", "b", "c"]),
            ..Invocation::default()
        };
        assert_eq!(
            no_tests_message(&inv),
            "No tests match regular expression \"a\", regular expression \"b\", and regular expression \"c\"."
        );
        let inv = Invocation {
            plain_names: own(&["x y"]),
            ..Invocation::default()
        };
        assert_eq!(no_tests_message(&inv), "No tests match \"x y\".");
        let inv = Invocation {
            include_tags: own(&["s", "t,u"]),
            exclude_tags: own(&["v"]),
            ..Invocation::default()
        };
        assert_eq!(
            no_tests_message(&inv),
            "No tests match the requested tag selectors:\n  include: \"s && t && u\"\n  exclude: \"v\""
        );
        assert_eq!(
            no_tests_message(&Invocation::default()),
            "No tests were found."
        );
    }

    /// The rerun hint names the VM the `dart` entry point launches: a
    /// Flutter SDK's shim names the VM in its cache, a Dart SDK's `dart`
    /// is the VM itself.
    #[test]
    fn rerun_hints_name_the_underlying_vm() {
        let tmp = tempfile::tempdir().expect("tmp");
        let shim = tmp.path().join("sdk/bin/dart");
        std::fs::create_dir_all(shim.parent().expect("parent")).expect("dir");
        std::fs::write(&shim, "shim").expect("write");
        let vm = tmp.path().join("sdk/bin/cache/dart-sdk/bin/dart");
        std::fs::create_dir_all(vm.parent().expect("parent")).expect("dir");
        std::fs::write(&vm, "vm").expect("write");
        assert_eq!(vm_executable(&shim), vm.canonicalize().expect("canon"));
        let plain = tmp.path().join("dart");
        std::fs::write(&plain, "vm").expect("write");
        assert_eq!(vm_executable(&plain), plain.canonicalize().expect("canon"));
    }

    /// A skipped test that errored counts as failed: errors outrank skips.
    #[test]
    fn an_errored_skip_fails() {
        let event = |line: &str| dartq_test::event::parse(line).expect("event");
        let rows = vec![
            event(r#"{"suite":{"id":0,"path":"test/a_test.dart"},"type":"suite","time":0}"#),
            event(
                r#"{"test":{"id":1,"name":"t","suiteID":0,"groupIDs":[],"metadata":{"skip":true}},"type":"testStart","time":0}"#,
            ),
            event(
                r#"{"testID":1,"error":"boom","stackTrace":"","isFailure":false,"type":"error","time":1}"#,
            ),
            event(
                r#"{"testID":1,"result":"success","skipped":true,"hidden":false,"type":"testDone","time":1}"#,
            ),
        ];
        let t = tally(&rows);
        assert!(!t.green && t.failed == 1 && t.skipped == 0 && t.passed == 0);
    }

    /// Discovery walks hidden and `build` directories and links, as the
    /// runner's `listSync(recursive: true)` does; a file reached twice or a
    /// missing selection is the runner's to report.
    #[test]
    fn discovery_matches_the_runner() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().canonicalize().expect("canon");
        for rel in [
            "test/a_test.dart",
            "test/.hidden/b_test.dart",
            "test/build/c_test.dart",
            "test/helper.dart",
            "test/sub/d_test.dart",
        ] {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(path, "void main() {}\n").expect("write");
        }
        let names = |suites: Vec<Suite>| {
            let mut names: Vec<String> = suites.into_iter().map(|suite| suite.spelling).collect();
            names.sort();
            names
        };
        let all = discover(&root, &["test".to_owned()], None).expect("discover");
        assert_eq!(
            names(all),
            [
                "test/.hidden/b_test.dart",
                "test/a_test.dart",
                "test/build/c_test.dart",
                "test/sub/d_test.dart"
            ]
        );
        let narrowed = discover(
            &root,
            &["./test/sub".to_owned(), "test/a_test.dart".to_owned()],
            None,
        )
        .expect("discover");
        assert_eq!(
            narrowed
                .iter()
                .map(|suite| suite.spelling.as_str())
                .collect::<Vec<_>>(),
            ["test/sub/d_test.dart", "test/a_test.dart"],
            "selection order"
        );
        let globbed = discover(&root, &["test".to_owned()], Some("*.dart")).expect("discover");
        assert_eq!(globbed.len(), 5);
        assert!(discover(&root, &["test/missing_test.dart".to_owned()], None).is_none());
        assert!(
            discover(
                &root,
                &["test".to_owned(), "test/a_test.dart".to_owned()],
                None
            )
            .is_none(),
            "reached twice"
        );
    }

    /// `dart_test.yaml`: selection keys are read; keys whose effect only
    /// the runner reproduces delegate the run.
    #[test]
    fn file_config_reads_selection_keys() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        assert!(file_config(root).expect("absent").paths.is_none());
        fs::write(root.join("dart_test.yaml"), "paths: [test/unit]\nfilename: \"*_spec.dart\"\nconcurrency: 3\ntags:\n  slow: {timeout: 2x}\n").expect("write");
        let config = file_config(root).expect("config");
        assert_eq!(config.paths, Some(vec!["test/unit".to_owned()]));
        assert_eq!(config.filename.as_deref(), Some("*_spec.dart"));
        assert_eq!(config.concurrency, Some(3));
        fs::write(root.join("dart_test.yaml"), "reporter: expanded\n").expect("write");
        assert!(file_config(root).is_err());
        fs::write(root.join("dart_test.yaml"), "presets: {ci: {}}\n").expect("write");
        assert!(file_config(root).is_err());
        // A retry, wherever the file configures one.
        for retry in [
            "retry: 2\n",
            "tags:\n  flaky:\n    retry: 2\n",
            "on_os:\n  macos:\n    retry: 1\n",
        ] {
            fs::write(root.join("dart_test.yaml"), retry).expect("write");
            assert!(file_config(root).is_err(), "{retry}");
        }
    }

    /// Only a verified `test_core` runs on the engine; any other — or none
    /// — is the stock runner's, with the version named.
    #[test]
    fn unverified_test_cores_delegate() {
        assert_eq!(verified_core(Some("0.6.22")), Ok(TestCore::LATEST));
        assert_eq!(
            verified_core(Some("0.6.23")),
            Err("test_core 0.6.23 is not verified (0.6.17–0.6.22 are)".to_owned())
        );
        assert_eq!(verified_core(None), Err("no test_core resolved".to_owned()));
        // An explicit reporter wins over the environment, and a release
        // before 0.6.20 never reads it.
        assert_eq!(
            env_reporter(TestCore::LATEST, Some(Kind::Json)),
            Ok(Some(Kind::Json))
        );
        assert_eq!(env_reporter(TestCore::at(19), None), Ok(None));
    }

    /// The rerun hint spells `dart` for the VM `PATH` finds (directly or
    /// through a link), and a path for a VM named by path or one a
    /// Flutter SDK's `bin/dart` script runs.
    #[cfg(unix)]
    #[test]
    fn the_rerun_hint_spells_the_vm_as_dart_test_would() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().canonicalize().expect("canonical");
        let vm = root.join("dart-sdk/bin/dart");
        let flutter = root.join("flutter/bin/dart");
        let bundled = root.join("flutter/bin/cache/dart-sdk/bin/dart");
        let link = root.join("links/dart");
        for file in [&vm, &flutter, &bundled] {
            std::fs::create_dir_all(file.parent().expect("parent")).expect("dir");
            std::fs::write(file, "").expect("write");
        }
        std::fs::create_dir_all(link.parent().expect("parent")).expect("dir");
        std::os::unix::fs::symlink(&vm, &link).expect("link");

        assert_eq!(vm_spelling(&vm, Some(&vm)), Path::new("dart"));
        assert_eq!(vm_spelling(&link, Some(&link)), Path::new("dart"));
        assert_eq!(vm_spelling(&vm, Some(&link)), Path::new("dart"));
        assert_eq!(vm_spelling(&vm, None), vm);
        assert_eq!(vm_spelling(&vm, Some(&bundled)), vm);
        assert_eq!(vm_spelling(&flutter, Some(&flutter)), bundled);
    }

    /// A suite file spelling a retry sends the run to the runner, named.
    #[test]
    fn retrying_suites_delegate() {
        let tmp = tempfile::tempdir().expect("tmp");
        let plain = tmp.path().join("a_test.dart");
        let retried = tmp.path().join("b_test.dart");
        std::fs::write(&plain, "void main() {}\n").expect("write");
        std::fs::write(&retried, "void main() { test('t', () {}, retry: 1); }\n").expect("write");
        assert_eq!(retry_reason(None, tmp.path(), &[plain.clone()]), None);
        assert_eq!(
            retry_reason(None, tmp.path(), &[plain, retried]),
            Some("b_test.dart configures test retries".to_owned())
        );
    }

    /// A delegation names the runner it hands the run to and the reason on
    /// one line.
    #[test]
    fn delegations_name_the_runner_and_reason() {
        assert_eq!(
            delegation_line(false, "no pubspec.yaml here"),
            "dartq: delegating to dart test — no pubspec.yaml here"
        );
        assert_eq!(
            delegation_line(true, "no flutter on PATH"),
            "dartq: delegating to flutter test — no flutter on PATH"
        );
    }

    /// State delegations name the missing precondition, in the gate's own
    /// order: the pubspec, the resolved package configuration, the global
    /// test configuration.
    #[test]
    fn state_reasons_name_the_missing_precondition() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        assert_eq!(
            state_reason(root, false).as_deref(),
            Some("no pubspec.yaml here")
        );
        fs::write(root.join("pubspec.yaml"), "name: p\n").expect("write");
        let reason = state_reason(root, false).expect("stale");
        assert!(reason.contains("package_config.json"), "{reason}");
        assert!(reason.contains("run dart pub get"), "{reason}");
        fs::create_dir_all(root.join(".dart_tool")).expect("dir");
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[]}"#,
        )
        .expect("write");
        assert_eq!(
            state_reason(root, false),
            None,
            "a resolved, config-less package runs here"
        );
        assert_eq!(
            state_reason(root, true).as_deref(),
            Some("global dart_test config present")
        );
    }

    /// A suite is green only when nothing errored, the load included, and
    /// it is complete only when every started test finished.
    #[test]
    fn verdicts_follow_the_events() {
        let event = |line: &str| dartq_test::event::parse(line).expect("event");
        let ok = vec![
            event(r#"{"suite":{"id":0,"path":"test/a_test.dart"},"type":"suite","time":0}"#),
            event(
                r#"{"test":{"id":1,"name":"loading test/a_test.dart","suiteID":0,"groupIDs":[]},"type":"testStart","time":0}"#,
            ),
            event(
                r#"{"testID":1,"result":"success","skipped":false,"hidden":true,"type":"testDone","time":1}"#,
            ),
            event(
                r#"{"test":{"id":3,"name":"t","suiteID":0,"groupIDs":[2]},"type":"testStart","time":1}"#,
            ),
            event(
                r#"{"testID":3,"result":"success","skipped":false,"hidden":false,"type":"testDone","time":2}"#,
            ),
        ];
        let t = tally(&ok);
        assert!(t.green && t.passed == 1 && t.failed == 0);
        let block = SuiteBlock {
            path: "test/a_test.dart".into(),
            events: ok.clone(),
            closed: true,
            clean: false,
            proven: false,
            narrow: false,
        };
        assert!(complete(&block));
        let cut = SuiteBlock {
            path: "test/a_test.dart".into(),
            events: ok[..4].to_vec(),
            closed: true,
            clean: false,
            proven: false,
            narrow: false,
        };
        assert!(!complete(&cut), "a started test never finished");
        let mut late = ok.clone();
        late.push(event(r#"{"testID":3,"error":"late","stackTrace":"","isFailure":false,"type":"error","time":3}"#));
        let t = tally(&late);
        assert!(
            !t.green && t.failed == 1 && t.passed == 0,
            "an error after success fails the test"
        );
        let lost = lost_suite("test/a_test.dart");
        assert_eq!(tally(&lost).failed, 1);
        // A test that started and never finished (a suite that called
        // `exit()` mid-test) keeps its outcome unknown: not counted, and
        // the run cannot succeed.
        let cut = tally(&ok[..4]);
        assert!(cut.incomplete, "a started test that never finished");
        assert!(cut.passed == 0 && cut.failed == 0, "it counts nowhere");
        assert!(!tally(&ok).incomplete, "a finished suite is complete");
    }

    /// The plain-run record (#4124): `execute` calls
    /// [`record_impacted_inputs`] after every executed run — impacted or
    /// not — so the first `--impacted` finds the ignored resolution
    /// inputs already stamped instead of answering "no record … yet" and
    /// running everything. The stamp is names-and-hashes only: it parses
    /// as one JSON object and stays a few hundred bytes however large the
    /// workspace.
    #[test]
    fn plain_run_records_the_impacted_inputs_stamp() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().canonicalize().expect("canonical root");
        fs::write(
            root.join("pubspec.yaml"),
            "name: p\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\n",
        )
        .expect("pubspec");
        fs::create_dir_all(root.join(".dart_tool")).expect("dart_tool");
        fs::write(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[{"name":"p","rootUri":"../","packageUri":"lib/","languageVersion":"3.5"}],"generator":"pub","generatorVersion":"3.13.1"}"#,
        )
        .expect("config");
        fs::write(
            root.join("pubspec.lock"),
            "packages: {}\nsdks:\n  dart: \">=3.5.0 <4.0.0\"\n",
        )
        .expect("lock");
        fs::create_dir_all(root.join("lib")).expect("lib");
        fs::write(root.join("lib/a.dart"), "class A {}\n").expect("lib");

        assert!(
            !root.join(".dart_tool/dartq/impacted-inputs.json").exists(),
            "no record before the run"
        );
        record_impacted_inputs(&root);
        let stamp = root.join(".dart_tool/dartq/impacted-inputs.json");
        let bytes = fs::read(&stamp).expect("the plain run wrote the record");
        let parsed: serde_json::Value =
            serde_json::from_slice(&bytes).expect("the record parses as JSON");
        assert!(
            parsed.is_object(),
            "the record is one path→hash object: {parsed}"
        );
        assert!(
            bytes.len() < 4096,
            "names and hashes only, never content: {} bytes",
            bytes.len()
        );
        // The recorded keys name the trio the selection diffs against —
        // present files hash, absent ones spell "absent".
        let map = parsed.as_object().expect("object");
        assert!(map.contains_key("pubspec.lock"), "{map:?}");
        assert!(
            map.contains_key(".dart_tool/package_config.json"),
            "{map:?}"
        );
        assert_eq!(
            map.get("pubspec_overrides.yaml").and_then(|v| v.as_str()),
            Some("absent"),
            "the absent overrides file is recorded, not skipped"
        );
    }
}
