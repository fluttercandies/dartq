//! The `dartq analyze` side of the resident server: find the daemon of the
//! request's key, start it when none is live, ask, and answer. A daemon
//! that cannot serve — a cooldown window after a hard failure, a start or
//! transport fault — falls to the per-run direct drive below before any
//! delegation: one analysis server, spawned and driven by this process
//! through the same [`crate::server::Launch`] the daemon serves (no
//! `dart`/dartdev wrapper in the chain), under the same memory gate. Only
//! what that drive cannot serve is an [`Outcome::PerRun`]: the caller runs
//! `dart analyze` per run, so the resident path can only make a run
//! faster, never fail it.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::path::{Path, PathBuf};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use crate::face::{Face, FaceMeta};
use crate::report::Report;
use crate::support::{Sdk, Support, support};
#[cfg(unix)]
use crate::{Files, SERVE_FLAG, Spec};

/// How long a fresh daemon may take to bind its socket.
#[cfg(unix)]
const BIND_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a failure marker sends runs straight to the per-run path.
#[cfg(unix)]
const FAILED_COOLDOWN: Duration = Duration::from_mins(10);
/// The most one answer may take once the request is written: covers the
/// daemon's own worst wait (the 30-minute job-gate lease wait of
/// `daemon::MEMORY_WAIT`) plus slack. A wedged daemon hits the deadline
/// and the caller falls back instead of hanging forever.
#[cfg(unix)]
const ANSWER_TIMEOUT: Duration = Duration::from_mins(35);

/// The most bytes one `Answer::Face` header may announce. The daemon's own
/// face cache caps payloads far below this (64 MiB), so a header claiming
/// more is corrupt or from a mismatched peer: the reader refuses it
/// instead of honoring an unbounded, wire-driven allocation. The daemon's
/// `face_header` refuses on the same line — an over-cap face is a
/// `NotServed`, never a panic.
#[cfg(unix)]
pub(crate) const MAX_FACE_BYTES: u64 = 1 << 30;

/// Reads one face payload of a header-announced `bytes`. `Ok(None)` is an
/// over-cap announcement: nothing is allocated and nothing is read — the
/// stream stays where the header ended and the caller takes its ordinary
/// failure path (the same outcome a short read produces). `usize::try_from`
/// keeps a 32-bit target honest; the cap makes it unreachable on 64-bit.
#[cfg(unix)]
fn read_face(reader: &mut impl std::io::Read, bytes: u32) -> std::io::Result<Option<Vec<u8>>> {
    if u64::from(bytes) > MAX_FACE_BYTES {
        return Ok(None);
    }
    let mut payload = vec![0u8; usize::try_from(bytes).unwrap_or(0)];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

/// One resident analysis request.
#[derive(Clone, Debug)]
pub struct Request {
    /// The `dart` binary the toolchain resolved.
    pub dart: PathBuf,
    /// The analysis targets, existing files or directories — the run's
    /// report aims (`dart analyze <paths>` semantics: a directory aim
    /// covers every file under it, a `.dart` file aim covers that file).
    pub targets: Vec<PathBuf>,
    /// The workspace roots the targets resolve under — what the resident
    /// server analyzes. They key the daemon, so two runs over the same
    /// workspace share one server regardless of the aims they name.
    pub roots: Vec<PathBuf>,
    pub packages: Option<PathBuf>,
    /// The server tree's RSS budget in bytes; `0` is unbounded.
    pub budget: u64,
    pub idle: Duration,
    /// `memory.max_percent`, the memory ledger's share.
    pub max_percent: u8,
    /// `memory.max_concurrent`, the job cap the server's slot declares.
    pub max_concurrent: u32,
    /// The shared-pool posture (`DARTQ_POOL` or `analyzer.pool.enabled`):
    /// `0` opts out — one daemon per worktree. `Some(cap)` asks for the
    /// pooled daemon (founding it when none is live), the cap being the
    /// most worktrees it serves; a refused join falls back to the
    /// worktree's own daemon.
    pub pool: Option<u32>,
    /// The warm-standby posture the spec carries (`analyzer.pool.
    /// warm_servers`): `0` is not-declared — the daemon's own default
    /// resolves (off since 0.1.23) — and `> 0` warm on; the spec has no
    /// off spelling (the `DARTQ_WARM_SERVERS` env stays that arm).
    pub warm: u32,
    /// How long an idle daemon keeps its standby (`analyzer.pool.
    /// warm_ttl_secs`); `0` is not-declared — the daemon's default.
    pub warm_ttl_secs: u32,
    /// The output face this run prints. `Some` asks the daemon for the
    /// rendered stdout bytes (the face path); `None` keeps the report
    /// line (the compat arm — the pooled join never carries one).
    pub face: Option<Face>,
    /// The face writer a daemon-less answer renders through — the one
    /// the daemon is handed (`None`: every ask goes to the daemon).
    pub renderer: Option<crate::FaceRenderer>,
    /// Ask the daemon for the per-leg timing breakdown — the
    /// `--metrics-json` surface. The legs arrive on a separate
    /// `Answer::Metrics` line and land in the face's `meta.legs`; a
    /// report-arm or per-run answer carries none.
    pub metrics: bool,
    /// `--no-queue`: the daemon's gates do not wait for this run. The
    /// caller's process-wide bypass cannot reach the daemon, which is
    /// another process, so the ask carries it.
    pub no_queue: bool,
    /// `--stats`: why the IDE did not answer goes to stderr.
    pub stats: bool,
}

/// The answer of the resident path.
#[derive(Debug)]
pub enum Outcome {
    /// dartdev's report, with the SDK version that produced it — and the
    /// per-leg timings when the ask carried `metrics` (`None` otherwise:
    /// the daemon ships the legs on its `Answer::Metrics` line, the
    /// direct drive assembles its own). `drive` marks the per-run
    /// direct-drive arm (the daemon never served this run): the caller's
    /// `--stats` wording and metrics `resident` flag ride it. `ide` names
    /// the IDE's answer ([`crate::ide`]): `ide`, or `ide+plugins` when the
    /// plugin rows came from the IDE session's plugin sidecar.
    Report {
        report: Report,
        sdk: Sdk,
        legs: Option<crate::face::Legs>,
        drive: bool,
        ide: Option<&'static str>,
    },
    /// The daemon-rendered face: the final stdout bytes and the counts
    /// the client finishes the run with, with the SDK that produced them.
    Face {
        stdout: Vec<u8>,
        meta: FaceMeta,
        sdk: Sdk,
    },
    /// The server was killed over the RSS budget, or never got its memory
    /// lease: the error the caller prints, with no per-run retry (it would
    /// hit the same budget, or wait for the same memory).
    Budget(String),
    /// Run `dart analyze` per run; `reason` is the one stderr line, `None`
    /// when the SDK is simply not served (no line).
    PerRun {
        reason: Option<String>,
        sdk: Option<Sdk>,
    },
}

/// Asks the resident server for `request`'s report.
#[must_use]
pub fn analyze(request: &Request) -> Outcome {
    let Some(sdk) = Sdk::of_dart(&request.dart) else {
        if let Some(why) = dartq_toolchain::shim_unanswered(&request.dart) {
            eprintln!(
                "dartq: {why}; `dart analyze` runs per run through {} on the SDK it picks (its path and version unknown to dartq); set DARTQ_DART to a dart executable to name the SDK",
                request.dart.display()
            );
        }
        // A pre-release SDK runs per run, and the IDE route with it: say
        // so where the route would have answered.
        #[cfg(unix)]
        if request.stats
            && let Some(root) = Sdk::root_of_dart(&request.dart)
            && crate::ide::mode_for(&request.roots) != crate::ide::Mode::Off
        {
            let version = std::fs::read_to_string(root.join("version")).unwrap_or_default();
            let reason = format!(
                "Dart {} is not a verified line (a pre-release)",
                version.trim()
            );
            eprintln!("dartq analyze: {}", ide_not_used(&reason, false));
        }
        return Outcome::PerRun {
            reason: None,
            sdk: None,
        };
    };
    let version = sdk.version.to_string();
    if support(&version) == Support::PerRun {
        return Outcome::PerRun {
            reason: None,
            sdk: Some(sdk),
        };
    }
    let roots: Result<Vec<PathBuf>, _> = request.roots.iter().map(std::fs::canonicalize).collect();
    let Ok(roots) = roots else {
        return Outcome::PerRun {
            reason: None,
            sdk: Some(sdk),
        };
    };
    if roots.is_empty() {
        return Outcome::PerRun {
            reason: None,
            sdk: Some(sdk),
        };
    }
    #[cfg(unix)]
    {
        served(request, sdk, version, roots)
    }
    #[cfg(not(unix))]
    {
        Outcome::PerRun {
            reason: None,
            sdk: Some(sdk),
        }
    }
}

/// The resident path of a served SDK over the canonical `roots`.
#[cfg(unix)]
fn served(request: &Request, sdk: Sdk, version: String, mut roots: Vec<PathBuf>) -> Outcome {
    // One daemon per workspace: the roots key the spec, so the spelling
    // must be order-free — sorted and deduplicated.
    roots.sort();
    roots.dedup();
    let roots = match plugin_roots(roots, &request.targets) {
        Ok(roots) => roots,
        Err(reason) => {
            return Outcome::PerRun {
                reason: request
                    .stats
                    .then(|| format!("dartq analyze: `dart analyze` runs per run: {reason}")),
                sdk: Some(sdk),
            };
        }
    };
    let pool = request.pool.is_some();
    // `.dart` file aims of one context that runs plugins pool in a daemon
    // of that context: the SDK-wide pool refuses them (its roots would
    // move the plugins' contexts), and a daemon per aim set would start a
    // server per edited file.
    let context = pool
        .then(|| {
            crate::sidecar::admit::file_context(
                &roots,
                crate::sidecar::build::rooted_collection(&version),
            )
        })
        .flatten()
        .filter(|_| !crate::sidecar::admit::plugin_free(&roots));
    let spec = Spec {
        sdk_root: sdk.root.clone(),
        sdk_version: version,
        roots,
        packages: request.packages.as_deref().map(absolute),
        budget: request.budget,
        idle_secs: request.idle.as_secs(),
        max_percent: request.max_percent,
        max_concurrent: request.max_concurrent,
        pool,
        max_roots: request.pool.unwrap_or(0),
        // The warm posture resolves daemon-side (env over spec over
        // default); the CLI passes the resolved YAML knobs through, `0`
        // meaning "not declared", never "off".
        warm: request.warm,
        warm_ttl_secs: request.warm_ttl_secs,
        plugin_sidecar: sidecar_switch(),
        context,
    };
    let aims: Vec<crate::Aim> = request
        .targets
        .iter()
        .map(|target| {
            if target.is_dir() {
                crate::Aim::Dir(target.clone())
            } else {
                crate::Aim::File(target.clone())
            }
        })
        .collect();
    // One read of the switch per run (the environment and up to two
    // `dartq.yaml` files).
    let ide = crate::ide::mode_for(&spec.roots);
    let outcome = resident(request, &spec, sdk, &aims, ide);
    if ide == crate::ide::Mode::Shadow {
        eprintln!(
            "dartq: ide-shadow: {}",
            shadow(request, &spec, &aims, &outcome)
        );
    }
    outcome
}

/// The resident path proper: the cold probe (no daemon up: an answer
/// with no server at all), the IDE (when the IDE face is on — ahead of a
/// live daemon, whose server then idles out sooner instead of holding a
/// second copy of the analysis the IDE already has; [`from_ide`] says
/// when the IDE's first analysis is waited for), the live daemon, then
/// the daemon started — and the per-run arms past it.
#[cfg(unix)]
fn resident(
    request: &Request,
    spec: &Spec,
    sdk: Sdk,
    aims: &[crate::Aim],
    ide: crate::ide::Mode,
) -> Outcome {
    let face = request.face.clone();
    let metrics = request.metrics;
    let no_queue = request.no_queue;
    let asked = if spec.pool {
        let mut own = spec.clone();
        own.pool = false;
        own.context = None;
        if up(&own.dir()) {
            if let Some(outcome) = from_ide(request, spec, &sdk, aims, ide) {
                return outcome;
            }
            // A worktree the pool refused runs its own daemon, and
            // keeps it while it lives: re-asking the pool would queue
            // every request behind the pool's own work just to be
            // refused again. Once the daemon idles out, the next run
            // asks the pool first.
            ask_gated(&own, aims, face.as_ref(), metrics, no_queue)
        } else if let Some(answered) = cold(spec, aims, face.as_ref(), request.renderer) {
            // No daemon of either kind: the pooled daemon a join would
            // found would answer from its cold probe — answered here.
            Ok(answered)
        } else if let Some(outcome) = from_ide(request, spec, &sdk, aims, ide) {
            return outcome;
        } else if no_queue && gate_waiting(&spec.dir()) {
            // As in `ask`: the run drives its own server rather than
            // queue behind the pooled daemon's ask, or stand up a
            // second resident for these roots.
            Err("the pooled analyzer waits at the job gate".into())
        } else {
            // The pool-first path: join the live pooled daemon, or
            // found it. A refused join falls back to this worktree's
            // own daemon — started on demand, never silently a second
            // pooled server.
            match pool_join(spec, aims, face.as_ref(), metrics, no_queue) {
                Some(PoolAnswer::Report { report, legs }) => {
                    return Outcome::Report {
                        report,
                        sdk,
                        legs,
                        drive: false,
                        ide: None,
                    };
                }
                Some(PoolAnswer::Face { stdout, meta }) => {
                    return Outcome::Face { stdout, meta, sdk };
                }
                Some(PoolAnswer::Budget(message)) => return Outcome::Budget(message),
                // A refused join or a transport failure alike falls
                // to the worktree's own daemon — `None` and
                // `Unavailable` are one path. A yielded pooled server
                // is the same: the worktree's own daemon re-queues
                // the job.
                Some(PoolAnswer::Unavailable) | None => {
                    ask_gated(&own, aims, face.as_ref(), metrics, no_queue)
                }
            }
        }
    } else if let Some(answered) = cold(spec, aims, face.as_ref(), request.renderer) {
        Ok(answered)
    } else if let Some(outcome) = from_ide(request, spec, &sdk, aims, ide) {
        return outcome;
    } else {
        ask_gated(spec, aims, face.as_ref(), metrics, no_queue)
    };
    match asked {
        Ok(Answered::Report { report, legs }) => Outcome::Report {
            report,
            sdk,
            legs,
            drive: false,
            ide: None,
        },
        Ok(Answered::Face { stdout, meta }) => Outcome::Face { stdout, meta, sdk },
        Ok(Answered::Budget(message)) => Outcome::Budget(message),
        // `Yielded` is handled inside `ask_gated`'s re-queue loop; a
        // bare `ask` (the pool path) maps it to `Unavailable` there.
        // `NotServed` keeps the child: the aims fall outside the roots'
        // one analysis context, and the child builds the file's own
        // context root exactly as the oracle does — a fresh server over
        // the same roots would not.
        Ok(Answered::Yielded | Answered::NotServed) => Outcome::PerRun {
            reason: None,
            sdk: Some(sdk),
        },
        // The daemon cannot serve, but the SDK and roots it resolved
        // are serveable facts: drive one server directly, per run —
        // the dartdev child only if even that fails. The drive runs
        // under the worktree's own spelling (`pool` off) so its
        // cache-dir peak-key fallback is the own-daemon family's.
        unserved @ (Ok(Answered::Cooling) | Err(_)) => {
            let mut own = spec.clone();
            own.pool = false;
            own.context = None;
            direct_drive(&own, &sdk, aims, metrics, unserved.err())
        }
    }
}

/// The IDE's report when the IDE face is on (`dartq ide enable`, or
/// `DARTQ_IDE=1`) and the IDE session proves it ([`crate::ide`]); `None`
/// sends the run on its way, with the IDE's refusal on stderr under
/// `--stats`. A session still in its first analysis is waited out unless
/// a daemon whose live server holds these roots is up (the run's own or
/// the pooled one: it answers at once, from memory it already holds),
/// the run waits for nothing (`--no-queue`), or the session's shared
/// wait ran out ([`first_analysis_deadline`]). An answer marks the
/// daemons up over these roots, so they idle out sooner
/// ([`crate::daemon`]).
#[cfg(unix)]
fn from_ide(
    request: &Request,
    spec: &Spec,
    sdk: &Sdk,
    aims: &[crate::Aim],
    ide: crate::ide::Mode,
) -> Option<Outcome> {
    if ide != crate::ide::Mode::On {
        return None;
    }
    let dirs = daemon_dirs(spec);
    let warm = dirs.iter().any(|dir| hot(dir, &spec.roots));
    let waited = std::cell::Cell::new(false);
    let deadline = || {
        let deadline = wait_deadline(request.no_queue, warm, || {
            let (folder, _) = crate::ide::serving_folder(aims)?;
            first_analysis_deadline(
                crate::ide::waiting_since(&folder)?,
                std::io::IsTerminal::is_terminal(&std::io::stderr()),
            )
        });
        waited.set(deadline.is_some());
        deadline
    };
    let answered = settled_ide(
        deadline,
        |timeout| ide_report(spec, sdk, aims, timeout),
        |left| {
            eprintln!(
                "dartq analyze: waiting for the IDE to finish its first analysis \
                 (up to {} more; --no-queue skips the wait)",
                minutes(left)
            );
        },
        Instant::now,
        std::thread::sleep,
    );
    if waited.get()
        && answered
            .as_ref()
            .is_err_and(|reason| reason == crate::ide::FIRST_ANALYSIS)
    {
        eprintln!(
            "dartq analyze: the IDE's first analysis outlasted the wait — analyzing without it \
             (later runs do not wait for this IDE session)"
        );
    }
    match answered {
        Ok((report, plugins)) => {
            mark_ide_answered(&dirs, &spec.roots);
            Some(Outcome::Report {
                report,
                sdk: sdk.clone(),
                legs: None,
                drive: false,
                ide: Some(if plugins { "ide+plugins" } else { "ide" }),
            })
        }
        Err(reason) => {
            if request.stats {
                eprintln!("dartq analyze: {}", ide_not_used(&reason, warm));
            }
            None
        }
    }
}

/// The daemon directories that may serve `spec`'s roots: the run's own,
/// then — pooled — the pool's.
#[cfg(unix)]
fn daemon_dirs(spec: &Spec) -> Vec<PathBuf> {
    let mut own = spec.clone();
    own.pool = false;
    own.context = None;
    let mut dirs = vec![own.dir()];
    if spec.pool {
        dirs.push(spec.dir());
    }
    dirs
}

/// Touches the IDE marker of every daemon in `dirs` that is up with a
/// server over `roots`, or up as the run's own (`dirs[0]`).
#[cfg(unix)]
fn mark_ide_answered(dirs: &[PathBuf], roots: &[PathBuf]) {
    for (index, dir) in dirs.iter().enumerate() {
        if up(dir) && (index == 0 || serves(dir, roots)) {
            let _ = std::fs::write(Files::of(dir).ide_answered, b"");
        }
    }
}

/// When the wait for the IDE's first analysis ends: never begun under
/// `--no-queue` or beside a warm daemon (`budget` not even asked, so no
/// session wait starts), else `budget`'s.
#[cfg(unix)]
fn wait_deadline(
    no_queue: bool,
    warm: bool,
    budget: impl FnOnce() -> Option<Instant>,
) -> Option<Instant> {
    if no_queue || warm { None } else { budget() }
}

/// The end of one IDE session's shared first-analysis wait begun at
/// `since`, as an instant of this run, or `None` once it passed:
/// [`FIRST_ANALYSIS_WAIT`] for a person at a terminal, who sees the
/// notes, [`UNATTENDED_WAIT`] for an agent or a script.
#[cfg(unix)]
fn first_analysis_deadline(since: std::time::SystemTime, terminal: bool) -> Option<Instant> {
    let bound = if terminal {
        FIRST_ANALYSIS_WAIT
    } else {
        UNATTENDED_WAIT
    };
    let end = since + bound;
    let left = end.duration_since(std::time::SystemTime::now()).ok()?;
    (!left.is_zero()).then(|| Instant::now() + left)
}

/// `left` as the notes say it: whole minutes, or seconds under one.
#[cfg(unix)]
fn minutes(left: Duration) -> String {
    if left >= Duration::from_mins(1) {
        format!("{} min", left.as_secs().div_ceil(60))
    } else {
        format!("{} s", left.as_secs().max(1))
    }
}

/// The `--stats` line of a run the IDE did not answer: why, and what to
/// do about it.
#[cfg(unix)]
fn ide_not_used(reason: &str, warm: bool) -> String {
    let mut line = format!("ide not used: {reason}");
    if warm && reason == crate::ide::FIRST_ANALYSIS {
        line.push_str(" (the warm resident analyzer answers instead)");
        return line;
    }
    let mut steps: Vec<&str> = reason
        .split("; ")
        .filter_map(crate::ide::next_step)
        .collect();
    steps.sort_unstable();
    steps.dedup();
    if !steps.is_empty() {
        line.push_str(" — next: ");
        line.push_str(&steps.join("; "));
    }
    line
}

/// How long the runs at a terminal wait, all told, for an IDE session
/// still in its first analysis: past a large workspace's cold open
/// (about four minutes), so a run does not pay the wait and then a cold
/// analysis of its own beside the IDE's. The wait ends early the moment
/// the session answers, refuses for another reason, or is gone.
#[cfg(unix)]
const FIRST_ANALYSIS_WAIT: Duration = Duration::from_mins(10);
/// The same bound for runs without a terminal (agents, CI): the wait
/// alone stays below the two-minute timeout agents commonly give a
/// command, so a run that the IDE answers within it is not killed
/// waiting; a run whose wait runs out still analyzes on its own after
/// it, which can take that run past such a timeout.
#[cfg(unix)]
const UNATTENDED_WAIT: Duration = Duration::from_secs(90);
/// How often the waiting run asks again.
#[cfg(unix)]
const FIRST_ANALYSIS_POLL: Duration = Duration::from_millis(500);
/// How often the waiting run says it still waits.
#[cfg(unix)]
const FIRST_ANALYSIS_NOTE: Duration = Duration::from_mins(1);

/// The IDE's answer, waiting until `deadline` (`None`: not at all — asked
/// only once the session says it is in its first analysis) for a
/// session that has not finished its first analysis: a run that starts
/// its own server instead analyzes the same workspace a second time
/// beside it, doubling the memory and the CPU while both run. `ask`
/// takes the longest it may wait for its answer: past the first ask,
/// what is left before `deadline` — the bound is wall-clock, asks
/// included. `note` sees the time left when the wait begins and once a
/// minute after. Any other answer returns at once.
#[cfg(unix)]
fn settled_ide<T>(
    deadline: impl FnOnce() -> Option<Instant>,
    mut ask: impl FnMut(Duration) -> Result<T, String>,
    mut note: impl FnMut(Duration),
    now: impl Fn() -> Instant,
    mut sleep: impl FnMut(Duration),
) -> Result<T, String> {
    let pending = |answer: &Result<T, String>| {
        answer
            .as_ref()
            .is_err_and(|reason| reason == crate::ide::FIRST_ANALYSIS)
    };
    let mut answer = ask(crate::ide::ANSWER_TIMEOUT);
    if !pending(&answer) {
        return answer;
    }
    let Some(deadline) = deadline() else {
        return answer;
    };
    let mut noted: Option<Instant> = None;
    while pending(&answer) {
        let at = now();
        let left = deadline.saturating_duration_since(at);
        if left.is_zero() {
            break;
        }
        if noted.is_none_or(|noted| at.duration_since(noted) >= FIRST_ANALYSIS_NOTE) {
            note(left);
            noted = Some(at);
        }
        sleep(FIRST_ANALYSIS_POLL.min(left));
        let left = deadline.saturating_duration_since(now());
        if left.is_zero() {
            break;
        }
        answer = ask(left.min(crate::ide::ANSWER_TIMEOUT));
    }
    answer
}

/// The IDE's report over the run's one workspace root, with whether its
/// plugin rows came from the session's plugin sidecar.
#[cfg(unix)]
fn ide_report(
    spec: &Spec,
    sdk: &Sdk,
    aims: &[crate::Aim],
    timeout: Duration,
) -> Result<(Report, bool), String> {
    // The IDE route's floor: the first SDK whose server loads
    // `analysis_server_plugin` plugins (the proxy itself answers only for
    // the lines it was verified on).
    if sdk.version < crate::support::PLUGINS {
        return Err(format!(
            "Dart {} predates the IDE route ({})",
            sdk.version,
            crate::support::PLUGINS
        ));
    }
    if spec.packages.is_some() {
        return Err("the run overrides the package config".into());
    }
    let (folder, aims) = crate::ide::serving_folder(aims).ok_or_else(|| {
        format!(
            "no IDE session serves {}",
            spec.roots
                .first()
                .map_or_else(String::new, |root| root.display().to_string())
        )
    })?;
    // The IDE answers for a folder no plugin runs over, or one whose
    // plugins its sidecar runs over the folder: aims other than the
    // folder itself are answered only when no plugin runs over them
    // either ([`plugin_roots`]), and only from a plugin-free folder.
    let paths: Vec<PathBuf> = aims
        .iter()
        .map(|aim| match aim {
            crate::Aim::Dir(path) | crate::Aim::File(path) => path.clone(),
        })
        .collect();
    let whole = paths == std::slice::from_ref(&folder);
    if !whole && !crate::sidecar::admit::plugin_free(&paths) {
        return Err(
            "the targets run analyzer plugins over other roots than the IDE workspace".into(),
        );
    }
    let (report, plugins) = crate::ide::ask_with_plugins(&folder, &aims, sdk, timeout)?;
    if plugins && !whole {
        return Err("the IDE workspace's plugins run over other roots than the targets".into());
    }
    Ok((report, plugins))
}

/// The `DARTQ_IDE=shadow` verdict: the IDE's answer against the one this
/// run prints — the report itself, or the face bytes rendered from the
/// IDE's report through the same writer.
#[cfg(unix)]
fn shadow(request: &Request, spec: &Spec, aims: &[crate::Aim], outcome: &Outcome) -> String {
    let verdict = match outcome {
        Outcome::Report { report, sdk, .. } => {
            ide_report(spec, sdk, aims, crate::ide::ANSWER_TIMEOUT)
                .map(|(ide, _)| compare(report, &ide))
        }
        Outcome::Face { stdout, meta, sdk } => match (request.renderer, request.face.as_ref()) {
            (Some(render), Some(face)) => ide_report(spec, sdk, aims, crate::ide::ANSWER_TIMEOUT)
                .map(|(ide, _)| {
                    let rows: Vec<&crate::Row> = ide.rows.iter().collect();
                    let rendered = render(&rows, face);
                    if rendered.bytes != *stdout {
                        Err(format!(
                            "the rendered faces differ ({} official bytes, {} from the IDE)",
                            stdout.len(),
                            rendered.bytes.len()
                        ))
                    } else if ide.priority_errors != meta.priority_errors as usize {
                        Err(format!(
                            "priority errors {} official, {} from the IDE",
                            meta.priority_errors, ide.priority_errors
                        ))
                    } else {
                        Ok(())
                    }
                }),
            _ => Err("no face writer renders the IDE's report".into()),
        },
        _ => Err("the official answer runs per run".into()),
    };
    match verdict {
        Ok(Ok(())) => "match".into(),
        Ok(Err(summary)) => format!("mismatch {summary}"),
        Err(reason) => format!("unavailable {reason}"),
    }
}

/// Two reports row for row, with the first difference named.
#[cfg(unix)]
fn compare(official: &Report, ide: &Report) -> Result<(), String> {
    if official.priority_errors != ide.priority_errors {
        return Err(format!(
            "priority errors {} official, {} from the IDE",
            official.priority_errors, ide.priority_errors
        ));
    }
    let first = official
        .rows
        .iter()
        .zip(&ide.rows)
        .position(|(a, b)| a != b)
        .or_else(|| {
            (official.rows.len() != ide.rows.len()).then(|| official.rows.len().min(ide.rows.len()))
        });
    match first {
        None => Ok(()),
        Some(at) => {
            let name = |rows: &[crate::Row]| {
                rows.get(at).map_or_else(
                    || "nothing".to_owned(),
                    |row| {
                        format!(
                            "{}:{} {}",
                            row.location.file,
                            row.location.start_line.unwrap_or(0),
                            row.code
                        )
                    },
                )
            };
            Err(format!(
                "{} official rows, {} from the IDE; row {at}: {} vs {}",
                official.rows.len(),
                ide.rows.len(),
                name(&official.rows),
                name(&ide.rows)
            ))
        }
    }
}

/// The daemon-less answer: with no daemon up, the cold probe a fresh
/// daemon would run ([`crate::daemon::answer_cold`]) runs here, and a hit
/// answers without starting one. `None` sends the ask to the daemon —
/// always under `DARTQ_CLIENT_PROBE=0`.
#[cfg(unix)]
fn cold(
    spec: &Spec,
    aims: &[crate::Aim],
    face: Option<&Face>,
    renderer: Option<crate::FaceRenderer>,
) -> Option<Answered> {
    if std::env::var("DARTQ_CLIENT_PROBE").is_ok_and(|value| value.trim() == "0") || up(&spec.dir())
    {
        return None;
    }
    let wire = crate::daemon::answer_cold(spec, aims, face, renderer?)?;
    let (head, body) = wire.pieces();
    read_answer(&mut std::io::BufReader::new(std::io::Read::chain(
        head, body,
    )))
    .ok()
}

/// The analysis roots that answer `targets` with the plugin rows
/// `dart analyze <targets>` reports — `roots` (the scope's), unless a
/// plugin may run over either set ([`crate::sidecar::admit::plugins`]),
/// and then the targets themselves, the `included` set `dart analyze`
/// hands its server: its contexts are then the oracle's, and so is every
/// key the roots shape (the daemon, the answer record, the library
/// cache). `Err` names why no resident answer is proven: the targets'
/// contexts may each run a plugin isolate, and `dart analyze` reports
/// the rows of whichever settles first. With the roots the targets
/// already, the locator's own contexts are counted here, for a few
/// stats; what lies below them is the daemon's to read off its
/// freshness snapshot.
#[cfg(unix)]
fn plugin_roots(roots: Vec<PathBuf>, targets: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    use crate::sidecar::admit::{Plugins, one_context, plugin_free, plugins_walked};

    let Ok(mut aimed) = targets
        .iter()
        .map(std::fs::canonicalize)
        .collect::<Result<Vec<_>, _>>()
    else {
        return Ok(roots);
    };
    aimed.sort();
    aimed.dedup();
    if roots == aimed && one_context(&aimed) {
        return Ok(roots);
    }
    match plugins_walked(&aimed) {
        Plugins::None if roots == aimed || plugin_free(&roots) => Ok(roots),
        Plugins::None | Plugins::One(_) => Ok(aimed),
        Plugins::Unproven(reason) => Err(reason),
    }
}

/// The client's `DARTQ_PLUGIN_SIDECAR`: `0` off, `1` on, anything else
/// unset.
pub(crate) fn sidecar_switch() -> Option<bool> {
    match std::env::var("DARTQ_PLUGIN_SIDECAR").ok()?.trim() {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

fn absolute(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// How long the direct drive may wait at the memory gate: the daemon's own
/// lease bound, so a one-shot waiter gets every honest wait a daemon-start
/// waiter gets.
#[cfg(unix)]
const GATE_WAIT: Duration = Duration::from_mins(30);

/// The per-run direct drive: one analysis server, spawned by this process
/// under the same [`crate::server::Launch`] the daemon serves — the SDK's
/// own snapshot against the resolved roots, no `dart`/dartdev wrapper in
/// the chain — analyzed to completion, scoped to `aims`, and shut down.
/// The dartdev cost class (`dart analyze`'s wrapper process, its envelope
/// re-parse) is what this arm exists to skip: a run the daemon cannot
/// serve still cold-starts at the server's own wall, the dana-class cold.
///
/// `daemon_fault` is why the daemon did not serve (the stderr line's first
/// half; `None` on a silent cooldown). `metrics` carries the ask's
/// `--metrics-json` flag: a metrics ask gets the drive's own legs on the
/// report it returns. The drive holds the same `AnalysisServer` ledger
/// lease a daemon server-start holds — same gate, same sizing history
/// over the same peak key — so concurrent one-shots serialize under
/// `memory.max_concurrent` exactly as daemon starts do.
#[cfg(unix)]
fn direct_drive(
    spec: &Spec,
    sdk: &Sdk,
    aims: &[crate::Aim],
    metrics: bool,
    daemon_fault: Option<String>,
) -> Outcome {
    use dartq_toolchain::ledger::{self, Face};

    let launch = crate::server::Launch {
        sdk: sdk.clone(),
        packages: spec.packages.clone(),
    };
    let peak_key = crate::daemon::repo_key(&spec.roots)
        .unwrap_or_else(|| spec.cache_dir().display().to_string());
    let (bytes, sized) = ledger::sizing_with_source(&peak_key, Face::AnalysisServer, None);
    let mut lease = match ledger::acquire(
        direct_lease_request(&peak_key, spec, bytes, sized),
        bytes,
        spec.max_percent,
        std::time::Instant::now() + GATE_WAIT,
        |text| eprintln!("{text}"),
    ) {
        Ok(lease) => lease,
        // A per-run analysis would wait on the same host.
        Err(error @ ledger::Error::Host { .. }) => return Outcome::Budget(error.to_string()),
        Err(error) => {
            return Outcome::PerRun {
                reason: fallback_line(
                    daemon_fault,
                    Some(format!(
                        "the direct server never got its memory lease: {error}"
                    )),
                ),
                sdk: Some(sdk.clone()),
            };
        }
    };
    let budget = (spec.budget > 0).then_some(spec.budget);
    let drive_started = std::time::Instant::now();
    // One answer and the child exits: no later deletion for overlays to
    // take in place.
    let started = crate::server::Server::start(&launch, &spec.roots, None, false, budget, || false);
    let server = match started {
        Ok(server) => server,
        // A budget kill is not retried per run: the child would need the
        // same memory the ledger just refused — the daemon arm's own rule.
        Err(fault @ crate::server::Fault::Budget { .. }) => {
            return Outcome::Budget(fault.to_string());
        }
        Err(fault) => {
            return Outcome::PerRun {
                reason: fallback_line(daemon_fault, Some(fault.to_string())),
                sdk: Some(sdk.clone()),
            };
        }
    };
    if let Some(lease) = lease.as_mut() {
        lease.track(server.pid());
    }
    let rendering = std::time::Instant::now();
    let report = server.report_scoped(aims);
    let report_ms = u64::try_from(rendering.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (server_spawn_ms, roots_ms, first_pass_ms) = server.metrics_legs();
    let peak = server.peak();
    server.shutdown();
    if let Some(mut lease) = lease {
        lease.record_peak(&peak_key, peak);
    }
    match report {
        Some(report) => Outcome::Report {
            legs: metrics.then(|| crate::face::Legs {
                server_spawn_ms,
                roots_ms,
                first_pass_ms,
                report_ms,
                total_ms: u64::try_from(drive_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                diagnostics: report.rows.len() as u64,
                max_rss_bytes: peak,
                ..crate::face::Legs::default()
            }),
            report,
            sdk: sdk.clone(),
            drive: true,
            ide: None,
        },
        // The aims fall outside the roots' one analysis context (the
        // `NotServed` case): the child builds the file's own context root
        // exactly as the oracle does — silently, as that arm always was.
        None => Outcome::PerRun {
            reason: None,
            sdk: Some(sdk.clone()),
        },
    }
}

/// The direct drive's lease request: the `AnalysisServer` face, a slot
/// under the run's own job cap, and the peak key the daemon's servers of
/// the same roots book under — one gate, one sizing history, never a
/// second ungated server per run. Pure: the bytes and `sized` legs are
/// the caller's `sizing_with_source` answer.
#[cfg(unix)]
fn direct_lease_request(
    peak_key: &str,
    spec: &Spec,
    bytes: u64,
    sized: bool,
) -> dartq_toolchain::ledger::Request {
    dartq_toolchain::ledger::Request {
        face: dartq_toolchain::ledger::Face::AnalysisServer,
        label: spec
            .roots
            .first()
            .map(|root| root.display().to_string())
            .unwrap_or_default(),
        bytes,
        pid: None,
        // No graceful release handle: a one-shot dies with its user, and
        // the ledger's dead scan reaps the booking — the same posture as
        // the `dart analyze` child it replaces, which offers none either.
        release: None,
        slot: true,
        cap: dartq_toolchain::ledger::cap(spec.max_concurrent),
        sized,
        peak_key: Some(peak_key.to_owned()),
        source_bytes: None,
    }
}

/// The per-run fallback's stderr line: why the daemon did not serve, and
/// — when the direct drive ran — why it too fell short. `None` keeps the
/// silent fallback the cooling arm always had.
#[cfg(unix)]
fn fallback_line(daemon_fault: Option<String>, drive_fault: Option<String>) -> Option<String> {
    match (daemon_fault, drive_fault) {
        (None, None) => None,
        (Some(daemon), None) => Some(format!(
            "dartq analyze: resident analyzer unavailable ({daemon}) — running dart analyze"
        )),
        (None, Some(drive)) => Some(format!(
            "dartq analyze: the direct analysis server failed ({drive}) — running dart analyze"
        )),
        (Some(daemon), Some(drive)) => Some(format!(
            "dartq analyze: resident analyzer unavailable ({daemon}); \
             the direct server failed too ({drive}) — running dart analyze"
        )),
    }
}

/// Whether the daemon of `dir` is up: its state names a live pid and its
/// socket file exists. No connection is made — a probe connection counts
/// as a request and would hold the daemon past its idle timeout. A stale
/// answer is harmless: the ask then starts the daemon as usual.
#[cfg(unix)]
fn up(dir: &Path) -> bool {
    crate::daemon_pid(dir).is_some() && Files::of(dir).socket.exists()
}

/// Whether the daemon of `dir` is up with its analysis server alive over
/// every one of `roots`: an ask answers from memory the server already
/// holds.
#[cfg(unix)]
fn hot(dir: &Path, roots: &[PathBuf]) -> bool {
    up(dir)
        && std::fs::read_to_string(Files::of(dir).server_pid)
            .ok()
            .and_then(|pid| pid.trim().parse().ok())
            .is_some_and(dartq_toolchain::proc::alive)
        && serves(dir, roots)
}

/// Whether the daemon of `dir` published a live server over every one of
/// `roots` (`Files::served`).
#[cfg(unix)]
fn serves(dir: &Path, roots: &[PathBuf]) -> bool {
    std::fs::read(Files::of(dir).served)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<PathBuf>>(&bytes).ok())
        .is_some_and(|served| roots.iter().all(|root| served.contains(root)))
}

#[cfg(unix)]
enum Answered {
    /// The daemon's report, with the metrics line's legs when the ask
    /// carried `metrics` (`None` when it did not).
    Report {
        report: Report,
        legs: Option<crate::face::Legs>,
    },
    /// The face answer's payload and counts.
    Face {
        stdout: Vec<u8>,
        meta: FaceMeta,
    },
    Budget(String),
    Cooling,
    /// The aims fall outside the daemon's one analysis context (a
    /// `.dart` file aim the options exclude or the roots do not reach): a
    /// silent per-run fallback — no stderr line.
    NotServed,
    /// The growth brake fired mid-answer: the daemon killed its server,
    /// freed its lease and recorded the observed peak. The client
    /// re-queues behind the job gate — FIFO — and retries the ask once
    /// admitted; never a per-run fallback (it would need the same
    /// memory).
    Yielded,
}

/// How long the client keeps re-queuing on `Answer::Yield`: the gate
/// deadline the daemon's own lease wait uses, so a memory-tight host
/// gets every honest wait, and a host that never frees still bounds.
#[cfg(unix)]
const YIELD_REQUEUE: Duration = Duration::from_mins(30);

/// [`ask`] with the growth brake's re-queue: an `Answer::Yield` means the
/// daemon's server was the youngest heavy holder on a critically low host
/// and has been killed with its peak recorded — the client waits a beat,
/// then re-issues the whole ask (the daemon's `lease_slot` re-enters the
/// job gate FIFO; its notes stream to stderr as usual). Bounded by
/// [`YIELD_REQUEUE`] — past it the run is a [`Outcome::Budget`]-shaped
/// failure, never a per-run `dart analyze`, which would need the same
/// memory the ledger just refused.
#[cfg(unix)]
fn ask_gated(
    spec: &Spec,
    aims: &[crate::Aim],
    face: Option<&Face>,
    metrics: bool,
    no_queue: bool,
) -> Result<Answered, String> {
    let deadline = std::time::Instant::now() + YIELD_REQUEUE;
    let mut yields = 0u32;
    loop {
        match ask(spec, aims, face, metrics, no_queue)? {
            Answered::Yielded => {
                yields += 1;
                if std::time::Instant::now() + Duration::from_millis(500) >= deadline {
                    return Ok(Answered::Budget(format!(
                        "dartq analyze: host memory stayed critically low through {yields} yields — \
                         the analyzer never got its memory back"
                    )));
                }
                if yields == 1 {
                    let free = dartq_toolchain::ledger::available_memory().map_or_else(
                        || "low memory".into(),
                        |bytes| format!("{:.1} GB free", bytes as f64 / f64::from(1u32 << 30)),
                    );
                    eprintln!(
                        "dartq analyze: the analyzer yielded to keep the machine alive ({free}); \
                         re-queuing {} behind the job gate",
                        spec.roots
                            .first()
                            .map(|root| root.display().to_string())
                            .unwrap_or_default()
                    );
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            other => return Ok(other),
        }
    }
}

/// A pooled join's three ways out.
#[cfg(unix)]
enum PoolAnswer {
    /// The pooled daemon's report, legs as in [`Answered::Report`].
    Report {
        report: Report,
        legs: Option<crate::face::Legs>,
    },
    Face {
        stdout: Vec<u8>,
        meta: FaceMeta,
    },
    Budget(String),
    /// No pooled serving happened: the join was refused at capacity, the
    /// pooled daemon never materialized, or the aims are not the pool's
    /// to answer — the caller falls back to the worktree's own daemon.
    Unavailable,
}

/// The opt-in pool path: connect to the pooled daemon — or elect-start
/// it (the requesting spec carries `pool`), then ask. The pooled spec's
/// directory key drops the roots, so every compatible worktree lands on
/// the same daemon directory and the same `elect.lock` election; no
/// registry file is needed. A connection that dies or a join the daemon
/// refuses answers [`PoolAnswer::Unavailable`], never a second pooled
/// analyzer.
#[cfg(unix)]
fn pool_join(
    spec: &Spec,
    aims: &[crate::Aim],
    face: Option<&Face>,
    metrics: bool,
    no_queue: bool,
) -> Option<PoolAnswer> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    use crate::daemon::Answer;

    let dir = spec.dir();
    let files = Files::of(&dir);
    if let Ok(meta) = std::fs::metadata(&files.failed)
        && meta
            .modified()
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age < FAILED_COOLDOWN)
    {
        return Some(PoolAnswer::Unavailable);
    }
    let stream = match UnixStream::connect(&files.socket) {
        Ok(stream) => stream,
        Err(_) => start(spec, &dir, &files).ok()?,
    };
    // A wedged daemon gets a bounded answer window: the read deadline is
    // the same `ANSWER_TIMEOUT` the unpooled ask uses.
    stream.set_read_timeout(Some(ANSWER_TIMEOUT)).ok();
    let line = ask_line(&spec.roots, aims, face, metrics, no_queue);
    (&stream).write_all(&line).ok()?;
    let mut reader = BufReader::new(&stream);
    let mut answer = String::new();
    let mut legs = None;
    loop {
        answer.clear();
        reader.read_line(&mut answer).ok()?;
        match serde_json::from_str::<Answer>(&answer) {
            Ok(Answer::Note(note)) => eprintln!("{note}"),
            Ok(Answer::Metrics(found)) => legs = Some(found),
            Ok(Answer::Report(report)) => {
                return Some(PoolAnswer::Report {
                    report,
                    legs: legs.take(),
                });
            }
            Ok(Answer::Face { meta, bytes }) => {
                let mut meta = *meta;
                meta.legs = legs.take();
                let stdout = read_face(&mut reader, bytes).ok()?;
                return Some(PoolAnswer::Face {
                    stdout: stdout?,
                    meta,
                });
            }
            Ok(Answer::Budget(message)) => return Some(PoolAnswer::Budget(message)),
            // A refused join or a serving fault alike is the caller's own
            // daemon — the pool never silently spawns a second analyzer.
            // A yielded pooled server is the same path: the worktree's
            // own daemon re-queues the job.
            Ok(Answer::NotServed | Answer::Yield | Answer::Fault(_)) | Err(_) => {
                return Some(PoolAnswer::Unavailable);
            }
        }
    }
}

/// The unix transport: election, start, request.
#[cfg(unix)]
fn ask(
    spec: &Spec,
    aims: &[crate::Aim],
    face: Option<&Face>,
    metrics: bool,
    no_queue: bool,
) -> Result<Answered, String> {
    use std::io::{BufReader, Write};
    use std::os::unix::net::UnixStream;

    let dir = spec.dir();
    let files = Files::of(&dir);
    if let Ok(meta) = std::fs::metadata(&files.failed)
        && meta
            .modified()
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age < FAILED_COOLDOWN)
    {
        return Ok(Answered::Cooling);
    }
    // The daemon answers one ask at a time: a `--no-queue` run never
    // lines up behind an ask it waits at the gate for — it drives its own
    // server, ungated.
    if no_queue && gate_waiting(&dir) {
        return Err("the resident analyzer waits at the job gate".into());
    }
    let stream = match UnixStream::connect(&files.socket) {
        Ok(stream) => stream,
        Err(_) => start(spec, &dir, &files)?,
    };
    // The answer may legitimately take the job-gate wait on a cold start;
    // anything past the deadline is a wedged daemon — fall back.
    stream
        .set_read_timeout(Some(ANSWER_TIMEOUT))
        .map_err(|error| format!("socket setup failed: {error}"))?;
    let line = ask_line(&spec.roots, aims, face, metrics, no_queue);
    (&stream)
        .write_all(&line)
        .map_err(|error| format!("request failed: {error}"))?;
    read_answer(&mut BufReader::new(&stream))
}

/// One ask's request line, newline included.
#[cfg(unix)]
fn ask_line(
    roots: &[PathBuf],
    aims: &[crate::Aim],
    face: Option<&Face>,
    metrics: bool,
    no_queue: bool,
) -> Vec<u8> {
    let mut line = serde_json::to_vec(&crate::daemon::Ask {
        roots: roots.to_vec(),
        aims: aims.to_vec(),
        face: face.cloned(),
        metrics,
        no_queue,
    })
    .expect("serializes");
    line.push(b'\n');
    line
}

/// Whether the daemon of `dir` waits at the job gate for the ask it
/// serves: its mark is down and its pid lives (a killed daemon's mark
/// stays behind until its successor starts).
#[cfg(unix)]
fn gate_waiting(dir: &Path) -> bool {
    Files::of(dir).gate_wait.exists() && crate::daemon_pid(dir).is_some()
}

/// Reads one daemon answer off `reader`: notes go to stderr, a metrics
/// line rides the terminal answer.
#[cfg(unix)]
fn read_answer(reader: &mut impl std::io::BufRead) -> Result<Answered, String> {
    use crate::daemon::Answer;

    let mut answer = String::new();
    let mut legs = None;
    loop {
        answer.clear();
        reader
            .read_line(&mut answer)
            .map_err(|error| format!("no answer: {error}"))?;
        match serde_json::from_str::<Answer>(&answer) {
            Ok(Answer::Note(note)) => eprintln!("{note}"),
            Ok(Answer::Metrics(found)) => legs = Some(found),
            Ok(Answer::Report(report)) => {
                return Ok(Answered::Report {
                    report,
                    legs: legs.take(),
                });
            }
            Ok(Answer::Face { meta, bytes }) => {
                let mut meta = *meta;
                meta.legs = legs.take();
                let stdout = read_face(reader, bytes)
                    .map_err(|error| format!("no face payload: {error}"))?
                    .ok_or_else(|| "the daemon announced an oversized face".to_string())?;
                return Ok(Answered::Face { stdout, meta });
            }
            Ok(Answer::Budget(message)) => return Ok(Answered::Budget(message)),
            Ok(Answer::NotServed) => return Ok(Answered::NotServed),
            Ok(Answer::Yield) => return Ok(Answered::Yielded),
            Ok(Answer::Fault(fault)) => return Err(fault),
            Err(_) => return Err("the daemon exited mid-request".into()),
        }
    }
}

/// Starts the daemon under the key's election lock (a racing client waits
/// on the lock, then finds the socket live) and connects.
#[cfg(unix)]
fn start(spec: &Spec, dir: &Path, files: &Files) -> Result<std::os::unix::net::UnixStream, String> {
    use std::os::unix::net::UnixStream;
    use std::process::{Command, Stdio};

    std::fs::create_dir_all(dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&files.elect)
        .map_err(|error| format!("cannot open {}: {error}", files.elect.display()))?;
    let _lock = dartq_toolchain::flock::Flock::lock(lock)
        .map_err(|_| "the start lock failed".to_owned())?;
    if let Ok(stream) = UnixStream::connect(&files.socket) {
        return Ok(stream);
    }
    // A daemon whose socket is dead but whose pid lives is wedged: reap
    // it. The cmdline match guards pid reuse — a recycled pid that now
    // names an unrelated process is never signaled; only this directory's
    // own `--resident-serve` daemon qualifies.
    let dir_name = dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if let Some(pid) = std::fs::read_to_string(&files.state)
        .ok()
        .and_then(|pid| pid.trim().parse().ok())
        && dartq_toolchain::proc::alive_and_cmdline(pid, &[crate::SERVE_FLAG, dir_name])
    {
        dartq_toolchain::proc::kill_tree(pid);
    }
    let _ = std::fs::remove_file(&files.socket);
    let spec_bytes = serde_json::to_vec(spec).expect("a spec serializes");
    std::fs::write(&files.spec, spec_bytes)
        .map_err(|error| format!("cannot write the spec: {error}"))?;
    let exe = std::env::current_exe().map_err(|error| format!("cannot locate dartq: {error}"))?;
    let mut command = Command::new(exe);
    // The daemon outlives this client: it takes its own job slot.
    dartq_toolchain::ledger::detach(&mut command);
    command
        .args(["analyze", SERVE_FLAG])
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_remove("DARTQ_SHIM");
    dartq_toolchain::guard::own_group(&mut command);
    command
        .spawn()
        .map_err(|error| format!("cannot start the daemon: {error}"))?;
    let deadline = std::time::Instant::now() + BIND_TIMEOUT;
    loop {
        if let Ok(stream) = UnixStream::connect(&files.socket) {
            return Ok(stream);
        }
        if std::time::Instant::now() >= deadline {
            return Err("the daemon never listened".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Cursor;
    use std::path::PathBuf;

    use std::time::Duration;

    use std::time::Instant;

    use super::{
        FIRST_ANALYSIS_WAIT, MAX_FACE_BYTES, UNATTENDED_WAIT, ask_line, compare,
        direct_lease_request, fallback_line, first_analysis_deadline, gate_waiting, hot,
        ide_not_used, mark_ide_answered, minutes, read_face, settled_ide, up, wait_deadline,
    };
    use crate::Files;
    use crate::Spec;

    /// A fake clock: sleeps and asks advance it, so the bound is checked
    /// against wall-clock time, asks included.
    struct Clock(std::cell::Cell<Instant>);

    impl Clock {
        fn new() -> Self {
            Self(std::cell::Cell::new(Instant::now()))
        }
        fn now(&self) -> Instant {
            self.0.get()
        }
        fn pass(&self, by: Duration) {
            self.0.set(self.0.get() + by);
        }
    }

    fn pending() -> Result<u8, String> {
        Err(crate::ide::FIRST_ANALYSIS.to_owned())
    }

    /// A session still in its first analysis is waited out, said at the
    /// start and once a minute; its answer, or any other refusal, returns
    /// as it comes.
    #[test]
    fn the_ide_is_waited_out_only_through_its_first_analysis() {
        let clock = Clock::new();
        let end = clock.now() + FIRST_ANALYSIS_WAIT;
        let mut asks = 0;
        let mut said = Vec::new();
        let answer = settled_ide(
            || Some(end),
            |_| {
                asks += 1;
                if asks < 4 { pending() } else { Ok(7) }
            },
            |left| said.push(left),
            || clock.now(),
            |pause| clock.pass(pause),
        );
        assert_eq!(answer, Ok(7));
        assert_eq!(asks, 4);
        assert_eq!(said, [FIRST_ANALYSIS_WAIT], "the wait is said once");

        let mut asks = 0;
        let refused = settled_ide(
            || Some(end),
            |_| {
                asks += 1;
                if asks < 3 {
                    pending()
                } else {
                    Err::<u8, _>("the IDE session that served this workspace is gone".to_owned())
                }
            },
            |_| {},
            || clock.now(),
            |pause| clock.pass(pause),
        );
        assert!(
            refused.is_err_and(|reason| reason.contains("gone")),
            "a dead IDE ends the wait"
        );
        assert_eq!(asks, 3);

        let refused = settled_ide(
            || panic!("no deadline for another refusal"),
            |_| Err::<u8, _>("has unsaved edits in the IDE".to_owned()),
            |_| panic!("no wait for another refusal"),
            || clock.now(),
            |_| panic!("no sleep for another refusal"),
        );
        assert!(refused.is_err());
    }

    /// The bound is wall-clock: asks that take time count, each ask is
    /// given no more than the time left, and a stuck session gives up at
    /// the deadline, not later. No deadline (a warm daemon, `--no-queue`,
    /// a spent session wait) asks once.
    #[test]
    fn the_first_analysis_wait_is_a_wall_clock_bound() {
        let clock = Clock::new();
        let start = clock.now();
        let end = start + FIRST_ANALYSIS_WAIT;
        let mut timeouts = Vec::new();
        let mut said = Vec::new();
        let stuck = settled_ide(
            || Some(end),
            |timeout| {
                timeouts.push(timeout);
                // Each ask takes 30 s: a lock wait, a barrier.
                clock.pass(Duration::from_secs(30).min(timeout));
                pending()
            },
            |left| said.push(left.as_secs()),
            || clock.now(),
            |pause| clock.pass(pause),
        );
        assert!(stuck.is_err());
        assert_eq!(clock.now(), end, "given up at the deadline");
        assert_eq!(timeouts[0], crate::ide::ANSWER_TIMEOUT);
        assert!(
            timeouts[1..]
                .iter()
                .all(|timeout| *timeout <= crate::ide::ANSWER_TIMEOUT),
            "{timeouts:?}"
        );
        assert!(timeouts.len() < 25, "asks counted: {}", timeouts.len());
        assert!(said.len() >= 9 && said.len() <= 10, "{said:?}");

        let mut asks = 0;
        let once = settled_ide(
            || None,
            |_| {
                asks += 1;
                pending()
            },
            |_| panic!("no wait"),
            || clock.now(),
            |_| panic!("no sleep"),
        );
        assert!(once.is_err());
        assert_eq!(asks, 1);
    }

    /// A warm daemon or `--no-queue` waits for nothing and starts no
    /// session wait; otherwise the session's budget decides.
    #[test]
    fn a_warm_daemon_skips_the_wait() {
        let budget = || Some(Instant::now() + Duration::from_secs(1));
        assert!(wait_deadline(false, true, || panic!("no session wait")).is_none());
        assert!(wait_deadline(true, false, || panic!("no session wait")).is_none());
        assert!(wait_deadline(false, false, budget).is_some());
    }

    /// The session's shared wait: a terminal waits the long bound, an
    /// unattended run the short one, and a spent wait none at all.
    #[test]
    fn the_session_wait_is_shared_and_spent_once() {
        let now = std::time::SystemTime::now();
        let left = |terminal| {
            first_analysis_deadline(now, terminal)
                .map(|end| end.saturating_duration_since(Instant::now()))
        };
        assert!(left(true).is_some_and(|left| left > UNATTENDED_WAIT));
        assert!(left(false).is_some_and(|left| left <= UNATTENDED_WAIT));
        let spent = now - FIRST_ANALYSIS_WAIT;
        assert!(first_analysis_deadline(spent, true).is_none());
        assert!(first_analysis_deadline(now - UNATTENDED_WAIT, false).is_none());
        assert_eq!(minutes(Duration::from_secs(90)), "2 min");
        assert_eq!(minutes(Duration::from_secs(20)), "20 s");
    }

    /// `--stats` says why the IDE did not answer and what to do; a warm
    /// daemon answering over the IDE's first analysis is said as such.
    #[test]
    fn the_stats_line_names_the_next_step() {
        let first = crate::ide::FIRST_ANALYSIS;
        assert!(
            ide_not_used(first, true).ends_with("(the warm resident analyzer answers instead)")
        );
        assert!(ide_not_used(first, false).contains("next: wait"));
        let line = ide_not_used(
            &format!("/w/a.dart has unsaved edits in the IDE; {first}"),
            false,
        );
        assert!(
            line.contains("save the file in the IDE") && line.contains("wait"),
            "{line}"
        );
        assert_eq!(
            ide_not_used("the workspace configures analyzer plugins", false),
            "ide not used: the workspace configures analyzer plugins"
        );
    }

    /// One daemon dir, up (this process's pid, a socket file), with a
    /// server pid and its served roots.
    fn daemon(server: Option<u32>, served: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("daemon dir");
        let files = Files::of(dir.path());
        std::fs::write(&files.state, std::process::id().to_string()).expect("state");
        std::fs::write(&files.socket, b"").expect("socket file");
        if let Some(pid) = server {
            std::fs::write(&files.server_pid, pid.to_string()).expect("server");
        }
        let served: Vec<PathBuf> = served.iter().map(PathBuf::from).collect();
        std::fs::write(&files.served, serde_json::to_vec(&served).expect("json")).expect("served");
        dir
    }

    /// A daemon is warm for some roots while it is up, its server's pid
    /// lives and the server holds every one of them — a pooled daemon
    /// over other worktrees is not warm for these.
    #[test]
    fn a_daemon_is_warm_only_with_its_server_over_the_roots() {
        let roots = [PathBuf::from("/w")];
        let me = std::process::id();
        assert!(!hot(daemon(None, &["/w"]).path(), &roots), "no server");
        assert!(
            !hot(daemon(Some(999_999_999), &["/w"]).path(), &roots),
            "a dead server"
        );
        assert!(hot(daemon(Some(me), &["/w"]).path(), &roots));
        assert!(
            hot(daemon(Some(me), &["/other", "/w"]).path(), &roots),
            "a pool over these roots and others"
        );
        assert!(
            !hot(daemon(Some(me), &["/other"]).path(), &roots),
            "a pool over other roots"
        );
        let standby = daemon(Some(me), &[]);
        std::fs::remove_file(Files::of(standby.path()).served).expect("no server serves");
        assert!(!hot(standby.path(), &roots), "a rootless standby");
        let idled = daemon(Some(me), &["/w"]);
        std::fs::remove_file(Files::of(idled.path()).socket).expect("idled out");
        assert!(!hot(idled.path(), &roots));
    }

    /// An IDE answer marks the run's own daemon when it is up, and the
    /// pool only while it serves these roots.
    #[test]
    fn an_ide_answer_marks_the_daemons_over_its_roots() {
        let roots = [PathBuf::from("/w")];
        let me = std::process::id();
        let own = daemon(None, &[]);
        let pool = daemon(Some(me), &["/w"]);
        let other = daemon(Some(me), &["/other"]);
        mark_ide_answered(&[own.path().into(), pool.path().into()], &roots);
        assert!(Files::of(own.path()).ide_answered.exists());
        assert!(Files::of(pool.path()).ide_answered.exists());
        let down = tempfile::tempdir().expect("down");
        mark_ide_answered(&[down.path().into(), other.path().into()], &roots);
        assert!(!Files::of(down.path()).ide_answered.exists(), "not up");
        assert!(
            !Files::of(other.path()).ide_answered.exists(),
            "a pool over other roots"
        );
    }

    /// A refused worktree keeps its own daemon only while that daemon is
    /// up — a live pid in its state and its socket file present. An
    /// idled-out daemon (no socket, no state) or a dead pid sends the next
    /// run back to the pool, whose refusal starts the daemon again.
    #[test]
    fn a_worktrees_own_daemon_is_up_only_while_it_lives() {
        let dir = tempfile::tempdir().expect("daemon dir");
        let files = Files::of(dir.path());
        assert!(!up(dir.path()), "never started");
        std::fs::write(&files.state, std::process::id().to_string()).expect("state");
        assert!(!up(dir.path()), "no socket: idled out");
        std::fs::write(&files.socket, b"").expect("socket file");
        assert!(up(dir.path()), "a live pid and its socket");
        std::fs::write(&files.state, "999999999").expect("dead pid");
        assert!(!up(dir.path()), "a dead pid");
    }

    /// The wire-announced length gates the allocation: an over-cap header
    /// refuses before a byte is reserved or read (the cursor never moves),
    /// while an honest small payload round-trips byte-for-byte.
    #[test]
    fn read_face_refuses_over_cap_without_allocating_and_reads_honest_payloads() {
        let over_cap = u32::try_from(MAX_FACE_BYTES + 1).unwrap_or(u32::MAX);
        let mut refusing = Cursor::new(Vec::<u8>::new());
        assert_eq!(
            read_face(&mut refusing, over_cap).expect("an over-cap read is not an io error"),
            None,
            "an over-cap announcement is refused before any allocation or read"
        );
        assert_eq!(refusing.position(), 0, "a refused read consumes nothing");

        let payload = b"{v:1 diags:[]}\n".to_vec();
        let mut honest = Cursor::new(payload.clone());
        assert_eq!(
            read_face(&mut honest, u32::try_from(payload.len()).expect("len"))
                .expect("an honest payload reads"),
            Some(payload),
            "an in-cap payload round-trips"
        );

        let mut short = Cursor::new(b"ab".to_vec());
        assert!(
            read_face(&mut short, 16).is_err(),
            "a short read surfaces as the io error the caller falls back on"
        );
    }

    /// The per-run fallback's stderr line: the daemon's fault, the direct
    /// drive's, or both — and silence only when neither has a story (the
    /// cooling arm's silent child).
    #[test]
    fn the_fallback_line_names_every_fault_it_carries() {
        assert_eq!(fallback_line(None, None), None);
        assert_eq!(
            fallback_line(Some("the daemon never listened".into()), None).as_deref(),
            Some(
                "dartq analyze: resident analyzer unavailable \
                 (the daemon never listened) — running dart analyze"
            )
        );
        assert_eq!(
            fallback_line(None, Some("cannot start the analysis server".into())).as_deref(),
            Some(
                "dartq analyze: the direct analysis server failed \
                 (cannot start the analysis server) — running dart analyze"
            )
        );
        let both = fallback_line(
            Some("no answer".into()),
            Some("the analysis server never connected".into()),
        )
        .expect("both faults name both");
        assert!(
            both.contains("resident analyzer unavailable (no answer)"),
            "{both}"
        );
        assert!(
            both.contains("the direct server failed too (the analysis server never connected)"),
            "{both}"
        );
        assert!(both.ends_with("— running dart analyze"), "{both}");
    }

    /// The direct drive's lease request: the daemon server's own face,
    /// peak-key family and slot posture — one gate and one sizing history
    /// for a worktree's servers, never an ungated second server per run.
    /// No release handle: a one-shot dies with its user, the dead scan
    /// reaps the booking.
    #[test]
    fn the_direct_drive_books_the_daemons_gate_not_a_second_one() {
        let spec = Spec {
            sdk_root: PathBuf::from("/sdks/a"),
            sdk_version: "3.13.7".to_owned(),
            roots: vec![PathBuf::from("/w/a"), PathBuf::from("/w/b")],
            packages: None,
            budget: 4 << 30,
            idle_secs: 900,
            max_percent: 90,
            max_concurrent: 2,
            pool: false,
            max_roots: 0,
            warm: 0,
            warm_ttl_secs: 0,
            plugin_sidecar: None,
            context: None,
        };
        let request = direct_lease_request("/repo:a", &spec, 1 << 30, true);
        assert_eq!(
            request.face,
            dartq_toolchain::ledger::Face::AnalysisServer,
            "the same face the daemon's servers book under"
        );
        assert_eq!(request.label, "/w/a");
        assert_eq!(request.bytes, 1 << 30);
        assert!(request.sized);
        assert_eq!(request.peak_key.as_deref(), Some("/repo:a"));
        assert!(
            request.slot,
            "a one-shot takes the same slot a daemon server-start does"
        );
        assert_eq!(request.cap, dartq_toolchain::ledger::cap(2));
        assert_eq!(request.release, None);
        assert_eq!(
            request.pid, None,
            "the server pid lands on the lease only after track"
        );
        assert_eq!(request.source_bytes, None);
    }

    /// The ask line carries the run's `--no-queue`, so the daemon skips
    /// the gate for this ask alone.
    #[test]
    fn the_ask_line_carries_no_queue() {
        let roots = vec![PathBuf::from("/w/a")];
        for no_queue in [false, true] {
            let line = ask_line(&roots, &[], None, false, no_queue);
            assert_eq!(line.last(), Some(&b'\n'));
            let ask: crate::daemon::Ask = serde_json::from_slice(&line).expect("an ask");
            assert_eq!(ask.no_queue, no_queue);
            assert_eq!(ask.roots, roots);
        }
    }

    /// A daemon waits at the gate while its mark is down and its pid
    /// lives: a mark a killed daemon left behind never diverts a run.
    #[test]
    fn a_daemon_waits_at_the_gate_only_while_it_marks_and_lives() {
        let dir = tempfile::tempdir().expect("daemon dir");
        let files = Files::of(dir.path());
        std::fs::write(&files.state, std::process::id().to_string()).expect("state");
        assert!(!gate_waiting(dir.path()), "no mark");
        std::fs::write(&files.gate_wait, b"").expect("mark");
        assert!(gate_waiting(dir.path()), "a live daemon's mark");
        std::fs::write(&files.state, "999999999").expect("dead pid");
        assert!(!gate_waiting(dir.path()), "a dead daemon's mark");
    }

    /// The shadow verdict: equal reports match; a missing row or a
    /// priority-count difference is named.
    #[test]
    fn shadow_compare_names_the_first_difference() {
        let row: crate::Row = serde_json::from_str(
            r#"{"severity":"INFO","type":"LINT","location":{"file":"/p/a.dart","offset":0,"length":1,"startLine":3},"message":"m","code":"c"}"#,
        )
        .expect("row");
        let one = crate::Report {
            rows: vec![row],
            priority_errors: 0,
        };
        assert_eq!(compare(&one, &one), Ok(()));
        let none = crate::Report::default();
        assert_eq!(
            compare(&one, &none),
            Err("1 official rows, 0 from the IDE; row 0: /p/a.dart:3 c vs nothing".into())
        );
        let priority = crate::Report {
            priority_errors: 1,
            ..crate::Report::default()
        };
        assert!(compare(&none, &priority).is_err());
    }
}
