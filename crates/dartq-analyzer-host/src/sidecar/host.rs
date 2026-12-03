//! One sidecar host child: the built entrypoint speaking the plugin
//! protocol over stdio lines. Requests run one at a time; a request's
//! response follows every notification it caused (the server writes
//! them in order on one stream), so a response is the request's
//! analysis complete.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::report::Row;

/// The most one request may take — the main server's own bound.
const REQUEST_TIMEOUT: Duration = Duration::from_hours(1);
/// How long `plugin.shutdown` may take before the child is killed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
/// The stderr tail kept for a crash's reason.
const STDERR_TAIL: usize = 2048;

#[derive(Default)]
struct State {
    /// Every analyzed file's latest plugin rows.
    files: FxHashMap<Arc<str>, Vec<Row>>,
    /// The files pushed since the last [`Host::drain`].
    dirty: FxHashSet<Arc<str>>,
    responses: FxHashMap<u64, Result<(), String>>,
    /// A crash, an unreadable push, or a `plugin.error`: the host's
    /// answers are no longer the oracle's.
    fault: Option<String>,
    stderr: String,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

pub(crate) struct Host {
    child: Child,
    stdin: ChildStdin,
    shared: Arc<Shared>,
    next_id: u64,
    /// The paths that carry a content overlay — a vanished one must drop
    /// its overlay, or the host keeps analyzing the pushed bytes.
    overlaid: FxHashSet<PathBuf>,
    peak: u64,
}

impl Host {
    /// Spawns `exe` with its byte store at `byte_store`, then runs the
    /// handshake and the first analysis over `roots`: `plugin.versionCheck`
    /// and `analysis.setContextRoots` (one context root per included root,
    /// the context root's options file named). Returns once that analysis
    /// answered.
    pub(crate) fn start(
        exe: &Path,
        byte_store: &Path,
        sdk_root: &Path,
        roots: &[PathBuf],
        options: &Path,
    ) -> Result<Self, String> {
        // The file store writes its temp files straight into the
        // directory, which it never creates itself.
        std::fs::create_dir_all(byte_store)
            .map_err(|error| format!("{}: {error}", byte_store.display()))?;
        let mut child = Command::new(exe)
            .env(super::build::BYTE_STORE_ENV, byte_store)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("cannot start the plugin host: {error}"))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let shared = Arc::new(Shared::default());
        let reader = Arc::clone(&shared);
        std::thread::spawn(move || read_messages(stdout, &reader));
        let tail = Arc::clone(&shared);
        std::thread::spawn(move || read_stderr(stderr, &tail));
        let mut host = Self {
            child,
            stdin,
            shared,
            next_id: 0,
            overlaid: FxHashSet::default(),
            peak: 0,
        };
        host.call(
            "plugin.versionCheck",
            json!({
                "byteStorePath": byte_store.display().to_string(),
                "sdkPath": sdk_root.display().to_string(),
                "version": "1.0.0",
            }),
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
        host.call("analysis.setContextRoots", json!({ "roots": roots }))?;
        Ok(host)
    }

    /// Hands the host the edits the main server just got — the same
    /// bytes (`None` is a file that could not be read back: its overlay
    /// drops and the host reads the disk) — and waits for the
    /// re-analysis.
    pub(crate) fn update(&mut self, overlays: &[(PathBuf, Option<String>)]) -> Result<(), String> {
        if overlays.is_empty() {
            return Ok(());
        }
        let files: serde_json::Map<String, Value> = overlays
            .iter()
            .map(|(path, content)| {
                let overlay = match content {
                    Some(content) => {
                        self.overlaid.insert(path.clone());
                        json!({"type": "add", "content": content})
                    }
                    None => {
                        self.overlaid.remove(path);
                        json!({"type": "remove"})
                    }
                };
                (path.display().to_string(), overlay)
            })
            .collect();
        self.call("analysis.updateContent", json!({ "files": files }))
    }

    /// Hands the host Dart files that appeared or vanished. An appeared
    /// file is an `ADD` and a `MODIFY` both: upstream's ADD only analyzes
    /// the file itself, the MODIFY's `changeFile` re-analyzes whatever
    /// already referenced its path (a generated part, an import that was
    /// unresolved). A vanished file drops its overlay first, then its
    /// rows once the host answered.
    pub(crate) fn moved(&mut self, paths: &[PathBuf]) -> Result<(), String> {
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
            .filter(|path| self.overlaid.contains(*path) && !path.is_file())
            .map(|path| (path.clone(), None))
            .collect();
        self.update(&stale)?;
        self.call("analysis.handleWatchEvents", json!({ "events": events }))?;
        let mut state = self.shared.state.lock();
        for file in removed {
            let file: Arc<str> = file.into();
            if state.files.remove(&file).is_some() {
                state.dirty.insert(file);
            }
        }
        Ok(())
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

    pub(crate) fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The highest RSS sampled at the end of this host's requests.
    pub(crate) fn peak(&self) -> u64 {
        self.peak
    }

    pub(crate) fn shutdown(mut self) {
        if self.send("plugin.shutdown", Value::Null).is_ok() {
            let deadline = Instant::now() + SHUTDOWN_GRACE;
            while Instant::now() < deadline && matches!(self.child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.kill();
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn send(&mut self, method: &str, params: Value) -> Result<u64, String> {
        self.next_id += 1;
        let id = self.next_id;
        let mut request = json!({"id": id.to_string(), "method": method});
        if !params.is_null() {
            request["params"] = params;
        }
        let mut line = serde_json::to_vec(&request).expect("a json value serializes");
        line.push(b'\n');
        self.stdin
            .write_all(&line)
            .and_then(|()| self.stdin.flush())
            .map_err(|error| format!("the plugin host stopped reading: {error}"))?;
        Ok(id)
    }

    fn call(&mut self, method: &str, params: Value) -> Result<(), String> {
        let id = self.send(method, params)?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let mut state = self.shared.state.lock();
        let answer = loop {
            if let Some(fault) = &state.fault {
                break Err(fault.clone());
            }
            if let Some(response) = state.responses.remove(&id) {
                break response.map_err(|error| format!("{method} failed: {error}"));
            }
            if self
                .shared
                .changed
                .wait_until(&mut state, deadline)
                .timed_out()
            {
                break Err(format!("{method}: the plugin host never answered"));
            }
        };
        drop(state);
        self.peak = self.peak.max(super::tree_rss(self.child.id()));
        answer
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.kill();
        }
    }
}

#[derive(Deserialize)]
struct Message<'a> {
    id: Option<String>,
    event: Option<String>,
    #[serde(borrow, default)]
    params: Option<&'a serde_json::value::RawValue>,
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
        apply(&mut state, message);
        drop(state);
        shared.changed.notify_all();
    }
    let mut state = shared.state.lock();
    if state.fault.is_none() {
        let tail = state.stderr.trim().to_owned();
        state.fault = Some(if tail.is_empty() {
            "the plugin host exited".into()
        } else {
            format!("the plugin host exited: {tail}")
        });
    }
    drop(state);
    shared.changed.notify_all();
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

fn apply(state: &mut State, message: Message<'_>) {
    match message.event.as_deref() {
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
                    state.fault = Some(format!("unreadable plugin analysis.errors: {error}"));
                }
            }
        }
        Some("plugin.error") => {
            let params: Value = message
                .params
                .and_then(|raw| serde_json::from_str(raw.get()).ok())
                .unwrap_or_default();
            let text = params["message"].as_str().unwrap_or_default();
            state.fault = Some(format!("plugin.error: {text}"));
        }
        Some(_) => {}
        None => {
            if let Some(id) = message.id.and_then(|id| id.parse().ok()) {
                let response = match message.error {
                    Some(error) => Err(error["message"]
                        .as_str()
                        .unwrap_or("request failed")
                        .to_owned()),
                    None => Ok(()),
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
        assert_eq!(state.responses.get(&3), Some(&Ok(())));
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
        assert_eq!(state.fault.as_deref(), Some("plugin.error: bad rule"));
    }
}
