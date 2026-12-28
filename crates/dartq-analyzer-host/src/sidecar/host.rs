//! One sidecar host child: the built entrypoint speaking the plugin
//! protocol over stdio lines. The server writes its notifications and
//! responses in order on one stream, so a response follows every push
//! its server sent before it. Which response completes an analysis is the
//! server's: on 0.3.14 every request's own (it analyzes before it
//! answers); on 0.3.26 only `dartq.settle`'s (`settle.dart`), which
//! [`Host::settle`] sends after the work it covers. Each method that
//! hands the host work returns once that work's analysis is complete.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

use super::build::Failure;
use crate::report::Row;

/// The bounds of the host's work, each scaled to what it carries.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// `plugin.versionCheck`: a handshake, no analysis.
    pub handshake: Duration,
    /// `analysis.setContextRoots`: the roots' whole first analysis — the
    /// main server's own first-analysis bound: a host with no byte store
    /// and no result cache yet (a new plugin source key) resolves every
    /// library itself, over 10 minutes on a 22,000-file workspace beside
    /// the main server's own first analysis, and a timeout there costs
    /// the main server's plugin run on top.
    pub analysis: Duration,
    /// An incremental request's base, plus `per_file` for each file it
    /// names — never more than a first analysis.
    pub incremental: Duration,
    pub per_file: Duration,
    /// How long a start waits for a host build in flight before the
    /// main server runs the plugins (the build lands in the background).
    pub build: Duration,
}

impl Limits {
    pub(crate) const DEFAULT: Self = Self {
        handshake: Duration::from_secs(30),
        analysis: Duration::from_hours(1),
        incremental: Duration::from_mins(1),
        per_file: Duration::from_secs(1),
        build: Duration::from_mins(5),
    };

    /// The bound of an incremental request naming `files` files.
    pub(crate) fn incremental(&self, files: usize) -> Duration {
        let files = u32::try_from(files).unwrap_or(u32::MAX);
        (self.incremental + self.per_file.saturating_mul(files)).min(self.analysis)
    }
}

/// How long `plugin.shutdown` may take before the child is killed. The
/// host answers it once its put-off result stores ran and the byte store
/// is on disk (`settle.dart`, `build.rs`'s shutdown hook): right after a
/// cold first analysis of a 23,000-library workspace that is 8 s and
/// more, and a kill before then loses the entries the next cold start
/// would serve. A host with nothing pending exits at once.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(30);
/// The stderr tail kept for a crash's reason.
const STDERR_TAIL: usize = 2048;

/// The shutdowns [`retire`] runs off their caller's thread.
static RETIRING: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(Vec::new());

/// Runs `shutdown` (a [`Host::shutdown`], with whatever must outlive the
/// host) on a thread of its own: a host replaced or stopped mid-session
/// lands its pending writes without holding up the ask or the IDE request
/// that replaced it. A process that exits first waits in
/// [`join_retired`].
pub(crate) fn retire(shutdown: impl FnOnce() + Send + 'static) {
    let mut retiring = RETIRING.lock();
    retiring.retain(|handle| !handle.is_finished());
    retiring.push(std::thread::spawn(shutdown));
}

/// Waits for every [`retire`]d shutdown, each bounded by its grace.
pub(crate) fn join_retired() {
    let retiring = std::mem::take(&mut *RETIRING.lock());
    for handle in retiring {
        let _ = handle.join();
    }
}

/// What a host started with a sink pushes, as it arrives: one file's
/// plugin `analysis.errors` list as the host spelled it, or the fault that
/// ended the host's usefulness (a crash, an unreadable push, a
/// `plugin.error`). With a sink, rows are not kept in the host.
pub(crate) enum Pushed {
    Errors(Arc<str>, Box<RawValue>),
    Fault(Failure),
}

pub(crate) type Sink = Arc<dyn Fn(Pushed) + Send + Sync>;

#[derive(Default)]
struct State {
    /// Every analyzed file's latest plugin rows.
    files: FxHashMap<Arc<str>, Vec<Row>>,
    /// The files pushed since the last [`Host::drain`].
    dirty: FxHashSet<Arc<str>>,
    /// Each answered request's result (`Value::Null` when it carried
    /// none), or its error message.
    responses: FxHashMap<u64, Result<Value, String>>,
    /// A crash, an unreadable push, or a `plugin.error`: the host's
    /// answers are no longer the oracle's.
    fault: Option<Failure>,
    stderr: String,
    /// The libraries the result cache served and analyzed in this host's
    /// life, and the counts [`Host::results`] last took.
    served: u64,
    analyzed: u64,
    taken: (u64, u64),
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    sink: Option<Sink>,
}

/// One host process. Every method takes `&self`: requests may run from
/// several threads at once (the IDE face asks for fixes while an
/// analysis request is in flight), each waiting on its own response.
pub(crate) struct Host {
    child: Mutex<Child>,
    pid: u32,
    stdin: Mutex<ChildStdin>,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    /// The paths that carry a content overlay — a vanished one must drop
    /// its overlay, or the host keeps analyzing the pushed bytes.
    overlaid: Mutex<FxHashSet<PathBuf>>,
    limits: Limits,
    /// Whether completion is `dartq.settle`'s response rather than each
    /// request's own.
    settles: bool,
    peak: AtomicU64,
}

impl Host {
    /// Spawns `command` (the program, then its arguments) with its byte
    /// store at `byte_store` (and its result
    /// cache in it when `result_cache`), then runs the
    /// handshake and the first analysis over `roots`: `plugin.versionCheck`
    /// and `analysis.setContextRoots` (one context root per included root,
    /// the context root's options file named), each under its bound in
    /// `limits`. `spawned` learns the child's pid first — the caller's
    /// handle to kill a host that outlives its bounds. Returns once that
    /// analysis answered.
    pub(crate) fn start(
        command: &[&Path],
        byte_store: &Path,
        result_cache: bool,
        settles: bool,
        sdk_root: &Path,
        roots: &[PathBuf],
        options: &Path,
        limits: Limits,
        spawned: impl FnOnce(u32),
    ) -> Result<Self, Failure> {
        let host = Self::spawn(
            command,
            byte_store,
            result_cache,
            settles,
            limits,
            None,
            spawned,
        )?;
        host.handshake(byte_store, sdk_root, roots, options)?;
        Ok(host)
    }

    /// Spawns `command` and starts reading it; [`Host::handshake`] is the
    /// first request. A `sink` takes every push and fault as it arrives
    /// (the rows are then not kept here).
    pub(crate) fn spawn(
        command: &[&Path],
        byte_store: &Path,
        result_cache: bool,
        settles: bool,
        limits: Limits,
        sink: Option<Sink>,
        spawned: impl FnOnce(u32),
    ) -> Result<Self, Failure> {
        // The file store writes its temp files straight into the
        // directory, which it never creates itself.
        std::fs::create_dir_all(byte_store)
            .map_err(|error| Failure::Transient(format!("{}: {error}", byte_store.display())))?;
        let (program, args) = command.split_first().expect("a program");
        let mut child = Command::new(program);
        child.args(args);
        child.env(super::build::BYTE_STORE_ENV, byte_store);
        if result_cache {
            child.env(super::build::RESULT_CACHE_ENV, "1");
        }
        let mut child = child
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| {
                Failure::Transient(format!("cannot start the plugin host: {error}"))
            })?;
        spawned(child.id());
        dartq_toolchain::guard::watch(child.id(), "plugin_host");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let shared = Arc::new(Shared {
            sink,
            ..Shared::default()
        });
        let reader = Arc::clone(&shared);
        std::thread::spawn(move || read_messages(stdout, &reader));
        let tail = Arc::clone(&shared);
        std::thread::spawn(move || read_stderr(stderr, &tail));
        Ok(Self {
            pid: child.id(),
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            shared,
            next_id: AtomicU64::new(0),
            overlaid: Mutex::new(FxHashSet::default()),
            limits,
            settles,
            peak: AtomicU64::new(0),
        })
    }

    /// `plugin.versionCheck` and `analysis.setContextRoots` (one context
    /// root per included root, the context root's options file named),
    /// each under its bound; returns once that analysis answered.
    pub(crate) fn handshake(
        &self,
        byte_store: &Path,
        sdk_root: &Path,
        roots: &[PathBuf],
        options: &Path,
    ) -> Result<(), Failure> {
        let limits = self.limits;
        self.call(
            "plugin.versionCheck",
            json!({
                "byteStorePath": byte_store.display().to_string(),
                "sdkPath": sdk_root.display().to_string(),
                "version": "1.0.0",
            }),
            limits.handshake,
        )?;
        let roots: Vec<Value> = roots
            .iter()
            .map(|root| {
                json!({
                    "root": root.display().to_string(),
                    "exclude": [],
                    "optionsFile": options.display().to_string(),
                })
            })
            .collect();
        let start = Instant::now();
        self.call(
            "analysis.setContextRoots",
            json!({ "roots": roots }),
            limits.analysis,
        )?;
        self.settle(limits.analysis.saturating_sub(start.elapsed()))
    }

    /// Waits until the analysis of every request answered before is
    /// complete, its pushes in: a no-op where each response already is
    /// that; else `dartq.settle`, answered once the server is quiet and
    /// every library's plugin result is the one a fresh process would
    /// push (`settle.dart`).
    pub(crate) fn settle(&self, bound: Duration) -> Result<(), Failure> {
        if !self.settles {
            return Ok(());
        }
        self.call("dartq.settle", Value::Null, bound).map(drop)
    }

    /// Hands the host the edits the main server just got — the same
    /// bytes (`None` is a file that could not be read back: its overlay
    /// drops and the host reads the disk). The re-analysis is complete
    /// at the next [`Host::settle`].
    pub(crate) fn update(&self, overlays: &[(PathBuf, Option<String>)]) -> Result<(), Failure> {
        if overlays.is_empty() {
            return Ok(());
        }
        let files: serde_json::Map<String, Value> = overlays
            .iter()
            .map(|(path, content)| {
                let overlay = match content {
                    Some(content) => {
                        self.overlaid.lock().insert(path.clone());
                        json!({"type": "add", "content": content})
                    }
                    None => {
                        self.overlaid.lock().remove(path);
                        json!({"type": "remove"})
                    }
                };
                (path.display().to_string(), overlay)
            })
            .collect();
        let bound = self.limits.incremental(overlays.len());
        self.call("analysis.updateContent", json!({ "files": files }), bound)?;
        if !self.settles {
            return Ok(());
        }
        // 0.3.26 drops an overlay equal to what the file reads as without
        // it (`_handleAnalysisUpdateContent`: `newContent != oldContent`),
        // and a removal of no overlay — and the bytes handed here are the
        // disk's, just changed. A `MODIFY` per path re-reads each through
        // the overlay, whatever upstream kept (0.3.14 changes every path).
        let paths: Vec<PathBuf> = overlays.iter().map(|(path, _)| path.clone()).collect();
        self.modified(&paths)
    }

    /// Hands the host Dart files that appeared or vanished. An appeared
    /// file is an `ADD` and a `MODIFY` both: upstream's ADD only analyzes
    /// the file itself, the MODIFY's `changeFile` re-analyzes whatever
    /// already referenced its path (a generated part, an import that was
    /// unresolved). A vanished file drops its overlay first, then its
    /// rows once the host answered. The re-analysis is complete at the
    /// next [`Host::settle`].
    pub(crate) fn moved(&self, paths: &[PathBuf]) -> Result<(), Failure> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut events = Vec::new();
        let mut removed = Vec::new();
        for path in paths {
            let spelled = path.display().to_string();
            if path.is_file() {
                events.push(json!({"type": "ADD", "path": spelled}));
                events.push(json!({"type": "MODIFY", "path": spelled}));
            } else {
                events.push(json!({"type": "REMOVE", "path": spelled}));
                removed.push(spelled);
            }
        }
        let stale: Vec<(PathBuf, Option<String>)> = paths
            .iter()
            .filter(|path| self.overlaid.lock().contains(*path) && !path.is_file())
            .map(|path| (path.clone(), None))
            .collect();
        self.update(&stale)?;
        let bound = self.limits.incremental(paths.len());
        self.call(
            "analysis.handleWatchEvents",
            json!({ "events": events }),
            bound,
        )?;
        let mut state = self.shared.state.lock();
        for file in removed {
            let file: Arc<str> = file.into();
            if state.files.remove(&file).is_some() {
                state.dirty.insert(file);
            }
        }
        Ok(())
    }

    /// Hands the host Dart files whose content changed on disk: one
    /// `MODIFY` watch event each (the server's `broadcastWatchEvent`).
    /// The re-analysis is complete at the next [`Host::settle`].
    pub(crate) fn modified(&self, paths: &[PathBuf]) -> Result<(), Failure> {
        if paths.is_empty() {
            return Ok(());
        }
        let events: Vec<Value> = paths
            .iter()
            .map(|path| json!({"type": "MODIFY", "path": path.display().to_string()}))
            .collect();
        let bound = self.limits.incremental(paths.len());
        self.call(
            "analysis.handleWatchEvents",
            json!({ "events": events }),
            bound,
        )
        .map(drop)
    }

    /// The files pushed since the last drain with their current rows
    /// (empty for a file the host dropped).
    pub(crate) fn drain(&self) -> Vec<(Arc<str>, Vec<Row>)> {
        let mut state = self.shared.state.lock();
        let dirty = std::mem::take(&mut state.dirty);
        dirty
            .into_iter()
            .map(|file| {
                let rows = state.files.get(&file).cloned().unwrap_or_default();
                (file, rows)
            })
            .collect()
    }

    /// Every file's current rows — a fresh main server's full merge.
    pub(crate) fn all(&self) -> Vec<(Arc<str>, Vec<Row>)> {
        let mut state = self.shared.state.lock();
        state.dirty.clear();
        state
            .files
            .iter()
            .map(|(file, rows)| (Arc::clone(file), rows.clone()))
            .collect()
    }

    /// The libraries the result cache served and analyzed since the last
    /// call: `(served, analyzed)`, both zero for a host without it.
    pub(crate) fn results(&self) -> (u64, u64) {
        let mut state = self.shared.state.lock();
        let (served, analyzed) = state.taken;
        state.taken = (state.served, state.analyzed);
        (state.served - served, state.analyzed - analyzed)
    }

    /// The libraries the result cache served and analyzed in this host's
    /// life: `(served, analyzed)`.
    pub(crate) fn totals(&self) -> (u64, u64) {
        let state = self.shared.state.lock();
        (state.served, state.analyzed)
    }

    /// `analysis.setPriorityFiles`: the files the host analyzes first.
    pub(crate) fn priority(&self, files: &[PathBuf]) -> Result<(), Failure> {
        let files: Vec<String> = files
            .iter()
            .map(|file| file.display().to_string())
            .collect();
        self.call(
            "analysis.setPriorityFiles",
            json!({ "files": files }),
            self.limits.handshake,
        )
        .map(drop)
    }

    /// One request's result within `bound` — `edit.getFixes`,
    /// `edit.getAssists` — or its failure.
    pub(crate) fn request(
        &self,
        method: &str,
        params: Value,
        bound: Duration,
    ) -> Result<Value, Failure> {
        self.call(method, params, bound)
    }

    /// The fault that ended this host, if one did.
    pub(crate) fn fault(&self) -> Option<Failure> {
        self.shared.state.lock().fault.clone()
    }

    /// Whether [`Host::settle`] sends `dartq.settle`.
    pub(crate) fn settles(&self) -> bool {
        self.settles
    }

    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    /// The highest RSS sampled at the end of this host's requests.
    pub(crate) fn peak(&self) -> u64 {
        self.peak.load(Ordering::Relaxed)
    }

    pub(crate) fn shutdown(&self) {
        if self.send("plugin.shutdown", Value::Null).is_ok() {
            let deadline = Instant::now() + SHUTDOWN_GRACE;
            while Instant::now() < deadline && matches!(self.child.lock().try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.kill();
    }

    pub(crate) fn kill(&self) {
        let mut child = self.child.lock();
        if matches!(child.try_wait(), Ok(None)) {
            dartq_toolchain::proc::kill_tree(self.pid);
        }
        let _ = child.wait();
    }

    fn send(&self, method: &str, params: Value) -> Result<u64, Failure> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut request = json!({"id": id.to_string(), "method": method});
        if !params.is_null() {
            request["params"] = params;
        }
        let mut line = serde_json::to_vec(&request).expect("a json value serializes");
        line.push(b'\n');
        let mut stdin = self.stdin.lock();
        stdin
            .write_all(&line)
            .and_then(|()| stdin.flush())
            .map_err(|error| {
                Failure::Transient(format!("the plugin host stopped reading: {error}"))
            })?;
        Ok(id)
    }

    /// Sends one request and waits up to `bound` for its response. A
    /// request error is the plugin's own failure; a host that never
    /// answers is killed with its tree by the caller's drop.
    fn call(&self, method: &str, params: Value, bound: Duration) -> Result<Value, Failure> {
        let id = self.send(method, params)?;
        let deadline = Instant::now() + bound;
        let mut state = self.shared.state.lock();
        let answer = loop {
            if let Some(fault) = &state.fault {
                break Err(fault.clone());
            }
            if let Some(response) = state.responses.remove(&id) {
                break response
                    .map_err(|error| Failure::Fixed(format!("{method} failed: {error}")));
            }
            if self
                .shared
                .changed
                .wait_until(&mut state, deadline)
                .timed_out()
            {
                break Err(Failure::Transient(format!(
                    "{method}: the plugin host did not answer within {} s",
                    bound.as_secs()
                )));
            }
        };
        drop(state);
        self.peak
            .fetch_max(super::tree_rss(self.pid), Ordering::Relaxed);
        answer
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.kill();
    }
}

#[derive(Deserialize)]
struct Message<'a> {
    id: Option<String>,
    event: Option<String>,
    #[serde(borrow, default)]
    params: Option<&'a RawValue>,
    #[serde(borrow, default)]
    result: Option<&'a RawValue>,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct ErrorsParams {
    file: String,
    errors: Vec<Row>,
}

fn read_messages(stdout: impl Read, shared: &Shared) {
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else { break };
        // A line that is no protocol message (a plugin writing to stdout
        // directly) carries nothing this side reads.
        let Ok(message) = serde_json::from_str::<Message<'_>>(&line) else {
            continue;
        };
        let mut state = shared.state.lock();
        let had_fault = state.fault.is_some();
        let pushed = apply(&mut state, message, shared.sink.is_some());
        let fault = (!had_fault).then(|| state.fault.clone()).flatten();
        drop(state);
        shared.changed.notify_all();
        if let Some(sink) = &shared.sink {
            if let Some((file, errors)) = pushed {
                sink(Pushed::Errors(file, errors));
            }
            if let Some(fault) = fault {
                sink(Pushed::Fault(fault));
            }
        }
    }
    let mut state = shared.state.lock();
    if state.fault.is_none() {
        let tail = state.stderr.trim().to_owned();
        state.fault = Some(Failure::Transient(if tail.is_empty() {
            "the plugin host exited".into()
        } else {
            format!("the plugin host exited: {tail}")
        }));
    }
    let fault = state.fault.clone();
    drop(state);
    shared.changed.notify_all();
    if let (Some(sink), Some(fault)) = (&shared.sink, fault) {
        sink(Pushed::Fault(fault));
    }
}

fn read_stderr(stderr: impl Read, shared: &Shared) {
    for line in BufReader::new(stderr).lines() {
        let Ok(line) = line else { break };
        let mut state = shared.state.lock();
        state.stderr.push_str(&line);
        state.stderr.push('\n');
        if state.stderr.len() > STDERR_TAIL {
            let cut = state.stderr.len() - STDERR_TAIL;
            let cut = (cut..state.stderr.len())
                .find(|&index| state.stderr.is_char_boundary(index))
                .unwrap_or(state.stderr.len());
            state.stderr.drain(..cut);
        }
    }
}

/// Applies one message; with `raw`, an `analysis.errors` push is
/// returned as the host spelled it instead of being kept.
fn apply(state: &mut State, message: Message<'_>, raw: bool) -> Option<(Arc<str>, Box<RawValue>)> {
    match message.event.as_deref() {
        Some("analysis.errors") if raw => {
            #[derive(Deserialize)]
            struct Raw<'a> {
                file: String,
                #[serde(borrow)]
                errors: &'a RawValue,
            }
            match message
                .params
                .map(|params| serde_json::from_str::<Raw<'_>>(params.get()))
            {
                Some(Ok(Raw { file, errors })) => return Some((file.into(), errors.to_owned())),
                _ => {
                    state.fault = Some(Failure::Fixed("unreadable plugin analysis.errors".into()));
                }
            }
        }
        Some("analysis.errors") => {
            match message
                .params
                .map(|raw| serde_json::from_str::<ErrorsParams>(raw.get()))
            {
                Some(Ok(ErrorsParams {
                    file,
                    errors: mut rows,
                })) => {
                    let file: Arc<str> = file.into();
                    rows.shrink_to_fit();
                    for row in &mut rows {
                        row.location.file = Arc::clone(&file);
                        row.shrink();
                    }
                    state.dirty.insert(Arc::clone(&file));
                    state.files.insert(file, rows);
                }
                other => {
                    let error = match other {
                        Some(Err(error)) => error.to_string(),
                        _ => "no params".into(),
                    };
                    state.fault = Some(Failure::Fixed(format!(
                        "unreadable plugin analysis.errors: {error}"
                    )));
                }
            }
        }
        Some("plugin.error") => {
            let params: Value = message
                .params
                .and_then(|raw| serde_json::from_str(raw.get()).ok())
                .unwrap_or_default();
            let text = params["message"].as_str().unwrap_or_default();
            state.fault = Some(Failure::Fixed(format!("plugin.error: {text}")));
        }
        Some("dartq.result") => {
            let served = message
                .params
                .and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
                .is_some_and(|params| params["served"] == true);
            if served {
                state.served += 1;
            } else {
                state.analyzed += 1;
            }
        }
        Some(_) => {}
        None => {
            if let Some(id) = message.id.and_then(|id| id.parse().ok()) {
                let response = match message.error {
                    Some(error) => Err(error["message"]
                        .as_str()
                        .unwrap_or("request failed")
                        .to_owned()),
                    None => Ok(message
                        .result
                        .and_then(|raw| serde_json::from_str(raw.get()).ok())
                        .unwrap_or(Value::Null)),
                };
                state.responses.insert(id, response);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(state: &mut State, line: &str) {
        apply(state, serde_json::from_str(line).expect("message"), false);
    }

    /// The protocol arms: a push replaces the file's rows and marks it
    /// dirty, a response lands by id, a `plugin.error` is a fault.
    #[test]
    fn plugin_messages_update_rows_responses_and_faults() {
        let mut state = State::default();
        feed(
            &mut state,
            r#"{"event":"analysis.errors","params":{"file":"/w/a.dart","errors":[{"severity":"INFO","type":"STATIC_WARNING","location":{"file":"/w/a.dart","offset":1,"length":2,"startLine":1,"startColumn":2,"endLine":1,"endColumn":4},"message":"m","code":"c","hasFix":true}]}}"#,
        );
        assert_eq!(state.files["/w/a.dart"].len(), 1);
        assert!(state.dirty.contains("/w/a.dart"));
        feed(&mut state, r#"{"id":"3","requestTime":1}"#);
        assert_eq!(state.responses.get(&3), Some(&Ok(Value::Null)));
        feed(
            &mut state,
            r#"{"id":"4","error":{"code":"PLUGIN_ERROR","message":"boom"}}"#,
        );
        assert_eq!(state.responses.get(&4), Some(&Err("boom".into())));
        assert!(state.fault.is_none());
        feed(
            &mut state,
            r#"{"event":"plugin.error","params":{"isFatal":false,"message":"bad rule","stackTrace":""}}"#,
        );
        assert_eq!(
            state.fault,
            Some(Failure::Fixed("plugin.error: bad rule".into()))
        );
    }

    /// A host that takes longer than the old 2 s grace to answer
    /// `plugin.shutdown` (its stores and byte-store writes landing) is
    /// waited for, off the caller's thread, and [`join_retired`] waits
    /// until it is gone.
    #[test]
    fn a_retired_host_lands_its_writes_before_the_process_exits() {
        let dir = tempfile::tempdir().expect("tmp");
        let landed = dir.path().join("landed");
        let script = format!("read line; sleep 3; : > '{}'; exit 0", landed.display());
        let sh = Path::new("/bin/sh");
        let host = Host::spawn(
            &[sh, Path::new("-c"), Path::new(&script)],
            &dir.path().join("store"),
            false,
            false,
            Limits::DEFAULT,
            None,
            |_| {},
        )
        .expect("spawn");
        let begun = Instant::now();
        retire(move || host.shutdown());
        assert!(begun.elapsed() < Duration::from_secs(1), "no wait");
        assert!(!landed.exists());
        join_retired();
        assert!(landed.exists(), "the writes landed before the kill");
    }
}
