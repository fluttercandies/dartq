//! `dartq test --flutter` — `flutter test`, faster.
//!
//! The command line is `flutter test`'s own (`commands/test.dart`), and the
//! output is what `flutter test` prints for it. Suites run under the stock
//! tool — every suite is compiled by its `frontend_server`, started in its
//! own `flutter_tester` and reported by its `package:test` engine, with the
//! tool's asset bundle, fonts, golden comparator and
//! `flutter_test_config.dart` wrapping — so a suite's verdict is the tool's
//! verdict. dartq decides which suites run and where:
//!
//! - **Result cache.** A suite whose import closure, `flutter_test_config`,
//!   bundled assets, golden files, resolution, toolchain (the Flutter SDK
//!   and engine stamps), arguments and environment hash to the key of an
//!   earlier green run replays that run's events (see `dartq_test::cache`).
//! - **Grouped pass.** The suites still to run are compiled in shared
//!   chunks and run as spawned engines of reused `flutter_tester`
//!   processes under the stock runner (see `dartq_test::flutter`). A suite
//!   that ends green with nothing printed outside the protocol is final;
//!   every other suite reruns in the shards below, which report it.
//! - **Shards.** The suites still to run are split across several `flutter
//!   test` processes, each leased from the host-wide memory pool: one tool
//!   compiles its suites through one serial `frontend_server`, so on a
//!   multi-core host the compiler, not the tests, bounds a large run.
//!   Shards are balanced on the suites' recorded durations (longest first).
//!   Each tool prepares the package's shared `build/` tree before it loads
//!   a suite, with no lock: shards start one after another, each once the
//!   one before it reported a suite, and the grouped pass starts once the
//!   last of them did. A package with build hooks runs one tool only —
//!   every tool reinstalls `build/native_assets` on every run, so a second
//!   one would rewrite the dylibs the first one's testers load.
//! - **Mostly native.** A run whose suites the cache mostly refuses would
//!   end up under the stock tool anyway; it runs as plain `flutter test`
//!   with the same arguments, before any probe, compile or lease.
//! - **Resolution once.** The tool resolves packages before every run;
//!   dartq runs that check once (the first shard) and the rest with
//!   `--no-pub`, so parallel shards never contend on `pubspec.lock`.
//!
//! The merged event stream is shaped like one `flutter test --reporter
//! json` run and rendered with the reporter asked for. Anything the tool
//! alone reproduces runs as plain `flutter test` with the same arguments:
//! debugging and coverage, integration tests, web, devices, a random test
//! order, `--fail-fast`, `--experimental-faster-testing`, and malformed
//! arguments.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::borrow::Cow;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};

use dartq_test::event::Json;
use dartq_test::report::{self, Kind, TestCore};
use dartq_test::{ExecConfig, Settled, SuiteBlock};

use super::{
    Invocation, NO_TESTS, Outputs, Sink, SuiteVerdict, Tally, complete, delegate_requested,
    delegate_with, flutter_bin, idle_timeout, impact_sdk, record_impacted_inputs,
    stats_verbose_text, tally, terminal_width, with_selection,
};
use crate::exit;

/// The tool's directory for widget-test suites run as integration tests:
/// those run on a device, which only the tool drives.
const INTEGRATION_TEST_DIR: &str = "integration_test";

/// One suite: the absolute path the tool reports it under.
struct Suite {
    abs: PathBuf,
}

/// Run `flutter test` for `args`.
pub(super) fn run(args: &[String], inv: Invocation) -> u8 {
    let root = match std::env::current_dir().and_then(|dir| dir.canonicalize()) {
        Ok(root) => root,
        Err(error) => {
            eprintln!("dartq: cannot resolve the current directory: {error}");
            return exit::INTERNAL_ERROR;
        }
    };
    let Some(flutter) = flutter_bin() else {
        return delegate_with(args, true, "no flutter on PATH");
    };
    // The tool's own preconditions (and their error text) are its to
    // report, as are setups only it can run.
    if inv.delegate {
        return delegate_requested(args, true, inv.stats, "tool-only options requested");
    }
    // Color is the tool's global option: its effect on the runner depends
    // on the tool's terminal, which only the tool reproduces.
    if inv.color.is_some() {
        return delegate_requested(args, true, inv.stats, "color option requested");
    }
    if let Some(reason) = state_reason(&root, super::global_config_exists()) {
        return delegate_with(args, true, &reason);
    }
    // The reporters reproduced are those of the `test_core` the tool pins;
    // an unverified one sends the run to the tool once nothing more
    // specific does.
    let core = super::verified_core(tool_test_core(&flutter).as_deref());
    let mut inv = inv;
    if let Ok(core) = core {
        match super::env_reporter(core, inv.reporter) {
            Ok(reporter) => inv.reporter = reporter,
            Err(()) => {
                return delegate_with(args, true, "unknown reporter in DART_TEST_REPORTER");
            }
        }
    }
    // `dart_test.yaml` is only the tool's own file when it holds keys only
    // the runner reproduces (a reporter, presets, platform definitions,
    // `pause_after_load`) — the dart path's `file_config` gate. `paths`,
    // `filename`, `concurrency` and `selects` are this runner's own
    // semantics: `paths` and `filename` select the suites to discover,
    // `concurrency` caps workers, `selects` delegates the run when the
    // runner must do the filtering itself.
    let config = match super::file_config(&root) {
        Ok(config) => config,
        Err(()) => return delegate_with(args, true, "dart_test.yaml present"),
    };
    // `selects` names tag/platform filtering the runner applies itself —
    // the run can proceed, but a JSON reporter that announces the suite
    // count before the runner filters must delegate.
    let json = inv.machine
        || inv.reporter == Some(Kind::Json)
        || matches!(inv.file_reporter, Some((Kind::Json, _)));
    if config.selects && json {
        return delegate_with(args, true, "dart_test.yaml selection config present");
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
    let Some(suites) = discover(&root, &selections) else {
        return delegate_with(args, true, "no test suites discovered");
    };
    // `filename` narrows the file-name pattern of discovered suites —
    // `dartq_pub::glob` is the same glob `package:test` evaluates the
    // pattern with.
    let mut suites = suites;
    if let Some(pattern) = &config.filename {
        match dartq_pub::glob::Glob::new(pattern) {
            Ok(glob) => suites.retain(|suite| {
                suite
                    .abs
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| glob.matches_path(name))
            }),
            Err(_) => return delegate_with(args, true, "dart_test.yaml filename pattern invalid"),
        }
        if suites.is_empty() {
            return delegate_with(args, true, "no test suites discovered");
        }
    }
    if suites
        .iter()
        .any(|suite| suite.abs.starts_with(root.join(INTEGRATION_TEST_DIR)))
    {
        return delegate_with(args, true, "integration_test suites present");
    }
    // Once `--impacted` bounds the run, a delegation hands the tool the
    // suites the changes reach, not the typed selection.
    let mut line = Cow::Borrowed(args);
    if let Some(base) = &inv.impacted {
        let sdk = impact_sdk(
            std::env::var_os("DART_SDK"),
            Some(flutter_dart(&flutter).as_path()),
        );
        match dartq_commands::impact::impacted_tests(&root, sdk.as_deref(), base) {
            Ok(reached) => {
                let reached: FxHashSet<PathBuf> =
                    reached.iter().map(|rel| root.join(rel)).collect();
                suites.retain(|suite| reached.contains(&suite.abs));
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
                    suites
                        .iter()
                        .map(|suite| suite.abs.to_string_lossy().into_owned()),
                ));
            }
            // The conservative fallback — the shared selection cannot bound
            // the change, so everything runs.
            Err(reason) => eprintln!("dartq test: {reason} — running everything"),
        }
    }
    // Suites the tool never loads (an excluded `@Tags`, a `@TestOn` the
    // tester platform fails) report nothing. The JSON reporter announces
    // the suite count before it knows, so a JSON run whose filtering is
    // uncertain belongs to the tool.
    let Some(filter) = dartq_test::select::TagFilter::new(&inv.include_tags, &inv.exclude_tags)
    else {
        return delegate_requested(&line, true, inv.stats, "invalid tag selector");
    };
    let files: Vec<PathBuf> = suites.iter().map(|suite| suite.abs.clone()).collect();
    let selections = dartq_test::select::select_all(&files, &filter);
    if json && selections.contains(&dartq_test::select::Selection::Unknown) {
        return delegate_requested(
            &line,
            true,
            inv.stats,
            "json reporter with an uncertain selection",
        );
    }
    let selected = suites.len();
    let mut selections = selections.into_iter();
    suites.retain(|_| selections.next() != Some(dartq_test::select::Selection::Dropped));
    let core = match core {
        Ok(core) => core,
        Err(reason) => return delegate_with(&line, true, &reason),
    };
    // The tool resolves packages before running unless they are up to date
    // (and prints what it did). A stale resolution is resolved here the
    // same way, through the tool's own `pub get`, before any suite runs,
    // so no shard ever resolves; one that fails is the tool's to report.
    if !inv.no_pub
        && let Some(reason) = stale_resolution(&root, &flutter)
        && !resolve(&flutter, &root)
    {
        return delegate_with(&line, true, reason);
    }
    let workers = inv.concurrency.or(config.concurrency).unwrap_or_else(|| {
        // This runner's default: three quarters of the cores, at least
        // one. The tool defaults to half the cores because each of its
        // concurrent suites costs a whole `flutter_tester` plus a fresh
        // whole-program compile; the grouped pass shares one compiler and
        // reuses testers (~0.3–0.65 GB each), and every run's real
        // concurrency is re-bounded by the host memory lease — so a higher
        // target is cheap. Past ~three quarters of the cores the resident
        // compiler, the runner VM and dartq's own replay parsing start
        // contending with the testers: measured on a 92-suite package
        // (10-core, 32 GB host, 79 grouped), per-suite aggregate work
        // inflates from ~60 s at 5 workers to ~120 s at 10 while wall
        // stops improving.
        std::thread::available_parallelism().map_or(1, |cores| (cores.get() * 3 / 4).max(1))
    });
    let plan = Plan {
        root,
        flutter,
        inv,
        suites,
        selected,
        workers,
        core,
    };
    let started = Instant::now();
    let (cache, keys) = open_cache(&plan);
    // A retried test's report needs its configured attempt count, which no
    // protocol event carries: only the tool can report it.
    let abs: Vec<PathBuf> = plan.suites.iter().map(|suite| suite.abs.clone()).collect();
    if let Some(reason) = super::retry_reason(cache.as_ref(), &plan.root, &abs) {
        return delegate_with(&line, true, &reason);
    }
    let cache = if plan.inv.no_cache { None } else { cache };
    // A run whose suites mostly refuse the cache ends up running them under
    // the stock tool anyway: the probe, placement, chunk compile and shard
    // leases are then pure overhead, so the tool runs the line as typed.
    // The prediction reads only the keys just computed from the persisted
    // stamp index; without a cache there is nothing to predict from.
    if let Some(mut cache) = cache {
        let keyed = keys.iter().filter(|key| key.is_some()).count();
        if dartq_test::group::predicts_native(keys.len(), keyed) {
            // The stamps this keying took let the next run key (and
            // predict) without rescanning the closure.
            if let Err(error) = cache.save() {
                eprintln!("dartq test: result cache not saved ({error})");
            }
            drop(cache);
            let code = delegate_requested(
                &line,
                true,
                plan.inv.stats,
                &format!(
                    "{keyed} of {} suites cacheable — the stock tool runs the rest",
                    keys.len()
                ),
            );
            // The tool ran the selection: as good a record as an executed
            // run's (see `finish`).
            record_impacted_inputs(&plan.root);
            return code;
        }
        return finish(&plan, execute(&plan, started, Some(cache), keys));
    }
    finish(&plan, execute(&plan, started, None, keys))
}

/// The exit code of an executed run, recording its resolution inputs.
fn finish(plan: &Plan, outcome: io::Result<u8>) -> u8 {
    match outcome {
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

/// Why the package's state sends the run to the tool, when it does: the
/// tool's own preconditions, named in the gate's own order. `global_config`
/// is `super::global_config_exists()`, passed in so the mapping stays pure.
fn state_reason(root: &Path, global_config: bool) -> Option<Cow<'static, str>> {
    if !root.join("pubspec.yaml").is_file() {
        return Some("no pubspec.yaml here".into());
    }
    let config = dartq_test::cache::package_config_path(root);
    if !config.is_file() {
        return Some(format!("no resolved {} — run flutter pub get", config.display()).into());
    }
    global_config.then(|| "global dart_test config present".into())
}

struct Plan {
    root: PathBuf,
    flutter: PathBuf,
    inv: Invocation,
    suites: Vec<Suite>,
    /// Suite files handed to the runner (before suite-level filtering).
    selected: usize,
    workers: usize,
    core: TestCore,
}

/// The `test_core` version the tool runs suites with: the one its own
/// package (`packages/flutter_tools`) resolves.
fn tool_test_core(flutter: &Path) -> Option<String> {
    let resolved = flutter.canonicalize().ok()?;
    let tools = resolved
        .parent()?
        .parent()?
        .join("packages")
        .join("flutter_tools");
    super::resolved_test_core(&tools)
}

/// The tool's suite list (`TestCommand.verifyThenRunCommand`): each
/// positional is a directory (every `*_test.dart` file beneath it, links
/// not followed, in listing order) or a file; with none, `test/`. Paths
/// are absolute and normalized, as the tool reports them. `None` when the
/// tool would report an error itself (no `test/` directory, no suites in
/// it) or a selection carries a query (`?name=`): the caller delegates.
fn discover(root: &Path, selections: &[String]) -> Option<Vec<Suite>> {
    let mut out: Vec<Suite> = Vec::new();
    let mut seen: FxHashSet<PathBuf> = FxHashSet::default();
    let mut push = |abs: PathBuf, out: &mut Vec<Suite>| {
        // The tool collects suites into a set of URIs.
        if seen.insert(abs.clone()) {
            out.push(Suite { abs });
        }
    };
    if selections.is_empty() {
        let dir = root.join("test");
        if !dir.is_dir() {
            return None;
        }
        let mut found = Vec::new();
        walk(&dir, &mut found).ok()?;
        if found.is_empty() {
            return None;
        }
        for abs in found {
            push(abs, &mut out);
        }
        return Some(out);
    }
    for selection in selections {
        if selection.contains(['?', '#', '%']) {
            return None;
        }
        let path = if Path::new(selection).is_absolute() {
            PathBuf::from(selection)
        } else {
            root.join(selection)
        };
        let path = dartq_source::normalize_lexical(&path);
        if path.is_dir() {
            let mut found = Vec::new();
            walk(&path, &mut found).ok()?;
            for abs in found {
                push(abs, &mut out);
            }
        } else {
            // A missing file is the tool's failed load to report.
            if !path.is_file() {
                return None;
            }
            push(path, &mut out);
        }
    }
    Some(out)
}

/// `Directory.listSync(recursive: true, followLinks: false)`, keeping
/// files named `*_test.dart`: entries in listing order, a directory's
/// entries right after it.
fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = entry.path();
        if kind.is_dir() {
            walk(&path, out)?;
        } else if path.to_string_lossy().ends_with("_test.dart")
            && std::fs::metadata(&path).is_ok_and(|meta| meta.is_file())
        {
            out.push(path);
        }
    }
    Ok(())
}

/// How each suite was answered, for `--stats`.
#[derive(Default)]
struct Stats {
    replayed: usize,
    grouped: usize,
    ran: usize,
}

/// The run's result cache and every suite's key in plan order (`None`
/// where the suite refused or the cache is unavailable). The closure walk
/// runs under `--no-cache` too — it finds the suites that retry — and the
/// caller then drops the cache and its keys.
fn open_cache(plan: &Plan) -> (Option<dartq_test::Cache>, Vec<Option<String>>) {
    let none = || vec![None; plan.suites.len()];
    let mut cache = dartq_test::Cache::open(&plan.root);
    let abs: Vec<PathBuf> = plan.suites.iter().map(|suite| suite.abs.clone()).collect();
    let runner = dartq_test::Runner {
        bin: &plan.flutter,
        arg0: None,
        args: &plan.inv.pass,
        flutter: true,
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

/// Run the plan: replay what the cache proves, run the rest in leased
/// `flutter test` shards, and emit every suite's events in selection order
/// as soon as every suite before it settled. `started` is when the run
/// began (before the cache keyed it); `cache` and `keys` are
/// [`open_cache`]'s.
fn execute(
    plan: &Plan,
    started: Instant,
    mut cache: Option<dartq_test::Cache>,
    keys: Vec<Option<String>>,
) -> io::Result<u8> {
    let root = &plan.root;
    // The reporter runs in the tool's process: it is told `--no-color`
    // unless the tool's terminal supports color, and otherwise colors (and
    // picks `compact`) as `package:test` decides for that terminal.
    let special = report::color_default();
    let color = special && tool_supports_color();
    let args = plan.inv.pass.clone();
    let runner = dartq_test::Runner {
        bin: &plan.flutter,
        arg0: None,
        args: &args,
        flutter: true,
    };
    let refusals: Vec<Option<dartq_test::Refusal>> = cache
        .as_ref()
        .map(|cache| cache.refusals().to_vec())
        .unwrap_or_default();
    let refusal_details: Vec<Option<dartq_test::RefusalDetail>> = cache
        .as_ref()
        .map(|cache| cache.refusal_details().to_vec())
        .unwrap_or_default();
    let guards: Vec<Vec<dartq_test::cache::Guard>> = cache
        .as_ref()
        .map(|cache| cache.guards().to_vec())
        .unwrap_or_default();
    let code_digests: Vec<Option<String>> = cache
        .as_ref()
        .map(|cache| cache.code_digests().to_vec())
        .unwrap_or_default();
    let ambient: Vec<Vec<dartq_test::cache::Guard>> = cache
        .as_ref()
        .map(|cache| cache.ambient().to_vec())
        .unwrap_or_default();
    // The key a run that may have read any package file stores under: the
    // wide key of a suite with location reads, else its only key. Stock
    // runs and red outcomes always key here.
    let stock_keys: Vec<Option<String>> = cache.as_ref().map_or_else(
        || vec![None; keys.len()],
        |cache| {
            keys.iter()
                .zip(cache.wide_keys())
                .zip(cache.ambient())
                .map(|((key, wide), ambient)| {
                    if ambient.is_empty() {
                        key.clone()
                    } else {
                        wide.clone()
                    }
                })
                .collect()
        },
    );

    // Every suite path is absolute, so the tool always prints it.
    let opts = report::Options {
        color,
        // The tool hands the runner one selection per suite file.
        print_path: plan.selected > 1,
        line_length: terminal_width(),
        executable: flutter_dart(&plan.flutter).display().to_string(),
        chain_stack_traces: true,
        core: plan.core,
    };
    let kind = if plan.inv.machine {
        Kind::Json
    } else {
        plan.inv
            .reporter
            .unwrap_or_else(|| Kind::default_for(special, plan.core))
    };
    let stdout: Box<dyn Write> = Box::new(BufWriter::new(io::stdout()));
    let mut outputs = Outputs {
        main: Sink::new(kind, &opts, stdout, None, started, plan.suites.len())?,
        file: match &plan.inv.file_reporter {
            Some((kind, path)) => {
                let path = root.join(path);
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let file: Box<dyn Write> = Box::new(BufWriter::new(std::fs::File::create(&path)?));
                let file_opts = report::Options {
                    color: false,
                    ..opts.clone()
                };
                Some(Sink::file(
                    *kind,
                    &file_opts,
                    file,
                    None,
                    started,
                    plan.suites.len(),
                )?)
            }
            None => None,
        },
    };
    // `--machine` adds the tool's device events.
    if plan.inv.machine {
        outputs.main.machine();
    }

    let mut slots: Vec<Option<Vec<Json>>> = vec![None; plan.suites.len()];
    let mut emitted = 0;
    let mut next_id = 0u64;
    let mut clock = 0u64;
    let mut totals = Tally::default();
    let mut stats = Stats::default();
    let mut verdicts: Vec<Option<SuiteVerdict>> = vec![None; plan.suites.len()];
    let mut to_run: Vec<usize> = Vec::new();
    // A warm run parses every replayed entry's events: thousands of files,
    // each parsed on its own core.
    let replayed: Vec<Option<Vec<Json>>> = keys
        .par_iter()
        .zip(stock_keys.par_iter())
        .map(|(key, stock_key)| {
            let cache = cache.as_ref()?;
            key.as_deref()
                .and_then(|key| cache.lookup(key))
                .or_else(|| stock_key.as_deref().and_then(|key| cache.lookup(key)))
        })
        .collect();
    let mut replayed_suites: Vec<PathBuf> = Vec::new();
    for (index, events) in replayed.into_iter().enumerate() {
        match events {
            Some(events) => {
                slots[index] = Some(events);
                stats.replayed += 1;
                verdicts[index] = Some(SuiteVerdict::Cached);
                replayed_suites.push(plan.suites[index].abs.clone());
            }
            None => to_run.push(index),
        }
    }
    let mut emit = |slots: &mut Vec<Option<Vec<Json>>>,
                    outputs: &mut Outputs,
                    totals: &mut Tally|
     -> io::Result<()> {
        while emitted < slots.len() {
            let Some(mut events) = slots[emitted].take() else {
                break;
            };
            if events.is_empty() {
                emitted += 1;
                continue;
            }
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

    let mut staged: FxHashMap<usize, Vec<String>> = FxHashMap::default();
    // Red suites whose grouped run proved no location read ran, with the
    // outcome it reported: a stock outcome equal to it confirms under the
    // narrow key too.
    let mut narrow_reds: FxHashMap<usize, dartq_test::cache::Outcome> = FxHashMap::default();
    let mut tool_stderr = String::new();
    let index_of: FxHashMap<&Path, usize> = plan
        .suites
        .iter()
        .enumerate()
        .map(|(index, suite)| (suite.abs.as_path(), index))
        .collect();
    // The tool's compile recipe (cached): names the stock tool's shared
    // test-compile seed file, and its probe is what prepares the package's
    // `build/unit_test_assets` before any `flutter test` or
    // `flutter_tester` starts.
    let recipe = if to_run.is_empty() {
        None
    } else {
        dartq_test::flutter::Recipe::load(&plan.flutter, root, &build_args(&args))?
    };
    // Build hooks make every tool's preparation reinstall the package's
    // native assets (see `dartq_test::flutter::tool_processes`).
    let hooks = !to_run.is_empty() && dartq_test::flutter::has_build_hooks(root);
    // The grouped pass first: suites it proves green with nothing printed
    // are final; every other suite runs under the stock tool below.
    if !to_run.is_empty() {
        // `place` decides which suites a shared `flutter_tester` can host
        // and which always run under the stock tool — the placement set is
        // known before execution, so those shards launch now and run
        // concurrently with the grouped pass.
        //
        // Every hostable suite is compiled, replayed or not: the chunk
        // layout then depends on the package's suites and their code, not
        // on which of them this run replays, so a run whose suites are
        // unchanged adopts the previous run's kernels whatever subset of
        // them it runs.
        let files: Vec<PathBuf> = plan.suites.iter().map(|suite| suite.abs.clone()).collect();
        let hostings = match cache.as_mut() {
            Some(cache) => {
                dartq_test::flutter::place(root, &files, &mut |paths| cache.stamped_facts(paths))?
            }
            None => dartq_test::flutter::place(root, &files, &mut dartq_test::flutter::read_facts)?,
        };
        let running: FxHashSet<usize> = to_run.iter().copied().collect();
        let mut stock_early = Vec::new();
        let mut hosted_indices = Vec::new();
        let mut compiled = Vec::new();
        for (index, hosting) in hostings.into_iter().enumerate() {
            let stock = hosting.placement == dartq_test::flutter::Placement::Stock;
            if running.contains(&index) {
                if stock {
                    stock_early.push(index);
                } else {
                    hosted_indices.push(index);
                }
            }
            if !stock {
                compiled.push((index, hosting));
            }
        }
        // The recipe probe that ran above is also the tool's asset
        // preparation (`build/unit_test_assets`): the stock shards it
        // warms find the bundle already in place. Suites the placement
        // sent stock are stock verdicts whether their shard reports or
        // dies.
        for &index in &stock_early {
            verdicts[index] = Some(SuiteVerdict::Stock);
        }
        // The grouped pass's chunk compile is a fixed kernel build that only
        // pays once it serves enough suites; below that floor the pass runs
        // only on kernels it can adopt as they are, and otherwise every
        // suite takes the stock tool path.
        let served = hosted_indices.len();
        let adopt_only = !dartq_test::group::compile_pays(served);
        if served > 0 {
            // The outcomes stock runs reported for these suites' current
            // inputs: a grouped red verdict matching one is final.
            // A narrow-keyed one stands only for a grouped run proven to
            // read no location either.
            let confirmed_of =
                |keys: &[Option<String>]| -> Vec<Option<dartq_test::cache::Outcome>> {
                    keys.iter()
                        .enumerate()
                        .map(|(index, key)| {
                            let cache = cache.as_ref()?;
                            let key = key.as_deref()?;
                            running
                                .contains(&index)
                                .then(|| cache.confirmed(key))
                                .flatten()
                        })
                        .collect()
                };
            let confirmed = Confirmed {
                wide: confirmed_of(&stock_keys),
                narrow: confirmed_of(&keys),
            };
            let (stock_tx, stock_rx) = std::sync::mpsc::channel::<(usize, SuiteBlock)>();
            let mut stock_late = Vec::new();
            let drain_stock = |stats: &mut Stats,
                               slots: &mut Vec<Option<Vec<Json>>>,
                               staged: &mut FxHashMap<usize, Vec<String>>,
                               cache: &mut Option<dartq_test::Cache>|
             -> io::Result<()> {
                while let Ok((index, block)) = stock_rx.try_recv() {
                    stats.ran += 1;
                    stage_stock(
                        cache.as_mut(),
                        stock_keys[index].as_deref(),
                        None,
                        &block,
                        index,
                        staged,
                    )?;
                    slots[index] = Some(block.events);
                }
                Ok(())
            };
            let grouped = std::thread::scope(|scope| {
                // Stock shards run in a spawned thread; `drain_stock` collects
                // their settled blocks whenever the grouped pass yields one.
                let mut prepared_rx = None;
                let stock_handle = if stock_early.is_empty() {
                    None
                } else {
                    let index_of = &index_of;
                    let args = &args;
                    let recipe = recipe.as_ref();
                    let tx = stock_tx.clone();
                    let indices = stock_early.clone();
                    let prepared_tx = hooks.then(|| {
                        let (tx, rx) = std::sync::mpsc::channel::<()>();
                        prepared_rx = Some(rx);
                        tx
                    });
                    Some(scope.spawn(move || {
                        run_shards(
                            plan,
                            args,
                            &indices,
                            index_of,
                            recipe,
                            hooks,
                            prepared_tx,
                            &mut |index, block| {
                                tx.send((index, block))
                                    .map_err(|_| io::Error::other("stock consumer closed"))
                            },
                        )
                    }))
                };
                drop(stock_tx);
                // With build hooks the stock tool deletes and reinstalls the
                // dylibs in `build/native_assets` the grouped testers load:
                // the grouped pass starts once that preparation is over (a
                // closed channel — the shard ended or failed first — is
                // over too). Without hooks there is no dylib to race on and
                // both start at once.
                if let Some(prepared) = prepared_rx {
                    let _ = prepared.recv();
                }
                let grouped = grouped_pass(
                    plan,
                    &args,
                    recipe.as_ref(),
                    compiled,
                    &hosted_indices,
                    adopt_only,
                    &guards,
                    &ambient,
                    &code_digests,
                    &confirmed,
                    &mut narrow_reds,
                    &mut stock_late,
                    &mut |index, block| {
                        drain_stock(&mut stats, &mut slots, &mut staged, &mut cache)?;
                        stats.grouped += 1;
                        verdicts[index] = Some(SuiteVerdict::Grouped);
                        // Stage only green verdicts — a sharded suite's red
                        // verdict is delivered too (it must not rerun stock),
                        // and a cached red would replay a failure as fact.
                        // A run proven to read no location keys narrow.
                        let key = if block.narrow {
                            keys[index].as_deref()
                        } else {
                            stock_keys[index].as_deref()
                        };
                        if tally(&block.events).green
                            && let (Some(cache), Some(key)) = (cache.as_mut(), key)
                        {
                            cache.stage(key, &block.events, block.proven)?;
                            staged.entry(index).or_default().push(key.to_owned());
                        }
                        slots[index] = Some(block.events);
                        emit(&mut slots, &mut outputs, &mut totals)
                    },
                );
                // Wait for the stock shards and drain what they left.
                let mut early_leftover = None;
                if let Some(handle) = stock_handle {
                    match handle
                        .join()
                        .unwrap_or_else(|_| Err(io::Error::other("a stock shard panicked")))
                    {
                        Ok(outcome) => early_leftover = Some(outcome),
                        Err(error) => return Err(error),
                    }
                }
                drain_stock(&mut stats, &mut slots, &mut staged, &mut cache)?;
                if let Some(outcome) = early_leftover {
                    for (index, events) in outcome.lost {
                        stats.ran += 1;
                        slots[index] = Some(events);
                    }
                    for event in &outcome.loose {
                        if event.kind() == "error" {
                            totals.failed += 1;
                        }
                        outputs.each(|sink| sink.loose(event))?;
                    }
                    tool_stderr.push_str(&outcome.stderr);
                }
                emit(&mut slots, &mut outputs, &mut totals)?;
                grouped
            })?;
            to_run = if grouped {
                stock_late
            } else {
                // The grouped pass could not run at all — the hosted suites
                // still need the stock tool; `stock_early` already ran.
                hosted_indices
            };
        }
    }
    if !to_run.is_empty() {
        let outcome = run_shards(
            plan,
            &args,
            &to_run,
            &index_of,
            recipe.as_ref(),
            hooks,
            None,
            &mut |index, block| {
                stats.ran += 1;
                verdicts[index] = Some(SuiteVerdict::Stock);
                // Only a grouped run proven to read no location vouches for
                // the narrow key, and only for the outcome it reported: the
                // stock run itself is unguarded.
                let narrow = keys[index].as_deref().filter(|key| {
                    Some(*key) != stock_keys[index].as_deref()
                        && narrow_reds.get(&index)
                            == Some(&dartq_test::cache::outcome(&block.events))
                });
                stage_stock(
                    cache.as_mut(),
                    stock_keys[index].as_deref(),
                    narrow,
                    &block,
                    index,
                    &mut staged,
                )?;
                slots[index] = Some(block.events);
                emit(&mut slots, &mut outputs, &mut totals)
            },
        )?;
        for (index, events) in outcome.lost {
            stats.ran += 1;
            verdicts[index] = Some(SuiteVerdict::Stock);
            slots[index] = Some(events);
        }
        emit(&mut slots, &mut outputs, &mut totals)?;
        for event in &outcome.loose {
            if event.kind() == "error" {
                totals.failed += 1;
            }
            outputs.each(|sink| sink.loose(event))?;
        }
        tool_stderr = outcome.stderr;
    }

    // Replayed suites keep durations rows recorded before they ever replayed
    // (compile-era spans); drop those rows so they stop distorting the
    // longest-first dispatch order and the durations table.
    purge_replayed_durations(root, &replayed_suites);
    if let Some(cache) = cache.as_mut() {
        let indices: Vec<usize> = staged.keys().copied().collect();
        let files: Vec<PathBuf> = indices
            .iter()
            .map(|&index| plan.suites[index].abs.clone())
            .collect();
        let mut verified: FxHashSet<String> = FxHashSet::default();
        match cache.rekey(&files, runner) {
            Ok(after) => {
                let wide = cache.wide_keys();
                for (n, (index, after)) in indices.iter().zip(after).enumerate() {
                    for staged in &staged[index] {
                        if after.as_deref() == Some(staged) || wide[n].as_deref() == Some(staged) {
                            verified.insert(staged.clone());
                        }
                    }
                }
            }
            Err(error) => eprintln!("dartq test: result cache not updated ({error})"),
        }
        if let Err(error) = cache.commit(&verified).and_then(|()| cache.save()) {
            eprintln!("dartq test: result cache not saved ({error})");
        }
    }

    // A test that never finished (a suite that called `exit()` mid-test)
    // fails the run without joining the count.
    let success = totals.failed == 0 && !totals.incomplete;
    outputs.each(|sink| sink.done(success))?;
    eprint!("{tool_stderr}");
    if plan.inv.stats {
        let refusals = super::refusal_summary(&refusals);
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
            stats.ran,
            refusals,
            started.elapsed().as_secs_f64()
        );
    }
    if plan.inv.stats_verbose {
        let suites: Vec<(String, PathBuf)> = plan
            .suites
            .iter()
            .map(|suite| {
                let rel = suite.abs.strip_prefix(&plan.root).unwrap_or(&suite.abs);
                (rel.display().to_string(), suite.abs.clone())
            })
            .collect();
        eprint!(
            "{}",
            stats_verbose_text(&suites, &verdicts, &refusal_details, &plan.root)
        );
    }
    if totals.passed + totals.skipped + totals.failed == 0 && !totals.incomplete {
        if tool_stderr.is_empty() {
            eprintln!("{}", super::no_tests_message(&plan.inv));
        }
        return Ok(NO_TESTS);
    }
    Ok(if success { exit::CLEAN } else { 1 })
}

/// The tool's color decision (`AnsiTerminal.supportsColor`): `NO_COLOR`
/// unset and standard output a terminal.
fn tool_supports_color() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    #[cfg(unix)]
    {
        // SAFETY: plain query on the process's own standard output.
        unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// The VM the tool's `Platform.executable` names (the compact reporter's
/// rerun hint): the Dart SDK inside the Flutter SDK's cache.
fn flutter_dart(flutter: &Path) -> PathBuf {
    let resolved = flutter
        .canonicalize()
        .unwrap_or_else(|_| flutter.to_path_buf());
    resolved.parent().map_or_else(
        || PathBuf::from("dart"),
        |bin| bin.join("cache").join("dart-sdk").join("bin").join("dart"),
    )
}

/// Why the tool would resolve packages before running (`Pub.get`), when it
/// would: `None` when the resolution is current, `Some` naming the
/// conjunct that failed. The tool's own test
/// (`Pub.get(checkUpToDate: true)`): a package configuration not written
/// by pub is left alone; otherwise the pubspec is older than both the lock
/// and the package configuration, and the configuration was written by
/// this Flutter version (`.dart_tool/version`). Workspace members resolve
/// at the workspace root.
fn stale_resolution(root: &Path, flutter: &Path) -> Option<&'static str> {
    let config = dartq_test::cache::package_config_path(root);
    let Some(workspace) = config.parent().and_then(Path::parent) else {
        return Some("no package configuration — run flutter pub get");
    };
    let generator = std::fs::read_to_string(&config)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|value| {
            value
                .get("generator")
                .and_then(|generator| generator.as_str().map(str::to_owned))
        });
    if generator
        .as_deref()
        .is_some_and(|generator| generator != "pub")
    {
        // Another generator's configuration is left alone: current.
        return None;
    }
    let modified = |path: &Path| {
        std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
    };
    let (Some(pubspec), Some(lock), Some(config_time)) = (
        modified(&root.join("pubspec.yaml")),
        modified(&workspace.join("pubspec.lock")),
        modified(&config),
    ) else {
        return Some("resolution inputs missing — run flutter pub get");
    };
    let recorded = std::fs::read_to_string(workspace.join(".dart_tool").join("version")).ok();
    let Some(recorded) = recorded else {
        return Some("no Flutter resolution stamp — run flutter pub get");
    };
    if framework_version(flutter).is_none_or(|version| version != recorded) {
        return Some("the resolution is from another Flutter — run flutter pub get");
    }
    if pubspec < lock && pubspec < config_time {
        None
    } else {
        Some("pubspec newer than lock/config — resolution stale (run flutter pub get)")
    }
}

/// Bring a stale resolution up to date as the tool does, through its own
/// `pub get` in `root` (its output printed as the tool prints it before a
/// run); `true` when the resolution is current. A `pub get` whose inputs
/// are byte for byte the ones a previous `pub get` of this function left
/// behind resolves nothing new — pub leaves an unchanged configuration's
/// timestamps alone, so the staleness the tool reads from them outlives
/// every such run — and is skipped.
fn resolve(flutter: &Path, root: &Path) -> bool {
    let record = dartq_test::cache::package_config_path(root)
        .with_file_name("dartq")
        .join("resolved");
    let before = resolution_digest(root);
    if before.is_some() && std::fs::read_to_string(&record).ok() == before {
        return true;
    }
    let resolved = std::process::Command::new(flutter)
        .args(["pub", "get"])
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if resolved && let Some(after) = resolution_digest(root) {
        let _ = dartq_test::stamp::write_atomic(&record, after.as_bytes());
    }
    resolved
}

/// The digest of everything `pub get` resolves from and writes: the
/// `pubspec.yaml` and `pubspec_overrides.yaml` of every resolved package
/// outside the pub cache (workspace members, path dependencies wherever
/// they live, the Flutter SDK's packages — cache entries are immutable),
/// the lock, the package configuration and graph, and the Flutter version
/// stamp. `None` when the configuration is unreadable or names a package
/// root that is gone (a pub cache entry deleted since).
fn resolution_digest(root: &Path) -> Option<String> {
    let config_path = dartq_test::cache::package_config_path(root);
    let dart_tool = config_path.parent()?;
    let workspace = dart_tool.parent()?;
    let text = std::fs::read(&config_path).ok()?;
    let config = dartq_pub::PackageConfig::parse(std::str::from_utf8(&text).ok()?).ok()?;
    let packages = config.resolve(dart_tool).ok()?;
    let pub_cache = config.pub_cache_root();
    let mut hasher = blake3::Hasher::new();
    hasher.update(&text);
    let mut files = vec![
        workspace.join("pubspec.lock"),
        dart_tool.join("package_graph.json"),
        dart_tool.join("version"),
    ];
    for package in &packages {
        if !package.root.is_dir() {
            return None;
        }
        if pub_cache
            .as_deref()
            .is_none_or(|cache| !package.root.starts_with(cache))
        {
            files.push(package.root.join("pubspec.yaml"));
            files.push(package.root.join("pubspec_overrides.yaml"));
        }
    }
    files.sort_unstable();
    files.dedup();
    for file in files {
        hasher.update(file.as_os_str().as_encoded_bytes());
        match std::fs::read(&file) {
            Ok(bytes) => hasher.update(&[1]).update(&bytes),
            Err(_) => hasher.update(&[0]),
        };
    }
    Some(hasher.finalize().to_hex().to_string())
}

/// The Flutter SDK's framework version (`bin/cache/flutter.version.json`).
fn framework_version(flutter: &Path) -> Option<String> {
    let resolved = flutter.canonicalize().ok()?;
    let text = std::fs::read_to_string(
        resolved
            .parent()?
            .join("cache")
            .join("flutter.version.json"),
    )
    .ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some(value.get("frameworkVersion")?.as_str()?.to_owned())
}

/// What the shards left over once every suite they reported settled.
struct Leftover {
    /// The final events of each suite no shard reported: none when its
    /// shard finished (the tool filtered the suite out), else the failed
    /// load the tool reports for a suite whose runner died.
    lost: Vec<(usize, Vec<Json>)>,
    /// Events naming no suite.
    loose: Vec<Json>,
    /// What the tools wrote to standard error.
    stderr: String,
}

/// Run `indices` across leased `flutter test` shards. Each suite's block
/// reaches `on_block` as the suite settles. `recipe`, when probed, names
/// the tool's shared test-compile seed file: a compiled chunk kernel
/// already on disk is copied there first, so every shard's resident
/// compiler initializes from a kernel that already carries the framework.
/// `hooks` (the package resolves build hooks) keeps the run to one tool
/// ([`dartq_test::flutter::tool_processes`]). `prepared` hears once every
/// tool finished preparing the package's `build/` tree (each reported a
/// suite or ended): nothing rewrites it after that.
fn run_shards(
    plan: &Plan,
    args: &[String],
    indices: &[usize],
    index_of: &FxHashMap<&Path, usize>,
    recipe: Option<&dartq_test::flutter::Recipe>,
    hooks: bool,
    prepared: Option<std::sync::mpsc::Sender<()>>,
    on_block: &mut dyn FnMut(usize, SuiteBlock) -> io::Result<()>,
) -> io::Result<Leftover> {
    if let Some(recipe) = recipe {
        dartq_test::flutter::seed_test_cache(recipe, &plan.root);
    }
    let root = &plan.root;
    let profile = dartq_test::Profile::FLUTTER.calibrated("flutter");
    let target = plan.workers.min(indices.len()).max(1);
    // One tool compiles its suites through one serial `frontend_server`:
    // split the concurrency into processes of up to SUITES_PER_SHARD each.
    let wanted = dartq_test::flutter::tool_processes(target.div_ceil(SUITES_PER_SHARD), hooks);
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

    let (sender, receiver) = std::sync::mpsc::channel::<dartq_test::Streamed>();
    let mut settled: FxHashSet<usize> = FxHashSet::default();
    let mut recorded: Vec<(PathBuf, u64)> = Vec::new();
    let mut failure: Option<io::Error> = None;
    let mut results: Vec<Option<Result<dartq_test::Execution, dartq_test::ExecError>>> = Vec::new();
    // Every tool prepares the package's shared `build/unit_test_assets`
    // and `build/native_assets` before loading suites — clearing the
    // native-asset directory, then writing and copying its manifest — so
    // two tools preparing at once can delete each other's files. Each shard
    // starts once the one before it reported a suite (preparation done; the
    // next finds the assets current), or ended without one.
    std::thread::scope(|scope| {
        let mut previous: Option<std::sync::mpsc::Receiver<()>> = None;
        let handles: Vec<_> = parts
            .iter()
            .map(|part| {
                if let Some(previous) = previous.take() {
                    let _ = previous.recv();
                }
                let (ready, prepared) = std::sync::mpsc::channel::<()>();
                previous = Some(prepared);
                let cfg = ExecConfig {
                    dart_bin: plan.flutter.clone(),
                    arg0: None,
                    cwd: root.clone(),
                    extra_args: ["--no-pub".to_owned(), format!("--concurrency={per_shard}")]
                        .into_iter()
                        .chain(args.iter().cloned())
                        .collect(),
                    timeout: Some(idle_timeout()),
                    sink: Some(sender.clone()),
                    ready: Some(ready),
                };
                scope.spawn(move || dartq_test::execute_flutter(part, &cfg))
            })
            .collect();
        drop(sender);
        // The last tool's preparation is the last write to `build/`; the
        // blocks it buffers meanwhile wait in the channel.
        if let Some(prepared) = prepared {
            if let Some(previous) = previous.take() {
                let _ = previous.recv();
            }
            let _ = prepared.send(());
        }
        for streamed in receiver {
            // A raw line of no suite in flight prints where the tool wrote
            // it; every other item is a settled suite's block.
            let dartq_test::Streamed::Settled(Settled { block, .. }) = streamed else {
                if let dartq_test::Streamed::Line(line) = streamed {
                    println!("{line}");
                }
                continue;
            };
            if failure.is_some() {
                continue;
            }
            let Some(index) = index_of.get(Path::new(&block.path)).copied() else {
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
        results = handles
            .into_iter()
            .map(|handle| handle.join().ok())
            .collect();
    });
    drop(lease);
    let peak: u64 = results
        .iter()
        .flatten()
        .flatten()
        .map(|execution| execution.peak_rss)
        .sum();
    let tester: u64 = results
        .iter()
        .flatten()
        .flatten()
        .map(|execution| execution.peak_tester_rss)
        .max()
        .unwrap_or(0);
    profile.observe("flutter", peak, tester, workers, parts.len());
    durations.record(root, &recorded);
    if let Some(error) = failure {
        return Err(error);
    }
    let mut leftover = Leftover {
        lost: Vec::new(),
        loose: Vec::new(),
        stderr: String::new(),
    };
    let mut finished = vec![false; parts.len()];
    for (shard, result) in results.into_iter().enumerate() {
        match result {
            Some(Ok(execution)) => {
                finished[shard] = execution.complete;
                for loose in execution.loose {
                    match loose {
                        dartq_test::Loose::Event(event) => leftover.loose.push(event),
                        // The tool's own stdout lines (device events, tester
                        // relays) print as the tool printed them.
                        dartq_test::Loose::Line(line) => println!("{line}"),
                    }
                }
                // Shards start together and wait their turn on the tool's
                // startup lock; that wait is dartq's, not the run's.
                for line in execution.stderr.split_inclusive('\n') {
                    if line.trim_end() != STARTUP_LOCK {
                        leftover.stderr.push_str(line);
                    }
                }
            }
            Some(Err(error)) => eprintln!("dartq test: flutter test failed: {error}"),
            None => eprintln!("dartq test: a flutter test shard panicked"),
        }
    }
    let mut died = vec![0usize; parts.len()];
    for &index in indices.iter().filter(|index| !settled.contains(index)) {
        let abs = plan.suites[index].abs.as_path();
        let shard = shard_of[abs];
        let events = if finished[shard] {
            Vec::new()
        } else {
            died[shard] += 1;
            super::lost_suite(&abs.to_string_lossy())
        };
        leftover.lost.push((index, events));
    }
    // A tool that died takes every suite it had not reported with it: each
    // fails to load, and one line names the common cause, so the count of
    // load failures never reads as that many broken suites.
    for (shard, lost) in died.into_iter().enumerate() {
        if lost > 0 {
            leftover.stderr.push_str(&format!(
                "dartq test: flutter test process {} of {} exited before reporting {lost} of its {} suites (see its output above)\n",
                shard + 1,
                parts.len(),
                parts[shard].len()
            ));
        }
    }
    Ok(leftover)
}

/// The `package:test` arguments the tool hands its runner for this
/// invocation (`FlutterTestRunner.runTests`'s `testArgs`), before `--`.
/// `None` when an argument shapes the run in a way the grouped pass does
/// not reproduce (`--update-goldens` writes files; `--test-assets=false`
/// changes what the tester loads).
fn runner_args(pass: &[String], color: bool) -> Option<Vec<String>> {
    let mut out = Vec::new();
    if !color {
        out.push("--no-color".to_owned());
    }
    let value = |name: &str| -> Vec<String> {
        let prefix = format!("--{name}=");
        pass.iter()
            .filter_map(|token| token.strip_prefix(&prefix).map(str::to_owned))
            .collect()
    };
    let flag = |name: &str| pass.iter().any(|token| token == &format!("--{name}"));
    if let Some(timeout) = value("timeout").pop() {
        out.extend(["--timeout".to_owned(), timeout]);
    }
    if flag("ignore-timeouts") {
        out.push("--ignore-timeouts".to_owned());
    }
    for name in value("name") {
        out.extend(["--name".to_owned(), name]);
    }
    for name in value("plain-name") {
        out.extend(["--plain-name".to_owned(), name]);
    }
    // The tool takes the last `--tags`/`--exclude-tags` (single options).
    if let Some(tags) = value("tags").pop() {
        out.extend(["--tags".to_owned(), tags]);
    }
    if let Some(tags) = value("exclude-tags").pop() {
        out.extend(["--exclude-tags".to_owned(), tags]);
    }
    if flag("run-skipped") {
        out.push("--run-skipped".to_owned());
    }
    if let Some(total) = value("total-shards").pop() {
        out.push(format!("--total-shards={total}"));
    }
    if let Some(index) = value("shard-index").pop() {
        out.push(format!("--shard-index={index}"));
    }
    out.push("--chain-stack-traces".to_owned());
    if flag("update-goldens") || flag("no-test-assets") {
        return None;
    }
    Some(out)
}

/// The tool arguments that shape the compile or the tester (defines,
/// experiments, flavor, rendering flags), handed to [`dartq_test::flutter::Recipe`].
fn build_args(pass: &[String]) -> Vec<String> {
    const SHAPING: &[&str] = &[
        "--dart-define=",
        "--dart-define-from-file=",
        "--enable-experiment=",
        "--flavor=",
        "--track-widget-creation",
        "--no-track-widget-creation",
        "--enable-impeller",
        "--no-enable-impeller",
        "--enable-flutter-gpu",
        "--no-enable-flutter-gpu",
        "--enable-hcpp",
        "--no-enable-hcpp",
    ];
    pass.iter()
        .filter(|token| SHAPING.iter().any(|shape| token.starts_with(shape)))
        .cloned()
        .collect()
}

/// Run `run` through the grouped pass, whose kernels hold every suite of
/// `compiled` (a superset, with each suite's placement). Each suite proven
/// green with nothing printed reaches `on_block`; every other suite of
/// `run` lands in `stock`. `false` (with `stock` untouched) when the pass
/// cannot run at all (no `recipe` among them): the caller then runs every
/// suite stock.
fn grouped_pass(
    plan: &Plan,
    args: &[String],
    recipe: Option<&dartq_test::flutter::Recipe>,
    compiled: Vec<(usize, dartq_test::flutter::Hosting)>,
    run: &[usize],
    adopt_only: bool,
    guards: &[Vec<dartq_test::cache::Guard>],
    ambient: &[Vec<dartq_test::cache::Guard>],
    code_digests: &[Option<String>],
    confirmed: &Confirmed,
    narrow_reds: &mut FxHashMap<usize, dartq_test::cache::Outcome>,
    stock: &mut Vec<usize>,
    on_block: &mut dyn FnMut(usize, SuiteBlock) -> io::Result<()>,
) -> io::Result<bool> {
    use dartq_test::flutter::Hosted;
    let root = &plan.root;
    if std::env::var_os("DARTQ_TEST_NO_GROUP").is_some() {
        return Ok(false);
    }
    let Some(runner_args) = runner_args(args, tool_supports_color() && report::color_default())
    else {
        return Ok(false);
    };
    let Ok(flutter) = plan.flutter.canonicalize() else {
        return Ok(false);
    };
    let Some(sdk) = flutter.parent().and_then(Path::parent) else {
        return Ok(false);
    };
    let vm = sdk
        .join("bin")
        .join("cache")
        .join("dart-sdk")
        .join("bin")
        .join("dart");
    let tool_packages = sdk
        .join("packages")
        .join("flutter_tools")
        .join(".dart_tool")
        .join("package_config.json");
    if !vm.is_file() || !tool_packages.is_file() {
        return Ok(false);
    }
    // The recipe the caller already loaded: loading it here again would
    // re-probe (a `flutter test` of its own) while the stock shards run.
    let Some(recipe) = recipe else {
        return Ok(false);
    };
    let files: Vec<PathBuf> = compiled
        .iter()
        .map(|(index, _)| plan.suites[*index].abs.clone())
        .collect();
    let running: FxHashSet<usize> = run.iter().copied().collect();
    // A deterministic per-file digest of the import closure plus the
    // toolchain stamps — the chunk key folds it so a one-byte edit anywhere
    // in a suite's closure (or its flutter_test_config) re-keys the chunk.
    // Suites and their configs are digested in one resolution pass; a
    // config's digest folds into each suite it wraps.
    let configs_of: Vec<Option<PathBuf>> = files
        .iter()
        .map(|file| {
            dartq_test::cache::flutter_inputs(root, file)
                .0
                .into_iter()
                .next()
        })
        .collect();
    let mut seeds = files.clone();
    let mut config_ids: FxHashMap<PathBuf, usize> = FxHashMap::default();
    for config in configs_of.iter().flatten() {
        let next = seeds.len();
        config_ids.entry(config.clone()).or_insert_with(|| {
            seeds.push(config.clone());
            next
        });
    }
    // The result cache already signed every keyed suite's compile inputs
    // from its stamps; only a suite it refused is digested afresh.
    let keyed: Vec<Option<String>> = compiled
        .iter()
        .map(|(index, _)| code_digests.get(*index).cloned().flatten())
        .collect();
    let digests = if keyed.iter().all(Option::is_some) {
        Vec::new()
    } else {
        dartq_test::flutter::closure_digests(root, sdk, &seeds).unwrap_or_default()
    };
    // Intra-suite sharding (opt-in): a suite whose own file attests
    // `// dartq: shardable` and whose recorded span clears the floor runs
    // as two rows with complementary selections of its top-level entries.
    // Off by default and refused when the invocation already partitions
    // the suites' tests (user `--total-shards`/`--shard-index`, a random
    // ordering seed) or when fewer than two workers could ever hold its
    // two engines.
    let durations = dartq_test::group::Durations::load(root);
    let shardable = std::env::var_os("DARTQ_TEST_NO_SHARD").is_none()
        && plan.workers >= 2
        && !args.iter().any(|arg| {
            arg.starts_with("--total-shards")
                || arg.starts_with("--shard-index")
                || arg.starts_with("--test-randomize-ordering-seed")
        });
    let mut hosted: Vec<Hosted> = Vec::new();
    let mut hosted_index: Vec<usize> = Vec::new();
    for (pos, ((index, hosting), file)) in compiled.into_iter().zip(&files).enumerate() {
        let config = configs_of[pos].clone();
        // The config wraps the suite's `main`: the chunk key must change
        // when either the suite's or the config's closure changes. Each is
        // already a content digest, so joining them with a separator is a
        // sound composite — no further hash needed.
        let suite_d = digests.get(pos).cloned();
        let digest = match (suite_d, &config) {
            _ if keyed[pos].is_some() => keyed[pos].clone(),
            (Some(suite_d), Some(config)) => Some(
                match config_ids.get(config).and_then(|&ci| digests.get(ci)) {
                    Some(config_d) => format!("{suite_d}+{config_d}"),
                    None => suite_d,
                },
            ),
            (suite_d, _) => suite_d,
        };
        // The 4 s floor keeps the per-shard engine-load tax (~0.4–0.6 s)
        // from ever dominating; the marker alone never shards.
        let shard_total = u32::from(
            shardable
                && hosting.shardable
                && durations.get(root, file).unwrap_or(0) >= SHARD_FLOOR_MS,
        ) + 1;
        hosted.push(Hosted {
            path: file.clone(),
            config,
            fresh: false,
            digest,
            shard_total,
            guards: guards.get(index).cloned().unwrap_or_default(),
            launch: hosting.launch,
            ambient: ambient.get(index).cloned().unwrap_or_default(),
            shared: hosting.shared,
            natives: hosting.natives,
        });
        hosted_index.push(index);
    }
    let runs: Vec<bool> = hosted_index
        .iter()
        .map(|index| running.contains(index))
        .collect();
    if !runs.contains(&true) {
        stock.extend(run);
        stock.sort_unstable();
        return Ok(true);
    }
    // Dispatch order inside the pass: fresh suites last (their own testers
    // start once the shared chunks run), and within each tier the suites
    // with the longest recorded durations first — durations.json is only
    // ever a scheduling hint, a cold run with no records keeps walk order.
    // A stable sort keeps unknown-duration suites in their recorded-order
    // neighbours' wake and preserves the fresh-last partition as a tier.
    // A sharded suite still ranks by its whole-suite duration; its rows
    // stay adjacent downstream.
    let mut order: Vec<usize> = (0..hosted.len()).collect();
    order.sort_by_key(|&i| {
        (
            hosted[i].fresh,
            std::cmp::Reverse(durations.get(root, &hosted[i].path).unwrap_or(0)),
        )
    });
    let hosted: Vec<Hosted> = order.iter().map(|&i| hosted[i].clone()).collect();
    let hosted_index: Vec<usize> = order.iter().map(|&i| hosted_index[i]).collect();
    let runs: Vec<bool> = order.iter().map(|&i| runs[i]).collect();

    let packages = dartq_test::cache::package_config_path(root);
    let mut pass = dartq_test::flutter::Plan {
        root,
        vm: &vm,
        tool_packages: &tool_packages,
        packages: &packages,
        recipe,
        suites: &hosted,
        runs: &runs,
        runner_args: &runner_args,
        concurrency: 1,
    };
    if adopt_only && !dartq_test::flutter::adoptable(&pass) {
        eprintln!(
            "dartq test: {} of {} suites served by the group — skipping group compile",
            run.len(),
            plan.suites.len()
        );
        stock.extend(run);
        stock.sort_unstable();
        return Ok(true);
    }
    let profile = dartq_test::Profile::FLUTTER_GROUPED.calibrated("flutter-grouped");
    let deadline = Instant::now() + idle_timeout();
    // The lease target counts *rows*, not suites: a sharded suite occupies
    // two testers for its window, which is exactly what its two engines
    // cost.
    let rows: usize = hosted
        .iter()
        .zip(&runs)
        .filter(|(_, runs)| **runs)
        .map(|(hosted, _)| hosted.shard_total as usize)
        .sum();
    let target = plan.workers.min(rows).max(1);
    let (lease, workers) = dartq_test::lease(
        profile,
        target,
        crate::memory_max_percent(
            dartq_commands::config::discover(&plan.root)
                .ok()
                .flatten()
                .as_ref(),
        ),
        deadline,
    )?;
    let index_of: FxHashMap<&Path, usize> = hosted
        .iter()
        .zip(&hosted_index)
        .map(|(suite, &index)| (suite.path.as_path(), index))
        .collect();
    let (sender, receiver) = std::sync::mpsc::channel::<dartq_test::Streamed>();
    let cfg = ExecConfig {
        dart_bin: PathBuf::new(),
        arg0: None,
        cwd: root.clone(),
        extra_args: Vec::new(),
        timeout: Some(idle_timeout()),
        sink: Some(sender),
        ready: None,
    };
    pass.concurrency = workers;
    // Which suite indices run sharded — their two row-blocks merge into
    // one before the verdict check.
    let sharded: FxHashSet<usize> = hosted_index
        .iter()
        .copied()
        .zip(hosted.iter())
        .filter_map(|(index, hosted)| (hosted.shard_total > 1).then_some(index))
        .collect();
    // A sharded suite's row-blocks arrive as two `Settled` items under two
    // spellings; the first waits here until its sibling lands.
    let mut pending: FxHashMap<usize, SuiteBlock> = FxHashMap::default();
    let mut settled: FxHashSet<usize> = FxHashSet::default();
    let mut failure: Option<io::Error> = None;
    let mut recorded: Vec<(PathBuf, u64)> = Vec::new();
    let mut outcome = None;
    std::thread::scope(|scope| {
        let pass = &pass;
        let handle = scope.spawn(move || dartq_test::flutter::execute(pass, &cfg));
        for streamed in &receiver {
            // A raw line of no suite in flight prints where the tool wrote
            // it; every other item is a settled suite's block.
            let dartq_test::Streamed::Settled(Settled { block, .. }) = streamed else {
                if let dartq_test::Streamed::Line(line) = streamed {
                    println!("{line}");
                }
                continue;
            };
            if failure.is_some() {
                continue;
            }
            // A shard row's `block.path` carries the `/./` spelling;
            // normalizing maps every row back to the suite's real path.
            let real = dartq_source::normalize_lexical(Path::new(&block.path));
            let Some(&index) = index_of.get(real.as_path()) else {
                continue;
            };
            let block = match pending.remove(&index) {
                None if sharded.contains(&index) => {
                    pending.insert(index, block);
                    continue;
                }
                None => block,
                Some(sibling) => {
                    // The real-path row is shard 0; the `/./` one shard 1.
                    if real.as_os_str() == Path::new(&block.path).as_os_str() {
                        dartq_test::report::merge_shards(block, sibling)
                    } else {
                        dartq_test::report::merge_shards(sibling, block)
                    }
                }
            };
            let verdict = block.clean && complete(&block);
            // A block whose engines never ran (a load error and no group
            // events) is no verdict: the suite reruns stock, exactly like
            // any other unproven suite.
            let no_verdict = block.events.iter().all(|event| event.kind() != "group")
                && block.events.iter().any(|event| event.kind() == "error");
            if !verdict || no_verdict {
                continue;
            }
            if !tally(&block.events).green && !sharded.contains(&index) {
                // An unsharded suite with a red verdict reruns stock unless
                // a stock run of the same inputs reported this very
                // outcome: the grouped pass alone only ever proves green.
                let outcome = dartq_test::cache::outcome(&block.events);
                let is = |known: &[Option<dartq_test::cache::Outcome>]| {
                    known.get(index).and_then(Option::as_ref) == Some(&outcome)
                };
                if !(is(&confirmed.wide) || block.narrow && is(&confirmed.narrow)) {
                    if block.narrow {
                        narrow_reds.insert(index, outcome);
                    }
                    continue;
                }
            }
            // Red suites rank too: a confirmed red runs every time.
            if let Some(ms) = block_duration(&block.events) {
                let abs = &plan.suites[index].abs;
                recorded.push((abs.strip_prefix(root).unwrap_or(abs).to_path_buf(), ms));
            }
            settled.insert(index);
            if let Err(error) = on_block(index, block) {
                failure = Some(error);
            }
        }
        outcome = handle.join().ok();
    });
    drop(lease);
    if let Some(error) = failure {
        return Err(error);
    }
    if let Some(Ok(outcome)) = &outcome {
        profile.observe(
            "flutter-grouped",
            outcome.execution.peak_rss,
            outcome.execution.peak_tester_rss,
            workers,
            1,
        );
    }
    dartq_test::group::Durations::load(root).record(root, &recorded);
    stock.extend(run.iter().copied().filter(|index| !settled.contains(index)));
    stock.sort_unstable();
    Ok(true)
}

/// What stock runs reported for each red suite's inputs: under its stock
/// key, and under its narrow key (valid only beside a grouped run proven
/// to read no location).
struct Confirmed {
    wide: Vec<Option<dartq_test::cache::Outcome>>,
    narrow: Vec<Option<dartq_test::cache::Outcome>>,
}

/// Stage what a stock run of suite `index` (keyed `key`) settled: a green
/// complete block as a result entry, a red complete one as the outcome a
/// later grouped run may confirm ([`dartq_test::Cache::confirm`]) — under
/// `narrow` too when this run's grouped pass proved the suite reads no
/// location and reported this very outcome, so its inputs are the narrow
/// key's.
fn stage_stock(
    cache: Option<&mut dartq_test::Cache>,
    key: Option<&str>,
    narrow: Option<&str>,
    block: &SuiteBlock,
    index: usize,
    staged: &mut FxHashMap<usize, Vec<String>>,
) -> io::Result<()> {
    let (Some(cache), Some(key)) = (cache, key) else {
        return Ok(());
    };
    if !complete(block) {
        return Ok(());
    }
    let staged = staged.entry(index).or_default();
    if tally(&block.events).green {
        cache.stage(key, &block.events, false)?;
    } else {
        for key in std::iter::once(key).chain(narrow) {
            cache.confirm(key, &block.events);
            staged.push(key.to_owned());
        }
        return Ok(());
    }
    staged.push(key.to_owned());
    Ok(())
}

/// The tool's notice while another tool holds the Flutter SDK's startup
/// lock (`Cache.lock`).
const STARTUP_LOCK: &str = "Waiting for another flutter command to release the startup lock...";

/// Concurrent suites per `flutter test` process. Measured on a 43-suite
/// widget-test package (10-core host): one process at `-j 5` 23.2 s /
/// 1.43 GB, at `-j 4` 25.4 s / 1.33 GB; four processes of two 11.1 s.
const SUITES_PER_SHARD: usize = 2;

/// The recorded suite span below which intra-suite sharding can never pay
/// for itself: each extra shard costs one engine spawn+load (~0.4–0.6 s),
/// so below the floor that tax approaches or exceeds the halved span.
const SHARD_FLOOR_MS: u64 = 4000;

/// The span between a block's first and last `time` stamp.
fn block_duration(events: &[Json]) -> Option<u64> {
    let first = events.iter().find_map(|event| event.u64_at(&["time"]))?;
    let last = events
        .iter()
        .rev()
        .find_map(|event| event.u64_at(&["time"]))?;
    Some(last.saturating_sub(first))
}

/// Drop durations rows for `replayed` suites (absolute paths): a replayed
/// suite's row was written by a run that executed it under a different
/// shape (typically a compile-era span), and keeping it distorts the
/// longest-first dispatch order and the durations table for future runs.
/// Rows of suites outside this run's selection are untouched; best effort —
/// a read or write failure only costs balance on the next run.
fn purge_replayed_durations(root: &Path, replayed: &[PathBuf]) {
    if replayed.is_empty() {
        return;
    }
    // The same path Durations::load resolves (private in dartq-test).
    let path = root
        .join(".dart_tool")
        .join("dartq")
        .join("test")
        .join("durations.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let Ok(mut millis) = serde_json::from_slice::<std::collections::BTreeMap<String, u64>>(&bytes)
    else {
        return;
    };
    let before = millis.len();
    for suite in replayed {
        if let Ok(rel) = suite.strip_prefix(root) {
            millis.remove(&rel.to_string_lossy().replace('\\', "/"));
        }
    }
    if millis.len() == before {
        return;
    }
    if let Ok(bytes) = serde_json::to_vec(&millis) {
        let _ = dartq_test::stamp::write_atomic(&path, &bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn discovery_matches_the_tool() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().canonicalize().expect("canonical");
        for rel in [
            "test/a_test.dart",
            "test/sub/b_test.dart",
            "test/helper.dart",
            "test/.hidden/c_test.dart",
            "other/d_test.dart",
        ] {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(&path, "void main() {}").expect("write");
        }
        // No selection: everything under `test/`, hidden directories
        // included, absolute.
        let mut all: Vec<PathBuf> = discover(&root, &[])
            .expect("found")
            .into_iter()
            .map(|suite| suite.abs)
            .collect();
        all.sort();
        assert_eq!(
            all,
            [
                "test/.hidden/c_test.dart",
                "test/a_test.dart",
                "test/sub/b_test.dart"
            ]
            .map(|rel| root.join(rel))
            .to_vec()
        );
        // Selections: directories and files, normalized, each file once.
        let picked: Vec<PathBuf> = discover(
            &root,
            &[
                "./test/sub/../a_test.dart".to_owned(),
                "other".to_owned(),
                "test/a_test.dart".to_owned(),
            ],
        )
        .expect("found")
        .into_iter()
        .map(|suite| suite.abs)
        .collect();
        assert_eq!(
            picked,
            [
                root.join("test/a_test.dart"),
                root.join("other/d_test.dart")
            ]
        );
        // The tool's own errors: a missing file, a selector query, an
        // empty test directory.
        assert!(discover(&root, &["test/missing_test.dart".to_owned()]).is_none());
        assert!(discover(&root, &["test/a_test.dart?name=x".to_owned()]).is_none());
        let empty = tempfile::tempdir().expect("tmp");
        fs::create_dir_all(empty.path().join("test")).expect("dir");
        assert!(discover(empty.path(), &[]).is_none());
    }

    /// A resolution skips its `pub get` only while every input pub reads
    /// is the one the previous `pub get` left; a member's pubspec edit, a
    /// path dependency's outside the workspace, or a deleted package root
    /// needs pub again. Pub cache entries are immutable.
    #[test]
    fn resolution_digest_covers_what_pub_reads() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().canonicalize().expect("canonical");
        let pkg = root.join("pkg");
        let dep = root.join("cache/dep");
        let local = root.join("local");
        fs::create_dir_all(pkg.join(".dart_tool")).expect("pkg");
        fs::create_dir_all(&dep).expect("dep");
        fs::create_dir_all(&local).expect("local");
        fs::write(pkg.join("pubspec.yaml"), "name: p").expect("pubspec");
        fs::write(pkg.join("pubspec.lock"), "packages: {}").expect("lock");
        fs::write(local.join("pubspec.yaml"), "name: local").expect("pubspec");
        fs::write(
            pkg.join(".dart_tool/package_config.json"),
            format!(
                r#"{{"configVersion":2,"packages":[{{"name":"p","rootUri":"../","packageUri":"lib/"}},{{"name":"dep","rootUri":"file://{}/","packageUri":"lib/"}},{{"name":"local","rootUri":"../../local/","packageUri":"lib/"}}],"pubCache":"file://{}","generator":"pub"}}"#,
                dep.display(),
                root.join("cache").display()
            ),
        )
        .expect("config");
        let first = resolution_digest(&pkg).expect("digest");
        assert_eq!(resolution_digest(&pkg).as_deref(), Some(first.as_str()));
        fs::write(dep.join("pubspec.yaml"), "name: dep").expect("pubspec");
        assert_eq!(
            resolution_digest(&pkg).as_deref(),
            Some(first.as_str()),
            "a pub cache entry is immutable"
        );
        fs::write(local.join("pubspec.yaml"), "name: local\n").expect("pubspec");
        let moved = resolution_digest(&pkg).expect("digest");
        assert_ne!(moved, first, "a path dependency's pubspec edit needs pub");
        fs::write(local.join("pubspec_overrides.yaml"), "x").expect("overrides");
        assert_ne!(resolution_digest(&pkg).as_deref(), Some(moved.as_str()));
        let first = resolution_digest(&pkg).expect("digest");
        fs::write(pkg.join("pubspec.yaml"), "name: p\n").expect("pubspec");
        let edited = resolution_digest(&pkg).expect("digest");
        assert_ne!(edited, first, "a member pubspec edit needs pub");
        fs::write(pkg.join("pubspec_overrides.yaml"), "x").expect("overrides");
        assert_ne!(resolution_digest(&pkg).as_deref(), Some(edited.as_str()));
        fs::remove_dir_all(&dep).expect("rm");
        assert_eq!(
            resolution_digest(&pkg),
            None,
            "a gone package root needs pub"
        );
    }

    #[test]
    fn pub_freshness_follows_the_tool() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path();
        let sdk = root.join("sdk");
        fs::create_dir_all(sdk.join("bin/cache")).expect("sdk");
        fs::write(sdk.join("bin/flutter"), "").expect("flutter");
        fs::write(
            sdk.join("bin/cache/flutter.version.json"),
            r#"{"frameworkVersion":"3.0.0"}"#,
        )
        .expect("version");
        let flutter = sdk.join("bin/flutter");
        let pkg = root.join("pkg");
        fs::create_dir_all(pkg.join(".dart_tool")).expect("pkg");
        let at = |path: &Path, secs: u64| {
            filetime::set_file_mtime(
                path,
                filetime::FileTime::from_unix_time(i64::try_from(secs).expect("small"), 0),
            )
            .expect("mtime");
        };
        fs::write(pkg.join("pubspec.yaml"), "name: p").expect("pubspec");
        fs::write(pkg.join("pubspec.lock"), "packages: {}").expect("lock");
        fs::write(
            pkg.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[],"generator":"pub"}"#,
        )
        .expect("config");
        fs::write(pkg.join(".dart_tool/version"), "3.0.0").expect("stamp");
        at(&pkg.join("pubspec.yaml"), 100);
        at(&pkg.join("pubspec.lock"), 200);
        at(&pkg.join(".dart_tool/package_config.json"), 200);
        assert_eq!(stale_resolution(&pkg, &flutter), None);
        // A newer pubspec, or another Flutter version, means the tool
        // would resolve — and the reason names which conjunct failed.
        at(&pkg.join("pubspec.yaml"), 300);
        assert_eq!(
            stale_resolution(&pkg, &flutter),
            Some("pubspec newer than lock/config — resolution stale (run flutter pub get)")
        );
        at(&pkg.join("pubspec.yaml"), 100);
        fs::write(pkg.join(".dart_tool/version"), "2.9.0").expect("stamp");
        assert_eq!(
            stale_resolution(&pkg, &flutter),
            Some("the resolution is from another Flutter — run flutter pub get")
        );
        // A configuration another generator wrote is left alone.
        fs::write(
            pkg.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[],"generator":"bazel"}"#,
        )
        .expect("config");
        assert_eq!(stale_resolution(&pkg, &flutter), None);
    }

    /// State delegations name the missing precondition, in the gate's own
    /// order: the pubspec, the resolved package configuration, the local
    /// `dart_test.yaml`, the global one.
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
        assert!(reason.contains("run flutter pub get"), "{reason}");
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
        // `dart_test.yaml` alone is not a precondition — `file_config`
        // gates the runner-only keys; `concurrency` is this runner's own
        // semantics and runs here.
        fs::write(root.join("dart_test.yaml"), "concurrency: 2\n").expect("write");
        assert_eq!(
            state_reason(root, false).as_deref(),
            None,
            "a resolved package with dart_test.yaml runs here"
        );
        fs::remove_file(root.join("dart_test.yaml")).expect("remove");
        assert_eq!(
            state_reason(root, true).as_deref(),
            Some("global dart_test config present")
        );
    }

    /// The `package:test` arguments the tool hands its runner: no color by
    /// default, the last `--timeout`/`--tags` value wins, names repeat,
    /// and the goldens and asset switches opt the grouped pass out.
    #[test]
    fn runner_args_match_the_tools_handoff() {
        let pass = [
            "--timeout=1x",
            "--timeout=2x",
            "--name=a",
            "--name=b",
            "--plain-name=p",
            "--tags=s",
            "--tags=t",
            "--exclude-tags=e",
            "--exclude-tags=f",
            "--run-skipped",
            "--ignore-timeouts",
            "--total-shards=4",
            "--shard-index=2",
        ]
        .map(str::to_owned);
        assert_eq!(
            runner_args(&pass, false).expect("args"),
            [
                "--no-color",
                "--timeout",
                "2x",
                "--ignore-timeouts",
                "--name",
                "a",
                "--name",
                "b",
                "--plain-name",
                "p",
                "--tags",
                "t",
                "--exclude-tags",
                "f",
                "--run-skipped",
                "--total-shards=4",
                "--shard-index=2",
                "--chain-stack-traces",
            ]
        );
        let colored = runner_args(&pass, true).expect("args");
        assert_eq!(colored.first().map(String::as_str), Some("--timeout"));
        assert!(runner_args(&["--update-goldens".to_owned()], false).is_none());
        assert!(runner_args(&["--no-test-assets".to_owned()], false).is_none());
    }

    /// Only the arguments that shape the compile or the tester reach the
    /// recipe probe.
    #[test]
    fn build_args_pick_the_shaping_flags() {
        let pass = [
            "--dart-define=A=1",
            "--dart-define-from-file=env.json",
            "--enable-experiment=x",
            "--flavor=f",
            "--track-widget-creation",
            "--no-enable-impeller",
            "--enable-hcpp",
            "--timeout=1x",
            "--name=a",
        ]
        .map(str::to_owned);
        assert_eq!(
            build_args(&pass),
            [
                "--dart-define=A=1",
                "--dart-define-from-file=env.json",
                "--enable-experiment=x",
                "--flavor=f",
                "--track-widget-creation",
                "--no-enable-impeller",
                "--enable-hcpp",
            ]
            .map(str::to_owned)
            .to_vec()
        );
    }

    /// The compact hint names the Dart SDK inside the Flutter SDK's cache.
    #[test]
    fn flutter_hints_name_the_cached_sdk() {
        assert_eq!(
            flutter_dart(Path::new("/sdk/bin/flutter")),
            PathBuf::from("/sdk/bin/cache/dart-sdk/bin/dart")
        );
    }

    /// `--impacted` bounds a change with no SDK configured: the semantic
    /// graph assembles against the Dart SDK bundled in the Flutter SDK the
    /// run executes, so the suite importing the changed library is selected
    /// and the suite importing nothing of the package (only `dart:io`, the
    /// shape of a platform-configuration check) is not. A Flutter SDK
    /// without its Dart SDK assembles no graph: nothing is bounded, and
    /// everything runs. The stamp a prior run recorded keeps the first
    /// call bounded; the second, against the SDK-less toolchain, passes
    /// the stamp and fails at assembly.
    #[test]
    fn impacted_selection_assembles_against_the_tools_sdk() {
        let tmp = tempfile::tempdir().expect("tmp");
        let base = tmp.path().canonicalize().expect("canonical");
        let put = |path: PathBuf, content: &str| {
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(path, content).expect("write");
        };
        // A Flutter SDK whose bundled Dart SDK is the synthetic
        // `dart:core`-only SDK the engine fixtures load.
        let tool = base.join("flutter");
        let bundled = tool.join("bin/cache/dart-sdk");
        put(tool.join("bin/flutter"), "");
        put(bundled.join("version"), "3.13.1\n");
        put(
            bundled.join("lib/libraries.json"),
            r#"{"vm": {"libraries": {"core": {"uri": "core/core.dart"}}}}"#,
        );
        put(
            bundled.join("lib/_internal/allowed_experiments.json"),
            r#"{"version": 1, "experimentSets": {"sdkExperiments": []}, "sdk": {"default": {"experimentSet": "sdkExperiments"}}, "packages": {}}"#,
        );
        // The package, committed, then `lib/a.dart` edited.
        let root = base.join("app");
        put(
            root.join("pubspec.yaml"),
            "name: app\nversion: 0.1.0\nenvironment:\n  sdk: ^3.5.0\n",
        );
        put(
            root.join("pubspec.lock"),
            "packages: {}\nsdks:\n  dart: \">=3.5.0 <4.0.0\"\n",
        );
        put(
            root.join(".dart_tool/package_config.json"),
            r#"{"configVersion": 2, "packages": [{"name": "app", "rootUri": "../", "packageUri": "lib/", "languageVersion": "3.5"}], "generator": "pub", "generatorVersion": "3.13.1"}"#,
        );
        put(root.join("lib/a.dart"), "class A {}\n");
        put(
            root.join("test/a_test.dart"),
            "import 'package:app/a.dart';\nvoid main() {}\n",
        );
        put(
            root.join("test/platform_test.dart"),
            "import 'dart:io';\nvoid main() {}\n",
        );
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .current_dir(&root)
                .env("GIT_AUTHOR_NAME", "fixture")
                .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
                .env("GIT_COMMITTER_NAME", "fixture")
                .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("git runs")
                .success();
            assert!(ok, "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "--no-verify", "-m", "fixture"]);
        put(root.join("lib/a.dart"), "class A2 {}\n");
        // A prior run's record: the selection below bounds itself against
        // it instead of falling back to the first-run full run.
        dartq_commands::impact::record_resolution_stamp(&root).expect("record the inputs");
        let selection = |toolchain: &Path| {
            let sdk = impact_sdk(
                None,
                Some(flutter_dart(&toolchain.join("bin/flutter")).as_path()),
            );
            dartq_commands::impact::impacted_tests(&root, sdk.as_deref(), "HEAD")
        };
        assert_eq!(selection(&tool), Ok(vec!["test/a_test.dart".to_owned()]));
        let bare = base.join("bare");
        put(bare.join("bin/flutter"), "");
        let reason = selection(&bare).expect_err("the full-run fallback");
        assert!(
            reason.starts_with("cannot assemble the workspace:"),
            "{reason}"
        );
    }

    /// Rows for suites the run replayed are stale by definition (recorded
    /// under a different execution shape): they are dropped; rows of suites
    /// that did execute, or that the run did not touch at all, survive.
    #[test]
    fn durations_purge_drops_only_replayed_rows() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = tmp.path().canonicalize().expect("canonical");
        let durations = root.join(".dart_tool/dartq/test/durations.json");
        fs::create_dir_all(durations.parent().expect("dir")).expect("dir");
        fs::write(
            &durations,
            br#"{"test/a_test.dart":4701,"test/b_test.dart":120,"test/c_test.dart":30}"#,
        )
        .expect("write");
        let replayed = [root.join("test/a_test.dart"), root.join("test/c_test.dart")];
        purge_replayed_durations(&root, &replayed);
        let millis: std::collections::BTreeMap<String, u64> =
            serde_json::from_slice(&fs::read(&durations).expect("read")).expect("json");
        assert_eq!(millis.len(), 1);
        assert_eq!(
            millis["test/b_test.dart"], 120,
            "dispatched suite keeps its row"
        );
        // A suite outside the package cannot forge a key.
        purge_replayed_durations(&root, &[PathBuf::from("/elsewhere/d_test.dart")]);
        let millis: std::collections::BTreeMap<String, u64> =
            serde_json::from_slice(&fs::read(&durations).expect("read")).expect("json");
        assert_eq!(millis.len(), 1);
        // No file, or nothing to drop, is a no-op.
        fs::remove_file(&durations).expect("rm");
        purge_replayed_durations(&root, &replayed);
        assert!(!durations.exists());
        purge_replayed_durations(&root, &[]);
    }
}
