//! `dartq ide proxy`: the stock analysis server between the IDE and its
//! SDK, observed. The module docs of [`super`] carry the correctness
//! argument; this file is the mechanics both protocols share — the
//! session, its admission, the freshness baseline, the endpoint, the
//! query loop — and [`Wire`] is what differs: the LSP ([`super::lsp`])
//! and the classic protocol ([`super::legacy`]).
//!
//! Two pumps carry the traffic. IDE → server: every message is observed
//! and written to the server's stdin under the one writer lock — the
//! same lock a query holds while it injects its pins, so whether the IDE
//! holds a document open is decided in the stream's own order (a pin is
//! never written for a document the IDE opened before it). Server → IDE:
//! every message is observed, then forwarded unless it answers one of
//! the proxy's own requests (or, under LSP, outlines a document only the
//! proxy opened). Lock order: writer, then fresh, then state; the server
//! pump takes only the state.
//!
//! Observing is cheap where it can be: a message is parsed only when its
//! raw bytes may name a method the wire watches ([`wanted`]); every other
//! one is forwarded as it came, unparsed.
//!
//! A message that cannot be framed, or an observation that panics, turns
//! the session refused for good and the pump into a raw copy: the IDE
//! keeps its server whatever the proxy makes of the traffic.
//!
//! The trampoline `execv`s into the proxy, so the proxy's parent is the
//! IDE itself, which ends a session by closing stdin, or by SIGTERM or
//! SIGKILL to the proxy's pid. The proxy goes with its parent, taking the
//! server (and the plugin sidecar's host) with it; when it dies itself,
//! the guard ([`dartq_toolchain::guard`]) reaps both, whatever the
//! signal. The proxy inherits the Dart VM's signal state (SIGPIPE
//! ignored, SIGTTOU blocked): it relies on none of it, and puts the
//! terminating signals back to their defaults ([`signals`]).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use parking_lot::{Condvar, Mutex, MutexGuard};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use serde_json::{Value, json};

use super::legacy::Legacy;
use super::lsp::{Frame, Lsp};
use super::offload::{self, Event, Lists, Offload};
use super::rows::{self, path_of_uri};
use super::text::{self, LineInfo};
use super::{Answer, Endpoint, Query, endpoint_path, key};
use crate::report::Row;
use crate::snapshot::{Diff, stat};
use crate::support::{Sdk, Version};
use crate::watch::Freshness;
use crate::{Aim, covered};

/// The id prefix of the proxy's own requests.
pub(super) const ID_PREFIX: &str = "dartq-";
/// The most one query's settle may take.
pub(super) const SETTLE: Duration = Duration::from_secs(120);
/// A settle that ran out of time, and how long after one every query
/// refuses at once rather than wait the bound out again.
pub(super) const UNSETTLED: &str = "the IDE's analysis did not settle in time";
const UNSETTLED_COOLDOWN: Duration = Duration::from_secs(60);
/// How long a pin may take to start an analysis: the busy status
/// follows the change within the server's event-loop latency.
pub(super) const CYCLE_GRACE: Duration = Duration::from_secs(5);
/// Pins (and re-pins after movement) one query may run.
pub(super) const ATTEMPTS: usize = 3;
/// How long the server may outlive the IDE's stdin.
const EXIT_GRACE: Duration = Duration::from_secs(10);
/// How long the server may take to exit after the IDE's shutdown
/// request: JetBrains destroys it 5 s after `server.shutdown`.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(4);
/// How often the proxy looks for its parent's death.
const PARENT_POLL: Duration = Duration::from_millis(500);

/// What one protocol contributes: its command line, framing, what its
/// traffic tells, how a pin is written and proven analyzed, and how the
/// published diagnostics become rows.
pub(super) trait Wire: Default + Send + 'static {
    /// The protocol's name in refusals.
    const NAME: &'static str;

    /// The SDK lines (`(major, minor)`) whose servers of this protocol the
    /// argument was read against; any other refuses every query (the
    /// traffic still passes through).
    const VERIFIED: &'static [(u32, u32)];

    /// `dart`'s arguments for the stock server from the IDE's, and the
    /// IDE's arguments outside the whitelist.
    fn command(args: &[String]) -> (Vec<String>, Vec<String>);

    fn read(reader: &mut impl BufRead) -> std::io::Result<Frame>;

    /// Writes one message; the caller flushes.
    fn write(writer: &mut impl Write, body: &[u8]) -> std::io::Result<()>;

    /// Observes one IDE message (parsing it only if it may matter).
    fn ide_message(state: &Mutex<State<Self>>, body: &[u8]) -> Effect;

    /// Observes one server message; whether the IDE gets it.
    fn server_message(state: &Mutex<State<Self>>, body: &[u8]) -> bool;

    /// The protocol's own reasons a query would refuse.
    fn refusals(&self, reasons: &mut Vec<String>);

    /// The files the server has reported diagnostics on.
    fn reported(&self) -> Vec<PathBuf>;

    /// Pins `pins` and waits until the server has analyzed them.
    fn settle(session: &Session<Self>, pins: &[Pin]) -> Result<(), String>;

    /// Sends the server a request and waits for its response: every
    /// message queued at the server's isolate before the request was
    /// handled by then.
    fn barrier(session: &Session<Self>) -> Result<(), String>;

    /// Why the plugins of this session cannot move to the sidecar, by
    /// what the protocol told (LSP: the roots must wait for the IDE's
    /// configuration; classic: none).
    fn offload_refusal(&self) -> Option<String>;

    /// Whether the options overlay goes after the baseline's message (LSP
    /// `initialized`) rather than before it (classic roots).
    const OVERLAY_AFTER: bool;

    /// The frame that makes the server read `text` as the options file at
    /// `path` (an overlay the IDE does not hold).
    fn set_options(state: &mut State<Self>, path: &Path, text: &str) -> Vec<u8>;

    /// The frames that give the server the options file back as the IDE
    /// holds it or as on disk, then rebuild its contexts (request `id`),
    /// which composes the plugins again.
    fn withdraw(state: &mut State<Self>, path: &Path, id: &str) -> Vec<Vec<u8>>;

    /// The IDE's response with the sidecar's `results` (one per request of
    /// its [`Effect::Ask`], `None` for none in time) merged in; `None`
    /// sends the server's response as it came.
    fn merge(
        state: &Mutex<State<Self>>,
        id: &str,
        response: &[u8],
        results: Vec<Option<Value>>,
    ) -> Option<Vec<u8>>;

    /// The request (id `id`) that has the server rebuild its contexts.
    fn reanalyze(id: &str) -> Vec<u8>;

    /// The frame that shows the IDE `path`'s diagnostics, the server's
    /// then the sidecar's, if the IDE needs one.
    fn publish(state: &mut State<Self>, path: &Path) -> Option<Vec<u8>>;

    /// The rows of the reported files under `aims`; `texts` is the proven
    /// content of the files it names. Reads files outside the state lock.
    fn collect(
        state: &Mutex<State<Self>>,
        version: &Version,
        aims: &[Aim],
        texts: &HashMap<PathBuf, Vec<u16>>,
    ) -> Result<Vec<(String, Vec<Row>)>, String>;
}

/// What an IDE message asks of the pump before it is forwarded.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Effect {
    Forward,
    /// The message is the one the freshness baseline must precede: take
    /// it over the IDE's `roots`, auditing the folders it `excluded`.
    Baseline {
        roots: Vec<PathBuf>,
        excluded: Vec<PathBuf>,
    },
    /// The IDE's exclusions, resolved as the server resolves them, came
    /// after the baseline: audit them over its roots.
    Audit(Vec<PathBuf>),
    /// The IDE asked the server to shut down.
    Shutdown,
    /// The message goes to the server as these bytes instead (the options
    /// file's text with its plugins blanked).
    Rewrite(Vec<u8>),
    /// The sidecar answers the IDE's request `id` too: the server's
    /// response is held ([`State::held`]) until the host's answers to
    /// `requests` are in, then merged ([`Wire::merge`]).
    Ask {
        id: String,
        requests: Vec<(&'static str, Value)>,
    },
}

/// One pin: a file and its bytes as UTF-8, read under a stable stat
/// (`None`: the file is gone), and whether the file appeared or vanished
/// since the server last took it in — such a pin must also add the file
/// to its context ([`super`]'s "Moved files").
pub(super) struct Pin {
    pub path: PathBuf,
    pub text: Option<String>,
    pub moved: bool,
}

/// One document the IDE holds: an open LSP document or a legacy overlay.
pub(super) struct Doc {
    pub path: Option<PathBuf>,
    pub text: Vec<u16>,
}

pub(super) struct State<W> {
    /// Why no query can be answered, whatever it asks — sticky.
    pub refusals: BTreeSet<String>,
    /// The IDE's documents, by its own spelling.
    pub docs: HashMap<String, Doc>,
    /// IDE document messages so far.
    pub edits: u64,
    pub first_idle: Option<u64>,
    /// When a query last gave up waiting for the server to settle.
    unsettled: Option<Instant>,
    uncertain: BTreeSet<PathBuf>,
    /// Dart files that appeared or vanished since the server last took
    /// them in: pinned like the uncertain ones, and added to their
    /// context by the pin.
    moved: BTreeSet<PathBuf>,
    /// The non-Dart files the server or `dart analyze` reads.
    inputs: super::inputs::Inputs,
    /// One of them appeared, vanished or changed: the server rebuilds its
    /// contexts off its own watcher, with no barrier to wait on, or keeps
    /// what it read — sticky.
    inputs_changed: Option<PathBuf>,
    /// Registered folders, with whether their options are plugin-free
    /// (or their plugins moved to the sidecar).
    registered: BTreeMap<PathBuf, bool>,
    /// Canonical folders the IDE opened through a symbolic link: each has
    /// an endpoint that only says why it cannot serve.
    linked: Vec<PathBuf>,
    pub closed: bool,
    /// The plugin sidecar serving this session's root, while it does.
    pub offload: Option<Arc<Offload>>,
    /// Why the sidecar stopped serving: the server runs the plugins again.
    pub offload_fault: Option<String>,
    /// Why the workspace's plugins stayed in the server.
    pub offload_refused: Option<String>,
    /// The sidecar's latest plugin list per file (non-empty lists only).
    pub plugins: Lists,
    /// Frames the server pump writes to the IDE after the message it
    /// observed (in place of it, when it is not forwarded).
    pub outbox: Vec<Vec<u8>>,
    /// Responses to IDE requests the sidecar answers too, by request id:
    /// `None` until the server's comes.
    pub held: HashMap<String, Option<Vec<u8>>>,
    /// Set by an observation that finds the sidecar can no longer serve.
    pub fallback: Option<String>,
    /// The server's SDK line, which conversions follow.
    pub line: super::lsp_plugins::Line,
    pub wire: W,
}

impl<W: Default> Default for State<W> {
    fn default() -> Self {
        Self {
            refusals: BTreeSet::new(),
            docs: HashMap::default(),
            edits: 0,
            first_idle: None,
            unsettled: None,
            uncertain: BTreeSet::new(),
            moved: BTreeSet::new(),
            inputs: super::inputs::Inputs::default(),
            inputs_changed: None,
            registered: BTreeMap::new(),
            linked: Vec::new(),
            closed: false,
            offload: None,
            offload_fault: None,
            offload_refused: None,
            plugins: HashMap::default(),
            outbox: Vec::new(),
            held: HashMap::default(),
            fallback: None,
            line: super::lsp_plugins::Line::default(),
            wire: W::default(),
        }
    }
}

impl<W: Wire> State<W> {
    pub fn refuse(&mut self, reason: impl Into<String>) {
        self.refusals.insert(reason.into());
    }

    /// Whether the IDE holds `path`, by path: two spellings of one file
    /// are one document to the server.
    pub fn open(&self, path: &Path) -> bool {
        self.docs
            .values()
            .any(|doc| doc.path.as_deref() == Some(path))
    }

    /// The server finished its first analysis.
    pub fn idle(&mut self) {
        self.first_idle.get_or_insert_with(unix_secs);
    }

    fn accumulate(&mut self, diff: Diff) {
        if diff.inputs && self.inputs_changed.is_none() {
            self.inputs_changed = match diff.input_paths.as_slice() {
                [] => Some(PathBuf::new()),
                paths => paths
                    .iter()
                    .find(|path| self.inputs.contains(path))
                    .cloned(),
            };
        }
        // A touched file may have been deleted and created again under
        // its inode: pinned like a changed one.
        self.uncertain.extend(diff.changed);
        self.uncertain.extend(diff.touched);
        self.moved.extend(diff.moved);
    }

    /// Every reason a query over `folder` would refuse before it pins.
    fn refusals_for(&self, folder: &Path) -> Vec<String> {
        let mut reasons: Vec<String> = self.refusals.iter().cloned().collect();
        match self.registered.get(folder) {
            None => reasons.push("not a workspace folder this IDE session registered".into()),
            Some(false) => reasons.push(match &self.offload_refused {
                Some(why) => format!("the workspace configures analyzer plugins ({why})"),
                None => "the workspace configures analyzer plugins".into(),
            }),
            Some(true) => {}
        }
        if self.first_idle.is_none() {
            reasons.push(super::FIRST_ANALYSIS.into());
        }
        if let Some(fault) = &self.offload_fault {
            reasons.push(format!("the plugin sidecar stopped: {fault}"));
        }
        if self
            .unsettled
            .is_some_and(|at| at.elapsed() < UNSETTLED_COOLDOWN)
        {
            reasons.push("IDE settle timed out recently".into());
        }
        self.wire.refusals(&mut reasons);
        if let Some(input) = &self.inputs_changed {
            reasons.push(inputs_changed(input));
        }
        reasons
    }
}

/// The refusal a moved input sticks the session to, naming it.
pub(super) fn inputs_changed(input: &Path) -> String {
    if input.as_os_str().is_empty() {
        format!("a non-Dart analyzer input {INPUTS_CHANGED}")
    } else {
        format!(
            "{} (a non-Dart analyzer input) {INPUTS_CHANGED}",
            input.display()
        )
    }
}

/// The tail of every refusal a break of path identity sticks the session
/// to ([`super`]'s "Moved files"); its head names the break.
pub(super) const PATHS_DIFFER: &str =
    "the IDE's analysis server and dart analyze may see different files";

/// The break a case-only rename makes, which a restart of the server
/// mends (its new contexts list the new spelling alone).
pub(super) const FOLDED: &str = "under a spelling the file system folds onto another";

/// The tail of the refusal an input's change sticks the session to; its
/// head names the input.
pub(super) const INPUTS_CHANGED: &str =
    "appeared, vanished or changed since the IDE's analysis server started";

pub(super) struct Session<W> {
    pub state: Mutex<State<W>>,
    pub changed: Condvar,
    pub writer: Mutex<Option<ChildStdin>>,
    fresh: Mutex<Option<(Freshness, Vec<PathBuf>)>>,
    queries: Mutex<()>,
    sdk: Option<Sdk>,
    sequence: AtomicU64,
    /// The server's pid, and whether it exited.
    pid: u32,
    exited: AtomicBool,
    /// The IDE's end of the stream: the server pump and the sidecar's
    /// publishes write here. Lock order: out, then state; never out with
    /// the writer.
    pub out: Mutex<Box<dyn Write + Send>>,
}

impl<W: Wire> Session<W> {
    fn refuse(&self, reason: impl Into<String>) {
        self.state.lock().refuse(reason);
    }

    /// Runs one observation; a panic refuses the session and answers
    /// `fallback`.
    fn guarded<T>(&self, fallback: T, observe: impl FnOnce() -> T) -> T {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(observe)) {
            Ok(value) => value,
            Err(_) => {
                self.refuse("the proxy hit an internal fault");
                fallback
            }
        }
    }

    /// Waits until `ready` holds, the server closes, or `deadline`.
    pub fn wait(
        &self,
        deadline: Instant,
        ready: impl Fn(&State<W>) -> bool,
    ) -> Result<MutexGuard<'_, State<W>>, String> {
        let mut state = self.state.lock();
        loop {
            if ready(&state) {
                return Ok(state);
            }
            if state.closed {
                return Err("the analysis server exited".into());
            }
            if self.changed.wait_until(&mut state, deadline).timed_out() && !ready(&state) {
                return Err(UNSETTLED.into());
            }
        }
    }

    /// The id of the proxy's next own request.
    pub fn next_id(&self) -> String {
        format!(
            "{ID_PREFIX}{}",
            self.sequence.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// Kills the server's tree after `grace` unless it exited by then.
    fn kill_after(self: &Arc<Self>, grace: Duration) {
        let session = Arc::clone(self);
        std::thread::spawn(move || {
            std::thread::sleep(grace);
            if !session.exited.load(Ordering::SeqCst) {
                dartq_toolchain::proc::kill_tree(session.pid);
            }
        });
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A JSON-RPC id as a map key (numbers and strings alike).
pub(super) fn id_key(id: &Value) -> String {
    id.to_string()
}

/// The top-level names a message carries, read without building it.
#[derive(serde::Deserialize)]
struct Head<'a> {
    #[serde(borrow, default)]
    method: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    event: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    id: Option<&'a serde_json::value::RawValue>,
}

/// Whether `body` may be a message the wire observes: one whose `method`
/// (or `event`) is among `names`, or a response to one of the proxy's
/// own requests. A JSON string spells its text verbatim unless it
/// escapes a character, so in a body without a backslash such a message
/// holds `"<name>"` (or `"dartq-`) as it stands; a body with one is read
/// for its top-level names alone. False positives only cost a parse.
pub(super) fn wanted(body: &[u8], names: &[&str]) -> bool {
    if body.contains(&b'\\') {
        let Ok(head) = serde_json::from_slice::<Head<'_>>(body) else {
            // Not JSON (or not an object): the full parse refuses it.
            return true;
        };
        let named = [head.method, head.event]
            .into_iter()
            .flatten()
            .any(|name| names.contains(&name.as_ref()));
        let ours = head
            .id
            .is_some_and(|id| id.get().starts_with(&format!("\"{ID_PREFIX}")));
        return named || ours;
    }
    body.iter().enumerate().any(|(at, &byte)| {
        if byte != b'"' {
            return false;
        }
        let rest = &body[at + 1..];
        rest.starts_with(ID_PREFIX.as_bytes())
            || names.iter().any(|name| {
                rest.strip_prefix(name.as_bytes())
                    .is_some_and(|tail| tail.first() == Some(&b'"'))
            })
    })
}

/// SIGTERM, SIGINT and SIGHUP at their default action and unblocked,
/// whatever the exec'ing process left: the IDE's SIGTERM must end the
/// proxy, so the guard reaps its children.
fn signals() {
    // SAFETY: plain libc calls on a set this function owns; resetting a
    // disposition to SIG_DFL installs no handler.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::signal(signal, libc::SIG_DFL);
            libc::sigaddset(&raw mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut());
    }
}

pub(crate) fn run(dart: &Path, args: &[String]) -> u8 {
    signals();
    if super::legacy::speaks(args) {
        run_with::<Legacy>(dart, args, std::io::stdin(), std::io::stdout())
    } else {
        run_with::<Lsp>(dart, args, std::io::stdin(), std::io::stdout())
    }
}

/// [`run`] between the IDE's `input` and `output`.
pub(super) fn run_with<W: Wire>(
    dart: &Path,
    args: &[String],
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
) -> u8 {
    let (argv, odd) = W::command(args);
    let mut child = match Command::new(dart)
        .args(&argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            eprintln!(
                "dartq ide proxy: cannot start {} language-server: {error}",
                dart.display()
            );
            return 1;
        }
    };
    let pid = child.id();
    dartq_toolchain::guard::watch(pid, "language_server");
    let session = Arc::new(Session {
        state: Mutex::new(State::<W>::default()),
        changed: Condvar::new(),
        writer: Mutex::new(child.stdin.take()),
        fresh: Mutex::new(None),
        queries: Mutex::new(()),
        sdk: Sdk::of_dart(dart),
        sequence: AtomicU64::new(0),
        pid,
        exited: AtomicBool::new(false),
        out: Mutex::new(Box::new(std::io::BufWriter::new(output))),
    });
    if !odd.is_empty() {
        session.refuse(format!("the server runs with {}", odd.join(" ")));
    }
    // The argument reads the file watchers `package:watcher` runs on these
    // two; elsewhere it polls, on another schedule.
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        session.refuse("the server's file watcher on this platform was not read for this proof");
    }
    match &session.sdk {
        None => session.refuse("the IDE's SDK is not recognized"),
        Some(sdk) if !W::VERIFIED.contains(&(sdk.version.0, sdk.version.1)) => session.refuse(
            format!("Dart {} is not a verified {} server", sdk.version, W::NAME),
        ),
        Some(sdk) => {
            session.state.lock().line =
                super::lsp_plugins::Line::of((sdk.version.0, sdk.version.1));
        }
    }
    watch_parent(&session);
    let stdout = child.stdout.take().expect("piped stdout");
    let downstream = {
        let session = Arc::clone(&session);
        std::thread::spawn(move || server_to_ide(&session, stdout))
    };
    {
        let session = Arc::clone(&session);
        std::thread::spawn(move || {
            ide_to_server(&session, input);
            // The IDE is gone: the server gets its stdin's end, and the
            // tree goes if it does not take the hint.
            *session.writer.lock() = None;
            session.kill_after(EXIT_GRACE);
        });
    }
    let status = child.wait();
    session.exited.store(true, Ordering::SeqCst);
    if let Some(offload) = session.state.lock().offload.take() {
        offload.stop();
    }
    crate::sidecar::host::join_retired();
    unregister(&session);
    let _ = downstream.join();
    match status {
        Ok(status) => status
            .code()
            .map(|code| code as u8)
            .or_else(|| {
                use std::os::unix::process::ExitStatusExt as _;
                status
                    .signal()
                    .map(|signal| 128u8.wrapping_add(signal as u8))
            })
            .unwrap_or(1),
        Err(_) => 1,
    }
}

/// When the proxy's parent (the IDE, which the trampoline `execv`ed into
/// it from) dies, the proxy is reparented, and the server goes — the
/// proxy's exit follows the server's, the sidecar's host with it. The
/// guard ([`dartq_toolchain::guard`]) covers the proxy's own death.
fn watch_parent<W: Wire>(session: &Arc<Session<W>>) {
    let session = Arc::clone(session);
    // SAFETY: getppid has no preconditions and cannot fail.
    let parent = unsafe { libc::getppid() };
    std::thread::spawn(move || {
        while !session.exited.load(Ordering::SeqCst) {
            std::thread::sleep(PARENT_POLL);
            // SAFETY: as above.
            if unsafe { libc::getppid() } != parent {
                dartq_toolchain::proc::kill_tree(session.pid);
                return;
            }
        }
    });
}

fn ide_to_server<W: Wire>(session: &Arc<Session<W>>, input: impl Read) {
    let mut reader = BufReader::new(input);
    loop {
        let body = match W::read(&mut reader) {
            Ok(Frame::Message(body)) => body,
            Ok(Frame::Eof) | Err(_) => return,
            Ok(Frame::Garbage(raw)) => {
                session.refuse(format!("the IDE's traffic is not {}-framed", W::NAME));
                let mut writer = session.writer.lock();
                if let Some(stdin) = writer.as_mut() {
                    let _ = stdin.write_all(&raw);
                    let _ = std::io::copy(&mut reader, stdin);
                }
                return;
            }
        };
        let mut writer = session.writer.lock();
        let effect = session.guarded(Effect::Forward, || W::ide_message(&session.state, &body));
        session.changed.notify_all();
        let mut body: Vec<u8> = body;
        let mut inject = Vec::new();
        match effect {
            Effect::Forward => {}
            Effect::Baseline { roots, excluded } => {
                inject = session.guarded(Vec::new(), || baseline(session, &roots, &excluded));
            }
            Effect::Audit(excluded) => session.guarded((), || audit(session, &excluded)),
            Effect::Shutdown => session.kill_after(SHUTDOWN_GRACE),
            Effect::Rewrite(bytes) => body = bytes,
            Effect::Ask { id, requests } => ask(session, id, requests),
        }
        let Some(stdin) = writer.as_mut() else {
            return;
        };
        let (before, after) = if W::OVERLAY_AFTER {
            (Vec::new(), inject)
        } else {
            (inject, Vec::new())
        };
        let written = before
            .iter()
            .chain(std::iter::once(&body))
            .chain(after.iter())
            .try_for_each(|frame| W::write(stdin, frame));
        if written.is_err() {
            return;
        }
        drop(writer);
        let failed = session.state.lock().fallback.take();
        if let Some(reason) = failed {
            fallback(session, &reason);
        }
    }
}

fn server_to_ide<W: Wire>(session: &Arc<Session<W>>, stdout: std::process::ChildStdout) {
    let mut reader = BufReader::new(stdout);
    loop {
        match W::read(&mut reader) {
            Ok(Frame::Message(body)) => {
                let mut out = session.out.lock();
                if session.guarded(false, || hold(session, &body)) {
                    if reader.buffer().is_empty() && out.flush().is_err() {
                        break;
                    }
                    continue;
                }
                let forward = session.guarded(true, || W::server_message(&session.state, &body));
                let extra = std::mem::take(&mut session.state.lock().outbox);
                session.changed.notify_all();
                if forward && W::write(&mut *out, &body).is_err() {
                    break;
                }
                if extra
                    .iter()
                    .any(|frame| W::write(&mut *out, frame).is_err())
                {
                    break;
                }
                // A burst goes out in one write; the last of it at once.
                if reader.buffer().is_empty() && out.flush().is_err() {
                    break;
                }
            }
            Ok(Frame::Garbage(raw)) => {
                session.refuse(format!("the server's traffic is not {}-framed", W::NAME));
                let mut out = session.out.lock();
                let _ = out.write_all(&raw);
                let _ = out.flush();
                let _ = std::io::copy(&mut reader, &mut *out);
                break;
            }
            Ok(Frame::Eof) | Err(_) => break,
        }
    }
    let _ = session.out.lock().flush();
    session.state.lock().closed = true;
    session.changed.notify_all();
}

/// Before the message the server first reads the workspace for: the
/// freshness baseline over `folders`, the audit of the folders the IDE
/// `excluded`, the plugin offload, then the folders' endpoints. Returns
/// the frames that set the server's options overlay when the plugins
/// moved to the sidecar.
fn baseline<W: Wire>(
    session: &Arc<Session<W>>,
    folders: &[PathBuf],
    excluded: &[PathBuf],
) -> Vec<Vec<u8>> {
    let Some(sdk) = session.sdk.clone() else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for folder in folders {
        match std::fs::canonicalize(folder) {
            Ok(root) => roots.push(root),
            Err(error) => {
                session.refuse(format!("{}: {error}", folder.display()));
                return Vec::new();
            }
        }
    }
    roots.sort();
    roots.dedup();
    if roots.is_empty() {
        session.refuse("the IDE opened no workspace folder");
        return Vec::new();
    }
    for dir in excluded {
        if let Some(reason) = analyzed_yet_excluded(&roots, dir) {
            session.refuse(reason);
        }
    }
    // A workspace whose options configure plugins the sidecar does not
    // take refuses for the session's life: it gets no watcher and no
    // walk. The check reads the options chain alone, and stops at the
    // first plugin.
    let mut free: Vec<(PathBuf, bool)> = folders
        .iter()
        .map(|folder| {
            let free = crate::sidecar::admit::plugin_free(std::slice::from_ref(folder));
            (folder.clone(), free)
        })
        .collect();
    let candidate = matches!(free.as_slice(), [(_, false)]) && roots.len() == 1;
    let mut frames = Vec::new();
    if candidate || free.iter().any(|(_, free)| *free) {
        let mut freshness = Freshness::new(&roots, None, &crate::sdk_home(&sdk.root));
        let diff = freshness.check(&roots);
        match super::inputs::Inputs::of(&freshness) {
            Ok(inputs) => session.state.lock().inputs = inputs,
            Err(reason) => session.refuse(reason),
        }
        // The state's lock ends with the statement: `refuse` takes it.
        let differ = paths_differ(&freshness, &diff.moved, &session.state.lock().inputs);
        if let Some(reason) = differ {
            session.refuse(reason);
        }
        if candidate {
            match offload_for::<W>(session, &roots[0], &freshness, excluded, &sdk) {
                Ok(Some(inject)) => {
                    frames.push(inject);
                    free[0].1 = true;
                }
                Ok(None) => {}
                Err(reason) => session.state.lock().offload_refused = Some(reason),
            }
        }
        if free.iter().any(|(_, free)| *free) {
            session.state.lock().accumulate(diff);
            *session.fresh.lock() = Some((freshness, roots));
        }
    }
    register(session, &free, &sdk);
    if session.state.lock().offload.is_some() {
        poll(session);
    }
    frames
}

/// Moves `root`'s plugins to a sidecar when the protocol and the
/// admission allow: the sidecar starts, and the frame that blanks the
/// server's options overlay is returned.
fn offload_for<W: Wire>(
    session: &Arc<Session<W>>,
    root: &Path,
    freshness: &Freshness,
    excluded: &[PathBuf],
    sdk: &Sdk,
) -> Result<Option<Vec<u8>>, String> {
    if let Some(reason) = session.state.lock().wire.offload_refusal() {
        return Err(reason);
    }
    let roots = [root.to_path_buf()];
    let nested =
        crate::sidecar::admit::nested_in(freshness.snapshot(), &roots, &freshness.plan().links);
    let Some(admitted) = offload::admit(root, nested, sdk)? else {
        return Ok(None);
    };
    let options = admitted.plan.options.clone();
    let overlay = admitted.plan.overlay.clone();
    let offload = Offload::start(
        admitted,
        roots.to_vec(),
        excluded.to_vec(),
        sdk.clone(),
        true,
        events(session),
    );
    let mut state = session.state.lock();
    state.offload = Some(offload);
    Ok(Some(W::set_options(&mut state, &options, &overlay)))
}

/// The sidecar's events, folded into the session.
fn events<W: Wire>(session: &Arc<Session<W>>) -> offload::Events {
    let weak = Arc::downgrade(session);
    Arc::new(move |event| {
        let Some(session) = weak.upgrade() else {
            return;
        };
        session.guarded((), || match event {
            Event::Errors(path, list) => {
                republish(&session, |plugins| {
                    store(plugins, path.clone(), list);
                    vec![path]
                });
            }
            Event::Replace(lists) => republish(&session, |plugins| {
                let mut paths: Vec<PathBuf> = plugins.keys().cloned().collect();
                plugins.clear();
                for (path, list) in lists {
                    paths.push(path.clone());
                    store(plugins, path, list);
                }
                paths.sort();
                paths.dedup();
                paths
            }),
            Event::Removed(paths) => republish(&session, |plugins| {
                paths
                    .into_iter()
                    .filter(|path| plugins.remove(path).is_some())
                    .collect()
            }),
            Event::Ready => {}
            Event::Fault(reason) => fallback(&session, &reason),
        });
        session.changed.notify_all();
    })
}

/// Keeps the server's response to a request the sidecar answers too;
/// whether it was one. Only read while such a request is pending.
fn hold<W: Wire>(session: &Session<W>, body: &[u8]) -> bool {
    let mut state = session.state.lock();
    if state.held.is_empty() {
        return false;
    }
    let Ok(head) = serde_json::from_slice::<Head<'_>>(body) else {
        return false;
    };
    if head.method.is_some() || head.event.is_some() {
        return false;
    }
    let Some(id) = head.id.map(|id| id.get().trim().to_owned()) else {
        return false;
    };
    match state.held.get_mut(&id) {
        Some(slot @ None) => {
            *slot = Some(body.to_vec());
            drop(state);
            session.changed.notify_all();
            true
        }
        _ => false,
    }
}

/// Answers the IDE's request `id` with the sidecar: the host's answers
/// to `requests`, started now, wait for the server's response and then
/// at most [`offload::PLUGIN_WAIT`] more — the stock server's wait for
/// its plugins after its own work (`waitForResponses`); what comes later
/// counts for nothing, as there.
fn ask<W: Wire>(session: &Arc<Session<W>>, id: String, requests: Vec<(&'static str, Value)>) {
    let host = session
        .state
        .lock()
        .offload
        .as_ref()
        .and_then(|offload| offload.host());
    let count = requests.len();
    let (send, results) = std::sync::mpsc::channel();
    if let Some(host) = host {
        for (index, (method, params)) in requests.into_iter().enumerate() {
            let (host, send) = (Arc::clone(&host), send.clone());
            std::thread::spawn(move || {
                let result = Offload::ask(&host, method, params, SETTLE);
                let _ = send.send((index, result));
            });
        }
    }
    drop(send);
    let session = Arc::clone(session);
    std::thread::spawn(move || {
        let response = {
            let waited = session.wait(Instant::now() + Duration::from_hours(1), |state| {
                state.held.get(&id).is_none_or(Option::is_some)
            });
            match waited {
                Ok(mut state) => state.held.remove(&id).flatten(),
                Err(_) => {
                    session.state.lock().held.remove(&id);
                    None
                }
            }
        };
        let Some(response) = response else { return };
        let deadline = Instant::now() + offload::PLUGIN_WAIT;
        let mut answers = vec![None; count];
        for _ in 0..count {
            match results.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok((index, answer)) => answers[index] = answer,
                Err(_) => break,
            }
        }
        let merged = session.guarded(None, || W::merge(&session.state, &id, &response, answers));
        let frame = merged.unwrap_or(response);
        let mut out = session.out.lock();
        if W::write(&mut *out, &frame).is_ok() {
            let _ = out.flush();
        }
    });
}

/// `path`'s lines as the server reads the file: the IDE's document, else
/// the disk.
pub(super) fn lines_of<W>(state: &State<W>, path: &Path) -> Option<Arc<LineInfo>> {
    let text = match state
        .docs
        .values()
        .find(|doc| doc.path.as_deref() == Some(path))
    {
        Some(doc) => doc.text.clone(),
        None => text::decode(&read_stable(path)?)?,
    };
    Some(Arc::new(LineInfo::of(&text)))
}

/// Keeps a non-empty list; an empty one drops the file's.
fn store(plugins: &mut Lists, path: PathBuf, list: Box<serde_json::value::RawValue>) {
    let empty = list
        .get()
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .eq(*b"[]");
    if empty {
        plugins.remove(&path);
    } else {
        plugins.insert(path, list);
    }
}

/// Applies `change` to the plugin lists and shows the IDE every file it
/// names, under the out lock so no stale merge overtakes a fresher one.
fn republish<W: Wire>(session: &Session<W>, change: impl FnOnce(&mut Lists) -> Vec<PathBuf>) {
    let mut out = session.out.lock();
    let mut state = session.state.lock();
    if state.offload.is_none() && state.offload_fault.is_none() {
        return;
    }
    let paths = change(&mut state.plugins);
    let frames: Vec<Vec<u8>> = paths
        .iter()
        .filter_map(|path| W::publish(&mut state, path))
        .collect();
    drop(state);
    for frame in frames {
        if W::write(&mut *out, &frame).is_err() {
            return;
        }
    }
    let _ = out.flush();
}

/// The sidecar cannot serve (`reason` says why: its host faulted or
/// exited, or the options no longer admit it): the server gets its
/// options file back and rebuilds its contexts with the plugins, the IDE sees the
/// server's own lists again, and the session's plugin workspace refuses
/// queries. The server's plugin isolate then publishes as stock.
fn fallback<W: Wire>(session: &Session<W>, reason: &str) {
    let offload = {
        let mut state = session.state.lock();
        let Some(offload) = state.offload.take() else {
            return;
        };
        state.offload_fault = Some(reason.to_owned());
        offload
    };
    offload.stop();
    let id = session.next_id();
    {
        let mut writer = session.writer.lock();
        let frames = W::withdraw(
            &mut session.state.lock(),
            &offload.admitted.plan.options,
            &id,
        );
        if let Some(stdin) = writer.as_mut() {
            for frame in frames {
                if W::write(stdin, &frame).is_err() {
                    break;
                }
            }
            let _ = stdin.flush();
        }
    }
    republish(session, |plugins| {
        let paths = plugins.keys().cloned().collect();
        plugins.clear();
        paths
    });
}

/// The background half of the sidecar's input sync: the watcher's news
/// handed on every [`offload::POLL`] while no query runs (a query checks
/// itself), until the sidecar stops.
fn poll<W: Wire>(session: &Arc<Session<W>>) {
    let weak = Arc::downgrade(session);
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(offload::POLL);
            let Some(session) = weak.upgrade() else {
                return;
            };
            if session.state.lock().offload.is_none() || session.exited.load(Ordering::SeqCst) {
                return;
            }
            if let Some(_serial) = session.queries.try_lock() {
                let _ = session.guarded(Ok(false), || check(&session));
            }
        }
    });
}

/// The disk's news for the sidecar: changed Dart files as `MODIFY`,
/// files that appeared or vanished as watch events, and an analyzer
/// input that moved (or a plugin source) as a new admission — a host
/// restarted over the new plan, the options overlay rewritten, or the
/// plugins given back to the server.
fn sync<W: Wire>(session: &Arc<Session<W>>, diff: &Diff) {
    let Some(offload) = session.state.lock().offload.clone() else {
        return;
    };
    let moved: HashSet<&PathBuf> = diff.moved.iter().collect();
    offload.modified(
        diff.changed
            .iter()
            .filter(|path| !moved.contains(path))
            .cloned()
            .collect(),
    );
    offload.moved(diff.moved.clone());
    if !(diff.inputs || offload.admitted.inputs.moved()) {
        return;
    }
    let Some(sdk) = session.sdk.clone() else {
        return;
    };
    let root = offload.included[0].clone();
    let nested = session
        .fresh
        .lock()
        .as_ref()
        .and_then(|(freshness, roots)| {
            crate::sidecar::admit::nested_in(freshness.snapshot(), roots, &freshness.plan().links)
        });
    let admitted = match offload::admit(&root, nested, &sdk) {
        Ok(Some(admitted)) => admitted,
        Ok(None) => {
            return fallback(
                session,
                "the workspace's options no longer configure plugins",
            );
        }
        Err(reason) => return fallback(session, &reason),
    };
    // Whatever moved, the server rebuilt (or will rebuild) its contexts
    // off its own watcher, and the stock isolate is handed the roots
    // again: the host restarts over the new plan, its first analysis
    // replacing every list at once.
    let options = admitted.plan.options.clone();
    let overlay = admitted.plan.overlay.clone();
    let blanked_moved = overlay != offload.admitted.plan.overlay;
    let next = Offload::start(
        admitted,
        offload.included.clone(),
        offload.excluded(),
        sdk,
        false,
        events(session),
    );
    offload.stop();
    let id = session.next_id();
    let mut writer = session.writer.lock();
    let mut state = session.state.lock();
    state.offload = Some(next);
    // The server's watcher rebuild may have read the old overlay: the
    // new one goes in, then one more rebuild reads it.
    if blanked_moved && !state.open(&options) {
        let mut frames = vec![W::set_options(&mut state, &options, &overlay)];
        frames.push(W::reanalyze(&id));
        drop(state);
        if let Some(stdin) = writer.as_mut() {
            for frame in frames {
                let _ = W::write(stdin, &frame);
            }
            let _ = stdin.flush();
        }
    }
}

/// Refuses for every `excluded` folder [`analyzed_yet_excluded`] finds
/// inside the baseline's roots.
fn audit<W: Wire>(session: &Session<W>, excluded: &[PathBuf]) {
    if let Some(offload) = &session.state.lock().offload {
        offload.set_excluded(excluded.to_vec());
    }
    let roots = match &*session.fresh.lock() {
        Some((_, roots)) => roots.clone(),
        // A plugin workspace takes no baseline and refuses anyway.
        None => return,
    };
    for dir in excluded {
        if let Some(reason) = analyzed_yet_excluded(&roots, dir) {
            session.refuse(reason);
        }
    }
}

/// Why an IDE-excluded `dir` makes the IDE's coverage differ from
/// `dart analyze`'s, if it does. The 3.12 server hands the IDE's
/// exclusions to its contexts as `excludedPaths` (LSP:
/// `_refreshAnalysisRoots`, a relative entry joined to the workspace
/// folder and normalized, no glob meaning; classic:
/// `analysis.setAnalysisRoots`), so a file under one goes unanalyzed
/// (`ContextRootImpl._isExcluded`). The 3.13 server no longer does
/// (`ContextManagerImpl._createAnalysisContexts` builds its collection
/// from `includedPaths` alone; the exclusions only filter what the
/// notification manager passes on of plugin results, `_isIncluded`): its
/// contexts are `dart analyze`'s whatever the IDE excludes, so no rule
/// below is needed there, and refusing by them is merely conservative —
/// which is why the 3.12 rules serve both lines unchanged, the 3.13
/// analyzer's own glob and `excludePatterns` semantics included. No
/// difference arises when any of these holds, each read off the 3.12
/// analyzer:
///
/// * **(a) hidden.** A component of `dir` below the root is dot-named:
///   the analyzer skips every path with such a component below its
///   context root (`_isExcluded`), and finds no context root inside a
///   dot folder (`ContextLocator._createContextRootsIn`), so nothing
///   there is analyzed either way.
/// * **(b) excluded by the options.** Every file under `dir` the analyzer
///   would analyze — a Dart file, `pubspec.yaml`, `analysis_options.yaml`
///   or `AndroidManifest.xml`, outside dot-named entries — is excluded by
///   the `analyzer: exclude:` globs of the nearest `analysis_options.yaml`
///   at or above `dir` (in the root, or the one governing it): the file,
///   or a folder on its way down from the options file's folder, matches
///   one ([`super::glob`]: `_getExcludedGlobs`, `LocatedGlob.matches`,
///   `package:glob`). That file's globs belong to the context `dir` is
///   analyzed in — as the context root's own or, nested in the same root,
///   added to it (`_createContextRoots` "Add excluded globs only if we
///   found a new options file") — and only its own list is read: the
///   effective one holds at least it whatever it includes. A walk that
///   cannot read a folder proves nothing; neither does a glob that
///   matches the root itself (`_isExcluded` ignores those) or one that
///   does not parse.
/// * **(c) empty.** (b) with no globs: `dir` holds no such file; a path
///   that does not exist excludes nothing yet, and one that appears is a
///   shape change.
fn analyzed_yet_excluded(roots: &[PathBuf], dir: &Path) -> Option<String> {
    let root = roots.iter().find(|root| dir.starts_with(root))?;
    let hidden = dir
        .strip_prefix(root)
        .expect("under the root")
        .components()
        .any(|part| part.as_os_str().as_encoded_bytes().first() == Some(&b'.'));
    if hidden || !holds_analyzed(dir, options_globs(root, dir).as_ref()) {
        return None;
    }
    Some(format!(
        "{} is excluded from the IDE's analysis but holds files `dart analyze` analyzes",
        dir.display()
    ))
}

/// The exclusions of (b): the nearest options file's folder at or above
/// `dir` and its globs, those matching `root` itself left out.
fn options_globs(root: &Path, dir: &Path) -> Option<(PathBuf, Vec<super::glob::Glob>)> {
    let options = dir
        .ancestors()
        .map(|folder| folder.join("analysis_options.yaml"))
        .find(|options| options.is_file())?;
    let base = options.parent().expect("a file in a folder").to_path_buf();
    let yaml: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(&options).ok()?).ok()?;
    let entries = yaml
        .get("analyzer")
        .and_then(|analyzer| analyzer.get("exclude"))
        .and_then(serde_yaml::Value::as_sequence)?;
    let root_relative = relative(&base, root);
    let globs = entries
        .iter()
        .filter_map(serde_yaml::Value::as_str)
        .flat_map(super::glob::excluded_globs)
        .flatten()
        .filter(|glob| {
            root_relative
                .as_deref()
                .is_none_or(|rel| !glob.matches(rel))
        })
        .collect();
    Some((base, globs))
}

/// Why the IDE, which includes only `folder`, may leave `aim` unanalyzed
/// where `dart analyze <aim>` analyzes it: `dart analyze` includes its aim
/// explicitly, and an included path is analyzed whatever the exclude
/// globs say about the path itself (`ContextRootImpl.isAnalyzed`: an
/// explicitly included file is analyzed; `_isExcluded` skips a glob that
/// matches an included folder), where the IDE's context leaves out every
/// folder on the way that a glob or a leading dot excludes
/// (`ContextLocator._createContextRootsIn`, `ContextRootImpl._isExcluded`).
/// Below the aim both sides apply the same globs, so the aim and the
/// folders between it and `folder` are all that differ.
fn left_out(folder: &Path, aim: &Aim) -> Option<String> {
    let path = match aim {
        Aim::Dir(path) | Aim::File(path) => path,
    };
    let rest = path.strip_prefix(folder).ok()?;
    if rest
        .components()
        .any(|part| part.as_os_str().as_encoded_bytes().first() == Some(&b'.'))
    {
        return Some(format!(
            "{} lies under a dot-named folder the IDE does not analyze",
            path.display()
        ));
    }
    path.ancestors()
        .take_while(|step| *step != folder)
        .find(|step| {
            let globs = step
                .parent()
                .and_then(|parent| options_globs(folder, parent));
            excluded_by(globs.as_ref(), step)
        })
        .map(|step| {
            format!(
                "{} is excluded by analyzer.exclude, which `dart analyze {}` overrides",
                step.display(),
                path.display()
            )
        })
}

/// Whether one of `globs` (relative to their options file's folder)
/// matches `path`.
fn excluded_by(globs: Option<&(PathBuf, Vec<super::glob::Glob>)>, path: &Path) -> bool {
    globs.is_some_and(|(base, globs)| {
        relative(base, path).is_some_and(|rel| globs.iter().any(|glob| glob.matches(&rel)))
    })
}

/// `Folder.relativeIfContains`: `path` strictly inside `base`, spelled
/// relative to it with `/`.
fn relative(base: &Path, path: &Path) -> Option<String> {
    let rest = path.strip_prefix(base).ok()?;
    let parts: Vec<&str> = rest
        .components()
        .map(|part| part.as_os_str().to_str())
        .collect::<Option<_>>()?;
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Whether `path` is, or holds outside dot-named entries, a file the
/// analyzer analyzes that `globs` (rule (b) of [`analyzed_yet_excluded`])
/// do not exclude.
fn holds_analyzed(path: &Path, globs: Option<&(PathBuf, Vec<super::glob::Glob>)>) -> bool {
    fn analyzed(name: &std::ffi::OsStr) -> bool {
        Path::new(name).extension().is_some_and(|ext| ext == "dart")
            || [
                "pubspec.yaml",
                "analysis_options.yaml",
                "AndroidManifest.xml",
            ]
            .iter()
            .any(|known| name == *known)
    }
    let excluded = |path: &Path| excluded_by(globs, path);
    // A folder above `path` the globs match excludes all of it.
    if path.ancestors().skip(1).any(&excluded) {
        return false;
    }
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_dir() {
        return path.file_name().is_some_and(analyzed) && !excluded(path);
    }
    if excluded(path) {
        return false;
    }
    let mut visited = HashSet::default();
    let mut pending = vec![path.to_path_buf()];
    while let Some(dir) = pending.pop() {
        // Followed links may loop: a folder is walked once.
        let Ok(real) = std::fs::canonicalize(&dir) else {
            continue;
        };
        if !visited.insert(real) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            // Unreadable: what the analyzer sees there is not proven.
            return true;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.as_encoded_bytes().first() == Some(&b'.') {
                continue;
            }
            let entry = entry.path();
            if excluded(&entry) {
                continue;
            }
            match std::fs::metadata(&entry) {
                Ok(meta) if meta.is_dir() => pending.push(entry),
                Ok(_) if analyzed(&name) => return true,
                _ => {}
            }
        }
    }
    false
}

/// Writes one endpoint per canonically spelled folder no live session
/// owns, all naming one socket, and starts serving it; each folder comes
/// with whether its options are plugin-free.
fn register<W: Wire>(session: &Arc<Session<W>>, folders: &[(PathBuf, bool)], sdk: &Sdk) {
    let dir = super::root();
    if super::private_dir(&dir).is_err() {
        session.refuse("cannot create the IDE endpoint directory");
        return;
    }
    linked_endpoints(session, folders, sdk);
    let ours: Vec<&(PathBuf, bool)> = folders
        .iter()
        .filter(|(folder, _)| std::fs::canonicalize(folder).is_ok_and(|real| real == *folder))
        .filter(|(folder, _)| {
            Endpoint::read(&endpoint_path(folder)).is_none_or(|endpoint| !endpoint.alive())
        })
        .collect();
    let Some((first, _)) = ours.first() else {
        return;
    };
    let socket = match socket_path(&dir, &key(first)) {
        Ok(socket) => socket,
        Err(error) => {
            session.refuse(format!("no IDE endpoint socket: {error}"));
            return;
        }
    };
    let _ = std::fs::remove_file(&socket);
    let listener = match UnixListener::bind(&socket) {
        Ok(listener) => listener,
        Err(error) => {
            session.refuse(format!("cannot bind the IDE endpoint: {error}"));
            return;
        }
    };
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600));
    }
    let pid = std::process::id();
    // Without its start time the endpoint cannot be told from a reused
    // pid: it is written anyway, saying why it cannot serve.
    let (started, fault) = match dartq_toolchain::proc::started(pid) {
        Some(started) => (started, None),
        None => {
            let fault = "cannot read the IDE proxy's process start time".to_owned();
            eprintln!("dartq ide proxy: {fault}");
            session.refuse(fault.clone());
            (0, Some(fault))
        }
    };
    for (folder, free) in ours {
        session
            .state
            .lock()
            .registered
            .insert(folder.clone(), *free);
        let endpoint = Endpoint {
            pid,
            started,
            folder: folder.clone(),
            sdk_root: sdk.root.clone(),
            sdk_version: sdk.version.to_string(),
            socket: socket.clone(),
            fault: fault.clone(),
        };
        let path = endpoint_path(folder);
        let tmp = path.with_extension(format!("json.{pid}.tmp"));
        let written = std::fs::write(&tmp, serde_json::to_vec(&endpoint).expect("serializes"))
            .and_then(|()| std::fs::rename(&tmp, &path));
        if written.is_err() {
            session.state.lock().registered.remove(folder);
        }
    }
    let session = Arc::clone(session);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let session = Arc::clone(&session);
            std::thread::spawn(move || serve(&session, stream));
        }
    });
}

/// The IDE spells a folder opened through a symbolic link as the link;
/// the server keys its diagnostics on that spelling, which no canonical
/// `dartq analyze` aim matches, so such a folder is never served. Its
/// canonical folder gets an endpoint that only says so (no socket), so
/// `dartq analyze --stats` and `dartq ide status` name the reason instead
/// of finding no session at all.
fn linked_endpoints<W: Wire>(session: &Session<W>, folders: &[(PathBuf, bool)], sdk: &Sdk) {
    let pid = std::process::id();
    let started = dartq_toolchain::proc::started(pid).unwrap_or(0);
    for (folder, _) in folders {
        let Ok(real) = std::fs::canonicalize(folder) else {
            continue;
        };
        if real == *folder
            || Endpoint::read(&endpoint_path(&real)).is_some_and(|endpoint| endpoint.alive())
        {
            continue;
        }
        let endpoint = Endpoint {
            pid,
            started,
            folder: real.clone(),
            sdk_root: sdk.root.clone(),
            sdk_version: sdk.version.to_string(),
            socket: PathBuf::new(),
            fault: Some(format!(
                "the IDE opened this folder through a symbolic link ({}); open {} itself",
                folder.display(),
                real.display()
            )),
        };
        let path = endpoint_path(&real);
        let tmp = path.with_extension(format!("json.{pid}.tmp"));
        if std::fs::write(&tmp, serde_json::to_vec(&endpoint).expect("serializes"))
            .and_then(|()| std::fs::rename(&tmp, &path))
            .is_ok()
        {
            session.state.lock().linked.push(real);
        }
    }
}

/// The bytes a unix socket path must stay under: `sun_path` holds 104
/// with its NUL on macOS and the BSDs (108 on Linux).
const SUN_PATH: usize = 104;

/// `<dir>/<key>.sock` when it fits `sun_path`, else
/// `/tmp/dartq-ide-<uid>/<key>.sock` in a directory only this user owns
/// and reads. The daemon's own relocation lands under the cache root,
/// which is exactly what is too long here.
fn socket_path(dir: &Path, key: &str) -> Result<PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};

    let socket = dir.join(format!("{key}.sock"));
    if socket.as_os_str().len() < SUN_PATH {
        return Ok(socket);
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let short = PathBuf::from(format!("/tmp/dartq-ide-{uid}"));
    match std::fs::DirBuilder::new().mode(0o700).create(&short) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("cannot create {}: {error}", short.display())),
    }
    let meta = std::fs::symlink_metadata(&short)
        .map_err(|error| format!("{}: {error}", short.display()))?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{} is not a directory private to this user",
            short.display()
        ));
    }
    Ok(short.join(format!("{key}.sock")))
}

/// Removes this session's endpoints and socket.
fn unregister<W: Wire>(session: &Session<W>) {
    let pid = std::process::id();
    let registered: Vec<PathBuf> = {
        let state = session.state.lock();
        state
            .registered
            .keys()
            .chain(&state.linked)
            .cloned()
            .collect()
    };
    for folder in registered {
        let path = endpoint_path(&folder);
        if let Some(endpoint) = Endpoint::read(&path)
            && endpoint.pid == pid
        {
            let _ = std::fs::remove_file(&endpoint.socket);
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(path.with_extension("wait"));
        }
    }
}

fn serve<W: Wire>(session: &Arc<Session<W>>, stream: UnixStream) {
    // One request line, read within bounds: a client that stalls or
    // streams without a newline holds no thread for long.
    const REQUEST_LIMIT: u64 = 1 << 20;
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
    let mut line = String::new();
    if stream.set_read_timeout(Some(REQUEST_TIMEOUT)).is_err()
        || BufReader::new(Read::take(&stream, REQUEST_LIMIT))
            .read_line(&mut line)
            .is_err()
    {
        return;
    }
    let request: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
    let answer = if let Some(folder) = request["status"].as_str() {
        session.guarded(json!({"error": "internal fault"}), || {
            status(session, Path::new(folder))
        })
    } else {
        let answer = match serde_json::from_value::<Query>(request) {
            Ok(query) => session.guarded(Err("the proxy hit an internal fault".into()), || {
                answer(session, &query)
            }),
            Err(_) => Err("an unreadable query".into()),
        };
        let answer = match answer {
            Ok((files, plugins)) => Answer {
                ok: true,
                files: Some(files),
                reason: None,
                plugins,
            },
            Err(reason) => Answer {
                ok: false,
                files: None,
                reason: Some(reason),
                plugins: false,
            },
        };
        serde_json::to_value(answer).expect("serializes")
    };
    let mut bytes = answer.to_string().into_bytes();
    bytes.push(b'\n');
    let _ = (&stream).write_all(&bytes);
}

/// The IDE's documents that name a path, with their texts.
fn documents<W: Wire>(state: &State<W>) -> Vec<(PathBuf, Vec<u16>)> {
    state
        .docs
        .values()
        .filter_map(|doc| Some((doc.path.clone()?, doc.text.clone())))
        .collect()
}

/// `dartq ide status`'s view of one folder.
fn status<W: Wire>(session: &Session<W>, folder: &Path) -> Value {
    let state = session.state.lock();
    let reasons = state.refusals_for(folder);
    let docs = documents(&state);
    let mut view = json!({
        "protocol": W::NAME,
        "answerable": reasons.is_empty(),
        "reasons": reasons,
        "first_idle": state.first_idle,
        "uncertain": state.uncertain.len(),
        "moved": state.moved.len(),
        "open": state.docs.len(),
        "inputs_changed": state.inputs_changed.is_some(),
    });
    if let Some(offload) = &state.offload {
        view["plugins"] = json!({
            "sidecar": if offload.ready() { "ready" } else { "analyzing" },
            "host": offload.host().map(|host| host.pid()),
            "files": state.plugins.len(),
        });
        if let Some((verdict, served, analyzed)) = offload.result_cache() {
            view["plugins"]["result_cache"] = json!({
                "verdict": verdict,
                "served": served,
                "analyzed": analyzed,
            });
        }
    } else if let Some(fault) = &state.offload_fault {
        view["plugins"] = json!({"sidecar": "stopped", "reason": fault});
    } else if let Some(refused) = &state.offload_refused {
        view["plugins"] = json!({"sidecar": "off", "reason": refused});
    }
    drop(state);
    let dirty = docs
        .iter()
        .filter(|(path, text)| mismatch(path, text).is_some())
        .count();
    view["dirty"] = dirty.into();
    view
}

/// Reads `path` with its stat unchanged across the read.
pub(super) fn read_stable(path: &Path) -> Option<Vec<u8>> {
    let before = stat(path)?;
    let bytes = std::fs::read(path).ok()?;
    (stat(path)? == before).then_some(bytes)
}

/// Why an IDE document cannot stand for its file, if it cannot.
fn mismatch(path: &Path, text: &[u16]) -> Option<String> {
    let Some(bytes) = read_stable(path) else {
        return Some(format!(
            "{} is unreadable or changing on disk",
            path.display()
        ));
    };
    match text::decode(&bytes) {
        None => Some(format!(
            "{} is not plain UTF-8 on disk (or starts with a BOM)",
            path.display()
        )),
        Some(disk) if disk != text => {
            Some(format!("{} has unsaved edits in the IDE", path.display()))
        }
        Some(_) => None,
    }
}

/// One query: admission, pin and settle, rows — and whether the plugin
/// rows came from the sidecar.
fn answer<W: Wire>(
    session: &Arc<Session<W>>,
    query: &Query,
) -> Result<(Vec<(String, Vec<Row>)>, bool), String> {
    let sdk = session
        .sdk
        .as_ref()
        .ok_or("the IDE's SDK is not recognized")?;
    if query.sdk_root != sdk.root || query.sdk_version != sdk.version.to_string() {
        return Err(format!(
            "the IDE runs Dart {} at {}",
            sdk.version,
            sdk.root.display()
        ));
    }
    let aims: Vec<Aim> = query.aims.iter().cloned().map(Aim::from).collect();
    if aims.iter().any(|aim| match aim {
        Aim::Dir(path) | Aim::File(path) => !path.starts_with(&query.folder),
    }) {
        return Err("an aim lies outside the workspace folder".into());
    }
    if let Some(reason) = aims.iter().find_map(|aim| left_out(&query.folder, aim)) {
        return Err(reason);
    }
    // A refusal that holds whatever the query would pin answers without
    // waiting for the query lock, which a settle may hold for long.
    let refused = session.state.lock().refusals_for(&query.folder);
    if !refused.is_empty() && refused != [super::FIRST_ANALYSIS] {
        return Err(refused.join("; "));
    }
    // The first analysis is asked about again and again by a waiting
    // client: a query that would queue behind another's settle answers it
    // at once instead.
    let _serial = if refused == [super::FIRST_ANALYSIS] {
        session
            .queries
            .try_lock()
            .ok_or_else(|| super::FIRST_ANALYSIS.to_owned())?
    } else {
        session.queries.lock()
    };
    let refused = session.state.lock().refusals_for(&query.folder);
    if refused == [super::FIRST_ANALYSIS] {
        // The client waits out the first analysis alone: a refusal the
        // query would meet once it ends is said now, and the wait skipped.
        check(session)?;
        let docs = documents(&session.state.lock());
        if let Some(reason) = docs.iter().find_map(|(path, text)| mismatch(path, text)) {
            return Err(format!("{reason}; {}", super::FIRST_ANALYSIS));
        }
    }
    if !refused.is_empty() {
        return Err(refused.join("; "));
    }
    for _ in 0..ATTEMPTS {
        check(session)?;
        let (edits, docs, uncertain, moved, reported) = {
            let state = session.state.lock();
            let reported: HashSet<PathBuf> = state.wire.reported().into_iter().collect();
            (
                state.edits,
                documents(&state),
                state.uncertain.clone(),
                state.moved.clone(),
                reported,
            )
        };
        if let Some(reason) = docs.iter().find_map(|(path, text)| mismatch(path, text)) {
            return Err(reason);
        }
        let open: HashSet<&PathBuf> = docs.iter().map(|(path, _)| path).collect();
        let mut pins = Vec::new();
        // A moved file is pinned even while the IDE holds it: the IDE's
        // own open may not have added it to its context (the wire pins it
        // under the IDE's document).
        for path in uncertain.union(&moved) {
            let moved = moved.contains(path);
            if moved || !open.contains(path) {
                pins.push(pin(path, moved)?);
            }
        }
        // Every round pins one file that is there, the server analyzes and
        // the IDE does not hold, so the change starts an analysis whose
        // end the settle can wait for.
        if !pins.iter().any(|pin| {
            reported.contains(&pin.path) && !open.contains(&pin.path) && pin.text.is_some()
        }) {
            let anchor = anchor(session, &query.folder, &open, &reported)?;
            if !pins.iter().any(|pin| pin.path == anchor) {
                pins.push(pin(&anchor, false)?);
            }
        }
        // Linux's watcher decides a lone deletion when it reads the event
        // and hands it on through a timer: a pin of a file that moved goes
        // behind a round trip issued after the pin's read, past which that
        // hand-on is queued ahead of the pin ([`super`]'s "Moved files").
        // Tests take it everywhere, so a macOS run drives it too.
        let barrier = cfg!(any(target_os = "linux", test))
            && pins
                .iter()
                .any(|pin| uncertain.contains(&pin.path) || moved.contains(&pin.path));
        let settled = if barrier { W::barrier(session) } else { Ok(()) };
        if let Err(error) = settled.and_then(|()| W::settle(session, &pins)) {
            if error == UNSETTLED {
                session.state.lock().unsettled = Some(Instant::now());
            }
            return Err(error);
        }
        let moved = check(session)?;
        if moved || session.state.lock().edits != edits {
            continue;
        }
        {
            let mut state = session.state.lock();
            for pin in &pins {
                state.uncertain.remove(&pin.path);
                state.moved.remove(&pin.path);
            }
        }
        // The plugin sidecar takes appearances and vanishings as watch
        // events ([`sync`]); it re-reads the files that are there.
        let pinned: Vec<PathBuf> = pins
            .iter()
            .filter(|pin| pin.text.is_some())
            .map(|pin| pin.path.clone())
            .collect();
        // The offsets come from the texts this round proved: the open
        // documents compared to disk, the pins the server re-read.
        let mut texts: HashMap<PathBuf, Vec<u16>> = docs.into_iter().collect();
        for Pin { path, text, .. } in pins {
            if let Some(text) = text {
                texts
                    .entry(path)
                    .or_insert_with(|| text.encode_utf16().collect());
            }
        }
        let mut files = W::collect(&session.state, &sdk.version, &aims, &texts)?;
        let offload = session.state.lock().offload.clone();
        if let Some(offload) = &offload {
            // The sidecar re-reads the pinned bytes after everything it
            // was sent: its answer is that round's plugin analysis, never
            // an earlier one.
            let pinned = pinned.clone();
            offload.barrier(pinned, Instant::now() + SETTLE)?;
            plugin_rows(&session.state.lock(), &aims, &mut files)?;
        }
        // Any other file was read during the collect, and the diagnostics
        // taken after the last check: a check after them proves neither
        // moved.
        if check(session)? || session.state.lock().edits != edits {
            return Err("the workspace changed while the answer was read".into());
        }
        if session.state.lock().offload_fault.is_some() {
            return Err("the plugin sidecar stopped while the answer was read".into());
        }
        return Ok((files, offload.is_some()));
    }
    Err("the workspace kept changing while the IDE settled".into())
}

/// Each covered file's plugin rows after its server rows — the order the
/// server's collector merges them in (`ResultCollector.getResults` puts
/// the server's share first, `ResultMerger.mergeAnalysisErrors`
/// concatenates).
fn plugin_rows<W: Wire>(
    state: &State<W>,
    aims: &[Aim],
    files: &mut Vec<(String, Vec<Row>)>,
) -> Result<(), String> {
    let mut at: HashMap<String, usize> = files
        .iter()
        .enumerate()
        .map(|(index, (file, _))| (file.clone(), index))
        .collect();
    for (path, list) in &state.plugins {
        if !covered(path, aims) {
            continue;
        }
        let rows = offload::rows(path, list)?;
        let file = path.to_str().ok_or("a path that is not UTF-8")?.to_owned();
        match at.get(&file) {
            Some(&index) => files[index].1.extend(rows),
            None => {
                at.insert(file.clone(), files.len());
                files.push((file, rows));
            }
        }
    }
    Ok(())
}

/// The watcher's news into the uncertain set and the sidecar; whether
/// anything moved.
fn check<W: Wire>(session: &Arc<Session<W>>) -> Result<bool, String> {
    let mut fresh = session.fresh.lock();
    let (freshness, roots) = fresh.as_mut().ok_or("the freshness baseline is missing")?;
    let diff = freshness.check(roots);
    let differ = paths_differ(freshness, &diff.moved, &session.state.lock().inputs);
    drop(fresh);
    let moved = !diff.is_empty() || !diff.touched.is_empty();
    if moved {
        sync(session, &diff);
    }
    let mut state = session.state.lock();
    state.accumulate(diff);
    // No event reports a path pubspec validation reads.
    if state.inputs_changed.is_none() {
        state.inputs_changed = state.inputs.read_moved();
    }
    if let Some(reason) = differ {
        state.refuse(reason.clone());
        return Err(reason);
    }
    if let Some(input) = &state.inputs_changed {
        return Err(inputs_changed(input));
    }
    Ok(moved)
}

/// Why the walk's paths are not provably the server's ([`super`]'s
/// "Moved files"): a symbolic link to a directory the walk followed into
/// a Dart file or an input (`inputs`) — the walk spells what lies below
/// under the link's target, the server under the link — or, around the
/// Dart files that appeared or vanished (`moved`), one that is a link,
/// lies below one or outside the walked folders, or a name the walk holds
/// in a moved file's folder that opens though the folder does not list
/// it: a case-only rename on a case-insensitive file system (or one
/// between Unicode normalizations on a normalization-insensitive one),
/// whose old spelling still opens the file. A link whose target holds
/// neither — a framework's `Versions/Current`, a `node_modules` package
/// — changes nothing either side analyzes, nor does a link while it
/// dangles: the check walks once one resolves
/// (`crate::snapshot::links_moved`), and what it reaches is judged here.
fn paths_differ(
    freshness: &Freshness,
    moved: &[PathBuf],
    inputs: &super::inputs::Inputs,
) -> Option<String> {
    let plan = freshness.plan();
    let snapshot = freshness.snapshot();
    for (target, link) in &plan.links {
        if let Some(file) = snapshot
            .under(target)
            .find(|path| path.extension().is_some_and(|ext| ext == "dart") || inputs.contains(path))
        {
            return Some(format!(
                "{} is a symbolic link to {}, which holds {}: {PATHS_DIFFER}",
                link.display(),
                target.display(),
                file.display()
            ));
        }
    }
    let mut folders: BTreeSet<&Path> = BTreeSet::new();
    for path in moved {
        let below = plan
            .links
            .iter()
            .find(|(target, link)| path.starts_with(target) || path.starts_with(link));
        if let Some((_, link)) = below {
            return Some(format!(
                "{} lies below the symbolic link {}: {PATHS_DIFFER}",
                path.display(),
                link.display()
            ));
        }
        if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Some(format!(
                "{} is a symbolic link: {PATHS_DIFFER}",
                path.display()
            ));
        }
        if !plan.walked.iter().any(|root| path.starts_with(root)) {
            return Some(format!(
                "{} lies outside the folders dartq walks: {PATHS_DIFFER}",
                path.display()
            ));
        }
        if let Some(folder) = path.parent() {
            folders.insert(folder);
        }
    }
    for folder in folders {
        // A folder that is gone holds nothing either side could open.
        let Ok(listing) = std::fs::read_dir(folder) else {
            continue;
        };
        if std::fs::canonicalize(folder).is_ok_and(|real| real != folder) {
            return Some(format!(
                "{} is reached through a symbolic link: {PATHS_DIFFER}",
                folder.display()
            ));
        }
        let listed: HashSet<std::ffi::OsString> =
            listing.flatten().map(|entry| entry.file_name()).collect();
        let unlisted = snapshot
            .children(folder)
            .chain(
                moved
                    .iter()
                    .map(PathBuf::as_path)
                    .filter(|path| path.parent() == Some(folder)),
            )
            .find(|path| {
                !path.file_name().is_some_and(|name| listed.contains(name))
                    && std::fs::symlink_metadata(path).is_ok()
            });
        if let Some(path) = unlisted {
            return Some(format!(
                "{} was renamed {FOLDED}: {PATHS_DIFFER}",
                path.display()
            ));
        }
    }
    None
}

/// One pin: `path`'s bytes as UTF-8 under a stable stat, or — for a
/// `moved` file that is not there — none.
fn pin(path: &Path, moved: bool) -> Result<Pin, String> {
    let gone = moved
        && std::fs::symlink_metadata(path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
    let text = if gone {
        None
    } else {
        let bytes = read_stable(path).ok_or_else(|| format!("{} is changing", path.display()))?;
        text::decode(&bytes).ok_or_else(|| format!("{} is not plain UTF-8", path.display()))?;
        Some(String::from_utf8(bytes).expect("decoded above"))
    };
    Ok(Pin {
        path: path.to_path_buf(),
        text,
        moved,
    })
}

/// How many pins, and how many bytes of their text, one write under the
/// writer lock carries at most: the IDE's messages wait for the lock, so
/// a large pin set (a branch switch, a code generator's output) goes in
/// chunks with the IDE's traffic between them, and no pin is refused for
/// the size of its set.
const CHUNK_PINS: usize = 64;
const CHUNK_BYTES: usize = 1 << 20;

/// `pins` in write chunks: at least one (empty when `pins` is), each
/// within [`CHUNK_PINS`] and [`CHUNK_BYTES`] unless one pin alone is
/// larger.
pub(super) fn chunks(pins: &[Pin]) -> Vec<&[Pin]> {
    let mut chunks = Vec::new();
    let (mut start, mut bytes) = (0, 0);
    for (index, pin) in pins.iter().enumerate() {
        let size = pin.text.as_ref().map_or(0, String::len);
        if index > start && (index - start == CHUNK_PINS || bytes + size > CHUNK_BYTES) {
            chunks.push(&pins[start..index]);
            (start, bytes) = (index, 0);
        }
        bytes += size;
    }
    chunks.push(&pins[start..]);
    chunks
}

/// The URI the server spells for `path` (`Uri.file`): unreserved bytes
/// and `/` as they are, everything else percent-escaped.
pub(super) fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// The file under `folder` every round pins: one the server `reported`
/// on (so it analyzes it), else any Dart file of the baseline — never one
/// the IDE holds.
fn anchor<W: Wire>(
    session: &Session<W>,
    folder: &Path,
    open: &HashSet<&PathBuf>,
    reported: &HashSet<PathBuf>,
) -> Result<PathBuf, String> {
    let fits = |path: &Path| {
        path.starts_with(folder)
            && path.extension().is_some_and(|ext| ext == "dart")
            && !open.contains(&path.to_path_buf())
    };
    if let Some(path) = reported.iter().filter(|path| fits(path)).min() {
        return Ok(path.clone());
    }
    let fresh = session.fresh.lock();
    let (freshness, _) = fresh.as_ref().ok_or("the freshness baseline is missing")?;
    freshness
        .snapshot()
        .entries()
        .map(|(path, _)| path)
        .find(|path| fits(path))
        .map(Path::to_path_buf)
        .ok_or_else(|| "no file to settle the IDE's analysis with".into())
}

/// LSP diagnostics of the files under `aims` rebuilt into rows over
/// `texts` (the proven content of the files it names) and, for any other
/// file, its bytes read now.
pub(super) fn rebuild(
    published: &HashMap<String, Vec<Value>>,
    version: &Version,
    aims: &[Aim],
    texts: &HashMap<PathBuf, Vec<u16>>,
) -> Result<Vec<(String, Vec<Row>)>, String> {
    let published: Vec<(PathBuf, &Vec<Value>)> = published
        .iter()
        .filter_map(|(uri, list)| Some((path_of_uri(uri)?, list)))
        .filter(|(path, _)| covered(path, aims))
        .collect();
    let codes = rows::table(&version.to_string());
    let mut cache: HashMap<PathBuf, Option<Arc<LineInfo>>> = HashMap::default();
    let mut lines = |path: &Path| {
        cache
            .entry(path.to_path_buf())
            .or_insert_with(|| {
                let text = match texts.get(path) {
                    Some(text) => text.clone(),
                    None => text::decode(&read_stable(path)?)?,
                };
                Some(Arc::new(LineInfo::of(&text)))
            })
            .clone()
    };
    let mut files = Vec::with_capacity(published.len());
    for (path, list) in published {
        let file: Arc<str> = path.to_str().ok_or("a path that is not UTF-8")?.into();
        let rows = list
            .iter()
            .map(|diagnostic| rows::rebuild(&file, diagnostic, &codes, &mut lines))
            .collect::<Result<Vec<_>, _>>()?;
        files.push((file.to_string(), rows));
    }
    Ok(files)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// The fast path parses every message that names a watched method,
    /// verbatim or escaped, and every response to the proxy's own
    /// requests; others go unparsed.
    #[test]
    fn the_fast_path_misses_no_watched_message() {
        let names = ["textDocument/didOpen", "server.status"];
        for body in [
            r#"{"jsonrpc":"2.0","method":"textDocument/didOpen","params":{}}"#,
            r#"{"method" : "textDocument/didOpen"}"#,
            r#"{"method":"textDocument\/didOpen","params":{}}"#,
            r#"{"method":"\u0074extDocument/didOpen"}"#,
            r#"{"event":"server.status","params":{"analysis":{"isAnalyzing":false}}}"#,
            r#"{"id":"dartq-3","result":{}}"#,
            r#"{"id":"dartq-3","result":{"text":"a\"b"}}"#,
            "not json \\",
        ] {
            assert!(wanted(body.as_bytes(), &names), "{body}");
        }
        for body in [
            r#"{"jsonrpc":"2.0","id":4,"method":"textDocument/hover","params":{}}"#,
            r#"{"id":"7","result":{"text":"server.status!"}}"#,
            r#"{"id":"7","result":{"doc":"a\"b \"textDocument/didOpen\""}}"#,
            r#"{"event":"analysis.highlights","params":{"file":"/a\\b"}}"#,
            r#"{"method":"textDocument/didOpenX"}"#,
        ] {
            assert!(!wanted(body.as_bytes(), &names), "{body}");
        }
    }

    /// `dart analyze <aim>` analyzes an aim the IDE's folder-wide context
    /// leaves out — one an exclude glob matches, or on a dot-named path —
    /// so such an aim refuses; aims the context reaches do not.
    #[test]
    fn aims_the_ides_context_leaves_out_refuse() {
        let tmp = tempfile::tempdir().expect("tmp");
        let folder = std::fs::canonicalize(tmp.path()).expect("real");
        let write = |path: &str, text: &str| {
            let path = folder.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, text).expect("write");
        };
        write(
            "analysis_options.yaml",
            "analyzer:\n  exclude:\n    - \"**/*.g.dart\"\n    - example/**\n    - packages/legacy\n",
        );
        write("lib/a.dart", "");
        write("lib/a.g.dart", "");
        write("example/lib/main.dart", "");
        write("example/analysis_options.yaml", "");
        write("packages/legacy/lib/l.dart", "");
        write("packages/ok/lib/o.dart", "");
        write(
            "packages/ok/analysis_options.yaml",
            "analyzer:\n  exclude:\n    - gen/**\n",
        );
        write("packages/ok/gen/g.dart", "");
        write(".github/x.dart", "");
        let dir = |path: &str| Aim::Dir(folder.join(path));
        let file = |path: &str| Aim::File(folder.join(path));
        for reached in [
            Aim::Dir(folder.clone()),
            dir("lib"),
            file("lib/a.dart"),
            dir("packages/ok"),
            file("packages/ok/lib/o.dart"),
        ] {
            assert_eq!(left_out(&folder, &reached), None, "{reached:?}");
        }
        for out in [
            file("lib/a.g.dart"),
            dir("example"),
            dir("example/lib"),
            dir("packages/legacy"),
            file("packages/legacy/lib/l.dart"),
            dir("packages/ok/gen"),
            file(".github/x.dart"),
            dir(".github"),
        ] {
            assert!(left_out(&folder, &out).is_some(), "{out:?}");
        }
    }

    /// An IDE-excluded folder matters only when the analyzer would read
    /// a file in it: hidden folders, folders whose every analyzed file
    /// the options' exclude globs cover, and folders with nothing
    /// analyzed do not.
    #[test]
    fn excluded_folders_matter_only_when_the_analyzer_reads_them() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        let write = |path: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            std::fs::write(path, "").expect("write");
        };
        write(".dart_tool/gen.dart");
        write(".idea/workspace.xml");
        write("build/out.txt");
        write("build/.cache/x.dart");
        write("gen/a.dart");
        write("ios/Pods/x/pubspec.yaml");
        write("out/deep/b.dart");
        write("tool/glob/c.dart");
        write("pkg/analysis_options.yaml");
        write("pkg/gen/d.dart");
        write("app/build/ios/SourcePackages/e.dart");
        write("app/build/ios/f.dart");
        write("build/lib/g.dart");
        write("codegen/a.g.dart");
        write("codegen/b.dart");
        write("models/src/m.freezed.dart");
        write("models/m.freezed.dart");
        write("sub/analysis_options.yaml");
        write("sub/lib/x.g.dart");
        write("sub/lib/y.g.dart");
        write("sub/lib/z.dart");
        std::fs::write(
            root.join("analysis_options.yaml"),
            "analyzer:\n  exclude:\n    - out/**\n    - '**/glob/**'\n    - pkg/gen\n\
             \x20   - '**/build/**'\n    - 'codegen/*.g.dart'\n    - '**/*.freezed.dart'\n",
        )
        .expect("options");
        std::fs::write(
            root.join("sub/analysis_options.yaml"),
            "analyzer:\n  exclude:\n    - 'lib/*.g.dart'\n    - analysis_options.yaml\n",
        )
        .expect("options");
        let roots = [root.clone()];
        for clean in [
            ".dart_tool",
            ".dart_tool/**",
            ".idea",
            "build/.cache",
            "**/build/**",
            "missing",
            "out",
            "out/deep",
            "tool",
            "tool/glob",
            // `**/build/**` and the `**/build` beside it, root-relative.
            "app/build",
            "app/build/ios",
            "models",
            // Relative to the package's own options file.
            "sub/lib/x.g.dart",
        ] {
            assert_eq!(
                analyzed_yet_excluded(&roots, &root.join(clean)),
                None,
                "{clean}"
            );
        }
        for different in [
            "gen",
            "gen/a.dart",
            "ios",
            // Only the nearest options file is read (the package's own,
            // listing nothing): the root's pattern is not credited.
            "pkg/gen",
            // `**/build` needs a `/` before `build`: a top-level `build`
            // under the options folder is no match (`package:glob`).
            "build",
            // `codegen/*.g.dart` covers one of the two files.
            "codegen",
            "sub/lib",
        ] {
            assert!(
                analyzed_yet_excluded(&roots, &root.join(different)).is_some(),
                "{different}"
            );
        }
        assert_eq!(
            analyzed_yet_excluded(&roots, Path::new("/elsewhere/gen")),
            None,
            "outside the roots"
        );
    }

    /// A socket path past `sun_path` moves to the per-user short
    /// directory; one that fits stays.
    #[test]
    fn long_socket_paths_relocate() {
        let short = Path::new("/c/dartq/ide");
        assert_eq!(socket_path(short, "k").expect("fits"), short.join("k.sock"));
        let long = PathBuf::from(format!("/{}", "d".repeat(120)));
        let socket = socket_path(&long, "0123456789abcdef").expect("relocates");
        assert!(socket.as_os_str().len() < SUN_PATH, "{}", socket.display());
        let dir = socket.parent().expect("a directory");
        assert!(dir.starts_with("/tmp"), "{}", dir.display());
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(dir).expect("made").permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    /// A document that does not match its file says why.
    #[test]
    fn mismatches_name_their_cause() {
        let tmp = tempfile::tempdir().expect("tmp");
        let file = tmp.path().join("a.dart");
        let utf16 = |text: &str| text.encode_utf16().collect::<Vec<u16>>();
        std::fs::write(&file, "x").expect("write");
        assert_eq!(mismatch(&file, &utf16("x")), None);
        let dirty = mismatch(&file, &utf16("y")).expect("dirty");
        assert!(dirty.contains("unsaved"), "{dirty}");
        std::fs::write(&file, b"\xEF\xBB\xBFx").expect("write");
        let bom = mismatch(&file, &utf16("x")).expect("a BOM");
        assert!(bom.contains("BOM") && !bom.contains("unsaved"), "{bom}");
        let gone = mismatch(&tmp.path().join("b.dart"), &utf16("x")).expect("gone");
        assert!(gone.contains("unreadable"), "{gone}");
    }

    #[test]
    fn file_uris_escape_like_uri_file() {
        assert_eq!(
            file_uri(Path::new("/w/a b/ü.dart")),
            "file:///w/a%20b/%C3%BC.dart"
        );
        assert_eq!(
            path_of_uri(&file_uri(Path::new("/w/a b/ü.dart"))),
            Some(PathBuf::from("/w/a b/ü.dart"))
        );
    }

    /// A settle timeout refuses every query for the cooldown, then lifts.
    #[test]
    fn a_settle_timeout_cools_down() {
        let mut state = State::<Legacy>::default();
        state.registered.insert("/w".into(), true);
        state.first_idle = Some(1);
        let base = state.refusals_for(Path::new("/w"));
        state.unsettled = Some(Instant::now());
        let mut cooling = base.clone();
        cooling.push("IDE settle timed out recently".into());
        cooling.sort();
        let mut now = state.refusals_for(Path::new("/w"));
        now.sort();
        assert_eq!(now, cooling);
        state.unsettled = Instant::now().checked_sub(UNSETTLED_COOLDOWN);
        assert_eq!(state.refusals_for(Path::new("/w")), base);
    }

    /// p50 and p99 of `samples`.
    fn percentiles(mut samples: Vec<Duration>) -> (Duration, Duration) {
        samples.sort();
        let at = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
        (at(0.5), at(0.99))
    }

    /// Ping-pong and pipelined round trips of `frames` messages through
    /// `send`/`recv` (one connected IDE end).
    fn drive(
        mut to: UnixStream,
        from: UnixStream,
        frame: &[u8],
        frames: usize,
        write: fn(&mut UnixStream, &[u8]) -> std::io::Result<()>,
        read: fn(&mut BufReader<UnixStream>) -> std::io::Result<Frame>,
    ) -> (Vec<Duration>, Duration) {
        let mut reader = BufReader::new(from);
        let mut rtts = Vec::with_capacity(frames);
        for _ in 0..frames {
            let sent = Instant::now();
            write(&mut to, frame).expect("send");
            assert!(matches!(read(&mut reader), Ok(Frame::Message(_))));
            rtts.push(sent.elapsed());
        }
        let started = Instant::now();
        let body = frame.to_vec();
        let writer = std::thread::spawn(move || {
            let mut to = std::io::BufWriter::new(to);
            for _ in 0..frames {
                write(to.get_mut(), &body).expect("send");
            }
            to.flush().expect("flush");
        });
        for _ in 0..frames {
            assert!(matches!(read(&mut reader), Ok(Frame::Message(_))));
        }
        writer.join().expect("writer");
        (rtts, started.elapsed())
    }

    /// The proxy's cost per message it need not observe: a `cat` stands in
    /// for the server, so a round trip crosses the proxy twice; the same
    /// trips straight through `cat` are the baseline.
    #[test]
    #[ignore = "a micro-benchmark; run in release with --nocapture"]
    fn forwarding_overhead() {
        let tmp = tempfile::tempdir().expect("tmp");
        let echo = tmp.path().join("echo");
        std::fs::write(&echo, "#!/bin/sh\nexec cat\n").expect("script");
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&echo, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        const FRAMES: usize = 10_000;
        let hover = br#"{"id":"1234","method":"analysis.getHover","params":{"file":"file:///w/lib/a.dart","offset":1234}}"#;
        let lsp_hover = br#"{"jsonrpc":"2.0","id":1234,"method":"textDocument/hover","params":{"textDocument":{"uri":"file:///w/lib/a.dart"},"position":{"line":12,"character":4}}}"#;
        fn line_write(to: &mut UnixStream, body: &[u8]) -> std::io::Result<()> {
            let mut line = body.to_vec();
            line.push(b'\n');
            to.write_all(&line)
        }
        fn line_read(from: &mut BufReader<UnixStream>) -> std::io::Result<Frame> {
            <Legacy as Wire>::read(from)
        }
        fn frame_write(to: &mut UnixStream, body: &[u8]) -> std::io::Result<()> {
            let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
            frame.extend_from_slice(body);
            to.write_all(&frame)
        }
        fn frame_read(from: &mut BufReader<UnixStream>) -> std::io::Result<Frame> {
            super::super::lsp::read(from)
        }
        let direct =
            |body: &[u8], write: fn(&mut UnixStream, &[u8]) -> _, read: fn(&mut _) -> _| {
                let mut child = Command::new(&echo)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .expect("cat");
                let (ide, ours) = UnixStream::pair().expect("pair");
                let (ide_in, ours_out) = UnixStream::pair().expect("pair");
                let mut stdin = child.stdin.take().expect("stdin");
                let mut stdout = child.stdout.take().expect("stdout");
                let mut ours = ours;
                std::thread::spawn(move || std::io::copy(&mut ours, &mut stdin));
                let mut ours_out = ours_out;
                std::thread::spawn(move || std::io::copy(&mut stdout, &mut ours_out));
                let result = drive(ide, ide_in, body, FRAMES, write, read);
                let _ = child.kill();
                let _ = child.wait();
                result
            };
        fn proxied<W: Wire>(
            echo: &Path,
            args: &[&str],
            body: &[u8],
            write: fn(&mut UnixStream, &[u8]) -> std::io::Result<()>,
            read: fn(&mut BufReader<UnixStream>) -> std::io::Result<Frame>,
        ) -> (Vec<Duration>, Duration) {
            let (proxy_in, ide_out) = UnixStream::pair().expect("pair");
            let (ide_in, proxy_out) = UnixStream::pair().expect("pair");
            let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
            let echo = echo.to_path_buf();
            std::thread::spawn(move || run_with::<W>(&echo, &args, proxy_in, proxy_out));
            let shutdown = ide_out.try_clone().expect("clone");
            let result = drive(ide_out, ide_in, body, FRAMES, write, read);
            let _ = shutdown.shutdown(std::net::Shutdown::Write);
            result
        }
        let report = |name: &str,
                      base: (Vec<Duration>, Duration),
                      via: (Vec<Duration>, Duration)| {
            let (b50, b99) = percentiles(base.0);
            let (p50, p99) = percentiles(via.0);
            eprintln!(
                "{name}: round trip p50 {p50:?} (direct {b50:?}), p99 {p99:?} (direct {b99:?}); \
                 extra per crossing p50 {:?} p99 {:?}; {FRAMES} pipelined: {:?} (direct {:?}), \
                 {:.0} frames/s",
                p50.saturating_sub(b50) / 2,
                p99.saturating_sub(b99) / 2,
                via.1,
                base.1,
                FRAMES as f64 / via.1.as_secs_f64()
            );
        };
        let base = direct(hover, line_write, line_read);
        let via = proxied::<Legacy>(
            &echo,
            &["language-server", "--protocol=analyzer"],
            hover,
            line_write,
            line_read,
        );
        report("legacy", base, via);
        let base = direct(lsp_hover, frame_write, frame_read);
        let via = proxied::<Lsp>(&echo, &["--lsp"], lsp_hover, frame_write, frame_read);
        report("lsp", base, via);
    }

    /// The baseline's cost at the scale of a large workspace: 20,000 Dart
    /// files over 46 packages.
    #[test]
    #[ignore = "a measurement; run in release with --nocapture"]
    fn freshness_at_scale() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        for package in 0..46 {
            let dir = root.join(format!("packages/p{package}"));
            std::fs::create_dir_all(dir.join("lib/src")).expect("dir");
            std::fs::write(dir.join("pubspec.yaml"), format!("name: p{package}\n")).expect("w");
            for file in 0..435 {
                let sub = dir.join(format!("lib/src/d{}", file / 20));
                std::fs::create_dir_all(&sub).expect("dir");
                std::fs::write(sub.join(format!("f{file}.dart")), "int x = 0;\n").expect("w");
            }
        }
        let pid = std::process::id();
        let before = dartq_toolchain::proc::tree_rss_bytes(pid);
        let started = Instant::now();
        let roots = [root.clone()];
        let mut freshness = Freshness::new(&roots, None, Path::new("/nonexistent-sdk"));
        let diff = freshness.check(&roots);
        let took = started.elapsed();
        let after = dartq_toolchain::proc::tree_rss_bytes(pid);
        let started = Instant::now();
        let again = freshness.check(&roots);
        eprintln!(
            "freshness over {} files: baseline {took:?}, RSS +{} MiB; a quiet check {:?}; \
             changed {} / {}",
            freshness.snapshot().entries().count(),
            after.saturating_sub(before) >> 20,
            started.elapsed(),
            diff.changed.len(),
            again.changed.len()
        );
        std::fs::write(
            root.join("analysis_options.yaml"),
            "plugins:\n  p: ^1.0.0\n",
        )
        .expect("w");
        let started = Instant::now();
        assert!(!crate::sidecar::admit::plugin_free(&roots));
        eprintln!("plugin check (refusing): {:?}", started.elapsed());
    }

    /// A writer the test reads back.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn session<W: Wire>(out: &Sink) -> Arc<Session<W>> {
        Arc::new(Session {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            writer: Mutex::new(None),
            fresh: Mutex::new(None),
            queries: Mutex::new(()),
            sdk: None,
            sequence: AtomicU64::new(0),
            pid: 0,
            exited: AtomicBool::new(false),
            out: Mutex::new(Box::new(out.clone())),
        })
    }

    /// A failing sidecar gives the server its plugins back: the sidecar
    /// leaves the session, every file with plugin rows is shown with the
    /// server's rows alone, and the session refuses its plugin queries.
    #[test]
    fn a_sidecar_fault_falls_back_to_the_server() {
        let out = Sink::default();
        let session = session::<Legacy>(&out);
        {
            let mut state = session.state.lock();
            state.registered.insert("/w".into(), true);
            state.offload = Some(Offload::idle(
                Path::new("/w/analysis_options.yaml"),
                &["/w"],
                &[],
            ));
            state.plugins.insert(
                "/w/a.dart".into(),
                serde_json::value::RawValue::from_string("[{}]".into()).expect("raw"),
            );
        }
        fallback(&session, "the plugin host exited");
        let state = session.state.lock();
        assert!(state.offload.is_none());
        assert!(state.plugins.is_empty());
        assert!(
            state
                .refusals_for(Path::new("/w"))
                .iter()
                .any(|reason| reason.contains("plugin sidecar stopped: the plugin host exited"))
        );
        drop(state);
        let shown: Value =
            serde_json::from_slice(out.0.lock().strip_suffix(b"\n").expect("a line"))
                .expect("JSON");
        assert_eq!(
            shown,
            json!({"event": "analysis.errors",
            "params": {"file": "/w/a.dart", "errors": []}})
        );
        // A second fault finds nothing to withdraw.
        fallback(&session, "again");
        assert_eq!(
            session.state.lock().offload_fault.as_deref(),
            Some("the plugin host exited")
        );
    }

    /// The sidecar's pushes reach the IDE merged, an empty list drops the
    /// file's rows, a replacement shows every file either side named.
    #[test]
    fn sidecar_events_republish_merged_lists() {
        let out = Sink::default();
        let session = session::<Legacy>(&out);
        session.state.lock().offload = Some(Offload::idle(
            Path::new("/w/analysis_options.yaml"),
            &["/w"],
            &[],
        ));
        let raw = |text: &str| serde_json::value::RawValue::from_string(text.into()).expect("raw");
        let events = events(&session);
        events(Event::Errors("/w/a.dart".into(), raw("[{\"code\":\"p\"}]")));
        assert!(
            session
                .state
                .lock()
                .plugins
                .contains_key(Path::new("/w/a.dart"))
        );
        events(Event::Errors("/w/a.dart".into(), raw(" [ ] ")));
        assert!(session.state.lock().plugins.is_empty());
        let mut lists = Lists::default();
        lists.insert("/w/b.dart".into(), raw("[{\"code\":\"q\"}]"));
        events(Event::Replace(lists));
        events(Event::Removed(vec!["/w/b.dart".into()]));
        let text = String::from_utf8(out.0.lock().clone()).expect("UTF-8");
        let files: Vec<String> = text
            .lines()
            .map(|line| {
                serde_json::from_str::<Value>(line).expect("JSON")["params"]["file"].to_string()
            })
            .collect();
        assert_eq!(
            files,
            [
                "\"/w/a.dart\"",
                "\"/w/a.dart\"",
                "\"/w/b.dart\"",
                "\"/w/b.dart\""
            ]
        );
        assert!(session.state.lock().plugins.is_empty());
    }

    /// The common admission rules, each refusing on its own.
    pub(in crate::ide) fn common_cases<W: Wire>() -> Vec<(&'static str, Box<dyn Fn(&mut State<W>)>)>
    {
        vec![
            (
                "unregistered",
                Box::new(|s| {
                    s.registered.clear();
                }),
            ),
            (
                "plugins",
                Box::new(|s| {
                    for free in s.registered.values_mut() {
                        *free = false;
                    }
                }),
            ),
            ("first idle", Box::new(|s| s.first_idle = None)),
            (
                "inputs",
                Box::new(|s| s.inputs_changed = Some(PathBuf::new())),
            ),
            ("sticky", Box::new(|s| s.refuse("no"))),
        ]
    }

    /// Marks `folder` registered and plugin-free, as the baseline does.
    pub(in crate::ide) fn register_folder<W: Wire>(state: &mut State<W>, folder: &str) {
        state.registered.insert(PathBuf::from(folder), true);
    }

    /// A Dart file that appears or vanishes, or is touched, waits for its
    /// pin; an input the server reads that moves refuses the session for
    /// good, naming it; one nobody reads does not.
    #[test]
    fn only_a_moved_input_sticks() {
        let mut state = State::<Lsp>::default();
        register_folder(&mut state, "/w");
        state.first_idle = Some(1);
        state.inputs = super::super::inputs::Inputs::known(rustc_hash::FxHashSet::default(), false);
        state.accumulate(Diff {
            changed: vec![PathBuf::from("/w/lib/a.dart")],
            touched: vec![PathBuf::from("/w/lib/t.dart")],
            rebuild: true,
            moved: vec![PathBuf::from("/w/lib/new.dart")],
            inputs: true,
            input_paths: vec![PathBuf::from("/w/build/app/out.yaml")],
        });
        assert_eq!(state.uncertain.len(), 2);
        assert_eq!(state.moved.len(), 1);
        let reasons = refusals(&state, "/w");
        assert!(
            !reasons.iter().any(|reason| reason.contains(INPUTS_CHANGED)),
            "{reasons:?}"
        );
        state.accumulate(Diff {
            rebuild: true,
            inputs: true,
            input_paths: vec![PathBuf::from("/w/pubspec.yaml")],
            ..Diff::default()
        });
        assert!(refusals(&state, "/w").iter().any(|reason| {
            reason.starts_with("/w/pubspec.yaml (a non-Dart analyzer input) ")
                && reason.ends_with(INPUTS_CHANGED)
        }));
        state.accumulate(Diff::default());
        assert!(state.inputs_changed.is_some(), "sticky");

        // Inputs unknown, or an input change with no path, count.
        let mut state = State::<Lsp>::default();
        state.accumulate(Diff {
            inputs: true,
            input_paths: vec![PathBuf::from("/w/build/app/out.yaml")],
            ..Diff::default()
        });
        assert!(state.inputs_changed.is_some(), "unknown inputs");
        let mut state = State::<Lsp> {
            inputs: super::super::inputs::Inputs::known(rustc_hash::FxHashSet::default(), false),
            ..State::default()
        };
        state.accumulate(Diff {
            inputs: true,
            ..Diff::default()
        });
        assert!(state.inputs_changed.is_some(), "a pathless input change");
    }

    /// Pins go in chunks of bounded count and bytes, every pin once, in
    /// order; an oversized pin is a chunk of its own; no pins is one empty
    /// chunk.
    #[test]
    fn pins_are_written_in_bounded_chunks() {
        let pin = |size: usize| Pin {
            path: PathBuf::from(format!("/w/{size}.dart")),
            text: Some("x".repeat(size)),
            moved: true,
        };
        let many: Vec<Pin> = (0..200).map(|_| pin(10)).collect();
        let sizes: Vec<usize> = chunks(&many).iter().map(|chunk| chunk.len()).collect();
        assert_eq!(
            sizes,
            [CHUNK_PINS, CHUNK_PINS, CHUNK_PINS, 200 - 3 * CHUNK_PINS]
        );
        let big = vec![pin(10), pin(CHUNK_BYTES + 1), pin(10)];
        let sizes: Vec<usize> = chunks(&big).iter().map(|chunk| chunk.len()).collect();
        assert_eq!(sizes, [1, 1, 1]);
        let heavy: Vec<Pin> = (0..4).map(|_| pin(CHUNK_BYTES / 3)).collect();
        let sizes: Vec<usize> = chunks(&heavy).iter().map(|chunk| chunk.len()).collect();
        assert_eq!(sizes, [3, 1]);
        assert_eq!(chunks(&[]).len(), 1);
    }

    /// The walk's paths are the server's around plain moves, beside links
    /// whose targets hold no Dart file or input (a framework's versions, a
    /// `node_modules` package, a dangling link) and two names differing by
    /// case where the file system holds both; not once a moved file is a
    /// link or lies below one, a followed link reaches a Dart file, or (on
    /// a case-insensitive file system) a case-only rename leaves the old
    /// spelling opening the file. Each break names its path.
    #[test]
    fn path_identity_breaks_on_links_and_folded_names() {
        let tmp = tempfile::tempdir().expect("tmp");
        let base = std::fs::canonicalize(tmp.path()).expect("real");
        let root = base.join("w");
        let outside = base.join("outside");
        std::fs::create_dir_all(root.join("lib")).expect("lib");
        std::fs::create_dir_all(&outside).expect("outside");
        std::fs::write(root.join("pubspec.yaml"), "name: w\n").expect("pubspec");
        std::fs::write(root.join("lib/a.dart"), "int a = 0;\n").expect("a");
        std::fs::write(outside.join("o.dart"), "int o = 0;\n").expect("o");
        let roots = [root.clone()];
        let fresh = || {
            let mut freshness = Freshness::new(&roots, None, Path::new("/nonexistent-sdk"));
            let _ = freshness.check(&roots);
            freshness
        };
        let inputs = super::super::inputs::Inputs::known(rustc_hash::FxHashSet::default(), false);
        let differ = |freshness: &mut Freshness| {
            let diff = freshness.check(&roots);
            paths_differ(freshness, &diff.moved, &inputs)
        };
        let mut freshness = fresh();

        std::fs::write(root.join("lib/new.dart"), "int n = 0;\n").expect("new");
        assert_eq!(differ(&mut freshness), None, "a plain new file");
        std::fs::remove_file(root.join("lib/new.dart")).expect("rm");
        assert_eq!(differ(&mut freshness), None, "a plain deletion");

        // Links into trees with no Dart file or input change nothing.
        let framework = root.join("build/macos/X.framework");
        std::fs::create_dir_all(framework.join("Versions/A/Headers")).expect("framework");
        std::fs::write(framework.join("Versions/A/Headers/x.h"), "").expect("header");
        std::fs::write(framework.join("Versions/A/Info.yaml"), "a: 1\n").expect("yaml");
        std::os::unix::fs::symlink("A", framework.join("Versions/Current")).expect("current");
        std::os::unix::fs::symlink("Versions/Current/Headers", framework.join("Headers"))
            .expect("headers");
        let store = root.join("node_modules/.pnpm/left-pad@1/node_modules/left-pad");
        std::fs::create_dir_all(&store).expect("store");
        std::fs::write(store.join("package.json"), "{}").expect("package");
        std::os::unix::fs::symlink(&store, root.join("node_modules/left-pad")).expect("pnpm");
        std::os::unix::fs::symlink(root.join("gone"), root.join("lib/dangling")).expect("dangle");
        let mut freshness = fresh();
        assert!(!freshness.plan().links.is_empty(), "links followed");
        assert_eq!(
            paths_differ(&freshness, &[], &inputs),
            None,
            "inert links at the baseline"
        );
        std::fs::write(root.join("lib/b.dart"), "int b = 0;\n").expect("b");
        assert_eq!(differ(&mut freshness), None, "a move beside inert links");
        std::fs::write(root.join("node_modules/left-pad/oops.dart"), "int x = 0;\n")
            .expect("dart below a link");
        let reason = differ(&mut freshness).expect("a Dart file below a link");
        assert!(
            reason.contains("left-pad") && reason.ends_with(PATHS_DIFFER),
            "{reason}"
        );
        std::fs::remove_file(store.join("oops.dart")).expect("rm");
        std::fs::remove_file(root.join("lib/dangling")).expect("rm");

        // Two names that differ by case: both held where the file system
        // tells them apart.
        let case_insensitive = std::fs::metadata(root.join("lib/A.dart")).is_ok();
        let mut freshness = fresh();
        if case_insensitive {
            std::fs::rename(root.join("lib/a.dart"), root.join("lib/A.dart")).expect("mv");
            let reason = differ(&mut freshness).expect("a case-only rename");
            assert!(reason.contains(FOLDED), "{reason}");
            std::fs::rename(root.join("lib/A.dart"), root.join("lib/a.dart")).expect("mv back");
        } else {
            std::fs::write(root.join("lib/A.dart"), "int b = 0;\n").expect("A");
            assert_eq!(differ(&mut freshness), None, "two names, two files");
            std::fs::remove_file(root.join("lib/A.dart")).expect("rm");
        }

        let mut freshness = fresh();
        std::os::unix::fs::symlink(outside.join("o.dart"), root.join("lib/olink.dart"))
            .expect("file link");
        let reason = differ(&mut freshness).expect("a linked file");
        assert!(reason.contains("olink.dart"), "{reason}");
        std::fs::remove_file(root.join("lib/olink.dart")).expect("rm link");

        let mut freshness = fresh();
        std::os::unix::fs::symlink(&outside, root.join("lib/odir")).expect("dir link");
        let reason = differ(&mut freshness).expect("a linked folder");
        assert!(reason.contains("lib/odir"), "{reason}");
    }

    /// An options include reached through a link to a folder inside the
    /// workspace is an input below a followed link: the session refuses
    /// from its baseline on.
    #[cfg(unix)]
    #[test]
    fn a_linked_include_breaks_path_identity_at_the_baseline() {
        let tmp = tempfile::tempdir().expect("tmp");
        let root = std::fs::canonicalize(tmp.path()).expect("real");
        std::fs::write(root.join("pubspec.yaml"), "name: w\n").expect("pubspec");
        std::fs::create_dir_all(root.join("cfg_real")).expect("dir");
        std::fs::write(root.join("cfg_real/lints.yaml"), "linter: {}\n").expect("lints");
        std::os::unix::fs::symlink("cfg_real", root.join("shared")).expect("link");
        std::fs::write(
            root.join("analysis_options.yaml"),
            "include: shared/lints.yaml\n",
        )
        .expect("options");
        let roots = [root.clone()];
        let mut freshness = Freshness::new(&roots, None, Path::new("/nonexistent-sdk"));
        let diff = freshness.check(&roots);
        let inputs = super::super::inputs::Inputs::of(&freshness).expect("watched");
        let reason = paths_differ(&freshness, &diff.moved, &inputs).expect("refused");
        assert!(
            reason.contains("lints.yaml") && reason.contains(PATHS_DIFFER),
            "{reason}"
        );
    }

    pub(in crate::ide) fn refusals<W: Wire>(state: &State<W>, folder: &str) -> Vec<String> {
        state.refusals_for(Path::new(folder))
    }
}
