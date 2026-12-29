//! The plugin sidecar: a workspace's analyzer plugins computed by a
//! dartq-hosted official `PluginServer` over the analysis roots, beside
//! a main server whose options overlay switched them off.
//!
//! Why: the main server's plugin isolate gets the pub workspace root as
//! its only context root, so the plugins resolve and lint the whole
//! workspace for any aim, with no byte store — on a 20k-library monorepo
//! a one-package `dart analyze` spends ~300 s there, against ~20 s for the
//! server's own diagnostics. The sidecar host runs the same upstream
//! `PluginServer` and the same plugin code over the roots alone, with a
//! file byte store, and stays up across file additions and deletions
//! (watch events) where the main server restarts.
//!
//! Correctness is the admission's (`admit`) and the host key's: only
//! the proven options shape runs here, a host only ever serves the
//! plugin sources it was built from (every request re-stats them,
//! `Sidecar::refresh`), and every refusal, build failure, timeout or
//! host fault runs the main server with its plugins — `dart analyze`'s
//! own path — with the reason on the `--stats` line. The host's result
//! cache reuses a library's plugin diagnostics across processes only
//! under the analyzer's own fine-grained requirement check and the
//! process's recorded inputs (`inputs`); a live host whose inputs moved is
//! restarted. On 0.3.26 and 0.3.27 (Dart 3.13) the plugin server answers
//! before it analyzes, so completion is the host's own `dartq.settle`
//! (`settle.dart`, `Host::settle`), and the cache serves a library when
//! the driver reports its errors, before upstream would resolve it
//! (`settle.dart`'s proof); the host runs as an AOT
//! snapshot under the SDK's `dartaotruntime` like the stock plugin
//! isolate (`build::HOST_FORM`).
//!
//! Host work runs on its own thread (`Job`) under bounds scaled to the
//! work (`Limits`): a request never waits on a build or a host past
//! them — the host's process tree is killed, a build in flight lands in
//! the background for a later start.

pub(crate) mod admit;
pub(crate) mod build;
pub(crate) mod host;
mod inputs;
#[cfg(all(test, unix))]
mod live;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use serde::Deserialize;

use self::admit::Plan;
use self::build::{Failure, Inputs};
pub(crate) use self::host::Limits;
use self::host::{Host, Sink};
use crate::server::Server;
use crate::snapshot::Diff;
use crate::support::Sdk;

pub use self::build::{DEFAULT_CAP, GcReport};

/// The switch's environment variable (`0` off, `1` on), read by the
/// client and carried in the spec.
pub const ENV: &str = "DARTQ_PLUGIN_SIDECAR";

/// How long a transient fault (a timeout, a crash, a build still
/// running) keeps its key on the main server's plugins.
pub(crate) const RETRY_AFTER: Duration = Duration::from_mins(10);
/// What a job's backstop adds to the host's own request bounds: the
/// spawn, the stdio hand-offs.
const SLACK: Duration = Duration::from_secs(5);

/// The plugin-host cache directory, `<cache>/dartq/plugin-host`.
#[must_use]
pub fn cache_dir() -> PathBuf {
    build::hosts_root()
}

/// The plugin-host cache under `root`: `(artifacts, bytes)`, byte stores
/// included. Read-only.
#[must_use]
pub fn cache_usage(root: &Path) -> (u64, u64) {
    build::usage(root)
}

/// One collection of the plugin-host cache under `root` down to `cap`
/// bytes, least recently used first; a host in use is never deleted.
pub fn cache_gc(root: &Path, cap: u64) -> GcReport {
    build::gc(root, cap, None)
}

/// The main server's overlay for an admitted workspace: the options file
/// with its `plugins:` section blanked.
pub(crate) struct Overlay {
    pub path: PathBuf,
    pub text: String,
}

/// One server start's mode.
#[derive(Clone)]
enum Decision {
    /// No plugins configured: nothing for the sidecar, no stats line.
    Idle,
    /// The main server runs the plugins itself, for this reason.
    Main(String),
    /// The sidecar runs them under the host of `key`.
    Host {
        plan: Plan,
        key: String,
        inputs: Inputs,
    },
}

/// Why a start's mode has no record tag ([`Sidecar::predicted_tag`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NoTag {
    /// The main server would run the plugins itself.
    Main,
    /// The host's plugin code reads an input it cannot record.
    Unpinned,
}

/// A running host and the facts it was started for — a later start may
/// reuse it only over the same key, roots and options file.
pub(crate) struct Live {
    key: String,
    /// The artifact the host runs: `<key>-<lock>`.
    id: String,
    roots: Vec<PathBuf>,
    options: PathBuf,
    pub host: Arc<Host>,
    /// The artifact's result cache verdict: `on`, or `off: <reason>`.
    pub verdict: String,
    /// The files and directories the host's plugin code read.
    external: inputs::Watch,
    /// The artifact's in-use lock, released after the host is gone.
    _lock: dartq_toolchain::flock::Flock,
}

/// Shuts `live`'s host down in the background ([`host::retire`]); the
/// artifact's in-use lock goes once the host is gone.
fn retire(live: Live) {
    host::retire(move || live.host.shutdown());
}

impl Live {
    /// Whether an input the host's plugin code read no longer reads as
    /// recorded (the plugins' statics may hold the old content).
    pub(crate) fn external_moved(&mut self) -> bool {
        self.external.moved()
    }
}

/// The handle to kill a host that outlives its bounds, or one a caller
/// abandoned: [`launch`] reports the spawned pid to it.
#[derive(Default)]
pub(crate) struct Control {
    cancelled: AtomicBool,
    /// The host child's pid and spawn time, once spawned.
    host: Mutex<Option<(u32, Instant)>>,
}

/// A fresh host of `key` over `roots` — the build (or the landed
/// artifact), then the handshake and first analysis — reporting its pid
/// to `control` and, with a `sink`, every push as it arrives. The one
/// start both the daemon's sidecar and the IDE face run.
pub(crate) fn launch(
    hosts: &Path,
    plan: &Plan,
    key: &str,
    sdk: &Sdk,
    roots: Vec<PathBuf>,
    limits: Limits,
    sink: Option<Sink>,
    control: &Control,
) -> Result<Live, Failure> {
    let artifact = build::ensure(hosts, plan, sdk, key)?;
    if control.cancelled() {
        return Err(Failure::Transient("cancelled".into()));
    }
    let lock = build::hold(hosts, &artifact)?;
    let byte_store = artifact.dir.join("byte-store");
    let runtime = build::runtime(sdk);
    let host = Host::spawn(
        &[runtime.as_path(), artifact.exe.as_path()],
        &byte_store,
        artifact.result_cache(),
        artifact.settles(),
        limits,
        sink,
        |pid| control.spawned(pid),
    )?;
    host.handshake(&byte_store, &sdk.root, &roots, &plan.options)?;
    let verdict = artifact.verdict();
    Ok(Live {
        key: key.to_owned(),
        id: artifact.id,
        roots,
        options: plan.options.clone(),
        host: Arc::new(host),
        verdict,
        external: inputs::Watch::new(&artifact.dir),
        _lock: lock,
    })
}

/// What the current main server's overlay serves: the plan, the host
/// key, the inputs that key was computed from, and the host's roots.
struct Serving {
    plan: Plan,
    key: String,
    inputs: Inputs,
    roots: Vec<PathBuf>,
}

/// Host work in flight on its own thread: a build and first analysis
/// (`fresh`), or an incremental hand-off to a live host.
struct Job {
    done: mpsc::Receiver<Result<Live, Failure>>,
    control: Arc<Control>,
    /// A fresh host's rows replace every plugin row the server holds.
    fresh: bool,
    /// When the wait for a build gives up (the build keeps running).
    build_until: Instant,
    /// The host phase's backstop, from the host's spawn.
    host_limit: Duration,
}

impl Control {
    /// Records the spawned host — or kills it at once when the job was
    /// cancelled first.
    pub(crate) fn spawned(&self, pid: u32) {
        let mut host = self.host.lock();
        if self.cancelled.load(Ordering::Acquire) {
            dartq_toolchain::proc::kill_tree(pid);
        } else {
            *host = Some((pid, Instant::now()));
        }
    }

    pub(crate) fn cancel(&self) {
        let host = self.host.lock();
        self.cancelled.store(true, Ordering::Release);
        if let Some((pid, _)) = *host {
            dartq_toolchain::proc::kill_tree(pid);
        }
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

impl Job {
    /// Runs `work` on its own thread.
    fn spawn(
        fresh: bool,
        limits: Limits,
        host_limit: Duration,
        control: Arc<Control>,
        work: impl FnOnce(&Control) -> Result<Live, Failure> + Send + 'static,
    ) -> Self {
        let (send, done) = mpsc::channel();
        let worker = Arc::clone(&control);
        std::thread::spawn(move || {
            let _ = send.send(work(&worker));
        });
        Self {
            done,
            control,
            fresh,
            build_until: Instant::now() + limits.build,
            host_limit,
        }
    }

    /// The job's result within its bounds: a build until `build_until`,
    /// the host for `host_limit` from its spawn. Past a bound the job is
    /// cancelled and its host's tree killed — a hung host or a blocked
    /// pipe never parks the caller; a build keeps running and lands for
    /// a later start.
    fn wait(self) -> Result<Live, Failure> {
        loop {
            let spawned = *self.control.host.lock();
            let until = spawned.map_or(self.build_until, |(_, at)| at + self.host_limit);
            match self
                .done
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(Failure::Transient("the plugin host job panicked".into()));
                }
                // The host spawned meanwhile: its own bound applies.
                Err(mpsc::RecvTimeoutError::Timeout) if *self.control.host.lock() != spawned => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    self.control.cancel();
                    return Err(match spawned {
                        None => Failure::Building,
                        Some((_, at)) => Failure::Transient(format!(
                            "the plugin host did not answer within {} s",
                            at.elapsed().as_secs()
                        )),
                    });
                }
            }
        }
    }
}

/// A key's fault this daemon life.
struct Fault {
    reason: String,
    /// When a transient fault lapses; `None` holds for the daemon's life.
    until: Option<Instant>,
    /// The build outlived the wait: the fault also lapses once it lands.
    building: bool,
}

pub(crate) struct Sidecar {
    /// `Err(reason)` when the switch or the daemon's posture rules the
    /// sidecar out.
    allowed: Result<(), String>,
    /// The plugin-host cache directory.
    hosts: PathBuf,
    limits: Limits,
    /// This ask's decision, computed once (the record probe and the
    /// server start share it).
    decision: Option<Decision>,
    /// The host keys that faulted this daemon life.
    faults: FxHashMap<String, Fault>,
    live: Option<Live>,
    /// The host work in flight. It owns the host while it runs.
    job: Option<Job>,
    /// What the current main server's overlay serves (`None`: the main
    /// server runs the plugins, or none are configured).
    serving: Option<Serving>,
    /// A failure the next settle reports: the serving main server has no
    /// host to take its plugin rows from.
    broken: Option<String>,
    /// The last decision's stats line.
    status: Option<String>,
    /// The result cache's `(served, analyzed)` libraries of the last
    /// settle, when it served or analyzed any.
    results: Option<(u64, u64)>,
    /// The host a start found unbuilt, built at the daemon's next idle
    /// moment ([`Sidecar::idle`]).
    unbuilt: Option<(Plan, String, Sdk)>,
    building: Option<std::thread::JoinHandle<()>>,
}

impl Sidecar {
    pub(crate) fn new(allowed: Result<(), String>) -> Self {
        Self::with(allowed, build::hosts_root(), Limits::DEFAULT)
    }

    fn with(allowed: Result<(), String>, hosts: PathBuf, limits: Limits) -> Self {
        Self {
            allowed,
            hosts,
            limits,
            decision: None,
            faults: FxHashMap::default(),
            live: None,
            job: None,
            serving: None,
            broken: None,
            status: None,
            results: None,
            unbuilt: None,
            building: None,
        }
    }

    /// Builds the host a start found unbuilt ([`Sidecar::begin`]) on a
    /// thread of its own, one build at a time: called while the daemon is
    /// idle, so a build never shares the machine with an ask's analysis.
    /// A later start finds the artifact landed.
    pub(crate) fn idle(&mut self) {
        if self
            .building
            .as_ref()
            .is_some_and(|build| !build.is_finished())
        {
            return;
        }
        let Some((plan, key, sdk)) = self.unbuilt.take() else {
            return;
        };
        let hosts = self.hosts.clone();
        self.building = Some(std::thread::spawn(move || {
            let _ = build::ensure(&hosts, &plan, &sdk, &key);
        }));
    }

    /// Waits out the build [`Sidecar::idle`] started, so a daemon that
    /// exits leaves no build step running unowned: the artifact lands, or
    /// its failure is recorded, before the process goes.
    pub(crate) fn join_build(&mut self) {
        if let Some(build) = self.building.take() {
            let _ = build.join();
        }
    }

    /// Forgets the cached decision: each ask decides against the tree as
    /// it is.
    pub(crate) fn reset(&mut self) {
        self.decision = None;
    }

    fn decide(&mut self, roots: &[PathBuf], sdk: &Sdk, nested: Option<admit::Nested>) -> Decision {
        if let Some(decision) = &self.decision {
            return decision.clone();
        }
        let decision = match &self.allowed {
            Err(reason) => Decision::Main(reason.clone()),
            Ok(()) => self.admit(roots, sdk, nested),
        };
        self.decision = Some(decision.clone());
        decision
    }

    fn admit(&mut self, roots: &[PathBuf], sdk: &Sdk, nested: Option<admit::Nested>) -> Decision {
        let plan = match admit::admit_with(roots, nested) {
            Ok(None) => return Decision::Idle,
            Ok(Some(plan)) => plan,
            Err(reason) => return Decision::Main(reason),
        };
        let version = sdk.version.to_string();
        if !build::verified_sdk(&version) {
            return Decision::Main(format!("Dart {version} is not a verified SDK line"));
        }
        if build::rooted_collection(&version)
            && let Some(reason) = admit::rooted_rows_unproven(roots, &plan.context)
        {
            return Decision::Main(reason);
        }
        let (key, inputs) = match build::key(&plan, sdk) {
            Ok(key) => key,
            Err(reason) => return Decision::Main(reason),
        };
        if let Some(reason) = self.blocked(&key) {
            return Decision::Main(reason);
        }
        Decision::Host { plan, key, inputs }
    }

    /// Why `key` runs the main server's plugins: a fault this daemon life
    /// that has not lapsed, or a fixed build failure on disk.
    fn blocked(&mut self, key: &str) -> Option<String> {
        if let Some(fault) = self.faults.get(key) {
            let lapsed = fault.until.is_some_and(|until| Instant::now() >= until)
                || (fault.building && build::ready(&self.hosts, key));
            if !lapsed {
                return Some(format!("host faulted earlier: {}", fault.reason));
            }
            self.faults.remove(key);
        }
        build::failed(&self.hosts, key).map(|reason| format!("host build failed: {reason}"))
    }

    /// The answered-turn record and library cache tag of the mode the next
    /// start would take; `Err` when no replay may answer for its plugin
    /// rows: the main server would run the plugins itself (what they read
    /// is unobserved), or the host's build found plugin code reading an
    /// input it cannot record ([`pins_rows`]). A host not built yet has
    /// no verdict to go by: its tag is a miss until entries of a host that
    /// pins its rows land under it ([`Sidecar::served_tag`]).
    pub(crate) fn predicted_tag(&mut self, roots: &[PathBuf], sdk: &Sdk) -> Result<Vec<u8>, NoTag> {
        self.predicted_tag_with(roots, sdk, None)
    }

    /// [`Sidecar::predicted_tag`] with the nested options files given
    /// ([`admit::nested_in`]; `None`: walked for).
    pub(crate) fn predicted_tag_with(
        &mut self,
        roots: &[PathBuf],
        sdk: &Sdk,
        nested: Option<admit::Nested>,
    ) -> Result<Vec<u8>, NoTag> {
        match self.decide(roots, sdk, nested) {
            Decision::Host { key, .. } => {
                let id = build::resolved(&self.hosts, &key).unwrap_or(key);
                if build::landed_verdict(&self.hosts, &id)
                    .is_some_and(|verdict| !pins_rows(&verdict))
                {
                    return Err(NoTag::Unpinned);
                }
                let inputs = inputs::digest(&self.hosts.join(&id), true);
                Ok(tag(Some(&format!("{id}:{inputs}"))))
            }
            Decision::Main(_) => Err(NoTag::Main),
            Decision::Idle => Ok(tag(None)),
        }
    }

    /// Whether the current main server runs under the sidecar's overlay.
    pub(crate) fn serving(&self) -> bool {
        self.serving.is_some()
    }

    /// Whether the plugin rows of the served mode are what its tag pins
    /// ([`Sidecar::served_tag`]): no host serves, or the live host of the
    /// serving key pins its rows ([`pins_rows`]).
    pub(crate) fn replayable(&self) -> bool {
        self.serving.is_none() || self.pinning().is_some()
    }

    /// The live host of the serving key, when it pins its rows.
    fn pinning(&self) -> Option<&Live> {
        let serving = self.serving.as_ref()?;
        self.live
            .as_ref()
            .filter(|live| live.key == serving.key && pins_rows(&live.verdict))
    }

    /// The record and library cache tag of the mode the current main
    /// server serves: the artifact the rows came from, resolution
    /// included, and the inputs its plugin code read as it read them;
    /// `None` when its rows are no replay's ([`Sidecar::replayable`]),
    /// so none is written.
    pub(crate) fn served_tag(&self) -> Option<Vec<u8>> {
        if self.serving.is_none() {
            return Some(tag(None));
        }
        let live = self.pinning()?;
        let inputs = inputs::digest(&self.hosts.join(&live.id), false);
        Some(tag(Some(&format!("{}:{inputs}", live.id))))
    }

    /// Decides the mode of a main-server start over `roots` and sets the
    /// host going in the background: a live host of the same key absorbs
    /// `diff` (moves as watch events, edits as overlays), a built one
    /// starts fresh, and one not built yet is left to [`Sidecar::idle`].
    /// Returns the overlay the main server starts under; `None` runs the
    /// plugins in the main server.
    pub(crate) fn begin(&mut self, roots: &[PathBuf], sdk: &Sdk, diff: &Diff) -> Option<Overlay> {
        // A job no settle took (its server's start failed) is superseded.
        self.abandon();
        self.broken = None;
        self.results = None;
        let (plan, key, inputs) = match self.decide(roots, sdk, None) {
            Decision::Idle => {
                self.stop();
                self.status = None;
                return None;
            }
            Decision::Main(reason) => {
                self.stop();
                self.status = Some(format!("off ({reason})"));
                return None;
            }
            Decision::Host { plan, key, inputs } => (plan, key, inputs),
        };
        // A host not built yet is no start's to wait for: this start's
        // server runs the plugins itself, as `dart analyze` does, and the
        // build runs once the daemon is idle. A first build took 17 s
        // past a 5 s analysis.
        if !build::ready(&self.hosts, &key) {
            self.stop();
            self.status = Some(format!("off (the plugin host {} is building)", &key[..8]));
            self.unbuilt = Some((plan, key, sdk.clone()));
            return None;
        }
        let included = crate::server::analysis_included(roots);
        // A host whose plugin inputs moved may hold their old content in
        // its statics: it dies at once rather than store what it ran.
        let reuse = match self.live.take() {
            Some(mut live)
                if live.key == key && live.roots == included && live.options == plan.options =>
            {
                (!diff.inputs && !live.external.moved()).then_some(live)
            }
            Some(live) => {
                retire(live);
                None
            }
            None => None,
        };
        self.job = Some(match reuse {
            Some(live) => {
                let mut moved = diff.moved.clone();
                moved.sort();
                moved.dedup();
                let overlays = crate::server::read_overlays(&diff.changed);
                self.incremental(live, moved, overlays)
            }
            None => self.fresh(&plan, &key, sdk, included.clone()),
        });
        self.status = Some(format!("on (host {})", &key[..8]));
        let overlay = Overlay {
            path: plan.options.clone(),
            text: plan.overlay.clone(),
        };
        self.serving = Some(Serving {
            plan,
            key,
            inputs,
            roots: included,
        });
        Some(overlay)
    }

    /// Moves the serving host to `roots` — a pooled context's file set
    /// that changed under the same options file — in the background: a
    /// fresh host over them, whose rows replace every plugin row at the
    /// next settle. `false` when the new roots decide another mode or
    /// key; the caller restarts the main server, whose overlay is the old
    /// mode's.
    pub(crate) fn reroot(&mut self, roots: &[PathBuf], sdk: &Sdk) -> bool {
        self.decision = None;
        let decided = self.decide(roots, sdk, None);
        let Some(serving) = self.serving.as_mut() else {
            return false;
        };
        let Decision::Host { plan, key, .. } = decided else {
            return false;
        };
        if plan != serving.plan || key != serving.key {
            return false;
        }
        let included = crate::server::analysis_included(roots);
        serving.roots.clone_from(&included);
        self.abandon();
        if let Some(live) = self.live.take() {
            retire(live);
        }
        self.broken = None;
        self.results = None;
        self.job = Some(self.fresh(&plan, &key, sdk, included));
        true
    }

    /// Whether [`Sidecar::refresh`] may rebuild the host: an input of the
    /// serving host no longer reads as recorded.
    pub(crate) fn stale(&mut self) -> bool {
        let Some(serving) = &self.serving else {
            return false;
        };
        serving.inputs.moved() || self.live.as_mut().is_some_and(|live| live.external.moved())
    }

    /// The per-request check that the serving host still runs the plugin
    /// sources its key was computed from — one stat per input file, the
    /// path plugins and their local dependencies wherever they live
    /// (inside the roots or not) — over the inputs its plugin code read
    /// as it read them. When a source moved and the key with it, or an
    /// input moved (the plugins' statics may hold the old content), the
    /// host stops and a new one builds and analyzes in the background;
    /// its rows replace every plugin row at the next settle. The main
    /// server is untouched. A new key that cannot be served breaks the
    /// settle: the main server restarts with its plugins.
    pub(crate) fn refresh(&mut self, sdk: &Sdk) {
        let Some(serving) = &self.serving else {
            return;
        };
        let external = self.live.as_mut().is_some_and(|live| live.external.moved());
        if !serving.inputs.moved() && !external {
            return;
        }
        let (key, inputs) = match build::key(&serving.plan, sdk) {
            Ok(key) => key,
            Err(reason) => {
                self.broken = Some(reason);
                return;
            }
        };
        let unchanged = key == serving.key;
        let blocked = if unchanged { None } else { self.blocked(&key) };
        let serving = self.serving.as_mut().expect("checked above");
        serving.inputs = inputs;
        if unchanged && !external {
            return;
        }
        serving.key.clone_from(&key);
        let (plan, roots) = (serving.plan.clone(), serving.roots.clone());
        self.decision = None;
        self.abandon();
        drop(self.live.take());
        if let Some(reason) = blocked {
            self.broken = Some(reason);
            return;
        }
        self.job = Some(self.fresh(&plan, &key, sdk, roots));
        self.status = Some(format!("on (host {})", &key[..8]));
    }

    /// Hands the main server's incremental change to the live host, in
    /// the background: `moved` (sorted, deduplicated) the Dart files that
    /// appeared or vanished, `overlays` the edits. A fresh host in flight
    /// needs none: it reads the tree itself. An incremental job in flight
    /// is waited out first, so a change is never dropped; a host that is
    /// gone breaks the settle.
    pub(crate) fn edit(&mut self, moved: &[PathBuf], overlays: &[(PathBuf, Option<String>)]) {
        if self.serving.is_none() || self.broken.is_some() {
            return;
        }
        match self.job.take() {
            Some(job) if job.fresh => {
                self.job = Some(job);
                return;
            }
            Some(job) => match job.wait() {
                Ok(live) => self.live = Some(live),
                Err(failure) => {
                    self.broken = Some(self.fault(&failure));
                    return;
                }
            },
            None => {}
        }
        let Some(live) = self.live.take() else {
            self.broken = Some("the plugin host is gone".into());
            return;
        };
        self.job = Some(self.incremental(live, moved.to_vec(), overlays.to_vec()));
    }

    /// Waits for the host work in flight and merges its rows into
    /// `server`: every plugin row replaced when `full` (a main server
    /// that just started) or the host is fresh, else the files the work
    /// pushed. `Err` is a host that cannot answer in time — the caller
    /// restarts the main server with its plugins.
    pub(crate) fn settle(&mut self, server: &Server, full: bool) -> Result<(), String> {
        if self.serving.is_none() {
            return Ok(());
        }
        if let Some(reason) = self.broken.take() {
            self.status = Some(format!("off (host failed: {reason})"));
            return Err(reason);
        }
        let mut replace = full;
        if let Some(job) = self.job.take() {
            replace |= job.fresh;
            match job.wait() {
                Ok(live) => self.live = Some(live),
                Err(failure) => return Err(self.fault(&failure)),
            }
        }
        let Some(live) = &self.live else {
            return Err("the plugin host is gone".into());
        };
        if replace {
            server.replace_plugin_rows(live.host.all());
        } else {
            server.merge_plugin_rows(live.host.drain());
        }
        let results = live.host.results();
        self.results = (results != (0, 0)).then_some(results);
        Ok(())
    }

    /// Records the serving key's fault — for the daemon's life when it is
    /// fixed, for [`RETRY_AFTER`] when transient, until the build lands
    /// when it is still building — and returns its reason.
    fn fault(&mut self, failure: &Failure) -> String {
        let reason = failure.to_string();
        if let Some(serving) = &self.serving {
            let until = match failure {
                Failure::Fixed(_) => None,
                Failure::Transient(_) | Failure::Building => Some(Instant::now() + RETRY_AFTER),
            };
            self.faults.insert(
                serving.key.clone(),
                Fault {
                    reason: reason.clone(),
                    until,
                    building: *failure == Failure::Building,
                },
            );
        }
        self.decision = None;
        self.status = Some(format!("off (host failed: {reason})"));
        reason
    }

    /// A fresh host of `key` over `roots`: the build (or the landed
    /// artifact), then the handshake and first analysis.
    fn fresh(&self, plan: &Plan, key: &str, sdk: &Sdk, roots: Vec<PathBuf>) -> Job {
        let (hosts, plan, key, sdk) = (
            self.hosts.clone(),
            plan.clone(),
            key.to_owned(),
            sdk.clone(),
        );
        let limits = self.limits;
        let control = Arc::new(Control::default());
        Job::spawn(
            true,
            limits,
            limits.handshake + limits.analysis + SLACK,
            control,
            move |control| launch(&hosts, &plan, &key, &sdk, roots, limits, None, control),
        )
    }

    /// `live` absorbing Dart files that appeared or vanished, then edits.
    fn incremental(
        &self,
        live: Live,
        moved: Vec<PathBuf>,
        overlays: Vec<(PathBuf, Option<String>)>,
    ) -> Job {
        let control = Arc::new(Control::default());
        *control.host.lock() = Some((live.host.pid(), Instant::now()));
        let limit =
            self.limits.incremental(moved.len()) + self.limits.incremental(overlays.len()) + SLACK;
        let settle = self.limits.incremental(moved.len() + overlays.len());
        let limit = if live.host.settles() {
            limit + settle
        } else {
            limit
        };
        Job::spawn(false, self.limits, limit, control, move |_| {
            live.host.moved(&moved)?;
            live.host.update(&overlays)?;
            live.host.settle(settle)?;
            Ok(live)
        })
    }

    /// Cancels the job in flight without waiting: its host dies, a build
    /// lands in the background.
    fn abandon(&mut self) {
        if let Some(job) = self.job.take() {
            job.control.cancel();
        }
    }

    /// The main server stopped for a restart that keeps the host: the
    /// next start decides again and reuses it when it still fits.
    pub(crate) fn release(&mut self) {
        self.serving = None;
        self.broken = None;
    }

    /// Stops the host and any work in flight, never waiting on a build
    /// or on the host's pending writes ([`retire`]).
    pub(crate) fn stop(&mut self) {
        self.abandon();
        if let Some(live) = self.live.take() {
            retire(live);
        }
        self.serving = None;
        self.broken = None;
    }

    /// The `--stats` line's tail: `on (host <key>)` or `off (<reason>)`,
    /// then the live host's result cache verdict and its counts of the
    /// last settle; `None` when no plugins are configured.
    pub(crate) fn status(&self) -> Option<String> {
        let mut status = self.status.clone()?;
        let serving = self.serving.as_ref().map(|serving| &serving.key);
        if let Some(live) = self.live.as_ref().filter(|live| Some(&live.key) == serving) {
            status = format!("{status}, result cache {}", live.verdict);
        }
        Some(match self.results {
            Some((served, analyzed)) => {
                format!("{status}, results: {served} served, {analyzed} analyzed")
            }
            None => status,
        })
    }

    /// The live host's sampled peak RSS.
    pub(crate) fn peak(&self) -> u64 {
        self.live.as_ref().map_or(0, |live| live.host.peak())
    }

    /// The live host's pid, for the daemon's event lines.
    pub(crate) fn pid(&self) -> Option<u32> {
        self.live.as_ref().map(|live| live.host.pid())
    }
}

/// Whether a host's plugin rows are what its tag pins: its build found
/// no plugin code naming an input it cannot record — the clock, the
/// environment, processes, the network, randomness (the result cache
/// verdict `on`). Rows of any other host may differ from what
/// `dart analyze` reports now under the same tag, so no early answer,
/// library cache entry or answered-turn record replays them.
fn pins_rows(verdict: &str) -> bool {
    verdict == "on"
}

fn tag(key: Option<&str>) -> Vec<u8> {
    match key {
        Some(key) => format!("sidecar:{key}").into_bytes(),
        None => b"main".to_vec(),
    }
}

/// The switch: the spec's override (the client's `DARTQ_PLUGIN_SIDECAR`)
/// over `analyzer.official.plugin_sidecar` in the project's dartq.yaml,
/// then the global one, default on.
pub(crate) fn allowed(spec: &crate::Spec) -> Result<(), String> {
    let (global, project) = crate::official_yaml::tier_texts(&spec.roots);
    allowed_with(spec.plugin_sidecar, global.as_deref(), project.as_deref())
}

/// [`allowed`] for a run that has only its roots: the IDE face, which
/// reads `DARTQ_PLUGIN_SIDECAR` itself.
pub(crate) fn allowed_for(roots: &[PathBuf]) -> Result<(), String> {
    let (global, project) = crate::official_yaml::tier_texts(roots);
    allowed_with(
        crate::client::sidecar_switch(),
        global.as_deref(),
        project.as_deref(),
    )
}

fn allowed_with(
    env: Option<bool>,
    global: Option<&str>,
    project: Option<&str>,
) -> Result<(), String> {
    if let Some(on) = env {
        return if on { Ok(()) } else { Err(format!("{ENV}=0")) };
    }
    match crate::official_yaml::official_bool(global, project, crate::official_yaml::PLUGIN_SIDECAR)
    {
        Some(false) => Err("analyzer.official.plugin_sidecar: false".into()),
        _ => Ok(()),
    }
}

/// The package config entry of `name`: its root directory and its
/// `packageUri` (`lib/` by convention). A relative `rootUri` resolves
/// against the config file's directory.
pub(crate) fn package_root(config: &Path, name: &str) -> Option<(PathBuf, String)> {
    #[derive(Deserialize)]
    struct Config {
        packages: Vec<Package>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Package {
        name: String,
        root_uri: String,
        #[serde(default)]
        package_uri: String,
    }
    let config_text = std::fs::read(config).ok()?;
    let parsed: Config = serde_json::from_slice(&config_text).ok()?;
    let package = parsed
        .packages
        .into_iter()
        .find(|package| package.name == name)?;
    let root = match package.root_uri.strip_prefix("file://") {
        Some(absolute) => PathBuf::from(percent_decode(absolute)?),
        None => admit::normalize(&config.parent()?.join(percent_decode(&package.root_uri)?)),
    };
    Some((root, package.package_uri))
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn tree_rss(pid: u32) -> u64 {
    dartq_toolchain::proc::tree_rss_bytes(pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dartq_toolchain::flock::Flock;
    use std::fs::File;

    #[test]
    fn the_switch_tiers_env_over_project_over_global() {
        let off = "analyzer:\n  official:\n    plugin_sidecar: false\n";
        let on = "analyzer:\n  official:\n    plugin_sidecar: true\n";
        assert_eq!(allowed_with(None, None, None), Ok(()));
        assert!(allowed_with(Some(false), None, Some(on)).is_err());
        assert_eq!(allowed_with(Some(true), Some(off), Some(off)), Ok(()));
        assert!(allowed_with(None, Some(off), None).is_err());
        assert_eq!(allowed_with(None, Some(off), Some(on)), Ok(()));
        assert!(allowed_with(None, None, Some(off)).is_err());
        assert_eq!(allowed_with(None, Some("not: [yaml"), None), Ok(()));
    }

    #[test]
    fn package_roots_resolve_absolute_and_relative_uris() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tool = dir.path().join(".dart_tool");
        std::fs::create_dir_all(&tool).expect("mkdir");
        let config = tool.join("package_config.json");
        std::fs::write(
            &config,
            r#"{"configVersion":2,"packages":[
                {"name":"a","rootUri":"file:///p/a%20b-1.0","packageUri":"lib/"},
                {"name":"b","rootUri":"../packages/b","packageUri":"lib/"}]}"#,
        )
        .expect("write");
        assert_eq!(
            package_root(&config, "a"),
            Some((PathBuf::from("/p/a b-1.0"), "lib/".into()))
        );
        assert_eq!(
            package_root(&config, "b"),
            Some((dir.path().join("packages/b"), "lib/".into()))
        );
        assert_eq!(package_root(&config, "c"), None);
    }

    /// Sidecar and main-server answers never share a record: the tags
    /// differ by mode and by host key.
    #[test]
    fn record_tags_separate_modes_and_keys() {
        assert_ne!(tag(None), tag(Some("k1")));
        assert_ne!(tag(Some("k1")), tag(Some("k2")));
    }

    fn sdk(root: &Path, version: &str) -> Sdk {
        let sdk_root = root.join("sdk");
        std::fs::create_dir_all(&sdk_root).expect("mkdir");
        std::fs::write(sdk_root.join("version"), format!("{version}\n")).expect("write");
        Sdk {
            root: sdk_root,
            version: crate::support::Version::parse(version).expect("version"),
        }
    }

    fn workspace(options: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().canonicalize().expect("canonical");
        std::fs::create_dir_all(root.join("ws/lib")).expect("mkdir");
        std::fs::write(root.join("ws/analysis_options.yaml"), options).expect("write");
        (dir, root)
    }

    fn quick() -> Limits {
        Limits {
            handshake: Duration::from_millis(300),
            analysis: Duration::from_millis(300),
            incremental: Duration::from_millis(300),
            per_file: Duration::ZERO,
            build: Duration::from_millis(300),
        }
    }

    /// Serves `decision` as if a start had begun it, with no job.
    fn serve(sidecar: &mut Sidecar, decision: Decision, roots: &[PathBuf]) -> String {
        let Decision::Host { plan, key, inputs } = decision else {
            panic!("the admitted shape runs the host");
        };
        sidecar.serving = Some(Serving {
            plan,
            key: key.clone(),
            inputs,
            roots: roots.to_vec(),
        });
        key
    }

    /// The fallback decisions: a switch that rules the sidecar out, an
    /// unverified SDK line, and a host key that faulted this daemon life
    /// all run the main server's plugins, each with its reason; a
    /// transient fault lapses, a fixed one holds until the key moves.
    #[test]
    fn faults_and_switches_fall_back_to_the_main_servers_plugins() {
        let (dir, root) = workspace("plugins:\n  p: ^1.0.0\n");
        let roots = [root.join("ws")];
        let hosts = dir.path().join("hosts");
        let main = |decision: Decision| match decision {
            Decision::Main(reason) => reason,
            Decision::Idle => panic!("idle"),
            Decision::Host { .. } => panic!("host"),
        };

        let mut off = Sidecar::with(Err("DARTQ_PLUGIN_SIDECAR=0".into()), hosts.clone(), quick());
        assert_eq!(
            main(off.decide(&roots, &sdk(&root, "3.12.2"), None)),
            "DARTQ_PLUGIN_SIDECAR=0"
        );

        let mut sidecar = Sidecar::with(Ok(()), hosts, quick());
        assert!(
            main(sidecar.decide(&roots, &sdk(&root, "3.14.0"), None))
                .contains("not a verified SDK line")
        );
        sidecar.reset();
        let sdk = sdk(&root, "3.12.2");
        let decision = sidecar.decide(&roots, &sdk, None);
        let key = serve(&mut sidecar, decision, &roots);
        assert_eq!(sidecar.fault(&Failure::Fixed("boom".into())), "boom");
        assert_eq!(sidecar.status().as_deref(), Some("off (host failed: boom)"));
        assert!(main(sidecar.decide(&roots, &sdk, None)).contains("host faulted earlier: boom"));

        // A transient fault lapses after its retry window.
        sidecar.fault(&Failure::Transient("timed out".into()));
        sidecar.reset();
        assert!(main(sidecar.decide(&roots, &sdk, None)).contains("timed out"));
        sidecar.faults.get_mut(&key).expect("recorded").until = Some(Instant::now());
        sidecar.reset();
        assert!(matches!(
            sidecar.decide(&roots, &sdk, None),
            Decision::Host { key: again, .. } if again == key
        ));

        // New build inputs are a new key: a fixed fault no longer applies.
        sidecar.fault(&Failure::Fixed("boom".into()));
        std::fs::write(
            root.join("ws/analysis_options.yaml"),
            "plugins:\n  p: ^2.0.0\n",
        )
        .expect("write");
        sidecar.reset();
        assert!(matches!(
            sidecar.decide(&roots, &sdk, None),
            Decision::Host { key: moved, .. } if moved != key
        ));
    }

    /// #1: a path plugin outside the analysis roots — no freshness walk
    /// sees it — is re-stat'ed per request: a touch keeps the host, an
    /// edit moves the key, stops the host and starts a fresh one in the
    /// background while the overlay (the main server's side) stays.
    #[test]
    fn a_plugin_source_edit_outside_the_roots_restarts_the_host() {
        let (dir, root) = workspace("plugins:\n  lints:\n    path: ../tools/lints\n");
        let lints = root.join("tools/lints");
        std::fs::create_dir_all(lints.join("lib")).expect("mkdir");
        std::fs::write(lints.join("pubspec.yaml"), "name: lints\n").expect("write");
        std::fs::write(lints.join("lib/main.dart"), "var a;").expect("write");
        let roots = [root.join("ws")];
        let sdk = sdk(&root, "3.12.2");
        let mut sidecar = Sidecar::with(Ok(()), dir.path().join("hosts"), quick());
        let decision = sidecar.decide(&roots, &sdk, None);
        let key = serve(&mut sidecar, decision, &roots);
        let overlay = sidecar
            .serving
            .as_ref()
            .expect("serving")
            .plan
            .overlay
            .clone();

        sidecar.refresh(&sdk);
        assert!(sidecar.job.is_none(), "nothing moved");

        let file = File::options()
            .write(true)
            .open(lints.join("lib/main.dart"))
            .expect("open");
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
            .expect("touch");
        sidecar.refresh(&sdk);
        let serving = sidecar.serving.as_ref().expect("serving");
        assert_eq!(serving.key, key, "a touch is no new key");
        assert!(!serving.inputs.moved(), "the stamp follows the touch");
        assert!(sidecar.job.is_none());

        std::fs::write(lints.join("lib/main.dart"), "var b;").expect("write");
        sidecar.refresh(&sdk);
        let serving = sidecar.serving.as_ref().expect("serving");
        assert_ne!(serving.key, key, "an edit is a new key");
        assert_eq!(
            serving.plan.overlay, overlay,
            "the main server's side stays"
        );
        assert!(sidecar.job.as_ref().is_some_and(|job| job.fresh));
        assert_eq!(
            sidecar.status().as_deref(),
            Some(format!("on (host {})", &serving.key[..8]).as_str())
        );
        // This SDK has no `dart`: the new host cannot build — the settle
        // would fall back to the main server's plugins.
        let failed = sidecar.job.take().expect("job").wait();
        assert!(
            matches!(failed, Err(Failure::Transient(_))),
            "{:?}",
            failed.err()
        );
    }

    /// #2: a host that never answers is bounded by the job's backstop,
    /// not by its own (here generous) request bounds, and its process
    /// is killed.
    #[test]
    fn a_hung_host_is_killed_at_the_jobs_bound() {
        let dir = tempfile::tempdir().expect("tempdir");
        let exe = dir.path().join("host");
        std::fs::write(&exe, "#!/bin/sh\nexec sleep 600\n").expect("write");
        std::fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod");
        let generous = Limits {
            handshake: Duration::from_mins(10),
            ..quick()
        };
        let control = Arc::new(Control::default());
        let store = dir.path().join("store");
        let job = Job::spawn(
            true,
            generous,
            Duration::from_millis(300),
            Arc::clone(&control),
            move |control| {
                Host::start(
                    &[exe.as_path()],
                    &store,
                    false,
                    false,
                    Path::new("/"),
                    &[],
                    Path::new("/o"),
                    generous,
                    |pid| {
                        control.spawned(pid);
                    },
                )?;
                unreachable!("the host never answers")
            },
        );
        let waiting = Instant::now();
        let result = job.wait();
        assert!(
            waiting.elapsed() < Duration::from_secs(5),
            "{:?}",
            waiting.elapsed()
        );
        assert!(
            matches!(&result, Err(Failure::Transient(reason)) if reason.contains("did not answer")),
            "{:?}",
            result.err()
        );
        let (pid, _) = control.host.lock().expect("spawned");
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            // SAFETY: signal 0 only probes the pid.
            unsafe { libc::kill(libc::pid_t::try_from(pid).expect("pid"), 0) != 0 }
        });
        assert!(gone, "the host process is killed and reaped");
    }

    /// #2: a start whose build outlives the wait falls back without
    /// recording a lasting fault — the build keeps going and its landing
    /// lifts the fallback — and stopping never waits on the build.
    #[test]
    fn a_build_in_flight_never_parks_the_caller() {
        let (dir, root) = workspace("plugins:\n  p: ^1.0.0\n");
        let roots = [root.join("ws")];
        let hosts = dir.path().join("hosts");
        let sdk = sdk(&root, "3.12.2");
        let mut sidecar = Sidecar::with(Ok(()), hosts.clone(), quick());
        let decision = sidecar.decide(&roots, &sdk, None);
        let key = serve(&mut sidecar, decision, &roots);
        let plan = sidecar.serving.as_ref().expect("serving").plan.clone();
        // A peer holds the key's build lock: this start's build waits.
        std::fs::create_dir_all(&hosts).expect("mkdir");
        let peer = Flock::lock(File::create(hosts.join(format!("{key}.lock"))).expect("lock"))
            .expect("lock");

        let job = sidecar.fresh(&plan, &key, &sdk, roots.to_vec());
        let waiting = Instant::now();
        let result = job.wait();
        assert!(waiting.elapsed() < Duration::from_secs(5));
        assert_eq!(result.err(), Some(Failure::Building));
        sidecar.fault(&Failure::Building);
        sidecar.reset();
        assert!(matches!(
            sidecar.decide(&roots, &sdk, None),
            Decision::Main(_)
        ));
        // The build lands (here: by hand): the fallback lifts.
        let id = format!("{key}-aaaa");
        std::fs::create_dir_all(hosts.join(&id).join("bin")).expect("mkdir");
        std::fs::write(hosts.join(&id).join("bin/host.aot"), b"").expect("write");
        std::fs::write(hosts.join(&id).join("resolution"), "aaaa").expect("write");
        std::fs::write(
            hosts.join(format!("{key}.resolved")),
            format!("aaaa\n{}\n", build::pub_cache_stamp()),
        )
        .expect("write");
        sidecar.reset();
        assert!(matches!(
            sidecar.decide(&roots, &sdk, None),
            Decision::Host { .. }
        ));

        let other =
            Flock::lock(File::create(hosts.join("other.lock")).expect("lock")).expect("lock");
        sidecar.job = Some(sidecar.fresh(&plan, "other", &sdk, roots.to_vec()));
        let stopping = Instant::now();
        sidecar.stop();
        assert!(
            stopping.elapsed() < Duration::from_millis(500),
            "stop never joins"
        );
        assert!(sidecar.job.is_none() && !sidecar.serving());
        drop((peer, other));
    }

    /// The predicted tag goes by the landed artifact's verdict: a host
    /// whose plugin code reads an input it cannot record has no tag, so
    /// no daemon-less library cache entry or answered-turn record answers
    /// for its rows; one not built yet keeps its tag (no entry of it can
    /// be written: the served tag goes by the live host's verdict).
    #[test]
    fn a_host_whose_rows_are_unpinned_predicts_no_tag() {
        let (dir, root) = workspace("plugins:\n  p: ^1.0.0\n");
        let roots = [root.join("ws")];
        let hosts = dir.path().join("hosts");
        let sdk = sdk(&root, "3.12.2");
        let mut sidecar = Sidecar::with(Ok(()), hosts.clone(), quick());
        let Decision::Host { key, .. } = sidecar.decide(&roots, &sdk, None) else {
            panic!("the admitted shape runs the host");
        };
        assert!(sidecar.predicted_tag(&roots, &sdk).is_ok(), "not built");
        let id = format!("{key}-aaaa");
        let artifact = hosts.join(&id);
        std::fs::create_dir_all(artifact.join("bin")).expect("mkdir");
        std::fs::write(artifact.join("bin/host.aot"), b"").expect("write");
        std::fs::write(artifact.join("resolution"), "aaaa").expect("write");
        std::fs::write(
            hosts.join(format!("{key}.resolved")),
            format!("aaaa\n{}\n", build::pub_cache_stamp()),
        )
        .expect("write");
        let verdict =
            |text: &str| std::fs::write(artifact.join("result-cache"), text).expect("write");
        verdict("on\n");
        let on = sidecar
            .predicted_tag(&roots, &sdk)
            .expect("a host that pins its rows");
        assert!(
            String::from_utf8_lossy(&on).contains(&id),
            "named by its artifact"
        );
        verdict("off: plugin code names DateTime.now\n");
        assert_eq!(sidecar.predicted_tag(&roots, &sdk), Err(NoTag::Unpinned));
        std::fs::remove_file(artifact.join("result-cache")).expect("rm");
        assert_eq!(
            sidecar.predicted_tag(&roots, &sdk),
            Err(NoTag::Unpinned),
            "a landed host with no verdict"
        );
        assert!(sidecar.served_tag().is_some(), "no host serves");
        assert!(sidecar.replayable());
    }

    /// A start that finds its host unbuilt runs the plugins in the main
    /// server — no overlay, no job — and leaves the build to the daemon's
    /// idle moment: one build thread, which the daemon's exit joins. A
    /// transient failure records nothing, so the next start tries again.
    #[test]
    fn an_unbuilt_host_builds_while_the_daemon_is_idle() {
        let (dir, root) = workspace("plugins:\n  p: ^1.0.0\n");
        let roots = [root.join("ws")];
        let hosts = dir.path().join("hosts");
        let sdk = sdk(&root, "3.12.2");
        let mut sidecar = Sidecar::with(Ok(()), hosts.clone(), quick());
        assert!(sidecar.begin(&roots, &sdk, &Diff::default()).is_none());
        assert!(sidecar.job.is_none() && !sidecar.serving());
        let key = sidecar
            .unbuilt
            .as_ref()
            .expect("left to the idle moment")
            .1
            .clone();
        assert_eq!(
            sidecar.status().as_deref(),
            Some(format!("off (the plugin host {} is building)", &key[..8]).as_str())
        );

        sidecar.idle();
        assert!(sidecar.unbuilt.is_none() && sidecar.building.is_some());
        sidecar.join_build();
        assert!(sidecar.building.is_none());
        // This SDK has no `dart`: the build failed transiently.
        assert!(!build::ready(&hosts, &key) && build::failed(&hosts, &key).is_none());
        sidecar.idle();
        assert!(sidecar.building.is_none(), "nothing left to build");

        assert!(sidecar.begin(&roots, &sdk, &Diff::default()).is_none());
        assert!(sidecar.unbuilt.is_some(), "the next start tries again");
    }

    /// #6: an edit while serving with no host to take it is never
    /// dropped silently — the next settle falls back.
    #[test]
    fn an_edit_without_a_host_breaks_the_settle() {
        let (dir, root) = workspace("plugins:\n  p: ^1.0.0\n");
        let roots = [root.join("ws")];
        let sdk = sdk(&root, "3.12.2");
        let mut sidecar = Sidecar::with(Ok(()), dir.path().join("hosts"), quick());
        let decision = sidecar.decide(&roots, &sdk, None);
        serve(&mut sidecar, decision, &roots);
        sidecar.edit(&[], &[(root.join("ws/lib/a.dart"), Some("var a;".into()))]);
        assert_eq!(sidecar.broken.as_deref(), Some("the plugin host is gone"));
    }
}
