//! The serving side: one daemon per [`Spec`], one server per daemon.
//!
//! The daemon binds its socket before the server starts, so clients that
//! arrive during the first analysis connect and wait. An accept thread
//! hands connections to the one worker, which owns the server: requests
//! run one after another, and the server's stdin has a single writer.
//! Construction arms the freshness watcher and walks the first snapshot
//! on a background thread; the cold ask — no live server, baseline still
//! priming — skips the check entirely (its diff is dead weight beside
//! the fresh server's own full analysis) while every later request pays
//! one freshness check: the journaled watcher's
//! dirty merge when the stream is armed, else the stat walk; an
//! unchanged tree answers from the error
//! map with no server round trip, an edited Dart file is one incremental
//! analysis, and an added or deleted file or a configuration edit restarts
//! the server. A server that faults is restarted once
//! per request; a second fault answers the client with the fault, and the
//! client runs `dart analyze` itself. With no request for the idle timeout
//! the daemon shuts the server down — and, warm posture on, keeps a
//! standby server (spawned, connected, no roots) alive on a slotless
//! memory-only lease for a TTL window instead of exiting: the next
//! borrower of the same key adopts it (a fresh `analysis.setAnalysisRoots`
//! on a rootless server is fresh-spawn semantics), and only the TTL's
//! expiry, host memory pressure, or a stale SDK ends the daemon.
//!
//! Every worktree has its own daemon and server, so the machine holds one
//! server heap per recently used worktree. Two rules keep that inside the
//! machine's memory:
//!
//! * a server takes a job slot of the machine-wide gate
//!   (`memory.max_concurrent`) only while it computes — its first
//!   analysis, an incremental settle, a plugin host rebuild, a standby's
//!   adoption, a pooled root change — so its runs count against the same
//!   cap as per-run analyses, test runs and builds. It gives the slot up
//!   once the answer is sent and takes one back, waiting in line, before
//!   its next run; an answer that computes nothing (an unchanged tree, an
//!   answered-turn record) takes none. Idle servers of several worktrees
//!   live side by side under `max_concurrent: 1`;
//! * a server leases its expected peak (its last recorded peak, else the
//!   largest live peer's) from the machine-wide memory ledger
//!   (`dartq_toolchain::ledger`) every heavy dartq face shares, and holds
//!   it for the server's life. The ledger accounts it as the larger of
//!   the lease and the live tree RSS, and on a shortfall releases idle
//!   residents (a daemon whose busy lock is free), least recently used
//!   first; a released daemon restarts warm from its cache on its next
//!   request.
//!
//! The servers' caches share one disk budget (`crate::disk`): a request
//! pays one `statvfs`, a running analysis one every few seconds, and
//! passes over the caches run on a background thread.
//!
//! A served render also persists as an answered-turn record (#4278, the
//! "Answered-turn records" section below): the wire line beside the
//! read-time stamp set, byte-budget-capped under the cache dir. A
//! serverless daemon whose baseline is still priming — a re-run after
//! the last daemon's death — probes it before any server starts and
//! serves a stamp-set hit with no spawn at all.

#![allow(clippy::semicolon_if_nothing_returned)]
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::face::{Face, FaceRenderer};
use crate::pinned::Pinned;
use crate::report::Report;
use crate::server::{Fault, Launch, Server};
use crate::snapshot::Diff;
use crate::support::{Sdk, Support, Version, support};
use crate::watch::{Freshness, WalkReason};
use crate::{Files, Spec};

/// One client request line.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Ask {
    pub roots: Vec<PathBuf>,
    /// The files and directories this run reports on; empty asks for the
    /// whole-roots report (`dart analyze` with a root aim spells the same
    /// set, so a covering aim needs no special case).
    #[serde(default)]
    pub aims: Vec<crate::Aim>,
    /// The rendered-output face this run asks for. `None` is the compat
    /// arm — pre-face asks get the report line.
    #[serde(default)]
    pub face: Option<Face>,
    /// Ask for the per-leg timing breakdown — the `--metrics-json`
    /// surface. The daemon answers an [`Answer::Metrics`] line ahead of
    /// the terminal answer; the client folds it into the face's
    /// `meta.legs`. `false` sends no such line.
    #[serde(default)]
    pub metrics: bool,
    /// The run's `--no-queue`: the gates this ask needs (a server start,
    /// an idle server's slot) do not wait. Per ask — the next ask without
    /// it queues as usual. A client that predates the field sends none.
    #[serde(default)]
    pub no_queue: bool,
}

/// One daemon answer line. [`Answer::Note`] lines (gate waits, released
/// peers) precede the one final line. [`Answer::Face`] is a two-part
/// answer: the meta line ships the client's counts, then the raw payload
/// bytes follow (the face's stdout bytes are not JSON — they stream
/// through unchanged).
#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Answer {
    Report(Report),
    /// The rendered face: `meta` is the header line's counts beside the
    /// payload, `bytes` the payload's length (the client reads exactly
    /// that many bytes after the header's newline).
    Face {
        meta: Box<crate::face::FaceMeta>,
        bytes: u32,
    },
    Fault(String),
    Budget(String),
    Note(String),
    /// The aims cannot be served by this daemon's one context (a `.dart`
    /// file aim the options exclude or the roots do not reach): the
    /// caller falls back to a per-run `dart analyze` without a reason
    /// line — the run is correct, just not resident-served.
    NotServed,
    /// The per-leg timing breakdown of a metrics ask, sent as its own
    /// line immediately before the terminal answer (the timings are only
    /// final once the render and persist legs have run, so they cannot
    /// ride inside the answer's own header). The client merges it into
    /// the face's `meta.legs`; asks without the `metrics` flag never see
    /// it, and the answer-record family never stores it (the record is
    /// the face wire alone).
    Metrics(crate::face::Legs),
    /// The growth brake fired mid-request: the daemon killed its server
    /// and freed its lease (the observed peak is already recorded). The
    /// client re-queues behind the job gate — FIFO, never a per-run
    /// fallback, which would need the same memory — and retries the ask
    /// once admitted.
    Yield,
}

/// What `analyze`/`join` hand back: a rendered answer's wire bytes (the
/// face's header line and payload kept apart, or one contiguous report
/// line), or a small answer that serializes at send.
enum Reply {
    /// The answer's wire bytes, ready for the socket or the answered-turn
    /// record.
    Wire(crate::server::Wire),
    /// A non-report answer (faults, budgets, notes, the
    /// cannot-serve signal).
    Answer(Answer),
}

/// Why the server stops — its event line's reason, and whether the
/// plugin host outlives it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    IdleEvict,
    Successor,
    Budget,
    Yield,
    /// The server faulted and restarts.
    Fault,
    /// The contexts must be rebuilt: the server restarts over them.
    Rebuild,
    /// No server served the ask: one starts.
    Start,
    /// The plugin host failed: the server restarts with its plugins.
    SidecarFault,
    /// The plugin host a start found unbuilt is up: the server that ran
    /// the plugins meanwhile restarts under the sidecar's overlay.
    Switch,
}

impl Stop {
    fn as_str(self) -> &'static str {
        match self {
            Self::IdleEvict => "idle-evict",
            Self::Successor => "successor",
            Self::Budget => "budget",
            Self::Yield => "yield",
            Self::Fault => "fault",
            Self::Rebuild => "rebuild",
            Self::Start => "start",
            Self::SidecarFault => "sidecar-fault",
            Self::Switch => "sidecar-ready",
        }
    }

    /// Whether the server comes straight back over the same roots, so
    /// the plugin host lives on and absorbs the change itself.
    fn keeps_host(self) -> bool {
        matches!(
            self,
            Self::Rebuild | Self::Fault | Self::Start | Self::Switch
        )
    }
}

/// The answered-turn record a served render leaves for the deferred
/// persist: the ask's key legs and the wire it rendered, written right
/// after the reply (see [`Host::flush_record`]).
struct PendingRecord {
    aims: Vec<crate::Aim>,
    face: Option<Face>,
    wire: crate::server::Wire,
}

/// The `Answer::Face` header line: the meta member beside the announced
/// payload length, serialized plus its newline — the prefix of the face
/// wire bytes [`crate::server::Server::render_face`] caches. `None` when
/// the payload cannot ride the wire — over the client's
/// [`crate::client::MAX_FACE_BYTES`] cap, whose reader would refuse it —
/// or the u32 length field's range; the caller answers `NotServed` and
/// the client falls back to a per-run `dart analyze`, which prints the
/// face unbounded.
pub(crate) fn face_header(meta: &crate::face::FaceMeta, bytes: usize) -> Option<Vec<u8>> {
    if u64::try_from(bytes).unwrap_or(u64::MAX) > crate::client::MAX_FACE_BYTES {
        return None;
    }
    let mut line = serde_json::to_vec(&Answer::Face {
        meta: Box::new(meta.clone()),
        bytes: u32::try_from(bytes).ok()?,
    })
    .expect("an answer serializes");
    line.push(b'\n');
    Some(line)
}

/// How long a server start waits for host memory before the request fails
/// (with the holders named, and no per-run retry: a per-run analysis
/// would wait for the same memory).
const MEMORY_WAIT: Duration = Duration::from_mins(30);

/// How long the worker waits for one request line: the ask arrives with
/// the connection, so anything past a few seconds is a peer that will
/// never send — the read gives up instead of parking the daemon's only
/// worker (and holding its busy lock against the ledger's releaser).
const REQUEST_READ: Duration = Duration::from_secs(10);

/// How often an idle daemon checks that its socket path still names the
/// socket it bound.
const OWNERSHIP_CHECK: Duration = Duration::from_secs(5);

/// A file's identity: a path that is removed and recreated names a new
/// inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Inode {
    dev: u64,
    ino: u64,
}

impl Inode {
    fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::symlink_metadata(path).ok()?;
        Some(Self {
            dev: meta.dev(),
            ino: meta.ino(),
        })
    }
}

/// How long an idle daemon stays once the IDE answered a run over its
/// roots ([`crate::ide`]): its server holds a second copy of the
/// analysis the IDE has, and the runs go to the IDE while it answers. Not
/// at once: a run the IDE refuses (an unsaved edit, a settle) still finds
/// the daemon warm for a while, and one it answered — a later IDE
/// answer — keeps the window from growing back.
const IDE_IDLE: Duration = Duration::from_mins(5);

/// The idle window: `window`, cut to [`IDE_IDLE`] when the IDE answered
/// (`ide_answered`, the marker's mtime) after the daemon's last answer.
fn ide_window(window: Duration, ide_answered: Option<SystemTime>, last: SystemTime) -> Duration {
    if ide_answered.is_some_and(|at| at > last) {
        window.min(IDE_IDLE)
    } else {
        window
    }
}

/// [`ide_window`] off the IDE marker the clients touch in `files`.
fn marked_window(files: &Files, window: Duration, last: SystemTime) -> Duration {
    let answered = std::fs::metadata(&files.ide_answered)
        .and_then(|meta| meta.modified())
        .ok();
    ide_window(window, answered, last)
}

/// Runs the daemon over the spec in `dir` until it idles out, rendering
/// face answers through `renderer` (the CLI's one writer). The return
/// value is the process exit code.
#[must_use]
pub fn serve(dir: &Path, renderer: FaceRenderer) -> u8 {
    let files = Files::of(dir);
    let Some(spec) = std::fs::read(&files.spec)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Spec>(&bytes).ok())
    else {
        return 2;
    };
    // The daemon leads its own process group (the client spawns it so); a
    // termination signal takes the group, server included, down with it,
    // so a killed daemon never leaves an orphaned server behind.
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: installs an async-signal-safe handler (one kill(2) call).
        unsafe {
            libc::signal(
                signal,
                kill_group as extern "C" fn(libc::c_int) as libc::sighandler_t,
            )
        };
    }
    let _ = std::fs::remove_file(&files.socket);
    let Ok(listener) = UnixListener::bind(&files.socket) else {
        return 2;
    };
    let Some(socket) = Inode::of(&files.socket) else {
        return 2;
    };
    let _ = std::fs::write(&files.state, std::process::id().to_string());
    // A SIGKILL skips the group kill above: the guard takes the group (the
    // server, the plugin host, the standby) down instead.
    dartq_toolchain::guard::lead(
        "analyze-daemon",
        &spec
            .roots
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(","),
    );
    // The dead-roots sweep runs in the disk budget's first pass, on its
    // own thread once the daemon is first idle ([`crate::disk::Disk`]): a
    // daemon start never waits on a walk, nor shares the disk with one.
    crate::claim_cache(&spec.cache_dir(), &spec.roots);
    // The answered-turn records' budget pass (#4278): dead and torn
    // records reclaim, the survivors LRU-cap at the family's byte cap.
    // Prefix peeks over a handful of files — paid inline, once per daemon
    // start, never inside an ask.
    sweep_records(&spec.cache_dir());
    // A SIGKILL'd predecessor could not take its server down (the group
    // kill only runs on catchable signals): the orphaned analysis_server
    // would keep this daemon's `--cache` dir — two servers on one cache
    // is the cross-worktree contamination class. Reap it before this
    // daemon serves. The cmdline match guards pid reuse: a stale
    // `server.pid` naming a recycled, unrelated process is never
    // signaled.
    if let Some(pid) = std::fs::read_to_string(&files.server_pid)
        .ok()
        .and_then(|pid| pid.trim().parse().ok())
        && dartq_toolchain::proc::alive_and_cmdline(
            pid,
            &["analysis_server", &format!("{}", spec.sdk_root.display())],
        )
    {
        dartq_toolchain::proc::kill_tree(pid);
    }
    let _ = std::fs::remove_file(&files.server_pid);
    let _ = std::fs::remove_file(&files.served);
    // A predecessor killed mid-wait left its gate-wait mark behind.
    let _ = std::fs::remove_file(&files.gate_wait);

    let (tx, rx) = mpsc::channel::<UnixStream>();
    // The connections accepted and not yet taken: work after a reply
    // that waits on nothing but itself gives way to them.
    let waiting = Arc::new(AtomicUsize::new(0));
    let queued = Arc::clone(&waiting);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            queued.fetch_add(1, Ordering::SeqCst);
            if tx.send(stream).is_err() {
                break;
            }
        }
    });

    let mut host = Host::new(&spec, dir, socket, renderer);
    host.waiting = Arc::clone(&waiting);
    let idle = Duration::from_secs(spec.idle_secs.max(1));
    // The standby spawns before the first ask is read: its spawn overlaps
    // the client's connect and the ask's freshness walk, and the asking
    // client is the standby's first borrower (a PerRun SDK never primes).
    host.prime();
    let mut last = Instant::now();
    let mut last_wall = SystemTime::now();
    // The shared pressure monitor: while this daemon is idle it samples
    // host memory once per tick through the ledger's one policy — a
    // sustained shortfall or critical pressure releases every idle
    // resident on the machine (peer analyzers, session daemons, this one
    // last); warn sheds the standby and shortens the idle window.
    let mut pressure = dartq_toolchain::ledger::Pressure::default();
    loop {
        // The idle window is the standby TTL while one lives (Tier 2),
        // the serving idle timeout otherwise — shortened while host memory
        // is tight.
        let window = if host.standby.is_some() {
            host.warm_ttl
        } else {
            marked_window(&files, pressure.idle_window(idle), last_wall)
        };
        match rx.recv_timeout(
            OWNERSHIP_CHECK
                .min(window)
                .min(dartq_toolchain::ledger::PRESSURE_TICK),
        ) {
            Ok(stream) => {
                waiting.fetch_sub(1, Ordering::SeqCst);
                host.answer(stream);
                last = Instant::now();
                last_wall = SystemTime::now();
                pressure.reset();
            }
            Err(RecvTimeoutError::Timeout) => {
                // An idle moment takes back a finished cold persist: its
                // facts table and the tree's mark are saved off the next
                // ask's path.
                host.join_cold(false);
                host.disk.idle();
                if waiting.load(Ordering::SeqCst) == 0 {
                    host.switch_sidecar();
                }
                for victim in pressure.tick(std::process::id(), spec.max_percent, true) {
                    // The daemon's stderr is `/dev/null` (the client spawns
                    // it detached): the events file is the only surface that
                    // survives the eviction for the next forensic pass.
                    files.event(&format!(
                        "dartq analyze: released the idle {victim} under memory pressure"
                    ));
                }
                // The standby sheds on the same sample, at warn already: a
                // spare server no request uses is the first memory to give
                // back (Tier 3 by pressure).
                if host.standby.is_some() && pressure.sheds_standby() {
                    host.stop_standby("warm-pressure");
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // The socket path is the daemon's only address. Once it names
        // another file (the directory was wiped and a client started a
        // successor) or nothing, no client can reach this daemon: its
        // server is dead weight, and the files at its paths are not its
        // own to remove.
        if Inode::of(&files.socket) != Some(socket) {
            host.sidecar.join_build();
            host.stop(Stop::Successor);
            host.stop_standby("successor");
            crate::sidecar::host::join_retired();
            return 0;
        }
        if last.elapsed() >= window {
            // Idle expiry: Tier 2 keeps a warm standby alive for the TTL
            // window instead of exiting (the next borrower of this SDK
            // adopts it); Tier 3 — no standby could be stood up, or the
            // TTL ran out — exits as the idle daemon always did.
            if host.enter_tier2() {
                last = Instant::now();
                continue;
            }
            break;
        }
    }
    // Idle: stop accepting before the server goes, so a racing client
    // sees a dead socket and starts a fresh daemon. The start lock orders
    // the removal against a client starting a successor (it holds the lock
    // until its daemon listens), so only this daemon's own files go.
    if let Ok(lock) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&files.elect)
        .and_then(dartq_toolchain::flock::Flock::lock)
    {
        if Inode::of(&files.socket) == Some(socket) {
            let _ = std::fs::remove_file(&files.socket);
            let _ = std::fs::remove_file(&files.state);
        }
        drop(lock);
    }
    // The exit takes down whichever resident lives: the serving server
    // (`idle-evict`) or the standby whose TTL ran out (`warm-evict`).
    host.retire();
    host.sidecar.join_build();
    host.stop(Stop::IdleEvict);
    host.stop_standby("warm-evict");
    // A plugin host stopped this life lands its pending result entries
    // before the daemon goes (the guard would take it down with it).
    crate::sidecar::host::join_retired();
    0
}

extern "C" fn kill_group(_: libc::c_int) {
    // SAFETY: kill(2) is async-signal-safe; pid 0 is this process group.
    unsafe { libc::kill(0, libc::SIGKILL) };
}

/// What lies below `roots` per a restored tree taken over them
/// ([`crate::sidecar::admit::nested_in`]); `None` for a tree of other
/// roots, or one that does not cover them.
fn restored_nested(
    tree: &crate::archive::Restored,
    roots: &[PathBuf],
) -> Option<crate::sidecar::admit::Nested> {
    if tree.plan.roots() != roots {
        return None;
    }
    crate::sidecar::admit::nested_in(&tree.snapshot, roots, &tree.plan.links)
}

struct Host {
    launch: Option<Launch>,
    /// The face writer the CLI injected — the daemon renders stdout
    /// bytes through the same function the cold path uses.
    renderer: FaceRenderer,
    /// The spec's founding roots — the only set a non-pooled daemon ever
    /// serves; for a pooled daemon the initial [`Host::active`].
    roots: Vec<PathBuf>,
    /// The pooled daemon's served roots in join order, each with its
    /// last-answer instant. `active[0]` is the founding root — the
    /// primary, never evicted. Empty for a one-worktree daemon (the
    /// `roots` field answers instead).
    active: Vec<(PathBuf, Instant)>,
    /// The pool capacity the spec declared (`0` unpooled).
    max_roots: usize,
    /// Whether this daemon takes pooled joins (`spec.pool`).
    pooled: bool,
    budget: Option<u64>,
    server: Option<Server>,
    /// The warm standby: a spawned, connected server with no borrower yet,
    /// owned in-process (Tier 2's whole posture). Adopted by the next
    /// borrower of this daemon's key; while it lives the daemon's idle
    /// window is the warm TTL.
    standby: Option<Server>,
    /// The standby's lease: memory-only (no job slot — it never blocks a
    /// per-run analysis under `memory.max_concurrent`), booked at a small
    /// fixed figure, releasable while this daemon is idle — the ledger's
    /// cheapest victim on the machine.
    standby_lease: Option<dartq_toolchain::ledger::Lease>,
    /// Whether this daemon runs the warm posture (resolved daemon-side at
    /// [`Host::new`]: `DARTQ_WARM_SERVERS` over the spec's `warm` over
    /// the default — off since 0.1.23).
    warm: bool,
    /// How long an idle daemon keeps its standby before exiting (Tier 3).
    warm_ttl: Duration,
    /// The freshness oracle: the maintained snapshot plus its journaled
    /// watcher (or walk mode when the stream cannot arm).
    freshness: Freshness,
    /// Consecutive freshness checks that answered with a degradation-
    /// shaped walk — the note's debounce (see [`degradation_note`]): one
    /// transient walk under cold-start load (a saturated stream missing
    /// one cookie bound) never fires it, a persistent shape hits two.
    degrade_streak: u8,
    /// Whether the watcher-degradation note already fired — it names the
    /// reason once per daemon life, and recovery speaks through the
    /// watch substrate's own cool-off re-arm line.
    degrade_noted: bool,
    files: Files,
    /// The socket this daemon bound.
    socket: Inode,
    /// The server's job slot and memory lease, held while the server
    /// lives.
    lease: Option<dartq_toolchain::ledger::Lease>,
    max_percent: u8,
    max_concurrent: u32,
    /// The ledger's peak key of this server: the repo identity when the
    /// roots share a git common dir, else the cache directory — one per
    /// worktree.
    peak_key: String,
    /// The analyzed Dart source size the server covers, fed to
    /// [`ledger::sizing_with_source`] for ratio-based estimates and
    /// recorded beside the measured peak.
    source_bytes: Option<u64>,
    /// The (peak, source) figure this daemon last persisted to the
    /// ledger's peaks store — the bookkeeping elision's memory: a quiet
    /// answer would re-record the identical figure, so the write is
    /// skipped until it moves. `None` until the first record and after
    /// any arm that changed the store by another path (the growth
    /// brake's floor record), so the next completion always lands.
    persisted_peak: Option<(u64, Option<u64>)>,
    /// The growth-brake's running state (the ledger's shared policy):
    /// consecutive samples under the critical floor arm the yield.
    brake: dartq_toolchain::ledger::GrowthBrake,
    /// The server's `--cache`, whose last use each answer marks.
    cache: PathBuf,
    /// The caches' disk budget: the request-time check, the in-analysis
    /// tick, the server-start pass and the background passes.
    disk: crate::disk::Disk,
    /// The spec this daemon serves, read once at start — the answered-
    /// turn record family's key legs and the probe walk's inputs (#4278).
    spec: Spec,
    /// Whether the answered-turn record family is on (#4278): the env
    /// kill switch over the dartq.yaml opt-out, resolved once at start.
    records: bool,
    /// This ask's read-time stamp capture: the walk the cold-arm probe
    /// paid, stashed for the persist that follows a served render — the
    /// record pins the tree as the rendering run read it, never a
    /// post-render state an edit during the settle could fool. `None` on
    /// every ask whose probe did not walk (server live, baseline primed,
    /// or the family off), and consumed by the one persist a served
    /// render writes.
    record_capture: Option<StampsDigest>,
    /// Whether the library cache is on ([`crate::libcache`]): the env
    /// switch over the dartq.yaml key, resolved once at start.
    libraries: bool,
    /// The cold arm's loaded tree after a library-cache miss: the keys
    /// the served render's entries are written under, once a second
    /// load proves the tree held still through the analysis.
    library_capture: Option<crate::libcache::workspace::Workspace>,
    /// That capture's load, when the probe's lookup could not hit
    /// ([`Probed::deferred`]); the facts table travels with it.
    library_loading: Option<std::thread::JoinHandle<Captured>>,
    /// Holds that load until the main server settled: dropped, it
    /// starts; `false` sent, it is called off.
    capture_gate: Option<std::sync::mpsc::Sender<bool>>,
    /// That load's persist, beside the asks that follow its reply
    /// ([`Host::persist_cold_beside`]); the facts table and the tree's
    /// next mark come back with it.
    cold_persisting: Option<std::thread::JoinHandle<ColdPersisted>>,
    /// What the library cache's loads keep between them
    /// ([`crate::libcache::workspace::Kept`]) and the base it is kept
    /// for, saved after each reply that changed it.
    facts: Option<(PathBuf, crate::libcache::workspace::Kept)>,
    /// The tree the cold arm's probe restored ([`crate::archive`]) and
    /// whether the archive holds it as it stands.
    tree: Option<crate::archive::Restored>,
    tree_saved: bool,
    /// A served render whose entries the live persist has not written.
    persist_due: bool,
    /// The (tree, mode) digest the live persist last wrote entries for.
    live_saved: Option<[u8; 32]>,
    /// The pinned inputs' identity digest ([`crate::pinned`]) taken right
    /// before the live server started: what it reads of the pub cache
    /// and the SDK, which no watcher reports to it. An ask that finds
    /// them moved restarts the server; a live capture under any other
    /// is not written.
    server_pinned: Option<crate::libcache::Hash>,
    /// A live capture found the pinned inputs moved since the server
    /// started: the next ask restarts it.
    pinned_moved: bool,
    /// The freshness serial ([`Freshness::serial`]) whose snapshot the
    /// live server holds every change of: set once an ask delivered its
    /// diff, cleared with the server. A check that diffs from any other
    /// serial restarts the server (a diff never reached it), and no
    /// capture under any other serial is written.
    absorbed: Option<u64>,
    /// The tree the server and the plugin host hold in place of the
    /// freshness baseline ([`Behind`]): the next ask delivers its diff.
    behind: Option<Behind>,
    /// The diff an ask checked but never handed the live server and the
    /// plugin host (its job slot was refused), with the serial the check
    /// left and the roots it was taken over: the next ask delivers it
    /// with its own.
    undelivered: Option<(Diff, u64, Vec<PathBuf>)>,
    /// The connections accepted and not yet answered: the barriers after
    /// a reply ([`crate::watch::Freshness::quiet`]) give way to them.
    waiting: Arc<AtomicUsize>,
    /// How the official server runs analyzer plugins over the roots
    /// ([`crate::sidecar::admit::plugins`]), with the roots it was read
    /// for and whether the freshness snapshot told (else a walk did):
    /// kept until an analyzer input moves.
    plugins: Option<(Vec<PathBuf>, bool, crate::sidecar::admit::Plugins)>,
    /// What the last ask's re-stat of the pinned inputs read of their
    /// directories: the next one reads only those that moved.
    pinned_listings: crate::pinned::Listings,
    /// The live server's capture, loading beside its analysis
    /// ([`Host::live_capture`]).
    capturing: Option<Capturing>,
    /// The last ask took no capture while the cold capture held the
    /// facts table: its reply takes one once that is done
    /// ([`Host::live_persist`]).
    uncaptured: bool,
    /// The live server's entries being written after a reply
    /// ([`Host::live_persist`]): the digest of the tree they were written
    /// for, when they were.
    persisting: Option<std::thread::JoinHandle<Option<[u8; 32]>>>,
    /// The in-flight ask's start, and whether it carried `metrics`.
    asked: (Instant, bool),
    /// What the capture thread already answered the in-flight ask with
    /// ([`Early`]): the ask sends nothing more.
    early: Option<Box<Answered>>,
    /// The mode of library cache entries an early answer contradicted the
    /// settle with: the capture's tree drops them ([`Host::live_persist`]).
    contradicted: Option<Vec<u8>>,
    /// How many early answers of this daemon's life the settle
    /// contradicted — each a library cache bug — for `--stats`.
    early_differed: u64,
    /// The [`crate::snapshot::tree_digest`] of the roots as the live
    /// server last read them, while that server runs analyzer plugins
    /// itself; `None` otherwise.
    plugin_tree: Option<u64>,
    /// The last record this daemon life persisted, `(key, stamps digest)`
    /// — the quiet-turn elision: an identical figure over an unchanged
    /// tree rewrites the bytes already on disk, so the write is skipped
    /// until it moves.
    record_saved: Option<([u8; 16], StampsDigest)>,
    /// The record a served render leaves for the deferred persist: set at
    /// render time, written right after the reply — a 200 MB+-class write
    /// on the reply's critical path costs the client the whole write
    /// (0.24-0.43 s calm, unbounded under an I/O stall).
    pending_record: Option<PendingRecord>,
    /// The deferred record write's own wall clock, carried to the next
    /// metrics ask's `record_persist_ms` leg: the persisting ask's metrics
    /// line went out before the write ran.
    deferred_persist_ms: Option<u64>,
    /// The plugin sidecar: the host that computes the workspace's plugin
    /// diagnostics while the main server runs under its options overlay.
    sidecar: crate::sidecar::Sidecar,
    /// The in-flight ask's leg timings, reset at each `analyze`/
    /// `analyze_scoped` entry and read once the terminal answer is built
    /// — sent as [`Answer::Metrics`] ahead of it when the ask carried
    /// the `metrics` flag. Timing is always collected (an `Instant` pair
    /// is free); only the send is gated.
    ask_legs: crate::face::Legs,
    /// Whether the in-flight ask carried `--no-queue`: set per ask in
    /// [`Host::answer`], read by [`Host::lease_slot`] and
    /// [`Host::run_slot`].
    ungated: bool,
}

impl Host {
    fn new(spec: &Spec, dir: &Path, socket: Inode, renderer: FaceRenderer) -> Self {
        let cache = spec.cache_dir();
        // The key carries the version the client read; the daemon checks
        // the SDK it actually finds against it before serving.
        let version = std::fs::read_to_string(spec.sdk_root.join("version")).unwrap_or_default();
        let launch = match (support(&version), Version::parse(&version)) {
            (Support::Resident { .. }, Some(parsed)) if version.trim() == spec.sdk_version => {
                Some(Launch {
                    sdk: Sdk {
                        root: spec.sdk_root.clone(),
                        version: parsed,
                    },
                    packages: spec.packages.clone(),
                })
            }
            _ => None,
        };
        let files = Files::of(dir);
        let (warm, warm_ttl) = warm_config(spec);
        Self {
            launch,
            renderer,
            roots: spec.roots.clone(),
            active: if spec.pool {
                spec.roots
                    .iter()
                    .map(|root| (root.clone(), Instant::now()))
                    .collect()
            } else {
                Vec::new()
            },
            // A pooled spec written before the cap existed (or by a client
            // that never sets it) carries `0`: the default cap, not the
            // clamp floor.
            max_roots: if spec.max_roots == 0 {
                3
            } else {
                usize::try_from(spec.max_roots).unwrap_or(3).clamp(1, 64)
            },
            pooled: spec.pool,
            budget: (spec.budget > 0).then_some(spec.budget),
            server: None,
            standby: None,
            standby_lease: None,
            warm,
            warm_ttl,
            // With the library cache on, the first ask's probe walks the
            // tree itself: the baseline's take waits for it instead of
            // contending with it.
            freshness: if crate::libcache::enabled(&spec.roots) {
                Freshness::deferred(&spec.roots, spec.packages.as_deref(), &spec.sdk_home())
            } else {
                Freshness::new(&spec.roots, spec.packages.as_deref(), &spec.sdk_home())
            },
            degrade_streak: 0,
            degrade_noted: false,
            files,
            socket,
            lease: None,
            max_percent: spec.max_percent,
            max_concurrent: spec.max_concurrent,
            peak_key: repo_key(&spec.roots).unwrap_or_else(|| cache.display().to_string()),
            // The Dart source size derives from the priming walk's
            // snapshot once it lands (`analyze_result` refreshes it) —
            // a daemon start never pays a discovery walk of its own.
            source_bytes: None,
            persisted_peak: None,
            brake: dartq_toolchain::ledger::GrowthBrake::default(),
            cache,
            disk: crate::disk::Disk::start(dir),
            spec: spec.clone(),
            records: records_enabled(&spec.roots),
            record_capture: None,
            libraries: crate::libcache::enabled(&spec.roots),
            library_capture: None,
            library_loading: None,
            capture_gate: None,
            cold_persisting: None,
            facts: None,
            tree: None,
            tree_saved: true,
            persist_due: false,
            live_saved: None,
            server_pinned: None,
            pinned_moved: false,
            absorbed: None,
            behind: None,
            undelivered: None,
            waiting: Arc::new(AtomicUsize::new(0)),
            plugins: None,
            pinned_listings: crate::pinned::Listings::default(),
            capturing: None,
            uncaptured: false,
            persisting: None,
            asked: (Instant::now(), false),
            early: None,
            contradicted: None,
            early_differed: 0,
            plugin_tree: None,
            record_saved: None,
            pending_record: None,
            deferred_persist_ms: None,
            sidecar: crate::sidecar::Sidecar::new(crate::sidecar::allowed(spec)),
            ask_legs: crate::face::Legs::default(),
            ungated: false,
        }
    }

    /// Shuts the server down for `why` (one event line before the tree
    /// dies) and returns its lease.
    fn stop(&mut self, why: Stop) {
        if let Some(server) = self.server.take() {
            self.files.event(&format!(
                "dartq analyze: analyzer pid {} stopped ({})",
                server.pid(),
                why.as_str()
            ));
            server.shutdown();
        }
        self.lease = None;
        self.absorbed = None;
        self.undelivered = None;
        let _ = std::fs::remove_file(&self.files.server_pid);
        let _ = std::fs::remove_file(&self.files.served);
        self.stop_sidecar(why);
    }

    /// Stops the plugin host with its server, except across a restart
    /// that brings the server straight back ([`Stop::keeps_host`]): the
    /// host absorbs the change itself.
    fn stop_sidecar(&mut self, why: Stop) {
        if why.keeps_host() {
            self.sidecar.release();
            return;
        }
        if let Some(pid) = self.sidecar.pid() {
            self.files.event(&format!(
                "dartq analyze: plugin host pid {pid} stopped ({})",
                why.as_str()
            ));
        }
        self.sidecar.stop();
    }

    /// Forgets a server that already died (the budget killed it, or it
    /// faulted) for `why` — the event line goes out before the tree's
    /// handle drops — and returns its lease.
    fn forget(&mut self, why: Stop) {
        if let Some(server) = self.server.take() {
            self.files.event(&format!(
                "dartq analyze: analyzer pid {} stopped ({})",
                server.pid(),
                why.as_str()
            ));
        }
        self.lease = None;
        self.absorbed = None;
        self.undelivered = None;
        let _ = std::fs::remove_file(&self.files.server_pid);
        let _ = std::fs::remove_file(&self.files.served);
        self.stop_sidecar(why);
    }

    /// Stops the standby for `why` (one event line, the lease freed) —
    /// Tier 3's TTL exit, the pressure shed, the stale-SDK kill, a
    /// successor's takeover.
    fn stop_standby(&mut self, why: &'static str) {
        if let Some(standby) = self.standby.take() {
            self.files.event(&format!(
                "dartq analyze: analyzer pid {} stopped ({why})",
                standby.pid()
            ));
            standby.shutdown();
        }
        self.standby_lease = None;
        let _ = std::fs::remove_file(&self.files.server_pid);
    }

    /// Primes the standby at daemon start: the spawn overlaps the asking
    /// client's connect and the first freshness walk, and that client is
    /// the standby's first borrower — the spawn is never wasted. A
    /// `PerRun` SDK never primes (there is nothing to serve); a failed
    /// prime costs one spawn and nothing more — the next ask spawns
    /// fresh (`warm-miss`).
    fn prime(&mut self) {
        if !self.warm || self.launch.is_none() {
            return;
        }
        self.standby = self.spawn_standby();
    }

    /// Spawns the next standby on its slotless lease — rootless (spawn +
    /// connected, no subscriptions, no roots): the design's W1.5 arming
    /// pass was measured on this host and lost on every axis (an armed
    /// adoption destroys the arming context before building the
    /// borrower's, paying more than the warm SDK store saves: borrows of
    /// 0.57 s rootless vs 0.72 s core-armed vs 0.85 s full-armed on a
    /// trivial package, 2.52 s vs 2.71 s vs 2.96 s on a mid-size one,
    /// with the same ~257 MB settled standby either way), so the standby
    /// stays rootless and the first borrower's roots pass is the same
    /// `setAnalysisRoots` a fresh spawn's would be. `None` when no
    /// standby could be stood up — no lease to book, a spawn fault:
    /// Tier 2 is an optimization, never a wait and never a failure.
    fn spawn_standby(&mut self) -> Option<Server> {
        let Some(launch) = self.launch.clone() else {
            return None;
        };
        let label = format!("warm standby {}", launch.sdk.version);
        let request = standby_request(label, self.files.busy.clone());
        let lease = dartq_toolchain::ledger::acquire(
            request,
            STANDBY_LEASE,
            self.max_percent,
            Instant::now() + STANDBY_LEASE_WAIT,
            |_| {},
        )
        .ok()?;
        let standby = Server::spawn_and_connect(&launch, self.budget).ok()?;
        self.files.event(&format!(
            "dartq analyze: analyzer pid {} started (prewarm)",
            standby.pid()
        ));
        // The successor daemon reaps this pid if a SIGKILL stops this
        // daemon before its group kill can run.
        let _ = std::fs::write(&self.files.server_pid, standby.pid().to_string());
        self.standby_lease = lease.map(|mut lease| {
            lease.track(standby.pid());
            lease
        });
        Some(standby)
    }

    /// Tier 2: the idle daemon keeps a warm standby instead of exiting —
    /// the serving server stops (`idle-evict`, its lease freed), a
    /// rootless standby stands up on a slotless lease, and the daemon
    /// lives on for the warm TTL (refreshed by every ask). `false` when
    /// Tier 2 cannot be entered — warm off, a standby already live
    /// (Tier 2's own TTL expiry is Tier 3), a `PerRun` SDK, or no lease
    /// and no spawn to be had — and the caller exits as the idle daemon
    /// always did.
    fn enter_tier2(&mut self) -> bool {
        if !enters_tier2(self.warm, self.standby.is_some(), self.launch.is_some()) {
            return false;
        }
        self.retire();
        self.stop(Stop::IdleEvict);
        self.standby = self.spawn_standby();
        self.standby.is_some()
    }

    /// Whether the SDK the standby was spawned under still sits at its
    /// root: the version file re-read matches the launch facts the
    /// standby carries. A same-path SDK swap between spawn and ask never
    /// serves through a stale standby — `warm-stale-sdk`, fresh spawn.
    fn sdk_facts_current(&self) -> bool {
        let Some(launch) = &self.launch else {
            return false;
        };
        std::fs::read_to_string(launch.sdk.root.join("version"))
            .is_ok_and(|text| Version::parse(&text) == Some(launch.sdk.version))
    }

    /// The pooled daemon's answer to a join: admit the roots — every
    /// asked root is already served, is added while the capacity lasts,
    /// or makes room by evicting the least-recently-used cold non-primary
    /// root — then answers scoped to the ask's own aims. A join the
    /// capacity cannot admit without evicting a hot root is
    /// [`Answer::NotServed`]: the caller runs its own daemon instead of
    /// silently spawning a second analyzer, and the served set stays.
    /// The published root set refreshes on every change.
    fn join(&mut self, client: &UnixStream, ask: Ask) -> Reply {
        let joining: Vec<PathBuf> = ask
            .roots
            .iter()
            .filter(|root| !self.active.iter().any(|(served, _)| served == *root))
            .cloned()
            .collect();
        // `.dart` file aims of the pool's one context share its server
        // whichever of them it holds ([`crate::sidecar::admit::file_context`]):
        // the files of one context are one context however many, so the
        // refusals below — which guard contexts and plugin isolates moving
        // with the roots — do not apply.
        let mut served = self.roots();
        served.sort();
        if let Some(root) = nested_root(&ask, &served) {
            note(
                client,
                format!(
                    "dartq analyze: the pooled analyzer holds {}, which may change what a folder target reports — running these roots' own analyzer",
                    root.display()
                ),
            );
            return Reply::Answer(Answer::NotServed);
        }
        let context = self.spec.context.is_some() && {
            // A pooled file deleted since is no included path the locator
            // reads.
            let mut union: Vec<PathBuf> = served
                .iter()
                .filter(|root| root.exists())
                .cloned()
                .collect();
            union.extend(ask.roots.iter().cloned());
            union.sort();
            union.dedup();
            crate::sidecar::admit::file_context(
                &union,
                crate::sidecar::build::rooted_collection(&self.spec.sdk_version),
            ) == self.spec.context
        };
        // A server under the plugin sidecar serves the roots its host was
        // started over; a joiner (another package, or another worktree with
        // its own options file and plugin paths) gets its own daemon, which
        // runs its own sidecar.
        if !joining.is_empty() && self.sidecar.serving() && !context {
            note(
                client,
                "dartq analyze: the pooled analyzer runs the plugin sidecar over other roots — running these roots' own analyzer".into(),
            );
            return Reply::Answer(Answer::NotServed);
        }
        // Which contexts run plugins, and which of their isolates
        // `dart analyze` waits for, move with the roots: a server over
        // other roots than the ask's — a joiner's, or a set this ask's
        // roots are only part of — answers for it only when no plugin
        // runs over either.
        if ask.roots != served && !context && !self.same_plugins(&ask.roots, &served) {
            note(
                client,
                "dartq analyze: the pooled analyzer's roots run other analyzer plugins — running these roots' own analyzer".into(),
            );
            return Reply::Answer(Answer::NotServed);
        }
        let Some(evicted) = admit(
            &mut self.active,
            &joining,
            self.max_roots,
            pool_hot(),
            Instant::now(),
        ) else {
            // The joiner sees why its own daemon is coming up — a refused
            // join is never silent, never a second pooled analyzer.
            note(
                client,
                format!(
                    "dartq analyze: the pool is at its {}-root capacity — running this worktree's own analyzer",
                    self.max_roots
                ),
            );
            return Reply::Answer(Answer::NotServed);
        };
        let changed = !joining.is_empty() || !evicted.is_empty();
        if changed {
            let roots: Vec<PathBuf> = self.roots();
            // A server that runs analyzer plugins over the new set
            // restarts over it instead: no status it reports marks a
            // re-analysis' plugin run complete (see `crate::server`).
            // A server under the plugin sidecar over one context's files
            // keeps running: its plugin host follows the new set.
            let follow = context
                && self
                    .server
                    .as_ref()
                    .is_some_and(|server| !server.runs_plugins())
                && self.sidecar.serving();
            let restart = !follow
                && self.server.as_ref().is_some_and(|server| {
                    server.runs_plugins()
                        || (!joining.is_empty() && !crate::sidecar::admit::plugin_free(&roots))
                });
            if restart {
                self.stop(Stop::Rebuild);
            }
            if self.server.is_some()
                && let Err(message) = self.run_slot(client)
            {
                // The pool admitted roots this server was never handed.
                self.stop(Stop::Rebuild);
                return Reply::Answer(Answer::Budget(message));
            }
            // The freshness oracle rebases on the new served set before
            // the server reads it, so whatever the server reads is at
            // least as new as the rebased snapshot. The rebase's own diff
            // is not the server's: a joined root's files are no change it
            // missed, and an edit under a root it keeps is one — the
            // `Behind` tree delivers exactly those with this ask's check
            // (to the plugin host too, should the server be down). The
            // cold arm's skip applies: with no server and no baseline yet
            // a fresh start reads the whole tree.
            if !cold_freshness_skip(self.server.is_some(), self.freshness.primed()) {
                if self.behind.is_none() && self.freshness.primed() {
                    self.behind = Some(Behind {
                        snapshot: self.freshness.snapshot().clone(),
                        roots: self.freshness.plan().roots().to_vec(),
                    });
                }
                // Delivered through `behind`, which the rebase leaves
                // standing: its diff runs from the tree the server holds.
                let _rebased = self.freshness.check(&roots);
                self.source_bytes = self.freshness.dart_bytes().or(self.source_bytes);
            }
            // The plugin host restarts over the new set and reads it after
            // the rebase, as the server does; a set that decides another
            // mode restarts the server, whose overlay is the old mode's.
            let launch = self.launch.clone();
            let rerooted = follow
                && launch
                    .as_ref()
                    .is_some_and(|launch| self.sidecar.reroot(&roots, &launch.sdk));
            if follow && !rerooted {
                self.stop(Stop::Rebuild);
            }
            // The served set changed: the server re-analyzes over it.
            let (brake, disk) = (&mut self.brake, &self.disk);
            let outcome = match self.server.as_mut() {
                Some(server) => server.set_roots(&roots, || sample(disk, brake)),
                None => Ok(()),
            };
            if outcome.is_ok() {
                self.publish_served();
            }
            if outcome.is_ok()
                && let Some(server) = self.server.as_ref()
            {
                let (_, roots_ms, first_pass_ms) = server.metrics_legs();
                self.ask_legs.roots_ms = roots_ms;
                self.ask_legs.first_pass_ms = first_pass_ms;
            }
            // The host's rows of the new set replace every plugin row
            // before this ask's check: the edits it finds then reach a live
            // host, never a fresh one that may have read the files before.
            let outcome = match (outcome, launch.as_ref()) {
                (Ok(()), Some(launch)) if rerooted && self.server.is_some() => {
                    self.settle_sidecar(launch, client, true)
                }
                (outcome, _) => outcome,
            };
            if let Err(fault) = outcome {
                return match fault {
                    Fault::Budget { budget, measured } => {
                        self.forget(Stop::Budget);
                        Reply::Answer(Answer::Budget(
                            Fault::Budget { budget, measured }.to_string(),
                        ))
                    }
                    Fault::Yield { peak } => {
                        self.forget(Stop::Yield);
                        self.yield_peak(peak);
                        Reply::Answer(Answer::Yield)
                    }
                    _ => {
                        self.forget(Stop::Fault);
                        Reply::Answer(
                            self.fail("the analysis server rejected the joined roots".into()),
                        )
                    }
                };
            }
        }
        for root in &ask.roots {
            if let Some((_, used)) = self.active.iter_mut().find(|(served, _)| served == root) {
                *used = Instant::now();
            }
        }
        self.analyze_scoped(client, &ask.aims, &ask.roots, ask.face.as_ref())
    }

    /// Whether no answer over `roots` is proven
    /// ([`crate::sidecar::admit::Plugins::Unproven`]): which plugin rows
    /// `dart analyze` reports there depends on timing, so the client runs
    /// it per run. Read off the freshness snapshot once it is primed (a
    /// walk before), and kept until an analyzer input moves; the reason
    /// goes to the client and the events file.
    fn unproven(&mut self, client: &UnixStream, roots: &[PathBuf]) -> bool {
        use crate::sidecar::admit;

        let primed = self.freshness.primed();
        let kept = self
            .plugins
            .as_ref()
            .is_some_and(|(at, told, _)| at == roots && (*told || !primed));
        if !kept {
            let nested = self.nested(roots);
            let told = primed && nested.is_some();
            let nested = nested.unwrap_or_else(|| admit::nested_options(roots));
            self.plugins = Some((roots.to_vec(), told, admit::plugins(roots, &nested)));
        }
        let Some((_, _, admit::Plugins::Unproven(why))) = &self.plugins else {
            return false;
        };
        let line = format!("dartq analyze: no resident answer: {why}");
        self.files.event(&line);
        note(client, line);
        true
    }

    /// What lies below `roots` per the tree this daemon holds — the
    /// freshness baseline once primed, else the tree the cold probe
    /// restored, a full take's snapshot — when it covers them
    /// ([`crate::sidecar::admit::nested_in`]); `None` where only a walk
    /// tells. A cold start's walk of a 1,800-file folder took 70–100 ms
    /// ahead of the server. The restored tree is the disk as the cold
    /// probe found it; until the baseline installs (the next ask's check)
    /// it decides only what the server started over it decided, and a
    /// pool that moved its roots since walks.
    fn nested(&self, roots: &[PathBuf]) -> Option<crate::sidecar::admit::Nested> {
        if self.freshness.primed() {
            return crate::sidecar::admit::nested_in(
                self.freshness.snapshot(),
                roots,
                &self.freshness.plan().links,
            );
        }
        restored_nested(self.tree.as_ref()?, roots)
    }

    /// The cache tag of the rows the current server serves
    /// ([`crate::sidecar::Sidecar::served_tag`]); `None` when no entry or
    /// record may hold them: the sidecar's host does not pin them, or the
    /// server runs the plugins itself (what they read is no file any stamp
    /// pins) — a start that found its plugin host unbuilt.
    fn served_mode(&self) -> Option<Vec<u8>> {
        if self.server.as_ref().is_some_and(Server::runs_plugins) {
            return None;
        }
        self.sidecar.served_tag()
    }

    /// [`crate::sidecar::admit::same_plugins`] of an ask's roots and the
    /// served ones, the served snapshot read for what lies below roots it
    /// covers (a walk for the others).
    fn same_plugins(&self, asked: &[PathBuf], served: &[PathBuf]) -> bool {
        use crate::sidecar::admit;

        let free = |roots: &[PathBuf]| {
            let covered = roots.iter().all(|root| served.contains(root));
            let nested = (covered && self.freshness.primed())
                .then(|| {
                    admit::nested_in(
                        self.freshness.snapshot(),
                        roots,
                        &self.freshness.plan().links,
                    )
                })
                .flatten();
            admit::plugin_free_with(roots, nested)
        };
        free(asked) && free(served)
    }

    /// Writes the roots the live server analyzes for the clients
    /// (`Files::served`): a run whose roots a warm server holds does not
    /// wait for the IDE ([`crate::client`]).
    fn publish_served(&self) {
        if self.server.is_some()
            && let Ok(roots) = serde_json::to_vec(&self.roots())
        {
            let _ = crate::write_replacing(&self.files.served, &roots);
        }
    }

    /// The roots the server currently analyzes — the pooled `active` set
    /// or the one-worktree `roots`.
    fn roots(&self) -> Vec<PathBuf> {
        if self.pooled {
            self.active.iter().map(|(root, _)| root.clone()).collect()
        } else {
            self.roots.clone()
        }
    }

    fn analyze_scoped(
        &mut self,
        client: &UnixStream,
        aims: &[crate::Aim],
        scope: &[PathBuf],
        face: Option<&Face>,
    ) -> Reply {
        // A pooled ask reports only its own roots' rows: aims scope the
        // report, and the aims-free whole report is the ask's roots as
        // directory aims — never a peer worktree's diagnostics.
        let owned: Vec<crate::Aim> = if aims.is_empty() {
            scope.iter().cloned().map(crate::Aim::Dir).collect()
        } else {
            aims.to_vec()
        };
        if let Some(wire) = self.record_probe(&owned, face) {
            return Reply::Wire(wire);
        }
        let ask = (!owned.is_empty()).then_some((owned.as_slice(), face));
        match self.analyze_result(client, ask) {
            Ok(()) => {
                let server = self.server.as_ref().expect("a live server");
                if let Some(face) = face {
                    // A degenerate ask naming no aims and no scope
                    // reports nothing — never the pooled superset:
                    // the clean face is the writer's render over no
                    // rows.
                    if owned.is_empty() {
                        let rendering = Instant::now();
                        let render = (self.renderer)(&[], face);
                        self.ask_legs.report_ms =
                            u64::try_from(rendering.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let Some(header) = face_header(&render.meta, render.bytes.len()) else {
                            return Reply::Answer(Answer::NotServed);
                        };
                        let wire = crate::server::Wire::Face {
                            head: header.into(),
                            body: render.bytes.into(),
                        };
                        self.ask_legs.max_rss_bytes = server.peak();
                        self.defer_record_persist(owned, Some(face.clone()), wire.clone());
                        return Reply::Wire(wire);
                    }
                    let rendering = Instant::now();
                    let rendered = server.render_face(&owned, face, self.renderer);
                    self.ask_legs.report_ms =
                        u64::try_from(rendering.elapsed().as_millis()).unwrap_or(u64::MAX);
                    match rendered {
                        Some(wire) => {
                            let (files, diagnostics) = server.face_counts();
                            self.ask_legs.files = files;
                            self.ask_legs.diagnostics = diagnostics;
                            self.ask_legs.max_rss_bytes = server.peak();
                            self.defer_record_persist(owned, Some(face.clone()), wire.clone());
                            Reply::Wire(wire)
                        }
                        None => Reply::Answer(Answer::NotServed),
                    }
                } else {
                    if owned.is_empty() {
                        return Reply::Answer(Answer::Report(Report::default()));
                    }
                    match server.render(&owned) {
                        Some(wire) => {
                            self.defer_record_persist(owned, None, wire.clone());
                            Reply::Wire(wire)
                        }
                        None => Reply::Answer(Answer::NotServed),
                    }
                }
            }
            Err(answer) => Reply::Answer(answer),
        }
    }

    fn answer(&mut self, stream: UnixStream) {
        // The ask line is tiny and arrives at connect time; a client that
        // sends nothing (or a partial line) must not park the one worker —
        // a bounded read returns early and frees the daemon for the next
        // request.
        let _ = stream.set_read_timeout(Some(REQUEST_READ));
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        if reader.read_line(&mut line).is_err() || line.is_empty() {
            return;
        }
        // Held while the request runs: a peer that finds it free knows this
        // daemon is idle and may release it.
        let busy = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.files.busy);
        let _busy = busy.and_then(dartq_toolchain::flock::Flock::lock);
        // One `statvfs`: a cache volume under the disk floor kicks an
        // urgent budget pass on the background thread.
        self.disk.check();
        let mut metrics = false;
        let reply = match serde_json::from_str::<Ask>(&line) {
            Ok(ask) => {
                metrics = ask.metrics;
                self.asked = (Instant::now(), metrics);
                self.ungated = ask.no_queue;
                self.ask_legs = crate::face::Legs::default();
                self.sidecar.reset();
                // The deferred record write's figure rides the next
                // metrics ask: the ask that paid it sent its metrics
                // line before the write ran. A metrics-less ask leaves
                // it parked for the next metrics one.
                if metrics {
                    self.ask_legs.record_persist_ms = self.deferred_persist_ms.take().unwrap_or(0);
                }
                let started = Instant::now();
                let reply = if self.pooled {
                    self.join(&stream, ask)
                } else if ask.roots == self.roots {
                    self.analyze(&stream, &ask.aims, ask.face.as_ref())
                } else {
                    Reply::Answer(Answer::Fault("the daemon serves other roots".into()))
                };
                self.ask_legs.total_ms =
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                self.ask_legs.sidecar = self.sidecar.status();
                self.ask_legs.early_differed = self.early_differed;
                reply
            }
            Err(error) => Reply::Answer(Answer::Fault(format!("unreadable request: {error}"))),
        };
        match self.early.take() {
            Some(early) => {
                let waiting = Arc::clone(&self.waiting);
                let settled = Settled::of(&early.wire, &reply, || {
                    self.freshness
                        .quiet(|| waiting.load(Ordering::SeqCst) > 0)
                        .err()
                });
                self.files.event(&format!(
                    "dartq analyze: answered from the library cache ahead of the settle ({} ms; {})",
                    early.ms,
                    settled.text()
                ));
                if let (Settled::Differed, Reply::Wire(wire)) = (settled, &reply) {
                    self.contradict(&early, wire);
                }
            }
            None => {
                if metrics {
                    send_reply(
                        &stream,
                        Reply::Answer(Answer::Metrics(self.ask_legs.clone())),
                    );
                }
                send_reply(&stream, reply);
            }
        }
        // The run is over: the idle server holds memory only, so another
        // worktree's job runs under the same cap without releasing it.
        if let Some(lease) = self.lease.as_mut() {
            lease.leave_slot();
        }
        // The served render's record write, parked at render time: it
        // runs now — after the reply, still on this worker, so the next
        // ask queues behind it exactly as it did before.
        self.flush_record();
        if let Some(lease) = &self.lease {
            lease.touch();
        }
        // A Tier-2 ask (adopted, or answered while the standby waits out
        // its TTL) refreshes the standby lease's last use with it.
        if let Some(lease) = &self.standby_lease {
            lease.touch();
        }
        // The cache's last use: the disk budget drops idle caches least
        // recently used first.
        crate::disk::used(&self.cache);
        // The lease's mtime is the last answer: the ledger releases the
        // least recently used resident first. A daemon whose socket path
        // now names a successor's socket leaves the successor's state be.
        if Inode::of(&self.files.socket) == Some(self.socket) {
            self.touch_state();
        }
    }

    /// Hands the plugins to the sidecar once the host a start found
    /// unbuilt is up ([`crate::sidecar::Sidecar::landed`]): the server
    /// that runs them itself meanwhile takes no change in place and
    /// stores no entry, so the next edit would restart it and the next
    /// daemon would analyze again. Called while the daemon is idle, so
    /// the one restart is no ask's: a fresh server under the overlay
    /// takes the host over with every change since it began, then an
    /// unchanged pass captures the tree it settled and its entries are
    /// written as an ask's are. Held to the gate a start is; an ask that
    /// arrives meanwhile waits behind it.
    fn switch_sidecar(&mut self) {
        if !self.server.as_ref().is_some_and(Server::runs_plugins) {
            return;
        }
        let Some(took) = self.sidecar.landed() else {
            return;
        };
        self.files.event(&format!(
            "dartq analyze: plugin host built and analyzed beside the server ({} ms)",
            took.as_millis()
        ));
        // No client reads the gate's notes: they go to a socket whose
        // peer is gone.
        let Ok((sink, _)) = UnixStream::pair() else {
            return;
        };
        let busy = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.files.busy);
        let _busy = busy.and_then(dartq_toolchain::flock::Flock::lock);
        self.ungated = false;
        self.ask_legs = crate::face::Legs::default();
        self.sidecar.reset();
        self.stop(Stop::Switch);
        let switched = self
            .analyze_result(&sink, None)
            .and_then(|()| self.analyze_result(&sink, None));
        if let Err(answer) = switched {
            self.files.event(&format!(
                "dartq analyze: the switch to the plugin sidecar did not settle ({answer:?})"
            ));
        }
        if let Some(lease) = self.lease.as_mut() {
            lease.leave_slot();
        }
        self.persist_due = true;
        self.flush_record();
        if let Some(lease) = &self.lease {
            lease.touch();
        }
    }

    /// Refreshes the state file's last-answer mtime. The content — the
    /// daemon's pid — never changes after the bind wrote it, so a quiet
    /// turn touches the mtime instead of rewriting identical bytes; a
    /// state file that vanished beneath the daemon (its directory wiped)
    /// is recreated with the pid rather than silently losing the
    /// heartbeat `daemon_pid` reads.
    fn touch_state(&self) {
        match std::fs::File::options().write(true).open(&self.files.state) {
            Ok(file) => {
                let _ = file.set_modified(std::time::SystemTime::now());
            }
            Err(_) => {
                let _ = std::fs::write(&self.files.state, std::process::id().to_string());
            }
        }
    }

    fn analyze(&mut self, client: &UnixStream, aims: &[crate::Aim], face: Option<&Face>) -> Reply {
        let roots = self.roots();
        if self.unproven(client, &roots) {
            return Reply::Answer(Answer::NotServed);
        }
        if let Some(wire) = self.record_probe(aims, face) {
            return Reply::Wire(wire);
        }
        match self.analyze_result(client, Some((aims, face))) {
            Ok(()) => {
                let server = self.server.as_ref().expect("a live server");
                match face {
                    Some(face) => {
                        let rendering = Instant::now();
                        let rendered = server.render_face(aims, face, self.renderer);
                        self.ask_legs.report_ms =
                            u64::try_from(rendering.elapsed().as_millis()).unwrap_or(u64::MAX);
                        match rendered {
                            Some(wire) => {
                                let (files, diagnostics) = server.face_counts();
                                self.ask_legs.files = files;
                                self.ask_legs.diagnostics = diagnostics;
                                self.ask_legs.max_rss_bytes = server.peak();
                                self.defer_record_persist(
                                    aims.to_vec(),
                                    Some(face.clone()),
                                    wire.clone(),
                                );
                                Reply::Wire(wire)
                            }
                            None => Reply::Answer(Answer::NotServed),
                        }
                    }
                    None => match server.render(aims) {
                        Some(wire) => {
                            self.defer_record_persist(aims.to_vec(), None, wire.clone());
                            Reply::Wire(wire)
                        }
                        None => Reply::Answer(Answer::NotServed),
                    },
                }
            }
            Err(answer) => Reply::Answer(answer),
        }
    }

    /// The answered-turn record probe (#4278): a serverless daemon whose
    /// baseline is still priming — the cold arm, exactly the state a
    /// re-run over a byte-identical tree after the last daemon's death
    /// sits in — may be an ask this key already answered. One full walk
    /// (the record's stamp set pins the tree as the rendering run read
    /// it; the probe re-derives the same set), compared for set
    /// equality: a hit serves the record's wire line with no server at
    /// all, a miss falls through to today's path unchanged — the walk
    /// stays as this ask's read-time capture for the persist a served
    /// render then writes. Every other ask (a live server, an installed
    /// baseline, the family off, an unservable SDK) skips the probe and
    /// clears any earlier capture, so a stale one never pins a later
    /// render.
    fn record_probe(
        &mut self,
        aims: &[crate::Aim],
        face: Option<&Face>,
    ) -> Option<crate::server::Wire> {
        let probed = self.cold_probe(aims, face);
        self.freshness.release_priming();
        probed
    }

    /// [`Host::record_probe`]'s body: the answered-turn record, then the
    /// library cache ([`Probe`]).
    fn cold_probe(
        &mut self,
        aims: &[crate::Aim],
        face: Option<&Face>,
    ) -> Option<crate::server::Wire> {
        self.record_capture = None;
        self.library_capture = None;
        if !(self.records || self.libraries)
            || self.launch.is_none()
            || self.server.is_some()
            || self.freshness.primed()
        {
            return None;
        }
        // A cold arm again (its server gone): the last cold capture's
        // load and persist hand the facts table back first.
        self.join_cold(true);
        let probing = Instant::now();
        let roots = self.roots();
        let sdk = self.launch.as_ref().expect("checked above").sdk.clone();
        // A start whose server would run the plugins itself has no
        // record: the stamps pin no file those plugins read; nor one
        // whose host reads inputs it cannot record.
        let mode = match self.sidecar.predicted_tag(&roots, &sdk) {
            Ok(mode) => mode,
            Err(why) => {
                if why == crate::sidecar::NoTag::Unpinned {
                    self.files.event(UNPINNED_PROBE);
                }
                self.ask_legs.probe_ms =
                    u64::try_from(probing.elapsed().as_millis()).unwrap_or(u64::MAX);
                return None;
            }
        };
        let (tree, pinned, walked) = restore(&self.spec, &roots, self.libraries);
        let probed = Probe {
            spec: &self.spec,
            files: &self.files,
            roots: &roots,
            mode: &mode,
            records: self.records,
            libraries: self.libraries,
            renderer: self.renderer,
            facts: &mut self.facts,
            capture: true,
            echo: true,
        }
        .run(tree, &pinned, walked, aims, face);
        self.record_capture = probed.record_capture;
        self.library_capture = probed.library_capture;
        if probed.deferred {
            let (spec, snapshot) = (self.spec.clone(), probed.tree.snapshot.clone());
            let mut facts = self.facts.take();
            let (release, gate) = std::sync::mpsc::channel::<bool>();
            self.capture_gate = Some(release);
            self.library_loading = std::thread::Builder::new()
                .name("dartq-analyzer-cold-capture".into())
                .spawn(move || {
                    // A pool of its own, half the cores: the daemon's
                    // walks and stats keep the global pool.
                    let threads = std::thread::available_parallelism().map_or(1, |n| n.get() / 2);
                    let pool = rayon::ThreadPoolBuilder::new()
                        .num_threads(threads.max(1))
                        .build();
                    let run = |job: &mut (dyn FnMut() + Send)| match &pool {
                        Ok(pool) => pool.install(job),
                        Err(_) => job(),
                    };
                    // The tree's own Dart files are read beside the
                    // analysis, while they still hold the bytes the server
                    // reads: past the reply, an edit made at once moved a
                    // file under the load's read, and the edit undone found
                    // no entry of the cold tree to answer it.
                    run(&mut || learn_workspace(&spec, &roots, &snapshot, &pinned, &mut facts));
                    // The rest once the main server settled
                    // ([`Host::settle_sidecar`] drops the gate's sender,
                    // else [`Host::persist_cold_beside`] at the reply):
                    // the load hashes every pinned file, and beside the
                    // analysis it slowed the server — a folder's first
                    // ask spent 8.8 s in the server where it spends 4.4 s
                    // alone.
                    if !gate.recv().unwrap_or(true) {
                        let off = crate::libcache::Uncacheable::new(
                            "the main server runs the plugins itself",
                        );
                        return (Err(off), facts);
                    }
                    let mut loaded = None;
                    run(&mut || {
                        loaded = Some(load_workspace(
                            &spec, &roots, &snapshot, &pinned, &mut facts,
                        ));
                    });
                    (loaded.expect("the load ran"), facts)
                })
                .ok();
        }
        self.tree = Some(probed.tree);
        self.tree_saved = false;
        if let Some((files, diagnostics)) = probed.counts {
            self.ask_legs.files = files;
            self.ask_legs.diagnostics = diagnostics;
        }
        self.ask_legs.report_ms = probed.report_ms;
        self.ask_legs.probe_ms = u64::try_from(probing.elapsed().as_millis()).unwrap_or(u64::MAX);
        probed.wire
    }

    /// Loads the tree `snapshot` holds under the spec's legs, beside the
    /// pinned inputs as they stand.
    fn load_workspace(
        &mut self,
        roots: &[PathBuf],
        snapshot: &crate::snapshot::Snapshot,
    ) -> Result<crate::libcache::workspace::Workspace, crate::libcache::Uncacheable> {
        let pinned = pinned_of(&self.spec, snapshot);
        load_workspace(&self.spec, roots, snapshot, &pinned, &mut self.facts)
    }

    /// Writes the library entries of the cold arm's capture from the
    /// settled server's error map ([`crate::libcache::persist`]) — only
    /// when the tree provably held still through the analysis, so the
    /// entries hold the rows of the bytes they are keyed by: the tree
    /// as it stands carries every stamp and every key the capture was
    /// taken under. The stamps come from the event history since the
    /// restore's mark ([`crate::archive::quiet_since`]), else a fresh
    /// walk; the keys from a second load, which also re-reads the
    /// environment the walk does not record. With no capture, the live
    /// server's entries ([`Host::live_persist`]). Runs after the reply.
    fn library_persist(&mut self) {
        if self.library_loading.is_some() {
            self.persist_cold_beside();
            return;
        }
        self.join_cold(false);
        let Some(captured) = self.library_capture.take() else {
            self.live_persist();
            return;
        };
        self.persist_due = false;
        let Some(server) = self.server.as_ref() else {
            return;
        };
        let files = server.error_files();
        let quiet = self.tree.as_mut().and_then(|tree| {
            let next = crate::archive::quiet_since(tree.mark.as_ref()?, &tree.plan, &tree.snapshot);
            tree.mark = next.clone();
            Some(next.is_some())
        });
        let held = match quiet {
            Some(true) => {
                let tree = self.tree.take().expect("a quiet tree");
                let held = self.reload(&tree.snapshot, &captured);
                self.tree = Some(tree);
                held
            }
            Some(false) => Err("the tree moved during the analysis".into()),
            None => self.rewalk(&captured),
        };
        match held {
            Ok(workspace) => {
                self.tree_saved = false;
                self.write_entries(&workspace, files);
            }
            Err(why) => self
                .files
                .event(&format!("dartq analyze: library cache not saved ({why})")),
        }
    }

    /// Hands the cold arm's capture, loading past the analysis
    /// ([`Probed::deferred`]), to a thread that waits for the load and
    /// writes its entries, so the asks after the reply never queue behind
    /// either. The server's error map is taken now — the settled render's
    /// — and the tree's event history proves it still standing once the
    /// load is done: a load that may follow the server's reads is proved
    /// by the history alone, never by a fresh walk.
    fn persist_cold_beside(&mut self) {
        let Some(loading) = self.library_loading.take() else {
            return;
        };
        self.capture_gate = None;
        self.persist_due = false;
        let roots = self.roots();
        // A pool that joined or evicted roots since the capture serves
        // another tree: its error map holds no settled render of this one.
        let moved = self
            .tree
            .as_ref()
            .is_some_and(|tree| tree.plan.roots() != roots.as_slice());
        let tree = self
            .tree
            .as_ref()
            .and_then(|tree| Some((tree.mark.clone()?, tree.plan.clone(), tree.snapshot.clone())));
        let rows = self.server.as_ref().map(crate::server::Server::error_files);
        let mode = self.served_mode();
        let (spec, files) = (self.spec.clone(), self.files.clone());
        let spawned = std::thread::Builder::new()
            .name("dartq-analyzer-cold-persist".into())
            .spawn(move || {
                let (loaded, mut facts) =
                    loading.join().expect("the capture thread does not panic");
                let event = |why: &str| files.event(&format!("dartq analyze: library cache {why}"));
                let mark = (|| {
                    let captured = match loaded {
                        Ok(captured) => captured,
                        Err(why) => {
                            event(&format!("off for this tree ({})", why.0));
                            return None;
                        }
                    };
                    if moved {
                        event("not saved (the served roots changed)");
                        return None;
                    }
                    let (Some((mark, plan, snapshot)), Some(rows)) = (tree, rows) else {
                        event("not saved (the tree lost its history)");
                        return None;
                    };
                    let Some(mark) = crate::archive::quiet_since(&mark, &plan, &snapshot) else {
                        event("not saved (the tree moved during the analysis)");
                        return None;
                    };
                    let Some(mode) = mode else {
                        files.event(UNPINNED);
                        return Some(mark);
                    };
                    let digest = live_digest(&snapshot, &mode);
                    Persist {
                        spec,
                        roots,
                        files: files.clone(),
                        plan,
                        snapshot,
                        captured,
                        digest,
                        mode,
                        rows,
                        mark: None,
                    }
                    .run();
                    Some(mark)
                })();
                if let Some((base, kept)) = facts.as_mut() {
                    kept.save(&crate::libcache::root(), base);
                }
                ColdPersisted { facts, mark }
            });
        match spawned {
            Ok(handle) => self.cold_persisting = Some(handle),
            Err(_) => self
                .files
                .event("dartq analyze: library cache not saved (no persist thread)"),
        }
    }

    /// Takes the cold capture's persist back once it is done — at once
    /// when `wait` — with the facts table it borrowed (saved by the
    /// thread) and the mark the tree held still to, saving the tree.
    fn join_cold(&mut self, wait: bool) {
        if wait && self.library_loading.is_some() {
            self.persist_cold_beside();
        }
        let Some(handle) = self
            .cold_persisting
            .take_if(|handle| wait || handle.is_finished())
        else {
            return;
        };
        let persisted = handle.join().expect("the persist thread does not panic");
        self.facts = persisted.facts;
        if let Some(tree) = self.tree.as_mut() {
            tree.mark = persisted.mark;
            self.tree_saved = false;
        }
        self.save_tree();
    }

    /// Whether the cold capture still holds the facts table.
    fn cold_pending(&self) -> bool {
        self.library_loading.is_some() || self.cold_persisting.is_some()
    }

    /// The capture's stamp proof without an event history: a fresh walk
    /// finds every identity `captured` was taken under.
    fn rewalk(
        &mut self,
        captured: &crate::libcache::workspace::Workspace,
    ) -> Result<crate::libcache::workspace::Workspace, String> {
        let roots = self.roots();
        let (snapshot, _plan) = crate::snapshot::Snapshot::take_with_plan(
            &roots,
            self.spec.packages.as_deref(),
            &self.spec.sdk_home(),
        );
        self.reload(&snapshot, captured)
    }

    /// A second load of `snapshot` (the tree as it stands) and of the
    /// pinned inputs, held to the identities (ctime included, so an edit
    /// undone during the analysis still counts) and the keys `captured`
    /// was taken under before the analysis.
    fn reload(
        &mut self,
        snapshot: &crate::snapshot::Snapshot,
        captured: &crate::libcache::workspace::Workspace,
    ) -> Result<crate::libcache::workspace::Workspace, String> {
        let roots = self.roots();
        let reloaded = self.load_workspace(&roots, snapshot).map_err(|why| why.0)?;
        if reloaded.proof != captured.proof {
            return Err("the tree moved during the analysis".into());
        }
        let same = reloaded.env() == captured.env()
            && reloaded.inputs_key() == captured.inputs_key()
            && reloaded
                .libraries()
                .iter()
                .map(|library| library.key)
                .eq(captured.libraries().iter().map(|library| library.key));
        if !same {
            return Err("the keys moved during the analysis".into());
        }
        Ok(reloaded)
    }

    /// Starts the live server's capture beside its analysis: the tree
    /// the freshness check just answered, loaded on its own thread (the
    /// facts table travels with it) — the keys the entries of this
    /// settle are written under if the tree still holds them after it.
    /// An unchanged (tree, mode) already written starts nothing.
    fn live_capture(&mut self, roots: &[PathBuf], pinned: Option<Pinned>) {
        self.capturing = None;
        self.join_cold(false);
        // The cold capture's persist still holds the facts table: this
        // settle loads no capture beside it, rather than load the table
        // again; its reply does, once the persist is done.
        self.uncaptured = self.cold_pending();
        if self.uncaptured {
            return;
        }
        let Some(server) = self.server.as_ref() else {
            return;
        };
        if !self.libraries || server.runs_plugins() || !self.freshness.primed() {
            return;
        }
        // A host whose rows its tag does not pin: no entry to write.
        let Some(mode) = self.served_mode() else {
            return;
        };
        let snapshot = self.freshness.snapshot().clone();
        let digest = live_digest(&snapshot, &mode);
        if self.live_saved == Some(digest) {
            return;
        }
        let (spec, roots) = (self.spec.clone(), roots.to_vec());
        let mut facts = self.facts.take();
        let early = std::sync::Arc::new(Early::default());
        let gate = std::sync::Arc::clone(&early);
        let spawned = std::thread::Builder::new()
            .name("dartq-analyzer-capture".into())
            .spawn(move || {
                // The pack is read once the ask opens the gate, beside
                // the load: the shape it is filed under is the load's.
                let filed = crate::libcache::base(&roots).map(|base| {
                    let shape =
                        crate::libcache::workspace::shape(&base, &roots, spec.packages.as_deref());
                    (base, shape)
                });
                let (loaded, pack) = std::thread::scope(|scope| {
                    let pack = scope.spawn(|| {
                        let (base, shape) = filed.as_ref()?;
                        gate.opened().then(|| {
                            crate::libcache::Pack::read_shape(&crate::libcache::root(), base, shape)
                        })?
                    });
                    let pinned = pinned.unwrap_or_else(|| pinned_of(&spec, &snapshot));
                    let loaded = load_workspace(&spec, &roots, &snapshot, &pinned, &mut facts);
                    (loaded, pack.join().ok().flatten())
                });
                gate.answer(
                    loaded.as_ref().map_err(|why| why.0.as_str()),
                    pack,
                    filed.as_ref(),
                );
                (loaded, facts)
            });
        if let Ok(handle) = spawned {
            self.capturing = Some(Capturing {
                digest,
                serial: self.freshness.serial(),
                early,
                handle: Some(handle),
            });
        }
    }

    /// Opens the capture's early answer ([`Early`]) for this ask's edit
    /// — `ask` the aims and face it renders — when the settle that
    /// follows is the server absorbing the edit in place: the library
    /// cache's rows under the keys and the mode of the tree the check
    /// answered are then the rows that settle leaves.
    fn open_early(&mut self, client: &UnixStream, ask: (&[crate::Aim], Option<&Face>)) {
        let Some(capturing) = &self.capturing else {
            return;
        };
        let Ok(client) = client.try_clone() else {
            return;
        };
        let Some(mode) = self.served_mode() else {
            return;
        };
        let (aims, face) = ask;
        let mut legs = self.ask_legs.clone();
        legs.sidecar = self.sidecar.status();
        legs.max_rss_bytes = self.server.as_ref().map_or(0, Server::peak);
        capturing.early.open(Ticket {
            client,
            aims: aims.to_vec(),
            face: face.cloned(),
            mode,
            renderer: self.renderer,
            legs: self.asked.1.then_some(legs),
            asked: self.asked.0,
        });
    }

    /// An early answer the settle contradicted: the library cache entries
    /// that answered it hold rows the server does not report, a bug. The
    /// events log names it with how the two answers differ; the entries
    /// are dropped once the capture is joined (and written afresh from
    /// the settle when the tree held still), the answered-turn record of
    /// the same key now, which a hit of those entries may have written.
    fn contradict(&mut self, early: &Answered, settled: &crate::server::Wire) {
        self.early_differed += 1;
        self.files.event(&format!(
            "dartq analyze: BUG: the early answer differed from the settled one ({}); \
             its library cache entries and answer record are dropped",
            answer_diff(early.wire.pieces(), settled.pieces())
        ));
        let key = record_key(
            &self.spec,
            &self.roots(),
            &early.aims,
            early.face.as_ref(),
            &early.mode,
        );
        let _ = std::fs::remove_file(record_path(&self.spec.cache_dir(), &key));
        self.record_saved = None;
        self.contradicted = Some(early.mode.clone());
    }

    /// Closes the capture's early answer once the settle is over: from
    /// here on only the ask writes to the client, unless the capture
    /// thread answered it already.
    fn close_early(&mut self) {
        let Some(capturing) = &self.capturing else {
            return;
        };
        match capturing.early.close() {
            Some(Ahead::Answered(answered)) => self.early = Some(answered),
            Some(Ahead::Missed(why)) => self.files.event(&format!(
                "dartq analyze: library cache miss ahead of the settle ({why})"
            )),
            Some(Ahead::Late) => self
                .files
                .event("dartq analyze: the settle returned before the library cache lookup"),
            None => {}
        }
    }

    /// The live server's entries after a served render: the error map
    /// as it stands, keyed by the capture its check started — only when
    /// a sync barrier proves no input moved since that check
    /// ([`crate::watch::Freshness::quiet`]) and a second load finds the
    /// capture's keys: every change up to the check reached the server
    /// before it settled, so its map holds the rows of the bytes the
    /// keys hash. The same barrier marks the snapshot for the freshness
    /// archive.
    ///
    /// The last reply's entries still being written skip this save: the
    /// next ask does not queue behind that write (the save and its
    /// barrier run on the ask's worker). A tree whose entries are to be
    /// dropped waits for it — the write must not put them back.
    fn live_persist(&mut self) {
        let writing = self
            .persisting
            .as_ref()
            .is_some_and(|handle| !handle.is_finished());
        if !writing || self.contradicted.is_some() {
            self.join_persisting();
        }
        // An ask the cold capture kept from loading its own: the load is
        // derived from the cold one's, and the tree the ask settled may
        // otherwise go unwritten — the first edit after a cold start,
        // which the next daemon's first ask over it then missed.
        if std::mem::take(&mut self.uncaptured) && self.capturing.is_none() {
            self.join_cold(false);
            if !self.cold_pending() {
                let roots = self.roots();
                self.live_capture(&roots, None);
            }
        }
        let due = std::mem::take(&mut self.persist_due);
        let captured = self.capturing.take().map(|capturing| {
            let (digest, serial, (loaded, facts)) = capturing.join();
            self.facts = facts;
            (digest, serial, loaded)
        });
        if let Some(mode) = self.contradicted.take()
            && let Some((_, _, Ok(workspace))) = &captured
        {
            let dropped = crate::libcache::forget(&crate::libcache::root(), workspace, &mode);
            self.live_saved = None;
            self.files.event(&match dropped {
                Ok(dropped) => format!(
                    "dartq analyze: library cache dropped {dropped} entries of the contradicted tree"
                ),
                Err(why) => format!(
                    "dartq analyze: library cache could not drop the contradicted tree ({})",
                    why.0
                ),
            });
        }
        // A cold arm's server (no baseline yet) wrote through its capture.
        if !self.libraries || !due || !self.freshness.primed() {
            return;
        }
        let roots = self.roots();
        let Some(server) = self.server.as_ref() else {
            return;
        };
        if server.runs_plugins() || self.freshness.plan().roots() != roots.as_slice() {
            return;
        }
        if self.persisting.is_some() {
            self.files.event(
                "dartq analyze: library cache not saved (the last reply's entries are still being written)",
            );
            return;
        }
        let files = server.error_files();
        let waiting = Arc::clone(&self.waiting);
        let (since, cookie) = match self.freshness.quiet(|| waiting.load(Ordering::SeqCst) > 0) {
            Ok(quiet) => quiet,
            Err(why) => {
                self.files
                    .event(&format!("dartq analyze: library cache not saved ({why})"));
                return;
            }
        };
        let snapshot = self.freshness.snapshot().clone();
        match captured {
            // The error map holds the captured tree's rows only if the
            // server absorbed every diff up to the capture's snapshot and
            // no check moved the snapshot since.
            Some((_, serial, Ok(_)))
                if self.absorbed != Some(serial) || self.freshness.serial() != serial =>
            {
                self.files.event(
                    "dartq analyze: library cache not saved (the analyzer does not hold the captured tree)",
                );
            }
            Some((_, _, Ok(captured))) if Some(captured.pinned) != self.server_pinned => {
                self.pinned_moved = true;
                self.files.event(
                    "dartq analyze: library cache not saved (a pinned input moved under the server)",
                );
            }
            Some((digest, _, Ok(captured))) => {
                let Some(mode) = self.served_mode() else {
                    self.files.event(UNPINNED);
                    return;
                };
                let mark = crate::archive::mark_of(self.freshness.plan(), since, cookie);
                self.persist_beside(Persist {
                    spec: self.spec.clone(),
                    roots,
                    files: self.files.clone(),
                    plan: self.freshness.plan().clone(),
                    snapshot,
                    captured,
                    digest,
                    mode,
                    rows: files,
                    mark,
                });
                return;
            }
            Some((_, _, Err(why))) => self.files.event(&format!(
                "dartq analyze: library cache not saved ({})",
                why.0
            )),
            None if !self.sidecar.replayable() => self.files.event(UNPINNED),
            None => {}
        }
        let plan = self.freshness.plan();
        if let Some(mark) = crate::archive::mark_of(plan, since, cookie) {
            crate::archive::save(
                &crate::archive::path(&roots, self.spec.packages.as_deref()),
                &snapshot,
                plan,
                &mark,
            );
        }
    }

    /// Writes the live server's entries ([`Persist`]) on a thread of
    /// their own, so the next ask does not queue behind the write: the
    /// pinned inputs re-stat'ed, a second load derived from the capture's
    /// and held to it, the entries and the freshness archive written.
    /// Every file is renamed into place whole, so a daemon that dies
    /// mid-write leaves the cache as it was.
    fn persist_beside(&mut self, persist: Persist) {
        let spawned = std::thread::Builder::new()
            .name("dartq-analyzer-persist".into())
            .spawn(move || persist.run());
        match spawned {
            Ok(handle) => self.persisting = Some(handle),
            Err(_) => self
                .files
                .event("dartq analyze: library cache not saved (no persist thread)"),
        }
    }

    /// Waits for the entries being written after the last reply, and
    /// keeps the digest of the tree they were written for.
    fn join_persisting(&mut self) {
        if let Some(handle) = self.persisting.take()
            && let Ok(Some(digest)) = handle.join()
        {
            self.live_saved = Some(digest);
        }
    }

    /// [`crate::libcache::persist`] under the mode the rows were served
    /// in, logged: a host built during this analysis is named by its
    /// resolved id, as the next probe names it. Whether it wrote.
    fn write_entries(
        &mut self,
        workspace: &crate::libcache::workspace::Workspace,
        files: Vec<crate::server::CachedFile>,
    ) -> bool {
        let Some(mode) = self.served_mode() else {
            self.files.event(UNPINNED);
            return false;
        };
        match crate::libcache::persist(&crate::libcache::root(), workspace, &mode, files) {
            Ok(written) => {
                self.files.event(&format!(
                    "dartq analyze: library cache saved ({written} new of {} entries)",
                    workspace.libraries().len() + 1
                ));
                true
            }
            Err(why) => {
                self.files.event(&format!(
                    "dartq analyze: library cache not saved ({})",
                    why.0
                ));
                false
            }
        }
    }

    /// Saves the cold arm's restored tree to the freshness archive once,
    /// under the mark it holds from and the roots it was restored for.
    /// A pool that joined or evicted roots since serves another tree:
    /// the restored one is saved by no one, its mark dropped.
    fn save_tree(&mut self) {
        if self.tree_saved {
            return;
        }
        let served = self.roots();
        let Some(tree) = self.tree.as_mut() else {
            return;
        };
        self.tree_saved = true;
        if tree.plan.roots() != served.as_slice() {
            tree.mark = None;
            return;
        }
        if let Some(mark) = &tree.mark {
            crate::archive::save(
                &crate::archive::path(tree.plan.roots(), tree.plan.packages()),
                &tree.snapshot,
                &tree.plan,
                mark,
            );
        }
    }

    /// The daemon's last word before it exits or idles its server out:
    /// the live server's pending entries and the freshness archive of
    /// the tree as it stands.
    fn retire(&mut self) {
        self.join_cold(true);
        self.persist_due |= self.server.is_some();
        // The last word is no ask's to wait for: the write in flight
        // first, so this one is not skipped.
        self.join_persisting();
        self.live_persist();
        self.join_persisting();
        if self.server.is_none()
            && let Some(tree) = self.tree.as_mut()
            && let Some(mark) = tree.mark.as_ref()
        {
            tree.mark = crate::archive::quiet_since(mark, &tree.plan, &tree.snapshot);
            self.tree_saved = false;
            self.save_tree();
        }
    }

    /// Parks the served render's record write until the reply is on the
    /// wire: the 200 MB+-class persist used to run inside the ask, ahead
    /// of `send_reply`, so the client paid the whole write before its
    /// first answer byte. The next ask still queues behind this worker —
    /// the write is inline, just ordered after the reply it belongs to.
    fn defer_record_persist(
        &mut self,
        aims: Vec<crate::Aim>,
        face: Option<Face>,
        wire: crate::server::Wire,
    ) {
        self.persist_due = true;
        self.pending_record = Some(PendingRecord { aims, face, wire });
    }

    /// Writes the parked record right after its reply went out, on the
    /// same worker — the simplest ordering that keeps the write off the
    /// client's critical path (the next ask queues behind it, the
    /// accepted tradeoff). The write's own wall clock lands in
    /// `deferred_persist_ms` for the next metrics ask's
    /// `record_persist_ms` leg: this ask's metrics line already left.
    fn flush_record(&mut self) {
        self.library_persist();
        self.save_tree();
        if let Some((base, kept)) = self.facts.as_mut() {
            kept.save(&crate::libcache::root(), base);
        }
        let Some(pending) = self.pending_record.take() else {
            return;
        };
        let persisting = Instant::now();
        self.record_persist(&pending.aims, pending.face.as_ref(), &pending.wire);
        self.deferred_persist_ms =
            Some(u64::try_from(persisting.elapsed().as_millis()).unwrap_or(u64::MAX));
    }

    /// Persists the answered-turn record for a served render (#4278):
    /// the wire bytes beside the read-time stamp capture this ask's probe
    /// walked — the only capture that is provably pre-render, so the
    /// record pins the tree as the rendering run read it, never a
    /// post-render state an edit during the settle could fool. Only the
    /// cold arm captures (a live-server ask's read-time facts live in
    /// the freshness oracle's own walk, paid at the check), so a tree
    /// that moves during a daemon's life leaves the record stale — and
    /// the next daemon's cold ask misses, settles once, and re-persists:
    /// the family self-heals on every cold start, and the byte-identical
    /// re-run — the death-of-daemon case this exists for — always hits.
    /// A served render with no capture skips the persist; the
    /// quiet-turn elision skips it again while `(key, stamps digest)`
    /// stands; a failed write is a silent no-op (the accelerator
    /// posture). Runs from [`Host::flush_record`] after the reply.
    fn record_persist(
        &mut self,
        aims: &[crate::Aim],
        face: Option<&Face>,
        wire: &crate::server::Wire,
    ) {
        if !self.records {
            return;
        }
        let Some(stamps) = self.record_capture.take() else {
            return;
        };
        let Some(mode) = self.served_mode() else {
            return;
        };
        let key = record_key(&self.spec, &self.roots(), aims, face, &mode);
        if self
            .record_saved
            .is_some_and(|(saved, stamps_were)| saved == key && stamps_were == stamps)
        {
            return;
        }
        let (head, body) = wire.pieces();
        if write_record(
            &record_path(&self.spec.cache_dir(), &key),
            &stamps,
            head,
            body,
        )
        .is_ok()
        {
            self.record_saved = Some((key, stamps));
            self.files.event(&format!(
                "dartq analyze: answer record saved ({} bytes)",
                wire.len()
            ));
        }
    }

    /// The shared run core: freshness walk, server ensure (one restart
    /// on fault), and the lease's peak record — `Ok` leaves a live
    /// server whose error map is current; `Err` is the answer to send.
    /// `ask` is what the answer renders (aims and face), when the library
    /// cache may answer it ahead of an edit's settle ([`Early`]).
    fn analyze_result(
        &mut self,
        client: &UnixStream,
        ask: Option<(&[crate::Aim], Option<&Face>)>,
    ) -> Result<(), Answer> {
        let Some(launch) = self.launch.clone() else {
            return Err(self.fail("the SDK changed under the daemon".into()));
        };
        let roots = self.roots();
        // A server that runs analyzer plugins itself serves only the tree
        // its plugins read: what they open is no file the freshness walk
        // records, so any file under the roots that moved since restarts
        // it — the fresh plugin isolate `dart analyze` runs every time.
        // Taken before the server reads anything, so an edit racing this
        // ask moves the next one's digest.
        let plugin_tree = (self.server.as_ref().is_none_or(Server::runs_plugins)
            && !crate::sidecar::admit::plugin_free_with(&roots, self.nested(&roots)))
        .then(|| crate::snapshot::tree_digest(&roots));
        // The cold arm: with no live server and no baseline installed
        // yet, no answer observes the check's diff — any diff starts a
        // server over the same roots the same way, and that server's
        // first analysis reads the tree from disk itself. The first ask
        // therefore never waits for the background priming walk; the
        // next ask settles it (and every later check pays the normal
        // freshness pass).
        let checking = Instant::now();
        // No watcher reports the pinned inputs: a live server's ask
        // re-stats them — beside the check, under the package configs
        // the baseline it starts from names (a config that moves
        // rebuilds anyway), else after the check installed the baseline
        // — and a server that read other ones restarts.
        let live = self.server.is_some() && self.server_pinned.is_some();
        let dirs = (live && self.freshness.primed()).then(|| {
            let snapshot = self.freshness.snapshot();
            let dirs = crate::pinned::dirs(
                snapshot,
                self.spec.packages.as_deref(),
                &self.spec.sdk_root,
                &self.spec.sdk_home(),
            );
            (dirs, crate::pubspec_paths::Reads::of(snapshot))
        });
        let skip = cold_freshness_skip(self.server.is_some(), self.freshness.primed());
        // The links the baseline's walk followed; before the priming walk
        // installs one there is no baseline to compare with.
        let links = self
            .freshness
            .primed()
            .then(|| self.freshness.plan().links.clone());
        let before = self.freshness.serial();
        let freshness = &mut self.freshness;
        let listings = &mut self.pinned_listings;
        let (diff, pinned) = rayon::join(
            || {
                if skip {
                    Diff::default()
                } else {
                    freshness.check_deferred(&roots)
                }
            },
            || dirs.map(|(dirs, reads)| Pinned::take_reusing(&dirs, listings).reading(&reads)),
        );
        // A server holding a tree other than the baseline takes that
        // tree's diff. Any other live server must hold the serial this
        // check diffed from: one that does not missed a diff, and only a
        // restart makes its answers the tree's again.
        let behind = self.behind.take().filter(|_| self.freshness.primed());
        let undelivered = self.undelivered.take();
        let missed = self.server.is_some()
            && behind.is_none()
            && held_serial(self.absorbed, undelivered.as_ref()) != Some(before);
        let mut diff = match behind {
            Some(behind) => behind.diff(self.freshness.snapshot(), &roots),
            None => diff,
        };
        if let Some((mut earlier, _, then)) = undelivered {
            // A path under a root the set gained or lost since is the
            // roots assignment's, as in `Behind::diff`.
            earlier.retain(|path| under(&then, path) == under(&roots, path));
            diff.absorb(earlier);
        }
        if missed {
            self.files
                .event("dartq analyze: BUG: the analyzer missed a freshness diff; it restarts");
        }
        // The contexts move only with an analyzer input.
        if diff.inputs {
            self.plugins = None;
        }
        if self.unproven(client, &roots) {
            // The diff reached no server: none is left to miss it.
            self.stop(Stop::Rebuild);
            return Err(Answer::NotServed);
        }
        let pinned = pinned.or_else(|| {
            (live && self.freshness.primed())
                .then(|| pinned_of(&self.spec, self.freshness.snapshot()))
        });
        if let Some(pinned) = &pinned
            && Some(crate::libcache::workspace::pinned_digest(pinned)) != self.server_pinned
        {
            self.pinned_moved = true;
        }
        self.live_capture(&roots, pinned.filter(|_| !diff.inputs));
        self.ask_legs.freshness_ms =
            u64::try_from(checking.elapsed().as_millis()).unwrap_or(u64::MAX);
        // The sizing figure rides the walk the oracle already paid.
        self.source_bytes = self.freshness.dart_bytes().or(self.source_bytes);
        self.note_degradation(client);
        // The live server's share of this ask: the edited files, the Dart
        // files that appeared or vanished, and any file the server read
        // at its roots assignment that the baseline does not vouch for —
        // one overlay push. An analyzer input, a file the server's walk
        // skips, or any Dart change to a server that runs analyzer
        // plugins itself ([`Server::absorbs`]) still restarts it.
        let mut moved = diff.moved.clone();
        moved.sort();
        moved.dedup();
        // A change reached through a followed directory link is no path
        // the server can be handed: it restarts.
        let plan = self.freshness.plan();
        let linked = crate::snapshot::reached_through_links(
            links.as_deref().unwrap_or(&plan.links),
            plan,
            &diff,
        );
        // The files the server read at its roots assignment are checked
        // against this ask's baseline; the check holds until the overlays
        // it names reach the server.
        let verified = self.freshness.primed();
        let (mut edits, moves) = match self.server.as_ref() {
            Some(server) if !diff.inputs && !linked => {
                let mut edits = crate::server::read_overlays(&diff.changed);
                if verified {
                    edits.extend(server.verify_overlays(self.freshness.snapshot()));
                }
                (edits, crate::server::read_overlays(&moved))
            }
            _ => (Vec::new(), Vec::new()),
        };
        let rebuild = diff.inputs
            || missed
            || (self.server.is_some() && linked)
            || (self.server.is_some() && std::mem::take(&mut self.pinned_moved))
            || (self.server.is_some() && plugin_tree != self.plugin_tree)
            || ((!edits.is_empty() || !moved.is_empty())
                && !self
                    .server
                    .as_ref()
                    .is_some_and(|server| server.absorbs(&edits) && server.absorbs(&moves)));
        let edit = !edits.is_empty() || !moves.is_empty();
        if rebuild {
            self.stop(Stop::Rebuild);
        } else if let Some(server) = self.server.as_ref() {
            let runs_plugins = server.runs_plugins();
            // A live server that will compute — edits to push, a plugin
            // host to rebuild — takes its job slot first; an unchanged
            // tree answers from the error map without one. A start takes
            // its slot with its lease.
            let stale = self.sidecar.stale();
            if (edit || stale)
                && let Err(message) = self.run_slot(client)
            {
                // Nothing reached the server: the next ask hands it this
                // diff beside its own, and checks the server's reads again.
                self.undelivered = Some((diff, self.freshness.serial(), roots));
                return Err(Answer::Budget(message));
            }
            if verified && let Some(server) = self.server.as_mut() {
                server.overlays_verified();
            }
            // The plugin host's own inputs — plugin sources the walk
            // above may not cover — re-stat'ed against its key.
            self.sidecar.refresh(&launch.sdk);
            // The early answer ([`Early`]) only where this server absorbs
            // an edit in place — no rebuild, so it keeps the pinned inputs
            // and the links it read — and settles to the tree the check's
            // capture keys: it runs no plugins itself (their inputs are no
            // key's), the plugin host rebuilds nothing (its rows would
            // change mode) and records every input its plugins read, and
            // no idle verification walk may still find a change the check
            // missed.
            if let Some(ask) = ask
                && edit
                && !runs_plugins
                && !stale
                && self.sidecar.replayable()
                && !self.freshness.verifying()
            {
                self.open_early(client, ask);
            }
        }
        // Whether a server lived through the freshness check (false after
        // a rebuild stop): the restart arm's start reason — a live server
        // faulting is a `fault`, an absent one a plain `start`.
        let served = self.server.is_some();
        let (brake, disk) = (&mut self.brake, &self.disk);
        let settling = Instant::now();
        let outcome = match self.server.as_mut() {
            Some(server) if !edits.is_empty() || !moves.is_empty() => {
                // Incremental edit: never yield to the growth brake. This arm
                // is reachable only without a rebuild (a rebuild
                // stops the server above, so `self.server` is `None` and the
                // fresh-start arm below pays the brake instead). The brake
                // exists to stop a cold/full analysis that is growing the
                // server under machine memory pressure; an incremental edit
                // cannot grow the tree unboundedly, but on a swapping host
                // the brake fires on it every time and turns each edit into
                // a full server restart + whole-root re-analysis. Budget
                // accounting (peak sampling, `Fault::Budget`), the ledger
                // admission, and the idle/pressure eviction arms are all
                // untouched — this changes only the yield decision on the
                // incremental-edit settle.
                self.sidecar.edit(&moved, &edits);
                edits.extend(moves);
                server.changed(&edits, || {
                    disk.tick();
                    incremental_settle_yields()
                })
            }
            Some(server) => server.wait_idle(|| sample(disk, brake)),
            None => Err(Fault::Server("no server yet".into())),
        };
        // A settle that failed restarts or answers a fault: the early
        // answer closes before either can write. A settled server closes
        // it once the plugin host settled too ([`Host::settle_sidecar`]).
        if outcome.is_err() {
            self.close_early();
        }
        // The warm settle is this ask's analysis pass; the no-server arm
        // measured ~0 and the start arm below overwrites with the fresh
        // server's own legs.
        self.ask_legs.first_pass_ms =
            u64::try_from(settling.elapsed().as_millis()).unwrap_or(u64::MAX);
        let outcome = match outcome {
            Ok(()) => self.settle_sidecar(&launch, client, false),
            Err(Fault::Budget { budget, measured }) => {
                self.forget(Stop::Budget);
                return Err(Answer::Budget(
                    Fault::Budget { budget, measured }.to_string(),
                ));
            }
            Err(Fault::Yield { peak }) => {
                // The growth brake fired: the server is already dead.
                // Book the observed peak so the re-queued client is
                // admitted on an honest figure, then yield the request —
                // never a per-run fallback, which would need the same
                // memory.
                self.forget(Stop::Yield);
                self.yield_peak(peak);
                return Err(Answer::Yield);
            }
            Err(_) => {
                // Restart once: a fresh server reads the tree as it is
                // now, under the reason the restart answers to.
                let why = if rebuild {
                    Stop::Rebuild
                } else if served {
                    Stop::Fault
                } else {
                    Stop::Start
                };
                self.forget(why);
                self.start(&launch, client, why.as_str(), &diff)
            }
        };
        // The idle verification walk ran beside the analysis. A
        // divergence means the journal missed a change the server never
        // saw: a fresh server reads the tree as it is.
        let outcome = match outcome {
            Ok(()) if self.freshness.verified().is_some() => {
                self.stop(Stop::Rebuild);
                let diverged = Diff {
                    rebuild: true,
                    inputs: true,
                    ..Diff::default()
                };
                self.start(&launch, client, Stop::Rebuild.as_str(), &diverged)
            }
            outcome => outcome,
        };
        match outcome {
            Ok(()) => {
                let _ = std::fs::remove_file(&self.files.failed);
                // Every path here delivered this ask's diff or started a
                // server over the tree as it stands.
                self.absorbed = Some(self.freshness.serial());
                let server = self.server.as_ref().expect("a live server");
                self.plugin_tree = plugin_tree.filter(|_| server.runs_plugins());
                // The measured peak sizes this resident's own lease at
                // once: it leaves the first-run slot, and a peer analyzer
                // waiting there borrows the figure. A quiet answer
                // re-records the identical figure, so the write is elided
                // until it moves — the peaks file already holds exactly
                // those bytes, and an unclean death leaves that earlier,
                // still-correct record behind.
                // The plugin host is part of the analysis: its peak books
                // beside the server's.
                let peak = server.peak() + self.sidecar.peak();
                if peak_persist_moved(self.persisted_peak, peak, self.source_bytes) {
                    match self.lease.as_mut() {
                        Some(lease) => {
                            lease.record_peak_with_source(&self.peak_key, peak, self.source_bytes);
                        }
                        None => dartq_toolchain::ledger::record_peak_with_source(
                            &self.peak_key,
                            dartq_toolchain::ledger::Face::AnalysisServer,
                            peak,
                            self.source_bytes.unwrap_or(0),
                        ),
                    }
                    self.persisted_peak = Some((peak, self.source_bytes));
                }
                // An analysis may have grown the cache: a routine budget
                // pass, spaced machine-wide.
                self.disk.routine();
                Ok(())
            }
            Err(Fault::Yield { peak }) => {
                self.forget(Stop::Yield);
                self.yield_peak(peak);
                Err(Answer::Yield)
            }
            Err(fault @ Fault::Budget { .. }) => Err(Answer::Budget(fault.to_string())),
            Err(Fault::Memory(message)) => Err(Answer::Budget(message)),
            Err(Fault::Server(message)) => Err(self.fail(message)),
        }
    }

    /// Names a degraded watcher to the user, once per daemon life: a
    /// tree whose checks keep falling back to full scans stays correct
    /// but re-checks the whole tree on every run — without this line
    /// that slowdown is invisible (the client spawns the daemon with its
    /// stderr discarded, so the note rides the wire instead). The
    /// decision is [`degradation_note`]'s: debounced to two consecutive
    /// degraded checks (a cold-start transient never fires it), by-
    /// design walks never count, and a watcher that recovers speaks
    /// through the substrate's cool-off re-arm line.
    fn note_degradation(&mut self, client: &UnixStream) {
        let (streak, why) = degradation_note(
            self.degrade_streak,
            self.freshness.last_check().walk_reason,
            self.degrade_noted,
        );
        self.degrade_streak = streak;
        let Some(why) = why else {
            return;
        };
        self.degrade_noted = true;
        let line = format!(
            "dartq analyze: file watcher degraded to full tree scans ({why}) — \
             results stay correct, every run re-checks the whole tree"
        );
        // The daemon's own copy serves hand-run `--resident-serve` turns;
        // the wire note is the one the user's client prints.
        eprintln!("{line}");
        note(client, line);
    }

    /// Starts the server once the job gate admits it, for `why` (one
    /// event line once the child exists). With the warm posture on, the
    /// standby is adopted instead of spawned when its facts still hold
    /// ([`standby_admit`]) — a fresh `analysis.setAnalysisRoots` on a
    /// rootless server is fresh-spawn semantics. A pooled daemon starts
    /// its server over the whole active set — the founding roots plus
    /// every joined worktree — so a join admitted while the server was
    /// down (or a restart after a fault) does not silently drop the
    /// joiners' roots.
    ///
    /// The plugin sidecar decides first ([`crate::sidecar::Sidecar::begin`]):
    /// an admitted workspace's server starts under the options overlay
    /// while the host builds and analyzes in parallel (or absorbs `diff`
    /// when it lives on), and the start completes once both settled.
    fn start(
        &mut self,
        launch: &Launch,
        client: &UnixStream,
        why: &'static str,
        diff: &Diff,
    ) -> Result<(), Fault> {
        let roots = self.roots();
        // Taken before the server reads anything. Without a tree to take
        // them over, the baseline walk is waited for: a server whose
        // pinned inputs went unrecorded could never be held to them.
        self.pinned_moved = false;
        if self.tree.is_none() {
            self.freshness.settle_priming();
        }
        let snapshot = if self.freshness.primed() {
            Some(self.freshness.snapshot())
        } else {
            self.tree.as_ref().map(|tree| &tree.snapshot)
        };
        self.server_pinned = snapshot.map(|snapshot| {
            crate::libcache::workspace::pinned_digest(&pinned_of(&self.spec, snapshot))
        });
        // The lease sizes on the tree's source bytes ([`Host::lease_slot`]):
        // a first start knows them from the tree it reads, not only after a
        // check — without them it borrows the largest analyzer peak of any
        // workspace.
        self.source_bytes = self
            .source_bytes
            .or_else(|| snapshot.map(crate::snapshot::Snapshot::dart_bytes));
        let overlay = self.sidecar.begin(&roots, &launch.sdk, diff);
        // A server that runs analyzer plugins itself takes no change in
        // place (see `crate::server`): only the sidecar's overlay, or no
        // plugins anywhere, keeps them out of it.
        let in_place = overlay.is_some()
            || crate::sidecar::admit::plugin_free_with(&roots, self.nested(&roots));
        // A server that runs the plugins itself stores no entry: the cold
        // capture's load would only take CPU from it and from the asks
        // that follow.
        if !in_place && let Some(gate) = self.capture_gate.take() {
            let _ = gate.send(false);
        }
        let overlay = overlay
            .as_ref()
            .map(|overlay| (overlay.path.as_path(), overlay.text.as_str()));
        let started =
            match standby_admit(self.warm, self.standby.is_some(), self.sdk_facts_current()) {
                None => self.start_fresh(launch, client, why, overlay, in_place),
                Some(Adopt::Adopt) => self.start_by_adoption(launch, client, overlay, in_place),
                Some(Adopt::Miss) => {
                    self.start_fresh(launch, client, "warm-miss", overlay, in_place)
                }
                Some(Adopt::StaleSdk) => {
                    self.stop_standby("warm-stale-sdk");
                    self.start_fresh(launch, client, "warm-miss", overlay, in_place)
                }
            };
        if started.is_ok()
            && let Some(server) = self.server.as_ref()
        {
            let (spawn_ms, roots_ms, first_pass_ms) = server.metrics_legs();
            self.ask_legs.server_spawn_ms = spawn_ms;
            self.ask_legs.roots_ms = roots_ms;
            self.ask_legs.first_pass_ms = first_pass_ms;
        }
        started?;
        // Before the baseline installs, the server read the restored
        // tree: the next ask delivers that tree's diff.
        if !self.freshness.primed()
            && let Some(tree) = &self.tree
        {
            self.behind = Some(Behind {
                snapshot: tree.snapshot.clone(),
                roots,
            });
        }
        if overlay.is_some() {
            return self.settle_sidecar(launch, client, true);
        }
        Ok(())
    }

    /// Waits for the plugin host's share of this ask and merges it into
    /// the server's error map (all of it after a start, `full`). A host
    /// that cannot answer is this daemon's last sidecar run for its key:
    /// the server restarts with its own plugins — `dart analyze`'s path.
    fn settle_sidecar(
        &mut self,
        launch: &Launch,
        client: &UnixStream,
        full: bool,
    ) -> Result<(), Fault> {
        let server = self.server.as_ref().expect("a live server");
        // The main server is done: a cold capture's load runs beside the
        // plugin host's rest (the host of a 26,000-file workspace settled
        // 50 s past the server), so the asks after the reply find it in.
        if full {
            self.capture_gate = None;
        }
        let waiting = Instant::now();
        let settled = self.sidecar.settle(server, full);
        // The early answer's window ends with the host's: what follows
        // may write to the client (a failed host restarts the server).
        self.close_early();
        let waited = u64::try_from(waiting.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.ask_legs.first_pass_ms = self.ask_legs.first_pass_ms.saturating_add(waited);
        match settled {
            Ok(()) => {
                if full && let Some(pid) = self.sidecar.pid() {
                    self.files.event(&format!(
                        "dartq analyze: plugin host pid {pid} serving (waited {waited} ms past the server)"
                    ));
                }
                Ok(())
            }
            Err(reason) => {
                self.files
                    .event(&format!("dartq analyze: plugin sidecar failed ({reason})"));
                self.stop(Stop::SidecarFault);
                self.start(launch, client, "sidecar-fault", &Diff::default())
            }
        }
    }

    /// The fresh-spawn arm of [`Host::start`]: exactly the start the
    /// daemon always ran, under its own event reason.
    fn start_fresh(
        &mut self,
        launch: &Launch,
        client: &UnixStream,
        why: &'static str,
        overlay: Option<(&Path, &str)>,
        in_place: bool,
    ) -> Result<(), Fault> {
        let lease = self.lease_slot(client)?;
        // Under the disk floor even after a budget pass: the server still
        // writes its file byte store (the official `--disable-file-byte-store`
        // only applies in the server's snapshot-training mode), so the
        // in-analysis ticks keep trimming it — the client learns why.
        if let Some(free) = self.disk.short_at_start() {
            note(
                client,
                format!(
                    "dartq analyze: low disk ({:.1} GB free) — the analyzer's file cache is held to its minimum",
                    free as f64 / f64::from(1u32 << 30)
                ),
            );
        }
        let roots = self.roots();
        let (brake, disk) = (&mut self.brake, &self.disk);
        let started = Server::start(launch, &roots, overlay, in_place, self.budget, || {
            sample(disk, brake)
        });
        let server = started?;
        self.files.event(&format!(
            "dartq analyze: analyzer pid {} started ({why})",
            server.pid()
        ));
        // The successor daemon reaps this pid if a SIGKILL stops this
        // daemon before its group kill can run.
        let _ = std::fs::write(&self.files.server_pid, server.pid().to_string());
        self.lease = lease.map(|mut lease| {
            lease.track(server.pid());
            lease
        });
        self.server = Some(server);
        self.publish_served();
        Ok(())
    }

    /// The adoption arm of [`Host::start`]: the standby becomes the
    /// borrower's serving server over the whole active root set, under
    /// the normal serving lease (gate semantics unchanged — a standby
    /// holds no slot, so adopting under `max_concurrent = 1` is the same
    /// gate pass a fresh spawn waits). The standby's slotless lease frees
    /// as the serving one lands. A lease the gate cannot grant restores
    /// the standby for the next ask; an adoption that faults kills the
    /// standby (`warm-fault`) and falls to a fresh spawn; a budget or
    /// yield surfaces as the fresh start's own fault would.
    fn start_by_adoption(
        &mut self,
        launch: &Launch,
        client: &UnixStream,
        overlay: Option<(&Path, &str)>,
        in_place: bool,
    ) -> Result<(), Fault> {
        let lease = self.lease_slot(client)?;
        let standby = self.standby.take().expect("the admit checked a standby");
        let pid = standby.pid();
        // The standby's slotless booking leaves with it; the serving lease
        // replaces it before the child is named on it.
        self.standby_lease = None;
        let roots = self.roots();
        let (brake, disk) = (&mut self.brake, &self.disk);
        match Server::adopt(standby, launch, &roots, overlay, in_place, || {
            sample(disk, brake)
        }) {
            Ok(server) => {
                // The standby's original pid is the serving pid — the
                // continuity the events log proves adoption by.
                self.files.event(&format!(
                    "dartq analyze: analyzer pid {pid} started (warm-adopt)"
                ));
                let _ = std::fs::write(&self.files.server_pid, server.pid().to_string());
                self.lease = lease.map(|mut lease| {
                    lease.track(server.pid());
                    lease
                });
                self.server = Some(server);
                self.publish_served();
                Ok(())
            }
            // A budget or yield kill is the adoption's answer, exactly as
            // a fresh start's would be — the caller maps it.
            Err(fault @ (Fault::Budget { .. } | Fault::Yield { .. })) => Err(fault),
            Err(fault) => {
                // The standby never became a server: one stop line with
                // its pid, the fault on stderr for a hand-run daemon, and
                // a fresh spawn under the warm-miss reason.
                eprintln!("dartq analyze: standby adoption failed: {fault}");
                self.files.event(&format!(
                    "dartq analyze: analyzer pid {pid} stopped (warm-fault)"
                ));
                drop(lease);
                self.start_fresh(launch, client, "warm-miss", overlay, in_place)
            }
        }
    }

    /// Takes the server's job slot for its first run and its expected peak
    /// for its life, releasing idle residents or waiting as the gate
    /// decides; its notes
    /// reach the client. The server is a resident the gate may release
    /// while idle (this daemon's busy lock free). A gate that cannot be
    /// used starts ungated; a wait that times out is [`Fault::Memory`].
    /// A `--no-queue` ask books the memory at once, without a slot: the
    /// next ask without the flag takes its slot in [`Host::run_slot`].
    fn lease_slot(
        &self,
        client: &UnixStream,
    ) -> Result<Option<dartq_toolchain::ledger::Lease>, Fault> {
        use dartq_toolchain::ledger::{self, Face, Releasable, Request};
        let (bytes, sized) =
            ledger::sizing_with_source(&self.peak_key, Face::AnalysisServer, self.source_bytes);
        let request = Request {
            face: Face::AnalysisServer,
            label: self
                .roots
                .first()
                .map(|root| root.display().to_string())
                .unwrap_or_default(),
            bytes,
            pid: None,
            release: Some(Releasable {
                pid: std::process::id(),
                busy: self.files.busy.clone(),
            }),
            slot: true,
            cap: ledger::cap(self.max_concurrent),
            sized,
            peak_key: Some(self.peak_key.clone()),
            source_bytes: self.source_bytes,
        };
        if self.ungated {
            return Ok(ledger::book_resident(request));
        }
        let deadline = Instant::now() + MEMORY_WAIT;
        // A park at this gate was stderr-only — invisible in events.log,
        // which is why #4249's gate-band steps looked inexplicable. One
        // events line when the wait enters (the ledger's own note says
        // what and who holds) and one when it leaves: admitted, or
        // faulted at the 30-minute bound.
        let mut waited_since: Option<Instant> = None;
        let files = &self.files;
        let granted = ledger::acquire(request, bytes, self.max_percent, deadline, |text| {
            if waited_since.is_none()
                && let Some(what) = text.strip_prefix("dartq: waiting ")
            {
                waited_since = Some(Instant::now());
                let _ = std::fs::write(&files.gate_wait, "");
                files.event(&format!("dartq analyze: analyzer gate-wait ({what})"));
            }
            note(client, text.to_owned());
        });
        if waited_since.is_some() {
            let _ = std::fs::remove_file(&files.gate_wait);
        }
        match granted {
            Ok(lease) => {
                if let Some(at) = waited_since {
                    files.event(&format!(
                        "dartq analyze: analyzer gate-admit (waited {}s)",
                        at.elapsed().as_secs()
                    ));
                }
                Ok(lease)
            }
            Err(error @ ledger::Error::Timeout { .. }) => {
                if let Some(at) = waited_since {
                    files.event(&format!(
                        "dartq analyze: analyzer gate-fault (waited {}s: {error})",
                        at.elapsed().as_secs()
                    ));
                }
                Err(Fault::Memory(error.to_string()))
            }
            Err(error @ ledger::Error::Host { .. }) => {
                files.event(&format!("dartq analyze: analyzer gate-fault ({error})"));
                Err(Fault::Memory(error.to_string()))
            }
            Err(ledger::Error::Io(_) | ledger::Error::Stopped) => Ok(None),
        }
    }

    /// Takes the job slot back for a live server's next run: the server sat
    /// idle on memory alone since [`Host::answer`] gave the slot up. The
    /// wait's notes reach the client; the error is a wait that timed out
    /// or a host that stayed short. A gate that cannot be used, or an ask
    /// with `--no-queue`, runs ungated.
    fn run_slot(&mut self, client: &UnixStream) -> Result<(), String> {
        use dartq_toolchain::ledger::Error;
        if self.ungated {
            return Ok(());
        }
        let Some(lease) = self.lease.as_mut() else {
            return Ok(());
        };
        let files = &self.files;
        let mut waited = false;
        let taken = lease.take_slot(
            self.max_percent,
            Instant::now() + MEMORY_WAIT,
            &std::sync::atomic::AtomicBool::new(false),
            |text| {
                if !waited && let Some(what) = text.strip_prefix("dartq: waiting ") {
                    waited = true;
                    let _ = std::fs::write(&files.gate_wait, "");
                    files.event(&format!("dartq analyze: analyzer slot-wait ({what})"));
                }
                note(client, text.to_owned());
            },
        );
        if waited {
            let _ = std::fs::remove_file(&files.gate_wait);
        }
        match taken {
            Ok(()) => Ok(()),
            Err(error @ (Error::Timeout { .. } | Error::Host { .. })) => {
                files.event(&format!("dartq analyze: analyzer slot-fault ({error})"));
                Err(error.to_string())
            }
            Err(Error::Io(_) | Error::Stopped) => Ok(()),
        }
    }

    /// A fault the client falls back on; the marker spares the next
    /// clients a daemon start that would fail the same way.
    fn fail(&self, message: String) -> Answer {
        let _ = std::fs::write(&self.files.failed, &message);
        Answer::Fault(message)
    }

    /// The growth brake's bookkeeping: the observed tree peak is a lower
    /// bound (the job was still growing at the yield), recorded as a
    /// floor — never over an earlier full measurement, so the client's
    /// re-queued ask is admitted on the honest figure. The floor record
    /// changes the persisted figure by a path the completion arm's
    /// elision memory does not see, so the memory is forgotten here: the
    /// next completion records unconditionally (a lowered figure must
    /// land, not be elided as "already persisted").
    fn yield_peak(&mut self, peak: u64) {
        self.persisted_peak = None;
        dartq_toolchain::ledger::record_peak_floor(
            &self.peak_key,
            dartq_toolchain::ledger::Face::AnalysisServer,
            peak,
            self.source_bytes.unwrap_or(0),
        );
    }
}

/// A pooled root asked within this window is hot: never evicted. Evicting
/// a root its worktree still asks re-analyzes that whole worktree on its
/// next request and evicts another — the pool thrash; a join that needs a
/// hot root's place is refused instead, and the worktree's own daemon
/// serves it. `DARTQ_POOL_HOT_SECS` overrides it for tests only
/// ([`pool_hot`]).
const POOL_HOT: Duration = Duration::from_mins(5);

/// [`POOL_HOT`], or `DARTQ_POOL_HOT_SECS` when it parses — a test knob
/// that lets an end-to-end run evict a root without waiting five minutes.
fn pool_hot() -> Duration {
    static HOT: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *HOT.get_or_init(|| {
        std::env::var("DARTQ_POOL_HOT_SECS")
            .ok()
            .and_then(|secs| secs.trim().parse().ok())
            .map_or(POOL_HOT, Duration::from_secs)
    })
}

/// The standby lease's booking: a fixed small figure above a rootless
/// server's measured tree (~37 MB) — never a slot, never an unsized
/// first-run placeholder. Five standbys book ~320 MB against a budget
/// where one unsized resident books 1 GiB.
const STANDBY_LEASE: u64 = 64 << 20;
/// How long a standby's lease wait may run: the standby is an
/// optimization, never a wait — a memory-tight host simply gets none.
const STANDBY_LEASE_WAIT: Duration = Duration::from_secs(10);

/// The tree the live server holds when the freshness baseline is not
/// it — a start from the restored tree before the baseline installed, a
/// pool join whose rebase replaced the baseline — beside the roots that
/// tree covers.
struct Behind {
    snapshot: crate::snapshot::Snapshot,
    roots: Vec<PathBuf>,
}

impl Behind {
    /// The changes from the held tree to `now` the server missed: a path
    /// under `roots` on one side only is none, the roots assignment read
    /// or dropped it. That holds because a roots assignment keeps only
    /// the overlays under a root the old and the new set share
    /// (`Server::assign_roots`): a file under a root the set gains is
    /// pushed as read past the rebase — its stat checked against this
    /// ask's baseline by `Server::verify_overlays` — or left for the
    /// server to read from disk, never served from bytes pushed before
    /// the root left.
    fn diff(&self, now: &crate::snapshot::Snapshot, roots: &[PathBuf]) -> Diff {
        self.snapshot
            .diff_where(now, |path| under(&self.roots, path) == under(roots, path))
    }
}

/// Whether `path` lies under one of `roots`.
fn under(roots: &[PathBuf], path: &Path) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

/// The freshness serial whose tree a live server holds every change of,
/// counting an undelivered diff (`Host::undelivered`) as handed: it
/// runs from the `absorbed` serial to the one it records, and the next
/// ask delivers it.
fn held_serial(
    absorbed: Option<u64>,
    undelivered: Option<&(Diff, u64, Vec<PathBuf>)>,
) -> Option<u64> {
    undelivered.map_or(absorbed, |(_, serial, _)| Some(*serial))
}

/// The warm posture's decision for one server start, pure — the policy
/// half of [`Host::start`]'s adoption arm, mirroring [`admit`]'s
/// policy-only shape so the matrix is testable without a server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Adopt {
    /// The standby's facts hold: it becomes the serving server
    /// (`warm-adopt`).
    Adopt,
    /// Warm on, no standby to adopt: a fresh spawn (`warm-miss`).
    Miss,
    /// The standby's SDK facts went stale under it: kill it
    /// (`warm-stale-sdk`), a fresh spawn (`warm-miss`).
    StaleSdk,
}

/// [`Host::start`]'s whole adoption policy, pure: warm off answers `None`
/// (the ordinary start path unchanged); with warm on, an absent standby
/// is a miss, a standby whose launch facts no longer match the SDK on
/// disk is stale, and a current standby is adopted.
fn standby_admit(warm: bool, standby: bool, facts_current: bool) -> Option<Adopt> {
    if !warm {
        return None;
    }
    if !standby {
        return Some(Adopt::Miss);
    }
    if !facts_current {
        return Some(Adopt::StaleSdk);
    }
    Some(Adopt::Adopt)
}

/// Resolves the warm posture daemon-side: `DARTQ_WARM_SERVERS` over the
/// spec's `warm` over the default (off since 0.1.23 — the prewarm
/// balloon is transient spawn-time memory pressure, the wrong default on
/// memory-tight hosts; `warm_servers: true` in dartq.yaml or the env is
/// the opt-in) — a spec written before the knob existed behaves as the
/// default, and A/B arms need no CLI wiring. The
/// TTL resolves the same way (`DARTQ_WARM_TTL_SECS`, spec, 900 s), with a
/// 1 s floor. An unparseable override falls through to the next tier —
/// fail-open like every other knob here.
fn warm_config(spec: &Spec) -> (bool, Duration) {
    let servers = std::env::var("DARTQ_WARM_SERVERS").ok();
    let ttl = std::env::var("DARTQ_WARM_TTL_SECS").ok();
    warm_config_with(spec, servers.as_deref(), ttl.as_deref())
}

/// [`warm_config`]'s testable core: the two override strings passed in.
fn warm_config_with(
    spec: &Spec,
    env_servers: Option<&str>,
    env_ttl: Option<&str>,
) -> (bool, Duration) {
    let servers = env_servers
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(spec.warm);
    let ttl = env_ttl
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(u64::from(if spec.warm_ttl_secs == 0 {
            900
        } else {
            spec.warm_ttl_secs
        }))
        .max(1);
    (servers > 0, Duration::from_secs(ttl))
}

/// The standby's lease request, pure: memory-only (`slot: false` — a
/// standby never blocks a per-run analysis under
/// `memory.max_concurrent`), booked at [`STANDBY_LEASE`] as a deliberate
/// figure, releasable while the daemon is idle.
fn standby_request(label: String, busy: PathBuf) -> dartq_toolchain::ledger::Request {
    dartq_toolchain::ledger::Request {
        face: dartq_toolchain::ledger::Face::AnalysisServer,
        label,
        bytes: STANDBY_LEASE,
        pid: None,
        release: Some(dartq_toolchain::ledger::Releasable {
            pid: std::process::id(),
            busy,
        }),
        slot: false,
        cap: 0,
        sized: true,
        peak_key: None,
        source_bytes: None,
    }
}

/// The idle loop's tiering transition, pure: an expired window enters
/// Tier 2 (stand up a standby, live on for the TTL) exactly when the
/// warm posture is on, the daemon's SDK can serve, and no standby is
/// live — the remaining case (a standby's own TTL expiry) is Tier 3.
fn enters_tier2(warm: bool, standby: bool, serving_sdk: bool) -> bool {
    warm && !standby && serving_sdk
}

/// A served root of another ask that may change the rows the server
/// reports under a folder aim of `ask` (its roots stand in for absent
/// aims, as in `analyze_scoped`). The folder aim reports every analyzed
/// file below it, and the server analyzes a named file whatever the
/// excludes say (`ContextRootImpl.isAnalyzed`), so a served file below
/// the aim that the aim's own walk skips — excluded by a glob, below a
/// dot-named folder — would add its rows; a file that walk analyzes
/// anyway ([`crate::sidecar::admit::walk_analyzes`]) is never added by the
/// locator, so it changes nothing. A served folder below the aim is
/// walked under exclusions of its own: a glob that matches an included
/// folder does not apply below it (`_isExcluded`). A served folder above
/// the aim takes the aim's folder into its context, whose walk reaches
/// the aim through the folders between them: a dot-named one, the aim
/// itself included, or one an exclude glob matches leaves files the
/// aim's own walk analyzes unanalyzed (`dart analyze . .hidden` reports
/// nothing under `.hidden`, `dart analyze .hidden` does). Past them it
/// analyzes no file below the aim the aim's own walk does not unless a
/// glob matches the served folder itself, which its walk then ignores.
fn nested_root(ask: &Ask, served: &[PathBuf]) -> Option<PathBuf> {
    use crate::sidecar::admit::walk_analyzes;

    let dirs: Vec<&PathBuf> = if ask.aims.is_empty() {
        ask.roots.iter().collect()
    } else {
        ask.aims
            .iter()
            .filter_map(|aim| match aim {
                crate::Aim::Dir(dir) => Some(dir),
                crate::Aim::File(_) => None,
            })
            .collect()
    };
    served
        .iter()
        .filter(|root| !ask.roots.contains(root))
        .find(|root| {
            dirs.iter().any(|dir| {
                if root.starts_with(dir) && root != dir {
                    !(root.is_file() && walk_analyzes(dir, root))
                } else if dir.starts_with(root) && root != dir {
                    !walk_analyzes(root, dir)
                } else {
                    false
                }
            })
        })
        .cloned()
}

/// The pooled admission policy: append `joining` to `active`, evicting
/// least-recently-used cold non-primary roots (index 0 is the founding
/// primary — never evicted; a root asked within `hot` of `now` is
/// hot — never evicted) until the set fits `max_roots`. `Some` is the
/// evicted list (possibly empty); `None` refuses — the join would need
/// the primary's or a hot root's place, and `active` is then left
/// untouched.
fn admit(
    active: &mut Vec<(PathBuf, Instant)>,
    joining: &[PathBuf],
    max_roots: usize,
    hot: Duration,
    now: Instant,
) -> Option<Vec<PathBuf>> {
    let mut evictable: Vec<usize> = (1..active.len())
        .filter(|&index| now.saturating_duration_since(active[index].1) >= hot)
        .collect();
    evictable.sort_by_key(|&index| active[index].1);
    let needed = active.len() + joining.len();
    let evictions = needed.saturating_sub(max_roots);
    if evictions > evictable.len() {
        return None;
    }
    let mut evicted = Vec::with_capacity(evictions);
    let mut drop: Vec<usize> = evictable[..evictions].to_vec();
    drop.sort_unstable_by(|a, b| b.cmp(a));
    for index in drop {
        evicted.push(active.remove(index).0);
    }
    for root in joining {
        active.push((root.clone(), now));
    }
    Some(evicted)
}

fn send_reply(stream: &UnixStream, reply: Reply) {
    // A client that went away just misses its answer.
    let _ = match reply {
        // The wire's runs ship as they are kept: the face's small header
        // line and its 100 MB+-class payload go out as two writes, so
        // the payload is never copied behind its header on the way to
        // the socket. The client reads header-line then `bytes` — the
        // concatenation is byte-identical to the old single buffer.
        Reply::Wire(wire) => {
            let (head, body) = wire.pieces();
            (&*stream).write_all(head).and_then(|()| {
                if body.is_empty() {
                    Ok(())
                } else {
                    (&*stream).write_all(body)
                }
            })
        }
        Reply::Answer(answer) => {
            let mut out = serde_json::to_vec(&answer).expect("an answer serializes");
            out.push(b'\n');
            (&*stream).write_all(&out)
        }
    };
}

fn note(stream: &UnixStream, text: String) {
    send_reply(stream, Reply::Answer(Answer::Note(text)));
}

/// The degradation note's whole policy, pure: given the streak of
/// consecutive degradation-shaped checks BEFORE this one, this check's
/// walk reason, and whether the note already fired, decide the streak to
/// carry forward and whether this request names the degradation —
/// `Some(why)` carrying the message's parenthetical. Only the
/// deterministic, persistent shapes count (an unwritable tree, a lost
/// stream, an unarmed watcher — each repeats every request, so two
/// consecutive checks cost at most one silent run). A timed-out sync
/// confirmation is the designed slow-path fallback, not a degradation:
/// the adaptive wait bound follows the walk-cost EWMA, so a timeout
/// regime lengthens the walks, grows the bound, and lets cookies
/// deliver in bound again — it self-corrects (and clusters at cold-start
/// tails, where the bound still sits at its pre-cold value under a
/// saturated stream). Journal answers and by-design walks (`First`,
/// `Rebase`) are equally evidence against persistence; none of these
/// count, the streak starts over, and only the second consecutive
/// counted shape speaks.
fn degradation_note(
    streak: u8,
    reason: Option<WalkReason>,
    noted: bool,
) -> (u8, Option<&'static str>) {
    if noted {
        return (streak, None);
    }
    let why = match reason {
        Some(WalkReason::CookieBlocked) => "its sync files cannot be written",
        Some(WalkReason::StreamLost) => "its event stream lost events",
        Some(WalkReason::Unarmed) => "its watcher is unavailable",
        // A timed-out confirmation (the slow path working as designed —
        // see above), a journal answer, or a by-design walk — the
        // covering walk after an arm or a stream restart, a pool
        // rebase: none count, the streak starts over.
        Some(
            WalkReason::First | WalkReason::Rebase | WalkReason::CookieTimeout | WalkReason::Links,
        )
        | None => {
            return (0, None);
        }
    };
    let streak = streak.saturating_add(1);
    (streak, (streak >= 2).then_some(why))
}

/// The per-second sample of a running analysis: the disk budget's
/// in-analysis tick, then the growth brake (`true` yields the job).
fn sample(disk: &crate::disk::Disk, brake: &mut dartq_toolchain::ledger::GrowthBrake) -> bool {
    disk.tick();
    brake.check(std::process::id())
}

/// Whether an incremental edit's settle may yield to the growth brake:
/// never. The brake exists to stop a cold or whole-root analysis that is
/// growing the server under machine memory pressure; an incremental
/// settle cannot grow the tree, but on a swapping host the brake fires
/// on it every time and turns each edit into a full server restart +
/// whole-root re-analysis (the #4249 failure class: 88-155 s steps).
/// The other in-analysis samples — a fresh start's, a root-set change's,
/// an idle wait's — keep the brake through [`sample`]; the budget check
/// and peak sampling inside the settle are untouched either way.
fn incremental_settle_yields() -> bool {
    false
}

/// The ledger peak key for a set of roots: the git common dir plus the
/// root's path relative to its worktree top, so sibling worktrees of one
/// repo share one peak. `None` when no root's git identity is readable —
/// the cache dir's key is the fallback.
pub(crate) fn repo_key(roots: &[PathBuf]) -> Option<String> {
    let mut common: Option<PathBuf> = None;
    let mut rels = Vec::with_capacity(roots.len());
    for root in roots {
        let (dir, rel) = git_root(root)?;
        match &common {
            None => common = Some(dir),
            Some(c) if *c == dir => {}
            _ => return None,
        }
        rels.push(rel);
    }
    rels.sort();
    let mut key = common?.display().to_string();
    for rel in rels {
        key.push(':');
        key.push_str(&rel);
    }
    Some(key)
}

/// One root's git identity: `(common_dir, relative_path)`. The worktree
/// top is the nearest ancestor holding `.git`, and the relative path is
/// the root's path below it — the same in every worktree of the repo. A
/// `.git` dir is the common dir itself; a `.git` file (`gitdir: <path>`)
/// names the worktree's git dir, whose `commondir` file names the common
/// dir of a linked worktree (a submodule's git dir has none: it is its
/// own common dir).
fn git_root(root: &Path) -> Option<(PathBuf, String)> {
    let top = root.ancestors().find(|dir| dir.join(".git").exists())?;
    let dot = top.join(".git");
    let common = if dot.is_dir() {
        dot
    } else {
        let text = std::fs::read_to_string(&dot).ok()?;
        let gitdir = top.join(text.trim().strip_prefix("gitdir:")?.trim());
        match std::fs::read_to_string(gitdir.join("commondir")) {
            Ok(common) => gitdir.join(common.trim()),
            Err(_) => gitdir,
        }
    };
    let rel = root.strip_prefix(top).ok()?.display().to_string();
    Some((common.canonicalize().ok()?, rel))
}

/// Whether this request may skip the freshness check: a daemon with no
/// live server and no installed baseline — the cold first ask (or a
/// later one while the server is down and the background prime still
/// runs). The answer comes from the fresh server's own full analysis;
/// the diff would only name files that analysis reads from disk anyway.
fn cold_freshness_skip(server_live: bool, primed: bool) -> bool {
    !server_live && !primed
}

/// Whether the completion's (peak, source) figure must be persisted to
/// the peaks store: only when it differs from the last figure this
/// daemon persisted — a quiet answer re-records identical bytes, and the
/// file already holds exactly those. `None` (nothing persisted yet, or
/// forgotten after the growth brake's floor record changed the store by
/// another path) always lands, so a genuinely changed figure is never
/// elided.
fn peak_persist_moved(
    persisted: Option<(u64, Option<u64>)>,
    peak: u64,
    source: Option<u64>,
) -> bool {
    persisted.is_none_or(|(peak_was, source_was)| peak != peak_was || source != source_was)
}

// ---------------------------------------------------------------------
// Answered-turn records (#4278)
//
// The official face is the one face with no persisted answer: a
// daemon's death lost its in-memory answer cache whole, so a re-run
// over a byte-identical tree re-paid the full settle. The engine face
// won this lever (#4243/#4260); this is that shape on the official
// face. A served render persists its wire line beside the digest of
// the read-time stamp set — one
// file per (SDK, served roots, aims, face, dartq binary) key under the
// cache dir's `answers/` family, atomically renamed, byte-budget-capped
// with an LRU sweep at daemon start (#4273's posture: unbounded
// persist-per-shape is the exact multiplication class that lesson
// closed). A serverless, unprimed daemon's ask probes before any server
// starts: one full walk, digest equality against the record's stamps,
// a hit ships the payload through `Reply::Wire` with the server never
// spawning; any miss falls through to today's path byte-identically.
// The records are whole-file write/read — a whole-repo envelope is
// 215.9 MB-level and never parsed on serve, and they are NOT bounded by
// the in-memory `AnswerCache`'s 64 MiB cap (that cap governs the
// resident map; this family governs itself).
// ---------------------------------------------------------------------

/// One recorded file's stamp facts, the exact shape
/// [`crate::snapshot::Snapshot::stamps`] derives — both sides of every
/// comparison come from that one derivation.
type Stamps = Vec<(PathBuf, u64, u64, u64, u64, u64, u64)>;

/// The digest of a stamp set, in order: what a record pins. Two sets
/// digest alike exactly when they are equal (blake3's 256 bits).
type StampsDigest = [u8; 32];

/// The digest of the stamp set `stamps` lists — [`Stamps`]' facts, as
/// [`crate::snapshot::Snapshot::stamp_legs`] and
/// [`Pinned::stamp_legs`] spell them: each path length-prefixed, then
/// its six legs.
fn stamps_digest<'a>(stamps: impl Iterator<Item = (&'a Path, [u64; 6])>) -> StampsDigest {
    let mut legs = Vec::with_capacity(stamps.size_hint().0 * 128);
    for (path, stamp) in stamps {
        crate::put(&mut legs, path.as_os_str().as_encoded_bytes());
        for leg in stamp {
            legs.extend_from_slice(&leg.to_le_bytes());
        }
    }
    *blake3::Hasher::new()
        .update_rayon(&legs)
        .finalize()
        .as_bytes()
}

/// The daemon-less probe of one ask: restore the tree
/// ([`crate::archive::restore`]), then the answered-turn record, then the
/// library cache — run by a daemon's cold arm and by a client that finds
/// no daemon up ([`answer_cold`]).
pub(crate) struct Probe<'a> {
    pub(crate) spec: &'a Spec,
    pub(crate) files: &'a Files,
    pub(crate) roots: &'a [PathBuf],
    /// The plugin mode tag the answer would be served under.
    pub(crate) mode: &'a [u8],
    pub(crate) records: bool,
    pub(crate) libraries: bool,
    pub(crate) renderer: FaceRenderer,
    pub(crate) facts: &'a mut Option<(PathBuf, crate::libcache::workspace::Kept)>,
    /// Whether the caller writes the served render's library entries — a
    /// daemon's cold arm — and so needs the capture on a miss.
    pub(crate) capture: bool,
    /// Whether events echo to stderr (a daemon's) or only reach the log
    /// (a client's, whose stderr is the user's).
    pub(crate) echo: bool,
}

/// What a [`Probe`] found.
pub(crate) struct Probed {
    /// The answer on a hit.
    pub(crate) wire: Option<crate::server::Wire>,
    pub(crate) tree: crate::archive::Restored,
    /// The stamps a served render's record is written under.
    pub(crate) record_capture: Option<StampsDigest>,
    /// The loaded tree a served render's library entries are written
    /// under.
    pub(crate) library_capture: Option<crate::libcache::workspace::Workspace>,
    /// Whether the lookup could not hit (no pack of the served shape) and
    /// the capture is left to load past the analysis: the restored tree
    /// carries an event-history mark, so the persist's proof that the
    /// tree held still covers the load wherever it falls after the mark.
    pub(crate) deferred: bool,
    /// The face counts of a library-cache hit.
    pub(crate) counts: Option<(u64, u64)>,
    pub(crate) report_ms: u64,
}

/// The tree of `roots` for a cold probe ([`crate::archive::restore`])
/// and its pinned inputs, with the time both took.
pub(crate) fn restore(
    spec: &Spec,
    roots: &[PathBuf],
    history: bool,
) -> (crate::archive::Restored, Pinned, Duration) {
    let restoring = Instant::now();
    let restore = || {
        crate::archive::restore(
            &crate::archive::path(roots, spec.packages.as_deref()),
            roots,
            spec.packages.as_deref(),
            &spec.sdk_home(),
            history,
        )
    };
    if !history {
        let tree = restore();
        let pinned = pinned_of(spec, &tree.snapshot);
        return (tree, pinned, restoring.elapsed());
    }
    // The listings the last restore of this tree kept: only the pinned
    // folders whose stamp moved since are listed again. The folders that
    // restore walked are walked again while the tree restores; a tree
    // whose package configs name others walks those after it.
    let path = crate::pinned::listings_path(roots, spec.packages.as_deref());
    let (tree, early) = crate::pinned::Early::beside(&path, restore);
    let (pinned, reads) = rayon::join(
        || early.finish(&pinned_dirs(spec, &tree.snapshot), &path),
        || crate::pubspec_paths::Reads::of(&tree.snapshot),
    );
    (tree, pinned.reading(&reads), restoring.elapsed())
}

/// The pinned inputs ([`crate::pinned`]) of the tree `snapshot` holds,
/// as they stand: one parallel stat walk.
fn pinned_of(spec: &Spec, snapshot: &crate::snapshot::Snapshot) -> Pinned {
    Pinned::take(&pinned_dirs(spec, snapshot)).reading(&crate::pubspec_paths::Reads::of(snapshot))
}

/// The pinned directories ([`crate::pinned::dirs`]) of the tree
/// `snapshot` holds.
fn pinned_dirs(spec: &Spec, snapshot: &crate::snapshot::Snapshot) -> Vec<PathBuf> {
    crate::pinned::dirs(
        snapshot,
        spec.packages.as_deref(),
        &spec.sdk_root,
        &spec.sdk_home(),
    )
}

impl Probe<'_> {
    fn event(&self, line: &str) {
        if self.echo {
            eprintln!("{line}");
        }
        self.files.log(line);
    }

    /// Probes `tree` and its pinned inputs (restored in `walked`) for
    /// the ask.
    pub(crate) fn run(
        mut self,
        tree: crate::archive::Restored,
        pinned: &Pinned,
        walked: Duration,
        aims: &[crate::Aim],
        face: Option<&Face>,
    ) -> Probed {
        self.event(&tree_line(&tree, pinned, walked));
        let mut probed = Probed {
            wire: None,
            tree,
            record_capture: None,
            library_capture: None,
            deferred: false,
            counts: None,
            report_ms: 0,
        };
        let mut record = None;
        if self.records {
            let stamps =
                stamps_digest(probed.tree.snapshot.stamp_legs().chain(pinned.stamp_legs()));
            let key = record_key(self.spec, self.roots, aims, face, self.mode);
            let path = record_path(&self.spec.cache_dir(), &key);
            match probe_record(&path, &stamps) {
                Ok(line) => {
                    self.event(&format!(
                        "dartq analyze: answer record hit ({} bytes)",
                        line.len()
                    ));
                    probed.wire = Some(crate::server::Wire::Line(line));
                    return probed;
                }
                Err(miss) => {
                    self.event(&format!(
                        "dartq analyze: answer record miss ({})",
                        miss.as_str()
                    ));
                    probed.record_capture = Some(stamps);
                    record = Some(path);
                }
            }
        }
        if self.libraries {
            self.library_probe(&mut probed, pinned, aims, face, walked);
        }
        // A library-cache hit is a served answer under the probe's own
        // stamps and mode: it is recorded like a server's render, or a
        // tree the library cache covers never gets a record and every
        // ask pays the library probe again.
        if let (Some(wire), Some(path)) = (&probed.wire, record)
            && let Some(stamps) = probed.record_capture.take()
        {
            let (head, body) = wire.pieces();
            if write_record(&path, &stamps, head, body).is_ok() {
                self.event(&format!(
                    "dartq analyze: answer record saved ({} bytes)",
                    wire.len()
                ));
            }
        }
        probed
    }

    /// The library cache's half ([`crate::libcache`]): load the restored
    /// tree, look every library up, and render a full hit through the
    /// server's own render. A miss keeps the loaded tree as the capture
    /// the served render's entries are written under.
    fn library_probe(
        &mut self,
        probed: &mut Probed,
        pinned: &Pinned,
        aims: &[crate::Aim],
        face: Option<&Face>,
        walked: Duration,
    ) {
        use crate::libcache::Probe;
        let loading = Instant::now();
        let root = crate::libcache::root();
        // The pack is read while the tree loads: the shape it is filed
        // under is the load's.
        let filed = crate::libcache::base(self.roots).map(|base| {
            let shape =
                crate::libcache::workspace::shape(&base, self.roots, self.spec.packages.as_deref());
            (base, shape)
        });
        // Without a pack of the shape the load is filed under, or without
        // a facts table or memo of its base — one of which every load
        // that keyed an entry there saved — the lookup misses whatever
        // the load finds: the load is the capture alone, which a client
        // does not keep and a daemon's cold arm takes past the analysis —
        // off the answer's path. Single-root shapes share one
        // pack, so a base never asked before is known by its facts.
        let unfiled = filed.as_ref().and_then(|(base, shape)| {
            if !crate::libcache::Pack::exists(&root, shape) {
                Some("no pack")
            } else if !crate::libcache::workspace::Kept::exists(&root, base, shape) {
                Some("no facts of the tree")
            } else {
                None
            }
        });
        if let Some(why) = unfiled
            && (!self.capture || probed.tree.mark.is_some())
        {
            self.event(&format!(
                "dartq analyze: library cache miss ({why}; walk {} ms, load {})",
                walked.as_millis(),
                if self.capture {
                    "past the analysis"
                } else {
                    "skipped"
                }
            ));
            probed.deferred = self.capture;
            return;
        }
        let (loaded, pack) = rayon::join(
            || {
                load_workspace(
                    self.spec,
                    self.roots,
                    &probed.tree.snapshot,
                    pinned,
                    self.facts,
                )
            },
            || {
                let (base, shape) = filed.as_ref()?;
                Some((
                    base,
                    shape,
                    crate::libcache::Pack::read_shape(&root, base, shape),
                ))
            },
        );
        let workspace = match loaded {
            Ok(workspace) => workspace,
            Err(why) => {
                self.event(&format!(
                    "dartq analyze: library cache off for this tree ({})",
                    why.0
                ));
                return;
            }
        };
        let loaded = loading.elapsed();
        let looking = Instant::now();
        let found = match pack {
            Some((base, shape, pack)) if *base == workspace.base && *shape == workspace.shape => {
                crate::libcache::probe_pack(pack, &workspace, self.mode)
            }
            _ => crate::libcache::probe(&root, &workspace, self.mode),
        };
        let timings = format!(
            "walk {} ms, load {} ms{}, lookup {} ms",
            walked.as_millis(),
            loaded.as_millis(),
            match workspace.derived {
                Some(0) => " (kept)".to_owned(),
                Some(read) => format!(" (derived, {read} read)"),
                None => String::new(),
            },
            looking.elapsed().as_millis()
        );
        if let Probe::Hit(files) = found {
            let libraries = workspace.libraries().len();
            let rendering = Instant::now();
            let rendered = crate::server::render_cached(files, aims, face, self.renderer);
            probed.report_ms = u64::try_from(rendering.elapsed().as_millis()).unwrap_or(u64::MAX);
            if let Some((wire, counts)) = rendered {
                self.event(&format!(
                    "dartq analyze: library cache hit ({libraries} libraries; {timings})"
                ));
                probed.counts = Some(counts);
                probed.wire = Some(wire);
                return;
            }
        } else if let Probe::Miss(why) = found {
            self.event(&format!(
                "dartq analyze: library cache miss ({why}; {timings})"
            ));
        }
        probed.library_capture = Some(workspace);
    }
}

/// The cold probe in the asking process when no daemon is up: a hit
/// answers without starting one. The restored tree goes to the freshness
/// archive and the facts table to disk either way, so the daemon a miss
/// starts replays from here. `None` on a miss, or when the daemon could
/// not probe either (both families off, an SDK the daemon would not
/// serve, plugins the main server would run itself or a plugin host
/// reading inputs it cannot record).
pub(crate) fn answer_cold(
    spec: &Spec,
    aims: &[crate::Aim],
    face: Option<&Face>,
    renderer: FaceRenderer,
) -> Option<crate::server::Wire> {
    let records = records_enabled(&spec.roots);
    let libraries = crate::libcache::enabled(&spec.roots);
    if !(records || libraries) {
        return None;
    }
    // The launch check `Host::new` makes.
    let version = std::fs::read_to_string(spec.sdk_root.join("version")).ok()?;
    let parsed = Version::parse(&version)?;
    if !matches!(support(&version), Support::Resident { .. }) || version.trim() != spec.sdk_version
    {
        return None;
    }
    let sdk = Sdk {
        root: spec.sdk_root.clone(),
        version: parsed,
    };
    if !probe_can_answer(spec, records, libraries) {
        return None;
    }
    let (tree, pinned, walked) = restore(spec, &spec.roots, libraries);
    // The archive is written while the mode is decided.
    let mode = std::thread::scope(|scope| {
        if let Some(mark) = &tree.mark {
            scope.spawn(|| {
                crate::archive::save(
                    &crate::archive::path(&spec.roots, spec.packages.as_deref()),
                    &tree.snapshot,
                    &tree.plan,
                    mark,
                );
            });
        }
        // The nested options files off the restored tree, not a second
        // walk: a divergence could only name a mode no daemon served — a
        // miss.
        let nested =
            crate::sidecar::admit::nested_in(&tree.snapshot, &spec.roots, &tree.plan.links);
        crate::sidecar::Sidecar::new(crate::sidecar::allowed(spec)).predicted_tag_with(
            &spec.roots,
            &sdk,
            nested,
        )
    });
    let dir = spec.dir();
    let mode = match mode {
        Ok(mode) => mode,
        Err(crate::sidecar::NoTag::Unpinned) => {
            std::fs::create_dir_all(&dir).ok()?;
            Files::of(&dir).event(UNPINNED_PROBE);
            return None;
        }
        Err(crate::sidecar::NoTag::Main) => return None,
    };
    std::fs::create_dir_all(&dir).ok()?;
    let files = Files::of(&dir);
    let mut facts = None;
    let probed = Probe {
        spec,
        files: &files,
        roots: &spec.roots,
        mode: &mode,
        records,
        libraries,
        renderer,
        facts: &mut facts,
        capture: false,
        echo: false,
    }
    .run(tree, &pinned, walked, aims, face);
    if let Some((base, kept)) = facts.as_mut() {
        kept.save(&crate::libcache::root(), base);
    }
    probed.wire
}

/// Whether a cold probe of `spec` can answer: an answered-turn record
/// lies under its cache ([`any_record`], with records on) or a load of its
/// roots is filed ([`filed`], with the library cache on). With neither,
/// the client leaves the walk to the daemon: the archive it would write
/// saves the daemon about what its own walk costs.
fn probe_can_answer(spec: &Spec, records: bool, libraries: bool) -> bool {
    (records && any_record(&spec.cache_dir())) || (libraries && filed(spec))
}

/// Whether any answered-turn record lies under `cache`.
fn any_record(cache: &Path) -> bool {
    std::fs::read_dir(cache.join(RECORDS_DIR)).is_ok_and(|mut entries| {
        entries.any(|entry| {
            entry.is_ok_and(|entry| entry.file_name().to_string_lossy().ends_with(RECORD_SUFFIX))
        })
    })
}

/// Whether a load of `spec`'s roots is filed where a lookup may hit: a
/// pack of its shape, beside the facts of its base
/// ([`Probe::library_probe`] misses without either).
fn filed(spec: &Spec) -> bool {
    let root = crate::libcache::root();
    crate::libcache::base(&spec.roots).is_some_and(|base| {
        let shape = crate::libcache::workspace::shape(&base, &spec.roots, spec.packages.as_deref());
        crate::libcache::Pack::exists(&root, &shape)
            && crate::libcache::workspace::Kept::exists(&root, &base, &shape)
    })
}

/// Loads the tree `snapshot` holds under `spec`'s legs, through the facts
/// table `facts` keeps for the tree's base.
fn load_workspace(
    spec: &Spec,
    roots: &[PathBuf],
    snapshot: &crate::snapshot::Snapshot,
    pinned: &Pinned,
    facts: &mut Option<(PathBuf, crate::libcache::workspace::Kept)>,
) -> Result<crate::libcache::workspace::Workspace, crate::libcache::Uncacheable> {
    let base = crate::libcache::base(roots)
        .ok_or_else(|| crate::libcache::Uncacheable::new("no roots"))?;
    let sdk_home = spec.sdk_home();
    let inputs = crate::libcache::workspace::Inputs {
        base: &base,
        roots,
        packages: spec.packages.as_deref(),
        sdk_root: &spec.sdk_root,
        sdk_version: &spec.sdk_version,
        sdk_home: &sdk_home,
        pinned,
    };
    if facts.as_ref().is_none_or(|(kept, _)| *kept != base) {
        *facts = Some((base.clone(), crate::libcache::workspace::Kept::default()));
    }
    let (_, kept) = facts.as_mut().expect("kept above");
    kept.load(&crate::libcache::root(), &inputs, snapshot, &|bug| {
        Files::of(&spec.dir()).event(bug);
    })
}

/// [`crate::libcache::workspace::Kept::learn`] of the tree `snapshot`
/// holds, as [`load_workspace`] would load it.
fn learn_workspace(
    spec: &Spec,
    roots: &[PathBuf],
    snapshot: &crate::snapshot::Snapshot,
    pinned: &Pinned,
    facts: &mut Option<(PathBuf, crate::libcache::workspace::Kept)>,
) {
    let Some(base) = crate::libcache::base(roots) else {
        return;
    };
    let sdk_home = spec.sdk_home();
    let inputs = crate::libcache::workspace::Inputs {
        base: &base,
        roots,
        packages: spec.packages.as_deref(),
        sdk_root: &spec.sdk_root,
        sdk_version: &spec.sdk_version,
        sdk_home: &sdk_home,
        pinned,
    };
    if facts.as_ref().is_none_or(|(kept, _)| *kept != base) {
        *facts = Some((base.clone(), crate::libcache::workspace::Kept::default()));
    }
    let (_, kept) = facts.as_mut().expect("kept above");
    kept.learn(&crate::libcache::root(), &inputs, snapshot);
}

/// What the live persist keys its elision on: the tree's every path and
/// identity under the mode the rows are served in.
/// The live server's entries after a served render, written beside the
/// next ask ([`Host::persist_beside`]): the error map's rows as the
/// settle left them, the capture's load, and the tree and mark a sync
/// barrier proved held from the capture's check up to the reply.
struct Persist {
    spec: Spec,
    roots: Vec<PathBuf>,
    files: Files,
    plan: crate::snapshot::WalkPlan,
    snapshot: crate::snapshot::Snapshot,
    captured: crate::libcache::workspace::Workspace,
    /// The capture's [`live_digest`].
    digest: [u8; 32],
    mode: Vec<u8>,
    rows: Vec<crate::server::CachedFile>,
    mark: Option<crate::archive::Mark>,
}

impl Persist {
    /// Holds the tree as it stood at the reply to the capture's load and
    /// keys — the pinned inputs re-stat'ed, the load derived from the
    /// capture's ([`crate::libcache::workspace::Workspace::derive`];
    /// one that does not derive moved) — writes the entries, then the
    /// freshness archive. The digest when the entries were written.
    fn run(self) -> Option<[u8; 32]> {
        let held = self.reload();
        let written = match held {
            Ok(workspace) => {
                match crate::libcache::persist(
                    &crate::libcache::root(),
                    &workspace,
                    &self.mode,
                    self.rows,
                ) {
                    Ok(written) => {
                        self.files.event(&format!(
                            "dartq analyze: library cache saved ({written} new of {} entries)",
                            workspace.libraries().len() + 1
                        ));
                        Some(self.digest)
                    }
                    Err(why) => {
                        self.files.event(&format!(
                            "dartq analyze: library cache not saved ({})",
                            why.0
                        ));
                        None
                    }
                }
            }
            Err(why) => {
                self.files
                    .event(&format!("dartq analyze: library cache not saved ({why})"));
                None
            }
        };
        if let Some(mark) = &self.mark {
            crate::archive::save(
                &crate::archive::path(&self.roots, self.spec.packages.as_deref()),
                &self.snapshot,
                &self.plan,
                mark,
            );
        }
        written
    }

    /// [`Host::reload`] off the daemon's facts: a load derived from the
    /// capture's, held to its proof and keys.
    fn reload(&self) -> Result<crate::libcache::workspace::Workspace, String> {
        let moved = || "the tree moved during the analysis".to_owned();
        let base = crate::libcache::base(&self.roots).ok_or_else(moved)?;
        let pinned = pinned_of(&self.spec, &self.snapshot);
        let sdk_home = self.spec.sdk_home();
        let inputs = crate::libcache::workspace::Inputs {
            base: &base,
            roots: &self.roots,
            packages: self.spec.packages.as_deref(),
            sdk_root: &self.spec.sdk_root,
            sdk_version: &self.spec.sdk_version,
            sdk_home: &sdk_home,
            pinned: &pinned,
        };
        let reloaded = self
            .captured
            .derive_again(&inputs, &self.snapshot)
            .ok_or_else(moved)?;
        if reloaded.proof != self.captured.proof {
            return Err(moved());
        }
        let same = reloaded.env() == self.captured.env()
            && reloaded.inputs_key() == self.captured.inputs_key()
            && reloaded
                .libraries()
                .iter()
                .map(|library| library.key)
                .eq(self.captured.libraries().iter().map(|library| library.key));
        if !same {
            return Err("the keys moved during the analysis".into());
        }
        Ok(reloaded)
    }
}

/// The live server's capture ([`Host::live_capture`]): the thread loading
/// the tree the check answered, with the digest it was started for and
/// its early answer's gate.
struct Capturing {
    digest: [u8; 32],
    /// The freshness serial of the snapshot the capture loads.
    serial: u64,
    early: std::sync::Arc<Early>,
    handle: Option<std::thread::JoinHandle<Captured>>,
}

/// What the cold capture's persist hands back ([`Host::join_cold`]): the
/// facts table it borrowed, and the mark the tree held still to (`None`
/// when the history no longer proves it).
struct ColdPersisted {
    facts: Option<(PathBuf, crate::libcache::workspace::Kept)>,
    mark: Option<crate::archive::Mark>,
}

/// What a capture thread hands back: the loaded tree and the facts table
/// it took along.
type Captured = (
    Result<crate::libcache::workspace::Workspace, crate::libcache::Uncacheable>,
    Option<(PathBuf, crate::libcache::workspace::Kept)>,
);

impl Capturing {
    /// Closes the gate and waits for the thread.
    fn join(mut self) -> ([u8; 32], u64, Captured) {
        self.early.close();
        let handle = self.handle.take().expect("joined once");
        let captured = handle.join().expect("the capture thread does not panic");
        (self.digest, self.serial, captured)
    }
}

impl Drop for Capturing {
    /// A capture dropped unjoined still releases its thread, which may
    /// wait for the gate.
    fn drop(&mut self) {
        self.early.close();
    }
}

/// The early answer of an edit: the capture thread, once its load is in,
/// looks the tree up in the library cache and answers the client on a
/// hit, ahead of the settle. The ask opens the gate when its settle is
/// the server absorbing the edit in place, and closes it once the server
/// and the plugin host settled (or the settle failed); the thread writes
/// to the client only while the gate is open, under the gate's lock, so
/// the client gets one answer: the thread's, or the ask's own.
#[derive(Default)]
struct Early {
    gate: parking_lot::Mutex<Gate>,
    moved: parking_lot::Condvar,
}

#[derive(Default)]
enum Gate {
    #[default]
    Pending,
    Open(Box<Ticket>),
    /// The thread took the ticket and probes.
    Probing,
    Done(Ahead),
    Closed,
}

/// What an open gate hands the thread: the client and what to render.
struct Ticket {
    client: UnixStream,
    aims: Vec<crate::Aim>,
    face: Option<Face>,
    /// The plugin mode tag the settled answer is served under.
    mode: Vec<u8>,
    renderer: FaceRenderer,
    /// The metrics line ahead of the answer, when the ask carried the
    /// flag: the legs as the gate opened.
    legs: Option<crate::face::Legs>,
    asked: Instant,
}

/// The early answer's outcome, for the ask's events log.
enum Ahead {
    Answered(Box<Answered>),
    Missed(String),
    /// The settle returned before the thread had looked the tree up.
    Late,
}

/// An early answer the client got: the wire, how many milliseconds
/// after its ask, and the mode, aims and face it was looked up and
/// rendered under.
struct Answered {
    wire: crate::server::Wire,
    ms: u64,
    mode: Vec<u8>,
    aims: Vec<crate::Aim>,
    face: Option<Face>,
}

impl Early {
    fn open(&self, ticket: Ticket) {
        let mut gate = self.gate.lock();
        if matches!(*gate, Gate::Pending) {
            *gate = Gate::Open(Box::new(ticket));
            self.moved.notify_all();
        }
    }

    /// Waits until the ask decided; whether it opened the gate.
    fn opened(&self) -> bool {
        let mut gate = self.gate.lock();
        self.moved
            .wait_while(&mut gate, |gate| matches!(gate, Gate::Pending));
        matches!(*gate, Gate::Open(_))
    }

    /// Closes the gate (waiting out an answer being written) and returns
    /// what the thread did while it was open.
    fn close(&self) -> Option<Ahead> {
        let mut gate = self.gate.lock();
        let was = std::mem::replace(&mut *gate, Gate::Closed);
        self.moved.notify_all();
        match was {
            Gate::Done(ahead) => Some(ahead),
            Gate::Open(_) | Gate::Probing => Some(Ahead::Late),
            Gate::Pending | Gate::Closed => None,
        }
    }

    /// The thread's half over its loaded `workspace` (or why the tree
    /// does not load): probe `pack` (the pack `filed` names, read beside
    /// the load) or the store, render a hit, and answer the client if the
    /// gate is still open.
    fn answer(
        &self,
        workspace: Result<&crate::libcache::workspace::Workspace, &str>,
        pack: Option<std::sync::Arc<crate::libcache::Pack>>,
        filed: Option<&(PathBuf, crate::libcache::Hash)>,
    ) {
        let ticket = {
            let mut gate = self.gate.lock();
            self.moved
                .wait_while(&mut gate, |gate| matches!(gate, Gate::Pending));
            match std::mem::replace(&mut *gate, Gate::Probing) {
                Gate::Open(ticket) => ticket,
                other => {
                    *gate = other;
                    return;
                }
            }
        };
        let found = workspace.map(|workspace| match (pack, filed) {
            (Some(pack), Some((base, shape)))
                if *base == workspace.base && *shape == workspace.shape =>
            {
                crate::libcache::probe_pack(Some(pack), workspace, &ticket.mode)
            }
            _ => crate::libcache::probe(&crate::libcache::root(), workspace, &ticket.mode),
        });
        let outcome = match found {
            Err(why) => Err(format!("the tree does not load: {why}")),
            Ok(crate::libcache::Probe::Miss(why)) => Err(why),
            Ok(crate::libcache::Probe::Hit(files)) => crate::server::render_cached(
                files,
                &ticket.aims,
                ticket.face.as_ref(),
                ticket.renderer,
            )
            .ok_or_else(|| "an aim the cached tree does not serve".to_owned()),
        };
        let mut gate = self.gate.lock();
        if !matches!(*gate, Gate::Probing) {
            return;
        }
        *gate = Gate::Done(match outcome {
            Ok((wire, (files, diagnostics))) => {
                let ms = u64::try_from(ticket.asked.elapsed().as_millis()).unwrap_or(u64::MAX);
                if let Some(mut legs) = ticket.legs {
                    legs.files = files;
                    legs.diagnostics = diagnostics;
                    legs.total_ms = ms;
                    send_reply(&ticket.client, Reply::Answer(Answer::Metrics(legs)));
                }
                send_reply(&ticket.client, Reply::Wire(wire.clone()));
                // The ask's own later frames (notes of a restart, the
                // settled answer) can no longer reach the client.
                let _ = ticket.client.shutdown(std::net::Shutdown::Write);
                Ahead::Answered(Box::new(Answered {
                    wire,
                    ms,
                    mode: ticket.mode,
                    aims: ticket.aims,
                    face: ticket.face,
                }))
            }
            Err(why) => Ahead::Missed(why),
        });
    }
}

/// How the settled answer compares with the early one the client got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settled {
    Matched,
    /// The answers differ over a tree that held still since the check:
    /// the early answer's entries are wrong.
    Differed,
    /// The answers differ, but the tree moved since the check (why): the
    /// server may have read a newer edit than the capture's keys hold —
    /// no verdict on the entries.
    Moved(&'static str),
    NoAnswer,
}

impl Settled {
    /// The verdict; `moved` names why the tree is not provably the one
    /// the check answered ([`crate::watch::Freshness::quiet`]), asked
    /// only of answers that differ.
    fn of(
        early: &crate::server::Wire,
        settled: &Reply,
        moved: impl FnOnce() -> Option<&'static str>,
    ) -> Self {
        match settled {
            Reply::Wire(wire) if wire.pieces() == early.pieces() => Self::Matched,
            Reply::Wire(_) => moved().map_or(Self::Differed, Self::Moved),
            Reply::Answer(_) => Self::NoAnswer,
        }
    }

    fn text(self) -> String {
        match self {
            Self::Matched => "the settled answer matched".into(),
            Self::Differed => "the settled answer differed".into(),
            Self::Moved(why) => {
                format!("the settled answer differed, inconclusive: the tree moved ({why})")
            }
            Self::NoAnswer => "the settle did not answer".into(),
        }
    }
}

/// How two answers' bytes differ, for the events log: their sizes and
/// the first difference, in the rendered bytes unless only the header
/// differs, with some context on each side (escaped: one log line).
fn answer_diff(early: (&[u8], &[u8]), settled: (&[u8], &[u8])) -> String {
    let (part, a, b) = if early.1 == settled.1 {
        ("header", early.0, settled.0)
    } else {
        ("answer", early.1, settled.1)
    };
    let at = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let from = at.saturating_sub(60);
    let window = |bytes: &[u8]| {
        let to = bytes.len().min(at + 240);
        String::from_utf8_lossy(&bytes[from.min(to)..to]).into_owned()
    };
    format!(
        "{} bytes early, {} settled; the {part} first differs at byte {at}: early {:?}, settled {:?}",
        early.0.len() + early.1.len(),
        settled.0.len() + settled.1.len(),
        window(a),
        window(b),
    )
}

/// The event of a probe skipped for a plugin host whose rows its tag
/// does not pin ([`crate::sidecar::NoTag::Unpinned`]).
const UNPINNED_PROBE: &str = "dartq analyze: answer record and library cache skipped (the plugin host reads inputs it cannot record)";

/// The event of a settle whose plugin host's rows its tag does not pin
/// ([`crate::sidecar::Sidecar::replayable`]): nothing is written.
const UNPINNED: &str =
    "dartq analyze: library cache not saved (the plugin host reads inputs it cannot record)";

/// The digest of every walked path with its identity, under `mode`: the
/// tree and mode a live persist wrote. One update over every entry's
/// legs, hashed on every core.
fn live_digest(snapshot: &crate::snapshot::Snapshot, mode: &[u8]) -> [u8; 32] {
    let mut legs = Vec::with_capacity(snapshot.len() * 128);
    crate::put(&mut legs, mode);
    for (path, stat) in snapshot.entries() {
        crate::put(&mut legs, path.as_os_str().as_encoded_bytes());
        for leg in stat.identity() {
            legs.extend_from_slice(&leg.to_le_bytes());
        }
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update_rayon(&legs);
    *hasher.finalize().as_bytes()
}

/// The events-log line of a cold probe's tree restore.
fn tree_line(tree: &crate::archive::Restored, pinned: &Pinned, took: Duration) -> String {
    match &tree.how {
        crate::archive::How::Replayed { paths } => format!(
            "dartq analyze: tree restored from its event history ({} paths named; {} pinned files; {} ms)",
            paths.len(),
            pinned.len(),
            took.as_millis()
        ),
        crate::archive::How::Walked(why) => format!(
            "dartq analyze: tree walked ({why}; {} pinned files; {} ms)",
            pinned.len(),
            took.as_millis()
        ),
    }
}

/// The record family's codec version.
const RECORD_VERSION: u32 = 2;
/// The cache dir's subdir holding the record family.
const RECORDS_DIR: &str = "answers";
/// The final-path suffix; temps carry `.answer.tmp-<pid>-<seq>`.
const RECORD_SUFFIX: &str = ".answer";
/// The record family's byte cap, per cache dir (#4273's budget
/// amendment): the wire caps one served face at 1 GiB
/// ([`crate::client::MAX_FACE_BYTES`]) and the largest measured
/// whole-repo envelope is 215.9 MB, so 2 GiB holds the biggest legal
/// record beside a working set of smaller shapes — while staying inside
/// the disk discipline's own figures (an idle cache cap of 8 GiB across
/// worktrees). The startup sweep LRU-caps the family here, oldest
/// last-persist (mtime) first.
const RECORDS_CAP: u64 = 2 << 30;
/// How far the sweep reads into a record to judge it dead: the header
/// line is two small numbers and a digest, always inside this bound — a
/// file whose first line runs past it is a foreign format, dead for this
/// binary.
const RECORD_PREFIX_LEN: usize = 128;
/// How long a `.answer.tmp-*` must age before the sweep reclaims it —
/// an in-flight writer's temp is never touched (#4273's grace).
const RECORD_SWEEP_GRACE: Duration = Duration::from_secs(3600);
/// The temp-file counter of [`write_record`]'s sibling temps.
static RECORD_TMP_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The record's first line: the codec version, the digest of the stamp
/// set it was rendered under, and the payload length the frame's rest
/// must add up to — `header\npayload`, whole-file write and read, the
/// payload never parsed on serve.
#[derive(Serialize, Deserialize)]
struct RecordHeader {
    v: u32,
    /// The stamp set's digest ([`stamps_digest`]), hex.
    stamps: String,
    /// The payload's byte length — the exact wire bytes served.
    bytes: u64,
}

/// Why a probe fell through to today's path. Every miss is the
/// accelerator's silence: nothing changes, the ask just pays what it
/// always paid.
#[derive(Debug)]
enum RecordMiss {
    /// No readable record under the key (absent counts).
    NoRecord,
    /// A record this codec cannot serve (torn, foreign, or the frame's
    /// lengths do not add up) — dead weight, unlinked under the
    /// concurrent-writer guard.
    Decode,
    /// The tree moved: the walked stamp set is not the record's.
    Stamps,
}

impl RecordMiss {
    fn as_str(&self) -> &'static str {
        match self {
            Self::NoRecord => "no-record",
            Self::Decode => "decode",
            Self::Stamps => "stamps",
        }
    }
}

/// The record family's key: the daemon-key discipline
/// ([`crate::Spec::dir`]'s) over the answer's own legs — the SDK (root
/// and version), the served root set (sorted, so a pooled set spelled in
/// a different join order is the same answer), the package-config
/// override, the canonical aims spelling, the face tag, and the running
/// binary's stamp. A record can only ever answer an ask whose every leg
/// it was rendered under: an SDK swap, a root-set change, another aims
/// or face shape, or a rebuilt dartq all key away from it.
fn record_key(
    spec: &Spec,
    roots: &[PathBuf],
    aims: &[crate::Aim],
    face: Option<&Face>,
    mode: &[u8],
) -> [u8; 16] {
    let mut hasher = blake3::Hasher::new();
    crate::add(&mut hasher, spec.sdk_root.as_os_str().as_encoded_bytes());
    crate::add(&mut hasher, spec.sdk_version.as_bytes());
    let mut sorted: Vec<&Path> = roots.iter().map(std::convert::AsRef::as_ref).collect();
    sorted.sort_unstable();
    for root in sorted {
        crate::add(&mut hasher, root.as_os_str().as_encoded_bytes());
    }
    crate::add(
        &mut hasher,
        spec.packages
            .as_deref()
            .map_or(&[][..], |p| p.as_os_str().as_encoded_bytes()),
    );
    crate::add(&mut hasher, &crate::server::aims_key(aims));
    let face_tag = face.map_or(crate::server::REPORT_FACE.to_vec(), |face| {
        serde_json::to_vec(face).expect("a face serializes")
    });
    crate::add(&mut hasher, &face_tag);
    crate::add(&mut hasher, crate::binary_identity().as_bytes());
    // The plugin mode that rendered it: a sidecar answer and a
    // main-server-plugins answer never stand in for each other, and a
    // sidecar answer is pinned to its host's build inputs.
    crate::add(&mut hasher, mode);
    let mut key = [0u8; 16];
    key.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    key
}

/// The record file of `key` under the cache dir's answers family.
fn record_path(cache: &Path, key: &[u8; 16]) -> PathBuf {
    cache
        .join(RECORDS_DIR)
        .join(format!("{}{RECORD_SUFFIX}", hex::encode(key)))
}

/// Writes one record atomically: a unique sibling temp, then a
/// same-filesystem rename over the destination — a torn write leaves
/// the previous record (or nothing), never a half frame the probe
/// would trust. The header line derives from the lengths it is handed,
/// so the frame always adds up by construction. The payload ships as
/// two runs (`head` then `body`, the wire's own pieces): the frame's
/// payload region is their concatenation — byte-identical to the old
/// single-buffer write, without ever stitching a 200 MB-class body
/// behind its small header.
fn write_record(
    path: &Path,
    stamps: &StampsDigest,
    head: &[u8],
    body: &[u8],
) -> std::io::Result<()> {
    use std::io::Write as _;
    std::fs::create_dir_all(path.parent().expect("the answers dir path"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("record");
    let tmp = path.with_file_name(format!(
        "{name}.tmp-{}-{}",
        std::process::id(),
        RECORD_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let written = std::fs::File::create(&tmp).and_then(|mut file| {
        let header = serde_json::to_vec(&RecordHeader {
            v: RECORD_VERSION,
            stamps: hex::encode(stamps),
            bytes: (head.len() + body.len()) as u64,
        })
        .expect("the header serializes");
        file.write_all(&header)
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.write_all(head))
            .and_then(|()| file.write_all(body))
    });
    let renamed = written.and_then(|()| std::fs::rename(&tmp, path));
    if renamed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    renamed
}

/// Probes the record at `path` for an ask whose walked stamp set digests
/// to `stamps`: the frame must decode, its length must add up, and the
/// record's digest must be the walked one — then the payload is the
/// served wire line, exactly the bytes the render shipped. A decode miss
/// unlinks the dead record under the concurrent-writer guard (fresh
/// bytes a racing writer renamed in between the read and the unlink are
/// spared); a stamps miss keeps it — the tree moved, and a revert brings
/// the record's stamps back (the persist a fresh render then writes
/// supersedes it either way).
///
/// The read is payload-scoped: the header line is small and validates
/// first; only a stamps hit pays the payload's own byte range, straight
/// into its final buffer — a stamps miss (every tree move) never touches
/// the 200 MB-class payload, and a hit never materializes the frame
/// around it.
fn probe_record(path: &Path, stamps: &StampsDigest) -> Result<Arc<[u8]>, RecordMiss> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let file = std::fs::File::open(path).map_err(|_| RecordMiss::NoRecord)?;
    let mut reader = BufReader::new(file);
    // The decode-miss guard judges the whole frame: on any decode miss
    // the same open descriptor re-reads it — the fd pins the inode the
    // probe read, so a rename landing fresh bytes mid-probe cannot
    // alias the judged bytes onto the new record.
    let decode = |reader: &mut BufReader<std::fs::File>| {
        let _ = reader.seek(SeekFrom::Start(0));
        let mut frame = Vec::new();
        if reader.read_to_end(&mut frame).is_ok() {
            decode_miss(path, &frame);
        }
        RecordMiss::Decode
    };
    // The header line is two small numbers and a digest — bounded by the
    // same prefix the sweep judges by; a first line past it is a foreign
    // frame, dead for this codec.
    let mut head = Vec::with_capacity(RECORD_PREFIX_LEN + 1);
    if (&mut reader)
        .take((RECORD_PREFIX_LEN + 1) as u64)
        .read_until(b'\n', &mut head)
        .is_err()
        || head.last() != Some(&b'\n')
    {
        return Err(decode(&mut reader));
    }
    let header: RecordHeader =
        serde_json::from_slice(&head[..head.len() - 1]).map_err(|_| decode(&mut reader))?;
    let mut recorded = [0u8; 32];
    if header.v != RECORD_VERSION || hex::decode_to_slice(&header.stamps, &mut recorded).is_err() {
        return Err(decode(&mut reader));
    }
    // The frame's length must add up to the file's size before any
    // payload-sized allocation: `head\npayload` whole.
    let payload_len = usize::try_from(header.bytes).map_err(|_| decode(&mut reader))?;
    let expected = (head.len() as u64)
        .checked_add(header.bytes)
        .ok_or_else(|| decode(&mut reader))?;
    let end = reader
        .seek(SeekFrom::End(0))
        .map_err(|_| decode(&mut reader))?;
    if end != expected {
        return Err(decode(&mut reader));
    }
    if recorded != *stamps {
        return Err(RecordMiss::Stamps);
    }
    let _ = reader.seek(SeekFrom::Start(head.len() as u64));
    let mut payload = vec![0u8; payload_len];
    if reader.read_exact(&mut payload).is_err() {
        return Err(decode(&mut reader));
    }
    Ok(payload.into())
}

/// The decode miss's verdict: the judged frame is dead weight — unlink
/// it under the concurrent-writer guard and say why.
fn decode_miss(path: &Path, frame: &[u8]) -> RecordMiss {
    remove_record_if(path, frame);
    RecordMiss::Decode
}

/// Removes the record at `path` only if its bytes still equal `judged`
/// — the miss-path unlink's concurrent-writer guard (#4273's): a writer
/// whose atomic rename landed fresh bytes between the probe's read and
/// this unlink keeps its record, and fresh content can never byte-equal
/// the stale bytes the probe judged.
fn remove_record_if(path: &Path, judged: &[u8]) {
    if std::fs::read(path).is_ok_and(|current| current == judged) {
        let _ = std::fs::remove_file(path);
    }
}

/// The record family's budget pass (#4273's posture, at daemon start —
/// never inside an ask): dead records reclaim outright — a frame whose
/// header this codec cannot read or whose lengths do not add up (torn,
/// foreign, or a future codec — dead weight for this binary, whose own
/// keys fork away from a foreign generation anyway); `.answer.tmp-*`
/// debris reclaims past [`RECORD_SWEEP_GRACE`]; the survivors LRU-cap
/// at [`RECORDS_CAP`], oldest last-persist (mtime) first with a
/// path-ascending tie-break for determinism. Best-effort throughout:
/// any I/O failure skips its file, and a record this pass misses stays
/// for the next daemon start.
fn sweep_records(cache: &Path) {
    sweep_records_with(cache, RECORDS_CAP);
}

/// [`sweep_records`]'s core over an explicit cap — the budget the tests
/// squeeze.
fn sweep_records_with(cache: &Path, cap: u64) {
    let Ok(files) = std::fs::read_dir(cache.join(RECORDS_DIR)) else {
        return;
    };
    let mut live: Vec<(u64, u64, PathBuf)> = Vec::new();
    for file in files.flatten() {
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = file.file_name().into_string().ok() else {
            continue;
        };
        let path = file.path();
        if name.contains(".answer.tmp-") {
            let aged = meta
                .modified()
                .ok()
                .and_then(|mtime| mtime.elapsed().ok())
                .is_some_and(|age| age >= RECORD_SWEEP_GRACE);
            if aged {
                let _ = std::fs::remove_file(&path);
            }
        } else if name.ends_with(RECORD_SUFFIX) {
            if record_dead(&path, meta.len()) {
                let _ = std::fs::remove_file(&path);
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |span| span.as_secs());
            live.push((mtime, meta.len(), path));
        }
    }
    let mut total: u64 = live.iter().map(|&(_, size, _)| size).sum();
    if total <= cap {
        return;
    }
    live.sort_unstable();
    for (_, size, path) in live {
        if total <= cap {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
        }
    }
}

/// Whether the record at `path` is provably dead for this binary: a
/// first line past the prefix bound, a header this codec cannot parse,
/// a foreign version, or a frame whose lengths do not add up to the
/// file's size (a torn or truncated write the rename discipline cannot
/// produce on the final path — a foreign writer's). A file unreadable
/// right now is not provably dead and stays for the next pass.
fn record_dead(path: &Path, len: u64) -> bool {
    use std::io::Read as _;
    let Ok(prefix) = std::fs::File::open(path) else {
        return false;
    };
    let mut head = Vec::with_capacity(RECORD_PREFIX_LEN);
    if prefix
        .take(RECORD_PREFIX_LEN as u64)
        .read_to_end(&mut head)
        .is_err()
    {
        return false;
    }
    let Some(one) = head.iter().position(|b| *b == b'\n') else {
        return true;
    };
    let Ok(header) = serde_json::from_slice::<RecordHeader>(&head[..one]) else {
        return true;
    };
    header.v != RECORD_VERSION
        || hex::decode_to_slice(&header.stamps, &mut [0u8; 32]).is_err()
        || len != (one as u64).saturating_add(1).saturating_add(header.bytes)
}

/// The env kill switch of the record family.
const RECORDS_ENV: &str = "DARTQ_ANSWER_RECORD";

/// Resolves the record family's switch, once per daemon start: the env
/// (`DARTQ_ANSWER_RECORD=0` off, `=1` on) over the governing
/// dartq.yaml's `analyzer.official.answer_records: false` (project file
/// over the user-level global, the config tiering's own precedence),
/// defaulting on. An unparseable override fails open to the tier below
/// — the posture of every knob here.
fn records_enabled(roots: &[PathBuf]) -> bool {
    let env = std::env::var(RECORDS_ENV).ok();
    let (global, project) = crate::official_yaml::tier_texts(roots);
    records_enabled_with(env.as_deref(), global.as_deref(), project.as_deref())
}

/// [`records_enabled`]'s testable core: the env string and the two yaml
/// bodies as read.
fn records_enabled_with(env: Option<&str>, global: Option<&str>, project: Option<&str>) -> bool {
    match env.map(str::trim) {
        Some("0") => return false,
        Some("1") => return true,
        _ => {}
    }
    crate::official_yaml::official_bool(global, project, crate::official_yaml::ANSWER_RECORDS)
        .unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A restored tree answers what lies below the roots it was taken
    /// over — the nested options file the walk would find — and nothing
    /// for other roots, which walk.
    #[test]
    fn a_restored_tree_tells_what_lies_below_its_own_roots_only() {
        let dir = tempfile::tempdir().expect("tree");
        let base = dir.path().canonicalize().expect("canonical");
        let app = base.join("app");
        std::fs::create_dir_all(app.join("tool/lib")).expect("mkdir");
        std::fs::write(app.join("pubspec.yaml"), "name: app\n").expect("pubspec");
        std::fs::write(app.join("tool/analysis_options.yaml"), "").expect("options");
        std::fs::write(app.join("tool/lib/a.dart"), "var a;\n").expect("source");
        let roots = vec![app.clone()];
        let tree = crate::archive::restore(
            &base.join("tree.bin"),
            &roots,
            None,
            &base.join("sdk"),
            false,
        );
        let nested = restored_nested(&tree, &roots).expect("the tree covers its roots");
        assert_eq!(nested, crate::sidecar::admit::nested_options(&roots));
        assert_eq!(nested.options, vec![app.join("tool/analysis_options.yaml")]);
        assert!(restored_nested(&tree, &[app.join("tool")]).is_none());
        assert!(restored_nested(&tree, &[app.clone(), base.join("other")]).is_none());
    }

    /// [`stamps_digest`] of a stamp set spelled out.
    fn digest_of(stamps: &Stamps) -> StampsDigest {
        stamps_digest(
            stamps
                .iter()
                .map(|(path, a, b, c, d, e, f)| (path.as_path(), [*a, *b, *c, *d, *e, *f])),
        )
    }

    /// The IDE's answer after the daemon's last one cuts its idle window;
    /// one before it, or none, leaves the window as configured.
    #[test]
    fn an_ide_answer_shortens_the_idle_window() {
        let last = SystemTime::now();
        let window = Duration::from_mins(30);
        assert_eq!(ide_window(window, None, last), window);
        let before = last - Duration::from_secs(1);
        assert_eq!(ide_window(window, Some(before), last), window);
        let after = last + Duration::from_secs(1);
        assert_eq!(ide_window(window, Some(after), last), IDE_IDLE);
        let short = Duration::from_mins(2);
        assert_eq!(ide_window(short, Some(after), last), short, "never longer");
    }

    /// The serve loop's window reads the marker a client touched: none
    /// leaves the window, one touched after the daemon's last answer cuts
    /// it.
    #[test]
    fn the_idle_window_reads_the_ide_marker() {
        let dir = tempfile::tempdir().expect("daemon dir");
        let files = Files::of(dir.path());
        let window = Duration::from_mins(30);
        let last = SystemTime::now() - Duration::from_secs(5);
        assert_eq!(marked_window(&files, window, last), window);
        std::fs::write(&files.ide_answered, b"").expect("marker");
        assert_eq!(marked_window(&files, window, last), IDE_IDLE);
        let later = SystemTime::now() + Duration::from_secs(5);
        assert_eq!(
            marked_window(&files, window, later),
            window,
            "the daemon answered since"
        );
    }

    /// An ask whose job slot was refused leaves its diff undelivered: the
    /// next ask's check, diffing from the serial that ask left, is no
    /// missed diff, and delivers the union of both — every file once.
    #[test]
    fn an_undelivered_diff_reaches_the_next_ask() {
        let path = |name: &str| PathBuf::from(format!("/w/lib/{name}.dart"));
        let earlier = Diff {
            changed: vec![path("a"), path("b")],
            moved: vec![path("gone")],
            ..Diff::default()
        };
        // The refused ask checked serial 4 into 5; the server holds 4.
        let undelivered = (earlier, 5, vec![PathBuf::from("/w")]);
        assert_eq!(held_serial(Some(4), Some(&undelivered)), Some(5));
        assert_eq!(held_serial(Some(4), None), Some(4), "nothing pending");
        assert_eq!(held_serial(None, None), None);
        let mut next = Diff {
            changed: vec![path("b"), path("c")],
            inputs: true,
            rebuild: true,
            ..Diff::default()
        };
        next.absorb(undelivered.0);
        assert_eq!(next.changed, [path("a"), path("b"), path("c")]);
        assert_eq!(next.moved, [path("gone")]);
        assert!(next.inputs && next.rebuild);
    }

    /// An undelivered diff taken over other roots reaches the next ask
    /// only for the paths the two root sets agree on: a path under a
    /// root that left is the roots assignment's (`Behind::diff`), and so
    /// is the flag only it raised.
    #[test]
    fn an_undelivered_diff_keeps_the_paths_of_roots_both_sets_hold() {
        let (then, now) = (
            vec![PathBuf::from("/w/a"), PathBuf::from("/w/b")],
            vec![PathBuf::from("/w/a")],
        );
        let mut earlier = Diff {
            changed: vec![PathBuf::from("/w/a/x.dart"), PathBuf::from("/w/b/y.dart")],
            moved: vec![PathBuf::from("/w/b/gone.dart")],
            rebuild: true,
            input_paths: vec![PathBuf::from("/w/b/pubspec.yaml")],
            inputs: true,
            ..Diff::default()
        };
        earlier.retain(|path| under(&then, path) == under(&now, path));
        assert_eq!(earlier.changed, [PathBuf::from("/w/a/x.dart")]);
        assert!(earlier.moved.is_empty() && earlier.input_paths.is_empty());
        assert!(!earlier.inputs && !earlier.rebuild);
        // A flag no path raised stands.
        let mut diverged = Diff {
            rebuild: true,
            inputs: true,
            ..Diff::default()
        };
        diverged.retain(|_| false);
        assert!(diverged.inputs && diverged.rebuild);
    }

    /// The pooled admission: joins fill the capacity, evict
    /// least-recently-used cold non-primary roots (the founding root never
    /// leaves), and a join that cannot fit without dropping the primary
    /// is refused — the caller's own daemon posture.
    #[test]
    fn admit_fills_evicts_lru_and_refuses_past_the_primary() {
        // A base an hour ahead keeps every `now - age` representable on a
        // freshly booted host.
        let now = Instant::now() + Duration::from_secs(3600);
        let at = |seconds: u64| now.checked_sub(Duration::from_secs(seconds)).unwrap();
        let roots = |names: &[&str]| {
            names
                .iter()
                .map(|name| PathBuf::from(format!("/w/{name}")))
                .collect::<Vec<_>>()
        };
        let mut active: Vec<(PathBuf, Instant)> = vec![
            (PathBuf::from("/w/primary"), at(1500)),
            (PathBuf::from("/w/a"), at(1200)),
            (PathBuf::from("/w/b"), at(900)),
        ];
        // Under the cap: plain join, nothing evicted.
        assert_eq!(
            admit(&mut active, &roots(&["c"]), 4, POOL_HOT, now).expect("admitted"),
            Vec::<PathBuf>::new()
        );
        assert_eq!(active.len(), 4);
        // At the cap: the LRU cold non-primary (/w/a, quiet 20 min) goes.
        let evicted = admit(&mut active, &roots(&["d"]), 4, POOL_HOT, now).expect("admitted");
        assert_eq!(evicted, roots(&["a"]));
        let served: Vec<&Path> = active.iter().map(|(root, _)| root.as_path()).collect();
        assert_eq!(served.len(), 4);
        assert!(served.contains(&Path::new("/w/d")));
        assert!(!served.contains(&Path::new("/w/a")));
        // The primary never leaves: two joins on a 2-cap pool refuse —
        // dropping the primary is not a join, it is another daemon.
        let mut small: Vec<(PathBuf, Instant)> = vec![(PathBuf::from("/w/primary"), at(1500))];
        assert_eq!(
            admit(&mut small, &roots(&["/w/x", "/w/y"]), 2, POOL_HOT, now),
            None,
            "refused, active untouched"
        );
        assert_eq!(small.len(), 1);
    }

    /// The pool thrash guard: roots asked within [`POOL_HOT`] are never
    /// evicted. A hot set at the capacity refuses the join and leaves the
    /// served set exactly as it was; a cold root still makes room, and
    /// only the cold one goes.
    #[test]
    fn a_served_folder_above_a_folder_aim_its_walk_skips_refuses_the_join() {
        let dir = tempfile::tempdir().expect("tmp");
        let root = dir.path().canonicalize().expect("canonical");
        for (rel, text) in [
            ("pubspec.yaml", "name: x\n"),
            (
                "analysis_options.yaml",
                "analyzer:\n  exclude:\n    - lib/gen/**\n",
            ),
            ("lib/a.dart", ""),
            ("lib/gen/g.dart", ""),
            ("lib/.dot/sub/d.dart", ""),
            (".hidden/h.dart", ""),
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        }
        let ask = |aim: &str| Ask {
            roots: vec![root.join(aim)],
            aims: vec![crate::Aim::Dir(root.join(aim))],
            face: None,
            metrics: false,
            no_queue: false,
        };
        let served = [root.clone()];
        for aim in [".hidden", "lib/.dot", "lib/.dot/sub", "lib/gen"] {
            assert_eq!(nested_root(&ask(aim), &served), Some(root.clone()), "{aim}");
        }
        assert_eq!(nested_root(&ask("lib"), &served), None);
    }

    #[test]
    fn a_hot_set_refuses_the_join_and_stays_served() {
        let now = Instant::now() + Duration::from_secs(3600);
        let at = |seconds: u64| now.checked_sub(Duration::from_secs(seconds)).unwrap();
        let hot: Vec<(PathBuf, Instant)> = vec![
            (PathBuf::from("/w/primary"), at(30)),
            (PathBuf::from("/w/a"), at(10)),
            (PathBuf::from("/w/b"), at(240)),
        ];
        let mut active = hot.clone();
        assert_eq!(
            admit(&mut active, &[PathBuf::from("/w/c")], 3, POOL_HOT, now),
            None,
            "every non-primary root is hot: refused"
        );
        assert_eq!(active, hot, "the served set is untouched");

        // /w/b goes cold (quiet past the window): it alone makes room.
        active[2].1 = at(POOL_HOT.as_secs() + 1);
        let evicted =
            admit(&mut active, &[PathBuf::from("/w/c")], 3, POOL_HOT, now).expect("admitted");
        assert_eq!(evicted, vec![PathBuf::from("/w/b")]);
        let served: Vec<&Path> = active.iter().map(|(root, _)| root.as_path()).collect();
        assert_eq!(
            served,
            [
                Path::new("/w/primary"),
                Path::new("/w/a"),
                Path::new("/w/c")
            ]
        );

        // Two joiners need two places; one cold root cannot give both.
        let mut mixed: Vec<(PathBuf, Instant)> = vec![
            (PathBuf::from("/w/primary"), at(30)),
            (PathBuf::from("/w/cold"), at(POOL_HOT.as_secs() * 2)),
            (PathBuf::from("/w/hot"), at(5)),
        ];
        let before = mixed.clone();
        assert_eq!(
            admit(
                &mut mixed,
                &[PathBuf::from("/w/x"), PathBuf::from("/w/y")],
                3,
                POOL_HOT,
                now
            ),
            None
        );
        assert_eq!(mixed, before, "a refused join evicts nothing");
    }

    /// Sibling worktrees share one peak key: the main worktree (a `.git`
    /// dir) and a linked worktree (a `.git` file whose git dir names the
    /// common dir through `commondir`) key the same root — and the same
    /// subdirectory root — identically. A submodule's git dir is its own
    /// common dir, and roots of two repos have no shared key.
    #[test]
    fn sibling_worktrees_share_the_repo_key() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let main = tmp.path().join("main");
        let linked = tmp.path().join("w1");
        let gitdir = main.join(".git").join("worktrees").join("w1");
        std::fs::create_dir_all(&gitdir).expect("worktree git dir");
        std::fs::write(gitdir.join("commondir"), "../..\n").expect("commondir");
        std::fs::create_dir_all(&linked).expect("linked worktree");
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .expect("linked .git");
        let common = main.join(".git").canonicalize().expect("common dir");
        let key = |roots: &[PathBuf]| repo_key(roots);
        assert_eq!(
            key(std::slice::from_ref(&main)),
            Some(format!("{}:", common.display())),
            "the main worktree's top"
        );
        assert_eq!(
            key(std::slice::from_ref(&linked)),
            key(std::slice::from_ref(&main)),
            "a linked sibling"
        );
        let sub = Path::new("pkgs").join("a");
        assert_eq!(
            key(&[linked.join(&sub)]),
            Some(format!("{}:{}", common.display(), sub.display())),
            "a subdirectory root keys by its path below the top"
        );
        assert_eq!(key(&[main.join(&sub)]), key(&[linked.join(&sub)]));

        let module = main.join(".git").join("modules").join("m");
        std::fs::create_dir_all(&module).expect("module git dir");
        let submodule = main.join("m");
        std::fs::create_dir_all(&submodule).expect("submodule");
        std::fs::write(
            submodule.join(".git"),
            format!("gitdir: {}\n", module.display()),
        )
        .expect("submodule .git");
        assert_ne!(
            key(&[submodule]),
            key(std::slice::from_ref(&main)),
            "its own common dir"
        );

        let other = tmp.path().join("other");
        std::fs::create_dir_all(other.join(".git")).expect("other repo");
        assert_eq!(key(&[main, other]), None, "two repos share no key");
    }

    /// An incremental edit's settle never yields to the growth brake —
    /// the #4249 exemption: each edit settles in place, never restarts
    /// into a whole-root re-analysis. The cold/whole-root samples keep
    /// the brake through [`sample`].
    #[test]
    fn an_incremental_settle_never_yields_to_the_growth_brake() {
        assert!(!incremental_settle_yields());
    }

    /// The cold freshness skip's whole policy: it fires only while no
    /// server lives AND the priming baseline is still out — the cold
    /// first ask, or a later ask while the server is down and the
    /// background walk still runs. A live server always pays the check
    /// (its diff drives the incremental overlay push), and an installed
    /// baseline always pays it even server-less (a rebuild decision
    /// observes the diff).
    #[test]
    fn the_freshness_skip_fires_only_on_the_cold_unprimed_ask() {
        assert!(
            cold_freshness_skip(false, false),
            "no server, no baseline: the cold first ask, and any later\
             \nask while the server is down and the prime still runs"
        );
        assert!(
            !cold_freshness_skip(true, false),
            "a live server observes the diff — always checked"
        );
        assert!(
            !cold_freshness_skip(true, true),
            "the steady state: checked"
        );
        assert!(
            !cold_freshness_skip(false, true),
            "no server but a baseline: a rebuild decision observes it"
        );
    }

    /// A pool join's held tree hands the server exactly the changes it
    /// missed: an edit under a root it keeps — a nested root's included —
    /// and none of the files a joined root brings or an evicted one
    /// takes, which the roots assignment reads or drops.
    #[test]
    fn a_join_delivers_the_edits_under_the_roots_it_keeps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = std::fs::canonicalize(dir.path()).expect("canonical");
        let (app, peer) = (base.join("app"), base.join("peer"));
        for root in [&app, &peer] {
            std::fs::create_dir_all(root.join("lib")).expect("dirs");
            std::fs::write(root.join("pubspec.yaml"), "name: w\n").expect("pubspec");
            std::fs::write(root.join("lib/a.dart"), "var a = 1;").expect("a");
        }
        let sdk = Path::new("/sdk");
        let take = |roots: &[PathBuf]| crate::snapshot::Snapshot::take(roots, None, sdk);
        let held = Behind {
            snapshot: take(std::slice::from_ref(&app)),
            roots: vec![app.clone()],
        };
        std::fs::write(app.join("lib/a.dart"), "var a = 'edited';").expect("edit");
        std::fs::write(peer.join("lib/b.dart"), "var b = 1;").expect("peer file");

        let nested = vec![app.clone(), app.join("lib")];
        let diff = held.diff(&take(&nested), &nested);
        assert_eq!(
            diff.changed,
            vec![app.join("lib/a.dart")],
            "the nested join"
        );
        assert!(!diff.rebuild, "nothing appeared under the kept root");

        let pooled = vec![app.clone(), peer.clone()];
        let diff = held.diff(&take(&pooled), &pooled);
        assert_eq!(diff.changed, vec![app.join("lib/a.dart")], "a peer join");
        assert!(!diff.rebuild, "the peer's files are the roots assignment's");

        let held = Behind {
            snapshot: take(&pooled),
            roots: pooled,
        };
        std::fs::write(app.join("lib/a.dart"), "var a = 'again';").expect("edit");
        let alone = vec![app.clone()];
        let diff = held.diff(&take(&alone), &alone);
        assert_eq!(diff.changed, vec![app.join("lib/a.dart")], "an eviction");
        assert!(
            !diff.rebuild,
            "the evicted root's files vanish from no root"
        );
    }

    /// The bookkeeping elision's decision: an identical (peak, source)
    /// figure is elided — the peaks file already holds those bytes —
    /// while a moved peak, a moved source size, or nothing yet persisted
    /// (first record, or forgotten after the growth brake's floor
    /// record) always lands.
    #[test]
    fn quiet_turns_elide_the_peak_record_and_changes_land() {
        assert!(
            !peak_persist_moved(Some((7, Some(3))), 7, Some(3)),
            "the quiet turn: the identical figure is already on disk"
        );
        assert!(
            peak_persist_moved(Some((7, Some(3))), 8, Some(3)),
            "a moved peak records"
        );
        assert!(
            peak_persist_moved(Some((7, Some(3))), 7, Some(4)),
            "a moved source size records"
        );
        assert!(
            peak_persist_moved(Some((7, Some(3))), 7, None),
            "a vanished source size records"
        );
        assert!(
            peak_persist_moved(None, 7, Some(3)),
            "the first record lands"
        );
        assert!(
            peak_persist_moved(None, 7, None),
            "the post-yield forgotten memory lands the next completion"
        );
    }

    /// A daemon's socket identity follows the file, not the path: the same
    /// path recreated after a wipe is a different socket.
    #[test]
    fn a_recreated_socket_path_is_another_socket() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("s.sock");
        let first = UnixListener::bind(&path).expect("bind");
        let bound = Inode::of(&path).expect("bound");
        assert_eq!(Inode::of(&path), Some(bound));
        std::fs::remove_file(&path).expect("wipe");
        assert_eq!(Inode::of(&path), None);
        let second = UnixListener::bind(&path).expect("rebind");
        assert_ne!(Inode::of(&path), Some(bound));
        drop((first, second));
    }

    /// A face over the wire's announced-length cap answers `None` — the
    /// caller's `NotServed`, never the panic the old `expect` produced.
    /// An honest in-cap payload still renders header + length.
    #[test]
    fn the_face_header_refuses_over_cap_and_writes_in_cap() {
        let meta = crate::face::FaceMeta::default();
        let over = usize::try_from(crate::client::MAX_FACE_BYTES).expect("cap fits usize") + 1;
        assert_eq!(face_header(&meta, over), None);
        assert_eq!(face_header(&meta, usize::MAX), None, "u32 overflow");
        let line = face_header(&meta, 42).expect("in-cap header");
        let text = std::str::from_utf8(&line).expect("utf8");
        assert!(text.contains("\"bytes\":42"), "{text}");
        assert!(line.ends_with(b"\n"));
    }

    /// The cold-start transient the debounce exists for: timeouts
    /// cluster at cold-start tails (the wait bound still sits at its
    /// pre-cold value while the stream is saturated), so even two in a
    /// row — cold's request, then the first warm one — never note and
    /// the streak stays flat; a lone counted shape afterwards is still
    /// only the first.
    #[test]
    fn one_transient_degraded_check_never_notes() {
        // Cold's request: one timed-out confirmation under the load.
        assert_eq!(
            degradation_note(0, Some(WalkReason::CookieTimeout), false),
            (0, None),
            "a timed-out confirmation never counts"
        );
        // The first warm run right after: another timeout — the
        // spanning shape the old note false-alarmed on.
        assert_eq!(
            degradation_note(0, Some(WalkReason::CookieTimeout), false),
            (0, None),
            "two in a row still never note"
        );
        // A journal answer resets nothing that grew, and a later lone
        // counted shape is again only the first.
        assert_eq!(degradation_note(0, None, false), (0, None));
        assert_eq!(
            degradation_note(0, Some(WalkReason::StreamLost), false),
            (1, None)
        );
    }

    /// Every counted shape repeats, so the second consecutive check
    /// notes with its own reason text; the first never does.
    #[test]
    fn two_consecutive_degraded_checks_note_the_reason() {
        let shapes = [
            (
                WalkReason::CookieBlocked,
                "its sync files cannot be written",
            ),
            (WalkReason::StreamLost, "its event stream lost events"),
            (WalkReason::Unarmed, "its watcher is unavailable"),
        ];
        for (reason, why) in shapes {
            assert_eq!(
                degradation_note(0, Some(reason), false),
                (1, None),
                "the first {reason:?} stays silent"
            );
            assert_eq!(
                degradation_note(1, Some(reason), false),
                (2, Some(why)),
                "the second {reason:?} speaks"
            );
        }
    }

    /// Journal answers, timed-out confirmations, and by-design walks
    /// (`First`, `Rebase`) never count — they are evidence against
    /// persistence, so an interrupted streak starts over.
    #[test]
    fn journal_and_by_design_answers_reset_the_streak() {
        assert_eq!(
            degradation_note(1, None, false),
            (0, None),
            "a journal answer"
        );
        assert_eq!(
            degradation_note(1, Some(WalkReason::CookieTimeout), false),
            (0, None),
            "a timed-out confirmation"
        );
        assert_eq!(
            degradation_note(1, Some(WalkReason::First), false),
            (0, None),
            "the covering walk"
        );
        assert_eq!(
            degradation_note(1, Some(WalkReason::Rebase), false),
            (0, None),
            "a pool rebase"
        );
    }

    /// Once fired, the note never repeats — whatever the checks answer
    /// afterwards, the daemon stays silent for its life.
    #[test]
    fn a_fired_note_never_repeats() {
        assert_eq!(
            degradation_note(2, Some(WalkReason::Unarmed), true),
            (2, None),
            "degraded checks after the note are silent"
        );
        assert_eq!(
            degradation_note(0, Some(WalkReason::CookieBlocked), true),
            (0, None)
        );
    }

    /// The adoption arm's validation matrix: warm off leaves the ordinary
    /// start path alone (`None`); warm on with no standby is a miss; a
    /// standby whose SDK facts went stale is killed, never adopted; a
    /// current standby is.
    #[test]
    fn standby_admit_decides_the_adoption_arm() {
        assert_eq!(standby_admit(false, false, false), None, "warm off");
        assert_eq!(standby_admit(false, true, true), None);
        assert_eq!(
            standby_admit(true, false, true),
            Some(Adopt::Miss),
            "no standby to adopt"
        );
        assert_eq!(
            standby_admit(true, true, false),
            Some(Adopt::StaleSdk),
            "the SDK moved under the standby"
        );
        assert_eq!(
            standby_admit(true, true, true),
            Some(Adopt::Adopt),
            "a current standby"
        );
    }

    /// The warm posture's resolution tiers, oldest spec first: a spec
    /// from before the knobs existed resolves warm-off (the 0.1.23
    /// default) with the default TTL, the spec's own values come next,
    /// the env overrides win (the A/B arm), and a garbage override fails
    /// open to the tier below.
    #[test]
    fn warm_config_resolves_env_over_spec_over_default() {
        let spec = |warm: u32, ttl: u32| Spec {
            sdk_root: PathBuf::from("/sdk"),
            sdk_version: "3.13.7".to_owned(),
            roots: vec![PathBuf::from("/w/a")],
            packages: None,
            budget: 0,
            idle_secs: 60,
            max_percent: 90,
            max_concurrent: 0,
            pool: true,
            max_roots: 3,
            warm,
            warm_ttl_secs: ttl,
            plugin_sidecar: None,
            context: None,
        };
        assert_eq!(
            warm_config_with(&spec(0, 0), None, None),
            (false, Duration::from_mins(15)),
            "an old spec behaves as the default: warm off, 900 s"
        );
        assert_eq!(
            warm_config_with(&spec(1, 60), None, None),
            (true, Duration::from_secs(60)),
            "the spec's opt-in carries its TTL"
        );
        assert_eq!(
            warm_config_with(&spec(0, 0), Some("0"), None),
            (false, Duration::from_mins(15)),
            "the env's off arm"
        );
        assert_eq!(
            warm_config_with(&spec(0, 0), Some("1"), None),
            (true, Duration::from_mins(15)),
            "the env's on arm is the config-less opt-in"
        );
        assert_eq!(
            warm_config_with(&spec(1, 900), Some("1"), Some("300")),
            (true, Duration::from_secs(300)),
            "the env wins over the spec"
        );
        assert_eq!(
            warm_config_with(&spec(0, 0), Some("not-a-number"), Some("")),
            (false, Duration::from_mins(15)),
            "a garbage override fails open to the default"
        );
        assert_eq!(
            warm_config_with(&spec(0, 1), None, Some("0")),
            (false, Duration::from_secs(1)),
            "the TTL floors at one second"
        );
    }

    /// The standby's lease is memory-only: no job slot (it never blocks a
    /// per-run analysis under `max_concurrent`, even at 1), a small
    /// fixed booking, and a releasable that names this daemon — the
    /// ledger's cheapest victim.
    #[test]
    fn the_standby_lease_is_slotless_memory_only_and_releasable() {
        let request = standby_request(
            "warm standby 3.13.7".to_owned(),
            PathBuf::from("/d/busy.lock"),
        );
        assert!(!request.slot, "no job slot");
        assert_eq!(request.cap, 0);
        assert_eq!(request.bytes, STANDBY_LEASE);
        assert!(request.sized, "a deliberate booking, not a guess");
        assert!(request.bytes < dartq_toolchain::ledger::DEFAULT_LEASE);
        let release = request.release.expect("releasable while idle");
        assert_eq!(release.pid, std::process::id());
        assert_eq!(release.busy, Path::new("/d/busy.lock"));
        assert_eq!(request.face, dartq_toolchain::ledger::Face::AnalysisServer);
    }

    /// The idle tiering transition: warm on with a servable SDK and no
    /// standby yet enters Tier 2; a live standby (its TTL expiring) is
    /// Tier 3's exit, and warm off or a `PerRun` SDK never tier.
    #[test]
    fn tier_two_needs_warm_a_servable_sdk_and_no_standby_yet() {
        assert!(enters_tier2(true, false, true), "the Tier-2 entry");
        assert!(
            !enters_tier2(true, true, true),
            "Tier 3: the standby's own expiry"
        );
        assert!(!enters_tier2(false, false, true), "warm off exits as ever");
        assert!(
            !enters_tier2(true, false, false),
            "a PerRun SDK never tiers"
        );
    }

    // ------------------------------------------------------------------
    // #4278: the answered-turn record family.
    // ------------------------------------------------------------------

    /// The fixture spec of the record tests.
    fn record_spec(sdk_version: &str, roots: &[&str], packages: Option<&str>) -> Spec {
        Spec {
            sdk_root: PathBuf::from("/sdks/a"),
            sdk_version: sdk_version.to_owned(),
            roots: roots.iter().map(PathBuf::from).collect(),
            packages: packages.map(PathBuf::from),
            budget: 0,
            idle_secs: 60,
            max_percent: 90,
            max_concurrent: 0,
            pool: false,
            max_roots: 3,
            warm: 0,
            warm_ttl_secs: 0,
            plugin_sidecar: None,
            context: None,
        }
    }

    /// The record key folds every leg an answer was rendered under: the
    /// SDK, the served root set (order-free — a pooled set spelled in a
    /// different join order is the same answer), and the package
    /// override; the shape legs (aims, face) are pinned by the next
    /// test. The binary stamp leg is the one process constant a test
    /// cannot vary; the daemon-key discipline it copies is `Spec::dir`'s
    /// own, pinned by that module's tests.
    #[test]
    fn the_record_key_folds_every_serving_leg() {
        let lon = Face {
            format: crate::face::FaceFormat::Lon,
            root: None,
        };
        let dir = crate::Aim::Dir(PathBuf::from("/w/a"));
        let key = |version: &str,
                   roots: &[&str],
                   packages: Option<&str>,
                   aims: &[crate::Aim],
                   face: Option<&Face>| {
            let spec = record_spec(version, roots, packages);
            let roots: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
            record_key(&spec, &roots, aims, face, b"main")
        };
        let base = key(
            "3.13.7",
            &["/w/a"],
            None,
            std::slice::from_ref(&dir),
            Some(&lon),
        );
        assert_eq!(
            base,
            key(
                "3.13.7",
                &["/w/a"],
                None,
                std::slice::from_ref(&dir),
                Some(&lon),
            ),
            "the same legs key the same record"
        );
        // The root set is order-free but set-sensitive: a pool's join
        // order is not a new answer, a joined root is (the set_roots
        // gate — a record never crosses a root-set change).
        assert_eq!(
            key(
                "3.13.7",
                &["/w/b", "/w/a"],
                None,
                std::slice::from_ref(&dir),
                Some(&lon),
            ),
            key(
                "3.13.7",
                &["/w/a", "/w/b"],
                None,
                std::slice::from_ref(&dir),
                Some(&lon),
            ),
            "the same set in another order is the same answer"
        );
        assert_ne!(
            base,
            key(
                "3.13.7",
                &["/w/a", "/w/b"],
                None,
                std::slice::from_ref(&dir),
                Some(&lon),
            ),
            "a joined root is another answer's key"
        );
        // Every other leg separates too.
        assert_ne!(
            base,
            key(
                "3.14.0",
                &["/w/a"],
                None,
                std::slice::from_ref(&dir),
                Some(&lon)
            ),
            "an SDK swap"
        );
        assert_ne!(
            base,
            key(
                "3.13.7",
                &["/w/a"],
                Some("/w/a/.dart_tool/package_config.json"),
                std::slice::from_ref(&dir),
                Some(&lon)
            ),
            "a package-config override"
        );
        // The plugin mode: a sidecar answer is never a main-server one,
        // and one host key's answer is never another's.
        let spec = record_spec("3.13.7", &["/w/a"], None);
        let roots = [PathBuf::from("/w/a")];
        let aims = std::slice::from_ref(&dir);
        let sidecar = record_key(&spec, &roots, aims, Some(&lon), b"sidecar:k1");
        assert_ne!(base, sidecar, "the sidecar mode");
        assert_ne!(
            sidecar,
            record_key(&spec, &roots, aims, Some(&lon), b"sidecar:k2"),
            "another host key"
        );
    }

    /// The key's shape legs: another aims shape, another face (and the
    /// compat report face), and the aims spelling's canonicalization —
    /// order and duplicates of one coverage are the same answer.
    #[test]
    fn the_record_key_separates_shapes_and_canonicalizes_aims() {
        let lon = Face {
            format: crate::face::FaceFormat::Lon,
            root: None,
        };
        let json = Face {
            format: crate::face::FaceFormat::Json,
            root: None,
        };
        let dir = crate::Aim::Dir(PathBuf::from("/w/a"));
        let file = crate::Aim::File(PathBuf::from("/w/a/lib/a.dart"));
        let key = |aims: &[crate::Aim], face: Option<&Face>| {
            let spec = record_spec("3.13.7", &["/w/a"], None);
            let roots: Vec<PathBuf> = vec![PathBuf::from("/w/a")];
            record_key(&spec, &roots, aims, face, b"main")
        };
        let base = key(std::slice::from_ref(&dir), Some(&lon));
        assert_ne!(
            base,
            key(std::slice::from_ref(&file), Some(&lon)),
            "another aims shape"
        );
        assert_ne!(
            base,
            key(std::slice::from_ref(&dir), Some(&json)),
            "another face"
        );
        assert_ne!(
            base,
            key(std::slice::from_ref(&dir), None),
            "the compat report face"
        );
        // The aims spelling is canonical: order and duplicates of one
        // coverage are the same answer.
        assert_eq!(
            key(&[dir.clone(), file.clone()], Some(&lon)),
            key(&[file, dir], Some(&lon)),
            "canonical aims spelling"
        );
    }

    /// The record codec: a written frame serves its payload whole and
    /// unparsed on a stamp-set hit; a stamps miss keeps the record (a
    /// revert brings its stamps back); a decode miss — torn, foreign,
    /// or lengths that do not add up — unlinks the dead weight; an
    /// absent record is the quiet no-record miss.
    #[test]
    fn a_record_round_trips_and_its_misses_are_typed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = record_path(dir.path(), &[7; 16]);
        let stamps: Stamps = vec![
            (PathBuf::from("/w/a/lib/a.dart"), 6, 7, 8, 9, 0, 0),
            (PathBuf::from("/w/a/pubspec.yaml"), 10, 11, 12, 13, 0, 0),
        ];
        let digest = digest_of(&stamps);
        let line = write_record(&path, &digest, b"wire", b"");
        assert!(line.is_ok(), "{line:?}");

        let hit = probe_record(&path, &digest).expect("the identical set hits");
        assert_eq!(&*hit, b"wire", "the payload ships verbatim");

        let moved: Stamps = stamps
            .iter()
            .map(|(path, ..)| (path.clone(), 99, 99, 99, 99, 99, 99))
            .collect();
        assert!(matches!(
            probe_record(&path, &digest_of(&moved)),
            Err(RecordMiss::Stamps)
        ));
        assert!(path.is_file(), "a stamps miss keeps the record");
        assert!(probe_record(&path, &digest).is_ok(), "and it hits again");
        let mut reordered = stamps.clone();
        reordered.reverse();
        assert!(
            matches!(
                probe_record(&path, &digest_of(&reordered)),
                Err(RecordMiss::Stamps)
            ),
            "the digest pins the order"
        );

        // Torn: the frame's lengths no longer add up.
        let frame = std::fs::read(&path).expect("frame");
        std::fs::write(&path, &frame[..frame.len() - 1]).expect("torn");
        assert!(matches!(
            probe_record(&path, &digest),
            Err(RecordMiss::Decode)
        ));
        assert!(!path.exists(), "a decode miss unlinks the dead record");

        // Foreign: a future codec's record is dead weight for this one.
        write_record(&path, &digest, b"wire", b"").expect("rewrite");
        let mut frame = std::fs::read(&path).expect("frame");
        let v = frame
            .iter()
            .position(|b| *b == b':')
            .expect("the version colon");
        frame[v + 1] = b'9'; // the header's version digit
        std::fs::write(&path, &frame).expect("foreign");
        assert!(matches!(
            probe_record(&path, &digest),
            Err(RecordMiss::Decode)
        ));
        assert!(!path.exists(), "the foreign record reclaims");

        // Absent — and a directory that does not even exist yet.
        assert!(matches!(
            probe_record(&path, &digest),
            Err(RecordMiss::NoRecord)
        ));
    }

    /// The `.answer` frame's exact bytes for a tiny fixture: header line
    /// (with the stamps digest), payload — pinned before/after the
    /// payload-scoped probe and the two-run write so the on-disk format
    /// cannot drift.
    #[test]
    fn the_answer_frame_bytes_are_pinned() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = record_path(dir.path(), &[3; 16]);
        let stamps: Stamps = vec![(PathBuf::from("/w/a.dart"), 1, 2, 3, 4, 0, 0)];
        let digest = digest_of(&stamps);
        let mut legs = Vec::new();
        legs.extend_from_slice(&9u64.to_le_bytes());
        legs.extend_from_slice(b"/w/a.dart");
        for leg in [1u64, 2, 3, 4, 0, 0] {
            legs.extend_from_slice(&leg.to_le_bytes());
        }
        assert_eq!(digest, *blake3::hash(&legs).as_bytes(), "the digest's legs");
        write_record(&path, &digest, b"head-", b"body").expect("write");
        let frame = std::fs::read(&path).expect("frame");
        let mut expected =
            format!(r#"{{"v":2,"stamps":"{}","bytes":9}}"#, hex::encode(digest)).into_bytes();
        assert!(
            expected.len() < RECORD_PREFIX_LEN,
            "inside the sweep's prefix"
        );
        expected.push(b'\n');
        expected.extend_from_slice(b"head-body");
        assert_eq!(frame, expected, "the frame is header/payload");
        // The two-run payload concatenates on serve: the probe returns
        // the payload region's exact bytes.
        let hit = probe_record(&path, &digest).expect("hit");
        assert_eq!(&*hit, b"head-body");
    }

    /// The payload-scoped probe's reject arms beyond the codec test's: a
    /// digest that is not one, a record of the earlier codec (its stamps
    /// line in the frame), and trailing bytes past the announced payload
    /// all decode-miss — while a stamps inequality stays the quiet
    /// `Stamps` miss that keeps the record.
    #[test]
    fn the_probe_rejects_malformed_frames_and_moved_trees() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = record_path(dir.path(), &[5; 16]);
        let stamps: Stamps = vec![(PathBuf::from("/w/a.dart"), 1, 2, 3, 4, 0, 0)];
        let digest = digest_of(&stamps);

        // A digest that is not 32 hex bytes.
        std::fs::create_dir_all(path.parent().expect("the answers dir")).expect("mkdir");
        std::fs::write(&path, b"{\"v\":2,\"stamps\":\"0f\",\"bytes\":7}\npayload")
            .expect("short digest");
        assert!(matches!(
            probe_record(&path, &digest),
            Err(RecordMiss::Decode)
        ));
        assert!(!path.exists(), "the dead frame unlinks");

        // The earlier codec: a stamps length and a stamps line.
        let line = serde_json::to_vec(&stamps).expect("stamps");
        let mut v1 = format!(r#"{{"v":1,"stamps":{},"bytes":7}}"#, line.len()).into_bytes();
        v1.push(b'\n');
        v1.extend_from_slice(&line);
        v1.extend_from_slice(b"\npayload");
        std::fs::write(&path, &v1).expect("v1");
        assert!(record_dead(&path, v1.len() as u64), "the sweep reclaims it");
        assert!(matches!(
            probe_record(&path, &digest),
            Err(RecordMiss::Decode)
        ));
        assert!(!path.exists(), "the earlier codec's frame unlinks");

        // Trailing bytes past the announced payload: the lengths no
        // longer add up to the file's size.
        write_record(&path, &digest, b"payload", b"").expect("rewrite");
        let mut trailing = std::fs::read(&path).expect("frame");
        trailing.push(b'x');
        std::fs::write(&path, &trailing).expect("trailing");
        assert!(matches!(
            probe_record(&path, &digest),
            Err(RecordMiss::Decode)
        ));
        assert!(!path.exists(), "the over-long frame unlinks");

        // A moved tree stays the quiet stamps miss: the record survives.
        write_record(&path, &digest, b"payload", b"").expect("rewrite");
        let moved: Stamps = vec![(PathBuf::from("/w/a.dart"), 9, 9, 9, 9, 0, 0)];
        assert!(matches!(
            probe_record(&path, &digest_of(&moved)),
            Err(RecordMiss::Stamps)
        ));
        assert!(path.is_file(), "a stamps miss keeps the record");
    }

    /// The vectored emit: a face wire's header and payload go out as two
    /// writes whose concatenation is byte-identical to the old
    /// single-buffer line — and the report line ships as one run.
    #[test]
    fn the_wire_emit_is_header_then_payload_byte_identical() {
        use std::io::Read as _;
        let (client, server) = UnixStream::pair().expect("socketpair");
        let head: Arc<[u8]> = Arc::from(&b"{\"Face\":{\"meta\":{},\"bytes\":7}}\n"[..]);
        let body: Arc<[u8]> = Arc::from(&b"payload"[..]);
        send_reply(
            &server,
            Reply::Wire(crate::server::Wire::Face {
                head: head.clone(),
                body: body.clone(),
            }),
        );
        drop(server);
        let mut out = Vec::new();
        (&client).read_to_end(&mut out).expect("read");
        let mut expected = head.to_vec();
        expected.extend_from_slice(&body);
        assert_eq!(out, expected, "the two runs concatenate verbatim");

        // The report line is the one-run arm: same bytes, no split.
        let (client, server) = UnixStream::pair().expect("socketpair");
        let line: Arc<[u8]> = Arc::from(&b"{\"Report\":{\"rows\":[],\"priority_errors\":0}}\n"[..]);
        send_reply(
            &server,
            Reply::Wire(crate::server::Wire::Line(line.clone())),
        );
        drop(server);
        let mut out = Vec::new();
        (&client).read_to_end(&mut out).expect("read");
        assert_eq!(out, line.to_vec(), "the line ships whole");
    }

    /// The startup budget pass (#4273's posture): dead records and aged
    /// write debris reclaim, a young temp and every live record stay,
    /// and the survivors LRU-cap at the budget — oldest last-persist
    /// (mtime) first, the fresh record last.
    #[test]
    fn the_startup_sweep_reclaims_dead_debris_and_lru_caps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let answers = dir.path().join(RECORDS_DIR);
        std::fs::create_dir_all(&answers).expect("answers dir");
        let stamps: Stamps = vec![(PathBuf::from("/w/a.dart"), 1, 2, 3, 4, 0, 0)];
        let digest = digest_of(&stamps);
        let mint = |key: u8| {
            let path = record_path(dir.path(), &[key; 16]);
            write_record(&path, &digest, &[0u8; 1024], &[]).expect("mint");
            path
        };
        let age = |path: &Path, secs: u64| {
            std::fs::File::options()
                .write(true)
                .open(path)
                .and_then(|file| {
                    file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
                })
                .expect("age");
        };

        let dead = answers.join(format!("aa{RECORD_SUFFIX}"));
        std::fs::write(&dead, b"not a record").expect("plant dead");
        let young_tmp = answers.join("bb.answer.tmp-1-1");
        std::fs::write(&young_tmp, b"half").expect("plant young tmp");
        let aged_tmp = answers.join("cc.answer.tmp-2-1");
        std::fs::write(&aged_tmp, b"half").expect("plant aged tmp");
        age(&aged_tmp, 0);
        let old = mint(1);
        age(&old, 100);
        let mid = mint(2);
        age(&mid, 200);
        let fresh = mint(3);
        // The three records are size-identical frames; a cap that holds
        // exactly two evicts the oldest last-persist clock alone.
        let one = std::fs::metadata(&old).expect("meta").len();
        let cap = one.saturating_mul(2);

        sweep_records_with(dir.path(), cap);

        assert!(!dead.exists(), "a foreign frame reclaims");
        assert!(!aged_tmp.exists(), "aged debris reclaims");
        assert!(young_tmp.is_file(), "young debris may be in flight");
        assert!(!old.exists(), "the oldest last-persist clock evicts");
        assert!(mid.is_file() && fresh.is_file(), "in-budget records stay");
        let surviving: u64 = std::fs::read_dir(&answers)
            .expect("answers dir")
            .flatten()
            .filter_map(|entry| entry.metadata().ok().map(|meta| meta.len()))
            .sum();
        assert!(
            surviving <= cap + young_tmp.metadata().expect("meta").len(),
            "the family sits at or under the budget ({surviving})"
        );
    }

    /// The kill switch's tiers: the env arm is hard in both directions,
    /// a garbage override fails open to the yaml tier, the project file
    /// beats the global, and the default is on.
    #[test]
    fn the_kill_switch_tiers_env_over_yaml_over_default() {
        let off = "analyzer:\n  official:\n    answer_records: false\n";
        let on = "analyzer:\n  official:\n    answer_records: true\n";
        assert!(records_enabled_with(None, None, None), "on by default");
        assert!(
            !records_enabled_with(Some("0"), Some(on), Some(on)),
            "env off wins"
        );
        assert!(
            records_enabled_with(Some("1"), None, Some(off)),
            "env on wins"
        );
        assert!(
            records_enabled_with(Some("garbage"), None, None),
            "a garbage env fails open to the default"
        );
        assert!(
            !records_enabled_with(None, None, Some(off)),
            "the project opts out"
        );
        assert!(
            !records_enabled_with(None, Some(off), None),
            "the global opts out"
        );
        assert!(
            !records_enabled_with(None, Some(on), Some(off)),
            "project beats global"
        );
        assert!(
            records_enabled_with(None, Some(off), Some(on)),
            "project beats global"
        );
        assert!(
            records_enabled_with(None, Some("not: [valid"), Some("also { bad")),
            "a malformed tier fails open to on"
        );
        assert!(
            records_enabled_with(None, None, Some("analyzer:\n  pool: true\n")),
            "a yaml without the knob is silent"
        );
    }

    /// The miss-path unlink's concurrent-writer guard: only the bytes a
    /// probe actually judged dead may unlink.
    #[test]
    fn the_unlink_guard_spares_replaced_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("guard.answer");
        std::fs::write(&path, b"judged").expect("plant");
        remove_record_if(&path, b"fresh bytes a writer just landed");
        assert!(path.is_file(), "replaced bytes are never unlinked");
        remove_record_if(&path, b"judged");
        assert!(!path.exists(), "the judged bytes unlink");
        remove_record_if(&dir.path().join("absent.answer"), b"x");
    }

    /// The #4243 invalidation matrix over the record's own stamp set:
    /// every tree move misses, the revert re-persists and re-hits, an
    /// add/delete pair returns to the original set (and the original
    /// record), and an inode swap with restored stat legs still misses
    /// — the dev/ino legs' whole purpose.
    #[test]
    fn the_invalidation_matrix_of_the_answer_record() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().canonicalize().expect("canonical");
        let app = base.join("app");
        std::fs::create_dir_all(app.join("lib").join("deep")).expect("mkdir");
        std::fs::create_dir_all(app.join(".dart_tool")).expect("mkdir");
        std::fs::write(app.join("lib/a.dart"), "var a;").expect("write");
        std::fs::write(app.join("lib/deep/b.dart"), "var b;").expect("write");
        std::fs::write(app.join("pubspec.yaml"), "name: app").expect("write");
        std::fs::write(
            app.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[]}"#,
        )
        .expect("write");
        let sdk = base.join("sdk");
        let roots = vec![app.clone()];
        let stamps = || crate::snapshot::Snapshot::take(&roots, None, &sdk).stamps();
        let path = record_path(dir.path(), &[9; 16]);
        let persist = |stamps: &Stamps| {
            write_record(&path, &digest_of(stamps), b"the rendered wire line", &[])
                .expect("persist");
        };
        let miss = |stamps: &Stamps| {
            matches!(
                probe_record(&path, &digest_of(stamps)),
                Err(RecordMiss::Stamps)
            )
        };

        let first = stamps();
        persist(&first);
        assert_eq!(
            probe_record(&path, &digest_of(&first)).ok().as_deref(),
            Some(&b"the rendered wire line"[..]),
            "the byte-identical re-run serves"
        );

        // Edit, revert, re-persist, re-hit: the revert itself is a
        // stat move (the mtime moved), so the miss it causes ends with
        // the fresh record the re-render persists — the next turn hits.
        std::fs::write(app.join("lib/a.dart"), "var a2;").expect("edit");
        let edited = stamps();
        assert!(miss(&edited), "an edit misses");
        std::fs::write(app.join("lib/a.dart"), "var a;").expect("revert");
        assert!(miss(&stamps()), "the revert's own mtime still misses");
        persist(&stamps());
        assert!(
            probe_record(&path, &digest_of(&stamps())).is_ok(),
            "the next turn re-hits"
        );

        // Touch-only: no content change, the mtime leg alone.
        std::fs::File::options()
            .write(true)
            .open(app.join("lib/a.dart"))
            .and_then(|file| file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(123)))
            .expect("touch");
        assert!(miss(&stamps()), "a touch-only move misses");
        persist(&stamps());

        // Nested options, pubspec, package config: the non-Dart inputs.
        std::fs::write(app.join("lib/analysis_options.yaml"), "linter:\n").expect("nested");
        assert!(miss(&stamps()), "a nested options file misses");
        std::fs::remove_file(app.join("lib/analysis_options.yaml")).expect("rm");
        persist(&stamps());
        std::fs::write(app.join("pubspec.yaml"), "name: app2").expect("pubspec");
        assert!(miss(&stamps()), "a pubspec edit misses");
        std::fs::write(app.join("pubspec.yaml"), "name: app").expect("revert");
        persist(&stamps());
        std::fs::write(
            app.join(".dart_tool/package_config.json"),
            r#"{"configVersion":2,"packages":[]}"#,
        )
        .expect("config touch");
        assert!(miss(&stamps()), "a package_config edit misses");

        // Add and delete: the add misses against the prior record, the
        // delete returns the set to the original stamps — the original
        // record answers again without any re-render.
        std::fs::write(app.join("lib/new.dart"), "var n;").expect("add");
        assert!(miss(&stamps()), "an added file misses");
        std::fs::remove_file(app.join("lib/new.dart")).expect("delete");
        assert!(
            probe_record(&path, &digest_of(&stamps())).is_ok() || {
                persist(&stamps());
                probe_record(&path, &digest_of(&stamps())).is_ok()
            },
            "the deleted add restores the original set"
        );

        // The inode swap: same bytes, the mtime restored — only the
        // identity legs see it.
        let a = app.join("lib/a.dart");
        let (_, mtime, ..) = stamps()
            .iter()
            .find(|(path, ..)| path == &a)
            .map(|(_, size, mtime, ..)| (*size, *mtime))
            .expect("stamped");
        // A hard link outside the scanned tree keeps the old inode alive,
        // so the recreate cannot reuse its number (Linux reuses freed inode
        // numbers at once; macOS did so by luck).
        std::fs::hard_link(&a, base.join("a.dart.pin")).expect("pin old inode");
        std::fs::remove_file(&a).expect("rm");
        std::fs::write(&a, "var a;").expect("recreate");
        std::fs::File::options()
            .write(true)
            .open(&a)
            .and_then(|file| file.set_modified(std::time::UNIX_EPOCH + Duration::from_nanos(mtime)))
            .expect("restore mtime");
        #[cfg(unix)]
        assert!(miss(&stamps()), "an inode swap with restored legs misses");
        #[cfg(not(unix))]
        let _ = mtime;
    }

    /// An ask line from a client that predates `no_queue` parses as a
    /// gated ask; the flag round-trips when set.
    #[test]
    fn an_ask_without_no_queue_is_gated() {
        let old = r#"{"roots":["/w/a"],"aims":[],"face":null,"metrics":false}"#;
        let ask: Ask = serde_json::from_str(old).expect("the old ask parses");
        assert!(!ask.no_queue);
        let line = serde_json::to_string(&Ask {
            no_queue: true,
            ..ask
        })
        .expect("serializes");
        let back: Ask = serde_json::from_str(&line).expect("round-trips");
        assert!(back.no_queue);
    }

    /// Names the report of [`slot_holder_probe`].
    const HOLDER_ENV: &str = "DARTQ_TEST_DAEMON_HOLDER";
    /// Names the holder's release file in the checker child of
    /// [`a_no_queue_ask_skips_the_gate_and_the_next_ask_queues`].
    const CHECKER_ENV: &str = "DARTQ_TEST_DAEMON_CHECKER";

    /// Another job holding the ledger's only slot, in a process of its
    /// own (a slot holder's own requests nest): a no-op unless
    /// [`HOLDER_ENV`] names its report. It holds the slot until the
    /// report's `.release` sibling appears.
    #[test]
    fn slot_holder_probe() {
        use dartq_toolchain::ledger::{self, Face, Request};

        let Some(report) = std::env::var_os(HOLDER_ENV).map(PathBuf::from) else {
            return;
        };
        let request = Request {
            face: Face::Test,
            label: "other job".into(),
            bytes: 1 << 20,
            pid: None,
            release: None,
            slot: true,
            cap: 1,
            sized: true,
            peak_key: None,
            source_bytes: None,
        };
        let lease = ledger::acquire(
            request,
            1 << 20,
            90,
            Instant::now() + Duration::from_secs(10),
            |_| {},
        )
        .expect("admitted")
        .expect("a ledger");
        std::fs::write(&report, "").expect("report");
        let release = report.with_extension("release");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !release.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(lease);
    }

    /// A child test process over the private ledger and cache under
    /// `scratch`, with room to spare and no inherited job token or cap.
    fn child_test(name: &str, scratch: &Path) -> std::process::Command {
        use dartq_toolchain::ledger;

        let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([name, "--exact", "--test-threads", "1", "--nocapture"])
            .env(ledger::DIR_ENV, scratch.join("ledger"))
            .env("XDG_CACHE_HOME", scratch.join("cache"))
            .env(ledger::AVAILABLE_ENV, (1u64 << 40).to_string())
            .env(dartq_toolchain::memory::PRESSURE_ENV, "normal")
            .env_remove(ledger::TOKEN_ENV)
            .env_remove(ledger::CAP_ENV)
            .env_remove(HOLDER_ENV)
            .env_remove(CHECKER_ENV);
        command
    }

    /// A `--no-queue` ask takes neither the server-start gate nor the idle
    /// server's slot while another job holds the only slot, and books the
    /// server's memory so the next ask without the flag queues for its
    /// slot, its wait marked for `--no-queue` clients: the bypass is the
    /// ask's, never the daemon's. The checks run in a child over a
    /// private ledger, bounded: a gate the ask still waits at fails the
    /// test instead of hanging it.
    #[test]
    fn a_no_queue_ask_skips_the_gate_and_the_next_ask_queues() {
        if let Some(release) = std::env::var_os(CHECKER_ENV) {
            no_queue_checks(Path::new(&release));
            return;
        }
        let scratch = tempfile::tempdir().expect("scratch dir");
        let report = scratch.path().join("holder.out");
        let release = report.with_extension("release");
        let mut holder = child_test("daemon::tests::slot_holder_probe", scratch.path())
            .env(HOLDER_ENV, &report)
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("start the holder");
        let deadline = Instant::now() + Duration::from_secs(20);
        while !report.exists() {
            assert!(Instant::now() < deadline, "the holder never took the slot");
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut checker = child_test(
            "daemon::tests::a_no_queue_ask_skips_the_gate_and_the_next_ask_queues",
            scratch.path(),
        )
        .env(CHECKER_ENV, &release)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("start the checks");
        let deadline = Instant::now() + Duration::from_secs(60);
        while checker.try_wait().expect("poll the checks").is_none() {
            if Instant::now() >= deadline {
                let _ = checker.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let output = checker.wait_with_output().expect("the checks' output");
        let _ = std::fs::write(&release, "");
        let _ = holder.wait();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "the checks failed ({}):\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// [`a_no_queue_ask_skips_the_gate_and_the_next_ask_queues`]'s body,
    /// with the holder of the only slot freed through `release`.
    fn no_queue_checks(release: &Path) {
        let dir = tempfile::tempdir().expect("daemon dir");
        let roots = dir.path().join("app");
        std::fs::create_dir_all(&roots).expect("roots");
        let spec = Spec {
            max_concurrent: 1,
            ..record_spec("3.13.7", &[roots.to_str().expect("utf-8")], None)
        };
        let renderer: FaceRenderer = |_, _| unreachable!("nothing renders");
        let mut host = Host::new(&spec, dir.path(), Inode { dev: 0, ino: 0 }, renderer);
        let (client, _peer) = UnixStream::pair().expect("socket pair");

        host.ungated = true;
        let started = Instant::now();
        host.lease = host.lease_slot(&client).expect("no fault");
        host.run_slot(&client).expect("no fault");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a no-queue ask never waits for the slot"
        );
        let lease = host.lease.as_ref().expect("the server's memory is booked");
        assert!(!lease.holds_slot(), "a no-queue ask takes no slot");
        assert!(!host.files.gate_wait.exists());

        // The next ask carries no flag: the same idle server queues for
        // its slot until the holder leaves.
        host.ungated = false;
        let (gate_wait, release) = (host.files.gate_wait.clone(), release.to_path_buf());
        let releaser = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !gate_wait.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            let marked = gate_wait.exists();
            std::fs::write(release, "").expect("free the slot");
            marked
        });
        host.run_slot(&client)
            .expect("admitted once the holder left");
        assert!(
            releaser.join().expect("releaser"),
            "the wait is marked for no-queue clients"
        );
        assert!(host.lease.as_ref().expect("lease").holds_slot());
        assert!(
            !host.files.gate_wait.exists(),
            "the mark leaves with the wait"
        );
    }

    /// The cold arm's tree is archived under the roots it was restored
    /// for, and only while the pool still serves them: a root the pool
    /// joined since would otherwise file the old tree under the new
    /// set's key, and the next daemon over that set would replay a tree
    /// that never walked the joined root.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_cold_tree_is_archived_only_under_the_roots_it_holds() {
        let dir = tempfile::tempdir().expect("daemon dir");
        let base = std::fs::canonicalize(dir.path()).expect("canonical");
        let (w1, w2) = (base.join("w1"), base.join("w2"));
        for root in [&w1, &w2] {
            std::fs::create_dir_all(root.join("lib")).expect("lib");
            std::fs::write(root.join("lib/a.dart"), "int a = 0;\n").expect("write");
        }
        let spec = Spec {
            pool: true,
            ..record_spec("3.13.7", &[w1.to_str().expect("utf-8")], None)
        };
        let renderer: FaceRenderer = |_, _| unreachable!("nothing renders");
        let mut host = Host::new(&spec, dir.path(), Inode { dev: 0, ino: 0 }, renderer);
        let cold = || {
            let (tree, _, _) = restore(&spec, &spec.roots, true);
            assert!(tree.mark.is_some(), "a walked tree holds from a mark");
            tree
        };

        host.tree = Some(cold());
        host.tree_saved = false;
        host.active.push((w2.clone(), Instant::now()));
        let pooled = crate::archive::path(&host.roots(), None);
        host.save_tree();
        assert!(!pooled.exists(), "the old tree is filed under no new key");
        let own = crate::archive::path(&spec.roots, None);
        assert!(!own.exists(), "nor saved for roots no longer served alone");
        let tree = host.tree.as_ref().expect("the tree stays");
        assert!(tree.mark.is_none(), "its mark is dropped");

        host.active.truncate(1);
        host.tree = Some(cold());
        host.tree_saved = false;
        host.save_tree();
        assert!(own.exists(), "a tree of the served roots is saved");
        let _ = std::fs::remove_file(own);
    }

    /// With no answered-turn record under the spec's cache and no pack to
    /// look a load up in, no cold probe can answer: the client walks and
    /// archives nothing, leaving the walk to the daemon. Any record there
    /// sends it through the probe again.
    #[test]
    fn a_cold_probe_with_nothing_to_answer_from_walks_nothing() {
        let dir = tempfile::tempdir().expect("workspace");
        let base = std::fs::canonicalize(dir.path()).expect("canonical");
        let (root, sdk) = (base.join("w"), base.join("sdk"));
        std::fs::create_dir_all(root.join("lib")).expect("lib");
        std::fs::write(root.join("lib/a.dart"), "int a = 0;\n").expect("write");
        std::fs::create_dir_all(&sdk).expect("sdk");
        std::fs::write(sdk.join("version"), "3.13.7\n").expect("version");
        let spec = Spec {
            sdk_root: sdk,
            ..record_spec("3.13.7", &[root.to_str().expect("utf-8")], None)
        };
        let renderer: FaceRenderer = |_, _| unreachable!("nothing renders");
        let archive = crate::archive::path(&spec.roots, None);

        assert!(!probe_can_answer(&spec, true, true), "no record, no pack");
        assert!(answer_cold(&spec, &[], None, renderer).is_none());
        assert!(!archive.exists(), "nothing walked, nothing archived");

        let records = spec.cache_dir().join(RECORDS_DIR);
        std::fs::create_dir_all(&records).expect("records");
        std::fs::write(records.join(format!("other{RECORD_SUFFIX}")), b"").expect("record");
        assert!(
            probe_can_answer(&spec, true, false),
            "a record sends it through"
        );
        assert!(
            !probe_can_answer(&spec, false, true),
            "records off: still no pack"
        );
        assert!(answer_cold(&spec, &[], None, renderer).is_none(), "a miss");
        // The walk leaves its archive only where an event history marks
        // the tree (macOS): elsewhere the archive is never written.
        #[cfg(target_os = "macos")]
        assert!(archive.exists(), "the probe walked and archived the tree");
        let _ = std::fs::remove_file(archive);
        let _ = std::fs::remove_dir_all(spec.cache_dir());
    }

    /// A one-library tree, its loaded workspace, and a store holding its
    /// entries under the mode `mode` (one row in `lib/a.dart`).
    fn early_tree() -> (
        tempfile::TempDir,
        crate::libcache::workspace::Workspace,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("tree");
        let base = std::fs::canonicalize(dir.path()).expect("canonical");
        std::fs::create_dir_all(base.join(".git")).expect("git dir");
        for (rel, text) in [
            (
                "pkg/pubspec.yaml",
                "name: app\nenvironment:\n  sdk: ^3.5.0\n",
            ),
            (
                "pkg/.dart_tool/package_config.json",
                r#"{"configVersion":2,"packages":[{"name":"app","rootUri":"../","packageUri":"lib/","languageVersion":"3.5"}]}"#,
            ),
            ("pkg/lib/a.dart", "int a() => missing;\n"),
        ] {
            let path = base.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
            std::fs::write(path, text).expect("write");
        }
        let roots = vec![base.join("pkg")];
        let sdk = base.join("no-sdk");
        let (snapshot, _) = crate::snapshot::Snapshot::take_with_plan(&roots, None, &sdk);
        let pinned = Pinned::take(&crate::pinned::dirs(&snapshot, None, &sdk, &sdk));
        let inputs = crate::libcache::workspace::Inputs {
            base: &base,
            roots: &roots,
            packages: None,
            sdk_root: &sdk,
            sdk_version: "3.5.0",
            sdk_home: &sdk,
            pinned: &pinned,
        };
        let workspace = crate::libcache::workspace::Workspace::load(
            &inputs,
            &snapshot,
            &mut crate::libcache::workspace::Table::default(),
        )
        .expect("cacheable");
        let file = base.join("pkg/lib/a.dart");
        let row: crate::report::Row = serde_json::from_value(serde_json::json!({
            "severity": "ERROR",
            "type": "COMPILE_TIME_ERROR",
            "location": {"file": file.display().to_string(), "offset": 11, "length": 7,
                         "startLine": 1, "startColumn": 12, "endLine": 1, "endColumn": 19},
            "message": "Undefined name 'missing'.",
            "code": "undefined_identifier",
        }))
        .expect("a row");
        let store = tempfile::tempdir().expect("store");
        let map = vec![crate::server::CachedFile {
            path: file.display().to_string().into(),
            rows: vec![row],
            served: true,
        }];
        crate::libcache::persist(store.path(), &workspace, b"mode", map).expect("persist");
        (dir, workspace, store)
    }

    /// An open ticket over a fresh socket pair: the client's end and the
    /// ticket the gate opens with.
    fn early_ticket(mode: &[u8], metrics: bool) -> (UnixStream, Ticket) {
        let (client, served) = UnixStream::pair().expect("socket pair");
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .expect("timeout");
        let ticket = Ticket {
            client: served,
            aims: Vec::new(),
            face: None,
            mode: mode.to_vec(),
            renderer: |_, _| unreachable!("the report line renders no face"),
            legs: metrics.then(crate::face::Legs::default),
            asked: Instant::now(),
        };
        (client, ticket)
    }

    /// The early answer's probe over `workspace` in `store`, as the
    /// capture thread runs it.
    fn early_answer(
        early: &Early,
        workspace: &crate::libcache::workspace::Workspace,
        store: &Path,
    ) {
        let filed = (workspace.base.clone(), workspace.shape);
        let pack = crate::libcache::Pack::read_shape(store, &filed.0, &filed.1);
        assert!(pack.is_some(), "the store files the tree's pack");
        early.answer(Ok(workspace), pack, Some(&filed));
    }

    fn read_all(client: &UnixStream) -> Vec<u8> {
        use std::io::Read as _;
        let mut out = Vec::new();
        (&*client).read_to_end(&mut out).expect("read");
        out
    }

    /// A hit on an open gate answers the client — the metrics line first
    /// when asked for, then the answer the cached rows render — and ends
    /// the client's stream: whatever the ask writes after (a settle that
    /// failed, a restart's notes) never reaches it. Closing hands the
    /// ask that answer, once.
    #[test]
    fn an_open_gate_answers_a_hit_once_and_ends_the_client_stream() {
        let (_tree, workspace, store) = early_tree();
        let early = Early::default();
        let (client, ticket) = early_ticket(b"mode", true);
        let late = ticket.client.try_clone().expect("the ask's end");
        early.open(ticket);
        assert!(early.opened());
        early_answer(&early, &workspace, store.path());
        let Some(Ahead::Answered(answered)) = early.close() else {
            panic!("an answered hit");
        };
        let wire = answered.wire;
        assert!(early.close().is_none(), "the outcome is handed over once");
        // The ask's own frames after the answer: a fault, a note.
        send_reply(
            &late,
            Reply::Answer(Answer::Fault("the settle failed".into())),
        );
        note(&late, "a restart's note".into());
        drop(late);

        let out = read_all(&client);
        let text = String::from_utf8(out).expect("utf-8");
        let mut lines = text.lines();
        let metrics = lines.next().expect("the metrics line");
        assert!(
            matches!(
                serde_json::from_str::<Answer>(metrics),
                Ok(Answer::Metrics(_))
            ),
            "{metrics}"
        );
        let answer = lines.next().expect("the answer");
        assert_eq!(format!("{answer}\n").as_bytes(), wire.pieces().0);
        assert!(answer.contains("undefined_identifier"), "{answer}");
        assert!(lines.next().is_none(), "nothing after the answer");
    }

    /// A miss answers nothing and reports why; a gate closed before the
    /// probe finished, or never opened, answers nothing either — the
    /// client's stream is the ask's alone.
    #[test]
    fn a_miss_or_a_closed_gate_leaves_the_client_to_the_ask() {
        let (_tree, workspace, store) = early_tree();

        // Another mode's answer: no entry for this one.
        let early = Early::default();
        let (client, ticket) = early_ticket(b"another mode", false);
        early.open(ticket);
        early_answer(&early, &workspace, store.path());
        assert!(matches!(early.close(), Some(Ahead::Missed(_))));
        assert!(read_all(&client).is_empty());

        // A tree that does not load.
        let early = Early::default();
        let (client, ticket) = early_ticket(b"mode", false);
        early.open(ticket);
        early.answer(Err("a reason"), None, None);
        assert!(matches!(early.close(), Some(Ahead::Missed(why)) if why.contains("a reason")));
        assert!(read_all(&client).is_empty());

        // The settle returned first.
        let early = Early::default();
        let (client, ticket) = early_ticket(b"mode", false);
        early.open(ticket);
        assert!(matches!(early.close(), Some(Ahead::Late)));
        early_answer(&early, &workspace, store.path());
        assert!(early.close().is_none());
        assert!(read_all(&client).is_empty());

        // The ask never opened the gate: the thread does not wait for it,
        // and an open after the close is no answer either.
        let early = std::sync::Arc::new(Early::default());
        let waiting = {
            let early = std::sync::Arc::clone(&early);
            std::thread::spawn(move || early.opened())
        };
        std::thread::sleep(Duration::from_millis(50));
        assert!(early.close().is_none());
        assert!(!waiting.join().expect("the waiter"), "a closed gate");
        let (client, ticket) = early_ticket(b"mode", false);
        early.open(ticket);
        early_answer(&early, &workspace, store.path());
        assert!(early.close().is_none());
        assert!(read_all(&client).is_empty());
    }

    /// The gate's close waits out an answer being written: a probe that
    /// races the close either answered before it (and the close says so)
    /// or answers nothing — never both, never a frame after the close.
    #[test]
    fn a_close_racing_the_probe_sees_one_outcome() {
        let (_tree, workspace, store) = early_tree();
        let workspace = Arc::new(workspace);
        for round in 0..20 {
            let early = std::sync::Arc::new(Early::default());
            let (client, ticket) = early_ticket(b"mode", false);
            early.open(ticket);
            let prober = {
                let (early, workspace) = (Arc::clone(&early), Arc::clone(&workspace));
                let store = store.path().to_path_buf();
                std::thread::spawn(move || early_answer(&early, &workspace, &store))
            };
            std::thread::sleep(Duration::from_micros(200 * round));
            let answered = matches!(early.close(), Some(Ahead::Answered(..)));
            prober.join().expect("the prober");
            let later = matches!(early.close(), Some(Ahead::Answered(..)));
            assert!(!later, "nothing answers after the close");
            assert_eq!(!read_all(&client).is_empty(), answered, "round {round}");
        }
    }

    /// The settled answer's verdict against the early one.
    #[test]
    fn the_settled_answer_is_held_to_the_early_one() {
        let line = |text: &str| crate::server::Wire::Line(Arc::from(text.as_bytes()));
        let early = line("{\"Report\":1}\n");
        let still = || -> Option<&'static str> { None };
        let verdict = |reply: Reply| Settled::of(&early, &reply, still);
        assert_eq!(
            verdict(Reply::Wire(line("{\"Report\":1}\n"))),
            Settled::Matched
        );
        assert_eq!(
            verdict(Reply::Wire(line("{\"Report\":2}\n"))),
            Settled::Differed
        );
        assert_eq!(verdict(Reply::Answer(Answer::Yield)), Settled::NoAnswer);
        // An edit racing the settle: the answers differ over a tree that
        // moved, no verdict — and a match never asks.
        let moved = || Some("the tree moved after the analysis");
        assert_eq!(
            Settled::of(&early, &Reply::Wire(line("{\"Report\":2}\n")), moved),
            Settled::Moved("the tree moved after the analysis")
        );
        assert_eq!(
            Settled::of(&early, &Reply::Wire(line("{\"Report\":1}\n")), || {
                unreachable!("a match needs no barrier")
            }),
            Settled::Matched
        );
        assert_eq!(
            answer_diff((b"{1}\n", b"[a, b]\n"), (b"{2}\n", b"[a, c, d]\n")),
            "11 bytes early, 14 settled; the answer first differs at byte 4: \
             early \"[a, b]\\n\", settled \"[a, c, d]\\n\""
        );
        assert_eq!(
            answer_diff((b"{1}\n", b"[]\n"), (b"{2}\n", b"[]\n")),
            "7 bytes early, 7 settled; the header first differs at byte 1: \
             early \"{1}\\n\", settled \"{2}\\n\""
        );
    }
}
