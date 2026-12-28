//! One official analysis server child, driven exactly as `dart analyze`
//! drives it: the same launch flags, `server.setSubscriptions[STATUS]`,
//! `analysis.setAnalysisRoots` over the realpath'd targets, and analysis
//! complete at the `server.status` that turns `isAnalyzing` false. Per
//! file, the latest `analysis.errors` list replaces the previous one, which
//! is the error map dartdev reports from.
//!
//! Between requests the child stays up. A stat diff ([`crate::snapshot`])
//! tells the host what changed on disk; [`Server::changed`] hands Dart
//! edits, additions and deletions to the server as content overlays — the
//! file's bytes as of the push as an `AddContentOverlay`, a
//! `RemoveContentOverlay` for a file that vanished or cannot be read back
//! (either one is a `changeFile` in every driver, which re-analyzes the
//! file's importers, plus an `addFile` in the driver whose root analyzes
//! the path), and the first idle past the request's response completes
//! it (`Server::update`: no idle the scheduler decided before the
//! change registered can follow that response).
//!
//! Every Dart file under the analysis roots carries an overlay from the
//! first roots assignment's answer on (`Server::protect`; pushed after
//! it, not before, for the overlay file system's sake) — every one but
//! those below a folder an exclude glob drops, which an overlay would
//! put into the analysis (`crate::sidecar::admit::shadowed`): a change
//! to one restarts the server. The reason is the
//! server's own file watcher: a deletion it sees for a file without an
//! overlay runs `AnalysisDriver.removeFile`, which drops every
//! `FileState` and the linked library context — seconds of re-linking on
//! a large workspace — while a deletion under an overlay is a plain
//! `changeFile`, and the overlay's later removal re-analyzes exactly the
//! files that referenced the path. The overlays hold the files' bytes as
//! read under the stat the freshness baseline is checked against
//! (`Server::verify_overlays`), so the server never analyzes content
//! the daemon's diff cannot see change. A vanished file under the roots
//! that holds no overlay (its read failed, or it lies past the overlay
//! budget) is beyond this path: the daemon restarts the server. A server
//! that runs analyzer plugins itself gets no such overlays and takes no
//! change in place: every Dart change restarts it. Its status is busy
//! while the server's own analysis or the plugin isolate's reported
//! status is (`LegacyAnalysisServer._performOnIdleActions`), and the
//! plugin isolate reports one flag for all its requests: `PluginServer`
//! runs requests concurrently, each `analysis.updateContent` or
//! `analysis.handleWatchEvents` sending `isAnalyzing: true` on entry and
//! `false` on exit, so the first of two overlapping requests to finish
//! turns the status idle while the other still analyzes. Overlays pushed
//! in bulk did exactly that during the first analysis: on a 22,000-file
//! workspace the status turned idle at 118 s with 7 of the 116 plugin
//! diagnostics in, where `dart analyze` stays busy to 465 s and reports
//! all of them. An edit's overlay overlaps the watch event of the same
//! edit the same way, so no idle marks its plugin analysis complete.
//! Configuration edits get a fresh server too: `analysis.reanalyze`
//! rebuilds the contexts asynchronously after its response, and the
//! server's own file watcher interleaves flushes and analysis cycles of
//! its own, so no event marks the rebuilt analysis reliably. A fresh
//! server is `dart analyze` by construction.
//!
//! A server also exists in a standby state between borrows:
//! [`Server::spawn_and_connect`] leaves it spawned and connected with no
//! roots (optionally armed by one tiny roots pass that warms the
//! server-lifetime byte store), and [`Server::adopt`] turns it into the
//! next borrower's serving server with the same first roots assignment a
//! fresh spawn runs.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use serde_json::{Value, json};

#[cfg(unix)]
use crate::face::{Face, FaceRenderer};
use crate::report::{Report, Row, severity_rank};
use crate::snapshot::Stat;
use crate::support::{Sdk, Version};

/// How long the server may take to announce itself.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// The most one request may take end-to-end: a request whose server never
/// answers (alive but wedged, or analyzing forever) is a fault after this —
/// `analyze_result` restarts the server once, then the caller falls back.
/// Generous: the largest monorepo's first analysis can take many minutes.
const REQUEST_TIMEOUT: Duration = Duration::from_hours(1);
/// After a request's response, how long a server that runs analyzer
/// plugins itself, was idle and never reports `isAnalyzing: true` is
/// given before the request counts as no work ([`Server::settle`]; a
/// server without plugins answers this with a barrier instead). An
/// `updateContent` answers before its scheduler turns busy (the status
/// event follows the response), so the window absorbs that event-loop
/// latency; every probed change turned busy within it.
const NO_WORK_GRACE: Duration = Duration::from_secs(2);
/// The RSS sample cadence while an analysis runs.
const RSS_POLL: Duration = Duration::from_secs(1);
/// How long `server.shutdown` may take before the tree is killed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// How long after a Dart file's deletion the server's own file watcher may
/// still deliver it. The overlay of a deleted file is removed only past
/// this window: the watcher seeing the deletion while the overlay stands
/// is a no-op `changeFile`, seeing it after the removal is the
/// `removeFile` slow path (the results are the same either way). The
/// watcher delivered within 40–120 ms in every probe on a 2,800-file
/// package.
const WATCHER_GRACE: Duration = Duration::from_millis(200);
/// The most source bytes [`Server::protect`] overlays: a larger tree keeps
/// the rest on disk, and deleting one of those restarts the server.
const PROTECT_CAP: usize = 256 << 20;

/// Why a server cannot answer. Every variant but [`Fault::Budget`],
/// [`Fault::Memory`] and [`Fault::Yield`] sends the caller to a per-run
/// analysis.
#[derive(Debug, Clone, PartialEq)]
pub enum Fault {
    /// The server did not start, crashed, answered a request with an
    /// error, or reported a `server.error`/`server.pluginError`.
    Server(String),
    /// The server's process tree crossed the RSS budget and was killed.
    Budget { budget: u64, measured: u64 },
    /// The server never got its memory lease: the machine-wide ledger's
    /// wait timed out (the message names the holders).
    Memory(String),
    /// The growth brake fired: the host sat under the critical floor and
    /// this job was the youngest active heavy holder. `peak` is the
    /// observed process-tree peak — the daemon books it as the job's
    /// lease before answering `Answer::Yield`, so the re-queued client is
    /// admitted on the honest figure, never a per-run fallback (a per-run
    /// analysis would need the same memory).
    Yield { peak: u64 },
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Server(message) | Self::Memory(message) => f.write_str(message),
            Self::Budget { budget, measured } => write!(
                f,
                "analyzer exceeded the memory budget ({} GB configured; measured {:.1} GB) — \
                 killed; raise analyzer.official.memory_budget_gb in dartq.yaml or retry",
                budget / (1 << 30),
                *measured as f64 / f64::from(1u32 << 30)
            ),
            Self::Yield { .. } => f.write_str("the analyzer yielded under memory pressure"),
        }
    }
}

/// The fixed launch facts of one server.
#[derive(Clone, Debug)]
pub struct Launch {
    pub sdk: Sdk,
    pub packages: Option<PathBuf>,
}

impl Launch {
    /// dartdev's argument list (`AnalysisServer._startProcess`): flag
    /// parity with the oracle's own server launch. The chain itself never
    /// involves the `dart` tooling layer — the snapshot runs under the
    /// SDK's own AOT runtime (the JIT runtime only where the SDK ships no
    /// AOT build), so the dartdev wrapper process and its boot are not
    /// paid on any arm that spawns through here, daemon or per-run.
    ///
    /// No `--cache`: dartdev leaves the flag unset, so the server picks
    /// `PhysicalResourceProvider`'s own state location — `~/.dartServer` on
    /// POSIX, the same store every `dart`/`flutter` invocation on the host
    /// already shares. Seeding it once per SDK buys every later analysis —
    /// stock's and this daemon's alike — the linked-bundle hits that a
    /// fresh per-worktree `--cache` dir can never serve. On a monorepo the
    /// difference between a warm `~/.dartServer` and an empty per-worktree
    /// dir is the full re-link of every package cycle plus the
    /// `EvictingFileByteStore` write tax (~10× wall on a 50k-file corpus).
    /// The shared store's URI-keyed context-message caveat is upstream's
    /// own (`dart analyze` carries it too); per-worktree isolation was a
    /// nicety, not a correctness requirement, and it priced the cold path
    /// out of parity with the oracle.
    fn command(&self) -> Command {
        let (runtime, snapshot) = self.sdk.server_command();
        let mut command = Command::new(runtime);
        command
            .arg(snapshot)
            .args([
                "--suppress-analytics",
                "--client-id=dart-analyze",
                "--disable-server-feature-completion",
                "--disable-server-feature-search",
                "--disable-status-notification-debouncing",
                "--disable-silent-analysis-exceptions",
                "--sdk",
            ])
            .arg(&self.sdk.root);
        if let Some(packages) = &self.packages {
            command.arg(format!("--packages={}", packages.display()));
        }
        command
    }
}

/// One file's pushed error list, with the rendered row fragments the
/// answer line reuses while the list is unchanged (`None` = stale, the
/// next render rebuilds them — the error list's own edit epoch).
struct FileErrors {
    /// The server's pushed rows, then the plugin sidecar's
    /// ([`Server::merge_plugin_rows`]) — one file's report rows in the
    /// order the server's own plugin merge lists them.
    rows: Vec<Row>,
    /// How many of `rows` the server pushed; the rest are the sidecar's.
    server: usize,
    /// Whether the server pushed this file at all — an entry only the
    /// sidecar filled is no analyzed file of the server's.
    served: bool,
    segs: Option<FileSeg>,
}

/// The per-file half of the answer splice ([`State::render`]): the row
/// fragments this file contributes to the report — the kept rows' sort
/// facts and serialized bytes, plus the file's `priority_errors` count.
/// Sorted order never crosses files mid-row, so a changed file's splice
/// is a re-render of its fragments and a re-sort of the row set; every
/// other file's bytes ride along untouched.
struct FileSeg {
    /// The file's name in UTF-16 — the sort key's file leg, shared by
    /// every row of the file. Boxed: a `Vec`'s capacity slack is dead
    /// bytes per file for the daemon's life.
    file16: Box<[u16]>,
    /// The rows the report keeps (TODO-info dropped, priority errors
    /// counted out), in pushed order.
    kept: Box<[RowSeg]>,
    /// This file's contribution to `priority_errors`.
    priority: usize,
}

/// One kept row's sort facts — the report line serializes the row it
/// indexes, so the daemon holds one representation per diagnostic (the
/// `Row`), not a rendered copy beside it.
struct RowSeg {
    /// The row's index in the file's pushed list.
    row: u32,
    rank: u8,
    offset: u32,
    /// The message in UTF-16 — the sort key's last leg.
    msg16: Box<[u16]>,
}

/// A rendered answer's wire bytes, ready to ship or to persist: the
/// compat report's one contiguous line, or a face's header line beside
/// the payload it announces. The face's two runs stay apart through the
/// cache, the socket write, and the answered-turn record, so a whole-repo
/// payload (216 MB-class) is never copied behind its small header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wire {
    /// One contiguous answer line (the report face's `Answer::Report`).
    Line(std::sync::Arc<[u8]>),
    /// The `Answer::Face` header line (newline included) and its payload.
    Face {
        head: std::sync::Arc<[u8]>,
        body: std::sync::Arc<[u8]>,
    },
}

impl Wire {
    /// The wire's runs in order: the report line as a head with no body.
    pub(crate) fn pieces(&self) -> (&[u8], &[u8]) {
        match self {
            Self::Line(line) => (line, &[]),
            Self::Face { head, body } => (head, body),
        }
    }

    /// The wire's total byte length.
    pub(crate) fn len(&self) -> usize {
        let (head, body) = self.pieces();
        head.len() + body.len()
    }
}

/// The rendered answer of one (aims, face) shape.
struct CachedLine {
    /// The error-map epoch the bytes were rendered at.
    epoch: u64,
    /// The answer's wire bytes, ready to ship.
    wire: Wire,
    /// The face render's `(covered files, kept rows)` — `(0, 0)` on the
    /// report line, which has no face counts. A cache hit restores them
    /// so a metrics ask reads this shape's own numbers.
    counts: (u64, u64),
}

/// The answer cache: one rendered answer per (aims, face) shape,
/// validated against the error-map epoch, LRU-bounded on entries and on
/// total bytes so a client that cycles shapes or faces cannot grow it
/// without bound. The face bytes subsumed the report line for the routed
/// CLI — one shared cache, keyed by the shape pair, keeps the lowest
/// memory.
#[derive(Default)]
struct AnswerCache {
    /// `((aims-key, face-key), line)` pairs, least recently used first.
    entries: std::collections::VecDeque<((Vec<u8>, Vec<u8>), CachedLine)>,
    /// Live `bytes` sum across the entries.
    bytes_total: usize,
}

impl AnswerCache {
    /// The most shapes cached at once.
    const CAP: usize = 8;
    /// The most payload bytes cached across all entries (64 MiB).
    const BYTES_CAP: usize = 64 << 20;

    fn get(&mut self, key: &(Vec<u8>, Vec<u8>)) -> Option<&CachedLine> {
        let index = self.entries.iter().position(|(shape, _)| shape == key)?;
        let entry = self.entries.remove(index).expect("positioned");
        self.entries.push_back(entry);
        Some(&self.entries.back().expect("just pushed").1)
    }

    fn insert(&mut self, key: (Vec<u8>, Vec<u8>), line: CachedLine) {
        if let Some(index) = self.entries.iter().position(|(shape, _)| *shape == key) {
            self.bytes_total -= self.entries[index].1.wire.len();
            self.entries.remove(index);
        }
        // An answer that alone exceeds the byte cap is not cacheable: it
        // is shipped once, never stored.
        if line.wire.len() > Self::BYTES_CAP {
            return;
        }
        while self.entries.len() >= Self::CAP
            || self.bytes_total + line.wire.len() > Self::BYTES_CAP
        {
            if let Some((_, evicted)) = self.entries.pop_front() {
                self.bytes_total -= evicted.wire.len();
            } else {
                break;
            }
        }
        self.bytes_total += line.wire.len();
        self.entries.push_back((key, line));
    }
}

#[derive(Default)]
struct State {
    files: FxHashMap<Arc<str>, FileErrors>,
    analyzing: bool,
    busy: u64,
    idle: u64,
    /// Each answered request's response, with the status counters as of
    /// its place in the stream.
    responses: FxHashMap<u64, Result<Mark, String>>,
    connected: Option<String>,
    fault: Option<String>,
    /// The error map's version: bumped on every pushed `analysis.errors`
    /// and `analysis.flushResults`, even when the pushed content is
    /// identical — the answer cache's validator.
    epoch: u64,
    /// The rendered `Answer::Report` lines, one per aims shape.
    answers: AnswerCache,
    /// The last `render_face`'s `(covered files, kept rows)` — the metrics
    /// legs' `files`/`diagnostics` counts, read by the daemon right after
    /// the render it asked for (single-threaded asks, no interleaving).
    face_counts: Option<(u64, u64)>,
    /// The IDE face's code table, fed by every pushed row
    /// ([`crate::ide::rows::Learner`]).
    codes: crate::ide::rows::Learner,
    /// Every row's context offsets become 0, as the SDK's `dart analyze`
    /// prints them ([`crate::report::zeroes_context_offsets`]).
    zero_context_offsets: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

/// The status counters at one point of the server's stream, the baseline
/// [`Server::settle`] waits past.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Mark {
    busy: u64,
    idle: u64,
    analyzing: bool,
}

impl State {
    fn mark(&self) -> Mark {
        Mark {
            busy: self.busy,
            idle: self.idle,
            analyzing: self.analyzing,
        }
    }

    /// Whether the analysis `mark` is the baseline of has ended: an idle
    /// past it, or — when the server was idle at the mark and never
    /// turned busy since — `quiet` long enough to count as no work.
    fn settled(&self, mark: Mark, quiet: bool) -> bool {
        !self.analyzing
            && (self.idle > mark.idle || (!mark.analyzing && self.busy == mark.busy && quiet))
    }
}

/// A live analysis server child.
pub struct Server {
    child: Child,
    stdin: ChildStdin,
    shared: Arc<Shared>,
    next_id: u64,
    budget: Option<u64>,
    peak: u64,
    /// The facts the child was spawned under — an adoption's validation
    /// input (a standby serves the launch it was spawned for, no other).
    launch: Launch,
    /// The `spawn_and_connect` wall-clock of the current child, ms — the
    /// `server_spawn_ms` metrics leg. Stays at the standby's own spawn
    /// figure across an [`Server::adopt`] (that spawn was background work,
    /// not the borrowing ask's); the daemon reads it only on the fresh-
    /// start arm.
    spawn_ms: u64,
    /// The last roots assignment's split, `(roots_ms, first_pass_ms)`:
    /// the `analysis.setAnalysisRoots` call's round-trip and the settle
    /// past it. Rewritten by every [`Server::set_roots_initial`] and
    /// [`Server::set_roots`]; stale on a warm ask (the daemon reads it
    /// only when this ask ran a roots assignment).
    roots_legs: Option<(u64, u64)>,
    /// The analysis roots' included set — the trees the server's own
    /// file watcher covers.
    included: Vec<PathBuf>,
    /// The Dart files that carry an `AddContentOverlay`.
    overlaid: FxHashSet<PathBuf>,
    /// Whether roots assignments overlay every Dart file
    /// ([`Server::protect`]) — never while the server runs analyzer
    /// plugins itself.
    protecting: bool,
    /// The overlays [`Server::protect`] pushed, each with the stat its
    /// bytes were read under, until [`Server::verify_overlays`] checks
    /// them against the freshness baseline.
    unverified: Vec<(PathBuf, Stat)>,
    /// The first roots assignment's overlays, read beside it and not
    /// pushed yet ([`Server::push_overlays`]).
    unpushed: Option<Vec<(PathBuf, Stat, String)>>,
}

impl Server {
    /// Starts the server, sets its roots and waits for the first analysis.
    /// `budget` (bytes, `None` unbounded) caps the process tree's RSS
    /// while analyses run. `brake` is the growth-brake sample — `true`
    /// kills the analysis with [`Fault::Yield`].
    ///
    /// # Errors
    ///
    /// [`Fault`] when the server does not start, the handshake fails, or
    /// the first analysis does not finish.
    pub fn start(
        launch: &Launch,
        roots: &[PathBuf],
        overlay: Option<(&Path, &str)>,
        protect: bool,
        budget: Option<u64>,
        mut brake: impl FnMut() -> bool,
    ) -> Result<Self, Fault> {
        let mut server = Self::spawn_and_connect(launch, budget)?;
        server.arm_codes(roots);
        let settled = server.set_roots_initial(roots, overlay, protect, &mut brake);
        if let Err(fault) = settled {
            server.kill();
            return Err(fault);
        }
        // The full analysis just ended: the heap is near its peak even when
        // the analysis was shorter than one sample period.
        server.peak = server.peak.max(tree_rss(server.pid()));
        Ok(server)
    }

    /// Spawns the server child and waits for its `server.connected`: the
    /// standby state — a live server with no subscriptions and no roots,
    /// one `analysis.setAnalysisRoots` away from serving any borrower
    /// ([`Server::adopt`]). The protocol check is the gate the handshake
    /// always was: a protocol the daemon does not know never serves.
    ///
    /// # Errors
    ///
    /// [`Fault`] when the server does not spawn or never connects.
    pub fn spawn_and_connect(launch: &Launch, budget: Option<u64>) -> Result<Self, Fault> {
        let mut command = launch.command();
        // The server stays in its parent's process group: the daemon runs in
        // a group of its own and takes the whole group down with it.
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let spawned = Instant::now();
        let mut child = command
            .spawn()
            .map_err(|error| Fault::Server(format!("cannot start the analysis server: {error}")))?;
        // The server ignores stdin EOF: the guard is what takes it down
        // when the daemon dies. Off unix there is no guard (see
        // `dartq_toolchain::guard`).
        #[cfg(unix)]
        dartq_toolchain::guard::watch(child.id(), "analysis_server");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut stderr = child.stderr.take().expect("piped stderr");
        let shared = Arc::new(Shared::default());
        shared.state.lock().zero_context_offsets =
            crate::report::zeroes_context_offsets(launch.sdk.version);
        let reader = Arc::clone(&shared);
        std::thread::spawn(move || read_messages(stdout, &reader));
        // The server's stderr is drained so a chatty server never blocks.
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        });
        let mut server = Self {
            child,
            stdin,
            shared,
            next_id: 0,
            budget,
            peak: 0,
            launch: launch.clone(),
            spawn_ms: 0,
            roots_legs: None,
            included: Vec::new(),
            overlaid: FxHashSet::default(),
            protecting: false,
            unverified: Vec::new(),
            unpushed: None,
        };
        server.await_connected(launch.sdk.version)?;
        server.spawn_ms = u64::try_from(spawned.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(server)
    }

    /// Adopts a standby as this borrower's serving server: the launch
    /// facts and protocol the standby was spawned under are re-validated,
    /// and the first roots assignment runs exactly as a fresh spawn's
    /// ([`Server::start`]) — the standby is rootless by construction
    /// (spawn + connected, never subscribed, never served), so its
    /// answers are the fresh spawn's by construction: the borrower's
    /// roots build is the server's first and only context. The standby
    /// carries its own budget from [`Server::spawn_and_connect`] — the
    /// one shared daemon config.
    ///
    /// # Errors
    ///
    /// [`Fault`] as in [`Server::start`] (a failed adoption leaves the
    /// child killed; the caller spawns fresh).
    pub fn adopt(
        mut standby: Self,
        launch: &Launch,
        roots: &[PathBuf],
        overlay: Option<(&Path, &str)>,
        protect: bool,
        mut brake: impl FnMut() -> bool,
    ) -> Result<Self, Fault> {
        if standby.launch.sdk != launch.sdk || standby.launch.packages != launch.packages {
            standby.kill();
            return Err(Fault::Server(
                "the standby server was spawned for another SDK".into(),
            ));
        }
        let sdk = launch.sdk.version;
        standby.await_connected(sdk)?;
        // The standby's spawn was background warm work, not this ask's
        // wait — the adoption's own cost is the roots assignment below.
        standby.spawn_ms = 0;
        standby.arm_codes(roots);
        let settled = standby.set_roots_initial(roots, overlay, protect, &mut brake);
        if let Err(fault) = settled {
            standby.kill();
            return Err(fault);
        }
        standby.peak = standby.peak.max(tree_rss(standby.pid()));
        Ok(standby)
    }

    /// The IDE face's code table learns only while that face is on
    /// ([`crate::ide::mode_for`]): with the integration off nothing is
    /// written. Armed before the first roots, so every pushed row counts.
    fn arm_codes(&self, roots: &[PathBuf]) {
        if crate::ide::mode_for(roots) != crate::ide::Mode::Off {
            self.shared
                .state
                .lock()
                .codes
                .arm(self.launch.sdk.version.to_string());
        }
    }

    /// Waits for `server.connected` and gates its protocol version.
    fn await_connected(&self, sdk: Version) -> Result<(), Fault> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut state = self.shared.state.lock();
        while state.connected.is_none() && state.fault.is_none() {
            if self
                .shared
                .changed
                .wait_until(&mut state, deadline)
                .timed_out()
            {
                return Err(Fault::Server("the analysis server never connected".into()));
            }
        }
        if let Some(fault) = &state.fault {
            return Err(Fault::Server(fault.clone()));
        }
        // `server.connected` carries the protocol version, not the SDK
        // version: a protocol the gate does not know is a per-run run.
        let protocol = state.connected.as_deref().unwrap_or_default();
        if Version::parse(protocol).is_none_or(|v| v.0 != 1) {
            return Err(Fault::Server(format!(
                "Dart {sdk}: unexpected analysis server protocol {protocol:?}"
            )));
        }
        Ok(())
    }

    /// The first roots assignment: subscriptions on, the options
    /// `overlay` (the plugin sidecar's — `(path, content)`) pushed and
    /// settled, `analysis.setAnalysisRoots` over `roots`, the settle past
    /// it. A fresh spawn's handshake tail, and an adoption's whole arm.
    /// The overlay lands before any context exists, so the first context
    /// build reads it. Its push turns the status busy with nothing to
    /// analyze — the cycle only ends inside the roots' analysis — so the
    /// overlay waits for its response alone, and the roots' settle is the
    /// one completion signal, exactly as without an overlay. `protect`
    /// is this server's [`Server::protect`] posture for its life.
    pub(crate) fn set_roots_initial(
        &mut self,
        roots: &[PathBuf],
        overlay: Option<(&Path, &str)>,
        protect: bool,
        brake: &mut dyn FnMut() -> bool,
    ) -> Result<(), Fault> {
        self.protecting = protect;
        self.send(
            "server.setSubscriptions",
            json!({"subscriptions": ["STATUS"]}),
        )?;
        if let Some((path, content)) = overlay {
            self.call(
                "analysis.updateContent",
                json!({"files": {path.display().to_string(): {"type": "add", "content": content}}}),
            )?;
        }
        self.assign_roots(roots, true, brake)
    }

    /// Replaces the server's analysis roots — the pooled daemon's
    /// root-set change (a join adds, an eviction drops) — and waits out
    /// the re-analysis of the new set.
    ///
    /// # Errors
    ///
    /// [`Fault`] as in [`Server::start`].
    pub fn set_roots(
        &mut self,
        roots: &[PathBuf],
        mut brake: impl FnMut() -> bool,
    ) -> Result<(), Fault> {
        self.push_overlays(&mut brake)?;
        self.assign_roots(roots, false, &mut brake)?;
        // The served set changed (a join or an eviction): the pushed
        // notifications during the re-analysis already bumped the epoch,
        // and this drop is the belt to that suspender — a line rendered
        // for the old root set is never this pool's answer again.
        let answers = &mut self.shared.state.lock().answers;
        answers.entries.clear();
        answers.bytes_total = 0;
        Ok(())
    }

    /// `analysis.setAnalysisRoots` over `roots` and the settle past it,
    /// every Dart file under them overlaid on the way
    /// ([`Server::protect`]): the files are read while the server builds
    /// its contexts, and pushed once it answered.
    ///
    /// The overlays stay a subset of the included roots: only those under
    /// a root both the old and the new set cover are kept — the daemon's
    /// diffs kept them current. Every other overlay is removed with the
    /// push: under a root the new set drops no diff reports its edits
    /// from here on, and under a root the new set adds it is read again,
    /// so a root that returns is analyzed as its files stand now, never
    /// under bytes pushed before it left.
    ///
    /// The first assignment (`first`) answers without the push: the roots'
    /// analysis read the files from disk as `dart analyze` does, and the
    /// push — a `changeFile` of unchanged bytes per file, 0.4–1 s past the
    /// analysis of a 1,800-file folder — waits for
    /// [`Server::push_overlays`], which runs before the server takes
    /// anything else. Its overlays are what later asks diff against;
    /// none is needed to answer this one.
    fn assign_roots(
        &mut self,
        roots: &[PathBuf],
        first: bool,
        brake: &mut dyn FnMut() -> bool,
    ) -> Result<(), Fault> {
        let kept_roots = std::mem::replace(&mut self.included, analysis_included(roots));
        let (kept, dropped) = split_overlays(
            std::mem::take(&mut self.overlaid),
            &kept_roots,
            &self.included,
        );
        self.overlaid = kept;
        self.unverified
            .retain(|(path, _)| self.overlaid.contains(path));
        let included: Vec<String> = self
            .included
            .iter()
            .map(|root| root_spelling(root))
            .collect();
        let (walked, overlaid) = (self.included.clone(), self.overlaid.clone());
        let protect = self.protecting;
        let mut mark = self.mark();
        let called = Instant::now();
        let (answered, read) = std::thread::scope(|scope| {
            let reader = scope.spawn(move || {
                if !protect {
                    return Vec::new();
                }
                let files: Vec<(PathBuf, Stat)> = crate::snapshot::dart_files(&walked)
                    .into_iter()
                    .filter(|(path, _)| !overlaid.contains(path))
                    .collect();
                let paths: Vec<&Path> = files.iter().map(|(path, _)| path.as_path()).collect();
                let shadowed = crate::sidecar::admit::shadowed(&walked, &paths);
                read_stable(
                    files
                        .into_iter()
                        .filter(|(path, _)| !shadowed.contains(path))
                        .collect(),
                )
            });
            let answered = self.call(
                "analysis.setAnalysisRoots",
                json!({"included": included, "excluded": []}),
            );
            (answered, reader.join())
        });
        answered?;
        let read = read.map_err(|_| Fault::Server("the overlay reader panicked".into()))?;
        let roots_ms = u64::try_from(called.elapsed().as_millis()).unwrap_or(u64::MAX);
        // The push's response is the settle's baseline
        // ([`Server::update`]): the roots' analysis and the overlays'
        // changes end at one idle past it. A fresh server has no overlay
        // to drop.
        if first && dropped.is_empty() {
            self.unpushed = protect.then_some(read);
        } else if let Some(pushed) = self.protect(read, &dropped)? {
            mark = pushed;
        }
        let settling = Instant::now();
        self.settle(mark, brake)?;
        self.roots_legs = Some((
            roots_ms,
            u64::try_from(settling.elapsed().as_millis()).unwrap_or(u64::MAX),
        ));
        Ok(())
    }

    /// Overlays the `read` files — Dart files under the included roots
    /// that carry no overlay yet, each read under a stable stat — up to
    /// [`PROTECT_CAP`] bytes, removes the `dropped` overlays in the same
    /// push, and returns the push's settle baseline ([`Server::update`];
    /// `None` when nothing was pushed).
    ///
    /// The push follows `analysis.setAnalysisRoots`, never precedes it:
    /// the overlay file system answers every folder listing and folder
    /// existence check by scanning all overlays
    /// (`OverlayResourceProvider._overlaysInFolder` / `_hasOverlayIn`),
    /// so overlays standing while the server builds its contexts cost
    /// folders × overlays — 130 s of a 22,000-file workspace's
    /// `setAnalysisRoots` (20,000 folders, 25,000 overlays), against
    /// 13–20 s for the same push past it, where each overlay is a
    /// `changeFile` of unchanged bytes.
    fn protect(
        &mut self,
        read: Vec<(PathBuf, Stat, String)>,
        dropped: &[PathBuf],
    ) -> Result<Option<Mark>, Fault> {
        let mut bytes = 0;
        let mut changes: serde_json::Map<String, Value> = dropped
            .iter()
            .map(|path| (path.display().to_string(), json!({"type": "remove"})))
            .collect();
        for (path, stat, content) in read {
            bytes += content.len();
            if bytes > PROTECT_CAP {
                break;
            }
            changes.insert(
                path.display().to_string(),
                json!({"type": "add", "content": content}),
            );
            self.overlaid.insert(path.clone());
            self.unverified.push((path, stat));
        }
        if changes.is_empty() {
            return Ok(None);
        }
        self.update(changes).map(Some)
    }

    /// `analysis.updateContent` of `changes`; returns the status counters
    /// as of its response, the settle baseline of the change: the first
    /// idle past it is the change's analysis complete.
    ///
    /// No idle decided before the change registered can follow the
    /// response. The handler (`AnalysisUpdateContentHandler.handle`) runs
    /// `changeFile` on every file and writes the response with no `await`
    /// in between, and from that `changeFile` on the scheduler cannot turn
    /// idle without applying and analyzing the change
    /// (`AnalysisDriverScheduler._run` applies pending changes and checks
    /// for work in one synchronous step). A status the scheduler decided
    /// earlier reaches the stream through a microtask
    /// (`StatusSupport` adds to an async `StreamController`), so it could
    /// trail the response only if the scheduler decided it within the
    /// handler's own event-loop task, before the handler ran. It cannot:
    /// the request arrives in a timer task of its own (the server's
    /// `debounceRequests`), every task starts with no microtask pending
    /// (the VM drains them after each callback), and inside that task the
    /// scheduler resumes only when something completes what it waits on —
    /// its `_hasWork` monitor, which this handler's own `changeFile`
    /// notifies, or a `_pumpEventQueue` timer, which is a task of its own.
    fn update(&mut self, changes: serde_json::Map<String, Value>) -> Result<Mark, Fault> {
        self.call("analysis.updateContent", json!({ "files": changes }))
    }

    /// Pushes the overlays the first roots assignment read and left for
    /// later ([`Server::assign_roots`]) and waits for the analysis they
    /// cause; nothing when none are pending. Every ask that may change,
    /// verify or re-root the server runs it first.
    ///
    /// # Errors
    ///
    /// [`Fault`] as in [`Server::start`].
    pub(crate) fn push_overlays(&mut self, brake: &mut dyn FnMut() -> bool) -> Result<(), Fault> {
        let Some(read) = self.unpushed.take() else {
            return Ok(());
        };
        match self.protect(read, &[])? {
            Some(mark) => self.settle(mark, brake),
            None => Ok(()),
        }
    }

    /// The overlays [`Server::protect`] pushed whose bytes the freshness
    /// baseline does not vouch for, as the overlays that replace them:
    /// a file whose baseline stat differs from the one it was read under
    /// is read again, and a file the baseline does not record drops its
    /// overlay — no diff would ever report its edits. Each overlay is
    /// checked until [`Server::overlays_verified`] says the replacements
    /// reached the server.
    pub(crate) fn verify_overlays(
        &self,
        baseline: &crate::snapshot::Snapshot,
    ) -> Vec<(PathBuf, Option<String>)> {
        stale_overlays(&self.unverified, baseline)
    }

    /// The replacements [`Server::verify_overlays`] named are on their way
    /// to the server: its overlays need no further check.
    pub(crate) fn overlays_verified(&mut self) {
        self.unverified.clear();
    }

    /// Whether [`Server::changed`] can take `overlays` in place: the
    /// server runs no analyzer plugins itself, every vanished file
    /// under the included roots carries an overlay (see the module docs),
    /// and no file is one the server's walk skips but an overlay would
    /// have it analyze ([`crate::sidecar::admit::shadowed`]) — no overlay
    /// may name such a file, and a fresh server leaves it out.
    #[must_use]
    pub fn absorbs(&self, overlays: &[(PathBuf, Option<String>)]) -> bool {
        let paths: Vec<&Path> = overlays.iter().map(|(path, _)| path.as_path()).collect();
        absorbable(overlays, self.protecting, &self.overlaid, &self.included)
            && crate::sidecar::admit::shadowed(&self.included, &paths).is_empty()
    }

    /// Whether the server runs analyzer plugins itself: its first roots
    /// assignment took no [`Server::protect`] posture.
    #[must_use]
    pub(crate) fn runs_plugins(&self) -> bool {
        !self.protecting
    }

    /// Whether the server's own file watcher covers `path`.
    fn watched(&self, path: &Path) -> bool {
        watched(&self.included, path)
    }

    /// Hands changed, added and vanished Dart files to the server — their
    /// `read_overlays` — and waits for the analysis.
    ///
    /// # Errors
    ///
    /// [`Fault`] as in [`Server::start`].
    pub fn changed(
        &mut self,
        overlays: &[(PathBuf, Option<String>)],
        mut brake: impl FnMut() -> bool,
    ) -> Result<(), Fault> {
        let vanished: Vec<&Path> = overlays
            .iter()
            .filter(|(path, content)| content.is_none() && !path.exists())
            .map(|(path, _)| path.as_path())
            .collect();
        let pending = vanished
            .iter()
            .filter(|path| self.overlaid.contains(**path) && self.watched(path))
            .filter_map(|path| watcher_pending(path))
            .max();
        if let Some(pending) = pending {
            std::thread::sleep(pending);
        }
        let changes: serde_json::Map<String, Value> = overlays
            .iter()
            .map(|(file, content)| {
                let overlay = match content {
                    Some(content) => {
                        self.overlaid.insert(file.clone());
                        json!({"type": "add", "content": content})
                    }
                    None => {
                        self.overlaid.remove(file);
                        json!({"type": "remove"})
                    }
                };
                (file.display().to_string(), overlay)
            })
            .collect();
        // A vanished file's rows go now: the server re-analyzes a removed
        // overlay's path as an empty file (or flushes it), never as the
        // file it was.
        if !vanished.is_empty() {
            let mut state = self.shared.state.lock();
            for path in vanished {
                if state
                    .files
                    .remove(path.display().to_string().as_str())
                    .is_some()
                {
                    state.epoch += 1;
                }
            }
        }
        // The response is the baseline ([`Server::update`]): a cycle the
        // server's file watcher started and ended before the change
        // registered is not this change's analysis.
        let mark = self.update(changes)?;
        self.settle(mark, &mut brake)
    }

    /// Merges the plugin sidecar's rows: each named file's sidecar share
    /// replaced (an empty list clears it), its server share untouched.
    pub(crate) fn merge_plugin_rows(&self, files: Vec<(Arc<str>, Vec<Row>)>) {
        let mut state = self.shared.state.lock();
        for (file, rows) in files {
            state.merge_plugin(file, rows);
        }
    }

    /// Replaces every file's plugin sidecar share with `files` — a fresh
    /// host's whole answer: a file it no longer reports keeps no row of
    /// the host it replaced.
    pub(crate) fn replace_plugin_rows(&self, files: Vec<(Arc<str>, Vec<Row>)>) {
        let mut state = self.shared.state.lock();
        state.clear_plugin();
        for (file, rows) in files {
            state.merge_plugin(file, rows);
        }
    }

    /// Waits out an analysis the server started on its own (its file
    /// watcher), so a report never reads a map mid-analysis.
    ///
    /// # Errors
    ///
    /// [`Fault`] as in [`Server::start`].
    pub fn wait_idle(&mut self, mut brake: impl FnMut() -> bool) -> Result<(), Fault> {
        let mark = self.mark();
        if !mark.analyzing {
            return Ok(());
        }
        self.settle(mark, &mut brake)
    }

    /// dartdev's report over the current error map.
    #[must_use]
    pub fn report(&self) -> Report {
        let state = self.shared.state.lock();
        Report::from_files(
            state
                .files
                .iter()
                .map(|(file, errors)| (&**file, errors.rows.as_slice())),
        )
    }

    /// dartdev's report over the error lists of the files `aims` cover —
    /// under a directory aim or identical to a `.dart` file aim, the same
    /// coverage `dart analyze <paths>` emits (a file aim's context root
    /// only ever analyzes `.dart` files). `None` when a `.dart` file aim
    /// names no analyzed file: the daemon's one context cannot serve a
    /// file the options exclude or the roots do not reach, so the caller
    /// falls back to a per-run `dart analyze`, which builds that file's
    /// own context root exactly as the oracle does.
    #[must_use]
    pub fn report_scoped(&self, aims: &[crate::Aim]) -> Option<Report> {
        let state = self.shared.state.lock();
        scoped_report(&state.files, aims)
    }

    /// The serialized `Answer::Report` line for `aims` (empty = the whole
    /// report), newline included — byte-identical to
    /// `serde_json::to_vec(&Answer::Report(report))` over the same error
    /// map by construction: the same rows, the same dartdev order, the
    /// same `priority_errors` sum. `None` in `report_scoped`'s case (a
    /// `.dart` file aim names no analyzed file).
    ///
    /// Two caches skip the rebuild: the whole line, one per aims shape,
    /// valid while the error-map epoch stands; and each file's rendered
    /// row fragments, so an edit re-renders only the files the push
    /// touched and re-sorts their keys — the rest of the line is reused.
    #[must_use]
    pub fn render(&self, aims: &[crate::Aim]) -> Option<Wire> {
        self.shared.state.lock().render(aims)
    }

    /// The `Answer::Face` wire bytes for `aims` under `face` — the header
    /// line (newline included) beside the rendered payload, rendered
    /// through `renderer` (the CLI's one writer) over the report's kept
    /// rows in dartdev order. `None` in `render`'s not-served case.
    #[cfg(unix)]
    #[must_use]
    pub fn render_face(
        &self,
        aims: &[crate::Aim],
        face: &Face,
        renderer: FaceRenderer,
    ) -> Option<Wire> {
        self.shared.state.lock().render_face(aims, face, renderer)
    }

    #[must_use]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The highest process-tree RSS sampled during this server's analyses,
    /// in bytes (`0` on a host without `ps`).
    #[must_use]
    pub fn peak(&self) -> u64 {
        self.peak
    }

    /// The metrics legs this server can vouch for: `(server_spawn_ms,
    /// roots_ms, first_pass_ms)`. `spawn_ms` is the current child's
    /// spawn-to-connect wall-clock; `roots_ms`/`first_pass_ms` are the
    /// last roots assignment's call round-trip and settle. The daemon
    /// reads them only on the arms that ran those operations this ask —
    /// a warm ask's values are the stale figures of an earlier start.
    #[must_use]
    pub fn metrics_legs(&self) -> (u64, u64, u64) {
        let (roots_ms, first_pass_ms) = self.roots_legs.unwrap_or((0, 0));
        (self.spawn_ms, roots_ms, first_pass_ms)
    }

    /// The last face render's `(covered files, kept rows)` — the metrics
    /// legs' `files`/`diagnostics`. `(0, 0)` before any face render or
    /// after a report-line render.
    #[cfg(unix)]
    #[must_use]
    pub fn face_counts(&self) -> (u64, u64) {
        self.shared.state.lock().face_counts.unwrap_or((0, 0))
    }

    /// `server.shutdown`, then the tree's kill and reap.
    pub fn shutdown(mut self) {
        if let Ok(id) = self.send("server.shutdown", Value::Null) {
            let deadline = Instant::now() + SHUTDOWN_GRACE;
            let mut state = self.shared.state.lock();
            while !state.responses.contains_key(&id) && state.fault.is_none() {
                if self
                    .shared
                    .changed
                    .wait_until(&mut state, deadline)
                    .timed_out()
                {
                    break;
                }
            }
        }
        self.kill();
    }

    fn kill(&mut self) {
        #[cfg(unix)]
        dartq_toolchain::proc::kill_tree(self.child.id());
        #[cfg(not(unix))]
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn mark(&self) -> Mark {
        self.shared.state.lock().mark()
    }

    fn send(&mut self, method: &str, params: Value) -> Result<u64, Fault> {
        self.next_id += 1;
        let id = self.next_id;
        let mut line =
            serde_json::to_vec(&json!({"id": id.to_string(), "method": method, "params": params}))
                .expect("a json value serializes");
        line.push(b'\n');
        self.stdin
            .write_all(&line)
            .and_then(|()| self.stdin.flush())
            .map_err(|error| {
                Fault::Server(format!("the analysis server stopped reading: {error}"))
            })?;
        Ok(id)
    }

    /// Sends a request and waits for its response; returns the status
    /// counters as of the response's place in the stream.
    fn call(&mut self, method: &str, params: Value) -> Result<Mark, Fault> {
        let id = self.send(method, params)?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let mut state = self.shared.state.lock();
        loop {
            if let Some(response) = state.responses.remove(&id) {
                return response
                    .map_err(|error| Fault::Server(format!("{method} failed: {error}")));
            }
            if let Some(fault) = &state.fault {
                return Err(Fault::Server(fault.clone()));
            }
            if self
                .shared
                .changed
                .wait_until(&mut state, deadline)
                .timed_out()
            {
                return Err(Fault::Server(format!(
                    "{method}: the analysis server never answered"
                )));
            }
        }
    }

    /// Waits until the analysis started after `mark` is complete, sampling
    /// the tree's RSS once per [`RSS_POLL`] for the peak, the budget and
    /// the growth brake. The cadence is by the clock, not per wake-up: a
    /// large analysis sends a notification per file. Past
    /// [`REQUEST_TIMEOUT`] the wait is a fault — a server that never
    /// reports idle is wedged, and `analyze_result` restarts it once
    /// before the caller falls back.
    ///
    /// A request that gives the server no work never turns it busy, so
    /// without plugins in the server a `server.getVersion` sent once the
    /// request has answered is the proof of no work: when its response
    /// arrives with no busy past an idle `mark`, the request gave none
    /// (Dart 3.11–3.13, the same code in each). Every piece of work
    /// reaches the scheduler through `AnalysisDriverScheduler.notify`
    /// (`addFile`, `changeFile`, `removeFile`), which turns the status
    /// working synchronously; the status reaches the wire through
    /// microtasks only (the scheduler's async `StreamController`, then
    /// `handleAnalysisEvent` → `_performOnIdleActions`, which writes it
    /// synchronously). `analysis.updateContent` notifies inside its
    /// handler's task; `analysis.setAnalysisRoots` answers only after
    /// `ContextManagerImpl.setRoots` completes, which either returns at
    /// once for unchanged roots or awaits the rebuild that adds every
    /// file. The barrier is read in an I/O task after that response was
    /// written, so every busy line the request caused precedes its
    /// response on the one output sink. A server that runs plugins keeps
    /// [`NO_WORK_GRACE`]: the plugin isolate's status flips are messages
    /// of their own, ordered by nothing the barrier can see.
    fn settle(&mut self, mark: Mark, brake: &mut dyn FnMut() -> bool) -> Result<(), Fault> {
        let barrier = if self.protecting {
            Some(self.send("server.getVersion", json!({}))?)
        } else {
            None
        };
        let answered = Instant::now();
        let mut sampled = answered;
        let mut state = self.shared.state.lock();
        loop {
            if let Some(fault) = &state.fault {
                return Err(Fault::Server(fault.clone()));
            }
            // The barrier's response is awaited on every path, so none is
            // left behind in the map: past an idle it is already in, or
            // follows within one event-loop turn.
            let quiet = match barrier {
                Some(id) => state.responses.contains_key(&id),
                None => answered.elapsed() >= NO_WORK_GRACE,
            };
            if state.settled(mark, quiet) && (barrier.is_none() || quiet) {
                if let Some(id) = barrier {
                    state.responses.remove(&id);
                }
                return Ok(());
            }
            if answered.elapsed() >= REQUEST_TIMEOUT {
                return Err(Fault::Server(
                    "the analysis server never finished analyzing".into(),
                ));
            }
            self.shared
                .changed
                .wait_until(&mut state, sampled + RSS_POLL);
            if sampled.elapsed() < RSS_POLL {
                continue;
            }
            sampled = Instant::now();
            let measured = tree_rss(self.child.id());
            self.peak = self.peak.max(measured);
            if let Some(budget) = self.budget
                && measured > budget
            {
                drop(state);
                self.kill();
                return Err(Fault::Budget { budget, measured });
            }
            // The growth brake: the host is under the critical floor and
            // this job is the youngest active heavy holder — the machine
            // comes first. The observed peak rides out so the daemon can
            // book it as the job's lease before the client re-queues.
            if brake() {
                let peak = self.peak;
                drop(state);
                self.kill();
                return Err(Fault::Yield { peak });
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.kill();
        }
    }
}

/// `files` read as UTF-8, each kept only when its stat after the read is
/// the one the walk saw — a file moving under the read stays on disk.
fn read_stable(files: Vec<(PathBuf, Stat)>) -> Vec<(PathBuf, Stat, String)> {
    files
        .into_par_iter()
        .filter_map(|(path, stat)| {
            let content = std::fs::read_to_string(&path).ok()?;
            (crate::snapshot::stat(&path) == Some(stat)).then_some((path, stat, content))
        })
        .collect()
}

fn watched(included: &[PathBuf], path: &Path) -> bool {
    included.iter().any(|root| path.starts_with(root))
}

/// [`Server::absorbs`] over the server's posture, overlay set and
/// included roots.
fn absorbable(
    overlays: &[(PathBuf, Option<String>)],
    protecting: bool,
    overlaid: &FxHashSet<PathBuf>,
    included: &[PathBuf],
) -> bool {
    overlays.is_empty()
        || (protecting
            && overlays.iter().all(|(path, content)| {
                content.is_some()
                    || overlaid.contains(path)
                    || !watched(included, path)
                    || path.exists()
            }))
}

/// The overlays a roots assignment from `old` to `new` included roots
/// keeps — under a root both sets cover, where the daemon's diffs kept
/// them current — and the ones it removes: every other overlay, which
/// either lies under no new root or is read again
/// ([`Server::assign_roots`]; a re-read overlay replaces its removal).
fn split_overlays(
    overlaid: FxHashSet<PathBuf>,
    old: &[PathBuf],
    new: &[PathBuf],
) -> (FxHashSet<PathBuf>, Vec<PathBuf>) {
    let (kept, mut dropped): (Vec<PathBuf>, Vec<PathBuf>) = overlaid
        .into_iter()
        .partition(|path| watched(old, path) && watched(new, path));
    dropped.sort();
    (kept.into_iter().collect(), dropped)
}

/// [`Server::verify_overlays`] over `unverified`.
fn stale_overlays(
    unverified: &[(PathBuf, Stat)],
    baseline: &crate::snapshot::Snapshot,
) -> Vec<(PathBuf, Option<String>)> {
    unverified
        .iter()
        .filter_map(|(path, stat)| match baseline.stat_of(path) {
            Some(now) if now == *stat => None,
            Some(_) => {
                let content = std::fs::read_to_string(path).ok();
                Some((path.clone(), content))
            }
            None => Some((path.clone(), None)),
        })
        .collect()
}

/// How much of [`WATCHER_GRACE`] is left since `path` vanished — dated by
/// the mtime of its nearest surviving ancestor directory, which the
/// unlink (or the removal of the directory that held it) moved. `None`
/// once the window has passed.
fn watcher_pending(path: &Path) -> Option<Duration> {
    let removed = path
        .ancestors()
        .skip(1)
        .find_map(|dir| std::fs::metadata(dir).and_then(|meta| meta.modified()).ok())?;
    let since = std::time::SystemTime::now()
        .duration_since(removed)
        .unwrap_or_default();
    WATCHER_GRACE
        .checked_sub(since)
        .filter(|left| !left.is_zero())
}

#[cfg(unix)]
fn tree_rss(pid: u32) -> u64 {
    dartq_toolchain::proc::tree_rss_bytes(pid)
}

#[cfg(not(unix))]
fn tree_rss(_pid: u32) -> u64 {
    0
}

/// Each changed file's bytes as of now — the caller read the freshness
/// stat just above: an add overlay pins exactly what was on disk, so the
/// server (and the plugin sidecar, which gets the same bytes) never
/// analyzes a half-written save; a file that cannot be read back
/// (deleted mid-request, or not UTF-8) is `None`, the remove overlay
/// under which the server re-reads it from disk. Each entry is a
/// `changeFile` either way.
pub(crate) fn read_overlays(files: &[PathBuf]) -> Vec<(PathBuf, Option<String>)> {
    files
        .iter()
        .map(|file| (file.clone(), std::fs::read_to_string(file).ok()))
        .collect()
}

/// dartdev's root spelling: the realpath with trailing separators trimmed.
fn root_spelling(root: &Path) -> String {
    let spelled = root.display().to_string();
    let trimmed = spelled.trim_end_matches(std::path::MAIN_SEPARATOR);
    if trimmed.is_empty() {
        spelled
    } else {
        trimmed.to_owned()
    }
}

/// The `included` set the server is asked to analyze, canonicalized to
/// one context root per distinct analysis unit — the duplicate-context
/// pass elimination (#4311). The analysis server builds a context per
/// `included` root that names a different package-config closure, so a
/// nested pub workspace's member aimed alongside its outer workspace
/// root pays two full analysis passes over the same files; the printed
/// report dedups the pushes, but the wall is paid twice.
///
/// The canonical set drops a root that is a strict descendant of a kept
/// ancestor when the ancestor's walk reaches it under the same package
/// config — the server's own auto-created context then covers the
/// subtree once. Two guards keep a descendant root when dropping it
/// would change what the server analyzes:
///
/// * **Dot-prefixed components**: `_createContextRootsIn.isExcluded`
///   skips any folder whose `shortName` starts with `.` — a descendant
///   under `.dart_tool`, `.idea`, etc. is unreachable by the ancestor's
///   walk, so its explicit root is the only one that analyzes it.
/// * **`analysis_options.yaml` `exclude:` patterns**: a descendant whose
///   path the nearest governing options file excludes (or any options
///   file between the ancestor and the descendant's parent excludes) is
///   skipped by the ancestor's walk — the explicit root must stay so
///   the file still gets analyzed under its own context.
///
/// `include:` chains and non-glob-safe patterns (`**`, `{`, `}`, `[`,
/// `]`) keep the descendant: the included file's options may differ
/// from the ancestor's, and a mis-evaluated glob could wrongly drop a
/// needed root.
///
/// The function is pure: the caller's `roots` order and the server's
/// `excluded` parameter (always empty upstream) are unchanged — only the
/// `included` list is narrowed. A descendant that survives the guards
/// is kept verbatim.
pub(crate) fn analysis_included(roots: &[PathBuf]) -> Vec<PathBuf> {
    // Sort shallow-first (ties by path) so an ancestor is always judged
    // before its descendants — a dropped descendant never shields a
    // deeper one — and the kept set comes out in one canonical order no
    // matter how the caller spelled the input. Identical roots dedup.
    let mut ordered: Vec<PathBuf> = roots.to_vec();
    ordered.sort_by(|a, b| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| a.cmp(b))
    });
    ordered.dedup();
    let mut kept: Vec<PathBuf> = Vec::with_capacity(ordered.len());
    for root in ordered {
        // A root is dropped when a kept ancestor's walk reaches it:
        // strict descendant, no dot-prefixed component in between, and
        // no options `exclude:` pattern matching it.
        let drop = kept
            .iter()
            .any(|ancestor| descendant_reachable(ancestor, &root));
        if !drop {
            kept.push(root);
        }
    }
    kept
}

/// Whether `descendant`'s path is reachable by `ancestor`'s context
/// walk — the guards of [`analysis_included`]. Returns `false` when
/// `ancestor` does not strictly contain `descendant`, when a
/// dot-prefixed component sits between them, or when an
/// `analysis_options.yaml` `exclude:` pattern matches the descendant.
fn descendant_reachable(ancestor: &Path, descendant: &Path) -> bool {
    let rel = match descendant.strip_prefix(ancestor) {
        Ok(rel) if !rel.as_os_str().is_empty() => rel,
        _ => return false,
    };
    // Guard 1: a dot-prefixed component in the relative path means the
    // ancestor's walk skips this subtree (`isExcluded` checks
    // `shortName.startsWith('.')`).
    if rel.components().any(|c| {
        c.as_os_str()
            .as_encoded_bytes()
            .first()
            .is_some_and(|b| *b == b'.')
    }) {
        return false;
    }
    // Guard 2: an `analysis_options.yaml` `exclude:` pattern that
    // matches the descendant's path (relative to the options file's
    // parent) means the ancestor's walk skips it.
    if options_exclude_matches(ancestor, descendant) {
        return false;
    }
    true
}

/// Whether any `analysis_options.yaml` governing `descendant` carries
/// an `exclude:` pattern matching `descendant`'s path or any directory
/// above it inside the options file's scope. The candidates are the
/// options files the ancestor's context collects: the nearest
/// `analysis_options.yaml` at or above the ancestor (its governing
/// file), then every options file in the directories strictly between
/// the ancestor and the descendant's parent, inclusive of the parent —
/// the same set the server's `_getExcludedGlobs` builds for the
/// containing root as its walk descends.
///
/// Conservative by construction: `include:` chains, glob
/// metacharacters beyond `*`/`?`, unreadable or malformed YAML — every
/// case the simple evaluator cannot prove — returns `true` (the
/// descendant root stays).
fn options_exclude_matches(ancestor: &Path, descendant: &Path) -> bool {
    let mut candidates: Vec<PathBuf> = Vec::new();
    // The governing file: walk up from the ancestor, first
    // `analysis_options.yaml` found.
    for dir in ancestor.ancestors() {
        let candidate = dir.join("analysis_options.yaml");
        if candidate.is_file() {
            candidates.push(candidate);
            break;
        }
    }
    // The intermediate options files: every directory the ancestor's
    // walk descends through on the way to the descendant, down to and
    // including the descendant's parent. The descendant's own
    // `analysis_options.yaml` (if any) governs its children, not the
    // descendant folder itself — it is not a candidate.
    let mut dir = ancestor.to_path_buf();
    while let Ok(rel) = descendant.strip_prefix(&dir) {
        let Some(first) = rel.components().next() else {
            break;
        };
        dir.push(first);
        let candidate = dir.join("analysis_options.yaml");
        if candidate.is_file() {
            candidates.push(candidate);
        }
        if dir == descendant.parent().unwrap_or(descendant) {
            break;
        }
    }
    candidates
        .iter()
        .any(|options| exclude_pattern_matches(options, descendant))
}

/// Whether `options`'s `analyzer.exclude:` list contains a pattern
/// matching `descendant`'s path — or any directory above it — relative
/// to `options`'s parent directory. The walk checks `isExcluded` per
/// folder, so a pattern matching an ancestor directory of the
/// descendant excludes the whole subtree beneath it. The match is the
/// server's `Glob` semantics: `*` within a segment, `?` one character,
/// `**` across segments. Unreadable files, `include:` chains, and
/// patterns the evaluator cannot prove all keep the descendant
/// (return `true`).
fn exclude_pattern_matches(options: &Path, descendant: &Path) -> bool {
    let Some(parent) = options.parent() else {
        return true; // cannot relativize — keep
    };
    let Ok(rel) = descendant.strip_prefix(parent) else {
        return false; // outside this options file's scope
    };
    let Ok(text) = std::fs::read_to_string(options) else {
        return true; // unreadable — keep
    };
    // A top-level `include:` key means the options file's excludes may
    // come from an included file this scan cannot see — keep.
    if text.lines().any(|line| {
        let trimmed = line.trim_start();
        !line.starts_with(' ')
            && !line.starts_with('\t')
            && trimmed
                .split(':')
                .next()
                .is_some_and(|key| key.trim() == "include")
    }) {
        return true;
    }
    // The `exclude:` list lives under the top-level `analyzer:` key —
    // a two-level scan: enter `analyzer:`, then collect `- item` lines
    // under its `exclude:` key until the next key at the same or a
    // shallower indent.
    let Some(patterns) = analyzer_exclude_patterns(&text) else {
        return true; // malformed — keep
    };
    // Every directory prefix of the descendant's relative path is a
    // folder the walk visits before reaching the descendant: a pattern
    // matching any of them excludes the descendant's subtree.
    let mut prefixes: Vec<String> = Vec::new();
    let mut current = String::new();
    for component in rel.components() {
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(&component.as_os_str().to_string_lossy());
        prefixes.push(current.clone());
    }
    patterns
        .iter()
        .any(|pattern| prefixes.iter().any(|prefix| glob_match(pattern, prefix)))
}

/// Extracts the `analyzer.exclude:` pattern strings from options YAML
/// text. Returns `None` when the file's structure is too unusual for
/// the line scan to trust (the caller keeps the descendant). The scan
/// is deliberately narrow: `analyzer:` at column 0, `exclude:` nested
/// one level under it, `- item` entries under that.
fn analyzer_exclude_patterns(text: &str) -> Option<Vec<String>> {
    let mut in_analyzer = false;
    let mut analyzer_indent = 0usize;
    let mut in_exclude = false;
    let mut exclude_indent = 0usize;
    let mut patterns = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let trimmed = line.trim_start();
        // Leaving `analyzer:` ends its block.
        if in_analyzer && indent <= analyzer_indent && !trimmed.starts_with("analyzer:") {
            break;
        }
        if !in_analyzer {
            if indent == 0 && trimmed.starts_with("analyzer:") {
                // Flow-style (`analyzer: {…}`) or a scalar value is
                // beyond the line scan — keep the descendant.
                if trimmed["analyzer:".len()..].trim().is_empty() {
                    in_analyzer = true;
                    analyzer_indent = indent;
                } else {
                    return None;
                }
            }
            continue;
        }
        // Inside `analyzer:`: `exclude:` at one level deeper.
        if !in_exclude {
            if indent > analyzer_indent && trimmed.starts_with("exclude:") {
                // Flow-style or scalar `exclude:` is beyond the scan.
                if trimmed["exclude:".len()..].trim().is_empty() {
                    in_exclude = true;
                    exclude_indent = indent;
                } else {
                    return None;
                }
            }
            continue;
        }
        // Inside `exclude:`: `- item` lines, or the block ends at a
        // key at the same-or-shallower indent.
        if indent <= exclude_indent && !trimmed.starts_with("- ") {
            break;
        }
        if let Some(item) = trimmed.strip_prefix("- ") {
            let pattern = item.trim().trim_matches(|c| c == '\'' || c == '"');
            if pattern.is_empty() {
                return None;
            }
            patterns.push(pattern.to_owned());
        }
    }
    Some(patterns)
}

/// The recursive glob matcher over a `/`-separated relative path: `*`
/// matches within a segment, `?` one character, `**` across segments.
/// The server's `Glob` uses posix separators, so callers spell paths
/// with `/`. Conservative: `**` crosses `/`, `*` and
/// `?` stay within a segment, and a pattern containing `{`, `}`, `[`,
/// `]` (character classes and alternation the simple evaluator does
/// not implement) returns `true` — the caller keeps the descendant.
fn glob_match(pattern: &str, text: &str) -> bool {
    // One fuel budget for the whole match: `**/` prefix and `**`
    // segment backtracking are both exponential on adversarial patterns,
    // so exhaustion answers `true` — the conservative keep, never a
    // wrong drop (the caller keeps the descendant root).
    let mut fuel = 100_000u32;
    glob_match_fuel(pattern, text, &mut fuel)
}

fn glob_match_fuel(pattern: &str, text: &str, fuel: &mut u32) -> bool {
    if *fuel == 0 {
        return true;
    }
    *fuel -= 1;
    // Character classes and alternation are beyond the simple
    // evaluator — keep the descendant rather than misjudge.
    if pattern.contains(['{', '}', '[', ']']) {
        return true;
    }
    // Fast path: no metacharacters — literal compare.
    if !pattern.contains('*') && !pattern.contains('?') {
        return pattern == text;
    }
    // `**/` at the start matches zero or more leading directories.
    if let Some(rest) = pattern.strip_prefix("**/") {
        if glob_match_fuel(rest, text, fuel) {
            return true;
        }
        for (i, c) in text.char_indices() {
            if c == '/' && glob_match_fuel(rest, &text[i + 1..], fuel) {
                return true;
            }
        }
        return false;
    }
    // Trailing `/**` matches the directory and everything under it.
    if let Some(prefix) = pattern.strip_suffix("/**") {
        return text == prefix || text.starts_with(&format!("{prefix}/"));
    }
    // Segment-wise match.
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let txt_segs: Vec<&str> = text.split('/').collect();
    segment_match(&pat_segs, &txt_segs, fuel)
}

/// Matches pattern segments against text segments: `**` consumes zero
/// or more text segments, other segments match literally with `*`/`?`
/// wildcards within the segment.
fn segment_match(pattern: &[&str], text: &[&str], fuel: &mut u32) -> bool {
    if *fuel == 0 {
        return true;
    }
    *fuel -= 1;
    if pattern.is_empty() {
        return text.is_empty();
    }
    if pattern[0] == "**" {
        for skip in 0..=text.len() {
            if segment_match(&pattern[1..], &text[skip..], fuel) {
                return true;
            }
        }
        return false;
    }
    if text.is_empty() {
        return false;
    }
    segment_glob_match(pattern[0], text[0], fuel) && segment_match(&pattern[1..], &text[1..], fuel)
}

/// Matches one pattern segment against one text segment: `*` any
/// sequence, `?` one character, all else literal. `fuel` is the shared
/// match budget — `*` backtracking is exponential in the star count on
/// adversarial input, so exhaustion answers `true` (the conservative
/// keep, never a wrong drop).
fn segment_glob_match(pattern: &str, text: &str, fuel: &mut u32) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    segment_glob_inner(&p, &t, fuel)
}

fn segment_glob_inner(pattern: &[char], text: &[char], fuel: &mut u32) -> bool {
    if *fuel == 0 {
        return true;
    }
    *fuel -= 1;
    if pattern.is_empty() {
        return text.is_empty();
    }
    match pattern[0] {
        '*' => {
            for skip in 0..=text.len() {
                if segment_glob_inner(&pattern[1..], &text[skip..], fuel) {
                    return true;
                }
            }
            false
        }
        '?' => !text.is_empty() && segment_glob_inner(&pattern[1..], &text[1..], fuel),
        c => {
            !text.is_empty() && text[0] == c && segment_glob_inner(&pattern[1..], &text[1..], fuel)
        }
    }
}

/// The scoped report over one error map: the covered files' rows, or
/// `None` when a `.dart` file aim names no analyzed file (the per-run
/// fallback signal).
fn scoped_report(files: &FxHashMap<Arc<str>, FileErrors>, aims: &[crate::Aim]) -> Option<Report> {
    for aim in aims {
        if let crate::Aim::File(file) = aim
            && file.extension().is_some_and(|ext| ext == "dart")
            && !files
                .get(file.display().to_string().as_str())
                .is_some_and(|errors| errors.served)
        {
            return None;
        }
    }
    Some(Report::from_files(files.iter().filter_map(
        |(file, errors)| {
            crate::covered(Path::new(&**file), aims).then_some((&**file, errors.rows.as_slice()))
        },
    )))
}

/// The report line's face key — the compat arm of the answer cache, and
/// the answered-turn record's tag for a face-less ask (#4278): one
/// spelling, shared by the in-memory cache and the on-disk record family.
pub(crate) const REPORT_FACE: &[u8] = b"report";

impl State {
    /// The render behind [`Server::render`]: cache check, per-file
    /// fragment rebuild, sort, splice — all under the one state lock.
    fn render(&mut self, aims: &[crate::Aim]) -> Option<Wire> {
        self.served(aims)?;
        let key = (aims_key(aims), REPORT_FACE.to_vec());
        if let Some(hit) = self.answers.get(&key)
            && hit.epoch == self.epoch
        {
            return Some(hit.wire.clone());
        }
        // The spliced row's sort view: keys by reference, rows by
        // reference — the sort and the join move no row data, and the
        // write serializes each `Row` in place (the one representation
        // the daemon keeps).
        struct Srow<'a> {
            rank: u8,
            file16: &'a [u16],
            offset: u32,
            msg16: &'a [u16],
            row: &'a Row,
        }
        let mut srows: Vec<Srow<'_>> = Vec::new();
        let mut priority = 0usize;
        for (file, errors) in &mut self.files {
            if !aims.is_empty() && !crate::covered(Path::new(&**file), aims) {
                continue;
            }
            let rows = &errors.rows;
            let seg = errors.segs.get_or_insert_with(|| file_seg(file, rows));
            priority += seg.priority;
            srows.extend(seg.kept.iter().map(|frag| Srow {
                rank: frag.rank,
                file16: &seg.file16,
                offset: frag.offset,
                msg16: &frag.msg16,
                row: &rows[frag.row as usize],
            }));
        }
        // dartdev's `AnalysisError.compareTo` over the precomputed legs.
        srows.sort_by(|a, b| {
            a.rank
                .cmp(&b.rank)
                .then_with(|| a.file16.cmp(b.file16))
                .then_with(|| a.offset.cmp(&b.offset))
                .then_with(|| a.msg16.cmp(b.msg16))
        });
        let mut out = Vec::with_capacity(64 * 1024);
        out.extend_from_slice(b"{\"Report\":{\"rows\":[");
        for (index, srow) in srows.iter().enumerate() {
            if index > 0 {
                out.push(b',');
            }
            serde_json::to_writer(&mut out, srow.row).expect("a row serializes");
        }
        out.extend_from_slice(b"],\"priority_errors\":");
        out.extend_from_slice(priority.to_string().as_bytes());
        out.extend_from_slice(b"}}");
        out.push(b'\n');
        let wire = Wire::Line(out.into());
        self.answers.insert(
            key,
            CachedLine {
                epoch: self.epoch,
                wire: wire.clone(),
                counts: (0, 0),
            },
        );
        Some(wire)
    }

    /// The render behind [`Server::render_face`]: the report's kept rows
    /// in dartdev order through the CLI's writer, wrapped in the
    /// `Answer::Face` header line plus payload.
    #[cfg(unix)]
    fn render_face(
        &mut self,
        aims: &[crate::Aim],
        face: &Face,
        renderer: FaceRenderer,
    ) -> Option<Wire> {
        self.served(aims)?;
        let face_key = serde_json::to_vec(face).expect("a face serializes");
        let key = (aims_key(aims), face_key);
        if let Some(hit) = self.answers.get(&key)
            && hit.epoch == self.epoch
        {
            // The hit's counts were computed at render time and ride the
            // cache entry — a metrics ask over a cached face still reads
            // this shape's own numbers.
            self.face_counts = Some(hit.counts);
            return Some(hit.wire.clone());
        }
        // The face's row view: `&Row` references beside the sort legs, so
        // the sort and the writer read the error map, never a clone.
        struct Srow<'a> {
            rank: u8,
            file16: &'a [u16],
            offset: u32,
            msg16: &'a [u16],
            row: &'a Row,
        }
        let mut srows: Vec<Srow<'_>> = Vec::new();
        let mut covered_files = 0u64;
        let mut priority = 0usize;
        for (file, errors) in &mut self.files {
            if !aims.is_empty() && !crate::covered(Path::new(&**file), aims) {
                continue;
            }
            covered_files += 1;
            let rows = &errors.rows;
            let seg = errors.segs.get_or_insert_with(|| file_seg(file, rows));
            priority += seg.priority;
            // Each fragment indexes its own `Row` — the one
            // representation the daemon keeps.
            srows.extend(seg.kept.iter().map(|frag| Srow {
                rank: frag.rank,
                file16: &seg.file16,
                offset: frag.offset,
                msg16: &frag.msg16,
                row: &rows[frag.row as usize],
            }));
        }
        let counts = (covered_files, srows.len() as u64);
        self.face_counts = Some(counts);
        srows.sort_by(|a, b| {
            a.rank
                .cmp(&b.rank)
                .then_with(|| a.file16.cmp(b.file16))
                .then_with(|| a.offset.cmp(&b.offset))
                .then_with(|| a.msg16.cmp(b.msg16))
        });
        let rows: Vec<&Row> = srows.iter().map(|srow| srow.row).collect();
        let mut render = renderer(&rows, face);
        // The renderer sees the kept rows only: the priority-file ERROR
        // rows the faces leave out still make the exit code 3.
        render.meta.priority_errors = u32::try_from(priority).unwrap_or(u32::MAX);
        // The wire is the header line (the `Answer::Face` meta member plus
        // the payload length) beside the raw payload the client reads as
        // `bytes` after that line. The two runs stay separate — the header
        // is small and the payload is 100 MB-class on a whole-repo face,
        // and a stitched copy would move all of it. An over-cap payload is
        // a `NotServed`, the client's per-run fallback.
        let header = crate::daemon::face_header(&render.meta, render.bytes.len())?;
        let wire = Wire::Face {
            head: header.into(),
            body: render.bytes.into(),
        };
        self.answers.insert(
            key,
            CachedLine {
                epoch: self.epoch,
                wire: wire.clone(),
                counts,
            },
        );
        Some(wire)
    }

    /// `render`'s not-served gate: `None` when a `.dart` file aim names no
    /// analyzed file — the caller falls back to a per-run `dart analyze`,
    /// which builds that file's own context root exactly as the oracle
    /// does.
    fn served(&self, aims: &[crate::Aim]) -> Option<()> {
        for aim in aims {
            if let crate::Aim::File(file) = aim
                && file.extension().is_some_and(|ext| ext == "dart")
                && !self
                    .files
                    .get(file.display().to_string().as_str())
                    .is_some_and(|errors| errors.served)
            {
                return None;
            }
        }
        Some(())
    }

    /// One file's server push: its server share replaced, the sidecar's
    /// share kept.
    fn push_server(&mut self, file: Arc<str>, rows: Vec<Row>) {
        self.epoch += 1;
        match self.files.get_mut(&file) {
            Some(errors) => {
                let server = rows.len();
                drop(errors.rows.splice(..errors.server, rows));
                errors.server = server;
                errors.served = true;
                errors.segs = None;
            }
            None => {
                let server = rows.len();
                self.files.insert(
                    file,
                    FileErrors {
                        rows,
                        server,
                        served: true,
                        segs: None,
                    },
                );
            }
        }
    }

    /// Drops every file's sidecar share; entries only the sidecar filled
    /// go whole.
    fn clear_plugin(&mut self) {
        self.files.retain(|_, errors| errors.served);
        for errors in self.files.values_mut() {
            if errors.rows.len() > errors.server {
                errors.rows.truncate(errors.server);
                errors.segs = None;
            }
        }
        self.epoch += 1;
    }

    /// One file's sidecar rows: its sidecar share replaced, the server's
    /// kept. Rows for a file the server never pushed open an entry the
    /// served gate does not count.
    fn merge_plugin(&mut self, file: Arc<str>, mut rows: Vec<Row>) {
        for row in &mut rows {
            row.location.file = Arc::clone(&file);
            if self.zero_context_offsets {
                row.zero_context_offsets();
            }
        }
        match self.files.get_mut(&file) {
            Some(errors) => {
                errors.rows.truncate(errors.server);
                errors.rows.extend(rows);
                errors.segs = None;
            }
            None if rows.is_empty() => return,
            None => {
                self.files.insert(
                    file,
                    FileErrors {
                        rows,
                        server: 0,
                        served: false,
                        segs: None,
                    },
                );
            }
        }
        self.epoch += 1;
    }
}

/// One file's error list outside a server: what the library cache stores
/// from a settled error map and renders back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CachedFile {
    pub path: Arc<str>,
    /// The server's rows, then the plugin sidecar's.
    pub rows: Vec<Row>,
    /// Whether the server pushed the file (see [`FileErrors::served`]).
    pub served: bool,
}

/// Renders an error map the library cache rebuilt through the server's
/// own render — the same filter, order and writer, so the bytes are the
/// ones the server's map would have rendered. Returns the wire and the
/// face counts (`(0, 0)` on the report line).
#[cfg(unix)]
pub(crate) fn render_cached(
    files: Vec<CachedFile>,
    aims: &[crate::Aim],
    face: Option<&Face>,
    renderer: FaceRenderer,
) -> Option<(Wire, (u64, u64))> {
    let mut state = State::default();
    // The aimed files' row fragments are cut all at once; the render
    // takes them as its own.
    let files: Vec<(Arc<str>, FileErrors)> = files
        .into_par_iter()
        .map(|file| {
            let aimed = aims.is_empty() || crate::covered(Path::new(&*file.path), aims);
            let segs = aimed.then(|| file_seg(&file.path, &file.rows));
            let errors = FileErrors {
                server: file.rows.len(),
                rows: file.rows,
                served: file.served,
                segs,
            };
            (file.path, errors)
        })
        .collect();
    state.files.reserve(files.len());
    for (path, errors) in files {
        state.files.insert(path, errors);
    }
    match face {
        Some(face) => {
            let wire = state.render_face(aims, face, renderer)?;
            Some((wire, state.face_counts.unwrap_or_default()))
        }
        None => Some((state.render(aims)?, (0, 0))),
    }
}

impl Server {
    /// The error map as it stands: every file's rows (the plugin rows
    /// merged) and whether the server pushed it.
    pub(crate) fn error_files(&self) -> Vec<CachedFile> {
        let state = self.shared.state.lock();
        state
            .files
            .iter()
            .map(|(path, errors)| CachedFile {
                path: Arc::clone(path),
                rows: errors.rows.clone(),
                served: errors.served,
            })
            .collect()
    }
}

/// The answer cache's key for one aims list: the canonical aims spelling
/// (variant-tagged, path-sorted, deduped, serialized) — asks that name
/// the same coverage in a different order reuse one line, in the cache
/// and in the answered-turn record's key (#4278) alike.
pub(crate) fn aims_key(aims: &[crate::Aim]) -> Vec<u8> {
    fn leg(aim: &crate::Aim) -> (u8, &Path) {
        match aim {
            crate::Aim::Dir(path) => (0, path.as_path()),
            crate::Aim::File(path) => (1, path.as_path()),
        }
    }
    let mut canonical: Vec<crate::Aim> = aims.to_vec();
    canonical.sort_by(|a, b| leg(a).cmp(&leg(b)));
    canonical.dedup();
    serde_json::to_vec(&canonical).expect("aims serialize")
}

/// One file's rendered share of the answer: its kept rows' sort facts
/// and serialized bytes and its `priority_errors` count — `Report::from_files`
/// restricted to this file, so the splice is dartdev's report by parts.
fn file_seg(file: &str, rows: &[Row]) -> FileSeg {
    let mut kept = Vec::new();
    let mut priority = 0;
    for (index, row) in rows.iter().enumerate() {
        if crate::report::kept(file, row) {
            kept.push(RowSeg {
                row: index as u32,
                rank: severity_rank(&row.severity),
                offset: row.location.offset,
                msg16: row.message.encode_utf16().collect(),
            });
        } else if row.severity == "ERROR" {
            // `!kept` is a dropped TODO-info or a priority-file ERROR —
            // the ERROR spelling is only the latter.
            priority += 1;
        }
    }
    FileSeg {
        file16: file.encode_utf16().collect(),
        kept: kept.into(),
        priority,
    }
}

#[derive(Deserialize)]
struct Message<'a> {
    id: Option<String>,
    event: Option<String>,
    /// The params subtree as a borrow of the line's own text — the
    /// protocol's big notifications (`analysis.errors`) never copy their
    /// payload: the small arms parse their subtree in place, and the
    /// errors arm deserializes its own params slice, never the whole line
    /// twice.
    #[serde(borrow, default)]
    params: Option<&'a serde_json::value::RawValue>,
    error: Option<Value>,
}

impl Message<'_> {
    /// The `params` subtree as a `Value` — the small-event arms'
    /// accessor (the `analysis.errors` arm never calls this: its payload
    /// reads the borrowed params slice directly).
    fn params(&self) -> Value {
        self.params
            .and_then(|raw| serde_json::from_str(raw.get()).ok())
            .unwrap_or(Value::Null)
    }
}

/// The one notification whose payload is worth megabytes: its rows
/// deserialize straight off the params slice — never through a `Value`
/// tree, which is the reader's one big transient allocation per file.
#[derive(Deserialize)]
struct ErrorsParams {
    file: String,
    errors: Vec<Row>,
}

/// The stdout reader: every protocol line updates the shared state.
fn read_messages(stdout: impl Read, shared: &Shared) {
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Message<'_>>(&line) else {
            continue;
        };
        let mut state = shared.state.lock();
        apply(&mut state, message);
        drop(state);
        shared.changed.notify_all();
    }
    let mut state = shared.state.lock();
    state
        .fault
        .get_or_insert_with(|| "the analysis server exited".into());
    drop(state);
    shared.changed.notify_all();
}

fn apply(state: &mut State, message: Message<'_>) {
    match message.event.as_deref() {
        Some("server.connected") => {
            state.connected = Some(
                message.params()["version"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            );
        }
        Some("server.status") => {
            if let Some(analyzing) = message.params()["analysis"]["isAnalyzing"].as_bool() {
                state.analyzing = analyzing;
                if analyzing {
                    state.busy += 1;
                } else {
                    state.idle += 1;
                }
            }
        }
        Some("analysis.errors") => {
            // The borrowed params slice is the one parse of the payload
            // text: `Message` copied nothing, the `errors` array never
            // becomes a `Value` tree, and a file's notification costs only
            // its `Row`s.
            let parsed = message
                .params
                .map(|raw| serde_json::from_str::<ErrorsParams>(raw.get()));
            match parsed {
                Some(Ok(ErrorsParams {
                    file,
                    errors: mut rows,
                })) => {
                    // The pushed list lives for the analysis's life:
                    // serde's growth slack is dead bytes per file, and
                    // every row's `location.file` names the one path the
                    // map key already holds — shared, not duplicated.
                    let file: Arc<str> = file.into();
                    state.codes.learn(&rows);
                    rows.shrink_to_fit();
                    for row in &mut rows {
                        row.location.file = Arc::clone(&file);
                        row.shrink();
                        if state.zero_context_offsets {
                            row.zero_context_offsets();
                        }
                    }
                    state.push_server(file, rows);
                }
                other => {
                    let error = match other {
                        Some(Err(error)) => error.to_string(),
                        _ => "the notification carries no params".into(),
                    };
                    let params = message.params();
                    let file = params["file"].as_str().unwrap_or_default();
                    state.fault = Some(format!("unreadable analysis.errors for {file}: {error}"));
                }
            }
        }
        Some("analysis.flushResults") => {
            state.epoch += 1;
            let params = message.params();
            for file in params["files"].as_array().into_iter().flatten() {
                if let Some(file) = file.as_str() {
                    state.files.remove(file);
                }
            }
        }
        Some(event @ ("server.error" | "server.pluginError")) => {
            let params = message.params();
            let text = params["message"].as_str().unwrap_or_default();
            state.fault = Some(format!("{event}: {text}"));
        }
        Some(_) => {}
        None => {
            if let Some(id) = message.id.and_then(|id| id.parse().ok()) {
                let response = match message.error {
                    Some(error) => Err(error["message"]
                        .as_str()
                        .unwrap_or("request failed")
                        .to_owned()),
                    None => Ok(state.mark()),
                };
                state.responses.insert(id, response);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(state: &mut State, line: &str) {
        apply(state, serde_json::from_str(line).expect("message"));
    }

    /// The reader's state machine: per-file replacement, flushes, status
    /// counters, responses, and faults.
    #[test]
    fn protocol_messages_update_the_error_map_and_status() {
        let mut state = State::default();
        feed(
            &mut state,
            r#"{"event":"server.connected","params":{"version":"1.40.1","pid":7}}"#,
        );
        assert_eq!(state.connected.as_deref(), Some("1.40.1"));
        feed(
            &mut state,
            r#"{"event":"server.status","params":{"analysis":{"isAnalyzing":true}}}"#,
        );
        let row = r#"{"severity":"INFO","type":"LINT","location":{"file":"/p/a.dart","offset":0,"length":1,"startLine":1,"startColumn":1,"endLine":1,"endColumn":2},"message":"m","code":"c","hasFix":false}"#;
        feed(
            &mut state,
            &format!(
                r#"{{"event":"analysis.errors","params":{{"file":"/p/a.dart","errors":[{row},{row}]}}}}"#
            ),
        );
        assert_eq!(state.files["/p/a.dart"].rows.len(), 2);
        feed(
            &mut state,
            &format!(
                r#"{{"event":"analysis.errors","params":{{"file":"/p/a.dart","errors":[{row}]}}}}"#
            ),
        );
        assert_eq!(
            state.files["/p/a.dart"].rows.len(),
            1,
            "the latest list replaces"
        );
        feed(
            &mut state,
            r#"{"event":"server.status","params":{"analysis":{"isAnalyzing":false}}}"#,
        );
        assert_eq!((state.busy, state.idle, state.analyzing), (1, 1, false));
        feed(
            &mut state,
            r#"{"event":"analysis.flushResults","params":{"files":["/p/a.dart"]}}"#,
        );
        assert!(state.files.is_empty());
        feed(&mut state, r#"{"id":"3","result":{}}"#);
        feed(
            &mut state,
            r#"{"id":"4","error":{"code":"X","message":"nope"}}"#,
        );
        assert_eq!(
            state.responses[&3],
            Ok(Mark {
                busy: 1,
                idle: 1,
                analyzing: false
            })
        );
        assert_eq!(state.responses[&4], Err("nope".into()));
        assert!(state.fault.is_none());
        feed(
            &mut state,
            r#"{"event":"server.error","params":{"isFatal":false,"message":"boom","stackTrace":""}}"#,
        );
        assert_eq!(state.fault.as_deref(), Some("server.error: boom"));
    }

    /// The plugin sidecar's merge: per file, the server's rows then the
    /// sidecar's, each side replaced on its own — a server push keeps the
    /// sidecar share, a sidecar merge keeps the server share; a file only
    /// the sidecar filled never passes the served gate, and the rendered
    /// line is dartdev's order over the union.
    #[test]
    fn plugin_rows_merge_beside_the_servers_and_render_in_order() {
        let row = |file: &str, offset: u32, severity: &str, code: &str| Row {
            severity: severity.into(),
            kind: "STATIC_WARNING".into(),
            location: crate::report::Location {
                file: file.into(),
                offset,
                length: 1,
                start_line: Some(1),
                start_column: Some(offset + 1),
                end_line: Some(1),
                end_column: Some(offset + 2),
            },
            message: format!("m{offset}"),
            correction: None,
            code: code.into(),
            url: None,
            context_messages: Vec::new(),
        };
        let push = |state: &mut State, file: &str, rows: &[Row]| {
            let errors = serde_json::to_string(rows).expect("rows");
            feed(
                state,
                &format!(
                    r#"{{"event":"analysis.errors","params":{{"file":"{file}","errors":{errors}}}}}"#
                ),
            );
        };
        let codes = |state: &State, file: &str| -> Vec<String> {
            state.files[file]
                .rows
                .iter()
                .map(|row| row.code.clone())
                .collect()
        };
        let a = "/p/lib/a.dart";
        let mut state = State::default();
        push(&mut state, a, &[row(a, 5, "INFO", "s1")]);
        state.merge_plugin(a.into(), vec![row(a, 1, "ERROR", "p1")]);
        assert_eq!(codes(&state, a), ["s1", "p1"], "server rows first");
        push(
            &mut state,
            a,
            &[row(a, 5, "INFO", "s1"), row(a, 7, "INFO", "s2")],
        );
        assert_eq!(
            codes(&state, a),
            ["s1", "s2", "p1"],
            "a server push keeps the plugin share"
        );
        state.merge_plugin(a.into(), vec![row(a, 2, "WARNING", "p2")]);
        assert_eq!(
            codes(&state, a),
            ["s1", "s2", "p2"],
            "a merge replaces only the plugin share"
        );
        state.merge_plugin(a.into(), Vec::new());
        assert_eq!(codes(&state, a), ["s1", "s2"], "an empty merge clears it");
        state.merge_plugin(a.into(), vec![row(a, 2, "WARNING", "p2")]);

        // A file only the sidecar filled: its rows report, but it is not
        // a served file; an empty merge for an unknown file adds nothing.
        let b = "/p/lib/b.dart";
        state.merge_plugin(b.into(), vec![row(b, 0, "INFO", "p3")]);
        state.merge_plugin("/p/lib/c.dart".into(), Vec::new());
        assert!(!state.files.contains_key("/p/lib/c.dart"));
        let file_aim = |path: &str| crate::Aim::File(PathBuf::from(path));
        assert!(state.served(&[file_aim(a)]).is_some());
        assert!(state.served(&[file_aim(b)]).is_none());
        push(&mut state, b, &[]);
        assert!(
            state.served(&[file_aim(b)]).is_some(),
            "the server's push serves it"
        );
        assert_eq!(codes(&state, b), ["p3"]);

        let Some(Wire::Line(line)) = state.render(&[]) else {
            panic!("a report line");
        };
        let answer: serde_json::Value = serde_json::from_slice(&line).expect("json");
        let order: Vec<&str> = answer["Report"]["rows"]
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| row["code"].as_str().expect("code"))
            .collect();
        assert_eq!(
            order,
            ["p2", "s1", "s2", "p3"],
            "dartdev order over the union"
        );
        // The merge moved the epoch: a later render is not a stale hit.
        state.merge_plugin(b.into(), Vec::new());
        let Some(Wire::Line(line)) = state.render(&[]) else {
            panic!("a report line");
        };
        assert!(!String::from_utf8_lossy(&line).contains("p3"));

        // A fresh host's whole answer replaces every plugin share: the
        // server's rows stay, a file only the old host filled goes.
        state.merge_plugin(
            "/p/lib/d.dart".into(),
            vec![row("/p/lib/d.dart", 0, "INFO", "p4")],
        );
        state.clear_plugin();
        assert_eq!(codes(&state, a), ["s1", "s2"]);
        assert!(!state.files.contains_key("/p/lib/d.dart"));
    }

    /// The errors arm's single parse: the borrowed params slice feeds
    /// `ErrorsParams` directly — the same `Row`s the old whole-line
    /// re-parse produced, in the same order, with every field intact.
    #[test]
    fn the_errors_arm_parses_params_once_into_identical_rows() {
        let mut state = State::default();
        let line = r#"{"event":"analysis.errors","params":{"file":"/p/lib/a.dart","errors":[{"severity":"ERROR","type":"COMPILE_TIME_ERROR","location":{"file":"/p/lib/a.dart","offset":7,"length":3,"startLine":2,"startColumn":5,"endLine":2,"endColumn":8},"message":"boom","code":"E1","hasFix":true},{"severity":"INFO","type":"LINT","location":{"file":"/p/lib/a.dart","offset":20,"length":1},"message":"lint me","code":"L1","hasFix":false}]}}"#;
        feed(&mut state, line);
        let rows = &state.files["/p/lib/a.dart"].rows;
        assert_eq!(rows.len(), 2);
        let first = &rows[0];
        assert_eq!(first.severity, "ERROR");
        assert_eq!(first.kind, "COMPILE_TIME_ERROR");
        assert_eq!(&*first.location.file, "/p/lib/a.dart");
        assert_eq!(first.location.offset, 7);
        assert_eq!(first.location.length, 3);
        assert_eq!(first.location.start_line, Some(2));
        assert_eq!(first.location.start_column, Some(5));
        assert_eq!(first.location.end_line, Some(2));
        assert_eq!(first.location.end_column, Some(8));
        assert_eq!(first.message, "boom");
        assert_eq!(first.code, "E1");
        assert!(first.context_messages.is_empty());
        let second = &rows[1];
        assert_eq!(second.severity, "INFO");
        assert_eq!(second.kind, "LINT");
        assert_eq!(second.location.start_line, None);
        assert_eq!(second.message, "lint me");
        assert_eq!(second.code, "L1");
    }

    /// On an SDK whose `dart analyze` prints context offsets as 0 (Dart
    /// 3.14 on), the pushed rows and the plugin rows carry 0; below it the
    /// server's offsets stand.
    #[test]
    fn context_offsets_follow_the_sdk_s_dart_analyze() {
        use crate::support::Version;
        assert!(!crate::report::zeroes_context_offsets(Version(3, 13, 7)));
        assert!(crate::report::zeroes_context_offsets(Version(3, 14, 0)));
        assert!(crate::report::zeroes_context_offsets(Version(3, 14, 5)));
        let line = r#"{"event":"analysis.errors","params":{"file":"/p/lib/a.dart","errors":[{"severity":"ERROR","type":"COMPILE_TIME_ERROR","location":{"file":"/p/lib/a.dart","offset":17,"length":1,"startLine":2,"startColumn":7,"endLine":2,"endColumn":8},"message":"The name 'A' is already defined.","code":"duplicate_definition","contextMessages":[{"message":"The first definition of this name.","location":{"file":"/p/lib/a.dart","offset":6,"length":1,"startLine":1,"startColumn":7,"endLine":1,"endColumn":8}}]}]}}"#;
        for zero in [false, true] {
            let mut state = State {
                zero_context_offsets: zero,
                ..State::default()
            };
            feed(&mut state, line);
            let plugin = state.files["/p/lib/a.dart"].rows.clone();
            state.merge_plugin("/p/lib/b.dart".into(), plugin);
            for file in ["/p/lib/a.dart", "/p/lib/b.dart"] {
                let row = &state.files[file].rows[0];
                let context = &row.context_messages[0].location;
                let expected = if zero { (0, 0) } else { (6, 1) };
                assert_eq!((context.offset, context.length), expected, "{file}");
                assert_eq!(context.start_line, Some(1), "lines and columns stand");
                assert_eq!(row.location.offset, 17, "the row's own offset stands");
            }
        }
    }

    /// A watcher cycle that starts and ends before an `updateContent`
    /// response is not the change's analysis: the response's own place
    /// in the stream is the baseline, and only an idle past it settles.
    #[test]
    fn a_change_settles_on_the_cycle_after_its_response() {
        let mut state = State::default();
        let before = state.mark();
        feed(
            &mut state,
            r#"{"event":"server.status","params":{"analysis":{"isAnalyzing":true}}}"#,
        );
        feed(
            &mut state,
            r#"{"event":"server.status","params":{"analysis":{"isAnalyzing":false}}}"#,
        );
        feed(&mut state, r#"{"id":"7","result":{}}"#);
        assert!(
            state.settled(before, false),
            "the pre-call baseline settles early"
        );
        let answered = state.responses[&7].clone().expect("answered");
        assert!(
            !state.settled(answered, false),
            "the response's baseline waits"
        );
        feed(
            &mut state,
            r#"{"event":"server.status","params":{"analysis":{"isAnalyzing":true}}}"#,
        );
        assert!(!state.settled(answered, true), "busy never settles");
        feed(
            &mut state,
            r#"{"event":"server.status","params":{"analysis":{"isAnalyzing":false}}}"#,
        );
        assert!(
            state.settled(answered, false),
            "the change's own cycle ended"
        );
        // A response inside a running cycle: the change joins it, and
        // that cycle's idle ends both; quiet time alone never does.
        feed(
            &mut state,
            r#"{"event":"server.status","params":{"analysis":{"isAnalyzing":true}}}"#,
        );
        feed(&mut state, r#"{"id":"8","result":{}}"#);
        let joined = state.responses[&8].clone().expect("answered");
        assert!(!state.settled(joined, true));
        feed(
            &mut state,
            r#"{"event":"server.status","params":{"analysis":{"isAnalyzing":false}}}"#,
        );
        assert!(state.settled(joined, false));
        // No cycle at all: the no-work grace.
        feed(&mut state, r#"{"id":"9","result":{}}"#);
        let quiet = state.responses[&9].clone().expect("answered");
        assert!(!state.settled(quiet, false));
        assert!(state.settled(quiet, true));
    }

    /// A roots change keeps only the overlays under a root both sets
    /// cover: an evicted root's overlays are removed, and a returning
    /// root's are removed too (its files are read again), so no overlay
    /// pushed before a root left serves it when it returns.
    #[test]
    fn a_roots_change_keeps_only_the_overlays_under_a_shared_root() {
        let file = |path: &str| PathBuf::from(path);
        let overlaid: FxHashSet<PathBuf> =
            ["/w/a/lib/a.dart", "/w/b/lib/a.dart", "/w/c/lib/a.dart"]
                .into_iter()
                .map(file)
                .collect();
        let (kept, dropped) = split_overlays(
            overlaid,
            &[file("/w/a"), file("/w/c")],
            &[file("/w/a"), file("/w/b")],
        );
        assert_eq!(kept, [file("/w/a/lib/a.dart")].into_iter().collect());
        assert_eq!(
            dropped,
            [file("/w/b/lib/a.dart"), file("/w/c/lib/a.dart")],
            "the evicted root's overlay and the returning root's stale one"
        );
    }

    #[test]
    fn a_change_is_taken_in_place_only_without_plugins_and_under_an_overlay_or_off_the_watch() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("pkg");
        let outside = dir.path().join("other/lib/o.dart");
        let lib = root.join("lib");
        std::fs::create_dir_all(&lib).expect("lib");
        std::fs::write(lib.join("kept.dart"), "var kept;\n").expect("kept");
        let included = vec![root.clone()];
        let overlaid: FxHashSet<PathBuf> = [lib.join("a.dart")].into_iter().collect();
        let take = |overlays: &[(PathBuf, Option<String>)]| {
            absorbable(overlays, true, &overlaid, &included)
        };
        assert!(
            take(&[(lib.join("a.dart"), None)]),
            "an overlaid vanished file"
        );
        assert!(
            !take(&[(lib.join("a.dart"), None), (lib.join("b.dart"), None)]),
            "a vanished file under the watch that holds no overlay"
        );
        assert!(take(&[(outside, None)]), "a vanished file off the watch");
        assert!(
            take(&[(lib.join("new.dart"), Some("var n;".into()))]),
            "an addition"
        );
        assert!(
            take(&[(lib.join("kept.dart"), None)]),
            "an unreadable file that still exists"
        );
        // A server that runs analyzer plugins itself takes no change in
        // place, not even an edit; nothing to take is always taken.
        let edit = [(lib.join("kept.dart"), Some("var k;".into()))];
        assert!(!absorbable(&edit, false, &overlaid, &included));
        assert!(absorbable(&[], false, &overlaid, &included));
    }

    #[test]
    fn start_overlays_are_checked_once_against_the_baseline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical");
        let lib = root.join("pkg/lib");
        std::fs::create_dir_all(&lib).expect("lib");
        let (same, moved, untracked) = (
            lib.join("same.dart"),
            lib.join("moved.dart"),
            root.join("pkg/.hidden/u.dart"),
        );
        std::fs::create_dir_all(untracked.parent().expect("parent")).expect("hidden");
        for file in [&same, &moved, &untracked] {
            std::fs::write(file, "var v;\n").expect("write");
        }
        let unverified: Vec<(PathBuf, Stat)> = [&same, &moved, &untracked]
            .into_iter()
            .map(|file| (file.clone(), crate::snapshot::stat(file).expect("stat")))
            .collect();
        std::fs::write(&moved, "var moved = 1;\n").expect("rewrite");
        let baseline =
            crate::snapshot::Snapshot::take(&[root.join("pkg")], None, &root.join("sdk"));
        let stale = stale_overlays(&unverified, &baseline);
        assert_eq!(
            stale,
            vec![(moved, Some("var moved = 1;\n".into())), (untracked, None),],
            "the moved file reads again, the untracked one leaves the overlays"
        );
        // A check whose replacements never reached the server (the ask's
        // job slot was refused) names them again at the next ask: the
        // overlays stay to check until `Server::overlays_verified`.
        assert_eq!(stale_overlays(&unverified, &baseline), stale);
    }

    /// The overlay read keeps a file only as the walk saw it: an
    /// unreadable, non-UTF-8 or rewritten file stays on disk.
    #[test]
    fn overlays_read_only_files_whose_stat_held() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (kept, latin, gone, moved) = (
            dir.path().join("kept.dart"),
            dir.path().join("latin.dart"),
            dir.path().join("gone.dart"),
            dir.path().join("moved.dart"),
        );
        std::fs::write(&kept, "var kept;\n").expect("kept");
        std::fs::write(&latin, b"var caf\xe9;\n").expect("latin");
        std::fs::write(&gone, "var gone;\n").expect("gone");
        std::fs::write(&moved, "var v;\n").expect("moved");
        let files: Vec<(PathBuf, Stat)> = [&kept, &latin, &gone, &moved]
            .into_iter()
            .map(|file| (file.clone(), crate::snapshot::stat(file).expect("stat")))
            .collect();
        std::fs::remove_file(&gone).expect("remove");
        std::fs::write(&moved, "var moved = 1;\n").expect("rewrite");
        let read = read_stable(files);
        assert_eq!(read.len(), 1, "{read:?}");
        assert_eq!((&read[0].0, read[0].2.as_str()), (&kept, "var kept;\n"));
    }

    #[test]
    fn the_watcher_grace_dates_a_deletion_by_its_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("sub/gone.dart");
        std::fs::create_dir_all(file.parent().expect("parent")).expect("sub");
        std::fs::write(&file, "var g;\n").expect("write");
        std::fs::remove_file(&file).expect("remove");
        let left = watcher_pending(&file).expect("a fresh deletion waits");
        assert!(left <= WATCHER_GRACE);
        // A deletion past the window: the directory's mtime is old.
        let old = std::time::SystemTime::now() - Duration::from_secs(5);
        std::fs::File::open(file.parent().expect("parent"))
            .and_then(|handle| handle.set_modified(old))
            .expect("age the directory");
        assert_eq!(
            watcher_pending(&file),
            None,
            "an old deletion waits for nothing"
        );
        // A removed directory dates by its surviving parent.
        std::fs::remove_dir(dir.path().join("sub")).expect("rmdir");
        assert!(
            watcher_pending(&file).is_some(),
            "the parent's fresh mtime counts"
        );
    }

    #[test]
    fn roots_are_spelled_without_trailing_separators() {
        assert_eq!(root_spelling(Path::new("/p/app/")), "/p/app");
        assert_eq!(root_spelling(Path::new("/")), "/");
    }

    /// The canonical `included` set: a descendant root drops when a kept
    /// ancestor's walk reaches it — the nested-workspace duplicate pass
    /// this eliminates. Every guard keeps the descendant when dropping
    /// it would change what the server analyzes.
    #[test]
    fn analysis_included_drops_reachable_descendants_and_keeps_guarded_ones() {
        let base = PathBuf::from("/w");
        let outer = base.join("outer");
        let nested = outer.join("nested");
        let member = nested.join("member");
        let deep = member.join("deep");

        // The nested-workspace shape: outer + nested + member — both
        // descendants drop. The ancestor's walk auto-creates a context
        // at `nested` (its own package_config differs from the outer's)
        // covering the whole nested subtree, so the explicit roots
        // would only double-specify what the server already builds.
        let roots = vec![outer.clone(), nested.clone(), member.clone()];
        let canonical = analysis_included(&roots);
        assert_eq!(
            canonical,
            vec![outer.clone()],
            "only the outermost root stays — the server's own walk \
             builds the nested contexts"
        );

        // A deeper descendant of a dropped root is still judged
        // against the kept ancestors: `deep` under `member` drops too
        // (outer's walk reaches it through nested/member).
        let roots = vec![outer.clone(), member.clone(), deep.clone()];
        let canonical = analysis_included(&roots);
        assert_eq!(canonical, vec![outer.clone()]);

        // A dot-prefixed component keeps the descendant: `.dart_tool`
        // and `.idea` subtrees are skipped by the ancestor's walk.
        let hidden = outer.join(".hidden");
        let roots = vec![outer.clone(), hidden.clone()];
        assert_eq!(analysis_included(&roots), vec![outer.clone(), hidden]);

        // A non-descendant keeps its root: siblings never drop each
        // other.
        let sibling = base.join("sibling");
        let roots = vec![outer.clone(), sibling.clone()];
        assert_eq!(analysis_included(&roots), vec![outer.clone(), sibling]);

        // Identical roots dedup to one.
        let roots = vec![outer.clone(), outer.clone()];
        assert_eq!(analysis_included(&roots), vec![outer]);
    }

    /// `analysis_included`'s output is deterministic regardless of
    /// input order: the shallow-first sort decides drops, and the kept
    /// set comes out in that same order.
    #[test]
    fn analysis_included_is_input_order_independent() {
        let base = PathBuf::from("/w");
        let outer = base.join("outer");
        let member = outer.join("nested/member");
        let sibling = base.join("sibling");
        let forward = analysis_included(&[outer.clone(), member.clone(), sibling.clone()]);
        let reversed = analysis_included(&[sibling.clone(), member, outer.clone()]);
        assert_eq!(forward, reversed, "same set, same canonical order");
        assert_eq!(forward.len(), 2, "outer + sibling survive");
    }

    /// The `exclude:` guard: an `analysis_options.yaml` under the
    /// ancestor whose `analyzer.exclude:` names the descendant (or a
    /// directory above it) keeps the descendant root — the ancestor's
    /// walk would skip it.
    #[test]
    fn analysis_included_keeps_descendants_the_options_exclude() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().canonicalize().expect("canonical");
        let outer = base.join("outer");
        let excluded = outer.join("gen");
        let kept = outer.join("lib");
        std::fs::create_dir_all(&excluded).expect("mkdir");
        std::fs::create_dir_all(&kept).expect("mkdir");
        std::fs::write(
            outer.join("analysis_options.yaml"),
            "analyzer:\n  exclude:\n    - gen\n",
        )
        .expect("options");

        // `gen` is excluded by the outer's options — its root stays.
        let roots = vec![outer.clone(), excluded.clone()];
        let canonical = analysis_included(&roots);
        assert!(canonical.contains(&outer));
        assert!(
            canonical.contains(&excluded),
            "an excluded descendant keeps its root"
        );

        // `lib` is not excluded — its root drops.
        let roots = vec![outer.clone(), kept.clone()];
        let canonical = analysis_included(&roots);
        assert!(canonical.contains(&outer));
        assert!(!canonical.contains(&kept));

        // A glob pattern (`gen/**`) also keeps the descendant.
        std::fs::write(
            outer.join("analysis_options.yaml"),
            "analyzer:\n  exclude:\n    - 'gen/**'\n",
        )
        .expect("options");
        let roots = vec![outer.clone(), excluded.clone()];
        assert!(analysis_included(&roots).contains(&excluded));

        // An `include:` chain keeps the descendant — the included
        // file's excludes are beyond the scan.
        std::fs::write(
            outer.join("analysis_options.yaml"),
            "include: other.yaml\nanalyzer:\n  exclude:\n    - gen\n",
        )
        .expect("options");
        let roots = vec![outer.clone(), excluded.clone()];
        assert!(analysis_included(&roots).contains(&excluded));
    }

    /// The glob matcher: the server's `Glob` semantics over relative
    /// paths — `*` within a segment, `?` one character, `**` across
    /// segments, and the conservative `true` on constructs the
    /// evaluator does not implement.
    #[test]
    fn glob_match_follows_the_servers_glob_semantics() {
        // Literals and `*`/`?` within a segment.
        assert!(glob_match("foo", "foo"));
        assert!(!glob_match("foo", "bar"));
        assert!(glob_match("foo/*", "foo/bar"));
        assert!(!glob_match("foo/*", "foo/bar/baz"));
        assert!(glob_match("f?o", "foo"));
        assert!(!glob_match("f?o", "fo"));
        assert!(glob_match("*.dart", "a.dart"));
        assert!(glob_match("gen_*", "gen_tmp"));

        // `**` crosses segments.
        assert!(glob_match("**/gen", "a/b/gen"));
        assert!(glob_match("a/**/c", "a/b/c"));
        assert!(glob_match("a/**/c", "a/c"));
        assert!(glob_match("foo/**", "foo"));
        assert!(glob_match("foo/**", "foo/bar/baz"));
        assert!(!glob_match("foo/**", "bar/foo"));

        // Character classes and alternation are beyond the evaluator —
        // conservative `true`.
        assert!(glob_match("foo[0-9]", "anything"));
        assert!(glob_match("{a,b}", "anything"));
    }

    /// The scoped report: directory aims cover their files, `.dart` file
    /// aims cover themselves, non-Dart file aims cover nothing, and a
    /// file aim the analyzer never pushed (an excluded or out-of-roots
    /// file) answers `None` — the silent per-run fallback.
    #[test]
    fn the_scoped_report_filters_to_the_aims_coverage() {
        let mut files: FxHashMap<Arc<str>, FileErrors> = FxHashMap::default();
        let row = |file: &str| Row {
            severity: "INFO".into(),
            kind: "LINT".into(),
            location: crate::report::Location {
                file: file.into(),
                offset: 0,
                length: 1,
                start_line: Some(1),
                start_column: Some(1),
                end_line: Some(1),
                end_column: Some(2),
            },
            message: "m".into(),
            correction: None,
            code: "c".into(),
            url: None,
            context_messages: Vec::new(),
        };
        for file in ["/p/lib/a.dart", "/p/lib/deep/b.dart", "/p/test/t.dart"] {
            files.insert(
                file.into(),
                FileErrors {
                    rows: vec![row(file)],
                    server: 1,
                    served: true,
                    segs: None,
                },
            );
        }
        files.insert(
            "/p/lib/skip.dart".into(),
            FileErrors {
                rows: Vec::new(),
                server: 0,
                served: true,
                segs: None,
            },
        );

        let lib = crate::Aim::Dir(PathBuf::from("/p/lib"));
        let scoped = scoped_report(&files, &[lib]).expect("served");
        let mut names: Vec<&str> = scoped.rows.iter().map(|row| &*row.location.file).collect();
        names.sort_unstable();
        assert_eq!(names, ["/p/lib/a.dart", "/p/lib/deep/b.dart"]);

        let file_aim = crate::Aim::File(PathBuf::from("/p/test/t.dart"));
        assert_eq!(
            scoped_report(&files, &[file_aim])
                .expect("served")
                .rows
                .len(),
            1
        );

        let yaml_aim = crate::Aim::File(PathBuf::from("/p/pubspec.yaml"));
        assert!(
            scoped_report(&files, &[yaml_aim])
                .expect("served")
                .rows
                .is_empty()
        );

        let missing = crate::Aim::File(PathBuf::from("/p/lib/gone.dart"));
        assert!(
            scoped_report(&files, &[missing]).is_none(),
            "unanalyzed file aim falls back"
        );

        // An excluded file present in no error list is served — its dir
        // aim simply reports the covered files.
        let excluded = crate::Aim::File(PathBuf::from("/p/lib/skip.dart"));
        assert!(
            scoped_report(&files, &[excluded])
                .expect("served")
                .rows
                .is_empty()
        );
    }

    /// The rendered answer line is byte-identical to
    /// `serde_json::to_vec(&Answer::Report(report))` over the same error
    /// map — the splice is dartdev's report by construction, not by
    /// approximation. Feeds the map through the same protocol events the
    /// reader applies, then compares every aims shape it serves.
    #[cfg(unix)]
    mod render {
        use super::*;

        /// One protocol `analysis.errors` line for `file` with `rows`
        /// spelled as serde serializes them — the reader's own input.
        fn errors(file: &str, rows: &[Row]) -> String {
            format!(
                r#"{{"event":"analysis.errors","params":{{"file":"{file}","errors":{}}}}}"#,
                serde_json::to_string(rows).expect("rows serialize")
            )
        }

        fn row(severity: &str, kind: &str, file: &str, offset: u32, message: &str) -> Row {
            Row {
                severity: severity.into(),
                kind: kind.into(),
                location: crate::report::Location {
                    file: file.into(),
                    offset,
                    length: 1,
                    start_line: Some(1),
                    start_column: Some(offset + 1),
                    end_line: Some(1),
                    end_column: Some(offset + 2),
                },
                message: message.into(),
                correction: Some("fix it".into()),
                code: "c".into(),
                url: Some("https://dart.dev/x".into()),
                context_messages: vec![crate::report::ContextMessage {
                    message: "ctx".into(),
                    location: crate::report::Location {
                        file: file.into(),
                        offset: offset + 100,
                        length: 2,
                        start_line: Some(9),
                        start_column: Some(1),
                        end_line: Some(9),
                        end_column: Some(3),
                    },
                }],
            }
        }

        /// A map with every row shape the splice distinguishes: severities
        /// across the rank ladder, a dropped TODO-info, a priority file,
        /// non-ASCII file and message legs (UTF-16 order), and an empty
        /// error list.
        fn sample_map() -> State {
            let mut state = State::default();
            let files: Vec<(&str, Vec<Row>)> = vec![
                (
                    "/p/lib/a.dart",
                    vec![
                        row("ERROR", "COMPILE_TIME_ERROR", "/p/lib/a.dart", 30, "boom"),
                        row("WARNING", "STATIC_WARNING", "/p/lib/a.dart", 10, "careful"),
                        row("INFO", "TODO", "/p/lib/a.dart", 0, "todo dropped"),
                        row("INFO", "LINT", "/p/lib/a.dart", 40, "info"),
                        row("INFO", "LINT", "/p/lib/a.dart", 10, "á unicode message"),
                    ],
                ),
                (
                    "/p/lib/deep/b.dart",
                    vec![row(
                        "ERROR",
                        "COMPILE_TIME_ERROR",
                        "/p/lib/deep/b.dart",
                        5,
                        "bad",
                    )],
                ),
                (
                    "/p/lib/é.dart",
                    vec![row("WARNING", "LINT", "/p/lib/é.dart", 1, "nonascii file")],
                ),
                (
                    "/p/pubspec.yaml",
                    vec![
                        row(
                            "ERROR",
                            "COMPILE_TIME_ERROR",
                            "/p/pubspec.yaml",
                            0,
                            "priority",
                        ),
                        row("WARNING", "STATIC_WARNING", "/p/pubspec.yaml", 0, "kept"),
                    ],
                ),
                ("/p/lib/empty.dart", Vec::new()),
            ];
            for (file, rows) in files {
                let line = errors(file, &rows);
                apply(&mut state, serde_json::from_str(&line).expect("message"));
            }
            state
        }

        /// The from-scratch line over `state`'s map for `aims`.
        fn scratch(state: &State, aims: &[crate::Aim]) -> Option<Vec<u8>> {
            let report = if aims.is_empty() {
                Report::from_files(
                    state
                        .files
                        .iter()
                        .map(|(file, errors)| (&**file, errors.rows.as_slice())),
                )
            } else {
                scoped_report(&state.files, aims)?
            };
            let mut line = serde_json::to_vec(&crate::daemon::Answer::Report(report))
                .expect("an answer serializes");
            line.push(b'\n');
            Some(line)
        }

        fn rendered(state: &mut State, aims: &[crate::Aim]) -> Option<Vec<u8>> {
            state.render(aims).map(|wire| wire_vec(&wire))
        }

        /// The wire's contiguous bytes — the test-side spelling of the
        /// socket's two-run emit.
        fn wire_vec(wire: &Wire) -> Vec<u8> {
            let (head, body) = wire.pieces();
            let mut out = Vec::with_capacity(head.len() + body.len());
            out.extend_from_slice(head);
            out.extend_from_slice(body);
            out
        }

        #[test]
        fn the_rendered_line_is_byte_identical_to_the_report_serialization() {
            let mut state = sample_map();
            let aims_sets: Vec<Vec<crate::Aim>> = vec![
                Vec::new(),
                vec![crate::Aim::Dir(PathBuf::from("/p"))],
                vec![crate::Aim::Dir(PathBuf::from("/p/lib"))],
                vec![crate::Aim::File(PathBuf::from("/p/lib/a.dart"))],
                vec![
                    crate::Aim::File(PathBuf::from("/p/lib/a.dart")),
                    crate::Aim::Dir(PathBuf::from("/p/lib/deep")),
                ],
            ];
            for aims in &aims_sets {
                assert_eq!(
                    rendered(&mut state, aims).as_deref(),
                    scratch(&state, aims).as_deref(),
                    "aims {aims:?}",
                );
            }
            // The empty report still serializes in full.
            let mut empty = State::default();
            assert_eq!(
                rendered(&mut empty, &[]),
                Some(b"{\"Report\":{\"rows\":[],\"priority_errors\":0}}\n".to_vec())
            );
        }

        /// Every invalidation path: a pushed error list (even an identical
        /// one), a flush, and a restarted map drop the cached line.
        #[test]
        fn every_error_map_change_invalidates_the_answer_line() {
            let mut state = sample_map();
            let aims: Vec<crate::Aim> = Vec::new();
            let first = rendered(&mut state, &aims).expect("rendered");

            // An identical-content push still bumps the epoch: the line
            // is re-rendered (cache miss), and the bytes come out equal
            // — the epoch is a validator, not a staleness guess.
            let cached_entries = state.answers.entries.len();
            let same_rows = state.files["/p/lib/a.dart"].rows.clone();
            feed_lines(&mut state, &errors("/p/lib/a.dart", &same_rows));
            let second = rendered(&mut state, &aims).expect("rendered");
            assert_eq!(first, second, "identical map, identical line");
            assert_eq!(
                state.answers.entries.len(),
                cached_entries,
                "one aims shape, one entry (re-inserted)"
            );

            // A content change lands in the re-rendered line.
            feed_lines(
                &mut state,
                &errors(
                    "/p/lib/a.dart",
                    &[row(
                        "ERROR",
                        "COMPILE_TIME_ERROR",
                        "/p/lib/a.dart",
                        99,
                        "new",
                    )],
                ),
            );
            let third = rendered(&mut state, &aims).expect("rendered");
            assert_ne!(first, third, "changed map, changed line");
            assert_eq!(Some(third.as_slice()), scratch(&state, &aims).as_deref());

            // A flush drops the file from the line.
            apply(
                &mut state,
                serde_json::from_str(
                    r#"{"event":"analysis.flushResults","params":{"files":["/p/lib/deep/b.dart"]}}"#,
                )
                .expect("message"),
            );
            let fourth = rendered(&mut state, &aims).expect("rendered");
            assert_eq!(Some(fourth.as_slice()), scratch(&state, &aims).as_deref());
            assert!(
                !String::from_utf8(fourth).expect("utf8").contains("b.dart"),
                "the flushed file left the line"
            );
        }

        fn feed_lines(state: &mut State, line: &str) {
            apply(state, serde_json::from_str(line).expect("message"));
        }

        /// The aims cache: order-free canonicalization hits one entry,
        /// distinct shapes each get one, and the LRU cap holds at eight.
        #[test]
        fn the_answer_cache_keys_canonical_aims_shapes_under_an_lru_cap() {
            let mut state = sample_map();
            let dir = crate::Aim::Dir(PathBuf::from("/p/lib"));
            let file = crate::Aim::File(PathBuf::from("/p/lib/a.dart"));
            // Same coverage, different order and a duplicate → one entry.
            rendered(&mut state, &[dir.clone(), file.clone()]);
            rendered(&mut state, &[file.clone(), dir.clone(), file.clone()]);
            assert_eq!(state.answers.entries.len(), 1);
            // Distinct shapes accumulate to the cap, then evict LRU.
            for index in 0..10 {
                let aims = vec![crate::Aim::Dir(PathBuf::from(format!("/p/d{index}")))];
                rendered(&mut state, &aims);
            }
            assert_eq!(state.answers.entries.len(), AnswerCache::CAP);
            // The earliest shape was evicted (re-render recomputes, still
            // byte-identical).
            let first_aims = vec![dir];
            assert_eq!(
                rendered(&mut state, &first_aims).as_deref(),
                scratch(&state, &first_aims).as_deref()
            );
            assert_eq!(state.answers.entries.len(), AnswerCache::CAP);
        }

        /// The per-file splice: random subsets of files re-pushed, the
        /// rendered line always equals a from-scratch serialization — the
        /// whole point of caching fragments instead of the whole report.
        #[test]
        fn a_subset_edit_splices_byte_identically() {
            let mut state = sample_map();
            let aims: Vec<crate::Aim> = Vec::new();
            let names: Vec<Arc<str>> = state.files.keys().cloned().collect();
            // A deterministic xorshift walk over subset edits.
            let mut seed = 0x9E3779B97F4A7C15u64;
            let mut next = || {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed
            };
            for round in 0..64 {
                let pick = (next() as usize) % names.len();
                let file = names[pick].clone();
                let rows = vec![row(
                    ["ERROR", "WARNING", "INFO"][(next() as usize) % 3],
                    "LINT",
                    &file,
                    (next() as u32) % 100,
                    &format!("edit {round}"),
                )];
                feed_lines(&mut state, &errors(&file, &rows));
                assert_eq!(
                    rendered(&mut state, &aims).as_deref(),
                    scratch(&state, &aims).as_deref(),
                    "round {round} editing {file}",
                );
                // Scoped renders agree too.
                let scoped = vec![crate::Aim::Dir(PathBuf::from("/p/lib"))];
                assert_eq!(
                    rendered(&mut state, &scoped).as_deref(),
                    scratch(&state, &scoped).as_deref(),
                    "scoped round {round}",
                );
            }
        }

        /// A `.dart` file aim the map never heard of is `None` — the
        /// per-run fallback — while a file aim the map lists (even with
        /// an empty error list) renders normally.
        #[test]
        fn an_unanalyzed_dart_file_aim_is_not_served() {
            let mut state = sample_map();
            let missing = vec![crate::Aim::File(PathBuf::from("/p/lib/gone.dart"))];
            assert_eq!(rendered(&mut state, &missing), None);
            let listed = vec![crate::Aim::File(PathBuf::from("/p/lib/empty.dart"))];
            assert_eq!(
                rendered(&mut state, &listed).as_deref(),
                scratch(&state, &listed).as_deref()
            );
        }

        // ---------------------------------------------------------------
        // The face render: same rows, the same dartdev order, the
        // `Answer::Face` header-plus-payload wire — the byte pin is the
        // writer's own test on the dartq-commands side; these pin the
        // wire shape, the row set the writer sees, and the cache lanes.
        // ---------------------------------------------------------------

        /// A stub renderer that echoes the rows it was given, so the pin
        /// is on the daemon's row set/order and the wire frame — not on
        /// the writer's bytes.
        fn stub_render(rows: &[&Row], face: &crate::face::Face) -> crate::face::FaceRender {
            let mut bytes = Vec::new();
            for row in rows {
                bytes.extend_from_slice(row.location.file.as_bytes());
                bytes.push(b'|');
                bytes.extend_from_slice(row.message.as_bytes());
                bytes.push(b';');
            }
            bytes.extend_from_slice(format!("fmt:{:?}", face.format).as_bytes());
            crate::face::FaceRender {
                meta: crate::face::FaceMeta {
                    has_error: rows.iter().any(|row| row.severity == "ERROR"),
                    ..crate::face::FaceMeta::default()
                },
                bytes,
            }
        }

        /// Parses `Answer::Face`'s header + payload back out of the wire.
        fn face_parts(wire: &[u8]) -> (crate::daemon::Answer, Vec<u8>) {
            let newline = wire
                .iter()
                .position(|b| *b == b'\n')
                .expect("header newline");
            let header = std::str::from_utf8(&wire[..newline]).expect("header utf8");
            let answer: crate::daemon::Answer =
                serde_json::from_str(header).expect("header parses");
            (answer, wire[newline + 1..].to_vec())
        }

        /// The face wire carries the header's counts and the writer's
        /// bytes verbatim; the row set the writer saw is the report's
        /// kept rows in dartdev order.
        #[test]
        fn the_face_wire_is_header_then_payload_over_dartdev_order() {
            let mut state = sample_map();
            let aims: Vec<crate::Aim> = Vec::new();
            let face = crate::face::Face {
                format: crate::face::FaceFormat::Lon,
                root: Some(PathBuf::from("/p")),
            };
            let wire = state
                .render_face(&aims, &face, stub_render)
                .expect("rendered");
            let wire = wire_vec(&wire);
            let (answer, payload) = face_parts(&wire);
            let crate::daemon::Answer::Face { meta, bytes } = answer else {
                panic!("a face answer: {answer:?}");
            };
            assert_eq!(bytes as usize, payload.len(), "announced length");
            assert!(meta.has_error);
            // The split-off priority row still reaches the exit ladder.
            assert_eq!(meta.priority_errors, 1, "the priority ERROR is counted");
            // The kept rows in dartdev order: severity first, the file's
            // own kept order next — the priority-file ERROR row split off.
            let text = String::from_utf8(payload).expect("utf8");
            let errors = text.matches("boom").count() + text.matches("bad").count();
            assert_eq!(errors, 2, "the error rows reached the writer");
            assert!(!text.contains("priority"), "priority rows split off");
            assert!(!text.contains("todo dropped"), "todo rows dropped");
        }

        /// The face cache lanes: (aims, face) keying means one face's
        /// render is not another's hit, the epoch still invalidates, and
        /// the byte cap holds the total.
        #[test]
        fn the_face_cache_keys_faces_separately_and_stays_bounded() {
            let mut state = sample_map();
            let aims: Vec<crate::Aim> = Vec::new();
            let lon = crate::face::Face {
                format: crate::face::FaceFormat::Lon,
                root: None,
            };
            let json = crate::face::Face {
                format: crate::face::FaceFormat::Json,
                root: None,
            };
            let first = state
                .render_face(&aims, &lon, stub_render)
                .expect("rendered");
            let again = state
                .render_face(&aims, &lon, stub_render)
                .expect("rendered");
            assert_eq!(first, again, "same (aims, face) hits");
            let other = state
                .render_face(&aims, &json, stub_render)
                .expect("rendered");
            assert_ne!(first, other, "a different face misses");
            // The report line and the faces share the one cache.
            state.render(&aims).expect("rendered");
            assert_eq!(state.answers.entries.len(), 3, "lon + json + report");
            // An epoch bump misses every lane.
            let rows = state.files["/p/lib/a.dart"].rows.clone();
            feed_lines(&mut state, &errors("/p/lib/a.dart", &rows));
            let re = state
                .render_face(&aims, &lon, stub_render)
                .expect("rendered");
            assert_eq!(re, first, "identical map re-renders identical bytes");
        }
    }
}
